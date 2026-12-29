//! Apple's DeviceCheck server: whether a token comes from a real device, and the two bits Apple keeps for each device
//! (`crate::device_bits`). Registration asks it for a tenant's free start and the guard for who was shut out for good.

use chrono::Utc;
use jwt_simple::prelude::*;
use serde_json::{json, Value};
use uuid::Uuid;
use worker::{console_log, Env, Fetch, Headers, Method, Request, RequestInit, Response};

use crate::error::AppError;

const DEVICECHECK_HOST_PROD: &str = "https://api.devicecheck.apple.com";
const DEVICECHECK_HOST_DEV: &str = "https://api.development.devicecheck.apple.com";

pub struct DeviceCheckConfig {
    bases: Vec<&'static str>,
    team_id: String,
    key_id: String,
    private_key: String,
}

impl DeviceCheckConfig {
    pub fn load(env: &Env) -> std::result::Result<Self, AppError> {
        let team_id = env
            .var("APPLE_TEAM_ID")
            .map(|v| v.to_string())
            .map_err(|_| AppError::InternalError("APPLE_TEAM_ID not configured".to_string()))?;

        let key_id = env
            .var("DEVICECHECK_KEY_ID")
            .map(|v| v.to_string())
            .or_else(|_| env.secret("DEVICECHECK_KEY_ID").map(|v| v.to_string()))
            .map_err(|_| AppError::InternalError("DEVICECHECK_KEY_ID not configured".to_string()))?;

        let private_key = env
            .secret("DEVICECHECK_PRIVATE_KEY")
            .map(|v| v.to_string())
            .map_err(|_| AppError::InternalError("DEVICECHECK_PRIVATE_KEY not configured".to_string()))?;

        let bases = Self::ordered_bases(env);

        Ok(Self { bases, team_id, key_id, private_key })
    }

    /// Both DeviceCheck hosts to try, ordered by likely match. A DCDevice token
    /// validates against exactly one Apple environment — development for
    /// Xcode/TestFlight-internal builds, production for App Store builds — and the
    /// server cannot tell which from the token. So we ALWAYS try both hosts;
    /// `ENVIRONMENT` only chooses which to try first to save a round-trip in the
    /// common case. Correctness is order-independent. This removes the need to
    /// flip a `DEVICECHECK_ENV` flag when shipping.
    fn ordered_bases(env: &Env) -> Vec<&'static str> {
        let environment = env
            .var("ENVIRONMENT")
            .map(|v| v.to_string())
            .unwrap_or_else(|_| "development".to_string());

        if environment == "production" {
            vec![DEVICECHECK_HOST_PROD, DEVICECHECK_HOST_DEV]
        } else {
            vec![DEVICECHECK_HOST_DEV, DEVICECHECK_HOST_PROD]
        }
    }

    pub fn sign_jwt(&self) -> std::result::Result<String, AppError> {
        let claims = Claims::create(Duration::from_mins(10)).with_issuer(&self.team_id);

        let key_pair = ES256KeyPair::from_pem(&self.private_key)
            .map_err(|e| AppError::InternalError(format!("Failed to parse DeviceCheck key: {}", e)))?
            .with_key_id(&self.key_id);

        key_pair
            .sign(claims)
            .map_err(|e| AppError::InternalError(format!("Failed to sign DeviceCheck JWT: {}", e)))
    }

    fn request_body(&self, device_token: &str) -> Value {
        json!({
            "device_token": device_token,
            "transaction_id": Uuid::new_v4().to_string(),
            "timestamp": Utc::now().timestamp_millis(),
        })
    }

    async fn post(&self, base: &str, jwt: &str, path: &str, body: &Value) -> std::result::Result<Response, AppError> {
        let url = format!("{}{}", base, path);
        let headers = Headers::new();
        headers.set("Authorization", &format!("Bearer {}", jwt))?;
        headers.set("Content-Type", "application/json")?;

        let body_str = body.to_string();
        let request = Request::new_with_init(
            &url,
            RequestInit::new()
                .with_method(Method::Post)
                .with_headers(headers)
                .with_body(Some(worker::wasm_bindgen::JsValue::from_str(&body_str))),
        )?;

        Fetch::Request(request)
            .send()
            .await
            .map_err(AppError::from)
    }

    /// Confirm the DeviceCheck token is genuine by trying BOTH Apple environments.
    /// A token is valid for exactly one environment, so the wrong host returns a
    /// non-2xx while the right host returns 2xx. Success = any host returns 2xx.
    /// A forged/expired token gets a non-2xx from BOTH hosts => 400 (reject, no
    /// grant). If a host could not say (transport error, 429 throttle or a 5xx of
    /// Apple's own), the device is NOT at fault => 500 so the client retries, rather
    /// than a permanent 400 deny of a legitimate paying device.
    pub async fn validate_device(&self, jwt: &str, device_token: &str) -> std::result::Result<&'static str, AppError> {
        let mut saw_http_response = false;
        let mut saw_unavailable = false;
        let mut last_status = 0u16;

        for base in &self.bases {
            let body = self.request_body(device_token);
            let mut resp = match self.post(base, jwt, "/v1/validate_device_token", &body).await {
                Ok(resp) => resp,
                Err(e) => {
                    console_log!("DeviceCheck transport error on {}: {:?}", base, e);
                    saw_unavailable = true;
                    continue;
                }
            };

            let status = resp.status_code();
            if (200..300).contains(&status) {
                return Ok(base);
            }
            if is_apples_own_trouble(status) {
                console_log!("DeviceCheck unavailable ({}) on {}", status, base);
                saw_unavailable = true;
                continue;
            }

            saw_http_response = true;
            last_status = status;
            let detail = resp.text().await.unwrap_or_default();
            console_log!("DeviceCheck non-2xx on {}: {}", base, crate::redact::provider_error_summary(status, &detail));
        }

        validation_outcome(saw_http_response, saw_unavailable, last_status).map(|_| self.bases[0])
    }

    /// The device's two bits from the host that validated its token. Anything but a 2xx answer reads as unknown, so
    /// the registration goes on as if no bit were claimed.
    pub async fn read_bits(&self, host: &str, jwt: &str, device_token: &str) -> Option<crate::device_bits::BitState> {
        let body = self.request_body(device_token);
        let mut resp = match self.post(host, jwt, "/v1/query_two_bits", &body).await {
            Ok(resp) => resp,
            Err(e) => {
                console_log!("DeviceCheck bits could not be read on {}: {:?}", host, e);
                return None;
            }
        };
        let status = resp.status_code();
        let text = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            console_log!("DeviceCheck bits read non-2xx on {}: {}", host, crate::redact::provider_error_summary(status, &text));
            return None;
        }
        Some(crate::device_bits::parse_query(&text))
    }

    /// Writes the device's two bits and says whether Apple took them. A failure is logged.
    pub async fn write_bits(&self, host: &str, jwt: &str, device_token: &str, bits: (bool, bool)) -> bool {
        let mut body = self.request_body(device_token);
        body["bit0"] = json!(bits.0);
        body["bit1"] = json!(bits.1);
        match self.post(host, jwt, "/v1/update_two_bits", &body).await {
            Ok(mut resp) if !(200..300).contains(&resp.status_code()) => {
                let status = resp.status_code();
                let text = resp.text().await.unwrap_or_default();
                console_log!("DeviceCheck bits write non-2xx on {}: {}", host, crate::redact::provider_error_summary(status, &text));
                false
            }
            Ok(_) => true,
            Err(e) => {
                console_log!("DeviceCheck bits could not be written on {}: {:?}", host, e);
                false
            }
        }
    }
}

/// Whether an answer says something of Apple's server and nothing of the device.
pub fn is_apples_own_trouble(status: u16) -> bool {
    status == 429 || status >= 500
}

/// How a DeviceCheck round that found no 2xx ends. A token is valid on exactly one Apple host, so a throttled (429),
/// broken (5xx) or unreachable host may be the device's own: any such answer makes the failure retryable (500) rather than a permanent
/// 400, which only a round where every host answered with a rejection earns.
pub fn validation_outcome(saw_http_response: bool, saw_unavailable: bool, last_status: u16) -> std::result::Result<(), AppError> {
    if saw_unavailable || !saw_http_response {
        return Err(AppError::InternalError("device validation unavailable".to_string()));
    }
    Err(AppError::BadRequest(format!("device validation failed (last status {})", last_status)))
}
