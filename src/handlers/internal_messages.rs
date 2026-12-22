use chrono::Utc;
use serde_json::{json, Value};
use worker::{D1Database, Env, Headers, Request, Response, Result, RouteContext};

use crate::error::AppError;
use crate::handlers::chat::{model_prices, Provider, ANTHROPIC_MESSAGES_TAIL, ANTHROPIC_VERSION};
use crate::handlers::chat_alias::post_json;
use crate::internal;
use crate::internal_messages::{self, Ask, Failure};
use crate::providers::route::Routing;
use crate::spend;

/// `POST /internal/messages`: one structured answer from Claude Haiku for the Bug Board (D70). Needs
/// `BOARD_MODEL_SECRET` in `X-Midgar-Internal`; without the secret the route is 404. Answers `{"output": {...}}`, 402
/// once the caller's share of the day's model money is spent, 422 when the model declined or ran out of room.
pub async fn answer(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    match answer_inner(&mut req, &ctx.env).await {
        Ok(output) => Response::from_json(&json!({ "output": output })),
        Err(error) => error.to_response(),
    }
}

async fn answer_inner(req: &mut Request, env: &Env) -> std::result::Result<Value, AppError> {
    internal::require(req, env, internal_messages::BOARD_SECRET)?;
    let ask: Ask = serde_json::from_str(&req.text().await?).map_err(|_| unreadable("The body"))?;
    internal_messages::check(&ask).map_err(AppError::BadRequest)?;
    if crate::mock::enabled(env) {
        return serde_json::from_str(ask.schema.get()).map(|schema| crate::chat_alias::sample_for_schema(&schema)).map_err(|_| unreadable("The schema"));
    }
    let db = env.d1("DB")?;
    let ceiling = internal_messages::ceiling_of(&ask.share).unwrap_or(0);
    if !spend::share_has_room(&db, &ask.share, &spend::day_of(Utc::now()), ceiling, spend::anthropic_ceiling(env)).await? {
        return Err(AppError::PaymentRequired("Today's share is spent.".to_string(), None));
    }
    let reply = ask_claude(env, &db, &ask).await?;
    let (prompt_tokens, output_tokens) = internal_messages::tokens(&reply);
    spend::count_anthropic(&db, &ask.share, model_prices(internal_messages::MODEL), prompt_tokens, output_tokens).await;
    internal_messages::output(&reply).map_err(|failure| match failure {
        Failure::Final => AppError::ContentBlocked,
        Failure::Broken => AppError::InternalError("Claude's answer was not the JSON it had to be".to_string()),
    })
}

fn unreadable(what: &str) -> AppError {
    AppError::BadRequest(format!("{} is not JSON of the right shape.", what))
}

/// The share's name stands where a tenant's would. No tenant has it, so a gateway in between would keep no log.
async fn ask_claude(env: &Env, db: &D1Database, ask: &Ask) -> std::result::Result<Value, AppError> {
    let secret = Provider::Anthropic.secret_name();
    let api_key = env.secret(secret).map_err(|_| AppError::InternalError(format!("{} not configured", secret)))?.to_string();
    let route = Routing::for_tenant(env, db, &ask.share).await?.route(&Provider::Anthropic, ANTHROPIC_MESSAGES_TAIL);
    let headers = Headers::new();
    headers.set("Content-Type", "application/json")?;
    headers.set("x-api-key", &api_key)?;
    headers.set("anthropic-version", ANTHROPIC_VERSION)?;
    route.apply(&headers)?;
    let body = internal_messages::body(ask).map_err(|_| unreadable("The ask"))?;
    post_json(&route.url, headers, &body, "Bug Board", true).await
}
