//! What an app's image tiers can do, for clients that draw their controls from it (MidgarKit's `MediaCatalog`). A
//! control is listed only when a model behind the tier really does it, so nothing on a screen is without effect.

use serde_json::{json, Value};
use worker::{D1Database, Request, Response, Result, RouteContext};

use crate::auth;
use crate::edits::{self, EditPricing, Tier};
use crate::error::AppError;
use crate::providers::needs::{Needs, Resolution, SHAPES};

/// The most pictures one press makes.
const MOST_AT_ONCE: u8 = 4;
const REFERENCES: u8 = 4;

pub async fn list(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let db = ctx.env.d1("DB")?;
    let auth = match auth::authenticate_with_token(&req, &ctx.env, &db).await {
        Ok(auth) => auth,
        Err(e) => return e.to_response(),
    };
    let quotes_sizes = quotes_sizes(&req);
    match tiers(&db, &auth.app_id).await {
        Ok(tiers) => {
            let models: Vec<Value> = tiers.iter().map(|tier| described(tier, quotes_sizes)).collect();
            let mut response = Response::from_json(&json!({ "models": models }))?;
            response.headers_mut().set("Cache-Control", "private, max-age=3600")?;
            Ok(response)
        }
        Err(e) => e.to_response(),
    }
}

/// Whether the client says what a larger picture costs before it asks for one (`?sizes=1`). PixiePocket before 1.13 counts
/// a tier's price and the number of pictures only, so to it a 4K picture would look like one edit and take four.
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

fn described(tier: &Tier, quotes_sizes: bool) -> Value {
    let is_max = tier.name == edits::MAX;
    let can = |needs: Needs| !needs.links(&tier.chain).is_empty();
    let mut controls = vec![shape()];
    let has_sizes = quotes_sizes && can(Needs::default().at(Resolution::FourK));
    if has_sizes {
        controls.push(resolution());
    }
    controls.push(count(has_sizes));
    if can(Needs { cutout: true, ..Needs::default() }) {
        controls.push(background(has_sizes));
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

/// The sizes, each with how many times the tier's price it costs. 4K rules out what `Needs::check_size` refuses with it.
fn resolution() -> Value {
    let options = Resolution::ALL.map(|size| {
        let mut option = json!({ "value": size.name(), "price": size.times() });
        if size == Resolution::FourK {
            option["narrows"] = json!({ "count": [1], "background": ["auto"] });
        }
        option
    });
    json!({ "id": "resolution", "kind": "choice", "standard": Resolution::OneK.name(), "options": options })
}

/// An option that 4K cannot be had with, so choosing it settles on 2K, the largest that is left.
fn without_4k(mut option: Value, has_sizes: bool) -> Value {
    if has_sizes {
        option["narrows"] = json!({ "resolution": [Resolution::TwoK.name(), Resolution::OneK.name()] });
    }
    option
}

fn background(has_sizes: bool) -> Value {
    let cutout = without_4k(json!({ "value": "transparent" }), has_sizes);
    json!({ "id": "background", "kind": "choice", "standard": "auto", "options": [{ "value": "auto" }, cutout] })
}

fn count(has_sizes: bool) -> Value {
    let options: Vec<Value> = (1..=MOST_AT_ONCE)
        .map(|n| json!({ "value": n, "price": n }))
        .map(|option| if option["value"] == 1 { option } else { without_4k(option, has_sizes) })
        .collect();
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
        assert_eq!(controls_for("standard", standard, true), ["shape", "resolution", "count", "background", "region"]);
        assert!(!controls_for("standard", standard, false).contains(&"resolution".to_string()));
        assert!(!controls_for("max", r#"["gpt-image-2.6-sunburst:high","gemini-3-pro-image"]"#, true).contains(&"resolution".to_string()));
        let prices: Vec<i64> = resolution()["options"].as_array().unwrap().iter().map(|o| o["price"].as_i64().unwrap()).collect();
        assert_eq!(prices, [1, 2, 4]);
    }

    #[test]
    fn what_is_refused_with_4k_is_not_open_beside_it() {
        assert_eq!(resolution()["options"][2]["narrows"], json!({ "count": [1], "background": ["auto"] }));
        for (option, place) in [(count(true), 1), (count(true), 3), (background(true), 1)] {
            assert_eq!(option["options"][place]["narrows"], json!({ "resolution": ["2K", "1K"] }));
        }
        assert!(count(true)["options"][0].get("narrows").is_none());
        assert!(count(false)["options"][3].get("narrows").is_none());
        assert!(background(false)["options"][1].get("narrows").is_none());
    }

    #[test]
    fn a_shape_says_its_height_over_its_width() {
        let options = shape()["options"].as_array().unwrap().clone();
        let tall = options.iter().find(|o| o["value"] == "9:16").unwrap();
        assert!(tall["ratio"].as_f64().unwrap() > 1.7);
        assert!(options[0].get("ratio").is_none());
    }
}
