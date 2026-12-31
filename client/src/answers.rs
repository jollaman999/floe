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
//! for it. The newest still goes in now and then (see [`STILL_PART`]), so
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
/// wait: as many as it handles in [`MOST_TIME`] (see [`Count::each`]), but no
/// fewer than the first, about as many as the libei socket takes that were
/// not read, and no more than the last. The last to go out before that may
/// be 41 together (`MOVE_COST`, [`crate::inject::SHAPE_BUDGET`]).
const MOST: u32 = 32;
const MOST_FAST: u32 = 56;
const MOST_TIME: Duration = Duration::from_millis(10);
/// Of so many answers the third shortest time tells how long a move takes.
const TOOK: usize = 8;
/// While moves wait the newest goes in still, so that a compositor that
/// stopped for a while finds the cursor about where it is to be. After the
/// time it takes for so many moves, within these bounds, or, the longer it
/// has stopped and the fewer may go in yet (see [`ALL`]), so many times how
/// long that is by how many those are. Later where more than one went in, as
/// of a stroke.
const STILL_MOVES: u32 = 12;
const STILL_LEAST: Duration = Duration::from_millis(4);
const STILL_EVERY: Duration = Duration::from_millis(16);
const STILL_PART: u32 = 3;
/// Most moves that go in without an answer, less those that the last two
/// answers were for, but no fewer than the last. Then the newest goes in but
/// once each [`LATE`], so that the cursor does not stop for good where no
/// answer comes.
///
/// Mutter looks for a window's answer three times before it counts to 400:
/// three such times come to fewer than 300 where no more than three go in at
/// once. Up to 16 do of a stroke that turns as often, there and with the
/// button that ends it: with that all three times it is 400 after a second.
const ALL: u32 = 144;
const ALL_LEAST: u32 = 64;
const LATE: Duration = Duration::from_millis(500);
/// A window that is busy answers late though mutter has nothing left, and only
/// mutter knows: it is not to get more than 400 moves meanwhile. So many go
/// out at once, and then one each time this long, a little more than a mouse
/// sends that reports 1000 times a second. Those of the last turn of a stroke
/// may come on top (`STROKE_MOST` in [`crate::ei`]).
const BURST: u32 = 50;
const EVERY: Duration = Duration::from_micros(950);
/// A global only mutter has.
const MUTTER: &str = "gtk_shell1";

/// Counts the moves that went out since the compositor was known to have
/// handled all.
#[derive(Default)]
struct Count {
    /// Before each question that is not answered yet, the oldest first, with
    /// when it was asked, and after the last.
    before: VecDeque<(u32, Instant)>,
    after: u32,
    /// How many the last answers were for, the newest first.
    answered: [u32; 2],
    /// How long the compositor took for a move at most, by the last answers.
    took: VecDeque<Duration>,
    waits: Option<Waits>,
    /// When as many may go out at once again as at first: see [`BURST`].
    rested: Option<Instant>,
}

/// Moves wait for an answer.
struct Waits {
    /// Since when the compositor has not answered.
    since: Instant,
    /// When the newest may go in still.
    next: Instant,
}

impl Count {
    fn left(&self) -> u32 {
        self.before.iter().map(|b| b.0).sum::<u32>() + self.after
    }

    /// How long the compositor takes for a move, once enough answers told. All
    /// the time there was, by the moves that went out in it, also has that in
    /// which it had nothing to do, or did not get to run at all on a computer
    /// busy with other things: no reason to send it fewer when it does.
    fn each(&self) -> Option<Duration> {
        let mut took: Vec<_> = self.took.iter().collect();
        took.sort_unstable();
        (took.len() == TOOK).then(|| *took[2])
    }

    /// How many without an answer make the next wait.
    fn most(&self) -> u32 {
        let fast = self.each().map_or(MOST, |each| {
            let most = MOST_TIME.as_micros() / each.as_micros().max(1);
            most.min(MOST_FAST.into()) as u32
        });
        fast.min(self.all() / 2).max(MOST)
    }

    /// How many without an answer end that the newest goes in: see [`ALL`].
    fn all(&self) -> u32 {
        ALL.saturating_sub(self.answered.iter().sum())
            .max(ALL_LEAST)
    }

    /// The shortest time between two moves that go in while moves wait.
    fn least(&self) -> Duration {
        self.each().map_or(STILL_EVERY, |each| {
            (each * STILL_MOVES).clamp(STILL_LEAST, STILL_EVERY)
        })
    }

    fn over(&self) -> bool {
        self.left() >= self.most()
    }

    /// How much longer the next move waits so that a window that is busy does
    /// not get too many: see [`BURST`].
    fn spare(&self, now: Instant) -> Option<Duration> {
        let ahead = self.rested?.saturating_duration_since(now);
        let left = ahead.saturating_sub(EVERY * (BURST - 1));
        (!left.is_zero()).then_some(left)
    }

    fn sent(&mut self, moves: u32, now: Instant) {
        let rested = self.rested.map_or(now, |at| at.max(now));
        self.rested = Some(rested + EVERY * moves);
        self.after = self.after.saturating_add(moves).min(ALL);
        let least = self.least();
        let more = self.all().saturating_sub(self.left());
        if let Some(w) = &mut self.waits
            && moves > 0
        {
            let late = now + LATE;
            w.next = (0..moves).fold(now, |at, _| match more {
                0 => late,
                _ => at + least.max((at - w.since) * STILL_PART / more),
            });
            w.next = w.next.min(late);
        }
    }

    /// How much longer moves are to wait, if no answer comes; `None`: they
    /// may go.
    fn wait(&mut self, now: Instant) -> Option<Duration> {
        if !self.over() {
            self.waits = None;
            return None;
        }
        let next = now + self.least();
        let since = self.before.front().map_or(now, |b| b.1);
        let w = self.waits.get_or_insert(Waits { since, next });
        let left = w.next.saturating_duration_since(now);
        (!left.is_zero()).then_some(left)
    }

    fn behind(&self) -> bool {
        let since: u32 = self.before.iter().skip(1).map(|b| b.0).sum();
        !self.before.is_empty() && since + self.after >= ASK_AFTER / 4
    }

    /// Whether to ask now; it counts as asked.
    fn ask(&mut self, now: Instant) -> bool {
        let least = if self.waits.is_some() { 1 } else { ASK_AFTER };
        let most = if self.waits.is_some() { ASKED_MOST } else { 1 };
        if self.after < least || self.before.len() >= most {
            return false;
        }
        self.before
            .push_back((std::mem::take(&mut self.after), now));
        true
    }

    /// So many questions were answered. `since` is when the first move after
    /// the last answer was written, and how many were since. Returns how long
    /// a move takes.
    fn answered(
        &mut self,
        questions: usize,
        since: Option<(Instant, u32)>,
        now: Instant,
    ) -> Option<Duration> {
        let n = questions.min(self.before.len());
        let asked = self
            .before
            .drain(..n)
            .fold((0, None), |all, (moves, at)| (all.0 + moves, Some(at)));
        self.waits = None;
        let (moves, Some(at)) = asked else {
            return self.each();
        };
        self.answered = [moves, self.answered[0]];
        // It had none left then and has none now, so it takes no longer than
        // this for each of those since, nor for the last before the question.
        let each = since.map_or(now - at, |(first, moves)| {
            ((now - first) / moves.max(1)).min(now - at)
        });
        self.took.truncate(TOOK - 1);
        self.took.push_front(each);
        self.each()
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

    /// How much longer moves are to wait for the sake of the window.
    pub(crate) fn spare(&self, now: Instant) -> Option<Duration> {
        self.count.spare(now)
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
        if self.count.ask(Instant::now()) {
            self.conn.display().sync(&self.queue, ());
            // What the socket does not take is kept (see [`ASKED_MOST`]). The
            // connection's end is told where it is read.
            let _ = self.conn.flush();
        }
    }

    /// So many questions were answered. Returns how long the compositor takes
    /// for a move, once known.
    pub(crate) fn answered(&mut self, questions: usize) -> Option<Duration> {
        let since = self.since.take();
        self.count.answered(questions, since, Instant::now())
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

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// One that answered before, taking `each` for a move.
    fn one_that_takes(each: Duration) -> Count {
        Count {
            took: vec![each; TOOK].into(),
            ..Count::default()
        }
    }

    #[test]
    fn what_went_out_after_the_question_is_not_answered_with_it() {
        let now = Instant::now();
        let mut c = Count {
            after: ASK_AFTER - 1,
            ..Count::default()
        };
        assert!(!c.ask(now), "too few");
        c.after += 1;
        assert!(c.ask(now) && !c.ask(now), "one question at a time");
        c.after = MOST - ASK_AFTER - 1;
        assert!(!c.over());
        c.after += 1;
        assert!(c.over() && !c.ask(now));
        c.answered(1, None, now);
        assert!(!c.over());
        assert_eq!((c.before.len(), c.after), (0, MOST - ASK_AFTER));
        assert!(c.ask(now));
    }

    /// One that stopped, and then handled all there was, answered for it all:
    /// moves do not wait for one more answer.
    #[test]
    fn no_move_waits_once_all_were_handled() {
        let start = Instant::now();
        let mut c = Count::default();
        for i in 0..200 {
            let now = start + MS(i);
            if c.wait(now).is_none() {
                c.sent(1, now);
                c.ask(now);
            }
        }
        assert!(c.over() && c.behind());
        let questions = c.before.len();
        assert!((2..=20).contains(&questions), "{questions} questions");
        c.answered(1, None, start);
        assert!(c.before.len() == questions - 1);
        c.answered(questions - 1, None, start);
        assert!(!c.over() && !c.behind() && c.after == 0);
    }

    /// How fast moves come does not tell how long one takes, as there is
    /// nothing to do most of the time at 1000 a second. Nor does a stop now
    /// and then, on a computer busy with other things.
    #[test]
    fn a_fast_compositor_gets_more_before_moves_wait() {
        let us = Duration::from_micros;
        for (takes, stops, most) in [
            (us(60), 0, MOST_FAST),
            (us(60), 45, MOST_FAST),
            (us(1200), 0, MOST),
        ] {
            for apart in [us(1000), us(125)] {
                let start = Instant::now();
                let (mut c, mut since) = (Count::default(), None);
                // When it has handled all it was sent: it answers then.
                let (mut free, mut asked) = (start, false);
                assert_eq!(c.most(), MOST, "not known yet");
                for i in 0..4000 {
                    let now = start + apart * i;
                    if asked && free <= now {
                        c.answered(1, since.take(), free);
                        asked = false;
                    }
                    if stops > 0 && i % 1600 == 0 {
                        free = free.max(now) + MS(stops);
                    }
                    if c.wait(now).is_none() {
                        c.sent(1, now);
                        since.get_or_insert((now, 0)).1 += 1;
                        free = free.max(now) + takes;
                        asked |= c.ask(now);
                    }
                }
                c.answered = [0; 2];
                let case = format!("{takes:?} for a move each {apart:?}");
                assert_eq!(c.most(), most, "{case}");
                assert!(c.each() >= Some(takes), "{case}: {:?}", c.each());
            }
        }
    }

    /// Moves at 1000 a second, or a stroke that takes 16 each time some go
    /// in, and a compositor that does not answer.
    #[test]
    fn the_newest_goes_in_now_and_then_without_an_answer() {
        for each in [1, 3, 16] {
            let start = Instant::now();
            let mut c = one_that_takes(MS(0));
            let (mut went, mut last) = (0, start);
            for i in 0..8000 {
                let now = start + MS(i);
                if c.wait(now).is_none() {
                    let moves = if c.over() { each } else { 1 };
                    c.sent(moves, now);
                    c.ask(now);
                    (went, last) = (went + moves, now);
                }
                let (behind, stopped) = (now - last, now - start);
                let most = match each {
                    1 if stopped < MS(2000) => MS(5) + stopped / 8,
                    3 if stopped < MS(600) => MS(15) + stopped / 4,
                    _ => MS(500),
                };
                assert!(behind <= most, "{behind:?} behind after {stopped:?}");
                let most = if stopped < MS(1000) { 176 } else { 400 };
                assert!(went <= most, "{went} after {stopped:?}");
            }
        }
    }

    /// A window that is busy, with mutter answering at once, gets fewer moves
    /// than mutter counts to while it stands still, and a mouse that reports
    /// 1000 times a second has none of its moves wait.
    #[test]
    fn a_busy_window_gets_few_moves() {
        let us = Duration::from_micros;
        for (apart, all) in [(us(1000), true), (us(500), false), (us(125), false)] {
            let start = Instant::now();
            let mut c = one_that_takes(MS(0));
            let (mut went, mut longest) = (Vec::new(), Duration::ZERO);
            for i in 0..16_000 {
                let now = start + apart * i;
                match c.spare(now) {
                    None => {
                        // Three at a time where the stroke turns.
                        let moves = if !all && i % 80 == 0 { 3 } else { 1 };
                        c.sent(moves, now);
                        c.answered(c.before.len(), None, now);
                        went.extend((0..moves).map(|_| now));
                    }
                    Some(left) => longest = longest.max(left),
                }
            }
            let most = |stands: Duration| {
                (0..went.len())
                    .map(|i| went[i..].partition_point(|&t| t < went[i] + stands))
                    .max()
                    .unwrap()
            };
            let case = format!("a move each {apart:?}");
            assert_eq!(went.len() == 16_000, all, "{case}");
            assert!(most(MS(300)) <= 384, "{} at {case}", most(MS(300)));
            assert!(longest <= EVERY * 3, "waited {longest:?} at {case}");
        }
    }

    /// Mutter looks for a window's answer three times before it takes it for
    /// one that hangs, however long it stops.
    #[test]
    fn no_three_answers_are_for_more_than_mutter_counts_to() {
        let start = Instant::now();
        let mut most = [0; 2];
        for stops in 0..5 * 5 * 5 {
            let stop = |n: u32| MS([1, 30, 100, 300, 1000][stops / 5_usize.pow(n) % 5]);
            // Moves that go in at once, right before some wait and after, and
            // with the button that ends the stroke.
            for (i, first, still, last) in [(0, 1, 1, 1), (0, 3, 3, 3), (1, 41, 16, 16)] {
                let (mut now, mut all) = (start, 0);
                let mut c = one_that_takes(MS(0));
                for n in 0..3 {
                    let until = now + stop(n);
                    let mut sent = 0;
                    while now < until {
                        if c.wait(now).is_none() {
                            // As many at once as bring it the farthest.
                            let moves = match c.over() {
                                true => still,
                                false if c.left() + 1 == c.most() => first,
                                false => 1,
                            };
                            c.sent(moves, now);
                            c.ask(now);
                            sent += moves;
                        }
                        now += Duration::from_micros(125);
                    }
                    c.sent(last, now);
                    c.ask(now);
                    all += sent + last;
                    c.answered(c.before.len(), None, now);
                    c.after = 0;
                }
                most[i] = all.max(most[i]);
            }
        }
        let [few, turns] = most;
        assert!(few < 300 && turns <= 400, "{few}, or {turns} of a stroke");
    }

    /// A GNOME that hangs, for five minutes with the mouse moving: it is left
    /// with few questions, and moves go on once it answered them.
    #[test]
    fn a_compositor_that_hangs_is_left_with_few_questions() {
        let start = Instant::now();
        let mut c = Count::default();
        for i in 0..300_000 {
            let now = start + MS(i);
            if c.wait(now).is_none() {
                c.sent(1, now);
                c.ask(now);
            }
        }
        assert_eq!(c.before.len(), ASKED_MOST);
        // Those after the last question are asked for as at first.
        c.answered(ASKED_MOST, None, start);
        assert!(c.before.is_empty() && c.after > 0);
        assert!(c.ask(start));
        c.answered(1, None, start);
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
            next: now,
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
