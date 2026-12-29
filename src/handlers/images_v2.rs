use worker::{D1Database, Env, Request, Response, RouteContext, Result};
use crate::models::{ImageGenerationRequest, ImageEditRequest, ImageResponse, ImageData, UsageRecord, ErrorResponse, ErrorDetail};
use crate::error::AppError;
use crate::auth;
use crate::storage::store_image_from_bytes;
use crate::credits::get_flat_capability_cost;
use crate::ledgers::{Account, Ledgers};
use crate::tenant::TenantPolicy;
use crate::rate_limit::{check_and_acquire_lock, release_lock};
use crate::providers::{self, ImageProvider, UnifiedImageRequest, UnifiedEditRequest};
use crate::providers::chain::ChainProvider;
use crate::providers::needs::{self, Needs, Resolution};
use crate::watch::Watcher;
use crate::providers::gemini::GEMINI_UNAVAILABLE;
use crate::edits::{self, ChainLink, EditPricing, Funding, Tier};
use crate::guard::live::Watch;
use crate::guard::refusal::Refusal;
use crate::{log_debug, log_error};
use serde_json::json;
use uuid::Uuid;
use chrono::Utc;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

pub async fn handle_generation(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    generate(req, ctx.env, None).await
}

/// Makes pictures from words and answers with them, telling `watcher` what there is to see meanwhile.
pub async fn generate(mut req: Request, env: Env, watcher: Option<&Watcher>) -> Result<Response> {
    let start_time = worker::Date::now().as_millis();

    let auth = {
        let db = env.d1("DB")?;
        match auth::authenticate_with_token(&req, &env, &db).await {
            Ok(a) => a,
            Err(e) => return e.to_response(),
        }
    };
    let user_id = auth.user_id.clone();
    let app_id = auth.app_id.clone();

    if let Err(e) = crate::rate_limit::enforce_write_rate_limit(&env, &app_id, &user_id, "image.generate").await {
        return e.to_response();
    }
    let guarded = match guarded_tenant(&req, &env, &app_id).await {
        Ok(guarded) => guarded,
        Err(refused) => return refused,
    };

    let body_text = match req.text().await {
        Ok(text) => text,
        Err(e) => return AppError::BadRequest(format!("Invalid request body: {}", e)).to_response(),
    };
    if let Some(tenant) = guarded {
        return match serde_json::from_str::<ImageGenerationRequest>(&body_text) {
            Ok(asked) => {
                drop(body_text);
                crate::guard::door::make(&req, &env, &env.d1("DB")?, &auth, &tenant, asked).await
            }
            Err(e) => AppError::BadRequest(format!("Invalid request body: {}", worker::Error::from(e))).to_response(),
        };
    }
    if let Some(response) = crate::handlers::art::try_handle(&env, &auth, &body_text, start_time).await {
        return response;
    }
    let generation_req: ImageGenerationRequest = match serde_json::from_str(&body_text) {
        Ok(req) => req,
        Err(e) => return AppError::BadRequest(format!("Invalid request body: {}", worker::Error::from(e))).to_response(),
    };

    if generation_req.stream && watcher.is_none() {
        return AppError::BadRequest("Streaming is not supported yet".to_string()).to_response();
    }
    if let Err(e) = needs::check_shape(generation_req.aspect_ratio.as_deref()) {
        return e.to_response();
    }
    let resolution = match Resolution::requested(generation_req.resolution.as_deref()) {
        Ok(resolution) => resolution,
        Err(e) => return e.to_response(),
    };
    
    let db = env.d1("DB")?;
    let policy = match TenantPolicy::load(&db, &app_id).await {
        Ok(p) => p,
        Err(e) => return e.to_response(),
    };

    let watch = match Watch::open(&req, &env, &db, &auth).await {
        Ok(watch) => watch,
        Err(refusal) => return refusal.to_response(Utc::now().timestamp()),
    };

    if let Err(_) = check_and_acquire_lock(&app_id, &user_id, &db).await {
        return Ok(Response::error("Another request is already in progress", 429)?);
    }

    let (mut provider, priced) = match image_provider(&db, &env, &policy, &app_id, &generation_req.model).await {
        Ok(resolved) => resolved,
        Err(e) => {
            let _ = release_lock(&app_id, &user_id, &db).await;
            return e.to_response();
        }
    };

    let unified_request = UnifiedImageRequest {
        strict: watch.as_ref().map(Watch::strict),
        prompt: generation_req.prompt.clone(),
        model: generation_req.model.clone(),
        n: Some(generation_req.n),
        size: Some(generation_req.size.clone()),
        quality: Some(generation_req.quality.clone()),
        background: Some(generation_req.background.clone()),
        moderation: generation_req.moderation.clone(),
        output_compression: generation_req.output_compression,
        output_format: Some(generation_req.output_format.clone()),
        partial_images: Some(generation_req.partial_images),
        user: generation_req.user.clone(),
        aspect_ratio: generation_req.aspect_ratio.clone(),
        resolution,
    };
    let needs = Needs::new(Some(&generation_req.background), None).at(resolution);
    if let Err(e) = check_size_is_sold(priced.as_ref(), needs, generation_req.n) {
        let _ = release_lock(&app_id, &user_id, &db).await;
        return e.to_response();
    }
    if let Some(watch) = &watch {
        if let Err(refusal) = watch.lookout().before(&generation_req.prompt, &[]).await {
            return refused(&db, refusal, FailedRequest {
                app_id: &app_id,
                user_id: &user_id,
                request_type: "generation",
                provider: "guard",
                model: &generation_req.model,
                prompt: "",
                size: recorded_size(&generation_req.size, resolution),
                quality: &generation_req.quality,
                image_count: generation_req.n,
                input_images_count: None,
                response_time_ms: (worker::Date::now().as_millis() - start_time) as u32,
                error: "",
            }).await;
        }
    }

    let mut cost_estimate = provider.estimate_cost(&unified_request);
    if let Some(flat) = get_flat_capability_cost(&app_id, "image.generate", &db).await {
        cost_estimate.credits = flat;
    }
    let funding = plan_funding(&env, &db, &auth, priced.as_ref(), generation_req.n, resolution).await;
    if let Some(funding) = &funding {
        cost_estimate.credits = funding.credits();
    }

    if let Some(priced) = &priced {
        let chain = capable_chain(&priced.tier, funding.as_ref(), needs);
        if chain != priced.tier.chain {
            provider = match ChainProvider::new(&chain, &env, &policy) {
                Ok(free) => Box::new(free),
                Err(e) => {
                    release_claim(&db, &auth, funding.as_ref()).await;
                    let _ = release_lock(&app_id, &user_id, &db).await;
                    return AppError::from(e).to_response();
                }
            };
        }
    }

    if cost_estimate.credits > 0 {
        if let Err(e) = Ledgers::new(&env, &db).check_and_reserve_credits(&auth.account, cost_estimate.credits).await {
            release_claim(&db, &auth, funding.as_ref()).await;
            let _ = release_lock(&app_id, &user_id, &db).await;
            return credit_check_failure_response(e, &env, &db, &auth.account, "image.generate").await;
        }
    }

    log_debug!("Sending request to provider", json!({
        "provider": provider.get_name(),
        "model": &generation_req.model,
        "prompt_length": generation_req.prompt.len(),
        "n": generation_req.n,
    }));

    let provider_response = match provider.generate_image(&unified_request, watcher).await {
        Ok(resp) => resp,
        Err(e) => {
            let _ = release_lock(&app_id, &user_id, &db).await;
            release_claim(&db, &auth, funding.as_ref()).await;

            let error_msg = e.to_string();
            record_failed_request(&db, FailedRequest {
                app_id: &app_id,
                user_id: &user_id,
                request_type: "generation",
                provider: provider.get_name(),
                model: &generation_req.model,
                prompt: policy.prompt_for_storage(&generation_req.prompt),
                size: recorded_size(&generation_req.size, resolution),
                quality: &generation_req.quality,
                image_count: generation_req.n,
                input_images_count: None,
                response_time_ms: (worker::Date::now().as_millis() - start_time) as u32,
                error: &error_msg,
            }).await;
            if let (Some(watch), AppError::Declined(reason)) = (&watch, AppError::from(e)) {
                return watch.lookout().declined(&reason).await.to_response(Utc::now().timestamp());
            }
            return provider_failure_response(&error_msg, "prompt");
        }
    };

    let mut image_data_list = Vec::new();
    let mut r2_keys = Vec::new();
    let mut images_stored = 0;
    let served_model = served_model(&provider_response, &generation_req.model);
    let served_provider = providers::provider_name(&served_model);
    if let Some(watch) = &watch {
        let painted: Vec<&[u8]> = provider_response.images.iter().map(|image| image.data.as_slice()).collect();
        if let Err(refusal) = watch.lookout().after(&painted).await {
            crate::spend::count_images(&db, &app_id, served_provider, &served_model, painted.len() as u32, resolution, provider_response.usage.as_ref()).await;
            release_claim(&db, &auth, funding.as_ref()).await;
            return refused(&db, refusal, FailedRequest {
                app_id: &app_id,
                user_id: &user_id,
                request_type: "generation",
                provider: served_provider,
                model: &served_model,
                prompt: "",
                size: recorded_size(&generation_req.size, resolution),
                quality: &generation_req.quality,
                image_count: generation_req.n,
                input_images_count: None,
                response_time_ms: (worker::Date::now().as_millis() - start_time) as u32,
                error: "",
            }).await;
        }
    }
    
    for (i, image_bytes) in provider_response.images.iter().enumerate() {
        if !policy.store_images {
            image_data_list.push(returned_image(&image_bytes.data, &provider_response.revised_prompts, i, &policy));
            images_stored += 1;
            continue;
        }
        
        match store_image_from_bytes(
            &env,
            &user_id,
            &image_bytes.data,
            &generation_req.prompt,
            &served_model,
            recorded_size(&generation_req.size, resolution),
            Some(&generation_req.quality),
            served_provider,
        ).await {
            Ok(stored_image) => {
                let db = env.d1("DB")?;

                let per_image_credits = cost_estimate.credits / generation_req.n as u32;
                let cost_cents = (cost_estimate.credits as f32 / 3.0) as i32;
                let is_public: i32 = if generation_req.is_public.unwrap_or(false) { 1 } else { 0 };

                let stmt = db.prepare(
                    "INSERT INTO stored_images (id, app_id, user_id, r2_key, prompt, provider, model, size, quality, created_at, expires_at, cost_cents, credits_charged, is_public)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                );

                let _ = stmt
                    .bind(&[
                        stored_image.id.clone().into(),
                        app_id.clone().into(),
                        stored_image.user_id.clone().into(),
                        stored_image.r2_key.clone().into(),
                        policy.prompt_for_storage(&stored_image.prompt).into(),
                        served_provider.into(),
                        stored_image.model.clone().into(),
                        stored_image.size.clone().into(),
                        generation_req.quality.clone().into(),
                        stored_image.created_at.to_rfc3339().into(),
                        stored_image.expires_at.to_rfc3339().into(),
                        cost_cents.into(),
                        per_image_credits.into(),
                        is_public.into(),
                    ])?
                    .run()
                    .await?;
                
                r2_keys.push(stored_image.r2_key.clone());
                
                let revised_prompt = provider_response.revised_prompts
                    .get(i)
                    .and_then(|p| p.clone());
                
                image_data_list.push(ImageData {
                    b64_json: None,
                    url: Some(stored_image.url.clone()),
                    revised_prompt,
                });
                
                images_stored += 1;
            }
            Err(e) => {
                log_error!("Failed to store image in R2", json!({
                    "error": e.to_string(),
                    "user_id": &user_id
                }));
            }
        }
    }
    
    if images_stored == 0 {
        release_claim(&db, &auth, funding.as_ref()).await;
    } else if let Some(priced) = &priced {
        edits::note_success(&db, &auth, &priced.pricing, Utc::now()).await;
    }
    let actual_credits_to_charge = settle(&db, &auth, funding.as_ref().zip(priced.as_ref()), cost_estimate.credits, images_stored, generation_req.n as u32).await;
    if actual_credits_to_charge > 0 {
        let description = charge_description("Generated", images_stored, &served_model, priced.as_ref(), resolution);
        
        if let Err(e) = Ledgers::new(&env, &db).deduct_credits_keyed(
            &auth.account,
            actual_credits_to_charge,
            &description,
            &r2_keys.join(","),
            &format!("spend:image:{}", Uuid::new_v4()),
        ).await {
            log_error!("Failed to deduct credits", json!({
                "error": e.to_string(),
                "user_id": &user_id,
                "credits": actual_credits_to_charge,
                "images_stored": images_stored
            }));
        }
    }

    let response_time_ms = (worker::Date::now().as_millis() - start_time) as u32;
    let usage = provider_response.usage.as_ref();

    let _usage_record = UsageRecord {
        id: Uuid::new_v4().to_string(),
        user_id: user_id.clone(),
        request_type: "generation".to_string(),
        model: served_model.clone(),
        prompt: policy.prompt_for_storage(&generation_req.prompt).to_string(),
        image_size: recorded_size(&generation_req.size, resolution).to_string(),
        image_quality: generation_req.quality.clone(),
        image_count: generation_req.n,
        input_images_count: None,
        total_tokens: usage.map(|u| u.total_tokens).unwrap_or(0),
        input_tokens: usage.map(|u| u.input_tokens).unwrap_or(0),
        output_tokens: usage.map(|u| u.output_tokens).unwrap_or(0),
        text_tokens: usage.map(|u| u.input_tokens_details.text_tokens).unwrap_or(0),
        image_tokens: usage.map(|u| u.input_tokens_details.image_tokens).unwrap_or(0),
        r2_keys,
        response_time_ms,
        error: None,
        created_at: Utc::now(),
    };

    let db = env.d1("DB")?;
    let stmt = db.prepare(
        "INSERT INTO usage_records (id, app_id, user_id, request_type, provider, model, prompt, image_size, image_quality,
         image_count, input_images_count, total_tokens, input_tokens, output_tokens, text_tokens,
         image_tokens, r2_keys, response_time_ms, simplified_cost, error, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
    );

    let simplified_cost = served_provider == "gemini";

    let _ = stmt
        .bind(&[
            _usage_record.id.into(),
            app_id.clone().into(),
            _usage_record.user_id.into(),
            _usage_record.request_type.into(),
            served_provider.into(),
            _usage_record.model.into(),
            _usage_record.prompt.into(),
            _usage_record.image_size.into(),
            _usage_record.image_quality.into(),
            _usage_record.image_count.into(),
            _usage_record.input_images_count.map(|n| n.into()).unwrap_or(worker::wasm_bindgen::JsValue::NULL),
            _usage_record.total_tokens.into(),
            _usage_record.input_tokens.into(),
            _usage_record.output_tokens.into(),
            _usage_record.text_tokens.into(),
            _usage_record.image_tokens.into(),
            serde_json::to_string(&_usage_record.r2_keys).unwrap().into(),
            _usage_record.response_time_ms.into(),
            simplified_cost.into(),
            worker::wasm_bindgen::JsValue::NULL,
            _usage_record.created_at.to_rfc3339().into(),
        ])?
        .run()
        .await?;

    crate::spend::count_images(&db, &app_id, providers::provider_name(&served_model), &served_model, images_stored, resolution, usage).await;
    let _ = release_lock(&app_id, &user_id, &db).await;

    let response = ImageResponse {
        created: Utc::now().timestamp() as u64,
        data: image_data_list,
        background: if served_provider == "openai" { Some(generation_req.background) } else { None },
        output_format: Some(generation_req.output_format),
        size: Some(generation_req.size),
        quality: if served_provider == "openai" { Some(generation_req.quality) } else { None },
        usage: provider_response.usage,
    };
    
    Response::from_json(&response)
}

pub async fn handle_edit(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    edit(req, ctx.env, None).await
}

/// The guard the tenant's pictures run behind, or none for a tenant without one. One that cannot be read shuts the door,
/// and so does a request heavier than the tenant reads, before it is.
async fn guarded_tenant(req: &Request, env: &Env, app_id: &str) -> std::result::Result<Option<crate::guard::policy::Tenant>, Result<Response>> {
    let db = env.d1("DB").map_err(Err)?;
    match crate::guard::policy::load(&db, app_id).await {
        Ok(Some(tenant)) if crate::guard::door::is_too_heavy(req, &tenant) => {
            Err(AppError::BadRequest("The attached pictures are too large".to_string()).to_response())
        }
        Ok(tenant) => Ok(tenant),
        Err(e) => {
            log_error!("A tenant's guard cannot be read", json!({ "app_id": app_id, "error": format!("{e:?}") }));
            Err(crate::guard::refusal::Refusal::Unavailable.to_response(Utc::now().timestamp()))
        }
    }
}

/// Changes pictures and answers with them, telling `watcher` what there is to see meanwhile.
pub async fn edit(mut req: Request, env: Env, watcher: Option<&Watcher>) -> Result<Response> {
    let start_time = worker::Date::now().as_millis();

    let auth = {
        let db = env.d1("DB")?;
        match auth::authenticate_with_token(&req, &env, &db).await {
            Ok(a) => a,
            Err(e) => return e.to_response(),
        }
    };
    let user_id = auth.user_id.clone();
    let app_id = auth.app_id.clone();

    if let Err(e) = crate::rate_limit::enforce_write_rate_limit(&env, &app_id, &user_id, "image.edit").await {
        return e.to_response();
    }
    let guarded = match guarded_tenant(&req, &env, &app_id).await {
        Ok(guarded) => guarded,
        Err(refused) => return refused,
    };

    let edit_req: ImageEditRequest = match req.json().await {
        Ok(req) => req,
        Err(e) => return AppError::BadRequest(format!("Invalid request body: {}", e)).to_response(),
    };

    if let Some(tenant) = guarded {
        return crate::guard::door::change(&req, &env, &env.d1("DB")?, &auth, &tenant, edit_req).await;
    }
    if edit_req.stream && watcher.is_none() {
        return AppError::BadRequest("Streaming is not supported yet".to_string()).to_response();
    }
    if let Err(e) = needs::check_shape(edit_req.aspect_ratio.as_deref()) {
        return e.to_response();
    }
    let resolution = match Resolution::requested(edit_req.resolution.as_deref()) {
        Ok(resolution) => resolution,
        Err(e) => return e.to_response(),
    };
    
    let db = env.d1("DB")?;
    let policy = match TenantPolicy::load(&db, &app_id).await {
        Ok(p) => p,
        Err(e) => return e.to_response(),
    };

    let watch = match Watch::open(&req, &env, &db, &auth).await {
        Ok(watch) => watch,
        Err(refusal) => return refusal.to_response(Utc::now().timestamp()),
    };

    if let Err(_) = check_and_acquire_lock(&app_id, &user_id, &db).await {
        return Ok(Response::error("Another request is already in progress", 429)?);
    }

    let (mut provider, priced) = match image_provider(&db, &env, &policy, &app_id, &edit_req.model).await {
        Ok(resolved) => resolved,
        Err(e) => {
            let _ = release_lock(&app_id, &user_id, &db).await;
            return e.to_response();
        }
    };

    if !provider.get_supported_features().supports_edit {
        let _ = release_lock(&app_id, &user_id, &db).await;
        return AppError::BadRequest(format!("Model {} does not support image editing", edit_req.model)).to_response();
    }

    let unified_request = UnifiedEditRequest {
        strict: watch.as_ref().map(Watch::strict),
        image: edit_req.image.clone(),
        prompt: edit_req.prompt.clone(),
        mask: edit_req.mask.clone(),
        region: edit_req.mask_region.clone(),
        aspect_ratio: edit_req.aspect_ratio.clone(),
        resolution,
        model: edit_req.model.clone(),
        n: Some(edit_req.n),
        size: Some(edit_req.size.clone()),
        quality: Some(edit_req.quality.clone()),
        background: Some(edit_req.background.clone()),
        input_fidelity: Some(edit_req.input_fidelity.clone()),
        output_compression: edit_req.output_compression,
        output_format: Some(edit_req.output_format.clone()),
        partial_images: Some(edit_req.partial_images),
        user: edit_req.user.clone(),
    };
    let needs = Needs::new(Some(&edit_req.background), edit_req.mask_region.as_deref().or(edit_req.mask.as_deref())).at(resolution);
    if let Err(e) = check_size_is_sold(priced.as_ref(), needs, edit_req.n) {
        let _ = release_lock(&app_id, &user_id, &db).await;
        return e.to_response();
    }
    if let Some(watch) = &watch {
        let attached: Vec<&str> = edit_req.image.iter().chain(&edit_req.mask).chain(&edit_req.mask_region).map(String::as_str).collect();
        if let Err(refusal) = watch.lookout().before(&edit_req.prompt, &attached).await {
            return refused(&db, refusal, FailedRequest {
                app_id: &app_id,
                user_id: &user_id,
                request_type: "edit",
                provider: "guard",
                model: &edit_req.model,
                prompt: "",
                size: recorded_size(&edit_req.size, resolution),
                quality: &edit_req.quality,
                image_count: edit_req.n,
                input_images_count: Some(edit_req.image.len() as u8),
                response_time_ms: (worker::Date::now().as_millis() - start_time) as u32,
                error: "",
            }).await;
        }
    }

    let mut cost_estimate = provider.estimate_edit_cost(&unified_request);
    let funding = plan_funding(&env, &db, &auth, priced.as_ref(), edit_req.n, resolution).await;
    if let Some(funding) = &funding {
        cost_estimate.credits = funding.credits();
    }

    if let Some(priced) = &priced {
        let chain = capable_chain(&priced.tier, None, needs);
        if chain != priced.tier.chain {
            provider = match ChainProvider::new(&chain, &env, &policy) {
                Ok(capable) => Box::new(capable),
                Err(e) => {
                    release_claim(&db, &auth, funding.as_ref()).await;
                    let _ = release_lock(&app_id, &user_id, &db).await;
                    return AppError::from(e).to_response();
                }
            };
        }
    }

    if cost_estimate.credits > 0 {
        if let Err(e) = Ledgers::new(&env, &db).check_and_reserve_credits(&auth.account, cost_estimate.credits).await {
            release_claim(&db, &auth, funding.as_ref()).await;
            let _ = release_lock(&app_id, &user_id, &db).await;
            return credit_check_failure_response(e, &env, &db, &auth.account, "image.edit").await;
        }
    }

    log_debug!("Sending edit request to provider", json!({
        "provider": provider.get_name(),
        "model": &edit_req.model,
        "prompt_length": edit_req.prompt.len(),
        "n": edit_req.n,
    }));

    let provider_response = match provider.edit_image(&unified_request, watcher).await {
        Ok(resp) => resp,
        Err(e) => {
            let _ = release_lock(&app_id, &user_id, &db).await;
            release_claim(&db, &auth, funding.as_ref()).await;

            let error_msg = e.to_string();
            record_failed_request(&db, FailedRequest {
                app_id: &app_id,
                user_id: &user_id,
                request_type: "edit",
                provider: provider.get_name(),
                model: &edit_req.model,
                prompt: policy.prompt_for_storage(&edit_req.prompt),
                size: recorded_size(&edit_req.size, resolution),
                quality: &edit_req.quality,
                image_count: edit_req.n,
                input_images_count: Some(edit_req.image.len() as u8),
                response_time_ms: (worker::Date::now().as_millis() - start_time) as u32,
                error: &error_msg,
            }).await;
            if let (Some(watch), AppError::Declined(reason)) = (&watch, AppError::from(e)) {
                return watch.lookout().declined(&reason).await.to_response(Utc::now().timestamp());
            }
            return provider_failure_response(&error_msg, "image");
        }
    };

    let mut image_data_list = Vec::new();
    let mut r2_keys = Vec::new();
    let mut images_stored = 0;
    let served_model = served_model(&provider_response, &edit_req.model);
    let served_provider = providers::provider_name(&served_model);
    if let Some(watch) = &watch {
        let painted: Vec<&[u8]> = provider_response.images.iter().map(|image| image.data.as_slice()).collect();
        if let Err(refusal) = watch.lookout().after(&painted).await {
            crate::spend::count_images(&db, &app_id, served_provider, &served_model, painted.len() as u32, resolution, provider_response.usage.as_ref()).await;
            release_claim(&db, &auth, funding.as_ref()).await;
            return refused(&db, refusal, FailedRequest {
                app_id: &app_id,
                user_id: &user_id,
                request_type: "edit",
                provider: served_provider,
                model: &served_model,
                prompt: "",
                size: recorded_size(&edit_req.size, resolution),
                quality: &edit_req.quality,
                image_count: edit_req.n,
                input_images_count: Some(edit_req.image.len() as u8),
                response_time_ms: (worker::Date::now().as_millis() - start_time) as u32,
                error: "",
            }).await;
        }
    }
    
    for (i, image_bytes) in provider_response.images.iter().enumerate() {
        if !policy.store_images {
            image_data_list.push(returned_image(&image_bytes.data, &provider_response.revised_prompts, i, &policy));
            images_stored += 1;
            continue;
        }

        match store_image_from_bytes(
            &env,
            &user_id,
            &image_bytes.data,
            &edit_req.prompt,
            &served_model,
            recorded_size(&edit_req.size, resolution),
            Some(&edit_req.quality),
            served_provider,
        ).await {
            Ok(stored_image) => {
                let db = env.d1("DB")?;

                let per_image_credits = cost_estimate.credits / edit_req.n as u32;
                let cost_cents = (cost_estimate.credits as f32 / 3.0) as i32;
                let is_public: i32 = if edit_req.is_public.unwrap_or(false) { 1 } else { 0 };

                let stmt = db.prepare(
                    "INSERT INTO stored_images (id, app_id, user_id, r2_key, prompt, provider, model, size, quality, created_at, expires_at, cost_cents, credits_charged, is_public)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                );

                let _ = stmt
                    .bind(&[
                        stored_image.id.clone().into(),
                        app_id.clone().into(),
                        stored_image.user_id.clone().into(),
                        stored_image.r2_key.clone().into(),
                        policy.prompt_for_storage(&stored_image.prompt).into(),
                        served_provider.into(),
                        stored_image.model.clone().into(),
                        stored_image.size.clone().into(),
                        edit_req.quality.clone().into(),
                        stored_image.created_at.to_rfc3339().into(),
                        stored_image.expires_at.to_rfc3339().into(),
                        cost_cents.into(),
                        per_image_credits.into(),
                        is_public.into(),
                    ])?
                    .run()
                    .await?;
                
                r2_keys.push(stored_image.r2_key.clone());
                
                let revised_prompt = provider_response.revised_prompts
                    .get(i)
                    .and_then(|p| p.clone());
                
                image_data_list.push(ImageData {
                    b64_json: None,
                    url: Some(stored_image.url.clone()),
                    revised_prompt,
                });
                
                images_stored += 1;
            }
            Err(e) => {
                log_error!("Failed to store image in R2", json!({
                    "error": e.to_string(),
                    "user_id": &user_id
                }));
            }
        }
    }
    
    if images_stored == 0 {
        release_claim(&db, &auth, funding.as_ref()).await;
    } else if let Some(priced) = &priced {
        edits::note_success(&db, &auth, &priced.pricing, Utc::now()).await;
    }
    let actual_credits_to_charge = settle(&db, &auth, funding.as_ref().zip(priced.as_ref()), cost_estimate.credits, images_stored, edit_req.n as u32).await;
    if actual_credits_to_charge > 0 {
        let description = charge_description("Edited", images_stored, &served_model, priced.as_ref(), resolution);
        
        if let Err(e) = Ledgers::new(&env, &db).deduct_credits_keyed(
            &auth.account,
            actual_credits_to_charge,
            &description,
            &r2_keys.join(","),
            &format!("spend:image:{}", Uuid::new_v4()),
        ).await {
            log_error!("Failed to deduct credits", json!({
                "error": e.to_string(),
                "user_id": &user_id,
                "credits": actual_credits_to_charge,
                "images_stored": images_stored
            }));
        }
    }

    let response_time_ms = (worker::Date::now().as_millis() - start_time) as u32;
    let usage = provider_response.usage.as_ref();

    let _usage_record = UsageRecord {
        id: Uuid::new_v4().to_string(),
        user_id: user_id.clone(),
        request_type: "edit".to_string(),
        model: served_model.clone(),
        prompt: policy.prompt_for_storage(&edit_req.prompt).to_string(),
        image_size: recorded_size(&edit_req.size, resolution).to_string(),
        image_quality: edit_req.quality.clone(),
        image_count: edit_req.n,
        input_images_count: Some(edit_req.image.len() as u8),
        total_tokens: usage.map(|u| u.total_tokens).unwrap_or(0),
        input_tokens: usage.map(|u| u.input_tokens).unwrap_or(0),
        output_tokens: usage.map(|u| u.output_tokens).unwrap_or(0),
        text_tokens: usage.map(|u| u.input_tokens_details.text_tokens).unwrap_or(0),
        image_tokens: usage.map(|u| u.input_tokens_details.image_tokens).unwrap_or(0),
        r2_keys,
        response_time_ms,
        error: None,
        created_at: Utc::now(),
    };

    let db = env.d1("DB")?;
    let stmt = db.prepare(
        "INSERT INTO usage_records (id, app_id, user_id, request_type, provider, model, prompt, image_size, image_quality,
         image_count, input_images_count, total_tokens, input_tokens, output_tokens, text_tokens,
         image_tokens, r2_keys, response_time_ms, simplified_cost, error, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
    );

    let simplified_cost = served_provider == "gemini";

    let _ = stmt
        .bind(&[
            _usage_record.id.into(),
            app_id.clone().into(),
            _usage_record.user_id.into(),
            _usage_record.request_type.into(),
            served_provider.into(),
            _usage_record.model.into(),
            _usage_record.prompt.into(),
            _usage_record.image_size.into(),
            _usage_record.image_quality.into(),
            _usage_record.image_count.into(),
            _usage_record.input_images_count.map(|n| n.into()).unwrap_or(worker::wasm_bindgen::JsValue::NULL),
            _usage_record.total_tokens.into(),
            _usage_record.input_tokens.into(),
            _usage_record.output_tokens.into(),
            _usage_record.text_tokens.into(),
            _usage_record.image_tokens.into(),
            serde_json::to_string(&_usage_record.r2_keys).unwrap().into(),
            _usage_record.response_time_ms.into(),
            simplified_cost.into(),
            worker::wasm_bindgen::JsValue::NULL,
            _usage_record.created_at.to_rfc3339().into(),
        ])?
        .run()
        .await?;

    crate::spend::count_images(&db, &app_id, providers::provider_name(&served_model), &served_model, images_stored, resolution, usage).await;
    let _ = release_lock(&app_id, &user_id, &db).await;

    let response = ImageResponse {
        created: Utc::now().timestamp() as u64,
        data: image_data_list,
        background: if served_provider == "openai" { Some(edit_req.background) } else { None },
        output_format: Some(edit_req.output_format),
        size: Some(edit_req.size),
        quality: if served_provider == "openai" { Some(edit_req.quality) } else { None },
        usage: provider_response.usage,
    };
    
    Response::from_json(&response)
}

/// An image handed straight back to the client as base64 because the tenant keeps no
/// images. The provider's revised prompt echoes the user's text, so it is only returned
/// to tenants that keep prompts.
fn returned_image(bytes: &[u8], revised_prompts: &[Option<String>], index: usize, policy: &TenantPolicy) -> ImageData {
    let revised_prompt = if policy.store_prompts {
        revised_prompts.get(index).and_then(|p| p.clone())
    } else {
        None
    };
    ImageData {
        b64_json: Some(BASE64.encode(bytes)),
        url: None,
        revised_prompt,
    }
}

/// A 402 from the credit check is a paywall hit; it is logged before answering so the
/// funnel shows who ran out, not just who paid. Any other failure answers as before.
pub(crate) async fn credit_check_failure_response(
    error: worker::Error,
    env: &worker::Env,
    db: &D1Database,
    account: &Account,
    capability: &str,
) -> Result<Response> {
    let app_error = AppError::from(error);
    if matches!(app_error, AppError::PaymentRequired(..)) {
        let ledgers = Ledgers::new(env, db);
        let balance = ledgers.get_user_balance(account).await.unwrap_or(0);
        ledgers.record_paywall_event(account, capability, balance).await;
    }
    app_error.to_response()
}

/// An image request that produced no image, logged so the funnel can tell a user who
/// never tried from one who tried and was refused.
pub(crate) struct FailedRequest<'a> {
    pub app_id: &'a str,
    pub user_id: &'a str,
    pub request_type: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub prompt: &'a str,
    pub size: &'a str,
    pub quality: &'a str,
    pub image_count: u8,
    pub input_images_count: Option<u8>,
    pub response_time_ms: u32,
    pub error: &'a str,
}

/// Best-effort: a logging failure never changes the response the caller already gets.
pub(crate) async fn record_failed_request(db: &D1Database, failed: FailedRequest<'_>) {
    let error: String = failed.error.chars().take(500).collect();
    let stmt = db
        .prepare(
            "INSERT INTO usage_records (id, app_id, user_id, request_type, provider, model, prompt, image_size, image_quality,
             image_count, input_images_count, total_tokens, input_tokens, output_tokens, text_tokens,
             image_tokens, r2_keys, response_time_ms, simplified_cost, error, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, 0, 0, 0, 0, '[]', ?, ?, ?, ?)",
        )
        .bind(&[
            Uuid::new_v4().to_string().into(),
            failed.app_id.into(),
            failed.user_id.into(),
            failed.request_type.into(),
            failed.provider.into(),
            failed.model.into(),
            failed.prompt.into(),
            failed.size.into(),
            failed.quality.into(),
            failed.image_count.into(),
            failed.input_images_count.map(|n| n.into()).unwrap_or(worker::wasm_bindgen::JsValue::NULL),
            failed.response_time_ms.into(),
            (failed.provider == "gemini").into(),
            error.into(),
            Utc::now().to_rfc3339().into(),
        ]);
    match stmt {
        Ok(s) => {
            if let Err(e) = s.run().await {
                worker::console_log!("record_failed_request: insert failed: {:?}", e);
            }
        }
        Err(e) => worker::console_log!("record_failed_request: prepare failed: {:?}", e),
    }
}

/// Ends a request the checks refused. It is logged by its code and its rule, never with its words.
async fn refused(db: &D1Database, refusal: Refusal, request: FailedRequest<'_>) -> Result<Response> {
    let _ = release_lock(request.app_id, request.user_id, db).await;
    let told = refusal.told();
    let error = format!("guard: {} {}", told.code, told.reason.unwrap_or_default());
    record_failed_request(db, FailedRequest { error: error.trim_end(), ..request }).await;
    refusal.to_response(Utc::now().timestamp())
}

/// The models a request is served by: those of its funding that can do what it asks, else those of its tier that can,
/// else the tier's own, which then does what it can.
fn capable_chain(tier: &Tier, funding: Option<&Funding>, needs: Needs) -> Vec<ChainLink> {
    let funded = needs.links(edits::chain_for(tier, funding));
    if !funded.is_empty() {
        return funded;
    }
    let capable = needs.links(&tier.chain);
    if capable.is_empty() { tier.chain.clone() } else { capable }
}

/// A tenant with per-edit pricing (migration 035) gets its tier's model chain; every other tenant gets the provider
/// of the model it named, as before.
struct Priced {
    pricing: EditPricing,
    tier: Tier,
}

async fn image_provider(
    db: &D1Database,
    env: &worker::Env,
    policy: &TenantPolicy,
    app_id: &str,
    model: &str,
) -> std::result::Result<(Box<dyn ImageProvider>, Option<Priced>), AppError> {
    let as_app_error = |e: worker::Error| AppError::from(e);
    let Some(pricing) = EditPricing::load(db, app_id).await? else {
        return Ok((providers::get_provider(model, env, policy).map_err(as_app_error)?, None));
    };
    let tier = edits::load_tier(db, app_id, model).await?;
    let chain = ChainProvider::new(&tier.chain, env, policy).map_err(as_app_error)?;
    Ok((Box::new(chain), Some(Priced { pricing, tier })))
}

/// Refuses a picture larger than 1K where nothing prices it: from a tenant that charges by the model, or a tier whose
/// models have no price for that size. Sold as asked for, it would be a small picture at a large one's price.
fn check_size_is_sold(priced: Option<&Priced>, needs: Needs, n: u8) -> std::result::Result<(), AppError> {
    needs.check_size(n)?;
    let is_sold = || priced.is_some_and(|priced| !needs.links(&priced.tier.chain).is_empty());
    if !needs.resolution.is_larger() || is_sold() {
        return Ok(());
    }
    Err(AppError::BadRequest(format!("{} pictures are not offered here", needs.resolution.name())))
}

/// The size a picture is kept and counted under: the one it was sold at when that is more than 1K, else the one named.
fn recorded_size(named: &str, resolution: Resolution) -> &str {
    if resolution.is_larger() { resolution.name() } else { named }
}

async fn plan_funding(
    env: &worker::Env,
    db: &D1Database,
    auth: &auth::AuthedUser,
    priced: Option<&Priced>,
    n: u8,
    resolution: Resolution,
) -> Option<Funding> {
    let priced = priced?;
    Some(edits::plan_funding(env, db, auth, &priced.pricing, &priced.tier, n as u32, resolution, Utc::now()).await)
}

async fn release_claim(db: &D1Database, auth: &auth::AuthedUser, funding: Option<&Funding>) {
    if let Some(claim) = funding.and_then(Funding::claim) {
        edits::release(db, auth, claim).await;
    }
}

/// The credits `kept` of `asked` images cost, with the allowance edits none of them used given back. Nothing kept costs
/// nothing here: the whole claim was released before.
async fn settle(
    db: &D1Database,
    auth: &auth::AuthedUser,
    funded: Option<(&Funding, &Priced)>,
    estimate: u32,
    kept: u32,
    asked: u32,
) -> u32 {
    if kept == 0 {
        return 0;
    }
    let Some((funding, priced)) = funded else {
        return estimate * kept / asked;
    };
    let settlement = funding.settle(kept, asked, priced.pricing.credits_per_edit);
    if let Some(unused) = &settlement.unused {
        edits::release(db, auth, unused).await;
    }
    settlement.credits
}

/// The model that made the images, or the requested one when the provider did not say.
fn served_model(response: &providers::ProviderResponse, requested: &str) -> String {
    response.served_by.clone().unwrap_or_else(|| requested.to_string())
}

/// The ledger line of a charge: a per-edit tenant's names the tier, every other the model.
fn charge_description(verb: &str, images: u32, served_model: &str, priced: Option<&Priced>, resolution: Resolution) -> String {
    match priced {
        Some(priced) if resolution.is_larger() => format!("{} {} image(s), {} {}", verb, images, priced.tier.name, resolution.name()),
        Some(priced) => format!("{} {} image(s), {}", verb, images, priced.tier.name),
        None => format!("{} {} image(s) using {}", verb, images, served_model),
    }
}

/// The response for a provider call that produced nothing. A refusal is the request
/// being declined, not a server fault: moderation answers 400, and a Gemini reply
/// without an image (usually its safety filter on a photo of a person) answers 422
/// `no_image`, so clients can explain it instead of reporting a server error. A Gemini call
/// that failed outright (billing, outage) answers 503 `provider_unavailable`, which tells the
/// user to come back later instead of rewording a request that was never the problem.
pub(crate) fn provider_failure_response(error_msg: &str, retry_subject: &str) -> Result<Response> {
    let (status, error_type, code, message) =
        if error_msg.contains("content_policy_violation") || error_msg.contains("moderation") {
            (
                400,
                "moderation_error",
                "moderation_blocked",
                format!("Our AI backend is being a bit too cautious with this image. Nothing wrong on your end - just the underlying service being overly protective. Try a different {} and you should be good to go!", retry_subject),
            )
        } else if error_msg.contains(GEMINI_UNAVAILABLE) || error_msg.contains("OpenAI API error") {
            (
                503,
                "service_unavailable",
                "provider_unavailable",
                "Image making is briefly unavailable on our side. You weren't charged - please try again in a little while.".to_string(),
            )
        } else if error_msg.contains("No images returned by Gemini") {
            (
                422,
                "generation_error",
                "no_image",
                "The model declined to make this image. Try rewording the request - photos of people sometimes trip its safety filter.".to_string(),
            )
        } else {
            return AppError::InternalError(error_msg.to_string()).to_response();
        };

    Response::from_json(&ErrorResponse {
        error: ErrorDetail {
            message,
            error_type: error_type.to_string(),
            param: None,
            code: Some(code.to_string()),
            balance: None,
            reason: None,
            until: None,
        },
    })
    .map(|r| r.with_status(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tenant_that_keeps_no_images_gets_base64_and_no_url() {
        let policy = TenantPolicy { store_images: false, store_prompts: false, ..TenantPolicy::default() };
        let image = returned_image(&[1, 2, 3], &[Some("echoed dream text".to_string())], 0, &policy);
        assert_eq!(image.b64_json.as_deref(), Some("AQID"));
        assert_eq!(image.url, None);
        assert_eq!(image.revised_prompt, None);
    }

    #[test]
    fn a_tenant_that_keeps_prompts_still_gets_the_revised_prompt_back() {
        let policy = TenantPolicy { store_images: false, ..TenantPolicy::default() };
        let image = returned_image(&[1], &[Some("revised".to_string())], 0, &policy);
        assert_eq!(image.revised_prompt.as_deref(), Some("revised"));
    }

    #[test]
    fn the_default_policy_keeps_the_stored_prompt_so_other_tenants_are_unchanged() {
        let policy = TenantPolicy::default();
        assert_eq!(policy.prompt_for_storage("a pier"), "a pier");
        assert!(policy.store_images);
    }
}
