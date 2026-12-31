//! How old a copy was as the connection came up, for the later one of two
//! made on both sides while there was none to win. The clocks of two
//! computers differ, so each side counts from the connection on its own; what
//! goes over is only how long before it the copy was made. The time either
//! computer slept counts ([`Moment`]): that is when most connections go.
//!
//! Both sides tell which is the later from the same two ages, to the
//! millisecond ([`clients_is_later`]), so just one of the two goes over the
//! other, however far apart they took the connection to have come up.
//!
//! It goes in the offer, as one more format of a type of its own: no desktop
//! gets it, as only the types this crate knows are put, by a Floe up to 0.4.4
//! too, which has it for one of no use.

use std::time::Duration;

use crate::{Formats, offer_len};

/// Of what the server offers a client that connects.
pub const OF_SERVER: &str = "application/x-floe-age";
/// Of what a client offers of the time before it connected. Another type, as
/// a server up to 0.4.4 passes it on to the other clients as it is.
pub const OF_CLIENT: &str = "application/x-floe-client-age";

/// A moment, in milliseconds on a clock that goes on while the computer
/// sleeps. That of [`std::time::Instant`] stands still then on Linux and
/// macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Moment(i64);

impl Moment {
    pub fn now() -> Moment {
        Moment(i64::try_from(since_boot().as_millis()).unwrap_or(i64::MAX))
    }

    /// The moment `age` before this one, before the computer started too.
    pub fn before(self, age: Duration) -> Moment {
        Moment(self.0.saturating_sub_unsigned(ms(age)))
    }

    /// The moment `later` after this one.
    pub fn after(self, later: Duration) -> Moment {
        Moment(self.0.saturating_add_unsigned(ms(later)))
    }

    /// How old what was made at this moment was at `met`: nothing, if it was
    /// made after.
    pub fn age_at(self, met: Moment) -> Duration {
        let ms = met.0.saturating_sub(self.0);
        Duration::from_millis(u64::try_from(ms).unwrap_or(0))
    }
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(target_os = "linux")]
fn since_boot() -> Duration {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Boottime);
    Duration::try_from(t).unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn since_boot() -> Duration {
    unsafe extern "C" {
        fn clock_gettime_nsec_np(clock: u32) -> u64;
    }
    /// `mach_continuous_time`, in nanoseconds.
    const CLOCK_MONOTONIC_RAW: u32 = 4;
    // SAFETY: a plain call.
    Duration::from_nanos(unsafe { clock_gettime_nsec_np(CLOCK_MONOTONIC_RAW) })
}

/// Since the first call, by `QueryPerformanceCounter`, which counts the time
/// in standby and hibernation too.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn since_boot() -> Duration {
    static FIRST: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    FIRST.get_or_init(std::time::Instant::now).elapsed()
}

/// Whether the client's copy, `client` old as the connection came up, is
/// later than the server's, `server` old: of two as old the server's wins.
pub fn clients_is_later(client: Duration, server: Duration) -> bool {
    ms(client) < ms(server)
}

/// Adds to `formats` that they are `age` old, as `mime`, if there is room.
pub fn add(formats: &mut Formats, mime: &str, age: Duration) {
    formats.push((mime.to_owned(), ms(age).to_le_bytes().to_vec()));
    if offer_len(formats) > proto::MAX_FRAME_LEN {
        formats.pop();
    }
}

/// Takes what [`add`] added as `mime` out of `formats`, if it is there.
pub fn take(formats: &mut Formats, mime: &str) -> Option<Duration> {
    let mut age = None;
    formats.retain(|(m, d)| {
        if m != mime {
            return true;
        }
        age = d.as_slice().try_into().ok().map(u64::from_le_bytes);
        false
    });
    age.map(Duration::from_millis)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MIME_TEXT, fingerprint, usable};

    #[test]
    fn a_moment_is_told_from_before_the_start_too_and_ages_are_whole() {
        let ms = Duration::from_millis;
        let now = Moment::now();
        let long = ms(1 << 50);
        assert_eq!(now.before(long).age_at(now), long);
        assert_eq!(now.after(ms(1)).age_at(now), ms(0));
        assert!(now.before(Duration::MAX) < now.before(long));
        std::thread::sleep(ms(20));
        let slept = now.age_at(Moment::now());
        assert!(
            slept >= ms(19) && slept < Duration::from_secs(5),
            "{slept:?}"
        );
        // As old on the wire.
        let part = Duration::from_micros(900);
        assert!(!clients_is_later(ms(1), ms(1) + part));
        assert!(clients_is_later(ms(0) + part, ms(1)));
    }

    /// The clock of the time since boot, not the one [`std::time::Instant`]
    /// reads.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_moment_counts_the_time_the_computer_slept() {
        let up = std::fs::read_to_string("/proc/uptime").unwrap();
        let up: f64 = up.split(' ').next().unwrap().parse().unwrap();
        let since = since_boot().as_secs_f64() - up;
        assert!((-0.1..10.0).contains(&since), "{since}");
    }

    #[test]
    fn an_age_goes_along_and_changes_nothing_else() {
        let text = |n: usize| vec![(MIME_TEXT.to_owned(), vec![b'a'; n])];
        let age = Duration::from_millis(1234);
        let mut f = text(3);
        add(&mut f, OF_SERVER, age);
        assert_eq!(fingerprint(&f), fingerprint(&text(3)));
        assert_eq!(usable(f.clone()), Ok(text(3)), "what goes on a desktop");
        assert_eq!(take(&mut f, OF_CLIENT), None);
        assert_eq!(take(&mut f, OF_SERVER), Some(age));
        assert_eq!(f, text(3));
        assert_eq!(take(&mut f, OF_SERVER), None);

        // No sound one.
        f.push((OF_SERVER.to_owned(), vec![1, 2]));
        assert_eq!(take(&mut f, OF_SERVER), None);
        assert_eq!(f, text(3));

        // The copy goes, whatever its size.
        let full = proto::MAX_FRAME_LEN - offer_len(&text(0));
        let mut f = text(full);
        add(&mut f, OF_SERVER, age);
        assert_eq!(f.len(), 1);
    }
}
