//! What a request asks for that only some image models can do, and the shapes every model is asked for in its own words.

use serde::{Deserialize, Serialize};

use crate::edits::ChainLink;
use crate::error::AppError;

/// The shapes a client may ask for, width to height. Every model behind a tier can make each of them.
pub const SHAPES: [(&str, u32, u32); 9] = [
    ("1:1", 1, 1),
    ("4:5", 4, 5),
    ("3:4", 3, 4),
    ("2:3", 2, 3),
    ("9:16", 9, 16),
    ("5:4", 5, 4),
    ("4:3", 4, 3),
    ("3:2", 3, 2),
    ("16:9", 16, 9),
];

/// The shape a client named, or None for `auto` and for no word at all, which leave it to the model.
pub fn shape(requested: Option<&str>) -> Option<(&'static str, u32, u32)> {
    let requested = requested?;
    SHAPES.into_iter().find(|(name, _, _)| *name == requested)
}

/// Refuses a shape no model makes before anything is paid for, rather than selling a picture of another one.
pub fn check_shape(requested: Option<&str>) -> Result<(), AppError> {
    if matches!(requested, None | Some("auto")) || shape(requested).is_some() {
        return Ok(());
    }
    let known = SHAPES.map(|(name, _, _)| name).join(", ");
    Err(AppError::BadRequest(format!("aspect_ratio must be auto or one of {known}")))
}

/// How large a picture is asked for. A larger one costs more edits, following what it costs to make: Google asks 1.5 times
/// the price of 1K for 2K and 3.4 times for 4K (Midgar D84).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Resolution {
    #[default]
    #[serde(rename = "1K")]
    OneK,
    #[serde(rename = "2K")]
    TwoK,
    #[serde(rename = "4K")]
    FourK,
}

impl Resolution {
    pub const ALL: [Resolution; 3] = [Resolution::OneK, Resolution::TwoK, Resolution::FourK];

    /// The size a client named, 1K for no word at all, and a refusal for one nobody makes, before anything is paid for.
    pub fn requested(name: Option<&str>) -> Result<Self, AppError> {
        let Some(name) = name else { return Ok(Self::OneK) };
        Self::ALL
            .into_iter()
            .find(|size| size.name() == name)
            .ok_or_else(|| AppError::BadRequest("resolution must be one of 1K, 2K, 4K".to_string()))
    }

    pub fn name(self) -> &'static str {
        match self {
            Resolution::OneK => "1K",
            Resolution::TwoK => "2K",
            Resolution::FourK => "4K",
        }
    }

    /// How many times its tier's price a picture of this size costs.
    pub fn times(self) -> u32 {
        match self {
            Resolution::OneK => 1,
            Resolution::TwoK => 2,
            Resolution::FourK => 4,
        }
    }

    /// Every model makes 1K and none has to be told to.
    pub fn is_larger(self) -> bool {
        self != Resolution::OneK
    }
}

/// The sides of a picture of this shape with no more than `most` pixels and no side over `longest`, in multiples of 16.
pub fn sides(across: u32, down: u32, most: u32, longest: u32) -> (u32, u32) {
    let ratio = across as f64 / down as f64;
    let wide = (most as f64 * ratio).sqrt().min(longest as f64).min(longest as f64 * ratio);
    let snap = |side: f64| ((side / 16.0).floor() as u32).max(1) * 16;
    (snap(wide), snap(wide / ratio))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Needs {
    /// The picture is to have no background.
    pub cutout: bool,
    /// Only a painted part of the picture may change.
    pub region: bool,
    /// How large it is to be.
    pub resolution: Resolution,
}

impl Needs {
    pub fn new(background: Option<&str>, mask: Option<&str>) -> Self {
        Self {
            cutout: background == Some("transparent"),
            region: mask.is_some_and(|mask| !mask.is_empty()),
            resolution: Resolution::OneK,
        }
    }

    pub fn at(self, resolution: Resolution) -> Self {
        Self { resolution, ..self }
    }

    /// Refuses a size that would not come out as it is sold. A picture changed inside a painted region keeps the size of the
    /// photo whatever is asked (measured 2026-12-27), and more than one JPEG of 10 MB or a cut-out of 25 is more than a
    /// Worker's memory holds.
    pub fn check_size(self, n: u8) -> Result<(), AppError> {
        let reason = match self.resolution {
            Resolution::OneK => return Ok(()),
            _ if self.region => "a painted part keeps the size of its photo",
            Resolution::FourK if n > 1 => "4K pictures are made one at a time",
            Resolution::FourK if self.cutout => "a cut-out is made at up to 2K",
            _ => return Ok(()),
        };
        Err(AppError::BadRequest(reason.to_string()))
    }

    fn met_by(self, model: &str) -> bool {
        let sunburst = model.starts_with("gpt-image-2.5") || model.starts_with("gpt-image-2.6");
        let nano = model == "gemini-nano-banana-3";
        let sizes = nano || model == "gemini-nano-banana-2.1";
        (!self.cutout || sunburst || nano)
            && (!self.region || sunburst || nano || model.starts_with("gpt-image"))
            && (!self.resolution.is_larger() || sizes)
    }

    /// The links of a chain that can do what is asked. None at all means the chain cannot.
    pub fn links(self, chain: &[ChainLink]) -> Vec<ChainLink> {
        chain.iter().filter(|link| self.met_by(&link.model)).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edits::parse_chain;

    fn models(needs: Needs, chain: &str) -> Vec<String> {
        needs.links(&parse_chain(chain).unwrap()).into_iter().map(|link| link.model).collect()
    }

    const STANDARD: &str = r#"["gemini-nano-banana-3","gemini-nano-banana-2.1","gpt-image-2:medium"]"#;
    const MAX: &str = r#"["gpt-image-2.6-sunburst:high","gemini-3-pro-image"]"#;

    #[test]
    fn a_plain_request_keeps_the_whole_chain() {
        assert_eq!(models(Needs::new(Some("auto"), None), STANDARD).len(), 3);
        assert_eq!(models(Needs::new(None, Some("")), MAX).len(), 2);
    }

    #[test]
    fn a_special_request_goes_only_to_the_models_that_can_do_it() {
        assert_eq!(models(Needs::new(Some("transparent"), None), STANDARD), ["gemini-nano-banana-3"]);
        assert_eq!(models(Needs::new(None, Some("data")), STANDARD), ["gemini-nano-banana-3", "gpt-image-2"]);
        assert_eq!(models(Needs::new(Some("transparent"), Some("data")), MAX), ["gpt-image-2.6-sunburst"]);
        assert!(models(Needs::new(Some("transparent"), None), r#"["@cf/black-forest-labs/flux-2-klein-4b"]"#).is_empty());
    }

    #[test]
    fn a_larger_picture_goes_only_to_the_models_whose_price_for_it_is_known() {
        let large = Needs::default().at(Resolution::FourK);
        assert_eq!(models(large, STANDARD), ["gemini-nano-banana-3", "gemini-nano-banana-2.1"]);
        assert_eq!(models(Needs::new(Some("transparent"), None).at(Resolution::TwoK), STANDARD), ["gemini-nano-banana-3"]);
        assert!(models(large, MAX).is_empty());
        assert!(models(large, r#"["@cf/black-forest-labs/flux-2-klein-4b"]"#).is_empty());
        assert_eq!(models(Needs::default().at(Resolution::OneK), MAX).len(), 2);
    }

    #[test]
    fn a_size_that_would_not_come_out_is_refused() {
        let plain = Needs::default();
        let cutout = Needs { cutout: true, ..plain };
        let region = Needs { region: true, ..plain };
        for (needs, n) in [(plain, 4), (cutout, 4), (region, 4)] {
            assert!(needs.at(Resolution::OneK).check_size(n).is_ok());
        }
        assert!(plain.at(Resolution::TwoK).check_size(4).is_ok());
        assert!(cutout.at(Resolution::TwoK).check_size(1).is_ok());
        assert!(region.at(Resolution::TwoK).check_size(1).is_err());
        assert!(plain.at(Resolution::FourK).check_size(1).is_ok());
        assert!(plain.at(Resolution::FourK).check_size(2).is_err());
        assert!(cutout.at(Resolution::FourK).check_size(1).is_err());
    }

    #[test]
    fn a_size_is_read_by_its_name_and_any_other_word_is_refused() {
        assert_eq!(Resolution::requested(None).unwrap(), Resolution::OneK);
        for size in Resolution::ALL {
            assert_eq!(Resolution::requested(Some(size.name())).unwrap(), size);
        }
        for name in ["", "2k", "8K", "2048", "auto"] {
            assert!(Resolution::requested(Some(name)).is_err(), "{name}");
        }
    }

    #[test]
    fn only_a_shape_nobody_makes_is_refused() {
        assert!([None, Some("auto"), Some("9:16")].into_iter().all(|shape| check_shape(shape).is_ok()));
        assert!([Some("7:5"), Some(""), Some("16x9")].into_iter().all(|shape| check_shape(shape).is_err()));
    }

    #[test]
    fn every_shape_fits_what_the_models_take() {
        for (name, across, down) in SHAPES {
            let (wide, high) = sides(across, down, 1536 * 1024, 1536);
            assert!(wide % 16 == 0 && high % 16 == 0 && wide <= 1536 && high <= 1536, "{name}");
            assert!((655_360..=1_572_864).contains(&(wide * high)), "{name} {wide}x{high}");
            let off = (wide as f64 / high as f64) / (across as f64 / down as f64);
            assert!((0.97..1.03).contains(&off), "{name} {wide}x{high}");
            let (wide, high) = sides(across, down, 1024 * 1024, 1024);
            assert!(wide <= 1024 && high <= 1024, "{name}");
        }
        assert_eq!(shape(Some("9:16")), Some(("9:16", 9, 16)));
        assert_eq!(shape(Some("7:3")), None);
        assert_eq!(shape(None), None);
    }
}
