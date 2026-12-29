//! The wallet as a picture uses it: what it costs is taken under the picture's own name before a model is asked, and
//! given back under that name when nothing came of it. Both happen once however often they are asked for, so a request
//! that died halfway can be finished by whoever finds it.

use uuid::Uuid;

use crate::error::AppError;
use crate::wallet::client::{WalletTransport, Wallets};
use crate::wallet::d1::{int, D1Exec, Stmt};
use crate::wallet::ops::{Charge, Grant, WalletOps};
use crate::wallet::Kind;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Totals {
    pub balance: i64,
    /// Everything ever bought, whatever is left of it.
    pub purchased: i64,
}

#[allow(async_fn_in_trait)]
pub trait Purse {
    async fn totals(&self) -> Result<Totals, AppError>;

    /// Takes `credits` under `key`, once. `PaymentRequired` when there are too few.
    async fn hold(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError>;

    /// What was taken under `key`, 0 when nothing ever was.
    async fn held(&self, key: &str) -> Result<i64, AppError>;

    /// Gives `credits` of what was taken under `key` back, once.
    async fn give_back(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError>;

    /// Gives `credits` nobody paid for one by one, once for a `key`.
    async fn give(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError>;
}

fn back_key(key: &str) -> String {
    format!("{key}:back")
}

/// The wallet of a Midgar ID.
pub struct WalletPurse<'a, D: D1Exec, W: WalletTransport> {
    pub db: &'a D,
    pub wallets: &'a W,
    pub midgar_id: &'a str,
    pub app_id: &'a str,
}

impl<D: D1Exec, W: WalletTransport> WalletPurse<'_, D, W> {
    fn ops(&self) -> WalletOps<'_, W, D> {
        WalletOps { wallets: self.wallets, db: self.db }
    }
}

impl<D: D1Exec, W: WalletTransport> Purse for WalletPurse<'_, D, W> {
    async fn totals(&self) -> Result<Totals, AppError> {
        let totals = Wallets { transport: self.wallets }.balance(self.midgar_id, self.app_id).await?;
        Ok(Totals { balance: totals.balance, purchased: totals.purchased })
    }

    async fn hold(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError> {
        let charge = Charge { key: key.to_string(), amount: credits.max(0) as u32, description, reference: key };
        self.ops().spend(self.midgar_id, self.app_id, &charge).await.map(|_| ())
    }

    async fn held(&self, key: &str) -> Result<i64, AppError> {
        Ok(self.ops().spend_entry(self.midgar_id, self.app_id, key).await?.map_or(0, |entry| -entry.amount))
    }

    async fn give_back(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError> {
        let grant = Grant {
            key: back_key(key),
            kind: Kind::Refund,
            source: "usage",
            amount: credits.max(0) as u32,
            description,
            reference: Some(key),
        };
        self.ops().grant(self.midgar_id, self.app_id, &grant).await.map(|_| ())
    }

    async fn give(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError> {
        let grant = Grant {
            key: key.to_string(),
            kind: Kind::Bonus,
            source: "pictures",
            amount: credits.max(0) as u32,
            description,
            reference: Some(key),
        };
        self.ops().grant(self.midgar_id, self.app_id, &grant).await.map(|_| ())
    }
}

/// The balance in D1 of an account from before Midgar IDs. The row of the ledger is what makes a repeat harmless.
pub struct LocalPurse<'a, D: D1Exec> {
    pub db: &'a D,
    pub app_id: &'a str,
    pub user_id: &'a str,
}

impl<D: D1Exec> LocalPurse<'_, D> {
    async fn was_moved(&self, reference: &str) -> Result<i64, AppError> {
        let rows = self
            .db
            .rows(
                "SELECT amount FROM credit_transactions WHERE app_id = ?1 AND user_id = ?2 AND reference_id = ?3 LIMIT 1",
                &[self.app_id.into(), self.user_id.into(), reference.into()],
            )
            .await?;
        Ok(rows.first().and_then(|row| int(row, "amount")).unwrap_or(0))
    }

    /// Moves `amount` credits, negative to take them, with their row in the ledger, in one transaction and once for a
    /// reference. False when it was done before or the balance is too small.
    async fn moved(&self, reference: &str, amount: i64, kind: &str, description: &str) -> Result<bool, AppError> {
        let (id, now) = (Uuid::new_v4().to_string(), chrono::Utc::now().to_rfc3339());
        let entry = Stmt::new(
            "INSERT INTO credit_transactions (id, app_id, user_id, type, amount, balance_after, description, reference_id, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, balance + ?5, ?6, ?7, ?8 FROM user_credits
             WHERE app_id = ?2 AND user_id = ?3 AND balance + ?5 >= 0
               AND NOT EXISTS (SELECT 1 FROM credit_transactions WHERE app_id = ?2 AND user_id = ?3 AND reference_id = ?7)",
            vec![
                id.as_str().into(),
                self.app_id.into(),
                self.user_id.into(),
                kind.into(),
                amount.into(),
                description.into(),
                reference.into(),
                now.as_str().into(),
            ],
        );
        let spent = if kind == "bonus" { 0 } else { -amount };
        let balance = Stmt::new(
            "UPDATE user_credits SET balance = balance + ?3, lifetime_spent = MAX(0, lifetime_spent + ?6), updated_at = ?4
             WHERE app_id = ?1 AND user_id = ?2 AND EXISTS (SELECT 1 FROM credit_transactions WHERE id = ?5)",
            vec![self.app_id.into(), self.user_id.into(), amount.into(), now.as_str().into(), id.as_str().into(), spent.into()],
        );
        Ok(self.db.batch_changes(&[entry, balance]).await?.first() == Some(&1))
    }
}

impl<D: D1Exec> Purse for LocalPurse<'_, D> {
    async fn totals(&self) -> Result<Totals, AppError> {
        let rows = self
            .db
            .rows(
                "SELECT balance, lifetime_purchased FROM user_credits WHERE app_id = ?1 AND user_id = ?2",
                &[self.app_id.into(), self.user_id.into()],
            )
            .await?;
        let of = |name: &str| rows.first().and_then(|row| int(row, name)).unwrap_or(0);
        Ok(Totals { balance: of("balance"), purchased: of("lifetime_purchased") })
    }

    async fn hold(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError> {
        if self.moved(key, -credits, "spend", description).await? || self.was_moved(key).await? < 0 {
            return Ok(());
        }
        let balance = self.totals().await?.balance;
        Err(AppError::PaymentRequired(format!("Insufficient credits. Need {credits} credits, have {balance}"), Some(balance as i32)))
    }

    async fn held(&self, key: &str) -> Result<i64, AppError> {
        Ok((-self.was_moved(key).await?).max(0))
    }

    async fn give_back(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError> {
        self.moved(&back_key(key), credits, "refund", description).await.map(|_| ())
    }

    async fn give(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError> {
        self.moved(key, credits, "bonus", description).await.map(|_| ())
    }
}

/// Whichever of the two a person has.
pub enum AnyPurse<'a, D: D1Exec, W: WalletTransport> {
    Wallet(WalletPurse<'a, D, W>),
    Local(LocalPurse<'a, D>),
}

impl<'a, D: D1Exec, W: WalletTransport> AnyPurse<'a, D, W> {
    /// The purse of a user: the wallet of the Midgar ID they are linked to, or else their own balance. A Midgar ID whose
    /// wallet cannot be reached has no purse, never the balance from before.
    pub fn of(db: &'a D, wallets: Option<&'a W>, app_id: &'a str, midgar_id: Option<&'a str>, user_id: &'a str) -> Result<Self, AppError> {
        match midgar_id {
            Some(midgar_id) => Ok(Self::Wallet(WalletPurse { db, wallets: wallets.ok_or(AppError::WalletUnavailable)?, midgar_id, app_id })),
            None => Ok(Self::Local(LocalPurse { db, app_id, user_id })),
        }
    }
}

impl<D: D1Exec, W: WalletTransport> Purse for AnyPurse<'_, D, W> {
    async fn totals(&self) -> Result<Totals, AppError> {
        match self {
            Self::Wallet(purse) => purse.totals().await,
            Self::Local(purse) => purse.totals().await,
        }
    }

    async fn hold(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError> {
        match self {
            Self::Wallet(purse) => purse.hold(key, credits, description).await,
            Self::Local(purse) => purse.hold(key, credits, description).await,
        }
    }

    async fn held(&self, key: &str) -> Result<i64, AppError> {
        match self {
            Self::Wallet(purse) => purse.held(key).await,
            Self::Local(purse) => purse.held(key).await,
        }
    }

    async fn give_back(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError> {
        match self {
            Self::Wallet(purse) => purse.give_back(key, credits, description).await,
            Self::Local(purse) => purse.give_back(key, credits, description).await,
        }
    }

    async fn give(&self, key: &str, credits: i64, description: &str) -> Result<(), AppError> {
        match self {
            Self::Wallet(purse) => purse.give(key, credits, description).await,
            Self::Local(purse) => purse.give(key, credits, description).await,
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::wallet::testing::{FakeWallets, LocalD1};
    use futures::executor::block_on;

    const EVE: &str = "0f3ab5c0-0000-4000-8000-000000000001";

    fn holds_once_and_gives_back_once(purse: &impl Purse) {
        let balance = || block_on(purse.totals()).unwrap().balance;
        assert_eq!(balance(), 105);
        for _ in 0..2 {
            block_on(purse.hold("picture:a:1", 42, "2 pictures")).unwrap();
        }
        assert_eq!((balance(), block_on(purse.held("picture:a:1")).unwrap()), (63, 42));
        assert_eq!(block_on(purse.held("picture:b:1")).unwrap(), 0);
        assert!(matches!(block_on(purse.hold("picture:b:1", 84, "4 pictures")), Err(AppError::PaymentRequired(_, Some(63)))));
        for _ in 0..3 {
            block_on(purse.give_back("picture:a:1", 21, "1 picture back")).unwrap();
        }
        assert_eq!(balance(), 84);
        for _ in 0..2 {
            block_on(purse.give("once:t1", 1050, "50 pictures with Pro")).unwrap();
        }
        assert_eq!((balance(), block_on(purse.totals()).unwrap().purchased), (1134, 0));
    }

    #[test]
    fn a_midgar_wallet_holds_and_gives_back_once() {
        let (db, wallets) = (LocalD1::migrated(), FakeWallets::new());
        let purse = WalletPurse { db: &db, wallets: &wallets, midgar_id: EVE, app_id: "tailscode" };
        let welcome = Grant { key: "welcome:tailscode".into(), kind: Kind::Bonus, source: "welcome", amount: 105, description: "", reference: None };
        block_on(purse.ops().grant(EVE, "tailscode", &welcome)).unwrap();
        holds_once_and_gives_back_once(&purse);
        assert!(wallets.verified(EVE));
    }

    #[test]
    fn a_balance_in_the_database_holds_and_gives_back_once() {
        let db = LocalD1::migrated();
        db.user("pixie", "u1", 105);
        holds_once_and_gives_back_once(&LocalPurse { db: &db, app_id: "pixie", user_id: "u1" });
        assert_eq!(db.int("SELECT COUNT(*) FROM credit_transactions", &[]), 3);
        assert_eq!(db.int("SELECT lifetime_spent FROM user_credits WHERE user_id = 'u1'", &[]), 21);
    }
}
