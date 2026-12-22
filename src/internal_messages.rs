//! One structured answer from Claude for another Midgar service: the caller brings the prompt and the schema, mako the
//! key, the model, the price list and the ceilings. Nobody is charged credits for it.

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{json, Value};

/// The secret the Bug Board presents to `/internal/messages`. It can spend that share of the day's model money and
/// nothing else.
pub const BOARD_SECRET: &str = "BOARD_MODEL_SECRET";

pub const MODEL: &str = "claude-haiku-5-5";

const MAX_SYSTEM_CHARS: usize = 80_000;
const MAX_BLOCKS: usize = 8;
const MAX_TEXT_CHARS: usize = 200_000;
const MAX_TOKENS: u32 = 16_000;

/// The services that may ask and what each may spend in a UTC day, in millionths of a dollar.
const SHARES: [(&str, u64); 1] = [("bug-board", 500_000)];

#[derive(Debug, Deserialize)]
pub struct Ask {
    pub share: String,
    pub system: String,
    pub content: Vec<Value>,
    /// Kept as it was written, because Claude fills the fields in the schema's order and `Value` would sort them: a
    /// judgement has to come after what it is about.
    pub schema: Box<RawValue>,
    pub max_tokens: u32,
    pub effort: String,
}

/// What the named service may spend in a day, or none for a name nobody holds.
pub fn ceiling_of(share: &str) -> Option<u64> {
    SHARES.iter().find(|(name, _)| *name == share).map(|(_, ceiling)| *ceiling)
}

/// Says what is wrong with an ask before any money is spent on it.
pub fn check(ask: &Ask) -> Result<(), String> {
    if ceiling_of(&ask.share).is_none() {
        return Err("Unknown share".to_string());
    }
    if ask.system.trim().is_empty() || ask.system.chars().count() > MAX_SYSTEM_CHARS {
        return Err("system must be text of a sensible length".to_string());
    }
    if ask.content.is_empty() || ask.content.len() > MAX_BLOCKS || !ask.content.iter().all(is_block) {
        return Err("content must be text and pictures by https link".to_string());
    }
    if !ask.schema.get().starts_with('{') {
        return Err("schema must be a JSON Schema".to_string());
    }
    if ask.max_tokens == 0 || ask.max_tokens > MAX_TOKENS {
        return Err(format!("max_tokens must be 1 to {}", MAX_TOKENS));
    }
    if crate::chat_alias::reasoning_effort(&ask.effort).is_none() {
        return Err("effort must be low, medium or high".to_string());
    }
    Ok(())
}

fn is_block(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("text") => block["text"].as_str().is_some_and(|text| !text.is_empty() && text.chars().count() <= MAX_TEXT_CHARS),
        Some("image") => block["source"]["type"] == "url" && block["source"]["url"].as_str().is_some_and(|url| url.starts_with("https://")),
        _ => false,
    }
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'static str,
    max_tokens: u32,
    system: &'a str,
    messages: Value,
    output_config: OutputConfig<'a>,
}

#[derive(Serialize)]
struct OutputConfig<'a> {
    effort: &'a str,
    format: Format<'a>,
}

#[derive(Serialize)]
struct Format<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    schema: &'a RawValue,
}

/// The Messages API body. Thinking stays at the model's own default, adaptive, and the effort is always named.
pub fn body(ask: &Ask) -> Result<String, serde_json::Error> {
    serde_json::to_string(&Body {
        model: MODEL,
        max_tokens: ask.max_tokens,
        system: &ask.system,
        messages: json!([{ "role": "user", "content": ask.content }]),
        output_config: OutputConfig { effort: &ask.effort, format: Format { kind: "json_schema", schema: &ask.schema } },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The model declined, or ran out of room: asking the same again would end the same.
    Final,
    /// The answer is not the JSON it had to be; another try may do.
    Broken,
}

/// The JSON Claude answered with. Only a turn that ended by itself counts, so half an answer never passes for one.
pub fn output(reply: &Value) -> Result<Value, Failure> {
    match reply["stop_reason"].as_str() {
        Some("end_turn") => {}
        Some("refusal") | Some("max_tokens") => return Err(Failure::Final),
        _ => return Err(Failure::Broken),
    }
    let text: String = reply["content"].as_array().map(|blocks| blocks.iter().filter_map(|block| block["text"].as_str()).collect()).unwrap_or_default();
    serde_json::from_str::<Value>(&text).ok().filter(Value::is_object).ok_or(Failure::Broken)
}

/// The tokens a reply is billed for, whatever became of it.
pub fn tokens(reply: &Value) -> (u64, u64) {
    let count = |name: &str| reply["usage"][name].as_u64().unwrap_or(0);
    (count("input_tokens"), count("output_tokens"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask() -> Ask {
        serde_json::from_value(json!({
            "share": "bug-board",
            "system": "You help.",
            "content": [
                { "type": "image", "source": { "type": "url", "url": "https://api.midgarcorp.cc/v1/board/p/1" } },
                { "type": "text", "text": "It stops." },
            ],
            "schema": { "type": "object" },
            "max_tokens": 8000,
            "effort": "medium",
        }))
        .unwrap()
    }

    #[test]
    fn a_whole_ask_becomes_a_messages_body_with_its_effort_and_schema() {
        assert_eq!(check(&ask()), Ok(()));
        let body: Value = serde_json::from_str(&body(&ask()).unwrap()).unwrap();
        assert_eq!(body["model"], MODEL);
        assert_eq!(body["output_config"], json!({ "effort": "medium", "format": { "type": "json_schema", "schema": { "type": "object" } } }));
        assert_eq!(body["messages"][0]["content"][1]["text"], "It stops.");
        for forbidden in ["temperature", "tools", "tool_choice", "thinking"] {
            assert!(body.get(forbidden).is_none(), "{forbidden}");
        }
    }

    #[test]
    fn the_schema_reaches_the_model_in_the_order_it_was_written() {
        let schema = r#"{"type":"object","properties":{"title":{"type":"string"},"reply":{"type":"string"},"choices":{"type":"array"}}}"#;
        let ask: Ask = serde_json::from_str(&format!(
            r#"{{"share":"bug-board","system":"You help.","content":[{{"type":"text","text":"It stops."}}],"schema":{schema},"max_tokens":8000,"effort":"medium"}}"#
        ))
        .unwrap();
        assert_eq!(check(&ask), Ok(()));
        assert!(body(&ask).unwrap().contains(schema));
    }

    #[test]
    fn the_model_has_a_price() {
        assert_eq!(crate::handlers::chat::model_prices(MODEL), (0.10, 0.50));
    }

    #[test]
    fn what_cannot_be_asked_is_refused_before_it_costs_anything() {
        let wrong: [fn(&mut Ask); 9] = [
            |ask| ask.share = "someone".to_string(),
            |ask| ask.system = " ".to_string(),
            |ask| ask.content.clear(),
            |ask| ask.content = vec![json!({ "type": "text", "text": "" })],
            |ask| ask.content = vec![json!({ "type": "image", "source": { "type": "url", "url": "http://10.0.0.1/" } })],
            |ask| ask.content = vec![json!({ "type": "tool_result" })],
            |ask| ask.schema = RawValue::from_string("\"text\"".to_string()).unwrap(),
            |ask| ask.max_tokens = 0,
            |ask| ask.effort = "max".to_string(),
        ];
        for (index, spoil) in wrong.iter().enumerate() {
            let mut spoiled = ask();
            spoil(&mut spoiled);
            assert!(check(&spoiled).is_err(), "{index}");
        }
    }

    #[test]
    fn only_a_finished_json_object_is_an_answer() {
        let reply = |stop: &str, text: &str| json!({ "stop_reason": stop, "content": [{ "type": "thinking", "thinking": "" }, { "type": "text", "text": text }] });
        assert_eq!(output(&reply("end_turn", r#"{"title":"x"}"#)), Ok(json!({ "title": "x" })));
        assert_eq!(output(&reply("max_tokens", r#"{"title":"#)), Err(Failure::Final));
        assert_eq!(output(&reply("refusal", "")), Err(Failure::Final));
        assert_eq!(output(&reply("schema_enforcement_failed", r#"{"title":1}"#)), Err(Failure::Broken));
        assert_eq!(output(&reply("end_turn", "Sorry")), Err(Failure::Broken));
        assert_eq!(output(&reply("end_turn", "[]")), Err(Failure::Broken));
        assert_eq!(output(&json!({})), Err(Failure::Broken));
    }

    #[test]
    fn a_refused_answer_still_counts_its_tokens() {
        assert_eq!(tokens(&json!({ "stop_reason": "refusal", "usage": { "input_tokens": 900, "output_tokens": 12 } })), (900, 12));
        assert_eq!(tokens(&json!({})), (0, 0));
    }
}
