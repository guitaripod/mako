//! Every way a guarded tenant's picture ends without one, and what the app is told. The codes are read by every installed
//! app, added to and never renamed. `moderation_blocked`, `no_image` and `provider_unavailable` are the ones clients
//! have known from before the guard.

use chrono::{DateTime, SecondsFormat, Utc};
use worker::{Response, Result};

use super::check::{Reason, Stop};
use crate::error::AppError;
use crate::models::{ErrorDetail, ErrorResponse};

#[derive(Debug)]
pub enum Refusal {
    /// The picture is not to be. Nothing was counted.
    Stopped(Stop),
    /// This person is shut out, until then or until it is looked at.
    Closed { until: Option<i64>, reason: String },
    /// The day's money is spent.
    Full { until: i64 },
    /// This person asked for as many as they may for now.
    TooMany { until: i64 },
    /// Another picture of this person is being painted.
    AlreadyPainting,
    /// This very picture is being painted.
    StillPainting,
    /// The name belongs to another request.
    KeyReused,
    /// The picture was made and is gone again.
    Gone,
    ConsentNeeded { version: i64 },
    /// Apple was never asked about this device.
    DeviceUnknown,
    /// Too few pictures left.
    Short { balance: i32 },
    /// A wall that cannot be read is shut.
    Unavailable,
    /// The models are out of reach.
    PainterDown,
    Other(AppError),
}

impl From<AppError> for Refusal {
    fn from(error: AppError) -> Self {
        match error {
            AppError::PaymentRequired(_, balance) => Refusal::Short { balance: balance.unwrap_or(0) },
            AppError::BadRequest(_) | AppError::Unauthorized(_) | AppError::Forbidden(_) => Refusal::Other(error),
            _ => Refusal::Unavailable,
        }
    }
}

/// A moment as the wire writes it.
pub fn moment(at: i64) -> String {
    DateTime::<Utc>::from_timestamp(at, 0).unwrap_or_default().to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// A refusal's status, code, sentence and what else the app needs to explain it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    pub status: u16,
    pub error_type: &'static str,
    pub code: &'static str,
    pub message: String,
    pub reason: Option<String>,
    pub until: Option<i64>,
    pub balance: Option<i32>,
}

impl Refusal {
    pub fn told(&self) -> Told {
        let say = |status, error_type, code, message: &str| Told {
            status, error_type, code, message: message.to_string(), reason: None, until: None, balance: None,
        };
        match self {
            Refusal::Stopped(Stop { reason: Reason::Unclear, .. }) => Told {
                reason: Some(Reason::Unclear.as_str().to_string()),
                ..say(422, "generation_error", "no_image", "The model made no picture. Photos of people sometimes trip its filter. Nothing was counted.")
            },
            Refusal::Stopped(stop) => Told {
                reason: Some(stop.reason.as_str().to_string()),
                ..say(400, "moderation_error", "moderation_blocked", "This one isn't painted. Nothing was counted.")
            },
            Refusal::Closed { until, reason } => Told {
                reason: Some(reason.clone()),
                until: *until,
                ..say(403, "permission_denied", "cloud_closed", "Cloud pictures are closed for you. Everything else works as before.")
            },
            Refusal::Full { until } => Told {
                until: Some(*until),
                ..say(429, "rate_limit_exceeded", "cloud_full", "Cloud is full for today. Nothing was counted.")
            },
            Refusal::TooMany { until } => Told {
                until: Some(*until),
                ..say(429, "rate_limit_exceeded", "picture_limit", "That is as many as I can paint for one person for now. Nothing was counted.")
            },
            Refusal::AlreadyPainting => say(429, "rate_limit_exceeded", "already_painting", "Another picture of yours is being painted."),
            Refusal::StillPainting => say(409, "conflict", "still_painting", "This picture is still being painted."),
            Refusal::KeyReused => say(409, "conflict", "key_reused", "This Idempotency-Key belongs to another request."),
            Refusal::Gone => say(410, "not_found", "picture_gone", "This picture was made and is no longer kept here."),
            Refusal::ConsentNeeded { version } => {
                say(403, "permission_denied", "consent_needed", &format!("Consent version {version} is needed before anything is sent."))
            }
            Refusal::DeviceUnknown => say(403, "permission_denied", "device_unknown", "This device could not be told from any other."),
            Refusal::Short { balance } => Told {
                balance: Some(*balance),
                ..say(402, "insufficient_credits", "insufficient_credits", "There are too few pictures left.")
            },
            Refusal::Unavailable => {
                say(503, "service_unavailable", "guard_unavailable", "This picture could not be checked just now, so it isn't painted. Nothing was counted.")
            }
            Refusal::PainterDown => say(
                503,
                "service_unavailable",
                "provider_unavailable",
                "Image making is briefly unavailable on our side. You weren't charged - please try again in a little while.",
            ),
            Refusal::Other(error) => {
                let parts = error.parts();
                Told { status: parts.status, error_type: parts.error_type, code: parts.code, message: parts.message, reason: None, until: None, balance: parts.balance }
            }
        }
    }

    pub fn to_response(&self, now: i64) -> Result<Response> {
        let told = self.told();
        let detail = ErrorDetail {
            message: told.message,
            error_type: told.error_type.to_string(),
            param: None,
            code: Some(told.code.to_string()),
            balance: told.balance,
            reason: told.reason,
            until: told.until.map(moment),
        };
        let mut response = Response::from_json(&ErrorResponse { error: detail })?.with_status(told.status);
        let wait = match (self, told.until) {
            (_, Some(until)) if told.status == 429 => Some((until - now).max(1)),
            (Refusal::StillPainting | Refusal::AlreadyPainting, _) => Some(5),
            (Refusal::Unavailable | Refusal::PainterDown, _) => Some(30),
            _ => None,
        };
        if let Some(wait) = wait {
            response.headers_mut().set("Retry-After", &wait.to_string())?;
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guard::check::Stage;

    #[test]
    fn the_codes_apps_know_from_before_the_guard_stay_what_they_were() {
        let named = Refusal::Stopped(Stop { stage: Stage::After, reason: Reason::Sexual, clear: true, for_good: false }).told();
        assert_eq!((named.status, named.code, named.reason.as_deref()), (400, "moderation_blocked", Some("sexual")));
        let unclear = Refusal::Stopped(Stop::by_provider(Reason::Unclear)).told();
        assert_eq!((unclear.status, unclear.code), (422, "no_image"));
        assert_eq!((Refusal::PainterDown.told().status, Refusal::PainterDown.told().code), (503, "provider_unavailable"));
        assert_eq!((Refusal::Short { balance: 21 }.told().status, Refusal::Short { balance: 21 }.told().balance), (402, Some(21)));
    }

    #[test]
    fn a_fault_behind_a_wall_shuts_it_and_a_wrong_request_says_what_is_wrong() {
        assert_eq!(Refusal::from(AppError::InternalError("d1 is gone".into())).told().code, "guard_unavailable");
        assert_eq!(Refusal::from(AppError::WalletUnavailable).told().code, "guard_unavailable");
        assert_eq!(Refusal::from(AppError::BadRequest("too long".into())).told().message, "too long");
        assert_eq!(Refusal::from(AppError::PaymentRequired("x".into(), Some(7))).told().balance, Some(7));
    }

    #[test]
    fn an_end_is_told_as_a_moment() {
        assert_eq!(moment(1_798_502_400), "2026-12-29T00:00:00Z");
        assert_eq!(Refusal::Full { until: 5 }.told().until, Some(5));
        assert_eq!(Refusal::Closed { until: None, reason: "sexual".into() }.told().until, None);
    }
}
