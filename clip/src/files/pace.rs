//! Keeping a copy from filling the link while the cursor is on the other
//! side.
//!
//! A copy sent as fast as TCP goes fills the queue in front of the slowest
//! link on the way (a network card, a switch port): the cursor's datagrams
//! and the keys on the control channel then wait behind up to that whole
//! queue. While [`Pacer::wait`] is told to pace, the pieces go at most
//! [`SHARE`] of the speed the channel was found to carry, so that queue
//! stays empty; otherwise they go as fast as they can.
//!
//! That speed is found while the copies go unpaced, over windows of
//! [`WINDOW`] in which sending was held up at least half the time (the
//! link, or the receiver, takes no more): the lowest but one of the last
//! [`SETTLE`] in a row, not counting the first. Writes go faster than the
//! link while the socket's buffer grows, mostly at first, so a single window,
//! or the first ones, would take more than the link carries for its speed;
//! the lowest may be one in which either computer was busy with something
//! else. Until then the pieces go as fast as the link takes them.
//!
//! A piece itself holds the link too, so a paced one is short ([`PIECE`]):
//! the cursor then waits less although the pieces take nearly all of the
//! link.
//!
//! Known or not, while the cursor is on the other side a piece also waits
//! for those before it to get through, once there are more of them on their
//! way than keep the link busy ([`Way`]). So the queue stays short also
//! before the speed is found, while it is tried higher and when something
//! else takes part of the link. That wait counts as held up by the channel,
//! so the speed is found the same; only not while it is still being found
//! how much the way holds, which on a long one takes a while.
//!
//! Paced windows tell the speed only when the link carries less than the
//! pace (something else takes part of it): sending is then held up, and
//! the pieces fall short of the pace; two such windows in a row lower the
//! speed to theirs. Right after pacing starts, the pieces may wait for the
//! buffer filled while unpaced; as they go slower than it drains, that
//! holds up one window at most. A source slower than the pace (a disk)
//! falls short too, but holds nothing up.
//!
//! A receiver that is slow for a while (a disk catching up) holds sending
//! up as a slow link does, and the speed found then is its speed. So once
//! the pieces have kept up with the pace for [`CALM`] windows, or for
//! [`CALM_SOON`] when it was seen to go faster, the speed is tried [`UP`]
//! times higher; kept up with for [`PROVE`] more windows, it stays and goes
//! up again. A window short of the pace before that ends the try: the speed
//! is what went and got through in it, or the one before when that was more
//! (when the window was held up, no more than the window's). So does a queue
//! on the way ([`Pacer::queues`]), with nothing more gone through. A try
//! fills the link for a window at most, with no more of a queue than [`Way`]
//! lets there be; each that found nothing makes the next wait twice as long,
//! up to [`CALM_MAX`].
//!
//! Channels that leave through the same link (a server's to each of its
//! clients) each keep their own pace for the way to their peer, and go
//! through a [`LinkPace`] too: one pacer for all their pieces, so that
//! together they go at most [`SHARE`] of what the link carries. Its windows
//! are held up only when every channel that sent in them was, as a link
//! that carries no more holds them all up; one held up by its own peer
//! alone is not the link's speed. A channel's window short of its own pace
//! as it waited for the link's tells nothing of its way: it neither keeps
//! nor fails a try.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use proto::FILE_CHUNK_MAX;
use proto::sock::Backlog;

use super::lock;

/// How long the speed of the channel is measured over.
pub const WINDOW: Duration = Duration::from_millis(200);
/// Windows held up in a row, after the first, that the speed is the
/// lowest but one of.
pub const SETTLE: usize = 5;
/// Share of the speed found that the pieces go at while paced.
pub const SHARE: f64 = 0.95;
/// Most bytes sent at once after a pause while paced, as far as the way
/// takes them: a wait may end late by the tick of the system's timer.
pub const BURST: f64 = 192.0 * 1024.0;
/// How long they take the link at most, and the least of them.
const BURST_FOR: Duration = Duration::from_millis(2);
const BURST_MIN: f64 = 16.0 * 1024.0;
/// How long a paced piece takes the link: what a datagram that comes behind
/// it waits for.
const PIECE: Duration = Duration::from_micros(500);
/// The same on a way shorter than [`LONG`] where waits end on time, with
/// less let on it too: a datagram then waits half as long on a 1 Gbit/s link.
const PIECE_NEAR: Duration = Duration::from_micros(250);
/// What the length of a paced piece is a multiple of, and the least of it.
const PIECE_STEP: usize = 4096;
/// The most bytes let on a way past what it holds and [`SLACK`] is worth.
pub const AHEAD: f64 = 64.0 * 1024.0;
/// The least of them, for a slow link.
const AHEAD_MIN: f64 = 8.0 * 1024.0;
/// How long they take the link otherwise.
const AHEAD_FOR: Duration = Duration::from_millis(1);
/// The same where a piece is [`PIECE_NEAR`]. On a link of 2 Gbit/s and more
/// [`AHEAD`] is no more than that, so it carries what it did.
const AHEAD_NEAR: Duration = Duration::from_micros(300);
/// A way as long as [`LONG`] starts with this many of them, a shorter one
/// with its share, until what it takes is known: it takes a round trip to
/// find that more fits.
const AHEAD_LONG: f64 = 40.0 * 1024.0;
const LONG: Duration = Duration::from_millis(10);
/// How much longer than its round trip a way is kept busy for: a piece that
/// waits sees late that those before it got through. Where a wait may end a
/// timer's tick late, twice as long as on Linux.
const SLACK: Duration = Duration::from_micros(if ON_TIME { 500 } else { 1000 });
/// Whether a wait ends when it should: elsewhere it may a timer's tick late.
const ON_TIME: bool = cfg!(target_os = "linux");
/// How long what a way takes is measured over, or its round trip when that
/// is longer.
const SAMPLE: Duration = Duration::from_millis(50);
/// The same on a way shorter than [`LONG`] until what it takes is known: it
/// starts with little on it, and a small copy is soon over.
const SAMPLE_FIRST: Duration = Duration::from_millis(10);
/// Share of the most a way took that is left after each [`SAMPLE`] in which
/// it took less.
const KEEP: f64 = 0.95;
/// How much more than it is known to hold may be on a way that shows no
/// queue: as much as the link takes in this time, which is the queue it makes
/// once the link is full.
const MORE: Duration = Duration::from_millis(1);
/// The most of that, as a share of what the way holds.
const MORE_MAX: f64 = 0.5;
/// A way that took this many times more than before was found to take more.
const GREW: f64 = 1.05;
/// Measures without that after which what a way takes is known.
const FLAT: u32 = 3;
/// How often a piece that waits for those before it looks again: often
/// enough that the way does not run empty meanwhile.
pub const LOOK: Duration = Duration::from_micros(if ON_TIME { 250 } else { 500 });
/// A paced window whose speed is under this share of the pace fell short.
const SHORT: f64 = 0.9;
/// Paced windows kept up with in a row before the speed is tried higher.
pub const CALM: usize = 10;
/// The same while the speed is [`BELOW`] times less than a window had: a
/// computer busy for a moment, or something else on the link, made it low.
const CALM_SOON: usize = 3;
const BELOW: f64 = 1.1;
/// The most of them, after tries that found nothing.
pub const CALM_MAX: usize = 1500;
/// How many times higher a try takes the speed.
pub const UP: f64 = 2.0;
/// Windows kept up with after a try that keep the speed tried.
pub const PROVE: usize = 2;
/// Share of the pace told last it moves by before it is told again.
const TELL: f64 = 0.3;

/// The way of a channel to its peer, as the system counts what is on it: on
/// a link that carries `best` bytes a second, no more than that times the
/// round trip fits on the way itself, and the rest queues.
///
/// `best` is what the peer acknowledged, so no more than was let on the way:
/// with only that let on it again, a long way would never show what it takes,
/// and the pacer would take what it is meanwhile for the link's speed. So
/// while the round trip shows no queue, [`MORE`] goes on it, and as long as
/// `best` grows with it, a piece that waits is not held up by the link
/// ([`Way::growing`]).
pub struct Way {
    /// The shortest round trip.
    trip: Duration,
    /// The most the peer acknowledged lately, bytes a second.
    best: f64,
    sent: u64,
    /// Since when it is measured, and the bytes acknowledged by then.
    since: Option<(Instant, u64)>,
    /// How much longer than the shortest the round trip was since then, at
    /// the least: pieces sent together wait for each other for a moment, a
    /// queue is what stays.
    waits: Duration,
    /// The last measure saw no queue.
    clear: bool,
    /// `best` when the way was last found to take more, and the measures
    /// since.
    level: f64,
    flat: u32,
    /// What it takes was known once.
    known: bool,
    /// [`SLACK`].
    slack: Duration,
    /// Waits end on time here ([`ON_TIME`]).
    on_time: bool,
}

impl Way {
    pub fn new() -> Way {
        Way {
            trip: Duration::MAX,
            best: 0.0,
            sent: 0,
            since: None,
            waits: Duration::MAX,
            clear: true,
            level: 0.0,
            flat: 0,
            known: false,
            slack: SLACK,
            on_time: ON_TIME,
        }
    }

    /// Whether less on the way than elsewhere keeps the link busy.
    fn near(&self) -> bool {
        self.on_time && self.trip < LONG
    }

    /// `n` bytes more were written.
    pub fn sent(&mut self, n: u64) {
        self.sent += n;
    }

    /// Bytes a second it takes, as far as found.
    pub fn takes(&self) -> f64 {
        self.best
    }

    /// Finds anew whether it takes more: a try of the pacer began.
    pub fn look_again(&mut self) {
        self.flat = 0;
    }

    /// Whether pieces queued on it all through the last measure.
    pub fn queues(&self) -> bool {
        self.since.is_some() && !self.clear
    }

    /// Whether it is still being found what the way takes; never where the
    /// system does not tell what is on it.
    pub fn growing(&self) -> bool {
        self.since.is_some() && self.clear && self.flat < FLAT
    }

    /// Whether `b`, on its way at `at`, is more than keeps the link busy, so
    /// that a paced piece waits.
    pub fn full(&mut self, b: &Backlog, at: Instant) -> bool {
        self.trip = self.trip.min(b.min_rtt);
        let through = self.sent.saturating_sub(b.bytes);
        let (since, before) = *self.since.get_or_insert((at, through));
        let dt = at.saturating_duration_since(since);
        let sample = if !self.known && self.trip < LONG {
            SAMPLE_FIRST
        } else {
            SAMPLE
        };
        if dt >= sample.max(self.trip) {
            let speed = through.saturating_sub(before) as f64 / dt.as_secs_f64();
            self.best = speed.max(self.best * KEEP);
            self.since = Some((at, through));
            // On a link kept busy, what goes past the way itself queues: half
            // of that tells it from a round trip that varies a little.
            let waits = std::mem::replace(&mut self.waits, Duration::MAX);
            self.clear = waits.as_secs_f64() * self.best <= self.past() / 2.0;
            if self.best >= self.level * GREW {
                self.level = self.best;
                self.flat = 0;
            } else {
                self.flat = self.flat.saturating_add(1);
            }
            self.known |= !self.growing();
        }
        self.waits = self.waits.min(b.rtt.saturating_sub(self.trip));
        let holds = self.best * self.trip.as_secs_f64();
        let more = if self.growing() {
            (self.best * MORE.as_secs_f64()).min(holds * MORE_MAX)
        } else {
            0.0
        };
        b.bytes as f64 > self.past() + holds + more
    }

    /// Bytes let on it past what it holds: they queue on a link kept busy.
    fn past(&self) -> f64 {
        let least = if !self.known {
            let long = self.trip.as_secs_f64() / LONG.as_secs_f64();
            (AHEAD_LONG * long).clamp(AHEAD_MIN, AHEAD_LONG)
        } else {
            AHEAD_MIN
        };
        let time = if self.near() { AHEAD_NEAR } else { AHEAD_FOR };
        let ahead = (self.best * time.as_secs_f64()).clamp(least, AHEAD);
        ahead + self.best * self.slack.as_secs_f64()
    }
}

pub struct Pacer {
    /// Bytes a second the channel carries, when found.
    speed: Option<f64>,
    since: Instant,
    bytes: u64,
    /// How long each channel that sent in the window was held up, and what
    /// its way takes, by the number it sends with.
    blocked: Vec<(usize, Duration, f64)>,
    /// Paced at some time in the window.
    paced_in_window: bool,
    /// Waited for the pace of the link in the window ([`Pacer::held`]).
    held: bool,
    /// Unpaced windows held up in a row.
    run: usize,
    /// The speeds of the last [`SETTLE`] of them, the first not counted.
    recent: VecDeque<f64>,
    /// The speed of the paced window before, when it was held up.
    paced_full: Option<f64>,
    /// Paced windows in a row that kept up with the pace.
    calm: usize,
    /// Tries that found nothing since the speed was found.
    failed: u32,
    /// The highest speed found or of a window it was found from.
    peak: f64,
    /// While the speed is tried higher: the speed before, and the windows
    /// kept up with since.
    trying: Option<(f64, usize)>,
    /// Bytes that may go now, negative when ahead of the pace.
    credit: f64,
    at: Instant,
    paced: bool,
}

impl Pacer {
    pub fn new(at: Instant) -> Pacer {
        Pacer {
            speed: None,
            since: at,
            bytes: 0,
            blocked: Vec::new(),
            paced_in_window: false,
            held: false,
            run: 0,
            recent: VecDeque::with_capacity(SETTLE),
            paced_full: None,
            calm: 0,
            failed: 0,
            peak: 0.0,
            trying: None,
            credit: 0.0,
            at,
            paced: false,
        }
    }

    /// Pieces queue on the way, which takes `through` bytes a second: a try
    /// that got no more through than before ends now rather than with its
    /// window.
    pub fn queues(&mut self, through: f64) {
        if let Some((before, _)) = self.trying
            && through <= before * GREW
        {
            self.speed = Some(before);
            self.trying = None;
            self.calm = 0;
            self.failed += 1;
        }
    }

    /// The speed the channel was found to carry, bytes a second.
    pub fn speed(&self) -> Option<f64> {
        self.speed
    }

    /// Whether the speed is being tried higher.
    pub fn trying(&self) -> bool {
        self.trying.is_some()
    }

    /// The most the pieces go at now, bytes a second; `None` when unpaced.
    pub fn rate(&self) -> Option<f64> {
        self.speed.filter(|_| self.paced).map(|s| s * SHARE)
    }

    /// The pace to tell of now, after `told` (the one told last), if any:
    /// once it holds (no try going on, so a climb is told once it ends),
    /// and moved by more than [`TELL`] since.
    pub fn news(&self, told: Option<f64>) -> Option<f64> {
        let rate = self.rate().filter(|_| self.trying.is_none())?;
        told.is_none_or(|t| (rate - t).abs() > t * TELL)
            .then_some(rate)
    }

    /// The most bytes for the next piece: unpaced all a `FileChunk` takes,
    /// paced what the link (what `way` takes, while its speed is not known)
    /// carries in [`PIECE`] or [`PIECE_NEAR`].
    pub fn piece(&self, way: &Way) -> usize {
        if !self.paced {
            return FILE_CHUNK_MAX;
        }
        let time = if way.near() { PIECE_NEAR } else { PIECE };
        let len = self.rate().unwrap_or(way.best) * time.as_secs_f64();
        (len as usize / PIECE_STEP * PIECE_STEP).clamp(PIECE_STEP, FILE_CHUNK_MAX)
    }

    /// How long to wait at `at` before the next piece, `paced` or not;
    /// `None` when it may go now.
    pub fn wait(&mut self, paced: bool, at: Instant) -> Option<Duration> {
        self.roll(at);
        if paced != self.paced {
            self.paced = paced;
            self.credit = 0.0;
            self.at = at;
        }
        let rate = self.rate()?;
        self.paced_in_window = true;
        let burst = (rate * BURST_FOR.as_secs_f64()).clamp(BURST_MIN, BURST);
        let dt = at.saturating_duration_since(self.at).as_secs_f64();
        self.at = at;
        self.credit = (self.credit + dt * rate).min(burst);
        if self.credit >= 0.0 {
            return None;
        }
        // Whole microseconds, rounded up: a wait rounded down to nothing
        // would leave the credit short again.
        let micros = (-self.credit / rate * 1e6).ceil().max(1.0);
        Some(Duration::from_micros(micros as u64))
    }

    /// The next piece waits for the pace of the link the channel shares
    /// ([`LinkPace`]) rather than for this one.
    pub fn held(&mut self) {
        self.held = true;
    }

    /// `n` bytes went out at `at`; the channel took `blocked` to take them,
    /// and its way takes `through` bytes a second ([`Way::takes`]).
    pub fn sent(&mut self, n: u64, blocked: Duration, through: f64, at: Instant) {
        self.sent_by(0, n, blocked, through, at);
    }

    /// As [`Pacer::sent`], by the channel numbered `part` among those that
    /// share the pacer.
    fn sent_by(&mut self, part: usize, n: u64, blocked: Duration, through: f64, at: Instant) {
        self.bytes += n;
        match self.blocked.iter_mut().find(|b| b.0 == part) {
            Some(b) => {
                b.1 += blocked;
                b.2 = through;
            }
            None => self.blocked.push((part, blocked, through)),
        }
        if self.rate().is_some() {
            self.credit -= n as f64;
        }
        self.roll(at);
    }

    /// Ends the window at `at` once it is [`WINDOW`] long.
    fn roll(&mut self, at: Instant) {
        let dt = at.saturating_duration_since(self.since);
        if dt < WINDOW {
            return;
        }
        let speed = self.bytes as f64 / dt.as_secs_f64();
        let blocked = self.blocked.iter().map(|b| b.1).min();
        let full =
            blocked.is_some_and(|b| b.as_secs_f64() >= dt.as_secs_f64() / 2.0) && speed > 0.0;
        let short = self.rate().is_none_or(|r| speed < r * SHORT);
        match (full, self.paced_in_window) {
            (true, false) => {
                self.paced_full = None;
                self.run += 1;
                if self.run > 1 {
                    if self.recent.len() == SETTLE {
                        self.recent.pop_front();
                    }
                    self.recent.push_back(speed);
                }
                if self.recent.len() == SETTLE {
                    let mut low: Vec<f64> = self.recent.iter().copied().collect();
                    low.sort_by(f64::total_cmp);
                    self.speed = Some(low[1]);
                    self.peak = low[SETTLE - 1];
                    self.calm = 0;
                    self.failed = 0;
                    self.trying = None;
                }
            }
            (_, true) if !short => {
                self.run = 0;
                self.recent.clear();
                self.paced_full = None;
                self.calm += 1;
                let tried = match &mut self.trying {
                    Some((_, kept)) => {
                        *kept += 1;
                        *kept >= PROVE
                    }
                    None => {
                        let calm = match self.speed {
                            Some(s) if s * BELOW <= self.peak => CALM_SOON,
                            _ => CALM,
                        };
                        self.calm >= (calm << self.failed.min(10)).min(CALM_MAX)
                    }
                };
                if tried && let Some(now) = self.speed {
                    self.trying = Some((now, 0));
                    self.speed = Some(now * UP);
                }
            }
            (false, true) if self.held => {}
            (full, true) if self.trying.is_some() => {
                self.run = 0;
                self.recent.clear();
                self.paced_full = None;
                self.calm = 0;
                let before = self.trying.take().map_or(speed, |(before, _)| before);
                let least = if full { before.min(speed) } else { before };
                // What went into the socket's buffer did not get through.
                let through = speed.min(self.blocked.iter().map(|b| b.2).sum());
                self.speed = Some(least.max(through));
                self.peak = self.peak.max(through);
                if through > before * GREW {
                    self.failed = 0;
                } else {
                    self.failed += 1;
                }
            }
            (true, true) => {
                self.run = 0;
                self.recent.clear();
                self.calm = 0;
                if let (Some(before), Some(now)) = (self.paced_full, self.speed) {
                    self.speed = Some(now.min(before.max(speed)));
                }
                self.paced_full = Some(speed);
            }
            _ => {
                self.run = 0;
                self.recent.clear();
                self.paced_full = None;
                self.calm = 0;
                if let Some((before, _)) = self.trying.take() {
                    self.speed = Some(before);
                }
            }
        }
        self.since = at;
        self.bytes = 0;
        self.blocked.clear();
        self.held = false;
        self.paced_in_window = self.rate().is_some();
    }
}

/// One pacer for the pieces of every channel that leaves through the same
/// link, besides each one's own (see the module's notes).
pub struct LinkPace {
    pacer: Mutex<Pacer>,
    parts: AtomicUsize,
}

impl Default for LinkPace {
    fn default() -> LinkPace {
        LinkPace {
            pacer: Mutex::new(Pacer::new(Instant::now())),
            parts: AtomicUsize::new(0),
        }
    }
}

impl LinkPace {
    /// A number for a channel to send with, its own.
    pub fn part(&self) -> usize {
        self.parts.fetch_add(1, Ordering::Relaxed)
    }

    /// As [`Pacer::wait`], for the pieces of all the channels together.
    pub fn wait(&self, paced: bool, at: Instant) -> Option<Duration> {
        lock(&self.pacer).wait(paced, at)
    }

    /// As [`Pacer::sent`], by the channel numbered `part`.
    pub fn sent(&self, part: usize, n: u64, blocked: Duration, through: f64, at: Instant) {
        lock(&self.pacer).sent_by(part, n, blocked, through, at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: f64 = 1_000_000.0;

    /// Sends 64 KiB pieces from `t` for `secs` over a link of `link` bytes
    /// a second (each piece blocks for as long as the link takes it), paced
    /// or not; returns the bytes sent and the time it ends at.
    fn run(p: &mut Pacer, t: Instant, secs: f64, link: f64, paced: bool) -> (u64, Instant) {
        let piece = 64 * 1024u64;
        let end = t + Duration::from_secs_f64(secs);
        let (mut now, mut sent) = (t, 0);
        while now < end {
            if let Some(w) = p.wait(paced, now) {
                now += w;
                continue;
            }
            let took = Duration::from_secs_f64(piece as f64 / link);
            now += took;
            sent += piece;
            p.sent(piece, took, link, now);
        }
        (sent, now)
    }

    #[test]
    fn unpaced_the_speed_of_a_full_link_is_found_and_nothing_waits() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        assert_eq!(p.wait(true, t), None, "no speed known: goes at once");
        let (_, t1) = run(&mut p, t, 1.0, 100.0 * MB, false);
        assert_eq!(p.speed(), None, "not yet {SETTLE} windows after the first");
        let (sent, t2) = run(&mut p, t1, 1.0, 100.0 * MB, false);
        let s = p.speed().unwrap();
        assert!((s - 100.0 * MB).abs() < MB, "{s}");
        let secs = t2.duration_since(t1).as_secs_f64();
        assert!(sent as f64 / secs > 99.0 * MB);
        assert_eq!(p.rate(), None);
    }

    #[test]
    fn paced_the_pieces_go_at_the_share_of_the_speed_found() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, t1) = run(&mut p, t, 2.0, 100.0 * MB, false);
        let (sent, t2) = run(&mut p, t1, 1.5, 100.0 * MB, true);
        let speed = sent as f64 / t2.duration_since(t1).as_secs_f64();
        let want = 100.0 * MB * SHARE;
        assert!((speed - want).abs() < 0.02 * want, "{speed} against {want}");
        // The speed found does not drop for the pacing.
        assert!((p.speed().unwrap() - 100.0 * MB).abs() < MB);
        // Unpaced again: full speed.
        let (sent, t3) = run(&mut p, t2, 1.0, 100.0 * MB, false);
        assert!(sent as f64 / t3.duration_since(t2).as_secs_f64() > 99.0 * MB);
    }

    #[test]
    fn waiting_for_the_buffer_to_drain_as_pacing_starts_keeps_the_speed() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, t1) = run(&mut p, t, 2.0, 100.0 * MB, false);
        // Paced now: the first pieces wait for the socket's buffer, filled
        // while unpaced, and get through slowly.
        let (_, t2) = run(&mut p, t1, 0.08, 5.0 * MB, true);
        let (sent, t3) = run(&mut p, t2, 1.0, 100.0 * MB, true);
        assert!((p.speed().unwrap() - 100.0 * MB).abs() < MB);
        let speed = sent as f64 / t3.duration_since(t2).as_secs_f64();
        assert!((speed - 100.0 * MB * SHARE).abs() < 2.0 * MB, "{speed}");
    }

    #[test]
    fn a_link_slower_than_the_pace_lowers_the_speed() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, t1) = run(&mut p, t, 2.0, 100.0 * MB, false);
        // Something else takes most of the link: 30 MB/s left.
        let (_, _) = run(&mut p, t1, 1.0, 30.0 * MB, true);
        let s = p.speed().unwrap();
        assert!((s - 30.0 * MB).abs() < MB, "{s}");
        assert!((p.rate().unwrap() - 30.0 * MB * SHARE).abs() < MB);
    }

    #[test]
    fn the_windows_while_the_buffer_grows_are_not_taken_for_the_speed() {
        // Writes go faster than the 50 MB/s link at first: the socket's
        // buffer takes them.
        let t = Instant::now();
        let mut p = Pacer::new(t);
        p.sent(8 << 20, Duration::from_millis(150), 0.0, t + WINDOW);
        let mut at = t + WINDOW;
        for fast in [80.0, 70.0, 60.0] {
            at = run(&mut p, at, 0.2, fast * MB, false).1;
        }
        assert_eq!(p.speed(), None);
        run(&mut p, at, 1.2, 50.0 * MB, false);
        let s = p.speed().unwrap();
        assert!((s - 50.0 * MB).abs() < MB, "{s}");
    }

    #[test]
    fn a_source_slower_than_the_pace_keeps_the_speed() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, t1) = run(&mut p, t, 2.0, 100.0 * MB, false);
        // Paced at 75 MB/s, a disk gives 20 MB/s: short of the pace, but
        // the writes do not wait.
        let mut now = t1;
        for _ in 0..300 {
            if let Some(w) = p.wait(true, now) {
                now += w;
            }
            now += Duration::from_secs_f64(64.0 * 1024.0 / (20.0 * MB));
            p.sent(64 * 1024, Duration::from_micros(10), 0.0, now);
        }
        assert!((p.speed().unwrap() - 100.0 * MB).abs() < MB);
    }

    #[test]
    fn a_receiver_slow_at_first_does_not_hold_the_pace_down() {
        // The cursor is on the client from the start: the speed is found
        // while the receiver takes only 1 MB/s for its first 2 s, then it
        // takes 100 MB/s.
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, t1) = run(&mut p, t, 2.0, MB, true);
        let s = p.speed().unwrap();
        assert!(s < 1.1 * MB, "{s}");
        let (_, t2) = run(&mut p, t1, 40.0, 100.0 * MB, true);
        let (sent, t3) = run(&mut p, t2, 5.0, 100.0 * MB, true);
        let speed = sent as f64 / t3.duration_since(t2).as_secs_f64();
        assert!(speed > 60.0 * MB, "{speed}");
    }

    #[test]
    fn the_pace_is_told_once_found_and_once_it_holds_after_climbing() {
        // Found while the receiver takes 1 MB/s for its first 2 s, then
        // climbing back to the 100 MB/s link: one line for each, none for
        // every try on the way.
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let piece = 64 * 1024u64;
        let (mut now, mut told, mut lines) = (t, None, Vec::new());
        while now < t + Duration::from_secs(45) {
            if let Some(w) = p.wait(true, now) {
                now += w;
                continue;
            }
            let link = if now < t + Duration::from_secs(2) {
                MB
            } else {
                100.0 * MB
            };
            let took = Duration::from_secs_f64(piece as f64 / link);
            now += took;
            p.sent(piece, took, link, now);
            if let Some(r) = p.news(told) {
                told = Some(r);
                lines.push(r);
            }
        }
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0] < MB, "{lines:?}");
        assert!(lines[1] > 60.0 * MB && lines[1] < 100.0 * MB, "{lines:?}");
        // Something else takes most of the link: the pace goes down by more
        // than it is told again for.
        let (_, _) = run(&mut p, now, 1.0, 30.0 * MB, true);
        let r = p.news(told).unwrap();
        assert!((r - 30.0 * MB * SHARE).abs() < 2.0 * MB, "{r}");
        assert_eq!(p.news(Some(r)), None);
    }

    /// Two channels sending 64 KiB pieces from `t` through one link of
    /// `link` bytes a second, the second's peer taking `path` at most, with
    /// their `own` pacers and both through `shared` when given. A write
    /// waits only while 1 MB of its channel's is yet to go out. The second
    /// starts at `join`; both are paced from `paced` on. Returns the bytes
    /// each sent in the last `last` seconds of `secs`.
    fn two(
        mut own: [Pacer; 2],
        shared: Option<&LinkPace>,
        t: Instant,
        [link, path]: [f64; 2],
        [join, paced]: [f64; 2],
        [secs, last]: [f64; 2],
    ) -> [u64; 2] {
        let piece = 64 * 1024u64;
        let room = 16;
        let at = |s: f64| t + Duration::from_secs_f64(s);
        let (end, from) = (at(secs), at(secs - last));
        let parts = shared.map_or([0, 0], |l| [l.part(), l.part()]);
        let mut ready = [t, at(join)];
        // When each piece of a channel's yet to go out goes.
        let mut out: [VecDeque<Instant>; 2] = [VecDeque::new(), VecDeque::new()];
        // A piece written: how long it blocked.
        let mut going: [Option<Duration>; 2] = [None, None];
        let (mut link_free, mut sent) = (t, [0u64; 2]);
        loop {
            let i = if ready[0] <= ready[1] { 0 } else { 1 };
            let now = ready[i];
            if now >= end {
                return sent;
            }
            if let Some(took) = going[i].take() {
                own[i].sent(piece, took, 0.0, now);
                if let Some(l) = shared {
                    l.sent(parts[i], piece, took, 0.0, now);
                }
                if now >= from {
                    sent[i] += piece;
                }
            }
            let p = now >= at(paced);
            let w = own[i].wait(p, now).or_else(|| {
                let w = shared.and_then(|l| l.wait(p, now));
                if w.is_some() {
                    own[i].held();
                }
                w
            });
            if let Some(w) = w {
                ready[i] = now + w;
                continue;
            }
            let q = &mut out[i];
            while q.front().is_some_and(|&f| f <= now) {
                q.pop_front();
            }
            let taken = if q.len() >= room {
                q[q.len() - room]
            } else {
                now
            };
            let mut done = link_free.max(taken) + Duration::from_secs_f64(piece as f64 / link);
            link_free = done;
            if i == 1 {
                let last = q.back().copied().unwrap_or(taken);
                done = done.max(last + Duration::from_secs_f64(piece as f64 / path));
            }
            q.push_back(done);
            going[i] = Some(taken - now);
            ready[i] = taken;
        }
    }

    #[test]
    fn a_channel_that_joins_goes_within_the_pace_of_the_link() {
        // The first finds the link alone and is paced; the second starts
        // then: together they go no faster than the first alone.
        let (link, t) = (100.0 * MB, Instant::now());
        let shared = LinkPace::default();
        let own = [Pacer::new(t), Pacer::new(t)];
        let [a, b] = two(
            own,
            Some(&shared),
            t,
            [link, f64::INFINITY],
            [4.0, 2.0],
            [30.0, 20.0],
        );
        let speed = (a + b) as f64 / 20.0;
        assert!(speed < link * SHARE * 1.05, "{speed}");
        assert!(speed > link * SHARE * 0.8, "{speed}");
        assert!(b as f64 / 20.0 > 10.0 * MB, "{b}");
    }

    #[test]
    fn channels_that_found_the_link_apart_go_within_its_pace_together() {
        // Each found the whole link while it sent alone, the link's pacer
        // too; then both send, paced: each one's own pace is nearly
        // all of the link, together they would fill it.
        let (link, t) = (100.0 * MB, Instant::now());
        let shared = LinkPace::default();
        let mut own = [Pacer::new(t), Pacer::new(t)];
        let (_, t1) = run(&mut own[0], t, 2.0, link, false);
        run(&mut lock(&shared.pacer), t, 2.0, link, false);
        let (_, t2) = run(&mut own[1], t1, 2.0, link, false);
        run(&mut lock(&shared.pacer), t1, 2.0, link, false);
        let [a, b] = two(
            own,
            Some(&shared),
            t2,
            [link, f64::INFINITY],
            [0.0, 0.0],
            [2.0, 2.0],
        );
        let speed = (a + b) as f64 / 2.0;
        assert!(speed < link * SHARE * 1.05, "{speed}");
        assert!(speed > link * SHARE * 0.8, "{speed}");
    }

    #[test]
    fn a_channel_slow_to_its_peer_does_not_hold_the_pace_of_the_link_down() {
        // The second's peer takes 10 MB/s: it is held up all the time, the
        // link is not. Paced from the start.
        let (link, t) = (100.0 * MB, Instant::now());
        let shared = LinkPace::default();
        let own = [Pacer::new(t), Pacer::new(t)];
        let [a, b] = two(
            own,
            Some(&shared),
            t,
            [link, 10.0 * MB],
            [0.0, 0.0],
            [60.0, 20.0],
        );
        let (a, b) = (a as f64 / 20.0, b as f64 / 20.0);
        assert!(a + b < link * SHARE * 1.05, "{a} {b}");
        assert!(a > 0.6 * (link - 10.0 * MB), "{a} {b}");
    }

    #[test]
    fn a_receiver_that_stalls_after_a_fast_start_gets_the_pace_back_soon() {
        // 100 MB/s at first, then the receiver takes 1 MB/s for 2 s while
        // the speed is found.
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, t1) = run(&mut p, t, 0.6, 100.0 * MB, true);
        let (_, t2) = run(&mut p, t1, 2.0, MB, true);
        let s = p.speed().unwrap();
        assert!(s < 1.1 * MB, "{s}");
        let (_, t3) = run(&mut p, t2, 10.0, 100.0 * MB, true);
        let (sent, t4) = run(&mut p, t3, 2.0, 100.0 * MB, true);
        let speed = sent as f64 / t4.duration_since(t3).as_secs_f64();
        assert!(speed > 60.0 * MB, "{speed}");
    }

    #[test]
    fn the_pace_seldom_goes_past_a_steady_link() {
        let link = 100.0 * MB;
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, mut now) = run(&mut p, t, 2.0, link, false);
        let end = now + Duration::from_secs(120);
        let (mut over, mut all) = (Duration::ZERO, Duration::ZERO);
        while now < end {
            let (_, next) = run(&mut p, now, WINDOW.as_secs_f64(), link, true);
            if p.rate().unwrap() > link {
                over += next - now;
            }
            all += next - now;
            now = next;
        }
        assert!(
            over.as_secs_f64() < 0.02 * all.as_secs_f64(),
            "{over:?} of {all:?}"
        );
        let s = p.speed().unwrap();
        assert!(s <= link * 1.01 && s > 0.5 * link, "{s}");
    }

    #[test]
    fn a_try_past_the_link_that_a_buffer_takes_at_first_waits_longer_each_time() {
        // Writes go into a 4 MB socket buffer the 100 MB/s link drains and
        // wait only once it is full: a try past the link falls short before
        // it holds anything up.
        let (link, room) = (100.0 * MB, 4.0 * MB);
        let piece = 64 * 1024u64;
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, mut now) = run(&mut p, t, 2.0, link, false);
        let (mut queued, mut at) = (0.0f64, now);
        let end = now + Duration::from_secs(120);
        let (start, mut over) = (now, Duration::ZERO);
        while now < end {
            let (before, past) = (now, p.rate().is_some_and(|r| r > link));
            if let Some(w) = p.wait(true, now) {
                now += w;
            } else {
                queued = (queued - now.duration_since(at).as_secs_f64() * link).max(0.0);
                queued += piece as f64;
                at = now;
                let took = Duration::from_secs_f64((queued - room).max(0.0) / link);
                now += took + Duration::from_micros(20);
                p.sent(piece, took, link, now);
            }
            if past {
                over += now - before;
            }
        }
        let all = now - start;
        assert!(
            over.as_secs_f64() < 0.03 * all.as_secs_f64(),
            "{over:?} of {all:?}"
        );
        let s = p.speed().unwrap();
        assert!(s <= link * 1.05 && s > 0.5 * link, "{s}");
    }

    #[test]
    fn a_try_past_what_the_source_gives_waits_longer_each_time() {
        // Found at 100 MB/s; then the source gives 120 MB/s at most and the
        // link takes it all at once: a try to twice that falls short, holding
        // nothing up.
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, mut now) = run(&mut p, t, 2.0, 100.0 * MB, false);
        let end = now + Duration::from_secs(120);
        let mut tries = 0;
        while now < end {
            let before = p.speed();
            if let Some(w) = p.wait(true, now) {
                now += w;
            } else {
                now += Duration::from_secs_f64(64.0 * 1024.0 / (120.0 * MB));
                p.sent(64 * 1024, Duration::from_micros(10), 0.0, now);
            }
            if p.speed() > before {
                tries += 1;
            }
        }
        assert!((1..=5).contains(&tries), "{tries}");
        assert_eq!(p.speed(), Some(100.0 * MB));
    }

    /// A link of `link` bytes a second behind a queue as long as it gets,
    /// `trip` there and back.
    struct Link {
        link: f64,
        trip: Duration,
        /// What a wait is a multiple of, as the system's timer has it.
        tick: Duration,
        /// [`SLACK`] there.
        slack: Duration,
    }

    /// What came of sending over a [`Link`].
    struct Sent {
        /// The longest the queue was, in seconds.
        longest: f64,
        bytes: u64,
        speed: Option<f64>,
    }

    impl Link {
        fn new(mb: f64, trip_ms: u64) -> Link {
            Link {
                link: mb * MB,
                trip: Duration::from_millis(trip_ms),
                tick: Duration::from_micros(1),
                slack: SLACK,
            }
        }

        fn waited(&self, w: Duration) -> Duration {
            let ticks = w.as_nanos().div_ceil(self.tick.as_nanos());
            self.tick * ticks as u32
        }

        /// Sends for `secs` as `send_all` does, paced from the start; the
        /// socket takes all it is given up to 4 MB.
        fn send(&self, secs: f64) -> Sent {
            let t = Instant::now();
            let (mut p, mut way) = (Pacer::new(t), Way::new());
            way.slack = self.slack;
            way.on_time = self.tick < Duration::from_micros(500);
            // When each piece on its way went and is acknowledged, and its
            // length.
            let mut out: VecDeque<(Instant, Instant, u64)> = VecDeque::new();
            let (mut now, mut free, mut rtt) = (t, t, self.trip);
            let (mut longest, mut bytes, mut going) = (0.0f64, 0, 0);
            while now < t + Duration::from_secs_f64(secs) {
                if let Some(w) = p.wait(true, now) {
                    now += self.waited(w);
                    continue;
                }
                let from = now;
                let piece = p.piece(&way) as u64;
                loop {
                    while let Some(&(went, acked, n)) = out.front()
                        && acked <= now
                    {
                        // Smoothed as TCP does.
                        rtt = (rtt * 7 + (acked - went)) / 8;
                        going -= n;
                        out.pop_front();
                    }
                    let b = Backlog {
                        bytes: going,
                        min_rtt: self.trip,
                        rtt,
                    };
                    if !way.full(&b, now) && b.bytes < 4 << 20 {
                        break;
                    }
                    now += self.waited(LOOK);
                }
                free = free.max(now) + Duration::from_secs_f64(piece as f64 / self.link);
                out.push_back((now, free + self.trip, piece));
                going += piece;
                longest = longest.max((free - now).as_secs_f64());
                bytes += piece;
                way.sent(piece);
                let blocked = if way.growing() {
                    Duration::ZERO
                } else {
                    now - from
                };
                let tried = p.trying();
                p.sent(piece, blocked, way.takes(), now);
                if p.trying() && !tried {
                    way.look_again();
                } else if way.queues() {
                    p.queues(way.takes());
                }
                // Reading and sealing the next one.
                now += Duration::from_micros(50);
            }
            Sent {
                longest,
                bytes,
                speed: p.speed(),
            }
        }
    }

    #[test]
    fn the_queue_stays_short_from_the_first_piece_on() {
        for link in [12.5, 20.0, 37.5, 110.0] {
            let s = Link::new(link, 1).send(10.0);
            // What is let on it past what it holds, and a piece.
            let most = 0.0035 + 2.0 * PIECE_STEP as f64 / (link * MB);
            assert!(
                s.longest <= most,
                "{link} MB/s: {} s, not {most}",
                s.longest
            );
            // Without going slower for it than the pace.
            let speed = s.bytes as f64 / 10.0 / MB;
            assert!(speed > 0.93 * link, "{link} MB/s: {speed}");
            let found = s.speed.unwrap() / MB;
            assert!((found - link).abs() < 0.05 * link, "{link} MB/s: {found}");
        }
    }

    #[test]
    fn less_goes_on_a_near_way_where_waits_end_on_time() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, t1) = run(&mut p, t, 2.0, 100.0 * MB, false);
        p.wait(true, t1);
        // What is let on it past what it holds, and the length of a piece.
        let on = |trip_us: u64, on_time: bool, mb: f64| {
            let mut way = Way::new();
            way.trip = Duration::from_micros(trip_us);
            (way.best, way.known, way.on_time) = (mb * MB, true, on_time);
            let ahead = way.past() - way.best * SLACK.as_secs_f64();
            (ahead.round(), p.piece(&way))
        };
        assert_eq!(on(300, true, 100.0), (30_000.0, 5 * PIECE_STEP));
        // A long way, or a system whose timer is coarse: as much as before.
        for far in [on(20_000, true, 100.0), on(300, false, 100.0)] {
            assert_eq!(far, (AHEAD, 11 * PIECE_STEP));
        }
        // A fast link takes as much as before.
        assert_eq!(on(300, true, 290.0).0, AHEAD);
    }

    #[test]
    fn a_long_way_is_found_to_take_all_it_does() {
        for (trip, start) in [(30, 1.0), (100, 3.5)] {
            let link = 12.0;
            let s = Link::new(link, trip).send(20.0);
            let found = s.speed.unwrap() / MB;
            assert!((found - link).abs() < 0.1 * link, "{trip} ms: {found}");
            let speed = s.bytes as f64 / 20.0 / MB;
            let least = 0.9 * link * (20.0 - start) / 20.0 * SHARE;
            assert!(speed > least, "{trip} ms: {speed}, not {least}");
            // What starts it, the slack, and what it is tried higher with.
            let past = AHEAD / (link * MB) + (SLACK + MORE).as_secs_f64();
            assert!(s.longest < 1.1 * past, "{trip} ms: {} s", s.longest);
        }
    }

    #[test]
    fn waits_that_end_late_do_not_slow_a_paced_copy() {
        for (tick, slack) in [(1, SLACK), (2, Duration::from_millis(1))] {
            let link = Link {
                tick: Duration::from_millis(tick),
                slack,
                ..Link::new(60.0, 1)
            };
            let speed = link.send(10.0).bytes as f64 / 10.0 / MB;
            assert!(speed > 0.85 * 60.0, "{tick} ms: {speed}");
        }
    }

    /// `run`, with every `n`th window of the link at a share `busy` of it: a
    /// computer busy with something else.
    fn run_busy(p: &mut Pacer, mut t: Instant, windows: usize, link: f64, n: usize) -> Instant {
        for i in 1..=windows {
            let slow = if i % n == 0 { 0.6 } else { 1.0 };
            t = run(p, t, WINDOW.as_secs_f64(), slow * link, true).1;
        }
        t
    }

    #[test]
    fn a_window_a_computer_was_busy_in_is_not_taken_for_the_speed() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        run_busy(&mut p, t, 7, 100.0 * MB, 4);
        let s = p.speed().unwrap();
        assert!(s > 95.0 * MB, "{s}");
    }

    #[test]
    fn a_queue_on_the_way_ends_a_try_that_got_no_more_through() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, mut now) = run(&mut p, t, 1.5, 100.0 * MB, true);
        while !p.trying() {
            now = run(&mut p, now, 0.05, 100.0 * MB, true).1;
        }
        let tried = p.speed();
        p.queues(150.0 * MB);
        assert_eq!(p.speed(), tried, "more got through");
        p.queues(100.0 * MB);
        assert!(!p.trying());
        assert!((p.speed().unwrap() - 100.0 * MB).abs() < 2.0 * MB);
    }

    #[test]
    fn a_link_taken_by_something_else_for_a_moment_is_used_again_soon() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, t1) = run(&mut p, t, 1.5, 100.0 * MB, true);
        let (_, t2) = run(&mut p, t1, 0.6, 60.0 * MB, true);
        assert!(p.speed().unwrap() < 65.0 * MB);
        run(&mut p, t2, 1.4, 100.0 * MB, true);
        let s = p.speed().unwrap();
        assert!(s > 95.0 * MB, "{s}");
    }

    #[test]
    fn a_speed_found_too_low_is_made_up_for_soon() {
        // The link takes 80 MB/s while the speed is found, 110 after.
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let (_, t1) = run(&mut p, t, 1.5, 80.0 * MB, true);
        assert!(p.speed().unwrap() < 81.0 * MB);
        run(&mut p, t1, 3.0, 110.0 * MB, true);
        let s = p.speed().unwrap();
        assert!((s - 110.0 * MB).abs() < 6.0 * MB, "{s}");
    }

    #[test]
    fn a_way_the_system_tells_nothing_of_is_not_growing() {
        // Its speed is then found by what is held up alone.
        let mut way = Way::new();
        way.sent(1 << 20);
        assert!(!way.growing());
    }

    #[test]
    fn only_a_paced_piece_is_short() {
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let way = Way::new();
        assert_eq!(p.piece(&way), FILE_CHUNK_MAX);
        let (_, t1) = run(&mut p, t, 2.0, 20.0 * MB, false);
        assert_eq!(p.piece(&way), FILE_CHUNK_MAX);
        p.wait(true, t1);
        assert_eq!(p.piece(&way), 2 * PIECE_STEP);
    }

    #[test]
    fn a_source_slower_than_the_link_tells_no_speed() {
        // Nothing held up: the disk is slower than the link.
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let mut now = t;
        for _ in 0..100 {
            now += Duration::from_millis(10);
            p.sent(64 * 1024, Duration::from_micros(50), 0.0, now);
        }
        assert_eq!(p.speed(), None);
        assert_eq!(p.wait(true, now), None);
    }
}
