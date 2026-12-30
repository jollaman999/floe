//! Raising the scheduling priority of the threads on the input path: the
//! server's capture thread, its hub and the senders of its messages and
//! motion, the client's receivers of both and its injector threads. Under
//! CPU load an ordinary thread waits behind others for its turn, and a move
//! goes out or lands late.
//!
//! Each of those threads calls [`raise_current_thread`] once as it starts,
//! those in [`CONTROL`] and the client's receiver of motion
//! [`raise_current_thread_aside`]: their first message does not wait for the
//! answer.
//! What came of it is logged when it differs from what was logged last for
//! the same name, and [`threads`] lists it for the info window while the
//! thread runs.
//!
//! On Linux the thread is made SCHED_RR through rtkit
//! (org.freedesktop.RealtimeKit1 on the system bus), the service desktop
//! sound servers use for the same purpose. rtkit only does that for a
//! process whose RLIMIT_RTTIME is at most its RTTimeUSecMax: a realtime
//! thread that runs that long without blocking is stopped by the kernel
//! instead of starving the machine. The input threads block between events,
//! so they never come near it; should one still reach the soft limit, the
//! SIGXCPU the kernel sends there puts it back to ordinary scheduling
//! instead of the process being killed at the hard limit. rtkit sets
//! SCHED_RESET_ON_FORK, so child processes start with ordinary priority.
//! When rtkit refuses realtime it is asked for its lowest nice value
//! (MinNiceLevel); when it is missing or refuses that too, the thread's
//! own nice value is lowered with setpriority where that is permitted
//! (CAP_SYS_NICE or RLIMIT_NICE). Nothing asks for a password; a missing
//! rtkit only leaves the thread as it was.
//!
//! rtkit refuses a user more than about 25 requests per 20 s, a budget the
//! sound server shares; at most [`MAX_PER_WINDOW`] are spent here, and
//! [`CONTROL_PER_WINDOW`] more for the threads in [`CONTROL`], so that a
//! client that connects again and again does not use up those of the motion
//! threads. When rtkit says it is busy or does not answer within [`WAIT`] it
//! is left alone for [`RETRY_AFTER`]. A system bus without rtkit on it is
//! not asked again.
//!
//! On Windows the threads in [`TIME_CRITICAL`] get
//! THREAD_PRIORITY_TIME_CRITICAL and the others THREAD_PRIORITY_HIGHEST; on
//! macOS a thread gets the user-interactive QoS class. Either ends with the
//! thread. Each thread in [`TIME_CRITICAL`] blocks between events (in
//! GetMessage, on a condition variable, in a socket read), so it takes the
//! processor only for the moment it handles one.
//!
//! The threads that send and list files go the other way on Linux
//! ([`lower_current_thread`]): encrypting a file takes a whole processor for
//! as long as the link keeps up, and where there is no other one the display
//! server, which moves the cursor and is not Floe's to raise, would wait
//! behind it. With a processor to spare they lose nothing.

use std::cell::Cell;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
#[cfg(any(target_os = "linux", test))]
use std::{collections::VecDeque, time::Duration, time::Instant};

/// Realtime priority asked for; rtkit's MaxRealtimePriority caps it.
pub const PRIORITY: i32 = 10;

/// Nice value asked for when rtkit is not there to ask (setpriority).
pub const NICE: i32 = -15;

/// Nice value of the threads [`lower_current_thread`] lowers (Linux): about a
/// tenth of the processor time of an ordinary thread that wants all of it.
pub const LOW_NICE: i32 = 10;

/// Longest one rtkit call may take.
#[cfg(any(target_os = "linux", test))]
pub const WAIT: Duration = Duration::from_secs(1);

/// How long rtkit is left alone after it said it is busy or did not answer
/// within [`WAIT`]. It counts a user's requests over 20 s.
#[cfg(any(target_os = "linux", test))]
pub const RETRY_AFTER: Duration = Duration::from_secs(21);

/// rtkit counts a user's requests over this long.
#[cfg(any(target_os = "linux", test))]
pub const WINDOW: Duration = Duration::from_secs(20);

/// Requests spent per [`WINDOW`]; rtkit allows a user about 25 in all, and
/// the sound server needs some of them.
#[cfg(any(target_os = "linux", test))]
pub const MAX_PER_WINDOW: usize = 10;

/// The threads the keys, buttons and the wheel go through: the server's hub,
/// its sender to each client and the client's receiver. They carry the
/// clipboard too: an offer is 16 MiB at most, tens of milliseconds of work
/// with waits in between, and hashing and encoding it is left to others.
pub const CONTROL: [&str; 3] = ["hub", "control out", "control in"];

/// Requests spent per [`WINDOW`] for the threads in [`CONTROL`], on top of
/// [`MAX_PER_WINDOW`].
#[cfg(any(target_os = "linux", test))]
pub const CONTROL_PER_WINDOW: usize = 5;

/// The threads that get THREAD_PRIORITY_TIME_CRITICAL on Windows: the
/// server's hook thread, which every mouse move of the desktop waits for,
/// and the threads that send and take the motion. The client's injector
/// stays at THREAD_PRIORITY_HIGHEST: it also follows the input desktop and
/// rereads the monitors on a timer.
#[cfg(any(windows, test))]
pub const TIME_CRITICAL: [&str; 3] = ["capture", "motion out", "motion in"];

/// Whether the thread `name` gets THREAD_PRIORITY_TIME_CRITICAL on Windows.
#[cfg(any(windows, test))]
fn is_time_critical(name: &str) -> bool {
    TIME_CRITICAL.contains(&name)
}

/// How a nice value was set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// rtkit's MakeThreadHighPriorityWithPID.
    Rtkit,
    /// setpriority on the thread's own id.
    Setpriority,
}

/// What happened to a thread's priority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrioOutcome {
    /// SCHED_RR at this priority, through rtkit (Linux).
    Realtime { priority: u32 },
    /// Ordinary scheduling at this nice value (Linux); `refused` says why
    /// realtime was not given.
    Nice {
        nice: i32,
        via: Via,
        refused: String,
    },
    /// THREAD_PRIORITY_HIGHEST (Windows).
    Highest,
    /// THREAD_PRIORITY_TIME_CRITICAL (Windows).
    TimeCritical,
    /// QOS_CLASS_USER_INTERACTIVE (macOS).
    UserInteractive,
    /// Left as it was.
    Normal { reason: String },
}

impl fmt::Display for PrioOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Realtime { priority } => write!(f, "realtime (SCHED_RR {priority}, rtkit)"),
            Self::Nice { nice, via, refused } => {
                let via = match via {
                    Via::Rtkit => "rtkit",
                    Via::Setpriority => "setpriority",
                };
                write!(f, "nice {nice} ({via}; realtime: {refused})")
            }
            Self::Highest => write!(f, "THREAD_PRIORITY_HIGHEST"),
            Self::TimeCritical => write!(f, "THREAD_PRIORITY_TIME_CRITICAL"),
            Self::UserInteractive => write!(f, "QoS user-interactive"),
            Self::Normal { reason } => write!(f, "normal ({reason})"),
        }
    }
}

/// A raised thread that still runs.
struct Entry {
    id: u64,
    name: &'static str,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    tid: u64,
    outcome: PrioOutcome,
}

static THREADS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
/// What was logged last per name, so a thread started again (a client that
/// reconnects) does not log the same line again.
static LOGGED: Mutex<Vec<(&'static str, PrioOutcome)>> = Mutex::new(Vec::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes the thread's entry out of [`THREADS`] when it ends.
struct Registered(Cell<Option<(u64, PrioOutcome)>>);

impl Drop for Registered {
    fn drop(&mut self) {
        if let Some((id, _)) = self.0.take() {
            lock(&THREADS).retain(|e| e.id != id);
        }
    }
}

thread_local! {
    static REGISTERED: Registered = const { Registered(Cell::new(None)) };
}

/// Raises the calling thread's priority, records the outcome under `name`
/// for [`threads`] until the thread ends, and logs it when it differs from
/// the last outcome logged for `name`. A second call on the same thread
/// only returns the first outcome.
pub fn raise_current_thread(name: &'static str) -> PrioOutcome {
    let earlier = REGISTERED.with(|r| {
        let v = r.0.take();
        r.0.set(v.clone());
        v
    });
    if let Some((_, o)) = earlier {
        return o;
    }
    let (tid, outcome) = raise(name);
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    lock(&THREADS).push(Entry {
        id,
        name,
        tid,
        outcome: outcome.clone(),
    });
    // Registered after the push, so the drop always finds it.
    let _ = REGISTERED.try_with(|r| r.0.set(Some((id, outcome.clone()))));
    log_change(name, &outcome);
    outcome
}

/// [`raise_current_thread`] that does not wait for rtkit (Linux): a thread of
/// its own asks, and the outcome is recorded once it is there. What the
/// other systems do takes no asking.
pub fn raise_current_thread_aside(name: &'static str) {
    #[cfg(target_os = "linux")]
    linux::raise_aside(name);
    #[cfg(not(target_os = "linux"))]
    raise_current_thread(name);
}

/// Lets the other threads and programs go before the calling thread, for
/// long work no one waits on by the millisecond: nice [`LOW_NICE`] on Linux.
/// The threads it starts begin like it, and it stays so to its end. Nothing
/// on Windows, where a lower thread gets next to no time on a busy
/// computer, nor on macOS, which may put it on its slow cores: a copy would
/// all but stop there.
pub fn lower_current_thread() {
    #[cfg(target_os = "linux")]
    linux::lower();
}

fn log_change(name: &'static str, o: &PrioOutcome) {
    let mut logged = lock(&LOGGED);
    match logged.iter_mut().find(|(n, _)| *n == name) {
        Some((_, last)) if last == o => return,
        Some((_, last)) => *last = o.clone(),
        None => logged.push((name, o.clone())),
    }
    drop(logged);
    crate::logln!("floe: thread priority: {name}: {o}");
}

/// The raised threads that still run, by name, newest last; of several
/// with one name only the newest. On Linux a realtime thread the SIGXCPU
/// handler put back to ordinary scheduling shows as normal.
pub fn threads() -> Vec<(&'static str, PrioOutcome)> {
    #[cfg(target_os = "linux")]
    linux::note_overruns();
    let all = lock(&THREADS);
    let mut out: Vec<(&'static str, PrioOutcome)> = Vec::new();
    for e in all.iter() {
        out.retain(|(n, _)| *n != e.name);
        out.push((e.name, e.outcome.clone()));
    }
    out
}

/// One line of `name=outcome` fields for the status file, which
/// [`decode`] reads back.
pub fn encode(threads: &[(&str, PrioOutcome)]) -> String {
    let clean = |s: &str| s.replace(['\t', '\n', '\r', '|', '='], " ");
    threads
        .iter()
        .map(|(name, o)| {
            let o = match o {
                PrioOutcome::Realtime { priority } => format!("rt|{priority}"),
                PrioOutcome::Nice { nice, via, refused } => {
                    let via = match via {
                        Via::Rtkit => "rtkit",
                        Via::Setpriority => "setpriority",
                    };
                    format!("nice|{nice}|{via}|{}", clean(refused))
                }
                PrioOutcome::Highest => "highest".into(),
                PrioOutcome::TimeCritical => "timecritical".into(),
                PrioOutcome::UserInteractive => "qos".into(),
                PrioOutcome::Normal { reason } => format!("normal|{}", clean(reason)),
            };
            format!("{}={o}", clean(name))
        })
        .collect::<Vec<_>>()
        .join("\t")
}

/// The threads in a line [`encode`] wrote; fields it cannot read are left
/// out.
pub fn decode(line: &str) -> Vec<(String, PrioOutcome)> {
    line.split('\t')
        .filter_map(|field| {
            let (name, o) = field.split_once('=')?;
            let mut p = o.split('|');
            let o = match p.next()? {
                "rt" => PrioOutcome::Realtime {
                    priority: p.next()?.parse().ok()?,
                },
                "nice" => PrioOutcome::Nice {
                    nice: p.next()?.parse().ok()?,
                    via: match p.next()? {
                        "rtkit" => Via::Rtkit,
                        "setpriority" => Via::Setpriority,
                        _ => return None,
                    },
                    refused: p.next().unwrap_or("").to_string(),
                },
                "highest" => PrioOutcome::Highest,
                "timecritical" => PrioOutcome::TimeCritical,
                "qos" => PrioOutcome::UserInteractive,
                "normal" => PrioOutcome::Normal {
                    reason: p.next().unwrap_or("").to_string(),
                },
                _ => return None,
            };
            Some((name.to_string(), o))
        })
        .collect()
}

/// Raises the calling thread, named `name`; its id (Linux) and what came
/// of it.
#[cfg_attr(target_os = "macos", allow(unused_variables))]
fn raise(name: &str) -> (u64, PrioOutcome) {
    #[cfg(target_os = "linux")]
    return linux::raise(CONTROL.contains(&name));
    #[cfg(windows)]
    return (0, windows::raise(is_time_critical(name)));
    #[cfg(target_os = "macos")]
    return (0, macos::raise());
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    return (
        0,
        PrioOutcome::Normal {
            reason: "not supported on this system".into(),
        },
    );
}

/// The realtime priority to ask for, `None` when realtime is not offered.
#[cfg(any(target_os = "linux", test))]
fn pick_priority(max: i32) -> Option<u32> {
    (max >= 1).then(|| max.min(PRIORITY) as u32)
}

/// The nice value to ask rtkit for, `None` when nothing below 0 is offered.
#[cfg(any(target_os = "linux", test))]
fn pick_nice(min: i32) -> Option<i32> {
    (min < 0).then(|| min.max(-20))
}

/// The lowest nice value RLIMIT_NICE lets an unprivileged thread set, when
/// it is below 0: the limit is 20 minus the nice value.
#[cfg(any(target_os = "linux", test))]
fn nice_floor(rlimit_cur: u64) -> Option<i32> {
    let floor = 20 - (rlimit_cur.min(40) as i32);
    (floor < 0).then_some(floor)
}

/// RLIMIT_RTTIME (soft, hard) in microseconds for a process whose limits are
/// now `cur`, so that the hard limit is at most `max`. Limits are only
/// lowered. The soft limit is half the hard one: the kernel sends SIGXCPU
/// there, which the handler answers, rather than going straight to SIGKILL.
#[cfg(any(target_os = "linux", test))]
fn rttime_limits(cur: (u64, u64), max: u64) -> (u64, u64) {
    let hard = cur.1.min(max);
    (cur.0.min(hard / 2), hard)
}

/// What rtkit offers.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy)]
struct Limits {
    max_priority: i32,
    min_nice: i32,
    rttime_max_us: i64,
}

/// Whether an rtkit error says rtkit is busy (its request budget for this
/// user is used up) rather than that it refused.
#[cfg(any(target_os = "linux", test))]
fn is_busy(e: &str) -> bool {
    e.contains("busy")
}

/// Tries realtime and then a nice value through rtkit, then a nice value
/// through setpriority. `limits` is what rtkit offers, or why it cannot be
/// asked. `set_rttime` lowers RLIMIT_RTTIME to at most the given
/// microseconds; `realtime` and `rtkit_nice` ask rtkit; `own_nice` tries
/// setpriority and returns the nice value it set.
#[cfg(any(target_os = "linux", test))]
fn decide(
    limits: Result<Limits, String>,
    set_rttime: impl FnOnce(u64) -> Result<(), String>,
    realtime: impl FnOnce(u32) -> Result<(), String>,
    rtkit_nice: impl FnOnce(i32) -> Result<(), String>,
    own_nice: impl FnOnce() -> Result<i32, String>,
) -> PrioOutcome {
    let refused = match limits {
        Err(e) => format!("rtkit: {e}"),
        Ok(l) => {
            let refused = match pick_priority(l.max_priority) {
                None => format!("MaxRealtimePriority is {}", l.max_priority),
                Some(_) if l.rttime_max_us <= 0 => {
                    format!("RTTimeUSecMax is {}", l.rttime_max_us)
                }
                Some(p) => match set_rttime(l.rttime_max_us as u64).and_then(|()| realtime(p)) {
                    Ok(()) => return PrioOutcome::Realtime { priority: p },
                    Err(e) => e,
                },
            };
            // A busy rtkit would refuse nice the same way, and asking once
            // more spends one more of the user's requests.
            let nice = if is_busy(&refused) {
                Err("not asked".to_string())
            } else {
                match pick_nice(l.min_nice) {
                    None => Err(format!("MinNiceLevel is {}", l.min_nice)),
                    Some(n) => rtkit_nice(n).map(|()| n),
                }
            };
            match nice {
                Ok(n) => {
                    return PrioOutcome::Nice {
                        nice: n,
                        via: Via::Rtkit,
                        refused: format!("rtkit: {refused}"),
                    };
                }
                Err(e) => format!("rtkit: {refused}; rtkit nice: {e}"),
            }
        }
    };
    match own_nice() {
        Ok(n) => PrioOutcome::Nice {
            nice: n,
            via: Via::Setpriority,
            refused,
        },
        Err(e) => PrioOutcome::Normal {
            reason: format!("{refused}; setpriority: {e}"),
        },
    }
}

/// Requests taken within a sliding window.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug)]
struct RateLimit {
    max: usize,
    window: Duration,
    taken: VecDeque<Instant>,
}

#[cfg(any(target_os = "linux", test))]
impl RateLimit {
    fn new(max: usize, window: Duration) -> Self {
        Self {
            max,
            window,
            taken: VecDeque::new(),
        }
    }

    /// Takes one request at `now` if fewer than `max` were taken in the
    /// `window` before it.
    fn take(&mut self, now: Instant) -> bool {
        while let Some(&t) = self.taken.front() {
            if now.saturating_duration_since(t) < self.window {
                break;
            }
            self.taken.pop_front();
        }
        if self.taken.len() >= self.max {
            return false;
        }
        self.taken.push_back(now);
        true
    }
}

/// Whether rtkit may be asked: not after it turned out to be missing, not
/// while it is left alone after it was busy or slow, and not past the
/// request budget.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug)]
struct Gate {
    limit: RateLimit,
    /// For the threads in [`CONTROL`].
    control: RateLimit,
    hold_until: Option<Instant>,
    gone: Option<String>,
}

#[cfg(any(target_os = "linux", test))]
impl Gate {
    fn new() -> Self {
        Self {
            limit: RateLimit::new(MAX_PER_WINDOW, WINDOW),
            control: RateLimit::new(CONTROL_PER_WINDOW, WINDOW),
            hold_until: None,
            gone: None,
        }
    }

    /// Why rtkit is not to be asked at `now`, if it is not.
    fn closed(&self, now: Instant) -> Option<String> {
        if let Some(g) = &self.gone {
            return Some(g.clone());
        }
        self.hold_until
            .filter(|&h| now < h)
            .map(|_| "busy or not answering; not asked for a while".into())
    }

    /// Takes one request of the budget, of that of the threads in
    /// [`CONTROL`] when `control`; `Err` when it is used up.
    fn take(&mut self, control: bool, now: Instant) -> Result<(), String> {
        let limit = if control {
            &mut self.control
        } else {
            &mut self.limit
        };
        if limit.take(now) {
            Ok(())
        } else {
            Err(format!(
                "not asked: {} requests in {} s already",
                limit.max,
                WINDOW.as_secs()
            ))
        }
    }

    /// Takes what one call to rtkit came to: `err`, after `took`.
    fn answered(&mut self, err: Option<&str>, took: Duration, now: Instant) {
        match err {
            Some(e) if is_missing(e) => self.gone = Some(e.to_string()),
            Some(e) if is_busy(e) || took >= WAIT => self.hold_until = Some(now + RETRY_AFTER),
            None if took >= WAIT => self.hold_until = Some(now + RETRY_AFTER),
            _ => {}
        }
    }
}

/// Whether an error says there is no rtkit to ask: no system bus, or no
/// rtkit on it.
#[cfg(any(target_os = "linux", test))]
fn is_missing(e: &str) -> bool {
    e.starts_with("system bus:")
        || e.contains("ServiceUnknown")
        || e.contains("NameHasNoOwner")
        || e.contains("was not provided by any .service files")
}

#[cfg(target_os = "linux")]
mod linux {
    use std::cell::{Cell, RefCell};
    use std::ffi::{c_int, c_uint, c_ulong};
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, MutexGuard, Once};
    use std::time::Instant;
    use std::{io, thread};

    use zbus::connection::Builder;

    use crate::bus::{Connection, Proxy};

    use super::{
        CONTROL, Entry, Gate, LOW_NICE, Limits, NEXT_ID, NICE, PrioOutcome, THREADS, WAIT, decide,
        lock, log_change, nice_floor, rttime_limits,
    };

    const RTKIT: &str = "org.freedesktop.RealtimeKit1";
    const RTKIT_PATH: &str = "/org/freedesktop/RealtimeKit1";
    const RLIMIT_NICE: c_int = 13;
    const RLIMIT_RTTIME: c_int = 15;
    const PRIO_PROCESS: c_int = 0;
    const SIGXCPU: c_int = 24;
    const SCHED_OTHER: c_int = 0;
    const SCHED_RESET_ON_FORK: c_int = 0x4000_0000;

    #[repr(C)]
    struct Rlimit {
        cur: c_ulong,
        max: c_ulong,
    }

    #[repr(C)]
    struct SchedParam {
        priority: c_int,
    }

    unsafe extern "C" {
        fn gettid() -> c_int;
        fn getrlimit(resource: c_int, rlim: *mut Rlimit) -> c_int;
        fn setrlimit(resource: c_int, rlim: *const Rlimit) -> c_int;
        fn getpriority(which: c_int, who: c_uint) -> c_int;
        fn setpriority(which: c_int, who: c_uint, prio: c_int) -> c_int;
        fn sched_setscheduler(pid: c_int, policy: c_int, param: *const SchedParam) -> c_int;
        fn signal(signum: c_int, handler: usize) -> usize;
        fn __errno_location() -> *mut c_int;
    }

    /// When rtkit may be asked. Held while rtkit is asked, so threads ask
    /// one at a time and the budget holds.
    static GATE: Mutex<Option<Gate>> = Mutex::new(None);

    /// Sets the calling thread to [`LOW_NICE`], unless it is lower already
    /// (Floe started with `nice`).
    pub(super) fn lower() {
        // SAFETY: plain system calls; on Linux PRIO_PROCESS with a thread id
        // is about that thread only.
        unsafe {
            let tid = gettid() as c_uint;
            if getpriority(PRIO_PROCESS, tid) < LOW_NICE {
                setpriority(PRIO_PROCESS, tid, LOW_NICE);
            }
        }
    }

    pub(super) fn raise(control: bool) -> (u64, PrioOutcome) {
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { gettid() } as u64;
        let pid = u64::from(std::process::id());
        let mut gate = lock(&GATE);
        let outcome = ask(
            gate.get_or_insert_with(Gate::new),
            control,
            pid,
            tid,
            &Runs::default(),
        );
        drop(gate);
        (tid, outcome)
    }

    /// Whether a thread still runs. Its id is only used with this locked, and
    /// the thread takes the lock before it ends: the id may be another
    /// thread's after that.
    struct Runs(Mutex<bool>);

    impl Default for Runs {
        fn default() -> Self {
            Self(Mutex::new(true))
        }
    }

    impl Runs {
        /// Keeps the thread from ending; `None` when it did.
        fn hold(&self) -> Option<MutexGuard<'_, bool>> {
            Some(lock(&self.0)).filter(|runs| **runs)
        }
    }

    /// Of a thread raised aside: its entry's id, and what tells the thread
    /// that asks that it ends.
    struct Aside(Cell<Option<(u64, Arc<Runs>)>>);

    impl Drop for Aside {
        fn drop(&mut self) {
            if let Some((id, runs)) = self.0.take() {
                *lock(&runs.0) = false;
                lock(&THREADS).retain(|e| e.id != id);
            }
        }
    }

    thread_local! {
        static ASIDE: Aside = const { Aside(Cell::new(None)) };
    }

    pub(super) fn raise_aside(name: &'static str) {
        // SAFETY: gettid has no preconditions.
        let tid = unsafe { gettid() } as u64;
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let runs = Arc::new(Runs::default());
        ASIDE.with(|a| a.0.set(Some((id, runs.clone()))));
        let asking = thread::Builder::new()
            .name("prio".into())
            .spawn(move || ask_for(name, id, tid, &runs));
        if let Err(e) = asking {
            let reason = format!("no thread to ask from: {e}");
            log_change(name, &PrioOutcome::Normal { reason });
        }
    }

    /// Raises thread `tid`, and records the outcome while it runs.
    fn ask_for(name: &'static str, id: u64, tid: u64, runs: &Runs) {
        let mut gate = lock(&GATE);
        // One that ended while others were asked for spends no request.
        if runs.hold().is_none() {
            return;
        }
        let pid = u64::from(std::process::id());
        let control = CONTROL.contains(&name);
        let outcome = ask(gate.get_or_insert_with(Gate::new), control, pid, tid, runs);
        drop(gate);
        let Some(held) = runs.hold() else { return };
        lock(&THREADS).push(Entry {
            id,
            name,
            tid,
            outcome: outcome.clone(),
        });
        drop(held);
        log_change(name, &outcome);
    }

    /// Why a thread that ended is not raised.
    const ENDED: &str = "the thread ended";

    /// Asks rtkit for thread `tid` of process `pid`, then falls back to
    /// setpriority. The bus connection ends with the call: the threads are
    /// raised as they start, and a connection kept would keep a thread.
    fn ask(gate: &mut Gate, control: bool, pid: u64, tid: u64, runs: &Runs) -> PrioOutcome {
        let own_nice = || {
            let _held = runs.hold().ok_or(ENDED)?;
            own_nice(tid)
        };
        let rtkit = match open(gate) {
            Ok(p) => p,
            Err(e) => return decide(Err(e), |_| Ok(()), |_| Ok(()), |_| Ok(()), own_nice),
        };
        let started = Instant::now();
        let limits = (|| {
            Ok(Limits {
                max_priority: rtkit.get_property("MaxRealtimePriority")?,
                min_nice: rtkit.get_property("MinNiceLevel")?,
                rttime_max_us: rtkit.get_property("RTTimeUSecMax")?,
            })
        })()
        .map_err(|e: zbus::Error| e.to_string());
        let err = limits.as_ref().err().map(String::as_str);
        gate.answered(err, started.elapsed(), Instant::now());
        let gate = RefCell::new(gate);
        // Spends one request of the budget, and tells the gate how it went.
        let call = |f: &dyn Fn() -> zbus::Result<()>| -> Result<(), String> {
            let _held = runs.hold().ok_or(ENDED)?;
            gate.borrow_mut().take(control, Instant::now())?;
            let started = Instant::now();
            let r = f().map_err(|e| e.to_string());
            let err = r.as_ref().err().map(String::as_str);
            gate.borrow_mut()
                .answered(err, started.elapsed(), Instant::now());
            r
        };
        decide(
            limits,
            |max| set_rttime(max).map_err(|e| format!("RLIMIT_RTTIME: {e}")),
            |p| call(&|| rtkit.call("MakeThreadRealtimeWithPID", &(pid, tid, p))),
            |n| call(&|| rtkit.call("MakeThreadHighPriorityWithPID", &(pid, tid, n))),
            own_nice,
        )
    }

    /// A proxy for rtkit on a new system bus connection; `Err` says why
    /// rtkit is not asked.
    fn open(gate: &mut Gate) -> Result<Proxy, String> {
        if let Some(why) = gate.closed(Instant::now()) {
            return Err(why);
        }
        let started = Instant::now();
        let conn = Connection::open(Builder::system().method_timeout(WAIT)).map_err(|e| {
            let e = format!("system bus: {e}");
            gate.answered(Some(&e), started.elapsed(), Instant::now());
            e
        })?;
        Proxy::new(&conn, RTKIT, RTKIT_PATH, RTKIT).map_err(|e| e.to_string())
    }

    /// Lowers thread `tid`'s nice value with setpriority: to [`NICE`] where
    /// that is permitted, else as far as RLIMIT_NICE lets it. The thread
    /// gets SCHED_RESET_ON_FORK first, as rtkit gives it, so threads and
    /// processes it starts begin at nice 0 rather than at its value.
    fn own_nice(tid: u64) -> Result<i32, String> {
        let p = SchedParam { priority: 0 };
        // SAFETY: plain system call on this process's thread; setting the
        // flag needs no privilege. Without it the nice value is still set.
        unsafe { sched_setscheduler(tid as c_int, SCHED_OTHER | SCHED_RESET_ON_FORK, &p) };
        let set = |n: i32| {
            // SAFETY: plain system call; on Linux PRIO_PROCESS with a thread
            // id changes that thread only.
            if unsafe { setpriority(PRIO_PROCESS, tid as c_uint, n) } == 0 {
                Ok(n)
            } else {
                Err(io::Error::last_os_error())
            }
        };
        let first = match set(NICE) {
            Ok(n) => return Ok(n),
            Err(e) => e,
        };
        let mut r = Rlimit { cur: 0, max: 0 };
        // SAFETY: r is a valid rlimit for the call to fill.
        let floor = if unsafe { getrlimit(RLIMIT_NICE, &mut r) } == 0 {
            nice_floor(r.cur as u64).filter(|&f| f > NICE)
        } else {
            None
        };
        match floor {
            Some(f) => set(f).map_err(|e| format!("nice {NICE}: {first}; nice {f}: {e}")),
            None => Err(format!("nice {NICE}: {first}")),
        }
    }

    /// The soft RLIMIT_RTTIME set, which the handler puts back.
    static SOFT_US: AtomicU64 = AtomicU64::new(u64::MAX);
    /// Threads the handler put back to ordinary scheduling, not noted yet.
    static LOWERED: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

    /// Runs on the thread that used up its soft RLIMIT_RTTIME: it goes
    /// back to ordinary scheduling before the hard limit kills the process.
    /// The kernel raised the soft limit by a second when it sent the
    /// signal, which would leave the next overrun no warning; it is put
    /// back. Only system calls and atomics here.
    extern "C" fn on_sigxcpu(_: c_int) {
        // SAFETY: errno is this thread's; it is put back before returning.
        let errno = unsafe { *__errno_location() };
        let p = SchedParam { priority: 0 };
        // SAFETY: plain system call on the calling thread; leaving realtime
        // needs no privilege, and SCHED_RESET_ON_FORK must be kept.
        let lowered = unsafe { sched_setscheduler(0, SCHED_OTHER | SCHED_RESET_ON_FORK, &p) } == 0;
        let soft = SOFT_US.load(Ordering::Relaxed);
        let mut r = Rlimit { cur: 0, max: 0 };
        // SAFETY: r is a valid rlimit; the limit is only lowered.
        unsafe {
            if getrlimit(RLIMIT_RTTIME, &mut r) == 0 && (r.cur as u64) > soft {
                r.cur = soft as c_ulong;
                setrlimit(RLIMIT_RTTIME, &r);
            }
        }
        if lowered {
            // SAFETY: gettid has no preconditions.
            let tid = unsafe { gettid() } as u32;
            for slot in &LOWERED {
                if slot
                    .compare_exchange(0, tid, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    break;
                }
            }
        }
        // SAFETY: as above.
        unsafe { *__errno_location() = errno };
    }

    fn install_overrun_handler() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // SAFETY: on_sigxcpu only makes system calls and touches atomics.
            unsafe { signal(SIGXCPU, on_sigxcpu as extern "C" fn(c_int) as usize) };
        });
    }

    /// Marks the threads the SIGXCPU handler put back to ordinary
    /// scheduling as such, and logs it.
    pub(super) fn note_overruns() {
        for slot in &LOWERED {
            let tid = u64::from(slot.swap(0, Ordering::Relaxed));
            if tid == 0 {
                continue;
            }
            let outcome = PrioOutcome::Normal {
                reason: "ran past RLIMIT_RTTIME without blocking; put back".into(),
            };
            let name = lock(&THREADS).iter_mut().find(|e| e.tid == tid).map(|e| {
                e.outcome = outcome.clone();
                e.name
            });
            // The list is let go of first: each thread raised waits for it.
            if let Some(name) = name {
                crate::logln!("floe: thread priority: {name}: {outcome}");
            }
        }
    }

    /// Lowers the process's RLIMIT_RTTIME so that its hard limit is at most
    /// `max` microseconds, with the SIGXCPU handler in place first.
    fn set_rttime(max: u64) -> io::Result<()> {
        let mut r = Rlimit { cur: 0, max: 0 };
        // SAFETY: r is a valid rlimit for the call to fill.
        if unsafe { getrlimit(RLIMIT_RTTIME, &mut r) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let (soft, hard) = rttime_limits((r.cur as u64, r.max as u64), max);
        install_overrun_handler();
        SOFT_US.store(soft, Ordering::Relaxed);
        let new = Rlimit {
            cur: soft as c_ulong,
            max: hard as c_ulong,
        };
        // SAFETY: new is a valid rlimit; limits are only lowered.
        if unsafe { setrlimit(RLIMIT_RTTIME, &new) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::mpsc;
        use std::time::Duration;

        /// As rtkit being missing, so that nothing is asked over the bus.
        fn closed() -> Gate {
            let mut g = Gate::new();
            g.answered(Some("system bus: none"), Duration::ZERO, Instant::now());
            g
        }

        #[test]
        fn a_thread_raised_aside_waits_for_nobody_and_is_not_asked_for_once_ended() {
            // Another thread is being asked for.
            let gate = lock(&GATE);
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                super::super::raise_current_thread_aside("prio-aside");
                let runs = ASIDE.with(|a| {
                    let (id, runs) = a.0.take().unwrap();
                    a.0.set(Some((id, runs.clone())));
                    runs
                });
                tx.send(runs).unwrap();
            });
            let runs = rx.recv_timeout(Duration::from_secs(5)).unwrap();
            // The thread ends too, though none was asked for it.
            let since = Instant::now();
            while runs.hold().is_some() {
                assert!(since.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(1));
            }
            drop(gate);
            // The one that asks lets go of its share as it gives up.
            while Arc::strong_count(&runs) > 1 {
                assert!(since.elapsed() < Duration::from_secs(10));
                thread::sleep(Duration::from_millis(1));
            }
            let all = super::super::threads();
            assert!(!all.iter().any(|(n, _)| *n == "prio-aside"), "{all:?}");
        }

        #[test]
        fn the_id_of_a_thread_that_ended_is_not_used() {
            // SAFETY: gettid has no preconditions.
            let tid = unsafe { gettid() } as u64;
            let runs = Runs::default();
            *lock(&runs.0) = false;
            let PrioOutcome::Normal { reason } = ask(&mut closed(), true, 0, tid, &runs) else {
                panic!("raised");
            };
            assert!(reason.ends_with(ENDED), "{reason}");
        }

        #[test]
        fn a_thread_does_not_end_while_its_id_is_used() {
            let runs = Arc::new(Runs::default());
            let held = runs.hold().unwrap();
            let (tx, rx) = mpsc::channel();
            let its = runs.clone();
            thread::spawn(move || {
                drop(Aside(Cell::new(Some((0, its)))));
                tx.send(()).unwrap();
            });
            assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
            drop(held);
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(runs.hold().is_none());
        }
    }
}

/// Has Windows keep to the 1 ms timer this process asks for
/// (`timeBeginPeriod`) while none of its windows can be seen: from Windows
/// 11 on it may leave such a process at the default tick, 15.6 ms, which a
/// re-send due in 3 ms would then wait for. A Windows that does not know the
/// setting refuses it, and has no need of it.
#[cfg(windows)]
pub fn keep_fine_timer() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
        ProcessPowerThrottling, SetProcessInformation,
    };
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: a pseudo handle for this process, and a struct of the size
    // given that lives through the call.
    let done = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            size_of_val(&state) as u32,
        )
    };
    if done == 0 && crate::status::verbose() {
        let e = std::io::Error::last_os_error();
        crate::logln!("floe: the 1 ms timer may not hold with no window in sight: {e}");
    }
}

#[cfg(windows)]
mod windows {
    use std::io;

    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_TIME_CRITICAL,
    };

    use super::PrioOutcome;

    /// THREAD_PRIORITY_TIME_CRITICAL when `critical`, else
    /// THREAD_PRIORITY_HIGHEST.
    pub(super) fn raise(critical: bool) -> PrioOutcome {
        let (priority, outcome) = if critical {
            (THREAD_PRIORITY_TIME_CRITICAL, PrioOutcome::TimeCritical)
        } else {
            (THREAD_PRIORITY_HIGHEST, PrioOutcome::Highest)
        };
        // SAFETY: GetCurrentThread is a pseudo handle for this thread.
        if unsafe { SetThreadPriority(GetCurrentThread(), priority) } == 0 {
            return PrioOutcome::Normal {
                reason: format!("SetThreadPriority: {}", io::Error::last_os_error()),
            };
        }
        outcome
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::io;

    use super::PrioOutcome;

    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    }

    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

    pub(super) fn raise() -> PrioOutcome {
        // SAFETY: plain call on the calling thread.
        let r = unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
        if r == 0 {
            return PrioOutcome::UserInteractive;
        }
        PrioOutcome::Normal {
            reason: format!("QoS: {}", io::Error::from_raw_os_error(r)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn limits(max_priority: i32, min_nice: i32, rttime_max_us: i64) -> Result<Limits, String> {
        Ok(Limits {
            max_priority,
            min_nice,
            rttime_max_us,
        })
    }

    /// Runs `decide` with the given answers and returns the outcome and the
    /// steps it took, in order.
    fn run(
        l: Result<Limits, String>,
        rttime: Result<(), String>,
        rt: Result<(), String>,
        nice: Result<(), String>,
        own: Result<i32, String>,
    ) -> (PrioOutcome, Vec<String>) {
        let steps = RefCell::new(Vec::new());
        let o = decide(
            l,
            |max| {
                steps.borrow_mut().push(format!("rttime {max}"));
                rttime
            },
            |p| {
                steps.borrow_mut().push(format!("realtime {p}"));
                rt
            },
            |n| {
                steps.borrow_mut().push(format!("rtkit nice {n}"));
                nice
            },
            || {
                steps.borrow_mut().push("setpriority".into());
                own
            },
        );
        (o, steps.into_inner())
    }

    #[test]
    fn realtime_when_rtkit_gives_it() {
        let (o, steps) = run(limits(99, -15, 200_000), Ok(()), Ok(()), Ok(()), Ok(-15));
        assert_eq!(o, PrioOutcome::Realtime { priority: 10 });
        assert_eq!(steps, ["rttime 200000", "realtime 10"]);
    }

    #[test]
    fn realtime_priority_is_capped_by_rtkit() {
        let (o, _) = run(limits(3, -15, 200_000), Ok(()), Ok(()), Ok(()), Ok(-15));
        assert_eq!(o, PrioOutcome::Realtime { priority: 3 });
    }

    #[test]
    fn nice_through_rtkit_when_realtime_is_refused() {
        let (o, steps) = run(
            limits(20, -15, 200_000),
            Ok(()),
            Err("Operation not permitted".into()),
            Ok(()),
            Ok(-15),
        );
        assert_eq!(
            o,
            PrioOutcome::Nice {
                nice: -15,
                via: Via::Rtkit,
                refused: "rtkit: Operation not permitted".into()
            }
        );
        assert_eq!(steps, ["rttime 200000", "realtime 10", "rtkit nice -15"]);
    }

    #[test]
    fn rttime_that_cannot_be_set_skips_realtime() {
        let (o, steps) = run(
            limits(20, -15, 200_000),
            Err("RLIMIT_RTTIME: denied".into()),
            Ok(()),
            Ok(()),
            Ok(-15),
        );
        assert!(
            matches!(
                o,
                PrioOutcome::Nice {
                    via: Via::Rtkit,
                    ..
                }
            ),
            "{o:?}"
        );
        assert_eq!(steps, ["rttime 200000", "rtkit nice -15"]);
    }

    #[test]
    fn no_realtime_offered_goes_to_nice() {
        let (o, steps) = run(limits(0, -11, 200_000), Ok(()), Ok(()), Ok(()), Ok(-15));
        assert_eq!(
            o,
            PrioOutcome::Nice {
                nice: -11,
                via: Via::Rtkit,
                refused: "rtkit: MaxRealtimePriority is 0".into()
            }
        );
        assert_eq!(steps, ["rtkit nice -11"]);
        let (_, steps) = run(limits(20, -11, 0), Ok(()), Ok(()), Ok(()), Ok(-15));
        assert_eq!(steps, ["rtkit nice -11"]);
    }

    #[test]
    fn a_busy_rtkit_is_not_asked_for_nice_and_setpriority_is_tried() {
        let (o, steps) = run(
            limits(20, -15, 200_000),
            Ok(()),
            Err("Device or resource busy".into()),
            Ok(()),
            Ok(-15),
        );
        assert_eq!(steps, ["rttime 200000", "realtime 10", "setpriority"]);
        assert!(
            matches!(&o, PrioOutcome::Nice { via: Via::Setpriority, nice: -15, refused }
                if refused.contains("busy")),
            "{o:?}"
        );
    }

    #[test]
    fn missing_rtkit_falls_back_to_setpriority() {
        let (o, steps) = run(
            Err("system bus: No such file or directory".into()),
            Ok(()),
            Ok(()),
            Ok(()),
            Ok(-15),
        );
        assert_eq!(steps, ["setpriority"]);
        assert_eq!(
            o,
            PrioOutcome::Nice {
                nice: -15,
                via: Via::Setpriority,
                refused: "rtkit: system bus: No such file or directory".into()
            }
        );
    }

    #[test]
    fn normal_with_every_reason_when_all_is_refused() {
        let (o, steps) = run(
            limits(20, 0, 200_000),
            Ok(()),
            Err("Operation not permitted".into()),
            Ok(()),
            Err("nice -15: Permission denied".into()),
        );
        assert_eq!(steps, ["rttime 200000", "realtime 10", "setpriority"]);
        assert_eq!(
            o,
            PrioOutcome::Normal {
                reason: "rtkit: Operation not permitted; rtkit nice: MinNiceLevel is 0; \
                         setpriority: nice -15: Permission denied"
                    .into()
            }
        );
    }

    #[test]
    fn picks() {
        assert_eq!(pick_priority(0), None);
        assert_eq!(pick_priority(1), Some(1));
        assert_eq!(pick_priority(99), Some(PRIORITY as u32));
        assert_eq!(pick_nice(0), None);
        assert_eq!(pick_nice(-15), Some(-15));
        assert_eq!(pick_nice(-40), Some(-20));
        assert_eq!(nice_floor(0), None);
        assert_eq!(nice_floor(20), None);
        assert_eq!(nice_floor(25), Some(-5));
        assert_eq!(nice_floor(40), Some(-20));
        assert_eq!(nice_floor(u64::MAX), Some(-20));
    }

    #[test]
    fn rttime_is_only_lowered_and_the_soft_limit_is_half() {
        assert_eq!(
            rttime_limits((u64::MAX, u64::MAX), 200_000),
            (100_000, 200_000)
        );
        assert_eq!(rttime_limits((50_000, 80_000), 200_000), (40_000, 80_000));
        assert_eq!(
            rttime_limits((30_000, u64::MAX), 200_000),
            (30_000, 200_000)
        );
    }

    #[test]
    fn rate_limit_slides() {
        let t0 = Instant::now();
        let mut l = RateLimit::new(2, WINDOW);
        assert!(l.take(t0));
        assert!(l.take(t0));
        assert!(!l.take(t0 + WINDOW / 2));
        assert!(l.take(t0 + WINDOW));
        assert!(l.take(t0 + WINDOW));
        assert!(!l.take(t0 + WINDOW));
    }

    #[test]
    fn gate_spends_at_most_the_budget() {
        let t0 = Instant::now();
        let mut g = Gate::new();
        for _ in 0..MAX_PER_WINDOW {
            assert_eq!(g.take(false, t0), Ok(()));
        }
        assert!(g.take(false, t0).is_err());
        assert_eq!(g.take(false, t0 + WINDOW), Ok(()));
    }

    #[test]
    fn clients_that_connect_again_and_again_leave_the_motion_threads_their_budget() {
        let t0 = Instant::now();
        let mut g = Gate::new();
        let control = (0..100).filter(|_| g.take(true, t0).is_ok()).count();
        assert_eq!(control, CONTROL_PER_WINDOW);
        let motion = (0..100).filter(|_| g.take(false, t0).is_ok()).count();
        assert_eq!(motion, MAX_PER_WINDOW);
        // rtkit takes 25 from a user, and not all of them are for Floe.
        assert!(control + motion <= 15);
        assert_eq!(g.take(true, t0 + WINDOW), Ok(()));
    }

    #[test]
    fn gate_holds_off_after_busy_or_slow_and_closes_for_good_when_missing() {
        let t0 = Instant::now();
        let mut g = Gate::new();
        g.answered(Some("Operation not permitted"), Duration::ZERO, t0);
        assert_eq!(g.closed(t0), None);
        g.answered(Some("Device or resource busy"), Duration::ZERO, t0);
        assert!(g.closed(t0 + RETRY_AFTER / 2).is_some());
        assert_eq!(g.closed(t0 + RETRY_AFTER), None);
        let t1 = t0 + RETRY_AFTER;
        g.answered(None, WAIT, t1);
        assert!(g.closed(t1).is_some());
        assert_eq!(g.closed(t1 + RETRY_AFTER), None);
        let missing = "org.freedesktop.DBus.Error.ServiceUnknown: The name is not activatable";
        g.answered(Some(missing), Duration::ZERO, t1);
        assert_eq!(g.closed(t1 + RETRY_AFTER * 10).as_deref(), Some(missing));
        let mut g = Gate::new();
        g.answered(
            Some("system bus: No such file or directory"),
            Duration::ZERO,
            t0,
        );
        assert!(g.closed(t0 + RETRY_AFTER * 10).is_some());
    }

    #[test]
    fn only_the_hook_and_motion_threads_are_time_critical() {
        for name in ["capture", "motion out", "motion in"] {
            assert!(is_time_critical(name), "{name}");
        }
        for name in ["inject", "libei", "motion", "prio-test", ""] {
            assert!(!is_time_critical(name), "{name}");
        }
    }

    #[test]
    fn encode_and_decode_agree() {
        let threads = [
            ("capture", PrioOutcome::Realtime { priority: 10 }),
            (
                "motion in",
                PrioOutcome::Nice {
                    nice: -15,
                    via: Via::Rtkit,
                    refused: "rtkit: a|b=c\td".into(),
                },
            ),
            (
                "inject",
                PrioOutcome::Nice {
                    nice: -5,
                    via: Via::Setpriority,
                    refused: String::new(),
                },
            ),
            ("motion out", PrioOutcome::Highest),
            ("libei", PrioOutcome::UserInteractive),
            ("motion in", PrioOutcome::TimeCritical),
            (
                "x",
                PrioOutcome::Normal {
                    reason: "two\nlines".into(),
                },
            ),
        ];
        let line = encode(&threads);
        assert!(!line.contains('\n'), "{line:?}");
        let back = decode(&line);
        assert_eq!(back.len(), threads.len());
        assert_eq!(
            back[0],
            ("capture".into(), PrioOutcome::Realtime { priority: 10 })
        );
        assert_eq!(
            back[1].1,
            PrioOutcome::Nice {
                nice: -15,
                via: Via::Rtkit,
                refused: "rtkit: a b c d".into()
            }
        );
        assert_eq!(back[2].1, threads[2].1);
        assert_eq!(back[3].1, PrioOutcome::Highest);
        assert_eq!(back[4].1, PrioOutcome::UserInteractive);
        assert_eq!(back[5].1, PrioOutcome::TimeCritical);
        assert_eq!(
            back[6].1,
            PrioOutcome::Normal {
                reason: "two lines".into()
            }
        );
        assert!(decode("").is_empty());
        assert!(decode("a=what|1\tb=rt|x").is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_lowered_thread_is_below_the_others_and_never_raised_by_it() {
        // SAFETY: plain system calls; 0 is the calling thread.
        let nice = || unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
        let before = nice();
        let lowered = move |first: i32| {
            let t = std::thread::spawn(move || {
                // SAFETY: as above.
                unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, first) };
                lower_current_thread();
                nice()
            });
            t.join().unwrap()
        };
        assert_eq!(lowered(before), LOW_NICE.max(before));
        assert_eq!(lowered(19), 19);
        assert_eq!(nice(), before, "only the thread that asked");
    }

    #[test]
    fn a_thread_is_listed_while_it_runs_and_raised_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            let first = raise_current_thread("prio-test");
            let again = raise_current_thread("prio-test-again");
            tx.send((first, again)).unwrap();
            let _ = go_rx.recv();
        });
        let (first, again) = rx.recv().unwrap();
        assert_eq!(first, again);
        let listed = threads();
        assert!(
            listed.iter().any(|(n, o)| *n == "prio-test" && *o == first),
            "{listed:?}"
        );
        assert!(!listed.iter().any(|(n, _)| *n == "prio-test-again"));
        drop(go_tx);
        t.join().unwrap();
        assert!(!threads().iter().any(|(n, _)| *n == "prio-test"));
    }
}
