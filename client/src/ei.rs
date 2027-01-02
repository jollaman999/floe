//! The injector: a libei sender on the socket the RemoteDesktop portal hands
//! out, on two threads of its own.
//!
//! The `inject` thread blocks on the commands and injects each batch as soon
//! as it arrives; the motion thread injects motion itself (see
//! `DirectMotion`). The `libei` thread sleeps in `poll` on the libei socket and
//! on the portal session's [`Wake`], so pings, device changes and the end of
//! the session are seen as they come; while the socket is full it waits for
//! room there too, and sends what was left, of moves in a row the newest
//! alone. A compositor that stays behind gets moves further apart (see
//! [`Pace`]). They share the devices and the screen under a lock. Neither wakes
//! up while nothing happens.

use std::collections::BTreeSet;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::status::Status;
use proto::wake::Wake;

use reis::PendingRequestResult;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent, EiEventConverter};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::ClientError;
use crate::answers::{self, Answers, Reading};
use crate::cliplink::ClipLink;
use crate::inject::{
    self, Cmd, CmdReceiver, Ignored, InputCost, Keep, MoveNow, Op, Pos, Rect, Screen, Shared,
    State, cmd_channel, coalesce,
};
use crate::portal;
use crate::session::{Event, InjectorHandle};
use crate::wlr::writable;

/// How long after the session starts libei has to offer an absolute pointer
/// before the user is told there is none.
const DEVICE_WAIT: Duration = Duration::from_secs(10);
/// Told then.
const NO_SCREEN: &str = "libei offered no absolute pointer with a region";
const STATS_EVERY: Duration = Duration::from_secs(1);
/// Longest wait, once the `inject` thread has ended, for a compositor that
/// does not read to take the last input (the release of what is held).
const LAST_WAIT: Duration = Duration::from_secs(1);
/// How much later one more absolute move and frame before the newest of a
/// burst makes the newest (see [`crate::inject::STROKE_BUDGET`]). The
/// requests are only written, so it is not measured as it goes: taken as for
/// an X server, not measured on a compositor.
const MOVE_COST: InputCost = InputCost::new(Duration::from_micros(50));
/// The send buffer asked for on the socket the input goes out on. The kernel
/// doubles it and counts some 800 bytes for a move sent on its own, so it is
/// full with about 30 moves that were not read, and has room again once
/// three quarters of that were. The usual one takes some 280: a compositor or
/// X server that was busy for a moment went through all of them before the
/// newest. Not smaller, so that one that reads once a frame (16 moves at
/// 1000 a second and 60 Hz) does not find it full.
const SEND_BUFFER: usize = 12 * 1024;

/// Has `socket`, a Unix one, take no more than [`SEND_BUFFER`] says. Where
/// that fails the input still goes in, later when the other side is busy.
pub(crate) fn keep_queue_short(socket: impl AsFd) {
    if let Err(e) = rustix::net::sockopt::set_socket_send_buffer_size(socket, SEND_BUFFER) {
        log(format!("input socket buffer: {e}"));
    }
}

/// How often a socket that was full is looked at while moves go out, and how
/// many looks tell whether the compositor stays behind.
const LOOK_EVERY: Duration = Duration::from_millis(4);
const LOOKS: u32 = 25;
/// Right after moves were apart, so many looks that find it behind tell that
/// it still is, one that does not making up for two: one that reads once a
/// frame does not come to as many. The socket is not to fill up first, with
/// all it holds late and nothing drawn.
const LOOKS_AGAIN: u32 = 8;
/// Most looks one time the socket was full counts for. Only where it had room
/// for no longer than this before, or was found behind in between: a
/// compositor that did not get to read for a while goes through what waits at
/// once when it does. Moves at 8000 a second fill it again in some 3 to 5 ms,
/// at 1000 a second in 30.
const LOOKS_FULL: u32 = 10;
const REFILLED: Duration = Duration::from_millis(16);
/// What a compositor that is behind gets on top of the time it takes for the
/// moves it is sent, before the next: the time for this many more, to draw.
const REST: u32 = 2;
/// The bounds of the time it is taken to need for a move. With the longest,
/// single moves are 8 ms apart: two in a frame at 60 Hz. That is too little
/// for one that takes longer, so it is [`EACH_LAST`] where it is behind still.
const EACH_MIN: Duration = Duration::from_micros(333);
const EACH_MAX: Duration = Duration::from_micros(2667);
const EACH_LAST: Duration = Duration::from_millis(8);
/// How long moves stay apart before they all go out again: doubled each time
/// the compositor is behind still within [`AGAIN`], up to the longest.
const APART: Duration = Duration::from_millis(250);
const APART_MAX: Duration = Duration::from_secs(4);
const AGAIN: Duration = Duration::from_secs(1);
/// Of the moves of a stroke that wait, those that go in: the newest and those
/// where the stroke turns (see [`line_through`]), in all one for each time
/// this long that they waited and up to so many. A slow compositor is not to
/// be held up by them, and one that stopped for a while takes them at once.
/// Moves that go apart leave time for two such places each, and for as many
/// as a compositor handles in [`STROKE_TURN`]: a sharp turn takes more than
/// that now and then, and the straight parts around it fewer. One that
/// answered that it has none left (see [`crate::answers`]) takes as many at
/// once as one that stopped.
const STROKE_EVERY: Duration = Duration::from_millis(8);
const STROKE_MOST: u32 = 16;
const STROKE_TURN: Duration = Duration::from_millis(10);
/// How far, in pixels, the line through the moves of a stroke that go in may
/// pass from those left out. Places are whole pixels mostly, so that line is
/// off by 0.45 where it goes 1 across for 2 along. With 0.35 a compositor
/// that is behind gets a third more moves, which it then lacks the time to
/// draw for.
const STROKE_OFF: f64 = 0.45;
/// Of a longer run no more moves than this are looked at, those where it
/// turns the most: the time that takes grows with the cube of how many there
/// are, and a button waits for it. With 256 that turn all the time it takes
/// 0.1 ms, up to 0.2; with 48 and the line held against all 256, 0.6 to 0.9
/// (measured, release build at 2.8 GHz).
const STROKE_LOOKED_AT: usize = 32;
/// Most moves of a stroke kept before they are picked from.
const STROKE_RAW: usize = 256;

/// Gives a compositor that takes longer for each move than they come time to
/// draw. One handles input before it draws, so while the socket never runs
/// empty the screen stands still, for as long as the pointer moves. Once the
/// socket was full it is looked at while moves go out; where it mostly has
/// moves waiting, moves go apart for a while (see [`REST`]), the newest
/// each time. Nothing else waits. Costs nothing before the socket was full.
#[derive(Default)]
pub(crate) struct Pace {
    full_since: Option<Instant>,
    /// When it had room again last.
    room_at: Option<Instant>,
    /// Looks since then, and how many of them found moves waiting.
    looked: (u32, u32),
    watch: Option<Watch>,
    /// Moves go apart until then.
    apart: Option<Instant>,
    /// The time a move takes, as the compositor's answers tell (see
    /// [`crate::answers`]).
    takes: Option<Duration>,
    /// By that, or by how fast they went in before.
    each: Duration,
    /// That time bounded by [`EACH_LAST`] alone.
    whole: Duration,
    /// The next may go then.
    next: Option<Instant>,
    /// The thread that sends the waiting move knows of it.
    asked: bool,
    length: Duration,
    /// The buttons held, one bit each.
    held: u32,
    /// Where the last move that went out put the cursor.
    at: Option<(f64, f64)>,
    /// Moves of a stroke queued since they were last picked from.
    raw: usize,
    /// Since when moves of a stroke wait.
    waits: Option<Instant>,
    /// They wait for the compositor to have none left (see
    /// [`STROKE_EVERY`]).
    unanswered: bool,
}

struct Watch {
    at: Instant,
    looks: u32,
    behind: u32,
    since: Instant,
    /// Moves that went out since then.
    sent: u32,
    /// Where moves were apart right before: see [`LOOKS_AGAIN`].
    still: Option<u32>,
}

impl Watch {
    fn new(now: Instant, still: Option<u32>) -> Watch {
        Watch {
            at: now,
            looks: 0,
            behind: 0,
            since: now,
            sent: 0,
            still,
        }
    }

    /// So many looks found it behind, or not.
    fn looked(&mut self, looks: u32, behind: bool) {
        self.looks += looks;
        self.behind += if behind { looks } else { 0 };
        if let Some(n) = &mut self.still {
            *n = if behind {
                *n + looks
            } else {
                n.saturating_sub(2)
            };
        }
    }
}

/// Whether so many of `looks` stand for all.
fn mostly(behind: u32, looks: u32) -> bool {
    looks > 0 && behind * 10 >= looks * 7
}

/// What to do with the moves that wait.
#[derive(Debug, PartialEq)]
pub(crate) enum Turn {
    Send,
    /// Once the socket has room.
    Room,
    After(Duration),
}

impl Pace {
    /// The socket did not take everything.
    pub(crate) fn full(&mut self, now: Instant) {
        self.full_since.get_or_insert(now);
        if self.apart.is_none() {
            self.watch.get_or_insert_with(|| Watch::new(now, None));
        }
    }

    /// It has now.
    pub(crate) fn room(&mut self, now: Instant) {
        let Some(since) = self.full_since.take() else {
            return;
        };
        let had_room = self.room_at.replace(now);
        let (looks, behind) = std::mem::take(&mut self.looked);
        let refilled = had_room.is_some_and(|at| since - at < REFILLED) || mostly(behind, looks);
        if let Some(w) = &mut self.watch {
            let looks = (now - since).as_micros() / LOOK_EVERY.as_micros();
            let counts = refilled || w.still.is_some();
            let most = if counts { LOOKS_FULL } else { 0 };
            let looks = looks.min(most.into()) as u32;
            w.at = now;
            w.looked(looks, true);
            self.judge(now);
        }
    }

    /// A move went out. `read` tells whether the compositor read most of what
    /// it was sent.
    pub(crate) fn moved(&mut self, now: Instant, read: impl FnOnce() -> bool) {
        let Some(w) = &mut self.watch else {
            return;
        };
        let since = now - w.at;
        if self.full_since.is_some() || since < LOOK_EVERY {
            return;
        }
        if since > LOOK_EVERY * LOOKS && w.still.is_none() {
            self.watch = None;
            return;
        }
        w.at = now;
        let behind = !read();
        w.looked(1, behind);
        self.looked.0 += 1;
        self.looked.1 += u32::from(behind);
        self.judge(now);
    }

    fn judge(&mut self, now: Instant) {
        let Some(w) = self.watch.take_if(|w| match w.still {
            Some(n) => n >= LOOKS_AGAIN || now - w.since > AGAIN,
            None => w.looks >= LOOKS,
        }) else {
            return;
        };
        if w.still.is_some_and(|n| n >= LOOKS_AGAIN) {
            self.length = (self.length * 2).min(APART_MAX);
            self.each = self.whole;
        } else if w.still.is_none() && mostly(w.behind, w.looks) {
            self.length = APART;
            let each = (self.takes).unwrap_or_else(|| (now - w.since) / w.sent.max(1));
            self.whole = each.clamp(EACH_MIN, EACH_LAST);
            self.each = self.whole.min(EACH_MAX);
        } else {
            return;
        }
        self.apart = Some(now + self.length);
    }

    /// Whether moves go apart.
    pub(crate) fn apart(&mut self, now: Instant) -> bool {
        let Some(until) = self.apart else {
            return false;
        };
        if now >= until {
            self.apart = None;
            self.watch = Some(Watch::new(now, Some(0)));
        }
        now < until
    }

    /// A move waits: whether the thread that sends it is to be woken.
    pub(crate) fn ask(&mut self) -> bool {
        !std::mem::replace(&mut self.asked, true)
    }

    /// Asked with moves alone waiting; [`Turn::Send`] is for all of them.
    pub(crate) fn turn(&mut self, now: Instant, room: impl FnOnce() -> bool) -> Turn {
        if self.apart(now) {
            if let Some(next) = self.next.filter(|&next| now < next) {
                return Turn::After(next - now);
            }
            if !room() {
                return Turn::Room;
            }
            self.next = Some(now + self.each * REST);
        }
        Turn::Send
    }

    /// `op` came.
    pub(crate) fn came(&mut self, op: &Op) {
        if let Op::Button { code, down } = *op {
            let bit = 1 << (code & 31);
            self.held = if down {
                self.held | bit
            } else {
                self.held & !bit
            };
        }
    }

    /// `op` goes out.
    pub(crate) fn goes(&mut self, op: &Op) {
        if let Op::MoveTo { .. } = op {
            self.at = Some(place(op));
            if self.apart.is_some()
                && let Some(next) = &mut self.next
            {
                *next += self.each;
            }
            if let Some(w) = &mut self.watch {
                w.sent += 1;
            }
        }
    }

    /// Whether a move that waits is kept though another comes right after it:
    /// a button is held.
    pub(crate) fn keeps(&mut self, now: Instant) -> bool {
        if self.held == 0 {
            return false;
        }
        self.raw += 1;
        self.waits.get_or_insert(now);
        true
    }

    /// Whether so many are kept that they are to be picked from now.
    pub(crate) fn many(&self) -> bool {
        self.raw >= STROKE_RAW
    }

    /// Which of the operations that wait go in, `None` for all of them: of
    /// moves in a row the newest and some more (see [`STROKE_EVERY`]).
    pub(crate) fn picked<'a>(
        &mut self,
        now: Instant,
        ops: impl Iterator<Item = &'a Op>,
    ) -> Option<Vec<bool>> {
        if std::mem::take(&mut self.raw) == 0 {
            return None;
        }
        let waited = self.waits.map_or(Duration::ZERO, |at| now - at);
        let most = waited.as_micros() / STROKE_EVERY.as_micros();
        let least = match self.apart {
            Some(_) => {
                let turn = STROKE_TURN.as_micros() / self.each.as_micros().max(1);
                turn.clamp(3, STROKE_MOST.into()) as usize
            }
            None if self.unanswered => STROKE_MOST as usize,
            None => 1,
        };
        let most = (most.min(STROKE_MOST.into()) as usize).max(least);
        let ops: Vec<&Op> = ops.collect();
        let (mut goes, mut picked) = (Vec::with_capacity(ops.len()), Vec::new());
        let mut from = self.at;
        for run in ops.chunk_by(|a, b| only_moves([*a, *b])) {
            let first = goes.len();
            goes.resize(first + run.len(), run.len() == 1);
            if only_moves(run.iter().copied()) {
                let run: Vec<_> = run.iter().map(|op| place(op)).collect();
                line_through(from, &run, most, &mut picked);
                picked.iter().for_each(|&i| goes[first + i] = true);
                from = run.last().copied();
            } else {
                goes[first..].fill(true);
            }
        }
        Some(goes)
    }

    /// Nothing waits any more.
    pub(crate) fn sent(&mut self) {
        self.asked = false;
        self.waits = None;
        self.unanswered = false;
    }
}

/// Whether nothing but moves waits: keys, buttons and the wheel go at once.
pub(crate) fn only_moves<'a>(ops: impl IntoIterator<Item = &'a Op>) -> bool {
    ops.into_iter().all(|op| matches!(op, Op::MoveTo { .. }))
}

/// Where a move goes.
fn place(op: &Op) -> (f64, f64) {
    match *op {
        Op::MoveTo { x, y } => (x.into(), y.into()),
        _ => (0.0, 0.0),
    }
}

/// Which of `run`, moves of a stroke that goes on from `from`, go in: into
/// `picked`, as indices, oldest first and the newest last. The fewest whose
/// line passes within [`STROKE_OFF`] of all the others, or, where that takes
/// more than `most`, as many as come the nearest to it. [`inject::pick`]
/// adds one after the other where the line is off the most then, which takes
/// more of them, or leaves it further off, but costs less for a long run.
fn line_through(
    from: Option<(f64, f64)>,
    run: &[(f64, f64)],
    most: usize,
    picked: &mut Vec<usize>,
) {
    picked.clear();
    let Some(newest) = run.len().checked_sub(1) else {
        return;
    };
    let mut looked: Vec<usize> = (0..run.len()).collect();
    if run.len() > STROKE_LOOKED_AT {
        // In eighths of a pixel, as those are whole.
        let eighths = |&(x, y): &(f64, f64)| ((x * 8.0).round() as i32, (y * 8.0).round() as i32);
        let fine: Vec<_> = run.iter().map(eighths).collect();
        let keep = Keep {
            all: 1,
            most: STROKE_LOOKED_AT,
        };
        inject::pick(from.as_ref().map(eighths), &fine, keep, &mut looked);
    }
    // Where the line starts: with nowhere for the cursor yet, the first move
    // goes in whatever comes.
    let start = match from {
        Some(at) => at,
        None if most > 1 && newest > 0 => {
            picked.push(0);
            looked.retain(|&i| i > 0);
            run[0]
        }
        None => run[newest],
    };
    let most = most.saturating_sub(picked.len()).max(1);
    // How far off a line from the `a`th looked at (0 is the start) to the
    // `b`th is from those between them.
    let places: Vec<_> = looked.iter().map(|&i| run[i]).collect();
    let off = |a: usize, b: usize| {
        let at = a.checked_sub(1).map_or(start, |a| places[a]);
        off_line(&places[a..b - 1], at, places[b - 1])
    };
    let n = looked.len();
    // The best line to each with one more move every time: how far off it
    // is, and the move before.
    let mut lines = vec![
        (0..=n)
            .map(|b| (if b == 0 { 0.0 } else { off(0, b) }, 0))
            .collect(),
    ];
    let mut offs = Vec::new();
    loop {
        let last: &Vec<(f64, usize)> = &lines[lines.len() - 1];
        if last[n].0 <= STROKE_OFF || lines.len() >= most.min(n) {
            break;
        }
        if offs.is_empty() {
            offs = (0..=n)
                .map(|b| (0..b).map(|a| off(a, b)).collect::<Vec<_>>())
                .collect();
        }
        let next = (0..=n)
            .map(|b| {
                let mut best = last[b];
                for a in 1..b {
                    let far = last[a].0.max(offs[b][a]);
                    if far < best.0 {
                        best = (far, a);
                    }
                }
                best
            })
            .collect();
        lines.push(next);
    }
    let (first, mut b) = (picked.len(), n);
    for line in lines.iter().rev() {
        picked.push(looked[b - 1]);
        b = line[b].1;
        if b == 0 {
            break;
        }
    }
    picked[first..].reverse();
}

/// How far the farthest of `places` is from the line from `a` to `b`, in
/// pixels.
fn off_line(places: &[(f64, f64)], a: (f64, f64), b: (f64, f64)) -> f64 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len2 = dx * dx + dy * dy;
    let scale = if len2 == 0.0 { 1.0 } else { len2 };
    // The squares of how far, times `scale`: no root nor division for each.
    let far = places.iter().fold(0.0_f64, |far, &(x, y)| {
        let (ax, ay, bx, by) = (x - a.0, y - a.1, x - b.0, y - b.1);
        let along = ax * dx + ay * dy;
        let across = ax * dy - ay * dx;
        far.max(if along <= 0.0 {
            (ax * ax + ay * ay) * scale
        } else if along >= len2 {
            (bx * bx + by * by) * scale
        } else {
            across * across
        })
    });
    (far / scale).sqrt()
}

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Opens the portal session (which may wait for the user, until a quit
/// request in `status`) and starts the
/// injector threads. The first screen layout arrives as [`Event::Screen`].
/// The returned thread ends when every command sender is dropped, after
/// applying what was queued, and once the `libei` thread has ended. Each
/// absolute move it injects is counted in `status`.
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    let token_file = portal::default_token_file();
    let (session, fd) = portal::open(
        token_file.as_deref(),
        |m| log(m),
        || status.quit_requested(),
    )
    .map_err(ClientError::Injector)?;
    let clip = if session.clipboard_enabled() {
        join_clipboard(&session)
    } else {
        None
    };
    let ctx = ei::Context::new(UnixStream::from(fd))?;
    let (tx, rx) = cmd_channel();
    // Empty until the libei handshake is done; motion is queued until then.
    let shared: Arc<Shared<Option<Injector>>> = Arc::new(Shared::new(None, &rx));
    let direct = shared.clone();
    let thread = thread::Builder::new()
        .name("inject".into())
        .spawn(move || {
            proto::prio::raise_current_thread("inject");
            let resp = match reis::handshake::ei_handshake_blocking(
                &ctx,
                crate::APP,
                ei::handshake::ContextType::Sender,
            ) {
                Ok(r) => r,
                Err(e) => {
                    let _ = events.send(Event::InjectorFailed(format!("libei handshake: {e}")));
                    return;
                }
            };
            log(format!(
                "libei connected, clipboard access {}",
                if session.clipboard_enabled() {
                    "granted"
                } else {
                    "not granted: copies are not shared with the server either way"
                }
            ));
            let core = Arc::new(Mutex::new(Core::default()));
            let shown = status.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let wake = session.waker();
            let out = Out::new(ctx.clone(), wake.clone());
            let (conn_tx, conn_rx) = mpsc::sync_channel(1);
            let (ei_ctx, ei_events, ei_core, ei_stop, ei_out) =
                (ctx, events.clone(), core.clone(), stop.clone(), out.clone());
            // The event converter stays on the thread that makes it.
            let reading = thread::Builder::new().name("libei".into()).spawn(move || {
                proto::prio::raise_current_thread("libei");
                let conv = EiEventConverter::new(&ei_ctx, resp);
                let _ = conn_tx.send(conv.connection().clone());
                let answers = answers::open().map(|(asking, reading)| {
                    lock(&ei_core).answers = Some(asking);
                    reading
                });
                let mut reader = Reader {
                    closed: Box::new(move || session.closed()),
                    ctx: ei_ctx,
                    conv,
                    core: ei_core,
                    sequence: 0,
                    events: ei_events,
                    status: shown,
                    tell_at: Some(Instant::now() + DEVICE_WAIT),
                    stop: ei_stop,
                    out: ei_out,
                    answers,
                };
                if let Some(why) = reader.run() {
                    let _ = reader.events.send(Event::InjectorFailed(why));
                }
            });
            let reading = match reading {
                Ok(t) => t,
                Err(e) => {
                    let _ = events.send(Event::InjectorFailed(format!("libei thread: {e}")));
                    return;
                }
            };
            let Ok(conn) = conn_rx.recv() else {
                let _ = reading.join();
                return;
            };
            *shared.lock() = Some(Injector {
                out,
                conn,
                core,
                moves: 0,
                status,
                coalesced: 0,
                stats_at: Instant::now(),
                ops: Vec::new(),
                touched: Vec::new(),
                places: Vec::new(),
            });
            run(&shared, &rx);
            stop.store(true, Ordering::Release);
            wake.wake();
            let _ = reading.join();
            let _ = events.send(Event::InjectorFailed("stopped".into()));
        })?;
    Ok((
        InjectorHandle {
            cmds: tx,
            clip,
            direct: Some(direct),
        },
        thread,
    ))
}

/// The clipboard of `session`, on its connection; `None` (logged) when it
/// cannot be joined. It stops working when the session closes.
fn join_clipboard(session: &portal::Session) -> Option<Arc<ClipLink>> {
    let attached =
        clip::portal::PortalClipboard::attach(session.connection().clone(), session.path());
    let link = attached
        .map_err(|e| e.to_string())
        .and_then(|cb| ClipLink::start(Box::new(cb)).map_err(|e| e.to_string()));
    match link {
        Ok(l) => Some(Arc::new(l)),
        Err(e) => {
            log(format!("clipboard not shared: {e}"));
            None
        }
    }
}

/// The capabilities asked of a seat. mutter takes its absolute pointer away
/// and gives another when its outputs change, and a button the old one had
/// down stays down there for good: no other device lets go of it, and the
/// mouse there cannot either. Its relative pointer stays, so on `mutter` that
/// one is asked for too, for the buttons (see [`pick`]).
fn asked_of_seat(mutter: bool) -> reis::enumflags2::BitFlags<DeviceCapability> {
    let all = DeviceCapability::PointerAbsolute
        | DeviceCapability::Button
        | DeviceCapability::Scroll
        | DeviceCapability::Keyboard;
    if mutter {
        all | DeviceCapability::Pointer
    } else {
        all
    }
}

/// What routing needs to know about a libei device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DevInfo {
    abs: bool,
    /// A relative pointer: only asked for where the buttons go through it
    /// (see [`asked_of_seat`]).
    rel: bool,
    button: bool,
    scroll: bool,
    keyboard: bool,
    resumed: bool,
    regions: Vec<Rect>,
    /// Largest physical scale of its regions, in percent.
    scale_pct: u16,
}

/// Which device an operation goes to: a resumed one with the capability;
/// for buttons and wheel the absolute pointer is preferred, for a move the one
/// whose region holds the point. A relative pointer, where there is one, is
/// there for the buttons.
fn pick(devs: &[DevInfo], op: &Op) -> Option<usize> {
    let live = || devs.iter().enumerate().filter(|(_, d)| d.resumed);
    match *op {
        Op::MoveTo { x, y } => {
            let (x, y) = (x as i64, y as i64);
            live()
                .filter(|(_, d)| d.abs)
                .find(|(_, d)| {
                    d.regions.iter().any(|r| {
                        x >= i64::from(r.x)
                            && x < i64::from(r.x) + i64::from(r.w)
                            && y >= i64::from(r.y)
                            && y < i64::from(r.y) + i64::from(r.h)
                    })
                })
                .or_else(|| live().find(|(_, d)| d.abs))
                .map(|(i, _)| i)
        }
        Op::Button { .. } => live()
            .filter(|(_, d)| d.button)
            .max_by_key(|(i, d)| (d.rel, d.abs, std::cmp::Reverse(*i)))
            .map(|(i, _)| i),
        Op::Scroll { .. } => live()
            .filter(|(_, d)| d.scroll)
            .max_by_key(|(i, d)| (d.abs, std::cmp::Reverse(*i)))
            .map(|(i, _)| i),
        Op::Key { .. } => live().find(|(_, d)| d.keyboard).map(|(i, _)| i),
    }
}

fn op_kind(op: &Op) -> &'static str {
    match op {
        Op::MoveTo { .. } => "absolute pointer",
        Op::Button { .. } => "button",
        Op::Scroll { .. } => "scroll",
        Op::Key { .. } => "keyboard",
    }
}

struct Device {
    dev: reis::event::Device,
    info: DevInfo,
}

impl Device {
    fn new(dev: reis::event::Device) -> Device {
        let info = DevInfo {
            abs: dev.has_capability(DeviceCapability::PointerAbsolute),
            rel: dev.has_capability(DeviceCapability::Pointer),
            button: dev.has_capability(DeviceCapability::Button),
            scroll: dev.has_capability(DeviceCapability::Scroll),
            keyboard: dev.has_capability(DeviceCapability::Keyboard),
            resumed: false,
            regions: dev
                .regions()
                .iter()
                .map(|r| Rect {
                    x: r.x as i32,
                    y: r.y as i32,
                    w: r.width,
                    h: r.height,
                })
                .collect(),
            scale_pct: dev
                .regions()
                .iter()
                .map(|r| (r.scale * 100.0).round() as u16)
                .max()
                .unwrap_or(100),
        };
        Device { dev, info }
    }

    fn describe(&self) -> String {
        let i = &self.info;
        let mut caps = Vec::new();
        for (on, name) in [
            (i.abs, "absolute"),
            (i.rel, "relative"),
            (i.button, "button"),
            (i.scroll, "scroll"),
            (i.keyboard, "keyboard"),
        ] {
            if on {
                caps.push(name);
            }
        }
        let regions: Vec<String> = i.regions.iter().map(|r| r.to_string()).collect();
        format!(
            "\"{}\" [{}]{}",
            self.dev.name().unwrap_or("?"),
            caps.join(" "),
            if regions.is_empty() {
                String::new()
            } else {
                format!(" regions {}", regions.join(" "))
            }
        )
    }
}

/// The buttons that are down, with what each went down through (`K`).
struct Pressed<K>(Vec<(u32, K)>);

impl<K> Default for Pressed<K> {
    fn default() -> Self {
        Pressed(Vec::new())
    }
}

impl<K: Clone> Pressed<K> {
    /// What button `code` goes through: `picked` as it goes down, and as it
    /// goes up what it went down through, if that is `there` still. mutter
    /// counts the presses of each device: a button let go of through another
    /// one than it was pressed through stays down there.
    fn through(&mut self, code: u32, down: bool, picked: K, there: impl Fn(&K) -> bool) -> K {
        let n = self.0.iter().position(|(c, _)| *c == code);
        let was = n.map(|n| self.0.swap_remove(n).1);
        if down {
            self.0.push((code, picked.clone()));
            return picked;
        }
        was.filter(there).unwrap_or(picked)
    }
}

/// What both threads use: the devices libei offers and the screen they make.
#[derive(Default)]
struct Core {
    devices: Vec<Device>,
    pressed: Pressed<reis::event::Device>,
    /// The `info` of each of `devices`, kept in step, for routing.
    infos: Vec<DevInfo>,
    /// `None` until libei offers an absolute pointer with regions.
    state: Option<State>,
    /// What came while the socket was full or moves go apart, for the `libei`
    /// thread to send (see [`queue_op`]).
    waiting: Vec<Op>,
    pace: Pace,
    /// On GNOME: how many moves it may not have handled.
    answers: Option<Answers>,
    /// Operation kinds already logged as having no device.
    unroutable: BTreeSet<&'static str>,
    ignored_logged: Ignored,
}

impl Core {
    fn devices_changed(&mut self) {
        self.infos.clear();
        self.infos
            .extend(self.devices.iter().map(|d| d.info.clone()));
    }

    /// How long moves wait at most for the compositor to answer, which is
    /// behind then, or so that a window that is busy does not get too many.
    fn waits_for_answer(&mut self) -> Option<Duration> {
        let now = Instant::now();
        let answers = self.answers.as_mut()?;
        let (left, spare) = (answers.wait(now), answers.spare(now));
        if left.is_some() {
            self.pace.full(now);
        }
        let left = left.max(spare)?;
        self.pace.unanswered = true;
        Some(left)
    }

    /// What was written is flushed.
    fn flushed(&mut self) {
        if let Some(a) = &mut self.answers {
            a.ask();
        }
    }
}

fn lock(core: &Mutex<Core>) -> MutexGuard<'_, Core> {
    core.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the `inject` thread applies the commands with, shared with the
/// motion thread.
struct Injector {
    out: Out,
    conn: reis::event::Connection,
    core: Arc<Mutex<Core>>,
    moves: u64,
    status: Arc<Status>,
    coalesced: u64,
    stats_at: Instant,
    /// Kept from batch to batch, so a batch allocates nothing.
    ops: Vec<Op>,
    touched: Vec<usize>,
    places: Vec<Pos>,
}

/// Queues `op` behind what waits: every key, button and wheel notch, but a
/// move in place of the one right before it, so the newest is not held up by
/// those before it, unless both are of a stroke (see [`Pace::picked`]).
/// Whether it took one's place.
fn queue_op(waiting: &mut Vec<Op>, pace: &mut Pace, op: Op) -> bool {
    if matches!(op, Op::MoveTo { .. })
        && let Some(last @ Op::MoveTo { .. }) = waiting.last_mut()
        && !pace.keeps(Instant::now())
    {
        *last = op;
        return true;
    }
    waiting.push(op);
    false
}

/// Sends what either thread wrote to the libei socket, with [`Core`] locked.
#[derive(Clone)]
struct Out {
    ctx: ei::Context,
    /// The socket had no room for all of it: the `libei` thread sends the
    /// rest once there is.
    full: Arc<AtomicBool>,
    /// Wakes the `libei` thread.
    wake: Arc<Wake>,
}

impl Out {
    fn new(ctx: ei::Context, wake: Arc<Wake>) -> Out {
        keep_queue_short(&ctx);
        Out {
            ctx,
            full: Arc::default(),
            wake,
        }
    }

    /// Hands what is written to libei, without waiting. reis keeps what a
    /// full socket does not take: the `libei` thread is woken to wait for
    /// room, once until it looks.
    fn flush(&self) {
        if self.is_full_after_flush() && !self.full.swap(true, Ordering::AcqRel) {
            self.wake.wake();
        }
    }

    /// [`Out::flush`] on the `libei` thread itself: whether it is to wait
    /// for room.
    fn flush_rest(&self) -> bool {
        // Before the flush: one that finds the socket full after it wakes
        // this thread again.
        self.full.store(false, Ordering::Release);
        let full = self.is_full_after_flush();
        if full {
            self.full.store(true, Ordering::Release);
        }
        full
    }

    /// Any other error is the connection's end, which reading it tells.
    fn is_full_after_flush(&self) -> bool {
        self.ctx.flush() == Err(rustix::io::Errno::WOULDBLOCK)
    }
}

/// Blocks until `fd` or `answers` is readable (or hung up), a wake came,
/// `timeout` passed (`None`: no limit) or, with `room`, `fd` takes more.
fn wait(
    fd: BorrowedFd<'_>,
    answers: Option<BorrowedFd<'_>>,
    wake: &Wake,
    room: bool,
    timeout: Option<Duration>,
) -> std::io::Result<()> {
    if !room && answers.is_none() {
        return wake.wait(fd, timeout).map(|_| ());
    }
    let out = if room {
        PollFlags::OUT
    } else {
        PollFlags::empty()
    };
    let mut fds = vec![
        PollFd::new(&fd, PollFlags::IN | out),
        PollFd::new(wake, PollFlags::IN),
    ];
    fds.extend(
        answers
            .iter()
            .map(|a| PollFd::from_borrowed_fd(*a, PollFlags::IN)),
    );
    let timeout = timeout.and_then(|d| Timespec::try_from(d).ok());
    match poll(&mut fds, timeout.as_ref()) {
        Ok(_) | Err(rustix::io::Errno::INTR) => {}
        Err(e) => return Err(e.into()),
    }
    // Uses up a wake that came.
    wake.wait(fd, Some(Duration::ZERO)).map(|_| ())
}

/// The `libei` thread: reads the libei socket and watches the portal session.
struct Reader {
    /// Why the portal session ended, once it did.
    closed: Box<dyn Fn() -> Option<String> + Send>,
    ctx: ei::Context,
    conv: EiEventConverter,
    core: Arc<Mutex<Core>>,
    sequence: u32,
    events: Sender<Event>,
    status: Arc<Status>,
    /// When to tell that there is no absolute pointer; `None` once told.
    tell_at: Option<Instant>,
    /// Set by the `inject` thread, with a wake, when it ends.
    stop: Arc<AtomicBool>,
    out: Out,
    /// Goes with [`Core::answers`].
    answers: Option<Reading>,
}

fn now_us() -> u64 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1_000
}

impl Reader {
    /// Runs until the `inject` thread ends (`None`) or libei or the portal
    /// session cannot go on (`Some(why)`). With no absolute pointer, as while
    /// no monitor is on, it waits for one with the session open: the desktop
    /// offers it as soon as there is a monitor, and opening the session again
    /// may ask the user again.
    fn run(&mut self) -> Option<String> {
        let mut give_up = None;
        loop {
            let mut last = None;
            if self.stop.load(Ordering::Acquire) {
                let at = *give_up.get_or_insert_with(|| Instant::now() + LAST_WAIT);
                let left = at.saturating_duration_since(Instant::now());
                if left.is_zero() || self.send_rest() == Turn::Send {
                    return None;
                }
                last = Some(left);
            }
            if let Some(why) = (self.closed)() {
                return Some(why);
            }
            if let Err(why) = self.read_ei() {
                return Some(why);
            }
            self.read_answers();
            let turn = self.send_rest();
            let timeout = match self.tell_at {
                Some(at) if lock(&self.core).state.is_none() => {
                    let left = at.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        self.tell_at = None;
                        log(format!("{NO_SCREEN}: waiting for a monitor"));
                        self.status.set_error(NO_SCREEN);
                        None
                    } else {
                        Some(left)
                    }
                }
                _ => None,
            };
            let timeout = match turn {
                Turn::After(left) => Some(left),
                _ => last.or(timeout),
            };
            let room = turn == Turn::Room;
            let answers = self.answers.as_ref().map(AsFd::as_fd);
            if let Err(e) = wait(self.ctx.as_fd(), answers, &self.out.wake, room, timeout) {
                return Some(format!("libei poll: {e}"));
            }
        }
    }

    /// Sends what the socket did not take and then what came since, as far
    /// as it is their turn. [`Turn::Send`]: nothing is left.
    fn send_rest(&self) -> Turn {
        let mut core = lock(&self.core);
        if self.out.flush_rest() {
            core.pace.full(Instant::now());
            return Turn::Room;
        }
        if !core.waiting.is_empty()
            && only_moves(&core.waiting)
            && let Some(left) = core.waits_for_answer()
        {
            return Turn::After(left);
        }
        // What goes in while no answer came says nothing about how fast it
        // is.
        if !core.answers.as_ref().is_some_and(Answers::over) {
            core.pace.room(Instant::now());
        }
        if core.waiting.is_empty() {
            core.pace.sent();
            return Turn::Send;
        }
        if only_moves(&core.waiting) {
            let turn = core.pace.turn(Instant::now(), || writable(&self.ctx));
            if turn != Turn::Send {
                return turn;
            }
        }
        let conn = self.conv.connection();
        core.write_waiting(conn, &self.status, &mut Vec::new());
        let full = self.out.flush_rest();
        core.flushed();
        if full {
            core.pace.full(Instant::now());
            return Turn::Room;
        }
        Turn::Send
    }

    /// Without the connection the moves go out as anywhere else: the
    /// compositor's end shows on the libei socket.
    fn read_answers(&mut self) {
        let Some(answers) = &mut self.answers else {
            return;
        };
        match answers.read() {
            Ok(0) => {}
            Ok(n) => {
                let core = &mut *lock(&self.core);
                core.pace.takes = core.answers.as_mut().and_then(|a| a.answered(n));
            }
            Err(e) => {
                log(format!("Wayland connection: {e}"));
                self.answers = None;
                let core = &mut *lock(&self.core);
                (core.answers, core.pace.takes) = (None, None);
            }
        }
    }

    fn read_ei(&mut self) -> Result<(), String> {
        let bind = asked_of_seat(self.answers.is_some());
        // Ok(0) is "nothing to read"; the end of the socket is an error.
        self.ctx.read().map_err(|e| format!("libei: {e}"))?;
        while let Some(r) = self.ctx.pending_event() {
            match r {
                PendingRequestResult::Request(ev) => self
                    .conv
                    .handle_event(ev)
                    .map_err(|e| format!("libei protocol: {e}"))?,
                PendingRequestResult::ParseError(e) => return Err(format!("libei parse: {e}")),
                PendingRequestResult::InvalidObject(_) => {}
            }
        }
        let core = self.core.clone();
        let mut core = lock(&core);
        let mut changed = false;
        let mut devices = false;
        while let Some(ev) = self.conv.next_event() {
            devices |= matches!(
                ev,
                EiEvent::DeviceAdded(_)
                    | EiEvent::DeviceRemoved(_)
                    | EiEvent::DeviceResumed(_)
                    | EiEvent::DevicePaused(_)
            );
            match ev {
                EiEvent::SeatAdded(s) => {
                    s.seat.bind_capabilities(bind);
                }
                EiEvent::DeviceAdded(d) => {
                    let dev = Device::new(d.device);
                    log(format!("device added: {}", dev.describe()));
                    changed |= dev.info.abs;
                    core.devices.push(dev);
                }
                EiEvent::DeviceRemoved(d) => {
                    if let Some(i) = core.devices.iter().position(|x| x.dev == d.device) {
                        let dev = core.devices.remove(i);
                        log(format!("device removed: {}", dev.describe()));
                        changed |= dev.info.abs;
                    }
                }
                EiEvent::DeviceResumed(d) => {
                    if let Some(dev) = core.devices.iter_mut().find(|x| x.dev == d.device) {
                        dev.info.resumed = true;
                        dev.dev
                            .device()
                            .start_emulating(self.conv.connection().serial(), self.sequence);
                        self.sequence = self.sequence.wrapping_add(1);
                    }
                }
                EiEvent::DevicePaused(d) => {
                    if let Some(dev) = core.devices.iter_mut().find(|x| x.dev == d.device) {
                        dev.info.resumed = false;
                        log(format!("device paused: {}", dev.describe()));
                    }
                }
                EiEvent::Disconnected(d) => {
                    // The devices may have gone right before.
                    core.devices_changed();
                    return Err(format!(
                        "libei disconnected: {:?}{}",
                        d.reason,
                        d.explanation.map(|e| format!(" ({e})")).unwrap_or_default()
                    ));
                }
                _ => {}
            }
        }
        if devices {
            core.devices_changed();
        }
        if changed {
            update_screen(&mut core, &self.events);
        }
        Ok(())
    }
}

fn update_screen(core: &mut Core, events: &Sender<Event>) {
    let regions: Vec<Rect> = core
        .devices
        .iter()
        .filter(|d| d.info.abs)
        .flat_map(|d| d.info.regions.iter().copied())
        .collect();
    let scale_pct = core
        .devices
        .iter()
        .filter(|d| d.info.abs)
        .map(|d| d.info.scale_pct)
        .max()
        .filter(|&p| p > 0)
        .unwrap_or(100);
    let Some(screen) = Screen::new(regions).map(|s| s.with_scale_pct(scale_pct)) else {
        if core.state.is_some() {
            log("no absolute pointer region left");
        }
        return;
    };
    match &mut core.state {
        Some(st) if *st.screen() == screen => return,
        Some(st) => st.set_screen(screen.clone()),
        None => core.state = Some(State::new(screen.clone())),
    }
    log(format!("absolute pointer area {screen}"));
    let _ = events.send(Event::Screen(screen));
}

/// The `inject` thread: runs until every command sender is gone, after
/// applying what was queued.
fn run(shared: &Shared<Option<Injector>>, rx: &CmdReceiver) {
    let mut batch = Vec::new();
    loop {
        // Waits without limit unless a rate line is due.
        let due = shared.lock().as_ref().and_then(Injector::stats_due);
        let first = match due {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(left) => rx.recv_timeout(left),
        };
        match first {
            Ok(c) => {
                batch.push(c);
                batch.extend(rx.try_iter());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let mut inj = shared.lock();
        let Some(inj) = inj.as_mut() else {
            return;
        };
        inj.start_window();
        if !batch.is_empty() {
            let received = batch.len();
            inj.apply(&mut batch);
            rx.applied(received);
            batch.clear();
        }
        inj.log_stats();
    }
}

impl Injector {
    /// The window of the next rate starts with its first move.
    fn start_window(&mut self) {
        if self.moves == 0 {
            self.stats_at = Instant::now();
            self.coalesced = 0;
        }
    }

    fn apply(&mut self, batch: &mut Vec<Cmd>) {
        let core = self.core.clone();
        let mut core = lock(&core);
        let core = &mut *core;
        let Some(state) = &mut core.state else {
            return;
        };
        self.coalesced += coalesce(batch, state, MOVE_COST.keep()) as u64;
        let ops = &mut self.ops;
        ops.clear();
        let was = state.entered();
        for c in batch.iter() {
            state.handle(*c, ops);
        }
        if was && !state.entered() && state.ignored != core.ignored_logged {
            log(format!("ignored so far: {:?}", state.ignored));
            core.ignored_logged = state.ignored;
        }
        self.send_ops(core);
    }

    /// Sends `self.ops` (one write to the socket), or queues them while the
    /// socket is full, and moves while they go apart.
    fn send_ops(&mut self, core: &mut Core) {
        let full = self.out.full.load(Ordering::Acquire);
        let apart = core.pace.apart(Instant::now());
        let unanswered = core.waits_for_answer().is_some();
        self.ops.iter().for_each(|op| core.pace.came(op));
        if full || apart || unanswered || !core.waiting.is_empty() {
            for &op in &self.ops {
                if queue_op(&mut core.waiting, &mut core.pace, op) {
                    self.coalesced += 1;
                } else if matches!(op, Op::MoveTo { .. }) {
                    self.moves += 1;
                }
            }
            if core.pace.many() {
                core.pick_waiting();
            }
            if full {
                return;
            }
            if (apart || unanswered) && only_moves(&core.waiting) {
                if core.pace.ask() {
                    self.out.wake.wake();
                }
                return;
            }
            core.write_waiting(&self.conn, &self.status, &mut self.touched);
        } else {
            self.ops.iter().for_each(|op| core.pace.goes(op));
            self.moves += core.write_ops(&self.ops, &self.conn, &self.status, &mut self.touched);
        }
        self.out.flush();
        core.flushed();
        if self.out.full.load(Ordering::Acquire) {
            core.pace.full(Instant::now());
        }
        let behind = core.answers.as_ref().is_some_and(Answers::behind);
        core.pace
            .moved(Instant::now(), || !behind && writable(&self.out.ctx));
    }
}

impl Core {
    /// Leaves out the moves of a stroke its shape does not take.
    fn pick_waiting(&mut self) {
        if let Some(goes) = self.pace.picked(Instant::now(), self.waiting.iter()) {
            let mut goes = goes.into_iter();
            self.waiting.retain(|_| goes.next() == Some(true));
        }
    }

    /// Writes what waits, each in a frame of its own: a press and release in
    /// one frame may count as neither.
    fn write_waiting(
        &mut self,
        conn: &reis::event::Connection,
        status: &Status,
        touched: &mut Vec<usize>,
    ) {
        self.pick_waiting();
        for op in std::mem::take(&mut self.waiting) {
            self.pace.goes(&op);
            self.write_ops(&[op], conn, status, touched);
        }
        self.pace.sent();
    }

    /// Writes `ops` for the devices that take them, a frame on each device
    /// used, to be flushed. What libei takes once in a frame (see [`again`])
    /// starts another one the second time: the moves of a path go in a frame
    /// each. Returns how many moves there were.
    fn write_ops(
        &mut self,
        ops: &[Op],
        conn: &reis::event::Connection,
        status: &Status,
        touched: &mut Vec<usize>,
    ) -> u64 {
        touched.clear();
        let mut moves = 0;
        // Where in `ops` the frame being filled starts.
        let mut frame = 0;
        for (n, op) in ops.iter().enumerate() {
            if ops[frame..n].iter().any(|o| again(o, op)) {
                end_frame(conn, self, touched);
                frame = n;
            }
            let Some(mut i) = pick(&self.infos, op) else {
                if self.unroutable.insert(op_kind(op)) {
                    log(format!("no resumed {} device, dropping input", op_kind(op)));
                }
                continue;
            };
            if let Op::Button { code, down } = *op {
                let devices = &self.devices;
                let at = |d: &reis::event::Device| devices.iter().position(|x| x.dev == *d);
                let there =
                    |d: &reis::event::Device| at(d).is_some_and(|n| devices[n].info.resumed);
                let by = (self.pressed).through(code, down, devices[i].dev.clone(), there);
                i = at(&by).unwrap_or(i);
            }
            if out_of_turn(touched, i) {
                end_frame(conn, self, touched);
                frame = n;
            }
            let dev = &self.devices[i].dev;
            let sent = match *op {
                Op::MoveTo { x, y } => {
                    moves += 1;
                    status.count_motion();
                    dev.interface::<ei::PointerAbsolute>()
                        .map(|p| p.motion_absolute(x, y))
                }
                Op::Button { code, down } => dev.interface::<ei::Button>().map(|b| {
                    b.button(
                        code,
                        if down {
                            ei::button::ButtonState::Press
                        } else {
                            ei::button::ButtonState::Released
                        },
                    )
                }),
                Op::Scroll { dx, dy } => dev
                    .interface::<ei::Scroll>()
                    .map(|s| s.scroll_discrete(dx, dy)),
                Op::Key { code, down } => dev.interface::<ei::Keyboard>().map(|k| {
                    k.key(
                        code,
                        if down {
                            ei::keyboard::KeyState::Press
                        } else {
                            ei::keyboard::KeyState::Released
                        },
                    )
                }),
            };
            if sent.is_some() && !touched.contains(&i) {
                touched.push(i);
            }
        }
        end_frame(conn, self, touched);
        if let Some(a) = &mut self.answers {
            a.sent(moves);
        }
        moves
    }
}

/// Whether the frames of the devices in `touched`, in the order they were
/// first written to, are to end before device `i` is written to again: a
/// device's own are taken at its frame, and what goes through it after
/// another device's would be there before that.
fn out_of_turn(touched: &[usize], i: usize) -> bool {
    touched.last().is_some_and(|&last| last != i) && touched.contains(&i)
}

/// Whether `b` may not go in the frame `a` is in: libei takes one move, one
/// turn of the wheel and one change of each key and button in a frame, and a
/// compositor may drop them all when there are more.
fn again(a: &Op, b: &Op) -> bool {
    match (a, b) {
        (Op::MoveTo { .. }, Op::MoveTo { .. }) | (Op::Scroll { .. }, Op::Scroll { .. }) => true,
        (Op::Button { code: a, .. }, Op::Button { code: b, .. })
        | (Op::Key { code: a, .. }, Op::Key { code: b, .. }) => a == b,
        _ => false,
    }
}

/// Ends the frame on each device in `touched`, which is emptied.
fn end_frame(conn: &reis::event::Connection, core: &Core, touched: &mut Vec<usize>) {
    let (serial, t) = (conn.serial(), now_us());
    for i in touched.drain(..) {
        core.devices[i].dev.device().frame(serial, t);
    }
}

impl MoveNow for Injector {
    /// libei takes absolute positions as floats.
    const FRACTIONS: bool = true;

    fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
        self.start_window();
        self.apply(cmds);
        true
    }

    /// `apply` for a lone motion, with no allocation.
    fn move_now(&mut self, p: Pos) -> bool {
        let core = self.core.clone();
        let mut core = lock(&core);
        let core = &mut *core;
        let Some(state) = &mut core.state else {
            // No screen yet: the injector thread drops it.
            return false;
        };
        let Some(p) = state.motion(p) else {
            return true;
        };
        self.start_window();
        self.ops.clear();
        self.ops.push(p.move_to());
        self.send_ops(core);
        self.log_stats();
        true
    }

    /// A move in a frame of its own for each place [`State::path`] keeps,
    /// and one flush.
    fn path_now(&mut self, points: &[Pos]) -> bool {
        let core = self.core.clone();
        let mut core = lock(&core);
        let core = &mut *core;
        let Some(state) = &mut core.state else {
            // No screen yet: the injector thread drops it.
            return false;
        };
        let mut places = std::mem::take(&mut self.places);
        state.path(points, MOVE_COST.keep(), &mut places);
        if !places.is_empty() {
            self.start_window();
            self.ops.clear();
            self.ops.extend(places.iter().map(|p| p.move_to()));
            self.send_ops(core);
            self.log_stats();
        }
        self.places = places;
        true
    }
}

impl Injector {
    /// How long until the rate line is due, while there is one to log.
    fn stats_due(&self) -> Option<Duration> {
        (self.moves > 0 && proto::status::verbose())
            .then(|| STATS_EVERY.saturating_sub(self.stats_at.elapsed()))
    }

    fn log_stats(&mut self) {
        let elapsed = self.stats_at.elapsed();
        if self.moves == 0 || elapsed < STATS_EVERY {
            return;
        }
        if proto::status::verbose() {
            log(format!(
                "current rate {} Hz (coalesced {})",
                (self.moves as f64 / elapsed.as_secs_f64()).round(),
                self.coalesced
            ));
        }
        self.moves = 0;
        self.coalesced = 0;
        self.stats_at = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, AtomicUsize};

    use reis::eis;
    use reis::handshake::EisHandshaker;
    use reis::request::{DeviceCapability as Has, EisRequest, EisRequestConverter};

    fn r(x: i32, y: i32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    /// mutter keeps a button down that its absolute pointer had down when
    /// the outputs changed (found with a file dragged as a monitor went: the
    /// left button stayed down on the client until floe was stopped). The
    /// buttons go through its relative pointer, which is asked for there
    /// only; the moves and the wheel go as before.
    #[test]
    fn a_relative_pointer_takes_the_buttons_where_it_was_asked_for() {
        assert!(asked_of_seat(true).contains(DeviceCapability::Pointer));
        assert!(!asked_of_seat(false).contains(DeviceCapability::Pointer));
        assert_eq!(
            asked_of_seat(true) & !DeviceCapability::Pointer,
            asked_of_seat(false)
        );
        let abs = DevInfo {
            abs: true,
            button: true,
            scroll: true,
            resumed: true,
            regions: vec![r(0, 0, 1920, 1080)],
            ..Default::default()
        };
        let rel = DevInfo {
            rel: true,
            button: true,
            scroll: true,
            resumed: true,
            ..Default::default()
        };
        let button = Op::Button {
            code: 0x110,
            down: true,
        };
        for devs in [[abs.clone(), rel.clone()], [rel.clone(), abs.clone()]] {
            let (a, r) = if devs[0].abs { (0, 1) } else { (1, 0) };
            assert_eq!(pick(&devs, &button), Some(r));
            assert_eq!(pick(&devs, &Op::Scroll { dx: 0, dy: 120 }), Some(a));
            assert_eq!(pick(&devs, &Op::MoveTo { x: 10.0, y: 5.0 }), Some(a));
        }
        // Not there yet, or gone: as where there is none.
        let waits = DevInfo {
            resumed: false,
            ..rel
        };
        assert_eq!(pick(&[abs.clone(), waits], &button), Some(0));
        assert_eq!(pick(&[abs], &button), Some(0));
    }

    /// Pressed through the absolute pointer and let go of through the
    /// relative one, which was asked for between the two, mutter 50 had the
    /// button down until it went up through the absolute one as well.
    #[test]
    fn a_button_goes_up_through_what_it_went_down_through() {
        let mut p = Pressed::default();
        let all = |_: &char| true;
        // The relative pointer is there only after the press.
        assert_eq!(p.through(0x110, true, 'a', all), 'a');
        assert_eq!(p.through(0x111, true, 'r', all), 'r');
        assert_eq!(p.through(0x110, false, 'r', all), 'a');
        assert_eq!(p.through(0x111, false, 'r', all), 'r');
        // Up again, or never down: as picked.
        assert_eq!(p.through(0x110, false, 'r', all), 'r');
        // What it went down through is gone: no other way is left.
        assert_eq!(p.through(0x110, true, 'a', all), 'a');
        assert_eq!(p.through(0x110, false, 'r', |d| *d != 'a'), 'r');
        // Down twice with no up between: the last one counts.
        assert_eq!(p.through(0x110, true, 'a', all), 'a');
        assert_eq!(p.through(0x110, true, 'r', all), 'r');
        assert_eq!(p.through(0x110, false, 'a', all), 'r');
        assert!(p.0.is_empty());
    }

    /// A button that goes through another device than the moves is not to
    /// get there after a move that came after it: each device's own are
    /// taken at its frame.
    #[test]
    fn what_goes_through_a_device_again_waits_for_the_frames_before_it() {
        // Wheel and move through device 0, a press between them through 1:
        // the move would be there before the press.
        assert!(out_of_turn(&[0, 1], 0));
        assert!(out_of_turn(&[0, 1, 2], 1));
        // On through the device written to last, or a device not yet used:
        // the frames end in the order the devices were first written to.
        assert!(!out_of_turn(&[0, 1], 1));
        assert!(!out_of_turn(&[0], 0));
        assert!(!out_of_turn(&[0], 1));
        assert!(!out_of_turn(&[], 0));
    }

    #[test]
    fn routes_each_op_to_a_resumed_device_with_the_capability() {
        let rel = DevInfo {
            button: true,
            scroll: true,
            resumed: true,
            ..Default::default()
        };
        let left = DevInfo {
            abs: true,
            button: true,
            scroll: true,
            resumed: true,
            regions: vec![r(0, 0, 1920, 1080)],
            ..Default::default()
        };
        let right = DevInfo {
            abs: true,
            resumed: true,
            regions: vec![r(1920, 0, 1280, 1024)],
            ..Default::default()
        };
        let kbd = DevInfo {
            keyboard: true,
            resumed: true,
            ..Default::default()
        };
        let devs = vec![rel.clone(), left.clone(), right.clone(), kbd.clone()];
        assert_eq!(pick(&devs, &Op::MoveTo { x: 2000.0, y: 5.0 }), Some(2));
        assert_eq!(pick(&devs, &Op::MoveTo { x: 10.0, y: 5.0 }), Some(1));
        assert_eq!(pick(&devs, &Op::MoveTo { x: -10.0, y: 5.0 }), Some(1));
        assert_eq!(
            pick(
                &devs,
                &Op::Button {
                    code: 0x110,
                    down: true
                }
            ),
            Some(1)
        );
        assert_eq!(pick(&devs, &Op::Scroll { dx: 0, dy: 120 }), Some(1));
        assert_eq!(
            pick(
                &devs,
                &Op::Key {
                    code: 30,
                    down: true
                }
            ),
            Some(3)
        );

        let paused = DevInfo {
            resumed: false,
            ..left
        };
        let devs = vec![
            rel,
            paused,
            right,
            DevInfo {
                resumed: false,
                ..kbd
            },
        ];
        assert_eq!(pick(&devs, &Op::MoveTo { x: 10.0, y: 5.0 }), Some(2));
        assert_eq!(
            pick(
                &devs,
                &Op::Button {
                    code: 0x110,
                    down: true
                }
            ),
            Some(0)
        );
        assert_eq!(
            pick(
                &devs,
                &Op::Key {
                    code: 30,
                    down: true
                }
            ),
            None
        );
    }

    /// The other end of the libei socket, with one device for everything,
    /// on a thread of its own.
    struct Compositor {
        ctx: eis::Context,
        conv: Option<EisRequestConverter>,
        hello: EisHandshaker,
        device: Option<reis::request::Device>,
        keys: Vec<(u32, bool)>,
        /// All the input, in order.
        seen: Vec<Op>,
        /// How much of `seen` had come at the end of each frame.
        frames: Vec<usize>,
    }

    impl Compositor {
        fn new(socket: UnixStream) -> Compositor {
            let ctx = eis::Context::new(socket).unwrap();
            Compositor {
                hello: EisHandshaker::new(&ctx, 1),
                ctx,
                conv: None,
                device: None,
                keys: Vec::new(),
                seen: Vec::new(),
                frames: Vec::new(),
            }
        }

        /// Reads what comes within `wait`, and answers it.
        fn read(&mut self, wait: Duration) {
            if !proto::wake::readable(self.ctx.as_fd(), Some(wait)).unwrap() {
                return;
            }
            self.ctx.read().unwrap();
            while let Some(r) = self.ctx.pending_request() {
                let PendingRequestResult::Request(r) = r else {
                    panic!("{r:?}");
                };
                let Some(conv) = &mut self.conv else {
                    if let Some(resp) = self.hello.handle_request(r).unwrap() {
                        let conv = EisRequestConverter::new(&self.ctx, resp, 1);
                        let _ = conv.handle().add_seat(
                            Some("seat"),
                            Has::PointerAbsolute | Has::Button | Has::Scroll | Has::Keyboard,
                        );
                        self.conv = Some(conv);
                    }
                    continue;
                };
                conv.handle_request(r).unwrap();
                while let Some(r) = conv.next_request() {
                    match r {
                        EisRequest::Bind(b) if self.device.is_none() => {
                            let device = b.seat.add_device(
                                Some("all"),
                                eis::device::DeviceType::Virtual,
                                b.capabilities,
                                |d| d.device().region(0, 0, 1920, 1080, 1.0),
                            );
                            device.resumed();
                            self.device = Some(device);
                        }
                        EisRequest::KeyboardKey(k) => {
                            let down = k.state == eis::keyboard::KeyState::Press;
                            self.keys.push((k.key, down));
                            self.seen.push(Op::Key { code: k.key, down });
                        }
                        EisRequest::PointerMotionAbsolute(m) => self.seen.push(Op::MoveTo {
                            x: m.dx_absolute,
                            y: m.dy_absolute,
                        }),
                        EisRequest::Button(b) => self.seen.push(Op::Button {
                            code: b.button,
                            down: b.state == eis::button::ButtonState::Press,
                        }),
                        EisRequest::ScrollDiscrete(s) => self.seen.push(Op::Scroll {
                            dx: s.discrete_dx,
                            dy: s.discrete_dy,
                        }),
                        EisRequest::Frame(_) => self.frames.push(self.seen.len()),
                        _ => {}
                    }
                }
            }
            self.ctx.flush().unwrap();
        }
    }

    /// An injector and its `libei` thread, on a compositor that offered its
    /// device; `turns` counts how often that thread woke up.
    struct Running {
        inj: Injector,
        comp: Compositor,
        turns: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        thread: JoinHandle<Option<String>>,
    }

    impl Running {
        fn new() -> Running {
            Running::with(None)
        }

        /// With GNOME's Wayland socket besides, for the test to answer on.
        /// `None`, with a note, where floe uses the system's libwayland and
        /// there is none.
        fn on_gnome() -> Option<(Running, Display)> {
            let (ours, theirs) = UnixStream::pair().unwrap();
            theirs.set_nonblocking(true).unwrap();
            let conn = match wayland_client::Connection::from_socket(ours) {
                Err(e @ wayland_client::ConnectError::NoWaylandLib) => {
                    eprintln!("no libwayland-client here ({e}): GNOME test skipped");
                    return None;
                }
                c => c.unwrap(),
            };
            Some((Running::with(Some(conn)), Display(theirs)))
        }

        fn with(display: Option<wayland_client::Connection>) -> Running {
            let (ours, theirs) = UnixStream::pair().unwrap();
            let ready = Arc::new(AtomicBool::new(false));
            let ready2 = ready.clone();
            let answering = thread::spawn(move || {
                let mut c = Compositor::new(theirs);
                while !ready2.load(Ordering::Acquire) {
                    c.read(Duration::from_millis(10));
                }
                c
            });
            let ctx = ei::Context::new(ours).unwrap();
            let resp = reis::handshake::ei_handshake_blocking(
                &ctx,
                "test",
                ei::handshake::ContextType::Sender,
            )
            .unwrap();
            let core = Arc::new(Mutex::new(Core::default()));
            let stop = Arc::new(AtomicBool::new(false));
            let turns = Arc::new(AtomicUsize::new(0));
            let out = Out::new(ctx.clone(), Arc::new(Wake::new().unwrap()));
            let (conn_tx, conn_rx) = mpsc::channel();
            let (events, screens) = mpsc::channel();
            let (core2, stop2, turns2, out2) =
                (core.clone(), stop.clone(), turns.clone(), out.clone());
            let thread = thread::spawn(move || {
                let conv = EiEventConverter::new(&ctx, resp);
                conn_tx.send(conv.connection().clone()).unwrap();
                let answers = display.map(|conn| {
                    let (asking, reading) = answers::on(conn);
                    lock(&core2).answers = Some(asking);
                    reading
                });
                Reader {
                    closed: Box::new(move || {
                        turns2.fetch_add(1, Ordering::Relaxed);
                        None
                    }),
                    ctx,
                    conv,
                    core: core2,
                    sequence: 0,
                    events,
                    status: Arc::new(Status::new()),
                    tell_at: Some(Instant::now() + DEVICE_WAIT),
                    stop: stop2,
                    out: out2,
                    answers,
                }
                .run()
            });
            let conn = conn_rx.recv().unwrap();
            let end = Instant::now() + Duration::from_secs(30);
            while !lock(&core).infos.iter().any(|i| i.resumed) || lock(&core).state.is_none() {
                assert!(Instant::now() < end, "no device came");
                thread::sleep(Duration::from_millis(1));
            }
            ready.store(true, Ordering::Release);
            let comp = answering.join().unwrap();
            assert!(matches!(screens.recv().unwrap(), Event::Screen(_)));
            let inj = Injector {
                out,
                conn,
                core,
                moves: 0,
                status: Arc::new(Status::new()),
                coalesced: 0,
                stats_at: Instant::now(),
                ops: Vec::new(),
                touched: Vec::new(),
                places: Vec::new(),
            };
            Running {
                inj,
                comp,
                turns,
                stop,
                thread,
            }
        }

        fn send(&mut self, op: Op) {
            let core = self.inj.core.clone();
            self.inj.ops.clear();
            self.inj.ops.push(op);
            self.inj.send_ops(&mut lock(&core));
        }

        fn key(&mut self, down: bool) {
            self.send(Op::Key { code: 30, down });
        }

        fn end(self) {
            self.stop.store(true, Ordering::Release);
            self.inj.out.wake.wake();
            assert_eq!(self.thread.join().unwrap(), None);
        }
    }

    /// GNOME's end of a Wayland connection that only asks for answers.
    struct Display(UnixStream);

    impl Display {
        /// The questions that came, as the ids of their callbacks.
        fn asked(&mut self) -> Vec<u32> {
            use std::io::Read;
            let mut buf = [0u8; 4096];
            let n = self.0.read(&mut buf).unwrap_or(0);
            let word = |b: &[u8]| u32::from_ne_bytes(b.try_into().unwrap());
            buf[..n]
                .chunks(12)
                .map(|m| {
                    // `wl_display.sync`: object 1, 12 bytes, opcode 0.
                    assert_eq!((word(&m[..4]), word(&m[4..8])), (1, 12 << 16));
                    word(&m[8..])
                })
                .collect()
        }

        fn answer(&mut self, id: u32) {
            use std::io::Write;
            // `wl_callback.done`, then `wl_display.delete_id`.
            for m in [[id, 12 << 16, 0], [1, 12 << 16 | 1, id]] {
                self.0.write_all(&m.map(u32::to_ne_bytes).concat()).unwrap();
            }
        }
    }

    /// GNOME takes the moves off the socket long before it handles them, and
    /// took a window it had more than 400 of them for for one that hangs: a
    /// button let go then never got there. The ones past what it may have
    /// left wait, but nothing else does.
    #[test]
    fn gnome_gets_no_more_moves_than_it_has_time_for() {
        let Some((mut r, mut display)) = Running::on_gnome() else {
            return;
        };
        let at = |i: usize| Op::MoveTo {
            x: (i % 1920) as f32,
            y: (i / 1920) as f32,
        };
        let button = |down| Op::Button { code: 0x110, down };
        let is_move = |op: &&Op| matches!(op, Op::MoveTo { .. });
        let mut asked = Vec::new();
        // It reads all there is each time, and handles none of it. A stroke
        // starts and ends after the first are held back.
        for i in 0..3000 {
            r.send(at(i));
            if let 1000 | 2000 = i {
                let op = button(i == 1000);
                r.send(op);
                r.comp.read(Duration::ZERO);
                assert_eq!(r.comp.seen.last(), Some(&op), "not at once");
            }
            r.comp.read(Duration::ZERO);
            asked.extend(display.asked());
        }
        r.comp.read(Duration::from_millis(100));
        let seen = &r.comp.seen;
        let moves = seen.iter().filter(is_move).count();
        // With the shape of the stroke, and the move before each button.
        assert!(moves <= 175, "{moves} moves it did not handle");
        let asks = asked.len();
        assert!(asks <= 32, "asked {asks} times without an answer");
        for (i, op) in [(1000, button(true)), (2000, button(false))] {
            assert!(
                seen.windows(2).any(|w| w == [at(i), op]),
                "not where the cursor was: {op:?}"
            );
        }

        // It handled them.
        asked.extend(display.asked());
        asked.iter().for_each(|&id| display.answer(id));
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.seen.last() != Some(&at(2999)) && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        assert_eq!(r.comp.seen.last(), Some(&at(2999)));

        // Not asked again, and nobody woke up, with nothing to do.
        let mut again = 0;
        for _ in 0..20 {
            for id in display.asked() {
                again += 1;
                display.answer(id);
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(again <= 1);
        let before = r.turns.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        let woke = r.turns.load(Ordering::Relaxed) - before;
        assert!(woke <= 2, "woke up {woke} times with nothing to do");
        assert!(display.asked().is_empty());
        r.end();
    }

    /// A stroke that waited for GNOME keeps its corners, and does not leave
    /// GNOME behind again with all of its moves at once.
    #[test]
    fn a_stroke_that_waited_for_gnome_keeps_its_corners() {
        let Some((mut r, mut display)) = Running::on_gnome() else {
            return;
        };
        let at = |x: i32, y: i32| Op::MoveTo {
            x: x as f32,
            y: y as f32,
        };
        r.send(Op::Button {
            code: 0x110,
            down: true,
        });
        let mut asked = Vec::new();
        let mut held = false;
        for x in 0..200 {
            r.send(at(x, 0));
            r.comp.read(Duration::ZERO);
            asked.extend(display.asked());
            held = !lock(&r.inj.core).waiting.is_empty();
            if held {
                break;
            }
        }
        assert!(held, "not one waits");
        // Too short for one move of each 8 ms that they waited.
        let corners = [(300, 0), (300, 60), (240, 60), (240, 20), (280, 20)];
        for w in corners.windows(2) {
            for n in 1..=10 {
                let part = |a: i32, b: i32| a + (b - a) * n / 10;
                r.send(at(part(w[0].0, w[1].0), part(w[0].1, w[1].1)));
            }
        }
        r.comp.read(Duration::ZERO);
        let before = r.comp.seen.len();
        asked.extend(display.asked());
        asked.iter().for_each(|&id| display.answer(id));
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.seen.last() != Some(&at(280, 20)) && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        // Some may have gone in before the answer.
        let seen = &r.comp.seen;
        for (x, y) in &corners[1..] {
            assert!(seen.contains(&at(*x, *y)), "cut off {x},{y}: {seen:?}");
        }
        let went = seen.len() - before;
        assert!(went <= 16, "{went} at once");
        r.end();
    }

    /// The cursor goes on where no answer ever comes, if late, and as
    /// anywhere else once the connection is gone.
    #[test]
    fn moves_do_not_wait_for_good_for_an_answer() {
        let Some((mut r, display)) = Running::on_gnome() else {
            return;
        };
        let at = |i: usize| Op::MoveTo {
            x: i as f32,
            y: 5.0,
        };
        let newest = |r: &mut Running, i: usize, within: Duration| {
            let start = Instant::now();
            while r.comp.seen.last() != Some(&at(i)) && start.elapsed() < within {
                r.comp.read(Duration::from_millis(5));
            }
            assert_eq!(r.comp.seen.last(), Some(&at(i)));
            start.elapsed()
        };
        for i in 0..60 {
            r.send(at(i));
            newest(&mut r, i, Duration::from_secs(1));
        }
        assert_eq!(r.comp.seen.len(), 60);
        for i in 500..1500 {
            r.send(at(i));
        }
        newest(&mut r, 1499, Duration::from_secs(1));
        r.send(at(1600));
        drop(display);
        let late = newest(&mut r, 1600, Duration::from_secs(10));
        assert!(late < Duration::from_millis(300), "after {late:?}");
        let end = Instant::now() + Duration::from_secs(10);
        while lock(&r.inj.core).answers.is_some() {
            assert!(Instant::now() < end, "still waits for answers");
            thread::sleep(Duration::from_millis(1));
        }
        let before = r.comp.seen.len();
        for i in 0..500 {
            r.send(at(i));
            r.comp.read(Duration::from_millis(100));
        }
        assert_eq!(r.comp.seen.len() - before, 500);
        r.end();
    }

    /// GNOME that stopped for a moment finds the cursor about where it is to
    /// be when it goes on: it was where it had been when GNOME stopped.
    #[test]
    fn gnome_that_stopped_goes_on_with_a_recent_place() {
        // Held up by other programs right before its end, either side has an
        // older one.
        let tries = || (0..5).map(|_| how_old_a_place_gnome_goes_on_with());
        let recent = |old: Option<(Duration, Duration)>| old.is_none_or(|(old, of)| old < of / 2);
        assert!(tries().any(recent), "never a recent one");
    }

    /// How old it is, and for how long GNOME stood still; `None` where there
    /// is no GNOME to try with.
    fn how_old_a_place_gnome_goes_on_with() -> Option<(Duration, Duration)> {
        let (mut r, _display) = Running::on_gnome()?;
        let start = Instant::now();
        let mut sent = Vec::new();
        while start.elapsed() < Duration::from_millis(400) {
            let x = sent.len() as f32;
            sent.push(Instant::now());
            r.send(Op::MoveTo { x, y: 5.0 });
            // It takes them, but handles none.
            r.comp.read(Duration::from_millis(1));
        }
        let now = Instant::now();
        let Some(&Op::MoveTo { x, .. }) = r.comp.seen.last() else {
            panic!("no move went in");
        };
        let old = now - sent[x as usize];
        eprintln!("{old:?} old");
        r.end();
        Some((old, now - start))
    }

    /// One that keeps up gets them all.
    #[test]
    fn gnome_gets_every_move_while_it_answers() {
        let Some((mut r, mut display)) = Running::on_gnome() else {
            return;
        };
        let mut asked = 0;
        for i in 0..1000 {
            r.send(Op::MoveTo {
                x: i as f32,
                y: 5.0,
            });
            r.comp.read(Duration::from_millis(100));
            for id in display.asked() {
                asked += 1;
                display.answer(id);
                let core = &r.inj.core;
                let end = Instant::now() + Duration::from_secs(10);
                while lock(core).answers.as_ref().is_some_and(Answers::asked)
                    && Instant::now() < end
                {
                    thread::sleep(Duration::from_micros(100));
                }
            }
        }
        // The last may still be on its way on a busy computer.
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.seen.len() < 1000 && Instant::now() < end {
            r.comp.read(Duration::from_millis(100));
        }
        assert_eq!(r.comp.seen.len(), 1000);
        assert!((62..=125).contains(&asked), "asked {asked} times");
        r.end();
    }

    /// Moves that come faster than a busy window may get them go in fewer, the
    /// newest right before a button and at the end, and then nobody wakes up.
    #[test]
    fn gnome_gets_the_newest_of_moves_that_come_too_fast() {
        // Held up by other programs as it sends them, they are not too fast.
        let fewer = (0..5).any(|_| gnome_gets_the_newest_and_fewer().is_none_or(|fewer| fewer));
        assert!(fewer, "none left out");
    }

    /// Whether some were left out; `None` where there is no GNOME to try with.
    fn gnome_gets_the_newest_and_fewer() -> Option<bool> {
        let (mut r, mut display) = Running::on_gnome()?;
        let at = |i: u16| Op::MoveTo {
            x: i.into(),
            y: 5.0,
        };
        let down = Op::Button {
            code: 0x110,
            down: true,
        };
        let mut read = |r: &mut Running| {
            r.comp.read(Duration::from_micros(50));
            display
                .asked()
                .into_iter()
                .for_each(|id| display.answer(id));
        };
        for i in 0..1000 {
            r.send(at(i));
            if i == 500 {
                r.send(down);
            }
            read(&mut r);
        }
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.seen.last() != Some(&at(999)) && Instant::now() < end {
            read(&mut r);
        }
        let seen = &r.comp.seen;
        assert_eq!(seen.last(), Some(&at(999)));
        let pressed = seen.iter().position(|op| *op == down).unwrap();
        assert_eq!(seen[pressed - 1], at(500));
        let fewer = seen.len() < 1000;
        thread::sleep(Duration::from_millis(50));
        let before = r.turns.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(200));
        let woke = r.turns.load(Ordering::Relaxed) - before;
        assert!(woke <= 2, "woke up {woke} times with nothing to do");
        r.end();
        Some(fewer)
    }

    /// The last input sent while the compositor does not read gets there
    /// once it does, with no input after it: a key let go stayed held.
    #[test]
    fn what_a_full_socket_did_not_take_goes_out_once_there_is_room() {
        const MOVES: usize = 20_000;
        let mut r = Running::new();
        r.key(true);
        let at = |i: usize| Op::MoveTo {
            x: (i % 1920) as f32,
            y: 5.0,
        };
        for i in 0..MOVES {
            r.send(at(i));
        }
        r.key(false);
        // The `libei` thread sleeps while there is no room.
        thread::sleep(Duration::from_millis(100));
        let before = r.turns.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(300));
        let woke = r.turns.load(Ordering::Relaxed) - before;
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.keys.len() < 2 && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        assert_eq!(r.comp.keys, [(30, true), (30, false)]);
        let up = Op::Key {
            code: 30,
            down: false,
        };
        assert!(r.comp.seen.ends_with(&[at(MOVES - 1), up]));
        assert!(woke <= 2, "woke up {woke} times with nothing to do");
        // Room again: it no longer waits for that.
        thread::sleep(Duration::from_millis(50));
        let before = r.turns.load(Ordering::Relaxed);
        thread::sleep(Duration::from_millis(200));
        let woke = r.turns.load(Ordering::Relaxed) - before;
        assert!(woke <= 2, "woke up {woke} times with nothing to do");
        r.end();
    }

    /// While the compositor does not read, the newest move takes the place of
    /// the one that waits, a button held or not, so the cursor is where it is
    /// to be as soon as the compositor reads again. Keys, buttons and wheel
    /// notches all get there, in order, each where the cursor was.
    #[test]
    fn only_the_newest_move_waits_for_a_compositor_that_does_not_read() {
        let mut r = Running::new();
        let mut presses = Vec::new();
        for i in 0..3000 {
            let at = Op::MoveTo {
                x: (i % 1920) as f32,
                y: (i / 1920) as f32,
            };
            r.send(at);
            let press = match i {
                // One while the socket still takes all.
                2 | 1000 | 2000 | 2500 => Op::Button {
                    code: 0x110,
                    down: i % 1000 != 500 && i != 1000,
                },
                1500 | 1501 => Op::Scroll { dx: 0, dy: 120 },
                1700 | 1701 => Op::Key {
                    code: 30,
                    down: i == 1700,
                },
                _ => continue,
            };
            r.send(press);
            presses.push((at, press));
        }
        let last = Op::MoveTo {
            x: (2999 % 1920) as f32,
            y: 1.0,
        };
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.seen.last() != Some(&last) && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        let seen = &r.comp.seen;
        assert_eq!(seen.last(), Some(&last));
        let is_move = |op: &Op| matches!(op, Op::MoveTo { .. });
        let got: Vec<_> = seen
            .windows(2)
            .filter(|w| !is_move(&w[1]))
            .map(|w| (w[0], w[1]))
            .collect();
        assert_eq!(got, presses);
        let moves = seen.iter().filter(|op| is_move(op)).count();
        assert!(moves <= 64, "{moves} moves came late");
        r.end();
    }

    /// What is held is let go though the session ends in a stall.
    #[test]
    fn the_last_input_gets_there_when_the_end_comes_with_the_socket_full() {
        let mut r = Running::new();
        r.key(true);
        for x in 0..1000 {
            r.send(Op::MoveTo {
                x: x as f32,
                y: 5.0,
            });
        }
        r.key(false);
        r.stop.store(true, Ordering::Release);
        r.inj.out.wake.wake();
        thread::sleep(Duration::from_millis(100));
        let end = Instant::now() + Duration::from_secs(2);
        while r.comp.keys.len() < 2 && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        assert_eq!(r.comp.keys, [(30, true), (30, false)]);
        r.end();
    }

    /// A click or a key pressed and let go in one batch is not in one frame,
    /// where a compositor may take it for nothing.
    #[test]
    fn a_frame_has_one_change_of_each_key_and_button_at_most() {
        let mut r = Running::new();
        let at = |x| Op::MoveTo { x, y: 5.0 };
        let button = |code, down| Op::Button { code, down };
        let key = |code, down| Op::Key { code, down };
        let wheel = Op::Scroll { dx: 0, dy: 120 };
        let frames: [&[Op]; 5] = [
            &[at(1.0), button(0x110, true), key(30, true), key(31, true)],
            &[button(0x110, false), key(30, false)],
            &[key(30, true), key(31, false), wheel],
            &[wheel, at(2.0)],
            &[at(3.0), key(30, false)],
        ];
        let ops = frames.concat();
        let core = r.inj.core.clone();
        r.inj.ops.clone_from(&ops);
        r.inj.send_ops(&mut lock(&core));
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.frames.last() != Some(&ops.len()) && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        assert_eq!(r.comp.seen, ops);
        assert_eq!(r.comp.frames, [4, 6, 9, 11, 13]);
        r.end();
    }

    /// Moves at 1000 a second, with a button now and then, to a compositor
    /// that takes 2 ms or more for each and draws, at 60 Hz at most, only
    /// once it has handled all the input there is. Goes on for a second and
    /// until it drew `least` times and has two buttons, but no longer than
    /// `most`. Returns how
    /// often it did, the operations sent, and for how many moves each button
    /// waited.
    fn draws(
        r: &mut Running,
        mut display: Option<Display>,
        least: u32,
        most: Duration,
    ) -> (u32, Vec<Op>, Vec<usize>) {
        let (inj, comp) = (&mut r.inj, &mut r.comp);
        let (done, drawn) = (AtomicBool::new(false), AtomicU32::new(0));
        let (handled, buttons) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let start = Instant::now();
        let on = || {
            let t = start.elapsed();
            let few = drawn.load(Ordering::Relaxed) < least || buttons.load(Ordering::Relaxed) < 2;
            t < Duration::from_secs(1) || (few && t < most)
        };
        thread::scope(|s| {
            let sending = s.spawn(|| {
                let (mut sent, mut pressed) = (Vec::new(), Vec::new());
                let mut moves = 0;
                // One that gets no turn for a while sends too few meanwhile for
                // the compositor to be behind: it goes on until it is seen.
                let core = inj.core.clone();
                let unpaced = || lock(&core).pace.length.is_zero();
                while on() || (unpaced() && start.elapsed() < most / 4) {
                    let at = nth_move(moves);
                    sent.push(at);
                    inj.ops = vec![at];
                    if moves % 200 == 150 {
                        let down = pressed.len() % 2 == 0;
                        let button = Op::Button { code: 0x110, down };
                        sent.push(button);
                        inj.ops.push(button);
                        pressed.push(handled.load(Ordering::Relaxed));
                    }
                    let core = inj.core.clone();
                    inj.send_ops(&mut lock(&core));
                    moves += 1;
                    let next = Duration::from_millis(moves as u64);
                    thread::sleep(next.saturating_sub(start.elapsed()));
                }
                done.store(true, Ordering::Release);
                (sent, pressed)
            });
            let mut last = Instant::now();
            let (mut came, mut asked) = (Vec::new(), Vec::new());
            let mut next = comp.seen.len();
            while !done.load(Ordering::Acquire) {
                let had = next;
                let idle = had == comp.seen.len();
                asked.extend(display.iter_mut().flat_map(Display::asked));
                comp.read(Duration::from_millis(idle.into()));
                // GNOME reads again after each.
                let most = if display.is_some() { 1 } else { usize::MAX };
                for op in comp.seen[had..].iter().take(most) {
                    next += 1;
                    if only_moves([op]) {
                        thread::sleep(Duration::from_millis(2));
                        handled.fetch_add(1, Ordering::Relaxed);
                    } else {
                        came.push(handled.load(Ordering::Relaxed));
                        buttons.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if next > had {
                    continue;
                }
                for id in asked.drain(..) {
                    display.as_mut().unwrap().answer(id);
                }
                if last.elapsed() >= Duration::from_millis(16) {
                    drawn.fetch_add(1, Ordering::Relaxed);
                    last = Instant::now();
                }
            }
            let (sent, pressed) = sending.join().unwrap();
            let waited = came.iter().zip(&pressed).map(|(c, p)| c - p).collect();
            (drawn.load(Ordering::Relaxed), sent, waited)
        })
    }

    fn nth_move(i: usize) -> Op {
        Op::MoveTo {
            x: (i % 1920) as f32,
            y: (i / 1920) as f32,
        }
    }

    /// A compositor that takes longer for each move than they come draws all
    /// the same: it stood still for as long as the pointer moved. Buttons do
    /// not wait for the gap, and the last move gets there.
    #[test]
    fn a_compositor_that_stays_behind_gets_time_to_draw() {
        let paced = (0..5).any(|_| gets_time_to_draw(Running::new(), None, 110));
        assert!(paced, "not seen to be behind");
    }

    /// GNOME takes all there is off the socket first, and draws once it
    /// handled it: the socket never showed that it was behind, and it did not
    /// draw at all, with a button as late as the moves before it.
    #[test]
    fn gnome_that_stays_behind_gets_time_to_draw() {
        let once = || match Running::on_gnome() {
            Some((r, display)) => gets_time_to_draw(r, Some(display), 88),
            None => true,
        };
        assert!((0..5).any(|_| once()), "not seen to be behind");
    }

    /// Whether it was seen to be behind: not where the two were held up by
    /// other programs as it began.
    fn gets_time_to_draw(mut r: Running, display: Option<Display>, late: usize) -> bool {
        let most = Duration::from_secs(20);
        let (drawn, sent, waited) = draws(&mut r, display, 5, most);
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.seen.last() != sent.last() && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        assert_eq!(r.comp.seen.last(), sent.last());
        let before: Vec<Op> = (r.comp.seen.windows(2))
            .filter(|w| !only_moves([&w[1]]))
            .map(|w| w[0])
            .collect();
        let want: Vec<Op> = (0..before.len()).map(|i| nth_move(i * 200 + 150)).collect();
        assert_eq!(before, want);
        assert!(drawn >= 5, "drew {drawn} times in {most:?}");
        let paced = lock(&r.inj.core).pace.length > Duration::ZERO;
        // What the socket holds, twice, or what GNOME may have left, and what
        // is kept of a stroke.
        let waited = waited.iter().max().unwrap();
        assert!(*waited <= late, "a button came {waited} moves late");
        r.end();
        paced
    }

    /// A stroke drawn while the compositor does not read keeps its corners,
    /// and only those: the newest is not held up by the rest.
    #[test]
    fn a_stroke_keeps_its_corners_for_a_compositor_that_does_not_read() {
        let mut r = Running::new();
        let press = |down| Op::Button { code: 0x110, down };
        r.send(Op::MoveTo { x: 0.0, y: 0.0 });
        r.send(press(true));
        // Up and down, 100 pixels each way, 1000 moves long, in 0.2 s.
        let at = |i: usize| Op::MoveTo {
            x: i as f32,
            y: 100.0 - (i % 200).abs_diff(100) as f32,
        };
        for i in 1..=1000 {
            r.send(at(i));
            if i % 100 == 0 {
                thread::sleep(Duration::from_millis(20));
            }
        }
        r.send(press(false));
        // With none held the newest alone waits.
        (1001..=1100).for_each(|i| r.send(at(i)));
        let end = Instant::now() + Duration::from_secs(10);
        while r.comp.seen.last() != Some(&at(1100)) && Instant::now() < end {
            r.comp.read(Duration::from_millis(20));
        }
        let seen = &r.comp.seen;
        assert!(
            seen.ends_with(&[at(1000), press(false), at(1100)]),
            "{seen:?}"
        );
        for corner in (100..1000).step_by(100) {
            let near = |op: &Op| (corner - 1..=corner + 1).any(|i| *op == at(i));
            assert!(seen.iter().any(near), "no corner at {corner}: {seen:?}");
        }
        assert!(seen.len() <= 80, "{} came late", seen.len());
        r.end();
    }

    /// What became of moves at an even rate for 3 s, on a clock of its own:
    /// how busy the machine is makes no difference.
    struct Simulated {
        /// How often the compositor drew.
        drawn: u32,
        /// How late each move or a later one was handled.
        late: Vec<Duration>,
        /// Moves handled, where they went.
        handled: Vec<(f64, f64)>,
    }

    /// Moves at `rate` a second to a compositor that takes `each` for one,
    /// reads all there is at once and draws, at 60 Hz at most, only when it
    /// finds nothing to read. In every second it does nothing for the first
    /// `stops`.
    fn simulate(rate: u32, each: Duration, stops: Duration) -> Simulated {
        simulate_along(rate, each, stops, false, |i| (i as f64, 0.0))
    }

    /// [`simulate`] with the `i`th move to `at(i)`, a button `held` or not.
    fn simulate_along(
        rate: u32,
        each: Duration,
        stops: Duration,
        held: bool,
        at: impl Fn(usize) -> (f64, f64),
    ) -> Simulated {
        // The moves [`SEND_BUFFER`] takes, and how many of them leave it
        // writable.
        const FULL: usize = 38;
        const ROOM: usize = 9;
        let start = Instant::now();
        let end = start + Duration::from_secs(3);
        let came = |i: usize| start + Duration::from_secs(1) * i as u32 / rate;
        let (mut pace, mut waiting) = (Pace::default(), Vec::new());
        let (mut socket, mut full) = (Vec::new(), false);
        let (mut reading, mut busy): (Vec<Op>, _) = (Vec::new(), start);
        let (mut drew, mut moved) = (start, false);
        let mut out = Simulated {
            drawn: 0,
            late: Vec::new(),
            handled: Vec::new(),
        };
        if held {
            pace.came(&Op::Button {
                code: 0x110,
                down: true,
            });
        }
        let send = |pace: &mut Pace, waiting: &mut Vec<Op>, socket: &mut Vec<Op>, now| {
            if let Some(goes) = pace.picked(now, waiting.iter()) {
                let mut goes = goes.into_iter();
                waiting.retain(|_| goes.next() == Some(true));
            }
            waiting.iter().for_each(|op| pace.goes(op));
            socket.append(waiting);
            pace.sent();
        };
        let (mut now, mut i) = (start, 0);
        while now < end {
            // The `inject` thread.
            if came(i) <= now {
                let (x, y) = at(i);
                let op = Op::MoveTo {
                    x: x as f32,
                    y: y as f32,
                };
                i += 1;
                let apart = pace.apart(now);
                // This takes the time from the real clock.
                let waits = pace.waits;
                queue_op(&mut waiting, &mut pace, op);
                pace.waits = pace.waits.and(waits.or(Some(now)));
                if !full && !apart {
                    send(&mut pace, &mut waiting, &mut socket, now);
                    if socket.len() > FULL {
                        full = true;
                        pace.full(now);
                    }
                    pace.moved(now, || socket.len() <= ROOM);
                }
            }
            // The `libei` thread.
            if full && socket.len() <= ROOM {
                full = false;
                pace.room(now);
            }
            let room = || socket.len() <= ROOM;
            if !full && !waiting.is_empty() && pace.turn(now, room) == Turn::Send {
                send(&mut pace, &mut waiting, &mut socket, now);
            }
            // The compositor.
            let second = (now - start).as_micros() % 1_000_000;
            if now >= busy && second >= stops.as_micros() {
                if let Some(Op::MoveTo { x, y }) = reading.pop() {
                    let to = (x.into(), y.into());
                    let last = (out.late.len()..i).find(|&i| at(i) == to);
                    let last = last.expect("a move that was made");
                    out.late
                        .extend((out.late.len()..=last).map(|i| now - came(i)));
                    out.handled.push(to);
                    moved = true;
                }
                if reading.is_empty() {
                    reading.append(&mut socket);
                    reading.reverse();
                }
                if !reading.is_empty() {
                    busy = now + each;
                } else if moved && now - drew >= Duration::from_micros(16_600) {
                    out.drawn += 1;
                    (drew, moved) = (now, false);
                }
            }
            now += Duration::from_micros(50);
        }
        out.late.sort();
        out
    }

    /// The slower a compositor is the sooner it gets time to draw, and
    /// enough of it: not only one that takes up to so long for a move.
    #[test]
    fn a_compositor_draws_however_long_it_takes_for_a_move() {
        let us = Duration::from_micros;
        for (rate, each, least) in [
            (1000, us(1500), 105),
            (1000, us(3000), 85),
            (1000, us(6000), 30),
            (2000, us(3000), 90),
            (8000, us(1500), 124),
            (8000, us(6000), 30),
        ] {
            let drawn = simulate(rate, each, Duration::ZERO).drawn;
            assert!(drawn >= least, "{drawn} times at {rate} Hz, {each:?} each");
        }
    }

    /// One that keeps up gets every move, and so does one that stops for a
    /// moment now and then, but for those of the time it stopped.
    #[test]
    fn a_compositor_that_keeps_up_gets_every_move() {
        let us = Duration::from_micros;
        for (rate, each, stops) in [
            (1000, us(900), us(0)),
            (8000, us(100), us(0)),
            (1000, us(100), us(200_000)),
            (8000, us(50), us(200_000)),
        ] {
            let s = simulate(rate, each, stops);
            let least = rate as f64 * 3.0 * (1.0 - stops.as_secs_f64()) - 1.0;
            let case = format!("{rate} Hz, {each:?} each, stops for {stops:?}");
            let handled = s.handled.len();
            assert!(handled as f64 >= least, "{handled} at {case}");
            assert!(s.late[s.late.len() / 2] <= each * 2, "late at {case}");
        }
    }

    /// Moves a second, how long each takes in us, and then: how far off the
    /// line 99 of 100 places are at most, how many are half a pixel off or
    /// more, and how often it draws.
    const STROKES: [(u32, u64, f64, f64, u32); 4] = [
        (1000, 1200, 0.45, 0.004, 90),
        (1000, 1300, 0.45, 0.004, 105),
        (1000, 3000, 0.61, 0.06, 80),
        (8000, 1300, 0.71, 0.06, 105),
    ];

    /// The line of a stroke drawn like handwriting, 1 to 2 thousand pixels a
    /// second, for one that does not keep up. One of a hundred places was 0.5
    /// to 0.9 pixels off it or more, and one of eight half a pixel at 8000 Hz.
    #[test]
    fn a_stroke_keeps_its_line_for_a_compositor_that_is_behind() {
        let us = Duration::from_micros;
        for (rate, each, most, half_off, least) in STROKES {
            let at = |i: usize| {
                let s = i as f64 / f64::from(rate);
                let (x, y) = ((2.1 * s).sin(), (3.3 * s).sin());
                let (dx, dy) = ((17.0 * s).sin(), (19.0 * s).cos() - 1.0);
                (
                    (300.0 * x + 60.0 * dx).round(),
                    (150.0 * y + 60.0 * dy).round(),
                )
            };
            let s = simulate_along(rate, us(each), Duration::ZERO, true, at);
            let (mut off, mut from) = (Vec::new(), at(0));
            for &to in &s.handled {
                let last = (off.len()..).find(|&i| at(i) == to).unwrap();
                off.extend((off.len()..=last).map(|i| off_line(&[at(i)], from, to)));
                from = to;
            }
            off.sort_by(f64::total_cmp);
            let half = off.iter().filter(|&&far| far >= 0.5).count() as f64 / off.len() as f64;
            let p99 = off[off.len() * 99 / 100];
            let case = format!("{rate} Hz, {each} us each");
            assert!(p99 <= most && half <= half_off, "{p99}, {half} at {case}");
            assert!(s.drawn >= least, "{} times at {case}", s.drawn);
        }
    }

    /// The fewest whose line passes near enough to all others, the newest
    /// always, and where they are not enough those that come the nearest.
    #[test]
    fn a_stroke_goes_in_with_the_fewest_moves_its_line_takes() {
        let went = |from: Option<(f64, f64)>, run: &[(f64, f64)], most| {
            let mut picked = vec![7];
            line_through(from, run, most, &mut picked);
            picked
        };
        let zero = Some((0.0, 0.0));
        let line: Vec<_> = (1..=200).map(|i| (f64::from(i), 0.0)).collect();
        assert_eq!(went(zero, &line[..9], 5), [8]);
        assert_eq!(went(zero, &line, 5), [199]);
        assert_eq!(went(None, &line[..9], 5), [0, 8]);
        assert_eq!(went(None, &line[..9], 1), [8]);
        assert_eq!(went(None, &line[..1], 5), [0]);
        assert_eq!(went(zero, &[], 5), []);
        // Around three corners.
        let mut turns: Vec<_> = (1..=5).map(|i| (f64::from(i), 0.0)).collect();
        turns.extend((1..=5).map(|i| (5.0, f64::from(i))));
        turns.extend((1..=5).map(|i| (5.0 - f64::from(i), 5.0)));
        assert_eq!(went(zero, &turns, 5), [4, 9, 14]);
        assert_eq!(went(zero, &turns, 1), [14]);
        let off = |picked: &[usize]| {
            let mut last = (0, (0.0, 0.0));
            let mut far = 0.0_f64;
            for &i in picked {
                far = far.max(off_line(&turns[last.0..=i], last.1, turns[i]));
                last = (i + 1, turns[i]);
            }
            far
        };
        let two = off(&went(zero, &turns, 2));
        for i in 0..14 {
            assert!(two <= off(&[i, 14]), "better through {i}");
        }
        // Of a long run some are looked at only: the corners are.
        let far: Vec<_> = (1..=256)
            .map(|i| (f64::from(i.min(130)), f64::from((i - 130).max(0))))
            .collect();
        assert_eq!(went(zero, &far, 16), [129, 255]);
    }

    /// GNOME on a busy computer runs for a moment only now and then, but
    /// takes no time for a move then. Moves go out close together when they
    /// go apart, not as if each took it as long as it had to wait to run.
    #[test]
    fn one_that_seldom_gets_to_run_is_not_slow_at_moves() {
        let ms = Duration::from_millis;
        let (mut pace, mut now) = (Pace::default(), Instant::now());
        while pace.length.is_zero() {
            // It stops with a few answered, and more of them once it runs.
            pace.full(now);
            for _ in 0..32 {
                pace.goes(&Op::MoveTo { x: 0.0, y: 0.0 });
            }
            now += ms(45);
            pace.takes = Some(Duration::from_micros(125));
            pace.room(now);
            now += ms(5);
        }
        assert_eq!((pace.each, pace.whole), (EACH_MIN, EACH_MIN));
    }

    /// Stopping for a moment now and then is not staying behind.
    #[test]
    fn only_a_socket_that_fills_again_at_once_is_behind() {
        let ms = Duration::from_millis;
        for (gap, behind) in [(ms(50), false), (ms(5), true)] {
            let (mut pace, mut now) = (Pace::default(), Instant::now());
            for _ in 0..4 {
                pace.full(now);
                now += ms(100);
                pace.room(now);
                now += gap;
            }
            assert_eq!(pace.apart.is_some(), behind, "room for {gap:?}");
        }
    }

    /// Right after moves were apart, one that reads once a frame is not
    /// behind, and one that has read all for a moment now and then is.
    #[test]
    fn a_compositor_is_behind_still_where_moves_mostly_wait() {
        let ms = Duration::from_millis;
        for (waits, looks, behind) in [(2, 4, false), (7, 8, true)] {
            let (mut pace, mut now) = (Pace::default(), Instant::now());
            while !pace.apart(now) {
                pace.full(now);
                now += ms(100);
                pace.room(now);
            }
            now += APART;
            assert!(!pace.apart(now));
            for n in 0..200 {
                now += LOOK_EVERY;
                pace.moved(now, || n % looks >= waits);
            }
            let case = format!("{waits} of {looks} looks");
            assert_eq!(pace.apart.is_some(), behind, "{case}");
        }
    }

    /// The gap goes by how fast moves go in.
    #[test]
    fn a_faster_compositor_gets_moves_closer_together() {
        let ms = Duration::from_millis;
        let us = Duration::from_micros;
        for (moves, each) in [(120, EACH_MIN), (12, us(2000)), (1, EACH_MAX)] {
            let (mut pace, mut now) = (Pace::default(), Instant::now());
            while pace.apart.is_none() {
                pace.full(now);
                now += ms(24);
                pace.room(now);
                (0..moves).for_each(|_| pace.goes(&Op::MoveTo { x: 0.0, y: 0.0 }));
            }
            let far = pace.each.abs_diff(each);
            assert!(far < each / 2, "{:?} for {moves} moves in 24 ms", pace.each);
            // More at once, more time after them.
            pace.turn(now, || true);
            let next = pace.next.unwrap();
            (0..5).for_each(|_| pace.goes(&Op::MoveTo { x: 0.0, y: 0.0 }));
            assert_eq!(pace.next.unwrap() - next, pace.each * 5);
        }
    }

    /// Input that fits does not wake the `libei` thread.
    #[test]
    fn input_that_fits_goes_out_without_the_other_thread() {
        let mut r = Running::new();
        thread::sleep(Duration::from_millis(50));
        let before = r.turns.load(Ordering::Relaxed);
        for down in [true, false] {
            r.key(down);
            let end = Instant::now() + Duration::from_secs(10);
            while r.comp.keys.last() != Some(&(30, down)) && Instant::now() < end {
                r.comp.read(Duration::from_millis(20));
            }
        }
        assert_eq!(r.comp.keys, [(30, true), (30, false)]);
        assert_eq!(r.turns.load(Ordering::Relaxed), before);
        r.end();
    }

    /// GNOME takes the devices back and ends the session at once when the
    /// screen locks. A move sent right after that went to a device that was
    /// not there any more, which ended the thread sending it.
    #[test]
    fn a_move_after_the_session_ended_goes_nowhere() {
        let mut r = Running::new();
        r.comp.device.take().unwrap().remove();
        let handle = r.comp.conv.as_ref().unwrap().handle().clone();
        handle.disconnected(eis::connection::DisconnectReason::Disconnected, None);
        let _ = r.comp.ctx.flush();
        let Running { inj, thread, .. } = &mut r;
        while !thread.is_finished() {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(lock(&inj.core).devices.is_empty());
        r.send(Op::MoveTo { x: 5.0, y: 5.0 });
        assert!(r.thread.join().unwrap().is_some());
    }

    /// The desktop's end of `socket`: offers a seat with no device, as with
    /// every monitor off, then a pointer on `monitor` once told to.
    fn desktop(socket: UnixStream, on: mpsc::Receiver<()>, monitor: Rect) {
        use reis::eis;
        use reis::handshake::EisHandshaker;
        use reis::request::EisRequestConverter;
        let ctx = eis::Context::new(socket).unwrap();
        let mut shaking = EisHandshaker::new(&ctx, 1);
        let mut conv: Option<EisRequestConverter> = None;
        let mut seat = None;
        let mut offered = false;
        loop {
            proto::wake::readable(ctx.as_fd(), Some(Duration::from_millis(10))).unwrap();
            // The client is gone: the test is over.
            if ctx.read().is_err() {
                return;
            }
            while let Some(r) = ctx.pending_request() {
                let PendingRequestResult::Request(r) = r else {
                    panic!("a broken request");
                };
                if let Some(conv) = &mut conv {
                    conv.handle_request(r).unwrap();
                } else if let Some(resp) = shaking.handle_request(r).unwrap() {
                    let c = conv.insert(EisRequestConverter::new(&ctx, resp, 1));
                    seat = Some(c.handle().add_seat(
                        Some("seat"),
                        DeviceCapability::PointerAbsolute | DeviceCapability::Button,
                    ));
                }
            }
            if let Some(seat) = &seat
                && !offered
                && on.try_recv().is_ok()
            {
                offered = true;
                seat.add_device(
                    Some("pointer"),
                    eis::device::DeviceType::Virtual,
                    DeviceCapability::PointerAbsolute | DeviceCapability::Button,
                    |d| {
                        d.device().region(
                            monitor.x as u32,
                            monitor.y as u32,
                            monitor.w,
                            monitor.h,
                            1.0,
                        )
                    },
                )
                .resumed();
            }
            let _ = ctx.flush();
        }
    }

    #[test]
    fn with_no_monitor_it_waits_with_the_session_open_and_goes_on_once_one_is_there() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (on, monitor_on) = mpsc::channel();
        let monitor = r(0, 0, 1920, 1080);
        let desktop = thread::spawn(move || desktop(theirs, monitor_on, monitor));
        let (events, got) = mpsc::channel();
        let status = Arc::new(Status::new());
        let stop = Arc::new(AtomicBool::new(false));
        let wake = Arc::new(Wake::new().unwrap());
        let reading = {
            let (status, stop, wake) = (status.clone(), stop.clone(), wake.clone());
            thread::spawn(move || {
                let ctx = ei::Context::new(ours).unwrap();
                let resp = reis::handshake::ei_handshake_blocking(
                    &ctx,
                    crate::APP,
                    ei::handshake::ContextType::Sender,
                )
                .unwrap();
                let mut reader = Reader {
                    closed: Box::new(|| None),
                    conv: EiEventConverter::new(&ctx, resp),
                    out: Out::new(ctx.clone(), wake),
                    ctx,
                    core: Arc::default(),
                    sequence: 0,
                    events,
                    status,
                    tell_at: Some(Instant::now() + Duration::from_millis(100)),
                    stop,
                    answers: None,
                };
                reader.run()
            })
        };
        // Told, and the session goes on.
        let deadline = Instant::now() + Duration::from_secs(10);
        while status.snapshot().error.is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(status.snapshot().error, NO_SCREEN);
        thread::sleep(Duration::from_millis(300));
        assert!(!reading.is_finished(), "it gave the session up");
        // The monitor comes on.
        let at = Instant::now();
        on.send(()).unwrap();
        match got.recv_timeout(Duration::from_secs(10)) {
            Ok(Event::Screen(s)) => assert_eq!(s, Screen::new(vec![monitor]).unwrap()),
            e => panic!("{e:?}"),
        }
        assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
        stop.store(true, Ordering::Release);
        wake.wake();
        assert_eq!(reading.join().unwrap(), None);
        desktop.join().unwrap();
    }
}
