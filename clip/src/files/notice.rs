//! What the user is told about file copies: a copy that was not sent, one
//! coming in and how far it is, one received, one that failed, a drag called
//! off. The copy code says what happened as a [`Notice`]; a [`Reporter`] (the
//! program's desktop notifications) turns it into something to show.
//!
//! The reporter is process-wide ([`report_to`]), so the server and the client
//! need not pass it through every layer between their settings and the file
//! channel; a [`super::Files`] can be given one of its own instead (tests).
//!
//! A drag's copy starts coming in as the drag crosses over, long before it
//! is dropped, and may never be: let go where nothing takes files, or called
//! off. What is told of it waits ([`Drags`]) until the drag core says its
//! drop was taken ([`drop_taken`]), and goes then; nothing of it goes when
//! the drop was not ([`drop_not_taken`]).
//!
//! What the source of a drag tells of its copy going out (a name changed
//! to fit, a copy not sent) waits the same way ([`hold_sent`]), for the
//! receiver to say how the drop ended (`Msg::DragLanded`); it goes for
//! good once the receiver has not said for [`SENT_WAIT`].

use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::list::{DEPTH_MAX, NAME_MAX, OFFER_MAX, PART_MAX, shown};
use super::{COMING_ENTRIES_MAX, COMING_MAX, COMING_NAMES_MAX, MAX_ENTRIES, lock};

/// Why a copy was not sent or not received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// More than [`MAX_ENTRIES`] files and folders in one copy.
    TooMany,
    /// Names past [`OFFER_MAX`] bytes in all in one copy.
    ListTooLarge,
    /// The volume the copy would land on lacks room: `needs` bytes (the copy,
    /// or what is left of it, and a margin), `free` there.
    NoSpace { needs: u64, free: u64 },
    /// Larger than the receiver's `max_copy_size`.
    OverLimit { size: u64, limit: u64 },
    /// No file channel to the peer.
    NoChannel,
    /// The receiver has no clipboard to put a copy for the clipboard on.
    NoClipboard,
    /// The SHA-256 of what came in does not match the sender's.
    Checksum,
    /// The file channel closed or failed.
    ConnectionLost,
    /// A frame of the file channel failed authentication: the bytes were
    /// changed on the way (a faulty network driver or device), and the
    /// channel closed.
    Damaged,
    /// This program was ended by the user's word while the copy went.
    Quit,
    /// A drop waiting for its files heard nothing of them for `secs`.
    Timeout { secs: u64 },
    /// Called off: a newer clipboard change, or the peer.
    CalledOff,
    /// [`COMING_MAX`] copies are coming in already.
    CopiesAtOnce,
    /// The copies coming in would hold more than [`COMING_ENTRIES_MAX`]
    /// entries.
    EntriesAtOnce,
    /// The copies coming in would have names past [`COMING_NAMES_MAX`]
    /// bytes.
    NamesAtOnce,
    /// The copied files have nothing to send in them.
    NothingToSend,
    /// A window run as administrator is in front, where Windows lets this
    /// program drop nothing.
    AdminInFront,
    /// Something went wrong with the files themselves.
    Failed(Fault),
}

/// What is wrong with a name in a copy. Shown as [`shown`] shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameFault {
    Empty,
    /// Longer than [`NAME_MAX`] bytes.
    TooLong,
    /// The name holds the character `ch`, which is not taken.
    Char {
        name: String,
        ch: char,
    },
    Absolute(String),
    EmptyPart(String),
    /// A part longer than [`PART_MAX`] UTF-16 units.
    PartTooLong(String),
    /// The part `part` is not taken (`.`, `..`, dots and spaces only).
    PartNotAllowed {
        name: String,
        part: String,
    },
    /// The part `part` is a device name on Windows.
    Device {
        name: String,
        part: String,
    },
}

impl fmt::Display for NameFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NameFault::Empty => f.write_str("empty name"),
            NameFault::TooLong => write!(f, "name longer than {NAME_MAX} bytes"),
            NameFault::Char { name, ch } => write!(
                f,
                "{}: character {} not allowed",
                shown(name),
                ch.escape_unicode()
            ),
            NameFault::Absolute(name) => write!(f, "{}: absolute path", shown(name)),
            NameFault::EmptyPart(name) => write!(f, "{}: empty part", shown(name)),
            NameFault::PartTooLong(name) => write!(
                f,
                "{}: part longer than {PART_MAX} UTF-16 units",
                shown(name)
            ),
            NameFault::PartNotAllowed { name, part } => {
                write!(f, "{}: part {} not allowed", shown(name), shown(part))
            }
            NameFault::Device { name, part } => write!(
                f,
                "{}: {} is a device name on Windows",
                shown(name),
                shown(part)
            ),
        }
    }
}

/// What went wrong with the files of a copy here. Said in English by
/// [`fmt::Display`], as the log has it; the notifications say it in the
/// user's language. What the system said is kept as it said it, and names
/// as [`shown`] shows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// A name of the copy is not taken.
    Name(NameFault),
    /// The offer lists `.0` entries, more than [`MAX_ENTRIES`].
    TooManyEntries(usize),
    /// The offer lists the folder `name` with a size.
    FolderWithSize { name: String, size: u64 },
    /// The offer lists `.0` twice.
    Twice(String),
    /// The offer lists `.0` before its folder.
    BeforeFolder(String),
    /// The sizes add up past 2^64 bytes.
    SizeOverflow,
    /// The folder `.0` is more than [`DEPTH_MAX`] folders deep.
    TooDeep(PathBuf),
    /// Listing the copied files failed: what the system said.
    Listing(String),
    /// Making the folder `.0` failed: what the system said.
    Making(PathBuf, String),
    /// The free space of `.0` could not be read: what the system said.
    FreeSpace(PathBuf, String),
    /// Creating the file `.0` failed: what the system said.
    Creating(String, String),
    /// Writing the file `.0` failed: what the system said.
    Writing(String, String),
    /// The entry `.0` has no file to send it from.
    NoSource(String),
    /// Opening `.0` to send it failed: what the system said.
    Open(String, String),
    /// Reading `.0` to send it failed: what the system said.
    Read(String, String),
    /// `src` ended at `at` of its `size` bytes.
    Shorter { src: String, at: u64, size: u64 },
    /// The piece `index`@`offset` came after the last of the `count`
    /// entries offered.
    AfterLast {
        index: u32,
        offset: u64,
        count: usize,
    },
    /// The piece `index`@`offset` came out of order.
    OutOfOrder {
        index: u32,
        offset: u64,
        want_index: usize,
        want_offset: u64,
    },
    /// The piece `index`@`offset` runs past its file's size.
    PastFile { index: u32, offset: u64 },
    /// The piece `index`@`offset` runs past the `total` bytes offered.
    PastTotal { index: u32, offset: u64, total: u64 },
    /// No file was open to write a piece to.
    NoFile,
    /// The copy ended with `received` of `total` bytes.
    EndedShort { received: u64, total: u64 },
    /// The SHA-256 of what came does not match the sender's.
    Checksum,
    /// A copy this one came from ended, as its reason says in English.
    Said(String),
}

impl Fault {
    /// The fault a part of the copy code said as `why` in English.
    pub(crate) fn said(why: &str) -> Fault {
        if why == WHY_SHA {
            Fault::Checksum
        } else {
            Fault::Said(why.to_owned())
        }
    }
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Fault::Name(e) => write!(f, "{e}"),
            Fault::TooManyEntries(n) => write!(f, "{n} entries, more than {MAX_ENTRIES}"),
            Fault::FolderWithSize { name, size } => {
                write!(f, "folder {} with size {size}", shown(name))
            }
            Fault::Twice(name) => write!(f, "{} listed twice", shown(name)),
            Fault::BeforeFolder(name) => write!(f, "{} comes before its folder", shown(name)),
            Fault::SizeOverflow => f.write_str("sizes add up past 2^64 bytes"),
            Fault::TooDeep(p) => write!(f, "{}: more than {DEPTH_MAX} folders deep", p.display()),
            Fault::Listing(e) | Fault::Said(e) => f.write_str(e),
            Fault::Making(p, e) => write!(f, "making {}: {e}", p.display()),
            Fault::FreeSpace(p, e) => write!(f, "free space of {}: {e}", p.display()),
            Fault::Creating(name, e) => write!(f, "creating {}: {e}", shown(name)),
            Fault::Writing(name, e) => write!(f, "writing {}: {e}", shown(name)),
            Fault::NoSource(name) => write!(f, "{name}: no source"),
            Fault::Open(src, e) => write!(f, "{src}: open: {e}"),
            Fault::Read(src, e) => write!(f, "{src}: read: {e}"),
            Fault::Shorter { src, at, size } => write!(f, "{src}: ended at {at} of {size} bytes"),
            Fault::AfterLast {
                index,
                offset,
                count,
            } => write!(
                f,
                "piece {index}@{offset} after the last of the {count} entries the offer declared"
            ),
            Fault::OutOfOrder {
                index,
                offset,
                want_index,
                want_offset,
            } => write!(
                f,
                "piece {index}@{offset} out of order, expected {want_index}@{want_offset}"
            ),
            Fault::PastFile { index, offset } => {
                write!(f, "piece {index}@{offset} runs past the file's size")
            }
            Fault::PastTotal {
                index,
                offset,
                total,
            } => write!(
                f,
                "piece {index}@{offset} runs past the {total} bytes the offer declared"
            ),
            Fault::NoFile => f.write_str("no file open"),
            Fault::EndedShort { received, total } => {
                write!(f, "ended with {received} of {total} bytes")
            }
            Fault::Checksum => f.write_str(WHY_SHA),
        }
    }
}

impl std::error::Error for Fault {}

/// A fault of the files, as the reason a copy did not go.
impl From<Fault> for Reason {
    fn from(f: Fault) -> Reason {
        match f {
            Fault::Checksum => Reason::Checksum,
            f => Reason::Failed(f),
        }
    }
}

/// The fault inside an error of [`list::list`], when it holds one.
pub(crate) fn fault_of(e: &std::io::Error) -> Option<Fault> {
    e.get_ref()?.downcast_ref::<Fault>().cloned()
}

/// Text the copy code passes in [`super::Finished`] and the log, read back
/// by [`Reason::of`].
pub(crate) const WHY_CLOSED: &str = "the file channel closed";
pub(crate) const WHY_DAMAGED: &str =
    "data arrived damaged on the way (the network between the two computers changed bytes)";
pub(crate) const WHY_QUIT: &str = "Floe was quit here";
pub(crate) const WHY_CHANNEL_FAILED: &str = "file channel failed";
pub(crate) const WHY_CALLED_OFF: &str = "called off";
pub(crate) const WHY_PEER_CALLED_OFF: &str = "called off by the peer";
pub(crate) const WHY_REPLACED: &str = "replaced by a newer copy";
pub(crate) const WHY_SHA: &str = "SHA-256 does not match";
pub(crate) const WHY_REFUSED: &str = "refused or stopped by the receiver";

impl Reason {
    /// The reason behind the `why` of a [`super::Finished`] failure.
    pub fn of(why: &str) -> Reason {
        match why {
            WHY_CLOSED => Reason::ConnectionLost,
            WHY_DAMAGED => Reason::Damaged,
            WHY_QUIT => Reason::Quit,
            WHY_CALLED_OFF | WHY_PEER_CALLED_OFF | WHY_REPLACED => Reason::CalledOff,
            WHY_SHA => Reason::Checksum,
            w if w.starts_with(WHY_CHANNEL_FAILED) => Reason::ConnectionLost,
            w => Reason::Failed(Fault::Said(w.to_owned())),
        }
    }
}

/// English, for the log and [`super::Finished`].
impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::TooMany => write!(f, "more than {MAX_ENTRIES} entries"),
            Reason::ListTooLarge => write!(
                f,
                "names of more than {} in all",
                size_text(OFFER_MAX as u64)
            ),
            Reason::NoSpace { needs, free } => write!(
                f,
                "not enough disk space: needs {}, {} free",
                size_text(*needs),
                size_text(*free)
            ),
            Reason::OverLimit { size, limit } => write!(
                f,
                "{} is over the max_copy_size of {}",
                size_text(*size),
                size_text(*limit)
            ),
            Reason::NoChannel => f.write_str("no file channel to the peer"),
            Reason::NoClipboard => f.write_str("no clipboard here to put them on"),
            Reason::Checksum => f.write_str(WHY_SHA),
            Reason::ConnectionLost => f.write_str(WHY_CLOSED),
            Reason::Damaged => f.write_str(WHY_DAMAGED),
            Reason::Quit => f.write_str(WHY_QUIT),
            Reason::Timeout { secs } => write!(f, "no part of the files came for {secs} s"),
            Reason::CalledOff => f.write_str(WHY_CALLED_OFF),
            Reason::CopiesAtOnce => write!(f, "{COMING_MAX} copies coming in already"),
            Reason::EntriesAtOnce => {
                write!(
                    f,
                    "more than {COMING_ENTRIES_MAX} entries coming in at once"
                )
            }
            Reason::NamesAtOnce => {
                write!(f, "names past {COMING_NAMES_MAX} bytes coming in at once")
            }
            Reason::NothingToSend => f.write_str("nothing to send"),
            Reason::AdminInFront => f.write_str("a window run as administrator is in front"),
            Reason::Failed(fault) => write!(f, "{fault}"),
        }
    }
}

/// Something about a copy the user may want to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Files copied here were not sent, or not all of them.
    NotSent { why: Reason },
    /// Copy `id` of `items` top-level items, `total` bytes, is coming in;
    /// `got` bytes are in. Sent when it starts (`got` 0) and then about once
    /// a second.
    Receiving {
        id: u64,
        items: usize,
        got: u64,
        total: u64,
    },
    /// Copy `id` came in whole and checked. `dropped`: a drag took it, so it
    /// is not on the clipboard. `pasted`: on the clipboard since it began,
    /// a paste read it while it came (and has it now).
    Received {
        id: u64,
        items: usize,
        total: u64,
        dropped: bool,
        pasted: bool,
    },
    /// Copy `id` did not come in; what was written of it is removed.
    NotReceived { id: u64, why: Reason },
    /// The drag of copy `id` onto this screen was called off.
    DragCalledOff { id: u64, why: Reason },
    /// Items of a copy go by another name than they have, to fit the
    /// system that has them (`renamed`), or were left out of it for a name
    /// no copy can carry (`left_out`).
    Renamed { renamed: usize, left_out: usize },
    /// A copy here other than files was larger than one message may be
    /// (`proto::MAX_FRAME_LEN`): this did not go to the other computer.
    TooLarge(TooLarge),
}

/// What of a copy was too large to go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TooLarge {
    /// Its picture; what else it held went.
    Picture,
    /// The HTML of its text, which went as plain text.
    Formatting,
    /// All of it.
    Copy,
}

impl TooLarge {
    /// Of the types `left` out of a copy; `rest`: something of it went.
    pub(crate) fn of(left: &[&'static str], rest: bool) -> TooLarge {
        if left.contains(&crate::MIME_PNG) && (rest || left.len() == 1) {
            TooLarge::Picture
        } else if rest {
            TooLarge::Formatting
        } else {
            TooLarge::Copy
        }
    }
}

/// Shows notices; runs on the copy's threads, so it must return at once.
pub type Reporter = Arc<dyn Fn(&Notice) + Send + Sync>;

static REPORTER: Mutex<Option<Reporter>> = Mutex::new(None);

/// Sends every notice of this process to `reporter` from now on; `None`
/// drops them.
pub fn report_to(reporter: Option<Reporter>) {
    *lock(&REPORTER) = reporter;
}

/// Hands `notice` to the reporter of the process, if any; one of a drag's
/// copy waits for its drop (see the module comment).
pub fn report(notice: &Notice) {
    match notice.copy() {
        Some(id) => report_for(id, notice),
        None => tell(notice),
    }
}

/// [`report`] for `notice`, which is about copy `id` but does not say so
/// itself ([`Notice::Renamed`]).
pub(crate) fn report_for(id: u64, notice: &Notice) {
    let mut d = lock(&DRAGS);
    d.expire(Instant::now());
    let pass = d.pass(id, notice);
    drop(d);
    if pass {
        tell(notice);
    }
}

fn tell(notice: &Notice) {
    let r = lock(&REPORTER).clone();
    if let Some(r) = r {
        r(notice);
    }
}

/// Copy `id` coming in is a drag's: what is told of it waits from now on
/// until its drop is taken, unless the drag core told already how it
/// ended.
pub(crate) fn hold_drag(id: u64) {
    lock(&DRAGS).hold(id);
}

/// Copy `id` going out is a drag's: what is told of it waits from now on
/// until the receiver says its drop was taken, for [`SENT_WAIT`] at most.
pub(crate) fn hold_sent(id: u64) {
    let now = Instant::now();
    let mut d = lock(&DRAGS);
    d.expire(now);
    d.hold_until(id, now + SENT_WAIT);
}

/// The drop of copy `id` was taken (or let go of, where the drop waits for
/// the files): what waited of it is told now, and the rest as it comes.
pub fn drop_taken(id: u64) {
    let waited = {
        let mut d = lock(&DRAGS);
        d.expire(Instant::now());
        d.open(id)
    };
    for n in &waited {
        tell(n);
    }
}

/// The drag of copy `id` ended without its drop being taken: nothing of
/// the copy is told, neither what waited nor what comes after.
pub fn drop_not_taken(id: u64) {
    let mut d = lock(&DRAGS);
    d.expire(Instant::now());
    d.shut(id);
}

impl Notice {
    /// The copy it is about, when it says.
    fn copy(&self) -> Option<u64> {
        match self {
            Notice::Receiving { id, .. }
            | Notice::Received { id, .. }
            | Notice::NotReceived { id, .. }
            | Notice::DragCalledOff { id, .. } => Some(*id),
            Notice::NotSent { .. } | Notice::Renamed { .. } | Notice::TooLarge(_) => None,
        }
    }
}

/// Most drags' copies [`Drags`] keeps track of; the oldest goes first.
const DRAGS_MAX: usize = 64;

/// Longest what a drag's copy going out tells waits for the receiver to say
/// how its drop ended: one connection lost meanwhile never says. A drop
/// whose target reads the copy as it comes says once it is read.
pub const SENT_WAIT: Duration = Duration::from_secs(10 * 60);

static DRAGS: Mutex<Drags> = Mutex::new(Drags::new());

/// Whether what is told of a drag's copy goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// Its drop is not taken yet: it waits.
    Waiting,
    /// Taken: it goes.
    Open,
    /// Not taken, or called off before it dropped: it never goes.
    Shut,
}

#[derive(Debug)]
struct Held {
    id: u64,
    gate: Gate,
    /// What waits, oldest first: the latest progress, and what came after
    /// it.
    kept: Vec<Notice>,
    /// When it is shut if it still waits; `None`: it waits as long as it
    /// takes.
    until: Option<Instant>,
}

/// The copies of the drags heard of last, newest last, and whether what is
/// told of each goes. A gate opens or shuts once; a copy not among them is
/// told as it comes.
#[derive(Debug)]
struct Drags {
    held: VecDeque<Held>,
}

impl Drags {
    const fn new() -> Drags {
        Drags {
            held: VecDeque::new(),
        }
    }

    fn find(&mut self, id: u64) -> Option<&mut Held> {
        self.held.iter_mut().find(|h| h.id == id)
    }

    fn add(&mut self, id: u64, gate: Gate) {
        if self.held.len() == DRAGS_MAX {
            self.held.pop_front();
        }
        self.held.push_back(Held {
            id,
            gate,
            kept: Vec::new(),
            until: None,
        });
    }

    /// See [`hold_drag`].
    fn hold(&mut self, id: u64) {
        if self.find(id).is_none() {
            self.add(id, Gate::Waiting);
        }
    }

    /// See [`hold_sent`]: as [`Drags::hold`], shut at `until` if it still
    /// waits then.
    fn hold_until(&mut self, id: u64, until: Instant) {
        if self.find(id).is_none() {
            self.add(id, Gate::Waiting);
            if let Some(h) = self.held.back_mut() {
                h.until = Some(until);
            }
        }
    }

    /// Shuts the gates still waiting whose time is up by `now`.
    fn expire(&mut self, now: Instant) {
        for h in &mut self.held {
            if h.gate == Gate::Waiting && h.until.is_some_and(|u| u <= now) {
                h.gate = Gate::Shut;
                h.kept.clear();
            }
        }
    }

    /// See [`drop_taken`]: returns what waited.
    fn open(&mut self, id: u64) -> Vec<Notice> {
        match self.find(id) {
            Some(h) if h.gate == Gate::Waiting => {
                h.gate = Gate::Open;
                std::mem::take(&mut h.kept)
            }
            Some(_) => Vec::new(),
            // Its copy has not started coming in yet.
            None => {
                self.add(id, Gate::Open);
                Vec::new()
            }
        }
    }

    /// See [`drop_not_taken`].
    fn shut(&mut self, id: u64) {
        match self.find(id) {
            Some(h) if h.gate == Gate::Waiting => {
                h.gate = Gate::Shut;
                h.kept.clear();
            }
            Some(_) => {}
            None => self.add(id, Gate::Shut),
        }
    }

    /// Whether `n`, about copy `id`, goes now; kept when it waits, a newer
    /// progress in place of the one before.
    fn pass(&mut self, id: u64, n: &Notice) -> bool {
        let Some(h) = self.find(id) else {
            return true;
        };
        match h.gate {
            Gate::Open => true,
            Gate::Shut => false,
            Gate::Waiting => {
                if matches!(n, Notice::Receiving { .. }) {
                    h.kept.retain(|k| !matches!(k, Notice::Receiving { .. }));
                }
                h.kept.push(n.clone());
                false
            }
        }
    }
}

/// "5 B", "12.0 KiB", "340.5 MiB", "4.2 GiB": binary units, one decimal.
pub fn size_text(n: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// How far `got` of `total` is, 0 to 100; an empty copy is done.
pub fn percent(got: u64, total: u64) -> u8 {
    if total == 0 {
        return 100;
    }
    (u128::from(got.min(total)) * 100 / u128::from(total)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_percents_read_well_past_4_gib() {
        assert_eq!(size_text(5), "5 B");
        assert_eq!(size_text(1536), "1.5 KiB");
        assert_eq!(size_text(5 << 30), "5.0 GiB");
        assert_eq!(size_text(u64::MAX), "16.0 EiB");
        assert_eq!(percent(0, 0), 100);
        assert_eq!(percent(1, 3), 33);
        assert_eq!(percent(u64::MAX / 2, u64::MAX), 49);
        assert_eq!(percent(u64::MAX, u64::MAX), 100);
        assert_eq!(percent(9 << 30, 10 << 30), 90);
    }

    fn coming(id: u64, got: u64) -> Notice {
        Notice::Receiving {
            id,
            items: 2,
            got,
            total: 100,
        }
    }

    fn passed(d: &mut Drags, id: u64, notes: &[Notice]) -> Vec<Notice> {
        notes.iter().filter(|n| d.pass(id, n)).cloned().collect()
    }

    #[test]
    fn a_drags_copy_is_told_only_once_its_drop_is_taken() {
        let mut d = Drags::new();
        let renamed = Notice::Renamed {
            renamed: 1,
            left_out: 0,
        };
        // Not a drag's: told as it comes.
        assert_eq!(passed(&mut d, 9, &[coming(9, 5)]), [coming(9, 5)]);

        d.hold(1);
        assert!(
            passed(&mut d, 1, &[renamed.clone(), coming(1, 0), coming(1, 40)]).is_empty(),
            "the drag is still going"
        );
        assert_eq!(
            d.open(1),
            [renamed, coming(1, 40)],
            "the latest progress, in order"
        );
        assert_eq!(passed(&mut d, 1, &[coming(1, 70)]), [coming(1, 70)]);
        d.shut(1);
        assert_eq!(passed(&mut d, 1, &[coming(1, 90)]), [coming(1, 90)], "once");

        // Let go where nothing takes files: nothing of it, ever.
        d.hold(2);
        let end = Notice::NotReceived {
            id: 2,
            why: Reason::CalledOff,
        };
        assert!(passed(&mut d, 2, &[coming(2, 30)]).is_empty());
        d.shut(2);
        assert!(passed(&mut d, 2, &[end.clone()]).is_empty());
        assert!(d.open(2).is_empty());
        assert!(passed(&mut d, 2, &[coming(2, 50), end]).is_empty());

        // Its drop told before the copy started coming in.
        d.shut(3);
        d.hold(3);
        assert!(passed(&mut d, 3, &[coming(3, 0)]).is_empty());
        assert!(d.open(4).is_empty());
        d.hold(4);
        assert_eq!(passed(&mut d, 4, &[coming(4, 0)]), [coming(4, 0)]);

        // In whole before the drop: the end waits with the progress.
        d.hold(5);
        let done = Notice::Received {
            id: 5,
            items: 2,
            total: 100,
            dropped: true,
            pasted: false,
        };
        assert!(passed(&mut d, 5, &[coming(5, 60), done.clone()]).is_empty());
        assert_eq!(d.open(5), [coming(5, 60), done]);
    }

    #[test]
    fn what_a_sent_drags_copy_tells_waits_for_the_peers_word_and_no_longer() {
        let mut d = Drags::new();
        let now = Instant::now();
        let renamed = Notice::Renamed {
            renamed: 1,
            left_out: 0,
        };
        let not_sent = Notice::NotSent {
            why: Reason::ConnectionLost,
        };
        d.hold_until(1, now + SENT_WAIT);
        d.hold_until(2, now + SENT_WAIT);
        d.hold_until(3, now + SENT_WAIT);
        for id in [1, 2, 3] {
            assert!(passed(&mut d, id, &[renamed.clone()]).is_empty());
        }
        d.expire(now + SENT_WAIT - Duration::from_secs(1));
        assert_eq!(d.open(1), [renamed.clone()], "taken over there");
        assert_eq!(passed(&mut d, 1, &[not_sent.clone()]), [not_sent.clone()]);
        d.shut(2);
        assert!(passed(&mut d, 2, &[not_sent.clone()]).is_empty());

        // The peer never said: given up on, and nothing of it goes after.
        d.expire(now + SENT_WAIT);
        assert!(d.open(3).is_empty());
        assert!(passed(&mut d, 3, &[not_sent]).is_empty());

        // A copy coming in waits for its drop as long as it takes.
        d.hold(4);
        d.expire(now + SENT_WAIT * 10);
        assert!(passed(&mut d, 4, &[coming(4, 1)]).is_empty());
        assert_eq!(d.open(4), [coming(4, 1)]);
    }

    #[test]
    fn only_so_many_drags_are_kept_track_of() {
        let mut d = Drags::new();
        for id in 0..DRAGS_MAX as u64 + 1 {
            d.hold(id);
        }
        assert_eq!(d.held.len(), DRAGS_MAX);
        assert_eq!(
            passed(&mut d, 0, &[coming(0, 1)]),
            [coming(0, 1)],
            "forgotten"
        );
        assert!(passed(&mut d, 1, &[coming(1, 1)]).is_empty());
    }

    #[test]
    fn reasons_read_back_from_what_the_copy_code_logs() {
        for r in [
            Reason::ConnectionLost,
            Reason::Quit,
            Reason::CalledOff,
            Reason::Checksum,
        ] {
            assert_eq!(Reason::of(&r.to_string()), r);
        }
        assert_eq!(
            Reason::of("file channel failed: broken pipe"),
            Reason::ConnectionLost
        );
        assert_eq!(Reason::of(WHY_REPLACED), Reason::CalledOff);
        assert_eq!(
            Reason::of("writing a.txt: no room"),
            Reason::Failed(Fault::Said("writing a.txt: no room".into()))
        );
        assert_eq!(
            Reason::from(Fault::Writing("a.txt".into(), "no room".into())).to_string(),
            "writing \"a.txt\": no room"
        );
        assert_eq!(Reason::from(Fault::said(WHY_SHA)), Reason::Checksum);
        assert_eq!(
            Reason::NoSpace {
                needs: 6 << 30,
                free: 2 << 30
            }
            .to_string(),
            "not enough disk space: needs 6.0 GiB, 2.0 GiB free"
        );
    }
}
