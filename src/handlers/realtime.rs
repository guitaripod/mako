use worker::{Request, Response, RouteContext, Result, console_log, Fetch, Method, Headers, RequestInit, Env};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use chrono::{Utc, Duration};
use crate::error::AppError;
use crate::handlers::chat::Provider;
use crate::auth::{authenticate_account, authenticate_with_token};
use crate::credits::get_flat_capability_cost;
use crate::ledgers::{Account, Ledgers};
use crate::wallet::ops::Grant;
use crate::wallet::Kind;
use crate::realtime_billing;

const CAPABILITY: &str = "realtime.translate";
const DEFAULT_RATE_CREDITS: u32 = 1; // 1 credit per minute
/// Up-front affordability guard (minutes). The client keeps two call legs warm
/// at once, so each session reserves only this tiny guard rather than the whole
/// balance; the real cost is billed from the reported minutes at settle.
const RESERVE_GUARD_MINUTES: i32 = 1;
const OPENAI_MINT_TAIL: &str = "realtime/translations/client_secrets";
const OPENAI_SDP_TAIL: &str = "realtime/translations/calls";
const DEFAULT_MODEL: &str = "gpt-realtime-translate";
/// A translations session emits `input_transcript` deltas ONLY when an input
/// transcription model is configured; with none, the client's "what was heard"
/// confirmation line has no data source at all. `gpt-4o-mini-transcribe` adds
/// $0.003/min on top of the $0.034/min translate rate and returns the source in
/// one burst at end of turn — the streaming `gpt-live-transcribe` costs $0.017.
const INPUT_TRANSCRIPTION_MODEL: &str = "gpt-4o-mini-transcribe";

#[derive(Deserialize)]
struct StartRequest {
    /// BCP-47 language the traveler's speech is translated INTO (the local
    /// language). The translate model auto-detects the source, so only the
    /// output language is set at mint.
    language: String,
    model: Option<String>,
}

#[derive(Serialize)]
struct StartResponse {
    session_id: String,
    client_secret: String,
    expires_at: Option<i64>,
    sdp_url: String,
    model: String,
    reserved_minutes: i32,
    rate_credits: u32,
    balance: i32,
    carry_seconds: i64,
}

/// A settle names the talk time either as whole minutes (builds before Midgar D56) or as seconds, with the seconds the
/// connection stayed open when the build reports them.
#[derive(Deserialize)]
struct SettleRequest {
    session_id: String,
    minutes_used: Option<i32>,
    seconds_used: Option<i64>,
    connected_seconds: Option<i64>,
}

#[derive(Serialize)]
struct SettleResponse {
    settled: bool,
    minutes_charged: i32,
    refunded_credits: i32,
    balance: i32,
    carry_seconds: i64,
}

pub async fn start(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    match start_inner(req, ctx).await {
        Ok(r) => Ok(r),
        Err(e) => e.to_response(),
    }
}

pub async fn settle(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    match settle_inner(req, ctx).await {
        Ok(r) => Ok(r),
        Err(e) => e.to_response(),
    }
}

async fn start_inner(mut req: Request, ctx: RouteContext<()>) -> std::result::Result<Response, AppError> {
    let db = ctx.env.d1("DB")?;
    let auth = authenticate_with_token(&req, &ctx.env, &db).await?;
    let ledgers = Ledgers::new(&ctx.env, &db);
    crate::rate_limit::enforce_write_rate_limit(&ctx.env, &auth.app_id, &auth.user_id, "realtime.start").await?;

    let body: StartRequest = req
        .json()
        .await
        .map_err(|_| AppError::BadRequest("Invalid request body".to_string()))?;
    if body.language.trim().is_empty() {
        return Err(AppError::BadRequest("language is required".to_string()));
    }
    let model = body.model.clone().unwrap_or_else(|| DEFAULT_MODEL.to_string());
    if !realtime_billing::has_room_today(&db, &auth.app_id).await {
        console_log!("realtime ceiling reached for today; session for {} refused", auth.app_id);
        return Err(AppError::RateLimitExceeded);
    }

    let rate = get_flat_capability_cost(&auth.app_id, CAPABILITY, &db)
        .await
        .unwrap_or(DEFAULT_RATE_CREDITS)
        .max(1);
    let balance = ledgers.get_user_balance(&auth.account).await?;
    let affordable_minutes = balance / rate as i32;
    if affordable_minutes < 1 {
        ledgers.record_paywall_event(&auth.account, CAPABILITY, balance).await;
        return Err(AppError::PaymentRequired(
            format!("Insufficient credits. Need {} per minute, have {}.", rate, balance),
            Some(balance),
        ));
    }
    let reserved_minutes = RESERVE_GUARD_MINUTES.min(affordable_minutes);
    let reserved_credits = reserved_minutes as u32 * rate;
    let session_id = Uuid::new_v4().to_string();

    // Reserve up-front; settle refunds the unused remainder. Deduct BEFORE the
    // mint so a session can never be opened without being paid for.
    let new_balance = ledgers
        .deduct_credits(&auth.account, reserved_credits, "realtime.translate reservation", &session_id)
        .await
    .map_err(AppError::from)?;

    let (client_secret, expires_at) = match mint_ephemeral(&ctx.env, &model, &body.language).await {
        Ok(m) => m,
        Err(e) => {
            // No session was opened — give the reservation back.
            let refund = Grant {
                key: format!("refund:{session_id}"),
                kind: Kind::Refund,
                source: "usage",
                amount: reserved_credits,
                description: "realtime.translate mint failed",
                reference: Some(&session_id),
            };
            if let Err(refund_err) = ledgers.grant(&auth.account, &refund).await {
                console_log!(
                    "realtime start: mint failed AND refund of {} credits failed for {}/{}: {:?}",
                    reserved_credits, auth.app_id, auth.user_id, refund_err
                );
            }
            return Err(e);
        }
    };

    let now = Utc::now().to_rfc3339();
    db.prepare(
        "INSERT INTO realtime_sessions (id, app_id, user_id, capability, rate_credits, reserved_minutes, reserved_credits, settled, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, 0, ?)",
    )
    .bind(&[
        session_id.clone().into(),
        auth.app_id.clone().into(),
        auth.user_id.clone().into(),
        CAPABILITY.into(),
        rate.into(),
        reserved_minutes.into(),
        reserved_credits.into(),
        now.into(),
    ])?
    .run()
    .await?;
    let carry_seconds = realtime_billing::carry_of(&db, &auth.app_id, &auth.user_id).await.unwrap_or(0);

    Response::from_json(&StartResponse {
        session_id,
        client_secret,
        expires_at,
        sdp_url: crate::providers::route::direct_url(&Provider::OpenAI, OPENAI_SDP_TAIL),
        model,
        reserved_minutes,
        rate_credits: rate,
        balance: new_balance,
        carry_seconds,
    })
    .map_err(AppError::from)
}

async fn settle_inner(mut req: Request, ctx: RouteContext<()>) -> std::result::Result<Response, AppError> {
    let db = ctx.env.d1("DB")?;
    let auth = authenticate_account(&req, &ctx.env, &db).await?;
    let ledgers = Ledgers::new(&ctx.env, &db);
    let body: SettleRequest = req
        .json()
        .await
        .map_err(|_| AppError::BadRequest("Invalid request body".to_string()))?;

    let row = db
        .prepare(
            "SELECT rate_credits, reserved_credits, settled, created_at
             FROM realtime_sessions WHERE id = ?1 AND app_id = ?2 AND user_id = ?3",
        )
        .bind(&[
            body.session_id.clone().into(),
            auth.app_id.clone().into(),
            auth.user_id.clone().into(),
        ])?
        .first::<Value>(None)
        .await?
        .ok_or_else(|| AppError::NotFound("session not found".to_string()))?;

    let already_settled = row.get("settled").and_then(|v| v.as_i64()).unwrap_or(0) != 0;
    let reserved_credits = row.get("reserved_credits").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let rate = row.get("rate_credits").and_then(|v| v.as_i64()).unwrap_or(1).max(1) as i32;

    if already_settled {
        return settled_noop(&ledgers, &auth.account, &db, &auth.app_id, &auth.user_id).await;
    }

    let connected = body.connected_seconds.unwrap_or_else(|| wall_seconds(&row)).clamp(0, realtime_billing::LONGEST_SESSION_SECONDS);
    let now = Utc::now().to_rfc3339();

    let claim = db
        .prepare(
            "UPDATE realtime_sessions SET settled = 1, settled_at = ?, actual_minutes = 0, actual_seconds = ?, connected_seconds = ?
             WHERE id = ? AND app_id = ? AND user_id = ? AND settled = 0",
        )
        .bind(&[
            now.into(),
            body.seconds_used.map(|s| (s.max(0) as f64).into()).unwrap_or(worker::wasm_bindgen::JsValue::NULL),
            (connected as f64).into(),
            body.session_id.clone().into(),
            auth.app_id.clone().into(),
            auth.user_id.clone().into(),
        ])?
        .run()
        .await?;
    let won = claim.meta().ok().flatten().and_then(|m| m.changes).unwrap_or(0) > 0;
    if !won {
        return settled_noop(&ledgers, &auth.account, &db, &auth.app_id, &auth.user_id).await;
    }
    let (charged, carry_seconds) = match body.seconds_used {
        Some(seconds) => match realtime_billing::add_talk_time(&db, &auth.app_id, &auth.user_id, seconds, rate as i64).await {
            Ok((credits, carry)) => (credits as i32, carry),
            Err(e) => {
                unclaim(&db, &body.session_id).await;
                return Err(e);
            }
        },
        None => (body.minutes_used.unwrap_or(0).max(0) * rate, 0),
    };

    match bill_settlement(&ledgers, &auth.account, charged, reserved_credits, &body.session_id).await {
        Ok((balance, refund)) => {
            realtime_billing::count_connected(&db, &auth.app_id, connected).await;
            console_log!(
                "realtime settle app={} credits={} connected_s={} refund={} balance={}",
                auth.app_id, charged, connected, refund, balance
            );
            let _ = db
                .prepare("UPDATE realtime_sessions SET actual_minutes = ?, refunded_credits = ? WHERE id = ?")
                .bind(&[(charged / rate).into(), refund.into(), body.session_id.clone().into()])?
                .run()
                .await;
            Response::from_json(&SettleResponse {
                settled: true,
                minutes_charged: charged / rate,
                refunded_credits: refund,
                balance,
                carry_seconds,
            })
            .map_err(AppError::from)
        }
        Err(e) => {
            if let Some(seconds) = body.seconds_used {
                let _ = realtime_billing::take_back_talk_time(&db, &auth.app_id, &auth.user_id, seconds, charged as i64, rate as i64).await;
            }
            unclaim(&db, &body.session_id).await;
            Err(e)
        }
    }
}

/// Opens a claimed session again after its bill could not be made, so the client's retry settles it.
async fn unclaim(db: &worker::D1Database, session_id: &str) {
    if let Ok(stmt) = db
        .prepare("UPDATE realtime_sessions SET settled = 0, settled_at = NULL, actual_minutes = NULL, actual_seconds = NULL, connected_seconds = NULL WHERE id = ?")
        .bind(&[session_id.into()])
    {
        let _ = stmt.run().await;
    }
}

/// How long a session has been open by the clock, for builds that do not report their connected time.
fn wall_seconds(row: &Value) -> i64 {
    row.get("created_at")
        .and_then(|v| v.as_str())
        .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
        .map(|opened| (Utc::now() - opened.with_timezone(&Utc)).num_seconds())
        .unwrap_or(0)
}

async fn settled_noop(
    ledgers: &Ledgers<'_>,
    account: &Account,
    db: &worker::D1Database,
    app_id: &str,
    user_id: &str,
) -> std::result::Result<Response, AppError> {
    let balance = ledgers.get_user_balance(account).await?;
    let carry_seconds = realtime_billing::carry_of(db, app_id, user_id).await.unwrap_or(0);
    Response::from_json(&SettleResponse {
        settled: true,
        minutes_charged: 0,
        refunded_credits: 0,
        balance,
        carry_seconds,
    })
    .map_err(AppError::from)
}

/// Bills the charged credits against the up-front reservation: deducts the
/// remainder beyond the guard (floored at the available balance) when the
/// session ran over, or refunds the unused guard when it ran under. Returns the
/// resulting balance and the refunded amount.
async fn bill_settlement(
    ledgers: &Ledgers<'_>,
    account: &Account,
    charged: i32,
    reserved_credits: i32,
    session_id: &str,
) -> std::result::Result<(i32, i32), AppError> {
    let mut balance = ledgers.get_user_balance(account).await?;
    let mut refund: i32 = 0;
    if charged > reserved_credits {
        let extra = (charged - reserved_credits).min(balance.max(0)) as u32;
        if extra > 0 {
            balance = ledgers
                .deduct_credits_keyed(account, extra, "realtime.translate", session_id, &format!("settle:{session_id}"))
                .await
                .map_err(AppError::from)?;
        }
    } else {
        refund = (reserved_credits - charged).max(0);
        if refund > 0 {
            let unused = Grant {
                key: format!("settle:{session_id}"),
                kind: Kind::Refund,
                source: "usage",
                amount: refund as u32,
                description: "realtime.translate unused",
                reference: Some(session_id),
            };
            balance = ledgers.grant(account, &unused).await.map_err(AppError::from)?.balance;
        }
    }
    Ok((balance, refund))
}

/// Refunds reservations that were deducted up-front in `/start` but can never
/// be settled by the client: the mint was cancelled in flight (a GPS language
/// change tears down a warm session before its session id is known), or the
/// app was killed/crashed/lost the network mid-`/start`. The 1-minute guard
/// would otherwise stay charged for a session that never ran. Only sweeps rows
/// older than the provider's one-hour session limit plus a margin, a window no
/// live session could survive (the client settles on
/// every leg teardown — background, language change, hang-up), and claims each
/// row before refunding so it can never race a concurrent `/settle` into a
/// double refund. Refund-only: it never deducts, so the worst case of an
/// over-eager sweep is forgoing a charge, never overcharging a user.
pub async fn sweep_orphaned_reservations(env: &Env) -> std::result::Result<u32, AppError> {
    let db = env.d1("DB")?;
    let ledgers = Ledgers::new(env, &db);
    let cutoff = (Utc::now() - Duration::minutes(65)).to_rfc3339();
    let rows = db
        .prepare(
            "SELECT id, app_id, user_id, reserved_credits FROM realtime_sessions
             WHERE settled = 0 AND created_at < ?1 LIMIT 200",
        )
        .bind(&[cutoff.into()])?
        .all()
        .await?
        .results::<Value>()?;

    let mut refunded = 0u32;
    for row in rows {
        let id = row.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let app_id = row.get("app_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let user_id = row.get("user_id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let reserved = row.get("reserved_credits").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
        if id.is_empty() {
            continue;
        }

        let now = Utc::now().to_rfc3339();
        let claim = db
            .prepare(
                "UPDATE realtime_sessions SET settled = 1, settled_at = ?1, actual_minutes = 0
                 WHERE id = ?2 AND settled = 0",
            )
            .bind(&[now.into(), id.clone().into()])?
            .run()
            .await?;
        let won = claim.meta().ok().flatten().and_then(|m| m.changes).unwrap_or(0) > 0;
        if !won {
            continue;
        }

        if reserved > 0 {
            let orphan = Grant {
                key: format!("sweep:{id}"),
                kind: Kind::Refund,
                source: "usage",
                amount: reserved as u32,
                description: "realtime.translate orphaned reservation",
                reference: Some(&id),
            };
            let granted = match ledgers.account_for_user(&app_id, &user_id).await {
                Ok(target) => ledgers.grant(&target, &orphan).await.map(|_| ()),
                Err(e) => Err(e),
            };
            match granted {
                Ok(()) => {
                    let _ = db
                        .prepare("UPDATE realtime_sessions SET refunded_credits = ?1 WHERE id = ?2")
                        .bind(&[reserved.into(), id.clone().into()])?
                        .run()
                        .await;
                }
                Err(_) => {
                    let _ = db
                        .prepare("UPDATE realtime_sessions SET settled = 0, settled_at = NULL, actual_minutes = NULL WHERE id = ?1")
                        .bind(&[id.clone().into()])?
                        .run()
                        .await;
                    continue;
                }
            }
        }
        refunded += 1;
    }
    Ok(refunded)
}

/// Mints the ephemeral OpenAI realtime-translations client secret. The audio
/// itself is exchanged device<->OpenAI over WebRTC; the worker only mints + meters.
async fn mint_ephemeral(
    env: &Env,
    model: &str,
    language: &str,
) -> std::result::Result<(String, Option<i64>), AppError> {
    let api_key = env
        .secret("OPENAI_API_KEY")
        .map_err(|_| AppError::InternalError("OPENAI_API_KEY not configured".to_string()))?
        .to_string();

    let body = json!({
        "session": {
            "model": model,
            "audio": {
                "input": { "transcription": { "model": INPUT_TRANSCRIPTION_MODEL } },
                "output": { "language": language }
            }
        }
    });
    let headers = Headers::new();
    headers.set("Authorization", &format!("Bearer {}", api_key))?;
    headers.set("Content-Type", "application/json")?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(worker::wasm_bindgen::JsValue::from_str(&body.to_string())));
    let request = Request::new_with_init(&crate::providers::route::Routing::direct().route(&Provider::OpenAI, OPENAI_MINT_TAIL).url, &init)?;
    let mut resp = Fetch::Request(request).send().await?;

    if resp.status_code() >= 400 {
        let status = resp.status_code();
        let detail = resp.text().await.unwrap_or_default();
        console_log!("realtime mint error {}", crate::redact::provider_error_summary(status, &detail));
        return Err(AppError::InternalError("Realtime mint failed".to_string()));
    }

    let v: Value = resp
        .json()
        .await
        .map_err(|e| AppError::InternalError(format!("mint parse: {}", e)))?;
    let value = v
        .get("value")
        .and_then(|x| x.as_str())
        .or_else(|| v.get("client_secret").and_then(|c| c.get("value")).and_then(|x| x.as_str()))
        .ok_or_else(|| AppError::InternalError("mint: no client secret".to_string()))?
        .to_string();
    let expires_at = v.get("expires_at").and_then(|x| x.as_i64());
    Ok((value, expires_at))
}
