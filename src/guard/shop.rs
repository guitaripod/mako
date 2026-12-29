//! What a person has without buying pictures one by one: Pro's twenty a month, the fifty that come with Pro paid once,
//! and five to start with, beside one that only the Max tier can use. The ledger says what they hold; a wallet key or a row makes each of them happen once.
//!
//! A subscription only counts for who paid for it, so Family Sharing and Pro that was given bring no pictures. The five
//! are for a device and not for an account: only one that Apple vouches for gets them, only one that has not made more
//! than a few keys for the app lately, and never an identity that had its start before.

use super::bank::{self, Helping, Source};
use super::flow::Shop;
use super::people::{self, Person};
use super::policy::{PicturePlans, Tenant};
use super::purse::Purse;
use crate::error::AppError;
use crate::storekit::LedgerEntitlement;
use crate::wallet::d1::D1Exec;
use crate::wallet::welcome_key;

const PRODUCTION: &str = "Production";
const SANDBOX: &str = "Sandbox";

/// What the ledger says a person holds.
#[allow(async_fn_in_trait)]
pub trait Holdings {
    async fn held(&self, environment: &str) -> Result<Vec<LedgerEntitlement>, AppError>;
}

/// What is known of the device a request comes from.
#[allow(async_fn_in_trait)]
pub trait Vouch {
    /// Whether Apple vouched for the device and the app on it.
    fn is_attested(&self) -> bool;
    /// How many keys the device made for the app in the last 30 days, or none when Apple does not say.
    async fn keys_lately(&self) -> Option<u32>;
}

/// The key the pictures of a single payment are given under.
pub fn once_key(original_transaction_id: &str) -> String {
    format!("once:{original_transaction_id}")
}

pub struct PlanShop<'a, D, P, H, V> {
    pub db: &'a D,
    pub purse: &'a P,
    pub holdings: &'a H,
    pub vouch: &'a V,
    pub tenant: &'a Tenant,
    pub slug: &'a str,
    pub person: &'a str,
    pub midgar_id: Option<&'a str>,
    pub credits_each: i64,
    pub now: i64,
}

/// The held entitlements to one of `products` that this person paid for, with their original transactions.
fn bought<'h>(held: &'h [LedgerEntitlement], slug: &str, products: &[String]) -> Vec<&'h str> {
    held.iter()
        .filter(|item| item.app == slug && item.is_bought())
        .filter(|item| item.product_id.as_ref().is_some_and(|product| products.contains(product)))
        .filter_map(|item| item.original_transaction_id.as_deref())
        .collect()
}

impl<D: D1Exec, P: Purse, H: Holdings, V: Vouch> PlanShop<'_, D, P, H, V> {
    fn plans(&self) -> &PicturePlans {
        &self.tenant.plans
    }

    /// Gives the free start when it is still to be decided and the device may have it. Answers with what the person has for
    /// a Max picture alone.
    async fn welcome(&self, person: &Person) -> Result<i64, AppError> {
        let welcome = self.tenant.guard.welcome;
        let Some(midgar_id) = self.midgar_id else { return Ok(person.taste) };
        if welcome.is_nothing() || person.welcomed.is_some() || !self.vouch.is_attested() {
            return Ok(person.taste);
        }
        let app_id = self.tenant.app_id.as_str();
        let is_new = !crate::returning::is_returning(self.db, app_id, "midgar", midgar_id).await?;
        let is_given = is_new && self.vouch.keys_lately().await.map_or(true, |keys| keys <= welcome.keys);
        if is_given && welcome.pictures > 0 {
            let credits = i64::from(welcome.pictures) * self.credits_each;
            self.purse.give(&welcome_key(app_id), credits, &format!("{} pictures to start with", welcome.pictures)).await?;
        }
        let taste = is_given.then_some(i64::from(welcome.max));
        let is_decided = people::decide_welcome(self.db, app_id, self.person, taste, self.now).await?;
        Ok(taste.filter(|_| is_decided).unwrap_or(0))
    }

    /// The Max picture everybody gets once, as a helping like the others.
    fn tasted(&self, left: i64) -> Option<Helping> {
        let limit = i64::from(self.tenant.guard.welcome.max);
        (left > 0).then_some(Helping { source: Source::Taste, left, limit, sandbox: false, free: true, for_max: true, next_at: None })
    }

    /// Gives the pictures of a single payment that has not brought them yet. One that cost nothing is marked first.
    async fn once(&self, held: &[LedgerEntitlement], is_sandbox: bool) -> Result<(), AppError> {
        let plan = &self.plans().once;
        for original in bought(held, self.slug, &plan.products) {
            let app_id = self.tenant.app_id.as_str();
            if bank::was_opened(self.db, app_id, original).await? {
                continue;
            }
            let credits = plan.pictures * self.credits_each;
            if is_sandbox {
                people::mark_sandbox(self.db, app_id, self.person, &once_key(original), credits).await?;
            }
            self.purse.give(&once_key(original), credits, &format!("{} pictures with Pro", plan.pictures)).await?;
            bank::open_once(self.db, app_id, self.person, original, plan.pictures, self.now).await?;
        }
        Ok(())
    }

    async fn monthly(&self, held: &[LedgerEntitlement], is_sandbox: bool) -> Result<Vec<Helping>, AppError> {
        let plan = &self.plans().monthly;
        let mut helpings = Vec::new();
        for original in bought(held, self.slug, &plan.products) {
            let bank = bank::of_plan(self.db, &self.tenant.app_id, self.person, original, plan, self.now).await?;
            helpings.push(Helping {
                source: Source::Plan(original.to_string()),
                left: bank.pictures,
                limit: plan.keep,
                sandbox: is_sandbox,
                free: false,
                for_max: false,
                next_at: Some(bank.next_at()),
            });
        }
        Ok(helpings)
    }
}

impl<D: D1Exec, P: Purse, H: Holdings, V: Vouch> Shop for PlanShop<'_, D, P, H, V> {
    /// A ledger that cannot be read shuts the door on somebody known to have a plan, because their pictures would come
    /// out of their wallet; anybody else has only the wallet either way.
    async fn helpings(&self, person: &Person) -> Result<Vec<Helping>, AppError> {
        let taste = self.welcome(person).await?;
        let mut all: Vec<Helping> = self.tasted(taste).into_iter().collect();
        if self.plans().is_empty() || self.midgar_id.is_none() {
            return Ok(all);
        }
        for (environment, is_sandbox) in [(PRODUCTION, false), (SANDBOX, true)] {
            let held = match self.holdings.held(environment).await {
                Ok(held) => held,
                Err(e) if !is_sandbox && bank::has_plan(self.db, &self.tenant.app_id, self.person).await? => return Err(e),
                Err(_) => continue,
            };
            self.once(&held, is_sandbox).await?;
            let helpings = self.monthly(&held, is_sandbox).await?;
            if !helpings.is_empty() {
                all.extend(helpings);
                break;
            }
        }
        Ok(all)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::guard::policy::{self, Welcome};
    use crate::guard::purse::{Totals, WalletPurse};
    use crate::wallet::testing::{FakeWallets, LocalD1};
    use futures::executor::block_on;
    use std::cell::Cell;

    const NOW: i64 = 1_798_000_000;
    const EVE: &str = "0f3ab5c0-0000-4000-8000-000000000001";
    const YEARLY: &str = "com.guitaripod.tailscode.pro.yearly";
    const MONTHLY: &str = "com.guitaripod.tailscode.pro.monthly";
    const ONCE: &str = "com.guitaripod.tailscode.pro.once";

    fn item(product: &str, original: &str) -> LedgerEntitlement {
        LedgerEntitlement {
            app: "tailscode".into(),
            product_id: Some(product.into()),
            original_transaction_id: Some(original.into()),
            ownership: Some("PURCHASED".into()),
            ..LedgerEntitlement::default()
        }
    }

    #[derive(Default)]
    struct Held {
        production: Option<Vec<LedgerEntitlement>>,
        sandbox: Vec<LedgerEntitlement>,
    }

    impl Holdings for Held {
        async fn held(&self, environment: &str) -> Result<Vec<LedgerEntitlement>, AppError> {
            if environment == SANDBOX {
                return Ok(self.sandbox.clone());
            }
            self.production.clone().ok_or(AppError::InternalError("out of reach".into()))
        }
    }

    struct Phone {
        is_attested: bool,
        keys: Option<u32>,
        asked: Cell<usize>,
    }

    impl Vouch for Phone {
        fn is_attested(&self) -> bool {
            self.is_attested
        }

        async fn keys_lately(&self) -> Option<u32> {
            self.asked.set(self.asked.get() + 1);
            self.keys
        }
    }

    fn phone(is_attested: bool, keys: Option<u32>) -> Phone {
        Phone { is_attested, keys, asked: Cell::new(0) }
    }

    struct World {
        db: LocalD1,
        wallets: FakeWallets,
        tenant: Tenant,
    }

    impl World {
        fn new() -> Self {
            let db = LocalD1::migrated();
            let tenant = block_on(policy::load(&db, "tailscode")).unwrap().unwrap();
            Self { db, wallets: FakeWallets::new(), tenant }
        }

        /// The same world where the free start is this many ordinary pictures and this much for a Max one.
        fn starting_with(pictures: u32, max: u32) -> Self {
            let mut world = Self::new();
            world.tenant.guard.welcome = Welcome { pictures, max, ..world.tenant.guard.welcome };
            world
        }

        fn purse(&self) -> WalletPurse<'_, LocalD1, FakeWallets> {
            WalletPurse { db: &self.db, wallets: &self.wallets, midgar_id: EVE, app_id: "tailscode" }
        }

        fn visit(&self, held: &Held, phone: &Phone, now: i64) -> Result<Vec<Helping>, AppError> {
            let purse = self.purse();
            let shop = PlanShop {
                db: &self.db,
                purse: &purse,
                holdings: held,
                vouch: phone,
                tenant: &self.tenant,
                slug: "tailscode",
                person: EVE,
                midgar_id: Some(EVE),
                credits_each: 21,
                now,
            };
            block_on(shop.helpings(&block_on(people::read(&self.db, "tailscode", EVE)).unwrap()))
        }

        fn totals(&self) -> Totals {
            block_on(self.purse().totals()).unwrap()
        }

        fn person(&self) -> Person {
            block_on(people::read(&self.db, "tailscode", EVE)).unwrap()
        }
    }

    fn production(items: Vec<LedgerEntitlement>) -> Held {
        Held { production: Some(items), sandbox: vec![] }
    }

    #[test]
    fn a_new_device_gets_one_max_picture_and_no_ordinary_one() {
        let world = World::new();
        for _ in 0..2 {
            let helpings = world.visit(&production(vec![]), &phone(true, Some(1)), NOW).unwrap();
            let seen: Vec<(i64, bool, bool)> = helpings.iter().map(|helping| (helping.left, helping.for_max, helping.free)).collect();
            assert_eq!(seen, [(5, true, true)]);
        }
        assert_eq!((world.totals().balance, world.person().welcomed, world.person().taste), (0, Some(true), 5));
        assert_eq!(world.db.int("SELECT COUNT(*) FROM credit_transactions", &[]), 0);
    }

    #[test]
    fn nothing_to_start_with_decides_nothing() {
        let world = World::starting_with(0, 0);
        let phone = phone(true, Some(1));
        assert!(world.visit(&production(vec![]), &phone, NOW).unwrap().is_empty());
        assert_eq!((world.person().welcomed, phone.asked.get()), (None, 0));
    }

    #[test]
    fn a_new_device_gets_five_once() {
        let world = World::starting_with(5, 5);
        let phone = phone(true, Some(1));
        for _ in 0..3 {
            world.visit(&production(vec![]), &phone, NOW).unwrap();
        }
        assert_eq!((world.totals().balance, world.person().welcomed, phone.asked.get()), (105, Some(true), 1));
    }

    #[test]
    fn a_new_device_gets_one_max_picture_beside_the_five_and_sees_it_at_once() {
        let world = World::starting_with(5, 5);
        let held = production(vec![item(MONTHLY, "t1")]);
        for _ in 0..2 {
            let helpings = world.visit(&held, &phone(true, Some(1)), NOW).unwrap();
            let seen: Vec<(i64, bool, bool)> = helpings.iter().map(|helping| (helping.left, helping.for_max, helping.free)).collect();
            assert_eq!(seen, [(5, true, true), (20, false, false)]);
        }
        let world = World::starting_with(5, 5);
        assert!(world.visit(&production(vec![]), &phone(true, Some(4)), NOW).unwrap().is_empty());
        assert_eq!(world.person().taste, 0);
    }

    #[test]
    fn a_device_that_keeps_starting_over_gets_none_and_apples_silence_gives_them() {
        let world = World::starting_with(5, 5);
        world.visit(&production(vec![]), &phone(true, Some(4)), NOW).unwrap();
        assert_eq!((world.totals().balance, world.person().welcomed), (0, Some(false)));
        let world = World::starting_with(5, 5);
        world.visit(&production(vec![]), &phone(true, None), NOW).unwrap();
        assert_eq!(world.totals().balance, 105);
    }

    #[test]
    fn a_device_nobody_vouches_for_is_left_undecided_until_one_is() {
        let world = World::starting_with(5, 5);
        world.visit(&production(vec![]), &phone(false, None), NOW).unwrap();
        assert_eq!((world.totals().balance, world.person().welcomed), (0, None));
        world.visit(&production(vec![]), &phone(true, Some(1)), NOW).unwrap();
        assert_eq!(world.totals().balance, 105);
    }

    #[test]
    fn an_identity_that_had_its_start_gets_no_second_one() {
        let world = World::new();
        block_on(crate::returning::remember_identity(&world.db, "tailscode", "midgar", EVE, "2026-12-01T00:00:00+00:00")).unwrap();
        world.visit(&production(vec![]), &phone(true, Some(1)), NOW).unwrap();
        assert_eq!((world.totals().balance, world.person().welcomed), (0, Some(false)));
    }

    #[test]
    fn pro_brings_twenty_a_month_and_the_change_from_month_to_year_brings_no_second_helping() {
        let world = World::new();
        let phone = phone(false, None);
        let helpings = world.visit(&production(vec![item(MONTHLY, "t1")]), &phone, NOW).unwrap();
        assert_eq!((helpings.len(), helpings[0].left, helpings[0].sandbox), (1, 20, false));
        assert_eq!(world.visit(&production(vec![item(YEARLY, "t1")]), &phone, NOW + 60).unwrap()[0].left, 20);
        assert_eq!(world.visit(&production(vec![item(YEARLY, "t1")]), &phone, NOW + 70 * 86_400).unwrap()[0].left, 60);
        assert_eq!(world.totals().balance, 0);
    }

    #[test]
    fn pro_paid_once_brings_fifty_once() {
        let world = World::new();
        let held = production(vec![item(ONCE, "t9")]);
        for _ in 0..3 {
            assert!(world.visit(&held, &phone(false, None), NOW).unwrap().is_empty());
        }
        assert_eq!((world.totals(), world.person().paid_once), (Totals { balance: 1050, purchased: 0 }, true));
    }

    #[test]
    fn pro_that_was_shared_or_given_brings_none() {
        let world = World::new();
        let shared = LedgerEntitlement { ownership: Some("FAMILY_SHARED".into()), ..item(YEARLY, "t1") };
        let given = LedgerEntitlement { granted: Some("gift".into()), ..item(ONCE, "t2") };
        let elsewhere = LedgerEntitlement { app: "pixiepocket".into(), ..item(YEARLY, "t3") };
        let unsaid = LedgerEntitlement { ownership: None, ..item(YEARLY, "t4") };
        let held = production(vec![shared, given, elsewhere, unsaid, item("com.guitaripod.tailscode.other", "t5")]);
        assert!(world.visit(&held, &phone(false, None), NOW).unwrap().is_empty());
        assert_eq!(world.totals().balance, 0);
    }

    #[test]
    fn a_plan_or_a_payment_that_cost_nothing_is_marked_as_one() {
        let world = World::new();
        let held = Held { production: Some(vec![]), sandbox: vec![item(YEARLY, "s1"), item(ONCE, "s2")] };
        let helpings = world.visit(&held, &phone(false, None), NOW).unwrap();
        assert!(helpings[0].sandbox);
        assert_eq!((world.totals().balance, world.person().sandbox_left), (1050, 1050));
    }

    #[test]
    fn a_ledger_out_of_reach_shuts_the_door_only_on_who_has_a_plan() {
        let world = World::new();
        let down = Held::default();
        assert!(world.visit(&down, &phone(false, None), NOW).unwrap().is_empty());
        world.visit(&production(vec![item(YEARLY, "t1")]), &phone(false, None), NOW).unwrap();
        assert!(world.visit(&down, &phone(false, None), NOW).is_err());
    }
}
