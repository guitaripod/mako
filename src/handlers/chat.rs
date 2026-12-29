use worker::{Request, Response, RouteContext, Result, console_log, Fetch, Method, Headers, RequestInit};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;
use crate::error::AppError;
use crate::auth::authenticate_with_token;
use crate::credits::get_flat_capability_cost;
use crate::ledgers::Ledgers;
use crate::providers::route::Routing;
use crate::rate_limit::{check_and_acquire_lock, release_lock};

pub(crate) const OPENAI_CHAT_TAIL: &str = "chat/completions";
const DEFAULT_CHAT_MODEL: &str = "gemini-3-flash-preview";
const CREDIT_MULTIPLIER: f64 = 3.0;
const MIN_BALANCE_GUARD: u32 = 2;

/// Per-1M-token USD prices (input, output) across providers, used to convert
/// real token usage into credits. Defaults to a mid-tier estimate for unknown
/// models. (Apps with a flat capability cost ignore this entirely.)
pub(crate) fn model_prices(model: &str) -> (f64, f64) {
    match model {
        "gemini-3.1-flash-lite" => (0.25, 1.50),
        "gemini-3.5-flash" => (1.50, 9.00),
        "gemini-2.5-flash" => (0.30, 2.50),
        "claude-haiku-5-5" => (0.10, 0.50),
        "claude-haiku-4-5" => (1.00, 5.00),
        "claude-sonnet-4-6" => (3.00, 15.00),
        "claude-opus-4-8" => (5.00, 25.00),
        "gpt-5-mini" => (0.25, 2.00),
        "gpt-5-nano" => (0.05, 0.40),
        "gpt-5" => (1.25, 10.00),
        "gpt-4.1-mini" => (0.40, 1.60),
        "gpt-4.1" => (2.00, 8.00),
        // Any other Claude id (a new/pinned model without an explicit entry)
        // prices at Sonnet rates rather than the cheap default, so an Opus/Sonnet
        // request can't leak ~10x revenue via the fallback.
        other if other.starts_with("claude") || other.starts_with("anthropic") => (3.00, 15.00),
        _ => (0.50, 3.00),
    }
}

/// Which upstream a chat model routes to. Selected purely by model id so a
/// tenant (or request) can pick any model and hit the right provider + key.
pub(crate) enum Provider {
    Gemini,
    OpenAI,
    Anthropic,
}

impl Provider {
    pub(crate) fn for_model(model: &str) -> Provider {
        let m = model.to_ascii_lowercase();
        if m.starts_with("claude") || m.starts_with("anthropic") {
            Provider::Anthropic
        } else if m.starts_with("gpt") || m.starts_with("o1") || m.starts_with("o3")
            || m.starts_with("o4") || m.starts_with("chatgpt")
        {
            Provider::OpenAI
        } else {
            Provider::Gemini
        }
    }

    pub(crate) fn secret_name(&self) -> &'static str {
        match self {
            Provider::Gemini => "GEMINI_API_KEY",
            Provider::OpenAI => "OPENAI_API_KEY",
            Provider::Anthropic => "ANTHROPIC_API_KEY",
        }
    }
}

/// The tenant's configured default chat model (apps.default_chat_model), used
/// when a request doesn't pin one. Any failure (column absent, no row) falls
/// through to the global DEFAULT_CHAT_MODEL so existing tenants are unaffected.
async fn app_default_chat_model(app_id: &str, db: &worker::D1Database) -> Option<String> {
    let row = db
        .prepare("SELECT default_chat_model FROM apps WHERE app_id = ?1")
        .bind(&[app_id.into()])
        .ok()?
        .first::<serde_json::Value>(None)
        .await
        .ok()??;
    row.get("default_chat_model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn credits_from_tokens(model: &str, prompt_tokens: u64, output_tokens: u64) -> u32 {
    let (price_in, price_out) = model_prices(model);
    let cost_usd =
        (prompt_tokens as f64 / 1_000_000.0) * price_in + (output_tokens as f64 / 1_000_000.0) * price_out;
    ((cost_usd * CREDIT_MULTIPLIER * 100.0).ceil() as u32).max(1)
}

#[derive(Deserialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Deserialize)]
struct ChatRequest {
    messages: Vec<ChatMessage>,
    #[serde(default)]
    images: Vec<String>,
    #[serde(default)]
    response_json: bool,
    model: Option<String>,
}

#[derive(Serialize)]
struct ChatUsage {
    prompt_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
}

#[derive(Serialize)]
struct ChatResponse {
    content: String,
    model: String,
    credits_charged: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    charge_reference: Option<String>,
    usage: ChatUsage,
}

pub async fn chat_completion(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    match chat_completion_inner(req, ctx).await {
        Ok(response) => Ok(response),
        Err(e) => e.to_response(),
    }
}

async fn chat_completion_inner(
    mut req: Request,
    ctx: RouteContext<()>,
) -> std::result::Result<Response, AppError> {
    let db = ctx.env.d1("DB")?;
    let auth = authenticate_with_token(&req, &ctx.env, &db).await?;
    let ledgers = Ledgers::new(&ctx.env, &db);
    crate::guard::policy::refuse_unless_offered(&db, &auth.app_id, "chat.completion").await?;
    crate::rate_limit::enforce_write_rate_limit(&ctx.env, &auth.app_id, &auth.user_id, "chat.completion").await?;

    let raw = req
        .text()
        .await
        .map_err(|_| AppError::BadRequest("Invalid request body".to_string()))?;
    if let Ok(value) = serde_json::from_str::<Value>(&raw) {
        if crate::chat_alias::is_alias_request(&value) {
            return crate::handlers::chat_alias::handle(&ctx.env, &db, &auth, &value).await;
        }
    }
    let body: ChatRequest = serde_json::from_str(&raw)
        .map_err(|_| AppError::BadRequest("Invalid request body".to_string()))?;
    if body.messages.is_empty() {
        return Err(AppError::BadRequest("messages must not be empty".to_string()));
    }
    let model = match body.model.clone() {
        Some(m) => m,
        None => app_default_chat_model(&auth.app_id, &db)
            .await
            .unwrap_or_else(|| DEFAULT_CHAT_MODEL.to_string()),
    };

    let provider = Provider::for_model(&model);
    let mocked = crate::mock::enabled(&ctx.env);
    let counts_as_anthropic = matches!(provider, Provider::Anthropic) && !mocked;
    if counts_as_anthropic {
        crate::spend::refuse_anthropic_over_ceiling(&ctx.env, &db, &auth.app_id).await?;
    }

    let flat_cost = get_flat_capability_cost(&auth.app_id, "chat.completion", &db).await;
    let premium = crate::handlers::credits::is_premium_user(&ctx.env, &db, &auth).await;

    check_and_acquire_lock(&auth.app_id, &auth.user_id, &db)
        .await
        .map_err(|_| AppError::RateLimitExceeded)?;

    if !premium {
        let guard = flat_cost.unwrap_or(MIN_BALANCE_GUARD);
        if let Err(e) = ledgers.check_and_reserve_credits(&auth.account, guard).await {
            let _ = release_lock(&auth.app_id, &auth.user_id, &db).await;
            return Err(AppError::from(e));
        }
    }

    let api_key = match ctx.env.secret(provider.secret_name()) {
        Ok(k) => k.to_string(),
        Err(_) if mocked => String::new(),
        Err(_) => {
            let _ = release_lock(&auth.app_id, &auth.user_id, &db).await;
            return Err(AppError::InternalError(format!("{} not configured", provider.secret_name())));
        }
    };

    let result = if mocked {
        Ok(crate::mock::legacy_chat_reply())
    } else {
        match Routing::for_tenant(&ctx.env, &db, &auth.app_id).await {
            Ok(routing) => match provider {
                Provider::Gemini => gemini_generate(&routing, &api_key, &model, &body).await,
                Provider::OpenAI => openai_generate(&routing, &api_key, &model, &body).await,
                Provider::Anthropic => anthropic_generate(&routing, &api_key, &model, &body).await,
            },
            Err(e) => Err(e),
        }
    };
    let (content, prompt_tokens, output_tokens) = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = release_lock(&auth.app_id, &auth.user_id, &db).await;
            return Err(e);
        }
    };
    if counts_as_anthropic {
        crate::spend::count_anthropic(&db, &auth.app_id, model_prices(&model), prompt_tokens, output_tokens).await;
    }

    let credits = if premium {
        0
    } else {
        flat_cost.unwrap_or_else(|| credits_from_tokens(&model, prompt_tokens, output_tokens))
    };
    let mut charge_reference = None;
    if credits > 0 {
        let reference = format!("chat:{}", Uuid::new_v4());
        if let Err(e) = ledgers.deduct_credits(&auth.account, credits, "chat.completion", &reference).await {
            let _ = release_lock(&auth.app_id, &auth.user_id, &db).await;
            return Err(AppError::from(e));
        }
        charge_reference = Some(reference);
    }

    let _ = release_lock(&auth.app_id, &auth.user_id, &db).await;

    Response::from_json(&ChatResponse {
        content,
        model,
        credits_charged: credits,
        charge_reference,
        usage: ChatUsage {
            prompt_tokens,
            output_tokens,
            total_tokens: prompt_tokens + output_tokens,
        },
    })
    .map_err(AppError::from)
}

fn strip_data_url(image: &str) -> &str {
    if image.starts_with("data:") {
        image.splitn(2, ',').nth(1).unwrap_or(image)
    } else {
        image
    }
}

/// The media type declared in a `data:<type>;base64,...` URL, defaulting to
/// jpeg for a bare base64 string. Anthropic validates this against the decoded
/// bytes and 400s on a mismatch, so a PNG must be declared as such.
fn media_type_of(image: &str) -> &str {
    if let Some(rest) = image.strip_prefix("data:") {
        if let Some(semi) = rest.find(';') {
            let ty = &rest[..semi];
            if ty.starts_with("image/") {
                return ty;
            }
        }
    }
    "image/jpeg"
}

/// Calls Gemini generateContent with the messages (joined into one user turn)
/// plus any images as inlineData parts. Returns (text, prompt_tokens, output_tokens).
async fn gemini_generate(
    routing: &Routing,
    api_key: &str,
    model: &str,
    body: &ChatRequest,
) -> std::result::Result<(String, u64, u64), AppError> {
    let mut parts: Vec<Value> = Vec::new();
    let joined = body
        .messages
        .iter()
        .map(|m| format!("{}: {}", m.role, m.content))
        .collect::<Vec<_>>()
        .join("\n\n");
    parts.push(json!({ "text": joined }));
    for image in &body.images {
        parts.push(json!({
            "inlineData": { "mimeType": media_type_of(image), "data": strip_data_url(image) }
        }));
    }

    let mut request_body = json!({ "contents": [ { "role": "user", "parts": parts } ] });
    if body.response_json {
        request_body["generationConfig"] = json!({ "responseMimeType": "application/json" });
    }

    let route = routing.route(&Provider::Gemini, &format!("{}:generateContent", model));
    let headers = Headers::new();
    headers.set("x-goog-api-key", api_key)?;
    headers.set("Content-Type", "application/json")?;
    route.apply(&headers)?;

    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(worker::wasm_bindgen::JsValue::from_str(&request_body.to_string())));
    let request = Request::new_with_init(&route.url, &init)?;
    let mut resp = Fetch::Request(request).send().await?;

    if resp.status_code() >= 400 {
        let status = resp.status_code();
        let detail = resp.text().await.unwrap_or_default();
        console_log!("Gemini chat error {}", crate::redact::provider_error_summary(status, &detail));
        return Err(AppError::InternalError("AI provider error".to_string()));
    }

    let value: Value = resp
        .json()
        .await
        .map_err(|e| AppError::InternalError(format!("Failed to parse AI response: {}", e)))?;

    let text = value
        .get("candidates")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();

    if text.is_empty() {
        return Err(AppError::InternalError("Empty AI response".to_string()));
    }

    let usage = value.get("usageMetadata");
    let prompt_tokens = usage
        .and_then(|u| u.get("promptTokenCount"))
        .and_then(|t| t.as_u64())
        .unwrap_or(0);
    let output_tokens = usage
        .and_then(|u| u.get("candidatesTokenCount"))
        .and_then(|t| t.as_u64())
        .unwrap_or(0);

    Ok((text, prompt_tokens, output_tokens))
}

/// True for OpenAI reasoning-class models, which take `reasoning_effort` and
/// run faster when it's pinned to `minimal` for this latency-sensitive task.
fn is_reasoning_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.starts_with("gpt-5") || m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4")
}

/// Calls OpenAI chat completions with the messages (joined into one user turn)
/// plus any images as base64 image_url parts. Mirrors gemini_generate's return
/// shape: (text, prompt_tokens, output_tokens).
async fn openai_generate(
    routing: &Routing,
    api_key: &str,
    model: &str,
    body: &ChatRequest,
) -> std::result::Result<(String, u64, u64), AppError> {
    let joined = body
        .messages
        .iter()
        .map(|m| format!("{}: {}", m.role, m.content))
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut parts: Vec<Value> = vec![json!({ "type": "text", "text": joined })];
    for image in &body.images {
        parts.push(json!({
            "type": "image_url",
            "image_url": { "url": format!("data:{};base64,{}", media_type_of(image), strip_data_url(image)) }
        }));
    }

    let mut request_body = json!({
        "model": model,
        "messages": [ { "role": "user", "content": parts } ],
    });
    if body.response_json {
        request_body["response_format"] = json!({ "type": "json_object" });
    }
    if is_reasoning_model(model) {
        request_body["reasoning_effort"] = json!("minimal");
    }

    let route = routing.route(&Provider::OpenAI, OPENAI_CHAT_TAIL);
    let headers = Headers::new();
    headers.set("Authorization", &format!("Bearer {}", api_key))?;
    headers.set("Content-Type", "application/json")?;
    route.apply(&headers)?;

    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(worker::wasm_bindgen::JsValue::from_str(&request_body.to_string())));
    let request = Request::new_with_init(&route.url, &init)?;
    let mut resp = Fetch::Request(request).send().await?;

    if resp.status_code() >= 400 {
        let status = resp.status_code();
        let detail = resp.text().await.unwrap_or_default();
        console_log!("OpenAI chat error {}", crate::redact::provider_error_summary(status, &detail));
        return Err(AppError::InternalError("AI provider error".to_string()));
    }

    let value: Value = resp
        .json()
        .await
        .map_err(|e| AppError::InternalError(format!("Failed to parse AI response: {}", e)))?;

    let text = value
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .to_string();

    if text.is_empty() {
        return Err(AppError::InternalError("Empty AI response".to_string()));
    }

    let usage = value.get("usage");
    let prompt_tokens = usage
        .and_then(|u| u.get("prompt_tokens"))
        .and_then(|t| t.as_u64())
        .unwrap_or(0);
    let output_tokens = usage
        .and_then(|u| u.get("completion_tokens"))
        .and_then(|t| t.as_u64())
        .unwrap_or(0);

    Ok((text, prompt_tokens, output_tokens))
}

pub(crate) const ANTHROPIC_MESSAGES_TAIL: &str = "messages";
pub(crate) const ANTHROPIC_VERSION: &str = "2026-10-21";
const ANTHROPIC_MAX_TOKENS: u32 = 8192;

/// Calls the Anthropic Messages API with the messages (joined into one user
/// turn) plus any images as base64 image content blocks. `max_tokens` is
/// required by the API; JSON output is coaxed via a system instruction since
/// Anthropic has no native json-mode flag. Mirrors the other generators'
/// return shape: (text, prompt_tokens, output_tokens).
async fn anthropic_generate(
    routing: &Routing,
    api_key: &str,
    model: &str,
    body: &ChatRequest,
) -> std::result::Result<(String, u64, u64), AppError> {
    let joined = body
        .messages
        .iter()
        .map(|m| format!("{}: {}", m.role, m.content))
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut parts: Vec<Value> = vec![json!({ "type": "text", "text": joined })];
    for image in &body.images {
        parts.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type_of(image),
                "data": strip_data_url(image),
            }
        }));
    }

    let mut request_body = json!({
        "model": model,
        "max_tokens": ANTHROPIC_MAX_TOKENS,
        "messages": [ { "role": "user", "content": parts } ],
    });
    if body.response_json {
        request_body["system"] =
            json!("Respond with only valid JSON. Do not include markdown fences or any prose.");
    }

    let route = routing.route(&Provider::Anthropic, ANTHROPIC_MESSAGES_TAIL);
    let headers = Headers::new();
    headers.set("x-api-key", api_key)?;
    headers.set("anthropic-version", ANTHROPIC_VERSION)?;
    headers.set("Content-Type", "application/json")?;
    route.apply(&headers)?;

    let mut init = RequestInit::new();
    init.with_method(Method::Post)
        .with_headers(headers)
        .with_body(Some(worker::wasm_bindgen::JsValue::from_str(&request_body.to_string())));
    let request = Request::new_with_init(&route.url, &init)?;
    let mut resp = Fetch::Request(request).send().await?;

    if resp.status_code() >= 400 {
        let status = resp.status_code();
        let detail = resp.text().await.unwrap_or_default();
        console_log!("Anthropic chat error {}", crate::redact::provider_error_summary(status, &detail));
        // 429 (rate_limit) / 529 (overloaded) are transient — surface as a rate
        // limit so clients back off rather than treating it as a hard failure.
        if status == 429 || status == 529 {
            return Err(AppError::RateLimitExceeded);
        }
        return Err(AppError::InternalError("AI provider error".to_string()));
    }

    let value: Value = resp
        .json()
        .await
        .map_err(|e| AppError::InternalError(format!("Failed to parse AI response: {}", e)))?;

    // A `max_tokens` stop returns HTTP 200 with partial content — surfacing it as
    // an error avoids charging for a truncated (and, for response_json, unparseable)
    // reply. The 8192 cap is well above narration/Q&A needs.
    if value.get("stop_reason").and_then(|s| s.as_str()) == Some("max_tokens") {
        console_log!("Anthropic response truncated at max_tokens for model {}", model);
        return Err(AppError::InternalError("AI response truncated".to_string()));
    }

    let text = value
        .get("content")
        .and_then(|c| c.as_array())
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();

    if text.is_empty() {
        return Err(AppError::InternalError("Empty AI response".to_string()));
    }

    let usage = value.get("usage");
    let prompt_tokens = usage
        .and_then(|u| u.get("input_tokens"))
        .and_then(|t| t.as_u64())
        .unwrap_or(0);
    let output_tokens = usage
        .and_then(|u| u.get("output_tokens"))
        .and_then(|t| t.as_u64())
        .unwrap_or(0);

    Ok((text, prompt_tokens, output_tokens))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_legacy_chat_body_still_parses_and_is_not_an_alias_request() {
        let raw = r#"{"messages":[{"role":"system","content":"S"},{"role":"user","content":"dream"}],"response_json":true,"model":"gemini-3-flash-preview","unknown_field":1}"#;
        let value: Value = serde_json::from_str(raw).unwrap();
        assert!(!crate::chat_alias::is_alias_request(&value));
        let parsed: ChatRequest = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.messages.len(), 2);
        assert!(parsed.response_json);
        assert_eq!(parsed.model.as_deref(), Some("gemini-3-flash-preview"));
    }

    #[test]
    fn a_legacy_body_with_a_null_alias_stays_on_the_legacy_path() {
        let value: Value = serde_json::from_str(r#"{"messages":[{"role":"user","content":"x"}],"alias":null}"#).unwrap();
        assert!(!crate::chat_alias::is_alias_request(&value));
    }

    #[test]
    fn model_routing_is_unchanged() {
        assert!(matches!(Provider::for_model("claude-haiku-4-5"), Provider::Anthropic));
        assert!(matches!(Provider::for_model("gpt-5-mini"), Provider::OpenAI));
        assert!(matches!(Provider::for_model("gemini-3-flash-preview"), Provider::Gemini));
        assert_eq!(credits_from_tokens("gemini-3-flash-preview", 0, 0), 1);
    }

    #[test]
    fn the_legacy_response_shape_has_no_alias_fields() {
        let response = ChatResponse {
            content: "x".into(),
            model: "m".into(),
            credits_charged: 1,
            charge_reference: None,
            usage: ChatUsage { prompt_tokens: 1, output_tokens: 2, total_tokens: 3 },
        };
        let value = serde_json::to_value(&response).unwrap();
        let keys: Vec<&str> = value.as_object().unwrap().keys().map(|k| k.as_str()).collect();
        assert_eq!(keys, vec!["content", "credits_charged", "model", "usage"]);
    }
}
