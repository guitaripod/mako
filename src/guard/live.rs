//! The guard's hands in the running service: OpenAI's moderation model, the tenant's models, R2, Apple's DeviceCheck, the
//! ledger and the clock. What decides anything is in the modules beside this one, which the tests run without a network;
//! this one only carries.
//!
//! A picture is megabytes and the Worker has milliseconds, so pictures cross from the module's memory to the runtime's once
//! and everything done to them after that (base64, JSON, the request body) is done by the runtime.

use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures::future::{join_all, select, Either};
use js_sys::{JsString, Uint8Array, JSON};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use wasm_bindgen::prelude::*;
use worker::{console_error, D1Database, Delay, Env, Fetch, Headers, HttpMetadata, Method, Request, RequestInit};

use super::check::{self, Checker, Findings, Picture, Reason, Scores, Stop};
use super::flow::{Clock, Desk, NotPainted, Painted, Painter, Seen, Vault};
use super::jobs::Made;
use super::lookout::Lookout;
use super::people::{self, Device};
use super::policy::{self, GuardPolicy};
use super::refusal::Refusal;
use super::shop::{Holdings, Vouch};
use crate::auth::AuthedUser;
use crate::error::AppError;
use crate::handlers::credits::{premium_midgar_id, premium_tokens};
use crate::midgar_token::Tier;
use crate::providers::chain::ChainProvider;
use crate::providers::needs::Resolution;
use crate::providers::{self, ImageProvider, ProviderResponse, Strict, UnifiedEditRequest, UnifiedImageRequest};
use crate::storekit::{LedgerEntitlement, LedgerService};
use crate::wallet::client::DoWallets;
use crate::wallet::d1::D1Exec;
use crate::{mock, spend};

const MODERATIONS_URL: &str = "https://api.openai.com/v1/moderations";

/// How long the check may take to answer before it is asked once more.
const CHECK_TIMEOUT: Duration = Duration::from_secs(12);
const CHECK_PAUSE: Duration = Duration::from_millis(400);

/// How long the ledger and Apple may take.
const ASK_TIMEOUT: Duration = Duration::from_secs(8);

/// How many larger pictures are painted beside each other, so their bytes fit into the Worker's memory together.
const LARGE_AT_ONCE: usize = 2;

#[wasm_bindgen]
extern "C" {
    type Encodable;
    #[wasm_bindgen(method, catch, js_name = toBase64)]
    fn to_base64(this: &Encodable) -> Result<JsString, JsValue>;
}

/// A picture's bytes as base64 text of the runtime.
fn encoded(bytes: &[u8]) -> JsString {
    let array = Uint8Array::from(bytes);
    match array.unchecked_ref::<Encodable>().to_base64() {
        Ok(text) => text,
        Err(_) => JsString::from(BASE64.encode(bytes)),
    }
}

/// What `work` comes to, or none when it takes longer than `limit`.
async fn within<T>(limit: Duration, work: impl std::future::Future<Output = T>) -> Option<T> {
    match select(Box::pin(work), Box::pin(Delay::from(limit))).await {
        Either::Left((done, _)) => Some(done),
        Either::Right(_) => None,
    }
}

pub struct WorkerClock;

impl Clock for WorkerClock {
    fn now(&self) -> i64 {
        (worker::Date::now().as_millis() / 1000) as i64
    }

    async fn wait(&self, seconds: i64) {
        Delay::from(Duration::from_secs(seconds.max(0) as u64)).await;
    }
}

/// Where the ops service takes news for Marcus's phone.
const NOTICE_URL: &str = "https://ops.internal/internal/cloud/notice";

/// Hands a piece of news to the ops service, which tells the phone each one once. Without its binding or the secret there
/// is nobody to tell.
pub async fn tell_phone(env: &Env, news: &super::news::News) -> Result<(), AppError> {
    let (Ok(ops), Ok(secret)) = (env.service("OPS"), env.secret(crate::internal::GUARD_SECRET)) else { return Ok(()) };
    let headers = Headers::new();
    headers.set(crate::internal::HEADER, &secret.to_string())?;
    headers.set("Content-Type", "application/json")?;
    let body = serde_json::to_string(news).map_err(|e| AppError::InternalError(e.to_string()))?;
    let mut init = RequestInit::new();
    init.with_method(Method::Post).with_headers(headers).with_body(Some(body.into()));
    let answer = ops.fetch(NOTICE_URL, Some(init)).await?;
    match answer.status_code() {
        200..=299 => Ok(()),
        status => Err(AppError::InternalError(format!("ops answered {status} to a notice"))),
    }
}

/// OpenAI's moderation model, or its stand-in in a local run.
pub enum LiveChecker {
    OpenAi { key: String },
    Mock,
}

/// Why the check said nothing.
enum Silent {
    /// It read the question and turned it down.
    Unreadable,
    Away(String),
}

impl LiveChecker {
    pub fn open(env: &Env, app_id: &str) -> Result<Self, AppError> {
        if mock::enabled(env) {
            return Ok(Self::Mock);
        }
        crate::tenant::secret_for(env, "OPENAI_API_KEY", Some(app_id))
            .map(|key| Self::OpenAi { key })
            .ok_or_else(|| AppError::InternalError("the check has no key".to_string()))
    }

    async fn ask_once(key: &str, body: &JsValue) -> Result<Scores, Silent> {
        let away = |e: worker::Error| Silent::Away(e.to_string());
        let headers = Headers::new();
        headers.set("Authorization", &format!("Bearer {key}")).map_err(away)?;
        headers.set("Content-Type", "application/json").map_err(away)?;
        let mut init = RequestInit::new();
        init.with_method(Method::Post).with_headers(headers).with_body(Some(body.clone()));
        let asked = Fetch::Request(Request::new_with_init(MODERATIONS_URL, &init).map_err(away)?);
        let mut response = asked.send().await.map_err(away)?;
        match response.status_code() {
            200 => check::read_answer(&response.text().await.map_err(away)?).map_err(|_| Silent::Away("no scores".to_string())),
            400 => Err(Silent::Unreadable),
            status => Err(Silent::Away(format!("status {status}"))),
        }
    }

    async fn ask(key: &str, body: JsValue) -> Result<Scores, Silent> {
        let mut last = Silent::Away("no answer in time".to_string());
        for attempt in 0..2 {
            if attempt > 0 {
                Delay::from(CHECK_PAUSE).await;
            }
            match within(CHECK_TIMEOUT, Self::ask_once(key, &body)).await {
                Some(Err(Silent::Away(why))) => last = Silent::Away(why),
                Some(answer) => return answer,
                None => {}
            }
        }
        Err(last)
    }

    /// The question about one picture, put together by the runtime. A sent one is quoted as JSON, because it is whatever
    /// somebody sent; one that was made is base64 written here and needs nothing but its quotes.
    fn question(picture: &Picture<'_>) -> Result<JsValue, AppError> {
        let unreadable = || AppError::BadRequest("A picture must be a PNG, a JPEG or a WebP".to_string());
        let quoted = match picture {
            Picture::Sent(sent) => {
                let payload = check::payload_of(sent);
                let mime = check::mime_of_payload(payload).ok_or_else(unreadable)?;
                JSON::stringify(&format!("data:{mime};base64,{payload}").into()).map_err(|_| unreadable())?
            }
            Picture::Made(bytes) => {
                let mime = check::mime_of(bytes).ok_or_else(|| AppError::InternalError("a model made no picture".to_string()))?;
                JsString::from(format!("\"data:{mime};base64,").as_str()).concat(&encoded(bytes)).concat(&JsString::from("\""))
            }
        };
        let [before, after] = check::AROUND_PICTURE;
        Ok(JsString::from(before).concat(&quoted).concat(&JsString::from(after)).into())
    }
}

/// What the check's silence is to the request: a sent picture it cannot read is the sender's, everything else is an
/// outage.
fn silence(silent: Silent, was_sent: bool) -> AppError {
    match silent {
        Silent::Unreadable if was_sent => AppError::BadRequest("One of the pictures could not be read".to_string()),
        Silent::Unreadable => AppError::InternalError("the check could not read what was made".to_string()),
        Silent::Away(why) => {
            console_error!("the picture check is out of reach: {}", why);
            AppError::InternalError("the check is out of reach".to_string())
        }
    }
}

impl Checker for LiveChecker {
    async fn look(&self, words: Option<&str>, pictures: &[Picture<'_>]) -> Result<Findings, AppError> {
        let key = match self {
            Self::OpenAi { key } => key.as_str(),
            Self::Mock => return mock_look(words, pictures),
        };
        let said = async {
            match words {
                Some(words) => {
                    let body = JsValue::from_str(&check::words_body(words));
                    Self::ask(key, body).await.map(Some).map_err(|silent| silence(silent, false))
                }
                None => Ok(None),
            }
        };
        let seen = join_all(pictures.iter().map(|picture| async move {
            let was_sent = matches!(picture, Picture::Sent(_));
            Self::ask(key, Self::question(picture)?).await.map_err(|silent| silence(silent, was_sent))
        }));
        let (words, pictures) = futures::join!(said, seen);
        Ok(Findings { words: words?, pictures: pictures.into_iter().collect::<Result<Vec<_>, _>>()? })
    }
}

fn mock_look(words: Option<&str>, pictures: &[Picture<'_>]) -> Result<Findings, AppError> {
    let look = |picture: &Picture<'_>| match picture {
        Picture::Made(bytes) => mock::scores_of_picture(bytes),
        Picture::Sent(sent) => {
            let bytes = BASE64.decode(check::payload_of(sent)).ok().filter(|bytes| check::mime_of(bytes).is_some());
            mock::scores_of_picture(&bytes.ok_or_else(|| AppError::BadRequest("One of the pictures could not be read".to_string()))?)
        }
    };
    Ok(Findings { words: words.map(mock::scores_of_words).transpose()?, pictures: pictures.iter().map(look).collect::<Result<_, _>>()? })
}

/// What the models are asked for: one picture, asked for as often as pictures are wanted.
pub enum Wanted {
    Made(UnifiedImageRequest),
    Changed(UnifiedEditRequest),
}

/// The tenant's models in their order. Nothing they draw on the way is shown: a sketch has not been looked at.
pub struct ChainPainter<'a> {
    pub db: &'a D1Database,
    pub app_id: &'a str,
    pub chain: ChainProvider,
    pub wanted: Wanted,
    pub images: u32,
    pub resolution: Resolution,
}

impl ChainPainter<'_> {
    async fn one(&self) -> Result<ProviderResponse, AppError> {
        match &self.wanted {
            Wanted::Made(request) => self.chain.generate_image(request, None).await,
            Wanted::Changed(request) => self.chain.edit_image(request, None).await,
        }
        .map_err(AppError::from)
    }

    /// Counts what one answer cost under its provider's name, beside the guard's own ceilings.
    async fn cost_of(&self, answer: &ProviderResponse) -> i64 {
        let model = answer.served_by.as_deref().unwrap_or_default();
        let (provider, made) = (providers::provider_name(model), answer.images.len() as u32);
        spend::count_images(self.db, self.app_id, provider, model, made, self.resolution, answer.usage.as_ref()).await;
        spend::image_micro_usd(provider, model, made, self.resolution, answer.usage.as_ref()) as i64
    }
}

impl Painter for ChainPainter<'_> {
    async fn paint(&self) -> Result<Painted, NotPainted> {
        let at_once = if self.resolution.is_larger() { LARGE_AT_ONCE } else { self.images as usize };
        let mut answers = Vec::new();
        while answers.len() < self.images as usize {
            let more = at_once.min(self.images as usize - answers.len());
            answers.extend(join_all((0..more).map(|_| self.one())).await);
        }
        let mut micro_usd = 0;
        for answer in answers.iter().flatten() {
            micro_usd += self.cost_of(answer).await;
        }
        painted(answers, micro_usd)
    }
}

/// What several answers come to together: the pictures there are, or the error that says most about the request.
fn painted(answers: Vec<Result<ProviderResponse, AppError>>, micro_usd: i64) -> Result<Painted, NotPainted> {
    let mut all = Painted { pictures: Vec::new(), served_by: String::new(), micro_usd };
    let mut errors = Vec::new();
    for answer in answers {
        match answer {
            Ok(answer) => {
                if all.served_by.is_empty() {
                    all.served_by = answer.served_by.unwrap_or_default();
                }
                all.pictures.extend(answer.images.into_iter().map(|image| image.data));
            }
            Err(e) => errors.push(e),
        }
    }
    match errors.into_iter().map(said_of).max_by_key(weight) {
        Some(error) if all.pictures.is_empty() => Err(error),
        _ => Ok(all),
    }
}

fn said_of(error: AppError) -> NotPainted {
    match error {
        AppError::Declined(reason) => NotPainted::Declined(Stop::by_provider(Reason::parse(&reason).unwrap_or(Reason::Provider))),
        AppError::BadRequest(_) => NotPainted::Wrong(error),
        other => {
            #[cfg(target_arch = "wasm32")]
            console_error!("no model painted: {:?}", other);
            #[cfg(not(target_arch = "wasm32"))]
            let _ = other;
            NotPainted::Down
        }
    }
}

/// How much an error says about the request: a named rule most, a model that made nothing and gave no reason least.
fn weight(error: &NotPainted) -> u8 {
    match error {
        NotPainted::Declined(stop) if stop.reason != Reason::Unclear => 3,
        NotPainted::Wrong(_) => 2,
        NotPainted::Down => 1,
        NotPainted::Declined(_) => 0,
    }
}

/// R2, with a row for each picture that the purge goes by.
pub struct R2Vault<'a> {
    pub env: &'a Env,
    pub db: &'a D1Database,
    pub app_id: &'a str,
    pub user_id: &'a str,
    pub resolution: Resolution,
    pub keep_hours: i64,
    pub now: i64,
}

/// The start of a kept picture's key, by which it is served to nobody's cache.
pub const KEPT: &str = "kept-";

/// A fresh key for a picture that waits to be collected. It names nobody and cannot be guessed.
fn kept_key(id: &str, mime: &str) -> String {
    let extension = match mime {
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        _ => "png",
    };
    format!("{KEPT}{}/{id}.{extension}", Uuid::new_v4().simple())
}

fn rfc3339(at: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(at, 0).unwrap_or_default().to_rfc3339()
}

impl R2Vault<'_> {
    async fn note(&self, made: &Made, served_by: &str) -> Result<(), AppError> {
        let params = [
            made.id.as_str().into(),
            self.app_id.into(),
            self.user_id.into(),
            made.r2_key.as_str().into(),
            providers::provider_name(served_by).into(),
            served_by.into(),
            self.resolution.name().into(),
            rfc3339(self.now).as_str().into(),
            rfc3339(self.now + self.keep_hours * 3600).as_str().into(),
        ];
        D1Exec::exec(
            self.db,
            "INSERT INTO stored_images
               (id, app_id, user_id, r2_key, prompt, provider, model, size, quality, created_at, expires_at, cost_cents, credits_charged, is_public)
             VALUES (?1, ?2, ?3, ?4, '', ?5, ?6, ?7, '', ?8, ?9, 0, 0, 0)",
            &params,
        )
        .await
        .map(|_| ())
    }

    async fn put(&self, bytes: Vec<u8>, served_by: &str) -> Result<Made, AppError> {
        let mime = check::mime_of(&bytes).unwrap_or("image/png");
        let id = Uuid::new_v4().to_string();
        let made = Made { r2_key: kept_key(&id, mime), id };
        self.note(&made, served_by).await?;
        let metadata = HttpMetadata { content_type: Some(mime.to_string()), ..HttpMetadata::default() };
        self.env.bucket("IMAGES")?.put(&made.r2_key, bytes).http_metadata(metadata).execute().await?;
        Ok(made)
    }
}

impl Vault for R2Vault<'_> {
    async fn keep(&self, pictures: Vec<Vec<u8>>, served_by: &str) -> Result<Vec<Made>, AppError> {
        let mut kept = Vec::new();
        for bytes in pictures {
            match self.put(bytes, served_by).await {
                Ok(made) => kept.push(made),
                Err(e) => {
                    self.delete(&kept).await;
                    return Err(e);
                }
            }
        }
        Ok(kept)
    }

    async fn delete(&self, made: &[Made]) {
        for picture in made {
            if let Err(e) = delete_kept(self.env, self.db, picture).await {
                console_error!("a kept picture could not be deleted and waits for the purge: {:?}", e);
            }
        }
    }
}

/// Deletes one kept picture, the file before its row, so what fails halfway is found by the purge.
pub async fn delete_kept(env: &Env, db: &D1Database, picture: &Made) -> Result<(), AppError> {
    env.bucket("IMAGES")?.delete(&picture.r2_key).await?;
    let row = [picture.id.as_str().into(), picture.r2_key.as_str().into()];
    D1Exec::exec(db, "DELETE FROM stored_images WHERE id = ?1 AND r2_key = ?2", &row).await?;
    Ok(())
}

/// The header a client sends its DeviceCheck token in.
pub const DEVICE_HEADER: &str = "X-Midgar-Device-Token";

/// Apple's two bits for the device a request comes from. The second says that it was shut out for good, for every app of
/// mine; the first is a free start's and stays as it is.
pub struct AppleDesk<'a> {
    pub env: &'a Env,
    pub token: Option<String>,
}

#[cfg(not(target_os = "windows"))]
impl AppleDesk<'_> {
    async fn bits(&self, token: &str) -> Result<(crate::device_check::DeviceCheckConfig, &'static str, String, crate::device_bits::BitState), Seen> {
        let config = crate::device_check::DeviceCheckConfig::load(self.env).map_err(|_| Seen::Unanswered)?;
        let jwt = config.sign_jwt().map_err(|_| Seen::Unanswered)?;
        let host = config.validate_device(&jwt, token).await.map_err(|e| match e {
            AppError::BadRequest(_) => Seen::Unnamed,
            _ => Seen::Unanswered,
        })?;
        let state = config.read_bits(host, &jwt, token).await.ok_or(Seen::Unanswered)?;
        Ok((config, host, jwt, state))
    }

    async fn write(&self, token: &str, device: Device) -> bool {
        let Ok((config, host, jwt, state)) = self.bits(token).await else { return false };
        let is_shut = device == Device::Shut;
        state.bit1 == is_shut || config.write_bits(host, &jwt, token, (state.bit0, is_shut)).await
    }
}

impl Desk for AppleDesk<'_> {
    async fn look(&self) -> Seen {
        let Some(token) = &self.token else { return Seen::Unnamed };
        if mock::enabled(self.env) {
            return mock_device(token);
        }
        match within(ASK_TIMEOUT, self.bits(token)).await {
            Some(Ok((_, _, _, state))) => Seen::Device(if state.bit1 { Device::Shut } else { Device::Clear }),
            Some(Err(seen)) => seen,
            None => Seen::Unanswered,
        }
    }

    async fn mark(&self, device: Device) -> bool {
        let Some(token) = &self.token else { return false };
        if mock::enabled(self.env) {
            return matches!(mock_device(token), Seen::Device(_));
        }
        within(ASK_TIMEOUT, self.write(token, device)).await.unwrap_or(false)
    }
}

/// The tokens a local run uses in place of Apple's.
fn mock_device(token: &str) -> Seen {
    match token {
        "mock-clear" => Seen::Device(Device::Clear),
        "mock-shut" => Seen::Device(Device::Shut),
        "mock-away" => Seen::Unanswered,
        _ => Seen::Unnamed,
    }
}

/// What the ledger says the caller holds.
pub struct LedgerHoldings<'a> {
    pub env: &'a Env,
    pub auth: &'a AuthedUser,
}

impl Holdings for LedgerHoldings<'_> {
    async fn held(&self, environment: &str) -> Result<Vec<LedgerEntitlement>, AppError> {
        let away = |why: String| AppError::InternalError(format!("the ledger did not say what is held: {why}"));
        let Some(midgar_id) = premium_midgar_id(self.auth) else { return Ok(Vec::new()) };
        let ledger = LedgerService::open(self.env).map_err(|e| away(format!("{e:?}")))?;
        let tokens = premium_tokens(&self.auth.user_id, midgar_id);
        within(ASK_TIMEOUT, ledger.entitlements(midgar_id, environment, &tokens))
            .await
            .ok_or_else(|| away("no answer in time".to_string()))?
            .map_err(|e| away(format!("{e:?}")))
    }
}

/// What is known of the device behind the caller's Midgar token.
pub struct TokenVouch<'a> {
    pub env: &'a Env,
    pub auth: &'a AuthedUser,
}

impl Vouch for TokenVouch<'_> {
    /// A development key counts in a local run only: anybody with Xcode has one.
    fn is_attested(&self) -> bool {
        match self.auth.midgar.as_ref().map(|caller| caller.tier) {
            Some(Tier::AppAttest) => true,
            Some(Tier::Development) => mock::enabled(self.env),
            _ => false,
        }
    }

    async fn keys_lately(&self) -> Option<u32> {
        let caller = self.auth.midgar.as_ref()?;
        let identity = crate::wallet::target::IdentityService::open(self.env).ok()?;
        let work = async {
            let receipt = identity.receipt(&caller.midgar_id, &self.auth.app_id).await?;
            #[cfg(not(target_os = "windows"))]
            return crate::app_attest::keys_lately(self.env, &receipt).await;
            #[cfg(target_os = "windows")]
            return None;
        };
        within(ASK_TIMEOUT, work).await.flatten()
    }
}

/// The wallets, where the Worker has them.
pub fn wallets(env: &Env) -> Option<DoWallets> {
    env.durable_object("WALLET").ok().map(DoWallets)
}

/// The checks around one request of a tenant that has them (`lookout`), with the hands they reach the world through.
pub struct Watch<'a> {
    db: &'a D1Database,
    policy: GuardPolicy,
    checker: LiveChecker,
    desk: AppleDesk<'a>,
    app_id: &'a str,
    person: String,
    id: String,
}

impl<'a> Watch<'a> {
    /// The checks of the caller's tenant once the caller may ask at all, or none for a tenant without them. Checks that
    /// cannot be read are a closed door.
    pub async fn open(req: &Request, env: &'a Env, db: &'a D1Database, auth: &'a AuthedUser) -> Result<Option<Watch<'a>>, Refusal> {
        let policy = policy::checks(db, &auth.app_id).await.map_err(|e| {
            console_error!("a tenant's checks cannot be read: {:?}", e);
            Refusal::Unavailable
        })?;
        let Some(policy) = policy else { return Ok(None) };
        let watch = Self {
            db,
            policy,
            checker: LiveChecker::open(env, &auth.app_id)?,
            desk: AppleDesk { env, token: super::door::device_token(req) },
            app_id: &auth.app_id,
            person: people::person_of(&auth.account),
            id: Uuid::new_v4().to_string(),
        };
        watch.lookout().admit().await?;
        Ok(Some(watch))
    }

    pub fn lookout(&self) -> Lookout<'_, D1Database, LiveChecker, AppleDesk<'a>> {
        Lookout {
            db: self.db,
            checker: &self.checker,
            desk: &self.desk,
            policy: &self.policy,
            app_id: self.app_id,
            person: &self.person,
            id: &self.id,
            now: WorkerClock.now(),
        }
    }

    /// How the models are asked: every filter on, and a rule they name is the answer.
    pub fn strict(&self) -> Strict {
        Strict { safety_identifier: safety_identifier(self.app_id, &self.person), passes_on_unclear: true }
    }
}

/// The name OpenAI knows a person by: one that says nothing about them and is the same every time.
pub fn safety_identifier(app_id: &str, person: &str) -> String {
    hex::encode(Sha256::digest(format!("midgar:{app_id}:{person}").as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ImageBytes;

    fn picture() -> Result<ProviderResponse, AppError> {
        let images = vec![ImageBytes { data: vec![1], format: "png".into() }];
        Ok(ProviderResponse { images, usage: None, revised_prompts: vec![], served_by: Some("gemini-nano-banana-3".into()) })
    }

    fn declined(reason: &str) -> Result<ProviderResponse, AppError> {
        Err(AppError::Declined(reason.into()))
    }

    fn down() -> Result<ProviderResponse, AppError> {
        Err(AppError::InternalError("status 503".into()))
    }

    #[test]
    fn one_picture_of_four_is_a_picture() {
        let some = painted(vec![declined("provider"), picture(), down(), picture()], 7).unwrap();
        assert_eq!((some.pictures.len(), some.served_by.as_str(), some.micro_usd), (2, "gemini-nano-banana-3", 7));
    }

    #[test]
    fn without_a_picture_the_error_that_says_most_is_told() {
        let told = |answers| match painted(answers, 0).unwrap_err() {
            NotPainted::Declined(stop) => stop.reason.as_str().to_string(),
            NotPainted::Down => "down".to_string(),
            NotPainted::Wrong(_) => "wrong".to_string(),
        };
        assert_eq!(told(vec![down(), declined("copy"), declined("unclear")]), "copy");
        assert_eq!(told(vec![declined("unclear"), down()]), "down");
        assert_eq!(told(vec![declined("unclear")]), "unclear");
        assert_eq!(told(vec![Err(AppError::BadRequest("size".into())), down()]), "wrong");
        assert_eq!(told(vec![declined("something new")]), "provider");
    }

    #[test]
    fn a_kept_pictures_address_names_nobody_and_is_new_every_time() {
        let (first, second) = (kept_key("id", "image/jpeg"), kept_key("id", "image/jpeg"));
        assert!(first.starts_with(KEPT) && first.ends_with("/id.jpg"));
        assert_ne!(first, second);
        assert!(kept_key("id", "image/png").ends_with("/id.png"));
    }

    #[test]
    fn a_person_has_one_name_at_openai_for_each_app_and_it_is_not_their_own() {
        let name = safety_identifier("tailscode", "0f3ab5c0-0000-4000-8000-000000000001");
        assert_eq!(name.len(), 64);
        assert_eq!(name, safety_identifier("tailscode", "0f3ab5c0-0000-4000-8000-000000000001"));
        assert_ne!(name, safety_identifier("pixie", "0f3ab5c0-0000-4000-8000-000000000001"));
        assert!(!name.contains("0f3ab5c0"));
    }
}
