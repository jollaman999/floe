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
//! then the pieces go unpaced.
//!
//! Paced windows tell the speed only when the link carries less than the
//! pace (something else takes part of it): sending is then held up, and
//! the pieces fall short of the pace; two such windows in a row lower the
//! speed to theirs. Right after pacing starts, the pieces may wait for the
//! buffer filled while unpaced; as they go slower than it drains, that
//! holds up one window at most. A source slower than the pace (a disk)
//! falls short too, but holds nothing up.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long the speed of the channel is measured over.
pub const WINDOW: Duration = Duration::from_millis(200);
/// Windows held up in a row, after the first, that the speed is the
/// lowest of.
pub const SETTLE: usize = 5;
/// Share of the speed found that the pieces go at while paced.
pub const SHARE: f64 = 0.75;
/// Most bytes sent at once after a pause while paced.
pub const BURST: f64 = 128.0 * 1024.0;
/// A paced window whose speed is under this share of the pace fell short.
const SHORT: f64 = 0.9;

pub struct Pacer {
    /// Bytes a second the channel carries, when found.
    speed: Option<f64>,
    since: Instant,
    bytes: u64,
    blocked: Duration,
    /// Paced at some time in the window.
    paced_in_window: bool,
    /// Unpaced windows held up in a row.
    run: usize,
    /// The speeds of the last [`SETTLE`] of them, the first not counted.
    recent: VecDeque<f64>,
    /// The speed of the paced window before, when it was held up.
    paced_full: Option<f64>,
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
            blocked: Duration::ZERO,
            paced_in_window: false,
            run: 0,
            recent: VecDeque::with_capacity(SETTLE),
            paced_full: None,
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

    /// `n` bytes went out at `at`; the channel took `blocked` to take them.
    pub fn sent(&mut self, n: u64, blocked: Duration, at: Instant) {
        self.bytes += n;
        self.blocked += blocked;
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
        let full = self.blocked.as_secs_f64() >= dt.as_secs_f64() / 2.0 && speed > 0.0;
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
                }
            }
            (true, true) if short => {
                self.run = 0;
                self.recent.clear();
                if let (Some(before), Some(now)) = (self.paced_full, self.speed) {
                    self.speed = Some(now.min(before.max(speed)));
                }
                self.paced_full = Some(speed);
            }
            _ => {
                self.run = 0;
                self.recent.clear();
                self.paced_full = None;
            }
        }
        self.since = at;
        self.bytes = 0;
        self.blocked = Duration::ZERO;
        self.paced_in_window = self.rate().is_some();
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
