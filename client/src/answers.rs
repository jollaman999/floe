//! Keeps the moves GNOME has yet to handle few, so that it takes no window
//! for one that hangs.
//!
//! With a move over a window mutter asks it for an answer (`xdg_wm_base`
//! ping), and one that got more than 400 moves (`MAX_QUEUED_EVENTS`) before
//! mutter read that answer does not respond, as far as mutter can tell: it
//! loses the pointer until the answer is read, and a button pressed or let
//! go meanwhile never gets to it. Mutter reads answers only once it has no
//! input left to handle, and it takes the moves off the libei socket long
//! before it handles them, so neither the socket nor libei's own ping tells
//! how many are left. A `wl_display` sync is read where the answers are, and
//! so is answered once there were none left: one goes out with every
//! [`ASK_AFTER`] moves, and past [`MOST`] without an answer the moves wait
//! for it. The newest still goes in now and then (see [`STILL_EVERY`]), so
//! that the cursor is where it is to be when a compositor that stopped goes
//! on. Keys, buttons and the wheel do not wait. Nothing goes out, and nobody
//! wakes up, while nothing moves.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::os::fd::{AsFd, BorrowedFd};
use std::time::{Duration, Instant};

use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_callback, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

/// How many moves go out before the compositor is asked again, one question
/// at a time: 125 times a second at 1000 moves a second. Only those that go
/// in while moves wait are asked for each time, so that no move waits any
/// more once it handled them all.
const ASK_AFTER: u32 = 8;
/// Most questions a compositor that stopped is left with. They all fit in
/// what is kept for a socket that takes nothing (12 bytes each, 4096 in all
/// with an older libwayland); with more the connection may be given up.
const ASKED_MOST: usize = 32;
/// How many moves that the compositor may not have handled make the next ones
/// wait: about as many as the libei socket takes that were not read. The last
/// to go out before that may be 41 together (`MOVE_COST`,
/// [`crate::inject::SHAPE_BUDGET`]).
const MOST: u32 = 32;
/// While moves wait the newest goes in this long after the one before, or an
/// eighth of how long they had waited by then: a compositor that stopped for
/// a while finds the cursor about that much behind at most. Later where more
/// than one went in, as of a stroke. No more once [`STILL_MOST`] did, for one
/// each time after about a second, but one each [`LATE`], so that the cursor
/// does not stop for good where no answer comes.
///
/// Up to 16 go in at once of a stroke, there and with the button that ends
/// it, so in all 127 at most before that: mutter looks for a window's answer
/// three times before it counts to 400. With one stroke after the other and
/// no answer it takes over eight seconds to get there.
const STILL_EVERY: Duration = Duration::from_millis(16);
const STILL_MOST: u32 = 24;
const LATE: Duration = Duration::from_millis(500);
/// A global only mutter has.
const MUTTER: &str = "gtk_shell1";

/// Counts the moves that went out since the compositor was known to have
/// handled all.
#[derive(Default)]
struct Count {
    /// Before each question that is not answered yet, the oldest first, and
    /// after the last.
    before: VecDeque<u32>,
    after: u32,
    waits: Option<Waits>,
}

/// Moves wait for an answer.
struct Waits {
    since: Instant,
    /// When some went in still, or `since`.
    went: Instant,
    /// How many did.
    still: u32,
}

impl Count {
    fn over(&self) -> bool {
        self.before.iter().sum::<u32>() + self.after >= MOST
    }

    fn sent(&mut self, moves: u32, now: Instant) {
        self.after = self.after.saturating_add(moves).min(MOST);
        if let Some(w) = &mut self.waits
            && moves > 0
        {
            w.went = now;
            w.still = w.still.saturating_add(moves);
        }
    }

    /// How much longer moves are to wait, if no answer comes; `None`: they
    /// may go.
    fn wait(&mut self, now: Instant) -> Option<Duration> {
        if !self.over() {
            self.waits = None;
            return None;
        }
        let w = self.waits.get_or_insert(Waits {
            since: now,
            went: now,
            still: 0,
        });
        let next = if w.still < STILL_MOST {
            let after = (0..=w.still).fold(Duration::ZERO, |t, _| t + STILL_EVERY.max(t / 8));
            (w.since + after).max(w.went + STILL_EVERY)
        } else {
            w.went + LATE
        };
        let left = next.saturating_duration_since(now);
        (!left.is_zero()).then_some(left)
    }

    fn behind(&self) -> bool {
        let since: u32 = self.before.iter().skip(1).sum();
        !self.before.is_empty() && since + self.after >= ASK_AFTER / 4
    }

    /// Whether to ask now; it counts as asked.
    fn ask(&mut self) -> bool {
        let least = if self.waits.is_some() { 1 } else { ASK_AFTER };
        let most = if self.waits.is_some() { ASKED_MOST } else { 1 };
        if self.after < least || self.before.len() >= most {
            return false;
        }
        self.before.push_back(std::mem::take(&mut self.after));
        true
    }

    fn answered(&mut self, questions: usize) {
        self.before.drain(..questions.min(self.before.len()));
        self.waits = None;
    }
}

/// The side that sends moves.
pub(crate) struct Answers {
    conn: Connection,
    queue: QueueHandle<Seen>,
    count: Count,
    /// When the first move after the last answer was written, and how many
    /// were since.
    since: Option<(Instant, u32)>,
}

impl Answers {
    /// So many moves were written.
    pub(crate) fn sent(&mut self, moves: u64) {
        let moves = u32::try_from(moves).unwrap_or(MOST);
        let now = Instant::now();
        self.count.sent(moves, now);
        if moves > 0 {
            let since = self.since.get_or_insert((now, 0));
            since.1 = since.1.saturating_add(moves);
        }
    }

    /// How much longer moves are to wait, if no answer comes; `None`: they
    /// may go.
    pub(crate) fn wait(&mut self, now: Instant) -> Option<Duration> {
        self.count.wait(now)
    }

    /// Whether more went out than the compositor may have left: what goes in
    /// still does so though it did not answer.
    pub(crate) fn over(&self) -> bool {
        self.count.over()
    }

    /// Whether the compositor still has not answered a while after it was
    /// asked: it has input left.
    pub(crate) fn behind(&self) -> bool {
        self.count.behind()
    }

    /// Asks if it is time to. After the moves were flushed: they are to be
    /// there before the question.
    pub(crate) fn ask(&mut self) {
        if self.count.ask() {
            self.conn.display().sync(&self.queue, ());
            // What the socket does not take is kept (see [`ASKED_MOST`]). The
            // connection's end is told where it is read.
            let _ = self.conn.flush();
        }
    }

    /// So many questions were answered. Returns how long the compositor took
    /// for each move since the last answer: it had none left then, and has none now.
    pub(crate) fn answered(&mut self, questions: usize) -> Option<Duration> {
        self.count.answered(questions);
        let (at, moves) = self.since.take()?;
        Some(at.elapsed() / moves)
    }

    #[cfg(test)]
    pub(crate) fn asked(&self) -> bool {
        !self.count.before.is_empty()
    }
}

/// The side that reads the answers.
pub(crate) struct Reading {
    queue: EventQueue<Seen>,
    seen: Seen,
}

#[derive(Default)]
struct Seen {
    mutter: bool,
    answered: usize,
}

/// Both sides, where the compositor is mutter.
pub(crate) fn open() -> Option<(Answers, Reading)> {
    let conn = Connection::connect_to_env().ok()?;
    let (answers, mut reading) = on(conn);
    let queue = &mut reading.queue;
    answers.conn.display().get_registry(&queue.handle(), ());
    queue.roundtrip(&mut reading.seen).ok()?;
    reading.seen.mutter.then_some((answers, reading))
}

pub(crate) fn on(conn: Connection) -> (Answers, Reading) {
    let queue = conn.new_event_queue();
    let answers = Answers {
        conn,
        queue: queue.handle(),
        count: Count::default(),
        since: None,
    };
    let seen = Seen::default();
    (answers, Reading { queue, seen })
}

impl Reading {
    /// How many answers came. An error is the connection's end.
    pub(crate) fn read(&mut self) -> Result<usize, String> {
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        self.queue
            .dispatch_pending(&mut self.seen)
            .map_err(|e| e.to_string())?;
        Ok(std::mem::take(&mut self.seen.answered))
    }
}

impl AsFd for Reading {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.queue.as_fd()
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { interface, .. } = ev {
            seen.mutter |= interface == MUTTER;
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Seen {
    fn event(
        seen: &mut Self,
        _: &wl_callback::WlCallback,
        ev: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        seen.answered += usize::from(matches!(ev, wl_callback::Event::Done { .. }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_went_out_after_the_question_is_not_answered_with_it() {
        let mut c = Count {
            after: ASK_AFTER - 1,
            ..Count::default()
        };
        assert!(!c.ask(), "too few");
        c.after += 1;
        assert!(c.ask() && !c.ask(), "one question at a time");
        c.after = MOST - ASK_AFTER - 1;
        assert!(!c.over());
        c.after += 1;
        assert!(c.over() && !c.ask());
        c.answered(1);
        assert!(!c.over());
        assert_eq!((c.before.len(), c.after), (0, MOST - ASK_AFTER));
        assert!(c.ask());
    }

    /// One that stopped, and then handled all there was, answered for it all:
    /// moves do not wait for one more answer.
    #[test]
    fn no_move_waits_once_all_were_handled() {
        let start = Instant::now();
        let mut c = Count::default();
        for i in 0..200 {
            let now = start + Duration::from_millis(i);
            if c.wait(now).is_none() {
                c.sent(1, now);
                c.ask();
            }
        }
        assert!(c.over() && c.behind());
        let questions = c.before.len();
        assert!((2..=20).contains(&questions), "{questions} questions");
        c.answered(1);
        assert!(c.before.len() == questions - 1);
        c.answered(questions - 1);
        assert!(!c.over() && !c.behind() && c.after == 0);
    }

    /// Moves at 1000 a second, or a stroke that takes 16 each time some go
    /// in, and a compositor that does not answer.
    #[test]
    fn the_newest_goes_in_now_and_then_without_an_answer() {
        let ms = Duration::from_millis;
        for each in [1, 3, 16] {
            let start = Instant::now();
            let (mut c, mut went, mut last) = (Count::default(), 0, start);
            for i in 0..8000 {
                let now = start + ms(i);
                if c.wait(now).is_none() {
                    let moves = if c.over() { each } else { 1 };
                    c.sent(moves, now);
                    c.ask();
                    (went, last) = (went + moves, now);
                }
                let (behind, stopped) = (now - last, now - start);
                let most = match each {
                    16 => LATE,
                    _ if stopped > ms(800) => LATE,
                    n => (ms(17) + stopped / 8) * n,
                };
                assert!(behind <= most, "{behind:?} behind after {stopped:?}");
                let most = if stopped < ms(1000) { 80 } else { 330 };
                assert!(went <= most, "{went} after {stopped:?}");
            }
        }
    }

    /// A GNOME that hangs, for five minutes with the mouse moving: it is left
    /// with few questions, and moves go on once it answered them.
    #[test]
    fn a_compositor_that_hangs_is_left_with_few_questions() {
        let start = Instant::now();
        let mut c = Count::default();
        for i in 0..300_000 {
            let now = start + Duration::from_millis(i);
            if c.wait(now).is_none() {
                c.sent(1, now);
                c.ask();
            }
        }
        assert_eq!(c.before.len(), ASKED_MOST);
        // Those after the last question are asked for as at first.
        c.answered(ASKED_MOST);
        assert!(c.before.is_empty() && c.after > 0);
        assert!(c.ask());
        c.answered(1);
        assert!(!c.over() && c.after == 0);
    }

    /// So many questions neither fail nor get lost where nobody reads them
    /// and the socket has no room for them.
    #[test]
    fn a_full_socket_keeps_the_questions() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let mut filled = 0;
        while let Ok(n) = (&ours).write(&[0; 64]) {
            filled += n;
        }
        let conn = match Connection::from_socket(ours) {
            Err(e @ wayland_client::ConnectError::NoWaylandLib) => {
                eprintln!("no libwayland-client here ({e}): GNOME test skipped");
                return;
            }
            c => c.unwrap(),
        };
        let (mut answers, mut reading) = on(conn);
        let now = Instant::now();
        answers.count.waits = Some(Waits {
            since: now,
            went: now,
            still: 0,
        });
        for _ in 0..ASKED_MOST + 10 {
            answers.sent(1);
            answers.ask();
        }
        assert_eq!(answers.count.before.len(), ASKED_MOST);
        assert_eq!(reading.read(), Ok(0));
        theirs.read_exact(&mut vec![0; filled]).unwrap();
        answers.conn.flush().unwrap();
        theirs.read_exact(&mut [0; 12 * ASKED_MOST]).unwrap();
    }
}
