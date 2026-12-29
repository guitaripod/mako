use async_trait::async_trait;
use serde_json::json;
use worker::{Env, Result, Fetch, Request as WorkerRequest, Method, Headers};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use uuid;
use crate::error::AppError;
use crate::guard::check::Reason;
use crate::deployment::{DeploymentConfig, DeploymentMode};
use crate::credits::estimate_image_cost;
use super::route::Routing;
use crate::handlers::chat::Provider;
use super::needs;
use super::{ImageProvider, UnifiedImageRequest, UnifiedEditRequest, ProviderResponse, ImageBytes, CostEstimate, ProviderFeatures};
use crate::models::{ImageData, ImageResponse, ImageUsage};
use crate::watch::{self, Watcher};

const OPENAI_GENERATIONS_TAIL: &str = "images/generations";
const OPENAI_EDITS_TAIL: &str = "images/edits";

fn openai_route(tail: &str) -> String {
    Routing::direct().route(&Provider::OpenAI, tail).url
}

/// The models mako sends to OpenAI's image endpoints. A legacy `gpt-image-1` request rides `gpt-image-2`, as it
/// has since gpt-image-1 was retired here.
pub const OPENAI_IMAGE_MODELS: [&str; 6] = [
    "gpt-image-1",
    "gpt-image-2",
    "gpt-image-2.5-sunburst",
    "gpt-image-2.5-flare",
    "gpt-image-2.6-sunburst",
    "gpt-image-2.6-flare",
];

pub struct OpenAIProvider {
    api_key: String,
    model: &'static str,
    quality: Option<String>,
}

/// The model id OpenAI is asked for when a request names `model`.
fn api_model(model: &str) -> &'static str {
    match model {
        "gpt-image-2.5-sunburst" => "gpt-image-2.5-sunburst",
        "gpt-image-2.5-flare" => "gpt-image-2.5-flare",
        "gpt-image-2.6-sunburst" => "gpt-image-2.6-sunburst",
        "gpt-image-2.6-flare" => "gpt-image-2.6-flare",
        _ => "gpt-image-2",
    }
}

/// The quality sent: a chain link's own quality wins, then the request's when OpenAI accepts it, else `auto`.
/// `xhigh` and `max` exist only on the 2.5 and 2.6 models.
fn quality_for(model: &str, link: Option<&str>, requested: Option<&str>) -> String {
    let accepted = |q: &str| match q {
        "low" | "medium" | "high" | "auto" => true,
        "xhigh" | "max" => model.starts_with("gpt-image-2.5") || model.starts_with("gpt-image-2.6"),
        _ => false,
    };
    link.or(requested).filter(|q| accepted(q)).unwrap_or("auto").to_string()
}

/// OpenAI's sizes; anything else a client sends (Gemini-era values) becomes `auto`.
fn size_for(requested: Option<&str>) -> &str {
    match requested {
        Some(size @ ("1024x1024" | "1536x1024" | "1024x1536" | "auto")) => size,
        _ => "auto",
    }
}

/// The most pixels a shaped picture has: those of the tall and wide sizes the tiers are priced on.
const MOST_PIXELS: u32 = 1536 * 1024;

/// The size of a shape: the exact one on the models that take any, and the nearest of the three others know.
fn size_of_shape(model: &str, across: u32, down: u32) -> String {
    if across == down {
        return "1024x1024".to_string();
    }
    if model.starts_with("gpt-image-2.5") || model.starts_with("gpt-image-2.6") {
        let (wide, high) = needs::sides(across, down, MOST_PIXELS, 1536);
        return format!("{}x{}", wide, high);
    }
    match across as f64 / down as f64 {
        ratio if ratio < 0.82 => "1024x1536",
        ratio if ratio > 1.22 => "1536x1024",
        _ => "1024x1024",
    }
    .to_string()
}

/// What `size` is sent as: a shape the request names, or else the size it names.
fn sent_size(model: &str, aspect_ratio: Option<&str>, size: Option<&str>) -> String {
    match needs::shape(aspect_ratio) {
        Some((_, across, down)) => size_of_shape(model, across, down),
        None => size_for(size).to_string(),
    }
}

/// The file format asked for. A JPEG has no transparency, so a picture without a background is never one.
fn format_for(requested: Option<&str>, background: &str) -> String {
    match requested {
        Some("jpeg") if background == "transparent" => "png".to_string(),
        Some(format) => format.to_string(),
        None => "png".to_string(),
    }
}

/// How many sketches a watched picture sends. Each costs a hundred output tokens, a third of a cent.
const SKETCHES: u8 = 2;

/// Whether the call is streamed: somebody watches, and one picture is made. OpenAI does not say how it tells the
/// sketches of several apart.
fn streams(watcher: Option<&Watcher>, n: u8) -> bool {
    watcher.is_some() && n == 1
}

/// The picture at the end of OpenAI's stream.
#[derive(serde::Deserialize)]
struct Completed {
    b64_json: String,
    #[serde(default)]
    usage: Option<ImageUsage>,
}

/// How hard OpenAI's own filter looks. A client may ask for less, except where the tenant is guarded.
fn moderation_for(requested: Option<&str>, is_strict: bool) -> Option<&str> {
    if is_strict { Some("auto") } else { requested }
}

/// OpenAI's backgrounds; the old default `vivid` is not one of them and was rejected.
fn background_for(requested: Option<&str>) -> &str {
    match requested {
        Some(background @ ("transparent" | "opaque" | "auto")) => background,
        _ => "auto",
    }
}

impl OpenAIProvider {
    pub fn new(env: &Env, model: &str, quality: Option<String>, app_id: Option<&str>) -> Result<Self> {
        let deployment_config = DeploymentConfig::from_env(env)
            .map_err(|e| worker::Error::from(AppError::InternalError(format!("Deployment config error: {:?}", e))))?;

        let api_key = match deployment_config.mode {
            DeploymentMode::Official => {
                crate::tenant::secret_for(env, "OPENAI_API_KEY", app_id)
                    .ok_or_else(|| worker::Error::RustError("OPENAI_API_KEY not configured".to_string()))?
            }
            DeploymentMode::SelfHosted => {
                return Err(worker::Error::RustError("Self-hosted OpenAI is not supported".to_string()));
            }
        };

        Ok(Self { api_key, model: api_model(model), quality })
    }

    async fn send(&self, tail: &str, content_type: &str, body: worker::wasm_bindgen::JsValue) -> Result<worker::Response> {
        let headers = Headers::new();
        headers.set("Authorization", &format!("Bearer {}", self.api_key))?;
        headers.set("Content-Type", content_type)?;
        let mut init = worker::RequestInit::new();
        init.with_method(Method::Post).with_headers(headers).with_body(Some(body));
        Fetch::Request(WorkerRequest::new_with_init(&openai_route(tail), &init)?).send().await
    }

    /// Reads OpenAI's answer, streamed or whole, into pictures of `format`.
    async fn answer(&self, mut response: worker::Response, watcher: Option<&Watcher>, format: &str, is_strict: bool) -> Result<ProviderResponse> {
        let status = response.status_code();
        if status >= 400 {
            let error_text = response.text().await.unwrap_or_default();
            return Err(refusal(status, &error_text, is_strict).into());
        }
        let answer = match watcher {
            Some(watcher) => watched_answer(response, watcher).await?,
            None => response.json().await
                .map_err(|e| AppError::InternalError(format!("Failed to parse OpenAI response: {}", e)))?,
        };

        let mut images = Vec::new();
        let mut revised_prompts = Vec::new();
        for image_data in &answer.data {
            let data = if let Some(b64_json) = &image_data.b64_json {
                BASE64.decode(b64_json).map_err(|e| AppError::InternalError(format!("Failed to decode image: {}", e)))?
            } else if let Some(url) = &image_data.url {
                Fetch::Url(worker::Url::parse(url)?).send().await?.bytes().await?
            } else {
                continue;
            };
            images.push(ImageBytes { data, format: format.to_string() });
            revised_prompts.push(image_data.revised_prompt.clone());
        }
        Ok(ProviderResponse { images, usage: answer.usage, revised_prompts, served_by: Some(self.model.to_string()) })
    }
}

/// Why OpenAI made nothing: a request its policy refuses is the request's fault, everything else is not.
fn refusal(status: u16, error_text: &str, is_strict: bool) -> AppError {
    if error_text.contains("content_policy_violation") || error_text.contains("moderation_blocked") {
        if is_strict {
            return AppError::Declined(Reason::Provider.as_str().to_string());
        }
        return AppError::BadRequest(
            "Your request was rejected by OpenAI's content policy. Please try a different prompt or image.".to_string(),
        );
    }
    AppError::InternalError(format!("OpenAI API error: {}", crate::redact::provider_error_summary(status, error_text)))
}

/// Follows a streamed answer to its end, passing every sketch on untouched.
async fn watched_answer(mut response: worker::Response, watcher: &Watcher) -> Result<ImageResponse> {
    let mut last: Option<std::result::Result<Completed, AppError>> = None;
    watch::read_events(response.stream()?, |event| {
        let (name, data) = watch::parts(&event);
        if name.ends_with(".partial_image") {
            watcher.forward(event);
            return false;
        }
        if name.ends_with(".completed") {
            last = Some(serde_json::from_slice(data)
                .map_err(|e| AppError::InternalError(format!("Failed to parse OpenAI response: {}", e))));
        } else if name == "error" {
            last = Some(Err(refusal(500, &String::from_utf8_lossy(data), false)));
        }
        last.is_some()
    })
    .await
    .map_err(|e| AppError::InternalError(format!("OpenAI stream failed: {}", e)))?;
    let completed = last.unwrap_or_else(|| Err(AppError::InternalError("OpenAI's stream ended without a picture".to_string())))?;
    Ok(ImageResponse {
        created: 0,
        data: vec![ImageData { b64_json: Some(completed.b64_json), url: None, revised_prompt: None }],
        background: None,
        output_format: None,
        size: None,
        quality: None,
        usage: completed.usage,
    })
}

#[async_trait(?Send)]
impl ImageProvider for OpenAIProvider {
    async fn generate_image(&self, request: &UnifiedImageRequest, watcher: Option<&Watcher>) -> Result<ProviderResponse> {
        let n = request.n.unwrap_or(1);
        let watcher = watcher.filter(|_| streams(watcher, n));
        let background = background_for(request.background.as_deref());
        let format = format_for(request.output_format.as_deref(), background);
        let mut request_body = json!({
            "model": self.model,
            "prompt": request.prompt,
            "n": n,
            "size": sent_size(self.model, request.aspect_ratio.as_deref(), request.size.as_deref()),
            "quality": quality_for(self.model, self.quality.as_deref(), request.quality.as_deref()),
            "background": background,
            "output_format": format,
            "output_compression": request.output_compression.filter(|_| format != "png"),
            "moderation": moderation_for(request.moderation.as_deref(), request.strict.is_some()),
            "partial_images": if watcher.is_some() { SKETCHES } else { request.partial_images.unwrap_or(0) },
            "stream": watcher.is_some(),
            "user": request.user.as_ref().filter(|_| request.strict.is_none()),
        });
        if let Some(strict) = &request.strict {
            request_body["safety_identifier"] = strict.safety_identifier.as_str().into();
        }
        let body = worker::wasm_bindgen::JsValue::from_str(&request_body.to_string());
        let response = self.send(OPENAI_GENERATIONS_TAIL, "application/json", body).await?;
        self.answer(response, watcher, &format, request.strict.is_some()).await
    }

    async fn edit_image(&self, request: &UnifiedEditRequest, watcher: Option<&Watcher>) -> Result<ProviderResponse> {
        let n = request.n.unwrap_or(1);
        let watcher = watcher.filter(|_| streams(watcher, n));

        let boundary = format!("----WebKitFormBoundary{}", uuid::Uuid::new_v4().to_string().replace("-", ""));
        let mut body_parts = Vec::new();
        
        for (i, image_data) in request.image.iter().enumerate() {
            let (mime_type, image_base64) = super::split_image_input(image_data)?;
            let image_bytes = BASE64.decode(image_base64)
                .map_err(|e| AppError::BadRequest(format!("Invalid base64 image data: {}", e)))?;
            
            let field_name = if request.image.len() > 1 { "image[]" } else { "image" };
            let extension = mime_type.trim_start_matches("image/");
            
            body_parts.push(format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{}\"; filename=\"image{}.{}\"\r\nContent-Type: {}\r\n\r\n",
                boundary, field_name, i, extension, mime_type
            ).into_bytes());
            body_parts.push(image_bytes);
            body_parts.push(b"\r\n".to_vec());
        }
        
        if let Some(mask_data) = &request.mask {
            let mask_base64 = mask_data.trim_start_matches("data:image/png;base64,")
                .trim_start_matches("data:image/jpeg;base64,")
                .trim_start_matches("data:image/jpg;base64,");
            let mask_bytes = BASE64.decode(mask_base64)
                .map_err(|e| AppError::BadRequest(format!("Invalid base64 mask data: {}", e)))?;
            
            body_parts.push(format!(
                "--{}\r\nContent-Disposition: form-data; name=\"mask\"; filename=\"mask.png\"\r\nContent-Type: image/png\r\n\r\n",
                boundary
            ).into_bytes());
            body_parts.push(mask_bytes);
            body_parts.push(b"\r\n".to_vec());
        }
        
        let n_str = n.to_string();
        let background = background_for(request.background.as_deref());
        let format = format_for(request.output_format.as_deref(), background);
        let size = sent_size(self.model, request.aspect_ratio.as_deref(), request.size.as_deref());
        let sketches = if watcher.is_some() { SKETCHES } else { request.partial_images.unwrap_or(0) }.to_string();
        let quality = quality_for(self.model, self.quality.as_deref(), request.quality.as_deref());
        let mut text_fields = vec![
            ("prompt", request.prompt.as_str()),
            ("model", self.model),
            ("n", n_str.as_str()),
            ("size", size.as_str()),
            ("quality", quality.as_str()),
            ("background", background),
            ("output_format", format.as_str()),
            ("partial_images", sketches.as_str()),
            ("stream", if watcher.is_some() { "true" } else { "false" }),
        ];
        
        if let Some(strict) = &request.strict {
            text_fields.extend([("moderation", moderation_for(None, true).unwrap_or("auto")), ("safety_identifier", strict.safety_identifier.as_str())]);
        }

        for (name, value) in text_fields {
            body_parts.push(format!(
                "--{}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n",
                boundary, name, value
            ).into_bytes());
        }
        
        if let Some(compression) = request.output_compression.filter(|_| format != "png") {
            body_parts.push(format!(
                "--{}\r\nContent-Disposition: form-data; name=\"output_compression\"\r\n\r\n{}\r\n",
                boundary, compression
            ).into_bytes());
        }
        
        if let Some(user) = request.user.as_ref().filter(|_| request.strict.is_none()) {
            body_parts.push(format!(
                "--{}\r\nContent-Disposition: form-data; name=\"user\"\r\n\r\n{}\r\n",
                boundary, user
            ).into_bytes());
        }
        
        body_parts.push(format!("--{}--\r\n", boundary).into_bytes());
        
        let body: Vec<u8> = body_parts.into_iter().flatten().collect();
        
        let content_type = format!("multipart/form-data; boundary={}", boundary);
        let response = self.send(OPENAI_EDITS_TAIL, &content_type, worker::wasm_bindgen::JsValue::from(body)).await?;
        self.answer(response, watcher, &format, request.strict.is_some()).await
    }

    fn estimate_cost(&self, request: &UnifiedImageRequest) -> CostEstimate {
        let quality = request.quality.as_deref().unwrap_or("auto");
        let size = request.size.as_deref().unwrap_or("1024x1024");
        let n = request.n.unwrap_or(1) as u32;

        let credits_per_image = estimate_image_cost(&request.model, quality, size, false);

        CostEstimate {
            credits: credits_per_image * n,
            provider: "openai".to_string(),
        }
    }

    fn estimate_edit_cost(&self, request: &UnifiedEditRequest) -> CostEstimate {
        let quality = request.quality.as_deref().unwrap_or("auto");
        let size = request.size.as_deref().unwrap_or("1024x1024");
        let n = request.n.unwrap_or(1) as u32;

        let credits_per_image = estimate_image_cost(&request.model, quality, size, true);

        CostEstimate {
            credits: credits_per_image * n,
            provider: "openai".to_string(),
        }
    }

    fn get_supported_features(&self) -> ProviderFeatures {
        ProviderFeatures {
            supports_size: true,
            supports_quality: true,
            supports_background: true,
            supports_moderation: true,
            supports_edit: true,
            supports_multiple_outputs: true,
            max_outputs: 10,
        }
    }

    fn get_name(&self) -> &str {
        "openai"
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_listed_image_model_is_sent_as_itself_except_the_retired_gpt_image_1() {
        for model in OPENAI_IMAGE_MODELS.iter().filter(|m| **m != "gpt-image-1") {
            assert_eq!(api_model(model), *model);
        }
        assert_eq!(api_model("gpt-image-1"), "gpt-image-2");
    }

    #[test]
    fn a_shape_is_exact_where_the_model_takes_any_and_the_nearest_elsewhere() {
        assert_eq!(sent_size("gpt-image-2.6-sunburst", Some("9:16"), Some("1024x1024")), "864x1536");
        assert_eq!(sent_size("gpt-image-2.6-sunburst", Some("1:1"), None), "1024x1024");
        assert_eq!(sent_size("gpt-image-2", Some("9:16"), None), "1024x1536");
        assert_eq!(sent_size("gpt-image-2", Some("4:5"), None), "1024x1536");
        assert_eq!(sent_size("gpt-image-2", Some("16:9"), None), "1536x1024");
        assert_eq!(sent_size("gpt-image-2", Some("nonsense"), Some("1536x1024")), "1536x1024");
        assert_eq!(sent_size("gpt-image-2", None, None), "auto");
    }

    #[test]
    fn a_picture_without_a_background_is_never_a_jpeg() {
        assert_eq!(format_for(Some("jpeg"), "transparent"), "png");
        assert_eq!(format_for(Some("webp"), "transparent"), "webp");
        assert_eq!(format_for(Some("jpeg"), "auto"), "jpeg");
        assert_eq!(format_for(None, "auto"), "png");
    }

    #[test]
    fn a_policy_refusal_is_the_requests_fault_and_an_outage_is_not() {
        assert!(matches!(refusal(400, "{\"code\":\"moderation_blocked\"}", false), AppError::BadRequest(_)));
        assert!(matches!(refusal(400, "content_policy_violation", false), AppError::BadRequest(_)));
        assert!(matches!(refusal(503, "busy", false), AppError::InternalError(_)));
        assert!(matches!(refusal(400, "{\"code\":\"moderation_blocked\"}", true), AppError::Declined(reason) if reason == "provider"));
        assert!(matches!(refusal(503, "busy", true), AppError::InternalError(_)));
    }

    #[test]
    fn a_client_of_a_guarded_tenant_cannot_loosen_the_filter() {
        assert_eq!(moderation_for(Some("low"), true), Some("auto"));
        assert_eq!(moderation_for(None, true), Some("auto"));
        assert_eq!(moderation_for(Some("low"), false), Some("low"));
        assert_eq!(moderation_for(None, false), None);
    }

    #[test]
    fn xhigh_and_max_reach_only_the_2_5_and_2_6_models() {
        for model in ["gpt-image-2.5-sunburst", "gpt-image-2.6-sunburst", "gpt-image-2.6-flare"] {
            assert_eq!(quality_for(model, Some("xhigh"), None), "xhigh");
            assert_eq!(quality_for(model, None, Some("max")), "max");
        }
        assert_eq!(quality_for("gpt-image-2", Some("xhigh"), None), "auto");
        assert_eq!(quality_for("gpt-image-2.6-sunburst", Some("high"), Some("low")), "high");
    }
}
