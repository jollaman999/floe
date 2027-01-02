//! The side a file drag starts on: learns which files the user drags toward
//! another screen.

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use crate::{Rect, Side};

/// Longest the button-up of a drag that crossed waits for the drag to be
/// declined ([`DragSource::crossing`]). Longer on a Mac, which tells of the
/// drag there only once it took the moves that bring it there: on a very busy
/// one that took 1.4 s.
pub const DECLINE_WAIT: Duration =
    Duration::from_millis(if cfg!(target_os = "macos") { 2000 } else { 200 });

/// Told that a drag may begin: see [`CursorState::on_stir`]. It returns at
/// once, on any thread.
pub type Stir = Arc<dyn Fn() + Send + Sync>;

/// How near a border the cursor has to be, in pixels, for a held button to
/// bring up what a source puts there on Windows: a click or a stroke farther
/// in leaves the windows above it as they are, so the program under the
/// cursor keeps the cursor it set (a drawing program's cross, for one).
pub const NEAR_BORDER: i32 = 200;

/// How long after a press a source may be told to look at once: before, what
/// it brings up at the border could take the press, or a short click there.
pub const PRESS_LANDED: Duration = Duration::from_millis(40);

/// How long after the cursor crossed the files of its drag still go over with
/// it when the drag's program was asked for them by then: a file manager just
/// opened takes its time to answer for the first time (1.8 s was seen on a
/// busy computer).
pub const LATE_LIST: Duration = Duration::from_secs(3);

/// How long a source on Wayland waits after a crossing for the files of a
/// drag before it has the drag declined: `late_drag`, and [`LATE_LIST`] with
/// its list `awaited`, while the cursor is `away`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn late_for(late_drag: Duration, awaited: bool, away: bool) -> Duration {
    match awaited && away {
        true => late_drag.max(LATE_LIST),
        false => late_drag,
    }
}

/// When a source is to look at once, rather than at its next regular look:
/// as the cursor comes near a border with a button held.
#[derive(Debug, Default)]
pub struct Approach {
    /// When a button went down last.
    pressed: Option<Instant>,
    /// Moves told of since the cursor came near, for each side (see
    /// [`near_edges`]).
    told: [u8; 4],
}

impl Approach {
    /// A button went down at `now`.
    pub fn pressed(&mut self, now: Instant) {
        self.pressed = Some(now);
        self.told = [0; 4];
    }

    /// The cursor moves at `now` with a button held, to `near` a border on
    /// each side or not: whether to have the source look
    /// ([`CursorState::on_stir`]). Twice each time it comes near one, however
    /// long it stays: the move told of may not be made yet as the source
    /// looks, and is at the next one.
    pub fn moved(&mut self, near: [bool; 4], now: Instant) -> bool {
        let landed = |at| now.duration_since(at) >= PRESS_LANDED;
        let landed = self.pressed.is_some_and(landed);
        let mut tell = false;
        for (told, near) in self.told.iter_mut().zip(near) {
            if !near || !landed {
                *told = 0;
            } else if *told < 2 {
                *told += 1;
                tell = true;
            }
        }
        tell
    }
}

/// Whether `(x, y)` is within [`NEAR_BORDER`] of the left, right, top and
/// bottom edge of the monitor `area` it is on.
pub fn near_edges((x, y): (i32, i32), area: Rect) -> [bool; 4] {
    [
        x < area.left + NEAR_BORDER,
        x >= area.right - NEAR_BORDER,
        y < area.top + NEAR_BORDER,
        y >= area.bottom - NEAR_BORDER,
    ]
}

/// Where the cursor is, for an [`OnFiles`] to tell its source.
pub trait CursorState: Send + Sync {
    /// Whether the cursor is on a client now.
    fn away(&self) -> bool;

    /// How many times the cursor went over to a client.
    fn crossings(&self) -> u64;

    /// How many times the source was asked to catch up (see
    /// [`DragSource::catches_up`]). Never, by default.
    fn catch_up(&self) -> u64 {
        0
    }

    /// The source handled every event of a drag that reached it before it
    /// saw catch-up `n`.
    fn caught_up(&self, n: u64) {
        let _ = n;
    }

    /// The drag that crossed last ([`DragSource::crossed`]) was called off
    /// here, by an Escape from before it crossed. Nothing, by default.
    fn called_off(&self) {}

    /// Whether a drag may be on its way to the border the source watches: a
    /// button is held with the cursor near it. Always, by default.
    fn near(&self) -> bool {
        true
    }

    /// Where the cursor is when it is at the border the source watches with a
    /// button of a drag held: on the last pixel, where a drag comes to rest
    /// that goes over. `None` elsewhere, and when not told, as by default.
    fn at_border(&self) -> Option<(i32, i32)> {
        None
    }

    /// Has the system look again at what is under the cursor, with a move to
    /// where it is already. Nothing, by default.
    fn look_again(&self) {}

    /// Has `stir` called from now on, in place of the one before, whenever
    /// a drag may begin: a button went down here, or on a client, the cursor
    /// came here, where its buttons are then to be looked at until it is
    /// away, or its presses heard. On Windows also as the cursor comes near a
    /// border with a button held ([`Approach`]). False when it is not told of that, as by default.
    fn on_stir(&self, stir: Stir) -> bool {
        let _ = stir;
        false
    }
}

/// Called by a source with the files of a drag; see [`DragSource::start`].
/// Also tells the source where the cursor is ([`OnFiles::away`]), for
/// drags it loses sight of on the way out.
pub struct OnFiles {
    report: Box<dyn Fn(Vec<PathBuf>) + Send + Sync>,
    state: Arc<dyn CursorState>,
}

impl Deref for OnFiles {
    type Target = dyn Fn(Vec<PathBuf>) + Send + Sync;

    fn deref(&self) -> &Self::Target {
        &*self.report
    }
}

impl OnFiles {
    /// Reports files through `report`, and the cursor as `state` says.
    pub fn new(
        report: Box<dyn Fn(Vec<PathBuf>) + Send + Sync>,
        state: Arc<dyn CursorState>,
    ) -> OnFiles {
        OnFiles { report, state }
    }

    /// Whether the cursor is on a client now.
    pub fn away(&self) -> bool {
        self.state.away()
    }

    /// How many times the cursor went over to a client, with a drag or
    /// without: a source sees a change even when the cursor is back by the
    /// time it looks.
    pub fn crossings(&self) -> u64 {
        self.state.crossings()
    }

    /// How many times the source was asked to catch up.
    pub fn catch_up(&self) -> u64 {
        self.state.catch_up()
    }

    /// Every drag event that reached the source before it saw catch-up `n`
    /// was handled (and its files reported).
    pub fn caught_up(&self, n: u64) {
        self.state.caught_up(n);
    }

    /// The drag that crossed last was called off here (see
    /// [`CursorState::called_off`]).
    pub fn called_off(&self) {
        self.state.called_off();
    }

    /// Whether a drag may be on its way to the border the source watches
    /// (see [`CursorState::near`]).
    pub fn near(&self) -> bool {
        self.state.near()
    }

    /// Where the cursor is, at the border with a button of a drag held (see
    /// [`CursorState::at_border`]).
    pub fn at_border(&self) -> Option<(i32, i32)> {
        self.state.at_border()
    }

    /// Has the system look again at what is under the cursor (see
    /// [`CursorState::look_again`]).
    pub fn look_again(&self) {
        self.state.look_again();
    }

    /// Has `stir` called whenever a drag may begin (see
    /// [`CursorState::on_stir`]).
    pub fn on_stir(&self, stir: Stir) -> bool {
        self.state.on_stir(stir)
    }
}

/// How long a drag is at rest on a strip that was not told of it before the
/// system is to look again, how long until it is once more, and how often at
/// most: a program may take its time to start the drag, and macOS a second
/// from then to be ready.
#[cfg_attr(windows, allow(dead_code))]
const ASK_EVERY: Duration = Duration::from_millis(100);
#[cfg_attr(windows, allow(dead_code))]
const ASKS: u32 = 12;

/// The cursor at rest on a strip, a button down and no drag told of there.
#[derive(Debug)]
#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct Rest<P> {
    /// Where, and when it came there or the system was last to look again;
    /// `None` when it is not on one.
    at: Option<(P, Instant)>,
    /// How often the system was to look again there.
    asked: u32,
}

impl<P> Default for Rest<P> {
    fn default() -> Rest<P> {
        Rest { at: None, asked: 0 }
    }
}

#[cfg_attr(windows, allow(dead_code))]
impl<P: PartialEq> Rest<P> {
    /// Whether the system is to look again now. `at`: where on a strip the
    /// cursor is, if it is there with a button down and the strip was told of
    /// no drag.
    pub fn asks(&mut self, at: Option<P>, now: Instant) -> bool {
        match (at, &mut self.at) {
            (Some(at), Some((was, last))) if at == *was => {
                let due = self.asked < ASKS && now - *last >= ASK_EVERY;
                if due {
                    *last = now;
                    self.asked += 1;
                }
                due
            }
            (at, _) => {
                *self = Rest {
                    at: at.map(|at| (at, now)),
                    asked: 0,
                };
                false
            }
        }
    }
}

/// A server border that leads to a client: where a source puts its drop
/// target. Same meaning as the server's `layout::Root`: `side` of the server
/// desktop, on monitor number `server_monitor` of the OS monitor list when
/// `Some`, else the outer border of the whole desktop on that side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    pub side: Side,
    pub server_monitor: Option<usize>,
}

/// Learns which files the user drags toward a client screen.
///
/// The server's hub opens one and calls `start` when the input capture
/// starts, `crossed` when a drag went over to a client, `end_drag` when that
/// drag is over there, and `stop` when the capture stops; all on the hub
/// thread, so they must return quickly.
pub trait DragSource: Send {
    /// Watches `edges` for a drag of files from another program. While a
    /// file drag is over an edge, calls `on_files(paths)` with its local
    /// paths (absolute, non-empty). When that drag leaves the edge again, is
    /// dropped or called off locally, calls `on_files(vec![])`. `on_files`
    /// may be called from any thread; the last call counts. It also tells
    /// when the cursor goes over to a client and comes back. An error
    /// leaves file drag off.
    fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String>;

    /// The cursor crossed to a client with the drag last reported. The
    /// local button-up that follows goes to the client, not to the local
    /// system, so the local drag stays alive until [`DragSource::end_drag`].
    fn crossed(&mut self) {}

    /// As `crossed`, which it calls by default, for a caller that keeps the
    /// button-up back itself: told or hung up on once the drag is declined,
    /// for the button-up to drop nothing. `None`: it need not wait.
    fn crossing(&mut self) -> Option<Receiver<()>> {
        self.crossed();
        None
    }

    /// The drag that crossed is over on the client side: its button went
    /// up there (the drop), it was called off there or here, or the cursor
    /// came back without its button. The source ends the local drag by
    /// declining it on its own drop target, never letting it fall onto
    /// another window. Called once per crossed drag.
    fn end_drag(&mut self);

    /// The cursor came back from the client with the button of the drag that
    /// crossed, of `paths`, still held: that drag goes on here, and is
    /// reported again at an edge as a new one. In place of `end_drag`, which
    /// it is by default, for a source that cannot go on with it.
    fn goes_on(&mut self, paths: Vec<PathBuf>) {
        let _ = paths;
        self.end_drag();
    }

    /// The button went up on a client and no drag went over, nor will: one the
    /// source knows to have been on an edge as the
    /// cursor crossed is ended as by `end_drag`, as the local system did not
    /// see its button-up. Does nothing by default, for a source that ends it
    /// by itself.
    fn end_unsent(&mut self) {}

    /// Stops watching and removes what `start` made.
    fn stop(&mut self);

    /// True when the source may report a drag after the drag is over (it
    /// learns of it from a queue of its own): it then answers each catch-up
    /// ([`OnFiles::catch_up`]) once it handled what came before it. False
    /// when it reports a drag only while the drag runs, as a drop target
    /// the drag calls.
    fn catches_up(&self) -> bool {
        false
    }
}

/// The top-level names the client sees for `paths`, as the file copy names
/// them (see `clip::files::list::names_of`): each item's file name, made fit
/// for a copy, with a number when an earlier one has the same name.
pub fn names_of(paths: &[PathBuf]) -> Vec<String> {
    clip::files::list::names_of(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|n| PathBuf::from("/src").join(n))
            .collect()
    }

    #[test]
    fn names_follow_the_file_copy() {
        assert_eq!(
            names_of(&paths(&["a.txt", "Dir", "A.TXT", "b"])),
            ["a.txt", "Dir", "A (2).TXT", "b"]
        );
        // A name with a colon, which only a system other than Windows has
        // (there `c:` starts a path on drive C).
        #[cfg(not(windows))]
        assert_eq!(names_of(&paths(&["c:d"])), ["c_d"]);
        assert!(names_of(&[PathBuf::from("/")]).is_empty());
    }

    #[test]
    fn the_system_is_to_look_again_for_a_while_at_a_drag_at_rest_on_a_strip() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let at = |y| Some((1919, y));
        let mut r = Rest::default();
        // Not while it moves along the strip, nor elsewhere.
        for t in 0..100 {
            assert!(!r.asks(at(t), ms(10 * t)));
            assert!(!Rest::<(i32, u64)>::default().asks(None, ms(10 * t)));
        }
        // At rest, looked at every 10 ms: so many times, and no more.
        let asked = |r: &mut Rest<(i32, u64)>, from: u64| -> Vec<u64> {
            (0..500)
                .map(|t| 10 * t)
                .filter(|t| r.asks(at(99), ms(from + t)))
                .collect()
        };
        let all: Vec<u64> = (1..=12).map(|n| 100 * n).collect();
        let mut r = Rest::default();
        assert_eq!(asked(&mut r, 1000), all);
        // Told of the drag, or the button up; then once more at rest there.
        assert!(!r.asks(None, ms(6000)));
        assert_eq!(asked(&mut r, 7000), all);
        // A look that comes late asks once, and the next is no sooner for it.
        let mut r = Rest::default();
        assert!(!r.asks(at(1), ms(0)) && r.asks(at(1), ms(450)));
        assert!(!r.asks(at(1), ms(540)) && r.asks(at(1), ms(550)));
    }
}
