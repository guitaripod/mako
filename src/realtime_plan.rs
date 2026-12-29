//! Realtime plans (Midgar D67): an auto-renewable subscription that includes talk minutes for every period it is paid
//! for. `apps.realtime_plan_minutes` names the minutes of each plan product (a JSON object of product id to minutes); a
//! tenant without it has no plans and pays every minute in credits. The ledger lists the caller's active
//! subscriptions and the one with the most minutes decides. Its period is the original transaction plus the end of
//! the period it is in, so the allowance refills at each renewal and an upgrade starts a fresh one. A session claims a
//! minute of the plan before it opens and settles its talk time against the plan like credits; what the plan cannot
//! cover is paid in credits. Usage is kept per subscription, not per mako user, so a buyer's devices share one
//! allowance.

use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;
use worker::{console_log, Env};

use crate::auth::AuthedUser;
use crate::error::AppError;
use crate::storekit::{LedgerEntitlement, LedgerService};
use crate::wallet::d1::{int, text, D1Exec};

/// The key the plan's allowance is listed under in the balance's `weekly` buckets.
pub const ALLOWANCE_KEY: &str = "realtime.translate";

/// The ledger environments whose subscriptions count, Production first. Sandbox counts too, so App Review and
/// TestFlight buyers get the minutes they paid for.
const ENVIRONMENTS: [&str; 2] = ["Production", "Sandbox"];

/// How often a settle retries taking minutes when another settle of the same plan wrote in between.
const TAKE_ATTEMPTS: usize = 4;

/// The plan a caller holds now: its product, the period its minutes belong to, the minutes it includes and when the
/// period ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivePlan {
    pub product_id: String,
    pub period: String,
    pub limit: u32,
    pub resets_at: String,
}

/// The minutes each plan product includes, from a tenant's `realtime_plan_minutes`. Empty for a tenant without plans
/// and for a value that is not a JSON object of whole minutes; an entry that is not a positive whole number is left out.
pub fn parse_minutes(raw: Option<&str>) -> BTreeMap<String, u32> {
    let Some(map) = raw.and_then(|json| serde_json::from_str::<BTreeMap<String, Value>>(json).ok()) else {
        return BTreeMap::new();
    };
    map.into_iter()
        .filter_map(|(product, minutes)| {
            let minutes = minutes.as_u64().filter(|m| *m > 0)?;
            Some((product, u32::try_from(minutes).unwrap_or(u32::MAX)))
        })
        .collect()
}

/// The tenant's plan minutes. A tenant row that cannot be read, or a database without the column yet, has no plans.
pub async fn plan_minutes(db: &impl D1Exec, app_id: &str) -> BTreeMap<String, u32> {
    match db.rows("SELECT realtime_plan_minutes FROM apps WHERE app_id = ?1", &[app_id.into()]).await {
        Ok(rows) => parse_minutes(rows.first().and_then(|row| text(row, "realtime_plan_minutes"))),
        Err(_) => BTreeMap::new(),
    }
}

/// The plan among the held entitlements: the tenant's own subscriptions to a plan product, the most minutes first and
/// then the later period end.
pub fn choose_plan(held: &[LedgerEntitlement], tenant_slug: &str, minutes: &BTreeMap<String, u32>) -> Option<ActivePlan> {
    held.iter()
        .filter(|item| item.app == tenant_slug)
        .filter_map(|item| {
            let product_id = item.product_id.as_deref()?;
            let limit = *minutes.get(product_id)?;
            let original = item.original_transaction_id.as_deref()?;
            let expires = item.expires_date?;
            Some((expires, ActivePlan {
                product_id: product_id.to_string(),
                period: format!("{original}:{expires}"),
                limit,
                resets_at: period_end(expires),
            }))
        })
        .max_by(|(a_end, a), (b_end, b)| a.limit.cmp(&b.limit).then(a_end.cmp(b_end)))
        .map(|(_, plan)| plan)
}

/// A period end in Unix milliseconds as the balance's `resets_at` writes dates.
fn period_end(expires_ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(expires_ms)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The plan the caller holds, asked of the ledger for the Midgar ID the caller's purchases count under. None for a
/// tenant without plans, a caller without a Midgar ID and a ledger that cannot answer; the session is then paid in
/// credits, so an outage never hands out free minutes.
pub async fn active_plan(env: &Env, db: &impl D1Exec, auth: &AuthedUser) -> Option<ActivePlan> {
    let minutes = plan_minutes(db, &auth.app_id).await;
    if minutes.is_empty() {
        return None;
    }
    let midgar_id = crate::handlers::credits::premium_midgar_id(auth)?;
    let ledger = LedgerService::open(env).ok()?;
    let slug = crate::tenant::registry_slug(&auth.app_id);
    let tokens = crate::handlers::credits::premium_tokens(&auth.user_id, midgar_id);
    for environment in ENVIRONMENTS {
        match ledger.entitlements(midgar_id, environment, &tokens).await {
            Ok(held) => {
                if let Some(plan) = choose_plan(&held, &slug, &minutes) {
                    return Some(plan);
                }
            }
            Err(failure) => console_log!("plan: the ledger could not list {} entitlements for {}: {:?}", environment, auth.app_id, failure),
        }
    }
    None
}

/// The minutes used in a plan period.
pub async fn used(db: &impl D1Exec, app_id: &str, period: &str) -> Result<u32, AppError> {
    let rows = db
        .rows("SELECT used_minutes FROM realtime_plan_usage WHERE app_id = ?1 AND period = ?2", &[app_id.into(), period.into()])
        .await?;
    Ok(rows.first().and_then(|row| int(row, "used_minutes")).unwrap_or(0).max(0) as u32)
}

/// The minutes left in a plan period.
pub async fn remaining(db: &impl D1Exec, plan: &ActivePlan, app_id: &str) -> u32 {
    plan.limit.saturating_sub(used(db, app_id, &plan.period).await.unwrap_or(0))
}

/// The minutes left in a plan period as its usage row records it, or None when the period has no row.
pub async fn left_in(db: &impl D1Exec, app_id: &str, period: &str) -> Option<u32> {
    let rows = db
        .rows(
            "SELECT used_minutes, limit_minutes FROM realtime_plan_usage WHERE app_id = ?1 AND period = ?2",
            &[app_id.into(), period.into()],
        )
        .await
        .ok()?;
    let row = rows.first()?;
    let used = int(row, "used_minutes").unwrap_or(0);
    let limit = int(row, "limit_minutes").unwrap_or(0);
    Some((limit - used).max(0) as u32)
}

/// Claims `minutes` of the plan when that many are left, all or none. True when they were claimed.
pub async fn claim(db: &impl D1Exec, app_id: &str, plan: &ActivePlan, minutes: u32) -> Result<bool, AppError> {
    let now = Utc::now().to_rfc3339();
    db.exec(
        "INSERT INTO realtime_plan_usage (app_id, period, product_id, limit_minutes, used_minutes, updated_at)
         VALUES (?1, ?2, ?3, ?4, 0, ?5)
         ON CONFLICT(app_id, period) DO UPDATE SET limit_minutes = excluded.limit_minutes, product_id = excluded.product_id",
        &[app_id.into(), plan.period.as_str().into(), plan.product_id.as_str().into(), (plan.limit as i64).into(), now.as_str().into()],
    )
    .await?;
    let changed = db
        .exec(
            "UPDATE realtime_plan_usage SET used_minutes = used_minutes + ?3, updated_at = ?4
             WHERE app_id = ?1 AND period = ?2 AND used_minutes + ?3 <= limit_minutes",
            &[app_id.into(), plan.period.as_str().into(), (minutes as i64).into(), now.as_str().into()],
        )
        .await?;
    Ok(changed > 0)
}

/// Gives `minutes` back to a plan period, never below zero.
pub async fn release(db: &impl D1Exec, app_id: &str, period: &str, minutes: u32) -> Result<(), AppError> {
    if minutes == 0 {
        return Ok(());
    }
    db.exec(
        "UPDATE realtime_plan_usage SET used_minutes = MAX(used_minutes - ?3, 0), updated_at = ?4 WHERE app_id = ?1 AND period = ?2",
        &[app_id.into(), period.into(), (minutes as i64).into(), Utc::now().to_rfc3339().into()],
    )
    .await?;
    Ok(())
}

/// Takes up to `minutes` more from a plan period, as many as are left, and returns how many it took. Each attempt
/// writes only if the count it read is still the count, so two settles of one plan never take the same minute.
pub async fn take_up_to(db: &impl D1Exec, app_id: &str, period: &str, minutes: u32) -> Result<u32, AppError> {
    if minutes == 0 {
        return Ok(0);
    }
    for _ in 0..TAKE_ATTEMPTS {
        let rows = db
            .rows(
                "SELECT used_minutes, limit_minutes FROM realtime_plan_usage WHERE app_id = ?1 AND period = ?2",
                &[app_id.into(), period.into()],
            )
            .await?;
        let Some(row) = rows.first() else {
            return Ok(0);
        };
        let used = int(row, "used_minutes").unwrap_or(0).max(0);
        let limit = int(row, "limit_minutes").unwrap_or(0).max(0);
        let take = (limit - used).clamp(0, minutes as i64);
        if take == 0 {
            return Ok(0);
        }
        let changed = db
            .exec(
                "UPDATE realtime_plan_usage SET used_minutes = ?4, updated_at = ?5 WHERE app_id = ?1 AND period = ?2 AND used_minutes = ?3",
                &[app_id.into(), period.into(), used.into(), (used + take).into(), Utc::now().to_rfc3339().into()],
            )
            .await?;
        if changed > 0 {
            return Ok(take as u32);
        }
    }
    Ok(0)
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::wallet::testing::LocalD1;
    use futures::executor::block_on;

    const WEEK: &str = "com.guitaripod.psybeam.plan.week";
    const MONTH: &str = "com.guitaripod.psybeam.plan.month";

    fn minutes() -> BTreeMap<String, u32> {
        parse_minutes(Some(&format!(r#"{{"{WEEK}":120,"{MONTH}":400}}"#)))
    }

    fn held(app: &str, product: &str, original: &str, expires: i64) -> LedgerEntitlement {
        LedgerEntitlement {
            app: app.to_string(),
            entitlement: Some("plan".to_string()),
            product_id: Some(product.to_string()),
            original_transaction_id: Some(original.to_string()),
            expires_date: Some(expires),
            ..Default::default()
        }
    }

    fn plan(limit: u32) -> ActivePlan {
        ActivePlan { product_id: WEEK.to_string(), period: "1:1797766429000".to_string(), limit, resets_at: period_end(1_797_766_429_000) }
    }

    #[test]
    fn only_positive_whole_minutes_of_an_object_count() {
        assert_eq!(minutes().get(WEEK), Some(&120));
        assert_eq!(minutes().get(MONTH), Some(&400));
        assert!(parse_minutes(None).is_empty());
        assert!(parse_minutes(Some("[1,2]")).is_empty());
        assert!(parse_minutes(Some("not json")).is_empty());
        let mixed = parse_minutes(Some(r#"{"a":0,"b":-3,"c":"12","d":1.5,"e":7}"#));
        assert_eq!(mixed.into_iter().collect::<Vec<_>>(), vec![("e".to_string(), 7)]);
    }

    #[test]
    fn the_plan_with_the_most_minutes_decides_and_its_period_names_the_renewal() {
        let list = [held("psybeam", WEEK, "10", 1_000), held("psybeam", MONTH, "20", 500)];
        let chosen = choose_plan(&list, "psybeam", &minutes()).unwrap();
        assert_eq!(chosen.product_id, MONTH);
        assert_eq!(chosen.period, "20:500");
        assert_eq!(chosen.limit, 400);
        assert_eq!(choose_plan(&[held("psybeam", WEEK, "10", 1_797_766_429_000)], "psybeam", &minutes()).unwrap().resets_at, "2026-12-20T11:33:49Z");
    }

    #[test]
    fn another_apps_subscription_or_an_unknown_product_is_no_plan() {
        assert_eq!(choose_plan(&[held("pixie", WEEK, "1", 9)], "psybeam", &minutes()), None);
        assert_eq!(choose_plan(&[held("psybeam", "com.guitaripod.psybeam.credits.small", "1", 9)], "psybeam", &minutes()), None);
        let mut lifetime = held("psybeam", WEEK, "1", 9);
        lifetime.expires_date = None;
        assert_eq!(choose_plan(&[lifetime], "psybeam", &minutes()), None);
        assert_eq!(choose_plan(&[held("psybeam", WEEK, "1", 9)], "psybeam", &BTreeMap::new()), None);
    }

    #[test]
    fn a_renewal_starts_a_fresh_allowance() {
        let first = choose_plan(&[held("psybeam", WEEK, "7", 1_000)], "psybeam", &minutes()).unwrap();
        let renewed = choose_plan(&[held("psybeam", WEEK, "7", 605_801_000)], "psybeam", &minutes()).unwrap();
        assert_ne!(first.period, renewed.period);
    }

    #[test]
    fn claims_stop_at_the_limit_and_releases_give_minutes_back() {
        let d1 = LocalD1::migrated();
        let plan = plan(3);
        assert!(block_on(claim(&d1, "psybeam", &plan, 2)).unwrap());
        assert!(!block_on(claim(&d1, "psybeam", &plan, 2)).unwrap());
        assert!(block_on(claim(&d1, "psybeam", &plan, 1)).unwrap());
        assert_eq!(block_on(remaining(&d1, &plan, "psybeam")), 0);
        block_on(release(&d1, "psybeam", &plan.period, 5)).unwrap();
        assert_eq!(block_on(used(&d1, "psybeam", &plan.period)).unwrap(), 0);
        assert_eq!(block_on(remaining(&d1, &plan, "psybeam")), 3);
    }

    #[test]
    fn taking_more_takes_only_what_is_left() {
        let d1 = LocalD1::migrated();
        let plan = plan(5);
        assert!(block_on(claim(&d1, "psybeam", &plan, 1)).unwrap());
        assert_eq!(block_on(take_up_to(&d1, "psybeam", &plan.period, 3)).unwrap(), 3);
        assert_eq!(block_on(take_up_to(&d1, "psybeam", &plan.period, 3)).unwrap(), 1);
        assert_eq!(block_on(take_up_to(&d1, "psybeam", &plan.period, 3)).unwrap(), 0);
        assert_eq!(block_on(take_up_to(&d1, "psybeam", "unknown", 3)).unwrap(), 0);
        assert_eq!(block_on(used(&d1, "psybeam", &plan.period)).unwrap(), 5);
    }

    #[test]
    fn one_subscription_is_one_allowance_across_users_and_apps_stay_apart() {
        let d1 = LocalD1::migrated();
        let plan = plan(1);
        assert!(block_on(claim(&d1, "psybeam", &plan, 1)).unwrap());
        assert!(!block_on(claim(&d1, "psybeam", &plan, 1)).unwrap());
        assert!(block_on(claim(&d1, "other", &plan, 1)).unwrap());
    }

    #[test]
    fn psybeams_row_names_both_plans() {
        let d1 = LocalD1::migrated();
        let plans = block_on(plan_minutes(&d1, "psybeam"));
        assert_eq!(plans.get(WEEK), Some(&120));
        assert_eq!(plans.get(MONTH), Some(&400));
        assert!(block_on(plan_minutes(&d1, "pixie")).is_empty());
    }
}
