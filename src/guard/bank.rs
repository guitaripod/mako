//! Pictures a person has without buying them one by one: a subscription's, twenty for each month it is paid for with
//! what was not used kept up to sixty, or a tenant's older allowances by the week or the day (`edits.rs`). A
//! subscription's bank belongs to its original transaction, so going from the month to the year brings no second first
//! helping, and a subscription that lapsed finds its pictures again when it comes back.

use chrono::{DateTime, Months, Utc};

use super::jobs::JobRef;
use super::policy::MonthlyPlan;
use crate::edits::Bucket;
use crate::error::AppError;
use crate::wallet::d1::{int, text, D1Exec, Stmt};

/// Where a helping of pictures comes from, as a job's row names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A subscription, by its original transaction.
    Plan(String),
    /// The Max picture everybody new gets once, in the row of whoever the job is for.
    Taste,
    /// A week or a day of a tenant's older allowance.
    Allowance { bucket: Bucket, period: String, user_id: String },
}

impl Source {
    pub fn name(&self) -> String {
        match self {
            Source::Plan(original) => format!("plan:{original}"),
            Source::Taste => "taste:".to_string(),
            Source::Allowance { bucket, period, user_id } => format!("{}:{period}:{user_id}", bucket.key()),
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        let (kind, rest) = name.split_once(':')?;
        if kind == "plan" {
            return Some(Source::Plan(rest.to_string()));
        }
        if kind == "taste" {
            return Some(Source::Taste);
        }
        let bucket = Bucket::parse(kind)?;
        let (period, user_id) = rest.split_once(':')?;
        Some(Source::Allowance { bucket, period: period.to_string(), user_id: user_id.to_string() })
    }
}

/// What a person has beside the pictures in their wallet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Helping {
    pub source: Source,
    pub left: i64,
    /// The most there can be: what a plan keeps, or what the allowance is.
    pub limit: i64,
    /// It came from a purchase that cost nothing.
    pub sandbox: bool,
    /// It is shown rather than sold: the ceiling for what is free holds for it.
    pub free: bool,
    /// Only a picture of the Max tier can use it.
    pub for_max: bool,
    /// When the next ones come, where they come by themselves.
    pub next_at: Option<i64>,
}

/// A bank and when its next helping comes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bank {
    pub pictures: i64,
    pub granted_through: i64,
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(seconds, 0).unwrap_or_default()
}

fn after_months(from: i64, months: u32) -> i64 {
    at(from).checked_add_months(Months::new(months)).map_or(i64::MAX, |then| then.timestamp())
}

impl Bank {
    pub fn next_at(self) -> i64 {
        after_months(self.granted_through, 1)
    }

    /// The bank with every whole month since the last helping added, up to what is kept.
    pub fn brought_up(self, plan: &MonthlyPlan, now: i64) -> Self {
        let mut months = 0;
        while months < 1200 && after_months(self.granted_through, months + 1) <= now {
            months += 1;
        }
        if months == 0 {
            return self;
        }
        let grown = self.pictures + plan.pictures * months as i64;
        Self { pictures: grown.min(plan.keep.max(self.pictures)), granted_through: after_months(self.granted_through, months) }
    }
}

/// How often a bank that changed under its reader is read again.
const ATTEMPTS: usize = 4;

/// The bank of an active subscription, brought up to date: opened with a first helping the first time it is seen.
pub async fn of_plan(db: &impl D1Exec, app_id: &str, person: &str, original: &str, plan: &MonthlyPlan, now: i64) -> Result<Bank, AppError> {
    db.exec(
        "INSERT OR IGNORE INTO picture_banks (app_id, source, kind, person, pictures, granted_through) VALUES (?1, ?2, 'monthly', ?3, ?4, ?5)",
        &[app_id.into(), original.into(), person.into(), plan.pictures.into(), now.into()],
    )
    .await?;
    for _ in 0..ATTEMPTS {
        let rows = db
            .rows("SELECT pictures, granted_through, person FROM picture_banks WHERE app_id = ?1 AND source = ?2", &[app_id.into(), original.into()])
            .await?;
        let row = rows.first().ok_or_else(|| AppError::InternalError("a picture bank vanished".to_string()))?;
        let stood = Bank { pictures: int(row, "pictures").unwrap_or(0), granted_through: int(row, "granted_through").unwrap_or(now) };
        let current = stood.brought_up(plan, now);
        if current == stood && text(row, "person") == Some(person) {
            return Ok(stood);
        }
        let changed = db
            .exec(
                "UPDATE picture_banks SET pictures = ?3, granted_through = ?4, person = ?7
                 WHERE app_id = ?1 AND source = ?2 AND pictures = ?5 AND granted_through = ?6",
                &[
                    app_id.into(),
                    original.into(),
                    current.pictures.into(),
                    current.granted_through.into(),
                    stood.pictures.into(),
                    stood.granted_through.into(),
                    person.into(),
                ],
            )
            .await?;
        if changed > 0 {
            return Ok(current);
        }
    }
    Err(AppError::InternalError("a picture bank kept changing".to_string()))
}

/// Whether a person was ever seen with a subscription here, which tells an outage of the ledger from having none.
pub async fn has_plan(db: &impl D1Exec, app_id: &str, person: &str) -> Result<bool, AppError> {
    let rows = db
        .rows("SELECT 1 AS found FROM picture_banks WHERE app_id = ?1 AND person = ?2 AND kind = 'monthly' LIMIT 1", &[app_id.into(), person.into()])
        .await?;
    Ok(!rows.is_empty())
}

/// Whether a single payment brought its pictures already.
pub async fn was_opened(db: &impl D1Exec, app_id: &str, original: &str) -> Result<bool, AppError> {
    let rows = db
        .rows("SELECT 1 AS found FROM picture_banks WHERE app_id = ?1 AND source = ?2 AND kind = 'once'", &[app_id.into(), original.into()])
        .await?;
    Ok(!rows.is_empty())
}

/// Writes down that a single payment brings its pictures. True the first time.
pub async fn open_once(db: &impl D1Exec, app_id: &str, person: &str, original: &str, pictures: i64, now: i64) -> Result<bool, AppError> {
    let changed = db
        .exec(
            "INSERT OR IGNORE INTO picture_banks (app_id, source, kind, person, pictures, granted_through) VALUES (?1, ?2, 'once', ?3, ?4, ?5)",
            &[app_id.into(), original.into(), person.into(), pictures.into(), now.into()],
        )
        .await?;
    Ok(changed > 0)
}

const JOB: &str = "app_id = ?1 AND person = ?2 AND job_key = ?3 AND attempt = ?4";

/// Takes `units` of a helping for a job, all of them or none, and once however often it is asked for. The job's row says
/// so in the same transaction: as less than nothing while the taking is decided, which only this very transaction sees.
pub async fn hold(db: &impl D1Exec, job: &JobRef<'_>, helping: &Helping, units: i64) -> Result<bool, AppError> {
    if units <= 0 {
        return Ok(true);
    }
    let mut decide = job.params();
    decide.extend([units.into(), helping.source.name().into()]);
    let mark = format!("UPDATE picture_jobs SET bank_held = -?5, bank = ?6 WHERE {JOB} AND state = 'painting' AND bank_held = 0");
    let mut take = job.params();
    take.push(units.into());
    let is_held = format!("EXISTS (SELECT 1 FROM picture_jobs WHERE {JOB} AND bank_held = -?5)");
    let mut batch = match &helping.source {
        Source::Plan(original) => {
            decide.push(original.as_str().into());
            take.push(original.as_str().into());
            vec![
                Stmt { sql: format!("{mark} AND COALESCE((SELECT pictures FROM picture_banks WHERE app_id = ?1 AND source = ?7), 0) >= ?5"), params: decide },
                Stmt { sql: format!("UPDATE picture_banks SET pictures = pictures - ?5 WHERE app_id = ?1 AND source = ?6 AND {is_held}"), params: take },
            ]
        }
        Source::Taste => vec![
            Stmt { sql: format!("{mark} AND COALESCE((SELECT taste FROM picture_people WHERE app_id = ?1 AND person = ?2), 0) >= ?5"), params: decide },
            Stmt { sql: format!("UPDATE picture_people SET taste = taste - ?5 WHERE app_id = ?1 AND person = ?2 AND {is_held}"), params: take },
        ],
        Source::Allowance { bucket, period, user_id } => {
            decide.extend([user_id.as_str().into(), bucket.key().into(), period.as_str().into(), helping.limit.into()]);
            take.extend([user_id.as_str().into(), bucket.key().into(), period.as_str().into()]);
            vec![
                Stmt {
                    sql: format!(
                        "{mark} AND COALESCE((SELECT used FROM edit_allowances WHERE app_id = ?1 AND user_id = ?7 AND bucket = ?8 AND period = ?9), 0) + ?5 <= ?10"
                    ),
                    params: decide,
                },
                Stmt {
                    sql: format!(
                        "INSERT INTO edit_allowances (app_id, user_id, bucket, period, used) SELECT ?1, ?6, ?7, ?8, ?5 WHERE {is_held}
                         ON CONFLICT(app_id, user_id, bucket, period) DO UPDATE SET used = used + excluded.used"
                    ),
                    params: take,
                },
            ]
        }
    };
    batch.push(Stmt::new(&format!("UPDATE picture_jobs SET bank_held = -bank_held WHERE {JOB} AND bank_held < 0"), job.params()));
    Ok(db.batch_changes(&batch).await?.first() == Some(&1))
}

/// The statements that give back what a job still holds of its helping. Run again they change nothing.
pub fn give_back(job: &JobRef<'_>, source: &Source) -> Vec<Stmt> {
    let held = format!("(SELECT bank_held FROM picture_jobs WHERE {JOB})");
    let mut params = job.params();
    let back = match source {
        Source::Plan(original) => {
            params.push(original.as_str().into());
            Stmt { sql: format!("UPDATE picture_banks SET pictures = pictures + {held} WHERE app_id = ?1 AND source = ?5"), params }
        }
        Source::Taste => Stmt { sql: format!("UPDATE picture_people SET taste = taste + {held} WHERE app_id = ?1 AND person = ?2"), params },
        Source::Allowance { bucket, period, user_id } => {
            params.extend([user_id.as_str().into(), bucket.key().into(), period.as_str().into()]);
            Stmt {
                sql: format!("UPDATE edit_allowances SET used = MAX(0, used - {held}) WHERE app_id = ?1 AND user_id = ?5 AND bucket = ?6 AND period = ?7"),
                params,
            }
        }
    };
    vec![back, Stmt::new(&format!("UPDATE picture_jobs SET bank_held = 0 WHERE {JOB}"), job.params())]
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::guard::jobs::tests::painting;
    use crate::wallet::testing::LocalD1;
    use chrono::TimeZone;
    use futures::executor::block_on;

    fn plan() -> MonthlyPlan {
        MonthlyPlan { pictures: 20, keep: 60, products: vec!["p".into()] }
    }

    fn on(month: u32, day: u32) -> i64 {
        Utc.with_ymd_and_hms(2027, month, day, 12, 0, 0).unwrap().timestamp()
    }

    fn of(source: Source, left: i64, limit: i64) -> Helping {
        Helping { source, left, limit, sandbox: false, free: false, for_max: false, next_at: None }
    }

    #[test]
    fn a_bank_grows_by_twenty_for_each_whole_month_and_never_over_sixty() {
        let opened = Bank { pictures: 20, granted_through: on(1, 15) };
        assert_eq!(opened.brought_up(&plan(), on(2, 14)), opened);
        assert_eq!(opened.brought_up(&plan(), on(2, 15)), Bank { pictures: 40, granted_through: on(2, 15) });
        assert_eq!(opened.brought_up(&plan(), on(4, 20)), Bank { pictures: 60, granted_through: on(4, 15) });
        let empty = Bank { pictures: 0, granted_through: on(1, 15) };
        assert_eq!(empty.brought_up(&plan(), on(3, 16)).pictures, 40);
        assert_eq!(Bank { pictures: 0, granted_through: 0 }.brought_up(&plan(), on(9, 1)).pictures, 60);
        assert_eq!(opened.next_at(), on(2, 15));
    }

    #[test]
    fn a_clock_set_back_and_a_smaller_plan_take_nothing_away() {
        let bank = Bank { pictures: 55, granted_through: on(3, 1) };
        assert_eq!(bank.brought_up(&plan(), on(1, 1)), bank);
        let smaller = MonthlyPlan { keep: 30, ..plan() };
        assert_eq!(bank.brought_up(&smaller, on(4, 1)).pictures, 55);
    }

    #[test]
    fn the_first_sight_of_a_subscription_opens_one_bank_and_a_change_of_plan_opens_no_second() {
        let db = LocalD1::migrated();
        for _ in 0..3 {
            assert_eq!(block_on(of_plan(&db, "tailscode", "ann", "t1", &plan(), on(1, 15))).unwrap().pictures, 20);
        }
        assert_eq!(block_on(of_plan(&db, "tailscode", "ben", "t1", &plan(), on(2, 15))).unwrap().pictures, 40);
        assert_eq!(db.int("SELECT COUNT(*) FROM picture_banks", &[]), 1);
        assert!(block_on(has_plan(&db, "tailscode", "ben")).unwrap());
        assert!(!block_on(has_plan(&db, "tailscode", "ann")).unwrap());
    }

    #[test]
    fn a_helping_is_taken_whole_or_not_and_given_back_once() {
        let db = LocalD1::migrated();
        block_on(of_plan(&db, "tailscode", "ann", "t1", &plan(), on(1, 15))).unwrap();
        painting(&db, "ann", "job");
        let job = JobRef { app_id: "tailscode", person: "ann", key: "job", attempt: 1 };
        let helping = of(Source::Plan("t1".into()), 20, 60);
        assert!(!block_on(hold(&db, &job, &helping, 21)).unwrap());
        assert!(block_on(hold(&db, &job, &helping, 4)).unwrap());
        let bank = || db.int("SELECT pictures FROM picture_banks", &[]);
        assert_eq!(bank(), 16);
        assert!(!block_on(hold(&db, &job, &helping, 4)).unwrap());
        assert_eq!(bank(), 16);
        for _ in 0..3 {
            block_on(db.batch(&give_back(&job, &helping.source))).unwrap();
        }
        assert_eq!(bank(), 20);
    }

    #[test]
    fn the_free_max_picture_is_held_once_and_comes_back_when_nothing_was_painted() {
        let db = LocalD1::migrated();
        block_on(crate::guard::people::decide_welcome(&db, "tailscode", "ann", Some(5), on(1, 15))).unwrap();
        painting(&db, "ann", "a");
        let taste = of(Source::Taste, 5, 5);
        let left = || db.int("SELECT taste FROM picture_people WHERE person = 'ann'", &[]);
        let job = JobRef { app_id: "tailscode", person: "ann", key: "a", attempt: 1 };
        assert!(!block_on(hold(&db, &job, &taste, 6)).unwrap());
        assert!(block_on(hold(&db, &job, &taste, 5)).unwrap());
        assert!(!block_on(hold(&db, &job, &taste, 5)).unwrap());
        assert_eq!(left(), 0);
        for _ in 0..2 {
            block_on(db.batch(&give_back(&job, &Source::Taste))).unwrap();
        }
        assert_eq!(left(), 5);
    }

    #[test]
    fn an_older_allowance_is_held_the_same_way() {
        let db = LocalD1::migrated();
        painting(&db, "ann", "job");
        let job = JobRef { app_id: "tailscode", person: "ann", key: "job", attempt: 1 };
        let week = of(Source::Allowance { bucket: Bucket::Premium, period: "2026-12-28".into(), user_id: "u1".into() }, 60, 60);
        let used = || db.int("SELECT COALESCE(SUM(used), 0) FROM edit_allowances", &[]);
        assert!(!block_on(hold(&db, &job, &week, 61)).unwrap());
        assert_eq!(used(), 0);
        assert!(block_on(hold(&db, &job, &week, 60)).unwrap());
        assert_eq!(used(), 60);
        for _ in 0..2 {
            block_on(db.batch(&give_back(&job, &week.source))).unwrap();
        }
        assert_eq!(used(), 0);
    }

    #[test]
    fn a_source_reads_back_as_it_was_written() {
        for source in [
            Source::Plan("2000000123".into()),
            Source::Taste,
            Source::Allowance { bucket: Bucket::Runway, period: "2026-12-29".into(), user_id: "u:1".into() },
        ] {
            assert_eq!(Source::parse(&source.name()), Some(source));
        }
        assert_eq!(Source::parse("nothing"), None);
        assert_eq!(Source::parse("weekly:2026"), None);
    }
}
