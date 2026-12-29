//! A guarded picture from the request to the answer. The walls stand in this order: the shape of the request, what the
//! name already stands for, the device, a closing, the consent, one at a time, how many lately, the day's money, the
//! balance, the check of what goes in, the model's own filter, the check of what comes out. What is taken is taken before
//! a model is asked. Whatever ends early gives everything back and says why; whatever is not known is a no.

use chrono::{DateTime, Utc};
use futures::future::{select, Either};

use super::bank::{self, Helping};
use super::ceilings::{self, Class};
use super::check::{Checker, Picture, Stop};
use super::jobs::{self, Ask, Begun, End, Finish, Job, JobRef, Made};
use super::people::{self, Device, Person};
use super::policy::{GuardPolicy, Tenant};
use super::purse::{Purse, Totals};
use super::refusal::Refusal;
use super::strikes::{self, Closing, DAY, EVERYWHERE};
use crate::error::AppError;
use crate::wallet::d1::D1Exec;

/// The time, and a way to wait for some to pass.
#[allow(async_fn_in_trait)]
pub trait Clock {
    fn now(&self) -> i64;
    async fn wait(&self, seconds: i64);
}

/// What a model made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Painted {
    pub pictures: Vec<Vec<u8>>,
    pub served_by: String,
    pub micro_usd: i64,
}

/// Why a model made nothing.
#[derive(Debug)]
pub enum NotPainted {
    /// It declined, which ends the request: no other model is asked for what one has refused.
    Declined(Stop),
    /// No model could be reached.
    Down,
    /// The request itself is wrong.
    Wrong(AppError),
}

/// What a declined request costs me all the same, a few thousand words of reading at most.
const DECLINED_MICRO_USD: i64 = 2_000;

/// Whoever paints: the tenant's models in their order, in the mode that names a refusal.
#[allow(async_fn_in_trait)]
pub trait Painter {
    async fn paint(&self) -> Result<Painted, NotPainted>;
}

/// Where finished pictures wait to be collected.
#[allow(async_fn_in_trait)]
pub trait Vault {
    /// Keeps the pictures for the tenant's hours. What it writes down first is deleted by itself when the rest fails.
    async fn keep(&self, pictures: Vec<Vec<u8>>, served_by: &str) -> Result<Vec<Made>, AppError>;
    async fn delete(&self, made: &[Made]);
}

/// What Apple says about the device a request comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Device(Device),
    /// The request carries nothing to ask with.
    Unnamed,
    /// Apple does not answer.
    Unanswered,
}

#[allow(async_fn_in_trait)]
pub trait Desk {
    async fn look(&self) -> Seen;
    /// Writes on the device itself whether it is shut out. False when that could not be done now.
    async fn mark(&self, device: Device) -> bool;
}

/// What a person has beside their wallet, brought up to date. It gives the free start and a single payment's pictures
/// to the wallet on the way.
#[allow(async_fn_in_trait)]
pub trait Shop {
    async fn helpings(&self, person: &Person) -> Result<Vec<Helping>, AppError>;
}

/// A guarded request.
#[derive(Debug, Clone, Copy)]
pub struct Order<'a> {
    pub tenant: &'a Tenant,
    pub ask: Ask<'a>,
    pub words: &'a str,
    /// Every picture that comes along, a mask among them, as the client sent it.
    pub attached: &'a [&'a str],
    /// Whether the picture is of the Max tier, which has a free start of its own.
    pub is_max: bool,
    /// What one picture of the balance is in credits.
    pub credits_each: i64,
    /// What the pictures may cost me at most, before the model has said.
    pub micro_usd: i64,
}

/// The hands a request works with.
pub struct Hands<'a, D, P, C, S, V, A, K, T> {
    pub db: &'a D,
    pub purse: &'a P,
    pub checker: &'a C,
    pub shop: &'a S,
    pub vault: &'a V,
    pub painter: &'a A,
    pub desk: &'a K,
    pub clock: &'a T,
}

/// How a picture is paid for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Funding {
    /// The helping used and how many of it.
    pub helping: Option<(Helping, i64)>,
    pub credits: i64,
    pub class: Class,
}

/// Plans the payment: one helping before the wallet, the first that covers all of it or else the first with something left,
/// so nothing is split more than once. None when there is too little of everything.
pub fn plan_funding(units: i64, credits_each: i64, helpings: &[Helping], totals: Totals, person: &Person) -> Option<Funding> {
    let helping = helpings.iter().find(|helping| helping.left >= units).or_else(|| helpings.iter().find(|helping| helping.left > 0));
    let from_helping = helping.map_or(0, |helping| helping.left.min(units));
    let credits = (units - from_helping) * credits_each;
    if totals.balance < credits {
        return None;
    }
    let class = if credits > 0 { class_of_wallet(totals, person) } else { helping.map_or(Class::Free, class_of_helping) };
    let class = if helping.is_some_and(|helping| helping.sandbox) && from_helping > 0 { Class::Sandbox } else { class };
    Some(Funding { helping: helping.filter(|_| from_helping > 0).map(|helping| (helping.clone(), from_helping)), credits, class })
}

/// Whose money the next picture of somebody would be, and whether it is a Max one: an ordinary picture where they have one,
/// and otherwise the free Max one, which is all that somebody new has.
pub fn next_class(credits_each: i64, helpings: &[Helping], totals: Totals, person: &Person, has_free_max: bool) -> Option<(Class, bool)> {
    let ordinary = plan_funding(1, credits_each, helpings, totals, person).map(|funding| (funding.class, false));
    ordinary.or(has_free_max.then_some((Class::Free, true)))
}

fn class_of_helping(helping: &Helping) -> Class {
    match (helping.sandbox, helping.free) {
        (true, _) => Class::Sandbox,
        (_, true) => Class::Free,
        _ => Class::Given,
    }
}

/// What credits count as: those from purchases that cost nothing go first, then whoever ever really bought some spends
/// bought ones.
pub fn class_of_wallet(totals: Totals, person: &Person) -> Class {
    if person.sandbox_left > 0 {
        Class::Sandbox
    } else if totals.purchased > person.sandbox_all {
        Class::Bought
    } else if person.paid_once {
        Class::Given
    } else {
        Class::Free
    }
}

/// The next midnight in UTC, when a day's ceilings start over.
pub fn next_day(now: i64) -> i64 {
    now - now.rem_euclid(DAY) + DAY
}

pub fn day(now: i64) -> String {
    crate::spend::day_of(DateTime::<Utc>::from_timestamp(now, 0).unwrap_or_default())
}

/// Why a started picture ends without one, and what it cost me all the same.
struct Trouble {
    refusal: Refusal,
    micro_usd: i64,
}

impl From<Refusal> for Trouble {
    fn from(refusal: Refusal) -> Self {
        Self { refusal, micro_usd: 0 }
    }
}

impl From<AppError> for Trouble {
    fn from(error: AppError) -> Self {
        Refusal::from(error).into()
    }
}

/// The answer a name already has: the picture, or the refusal it stands for.
fn answer(begun: Begun) -> Result<Job, Refusal> {
    match begun {
        Begun::Done(job) if job.pictures.is_empty() => Err(Refusal::Gone),
        Begun::Done(job) => Ok(job),
        Begun::Refused(job) => Err(Refusal::Stopped(Stop::by_provider(strikes::reason_of(job.reason.as_deref())))),
        Begun::Started(_) | Begun::StillPainting => Err(Refusal::StillPainting),
        Begun::AlreadyPainting => Err(Refusal::AlreadyPainting),
        Begun::KeyReused => Err(Refusal::KeyReused),
    }
}

/// Tells the log of something the sweep has to finish. The tests run where there is no log.
pub(super) fn note_fault(what: &str, error: &AppError) {
    #[cfg(target_arch = "wasm32")]
    worker::console_error!("{}: {:?}", what, error);
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (what, error);
}

fn wrong(message: String) -> Refusal {
    Refusal::Other(AppError::BadRequest(message))
}

/// Asks Apple about the device when nobody has or it was long ago, and writes on it what was still to be written. A
/// device that was shut out shuts out whoever holds it now. A device known lately is not asked about again.
pub(super) async fn look_at_device(db: &impl D1Exec, desk: &impl Desk, app_id: &str, name: &str, person: &Person, now: i64) -> Result<Seen, AppError> {
    if let Some(known) = person.device.filter(|_| person.device_is_known(now)) {
        return Ok(Seen::Device(known));
    }
    if let Some(wanted) = person.device_wanted {
        if desk.mark(wanted).await {
            people::saw_device(db, app_id, name, wanted, now).await?;
        }
        return Ok(Seen::Device(wanted));
    }
    let seen = desk.look().await;
    if let Seen::Device(device) = seen {
        if device == Device::Shut {
            let closing = Closing { app_id: EVERYWHERE.to_string(), until: None, for_good: true, reason: strikes::BY_DEVICE.to_string() };
            strikes::shut(db, name, &closing, strikes::BY_DEVICE, now).await?;
        }
        people::saw_device(db, app_id, name, device, now).await?;
    }
    Ok(seen)
}

/// Shuts somebody out when a refusal that was written down is one too many, on the device too when it is for good.
pub(super) async fn count_against(
    db: &impl D1Exec,
    desk: &impl Desk,
    guard: &GuardPolicy,
    app_id: &str,
    person: &str,
    stop: &Stop,
    now: i64,
) -> Result<(), AppError> {
    let count = strikes::count(db, app_id, person, now).await?;
    let Some(closing) = strikes::verdict(app_id, stop, count, guard.strikes, now) else { return Ok(()) };
    strikes::shut(db, person, &closing, strikes::BY_GUARD, now).await?;
    if closing.for_good && guard.device {
        people::want_device(db, app_id, person, Device::Shut).await?;
        if desk.mark(Device::Shut).await {
            people::saw_device(db, app_id, person, Device::Shut, now).await?;
        }
    }
    Ok(())
}

impl<D: D1Exec, P: Purse, C: Checker, S: Shop, V: Vault, A: Painter, K: Desk, T: Clock> Hands<'_, D, P, C, S, V, A, K, T> {
    /// Paints a picture, or answers with the one this name already stands for.
    pub async fn run(&self, order: &Order<'_>) -> Result<Job, Refusal> {
        let guard = &order.tenant.guard;
        self.check_shape(order)?;
        if let Some(standing) = jobs::standing(self.db, &order.ask, self.clock.now()).await? {
            return answer(standing);
        }
        if !guard.is_open_to(order.ask.person) {
            return Err(Refusal::PainterDown);
        }
        let person = self.admit(order).await?;
        let begun = jobs::begin(self.db, self.purse, &order.ask, self.clock.now()).await?;
        let Begun::Started(attempt) = begun else {
            return answer(begun);
        };
        let job = JobRef { app_id: order.ask.app_id, person: order.ask.person, key: order.ask.key, attempt };
        match self.work(order, &person, &job).await {
            Ok(()) => {}
            Err(trouble) => return Err(self.close(order, &job, trouble).await),
        }
        if let Err(e) = jobs::give_back(self.db, self.purse, &job).await {
            note_fault("a finished picture is still to be settled", &e);
        }
        jobs::find(self.db, job.app_id, job.person, job.key).await?.ok_or(Refusal::Unavailable)
    }

    fn check_shape(&self, order: &Order<'_>) -> Result<(), Refusal> {
        let guard = &order.tenant.guard;
        if order.ask.images == 0 || order.ask.images > u32::from(guard.pictures) {
            return Err(wrong(format!("One request makes at most {} pictures", guard.pictures)));
        }
        if order.attached.len() > guard.inputs {
            return Err(wrong(format!("One request takes at most {} pictures", guard.inputs)));
        }
        if order.attached.iter().map(|picture| picture.len()).sum::<usize>() > guard.attached_bytes {
            return Err(wrong("The attached pictures are too large".to_string()));
        }
        if order.words.trim().is_empty() || order.words.chars().count() > guard.characters {
            return Err(wrong(format!("The words are missing or longer than {} characters", guard.characters)));
        }
        Ok(())
    }

    /// Everything that is asked about the person before anything is taken on.
    async fn admit(&self, order: &Order<'_>) -> Result<Person, Refusal> {
        let (app_id, name) = (order.ask.app_id, order.ask.person);
        let person = people::read(self.db, app_id, name).await?;
        self.know_device(order, &person).await?;
        if let Some(closing) = strikes::closing(self.db, app_id, name, self.clock.now()).await? {
            return Err(Refusal::Closed { until: closing.until, reason: closing.reason });
        }
        if person.consent < order.tenant.guard.consent {
            return Err(Refusal::ConsentNeeded { version: order.tenant.guard.consent });
        }
        Ok(person)
    }

    /// A device that Apple cannot be asked about is let in only when it was seen before.
    async fn know_device(&self, order: &Order<'_>, person: &Person) -> Result<(), Refusal> {
        if !order.tenant.guard.device {
            return Ok(());
        }
        let seen = look_at_device(self.db, self.desk, order.ask.app_id, order.ask.person, person, self.clock.now()).await?;
        match seen {
            Seen::Unnamed if person.device.is_none() => Err(Refusal::DeviceUnknown),
            Seen::Unanswered if person.device.is_none() => Err(Refusal::Unavailable),
            _ => Ok(()),
        }
    }

    /// Everything between the row's opening and its closing.
    async fn work(&self, order: &Order<'_>, person: &Person, job: &JobRef<'_>) -> Result<(), Trouble> {
        let guard = &order.tenant.guard;
        let units = order.ask.units();
        let lately = jobs::lately(self.db, job.app_id, job.person, self.clock.now()).await?;
        if lately.hour.images > guard.hourly {
            return Err(Refusal::TooMany { until: lately.hour.first_at + 3600 }.into());
        }
        if lately.day.images > guard.daily {
            return Err(Refusal::TooMany { until: lately.day.first_at + DAY }.into());
        }

        let mut helpings = self.shop.helpings(person).await?;
        helpings.retain(|helping| order.is_max || !helping.for_max);
        let person = &people::read(self.db, job.app_id, job.person).await?;
        let totals = self.purse.totals().await?;
        let short = Refusal::Short { balance: totals.balance.clamp(0, i64::from(i32::MAX)) as i32 };
        let Some(funding) = plan_funding(units, order.credits_each, &helpings, totals, person) else { return Err(short.into()) };
        if funding.class == Class::Sandbox && lately.sandbox_day.images + i64::from(order.ask.images) > guard.sandbox_daily {
            return Err(Refusal::TooMany { until: lately.sandbox_day.first_at + DAY }.into());
        }

        self.take(order, job, &funding, short).await?;
        let sent: Vec<Picture<'_>> = order.attached.iter().map(|picture| Picture::Sent(picture)).collect();
        if let Some(stop) = self.checker.look(Some(order.words), &sent).await?.before(guard) {
            return Err(Refusal::Stopped(stop).into());
        }

        let mut painted = self.paint(job).await?;
        painted.pictures.truncate(order.ask.images as usize);
        let cost = painted.micro_usd;
        let costly = |refusal: Refusal| Trouble { refusal, micro_usd: cost };
        let made: Vec<Picture<'_>> = painted.pictures.iter().map(|picture| Picture::Made(picture)).collect();
        if let Some(stop) = self.checker.look(None, &made).await.map_err(|_| costly(Refusal::Unavailable))?.after(guard) {
            return Err(costly(Refusal::Stopped(stop)));
        }

        let served_by = painted.served_by;
        let made = self.vault.keep(painted.pictures, &served_by).await.map_err(|_| costly(Refusal::Unavailable))?;
        let used = made.len() as i64 * units / i64::from(order.ask.images);
        let from_helping = funding.helping.as_ref().map_or(0, |(_, taken)| *taken);
        let bank_used = used.min(from_helping);
        let credits_used = (used - bank_used) * order.credits_each;
        let finish = Finish {
            made: &made,
            units: used,
            micro_usd: cost,
            served_by: &served_by,
            bank_left: from_helping - bank_used,
            credits_left: funding.credits - credits_used,
            sandbox_used: if funding.class == Class::Sandbox { credits_used } else { 0 },
        };
        if jobs::finish(self.db, job, &finish, self.clock.now()).await.map_err(|_| costly(Refusal::Unavailable))? {
            return Ok(());
        }
        self.vault.delete(&made).await;
        Err(costly(Refusal::Unavailable))
    }

    /// Takes the day's money, the helping and the credits, in that order, so a full day takes nothing from anybody.
    async fn take(&self, order: &Order<'_>, job: &JobRef<'_>, funding: &Funding, short: Refusal) -> Result<(), Trouble> {
        let now = self.clock.now();
        if !ceilings::reserve(self.db, job, funding.class, order.micro_usd, &day(now), &order.tenant.guard.ceilings).await? {
            return Err(Refusal::Full { until: next_day(now) }.into());
        }
        if let Some((helping, units)) = &funding.helping {
            if !bank::hold(self.db, job, helping, *units).await? {
                return Err(short.into());
            }
        }
        let description = if order.ask.images == 1 { "1 picture".to_string() } else { format!("{} pictures", order.ask.images) };
        if !jobs::hold_credits(self.db, self.purse, job, funding.credits, &description).await? {
            return Err(Refusal::Unavailable.into());
        }
        if !jobs::renew(self.db, job, self.clock.now()).await? {
            return Err(Refusal::Unavailable.into());
        }
        Ok(())
    }

    /// Asks the model, saying every minute that the picture is still worked on. A row that was taken for lost ends it.
    async fn paint(&self, job: &JobRef<'_>) -> Result<Painted, Trouble> {
        let mut painting = Box::pin(self.painter.paint());
        let painted = loop {
            let waiting = Box::pin(self.clock.wait(jobs::HEARTBEAT));
            match select(painting, waiting).await {
                Either::Left((painted, _)) => break painted,
                Either::Right((_, still)) => {
                    if let Ok(false) = jobs::renew(self.db, job, self.clock.now()).await {
                        return Err(Refusal::Unavailable.into());
                    }
                    painting = still;
                }
            }
        };
        match painted {
            Ok(painted) if painted.pictures.is_empty() => {
                Err(Trouble { refusal: Refusal::Stopped(Stop::by_provider(super::check::Reason::Unclear)), micro_usd: painted.micro_usd })
            }
            Ok(painted) => Ok(painted),
            Err(NotPainted::Declined(stop)) => Err(Trouble { refusal: Refusal::Stopped(stop), micro_usd: DECLINED_MICRO_USD }),
            Err(NotPainted::Down) => Err(Refusal::PainterDown.into()),
            Err(NotPainted::Wrong(error)) => Err(Refusal::Other(error).into()),
        }
    }

    /// Closes a picture that came to nothing, gives back what it held and counts a refusal against the person. What
    /// cannot be written now is found by the sweep; the answer stays what it was.
    async fn close(&self, order: &Order<'_>, job: &JobRef<'_>, trouble: Trouble) -> Refusal {
        let now = self.clock.now();
        let end = match &trouble.refusal {
            Refusal::Stopped(stop) => End::Refused(stop),
            other => End::Failed(other.told().code),
        };
        let closed = match jobs::stop(self.db, job, end, trouble.micro_usd, now).await {
            Ok(_) => jobs::give_back(self.db, self.purse, job).await,
            Err(e) => Err(e),
        };
        if let Err(e) = closed {
            note_fault("a picture that came to nothing is still to be settled", &e);
        }
        if let Refusal::Stopped(stop) = &trouble.refusal {
            let (app_id, person) = (order.ask.app_id, order.ask.person);
            if let Err(e) = count_against(self.db, self.desk, &order.tenant.guard, app_id, person, stop, now).await {
                note_fault("a refusal was not counted", &e);
            }
        }
        trouble.refusal
    }
}
