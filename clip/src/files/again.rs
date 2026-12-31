//! The copy of files for the clipboard that went last, to send it again
//! once the peer is back when the connection was lost under it: the peer has
//! nothing of it then, and the user would have to copy the files again to
//! know. From the start, as what came of it there is gone.
//!
//! Not once anything newer was copied on either side, nor for ever.
//!
//! One passed on from another peer ([`Files::send_fed`]) goes again from
//! where it came in here, which is kept for that ([`Fed`]).

use super::stream::State;
use super::*;

/// How long after the connection was lost a copy still goes again.
pub const KEPT: Duration = Duration::from_secs(600);
/// How often one copy goes again: one that costs the connection each time is
/// not to do so for ever.
const TRIES: u32 = 3;
/// How long after a channel is there the copy goes again: the threads of the
/// one before are over, and what the peer copied meanwhile came, which is
/// newer.
pub const SETTLES: Duration = Duration::from_secs(1);
/// A copy all written goes again when the channel went before the peer said
/// that it is in (`proto::FILES_SAY_IN`). Of a peer that never says so (up to
/// 0.4.4), one written this long before may not have got there: a peer that
/// went silent is given up on after 3 to 4 seconds. Only one of up to
/// [`UNHEARD_MAX`] bytes then, as one that did get there goes twice.
pub const UNHEARD: Duration = Duration::from_secs(6);
const UNHEARD_MAX: u64 = 64 << 20;

/// A copy that came in whole: its id, and what its `Msg::FileDone` said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameIn {
    pub(super) id: u64,
    pub(super) sha256: [u8; 32],
}

/// The copy for the clipboard that went last.
#[derive(Debug, Clone)]
pub struct Last {
    pub(super) id: u64,
    pub(super) paths: Vec<PathBuf>,
    pub(super) tries: u32,
    fate: Fate,
    /// What it is sent from, when that is a copy coming in, or in already.
    fed: Option<Arc<Fed>>,
}

/// Holds the folder of a copy passed on, for it to go again, until
/// [`let_go`] of it.
#[derive(Default)]
struct Fed(Mutex<Option<Arc<Feed>>>);

impl std::fmt::Debug for Fed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let id = lock(&self.0).as_ref().map(|f| f.id());
        f.debug_tuple("Fed").field(&id).finish()
    }
}

/// Every [`Fed`] of the process.
static FED: Mutex<Vec<Weak<Fed>>> = Mutex::new(Vec::new());

fn fed_from(dir: &Path) -> Vec<Arc<Fed>> {
    let all: Vec<Arc<Fed>> = lock(&FED).iter().filter_map(Weak::upgrade).collect();
    let of = |f: &Arc<Fed>| lock(&f.0).as_ref().is_some_and(|f| f.dir() == dir);
    all.into_iter().filter(of).collect()
}

/// Whether the copy folder `dir` is held for a copy to go again.
pub fn holds(dir: &Path) -> bool {
    !fed_from(dir).is_empty()
}

/// What is sent from the copy folder `dir` does not go again.
pub fn let_go(dir: &Path) {
    for f in fed_from(dir) {
        let feed = lock(&f.0).take();
        drop(feed);
    }
}

#[derive(Debug, Clone, Copy)]
enum Fate {
    /// Queued or being sent.
    Going,
    /// All of its bytes were written, and the peer did not say that they
    /// are in.
    Written(Instant, u64),
    /// The channel went before it was over.
    Cut(Instant),
}

impl Last {
    pub(super) fn new(id: u64, paths: Vec<PathBuf>, tries: u32) -> Last {
        Last {
            id,
            paths,
            tries,
            fate: Fate::Going,
            fed: None,
        }
    }

    /// Sent from `feed`.
    pub(super) fn from(mut self, feed: Arc<Feed>) -> Last {
        let fed = Arc::new(Fed(Mutex::new(Some(feed))));
        let mut all = lock(&FED);
        all.retain(|f| f.strong_count() > 0);
        all.push(Arc::downgrade(&fed));
        self.fed = Some(fed);
        self
    }

    /// The copy coming in through `feed`, for a peer that is away: it goes as
    /// that is back.
    pub fn waiting(feed: Arc<Feed>) -> Last {
        let mut last = Last::new(feed.id(), top_paths(&feed), 0).from(feed);
        last.cut();
        last
    }

    /// The copy it is sent from: `None` when that is of no peer's, or not to
    /// be had any more.
    pub fn feed(&self) -> Option<Arc<Feed>> {
        let feed = lock(&self.fed.as_ref()?.0).clone()?;
        (!matches!(feed.state(), State::Failed(_))).then_some(feed)
    }

    /// Whether it is to go again, sent from copy `id` coming in.
    pub fn waits_for(&self, id: u64) -> bool {
        self.due() && self.feed().is_some_and(|f| f.id() == id)
    }

    /// The peer `says` when it is in, or never does.
    pub(super) fn written(&mut self, bytes: u64, says: bool) {
        self.fate = Fate::Written(Instant::now(), bytes);
        if bytes > UNHEARD_MAX && !says {
            // As it does not go again, its folder may go.
            if let Some(f) = self.fed.take() {
                *lock(&f.0) = None;
            }
        }
    }

    /// It ended as its channel did.
    pub(super) fn cut(&mut self) {
        if !matches!(self.fate, Fate::Cut(_)) {
            self.fate = Fate::Cut(Instant::now());
        }
    }

    /// The channel it went over is gone, whose peer `says` when a copy is in,
    /// or never does.
    pub(super) fn channel_gone(&mut self, says: bool) {
        if let Fate::Written(at, bytes) = self.fate
            && (says || at.elapsed() < UNHEARD && bytes <= UNHEARD_MAX)
        {
            self.cut();
        }
    }

    /// Whether it is to go again.
    pub(super) fn due(&self) -> bool {
        matches!(self.fate, Fate::Cut(at) if at.elapsed() < KEPT)
            && self.tries < TRIES
            && (self.fed.is_none() || self.feed().is_some())
    }
}

/// Where the files and folders of the copy of `feed` lie.
pub(super) fn top_paths(feed: &Feed) -> Vec<PathBuf> {
    let tops = list::top_level(feed.entries()).into_iter();
    tops.map(|n| feed.dir().join(n)).collect()
}

impl Files {
    /// The peer is `who` from now on: what did not get to another one does
    /// not go to it.
    pub fn peer_is(&self, who: proto::Fingerprint) {
        if lock(&self.shared.who)
            .replace(who)
            .is_some_and(|w| w != who)
        {
            self.changed_here();
            lock(&self.shared.incoming).came_in = None;
        }
    }

    /// Something was copied here that does not go to the peer: the copy
    /// before it does not go again.
    pub fn changed_here(&self) {
        lock(&self.shared.out).last = None;
    }

    /// The copy for the clipboard that would not get to the peer if it went
    /// now, for [`Files::take_up`].
    pub fn unsent(&self) -> Option<Last> {
        let (mut last, says) = {
            let out = lock(&self.shared.out);
            (out.last.clone()?, out.peer_says())
        };
        match last.fate {
            Fate::Going => last.cut(),
            _ => last.channel_gone(says),
        }
        last.due().then_some(last)
    }

    /// The copy of another peer's that would go again now.
    pub fn feed_again(&self) -> Option<Arc<Feed>> {
        let last = lock(&self.shared.out).last.clone()?;
        last.due().then(|| last.feed()).flatten()
    }

    /// Whether what was passed on of copy `id` is to go again once there is a
    /// channel ([`Last::waits_for`]).
    pub fn waits_for(&self, id: u64) -> bool {
        let last = lock(&self.shared.out).last.clone();
        last.is_some_and(|l| l.waits_for(id))
    }

    /// Copy `id` was passed on [`UNHEARD`] ago or before: when all of it was
    /// written, it got there, unless the peer would have said so.
    pub fn got_there(&self, id: u64) {
        let there = |l: &mut Last| {
            matches!(l.fate, Fate::Written(..)) && l.feed().is_some_and(|f| f.id() == id)
        };
        let mut out = lock(&self.shared.out);
        if !out.peer_says() {
            out.last.take_if(there);
        }
    }

    /// The copy of the peer's for the clipboard that came in last, for
    /// [`Files::say_in`].
    pub fn came_in(&self) -> Option<CameIn> {
        lock(&self.shared.incoming).came_in
    }

    /// Tells the peer that `copy` came in, through another [`Files`]: it may
    /// not have heard so as the connection was lost right then, and would
    /// send it again.
    pub fn say_in(&self, copy: CameIn) {
        self.shared.say_in(copy);
    }

    /// Whether a copy of the peer's for the clipboard is coming in, or was
    /// as the connection was lost; `None` when it offered none.
    pub fn clip_coming(&self) -> Option<bool> {
        lock(&self.shared.incoming).clip.map(|(_, coming)| coming)
    }

    /// Takes over `last`, which did not get to the same peer through another
    /// [`Files`].
    pub fn take_up(&self, last: Last) {
        lock(&self.shared.out).last.get_or_insert(last);
    }

    /// Sends the copy the connection was lost under again, [`SETTLES`] from
    /// now, if there is one by then and a channel for it.
    pub fn send_again_soon(self: &Arc<Self>) {
        if lock(&self.shared.out).last.is_none() {
            return;
        }
        let me = Arc::downgrade(self);
        let spawned = thread::Builder::new()
            .name("files-resend".into())
            .spawn(move || {
                thread::sleep(SETTLES);
                if let Some(f) = me.upgrade() {
                    f.send_again();
                }
            });
        if let Err(e) = spawned {
            note(&format!("the copy cut off does not go again: {e}"));
        }
    }

    /// The id it goes as, when a copy goes again.
    pub fn send_again(&self) -> Option<u64> {
        if !self.attached() {
            return None;
        }
        let last = lock(&self.shared.out).last.clone().filter(Last::due)?;
        let id = new_id();
        let (feed, again) = (last.feed(), Some((last.id, last.tries + 1)));
        if last.fed.is_some() && feed.is_none() {
            return None;
        }
        let sent = self.queue(id, last.paths, false, feed, again);
        if sent {
            note(&format!(
                "copy {:016x} was cut off with the connection: sending it again as copy {id:016x}",
                last.id
            ));
        }
        sent.then_some(id)
    }
}
