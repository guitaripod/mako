//! Image work that is watched while it happens. A client that sends `Accept: text/event-stream` to
//! `/v1/images/generations` or `/v1/images/edits` gets server-sent events: `started`, a sketch whenever the provider has
//! one, and last `completed` with the very answer a client that does not watch gets, or `error` with its status and
//! body. The work runs beside the answer rather than under it, so a phone that goes to sleep in the middle still finds
//! its picture kept, its edit counted and its lock let go of, as far as Cloudflare lets a request outlive its reader.

use futures::channel::mpsc::{unbounded, UnboundedSender};
use futures::future::{select, Either};
use futures::StreamExt;
use serde_json::{json, Value};
use std::time::Duration;
use wasm_bindgen_futures::JsFuture;
use worker::{ByteStream, Context, Delay, Env, Method, Request, RequestInit, Response, Result};

use crate::error::AppError;
use crate::handlers::images_v2;

/// How long a stream may be silent before a comment says it is still there, well inside what phones and proxies allow.
const HEARTBEAT: Duration = Duration::from_secs(12);

/// More than this in one event is no picture.
const MAX_EVENT_BYTES: usize = 40 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Generation,
    Edit,
}

/// The work a request asks to watch, or None for every other request.
pub fn work(method: &Method, path: &str, accept: Option<&str>) -> Option<Work> {
    let watches = accept.is_some_and(|value| value.to_ascii_lowercase().contains("text/event-stream"));
    if !watches || *method != Method::Post {
        return None;
    }
    match path {
        "/v1/images/generations" => Some(Work::Generation),
        "/v1/images/edits" => Some(Work::Edit),
        _ => None,
    }
}

pub fn requested(req: &Request) -> Option<Work> {
    let accept = req.headers().get("Accept").ok().flatten();
    work(&req.method(), &req.path(), accept.as_deref())
}

/// Where the news of one picture goes. A reader who has left is no reason to stop, so nothing sent here can fail.
#[derive(Clone)]
pub struct Watcher {
    out: UnboundedSender<Result<Vec<u8>>>,
}

impl Watcher {
    fn send(&self, bytes: Vec<u8>) {
        let _ = self.out.unbounded_send(Ok(bytes));
    }

    /// Passes a provider's own event on as it came: a sketch is a megabyte, and reading it here would cost more of the
    /// Worker's time than everything else in the request.
    pub fn forward(&self, event: Vec<u8>) {
        self.send(event);
    }

    /// One sketch, already base64, as the event OpenAI sends for one.
    pub fn sketch(&self, base64: &str, index: usize) {
        let mut event = Vec::with_capacity(base64.len() + 80);
        event.extend_from_slice(b"event: sketch\ndata: {\"partial_image_index\":");
        event.extend_from_slice(index.to_string().as_bytes());
        event.extend_from_slice(b",\"b64_json\":\"");
        event.extend_from_slice(base64.as_bytes());
        event.extend_from_slice(b"\"}\n\n");
        self.send(event);
    }

    fn say(&self, name: &str, data: &str) {
        self.send(format!("event: {}\ndata: {}\n\n", name, data).into_bytes());
    }
}

/// Takes the whole request in. Cloudflare lets nobody read a request once it is answered, and a watched one is answered
/// before the work begins. The body stays outside the Worker's own memory until the work asks for it.
async fn taken_in(req: Request) -> Result<Request> {
    let body = JsFuture::from(req.inner().array_buffer()?).await?;
    let mut init = RequestInit::new();
    init.with_method(req.method()).with_headers(req.headers().clone()).with_body(Some(body));
    Request::new_with_init(req.url()?.as_str(), &init)
}

/// Starts the work and answers at once with the stream of what happens in it.
pub async fn serve(req: Request, env: Env, ctx: &Context, work: Work) -> Result<Response> {
    let req = match taken_in(req).await {
        Ok(req) => req,
        Err(e) => return AppError::BadRequest(format!("Invalid request body: {}", e)).to_response(),
    };
    let (out, news) = unbounded::<Result<Vec<u8>>>();
    let watcher = Watcher { out };
    ctx.wait_until(run(req, env, watcher, work));
    let mut response = Response::from_stream(news)?;
    let headers = response.headers_mut();
    headers.set("Content-Type", "text/event-stream; charset=utf-8")?;
    headers.set("Cache-Control", "no-cache, no-transform")?;
    headers.set("X-Accel-Buffering", "no")?;
    Ok(response)
}

async fn run(req: Request, env: Env, watcher: Watcher, work: Work) {
    watcher.say("started", "{}");
    let mut job = Box::pin(async {
        match work {
            Work::Generation => images_v2::generate(req, env, Some(&watcher)).await,
            Work::Edit => images_v2::edit(req, env, Some(&watcher)).await,
        }
    });
    let answer = loop {
        match select(job, Box::pin(Delay::from(HEARTBEAT))).await {
            Either::Left((answer, _)) => break answer,
            Either::Right((_, still)) => {
                watcher.send(b": working\n\n".to_vec());
                job = still;
            }
        }
    };
    match answer {
        Ok(mut response) => {
            let status = response.status_code();
            let body = response.text().await.unwrap_or_default();
            let (name, data) = last_event(status, body);
            watcher.say(name, &data);
        }
        Err(e) => {
            worker::console_error!("watched image request failed: {:?}", e);
            let (name, data) = last_event(500, String::new());
            watcher.say(name, &data);
        }
    }
}

/// The event an answer ends a stream with. An error's body keeps its own shape and gains the status it would have been
/// answered with; one that is no JSON object becomes the message of one.
fn last_event(status: u16, body: String) -> (&'static str, String) {
    if status < 400 {
        return ("completed", body.replace(['\n', '\r'], ""));
    }
    let mut object = match serde_json::from_str::<Value>(&body) {
        Ok(Value::Object(object)) => object,
        _ => {
            let message = if body.is_empty() { "The request failed".to_string() } else { body };
            json!({ "error": { "message": message } }).as_object().cloned().unwrap_or_default()
        }
    };
    object.insert("status".to_string(), json!(status));
    ("error", Value::Object(object).to_string())
}

/// Cuts a provider's stream into its events, blank line and all.
#[derive(Default)]
pub struct Events {
    held: Vec<u8>,
    seen: usize,
}

impl Events {
    /// Takes the next piece in and gives the events it completed.
    pub fn read(&mut self, piece: &[u8]) -> Vec<Vec<u8>> {
        self.held.extend_from_slice(piece);
        let mut events = Vec::new();
        while let Some(end) = self.end_of_event() {
            let rest = self.held.split_off(end);
            events.push(std::mem::replace(&mut self.held, rest));
            self.seen = 0;
        }
        events
    }

    fn is_overfull(&self) -> bool {
        self.held.len() > MAX_EVENT_BYTES
    }

    /// Where the first whole event ends. What was looked through before is not looked through again.
    fn end_of_event(&mut self) -> Option<usize> {
        let mut at = self.seen;
        while let Some(found) = memchr::memchr(b'\n', &self.held[at..]) {
            let newline = at + found;
            match self.held.get(newline + 1) {
                Some(b'\n') => return Some(newline + 2),
                Some(b'\r') if self.held.get(newline + 2) == Some(&b'\n') => return Some(newline + 3),
                Some(b'\r') if newline + 2 == self.held.len() => {
                    self.seen = newline;
                    return None;
                }
                None => {
                    self.seen = newline;
                    return None;
                }
                Some(_) => at = newline + 1,
            }
        }
        self.seen = self.held.len();
        None
    }
}

/// The name of an event and what it carries, which is one line for every provider mako reads.
pub fn parts(event: &[u8]) -> (&str, &[u8]) {
    let mut name = "";
    let mut data: &[u8] = &[];
    let mut rest = event;
    while !rest.is_empty() {
        let end = memchr::memchr(b'\n', rest).unwrap_or(rest.len());
        let line = rest[..end].strip_suffix(b"\r").unwrap_or(&rest[..end]);
        if let Some(value) = line.strip_prefix(b"event:") {
            name = std::str::from_utf8(value).unwrap_or("").trim();
        } else if let Some(value) = line.strip_prefix(b"data:") {
            data = value.strip_prefix(b" ").unwrap_or(value);
        }
        rest = rest.get(end + 1..).unwrap_or(&[]);
    }
    (name, data)
}

/// Reads a provider's stream to its end, handing each event to `take` as it completes, until `take` says it has the last.
pub async fn read_events(mut stream: ByteStream, mut take: impl FnMut(Vec<u8>) -> bool) -> std::result::Result<(), String> {
    let mut events = Events::default();
    while let Some(piece) = stream.next().await {
        let piece = piece.map_err(|e| format!("the stream broke: {:?}", e))?;
        for event in events.read(&piece) {
            if take(event) {
                return Ok(());
            }
        }
        if events.is_overfull() {
            return Err("an event was too large".to_string());
        }
    }
    for event in events.read(b"\n\n") {
        if take(event) {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_post_that_accepts_events_is_watched() {
        let events = Some("text/event-stream");
        assert_eq!(work(&Method::Post, "/v1/images/generations", events), Some(Work::Generation));
        assert_eq!(work(&Method::Post, "/v1/images/edits", Some("application/json, Text/Event-Stream")), Some(Work::Edit));
        assert_eq!(work(&Method::Post, "/v1/images/edits", Some("application/json")), None);
        assert_eq!(work(&Method::Post, "/v1/images/edits", None), None);
        assert_eq!(work(&Method::Get, "/v1/images/generations", events), None);
        assert_eq!(work(&Method::Post, "/v1/run/chat.completion", events), None);
    }

    #[test]
    fn a_stream_reads_the_same_wherever_it_is_cut() {
        let said = b": hi\n\nevent: a\ndata: {\"x\":1}\n\nevent: b\r\ndata: 2\r\n\r\ndata: 3\n\n";
        for size in 1..said.len() {
            let mut events = Events::default();
            let mut found = Vec::new();
            for piece in said.chunks(size) {
                found.extend(events.read(piece));
            }
            assert_eq!(found.len(), 4, "pieces of {size}");
            assert_eq!(found.concat(), said);
            assert_eq!(parts(&found[1]), ("a", &b"{\"x\":1}"[..]));
            assert_eq!(parts(&found[2]), ("b", &b"2"[..]));
            assert_eq!(parts(&found[3]), ("", &b"3"[..]));
        }
    }

    #[test]
    fn an_answer_ends_the_stream_as_what_it_was() {
        assert_eq!(last_event(200, "{\"created\":1}".into()), ("completed", "{\"created\":1}".to_string()));
        let (name, data) = last_event(402, r#"{"error":{"code":"insufficient_credits"}}"#.into());
        let data: Value = serde_json::from_str(&data).unwrap();
        assert_eq!((name, data["status"].as_u64()), ("error", Some(402)));
        assert_eq!(data["error"]["code"], "insufficient_credits");
        let (_, plain) = last_event(429, "Another request is already in progress".into());
        let plain: Value = serde_json::from_str(&plain).unwrap();
        assert_eq!(plain["error"]["message"], "Another request is already in progress");
        assert_eq!(plain["status"], 429);
    }
}
