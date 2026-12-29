//! One row for each picture asked for, under the name the app gave it. The row is a lease while the picture is painted,
//! says what is held for it (a plan's pictures, credits, the day's money) and keeps what came of it, so asking again
//! under the same name answers the same picture and a request that died halfway is cleaned up by whoever finds it.
//!
//! Everything that is taken is written into the row before or with the taking, and everything is given back under the
//! row's own name, so both can be repeated. A row leaves `painting` by one conditional update: only one of the request
//! and its finder ever settles it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::bank::{self, Source};
use super::ceilings::{self, Class};
use super::check::Stop;
use super::purse::Purse;
use super::strikes;
use crate::error::AppError;
use crate::providers::needs::Resolution;
use crate::wallet::d1::{int, text, D1Exec, Stmt};
use crate::wallet::Val;

/// How long a picture may go without a sign of life before it counts as lost.
pub const LEASE: i64 = 300;

/// How often a request that still works says so.
pub const HEARTBEAT: i64 = 60;

/// How long what came of a picture is remembered.
const KEPT: i64 = strikes::KEPT;

/// The most rows one sweep takes on.
const SWEEP: i64 = 50;

/// A picture's row and the attempt that works on it.
#[derive(Debug, Clone, Copy)]
pub struct JobRef<'a> {
    pub app_id: &'a str,
    pub person: &'a str,
    pub key: &'a str,
    pub attempt: i64,
}

impl JobRef<'_> {
    /// The row's name and attempt, the first four values of every statement about it.
    pub fn params(&self) -> Vec<Val> {
        vec![self.app_id.into(), self.person.into(), self.key.into(), self.attempt.into()]
    }

    /// The name the credits are taken under.
    pub fn hold_key(&self) -> String {
        format!("picture:{}:{}", self.key, self.attempt)
    }

    fn refusal_id(&self) -> String {
        format!("{}:{}:{}:{}", self.app_id, self.person, self.key, self.attempt)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Generation,
    Edit,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Generation => "generation",
            Kind::Edit => "edit",
        }
    }
}

/// What is asked for, as far as the row goes.
#[derive(Debug, Clone, Copy)]
pub struct Ask<'a> {
    pub app_id: &'a str,
    pub person: &'a str,
    pub user_id: &'a str,
    pub key: &'a str,
    /// The request without its name, hashed: the same name with other words is another request.
    pub hash: &'a str,
    pub kind: Kind,
    pub images: u32,
    pub resolution: Resolution,
    /// How many pictures of the balance one at 1K is in the tier asked for.
    pub weight: u32,
}

impl Ask<'_> {
    /// How many pictures of the balance it counts for.
    pub fn units(&self) -> i64 {
        i64::from(self.images) * i64::from(self.resolution.times()) * i64::from(self.weight)
    }

    /// The size as an app names it. The Max tier has the one, and it is the only one a picture of 1K counts for more in.
    fn size(&self) -> &'static str {
        if self.weight > 1 { MAX_SIZE } else { self.resolution.name() }
    }
}

/// One finished picture as the row remembers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Made {
    pub id: String,
    pub r2_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Painting,
    Returning,
    Done,
    Refused,
    Failed,
}

impl State {
    fn parse(name: &str) -> Self {
        match name {
            "painting" => State::Painting,
            "returning" => State::Returning,
            "done" => State::Done,
            "refused" => State::Refused,
            _ => State::Failed,
        }
    }
}

/// A picture's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub app_id: String,
    pub person: String,
    pub user_id: String,
    pub key: String,
    pub hash: String,
    pub state: State,
    pub attempt: i64,
    pub images: i64,
    pub units: i64,
    pub resolution: String,
    pub class: Option<Class>,
    pub lease_until: i64,
    pub started_at: i64,
    pub bank: Option<Source>,
    pub bank_held: i64,
    pub credits_held: i64,
    pub spend_held: i64,
    pub outcome: Option<String>,
    pub reason: Option<String>,
    pub pictures: Vec<Made>,
    pub served_by: Option<String>,
}

const COLUMNS: &str = "app_id, person, user_id, job_key, request_hash, state, attempt, images, units, resolution, class, lease_until,
    started_at, bank, bank_held, credits_held, spend_held, outcome, reason, pictures, served_by";

/// What the size of a Max picture is called, in a job and to the app that asked for it.
const MAX_SIZE: &str = "Max";

const JOB: &str = "app_id = ?1 AND person = ?2 AND job_key = ?3 AND attempt = ?4";

impl Job {
    fn read(row: &Value) -> Self {
        let word = |name: &str| text(row, name).unwrap_or_default().to_string();
        let number = |name: &str| int(row, name).unwrap_or(0);
        Self {
            app_id: word("app_id"),
            person: word("person"),
            user_id: word("user_id"),
            key: word("job_key"),
            hash: word("request_hash"),
            state: State::parse(&word("state")),
            attempt: number("attempt"),
            images: number("images"),
            units: number("units"),
            resolution: word("resolution"),
            class: text(row, "class").and_then(Class::parse),
            lease_until: number("lease_until"),
            started_at: number("started_at"),
            bank: text(row, "bank").and_then(Source::parse),
            bank_held: number("bank_held"),
            credits_held: number("credits_held"),
            spend_held: number("spend_held"),
            outcome: text(row, "outcome").map(str::to_string),
            reason: text(row, "reason").map(str::to_string),
            pictures: text(row, "pictures").and_then(|made| serde_json::from_str(made).ok()).unwrap_or_default(),
            served_by: text(row, "served_by").map(str::to_string),
        }
    }

    pub fn as_ref(&self) -> JobRef<'_> {
        JobRef { app_id: &self.app_id, person: &self.person, key: &self.key, attempt: self.attempt }
    }

    fn holds_something(&self) -> bool {
        self.bank_held > 0 || self.credits_held > 0 || self.spend_held > 0
    }

    fn is_lost(&self, now: i64) -> bool {
        self.state == State::Painting && self.lease_until <= now
    }
}

/// The row under a name.
pub async fn find(db: &impl D1Exec, app_id: &str, person: &str, key: &str) -> Result<Option<Job>, AppError> {
    let sql = format!("SELECT {COLUMNS} FROM picture_jobs WHERE app_id = ?1 AND person = ?2 AND job_key = ?3");
    Ok(db.rows(&sql, &[app_id.into(), person.into(), key.into()]).await?.first().map(Job::read))
}

async fn painting_now(db: &impl D1Exec, app_id: &str, person: &str) -> Result<Option<Job>, AppError> {
    let sql = format!("SELECT {COLUMNS} FROM picture_jobs WHERE app_id = ?1 AND person = ?2 AND state = 'painting'");
    Ok(db.rows(&sql, &[app_id.into(), person.into()]).await?.first().map(Job::read))
}

/// What asking for a picture by its name comes to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Begun {
    /// This request paints it, as the attempt named.
    Started(i64),
    /// It was painted before.
    Done(Job),
    /// It was refused before, and is again.
    Refused(Job),
    StillPainting,
    AlreadyPainting,
    KeyReused,
}

/// What a name already stands for, before anything is taken on: none for a new one and for one that may start again.
pub async fn standing(db: &impl D1Exec, ask: &Ask<'_>, now: i64) -> Result<Option<Begun>, AppError> {
    Ok(find(db, ask.app_id, ask.person, ask.key).await?.and_then(|job| answer_of(job, ask, now)))
}

fn answer_of(job: Job, ask: &Ask<'_>, now: i64) -> Option<Begun> {
    if job.hash != ask.hash {
        return Some(Begun::KeyReused);
    }
    match job.state {
        State::Done => Some(Begun::Done(job)),
        State::Refused => Some(Begun::Refused(job)),
        State::Painting if job.lease_until > now => Some(Begun::StillPainting),
        _ => None,
    }
}

/// How often a row that changed under its reader is looked at again.
const LOOKS: usize = 5;

/// Takes a picture on, or says what stands in the way. A row somebody left behind is cleaned up on the way.
pub async fn begin(db: &impl D1Exec, purse: &impl Purse, ask: &Ask<'_>, now: i64) -> Result<Begun, AppError> {
    for _ in 0..LOOKS {
        let existing = find(db, ask.app_id, ask.person, ask.key).await?;
        let Some(job) = existing else {
            if start(db, ask, now).await? {
                return Ok(Begun::Started(1));
            }
            if is_busy(db, purse, ask, now).await? {
                return Ok(Begun::AlreadyPainting);
            }
            continue;
        };
        if let Some(answer) = answer_of(job.clone(), ask, now) {
            return Ok(answer);
        }
        if job.is_lost(now) || job.state == State::Returning || job.holds_something() {
            recover(db, purse, &job, now).await?;
            continue;
        }
        if restart(db, ask, &job, now).await? {
            return Ok(Begun::Started(job.attempt + 1));
        }
        if is_busy(db, purse, ask, now).await? {
            return Ok(Begun::AlreadyPainting);
        }
    }
    Err(AppError::InternalError("a picture's row kept changing".to_string()))
}

/// Whether another picture of this person is being painted. One that was left behind is cleaned up and is not.
async fn is_busy(db: &impl D1Exec, purse: &impl Purse, ask: &Ask<'_>, now: i64) -> Result<bool, AppError> {
    match painting_now(db, ask.app_id, ask.person).await? {
        Some(job) if job.is_lost(now) => recover(db, purse, &job, now).await.map(|_| false),
        Some(job) => Ok(job.key != ask.key),
        None => Ok(false),
    }
}

async fn start(db: &impl D1Exec, ask: &Ask<'_>, now: i64) -> Result<bool, AppError> {
    let changed = db
        .exec(
            "INSERT OR IGNORE INTO picture_jobs
               (app_id, person, job_key, user_id, request_hash, kind, state, images, resolution, units, lease_until, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'painting', ?7, ?8, ?9, ?10, ?11)",
            &[
                ask.app_id.into(),
                ask.person.into(),
                ask.key.into(),
                ask.user_id.into(),
                ask.hash.into(),
                ask.kind.as_str().into(),
                i64::from(ask.images).into(),
                ask.size().into(),
                ask.units().into(),
                (now + LEASE).into(),
                now.into(),
            ],
        )
        .await?;
    Ok(changed > 0)
}

/// Takes a picture that came to nothing on once more.
async fn restart(db: &impl D1Exec, ask: &Ask<'_>, job: &Job, now: i64) -> Result<bool, AppError> {
    let mut params = job.as_ref().params();
    params.extend([(now + LEASE).into(), now.into(), ask.user_id.into(), i64::from(ask.images).into(), ask.units().into()]);
    let changed = db
        .exec(
            &format!(
                "UPDATE OR IGNORE picture_jobs SET state = 'painting', attempt = attempt + 1, lease_until = ?5, started_at = ?6, user_id = ?7,
                     images = ?8, units = ?9, class = NULL, finished_at = NULL, bank = NULL, spend_day = NULL, micro_usd = 0, outcome = NULL,
                     reason = NULL, pictures = NULL, served_by = NULL
                 WHERE {JOB} AND state = 'failed' AND bank_held = 0 AND credits_held = 0 AND spend_held = 0"
            ),
            &params,
        )
        .await?;
    Ok(changed > 0)
}

/// Says that the picture is still worked on. False when somebody has taken the work for lost.
pub async fn renew(db: &impl D1Exec, job: &JobRef<'_>, now: i64) -> Result<bool, AppError> {
    let mut params = job.params();
    params.push((now + LEASE).into());
    Ok(db.exec(&format!("UPDATE picture_jobs SET lease_until = ?5 WHERE {JOB} AND state = 'painting'"), &params).await? > 0)
}

/// Takes the credits for a picture. What is about to be taken is written down first, so a request that dies in between
/// leaves word of it. False when the row was taken for lost meanwhile.
pub async fn hold_credits(db: &impl D1Exec, purse: &impl Purse, job: &JobRef<'_>, credits: i64, description: &str) -> Result<bool, AppError> {
    if credits <= 0 {
        return Ok(true);
    }
    let mut params = job.params();
    params.push(credits.into());
    let noted = db.exec(&format!("UPDATE picture_jobs SET credits_held = ?5 WHERE {JOB} AND state = 'painting'"), &params).await?;
    if noted == 0 {
        return Ok(false);
    }
    purse.hold(&job.hold_key(), credits, description).await?;
    Ok(true)
}

/// What a finished picture leaves in its row.
#[derive(Debug, Clone)]
pub struct Finish<'a> {
    pub made: &'a [Made],
    pub units: i64,
    pub micro_usd: i64,
    pub served_by: &'a str,
    /// What was held and is not used, because fewer pictures came than were asked for.
    pub bank_left: i64,
    pub credits_left: i64,
    /// How many of the credits came from purchases that cost nothing.
    pub sandbox_used: i64,
}

/// Closes a row with its pictures. False when it was taken for lost, in which case nothing of it may be handed over.
pub async fn finish(db: &impl D1Exec, job: &JobRef<'_>, finish: &Finish<'_>, now: i64) -> Result<bool, AppError> {
    let mut batch = Vec::new();
    if finish.sandbox_used > 0 {
        let mut params = job.params();
        params.push(finish.sandbox_used.into());
        batch.push(Stmt::new(
            &format!(
                "INSERT INTO picture_people (app_id, person, sandbox_spent)
                 SELECT ?1, ?2, ?5 WHERE EXISTS (SELECT 1 FROM picture_jobs WHERE {JOB} AND state = 'painting')
                 ON CONFLICT(app_id, person) DO UPDATE SET sandbox_spent = sandbox_spent + excluded.sandbox_spent"
            ),
            params,
        ));
    }
    let mut params = job.params();
    params.extend([
        now.into(),
        serde_json::to_string(finish.made).unwrap_or_default().into(),
        finish.units.into(),
        finish.micro_usd.into(),
        finish.served_by.into(),
        finish.bank_left.into(),
        finish.credits_left.into(),
        (finish.made.len() as i64).into(),
    ]);
    batch.push(Stmt::new(
        &format!(
            "UPDATE picture_jobs SET state = 'done', outcome = 'done', finished_at = ?5, pictures = ?6, units = ?7, micro_usd = ?8,
                 served_by = ?9, bank_held = MIN(bank_held, ?10), credits_held = MIN(credits_held, ?11), images = ?12
             WHERE {JOB} AND state = 'painting'"
        ),
        params,
    ));
    Ok(db.batch_changes(&batch).await?.last() == Some(&1))
}

/// Why a picture came to nothing.
#[derive(Debug, Clone, Copy)]
pub enum End<'a> {
    Refused(&'a Stop),
    Failed(&'a str),
}

/// Closes a row without a picture and writes a refusal down with it. What it holds is still to be given back
/// (`give_back`). `micro_usd` is what it cost me all the same. False when somebody else closed it.
pub async fn stop(db: &impl D1Exec, job: &JobRef<'_>, end: End<'_>, micro_usd: i64, now: i64) -> Result<bool, AppError> {
    let (outcome, reason) = match end {
        End::Refused(stop) => ("refused", stop.reason.as_str()),
        End::Failed(reason) => ("failed", reason),
    };
    let mut params = job.params();
    params.extend([outcome.into(), reason.into(), micro_usd.into(), now.into()]);
    let mut batch = vec![Stmt::new(
        &format!(
            "UPDATE picture_jobs SET state = 'returning', outcome = ?5, reason = ?6, micro_usd = ?7, finished_at = ?8
             WHERE {JOB} AND state = 'painting'"
        ),
        params,
    )];
    if let End::Refused(stop) = end {
        batch.push(strikes::note(&job.refusal_id(), job.app_id, job.person, stop, now));
    }
    Ok(db.batch_changes(&batch).await?.first() == Some(&1))
}

/// Gives back whatever a row still holds and closes it. It can be run again at any point, by anybody.
pub async fn give_back(db: &impl D1Exec, purse: &impl Purse, job: &JobRef<'_>) -> Result<(), AppError> {
    let Some(row) = find(db, job.app_id, job.person, job.key).await?.filter(|row| row.attempt == job.attempt) else { return Ok(()) };
    if row.state == State::Painting {
        return Ok(());
    }
    if row.credits_held > 0 {
        let taken = purse.held(&job.hold_key()).await?;
        let back = row.credits_held.min(taken);
        if back > 0 {
            purse.give_back(&job.hold_key(), back, "Not painted").await?;
        }
    }
    let mut batch = Vec::new();
    if let (Some(source), true) = (&row.bank, row.bank_held > 0) {
        batch.extend(bank::give_back(job, source));
    }
    if let (Some(class), true) = (row.class, row.spend_held > 0) {
        batch.extend(ceilings::settle(job, class));
    }
    batch.push(Stmt::new(
        &format!(
            "UPDATE picture_jobs SET credits_held = 0,
                 state = CASE WHEN state = 'returning' THEN CASE WHEN outcome = 'refused' THEN 'refused' ELSE 'failed' END ELSE state END
             WHERE {JOB} AND state <> 'painting'"
        ),
        job.params(),
    ));
    db.batch(&batch).await
}

/// Takes a row nobody works on any more and gives back what it held.
pub async fn recover(db: &impl D1Exec, purse: &impl Purse, job: &Job, now: i64) -> Result<(), AppError> {
    if job.is_lost(now) {
        let mut params = job.as_ref().params();
        params.push(now.into());
        db.exec(
            &format!(
                "UPDATE picture_jobs SET state = 'returning', outcome = 'failed', reason = 'lost', finished_at = ?5, micro_usd = spend_held
                 WHERE {JOB} AND state = 'painting' AND lease_until <= ?5"
            ),
            &params,
        )
        .await?;
    }
    give_back(db, purse, &job.as_ref()).await
}

/// The rows nobody closed, oldest first.
pub async fn unsettled(db: &impl D1Exec, now: i64) -> Result<Vec<Job>, AppError> {
    let sql = format!(
        "SELECT {COLUMNS} FROM picture_jobs
         WHERE lease_until <= ?1 AND (state IN ('painting', 'returning') OR bank_held > 0 OR credits_held > 0 OR spend_held > 0)
         ORDER BY lease_until LIMIT ?2"
    );
    Ok(db.rows(&sql, &[now.into(), SWEEP.into()]).await?.iter().map(Job::read).collect())
}

/// Forgets what came of pictures long ago. A row that still holds something stays until it is settled.
pub async fn forget(db: &impl D1Exec, now: i64) -> Result<u64, AppError> {
    db.exec(
        "DELETE FROM picture_jobs WHERE started_at < ?1 AND state IN ('done', 'refused', 'failed')
           AND bank_held = 0 AND credits_held = 0 AND spend_held = 0",
        &[(now - KEPT).into()],
    )
    .await
}

/// How many pictures somebody asked for since then, those that failed on my side aside, and when the first was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Asked {
    pub images: i64,
    pub first_at: i64,
}

/// What was asked for in the hour and in the day before now, and in the day from purchases that cost nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Lately {
    pub hour: Asked,
    pub day: Asked,
    pub sandbox_day: Asked,
}

pub async fn lately(db: &impl D1Exec, app_id: &str, person: &str, now: i64) -> Result<Lately, AppError> {
    let rows = db
        .rows(
            "SELECT COALESCE(SUM(CASE WHEN started_at > ?3 THEN images END), 0) AS hour, MIN(CASE WHEN started_at > ?3 THEN started_at END) AS hour_at,
                    COALESCE(SUM(images), 0) AS day, MIN(started_at) AS day_at,
                    COALESCE(SUM(CASE WHEN class = 'sandbox' THEN images END), 0) AS sandbox, MIN(CASE WHEN class = 'sandbox' THEN started_at END) AS sandbox_at
             FROM picture_jobs WHERE app_id = ?1 AND person = ?2 AND started_at > ?4 AND state <> 'failed' AND COALESCE(outcome, '') <> 'failed'",
            &[app_id.into(), person.into(), (now - 3600).into(), (now - strikes::DAY).into()],
        )
        .await?;
    let asked = |images: &str, at: &str| Asked {
        images: rows.first().and_then(|row| int(row, images)).unwrap_or(0),
        first_at: rows.first().and_then(|row| int(row, at)).unwrap_or(now),
    };
    Ok(Lately { hour: asked("hour", "hour_at"), day: asked("day", "day_at"), sandbox_day: asked("sandbox", "sandbox_at") })
}

/// Remembers that the app has its pictures and mine are gone.
pub async fn collected(db: &impl D1Exec, app_id: &str, person: &str, key: &str) -> Result<bool, AppError> {
    let changed = db
        .exec(
            "UPDATE picture_jobs SET pictures = '[]' WHERE app_id = ?1 AND person = ?2 AND job_key = ?3 AND state = 'done'",
            &[app_id.into(), person.into(), key.into()],
        )
        .await?;
    Ok(changed > 0)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub mod tests {
    use super::*;
    use crate::guard::bank::Helping;
    use crate::guard::check::Reason;
    use crate::guard::policy::{Ceilings, MonthlyPlan};
    use crate::guard::purse::LocalPurse;
    use crate::wallet::testing::LocalD1;
    use futures::executor::block_on;

    const NOW: i64 = 1_798_000_000;

    /// A row being painted, for the tests of what hangs on one.
    pub fn painting(db: &LocalD1, person: &str, key: &str) {
        db.run(
            "INSERT INTO picture_jobs (app_id, person, job_key, user_id, request_hash, kind, state, images, resolution, units, lease_until, started_at)
             VALUES ('tailscode', ?1, ?2, 'u1', 'h', 'edit', 'painting', 1, '1K', 1, 9999999999, 0)",
            &[person.into(), key.into()],
        );
    }

    fn ask<'a>(key: &'a str, hash: &'a str) -> Ask<'a> {
        Ask { app_id: "tailscode", person: "user:u1", user_id: "u1", key, hash, kind: Kind::Edit, images: 2, resolution: Resolution::OneK, weight: 1 }
    }

    fn world(balance: i64) -> LocalD1 {
        let db = LocalD1::migrated();
        db.user("tailscode", "u1", balance);
        db
    }

    fn purse(db: &LocalD1) -> LocalPurse<'_, LocalD1> {
        LocalPurse { db, app_id: "tailscode", user_id: "u1" }
    }

    fn go(db: &LocalD1, ask: &Ask<'_>, now: i64) -> Begun {
        block_on(begin(db, &purse(db), ask, now)).unwrap()
    }

    fn job(key: &str, attempt: i64) -> JobRef<'_> {
        JobRef { app_id: "tailscode", person: "user:u1", key, attempt }
    }

    fn made() -> Vec<Made> {
        vec![Made { id: "i1".into(), r2_key: "u1/i1.png".into() }]
    }

    fn done<'a>(made: &'a [Made]) -> Finish<'a> {
        Finish { made, units: 1, micro_usd: 33_600, served_by: "gemini-3-pro-image", bank_left: 0, credits_left: 21, sandbox_used: 0 }
    }

    #[test]
    fn one_picture_at_a_time_for_each_person() {
        let db = world(0);
        assert_eq!(go(&db, &ask("a", "h"), NOW), Begun::Started(1));
        assert_eq!(go(&db, &ask("a", "h"), NOW + 1), Begun::StillPainting);
        assert_eq!(go(&db, &ask("b", "h"), NOW + 1), Begun::AlreadyPainting);
        assert_eq!(go(&db, &Ask { person: "user:u2", ..ask("b", "h") }, NOW + 1), Begun::Started(1));
    }

    #[test]
    fn a_picture_that_takes_long_keeps_its_place_while_it_says_so() {
        let db = world(0);
        go(&db, &ask("a", "h"), NOW);
        assert!(block_on(renew(&db, &job("a", 1), NOW + 299)).unwrap());
        assert_eq!(go(&db, &ask("b", "h"), NOW + 500), Begun::AlreadyPainting);
        assert_eq!(go(&db, &ask("b", "h"), NOW + 600), Begun::Started(1));
        assert!(!block_on(renew(&db, &job("a", 1), NOW + 601)).unwrap());
    }

    #[test]
    fn the_same_name_with_other_words_is_refused_whatever_came_of_it() {
        let db = world(0);
        go(&db, &ask("a", "h"), NOW);
        assert_eq!(go(&db, &ask("a", "other"), NOW), Begun::KeyReused);
        assert!(block_on(finish(&db, &job("a", 1), &done(&made()), NOW)).unwrap());
        assert_eq!(go(&db, &ask("a", "other"), NOW), Begun::KeyReused);
    }

    #[test]
    fn what_was_painted_is_answered_again_and_not_painted_again() {
        let db = world(42);
        go(&db, &ask("a", "h"), NOW);
        assert!(block_on(hold_credits(&db, &purse(&db), &job("a", 1), 42, "2 pictures")).unwrap());
        assert!(block_on(finish(&db, &job("a", 1), &done(&made()), NOW + 9)).unwrap());
        block_on(give_back(&db, &purse(&db), &job("a", 1))).unwrap();
        assert_eq!(db.d1_balance("tailscode", "u1"), 21);
        let Begun::Done(row) = go(&db, &ask("a", "h"), NOW + 9999) else { panic!() };
        assert_eq!((row.pictures, row.units, row.images), (made(), 1, 1));
        assert!(!block_on(finish(&db, &job("a", 1), &done(&made()), NOW + 10)).unwrap());
        assert_eq!(db.d1_balance("tailscode", "u1"), 21);
    }

    #[test]
    fn a_refused_one_is_refused_again_and_written_down_once() {
        let db = world(42);
        go(&db, &ask("a", "h"), NOW);
        let stop = Stop::by_provider(Reason::Provider);
        block_on(hold_credits(&db, &purse(&db), &job("a", 1), 42, "2 pictures")).unwrap();
        assert!(block_on(super::stop(&db, &job("a", 1), End::Refused(&stop), 0, NOW)).unwrap());
        assert!(!block_on(super::stop(&db, &job("a", 1), End::Refused(&stop), 0, NOW)).unwrap());
        for _ in 0..3 {
            block_on(give_back(&db, &purse(&db), &job("a", 1))).unwrap();
        }
        assert_eq!(db.d1_balance("tailscode", "u1"), 42);
        assert_eq!(db.int("SELECT COUNT(*) FROM picture_refusals", &[]), 1);
        let Begun::Refused(row) = go(&db, &ask("a", "h"), NOW + 1) else { panic!() };
        assert_eq!(row.reason.as_deref(), Some("provider"));
    }

    #[test]
    fn one_that_failed_on_my_side_may_be_asked_for_again_and_is_charged_once() {
        let db = world(42);
        for attempt in 1..=3 {
            assert_eq!(go(&db, &ask("a", "h"), NOW + attempt), Begun::Started(attempt));
            block_on(hold_credits(&db, &purse(&db), &job("a", attempt), 42, "2 pictures")).unwrap();
            assert_eq!(db.d1_balance("tailscode", "u1"), 0);
            block_on(super::stop(&db, &job("a", attempt), End::Failed("down"), 0, NOW)).unwrap();
            block_on(give_back(&db, &purse(&db), &job("a", attempt))).unwrap();
            assert_eq!(db.d1_balance("tailscode", "u1"), 42);
        }
        assert_eq!(block_on(lately(&db, "tailscode", "user:u1", NOW + 5)).unwrap().day.images, 0);
    }

    #[test]
    fn a_request_that_died_gives_everything_back_when_it_is_found() {
        let db = world(42);
        let plan = MonthlyPlan { pictures: 20, keep: 60, products: vec![] };
        block_on(bank::of_plan(&db, "tailscode", "user:u1", "t1", &plan, NOW)).unwrap();
        go(&db, &ask("a", "h"), NOW);
        let helping = Helping { source: Source::Plan("t1".into()), left: 20, limit: 60, sandbox: false, free: false, for_max: false, next_at: None };
        assert!(block_on(bank::hold(&db, &job("a", 1), &helping, 1)).unwrap());
        block_on(ceilings::reserve(&db, &job("a", 1), Class::Given, 84_000, "2026-12-29", &Ceilings::default())).unwrap();
        block_on(hold_credits(&db, &purse(&db), &job("a", 1), 21, "1 picture")).unwrap();
        assert_eq!((db.d1_balance("tailscode", "u1"), db.int("SELECT pictures FROM picture_banks", &[])), (21, 19));
        assert!(block_on(unsettled(&db, NOW + 299)).unwrap().is_empty());
        let lost = block_on(unsettled(&db, NOW + 300)).unwrap();
        assert_eq!(lost.len(), 1);
        for _ in 0..2 {
            block_on(recover(&db, &purse(&db), &lost[0], NOW + 300)).unwrap();
        }
        assert_eq!((db.d1_balance("tailscode", "u1"), db.int("SELECT pictures FROM picture_banks", &[])), (42, 20));
        assert_eq!(db.int("SELECT micro_usd FROM provider_spend WHERE provider = 'pictures:tailscode:given'", &[]), 84_000);
        assert!(block_on(unsettled(&db, NOW + 9999)).unwrap().is_empty());
        assert!(!block_on(finish(&db, &job("a", 1), &done(&made()), NOW + 301)).unwrap());
        assert_eq!(go(&db, &ask("a", "h"), NOW + 302), Begun::Started(2));
    }

    #[test]
    fn credits_noted_and_never_taken_are_not_given_back() {
        let db = world(10);
        go(&db, &ask("a", "h"), NOW);
        assert!(block_on(hold_credits(&db, &purse(&db), &job("a", 1), 42, "2 pictures")).is_err());
        block_on(super::stop(&db, &job("a", 1), End::Failed("short"), 0, NOW)).unwrap();
        block_on(give_back(&db, &purse(&db), &job("a", 1))).unwrap();
        assert_eq!(db.d1_balance("tailscode", "u1"), 10);
    }

    #[test]
    fn what_was_asked_for_lately_counts_pictures_and_not_requests() {
        let db = world(0);
        for (key, at) in [("a", NOW), ("b", NOW + 7000), ("c", NOW + 7100)] {
            go(&db, &ask(key, "h"), at);
            block_on(finish(&db, &job(key, 1), &Finish { credits_left: 0, ..done(&[made(), made()].concat()) }, at)).unwrap();
        }
        let lately = block_on(lately(&db, "tailscode", "user:u1", NOW + 7200)).unwrap();
        assert_eq!(lately.hour, Asked { images: 4, first_at: NOW + 7000 });
        assert_eq!(lately.day, Asked { images: 6, first_at: NOW });
        assert_eq!(lately.sandbox_day.images, 0);
    }

    #[test]
    fn old_rows_go_and_a_collected_one_holds_no_picture() {
        let db = world(0);
        go(&db, &ask("a", "h"), NOW);
        block_on(finish(&db, &job("a", 1), &Finish { credits_left: 0, ..done(&made()) }, NOW)).unwrap();
        assert!(block_on(collected(&db, "tailscode", "user:u1", "a")).unwrap());
        assert!(block_on(find(&db, "tailscode", "user:u1", "a")).unwrap().unwrap().pictures.is_empty());
        assert_eq!(block_on(forget(&db, NOW + KEPT)).unwrap(), 0);
        assert_eq!(block_on(forget(&db, NOW + KEPT + 1)).unwrap(), 1);
    }
}
