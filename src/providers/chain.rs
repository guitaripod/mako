use async_trait::async_trait;
use worker::Result;

use super::{provider_for, CostEstimate, ImageProvider, ProviderFeatures, ProviderResponse, Strict, UnifiedEditRequest, UnifiedImageRequest};
use crate::edits::ChainLink;
use crate::tenant::TenantPolicy;
use crate::watch::Watcher;

/// A tier's models tried in order (migration 035): the next one answers when one is unavailable (billing, outage,
/// a lost reply) or makes no image, so one provider's bad day or stricter filter does not fail the person. A request
/// that is itself wrong (moderation, a broken image) stops at the first link, because the next would refuse it too.
pub struct ChainProvider {
    links: Vec<(String, Box<dyn ImageProvider>)>,
}

impl ChainProvider {
    pub fn new(chain: &[ChainLink], env: &worker::Env, policy: &TenantPolicy) -> Result<Self> {
        let links = chain
            .iter()
            .map(|link| Ok((link.model.clone(), provider_for(&link.model, link.quality.clone(), env, policy)?)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { links })
    }

    fn first(&self) -> &dyn ImageProvider {
        self.links[0].1.as_ref()
    }
}

/// A guarded tenant's picture that was not made for no reason the model gave.
const UNCLEAR: &str = "AppError::Declined::unclear";

/// Whether a failed link hands the request to the next one: everything does but a bad request and a guarded tenant's
/// refusal, of which only an unclear one may, where the tenant says so.
fn falls_through(error: &worker::Error, strict: Option<&Strict>) -> bool {
    let error = error.to_string();
    if error.contains(UNCLEAR) {
        return strict.is_some_and(|strict| strict.passes_on_unclear);
    }
    !error.contains("AppError::BadRequest::") && !error.contains("AppError::Declined::")
}

/// Which error a chain that failed everywhere answers with: a decline anywhere says more about the request than an
/// outage elsewhere, so it wins; otherwise the last link's error.
fn pick_error(errors: Vec<worker::Error>) -> worker::Error {
    let is_decline = |error: String| error.contains("No images returned by Gemini") || error.contains(UNCLEAR);
    let declined = errors.iter().position(|e| is_decline(e.to_string()));
    let mut errors = errors;
    match declined {
        Some(index) => errors.swap_remove(index),
        None => errors.pop().unwrap_or_else(|| worker::Error::RustError("empty image chain".to_string())),
    }
}

#[async_trait(?Send)]
impl ImageProvider for ChainProvider {
    async fn generate_image(&self, request: &UnifiedImageRequest, watcher: Option<&Watcher>) -> Result<ProviderResponse> {
        let mut errors = Vec::new();
        for (model, provider) in &self.links {
            match provider.generate_image(request, watcher).await {
                Ok(mut response) => {
                    response.served_by = response.served_by.or_else(|| Some(model.clone()));
                    return Ok(response);
                }
                Err(e) if falls_through(&e, request.strict.as_ref()) => {
                    worker::console_log!("image chain: {} failed, trying the next model: {}", model, e);
                    errors.push(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(pick_error(errors))
    }

    async fn edit_image(&self, request: &UnifiedEditRequest, watcher: Option<&Watcher>) -> Result<ProviderResponse> {
        let mut errors = Vec::new();
        for (model, provider) in &self.links {
            match provider.edit_image(request, watcher).await {
                Ok(mut response) => {
                    response.served_by = response.served_by.or_else(|| Some(model.clone()));
                    return Ok(response);
                }
                Err(e) if falls_through(&e, request.strict.as_ref()) => {
                    worker::console_log!("image chain: {} failed on an edit, trying the next model: {}", model, e);
                    errors.push(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(pick_error(errors))
    }

    fn estimate_cost(&self, request: &UnifiedImageRequest) -> CostEstimate {
        self.first().estimate_cost(request)
    }

    fn estimate_edit_cost(&self, request: &UnifiedEditRequest) -> CostEstimate {
        self.first().estimate_edit_cost(request)
    }

    fn get_supported_features(&self) -> ProviderFeatures {
        let mut features = self.first().get_supported_features();
        features.supports_edit = self.links.iter().any(|(_, p)| p.get_supported_features().supports_edit);
        features
    }

    fn get_name(&self) -> &str {
        self.first().get_name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::AppError;

    fn error(app: AppError) -> worker::Error {
        app.into()
    }

    fn strict(passes_on_unclear: bool) -> Strict {
        Strict { safety_identifier: "s".into(), passes_on_unclear }
    }

    #[test]
    fn outages_and_declines_fall_through_and_bad_requests_stop() {
        let passes = |app| falls_through(&error(app), None);
        assert!(passes(AppError::InternalError("Gemini unavailable (status 402 code 402)".into())));
        assert!(passes(AppError::InternalError("No images returned by Gemini after 3 attempts (x)".into())));
        assert!(passes(AppError::InternalError("OpenAI API error: status 500 code server_error".into())));
        assert!(falls_through(&worker::Error::RustError("fetch failed".into()), None));
        assert!(!passes(AppError::BadRequest("Your request was rejected by OpenAI's content policy.".into())));
        assert!(!passes(AppError::BadRequest("Invalid base64 image data".into())));
    }

    #[test]
    fn a_guarded_refusal_is_final_and_only_an_unclear_one_may_be_passed_on() {
        for reason in ["provider", "copy", "unclear"] {
            let declined = error(AppError::Declined(reason.into()));
            assert!(!falls_through(&declined, Some(&strict(false))), "{reason}");
            assert_eq!(falls_through(&declined, Some(&strict(true))), reason == "unclear", "{reason}");
        }
        let picked = pick_error(vec![error(AppError::Declined("unclear".into())), error(AppError::InternalError("OpenAI API error: status 503 code x".into()))]);
        assert_eq!(picked.to_string(), UNCLEAR);
    }

    #[test]
    fn a_decline_anywhere_wins_over_an_outage() {
        let picked = pick_error(vec![
            error(AppError::InternalError("No images returned by Gemini after 3 attempts (finishReason=STOP)".into())),
            error(AppError::InternalError("OpenAI API error: status 503 code unknown".into())),
        ]);
        assert!(picked.to_string().contains("No images returned by Gemini"));
        let picked = pick_error(vec![
            error(AppError::InternalError("Gemini unavailable (status 402 code 402)".into())),
            error(AppError::InternalError("OpenAI API error: status 503 code unknown".into())),
        ]);
        assert!(picked.to_string().contains("OpenAI API error: status 503"));
    }
}
