//! Pasting a copy while it comes in. On a side whose clipboard can offer
//! files before they are in ([`Paste`]: Windows, as virtual files), a copy
//! that is not a drag's goes on the clipboard as soon as it starts coming
//! in, and a paste reads its files while they come through a [`Feed`], the
//! file manager showing how far its own copy got. The end of every file
//! waits for the SHA-256 of the whole copy (see [`super::stream`]).
//!
//! A copy found to be a drag's only after it went on the clipboard is taken
//! off again, as is one that failed, each only if the clipboard still holds
//! it. A copy that is in stays on the clipboard: later pastes read it from
//! its folder, kept while the clipboard holds it. A newer clipboard change
//! calls off a copy still coming in only while no paste reads it
//! ([`Pasting::read`]).

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::lock;
use super::stream::Feed;

/// A clipboard that can offer files before they are in.
pub trait Paste: Send + Sync {
    /// Asks for the files of `feed` to go on the clipboard in place of what
    /// is there, and returns at once; asks are carried out in the order
    /// they come. The answer says whether the files went.
    fn offer(&self, feed: Arc<Feed>) -> Answer;

    /// Asks for copy `id` to be taken off the clipboard, if it is what the
    /// clipboard holds.
    fn withdraw(&self, id: u64);
}

enum Said {
    Waiting,
    Given(Result<(), String>),
    /// The asker stopped waiting.
    GaveUp,
}

/// The answer to [`Paste::offer`]: given once by the clipboard, waited for
/// by the asker.
#[derive(Clone)]
pub struct Answer(Arc<(Mutex<Said>, Condvar)>);

impl Default for Answer {
    fn default() -> Answer {
        Answer::new()
    }
}

impl Answer {
    /// An answer still to be given.
    pub fn new() -> Answer {
        Answer(Arc::new((Mutex::new(Said::Waiting), Condvar::new())))
    }

    /// An answer given already.
    pub fn given(r: Result<(), String>) -> Answer {
        let a = Answer::new();
        a.give(r);
        a
    }

    /// Whether the asker still waits: when not, there is nothing to do.
    pub fn wanted(&self) -> bool {
        matches!(*lock(&self.0.0), Said::Waiting)
    }

    /// Gives the answer. False when the asker stopped waiting first: what
    /// was done for it is to be undone.
    pub fn give(&self, r: Result<(), String>) -> bool {
        let mut s = lock(&self.0.0);
        if !matches!(*s, Said::Waiting) {
            return false;
        }
        *s = Said::Given(r);
        self.0.1.notify_all();
        true
    }

    /// Waits up to `limit` for the answer; past it, the ask is given up.
    pub fn wait(&self, limit: Duration) -> Result<(), String> {
        let until = Instant::now() + limit;
        let mut s = lock(&self.0.0);
        loop {
            match &*s {
                Said::Given(r) => return r.clone(),
                Said::GaveUp => return Err("given up".into()),
                Said::Waiting => {}
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                *s = Said::GaveUp;
                return Err(format!(
                    "the clipboard did not answer in {} s",
                    limit.as_secs()
                ));
            }
            s = self
                .0
                .1
                .wait_timeout(s, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// A copy offered on the clipboard while it comes in.
struct Pasted {
    feed: Arc<Feed>,
    /// Found to be a drag's, and taken off the clipboard.
    drag: bool,
}

/// How a copy that came in whole goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Landed {
    /// It is not on the clipboard (never was, or was taken off as a
    /// drag's): its paths go there, unless the watcher took it.
    Off,
    /// On the clipboard, and stays.
    On,
    /// On the clipboard, but the watcher took it: taken off.
    TakeOff,
}

/// The copy on the clipboard while it comes in, if any. Says what to do;
/// the caller asks the [`Paste`].
#[derive(Default)]
pub(crate) struct Pasting {
    now: Option<Pasted>,
}

impl Pasting {
    /// `feed`'s copy, starting to come in, goes on the clipboard. Returns
    /// the one before, if any, still coming: it is to fail and go off.
    pub fn start(&mut self, feed: Arc<Feed>) -> Option<(Arc<Feed>, bool)> {
        self.now
            .replace(Pasted { feed, drag: false })
            .map(|p| (p.feed, !p.drag))
    }

    /// Copy `id` did not go on the clipboard after all.
    pub fn forget(&mut self, id: u64) {
        if self.of(id) {
            self.now = None;
        }
    }

    fn of(&self, id: u64) -> bool {
        self.now.as_ref().is_some_and(|p| p.feed.id() == id)
    }

    /// A part of copy `id` came; the watcher says whether it is a drag's.
    /// True when it is to be taken off the clipboard now.
    pub fn part(&mut self, id: u64, drag: bool) -> bool {
        let Some(p) = self.now.as_mut().filter(|p| p.feed.id() == id) else {
            return false;
        };
        p.feed.progress();
        if drag && !p.drag {
            p.drag = true;
            return true;
        }
        false
    }

    /// Copy `id` is in and its SHA-256 matches; `taken` when the watcher
    /// took it. Only for a checked copy: its readers get the last bytes.
    pub fn received(&mut self, id: u64, taken: bool) -> Landed {
        if !self.of(id) {
            return Landed::Off;
        }
        let p = self.now.take().expect("checked above");
        p.feed.done();
        match (p.drag, taken) {
            (true, _) => Landed::Off,
            (false, true) => Landed::TakeOff,
            (false, false) => Landed::On,
        }
    }

    /// Copy `id` is not coming, for `why`. True when it is to be taken off
    /// the clipboard.
    pub fn failed(&mut self, id: u64, why: &str) -> bool {
        if !self.of(id) {
            return false;
        }
        let p = self.now.take().expect("checked above");
        p.feed.fail(why);
        !p.drag
    }

    /// Whether a paste reads copy `id` off the clipboard: a newer clipboard
    /// change then leaves it to come in whole.
    pub fn read(&self, id: u64) -> bool {
        self.now
            .as_ref()
            .is_some_and(|p| p.feed.id() == id && !p.drag && p.feed.reading())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::Entry;
    use crate::files::stream::State;
    use crate::files::stream::tests::{TempDir, file};
    use std::thread;

    fn feed(t: &TempDir, id: u64) -> Arc<Feed> {
        let entries: Arc<[Entry]> = Arc::from(vec![file("a.bin", 4)]);
        Feed::new(id, t.0.join(format!("{id:016x}")), entries)
    }

    #[test]
    fn a_copy_that_comes_in_whole_stays_on_the_clipboard_checked() {
        let t = TempDir::new("paste-in");
        let mut p = Pasting::default();
        let f = feed(&t, 1);
        assert!(p.start(f.clone()).is_none());
        assert!(!p.part(1, false));
        assert!(!p.part(2, true), "another copy");
        assert_eq!(f.state(), State::Coming);
        assert_eq!(p.received(2, false), Landed::Off, "never offered");
        assert_eq!(p.received(1, false), Landed::On);
        assert_eq!(f.state(), State::Done);
        assert_eq!(p.received(1, false), Landed::Off, "once");
    }

    #[test]
    fn a_copy_found_to_be_a_drags_goes_off_once() {
        let t = TempDir::new("paste-drag");
        let mut p = Pasting::default();
        let f = feed(&t, 1);
        p.start(f.clone());
        assert!(p.part(1, true), "taken off");
        assert!(!p.part(1, true), "only once");
        assert!(!p.read(1), "a drag's is not read off the clipboard");
        // In whole: off already, so its paths go on unless taken.
        assert_eq!(p.received(1, false), Landed::Off);
        assert_eq!(f.state(), State::Done);

        // Found out only as it came in whole.
        let g = feed(&t, 2);
        p.start(g.clone());
        assert_eq!(p.received(2, true), Landed::TakeOff);
        assert_eq!(g.state(), State::Done);
    }

    #[test]
    fn a_failed_copy_goes_off_and_its_readers_hear_why() {
        let t = TempDir::new("paste-fail");
        let mut p = Pasting::default();
        let f = feed(&t, 1);
        p.start(f.clone());
        assert!(!p.failed(2, "x"), "another copy");
        assert!(p.failed(1, "called off"));
        assert_eq!(f.state(), State::Failed("called off".into()));
        assert!(!p.failed(1, "again"));

        let g = feed(&t, 2);
        p.start(g.clone());
        p.part(2, true);
        assert!(!p.failed(2, "x"), "off already");
    }

    #[test]
    fn only_a_copy_a_paste_reads_outlives_a_newer_change() {
        let t = TempDir::new("paste-read");
        let mut p = Pasting::default();
        let f = feed(&t, 1);
        p.start(f.clone());
        assert!(!p.read(1), "nobody reads it");
        f.read_begins();
        assert!(p.read(1));
        assert!(!p.read(2), "another copy");
        p.forget(2);
        assert!(p.read(1), "forgetting another copy leaves it");
        p.forget(1);
        assert!(!p.read(1), "not on the clipboard");
    }

    #[test]
    fn a_copy_starting_replaces_the_one_before() {
        let t = TempDir::new("paste-replace");
        let mut p = Pasting::default();
        let (f, g) = (feed(&t, 1), feed(&t, 2));
        p.start(f.clone());
        let (old, on) = p.start(g).unwrap();
        assert_eq!(old.id(), 1);
        assert!(on, "still on the clipboard");
        assert_eq!(p.received(1, false), Landed::Off);
        assert_eq!(p.received(2, false), Landed::On);
    }

    #[test]
    fn an_answer_is_given_once_and_one_given_up_is_undone() {
        let a = Answer::new();
        let b = a.clone();
        let giver = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            b.give(Ok(()))
        });
        assert_eq!(a.wait(Duration::from_secs(60)), Ok(()));
        assert!(giver.join().unwrap(), "taken");
        assert!(!a.give(Err("late".into())), "once");
        assert_eq!(a.wait(Duration::ZERO), Ok(()));

        let late = Answer::new();
        assert!(late.wanted());
        assert!(late.wait(Duration::from_millis(20)).is_err());
        assert!(!late.wanted(), "nobody waits");
        assert!(!late.give(Ok(())), "to be undone");

        assert_eq!(
            Answer::given(Err("no".into())).wait(Duration::ZERO),
            Err("no".into())
        );
    }
}
