//! Platform independent switching logic: decides which local events are swallowed,
//! which client screen the cursor is on and what is sent to it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use proto::{
    BUTTON_FORWARD, BUTTON_LEFT, Combo, Cross, Crossing, Frac, HelperNote, Mods, Msg, SUBPIXELS,
};

use dnd::source::LATE_LIST;

use crate::Side;
use crate::crossing;
use crate::drag::{DragState, RemoteDrag, Waker};
use crate::edge::{self, Border, Rect, Size, Step};
use crate::keymap;
use crate::layout::{self, Entry, Hop, Live, Piece, Plan, Present, Root};
use crate::session_lock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveReason {
    Edge,
    ScrollLock,
    /// The hotkey to the next screen, on the last one.
    Hotkey,
    /// The client the cursor was on went away.
    Gone,
    /// The capture is stopping (quit, or the session ended).
    Stopped,
    /// The server's session is locked, not at the console, or used from
    /// another computer (see `session_lock`).
    Locked,
    /// The server's cursor moves without the capture seeing it, and cannot be
    /// held ([`Engine::let_go_at`]).
    Unheld,
}

/// What the capture layer has to do after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// Send on the control channel.
    Send(Msg),
    /// Send on the motion channel (client pixels, and how far past them in
    /// 1/[`SUBPIXELS`] of a pixel).
    Motion(i32, i32, Frac),
    /// Later `Send`, `Motion`, `Entered` and `Left` go to the client of this
    /// session.
    Target(u64),
    /// Send `Msg::Enter` with `client`; the local cursor stays pinned at `server`.
    Entered {
        client: (i32, i32),
        server: (i32, i32),
    },
    /// Send `Msg::Leave` and put the local cursor at `warp`.
    Left {
        reason: LeaveReason,
        warp: (i32, i32),
    },
    /// A file drag came over from a client with `buttons` (bit `n`: button
    /// `n`) held: start dropping copy `id`, the top-level items `names`, on
    /// the server.
    SinkStart {
        id: u64,
        names: Vec<String>,
        buttons: u32,
    },
    /// The local button of the drag `SinkStart` started went up (and was
    /// swallowed): the drop. Also right after `Entered` when the cursor
    /// went over to a client with it still held: the drag was called off
    /// there, and the button counts as up here.
    SinkUp(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Remote {
    /// Placement and session the cursor is on, and that client's screen size.
    slot: usize,
    id: u64,
    size: Size,
    /// Virtual cursor on that client, and how far past it in 1/[`SUBPIXELS`]
    /// of a pixel.
    v: (i32, i32),
    frac: Frac,
    /// Where the local cursor is pinned, and the border it entered through.
    pin: (i32, i32),
    border: Border,
    /// The client next to the server it entered, its size, and the last virtual
    /// cursor position there.
    root: usize,
    root_size: Size,
    root_v: (i32, i32),
    /// The side of the server that client is on where it was entered.
    root_side: Side,
    /// On a client cut in two (see [`layout::cut`]): the piece the cursor
    /// is on, which it moves within, and the last one it was on of the
    /// client next to the server.
    piece: Option<Piece>,
    root_piece: Option<Piece>,
    /// The side of the client the cursor was stopped at for the button held,
    /// while it is there: it goes over once that turns out to hold a file
    /// drag (see [`Engine::files_told`]).
    stopped_at: Option<Side>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Local,
    Remote(Remote),
}

/// Linux evdev code of Scroll Lock, the emergency release for capture layers
/// that see evdev codes.
#[cfg(any(not(windows), test))]
pub const KEY_SCROLLLOCK: u32 = 70;
/// Linux evdev code of Escape.
pub const KEY_ESC: u32 = 1;
/// Marks `Held::vk` values that stand for an evdev code (Linux capture) instead
/// of a virtual key.
#[cfg(any(not(windows), test))]
const EVDEV_HELD: u32 = 1 << 31;

/// A key swallowed while remote; `code` is `None` for keys without an evdev code.
#[derive(Debug, Clone, Copy)]
struct Held {
    vk: u32,
    code: Option<u32>,
}

/// See [`Engine::drag_over`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragOver {
    /// Escape went down, or a second button where that calls a drag off too
    /// (see [`Engine::with_second_button_ending`]), or the left button went
    /// up with another held.
    CalledOff,
    /// The buttons went up.
    Up,
}

pub struct Engine {
    plan: Arc<Plan>,
    live: Arc<Live>,
    /// `live` as last read, and its generation then.
    seen: (u64, Vec<Option<Present>>),
    /// Where each client of `seen` is cut in two, by placement.
    cuts: Vec<Option<[Piece; 2]>>,
    mode: Mode,
    held_keys: Vec<Held>,
    /// Bit `n` set: button `n` was pressed while remote.
    held_buttons: u32,
    /// Bit `n` set: button `n` was pressed while local and is still down.
    local_buttons: u32,
    /// What the drag source reports; `None` without one.
    drag: Option<Arc<DragState>>,
    /// Has the capture call [`Engine::files_told`].
    waking: Option<Waking>,
    /// The last local move was at a border it did not go over at for the
    /// button held: it does once that turns out to hold a file drag.
    held_at_edge: bool,
    /// Why no file drag of the buttons on the server can go on, if so. The
    /// source may report one a while later all the same, which counts for
    /// nothing until the next press.
    drag_over: Option<DragOver>,
    /// Asks the system whether a mouse button is down, where presses may go
    /// unseen (see [`Engine::with_button_state`]).
    button_state: Option<fn() -> Option<bool>>,
    /// See [`Engine::with_second_button_ending`].
    second_button_ends: bool,
    /// Bit `n` set: button `n` holds a file drag carried to the client.
    drag_buttons: u32,
    /// The copy and top-level names of the carried drag when it came from
    /// another client: it goes on with the cursor while its buttons are
    /// held.
    relayed: Option<(u64, Vec<String>)>,
    /// The copy and top-level names of the carried drag when it came from
    /// the drag source here: it goes on with the cursor to the next client
    /// while its buttons are held, its local drag living on.
    own: Option<(u64, Vec<String>)>,
    /// The buttons seen held on the server as it crossed: held here again
    /// when it comes back with them.
    own_buttons: u32,
    /// Those it came back with last ([`Engine::take_back_buttons`]).
    back_buttons: u32,
    /// What the clients report of their file drags.
    remote: Arc<RemoteDrag>,
    /// Escape went to the client with a button held there: the drag of that
    /// press is called off. Its report may still come, which counts for
    /// nothing until the next press.
    remote_off: bool,
    /// The button that went up last on a client, against a side that leads
    /// on, before that client could tell of a drag (see [`Thrown`]).
    thrown: Option<Thrown>,
    /// Bit `n` set: button `n` holds a file drag that came over from a
    /// client to the server; its release is the drop there.
    sink_buttons: u32,
    /// The copy and top-level names of the drag that came over to the
    /// server last: it goes on with the cursor to a client while its
    /// buttons are held.
    sink_copy: Option<(u64, Vec<String>)>,
    /// Bit `n` set: the release of button `n` was a drop that may still wait
    /// for its files. Until the sink says its drag is over, clicks of that
    /// button are swallowed: the drag loop would take the release as the drop.
    /// Cleared when the drop is over, the cursor leaves or a new drag comes.
    sink_dropped: u32,
    /// Bit `n` set: a press of button `n` was swallowed while a drop waited;
    /// its release is swallowed too.
    sink_clicks: u32,
    /// A press was swallowed while a drop waited, not yet told (see
    /// [`Engine::take_waiting_click`]).
    waiting_click: bool,
    /// After a crossing in which no button was seen: until when a file drag
    /// the source reports is still carried over (see [`LATE`]).
    late_drag: Option<Instant>,
    /// Meanwhile the left button went up: that drag is dropped there as it is
    /// carried over.
    late_up: Option<LateUp>,
    /// The cursor crossed in such a way, and no drag was carried over since:
    /// one let go on the client would go on on the server ([`Engine::end_unsent`]).
    unsent: bool,
    /// Keys and buttons let go on a client the cursor left for another client
    /// while still held: their releases are swallowed.
    orphan_keys: Vec<u32>,
    orphan_buttons: u32,
    /// Display scale in percent and size in pixels where the moves come from
    /// (the server monitor the cursor left), and the part of a
    /// 1/[`SUBPIXELS`] of a pixel not moved yet after scaling, in parts of the
    /// source size or scale.
    source_scale_pct: u16,
    source_size: Option<(u32, u32)>,
    remainder: (i64, i64),
    /// How far the move being made goes on the server for each pixel it goes
    /// on the client, across and down.
    stride: (f32, f32),
    /// Set while the server's session is locked or not at the console: the
    /// cursor comes back and stays on the server.
    lock: &'static AtomicBool,
    /// The input is to go to the client's other connection once no button
    /// is held (see [`Engine::check_live`]).
    waits: bool,
    /// How the cursor goes from screen to screen (see `crossing`): read only
    /// at a border and for keys, not for each move.
    crossing: &'static AtomicU64,
    /// The keys down, seen here or not swallowed: bit `n` for the evdev code
    /// `n` (see [`key_bit`]).
    down: u128,
    /// Those of `down` that let the cursor go over from the server: they do
    /// not go to the client, and their releases go on to the server's own
    /// system, which saw them go down.
    muted: u128,
    /// The key that completed the hotkey, while down: neither the client nor
    /// the server's own system gets it.
    hot: Option<u32>,
    /// Those of `down` whose press was swallowed: the system does not know
    /// of them (see [`Engine::ask_keys`]).
    kept: u128,
    /// The keys whose press the server's own system saw: it sees their
    /// release too, wherever the cursor is by then, or it has them down for
    /// good. The client has one of them as well once its auto repeat went
    /// there.
    local_down: u128,
    /// Asks the system whether a key is down while the cursor is on the
    /// server, where it can tell (see [`Engine::with_key_state`]).
    key_state: Option<fn(u32) -> Option<bool>>,
    /// The server's monitors, for the hotkey (see [`Engine::set_monitors`]).
    monitors: Vec<Rect>,
    /// See [`Engine::take_lone_modifier`].
    lone_modifier: bool,
}

/// The waker of an engine in its [`Live`] and its [`DragState`], for as long
/// as the engine is.
struct Waking(Arc<Live>, Option<Arc<DragState>>, Waker);

impl Drop for Waking {
    fn drop(&mut self) {
        self.0.wake_no_more(&self.2);
        if let Some(d) = &self.1 {
            d.wake_no_more(&self.2);
        }
    }
}

/// The evdev codes of the modifier keys, left and right, by kind.
pub(crate) const MODIFIERS: [(Mods, [u32; 2]); 4] = [
    (Mods::CTRL, [29, 97]),
    (Mods::ALT, [56, 100]),
    (Mods::SHIFT, [42, 54]),
    (Mods::META, [125, 126]),
];

/// The bit of the evdev code `code` in [`Engine::down`]; none for the codes
/// past it, which no [`Combo`] has.
pub(crate) fn key_bit(code: u32) -> u128 {
    1u128.checked_shl(code).unwrap_or(0)
}

fn pair_bits(pair: [u32; 2]) -> u128 {
    key_bit(pair[0]) | key_bit(pair[1])
}

/// Every key of the kinds in `mods`.
fn mods_bits(mods: Mods) -> u128 {
    MODIFIERS
        .iter()
        .filter(|(m, _)| mods.has(*m))
        .fold(0, |bits, (_, pair)| bits | pair_bits(*pair))
}

/// The kinds of modifier among the keys `down`.
fn mods_of(down: u128) -> Mods {
    MODIFIERS
        .iter()
        .filter(|(_, pair)| down & pair_bits(*pair) != 0)
        .fold(Mods::NONE, |mods, (m, _)| mods.with(*m))
}

/// Every key `c` may be held with.
fn combo_bits(c: Combo) -> u128 {
    mods_bits(c.mods) | c.key.map_or(0, key_bit)
}

/// The middle of `r`.
fn middle(r: Rect) -> (i32, i32) {
    (r.left + r.width() / 2, r.top + r.height() / 2)
}

/// Whether the input went to another desktop than the capture's (Ctrl+Alt+Del,
/// a UAC prompt), whose keys and buttons the hooks do not see.
#[derive(Debug, Default)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct Desktop {
    away: bool,
}

/// The desktop that gets the input, as `OpenInputDesktop` tells.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum InputDesktop {
    Named(String),
    /// This process may not open it: a secure one.
    Denied,
    /// Not told, for another reason.
    Unknown,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Desktop {
    /// Whether the input is on the capture's desktop, `own`; `None` when
    /// that cannot be told. It is where the cursor's place can be read
    /// (`cursor`). That it cannot be read may be a passing failure, so only
    /// the input desktop (`input`, asked for then alone) says it is
    /// elsewhere.
    pub fn here(cursor: bool, own: &str, input: impl FnOnce() -> InputDesktop) -> Option<bool> {
        if cursor {
            return Some(true);
        }
        match input() {
            InputDesktop::Denied => Some(false),
            InputDesktop::Named(n) if !n.eq_ignore_ascii_case(own) => Some(false),
            _ => None,
        }
    }

    /// Takes whether the input is on the capture's desktop now (`here`, see
    /// [`Desktop::here`]; not known: as it was), and whether Windows just
    /// told of a switch (`switched`). Returns whether
    /// releases may have gone unseen and what is held is to be let go of
    /// (see [`Engine::let_go_unseen`]): once as the input goes away, or at a
    /// switch told of only once it is back. Not at the return from an
    /// absence seen before: what is held then was pressed since.
    pub fn look(&mut self, switched: bool, here: Option<bool>) -> bool {
        let was_away = self.away;
        self.away = here.map_or(was_away, |here| !here);
        !was_away && (switched || self.away)
    }
}

/// How long after a crossing a file drag the source reports is still
/// carried over. Where the capture does not see the local press (InputCapture
/// starts at the barrier), the compositor may tell the drop target strip
/// about the drag only as the capture starts (KWin), a few milliseconds
/// after the crossing.
pub const LATE_DRAG: Duration = Duration::from_millis(300);

/// How long the engine waits for that drag: the sources on Linux wait longer
/// for the list of a drag they know of, and report no other after
/// [`LATE_DRAG`].
const LATE: Duration = match cfg!(target_os = "linux") {
    true => LATE_LIST,
    false => LATE_DRAG,
};

/// How far from where its button went up the cursor may be, in pixels of the
/// client on each axis, for a file drag reported only then to be dropped on a
/// client that does not take where a button was made: it drops where the
/// cursor is.
const LATE_DROP: u32 = 5;

/// Where the button of a drag not reported yet went up on the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LateUp {
    v: (i32, i32),
    frac: Frac,
    /// A key, button or wheel went to the client since: another window or
    /// folder may be there now.
    input_since: bool,
}

/// A button that went up on a client as soon as the cursor came to a side of
/// it. Files it held there, which the client sees at its border only some ten
/// milliseconds later, were thrown over that side: reported within
/// [`LATE_DRAG`], and the cursor gone over there, they come after it and are
/// dropped where it is.
#[derive(Debug, Clone, Copy)]
struct Thrown {
    session: u64,
    side: Side,
    button: u8,
    until: Instant,
    /// The cursor went over that side since.
    over: bool,
}

fn bit(button: u8) -> u32 {
    1 << u32::from(button)
}

/// `d` pixels times `num / den` with `rem / den` of a pixel left from before,
/// in whole pixels toward zero; what is left goes back to `rem`.
fn scale(d: i32, (num, den): (u32, u32), rem: &mut i64) -> i32 {
    let x = i128::from(d) * i128::from(num) + i128::from(*rem);
    let den = i128::from(den);
    *rem = (x % den) as i64;
    (x / den).clamp(i32::MIN.into(), i32::MAX.into()) as i32
}

/// The cursor at `v` and `frac` past it moved (dx, dy) in 1/[`SUBPIXELS`] of
/// a pixel: where it is now in whole pixels, and how far past them.
fn fine_step(v: (i32, i32), frac: Frac, dx: i32, dy: i32) -> ((i64, i64), Frac) {
    let one = i64::from(SUBPIXELS);
    let to = |v: i32, f: u8, d: i32| i64::from(v) * one + i64::from(f) + i64::from(d);
    let (x, y) = (to(v.0, frac.0, dx), to(v.1, frac.1, dy));
    (
        (x.div_euclid(one), y.div_euclid(one)),
        (x.rem_euclid(one) as u8, y.rem_euclid(one) as u8),
    )
}

/// Where the client in each placement of `plan` is cut in two (see
/// [`layout::cut`]): `None` where it is not split, not connected, or its
/// monitors in `live` cannot be cut there.
fn cuts_of(plan: &Plan, live: &[Option<Present>]) -> Vec<Option<[Piece; 2]>> {
    plan.placements()
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let c = live.get(i).copied().flatten()?;
            layout::cut(p.side, p.split?, c.monitors.list())
        })
        .collect()
}

/// Logs, for each split client connected in `now` and not in `before`,
/// where it is cut, or that it is not.
fn log_cuts(
    plan: &Plan,
    before: &[Option<Present>],
    now: &[Option<Present>],
    cuts: &[Option<[Piece; 2]>],
) {
    for (i, p) in plan.placements().iter().enumerate() {
        let (Some(n), Some(c)) = (p.split, now.get(i).copied().flatten()) else {
            continue;
        };
        if before
            .get(i)
            .copied()
            .flatten()
            .is_some_and(|b| b.id == c.id)
        {
            continue;
        }
        let name = p.label();
        match cuts.get(i).copied().flatten() {
            Some([a, b]) => {
                let (l, r) = match p.side {
                    Side::Left | Side::Right => (Side::Left, Side::Right),
                    Side::Top | Side::Bottom => (Side::Top, Side::Bottom),
                };
                log!(
                    "client {name}: split at {n}: ({}, {})-({}, {}) on the {l} of the server, \
                     ({}, {})-({}, {}) on the {r}",
                    a.area.left,
                    a.area.top,
                    a.area.right,
                    a.area.bottom,
                    b.area.left,
                    b.area.top,
                    b.area.right,
                    b.area.bottom
                );
            }
            None => log!(
                "client {name}: {} cannot be split at {n}: the whole screen is on the {} of the \
                 server",
                match c.monitors.len() {
                    1 => "its one monitor".to_string(),
                    k => format!("its {k} monitors"),
                },
                p.side
            ),
        }
    }
}

impl Engine {
    /// Starts following whether the server's session is locked, where a
    /// thread does that (see `session_lock`).
    pub(crate) fn new(shared: layout::Shared) -> Self {
        #[cfg(not(test))]
        session_lock::watch();
        shared.live.starts();
        let seen = (shared.live.generation(), shared.live.read());
        let cuts = cuts_of(&shared.plan, &seen.1);
        log_cuts(&shared.plan, &[], &seen.1, &cuts);
        Self {
            plan: shared.plan,
            live: shared.live,
            seen,
            cuts,
            mode: Mode::Local,
            held_keys: Vec::new(),
            held_buttons: 0,
            local_buttons: 0,
            drag: None,
            waking: None,
            held_at_edge: false,
            drag_over: None,
            button_state: None,
            second_button_ends: false,
            drag_buttons: 0,
            relayed: None,
            own: None,
            own_buttons: 0,
            back_buttons: 0,
            remote: RemoteDrag::new(),
            remote_off: false,
            thrown: None,
            sink_buttons: 0,
            sink_copy: None,
            sink_dropped: 0,
            sink_clicks: 0,
            waiting_click: false,
            late_drag: None,
            late_up: None,
            unsent: false,
            orphan_keys: Vec::new(),
            orphan_buttons: 0,
            source_scale_pct: 100,
            source_size: None,
            remainder: (0, 0),
            stride: (1.0, 1.0),
            lock: &session_lock::LOCKED,
            waits: false,
            crossing: &crossing::CROSSING,
            down: 0,
            muted: 0,
            hot: None,
            kept: 0,
            local_down: 0,
            key_state: None,
            monitors: Vec::new(),
            lone_modifier: false,
        }
    }

    /// Lets the cursor cross with a button held while `drag` has a file drag
    /// over an edge, carrying the drag to the client.
    pub(crate) fn with_drag(mut self, drag: Arc<DragState>) -> Self {
        self.drag = Some(drag);
        self
    }

    /// Has `wake` called, on another thread, for the capture's thread to call
    /// [`Engine::files_told`]. It must not wait.
    pub(crate) fn wake_with(&mut self, wake: impl Fn() + Send + Sync + 'static) {
        let wake: Waker = Arc::new(wake);
        self.live.wake_with(wake.clone());
        if let Some(d) = &self.drag {
            d.wake_with(wake.clone());
        }
        self.waking = Some(Waking(self.live.clone(), self.drag.clone(), wake));
    }

    /// The drag source may have reported a file drag since the last event:
    /// it learns of one a little after the drag reached the border, and the
    /// mouse may be at rest by then. One that just went over as a plain
    /// cursor is carried (see [`LATE_DRAG`]). True when the cursor was
    /// stopped at a border for the button held: the capture then looks where
    /// it is now, as after a move ([`Engine::on_local_move`]). One stopped at
    /// a side of a client goes over here, if that client reported the drag.
    /// Costs next to nothing when nothing was reported.
    ///
    /// It is also where the input goes along to the other connection of the
    /// client the cursor is on, with no event ([`Live::wake_with`]).
    pub fn files_told(&mut self, out: &mut Vec<Out>) -> bool {
        if self.live.take_passed() && self.is_remote() {
            self.check_live(out);
            if self.live.take_again()
                && let Mode::Remote(r) = self.mode
            {
                out.push(Out::Motion(r.v.0, r.v.1, r.frac));
            }
        }
        if !self.drag.as_ref().is_some_and(|d| d.take_told()) {
            return false;
        }
        self.check_live(out);
        if self.drag.as_ref().is_some_and(|d| d.take_called_off()) {
            self.end_called_off(out);
        }
        self.carry_late_drag(out);
        self.carry_thrown(out);
        self.go_on_from_client(out);
        self.rests_at_edge()
    }

    /// Takes the cursor over the side of the client it was stopped at for the
    /// button held, as one more move against it would, if the client reported
    /// a file drag there since: a quick drag is at rest there by then.
    fn go_on_from_client(&mut self, out: &mut Vec<Out>) {
        let Mode::Remote(r) = self.mode else {
            return;
        };
        let Some(side) = r.stopped_at else {
            return;
        };
        if self.held_buttons == 0 || self.drag_buttons != 0 || !self.remote.file_drag() {
            return;
        }
        let (dx, dy) = match side {
            Side::Left => (-SUBPIXELS, 0),
            Side::Right => (SUBPIXELS, 0),
            Side::Top => (0, -SUBPIXELS),
            Side::Bottom => (0, SUBPIXELS),
        };
        self.step(r, dx, dy, out);
    }

    /// Whether the cursor was stopped at a border for the button held, which
    /// turned out to hold a file drag.
    pub fn rests_at_edge(&self) -> bool {
        self.held_at_edge && !self.is_remote() && self.file_drag()
    }

    /// The drag held at a border ended with the button that went up, though
    /// another is held: only a move against the border takes over what the
    /// source reports now.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn rest_no_more(&mut self) {
        self.held_at_edge = false;
    }

    /// Whether the source reports a file drag that is not over.
    fn file_drag(&self) -> bool {
        self.drag_over.is_none() && self.drag.as_ref().is_some_and(|d| d.file_drag())
    }

    /// Whether a button pressed on the server is held.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn holds_button(&self) -> bool {
        self.local_buttons != 0
    }

    /// The drag of the buttons held on the server is called off.
    pub fn call_off(&mut self) {
        if !self.is_remote() {
            self.drag_over = Some(DragOver::CalledOff);
        }
    }

    /// Escape went down, or repeats: it calls off a drag on the server, also
    /// one whose press was not seen, or one on the client it goes to.
    fn escape(&mut self) {
        if self.local_buttons != 0
            || self.button_state.and_then(|down| down()) == Some(true)
            || self.drag.as_ref().is_some_and(|d| d.file_drag())
        {
            self.call_off();
        }
        self.remote_off |= self.is_remote() && self.held_buttons != 0 && self.drag_buttons == 0;
        self.throw_over();
    }

    /// Sees whether a button went down, or the last one up, that was not
    /// seen since the drag was over. `at_border`: asked for a press only
    /// there, and not for each move after a click.
    fn look_at_buttons(&mut self, at_border: bool) {
        if self.local_buttons != 0
            || self.drag_over.is_none()
            || self.drag_over == Some(DragOver::Up) && !at_border
        {
            return;
        }
        let down = self.button_state.and_then(|down| down());
        self.drag_over = match (self.drag_over, down) {
            (Some(DragOver::Up), Some(true)) => None,
            (Some(DragOver::CalledOff), Some(false)) => Some(DragOver::Up),
            (over, _) => over,
        };
    }

    /// Lets the cursor leave a client with a button held while `remote`
    /// has a file drag that client reports over the side it leaves by,
    /// carrying the drag to the server or to the next client.
    pub(crate) fn with_remote_drag(mut self, remote: Arc<RemoteDrag>) -> Self {
        self.remote = remote;
        self
    }

    /// Has `state` say whether the key of an evdev code is down, `None` when
    /// it cannot tell, while the cursor is on the server: for a capture that
    /// may miss keys there.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn with_key_state(mut self, state: fn(u32) -> Option<bool>) -> Self {
        self.key_state = Some(state);
        self
    }

    /// Has `state` say whether a mouse button is down, `None` when it cannot
    /// tell, while the cursor is on the server: for a capture that may miss
    /// presses there, whose drags still go over.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn with_button_state(mut self, state: fn() -> Option<bool>) -> Self {
        self.button_state = Some(state);
        self
    }

    /// Takes a drag as called off once a second button goes down during it, as
    /// on Windows. Elsewhere it goes on: on macOS 26, KWin and sway until the
    /// left button is up, on X11 and mutter until either is.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn with_second_button_ending(mut self) -> Self {
        self.second_button_ends = true;
        self
    }

    /// The server's monitors, numbered as `server_monitor` counts them, in
    /// the coordinates of the local cursor. Without them the hotkey does not
    /// take the cursor from the server.
    pub fn set_monitors(&mut self, monitors: &[Rect]) {
        if self.monitors != monitors {
            self.monitors = monitors.to_vec();
        }
    }

    /// How the cursor goes from screen to screen now.
    pub fn crossing(&self) -> Crossing {
        crossing::unpack(self.crossing.load(Ordering::Relaxed))
    }

    /// Of the keys `which`, those in `down` are down ([`key_bit`]), told
    /// apart from their events: for a capture that may miss some.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn sync_keys(&mut self, which: u128, down: u128) {
        self.down = self.down & !which | down & which;
        self.muted &= self.down;
    }

    /// The modifiers down are `mods`, told by the system without which key
    /// of each kind it is.
    #[cfg(any(target_os = "linux", test))]
    pub fn sync_mods(&mut self, mods: Mods) {
        for (m, pair) in MODIFIERS {
            if !mods.has(m) {
                self.down &= !pair_bits(pair);
            } else if self.down & pair_bits(pair) == 0 {
                self.down |= key_bit(pair[0]);
            }
        }
        self.muted &= self.down;
    }

    /// The key of `code` is up. When it was not known to be down, the other
    /// one of its kind was taken for it ([`Engine::sync_mods`]).
    fn released(&mut self, code: u32) {
        let bit = key_bit(code);
        self.down &= !match Mods::of_key(code) {
            Some(kind) if self.down & bit == 0 => mods_bits(kind),
            _ => bit,
        };
        self.muted &= self.down;
    }

    /// Whether every key of `c` is down; others may be too.
    fn holds(&mut self, c: Combo) -> bool {
        self.ask_keys(combo_bits(c));
        mods_of(self.down).has(c.mods) && c.key.is_none_or(|k| self.down & key_bit(k) != 0)
    }

    /// Takes from the system which of `keys` are down, where it can tell.
    fn ask_keys(&mut self, keys: u128) {
        let Some(state) = self.key_state.filter(|_| !self.is_remote()) else {
            return;
        };
        let keys = keys & !self.kept;
        for code in (0..128).filter(|c| keys & key_bit(*c) != 0) {
            match state(code) {
                Some(true) => self.down |= key_bit(code),
                Some(false) => self.down &= !key_bit(code),
                None => {}
            }
        }
    }

    /// Whether the cursor may go over from the server at a border now.
    fn may_cross(&mut self) -> bool {
        match self.crossing().cross {
            Cross::Free => true,
            Cross::Held(keys) => self.holds(keys),
            Cross::HotkeyOnly => false,
        }
    }

    /// Whether the keys to hold for the cursor to go over are held now.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn holds_to_cross(&mut self) -> bool {
        matches!(self.crossing().cross, Cross::Held(_)) && self.may_cross()
    }

    /// The cursor went over from the server with `keys` held for it.
    fn mute(&mut self, keys: Option<Combo>) {
        self.muted = keys.map_or(0, |c| self.down & combo_bits(c));
        self.lone_modifier |= self.muted & mods_bits(Mods::ALT.with(Mods::META)) != 0;
    }

    /// The cursor went over to a client with Alt or the Windows key held for
    /// it, since the last call: its release alone, which the server's own
    /// system gets, may open a menu there.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn take_lone_modifier(&mut self) -> bool {
        std::mem::take(&mut self.lone_modifier)
    }

    /// Follows the key of `code` and does what the hotkey says. Returns
    /// whether to swallow it when it has to go no further here: one of the
    /// hotkey, or one held for the cursor to go over.
    fn on_combo_key(&mut self, code: u32, down: bool, out: &mut Vec<Out>) -> Option<bool> {
        let bit = key_bit(code);
        let repeat = self.down & bit != 0;
        let muted = self.muted & bit != 0;
        if down {
            self.down |= bit;
        } else {
            self.released(code);
        }
        if self.hot == Some(code) {
            if !down {
                self.hot = None;
            }
            return Some(true);
        }
        if muted {
            // The release goes on to the system that saw the press.
            return Some(down);
        }
        if !down || repeat {
            return None;
        }
        let hotkey = self.crossing().next_screen?;
        if hotkey.key != Some(code) {
            return None;
        }
        self.ask_keys(MODIFIERS.iter().fold(0, |b, (_, p)| b | pair_bits(*p)));
        if mods_of(self.down) != hotkey.mods {
            return None;
        }
        // On a client it goes nowhere, also when the cursor cannot go now.
        let remote = self.is_remote();
        if !self.next_screen(out) && !remote {
            return None;
        }
        self.hot = Some(code);
        Some(true)
    }

    /// Whether [`Engine::next_screen`] would take the cursor off the server
    /// now, before the capture that takes is started.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn may_leave_by_hotkey(&mut self, out: &mut Vec<Out>) -> bool {
        self.check_live(out);
        !self.is_remote() && self.may_go_on() && self.seen.1.iter().any(Option::is_some)
    }

    /// [`Engine::next_screen`] for a hotkey the system told of, whose keys were
    /// not seen going down here. `held` when they are still down.
    #[cfg(any(target_os = "linux", test))]
    pub fn hotkey_told(&mut self, held: bool, out: &mut Vec<Out>) -> bool {
        let keys = self.crossing().next_screen.filter(|_| held);
        self.sync_mods(keys.map_or(Mods::NONE, |k| k.mods));
        let went = self.next_screen(out);
        if went && let Some(key) = keys.and_then(|k| k.key) {
            self.down |= key_bit(key);
            self.hot = Some(key);
        }
        went
    }

    /// The system told that the hotkey is let go of. When that was not seen
    /// here, it was before the capture: its modifiers may be up as well, and
    /// count as that, or its key alone would be the hotkey.
    #[cfg(any(target_os = "linux", test))]
    pub fn hotkey_told_up(&mut self) {
        if self.hot.take().is_some() {
            self.down = 0;
            self.muted = 0;
        }
    }

    /// Not while a button is held, files are dragged or the server's session
    /// is locked.
    fn may_go_on(&self) -> bool {
        let dragging = self.drag.as_ref().is_some_and(|d| d.file_drag());
        !self.locked()
            && (self.local_buttons | self.held_buttons | self.orphan_buttons) == 0
            && !dragging
    }

    /// Takes the cursor to the middle of the next connected client's screen,
    /// in the order they are placed, and from the last one to the middle of
    /// the server's. Not while a button is held or the server's session is
    /// locked. Returns whether it went.
    pub fn next_screen(&mut self, out: &mut Vec<Out>) -> bool {
        self.check_live(out);
        if !self.may_go_on() {
            return false;
        }
        let from = match self.mode {
            Mode::Local => 0,
            Mode::Remote(r) => r.slot + 1,
        };
        let next = (from..self.plan.len())
            .find_map(|slot| Some((slot, self.seen.1.get(slot).copied().flatten()?)));
        match (self.mode, next) {
            (Mode::Local, None) => false,
            (Mode::Remote(r), None) => {
                self.leave_to(LeaveReason::Hotkey, middle(r.border.monitor), out);
                true
            }
            (Mode::Local, Some((slot, there))) => {
                let Some(r) = self.placed_at(slot, there) else {
                    return false;
                };
                self.mode = Mode::Remote(r);
                self.late_drag = None;
                self.sink_dropped = 0;
                out.push(Out::Target(r.id));
                out.push(Out::Entered {
                    client: r.v,
                    server: r.pin,
                });
                self.remote.set_on(Some(r.id));
                if let Some(d) = &self.drag {
                    d.set_away(true);
                }
                let mods = self.crossing().next_screen.map(|c| c.mods);
                self.mute(mods.map(|mods| Combo { mods, key: None }));
                true
            }
            (Mode::Remote(old), Some((slot, there))) => {
                let Some(mut r) = self.placed_at(slot, there) else {
                    return false;
                };
                // Back at a border it still goes to where it left from.
                if r.root == old.root {
                    (r.pin, r.border, r.root_side) = (old.pin, old.border, old.root_side);
                }
                self.late_drag = None;
                self.release_held(true, out);
                out.push(Out::Send(Msg::Leave));
                out.push(Out::Target(r.id));
                out.push(Out::Send(Msg::Enter { x: r.v.0, y: r.v.1 }));
                self.remote.set_on(Some(r.id));
                self.mode = Mode::Remote(r);
                true
            }
        }
    }

    /// The cursor in the middle of the client `there` in `slot`, as if it
    /// had gone there from the middle of the server's border that leads to
    /// it; none while the server's monitors are not known.
    fn placed_at(&self, slot: usize, there: Present) -> Option<Remote> {
        let mut root = slot;
        while let Some(up) = self.plan.parent(root) {
            root = up;
        }
        let near = self.seen.1.get(root).copied().flatten().unwrap_or(there);
        let (piece, v) = self.middle_of(slot, there);
        let (root_piece, root_v) = self.middle_of(root, near);
        let p = &self.plan.placements()[root];
        let root_side = root_piece.map_or(p.side, |piece| piece.door.opposite());
        let desk = crate::mac_logic::desktop(&self.monitors)?;
        let border = match p.server_monitor.and_then(|n| self.monitors.get(n)) {
            Some(&m) => Border {
                monitor: m,
                desk: m,
            },
            None => Border {
                monitor: *self.monitors.iter().find(|m| match root_side {
                    Side::Left => m.left == desk.left,
                    Side::Right => m.right == desk.right,
                    Side::Top => m.top == desk.top,
                    Side::Bottom => m.bottom == desk.bottom,
                })?,
                desk,
            },
        };
        let m = border.monitor;
        let (x, y) = middle(m);
        let pin = match root_side {
            Side::Left => (m.left, y),
            Side::Right => (m.right - 1, y),
            Side::Top => (x, m.top),
            Side::Bottom => (x, m.bottom - 1),
        };
        Some(Remote {
            slot,
            id: there.id,
            size: there.size,
            v,
            frac: (0, 0),
            pin,
            border,
            root,
            root_size: near.size,
            root_v,
            root_side,
            piece,
            root_piece,
            stopped_at: None,
        })
    }

    /// The middle of the screen of the client `there` in `slot`: of its first
    /// monitor when it has several, as the middle of them all may be on a
    /// seam or on none.
    fn middle_of(&self, slot: usize, there: Present) -> (Option<Piece>, (i32, i32)) {
        let v = match there.monitors.list() {
            [m, _, ..] => (m.x + m.w as i32 / 2, m.y + m.h as i32 / 2),
            _ => (there.size.w / 2, there.size.h / 2),
        };
        self.piece_at(slot, v)
    }

    /// Display scale in percent of the screen the moves for
    /// [`Engine::on_raw_motion`] are measured on, for scaling them when its
    /// size is not known (see [`Engine::set_source_size`]): by the client's
    /// scale over this one, so the cursor crosses as much of what is shown on
    /// the client as it would on the server.
    pub fn set_source_scale_pct(&mut self, pct: u16) {
        self.source_scale_pct = pct.clamp(50, 400);
        self.remainder = (0, 0);
    }

    /// Size in pixels of the screen the moves for [`Engine::on_raw_motion`]
    /// are measured on (the server monitor the cursor left). Moves are then
    /// scaled by the size of the client monitor the cursor is on over this
    /// one, across and down apart: the cursor crosses any screen with the
    /// same hand movement as this one.
    pub fn set_source_size(&mut self, w: u32, h: u32) {
        self.source_size = (w > 0 && h > 0).then_some((w, h));
        self.remainder = (0, 0);
    }

    /// (dx, dy) in the current client's pixels, the cursor at `v` there. The
    /// moves are in any unit, 1/[`SUBPIXELS`] of a pixel from
    /// [`Engine::on_fine_motion`].
    fn scaled(&mut self, slot: usize, v: (i32, i32), dx: i32, dy: i32) -> (i32, i32) {
        let Some(client) = self.seen.1.get(slot).copied().flatten() else {
            return (dx, dy);
        };
        let (fx, fy) = match self.source_size {
            Some((sw, sh)) => {
                let (w, h) = client.monitors.at(v).map_or(
                    (client.size.w.max(1) as u32, client.size.h.max(1) as u32),
                    |m| (m.w, m.h),
                );
                ((w, sw), (h, sh))
            }
            None => {
                let f = (
                    u32::from(client.scale_pct),
                    u32::from(self.source_scale_pct),
                );
                (f, f)
            }
        };
        if fx.0 == fx.1 && fy.0 == fy.1 {
            return (dx, dy);
        }
        (
            scale(dx, fx, &mut self.remainder.0),
            scale(dy, fy, &mut self.remainder.1),
        )
    }

    /// The clients next to the server, for probing the server borders.
    pub fn roots(&self) -> Vec<Root> {
        self.plan.roots()
    }

    pub fn plan(&self) -> &Plan {
        &self.plan
    }

    pub fn is_remote(&self) -> bool {
        matches!(self.mode, Mode::Remote(_))
    }

    /// Bit `n` set: button `n` holds a file drag carried to the client, still
    /// down there. Its release is the client's: the up the hook sees for it
    /// goes to the client. None for a drag relayed from a client: nothing
    /// holds it here.
    pub fn drag_buttons(&self) -> u32 {
        if self.relayed.is_some() {
            return 0;
        }
        self.drag_buttons
    }

    /// A press was swallowed while a file drag from a client waited for its
    /// files to be dropped, since the last call.
    pub fn take_waiting_click(&mut self) -> bool {
        std::mem::take(&mut self.waiting_click)
    }

    /// Virtual cursor position on the client while remote.
    pub fn virtual_cursor(&self) -> Option<(i32, i32)> {
        match self.mode {
            Mode::Remote(r) => Some(r.v),
            Mode::Local => None,
        }
    }

    /// Whether the local cursor, at a border with `hits` (see
    /// [`layout::probe`]), is where a move would take it over to a
    /// connected client. Buttons held are not looked at. Does not go over.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn would_enter(&mut self, hits: &[Entry]) -> bool {
        if self.is_remote() || self.locked() {
            return false;
        }
        let generation = self.live.generation();
        if generation != self.seen.0 {
            self.take_live(generation);
        }
        hits.iter().any(|hit| self.entry_point(hit).is_some()) && self.may_cross()
    }

    /// Takes `live` as it is now, at `generation`.
    fn take_live(&mut self, generation: u64) {
        let now = self.live.read();
        let cuts = cuts_of(&self.plan, &now);
        log_cuts(&self.plan, &self.seen.1, &now, &cuts);
        self.seen = (generation, now);
        self.cuts = cuts;
        self.held_at_edge = false;
    }

    /// Where the local cursor at the border of `hit` enters its client, if
    /// it is connected and lies against it there: the client position, the
    /// pinned server position, the client's size, and on a client cut in two
    /// the piece it enters. A client that is split but cannot be cut lies
    /// whole on its `side` only.
    fn entry_point(&self, hit: &Entry) -> Option<((i32, i32), (i32, i32), Present, Option<Piece>)> {
        let present = self.seen.1.get(hit.slot).copied().flatten()?;
        let p = &self.plan.placements()[hit.slot];
        let pin = hit.border.monitor.clamp(hit.at.0, hit.at.1);
        let layout = edge::Layout {
            side: hit.side,
            ..p.layout()
        };
        match self.cuts.get(hit.slot).copied().flatten() {
            Some(pieces) => {
                let piece = layout::piece_on(&pieces, hit.side);
                let v = edge::enter_point(layout, pin, hit.border, piece.size())?;
                Some((piece.to_client(v), pin, present, Some(piece)))
            }
            None if hit.side != p.side => None,
            None => {
                let v = edge::enter_point(layout, pin, hit.border, present.size)?;
                Some((v, pin, present, None))
            }
        }
    }

    /// The piece of the client in `slot` that the client position `v` is
    /// on, when that client is cut in two, and `v` moved into it.
    fn piece_at(&self, slot: usize, v: (i32, i32)) -> (Option<Piece>, (i32, i32)) {
        match self.cuts.get(slot).copied().flatten() {
            Some(pieces) => {
                let (piece, v) = layout::piece_at(&pieces, v);
                (Some(piece), v)
            }
            None => (None, v),
        }
    }

    /// Whether the cursor went to the session it is on ahead of the hub.
    fn is_ahead(&self) -> bool {
        matches!(&self.mode, Mode::Remote(r) if self.live.is_ahead(r.id))
    }

    /// Reads which clients are connected if that changed, and comes back to the
    /// server if the client the cursor is on is gone, or the server's session
    /// is locked (see [`Engine::check_lock`]). When the same client
    /// connected again in its place, the cursor stays and goes over to the
    /// new session; to the client's other connection only once no button is
    /// held, while the one it is on can still take input.
    fn check_live(&mut self, out: &mut Vec<Out>) {
        self.check_lock(out);
        if self.live.generation() == self.seen.0 && (!self.waits || self.held_buttons != 0) {
            return;
        }
        let was_ahead = self.is_ahead();
        self.take_live(self.live.generation());
        self.waits = false;
        let ahead = self.is_ahead();
        if was_ahead && !ahead {
            // The hub caught up in between: what was read may be from before it
            // put in there who gets the input.
            self.take_live(self.live.generation());
        }
        if let Mode::Remote(r) = self.mode {
            match self.seen.1.get(r.slot).copied().flatten() {
                Some(p) if p.id == r.id => {}
                // Just carried a drag to the client's user's Floe: the hub
                // gives it the input as it hears of the drag.
                Some(_) if ahead => {}
                Some(p) if self.live.succeeds(r.id, p.id) => {
                    self.waits = self.held_buttons != 0
                        && self.live.takes_along(r.id, p.id)
                        && self.live.can(r.id);
                    if !self.waits {
                        self.hand_over(r, p, out);
                    }
                }
                _ => self.leave(LeaveReason::Gone, out),
            }
        }
    }

    /// Moves the cursor from the session in `r` to `to`, of the same
    /// client: one connected again, or its other connection, whose turn it
    /// is to inject. `to` is entered where the cursor was, within its
    /// screen. What was held down stays with the older session, and the
    /// releases of it are swallowed, as when crossing to another client;
    /// the older session, if it is still there, hears that the input goes
    /// elsewhere (`Msg::Turn`) rather than a `Leave`, the cursor being
    /// still on its screen. Between the two connections of a client whose
    /// input helper takes its input, what is held stays down and goes along
    /// ([`HelperNote::Kept`]), but for the buttons of a drag carried there.
    fn hand_over(&mut self, mut r: Remote, to: Present, out: &mut Vec<Out>) {
        self.late_drag = None;
        self.cancel_carried(out);
        let mut again = Vec::new();
        if self.live.takes_along(r.id, to.id) {
            self.let_go_of_drag(out);
            out.push(Out::Send(Msg::Helper(HelperNote::Kept)));
        } else {
            // What is typed next is typed with these, here as there.
            let of = |code| MODIFIERS.iter().any(|(_, m)| m.contains(&code));
            let with = |h: &&Held| h.code.is_some_and(of);
            again.extend(self.held_keys.iter().filter(with).copied());
            self.release_held(true, out);
            (self.orphan_keys).retain(|vk| !again.iter().any(|h| h.vk == *vk));
            out.push(Out::Send(Msg::Turn { mine: false }));
        }
        let v = (
            r.v.0.clamp(0, (to.size.w - 1).max(0)),
            r.v.1.clamp(0, (to.size.h - 1).max(0)),
        );
        let (piece, v) = self.piece_at(r.slot, v);
        out.push(Out::Target(to.id));
        out.push(Out::Send(Msg::Enter { x: v.0, y: v.1 }));
        for held in again {
            if let Some(code) = held.code {
                out.push(Out::Send(Msg::Key { code, down: true }));
            }
            self.held_keys.push(held);
        }
        self.remote.set_on(Some(to.id));
        r.id = to.id;
        r.size = to.size;
        r.v = v;
        r.frac = (0, 0);
        r.piece = piece;
        if r.slot == r.root {
            r.root_size = to.size;
            r.root_v = v;
            r.root_piece = piece;
        }
        self.mode = Mode::Remote(r);
    }

    /// The local cursor moved, to `near` an edge on each side or not
    /// ([`dnd::source::near_edges`]), which is asked for only while a drag may
    /// be on its way there.
    pub fn on_drag_near(&self, near: impl FnOnce() -> [bool; 4]) {
        if self.local_buttons != 0
            && !self.is_remote()
            && let Some(d) = &self.drag
        {
            d.moved(near());
        }
    }

    /// The local cursor moved; `hits` are the clients it may enter where it is
    /// (see [`layout::probe`]). Returns true to swallow the event.
    ///
    /// With a button held the cursor stays on the server (moving a window or
    /// selecting text there), except while the drag source reports a file
    /// drag over the edge: then the drag goes over to the client too, also
    /// one reported only after this move ([`Engine::files_told`]). The
    /// button of a drag that came over from a client and is not let go yet
    /// does not hold the cursor either: that drag goes on to the client,
    /// relayed as one from a client to another, and its button-up there is
    /// that client's drop. Neither goes over once it was called off here
    /// (see [`DragOver`]). While the server's session is locked the cursor
    /// does not go over.
    pub fn on_local_move(&mut self, hits: &[Entry], out: &mut Vec<Out>) -> bool {
        let was_remote = self.is_remote();
        self.check_live(out);
        if was_remote {
            return true;
        }
        self.held_at_edge = false;
        self.look_at_buttons(!hits.is_empty());
        if hits.is_empty() || self.locked() {
            return false;
        }
        let file_drag = self.file_drag();
        let sinking = if self.drag_over.is_some() {
            0
        } else {
            self.sink_buttons & self.local_buttons
        };
        if self.local_buttons & !sinking != 0 && !file_drag {
            self.held_at_edge = true;
            return false;
        }
        if !self.may_cross() {
            return false;
        }
        for hit in hits {
            let Some((v, pin, present, piece)) = self.entry_point(hit) else {
                continue;
            };
            let dragged = if file_drag {
                match self.drag.as_ref().and_then(|d| d.cross()) {
                    Some(m) => Some(m),
                    // The files cannot go: neither does the cursor.
                    None => return false,
                }
            } else {
                None
            };
            let carries = dragged.is_some() || (sinking != 0 && self.sink_copy.is_some());
            let id = if carries {
                self.drags_session(hit.slot, present.id)
            } else {
                present.id
            };
            self.mode = Mode::Remote(Remote {
                slot: hit.slot,
                id,
                size: present.size,
                v,
                frac: (0, 0),
                pin,
                border: hit.border,
                root: hit.slot,
                root_size: present.size,
                root_v: v,
                root_side: hit.side,
                piece,
                root_piece: piece,
                stopped_at: None,
            });
            out.push(Out::Target(id));
            out.push(Out::Entered {
                client: v,
                server: pin,
            });
            self.mute(match self.crossing().cross {
                Cross::Held(keys) => Some(keys),
                _ => None,
            });
            self.remote.set_on(Some(id));
            if let Some(d) = &self.drag {
                d.set_away(true);
            }
            // Leaving calls a drop that waits off.
            self.sink_dropped = 0;
            let carried_on = match (&dragged, sinking) {
                (None, 1..) => self.sink_copy.take(),
                _ => None,
            };
            if sinking != 0 {
                // The sink lets go of its drag at the Enter (calls it off,
                // or hands it on when it goes on to the client), then of
                // what it put in down for these buttons.
                self.sink_buttons &= !sinking;
                self.local_buttons &= !sinking;
                if carried_on.is_none() {
                    self.orphan_buttons |= sinking;
                }
                for button in BUTTON_LEFT..=BUTTON_FORWARD {
                    if sinking & bit(button) != 0 {
                        out.push(Out::SinkUp(button));
                    }
                }
            }
            if let Some((id, names)) = carried_on {
                // Before the sink hears of the Enter.
                self.remote.carry_on(id);
                self.carry_drag(
                    Msg::DragFiles {
                        transfer_id: id,
                        names: names.clone(),
                    },
                    sinking,
                    out,
                );
                self.relayed = Some((id, names));
                return true;
            }
            match dragged {
                Some(m) => self.carry_own(m, out),
                None if self.local_buttons == 0
                    && sinking == 0
                    && self.drag_over.is_none()
                    && self.drag.is_some() =>
                {
                    self.late_drag = Some(Instant::now() + LATE);
                    self.late_up = None;
                    self.unsent = true;
                }
                None => {}
            }
            return true;
        }
        false
    }

    /// The local buttons that hold the drag the source reports. A source
    /// may report a drag whose button the capture did not see go down (it
    /// does not see local buttons): that is the left one.
    fn dragging_buttons(&self) -> u32 {
        if self.local_buttons == 0 {
            bit(BUTTON_LEFT)
        } else {
            self.local_buttons
        }
    }

    /// Sends `drag` (`Msg::DragFiles`), then presses on the client the
    /// buttons `held` for it, which go up there later: the client readies
    /// its drag before the press.
    fn carry_drag(&mut self, drag: Msg, held: u32, out: &mut Vec<Out>) {
        self.own = None;
        out.push(Out::Send(drag));
        for button in BUTTON_LEFT..=BUTTON_FORWARD {
            if held & bit(button) != 0 {
                out.push(Out::Send(Msg::Button { button, down: true }));
            }
        }
        self.held_buttons |= held;
        self.drag_buttons = held;
        self.local_buttons &= !held;
    }

    /// Carries `drag`, the `Msg::DragFiles` of the drag the source here
    /// reports, with the buttons that hold it.
    fn carry_own(&mut self, drag: Msg, out: &mut Vec<Out>) {
        let own = match &drag {
            Msg::DragFiles { transfer_id, names } => Some((*transfer_id, names.clone())),
            _ => None,
        };
        self.own_buttons = self.local_buttons;
        self.carry_drag(drag, self.dragging_buttons(), out);
        self.own = own;
    }

    /// A file drag the source reported just after a crossing in which no
    /// button was seen: carried over now, as if it had been there before
    /// (its press is the left button's). Only before any button went down
    /// on the client and within [`LATE`]. One whose button went up meanwhile
    /// drops where that was, and the cursor goes on from where it is.
    fn carry_late_drag(&mut self, out: &mut Vec<Out>) {
        let Some(until) = self.late_drag else {
            return;
        };
        let Mode::Remote(r) = self.mode else {
            self.late_drag = None;
            return;
        };
        if Instant::now() > until || (self.held_buttons != 0 && self.late_up.is_none()) {
            self.late_drag = None;
            if self.late_up.is_some() {
                self.end_unsent();
            }
            return;
        }
        if !self.drag.as_ref().is_some_and(|d| d.file_drag()) {
            return;
        }
        self.late_drag = None;
        let up = self.late_up;
        let went_on = up.filter(|u| (u.v, u.frac) != (r.v, r.frac));
        if let Some(why) = up.and_then(|u| self.no_late_drop(u, r)) {
            log!("file drag: let go before its files were known, and not dropped: {why}");
            self.end_unsent();
            return;
        }
        let Some(m) = self.drag.as_ref().and_then(|d| d.cross()) else {
            return;
        };
        self.late_up = None;
        self.unsent = false;
        self.to_drags_session(out);
        if let Some(u) = went_on {
            out.push(Out::Motion(u.v.0, u.v.1, u.frac));
        }
        self.carry_own(m, out);
        if up.is_some() {
            self.on_button(BUTTON_LEFT, false, out);
        }
        if let (Some(_), Mode::Remote(r)) = (went_on, self.mode) {
            out.push(Out::Motion(r.v.0, r.v.1, r.frac));
        }
    }

    /// A drag let go on the client does not go over any more: the system here
    /// did not see its button-up, and has to end it. Told at once, for its
    /// drop target to be there when the cursor comes back.
    fn end_unsent(&mut self) {
        self.late_up = None;
        if std::mem::take(&mut self.unsent)
            && let Some(d) = &self.drag
        {
            d.end_unsent();
        }
    }

    /// Why a drag let go as `up` says cannot drop there any more, with the
    /// cursor as in `r`.
    fn no_late_drop(&self, up: LateUp, r: Remote) -> Option<&'static str> {
        let near = |a: i32, b: i32| a.abs_diff(b) <= LATE_DROP;
        if up.input_since {
            Some(
                "a key, button or wheel went to the client since, and may have changed what is there",
            )
        } else if !(near(up.v.0, r.v.0) && near(up.v.1, r.v.1))
            && !self.live.takes_places(self.live.drags_by(r.id))
        {
            Some("the cursor went on, and this client does not take where a button went up")
        } else {
            None
        }
    }

    /// A key, button or wheel goes to the client.
    fn late_input(&mut self) {
        if let Some(up) = &mut self.late_up {
            up.input_since = true;
        }
    }

    /// The files thrown over a side of a client (see [`Thrown`]) come after
    /// the cursor once it is over and they are reported, whichever is last:
    /// they are dropped where it is now.
    fn carry_thrown(&mut self, out: &mut Vec<Out>) {
        let Some(t) = self.thrown else {
            return;
        };
        if Instant::now() > t.until || self.locked() {
            self.throw_over();
            return;
        }
        if !t.over {
            return;
        }
        let Some(names) = self.remote.take_thrown(false) else {
            return;
        };
        self.thrown = None;
        let (id, held) = (clip::files::copy_id(), bit(t.button));
        if let Mode::Remote(_) = self.mode {
            self.to_drags_session(out);
            let Mode::Remote(r) = self.mode else {
                return;
            };
            if r.id == t.session {
                return;
            }
            out.push(Out::Target(t.session));
            out.push(Out::Send(Msg::DragSend { transfer_id: id }));
            out.push(Out::Target(r.id));
            self.carry_drag(
                Msg::DragFiles {
                    transfer_id: id,
                    names: names.clone(),
                },
                held,
                out,
            );
            self.relayed = Some((id, names));
        } else {
            // What goes to a client still goes to the one just left.
            out.push(Out::Send(Msg::DragSend { transfer_id: id }));
            self.start_sink(id, names, held, out);
        }
        self.on_button(t.button, false, out);
    }

    /// Nothing thrown is waited for any more.
    fn throw_over(&mut self) {
        if self.thrown.take().is_some() {
            self.remote.take_thrown(true);
        }
    }

    /// The server's sink takes over the drag of copy `id`, which came from a
    /// client with the cursor, `buttons` held.
    fn start_sink(&mut self, id: u64, names: Vec<String>, buttons: u32, out: &mut Vec<Out>) {
        self.sink_copy = Some((id, names.clone()));
        out.push(Out::SinkStart { id, names, buttons });
        self.local_buttons |= buttons;
        self.sink_buttons = buttons;
        self.sink_dropped = 0;
        self.sink_clicks &= !buttons;
    }

    /// The buttons held here for a file drag that came over from a client
    /// (bit `n`: button `n`): it goes on with the cursor until each goes up.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn sink_held(&self) -> u32 {
        match self.is_remote() {
            true => 0,
            false => self.sink_buttons & self.local_buttons,
        }
    }

    /// Those buttons went up, which the capture did not see: as it seen now.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn sink_went_up(&mut self, out: &mut Vec<Out>) {
        let held = self.sink_held();
        for button in BUTTON_LEFT..=BUTTON_FORWARD {
            if held & bit(button) != 0 {
                self.on_button(button, false, out);
            }
        }
    }

    /// The session a drag goes to on the client in `slot`, whose input goes
    /// to session `id`; the cursor goes there with it.
    fn drags_session(&self, slot: usize, id: u64) -> u64 {
        let to = self.live.drags_by(id);
        if to != id {
            self.live.go_ahead(slot, to);
        }
        to
    }

    /// The cursor is on a client whose drags go to its other connection
    /// (see [`Live::set_drags_by`]): it goes over to that one.
    fn to_drags_session(&mut self, out: &mut Vec<Out>) {
        let Mode::Remote(r) = self.mode else {
            return;
        };
        let id = self.drags_session(r.slot, r.id);
        if id != r.id
            && let Some(p) = self.seen.1.get(r.slot).copied().flatten()
        {
            self.hand_over(r, Present { id, ..p }, out);
        }
    }

    /// The cursor leaves the client with the carried drag's button still
    /// held: the client is told to call the drag off before that button
    /// goes up, so the button-up does not drop.
    fn cancel_carried(&mut self, out: &mut Vec<Out>) {
        if self.drag_buttons == 0 {
            return;
        }
        let id = self
            .relayed
            .as_ref()
            .map(|r| r.0)
            .or_else(|| self.drag.as_ref().and_then(|d| d.local()));
        if let Some(id) = id {
            out.push(Out::Send(Msg::DragCancel { transfer_id: id }));
        }
    }

    /// The cursor comes back with the server's own drag: it goes on here.
    /// Returns the buttons seen held for it, whose button-up is the system's.
    fn own_goes_on(&mut self) -> u32 {
        let held = self.drag_buttons & self.held_buttons;
        let on = self.own.is_some() && held != 0 && self.drag.as_ref().is_some_and(|d| d.goes_on());
        self.back_buttons = if on { held & self.own_buttons } else { 0 };
        self.back_buttons
    }

    /// The buttons the server's own drag came back with (bit `n` for button
    /// `n`), and whether they are down still: once, and only while the cursor
    /// is on the server. For a capture that has the system let go of them as
    /// the drag goes over.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn take_back_buttons(&mut self) -> Option<(u32, bool)> {
        let buttons = std::mem::take(&mut self.back_buttons);
        (buttons != 0 && !self.is_remote()).then_some((buttons, self.local_buttons & buttons != 0))
    }

    /// The server's own drag carried to the client was called off on the
    /// server, by an Escape its desktop came to only after the crossing: the
    /// client calls it off too, and the button held drops nothing there.
    fn end_called_off(&mut self, out: &mut Vec<Out>) {
        if self.is_remote() && self.own.is_some() && self.drag_buttons != 0 {
            self.cancel_carried(out);
            self.let_go_of_drag(out);
        }
    }

    /// The carried drag is over here: its buttons went up, or they are let
    /// go on the way out.
    fn end_drag(&mut self) {
        self.drag_buttons = 0;
        self.own = None;
        if self.relayed.take().is_some() {
            return;
        }
        if let Some(d) = &self.drag {
            d.end_local();
        }
    }

    /// Whether the key of `vk` went down on the client and not up yet. `None`
    /// for one neither the client nor the server's own system has down, its
    /// press having been swallowed: that of the hotkey.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn key_on_client(&self, vk: u32, scan: u32, extended: bool) -> Option<bool> {
        let bit = keymap::to_evdev(vk, scan, extended).map_or(0, key_bit);
        match self.held_keys.iter().any(|h| h.vk == vk) {
            true => Some(true),
            false => (self.kept & bit == 0).then_some(false),
        }
    }

    /// Relative motion from Raw Input.
    ///
    /// With a button held on the client the cursor stays there (moving a
    /// window or selecting text), except while that client reports a file
    /// drag over the side it goes out by: then the drag goes over to the
    /// server or the next client too. A drag relayed to the client from
    /// another one goes on with the cursor the same way while its button
    /// is held, as the same copy: the client lets go of its drag of it
    /// (told `DragCancel`, which the hub takes for the hand-on, see
    /// [`RemoteDrag::hand_on`]) and the server or the next client drags it
    /// on. A drag from the source here goes on to the next client the same
    /// way, its local drag living on; back on the server it goes on as that.
    pub fn on_raw_motion(&mut self, dx: i32, dy: i32, out: &mut Vec<Out>) {
        self.on_fine_motion(
            dx.saturating_mul(SUBPIXELS),
            dy.saturating_mul(SUBPIXELS),
            out,
        );
    }

    /// [`Engine::on_raw_motion`] for a move in 1/[`SUBPIXELS`] of a pixel.
    /// The cursor on the client goes to fractions of a pixel too: where it
    /// stops at a border or goes over to another screen, at the whole pixel.
    pub fn on_fine_motion(&mut self, dx: i32, dy: i32, out: &mut Vec<Out>) {
        self.check_live(out);
        self.carry_late_drag(out);
        let Mode::Remote(r) = self.mode else {
            return;
        };
        let moved = (dx, dy);
        let (dx, dy) = self.scaled(r.slot, r.v, dx, dy);
        if dx != 0 || dy != 0 {
            let stride = |moved: i32, scaled: i32| match scaled {
                0 => 1.0,
                _ => (moved as f32 / scaled as f32).abs(),
            };
            self.stride = (stride(moved.0, dx), stride(moved.1, dy));
            self.step(r, dx, dy, out);
            self.stride = (1.0, 1.0);
            self.carry_thrown(out);
        }
    }

    /// Moves the cursor on the client by this much of its screen, in
    /// 1/[`SUBPIXELS`] of a pixel.
    fn step(&mut self, mut r: Remote, dx: i32, dy: i32, out: &mut Vec<Out>) {
        let (whole, frac) = fine_step(r.v, r.frac, dx, dy);
        // How far past `at` the cursor is: none on an axis it stopped on.
        let keep = |at: i32, whole: i64, f: u8| if i64::from(at) == whole { f } else { 0 };
        let past = |at: (i32, i32)| (keep(at.0, whole.0, frac.0), keep(at.1, whole.1, frac.1));
        let by = |whole: i64, v: i32| {
            (whole - i64::from(v)).clamp(i32::MIN.into(), i32::MAX.into()) as i32
        };
        let (dx, dy) = (by(whole.0, r.v.0), by(whole.1, r.v.1));
        let step = match r.piece {
            None => edge::step(r.size, r.v, dx, dy),
            Some(piece) => match edge::step(piece.size(), piece.to_piece(r.v), dx, dy) {
                Step::Same => Step::Same,
                Step::Move(x, y) => {
                    let (x, y) = piece.to_client((x, y));
                    Step::Move(x, y)
                }
                Step::Cross(side, at) => Step::Cross(side, piece.to_client(at)),
            },
        };
        let (side, at) = match step {
            Step::Same => {
                if frac != r.frac {
                    self.moved(r, r.v, frac, out);
                }
                return;
            }
            Step::Move(x, y) => {
                self.moved(r, (x, y), frac, out);
                return;
            }
            Step::Cross(side, at) => (side, at),
        };
        let hop = match r.piece {
            Some(piece) if side == piece.door => Hop::Server,
            piece => layout::hop(&self.plan, &self.seen.1, r.slot, side, at, piece.is_some()),
        };
        let hop = if self.may_hop(r.slot, hop) {
            hop
        } else {
            Hop::Stay
        };
        let mut next = match hop {
            Hop::Stay => {
                if at != r.v || past(at) != r.frac {
                    self.moved(r, at, past(at), out);
                }
                return;
            }
            Hop::Server => None,
            Hop::Client { slot, .. } => match self.seen.1.get(slot).copied().flatten() {
                Some(next) => Some(next),
                None => return,
            },
        };
        let dragged = if self.held_buttons != 0 && self.drag_buttons == 0 {
            let over = self.remote.cross(r.id, side);
            match over.filter(|_| !self.remote_off) {
                Some(names) => Some((clip::files::copy_id(), names)),
                None => {
                    if at != r.v || past(at) != r.frac {
                        self.moved(r, at, past(at), out);
                    }
                    if let Mode::Remote(r) = &mut self.mode {
                        r.stopped_at = Some(side);
                    }
                    return;
                }
            }
        } else {
            None
        };
        // Over that side it goes after the cursor, over another it stays.
        match &mut self.thrown {
            Some(t) if !t.over && (t.session, t.side) == (r.id, side) => t.over = true,
            Some(_) => self.throw_over(),
            None => {}
        }
        let handed = match &self.relayed {
            Some((id, names)) if self.drag_buttons != 0 => Some((*id, names.clone())),
            _ => None,
        };
        let carries =
            dragged.is_some() || handed.is_some() || (self.own.is_some() && self.drag_buttons != 0);
        if carries
            && let Hop::Client { slot, .. } = hop
            && let Some(n) = &mut next
        {
            n.id = self.drags_session(slot, n.id);
        }
        if let Some((id, _)) = &handed {
            // Before the hub hears of the `DragCancel` below.
            self.remote.hand_on(*id, next.map(|n| n.id));
        }
        match hop {
            Hop::Stay => {}
            Hop::Server => {
                let over = |whole: i64, frac: u8, at: i32| {
                    ((whole - i64::from(at)) as f32 + f32::from(frac) / SUBPIXELS as f32).abs()
                };
                let past = match side {
                    Side::Left | Side::Right => over(whole.0, frac.0, at.0) * self.stride.0,
                    Side::Top | Side::Bottom => over(whole.1, frac.1, at.1) * self.stride.1,
                };
                r.v = at;
                if r.slot == r.root {
                    r.root_v = at;
                    r.root_piece = r.piece;
                }
                self.mode = Mode::Remote(r);
                let Some((id, names)) = dragged.clone().or(handed) else {
                    self.come_back(side, past, out);
                    return;
                };
                let buttons = self.held_buttons;
                if dragged.is_some() {
                    out.push(Out::Send(Msg::DragSend { transfer_id: id }));
                }
                self.come_back(side, past, out);
                self.start_sink(id, names, buttons, out);
            }
            Hop::Client { slot, v } => {
                let Some(next) = next else {
                    return;
                };
                let (piece, v) = self.piece_at(slot, v);
                let carried = self.held_buttons;
                if let Some((id, _)) = &dragged {
                    out.push(Out::Send(Msg::DragSend { transfer_id: *id }));
                }
                let own = self.own.clone().filter(|_| self.drag_buttons != 0);
                if let Some((id, _)) = &own {
                    self.remote.hand_on(*id, Some(next.id));
                }
                self.cancel_carried(out);
                if own.is_some() {
                    self.drag_buttons = 0;
                }
                self.release_held(true, out);
                out.push(Out::Send(Msg::Leave));
                out.push(Out::Target(next.id));
                out.push(Out::Send(Msg::Enter { x: v.0, y: v.1 }));
                self.remote.set_on(Some(next.id));
                r.slot = slot;
                r.id = next.id;
                r.size = next.size;
                r.v = v;
                r.frac = (0, 0);
                r.piece = piece;
                r.stopped_at = None;
                if slot == r.root {
                    r.root_v = v;
                    r.root_piece = piece;
                }
                self.mode = Mode::Remote(r);
                if let Some((id, names)) = own {
                    self.orphan_buttons &= !carried;
                    self.carry_drag(
                        Msg::DragFiles {
                            transfer_id: id,
                            names: names.clone(),
                        },
                        carried,
                        out,
                    );
                    self.own = Some((id, names));
                } else if let Some((id, names)) = dragged.or(handed) {
                    self.orphan_buttons &= !carried;
                    self.carry_drag(
                        Msg::DragFiles {
                            transfer_id: id,
                            names: names.clone(),
                        },
                        carried,
                        out,
                    );
                    self.relayed = Some((id, names));
                }
            }
        }
    }

    /// Whether the cursor may go by `hop` at a border of the client in
    /// `slot`. To the server no key has to be held. With only the hotkey to
    /// move it and none set, it still goes back: nothing else would bring it.
    fn may_hop(&mut self, slot: usize, hop: Hop) -> bool {
        let c = self.crossing();
        match (c.cross, hop) {
            (_, Hop::Stay) | (Cross::Free, _) | (Cross::Held(_), Hop::Server) => true,
            (Cross::Held(keys), Hop::Client { .. }) => self.holds(keys),
            (Cross::HotkeyOnly, _) if c.next_screen.is_some() => false,
            (Cross::HotkeyOnly, Hop::Server) => true,
            (Cross::HotkeyOnly, Hop::Client { slot: to, .. }) => self.plan.parent(slot) == Some(to),
        }
    }

    fn moved(&mut self, mut r: Remote, to: (i32, i32), frac: Frac, out: &mut Vec<Out>) {
        // Along that side it stays there.
        r.stopped_at = r.stopped_at.filter(|side| match side {
            Side::Left | Side::Right => to.0 == r.v.0,
            Side::Top | Side::Bottom => to.1 == r.v.1,
        });
        r.v = to;
        r.frac = frac;
        if r.slot == r.root {
            r.root_v = to;
        }
        self.mode = Mode::Remote(r);
        out.push(Out::Motion(to.0, to.1, frac));
    }

    /// Key event from the low-level hook. Returns true to swallow it.
    pub fn on_key(
        &mut self,
        vk: u32,
        scan: u32,
        extended: bool,
        down: bool,
        out: &mut Vec<Out>,
    ) -> bool {
        self.check_live(out);
        let code = if keymap::is_fake_shift(scan, extended) {
            None
        } else {
            keymap::to_evdev(vk, scan, extended)
        };
        if down && (vk == keymap::VK_ESCAPE || code == Some(KEY_ESC)) {
            self.escape();
        }
        let Some(code) = code else {
            return self.on_plain_key(vk, scan, extended, down, out);
        };
        let swallow = match self.on_combo_key(code, down, out) {
            Some(swallow) => swallow,
            None => self.on_plain_key(vk, scan, extended, down, out),
        };
        let bit = key_bit(code);
        self.kept &= !bit;
        if down && swallow {
            self.kept |= bit;
        }
        if down {
            if !swallow {
                self.local_down |= bit;
            }
            return swallow;
        }
        let local = self.local_down & bit != 0;
        self.local_down &= !bit;
        swallow && !local
    }

    /// [`Engine::on_key`] for a key that is not one of the hotkey or held
    /// for the cursor to go over.
    fn on_plain_key(
        &mut self,
        vk: u32,
        scan: u32,
        extended: bool,
        down: bool,
        out: &mut Vec<Out>,
    ) -> bool {
        if !self.is_remote() {
            return false;
        }
        if vk == keymap::VK_SCROLL {
            if down {
                self.leave(LeaveReason::ScrollLock, out);
            }
            return true;
        }
        if keymap::is_fake_shift(scan, extended) {
            return true;
        }
        if let Some(i) = self.orphan_keys.iter().position(|&k| k == vk) {
            if !down {
                self.orphan_keys.remove(i);
            }
            return true;
        }
        let pos = self.held_keys.iter().position(|h| h.vk == vk);
        if down {
            self.late_input();
            // A press of a key already down is the system's auto repeat: it is
            // sent again. A Windows client passes it on, since nothing repeats
            // injected keys there; Linux and macOS clients drop it and let the
            // desktop repeat.
            let code = match pos {
                Some(i) => self.held_keys[i].code,
                None => {
                    let code = keymap::to_evdev(vk, scan, extended);
                    self.held_keys.push(Held { vk, code });
                    code
                }
            };
            if let Some(code) = code {
                out.push(Out::Send(Msg::Key { code, down: true }));
            }
            return true;
        }
        match pos {
            Some(i) => {
                let held = self.held_keys.remove(i);
                if let Some(code) = held.code {
                    out.push(Out::Send(Msg::Key { code, down: false }));
                }
                true
            }
            // Pressed before entering: let the local system see the release.
            None => false,
        }
    }

    /// Key event that already carries a Linux evdev code, the code the client
    /// takes (Linux capture). Returns true to swallow it.
    #[cfg(any(not(windows), test))]
    pub fn on_evdev_key(&mut self, code: u32, down: bool, out: &mut Vec<Out>) -> bool {
        self.check_live(out);
        if down && code == KEY_ESC {
            self.escape();
        }
        if let Some(swallow) = self.on_combo_key(code, down, out) {
            return swallow;
        }
        if !self.is_remote() {
            return false;
        }
        if code == KEY_SCROLLLOCK {
            if down {
                self.leave(LeaveReason::ScrollLock, out);
            }
            return true;
        }
        let held = EVDEV_HELD | code;
        if let Some(i) = self.orphan_keys.iter().position(|&k| k == held) {
            if !down {
                self.orphan_keys.remove(i);
            }
            return true;
        }
        let pos = self.held_keys.iter().position(|h| h.vk == held);
        match (down, pos) {
            (true, None) => {
                self.held_keys.push(Held {
                    vk: held,
                    code: Some(code),
                });
                out.push(Out::Send(Msg::Key { code, down: true }));
                true
            }
            // Auto repeat: sent again, as in `on_key`.
            (true, Some(_)) => {
                out.push(Out::Send(Msg::Key { code, down: true }));
                true
            }
            (false, Some(i)) => {
                self.held_keys.remove(i);
                out.push(Out::Send(Msg::Key { code, down: false }));
                true
            }
            // Pressed before entering: let the local system see the release.
            (false, None) => false,
        }
    }

    /// Mouse button from the low-level hook (`BUTTON_*`). Returns true to swallow it.
    pub fn on_button(&mut self, button: u8, down: bool, out: &mut Vec<Out>) -> bool {
        self.check_live(out);
        self.carry_late_drag(out);
        self.carry_thrown(out);
        if down {
            self.throw_over();
        }
        if !(BUTTON_LEFT..=BUTTON_FORWARD).contains(&button) {
            return self.is_remote();
        }
        let b = bit(button);
        if !self.is_remote() {
            if self.sink_dropped != 0 && !self.drag.as_ref().is_some_and(|d| d.sinking()) {
                self.sink_dropped = 0;
            }
            if down {
                let others = self.local_buttons & !b;
                if others == 0 {
                    self.drag_over = None;
                } else if self.second_button_ends && others & !self.sink_buttons != 0 {
                    self.drag_over = Some(DragOver::CalledOff);
                }
                self.local_buttons |= b;
                if let Some(d) = &self.drag {
                    d.button_down();
                }
            } else {
                // Not for the button of a drag that came from a client: its
                // press was not seen here, and the next one may not be.
                if self.sink_buttons & b == 0 {
                    if self.local_buttons == b {
                        self.drag_over = Some(DragOver::Up);
                    } else if button == BUTTON_LEFT {
                        self.drag_over = Some(DragOver::CalledOff);
                    }
                }
                self.local_buttons &= !b;
                // A click of another button does not end the wait of a drag
                // that rests there.
                self.held_at_edge &= self.local_buttons != 0;
                if self.local_buttons == 0
                    && let Some(d) = &self.drag
                {
                    d.buttons_up();
                }
                if self.sink_buttons & b != 0 {
                    self.sink_buttons &= !b;
                    self.sink_dropped |= b;
                    out.push(Out::SinkUp(button));
                    return true;
                }
                if self.sink_clicks & b != 0 {
                    self.sink_clicks &= !b;
                    return true;
                }
            }
            if self.sink_dropped & b != 0 {
                if down {
                    self.sink_clicks |= b;
                    self.waiting_click = true;
                }
                return true;
            }
            return false;
        }
        if self.orphan_buttons & b != 0 {
            if !down {
                self.orphan_buttons &= !b;
            }
            return true;
        }
        if down {
            self.late_input();
            if self.held_buttons == 0 {
                self.remote.pressed();
                self.remote_off = false;
            }
            self.held_buttons |= b;
            // What is dragged from now on was not stopped yet.
            if let Mode::Remote(r) = &mut self.mode {
                r.stopped_at = None;
            }
            out.push(Out::Send(Msg::Button { button, down }));
            return true;
        }
        if self.held_buttons & b != 0 {
            self.held_buttons &= !b;
            if let Mode::Remote(Remote {
                id,
                stopped_at: Some(side),
                ..
            }) = self.mode
                && self.held_buttons == 0
                && self.drag_buttons == 0
                && !self.remote_off
            {
                self.remote.throw(id, side);
                self.thrown = Some(Thrown {
                    session: id,
                    side,
                    button,
                    until: Instant::now() + LATE_DRAG,
                    over: false,
                });
            }
            out.push(Out::Send(Msg::Button { button, down }));
            if self.drag_buttons & b != 0 {
                self.drag_buttons &= !b;
                if self.drag_buttons == 0 {
                    self.end_drag();
                }
            }
            return true;
        }
        self.local_buttons &= !b;
        // Maybe of a drag the source has yet to report.
        if let (Mode::Remote(r), true, BUTTON_LEFT) = (&self.mode, self.unsent, button) {
            if self.late_drag.is_none() {
                self.end_unsent();
            } else if self.late_up.is_none() {
                self.late_up = Some(LateUp {
                    v: r.v,
                    frac: r.frac,
                    input_since: false,
                });
            }
        }
        false
    }

    /// Wheel in `WHEEL_DELTA` units, positive dy = up, positive dx = right.
    pub fn on_wheel(&mut self, dx: i32, dy: i32, out: &mut Vec<Out>) -> bool {
        self.check_live(out);
        self.carry_late_drag(out);
        if !self.is_remote() {
            return false;
        }
        if dx != 0 || dy != 0 {
            self.late_input();
            out.push(Out::Send(Msg::Wheel { dx, dy }));
        }
        true
    }

    /// Lets go of the buttons of the drag carried to the current client;
    /// their later releases are swallowed.
    fn let_go_of_drag(&mut self, out: &mut Vec<Out>) {
        let held = self.held_buttons & self.drag_buttons;
        for button in BUTTON_LEFT..=BUTTON_FORWARD {
            if held & bit(button) != 0 {
                out.push(Out::Send(Msg::Button {
                    button,
                    down: false,
                }));
            }
        }
        self.orphan_buttons |= held;
        self.held_buttons &= !held;
        if self.drag_buttons != 0 {
            self.end_drag();
        }
    }

    /// Lets go of every key and button held on the current client. With
    /// `orphan`, their later releases are swallowed.
    fn release_held(&mut self, orphan: bool, out: &mut Vec<Out>) {
        for held in self.held_keys.drain(..).rev() {
            if let Some(code) = held.code {
                out.push(Out::Send(Msg::Key { code, down: false }));
            }
            if orphan {
                self.orphan_keys.push(held.vk);
            }
        }
        for button in BUTTON_LEFT..=BUTTON_FORWARD {
            if self.held_buttons & bit(button) != 0 {
                out.push(Out::Send(Msg::Button {
                    button,
                    down: false,
                }));
            }
        }
        if orphan {
            self.orphan_buttons |= self.held_buttons;
        }
        self.held_buttons = 0;
        if self.drag_buttons != 0 {
            self.end_drag();
        }
    }

    /// The input was on another desktop, where the capture does not see keys
    /// and buttons go up (see [`Desktop::look`]): lets go of everything held
    /// on the client, and calls off a drag carried there so its button-up
    /// does not drop. Returns whether anything was held.
    ///
    /// All of it, not only what is up by now: a press the hook swallowed
    /// never gets into the key state Windows keeps, so `GetAsyncKeyState`
    /// has every one of these up. One still down has to be pressed again
    /// (the last key pressed is by its auto repeat), and its release goes on
    /// to the server's own system. No
    /// later release is waited for, not those of [`Engine::release_held`]
    /// either: one that went unseen would swallow the key's next press.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn let_go_unseen(&mut self, out: &mut Vec<Out>) -> bool {
        self.down = 0;
        self.muted = 0;
        self.kept = 0;
        self.hot = None;
        self.held_at_edge = false;
        if !self.is_remote() {
            return false;
        }
        let held = !self.held_keys.is_empty() || self.held_buttons != 0;
        self.late_drag = None;
        self.cancel_carried(out);
        self.release_held(false, out);
        self.orphan_keys.clear();
        self.orphan_buttons = 0;
        held
    }

    /// Goes where the client the cursor is on has its input now, as each
    /// event does first: a button held still brings none, and the side that
    /// hangs, or is gone, may let go of it unless the other one has it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn follow_held(&mut self, out: &mut Vec<Out>) {
        if self.is_remote() && self.held_buttons != 0 {
            self.check_live(out);
        }
    }

    /// Comes back to the server, if remote, while the server's session is
    /// locked or not at the console. Each event does this first; the
    /// capture calls it too when it learns of the lock.
    pub fn check_lock(&mut self, out: &mut Vec<Out>) {
        if self.locked() {
            self.held_at_edge = false;
            self.leave(LeaveReason::Locked, out);
        }
    }

    fn locked(&self) -> bool {
        self.lock.load(Ordering::Relaxed)
    }

    /// Leaves remote mode, if in it, before the capture stops.
    pub fn release(&mut self, out: &mut Vec<Out>) {
        self.leave(LeaveReason::Stopped, out);
    }

    /// Comes back to the server, if remote, with its cursor left at `at`: the
    /// user moves that one, not the client's.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn let_go_at(&mut self, at: (i32, i32), out: &mut Vec<Out>) {
        if self.is_remote() {
            self.leave_to(LeaveReason::Unheld, at, out);
        }
    }

    fn leave(&mut self, reason: LeaveReason, out: &mut Vec<Out>) {
        if let Mode::Remote(r) = self.mode {
            self.leave_to(reason, self.return_point(&r), out);
        }
    }

    /// Comes back to the server over the `side` border of the client, by a
    /// move that goes on `past` it by that many pixels of the server.
    fn come_back(&mut self, side: Side, past: f32, out: &mut Vec<Out>) {
        let Mode::Remote(r) = self.mode else {
            return;
        };
        let at = self.return_point(&r);
        // Not every capture keeps `monitors` up to date.
        let warp = edge::go_on(at, side, past, r.border.monitor, &self.monitors);
        self.leave_to(LeaveReason::Edge, warp, out);
    }

    /// Leaves remote mode, with the local cursor put at `warp`.
    fn leave_to(&mut self, reason: LeaveReason, warp: (i32, i32), out: &mut Vec<Out>) {
        self.late_drag = None;
        if reason != LeaveReason::Edge {
            self.throw_over();
        }
        self.cancel_carried(out);
        let held = match reason {
            LeaveReason::Edge | LeaveReason::Hotkey => self.own_goes_on(),
            _ => 0,
        };
        self.release_held(false, out);
        self.local_buttons |= held;
        self.orphan_keys.clear();
        self.orphan_buttons = 0;
        self.muted = 0;
        self.drag_over = None;
        self.mode = Mode::Local;
        self.remote.set_on(None);
        if self.late_up.is_some() {
            self.end_unsent();
        }
        self.unsent = false;
        if let Some(d) = &self.drag {
            d.set_away(false);
        }
        out.push(Out::Left { reason, warp });
    }

    /// Where the local cursor goes back to from `r`: next to where it is on
    /// the client next to the server it entered. On a client cut in two,
    /// by the piece it was on there: when that is the piece of the other
    /// side of the server, on the server border on that side, the whole
    /// desktop's or the monitor it entered by.
    fn return_point(&self, r: &Remote) -> (i32, i32) {
        let p = &self.plan.placements()[r.root];
        let side = r
            .root_piece
            .map_or(r.root_side, |piece| piece.door.opposite());
        let layout = edge::Layout { side, ..p.layout() };
        let (size, v) = match r.root_piece {
            Some(piece) => (piece.size(), piece.to_piece(r.root_v)),
            None => (r.root_size, r.root_v),
        };
        if side == r.root_side {
            return edge::return_point(layout, r.pin, r.border, size, v);
        }
        let d = r.border.desk;
        let pin = match side {
            Side::Left => (d.left, r.pin.1),
            Side::Right => (d.right - 1, r.pin.1),
            Side::Top => (r.pin.0, d.top),
            Side::Bottom => (r.pin.0, d.bottom - 1),
        };
        let border = Border {
            monitor: d,
            desk: d,
        };
        edge::return_point(layout, pin, border, size, v)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::Side;
    use crate::edge::{Align, Layout, Rect};
    use crate::layout::{Monitors, Placement, Shared};
    use proto::{BUTTON_RIGHT, WHEEL_DELTA};

    const MON: Rect = Rect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    pub(crate) const CLIENT: Size = Size { w: 2560, h: 1440 };
    const ON_MON: Border = Border {
        monitor: MON,
        desk: MON,
    };
    pub(crate) const RIGHT: Layout = Layout {
        side: Side::Right,
        align: Align::Proportional,
        offset: 0,
    };
    const VK_A: u32 = 0x41;
    const VK_LCONTROL: u32 = 0xA2;

    fn shared(placements: Vec<Placement>) -> Shared {
        let plan = Plan::new(placements).unwrap();
        let live = Live::new(plan.len());
        Shared {
            plan: Arc::new(plan),
            live: Arc::new(live),
        }
    }

    /// One unnamed client placed by `layout`, connected as session 1.
    pub(crate) fn single(layout: Layout, client: Size) -> Engine {
        let s = shared(vec![Placement {
            align: layout.align,
            offset: layout.offset,
            ..Placement::unnamed(layout.side)
        }]);
        s.live.set(
            0,
            Some(Present {
                id: 1,
                size: client,
                scale_pct: 100,
                monitors: Monitors::default(),
            }),
        );
        Engine::new(s)
    }

    /// The local cursor at (x, y) on the right border of `MON`, next to slot 0.
    pub(crate) fn hit(x: i32, y: i32) -> [Entry; 1] {
        [Entry {
            slot: 0,
            side: Side::Right,
            at: (x, y),
            border: ON_MON,
        }]
    }

    /// An engine with one client right of the server, entered.
    pub(crate) fn entered() -> (Engine, Vec<Out>) {
        let mut e = single(RIGHT, CLIENT);
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        (e, out)
    }

    #[test]
    fn a_move_that_brings_the_cursor_back_goes_on_from_the_border() {
        let px = |v: i32| v * SUBPIXELS;
        let come = |mut e: Engine, moves: &[(i32, i32)]| {
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            for (x, y) in moves {
                assert!(e.is_remote());
                e.on_fine_motion(*x, *y, &mut out);
            }
            edge_left(&out).unwrap()
        };
        let new = || single(RIGHT, CLIENT);
        // From x 0 on the client, which comes after 1919: 20 pixels back.
        assert_eq!(come(new(), &[(px(-20), 0)]), (1900, 540));
        // Never nearer to the border than it is put by the smallest move.
        for by in 1..=3 {
            assert_eq!(come(new(), &[(px(-by), 0)]), (1917, 540));
        }
        assert_eq!(come(new(), &[(px(-4), 0)]), (1916, 540));
        // Only what is past the border counts.
        assert_eq!(come(new(), &[(px(12), 0), (px(-20), 0)]), (1912, 540));
        // In the pixels of the server, should it go further on the client.
        assert_eq!(come(scaling(CLIENT, 200), &[(px(-20), 0)]), (1900, 540));
        // Within the monitor, short of its other border.
        assert_eq!(come(new(), &[(px(-9000), 0)]), (2, 540));
        // The same where it crosses only with a key held.
        let mut e = new();
        cross_by(&mut e, held("ctrl"));
        e.on_key(VK_LCONTROL, 0x1D, false, true, &mut Vec::new());
        assert_eq!(come(e, &[(px(-20), 0)]), (1900, 540));
        // Not by the hotkey, the lock or the end.
        for reason in [
            LeaveReason::ScrollLock,
            LeaveReason::Locked,
            LeaveReason::Stopped,
        ] {
            let (mut e, _) = entered();
            let mut out = Vec::new();
            e.on_fine_motion(px(50), 0, &mut out);
            e.leave(reason, &mut out);
            let warp = (1917, 540);
            assert_eq!(out.last(), Some(&Out::Left { reason, warp }));
        }
    }

    #[test]
    fn what_went_up_on_another_desktop_is_let_go_of_on_the_client() {
        const VK_LMENU: u32 = 0xA4;
        let (mut e, mut out) = entered();
        out.clear();
        // Ctrl+Alt+Del: the presses are seen, the releases are not.
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_key(VK_LMENU, 0x38, false, true, &mut out));
        assert!(e.on_button(BUTTON_RIGHT, true, &mut out));
        out.clear();
        assert!(e.let_go_unseen(&mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 56,
                    down: false
                }),
                Out::Send(Msg::Key {
                    code: 29,
                    down: false
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_RIGHT,
                    down: false
                }),
            ]
        );
        assert!(e.is_remote(), "the cursor stays on the client");
        out.clear();
        assert!(!e.let_go_unseen(&mut out), "nothing held any more");
        assert!(out.is_empty());
        // The next press of each goes to the client as any other.
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_button(BUTTON_RIGHT, true, &mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 29,
                    down: true
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_RIGHT,
                    down: true
                }),
            ]
        );
    }

    #[test]
    fn a_carried_drag_is_called_off_before_its_unseen_button_up() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        out.clear();
        assert!(e.let_go_unseen(&mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::DragCancel { transfer_id: 100 }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: false
                }),
            ]
        );
        assert_eq!(e.drag_buttons(), 0);
        assert!(e.is_remote());
    }

    #[test]
    fn a_release_unseen_after_crossing_to_another_client_swallows_no_later_press() {
        let (mut e, _s) = row();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        // Over to the next client with the key held: its release is waited
        // for, and goes up on another desktop.
        e.on_raw_motion(1919, 0, &mut out);
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(e.orphan_keys, [VK_A]);
        e.let_go_unseen(&mut out);
        out.clear();
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert_eq!(
            out,
            [Out::Send(Msg::Key {
                code: 30,
                down: true
            })]
        );
    }

    #[test]
    fn nothing_is_let_go_of_while_the_cursor_is_on_the_server() {
        let mut e = single(RIGHT, CLIENT);
        let mut out = Vec::new();
        assert!(!e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(!e.let_go_unseen(&mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn a_trip_to_another_desktop_lets_go_once() {
        // Looked at each second, no switch: never.
        let mut d = Desktop::default();
        let (here, away) = (Some(true), Some(false));
        assert!(!d.look(false, here));
        assert!(!d.look(false, here));
        // Told of both ways.
        assert!(d.look(true, away));
        assert!(!d.look(false, away));
        assert!(!d.look(false, None), "still away");
        assert!(!d.look(true, here), "held since the return");
        assert!(!d.look(false, here));
        // Not told of: seen by the look.
        assert!(d.look(false, away));
        assert!(!d.look(false, here));
        // Back before the switch away was looked at.
        assert!(d.look(true, here));
        assert!(!d.look(false, here));
        // Told of, and where the input is cannot be told.
        assert!(d.look(true, None));
    }

    #[test]
    fn a_cursor_that_cannot_be_read_once_lets_go_of_nothing() {
        let named = |n: &str| InputDesktop::Named(n.into());
        let here = |cursor, input| Desktop::here(cursor, "Default", || input);
        assert_eq!(here(true, InputDesktop::Denied), Some(true));
        assert_eq!(here(false, InputDesktop::Denied), Some(false));
        assert_eq!(here(false, named("Winlogon")), Some(false));
        for input in [named("Default"), named("default"), InputDesktop::Unknown] {
            assert_eq!(here(false, input.clone()), None, "{input:?}");
            let mut d = Desktop::default();
            assert!(!d.look(false, here(false, input.clone())), "{input:?}");
            assert!(!d.look(false, here(false, input)));
            assert!(d.look(false, here(false, InputDesktop::Denied)));
        }
        // Where it can be read, the desktop is not asked for.
        let asked = Desktop::here(true, "Default", || unreachable!("asked for"));
        assert_eq!(asked, Some(true));
    }

    #[test]
    fn lines_logged_in_a_hook_go_to_the_captures_log() {
        let s = shared(vec![Placement {
            split: Some(1),
            ..Placement::unnamed(Side::Right)
        }]);
        let mut e = Engine::new(s.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        crate::log_through(Some(tx));
        s.live.set(
            0,
            Some(Present {
                id: 1,
                size: CLIENT,
                scale_pct: 100,
                monitors: Monitors::default(),
            }),
        );
        let mut out = Vec::new();
        e.on_local_move(&[], &mut out);
        crate::log_through(None);
        let lines: Vec<String> = rx.try_iter().collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("cannot be split at 1"), "{lines:?}");
    }

    #[test]
    fn local_moves_pass_until_the_edge() {
        let mut e = single(RIGHT, CLIENT);
        let mut out = Vec::new();
        assert!(!e.on_local_move(&[], &mut out));
        assert!(!e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(!e.on_wheel(0, WHEEL_DELTA, &mut out));
        e.on_raw_motion(5, 5, &mut out);
        assert!(out.is_empty());
        assert!(!e.is_remote());
    }

    #[test]
    fn enter_then_move_then_leave_at_the_server_side() {
        let (mut e, mut out) = entered();
        assert_eq!(
            out,
            [
                Out::Target(1),
                Out::Entered {
                    client: (0, 720),
                    server: (1919, 540)
                }
            ]
        );
        out.clear();
        assert!(e.on_local_move(&[], &mut out));
        e.on_raw_motion(10, -20, &mut out);
        e.on_raw_motion(0, 0, &mut out);
        e.on_raw_motion(-10, 0, &mut out);
        assert_eq!(
            out,
            [Out::Motion(10, 700, (0, 0)), Out::Motion(0, 700, (0, 0))]
        );
        out.clear();
        e.on_raw_motion(-1, 0, &mut out);
        assert_eq!(
            out,
            [Out::Left {
                reason: LeaveReason::Edge,
                warp: (1917, 525)
            }]
        );
        assert!(!e.is_remote());
    }

    #[test]
    fn a_locked_session_brings_the_cursor_back_and_keeps_it_on_the_server() {
        static LOCK: AtomicBool = AtomicBool::new(false);
        let left = |out: &[Out]| {
            out.iter().any(|o| {
                matches!(
                    o,
                    Out::Left {
                        reason: LeaveReason::Locked,
                        ..
                    }
                )
            })
        };
        // Locked while remote: the next event comes back, and goes no further.
        let (mut e, mut out) = entered();
        e.lock = &LOCK;
        LOCK.store(true, Ordering::Relaxed);
        out.clear();
        assert!(!e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(left(&out), "{out:?}");
        assert!(!out.iter().any(|o| matches!(o, Out::Send(Msg::Key { .. }))));
        assert!(!e.is_remote());
        // The capture learns of the lock: it comes back at once.
        LOCK.store(false, Ordering::Relaxed);
        let (mut e, mut out) = entered();
        e.lock = &LOCK;
        LOCK.store(true, Ordering::Relaxed);
        out.clear();
        e.check_lock(&mut out);
        assert!(left(&out), "{out:?}");
        assert!(!e.is_remote());
        // While locked the cursor does not go over, nor would it.
        out.clear();
        assert!(!e.would_enter(&hit(1919, 540)));
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        e.on_raw_motion(50, 0, &mut out);
        assert!(!e.on_wheel(0, WHEEL_DELTA, &mut out));
        assert!(out.is_empty(), "{out:?}");
        assert!(!e.is_remote());
        // Unlocked, it goes over again.
        LOCK.store(false, Ordering::Relaxed);
        assert!(e.would_enter(&hit(1919, 540)));
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.is_remote());
    }

    #[test]
    fn would_enter_only_where_a_connected_client_takes_the_cursor() {
        let small = Size { w: 1280, h: 720 };
        let layout = Layout {
            side: Side::Right,
            align: Align::Top,
            offset: 300,
        };
        let mut e = single(layout, small);
        assert!(!e.would_enter(&[]));
        assert!(!e.would_enter(&hit(1919, 299)));
        assert!(e.would_enter(&hit(1919, 400)));
        assert!(!e.is_remote());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 400), &mut out));
        assert!(!e.would_enter(&hit(1919, 400)));
    }

    #[test]
    fn would_enter_not_once_the_client_is_gone() {
        let mut e = single(RIGHT, CLIENT);
        let live = e.live.clone();
        assert!(e.would_enter(&hit(1919, 540)));
        live.set(0, None);
        assert!(!e.would_enter(&hit(1919, 540)));
        let mut out = Vec::new();
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
    }

    #[test]
    fn one_to_one_enters_only_next_to_the_client_and_returns_alongside() {
        let small = Size { w: 1280, h: 720 };
        let layout = Layout {
            side: Side::Right,
            align: Align::Top,
            offset: 300,
        };
        let mut e = single(layout, small);
        let mut out = Vec::new();
        assert!(!e.on_local_move(&hit(1919, 299), &mut out));
        assert!(!e.on_local_move(&hit(1919, 1020), &mut out));
        assert!(out.is_empty());
        assert!(!e.is_remote());
        assert!(e.on_local_move(&hit(1919, 400), &mut out));
        assert_eq!(
            out,
            [
                Out::Target(1),
                Out::Entered {
                    client: (0, 100),
                    server: (1919, 400)
                }
            ]
        );
        out.clear();
        e.on_raw_motion(50, 500, &mut out);
        e.on_raw_motion(-60, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Motion(50, 600, (0, 0)),
                Out::Left {
                    reason: LeaveReason::Edge,
                    warp: (1910, 900)
                }
            ]
        );
    }

    #[test]
    fn moves_are_scaled_by_the_client_scale_over_the_source_scale() {
        let (mut e, mut out) = entered();
        e.set_source_scale_pct(150);
        let start = match e.mode {
            Mode::Remote(r) => r.v,
            Mode::Local => panic!("not remote"),
        };
        out.clear();
        // 3 server pixels at 150% are 2 client pixels at 100%; 1 more is
        // kept as a remainder and moves the cursor once 2 have come in.
        e.on_raw_motion(3, 0, &mut out);
        e.on_raw_motion(1, 0, &mut out);
        e.on_raw_motion(1, 0, &mut out);
        let at = match e.mode {
            Mode::Remote(r) => r.v,
            Mode::Local => panic!("not remote"),
        };
        assert_eq!(at, (start.0 + 3, start.1));
    }

    /// Where the virtual cursor is on the client.
    fn at(e: &Engine) -> (i32, i32) {
        match e.mode {
            Mode::Remote(r) => r.v,
            Mode::Local => panic!("not remote"),
        }
    }

    #[test]
    fn moves_are_scaled_by_the_client_size_over_the_server_monitor_size() {
        // A 2560x1600 server monitor and a 2560x1440 client: as far across,
        // nine tenths down.
        let (mut e, _) = entered();
        e.set_source_size(2560, 1600);
        let start = at(&e);
        e.on_raw_motion(100, 100, &mut Vec::new());
        assert_eq!(at(&e), (start.0 + 100, start.1 + 90));
        // The client's size, not its display scale.
        e.set_source_scale_pct(150);
        let start = at(&e);
        e.on_raw_motion(-10, -10, &mut Vec::new());
        assert_eq!(at(&e), (start.0 - 10, start.1 - 9));
    }

    #[test]
    fn moves_are_scaled_by_the_client_monitor_the_cursor_is_on() {
        let s = shared(vec![Placement::unnamed(Side::Right)]);
        let m = |x, y, w, h| proto::Monitor { x, y, w, h };
        s.live.set(
            0,
            Some(Present {
                id: 1,
                size: Size { w: 4480, h: 1440 },
                scale_pct: 100,
                monitors: Monitors::new(&[m(0, 0, 2560, 1440), m(2560, 0, 1920, 1080)]),
            }),
        );
        let mut e = Engine::new(s);
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        e.set_source_size(1920, 1080);
        let start = at(&e);
        assert_eq!(start.0, 0);
        // On the 2560x1440 monitor a 1920x1080 move is a third more.
        e.on_raw_motion(0, -30, &mut out);
        assert_eq!(at(&e), (0, start.1 - 40));
        e.on_raw_motion(1920, 0, &mut out);
        assert_eq!(at(&e).0, 2560);
        // On the 1920x1080 one it is as it was.
        e.on_raw_motion(10, 10, &mut out);
        assert_eq!(at(&e), (2570, start.1 - 30));
    }

    /// One client of `size` at `scale_pct` in slot 0.
    fn scaling(size: Size, scale_pct: u16) -> Engine {
        let s = shared(vec![Placement::unnamed(Side::Right)]);
        s.live.set(
            0,
            Some(Present {
                id: 1,
                size,
                scale_pct,
                monitors: Monitors::default(),
            }),
        );
        Engine::new(s)
    }

    /// Scales `moves` and checks after each that the cursor has gone the
    /// moves so far times `fx` across and `fy` down (numerator, denominator)
    /// to less than a pixel; returns how far it went.
    fn follows(e: &mut Engine, moves: &[(i32, i32)], fx: (i64, i64), fy: (i64, i64)) -> (i64, i64) {
        let (mut sent, mut went) = ((0i64, 0i64), (0i64, 0i64));
        for (i, &(dx, dy)) in moves.iter().enumerate() {
            let (x, y) = e.scaled(0, (0, 0), dx, dy);
            sent = (sent.0 + i64::from(dx), sent.1 + i64::from(dy));
            went = (went.0 + i64::from(x), went.1 + i64::from(y));
            let off = (sent.0 * fx.0 - went.0 * fx.1, sent.1 * fy.0 - went.1 * fy.1);
            assert!(
                off.0.abs() < fx.1 && off.1.abs() < fy.1,
                "move {i} {:?}: sent {sent:?}, went {went:?}",
                (dx, dy)
            );
        }
        went
    }

    #[test]
    fn a_pixel_at_a_time_is_never_a_pixel_behind() {
        let ones = [(1, 1); 3000];
        let back = [(-1, -1); 3000];
        // By the client size over the server monitor size: nine tenths down.
        let mut e = scaling(CLIENT, 100);
        e.set_source_size(2844, 1600);
        let (fx, fy) = ((2560, 2844), (1440, 1600));
        assert_eq!(follows(&mut e, &ones, fx, fy), (2700, 2700));
        e.set_source_size(2844, 1600);
        assert_eq!(follows(&mut e, &back, fx, fy), (-2700, -2700));
        // By the client scale over the server scale.
        for (client, source) in [(90, 100), (100, 150), (100, 110), (175, 100)] {
            let mut e = scaling(CLIENT, client);
            e.set_source_scale_pct(source);
            let f = (i64::from(client), i64::from(source));
            let went = 3000 * f.0 / f.1;
            assert_eq!(follows(&mut e, &ones, f, f), (went, went));
            e.set_source_scale_pct(source);
            assert_eq!(follows(&mut e, &back, f, f), (-went, -went));
        }
    }

    #[test]
    fn scaled_moves_add_up_both_ways_and_large() {
        let mut seed = 0x2545_f491_u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            seed >> 8
        };
        let moves: Vec<(i32, i32)> = (0..20_000)
            .map(|_| {
                let r = next();
                let reach = if r % 97 == 0 { 20_000 } else { 40 };
                let d = |v: u32| (v % (2 * reach + 1)) as i32 - reach as i32;
                (d(next()), d(next()))
            })
            .collect();
        for (w, h) in [(2844, 1600), (1920, 1080), (3840, 2160), (2561, 1439)] {
            let mut e = scaling(CLIENT, 100);
            e.set_source_size(w, h);
            follows(&mut e, &moves, (2560, i64::from(w)), (1440, i64::from(h)));
        }
        for (client, source) in [(90, 100), (100, 150), (125, 150), (175, 100)] {
            let mut e = scaling(CLIENT, client);
            e.set_source_scale_pct(source);
            let f = (i64::from(client), i64::from(source));
            follows(&mut e, &moves, f, f);
        }
        // Too far to count is as far as can be told.
        let mut e = scaling(CLIENT, 100);
        e.set_source_size(1280, 720);
        assert_eq!(
            e.scaled(0, (0, 0), i32::MAX, i32::MIN),
            (i32::MAX, i32::MIN)
        );
    }

    /// Where the cursor is on the client in 1/[`SUBPIXELS`] of a pixel.
    fn fine_at(e: &Engine) -> (i64, i64) {
        match e.mode {
            Mode::Remote(r) => (
                i64::from(r.v.0) * 256 + i64::from(r.frac.0),
                i64::from(r.v.1) * 256 + i64::from(r.frac.1),
            ),
            Mode::Local => panic!("not remote"),
        }
    }

    #[test]
    fn fine_moves_scaled_lose_nothing_both_ways() {
        // Half, double and one and a half: (client scale, server scale).
        for (client, source) in [(100, 200), (200, 100), (150, 100)] {
            let mut e = scaling(CLIENT, client);
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            e.set_source_scale_pct(source);
            let f = (i64::from(client), i64::from(source));
            let start = fine_at(&e);
            // Off the left border, where the cursor would go back.
            e.on_fine_motion(256 * 200, 0, &mut out);
            let start = (start.0 + 256 * 200 * f.0 / f.1, start.1);
            assert_eq!(fine_at(&e), start, "{f:?}");
            // About a tenth of a pixel at a time, every 1/256 of it kept.
            let (mut sent, step) = (0i64, (25, -25));
            for _ in 0..1000 {
                e.on_fine_motion(step.0, step.1, &mut out);
                sent += 25;
                let at = fine_at(&e);
                let went = sent * f.0 / f.1;
                assert_eq!(at, (start.0 + went, start.1 - went), "{f:?} after {sent}");
            }
            for _ in 0..1000 {
                e.on_fine_motion(-step.0, -step.1, &mut out);
            }
            assert_eq!(fine_at(&e), start, "{f:?} back");
            // What went out is where the cursor is, fractions and all.
            out.clear();
            e.on_fine_motion(3, 0, &mut out);
            let (x, y) = fine_at(&e);
            let whole = |v: i64| (v.div_euclid(256) as i32, v.rem_euclid(256) as u8);
            let ((wx, fx), (wy, fy)) = (whole(x), whole(y));
            assert_eq!(out, [Out::Motion(wx, wy, (fx, fy))], "{f:?}");
        }
    }

    #[test]
    fn a_fraction_alone_moves_the_cursor_and_none_is_kept_at_a_border() {
        let (mut e, mut out) = entered();
        out.clear();
        e.on_fine_motion(256 * 10 + 128, 0, &mut out);
        e.on_fine_motion(64, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Motion(10, 720, (128, 0)),
                Out::Motion(10, 720, (192, 0))
            ]
        );
        out.clear();
        // Past the top, with nothing above: on the border, no fraction down.
        e.on_fine_motion(0, -256 * 720 - 100, &mut out);
        assert_eq!(out, [Out::Motion(10, 0, (192, 0))]);
        out.clear();
        e.on_fine_motion(0, -50, &mut out);
        assert!(out.is_empty(), "{out:?}");
        // Back down by a fraction: it moves from the border.
        e.on_fine_motion(0, 50, &mut out);
        assert_eq!(out, [Out::Motion(10, 0, (192, 50))]);
        out.clear();
        // Pushed past the border with fractions on both axes: the one it
        // stops on loses it.
        e.on_fine_motion(10, -256, &mut out);
        assert_eq!(out, [Out::Motion(10, 0, (202, 0))]);
    }

    #[test]
    fn going_over_to_another_client_drops_the_fraction() {
        let (mut e, _s) = row();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_fine_motion(256 * 1919 + 200, 100, &mut out);
        out.clear();
        e.on_fine_motion(56, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Leave),
                Out::Target(20),
                Out::Send(Msg::Enter { x: 0, y: 300 }),
            ]
        );
        assert_eq!(fine_at(&e), (0, 300 * 256));
        out.clear();
        e.on_fine_motion(1, 0, &mut out);
        assert_eq!(out, [Out::Motion(0, 300, (1, 0))]);
    }

    #[test]
    fn whole_moves_keep_whole_positions() {
        let (mut e, mut out) = entered();
        out.clear();
        e.set_source_scale_pct(150);
        for _ in 0..3 {
            e.on_raw_motion(3, -3, &mut out);
        }
        // At the same scale every move is a whole pixel, as before.
        e.set_source_scale_pct(100);
        e.on_raw_motion(1, 1, &mut out);
        assert_eq!(
            out,
            [
                Out::Motion(2, 718, (0, 0)),
                Out::Motion(4, 716, (0, 0)),
                Out::Motion(6, 714, (0, 0)),
                Out::Motion(7, 715, (0, 0)),
            ]
        );
    }

    #[test]
    fn release_leaves_only_when_remote() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        out.clear();
        e.release(&mut out);
        assert_eq!(
            out[0],
            Out::Send(Msg::Key {
                code: 30,
                down: false
            })
        );
        assert!(matches!(
            out[1],
            Out::Left {
                reason: LeaveReason::Stopped,
                ..
            }
        ));
        assert!(!e.is_remote());
        out.clear();
        e.release(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn a_cursor_that_cannot_be_held_is_let_go_where_it_is_and_clicks_there() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        out.clear();
        e.let_go_at((300, 400), &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
                Out::Left {
                    reason: LeaveReason::Unheld,
                    warp: (300, 400)
                },
            ]
        );
        out.clear();
        for down in [true, false] {
            assert!(!e.on_button(BUTTON_LEFT, down, &mut out), "the server's");
        }
        e.let_go_at((300, 400), &mut out);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn leave_releases_held_keys() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        out.clear();
        e.on_raw_motion(-5, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
                Out::Send(Msg::Key {
                    code: 29,
                    down: false
                }),
                Out::Left {
                    reason: LeaveReason::Edge,
                    warp: (1915, 540)
                },
            ]
        );
    }

    #[test]
    fn a_held_remote_button_blocks_leaving_but_not_stopping() {
        let r = RemoteDrag::new();
        let (e, mut out) = entered();
        let mut e = e.with_remote_drag(r.clone());
        // `entered` crossed before the engine had `r`.
        r.set_on(Some(1));
        out.clear();
        assert!(e.on_button(BUTTON_RIGHT, true, &mut out));
        out.clear();
        e.on_raw_motion(-5, 3, &mut out);
        assert_eq!(out, [Out::Motion(0, 723, (0, 0))], "stays on the border");
        assert!(e.is_remote());
        // A drag over another side, or from another client, does not count.
        assert!(r.set_over(1, 1, vec!["a.txt".into()]));
        assert!(!r.set_over(2, 0, vec!["a.txt".into()]));
        out.clear();
        e.on_raw_motion(-5, 0, &mut out);
        assert!(out.is_empty(), "{out:?}");
        assert!(e.is_remote());
        // Stopping the capture lets go of it all the same.
        e.release(&mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Button {
                    button: BUTTON_RIGHT,
                    down: false
                }),
                Out::Left {
                    reason: LeaveReason::Stopped,
                    warp: (1917, 543)
                },
            ]
        );
        assert!(!r.file_drag(), "forgotten with the cursor back");
        assert!(!r.set_over(1, 1, vec!["a.txt".into()]));
    }

    /// The cursor on the client with the left button held, pushed against
    /// the side it came in by, its drag not reported yet.
    fn stopped_on_client() -> (Engine, Arc<RemoteDrag>, Arc<DragState>, Vec<Out>) {
        let (r, d) = (RemoteDrag::new(), drag_state(true));
        let (e, mut out) = entered();
        let mut e = e.with_remote_drag(r.clone()).with_drag(d.clone());
        r.set_on(Some(1));
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        e.on_raw_motion(-5, 3, &mut out);
        assert!(e.is_remote());
        out.clear();
        (e, r, d, out)
    }

    /// As the hub does with what a client reports.
    fn reports(r: &RemoteDrag, d: &DragState, side: u8, names: &[&str]) {
        assert!(r.set_over(1, side, names.iter().map(|n| n.to_string()).collect()));
        if !names.is_empty() {
            d.tell();
        }
    }

    #[test]
    fn a_drag_a_client_reports_late_goes_over_with_the_mouse_at_rest() {
        // Moved along the side since, it is there still.
        for along in [0, 40] {
            let (mut e, r, d, mut out) = stopped_on_client();
            e.on_raw_motion(0, along, &mut out);
            out.clear();
            assert!(!e.files_told(&mut out));
            assert!(out.is_empty(), "nothing reported: {out:?}");
            reports(&r, &d, 0, &["a.txt"]);
            e.files_told(&mut out);
            assert!(!e.is_remote());
            let started = |o: &Out| {
                matches!(o, Out::SinkStart { names, buttons, .. }
                    if names == &["a.txt"] && *buttons == 1 << BUTTON_LEFT)
            };
            assert_eq!(out.iter().filter(|o| started(o)).count(), 1, "{out:?}");
        }
    }

    #[test]
    fn a_drag_reported_late_stays_where_it_does_not_rest_on_its_side_any_more() {
        type Since = fn(&mut Engine, &mut Vec<Out>);
        let (left, let_go, again): (Since, Since, Since) = (
            |e, out| e.on_raw_motion(9, 0, out),
            |e, out| assert!(e.on_button(BUTTON_LEFT, false, out)),
            |e, out| {
                assert!(e.on_button(BUTTON_LEFT, false, out));
                assert!(e.on_button(BUTTON_LEFT, true, out));
            },
        );
        for (what, since) in [("left", left), ("let go", let_go), ("pressed again", again)] {
            let (mut e, r, d, mut out) = stopped_on_client();
            since(&mut e, &mut out);
            out.clear();
            reports(&r, &d, 0, &["a.txt"]);
            e.files_told(&mut out);
            assert!(e.is_remote() && out.is_empty(), "{what}: {out:?}");
        }
        // Over another side, and over none any more, as after Escape.
        for (side, then_over) in [(1, false), (0, true)] {
            let (mut e, r, d, mut out) = stopped_on_client();
            reports(&r, &d, side, &["a.txt"]);
            if then_over {
                reports(&r, &d, side, &[]);
            }
            e.files_told(&mut out);
            assert!(e.is_remote() && out.is_empty(), "side {side}: {out:?}");
        }
    }

    /// Files thrown over: the button goes up as the cursor comes to the side
    /// of the client, which sees the drag at its border only then.
    #[test]
    fn files_thrown_over_a_side_of_a_client_come_after_the_cursor() {
        // Reported with the cursor over already, or before its next move.
        for over_first in [true, false] {
            let (mut e, r, d, mut out) = stopped_on_client();
            assert!(e.on_button(BUTTON_LEFT, false, &mut out));
            let cross = |e: &mut Engine, out: &mut Vec<Out>| e.on_raw_motion(-20, 0, out);
            if over_first {
                cross(&mut e, &mut out);
                assert!(!e.is_remote());
            }
            reports(&r, &d, 0, &["a.txt"]);
            // Let go on its border, it is gone from there.
            r.set_over(1, 0, Vec::new());
            e.files_told(&mut out);
            if !over_first {
                assert!(e.is_remote(), "let go here so far");
                cross(&mut e, &mut out);
                assert!(!e.is_remote());
            }
            let at = |f: &dyn Fn(&Out) -> bool| out.iter().position(f);
            let left = at(&|o| matches!(o, Out::Left { .. }));
            let sent = at(&|o| matches!(o, Out::Send(Msg::DragSend { .. })));
            let start = at(&|o| {
                matches!(o, Out::SinkStart { names, buttons, .. }
                if names == &["a.txt"] && *buttons == 1 << BUTTON_LEFT)
            });
            let up = at(&|o| *o == Out::SinkUp(BUTTON_LEFT));
            assert!(left.is_some(), "{out:?}");
            assert!(left < sent && sent < start && start < up, "{out:?}");
            // Once.
            out.clear();
            d.tell();
            e.files_told(&mut out);
            assert!(out.is_empty(), "{out:?}");
        }
    }

    #[test]
    fn files_reported_after_their_button_went_up_stay_unless_they_were_thrown_over() {
        type Since = fn(&mut Engine, &mut Vec<Out>);
        let cases: [(&str, Since); 4] = [
            ("pressed since", |e, out| {
                e.on_raw_motion(-20, 0, out);
                e.on_button(BUTTON_LEFT, true, out);
            }),
            ("too late", |e, out| {
                e.on_raw_motion(-20, 0, out);
                e.thrown.as_mut().unwrap().until = Instant::now() - Duration::from_millis(1);
            }),
            ("escape", |e, out| {
                e.on_raw_motion(-20, 0, out);
                e.on_key(0x1B, 1, false, true, out);
            }),
            ("still on the client", |e, out| e.on_raw_motion(40, 0, out)),
        ];
        for (what, since) in cases {
            let (mut e, r, d, mut out) = stopped_on_client();
            assert!(e.on_button(BUTTON_LEFT, false, &mut out));
            since(&mut e, &mut out);
            out.clear();
            if r.set_over(1, 0, vec!["a.txt".into()]) {
                d.tell();
            }
            e.files_told(&mut out);
            let started = |o: &Out| matches!(o, Out::SinkStart { .. });
            assert!(!out.iter().any(started), "{what}: {out:?}");
        }
    }

    /// A busy client may see its drag over the side only after the button of
    /// it went up, and report it gone as late: a press since is none of it.
    #[test]
    fn a_drag_reported_after_its_button_went_up_is_not_taken_along_by_the_next_press() {
        for reported_held in [false, true] {
            let (mut e, r, d, mut out) = stopped_on_client();
            let old = || reports(&r, &d, 0, &["old.txt"]);
            if reported_held {
                old();
            }
            assert!(e.on_button(BUTTON_LEFT, false, &mut out));
            if !reported_held {
                old();
            }
            e.on_raw_motion(300, 0, &mut out);
            assert!(e.on_button(BUTTON_LEFT, true, &mut out));
            e.on_raw_motion(-9999, 0, &mut out);
            assert!(e.is_remote(), "{reported_held}: {out:?}");
            reports(&r, &d, 0, &["new.txt"]);
            e.on_raw_motion(-1, 0, &mut out);
            assert!(!e.is_remote());
            let new = |o: &Out| matches!(o, Out::SinkStart { names, .. } if names == &["new.txt"]);
            assert!(out.iter().any(new), "{reported_held}: {out:?}");
        }
    }

    /// Whatever else is held or lies there: the drag goes, or stays, as with
    /// one more move against the side.
    #[test]
    fn a_drag_reported_late_goes_as_with_one_more_move() {
        type Before = fn(&mut Engine, &mut Vec<Out>);
        let cases: [(&str, bool, Before); 4] = [
            ("alone", true, |_, _| {}),
            ("a second button", true, |e, out| {
                assert!(e.on_button(BUTTON_RIGHT, true, out));
                e.on_raw_motion(-5, 0, out);
            }),
            ("a key", true, |e, out| {
                assert!(e.on_key(VK_A, 0x1E, false, true, out));
            }),
            ("nothing any more", false, |e, out| {
                assert!(e.on_button(BUTTON_LEFT, false, out));
            }),
        ];
        for (what, goes, before) in cases {
            let went = [false, true].map(|told| {
                let (mut e, r, d, mut out) = stopped_on_client();
                before(&mut e, &mut out);
                out.clear();
                reports(&r, &d, 0, &["a.txt"]);
                if told || !goes {
                    e.files_told(&mut out);
                } else {
                    e.on_raw_motion(-1, 0, &mut out);
                }
                // Each has a number of its own.
                let shown = format!("{out:?}");
                let ids = |o: &Out| match o {
                    Out::SinkStart { id, .. } => Some(*id),
                    _ => None,
                };
                let id = out.iter().find_map(ids).map(|id| id.to_string());
                let shown = id.map_or(shown.clone(), |id| shown.replace(&id, "ID"));
                (e.is_remote(), e.local_buttons, e.held_buttons, shown)
            });
            assert_eq!(went[0], went[1], "{what}");
            assert_eq!(went[1].0, !goes, "{what}");
        }
    }

    /// The report of a client is none of the server's own: a button held at
    /// its edge goes on holding the cursor.
    #[test]
    fn what_a_client_reports_late_takes_nothing_of_the_server_over() {
        let (r, d) = (RemoteDrag::new(), drag_state(true));
        let mut e = single(RIGHT, CLIENT)
            .with_remote_drag(r.clone())
            .with_drag(d.clone());
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        // The cursor is not on that client: the hub does not even tell.
        assert!(!r.set_over(1, 0, vec!["a.txt".into()]));
        d.tell();
        woken(&mut e, 1919, &mut out);
        assert!(!e.is_remote() && out.is_empty(), "{out:?}");
    }

    #[test]
    fn a_held_remote_button_once_up_lets_the_cursor_go() {
        let (mut e, _s) = row();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        out.clear();
        e.on_raw_motion(1, 0, &mut out);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(e.virtual_cursor(), Some((1919, 300)), "stays on A");
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        out.clear();
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Leave),
                Out::Target(20),
                Out::Send(Msg::Enter { x: 0, y: 300 }),
            ]
        );
    }

    /// The copy id `DragSend` in `out` asks for.
    fn drag_send(out: &[Out]) -> u64 {
        out.iter()
            .find_map(|o| match o {
                Out::Send(Msg::DragSend { transfer_id }) => Some(*transfer_id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("no DragSend: {out:?}"))
    }

    #[test]
    fn a_file_drag_from_a_client_crosses_to_the_server_with_its_button() {
        let r = RemoteDrag::new();
        let mut e = single(RIGHT, CLIENT).with_remote_drag(r.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(r.set_over(1, 0, vec!["a.txt".into(), "b".into()]));
        out.clear();
        e.on_raw_motion(-5, 0, &mut out);
        let id = drag_send(&out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::DragSend { transfer_id: id }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: false
                }),
                Out::Left {
                    reason: LeaveReason::Edge,
                    warp: (1915, 540)
                },
                Out::SinkStart {
                    id,
                    names: vec!["a.txt".into(), "b".into()],
                    buttons: bit(BUTTON_LEFT)
                },
            ]
        );
        assert!(!e.is_remote());
        assert!(!r.file_drag(), "the drag went over");
    }

    /// Escape goes to the client while the cursor is on it. What that one
    /// reported of the drag by then, or has on its way, is over: the drag
    /// came over all the same, and was dropped.
    #[test]
    fn a_drag_called_off_on_a_client_does_not_cross_with_its_late_report() {
        for reported_first in [true, false] {
            let r = RemoteDrag::new();
            let mut e = row().0.with_remote_drag(r.clone());
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            assert!(e.on_button(BUTTON_LEFT, true, &mut out));
            let report = || assert!(r.set_over(10, 0, vec!["a.txt".into()]));
            if reported_first {
                report();
            }
            assert!(e.on_evdev_key(KEY_ESC, true, &mut out));
            assert!(e.on_evdev_key(KEY_ESC, false, &mut out));
            if !reported_first {
                report();
            }
            out.clear();
            e.on_raw_motion(-5, 0, &mut out);
            assert!(out.is_empty(), "first {reported_first}: {out:?}");
            assert!(e.is_remote(), "its button holds the cursor there");

            // Once that is up the cursor crosses, and the next drag too.
            assert!(e.on_button(BUTTON_LEFT, false, &mut out));
            assert!(e.on_button(BUTTON_LEFT, true, &mut out));
            report();
            out.clear();
            e.on_raw_motion(-5, 0, &mut out);
            drag_send(&out);
            assert!(!e.is_remote());
        }
    }

    #[test]
    fn escape_before_the_press_calls_off_no_drag_on_a_client() {
        let r = RemoteDrag::new();
        let mut e = single(RIGHT, CLIENT).with_remote_drag(r.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.on_evdev_key(KEY_ESC, true, &mut out));
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(r.set_over(1, 0, vec!["a.txt".into()]));
        out.clear();
        e.on_raw_motion(-5, 0, &mut out);
        drag_send(&out);
    }

    #[test]
    fn the_release_of_a_drag_from_a_client_is_the_drop_on_the_server() {
        let r = RemoteDrag::new();
        let mut e = single(RIGHT, CLIENT).with_remote_drag(r.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(r.set_over(1, 0, vec!["a.txt".into()]));
        e.on_raw_motion(-5, 0, &mut out);
        assert!(!e.is_remote());
        out.clear();
        // Another button is not the drag's.
        assert!(!e.on_button(BUTTON_RIGHT, true, &mut out));
        assert!(!e.on_button(BUTTON_RIGHT, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
        assert!(e.on_button(BUTTON_LEFT, false, &mut out), "swallowed");
        assert_eq!(out, [Out::SinkUp(BUTTON_LEFT)]);
        out.clear();
        // Once.
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
    }

    #[test]
    fn a_drag_from_a_client_goes_back_over_with_its_button_and_on_there() {
        let r = RemoteDrag::new();
        let mut e = single(RIGHT, CLIENT).with_remote_drag(r.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(r.set_over(1, 0, vec!["a.txt".into()]));
        e.on_raw_motion(-5, 0, &mut out);
        let id = drag_send(&out);
        assert!(!e.is_remote());
        out.clear();
        // Another button held on the server holds the cursor here.
        assert!(!e.on_button(BUTTON_RIGHT, true, &mut out));
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        assert!(!e.on_button(BUTTON_RIGHT, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
        assert!(!r.carried_on(id));
        // The drag's own button does not: the sink hands its drag on at
        // the Enter and lets go of what it put in down after, and the drag
        // goes on there, relayed.
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_eq!(
            out,
            [
                Out::Target(1),
                Out::Entered {
                    client: (0, 720),
                    server: (1919, 540)
                },
                Out::SinkUp(BUTTON_LEFT),
                Out::Send(Msg::DragFiles {
                    transfer_id: id,
                    names: vec!["a.txt".into()]
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: true
                }),
            ]
        );
        assert!(r.carried_on(id), "told before the sink hears of the Enter");
        assert_eq!(e.drag_buttons(), 0, "nothing holds it on the server");
        assert!(!e.take_waiting_click());
        out.clear();
        // Its release on the client is the drop there.
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(
            out,
            [Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: false
            })]
        );
        out.clear();
        // Not on coming back.
        e.on_raw_motion(-5, 0, &mut out);
        assert!(!e.is_remote());
        out.clear();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn a_drag_from_a_client_crosses_the_server_on_to_the_client_past_it() {
        let s = shared(vec![
            named("x", None, Side::Left),
            named("g", None, Side::Right),
        ]);
        for (slot, id) in [(0, 1), (1, 2)] {
            s.live.set(
                slot,
                Some(Present {
                    id,
                    size: CLIENT,
                    scale_pct: 100,
                    monitors: Monitors::default(),
                }),
            );
        }
        let r = RemoteDrag::new();
        let mut e = Engine::new(s).with_remote_drag(r.clone());
        let at = |slot: usize, x: i32| Entry {
            slot,
            side: [Side::Left, Side::Right][slot],
            at: (x, 540),
            border: ON_MON,
        };
        let mut out = Vec::new();
        // On x, left of the server; the drag goes over its right side.
        assert!(e.on_local_move(&[at(0, 0)], &mut out));
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(r.set_over(1, 1, vec!["a.txt".into()]));
        out.clear();
        e.on_raw_motion(5, 0, &mut out);
        let id = drag_send(&out);
        assert!(!e.is_remote());
        assert!(out.contains(&Out::SinkStart {
            id,
            names: vec!["a.txt".into()],
            buttons: bit(BUTTON_LEFT)
        }));
        out.clear();
        // Across the server, out at its right border onto g.
        assert!(e.on_local_move(&[at(1, 1919)], &mut out));
        assert_eq!(e.virtual_cursor(), Some((0, 720)));
        assert_eq!(
            out,
            [
                Out::Target(2),
                Out::Entered {
                    client: (0, 720),
                    server: (1919, 540)
                },
                Out::SinkUp(BUTTON_LEFT),
                Out::Send(Msg::DragFiles {
                    transfer_id: id,
                    names: vec!["a.txt".into()]
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: true
                }),
            ]
        );
        assert!(r.carried_on(id));
        out.clear();
        // Leaving g with it held lets go of it there and brings it back
        // here, as the same copy, as any relayed drag.
        e.on_raw_motion(-5, 0, &mut out);
        assert!(!e.is_remote());
        assert_eq!(out[0], Out::Send(Msg::DragCancel { transfer_id: id }));
        assert_eq!(
            out.last(),
            Some(&Out::SinkStart {
                id,
                names: vec!["a.txt".into()],
                buttons: bit(BUTTON_LEFT)
            })
        );
        out.clear();
        // Its release is the drop here.
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(out, [Out::SinkUp(BUTTON_LEFT)]);
    }

    #[test]
    fn a_drag_from_a_client_back_on_the_client_comes_back_here_and_drops_at_its_release() {
        let r = RemoteDrag::new();
        let mut e = single(RIGHT, CLIENT).with_remote_drag(r.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(r.set_over(1, 0, vec!["a.txt".into()]));
        e.on_raw_motion(-5, 0, &mut out);
        let id = drag_send(&out);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        // Back on the server with the button still held: the drag comes
        // with it, its release the drop here.
        out.clear();
        e.on_raw_motion(-5, 0, &mut out);
        assert!(!e.is_remote());
        assert!(
            matches!(out.last(), Some(Out::SinkStart { id: i, .. }) if *i == id),
            "{out:?}"
        );
        out.clear();
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(out, [Out::SinkUp(BUTTON_LEFT)]);
        out.clear();
        // Nothing is held after it.
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
    }

    #[test]
    fn the_source_hears_of_each_press_on_the_server() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let d = DragState::new();
        let presses = Arc::new(AtomicUsize::new(0));
        let told = presses.clone();
        assert!(d.on_files().on_stir(Arc::new(move || {
            told.fetch_add(1, Ordering::Relaxed);
        })));
        let mut e = single(RIGHT, CLIENT).with_drag(d);
        let mut out = Vec::new();
        for (down, n) in [(true, 1), (false, 1), (true, 2)] {
            assert!(!e.on_button(BUTTON_LEFT, down, &mut out));
            assert_eq!(presses.load(Ordering::Relaxed), n);
        }
    }

    #[test]
    fn the_source_hears_of_a_held_button_near_a_border_and_of_no_other_move() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const RIGHT_OF: [bool; 4] = [false, true, false, false];
        let d = DragState::new();
        let told = Arc::new(AtomicUsize::new(0));
        let n = told.clone();
        assert!(d.on_files().on_stir(Arc::new(move || {
            n.fetch_add(1, Ordering::Relaxed);
        })));
        let told = || told.swap(0, Ordering::Relaxed);
        let mut e = single(RIGHT, CLIENT).with_drag(d);
        let mut out = Vec::new();
        e.on_drag_near(|| panic!("asked for with no button held"));
        e.on_button(BUTTON_LEFT, true, &mut out);
        assert_eq!(told(), 1);
        e.on_drag_near(|| RIGHT_OF);
        assert_eq!(told(), 0, "the press has yet to land");
        std::thread::sleep(dnd::source::PRESS_LANDED);
        e.on_drag_near(|| [false; 4]);
        assert_eq!(told(), 0);
        for _ in 0..100 {
            e.on_drag_near(|| RIGHT_OF);
        }
        assert_eq!(told(), 2, "once near, not at every move");
        e.on_drag_near(|| [false; 4]);
        e.on_drag_near(|| RIGHT_OF);
        assert_eq!(told(), 1, "near again");
        e.on_drag_near(|| RIGHT_OF);
        // Along the right edge to the bottom one.
        e.on_drag_near(|| [false, true, false, true]);
        assert_eq!(told(), 2);
        e.on_button(BUTTON_LEFT, false, &mut out);
        e.on_drag_near(|| panic!("asked for with no button held"));
    }

    #[test]
    fn clicks_of_the_drop_button_are_swallowed_while_the_drop_waits() {
        let d = DragState::new();
        let r = RemoteDrag::new();
        let mut e = single(RIGHT, CLIENT)
            .with_drag(d.clone())
            .with_remote_drag(r.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(r.set_over(1, 0, vec!["a.txt".into()]));
        e.on_raw_motion(-5, 0, &mut out);
        assert!(!e.is_remote());
        d.set_sinking(true);
        out.clear();
        assert!(e.on_button(BUTTON_LEFT, false, &mut out), "the drop");
        assert_eq!(out, [Out::SinkUp(BUTTON_LEFT)]);
        out.clear();
        assert!(!e.take_waiting_click());
        // The files are not in yet: the drag loop must not see a release.
        for _ in 0..2 {
            assert!(e.on_button(BUTTON_LEFT, true, &mut out), "press swallowed");
            assert!(e.take_waiting_click());
            assert!(
                e.on_button(BUTTON_LEFT, false, &mut out),
                "release swallowed"
            );
            assert!(!e.take_waiting_click(), "told once a click");
        }
        assert!(out.is_empty(), "{out:?}");
        // Another button is not the drop's.
        assert!(!e.on_button(BUTTON_RIGHT, true, &mut out));
        assert!(!e.on_button(BUTTON_RIGHT, false, &mut out));
        assert!(!e.take_waiting_click());
        assert!(out.is_empty(), "{out:?}");
        // A press swallowed keeps its release swallowed when the drop ends
        // in between.
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        d.set_sinking(false);
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        // Dropped (or called off): clicks go to the system again.
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        d.set_sinking(true);
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out), "not the drop's");
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
    }

    /// The engine of `clicks_of_the_drop_button_...` after `button` of a file
    /// drag from a client went up on the server, its drop waiting.
    fn waiting_drop(
        e: Engine,
        d: &Arc<DragState>,
        r: &Arc<RemoteDrag>,
        button: u8,
        out: &mut Vec<Out>,
    ) -> Engine {
        let mut e = e;
        assert!(e.on_local_move(&hit(1919, 540), out));
        assert!(e.on_button(button, true, out));
        assert!(r.set_over(1, 0, vec!["a.txt".into()]));
        e.on_raw_motion(-5, 0, out);
        assert!(!e.is_remote());
        d.set_sinking(true);
        out.clear();
        assert!(e.on_button(button, false, out), "the drop");
        assert_eq!(*out, [Out::SinkUp(button)]);
        out.clear();
        e
    }

    #[test]
    fn a_click_after_a_drop_ended_is_not_swallowed_in_the_next_drop() {
        let d = DragState::new();
        let r = RemoteDrag::new();
        let e = single(RIGHT, CLIENT)
            .with_drag(d.clone())
            .with_remote_drag(r.clone());
        let mut out = Vec::new();
        let e = waiting_drop(e, &d, &r, BUTTON_LEFT, &mut out);
        // Dropped; the left button is not pressed on the server again.
        d.set_sinking(false);
        let mut e = waiting_drop(e, &d, &r, BUTTON_RIGHT, &mut out);
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out), "not the drop's");
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(!e.take_waiting_click());
        assert!(e.on_button(BUTTON_RIGHT, true, &mut out), "the drop's");
        assert!(e.on_button(BUTTON_RIGHT, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn leaving_ends_the_swallowing_of_a_waiting_drop() {
        let d = DragState::new();
        let r = RemoteDrag::new();
        let e = single(RIGHT, CLIENT)
            .with_drag(d.clone())
            .with_remote_drag(r.clone());
        let mut out = Vec::new();
        let mut e = waiting_drop(e, &d, &r, BUTTON_LEFT, &mut out);
        // Over to the client and back without a drag, before the sink
        // calls the drop off.
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        e.on_raw_motion(-5, 0, &mut out);
        assert!(!e.is_remote());
        out.clear();
        assert!(d.sinking());
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(!e.take_waiting_click());
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn a_file_drag_from_a_client_crosses_to_the_next_client_with_its_button() {
        let r = RemoteDrag::new();
        let (e, _s) = row();
        let mut e = e.with_remote_drag(r.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        // From B, which the cursor is not on: ignored.
        assert!(!r.set_over(20, 1, vec!["a.txt".into()]));
        assert!(r.set_over(10, 1, vec!["a.txt".into()]));
        out.clear();
        e.on_raw_motion(1, 0, &mut out);
        let id = drag_send(&out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::DragSend { transfer_id: id }),
                Out::Send(Msg::Key {
                    code: 29,
                    down: false
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: false
                }),
                Out::Send(Msg::Leave),
                Out::Target(20),
                Out::Send(Msg::Enter { x: 0, y: 300 }),
                Out::Send(Msg::DragFiles {
                    transfer_id: id,
                    names: vec!["a.txt".into()]
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: true
                }),
            ]
        );
        assert!(!r.file_drag(), "the drag went over");
        assert!(!r.set_over(10, 1, vec!["a.txt".into()]), "A is left");
        assert!(r.set_over(20, 0, Vec::new()), "B is the one now");
        out.clear();
        // The key is let go on A; the button is B's, its release the drop.
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(
            out,
            [Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: false
            })]
        );
        out.clear();
        // Nothing is let go again on the way back.
        e.on_raw_motion(-1, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Leave),
                Out::Target(10),
                Out::Send(Msg::Enter { x: 1919, y: 300 }),
            ]
        );
    }

    #[test]
    fn a_drag_from_a_client_is_called_off_on_the_next_client_before_leaving_it() {
        for to_the_server in [false, true] {
            let r = RemoteDrag::new();
            let (e, _s) = row();
            let mut e = e.with_remote_drag(r.clone());
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 300), &mut out));
            e.on_raw_motion(1919, 0, &mut out);
            assert!(e.on_button(BUTTON_LEFT, true, &mut out));
            assert!(r.set_over(10, 1, vec!["a.txt".into()]));
            out.clear();
            e.on_raw_motion(1, 0, &mut out);
            let id = drag_send(&out);
            if to_the_server {
                e.release(&mut out);
            }
            out.clear();
            if to_the_server {
                // Through A, back on the server.
                assert!(e.on_local_move(&hit(1919, 300), &mut out));
                e.on_raw_motion(1919, 0, &mut out);
                assert!(e.on_button(BUTTON_LEFT, true, &mut out));
                assert!(r.set_over(10, 1, vec!["a.txt".into()]));
                e.on_raw_motion(1, 0, &mut out);
                let id = drag_send(&out);
                out.clear();
                e.release(&mut out);
                assert_eq!(
                    out[..2],
                    [
                        Out::Send(Msg::DragCancel { transfer_id: id }),
                        Out::Send(Msg::Button {
                            button: BUTTON_LEFT,
                            down: false
                        }),
                    ],
                    "{out:?}"
                );
            } else {
                // Back onto A, its source: the drag goes on there.
                e.on_raw_motion(-1, 0, &mut out);
                assert_eq!(
                    out[..2],
                    [
                        Out::Send(Msg::DragCancel { transfer_id: id }),
                        Out::Send(Msg::Button {
                            button: BUTTON_LEFT,
                            down: false
                        }),
                    ],
                    "{out:?}"
                );
                assert_eq!(out[2..4], [Out::Send(Msg::Leave), Out::Target(10)]);
                out.clear();
                assert!(e.on_button(BUTTON_LEFT, false, &mut out));
                assert_eq!(
                    out,
                    [Out::Send(Msg::Button {
                        button: BUTTON_LEFT,
                        down: false
                    })]
                );
            }
        }
    }

    /// server | A | B with a drag of `a.txt` begun on B and relayed to A,
    /// the cursor on A's right border: the engine and its copy id.
    fn relayed_from_b_to_a() -> (Engine, Arc<RemoteDrag>, u64) {
        let r = RemoteDrag::new();
        let (e, _s) = row();
        let mut e = e.with_remote_drag(r.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        e.on_raw_motion(1, 0, &mut out);
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(r.set_over(20, 0, vec!["a.txt".into()]));
        out.clear();
        e.on_raw_motion(-1, 0, &mut out);
        let id = drag_send(&out);
        assert!(out.contains(&Out::Send(Msg::DragFiles {
            transfer_id: id,
            names: vec!["a.txt".into()]
        })));
        (e, r, id)
    }

    #[test]
    fn a_drag_relayed_to_a_client_goes_on_to_the_server_with_the_cursor() {
        let (mut e, _r, id) = relayed_from_b_to_a();
        let mut out = Vec::new();
        // No report from A: the drag it was relayed is known here.
        e.on_raw_motion(-1919, 0, &mut out);
        out.clear();
        e.on_raw_motion(-1, 0, &mut out);
        assert!(!e.is_remote());
        assert!(
            !out.iter()
                .any(|o| matches!(o, Out::Send(Msg::DragSend { .. }))),
            "A is not its source: {out:?}"
        );
        assert_eq!(
            out[..2],
            [
                Out::Send(Msg::DragCancel { transfer_id: id }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: false
                }),
            ],
            "A lets go of its drag of it first: {out:?}"
        );
        assert_eq!(
            out.last(),
            Some(&Out::SinkStart {
                id,
                names: vec!["a.txt".into()],
                buttons: bit(BUTTON_LEFT)
            }),
            "{out:?}"
        );
        out.clear();
        // Its release is the drop on the server.
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(out, [Out::SinkUp(BUTTON_LEFT)]);
    }

    #[test]
    fn a_drag_relayed_to_a_client_goes_on_from_the_server_as_it_came() {
        let (mut e, _r, id) = relayed_from_b_to_a();
        let mut out = Vec::new();
        e.on_raw_motion(-1920, 0, &mut out);
        assert!(!e.is_remote());
        out.clear();
        // Out again onto A with the button held: relayed to A again.
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        assert!(
            out.contains(&Out::Send(Msg::DragFiles {
                transfer_id: id,
                names: vec!["a.txt".into()]
            })),
            "{out:?}"
        );
        out.clear();
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(
            out,
            [Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: false
            })]
        );
    }

    /// server | A | B | C, each 1920x1080, as sessions 10, 20 and 30.
    fn row_of_three() -> Engine {
        let s = shared(vec![
            named("a", None, Side::Right),
            named("b", Some("a"), Side::Right),
            named("c", Some("b"), Side::Right),
        ]);
        for (slot, id) in [(0, 10), (1, 20), (2, 30)] {
            s.live.set(
                slot,
                Some(Present {
                    id,
                    size: FHD,
                    scale_pct: 100,
                    monitors: Monitors::default(),
                }),
            );
        }
        Engine::new(s)
    }

    /// What the cursor going on from one client to the next with the drag
    /// of copy `id` held by the left button sends: the client it leaves
    /// lets go of its drag, the next one drags it on.
    fn handed_on(id: u64, to: u64, enter: (i32, i32)) -> Vec<Out> {
        vec![
            Out::Send(Msg::DragCancel { transfer_id: id }),
            Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: false,
            }),
            Out::Send(Msg::Leave),
            Out::Target(to),
            Out::Send(Msg::Enter {
                x: enter.0,
                y: enter.1,
            }),
            Out::Send(Msg::DragFiles {
                transfer_id: id,
                names: vec!["a.txt".into()],
            }),
            Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: true,
            }),
        ]
    }

    #[test]
    fn the_height_stays_across_a_row_of_clients_and_back() {
        let mut e = row_of_three();
        e.set_source_size(1920, 1080);
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 365), &mut out));
        let enters = |out: &[Out]| -> Vec<(i32, i32)> {
            out.iter()
                .filter_map(|o| match o {
                    Out::Entered { client, .. } => Some(*client),
                    Out::Send(Msg::Enter { x, y }) => Some((*x, *y)),
                    _ => None,
                })
                .collect()
        };
        // Right across A and B and back, with no move up or down.
        for dx in [1920, 1920, 300, -300, -1920, -1920, -1920] {
            e.on_raw_motion(dx, 0, &mut out);
        }
        assert_eq!(
            enters(&out),
            [(0, 365), (0, 365), (0, 365), (1919, 365), (1919, 365)]
        );
        assert!(
            matches!(
                out.last(),
                Some(Out::Left {
                    warp: (1917, 365),
                    ..
                })
            ),
            "{out:?}"
        );
    }

    #[test]
    fn a_drag_from_the_server_goes_on_from_client_to_client_and_back() {
        for drop_on_b in [true, false] {
            let d = drag_state(true);
            let ended = Arc::new(std::sync::Mutex::new(Vec::new()));
            {
                let ended = ended.clone();
                d.set_ender(Some(Box::new(move |id| ended.lock().unwrap().extend(id))));
            }
            let r = RemoteDrag::new();
            let (e, _s) = row();
            let mut e = e.with_drag(d.clone()).with_remote_drag(r.clone());
            let mut out = Vec::new();
            assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
            d.set_files(vec!["/src/a.txt".into()]);
            assert!(e.on_local_move(&hit(1919, 300), &mut out));
            assert!(out.contains(&Out::Send(Msg::DragFiles {
                transfer_id: 100,
                names: vec!["a.txt".into()]
            })));
            e.on_raw_motion(1919, 0, &mut out);
            out.clear();
            // On to B: A lets go of its drag, B drags it on, the local
            // drag lives on.
            e.on_raw_motion(1, 0, &mut out);
            assert_eq!(out, handed_on(100, 20, (0, 300)));
            assert_eq!(r.take_handed_on(100), Some(Some(20)));
            assert!(ended.lock().unwrap().is_empty(), "the local drag lives on");
            assert_eq!(d.local(), Some(100));
            assert_eq!(e.drag_buttons(), bit(BUTTON_LEFT));
            out.clear();
            if drop_on_b {
                // Its release is B's drop, which ends the local drag.
                assert!(e.on_button(BUTTON_LEFT, false, &mut out));
                assert_eq!(
                    out,
                    [Out::Send(Msg::Button {
                        button: BUTTON_LEFT,
                        down: false
                    })]
                );
                assert_eq!(*ended.lock().unwrap(), [100]);
                assert_eq!(e.drag_buttons(), 0);
                continue;
            }
            // Back onto A: the same way.
            e.on_raw_motion(-1, 0, &mut out);
            assert_eq!(out, handed_on(100, 10, (1919, 300)));
            assert_eq!(r.take_handed_on(100), Some(Some(10)));
            assert!(ended.lock().unwrap().is_empty());
            out.clear();
            // Back on the server: called off on A, over here.
            e.on_raw_motion(-1920, 0, &mut out);
            assert!(!e.is_remote());
            assert_eq!(
                out[..2],
                [
                    Out::Send(Msg::DragCancel { transfer_id: 100 }),
                    Out::Send(Msg::Button {
                        button: BUTTON_LEFT,
                        down: false
                    }),
                ],
                "{out:?}"
            );
            assert!(matches!(out[2..], [Out::Left { .. }]), "{out:?}");
            assert_eq!(r.take_handed_on(100), None, "not handed on");
            assert_eq!(*ended.lock().unwrap(), [100]);
        }
    }

    /// What is told of the drags of `d`: those over on the server, and those
    /// that go on there, with their files.
    type Told = Arc<std::sync::Mutex<(Vec<u64>, Vec<(u64, Vec<std::path::PathBuf>)>)>>;

    fn told_of(d: &Arc<DragState>) -> Told {
        let told = Told::default();
        let t = told.clone();
        d.set_ender(Some(Box::new(move |id| t.lock().unwrap().0.extend(id))));
        let t = told.clone();
        d.set_returner(Box::new(move |id, files| {
            t.lock().unwrap().1.push((id, files));
        }));
        told
    }

    /// The server's drag of `/src/a.txt` from the edge onto the client at
    /// its right, as copy `id`, and back over it with the button held.
    fn out_and_back(e: &mut Engine, d: &Arc<DragState>, id: u64, out: &mut Vec<Out>) {
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 300), out));
        let sent = Msg::DragFiles {
            transfer_id: id,
            names: vec!["a.txt".into()],
        };
        assert!(out.contains(&Out::Send(sent)), "{out:?}");
        assert!(e.is_remote());
        out.clear();
        e.on_raw_motion(-10, 0, out);
        assert!(!e.is_remote());
    }

    #[test]
    fn the_servers_drag_that_comes_back_held_goes_on_there() {
        let d = drag_state(true);
        let told = told_of(&d);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        for id in 100..103 {
            out_and_back(&mut e, &d, id, &mut out);
            // The client drops nothing and is left with no button.
            assert_eq!(
                out[..2],
                [
                    Out::Send(Msg::DragCancel { transfer_id: id }),
                    Out::Send(Msg::Button {
                        button: BUTTON_LEFT,
                        down: false
                    }),
                ],
                "{out:?}"
            );
            assert!(matches!(out[2..], [Out::Left { .. }]), "{out:?}");
            let (ended, back) = told.lock().unwrap().clone();
            assert!(ended.is_empty(), "the drag here is not ended");
            assert_eq!(back.len() as u64, id - 99);
            assert_eq!(back.last(), Some(&(id, vec!["/src/a.txt".into()])));
            assert_eq!(e.take_back_buttons(), Some((bit(BUTTON_LEFT), true)));
            assert_eq!(e.take_back_buttons(), None, "once");
            out.clear();
        }
        // Out once more, and dropped there: as ever.
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        out.clear();
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(
            out,
            [Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: false
            })]
        );
        assert_eq!(told.lock().unwrap().0, [103]);
        assert_eq!(told.lock().unwrap().1.len(), 3);
    }

    #[test]
    fn the_button_of_a_drag_that_is_back_goes_up_on_the_server() {
        let d = drag_state(true);
        let _told = told_of(&d);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        out_and_back(&mut e, &d, 100, &mut out);
        out.clear();
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out), "the system's");
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(e.take_back_buttons(), Some((bit(BUTTON_LEFT), false)));
        // No button is taken for held at the border.
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        assert!(e.is_remote());
        assert_eq!(e.take_back_buttons(), None);
    }

    #[test]
    fn a_button_the_capture_never_saw_is_not_held_after_it_is_back() {
        // The portal: it sees no press made on the server.
        let d = drag_state(true);
        let told = told_of(&d);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        out_and_back(&mut e, &d, 100, &mut out);
        assert_eq!(told.lock().unwrap().1.len(), 1);
        assert_eq!(e.take_back_buttons(), None);
        // Its button went up unseen: the cursor goes over alone.
        out.clear();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        assert_eq!(e.drag_buttons(), 0);
        assert_eq!(e.held_buttons, 0);
    }

    #[test]
    fn the_servers_drag_back_through_two_clients_goes_on_there() {
        let d = drag_state(true);
        let told = told_of(&d);
        let mut e = row_of_three().with_drag(d.clone());
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        for n in 1..3 {
            d.set_files(vec!["/src/a.txt".into()]);
            assert!(e.on_local_move(&hit(1919, 300), &mut out));
            e.on_raw_motion(1919, 0, &mut out);
            e.on_raw_motion(1, 0, &mut out);
            assert!(told.lock().unwrap().1.len() < n, "on B, not back");
            e.on_raw_motion(-1, 0, &mut out);
            e.on_raw_motion(-1920, 0, &mut out);
            assert!(!e.is_remote());
            assert_eq!(told.lock().unwrap().1.len(), n);
            assert_eq!(e.take_back_buttons(), Some((bit(BUTTON_LEFT), true)));
        }
        assert!(told.lock().unwrap().0.is_empty(), "never ended here");
    }

    #[test]
    fn a_drag_whose_client_is_gone_is_over_on_the_server() {
        let d = drag_state(true);
        let told = told_of(&d);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.release(&mut out);
        assert!(!e.is_remote());
        assert_eq!(told.lock().unwrap().0, [100]);
        assert!(told.lock().unwrap().1.is_empty());
        assert_eq!(e.take_back_buttons(), None);
    }

    #[test]
    fn a_drag_from_a_client_goes_on_through_two_clients_and_back() {
        let r = RemoteDrag::new();
        let mut e = row_of_three().with_remote_drag(r.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(r.set_over(10, 1, vec!["a.txt".into()]));
        out.clear();
        // Off A, its source, onto B.
        e.on_raw_motion(1, 0, &mut out);
        let id = drag_send(&out);
        assert_eq!(
            out[out.len() - 2..],
            handed_on(id, 20, (0, 300))[5..],
            "{out:?}"
        );
        e.on_raw_motion(1919, 0, &mut out);
        out.clear();
        // On from B to C, relayed.
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(out, handed_on(id, 30, (0, 300)));
        assert_eq!(r.take_handed_on(id), Some(Some(30)));
        assert_eq!(e.drag_buttons(), 0, "nothing holds it on the server");
        out.clear();
        // Back from C to B, then to A, its source.
        e.on_raw_motion(-1, 0, &mut out);
        assert_eq!(out, handed_on(id, 20, (1919, 300)));
        assert_eq!(r.take_handed_on(id), Some(Some(20)));
        out.clear();
        e.on_raw_motion(-1920, 0, &mut out);
        assert_eq!(out, handed_on(id, 10, (1919, 300)));
        assert_eq!(r.take_handed_on(id), Some(Some(10)));
        out.clear();
        // Its release on A is the drop there.
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(
            out,
            [Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: false
            })]
        );
    }

    #[test]
    fn a_drag_dropped_on_the_server_unseen_does_not_go_on_to_a_client() {
        for unseen in [false, true] {
            let r = RemoteDrag::new();
            let mut e = single(RIGHT, CLIENT).with_remote_drag(r.clone());
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            assert_eq!(e.sink_held(), 0);
            assert!(e.on_button(BUTTON_LEFT, true, &mut out));
            assert!(r.set_over(1, 0, vec!["a.txt".into()]));
            e.on_raw_motion(-5, 0, &mut out);
            let id = drag_send(&out);
            assert!(!e.is_remote());
            assert_eq!(e.sink_held(), bit(BUTTON_LEFT));
            out.clear();
            if unseen {
                e.sink_went_up(&mut out);
                assert_eq!(out, [Out::SinkUp(BUTTON_LEFT)]);
                assert_eq!(e.sink_held(), 0);
                out.clear();
            }
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            assert!(e.is_remote());
            let went_on = out.iter().any(
                |o| matches!(o, Out::Send(Msg::DragFiles { transfer_id, .. }) if *transfer_id == id),
            );
            assert_eq!(went_on, !unseen, "{out:?}");
            let pressed = out.contains(&Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: true,
            }));
            assert_eq!(pressed, !unseen, "{out:?}");
        }
    }

    #[test]
    fn scroll_lock_leaves_and_is_never_sent() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        out.clear();
        assert!(e.on_key(keymap::VK_SCROLL, 0x46, false, true, &mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
                Out::Left {
                    reason: LeaveReason::ScrollLock,
                    warp: (1917, 540)
                },
            ]
        );
        out.clear();
        assert!(!e.on_key(keymap::VK_SCROLL, 0x46, false, false, &mut out));
        assert!(!e.on_key(VK_A, 0x1E, false, false, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn auto_repeat_and_keys_pressed_before_entering() {
        let mut e = single(RIGHT, CLIENT);
        let mut out = Vec::new();
        assert!(!e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_local_move(&hit(1919, 0), &mut out));
        out.clear();
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, false, &mut out));
        // Control went down locally, so its release goes to the local system.
        assert!(!e.on_key(VK_LCONTROL, 0x1D, false, false, &mut out));
        let key = |code, down| Out::Send(Msg::Key { code, down });
        // The repeats go out as presses (a Windows client injects them), the
        // release once.
        assert_eq!(
            out,
            [key(30, true), key(30, true), key(30, true), key(30, false)]
        );
        out.clear();
        e.release(&mut out);
        assert!(!out.contains(&key(30, false)));
    }

    /// A key held on the server as the cursor goes over repeats on the client,
    /// which has it from then on: as it goes up, both hear of it. The same
    /// where it was pressed on the client, and repeated on the server between.
    #[test]
    fn a_key_the_server_saw_go_down_goes_up_there_too_though_it_repeats_on_the_client() {
        let key = |code, down| Out::Send(Msg::Key { code, down });
        for (vk, scan, code) in [(VK_LCONTROL, 0x1D, 29), (VK_A, 0x1E, 30)] {
            for on_client_first in [false, true] {
                let mut e = single(RIGHT, CLIENT);
                let mut out = Vec::new();
                if on_client_first {
                    assert!(e.on_local_move(&hit(1919, 540), &mut out));
                    assert!(e.on_key(vk, scan, false, true, &mut out));
                    e.leave_to(LeaveReason::Edge, (1900, 540), &mut out);
                    assert!(!e.is_remote());
                }
                assert!(!e.on_key(vk, scan, false, true, &mut out));
                assert!(e.on_local_move(&hit(1919, 540), &mut out));
                out.clear();
                assert!(e.on_key(vk, scan, false, true, &mut out));
                assert!(e.on_key(vk, scan, false, true, &mut out));
                assert!(!e.on_key(vk, scan, false, false, &mut out), "{code}");
                assert_eq!(out, [key(code, true), key(code, true), key(code, false)]);
                // Pressed anew it is the client's alone.
                assert!(e.on_key(vk, scan, false, true, &mut out));
                assert!(e.on_key(vk, scan, false, false, &mut out));
            }
        }
    }

    #[test]
    fn unmapped_and_fake_shift_keys_are_swallowed_silently() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(0xFF, 0x7E, true, true, &mut out));
        assert!(e.on_key(0xFF, 0x7E, true, false, &mut out));
        assert!(e.on_key(0xA0, 0x2A, true, true, &mut out));
        assert!(e.on_key(0xA0, 0x2A, true, false, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn the_right_shift_key_reaches_the_client() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(0xA1, 0x36, true, true, &mut out));
        assert!(e.on_key(0xA1, 0x36, true, false, &mut out));
        assert_eq!(
            out,
            vec![
                Out::Send(Msg::Key {
                    code: 54,
                    down: true
                }),
                Out::Send(Msg::Key {
                    code: 54,
                    down: false
                }),
            ]
        );
    }

    /// A drag state whose transfers get ids 100, 101, ...; `None` sends
    /// nothing (no file channel).
    pub(crate) fn drag_state(send: bool) -> Arc<DragState> {
        let d = DragState::new();
        let next = std::sync::atomic::AtomicU64::new(100);
        d.set_starter(Some(Box::new(move |_| {
            send.then(|| next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
        })));
        d
    }

    /// What a capture does as it is woken, the local cursor at (`x`, 540).
    fn woken(e: &mut Engine, x: i32, out: &mut Vec<Out>) {
        if e.files_told(out) {
            let at = hit(x, 540);
            e.on_local_move(if x == 1919 { &at } else { &[] }, out);
        }
    }

    /// The cursor at rest on the edge with the left button held, the source
    /// yet to report what that drags; and how often the capture was woken.
    fn at_rest(d: &Arc<DragState>) -> (Engine, Vec<Out>, Arc<AtomicU64>) {
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        let woke = Arc::new(AtomicU64::new(0));
        let w = woke.clone();
        e.wake_with(move || {
            w.fetch_add(1, Ordering::Relaxed);
        });
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        woken(&mut e, 1919, &mut out);
        assert!(out.is_empty(), "{out:?}");
        (e, out, woke)
    }

    #[test]
    fn a_file_drag_at_rest_on_the_edge_goes_over_as_it_is_reported() {
        let d = drag_state(true);
        let (mut e, mut out, woke) = at_rest(&d);
        d.set_files(vec!["/src/a.txt".into()]);
        assert_eq!(woke.load(Ordering::Relaxed), 1);
        woken(&mut e, 1919, &mut out);
        let sent = |out: &[Out]| {
            let button = |down| {
                move |o: &&Out| {
                    **o == Out::Send(Msg::Button {
                        button: BUTTON_LEFT,
                        down,
                    })
                }
            };
            let files = |o: &&Out| matches!(o, Out::Send(Msg::DragFiles { .. }));
            (
                out.iter()
                    .filter(|o| matches!(o, Out::Entered { .. }))
                    .count(),
                out.iter().filter(files).count(),
                out.iter().filter(button(true)).count(),
                out.iter().filter(button(false)).count(),
            )
        };
        assert_eq!(sent(&out), (1, 1, 1, 0), "{out:?}");
        // Once: neither told of again nor woken again.
        woken(&mut e, 1919, &mut out);
        d.set_files(vec!["/src/a.txt".into()]);
        woken(&mut e, 1919, &mut out);
        assert_eq!(sent(&out), (1, 1, 1, 0), "{out:?}");
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(sent(&out), (1, 1, 1, 1), "{out:?}");
        // The capture is over: nothing is woken any more.
        d.set_files(Vec::new());
        let n = woke.load(Ordering::Relaxed);
        drop(e);
        d.set_files(vec!["/src/a.txt".into()]);
        assert_eq!(woke.load(Ordering::Relaxed), n);
    }

    #[test]
    fn a_capture_that_ends_late_leaves_the_waker_of_the_next_one() {
        let d = drag_state(true);
        let (old, ..) = at_rest(&d);
        let (_new, _, woke) = at_rest(&d);
        drop(old);
        d.set_files(vec!["/src/a.txt".into()]);
        assert_eq!(woke.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_file_drag_reported_late_stays_once_the_edge_was_left_or_the_button_up() {
        static LOCK: AtomicBool = AtomicBool::new(false);
        type Then = fn(&mut Engine, &mut Vec<Out>, &DragState);
        let cases: [(&str, i32, Then); 9] = [
            ("the edge left", 1919, |e, out, _| {
                e.on_local_move(&[], out);
            }),
            ("the edge left unseen", 1900, |_, _, _| {}),
            ("the button up", 1919, |e, out, _| {
                e.on_button(BUTTON_LEFT, false, out);
            }),
            ("up, and pressed again", 1919, |e, out, _| {
                e.on_button(BUTTON_LEFT, false, out);
                e.on_button(BUTTON_LEFT, true, out);
            }),
            ("another session", 1919, |e, _, _| {
                e.live.set(0, Some(session(9)));
            }),
            ("the client gone", 1919, |e, _, _| e.live.set(0, None)),
            ("locked", 1919, |e, _, _| {
                e.lock = &LOCK;
                LOCK.store(true, Ordering::Relaxed);
            }),
            ("another desktop", 1919, |e, out, _| {
                e.let_go_unseen(out);
            }),
            ("a drag from a client dropped here", 1919, |_, _, d| {
                d.set_sinking(true);
            }),
        ];
        for (case, x, then) in cases {
            let d = drag_state(true);
            let (mut e, mut out, _) = at_rest(&d);
            then(&mut e, &mut out, &d);
            d.set_files(vec!["/src/a.txt".into()]);
            woken(&mut e, x, &mut out);
            assert!(!e.is_remote() && out.is_empty(), "{case}: {out:?}");
        }
        // Called off before the capture gets to it.
        let d = drag_state(true);
        let (mut e, mut out, _) = at_rest(&d);
        d.set_files(vec!["/src/a.txt".into()]);
        d.set_files(Vec::new());
        woken(&mut e, 1919, &mut out);
        assert!(out.is_empty(), "{out:?}");
        // The files cannot go.
        let d = drag_state(false);
        let (mut e, mut out, _) = at_rest(&d);
        d.set_files(vec!["/src/a.txt".into()]);
        woken(&mut e, 1919, &mut out);
        assert!(out.is_empty(), "{out:?}");
    }

    /// The cursor thrown to the edge with the left button held, `then`, and
    /// the files reported before that (`told`) or after it: whether the
    /// cursor goes over at rest, or as it is pushed on against the edge.
    fn goes_over(told: bool, then: &dyn Fn(&mut Engine, &mut Vec<Out>)) -> [bool; 2] {
        [false, true].map(|push| {
            let d = drag_state(true);
            let (mut e, mut out, _) = at_rest(&d);
            let files = || d.set_files(vec!["/src/a.txt".into()]);
            if told {
                files();
            }
            then(&mut e, &mut out);
            if !told {
                files();
            }
            if push {
                e.on_local_move(&hit(1919, 540), &mut out);
            } else {
                woken(&mut e, 1919, &mut out);
            }
            let carried = |o: &Out| matches!(o, Out::Send(Msg::DragFiles { .. }));
            assert_eq!(e.is_remote(), out.iter().any(carried), "{out:?}");
            e.is_remote()
        })
    }

    #[test]
    fn a_file_drag_called_off_with_escape_does_not_go_over() {
        const ESC: u32 = KEY_ESC;
        type Keys = fn(&mut Engine, &mut Vec<Out>);
        let cases: [(&str, Keys); 7] = [
            ("the hook", |e, out| {
                assert!(!e.on_key(0x1B, 0x01, false, true, out), "the drag's");
            }),
            ("tapped", |e, out| {
                e.on_key(0x1B, 0x01, false, true, out);
                e.on_key(0x1B, 0x01, false, false, out);
            }),
            ("without its scan code", |e, out| {
                e.on_key(0x1B, 0, false, true, out);
            }),
            ("evdev", |e, out| {
                assert!(!e.on_evdev_key(ESC, true, out), "the drag's");
                e.on_evdev_key(ESC, false, out);
            }),
            ("repeated", |e, out| {
                e.down |= key_bit(ESC);
                e.on_evdev_key(ESC, true, out);
            }),
            ("with Shift", |e, out| {
                e.on_evdev_key(42, true, out);
                e.on_evdev_key(ESC, true, out);
            }),
            ("with Ctrl and Alt", |e, out| {
                e.on_key(0xA2, 0x1D, false, true, out);
                e.on_key(0xA4, 0x38, false, true, out);
                e.on_key(0x1B, 0x01, false, true, out);
            }),
        ];
        for (case, keys) in cases {
            for told in [false, true] {
                let went = goes_over(told, &keys);
                assert_eq!(went, [false; 2], "{case}, told before: {told}");
            }
        }
        // As the key of the hotkey to the next screen, which goes nowhere
        // with a button held.
        static CROSSING: AtomicU64 = AtomicU64::new(0);
        let keys = Combo {
            mods: Mods::CTRL,
            key: Some(ESC),
        };
        CROSSING.store(
            crate::crossing::pack(Crossing {
                cross: Cross::Free,
                next_screen: Some(keys),
            }),
            Ordering::Relaxed,
        );
        let went = goes_over(false, &|e, out| {
            e.crossing = &CROSSING;
            e.on_evdev_key(29, true, out);
            e.on_evdev_key(ESC, true, out);
        });
        assert_eq!(went, [false; 2], "the hotkey");
        // Another key ends nothing.
        for told in [false, true] {
            let went = goes_over(told, &|e, out| {
                e.on_evdev_key(30, true, out);
            });
            assert_eq!(went, [true; 2], "told before: {told}");
        }
    }

    #[test]
    fn a_drag_after_the_one_escape_called_off_goes_over() {
        let d = drag_state(true);
        let (mut e, mut out, _) = at_rest(&d);
        e.on_evdev_key(KEY_ESC, true, &mut out);
        e.on_evdev_key(KEY_ESC, false, &mut out);
        d.set_files(vec!["/src/a.txt".into()]);
        // Neither back from the edge and at it again.
        e.on_local_move(&[], &mut out);
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        assert!(out.is_empty(), "{out:?}");
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        // The next press starts anew.
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        d.set_files(vec!["/src/b.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_ne!(e.drag_buttons(), 0);
        // Escape on the client is the client's, and the drag goes on.
        out.clear();
        assert!(e.on_evdev_key(KEY_ESC, true, &mut out));
        let key = Out::Send(Msg::Key {
            code: KEY_ESC,
            down: true,
        });
        assert_eq!(out, [key]);
        assert_ne!(e.drag_buttons(), 0);
    }

    #[test]
    fn a_second_button_ends_a_file_drag_only_where_the_capture_says_so() {
        // Whether it ends the drag, and whether the files were reported
        // before it.
        for (ends, told) in [(true, false), (true, true), (false, false), (false, true)] {
            let case = format!("ends it: {ends}, told before: {told}");
            let went = goes_over(told, &|e, out| {
                e.second_button_ends = ends;
                e.on_button(BUTTON_RIGHT, true, out);
            });
            assert_eq!(went[1], !ends, "held, {case}");
            let went = goes_over(told, &|e, out| {
                e.second_button_ends = ends;
                e.on_button(BUTTON_RIGHT, true, out);
                e.on_button(BUTTON_RIGHT, false, out);
            });
            assert_eq!(went, [!ends; 2], "pressed and let go, {case}");
            let went = goes_over(told, &|e, out| {
                e.second_button_ends = ends;
                e.on_button(BUTTON_RIGHT, true, out);
                e.on_button(BUTTON_LEFT, false, out);
            });
            assert_eq!(went, [false; 2], "the first let go, {case}");
        }
    }

    #[test]
    fn files_reported_after_the_button_went_up_are_not_carried() {
        // Before the cursor goes over with no button, and after it; where
        // the system tells of the buttons, and where it does not.
        for (before, tells) in [(true, true), (true, false), (false, true), (false, false)] {
            let d = drag_state(true);
            let (mut e, mut out, _) = at_rest(&d);
            if tells {
                e = e.with_button_state(|| Some(false));
            }
            e.on_button(BUTTON_LEFT, false, &mut out);
            if before {
                d.set_files(vec!["/src/a.txt".into()]);
            }
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            d.set_files(vec!["/src/a.txt".into()]);
            e.files_told(&mut out);
            e.on_raw_motion(5, 0, &mut out);
            let held = |o: &Out| matches!(o, Out::Send(Msg::DragFiles { .. } | Msg::Button { .. }));
            assert!(
                !out.iter().any(held),
                "told before {before}, buttons told of {tells}: {out:?}"
            );
        }
    }

    #[test]
    fn a_drag_whose_press_was_not_seen_goes_over_after_a_click_that_was() {
        static DOWN: AtomicBool = AtomicBool::new(false);
        // A click that is seen, then `escapes`: with no button down, with one
        // down whose press was not seen, and with that one up again and
        // another down. Whether the files go over at last.
        let cases = [
            ([false; 3], true),
            ([true, false, false], true),
            ([false, true, false], false),
            ([true, true, false], false),
            ([false, true, true], true),
        ];
        for ([before, during, again], goes) in cases {
            for late in [false, true] {
                let d = drag_state(true);
                DOWN.store(false, Ordering::Relaxed);
                let mut e = single(RIGHT, CLIENT)
                    .with_drag(d.clone())
                    .with_button_state(|| Some(DOWN.load(Ordering::Relaxed)));
                let mut out = Vec::new();
                e.on_button(BUTTON_LEFT, true, &mut out);
                e.on_button(BUTTON_LEFT, false, &mut out);
                if before {
                    e.on_evdev_key(KEY_ESC, true, &mut out);
                }
                DOWN.store(true, Ordering::Relaxed);
                e.on_local_move(&[], &mut out);
                if during {
                    e.on_evdev_key(KEY_ESC, true, &mut out);
                    e.on_local_move(&[], &mut out);
                }
                if again {
                    DOWN.store(false, Ordering::Relaxed);
                    e.on_local_move(&[], &mut out);
                    DOWN.store(true, Ordering::Relaxed);
                }
                if !late {
                    d.set_files(vec!["/src/a.txt".into()]);
                }
                e.on_local_move(&hit(1919, 540), &mut out);
                if late {
                    d.set_files(vec!["/src/a.txt".into()]);
                    e.files_told(&mut out);
                }
                let files = |o: &Out| matches!(o, Out::Send(Msg::DragFiles { .. }));
                assert_eq!(
                    out.iter().any(files),
                    goes,
                    "Escape {before} {during}, again {again}, told late {late}: {out:?}"
                );
            }
        }
    }

    #[test]
    fn escape_with_no_button_down_calls_off_no_later_drag() {
        // Neither press nor state: as a portal, which tells of neither.
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        e.on_evdev_key(KEY_ESC, true, &mut out);
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_ne!(e.drag_buttons(), 0);
        // One reported before it is the drag it ends.
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        d.set_files(vec!["/src/a.txt".into()]);
        e.on_evdev_key(KEY_ESC, true, &mut out);
        e.on_local_move(&hit(1919, 540), &mut out);
        assert_eq!(e.drag_buttons(), 0);
    }

    #[test]
    fn a_drag_from_a_client_called_off_with_escape_here_goes_to_no_client() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d);
        let mut out = Vec::new();
        e.on_button(BUTTON_LEFT, true, &mut out);
        e.sink_buttons = bit(BUTTON_LEFT);
        e.sink_copy = Some((7, vec!["a.txt".into()]));
        e.on_evdev_key(KEY_ESC, true, &mut out);
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        assert!(out.is_empty(), "{out:?}");
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(out, [Out::SinkUp(BUTTON_LEFT)]);
    }

    #[test]
    fn a_file_drag_reported_at_rest_goes_over_only_as_the_cursor_may() {
        static CROSSING: AtomicU64 = AtomicU64::new(0);
        CROSSING.store(
            crate::crossing::pack(Crossing {
                cross: Cross::HotkeyOnly,
                next_screen: None,
            }),
            Ordering::Relaxed,
        );
        let d = drag_state(true);
        let (mut e, mut out, _) = at_rest(&d);
        e.crossing = &CROSSING;
        d.set_files(vec!["/src/a.txt".into()]);
        woken(&mut e, 1919, &mut out);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn a_file_drag_reported_just_after_a_plain_crossing_is_carried_with_no_input_since() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        out.clear();
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(!e.files_told(&mut out));
        assert!(
            matches!(
                out[..],
                [
                    Out::Send(Msg::DragFiles { .. }),
                    Out::Send(Msg::Button {
                        button: BUTTON_LEFT,
                        down: true
                    })
                ]
            ),
            "{out:?}"
        );
    }

    #[test]
    fn a_held_button_crosses_only_with_a_file_drag_and_carries_it() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        // Moving a window: no file drag, no crossing.
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        assert!(out.is_empty());
        assert_eq!(e.drag_buttons(), 0);

        d.set_files(vec!["/src/a.txt".into(), "/src/b".into()]);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_eq!(
            out,
            [
                Out::Target(1),
                Out::Entered {
                    client: (0, 720),
                    server: (1919, 540)
                },
                Out::Send(Msg::DragFiles {
                    transfer_id: 100,
                    names: vec!["a.txt".into(), "b".into()]
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: true
                }),
            ]
        );
        assert_eq!(d.crossed(), Some(100));
        assert!(!d.file_drag(), "the drag is the client's now");
        assert_eq!(e.drag_buttons(), bit(BUTTON_LEFT));
        out.clear();
        // Another button pressed and let go on the client is not the drag's.
        assert!(e.on_button(BUTTON_RIGHT, true, &mut out));
        assert!(e.on_button(BUTTON_RIGHT, false, &mut out));
        assert_eq!(e.drag_buttons(), bit(BUTTON_LEFT));
        out.clear();
        // The release is the client's, where the drop waits for the files.
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(
            out,
            [Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: false
            })]
        );
        assert_eq!(e.drag_buttons(), 0);
        out.clear();
        // Nothing held is let go again when the cursor comes back.
        e.on_raw_motion(-1, 0, &mut out);
        assert!(matches!(out[..], [Out::Left { .. }]), "{out:?}");
    }

    #[test]
    fn the_drag_source_hears_each_crossing_and_the_return() {
        let d = drag_state(true);
        let f = d.on_files();
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        // A plain cursor (or a drag whose button the capture did not see).
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(f.away());
        assert_eq!(f.crossings(), 1);
        assert_eq!(e.drag_buttons(), 0, "nothing carried");
        e.on_raw_motion(-1, 0, &mut out);
        assert!(!e.is_remote());
        assert!(!f.away());
        // With a carried drag.
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(f.away());
        assert_eq!(f.crossings(), 2);
        e.release(&mut out);
        assert!(!f.away(), "the capture stopped");
    }

    #[test]
    fn the_local_drag_ends_at_the_release_on_the_client_or_on_coming_back() {
        for release in [true, false] {
            let d = drag_state(true);
            let ended = Arc::new(std::sync::Mutex::new(Vec::new()));
            {
                let ended = ended.clone();
                d.set_ender(Some(Box::new(move |id| ended.lock().unwrap().extend(id))));
            }
            let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
            let mut out = Vec::new();
            assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
            d.set_files(vec!["/src/a.txt".into()]);
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            assert!(e.on_button(BUTTON_RIGHT, true, &mut out));
            assert!(e.on_button(BUTTON_RIGHT, false, &mut out));
            assert!(ended.lock().unwrap().is_empty(), "not the drag's button");
            if release {
                assert!(e.on_button(BUTTON_LEFT, false, &mut out));
            } else {
                e.on_raw_motion(-1, 0, &mut out);
                assert!(!e.is_remote());
            }
            assert_eq!(*ended.lock().unwrap(), [100], "release {release}");
            e.on_raw_motion(-1, 0, &mut out);
            assert_eq!(ended.lock().unwrap().len(), 1, "once");
        }
    }

    #[test]
    fn a_file_drag_that_cannot_be_sent_does_not_cross() {
        let d = drag_state(false);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        assert!(out.is_empty());
        assert!(!e.is_remote());
    }

    #[test]
    fn a_file_drag_ends_when_the_local_buttons_go_up() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(!e.on_button(BUTTON_RIGHT, true, &mut out));
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(!e.on_button(BUTTON_RIGHT, false, &mut out));
        assert!(d.file_drag(), "the left button still holds it");
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(!d.file_drag());
        // A plain crossing afterwards carries nothing.
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_eq!(out.len(), 2, "{out:?}");
    }

    #[test]
    fn a_file_drag_whose_button_the_capture_did_not_see_presses_the_left_one() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_eq!(
            out[2..],
            [
                Out::Send(Msg::DragFiles {
                    transfer_id: 100,
                    names: vec!["a.txt".into()]
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: true
                }),
            ]
        );
        out.clear();
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(out.len(), 1);
    }

    fn session(id: u64) -> Present {
        Present {
            id,
            size: CLIENT,
            scale_pct: 100,
            monitors: Monitors::default(),
        }
    }

    const KEPT: Msg = Msg::Helper(HelperNote::Kept);

    #[test]
    fn a_hand_over_between_a_pair_waits_for_the_buttons_and_keeps_the_keys() {
        let held_on = |button: bool| {
            let mut e = single(RIGHT, CLIENT);
            e.live.set_pair(both(2, 1));
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            assert!(e.on_key(0xA2, 0x1D, false, true, &mut out));
            if button {
                assert!(e.on_button(BUTTON_RIGHT, true, &mut out));
            }
            e.live.hand_over(0, 1, session(2));
            out.clear();
            (e, out)
        };
        // Nothing but a key: over at once, the key let go of nowhere.
        let (mut e, mut out) = held_on(false);
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(out[..2], [Out::Send(KEPT), Out::Target(2)]);
        let up = Out::Send(Msg::Key {
            code: 29,
            down: false,
        });
        assert!(!out.contains(&up), "{out:?}");
        out.clear();
        assert!(e.on_key(0xA2, 0x1D, false, false, &mut out));
        assert_eq!(out, [up]);

        // A button: not until it is up, though nothing else changes.
        let (mut e, mut out) = held_on(true);
        e.on_raw_motion(1, 0, &mut out);
        assert!(e.on_button(BUTTON_RIGHT, false, &mut out));
        assert!(!out.contains(&Out::Target(2)), "{out:?}");
        out.clear();
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(out[..2], [Out::Send(KEPT), Out::Target(2)]);

        // Unless the one it is on can take no more input.
        for gone in [true, false] {
            let (mut e, mut out) = held_on(true);
            e.on_raw_motion(1, 0, &mut out);
            assert!(!out.contains(&Out::Target(2)), "{out:?}");
            out.clear();
            if gone {
                e.live.gone(1);
            } else {
                e.live.set_pair(layout::Pair {
                    user_can: false,
                    ..both(2, 1)
                });
            }
            e.on_raw_motion(1, 0, &mut out);
            assert_eq!(out[..2], [Out::Send(KEPT), Out::Target(2)], "gone: {gone}");
        }
    }

    /// To one that is no pair with the one before it (an input helper that did
    /// not say yet what it takes), Ctrl, Shift and AltGr are pressed anew, in
    /// their order, before what is typed with them. A letter held is not: it would
    /// go in twice.
    #[test]
    fn ctrl_shift_and_alt_gr_held_are_pressed_again_at_one_that_is_no_pair() {
        let ctrl = (0xA2, 0x1D, false, 29);
        let alt_gr = [(0xA2, 0x21D, false, 29), (0xA5, 0x38, true, 100)];
        let a = (VK_A, 0x1E, false, 30);
        let shift = (0xA0, 0x2A, false, 42);
        for (held, goes) in [
            (vec![ctrl], vec![29]),
            (vec![a, shift, ctrl], vec![42, 29]),
            (alt_gr.to_vec(), vec![29, 100]),
        ] {
            let mut e = single(RIGHT, CLIENT);
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            for &(vk, scan, extended, _) in &held {
                assert!(e.on_key(vk, scan, extended, true, &mut out));
            }
            e.live.hand_over(0, 1, session(2));
            out.clear();
            assert!(e.on_key(0x43, 0x2E, false, true, &mut out));
            let key = |code, down| Out::Send(Msg::Key { code, down });
            let mut want: Vec<_> = held.iter().rev().map(|k| key(k.3, false)).collect();
            want.push(Out::Send(Msg::Turn { mine: false }));
            want.push(Out::Target(2));
            let enter = out
                .iter()
                .find(|o| matches!(o, Out::Send(Msg::Enter { .. })));
            want.extend(enter.cloned());
            want.extend(goes.iter().map(|&c| key(c, true)));
            want.push(key(46, true));
            assert_eq!(out, want);
            // They go up there as they do here, and the letter nowhere.
            out.clear();
            for &(vk, scan, extended, _) in &held {
                assert!(e.on_key(vk, scan, extended, false, &mut out));
            }
            let ups: Vec<_> = goes.iter().map(|&c| key(c, false)).collect();
            assert_eq!(out, ups);
        }
    }

    #[test]
    fn what_is_held_goes_along_to_a_helper_started_before_the_next_look() {
        let mut e = single(RIGHT, CLIENT);
        // Session 1 is the helper's, 2 the user's Floe's.
        e.live.set_pair(both(1, 2));
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.on_key(0xA2, 0x1D, false, true, &mut out));
        assert!(e.on_button(BUTTON_RIGHT, true, &mut out));
        out.clear();
        // It is killed, and the next one, 3, has the turn, all before the
        // capture looks again.
        e.live.gone(1);
        e.live.hand_over(0, 1, session(2));
        e.live.set_pair(both(3, 2));
        e.live.hand_over(0, 2, session(3));
        e.follow_held(&mut out);
        assert_eq!(out[..2], [Out::Send(KEPT), Out::Target(3)], "{out:?}");
        // Let go of there, once the user does.
        out.clear();
        let up = Msg::Button {
            button: BUTTON_RIGHT,
            down: false,
        };
        assert!(e.on_button(BUTTON_RIGHT, false, &mut out));
        assert_eq!(out, [Out::Send(up)]);

        // Not to a new session of the user's Floe, which is no pair with
        // the one before it.
        e.live.hand_over(0, 3, session(2));
        e.live.hand_over(0, 2, session(4));
        out.clear();
        e.on_raw_motion(1, 0, &mut out);
        assert!(out.contains(&Out::Send(Msg::Turn { mine: false })));
        assert!(!out.contains(&Out::Send(KEPT)), "{out:?}");
    }

    #[test]
    fn a_button_held_still_goes_over_with_no_event() {
        for button in [true, false] {
            let mut e = single(RIGHT, CLIENT);
            e.live.set_pair(both(1, 2));
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            if button {
                assert!(e.on_button(BUTTON_LEFT, true, &mut out));
            }
            // The helper hangs: the user's Floe has the input.
            e.live.hand_over(0, 1, session(2));
            e.live.set_pair(layout::Pair {
                helper_can: false,
                ..both(1, 2)
            });
            out.clear();
            e.follow_held(&mut out);
            if button {
                assert_eq!(out[..2], [Out::Send(KEPT), Out::Target(2)]);
                out.clear();
                e.follow_held(&mut out);
            }
            assert_eq!(out, [], "button: {button}");
        }
    }

    #[test]
    fn the_input_goes_along_to_the_other_connection_with_the_mouse_at_rest() {
        let mut e = single(RIGHT, CLIENT);
        let woke = Arc::new(AtomicU64::new(0));
        let w = woke.clone();
        e.wake_with(move || {
            w.fetch_add(1, Ordering::Relaxed);
        });
        e.live.set_pair(both(1, 2));
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        out.clear();
        assert!(!e.files_told(&mut out));
        assert_eq!((woke.load(Ordering::Relaxed), &out[..]), (0, &[][..]));
        // The helper hangs after the last click: no event comes.
        e.live.hand_over(0, 1, session(2));
        assert_eq!(woke.load(Ordering::Relaxed), 0);
        assert!(!e.files_told(&mut out));
        assert_eq!(out, [], "nothing is left to put in there");
        e.live.goes_now();
        assert_eq!(woke.load(Ordering::Relaxed), 1);
        assert!(!e.files_told(&mut out));
        assert_eq!(out[..2], [Out::Send(KEPT), Out::Target(2)]);
        out.clear();
        assert!(!e.files_told(&mut out));
        assert_eq!(out, [], "once");
        let live = e.live.clone();
        drop(e);
        live.goes_now();
        assert_eq!(woke.load(Ordering::Relaxed), 1, "its capture ended");
    }

    /// The helper's session and the user's Floe's, both able to inject.
    fn both(helper: u64, user: u64) -> layout::Pair {
        layout::Pair {
            helper,
            user,
            helper_can: true,
            user_can: true,
            user_drags: true,
            on: true,
        }
    }

    #[test]
    fn a_drag_goes_to_the_users_session_of_a_helped_client_and_stays_until_the_hub_heard() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let live = e.live.clone();
        // Session 1 is the helper's, 2 the user's Floe's.
        live.set_pair(both(1, 2));
        let mut out = Vec::new();
        e.on_button(BUTTON_LEFT, true, &mut out);
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_eq!(out[0], Out::Target(2));
        out.clear();
        // Another client comes, and the drop is let go of, before the hub
        // put session 2 in the placement: the cursor stays there.
        live.set(0, Some(session(1)));
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        live.set(0, Some(session(1)));
        e.on_raw_motion(1, 0, &mut out);
        assert!(
            matches!(
                out[..],
                [Out::Send(Msg::Button { down: false, .. }), Out::Motion(..)]
            ),
            "{out:?}"
        );
        out.clear();
        // The hub heard, and the drag was over already: back to the helper,
        // though nothing was handed over before.
        live.caught_up(2);
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(out[..2], [Out::Send(KEPT), Out::Target(1)]);
        // Heard once only.
        let generation = live.generation();
        live.caught_up(2);
        assert_eq!(live.generation(), generation);
    }

    /// A drag was carried to the user's Floe, session 2, whose helper, session 1,
    /// had the input; `then` comes about right after the capture read the placement
    /// for the next move, which this makes. The helper does not say that the user's
    /// Floe may have the input but for the drag: else the button held keeps the
    /// cursor there.
    fn carried_as(then: fn(&Live)) -> (Engine, Vec<Out>) {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let live = e.live.clone();
        live.hand_over(0, 2, session(1));
        let user_can = false;
        live.set_pair(layout::Pair {
            user_can,
            ..both(1, 2)
        });
        let mut out = Vec::new();
        e.on_button(BUTTON_LEFT, true, &mut out);
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_eq!(out[0], Out::Target(2));
        out.clear();
        live.set(0, Some(session(1)));
        *live.after_read.lock().unwrap() = Some(then);
        for _ in 0..2 {
            e.on_raw_motion(1, 0, &mut out);
        }
        assert!(live.after_read.lock().unwrap().is_none());
        (e, out)
    }

    /// The hub puts the user's Floe in the placement and has caught up.
    fn hub_hears(live: &Live) {
        live.hand_over(0, 1, session(2));
        live.caught_up(2);
    }

    #[test]
    fn a_drag_goes_on_though_the_hub_catches_up_as_the_capture_looks() {
        let (mut e, mut out) = carried_as(hub_hears);
        assert!(
            matches!(out[..], [Out::Motion(..), Out::Motion(..)]),
            "{out:?}"
        );
        out.clear();
        // It drops there, and the input goes back with nothing held.
        let up = Msg::Button {
            button: BUTTON_LEFT,
            down: false,
        };
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(out, [Out::Send(up)]);
        out.clear();
        e.live.hand_over(0, 2, session(1));
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(out[..2], [Out::Send(KEPT), Out::Target(1)]);
        assert_eq!(e.held_buttons, 0);
    }

    #[test]
    fn a_drag_is_called_off_where_its_client_is_gone_or_the_helper_has_the_input() {
        let called_off = |out: &[Out]| {
            let cancel = matches!(out[0], Out::Send(Msg::DragCancel { .. }));
            let up = Msg::Button {
                button: BUTTON_LEFT,
                down: false,
            };
            assert!(cancel && out[1] == Out::Send(up.clone()), "{out:?}");
            let ups = out.iter().filter(|o| **o == Out::Send(up.clone()));
            assert_eq!(ups.count(), 1, "{out:?}");
        };
        // The hub heard, and the input stays with the helper.
        let (e, out) = carried_as(|live| live.caught_up(2));
        called_off(&out);
        assert_eq!(out[2..4], [Out::Send(KEPT), Out::Target(1)]);
        assert_eq!(e.held_buttons, 0);
        // It goes back to the helper later on.
        let (mut e, mut out) = carried_as(hub_hears);
        out.clear();
        e.live.hand_over(0, 2, session(1));
        e.on_raw_motion(1, 0, &mut out);
        called_off(&out);
        assert_eq!(out[2..4], [Out::Send(KEPT), Out::Target(1)]);
        assert_eq!(e.held_buttons, 0);
        // The client is gone.
        let (e, out) = carried_as(|live| {
            live.set(0, None);
            live.caught_up(2);
        });
        called_off(&out);
        let gone = |o: &Out| matches!(o, Out::Left { reason, .. } if *reason == LeaveReason::Gone);
        assert!(gone(&out[2]), "{out:?}");
        assert_eq!(e.held_buttons, 0);
    }

    #[test]
    fn a_capture_that_starts_again_is_not_ahead_of_the_hub() {
        let s = shared(vec![Placement::unnamed(RIGHT.side)]);
        // The capture before it ended with a drag the hub never heard of.
        s.live.go_ahead(0, 2);
        s.live.set(0, Some(session(2)));
        let mut e = Engine::new(s.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_eq!(out[0], Out::Target(2));
        out.clear();
        s.live.hand_over(0, 2, session(1));
        e.on_raw_motion(1, 0, &mut out);
        assert!(out.contains(&Out::Target(1)), "{out:?}");
    }

    #[test]
    fn a_late_drag_takes_the_cursor_over_to_the_users_session() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        e.live.set_pair(both(1, 2));
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_eq!(out[0], Out::Target(1), "no drag: the helper's");
        out.clear();
        d.set_files(vec!["/src/a.txt".into()]);
        e.on_raw_motion(5, 0, &mut out);
        assert_eq!(
            out[..4],
            [
                Out::Send(KEPT),
                Out::Target(2),
                Out::Send(Msg::Enter { x: 0, y: 720 }),
                Out::Send(Msg::DragFiles {
                    transfer_id: 100,
                    names: vec!["a.txt".into()]
                }),
            ],
            "{out:?}"
        );
    }

    #[test]
    fn a_file_drag_reported_just_after_a_plain_crossing_is_carried_late() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        // The capture saw no button, the source no drag yet: a plain crossing.
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert_eq!(out.len(), 2, "{out:?}");
        out.clear();
        // The strip hears of the drag as the capture starts.
        d.set_files(vec!["/src/a.txt".into()]);
        e.on_raw_motion(5, 0, &mut out);
        assert_eq!(
            out[..2],
            [
                Out::Send(Msg::DragFiles {
                    transfer_id: 100,
                    names: vec!["a.txt".into()]
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: true
                }),
            ],
            "{out:?}"
        );
        assert!(matches!(out[2..], [Out::Motion(..)]), "{out:?}");
        out.clear();
        // Its release is the drop on the client.
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert_eq!(
            out,
            [Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down: false
            })]
        );
    }

    #[test]
    fn a_drag_found_called_off_after_it_crossed_drops_nothing() {
        use dnd::source::CursorState;
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        d.set_files(vec!["/src/a.txt".into()]);
        assert!(d.take_told());
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        out.clear();
        d.called_off();
        e.files_told(&mut out);
        let up = Out::Send(Msg::Button {
            button: BUTTON_LEFT,
            down: false,
        });
        assert_eq!(
            out,
            [Out::Send(Msg::DragCancel { transfer_id: 100 }), up.clone()]
        );
        // The button itself goes up later, for nothing; the next is a click.
        out.clear();
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        // Told once the drag is over: nothing more.
        d.called_off();
        out.clear();
        e.files_told(&mut out);
        assert!(out.is_empty(), "{out:?}");
    }

    #[test]
    fn a_late_file_drag_whose_button_went_up_meanwhile_is_dropped() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        // Thrown over and let go before the source knew of the files.
        e.on_button(BUTTON_LEFT, false, &mut out);
        out.clear();
        d.set_files(vec!["/src/a.txt".into()]);
        e.on_raw_motion(5, 0, &mut out);
        let button = |down| {
            out.iter().position(|o| {
                *o == Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down,
                })
            })
        };
        assert!(button(true).is_some(), "{out:?}");
        assert!(button(true) < button(false), "still held: {out:?}");
    }

    #[test]
    fn a_late_file_drag_drops_where_its_button_went_up_or_not_at_all() {
        let left = |down| {
            Out::Send(Msg::Button {
                button: BUTTON_LEFT,
                down,
            })
        };
        // How far the cursor went on, what went to the client since, and
        // whether that takes where a button was made.
        enum Since {
            Nothing,
            Click,
            Key,
            Wheel,
        }
        for (moved, since, takes, drops) in [
            (0, Since::Nothing, true, true),
            (40, Since::Nothing, true, true),
            (40, Since::Click, true, false),
            (0, Since::Key, true, false),
            (0, Since::Wheel, true, false),
            (3, Since::Nothing, false, true),
            (40, Since::Nothing, false, false),
        ] {
            let d = drag_state(true);
            let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
            let told = Arc::new(AtomicBool::new(takes));
            e.live.tells_places(1, &told);
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            e.on_raw_motion(300, 0, &mut out);
            let Mode::Remote(up) = e.mode else {
                panic!("on the client");
            };
            e.on_button(BUTTON_LEFT, false, &mut out);
            e.on_raw_motion(moved, 0, &mut out);
            match since {
                Since::Nothing => {}
                Since::Click => {
                    e.on_button(BUTTON_LEFT, true, &mut out);
                    e.on_button(BUTTON_LEFT, false, &mut out);
                }
                Since::Key => {
                    e.on_key(0x41, 0x1e, false, true, &mut out);
                }
                Since::Wheel => {
                    e.on_wheel(0, 120, &mut out);
                }
            }
            out.clear();
            d.set_files(vec!["/src/a.txt".into()]);
            e.files_told(&mut out);
            let Mode::Remote(now) = e.mode else {
                panic!("still on the client");
            };
            assert_eq!(now.v, (up.v.0 + moved, up.v.1));
            if !drops {
                assert_eq!(out, [], "moved {moved}, takes places: {takes}");
                continue;
            }
            let at = |r: Remote| Out::Motion(r.v.0, r.v.1, r.frac);
            if moved != 0 {
                assert_eq!(out.remove(0), at(up), "first to where it was let go");
                assert_eq!(out.pop(), Some(at(now)), "and then back");
            }
            assert!(
                matches!(out[0], Out::Send(Msg::DragFiles { .. })),
                "{out:?}"
            );
            assert_eq!(out[1..], [left(true), left(false)]);
        }
    }

    #[test]
    fn a_drag_let_go_on_the_client_that_never_goes_over_is_ended_here() {
        enum Then {
            /// Let go, then its files come, after this many clicks.
            Files(u8),
            /// Let go, and no files in time.
            TooLate,
            /// Let go only after that time.
            LetGoLate,
            /// Let go and back at once.
            Back,
            StillHeld,
        }
        for (then, ends, by_then) in [
            (Then::Files(0), 0, 0),
            (Then::Files(1), 1, 1),
            (Then::TooLate, 1, 1),
            (Then::LetGoLate, 1, 1),
            (Then::Back, 0, 1),
            (Then::StillHeld, 0, 0),
        ] {
            let d = drag_state(true);
            let unsent = Arc::new(AtomicU64::new(0));
            let n = unsent.clone();
            d.set_ender(Some(Box::new(move |id| {
                n.fetch_add(u64::from(id.is_none()), Ordering::Relaxed);
            })));
            let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
            let mut out = Vec::new();
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            if !matches!(then, Then::StillHeld | Then::LetGoLate) {
                e.on_button(BUTTON_LEFT, false, &mut out);
            }
            let past = Some(Instant::now() - Duration::from_millis(1));
            match then {
                Then::Files(clicks) => {
                    for _ in 0..clicks {
                        e.on_button(BUTTON_LEFT, true, &mut out);
                        e.on_button(BUTTON_LEFT, false, &mut out);
                    }
                    d.set_files(vec!["/src/a.txt".into()]);
                    e.files_told(&mut out);
                }
                Then::TooLate => e.late_drag = past,
                Then::LetGoLate => {
                    e.late_drag = past;
                    e.on_raw_motion(5, 0, &mut out);
                    e.on_button(BUTTON_LEFT, false, &mut out);
                }
                Then::Back | Then::StillHeld => {}
            }
            e.on_raw_motion(5, 0, &mut out);
            assert_eq!(unsent.load(Ordering::Relaxed), ends, "on the client");
            // An ordinary click there is nothing of it.
            e.on_button(BUTTON_LEFT, true, &mut out);
            e.on_button(BUTTON_LEFT, false, &mut out);
            e.on_raw_motion(-100, 0, &mut out);
            assert!(!e.is_remote());
            assert_eq!(unsent.load(Ordering::Relaxed), by_then, "back here");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_list_a_while_late_still_goes_over() {
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        let waits = e.late_drag.unwrap() - Instant::now();
        assert!(waits > Duration::from_secs(2), "only {waits:?}");
    }

    #[test]
    fn a_late_file_drag_is_not_carried_after_the_window_or_a_press() {
        // Too late.
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        e.late_drag = Some(Instant::now() - Duration::from_millis(1));
        d.set_files(vec!["/src/a.txt".into()]);
        out.clear();
        e.on_raw_motion(5, 0, &mut out);
        assert!(matches!(out[..], [Out::Motion(..)]), "{out:?}");
        assert!(d.file_drag(), "not taken");

        // A button pressed on the client first: that press is the user's.
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.on_button(BUTTON_RIGHT, true, &mut out));
        d.set_files(vec!["/src/a.txt".into()]);
        out.clear();
        e.on_raw_motion(5, 0, &mut out);
        assert!(matches!(out[..], [Out::Motion(..)]), "{out:?}");

        // A crossing with a local button held never waits for one.
        let d = drag_state(true);
        let mut e = single(RIGHT, CLIENT).with_drag(d.clone());
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(e.late_drag.is_none());
    }

    #[test]
    fn coming_back_with_the_drag_button_held_calls_the_drag_off_first() {
        for to_another_client in [false, true] {
            let d = drag_state(true);
            let mut e = if to_another_client {
                row().0
            } else {
                single(RIGHT, CLIENT)
            }
            .with_drag(d.clone());
            let mut out = Vec::new();
            assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
            d.set_files(vec!["/src/a.txt".into()]);
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            out.clear();
            if to_another_client {
                e.on_raw_motion(4000, 0, &mut out);
            } else {
                e.on_raw_motion(-1, 0, &mut out);
            }
            let cancel = out
                .iter()
                .position(|o| *o == Out::Send(Msg::DragCancel { transfer_id: 100 }));
            let up = out.iter().position(|o| {
                *o == Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: false,
                })
            });
            assert!(
                cancel.is_some() && cancel < up,
                "cancel before the button-up, to another client {to_another_client}: {out:?}"
            );
            // Its release afterwards goes nowhere on the server; on another
            // client, where the drag went on, it is the drop.
            out.clear();
            e.on_button(BUTTON_LEFT, false, &mut out);
            assert_eq!(
                out.iter()
                    .any(|o| matches!(o, Out::Send(Msg::Button { .. }))),
                to_another_client,
                "{out:?}"
            );
        }
    }

    #[test]
    fn a_held_local_button_blocks_entering() {
        let mut e = single(RIGHT, CLIENT);
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(!e.on_local_move(&hit(1919, 10), &mut out));
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(e.on_local_move(&hit(1919, 10), &mut out));
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn local_button_released_while_remote_goes_to_the_local_system() {
        let mut e = single(RIGHT, CLIENT);
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 0), &mut out));
        e.local_buttons = bit(BUTTON_LEFT);
        out.clear();
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(out.is_empty());
        assert_eq!(e.local_buttons, 0);
    }

    #[test]
    fn evdev_keys_and_their_repeats_are_forwarded_and_released_on_leave() {
        let mut e = single(RIGHT, CLIENT);
        let mut out = Vec::new();
        assert!(!e.on_evdev_key(30, true, &mut out));
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        out.clear();
        assert!(e.on_evdev_key(29, true, &mut out));
        assert!(e.on_evdev_key(30, true, &mut out));
        assert!(e.on_evdev_key(30, true, &mut out));
        assert!(e.on_evdev_key(30, true, &mut out));
        assert!(e.on_evdev_key(30, false, &mut out));
        // Right Shift (54) stays apart from left Shift (42).
        assert!(e.on_evdev_key(54, true, &mut out));
        assert!(!e.on_evdev_key(31, false, &mut out));
        e.release(&mut out);
        let key = |code, down| Out::Send(Msg::Key { code, down });
        assert_eq!(
            out,
            [
                key(29, true),
                key(30, true),
                key(30, true),
                key(30, true),
                key(30, false),
                key(54, true),
                key(54, false),
                key(29, false),
                Out::Left {
                    reason: LeaveReason::Stopped,
                    warp: (1917, 540)
                },
            ]
        );
        assert!(!e.is_remote());
    }

    #[test]
    fn evdev_and_hook_keys_do_not_mix_up() {
        let (mut e, mut out) = entered();
        out.clear();
        // VK_A (0x41) and evdev 0x41 (KEY_F7) are different keys.
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(e.on_evdev_key(VK_A, true, &mut out));
        assert!(e.on_evdev_key(VK_A, false, &mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: true
                }),
                Out::Send(Msg::Key {
                    code: 0x41,
                    down: true
                }),
                Out::Send(Msg::Key {
                    code: 0x41,
                    down: false
                }),
            ]
        );
    }

    #[test]
    fn an_evdev_key_goes_to_the_session_that_took_over() {
        let mut e = single(RIGHT, CLIENT);
        let live = e.live.clone();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        let v = e.virtual_cursor().unwrap();
        // The client's input helper connects in place of session 1.
        live.hand_over(
            0,
            1,
            Present {
                id: 2,
                size: CLIENT,
                scale_pct: 100,
                monitors: Monitors::default(),
            },
        );
        out.clear();
        assert!(e.on_evdev_key(28, true, &mut out));
        assert!(e.on_evdev_key(28, false, &mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::Turn { mine: false }),
                Out::Target(2),
                Out::Send(Msg::Enter { x: v.0, y: v.1 }),
                Out::Send(Msg::Key {
                    code: 28,
                    down: true
                }),
                Out::Send(Msg::Key {
                    code: 28,
                    down: false
                }),
            ]
        );
        // Session 2 going away with nothing in its place brings it home:
        // the next key is the server's.
        live.set(0, None);
        out.clear();
        assert!(!e.on_evdev_key(30, true, &mut out));
        assert!(
            matches!(
                out[..],
                [Out::Left {
                    reason: LeaveReason::Gone,
                    ..
                }]
            ),
            "{out:?}"
        );
    }

    #[test]
    fn evdev_scroll_lock_leaves_and_is_never_sent() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_evdev_key(KEY_SCROLLLOCK, true, &mut out));
        assert_eq!(
            out,
            [Out::Left {
                reason: LeaveReason::ScrollLock,
                warp: (1917, 540)
            }]
        );
        out.clear();
        assert!(!e.on_evdev_key(KEY_SCROLLLOCK, false, &mut out));
        e.release(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn buttons_and_wheel_are_forwarded_while_remote() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(e.on_wheel(0, -WHEEL_DELTA, &mut out));
        assert!(e.on_wheel(0, 0, &mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: true
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: false
                }),
                Out::Send(Msg::Wheel {
                    dx: 0,
                    dy: -WHEEL_DELTA
                }),
            ]
        );
    }

    fn named(name: &str, of: Option<&str>, side: Side) -> Placement {
        Placement {
            name: Some(name.into()),
            of: of.map(String::from),
            ..Placement::unnamed(side)
        }
    }

    const FHD: Size = Size { w: 1920, h: 1080 };

    /// server | A (1920x1080, session 10) | B (1280x720, session 20, 1:1 top).
    fn row() -> (Engine, Shared) {
        let s = shared(vec![
            named("a", None, Side::Right),
            Placement {
                align: Align::Top,
                ..named("b", Some("a"), Side::Right)
            },
        ]);
        s.live.set(
            0,
            Some(Present {
                id: 10,
                size: FHD,
                scale_pct: 100,
                monitors: Monitors::default(),
            }),
        );
        s.live.set(
            1,
            Some(Present {
                id: 20,
                size: Size { w: 1280, h: 720 },
                scale_pct: 100,
                monitors: Monitors::default(),
            }),
        );
        (Engine::new(s.clone()), s)
    }

    #[test]
    fn server_to_a_to_b_to_a_to_server() {
        let (mut e, _s) = row();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Target(10),
                Out::Entered {
                    client: (0, 300),
                    server: (1919, 300)
                },
                Out::Motion(1919, 300, (0, 0)),
            ]
        );
        out.clear();
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Leave),
                Out::Target(20),
                Out::Send(Msg::Enter { x: 0, y: 300 }),
            ]
        );
        out.clear();
        e.on_raw_motion(5, 10, &mut out);
        e.on_raw_motion(-6, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Motion(5, 310, (0, 0)),
                Out::Send(Msg::Leave),
                Out::Target(10),
                Out::Send(Msg::Enter { x: 1919, y: 310 }),
            ]
        );
        out.clear();
        e.on_raw_motion(-1919, 0, &mut out);
        e.on_raw_motion(-1, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Motion(0, 310, (0, 0)),
                Out::Left {
                    reason: LeaveReason::Edge,
                    warp: (1917, 310)
                },
            ]
        );
        assert!(!e.is_remote());
    }

    #[test]
    fn rows_of_a_with_nothing_next_to_them_stop_at_the_border() {
        let (mut e, _s) = row();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 900), &mut out));
        out.clear();
        // B is 720 rows high: A row 900 has nothing on its right.
        e.on_raw_motion(5000, 0, &mut out);
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(out, [Out::Motion(1919, 900, (0, 0))]);
        assert_eq!(e.virtual_cursor(), Some((1919, 900)));
    }

    #[test]
    fn switching_clients_lets_go_of_held_keys_there() {
        let (mut e, _s) = row();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        out.clear();
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
                Out::Send(Msg::Key {
                    code: 29,
                    down: false
                }),
                Out::Send(Msg::Leave),
                Out::Target(20),
                Out::Send(Msg::Enter { x: 0, y: 300 }),
            ]
        );
        out.clear();
        // Still held: the repeat and the releases go nowhere.
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, false, &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, false, &mut out));
        assert!(out.is_empty());
        // Pressed again on B: B gets it.
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert_eq!(
            out,
            [Out::Send(Msg::Key {
                code: 29,
                down: true
            })]
        );
    }

    #[test]
    fn evdev_keys_held_when_switching_clients_stay_off_the_new_one() {
        let (mut e, _s) = row();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        assert!(e.on_evdev_key(30, true, &mut out));
        out.clear();
        e.on_raw_motion(1, 0, &mut out);
        let key = |code, down| Out::Send(Msg::Key { code, down });
        assert_eq!(
            out,
            [
                key(30, false),
                Out::Send(Msg::Leave),
                Out::Target(20),
                Out::Send(Msg::Enter { x: 0, y: 300 }),
            ]
        );
        out.clear();
        // Still held: its repeats and release go nowhere.
        assert!(e.on_evdev_key(30, true, &mut out));
        assert!(e.on_evdev_key(30, true, &mut out));
        assert!(e.on_evdev_key(30, false, &mut out));
        assert!(out.is_empty());
        // Pressed again on B: B gets it.
        assert!(e.on_evdev_key(30, true, &mut out));
        assert!(e.on_evdev_key(30, false, &mut out));
        assert_eq!(out, [key(30, true), key(30, false)]);
    }

    #[test]
    fn a_client_going_away_brings_the_cursor_home() {
        let (mut e, s) = row();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        e.on_raw_motion(1, 0, &mut out);
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        out.clear();
        // B reconnects: a new session in its place is not the one the cursor is on.
        s.live.set(
            1,
            Some(Present {
                id: 21,
                size: Size { w: 1280, h: 720 },
                scale_pct: 100,
                monitors: Monitors::default(),
            }),
        );
        e.on_raw_motion(3, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
                Out::Left {
                    reason: LeaveReason::Gone,
                    warp: (1917, 300)
                },
            ]
        );
        assert!(!e.is_remote());
        // B's way back is through A: with A gone, B leads home.
        out.clear();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        e.on_raw_motion(1, 0, &mut out);
        s.live.set(0, None);
        out.clear();
        e.on_raw_motion(-1, 0, &mut out);
        assert_eq!(
            out,
            [Out::Left {
                reason: LeaveReason::Edge,
                warp: (1917, 300)
            }]
        );
    }

    #[test]
    fn the_same_client_connected_again_keeps_the_cursor() {
        let (mut e, s) = row();
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1919, 0, &mut out);
        e.on_raw_motion(1, 0, &mut out);
        e.on_raw_motion(100, 0, &mut out);
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        out.clear();
        // B connects again (its input helper, say), on a smaller screen.
        let again = Present {
            id: 21,
            size: Size { w: 64, h: 720 },
            scale_pct: 100,
            monitors: Monitors::default(),
        };
        s.live.hand_over(1, 20, again);
        e.on_raw_motion(-1, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
                Out::Send(Msg::Turn { mine: false }),
                Out::Target(21),
                Out::Send(Msg::Enter { x: 63, y: 300 }),
                Out::Motion(62, 300, (0, 0)),
            ]
        );
        assert!(e.is_remote());
        // The release of the key held on the older session is swallowed.
        out.clear();
        assert!(e.on_key(VK_A, 0x1E, false, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
        // And again, twice before the engine looks: still B.
        s.live.hand_over(1, 21, Present { id: 22, ..again });
        s.live.hand_over(1, 22, Present { id: 23, ..again });
        e.on_raw_motion(-1, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Turn { mine: false }),
                Out::Target(23),
                Out::Send(Msg::Enter { x: 62, y: 300 }),
                Out::Motion(61, 300, (0, 0)),
            ]
        );
        // Another session that did not take over from B's brings it home.
        out.clear();
        s.live.hand_over(1, 99, Present { id: 30, ..again });
        e.on_raw_motion(-1, 0, &mut out);
        assert!(
            matches!(
                out[..],
                [Out::Left {
                    reason: LeaveReason::Gone,
                    ..
                }]
            ),
            "{out:?}"
        );
    }

    #[test]
    fn the_first_connected_client_that_lies_against_the_cursor_is_entered() {
        // Two small clients stacked on the right of the server.
        let small = Size { w: 1280, h: 540 };
        let s = shared(vec![
            Placement {
                align: Align::Top,
                ..named("up", None, Side::Right)
            },
            Placement {
                align: Align::Top,
                offset: 540,
                ..named("down", None, Side::Right)
            },
        ]);
        s.live.set(
            0,
            Some(Present {
                id: 1,
                size: small,
                scale_pct: 100,
                monitors: Monitors::default(),
            }),
        );
        s.live.set(
            1,
            Some(Present {
                id: 2,
                size: small,
                scale_pct: 100,
                monitors: Monitors::default(),
            }),
        );
        let mut e = Engine::new(s.clone());
        let hits = |y| {
            [0, 1].map(|slot| Entry {
                slot,
                side: Side::Right,
                at: (1919, y),
                border: ON_MON,
            })
        };
        let mut out = Vec::new();
        assert!(e.on_local_move(&hits(700), &mut out));
        assert_eq!(out[0], Out::Target(2));
        assert_eq!(
            out[1],
            Out::Entered {
                client: (0, 160),
                server: (1919, 700)
            }
        );
        let mut e = Engine::new(s.clone());
        out.clear();
        assert!(e.on_local_move(&hits(100), &mut out));
        assert_eq!(out[0], Out::Target(1));
        // Not connected: not entered.
        s.live.set(0, None);
        let mut e = Engine::new(s);
        out.clear();
        assert!(!e.on_local_move(&hits(100), &mut out));
        assert!(out.is_empty());
    }

    /// A 2560x1440 monitor with a 1512x982 one right of it, bottoms lined
    /// up, as a macOS client lists them in its 4072x1440 screen.
    fn desk_monitors() -> Monitors {
        Monitors::new(&[
            proto::Monitor {
                x: 0,
                y: 0,
                w: 2560,
                h: 1440,
            },
            proto::Monitor {
                x: 2560,
                y: 458,
                w: 1512,
                h: 982,
            },
        ])
    }

    const DESK: Size = Size { w: 4072, h: 1440 };

    /// `placements` with the first one, "mac", split at the first place,
    /// connected as session 1 with `monitors` in a `size` screen.
    fn split(mut placements: Vec<Placement>, size: Size, monitors: Monitors) -> (Engine, Shared) {
        placements[0].split = Some(1);
        let s = shared(placements);
        s.live.set(
            0,
            Some(Present {
                id: 1,
                size,
                scale_pct: 100,
                monitors,
            }),
        );
        (Engine::new(s.clone()), s)
    }

    fn border(side: Side, y: i32) -> [Entry; 1] {
        let x = match side {
            Side::Left => 0,
            _ => 1919,
        };
        [Entry {
            slot: 0,
            side,
            at: (x, y),
            border: ON_MON,
        }]
    }

    fn edge_left(out: &[Out]) -> Option<(i32, i32)> {
        out.iter().find_map(|o| match o {
            Out::Left {
                reason: LeaveReason::Edge,
                warp,
            } => Some(*warp),
            _ => None,
        })
    }

    #[test]
    fn a_split_client_is_entered_on_the_piece_on_each_side_of_the_server() {
        let (mut e, _s) = split(vec![named("mac", None, Side::Left)], DESK, desk_monitors());
        let mut out = Vec::new();
        // The left border: the right end of the big monitor, not of the
        // laptop beyond it.
        assert!(e.would_enter(&border(Side::Left, 540)));
        assert!(e.on_local_move(&border(Side::Left, 540), &mut out));
        assert_eq!(
            out,
            [
                Out::Target(1),
                Out::Entered {
                    client: (2559, 720),
                    server: (0, 540)
                }
            ]
        );
        // Right from there is the server again, not the laptop.
        out.clear();
        e.on_raw_motion(5, 0, &mut out);
        assert!(!e.is_remote());
        assert_eq!(edge_left(&out), Some((4, 540)));

        // The right border: the left end of the laptop.
        out.clear();
        assert!(e.on_local_move(&border(Side::Right, 540), &mut out));
        assert_eq!(
            out,
            [
                Out::Target(1),
                Out::Entered {
                    client: (2560, 949),
                    server: (1919, 540)
                }
            ]
        );
        // Its outer right border leads nowhere; within it the cursor moves.
        out.clear();
        e.on_raw_motion(3000, 0, &mut out);
        assert!(e.is_remote());
        assert_eq!(e.virtual_cursor(), Some((4071, 949)));
        // Up it stops at the laptop's top, not the big monitor's.
        e.on_raw_motion(0, -2000, &mut out);
        assert_eq!(e.virtual_cursor(), Some((4071, 458)));
        assert!(e.is_remote());
        // Left across the laptop: back to the server's right border.
        out.clear();
        e.on_raw_motion(-1512, 491, &mut out);
        assert!(!e.is_remote(), "{out:?}");
        assert_eq!(edge_left(&out), Some((1917, 540)));
    }

    #[test]
    fn on_the_big_monitor_the_cursor_goes_left_and_stays() {
        let (mut e, _s) = split(vec![named("mac", None, Side::Left)], DESK, desk_monitors());
        let mut out = Vec::new();
        assert!(e.on_local_move(&border(Side::Left, 540), &mut out));
        out.clear();
        e.on_raw_motion(-2000, 0, &mut out);
        assert_eq!(out, [Out::Motion(559, 720, (0, 0))]);
        out.clear();
        e.on_raw_motion(-5000, 0, &mut out);
        assert!(e.is_remote());
        assert_eq!(e.virtual_cursor(), Some((0, 720)));
        assert!(edge_left(&out).is_none());
    }

    #[test]
    fn a_split_client_that_cannot_be_cut_lies_whole_on_its_side() {
        // The laptop alone.
        let laptop = Size { w: 1512, h: 982 };
        let one = Monitors::new(&[proto::Monitor {
            x: 0,
            y: 0,
            w: 1512,
            h: 982,
        }]);
        for monitors in [one, Monitors::default()] {
            let (mut e, _s) = split(vec![named("mac", None, Side::Left)], laptop, monitors);
            assert!(!e.would_enter(&border(Side::Right, 540)));
            let mut out = Vec::new();
            assert!(!e.on_local_move(&border(Side::Right, 540), &mut out));
            assert!(out.is_empty());
            assert!(e.on_local_move(&border(Side::Left, 540), &mut out));
            assert_eq!(
                out[1],
                Out::Entered {
                    client: (1511, 491),
                    server: (0, 540)
                }
            );
            // Its right border is the way back, as without split.
            out.clear();
            e.on_raw_motion(5, 0, &mut out);
            assert!(!e.is_remote());
            assert_eq!(edge_left(&out), Some((4, 540)));
        }
    }

    #[test]
    fn a_split_client_back_from_above_leaves_by_the_piece_it_is_on() {
        // A 1920x1080 client "top" above the mac.
        let (mut e, s) = split(
            vec![
                named("mac", None, Side::Left),
                named("top", Some("mac"), Side::Top),
            ],
            DESK,
            desk_monitors(),
        );
        s.live.set(
            1,
            Some(Present {
                id: 2,
                size: FHD,
                scale_pct: 100,
                monitors: Monitors::default(),
            }),
        );
        let mut out = Vec::new();
        assert!(e.on_local_move(&border(Side::Left, 540), &mut out));
        // Up from the big monitor onto "top", along it, and down onto the
        // laptop.
        e.on_raw_motion(0, -721, &mut out);
        assert_eq!(e.virtual_cursor(), Some((1206, 1079)));
        e.on_raw_motion(494, 0, &mut out);
        out.clear();
        e.on_raw_motion(0, 1, &mut out);
        assert!(
            out.contains(&Out::Send(Msg::Enter { x: 3606, y: 458 })),
            "{out:?}"
        );
        // Out by the laptop's left: the server's right border, though it was
        // entered on the left.
        out.clear();
        e.on_raw_motion(-1047, 0, &mut out);
        assert!(!e.is_remote(), "{out:?}");
        assert_eq!(edge_left(&out), Some((1917, 0)));
    }

    #[test]
    fn a_file_drag_leaves_a_split_client_at_each_border_it_is_told_of_and_no_other() {
        let sides = [Side::Left, Side::Right, Side::Top, Side::Bottom];
        // Clients next to the mac, connected: above it; left and right of it.
        for children in [
            vec![named("top", Some("mac"), Side::Top)],
            vec![
                named("east", Some("mac"), Side::Right),
                named("west", Some("mac"), Side::Left),
            ],
        ] {
            let mut placements = vec![named("mac", None, Side::Left)];
            placements.extend(children);
            let n = placements.len();
            let monitors = desk_monitors();
            let fresh = || {
                let (e, s) = split(placements.clone(), DESK, monitors);
                for i in 1..n {
                    s.live.set(
                        i,
                        Some(Present {
                            id: 1 + i as u64,
                            size: FHD,
                            scale_pct: 100,
                            monitors: Monitors::default(),
                        }),
                    );
                }
                let r = RemoteDrag::new();
                (e.with_remote_drag(r.clone()), s, r)
            };
            let (_, s, _) = fresh();
            let exits = crate::drag::drag_exits(&s.plan, &s.live.read(), 0, true);
            assert!(!exits.is_empty());
            for (i, m) in monitors.list().iter().enumerate() {
                for side in sides {
                    let (mut e, _s, r) = fresh();
                    let mut out = Vec::new();
                    // The big monitor is left of the server, the laptop right.
                    let from = if i == 0 { Side::Left } else { Side::Right };
                    assert!(e.on_local_move(&border(from, 540), &mut out));
                    let (mid_x, mid_y) = (m.x + m.w as i32 / 2, m.y + m.h as i32 / 2);
                    let to = match side {
                        Side::Left => (m.x, mid_y),
                        Side::Right => (m.x + m.w as i32 - 1, mid_y),
                        Side::Top => (mid_x, m.y),
                        Side::Bottom => (mid_x, m.y + m.h as i32 - 1),
                    };
                    let v = e.virtual_cursor().unwrap();
                    e.on_raw_motion(to.0 - v.0, to.1 - v.1, &mut out);
                    assert_eq!(e.virtual_cursor(), Some(to), "monitor {i} {side}");
                    assert!(e.on_button(BUTTON_LEFT, true, &mut out));
                    r.set_on(Some(1));
                    let n = crate::drag::side_number(side);
                    assert!(r.set_over(1, n, vec!["a.txt".into()]));
                    let (dx, dy) = match side {
                        Side::Left => (-5, 0),
                        Side::Right => (5, 0),
                        Side::Top => (0, -5),
                        Side::Bottom => (0, 5),
                    };
                    out.clear();
                    e.on_raw_motion(dx, dy, &mut out);
                    let left = out
                        .iter()
                        .any(|o| matches!(o, Out::Send(Msg::DragSend { .. })));
                    let told = exits.contains(&proto::DragExit {
                        monitor: i as u16,
                        side: n,
                    });
                    assert_eq!(left, told, "monitor {i} {side}: {out:?}");
                    // Back at the cut: on the server border on that side.
                    let back = match (i, side) {
                        (0, Side::Right) => Some((4, 540)),
                        (1, Side::Left) => Some((1915, 540)),
                        _ => None,
                    };
                    assert_eq!(edge_left(&out), back, "monitor {i} {side}");
                }
            }
        }
    }

    #[test]
    fn a_split_client_that_comes_back_whole_leaves_where_it_was_entered() {
        let (mut e, s) = split(vec![named("mac", None, Side::Left)], DESK, desk_monitors());
        let mut out = Vec::new();
        assert!(e.on_local_move(&border(Side::Right, 540), &mut out));
        // The big monitor is unplugged: the laptop alone connects again.
        let laptop = Size { w: 1512, h: 982 };
        let one = Monitors::new(&[proto::Monitor {
            x: 0,
            y: 0,
            w: 1512,
            h: 982,
        }]);
        s.live.hand_over(
            0,
            1,
            Present {
                id: 3,
                size: laptop,
                scale_pct: 100,
                monitors: one,
            },
        );
        out.clear();
        e.on_raw_motion(0, 0, &mut out);
        assert_eq!(out[2], Out::Send(Msg::Enter { x: 1511, y: 949 }), "{out:?}");
        assert!(e.is_remote());
        // Whole now, the way back is its right border, to the server border
        // it was entered on.
        out.clear();
        e.on_raw_motion(1, 0, &mut out);
        assert!(!e.is_remote(), "{out:?}");
        assert_eq!(edge_left(&out).map(|w| w.0), Some(1917));
    }

    /// Has `e` cross as `c` says, and returns where to change it later.
    fn cross_by(e: &mut Engine, c: Crossing) -> &'static AtomicU64 {
        let at: &'static AtomicU64 = Box::leak(Box::new(AtomicU64::new(crossing::pack(c))));
        e.crossing = at;
        e.set_monitors(&[MON]);
        at
    }

    fn combo(s: &str) -> Combo {
        s.parse().unwrap()
    }

    fn held(keys: &str) -> Crossing {
        Crossing {
            cross: Cross::Held(combo(keys)),
            next_screen: None,
        }
    }

    fn hotkey(cross: Cross) -> Crossing {
        Crossing {
            cross,
            next_screen: Some(combo("ctrl+alt+right")),
        }
    }

    const CTRL: u32 = 29;
    const ALT: u32 = 56;
    const RIGHT_KEY: u32 = 106;
    const SPACE: u32 = 57;
    const KEY_A: u32 = 30;

    fn key(code: u32, down: bool) -> Out {
        Out::Send(Msg::Key { code, down })
    }

    /// Presses the hotkey's modifiers, then its key; whether that one was
    /// swallowed.
    fn press_hotkey(e: &mut Engine, out: &mut Vec<Out>) -> bool {
        e.on_evdev_key(CTRL, true, out);
        e.on_evdev_key(ALT, true, out);
        e.on_evdev_key(RIGHT_KEY, true, out)
    }

    fn release_hotkey(e: &mut Engine, out: &mut Vec<Out>) {
        for code in [RIGHT_KEY, ALT, CTRL] {
            e.on_evdev_key(code, false, out);
        }
    }

    fn keys_sent(out: &[Out]) -> Vec<(u32, bool)> {
        out.iter()
            .filter_map(|o| match o {
                Out::Send(Msg::Key { code, down }) => Some((*code, *down)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn held_keys_let_the_cursor_go_over_and_do_not_go_with_it() {
        for keys in ["ctrl", "ctrl+space"] {
            let mut e = single(RIGHT, CLIENT);
            cross_by(&mut e, held(keys));
            let mut out = Vec::new();
            assert!(!e.would_enter(&hit(1919, 540)));
            assert!(!e.on_local_move(&hit(1919, 540), &mut out), "{keys}");
            assert!(!e.on_evdev_key(CTRL, true, &mut out), "not kept from here");
            if keys == "ctrl+space" {
                assert!(!e.on_local_move(&hit(1919, 540), &mut out));
                assert!(!e.on_evdev_key(SPACE, true, &mut out));
            }
            assert!(e.would_enter(&hit(1919, 540)));
            assert!(out.is_empty());
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            out.clear();
            // Its repeats and release are not the client's, and the release
            // is the server's own system's.
            assert!(e.on_evdev_key(CTRL, true, &mut out));
            assert!(!e.on_evdev_key(CTRL, false, &mut out));
            assert!(out.is_empty(), "{out:?}");
            // Pressed again it is a key as any other.
            assert!(e.on_evdev_key(CTRL, true, &mut out));
            assert!(e.on_evdev_key(CTRL, false, &mut out));
            assert_eq!(out, [key(CTRL, true), key(CTRL, false)]);
        }
    }

    #[test]
    fn either_key_of_a_pair_counts_and_other_keys_go_along() {
        const RIGHT_CTRL: u32 = 97;
        let mut e = single(RIGHT, CLIENT);
        cross_by(&mut e, held("ctrl"));
        let mut out = Vec::new();
        e.on_key(0xA3, 0x1D, true, true, &mut out);
        e.on_key(VK_A, 0x1E, false, true, &mut out);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        out.clear();
        assert!(e.on_key(0xA3, 0x1D, true, true, &mut out));
        assert!(out.is_empty());
        // Not one of the keys held for it: its repeat goes to the client.
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert_eq!(out, [key(KEY_A, true)]);
        assert!(!e.on_key(0xA3, 0x1D, true, false, &mut out));
        assert_eq!(e.down & key_bit(RIGHT_CTRL), 0);
    }

    #[test]
    fn back_to_the_server_no_key_is_needed_and_to_another_client_it_is() {
        let (mut e, _s) = row();
        cross_by(&mut e, held("ctrl"));
        let mut out = Vec::new();
        e.on_evdev_key(CTRL, true, &mut out);
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_evdev_key(CTRL, false, &mut out);
        // Over to b not without the key: it stops at the border of a.
        e.on_raw_motion(1919, 0, &mut out);
        out.clear();
        e.on_raw_motion(5, 0, &mut out);
        assert_eq!(e.virtual_cursor(), Some((1919, 300)));
        assert!(!out.contains(&Out::Target(20)));
        e.on_evdev_key(CTRL, true, &mut out);
        out.clear();
        e.on_raw_motion(5, 0, &mut out);
        assert_eq!(
            out,
            [
                key(CTRL, false),
                Out::Send(Msg::Leave),
                Out::Target(20),
                Out::Send(Msg::Enter { x: 0, y: 300 }),
            ]
        );
        out.clear();
        assert!(e.on_evdev_key(CTRL, true, &mut out));
        assert!(e.on_evdev_key(CTRL, false, &mut out));
        assert!(out.is_empty(), "{out:?}");
        // From a to the server, with nothing held.
        let (mut e, _s) = row();
        cross_by(&mut e, held("ctrl"));
        e.on_evdev_key(CTRL, true, &mut out);
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_evdev_key(CTRL, false, &mut out);
        e.on_raw_motion(-1, 0, &mut out);
        assert!(!e.is_remote());
    }

    #[test]
    fn the_modifiers_the_desktop_tells_of_count_as_held() {
        let mut e = single(RIGHT, CLIENT);
        cross_by(&mut e, held("ctrl"));
        let mut out = Vec::new();
        e.sync_mods(Mods::CTRL);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        out.clear();
        // It was the right one: its release is known for the same key.
        assert!(!e.on_evdev_key(97, false, &mut out));
        assert_eq!((e.down, e.muted), (0, 0));
        e.sync_mods(Mods::ALT);
        e.sync_mods(Mods::NONE);
        assert_eq!(e.down, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn what_the_system_says_of_a_key_wins_on_the_server() {
        // Ctrl went up unseen, or down unseen.
        for (seen, is) in [(true, false), (false, true)] {
            let mut e = single(RIGHT, CLIENT).with_key_state(if is {
                |c| Some(c == CTRL)
            } else {
                |_| Some(false)
            });
            cross_by(&mut e, held("ctrl"));
            let mut out = Vec::new();
            e.on_evdev_key(CTRL, seen, &mut out);
            assert_eq!(e.on_local_move(&hit(1919, 540), &mut out), is);
        }
        // Where it cannot tell, what was seen counts.
        let mut e = single(RIGHT, CLIENT).with_key_state(|_| None);
        cross_by(&mut e, held("ctrl"));
        let mut out = Vec::new();
        e.on_evdev_key(CTRL, true, &mut out);
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
    }

    #[test]
    fn keys_gone_unseen_are_not_held_any_more() {
        let mut e = single(RIGHT, CLIENT);
        cross_by(&mut e, held("ctrl"));
        let mut out = Vec::new();
        e.on_evdev_key(CTRL, true, &mut out);
        e.let_go_unseen(&mut out);
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
    }

    #[test]
    fn a_lone_alt_or_windows_key_is_told_of_once() {
        for (keys, code, lone) in [("alt", ALT, true), ("ctrl", CTRL, false)] {
            let mut e = single(RIGHT, CLIENT);
            cross_by(&mut e, held(keys));
            let mut out = Vec::new();
            e.on_evdev_key(code, true, &mut out);
            assert!(!e.take_lone_modifier());
            assert!(e.on_local_move(&hit(1919, 540), &mut out));
            assert_eq!(e.take_lone_modifier(), lone);
            assert!(!e.take_lone_modifier());
        }
    }

    #[test]
    fn with_the_hotkey_only_no_border_is_crossed_either_way() {
        let mut e = single(RIGHT, CLIENT);
        cross_by(&mut e, hotkey(Cross::HotkeyOnly));
        let mut out = Vec::new();
        assert!(!e.would_enter(&hit(1919, 540)));
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        assert!(press_hotkey(&mut e, &mut out));
        assert!(e.is_remote());
        e.on_raw_motion(-5000, 0, &mut out);
        assert!(e.is_remote());
        assert_eq!(e.virtual_cursor(), Some((0, 720)));
    }

    #[test]
    fn with_the_hotkey_only_and_none_set_the_cursor_can_still_go_back() {
        let (mut e, _s) = row();
        let c = cross_by(&mut e, Crossing::default());
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 300), &mut out));
        e.on_raw_motion(1920, 0, &mut out);
        assert_eq!(e.virtual_cursor(), Some((0, 300)), "on b");
        let only = Crossing {
            cross: Cross::HotkeyOnly,
            next_screen: None,
        };
        c.store(crossing::pack(only), Ordering::Relaxed);
        e.on_raw_motion(-1, 0, &mut out);
        assert_eq!(e.virtual_cursor(), Some((1919, 300)), "on a");
        e.on_raw_motion(1, 0, &mut out);
        assert_eq!(e.virtual_cursor(), Some((1919, 300)), "not on to b");
        e.on_raw_motion(-1920, 0, &mut out);
        assert!(!e.is_remote());
    }

    #[test]
    fn the_hotkey_goes_through_the_clients_and_back_to_the_middle_of_the_server() {
        let (mut e, _s) = row();
        cross_by(&mut e, hotkey(Cross::Free));
        let mut out = Vec::new();
        assert!(press_hotkey(&mut e, &mut out));
        assert_eq!(
            out,
            [
                Out::Target(10),
                Out::Entered {
                    client: (960, 540),
                    server: (1919, 540)
                }
            ]
        );
        out.clear();
        // Held on: not on to the next one, and nothing for the client.
        for _ in 0..3 {
            assert!(e.on_evdev_key(RIGHT_KEY, true, &mut out));
        }
        release_hotkey(&mut e, &mut out);
        assert!(out.is_empty(), "{out:?}");

        // The modifiers go to the client, as they may be for it; the key
        // does not, and they go up before the cursor leaves.
        assert!(press_hotkey(&mut e, &mut out));
        assert_eq!(
            out,
            [
                key(CTRL, true),
                key(ALT, true),
                key(ALT, false),
                key(CTRL, false),
                Out::Send(Msg::Leave),
                Out::Target(20),
                Out::Send(Msg::Enter { x: 640, y: 360 }),
            ]
        );
        out.clear();
        e.on_evdev_key(CTRL, true, &mut out);
        release_hotkey(&mut e, &mut out);
        assert!(out.is_empty(), "{out:?}");

        // From the last one to the middle of the server.
        assert!(press_hotkey(&mut e, &mut out));
        assert_eq!(keys_sent(&out[..2]), [(CTRL, true), (ALT, true)]);
        assert_eq!(
            out.last(),
            Some(&Out::Left {
                reason: LeaveReason::Hotkey,
                warp: (960, 540)
            })
        );
        assert!(!e.is_remote());
        out.clear();
        // Held on there: neither back nor for the server's own system, which
        // did not see it go down.
        assert!(e.on_evdev_key(RIGHT_KEY, true, &mut out));
        assert!(e.on_evdev_key(RIGHT_KEY, false, &mut out));
        assert!(!e.is_remote() && out.is_empty());
        assert!(e.on_evdev_key(RIGHT_KEY, true, &mut out), "pressed again");
        assert!(e.is_remote());
    }

    #[test]
    fn a_hotkey_told_by_the_system_goes_once_however_long_it_is_held() {
        let mut e = single(RIGHT, CLIENT);
        cross_by(&mut e, hotkey(Cross::HotkeyOnly));
        let mut out = Vec::new();
        assert!(e.hotkey_told(true, &mut out));
        out.clear();
        // It repeats, and goes up.
        for down in [true, true, false] {
            assert!(e.on_evdev_key(RIGHT_KEY, down, &mut out));
        }
        assert!(e.is_remote() && keys_sent(&out).is_empty());
        // Pressed again with the modifiers kept down.
        e.on_evdev_key(RIGHT_KEY, true, &mut out);
        assert!(!e.is_remote());

        // Let go of before the capture saw anything.
        for told_late in [true, false] {
            assert!(e.hotkey_told(told_late, &mut out));
            e.hotkey_told_up();
            out.clear();
            e.on_evdev_key(RIGHT_KEY, true, &mut out);
            e.on_evdev_key(RIGHT_KEY, false, &mut out);
            assert!(e.is_remote());
            assert_eq!(keys_sent(&out).len(), 2);
            e.release(&mut out);
        }
    }

    #[test]
    fn the_hotkey_goes_on_with_its_modifiers_kept_down() {
        const VK_LMENU: u32 = 0xA4;
        const VK_RIGHT: u32 = 0x27;
        // Windows does not know of a key whose press was swallowed.
        let mut e = single(RIGHT, CLIENT).with_key_state(|_| Some(false));
        cross_by(&mut e, hotkey(Cross::Free));
        let mut out = Vec::new();
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_key(VK_LMENU, 0x38, false, true, &mut out));
        for remote in [false, true, false] {
            assert!(e.on_key(VK_RIGHT, 0x4D, true, true, &mut out));
            assert_eq!(e.is_remote(), remote);
            assert!(e.on_key(VK_RIGHT, 0x4D, true, false, &mut out));
        }
        // Let go of, they are up as Windows says.
        e.on_key(VK_LCONTROL, 0x1D, false, false, &mut out);
        e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out);
        assert!(!e.on_key(VK_RIGHT, 0x4D, true, true, &mut out));
    }

    #[test]
    fn after_the_hotkey_a_border_leads_back_as_after_crossing_it() {
        let mut e = single(RIGHT, CLIENT);
        cross_by(&mut e, hotkey(Cross::Free));
        let mut out = Vec::new();
        press_hotkey(&mut e, &mut out);
        out.clear();
        e.on_raw_motion(-5000, 0, &mut out);
        assert_eq!(
            out,
            [Out::Left {
                reason: LeaveReason::Edge,
                warp: (2, 540)
            }]
        );
    }

    #[test]
    fn the_hotkey_skips_a_client_that_is_gone() {
        let (mut e, s) = row();
        cross_by(&mut e, hotkey(Cross::Free));
        s.live.set(0, None);
        let mut out = Vec::new();
        assert!(press_hotkey(&mut e, &mut out));
        assert_eq!(out[0], Out::Target(20));
        // With the one between gone, its border leads to the server.
        out.clear();
        e.on_raw_motion(-5000, 0, &mut out);
        assert!(!e.is_remote());
        assert_eq!(edge_left(&out).map(|w| w.0), Some(2));
        // With none there the keys are the server's own.
        s.live.set(1, None);
        release_hotkey(&mut e, &mut out);
        out.clear();
        assert!(!press_hotkey(&mut e, &mut out));
        assert!(!e.on_evdev_key(RIGHT_KEY, false, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn the_hotkey_is_its_own_modifiers_and_no_others() {
        let mut e = single(RIGHT, CLIENT);
        cross_by(&mut e, hotkey(Cross::Free));
        let mut out = Vec::new();
        assert!(!e.on_evdev_key(CTRL, true, &mut out));
        assert!(!e.on_evdev_key(RIGHT_KEY, true, &mut out));
        e.on_evdev_key(RIGHT_KEY, false, &mut out);
        e.on_evdev_key(42, true, &mut out);
        assert!(!press_hotkey(&mut e, &mut out));
        assert!(!e.is_remote());
    }

    #[test]
    fn the_hotkey_moves_nothing_with_a_button_held_or_the_session_locked() {
        static LOCK: AtomicBool = AtomicBool::new(false);
        let mut e = single(RIGHT, CLIENT);
        e.lock = &LOCK;
        cross_by(&mut e, hotkey(Cross::Free));
        let mut out = Vec::new();
        e.on_button(BUTTON_LEFT, true, &mut out);
        assert!(!press_hotkey(&mut e, &mut out));
        release_hotkey(&mut e, &mut out);
        e.on_button(BUTTON_LEFT, false, &mut out);
        LOCK.store(true, Ordering::Relaxed);
        assert!(!press_hotkey(&mut e, &mut out));
        release_hotkey(&mut e, &mut out);
        assert!(out.is_empty() && !e.is_remote());
        LOCK.store(false, Ordering::Relaxed);
        assert!(press_hotkey(&mut e, &mut out));
        release_hotkey(&mut e, &mut out);
        // On the client: the cursor stays, and the key is still not sent.
        e.on_button(BUTTON_LEFT, true, &mut out);
        out.clear();
        assert!(press_hotkey(&mut e, &mut out));
        assert!(e.is_remote());
        assert_eq!(out, [key(CTRL, true), key(ALT, true)]);
    }

    #[test]
    fn the_hotkey_goes_to_the_middle_of_a_clients_first_monitor() {
        let mut e = single(RIGHT, CLIENT);
        cross_by(&mut e, hotkey(Cross::Free));
        let m = |x, w| proto::Monitor {
            x,
            y: 0,
            w,
            h: 1080,
        };
        e.live.set(
            0,
            Some(Present {
                id: 1,
                size: Size { w: 3200, h: 1080 },
                scale_pct: 100,
                monitors: Monitors::new(&[m(1280, 1920), m(0, 1280)]),
            }),
        );
        let mut out = Vec::new();
        assert!(press_hotkey(&mut e, &mut out));
        assert_eq!(e.virtual_cursor(), Some((2240, 540)));
    }

    #[test]
    fn a_change_of_how_to_cross_counts_from_the_next_event() {
        let mut e = single(RIGHT, CLIENT);
        let c = cross_by(&mut e, held("alt"));
        let set = |to: Crossing| c.store(crossing::pack(to), Ordering::Relaxed);
        let mut out = Vec::new();
        e.on_evdev_key(CTRL, true, &mut out);
        assert!(!e.on_local_move(&hit(1919, 540), &mut out));
        // Ctrl is down already as it comes to be the key.
        set(held("ctrl"));
        assert!(e.on_local_move(&hit(1919, 540), &mut out));
        set(hotkey(Cross::HotkeyOnly));
        e.on_raw_motion(-5, 0, &mut out);
        assert!(e.is_remote());
        set(Crossing::default());
        e.on_raw_motion(-5, 0, &mut out);
        assert!(!e.is_remote());
        assert!(!press_hotkey(&mut e, &mut out), "no hotkey any more");
    }
}
