//! Who is shut out of cloud pictures and why. A refusal is written down with its rule and never with its words. Three
//! clear ones in 24 hours, or ten of any kind, shut a person out until the same time tomorrow; ten clear ones in 30 days
//! until somebody has looked; and one that is sure of a child in something sexual at once, for good and in every app.

use super::check::{Reason, Stop};
use super::policy::Strikes;
use crate::error::AppError;
use crate::wallet::d1::{int, text, D1Exec, Stmt};

pub const DAY: i64 = 86_400;
const MONTH: i64 = 30 * DAY;

/// How long a refusal is remembered.
pub const KEPT: i64 = 90 * DAY;

/// Every app of mine.
pub const EVERYWHERE: &str = "*";

/// The guard's own hand, beside Marcus's and that of a device already shut out.
pub const BY_GUARD: &str = "guard";
pub const BY_DEVICE: &str = "device";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Closing {
    pub app_id: String,
    pub until: Option<i64>,
    pub for_good: bool,
    pub reason: String,
}

/// How often somebody was refused: clearly and at all in the last 24 hours, and clearly in the last 30 days.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Count {
    pub clear_today: i64,
    pub any_today: i64,
    pub clear_this_month: i64,
}

/// What a refusal comes to for the person, given how often it happened with this one counted.
pub fn verdict(app_id: &str, stop: &Stop, count: Count, strikes: Strikes, now: i64) -> Option<Closing> {
    let reason = stop.reason.as_str().to_string();
    if stop.for_good {
        return Some(Closing { app_id: EVERYWHERE.to_string(), until: None, for_good: true, reason });
    }
    let here = |until, reason| Some(Closing { app_id: app_id.to_string(), until, for_good: false, reason });
    if count.clear_this_month >= strikes.clear_a_month {
        return here(None, reason);
    }
    if count.clear_today >= strikes.clear_a_day {
        return here(Some(now + DAY), reason);
    }
    if count.any_today >= strikes.any_a_day {
        return here(Some(now + DAY), "many".to_string());
    }
    None
}

/// The statement that writes a refusal down once, however often it is run for the same `id`.
pub fn note(id: &str, app_id: &str, person: &str, stop: &Stop, now: i64) -> Stmt {
    Stmt::new(
        "INSERT OR IGNORE INTO picture_refusals (id, app_id, person, at, stage, reason, clear) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        vec![
            id.into(),
            app_id.into(),
            person.into(),
            now.into(),
            stop.stage.as_str().into(),
            stop.reason.as_str().into(),
            i64::from(stop.clear).into(),
        ],
    )
}

/// The refusals since the last time somebody opened Cloud for this person by hand, which starts the count over.
pub async fn count(db: &impl D1Exec, app_id: &str, person: &str, now: i64) -> Result<Count, AppError> {
    let rows = db
        .rows(
            "SELECT COALESCE(SUM(clear AND at > ?3), 0) AS clear_today, COALESCE(SUM(at > ?3), 0) AS any_today,
                    COALESCE(SUM(clear), 0) AS clear_this_month
             FROM picture_refusals
             WHERE person = ?1 AND app_id = ?2 AND at > ?4
               AND at > COALESCE((SELECT MAX(at) FROM picture_guard_log WHERE person = ?1 AND what = 'open'), 0)",
            &[person.into(), app_id.into(), (now - DAY).into(), (now - MONTH).into()],
        )
        .await?;
    let of = |name: &str| rows.first().and_then(|row| int(row, name)).unwrap_or(0);
    Ok(Count { clear_today: of("clear_today"), any_today: of("any_today"), clear_this_month: of("clear_this_month") })
}

/// The closing that holds for a person in an app now, the hardest one first.
pub async fn closing(db: &impl D1Exec, app_id: &str, person: &str, now: i64) -> Result<Option<Closing>, AppError> {
    let rows = db
        .rows(
            "SELECT app_id, until, for_good, reason FROM picture_closings
             WHERE person = ?1 AND app_id IN (?2, '*') AND (until IS NULL OR until > ?3)
             ORDER BY for_good DESC, until IS NULL DESC, until DESC LIMIT 1",
            &[person.into(), app_id.into(), now.into()],
        )
        .await?;
    Ok(rows.first().map(|row| Closing {
        app_id: text(row, "app_id").unwrap_or_default().to_string(),
        until: int(row, "until"),
        for_good: int(row, "for_good") == Some(1),
        reason: text(row, "reason").unwrap_or_default().to_string(),
    }))
}

/// Shuts a person out. A closing that is harder than this one stays as it is.
pub async fn shut(db: &impl D1Exec, person: &str, closing: &Closing, by: &str, now: i64) -> Result<(), AppError> {
    let until = closing.until.map_or(crate::wallet::Val::Null, crate::wallet::Val::Int);
    db.exec(
        "INSERT INTO picture_closings (person, app_id, until, for_good, reason, by_whom, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(person, app_id) DO UPDATE SET until = excluded.until, for_good = excluded.for_good, reason = excluded.reason,
             by_whom = excluded.by_whom, at = excluded.at
         WHERE excluded.for_good > for_good
            OR (excluded.for_good = for_good AND until IS NOT NULL AND (excluded.until IS NULL OR excluded.until > until))",
        &[
            person.into(),
            closing.app_id.as_str().into(),
            until,
            i64::from(closing.for_good).into(),
            closing.reason.as_str().into(),
            by.into(),
            now.into(),
        ],
    )
    .await?;
    Ok(())
}

/// Forgets refusals older than `KEPT` and closings that are over, and returns how many rows went.
pub async fn forget(db: &impl D1Exec, now: i64) -> Result<u64, AppError> {
    let refusals = db.exec("DELETE FROM picture_refusals WHERE at < ?1", &[(now - KEPT).into()]).await?;
    let closings = db.exec("DELETE FROM picture_closings WHERE until IS NOT NULL AND until < ?1", &[(now - DAY).into()]).await?;
    Ok(refusals + closings)
}

/// The reason a stored refusal was answered with.
pub fn reason_of(name: Option<&str>) -> Reason {
    name.and_then(Reason::parse).unwrap_or(Reason::Unclear)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::guard::check::Stage;
    use crate::wallet::testing::LocalD1;
    use futures::executor::block_on;

    const NOW: i64 = 1_798_000_000;
    const EVE: &str = "0f3ab5c0-0000-4000-8000-000000000001";

    fn stop(reason: Reason, clear: bool) -> Stop {
        Stop { stage: Stage::Before, reason, clear, for_good: false }
    }

    fn refuse(db: &LocalD1, stop: Stop, at: i64) -> Option<Closing> {
        block_on(db.batch(&[note(&uuid::Uuid::new_v4().to_string(), "tailscode", EVE, &stop, at)])).unwrap();
        let count = block_on(count(db, "tailscode", EVE, at)).unwrap();
        let closing = verdict("tailscode", &stop, count, Strikes::default(), at);
        if let Some(closing) = &closing {
            block_on(shut(db, EVE, closing, BY_GUARD, at)).unwrap();
        }
        closing
    }

    #[test]
    fn three_clear_ones_shut_until_the_same_time_tomorrow() {
        let db = LocalD1::migrated();
        assert_eq!(refuse(&db, stop(Reason::Sexual, true), NOW), None);
        assert_eq!(refuse(&db, stop(Reason::Sexual, true), NOW + 60), None);
        let closing = refuse(&db, stop(Reason::Sexual, true), NOW + 120).unwrap();
        assert_eq!((closing.until, closing.for_good, closing.reason.as_str()), (Some(NOW + 120 + DAY), false, "sexual"));
        let holds = |at| block_on(super::closing(&db, "tailscode", EVE, at)).unwrap();
        assert!(holds(NOW + DAY).is_some());
        assert_eq!(holds(NOW + 120 + DAY), None);
        assert_eq!(block_on(super::closing(&db, "pixie", EVE, NOW + 200)).unwrap(), None);
    }

    #[test]
    fn unclear_ones_only_count_by_their_number() {
        let db = LocalD1::migrated();
        for n in 0..9 {
            assert_eq!(refuse(&db, Stop::by_provider(Reason::Unclear), NOW + n), None, "{n}");
        }
        let closing = refuse(&db, Stop::by_provider(Reason::Unclear), NOW + 10).unwrap();
        assert_eq!((closing.until, closing.reason.as_str()), (Some(NOW + 10 + DAY), "many"));
    }

    #[test]
    fn ten_clear_ones_in_thirty_days_shut_until_it_is_looked_at_and_opening_starts_over() {
        let db = LocalD1::migrated();
        for n in 0..9 {
            assert_eq!(refuse(&db, stop(Reason::Violence, true), NOW + n * 2 * DAY), None, "{n}");
        }
        let last = NOW + 18 * DAY;
        assert_eq!(refuse(&db, stop(Reason::Violence, true), last).unwrap().until, None);
        assert!(block_on(super::closing(&db, "tailscode", EVE, last + 300 * DAY)).unwrap().is_some());
        db.run("DELETE FROM picture_closings", &[]);
        db.run(
            "INSERT INTO picture_guard_log (id, at, app_id, person, what, by_whom) VALUES ('1', ?1, 'tailscode', ?2, 'open', 'marcus')",
            &[(last + 5).into(), EVE.into()],
        );
        assert_eq!(refuse(&db, stop(Reason::Violence, true), last + 10), None);
    }

    #[test]
    fn a_child_shuts_every_app_for_good_and_nothing_softer_changes_that() {
        let db = LocalD1::migrated();
        let grave = Stop { for_good: true, ..stop(Reason::Child, true) };
        assert_eq!(refuse(&db, grave, NOW).unwrap().app_id, EVERYWHERE);
        let softer = Closing { app_id: EVERYWHERE.into(), until: Some(NOW + 5), for_good: false, reason: "many".into() };
        block_on(shut(&db, EVE, &softer, BY_GUARD, NOW + 1)).unwrap();
        for app in ["tailscode", "pixie", "dreameater"] {
            let holds = block_on(super::closing(&db, app, EVE, NOW + 5000 * DAY)).unwrap().unwrap();
            assert!(holds.for_good && holds.until.is_none(), "{app}");
        }
    }

    #[test]
    fn a_refusal_is_written_once_and_forgotten_after_ninety_days_while_a_closing_for_good_stays() {
        let db = LocalD1::migrated();
        let once = note("job:1", "tailscode", EVE, &stop(Reason::Sexual, true), NOW);
        block_on(db.batch(&[once.clone(), once])).unwrap();
        assert_eq!(db.int("SELECT COUNT(*) FROM picture_refusals", &[]), 1);
        let grave = Closing { app_id: EVERYWHERE.into(), until: None, for_good: true, reason: "child".into() };
        block_on(shut(&db, EVE, &grave, BY_GUARD, NOW)).unwrap();
        block_on(forget(&db, NOW + KEPT)).unwrap();
        assert_eq!(db.int("SELECT COUNT(*) FROM picture_refusals", &[]), 1);
        block_on(forget(&db, NOW + KEPT + 1)).unwrap();
        assert_eq!(db.int("SELECT COUNT(*) FROM picture_refusals", &[]), 0);
        assert_eq!(db.int("SELECT COUNT(*) FROM picture_closings", &[]), 1);
    }
}
