//! What a model provider has cost today, counted in millionths of a dollar from each call's token usage, and the
//! ceiling that stops calls for the rest of the UTC day once that much is spent. Anthropic is the provider with a
//! ceiling: its monthly credit carries features in every app (Midgar D39), and no per-user limit bounds the day's
//! total. Image requests to Gemini and OpenAI are counted too, without a ceiling, so a day's image spend stays
//! readable after the accounts that asked are deleted with their usage records (2026-11-15).

use chrono::{DateTime, Utc};
use worker::{console_log, Env};

use crate::error::AppError;
use crate::providers::needs::Resolution;
use crate::wallet::d1::D1Exec;

pub const ANTHROPIC: &str = "anthropic";

const ANTHROPIC_CEILING_VAR: &str = "ANTHROPIC_DAILY_SPEND_LIMIT_USD";
const DEFAULT_ANTHROPIC_CEILING_USD: f64 = 2.00;
const MICRO_PER_USD: f64 = 1_000_000.0;

/// What a call cost in millionths of a dollar. Prices are dollars per million tokens, so tokens times price is
/// already in millionths; a fraction rounds up, so no call counts as free.
pub fn micro_usd(prices: (f64, f64), prompt_tokens: u64, output_tokens: u64) -> u64 {
    let (input, output) = prices;
    (prompt_tokens as f64 * input + output_tokens as f64 * output).ceil() as u64
}

/// The ceiling in millionths of a dollar: the configured dollars, or the default when the setting is missing, not a
/// number or not above zero. A typo must never read as "no ceiling" or as "nothing allowed".
pub fn ceiling_micro_usd(configured: Option<&str>) -> u64 {
    let dollars = configured
        .and_then(|text| text.trim().parse::<f64>().ok())
        .filter(|dollars| dollars.is_finite() && *dollars > 0.0)
        .unwrap_or(DEFAULT_ANTHROPIC_CEILING_USD);
    (dollars * MICRO_PER_USD).round() as u64
}

/// The UTC day a moment falls on, as `2026-11-13`: the key a day's total is kept under, so the count starts over at
/// midnight UTC without anything resetting it.
pub fn day_of(moment: DateTime<Utc>) -> String {
    moment.format("%Y-%m-%d").to_string()
}

/// What `provider` has cost on `day`, in millionths of a dollar.
pub async fn spent(db: &impl D1Exec, provider: &str, day: &str) -> Result<u64, AppError> {
    let rows = db
        .rows("SELECT micro_usd FROM provider_spend WHERE day = ?1 AND provider = ?2", &[day.into(), provider.into()])
        .await?;
    Ok(rows.first().and_then(|row| row.get("micro_usd")).and_then(|value| value.as_i64()).unwrap_or(0).max(0) as u64)
}

/// Adds a call's cost to the day's total for `provider`.
pub async fn add(db: &impl D1Exec, provider: &str, day: &str, micro_usd: u64) -> Result<(), AppError> {
    db.exec(
        "INSERT INTO provider_spend (day, provider, micro_usd, calls) VALUES (?1, ?2, ?3, 1)
         ON CONFLICT(day, provider) DO UPDATE SET micro_usd = micro_usd + excluded.micro_usd, calls = calls + 1",
        &[day.into(), provider.into(), (micro_usd as i64).into()],
    )
    .await?;
    Ok(())
}

/// Whether a call to `provider` may go out: false once the day's total has reached the ceiling.
pub async fn has_room(db: &impl D1Exec, provider: &str, day: &str, ceiling_micro_usd: u64) -> Result<bool, AppError> {
    Ok(spent(db, provider, day).await? < ceiling_micro_usd)
}

/// The name a tenant's own share of a provider's spend is kept under in `provider_spend`.
pub fn tenant_share(provider: &str, app_id: &str) -> String {
    format!("{provider}:{app_id}")
}

/// The most a tenant's own Anthropic calls may cost in a day, when its `apps` row names a figure above zero.
pub async fn tenant_ceiling(db: &impl D1Exec, app_id: &str) -> Result<Option<u64>, AppError> {
    let rows = db.rows("SELECT anthropic_daily_micro_usd FROM apps WHERE app_id = ?1", &[app_id.into()]).await?;
    Ok(rows
        .first()
        .and_then(|row| row.get("anthropic_daily_micro_usd"))
        .and_then(|value| value.as_i64())
        .filter(|figure| *figure > 0)
        .map(|figure| figure as u64))
}

/// Whether an Anthropic call for `app_id` may go out: the day's total is under the ceiling every tenant shares, and
/// the tenant's own share is under its own ceiling when it has one.
pub async fn anthropic_has_room(db: &impl D1Exec, app_id: &str, day: &str, shared_ceiling: u64) -> Result<bool, AppError> {
    if !has_room(db, ANTHROPIC, day, shared_ceiling).await? {
        return Ok(false);
    }
    match tenant_ceiling(db, app_id).await? {
        Some(own_ceiling) => has_room(db, &tenant_share(ANTHROPIC, app_id), day, own_ceiling).await,
        None => Ok(true),
    }
}

/// Whether a Midgar service may make an Anthropic call of its own (`internal_messages.rs`): its share is under its
/// ceiling, and the day's total leaves the last quarter of the shared ceiling to what people paid for.
pub async fn share_has_room(db: &impl D1Exec, share: &str, day: &str, own_ceiling: u64, shared_ceiling: u64) -> Result<bool, AppError> {
    Ok(has_room(db, ANTHROPIC, day, shared_ceiling / 4 * 3).await? && has_room(db, &tenant_share(ANTHROPIC, share), day, own_ceiling).await?)
}

/// Adds an answered Anthropic call to the day's total and to the tenant's own share of it.
pub async fn add_anthropic(db: &impl D1Exec, app_id: &str, day: &str, micro_usd: u64) -> Result<(), AppError> {
    add(db, ANTHROPIC, day, micro_usd).await?;
    add(db, &tenant_share(ANTHROPIC, app_id), day, micro_usd).await
}

/// The day's ceiling across every caller, as this worker is configured.
pub fn anthropic_ceiling(env: &Env) -> u64 {
    ceiling_micro_usd(env.var(ANTHROPIC_CEILING_VAR).ok().map(|value| value.to_string()).as_deref())
}

/// Refuses an Anthropic call with the rate-limit error once today's Anthropic spend, or this tenant's share of it,
/// has reached its ceiling. A count that cannot be read lets the call through: a storage fault must not turn off a
/// paid feature.
pub async fn refuse_anthropic_over_ceiling(env: &Env, db: &impl D1Exec, app_id: &str) -> Result<(), AppError> {
    match anthropic_has_room(db, app_id, &day_of(Utc::now()), anthropic_ceiling(env)).await {
        Ok(true) => Ok(()),
        Ok(false) => {
            console_log!("Anthropic spend ceiling reached for today; call for {} refused", app_id);
            Err(AppError::RateLimitExceeded)
        }
        Err(error) => {
            console_log!("Anthropic spend could not be read, call allowed: {:?}", error);
            Ok(())
        }
    }
}

/// What `images` images from a Gemini image model cost at a size, in millionths of a dollar, as Google's AI Studio pricing
/// page listed them on 2026-12-27. The models only ever asked for 1K have the one price. A model not listed costs nothing
/// here, and its requests still count.
pub fn gemini_image_micro_usd(model: &str, images: u32, resolution: Resolution) -> u64 {
    let each: u64 = match model {
        "gemini-nano-banana-3" | "gemini-nano-banana-2.1" => match resolution {
            Resolution::OneK => 33_600,
            Resolution::TwoK => 50_400,
            Resolution::FourK => 113_000,
        },
        "gemini-3.1-flash-lite-image" => 33_600,
        "gemini-3.1-flash-image" => 67_000,
        "gemini-3-pro-image" | "gemini-3-pro-image-preview" | "nano-banana-pro" => 134_000,
        "gemini-2.5-flash-image" => 39_000,
        _ => 0,
    };
    each * images as u64
}

/// What an answered image request cost: Gemini by its per-image price, OpenAI by its token usage, Workers AI by
/// klein 4B's list price per picture (the free daily neurons make most of them free in fact).
pub fn image_micro_usd(provider: &str, model: &str, images: u32, resolution: Resolution, usage: Option<&crate::models::ImageUsage>) -> u64 {
    match provider {
        "gemini" => gemini_image_micro_usd(model, images, resolution),
        "openai" => usage.map(|u| (crate::credits::calculate_openai_cost_usd(u) * MICRO_PER_USD).ceil() as u64).unwrap_or(0),
        "workers-ai" => crate::providers::workers_ai::KLEIN_4B_MICRO_USD_PER_IMAGE * images as u64,
        _ => 0,
    }
}

/// Counts an answered image request that made at least one image under its provider and the tenant's share. A count
/// that cannot be written is logged and the images still go back.
pub async fn count_images(
    db: &impl D1Exec,
    app_id: &str,
    provider: &str,
    model: &str,
    images: u32,
    resolution: Resolution,
    usage: Option<&crate::models::ImageUsage>,
) {
    if images == 0 || provider.is_empty() {
        return;
    }
    let cost = image_micro_usd(provider, model, images, resolution, usage);
    let day = day_of(Utc::now());
    let counted = match add(db, provider, &day, cost).await {
        Ok(()) => add(db, &tenant_share(provider, app_id), &day, cost).await,
        Err(error) => Err(error),
    };
    if let Err(error) = counted {
        console_log!("{} image spend of {} micro-USD was not counted: {:?}", provider, cost, error);
    }
}

/// Counts an Anthropic call that was answered. A count that cannot be written is logged and the answer still goes
/// back to the person who paid for it.
pub async fn count_anthropic(db: &impl D1Exec, app_id: &str, prices: (f64, f64), prompt_tokens: u64, output_tokens: u64) {
    let cost = micro_usd(prices, prompt_tokens, output_tokens);
    if let Err(error) = add_anthropic(db, app_id, &day_of(Utc::now()), cost).await {
        console_log!("Anthropic spend of {} micro-USD was not counted: {:?}", cost, error);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::wallet::testing::LocalD1;
    use chrono::TimeZone;
    use futures::executor::block_on;

    const HAIKU: (f64, f64) = (0.10, 0.50);

    #[test]
    fn a_call_costs_its_tokens_at_the_models_prices() {
        assert_eq!(micro_usd(HAIKU, 1_000_000, 1_000_000), 600_000);
        assert_eq!(micro_usd(HAIKU, 30_000, 2_000), 4_000);
        assert_eq!(micro_usd((3.00, 15.00), 1_000, 1_000), 18_000);
    }

    #[test]
    fn a_fraction_of_a_millionth_rounds_up_and_nothing_costs_nothing() {
        assert_eq!(micro_usd(HAIKU, 1, 0), 1);
        assert_eq!(micro_usd(HAIKU, 11, 1), 2);
        assert_eq!(micro_usd(HAIKU, 0, 0), 0);
    }

    #[test]
    fn the_ceiling_is_the_setting_or_two_dollars() {
        assert_eq!(ceiling_micro_usd(Some("2.00")), 2_000_000);
        assert_eq!(ceiling_micro_usd(Some(" 0.50 ")), 500_000);
        assert_eq!(ceiling_micro_usd(None), 2_000_000);
        for wrong in ["", "two", "0", "-1", "NaN", "inf"] {
            assert_eq!(ceiling_micro_usd(Some(wrong)), 2_000_000, "{wrong}");
        }
    }

    #[test]
    fn gemini_images_cost_their_listed_price_and_unknown_models_nothing() {
        assert_eq!(gemini_image_micro_usd("gemini-nano-banana-2.1", 1, Resolution::OneK), 33_600);
        assert_eq!(gemini_image_micro_usd("gemini-nano-banana-3", 1, Resolution::OneK), 33_600);
        assert_eq!(gemini_image_micro_usd("gemini-3.1-flash-image", 2, Resolution::OneK), 134_000);
        assert_eq!(gemini_image_micro_usd("gemini-3-pro-image", 1, Resolution::OneK), 134_000);
        assert_eq!(gemini_image_micro_usd("standard", 1, Resolution::OneK), 0);
        assert_eq!(gemini_image_micro_usd("gemini-nano-banana-3", 2, Resolution::TwoK), 100_800);
        assert_eq!(gemini_image_micro_usd("gemini-nano-banana-2.1", 1, Resolution::FourK), 113_000);
        assert_eq!(image_micro_usd("gemini", "gemini-nano-banana-2.1", 3, Resolution::OneK, None), 100_800);
        assert_eq!(image_micro_usd("workers-ai", "@cf/black-forest-labs/flux-2-klein-4b", 2, Resolution::OneK, None), 2_296);
        assert_eq!(image_micro_usd("openai", "gpt-image-2", 1, Resolution::OneK, None), 0);
        assert_eq!(image_micro_usd("mock", "x", 1, Resolution::OneK, None), 0);
    }

    #[test]
    fn image_requests_count_per_provider_and_tenant() {
        let d1 = LocalD1::migrated();
        block_on(count_images(&d1, "pixie", "gemini", "gemini-nano-banana-2.1", 2, Resolution::OneK, None));
        block_on(count_images(&d1, "pixie", "gemini", "gemini-nano-banana-2.1", 1, Resolution::OneK, None));
        block_on(count_images(&d1, "pixie", "gemini", "gemini-nano-banana-2.1", 0, Resolution::OneK, None));
        let today = day_of(Utc::now());
        assert_eq!(block_on(spent(&d1, "gemini", &today)).unwrap(), 100_800);
        assert_eq!(block_on(spent(&d1, "gemini:pixie", &today)).unwrap(), 100_800);
        assert_eq!(d1.int("SELECT calls FROM provider_spend WHERE provider = 'gemini'", &[]), 2);
        assert_eq!(block_on(spent(&d1, ANTHROPIC, &today)).unwrap(), 0);
    }

    #[test]
    fn the_day_is_the_utc_date() {
        assert_eq!(day_of(Utc.with_ymd_and_hms(2026, 11, 13, 23, 59, 59).unwrap()), "2026-11-13");
        assert_eq!(day_of(Utc.with_ymd_and_hms(2026, 11, 14, 0, 0, 0).unwrap()), "2026-11-14");
    }

    #[test]
    fn calls_add_up_per_provider_and_day() {
        let d1 = LocalD1::migrated();
        assert_eq!(block_on(spent(&d1, ANTHROPIC, "2026-11-13")).unwrap(), 0);
        block_on(add(&d1, ANTHROPIC, "2026-11-13", 4_000)).unwrap();
        block_on(add(&d1, ANTHROPIC, "2026-11-13", 6_500)).unwrap();
        block_on(add(&d1, "openai", "2026-11-13", 900_000)).unwrap();
        assert_eq!(block_on(spent(&d1, ANTHROPIC, "2026-11-13")).unwrap(), 10_500);
        assert_eq!(d1.int("SELECT calls FROM provider_spend WHERE day = '2026-11-13' AND provider = 'anthropic'", &[]), 2);
        assert_eq!(block_on(spent(&d1, ANTHROPIC, "2026-11-14")).unwrap(), 0);
    }

    #[test]
    fn calls_stop_at_the_ceiling_and_start_again_the_next_day() {
        let d1 = LocalD1::migrated();
        let room = |day: &str| block_on(has_room(&d1, ANTHROPIC, day, 2_000_000)).unwrap();
        assert!(room("2026-11-13"));
        block_on(add(&d1, ANTHROPIC, "2026-11-13", 1_999_999)).unwrap();
        assert!(room("2026-11-13"));
        block_on(add(&d1, ANTHROPIC, "2026-11-13", 1)).unwrap();
        assert!(!room("2026-11-13"));
        assert!(room("2026-11-14"));
    }

    #[test]
    fn a_tenant_with_its_own_ceiling_stops_alone_and_the_shared_ceiling_stops_everyone() {
        let d1 = LocalD1::migrated();
        let room = |app: &str| block_on(anthropic_has_room(&d1, app, "2026-11-13", 2_000_000)).unwrap();
        assert_eq!(block_on(tenant_ceiling(&d1, "crucible")).unwrap(), Some(750_000));
        assert_eq!(block_on(tenant_ceiling(&d1, "dreameater")).unwrap(), None);
        block_on(add_anthropic(&d1, "crucible", "2026-11-13", 749_999)).unwrap();
        assert!(room("crucible"));
        block_on(add_anthropic(&d1, "crucible", "2026-11-13", 1)).unwrap();
        assert!(!room("crucible"));
        assert!(room("dreameater"));
        assert_eq!(block_on(spent(&d1, ANTHROPIC, "2026-11-13")).unwrap(), 750_000);
        block_on(add_anthropic(&d1, "dreameater", "2026-11-13", 1_250_000)).unwrap();
        assert!(!room("dreameater"));
        assert!(block_on(anthropic_has_room(&d1, "crucible", "2026-11-14", 2_000_000)).unwrap());
    }

    #[test]
    fn a_service_stops_at_its_share_and_leaves_the_last_quarter_to_paid_calls() {
        let d1 = LocalD1::migrated();
        let room = || block_on(share_has_room(&d1, "bug-board", "2026-12-22", 500_000, 2_000_000)).unwrap();
        assert!(room());
        block_on(add_anthropic(&d1, "bug-board", "2026-12-22", 499_999)).unwrap();
        assert!(room());
        block_on(add_anthropic(&d1, "bug-board", "2026-12-22", 1)).unwrap();
        assert!(!room());
        assert!(block_on(anthropic_has_room(&d1, "dreameater", "2026-12-22", 2_000_000)).unwrap());

        let busy = LocalD1::migrated();
        block_on(add_anthropic(&busy, "dreameater", "2026-12-22", 1_500_000)).unwrap();
        assert!(!block_on(share_has_room(&busy, "bug-board", "2026-12-22", 500_000, 2_000_000)).unwrap());
        assert!(block_on(anthropic_has_room(&busy, "dreameater", "2026-12-22", 2_000_000)).unwrap());
    }

    #[test]
    fn another_providers_spend_never_stops_anthropic() {
        let d1 = LocalD1::migrated();
        block_on(add(&d1, "openai", "2026-11-13", 50_000_000)).unwrap();
        assert!(block_on(has_room(&d1, ANTHROPIC, "2026-11-13", 2_000_000)).unwrap());
    }
}
