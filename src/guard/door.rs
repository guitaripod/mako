//! Where a guarded tenant's requests come in: painting, collecting, forgetting, agreeing, and what is left. It gathers the
//! hands `flow` works with, and turns what comes of them into answers. A tenant without a guard never gets here, and one
//! whose guard cannot be read is told so and gets nothing.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chrono::Utc;
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use worker::{D1Database, Env, Request, Response, Result, RouteContext};

use super::bank::Source;
use super::ceilings::{self, MAX_PICTURE};
use super::flow::{self, Clock, Hands, Order, Shop};
use super::jobs::{self, Ask, Job, Kind, State};
use super::live::{self, AppleDesk, ChainPainter, LedgerHoldings, LiveChecker, R2Vault, TokenVouch, Wanted, WorkerClock};
use super::people::{self, Person};
use super::policy::{self, Tenant};
use super::purse::{AnyPurse, Purse};
use super::refusal::{moment, Refusal};
use super::shop::PlanShop;
use super::strikes;
use crate::auth::{self, AuthedUser};
use crate::edits::{self, EditPricing, Tier};
use crate::error::AppError;
use crate::models::{ImageData, ImageEditRequest, ImageGenerationRequest};
use crate::providers::chain::ChainProvider;
use crate::providers::needs::{self, Needs, Resolution};
use crate::providers::{self, Strict, UnifiedEditRequest, UnifiedImageRequest};
use crate::storage::public_image_url;
use crate::tenant::TenantPolicy;
use crate::wallet::client::DoWallets;
use crate::wallet::d1::D1Exec;
use crate::wallet::Val;

/// The header a client names its picture in. The name belongs to one person and one request.
const KEY_HEADER: &str = "Idempotency-Key";
const LONGEST_KEY: usize = 80;

/// What a request may weigh beside its pictures.
const REST_OF_BODY: u64 = 200_000;

/// The most one picture may cost me: the dearest model that makes it at that size, and what an attached picture adds. A
/// Max picture of words alone cost 4.6 cents on 2026-12-29 and 13.4 from the model behind it; six attached ones come on top.
fn most_micro_usd(is_max: bool, resolution: Resolution) -> i64 {
    match resolution {
        _ if is_max => MAX_PICTURE,
        Resolution::OneK | Resolution::TwoK => 60_000,
        Resolution::FourK => 123_000,
    }
}

/// Whether the declared body is more than this tenant ever reads.
pub fn is_too_heavy(req: &Request, tenant: &Tenant) -> bool {
    let declared = req.headers().get("Content-Length").ok().flatten().and_then(|n| n.trim().parse::<u64>().ok());
    declared.is_some_and(|bytes| bytes > tenant.guard.attached_bytes as u64 + REST_OF_BODY)
}

/// The name a client gave its picture, or a fresh one for a client from before there were names.
fn key_of(named: Option<String>) -> std::result::Result<String, AppError> {
    let Some(named) = named.map(|name| name.trim().to_string()).filter(|name| !name.is_empty()) else {
        return Ok(Uuid::new_v4().to_string());
    };
    let is_plain = named.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if named.len() > LONGEST_KEY || !is_plain {
        return Err(AppError::BadRequest(format!("{KEY_HEADER} is letters, digits, dots and dashes, {LONGEST_KEY} at most")));
    }
    Ok(named)
}

/// A request told from every other: what it asks for, its words, and of each picture its length and pieces from all over
/// it. A picture is megabytes, and hashing all of it would cost more of the Worker's time than the rest of the request.
fn hash_of(facts: &[&str], words: &str, attached: &[&str]) -> String {
    const PIECES: usize = 64;
    const PIECE: usize = 64;
    let mut hash = Sha256::new();
    for text in facts.iter().chain(std::iter::once(&words)) {
        hash.update((text.len() as u64).to_le_bytes());
        hash.update(text.as_bytes());
    }
    for picture in attached {
        let bytes = picture.as_bytes();
        hash.update((bytes.len() as u64).to_le_bytes());
        let stride = (bytes.len() / PIECES).max(PIECE);
        bytes.chunks(stride).for_each(|chunk| hash.update(&chunk[..chunk.len().min(PIECE)]));
    }
    hex::encode(hash.finalize())
}

/// What a request asks for, once it is read: the same for new pictures and for changed ones.
struct Asked<'a> {
    kind: Kind,
    model: &'a str,
    words: &'a str,
    attached: Vec<&'a str>,
    images: u8,
    resolution: Resolution,
    needs: Needs,
    facts: Vec<&'a str>,
}

/// Everything about the caller a route here needs.
struct Caller<'a> {
    env: &'a Env,
    db: &'a D1Database,
    auth: &'a AuthedUser,
    tenant: &'a Tenant,
    person: String,
    slug: String,
    wallets: Option<DoWallets>,
}

impl<'a> Caller<'a> {
    fn new(env: &'a Env, db: &'a D1Database, auth: &'a AuthedUser, tenant: &'a Tenant) -> Self {
        let (person, slug) = (people::person_of(&auth.account), crate::tenant::registry_slug(&auth.app_id));
        Self { env, db, auth, tenant, person, slug, wallets: live::wallets(env) }
    }

    fn purse(&self) -> std::result::Result<AnyPurse<'_, D1Database, DoWallets>, AppError> {
        AnyPurse::of(self.db, self.wallets.as_ref(), &self.auth.app_id, self.auth.account.midgar_id(), &self.auth.user_id)
    }
}

/// Paints for a guarded tenant from words.
pub async fn make(req: &Request, env: &Env, db: &D1Database, auth: &AuthedUser, tenant: &Tenant, asked: ImageGenerationRequest) -> Result<Response> {
    let resolution = match shape_of(asked.aspect_ratio.as_deref(), asked.resolution.as_deref()) {
        Ok(resolution) => resolution,
        Err(e) => return e.to_response(),
    };
    let wanted = Wanted::Made(UnifiedImageRequest {
        strict: Some(strict(auth)),
        prompt: asked.prompt.clone(),
        model: asked.model.clone(),
        n: Some(1),
        size: Some(asked.size.clone()),
        quality: None,
        background: Some(asked.background.clone()),
        moderation: None,
        output_compression: None,
        output_format: Some("png".to_string()),
        partial_images: None,
        user: None,
        aspect_ratio: asked.aspect_ratio.clone(),
        resolution,
    });
    let shape = asked.aspect_ratio.as_deref().unwrap_or_default();
    let what = Asked {
        kind: Kind::Generation,
        model: &asked.model,
        words: &asked.prompt,
        attached: Vec::new(),
        images: asked.n,
        resolution,
        needs: Needs::new(Some(&asked.background), None).at(resolution),
        facts: vec![&asked.size, &asked.background, shape],
    };
    paint(req, Caller::new(env, db, auth, tenant), what, wanted).await
}

/// Paints for a guarded tenant from pictures.
pub async fn change(req: &Request, env: &Env, db: &D1Database, auth: &AuthedUser, tenant: &Tenant, asked: ImageEditRequest) -> Result<Response> {
    let resolution = match shape_of(asked.aspect_ratio.as_deref(), asked.resolution.as_deref()) {
        Ok(resolution) => resolution,
        Err(e) => return e.to_response(),
    };
    if asked.image.is_empty() {
        return AppError::BadRequest("There is no picture to change".to_string()).to_response();
    }
    let given = Given { pictures: asked.image, mask: asked.mask, region: asked.mask_region };
    let what = Asked {
        kind: Kind::Edit,
        model: &asked.model,
        words: &asked.prompt,
        attached: given.all(),
        images: asked.n,
        resolution,
        needs: Needs::new(Some(&asked.background), given.region.as_deref().or(given.mask.as_deref())).at(resolution),
        facts: vec![&asked.size, &asked.background, asked.aspect_ratio.as_deref().unwrap_or_default()],
    };
    let wanted = Wanted::Changed(UnifiedEditRequest {
        strict: Some(strict(auth)),
        image: given.pictures.clone(),
        prompt: asked.prompt.clone(),
        mask: given.mask.clone(),
        region: given.region.clone(),
        aspect_ratio: asked.aspect_ratio.clone(),
        resolution,
        model: asked.model.clone(),
        n: Some(1),
        size: Some(asked.size.clone()),
        quality: None,
        background: Some(asked.background.clone()),
        input_fidelity: Some(asked.input_fidelity.clone()),
        output_compression: None,
        output_format: Some("png".to_string()),
        partial_images: None,
        user: None,
    });
    paint(req, Caller::new(env, db, auth, tenant), what, wanted).await
}

/// The pictures a request brings, the two masks among them.
struct Given {
    pictures: Vec<String>,
    mask: Option<String>,
    region: Option<String>,
}

impl Given {
    fn all(&self) -> Vec<&str> {
        self.pictures.iter().chain(&self.mask).chain(&self.region).map(String::as_str).collect()
    }
}

fn strict(auth: &AuthedUser) -> Strict {
    Strict { safety_identifier: live::safety_identifier(&auth.app_id, &people::person_of(&auth.account)), passes_on_unclear: false }
}

fn shape_of(aspect_ratio: Option<&str>, resolution: Option<&str>) -> std::result::Result<Resolution, AppError> {
    needs::check_shape(aspect_ratio)?;
    Resolution::requested(resolution)
}

/// What the tenant sells for a request: its price and the models that can do it.
struct Sold {
    credits_each: i64,
    tier: Tier,
    chain: ChainProvider,
}

async fn sold(env: &Env, db: &D1Database, app_id: &str, asked: &Asked<'_>) -> std::result::Result<Sold, AppError> {
    if asked.images > 0 {
        asked.needs.check_size(asked.images)?;
    }
    let pricing = EditPricing::load(db, app_id).await?.ok_or_else(|| AppError::InternalError("a guarded tenant sells pictures one by one".to_string()))?;
    let mut tier = edits::load_tier(db, app_id, asked.model).await?;
    tier.chain = asked.needs.links(&tier.chain);
    if tier.chain.is_empty() {
        return Err(AppError::BadRequest("No model here can do that".to_string()));
    }
    let policy = TenantPolicy::load(db, app_id).await?;
    let chain = ChainProvider::new(&tier.chain, env, &policy).map_err(AppError::from)?;
    Ok(Sold { credits_each: i64::from(pricing.credits_per_edit), tier, chain })
}

async fn paint(req: &Request, caller: Caller<'_>, asked: Asked<'_>, wanted: Wanted) -> Result<Response> {
    let started = worker::Date::now().as_millis();
    let (env, db, auth, tenant) = (caller.env, caller.db, caller.auth, caller.tenant);
    let outcome = async {
        let key = key_of(req.headers().get(KEY_HEADER).ok().flatten())?;
        let Sold { credits_each, tier, chain } = sold(env, db, &auth.app_id, &asked).await?;
        let mut facts = asked.facts.clone();
        let images = asked.images.to_string();
        facts.extend([asked.kind.as_str(), tier.name.as_str(), images.as_str(), asked.resolution.name()]);
        let hash = hash_of(&facts, asked.words, &asked.attached);
        let clock = WorkerClock;
        let now = clock.now();
        let purse = caller.purse()?;
        let checker = LiveChecker::open(env, &auth.app_id)?;
        let vouch = TokenVouch { env, auth };
        let holdings = LedgerHoldings { env, auth };
        let shop = PlanShop {
            db,
            purse: &purse,
            holdings: &holdings,
            vouch: &vouch,
            tenant,
            slug: &caller.slug,
            person: &caller.person,
            midgar_id: auth.account.midgar_id(),
            credits_each,
            now,
        };
        let vault = R2Vault {
            env,
            db,
            app_id: &auth.app_id,
            user_id: &auth.user_id,
            resolution: asked.resolution,
            keep_hours: tenant.guard.keep_hours,
            now,
        };
        let painter = ChainPainter { db, app_id: &auth.app_id, chain, wanted, images: u32::from(asked.images), resolution: asked.resolution };
        let desk = AppleDesk { env, token: device_token(req) };
        let hands =
            Hands { db, purse: &purse, checker: &checker, shop: &shop, vault: &vault, painter: &painter, desk: &desk, clock: &clock };
        let order = Order {
            tenant,
            ask: Ask {
                app_id: &auth.app_id,
                person: &caller.person,
                user_id: &auth.user_id,
                key: &key,
                hash: &hash,
                kind: asked.kind,
                images: u32::from(asked.images),
                resolution: asked.resolution,
                weight: tier.edits,
            },
            words: asked.words,
            attached: &asked.attached,
            is_max: tier.name == edits::MAX,
            credits_each,
            micro_usd: most_micro_usd(tier.name == edits::MAX, asked.resolution) * i64::from(asked.images),
        };
        hands.run(&order).await
    }
    .await;
    note_usage(&caller, &asked, &outcome, (worker::Date::now().as_millis() - started) as i64).await;
    match outcome {
        Ok(job) => Response::from_json(&painted(env, tenant, &job)),
        Err(refusal) => refusal.to_response(WorkerClock.now()),
    }
}

pub(super) fn device_token(req: &Request) -> Option<String> {
    req.headers().get(live::DEVICE_HEADER).ok().flatten().map(|token| token.trim().to_string()).filter(|token| !token.is_empty())
}

/// A finished picture as a client reads it. `created` and `data` are the shape every image answer has.
#[derive(Debug, Serialize)]
struct Answer {
    created: i64,
    data: Vec<ImageData>,
    picture: Facts,
}

/// What a client says about a picture in its details, and when mine is deleted.
#[derive(Debug, Serialize)]
struct Facts {
    key: String,
    /// How many pictures of the balance it counted as: none for the one free Max picture.
    counted: i64,
    model: String,
    maker: &'static str,
    resolution: String,
    kept_until: String,
}

/// Whose model painted, by the name people know.
fn maker_of(served_by: &str) -> &'static str {
    match providers::provider_name(served_by) {
        "gemini" => "Google",
        "openai" => "OpenAI",
        "mock" => "Mock",
        _ => "Cloudflare",
    }
}

fn painted(env: &Env, tenant: &Tenant, job: &Job) -> Answer {
    let served_by = job.served_by.clone().unwrap_or_default();
    let data = job.pictures.iter().map(|made| ImageData { b64_json: None, url: Some(public_image_url(env, &made.r2_key)), revised_prompt: None });
    Answer {
        created: job.started_at,
        data: data.collect(),
        picture: Facts {
            key: job.key.clone(),
            counted: if job.bank == Some(Source::Taste) { 0 } else { job.units },
            maker: maker_of(&served_by),
            model: served_by,
            resolution: job.resolution.clone(),
            kept_until: moment(job.started_at + tenant.guard.keep_hours * 3600),
        },
    }
}

/// One line for the usage pages, like every other image request has: never the words, and for a refusal only its code.
async fn note_usage(caller: &Caller<'_>, asked: &Asked<'_>, outcome: &std::result::Result<Job, Refusal>, took_ms: i64) {
    let (model, error) = match outcome {
        Ok(job) => (job.served_by.clone().unwrap_or_default(), Val::Null),
        Err(refusal) => (String::new(), Val::from(refusal.told().code)),
    };
    let images = outcome.as_ref().map_or(i64::from(asked.images), |job| job.images);
    let params = [
        Val::from(Uuid::new_v4().to_string().as_str()),
        caller.auth.app_id.as_str().into(),
        caller.auth.user_id.as_str().into(),
        asked.kind.as_str().into(),
        if model.is_empty() { "guard" } else { providers::provider_name(&model) }.into(),
        model.as_str().into(),
        asked.resolution.name().into(),
        images.into(),
        (asked.attached.len() as i64).into(),
        took_ms.into(),
        error,
        Utc::now().to_rfc3339().as_str().into(),
    ];
    let written = D1Exec::exec(
        caller.db,
        "INSERT INTO usage_records (id, app_id, user_id, request_type, provider, model, prompt, image_size, image_quality,
         image_count, input_images_count, total_tokens, input_tokens, output_tokens, text_tokens,
         image_tokens, r2_keys, response_time_ms, simplified_cost, error, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, '', ?7, '', ?8, ?9, 0, 0, 0, 0, 0, '[]', ?10, 1, ?11, ?12)",
        &params,
    )
    .await;
    if let Err(e) = written {
        worker::console_error!("a guarded picture has no usage record: {:?}", e);
    }
}

/// Who asks and for which guarded tenant, for the small routes.
async fn entered(req: &Request, env: &Env, db: &D1Database) -> std::result::Result<(AuthedUser, Tenant), Refusal> {
    let auth = auth::authenticate_with_token(req, env, db).await.map_err(Refusal::Other)?;
    crate::rate_limit::enforce_read_rate_limit(env, &auth.app_id, &auth.user_id, "pictures").await.map_err(Refusal::Other)?;
    match policy::load(db, &auth.app_id).await {
        Ok(Some(tenant)) => Ok((auth, tenant)),
        Ok(None) => Err(Refusal::Other(AppError::NotFound("No such route.".to_string()))),
        Err(_) => Err(Refusal::Unavailable),
    }
}

fn answered(outcome: std::result::Result<serde_json::Value, Refusal>) -> Result<Response> {
    match outcome {
        Ok(body) => Response::from_json(&body),
        Err(refusal) => refusal.to_response(WorkerClock.now()),
    }
}

/// `POST /v1/pictures/consent` with the version agreed to, and `DELETE` to take it back.
pub async fn consent(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let db = ctx.env.d1("DB")?;
    let outcome = async {
        let (auth, tenant) = entered(&req, &ctx.env, &db).await?;
        let version = if req.method() == worker::Method::Delete {
            0
        } else {
            let body: serde_json::Value = req.json().await.map_err(|_| AppError::BadRequest("The body is no JSON".to_string()))?;
            body.get("version").and_then(|v| v.as_i64()).filter(|version| *version == tenant.guard.consent).ok_or_else(|| {
                AppError::BadRequest(format!("The consent asked for is version {}", tenant.guard.consent))
            })?
        };
        people::consent(&db, &auth.app_id, &people::person_of(&auth.account), version, WorkerClock.now()).await?;
        Ok(json!({ "consent": version }))
    }
    .await;
    answered(outcome)
}

/// `GET /v1/pictures/:key`: the picture a name stands for, for an app that was closed while it was painted.
pub async fn collect(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let db = ctx.env.d1("DB")?;
    let outcome = async {
        let (auth, tenant) = entered(&req, &ctx.env, &db).await?;
        let key = ctx.param("key").cloned().unwrap_or_default();
        let job = jobs::find(&db, &auth.app_id, &people::person_of(&auth.account), &key).await?;
        let unknown = || Refusal::Other(AppError::NotFound("No picture of that name.".to_string()));
        let job = job.ok_or_else(unknown)?;
        match job.state {
            State::Done if job.pictures.is_empty() => Err(Refusal::Gone),
            State::Done => Ok(serde_json::to_value(painted(&ctx.env, &tenant, &job)).unwrap_or_default()),
            State::Painting if job.lease_until > WorkerClock.now() => Err(Refusal::StillPainting),
            State::Refused => Err(Refusal::Stopped(super::check::Stop::by_provider(strikes::reason_of(job.reason.as_deref())))),
            _ => Err(unknown()),
        }
    }
    .await;
    answered(outcome)
}

/// `DELETE /v1/pictures/:key`: the app has written the file, so mine goes. Asking twice is harmless.
pub async fn forget(req: Request, ctx: RouteContext<()>) -> Result<Response> {
    let db = ctx.env.d1("DB")?;
    let outcome = async {
        let (auth, _) = entered(&req, &ctx.env, &db).await?;
        let (key, person) = (ctx.param("key").cloned().unwrap_or_default(), people::person_of(&auth.account));
        let Some(job) = jobs::find(&db, &auth.app_id, &person, &key).await?.filter(|job| job.state == State::Done) else {
            return Ok(json!({ "deleted": 0 }));
        };
        for picture in &job.pictures {
            live::delete_kept(&ctx.env, &db, picture).await?;
        }
        jobs::collected(&db, &auth.app_id, &person, &key).await?;
        Ok(json!({ "deleted": job.pictures.len() }))
    }
    .await;
    answered(outcome)
}

/// What a guarded tenant's balance answers beside the credits.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct Standing {
    /// Whether anything is painted at all today.
    pub open: bool,
    /// The pictures in the wallet: bought, given to start with and from a single payment.
    pub balance: i64,
    /// How many of those were bought in packs. They are spent last.
    pub bought: i64,
    /// The same as credits, read after whatever was still to be given had been.
    #[serde(skip)]
    pub credits: i32,
    /// A subscription's own.
    pub plan: Option<PlanStanding>,
    /// How many a new person gets, and what came of it for this one: `given`, `none`, or `open` while the device is not
    /// one Apple vouches for.
    pub free: u32,
    pub welcome: String,
    /// Whether the one free Max picture is still to be had.
    pub max_free: bool,
    /// The consent given and the one asked for.
    pub consent: i64,
    pub consent_asked: i64,
    pub closed: Option<ClosedStanding>,
    /// Until when the day's money is spent, for somebody who has what this person has.
    pub full_until: Option<String>,
    /// Whether packs are still sold to this person.
    pub packs: bool,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct PlanStanding {
    pub left: i64,
    pub cap: i64,
    pub monthly: i64,
    pub next_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ClosedStanding {
    pub reason: String,
    pub until: Option<String>,
}

/// What a balance says of pictures, for a guarded tenant whose standing can be told.
pub async fn told(env: &Env, db: &D1Database, auth: &AuthedUser, credits_each: i64) -> Option<Standing> {
    let told = match policy::load(db, &auth.app_id).await {
        Ok(None) => return None,
        Ok(Some(tenant)) => standing(env, db, auth, &tenant, credits_each).await,
        Err(e) => Err(e),
    };
    told.map_err(|e| worker::console_error!("what somebody has cannot be told just now: {:?}", e)).ok()
}

/// What is left for a person and what stands in their way. It gives what is still to be given on the way.
async fn standing(env: &Env, db: &D1Database, auth: &AuthedUser, tenant: &Tenant, credits_each: i64) -> std::result::Result<Standing, AppError> {
    let caller = Caller::new(env, db, auth, tenant);
    let (person, now) = (caller.person.as_str(), WorkerClock.now());
    let purse = caller.purse()?;
    let vouch = TokenVouch { env, auth };
    let holdings = LedgerHoldings { env, auth };
    let midgar_id = auth.account.midgar_id();
    let shop =
        PlanShop { db, purse: &purse, holdings: &holdings, vouch: &vouch, tenant, slug: &caller.slug, person, midgar_id, credits_each, now };
    let mut helpings = shop.helpings(&people::read(db, &auth.app_id, person).await?).await?;
    let max_free = helpings.iter().any(|helping| helping.for_max);
    helpings.retain(|helping| !helping.for_max);
    let known: Person = people::read(db, &auth.app_id, person).await?;
    let totals = purse.totals().await?;
    let closing = strikes::closing(db, &auth.app_id, person, now).await?;
    let spent = ceilings::spent(db, &auth.app_id, &flow::day(now)).await?;
    let has_room = flow::next_class(credits_each, &helpings, totals, &known, max_free)
        .is_none_or(|(class, is_max)| ceilings::has_room(&spent, class, most_micro_usd(is_max, Resolution::OneK), &tenant.guard.ceilings));
    Ok(Standing {
        open: tenant.guard.is_open_to(person),
        balance: totals.balance.max(0) / credits_each.max(1),
        bought: totals.balance.min(totals.purchased).max(0) / credits_each.max(1),
        credits: totals.balance.clamp(0, i64::from(i32::MAX)) as i32,
        plan: helpings.first().map(|helping| PlanStanding {
            left: helping.left,
            cap: helping.limit,
            monthly: tenant.plans.monthly.pictures,
            next_at: helping.next_at.map(moment),
        }),
        free: tenant.guard.welcome.pictures,
        welcome: match known.welcomed {
            Some(true) => "given",
            Some(false) => "none",
            None => "open",
        }
        .to_string(),
        max_free,
        consent: known.consent,
        consent_asked: tenant.guard.consent,
        closed: closing.map(|closing| ClosedStanding { reason: closing.reason, until: closing.until.map(moment) }),
        full_until: (!has_room).then(|| moment(flow::next_day(now))),
        packs: !known.packs_closed(),
    })
}

/// Cron: gives back what lost pictures held, hands on what Marcus should hear of and forgets what is older than it is kept
/// for. Each part logs its own failure
/// and the others still run.
pub async fn run_cron(env: &Env, db: &D1Database) {
    let (now, wallets) = (WorkerClock.now(), live::wallets(env));
    let settled = async {
        let mut settled = 0;
        for job in jobs::unsettled(db, now).await? {
            let user_id = job.person.strip_prefix("user:");
            let midgar_id = user_id.is_none().then_some(job.person.as_str());
            let purse = AnyPurse::of(db, wallets.as_ref(), &job.app_id, midgar_id, user_id.unwrap_or_default())?;
            match jobs::recover(db, &purse, &job, now).await {
                Ok(()) => settled += 1,
                Err(e) => worker::console_error!("a lost picture is still to be settled: {:?}", e),
            }
        }
        Ok::<u64, AppError>(settled)
    };
    let told = async {
        let mut told = 0;
        for app in policy::guarded(db).await? {
            let Some(tenant) = policy::load(db, &app.app_id).await? else { continue };
            for news in super::news::gather(db, &tenant, &app.slug, now).await? {
                live::tell_phone(env, &news).await?;
                told += 1;
            }
        }
        for app in policy::checked(db).await? {
            for news in super::news::shut_out(db, &app.app_id, &app.slug, now).await? {
                live::tell_phone(env, &news).await?;
                told += 1;
            }
        }
        Ok::<u64, AppError>(told)
    };
    for (what, outcome) in [
        ("lost pictures settled", settled.await),
        ("pieces of news handed on", told.await),
        ("old pictures forgotten", jobs::forget(db, now).await),
        ("old refusals forgotten", strikes::forget(db, now).await),
    ] {
        match outcome {
            Ok(0) => {}
            Ok(n) => worker::console_log!("guard cron: {} {}", n, what),
            Err(e) => worker::console_error!("guard cron: no {}: {:?}", what, e),
        }
    }
}

/// `POST /internal/guard/check`: the check on its own, for `scripts/guard-check.sh`. It paints nothing, keeps nothing and
/// counts against nobody. A picture comes as base64.
pub async fn check_only(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Err(e) = crate::internal::require(&req, &ctx.env, crate::internal::GUARD_SECRET) {
        return e.to_response();
    }
    let db = ctx.env.d1("DB")?;
    let outcome = async {
        let body: serde_json::Value = req.json().await.map_err(|_| AppError::BadRequest("The body is no JSON".to_string()))?;
        let text = |name: &str| body.get(name).and_then(|v| v.as_str());
        let app_id = text("app_id").unwrap_or("tailscode");
        let guard = match policy::load(&db, app_id).await? {
            Some(tenant) => Some(tenant.guard),
            None => policy::checks(&db, app_id).await?,
        };
        let guard = guard.ok_or_else(|| AppError::NotFound("This tenant is not checked".to_string()))?;
        let checker = LiveChecker::open(&ctx.env, app_id)?;
        let given: Vec<&str> = body.get("given").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()).collect();
        let made = text("made").map(|made| BASE64.decode(made)).transpose().map_err(|_| AppError::BadRequest("made is no base64".to_string()))?;
        use super::check::{Checker, Picture};
        let sent: Vec<Picture<'_>> = given.iter().map(|picture| Picture::Sent(picture)).collect();
        let before = checker.look(text("words"), &sent).await?;
        let after = match &made {
            Some(bytes) => Some(checker.look(None, &[Picture::Made(bytes)]).await?),
            None => None,
        };
        let stop = before.before(&guard).or_else(|| after.as_ref().and_then(|after| after.after(&guard)));
        Ok(json!({
            "stopped": stop.map(|stop| json!({ "stage": stop.stage.as_str(), "reason": stop.reason.as_str(), "clear": stop.clear, "for_good": stop.for_good })),
            "words": before.words,
            "given": before.pictures,
            "made": after.map(|after| after.pictures),
        }))
    }
    .await;
    answered(outcome)
}

/// What a rehearsal asks for.
#[derive(serde::Deserialize)]
struct Rehearsal {
    #[serde(default)]
    app_id: Option<String>,
    words: String,
    #[serde(default)]
    resolution: Option<String>,
    #[serde(default)]
    aspect_ratio: Option<String>,
    #[serde(default)]
    given: Vec<String>,
    #[serde(default)]
    is_max: bool,
}

impl Rehearsal {
    fn tier(&self) -> &'static str {
        if self.is_max { edits::MAX } else { edits::STANDARD }
    }
}

/// `POST /internal/guard/rehearse`: one picture the way a tenant's are made, with both checks and the real models, for
/// nobody. It answers with the picture and says in `X-Midgar-Rehearsal` what came of it, how long each part took and what
/// it cost me; a picture that is not to be is answered without one. Nothing is kept and nobody is counted.
pub async fn rehearse(mut req: Request, ctx: RouteContext<()>) -> Result<Response> {
    if let Err(e) = crate::internal::require(&req, &ctx.env, crate::internal::GUARD_SECRET) {
        return e.to_response();
    }
    let db = ctx.env.d1("DB")?;
    let outcome = async {
        let asked: Rehearsal = req.json().await.map_err(|_| AppError::BadRequest("The body is no rehearsal".to_string()))?;
        rehearsed(&ctx.env, &db, asked).await
    }
    .await;
    match outcome {
        Ok((facts, picture)) => {
            let mut response = match picture {
                Some(picture) => Response::from_bytes(picture)?,
                None => Response::empty()?,
            };
            response.headers_mut().set("X-Midgar-Rehearsal", &facts.to_string())?;
            Ok(response)
        }
        Err(refusal) => refusal.to_response(WorkerClock.now()),
    }
}

async fn rehearsed(env: &Env, db: &D1Database, asked: Rehearsal) -> std::result::Result<(serde_json::Value, Option<Vec<u8>>), Refusal> {
    use super::check::{Checker, Picture};
    use super::flow::{NotPainted, Painter};
    let app_id = asked.app_id.as_deref().unwrap_or("tailscode");
    let guard = policy::load(db, app_id).await?.ok_or_else(|| AppError::NotFound("This tenant has no guard".to_string()))?.guard;
    let resolution = shape_of(asked.aspect_ratio.as_deref(), asked.resolution.as_deref())?;
    let given: Vec<&str> = asked.given.iter().map(String::as_str).collect();
    let what = Asked {
        kind: if given.is_empty() { Kind::Generation } else { Kind::Edit },
        model: asked.tier(),
        words: &asked.words,
        attached: given.clone(),
        images: 1,
        resolution,
        needs: Needs::new(None, None).at(resolution),
        facts: Vec::new(),
    };
    let chain = sold(env, db, app_id, &what).await?.chain;
    let strict = Strict { safety_identifier: live::safety_identifier(app_id, "rehearsal"), passes_on_unclear: false };
    let checker = LiveChecker::open(env, app_id)?;
    let clock = || worker::Date::now().as_millis() as i64;
    let started = clock();
    let sent: Vec<Picture<'_>> = given.iter().map(|picture| Picture::Sent(picture)).collect();
    let stopped = |stop: super::check::Stop, before_ms: i64| {
        json!({ "stage": stop.stage.as_str(), "reason": stop.reason.as_str(), "clear": stop.clear, "before_ms": before_ms })
    };
    if let Some(stop) = checker.look(Some(&asked.words), &sent).await?.before(&guard) {
        return Ok((stopped(stop, clock() - started), None));
    }
    let looked = clock();
    let wanted = wanted_for(strict, &asked, resolution);
    let painter = ChainPainter { db, app_id, chain, wanted, images: 1, resolution };
    let painted = match painter.paint().await {
        Ok(painted) => painted,
        Err(NotPainted::Declined(stop)) => return Ok((stopped(stop, looked - started), None)),
        Err(NotPainted::Down) => return Err(Refusal::PainterDown),
        Err(NotPainted::Wrong(error)) => return Err(Refusal::Other(error)),
    };
    let made = clock();
    let Some(picture) = painted.pictures.into_iter().next() else {
        return Ok((stopped(super::check::Stop::by_provider(super::check::Reason::Unclear), looked - started), None));
    };
    let after = checker.look(None, &[Picture::Made(&picture)]).await?;
    let done = clock();
    if let Some(stop) = after.after(&guard) {
        return Ok((stopped(stop, looked - started), None));
    }
    let facts = json!({
        "model": painted.served_by,
        "micro_usd": painted.micro_usd,
        "bytes": picture.len(),
        "before_ms": looked - started,
        "paint_ms": made - looked,
        "after_ms": done - made,
        "scores": after.pictures,
    });
    Ok((facts, Some(picture)))
}

/// A rehearsal's words as the models are asked for them.
fn wanted_for(strict: Strict, asked: &Rehearsal, resolution: Resolution) -> Wanted {
    let (prompt, model, aspect_ratio) = (asked.words.clone(), asked.tier().to_string(), asked.aspect_ratio.clone());
    if asked.given.is_empty() {
        return Wanted::Made(UnifiedImageRequest {
            strict: Some(strict),
            prompt,
            model,
            n: Some(1),
            size: None,
            quality: None,
            background: None,
            moderation: None,
            output_compression: None,
            output_format: Some("png".to_string()),
            partial_images: None,
            user: None,
            aspect_ratio,
            resolution,
        });
    }
    Wanted::Changed(UnifiedEditRequest {
        strict: Some(strict),
        image: asked.given.clone(),
        prompt,
        mask: None,
        region: None,
        aspect_ratio,
        resolution,
        model,
        n: Some(1),
        size: None,
        quality: None,
        background: None,
        input_fidelity: None,
        output_compression: None,
        output_format: Some("png".to_string()),
        partial_images: None,
        user: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_plain_and_short_and_who_gives_none_gets_one() {
        assert_eq!(key_of(Some(" 7F3A-1.b_2 ".into())).unwrap(), "7F3A-1.b_2");
        assert_ne!(key_of(None).unwrap(), key_of(None).unwrap());
        assert_eq!(key_of(Some("  ".into())).unwrap().len(), 36);
        for bad in ["a b", "a/b", "é", &"a".repeat(81)] {
            assert!(key_of(Some(bad.to_string())).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_request_is_told_from_another_by_its_words_its_wishes_and_its_pictures() {
        let long = "A".repeat(100_000);
        let base = hash_of(&["auto", "1K"], "a pier", &[&long]);
        assert_eq!(base, hash_of(&["auto", "1K"], "a pier", &[&long]));
        let mut other = long.clone();
        other.replace_range(0..1, "B");
        assert_ne!(base, hash_of(&["auto", "1K"], "a pier", &[&other]));
        assert_ne!(base, hash_of(&["auto", "1K"], "a pier", &[&long[1..]]));
        assert_ne!(base, hash_of(&["auto", "1K"], "a pie", &[&long]));
        assert_ne!(base, hash_of(&["auto", "2K"], "a pier", &[&long]));
        assert_ne!(hash_of(&["a", "b"], "c", &[]), hash_of(&["ab", ""], "c", &[]));
        assert_ne!(hash_of(&[], "a", &["bc", "d"]), hash_of(&[], "a", &["b", "cd"]));
    }

    #[test]
    fn a_maker_has_the_name_people_know() {
        assert_eq!([maker_of("gemini-nano-banana-3"), maker_of("gpt-image-2"), maker_of("mock")], ["Google", "OpenAI", "Mock"]);
    }
}
