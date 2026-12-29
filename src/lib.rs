use worker::*;

mod models;
mod error;
mod attribution;
mod api_keys;
mod auth;
mod handlers;
mod storage;
mod retention;
mod deployment;
mod credits;
mod crypto_payments;
mod stripe_payments;
mod rate_limit;
mod logger;
mod providers;
mod privacy;
mod chat_alias;
mod edits;
mod guard;
mod purchases;
mod storekit;
mod playstore;
mod art;
mod mock;
mod redact;
mod tenant;
mod ledgers;
mod internal;
mod internal_messages;
mod spend;
mod realtime_billing;
mod realtime_plan;
mod daily;
mod midgar_token;
mod returning;
mod device_bits;
#[cfg(not(target_os = "windows"))]
mod device_check;
mod app_attest;
mod region;
mod watch;
mod image_models;
pub mod wallet;

use handlers::{images, gallery, r2, usage, oauth, oauth_apple, oauth_apple_callback, oauth_native, device_auth, identity};

#[event(scheduled)]
async fn scheduled(_event: ScheduledEvent, env: Env, _ctx: ScheduleContext) {
    console_error_panic_hook::set_once();
    match handlers::realtime::sweep_orphaned_reservations(&env).await {
        Ok(n) if n > 0 => console_log!("realtime sweep refunded {} orphaned reservations", n),
        Ok(_) => {}
        Err(e) => console_error!("realtime sweep failed: {:?}", e),
    }
    match env.d1("DB") {
        Ok(db) => match auth::prune_unused_api_keys(&db).await {
            Ok(n) if n > 0 => console_log!("api key prune deleted {} unused keys", n),
            Ok(_) => {}
            Err(e) => console_error!("api key prune failed: {:?}", e),
        },
        Err(e) => console_error!("api key prune could not open the database: {:?}", e),
    }
    if let Ok(db) = env.d1("DB") {
        ledgers::Ledgers::new(&env, &db).run_wallet_cron().await;
        handlers::playstore::run_cron(&env, &db).await;
        guard::door::run_cron(&env, &db).await;
        retention::run_scheduled(&env, &db).await;
        match returning::forget_expired(&db, chrono::Utc::now()).await {
            Ok(n) if n > 0 => console_log!("forgot {} returning identities older than a year", n),
            Ok(_) => {}
            Err(e) => console_error!("forgetting expired returning identities failed: {:?}", e),
        }
    }
}

/// Loads the tenant spellings table before a request that names a tenant or carries a Midgar token, so the
/// synchronous `X-App-ID` resolution can accept both `dreameater` and `dream-eater`.
async fn warm_app_aliases_for(req: &Request, env: &Env) {
    let headers = req.headers();
    let native_bearer = wallet::link::enabled(env)
        && headers.get("Authorization").ok().flatten().is_some_and(|value| value.starts_with("Bearer eyJ"));
    let names_tenant = headers.has("X-App-ID").unwrap_or(false) || headers.has(midgar_token::TOKEN_HEADER).unwrap_or(false) || native_bearer;
    if !names_tenant {
        return;
    }
    if let Ok(db) = env.d1("DB") {
        tenant::warm_app_aliases(&db).await;
    }
}

#[event(fetch)]
async fn main(req: Request, env: Env, ctx: Context) -> Result<Response> {
    console_error_panic_hook::set_once();
    if let Some(refusal) = region::refusal(&req) {
        return refusal;
    }
    warm_app_aliases_for(&req, &env).await;
    if let Some(work) = watch::requested(&req) {
        return watch::serve(req, env, &ctx, work).await;
    }

    let router = Router::new();
    
    router
        .get("/", |req, _| {
            if handlers::shared_playlists::is_public_host(&req) {
                let target = handlers::shared_playlists::app_store_url("share-root");
                return Response::redirect(Url::parse(&target)?);
            }
            Response::ok(r#"mako — the reactor that powers Midgar Corp's apps

API Documentation: /docs
OpenAPI Specification: /openapi.yaml
Privacy Policy: /privacy-policy"#)
        })
        .get("/docs", |_, _| {
            Response::ok(include_str!("swagger-ui.html"))
                .map(|mut r| {
                    r.headers_mut().set("Content-Type", "text/html").unwrap();
                    r
                })
        })
        .get("/privacy-policy", |_, _| {
            Response::ok(include_str!("privacy_policy.html"))
                .map(|mut r| {
                    r.headers_mut().set("Content-Type", "text/html").unwrap();
                    r
                })
        })
        .get("/privacy/:app", privacy::privacy_handler)
        .get("/terms/:app", privacy::terms_handler)
        .get("/support/:app", privacy::support_handler)
        .get_async("/p/:id", handlers::shared_playlists::page)
        .post_async("/v1/playlists/share", handlers::shared_playlists::share)
        .get_async("/v1/playlists/:id", handlers::shared_playlists::fetch)
        .post_async("/v1/credits/refund", handlers::refunds::refund_charge)
        .get("/payday", privacy::payday_landing)
        .get("/docs/", |req, _| {
            let url = req.url().unwrap();
            let base = format!("{}://{}", url.scheme(), url.host().unwrap());
            Response::redirect(format!("{}/docs", base).parse().unwrap())
        })
        .get("/openapi.yaml", |_, _| {
            Response::ok(include_str!("../openapi.yaml"))
                .map(|mut r| {
                    r.headers_mut().set("Content-Type", "application/yaml").unwrap();
                    r
                })
        })
        .post_async("/v1/images/generations", images::handle_generation)
        .post_async("/v1/images/edits", images::handle_edit)
        .get_async("/v1/images/models", image_models::list)
        .post_async("/v1/pictures/consent", guard::door::consent)
        .delete_async("/v1/pictures/consent", guard::door::consent)
        .get_async("/v1/pictures/:key", guard::door::collect)
        .delete_async("/v1/pictures/:key", guard::door::forget)
        .get_async("/v1/images", gallery::list_images)
        .put_async("/v1/images/visibility", gallery::set_all_visibility)
        .get_async("/v1/images/user/:user_id", gallery::list_user_images)
        .get_async("/v1/images/:image_id", gallery::get_image)
        .delete_async("/v1/images/:image_id", gallery::delete_image)
        .put_async("/v1/images/:image_id/visibility", gallery::set_image_visibility)
        .post_async("/v1/images/:image_id/report", gallery::report_image)
        .get_async("/r2/:user_id/:image_id", r2::serve_image)
        .get_async("/v1/usage/users/:user_id", usage::get_user_usage)
        .get_async("/v1/usage/users/:user_id/details", usage::get_user_usage_details)
        .get_async("/v1/usage/system", usage::get_system_usage)
        .get_async("/v1/auth/github", oauth::github_auth_start)
        .post_async("/v1/auth/github/callback", oauth::github_auth_callback)
        .get_async("/v1/auth/google", oauth::google_auth_start)
        .post_async("/v1/auth/google/callback", oauth::google_auth_callback)
        .post_async("/v1/auth/google/token", oauth_native::google_token_auth)
        .post_async("/v1/auth/apple/token", oauth_native::apple_token_auth)
        .get_async("/v1/auth/apple", oauth_apple::apple_auth_start)
        .post_async("/v1/auth/apple/callback", oauth_apple_callback::apple_auth_callback_page)
        .post_async("/v1/auth/apple/callback/json", oauth_apple::apple_auth_callback)
        .post_async("/v1/auth/device/code", device_auth::start_device_flow)
        .post_async("/v1/auth/device/token", device_auth::poll_device_token)
        .get_async("/v1/auth/device/:device_code/status", device_auth::device_auth_status)
        .post_async("/v1/attribution", handlers::attribution::submit)
        .get_async("/v1/attribution/keywords", handlers::attribution::keywords)
        .post_async("/v1/identity/anonymous", identity::anonymous_register)
        .post_async("/v1/identity/link", identity::link)
        .delete_async("/v1/identity", identity::delete_identity)
        .get_async("/v1/identity/me", identity::identity_me)
        .post_async("/v1/credits/charge", identity::charge_capability)
        .post_async("/v1/run/chat.completion", handlers::chat::chat_completion)
        .post_async("/v1/run/realtime.translate/start", handlers::realtime::start)
        .post_async("/v1/run/realtime.translate/settle", handlers::realtime::settle)
        .get_async("/v1/credits/balance", handlers::credits::get_balance)
        .get_async("/v1/credits/transactions", handlers::credits::list_transactions)
        .get_async("/v1/credits/packs", handlers::credits::list_packs)
        .post_async("/v1/credits/estimate", handlers::credits::estimate_cost)
        .post_async("/v1/credits/purchase", handlers::credits::purchase_credits)
        .get_async("/v1/credits/purchase/:purchase_id/status", handlers::credits::get_purchase_status)
        .post_async("/v1/credits/webhook/crypto", handlers::credits::crypto_payment_webhook)
        .post_async("/v1/ipn/nowpayments", handlers::credits::crypto_payment_webhook)
        .post_async("/v1/credits/purchase/stripe", handlers::credits::create_stripe_checkout)
        .post_async("/v1/stripe/webhook", handlers::credits::stripe_webhook)
        .get_async("/v1/stripe/config", handlers::credits::get_stripe_config)
        .post_async("/v1/credits/purchase/validate", handlers::credits::validate_purchase)
        .post_async("/v1/credits/purchase/revenuecat/validate", handlers::credits::validate_purchase)
        .post_async("/v1/admin/credits/adjust", handlers::credits::admin_adjust_credits)
        .get_async("/v1/admin/credits/stats", handlers::credits::admin_system_stats)
        .get_async("/v1/admin/users", handlers::credits::admin_search_users)
        .post_async("/internal/wallet/grant", handlers::wallet_internal::grant)
        .post_async("/internal/wallet/refund", handlers::wallet_internal::refund)
        .post_async("/internal/wallet/consumption", handlers::wallet_internal::consumption)
        .post_async("/internal/wallet/erase_all", handlers::wallet_internal::erase_all)
        .post_async("/internal/wallet/merge", handlers::wallet_internal::merge)
        .post_async("/internal/messages", handlers::internal_messages::answer)
        .post_async("/internal/guard/check", guard::door::check_only)
        .post_async("/internal/guard/rehearse", guard::door::rehearse)
        .run(req, env)
        .await
}