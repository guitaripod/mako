//! What is remembered of a person beside their wallet: the consent they gave, whether they had the free start, what Apple
//! said of their device, what they hold from purchases that cost nothing, and what is owed for packs that were used and
//! then refunded.

use super::strikes::DAY;
use crate::error::AppError;
use crate::ledgers::Account;
use crate::wallet::d1::{int, text, D1Exec};

/// How long Apple's answer about a device is good for.
pub const DEVICE_GOOD_FOR: i64 = 30 * DAY;

/// After how many used and refunded packs no more are sold.
const MOST_USED_REFUNDS: i64 = 2;

/// What the name of a person begins with who has an account in one app and no Midgar ID.
const ACCOUNT_ALONE: &str = "user:";

/// Who a person is to the guard: their Midgar ID, or the account of a copy from before there was one.
pub fn person_of(account: &Account) -> String {
    match account.midgar_id() {
        Some(midgar_id) => midgar_id.to_lowercase(),
        None => format!("{ACCOUNT_ALONE}{}", account.user_id()),
    }
}

/// What Apple keeps about a device for my apps: whether it was shut out for good.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Device {
    Clear,
    Shut,
}

impl Device {
    fn as_str(self) -> &'static str {
        match self {
            Device::Clear => "clear",
            Device::Shut => "shut",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name {
            "clear" => Some(Device::Clear),
            "shut" => Some(Device::Shut),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Person {
    pub consent: i64,
    /// Whether the free start was decided, and how.
    pub welcomed: Option<bool>,
    /// What is left of the free start that only a Max picture can use.
    pub taste: i64,
    pub device: Option<Device>,
    pub device_at: i64,
    /// What Apple is to be told about the device the next time it is seen.
    pub device_wanted: Option<Device>,
    pub sandbox_left: i64,
    /// Every credit that ever came from purchases that cost nothing.
    pub sandbox_all: i64,
    pub owed: i64,
    pub used_refunds: i64,
    /// Whether a single payment brought pictures, which puts what is left of them under the ceiling for what is given.
    pub paid_once: bool,
}

impl Person {
    /// Whether packs are still sold to this person.
    pub fn packs_closed(&self) -> bool {
        self.used_refunds >= MOST_USED_REFUNDS
    }

    pub fn device_is_known(&self, now: i64) -> bool {
        self.device.is_some() && self.device_wanted.is_none() && now - self.device_at < DEVICE_GOOD_FOR
    }
}

pub async fn read(db: &impl D1Exec, app_id: &str, person: &str) -> Result<Person, AppError> {
    let rows = db
        .rows(
            "SELECT p.consent, p.welcome, p.taste, p.device, p.device_at, p.device_wanted,
                    MAX(0, (SELECT COALESCE(SUM(credits), 0) FROM picture_sandbox WHERE person = ?2 AND app_id = ?1) - COALESCE(p.sandbox_spent, 0)) AS sandbox_left,
                    (SELECT COALESCE(SUM(credits), 0) FROM picture_sandbox WHERE person = ?2 AND app_id = ?1) AS sandbox_all,
                    (SELECT COALESCE(SUM(owed - paid), 0) FROM picture_debts WHERE person = ?2 AND app_id = ?1) AS owed,
                    (SELECT COUNT(*) FROM picture_debts WHERE person = ?2 AND app_id = ?1) AS used_refunds,
                    EXISTS (SELECT 1 FROM picture_banks WHERE person = ?2 AND app_id = ?1 AND kind = 'once') AS paid_once
             FROM (SELECT 1) LEFT JOIN picture_people p ON p.app_id = ?1 AND p.person = ?2",
            &[app_id.into(), person.into()],
        )
        .await?;
    let Some(row) = rows.first() else { return Ok(Person::default()) };
    Ok(Person {
        consent: int(row, "consent").unwrap_or(0),
        welcomed: text(row, "welcome").map(|welcome| welcome == "given"),
        taste: int(row, "taste").unwrap_or(0),
        device: text(row, "device").and_then(Device::parse),
        device_at: int(row, "device_at").unwrap_or(0),
        device_wanted: text(row, "device_wanted").and_then(Device::parse),
        sandbox_left: int(row, "sandbox_left").unwrap_or(0),
        sandbox_all: int(row, "sandbox_all").unwrap_or(0),
        owed: int(row, "owed").unwrap_or(0),
        used_refunds: int(row, "used_refunds").unwrap_or(0),
        paid_once: int(row, "paid_once") == Some(1),
    })
}

/// Records the consent given, or with 0 that it was taken back.
pub async fn consent(db: &impl D1Exec, app_id: &str, person: &str, version: i64, now: i64) -> Result<(), AppError> {
    db.exec(
        "INSERT INTO picture_people (app_id, person, consent, consent_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(app_id, person) DO UPDATE SET consent = excluded.consent, consent_at = excluded.consent_at",
        &[app_id.into(), person.into(), version.into(), now.into()],
    )
    .await?;
    Ok(())
}

/// Decides the free start, once: with `taste` for a Max picture where it is given, or with nothing. True for the call that
/// decided it.
pub async fn decide_welcome(db: &impl D1Exec, app_id: &str, person: &str, given: Option<i64>, now: i64) -> Result<bool, AppError> {
    let changed = db
        .exec(
            "INSERT INTO picture_people (app_id, person, welcome, welcome_at, taste) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(app_id, person) DO UPDATE SET welcome = excluded.welcome, welcome_at = excluded.welcome_at, taste = excluded.taste
             WHERE welcome IS NULL",
            &[app_id.into(), person.into(), if given.is_some() { "given" } else { "none" }.into(), now.into(), given.unwrap_or(0).into()],
        )
        .await?;
    Ok(changed > 0)
}

/// Records what Apple says about the device, which settles whatever was wanted of it.
pub async fn saw_device(db: &impl D1Exec, app_id: &str, person: &str, device: Device, now: i64) -> Result<(), AppError> {
    db.exec(
        "INSERT INTO picture_people (app_id, person, device, device_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(app_id, person) DO UPDATE SET device = excluded.device, device_at = excluded.device_at, device_wanted = NULL",
        &[app_id.into(), person.into(), device.as_str().into(), now.into()],
    )
    .await?;
    Ok(())
}

/// Leaves word for the next time the device is seen.
pub async fn want_device(db: &impl D1Exec, app_id: &str, person: &str, device: Device) -> Result<(), AppError> {
    db.exec(
        "INSERT INTO picture_people (app_id, person, device_wanted) VALUES (?1, ?2, ?3)
         ON CONFLICT(app_id, person) DO UPDATE SET device_wanted = excluded.device_wanted",
        &[app_id.into(), person.into(), device.as_str().into()],
    )
    .await?;
    Ok(())
}

/// Marks a pack as one that cost nothing, before it is credited, so it can never pass for a sale.
pub async fn mark_sandbox(db: &impl D1Exec, app_id: &str, person: &str, transaction_id: &str, credits: i64) -> Result<(), AppError> {
    db.exec(
        "INSERT OR IGNORE INTO picture_sandbox (app_id, transaction_id, person, credits) VALUES (?1, ?2, ?3, ?4)",
        &[app_id.into(), transaction_id.into(), person.into(), credits.into()],
    )
    .await?;
    Ok(())
}

pub async fn unmark_sandbox(db: &impl D1Exec, app_id: &str, transaction_id: &str) -> Result<(), AppError> {
    db.exec("DELETE FROM picture_sandbox WHERE app_id = ?1 AND transaction_id = ?2", &[app_id.into(), transaction_id.into()]).await?;
    Ok(())
}

/// Writes down that `credits` of a refunded pack had been used already.
pub async fn owe(db: &impl D1Exec, app_id: &str, person: &str, transaction_id: &str, credits: i64, now: i64) -> Result<(), AppError> {
    if credits <= 0 {
        return Ok(());
    }
    db.exec(
        "INSERT OR IGNORE INTO picture_debts (app_id, transaction_id, person, owed, at) VALUES (?1, ?2, ?3, ?4, ?5)",
        &[app_id.into(), transaction_id.into(), person.into(), credits.into(), now.into()],
    )
    .await?;
    Ok(())
}

/// One pack that was used and refunded, with what is still owed for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Debt {
    pub transaction_id: String,
    pub left: i64,
}

pub async fn debts(db: &impl D1Exec, app_id: &str, person: &str) -> Result<Vec<Debt>, AppError> {
    let rows = db
        .rows(
            "SELECT transaction_id, owed - paid AS left FROM picture_debts WHERE person = ?2 AND app_id = ?1 AND paid < owed ORDER BY at",
            &[app_id.into(), person.into()],
        )
        .await?;
    Ok(rows
        .iter()
        .filter_map(|row| Some(Debt { transaction_id: text(row, "transaction_id")?.to_string(), left: int(row, "left")? }))
        .collect())
}

/// Counts `credits` towards a debt, or with a negative number takes them off again.
pub async fn paid(db: &impl D1Exec, app_id: &str, transaction_id: &str, credits: i64) -> Result<(), AppError> {
    db.exec(
        "UPDATE picture_debts SET paid = MAX(0, MIN(owed, paid + ?3)) WHERE app_id = ?1 AND transaction_id = ?2",
        &[app_id.into(), transaction_id.into(), credits.into()],
    )
    .await?;
    Ok(())
}

/// Everything the guard knows about a person goes with their account, except a closing for good, which the terms name.
pub async fn erase(db: &impl D1Exec, person: &str) -> Result<(), AppError> {
    for sql in [
        "DELETE FROM picture_refusals WHERE person = ?1",
        "DELETE FROM picture_people WHERE person = ?1",
        "DELETE FROM picture_sandbox WHERE person = ?1",
        "DELETE FROM picture_debts WHERE person = ?1",
        "DELETE FROM picture_jobs WHERE person = ?1",
        "DELETE FROM picture_closings WHERE person = ?1 AND for_good = 0",
        "UPDATE picture_banks SET person = '' WHERE person = ?1",
        "DELETE FROM picture_guard_log WHERE person = ?1 AND NOT EXISTS (SELECT 1 FROM picture_closings WHERE person = ?1)",
    ] {
        db.exec(sql, &[person.into()]).await?;
    }
    Ok(())
}

/// Somebody deleted their account in one app. What was refused them there goes with it, and so does everything else where
/// the account was all they had. A Midgar ID lives on in my other apps, with its agreement, its free start and whatever
/// closed it.
pub async fn leave(db: &impl D1Exec, app_id: &str, person: &str) -> Result<(), AppError> {
    if person.starts_with(ACCOUNT_ALONE) {
        return erase(db, person).await;
    }
    db.exec("DELETE FROM picture_refusals WHERE person = ?1 AND app_id = ?2", &[person.into(), app_id.into()]).await?;
    Ok(())
}

/// Two Midgar IDs became one: whatever stood against or for the first stands for the one that is left, the harder
/// closing of the two among it.
pub async fn merge(db: &impl D1Exec, from: &str, to: &str) -> Result<(), AppError> {
    if from == to {
        return Ok(());
    }
    let both: [crate::wallet::Val; 2] = [from.into(), to.into()];
    for sql in [
        "UPDATE picture_refusals SET person = ?2 WHERE person = ?1",
        "UPDATE picture_sandbox SET person = ?2 WHERE person = ?1",
        "UPDATE picture_debts SET person = ?2 WHERE person = ?1",
        "UPDATE picture_banks SET person = ?2 WHERE person = ?1",
        "UPDATE picture_guard_log SET person = ?2 WHERE person = ?1",
        "UPDATE OR IGNORE picture_people SET person = ?2 WHERE person = ?1",
        "UPDATE picture_people SET welcome = 'given',
           taste = COALESCE((SELECT o.taste FROM picture_people o WHERE o.person = ?1 AND o.app_id = picture_people.app_id), 0)
         WHERE person = ?2 AND welcome IS NULL
           AND EXISTS (SELECT 1 FROM picture_people o WHERE o.person = ?1 AND o.app_id = picture_people.app_id AND o.welcome = 'given')",
        "INSERT INTO picture_closings (person, app_id, until, for_good, reason, by_whom, at)
           SELECT ?2, app_id, until, for_good, reason, by_whom, at FROM picture_closings WHERE person = ?1
         ON CONFLICT(person, app_id) DO UPDATE SET until = excluded.until, for_good = excluded.for_good, reason = excluded.reason,
           by_whom = excluded.by_whom, at = excluded.at
         WHERE excluded.for_good > for_good
            OR (excluded.for_good = for_good AND until IS NOT NULL AND (excluded.until IS NULL OR excluded.until > until))",
    ] {
        let bound = if sql.contains("?2") { &both[..] } else { &both[..1] };
        db.exec(sql, bound).await?;
    }
    db.exec("DELETE FROM picture_closings WHERE person = ?1", &both[..1]).await?;
    db.exec("DELETE FROM picture_people WHERE person = ?1", &both[..1]).await?;
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::guard::check::{Reason, Stage, Stop};
    use crate::guard::strikes::{self, Closing};
    use crate::wallet::testing::LocalD1;
    use futures::executor::block_on;

    const NOW: i64 = 1_798_000_000;
    const ANN: &str = "0f3ab5c0-0000-4000-8000-00000000000a";
    const BEN: &str = "0f3ab5c0-0000-4000-8000-00000000000b";

    #[test]
    fn somebody_never_seen_agreed_to_nothing_and_had_nothing() {
        let db = LocalD1::migrated();
        let person = block_on(read(&db, "tailscode", ANN)).unwrap();
        assert_eq!(person, Person::default());
        assert!(!person.device_is_known(NOW));
    }

    #[test]
    fn the_free_start_is_decided_once() {
        let db = LocalD1::migrated();
        assert!(block_on(decide_welcome(&db, "tailscode", ANN, Some(5), NOW)).unwrap());
        assert!(!block_on(decide_welcome(&db, "tailscode", ANN, None, NOW)).unwrap());
        let ann = block_on(read(&db, "tailscode", ANN)).unwrap();
        assert_eq!((ann.welcomed, ann.taste), (Some(true), 5));
        block_on(consent(&db, "tailscode", BEN, 1, NOW)).unwrap();
        assert!(block_on(decide_welcome(&db, "tailscode", BEN, None, NOW)).unwrap());
        let ben = block_on(read(&db, "tailscode", BEN)).unwrap();
        assert_eq!((ben.consent, ben.welcomed, ben.taste), (1, Some(false), 0));
    }

    #[test]
    fn a_device_is_asked_for_again_after_thirty_days_and_when_something_is_wanted_of_it() {
        let db = LocalD1::migrated();
        block_on(saw_device(&db, "tailscode", ANN, Device::Clear, NOW)).unwrap();
        let person = block_on(read(&db, "tailscode", ANN)).unwrap();
        assert!(person.device_is_known(NOW + DEVICE_GOOD_FOR - 1) && !person.device_is_known(NOW + DEVICE_GOOD_FOR));
        block_on(want_device(&db, "tailscode", ANN, Device::Shut)).unwrap();
        assert!(!block_on(read(&db, "tailscode", ANN)).unwrap().device_is_known(NOW));
        block_on(saw_device(&db, "tailscode", ANN, Device::Shut, NOW)).unwrap();
        assert_eq!(block_on(read(&db, "tailscode", ANN)).unwrap().device_wanted, None);
    }

    #[test]
    fn a_used_and_refunded_pack_is_owed_once_and_two_of_them_end_the_sale() {
        let db = LocalD1::migrated();
        for _ in 0..2 {
            block_on(owe(&db, "tailscode", ANN, "t1", 210, NOW)).unwrap();
        }
        block_on(owe(&db, "tailscode", ANN, "t0", 0, NOW)).unwrap();
        let person = block_on(read(&db, "tailscode", ANN)).unwrap();
        assert_eq!((person.owed, person.used_refunds, person.packs_closed()), (210, 1, false));
        block_on(paid(&db, "tailscode", "t1", 100)).unwrap();
        assert_eq!(block_on(debts(&db, "tailscode", ANN)).unwrap(), [Debt { transaction_id: "t1".into(), left: 110 }]);
        block_on(paid(&db, "tailscode", "t1", 500)).unwrap();
        block_on(owe(&db, "tailscode", ANN, "t2", 21, NOW)).unwrap();
        let person = block_on(read(&db, "tailscode", ANN)).unwrap();
        assert_eq!((person.owed, person.packs_closed()), (21, true));
    }

    #[test]
    fn a_deleted_account_takes_everything_with_it_but_a_closing_for_good() {
        let db = LocalD1::migrated();
        block_on(consent(&db, "tailscode", ANN, 1, NOW)).unwrap();
        block_on(owe(&db, "tailscode", ANN, "t1", 210, NOW)).unwrap();
        let grave = Closing { app_id: strikes::EVERYWHERE.into(), until: None, for_good: true, reason: "child".into() };
        block_on(strikes::shut(&db, ANN, &grave, strikes::BY_GUARD, NOW)).unwrap();
        block_on(strikes::shut(&db, BEN, &Closing { app_id: "tailscode".into(), for_good: false, ..grave.clone() }, strikes::BY_GUARD, NOW)).unwrap();
        block_on(erase(&db, ANN)).unwrap();
        block_on(erase(&db, BEN)).unwrap();
        assert_eq!(block_on(read(&db, "tailscode", ANN)).unwrap(), Person::default());
        assert!(block_on(strikes::closing(&db, "pixie", ANN, NOW)).unwrap().unwrap().for_good);
        assert_eq!(block_on(strikes::closing(&db, "tailscode", BEN, NOW)).unwrap(), None);
    }

    #[test]
    fn leaving_one_app_takes_its_refusals_and_leaves_what_a_midgar_id_has_elsewhere() {
        let db = LocalD1::migrated();
        let stop = Stop { stage: Stage::Before, reason: Reason::Sexual, clear: true, for_good: false };
        let alone = "user:carl";
        for (id, app_id, person) in [("a", "pixie", ANN), ("b", "tailscode", ANN), ("c", "pixie", alone)] {
            let note = strikes::note(id, app_id, person, &stop, NOW);
            db.run(&note.sql, &note.params);
            block_on(consent(&db, app_id, person, 1, NOW)).unwrap();
        }
        block_on(leave(&db, "pixie", ANN)).unwrap();
        block_on(leave(&db, "pixie", alone)).unwrap();
        let left = block_on(db.rows("SELECT id FROM picture_refusals", &[])).unwrap();
        assert_eq!(left.iter().filter_map(|row| text(row, "id")).collect::<Vec<_>>(), ["b"]);
        assert_eq!(block_on(read(&db, "tailscode", ANN)).unwrap().consent, 1);
        assert_eq!(block_on(read(&db, "pixie", alone)).unwrap(), Person::default());
    }

    #[test]
    fn a_merge_carries_debts_the_free_start_and_the_harder_closing_over() {
        let db = LocalD1::migrated();
        block_on(decide_welcome(&db, "tailscode", ANN, Some(5), NOW)).unwrap();
        block_on(consent(&db, "tailscode", BEN, 1, NOW)).unwrap();
        block_on(owe(&db, "tailscode", ANN, "t1", 210, NOW)).unwrap();
        let here = |until, for_good| Closing { app_id: "tailscode".into(), until, for_good, reason: "sexual".into() };
        block_on(strikes::shut(&db, ANN, &here(None, false), strikes::BY_GUARD, NOW)).unwrap();
        block_on(strikes::shut(&db, BEN, &here(Some(NOW + 9), false), strikes::BY_GUARD, NOW)).unwrap();
        for _ in 0..2 {
            block_on(merge(&db, ANN, BEN)).unwrap();
        }
        let ben = block_on(read(&db, "tailscode", BEN)).unwrap();
        assert_eq!((ben.consent, ben.welcomed, ben.owed), (1, Some(true), 210));
        assert_eq!(block_on(strikes::closing(&db, "tailscode", BEN, NOW + 999)).unwrap().unwrap().until, None);
        assert_eq!(block_on(strikes::closing(&db, "tailscode", ANN, NOW)).unwrap(), None);
    }
}
