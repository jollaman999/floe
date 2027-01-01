//! What a running server or client shows outside: the link state, who is on the
//! other end, the current motion rate, a permission it waits for, whether
//! the input it injects is dropped, and a quit request. The server or client writes it, the tray reads it; both hold an
//! `Arc<Status>`.
//!
//! The rate is motions per second while the cursor moves: the server counts
//! the motion datagrams it sends, the client the absolute moves it injects.
//! A pause longer than [`RATE_GAP`] ends a burst, so pauses do not lower the
//! rate, and after [`RATE_IDLE`] without motion the last rate is kept and
//! reported as such.
//!
//! [`verbose`] says whether the once-a-second rate and statistics lines are
//! logged: off unless [`set_verbose`] turned them on or `FLOE_LOG=debug`.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Longest run of motion measured as one; a longer run is measured per window.
pub const RATE_WINDOW: Duration = Duration::from_secs(1);
/// A pause this long ends a burst of motion.
pub const RATE_GAP: Duration = Duration::from_millis(200);
/// The shortest burst whose rate is reported.
pub const RATE_MIN_SPAN: Duration = Duration::from_millis(100);
/// After this long without motion the rate is the last one, not the current.
pub const RATE_IDLE: Duration = Duration::from_secs(1);

/// Where the link to the other side stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkState {
    /// Server: listening, no client connected.
    #[default]
    Waiting,
    /// Client: trying to reach the server.
    Connecting,
    Connected,
    /// Something went wrong; [`Snapshot::error`] says what.
    Error,
}

/// What a [`LinkState::Error`] is, a client's mostly, so the windows and the
/// tray can say it in the user's language; [`Snapshot::error`] says it in
/// English, for the log and the details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Failure {
    /// Anything else: the error text is shown.
    #[default]
    Other,
    /// Nothing takes connections at the server's address and port.
    Refused,
    /// The server did not answer in time.
    TimedOut,
    /// The network has no way to the server.
    Unreachable,
    /// The server closed the connection before it was set up.
    Closed,
    /// The pairing secrets of the two sides differ.
    SecretMismatch,
    /// What answers at the address is not a Floe server.
    NotFloe,
    /// The server proved a key other than the one it was paired with.
    ServerChanged,
    /// macOS: waiting for Accessibility to be allowed (a client).
    NeedsAccess,
    /// macOS: waiting for Accessibility and Input Monitoring to be allowed
    /// (a server).
    NeedsAccessInput,
    /// A server: the system does not let this account receive on the port.
    PortForbidden,
}

/// The English error of a client that cannot connect to `server`, for
/// [`Status::set_failed`]: `why` is what went wrong, as the system said it.
pub fn cannot_connect(server: &str, why: &dyn std::fmt::Display) -> String {
    format!("Cannot connect to {server}: {why}")
}

/// The `why` of a [`cannot_connect`] error about `server`, so a window can
/// say the words before it in its own language.
pub fn cannot_connect_why<'a>(error: &'a str, server: &str) -> Option<&'a str> {
    error
        .strip_prefix("Cannot connect to ")?
        .strip_prefix(server)?
        .strip_prefix(": ")
}

/// How long a peer refused for another protocol version is shown after it
/// last tried: a client tries again every few seconds, so one that stopped
/// trying (updated, or turned off) is soon no longer shown.
pub const MISMATCH_KEEP: Duration = Duration::from_secs(10);

/// A peer whose Floe speaks another protocol version: the handshake with it
/// failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    /// Client: the server address. Server: the client's IP address.
    pub peer: String,
    /// The protocol version it speaks.
    pub theirs: u16,
}

impl Mismatch {
    /// Whether the peer runs a newer Floe than this one.
    pub fn newer(&self) -> bool {
        self.theirs > crate::PROTOCOL_VERSION
    }
}

/// The motion rate as the tray shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rate {
    /// No rate measured yet in this session.
    Unknown,
    /// Motions per second while the cursor moves now.
    Live(u32),
    /// Motions per second the last time the cursor moved.
    Last(u32),
}

/// A copy of the status at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub state: LinkState,
    /// Server: the client's name and address. Client: the server address.
    pub peer: String,
    /// Set in [`LinkState::Error`].
    pub error: String,
    /// What kind of error it is: see [`Status::set_failed`].
    pub failure: Failure,
    pub rate: Rate,
    /// A peer refused for another protocol version, tried within
    /// [`MISMATCH_KEEP`].
    pub mismatch: Option<Mismatch>,
    /// Each connected peer (server: client name, client: server address)
    /// and the Floe version it said it runs.
    pub peer_apps: Vec<(String, String)>,
}

#[derive(Debug, Default)]
struct Link {
    state: LinkState,
    peer: String,
    error: String,
    failure: Failure,
    mismatch: Option<(Mismatch, Instant)>,
    peer_apps: Vec<(String, String)>,
}

/// Shared status of one server or client. See the module documentation.
#[derive(Debug, Default)]
pub struct Status {
    link: Mutex<Link>,
    rate: RateWindow,
    /// See [`Status::set_rate`].
    told_rate: Mutex<Option<Rate>>,
    quit: AtomicBool,
    /// Set by [`Status::wait_for_permission`] while it waits.
    permission: AtomicBool,
    /// See [`Status::set_input_dropped`].
    dropped: AtomicBool,
    /// See [`Status::set_cross_unseen`].
    unseen: AtomicBool,
    /// See [`Status::set_remote_session`].
    remote: AtomicBool,
    /// See [`Status::set_screen`].
    screens: Mutex<Vec<(String, Vec<crate::Monitor>)>>,
}

/// How often [`Status::wait_for_permission`] looks for a quit request.
const QUIT_POLL: Duration = Duration::from_millis(100);

/// 0: not decided yet, 1: quiet, 2: verbose.
static VERBOSE: AtomicU8 = AtomicU8::new(0);

/// Turns the once-a-second rate and statistics log lines on or off.
pub fn set_verbose(on: bool) {
    VERBOSE.store(if on { 2 } else { 1 }, Ordering::Relaxed);
}

/// Whether to log the once-a-second rate and statistics lines.
pub fn verbose() -> bool {
    match VERBOSE.load(Ordering::Relaxed) {
        0 => {
            let on = std::env::var("FLOE_LOG").is_ok_and(|v| v.eq_ignore_ascii_case("debug"));
            set_verbose(on);
            on
        }
        v => v == 2,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Status {
    pub fn new() -> Status {
        Status::default()
    }

    fn set(&self, state: LinkState, peer: Option<&str>, error: &str) {
        self.set_link(state, peer, error, Failure::Other);
    }

    fn set_link(&self, state: LinkState, peer: Option<&str>, error: &str, failure: Failure) {
        self.permission.store(false, Ordering::Release);
        let mut link = lock(&self.link);
        link.state = state;
        if let Some(p) = peer {
            link.peer = p.to_string();
        }
        link.error = error.to_string();
        link.failure = failure;
        if state != LinkState::Connected {
            link.peer_apps.clear();
        }
    }

    /// Server: listening for a client.
    pub fn set_waiting(&self) {
        self.set(LinkState::Waiting, Some(""), "");
    }

    /// Client: trying to reach `server`.
    pub fn set_connecting(&self, server: &str) {
        self.set(LinkState::Connecting, Some(server), "");
    }

    /// Connected to `peer`; the rate starts over.
    pub fn set_connected(&self, peer: &str) {
        self.rate.reset();
        *lock(&self.told_rate) = None;
        self.set(LinkState::Connected, Some(peer), "");
    }

    /// Something went wrong; the peer stays as it was.
    pub fn set_error(&self, error: &str) {
        self.set(LinkState::Error, None, error);
    }

    /// It could not connect (a client) or receive (a server), for the reason
    /// `failure`, which `error` says in full; the peer stays as it was. It
    /// stays so until the next state is set.
    pub fn set_failed(&self, failure: Failure, error: &str) {
        self.set_link(LinkState::Error, None, error, failure);
    }

    /// The Floe version of each connected peer, as `(who, version)`; taken
    /// away as the state leaves [`LinkState::Connected`].
    pub fn set_peer_apps(&self, apps: Vec<(String, String)>) {
        lock(&self.link).peer_apps = apps;
    }

    /// `peer` was refused just now for speaking protocol version `theirs`.
    pub fn set_mismatch(&self, peer: &str, theirs: u16) {
        let m = Mismatch {
            peer: peer.to_string(),
            theirs,
        };
        lock(&self.link).mismatch = Some((m, Instant::now()));
    }

    /// `peer` connected, or failed for another reason: a mismatch shown for
    /// it is over. One of another peer stays.
    pub fn clear_mismatch(&self, peer: &str) {
        let mut link = lock(&self.link);
        if link.mismatch.as_ref().is_some_and(|(m, _)| m.peer == peer) {
            link.mismatch = None;
        }
    }

    /// The peer refused for another protocol version, if one tried within
    /// [`MISMATCH_KEEP`].
    pub fn mismatch(&self) -> Option<Mismatch> {
        lock(&self.link)
            .mismatch
            .as_ref()
            .filter(|(_, at)| at.elapsed() < MISMATCH_KEEP)
            .map(|(m, _)| m.clone())
    }

    /// Whether the last state set says the server's identity changed
    /// ([`Failure::ServerChanged`]).
    pub fn server_changed(&self) -> bool {
        lock(&self.link).failure == Failure::ServerChanged
    }

    /// Server: the client `name` lists `monitors` (its `Hello`). Kept in
    /// place of what a client of that name (ASCII case aside) listed
    /// before, also after it goes, while this status lives: the settings
    /// window draws its screen by them.
    pub fn set_screen(&self, name: &str, monitors: &[crate::Monitor]) {
        let mut s = lock(&self.screens);
        match s.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
            Some(e) => *e = (name.to_string(), monitors.to_vec()),
            None => s.push((name.to_string(), monitors.to_vec())),
        }
    }

    /// Each client's monitors by name, as [`Status::set_screen`] kept them.
    pub fn screens(&self) -> Vec<(String, Vec<crate::Monitor>)> {
        lock(&self.screens).clone()
    }

    /// One motion sent (server) or injected (client) now. Waits for no
    /// other thread: it is called for each motion.
    pub fn count_motion(&self) {
        self.rate.record(Instant::now());
    }

    /// The rate of the motion injected for this client by its input helper,
    /// in place of the one counted here; `None`: the one counted here.
    pub fn set_rate(&self, rate: Option<Rate>) {
        *lock(&self.told_rate) = rate;
    }

    pub fn snapshot(&self) -> Snapshot {
        let counted = self.rate.read(Instant::now());
        let rate = lock(&self.told_rate).unwrap_or(counted);
        let mismatch = self.mismatch();
        let link = lock(&self.link);
        Snapshot {
            state: link.state,
            peer: link.peer.clone(),
            error: link.error.clone(),
            failure: link.failure,
            rate,
            mismatch,
            peer_apps: link.peer_apps.clone(),
        }
    }

    /// Asks the server or client to let go of the input and return.
    pub fn request_quit(&self) {
        self.quit.store(true, Ordering::Release);
    }

    /// Takes back a quit request: the same status runs the next session
    /// (settings applied in place).
    pub fn reset_quit(&self) {
        self.quit.store(false, Ordering::Release);
    }

    pub fn quit_requested(&self) -> bool {
        self.quit.load(Ordering::Acquire)
    }

    /// Waits for a permission the system has to give: `granted(true)` asks
    /// for it once (macOS shows its dialog that leads to the setting), then
    /// `granted(false)` looks again every `every`. Meanwhile the status is an
    /// error saying `missing`, and [`Status::waits_for_permission`] is true
    /// until the next state is set. True once granted, false when a quit was
    /// requested first.
    pub fn wait_for_permission(
        &self,
        failure: Failure,
        missing: &str,
        every: Duration,
        mut granted: impl FnMut(bool) -> bool,
    ) -> bool {
        if granted(true) {
            return true;
        }
        self.set_failed(failure, missing);
        self.permission.store(true, Ordering::Release);
        let mut looked = Instant::now();
        loop {
            if self.quit_requested() {
                return false;
            }
            std::thread::sleep(QUIT_POLL.min(every));
            if looked.elapsed() >= every {
                looked = Instant::now();
                if granted(false) {
                    return true;
                }
            }
        }
    }

    /// Whether [`Status::wait_for_permission`] is waiting.
    pub fn waits_for_permission(&self) -> bool {
        self.permission.load(Ordering::Acquire)
    }

    /// Windows client: whether the cursor is here and the system drops the
    /// input injected here, because a window above the user's integrity
    /// level is in front and the input helper, which could inject
    /// there, is not running.
    pub fn set_input_dropped(&self, on: bool) {
        self.dropped.store(on, Ordering::Release);
    }

    /// See [`Status::set_input_dropped`].
    pub fn input_dropped(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }

    /// Windows server: whether the cursor is held at a border where it
    /// would go over to a client, because the server's mouse hook did not
    /// see it get there. Windows keeps the input of a window above the
    /// server's integrity level from the hook (UIPI) while that window is
    /// in front.
    pub fn set_cross_unseen(&self, on: bool) {
        self.unseen.store(on, Ordering::Release);
    }

    /// See [`Status::set_cross_unseen`].
    pub fn cross_unseen(&self) -> bool {
        self.unseen.load(Ordering::Acquire)
    }

    /// Whether this computer's session is used from another computer (see
    /// [`crate::remote`]), so the server keeps the cursor home or the
    /// client stays off the server until that ends.
    pub fn set_remote_session(&self, on: bool) {
        self.remote.store(on, Ordering::Release);
    }

    /// See [`Status::set_remote_session`].
    pub fn remote_session(&self) -> bool {
        self.remote.load(Ordering::Acquire)
    }
}

/// Measures the motion rate from the times motions happen. Any thread may
/// record and read at once, and none waits for another: the threads that
/// carry the motion run ahead of the one that shows the rate. One that reads
/// between the steps of a record may see the rate measured last, or one off
/// by a motion.
#[derive(Debug)]
pub struct RateWindow {
    /// What the times below count from.
    base: Instant,
    /// First motion of the burst being measured, in nanoseconds after
    /// `base`, plus 1; 0 for none.
    first: AtomicU64,
    /// Latest motion, in or after the burst; as `first`.
    last: AtomicU64,
    /// Motions in the burst being measured, the first one included.
    count: AtomicU64,
    /// Rate of the latest burst or window that was measured; 0 for none.
    measured: AtomicU32,
}

impl Default for RateWindow {
    fn default() -> RateWindow {
        RateWindow {
            base: Instant::now(),
            first: AtomicU64::new(0),
            last: AtomicU64::new(0),
            count: AtomicU64::new(0),
            measured: AtomicU32::new(0),
        }
    }
}

impl RateWindow {
    pub fn record(&self, now: Instant) {
        let now = self.at(now);
        // Not back for a thread held up since it took `now`.
        let last = self.last.fetch_max(now, Ordering::AcqRel);
        let first = self.first.load(Ordering::Acquire);
        let mut count = self.count.load(Ordering::Acquire);
        let mut end = last;
        if first != 0 && now.saturating_sub(last) <= nanos(RATE_GAP) {
            count = self.count.fetch_add(1, Ordering::AcqRel) + 1;
            end = now;
            if now.saturating_sub(first) < nanos(RATE_WINDOW) {
                return;
            }
        }
        // The next burst or window starts here; of two threads that see so,
        // one starts it.
        if self
            .first
            .compare_exchange(first, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_err()
        {
            return;
        }
        self.count.store(1, Ordering::Release);
        if let Some(r) = burst_rate(first, end, count) {
            self.measured.store(r, Ordering::Release);
        }
    }

    pub fn read(&self, now: Instant) -> Rate {
        let mut first = self.first.load(Ordering::Acquire);
        let (last, count, measured) = loop {
            let read = (
                self.last.load(Ordering::Acquire),
                self.count.load(Ordering::Acquire),
                self.measured.load(Ordering::Acquire),
            );
            // All of one burst, unless the next began meanwhile.
            let again = self.first.load(Ordering::Acquire);
            if again == first {
                break read;
            }
            first = again;
        };
        if last == 0 {
            return Rate::Unknown;
        }
        let rate = burst_rate(first, last, count).or((measured != 0).then_some(measured));
        let quiet = self.at(now).saturating_sub(last);
        rate.map_or(Rate::Unknown, |r| {
            if quiet > nanos(RATE_IDLE) {
                Rate::Last(r)
            } else {
                Rate::Live(r)
            }
        })
    }

    /// Starts over, with no rate measured.
    fn reset(&self) {
        self.first.store(0, Ordering::Release);
        self.last.store(0, Ordering::Release);
        self.count.store(0, Ordering::Release);
        self.measured.store(0, Ordering::Release);
    }

    fn at(&self, t: Instant) -> u64 {
        nanos(t.saturating_duration_since(self.base)) + 1
    }
}

fn nanos(d: Duration) -> u64 {
    d.as_nanos() as u64
}

/// Intervals per second in a burst of `count` motions, once it is long
/// enough.
fn burst_rate(first: u64, last: u64, count: u64) -> Option<u32> {
    let span = last.saturating_sub(first);
    if first == 0 || count < 2 || span < nanos(RATE_MIN_SPAN) {
        return None;
    }
    Some(((count - 1) as f64 / (span as f64 / 1e9)).round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records motions every `every` from `from` for `len`; returns the end.
    fn moving(w: &RateWindow, from: Instant, every: Duration, len: Duration) -> Instant {
        let mut t = from;
        while t < from + len {
            w.record(t);
            t += every;
        }
        t - every
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn the_why_of_a_failure_to_connect_comes_back() {
        let e = cannot_connect("10.0.0.1:24900", &"Connection refused (os error 111)");
        assert_eq!(
            e,
            "Cannot connect to 10.0.0.1:24900: Connection refused (os error 111)"
        );
        assert_eq!(
            cannot_connect_why(&e, "10.0.0.1:24900"),
            Some("Connection refused (os error 111)")
        );
        assert_eq!(cannot_connect_why(&e, "10.0.0.2:24900"), None);
        assert_eq!(cannot_connect_why("bind: in use", "10.0.0.1:24900"), None);
    }

    #[test]
    fn a_changed_server_shows_until_the_next_state() {
        let s = Status::new();
        s.set_connecting("h:1");
        s.set_error("other");
        assert!(!s.server_changed());
        assert_eq!(s.snapshot().failure, Failure::Other);
        s.set_failed(Failure::ServerChanged, "changed");
        let snap = s.snapshot();
        assert_eq!(snap.state, LinkState::Error);
        assert_eq!(
            (snap.error.as_str(), snap.failure),
            ("changed", Failure::ServerChanged)
        );
        assert_eq!(snap.peer, "h:1");
        assert!(s.server_changed());
        s.set_failed(Failure::Refused, "refused");
        assert!(!s.server_changed());
        assert_eq!(s.snapshot().failure, Failure::Refused);
        s.set_error("other");
        assert_eq!(s.snapshot().failure, Failure::Other);
        s.set_failed(Failure::ServerChanged, "changed");
        s.set_connected("h:1");
        assert_eq!(s.snapshot().failure, Failure::Other);
        assert!(!s.server_changed());
    }

    #[test]
    fn steady_motion_reads_its_rate_and_keeps_it_when_it_stops() {
        let t0 = Instant::now();
        let w = RateWindow::default();
        assert_eq!(w.read(t0), Rate::Unknown);
        let end = moving(&w, t0, MS, Duration::from_millis(3500));
        assert_eq!(w.read(end), Rate::Live(1000));
        assert_eq!(w.read(end + Duration::from_millis(900)), Rate::Live(1000));
        assert_eq!(w.read(end + Duration::from_millis(1500)), Rate::Last(1000));
        assert_eq!(w.read(end + Duration::from_secs(60)), Rate::Last(1000));
    }

    #[test]
    fn the_rate_follows_the_mouse_within_a_window() {
        let t0 = Instant::now();
        let w = RateWindow::default();
        let end = moving(&w, t0, MS, Duration::from_secs(2));
        let us = Duration::from_micros(125);
        let end = moving(&w, end + us, us, Duration::from_millis(1500));
        assert_eq!(w.read(end), Rate::Live(8000));
    }

    #[test]
    fn a_short_flick_is_measured_once_it_ends() {
        let t0 = Instant::now();
        let w = RateWindow::default();
        let end = moving(&w, t0, 2 * MS, Duration::from_millis(300));
        assert_eq!(w.read(end), Rate::Live(500));
        assert_eq!(w.read(end + Duration::from_millis(300)), Rate::Live(500));
        assert_eq!(w.read(end + Duration::from_secs(2)), Rate::Last(500));
    }

    #[test]
    fn pauses_between_bursts_do_not_lower_the_rate() {
        let t0 = Instant::now();
        let w = RateWindow::default();
        let end = moving(&w, t0, MS, Duration::from_millis(500));
        let t1 = end + Duration::from_millis(500);
        let end = moving(&w, t1, MS, Duration::from_millis(500));
        assert_eq!(w.read(end), Rate::Live(1000));
        assert_eq!(w.read(end + Duration::from_secs(5)), Rate::Last(1000));
    }

    #[test]
    fn lone_motions_give_no_rate() {
        let t0 = Instant::now();
        let w = RateWindow::default();
        for i in 0..5 {
            w.record(t0 + Duration::from_millis(500) * i);
        }
        let end = t0 + Duration::from_secs(2);
        assert_eq!(w.read(end), Rate::Unknown);
        assert_eq!(w.read(end + Duration::from_secs(5)), Rate::Unknown);
    }

    #[test]
    fn motions_of_several_threads_are_all_counted() {
        let t0 = Instant::now();
        let w = RateWindow::default();
        w.record(t0);
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    // 2000 a second each, within one window.
                    for i in 1..=1800 {
                        w.record(t0 + Duration::from_micros(500) * i);
                    }
                });
            }
        });
        assert_eq!(w.count.load(Ordering::Acquire), 3601);
        let end = t0 + Duration::from_millis(900);
        assert_eq!(w.read(end), Rate::Live(4000));
        // And one that starts the next burst counts from there.
        w.record(end + Duration::from_millis(201));
        assert_eq!(w.count.load(Ordering::Acquire), 1);
        assert_eq!(w.read(end + Duration::from_secs(2)), Rate::Last(4000));
    }

    #[test]
    fn a_permission_is_asked_for_once_and_looked_at_again_until_given() {
        let s = Status::new();
        let mut asked = Vec::new();
        let given = s.wait_for_permission(Failure::NeedsAccess, "allow it", MS, |prompt| {
            asked.push(prompt);
            asked.len() == 4
        });
        assert!(given);
        assert_eq!(asked, [true, false, false, false]);
        let snap = s.snapshot();
        assert_eq!(
            (snap.state, snap.error.as_str()),
            (LinkState::Error, "allow it")
        );
        assert!(s.waits_for_permission());
        s.set_waiting();
        assert!(!s.waits_for_permission());
        assert_eq!(s.snapshot().error, "");
    }

    #[test]
    fn a_permission_given_at_once_changes_nothing() {
        let s = Status::new();
        assert!(s.wait_for_permission(Failure::NeedsAccess, "allow it", MS, |_| true));
        assert!(!s.waits_for_permission());
        assert_eq!(s.snapshot().state, LinkState::Waiting);
    }

    #[test]
    fn a_quit_ends_the_wait_for_a_permission() {
        let s = std::sync::Arc::new(Status::new());
        let quit = {
            let s = s.clone();
            std::thread::spawn(move || {
                while !s.waits_for_permission() {
                    std::thread::sleep(MS);
                }
                s.request_quit();
            })
        };
        let started = Instant::now();
        assert!(!s.wait_for_permission(
            Failure::NeedsAccess,
            "allow it",
            Duration::from_secs(2),
            |_| false
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        quit.join().unwrap();
    }

    #[test]
    fn a_new_connection_starts_the_rate_over() {
        let s = Status::new();
        assert_eq!(s.snapshot().state, LinkState::Waiting);
        s.set_connecting("server:24900");
        assert_eq!(s.snapshot().peer, "server:24900");
        s.set_error("cannot connect");
        let snap = s.snapshot();
        assert_eq!(
            (snap.state, snap.peer.as_str(), snap.error.as_str()),
            (LinkState::Error, "server:24900", "cannot connect")
        );
        {
            moving(&s.rate, Instant::now(), MS, Duration::from_millis(400));
        }
        assert_eq!(s.snapshot().rate, Rate::Live(1000));
        s.set_connected("desk (10.0.0.2)");
        let snap = s.snapshot();
        assert_eq!(snap.state, LinkState::Connected);
        assert_eq!(snap.peer, "desk (10.0.0.2)");
        assert_eq!(snap.error, "");
        assert_eq!(snap.rate, Rate::Unknown);
        // The one the helper's motion goes at, while told; not kept either.
        s.set_rate(Some(Rate::Last(500)));
        assert_eq!(s.snapshot().rate, Rate::Last(500));
        s.set_connected("desk");
        assert_eq!(s.snapshot().rate, Rate::Unknown);
        s.set_waiting();
        assert_eq!(s.snapshot().peer, "");
        assert!(!s.quit_requested());
        s.request_quit();
        assert!(s.quit_requested());
    }

    #[test]
    fn a_mismatch_shows_until_its_peer_connects_or_stops_trying() {
        let s = Status::new();
        assert_eq!(s.snapshot().mismatch, None);
        s.set_mismatch("10.0.0.2", 5);
        let m = s.snapshot().mismatch.unwrap();
        assert_eq!(
            (m.peer.as_str(), m.theirs, m.newer()),
            ("10.0.0.2", 5, false)
        );
        assert!(
            Mismatch {
                peer: String::new(),
                theirs: crate::PROTOCOL_VERSION + 1
            }
            .newer()
        );
        // Another peer, and a change of state, leave it shown.
        s.clear_mismatch("10.0.0.3");
        s.set_connected("desk");
        assert!(s.mismatch().is_some());
        s.clear_mismatch("10.0.0.2");
        assert_eq!(s.mismatch(), None);
        s.set_mismatch("10.0.0.2", 5);
        lock(&s.link).mismatch.as_mut().unwrap().1 -= MISMATCH_KEEP;
        assert_eq!(s.snapshot().mismatch, None);
    }

    #[test]
    fn peer_versions_go_as_the_link_does() {
        let s = Status::new();
        s.set_connected("server:24900");
        s.set_peer_apps(vec![("server:24900".into(), "0.2.1".into())]);
        assert_eq!(
            s.snapshot().peer_apps,
            [("server:24900".to_string(), "0.2.1".to_string())]
        );
        s.set_connected("server:24900");
        assert_eq!(s.snapshot().peer_apps.len(), 1);
        s.set_connecting("server:24900");
        assert!(s.snapshot().peer_apps.is_empty());
    }

    #[test]
    fn client_monitors_are_kept_by_name_after_the_client_goes() {
        let s = Status::new();
        let m = |x, w| crate::Monitor {
            x,
            y: 0,
            w,
            h: 1080,
        };
        s.set_screen("mac", &[m(0, 2560), m(2560, 1512)]);
        s.set_screen("pc", &[m(0, 1920)]);
        s.set_waiting();
        s.set_screen("MAC", &[m(0, 1512)]);
        assert_eq!(
            s.screens(),
            [
                ("MAC".to_string(), vec![m(0, 1512)]),
                ("pc".to_string(), vec![m(0, 1920)]),
            ]
        );
    }
}
