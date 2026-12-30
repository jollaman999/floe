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
use clip::{Formats, fingerprint};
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
    /// Since the connection after the one `last` may be lost with.
    met: Option<Met>,
}

struct Copied {
    fp: u64,
    formats: Arc<Formats>,
    at: Instant,
    sent: bool,
}

struct Met {
    at: Instant,
    /// The server's older offer came, and was not put.
    passed: bool,
}

/// What [`Mine::due`] says is to go to the server.
pub(crate) type Due = (u64, Arc<Formats>);

impl Mine {
    /// The server is `who` from now on; what was for another one does not go
    /// to it.
    pub fn server_is(&mut self, who: Fingerprint) {
        if self.server.replace(who) != Some(who) {
            (self.last, self.met) = (None, None);
            self.known.clear();
        }
    }

    /// `formats`, of fingerprint `fp`, were copied here, and `sent` or not.
    /// Nothing is kept before the first connection.
    pub fn copied(&mut self, fp: Option<u64>, formats: Formats, sent: bool, now: Instant) {
        self.met = None;
        self.got_there();
        if self.server.is_none() {
            return;
        }
        let Some(fp) = fp.or_else(|| fingerprint(&formats)) else {
            return;
        };
        self.last = Some(Copied {
            fp,
            formats: Arc::new(formats),
            at: now,
            sent,
        });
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
    pub fn emptied(&mut self) {
        self.met = None;
        self.got_there();
    }

    /// The connection is gone. Files sent are left to the file channel (see
    /// `clip::files::again`).
    pub fn lost(&mut self, now: Instant) {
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
            return false;
        }
        self.met = Some(Met {
            at: now,
            passed: false,
        });
        self.last.as_ref().is_some_and(|l| !l.sent)
    }

    /// What is to go to the server on the connection of `met`, taken for
    /// sent from now on.
    pub fn due(&mut self, met: Instant) -> Option<Due> {
        if self.met.as_ref().is_none_or(|m| m.at != met) {
            return None;
        }
        let l = self.last.as_mut().filter(|l| !l.sent)?;
        (l.sent, l.at) = (true, Instant::now());
        Some((l.fp, l.formats.clone()))
    }

    /// The server offers `fp`: whether that is older than the copy made
    /// here, or that copy itself, and is not to be put. Else it is the
    /// newest on both sides.
    pub fn older(&mut self, fp: Option<u64>, now: Instant) -> bool {
        if let (Some(fp), Some(l), Some(met)) = (fp, &mut self.last, &mut self.met)
            && !met.passed
            && now.saturating_duration_since(met.at) < MET
            && (l.fp == fp || self.known.contains(&fp))
        {
            met.passed = true;
            // It has it.
            l.sent |= l.fp == fp;
            return true;
        }
        self.theirs(fp);
        false
    }

    /// Something of the server's goes on the clipboard, of fingerprint `fp`.
    pub fn theirs(&mut self, fp: Option<u64>) {
        self.met = None;
        self.got_there();
        if let Some(fp) = fp {
            self.knows(fp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cliplink::tests::text;

    fn fp(t: &str) -> Option<u64> {
        fingerprint(&text(t))
    }

    /// Connected before, with "old" on both sides.
    fn mine() -> Mine {
        let mut m = Mine::default();
        m.server_is(proto::Identity::generate().unwrap().fingerprint());
        assert!(!m.back(Instant::now()));
        assert!(!m.older(fp("old"), Instant::now()));
        m
    }

    #[test]
    fn a_copy_made_while_the_connection_was_lost_wins_over_what_both_had() {
        for sent in [true, false] {
            let mut m = mine();
            let now = Instant::now();
            m.copied(None, text("new"), sent, now);
            m.lost(now + Duration::from_secs(5));
            let back = now + Duration::from_secs(8);
            assert!(m.back(back));
            assert!(m.older(fp("old"), back), "{sent}");
            assert_eq!(m.due(now), None, "another connection");
            let (f, t) = m.due(back).unwrap();
            assert_eq!((Some(f), &*t), (fp("new"), &text("new")));
            assert_eq!(m.due(back), None, "twice");
            // Copied there again meanwhile.
            assert!(!m.older(fp("old"), back));
        }
    }

    #[test]
    fn what_the_server_copied_meanwhile_or_has_is_left() {
        let now = Instant::now();
        let mut m = mine();
        m.copied(None, text("new"), false, now);
        assert!(m.back(now));
        assert!(!m.older(fp("theirs"), now));
        assert_eq!(m.due(now), None, "newer there");

        let mut m = mine();
        m.copied(None, text("new"), true, now);
        m.lost(now);
        assert!(m.back(now));
        assert!(m.older(fp("new"), now));
        assert_eq!(m.due(now), None, "it had it");
    }

    #[test]
    fn a_copy_that_got_there_emptied_or_long_ago_does_not_go_again() {
        let now = Instant::now();
        let mut m = mine();
        m.copied(None, text("new"), true, now);
        m.lost(now + UNHEARD);
        assert!(!m.back(now + UNHEARD));
        assert!(!m.older(fp("old"), now), "copied there since");

        let mut m = mine();
        m.copied(None, text("new"), false, now);
        m.emptied();
        assert!(!m.back(now));

        let mut m = mine();
        m.copied(None, text("new"), false, now);
        assert!(!m.back(now + KEPT));

        let mut m = mine();
        m.copied(None, text("new"), false, now);
        m.server_is(proto::Identity::generate().unwrap().fingerprint());
        assert!(!m.back(now), "another server");

        let mut m = Mine::default();
        m.copied(None, text("new"), false, now);
        assert!(!m.back(now), "never connected");
    }
}
