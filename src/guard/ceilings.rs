//! What a day's pictures may cost. Money is reserved before a model is asked and corrected once it is known what the
//! picture cost, so pictures under way count too. There are three levels, each holding everything the one before it holds:
//! what is free, what is given (free and Pro's), and everything. What is free runs out first and what was bought last, so
//! somebody who farms free pictures cannot take away what somebody else paid for. Purchases that cost nothing have a small
//! level of their own.

use super::jobs::JobRef;
use super::policy::{micro, Ceilings};
use crate::error::AppError;
use crate::wallet::d1::{int, D1Exec, Stmt};
use crate::wallet::Val;

/// Who a picture is for, as far as the day's money goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Free,
    Given,
    Bought,
    Sandbox,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Free => "free",
            Class::Given => "given",
            Class::Bought => "bought",
            Class::Sandbox => "sandbox",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        [Class::Free, Class::Given, Class::Bought, Class::Sandbox].into_iter().find(|class| class.as_str() == name)
    }

    /// The levels it counts against, narrowest first.
    fn levels(self) -> &'static [Level] {
        match self {
            Class::Free => &[Level::Free, Level::Given, Level::All],
            Class::Given => &[Level::Given, Level::All],
            Class::Bought => &[Level::All],
            Class::Sandbox => &[Level::Sandbox, Level::All],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Free,
    Given,
    All,
    Sandbox,
}

impl Level {
    pub const ALL: [Level; 4] = [Level::Free, Level::Given, Level::All, Level::Sandbox];

    pub fn as_str(self) -> &'static str {
        match self {
            Level::Free => "free",
            Level::Given => "given",
            Level::All => "all",
            Level::Sandbox => "sandbox",
        }
    }

    pub fn of(self, ceilings: &Ceilings) -> i64 {
        micro(match self {
            Level::Free => ceilings.free,
            Level::Given => ceilings.given,
            Level::All => ceilings.all,
            Level::Sandbox => ceilings.sandbox,
        })
    }

    /// The name the level's day is kept under in `provider_spend`.
    pub fn row(self, app_id: &str) -> String {
        format!("pictures:{app_id}:{}", self.as_str())
    }
}

/// A level that has just passed half of what it holds, which somebody should hear of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HalfSpent {
    pub level: Level,
    pub spent: i64,
    pub ceiling: i64,
}

/// What reserving came to: room for it, with the levels that passed their half, or no room.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserved {
    Yes(Vec<HalfSpent>),
    Full,
}

const JOB: &str = "app_id = ?1 AND person = ?2 AND job_key = ?3 AND attempt = ?4";

/// Reserves what a picture may cost on every level it counts against, all of them or none. The job's own row says what
/// is reserved, written in the same transaction, so nothing can be reserved and forgotten, nor twice: it stands there as
/// less than nothing while the levels are added to, which only this very transaction sees.
pub async fn reserve(db: &impl D1Exec, job: &JobRef<'_>, class: Class, cost: i64, day: &str, ceilings: &Ceilings) -> Result<Reserved, AppError> {
    let levels = class.levels();
    let rows: Vec<String> = levels.iter().map(|level| level.row(job.app_id)).collect();
    let mut decide = format!(
        "UPDATE picture_jobs SET spend_held = -?5, spend_day = ?6, class = ?7 WHERE {JOB} AND state = 'painting' AND spend_held = 0"
    );
    let mut params = job.params();
    params.extend([cost.into(), day.into(), class.as_str().into()]);
    for (level, row) in levels.iter().zip(&rows) {
        let at = params.len();
        decide.push_str(&format!(
            " AND COALESCE((SELECT micro_usd FROM provider_spend WHERE day = ?6 AND provider = ?{}), 0) + ?5 <= ?{}",
            at + 1,
            at + 2
        ));
        params.extend([row.as_str().into(), level.of(ceilings).into()]);
    }
    let mut batch = vec![Stmt { sql: decide, params }];
    for row in &rows {
        let mut params = job.params();
        params.extend([cost.into(), day.into(), row.as_str().into()]);
        batch.push(Stmt::new(
            &format!(
                "INSERT INTO provider_spend (day, provider, micro_usd, calls)
                 SELECT ?6, ?7, ?5, 1 WHERE EXISTS (SELECT 1 FROM picture_jobs WHERE {JOB} AND spend_held = -?5 AND spend_day = ?6)
                 ON CONFLICT(day, provider) DO UPDATE SET micro_usd = micro_usd + excluded.micro_usd, calls = calls + 1"
            ),
            params,
        ));
    }
    batch.push(Stmt::new(&format!("UPDATE picture_jobs SET spend_held = -spend_held WHERE {JOB} AND spend_held < 0"), job.params()));
    let changed = db.batch_changes(&batch).await?;
    if changed.first() != Some(&1) {
        return Ok(Reserved::Full);
    }
    Ok(Reserved::Yes(half_spent(db, levels, job.app_id, day, cost, ceilings).await))
}

/// The levels this reservation carried over their half. Reading them is for an alert only, so a failure is no news.
async fn half_spent(db: &impl D1Exec, levels: &[Level], app_id: &str, day: &str, cost: i64, ceilings: &Ceilings) -> Vec<HalfSpent> {
    let mut found = Vec::new();
    for level in levels {
        let Ok(spent) = crate::spend::spent(db, &level.row(app_id), day).await else { continue };
        let (spent, ceiling) = (spent as i64, level.of(ceilings));
        if spent * 2 >= ceiling && (spent - cost) * 2 < ceiling {
            found.push(HalfSpent { level: *level, spent, ceiling });
        }
    }
    found
}

/// The statements that put what a job really cost in place of what was reserved for it: its `micro_usd`, which is zero
/// for one that made nothing. Run again they change nothing.
pub fn settle(job: &JobRef<'_>, class: Class) -> Vec<Stmt> {
    let mut batch: Vec<Stmt> = class
        .levels()
        .iter()
        .map(|level| {
            let mut params = job.params();
            params.push(level.row(job.app_id).into());
            Stmt::new(
                &format!(
                    "UPDATE provider_spend
                     SET micro_usd = MAX(0, micro_usd + (SELECT micro_usd - spend_held FROM picture_jobs WHERE {JOB}))
                     WHERE provider = ?5 AND day = (SELECT spend_day FROM picture_jobs WHERE {JOB} AND spend_held > 0)"
                ),
                params,
            )
        })
        .collect();
    batch.push(Stmt::new(&format!("UPDATE picture_jobs SET spend_held = 0 WHERE {JOB}"), job.params()));
    batch
}

/// What each level has spent on a day, for the balance and the operator.
pub async fn spent(db: &impl D1Exec, app_id: &str, day: &str) -> Result<Vec<(Level, i64)>, AppError> {
    let rows = db
        .rows(
            "SELECT provider, micro_usd FROM provider_spend WHERE day = ?1 AND provider IN (?2, ?3, ?4, ?5)",
            &std::iter::once(Val::from(day)).chain(Level::ALL.iter().map(|level| level.row(app_id).into())).collect::<Vec<Val>>(),
        )
        .await?;
    Ok(Level::ALL
        .into_iter()
        .map(|level| {
            let row = rows.iter().find(|row| crate::wallet::d1::text(row, "provider") == Some(level.row(app_id).as_str()));
            (level, row.and_then(|row| int(row, "micro_usd")).unwrap_or(0))
        })
        .collect())
}

/// Whether the narrowest thing a person of this class could ask for still has room today.
pub fn has_room(spent: &[(Level, i64)], class: Class, cost: i64, ceilings: &Ceilings) -> bool {
    class.levels().iter().all(|level| {
        let used = spent.iter().find(|(name, _)| name == level).map_or(0, |(_, used)| *used);
        used + cost <= level.of(ceilings)
    })
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::guard::jobs::tests::painting;
    use crate::wallet::testing::LocalD1;
    use futures::executor::block_on;

    const DAY: &str = "2026-12-29";

    fn small() -> Ceilings {
        Ceilings { free: 0.1, given: 0.2, all: 0.3, sandbox: 0.05 }
    }

    fn take(db: &LocalD1, person: &str, class: Class, cost: i64) -> Reserved {
        painting(db, person, "job");
        block_on(reserve(db, &JobRef { app_id: "tailscode", person, key: "job", attempt: 1 }, class, cost, DAY, &small())).unwrap()
    }

    fn level(db: &LocalD1, level: Level) -> i64 {
        block_on(crate::spend::spent(db, &level.row("tailscode"), DAY)).unwrap() as i64
    }

    #[test]
    fn free_pictures_run_out_first_and_bought_ones_last() {
        let db = LocalD1::migrated();
        assert!(matches!(take(&db, "a", Class::Free, 60_000), Reserved::Yes(_)));
        assert_eq!(take(&db, "b", Class::Free, 60_000), Reserved::Full);
        assert!(matches!(take(&db, "c", Class::Given, 60_000), Reserved::Yes(_)));
        assert!(matches!(take(&db, "d", Class::Bought, 60_000), Reserved::Yes(_)));
        assert_eq!((level(&db, Level::Free), level(&db, Level::Given), level(&db, Level::All)), (60_000, 120_000, 180_000));
        assert_eq!(take(&db, "e", Class::Given, 90_000), Reserved::Full);
        assert!(matches!(take(&db, "f", Class::Bought, 90_000), Reserved::Yes(_)));
        assert_eq!(take(&db, "g", Class::Bought, 90_000), Reserved::Full);
    }

    #[test]
    fn what_was_refused_reserves_nothing_anywhere() {
        let db = LocalD1::migrated();
        assert_eq!(take(&db, "a", Class::Free, 250_000), Reserved::Full);
        assert_eq!((level(&db, Level::Free), level(&db, Level::Given), level(&db, Level::All)), (0, 0, 0));
        assert_eq!(db.int("SELECT spend_held FROM picture_jobs WHERE person = 'a'", &[]), 0);
    }

    #[test]
    fn asking_twice_reserves_once() {
        let db = LocalD1::migrated();
        take(&db, "a", Class::Free, 40_000);
        let job = JobRef { app_id: "tailscode", person: "a", key: "job", attempt: 1 };
        assert_eq!(block_on(reserve(&db, &job, Class::Free, 40_000, DAY, &small())).unwrap(), Reserved::Full);
        assert_eq!((level(&db, Level::Free), level(&db, Level::All)), (40_000, 40_000));
        assert_eq!(db.int("SELECT spend_held FROM picture_jobs WHERE person = 'a'", &[]), 40_000);
    }

    #[test]
    fn purchases_that_cost_nothing_have_a_small_level_of_their_own() {
        let db = LocalD1::migrated();
        assert!(matches!(take(&db, "a", Class::Sandbox, 40_000), Reserved::Yes(_)));
        assert_eq!(take(&db, "b", Class::Sandbox, 40_000), Reserved::Full);
        assert!(matches!(take(&db, "c", Class::Bought, 40_000), Reserved::Yes(_)));
        assert_eq!(level(&db, Level::Free), 0);
    }

    #[test]
    fn passing_half_is_told_once_for_each_level() {
        let db = LocalD1::migrated();
        let Reserved::Yes(first) = take(&db, "a", Class::Free, 40_000) else { panic!() };
        assert!(first.is_empty());
        let Reserved::Yes(second) = take(&db, "b", Class::Free, 20_000) else { panic!() };
        assert_eq!(second.iter().map(|half| half.level).collect::<Vec<_>>(), [Level::Free]);
        let Reserved::Yes(third) = take(&db, "c", Class::Free, 20_000) else { panic!() };
        assert!(third.iter().all(|half| half.level != Level::Free));
    }

    #[test]
    fn settling_puts_the_real_cost_in_place_of_the_reserved_one_however_often_it_runs() {
        let db = LocalD1::migrated();
        take(&db, "a", Class::Free, 60_000);
        db.run("UPDATE picture_jobs SET micro_usd = 33600 WHERE person = 'a'", &[]);
        let job = JobRef { app_id: "tailscode", person: "a", key: "job", attempt: 1 };
        for _ in 0..3 {
            block_on(db.batch(&settle(&job, Class::Free))).unwrap();
        }
        assert_eq!((level(&db, Level::Free), level(&db, Level::Given), level(&db, Level::All)), (33_600, 33_600, 33_600));
        take(&db, "b", Class::Bought, 60_000);
        block_on(db.batch(&settle(&JobRef { person: "b", ..job }, Class::Bought))).unwrap();
        assert_eq!((level(&db, Level::Free), level(&db, Level::All)), (33_600, 33_600));
    }

    #[test]
    fn the_balance_can_tell_a_full_day_before_anybody_asks() {
        let spent = vec![(Level::Free, 90_000), (Level::Given, 90_000), (Level::All, 90_000)];
        assert!(!has_room(&spent, Class::Free, 42_000, &small()));
        assert!(has_room(&spent, Class::Given, 42_000, &small()));
        assert!(has_room(&[], Class::Free, 42_000, &small()));
    }
}
