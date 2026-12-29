//! What an app's image tiers can do, for clients that draw their controls from it (MidgarKit's `MediaCatalog`). A
//! control is listed only when a model behind the tier really does it, so nothing on a screen is without effect.

use serde_json::{json, Value};
use worker::{D1Database, Request, Response, Result, RouteContext};

use crate::auth;
use crate::edits::{self, EditPricing, Tier};
use crate::error::AppError;
use crate::guard::people::person_of;
use crate::guard::policy::GuardPolicy;
use crate::providers::needs::{Needs, Resolution, SHAPES};
use crate::region::is_from_unserved;

/// The most pictures one press makes.
const MOST_AT_ONCE: u8 = 4;
const REFERENCES: u8 = 4;

/// The catalog. A guarded tenant's is empty for whoever its pictures are not made for: while it is closed, and in a country
/// where no model call is made. Its app then names neither the pictures nor the packs that hold them.
pub async fn list(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let db = ctx.env.d1("DB")?;
    let auth = match auth::authenticate_with_token(&req, &ctx.env, &db).await {
        Ok(auth) => auth,
        Err(e) => return e.to_response(),
    };
    let quotes_sizes = quotes_sizes(&req);
    let guard = match crate::guard::policy::load(&db, &auth.app_id).await {
        Ok(tenant) => tenant.map(|tenant| tenant.guard),
        Err(_) => return crate::guard::refusal::Refusal::Unavailable.to_response(chrono::Utc::now().timestamp()),
    };
    match tiers(&db, &auth.app_id).await {
        Ok(tiers) => {
            let is_shut = guard.as_ref().is_some_and(|guard| !guard.is_open_to(&person_of(&auth.account)) || is_from_unserved(&req));
            let offered = if is_shut { &[][..] } else { &tiers[..] };
            let models: Vec<Value> = offered.iter().map(|tier| guarded(described(tier, quotes_sizes), guard.as_ref())).collect();
            let mut response = Response::from_json(&json!({ "models": models }))?;
            response.headers_mut().set("Cache-Control", "private, max-age=3600")?;
            Ok(response)
        }
        Err(e) => e.to_response(),
    }
}

/// Whether the client says what a larger picture costs before it asks for one (`?sizes=1`). A PixiePocket
/// from before D84 (1.13.0 and older) counts a tier's price and the number of pictures only, so to it a 4K picture would
/// look like one edit and take four.
fn quotes_sizes(req: &Request) -> bool {
    req.url().is_ok_and(|url| url.query_pairs().any(|(name, value)| name == "sizes" && value == "1"))
}

/// The tiers an app sells, or none for one that prices by the model.
async fn tiers(db: &D1Database, app_id: &str) -> std::result::Result<Vec<Tier>, AppError> {
    if EditPricing::load(db, app_id).await?.is_none() {
        return Ok(Vec::new());
    }
    let mut tiers = Vec::new();
    for name in [edits::STANDARD, edits::MAX] {
        if let Ok(tier) = edits::load_tier(db, app_id, name).await {
            tiers.push(tier);
        }
    }
    Ok(tiers)
}

/// The median seconds from the ask to the picture in a guarded tenant's hands, both checks among them, as
/// `scripts/picture-times.mjs` measured on 2026-12-29. Max is what a single one took that day.
fn guarded_seconds(is_max: bool, size: Resolution) -> u32 {
    match size {
        _ if is_max => 48,
        Resolution::OneK => 11,
        Resolution::TwoK => 15,
        Resolution::FourK => 23,
    }
}

/// What a guarded tenant's tier is told beside the rest: how many pictures it reads, that nothing is shown before it has
/// been looked at, and how long each size takes.
fn guarded(mut model: Value, guard: Option<&GuardPolicy>) -> Value {
    if let Some(guard) = guard {
        model["references"] = json!(guard.inputs);
        model["sketches"] = json!(false);
        let is_max = model["id"] == edits::MAX;
        model["seconds"] = json!(guarded_seconds(is_max, Resolution::OneK));
        let sizes = model["controls"].as_array_mut().into_iter().flatten().filter(|control| control["id"] == "resolution");
        for option in sizes.filter_map(|control| control["options"].as_array_mut()).flatten() {
            if let Some(size) = Resolution::ALL.into_iter().find(|size| option["value"] == size.name()) {
                option["seconds"] = json!(guarded_seconds(is_max, size));
            }
        }
    }
    model
}

fn described(tier: &Tier, quotes_sizes: bool) -> Value {
    let is_max = tier.name == edits::MAX;
    let can = |needs: Needs| !needs.links(&tier.chain).is_empty();
    let mut controls = Vec::new();
    if quotes_sizes && can(Needs::default().at(Resolution::FourK)) {
        controls.push(resolution());
    }
    controls.extend([shape(), count()]);
    if can(Needs { cutout: true, ..Needs::default() }) {
        controls.push(json!({
            "id": "background", "kind": "choice", "standard": "auto",
            "options": [{ "value": "auto" }, { "value": "transparent" }],
        }));
    }
    if can(Needs { region: true, ..Needs::default() }) {
        controls.push(json!({ "id": "region", "kind": "region", "wire": "mask", "standard": false, "needs_reference": true }));
    }
    json!({
        "id": tier.name,
        "name": if is_max { "Max" } else { "Standard" },
        "makes": "picture",
        "price": tier.edits,
        "references": REFERENCES,
        "sketches": is_max,
        "seconds": if is_max { 38 } else { 6 },
        "controls": controls,
    })
}

fn shape() -> Value {
    let mut options = vec![json!({ "value": "auto" })];
    options.extend(SHAPES.iter().map(|(name, across, down)| json!({ "value": name, "ratio": *down as f64 / *across as f64 })));
    json!({ "id": "shape", "kind": "choice", "wire": "aspect_ratio", "standard": "auto", "main": true, "options": options })
}

/// The sizes, each with how many times the tier's price it costs. 4K rules out what `Needs::check_size` refuses with it,
/// and nothing rules out 4K, so it can always be chosen and what it cannot be had with steps back.
fn resolution() -> Value {
    let options = Resolution::ALL.map(|size| {
        let mut option = json!({ "value": size.name(), "price": size.times() });
        if size == Resolution::FourK {
            option["narrows"] = json!({ "count": [1], "background": ["auto"] });
        }
        option
    });
    json!({ "id": "resolution", "kind": "choice", "main": true, "standard": Resolution::OneK.name(), "options": options })
}

fn count() -> Value {
    let options: Vec<Value> = (1..=MOST_AT_ONCE).map(|n| json!({ "value": n, "price": n })).collect();
    json!({ "id": "count", "kind": "choice", "wire": "n", "standard": 1, "options": options })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edits::parse_chain;

    fn controls(name: &str, chain: &str) -> Vec<String> {
        controls_for(name, chain, false)
    }

    fn controls_for(name: &str, chain: &str, quotes_sizes: bool) -> Vec<String> {
        let tier = Tier { name: name.into(), edits: 1, chain: parse_chain(chain).unwrap(), free_chain: Vec::new() };
        let described = described(&tier, quotes_sizes);
        described["controls"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn a_tier_offers_only_what_a_model_behind_it_does() {
        assert_eq!(controls("standard", r#"["gemini-nano-banana-3","gpt-image-2:medium"]"#), ["shape", "count", "background", "region"]);
        assert_eq!(controls("standard", r#"["gemini-nano-banana-2.1"]"#), ["shape", "count"]);
        assert_eq!(controls("max", r#"["gpt-image-2:high"]"#), ["shape", "count", "region"]);
    }

    #[test]
    fn sizes_are_offered_only_to_who_says_what_they_cost_and_only_where_a_model_has_them() {
        let standard = r#"["gemini-nano-banana-3","gemini-nano-banana-2.1","gpt-image-2:medium"]"#;
        assert_eq!(controls_for("standard", standard, true), ["resolution", "shape", "count", "background", "region"]);
        assert!(!controls_for("standard", standard, false).contains(&"resolution".to_string()));
        assert!(!controls_for("max", r#"["gpt-image-2.6-sunburst:high","gemini-3-pro-image"]"#, true).contains(&"resolution".to_string()));
        let prices: Vec<i64> = resolution()["options"].as_array().unwrap().iter().map(|o| o["price"].as_i64().unwrap()).collect();
        assert_eq!(prices, [1, 2, 4]);
    }

    #[test]
    fn what_is_refused_with_4k_is_not_open_beside_it() {
        assert_eq!(resolution()["options"][2]["narrows"], json!({ "count": [1], "background": ["auto"] }));
        assert!(resolution()["options"][1].get("narrows").is_none());
        assert!(Needs::default().at(Resolution::FourK).check_size(1).is_ok());
    }

    #[test]
    fn behind_the_guard_nothing_is_shown_before_it_is_finished() {
        let tier = Tier { name: "max".into(), edits: 1, chain: parse_chain(r#"["gpt-image-2:high"]"#).unwrap(), free_chain: Vec::new() };
        assert_eq!(guarded(described(&tier, true), None)["sketches"], true);
        let behind = guarded(described(&tier, true), Some(&GuardPolicy::default()));
        assert_eq!((&behind["sketches"], &behind["references"]), (&json!(false), &json!(6)));
    }

    #[test]
    fn behind_the_guard_every_size_says_how_long_it_takes() {
        let chain = r#"["gemini-nano-banana-3","gpt-image-2:medium"]"#;
        let tier = Tier { name: "standard".into(), edits: 1, chain: parse_chain(chain).unwrap(), free_chain: Vec::new() };
        let seconds = |model: &Value| -> Vec<Value> {
            model["controls"][0]["options"].as_array().unwrap().iter().map(|option| option["seconds"].clone()).collect()
        };
        assert_eq!(seconds(&guarded(described(&tier, true), Some(&GuardPolicy::default()))), [json!(11), json!(15), json!(23)]);
        assert_eq!(seconds(&guarded(described(&tier, true), None)), [Value::Null, Value::Null, Value::Null]);
    }

    #[test]
    fn a_shape_says_its_height_over_its_width() {
        let options = shape()["options"].as_array().unwrap().clone();
        let tall = options.iter().find(|o| o["value"] == "9:16").unwrap();
        assert!(tall["ratio"].as_f64().unwrap() > 1.7);
        assert!(options[0].get("ratio").is_none());
    }
}
