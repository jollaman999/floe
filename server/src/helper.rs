//! The messages between a Windows server and its input helper.
//!
//! While a window of a process above the user's integrity level (an
//! elevated program such as Task Manager) is in front, Windows calls
//! neither the server's hooks nor Raw Input, and its `SetCursorPos` fails:
//! the cursor stops at a client's border. The helper (`floe agent`, run as
//! SYSTEM in the session at the console by the `Floe` service) is not kept
//! from them. It keeps a hidden window of the class [`AGENT_CLASS`] and
//! tells the server that says [`HELLO`] whether such a window is in front
//! ([`RAISED`]). Then the server puts the cursor where it holds it through
//! the helper ([`WARP`]), and while the cursor is on a client asks the
//! helper to hand it the input ([`RELAY`]): the helper hooks the mouse and
//! keyboard and sends each event to the server's window ([`MOUSE`],
//! [`KEY`]), which answers whether to swallow it and where to put the
//! cursor ([`Answer`]). While the cursor is on the server the helper reads
//! nothing, but for the modifier keys and the keys of the combinations set
//! to cross with or for the next screen, when there are any ([`COMBOS`]),
//! and the mouse while the keys to cross with are held ([`Relay::Mouse`]).
//! It sees the mouse move there too, for one thing: where it gets to the
//! edge of a monitor, which it tells the server ([`EDGE`]), and nothing else.
//! It reads nothing on another desktop than the user's (the UAC prompt,
//! the lock and logon screens), where the server's own input reaches
//! Windows as it is.
//!
//! The windows are each side's own, so the numbers are in the `WM_APP`
//! range. They fit the 64-bit `WPARAM`, `LPARAM` and `LRESULT` of the one
//! Windows target.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::edge::{self, Rect};

/// The class of the helper's hidden window.
pub const AGENT_CLASS: &str = "FloeServerHelper";

const WM_APP: u32 = 0x8000;
/// Server to helper (posted): wparam the server's window. The helper
/// answers with [`RAISED`], and takes the window as the server's only when
/// its process is in the session at the console and runs the helper's own
/// program ([`same_program`]).
pub const HELLO: u32 = WM_APP + 0x40;
/// Server to helper (posted): wparam the server's token ([`RAISED`]),
/// lparam a [`Relay`]. Asked again each second while
/// wanted ([`relay_post`]): the helper stops by itself when the server does
/// not answer ([`UNANSWERED_MAX`]) or its hooks cannot be put in.
pub const RELAY: u32 = WM_APP + 0x41;
/// Server to helper (posted): wparam the server's token ([`RAISED`]),
/// lparam the place ([`pack_xy`]) to put the cursor. Followed only while
/// a window above the user's integrity level is in front ([`warps`]).
pub const WARP: u32 = WM_APP + 0x42;
/// Helper to server (posted): wparam 1 while a window above the user's
/// integrity level is in front of the user's desktop, else 0; lparam the
/// server's token, a random number the helper gave the window it took as
/// the server's, which [`RELAY`] and [`WARP`] carry ([`from_server`]).
/// Another program of the user can post them with the server's window
/// as well, but not with its token.
pub const RAISED: u32 = WM_APP + 0x43;
/// Helper to server (sent): a hooked mouse event, wparam [`pack_mouse`],
/// lparam its place ([`pack_xy`]); the result is an [`Answer`].
pub const MOUSE: u32 = WM_APP + 0x44;
/// Helper to server (sent): a hooked key, wparam [`pack_key`], lparam
/// [`pack_key_flags`]; the result is an [`Answer`].
pub const KEY: u32 = WM_APP + 0x45;
/// Helper to itself: stop handing on the input.
pub const RELAY_OFF: u32 = WM_APP + 0x46;

/// Server to helper (posted): wparam the server's token ([`RAISED`]),
/// lparam how the cursor crosses (`crossing::pack`), whose keys the helper
/// hands on ([`KEY`]) while the cursor is on the server too; 0 for none.
/// Asked again as [`RELAY`] is.
pub const COMBOS: u32 = WM_APP + 0x47;

/// Helper to server (posted): while a window above the user's integrity
/// level is in front and the server asks for no input, the cursor got to the
/// edge of a monitor. wparam the server's token ([`RAISED`]), lparam the place
/// there ([`pack_xy`], see [`Touch`]). Nothing waits for it: a server that
/// does not know it, or misses one, sees the cursor there at its own next look
/// ([`polls`]).
pub const EDGE: u32 = WM_APP + 0x48;

/// How long the helper waits for the server's answer to an event.
pub const ANSWER_WAIT: Duration = Duration::from_millis(100);
/// Unanswered events in a row after which the helper stops handing them on.
pub const UNANSWERED_MAX: u32 = 10;

/// In `dwExtraInfo` of the input Floe puts in with `SendInput` ("Floe" in
/// ASCII). The hooks pass it on untouched: it is not the user's, and the
/// engine must not see it.
pub const INJECTED: usize = 0x466C_6F65;
/// In `dwExtraInfo` of the buttons the server sink puts in: passed on like
/// [`INJECTED`], but its button-ups land wherever the cursor is, not only
/// on the veil.
pub const INJECTED_SINK: usize = 0x466C_6F66;

/// Whether `extra` (`dwExtraInfo`) marks input Floe put in.
pub fn ours(extra: usize) -> bool {
    extra == INJECTED || extra == INJECTED_SINK
}

/// A place as an `LPARAM`: x in the low half, y in the high.
pub fn pack_xy(x: i32, y: i32) -> isize {
    (u64::from(x as u32) | (u64::from(y as u32) << 32)) as isize
}

/// The place [`pack_xy`] made.
pub fn unpack_xy(l: isize) -> (i32, i32) {
    let l = l as u64;
    (l as u32 as i32, (l >> 32) as u32 as i32)
}

/// A mouse hook's message and `mouseData` as a `WPARAM`.
pub fn pack_mouse(msg: u32, data: u32) -> usize {
    (u64::from(msg) | (u64::from(data) << 32)) as usize
}

/// The message and `mouseData` [`pack_mouse`] made.
pub fn unpack_mouse(w: usize) -> (u32, u32) {
    let w = w as u64;
    (w as u32, (w >> 32) as u32)
}

/// A key's virtual key and scan code as a `WPARAM`.
pub fn pack_key(vk: u32, scan: u32) -> usize {
    (u64::from(vk) | (u64::from(scan) << 32)) as usize
}

/// The virtual key and scan code [`pack_key`] made.
pub fn unpack_key(w: usize) -> (u32, u32) {
    unpack_mouse(w)
}

/// A key's hook flags and time as an `LPARAM`.
pub fn pack_key_flags(flags: u32, time: u32) -> isize {
    pack_xy(flags as i32, time as i32)
}

/// The flags and time [`pack_key_flags`] made.
pub fn unpack_key_flags(l: isize) -> (u32, u32) {
    let (f, t) = unpack_xy(l);
    (f as u32, t as u32)
}

/// The server's answer to an event the helper handed on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Answer {
    /// The event goes no further.
    pub swallow: bool,
    /// Where to put the cursor before the hook returns.
    pub warp: Option<(i32, i32)>,
}

/// The bits of a coordinate in an answer, signed.
const COORD_BITS: u32 = 24;
const COORD_MAX: i32 = (1 << (COORD_BITS - 1)) - 1;
const COORD_MIN: i32 = -(1 << (COORD_BITS - 1));

impl Answer {
    /// As the `LRESULT` of the event's message: bit 0 swallow, bit 1 a
    /// place follows, x and y as 24-bit numbers from bit 16 and bit 40. A
    /// place past what that holds is none.
    pub fn to_lresult(self) -> isize {
        let mut r = u64::from(self.swallow);
        if let Some((x, y)) = self.warp
            && (COORD_MIN..=COORD_MAX).contains(&x)
            && (COORD_MIN..=COORD_MAX).contains(&y)
        {
            let mask = (1u64 << COORD_BITS) - 1;
            r |= 2 | ((x as u64 & mask) << 16) | ((y as u64 & mask) << 40);
        }
        r as isize
    }

    /// The answer [`Answer::to_lresult`] made.
    pub fn from_lresult(r: isize) -> Answer {
        let r = r as u64;
        let coord = |at: u32| (((r >> at) as i64) << (64 - COORD_BITS) >> (64 - COORD_BITS)) as i32;
        Answer {
            swallow: r & 1 != 0,
            warp: (r & 2 != 0).then(|| (coord(16), coord(40))),
        }
    }
}

/// What of the input the helper is to hand on, the lparam of [`RELAY`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Relay {
    #[default]
    Nothing = 0,
    All = 1,
    /// The mouse alone. A push against a client's border does not move the
    /// cursor there already, so [`polls`] does not see it.
    Mouse = 2,
}

impl Relay {
    pub fn from_lparam(l: isize) -> Relay {
        match l {
            0 => Relay::Nothing,
            2 => Relay::Mouse,
            _ => Relay::All,
        }
    }
}

/// What the server wants the helper to hand it of the input when the helper
/// is there and a window above the user's integrity level is in front: all
/// of it while the cursor is on a client, and on the server the mouse while
/// the keys set to cross with are `held`, else nothing.
pub fn relay_wanted(
    linked: bool,
    raised: bool,
    remote: bool,
    held: impl FnOnce() -> bool,
) -> Relay {
    match linked && raised {
        true if remote => Relay::All,
        true if held() => Relay::Mouse,
        _ => Relay::Nothing,
    }
}

/// What the server posts to the helper as [`RELAY`], if anything: a change
/// of `wanted` ([`relay_wanted`]) from what it last asked (`asked`), and at
/// the server's timer (`again`) what is wanted once more, as the helper may
/// have stopped by itself.
pub fn relay_post(wanted: Relay, asked: Relay, again: bool) -> Option<Relay> {
    (wanted != asked || (wanted != Relay::Nothing && again)).then_some(wanted)
}

/// Why the helper stopped handing on the input by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The server did not answer ([`UNANSWERED_MAX`]).
    Unanswered = 0,
    /// The hooks could not be put in.
    Unhooked = 1,
}

/// How long the helper has to go without stopping by itself for its stops to
/// be over.
const STOPS_OVER: Duration = Duration::from_secs(10);

/// The helper's stops by itself, for the log: the server asks again each
/// second, so they may follow one another, and are told of once until they
/// are over.
#[derive(Debug, Default)]
pub struct Stops {
    last: Option<Instant>,
    told: [bool; 2],
}

impl Stops {
    /// The helper stopped for `why` at `now`. Returns whether to tell the
    /// log.
    pub fn stopped(&mut self, why: Stop, now: Instant) -> bool {
        self.last = Some(now);
        !std::mem::replace(&mut self.told[why as usize], true)
    }

    /// Stops may still follow one another: starting and stopping is not told.
    pub fn going_on(&self) -> bool {
        self.last.is_some()
    }

    /// Whether the stops are over at `now`, once.
    pub fn over(&mut self, now: Instant) -> bool {
        let over = self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) >= STOPS_OVER);
        if over {
            *self = Stops::default();
        }
        over
    }
}

/// Whether the server looks for the cursor at a client's border itself:
/// with a window above the user's integrity level in front, its hook does
/// not see the cursor get there.
pub fn polls(linked: bool, raised: bool, remote: bool) -> bool {
    linked && raised && !remote
}

/// How long after another window came in front the server goes by what it
/// sees itself, ahead of the helper's word ([`RAISED`]): on a computer whose
/// processors are all busy that came 1.1 s late.
const AHEAD_FOR: Duration = Duration::from_secs(3);

/// Whether a window above the user's integrity level may be in front that the
/// helper has not told of yet: from when another window came in front, until
/// the server's own hook sees the mouse, which it does not behind such a
/// window, or [`AHEAD_FOR`] is over. Whose window it is nobody asks: that may
/// take long, and the server's thread has every move of the mouse wait.
#[derive(Debug, Default)]
pub struct Ahead(Option<Instant>);

impl Ahead {
    /// Another window came in front, or the cursor got to a client unseen by
    /// the hook.
    pub fn begin(&mut self, now: Instant) {
        self.0 = Some(now);
    }

    /// The server's hook saw the mouse.
    pub fn hooked(&mut self) {
        self.0 = None;
    }

    pub fn lasts(&self, now: Instant) -> bool {
        self.0
            .is_some_and(|since| now.saturating_duration_since(since) < AHEAD_FOR)
    }
}

/// The server's looks for the cursor ([`polls`]), which tell a cursor the user
/// moved from one a program put somewhere: `SetCursorPos` leaves the time of
/// the last input as it is. All times are milliseconds of Windows' clock.
#[derive(Debug, Default)]
pub struct Looks {
    /// Where the last look saw the cursor.
    last: Option<(i32, i32)>,
    /// When that look was.
    looked: u32,
    /// The time of the last input then.
    input: Option<u32>,
}

impl Looks {
    /// The looks go on from `now`, with the last input of `input` and the
    /// cursor known to be at `at`, or anywhere.
    pub fn begin(&mut self, at: Option<(i32, i32)>, now: u32, input: Option<u32>) {
        *self = Looks {
            last: at,
            looked: now,
            input,
        };
    }

    /// A look, begun at `now`, sees the cursor at `at`, the last input being
    /// of `input`, if Windows told, and the last key the hook saw of `key`.
    /// Whether the user moved the cursor there since the look before.
    pub fn see(&mut self, at: (i32, i32), now: u32, input: Option<u32>, key: Option<u32>) -> bool {
        // The clock stands for up to 16 ms: input of the same time as the look
        // before may have come after it. Dated before that look, it is new
        // when it was not known then: the date is of when its hooks began.
        let new =
            input.is_none_or(|t| t.wrapping_sub(self.looked) as i32 >= 0) || input != self.input;
        let moved = self.last != Some(at);
        self.begin(Some(at), now, input);
        moved && new && (input.is_none() || input != key)
    }
}

/// Whether the helper looks for the cursor at the edges of the monitors
/// ([`EDGE`]): while the server, once there is one, asks for nothing
/// (`wants`), which it does with the cursor on a client or the keys to cross
/// with held, and gets the moves anyway.
pub fn watches_edges(server: bool, raised: bool, wants: Relay) -> bool {
    server && raised && wants == Relay::Nothing
}

/// Whether `(x, y)` is on an edge of the monitor `area`.
pub fn at_edge((x, y): (i32, i32), area: Rect) -> bool {
    use crate::Side::*;
    [Left, Right, Top, Bottom]
        .into_iter()
        .any(|side| edge::at_edge(side, x, y, area))
}

/// The place at an edge the server was told of last ([`EDGE`]).
#[derive(Debug, Default)]
pub struct Touch(Option<(i32, i32)>);

impl Touch {
    /// The mouse moves to `pt`, past the edge perhaps, on the monitor `area`
    /// or nearest to it: the place there to tell the server of, if any. Once,
    /// however long the mouse pushes against it.
    pub fn moved(&mut self, pt: (i32, i32), area: Rect) -> Option<(i32, i32)> {
        let at = Some(area.clamp(pt.0, pt.1)).filter(|&at| at_edge(at, area));
        let new = at != self.0;
        self.0 = at;
        at.filter(|_| new)
    }
}

/// Whether an [`EDGE`] sent at `sent` is from before the cursor came back to
/// the server at `back`, both in the milliseconds of Windows' clock: it may
/// have waited behind the very moves that took the cursor over and back, and
/// would take it over once more. One of the same millisecond counts as such.
pub fn before_back(sent: u32, back: Option<u32>) -> bool {
    // Long after, the clock of 49 days may be past half its way round.
    const LONG: i32 = 10_000;
    back.is_some_and(|back| (-LONG..=0).contains(&(sent.wrapping_sub(back) as i32)))
}

/// Where the first move after the cursor went over at `at`, as an [`EDGE`]
/// told, is measured from: `now`, where the cursor is, once it got to an edge
/// (`there`). Else Windows has yet to put it at `at`, the helper having told
/// of the move before it is made.
pub fn measured_from(at: (i32, i32), now: Option<(i32, i32)>, there: bool) -> (i32, i32) {
    now.filter(|_| there).unwrap_or(at)
}

/// An event the helper handed on, as both hooks see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Mouse { msg: u32, data: u32, x: i32, y: i32 },
    Key { vk: u32, flags: u32, time: u32 },
}

/// How long an event handed on and let through is remembered.
const PASSED_FOR: Duration = Duration::from_millis(100);

/// The events the helper handed on and the server let through, which the
/// server's own hook may see next (the window above its integrity level
/// left the front meanwhile): it skips them once.
#[derive(Debug, Default)]
pub struct Passed(VecDeque<(Instant, Event)>);

impl Passed {
    /// Notes `ev`, let through at `now`.
    pub fn note(&mut self, ev: Event, now: Instant) {
        self.forget_before(now);
        if self.0.len() >= 64 {
            self.0.pop_front();
        }
        self.0.push_back((now, ev));
    }

    /// Whether `ev`, seen by the server's own hook at `now`, was handed on
    /// already; forgotten then.
    pub fn take(&mut self, ev: Event, now: Instant) -> bool {
        if self.0.is_empty() {
            return false;
        }
        self.forget_before(now);
        match self.0.iter().position(|(_, e)| *e == ev) {
            Some(i) => {
                self.0.remove(i);
                true
            }
            None => false,
        }
    }

    fn forget_before(&mut self, now: Instant) {
        while self
            .0
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > PASSED_FOR)
        {
            self.0.pop_front();
        }
    }
}

/// Whether a [`RELAY`] or [`WARP`] carrying `said` comes from the server
/// the helper took, whose token is `token` (0 while there is none).
pub fn from_server(token: usize, said: usize) -> bool {
    token != 0 && said == token
}

/// Whether the helper puts the cursor where a [`WARP`] carrying `said`
/// asks: from its server ([`from_server`]), while a window above the
/// user's integrity level is in front (`raised`), where the server's own
/// `SetCursorPos` fails.
pub fn warps(token: usize, said: usize, raised: bool) -> bool {
    from_server(token, said) && raised
}

/// Most windows and processes [`Refused`] keeps.
const REFUSED_KEPT: usize = 64;

/// The windows whose hello the helper refused, and the processes whose
/// refusal it told the log of, each up to [`REFUSED_KEPT`], the oldest
/// forgotten first.
#[derive(Debug, Default)]
pub struct Refused {
    windows: VecDeque<usize>,
    told: VecDeque<u32>,
}

impl Refused {
    /// Whether the hello of `window` was refused before: dropped, not
    /// looked at again.
    pub fn knows(&self, window: usize) -> bool {
        self.windows.contains(&window)
    }

    /// Notes the hello of `window`, of process `pid`, refused. Returns
    /// whether to tell the log: once for each process.
    pub fn note(&mut self, window: usize, pid: u32) -> bool {
        keep(&mut self.windows, window);
        if self.told.contains(&pid) {
            return false;
        }
        keep(&mut self.told, pid);
        true
    }
}

/// Adds `v` to `kept` unless it is there, forgetting the oldest past
/// [`REFUSED_KEPT`].
fn keep<T: PartialEq>(kept: &mut VecDeque<T>, v: T) {
    if kept.contains(&v) {
        return;
    }
    if kept.len() >= REFUSED_KEPT {
        kept.pop_front();
    }
    kept.push_back(v);
}

/// Whether the helper may open the program at `path`, which another process
/// picked: it is on a disk of this computer. Opened over the network, as
/// SYSTEM, it would sign in to a computer the other process chose, and wait
/// for it. Told from the path and from what its drive letter stands for
/// (`device_of`, as `QueryDosDeviceW` gives it), with nothing opened. Why
/// not, if not.
pub fn may_open(
    path: &std::path::Path,
    device_of: impl FnOnce(char) -> Option<String>,
) -> Result<(), String> {
    let text = path.to_string_lossy();
    let &[letter, b':', b'\\', ..] = text.as_bytes() else {
        return Err(format!("{text} is not on a drive of this computer"));
    };
    if !letter.is_ascii_alphabetic() {
        return Err(format!("{text} is not on a drive of this computer"));
    }
    let letter = char::from(letter);
    match device_of(letter) {
        Some(d) if on_disk(&d) => Ok(()),
        Some(d) => Err(format!("{text}: drive {letter}: is {d}, not a local disk")),
        None => Err(format!("{text}: no drive {letter}: here")),
    }
}

/// Whether `device`, what a drive letter stands for, is a volume of a local
/// disk (`\Device\HarddiskVolume3`). A network drive is
/// `\Device\LanmanRedirector\...`, a folder put on a letter with `subst`
/// `\??\...`, which may be on the network as well.
fn on_disk(device: &str) -> bool {
    device
        .strip_prefix(r"\Device\HarddiskVolume")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether the programs at `a` and `b` are the same, byte for byte.
pub fn same_program(a: &std::path::Path, b: &std::path::Path) -> std::io::Result<bool> {
    use std::io::Read;
    let (mut a, mut b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut x, mut y) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = a.read(&mut x)?;
        if n == 0 {
            // As long as `a`: `b` has no more either, unless it grew.
            return Ok(b.read(&mut y[..1])? == 0);
        }
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_and_events_read_back_as_packed() {
        for (x, y) in [(0, 0), (1279, 799), (-1920, -5), (i32::MAX, i32::MIN)] {
            assert_eq!(unpack_xy(pack_xy(x, y)), (x, y));
        }
        assert_eq!(
            unpack_mouse(pack_mouse(0x020A, 0xFF88_0000)),
            (0x020A, 0xFF88_0000)
        );
        assert_eq!(unpack_key(pack_key(0x41, 0x1E)), (0x41, 0x1E));
        assert_eq!(
            unpack_key_flags(pack_key_flags(0x81, 0xFFFF_FFF0)),
            (0x81, 0xFFFF_FFF0)
        );
    }

    #[test]
    fn an_answer_reads_back_as_given() {
        let cases = [
            Answer::default(),
            Answer {
                swallow: true,
                warp: None,
            },
            Answer {
                swallow: true,
                warp: Some((640, 400)),
            },
            Answer {
                swallow: false,
                warp: Some((-3840, -1)),
            },
            Answer {
                swallow: true,
                warp: Some((COORD_MAX, COORD_MIN)),
            },
        ];
        for a in cases {
            assert_eq!(Answer::from_lresult(a.to_lresult()), a, "{a:?}");
        }
        // Past 24 bits: no place, rather than a wrong one.
        let far = Answer {
            swallow: true,
            warp: Some((COORD_MAX + 1, 0)),
        };
        assert_eq!(
            Answer::from_lresult(far.to_lresult()),
            Answer {
                swallow: true,
                warp: None
            }
        );
        assert_eq!(Answer::from_lresult(0), Answer::default());
    }

    #[test]
    fn the_input_is_handed_on_while_the_cursor_is_on_a_client_or_the_keys_to_cross_are_held() {
        for held in [false, true] {
            let wanted = |l, r, remote| relay_wanted(l, r, remote, || held);
            assert_eq!(wanted(true, true, true), Relay::All);
            assert_eq!(wanted(true, false, true), Relay::Nothing, "nothing raised");
            assert_eq!(wanted(false, true, true), Relay::Nothing, "no helper");
            assert_eq!(wanted(true, false, false), Relay::Nothing);
        }
        let on_server = |held| relay_wanted(true, true, false, || held);
        assert_eq!(on_server(false), Relay::Nothing);
        assert_eq!(on_server(true), Relay::Mouse);
        for r in [Relay::Nothing, Relay::All, Relay::Mouse] {
            assert_eq!(Relay::from_lparam(r as isize), r);
        }
        assert!(polls(true, true, false));
        assert!(!polls(true, true, true));
        assert!(!polls(true, false, false));
        assert!(!polls(false, true, false));
        for linked in [false, true] {
            for raised in [false, true] {
                for remote in [false, true] {
                    let all = relay_wanted(linked, raised, remote, || false) == Relay::All;
                    assert!(
                        !(all && polls(linked, raised, remote)),
                        "{linked} {raised} {remote}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_server_goes_ahead_of_the_helper_until_its_hook_sees_the_mouse() {
        let now = Instant::now();
        let mut ahead = Ahead::default();
        assert!(!ahead.lasts(now), "no window came in front");
        ahead.begin(now);
        assert!(ahead.lasts(now));
        assert!(ahead.lasts(now + Duration::from_millis(1500)));
        assert!(!ahead.lasts(now + AHEAD_FOR), "the helper's word alone");
        ahead.begin(now + AHEAD_FOR);
        assert!(ahead.lasts(now + AHEAD_FOR), "the next window");
        ahead.hooked();
        assert!(
            !ahead.lasts(now + AHEAD_FOR),
            "nothing keeps the mouse away"
        );
    }

    #[test]
    fn only_a_cursor_the_user_moved_is_news_to_a_look() {
        const IN: (i32, i32) = (1700, 300);
        const BORDER: (i32, i32) = (1919, 300);
        // Also as the clock starts over.
        for t in [50_000, u32::MAX - 20] {
            let at = |ms: u32| Some(t.wrapping_add(ms));
            let look =
                |l: &mut Looks, to, ms: u32, input, key| l.see(to, t.wrapping_add(ms), input, key);
            // The last input was one 500 ms ago.
            let long_ago = Some(t.wrapping_sub(500));
            let looks = || {
                let mut l = Looks::default();
                l.begin(Some(IN), t, long_ago);
                l
            };
            let mut l = looks();
            assert!(!look(&mut l, IN, 16, at(10), None), "it stays");
            assert!(look(&mut l, BORDER, 32, at(20), None), "the mouse");
            assert!(!look(&mut l, BORDER, 48, at(40), None), "it rests");
            assert!(look(&mut l, IN, 64, at(50), None), "and back");

            let mut l = looks();
            assert!(!look(&mut l, BORDER, 16, long_ago, None), "a program");
            assert!(!look(&mut l, BORDER, 32, at(20), None), "it rests");
            assert!(look(&mut l, IN, 48, at(40), None), "the mouse");

            // A program, 50 ms after a key that brought a window in front.
            let mut l = looks();
            for ms in [16, 32, 48] {
                assert!(!look(&mut l, IN, ms, at(0), None));
            }
            assert!(!look(&mut l, BORDER, 64, at(0), None));

            // One of the same millisecond as the look before, twice.
            let mut l = looks();
            assert!(look(&mut l, BORDER, 16, at(0), None));
            assert!(!look(&mut l, BORDER, 32, at(32), None));
            assert!(look(&mut l, IN, 48, at(32), None));

            // One that waited in the hooks through the look before.
            let mut l = looks();
            assert!(!look(&mut l, IN, 100, long_ago, None));
            assert!(look(&mut l, BORDER, 116, at(50), None));

            // Of a key, as far as the hook sees them.
            let mut l = looks();
            assert!(!look(&mut l, BORDER, 16, at(10), at(10)));
            assert!(look(&mut l, IN, 32, at(20), at(10)));

            // Nothing known of where it was.
            l.begin(None, t.wrapping_add(100), at(20));
            assert!(!look(&mut l, BORDER, 116, at(20), None), "at rest");
            l.begin(None, t.wrapping_add(132), at(20));
            assert!(look(&mut l, BORDER, 148, at(140), None), "pushed on");

            // Windows does not tell.
            assert!(look(&mut l, IN, 164, None, None));
        }
    }

    const MONITORS: [Rect; 2] = [
        Rect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        Rect {
            left: -1280,
            top: 200,
            right: 0,
            bottom: 924,
        },
    ];

    /// The monitor `pt` is on, else the nearest one.
    fn monitor(pt: (i32, i32)) -> Rect {
        let off = |r: &Rect| {
            let (x, y) = r.clamp(pt.0, pt.1);
            (x - pt.0).pow(2) + (y - pt.1).pow(2)
        };
        *MONITORS.iter().min_by_key(|r| off(r)).unwrap()
    }

    #[test]
    fn the_helper_tells_of_each_place_the_cursor_goes_over_at() {
        use crate::Side::*;
        let desk = Rect {
            left: -1280,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let mut found = 0;
        for x in (-1300..1960).step_by(1) {
            for y in [-30, 0, 1, 199, 200, 540, 923, 924, 1079, 1080, 1100] {
                for side in [Left, Right, Top, Bottom] {
                    for target in [None, Some(MONITORS[0]), Some(MONITORS[1])] {
                        let hit = edge::probe(side, (x, y), desk, target, || Some(monitor((x, y))));
                        if hit.2.is_some() {
                            found += 1;
                            let told = Touch::default().moved((x, y), monitor((x, y)));
                            assert!(told.is_some(), "({x}, {y}) {side:?} {target:?}");
                        }
                    }
                }
            }
        }
        assert!(found > 1000, "{found}");
    }

    #[test]
    fn the_helper_tells_the_server_of_nothing_but_edges_and_once() {
        let m = MONITORS[0];
        let mut t = Touch::default();
        for pt in [(1, 1), (960, 540), (1918, 1078)] {
            assert_eq!(t.moved(pt, m), None, "{pt:?}");
        }
        // Flung past the edge, then pushing on.
        assert_eq!(t.moved((2300, 500), m), Some((1919, 500)));
        assert_eq!(t.moved((1930, 500), m), None);
        assert_eq!(t.moved((1930, 501), m), Some((1919, 501)));
        // Away and back at the same place.
        assert_eq!(t.moved((1900, 501), m), None);
        assert_eq!(t.moved((1919, 501), m), Some((1919, 501)));
    }

    #[test]
    fn the_helper_watches_the_edges_while_the_server_hears_of_no_moves() {
        assert!(watches_edges(true, true, Relay::Nothing));
        assert!(!watches_edges(true, true, Relay::All), "on a client");
        assert!(!watches_edges(true, true, Relay::Mouse), "handed on");
        assert!(!watches_edges(true, false, Relay::Nothing), "its own hook");
        assert!(!watches_edges(false, true, Relay::Nothing), "no server");
        // The server goes on looking itself, for a helper that tells nothing.
        assert!(polls(true, true, false));
    }

    #[test]
    fn a_touch_from_before_the_cursor_came_back_takes_it_over_no_more() {
        assert!(!before_back(1000, None));
        assert!(before_back(1000, Some(1000)));
        assert!(before_back(985, Some(1000)));
        assert!(!before_back(1001, Some(1000)));
        // Around the end of the clock.
        assert!(before_back(u32::MAX - 5, Some(3)));
        assert!(!before_back(3, Some(u32::MAX - 5)));
        // Back 30 days ago.
        assert!(!before_back(2_592_000_000, Some(0)));
    }

    #[test]
    fn a_touch_told_before_the_move_is_made_adds_nothing_to_the_next() {
        let at = (1919, 500);
        // A move of 300 px, which the cursor is yet to make: measured from
        // where it is, the client's cursor would jump as far.
        assert_eq!(measured_from(at, Some((1619, 500)), false), at);
        assert_eq!(measured_from(at, Some((1919, 503)), true), (1919, 503));
        assert_eq!(measured_from(at, None, false), at);
    }

    #[test]
    fn the_input_is_asked_for_again_while_it_is_wanted() {
        const NO: Relay = Relay::Nothing;
        for on in [Relay::All, Relay::Mouse] {
            assert_eq!(relay_post(on, NO, false), Some(on));
            assert_eq!(relay_post(NO, on, false), Some(NO));
            assert_eq!(relay_post(on, on, false), None, "asked already");
            // The helper may have stopped by itself since.
            assert_eq!(relay_post(on, on, true), Some(on));
            assert_eq!(relay_post(NO, on, true), Some(NO));
        }
        assert_eq!(
            relay_post(Relay::All, Relay::Mouse, false),
            Some(Relay::All)
        );
        assert_eq!(relay_post(NO, NO, true), None);
        assert_eq!(relay_post(NO, NO, false), None);
    }

    #[test]
    fn stops_that_follow_one_another_are_told_once() {
        let t = Instant::now();
        let sec = Duration::from_secs(1);
        let mut s = Stops::default();
        assert!(!s.going_on());
        assert!(!s.over(t));
        // Stopped and asked again each second, for a minute.
        assert!(s.stopped(Stop::Unanswered, t));
        for i in 1..60 {
            assert!(!s.over(t + sec * i));
            assert!(s.going_on());
            assert!(!s.stopped(Stop::Unanswered, t + sec * i), "{i}");
        }
        // For another reason: told, once too.
        assert!(s.stopped(Stop::Unhooked, t + sec * 60));
        assert!(!s.stopped(Stop::Unhooked, t + sec * 61));
        assert!(!s.stopped(Stop::Unanswered, t + sec * 62));
        assert!(!s.over(t + sec * 62 + STOPS_OVER - Duration::from_millis(1)));
        assert!(s.over(t + sec * 62 + STOPS_OVER));
        assert!(!s.over(t + sec * 63 + STOPS_OVER), "once");
        assert!(!s.going_on());
        assert!(s.stopped(Stop::Unanswered, t + sec * 100), "told anew");
    }

    #[test]
    fn only_a_program_on_a_local_disk_may_be_opened() {
        use std::path::Path;
        let device_of = |letter: char| {
            let d = match letter {
                'C' | 'c' => r"\Device\HarddiskVolume3",
                'D' => r"\Device\HarddiskVolume12",
                'E' => r"\Device\CdRom0",
                'S' => r"\??\C:\some\folder",
                'T' => r"\??\UNC\host\share",
                'V' => r"\Device\HarddiskVolume",
                'W' => r"\Device\HarddiskVolume3\..\Mup\host\share",
                'Z' => r"\Device\LanmanRedirector\;Z:0000000000012345\host\share",
                _ => return None,
            };
            Some(d.to_string())
        };
        for ok in [
            r"C:\Program Files\Floe\floe.exe",
            r"c:\Program Files\Floe\floe.exe",
            r"D:\tools\floe.exe",
        ] {
            assert_eq!(may_open(Path::new(ok), device_of), Ok(()), "{ok}");
        }
        for (no, looked_up) in [
            (r"\\host\share\floe.exe", false),
            (r"\\?\UNC\host\share\floe.exe", false),
            (r"\\?\C:\Program Files\Floe\floe.exe", false),
            (r"\\.\pipe\floe", false),
            (r"\Device\Mup\host\share\floe.exe", false),
            (r"\??\C:\floe.exe", false),
            (r"C:floe.exe", false),
            (r"1:\floe.exe", false),
            ("floe.exe", false),
            ("", false),
            (r"E:\floe.exe", true),
            (r"S:\floe.exe", true),
            (r"T:\floe.exe", true),
            (r"V:\floe.exe", true),
            (r"W:\floe.exe", true),
            (r"Z:\floe.exe", true),
            (r"Q:\floe.exe", true),
        ] {
            let looked = std::cell::Cell::new(false);
            let r = may_open(Path::new(no), |l| {
                looked.set(true);
                device_of(l)
            });
            assert!(r.is_err(), "{no}");
            assert_eq!(looked.get(), looked_up, "{no}");
        }
    }

    #[test]
    fn an_event_let_through_is_skipped_once_by_the_servers_own_hook() {
        let t = Instant::now();
        let mut p = Passed::default();
        let mv = Event::Mouse {
            msg: 0x200,
            data: 0,
            x: 10,
            y: 20,
        };
        let key = Event::Key {
            vk: 0x41,
            flags: 0,
            time: 7,
        };
        assert!(!p.take(mv, t));
        p.note(mv, t);
        assert!(!p.take(key, t), "another event");
        assert!(p.take(mv, t + Duration::from_millis(5)));
        assert!(!p.take(mv, t + Duration::from_millis(6)), "only once");
        p.note(key, t);
        assert!(
            !p.take(key, t + PASSED_FOR + Duration::from_millis(1)),
            "too long ago"
        );
        assert!(!ours(0));
        // A client's, on the same computer.
        assert!(!ours(proto::HELPER_INPUT));
        assert!(ours(INJECTED));
        assert!(ours(INJECTED_SINK));
    }

    #[test]
    fn only_the_servers_token_is_followed_and_a_warp_only_while_raised() {
        assert!(from_server(0x1234, 0x1234));
        assert!(!from_server(0x1234, 0x1235), "another token");
        assert!(!from_server(0, 0), "no server yet");
        assert!(warps(0x1234, 0x1234, true));
        assert!(!warps(0x1234, 0x1234, false), "nothing raised in front");
        assert!(!warps(0x1234, 0x99, true));
    }

    #[test]
    fn a_refused_hello_is_told_once_for_each_process() {
        let mut r = Refused::default();
        assert!(!r.knows(10));
        assert!(r.note(10, 7));
        assert!(r.knows(10));
        // Another window of the same process: not told again.
        assert!(!r.note(11, 7));
        assert!(r.knows(11));
        assert!(r.note(12, 8));
        // Kept to a bound: the oldest windows and processes go first.
        for w in 0..REFUSED_KEPT {
            r.note(1000 + w, 1000 + w as u32);
        }
        assert_eq!(r.windows.len(), REFUSED_KEPT);
        assert_eq!(r.told.len(), REFUSED_KEPT);
        assert!(!r.knows(10));
        assert!(r.knows(1000 + REFUSED_KEPT - 1));
        assert!(r.note(10, 7), "forgotten, told again");
    }

    #[test]
    fn only_the_same_program_byte_for_byte_is_the_same() {
        let dir = std::env::temp_dir().join(format!("floe-same-program-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let mut changed = big.clone();
        changed[299_999] ^= 1;
        let files = [
            ("a", &big[..]),
            ("b", &big[..]),
            ("changed", &changed[..]),
            ("short", &big[..1000]),
        ];
        for (name, bytes) in files {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        let same = |a: &str, b: &str| same_program(&dir.join(a), &dir.join(b));
        assert!(same("a", "b").unwrap());
        assert!(!same("a", "changed").unwrap(), "one byte at the end");
        assert!(!same("a", "short").unwrap(), "a beginning of it");
        assert!(!same("short", "a").unwrap());
        assert!(same("a", "missing").is_err());
        for (name, _) in files {
            std::fs::remove_file(dir.join(name)).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
    }
}
