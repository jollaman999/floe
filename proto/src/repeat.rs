//! Lines of the log that would come again and again, as while a server is
//! off or no monitor is on: each is said once, then now and then with how
//! often it came.

use std::time::{Duration, Instant};

/// How long until a line that keeps coming is said again.
const AGAIN: Duration = Duration::from_secs(60 * 60);

/// Whether a line that may come again is to be said.
#[derive(Debug, Default)]
pub struct Repeats {
    /// The line said last, and when.
    said: Option<(String, Instant)>,
    /// How often it came since it first did.
    times: u64,
}

impl Repeats {
    pub const fn new() -> Repeats {
        Repeats {
            said: None,
            times: 0,
        }
    }

    /// What to say of `line`, which came at `now`: itself when it is not the
    /// one before it, else nothing, or once [`AGAIN`] passed how often it
    /// came.
    pub fn say(&mut self, line: &str, now: Instant) -> Option<String> {
        match &mut self.said {
            Some((said, at)) if said == line => {
                self.times += 1;
                if now.saturating_duration_since(*at) < AGAIN {
                    return None;
                }
                *at = now;
                Some(format!("{line} ({} times so far)", self.times))
            }
            _ => {
                self.said = Some((line.to_string(), now));
                self.times = 1;
                Some(line.to_string())
            }
        }
    }

    /// It went well meanwhile: the same line is said when it comes again.
    pub fn over(&mut self) {
        self.said = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_said_once_then_hourly_with_how_often_it_came() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut r = Repeats::new();
        assert_eq!(r.say("refused", at(0)).as_deref(), Some("refused"));
        // Every 2 s for an hour, as a client whose server is off.
        for i in 1..1800 {
            assert_eq!(r.say("refused", at(2 * i)), None, "{i}");
        }
        assert_eq!(
            r.say("refused", at(3600)).as_deref(),
            Some("refused (1801 times so far)")
        );
        assert_eq!(r.say("refused", at(3602)), None);
        // Another one is said at once, and so is the first after it.
        assert_eq!(r.say("timed out", at(3604)).as_deref(), Some("timed out"));
        assert_eq!(r.say("timed out", at(3606)), None);
        assert_eq!(r.say("refused", at(3608)).as_deref(), Some("refused"));
        assert_eq!(r.say("refused", at(3610)), None);
        // And the same one once it went well in between.
        r.over();
        assert_eq!(r.say("refused", at(3612)).as_deref(), Some("refused"));
        assert_eq!(r.say("refused", at(3614)), None);
    }
}
