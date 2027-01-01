use crate::error::ProtoError;
use crate::input::MSG_MAX;
use crate::trail::{self, Spot};
use crate::wire::{Dec, Enc};
use crate::{CLIP_PART_MAX, FILE_CHUNK_MAX, MAX_FRAME_LEN};

pub const BUTTON_LEFT: u8 = 1;
pub const BUTTON_MIDDLE: u8 = 2;
pub const BUTTON_RIGHT: u8 = 3;
pub const BUTTON_BACK: u8 = 4;
pub const BUTTON_FORWARD: u8 = 5;

/// One wheel notch in `Msg::Wheel`.
pub const WHEEL_DELTA: i32 = 120;

/// Most monitors a client lists in `Msg::Hello`.
pub const MAX_MONITORS: usize = 16;

/// A client monitor in `Msg::Hello`, in the client's pixels from the top
/// left of the box around all of its monitors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Monitor {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
}

/// Most borders in `Msg::DragExits`: each side of each monitor.
pub const MAX_DRAG_EXITS: usize = MAX_MONITORS * 4;

/// A border of a client screen that leads to another screen, in
/// `Msg::DragExits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DragExit {
    /// The monitor whose border it is, numbered as the client's `Hello`
    /// lists those with an area; [`DragExit::DESKTOP`] for the border of
    /// the box around all of them.
    pub monitor: u16,
    /// The side of that monitor: 0 left, 1 right, 2 top, 3 bottom, as in
    /// `Msg::DragOver`.
    pub side: u8,
}

impl DragExit {
    /// [`DragExit::monitor`] for the border of the whole desktop, when the
    /// client's monitors are not known.
    pub const DESKTOP: u16 = u16::MAX;
}

/// Bit of the `len` of the `Msg::ClipAck` each side starts a file channel
/// with: it takes `Msg::FileMetas`. No clipboard goes over that channel, so
/// a `ClipAck` means nothing else there, and one that does not know the bit
/// (up to 0.4.4) leaves the message alone; it says nothing of its own.
pub const FILES_TAKE_METAS: u32 = 1;

/// Another bit there: it says of each copy that came in whole that it did,
/// with the `Msg::FileDone` it got back, and once more of the last one as the
/// next file channel opens. A Floe that does not know a copy of its own can
/// be told of so (up to 0.4.4) leaves such a `FileDone` alone.
pub const FILES_SAY_IN: u32 = 2;

/// What an entry of an offer is besides its name and size, in
/// `Msg::FileMetas`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileMeta {
    /// When it was changed last, as [`FileMeta::time`] gives it; `None` when
    /// not known.
    pub modified: Option<(i64, u32)>,
    /// Whether a file may be run (an execute bit is set); `None` for a
    /// folder, and from a system without such bits (Windows).
    pub exec: Option<bool>,
}

impl FileMeta {
    /// The time `secs` seconds after 1970 began (negative: before) and
    /// `nanos` nanoseconds later. `None` for one that is no time, or whose
    /// nanoseconds since 1970 do not fit an `i64` (the years 1677 to 2262
    /// do): some file systems keep times so, and what they make of others
    /// is not known.
    pub fn time(secs: i64, nanos: u32) -> Option<(i64, u32)> {
        const MOST: i64 = i64::MAX / 1_000_000_000;
        (nanos < 1_000_000_000 && (-MOST..MOST).contains(&secs)).then_some((secs, nanos))
    }
}

/// What `Msg::Helper` says. A Windows client's input helper takes all of its
/// input, whatever window is in front, once the client's two connections
/// both say in their keepalives that they take this message
/// ([`crate::KEEPALIVE_HELPER`]), and the motion gets to the helper
/// ([`HelperNote::Hears`]); it goes to no other connection. The server
/// alone decides which connection gets the input, and each injects what it
/// is sent. The user's Floe gets it only while files dragged onto the client
/// are being dropped, while the helper does not answer, and once it is gone.
///
/// What is held down as the input goes from one to the other stays down: the
/// one forgets it ([`HelperNote::Kept`]), the other takes it for its own
/// ([`HelperNote::HoldsKey`], [`HelperNote::HoldsButton`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperNote {
    /// Server -> client: the connections take turns again (`Msg::Turn`).
    Off,
    /// Server -> client: the helper takes the input. From now on a helper's
    /// `Msg::Turn` says whether it can inject at all, and the user's Floe's
    /// whether it can on the user's desktop.
    On,
    /// Server -> the user's Floe: the cursor entered the client's screen,
    /// the input going to the helper. Server -> the helper: the input comes
    /// to it from the user's Floe with the `Enter` that follows.
    Here,
    /// Server -> the user's Floe: the cursor left the client's screen, the
    /// input having gone to the helper.
    Away,
    /// Server -> the user's Floe: the rate of the motion that goes to the
    /// helper, which its status shows for its own: `hz` a second, now
    /// (`live`) or as the cursor last moved.
    Rate { hz: u32, live: bool },
    /// The user's Floe -> server: the drag of the `n`th `DragFiles` of this
    /// connection, counted from 1, and those before it are over here, with
    /// their buttons let go of.
    DragDone(u32),
    /// Server -> client: the input goes to the client's other connection,
    /// with what is held down: this one forgets that without letting go.
    /// Said again to the input helper as it connects again, before any
    /// input, when its last connection was lost since.
    Kept,
    /// Server -> client, after the `Enter` that follows [`HelperNote::Kept`]:
    /// the other connection pressed the key and it is held (`down`): it is
    /// this one's to let go of. Else it was let go of there last, which may
    /// not have gone in.
    HoldsKey { code: u32, down: bool },
    /// [`HelperNote::HoldsKey`] for a button.
    HoldsButton { button: u8, down: bool },
    /// The input helper -> server: a motion with [`crate::MOTION_PROBE`]
    /// came, so motion gets here.
    Hears,
    /// The user's Floe -> server: the files of copy `0` are all in here, or
    /// do not come any more. The server only knows when it sent the last of
    /// them, which on a slow network is long before.
    FilesIn(u64),
    /// Server -> the input helper that said [`crate::KEEPALIVE_LATE`], after
    /// the `Enter` that brings the input to it: from now on it counts the
    /// keys, buttons and wheel turns it puts in, `sent` of them having gone to
    /// it before.
    /// `word`, new each time, is what the client's user's Floe asks for that
    /// count with (`Msg::Late`).
    Word { word: u64, sent: u64 },
    /// Server -> the user's Floe that said [`crate::KEEPALIVE_LATE`]: what is
    /// in front there? It answers with the number, before `Msg::Late`. Number
    /// 0, after [`HelperNote::On`], is answered again each time the window in
    /// front becomes the user's own or is not any more, and each time another
    /// one that is not comes in its place; also of one that did by the time it
    /// is asked number 0 anew, beside the answer to that.
    AskFront(u32),
    /// The user's Floe -> server: the answer to [`HelperNote::AskFront`]
    /// number `n`. For how long the window in front has been, with no other
    /// between, at least 1; 0 for one of an administrator's, none, and one
    /// not known. To number 0 only whether it is 0 counts. `only_ms`: for how
    /// long none but the user's own windows were in front, whichever.
    Front { n: u32, own_ms: u32, only_ms: u32 },
    /// Server -> the input helper that said [`crate::KEEPALIVE_LATE`], before
    /// [`HelperNote::Kept`]: the other connection is not told of this key, as
    /// it may be of what was typed on a UAC prompt. This one lets go of it,
    /// whatever it puts in no more.
    LetGo { code: u32 },
    /// The input helper -> a server that takes it (`Conn::takes_helper_proof`),
    /// right after its `Hello`: it holds the key `key`, as `sig` over this
    /// connection's binding and the client's name shows
    /// ([`crate::HelperProof`]). The programs of the client's user hold the
    /// pairing secret too, but not that key. The server takes the first key
    /// that proved itself under a client's name, and from then on no input
    /// helper under that name without it.
    Proof { key: [u8; 32], sig: [u8; 64] },
    /// Server -> the input helper, in answer to [`HelperNote::Proof`]: its key
    /// is the one known for the client, or is now (true). False: another one
    /// is known for it, and the connection is closed; the server forgets that
    /// one only when told to there.
    Proven(bool),
    /// The input helper that proved itself -> server: whether the input
    /// desktop is the user's with no window above the user's level in front
    /// or under the cursor (as it proved itself, and each time that changes).
    /// Only while it says so, and its keepalives do
    /// ([`crate::KEEPALIVE_OWN`]), does anything typed go to the client's
    /// user's Floe.
    Own(bool),
    /// The input helper that proved itself -> server, before it ends as its
    /// service told it to: it goes on its own. `forget`: for good, its key
    /// with it (the helper is turned off).
    Leaves { forget: bool },
}

/// Most keys and buttons in `Msg::Late`: a key held down repeats thirty times
/// a second, and what is typed until a side that hangs is known to must fit, as
/// all of it goes on or none.
pub const MAX_LATE: usize = 256;

/// Most wheel turns in `Msg::Late`, next to those: one that runs on tells of a
/// thousand a second.
pub const MAX_LATE_WHEEL: usize = 2048;

/// A key, a button or a wheel turn of `Msg::Late`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatePress {
    /// The key, 0 for a button and the wheel.
    pub code: u32,
    /// The button, and where the cursor was then.
    pub button: Option<(u8, (i32, i32))>,
    pub wheel: Option<LateWheel>,
    /// False for the wheel.
    pub down: bool,
    /// How long ago the server sent it, in milliseconds.
    pub ago_ms: u32,
}

/// A `Msg::Wheel` of `Msg::Late`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LateWheel {
    pub dx: i32,
    pub dy: i32,
    /// Where the cursor was then, when that is known.
    pub at: Option<(i32, i32)>,
}

/// Control channel message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Msg {
    /// Client -> server, first message. Screen size in client pixels.
    Hello {
        version: u16,
        screen_w: u32,
        screen_h: u32,
        name: String,
        /// The client's display scale in percent (100 = no scaling), to move
        /// the cursor there as far as on the server, measured in what is shown.
        scale_pct: u16,
        /// Its monitors, at most [`MAX_MONITORS`]: moves are scaled by the size
        /// of the one the cursor is on over the server monitor's.
        monitors: Vec<Monitor>,
        /// The client's Floe version ([`crate::APP_VERSION`]).
        app: String,
        /// The connection is the client's input helper's (`floe agent` on
        /// Windows), which injects where the user's Floe cannot. The server
        /// keeps it next to the user's Floe's connection under the same
        /// name, and sends the client's input to the one that has the turn
        /// (`Turn`).
        helper: bool,
    },
    /// Server -> client, reply to `Hello`. Also client -> server as the first
    /// message on a file channel, with the `session_id` of the control
    /// channel it goes with, so the server knows whose it is.
    Welcome {
        version: u16,
        session_id: u64,
        /// The sender's Floe version ([`crate::APP_VERSION`]).
        app: String,
    },
    /// The cursor entered the client screen at (x, y).
    Enter {
        x: i32,
        y: i32,
    },
    /// The cursor left the client screen; the client releases all held keys and buttons.
    Leave,
    /// `code` is a Linux evdev keycode.
    Key {
        code: u32,
        down: bool,
    },
    /// `button` is one of the `BUTTON_*` constants.
    Button {
        button: u8,
        down: bool,
    },
    /// `WHEEL_DELTA` (120) per notch. Positive `dy` scrolls up, positive `dx` scrolls right.
    Wheel {
        dx: i32,
        dy: i32,
    },
    /// Clipboard contents as (mime type, data) pairs. `seq` numbers the
    /// sender's clipboard changes in the order they were made, with its
    /// copies of files for the clipboard (`FileOffer`) and its
    /// `FileClipChange`s: the two channels may bring them in another order,
    /// and the receiver takes one only when no newer one came before it. A
    /// server passing a client's offer on numbers it anew, among its own.
    ClipOffer {
        seq: u32,
        formats: Vec<(String, Vec<u8>)>,
    },
    /// Placeholder: ask for one format of clipboard offer `seq`.
    ClipRequest {
        seq: u32,
        mime: String,
    },
    /// File channel: the start of copy `transfer_id`, as (name, size) pairs.
    /// A name is a relative path with `/` between parts; one that ends in `/`
    /// is a folder (size 0). Folders come before what is in them. `drag`
    /// says the copy is a drag's, else it is one for the clipboard: the
    /// receiver knows which as it starts, before or after the `DragFiles`
    /// of a drag comes on the control channel. An empty list cancels
    /// `transfer_id` only (its `drag` says nothing): several copies may be
    /// on their way at once, their `FileChunk`s taking turns, and one may be
    /// offered well before its first piece comes (it waits for its turn on
    /// the sender). `seq` places a copy for the clipboard among the
    /// sender's clipboard changes, as in `ClipOffer`; a drag's and an empty
    /// offer say nothing by it.
    FileOffer {
        transfer_id: u64,
        drag: bool,
        seq: u32,
        files: Vec<(String, u64)>,
    },
    /// File channel: the first entries of the offer of copy `transfer_id`,
    /// as in `FileOffer`, when they do not all fit in one frame. The parts
    /// come in order, then the `FileOffer` with the last entries; those of
    /// other copies may come between them. Each says `drag` as the
    /// `FileOffer` does.
    FileOfferMore {
        transfer_id: u64,
        drag: bool,
        files: Vec<(String, u64)>,
    },
    /// File channel, to a peer that said it takes this
    /// ([`FILES_TAKE_METAS`]): one [`FileMeta`] for each entry of the
    /// `FileOfferMore` or `FileOffer` of copy `transfer_id` that comes next,
    /// in its order.
    FileMetas {
        transfer_id: u64,
        metas: Vec<FileMeta>,
    },
    /// File channel: bytes `offset..` of entry `index` of the offer. `data` is
    /// at most `FILE_CHUNK_MAX` bytes; chunks come in order, file by file.
    FileChunk {
        transfer_id: u64,
        index: u32,
        offset: u64,
        data: Vec<u8>,
    },
    /// File channel: the end of copy `transfer_id`, with the SHA-256 of the
    /// contents of all its files one after the other, in offer order. Sent
    /// back by the receiver, the copy came in whole ([`FILES_SAY_IN`]).
    FileDone {
        transfer_id: u64,
        sha256: [u8; 32],
    },
    Ping {
        t_us: u64,
    },
    /// Bytes `offset..` of an encoded `ClipOffer` of `total` bytes, too large
    /// to go in one frame: sent in parts so that keys and pings can go
    /// between them. `data` is at most `CLIP_PART_MAX` bytes. The parts of one
    /// offer come in order; a part at offset 0 starts a new offer and drops
    /// one not yet complete.
    ClipPart {
        seq: u32,
        offset: u32,
        total: u32,
        data: Vec<u8>,
    },
    /// The receiver of `ClipPart`s read `len` more bytes of their `data`, so
    /// the sender may send more.
    ClipAck {
        len: u32,
    },
    Pong {
        t_us: u64,
    },
    Bye,
    /// Server -> the receiving client: files are being dragged onto the
    /// client screen. The files come from the server or from another client.
    /// `names` are the top-level names of the dragged items, in order; the
    /// files themselves come on the file channel as copy `transfer_id`.
    DragFiles {
        transfer_id: u64,
        names: Vec<String>,
    },
    /// Either way: the drag of copy `transfer_id` is called off.
    DragCancel {
        transfer_id: u64,
    },
    /// Server -> client: the borders of the client screen that lead to
    /// another screen, at most [`MAX_DRAG_EXITS`]; a drag of files over one
    /// of them may go over. Sent again when the layout or the connected
    /// clients change.
    DragExits {
        exits: Vec<DragExit>,
    },
    /// Client -> server: a file drag is over the strip on `side` (0 left,
    /// 1 right, 2 top, 3 bottom). `names` are the top-level names of the
    /// dragged items, in order; an empty list means the drag left.
    DragOver {
        side: u8,
        names: Vec<String>,
    },
    /// Server -> the source client: the drag crossed over. Send its files now
    /// as copy `transfer_id` and end the local drag.
    DragSend {
        transfer_id: u64,
    },
    /// Either way: what was sent as `ClipOffer` `seq` went off the sender's
    /// clipboard, which now holds nothing (a password manager clearing what
    /// it copied, say). The receiver empties its clipboard too if it still
    /// holds that offer. The server passes one from a client on to the
    /// clients it passed the offer on to.
    ClipClear {
        seq: u32,
    },
    /// File channel: the sender's clipboard changed to something other
    /// than files, which went to the peer as `ClipOffer` on the control
    /// channel; that can come before or after the offers on this channel,
    /// so this tells where the change falls among them. The sender's copies
    /// for the clipboard offered before this one are out of date: the
    /// receiver calls them off but one a paste reads already, which comes in
    /// whole. A drag's goes on, as do copies offered after it. `seq` is
    /// that of the change, as in `ClipOffer`.
    FileClipChange {
        seq: u32,
    },
    /// Either way, the receiver of a drag to its source: the drop of copy
    /// `transfer_id` was taken (`taken`), or the drag ended with nothing
    /// taking it. The source tells its user of the copy only once it hears
    /// this, and then only when taken. The server passes one for a drag it
    /// carried off a client on to that client.
    DragLanded {
        transfer_id: u64,
        taken: bool,
    },
    /// Client -> server: whether this connection has the turn to inject
    /// the client's input now. A client with an input helper keeps both
    /// connections and says which one has it; the server sends the
    /// client's input to that one. Until it says otherwise, a user's
    /// Floe's connection has the turn and a helper's does not.
    /// Server -> client, with `mine: false`: the input goes to the
    /// client's other connection from now on, the cursor staying on its
    /// screen; this one lets go of what it holds.
    Turn {
        mine: bool,
    },
    /// Server -> a client whose keepalives carry
    /// [`crate::KEEPALIVE_STROKES`], in place of `Button`: the button and
    /// where the cursor was, as the motion comes on another channel and can
    /// be late or lost. The positions numbered below `before` (see
    /// [`crate::Motion::index`]) were sent before it; one that comes later
    /// is out of date. `trail` holds the last of those a button was held
    /// at, oldest first, up to number `before - 1`: the newest that fit in a
    /// datagram with it, at most [`MAX_TRAIL`] bytes. `count` counts these
    /// messages, this one too, up to [`crate::BUTTON_COUNTS`] and from 0
    /// again: the positions of a stroke say which of them they came after
    /// (see [`crate::Motion::count`]).
    ButtonAt {
        button: u8,
        down: bool,
        count: u8,
        at: Spot,
        before: u64,
        trail: Vec<Spot>,
    },
    /// See [`HelperNote`].
    Helper(HelperNote),
    /// Server -> the user's Floe that said [`crate::KEEPALIVE_LATE`], after
    /// the `Enter` that brings the input to it from an input helper that
    /// hangs, when the window in front there was in front before the first
    /// of them and is the user's own ([`HelperNote::Front`]): the keys,
    /// buttons and wheel turns that one had yet to answer for, oldest first,
    /// at most [`MAX_LATE`] and [`MAX_LATE_WHEEL`]. The first is number
    /// `first` of those sent to it. Those it did not put in go in here: it
    /// says how many it did to who knows its `word` ([`HelperNote::Word`]).
    /// None of them when it had answered for all: no move it is still at is
    /// to go in either.
    Late {
        word: u64,
        first: u64,
        presses: Vec<LatePress>,
    },
}

/// The most bytes the `trail` of `Msg::ButtonAt` takes.
pub const MAX_TRAIL: usize = 4096;

const TAG_HELLO: u8 = 1;
const TAG_WELCOME: u8 = 2;
const TAG_ENTER: u8 = 3;
const TAG_LEAVE: u8 = 4;
const TAG_KEY: u8 = 5;
const TAG_BUTTON: u8 = 6;
const TAG_WHEEL: u8 = 7;
pub(crate) const TAG_CLIP_OFFER: u8 = 8;
const TAG_CLIP_REQUEST: u8 = 9;
const TAG_FILE_OFFER: u8 = 10;
const TAG_FILE_CHUNK: u8 = 11;
const TAG_FILE_DONE: u8 = 12;
const TAG_PING: u8 = 13;
const TAG_PONG: u8 = 14;
const TAG_BYE: u8 = 15;
const TAG_CLIP_PART: u8 = 16;
const TAG_CLIP_ACK: u8 = 17;
const TAG_DRAG_FILES: u8 = 18;
const TAG_DRAG_CANCEL: u8 = 19;
const TAG_DRAG_EXITS: u8 = 20;
const TAG_DRAG_OVER: u8 = 21;
const TAG_DRAG_SEND: u8 = 22;
const TAG_FILE_OFFER_MORE: u8 = 23;
const TAG_CLIP_CLEAR: u8 = 24;
const TAG_FILE_CLIP_CHANGE: u8 = 25;
const TAG_DRAG_LANDED: u8 = 26;
const TAG_TURN: u8 = 27;
const TAG_BUTTON_AT: u8 = 28;
const TAG_HELPER: u8 = 29;
const TAG_FILE_METAS: u8 = 30;
const TAG_LATE: u8 = 31;

/// What the first byte of an entry of `Msg::FileMetas` says: its time is
/// known, whether it may be run is known, and it may.
const META_TIME: u8 = 1;
const META_EXEC_KNOWN: u8 = 2;
const META_EXEC: u8 = 4;

/// Sides in `DragOver` and `DragExits` are 0..=3.
const SIDES: u8 = 4;

fn check_part(len: usize) -> Result<(), ProtoError> {
    if len > CLIP_PART_MAX {
        return Err(ProtoError::TooLarge {
            len,
            max: CLIP_PART_MAX,
        });
    }
    Ok(())
}

fn check_side(side: u8) -> Result<(), ProtoError> {
    if side >= SIDES {
        return Err(ProtoError::BadSide(side));
    }
    Ok(())
}

fn check_exit(exit: &DragExit) -> Result<(), ProtoError> {
    check_side(exit.side)?;
    if usize::from(exit.monitor) >= MAX_MONITORS && exit.monitor != DragExit::DESKTOP {
        return Err(ProtoError::BadMonitor(exit.monitor));
    }
    Ok(())
}

fn check_exits(len: usize) -> Result<(), ProtoError> {
    if len > MAX_DRAG_EXITS {
        return Err(ProtoError::TooLarge {
            len,
            max: MAX_DRAG_EXITS,
        });
    }
    Ok(())
}

fn check_late(presses: &[LatePress]) -> Result<(), ProtoError> {
    let wheel = presses.iter().filter(|p| p.wheel.is_some()).count();
    for (len, max) in [(wheel, MAX_LATE_WHEEL), (presses.len() - wheel, MAX_LATE)] {
        if len > max {
            return Err(ProtoError::TooLarge { len, max });
        }
    }
    Ok(())
}

fn check_chunk(len: usize) -> Result<(), ProtoError> {
    if len > FILE_CHUNK_MAX {
        return Err(ProtoError::TooLarge {
            len,
            max: FILE_CHUNK_MAX,
        });
    }
    Ok(())
}

/// The (name, size) pairs that end `FileOffer` and `FileOfferMore`.
fn file_list(e: &mut Enc, files: &[(String, u64)]) -> Result<(), ProtoError> {
    e.count(files.len())?;
    for (name, size) in files {
        e.str(name)?;
        e.u64(*size);
    }
    Ok(())
}

fn read_file_list(d: &mut Dec<'_>) -> Result<Vec<(String, u64)>, ProtoError> {
    let n = d.count()?;
    let mut files = Vec::new();
    for _ in 0..n {
        let name = d.string()?;
        let size = d.u64()?;
        files.push((name, size));
    }
    Ok(files)
}

impl Msg {
    /// Its kind, without what it holds, for the log.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "Hello",
            Self::Welcome { .. } => "Welcome",
            Self::Enter { .. } => "Enter",
            Self::Leave => "Leave",
            Self::Key { .. } => "Key",
            Self::Button { .. } => "Button",
            Self::ButtonAt { .. } => "ButtonAt",
            Self::Wheel { .. } => "Wheel",
            Self::ClipOffer { .. } => "ClipOffer",
            Self::ClipRequest { .. } => "ClipRequest",
            Self::FileOffer { .. } => "FileOffer",
            Self::FileOfferMore { .. } => "FileOfferMore",
            Self::FileMetas { .. } => "FileMetas",
            Self::FileChunk { .. } => "FileChunk",
            Self::FileDone { .. } => "FileDone",
            Self::Ping { .. } => "Ping",
            Self::ClipPart { .. } => "ClipPart",
            Self::ClipAck { .. } => "ClipAck",
            Self::Pong { .. } => "Pong",
            Self::Bye => "Bye",
            Self::DragFiles { .. } => "DragFiles",
            Self::DragCancel { .. } => "DragCancel",
            Self::DragExits { .. } => "DragExits",
            Self::DragOver { .. } => "DragOver",
            Self::DragSend { .. } => "DragSend",
            Self::ClipClear { .. } => "ClipClear",
            Self::FileClipChange { .. } => "FileClipChange",
            Self::DragLanded { .. } => "DragLanded",
            Self::Turn { .. } => "Turn",
            Self::Helper(_) => "Helper",
            Self::Late { .. } => "Late",
        }
    }

    /// Encodes as `tag:u8 | fields`, integers big-endian, strings and byte
    /// strings as `len:u32 | bytes`, lists as `count:u32 | items`.
    pub fn encode(&self) -> Result<Vec<u8>, ProtoError> {
        let e = match self {
            Msg::Hello {
                version,
                screen_w,
                screen_h,
                name,
                scale_pct,
                monitors,
                app,
                helper,
            } => {
                let mut e = Enc::new(TAG_HELLO);
                e.u16(*version);
                e.u32(*screen_w);
                e.u32(*screen_h);
                e.str(name)?;
                e.u16(*scale_pct);
                if monitors.len() > MAX_MONITORS {
                    return Err(ProtoError::TooLarge {
                        len: monitors.len(),
                        max: MAX_MONITORS,
                    });
                }
                e.count(monitors.len())?;
                for m in monitors {
                    e.i32(m.x);
                    e.i32(m.y);
                    e.u32(m.w);
                    e.u32(m.h);
                }
                e.str(app)?;
                e.bool(*helper);
                e
            }
            Msg::Welcome {
                version,
                session_id,
                app,
            } => {
                let mut e = Enc::new(TAG_WELCOME);
                e.u16(*version);
                e.u64(*session_id);
                e.str(app)?;
                e
            }
            Msg::Enter { x, y } => {
                let mut e = Enc::new(TAG_ENTER);
                e.i32(*x);
                e.i32(*y);
                e
            }
            Msg::Leave => Enc::new(TAG_LEAVE),
            Msg::Key { code, down } => {
                let mut e = Enc::new(TAG_KEY);
                e.u32(*code);
                e.bool(*down);
                e
            }
            Msg::Button { button, down } => {
                let mut e = Enc::new(TAG_BUTTON);
                e.u8(*button);
                e.bool(*down);
                e
            }
            Msg::Wheel { dx, dy } => {
                let mut e = Enc::new(TAG_WHEEL);
                e.i32(*dx);
                e.i32(*dy);
                e
            }
            Msg::ClipOffer { seq, formats } => {
                let mut e = Enc::new(TAG_CLIP_OFFER);
                e.u32(*seq);
                e.count(formats.len())?;
                for (mime, data) in formats {
                    e.str(mime)?;
                    e.bytes(data)?;
                }
                e
            }
            Msg::ClipRequest { seq, mime } => {
                let mut e = Enc::new(TAG_CLIP_REQUEST);
                e.u32(*seq);
                e.str(mime)?;
                e
            }
            Msg::FileOffer {
                transfer_id,
                drag,
                seq,
                files,
            } => {
                let mut e = Enc::new(TAG_FILE_OFFER);
                e.u64(*transfer_id);
                e.bool(*drag);
                e.u32(*seq);
                file_list(&mut e, files)?;
                e
            }
            Msg::FileOfferMore {
                transfer_id,
                drag,
                files,
            } => {
                let mut e = Enc::new(TAG_FILE_OFFER_MORE);
                e.u64(*transfer_id);
                e.bool(*drag);
                file_list(&mut e, files)?;
                e
            }
            Msg::FileMetas { transfer_id, metas } => {
                let mut e = Enc::new(TAG_FILE_METAS);
                e.u64(*transfer_id);
                e.count(metas.len())?;
                for m in metas {
                    let time = m.modified.map_or(0, |_| META_TIME);
                    let exec = match m.exec {
                        None => 0,
                        Some(false) => META_EXEC_KNOWN,
                        Some(true) => META_EXEC_KNOWN | META_EXEC,
                    };
                    let (secs, nanos) = m.modified.unwrap_or_default();
                    e.u8(time | exec);
                    e.u64(secs as u64);
                    e.u32(nanos);
                }
                e
            }
            Msg::FileChunk {
                transfer_id,
                index,
                offset,
                data,
            } => {
                check_chunk(data.len())?;
                let mut e = Enc::new(TAG_FILE_CHUNK);
                e.u64(*transfer_id);
                e.u32(*index);
                e.u64(*offset);
                e.bytes(data)?;
                e
            }
            Msg::FileDone {
                transfer_id,
                sha256,
            } => {
                let mut e = Enc::new(TAG_FILE_DONE);
                e.u64(*transfer_id);
                e.0.extend_from_slice(sha256);
                e
            }
            Msg::Ping { t_us } => {
                let mut e = Enc::new(TAG_PING);
                e.u64(*t_us);
                e
            }
            Msg::ClipPart {
                seq,
                offset,
                total,
                data,
            } => {
                check_part(data.len())?;
                let mut e = Enc::new(TAG_CLIP_PART);
                e.u32(*seq);
                e.u32(*offset);
                e.u32(*total);
                e.bytes(data)?;
                e
            }
            Msg::ClipAck { len } => {
                let mut e = Enc::new(TAG_CLIP_ACK);
                e.u32(*len);
                e
            }
            Msg::Pong { t_us } => {
                let mut e = Enc::new(TAG_PONG);
                e.u64(*t_us);
                e
            }
            Msg::Bye => Enc::new(TAG_BYE),
            Msg::DragFiles { transfer_id, names } => {
                let mut e = Enc::new(TAG_DRAG_FILES);
                e.u64(*transfer_id);
                e.count(names.len())?;
                for name in names {
                    e.str(name)?;
                }
                e
            }
            Msg::DragCancel { transfer_id } => {
                let mut e = Enc::new(TAG_DRAG_CANCEL);
                e.u64(*transfer_id);
                e
            }
            Msg::DragExits { exits } => {
                check_exits(exits.len())?;
                let mut e = Enc::new(TAG_DRAG_EXITS);
                e.count(exits.len())?;
                for exit in exits {
                    check_exit(exit)?;
                    e.u16(exit.monitor);
                    e.u8(exit.side);
                }
                e
            }
            Msg::DragOver { side, names } => {
                check_side(*side)?;
                let mut e = Enc::new(TAG_DRAG_OVER);
                e.u8(*side);
                e.count(names.len())?;
                for name in names {
                    e.str(name)?;
                }
                e
            }
            Msg::DragSend { transfer_id } => {
                let mut e = Enc::new(TAG_DRAG_SEND);
                e.u64(*transfer_id);
                e
            }
            Msg::ClipClear { seq } => {
                let mut e = Enc::new(TAG_CLIP_CLEAR);
                e.u32(*seq);
                e
            }
            Msg::FileClipChange { seq } => {
                let mut e = Enc::new(TAG_FILE_CLIP_CHANGE);
                e.u32(*seq);
                e
            }
            Msg::DragLanded { transfer_id, taken } => {
                let mut e = Enc::new(TAG_DRAG_LANDED);
                e.u64(*transfer_id);
                e.bool(*taken);
                e
            }
            Msg::Turn { mine } => {
                let mut e = Enc::new(TAG_TURN);
                e.bool(*mine);
                e
            }
            Msg::ButtonAt {
                button,
                down,
                count,
                at,
                before,
                trail,
            } => {
                let mut e = Enc::new(TAG_BUTTON_AT);
                e.u8(*button);
                e.bool(*down);
                e.i32(at.x);
                e.i32(at.y);
                e.u8(at.frac.0);
                e.u8(at.frac.1);
                e.u64(*before);
                let mut bytes = Vec::new();
                // What does not fit in a datagram waits for TCP: the button
                // goes without the oldest rather than later.
                let room = MSG_MAX - e.0.len() - size_of::<u32>();
                trail::put(&mut bytes, *at, *count, trail, room.min(MAX_TRAIL));
                e.bytes(&bytes)?;
                e
            }
            Msg::Helper(note) => {
                let mut e = Enc::new(TAG_HELPER);
                match note {
                    HelperNote::Off => e.u8(0),
                    HelperNote::On => e.u8(1),
                    HelperNote::Here => e.u8(2),
                    HelperNote::Away => e.u8(3),
                    HelperNote::DragDone(n) => {
                        e.u8(4);
                        e.u32(*n);
                    }
                    HelperNote::Rate { hz, live } => {
                        e.u8(5);
                        e.u32(*hz);
                        e.bool(*live);
                    }
                    HelperNote::Kept => e.u8(6),
                    HelperNote::HoldsKey { code, down } => {
                        e.u8(7);
                        e.u32(*code);
                        e.bool(*down);
                    }
                    HelperNote::HoldsButton { button, down } => {
                        e.u8(8);
                        e.u8(*button);
                        e.bool(*down);
                    }
                    HelperNote::Hears => e.u8(9),
                    HelperNote::FilesIn(id) => {
                        e.u8(10);
                        e.u64(*id);
                    }
                    HelperNote::Word { word, sent } => {
                        e.u8(11);
                        e.u64(*word);
                        e.u64(*sent);
                    }
                    HelperNote::AskFront(n) => {
                        e.u8(12);
                        e.u32(*n);
                    }
                    HelperNote::Front { n, own_ms, only_ms } => {
                        e.u8(13);
                        e.u32(*n);
                        e.u32(*own_ms);
                        e.u32(*only_ms);
                    }
                    HelperNote::LetGo { code } => {
                        e.u8(14);
                        e.u32(*code);
                    }
                    HelperNote::Proof { key, sig } => {
                        e.u8(15);
                        e.0.extend_from_slice(key);
                        e.0.extend_from_slice(sig);
                    }
                    HelperNote::Proven(known) => {
                        e.u8(16);
                        e.bool(*known);
                    }
                    HelperNote::Own(own) => {
                        e.u8(17);
                        e.bool(*own);
                    }
                    HelperNote::Leaves { forget } => {
                        e.u8(18);
                        e.bool(*forget);
                    }
                }
                e
            }
            Msg::Late {
                word,
                first,
                presses,
            } => {
                check_late(presses)?;
                let mut e = Enc::new(TAG_LATE);
                e.u64(*word);
                e.u64(*first);
                e.count(presses.len())?;
                for p in presses {
                    e.u32(p.code);
                    e.bool(p.button.is_some());
                    if let Some((button, (x, y))) = p.button {
                        e.u8(button);
                        e.i32(x);
                        e.i32(y);
                    }
                    e.bool(p.wheel.is_some());
                    if let Some(LateWheel { dx, dy, at }) = p.wheel {
                        e.i32(dx);
                        e.i32(dy);
                        e.bool(at.is_some());
                        if let Some((x, y)) = at {
                            e.i32(x);
                            e.i32(y);
                        }
                    }
                    e.bool(p.down);
                    e.u32(p.ago_ms);
                }
                e
            }
        };
        if e.0.len() > MAX_FRAME_LEN {
            return Err(ProtoError::TooLarge {
                len: e.0.len(),
                max: MAX_FRAME_LEN,
            });
        }
        Ok(e.0)
    }

    pub fn decode(buf: &[u8]) -> Result<Msg, ProtoError> {
        if buf.len() > MAX_FRAME_LEN {
            return Err(ProtoError::TooLarge {
                len: buf.len(),
                max: MAX_FRAME_LEN,
            });
        }
        let mut d = Dec::new(buf);
        let msg = match d.u8()? {
            TAG_HELLO => {
                let version = d.u16()?;
                let screen_w = d.u32()?;
                let screen_h = d.u32()?;
                let name = d.string()?;
                let scale_pct = d.u16()?;
                let n = d.count()?;
                if n > MAX_MONITORS {
                    return Err(ProtoError::TooLarge {
                        len: n,
                        max: MAX_MONITORS,
                    });
                }
                let mut monitors = Vec::with_capacity(n);
                for _ in 0..n {
                    monitors.push(Monitor {
                        x: d.i32()?,
                        y: d.i32()?,
                        w: d.u32()?,
                        h: d.u32()?,
                    });
                }
                Msg::Hello {
                    version,
                    screen_w,
                    screen_h,
                    name,
                    scale_pct,
                    monitors,
                    app: d.string()?,
                    helper: d.bool()?,
                }
            }
            TAG_WELCOME => Msg::Welcome {
                version: d.u16()?,
                session_id: d.u64()?,
                app: d.string()?,
            },
            TAG_ENTER => Msg::Enter {
                x: d.i32()?,
                y: d.i32()?,
            },
            TAG_LEAVE => Msg::Leave,
            TAG_KEY => Msg::Key {
                code: d.u32()?,
                down: d.bool()?,
            },
            TAG_BUTTON => Msg::Button {
                button: d.u8()?,
                down: d.bool()?,
            },
            TAG_WHEEL => Msg::Wheel {
                dx: d.i32()?,
                dy: d.i32()?,
            },
            TAG_CLIP_OFFER => {
                let seq = d.u32()?;
                let n = d.count()?;
                let mut formats = Vec::new();
                for _ in 0..n {
                    let mime = d.string()?;
                    let data = d.bytes()?;
                    formats.push((mime, data));
                }
                Msg::ClipOffer { seq, formats }
            }
            TAG_CLIP_REQUEST => Msg::ClipRequest {
                seq: d.u32()?,
                mime: d.string()?,
            },
            TAG_FILE_OFFER => {
                let transfer_id = d.u64()?;
                let drag = d.bool()?;
                let seq = d.u32()?;
                let files = read_file_list(&mut d)?;
                Msg::FileOffer {
                    transfer_id,
                    drag,
                    seq,
                    files,
                }
            }
            TAG_FILE_OFFER_MORE => {
                let transfer_id = d.u64()?;
                let drag = d.bool()?;
                let files = read_file_list(&mut d)?;
                Msg::FileOfferMore {
                    transfer_id,
                    drag,
                    files,
                }
            }
            TAG_FILE_METAS => {
                let transfer_id = d.u64()?;
                let n = d.count()?;
                let mut metas = Vec::new();
                for _ in 0..n {
                    let (has, secs, nanos) = (d.u8()?, d.u64()? as i64, d.u32()?);
                    let time = (has & META_TIME != 0).then(|| FileMeta::time(secs, nanos));
                    metas.push(FileMeta {
                        modified: time.flatten(),
                        exec: (has & META_EXEC_KNOWN != 0).then_some(has & META_EXEC != 0),
                    });
                }
                Msg::FileMetas { transfer_id, metas }
            }
            TAG_FILE_CHUNK => {
                let transfer_id = d.u64()?;
                let index = d.u32()?;
                let offset = d.u64()?;
                let data = d.bytes()?;
                check_chunk(data.len())?;
                Msg::FileChunk {
                    transfer_id,
                    index,
                    offset,
                    data,
                }
            }
            TAG_FILE_DONE => Msg::FileDone {
                transfer_id: d.u64()?,
                sha256: d.bytes32()?,
            },
            TAG_PING => Msg::Ping { t_us: d.u64()? },
            TAG_CLIP_PART => {
                let seq = d.u32()?;
                let offset = d.u32()?;
                let total = d.u32()?;
                let data = d.bytes()?;
                check_part(data.len())?;
                Msg::ClipPart {
                    seq,
                    offset,
                    total,
                    data,
                }
            }
            TAG_CLIP_ACK => Msg::ClipAck { len: d.u32()? },
            TAG_PONG => Msg::Pong { t_us: d.u64()? },
            TAG_BYE => Msg::Bye,
            TAG_DRAG_FILES => {
                let transfer_id = d.u64()?;
                let n = d.count()?;
                let mut names = Vec::new();
                for _ in 0..n {
                    names.push(d.string()?);
                }
                Msg::DragFiles { transfer_id, names }
            }
            TAG_DRAG_CANCEL => Msg::DragCancel {
                transfer_id: d.u64()?,
            },
            TAG_DRAG_EXITS => {
                let n = d.count()?;
                check_exits(n)?;
                let mut exits = Vec::with_capacity(n);
                for _ in 0..n {
                    let exit = DragExit {
                        monitor: d.u16()?,
                        side: d.u8()?,
                    };
                    check_exit(&exit)?;
                    exits.push(exit);
                }
                Msg::DragExits { exits }
            }
            TAG_DRAG_OVER => {
                let side = d.u8()?;
                check_side(side)?;
                let n = d.count()?;
                let mut names = Vec::new();
                for _ in 0..n {
                    names.push(d.string()?);
                }
                Msg::DragOver { side, names }
            }
            TAG_DRAG_SEND => Msg::DragSend {
                transfer_id: d.u64()?,
            },
            TAG_CLIP_CLEAR => Msg::ClipClear { seq: d.u32()? },
            TAG_FILE_CLIP_CHANGE => Msg::FileClipChange { seq: d.u32()? },
            TAG_DRAG_LANDED => Msg::DragLanded {
                transfer_id: d.u64()?,
                taken: d.bool()?,
            },
            TAG_TURN => Msg::Turn { mine: d.bool()? },
            TAG_BUTTON_AT => {
                let button = d.u8()?;
                let down = d.bool()?;
                let at = Spot {
                    x: d.i32()?,
                    y: d.i32()?,
                    frac: (d.u8()?, d.u8()?),
                };
                let before = d.u64()?;
                let bytes = d.bytes()?;
                if bytes.len() > MAX_TRAIL {
                    return Err(ProtoError::TooLarge {
                        len: bytes.len(),
                        max: MAX_TRAIL,
                    });
                }
                let mut trail = Vec::new();
                let count = trail::take(&bytes, at, &mut trail)?;
                if trail.len() as u64 > before {
                    return Err(ProtoError::BadTrail);
                }
                Msg::ButtonAt {
                    button,
                    down,
                    count,
                    at,
                    before,
                    trail,
                }
            }
            TAG_HELPER => Msg::Helper(match d.u8()? {
                0 => HelperNote::Off,
                1 => HelperNote::On,
                2 => HelperNote::Here,
                3 => HelperNote::Away,
                4 => HelperNote::DragDone(d.u32()?),
                5 => HelperNote::Rate {
                    hz: d.u32()?,
                    live: d.bool()?,
                },
                6 => HelperNote::Kept,
                7 => HelperNote::HoldsKey {
                    code: d.u32()?,
                    down: d.bool()?,
                },
                8 => HelperNote::HoldsButton {
                    button: d.u8()?,
                    down: d.bool()?,
                },
                9 => HelperNote::Hears,
                10 => HelperNote::FilesIn(d.u64()?),
                11 => HelperNote::Word {
                    word: d.u64()?,
                    sent: d.u64()?,
                },
                12 => HelperNote::AskFront(d.u32()?),
                13 => HelperNote::Front {
                    n: d.u32()?,
                    own_ms: d.u32()?,
                    only_ms: d.u32()?,
                },
                14 => HelperNote::LetGo { code: d.u32()? },
                15 => HelperNote::Proof {
                    key: d.bytes32()?,
                    sig: d.bytes64()?,
                },
                16 => HelperNote::Proven(d.bool()?),
                17 => HelperNote::Own(d.bool()?),
                18 => HelperNote::Leaves { forget: d.bool()? },
                n => return Err(ProtoError::BadHelperNote(n)),
            }),
            TAG_LATE => {
                let (word, first) = (d.u64()?, d.u64()?);
                let n = d.count()?;
                let max = MAX_LATE + MAX_LATE_WHEEL;
                if n > max {
                    return Err(ProtoError::TooLarge { len: n, max });
                }
                let mut presses = Vec::with_capacity(n);
                for _ in 0..n {
                    let code = d.u32()?;
                    let button = match d.bool()? {
                        true => Some((d.u8()?, (d.i32()?, d.i32()?))),
                        false => None,
                    };
                    let wheel = match d.bool()? {
                        true => Some(LateWheel {
                            dx: d.i32()?,
                            dy: d.i32()?,
                            at: match d.bool()? {
                                true => Some((d.i32()?, d.i32()?)),
                                false => None,
                            },
                        }),
                        false => None,
                    };
                    presses.push(LatePress {
                        code,
                        button,
                        wheel,
                        down: d.bool()?,
                        ago_ms: d.u32()?,
                    });
                }
                check_late(&presses)?;
                Msg::Late {
                    word,
                    first,
                    presses,
                }
            }
            t => return Err(ProtoError::UnknownTag(t)),
        };
        d.finish()?;
        Ok(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples() -> Vec<Msg> {
        vec![
            Msg::Hello {
                version: 1,
                screen_w: 2560,
                screen_h: 1440,
                name: "desk-\u{d55c}".into(),
                scale_pct: 150,
                monitors: vec![
                    Monitor {
                        x: 0,
                        y: 0,
                        w: 2560,
                        h: 1440,
                    },
                    Monitor {
                        x: 2560,
                        y: 360,
                        w: 1920,
                        h: 1080,
                    },
                ],
                app: "0.2.0".into(),
                helper: false,
            },
            Msg::Hello {
                version: crate::PROTOCOL_VERSION,
                screen_w: 1,
                screen_h: 1,
                name: String::new(),
                scale_pct: 100,
                monitors: Vec::new(),
                app: String::new(),
                helper: true,
            },
            Msg::Welcome {
                version: 1,
                session_id: 0x0102_0304_0506_0708,
                app: "0.2.1-dev".into(),
            },
            Msg::Enter { x: -5, y: 1439 },
            Msg::Leave,
            Msg::Key {
                code: 30,
                down: true,
            },
            Msg::Button {
                button: BUTTON_FORWARD,
                down: false,
            },
            Msg::Wheel {
                dx: -WHEEL_DELTA,
                dy: 2 * WHEEL_DELTA,
            },
            Msg::ClipOffer {
                seq: 7,
                formats: vec![
                    ("text/plain;charset=utf-8".into(), b"hello".to_vec()),
                    ("image/png".into(), vec![0x89, b'P', b'N', b'G']),
                    ("text/html".into(), Vec::new()),
                ],
            },
            Msg::ClipRequest {
                seq: 7,
                mime: "image/png".into(),
            },
            Msg::FileOffer {
                transfer_id: 9,
                drag: false,
                seq: 12,
                files: vec![("a.txt".into(), 3), ("b.bin".into(), u64::MAX)],
            },
            Msg::FileOffer {
                transfer_id: 10,
                drag: true,
                seq: 0,
                files: Vec::new(),
            },
            Msg::FileOfferMore {
                transfer_id: 9,
                drag: true,
                files: vec![("d/".into(), 0), ("d/\u{d55c}".into(), 5)],
            },
            Msg::FileMetas {
                transfer_id: 9,
                metas: vec![
                    FileMeta::default(),
                    FileMeta {
                        modified: Some((-1, 999_999_999)),
                        exec: Some(true),
                    },
                    FileMeta {
                        modified: Some((4_102_444_800, 1)),
                        exec: Some(false),
                    },
                ],
            },
            Msg::FileChunk {
                transfer_id: 9,
                index: 2,
                offset: 131072,
                data: vec![0xAB; FILE_CHUNK_MAX],
            },
            Msg::FileDone {
                transfer_id: 9,
                sha256: [0x5A; 32],
            },
            Msg::Ping { t_us: 123 },
            Msg::ClipPart {
                seq: 4,
                offset: 65536,
                total: 200_000,
                data: vec![0x3C; CLIP_PART_MAX],
            },
            Msg::ClipAck { len: 65536 },
            Msg::Pong { t_us: u64::MAX },
            Msg::Bye,
            Msg::DragFiles {
                transfer_id: 0xF00D,
                names: vec!["a.txt".into(), "\u{d3f4}\u{b354}".into(), String::new()],
            },
            Msg::DragFiles {
                transfer_id: u64::MAX,
                names: Vec::new(),
            },
            Msg::DragCancel { transfer_id: 7 },
            Msg::DragExits { exits: Vec::new() },
            Msg::DragExits {
                exits: vec![
                    DragExit {
                        monitor: 0,
                        side: 1,
                    },
                    DragExit {
                        monitor: 15,
                        side: 0,
                    },
                    DragExit {
                        monitor: DragExit::DESKTOP,
                        side: 3,
                    },
                ],
            },
            Msg::DragOver {
                side: 3,
                names: vec!["a.txt".into(), "\u{d3f4}\u{b354}/".into(), String::new()],
            },
            Msg::DragOver {
                side: 0,
                names: Vec::new(),
            },
            Msg::DragSend {
                transfer_id: u64::MAX,
            },
            Msg::ClipClear { seq: u32::MAX },
            Msg::FileClipChange { seq: 13 },
            Msg::DragLanded {
                transfer_id: 0xF00D,
                taken: true,
            },
            Msg::DragLanded {
                transfer_id: u64::MAX,
                taken: false,
            },
            Msg::Turn { mine: true },
            Msg::Turn { mine: false },
            Msg::ButtonAt {
                button: BUTTON_LEFT,
                down: true,
                count: 0,
                at: Spot {
                    x: -5,
                    y: 1439,
                    frac: (0, 0),
                },
                before: 0,
                trail: Vec::new(),
            },
            Msg::ButtonAt {
                button: BUTTON_LEFT,
                down: false,
                count: 127,
                at: Spot {
                    x: 7,
                    y: 8,
                    frac: (128, 0),
                },
                before: u64::from(u32::MAX) + 2,
                trail: vec![
                    Spot {
                        x: 3,
                        y: 9,
                        frac: (0, 64),
                    },
                    Spot {
                        x: 5,
                        y: 8,
                        frac: (0, 0),
                    },
                ],
            },
            Msg::Helper(HelperNote::Off),
            Msg::Helper(HelperNote::On),
            Msg::Helper(HelperNote::Here),
            Msg::Helper(HelperNote::Away),
            Msg::Helper(HelperNote::DragDone(u32::MAX)),
            Msg::Helper(HelperNote::Kept),
            Msg::Helper(HelperNote::HoldsKey {
                code: 0x0700E0,
                down: true,
            }),
            Msg::Helper(HelperNote::HoldsButton {
                button: 1,
                down: false,
            }),
            Msg::Helper(HelperNote::Hears),
            Msg::Helper(HelperNote::FilesIn(u64::MAX - 1)),
            Msg::Helper(HelperNote::Word {
                word: u64::MAX,
                sent: 3,
            }),
            Msg::Helper(HelperNote::AskFront(7)),
            Msg::Helper(HelperNote::Front {
                n: 7,
                own_ms: u32::MAX,
                only_ms: u32::MAX - 1,
            }),
            Msg::Helper(HelperNote::LetGo { code: 30 }),
            Msg::Helper(HelperNote::Proof {
                key: [7; 32],
                sig: [9; 64],
            }),
            Msg::Helper(HelperNote::Proven(false)),
            Msg::Helper(HelperNote::Own(true)),
            Msg::Helper(HelperNote::Leaves { forget: true }),
            Msg::Late {
                word: 5,
                first: u64::MAX,
                presses: vec![
                    LatePress {
                        code: 30,
                        button: None,
                        wheel: None,
                        down: true,
                        ago_ms: 512,
                    },
                    LatePress {
                        code: 0,
                        button: Some((BUTTON_LEFT, (-4, 1079))),
                        wheel: None,
                        down: false,
                        ago_ms: 0,
                    },
                    LatePress {
                        code: 0,
                        button: None,
                        wheel: Some(LateWheel {
                            dx: -15,
                            dy: 120,
                            at: Some((-4, 1079)),
                        }),
                        down: false,
                        ago_ms: 3,
                    },
                    LatePress {
                        code: 0,
                        button: None,
                        wheel: Some(LateWheel {
                            dx: 0,
                            dy: i32::MIN,
                            at: None,
                        }),
                        down: false,
                        ago_ms: 2,
                    },
                ],
            },
            Msg::Helper(HelperNote::Rate {
                hz: 1000,
                live: true,
            }),
        ]
    }

    #[test]
    fn every_message_round_trips() {
        let all = samples();
        let mut tags = std::collections::BTreeSet::new();
        for m in &all {
            let buf = m.encode().unwrap();
            tags.insert(buf[0]);
            assert_eq!(&Msg::decode(&buf).unwrap(), m);
        }
        assert_eq!(tags.len(), 31, "a sample of every variant");
    }

    #[test]
    fn known_encoding_is_big_endian() {
        let buf = Msg::Enter { x: 1, y: -2 }.encode().unwrap();
        assert_eq!(buf, [TAG_ENTER, 0, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFE]);
        let buf = Msg::Key {
            code: 0x0102,
            down: true,
        }
        .encode()
        .unwrap();
        assert_eq!(buf, [TAG_KEY, 0, 0, 1, 2, 1]);
    }

    #[test]
    fn a_hello_with_too_many_monitors_is_refused() {
        let hello = |n| Msg::Hello {
            version: 1,
            screen_w: 10,
            screen_h: 10,
            name: String::new(),
            scale_pct: 100,
            monitors: vec![Monitor::default(); n],
            app: String::new(),
            helper: false,
        };
        let ok = hello(MAX_MONITORS).encode().unwrap();
        assert_eq!(Msg::decode(&ok).unwrap(), hello(MAX_MONITORS));
        assert!(matches!(
            hello(MAX_MONITORS + 1).encode(),
            Err(ProtoError::TooLarge { .. })
        ));
        // Said by a peer that does not hold to the limit.
        let mut too_many = ok.clone();
        // Before the monitors, and the empty app version and the helper
        // flag after them.
        let at = too_many.len() - 1 - 4 - MAX_MONITORS * 16 - 4;
        too_many[at..at + 4].copy_from_slice(&(MAX_MONITORS as u32 + 1).to_be_bytes());
        too_many.extend_from_slice(&[0; 16]);
        assert!(matches!(
            Msg::decode(&too_many),
            Err(ProtoError::TooLarge { .. })
        ));
    }

    /// Bytes put into `buf` at random: changed, taken out, put in, doubled.
    fn spoil(buf: &mut Vec<u8>, below: &mut impl FnMut(usize) -> usize) {
        for _ in 0..=below(4) {
            let at = below(buf.len() + 1);
            match below(5) {
                0 => buf.truncate(at),
                1 => buf.insert(at, below(256) as u8),
                2 => buf.extend_from_within(at..),
                // A length or a count: at an edge as a rule.
                3 if at + 4 <= buf.len() => {
                    let n = [0, 1, 0x7fff_ffff, 0x8000_0000, u32::MAX, 300][below(6)];
                    buf[at..at + 4].copy_from_slice(&n.to_be_bytes());
                }
                _ => {
                    if let Some(b) = buf.get_mut(at) {
                        *b = below(256) as u8;
                    }
                }
            }
        }
    }

    /// Whatever the bytes are, reading them ends in an error or in a message
    /// that reads the same once written again.
    #[test]
    fn bytes_at_random_are_an_error_or_a_message() {
        let samples: Vec<Vec<u8>> = samples().iter().map(|m| m.encode().unwrap()).collect();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut read = 0;
        for _ in 0..100_000 {
            let mut buf = samples[below(samples.len())].clone();
            spoil(&mut buf, &mut below);
            if let Ok(m) = Msg::decode(&buf) {
                read += 1;
                let again = m.encode().and_then(|b| Msg::decode(&b));
                assert_eq!(again.ok(), Some(m), "{buf:?}");
            }
        }
        assert!(read > 1000, "only {read} were messages");
    }

    #[test]
    fn every_truncation_is_rejected() {
        for m in samples() {
            let buf = m.encode().unwrap();
            for cut in 0..buf.len() {
                assert!(
                    matches!(Msg::decode(&buf[..cut]), Err(ProtoError::Truncated)),
                    "{m:?} cut at {cut}"
                );
            }
        }
    }

    #[test]
    fn drag_messages_have_a_known_encoding() {
        let buf = Msg::DragFiles {
            transfer_id: 1,
            names: vec!["ab".into()],
        }
        .encode()
        .unwrap();
        assert_eq!(
            buf,
            [
                TAG_DRAG_FILES,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                1,
                0,
                0,
                0,
                1,
                0,
                0,
                0,
                2,
                b'a',
                b'b'
            ]
        );
        let buf = Msg::DragCancel { transfer_id: 2 }.encode().unwrap();
        assert_eq!(buf, [TAG_DRAG_CANCEL, 0, 0, 0, 0, 0, 0, 0, 2]);
        let buf = Msg::DragExits {
            exits: vec![
                DragExit {
                    monitor: 2,
                    side: 1,
                },
                DragExit {
                    monitor: DragExit::DESKTOP,
                    side: 3,
                },
            ],
        }
        .encode()
        .unwrap();
        assert_eq!(buf, [TAG_DRAG_EXITS, 0, 0, 0, 2, 0, 2, 1, 0xFF, 0xFF, 3]);
        let buf = Msg::DragOver {
            side: 2,
            names: vec!["ab".into()],
        }
        .encode()
        .unwrap();
        assert_eq!(buf, [TAG_DRAG_OVER, 2, 0, 0, 0, 1, 0, 0, 0, 2, b'a', b'b']);
        let buf = Msg::DragSend { transfer_id: 3 }.encode().unwrap();
        assert_eq!(buf, [TAG_DRAG_SEND, 0, 0, 0, 0, 0, 0, 0, 3]);
        let buf = Msg::DragLanded {
            transfer_id: 4,
            taken: true,
        }
        .encode()
        .unwrap();
        assert_eq!(buf, [TAG_DRAG_LANDED, 0, 0, 0, 0, 0, 0, 0, 4, 1]);
    }

    #[test]
    fn a_turn_is_its_tag_and_a_bool_and_a_hello_ends_with_the_helper_flag() {
        let at = |before, trail| Msg::ButtonAt {
            button: BUTTON_LEFT,
            down: true,
            count: 5,
            at: Spot {
                x: 2,
                y: 1,
                frac: (4, 5),
            },
            before,
            trail,
        };
        let mut placed = vec![TAG_BUTTON_AT, 1, 1, 0, 0, 0, 2, 0, 0, 0, 1, 4, 5];
        placed.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 9, 0, 0, 0, 1, 5 << 1 | 1]);
        assert_eq!(at(9, Vec::new()).encode().unwrap(), placed);
        // More positions than were numbered before it.
        let more = at(1, vec![Spot::default(); 2]).encode().unwrap();
        assert!(matches!(Msg::decode(&more), Err(ProtoError::BadTrail)));
        assert_eq!(Msg::Turn { mine: true }.encode().unwrap(), [TAG_TURN, 1]);
        assert_eq!(Msg::Turn { mine: false }.encode().unwrap(), [TAG_TURN, 0]);
        assert!(matches!(
            Msg::decode(&[TAG_TURN, 2]),
            Err(ProtoError::BadBool(2))
        ));
        assert!(Msg::decode(&[TAG_TURN]).is_err());
        assert!(Msg::decode(&[TAG_TURN, 1, 0]).is_err());
        assert_eq!(
            Msg::Helper(HelperNote::DragDone(7)).encode().unwrap(),
            [29, 4, 0, 0, 0, 7]
        );
        assert!(matches!(
            Msg::decode(&[29, 19]),
            Err(ProtoError::BadHelperNote(19))
        ));
        let hello = |helper| Msg::Hello {
            version: crate::PROTOCOL_VERSION,
            screen_w: 1,
            screen_h: 1,
            name: String::new(),
            scale_pct: 100,
            monitors: Vec::new(),
            app: String::new(),
            helper,
        };
        let buf = hello(true).encode().unwrap();
        assert_eq!(buf.last(), Some(&1));
        assert_eq!(hello(false).encode().unwrap().last(), Some(&0));
        // A Hello without the flag is cut short.
        assert!(Msg::decode(&buf[..buf.len() - 1]).is_err());
    }

    #[test]
    fn a_clipboard_change_on_the_file_channel_is_its_tag_and_seq() {
        let buf = Msg::FileClipChange { seq: 0x0102_0304 }.encode().unwrap();
        assert_eq!(buf, [TAG_FILE_CLIP_CHANGE, 1, 2, 3, 4]);
        assert_eq!(
            Msg::decode(&buf).unwrap(),
            Msg::FileClipChange { seq: 0x0102_0304 }
        );
        assert!(matches!(
            Msg::decode(&[TAG_FILE_CLIP_CHANGE, 0, 0, 0, 0, 0]),
            Err(ProtoError::TrailingBytes)
        ));
        assert!(Msg::decode(&[TAG_FILE_CLIP_CHANGE]).is_err());
    }

    #[test]
    fn a_time_no_file_has_is_left_out_of_the_metas_and_no_error() {
        let meta = |secs: i64, nanos: u32| {
            let mut b = vec![TAG_FILE_METAS, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1];
            // A bit not known yet is let be.
            b.push(0x80 | META_TIME | META_EXEC_KNOWN | META_EXEC);
            b.extend_from_slice(&secs.to_be_bytes());
            b.extend_from_slice(&nanos.to_be_bytes());
            match Msg::decode(&b).unwrap() {
                Msg::FileMetas { metas, .. } => metas[0],
                m => panic!("{m:?}"),
            }
        };
        for (secs, nanos) in [
            (i64::MIN, 0),
            (i64::MAX, 999_999_999),
            (-9_223_372_037, 0),
            (9_223_372_036, 0),
            (0, 1_000_000_000),
            (0, u32::MAX),
        ] {
            let m = meta(secs, nanos);
            assert_eq!((m.modified, m.exec), (None, Some(true)), "{secs} {nanos}");
        }
        for (secs, nanos) in [
            (0, 0),
            (-9_223_372_035, 0),
            (9_223_372_035, 999_999_999),
            (-1, 5),
        ] {
            assert_eq!(meta(secs, nanos).modified, Some((secs, nanos)));
        }
        // More entries said than there are.
        let b = [TAG_FILE_METAS, 0, 0, 0, 0, 0, 0, 0, 1, 255, 255, 255, 255];
        assert!(matches!(Msg::decode(&b), Err(ProtoError::Truncated)));
    }

    #[test]
    fn a_file_offer_says_whether_it_is_a_drags_and_its_seq() {
        let buf = Msg::FileOffer {
            transfer_id: 1,
            drag: true,
            seq: 0x0A0B_0C0D,
            files: vec![("ab".into(), 2)],
        }
        .encode()
        .unwrap();
        let mut want = vec![TAG_FILE_OFFER, 0, 0, 0, 0, 0, 0, 0, 1, 1];
        want.extend_from_slice(&[0x0A, 0x0B, 0x0C, 0x0D]);
        want.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 2, b'a', b'b']);
        want.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 2]);
        assert_eq!(buf, want);
        let buf = Msg::FileOfferMore {
            transfer_id: 1,
            drag: false,
            files: Vec::new(),
        }
        .encode()
        .unwrap();
        assert_eq!(
            buf,
            [TAG_FILE_OFFER_MORE, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0]
        );
        for tag in [TAG_FILE_OFFER, TAG_FILE_OFFER_MORE] {
            assert!(matches!(
                Msg::decode(&[tag, 0, 0, 0, 0, 0, 0, 0, 1, 2, 0, 0, 0, 0]),
                Err(ProtoError::BadBool(2))
            ));
        }
    }

    #[test]
    fn an_empty_drag_over_says_the_drag_left() {
        let left = Msg::DragOver {
            side: 1,
            names: Vec::new(),
        };
        let buf = left.encode().unwrap();
        assert_eq!(buf, [TAG_DRAG_OVER, 1, 0, 0, 0, 0]);
        assert_eq!(Msg::decode(&buf).unwrap(), left);
    }

    #[test]
    fn a_side_past_the_bottom_is_rejected() {
        for side in 0..4 {
            let m = Msg::DragOver {
                side,
                names: vec!["a".into()],
            };
            assert_eq!(Msg::decode(&m.encode().unwrap()).unwrap(), m);
        }
        for side in [4, 5, 0x80, u8::MAX] {
            assert!(matches!(
                Msg::DragOver {
                    side,
                    names: Vec::new(),
                }
                .encode(),
                Err(ProtoError::BadSide(s)) if s == side
            ));
            assert!(matches!(
                Msg::decode(&[TAG_DRAG_OVER, side, 0, 0, 0, 0]),
                Err(ProtoError::BadSide(s)) if s == side
            ));
        }
    }

    /// `DragExits` with the one exit `(monitor, side)`, encoded by hand.
    fn one_exit(monitor: u16, side: u8) -> Vec<u8> {
        let [hi, lo] = monitor.to_be_bytes();
        vec![TAG_DRAG_EXITS, 0, 0, 0, 1, hi, lo, side]
    }

    #[test]
    fn an_exit_past_the_bottom_side_or_the_last_monitor_is_rejected() {
        let exits = |monitor, side| Msg::DragExits {
            exits: vec![DragExit { monitor, side }],
        };
        for side in 0..4 {
            for monitor in [0, 15, DragExit::DESKTOP] {
                let m = exits(monitor, side);
                assert_eq!(Msg::decode(&m.encode().unwrap()).unwrap(), m);
            }
        }
        for side in [4, 0x80, u8::MAX] {
            assert!(matches!(
                exits(0, side).encode(),
                Err(ProtoError::BadSide(s)) if s == side
            ));
            assert!(matches!(
                Msg::decode(&one_exit(0, side)),
                Err(ProtoError::BadSide(s)) if s == side
            ));
        }
        for monitor in [16, 0x100, DragExit::DESKTOP - 1] {
            assert!(matches!(
                exits(monitor, 0).encode(),
                Err(ProtoError::BadMonitor(m)) if m == monitor
            ));
            assert!(matches!(
                Msg::decode(&one_exit(monitor, 0)),
                Err(ProtoError::BadMonitor(m)) if m == monitor
            ));
        }
        assert!(Msg::decode(&one_exit(0, 0)[..7]).is_err(), "cut short");
    }

    #[test]
    fn exits_past_four_a_monitor_are_rejected() {
        let all: Vec<DragExit> = (0..MAX_MONITORS as u16)
            .flat_map(|monitor| (0..4).map(move |side| DragExit { monitor, side }))
            .collect();
        assert_eq!(all.len(), MAX_DRAG_EXITS);
        let m = Msg::DragExits { exits: all.clone() };
        let buf = m.encode().unwrap();
        assert_eq!(Msg::decode(&buf).unwrap(), m);

        let mut over = all;
        over.push(DragExit {
            monitor: DragExit::DESKTOP,
            side: 0,
        });
        assert!(matches!(
            Msg::DragExits { exits: over }.encode(),
            Err(ProtoError::TooLarge { len: 65, max: 64 })
        ));
        // The count is checked before any exit is read.
        let mut buf = vec![TAG_DRAG_EXITS];
        buf.extend_from_slice(&(MAX_DRAG_EXITS as u32 + 1).to_be_bytes());
        assert!(matches!(
            Msg::decode(&buf),
            Err(ProtoError::TooLarge { len: 65, max: 64 })
        ));
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut buf = Msg::Leave.encode().unwrap();
        buf.push(0);
        assert!(matches!(Msg::decode(&buf), Err(ProtoError::TrailingBytes)));
    }

    #[test]
    fn bad_tag_bool_and_utf8_are_rejected() {
        assert!(matches!(Msg::decode(&[0]), Err(ProtoError::UnknownTag(0))));
        assert!(matches!(
            Msg::decode(&[TAG_KEY, 0, 0, 0, 1, 2]),
            Err(ProtoError::BadBool(2))
        ));
        let mut buf = vec![TAG_CLIP_REQUEST, 0, 0, 0, 1, 0, 0, 0, 1, 0xFF];
        assert!(matches!(Msg::decode(&buf), Err(ProtoError::BadUtf8)));
        buf.truncate(1);
        assert!(matches!(Msg::decode(&buf), Err(ProtoError::Truncated)));
    }

    #[test]
    fn huge_lengths_and_counts_are_rejected_without_allocating() {
        let mut buf = vec![TAG_CLIP_OFFER, 0, 0, 0, 1];
        buf.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(matches!(Msg::decode(&buf), Err(ProtoError::Truncated)));

        let mut buf = vec![TAG_CLIP_REQUEST, 0, 0, 0, 1];
        buf.extend_from_slice(&u32::MAX.to_be_bytes());
        buf.extend_from_slice(b"abc");
        assert!(matches!(Msg::decode(&buf), Err(ProtoError::Truncated)));
    }

    #[test]
    fn oversized_chunk_and_message_are_rejected() {
        let chunk = Msg::FileChunk {
            transfer_id: 1,
            index: 0,
            offset: 0,
            data: vec![0; FILE_CHUNK_MAX + 1],
        };
        assert!(matches!(
            chunk.encode(),
            Err(ProtoError::TooLarge {
                max: FILE_CHUNK_MAX,
                ..
            })
        ));

        let mut e = Enc::new(TAG_FILE_CHUNK);
        e.u64(1);
        e.u32(0);
        e.u64(0);
        e.bytes(&vec![0; FILE_CHUNK_MAX + 1]).unwrap();
        assert!(matches!(
            Msg::decode(&e.0),
            Err(ProtoError::TooLarge {
                max: FILE_CHUNK_MAX,
                ..
            })
        ));

        let part = Msg::ClipPart {
            seq: 1,
            offset: 0,
            total: u32::MAX,
            data: vec![0; CLIP_PART_MAX + 1],
        };
        assert!(matches!(
            part.encode(),
            Err(ProtoError::TooLarge {
                max: CLIP_PART_MAX,
                ..
            })
        ));
        let mut e = Enc::new(TAG_CLIP_PART);
        e.u32(1);
        e.u32(0);
        e.u32(u32::MAX);
        e.bytes(&vec![0; CLIP_PART_MAX + 1]).unwrap();
        assert!(matches!(
            Msg::decode(&e.0),
            Err(ProtoError::TooLarge {
                max: CLIP_PART_MAX,
                ..
            })
        ));

        let big = Msg::ClipOffer {
            seq: 1,
            formats: vec![("x".into(), vec![0; MAX_FRAME_LEN])],
        };
        assert!(matches!(
            big.encode(),
            Err(ProtoError::TooLarge {
                max: MAX_FRAME_LEN,
                ..
            })
        ));
        assert!(matches!(
            Msg::decode(&vec![TAG_BYE; MAX_FRAME_LEN + 1]),
            Err(ProtoError::TooLarge {
                max: MAX_FRAME_LEN,
                ..
            })
        ));
    }
}
