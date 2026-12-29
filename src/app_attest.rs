//! App Attest's fraud metric: how many keys one device has made for an app in the last 30 days, as Apple counts them. The
//! identity service keeps the receipt each attestation came with; Apple answers it with a newer one that carries the
//! number. A device that keeps deleting its account and starting over has a high one.

use crate::error::AppError;
use worker::{Env, Fetch, Headers, Method, Request, RequestInit};

const HOST: &str = "https://data.appattest.apple.com";
const DEVELOPMENT_HOST: &str = "https://data-development.appattest.apple.com";

/// The receipt's field with the number.
const METRIC: u8 = 17;

/// A device's receipt and the Apple environment that made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub base64: String,
    pub is_development: bool,
}

/// The number in a receipt: field 17, whose value is text. The field is a sequence of its number, a version and an octet
/// string, inside a signed envelope that Apple's own answer over TLS makes no use of checking.
pub fn metric_in(receipt: &[u8]) -> Option<u32> {
    let field = [0x02, 0x01, METRIC, 0x02, 0x01];
    memchr::memmem::find_iter(receipt, &field).find_map(|at| {
        let rest = receipt.get(at + field.len() + 1..)?;
        let [0x04, length, value @ ..] = rest else { return None };
        let digits: String = value.get(..usize::from(*length))?.iter().filter(|b| b.is_ascii_digit()).map(|b| char::from(*b)).collect();
        digits.parse().ok()
    })
}

/// Asks Apple for the number. None for every answer without one: a receipt asked about too soon, an outage, a refusal.
#[cfg(not(target_os = "windows"))]
pub async fn keys_lately(env: &Env, receipt: &Receipt) -> Option<u32> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    match ask(env, receipt).await {
        Ok(answer) => STANDARD.decode(answer.trim()).ok().as_deref().and_then(metric_in),
        Err(e) => {
            worker::console_log!("App Attest gave no number: {:?}", e);
            None
        }
    }
}

#[cfg(not(target_os = "windows"))]
async fn ask(env: &Env, receipt: &Receipt) -> Result<String, AppError> {
    let headers = Headers::new();
    headers.set("Authorization", &crate::device_check::DeviceCheckConfig::load(env)?.sign_jwt()?)?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_headers(headers).with_body(Some(receipt.base64.as_str().into()));
    let host = if receipt.is_development { DEVELOPMENT_HOST } else { HOST };
    let mut response = Fetch::Request(Request::new_with_init(&format!("{host}/v1/attestationData"), &init)?).send().await?;
    if response.status_code() != 200 {
        return Err(AppError::InternalError(format!("status {}", response.status_code())));
    }
    Ok(response.text().await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(number: u8, value: &[u8]) -> Vec<u8> {
        [&[0x30, 8 + value.len() as u8, 0x02, 0x01, number, 0x02, 0x01, 0x01, 0x04, value.len() as u8], value].concat()
    }

    #[test]
    fn the_number_is_read_out_of_its_field_and_no_other() {
        let receipt = [field(6, b"RECEIPT"), field(17, b"12"), field(19, b"2026-12-29T00:00:00Z")].concat();
        assert_eq!(metric_in(&receipt), Some(12));
        assert_eq!(metric_in(&[field(6, b"RECEIPT"), field(17, &[0x0C, 0x01, b'3'])].concat()), Some(3));
    }

    #[test]
    fn a_receipt_without_a_number_has_none() {
        assert_eq!(metric_in(&[field(6, b"ATTEST"), field(19, b"17")].concat()), None);
        assert_eq!(metric_in(&field(17, b"")), None);
        assert_eq!(metric_in(&[0x02, 0x01, 17, 0x02, 0x01, 0x01, 0x04, 9, b'4']), None);
        assert_eq!(metric_in(b""), None);
    }
}
