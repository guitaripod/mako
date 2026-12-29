//! What Marcus should hear of without asking: a day's money half spent or gone, three times the usual number of pictures,
//! somebody shut out for good or until it is looked at, and pictures that do not come through. It is worked out from the
//! tables alone every half hour, so nothing has to be remembered: each piece of news has a name that stays the same for as
//! long as it is the same news, and the phone's service tells each name once.

use serde::Serialize;

use super::ceilings::{Level, MAX_PICTURE};
use super::policy::Tenant;
use super::strikes::{BY_GUARD, DAY};
use crate::error::AppError;
use crate::wallet::d1::{int, text, D1Exec};

const HOUR: i64 = 3600;

/// How many days a usual day is worked out from.
const USUAL_DAYS: i64 = 28;

/// How far above a usual day is unusual, and from how many pictures on that is worth hearing.
const UNUSUAL: i64 = 3;
const FEWEST_UNUSUAL: i64 = 20;

/// How many failures in an hour are news when they outnumber what was made.
const FAILURES: i64 = 5;

/// What the cheapest picture is reserved at. With less than this left a day is full.
const LEAST_PICTURE: i64 = 60_000;

/// One thing to hear of, as the phone shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct News {
    pub id: String,
    pub app: String,
    pub title: String,
    pub body: String,
}

fn dollars(micro: i64) -> String {
    format!("${}.{:02}", micro / 1_000_000, micro % 1_000_000 / 10_000)
}

fn whose(level: Level) -> &'static str {
    match level {
        Level::Free => "Free pictures",
        Level::Given => "Free pictures and Pro's own",
        Level::All => "All pictures",
        Level::Sandbox => "Pictures from test purchases",
    }
}

/// Everything there is to hear of a tenant now. `slug` is the name my other services know the app by.
pub async fn gather(db: &impl D1Exec, tenant: &Tenant, slug: &str, now: i64) -> Result<Vec<News>, AppError> {
    let mut news = money(db, tenant, slug, now).await?;
    news.extend(unusual(db, tenant, slug, now).await?);
    news.extend(shut_out(db, &tenant.app_id, slug, now).await?);
    news.extend(failing(db, tenant, slug, now).await?);
    Ok(news)
}

async fn money(db: &impl D1Exec, tenant: &Tenant, slug: &str, now: i64) -> Result<Vec<News>, AppError> {
    let day = super::flow::day(now);
    let mut news = Vec::new();
    for level in Level::ALL {
        let (spent, ceiling) = (crate::spend::spent(db, &level.row(&tenant.app_id), &day).await? as i64, level.of(&tenant.guard.ceilings));
        if ceiling == 0 || spent * 2 < ceiling {
            continue;
        }
        let is_full = spent + next_picture(level, tenant) > ceiling;
        let (mark, title, rest) = if is_full {
            ("full", "Cloud pictures are full for today", " No more of them are made until midnight UTC.")
        } else {
            ("half", "Half of today's cloud pictures are spent", "")
        };
        news.push(News {
            id: format!("cloud:{slug}:{}:{day}:{mark}", level.as_str()),
            app: slug.to_string(),
            title: title.to_string(),
            body: format!("{} cost {} of today's {}.{rest}", whose(level), dollars(spent), dollars(ceiling)),
        });
    }
    Ok(news)
}

/// What the next picture of a level may cost at least. A free one is a Max picture where that is all somebody new has.
fn next_picture(level: Level, tenant: &Tenant) -> i64 {
    let is_max = level == Level::Free && tenant.guard.welcome.pictures == 0;
    if is_max { MAX_PICTURE } else { LEAST_PICTURE }
}

async fn unusual(db: &impl D1Exec, tenant: &Tenant, slug: &str, now: i64) -> Result<Option<News>, AppError> {
    let today = now - now.rem_euclid(DAY);
    let rows = db
        .rows(
            "SELECT COALESCE(SUM(CASE WHEN started_at >= ?2 THEN images END), 0) AS today,
                    COALESCE(SUM(CASE WHEN started_at < ?2 THEN images END), 0) AS before,
                    MIN(started_at) AS first_at
             FROM picture_jobs WHERE app_id = ?1 AND state = 'done' AND started_at >= ?3",
            &[tenant.app_id.as_str().into(), today.into(), (today - USUAL_DAYS * DAY).into()],
        )
        .await?;
    let Some(row) = rows.first() else { return Ok(None) };
    let (made, before) = (int(row, "today").unwrap_or(0), int(row, "before").unwrap_or(0));
    let days = int(row, "first_at").map_or(0, |first| (today - first + DAY - 1).div_euclid(DAY));
    if days < 1 || made < FEWEST_UNUSUAL || made * days < UNUSUAL * before {
        return Ok(None);
    }
    Ok(Some(News {
        id: format!("cloud:{slug}:unusual:{}", super::flow::day(now)),
        app: slug.to_string(),
        title: "Many more cloud pictures than usual".to_string(),
        body: format!("{made} made today, {} on a usual day.", (before + days / 2) / days),
    }))
}

/// Who the guard shut out for good or until it is looked at, which is news of a tenant with the checks alone too.
pub async fn shut_out(db: &impl D1Exec, app_id: &str, slug: &str, now: i64) -> Result<Vec<News>, AppError> {
    let rows = db
        .rows(
            "SELECT c.person, c.for_good, c.reason, c.at FROM picture_closings c
             WHERE c.until IS NULL AND c.by_whom = ?1 AND c.at > ?2
               AND (c.app_id = ?3 OR (c.app_id = '*' AND (EXISTS (SELECT 1 FROM picture_jobs j WHERE j.person = c.person AND j.app_id = ?3)
                                                       OR EXISTS (SELECT 1 FROM picture_refusals r WHERE r.person = c.person AND r.app_id = ?3))))
             ORDER BY c.at DESC LIMIT 20",
            &[BY_GUARD.into(), (now - DAY).into(), app_id.into()],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let person = text(row, "person").unwrap_or_default();
            let named: String = person.chars().take(8).collect();
            let title = if int(row, "for_good") == Some(1) { "Somebody is shut out of cloud pictures for good" } else { "Somebody is shut out until I look" };
            News {
                id: format!("cloud:shut:{person}:{}", int(row, "at").unwrap_or(0)),
                app: slug.to_string(),
                title: title.to_string(),
                body: format!("{named}, for {}. See it with: midgar cloud show {named}", text(row, "reason").unwrap_or("many refusals")),
            }
        })
        .collect())
}

async fn failing(db: &impl D1Exec, tenant: &Tenant, slug: &str, now: i64) -> Result<Option<News>, AppError> {
    let rows = db
        .rows(
            "SELECT COALESCE(SUM(state = 'done'), 0) AS made,
                    COALESCE(SUM(outcome = 'failed' AND reason IN ('guard_unavailable', 'provider_unavailable', 'lost')), 0) AS failed
             FROM picture_jobs WHERE app_id = ?1 AND started_at > ?2",
            &[tenant.app_id.as_str().into(), (now - HOUR).into()],
        )
        .await?;
    let of = |name: &str| rows.first().and_then(|row| int(row, name)).unwrap_or(0);
    let (made, failed) = (of("made"), of("failed"));
    if failed < FAILURES || failed <= made {
        return Ok(None);
    }
    Ok(Some(News {
        id: format!("cloud:{slug}:failing:{}:{}", super::flow::day(now), now.rem_euclid(DAY) / (6 * HOUR)),
        app: slug.to_string(),
        title: "Cloud pictures are not coming through".to_string(),
        body: format!("{failed} failed in the last hour and {made} were made. Nobody was charged for them."),
    }))
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::guard::policy;
    use crate::wallet::testing::LocalD1;
    use futures::executor::block_on;

    /// 2026-12-22 in the afternoon.
    const NOW: i64 = 1_797_948_000;
    const EVE: &str = "0f3ab5c0-0000-4000-8000-000000000001";

    fn told(db: &LocalD1) -> Vec<News> {
        let tenant = block_on(policy::load(db, "tailscode")).unwrap().unwrap();
        block_on(gather(db, &tenant, "tailscode", NOW)).unwrap()
    }

    fn picture(db: &LocalD1, n: i64, at: i64, state: &str, outcome: &str, reason: &str) {
        db.run(
            "INSERT INTO picture_jobs (app_id, person, job_key, user_id, request_hash, kind, state, images, resolution, units, lease_until, started_at, outcome, reason)
             VALUES ('tailscode', ?1, ?2, 'u1', 'h', 'edit', ?3, 1, '1k', 1, ?4, ?4, ?5, ?6)",
            &[EVE.into(), format!("{at}-{n}").into(), state.into(), at.into(), outcome.into(), reason.into()],
        );
    }

    fn spend(db: &LocalD1, level: &str, micro: i64) {
        let row = format!("pictures:tailscode:{level}");
        let day = crate::guard::flow::day(NOW);
        db.run("INSERT INTO provider_spend (day, provider, micro_usd, calls) VALUES (?1, ?2, ?3, 1)", &[day.as_str().into(), row.into(), micro.into()]);
    }

    #[test]
    fn a_quiet_day_is_no_news() {
        assert_eq!(told(&LocalD1::migrated()), []);
    }

    #[test]
    fn a_free_day_is_full_once_it_has_no_room_for_a_max_picture() {
        let db = LocalD1::migrated();
        spend(&db, "free", 710_000);
        let news = told(&db);
        assert_eq!(news.len(), 1);
        assert!(news[0].id.ends_with(":full") && news[0].body.starts_with("Free pictures cost $0.71 of today's $1.00."));
    }

    #[test]
    fn half_a_day_and_a_full_one_are_told_under_two_names() {
        let db = LocalD1::migrated();
        spend(&db, "free", 500_000);
        spend(&db, "given", 990_000);
        spend(&db, "all", 4_995_000);
        let news = told(&db);
        assert_eq!(news.len(), 2);
        assert_eq!(news[0].id, format!("cloud:tailscode:free:{}:half", crate::guard::flow::day(NOW)));
        assert_eq!(news[0].body, "Free pictures cost $0.50 of today's $1.00.");
        assert!(news[1].id.ends_with(":full"));
        assert_eq!(news[1].body, "All pictures cost $4.99 of today's $5.00. No more of them are made until midnight UTC.");
    }

    #[test]
    fn three_times_a_usual_day_is_told_and_a_first_day_or_a_small_one_is_not() {
        let db = LocalD1::migrated();
        for n in 0..40 {
            picture(&db, n, NOW - 60, "done", "done", "");
        }
        assert_eq!(told(&db), []);
        for day in 1..=10 {
            for n in 0..13 {
                picture(&db, n, NOW - day * DAY, "done", "done", "");
            }
        }
        let news = told(&db);
        assert_eq!(news.len(), 1);
        assert_eq!(news[0].body, "40 made today, 13 on a usual day.");
        picture(&db, 99, NOW - 5 * DAY, "done", "done", "");
        picture(&db, 98, NOW - 5 * DAY, "done", "done", "");
        picture(&db, 97, NOW - 5 * DAY, "done", "done", "");
        picture(&db, 96, NOW - 5 * DAY, "done", "done", "");
        assert_eq!(told(&db), []);
    }

    #[test]
    fn who_is_shut_out_for_good_or_until_it_is_looked_at_is_told_and_a_day_is_not() {
        let db = LocalD1::migrated();
        let shut = |app: &str, person: &str, until: Option<i64>, for_good: i64, by: &str| {
            let until = until.map_or(crate::wallet::Val::Null, crate::wallet::Val::Int);
            db.run(
                "INSERT INTO picture_closings (person, app_id, until, for_good, reason, by_whom, at) VALUES (?1, ?2, ?3, ?4, 'child', ?5, ?6)",
                &[person.into(), app.into(), until, for_good.into(), by.into(), (NOW - 60).into()],
            );
        };
        shut("tailscode", "aaaaaaaa-1", Some(NOW + DAY), 0, "guard");
        shut("tailscode", "bbbbbbbb-1", None, 0, "marcus");
        shut("*", "cccccccc-1", None, 1, "guard");
        assert_eq!(told(&db), []);
        shut("tailscode", "dddddddd-1", None, 0, "guard");
        picture(&db, 1, NOW - 60, "refused", "refused", "child");
        shut("*", EVE, None, 1, "guard");
        let news = told(&db);
        assert_eq!(news.iter().map(|news| news.title.as_str()).collect::<Vec<_>>().len(), 2);
        assert!(news.iter().any(|news| news.title.ends_with("for good") && news.body.contains("0f3ab5c0") && !news.body.contains(EVE)));
    }

    #[test]
    fn an_hour_in_which_most_fail_is_told() {
        let db = LocalD1::migrated();
        for n in 0..5 {
            picture(&db, n, NOW - 60, "failed", "failed", "provider_unavailable");
        }
        for n in 5..9 {
            picture(&db, n, NOW - 60, "done", "done", "");
        }
        picture(&db, 20, NOW - 60, "failed", "failed", "insufficient_credits");
        assert_eq!(told(&db).len(), 1);
        picture(&db, 9, NOW - 60, "done", "done", "");
        assert_eq!(told(&db), []);
    }
}
