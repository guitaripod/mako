//! An answer that carries pictures as base64, read by the runtime instead of in here. A picture at 4K is 13 MB of text:
//! parsed and decoded in WebAssembly it took 390 ms of CPU a request where Cloudflare's plan allows 10 (measured
//! 2026-12-27), and V8's own JSON parser still took it 150 to 320 (2026-12-29). So nobody parses the picture: the answer
//! stays the bytes it came as, the runtime finds the ends of its strings, the picture's own go straight to its base64
//! decoder, and what is left is small enough for serde.

use std::ops::Range;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use js_sys::{Function, JsString, Reflect, Uint8Array};
use serde::de::DeserializeOwned;
use wasm_bindgen::prelude::*;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

/// Shorter than any picture and longer than any other `data` an answer carries.
const LEAST_PICTURE: usize = 512;
const MARK: &str = "lifted:";

/// The model's own notes to itself, as long as a picture and read by nobody here.
const SEALS: [&str; 2] = ["thoughtSignature", "signature"];
const LONGEST_KEY: usize = 24;

#[wasm_bindgen]
extern "C" {
    type Searchable;
    #[wasm_bindgen(method, js_name = indexOf)]
    fn index_of(this: &Searchable, byte: u8, from: u32) -> i32;

    type Latin;
    #[wasm_bindgen(constructor, catch, js_class = "TextDecoder")]
    fn new(label: &str) -> Result<Latin, JsValue>;
    #[wasm_bindgen(method, catch)]
    fn decode(this: &Latin, bytes: &Uint8Array) -> Result<JsString, JsValue>;
}

/// The bytes of an answer, wherever they are.
trait Bytes {
    fn find(&self, byte: u8, from: usize) -> Option<usize>;
    fn read(&self, range: Range<usize>) -> Vec<u8>;
    fn length(&self) -> usize;
}

impl Bytes for Uint8Array {
    fn find(&self, byte: u8, from: usize) -> Option<usize> {
        usize::try_from(self.unchecked_ref::<Searchable>().index_of(byte, from as u32)).ok()
    }

    fn read(&self, range: Range<usize>) -> Vec<u8> {
        self.subarray(range.start as u32, range.end as u32).to_vec()
    }

    fn length(&self) -> usize {
        Uint8Array::length(self) as usize
    }
}

/// Where the closing quote of the string is that starts at `from`: the first that no backslash takes the meaning of.
fn closing(answer: &impl Bytes, from: usize) -> Option<usize> {
    let mut looked = from;
    loop {
        let quote = answer.find(b'"', looked)?;
        let slashes = (from..quote).rev().take_while(|at| answer.read(*at..at + 1) == [b'\\']).count();
        if slashes % 2 == 0 {
            return Some(quote);
        }
        looked = quote + 1;
    }
}

/// An answer without its long strings: what is left of it as JSON, and where its pictures' base64 stands.
fn taken_apart(answer: &impl Bytes) -> (Vec<u8>, Vec<Range<usize>>) {
    let (mut rest, mut pictures) = (Vec::new(), Vec::new());
    let (mut copied, mut at, mut last) = (0, 0, Vec::new());
    while let Some(opening) = answer.find(b'"', at) {
        let start = opening + 1;
        let Some(end) = closing(answer, start) else { break };
        at = end + 1;
        if end - start < LEAST_PICTURE {
            last = if end - start <= LONGEST_KEY { answer.read(start..end) } else { Vec::new() };
            continue;
        }
        let is_picture = last == b"data";
        if is_picture || SEALS.iter().any(|seal| last == seal.as_bytes()) {
            rest.extend(answer.read(copied..start));
            if is_picture {
                rest.extend(format!("{MARK}{}", pictures.len()).into_bytes());
                pictures.push(start..end);
            }
            copied = end;
        }
        last = Vec::new();
    }
    rest.extend(answer.read(copied..answer.length()));
    (rest, pictures)
}

/// The pictures of an answer, each standing in the rest of it as a mark.
#[derive(Default)]
pub struct Lifted {
    pictures: Vec<Uint8Array>,
}

impl Lifted {
    /// The answer without its pictures, and the pictures.
    pub async fn read<T: DeserializeOwned>(response: worker::Response) -> Result<(T, Self), String> {
        let raw: web_sys::Response = response.into();
        let answer = Uint8Array::new(&JsFuture::from(raw.array_buffer().map_err(said)?).await.map_err(said)?);
        let (rest, pictures) = taken_apart(&answer);
        let rest = serde_json::from_slice(&rest).map_err(|e| e.to_string())?;
        let pictures = pictures.into_iter().map(|picture| decoded(&answer, picture)).collect::<Result<_, _>>().map_err(said)?;
        Ok((rest, Self { pictures }))
    }

    /// The bytes `data` stands for: a picture that was taken out, or what its own base64 says.
    pub fn bytes(&self, data: &str) -> Option<Vec<u8>> {
        match data.strip_prefix(MARK) {
            Some(place) => self.pictures.get(place.parse::<usize>().ok()?).map(Uint8Array::to_vec),
            None => BASE64.decode(data).ok(),
        }
    }
}

/// The picture whose base64 stands at `range`. JSON may write a sign of it as an escape, which its parser then undoes.
fn decoded(answer: &Uint8Array, range: Range<usize>) -> Result<Uint8Array, JsValue> {
    let is_escaped = answer.find(b'\\', range.start).is_some_and(|slash| slash < range.end);
    let text = Latin::new("latin1")?.decode(&answer.subarray(range.start as u32, range.end as u32))?;
    let text = if is_escaped { js_sys::JSON::parse(&format!("\"{}\"", String::from(text)))?.dyn_into()? } else { text };
    let kind = Reflect::get(&js_sys::global(), &"Uint8Array".into())?;
    let decode: Function = Reflect::get(&kind, &"fromBase64".into())?.dyn_into()?;
    decode.call1(&kind, &text)?.dyn_into()
}

fn said(error: JsValue) -> String {
    format!("{error:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Bytes for &[u8] {
        fn find(&self, byte: u8, from: usize) -> Option<usize> {
            self.iter().skip(from).position(|one| *one == byte).map(|at| at + from)
        }

        fn read(&self, range: Range<usize>) -> Vec<u8> {
            self[range].to_vec()
        }

        fn length(&self) -> usize {
            self.len()
        }
    }

    fn apart(answer: &str) -> (serde_json::Value, Vec<String>) {
        let bytes = answer.as_bytes();
        let (rest, pictures) = taken_apart(&bytes);
        (serde_json::from_slice(&rest).unwrap(), pictures.into_iter().map(|range| answer[range].to_string()).collect())
    }

    #[test]
    fn pictures_come_out_whole_and_leave_a_mark() {
        let (one, two) = ("A".repeat(600), "B".repeat(900));
        let answer = format!(
            "{{ \"parts\": [ {{\"text\": \"a \\\"data\\\" \\\\\"}},\n {{\"inlineData\": {{\"mimeType\": \"image/png\", \"data\" : \"{one}\"}}}}, {{\"data\":\"{two}\"}} ], \"end\": \"STOP\" }}"
        );
        let (rest, pictures) = apart(&answer);
        assert_eq!(pictures, [one, two]);
        assert_eq!(rest["parts"][0]["text"], "a \"data\" \\");
        assert_eq!(rest["parts"][1]["inlineData"]["data"], "lifted:0");
        assert_eq!((&rest["parts"][2]["data"], &rest["end"]), (&"lifted:1".into(), &"STOP".into()));
    }

    #[test]
    fn a_seal_is_dropped_and_every_other_long_string_stays() {
        let long = "x".repeat(700);
        let answer = format!("{{\"thoughtSignature\":\"{long}\",\"text\":\"{long}\",\"data\":\"short\"}}");
        let (rest, pictures) = apart(&answer);
        assert!(pictures.is_empty());
        assert_eq!((&rest["thoughtSignature"], &rest["text"], &rest["data"]), (&"".into(), &long.as_str().into(), &"short".into()));
    }

    #[test]
    fn an_answer_that_breaks_off_is_left_as_it_is() {
        let broken = format!("{{\"data\":\"{}", "A".repeat(600));
        let (rest, pictures) = taken_apart(&broken.as_bytes());
        assert_eq!((rest, pictures.len()), (broken.into_bytes(), 0));
    }
}
