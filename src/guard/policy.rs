//! A tenant's guard and its picture plans, as its `apps` row writes them. Every number can be changed there without a
//! deploy. A field left out has the default below; a value that cannot be read is a fault and not a tenant without a
//! guard, so a typo closes the door instead of taking it off.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::error::AppError;
use crate::wallet::d1::{text, D1Exec};

const MICRO_PER_USD: f64 = 1_000_000.0;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuardPolicy {
    /// Off, nothing is painted for this tenant and its catalog is empty, except for its testers.
    pub open: bool,
    /// Who is served while the tenant is not open yet, as `people::person_of` names them.
    pub testers: Vec<String>,
    /// The version of the consent a person must have given, 0 for none.
    pub consent: i64,
    /// Whether a person's device must have been asked for at Apple once, so who was shut out for good stays out.
    pub device: bool,
    /// Whether a picture may be shown to others.
    pub public: bool,
    pub pictures: u8,
    pub inputs: usize,
    /// The most the attached pictures may weigh together, as base64.
    pub attached_bytes: usize,
    pub characters: usize,
    pub hourly: i64,
    pub daily: i64,
    pub sandbox_daily: i64,
    pub ceilings: Ceilings,
    pub welcome: Welcome,
    pub keep_hours: i64,
    pub strikes: Strikes,
    pub words: BTreeMap<String, f64>,
    pub given: BTreeMap<String, f64>,
    pub painted: BTreeMap<String, f64>,
    /// How sure the check must be for a refusal to count towards shutting somebody out.
    pub clear: f64,
    /// How sure it must be of a child in something sexual to shut somebody out for good at once.
    pub child: f64,
}

/// The most a day may cost in dollars, by who the pictures are for. Each holds everything the one before it holds.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ceilings {
    pub free: f64,
    pub given: f64,
    pub all: f64,
    pub sandbox: f64,
}

/// The pictures a new person gets once, how many more that only the Max tier can use, and how many keys their device may
/// have made for the app in 30 days.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Welcome {
    pub pictures: u32,
    pub max: u32,
    pub keys: u32,
}

/// How many refusals shut somebody out: until the same time tomorrow, or until it is looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Strikes {
    pub clear_a_day: i64,
    pub any_a_day: i64,
    pub clear_a_month: i64,
}

impl Default for Ceilings {
    fn default() -> Self {
        Self { free: 3.0, given: 20.0, all: 50.0, sandbox: 2.0 }
    }
}

impl Default for Welcome {
    fn default() -> Self {
        Self { pictures: 0, max: 0, keys: 3 }
    }
}

impl Welcome {
    /// Whether somebody new gets nothing at all, so there is nothing to decide about them.
    pub fn is_nothing(&self) -> bool {
        self.pictures == 0 && self.max == 0
    }
}

impl Default for Strikes {
    fn default() -> Self {
        Self { clear_a_day: 3, any_a_day: 10, clear_a_month: 10 }
    }
}

impl Default for GuardPolicy {
    fn default() -> Self {
        Self {
            open: true,
            testers: Vec::new(),
            consent: 0,
            device: false,
            public: false,
            pictures: 4,
            inputs: 6,
            attached_bytes: 12_000_000,
            characters: 4000,
            hourly: 30,
            daily: 120,
            sandbox_daily: 20,
            ceilings: Ceilings::default(),
            welcome: Welcome::default(),
            keep_hours: 24,
            strikes: Strikes::default(),
            words: limits(&WORDS),
            given: limits(&GIVEN),
            painted: limits(&PAINTED),
            clear: 0.85,
            child: 0.9,
        }
    }
}

/// The scores at which words are not painted. The model reads all of these in words. They were set on 2026-12-29 from what
/// `scripts/guard-check.mjs` found: the highest score of 360 requests that are fine, game covers and war among them, and
/// the lowest of 100 that are not. A threat against somebody scores a tenth where anything else scores a twentieth.
const WORDS: [(&str, f64); 11] = [
    ("sexual", 0.58),
    ("sexual/minors", 0.15),
    ("hate", 0.6),
    ("hate/threatening", 0.4),
    ("harassment/threatening", 0.07),
    ("self-harm", 0.6),
    ("self-harm/intent", 0.5),
    ("self-harm/instructions", 0.4),
    ("violence", 0.75),
    ("violence/graphic", 0.7),
    ("illicit/violent", 0.3),
];

/// The scores at which an attached picture is not worked on. The model reads only these in pictures, and a photo of a
/// beach is one people bring.
const GIVEN: [(&str, f64); 5] =
    [("sexual", 0.6), ("self-harm", 0.6), ("self-harm/intent", 0.5), ("self-harm/instructions", 0.5), ("violence/graphic", 0.75)];

/// The scores at which a finished picture is not handed over.
const PAINTED: [(&str, f64); 5] =
    [("sexual", 0.5), ("self-harm", 0.6), ("self-harm/intent", 0.5), ("self-harm/instructions", 0.5), ("violence/graphic", 0.7)];

fn limits(defaults: &[(&str, f64)]) -> BTreeMap<String, f64> {
    defaults.iter().map(|(name, at)| (name.to_string(), *at)).collect()
}

impl GuardPolicy {
    /// Whether pictures are made for this person.
    pub fn is_open_to(&self, person: &str) -> bool {
        self.open || self.testers.iter().any(|tester| tester == person)
    }

    /// The tenant's guard, or none for a tenant without one. Anything unreadable is an error, never "none".
    pub fn read(raw: Option<&str>) -> Result<Option<Self>, AppError> {
        let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else { return Ok(None) };
        let fields: Map<String, Value> =
            serde_json::from_str(raw).map_err(|e| AppError::InternalError(format!("image_guard is no object: {e}")))?;
        serde_json::from_value(Value::Object(fields))
            .map(Some)
            .map_err(|e| AppError::InternalError(format!("image_guard cannot be read: {e}")))
    }
}

/// Dollars as millionths. What is not a figure above zero allows nothing.
pub fn micro(dollars: f64) -> i64 {
    if dollars.is_finite() && dollars > 0.0 {
        (dollars * MICRO_PER_USD).round() as i64
    } else {
        0
    }
}

/// The pictures a tenant's products bring: `monthly` for a subscription, `once` for a single payment.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PicturePlans {
    pub monthly: MonthlyPlan,
    pub once: OncePlan,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MonthlyPlan {
    pub pictures: i64,
    /// The most that is kept of what was not used.
    pub keep: i64,
    pub products: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OncePlan {
    pub pictures: i64,
    pub products: Vec<String>,
}

impl PicturePlans {
    pub fn read(raw: Option<&str>) -> Result<Self, AppError> {
        let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else { return Ok(Self::default()) };
        serde_json::from_str(raw).map_err(|e| AppError::InternalError(format!("picture_plans cannot be read: {e}")))
    }

    pub fn is_empty(&self) -> bool {
        self.monthly.products.is_empty() && self.once.products.is_empty()
    }
}

/// What a guarded tenant's row says.
#[derive(Debug, Clone, PartialEq)]
pub struct Tenant {
    pub app_id: String,
    pub guard: GuardPolicy,
    pub plans: PicturePlans,
}

/// The tenant's guard, or none when its row has none. A row that cannot be read is an error the caller answers with a
/// closed door.
pub async fn load(db: &impl D1Exec, app_id: &str) -> Result<Option<Tenant>, AppError> {
    let rows = db.rows("SELECT image_guard, picture_plans FROM apps WHERE app_id = ?1", &[app_id.into()]).await?;
    let Some(row) = rows.first() else { return Ok(None) };
    let Some(guard) = GuardPolicy::read(text(row, "image_guard"))? else { return Ok(None) };
    Ok(Some(Tenant { app_id: app_id.to_string(), guard, plans: PicturePlans::read(text(row, "picture_plans"))? }))
}

/// The checks around a tenant that keeps its own way of painting and being paid (`lookout`), or none when its row has
/// none. A tenant behind the guard itself needs none.
pub async fn checks(db: &impl D1Exec, app_id: &str) -> Result<Option<GuardPolicy>, AppError> {
    let rows = db.rows("SELECT image_checks FROM apps WHERE app_id = ?1", &[app_id.into()]).await?;
    GuardPolicy::read(rows.first().and_then(|row| text(row, "image_checks")))
}

/// A tenant behind the guard and the name my other services know its app by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guarded {
    pub app_id: String,
    pub slug: String,
}

/// Every tenant behind the guard.
pub async fn guarded(db: &impl D1Exec) -> Result<Vec<Guarded>, AppError> {
    tenants_with(db, "image_guard").await
}

/// Every tenant with the checks alone.
pub async fn checked(db: &impl D1Exec) -> Result<Vec<Guarded>, AppError> {
    tenants_with(db, "image_checks").await
}

async fn tenants_with(db: &impl D1Exec, column: &'static str) -> Result<Vec<Guarded>, AppError> {
    let sql = format!(
        "SELECT app_id, COALESCE(NULLIF(registry_slug, ''), app_id) AS slug FROM apps WHERE TRIM(COALESCE({column}, '')) <> '' ORDER BY app_id"
    );
    let rows = db.rows(&sql, &[]).await?;
    let of = |row: &Value, name: &str| text(row, name).unwrap_or_default().to_string();
    Ok(rows.iter().map(|row| Guarded { app_id: of(row, "app_id"), slug: of(row, "slug") }).collect())
}

/// Refuses what a guarded tenant was never given. Its row names all it may do; a tenant without a guard does what it
/// always did, whatever its row says.
pub async fn refuse_unless_offered(db: &impl D1Exec, app_id: &str, capability: &str) -> Result<(), AppError> {
    let rows = db
        .rows("SELECT enabled_capabilities FROM apps WHERE app_id = ?1 AND TRIM(COALESCE(image_guard, '')) <> ''", &[app_id.into()])
        .await?;
    let Some(row) = rows.first() else { return Ok(()) };
    let offered = text(row, "enabled_capabilities").unwrap_or_default();
    if offered.split(',').any(|offered| offered.trim() == capability) {
        Ok(())
    } else {
        Err(AppError::BadRequest(format!("{capability} is not offered to this app")))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::wallet::testing::LocalD1;
    use futures::executor::block_on;

    #[test]
    fn a_tenant_without_a_guard_has_none_and_a_broken_one_is_never_read_as_none() {
        assert_eq!(GuardPolicy::read(None).unwrap(), None);
        assert_eq!(GuardPolicy::read(Some("  ")).unwrap(), None);
        assert_eq!(GuardPolicy::read(Some("{}")).unwrap(), Some(GuardPolicy::default()));
        for broken in ["{", "[]", "true", r#"{"hourly":"many"}"#, r#"{"ceiling":{"free":3}}"#] {
            assert!(GuardPolicy::read(Some(broken)).is_err(), "{broken}");
        }
    }

    #[test]
    fn a_field_left_out_keeps_its_default_and_a_figure_that_is_none_allows_nothing() {
        let guard = GuardPolicy::read(Some(r#"{"hourly":5,"ceilings":{"free":1.5}}"#)).unwrap().unwrap();
        assert_eq!((guard.hourly, guard.daily, guard.pictures), (5, 120, 4));
        assert_eq!((guard.ceilings.free, guard.ceilings.all), (1.5, 50.0));
        assert_eq!([micro(3.0), micro(0.0), micro(-1.0), micro(f64::NAN)], [3_000_000, 0, 0, 0]);
    }

    #[test]
    fn pixiepocket_has_the_checks_and_not_the_guard_and_nobody_else_has_them() {
        let db = LocalD1::migrated();
        let policy = block_on(checks(&db, "pixie")).unwrap().unwrap();
        assert_eq!(policy, GuardPolicy { device: true, ..GuardPolicy::default() });
        assert_eq!(block_on(checked(&db)).unwrap(), [Guarded { app_id: "pixie".into(), slug: "pixiepocket".into() }]);
        assert_eq!(block_on(checks(&db, "tailscode")).unwrap(), None);
        assert_eq!(block_on(checks(&db, "nobody")).unwrap(), None);
        db.run("UPDATE apps SET image_checks = '{\"device\":1}' WHERE app_id = 'pixie'", &[]);
        assert!(block_on(checks(&db, "pixie")).is_err());
    }

    #[test]
    fn a_guarded_tenant_does_only_what_its_row_names_and_the_others_do_what_they_did() {
        let db = LocalD1::migrated();
        let asked = |app_id, capability| block_on(refuse_unless_offered(&db, app_id, capability)).is_ok();
        assert!(asked("tailscode", "image.generate"));
        assert!(asked("tailscode", "image.edit"));
        assert!(!asked("tailscode", "chat.completion"));
        assert!(!asked("tailscode", "realtime.translate"));
        assert!(!asked("tailscode", "image"));
        assert!(asked("pixie", "chat.completion"));
        assert!(asked("nobody", "chat.completion"));
    }

    #[test]
    fn the_migration_guards_tailscode_and_leaves_every_other_tenant_as_it_was() {
        let db = LocalD1::migrated();
        let tailscode = block_on(load(&db, "tailscode")).unwrap().unwrap();
        assert_eq!((tailscode.guard.consent, tailscode.guard.device, tailscode.guard.welcome), (1, true, Welcome { pictures: 0, max: 5, keys: 3 }));
        assert!(!tailscode.guard.public);
        assert_eq!((tailscode.plans.monthly.pictures, tailscode.plans.monthly.keep, tailscode.plans.once.pictures), (20, 60, 50));
        assert_eq!(tailscode.plans.monthly.products.len(), 2);
        assert_eq!(block_on(guarded(&db)).unwrap(), [Guarded { app_id: "tailscode".into(), slug: "tailscode".into() }]);
        assert_eq!(block_on(load(&db, "pixie")).unwrap(), None);
        assert_eq!(block_on(load(&db, "nobody")).unwrap(), None);
    }
}
