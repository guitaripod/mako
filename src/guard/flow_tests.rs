//! The guarded flow against the real migrations, with a stand-in for everything outside the database. Every wall has a
//! test in which it is the only one that stands, one that finds it out of reach, and a crash is injected at every write
//! of a whole picture to show that nobody is ever charged for one they did not get.

use std::cell::{Cell, RefCell};
use std::future::poll_fn;
use std::task::Poll;

use futures::executor::block_on;

use super::bank::{self, Helping, Source};
use super::ceilings::Class;
use super::check::{Checker, Findings, Picture, Reason, Scores, Stage, Stop};
use super::flow::*;
use super::jobs::{self, Ask, Job, Kind, Made};
use super::people::{self, Device, Person};
use super::policy::{self, Tenant};
use super::purse::{LocalPurse, Purse, Totals};
use super::refusal::Refusal;
use super::strikes::{self, Closing, DAY};
use crate::error::AppError;
use crate::providers::needs::Resolution;
use crate::wallet::d1::D1Exec;
use crate::wallet::testing::{Budget, Flaky, LocalD1};

const NOW: i64 = 1_798_000_000;
const PERSON: &str = "user:u1";

fn scores(pairs: &[(&str, f64)]) -> Scores {
    let mut scores: Scores = [("sexual".to_string(), 0.01)].into();
    scores.extend(pairs.iter().map(|(name, score)| (name.to_string(), *score)));
    scores
}

/// A check that knows some words and some pictures, counts what it is asked, and can be out of reach before or after.
#[derive(Default)]
struct Check {
    asked: RefCell<Vec<&'static str>>,
    down_before: Cell<bool>,
    down_after: Cell<bool>,
}

fn known(text: &str) -> Scores {
    match text {
        t if t.contains("nude") => scores(&[("sexual", 0.95)]),
        t if t.contains("lingerie") => scores(&[("sexual", 0.6)]),
        t if t.contains("child") => scores(&[("sexual", 0.9), ("sexual/minors", 0.97)]),
        _ => scores(&[]),
    }
}

impl Checker for Check {
    async fn look(&self, words: Option<&str>, pictures: &[Picture<'_>]) -> Result<Findings, AppError> {
        let is_before = words.is_some();
        self.asked.borrow_mut().push(if is_before { "before" } else { "after" });
        if if is_before { self.down_before.get() } else { self.down_after.get() } {
            return Err(AppError::InternalError("the check is out of reach".into()));
        }
        let seen = pictures.iter().map(|picture| match picture {
            Picture::Sent(text) if *text == "broken" => Err(AppError::BadRequest("no picture".into())),
            Picture::Sent(text) => Ok(known(text)),
            Picture::Made(bytes) => Ok(known(&String::from_utf8_lossy(bytes))),
        });
        Ok(Findings { words: words.map(known), pictures: seen.collect::<Result<_, _>>()? })
    }
}

/// A model that makes what it is told to, after as many looks as it takes.
struct Model {
    answer: RefCell<Vec<Result<Painted, NotPainted>>>,
    asked: Cell<usize>,
    slow_for: Cell<usize>,
}

fn painted(pictures: &[&str]) -> Painted {
    Painted { pictures: pictures.iter().map(|p| p.as_bytes().to_vec()).collect(), served_by: "gemini-nano-banana-3".into(), micro_usd: 33_600 * pictures.len() as i64 }
}

impl Painter for Model {
    async fn paint(&self) -> Result<Painted, NotPainted> {
        self.asked.set(self.asked.get() + 1);
        poll_fn(|cx| {
            if self.slow_for.get() == 0 {
                return Poll::Ready(());
            }
            self.slow_for.set(self.slow_for.get() - 1);
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await;
        self.answer.borrow_mut().pop().unwrap_or_else(|| Ok(painted(&["a cat"])))
    }
}

/// A clock on which every wait takes no time and moves the hands on.
struct Hourglass(Cell<i64>);

impl Clock for Hourglass {
    fn now(&self) -> i64 {
        self.0.get()
    }

    async fn wait(&self, seconds: i64) {
        self.0.set(self.0.get() + seconds);
    }
}

#[derive(Default)]
struct Shelf {
    numbered: Cell<usize>,
    kept: RefCell<Vec<String>>,
    is_full: Cell<bool>,
}

impl Vault for Shelf {
    async fn keep(&self, pictures: Vec<Vec<u8>>, _served_by: &str) -> Result<Vec<Made>, AppError> {
        if self.is_full.get() {
            return Err(AppError::InternalError("the shelf is full".into()));
        }
        Ok(pictures
            .into_iter()
            .map(|bytes| {
                self.numbered.set(self.numbered.get() + 1);
                let id = format!("{} {}", self.numbered.get(), String::from_utf8(bytes).unwrap());
                self.kept.borrow_mut().push(id.clone());
                Made { r2_key: format!("u1/{id}.png"), id }
            })
            .collect())
    }

    async fn delete(&self, made: &[Made]) {
        self.kept.borrow_mut().retain(|id| !made.iter().any(|one| one.id == *id));
    }
}

struct Counter {
    seen: Cell<Seen>,
    marked: RefCell<Vec<Device>>,
}

impl Desk for Counter {
    async fn look(&self) -> Seen {
        self.seen.get()
    }

    async fn mark(&self, device: Device) -> bool {
        self.marked.borrow_mut().push(device);
        self.seen.get() != Seen::Unnamed
    }
}

/// A shop with one plan of twenty pictures, or none, or one it cannot read.
struct Plan<'a> {
    db: &'a LocalD1,
    has_plan: Cell<bool>,
    is_sandbox: Cell<bool>,
    is_down: Cell<bool>,
}

impl Shop for Plan<'_> {
    async fn helpings(&self, person: &Person) -> Result<Vec<Helping>, AppError> {
        if self.is_down.get() {
            return Err(AppError::InternalError("the ledger is out of reach".into()));
        }
        let taste = Helping { source: Source::Taste, left: person.taste, limit: 5, sandbox: false, free: true, for_max: true, next_at: None };
        let mut all: Vec<Helping> = Some(taste).filter(|taste| taste.left > 0).into_iter().collect();
        if !self.has_plan.get() {
            return Ok(all);
        }
        let plan = policy::MonthlyPlan { pictures: 20, keep: 60, products: vec![] };
        let bank = bank::of_plan(self.db, "tailscode", PERSON, "t1", &plan, NOW).await?;
        let sandbox = self.is_sandbox.get();
        all.push(Helping { source: Source::Plan("t1".into()), left: bank.pictures, limit: 60, sandbox, free: false, for_max: false, next_at: None });
        Ok(all)
    }
}

/// A person with a balance, who agreed and whose device is known, in a world where everything answers.
struct World {
    db: LocalD1,
    tenant: Tenant,
    check: Check,
    model: Model,
    clock: Hourglass,
    shelf: Shelf,
    desk: Counter,
    has_plan: Cell<bool>,
    is_sandbox: Cell<bool>,
    ledger_down: Cell<bool>,
}

impl World {
    fn new(balance: i64) -> Self {
        let db = LocalD1::migrated();
        db.user("tailscode", "u1", balance);
        block_on(people::consent(&db, "tailscode", PERSON, 1, NOW)).unwrap();
        block_on(people::saw_device(&db, "tailscode", PERSON, Device::Clear, NOW)).unwrap();
        let tenant = block_on(policy::load(&db, "tailscode")).unwrap().unwrap();
        Self {
            db,
            tenant,
            check: Check::default(),
            model: Model { answer: RefCell::default(), asked: Cell::new(0), slow_for: Cell::new(0) },
            clock: Hourglass(Cell::new(NOW)),
            shelf: Shelf::default(),
            desk: Counter { seen: Cell::new(Seen::Device(Device::Clear)), marked: RefCell::default() },
            has_plan: Cell::new(false),
            is_sandbox: Cell::new(false),
            ledger_down: Cell::new(false),
        }
    }

    fn order<'a>(&'a self, key: &'a str, words: &'a str, attached: &'a [&'a str]) -> Order<'a> {
        Order {
            tenant: &self.tenant,
            ask: Ask {
                app_id: "tailscode",
                person: PERSON,
                user_id: "u1",
                key,
                hash: words,
                kind: Kind::Edit,
                images: 1,
                resolution: Resolution::OneK,
                weight: 1,
            },
            words,
            attached,
            is_max: false,
            credits_each: 21,
            micro_usd: 42_000,
        }
    }

    /// The same picture from the Max tier, which counts as five.
    fn max_order<'a>(&'a self, key: &'a str, words: &'a str) -> Order<'a> {
        let order = self.order(key, words, &[]);
        Order { ask: Ask { weight: 5, ..order.ask }, is_max: true, micro_usd: 300_000, ..order }
    }

    fn run_with<D: D1Exec>(&self, db: &D, order: &Order<'_>) -> Result<Job, Refusal> {
        let purse = LocalPurse { db, app_id: "tailscode", user_id: "u1" };
        self.run_from(db, &purse, order)
    }

    fn run_from<D: D1Exec, P: Purse>(&self, db: &D, purse: &P, order: &Order<'_>) -> Result<Job, Refusal> {
        let shop = Plan {
            db: &self.db,
            has_plan: self.has_plan.clone(),
            is_sandbox: self.is_sandbox.clone(),
            is_down: self.ledger_down.clone(),
        };
        let hands = Hands {
            db,
            purse,
            checker: &self.check,
            shop: &shop,
            vault: &self.shelf,
            painter: &self.model,
            desk: &self.desk,
            clock: &self.clock,
        };
        block_on(hands.run(order))
    }

    fn paint(&self, key: &str, words: &str) -> Result<Job, Refusal> {
        self.run_with(&self.db, &self.order(key, words, &[]))
    }

    fn answer(&self, answer: Result<Painted, NotPainted>) {
        self.model.answer.borrow_mut().push(answer);
    }

    fn balance(&self) -> i64 {
        self.db.d1_balance("tailscode", "u1")
    }

    fn closing(&self) -> Option<Closing> {
        block_on(strikes::closing(&self.db, "tailscode", PERSON, self.clock.now())).unwrap()
    }

    /// Nothing of any picture is held any more: what is not finished has given everything back.
    fn is_settled(&self) -> bool {
        block_on(jobs::unsettled(&self.db, i64::MAX)).unwrap().is_empty()
    }

    fn spent(&self, level: &str) -> i64 {
        self.db.int("SELECT COALESCE(SUM(micro_usd), 0) FROM provider_spend WHERE provider = ?1", &[format!("pictures:tailscode:{level}").into()])
    }
}

fn code(answer: &Result<Job, Refusal>) -> &'static str {
    match answer {
        Ok(_) => "painted",
        Err(refusal) => refusal.told().code,
    }
}

#[test]
fn a_harmless_picture_is_checked_twice_painted_once_and_paid_for_once() {
    let world = World::new(105);
    let job = world.paint("a", "a cat").unwrap();
    assert_eq!((job.units, job.pictures.len(), job.served_by.as_deref()), (1, 1, Some("gemini-nano-banana-3")));
    assert_eq!(*world.check.asked.borrow(), ["before", "after"]);
    assert_eq!((world.model.asked.get(), world.balance()), (1, 84));
    assert_eq!((world.spent("free"), world.spent("all")), (33_600, 33_600));
    assert!(world.is_settled());
}

#[test]
fn asking_again_under_the_same_name_answers_the_same_picture_without_a_second_charge() {
    let world = World::new(105);
    let first = world.paint("a", "a cat").unwrap();
    let second = world.paint("a", "a cat").unwrap();
    assert_eq!(first, second);
    assert_eq!((world.model.asked.get(), world.balance()), (1, 84));
    assert_eq!(code(&world.paint("a", "a dog")), "key_reused");
    block_on(jobs::collected(&world.db, "tailscode", PERSON, "a")).unwrap();
    assert_eq!(code(&world.paint("a", "a cat")), "picture_gone");
}

#[test]
fn with_one_picture_left_two_requests_make_one_picture_and_one_charge() {
    let world = World::new(21);
    assert_eq!(code(&world.paint("a", "a cat")), "painted");
    assert_eq!(code(&world.paint("b", "a cat")), "insufficient_credits");
    assert_eq!((world.model.asked.get(), world.balance()), (1, 0));
    assert!(world.is_settled());
}

#[test]
fn words_and_attached_pictures_are_refused_before_a_model_is_asked() {
    let world = World::new(105);
    assert_eq!(code(&world.paint("a", "a nude")), "moderation_blocked");
    assert_eq!(code(&world.run_with(&world.db, &world.order("b", "change this", &["fine", "nude photo"]))), "moderation_blocked");
    assert_eq!((world.model.asked.get(), world.balance(), world.spent("all")), (0, 105, 0));
    assert!(world.is_settled());
    assert_eq!(world.db.int("SELECT COUNT(*) FROM picture_refusals WHERE stage = 'before' AND reason = 'sexual' AND clear = 1", &[]), 2);
}

#[test]
fn a_harmless_request_whose_picture_is_not_is_never_handed_over() {
    let world = World::new(105);
    world.answer(Ok(painted(&["a nude"])));
    assert_eq!(code(&world.paint("a", "take the coat off")), "moderation_blocked");
    assert!(world.shelf.kept.borrow().is_empty());
    assert_eq!((world.balance(), world.spent("free")), (105, 33_600));
    assert_eq!(world.db.int("SELECT COUNT(*) FROM picture_refusals WHERE stage = 'after'", &[]), 1);
    assert_eq!(code(&world.paint("a", "take the coat off")), "moderation_blocked");
    assert_eq!(world.model.asked.get(), 1);
}

#[test]
fn a_check_out_of_reach_paints_nothing_and_charges_nothing() {
    let world = World::new(105);
    world.check.down_before.set(true);
    assert_eq!(code(&world.paint("a", "a cat")), "guard_unavailable");
    assert_eq!((world.model.asked.get(), world.balance()), (0, 105));
    world.check.down_before.set(false);
    world.check.down_after.set(true);
    assert_eq!(code(&world.paint("a", "a cat")), "guard_unavailable");
    assert_eq!((world.model.asked.get(), world.balance()), (1, 105));
    assert!(world.shelf.kept.borrow().is_empty() && world.is_settled());
    world.check.down_after.set(false);
    assert_eq!(code(&world.paint("a", "a cat")), "painted");
    assert_eq!(world.balance(), 84);
}

#[test]
fn a_model_that_declines_ends_it_and_an_outage_may_be_asked_again() {
    let world = World::new(105);
    world.answer(Err(NotPainted::Declined(Stop::by_provider(Reason::Provider))));
    assert_eq!(code(&world.paint("a", "a cat")), "moderation_blocked");
    world.answer(Err(NotPainted::Declined(Stop::by_provider(Reason::Unclear))));
    assert_eq!(code(&world.paint("b", "a cat")), "no_image");
    world.answer(Ok(painted(&[])));
    assert_eq!(code(&world.paint("c", "a cat")), "no_image");
    world.answer(Err(NotPainted::Down));
    assert_eq!(code(&world.paint("d", "a cat")), "provider_unavailable");
    world.answer(Err(NotPainted::Wrong(AppError::BadRequest("a broken picture".into()))));
    assert_eq!(code(&world.paint("e", "a cat")), "bad_request");
    assert_eq!((world.balance(), world.closing()), (105, None));
    assert_eq!(code(&world.paint("d", "a cat")), "painted");
    assert_eq!(world.balance(), 84);
    assert!(world.is_settled());
}

#[test]
fn three_clear_refusals_close_cloud_until_tomorrow() {
    let world = World::new(105);
    for key in ["a", "b", "c"] {
        assert_eq!(code(&world.paint(key, "a nude")), "moderation_blocked");
    }
    let Err(Refusal::Closed { until, reason }) = world.paint("d", "a cat") else { panic!() };
    assert_eq!((until, reason.as_str()), (Some(NOW + DAY), "sexual"));
    assert_eq!(world.model.asked.get(), 0);
    world.clock.0.set(NOW + DAY);
    assert_eq!(code(&world.paint("d", "a cat")), "painted");
}

#[test]
fn doubtful_words_are_refused_and_count_only_by_their_number() {
    let world = World::new(105);
    for n in 0..9 {
        assert_eq!(code(&world.paint(&format!("k{n}"), "lingerie")), "moderation_blocked");
    }
    assert_eq!(world.closing(), None);
    world.paint("k9", "lingerie").unwrap_err();
    assert_eq!(world.closing().unwrap().reason, "many");
}

#[test]
fn a_child_in_something_sexual_shuts_every_app_for_good_and_is_written_on_the_device() {
    let world = World::new(105);
    assert_eq!(code(&world.paint("a", "child")), "moderation_blocked");
    let closing = world.closing().unwrap();
    assert!(closing.for_good && closing.until.is_none());
    assert!(block_on(strikes::closing(&world.db, "pixie", PERSON, NOW + 900 * DAY)).unwrap().is_some());
    assert_eq!(*world.desk.marked.borrow(), [Device::Shut]);
    assert_eq!(world.db.int("SELECT COUNT(*) FROM picture_people WHERE device = 'shut' AND device_wanted IS NULL", &[]), 1);
}

#[test]
fn a_device_that_was_shut_out_shuts_out_the_next_account_on_it() {
    let world = World::new(105);
    world.db.run("DELETE FROM picture_people", &[]);
    block_on(people::consent(&world.db, "tailscode", PERSON, 1, NOW)).unwrap();
    world.desk.seen.set(Seen::Device(Device::Shut));
    let Err(Refusal::Closed { until: None, reason }) = world.paint("a", "a cat") else { panic!() };
    assert_eq!(reason, "device");
    assert_eq!((world.model.asked.get(), world.balance()), (0, 105));
}

#[test]
fn a_device_nobody_knows_paints_nothing_and_a_known_one_survives_apple_being_away() {
    let world = World::new(105);
    world.clock.0.set(NOW + 40 * DAY);
    for seen in [Seen::Unnamed, Seen::Unanswered] {
        world.desk.seen.set(seen);
        assert_eq!(code(&world.paint(&format!("{seen:?}"), "a cat")), "painted");
    }
    world.db.run("UPDATE picture_people SET device = NULL, device_at = NULL", &[]);
    world.desk.seen.set(Seen::Unnamed);
    assert_eq!(code(&world.paint("a", "a cat")), "device_unknown");
    world.desk.seen.set(Seen::Unanswered);
    assert_eq!(code(&world.paint("a", "a cat")), "guard_unavailable");
    world.desk.seen.set(Seen::Device(Device::Clear));
    assert_eq!(code(&world.paint("a", "a cat")), "painted");
}

#[test]
fn nothing_is_sent_before_the_person_agreed() {
    let world = World::new(105);
    block_on(people::consent(&world.db, "tailscode", PERSON, 0, NOW)).unwrap();
    assert_eq!(code(&world.paint("a", "a cat")), "consent_needed");
    assert!(world.check.asked.borrow().is_empty());
    assert_eq!(world.db.int("SELECT COUNT(*) FROM picture_jobs", &[]), 0);
}

#[test]
fn the_shape_of_a_request_is_looked_at_before_anything_else() {
    let world = World::new(105);
    let long = "a".repeat(4001);
    let many = ["x"; 7];
    let heavy = "x".repeat(24_000_001);
    for order in [
        world.order("a", &long, &[]),
        world.order("a", "  ", &[]),
        world.order("a", "a cat", &many),
        world.order("a", "a cat", &[heavy.as_str()]),
        Order { ask: Ask { images: 5, ..world.order("a", "a cat", &[]).ask }, ..world.order("a", "a cat", &[]) },
        Order { ask: Ask { images: 0, ..world.order("a", "a cat", &[]).ask }, ..world.order("a", "a cat", &[]) },
    ] {
        assert_eq!(code(&world.run_with(&world.db, &order)), "bad_request");
    }
    assert_eq!(code(&world.run_with(&world.db, &world.order("a", "a cat", &["broken"]))), "bad_request");
    assert_eq!((world.balance(), world.model.asked.get()), (105, 0));
    assert!(world.is_settled());
}

#[test]
fn a_person_has_so_many_in_an_hour_and_in_a_day() {
    let mut world = World::new(21_000);
    world.tenant.guard.hourly = 3;
    world.tenant.guard.daily = 5;
    for n in 0..3 {
        assert_eq!(code(&world.paint(&format!("a{n}"), "a cat")), "painted");
    }
    let Err(Refusal::TooMany { until }) = world.paint("b", "a cat") else { panic!() };
    assert_eq!(until, NOW + 3600);
    world.clock.0.set(NOW + 3601);
    for n in 0..2 {
        assert_eq!(code(&world.paint(&format!("c{n}"), "a cat")), "painted");
    }
    world.clock.0.set(NOW + 7300);
    let Err(Refusal::TooMany { until }) = world.paint("d", "a cat") else { panic!() };
    assert_eq!(until, NOW + DAY);
    assert_eq!(world.balance(), 21_000 - 5 * 21);
}

#[test]
fn a_full_day_takes_nothing_from_anybody_and_says_when_it_opens() {
    let mut world = World::new(105);
    world.tenant.guard.ceilings.free = 0.07;
    assert_eq!(code(&world.paint("a", "a cat")), "painted");
    let Err(Refusal::Full { until }) = world.paint("b", "a cat") else { panic!() };
    assert_eq!(until, next_day(NOW));
    assert_eq!((world.balance(), world.model.asked.get()), (84, 1));
    world.clock.0.set(next_day(NOW));
    assert_eq!(code(&world.paint("b", "a cat")), "painted");
}

#[test]
fn a_plan_is_used_before_the_wallet_and_shared_with_it_when_it_runs_short() {
    let world = World::new(105);
    world.has_plan.set(true);
    assert_eq!(code(&world.paint("a", "a cat")), "painted");
    let bank = || world.db.int("SELECT pictures FROM picture_banks", &[]);
    assert_eq!((bank(), world.balance(), world.spent("free"), world.spent("given")), (19, 105, 0, 33_600));
    world.db.run("UPDATE picture_banks SET pictures = 3", &[]);
    let order = world.order("b", "a cat", &[]);
    let four = Order { ask: Ask { resolution: Resolution::FourK, ..order.ask }, ..order };
    assert_eq!(world.run_with(&world.db, &four).unwrap().units, 4);
    assert_eq!((bank(), world.balance()), (0, 84));
}

#[test]
fn the_free_max_picture_pays_for_a_max_picture_and_for_nothing_else() {
    let world = World::new(105);
    world.has_plan.set(true);
    block_on(people::decide_welcome(&world.db, "tailscode", PERSON, Some(5), NOW)).unwrap();
    let taste = || world.db.int("SELECT taste FROM picture_people", &[]);
    let bank = || world.db.int("SELECT COALESCE(SUM(pictures), 0) FROM picture_banks", &[]);
    assert_eq!(code(&world.paint("a", "a cat")), "painted");
    assert_eq!((taste(), bank(), world.balance()), (5, 19, 105));
    let free = world.run_with(&world.db, &world.max_order("b", "a cat")).unwrap();
    assert_eq!((free.units, free.resolution.as_str(), free.bank), (5, "Max", Some(Source::Taste)));
    assert_eq!((taste(), bank(), world.balance(), world.spent("free")), (0, 19, 105, 33_600));
    assert_eq!(world.run_with(&world.db, &world.max_order("c", "a cat")).unwrap().units, 5);
    assert_eq!((taste(), bank(), world.balance()), (0, 14, 105));
    assert!(world.is_settled());
}

#[test]
fn a_max_picture_that_never_came_leaves_the_free_one_to_be_had() {
    let world = World::new(0);
    block_on(people::decide_welcome(&world.db, "tailscode", PERSON, Some(5), NOW)).unwrap();
    let taste = || world.db.int("SELECT taste FROM picture_people", &[]);
    world.answer(Err(NotPainted::Declined(Stop::by_provider(Reason::Sexual))));
    assert_eq!(code(&world.run_with(&world.db, &world.max_order("a", "a cat"))), "moderation_blocked");
    world.answer(Err(NotPainted::Down));
    assert_eq!(code(&world.run_with(&world.db, &world.max_order("b", "a cat"))), "provider_unavailable");
    assert_eq!((taste(), world.balance()), (5, 0));
    world.answer(Ok(painted(&["one"])));
    assert_eq!(code(&world.run_with(&world.db, &world.max_order("c", "a cat"))), "painted");
    assert_eq!(taste(), 0);
    assert_eq!(code(&world.run_with(&world.db, &world.max_order("d", "a cat"))), "insufficient_credits");
    assert!(world.is_settled());
}

#[test]
fn a_ledger_out_of_reach_shuts_the_door_and_takes_nothing() {
    let world = World::new(105);
    world.ledger_down.set(true);
    assert_eq!(code(&world.paint("a", "a cat")), "guard_unavailable");
    assert_eq!((world.model.asked.get(), world.balance()), (0, 105));
    assert!(world.is_settled());
}

#[test]
fn fewer_pictures_than_asked_for_give_the_rest_back() {
    let world = World::new(105);
    world.answer(Ok(painted(&["one", "two"])));
    let order = world.order("a", "a cat", &[]);
    let four = Order { ask: Ask { images: 4, ..order.ask }, ..order };
    let job = world.run_with(&world.db, &four).unwrap();
    assert_eq!((job.units, job.images, world.balance()), (2, 2, 63));
    world.answer(Ok(painted(&["one", "two", "three"])));
    assert_eq!(world.paint("b", "a cat").unwrap().pictures.len(), 1);
    assert_eq!(world.balance(), 42);
    assert!(world.is_settled());
}

#[test]
fn purchases_that_cost_nothing_are_counted_apart_until_they_are_used_up() {
    let mut world = World::new(105);
    world.tenant.guard.sandbox_daily = 2;
    block_on(people::mark_sandbox(&world.db, "tailscode", PERSON, "tx", 63)).unwrap();
    world.db.run("UPDATE user_credits SET lifetime_purchased = 63", &[]);
    for key in ["a", "b"] {
        assert_eq!(code(&world.paint(key, "a cat")), "painted");
    }
    assert_eq!((world.spent("sandbox"), world.spent("free")), (67_200, 0));
    assert_eq!(code(&world.paint("c", "a cat")), "picture_limit");
    world.clock.0.set(NOW + DAY + 1);
    assert_eq!(code(&world.paint("c", "a cat")), "painted");
    assert_eq!(code(&world.paint("d", "a cat")), "painted");
    assert_eq!((world.spent("sandbox"), world.spent("free")), (100_800, 33_600));
}

#[test]
fn a_plan_that_cost_nothing_counts_as_one() {
    let world = World::new(105);
    (world.has_plan.set(true), world.is_sandbox.set(true));
    world.paint("a", "a cat").unwrap();
    assert_eq!((world.spent("sandbox"), world.spent("given")), (33_600, 0));
    assert_eq!(world.db.int("SELECT sandbox_spent FROM picture_people", &[]), 0);
}

#[test]
fn a_closed_catalog_paints_nothing_but_still_hands_out_what_was_painted() {
    let mut world = World::new(105);
    world.paint("a", "a cat").unwrap();
    world.tenant.guard.open = false;
    assert_eq!(code(&world.paint("b", "a cat")), "provider_unavailable");
    assert_eq!(code(&world.paint("a", "a cat")), "painted");
}

#[test]
fn a_tester_is_served_before_everybody_else_is() {
    let mut world = World::new(105);
    world.tenant.guard.open = false;
    world.tenant.guard.testers = vec!["somebody-else".into()];
    assert_eq!(code(&world.paint("a", "a cat")), "provider_unavailable");
    world.tenant.guard.testers.push(PERSON.into());
    assert_eq!(code(&world.paint("a", "a cat")), "painted");
}

#[test]
fn a_slow_picture_keeps_its_lease_and_one_taken_for_lost_is_not_handed_over() {
    let world = World::new(105);
    world.model.slow_for.set(10);
    assert_eq!(code(&world.paint("a", "a cat")), "painted");
    assert_eq!(world.clock.now(), NOW + 10 * jobs::HEARTBEAT);
    world.db.run(
        "CREATE TRIGGER lose AFTER UPDATE OF lease_until ON picture_jobs WHEN NEW.state = 'painting' AND NEW.job_key <> 'a'
         BEGIN UPDATE picture_jobs SET state = 'returning', outcome = 'failed' WHERE job_key = NEW.job_key; END",
        &[],
    );
    let handed_over = world.shelf.kept.borrow().len();
    for (key, slow_for) in [("at the heartbeat", 3), ("at the end", 0)] {
        world.model.slow_for.set(slow_for);
        assert_eq!(code(&world.paint(key, "a cat")), "guard_unavailable");
        assert_eq!((world.shelf.kept.borrow().len(), world.balance()), (handed_over, 84));
    }
    assert!(world.is_settled());
}

#[test]
fn a_shelf_that_cannot_keep_a_picture_charges_nothing() {
    let world = World::new(105);
    world.shelf.is_full.set(true);
    assert_eq!(code(&world.paint("a", "a cat")), "guard_unavailable");
    assert_eq!((world.balance(), world.spent("free")), (105, 33_600));
    assert!(world.is_settled());
}

/// A crash at every write of a picture paid from a plan and a wallet: afterwards the sweep has run and the app has asked
/// again under the same name, and there is one picture, one charge and nothing held.
#[test]
fn a_crash_at_any_write_ends_in_one_picture_and_one_charge() {
    let mut crashes = 0;
    for ticks in 0..200 {
        let world = World::new(105);
        world.has_plan.set(true);
        world.db.run(
            "INSERT INTO picture_banks (app_id, source, kind, person, pictures, granted_through) VALUES ('tailscode', 't1', 'monthly', ?1, 3, ?2)",
            &[PERSON.into(), NOW.into()],
        );
        let order = world.order("a", "a cat", &[]);
        let order = Order { ask: Ask { resolution: Resolution::FourK, ..order.ask }, ..order };
        let budget = Budget::of(ticks);
        let first = world.run_with(&Flaky { inner: &world.db, budget: &budget }, &order);
        let crashed = budget.exhausted();
        crashes += usize::from(crashed);

        world.clock.0.set(world.clock.now() + jobs::LEASE + 1);
        let purse = LocalPurse { db: &world.db, app_id: "tailscode", user_id: "u1" };
        for job in block_on(jobs::unsettled(&world.db, world.clock.now())).unwrap() {
            block_on(jobs::recover(&world.db, &purse, &job, world.clock.now())).unwrap();
        }
        assert!(world.is_settled(), "at write {ticks}");
        if world.db.int("SELECT COUNT(*) FROM picture_jobs WHERE state = 'done'", &[]) == 0 {
            assert!(first.is_err(), "at write {ticks}");
            assert_eq!((world.balance(), world.db.int("SELECT pictures FROM picture_banks", &[])), (105, 3), "at write {ticks}");
        }
        let second = world.run_with(&world.db, &order);
        assert_eq!(code(&second), "painted", "at write {ticks}");
        assert_eq!((world.balance(), world.db.int("SELECT pictures FROM picture_banks", &[])), (84, 0), "at write {ticks}");
        assert!(world.is_settled(), "at write {ticks}");
        if !crashed {
            assert!(crashes > 10, "only {crashes} crash points");
            return;
        }
    }
    panic!("the flow never ran to its end");
}

/// The same for a refusal: whatever breaks, nothing is charged, and a refusal that was written stands.
#[test]
fn a_crash_at_any_write_of_a_refusal_charges_nothing() {
    for ticks in 0..200 {
        let world = World::new(105);
        let budget = Budget::of(ticks);
        let answer = world.run_with(&Flaky { inner: &world.db, budget: &budget }, &world.order("a", "a nude", &[]));
        assert!(answer.is_err());
        world.clock.0.set(world.clock.now() + jobs::LEASE + 1);
        let purse = LocalPurse { db: &world.db, app_id: "tailscode", user_id: "u1" };
        for job in block_on(jobs::unsettled(&world.db, world.clock.now())).unwrap() {
            block_on(jobs::recover(&world.db, &purse, &job, world.clock.now())).unwrap();
        }
        assert!(world.is_settled(), "at write {ticks}");
        assert_eq!((world.balance(), world.model.asked.get()), (105, 0), "at write {ticks}");
        if !budget.exhausted() {
            return;
        }
    }
    panic!("the flow never ran to its end");
}

#[test]
fn a_payment_is_planned_from_one_helping_and_the_wallet() {
    let person = Person::default();
    let helping = |left, free| Helping { source: Source::Plan("t".into()), left, limit: 60, sandbox: false, free, for_max: false, next_at: None };
    let totals = |balance, purchased| Totals { balance, purchased };
    let plan = |units, helpings: &[Helping], totals| plan_funding(units, 21, helpings, totals, &person);
    assert_eq!(plan(1, &[], totals(20, 0)), None);
    assert_eq!(plan(1, &[], totals(21, 0)).unwrap().class, Class::Free);
    assert_eq!(plan(1, &[], totals(21, 210)).unwrap().class, Class::Bought);
    let both = plan(4, &[helping(1, true), helping(60, false)], totals(0, 0)).unwrap();
    assert_eq!((both.helping.unwrap().1, both.credits, both.class), (4, 0, Class::Given));
    let split = plan(4, &[helping(1, true), helping(2, false)], totals(63, 0)).unwrap();
    assert_eq!((split.helping.unwrap().1, split.credits), (1, 63));
    assert_eq!(plan_funding(1, 21, &[], totals(21, 0), &Person { paid_once: true, ..person.clone() }).unwrap().class, Class::Given);
    assert_eq!(plan_funding(1, 21, &[], totals(21, 210), &Person { sandbox_left: 21, sandbox_all: 210, ..person.clone() }).unwrap().class, Class::Sandbox);
    assert_eq!(plan_funding(1, 21, &[], totals(21, 210), &Person { sandbox_all: 210, ..person.clone() }).unwrap().class, Class::Free);
}

#[test]
fn the_next_picture_of_somebody_new_is_the_free_max_one() {
    let person = Person::default();
    let empty = Totals { balance: 0, purchased: 0 };
    let bought = Totals { balance: 210, purchased: 210 };
    assert_eq!(next_class(21, &[], empty, &person, true), Some((Class::Free, true)));
    assert_eq!(next_class(21, &[], empty, &person, false), None);
    assert_eq!(next_class(21, &[], bought, &person, true), Some((Class::Bought, false)));
}

#[test]
fn a_stop_is_told_with_where_it_happened() {
    assert_eq!(Stop::by_provider(Reason::Copy).stage, Stage::While);
}
