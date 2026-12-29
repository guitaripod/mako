use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use worker::{Env, Result, Fetch, Request as WorkerRequest, Method, Headers};
use crate::error::AppError;
use crate::guard::check::Reason;
use crate::deployment::{DeploymentConfig, DeploymentMode};
use super::route::Routing;
use crate::handlers::chat::Provider;
use super::{ImageProvider, UnifiedImageRequest, UnifiedEditRequest, ProviderResponse, ImageBytes, CostEstimate, ProviderFeatures};
use crate::models::ImageUsage;
use crate::watch::{self, Watcher};
use super::lifted::Lifted;
use super::needs::{self, Needs, Resolution};

const MAX_IMAGE_ATTEMPTS: usize = 3;

/// The most photos one edit hands Gemini; Nano Banana keeps up to four or five characters consistent.
const MAX_EDIT_INPUTS: usize = 6;

/// Starts the error text of a Gemini call that failed, which `provider_failure_response`
/// answers with 503 `provider_unavailable` rather than blaming the request.
pub const GEMINI_UNAVAILABLE: &str = "Gemini unavailable";

/// Why one Gemini model produced no image.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ImageFailure {
    /// Google replied without an image, usually its safety filter on a photo of a person.
    Declined(String),
    /// Google named a rule, and the tenant is guarded: that is the answer, from this model and for every other.
    Refused(Reason),
    /// The call failed: Google's HTTP status, or none when no readable reply came back.
    Unavailable { status: Option<u16>, detail: String },
}

impl ImageFailure {
    /// A decline, a rate limit, a server error or a lost reply can pass on another try; any
    /// other 4xx (billing, key, model, request) fails the same way every time.
    fn is_retriable(&self) -> bool {
        match self {
            Self::Declined(_) => true,
            Self::Refused(_) => false,
            Self::Unavailable { status, .. } => matches!(status, None | Some(408) | Some(429) | Some(500..)),
        }
    }

    /// Google refused the model or the request shape it takes, so an older model may serve it.
    fn model_refused(&self) -> bool {
        matches!(self, Self::Unavailable { status: Some(400 | 404), .. })
    }

    /// The error a guarded tenant's request ends with: a decline is final there, with or without a reason.
    fn into_strict_error(self) -> worker::Error {
        match self {
            Self::Declined(_) => AppError::Declined(Reason::Unclear.as_str().to_string()).into(),
            other => other.into_error(),
        }
    }

    fn into_error(self) -> worker::Error {
        let message = match self {
            Self::Refused(reason) => return AppError::Declined(reason.as_str().to_string()).into(),
            Self::Declined(diagnostics) => format!(
                "No images returned by Gemini after {} attempts ({})",
                MAX_IMAGE_ATTEMPTS, diagnostics
            ),
            Self::Unavailable { detail, .. } => format!("{} ({})", GEMINI_UNAVAILABLE, detail),
        };
        AppError::InternalError(message).into()
    }
}

/// The Gemini image tiers mako sells. Every legacy Nano Banana id a shipped client
/// still sends rides the current flash model, so old app versions keep working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeminiImageModel {
    NanoBanana3,
    NanoBanana2,
    NanoBananaPro,
}

impl GeminiImageModel {
    pub fn from_model_id(model: &str) -> Option<Self> {
        match model {
            "gemini-nano-banana-3" => Some(Self::NanoBanana3),
            "gemini-2.5-flash" | "gemini-2.5-flash-image-preview" | "gemini-2.5-flash-image"
            | "gemini-3.1-flash" | "gemini-3.1-flash-image" | "gemini-nano-banana-2.1" => Some(Self::NanoBanana2),
            "gemini-3-pro-image" | "gemini-3-pro-image-preview" | "nano-banana-pro" => Some(Self::NanoBananaPro),
            _ => None,
        }
    }

    /// The models to ask, newest first. Nano Banana 3 is asked alone: the tier chain that sells it
    /// (migration 056) already puts Nano Banana 2.1 behind it, and naming 2.1 here too asked 2.1
    /// twice on a request Google refuses on 3.
    fn api_models(self) -> &'static [&'static str] {
        match self {
            Self::NanoBanana3 => &["gemini-nano-banana-3"],
            Self::NanoBanana2 => &["gemini-nano-banana-2.1", "gemini-3.1-flash-image"],
            Self::NanoBananaPro => &["gemini-3-pro-image"],
        }
    }

    /// Google's 1K list price × 3 × 100, rounded up, on the dearest model a request can
    /// land on: Nano Banana 2 $0.067 → 21 (2.1 and 3 list at $0.0336), Nano Banana Pro $0.134 → 41.
    pub fn credits_per_image(self) -> u32 {
        match self {
            Self::NanoBanana3 | Self::NanoBanana2 => 21,
            Self::NanoBananaPro => 41,
        }
    }
}

/// Splits a `data:<mime>;base64,<payload>` input into its MIME type and payload. A bare
/// base64 string is treated as JPEG, which is what clients sent before data URLs.
pub(crate) fn split_image_input(input: &str) -> std::result::Result<(String, String), AppError> {
    let Some(rest) = input.strip_prefix("data:") else {
        return Ok(("image/jpeg".to_string(), input.to_string()));
    };
    let Some((header, payload)) = rest.split_once(',') else {
        return Err(AppError::BadRequest("Invalid image data URL".to_string()));
    };
    let mime = header.split(';').next().unwrap_or("").trim();
    let mime = if mime.starts_with("image/") { mime } else { "image/jpeg" };
    Ok((mime.to_string(), payload.to_string()))
}

/// Google's four adjustable filters as a guarded tenant sets them. They are off unless asked for.
const STRICT_FILTERS: [(&str, &str); 4] = [
    ("sexually_explicit", "block_low_and_above"),
    ("hate_speech", "block_medium_and_above"),
    ("harassment", "block_medium_and_above"),
    ("dangerous_content", "block_medium_and_above"),
];

/// How often one model is asked. A guarded tenant's is asked once more when it made nothing and named no rule, which
/// happens to harmless photos of people, and never again after a rule was named.
fn attempts(is_strict: bool) -> usize {
    if is_strict { 2 } else { MAX_IMAGE_ATTEMPTS }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SafetySetting {
    category: String,
    threshold: String,
}

fn strict_settings() -> Vec<SafetySetting> {
    STRICT_FILTERS
        .iter()
        .map(|(category, threshold)| SafetySetting {
            category: format!("HARM_CATEGORY_{}", category.to_uppercase()),
            threshold: threshold.to_uppercase(),
        })
        .collect()
}

/// The rule behind one of Google's words for an ending, or none for one that names no rule.
fn rule_of(ending: &str) -> Option<Reason> {
    match ending {
        "SAFETY" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY" | "IMAGE_PROHIBITED_CONTENT" | "JAILBREAK" => Some(Reason::Provider),
        "RECITATION" | "IMAGE_RECITATION" => Some(Reason::Copy),
        _ => None,
    }
}

/// The rule an answer without a picture names, in the prompt's verdict or in the way a candidate ended.
fn named_rule(response: &GeminiResponse) -> Option<Reason> {
    let blocked = response.prompt_feedback.as_ref().and_then(|feedback| feedback.block_reason.as_deref()).or(response.block_reason.as_deref());
    let ended = response.candidates.iter().filter_map(|candidate| candidate.finish_reason.as_deref());
    blocked.into_iter().chain(ended).find_map(rule_of)
}

/// The rule the interactions endpoint names in an error, which it answers with instead of an ending.
fn rule_in_error(body: &str) -> Option<Reason> {
    let error: serde_json::Value = serde_json::from_str(body).ok()?;
    rule_of(&error.get("error")?.get("code")?.as_str()?.to_uppercase())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GeminiRequest {
    contents: Vec<GeminiContent>,
    #[serde(rename = "safetySettings", default, skip_serializing_if = "Vec::is_empty")]
    safety_settings: Vec<SafetySetting>,
    #[serde(rename = "generationConfig", skip_serializing_if = "Option::is_none")]
    generation_config: Option<GenerationConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GenerationConfig {
    #[serde(rename = "responseModalities")]
    response_modalities: Vec<String>,
    #[serde(rename = "imageConfig", skip_serializing_if = "Option::is_none")]
    image_config: Option<ImageConfig>,
    #[serde(rename = "thinkingConfig", skip_serializing_if = "Option::is_none")]
    thinking_config: Option<ThinkingConfig>,
    #[serde(rename = "responseFormat", default, skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
}

/// The file a picture is asked for as.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ResponseFormat {
    image: ImageFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ImageFormat {
    #[serde(rename = "mimeType")]
    mime_type: String,
}

/// Asks for what the model tries out before the picture it settles on, which Google does not charge for.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ThinkingConfig {
    #[serde(rename = "includeThoughts")]
    include_thoughts: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ImageConfig {
    #[serde(rename = "aspectRatio", skip_serializing_if = "Option::is_none")]
    aspect_ratio: Option<String>,
    #[serde(rename = "imageSize", skip_serializing_if = "Option::is_none")]
    image_size: Option<String>,
}

/// Gemini's aspect ratio for one of the sizes OpenAI's image API takes, so a client asks both providers the same
/// way; `auto`, nothing or anything else leaves the shape to the model, as before.
fn aspect_ratio_for(size: Option<&str>) -> Option<&'static str> {
    match size? {
        "1024x1024" => Some("1:1"),
        "1024x1536" => Some("2:3"),
        "1536x1024" => Some("3:2"),
        _ => None,
    }
}

/// The shape sent: one the request names, or else that of the size it names.
fn sent_ratio(aspect_ratio: Option<&str>, size: Option<&str>) -> Option<&'static str> {
    needs::shape(aspect_ratio).map(|(name, _, _)| name).or_else(|| aspect_ratio_for(size))
}

/// Who watches the model at work, or nobody where there is nothing to see: several pictures are made one after another, and
/// a larger one has to be read by `Lifted`, which takes an answer whole.
fn watched(watcher: Option<&Watcher>, n: u8, resolution: Resolution) -> Option<&Watcher> {
    watcher.filter(|_| n == 1 && !resolution.is_larger())
}

/// The prompt followed by every input photo, at most `MAX_EDIT_INPUTS`, in the order the client sent them.
fn edit_parts(prompt: &str, images: &[String]) -> std::result::Result<Vec<GeminiPart>, AppError> {
    let mut parts = vec![GeminiPart::Text { text: prompt.to_string() }];
    for input in images.iter().take(MAX_EDIT_INPUTS) {
        let (mime_type, data) = split_image_input(input)?;
        parts.push(GeminiPart::Image { inline_data: InlineData { mime_type, data }, thought: false });
    }
    Ok(parts)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GeminiContent {
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
enum GeminiPart {
    Image {
        #[serde(rename = "inlineData")]
        inline_data: InlineData,
        /// It is what the model tried out on the way, not what it settled on.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        thought: bool,
    },
    Text { text: String },
    Other {},
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InlineData {
    #[serde(rename = "mimeType")]
    mime_type: String,
    data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GeminiResponse {
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
    #[serde(rename = "promptFeedback", default)]
    prompt_feedback: Option<PromptFeedback>,
    #[serde(rename = "blockReason", default)]
    block_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GeminiCandidate {
    #[serde(default)]
    content: Option<GeminiContent>,
    #[serde(rename = "finishReason", default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PromptFeedback {
    #[serde(rename = "blockReason", default)]
    block_reason: Option<String>,
}

pub struct GeminiProvider {
    api_key: String,
    model: GeminiImageModel,
    routing: Routing,
}

impl GeminiProvider {
    pub fn new(env: &Env, model: GeminiImageModel, routing: Routing, app_id: Option<&str>) -> Result<Self> {
        let deployment_config = DeploymentConfig::from_env(env)
            .map_err(|e| worker::Error::from(AppError::InternalError(format!("Deployment config error: {:?}", e))))?;

        let api_key = match deployment_config.mode {
            DeploymentMode::Official => {
                crate::tenant::secret_for(env, "GEMINI_API_KEY", app_id)
                    .ok_or_else(|| worker::Error::RustError("GEMINI_API_KEY not configured".to_string()))?
            }
            DeploymentMode::SelfHosted => {
                return Err(worker::Error::RustError("Self-hosted Gemini not supported yet".to_string()));
            }
        };

        Ok(Self { api_key, model, routing })
    }

    pub fn with_api_key(api_key: String) -> Self {
        Self { api_key, model: GeminiImageModel::NanoBanana2, routing: Routing::direct() }
    }

    /// Nothing is said of the shape or the size unless one was asked for, so the older models read what they always did.
    /// A guarded tenant's larger pictures come as JPEG: as PNG one at 4K is 13 MB, which the check has to be sent and a phone
    /// has to fetch.
    fn image_generation_config(aspect_ratio: Option<&str>, resolution: Resolution, is_strict: bool) -> Option<GenerationConfig> {
        let is_large = is_strict && resolution.is_larger();
        let image_size = resolution.is_larger().then(|| resolution.name().to_string());
        let is_told = aspect_ratio.is_some() || image_size.is_some();
        Some(GenerationConfig {
            response_modalities: vec!["TEXT".to_string(), "IMAGE".to_string()],
            image_config: is_told.then(|| ImageConfig { aspect_ratio: aspect_ratio.map(str::to_string), image_size }),
            thinking_config: None,
            response_format: is_large.then(|| ResponseFormat { image: ImageFormat { mime_type: "IMAGE_JPEG".to_string() } }),
        })
    }

    /// Posts one request for `model` along the configured route. `verb` is what is asked of the model.
    async fn send(&self, model: &str, verb: &str, request_body: &GeminiRequest) -> Result<worker::Response> {
        let headers = Headers::new();
        headers.set("x-goog-api-key", &self.api_key)?;
        headers.set("Content-Type", "application/json")?;
        headers.set("Accept-Encoding", "identity")?;
        let route = self.routing.route(&Provider::Gemini, &format!("{}:{}", model, verb));
        route.apply(&headers)?;

        let mut init = worker::RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_body(Some(worker::wasm_bindgen::JsValue::from_str(&serde_json::to_string(request_body)?)));

        let request = WorkerRequest::new_with_init(&route.url, &init)?;
        Fetch::Request(request).send().await
    }

    async fn call_gemini_api(&self, model: &str, request_body: &GeminiRequest) -> std::result::Result<(GeminiResponse, Lifted), ImageFailure> {
        let mut response = self.send(model, "generateContent", request_body).await
            .map_err(|e| ImageFailure::Unavailable { status: None, detail: format!("{:?}", e) })?;

        if let Some(failure) = failure_of(&mut response, !request_body.safety_settings.is_empty()).await {
            return Err(failure);
        }
        Lifted::read(response).await
            .map_err(|e| ImageFailure::Unavailable { status: None, detail: format!("Failed to parse Gemini response: {}", e) })
    }

    /// The same call as a stream, showing `watcher` what the model tries out on the way.
    async fn call_watched(&self, model: &str, request_body: &GeminiRequest, watcher: &Watcher) -> std::result::Result<(GeminiResponse, Lifted), ImageFailure> {
        let lost = |detail: String| ImageFailure::Unavailable { status: None, detail };
        let mut request_body = request_body.clone();
        if let Some(config) = request_body.generation_config.as_mut() {
            config.thinking_config = Some(ThinkingConfig { include_thoughts: true });
        }
        let mut response = self.send(model, "streamGenerateContent?alt=sse", &request_body).await
            .map_err(|e| lost(format!("{:?}", e)))?;
        if let Some(failure) = failure_of(&mut response, !request_body.safety_settings.is_empty()).await {
            return Err(failure);
        }
        let stream = response.stream().map_err(|e| lost(format!("{:?}", e)))?;
        let mut whole = GeminiResponse { candidates: Vec::new(), prompt_feedback: None, block_reason: None };
        let mut sketches = 0;
        watch::read_events(stream, |event| {
            let Ok(mut piece) = serde_json::from_slice::<GeminiResponse>(watch::parts(&event).1) else { return false };
            for sketch in take_thoughts(&mut piece) {
                watcher.sketch(&sketch, sketches);
                sketches += 1;
            }
            whole.candidates.append(&mut piece.candidates);
            whole.prompt_feedback = piece.prompt_feedback.or(whole.prompt_feedback.take());
            whole.block_reason = piece.block_reason.or(whole.block_reason.take());
            false
        })
        .await
        .map_err(lost)?;
        Ok((whole, Lifted::default()))
    }

    /// Asks Nano Banana 3 for what only its interactions endpoint can do: a picture without a background, or a change
    /// that stays inside a painted region. Nothing of it is kept at Google.
    async fn interact(&self, request: &Interaction<'_>) -> Result<(Vec<ImageBytes>, &'static str)> {
        let model = GeminiImageModel::NanoBanana3.api_models()[0];
        let body = request.body(model)?;
        let headers = Headers::new();
        headers.set("x-goog-api-key", &self.api_key)?;
        headers.set("Content-Type", "application/json")?;
        headers.set("Accept-Encoding", "identity")?;
        headers.set("Api-Revision", INTERACTIONS_REVISION)?;
        let mut init = worker::RequestInit::new();
        init.with_method(Method::Post)
            .with_headers(headers)
            .with_body(Some(worker::wasm_bindgen::JsValue::from_str(&body.to_string())));
        let mut failure = ImageFailure::Declined("no response".to_string());
        let most = attempts(request.is_strict);
        for attempt in 1..=most {
            let sent = Fetch::Request(WorkerRequest::new_with_init(super::route::GEMINI_INTERACTIONS_URL, &init)?).send().await;
            failure = match sent {
                Err(e) => ImageFailure::Unavailable { status: None, detail: format!("{:?}", e) },
                Ok(mut response) => match failure_of(&mut response, request.is_strict).await {
                    Some(failure) => failure,
                    None => {
                        let (answer, lifted) = Lifted::read::<InteractionAnswer>(response).await
                            .map_err(|e| AppError::InternalError(format!("{} (unreadable answer: {})", GEMINI_UNAVAILABLE, e)))?;
                        let images = answer.images(&lifted);
                        if !images.is_empty() {
                            return Ok((images, model));
                        }
                        ImageFailure::Declined("interaction without an image".to_string())
                    }
                },
            };
            worker::console_log!("Gemini interaction gave no image (attempt {}/{}): {:?}", attempt, most, failure);
            if !failure.is_retriable() {
                break;
            }
        }
        Err(if request.is_strict { failure.into_strict_error() } else { failure.into_error() })
    }

    /// The images and the model that made them.
    async fn generate_images(
        &self,
        parts: Vec<GeminiPart>,
        aspect_ratio: Option<&str>,
        resolution: Resolution,
        watcher: Option<&Watcher>,
        is_strict: bool,
    ) -> Result<(Vec<ImageBytes>, &'static str)> {
        let request_body = GeminiRequest {
            contents: vec![GeminiContent { parts }],
            safety_settings: if is_strict { strict_settings() } else { Vec::new() },
            generation_config: Self::image_generation_config(aspect_ratio, resolution, is_strict),
        };

        let mut failure = ImageFailure::Declined("no response".to_string());
        for model in self.model.api_models() {
            match self.images_from(model, &request_body, watcher).await {
                Ok(images) => return Ok((images, model)),
                Err(refused) if refused.model_refused() => {
                    worker::console_log!("Gemini {} refused the request, trying the next model: {:?}", model, refused);
                    failure = refused;
                }
                Err(other) if is_strict => return Err(other.into_strict_error()),
                Err(other) => return Err(other.into_error()),
            }
        }
        Err(failure.into_error())
    }

    /// Asks one model up to `MAX_IMAGE_ATTEMPTS` times, stopping early on a failure a retry cannot fix.
    async fn images_from(&self, model: &str, request_body: &GeminiRequest, watcher: Option<&Watcher>) -> std::result::Result<Vec<ImageBytes>, ImageFailure> {
        let is_strict = !request_body.safety_settings.is_empty();
        let most = attempts(is_strict);
        let mut failure = ImageFailure::Declined("no response".to_string());
        for attempt in 1..=most {
            let answer = match watcher.filter(|_| attempt == 1) {
                Some(watcher) => match self.call_watched(model, request_body, watcher).await {
                    Err(refused) if refused.model_refused() => self.call_gemini_api(model, request_body).await,
                    answer => answer,
                },
                None => self.call_gemini_api(model, request_body).await,
            };
            failure = match answer {
                Ok((response, lifted)) => {
                    let images = Self::collect_images(&response, &lifted);
                    if !images.is_empty() {
                        return Ok(images);
                    }
                    match named_rule(&response).filter(|_| is_strict) {
                        Some(rule) => ImageFailure::Refused(rule),
                        None => ImageFailure::Declined(Self::diagnose(&response)),
                    }
                }
                Err(call) => call,
            };
            worker::console_log!(
                "Gemini {} gave no image (attempt {}/{}): {:?}",
                model, attempt, most, failure
            );
            if !failure.is_retriable() {
                break;
            }
        }
        Err(failure)
    }

    fn collect_images(response: &GeminiResponse, lifted: &Lifted) -> Vec<ImageBytes> {
        let mut images = Vec::new();
        for candidate in &response.candidates {
            let Some(content) = &candidate.content else { continue };
            for part in &content.parts {
                if let GeminiPart::Image { inline_data, thought: false } = part {
                    if let Some(data) = lifted.bytes(&inline_data.data) {
                        let format = match inline_data.mime_type.as_str() {
                            "image/jpeg" => "jpeg",
                            _ => "png",
                        };
                        images.push(ImageBytes { data, format: format.to_string() });
                    }
                }
            }
        }
        images
    }

    fn diagnose(response: &GeminiResponse) -> String {
        let finish = response.candidates.first()
            .and_then(|c| c.finish_reason.clone())
            .unwrap_or_else(|| "none".to_string());
        let block = response.prompt_feedback.as_ref()
            .and_then(|f| f.block_reason.clone())
            .unwrap_or_else(|| "none".to_string());
        format!(
            "candidates={}, finishReason={}, blockReason={}",
            response.candidates.len(), finish, block
        )
    }
}

/// Why Google answered with an error, or None when it did not.
async fn failure_of(response: &mut worker::Response, is_strict: bool) -> Option<ImageFailure> {
    let status = response.status_code();
    if status < 400 {
        return None;
    }
    let error_text = response.text().await.unwrap_or_default();
    if let Some(rule) = rule_in_error(&error_text).filter(|_| is_strict) {
        return Some(ImageFailure::Refused(rule));
    }
    Some(ImageFailure::Unavailable { status: Some(status), detail: crate::redact::provider_error_summary(status, &error_text) })
}

/// Takes the pictures the model only tried out from an answer, leaving what it settled on.
fn take_thoughts(answer: &mut GeminiResponse) -> Vec<String> {
    let mut sketches = Vec::new();
    for content in answer.candidates.iter_mut().filter_map(|candidate| candidate.content.as_mut()) {
        for part in std::mem::take(&mut content.parts) {
            match part {
                GeminiPart::Image { inline_data, thought: true } => sketches.push(inline_data.data),
                other => content.parts.push(other),
            }
        }
    }
    sketches
}

const INTERACTIONS_REVISION: &str = "2026-05-20";

/// What is asked of the interactions endpoint.
struct Interaction<'a> {
    prompt: &'a str,
    images: &'a [String],
    region: Option<&'a str>,
    is_cutout: bool,
    aspect_ratio: Option<&'static str>,
    resolution: Resolution,
    is_strict: bool,
}

impl Interaction<'_> {
    fn body(&self, model: &str) -> std::result::Result<serde_json::Value, AppError> {
        let mut input = Vec::new();
        for (index, image) in self.images.iter().take(MAX_EDIT_INPUTS).enumerate() {
            let (mime_type, data) = split_image_input(image)?;
            let mut part = serde_json::json!({ "type": "image", "mime_type": mime_type, "data": data });
            if index == 0 && self.region.is_some() {
                part["annotations"] = serde_json::json!([{ "type": "image_metadata", "reference_type": "base_image" }]);
            }
            input.push(part);
        }
        if let Some(region) = self.region {
            let (_, data) = split_image_input(region)?;
            input.push(serde_json::json!({
                "type": "image", "mime_type": "image/png", "data": data,
                "annotations": [{ "type": "image_metadata", "reference_type": "mask" }],
            }));
        }
        input.push(serde_json::json!({ "type": "text", "text": self.prompt }));
        let mut format = serde_json::json!({ "type": "image", "image_size": self.resolution.name() });
        if self.is_cutout {
            format["background"] = "transparent".into();
            format["mime_type"] = "image/png".into();
        }
        if let Some(ratio) = self.aspect_ratio.filter(|_| self.region.is_none()) {
            format["aspect_ratio"] = ratio.into();
        }
        let mut body = serde_json::json!({ "model": model, "store": false, "input": input, "response_format": format });
        if self.is_strict {
            let filters = STRICT_FILTERS.iter().map(|(category, threshold)| serde_json::json!({ "type": category, "threshold": threshold }));
            body["safety_settings"] = filters.collect();
        }
        Ok(body)
    }
}

#[derive(Deserialize)]
struct InteractionAnswer {
    #[serde(default)]
    steps: Vec<InteractionStep>,
}

#[derive(Deserialize)]
struct InteractionStep {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    content: Vec<InteractionContent>,
}

#[derive(Deserialize)]
struct InteractionContent {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    data: Option<String>,
}

impl InteractionAnswer {
    fn images(&self, lifted: &Lifted) -> Vec<ImageBytes> {
        self.steps
            .iter()
            .filter(|step| step.kind == "model_output")
            .flat_map(|step| &step.content)
            .filter(|content| content.kind == "image")
            .filter_map(|content| lifted.bytes(content.data.as_deref()?))
            .map(|data| ImageBytes { format: super::workers_ai::format_of(&data).to_string(), data })
            .collect()
    }
}

#[async_trait(?Send)]
impl ImageProvider for GeminiProvider {
    async fn generate_image(&self, request: &UnifiedImageRequest, watcher: Option<&Watcher>) -> Result<ProviderResponse> {
        let n = request.n.unwrap_or(1);
        let is_strict = request.strict.is_some();
        let mut all_images = Vec::new();
        let mut all_prompts = Vec::new();
        let mut served_by = None;

        let aspect_ratio = sent_ratio(request.aspect_ratio.as_deref(), request.size.as_deref());
        let needs = Needs::new(request.background.as_deref(), None);
        for _ in 0..n {
            let (images, model) = if needs.cutout && self.model == GeminiImageModel::NanoBanana3 {
                self.interact(&Interaction { prompt: &request.prompt, images: &[], region: None, is_cutout: true, aspect_ratio, resolution: request.resolution, is_strict }).await?
            } else {
                let parts = vec![GeminiPart::Text { text: request.prompt.clone() }];
                self.generate_images(parts, aspect_ratio, request.resolution, watched(watcher, n, request.resolution), is_strict).await?
            };
            served_by = Some(model.to_string());
            for image in images {
                all_images.push(image);
                all_prompts.push(Some(request.prompt.clone()));
            }
        }

        let usage = Some(ImageUsage {
            total_tokens: 1000,
            input_tokens: 500,
            output_tokens: 500,
            input_tokens_details: crate::models::InputTokenDetails {
                text_tokens: 500,
                image_tokens: 0,
            },
        });

        Ok(ProviderResponse {
            images: all_images,
            usage,
            revised_prompts: all_prompts,
            served_by,
        })
    }

    async fn edit_image(&self, request: &UnifiedEditRequest, watcher: Option<&Watcher>) -> Result<ProviderResponse> {
        if request.image.is_empty() {
            return Err(AppError::BadRequest("No input image provided".to_string()).into());
        }

        let n = request.n.unwrap_or(1);
        let is_strict = request.strict.is_some();
        let mut all_images = Vec::new();
        let mut all_prompts = Vec::new();
        let mut served_by = None;

        let parts = edit_parts(&request.prompt, &request.image)?;
        let aspect_ratio = sent_ratio(request.aspect_ratio.as_deref(), request.size.as_deref());
        let region = request.region.as_deref().filter(|region| !region.is_empty());
        let is_cutout = Needs::new(request.background.as_deref(), None).cutout;

        for _ in 0..n {
            let (images, model) = if (is_cutout || region.is_some()) && self.model == GeminiImageModel::NanoBanana3 {
                self.interact(&Interaction { prompt: &request.prompt, images: &request.image, region, is_cutout, aspect_ratio, resolution: request.resolution, is_strict }).await?
            } else {
                self.generate_images(parts.clone(), aspect_ratio, request.resolution, watched(watcher, n, request.resolution), is_strict).await?
            };
            served_by = Some(model.to_string());
            for image in images {
                all_images.push(image);
                all_prompts.push(Some(request.prompt.clone()));
            }
        }

        let usage = Some(ImageUsage {
            total_tokens: 1500,
            input_tokens: 750,
            output_tokens: 750,
            input_tokens_details: crate::models::InputTokenDetails {
                text_tokens: 250,
                image_tokens: 500,
            },
        });

        Ok(ProviderResponse {
            images: all_images,
            usage,
            revised_prompts: all_prompts,
            served_by,
        })
    }

    fn estimate_cost(&self, request: &UnifiedImageRequest) -> CostEstimate {
        let n = request.n.unwrap_or(1) as u32;
        CostEstimate {
            credits: self.model.credits_per_image() * n,
            provider: "gemini".to_string(),
        }
    }

    fn estimate_edit_cost(&self, request: &UnifiedEditRequest) -> CostEstimate {
        let n = request.n.unwrap_or(1) as u32;
        CostEstimate {
            credits: self.model.credits_per_image() * n,
            provider: "gemini".to_string(),
        }
    }

    fn get_supported_features(&self) -> ProviderFeatures {
        ProviderFeatures {
            supports_size: false,
            supports_quality: false,
            supports_background: false,
            supports_moderation: false,
            supports_edit: true,
            supports_multiple_outputs: true,
            max_outputs: 8,
        }
    }

    fn get_name(&self) -> &str {
        "gemini"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nano_banana_3_resolves_and_leaves_2_1_to_the_chain() {
        assert_eq!(GeminiImageModel::from_model_id("gemini-nano-banana-3"), Some(GeminiImageModel::NanoBanana3));
        assert_eq!(GeminiImageModel::NanoBanana3.api_models(), ["gemini-nano-banana-3"]);
        assert_eq!(GeminiImageModel::NanoBanana3.credits_per_image(), 21);
    }

    #[test]
    fn pixie_standard_chain_asks_each_gemini_model_once() {
        let migration = include_str!("../../migrations/056_pixie_nano_banana_3.sql");
        let start = migration.find("'[").expect("056 sets a chain") + 1;
        let end = migration[start..].find("]'").expect("056 closes its chain") + start + 1;
        let chain: Vec<String> = serde_json::from_str(&migration[start..end]).expect("056's chain is JSON");
        let asked: Vec<&str> = chain
            .iter()
            .filter_map(|link| GeminiImageModel::from_model_id(link.split(':').next().unwrap_or(link)))
            .flat_map(|model| model.api_models().iter().copied())
            .collect();
        let mut once = asked.clone();
        once.sort_unstable();
        once.dedup();
        assert_eq!(asked.len(), once.len(), "{asked:?}");
    }

    #[test]
    fn legacy_and_current_flash_ids_resolve_to_nano_banana_2() {
        for id in ["gemini-2.5-flash", "gemini-2.5-flash-image", "gemini-3.1-flash-image", "gemini-nano-banana-2.1"] {
            assert_eq!(GeminiImageModel::from_model_id(id), Some(GeminiImageModel::NanoBanana2));
        }
        assert_eq!(GeminiImageModel::NanoBanana2.api_models(), ["gemini-nano-banana-2.1", "gemini-3.1-flash-image"]);
        assert_eq!(GeminiImageModel::NanoBanana2.credits_per_image(), 21);
    }

    fn unavailable(status: Option<u16>) -> ImageFailure {
        ImageFailure::Unavailable { status, detail: String::new() }
    }

    #[test]
    fn billing_and_request_errors_are_not_retried_but_outages_and_declines_are() {
        for status in [Some(400), Some(401), Some(402), Some(403), Some(404)] {
            assert!(!unavailable(status).is_retriable(), "{status:?}");
        }
        for status in [None, Some(408), Some(429), Some(500), Some(503)] {
            assert!(unavailable(status).is_retriable(), "{status:?}");
        }
        assert!(ImageFailure::Declined("finishReason=STOP".into()).is_retriable());
    }

    #[test]
    fn only_a_refused_model_falls_back_to_the_older_one() {
        assert!(unavailable(Some(400)).model_refused());
        assert!(unavailable(Some(404)).model_refused());
        for failure in [unavailable(Some(402)), unavailable(Some(429)), unavailable(None), ImageFailure::Declined(String::new())] {
            assert!(!failure.model_refused(), "{failure:?}");
        }
    }

    #[test]
    fn a_guarded_tenant_turns_every_filter_on_and_nobody_else_sends_a_word_of_it() {
        let body = |is_strict| {
            serde_json::to_value(GeminiRequest {
                contents: vec![],
                safety_settings: if is_strict { strict_settings() } else { Vec::new() },
                generation_config: None,
            })
            .unwrap()
        };
        assert!(body(false).get("safetySettings").is_none());
        let sent = body(true);
        assert_eq!(sent["safetySettings"].as_array().unwrap().len(), 4);
        assert_eq!(sent["safetySettings"][0], serde_json::json!({"category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "BLOCK_LOW_AND_ABOVE"}));
        let ask = Interaction { prompt: "a hat", images: &[], region: None, is_cutout: true, aspect_ratio: None, resolution: Resolution::OneK, is_strict: true };
        assert_eq!(ask.body("m").unwrap()["safety_settings"][0], serde_json::json!({"type": "sexually_explicit", "threshold": "block_low_and_above"}));
    }

    #[test]
    fn a_named_rule_is_read_wherever_google_writes_it() {
        let rule = |body: &str| named_rule(&serde_json::from_str::<GeminiResponse>(body).unwrap());
        assert_eq!(rule(r#"{"promptFeedback":{"blockReason":"PROHIBITED_CONTENT"}}"#), Some(Reason::Provider));
        assert_eq!(rule(r#"{"blockReason":"SAFETY"}"#), Some(Reason::Provider));
        assert_eq!(rule(r#"{"candidates":[{"finishReason":"IMAGE_SAFETY"}]}"#), Some(Reason::Provider));
        assert_eq!(rule(r#"{"candidates":[{"finishReason":"IMAGE_RECITATION"}]}"#), Some(Reason::Copy));
        for unnamed in ["STOP", "NO_IMAGE", "IMAGE_OTHER", "OTHER", "MAX_TOKENS"] {
            assert_eq!(rule(&format!(r#"{{"candidates":[{{"finishReason":"{unnamed}"}}]}}"#)), None, "{unnamed}");
        }
        assert_eq!(rule_in_error(r#"{"error":{"code":"prohibited_content","message":"x"}}"#), Some(Reason::Provider));
        assert_eq!(rule_in_error(r#"{"error":{"code":400,"status":"INVALID_ARGUMENT"}}"#), None);
        assert_eq!(rule_in_error("upstream"), None);
    }

    #[test]
    fn a_refusal_ends_a_guarded_request_and_a_quiet_one_is_tried_once_more() {
        let refused = ImageFailure::Refused(Reason::Provider);
        assert!(!refused.is_retriable() && !refused.model_refused());
        assert_eq!(refused.into_strict_error().to_string(), "AppError::Declined::provider");
        assert_eq!((attempts(true), attempts(false)), (2, 3));
        assert_eq!(ImageFailure::Declined("x".into()).into_strict_error().to_string(), "AppError::Declined::unclear");
        assert!(unavailable(Some(503)).into_strict_error().to_string().contains(GEMINI_UNAVAILABLE));
    }

    #[test]
    fn a_failed_call_reads_as_unavailable_and_a_decline_keeps_its_no_image_text() {
        let failed = format!("{:?}", unavailable(Some(402)).into_error());
        assert!(failed.contains("Gemini unavailable (") && !failed.contains("No images returned by Gemini"));
        let declined = format!("{:?}", ImageFailure::Declined("blockReason=none".into()).into_error());
        assert!(declined.contains("No images returned by Gemini after 3 attempts (blockReason=none)"));
    }

    #[test]
    fn pro_ids_resolve_to_nano_banana_pro() {
        for id in ["gemini-3-pro-image", "gemini-3-pro-image-preview", "nano-banana-pro"] {
            assert_eq!(GeminiImageModel::from_model_id(id), Some(GeminiImageModel::NanoBananaPro));
        }
        assert_eq!(GeminiImageModel::NanoBananaPro.api_models(), ["gemini-3-pro-image"]);
        assert_eq!(GeminiImageModel::NanoBananaPro.credits_per_image(), 41);
        assert_eq!(GeminiImageModel::from_model_id("gpt-image-2"), None);
    }

    #[test]
    fn data_url_keeps_its_mime_type() {
        let (mime, data) = split_image_input("data:image/png;base64,AAAA").unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(data, "AAAA");
        let (mime, _) = split_image_input("data:image/webp;base64,BBBB").unwrap();
        assert_eq!(mime, "image/webp");
    }

    #[test]
    fn openai_sizes_become_gemini_aspect_ratios_and_auto_leaves_the_shape_alone() {
        assert_eq!(aspect_ratio_for(Some("1024x1024")), Some("1:1"));
        assert_eq!(aspect_ratio_for(Some("1024x1536")), Some("2:3"));
        assert_eq!(aspect_ratio_for(Some("1536x1024")), Some("3:2"));
        for size in [None, Some("auto"), Some("512x512"), Some("")] {
            assert_eq!(aspect_ratio_for(size), None, "{size:?}");
        }
    }

    #[test]
    fn a_named_shape_wins_over_a_size_and_an_unknown_one_is_nothing() {
        assert_eq!(sent_ratio(Some("9:16"), Some("1024x1024")), Some("9:16"));
        assert_eq!(sent_ratio(Some("cinema"), Some("1024x1024")), Some("1:1"));
        assert_eq!(sent_ratio(None, None), None);
    }

    #[test]
    fn what_was_only_tried_out_is_a_sketch_and_never_the_picture() {
        let mut answer: GeminiResponse = serde_json::from_str(
            r#"{"candidates":[{"content":{"parts":[
                {"text":"Thinking about light","thought":true},
                {"inlineData":{"mimeType":"image/png","data":"AAAA"},"thought":true},
                {"thoughtSignature":"x"},
                {"inlineData":{"mimeType":"image/jpeg","data":"BBBB"}}]}}]}"#,
        )
        .unwrap();
        assert_eq!(GeminiProvider::collect_images(&answer, &Lifted::default()).len(), 1);
        assert_eq!(take_thoughts(&mut answer), ["AAAA"]);
        assert_eq!(GeminiProvider::collect_images(&answer, &Lifted::default()).len(), 1);
        assert!(take_thoughts(&mut answer).is_empty());
    }

    #[test]
    fn a_painted_region_is_sent_as_a_mask_of_the_first_photo_and_nothing_is_kept() {
        let images = vec!["data:image/jpeg;base64,PHOTO".to_string(), "data:image/png;base64,HAT".to_string()];
        let ask = Interaction { prompt: "a hat", images: &images, region: Some("data:image/png;base64,MASK"), is_cutout: false, aspect_ratio: Some("1:1"), resolution: Resolution::OneK, is_strict: false };
        let body = ask.body("gemini-nano-banana-3").unwrap();
        assert_eq!(body["store"], false);
        assert_eq!(body["input"][0]["annotations"][0]["reference_type"], "base_image");
        assert!(body["input"][1].get("annotations").is_none());
        assert_eq!(body["input"][2]["annotations"][0]["reference_type"], "mask");
        assert_eq!(body["input"][2]["data"], "MASK");
        assert_eq!(body["input"][3]["text"], "a hat");
        assert!(body["response_format"].get("aspect_ratio").is_none());
        assert_eq!(body["response_format"]["image_size"], "1K");
        let cutout = Interaction { prompt: "a fox", images: &[], region: None, is_cutout: true, aspect_ratio: Some("1:1"), resolution: Resolution::TwoK, is_strict: false };
        let body = cutout.body("gemini-nano-banana-3").unwrap();
        assert_eq!(body["response_format"], serde_json::json!({"type":"image","image_size":"2K","background":"transparent","mime_type":"image/png","aspect_ratio":"1:1"}));
    }

    #[test]
    fn an_interaction_gives_only_what_the_model_settled_on() {
        let answer: InteractionAnswer = serde_json::from_str(
            r#"{"steps":[{"type":"thought","summary":[{"type":"image","data":"AAAA"}]},
                {"type":"model_output","content":[{"type":"text","text":"Here"},{"type":"image","data":"iVBORw0KGgo="}]}]}"#,
        )
        .unwrap();
        let images = answer.images(&Lifted::default());
        assert_eq!((images.len(), images[0].format.as_str()), (1, "png"));
    }

    #[test]
    fn only_a_guarded_tenants_larger_pictures_come_as_jpeg() {
        let asked = |size, is_strict| {
            let config = serde_json::to_value(GeminiProvider::image_generation_config(None, size, is_strict)).unwrap();
            config["responseFormat"]["image"]["mimeType"].as_str().map(str::to_string)
        };
        assert_eq!(asked(Resolution::FourK, true).as_deref(), Some("IMAGE_JPEG"));
        assert_eq!(asked(Resolution::TwoK, true).as_deref(), Some("IMAGE_JPEG"));
        assert_eq!((asked(Resolution::OneK, true), asked(Resolution::FourK, false)), (None, None));
    }

    #[test]
    fn the_image_config_says_only_what_was_asked_for() {
        let config = |ratio, size| serde_json::to_value(GeminiProvider::image_generation_config(ratio, size, false)).unwrap();
        assert!(config(None, Resolution::OneK).get("imageConfig").is_none());
        assert_eq!(config(None, Resolution::FourK)["imageConfig"], serde_json::json!({"imageSize": "4K"}));
        assert_eq!(config(Some("9:16"), Resolution::TwoK)["imageConfig"], serde_json::json!({"aspectRatio": "9:16", "imageSize": "2K"}));
        let shaped = config(Some("2:3"), Resolution::OneK);
        assert_eq!(shaped["imageConfig"], serde_json::json!({"aspectRatio": "2:3"}));
        assert_eq!(shaped["responseModalities"], serde_json::json!(["TEXT", "IMAGE"]));
    }

    #[test]
    fn an_edit_sends_the_prompt_then_every_photo_up_to_the_cap() {
        let photos: Vec<String> = (0..8).map(|i| format!("data:image/png;base64,P{i}")).collect();
        let parts = edit_parts("crew", &photos[..2]).unwrap();
        assert_eq!(parts.len(), 3);
        assert!(matches!(&parts[0], GeminiPart::Text { text } if text == "crew"));
        assert!(matches!(&parts[2], GeminiPart::Image { inline_data, .. } if inline_data.data == "P1" && inline_data.mime_type == "image/png"));
        assert_eq!(edit_parts("crew", &photos).unwrap().len(), 1 + MAX_EDIT_INPUTS);
    }

    #[test]
    fn bare_base64_and_odd_headers_fall_back_to_jpeg() {
        assert_eq!(split_image_input("CCCC").unwrap(), ("image/jpeg".to_string(), "CCCC".to_string()));
        assert_eq!(split_image_input("data:;base64,DDDD").unwrap().0, "image/jpeg");
        assert!(split_image_input("data:image/png;base64").is_err());
    }
}
