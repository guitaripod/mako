use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use js_sys::{Function, Object, Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use worker::Result;

use super::{
    needs, CostEstimate, ImageBytes, ImageProvider, ProviderFeatures, ProviderResponse, UnifiedEditRequest,
    UnifiedImageRequest,
};
use crate::error::AppError;
use crate::watch::Watcher;

/// FLUX.2 [klein] 4B on Workers AI. A 1024 by 1024 picture is four output tiles at $0.000287, about $0.0011 at list
/// price, and the account's free 10,000 neurons a day cover the first 96 or so pictures of each day.
pub const KLEIN_4B: &str = "@cf/black-forest-labs/flux-2-klein-4b";

/// Micro-USD for one 1024 by 1024 klein 4B picture at list price: four tiles at 287.
pub const KLEIN_4B_MICRO_USD_PER_IMAGE: u64 = 1148;

/// The longest side of a picture. Every shape stays inside the four tiles a square one costs.
const SIDE: u32 = 1024;
pub const PROVIDER_NAME: &str = "workers-ai";

/// Generates pictures through the Worker's `AI` binding. FLUX.2 models take their input only as multipart form data,
/// which the binding receives as `{ multipart: { body, contentType } }`, so the call is made on the raw binding.
pub struct WorkersAiProvider {
    ai: JsValue,
    model: &'static str,
}

impl WorkersAiProvider {
    pub fn new(env: &worker::Env, model: &'static str) -> Result<Self> {
        let ai = env.ai("AI")?;
        Ok(Self { ai: ai.as_ref().clone(), model })
    }

    async fn generate_one(&self, prompt: &str, (width, height): (u32, u32)) -> Result<ImageBytes> {
        let input = multipart_input(prompt, width, height)?;
        let run: Function = Reflect::get(&self.ai, &JsValue::from_str("run"))
            .map_err(js_error)?
            .dyn_into()
            .map_err(|_| internal("the AI binding has no run function"))?;
        let promise: Promise = run
            .call2(&self.ai, &JsValue::from_str(self.model), &input)
            .map_err(js_error)?
            .dyn_into()
            .map_err(|_| internal("run did not return a promise"))?;
        let output = JsFuture::from(promise).await.map_err(js_error)?;
        let encoded = Reflect::get(&output, &JsValue::from_str("image"))
            .map_err(js_error)?
            .as_string()
            .ok_or_else(|| internal("the answer carried no image"))?;
        let data = BASE64.decode(encoded.as_bytes()).map_err(|e| internal(&format!("the image was not base64: {e}")))?;
        Ok(ImageBytes { format: format_of(&data).to_string(), data })
    }
}

#[async_trait(?Send)]
impl ImageProvider for WorkersAiProvider {
    async fn generate_image(&self, request: &UnifiedImageRequest, _watcher: Option<&Watcher>) -> Result<ProviderResponse> {
        let n = request.n.unwrap_or(1).max(1);
        let sides = needs::shape(request.aspect_ratio.as_deref())
            .map_or((SIDE, SIDE), |(_, across, down)| needs::sides(across, down, SIDE * SIDE, SIDE));
        let mut images = Vec::with_capacity(n as usize);
        for _ in 0..n {
            images.push(self.generate_one(&request.prompt, sides).await?);
        }
        Ok(ProviderResponse {
            revised_prompts: images.iter().map(|_| Some(request.prompt.clone())).collect(),
            images,
            usage: None,
            served_by: Some(self.model.to_string()),
        })
    }

    async fn edit_image(&self, _request: &UnifiedEditRequest, _watcher: Option<&Watcher>) -> Result<ProviderResponse> {
        Err(AppError::BadRequest("Workers AI pictures cannot edit an image here".to_string()).into())
    }

    fn estimate_cost(&self, request: &UnifiedImageRequest) -> CostEstimate {
        CostEstimate { credits: request.n.unwrap_or(1) as u32, provider: PROVIDER_NAME.to_string() }
    }

    fn estimate_edit_cost(&self, request: &UnifiedEditRequest) -> CostEstimate {
        CostEstimate { credits: request.n.unwrap_or(1) as u32, provider: PROVIDER_NAME.to_string() }
    }

    fn get_supported_features(&self) -> ProviderFeatures {
        ProviderFeatures {
            supports_size: false,
            supports_quality: false,
            supports_background: false,
            supports_moderation: false,
            supports_edit: false,
            supports_multiple_outputs: true,
            max_outputs: 2,
        }
    }

    fn get_name(&self) -> &str {
        PROVIDER_NAME
    }
}

/// The `{ multipart: { body, contentType } }` input FLUX.2 asks for: a form with the prompt and the size,
/// streamed through a Response so the boundary in the content type matches the body.
fn multipart_input(prompt: &str, width: u32, height: u32) -> Result<JsValue> {
    let form = web_sys::FormData::new().map_err(js_error)?;
    form.append_with_str("prompt", prompt).map_err(js_error)?;
    form.append_with_str("width", &width.to_string()).map_err(js_error)?;
    form.append_with_str("height", &height.to_string()).map_err(js_error)?;
    let response = web_sys::Response::new_with_opt_form_data(Some(&form)).map_err(js_error)?;
    let content_type = response
        .headers()
        .get("content-type")
        .map_err(js_error)?
        .ok_or_else(|| internal("the form has no content type"))?;
    let body = response.body().ok_or_else(|| internal("the form has no body"))?;
    let multipart = Object::new();
    Reflect::set(&multipart, &JsValue::from_str("body"), &body).map_err(js_error)?;
    Reflect::set(&multipart, &JsValue::from_str("contentType"), &JsValue::from_str(&content_type)).map_err(js_error)?;
    let input = Object::new();
    Reflect::set(&input, &JsValue::from_str("multipart"), &multipart).map_err(js_error)?;
    Ok(input.into())
}

/// The image format from its first bytes: Workers AI answers FLUX.2 with JPEG, a PNG says so in its signature.
pub fn format_of(data: &[u8]) -> &'static str {
    if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        "png"
    } else {
        "jpeg"
    }
}

fn js_error(value: JsValue) -> worker::Error {
    let message = value
        .dyn_ref::<js_sys::Error>()
        .map(|error| String::from(error.message()))
        .unwrap_or_else(|| format!("{value:?}"));
    internal(&message)
}

fn internal(message: &str) -> worker::Error {
    AppError::InternalError(format!("Workers AI: {message}")).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_png_signature_reads_as_png_and_anything_else_as_jpeg() {
        assert_eq!(format_of(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A]), "png");
        assert_eq!(format_of(&[0xFF, 0xD8, 0xFF, 0xE0]), "jpeg");
        assert_eq!(format_of(&[]), "jpeg");
    }
}
