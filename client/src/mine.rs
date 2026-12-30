//! What was copied here last, for when the connection is lost under it: the
//! server never heard of it then, or may not have, and offers what it had
//! before as the client is back, which would go over the newer copy.
//!
//! So the offer the client is met with is not put when it is one both sides
//! had before the copy here, and the copy goes to the server a moment later
//! ([`SETTLES`]). An offer not known here is newer, as far as can be told.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    /// The server is met: its offer came, or something was copied since.
    passed: bool,
}

struct Copied {
    fp: u64,
    formats: Arc<Formats>,
    at: Instant,
    sent: bool,
}

/// What [`Mine::due`] says is to go to the server.
pub(crate) type Due = (u64, Arc<Formats>);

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
    pub fn copied(&mut self, fp: Option<u64>, formats: Formats, sent: Sent, now: Instant) {
        self.got_there();
        if self.server.is_none() {
            return;
        }
        self.changed(false, now);
        let Some(fp) = fp.or_else(|| fingerprint(&formats)) else {
            return;
        };
        if let Sent::As(seq) = sent {
            self.there = Some((fp, seq));
        }
        self.last = Some(Copied {
            fp,
            formats: Arc::new(formats),
            at: now,
            sent: sent != Sent::Not,
        });
    }

    fn changed(&mut self, emptied: bool, at: Instant) {
        self.passed = true;
        self.here = Some(Here { at, emptied });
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
    pub fn emptied(&mut self, now: Instant) {
        self.got_there();
        self.changed(true, now);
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

    /// The server is there again. Returns whether [`Mine::due`] is to be
    /// asked [`SETTLES`] from now, for the connection of `now`.
    pub fn back(&mut self, now: Instant) -> bool {
        let kept = |l: &Copied| now.saturating_duration_since(l.at) < KEPT;
        if !self.last.as_ref().is_some_and(kept) {
            self.last = None;
        }
        self.met = Some(now);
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
        Some((l.fp, l.formats.clone()))
    }

    /// What [`Mine::due`] said went as `seq`.
    pub fn went(&mut self, fp: u64, seq: u32) {
        self.there = Some((fp, seq));
    }

    /// The server offers `fp`. `here` is the change made here last, unless
    /// something of the server's is newer.
    pub fn offered(&mut self, fp: Option<u64>, here: Option<Here>, now: Instant) -> Offer {
        let fresh = |at: Instant, long: Duration| now.saturating_duration_since(at) < long;
        let here =
            here.filter(|h| self.since.is_some_and(|since| h.at >= since) && fresh(h.at, KEPT));
        let last = self.last.as_ref().map(|l| l.fp);
        if let (Some(fp), Some(here)) = (fp, here)
            && !self.passed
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

    /// Connected before, with "old" on both sides.
    fn mine(now: Instant) -> Mine {
        let mut m = Mine::default();
        m.server_is(server());
        assert!(!m.back(now));
        assert_eq!(offered(&mut m, "old", now), Offer::Put);
        m
    }

    fn offered(m: &mut Mine, t: &str, now: Instant) -> Offer {
        let here = m.here();
        m.offered(fp(t), here, now)
    }

    #[test]
    fn a_copy_made_while_the_connection_was_lost_wins_over_what_both_had() {
        for sent in [Sent::As(3), Sent::Not] {
            let now = Instant::now() + Duration::from_secs(60);
            let mut m = mine(now);
            m.copied(None, text("new"), sent, now);
            m.lost(now + Duration::from_secs(5));
            let back = now + Duration::from_secs(8);
            assert!(m.back(back));
            assert_eq!(offered(&mut m, "old", back), Offer::Older, "{sent:?}");
            assert_eq!(m.due(now), None, "another connection");
            let (f, t) = m.due(back).unwrap();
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
        m.copied(None, text("new"), Sent::Not, now);
        let mut at = now;
        for _ in 0..4 {
            at += Duration::from_secs(5);
            assert!(m.back(at));
            at += Duration::from_millis(500);
            m.lost(at);
        }
        at += Duration::from_secs(5);
        assert!(m.back(at));
        assert_eq!(offered(&mut m, "old", at), Offer::Older);
        assert!(m.due(at).is_some());
    }

    #[test]
    fn what_the_server_copied_meanwhile_or_has_is_left() {
        let now = Instant::now() + Duration::from_secs(60);
        let mut m = mine(now);
        m.lost(now);
        m.copied(None, text("new"), Sent::Not, now);
        assert!(m.back(now));
        assert_eq!(offered(&mut m, "theirs", now), Offer::Put);
        assert_eq!(m.due(now), None, "newer there");

        let mut m = mine(now);
        m.copied(None, text("new"), Sent::As(1), now);
        m.lost(now);
        assert!(m.back(now));
        assert_eq!(offered(&mut m, "new", now), Offer::Older);
        assert_eq!(m.due(now), None, "it had it");
    }

    #[test]
    fn a_copy_that_got_there_or_long_ago_does_not_go_again() {
        let now = Instant::now() + Duration::from_secs(60);
        let mut m = mine(now);
        m.copied(None, text("new"), Sent::As(1), now);
        let lost = now + UNHEARD + Duration::from_secs(1);
        m.lost(lost);
        assert!(!m.back(lost));
        assert_eq!(
            offered(&mut m, "old", lost),
            Offer::Put,
            "copied there since"
        );

        let mut m = mine(now);
        m.lost(now);
        m.copied(None, text("new"), Sent::Not, now);
        assert!(!m.back(now + KEPT));

        let mut m = mine(now);
        m.lost(now);
        m.copied(None, text("new"), Sent::Not, now);
        m.server_is(server());
        assert!(!m.back(now), "another server");

        let mut m = Mine::default();
        m.copied(None, text("new"), Sent::Not, now);
        assert!(!m.back(now), "never connected");
    }

    #[test]
    fn what_was_emptied_here_meanwhile_does_not_come_back() {
        let now = Instant::now() + Duration::from_secs(60);
        let later = now + Duration::from_secs(300);
        // The copy here got there long ago, and the server is to empty it.
        let mut m = mine(now);
        m.copied(None, text("secret"), Sent::As(4), now);
        m.lost(later);
        m.emptied(later);
        assert!(!m.back(later));
        assert_eq!(offered(&mut m, "secret", later), Offer::Emptied(4));

        // It went right before, so that it may not have got there.
        let mut m = mine(now);
        m.copied(None, text("secret"), Sent::As(4), now);
        m.lost(now);
        m.emptied(now);
        assert!(!m.back(now));
        assert_eq!(offered(&mut m, "secret", now), Offer::Emptied(4));

        // Another copied since instead.
        let mut m = mine(now);
        m.copied(None, text("one"), Sent::As(4), now);
        m.lost(now);
        m.copied(None, text("two"), Sent::Not, now);
        assert!(m.back(now));
        assert_eq!(offered(&mut m, "one", now), Offer::Older);
        assert_eq!(m.due(now).map(|(f, _)| f), fp("two"));

        // The server's own stays there.
        let mut m = mine(now);
        m.lost(now);
        m.copied(None, text("new"), Sent::Not, now);
        m.emptied(now);
        assert!(!m.back(now));
        assert_eq!(offered(&mut m, "old", now), Offer::Older);

        // Emptied, and told, long before.
        let mut m = mine(now);
        m.emptied(now);
        m.lost(later);
        assert!(!m.back(later));
        assert_eq!(offered(&mut m, "old", later), Offer::Put);
    }
}
