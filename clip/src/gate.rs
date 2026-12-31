//! What a backend reports: drops echoes, stale reads, offers too large to send
//! and copies marked secret, and tells when what was sent went off the
//! clipboard.
//!
//! Of a copy marked secret only a SHA-256 digest of its text is kept, and its
//! bytes are overwritten: a clipboard manager that puts the text back without
//! the mark as the copying program quits (GNOME's does) is not sent either,
//! until something else is copied.
//!
//! What a clipboard manager puts back late, after the peer put or emptied
//! something newer here, is told from a copy by what the clipboard held
//! before and by nobody having used this computer since (see
//! [`State::put_back`]).

use std::collections::VecDeque;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use crate::age::Moment;
use crate::convert::{normalize_html, normalize_text};
use crate::files::{self, MIME_FILES, Notice, TooLarge};
use crate::used::Unused;
use crate::{Formats, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange, bitmap, canonical_mime};

/// How long [`Gate::peer_put`] waits for a read of the clipboard: longer than
/// a program is given to hand over its copy, but for one that never ends.
pub(crate) const READ_MAX: Duration = Duration::from_secs(5);
/// How often it asks meanwhile whether what is to be put is still wanted.
const ASK_EVERY: Duration = Duration::from_millis(20);
/// What this side sent, or the peer put, reported again within this long of
/// the time before, is the same copy: a clipboard manager put it back, or a
/// program told of it twice. Later it was copied again: files may have been
/// changed since, and the other side may hold something else since that it did
/// not tell of (it emptied its clipboard, or a copy marked secret is there).
pub(crate) const SAME_COPY: Duration = Duration::from_secs(2);
/// How many of the copies the clipboard held last are known again.
const KNOWN_MAX: usize = 16;

/// Bytes `proto::Msg::ClipOffer` takes for `formats`: tag, seq, count, then
/// per format a length-prefixed MIME type and a length-prefixed body.
pub fn offer_len(formats: &[(String, Vec<u8>)]) -> usize {
    formats
        .iter()
        .fold(1 + 4 + 4, |n, (m, d)| n + 4 + m.len() + 4 + d.len())
}

fn find<'a>(formats: &'a [(String, Vec<u8>)], want: &str) -> Option<&'a [u8]> {
    formats
        .iter()
        .find(|(m, _)| canonical_mime(m) == Some(want))
        .map(|(_, d)| d.as_slice())
}

/// A digest of what the clipboard holds, the same however the desktop stored
/// it: of the file list if any, else of the text (line ends and trailing NULs
/// ignored), else of the image pixels, else of the HTML. `None` without any
/// of these.
pub fn fingerprint(formats: &[(String, Vec<u8>)]) -> Option<u64> {
    if let Some(paths) = crate::files::files_of(formats) {
        return Some(files_fingerprint(&paths));
    }
    let mut h = DefaultHasher::new();
    if let Some(t) = find(formats, MIME_TEXT) {
        (0u8, normalize_text(t)).hash(&mut h);
    } else if let Some(p) = find(formats, MIME_PNG) {
        match bitmap::png_pixels(p) {
            Ok(pixels) => (1u8, pixels).hash(&mut h),
            Err(_) => (2u8, p).hash(&mut h),
        }
    } else if let Some(html) = find(formats, MIME_HTML) {
        (3u8, normalize_html(html)).hash(&mut h);
    } else {
        return None;
    }
    Some(h.finish())
}

/// Digests of what goes along with what decides the [`fingerprint`]: the
/// HTML of a text or an image, the image of a text. The same text with
/// another formatting is another copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Along {
    html: Option<u64>,
    /// Of the PNG as it is: with a text the image is only told apart from
    /// the one sent with it.
    png: Option<u64>,
}

impl Along {
    fn of(formats: &[(String, Vec<u8>)]) -> Along {
        let digest = |d: &[u8]| {
            let mut h = DefaultHasher::new();
            d.hash(&mut h);
            h.finish()
        };
        let text = find(formats, MIME_TEXT).is_some();
        let png = find(formats, MIME_PNG);
        Along {
            html: find(formats, MIME_HTML)
                .filter(|_| text || png.is_some())
                .map(|h| digest(&normalize_html(h))),
            png: png.filter(|_| text).map(digest),
        }
    }

    /// Whether `self`, read with the same text or image, is what was `sent`:
    /// a clipboard manager may put less of it back, nothing else.
    fn is_of(&self, sent: &Along) -> bool {
        (self.html.is_none() || self.html == sent.html)
            && (self.png.is_none() || self.png == sent.png)
    }
}

/// Leaves of `formats` what one offer can carry: the image goes first, then
/// the HTML, a text alone or not at all. `left` holds the types too large to
/// be read, and gets those that go here. Copied files are not in the offer:
/// of them only the list is left, whatever its size.
fn fit(formats: &mut Formats, left: &mut Vec<&'static str>) {
    let max = proto::MAX_FRAME_LEN;
    let over = offer_len(formats) > max;
    if (over || !left.is_empty()) && files::files_of(formats).is_some() {
        if over {
            formats.retain(|(m, _)| m.eq_ignore_ascii_case(MIME_FILES));
        }
        left.clear();
        return;
    }
    for want in [MIME_PNG, MIME_HTML, MIME_TEXT] {
        if offer_len(formats) <= max {
            break;
        }
        let before = formats.len();
        formats.retain(|(m, _)| canonical_mime(m) != Some(want));
        if formats.len() < before {
            left.push(want);
        }
    }
    // An image or HTML without the text it came with would be pasted in the
    // place of it.
    if left.contains(&MIME_TEXT) {
        formats.clear();
    }
}

/// The [`fingerprint`] of a file list of `paths`.
pub(crate) fn files_fingerprint(paths: &[PathBuf]) -> u64 {
    let mut h = DefaultHasher::new();
    (4u8, paths).hash(&mut h);
    h.finish()
}

/// A copy of `paths` did not get to the peer (refused, stopped, called off,
/// or no file channel): no [`Gate`] of the process takes them for what both
/// sides hold any more, so copying them again sends them.
pub fn files_not_shared(paths: &[PathBuf]) {
    forget(files_fingerprint(paths));
}

/// What [`Gate::deliver`] did with a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// The other side holds this already: it sent it, or it was sent last,
    /// with the same HTML and image, or less of them. What it sent, and the
    /// whole of what was sent last, are that only right after ([`SAME_COPY`]).
    Echo,
    /// A program put back what the clipboard held before, over something
    /// newer of the peer's, with nobody using this computer.
    PutBack,
    /// The clipboard was set, or read again, after this read began.
    Stale,
    /// Larger than one message may be, with nothing in it to send alone.
    TooLarge,
    /// None of the formats.
    Empty,
    /// Nobody watches yet.
    NoWatcher,
    /// The watcher did not send it: nothing was connected, or the
    /// connection went. Copied again, it is reported again.
    Unsent,
    /// The copying program marked it secret (see [`crate::mark`]), or it
    /// is the text of the last copy that was.
    Secret,
    /// What was sent last went off the clipboard, which holds nothing now:
    /// reported as an empty list.
    Cleared,
}

/// What the clipboard is known to hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Held {
    /// Nothing worth telling the peer of, or not known.
    #[default]
    Other,
    /// What this side sent, of this fingerprint.
    Sent(u64),
    /// What the peer put, of this fingerprint.
    Peer(u64),
}

/// A change a program here made: also of what is not shared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Here {
    pub at: Instant,
    /// `at`, on the clock its age is told by.
    pub made: Moment,
    /// It left the clipboard empty.
    pub emptied: bool,
}

impl Here {
    pub fn new(emptied: bool) -> Here {
        Here {
            at: Instant::now(),
            made: Moment::now(),
            emptied,
        }
    }
}

#[derive(Default)]
struct State {
    /// Fingerprint of what both sides are taken to hold.
    shared: Option<u64>,
    /// `shared` came from the peer.
    shared_by_peer: bool,
    /// What went along with `shared`, when this side sent it.
    along: Along,
    /// When `shared` was sent or put, or reported last since.
    reported: Option<Instant>,
    /// `shared`, when what the peer put was copied here again and went back
    /// to it: put by the peer once more, it does not go back again. Clipboard
    /// managers on both sides that put it back late would else send it to and
    /// fro without end.
    went_back: Option<u64>,
    /// What the clipboard holds, as far as this side knows.
    held: Held,
    /// What a program here copied last, sent or not, while the clipboard
    /// holds it.
    mine: Option<u64>,
    /// The change made here last, unless the peer put something since.
    here: Option<Here>,
    /// The fingerprints of what the clipboard held last, newest last.
    known: VecDeque<u64>,
    /// When the peer put or emptied something here last, unless a change was
    /// made here since.
    by_peer: Option<Instant>,
    /// Whether this computer is used, as the desktop tells.
    unused: Option<Unused>,
    /// Since when its keyboard and mouse go to another computer
    /// ([`Sharing::away`]).
    away: Option<Instant>,
    /// Bumped by every set and every read begun; a read delivers only while it
    /// is the latest.
    generation: u64,
    /// `generation` as the peer's copy was taken for emptied last
    /// ([`Gate::peer_clear`]).
    cleared: u64,
    /// The latest read begun, until what became of it is known.
    reading: Option<u64>,
    /// When it began.
    began: Option<Instant>,
    /// The [`secret_digest`] of the text of the last copy marked secret,
    /// until a change of other content.
    secret: Option<Digest>,
    /// A peer is there ([`Sharing::peer`]).
    peer: bool,
    /// When a copy too large to send was read last.
    too_large: Option<Instant>,
}

impl State {
    /// Whether what was read, of fingerprint `fp` with `along`, is what the
    /// peer holds already. Of what the peer put, only `fp` says: the system
    /// or a clipboard manager may give its HTML back in other words. All of
    /// what this side sent or the peer put is the same copy only right after
    /// ([`SAME_COPY`]); less of what this side sent is put back by a clipboard
    /// manager, not copied. Of `files`, `along` says nothing; those the peer
    /// put are in the folder they came into, and never go back.
    fn holds(&self, fp: u64, along: &Along, files: bool, now: Instant) -> bool {
        let right_after = |now: Instant| {
            self.reported
                .is_some_and(|at| now.saturating_duration_since(at) < SAME_COPY)
        };
        if self.shared != Some(fp) {
            false
        } else if self.shared_by_peer {
            // As it was when the read began: a large picture takes a while.
            let read = self.began.map_or(Duration::ZERO, |at| at.elapsed());
            files || self.went_back == Some(fp) || right_after(now.checked_sub(read).unwrap_or(now))
        } else if files || *along == self.along {
            right_after(now)
        } else {
            along.is_of(&self.along)
        }
    }

    /// The clipboard held something of fingerprint `fp`.
    fn knows(&mut self, fp: u64) {
        self.known.retain(|k| *k != fp);
        if self.known.len() >= KNOWN_MAX {
            self.known.pop_front();
        }
        self.known.push_back(fp);
    }

    /// The change made here last is `here`.
    fn changed_here(&mut self, here: Here) {
        self.here = Some(here);
        self.by_peer = None;
    }

    /// When what was read, of fingerprint `fp`, is a copy only if somebody
    /// used this computer since the time returned: the clipboard held it
    /// before, and nobody but the peer changed it since. Copying takes a key
    /// or a button; without any, a program put it back, however late.
    fn put_back(&self, fp: u64) -> Option<Instant> {
        self.by_peer.filter(|_| self.known.contains(&fp))
    }

    /// Whether the keyboard and mouse here went to another computer all the
    /// time since `at`.
    fn away_since(&self, at: Instant) -> bool {
        self.away.is_some_and(|a| a <= at)
    }

    /// A copy too large to send was read: whether the user is told.
    fn tells_too_large(&mut self, now: Instant) -> bool {
        let last = self.too_large.replace(now);
        self.peer && last.is_none_or(|at| now.saturating_duration_since(at) >= SAME_COPY)
    }
}

/// A SHA-256 digest.
type Digest = [u8; 32];

/// Overwrites `bytes` with zeros, in a way the compiler keeps though they
/// are not read again: this copy of a secret does not stay in freed memory
/// (copies the reading made on the way may).
fn wipe(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid, aligned, exclusive reference.
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// SHA-256 of `text` as [`fingerprint`] takes it (line ends and trailing
/// NULs ignored); `None` for a text of nothing.
fn secret_digest(text: &[u8]) -> Option<Digest> {
    let mut t = normalize_text(text);
    let digest = (!t.is_empty()).then(|| {
        let d = ring::digest::digest(&ring::digest::SHA256, &t);
        let mut out = [0; 32];
        out.copy_from_slice(d.as_ref());
        out
    });
    wipe(&mut t);
    digest
}

/// Shared by a backend's threads and the caller of `set`.
pub struct Gate {
    state: Arc<Mutex<State>>,
    /// Told when `reading` is done with.
    read: Condvar,
    on_change: Mutex<Option<OnChange>>,
}

/// The state of every [`Gate`] of the process, for [`forget`]: the copy
/// code that learns a copy did not get through does not know the backend.
static ALL: Mutex<Vec<Weak<Mutex<State>>>> = Mutex::new(Vec::new());

/// No [`Gate`] of the process takes `fp` for what both sides hold any more.
pub(crate) fn forget(fp: u64) {
    let all: Vec<Arc<Mutex<State>>> = lock(&ALL).iter().filter_map(Weak::upgrade).collect();
    for s in all {
        let mut s = lock(&s);
        if s.shared == Some(fp) {
            s.shared = None;
        }
    }
}

/// What a [`Gate`] takes both sides to hold, for the link to set again when
/// the peer is another one ([`Gate::sharing`]); a handle apart from the
/// clipboard, which a slow set holds.
#[derive(Clone)]
pub struct Sharing(Arc<Mutex<State>>);

impl Sharing {
    /// The peer is another one, or came again. When `sending` is the
    /// fingerprint of what the clipboard holds (what this side sent or the
    /// peer put last, nothing having changed it since), that goes to the new
    /// peer and both sides are taken to hold it: true. Otherwise nothing is
    /// taken for what the new peer holds, so copying anything sends it.
    pub fn rejoined(&self, sending: Option<u64>) -> bool {
        let mut s = lock(&self.0);
        let held = match (s.held, sending) {
            (Held::Sent(h), Some(fp)) if h == fp => Some((fp, false)),
            (Held::Peer(h), Some(fp)) if h == fp => Some((fp, true)),
            _ => None,
        };
        match held {
            Some((fp, by_peer)) => {
                s.shared = Some(fp);
                s.shared_by_peer = by_peer;
                true
            }
            None => {
                s.shared = None;
                s.shared_by_peer = false;
                false
            }
        }
    }

    /// The fingerprint of what a program here copied last, sent or not,
    /// while the clipboard holds it.
    pub fn mine(&self) -> Option<u64> {
        lock(&self.0).mine
    }

    /// The change a program here made last, unless the peer put something
    /// since.
    pub fn here(&self) -> Option<Here> {
        lock(&self.0).here
    }

    /// `formats`, of fingerprint `fp`, are about to go to the peer though
    /// not just copied: taken for what both sides hold, if they are what
    /// [`Sharing::mine`] says; returns whether they are.
    pub fn sending(&self, fp: u64, formats: &[(String, Vec<u8>)]) -> bool {
        let along = Along::of(formats);
        let mut s = lock(&self.0);
        if s.mine != Some(fp) {
            return false;
        }
        s.shared = Some(fp);
        s.shared_by_peer = false;
        s.along = along;
        s.reported = Some(Instant::now());
        s.held = Held::Sent(fp);
        true
    }

    /// Has the desktop asked through `unused` whether this computer is used.
    pub fn used_as(&self, unused: Unused) {
        lock(&self.0).unused = Some(unused);
    }

    /// Whether the keyboard and mouse of this computer go to another one
    /// from now on: nothing is copied here with them then.
    pub fn away(&self, away: bool) {
        let mut s = lock(&self.0);
        if !away {
            s.away = None;
        } else if s.away.is_none() {
            s.away = Some(Instant::now());
        }
    }

    /// Whether a peer is `there` from now on: the user is told of a copy
    /// too large to send only then.
    pub fn peer(&self, there: bool) {
        lock(&self.0).peer = there;
    }
}

impl Default for Gate {
    fn default() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let mut all = lock(&ALL);
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&state));
        drop(all);
        Gate {
            state,
            read: Condvar::new(),
            on_change: Mutex::new(None),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `formats`, not none, carry nothing: no bytes, or a text of only
/// NULs. A program clearing the clipboard can put an empty text in place of
/// what it copied.
fn blank(formats: &[(String, Vec<u8>)]) -> bool {
    !formats.is_empty()
        && formats.iter().all(|(m, d)| {
            d.is_empty() || (canonical_mime(m) == Some(MIME_TEXT) && normalize_text(d).is_empty())
        })
}

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn watch(&self, on_change: OnChange) {
        *lock(&self.on_change) = Some(on_change);
    }

    /// What this gate takes both sides to hold, as a handle of its own.
    pub fn sharing(&self) -> Sharing {
        Sharing(self.state.clone())
    }

    /// Records that `formats` from the peer are being put on the clipboard.
    pub fn peer_set(&self, formats: &[(String, Vec<u8>)]) {
        Self::put(&mut lock(&self.state), fingerprint(formats));
    }

    /// [`Gate::peer_set`] of formats of fingerprint `fp`, if they are still
    /// `wanted`: false otherwise, and nothing is recorded. A change being
    /// read is waited for first, and told: it may be what they are not
    /// wanted for. Not waited for any more once they are not. Called right
    /// before they are put, and not while holding what a read waits for.
    pub fn peer_put(&self, fp: Option<u64>, wanted: &dyn Fn() -> bool) -> bool {
        let until = Instant::now() + READ_MAX;
        let mut s = lock(&self.state);
        loop {
            while s.reading.is_some() {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    s.reading = None;
                    break;
                }
                s = self
                    .read
                    .wait_timeout(s, left.min(ASK_EVERY))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                if s.reading.is_some() {
                    drop(s);
                    if !wanted() {
                        return false;
                    }
                    s = lock(&self.state);
                }
            }
            let generation = s.generation;
            // Not asked under the lock: the watcher may hold what it takes.
            drop(s);
            if !wanted() {
                return false;
            }
            s = lock(&self.state);
            if s.generation == generation || Instant::now() >= until {
                Self::put(&mut s, fp);
                return true;
            }
        }
    }

    /// What [`Gate::peer_put`] recorded, of fingerprint `fp`, did not get on
    /// the clipboard after all: it is not taken for what the clipboard
    /// holds, nor for what both sides hold, so copied here it is sent.
    pub fn put_failed(&self, fp: Option<u64>) {
        let mut s = lock(&self.state);
        let Some(fp) = fp.filter(|&fp| s.held == Held::Peer(fp)) else {
            return;
        };
        s.held = Held::Other;
        if s.shared == Some(fp) {
            s.shared = None;
            s.shared_by_peer = false;
        }
    }

    fn put(s: &mut State, fp: Option<u64>) {
        s.generation += 1;
        s.by_peer = Some(Instant::now());
        if let Some(fp) = fp {
            s.knows(fp);
        }
        if fp.is_some() {
            s.shared = fp;
            s.shared_by_peer = true;
            s.reported = Some(Instant::now());
            s.went_back = s.went_back.filter(|b| Some(*b) == fp);
        }
        s.held = fp.map_or(Held::Other, Held::Peer);
        s.mine = None;
        s.here = None;
    }

    /// Whether the clipboard still holds what the peer put last, of
    /// fingerprint `fp`, nothing having changed it since. If so the caller
    /// is to empty it: it is taken for empty from now on, and a read
    /// begun before is stale. It stays what both sides are taken to hold:
    /// a clipboard manager putting it back (Klipper does, on an empty
    /// clipboard) does not send it to the peer that emptied it.
    pub fn peer_clear(&self, fp: u64) -> bool {
        let mut s = lock(&self.state);
        if s.held != Held::Peer(fp) {
            return false;
        }
        s.generation += 1;
        s.cleared = s.generation;
        s.by_peer = Some(Instant::now());
        s.held = Held::Other;
        s.reported = Some(Instant::now());
        true
    }

    /// Emptying the clipboard after [`Gate::peer_clear`] of `fp` failed: it
    /// holds the peer's copy still, unless something came since, and may be
    /// asked to be emptied again.
    pub fn clear_failed(&self, fp: u64) {
        let mut s = lock(&self.state);
        if s.generation == s.cleared && s.held == Held::Other {
            s.held = Held::Peer(fp);
        }
    }

    /// Called before reading the clipboard after a change; pass the result to
    /// [`Gate::deliver`], [`Gate::emptied`] or [`Gate::secret`].
    pub fn begin_read(&self) -> u64 {
        let mut s = lock(&self.state);
        s.generation += 1;
        s.reading = Some(s.generation);
        s.began = Some(Instant::now());
        s.generation
    }

    /// What became of the read begun as `generation` is known, and told; or
    /// it told nothing, and is to be begun again.
    pub(crate) fn read_done(&self, generation: u64) {
        let mut s = lock(&self.state);
        if s.reading == Some(generation) {
            s.reading = None;
            self.read.notify_all();
        }
    }

    /// The clipboard, read since `generation`, holds something not to tell
    /// the peer of. Returns false when the read is stale.
    fn other(&self, generation: u64) -> bool {
        let mut s = lock(&self.state);
        if s.generation != generation {
            return false;
        }
        s.held = Held::Other;
        s.mine = None;
        s.changed_here(Here::new(false));
        true
    }

    /// Reports `formats`, read since [`Gate::begin_read`] returned
    /// `generation`, unless it is an echo, stale, empty or too large. Of
    /// one too large the text goes without its image or HTML ([`fit`]), and
    /// the user is told.
    /// Formats that carry nothing (see [`blank`]) are taken as
    /// [`Gate::emptied`]; none at all is a change to something this side
    /// cannot share, or could not read, and is not. One the watcher did
    /// not send ([`Delivery::Unsent`]) is not taken for what the peer
    /// holds.
    pub fn deliver(&self, generation: u64, formats: Formats) -> Delivery {
        self.deliver_part(generation, formats, Vec::new())
    }

    /// [`Gate::deliver`] of a change of which the types `left` were too
    /// large to be read.
    pub fn deliver_part(
        &self,
        generation: u64,
        formats: Formats,
        left: Vec<&'static str>,
    ) -> Delivery {
        self.deliver_at(generation, formats, left, Instant::now())
    }

    fn deliver_at(
        &self,
        generation: u64,
        formats: Formats,
        left: Vec<&'static str>,
        now: Instant,
    ) -> Delivery {
        let d = self.report(generation, formats, left, now);
        self.read_done(generation);
        d
    }

    fn report(
        &self,
        generation: u64,
        mut formats: Formats,
        mut left: Vec<&'static str>,
        now: Instant,
    ) -> Delivery {
        if left.is_empty() && blank(&formats) {
            return self.report_emptied(generation);
        }
        let len = offer_len(&formats);
        fit(&mut formats, &mut left);
        if !left.is_empty() {
            proto::logln!(
                "clip: clipboard change: {} not sent, over {} bytes ({len} read)",
                left.join(" and "),
                proto::MAX_FRAME_LEN
            );
            if formats.is_empty() || blank(&formats) {
                if self.other(generation) {
                    self.tell_too_large(&left, false, now);
                }
                return Delivery::TooLarge;
            }
        }
        let Some(fp) = fingerprint(&formats) else {
            self.other(generation);
            return Delivery::Empty;
        };
        if self.is_secret(&formats) {
            for (_, d) in &mut formats {
                wipe(d);
            }
            if !self.other(generation) {
                return Delivery::Stale;
            }
            proto::logln!("clip: not shared: the text of the last copy marked secret");
            return Delivery::Secret;
        }
        let along = Along::of(&formats);
        let files = files::files_of(&formats).is_some();
        // Asked under no lock: a desktop that hangs takes seconds not to
        // answer, and what changes meanwhile is newer than this.
        let put_back = {
            let s = lock(&self.state);
            let since = s.put_back(fp);
            let away = since.is_some_and(|at| s.away_since(at));
            let unused = s.unused.clone();
            drop(s);
            since.filter(|&at| away || unused.is_some_and(|u| u(at)))
        };
        // Held across the call, so two reads cannot report out of order.
        let mut on_change = lock(&self.on_change);
        let Some(cb) = on_change.as_mut() else {
            self.other(generation);
            return Delivery::NoWatcher;
        };
        // Taken for sent before the call: a copy of files that cannot go
        // is forgotten during it (`files_not_shared`).
        let before = {
            let mut s = lock(&self.state);
            if s.generation != generation {
                return Delivery::Stale;
            }
            // Something else was copied: the secret's text may go again.
            s.secret = None;
            if s.holds(fp, &along, files, now) {
                s.reported = Some(now);
                s.held = if s.shared_by_peer {
                    Held::Peer(fp)
                } else {
                    Held::Sent(fp)
                };
                return Delivery::Echo;
            }
            // The peer has that itself, or something newer.
            if put_back.is_some() && s.by_peer == put_back {
                if s.shared_by_peer && s.shared == Some(fp) {
                    s.held = Held::Peer(fp);
                    return Delivery::Echo;
                }
                s.held = Held::Other;
                proto::logln!("clip: not sent: put back here by a program, not copied");
                return Delivery::PutBack;
            }
            let before = (s.shared, s.shared_by_peer, s.along, s.reported, s.went_back);
            // Of the peer's, or this side's own since it went back.
            let back = s.shared == Some(fp) && (s.shared_by_peer || s.went_back == Some(fp));
            s.went_back = back.then_some(fp);
            s.shared = Some(fp);
            s.shared_by_peer = false;
            s.along = along;
            s.reported = Some(now);
            s.held = Held::Sent(fp);
            s.mine = Some(fp);
            s.knows(fp);
            s.changed_here(Here::new(false));
            before
        };
        if cb(formats) {
            drop(on_change);
            self.tell_too_large(&left, true, now);
            return Delivery::Sent;
        }
        let mut s = lock(&self.state);
        // A set of the peer's made during the call stays as it put it.
        if s.generation == generation {
            s.held = Held::Other;
            if s.shared == Some(fp) && !s.shared_by_peer {
                (s.shared, s.shared_by_peer, s.along, s.reported, s.went_back) = before;
            }
        }
        Delivery::Unsent
    }

    /// Tells the user what of a copy did not go, its types `left` being too
    /// large, once of a copy and with a peer there to miss it. `rest`:
    /// something of it went.
    fn tell_too_large(&self, left: &[&'static str], rest: bool, now: Instant) {
        if !left.is_empty() && lock(&self.state).tells_too_large(now) {
            files::report(&Notice::TooLarge(TooLarge::of(left, rest)));
        }
    }

    /// The clipboard, read since `generation`, holds nothing at all. When
    /// it held what this side sent, an empty list is reported: the peer
    /// is to empty its own if it still holds that.
    pub fn emptied(&self, generation: u64) -> Delivery {
        let d = self.report_emptied(generation);
        self.read_done(generation);
        d
    }

    fn report_emptied(&self, generation: u64) -> Delivery {
        let mut on_change = lock(&self.on_change);
        {
            let mut s = lock(&self.state);
            if s.generation != generation {
                return Delivery::Stale;
            }
            // Not the peer's emptying seen here.
            if s.mine.take().is_some() || s.held != Held::Other {
                s.changed_here(Here::new(true));
            }
            let Held::Sent(fp) = std::mem::take(&mut s.held) else {
                return Delivery::Empty;
            };
            // Copied again, it goes again: the peer empties its own.
            if s.shared == Some(fp) {
                s.shared = None;
            }
        }
        let Some(cb) = on_change.as_mut() else {
            return Delivery::NoWatcher;
        };
        cb(Formats::new());
        Delivery::Cleared
    }

    /// The clipboard, read since `generation`, holds a copy marked `mark`
    /// (see [`crate::mark`]) with the text `text` (empty when not read):
    /// not sent, and not logged but for the mark. The text is kept only as
    /// a digest, until other content is copied, and overwritten here.
    pub fn secret(&self, generation: u64, mark: &str, mut text: Vec<u8>) -> Delivery {
        let digest = secret_digest(&text);
        wipe(&mut text);
        // Kept even when the read is stale: the secret was on the clipboard
        // and can be put back.
        if digest.is_some() {
            lock(&self.state).secret = digest;
        }
        let current = self.other(generation);
        self.read_done(generation);
        if !current {
            return Delivery::Stale;
        }
        proto::logln!("clip: not shared: marked secret by the copying program ({mark})");
        Delivery::Secret
    }

    /// Whether the text of `formats` is that of the last copy marked secret.
    fn is_secret(&self, formats: &[(String, Vec<u8>)]) -> bool {
        let Some(secret) = lock(&self.state).secret else {
            return false;
        };
        find(formats, MIME_TEXT)
            .and_then(secret_digest)
            .is_some_and(|d| d == secret)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn text(t: &str) -> Formats {
        vec![(MIME_TEXT.to_owned(), t.as_bytes().to_vec())]
    }

    fn counting(gate: &Gate) -> Arc<Mutex<Vec<Formats>>> {
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        gate.watch(Box::new(move |f| {
            g.lock().unwrap().push(f);
            true
        }));
        got
    }

    #[test]
    fn what_was_copied_here_is_told_until_the_clipboard_holds_something_else() {
        for goes in [true, false] {
            let gate = Gate::new();
            let sharing = gate.sharing();
            gate.watch(Box::new(move |_| goes));
            let text = |t: &str| vec![(MIME_TEXT.to_owned(), t.as_bytes().to_vec())];
            let copy = |t: &str| gate.deliver(gate.begin_read(), text(t));
            let fp = fingerprint(&text("a")).unwrap();
            assert_eq!(sharing.mine(), None);
            copy("a");
            assert_eq!(sharing.mine(), Some(fp), "{goes}");
            sharing.rejoined(None);
            assert!(!sharing.sending(fp + 1, &text("b")));
            assert!(sharing.sending(fp, &text("a")));
            assert_eq!(copy("a"), Delivery::Echo);
            gate.peer_set(&text("theirs"));
            assert_eq!(sharing.mine(), None);
            copy("a");
            gate.emptied(gate.begin_read());
            assert_eq!(sharing.mine(), None);
            copy("a");
            gate.secret(gate.begin_read(), "x", b"s".to_vec());
            assert!(!sharing.sending(fp, &text("a")));
            assert!(sharing.here().is_some_and(|h| !h.emptied), "a secret");
            gate.peer_set(&text("theirs"));
            assert_eq!(sharing.here(), None);
            assert!(gate.peer_clear(fingerprint(&text("theirs")).unwrap()));
            gate.emptied(gate.begin_read());
            assert_eq!(sharing.here(), None, "emptied there");
            gate.peer_set(&text("theirs"));
            gate.emptied(gate.begin_read());
            assert!(sharing.here().is_some_and(|h| h.emptied), "emptied here");
        }
    }

    #[test]
    fn what_the_peer_set_is_not_sent_back() {
        let gate = Gate::new();
        let got = counting(&gate);
        gate.peer_set(&text("from peer\n"));
        // A clipboard manager takes a copy, stored with CRLF and a NUL.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("from peer\r\n\0")), Delivery::Echo);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("from here")), Delivery::Sent);
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    /// What changed while the desktop did not answer waited for it too, and
    /// with it the thread that hands out the peer's copy.
    #[test]
    fn a_desktop_that_does_not_say_whether_it_is_used_holds_up_no_other_change() {
        for (case, want) in [
            ("nothing", Delivery::Sent),
            ("emptied", Delivery::Stale),
            ("copied", Delivery::Stale),
            ("the peer's", Delivery::Stale),
        ] {
            let gate = Arc::new(Gate::new());
            let got = counting(&gate);
            let (asked, asks) = std::sync::mpsc::channel();
            let (answer, answers) = std::sync::mpsc::channel::<()>();
            let ends = Mutex::new((asked, answers));
            gate.sharing().used_as(Arc::new(move |_| {
                let ends = lock(&ends);
                ends.0.send(()).unwrap();
                let _ = ends.1.recv_timeout(Duration::from_secs(20));
                false
            }));
            let late = Instant::now() + SAME_COPY * 3;
            let copy = move |gate: &Gate, t: &str| {
                gate.deliver_at(gate.begin_read(), text(t), Vec::new(), late)
            };
            assert_eq!(copy(&gate, "before"), Delivery::Sent);
            gate.peer_set(&text("newer"));
            let waits = {
                let gate = gate.clone();
                std::thread::spawn(move || copy(&gate, "before"))
            };
            asks.recv_timeout(Duration::from_secs(20)).unwrap();
            let at = Instant::now();
            match case {
                "emptied" => assert_eq!(gate.emptied(gate.begin_read()), Delivery::Empty),
                "copied" => assert_eq!(copy(&gate, "another"), Delivery::Sent),
                "the peer's" => gate.peer_set(&text("newest")),
                _ => {}
            }
            assert!(at.elapsed() < Duration::from_secs(10), "{case} waited");
            answer.send(()).unwrap();
            assert_eq!(waits.join().unwrap(), want, "{case}");
            let sent = 1 + usize::from(matches!(case, "nothing" | "copied"));
            assert_eq!(lock(&got).len(), sent, "{case}");
        }
    }

    /// A clipboard manager put the copy before back seconds after the peer's
    /// newer one came, which turned the peer's back to it.
    #[test]
    fn what_a_program_puts_back_late_over_the_peers_newer_copy_is_not_sent() {
        let late = || Instant::now() + SAME_COPY * 3;
        for (peer_empties, away, used, goes) in [
            (false, false, false, false),
            (true, false, false, false),
            (false, true, true, false),
            (true, true, true, false),
            (false, false, true, true),
            (true, false, true, true),
        ] {
            let case = format!("emptied: {peer_empties}, away: {away}, used: {used}");
            let gate = Gate::new();
            let sharing = gate.sharing();
            sharing.used_as(Arc::new(move |_| !used));
            let got = counting(&gate);
            let copy = |t: &str| gate.deliver_at(gate.begin_read(), text(t), Vec::new(), late());
            assert_eq!(copy("before"), Delivery::Sent, "{case}");
            sharing.away(away);
            gate.peer_set(&text("newer"));
            if peer_empties {
                assert!(gate.peer_clear(fingerprint(&text("newer")).unwrap()));
            }
            let want = if goes {
                Delivery::Sent
            } else {
                Delivery::PutBack
            };
            assert_eq!(copy("before"), want, "{case}");
            assert_eq!(lock(&got).len(), 1 + usize::from(goes), "{case}");
            assert_eq!(sharing.mine().is_some(), goes, "{case}");
            if !goes {
                // The peer's own, put back over that, is there again.
                assert_eq!(copy("newer"), Delivery::Echo, "{case}");
                assert!(gate.peer_clear(fingerprint(&text("newer")).unwrap()));
                // One that was not there before is a copy.
                assert_eq!(copy("another"), Delivery::Sent, "{case}");
                // The peer put nothing over that.
                assert_eq!(copy("before"), Delivery::Sent, "{case}");
            }
        }
    }

    #[test]
    fn a_copy_made_before_the_keys_went_to_another_computer_is_sent() {
        let gate = Gate::new();
        let sharing = gate.sharing();
        let _got = counting(&gate);
        let copy = |t: &str| gate.deliver(gate.begin_read(), text(t));
        assert_eq!(copy("a"), Delivery::Sent);
        gate.peer_set(&text("newer"));
        // Copied right before the cursor left, read after.
        sharing.away(true);
        assert_eq!(copy("a"), Delivery::Sent);
        gate.peer_set(&text("newer"));
        assert_eq!(copy("a"), Delivery::PutBack);
        sharing.away(false);
        assert_eq!(copy("a"), Delivery::Sent, "it may have been used since");
    }

    #[test]
    fn what_the_peer_sent_waits_for_a_change_being_read() {
        let gate = Arc::new(Gate::new());
        let newer = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let n = newer.clone();
        gate.watch(Box::new(move |_| {
            n.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        }));
        let put = |t: &str| {
            let (gate, newer, fp) = (gate.clone(), newer.clone(), fingerprint(&text(t)));
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let wanted = || !newer.load(std::sync::atomic::Ordering::SeqCst);
                let _ = tx.send(gate.peer_put(fp, &wanted));
            });
            rx
        };
        let wait = Duration::from_secs(3);
        assert_eq!(put("peer").recv_timeout(wait), Ok(true));

        // A program putting back what is there is not a newer copy.
        let g = gate.begin_read();
        let next = put("next");
        assert!(next.recv_timeout(Duration::from_millis(50)).is_err());
        assert_eq!(gate.deliver(g, text("peer")), Delivery::Echo);
        assert_eq!(next.recv_timeout(wait), Ok(true));
        assert!(gate.peer_clear(fingerprint(&text("next")).unwrap()));

        // One of a secret, or of nothing, ends the wait too.
        let g = gate.begin_read();
        let next = put("next");
        gate.secret(g, crate::mark::KDE_HINT, b"pw".to_vec());
        assert_eq!(next.recv_timeout(wait), Ok(true));
        let g = gate.begin_read();
        let next = put("next");
        gate.emptied(g);
        assert_eq!(next.recv_timeout(wait), Ok(true));

        // A newer copy is told, not taken for a stale read, and stays.
        let g = gate.begin_read();
        let next = put("older");
        assert!(next.recv_timeout(Duration::from_millis(50)).is_err());
        assert_eq!(gate.deliver(g, text("newer")), Delivery::Sent);
        assert_eq!(next.recv_timeout(wait), Ok(false));
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("newer")), Delivery::Echo);
    }

    #[test]
    fn the_same_change_is_sent_once_and_again_after_another() {
        let gate = Gate::new();
        let got = counting(&gate);
        gate.peer_set(&text("A"));
        for (t, want) in [
            ("A", Delivery::Echo),
            ("B", Delivery::Sent),
            ("B", Delivery::Echo),
            ("A", Delivery::Sent),
        ] {
            let g = gate.begin_read();
            assert_eq!(gate.deliver(g, text(t)), want, "{t}");
        }
        let sent: Vec<Formats> = got.lock().unwrap().clone();
        assert_eq!(sent, vec![text("B"), text("A")]);
    }

    #[test]
    fn a_change_the_watcher_did_not_send_is_not_taken_for_the_peers() {
        let gate = Gate::new();
        let got = Arc::new(Mutex::new(Vec::new()));
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (g, c) = (got.clone(), connected.clone());
        gate.watch(Box::new(move |f| {
            g.lock().unwrap().push(f);
            c.load(std::sync::atomic::Ordering::Relaxed)
        }));
        let set = |on: bool| connected.store(on, std::sync::atomic::Ordering::Relaxed);
        let copy = |t: &str| {
            let g = gate.begin_read();
            gate.deliver(g, text(t))
        };
        assert_eq!(copy("x"), Delivery::Unsent);
        assert_eq!(copy("x"), Delivery::Unsent, "reported again");
        // Not the peer's: its emptying is not told.
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Empty);
        set(true);
        assert_eq!(copy("x"), Delivery::Sent);
        assert_eq!(copy("x"), Delivery::Echo);

        // What the peer put stays what it holds.
        gate.peer_set(&text("p"));
        set(false);
        assert_eq!(copy("y"), Delivery::Unsent);
        set(true);
        assert_eq!(copy("p"), Delivery::Echo);
        assert_eq!(copy("y"), Delivery::Sent);
        // What was sent before, too.
        set(false);
        assert_eq!(copy("z"), Delivery::Unsent);
        assert_eq!(copy("y"), Delivery::Echo);
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Cleared);

        // The text of a copy marked secret stays kept back.
        let g = gate.begin_read();
        gate.secret(g, crate::mark::KDE_HINT, b"pw".to_vec());
        assert_eq!(copy("pw"), Delivery::Secret);
        assert_eq!(
            *got.lock().unwrap(),
            vec![
                text("x"),
                text("x"),
                text("x"),
                text("y"),
                text("y"),
                text("z"),
                Vec::new()
            ]
        );
    }

    #[test]
    fn a_peer_come_again_holds_only_what_goes_to_it() {
        let gate = Gate::new();
        let got = counting(&gate);
        let sharing = gate.sharing();
        let copy = |t: &str| {
            let g = gate.begin_read();
            gate.deliver(g, text(t))
        };
        assert_eq!(copy("a"), Delivery::Sent);
        assert!(!sharing.rejoined(None));
        assert_eq!(copy("a"), Delivery::Sent, "sent again");
        gate.peer_set(&text("p"));
        assert!(!sharing.rejoined(None));
        assert_eq!(copy("p"), Delivery::Sent);

        // What the clipboard holds, sent to the new peer, stays shared.
        assert!(sharing.rejoined(fingerprint(&text("p"))));
        assert_eq!(copy("p"), Delivery::Echo);
        gate.peer_set(&text("q"));
        assert!(sharing.rejoined(fingerprint(&text("q"))));
        assert_eq!(copy("q"), Delivery::Echo);
        // Not what it held before.
        assert!(!sharing.rejoined(fingerprint(&text("p"))));
        assert_eq!(copy("q"), Delivery::Sent);
        let g = gate.begin_read();
        gate.secret(g, crate::mark::KDE_HINT, b"pw".to_vec());
        assert!(!sharing.rejoined(fingerprint(&text("q"))));
        assert_eq!(
            *got.lock().unwrap(),
            vec![text("a"), text("a"), text("p"), text("q")]
        );
    }

    #[test]
    fn a_read_overtaken_by_a_set_or_a_newer_read_is_dropped() {
        let gate = Gate::new();
        let got = counting(&gate);
        let old = gate.begin_read();
        gate.peer_set(&text("peer"));
        assert_eq!(gate.deliver(old, text("old local")), Delivery::Stale);
        let first = gate.begin_read();
        let second = gate.begin_read();
        assert_eq!(gate.deliver(first, text("x")), Delivery::Stale);
        assert_eq!(gate.deliver(second, text("y")), Delivery::Sent);
        assert_eq!(*got.lock().unwrap(), vec![text("y")]);
    }

    #[test]
    fn nothing_is_sent_or_remembered_without_a_watcher_or_formats() {
        let gate = Gate::new();
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("early")), Delivery::NoWatcher);
        let got = counting(&gate);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("early")), Delivery::Sent);
        let g = gate.begin_read();
        assert_eq!(
            gate.deliver(g, vec![("x/y".into(), vec![1])]),
            Delivery::Empty
        );
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_copy_marked_secret_is_not_sent_and_its_emptying_not_told() {
        let gate = Gate::new();
        let got = counting(&gate);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("before")), Delivery::Sent);
        let g = gate.begin_read();
        assert_eq!(
            gate.secret(g, crate::mark::KDE_HINT, Vec::new()),
            Delivery::Secret
        );
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Empty);
        // A secret read overtaken by a newer read is stale, as any.
        let old = gate.begin_read();
        let g = gate.begin_read();
        assert_eq!(
            gate.secret(old, crate::mark::KDE_HINT, Vec::new()),
            Delivery::Stale
        );
        assert_eq!(gate.deliver(g, text("after")), Delivery::Sent);
        assert_eq!(*got.lock().unwrap(), vec![text("before"), text("after")]);
    }

    #[test]
    fn the_text_of_a_secret_put_back_unmarked_is_not_sent() {
        let gate = Gate::new();
        let got = counting(&gate);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("before")), Delivery::Sent);
        let g = gate.begin_read();
        let secret = gate.secret(g, crate::mark::KDE_HINT, b"hunter2\n".to_vec());
        assert_eq!(secret, Delivery::Secret);
        // The program quits; a clipboard manager puts the text back alone,
        // perhaps after the clipboard was emptied, with other line ends.
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Empty);
        for back in ["hunter2\n", "hunter2\r\n\0"] {
            let g = gate.begin_read();
            assert_eq!(gate.deliver(g, text(back)), Delivery::Secret, "{back:?}");
        }
        let mut with_html = text("hunter2\n");
        with_html.push((MIME_HTML.to_owned(), b"<b>hunter2</b>".to_vec()));
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, with_html), Delivery::Secret);
        // Kept back, it is not taken for what was sent, so no clear goes.
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Empty);
        // Something else copied: the digest is forgotten.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("other")), Delivery::Sent);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("hunter2")), Delivery::Sent);
        assert_eq!(
            *got.lock().unwrap(),
            vec![text("before"), text("other"), text("hunter2")]
        );

        // An echo of other content forgets it too, as does a newer secret
        // replace it; a secret without text keeps the last one.
        let g = gate.begin_read();
        gate.secret(g, crate::mark::KDE_HINT, b"one".to_vec());
        let g = gate.begin_read();
        gate.secret(g, crate::mark::KDE_HINT, Vec::new());
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("one")), Delivery::Secret);
        let g = gate.begin_read();
        gate.secret(g, crate::mark::KDE_HINT, b"two".to_vec());
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("one")), Delivery::Sent);
        let g = gate.begin_read();
        gate.secret(g, crate::mark::KDE_HINT, b"three".to_vec());
        gate.peer_set(&text("from peer"));
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("from peer")), Delivery::Echo);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("three")), Delivery::Sent);
    }

    #[test]
    fn a_secret_digest_is_of_the_text_and_wipe_zeroes() {
        assert_eq!(secret_digest(b""), None);
        assert_eq!(secret_digest(b"\0"), None);
        assert_eq!(secret_digest(b"pw\r\n"), secret_digest(b"pw\n"));
        assert_ne!(secret_digest(b"pw"), secret_digest(b"pW"));
        let want: Digest = ring::digest::digest(&ring::digest::SHA256, b"pw")
            .as_ref()
            .try_into()
            .unwrap();
        assert_eq!(secret_digest(b"pw"), Some(want));
        let mut b = b"hunter2".to_vec();
        wipe(&mut b);
        assert_eq!(b, vec![0; 7]);
    }

    #[test]
    fn what_was_sent_going_off_the_clipboard_is_told_once() {
        let gate = Gate::new();
        let got = counting(&gate);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("pw")), Delivery::Sent);
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Cleared);
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Empty);
        // Copied again, it is sent again: the peer emptied its own.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("pw")), Delivery::Sent);
        // A program putting an empty text in its place empties it too.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("\0")), Delivery::Cleared);
        assert_eq!(
            *got.lock().unwrap(),
            vec![text("pw"), Vec::new(), text("pw"), Vec::new()]
        );
    }

    #[test]
    fn emptying_after_something_else_came_is_not_told() {
        let gate = Gate::new();
        let got = counting(&gate);
        let unknown = vec![("x/y".to_owned(), vec![1])];
        // Something this side cannot share came in between.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("a")), Delivery::Sent);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, unknown.clone()), Delivery::Empty);
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Empty);
        // Too large to send.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("b")), Delivery::Sent);
        let room = proto::MAX_FRAME_LEN - offer_len(&text(""));
        let g = gate.begin_read();
        let big = vec![(MIME_TEXT.to_owned(), vec![b'x'; room + 1])];
        assert_eq!(gate.deliver(g, big), Delivery::TooLarge);
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Empty);
        // The peer's copy, emptied here, is the peer's to empty.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("c")), Delivery::Sent);
        gate.peer_set(&text("from peer"));
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Empty);
        // A read that failed counts as something else.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("d")), Delivery::Sent);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, Vec::new()), Delivery::Empty);
        let g = gate.begin_read();
        assert_eq!(gate.emptied(g), Delivery::Empty);
        assert_eq!(
            *got.lock().unwrap(),
            vec![text("a"), text("b"), text("c"), text("d")]
        );
    }

    #[test]
    fn the_peers_clear_takes_only_its_copy_still_there() {
        let gate = Gate::new();
        let _got = counting(&gate);
        let p = text("from peer");
        let fp = fingerprint(&p).unwrap();
        gate.peer_set(&p);
        assert!(!gate.peer_clear(fingerprint(&text("other")).unwrap()));
        assert!(gate.peer_clear(fp));
        assert!(!gate.peer_clear(fp), "once");

        // Taken again by a clipboard manager: still the peer's.
        gate.peer_set(&p);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("from peer\0")), Delivery::Echo);
        assert!(gate.peer_clear(fp));

        // The user copied something since: not cleared, whatever it is.
        let changes: [&dyn Fn(&Gate, u64) -> Delivery; 4] = [
            &|gate, g| gate.deliver(g, text("copied since")),
            &|gate, g| gate.deliver(g, vec![("x/y".to_owned(), vec![1])]),
            &|gate, g| gate.secret(g, crate::mark::KDE_HINT, Vec::new()),
            &|gate, g| gate.emptied(g),
        ];
        for (i, change) in changes.iter().enumerate() {
            gate.peer_set(&p);
            let g = gate.begin_read();
            change(&gate, g);
            assert!(!gate.peer_clear(fp), "change {i}");
        }

        // A read begun before the clear is stale after it.
        gate.peer_set(&p);
        let g = gate.begin_read();
        assert!(gate.peer_clear(fp));
        assert_eq!(gate.deliver(g, text("old")), Delivery::Stale);
        // Put back by a clipboard manager, it does not go back to the peer.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, p.clone()), Delivery::Echo);
    }

    #[test]
    fn an_offer_over_the_frame_limit_is_not_sent() {
        let gate = Gate::new();
        let got = counting(&gate);
        let room = proto::MAX_FRAME_LEN - offer_len(&text(""));
        let fits = vec![(MIME_TEXT.to_owned(), vec![b'a'; room])];
        assert_eq!(offer_len(&fits), proto::MAX_FRAME_LEN);
        let over = vec![(MIME_TEXT.to_owned(), vec![b'b'; room + 1])];
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, over), Delivery::TooLarge);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, fits), Delivery::Sent);
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    /// `len` bytes that do not end the text or image before.
    fn big(mime: &str, len: usize) -> (String, Vec<u8>) {
        (mime.to_owned(), vec![b'x'; len])
    }

    #[test]
    fn a_picture_too_large_to_send_leaves_the_text_and_html_to_go() {
        let gate = Gate::new();
        let got = counting(&gate);
        let copy = |f: &Formats| {
            let g = gate.begin_read();
            gate.deliver(g, f.clone())
        };
        let max = proto::MAX_FRAME_LEN;
        let mut kept = text("cells");
        kept.push(big(MIME_HTML, 100));
        let mut all = kept.clone();
        all.push(big(MIME_PNG, max));
        assert_eq!(copy(&all), Delivery::Sent);
        assert_eq!(copy(&all), Delivery::Echo, "read again");

        // The HTML goes too when it is too large itself.
        let mut all = text("more cells");
        all.push(big(MIME_HTML, max));
        all.push(big(MIME_PNG, 100));
        assert_eq!(copy(&all), Delivery::Sent);

        // Nothing is sent in place of a text too large, or of a picture
        // that came with an empty text.
        let mut all = vec![big(MIME_TEXT, max)];
        all.push(big(MIME_HTML, 100));
        assert_eq!(copy(&all), Delivery::TooLarge);
        assert_eq!(copy(&text("t")), Delivery::Sent);
        let mut all = text("");
        all.push(big(MIME_PNG, max));
        assert_eq!(copy(&all), Delivery::TooLarge);
        assert_eq!(copy(&text("t")), Delivery::Echo, "the peer holds it still");
        assert_eq!(
            *got.lock().unwrap(),
            vec![kept, text("more cells"), text("t")]
        );
    }

    #[test]
    fn what_a_reader_left_out_as_too_large_counts_as_what_does_not_fit() {
        let gate = Gate::new();
        let got = counting(&gate);
        let copy = |f: Formats, left: &[&'static str]| {
            let g = gate.begin_read();
            gate.deliver_part(g, f, left.to_vec())
        };
        assert_eq!(copy(text("a"), &[MIME_PNG]), Delivery::Sent);
        assert_eq!(copy(Vec::new(), &[MIME_PNG]), Delivery::TooLarge);
        // Not an emptied clipboard, though what was sent last is off it.
        assert_eq!(copy(text("b"), &[]), Delivery::Sent);
        assert_eq!(copy(text(""), &[MIME_PNG]), Delivery::TooLarge);
        assert_eq!(
            copy(vec![big(MIME_HTML, 10)], &[MIME_TEXT]),
            Delivery::TooLarge
        );
        assert_eq!(*got.lock().unwrap(), vec![text("a"), text("b")]);
    }

    #[test]
    fn what_was_too_large_is_said_as_what_did_not_go() {
        for (left, rest, want) in [
            (&[MIME_PNG][..], true, TooLarge::Picture),
            (&[MIME_PNG], false, TooLarge::Picture),
            (&[MIME_PNG, MIME_HTML], true, TooLarge::Picture),
            (&[MIME_HTML], true, TooLarge::Formatting),
            (&[MIME_PNG, MIME_HTML, MIME_TEXT], false, TooLarge::Copy),
            (&[MIME_TEXT], false, TooLarge::Copy),
        ] {
            assert_eq!(TooLarge::of(left, rest), want, "{left:?} {rest}");
        }
    }

    #[test]
    fn a_copy_too_large_is_told_only_with_a_peer_to_miss_it_and_once() {
        let gate = Gate::new();
        let t0 = Instant::now();
        let tells = |ms: u64| lock(&gate.state).tells_too_large(t0 + Duration::from_millis(ms));
        assert!(!tells(0), "no peer yet");
        gate.sharing().peer(true);
        assert!(tells(10_000));
        for ms in [10_200, 12_000, 13_900] {
            assert!(!tells(ms), "the same copy at {ms} ms");
        }
        assert!(tells(20_000), "another");
        gate.sharing().peer(false);
        assert!(!tells(40_000), "the peer went");
    }

    #[test]
    fn the_same_text_in_another_formatting_is_sent() {
        let gate = Gate::new();
        let got = counting(&gate);
        let copy = |f: &Formats| {
            let g = gate.begin_read();
            gate.deliver(g, f.clone())
        };
        let html = |t: &str, h: &str| {
            let mut f = text(t);
            f.push((MIME_HTML.to_owned(), h.as_bytes().to_vec()));
            f
        };
        let (plain, bold) = (html("t", "<i>t</i>\n"), html("t", "<b>t</b>"));
        assert_eq!(copy(&plain), Delivery::Sent);
        assert_eq!(copy(&html("t", "<i>t</i>\r\n")), Delivery::Echo);
        assert_eq!(copy(&bold), Delivery::Sent);
        assert_eq!(copy(&bold), Delivery::Echo);
        // A clipboard manager that keeps the text alone puts it back.
        assert_eq!(copy(&text("t")), Delivery::Echo);
        assert_eq!(copy(&bold), Delivery::Echo);
        // A text with another picture is another copy too.
        let mut chart = bold.clone();
        chart.push((MIME_PNG.to_owned(), vec![1, 2, 3]));
        assert_eq!(copy(&chart), Delivery::Sent);
        assert_eq!(copy(&bold), Delivery::Echo, "less of it");
        chart[2].1 = vec![4, 5, 6];
        assert_eq!(copy(&chart), Delivery::Sent);
        assert_eq!(got.lock().unwrap().len(), 4);
    }

    #[test]
    fn html_of_the_peer_given_back_in_other_words_stays_here() {
        let gate = Gate::new();
        let got = counting(&gate);
        let html = |h: &str| {
            let mut f = text("t");
            f.push((MIME_HTML.to_owned(), h.as_bytes().to_vec()));
            f
        };
        gate.peer_set(&html("<html><body><b>t</b></body></html>"));
        // Windows keeps the fragment alone, a clipboard manager its own.
        for h in ["<b>t</b>", "<b style=\"\">t</b>", "<b>t</b>"] {
            let g = gate.begin_read();
            assert_eq!(gate.deliver(g, html(h)), Delivery::Echo, "{h}");
        }
        assert!(got.lock().unwrap().is_empty());
    }

    #[test]
    fn what_did_not_get_on_the_clipboard_is_not_taken_for_there() {
        let gate = Gate::new();
        let got = counting(&gate);
        let copy = |t: &str| {
            let g = gate.begin_read();
            gate.deliver(g, text(t))
        };
        let fp = fingerprint(&text("p"));
        assert!(gate.peer_put(fp, &|| true));
        gate.put_failed(fp);
        assert!(!gate.peer_clear(fp.unwrap()), "not there");
        assert_eq!(copy("p"), Delivery::Sent, "copied here instead");
        // Not what came since.
        gate.peer_set(&text("q"));
        gate.put_failed(fp);
        assert_eq!(copy("q"), Delivery::Echo);
        assert!(gate.peer_put(fp, &|| true));
        assert_eq!(copy("local"), Delivery::Sent);
        gate.put_failed(fp);
        assert_eq!(copy("local"), Delivery::Echo);
        gate.put_failed(None);
        assert_eq!(copy("local"), Delivery::Echo);
        assert_eq!(*got.lock().unwrap(), vec![text("p"), text("local")]);
    }

    #[test]
    fn a_clipboard_that_could_not_be_emptied_can_be_emptied_again() {
        let gate = Gate::new();
        let _got = counting(&gate);
        let p = text("p");
        let fp = fingerprint(&p).unwrap();
        gate.peer_set(&p);
        assert!(gate.peer_clear(fp));
        gate.clear_failed(fp);
        assert!(gate.peer_clear(fp), "still there");
        // Not what was copied since.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("local")), Delivery::Sent);
        gate.clear_failed(fp);
        assert!(!gate.peer_clear(fp));
    }

    #[test]
    fn offer_len_matches_the_encoded_message() {
        let formats = vec![
            (MIME_TEXT.to_owned(), b"hello".to_vec()),
            (MIME_PNG.to_owned(), vec![7; 300]),
        ];
        let msg = proto::Msg::ClipOffer {
            seq: 3,
            formats: formats.clone(),
        };
        assert_eq!(offer_len(&formats), msg.encode().unwrap().len());
    }

    #[test]
    fn fingerprints_follow_content_not_encoding() {
        let png = bitmap::tests::sample_png(4, 4, 255);
        let via_dib = bitmap::dib_to_png(&bitmap::png_to_dib(&png, 1 << 20).unwrap()).unwrap();
        assert_ne!(png, via_dib);
        let img = |p: &[u8]| vec![(MIME_PNG.to_owned(), p.to_vec())];
        assert_eq!(fingerprint(&img(&png)), fingerprint(&img(&via_dib)));
        let other = bitmap::tests::sample_png(4, 5, 255);
        assert_ne!(fingerprint(&img(&png)), fingerprint(&img(&other)));

        // Text decides when present; HTML only without text or image.
        let mut both = text("t");
        both.push((MIME_HTML.to_owned(), b"<b>t</b>".to_vec()));
        assert_eq!(fingerprint(&both), fingerprint(&text("t")));
        let html = |h: &str| vec![(MIME_HTML.to_owned(), h.as_bytes().to_vec())];
        assert_eq!(
            fingerprint(&html("<b>t</b>\r\n")),
            fingerprint(&html("<b>t</b>\n"))
        );
        assert_ne!(
            fingerprint(&html("<b>t</b>")),
            fingerprint(&text("<b>t</b>"))
        );
        assert_eq!(fingerprint(&[]), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_list_decides_the_fingerprint_and_echoes_are_dropped() {
        use crate::files::MIME_FILES;
        let files = |l: &str| vec![(MIME_FILES.to_owned(), l.as_bytes().to_vec())];
        let fp = fingerprint(&files("file:///tmp/a\r\nfile:///tmp/b\r\n"));
        assert!(fp.is_some());
        assert_eq!(fp, fingerprint(&files("file:///tmp/a\nfile:///tmp/b")));
        assert_ne!(fp, fingerprint(&files("file:///tmp/a")));
        let mut with_text = files("file:///tmp/a\nfile:///tmp/b");
        with_text.push((MIME_TEXT.to_owned(), b"/tmp/a".to_vec()));
        assert_eq!(fingerprint(&with_text), fp);
        assert_eq!(fingerprint(&files("https://e.com/")), None);

        let gate = Gate::new();
        let got = counting(&gate);
        gate.peer_set(&files("file:///tmp/a\r\n"));
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, files("file:///tmp/a\n")), Delivery::Echo);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, files("file:///tmp/c\n")), Delivery::Sent);
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_text_copied_again_goes_again_but_not_as_it_is_put_back() {
        let gate = Gate::new();
        let got = counting(&gate);
        let t0 = Instant::now();
        let copy = |f: &Formats, ms: u64| {
            let g = gate.begin_read();
            gate.deliver_at(g, f.clone(), Vec::new(), t0 + Duration::from_millis(ms))
        };
        let mut with_html = text("t");
        with_html.push((MIME_HTML.to_owned(), b"<b>t</b>".to_vec()));
        assert_eq!(copy(&with_html, 0), Delivery::Sent);
        for ms in [300, 1500, 3000] {
            assert_eq!(copy(&with_html, ms), Delivery::Echo, "{ms} ms");
        }
        // The other side emptied its clipboard since, say.
        assert_eq!(copy(&with_html, 20_000), Delivery::Sent);
        // Less of it is a clipboard manager's.
        assert_eq!(copy(&text("t"), 40_000), Delivery::Echo);
        assert_eq!(copy(&text("u"), 41_000), Delivery::Sent);
        assert_eq!(copy(&text("u"), 60_000), Delivery::Sent);
        assert_eq!(got.lock().unwrap().len(), 4);
    }

    #[test]
    fn what_the_peer_put_goes_back_once_when_it_is_copied_here_later() {
        let gate = Gate::new();
        let got = counting(&gate);
        let t0 = Instant::now();
        let copy = |t: &str, ms: u64| {
            let g = gate.begin_read();
            gate.deliver_at(g, text(t), Vec::new(), t0 + Duration::from_millis(ms))
        };
        gate.peer_set(&text("x"));
        for ms in [100, 1500, 3000] {
            assert_eq!(copy("x", ms), Delivery::Echo, "put back, {ms} ms");
        }
        // A password was copied on the other side since, say: it told
        // nothing of that.
        assert_eq!(copy("x", 20_000), Delivery::Sent);
        assert_eq!(copy("x", 21_000), Delivery::Echo);
        assert_eq!(copy("x", 40_000), Delivery::Sent, "this side's now");
        // It comes back all the same: not again.
        gate.peer_set(&text("x"));
        for ms in [60_000, 600_000] {
            assert_eq!(copy("x", ms), Delivery::Echo, "{ms} ms");
        }
        // After something else it is another copy.
        gate.peer_set(&text("y"));
        gate.peer_set(&text("x"));
        assert_eq!(copy("x", 700_000), Delivery::Sent);

        // Put back onto the clipboard the other side emptied (Klipper).
        gate.peer_set(&text("z"));
        assert!(gate.peer_clear(fingerprint(&text("z")).unwrap()));
        assert_eq!(copy("z", 100), Delivery::Echo);
        assert_eq!(copy("z", 20_000), Delivery::Sent);
        assert_eq!(got.lock().unwrap().len(), 4);
    }

    #[test]
    fn a_picture_slow_to_read_as_it_is_put_back_does_not_go_back() {
        let gate = Gate::new();
        let got = counting(&gate);
        gate.peer_set(&text("x"));
        let g = gate.begin_read();
        std::thread::sleep(SAME_COPY + Duration::from_millis(100));
        assert_eq!(gate.deliver(g, text("x")), Delivery::Echo);
        assert!(got.lock().unwrap().is_empty());
    }

    /// Both sides with a clipboard manager that puts what comes back only
    /// long after, each time.
    #[test]
    fn two_sides_that_put_everything_back_late_do_not_send_it_to_and_fro() {
        let gates = [Gate::new(), Gate::new()];
        let got = [counting(&gates[0]), counting(&gates[1])];
        let t0 = Instant::now();
        let mut ms = 0;
        let mut put_back = |i: usize, t: &str| {
            ms += 10_000;
            let g = gates[i].begin_read();
            gates[i].deliver_at(g, text(t), Vec::new(), t0 + Duration::from_millis(ms))
        };
        for t in ["x", "y", "x"] {
            for g in &got {
                g.lock().unwrap().clear();
            }
            let mut at = 0;
            assert_eq!(put_back(at, t), Delivery::Sent);
            let mut went = 1;
            loop {
                at = 1 - at;
                gates[at].peer_set(&text(t));
                if put_back(at, t) == Delivery::Echo {
                    break;
                }
                went += 1;
                assert!(went < 10, "{t} goes to and fro");
            }
            assert!(went <= 3, "{t} went {went} times");
        }
    }

    #[cfg(unix)]
    #[test]
    fn files_copied_again_go_again_but_not_as_they_are_put_back() {
        let list = |l: &str| vec![(MIME_FILES.to_owned(), l.as_bytes().to_vec())];
        let a = list("file:///gate-test/copied-again\n");
        let gate = Gate::new();
        let got = counting(&gate);
        let t0 = Instant::now();
        let copy = |f: &Formats, ms: u64| {
            let g = gate.begin_read();
            gate.deliver_at(g, f.clone(), Vec::new(), t0 + Duration::from_millis(ms))
        };
        assert_eq!(copy(&a, 0), Delivery::Sent);
        // Told of twice, or put back by a clipboard manager, over and over.
        for ms in [300, 1500, 3000, 4900] {
            assert_eq!(copy(&a, ms), Delivery::Echo, "{ms} ms");
        }
        // The user edited the file and copied it again.
        assert_eq!(copy(&a, 20_000), Delivery::Sent);
        assert_eq!(copy(&a, 20_300), Delivery::Echo);
        // Files the peer sent never go back to it, whenever that is.
        gate.peer_set(&a);
        for ms in [21_000, 60_000, 600_000] {
            assert_eq!(copy(&a, ms), Delivery::Echo, "{ms} ms");
        }
        assert_eq!(got.lock().unwrap().len(), 2);
    }

    /// Text and pictures too much for one change along with the files stay
    /// behind; they go with them where all fit. The list has no such limit:
    /// it does not go in the change.
    #[cfg(unix)]
    #[test]
    fn copied_files_go_whatever_else_is_too_large() {
        let gate = Gate::new();
        let got = counting(&gate);
        let files = |uri: &str| (MIME_FILES.to_owned(), uri.as_bytes().to_vec());
        let sent = |f: Formats, left: &[&'static str]| {
            let g = gate.begin_read();
            assert_eq!(gate.deliver_part(g, f, left.to_vec()), Delivery::Sent);
            got.lock().unwrap().pop().unwrap()
        };
        let both = vec![files("file:///gate-test/a"), big(MIME_TEXT, 10)];
        assert_eq!(sent(both.clone(), &[]), both);
        let max = proto::MAX_FRAME_LEN;
        for (uri, mime) in [("b", MIME_TEXT), ("c", MIME_PNG)] {
            let list = files(&format!("file:///gate-test/{uri}"));
            assert_eq!(sent(vec![list.clone(), big(mime, max)], &[]), [list]);
        }
        let list = files("file:///gate-test/d");
        assert_eq!(sent(vec![list.clone()], &[MIME_TEXT]), [list]);
        let long = files(&format!("file:///gate-test/{}", "e".repeat(max)));
        assert_eq!(sent(vec![long.clone()], &[]), [long]);
    }

    #[cfg(unix)]
    #[test]
    fn files_that_did_not_get_through_are_sent_again() {
        use crate::files::MIME_FILES;
        use std::path::PathBuf;
        // Paths no other test copies: every gate of the process hears it.
        let files = |l: &str| vec![(MIME_FILES.to_owned(), l.as_bytes().to_vec())];
        let (a, b) = (
            "file:///gate-test/not-shared-a\n",
            "file:///gate-test/not-shared-b\n",
        );
        let (one, two) = (Gate::new(), Gate::new());
        let (got_one, got_two) = (counting(&one), counting(&two));
        let copy = |gate: &Gate, l: &str| {
            let g = gate.begin_read();
            gate.deliver(g, files(l))
        };
        assert_eq!(copy(&one, a), Delivery::Sent);
        assert_eq!(copy(&one, a), Delivery::Echo);
        assert_eq!(copy(&two, b), Delivery::Sent);
        files_not_shared(&[PathBuf::from("/gate-test/not-shared-a")]);
        assert_eq!(copy(&one, a), Delivery::Sent);
        assert_eq!(copy(&one, a), Delivery::Echo);
        assert_eq!(copy(&two, b), Delivery::Echo, "other files stay shared");
        // Only what both sides hold is forgotten, not text set since.
        one.peer_set(&text("t"));
        files_not_shared(&[PathBuf::from("/gate-test/not-shared-a")]);
        let g = one.begin_read();
        assert_eq!(one.deliver(g, text("t")), Delivery::Echo);
        assert_eq!(got_one.lock().unwrap().len(), 2);
        assert_eq!(got_two.lock().unwrap().len(), 1);
    }
}
