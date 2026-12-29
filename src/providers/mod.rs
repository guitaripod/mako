use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use worker::Result;
use crate::models::ImageUsage;
use crate::error::AppError;
use crate::watch::Watcher;

pub mod openai;
pub mod gemini;
mod lifted;
pub mod route;
pub mod chain;
pub mod needs;
pub mod workers_ai;

pub(crate) use gemini::split_image_input;

/// How a guarded tenant asks (`crate::guard`): with every provider's filter on, and with a refusal that names itself and
/// ends the request instead of being tried again or handed to the next model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Strict {
    /// Who is asking, as a hash that says nothing else, so a provider can name one person instead of everybody.
    pub safety_identifier: String,
    /// Whether a model that makes nothing and names no rule hands the request to the next one. A named rule never does.
    pub passes_on_unclear: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedImageRequest {
    pub prompt: String,
    pub model: String,
    pub n: Option<u8>,
    pub size: Option<String>,
    pub quality: Option<String>,
    pub background: Option<String>,
    pub moderation: Option<String>,
    pub output_compression: Option<u8>,
    pub output_format: Option<String>,
    pub partial_images: Option<u8>,
    pub user: Option<String>,
    /// One of `needs::SHAPES`, which wins over `size`.
    pub aspect_ratio: Option<String>,
    pub resolution: needs::Resolution,
    pub strict: Option<Strict>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedEditRequest {
    pub image: Vec<String>,
    pub prompt: String,
    /// A PNG the size of the first image whose transparent pixels may change, as OpenAI reads one.
    pub mask: Option<String>,
    /// The same part as an opaque PNG, white where it may change and black elsewhere, as Gemini reads one.
    pub region: Option<String>,
    /// One of `needs::SHAPES`, which wins over `size`.
    pub aspect_ratio: Option<String>,
    pub resolution: needs::Resolution,
    pub model: String,
    pub n: Option<u8>,
    pub size: Option<String>,
    pub quality: Option<String>,
    pub background: Option<String>,
    pub input_fidelity: Option<String>,
    pub output_compression: Option<u8>,
    pub output_format: Option<String>,
    pub partial_images: Option<u8>,
    pub user: Option<String>,
    pub strict: Option<Strict>,
}

#[derive(Debug, Clone)]
pub struct ProviderResponse {
    pub images: Vec<ImageBytes>,
    pub usage: Option<ImageUsage>,
    pub revised_prompts: Vec<Option<String>>,
    /// The model that made the images, when the provider knows it.
    pub served_by: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ImageBytes {
    pub data: Vec<u8>,
    pub format: String,
}

#[derive(Debug, Clone)]
pub struct CostEstimate {
    pub credits: u32,
    pub provider: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderFeatures {
    pub supports_size: bool,
    pub supports_quality: bool,
    pub supports_background: bool,
    pub supports_moderation: bool,
    pub supports_edit: bool,
    pub supports_multiple_outputs: bool,
    pub max_outputs: u8,
}

#[async_trait(?Send)]
pub trait ImageProvider {
    /// Makes the pictures, telling `watcher` what there is to see meanwhile where the model shows anything.
    async fn generate_image(&self, request: &UnifiedImageRequest, watcher: Option<&Watcher>) -> Result<ProviderResponse>;
    
    async fn edit_image(&self, request: &UnifiedEditRequest, watcher: Option<&Watcher>) -> Result<ProviderResponse>;
    
    fn estimate_cost(&self, request: &UnifiedImageRequest) -> CostEstimate;
    
    fn estimate_edit_cost(&self, request: &UnifiedEditRequest) -> CostEstimate;
    
    fn get_supported_features(&self) -> ProviderFeatures;
    
    fn get_name(&self) -> &str;
}

pub fn get_provider(model: &str, env: &worker::Env, policy: &crate::tenant::TenantPolicy) -> Result<Box<dyn ImageProvider>> {
    provider_for(model, None, env, policy)
}

/// The provider for one model, with the quality a tier's chain link asks it for.
pub fn provider_for(
    model: &str,
    quality: Option<String>,
    env: &worker::Env,
    policy: &crate::tenant::TenantPolicy,
) -> Result<Box<dyn ImageProvider>> {
    if crate::mock::enabled(env) {
        return Ok(Box::new(crate::mock::MockImageProvider));
    }
    if let Some(gemini_model) = gemini::GeminiImageModel::from_model_id(model) {
        return Ok(Box::new(gemini::GeminiProvider::new(env, gemini_model, route::Routing::for_policy(env, policy)?, policy.app_id.as_deref())?));
    }
    if openai::OPENAI_IMAGE_MODELS.contains(&model) {
        return Ok(Box::new(openai::OpenAIProvider::new(env, model, quality, policy.app_id.as_deref())?));
    }
    if model == workers_ai::KLEIN_4B {
        return Ok(Box::new(workers_ai::WorkersAiProvider::new(env, workers_ai::KLEIN_4B)?));
    }
    Err(AppError::BadRequest(format!("Unsupported model: {}", model)).into())
}

/// The provider name usage records carry for a model.
pub fn provider_name(model: &str) -> &'static str {
    if model.starts_with("gemini") || model == "nano-banana-pro" {
        "gemini"
    } else if model.starts_with("@cf/") {
        workers_ai::PROVIDER_NAME
    } else if model == "mock" {
        "mock"
    } else {
        "openai"
    }
}

pub fn get_default_model() -> String {
    "gemini-3.1-flash-image".to_string()
}