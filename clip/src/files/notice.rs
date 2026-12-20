//! What the user is told about file copies: a copy that was not sent, one
//! coming in and how far it is, one received, one that failed, a drag called
//! off. The copy code says what happened as a [`Notice`]; a [`Reporter`] (the
//! program's desktop notifications) turns it into something to show.
//!
//! The reporter is process-wide ([`report_to`]), so the server and the client
//! need not pass it through every layer between their settings and the file
//! channel; a [`super::Files`] can be given one of its own instead (tests).

use std::fmt;
use std::sync::{Arc, Mutex};

use super::list::OFFER_MAX;
use super::{MAX_ENTRIES, lock};

/// Why a copy was not sent or not received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// More than [`MAX_ENTRIES`] files and folders in one copy.
    TooMany,
    /// Names past [`OFFER_MAX`] bytes in all in one copy.
    ListTooLarge,
    /// The volume the copy would land on lacks room: `needs` bytes (the copy,
    /// or what is left of it, and a margin), `free` there.
    NoSpace { needs: u64, free: u64 },
    /// Larger than the receiver's `max_copy_size`.
    OverLimit { size: u64, limit: u64 },
    /// No file channel to the peer.
    NoChannel,
    /// The receiver has no clipboard to put a copy for the clipboard on.
    NoClipboard,
    /// The SHA-256 of what came in does not match the sender's.
    Checksum,
    /// The file channel closed or failed.
    ConnectionLost,
    /// This program was ended by the user's word while the copy went.
    Quit,
    /// A drop waiting for its files heard nothing of them for `secs`.
    Timeout { secs: u64 },
    /// Called off: a newer clipboard change, or the peer.
    CalledOff,
    /// Anything else, as logged (English).
    Other(String),
}

/// Text the copy code passes in [`super::Finished`] and the log, read back
/// by [`Reason::of`].
pub(crate) const WHY_CLOSED: &str = "the file channel closed";
pub(crate) const WHY_QUIT: &str = "Floe was quit here";
pub(crate) const WHY_CHANNEL_FAILED: &str = "file channel failed";
pub(crate) const WHY_CALLED_OFF: &str = "called off";
pub(crate) const WHY_PEER_CALLED_OFF: &str = "called off by the peer";
pub(crate) const WHY_REPLACED: &str = "replaced by a newer copy";
pub(crate) const WHY_SHA: &str = "SHA-256 does not match";
pub(crate) const WHY_REFUSED: &str = "refused or stopped by the receiver";

impl Reason {
    /// The reason behind the `why` of a [`super::Finished`] failure.
    pub fn of(why: &str) -> Reason {
        match why {
            WHY_CLOSED => Reason::ConnectionLost,
            WHY_QUIT => Reason::Quit,
            WHY_CALLED_OFF | WHY_PEER_CALLED_OFF | WHY_REPLACED => Reason::CalledOff,
            WHY_SHA => Reason::Checksum,
            w if w.starts_with(WHY_CHANNEL_FAILED) => Reason::ConnectionLost,
            w => Reason::Other(w.to_owned()),
        }
    }
}

/// English, for the log and [`super::Finished`].
impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::TooMany => write!(f, "more than {MAX_ENTRIES} entries"),
            Reason::ListTooLarge => write!(
                f,
                "names of more than {} in all",
                size_text(OFFER_MAX as u64)
            ),
            Reason::NoSpace { needs, free } => write!(
                f,
                "not enough disk space: needs {}, {} free",
                size_text(*needs),
                size_text(*free)
            ),
            Reason::OverLimit { size, limit } => write!(
                f,
                "{} is over the max_copy_size of {}",
                size_text(*size),
                size_text(*limit)
            ),
            Reason::NoChannel => f.write_str("no file channel to the peer"),
            Reason::NoClipboard => f.write_str("no clipboard here to put them on"),
            Reason::Checksum => f.write_str(WHY_SHA),
            Reason::ConnectionLost => f.write_str(WHY_CLOSED),
            Reason::Quit => f.write_str(WHY_QUIT),
            Reason::Timeout { secs } => write!(f, "no part of the files came for {secs} s"),
            Reason::CalledOff => f.write_str(WHY_CALLED_OFF),
            Reason::Other(s) => f.write_str(s),
        }
    }
}

/// Something about a copy the user may want to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Files copied here were not sent, or not all of them.
    NotSent { why: Reason },
    /// Copy `id` of `items` top-level items, `total` bytes, is coming in;
    /// `got` bytes are in. Sent when it starts (`got` 0) and then about once
    /// a second.
    Receiving {
        id: u64,
        items: usize,
        got: u64,
        total: u64,
    },
    /// Copy `id` came in whole and checked. `dropped`: a drag took it, so it
    /// is not on the clipboard. `pasted`: on the clipboard since it began,
    /// a paste read it while it came (and has it now).
    Received {
        id: u64,
        items: usize,
        total: u64,
        dropped: bool,
        pasted: bool,
    },
    /// Copy `id` did not come in; what was written of it is removed.
    NotReceived { id: u64, why: Reason },
    /// The drag of copy `id` onto this screen was called off.
    DragCalledOff { id: u64, why: Reason },
    /// Items of a copy go by another name than they have, to fit the
    /// system that has them (`renamed`), or were left out of it for a name
    /// no copy can carry (`left_out`).
    Renamed { renamed: usize, left_out: usize },
}

/// Shows notices; runs on the copy's threads, so it must return at once.
pub type Reporter = Arc<dyn Fn(&Notice) + Send + Sync>;

static REPORTER: Mutex<Option<Reporter>> = Mutex::new(None);

/// Sends every notice of this process to `reporter` from now on; `None`
/// drops them.
pub fn report_to(reporter: Option<Reporter>) {
    *lock(&REPORTER) = reporter;
}

/// Hands `notice` to the reporter of the process, if any.
pub fn report(notice: &Notice) {
    let r = lock(&REPORTER).clone();
    if let Some(r) = r {
        r(notice);
    }
}

/// "5 B", "12.0 KiB", "340.5 MiB", "4.2 GiB": binary units, one decimal.
pub fn size_text(n: u64) -> String {
    const UNITS: [&str; 6] = ["KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// How far `got` of `total` is, 0 to 100; an empty copy is done.
pub fn percent(got: u64, total: u64) -> u8 {
    if total == 0 {
        return 100;
    }
    (u128::from(got.min(total)) * 100 / u128::from(total)) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_percents_read_well_past_4_gib() {
        assert_eq!(size_text(5), "5 B");
        assert_eq!(size_text(1536), "1.5 KiB");
        assert_eq!(size_text(5 << 30), "5.0 GiB");
        assert_eq!(size_text(u64::MAX), "16.0 EiB");
        assert_eq!(percent(0, 0), 100);
        assert_eq!(percent(1, 3), 33);
        assert_eq!(percent(u64::MAX / 2, u64::MAX), 49);
        assert_eq!(percent(u64::MAX, u64::MAX), 100);
        assert_eq!(percent(9 << 30, 10 << 30), 90);
    }

    #[test]
    fn reasons_read_back_from_what_the_copy_code_logs() {
        for r in [
            Reason::ConnectionLost,
            Reason::Quit,
            Reason::CalledOff,
            Reason::Checksum,
        ] {
            assert_eq!(Reason::of(&r.to_string()), r);
        }
        assert_eq!(
            Reason::of("file channel failed: broken pipe"),
            Reason::ConnectionLost
        );
        assert_eq!(Reason::of(WHY_REPLACED), Reason::CalledOff);
        assert_eq!(
            Reason::of("writing a.txt: no room"),
            Reason::Other("writing a.txt: no room".into())
        );
        assert_eq!(
            Reason::NoSpace {
                needs: 6 << 30,
                free: 2 << 30
            }
            .to_string(),
            "not enough disk space: needs 6.0 GiB, 2.0 GiB free"
        );
    }
}
