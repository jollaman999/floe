//! What was copied here last, for when the connection is lost under it: the
//! server never heard of it then, or may not have, and offers what it had
//! before as the client is back, which would go over the newer copy.
//!
//! So the offer the client is met with is not put when it is one both sides
//! had before the copy here, and the copy goes to the server a moment later
//! ([`SETTLES`]). An offer not known here was made meanwhile too: the later
//! of the two wins, by how old each was as the connection came up
//! ([`clip::age`]). A server up to 0.4.4 does not say; its own wins then.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clip::age::{self, Moment};
use clip::files;
use clip::{Formats, Here, fingerprint};
use proto::Fingerprint;

/// What went out this long before the connection was found lost may not have
/// got there: longer than the server may be silent for.
const UNHEARD: Duration = Duration::from_secs(10);
/// How long what was copied here still goes to the server.
const KEPT: Duration = files::again::KEPT;
/// How long after a connection is there it goes: what the server offers a
/// client as it connects came by then.
pub(crate) const SETTLES: Duration = Duration::from_secs(1);
/// How long after that such an offer may come: it may be large.
const MET: Duration = Duration::from_secs(10);
/// How many of the offers both sides had are known.
const KNOWN: usize = 8;

#[derive(Default)]
pub(crate) struct Mine {
    server: Option<Fingerprint>,
    /// The copy made here last, unless something of the server's is newer.
    last: Option<Copied>,
    /// The fingerprints of what both sides had before.
    known: VecDeque<u64>,
    /// What went from here last, and its `seq`: the server may hold it.
    there: Option<(u64, u32)>,
    /// The change made here last, as [`clip::Sharing::here`] tells it.
    here: Option<Here>,
    /// What was changed here since then the server may not know of: a while
    /// before the connection was lost.
    since: Option<Instant>,
    /// When it was there again.
    met: Option<Instant>,
    /// `met`, for how old a copy was then.
    came: Option<Moment>,
    /// The server is met: its offer came, or something was copied since.
    passed: bool,
}

struct Copied {
    fp: u64,
    formats: Arc<Formats>,
    at: Instant,
    /// The copying of it, `at` being when it went.
    here: Here,
    sent: bool,
}

/// What [`Mine::due`] says is to go to the server, and how old it was as the
/// connection came up.
pub(crate) type Due = (u64, Arc<Formats>, Duration);

/// What to do with an offer of the server's.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Offer {
    /// The newest on both sides: it is to be put.
    Put,
    /// Older than what was changed here, or that copy itself: not to be put.
    Older,
    /// [`Offer::Older`], and the copy made here of this `seq`, which was
    /// emptied since: the server is to empty it too.
    Emptied(u32),
}

impl Mine {
    /// The server is `who` from now on; what was for another one does not go
    /// to it.
    pub fn server_is(&mut self, who: Fingerprint) {
        if self.server != Some(who) {
            *self = Mine {
                server: Some(who),
                ..Mine::default()
            };
        }
    }

    /// `formats`, of fingerprint `fp`, were copied here, and sent as `seq`
    /// or not. Nothing is kept before the first connection.
    pub fn copied(&mut self, fp: Option<u64>, formats: Formats, sent: Sent, here: Here) {
        self.got_there();
        if self.server.is_none() {
            return;
        }
        self.changed(here);
        let Some(fp) = fp.or_else(|| fingerprint(&formats)) else {
            return;
        };
        if let Sent::As(seq) = sent {
            self.there = Some((fp, seq));
        }
        self.last = Some(Copied {
            fp,
            formats: Arc::new(formats),
            at: here.at,
            here,
            sent: sent != Sent::Not,
        });
    }

    fn changed(&mut self, here: Here) {
        self.passed = true;
        self.here = Some(here);
    }

    /// `last` is not newer than what comes now.
    fn got_there(&mut self) {
        if let Some(l) = self.last.take()
            && l.sent
        {
            self.knows(l.fp);
        }
    }

    fn knows(&mut self, fp: u64) {
        self.known.retain(|k| *k != fp);
        if self.known.len() == KNOWN {
            self.known.pop_front();
        }
        self.known.push_back(fp);
    }

    /// The clipboard was emptied here.
    pub fn emptied(&mut self, here: Here) {
        self.got_there();
        self.changed(here);
    }

    /// The connection is gone. Files sent are left to the file channel (see
    /// `clip::files::again`).
    pub fn lost(&mut self, now: Instant) {
        // One that was there for a moment may have told the server nothing.
        let settled = |met: Instant| now.saturating_duration_since(met) >= MET;
        if self.since.is_none() || self.met.is_none_or(settled) {
            self.since = Some(now.checked_sub(UNHEARD).unwrap_or(now));
        }
        self.met = None;
        if let Some(l) = &mut self.last
            && l.sent
            && files::files_of(&l.formats).is_none()
        {
            if now.saturating_duration_since(l.at) < UNHEARD {
                l.sent = false;
            } else {
                self.got_there();
            }
        }
    }

    /// The server is there again, now and at `came`. Returns whether
    /// [`Mine::due`] is to be asked [`SETTLES`] from now, for the connection
    /// of `now`.
    pub fn back(&mut self, now: Instant, came: Moment) -> bool {
        let kept = |l: &Copied| now.saturating_duration_since(l.at) < KEPT;
        if !self.last.as_ref().is_some_and(kept) {
            self.last = None;
        }
        (self.met, self.came) = (Some(now), Some(came));
        self.passed = false;
        self.last.as_ref().is_some_and(|l| !l.sent)
    }

    /// What is to go to the server on the connection of `met`, taken for
    /// sent from now on.
    pub fn due(&mut self, met: Instant) -> Option<Due> {
        if self.met != Some(met) {
            return None;
        }
        let l = self.last.as_mut().filter(|l| !l.sent)?;
        (l.sent, l.at) = (true, Instant::now());
        let age = l.here.made.age_at(self.came?);
        Some((l.fp, l.formats.clone(), age))
    }

    /// What [`Mine::due`] said went as `seq`.
    pub fn went(&mut self, fp: u64, seq: u32) {
        self.there = Some((fp, seq));
    }

    /// Whether the copy made here last is newer than one that was `age` old
    /// as the connection came up. None if that is not what was changed here
    /// last. Nor for files that went before the connection was lost: what of
    /// them did not get there does not go again after the offer.
    fn newer_than(&self, age: Duration, here: Option<Here>) -> Option<bool> {
        let (came, l, here) = (self.came?, self.last.as_ref()?, here?);
        let copied_last = !here.emptied && here.at <= l.here.at;
        (copied_last && (!l.sent || files::files_of(&l.formats).is_none()))
            .then(|| age::clients_is_later(l.here.made.age_at(came), age))
    }

    /// The server offers `fp`, which was `age` old as the connection came up
    /// if it says so: not of what it has from here. `here` is the change made
    /// here last, unless something of the server's is newer.
    pub fn offered(
        &mut self,
        fp: Option<u64>,
        age: Option<Duration>,
        here: Option<Here>,
        now: Instant,
    ) -> Offer {
        let newer = age.and_then(|age| self.newer_than(age, here));
        let fresh = |at: Instant, long: Duration| now.saturating_duration_since(at) < long;
        let here =
            here.filter(|h| self.since.is_some_and(|since| h.at >= since) && fresh(h.at, KEPT));
        let last = self.last.as_ref().map(|l| l.fp);
        if let (Some(fp), Some(here)) = (fp, here)
            && !self.passed
            // What both had was copied there again since.
            && newer != Some(false)
            && self.met.is_some_and(|met| fresh(met, MET))
            && (last == Some(fp)
                || self.known.contains(&fp)
                || self.there.is_some_and(|t| t.0 == fp))
        {
            self.passed = true;
            if let Some(l) = self.last.as_mut().filter(|l| l.fp == fp) {
                // It has it.
                l.sent = true;
            }
            return match self.there {
                Some((f, seq)) if f == fp && here.emptied => {
                    self.there = None;
                    Offer::Emptied(seq)
                }
                _ => Offer::Older,
            };
        }
        if newer == Some(true) && self.last.as_ref().map(|l| l.fp) != fp {
            self.passed = true;
            return Offer::Older;
        }
        self.theirs(fp);
        Offer::Put
    }

    /// The change made here last, for a clipboard that does not tell.
    pub fn here(&self) -> Option<Here> {
        self.here
    }

    /// Something of the server's goes on the clipboard, of fingerprint `fp`.
    pub fn theirs(&mut self, fp: Option<u64>) {
        self.got_there();
        self.passed = true;
        (self.here, self.there) = (None, None);
        if let Some(fp) = fp {
            self.knows(fp);
        }
    }
}

/// Whether a copy went to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sent {
    Not,
    /// As an offer of this `seq`.
    As(u32),
    /// As files.
    Files,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cliplink::tests::text;

    fn fp(t: &str) -> Option<u64> {
        fingerprint(&text(t))
    }

    fn server() -> Fingerprint {
        proto::Identity::generate().unwrap().fingerprint()
    }

    /// `now` as a moment, for a computer that did not sleep.
    fn real(now: Instant) -> Moment {
        static START: std::sync::OnceLock<(Instant, Moment)> = std::sync::OnceLock::new();
        let (at, moment) = *START.get_or_init(|| (Instant::now(), Moment::now()));
        moment.after(now.saturating_duration_since(at))
    }

    fn changed(at: Instant) -> Here {
        Here {
            at,
            made: real(at),
            emptied: false,
        }
    }

    fn emptied(at: Instant) -> Here {
        Here {
            emptied: true,
            ..changed(at)
        }
    }

    /// Connected before, with "old" on both sides.
    fn mine(now: Instant) -> Mine {
        let mut m = Mine::default();
        m.server_is(server());
        assert!(!m.back(now, real(now)));
        assert_eq!(offered(&mut m, "old", now), Offer::Put);
        m
    }

    fn offered(m: &mut Mine, t: &str, now: Instant) -> Offer {
        let here = m.here();
        m.offered(fp(t), None, here, now)
    }

    /// [`offered`], `age` old as the connection came up.
    fn offered_aged(m: &mut Mine, t: &str, age: Duration, now: Instant) -> Offer {
        let here = m.here();
        m.offered(fp(t), Some(age), here, now)
    }

    #[test]
    fn of_two_copies_made_while_the_connection_was_lost_the_later_wins() {
        let secs = Duration::from_secs;
        for (ours, theirs, want) in [
            (secs(5), secs(20), Offer::Older),
            (secs(20), secs(5), Offer::Put),
        ] {
            let now = Instant::now() + secs(60);
            let mut m = mine(now);
            m.lost(now);
            m.copied(None, text("new"), Sent::Not, changed(now + secs(30) - ours));
            let met = now + secs(30);
            assert!(m.back(met, real(met)));
            assert_eq!(offered_aged(&mut m, "theirs", theirs, met), want);
            let due = m.due(met).map(|(f, _, age)| (Some(f), age));
            let goes = want == Offer::Older;
            assert_eq!(due, goes.then_some((fp("new"), ours)));

            // Its offer, a large one, came after that went.
            let mut m = mine(now);
            m.lost(now);
            m.copied(None, text("new"), Sent::Not, changed(now + secs(30) - ours));
            assert!(m.back(met, real(met)));
            assert!(m.due(met).is_some());
            let late = met + MET * 2;
            assert_eq!(offered_aged(&mut m, "theirs", theirs, late), want);
        }
    }

    /// [`Instant`] stands still while a computer sleeps on Linux and macOS:
    /// what was copied hours before seemed made just before it was back.
    #[test]
    fn a_copy_is_as_old_as_it_is_though_the_computer_slept_since() {
        let secs = Duration::from_secs;
        let hours = |h: u64| secs(h * 3600);
        for (theirs, want) in [
            // Copied there while it slept, and before the copy here.
            (hours(1), Offer::Put),
            (hours(9), Offer::Older),
            // At the same moment: the server's.
            (hours(8) + secs(2), Offer::Put),
            (hours(8) + secs(2) + Duration::from_millis(1), Offer::Older),
        ] {
            for what in ["theirs", "old"] {
                let now = Instant::now() + secs(60);
                let mut m = mine(now);
                m.lost(now);
                m.copied(None, text("new"), Sent::Not, changed(now));
                let met = now + secs(2);
                assert!(m.back(met, real(met).after(hours(8))));
                assert_eq!(offered_aged(&mut m, what, theirs, met), want);
                let due = m.due(met).map(|(f, _, age)| (Some(f), age));
                let goes = want == Offer::Older;
                let age = hours(8) + secs(2);
                assert_eq!(due, goes.then_some((fp("new"), age)), "{what}, {theirs:?}");
            }
        }
    }

    #[test]
    fn what_was_emptied_or_is_a_secret_here_does_not_win_by_its_time() {
        let secs = Duration::from_secs;
        let now = Instant::now() + secs(60);
        let lost = || {
            let mut m = mine(now);
            m.lost(now);
            m.copied(None, text("new"), Sent::Not, changed(now + secs(1)));
            m
        };
        let met = now + secs(30);
        let mut m = lost();
        m.emptied(emptied(now + secs(2)));
        m.back(met, real(met));
        assert_eq!(offered_aged(&mut m, "theirs", secs(29), met), Offer::Put);

        // A change after the copy, which only the clipboard knows of.
        let mut m = lost();
        assert!(m.back(met, real(met)));
        let secret = changed(now + secs(2));
        let got = m.offered(fp("theirs"), Some(secs(29)), Some(secret), met);
        assert_eq!(got, Offer::Put);
    }

    #[test]
    fn a_copy_made_while_the_connection_was_lost_wins_over_what_both_had() {
        for sent in [Sent::As(3), Sent::Not] {
            let now = Instant::now() + Duration::from_secs(60);
            let mut m = mine(now);
            m.copied(None, text("new"), sent, changed(now));
            m.lost(now + Duration::from_secs(5));
            let back = now + Duration::from_secs(8);
            assert!(m.back(back, real(back)));
            assert_eq!(offered(&mut m, "old", back), Offer::Older, "{sent:?}");
            assert_eq!(m.due(now), None, "another connection");
            let (f, t, _) = m.due(back).unwrap();
            assert_eq!((Some(f), &*t), (fp("new"), &text("new")));
            assert_eq!(m.due(back), None, "twice");
            // Copied there again meanwhile.
            assert_eq!(offered(&mut m, "old", back), Offer::Put);
        }
    }

    #[test]
    fn it_wins_too_when_the_connection_is_lost_again_right_away() {
        let now = Instant::now() + Duration::from_secs(60);
        let mut m = mine(now);
        m.lost(now);
        m.copied(None, text("new"), Sent::Not, changed(now));
        let mut at = now;
        for _ in 0..4 {
            at += Duration::from_secs(5);
            assert!(m.back(at, real(at)));
            at += Duration::from_millis(500);
            m.lost(at);
        }
        at += Duration::from_secs(5);
        assert!(m.back(at, real(at)));
        assert_eq!(offered(&mut m, "old", at), Offer::Older);
        assert!(m.due(at).is_some());
    }

    #[test]
    fn what_the_server_copied_meanwhile_or_has_is_left() {
        let now = Instant::now() + Duration::from_secs(60);
        let mut m = mine(now);
        m.lost(now);
        m.copied(None, text("new"), Sent::Not, changed(now));
        assert!(m.back(now, real(now)));
        assert_eq!(offered(&mut m, "theirs", now), Offer::Put);
        assert_eq!(m.due(now), None, "newer there");

        let mut m = mine(now);
        m.copied(None, text("new"), Sent::As(1), changed(now));
        m.lost(now);
        assert!(m.back(now, real(now)));
        assert_eq!(offered(&mut m, "new", now), Offer::Older);
        assert_eq!(m.due(now), None, "it had it");
    }

    #[test]
    fn a_copy_that_got_there_or_long_ago_does_not_go_again() {
        let now = Instant::now() + Duration::from_secs(60);
        let mut m = mine(now);
        m.copied(None, text("new"), Sent::As(1), changed(now));
        let lost = now + UNHEARD + Duration::from_secs(1);
        m.lost(lost);
        assert!(!m.back(lost, real(lost)));
        assert_eq!(
            offered(&mut m, "old", lost),
            Offer::Put,
            "copied there since"
        );

        let mut m = mine(now);
        m.lost(now);
        m.copied(None, text("new"), Sent::Not, changed(now));
        assert!(!m.back(now + KEPT, real(now + KEPT)));

        let mut m = mine(now);
        m.lost(now);
        m.copied(None, text("new"), Sent::Not, changed(now));
        m.server_is(server());
        assert!(!m.back(now, real(now)), "another server");

        let mut m = Mine::default();
        m.copied(None, text("new"), Sent::Not, changed(now));
        assert!(!m.back(now, real(now)), "never connected");
    }

    #[test]
    fn what_was_emptied_here_meanwhile_does_not_come_back() {
        let now = Instant::now() + Duration::from_secs(60);
        let later = now + Duration::from_secs(300);
        // The copy here got there long ago, and the server is to empty it.
        let mut m = mine(now);
        m.copied(None, text("secret"), Sent::As(4), changed(now));
        m.lost(later);
        m.emptied(emptied(later));
        assert!(!m.back(later, real(later)));
        assert_eq!(offered(&mut m, "secret", later), Offer::Emptied(4));

        // It went right before, so that it may not have got there.
        let mut m = mine(now);
        m.copied(None, text("secret"), Sent::As(4), changed(now));
        m.lost(now);
        m.emptied(emptied(now));
        assert!(!m.back(now, real(now)));
        assert_eq!(offered(&mut m, "secret", now), Offer::Emptied(4));

        // Another copied since instead.
        let mut m = mine(now);
        m.copied(None, text("one"), Sent::As(4), changed(now));
        m.lost(now);
        m.copied(None, text("two"), Sent::Not, changed(now));
        assert!(m.back(now, real(now)));
        assert_eq!(offered(&mut m, "one", now), Offer::Older);
        assert_eq!(m.due(now).map(|(f, ..)| f), fp("two"));

        // The server's own stays there.
        let mut m = mine(now);
        m.lost(now);
        m.copied(None, text("new"), Sent::Not, changed(now));
        m.emptied(emptied(now));
        assert!(!m.back(now, real(now)));
        assert_eq!(offered(&mut m, "old", now), Offer::Older);

        // Emptied, and told, long before.
        let mut m = mine(now);
        m.emptied(emptied(now));
        m.lost(later);
        assert!(!m.back(later, real(later)));
        assert_eq!(offered(&mut m, "old", later), Offer::Put);
    }
}
