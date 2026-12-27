//! An answer that carries pictures as base64, read by the runtime instead of in here. A picture at 4K is 13 MB of text:
//! parsed and decoded in WebAssembly it took 390 ms of CPU a request where Cloudflare's plan allows 10 (measured
//! 2026-12-27). V8's own JSON parser and base64 decoder take the pictures out, and what is left is small enough for serde.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use js_sys::{Array, Function, JsString, Object, Reflect, Uint8Array, JSON};
use serde::de::DeserializeOwned;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

/// Shorter than any picture and longer than any other `data` an answer carries.
const LEAST_PICTURE: u32 = 512;
const MARK: &str = "lifted:";

/// The pictures of an answer, each standing in the rest of it as a mark.
#[derive(Default)]
pub struct Lifted {
    pictures: Vec<Uint8Array>,
}

impl Lifted {
    /// The answer without its pictures, and the pictures.
    pub async fn read<T: DeserializeOwned>(response: worker::Response) -> Result<(T, Self), String> {
        let raw: web_sys::Response = response.into();
        let answer = JsFuture::from(raw.json().map_err(said)?).await.map_err(said)?;
        let mut lifted = Self::default();
        lifted.lift(&answer).map_err(said)?;
        let rest = JSON::stringify(&answer).map_err(said)?;
        let rest = serde_json::from_str(&String::from(rest)).map_err(|e| e.to_string())?;
        Ok((rest, lifted))
    }

    fn lift(&mut self, value: &JsValue) -> Result<(), JsValue> {
        if !value.is_object() {
            return Ok(());
        }
        if let Some(list) = value.dyn_ref::<Array>() {
            return list.iter().try_for_each(|entry| self.lift(&entry));
        }
        for key in Object::keys(value.unchecked_ref::<Object>()).iter() {
            let entry = Reflect::get(value, &key)?;
            match entry.dyn_ref::<JsString>() {
                Some(text) if key == "data" && text.length() >= LEAST_PICTURE => {
                    Reflect::set(value, &key, &format!("{MARK}{}", self.pictures.len()).into())?;
                    self.pictures.push(decoded(text)?);
                }
                Some(_) => {}
                None => self.lift(&entry)?,
            }
        }
        Ok(())
    }

    /// The bytes `data` stands for: a picture that was taken out, or what its own base64 says.
    pub fn bytes(&self, data: &str) -> Option<Vec<u8>> {
        match data.strip_prefix(MARK) {
            Some(place) => self.pictures.get(place.parse::<usize>().ok()?).map(Uint8Array::to_vec),
            None => BASE64.decode(data).ok(),
        }
    }
}

fn decoded(base64: &JsString) -> Result<Uint8Array, JsValue> {
    let kind = Reflect::get(&js_sys::global(), &"Uint8Array".into())?;
    let decode: Function = Reflect::get(&kind, &"fromBase64".into())?.dyn_into()?;
    decode.call1(&kind, base64)?.dyn_into()
}

fn said(error: JsValue) -> String {
    format!("{error:?}")
}
