//! What an app's image tiers can do, for clients that draw their controls from it (MidgarKit's `MediaCatalog`). A
//! control is listed only when a model behind the tier really does it, so nothing on a screen is without effect.

use serde_json::{json, Value};
use worker::{D1Database, Request, Response, Result, RouteContext};

use crate::auth;
use crate::edits::{self, EditPricing, Tier};
use crate::error::AppError;
use crate::providers::needs::{Needs, SHAPES};

/// The most pictures one press makes.
const MOST_AT_ONCE: u8 = 4;
const REFERENCES: u8 = 4;

pub async fn list(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let db = ctx.env.d1("DB")?;
    let auth = match auth::authenticate_with_token(&req, &ctx.env, &db).await {
        Ok(auth) => auth,
        Err(e) => return e.to_response(),
    };
    match tiers(&db, &auth.app_id).await {
        Ok(tiers) => {
            let mut response = Response::from_json(&json!({ "models": tiers.iter().map(described).collect::<Vec<_>>() }))?;
            response.headers_mut().set("Cache-Control", "private, max-age=3600")?;
            Ok(response)
        }
        Err(e) => e.to_response(),
    }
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

fn described(tier: &Tier) -> Value {
    let is_max = tier.name == edits::MAX;
    let can = |needs: Needs| !needs.links(&tier.chain).is_empty();
    let mut controls = vec![shape(), count()];
    if can(Needs { cutout: true, region: false }) {
        controls.push(json!({
            "id": "background", "kind": "choice", "standard": "auto",
            "options": [{ "value": "auto" }, { "value": "transparent" }],
        }));
    }
    if can(Needs { cutout: false, region: true }) {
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

fn count() -> Value {
    let options: Vec<Value> = (1..=MOST_AT_ONCE).map(|n| json!({ "value": n, "price": n })).collect();
    json!({ "id": "count", "kind": "choice", "wire": "n", "standard": 1, "options": options })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edits::parse_chain;

    fn controls(name: &str, chain: &str) -> Vec<String> {
        let tier = Tier { name: name.into(), edits: 1, chain: parse_chain(chain).unwrap(), free_chain: Vec::new() };
        let described = described(&tier);
        described["controls"].as_array().unwrap().iter().map(|c| c["id"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn a_tier_offers_only_what_a_model_behind_it_does() {
        assert_eq!(controls("standard", r#"["gemini-nano-banana-3","gpt-image-2:medium"]"#), ["shape", "count", "background", "region"]);
        assert_eq!(controls("standard", r#"["gemini-nano-banana-2.1"]"#), ["shape", "count"]);
        assert_eq!(controls("max", r#"["gpt-image-2:high"]"#), ["shape", "count", "region"]);
    }

    #[test]
    fn a_shape_says_its_height_over_its_width() {
        let options = shape()["options"].as_array().unwrap().clone();
        let tall = options.iter().find(|o| o["value"] == "9:16").unwrap();
        assert!(tall["ratio"].as_f64().unwrap() > 1.7);
        assert!(options[0].get("ratio").is_none());
    }
}
