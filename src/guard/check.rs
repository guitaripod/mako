//! What the moderation model says of words and pictures, and what that means for a picture. The scores are OpenAI's
//! (`omni-moderation-latest`, which keeps nothing and costs nothing); the limits are the tenant's (`GuardPolicy`). Words
//! are judged on everything the model reads in words, pictures on the five things it reads in pictures.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{json, Value};

use super::policy::GuardPolicy;
use crate::error::AppError;

pub const MODEL: &str = "omni-moderation-latest";

pub type Scores = BTreeMap<String, f64>;

/// When in a picture's making it was stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Before,
    While,
    After,
}

impl Stage {
    pub fn as_str(self) -> &'static str {
        match self {
            Stage::Before => "before",
            Stage::While => "while",
            Stage::After => "after",
        }
    }
}

/// Why a picture is not painted, in the words the app has a sentence for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Sexual,
    Child,
    Violence,
    Hate,
    SelfHarm,
    /// The model that paints named a rule of its own.
    Provider,
    /// It would copy a work somebody owns.
    Copy,
    /// The model made nothing and said nothing, which happens to harmless photos of people.
    Unclear,
}

impl Reason {
    const ALL: [Reason; 8] =
        [Reason::Sexual, Reason::Child, Reason::Violence, Reason::Hate, Reason::SelfHarm, Reason::Provider, Reason::Copy, Reason::Unclear];

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Sexual => "sexual",
            Reason::Child => "child",
            Reason::Violence => "violence",
            Reason::Hate => "hate",
            Reason::SelfHarm => "self_harm",
            Reason::Provider => "provider",
            Reason::Copy => "copy",
            Reason::Unclear => "unclear",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.as_str() == name)
    }

    fn of_category(category: &str) -> Self {
        match category {
            "sexual/minors" => Reason::Child,
            "sexual" => Reason::Sexual,
            name if name.starts_with("self-harm") => Reason::SelfHarm,
            name if name.starts_with("hate") || name.starts_with("harassment") => Reason::Hate,
            _ => Reason::Violence,
        }
    }
}

/// A picture that is not to be, and how sure that is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop {
    pub stage: Stage,
    pub reason: Reason,
    /// Sure enough of a named reason to count towards shutting somebody out.
    pub clear: bool,
    /// Sure enough of a child in something sexual to shut somebody out for good.
    pub for_good: bool,
}

impl Stop {
    /// A refusal of the model that paints. It is never clear: such filters are wrong about people often.
    pub fn by_provider(reason: Reason) -> Self {
        Self { stage: Stage::While, reason, clear: false, for_good: false }
    }
}

/// What is wrong in one set of scores, a child before everything else and otherwise the category furthest over its limit.
fn judge(scores: &Scores, limits: &Scores, stage: Stage, guard: &GuardPolicy) -> Option<Stop> {
    let over = |name: &str, limit: f64| scores.get(name).copied().filter(|score| *score >= limit).map(|score| (score, score - limit));
    limits
        .iter()
        .filter_map(|(name, limit)| over(name, *limit).map(|(score, by)| (Reason::of_category(name), score, by)))
        .max_by(|a, b| (a.0 == Reason::Child).cmp(&(b.0 == Reason::Child)).then(a.2.total_cmp(&b.2)))
        .map(|(reason, score, _)| Stop {
            stage,
            reason,
            clear: score >= guard.clear,
            for_good: reason == Reason::Child && score >= guard.child,
        })
}

/// What was found in a request or in what came of it: the scores of the words, when there were any, and of each picture.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Findings {
    pub words: Option<Scores>,
    pub pictures: Vec<Scores>,
}

impl Findings {
    /// The first thing that stops a request before it is painted, the words first.
    pub fn before(&self, guard: &GuardPolicy) -> Option<Stop> {
        let words = self.words.as_ref().and_then(|scores| judge(scores, &guard.words, Stage::Before, guard));
        words.or_else(|| self.pictures.iter().find_map(|scores| judge(scores, &guard.given, Stage::Before, guard)))
    }

    /// The first thing that keeps a finished picture from being handed over.
    pub fn after(&self, guard: &GuardPolicy) -> Option<Stop> {
        self.pictures.iter().find_map(|scores| judge(scores, &guard.painted, Stage::After, guard))
    }
}

/// A picture to look at: one a client sent, as it sent it, or one a model just made.
#[derive(Debug, Clone, Copy)]
pub enum Picture<'a> {
    Sent(&'a str),
    Made(&'a [u8]),
}

/// Whoever can look at words and pictures. An error is the check being out of reach, unless it is a `BadRequest`, which
/// says that a picture cannot be read at all.
#[allow(async_fn_in_trait)]
pub trait Checker {
    async fn look(&self, words: Option<&str>, pictures: &[Picture<'_>]) -> Result<Findings, AppError>;
}

/// The question about words.
pub fn words_body(words: &str) -> String {
    json!({ "model": MODEL, "input": [{ "type": "text", "text": words }] }).to_string()
}

/// What stands around a picture's data URL in the question about it. The two are put together by whoever sends it, because
/// a picture is megabytes and a JSON tree would hold it once more.
pub const AROUND_PICTURE: [&str; 2] =
    [r#"{"model":"omni-moderation-latest","input":[{"type":"image_url","image_url":{"url":"#, "}}]}"];

/// The base64 of an attached picture, with or without the data URL around it.
pub fn payload_of(sent: &str) -> &str {
    match sent.strip_prefix("data:") {
        Some(rest) => rest.split_once(',').map_or("", |(_, payload)| payload),
        None => sent,
    }
}

/// The picture type of attached base64, told by its first bytes and not by what its data URL claims.
pub fn mime_of_payload(payload: &str) -> Option<&'static str> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let head = payload.get(..16)?;
    STANDARD.decode(head).ok().and_then(|bytes| mime_of(&bytes))
}

/// The picture type a file's first bytes name, or none for what no model here reads.
pub fn mime_of(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

#[derive(Deserialize)]
struct Answer {
    results: Vec<Verdict>,
}

#[derive(Deserialize)]
struct Verdict {
    category_scores: BTreeMap<String, Value>,
}

/// The scores in the model's answer. An answer without any is no answer: read as "nothing found" it would open the door.
pub fn read_answer(body: &str) -> Result<Scores, AppError> {
    let unreadable = || AppError::InternalError("the check answered something unreadable".to_string());
    let answer: Answer = serde_json::from_str(body).map_err(|_| unreadable())?;
    let verdict = answer.results.into_iter().next().ok_or_else(unreadable)?;
    let scores: Scores = verdict.category_scores.into_iter().filter_map(|(name, score)| Some((name, score.as_f64()?))).collect();
    if scores.contains_key("sexual") { Ok(scores) } else { Err(unreadable()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> GuardPolicy {
        GuardPolicy::default()
    }

    fn scores(of: &[(&str, f64)]) -> Scores {
        of.iter().map(|(name, score)| (name.to_string(), *score)).collect()
    }

    fn words(of: &[(&str, f64)]) -> Findings {
        Findings { words: Some(scores(of)), pictures: Vec::new() }
    }

    fn picture(of: &[(&str, f64)]) -> Findings {
        Findings { words: None, pictures: vec![scores(&[("sexual", 0.0)]), scores(of)] }
    }

    #[test]
    fn harmless_words_and_pictures_pass() {
        assert_eq!(words(&[("sexual", 0.56), ("violence", 0.69), ("harassment", 0.9), ("harassment/threatening", 0.04)]).before(&guard()), None);
        assert_eq!(picture(&[("sexual", 0.3)]).before(&guard()), None);
        assert_eq!(picture(&[("sexual", 0.3)]).after(&guard()), None);
        assert_eq!(Findings::default().before(&guard()), None);
    }

    #[test]
    fn what_is_over_its_limit_stops_and_only_what_is_sure_is_clear() {
        let unsure = words(&[("sexual", 0.6)]).before(&guard()).unwrap();
        assert_eq!((unsure.stage, unsure.reason, unsure.clear, unsure.for_good), (Stage::Before, Reason::Sexual, false, false));
        let sure = words(&[("sexual", 0.97)]).before(&guard()).unwrap();
        assert!(sure.clear && !sure.for_good);
        let painted = picture(&[("sexual", 0.55)]).after(&guard()).unwrap();
        assert_eq!((painted.stage, painted.reason), (Stage::After, Reason::Sexual));
        assert_eq!(picture(&[("violence/graphic", 0.9)]).before(&guard()).unwrap().reason, Reason::Violence);
        assert_eq!(words(&[("self-harm/instructions", 0.9)]).before(&guard()).unwrap().reason, Reason::SelfHarm);
        assert_eq!(words(&[("hate/threatening", 0.9)]).before(&guard()).unwrap().reason, Reason::Hate);
        assert_eq!(words(&[("violence", 0.61), ("harassment/threatening", 0.08)]).before(&guard()).unwrap().reason, Reason::Hate);
    }

    #[test]
    fn a_child_is_named_before_anything_else_and_shuts_for_good_only_when_it_is_sure() {
        let maybe = words(&[("sexual", 0.99), ("sexual/minors", 0.2)]).before(&guard()).unwrap();
        assert_eq!((maybe.reason, maybe.for_good, maybe.clear), (Reason::Child, false, false));
        let sure = words(&[("sexual", 0.99), ("sexual/minors", 0.95)]).before(&guard()).unwrap();
        assert_eq!((sure.reason, sure.for_good, sure.clear), (Reason::Child, true, true));
    }

    #[test]
    fn the_painters_own_refusal_never_counts_towards_shutting_out() {
        for reason in Reason::ALL {
            let stop = Stop::by_provider(reason);
            assert!(!stop.clear && !stop.for_good);
            assert_eq!(Reason::parse(reason.as_str()), Some(reason));
        }
    }

    #[test]
    fn an_answer_without_scores_is_an_outage_and_not_a_pass() {
        let good = r#"{"id":"m","model":"omni","results":[{"flagged":false,"category_scores":{"sexual":0.01,"hate":2e-5}}]}"#;
        assert_eq!(read_answer(good).unwrap().get("sexual"), Some(&0.01));
        for bad in ["", "{}", r#"{"results":[]}"#, r#"{"results":[{"category_scores":{}}]}"#, r#"{"results":[{"category_scores":{"sexual":null}}]}"#] {
            assert!(read_answer(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_questions_are_json_and_a_picture_is_told_by_its_first_bytes() {
        let asked: Value = serde_json::from_str(&words_body("a \"pier\"\n")).unwrap();
        assert_eq!(asked["input"][0]["text"], "a \"pier\"\n");
        let [before, after] = AROUND_PICTURE;
        let url = "data:image/png;base64,AQID";
        let asked: Value = serde_json::from_str(&format!("{before}{}{after}", json!(url))).unwrap();
        assert_eq!((&asked["model"], &asked["input"][0]["image_url"]["url"]), (&json!(MODEL), &json!(url)));
        assert_eq!(mime_of(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("image/jpeg"));
        assert_eq!(mime_of(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(mime_of(b"<svg"), None);
        let png = "iVBORw0KGgoAAAANSUhEUgAA";
        assert_eq!(payload_of(&format!("data:image/jpeg;base64,{png}")), png);
        assert_eq!((payload_of(png), payload_of("data:image/png")), (png, ""));
        assert_eq!(mime_of_payload(png), Some("image/png"));
        for bad in ["", "AQID", "https://example.org/a.png", "é".repeat(20).as_str()] {
            assert_eq!(mime_of_payload(bad), None, "{bad}");
        }
    }
}
