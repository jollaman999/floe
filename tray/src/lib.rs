//! The tray icon of a running server or client: a dot on the icon and the
//! first menu line tell the link state and the current motion rate, the next
//! line who is on the other end, and Quit asks the server or client to let go
//! of the input and return (see [`Status::request_quit`]) and sets the exit
//! flag given to [`spawn`], so the program ends even while the server or
//! client is being started again with new settings.
//!
//! Linux shows a StatusNotifierItem (KDE, GNOME with the AppIndicator
//! extension, XFCE and others), Windows a notification area icon, macOS an
//! item in the menu bar. The tray reads the shared [`Status`] once a second.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use proto::status::{Failure, LinkState, Mismatch, Rate, Snapshot, Status};

pub mod icon;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "linux")]
mod sni;
#[cfg(windows)]
mod windows;

/// For the macOS test and example only: the program's main thread runs
/// `server::pump_main`.
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use mac::probe as menu_bar;

#[cfg(windows)]
pub use windows::balloon;

pub const APP_NAME: &str = "Floe";

/// How often the tray reads the status.
pub const REFRESH: Duration = Duration::from_secs(1);

/// How often, and how many times, an icon that could not be put there at the
/// start is tried again ([`may_open_later`]).
const OPEN_AGAIN: (Duration, usize) = (Duration::from_secs(5), 12);
/// The first menu line is cut to this many characters (long errors).
const LINE_MAX: usize = 100;

/// The most characters of what the system said that the menu's failure line
/// shows: the menu stays narrow, and the info window shows it whole.
const WHY_MAX: usize = 40;

/// Which program the tray belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Server,
    Client,
}

/// The state dot on the icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dot {
    Green,
    Gray,
    Red,
}

/// What the tray shows, made from a [`Snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub dot: Dot,
    /// First menu line: state and rate, or the error.
    pub status_line: String,
    /// Second menu line: the other end, when known.
    pub peer_line: Option<String>,
    pub tooltip: String,
    /// The entry that updates Floe, when a newer one is out
    /// ([`offer_update`]).
    pub update: Option<String>,
}

fn cut(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

impl View {
    pub fn new(role: Role, s: &Snapshot) -> View {
        View {
            update: lock(&UPDATE).as_ref().map(|(text, _)| text.clone()),
            ..View::with_labels(role, s, label, WHY_MAX)
        }
    }

    /// [`View::new`] in `labels` (see [`LABEL_COUNT`]) rather than the
    /// tray's words: another window, in its own language.
    pub fn in_labels(role: Role, s: &Snapshot, labels: &[String; LABEL_COUNT]) -> View {
        View::with_labels(role, s, |i| labels[i].clone(), LINE_MAX)
    }

    /// `why_max`: the most characters of what the system said that a
    /// failure line shows.
    fn with_labels(
        role: Role,
        s: &Snapshot,
        label: impl Fn(usize) -> String,
        why_max: usize,
    ) -> View {
        let peer = &proto::plain(&s.peer, usize::MAX);
        let dot = match s.state {
            _ if s.mismatch.is_some() => Dot::Red,
            LinkState::Connected => Dot::Green,
            LinkState::Waiting | LinkState::Connecting => Dot::Gray,
            LinkState::Error => Dot::Red,
        };
        let status_line = match (&s.mismatch, s.state) {
            (Some(Mismatch { peer, .. }), _) => cut(&label(9).replace("{peer}", peer), LINE_MAX),
            (None, LinkState::Connected) => match s.rate {
                Rate::Live(hz) => format!("{} · {hz} Hz", label(3)),
                Rate::Last(hz) => format!("{} · {} {hz} Hz", label(3), label(4)),
                Rate::Unknown => label(3),
            },
            (None, LinkState::Waiting) => label(5),
            (None, LinkState::Connecting) => format!("{} {peer}…", label(6)),
            (None, LinkState::Error) => match failure_label(s.failure) {
                Some(i) => cut(&label(i).replace("{peer}", peer), LINE_MAX),
                None => match proto::status::cannot_connect_why(&s.error, &s.peer) {
                    // What the system said, after words of the language.
                    Some(why) if !s.peer.is_empty() => cut(
                        &label(CANNOT_CONNECT)
                            .replace("{peer}", peer)
                            .replace("{why}", &cut(why, why_max)),
                        LINE_MAX,
                    ),
                    _ => cut(&s.error, LINE_MAX),
                },
            },
        };
        let peer_line = match (role, s.state) {
            (_, LinkState::Connecting) => None,
            _ if peer.is_empty() || status_line.contains(peer.as_str()) => None,
            (Role::Server, _) => Some(format!("{}: {peer}", label(7))),
            (Role::Client, _) => Some(format!("{}: {peer}", label(8))),
        };
        let name = match role {
            Role::Server => "Floe server",
            Role::Client => "Floe client",
        };
        View {
            dot,
            tooltip: format!("{name} · {status_line}"),
            status_line,
            peer_line,
            update: None,
        }
    }
}

/// The menu from top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", windows, target_os = "macos")),
    allow(dead_code)
)]
pub(crate) enum Entry {
    /// A line of text that cannot be clicked.
    Line(String),
    Separator,
    /// Opens the settings window.
    Settings,
    /// Opens the info window.
    Info,
    /// Updates Floe ([`offer_update`]): its text.
    Update(String),
    Quit,
}

/// What the update entry does.
type OnUpdate = Arc<dyn Fn() + Send + Sync>;

/// The update entry's text and what it does, while a newer Floe is out.
static UPDATE: std::sync::Mutex<Option<(String, OnUpdate)>> = std::sync::Mutex::new(None);

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Puts an entry reading `text` in the menu, above Settings, that calls
/// `on_press`. The menu shows it within [`REFRESH`].
pub fn offer_update(text: String, on_press: impl Fn() + Send + Sync + 'static) {
    *lock(&UPDATE) = Some((text, Arc::new(on_press)));
}

/// Takes the entry of [`offer_update`] away.
pub fn withdraw_update() {
    *lock(&UPDATE) = None;
}

/// The update entry was chosen.
#[cfg_attr(
    not(any(target_os = "linux", windows, target_os = "macos")),
    allow(dead_code)
)]
pub(crate) fn press_update() {
    let f = lock(&UPDATE).as_ref().map(|(_, f)| f.clone());
    match f {
        Some(f) => f(),
        None => open_info(),
    }
}

/// Starts this program again with `args`, a window of its own. Waited for on
/// a thread, so it leaves no zombie behind when it is closed.
fn open_window(args: &[String]) -> std::io::Result<()> {
    let mut child = proto::child::spawn(
        std::process::Command::new(proto::exe::current_exe()?)
            .args(args)
            .stdin(std::process::Stdio::null()),
    )?;
    let _ = std::thread::Builder::new()
        .name("window".into())
        .spawn(move || child.wait());
    Ok(())
}

/// Starts this program again as `floe info`, the info window.
pub fn open_info() {
    if let Err(e) = open_window(&["info".into()]) {
        eprintln!("floe: opening the info window: {e}");
    }
}

/// Starts this program again as `floe settings`, the settings window.
pub fn open_settings() {
    // With the command and options this one runs with, so the window shows
    // what runs.
    let mut args = vec!["settings".to_owned()];
    args.extend(settings_args(std::env::args().skip(1)));
    if let Err(e) = open_window(&args) {
        eprintln!("floe: opening the settings window: {e}");
    }
}

/// The options of this program passed on to the settings window: not
/// `--verbose`, and not `--secret` with its value, which a command line shows
/// to every user of the computer (`ps`, Task Manager), nor `--secret-file`,
/// which the window could not read again from the standard input or a pipe.
#[cfg_attr(
    not(any(target_os = "linux", windows, target_os = "macos")),
    allow(dead_code)
)]
fn settings_args(args: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut args = args.into_iter();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--verbose" => {}
            "--secret" | "--secret-file" => {
                args.next();
            }
            _ if a.starts_with("--secret=") => {}
            _ => out.push(a),
        }
    }
    out
}

#[cfg_attr(
    not(any(target_os = "linux", windows, target_os = "macos")),
    allow(dead_code)
)]
pub(crate) fn menu(view: &View) -> Vec<Entry> {
    let mut entries = vec![Entry::Line(view.status_line.clone())];
    if let Some(p) = &view.peer_line {
        entries.push(Entry::Line(p.clone()));
    }
    entries.push(Entry::Separator);
    entries.extend(view.update.clone().map(Entry::Update));
    entries.extend([Entry::Settings, Entry::Info, Entry::Quit]);
    entries
}

/// A change to a shown menu, made in place so that a menu open at the time
/// shows it too.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) enum Edit {
    /// The line at this index says this now.
    Retitle(usize, String),
    /// A new line at this index.
    Insert(usize, String),
    /// The entry at this index goes.
    Remove(usize),
}

/// The edits, in order, that turn the menu `old` into `new`; None when they
/// differ below their lines at the top, and the menu is to be made anew.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn edits(old: &[Entry], new: &[Entry]) -> Option<Vec<Edit>> {
    let lines = |m: &[Entry]| m.iter().take_while(|e| matches!(e, Entry::Line(_))).count();
    let (had, has) = (lines(old), lines(new));
    if old[had..] != new[has..] {
        return None;
    }
    let mut out = Vec::new();
    for (i, (was, is)) in old.iter().zip(new).take(had.min(has)).enumerate() {
        if let (true, Entry::Line(s)) = (was != is, is) {
            out.push(Edit::Retitle(i, s.clone()));
        }
    }
    for (i, is) in new.iter().enumerate().take(has).skip(had) {
        if let Entry::Line(s) = is {
            out.push(Edit::Insert(i, s.clone()));
        }
    }
    out.extend((has..had).map(|_| Edit::Remove(has)));
    Some(out)
}

enum Backend {
    #[cfg(target_os = "linux")]
    Sni(sni::Handle),
    #[cfg(windows)]
    Windows(windows::Handle),
    #[cfg(target_os = "macos")]
    Mac(mac::Handle),
}

impl Backend {
    fn update(&self, view: View) {
        match self {
            #[cfg(target_os = "linux")]
            Backend::Sni(h) => h.update(view),
            #[cfg(windows)]
            Backend::Windows(h) => h.update(view),
            #[cfg(target_os = "macos")]
            Backend::Mac(h) => h.update(view),
            // No backend here: `open` fails, so there is never one.
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            _ => drop(view),
        }
    }
}

/// A shown tray icon. Dropping it removes the icon.
pub struct Tray {
    /// Dropped to wake the refresher and end it.
    stop: Option<mpsc::Sender<()>>,
    refresher: Option<JoinHandle<()>>,
}

impl Drop for Tray {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.refresher.take() {
            let _ = t.join();
        }
    }
}

static ON_QUIT: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();

/// Has Quit in the menu call `f` as well, first; once per process, before
/// [`spawn`].
pub fn on_quit(f: impl Fn() + Send + Sync + 'static) {
    let _ = ON_QUIT.set(Box::new(f));
}

/// What Quit in the menu does: marks that the program is to end, then asks
/// the server or client to let go of the input and return. The mark comes
/// first, so whoever sees the request sees the mark too.
#[derive(Clone)]
#[cfg_attr(
    not(any(target_os = "linux", windows, target_os = "macos")),
    allow(dead_code)
)]
pub(crate) struct Quit {
    status: Arc<Status>,
    exit: Arc<AtomicBool>,
}

impl Quit {
    #[cfg_attr(
        not(any(target_os = "linux", windows, target_os = "macos")),
        allow(dead_code)
    )]
    pub(crate) fn quit(&self) {
        if let Some(f) = ON_QUIT.get() {
            f();
        }
        self.exit.store(true, Ordering::Release);
        self.status.request_quit();
    }
}

#[cfg(target_os = "linux")]
fn open(view: View, quit: Quit) -> Result<Backend, String> {
    sni::spawn(view, quit).map(Backend::Sni)
}

/// Whether an icon that could not be put there may be a little later: on
/// Linux where there is a session bus, as the panel may have gone away (it
/// restarted) while the icon was being put in it.
fn may_open_later() -> bool {
    #[cfg(target_os = "linux")]
    return proto::bus::Connection::session().is_ok();
    #[cfg(not(target_os = "linux"))]
    false
}

#[cfg(windows)]
fn open(view: View, quit: Quit) -> Result<Backend, String> {
    windows::spawn(view, quit).map(Backend::Windows)
}

#[cfg(target_os = "macos")]
fn open(view: View, quit: Quit) -> Result<Backend, String> {
    mac::spawn(view, quit).map(Backend::Mac)
}

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
fn open(_view: View, _quit: Quit) -> Result<Backend, String> {
    Err("no tray on this platform".into())
}

/// The label that says `f`, in the user's language, if one does.
pub fn failure_label(f: Failure) -> Option<usize> {
    Some(match f {
        Failure::Other => return None,
        Failure::ServerChanged => 10,
        Failure::Refused => 11,
        Failure::TimedOut => 12,
        Failure::Unreachable => 13,
        Failure::Closed => 14,
        Failure::SecretMismatch => 15,
        Failure::NotFloe => 16,
        Failure::NeedsAccess => 17,
        Failure::NeedsAccessInput => 18,
        Failure::PortForbidden => 20,
    })
}

/// The label of a failure to connect without words of its own: `{why}`,
/// what the system said, stands in it, and `{peer}` if it names the server.
pub const CANNOT_CONNECT: usize = 19;

/// Shows the tray icon for `role`, or says why it cannot.
/// The tray's words, in this order: Settings, About Floe, Quit, Connected,
/// last, Waiting for the client, Connecting to, Client, Server, the line for
/// a peer refused for another version, `{peer}` standing for it, what a
/// client shows when its server's identity changed, and when it cannot
/// connect, short, the server being on the line under it: refused, no
/// answer, unreachable, closed, another secret, not Floe; on macOS, waiting
/// for Accessibility (a client) and for Input Monitoring too (a server); and
/// any other failure to connect, `{why}` standing for what the system said
/// (`{peer}`, if a label has it, stands for the server); and for a server,
/// that the system does not let it use its port.
pub const LABEL_COUNT: usize = 21;
const ENGLISH: [&str; LABEL_COUNT] = [
    "Settings",
    "About Floe",
    "Quit",
    "Connected",
    "last",
    "Waiting for the client",
    "Connecting to",
    "Client",
    "Server",
    "Floe at {peer} is another version",
    "The server's identity changed: pair again",
    "Cannot connect (refused)",
    "Cannot connect (no answer)",
    "Cannot connect (unreachable)",
    "Cannot connect (closed while connecting)",
    "The secret differs from the server's: copy it from the server again",
    "Cannot connect (not a Floe server)",
    "Waiting for Accessibility: allow Floe (or the terminal it runs in) under System \
     Settings > Privacy & Security > Accessibility; it goes on by itself",
    "Waiting for Accessibility: allow Floe (or the terminal it runs in) under System \
     Settings > Privacy & Security > Accessibility, and Input Monitoring too; it goes on by \
     itself",
    "Cannot connect ({why})",
    "The system does not let Floe use its port: ask its administrator",
];

static LABELS: std::sync::OnceLock<[String; LABEL_COUNT]> = std::sync::OnceLock::new();

/// The tray's words in the user's language; English unless set before
/// [`spawn`].
pub fn set_labels(labels: [String; LABEL_COUNT]) {
    let _ = LABELS.set(labels);
}

pub(crate) fn label(i: usize) -> String {
    LABELS
        .get()
        .map(|l| l[i].clone())
        .unwrap_or_else(|| ENGLISH[i].to_string())
}

/// Shows the tray icon. Quit in its menu sets `exit` and asks `status` to quit.
/// On macOS it is called on the main thread, which then runs an AppKit event
/// loop (`server::pump_main`): the menu bar item is made there at once, and
/// its changes wait for that loop.
pub fn spawn(role: Role, status: Arc<Status>, exit: Arc<AtomicBool>) -> Result<Tray, String> {
    let mut view = View::new(role, &status.snapshot());
    let quit = Quit {
        status: status.clone(),
        exit,
    };
    let mut backend = match open(view.clone(), quit.clone()) {
        Ok(b) => Some(b),
        Err(e) if may_open_later() => {
            proto::logln!("floe: no tray icon yet: {e}; trying again");
            None
        }
        Err(e) => return Err(e),
    };
    let (stop, stopped) = mpsc::channel::<()>();
    let refresher = thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            let (again, mut left) = OPEN_AGAIN;
            while backend.is_none() && left > 0 {
                if stopped.recv_timeout(again) != Err(mpsc::RecvTimeoutError::Timeout) {
                    return;
                }
                left -= 1;
                view = View::new(role, &status.snapshot());
                match open(view.clone(), quit.clone()) {
                    Ok(b) => backend = Some(b),
                    Err(e) if left == 0 => proto::logln!("floe: no tray icon: {e}"),
                    Err(_) => {}
                }
            }
            let Some(backend) = backend else { return };
            while stopped.recv_timeout(REFRESH) == Err(mpsc::RecvTimeoutError::Timeout) {
                let next = View::new(role, &status.snapshot());
                if next != view {
                    view = next;
                    backend.update(view.clone());
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Tray {
        stop: Some(stop),
        refresher: Some(refresher),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The window is this test program here, which finds no test to run by
    /// that name and ends.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_window_that_was_closed_leaves_no_zombie() {
        use std::time::{Duration, Instant};
        // The children of this process that run this program, zombies too.
        let windows = || {
            let own = std::fs::read_to_string("/proc/self/comm").unwrap();
            let parent = format!("PPid:\t{}", std::process::id());
            std::fs::read_dir("/proc")
                .unwrap()
                .filter_map(|e| std::fs::read_to_string(e.ok()?.path().join("status")).ok())
                .filter(|s| s.lines().any(|l| l == parent))
                .filter(|s| s.lines().next() == Some(&format!("Name:\t{}", own.trim_end())))
                .count()
        };
        for _ in 0..3 {
            open_info();
        }
        let end = Instant::now() + Duration::from_secs(10);
        while windows() > 0 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(windows(), 0, "left behind");
    }

    #[test]
    fn the_secret_is_not_passed_to_the_settings_window() {
        let args = |a: &[&str]| settings_args(a.iter().map(|s| s.to_string()));
        assert_eq!(
            args(&[
                "server",
                "--secret",
                "abcde-fghjk-mnpqr-stuvw-xyz23-45678",
                "--side",
                "left",
                "--verbose",
            ]),
            ["server", "--side", "left"]
        );
        assert_eq!(
            args(&["client", "--server", "h", "--secret=x", "--name", "n"]),
            ["client", "--server", "h", "--name", "n"]
        );
        assert_eq!(args(&["client", "--secret"]), ["client"]);
        assert_eq!(
            args(&["client", "--secret-file", "-", "--name", "n"]),
            ["client", "--name", "n"]
        );
        assert_eq!(args(&[]), Vec::<String>::new());
    }

    fn snap(state: LinkState, peer: &str, error: &str, rate: Rate) -> Snapshot {
        Snapshot {
            state,
            peer: peer.into(),
            error: error.into(),
            failure: Failure::Other,
            rate,
            mismatch: None,
            peer_apps: Vec::new(),
        }
    }

    #[test]
    fn the_name_of_a_client_stays_on_its_line_and_turns_nothing_around() {
        let line = |name: &str| {
            let s = snap(LinkState::Connected, name, "", Rate::Unknown);
            View::new(Role::Server, &s).peer_line.unwrap()
        };
        assert_eq!(line("a\nQuit\u{202e}x\u{2028}y"), "Client: a Quit x y");
        for name in ["거실 노트북 🐧", "desk, my tablet"] {
            assert_eq!(line(name), format!("Client: {name}"));
        }
    }

    #[test]
    fn the_server_shows_the_client_and_the_rate() {
        let v = View::new(
            Role::Server,
            &snap(LinkState::Waiting, "", "", Rate::Unknown),
        );
        assert_eq!(v.dot, Dot::Gray);
        assert_eq!(v.status_line, "Waiting for the client");
        assert_eq!(v.peer_line, None);
        assert_eq!(v.tooltip, "Floe server · Waiting for the client");
        assert_eq!(
            menu(&v),
            [
                Entry::Line("Waiting for the client".into()),
                Entry::Separator,
                Entry::Settings,
                Entry::Info,
                Entry::Quit
            ]
        );

        let s = snap(
            LinkState::Connected,
            "desk (10.0.0.2)",
            "",
            Rate::Live(1240),
        );
        let v = View::new(Role::Server, &s);
        assert_eq!(v.dot, Dot::Green);
        assert_eq!(v.status_line, "Connected · 1240 Hz");
        assert_eq!(v.peer_line.as_deref(), Some("Client: desk (10.0.0.2)"));
        assert_eq!(
            menu(&v),
            [
                Entry::Line("Connected · 1240 Hz".into()),
                Entry::Line("Client: desk (10.0.0.2)".into()),
                Entry::Separator,
                Entry::Settings,
                Entry::Info,
                Entry::Quit
            ]
        );
        let v = View::new(
            Role::Server,
            &Snapshot {
                rate: Rate::Last(1240),
                ..s.clone()
            },
        );
        assert_eq!(v.status_line, "Connected · last 1240 Hz");
        let v = View::new(
            Role::Server,
            &Snapshot {
                rate: Rate::Unknown,
                ..s
            },
        );
        assert_eq!(v.status_line, "Connected");
    }

    #[test]
    fn the_client_shows_where_it_connects_and_why_it_cannot() {
        let v = View::new(
            Role::Client,
            &snap(LinkState::Connecting, "10.0.0.1:24900", "", Rate::Unknown),
        );
        assert_eq!(v.dot, Dot::Gray);
        assert_eq!(v.status_line, "Connecting to 10.0.0.1:24900…");
        assert_eq!(v.peer_line, None);

        let long = format!("Cannot connect to 10.0.0.1:24900: {}", "x".repeat(200));
        let v = View::new(
            Role::Client,
            &snap(LinkState::Error, "10.0.0.1:24900", &long, Rate::Unknown),
        );
        assert_eq!(v.dot, Dot::Red);
        // What the system said, cut short: the menu stays narrow.
        assert_eq!(
            v.status_line,
            format!("Cannot connect ({}…)", "x".repeat(WHY_MAX - 1))
        );
        assert_eq!(v.peer_line.as_deref(), Some("Server: 10.0.0.1:24900"));

        let v = View::new(
            Role::Client,
            &snap(LinkState::Connected, "10.0.0.1:24900", "", Rate::Live(8000)),
        );
        assert_eq!(v.status_line, "Connected · 8000 Hz");
        assert_eq!(v.tooltip, "Floe client · Connected · 8000 Hz");

        // The server's identity changed: the words, not the error text.
        let s = Snapshot {
            failure: Failure::ServerChanged,
            ..snap(LinkState::Error, "10.0.0.1:24900", &long, Rate::Unknown)
        };
        let v = View::new(Role::Client, &s);
        assert_eq!(v.dot, Dot::Red);
        assert_eq!(v.status_line, "The server's identity changed: pair again");
        assert!(v.status_line.chars().count() <= LINE_MAX);
    }

    #[test]
    fn common_failures_are_said_in_words_with_the_server() {
        let s = |failure| Snapshot {
            failure,
            ..snap(
                LinkState::Error,
                "10.0.0.1:24900",
                "Cannot connect to 10.0.0.1:24900: i/o error: Connection refused (os error 111)",
                Rate::Unknown,
            )
        };
        let line = |f| View::new(Role::Client, &s(f)).status_line;
        assert_eq!(line(Failure::Refused), "Cannot connect (refused)");
        assert_eq!(
            line(Failure::SecretMismatch),
            "The secret differs from the server's: copy it from the server again"
        );
        assert_eq!(
            line(Failure::Other),
            "Cannot connect (i/o error: Connection refused (os error…)"
        );
        // Each its own label, and every label in use.
        let all = [
            Failure::ServerChanged,
            Failure::Refused,
            Failure::TimedOut,
            Failure::Unreachable,
            Failure::Closed,
            Failure::SecretMismatch,
            Failure::NotFloe,
            Failure::NeedsAccess,
            Failure::NeedsAccessInput,
            Failure::PortForbidden,
        ];
        let mut used: Vec<usize> = all.iter().filter_map(|&f| failure_label(f)).collect();
        used.push(CANNOT_CONNECT);
        used.sort();
        assert_eq!(used, (10..LABEL_COUNT).collect::<Vec<_>>());
        for f in all {
            assert!(!line(f).contains('{'), "{f:?}");
        }
        // The server under the line only when the line does not name it.
        let peer = |f| View::new(Role::Client, &s(f)).peer_line;
        assert_eq!(
            peer(Failure::Refused).as_deref(),
            Some("Server: 10.0.0.1:24900")
        );
        assert_eq!(
            peer(Failure::Other).as_deref(),
            Some("Server: 10.0.0.1:24900")
        );
        assert_eq!(
            peer(Failure::SecretMismatch).as_deref(),
            Some("Server: 10.0.0.1:24900")
        );
    }

    #[test]
    fn another_windows_words_can_be_given() {
        let words: [String; LABEL_COUNT] = std::array::from_fn(|i| format!("w{i}"));
        let s = snap(LinkState::Connected, "10.0.0.1:24900", "", Rate::Last(500));
        let v = View::in_labels(Role::Client, &s, &words);
        assert_eq!(v.status_line, "w3 · w4 500 Hz");
        assert_eq!(v.peer_line.as_deref(), Some("w8: 10.0.0.1:24900"));
        let v = View::in_labels(
            Role::Server,
            &snap(LinkState::Waiting, "", "", Rate::Unknown),
            &words,
        );
        assert_eq!(v.status_line, "w5");
        // The tray's own words are not changed by it.
        assert_eq!(
            View::new(Role::Server, &s).status_line,
            "Connected · last 500 Hz"
        );
    }

    /// `edits` applied to `old`, as the macOS menu applies them.
    fn edited(old: &[Entry], new: &[Entry]) -> Option<Vec<Entry>> {
        let mut m = old.to_vec();
        for e in edits(old, new)? {
            match e {
                Edit::Retitle(i, s) => m[i] = Entry::Line(s),
                Edit::Insert(i, s) => m.insert(i, Entry::Line(s)),
                Edit::Remove(i) => {
                    m.remove(i);
                }
            }
        }
        Some(m)
    }

    #[test]
    fn a_newer_floe_puts_its_entry_above_settings_and_the_menu_is_made_anew() {
        let view = |update: Option<&str>| View {
            dot: Dot::Gray,
            status_line: "Waiting".into(),
            peer_line: None,
            tooltip: String::new(),
            update: update.map(Into::into),
        };
        let with = menu(&view(Some("Update to Floe 9.9.9")));
        assert_eq!(
            with,
            [
                Entry::Line("Waiting".into()),
                Entry::Separator,
                Entry::Update("Update to Floe 9.9.9".into()),
                Entry::Settings,
                Entry::Info,
                Entry::Quit
            ]
        );
        let without = menu(&view(None));
        assert!(!without.iter().any(|e| matches!(e, Entry::Update(_))));
        // Below the lines: not changed in place.
        assert_eq!(edits(&without, &with), None);
        assert_eq!(edits(&with, &without), None);
    }

    #[test]
    fn a_shown_menu_is_changed_in_place() {
        let view = |status: &str, peer: Option<&str>| View {
            dot: Dot::Gray,
            status_line: status.into(),
            peer_line: peer.map(Into::into),
            tooltip: String::new(),
            update: None,
        };
        let waiting = menu(&view("Waiting", None));
        let connected = menu(&view("Connected", Some("Client: desk")));
        let other = menu(&view("Connected", Some("Client: lap")));
        assert_eq!(edits(&waiting, &waiting), Some(vec![]));
        assert_eq!(
            edits(&waiting, &connected),
            Some(vec![
                Edit::Retitle(0, "Connected".into()),
                Edit::Insert(1, "Client: desk".into())
            ])
        );
        assert_eq!(
            edits(&connected, &waiting),
            Some(vec![Edit::Retitle(0, "Waiting".into()), Edit::Remove(1)])
        );
        assert_eq!(
            edits(&connected, &other),
            Some(vec![Edit::Retitle(1, "Client: lap".into())])
        );
        // Lines coming and going all at once.
        let tail = [Entry::Separator, Entry::Settings, Entry::Info, Entry::Quit];
        let bare = tail.to_vec();
        let two = [
            vec![Entry::Line("a".into()), Entry::Line("b".into())],
            bare.clone(),
        ]
        .concat();
        assert_eq!(
            edits(&bare, &two),
            Some(vec![
                Edit::Insert(0, "a".into()),
                Edit::Insert(1, "b".into())
            ])
        );
        assert_eq!(
            edits(&two, &bare),
            Some(vec![Edit::Remove(0), Edit::Remove(0)])
        );
        for old in [&waiting, &connected, &other, &bare, &two] {
            for new in [&waiting, &connected, &other, &bare, &two] {
                assert_eq!(edited(old, new).as_ref(), Some(new), "{old:?} -> {new:?}");
            }
        }
        // Anything but the lines differs: the menu is made anew.
        let mut short = waiting.clone();
        short.pop();
        assert_eq!(edits(&waiting, &short), None);
        assert_eq!(edits(&short, &waiting), None);
    }

    #[test]
    fn a_peer_of_another_version_shows_as_an_error() {
        let s = Snapshot {
            mismatch: Some(Mismatch {
                peer: "10.0.0.2".into(),
                theirs: 5,
            }),
            ..snap(LinkState::Connected, "desk", "", Rate::Live(1000))
        };
        let v = View::new(Role::Server, &s);
        assert_eq!(v.dot, Dot::Red);
        assert_eq!(v.status_line, "Floe at 10.0.0.2 is another version");
        assert_eq!(v.peer_line.as_deref(), Some("Client: desk"));
        assert_eq!(
            v.tooltip,
            "Floe server · Floe at 10.0.0.2 is another version"
        );
    }
}
