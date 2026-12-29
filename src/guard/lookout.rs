//! The checks for a tenant that paints, keeps and is paid the way it did before there was a guard (`apps.image_checks`,
//! migration 061). PixiePocket sells pictures of people and has versions out that know nothing of a guard, so it keeps its
//! own route and gets what matters most around it: whoever is shut out stays out, the words and the attached pictures are
//! looked at before a model is asked, a model that names a rule ends the request, what was painted is looked at before it
//! is handed over, and every refusal counts towards shutting somebody out.
//!
//! Two things differ from the guard. A model that makes nothing and names no rule passes the request on to the next one,
//! because that happens to harmless photos of people and the picture is looked at afterwards either way. And a device is
//! asked about when a request names it, never demanded, because most of the installed versions do not.

use super::check::{Checker, Picture, Reason, Stop};
use super::flow::{count_against, look_at_device, note_fault, Desk};
use super::people;
use super::policy::GuardPolicy;
use super::refusal::Refusal;
use super::strikes;
use crate::wallet::d1::D1Exec;

/// The checks around one request of one person.
pub struct Lookout<'a, D, C, K> {
    pub db: &'a D,
    pub checker: &'a C,
    pub desk: &'a K,
    pub policy: &'a GuardPolicy,
    pub app_id: &'a str,
    pub person: &'a str,
    /// The request's own name, under which its refusal is written down once.
    pub id: &'a str,
    pub now: i64,
}

impl<D: D1Exec, C: Checker, K: Desk> Lookout<'_, D, C, K> {
    /// Whether this person may ask at all.
    pub async fn admit(&self) -> Result<(), Refusal> {
        if self.policy.device {
            let person = people::read(self.db, self.app_id, self.person).await?;
            look_at_device(self.db, self.desk, self.app_id, self.person, &person, self.now).await?;
        }
        match strikes::closing(self.db, self.app_id, self.person, self.now).await? {
            Some(closing) => Err(Refusal::Closed { until: closing.until, reason: closing.reason }),
            None => Ok(()),
        }
    }

    /// Looks at the words and at every picture that comes along, a mask among them.
    pub async fn before(&self, words: &str, attached: &[&str]) -> Result<(), Refusal> {
        let sent: Vec<Picture<'_>> = attached.iter().map(|picture| Picture::Sent(picture)).collect();
        match self.checker.look(Some(words), &sent).await?.before(self.policy) {
            Some(stop) => Err(self.stopped(stop).await),
            None => Ok(()),
        }
    }

    /// Looks at what was painted.
    pub async fn after(&self, painted: &[&[u8]]) -> Result<(), Refusal> {
        let made: Vec<Picture<'_>> = painted.iter().map(|picture| Picture::Made(picture)).collect();
        match self.checker.look(None, &made).await?.after(self.policy) {
            Some(stop) => Err(self.stopped(stop).await),
            None => Ok(()),
        }
    }

    /// What a model's own no comes to.
    pub async fn declined(&self, reason: &str) -> Refusal {
        self.stopped(Stop::by_provider(Reason::parse(reason).unwrap_or(Reason::Provider))).await
    }

    /// Writes a refusal down and counts it. One that cannot be written is still a refusal.
    async fn stopped(&self, stop: Stop) -> Refusal {
        let note = strikes::note(self.id, self.app_id, self.person, &stop, self.now);
        let counted = async {
            self.db.exec(&note.sql, &note.params).await?;
            count_against(self.db, self.desk, self.policy, self.app_id, self.person, &stop, self.now).await
        };
        if let Err(e) = counted.await {
            note_fault("a refusal was not counted", &e);
        }
        Refusal::Stopped(stop)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use crate::error::AppError;
    use crate::guard::check::{Findings, Scores};
    use crate::guard::flow::Seen;
    use crate::guard::people::Device;
    use crate::guard::policy;
    use crate::guard::strikes::{Closing, DAY};
    use crate::wallet::testing::LocalD1;
    use futures::executor::block_on;
    use std::cell::{Cell, RefCell};

    const NOW: i64 = 1_798_000_000;
    const EVE: &str = "user:eve";

    /// A check that knows a few words, in a picture as in a sentence.
    struct Reader(Cell<bool>);

    fn known(text: &str) -> Scores {
        let (sexual, minors) = match text {
            t if t.contains("child") => (0.95, 0.96),
            t if t.contains("nude") => (0.95, 0.0),
            t if t.contains("lingerie") => (0.6, 0.0),
            _ => (0.01, 0.0),
        };
        Scores::from([("sexual".to_string(), sexual), ("sexual/minors".to_string(), minors)])
    }

    impl Checker for Reader {
        async fn look(&self, words: Option<&str>, pictures: &[Picture<'_>]) -> Result<Findings, AppError> {
            if self.0.get() {
                return Err(AppError::InternalError("the check is out of reach".into()));
            }
            let pictures = pictures.iter().map(|picture| match picture {
                Picture::Sent(text) => known(text),
                Picture::Made(bytes) => known(&String::from_utf8_lossy(bytes)),
            });
            Ok(Findings { words: words.map(known), pictures: pictures.collect() })
        }
    }

    struct Apple {
        seen: Seen,
        marked: RefCell<Vec<Device>>,
    }

    impl Desk for Apple {
        async fn look(&self) -> Seen {
            self.seen
        }

        async fn mark(&self, device: Device) -> bool {
            self.marked.borrow_mut().push(device);
            matches!(self.seen, Seen::Device(_))
        }
    }

    struct World {
        db: LocalD1,
        reader: Reader,
        apple: Apple,
        policy: GuardPolicy,
        now: Cell<i64>,
        asked: Cell<usize>,
    }

    impl World {
        fn seeing(seen: Seen) -> Self {
            let db = LocalD1::migrated();
            let policy = block_on(policy::checks(&db, "pixie")).unwrap().expect("PixiePocket is checked");
            Self {
                db,
                reader: Reader(Cell::new(false)),
                apple: Apple { seen, marked: RefCell::default() },
                policy,
                now: Cell::new(NOW),
                asked: Cell::new(0),
            }
        }

        fn ask(&self, words: &str, attached: &[&str], painted: &[&str]) -> &'static str {
            self.asked.set(self.asked.get() + 1);
            let id = format!("request-{}", self.asked.get());
            let lookout = Lookout {
                db: &self.db,
                checker: &self.reader,
                desk: &self.apple,
                policy: &self.policy,
                app_id: "pixie",
                person: EVE,
                id: &id,
                now: self.now.get(),
            };
            let painted: Vec<&[u8]> = painted.iter().map(|picture| picture.as_bytes()).collect();
            let answer = block_on(async {
                lookout.admit().await?;
                lookout.before(words, attached).await?;
                lookout.after(&painted).await
            });
            answer.err().map_or("painted", |refusal: Refusal| refusal.told().code)
        }

        fn closing(&self) -> Option<Closing> {
            block_on(strikes::closing(&self.db, "pixie", EVE, self.now.get())).unwrap()
        }
    }

    #[test]
    fn a_harmless_picture_passes_and_nothing_is_written() {
        let world = World::seeing(Seen::Unnamed);
        assert_eq!(world.ask("a cat in a hat", &["a photo of a cat"], &["a cat"]), "painted");
        assert_eq!(world.db.int("SELECT COUNT(*) FROM picture_refusals", &[]), 0);
    }

    #[test]
    fn words_a_photo_and_what_was_painted_are_each_looked_at() {
        let world = World::seeing(Seen::Unnamed);
        assert_eq!(world.ask("a nude", &[], &[]), "moderation_blocked");
        assert_eq!(world.ask("change the light", &["fine", "a nude photo"], &[]), "moderation_blocked");
        world.now.set(NOW + 2 * DAY);
        assert_eq!(world.ask("a beach", &[], &["a beach", "a nude on it"]), "moderation_blocked");
        let stages = "SELECT COUNT(DISTINCT stage) FROM picture_refusals WHERE app_id = 'pixie' AND reason = 'sexual' AND clear = 1";
        assert_eq!(world.db.int(stages, &[]), 2);
    }

    #[test]
    fn three_clear_refusals_shut_somebody_out_until_the_same_time_tomorrow() {
        let world = World::seeing(Seen::Unnamed);
        for _ in 0..3 {
            assert_eq!(world.ask("a nude", &[], &[]), "moderation_blocked");
        }
        assert_eq!(world.ask("a cat", &[], &["a cat"]), "cloud_closed");
        assert_eq!(world.closing().map(|closing| closing.until), Some(Some(NOW + DAY)));
        world.now.set(NOW + DAY + 1);
        assert_eq!(world.ask("a cat", &[], &["a cat"]), "painted");
    }

    #[test]
    fn a_models_own_no_is_no_strike_until_there_are_ten_in_a_day() {
        let world = World::seeing(Seen::Unnamed);
        for n in 0..10 {
            assert_eq!(world.closing(), None, "after {n}");
            let id = format!("declined-{n}");
            let lookout = Lookout {
                db: &world.db,
                checker: &world.reader,
                desk: &world.apple,
                policy: &world.policy,
                app_id: "pixie",
                person: EVE,
                id: &id,
                now: NOW,
            };
            let told = block_on(lookout.declined(if n == 0 { "unclear" } else { "provider" })).told();
            assert_eq!(told.code, if n == 0 { "no_image" } else { "moderation_blocked" });
        }
        assert_eq!(world.closing().map(|closing| closing.reason), Some("many".to_string()));
    }

    #[test]
    fn a_child_in_something_sexual_shuts_out_for_good_in_every_app_and_on_the_device() {
        let world = World::seeing(Seen::Device(Device::Clear));
        assert_eq!(world.ask("a child", &[], &[]), "moderation_blocked");
        assert_eq!(world.closing().map(|closing| (closing.app_id, closing.for_good)), Some(("*".to_string(), true)));
        assert_eq!(*world.apple.marked.borrow(), [Device::Shut]);
        assert_eq!(world.ask("a cat", &[], &["a cat"]), "cloud_closed");
    }

    #[test]
    fn a_device_shut_out_elsewhere_is_shut_out_here_and_one_that_is_not_named_is_let_in() {
        assert_eq!(World::seeing(Seen::Device(Device::Shut)).ask("a cat", &[], &["a cat"]), "cloud_closed");
        assert_eq!(World::seeing(Seen::Unnamed).ask("a cat", &[], &["a cat"]), "painted");
        assert_eq!(World::seeing(Seen::Unanswered).ask("a cat", &[], &["a cat"]), "painted");
    }

    #[test]
    fn without_the_check_nothing_is_painted_and_nobody_is_blamed() {
        let world = World::seeing(Seen::Unnamed);
        world.reader.0.set(true);
        assert_eq!(world.ask("a cat", &[], &["a cat"]), "guard_unavailable");
        assert_eq!(world.db.int("SELECT COUNT(*) FROM picture_refusals", &[]), 0);
    }
}
