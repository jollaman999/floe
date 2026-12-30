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
//! link, or the receiver, takes no more): the lowest of the last [`SETTLE`]
//! in a row, not counting the first. Writes go faster than the link while
//! the socket's buffer grows, mostly at first, so a single window, or the
//! first ones, would take more than the link carries for its speed. Until
//! then the pieces go as fast as the link takes them.
//!
//! Known or not, while the cursor is on the other side a piece also waits
//! for those before it to get through, once there are more of them on their
//! way than keep the link busy ([`Way`]). So the queue stays short also
//! before the speed is found, while it is tried higher and when something
//! else takes part of the link. That wait counts as held up by the channel,
//! so the speed is found the same.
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
//! the pieces have kept up with the pace for a while, the speed is tried
//! [`UP`] times higher; kept up with for [`PROVE`] more windows, it stays
//! and goes up again. A window short of the pace before that takes it back
//! to the speed before (or to that window's, when it was held up and
//! slower). On a link that carries no more, a try fills its queue for about
//! a window, so tries are seldom: after [`CALM`] windows kept up with when
//! the channel was once seen to carry [`BELOW`] times the speed or more
//! (the receiver was faster before), after [`CALM_SLOW`] otherwise; twice as
//! many after each try that failed, up to [`CALM_MAX`].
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

use proto::sock::Backlog;

use super::lock;

/// How long the speed of the channel is measured over.
pub const WINDOW: Duration = Duration::from_millis(200);
/// Windows held up in a row, after the first, that the speed is the
/// lowest of.
pub const SETTLE: usize = 5;
/// Share of the speed found that the pieces go at while paced.
pub const SHARE: f64 = 0.75;
/// Most bytes sent at once after a pause while paced.
pub const BURST: f64 = 128.0 * 1024.0;
/// Bytes on their way that no piece waits for, whatever the way holds.
pub const AHEAD: f64 = 64.0 * 1024.0;
/// How much longer than its round trip a way is kept busy for: a piece that
/// waits sees late that those before it got through.
const SLACK: Duration = Duration::from_millis(1);
/// How long what a way takes is measured over, or its round trip when that
/// is longer.
const SAMPLE: Duration = Duration::from_millis(50);
/// Share of the most a way took that is left after each [`SAMPLE`] in which
/// it took less.
const KEEP: f64 = 0.95;
/// How often a piece that waits for those before it looks again.
pub const LOOK: Duration = Duration::from_micros(500);
/// A paced window whose speed is under this share of the pace fell short.
const SHORT: f64 = 0.9;
/// Paced windows kept up with in a row before the speed is tried higher,
/// when the channel was seen to carry [`BELOW`] times the speed or more.
pub const CALM: usize = 25;
/// Paced windows kept up with in a row before the speed is tried higher
/// otherwise.
pub const CALM_SLOW: usize = 150;
/// The most paced windows kept up with in a row before a try, after tries
/// that failed.
pub const CALM_MAX: usize = 1500;
/// How many times the speed the channel was seen to carry is for the speed
/// to be tried soon.
pub const BELOW: f64 = 4.0;
/// How many times higher a try takes the speed.
pub const UP: f64 = 2.0;
/// Windows kept up with after a try that keep the speed tried.
pub const PROVE: usize = 2;
/// Share of the pace told last it moves by before it is told again.
const TELL: f64 = 0.3;

/// The way of a channel to its peer, as the system counts what is on it: on
/// a link that carries `best` bytes a second, no more than that times the
/// round trip fits on the way itself, and the rest queues.
pub struct Way {
    /// The shortest round trip.
    trip: Duration,
    /// The most the peer acknowledged lately, bytes a second.
    best: f64,
    sent: u64,
    /// Since when it is measured, and the bytes acknowledged by then.
    since: Option<(Instant, u64)>,
}

impl Way {
    pub fn new() -> Way {
        Way {
            trip: Duration::MAX,
            best: 0.0,
            sent: 0,
            since: None,
        }
    }

    /// `n` bytes more were written.
    pub fn sent(&mut self, n: u64) {
        self.sent += n;
    }

    /// Whether `b`, on its way at `at`, is more than keeps the link busy, so
    /// that a paced piece waits.
    pub fn full(&mut self, b: &Backlog, at: Instant) -> bool {
        self.trip = self.trip.min(b.min_rtt);
        let through = self.sent.saturating_sub(b.bytes);
        let (since, before) = *self.since.get_or_insert((at, through));
        let dt = at.saturating_duration_since(since);
        if dt >= SAMPLE.max(self.trip) {
            let speed = through.saturating_sub(before) as f64 / dt.as_secs_f64();
            self.best = speed.max(self.best * KEEP);
            self.since = Some((at, through));
        }
        let holds = self.best * (self.trip.as_secs_f64() + SLACK.as_secs_f64());
        b.bytes as f64 > AHEAD + holds
    }
}

pub struct Pacer {
    /// Bytes a second the channel carries, when found.
    speed: Option<f64>,
    since: Instant,
    bytes: u64,
    /// How long each channel that sent in the window was held up, by the
    /// number it sends with.
    blocked: Vec<(usize, Duration)>,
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
    /// The highest speed of a window, the first not counted.
    peak: f64,
    /// Windows ended.
    windows: u64,
    /// Paced windows in a row that kept up with the pace.
    calm: usize,
    /// Tries that failed since the speed was found.
    failed: u32,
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
            peak: 0.0,
            windows: 0,
            calm: 0,
            failed: 0,
            trying: None,
            credit: 0.0,
            at,
            paced: false,
        }
    }

    /// The speed the channel was found to carry, bytes a second.
    pub fn speed(&self) -> Option<f64> {
        self.speed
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
        let dt = at.saturating_duration_since(self.at).as_secs_f64();
        self.at = at;
        self.credit = (self.credit + dt * rate).min(BURST);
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

    /// `n` bytes went out at `at`; the channel took `blocked` to take them.
    pub fn sent(&mut self, n: u64, blocked: Duration, at: Instant) {
        self.sent_by(0, n, blocked, at);
    }

    /// As [`Pacer::sent`], by the channel numbered `part` among those that
    /// share the pacer.
    fn sent_by(&mut self, part: usize, n: u64, blocked: Duration, at: Instant) {
        self.bytes += n;
        match self.blocked.iter_mut().find(|(p, _)| *p == part) {
            Some((_, b)) => *b += blocked,
            None => self.blocked.push((part, blocked)),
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
        self.windows += 1;
        if self.windows > 1 {
            self.peak = self.peak.max(speed);
        }
        let blocked = self.blocked.iter().map(|(_, b)| *b).min();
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
                    self.speed = self.recent.iter().copied().reduce(f64::min);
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
                    None => self.speed.is_some_and(|now| {
                        let calm = if now * BELOW <= self.peak {
                            CALM
                        } else {
                            CALM_SLOW
                        };
                        self.calm >= (calm << self.failed.min(10)).min(CALM_MAX)
                    }),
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
                self.speed = Some(if full { before.min(speed) } else { before });
                self.failed += 1;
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
    pub fn sent(&self, part: usize, n: u64, blocked: Duration, at: Instant) {
        lock(&self.pacer).sent_by(part, n, blocked, at);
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
            p.sent(piece, took, now);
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
        let (sent, t2) = run(&mut p, t1, 2.0, 100.0 * MB, true);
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
        p.sent(8 << 20, Duration::from_millis(150), t + WINDOW);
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
            p.sent(64 * 1024, Duration::from_micros(10), now);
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
            p.sent(piece, took, now);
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
                own[i].sent(piece, took, now);
                if let Some(l) = shared {
                    l.sent(parts[i], piece, took, now);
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
        // too; then both send, paced: each one's own pace is three
        // quarters of the link, together they would fill it.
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
                p.sent(piece, took, now);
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
        // link takes it all at once: a try to 150 falls short, holding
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
                p.sent(64 * 1024, Duration::from_micros(10), now);
            }
            if p.speed() > before {
                tries += 1;
            }
        }
        assert!((1..=5).contains(&tries), "{tries}");
        assert_eq!(p.speed(), Some(100.0 * MB));
    }

    /// Sends 64 KiB pieces for `secs` as `send_all` does, paced from the
    /// start, over a link of `link` bytes a second behind a queue as long as
    /// it gets, `trip` there and back; the socket takes all it is given up
    /// to 4 MB. Returns the longest the queue was, in seconds, and the bytes
    /// sent.
    fn queued(link: f64, trip: Duration, secs: f64) -> (f64, u64) {
        let piece = 64 * 1024u64;
        let t = Instant::now();
        let (mut p, mut way) = (Pacer::new(t), Way::new());
        // When each piece on its way is acknowledged.
        let mut out: VecDeque<Instant> = VecDeque::new();
        let (mut now, mut free, mut longest, mut sent) = (t, t, 0.0f64, 0);
        while now < t + Duration::from_secs_f64(secs) {
            if let Some(w) = p.wait(true, now) {
                now += w;
                continue;
            }
            let from = now;
            loop {
                while out.front().is_some_and(|&a| a <= now) {
                    out.pop_front();
                }
                let b = Backlog {
                    bytes: out.len() as u64 * piece,
                    min_rtt: trip,
                };
                if !way.full(&b, now) && b.bytes < 4 << 20 {
                    break;
                }
                now += LOOK;
            }
            free = free.max(now) + Duration::from_secs_f64(piece as f64 / link);
            out.push_back(free + trip);
            longest = longest.max((free - now).as_secs_f64());
            sent += piece;
            way.sent(piece);
            p.sent(piece, now - from, now);
            // Reading and sealing the next one.
            now += Duration::from_micros(50);
        }
        (longest, sent)
    }

    #[test]
    fn the_queue_stays_short_before_the_speed_is_found() {
        let ms = Duration::from_millis;
        for (link, trip) in [(20.0, ms(1)), (110.0, ms(1)), (12.0, ms(30))] {
            let (longest, sent) = queued(link * MB, trip, 1.2);
            // What may be ahead, the piece itself and a piece less than
            // counted, and the slack.
            let most = (AHEAD + 2.0 * 65536.0) / (link * MB) + 2.0 * SLACK.as_secs_f64();
            assert!(longest <= most, "{link} MB/s: {longest} s, not {most}");
            // Without going much slower for it.
            let speed = sent as f64 / 1.2 / MB;
            assert!(speed > 0.85 * link, "{link} MB/s: {speed}");
        }
    }

    #[test]
    fn the_speed_is_found_with_the_queue_kept_short() {
        let (longest, sent) = queued(20.0 * MB, Duration::from_millis(1), 10.0);
        assert!(longest < 0.015, "{longest}");
        let speed = sent as f64 / 10.0;
        assert!(speed > 0.7 * 20.0 * MB, "{speed}");
        assert!(speed < 0.85 * 20.0 * MB, "{speed}");
    }

    #[test]
    fn a_source_slower_than_the_link_tells_no_speed() {
        // Nothing held up: the disk is slower than the link.
        let t = Instant::now();
        let mut p = Pacer::new(t);
        let mut now = t;
        for _ in 0..100 {
            now += Duration::from_millis(10);
            p.sent(64 * 1024, Duration::from_micros(50), now);
        }
        assert_eq!(p.speed(), None);
        assert_eq!(p.wait(true, now), None);
    }
}
