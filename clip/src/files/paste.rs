//! Pasting a copy while it comes in. On a side whose clipboard can offer
//! files before they are in ([`Paste`]: Windows, as virtual files), a copy
//! that is not a drag's goes on the clipboard as soon as it starts coming
//! in, and a paste reads its files while they come through a [`Feed`], the
//! file manager showing how far its own copy got. The end of every file
//! waits for the SHA-256 of the whole copy (see [`super::stream`]).
//!
//! A copy found to be a drag's only after it went on the clipboard is taken
//! off again, as is one that failed, each only if the clipboard still holds
//! it. A copy offered after another takes the clipboard; the one before
//! goes on coming in for a paste reading it, and stays off the clipboard
//! once in. A copy that is in stays on the clipboard: later pastes read it from
//! its folder, kept while the clipboard holds it. A newer clipboard change,
//! or a newer copy from the peer, calls off a copy still coming in only
//! while no paste reads it ([`Pasting::read`]); one a paste reads comes in
//! whole, no longer what the clipboard holds ([`Pasting::passed`]).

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

    /// Gives the ask up if it is still waiting: [`Answer::wait`] returns at
    /// once, and an answer given later is to be undone.
    pub fn give_up(&self) {
        let mut s = lock(&self.0.0);
        if matches!(*s, Said::Waiting) {
            *s = Said::GaveUp;
            self.0.1.notify_all();
        }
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
    /// What the clipboard was given last: no copy offered after it.
    on: bool,
}

/// How a copy that came in whole goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Landed {
    /// It is not on the clipboard (never was, or was taken off as a
    /// drag's): its paths go there, unless the watcher took it.
    Off,
    /// On the clipboard, and stays.
    On,
    /// It was on the clipboard, but another copy or a newer clipboard
    /// change went there after it: it stays off it, kept for the paste that
    /// read it while it came.
    Replaced,
    /// On the clipboard, but the watcher took it: taken off.
    TakeOff,
}

/// The copies offered on the clipboard while they come in, still coming.
/// Says what to do; the caller asks the [`Paste`].
#[derive(Default)]
pub(crate) struct Pasting {
    now: Vec<Pasted>,
}

impl Pasting {
    /// `feed`'s copy, starting to come in, goes on the clipboard. The ones
    /// offered before it are no longer what the clipboard holds, but go on
    /// coming in: a paste may read them, or they turn out to be a drag's.
    pub fn start(&mut self, feed: Arc<Feed>) {
        let id = feed.id();
        self.now.retain(|p| p.feed.id() != id);
        for p in &mut self.now {
            p.on = false;
        }
        self.now.push(Pasted {
            feed,
            drag: false,
            on: true,
        });
    }

    /// The clipboard changed past copy `id`, which goes on coming in for
    /// the paste reading it: it is no longer what the clipboard holds.
    pub fn passed(&mut self, id: u64) {
        if let Some(p) = self.now.iter_mut().find(|p| p.feed.id() == id) {
            p.on = false;
        }
    }

    /// Copy `id` did not go on the clipboard after all.
    pub fn forget(&mut self, id: u64) {
        self.now.retain(|p| p.feed.id() != id);
    }

    fn of(&self, id: u64) -> Option<usize> {
        self.now.iter().position(|p| p.feed.id() == id)
    }

    /// A part of copy `id` came; the watcher says whether it is a drag's.
    /// True when it is to be taken off the clipboard now.
    pub fn part(&mut self, id: u64, drag: bool) -> bool {
        let Some(p) = self.now.iter_mut().find(|p| p.feed.id() == id) else {
            return false;
        };
        p.feed.progress();
        if drag && !p.drag {
            p.drag = true;
            return p.on;
        }
        false
    }

    /// Copy `id` is in and its SHA-256 matches; `taken` when the watcher
    /// took it. Only for a checked copy: its readers get the last bytes.
    pub fn received(&mut self, id: u64, taken: bool) -> Landed {
        let Some(i) = self.of(id) else {
            return Landed::Off;
        };
        let p = self.now.remove(i);
        p.feed.done();
        match (p.drag, p.on, taken) {
            (true, _, _) => Landed::Off,
            (false, false, _) => Landed::Replaced,
            (false, true, true) => Landed::TakeOff,
            (false, true, false) => Landed::On,
        }
    }

    /// Copy `id` is not coming, for `why`. True when it is to be taken off
    /// the clipboard.
    pub fn failed(&mut self, id: u64, why: &str) -> bool {
        let Some(i) = self.of(id) else {
            return false;
        };
        let p = self.now.remove(i);
        p.feed.fail(why);
        p.on && !p.drag
    }

    /// Whether a paste reads copy `id` off the clipboard: a newer clipboard
    /// change then leaves it to come in whole.
    pub fn read(&self, id: u64) -> bool {
        self.now
            .iter()
            .any(|p| p.feed.id() == id && !p.drag && p.feed.reading())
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
        p.start(f.clone());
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
    fn a_copy_starting_takes_the_clipboard_and_the_one_before_goes_on() {
        let t = TempDir::new("paste-replace");
        let mut p = Pasting::default();
        let (f, g) = (feed(&t, 1), feed(&t, 2));
        p.start(f.clone());
        f.read_begins();
        p.start(g.clone());
        assert!(p.read(1), "a paste still reads the one before");
        assert!(!p.part(1, true), "off the clipboard already");
        assert!(!p.failed(3, "x"), "another copy");
        assert_eq!(f.state(), State::Coming, "not failed");
        assert_eq!(p.received(1, false), Landed::Off, "a drag's");
        assert_eq!(f.state(), State::Done, "its readers get the end");
        assert_eq!(p.received(2, false), Landed::On);

        // One for the clipboard stays off it once in: its paths do not go
        // over the newer copy.
        let (x, y) = (feed(&t, 5), feed(&t, 6));
        p.start(x.clone());
        x.read_begins();
        p.start(y);
        assert_eq!(p.received(5, false), Landed::Replaced);
        assert_eq!(x.state(), State::Done, "its readers get the end");
        assert_eq!(p.received(6, false), Landed::On);

        // One that fails after another went on is not taken off.
        let (h, k) = (feed(&t, 3), feed(&t, 4));
        p.start(h.clone());
        p.start(k);
        assert!(!p.failed(3, "called off"));
        assert_eq!(h.state(), State::Failed("called off".into()));
        assert!(p.failed(4, "called off"));
    }

    #[test]
    fn a_copy_read_past_a_clipboard_change_stays_off_the_clipboard() {
        let t = TempDir::new("paste-passed");
        let mut p = Pasting::default();
        let (f, g) = (feed(&t, 1), feed(&t, 2));
        p.start(f.clone());
        f.read_begins();
        p.passed(1);
        p.passed(3);
        assert!(p.read(1), "a paste still reads it");
        assert_eq!(p.received(1, false), Landed::Replaced);
        assert_eq!(f.state(), State::Done, "its readers get the end");

        // One that fails after the change is not taken off: the clipboard
        // holds something else.
        p.start(g.clone());
        g.read_begins();
        p.passed(2);
        assert!(!p.failed(2, "called off"));
        assert_eq!(g.state(), State::Failed("called off".into()));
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
