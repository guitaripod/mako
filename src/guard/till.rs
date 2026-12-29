//! What the guard has to do with packs and refunds. A pack from a purchase that cost nothing is marked before it is
//! credited. A refunded pack takes back what is left of it; what was used already is owed, and the next pack pays it first.
//! Pro paid once and refunded gives back what is left of its pictures. Nothing here happens for a tenant without a guard.

use super::people;
use super::policy;
use super::purse::{AnyPurse, Purse};
use super::shop::once_key;
use crate::error::AppError;
use crate::storekit::{tenant_of_product, LedgerTransaction};
use crate::wallet::client::WalletTransport;
use crate::wallet::d1::{int, text, D1Exec};
use crate::wallet::{links, purchase};

/// All of a pack, in the thousandths of a percent Apple counts in.
const WHOLE: i64 = 100_000;

const PRODUCTION: &str = "Production";

/// A buyer as the guard knows them.
pub struct Buyer {
    pub midgar_id: Option<String>,
    pub user_id: String,
}

impl Buyer {
    pub async fn of(db: &impl D1Exec, app_id: &str, user_id: &str) -> Result<Self, AppError> {
        Ok(Self { midgar_id: links::read(db, app_id, user_id).await?.map(|link| link.midgar_id.to_lowercase()), user_id: user_id.to_string() })
    }

    pub fn person(&self) -> String {
        self.midgar_id.clone().unwrap_or_else(|| format!("user:{}", self.user_id))
    }
}

/// Says that something about a credited or refunded pack was not written down. The money itself has moved, so the store's
/// message is not asked for again over it.
pub fn note_fault(what: &str, outcome: Result<(), AppError>) {
    if let Err(e) = outcome {
        crate::wallet::log::error(&format!("{what}: {e:?}"));
    }
}

async fn is_guarded(db: &impl D1Exec, app_id: &str) -> Result<bool, AppError> {
    Ok(policy::load(db, app_id).await?.is_some())
}

/// Before a pack is credited: one that cost nothing is written down as that, so it can never pass for a sale.
pub async fn before_credit(db: &impl D1Exec, app_id: &str, user_id: &str, transaction: &LedgerTransaction, credits: u32) -> Result<(), AppError> {
    if transaction.environment == PRODUCTION || !is_guarded(db, app_id).await? {
        return Ok(());
    }
    let person = Buyer::of(db, app_id, user_id).await?.person();
    people::mark_sandbox(db, app_id, &person, &transaction.transaction_id, i64::from(credits)).await
}

/// After a pack was credited: it pays first for the refunded ones that had been used. A debt is written off before the
/// credits are taken, so what dies in between is on me and never on the person.
pub async fn after_credit<D: D1Exec, W: WalletTransport>(
    db: &D,
    wallets: Option<&W>,
    app_id: &str,
    user_id: &str,
    transaction_id: &str,
) -> Result<(), AppError> {
    if !is_guarded(db, app_id).await? {
        return Ok(());
    }
    let buyer = Buyer::of(db, app_id, user_id).await?;
    let debts = people::debts(db, app_id, &buyer.person()).await?;
    if debts.is_empty() {
        return Ok(());
    }
    let purse = AnyPurse::of(db, wallets, app_id, buyer.midgar_id.as_deref(), user_id)?;
    for debt in debts {
        let pays = debt.left.min(purse.totals().await?.balance);
        if pays <= 0 {
            break;
        }
        people::paid(db, app_id, &debt.transaction_id, pays).await?;
        let key = format!("debt:{}:{}", debt.transaction_id, transaction_id);
        if let Err(e) = purse.hold(&key, pays, "Pictures of a refunded pack that were used").await {
            people::paid(db, app_id, &debt.transaction_id, -pays).await?;
            return Err(e);
        }
    }
    Ok(())
}

/// After a refund took `taken` of a pack's `credits` back: the rest had been used and is owed. A pack that cost nothing
/// is owed by nobody and no longer counts as held.
pub async fn after_refund(
    db: &impl D1Exec,
    transaction: &LedgerTransaction,
    app_id: &str,
    user_id: &str,
    credits: u32,
    taken: u32,
    now: i64,
) -> Result<(), AppError> {
    if !is_guarded(db, app_id).await? {
        return Ok(());
    }
    if transaction.environment != PRODUCTION {
        return people::unmark_sandbox(db, app_id, &transaction.transaction_id).await;
    }
    let person = Buyer::of(db, app_id, user_id).await?.person();
    people::owe(db, app_id, &person, &transaction.transaction_id, i64::from(credits.saturating_sub(taken)), now).await
}

/// What Apple is told of a pack somebody asks their money back for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Used {
    /// How much of it was used, in thousandths of a percent.
    pub share: i64,
    /// Whether they had pictures for free before they bought it.
    pub sampled: bool,
}

/// How much of a pack was used, counted the way a refund takes it back: what the wallet still holds of it is not used.
/// None where Apple is told nothing: no guarded tenant's pack, one that was never credited, or a buyer who does not
/// agree, or no longer does, to what the consent says.
pub async fn used_of<D: D1Exec, W: WalletTransport>(db: &D, wallets: Option<&W>, transaction: &LedgerTransaction) -> Result<Option<Used>, AppError> {
    let Some((app_id, _)) = tenant_of_product(db, &transaction.product_id).await? else { return Ok(None) };
    if !is_guarded(db, &app_id).await? {
        return Ok(None);
    }
    let rows = db
        .rows(
            &format!("SELECT user_id, credits FROM credit_purchases WHERE app_id = ?1 AND payment_id = ?2 AND status = 'completed' AND {} LIMIT 1", purchase::IS_STORE_PACK),
            &[app_id.as_str().into(), transaction.transaction_id.as_str().into()],
        )
        .await?;
    let Some((user_id, credits)) = rows.first().and_then(|row| Some((text(row, "user_id")?, int(row, "credits").filter(|credits| *credits > 0)?))) else {
        return Ok(None);
    };
    let buyer = Buyer::of(db, &app_id, user_id).await?;
    let person = people::read(db, &app_id, &buyer.person()).await?;
    if person.consent < 1 {
        return Ok(None);
    }
    let balance = AnyPurse::of(db, wallets, &app_id, buyer.midgar_id.as_deref(), user_id)?.totals().await?.balance;
    let used = credits - balance.clamp(0, credits);
    Ok(Some(Used { share: used * WHOLE / credits, sampled: person.welcomed == Some(true) }))
}

/// Takes back what is left of the pictures a refunded single payment brought, once, and says how many credits that was.
/// None for a payment that never brought any. Given ones are spent before bought ones, so what is left of them is the
/// balance without everything ever bought.
pub async fn once_refunded<D: D1Exec, W: WalletTransport>(db: &D, wallets: Option<&W>, original: &str) -> Result<Option<i64>, AppError> {
    let rows = db
        .rows(
            "SELECT b.app_id, b.person, b.pictures * a.credits_per_edit AS credits FROM picture_banks b JOIN apps a ON a.app_id = b.app_id
             WHERE b.kind = 'once' AND b.source = ?1 LIMIT 1",
            &[original.into()],
        )
        .await?;
    let Some(row) = rows.first() else { return Ok(None) };
    let (app_id, person) = (text(row, "app_id").unwrap_or_default(), text(row, "person").unwrap_or_default());
    let user_id = person.strip_prefix("user:");
    if person.is_empty() {
        return Ok(Some(0));
    }
    let purse = AnyPurse::of(db, wallets, app_id, user_id.is_none().then_some(person), user_id.unwrap_or_default())?;
    let key = format!("once-back:{original}");
    let before = purse.held(&key).await?;
    if before > 0 {
        return Ok(Some(before));
    }
    let totals = purse.totals().await?;
    let back = int(row, "credits").unwrap_or(0).min(totals.balance - totals.purchased).max(0);
    if back > 0 {
        purse.hold(&key, back, "Pro was refunded").await?;
    }
    people::unmark_sandbox(db, app_id, &once_key(original)).await?;
    Ok(Some(back))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::guard::bank;
    use crate::guard::people::Person;
    use crate::wallet::testing::{FakeWallets, LocalD1};
    use crate::wallet::{ledger_grant, ledger_refund};
    use futures::executor::block_on;

    const NOW: i64 = 1_798_000_000;
    const EVE: &str = "0f3ab5c0-0000-4000-8000-000000000001";

    fn pack(id: &str, environment: &str) -> LedgerTransaction {
        LedgerTransaction {
            transaction_id: id.into(),
            original_transaction_id: id.into(),
            bundle_id: "com.guitaripod.tailscode".into(),
            product_id: "com.guitaripod.tailscode.pictures.10".into(),
            kind: "Consumable".into(),
            app_account_token: Some(EVE.into()),
            environment: environment.into(),
            purchase_date: NOW,
            revocation_date: None,
            in_app_ownership_type: Some("PURCHASED".into()),
            quantity: 1,
            registry_slug: Some("tailscode".into()),
        }
    }

    struct World {
        db: LocalD1,
        wallets: FakeWallets,
    }

    impl World {
        fn new() -> Self {
            let db = LocalD1::migrated();
            db.user("tailscode", "u1", 0);
            block_on(links::insert_linked(&db, "tailscode", "u1", EVE, "2026-12-01T00:00:00+00:00")).unwrap();
            Self { db, wallets: FakeWallets::new() }
        }

        fn buy(&self, transaction: &LedgerTransaction) {
            let outcome = block_on(ledger_grant::credit(&self.db, &self.wallets, transaction)).unwrap();
            assert!(matches!(outcome, ledger_grant::Outcome::Credited { .. }), "{outcome:?}");
        }

        fn refund(&self, transaction: &LedgerTransaction) {
            let refunded = LedgerTransaction { revocation_date: Some(NOW), ..transaction.clone() };
            block_on(ledger_refund::reverse(&self.db, &self.wallets, &refunded)).unwrap();
        }

        fn use_up(&self, credits: i64, key: &str) {
            block_on(AnyPurse::of(&self.db, Some(&self.wallets), "tailscode", Some(EVE), "u1").unwrap().hold(key, credits, "pictures")).unwrap();
        }

        fn balance(&self) -> i64 {
            self.wallets.balance(EVE, "tailscode")
        }

        fn person(&self) -> Person {
            block_on(people::read(&self.db, "tailscode", EVE)).unwrap()
        }
    }

    #[test]
    fn a_pack_that_cost_nothing_is_marked_and_a_real_one_is_not() {
        let world = World::new();
        world.buy(&pack("t1", "Sandbox"));
        assert_eq!((world.balance(), world.person().sandbox_left), (210, 210));
        world.buy(&pack("t2", "Production"));
        assert_eq!((world.balance(), world.person().sandbox_left), (420, 210));
        world.refund(&pack("t1", "Sandbox"));
        assert_eq!((world.person().sandbox_left, world.person().owed), (0, 0));
    }

    #[test]
    fn apple_is_told_how_much_of_a_pack_was_used_only_by_somebody_who_agreed() {
        let world = World::new();
        let bought = pack("t1", "Production");
        let used = || block_on(used_of(&world.db, Some(&world.wallets), &bought)).unwrap();
        assert_eq!(used(), None);
        world.buy(&bought);
        assert_eq!(used(), None);
        block_on(people::consent(&world.db, "tailscode", EVE, 1, NOW)).unwrap();
        assert_eq!(used(), Some(Used { share: 0, sampled: false }));
        block_on(people::decide_welcome(&world.db, "tailscode", EVE, Some(5), NOW)).unwrap();
        world.use_up(84, "p1");
        assert_eq!(used(), Some(Used { share: 40_000, sampled: true }));
        world.use_up(126, "p2");
        assert_eq!(used().map(|used| used.share), Some(100_000));
        block_on(people::consent(&world.db, "tailscode", EVE, 0, NOW)).unwrap();
        assert_eq!(used(), None);
        let other = LedgerTransaction { product_id: "com.guitaripod.pixie.credits.starter".into(), ..bought.clone() };
        assert_eq!(block_on(used_of(&world.db, Some(&world.wallets), &other)).unwrap(), None);
    }

    #[test]
    fn what_was_used_of_a_refunded_pack_is_paid_by_the_next_one() {
        let world = World::new();
        world.buy(&pack("t1", "Production"));
        world.use_up(150, "p1");
        world.refund(&pack("t1", "Production"));
        assert_eq!((world.balance(), world.person().owed), (0, 150));
        world.refund(&pack("t1", "Production"));
        assert_eq!(world.person().owed, 150);
        world.buy(&pack("t2", "Production"));
        assert_eq!((world.balance(), world.person().owed), (60, 0));
        assert!(!world.person().packs_closed());
        world.use_up(60, "p2");
        world.refund(&pack("t2", "Production"));
        assert!(world.person().packs_closed());
    }

    #[test]
    fn a_pack_refunded_unused_owes_nothing() {
        let world = World::new();
        world.buy(&pack("t1", "Production"));
        world.refund(&pack("t1", "Production"));
        assert_eq!((world.balance(), world.person().owed, world.person().used_refunds), (0, 0, 0));
    }

    #[test]
    fn pro_paid_once_and_refunded_gives_back_what_is_left_of_its_own_and_no_bought_one() {
        let world = World::new();
        let purse = AnyPurse::of(&world.db, Some(&world.wallets), "tailscode", Some(EVE), "u1").unwrap();
        world.buy(&pack("t1", "Production"));
        block_on(purse.give(&once_key("t9"), 1050, "50 pictures with Pro")).unwrap();
        block_on(bank::open_once(&world.db, "tailscode", EVE, "t9", 50, NOW)).unwrap();
        world.use_up(100, "p1");
        for _ in 0..2 {
            assert_eq!(block_on(once_refunded(&world.db, Some(&world.wallets), "t9")).unwrap(), Some(950));
        }
        assert_eq!(world.balance(), 210);
        assert_eq!(block_on(once_refunded(&world.db, Some(&world.wallets), "t8")).unwrap(), None);
    }

    #[test]
    fn a_tenant_without_a_guard_is_left_alone() {
        let world = World::new();
        let sandbox = pack("t1", "Sandbox");
        block_on(before_credit(&world.db, "pixie", "u1", &sandbox, 210)).unwrap();
        block_on(after_refund(&world.db, &pack("t2", "Production"), "pixie", "u1", 210, 0, NOW)).unwrap();
        assert_eq!(world.db.int("SELECT COUNT(*) FROM picture_sandbox", &[]) + world.db.int("SELECT COUNT(*) FROM picture_debts", &[]), 0);
    }
}
