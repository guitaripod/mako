//! Realtime translation billed by the second (Midgar D56) and its cost in the books. A session reports the seconds
//! talked and the seconds its connection to the provider stayed open. Talk time is carried per person between sessions
//! and charged a whole credit each time it makes a full credit's worth, so five seconds of practice spend five seconds,
//! not a minute. The carry may go below zero when two legs settle at once; that is prepaid talk time, and the sum of
//! seconds always equals the credits charged times sixty plus the carry. The open connection is what the provider
//! bills, so it is counted in `provider_spend` under `openai` and the tenant's share, and a tenant with a ceiling in
//! `apps.realtime_daily_micro_usd` cannot open new sessions once the day's share reaches it.

use chrono::Utc;
use worker::console_log;

use crate::error::AppError;
use crate::spend::{add, day_of, has_room, tenant_share};
use crate::wallet::d1::{int, D1Exec};

pub const PROVIDER: &str = "openai";

/// gpt-realtime-translate ($0.034 a minute of audio) plus the gpt-4o-mini-transcribe input transcription ($0.003), in
/// millionths of a dollar, as OpenAI's pricing page listed them on 2026-12-05.
pub const MICRO_USD_PER_CONNECTED_MINUTE: u64 = 37_000;

/// No provider session outlives an hour, so a connection reported or inferred as longer is counted as an hour.
pub const LONGEST_SESSION_SECONDS: i64 = 3_600;

/// What a connection open for `seconds` cost, rounded up so no open connection counts as free.
pub fn connected_micro_usd(seconds: i64) -> u64 {
    let seconds = seconds.clamp(0, LONGEST_SESSION_SECONDS) as u64;
    (seconds * MICRO_USD_PER_CONNECTED_MINUTE).div_ceil(60)
}

/// The credits a carry of `total_seconds` makes at `rate` credits a minute, and the seconds left over.
pub fn whole_credits(total_seconds: i64, rate: i64) -> (i64, i64) {
    let minutes = total_seconds.div_euclid(60);
    let left = total_seconds - minutes * 60;
    (minutes.max(0) * rate.max(1), if minutes < 0 { total_seconds } else { left })
}

/// The seconds a person has talked that are not yet charged (negative when talk time was charged ahead).
pub async fn carry_of(db: &impl D1Exec, app_id: &str, user_id: &str) -> Result<i64, AppError> {
    let rows = db
        .rows("SELECT seconds FROM realtime_carry WHERE app_id = ?1 AND user_id = ?2", &[app_id.into(), user_id.into()])
        .await?;
    Ok(rows.first().and_then(|row| int(row, "seconds")).unwrap_or(0))
}

/// Adds a session's talk time to the person's carry and takes out the whole credits it makes. Returns the credits to
/// charge and the carry left.
pub async fn add_talk_time(db: &impl D1Exec, app_id: &str, user_id: &str, seconds: i64, rate: i64) -> Result<(i64, i64), AppError> {
    let now = Utc::now().to_rfc3339();
    let rows = db
        .rows(
            "INSERT INTO realtime_carry (app_id, user_id, seconds, updated_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(app_id, user_id) DO UPDATE SET seconds = seconds + excluded.seconds, updated_at = excluded.updated_at
             RETURNING seconds",
            &[app_id.into(), user_id.into(), seconds.max(0).into(), now.into()],
        )
        .await?;
    let total = rows.first().and_then(|row| int(row, "seconds")).unwrap_or(seconds.max(0));
    let (credits, _) = whole_credits(total, rate);
    let charged_seconds = credits / rate.max(1) * 60;
    if charged_seconds > 0 {
        db.exec(
            "UPDATE realtime_carry SET seconds = seconds - ?3 WHERE app_id = ?1 AND user_id = ?2",
            &[app_id.into(), user_id.into(), charged_seconds.into()],
        )
        .await?;
    }
    Ok((credits, total - charged_seconds))
}

/// Undoes `add_talk_time` when the charge it led to could not be made, so a retried settle counts the seconds once.
pub async fn take_back_talk_time(db: &impl D1Exec, app_id: &str, user_id: &str, seconds: i64, credits: i64, rate: i64) -> Result<(), AppError> {
    let returned = seconds.max(0) - credits / rate.max(1) * 60;
    db.exec(
        "UPDATE realtime_carry SET seconds = seconds - ?3 WHERE app_id = ?1 AND user_id = ?2",
        &[app_id.into(), user_id.into(), returned.into()],
    )
    .await?;
    Ok(())
}

/// The tenant's daily ceiling on open-connection cost, when its `apps` row names a figure above zero.
pub async fn tenant_ceiling(db: &impl D1Exec, app_id: &str) -> Result<Option<u64>, AppError> {
    let rows = db.rows("SELECT realtime_daily_micro_usd FROM apps WHERE app_id = ?1", &[app_id.into()]).await?;
    Ok(rows.first().and_then(|row| int(row, "realtime_daily_micro_usd")).filter(|figure| *figure > 0).map(|figure| figure as u64))
}

/// Whether the tenant may open another realtime session today. A count that cannot be read lets it through: a storage
/// fault must not stop a paid conversation.
pub async fn has_room_today(db: &impl D1Exec, app_id: &str) -> bool {
    let day = day_of(Utc::now());
    match tenant_ceiling(db, app_id).await {
        Ok(Some(ceiling)) => has_room(db, &tenant_share(PROVIDER, app_id), &day, ceiling).await.unwrap_or(true),
        Ok(None) => true,
        Err(error) => {
            console_log!("realtime ceiling could not be read, session allowed: {:?}", error);
            true
        }
    }
}

/// Counts a settled session's open connection under the provider and the tenant's share. A count that cannot be
/// written is logged and the settle still completes.
pub async fn count_connected(db: &impl D1Exec, app_id: &str, connected_seconds: i64) {
    let cost = connected_micro_usd(connected_seconds);
    if cost == 0 {
        return;
    }
    let day = day_of(Utc::now());
    let counted = match add(db, PROVIDER, &day, cost).await {
        Ok(()) => add(db, &tenant_share(PROVIDER, app_id), &day, cost).await,
        Err(error) => Err(error),
    };
    if let Err(error) = counted {
        console_log!("realtime spend of {} micro-USD was not counted: {:?}", cost, error);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::wallet::testing::LocalD1;
    use futures::executor::block_on;

    #[test]
    fn an_open_connection_costs_its_seconds_and_at_most_an_hour() {
        assert_eq!(connected_micro_usd(60), 37_000);
        assert_eq!(connected_micro_usd(1), 617);
        assert_eq!(connected_micro_usd(0), 0);
        assert_eq!(connected_micro_usd(-5), 0);
        assert_eq!(connected_micro_usd(10_000), 2_220_000);
    }

    #[test]
    fn whole_credits_leave_the_seconds_over() {
        assert_eq!(whole_credits(59, 1), (0, 59));
        assert_eq!(whole_credits(60, 1), (1, 0));
        assert_eq!(whole_credits(135, 1), (2, 15));
        assert_eq!(whole_credits(135, 2), (4, 15));
        assert_eq!(whole_credits(-20, 1), (0, -20));
    }

    #[test]
    fn talk_time_is_charged_by_the_second_across_sessions() {
        let d1 = LocalD1::migrated();
        let talk = |s: i64| block_on(add_talk_time(&d1, "psybeam", "u-1", s, 1)).unwrap();
        assert_eq!(talk(5), (0, 5));
        assert_eq!(talk(20), (0, 25));
        assert_eq!(talk(40), (1, 5));
        assert_eq!(talk(130), (2, 15));
        assert_eq!(block_on(carry_of(&d1, "psybeam", "u-1")).unwrap(), 15);
        assert_eq!(block_on(carry_of(&d1, "psybeam", "u-2")).unwrap(), 0);
        assert_eq!(block_on(add_talk_time(&d1, "pixie", "u-1", 59, 1)).unwrap(), (0, 59));
    }

    #[test]
    fn seconds_always_equal_credits_charged_plus_the_carry() {
        let d1 = LocalD1::migrated();
        let mut seconds = 0;
        let mut credits = 0;
        for s in [3, 61, 0, 17, 240, 59, 1, 45] {
            let (charged, carry) = block_on(add_talk_time(&d1, "psybeam", "u-1", s, 1)).unwrap();
            seconds += s;
            credits += charged;
            assert_eq!(seconds, credits * 60 + carry);
            assert!((0..60).contains(&carry));
        }
    }

    #[test]
    fn a_failed_charge_takes_its_seconds_back() {
        let d1 = LocalD1::migrated();
        block_on(add_talk_time(&d1, "psybeam", "u-1", 30, 1)).unwrap();
        let (credits, _) = block_on(add_talk_time(&d1, "psybeam", "u-1", 50, 1)).unwrap();
        assert_eq!(credits, 1);
        block_on(take_back_talk_time(&d1, "psybeam", "u-1", 50, credits, 1)).unwrap();
        assert_eq!(block_on(carry_of(&d1, "psybeam", "u-1")).unwrap(), 30);
    }

    #[test]
    fn psybeam_has_a_twenty_dollar_ceiling_and_stops_at_it() {
        let d1 = LocalD1::migrated();
        assert_eq!(block_on(tenant_ceiling(&d1, "psybeam")).unwrap(), Some(20_000_000));
        assert_eq!(block_on(tenant_ceiling(&d1, "pixie")).unwrap(), None);
        assert!(block_on(has_room_today(&d1, "psybeam")));
        for _ in 0..9 {
            block_on(count_connected(&d1, "psybeam", 3_600));
        }
        assert!(block_on(has_room_today(&d1, "psybeam")));
        block_on(count_connected(&d1, "psybeam", 3_600));
        assert!(!block_on(has_room_today(&d1, "psybeam")));
        assert!(block_on(has_room_today(&d1, "pixie")));
        let day = day_of(Utc::now());
        assert_eq!(block_on(crate::spend::spent(&d1, "openai", &day)).unwrap(), 22_200_000);
    }
}
