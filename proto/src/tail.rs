//! A ping behind the last message before a pause on the control channel.
//!
//! TCP finds a lost segment by what comes after it. With nothing after it,
//! as after a click or a key while the user pauses, only its timer does, a
//! fifth of a second later. A ping a millisecond behind such a message has
//! it sent again within about a round trip. Until then whatever else goes
//! out does the same, so a run of messages gets one ping, not one each.

use std::time::{Duration, Instant};

use crate::msg::Msg;

/// What such a ping says. The pings a side measures by count from 1 or from
/// the time since the start, so a `Pong` with this answers none of them.
pub const TAIL_PING: u64 = 0;

/// How long after the message it goes.
pub const TAIL_AFTER: Duration = Duration::from_millis(1);

/// How far apart two of them are at least: messages that keep coming (a
/// wheel turning) are followed by the next one soon enough.
pub const TAIL_EVERY: Duration = Duration::from_millis(10);

/// When the next such ping is due on one connection.
#[derive(Debug, Default)]
pub struct Tail {
    due: Option<Instant>,
    last: Option<Instant>,
}

impl Tail {
    /// `msg` was written at `now`.
    pub fn wrote(&mut self, msg: &Msg, now: Instant) {
        self.due = is_urgent(msg).then(|| {
            let soon = now + TAIL_AFTER;
            self.last.map_or(soon, |at| soon.max(at + TAIL_EVERY))
        });
    }

    /// When the ping goes, unless something is written before.
    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    /// The ping to write now, if one is due at `now`.
    pub fn take(&mut self, now: Instant) -> Option<Msg> {
        if self.due.is_none_or(|at| now < at) {
            return None;
        }
        self.due = None;
        self.last = Some(now);
        Some(Msg::Ping { t_us: TAIL_PING })
    }
}

/// Whether the user would notice `msg` come a fifth of a second late. Pings
/// and what the clipboard goes in have more behind them, or time.
fn is_urgent(msg: &Msg) -> bool {
    !matches!(
        msg,
        Msg::Ping { .. }
            | Msg::Pong { .. }
            | Msg::ClipOffer { .. }
            | Msg::ClipPart { .. }
            | Msg::ClipAck { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: Msg = Msg::Key {
        code: 30,
        down: true,
    };

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn a_ping_follows_the_last_message_before_a_pause() {
        let t0 = Instant::now();
        let mut tail = Tail::default();
        assert_eq!((tail.due(), tail.take(t0)), (None, None));
        tail.wrote(&KEY, t0);
        assert_eq!(tail.due(), Some(t0 + TAIL_AFTER));
        assert_eq!(tail.take(t0 + TAIL_AFTER / 2), None);
        let ping = tail.take(t0 + TAIL_AFTER).unwrap();
        assert_eq!(ping, Msg::Ping { t_us: TAIL_PING });
        // Once, and none behind itself.
        tail.wrote(&ping, t0 + TAIL_AFTER);
        assert_eq!((tail.due(), tail.take(t0 + ms(500))), (None, None));
    }

    #[test]
    fn what_goes_out_meanwhile_takes_its_place() {
        let t0 = Instant::now();
        let mut tail = Tail::default();
        tail.wrote(&KEY, t0);
        tail.wrote(&Msg::Leave, t0 + ms(1) / 2);
        assert_eq!(tail.due(), Some(t0 + ms(1) / 2 + TAIL_AFTER));
        tail.wrote(&Msg::Pong { t_us: 5 }, t0 + ms(1));
        assert_eq!(tail.due(), None);
        tail.wrote(&Msg::ClipAck { len: 1 }, t0 + ms(1));
        assert_eq!(tail.due(), None);
    }

    #[test]
    fn messages_that_keep_coming_do_not_get_a_ping_each() {
        let t0 = Instant::now();
        let mut tail = Tail::default();
        let mut pings = 0;
        // A wheel that reports every 2 ms for a second, looked at every
        // tenth of a millisecond.
        for i in 0..10_000 {
            let now = t0 + Duration::from_micros(100) * i;
            if i % 20 == 0 {
                tail.wrote(&Msg::Wheel { dx: 0, dy: 15 }, now);
            }
            pings += u32::from(tail.take(now).is_some());
        }
        assert!((50..=100).contains(&pings), "{pings}");
    }
}
