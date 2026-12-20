//! `floe install` and `floe uninstall`: the program in a fixed place, started
//! at login as the server or the client (a launch agent on macOS), an entry in
//! the app menu (Linux and Windows), and on a Windows server the firewall
//! rules (asked for once through UAC).
//!
//! On macOS the fixed place is the app bundle `~/Applications/Floe.app`:
//! notifications with buttons are only for a program in a bundle. Installed
//! from Floe.app, the bundle is copied as it is, signature and all; from the
//! program alone, the release's Floe.app of its version is downloaded when it
//! is that release's program, else the bundle is made around it. Floe 0.1 installed the
//! program alone as `~/.local/bin/floe`: install and the first start of a
//! newer Floe from there move it into the bundle ([`move_old_install`]).

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::process::Command;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crate::config;

/// A copy of Floe that a package manager put in place and keeps up to date:
/// Install leaves the program where it is and only starts it at login, and
/// updates come from that package manager.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
pub struct Managed {
    /// The package manager, named as a user knows it.
    pub by: &'static str,
    /// The command that updates Floe there.
    pub update: &'static str,
    /// Where the program stays across updates: start at login runs it.
    pub program: PathBuf,
    /// Whether the package gives Floe its app menu entry and icon.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub has_menu: bool,
}

/// The package manager this running Floe came from, if any.
pub fn managed() -> Option<Managed> {
    managed_at(&proto::exe::current_exe().ok()?)
}

/// The package manager a Floe at `exe` came from, told by where it is:
/// a .deb or .rpm puts it in /usr, Homebrew in its Cellar, Scoop and winget
/// under their own folders.
fn managed_at(exe: &Path) -> Option<Managed> {
    let path = exe.to_string_lossy();
    // ASCII lower case keeps byte offsets, so they index `path` too.
    let lower = path.to_ascii_lowercase();
    if let Some(i) = path.find("/Cellar/floe/") {
        // <prefix>/Cellar/floe/<version>/bin/floe, linked as <prefix>/bin/floe.
        return Some(Managed {
            by: "Homebrew",
            update: "brew upgrade floe",
            program: PathBuf::from(format!("{}/bin/floe", &path[..i])),
            has_menu: false,
        });
    }
    if path.starts_with("/usr/") {
        return Some(Managed {
            by: "the system package manager",
            update: "sudo apt upgrade floe, or sudo dnf upgrade floe",
            program: exe.to_path_buf(),
            has_menu: true,
        });
    }
    const SCOOP: &str = r"\scoop\apps\floe\";
    if let Some(i) = lower.find(SCOOP) {
        // ...\scoop\apps\floe\<version>\floe.exe, kept as ...\floe\current\.
        let start = i + SCOOP.len();
        let rest = path[start..].find('\\').map_or("", |j| &path[start + j..]);
        return Some(Managed {
            by: "Scoop",
            update: "scoop update floe",
            program: PathBuf::from(format!("{}current{rest}", &path[..start])),
            has_menu: false,
        });
    }
    if lower.contains(r"\microsoft\winget\packages\") {
        return Some(Managed {
            by: "winget",
            update: "winget upgrade jollaman999.Floe",
            program: exe.to_path_buf(),
            has_menu: false,
        });
    }
    None
}

/// The program that starts at login: the package's when a package manager
/// keeps Floe, else the copy Install put in its fixed place.
#[cfg(any(target_os = "linux", windows))]
fn program() -> PathBuf {
    managed().map_or_else(paths::bin, |m| m.program)
}

/// `floe install [server|client]`: the role is the argument, or read from the
/// settings file (`side` or `client.*` keys: server; `server`: client).
pub fn install(args: &[String]) -> ExitCode {
    let role = match args.first().map(String::as_str) {
        Some(r @ ("server" | "client")) => r.to_string(),
        Some(other) => return fail(&format!("install: {other:?} is not server or client")),
        None => match role_from_file() {
            Some(r) => r.to_string(),
            None => return fail("install: say server or client (the settings file does not)"),
        },
    };
    let secure = match args.get(1..).unwrap_or_default() {
        [] => false,
        [a] if a == "--secure-desktop" && role == "client" && crate::service::available() => true,
        [a] if a == "--secure-desktop" => {
            return fail("install: --secure-desktop is for a Windows client");
        }
        [other, ..] => return fail(&format!("install: unknown option {other}")),
    };
    let (installed, started) = install_and_start(&role);
    let code = match installed {
        Ok(at) => {
            println!(
                "floe: installed at {}; it starts at login as the {role}",
                at.display()
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("install: {e}")),
    };
    match started {
        Some(Started::Now) => println!("floe: started the {role}"),
        Some(Started::Running) => println!("floe: Floe already runs here; not started again"),
        Some(Started::RunningAs(other)) => println!(
            "floe: not started now: Floe already runs here as the {other}; \
             quit it in its tray to start the {role}, or log in again"
        ),
        Some(Started::Failed(e)) => eprintln!("floe: not started now: {e}"),
        None => {}
    }
    if secure && code == ExitCode::SUCCESS {
        println!(
            "floe: asking Windows for administrator approval to let the server reach \
             the UAC prompt, the lock and logon screens and windows run as administrator"
        );
        // The client just started may still be taking the server's key.
        return match crate::service::turn_on_after(SERVER_KEY_WAIT) {
            Ok(()) => {
                println!("floe: the lock screen helper runs");
                ExitCode::SUCCESS
            }
            Err(e) => fail(&format!("install: the lock screen helper: {e}")),
        };
    }
    code
}

/// How long `install client --secure-desktop` waits for the client it
/// started to take the server's key, which the lock screen helper is given.
const SERVER_KEY_WAIT: Duration = Duration::from_secs(15);

/// What starting the installed program right after install did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Started {
    /// It runs now as the role installed.
    Now,
    /// Floe already runs here as that role (or says not as what yet).
    Running,
    /// Floe already runs here as the other role, `server` or `client`.
    RunningAs(String),
    /// It could not be started, or ended at once.
    Failed(String),
}

/// How long a running Floe is given to say its role in the status file.
const ROLE_WAIT: Duration = Duration::from_secs(2);
/// How long a started one is watched for ending at once.
const START_WATCH: Duration = Duration::from_secs(1);

/// Starts the installed program as `role` (`server` or `client`), on its
/// own: no console, no terminal, not ended with the window or command that
/// started it. Not when a server or client already runs here (it holds the
/// one-instance lock): one that is started anyway would only open the
/// settings window.
fn start(role: &str) -> Started {
    if let Some(s) = already(role, running()) {
        return s;
    }
    start_program(role)
}

/// Whether a server or client runs here: `None` if not, else its role, if
/// it says within [`ROLE_WAIT`].
fn running() -> Option<Option<String>> {
    // Taken and let go at once: the one started next takes it.
    if crate::take_lock(Duration::ZERO).is_some() {
        return None;
    }
    let until = Instant::now() + ROLE_WAIT;
    loop {
        if let Some(r) = crate::live::running_role() {
            return Some(Some(r));
        }
        if Instant::now() >= until {
            return Some(None);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// What to say instead of starting `role`, when `running` (see [`running`]).
fn already(role: &str, running: Option<Option<String>>) -> Option<Started> {
    match running? {
        Some(r) if r != role => Some(Started::RunningAs(r)),
        _ => Some(Started::Running),
    }
}

/// Starts this program, where it is (a downloaded file, say), as `role`
/// with its tray icon, on its own as [`start`] does. Not when a server or
/// client already runs here.
pub fn start_here(role: &str) -> Started {
    if let Some(s) = already(role, running()) {
        return s;
    }
    match proto::exe::current_exe() {
        Ok(exe) => spawn_detached(&exe, role),
        Err(e) => Started::Failed(e.to_string()),
    }
}

#[cfg(any(target_os = "linux", windows))]
fn start_program(role: &str) -> Started {
    spawn_detached(&program(), role)
}

/// Starts `program` as `role`: no console, no terminal, not ended with the
/// window or command that started it.
#[cfg(any(unix, windows))]
fn spawn_detached(program: &Path, role: &str) -> Started {
    use std::process::Stdio;
    let mut cmd = Command::new(program);
    // Marked as started again: its log goes on after the lines of the one
    // it replaces (Install again) instead of wiping them.
    cmd.arg(role)
        .env(crate::RESTARTED, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe extern "C" {
            fn setsid() -> i32;
        }
        // Its output goes to the log file, as when started again after a
        // settings change.
        let log = crate::live::log_path();
        if let Some(dir) = log.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let opened = fs::File::options().create(true).append(true).open(&log);
        cmd.stderr(opened.map_or_else(|_| Stdio::null(), Stdio::from));
        // A session of its own: a terminal closing does not end it.
        // SAFETY: setsid is async-signal-safe, as pre_exec requires.
        unsafe {
            cmd.pre_exec(|| {
                if setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW: no
        // console, so it writes its own log file.
        cmd.stderr(Stdio::null())
            .creation_flags(0x0000_0008 | 0x0000_0200 | 0x0800_0000);
    }
    // The settings window removes it to open through X11 on GNOME; the
    // server and client need it to see the Wayland session.
    #[cfg(target_os = "linux")]
    if let Some(w) = crate::settings_ui::hidden_wayland_display() {
        cmd.env("WAYLAND_DISPLAY", w);
    }
    let mut child = match proto::child::spawn(&mut cmd) {
        Ok(c) => c,
        Err(e) => return Started::Failed(format!("{}: {e}", program.display())),
    };
    // One that cannot start (no desktop session, say) ends within a moment.
    let until = Instant::now() + START_WATCH;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
        if let Ok(Some(s)) = child.try_wait() {
            return Started::Failed(format!(
                "it ended at once ({s}); see {}",
                crate::live::log_path().display()
            ));
        }
    }
    // Waited for on a thread of its own, so it leaves no zombie behind when
    // it ends before this process.
    let _ = std::thread::Builder::new()
        .name("started".into())
        .spawn(move || child.wait());
    Started::Now
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn start_program(_role: &str) -> Started {
    Started::Failed("not available on this system yet".into())
}

/// `floe uninstall [--purge]`: takes away what `install` made; with
/// `--purge` also the settings, received files and remembered permissions.
pub fn uninstall(args: &[String]) -> ExitCode {
    let purge = args.iter().any(|a| a == "--purge");
    let mut failed = false;
    for (what, r) in do_uninstall(purge) {
        if let Err(e) = r {
            eprintln!("floe: uninstall: {what}: {e}");
            failed = true;
        }
    }
    if failed {
        return ExitCode::FAILURE;
    }
    println!(
        "floe: uninstalled{}",
        if purge { ", settings removed" } else { "" }
    );
    ExitCode::SUCCESS
}

/// Whether Floe is installed: the program is in its fixed place, or, kept
/// by a package manager, it starts at login.
pub fn installed() -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        if managed().is_some() {
            return autostart_enabled();
        }
        #[cfg(target_os = "macos")]
        if paths::old_bin().exists() {
            return true;
        }
        paths::bin().exists()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        false
    }
}

/// Installs for `role` (`server` or `client`) and starts it: where the
/// program went, and what starting it did (none when installing failed and
/// nothing had to be started again).
pub fn run_install(role: &str) -> (Result<PathBuf, String>, Option<Started>) {
    install_and_start(role)
}

/// The first install starts the program unless Floe already runs here.
/// Installed already (install run again, after a new download, a role or a
/// port change), the running server or client is asked to quit first and
/// the program put in place is started in its stead.
fn install_and_start(role: &str) -> (Result<PathBuf, String>, Option<Started>) {
    if !installed() {
        return match do_install(role) {
            Ok(at) => (Ok(at), Some(start(role))),
            Err(e) => (Err(e), None),
        };
    }
    let stopped = stop_running();
    let installed = do_install(role);
    let started = match stopped {
        Err(e) => Some(Started::Failed(e)),
        // Started again even when installing failed: it ran before.
        Ok(s) if s.current || s.older || installed.is_ok() => Some(start_reopening(role, s.older)),
        Ok(_) => None,
    };
    (installed, started)
}

/// Starts the program put in place as `role`, closing first the settings
/// and info windows other processes have open: they run the program from
/// before. The one started opens them again ([`REOPEN_MARK`]); when it
/// cannot be started, this process does. With `older`, a Floe from before
/// 0.2.0 ran: its windows close too.
fn start_reopening(role: &str, older: bool) -> Started {
    reopening(
        crate::settings_ui::close_other_windows(older),
        config::path().map(|p| p.with_file_name(REOPEN_MARK)),
        || start_program(role),
        crate::settings_ui::reopen_now,
    )
}

/// [`start_reopening`] of the windows `closed`, the reopen mark at `mark`:
/// `start` starts the program, `open_here` opens the windows from this one.
fn reopening(
    closed: crate::settings_ui::OpenWindows,
    mark: Option<PathBuf>,
    start: impl FnOnce() -> Started,
    open_here: impl FnOnce(crate::settings_ui::OpenWindows),
) -> Started {
    let mark = mark.and_then(|m| put_reopen(&m, closed));
    let started = start();
    if started != Started::Now {
        if let Some(m) = mark {
            let _ = fs::remove_file(m);
        }
        if closed != crate::settings_ui::OpenWindows::default() {
            open_here(closed);
        }
    }
    started
}

/// Beside the settings file: the windows install run again closed, which
/// the server or client it starts opens again (`settings`, `info`).
pub const REOPEN_MARK: &str = "reopen";
/// A reopen mark written longer ago than this is from a start that did not
/// come: it opens nothing.
const REOPEN_MARK_AGE: Duration = Duration::from_secs(60);

/// Leaves the reopen mark at `mark` for `open`, when a window was: where.
fn put_reopen(mark: &Path, open: crate::settings_ui::OpenWindows) -> Option<PathBuf> {
    if open == crate::settings_ui::OpenWindows::default() {
        return None;
    }
    if let Some(dir) = mark.parent() {
        let _ = fs::create_dir_all(dir);
    }
    match fs::write(mark, open.text()) {
        Ok(()) => Some(mark.to_path_buf()),
        Err(e) => {
            eprintln!("floe: the closed windows will not open again: {e}");
            None
        }
    }
}

/// The windows install run again asked the server or client it started to
/// open again, the mark taken away as read.
pub fn take_reopen() -> crate::settings_ui::OpenWindows {
    config::path().map_or_else(Default::default, |p| {
        take_reopen_at(&p.with_file_name(REOPEN_MARK), std::time::SystemTime::now())
    })
}

/// [`take_reopen`] of the mark at `mark`, at `now`.
fn take_reopen_at(mark: &Path, now: std::time::SystemTime) -> crate::settings_ui::OpenWindows {
    let Ok(text) = fs::read_to_string(mark) else {
        return Default::default();
    };
    let fresh = fs::metadata(mark)
        .and_then(|m| m.modified())
        .is_ok_and(|t| now.duration_since(t).unwrap_or_default() < REOPEN_MARK_AGE);
    let _ = fs::remove_file(mark);
    if fresh {
        crate::settings_ui::OpenWindows::parse(text.trim())
    } else {
        Default::default()
    }
}

/// Beside the settings file: the running server or client quits without
/// starting again, as install run again starts the program it put in place.
pub const QUIT_MARK: &str = "quit";
/// How long the running one is given to quit: it looks at the settings file
/// every second and may then take a few seconds to let go of the input.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// What [`stop_running`] asked to quit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Stopped {
    /// A server or client holding the one-instance lock.
    current: bool,
    /// One of a Floe from before 0.2.0 (see `compat`).
    older: bool,
}

/// Asks the running server or client to quit and waits for it: which one
/// ran, or why it is still running. One of a Floe from before 0.2.0, which
/// holds a port in place of the lock, is asked as well (see `compat`).
fn stop_running() -> Result<Stopped, String> {
    let current = stop_lock_holder()?;
    Ok(Stopped {
        current,
        older: crate::compat::stop_older()?,
    })
}

/// [`stop_running`] for the one holding the one-instance lock.
fn stop_lock_holder() -> Result<bool, String> {
    if crate::take_lock(Duration::ZERO).is_some() {
        return Ok(false);
    }
    let path = config::path().ok_or("no settings folder: set HOME (APPDATA on Windows)")?;
    let mark = path.with_file_name(QUIT_MARK);
    let asked = (|| {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&mark, b"")?;
        // Touching the settings file makes it look, as after an update.
        fs::File::options()
            .create(true)
            .append(true)
            .open(&path)?
            .set_modified(std::time::SystemTime::now())
    })();
    if let Err(e) = asked {
        let _ = fs::remove_file(&mark);
        return Err(format!("cannot ask the running Floe to quit: {e}"));
    }
    if crate::take_lock(STOP_WAIT).is_some() {
        return Ok(true);
    }
    // Left behind, it would end the next one at its first settings change.
    let _ = fs::remove_file(&mark);
    Err("the running Floe did not quit (an older version?): \
         quit it in its tray, then start Floe again"
        .into())
}

/// Uninstalls; the first thing that could not be removed, if any.
pub fn run_uninstall(purge: bool) -> Result<(), String> {
    match do_uninstall(purge).into_iter().find(|(_, r)| r.is_err()) {
        Some((what, Err(e))) => Err(format!("{what}: {e}")),
        _ => Ok(()),
    }
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("floe: {msg}");
    ExitCode::FAILURE
}

fn role_from_file() -> Option<&'static str> {
    let (cfg, _) = config::load_keeping_secret(&config::path()?).ok()?;
    if cfg.side.is_some() || !cfg.clients.is_empty() {
        Some("server")
    } else if cfg.server.is_some() {
        Some("client")
    } else {
        None
    }
}

/// Copies this program to `to`, unless it already runs from there.
#[cfg(not(target_os = "macos"))]
fn copy_self(to: &Path) -> std::io::Result<()> {
    let me = std::env::current_exe()?;
    if fs::canonicalize(&me).ok() == fs::canonicalize(to).ok() {
        return Ok(());
    }
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    // A running copy cannot be overwritten on Windows; moving it aside can.
    let old = to.with_extension("old");
    let _ = fs::remove_file(&old);
    let _ = fs::rename(to, &old);
    fs::copy(&me, to)?;
    let _ = fs::remove_file(&old);
    Ok(())
}

/// Removes `p` if it is there.
fn remove(p: &Path) -> std::io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Removes the folder `p` and what is in it, if it is there.
fn remove_dir(p: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod paths {
    use std::path::PathBuf;

    fn home() -> PathBuf {
        std::env::var_os("HOME").map_or_else(|| PathBuf::from("."), PathBuf::from)
    }
    fn xdg(var: &str, under_home: &str) -> PathBuf {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| home().join(under_home))
    }
    #[cfg(target_os = "linux")]
    pub fn bin() -> PathBuf {
        home().join(".local/bin/floe")
    }
    /// The program in the app bundle.
    #[cfg(target_os = "macos")]
    pub fn bin() -> PathBuf {
        app().join("Contents/MacOS/floe")
    }
    /// The app bundle Floe is installed as.
    #[cfg(target_os = "macos")]
    pub fn app() -> PathBuf {
        home().join("Applications/Floe.app")
    }
    /// Where Floe 0.1 installed the program, alone.
    #[cfg(target_os = "macos")]
    pub fn old_bin() -> PathBuf {
        home().join(".local/bin/floe")
    }
    #[cfg(target_os = "linux")]
    pub fn icon() -> PathBuf {
        xdg("XDG_DATA_HOME", ".local/share").join("icons/hicolor/256x256/apps/floe.png")
    }
    #[cfg(target_os = "linux")]
    pub fn menu() -> PathBuf {
        xdg("XDG_DATA_HOME", ".local/share").join("applications/floe.desktop")
    }
    #[cfg(target_os = "linux")]
    pub fn autostart() -> PathBuf {
        xdg("XDG_CONFIG_HOME", ".config").join("autostart/floe.desktop")
    }
    /// The launch agent that starts Floe at login.
    #[cfg(target_os = "macos")]
    pub fn agent() -> PathBuf {
        home()
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", super::AGENT_LABEL))
    }
    pub fn state() -> PathBuf {
        xdg("XDG_STATE_HOME", ".local/state").join("floe")
    }
    pub fn cache() -> PathBuf {
        xdg("XDG_CACHE_HOME", ".cache").join("floe")
    }
}

/// A desktop entry that runs `floe ROLE`.
#[cfg(target_os = "linux")]
fn desktop_entry(bin: &Path, role: &str, autostart: bool) -> String {
    let mut s = format!(
        "[Desktop Entry]\nType=Application\nName=Floe\nComment=Share one mouse and keyboard between computers ({role})\nExec=\"{}\" {role}\nIcon=floe\nTerminal=false\nCategories=Utility;\nStartupWMClass=floe\n",
        bin.display()
    );
    if autostart {
        s.push_str("X-GNOME-Autostart-enabled=true\n");
    }
    s
}

/// Whether Floe starts at login.
#[cfg(target_os = "linux")]
pub fn autostart_enabled() -> bool {
    paths::autostart().exists()
}

/// Makes Floe start at login as `role`, or not.
#[cfg(target_os = "linux")]
pub fn set_autostart(role: &str, on: bool) -> Result<(), String> {
    let path = paths::autostart();
    if !on {
        return remove(&path).map_err(|e| format!("autostart entry: {e}"));
    }
    let bin = match managed() {
        Some(m) => m.program,
        None if paths::bin().exists() => paths::bin(),
        None => std::env::current_exe().map_err(|e| e.to_string())?,
    };
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(|e| format!("autostart folder: {e}"))?;
    }
    fs::write(&path, desktop_entry(&bin, role, true)).map_err(|e| format!("autostart entry: {e}"))
}

/// Makes the desktop see an icon just written under an icon theme folder that
/// has a cache (`icon-theme.cache`, often left by other programs): a cache
/// without the icon hides it and the dock shows a generic one. The cache is
/// rebuilt, or without the tool marked out of date by touching the folder.
#[cfg(target_os = "linux")]
fn refresh_icon_cache(icon: &Path) {
    // .../hicolor/256x256/apps/floe.png
    let Some(theme) = icon.ancestors().nth(3) else {
        return;
    };
    if !theme.join("icon-theme.cache").exists() {
        return;
    }
    let rebuilt = proto::child::spawn(
        Command::new("gtk-update-icon-cache")
            .args(["--force", "--ignore-theme-index", "--quiet"])
            .arg(theme),
    )
    .and_then(|mut c| c.wait())
    .is_ok_and(|s| s.success());
    if !rebuilt && let Ok(dir) = fs::File::open(theme) {
        let _ = dir.set_modified(std::time::SystemTime::now());
    }
}

/// Gives the windows their icon in the dock before Floe is installed: a
/// hidden menu entry named after the windows' class, and the icon.
#[cfg(target_os = "linux")]
pub fn ensure_window_icon() {
    // A user entry of the same name would hide the package's menu entry.
    if managed().is_some_and(|m| m.has_menu) {
        return;
    }
    let menu = paths::menu();
    let icon = paths::icon();
    if menu.exists() && icon.exists() {
        refresh_icon_cache(&icon);
        return;
    }
    let bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("floe"));
    let entry = desktop_entry(&bin, "settings", false) + "NoDisplay=true\n";
    let _ = icon.parent().map(fs::create_dir_all);
    let _ = fs::write(&icon, include_bytes!("../../assets/floe-256.png"));
    refresh_icon_cache(&icon);
    let _ = menu.parent().map(fs::create_dir_all);
    let _ = fs::write(&menu, entry);
}

#[cfg(target_os = "linux")]
fn do_install(role: &str) -> Result<PathBuf, String> {
    let e = |what: &str, err: std::io::Error| format!("{what}: {err}");
    let managed = managed();
    if let Some(m) = &managed
        && m.has_menu
    {
        set_autostart(role, true)?;
        return Ok(m.program.clone());
    }
    let bin = match managed {
        Some(m) => m.program,
        None => {
            let bin = paths::bin();
            copy_self(&bin).map_err(|err| e("copying the program", err))?;
            bin
        }
    };
    let icon = paths::icon();
    if let Some(d) = icon.parent() {
        fs::create_dir_all(d).map_err(|err| e("icon folder", err))?;
    }
    fs::write(&icon, include_bytes!("../../assets/floe-256.png")).map_err(|err| e("icon", err))?;
    refresh_icon_cache(&icon);
    let menu = paths::menu();
    if let Some(d) = menu.parent() {
        fs::create_dir_all(d).map_err(|err| e("menu entry folder", err))?;
    }
    fs::write(&menu, desktop_entry(&bin, role, false)).map_err(|err| e("menu entry", err))?;
    set_autostart(role, true)?;
    Ok(bin)
}

#[cfg(target_os = "linux")]
fn do_uninstall(purge: bool) -> Vec<(&'static str, std::io::Result<()>)> {
    let managed = managed();
    let mut out = vec![("autostart entry", remove(&paths::autostart()))];
    // A package's program, menu entry and icon go with the package.
    if !managed.as_ref().is_some_and(|m| m.has_menu) {
        out.push(("menu entry", remove(&paths::menu())));
        out.push(("icon", remove(&paths::icon())));
    }
    if managed.is_none() {
        out.push(("program", remove(&paths::bin())));
    }
    if purge {
        out.push(("remembered permissions", remove_dir(&paths::state())));
        out.push(("received files", remove_dir(&paths::cache())));
        if let Some(dir) = config::path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            out.push(("settings", remove_dir(&dir)));
        }
    }
    out
}

#[cfg(windows)]
mod paths {
    use std::path::PathBuf;

    pub fn dir() -> PathBuf {
        std::env::var_os("LOCALAPPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join("floe")
    }
    pub fn bin() -> PathBuf {
        dir().join("floe.exe")
    }
    pub fn icon() -> PathBuf {
        dir().join("floe.ico")
    }
    pub fn shortcut() -> PathBuf {
        std::env::var_os("APPDATA")
            .map_or_else(std::env::temp_dir, PathBuf::from)
            .join(r"Microsoft\Windows\Start Menu\Programs\Floe.lnk")
    }
}

/// Where `install` leaves the icon Windows shows Floe's toasts with
/// (notify.rs).
#[cfg(windows)]
pub fn icon() -> PathBuf {
    paths::icon()
}

/// Floe's icon, for Windows to show its toasts with.
#[cfg(any(windows, test))]
const ICON: &[u8] = include_bytes!("../../assets/floe.ico");

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

/// `program`, a console program, run without a console window of its own:
/// the settings window opened by a double-click has let its console go (see
/// main.rs), and Windows would open a new window for each one.
#[cfg(windows)]
pub(crate) fn hidden(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new(program);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// Runs PowerShell with `script`; with `elevated`, in a new PowerShell
/// started through UAC, waiting for it.
#[cfg(windows)]
fn powershell(script: &str, elevated: bool) -> std::io::Result<bool> {
    let script = if elevated {
        format!(
            "try {{ $p = Start-Process powershell -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ErrorAction Stop -ArgumentList '-NoProfile','-Command',\"{}\"; exit $p.ExitCode }} catch {{ exit 1 }}",
            script.replace('"', "`\"")
        )
    } else {
        script.to_string()
    };
    hidden("powershell")
        .args(["-NoProfile", "-Command", &script])
        .status()
        .map(|s| s.success())
}

/// Whether Floe starts at login.
#[cfg(windows)]
pub fn autostart_enabled() -> bool {
    hidden("reg")
        .args(["query", RUN_KEY, "/v", "Floe"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Makes Floe start at login as `role`, or not.
#[cfg(windows)]
pub fn set_autostart(role: &str, on: bool) -> Result<(), String> {
    let args: Vec<String> = if on {
        let bin = match managed() {
            Some(m) => m.program,
            None if paths::bin().exists() => paths::bin(),
            None => std::env::current_exe().map_err(|e| e.to_string())?,
        };
        // Started without a console window at login.
        let run = format!("conhost.exe --headless \"{}\" {role}", bin.display());
        [
            "add", RUN_KEY, "/v", "Floe", "/t", "REG_SZ", "/d", &run, "/f",
        ]
        .map(String::from)
        .to_vec()
    } else {
        if !autostart_enabled() {
            return Ok(());
        }
        ["delete", RUN_KEY, "/v", "Floe", "/f"]
            .map(String::from)
            .to_vec()
    };
    let ok = hidden("reg")
        .args(&args)
        .output()
        .map_err(|e| format!("autostart: {e}"))?
        .status
        .success();
    if ok {
        Ok(())
    } else {
        Err("autostart: reg failed".into())
    }
}

#[cfg(windows)]
fn do_install(role: &str) -> Result<PathBuf, String> {
    let bin = match managed() {
        Some(m) => m.program,
        None => {
            let bin = paths::bin();
            copy_self(&bin).map_err(|e| format!("copying the program: {e}"))?;
            bin
        }
    };
    set_autostart(role, true)?;
    let icon = paths::icon();
    let wrote = icon
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(&icon, ICON));
    if let Err(e) = wrote {
        eprintln!("floe: no icon for the notifications: {e}");
    }
    let root = std::env::var("SystemRoot").ok();
    if let Err(e) = save_shortcut(&shortcut(&bin, role, root.as_deref()), &paths::shortcut()) {
        eprintln!("floe: no Start menu entry: {e}");
    }
    if role == "server" {
        let port = server_port();
        let rules = firewall_rules(&bin, port);
        println!(
            "floe: asking Windows to allow the server through the firewall \
             (TCP and UDP port {port}, on private, domain and public networks)"
        );
        if !powershell(&rules, true).unwrap_or(false) {
            return Err(format!(
                "installed at {}, but the firewall was not allowed (UAC cancelled?): \
                 clients cannot connect until it is; install again to ask once more",
                bin.display()
            ));
        }
    }
    Ok(bin)
}

/// The Start menu entry: it runs `bin ROLE` through conhost, without a
/// console window, shows the program's icon, and carries the app id of
/// Floe's windows and toasts (notify.rs), so that the taskbar groups and
/// pins them as one.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
struct Shortcut {
    target: String,
    args: String,
    icon: String,
    app_id: &'static str,
}

/// The Start menu entry for `bin` as `role`; `system_root` is `SystemRoot`.
#[cfg(any(windows, test))]
fn shortcut(bin: &Path, role: &str, system_root: Option<&str>) -> Shortcut {
    Shortcut {
        target: format!(
            r"{}\System32\conhost.exe",
            system_root.unwrap_or(r"C:\Windows")
        ),
        args: format!("--headless \"{}\" {role}", bin.display()),
        icon: bin.display().to_string(),
        app_id: crate::notify::APP_USER_MODEL_ID,
    }
}

/// Writes `s` as the shortcut file `at`.
#[cfg(windows)]
fn save_shortcut(s: &Shortcut, at: &Path) -> windows::core::Result<()> {
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    // SAFETY: no reserved pointer. A thread whose COM was set up in another
    // mode keeps it: the shell link works in either.
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let r = write_shortcut(s, at);
    if init.is_ok() {
        // SAFETY: once for the CoInitializeEx that went through, after
        // `write_shortcut` let go of its objects.
        unsafe { CoUninitialize() };
    }
    r
}

#[cfg(windows)]
fn write_shortcut(s: &Shortcut, at: &Path) -> windows::core::Result<()> {
    use std::mem::ManuallyDrop;
    use windows::Win32::Storage::EnhancedStorage::PKEY_AppUserModel_ID;
    use windows::Win32::System::Com::StructuredStorage::{
        PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IPersistFile};
    use windows::Win32::System::Variant::VT_LPWSTR;
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{IShellLinkW, SHStrDupW, ShellLink};
    use windows::core::{HSTRING, Interface};
    // SAFETY: COM is set up (`save_shortcut`); the strings live through the
    // calls; the app id's string is allocated as PROPVARIANT's drop frees it.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(s.target.as_str()))?;
        link.SetArguments(&HSTRING::from(s.args.as_str()))?;
        link.SetIconLocation(&HSTRING::from(s.icon.as_str()), 0)?;
        // What InitPropVariantFromString makes: System.AppUserModel.ID is a
        // VT_LPWSTR.
        let id = PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_LPWSTR,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        pwszVal: SHStrDupW(&HSTRING::from(s.app_id))?,
                    },
                }),
            },
        };
        let store: IPropertyStore = link.cast()?;
        store.SetValue(&PKEY_AppUserModel_ID, &id)?;
        store.Commit()?;
        link.cast::<IPersistFile>()?
            .Save(&HSTRING::from(at.as_os_str()), true)
    }
}

/// The port the server listens on, as the settings file says, else the default.
#[cfg(windows)]
fn server_port() -> u16 {
    config::path()
        .and_then(|p| config::load_keeping_secret(&p).ok())
        .and_then(|(c, _)| c.listen)
        .map_or(proto::DEFAULT_PORT, |a| a.port())
}

/// The PowerShell that lets the server at `bin` take TCP and UDP on `port`,
/// on every network type, public ones included: a computer Windows put on a
/// public network must still be reachable by its clients. Only that port is
/// opened, and only clients holding the pairing secret get past the handshake.
#[cfg(any(windows, test))]
fn firewall_rules(bin: &Path, port: u16) -> String {
    let rule = |proto: &str| {
        format!(
            "New-NetFirewallRule -DisplayName 'Floe server ({proto})' -Direction Inbound \
             -Program '{}' -Protocol {proto} -LocalPort {port} -Profile Any \
             -Action Allow",
            bin.display()
        )
    };
    format!(
        "Remove-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' \
         -ErrorAction SilentlyContinue; {}; {}",
        rule("TCP"),
        rule("UDP")
    )
}

/// Takes away the name Windows shows Floe's notifications under, written
/// by a server or client as it starts (notify.rs).
#[cfg(windows)]
fn forget_app_id() -> std::io::Result<()> {
    let key = format!(
        r"HKCU\Software\Classes\AppUserModelId\{}",
        crate::notify::APP_USER_MODEL_ID
    );
    if !hidden("reg")
        .args(["query", &key])
        .output()?
        .status
        .success()
    {
        return Ok(());
    }
    if hidden("reg")
        .args(["delete", &key, "/f"])
        .output()?
        .status
        .success()
    {
        Ok(())
    } else {
        Err(std::io::Error::other("reg failed"))
    }
}

#[cfg(windows)]
fn do_uninstall(purge: bool) -> Vec<(&'static str, std::io::Result<()>)> {
    // A running floe.exe cannot be removed: it quits first.
    if let Err(e) = stop_running() {
        return vec![("running Floe", Err(std::io::Error::other(e)))];
    }
    let _ = set_autostart("", false);
    let mut out = vec![("Start menu entry", remove(&paths::shortcut()))];
    out.push((
        "copy placeholders",
        clip::files::cloud_win::remove().map_err(std::io::Error::other),
    ));
    out.push(("notification name", forget_app_id()));
    out.push(("notification icon", remove(&paths::icon())));
    // A package's program goes with the package.
    if managed().is_none() {
        out.push(("program", remove(&paths::bin())));
    }
    // Asks for UAC only when the service is there.
    out.push((
        "lock screen helper",
        crate::service::turn_off().map_err(|p| std::io::Error::other(p.to_string())),
    ));
    if purge {
        out.push(("received files", remove_dir(&paths::dir())));
        if let Some(dir) = config::path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            out.push(("settings", remove_dir(&dir)));
        }
    }
    // Asks for UAC only when a server installed rules.
    if powershell(
        "if (-not (Get-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' -ErrorAction SilentlyContinue)) { exit 1 }",
        false,
    )
    .unwrap_or(false)
    {
        let _ = powershell(
            "Remove-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' -ErrorAction SilentlyContinue",
            true,
        );
    }
    out
}

/// The launch agent's name, as launchd and `launchctl` know it.
#[cfg(any(target_os = "macos", test))]
const AGENT_LABEL: &str = "io.github.jollaman999.floe";

/// The launch agent that runs `bin ROLE` at login, its output added to `log`.
/// Its processes stay when the first one ends: a server or client that starts
/// again (a role change, an update) does so as a new process and lets the old
/// one end, which launchd would otherwise take with it.
#[cfg(any(target_os = "macos", test))]
fn launch_agent(bin: &Path, role: &str, log: &Path) -> String {
    let x = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let bin = x(&bin.to_string_lossy());
    let log = x(&log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{AGENT_LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{bin}</string>
		<string>{role}</string>
	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>AbandonProcessGroup</key>
	<true/>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    )
}

/// The user's launchd domain, where the launch agent is loaded.
#[cfg(target_os = "macos")]
fn agent_domain() -> String {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    format!("gui/{}", unsafe { getuid() })
}

/// Runs `launchctl` with `args`: its output, or what went wrong.
#[cfg(target_os = "macos")]
fn launchctl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("launchctl")
        .args(args)
        .output()
        .map_err(|e| format!("launchctl: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(format!(
            "launchctl {}: {}",
            args.first().unwrap_or(&""),
            err.trim()
        ))
    }
}

/// How a job that is no longer running ended, from `launchctl print`: its
/// last exit code, or `None` while it runs or has not ended.
#[cfg(any(target_os = "macos", test))]
fn agent_ended(print: &str) -> Option<String> {
    let field = |name: &str| {
        print.lines().find_map(|l| {
            let (k, v) = l.trim().split_once(" = ")?;
            (k == name).then(|| v.trim().to_string())
        })
    };
    if field("state").as_deref() == Some("running") {
        return None;
    }
    field("last exit code").filter(|c| !c.starts_with('('))
}

/// Whether Floe starts at login.
#[cfg(target_os = "macos")]
pub fn autostart_enabled() -> bool {
    paths::agent().exists()
}

/// Makes Floe start at login as `role`, or not. Turned off, the launch agent
/// is only taken away: Floe running now goes on until it quits.
#[cfg(target_os = "macos")]
pub fn set_autostart(role: &str, on: bool) -> Result<(), String> {
    let path = paths::agent();
    if !on {
        return remove(&path).map_err(|e| format!("launch agent: {e}"));
    }
    let bin = match managed() {
        Some(m) => m.program,
        None if paths::bin().exists() => paths::bin(),
        None if paths::old_bin().exists() => paths::old_bin(),
        None => std::env::current_exe().map_err(|e| e.to_string())?,
    };
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(|e| format!("launch agent folder: {e}"))?;
    }
    let log = crate::live::log_path();
    if let Some(d) = log.parent() {
        let _ = fs::create_dir_all(d);
    }
    fs::write(&path, launch_agent(&bin, role, &log)).map_err(|e| format!("launch agent: {e}"))
}

/// Starts the installed program as `role` through launchd, as at login: no
/// terminal holds it, and macOS asks for the permissions for Floe itself.
#[cfg(target_os = "macos")]
fn start_program(role: &str) -> Started {
    if let Err(e) = set_autostart(role, true) {
        return Started::Failed(e);
    }
    let domain = agent_domain();
    let job = format!("{domain}/{AGENT_LABEL}");
    // Loaded by an install before: loaded again to start it.
    let _ = launchctl(&["bootout", &job]);
    let agent = paths::agent();
    if let Err(e) = launchctl(&["bootstrap", &domain, &agent.to_string_lossy()]) {
        return Started::Failed(e);
    }
    // One that cannot start (no permission, say) ends within a moment.
    let until = Instant::now() + START_WATCH;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
        if let Some(code) = launchctl(&["print", &job])
            .ok()
            .as_deref()
            .and_then(agent_ended)
        {
            return Started::Failed(format!(
                "it ended at once (exit code {code}); see {}",
                crate::live::log_path().display()
            ));
        }
    }
    Started::Now
}

/// Floe.app installed: the bundle, or the program a package manager keeps,
/// started at login by the launch agent. The program Floe 0.1 installed
/// alone goes; the launch agent that started it now starts the bundle.
#[cfg(target_os = "macos")]
fn do_install(role: &str) -> Result<PathBuf, String> {
    let at = match managed() {
        Some(m) => m.program,
        None => {
            put_bundle(&paths::app())?;
            paths::app()
        }
    };
    set_autostart(role, true)?;
    if managed().is_none() {
        let old = paths::old_bin();
        remove(&old).map_err(|e| format!("{}: {e}", old.display()))?;
    }
    Ok(at)
}

#[cfg(target_os = "macos")]
fn do_uninstall(purge: bool) -> Vec<(&'static str, std::io::Result<()>)> {
    // Asked to quit first, so it lets go of the input; taking the agent away
    // would end it at once.
    let _ = stop_running();
    let _ = launchctl(&["bootout", &format!("{}/{AGENT_LABEL}", agent_domain())]);
    let mut out = vec![("launch agent", remove(&paths::agent()))];
    // A package's program goes with the package.
    if managed().is_none() {
        let app = paths::app();
        if app.exists() {
            register(&app, false);
        }
        out.push(("program", remove_dir(&app)));
        out.push(("program of Floe 0.1", remove(&paths::old_bin())));
    }
    if purge {
        out.push(("received files", remove_dir(&paths::cache())));
        out.push(("log", remove_dir(&paths::state())));
        if let Some(dir) = config::path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            out.push(("settings", remove_dir(&dir)));
        }
    }
    out
}

/// Floe.app's Info.plist and icon, as build.rs made them.
#[cfg(target_os = "macos")]
const INFO_PLIST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/Info.plist"));
#[cfg(target_os = "macos")]
const ICNS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/floe.icns"));

/// Launch Services' tool, which tells the system about an app bundle.
#[cfg(target_os = "macos")]
const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// The app bundle the program `exe` is in: `X.app` for
/// `X.app/Contents/MacOS/floe`.
#[cfg(any(target_os = "macos", test))]
fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let named = |p: &Path, name: &str| p.file_name().is_some_and(|n| n == name);
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    let is_app = app.extension().is_some_and(|e| e == "app");
    (named(macos, "MacOS") && named(contents, "Contents") && is_app).then(|| app.to_path_buf())
}

/// The app bundle this program runs from, if any (macOS only).
pub fn running_bundle() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        bundle_of(&proto::exe::current_exe().ok()?)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// A path beside the bundle `app`, for `what` on its way to taking its
/// place: on the same disk, so that it moves there at once.
#[cfg(any(target_os = "macos", test))]
fn staging(app: &Path, what: &str) -> PathBuf {
    let name = app
        .file_name()
        .map_or_else(|| "Floe.app".into(), |n| n.to_string_lossy());
    app.with_file_name(format!(".{name}.{what}-{}", std::process::id()))
}

/// Makes the app bundle `app` around the program `exe`, with `plist` as its
/// Info.plist and `icns` as its icon.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn write_bundle(app: &Path, exe: &Path, plist: &[u8], icns: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let contents = app.join("Contents");
    fs::create_dir_all(contents.join("MacOS"))?;
    fs::create_dir_all(contents.join("Resources"))?;
    fs::write(contents.join("Info.plist"), plist)?;
    fs::write(contents.join("Resources/floe.icns"), icns)?;
    let bin = contents.join("MacOS/floe");
    fs::copy(exe, &bin)?;
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))
}

/// Copies the folder `from` to `to`, which is not there yet: folders, files
/// with their permissions, links as links. A signed bundle copied so keeps
/// its signature.
#[cfg(any(target_os = "macos", all(test, unix)))]
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&src, &dst)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&src)?, &dst)?;
        } else {
            fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// Puts the bundle `new` in the place of `app` at once, so that a program
/// started from `app` meanwhile is the old one or the new one, never parts
/// of both. The old bundle is left at `new`.
#[cfg(target_os = "macos")]
fn swap_in(new: &Path, app: &Path) -> std::io::Result<()> {
    use std::ffi::{CString, c_char};
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn renamex_np(from: *const c_char, to: *const c_char, flags: u32) -> i32;
    }
    /// The two exchange names.
    const RENAME_SWAP: u32 = 0x2;
    if fs::symlink_metadata(app).is_err() {
        return fs::rename(new, app);
    }
    let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(std::io::Error::other);
    let (from, to) = (c(new)?, c(app)?);
    // SAFETY: two NUL-terminated paths that live through the call.
    if unsafe { renamex_np(from.as_ptr(), to.as_ptr(), RENAME_SWAP) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Tells Launch Services that the bundle `app` is there (`add`) or goes:
/// the notification center knows Floe by it.
#[cfg(target_os = "macos")]
fn register(app: &Path, add: bool) {
    let done = Command::new(LSREGISTER)
        .arg(if add { "-f" } else { "-u" })
        .arg(app)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if add && !done {
        eprintln!("floe: Launch Services did not take {}", app.display());
    }
}

/// Whether `a` and `b` are the same file or folder.
#[cfg(target_os = "macos")]
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Puts Floe.app at `app`: the bundle this program runs from, copied. Run
/// alone, the release's Floe.app of this version, downloaded and checked
/// as an update is, when this program is that release's program alone
/// ([`crate::update::own_bundle`]); else (built from source, say, or no
/// release to be had) one made around this program, whose signature does
/// not seal the bundle's files. A bundle
/// already there is replaced at once.
#[cfg(target_os = "macos")]
fn put_bundle(app: &Path) -> Result<(), String> {
    let me = proto::exe::current_exe().map_err(|e| e.to_string())?;
    let from = bundle_of(&me);
    if from.as_deref().is_some_and(|b| same_file(b, app)) {
        register(app, true);
        return Ok(());
    }
    if from.is_none() {
        match crate::update::own_bundle(&me).and_then(|zip| replace_bundle(app, &zip)) {
            Ok(()) => {
                eprintln!("floe: {} is the release's Floe.app", app.display());
                return Ok(());
            }
            Err(e) => eprintln!(
                "floe: the release's Floe.app was not taken ({e}); making one around this program"
            ),
        }
    }
    if let Some(dir) = app.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let stage = staging(app, "new");
    let _ = remove_dir(&stage);
    let made = match &from {
        Some(bundle) => copy_tree(bundle, &stage),
        None => write_bundle(&stage, &me, INFO_PLIST, ICNS),
    };
    let put = made.and_then(|()| swap_in(&stage, app));
    // The old bundle, after the swap.
    let _ = remove_dir(&stage);
    put.map_err(|e| format!("{}: {e}", app.display()))?;
    register(app, true);
    Ok(())
}

/// The longest a zip's comment may be, after its central directory.
#[cfg(any(target_os = "macos", test))]
const ZIP_COMMENT_MAX: usize = 0xFFFF;

/// Whether the zip `zip` holds Floe.app alone: every entry under
/// `Floe.app/`, none with a `..` part, none a link. Read from its central
/// directory, which is what `ditto` unpacks by.
#[cfg(any(target_os = "macos", test))]
fn zip_holds_floe_app(zip: &[u8]) -> Result<(), String> {
    let u16_at = |i: usize| zip.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let u32_at = |i: usize| {
        zip.get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    // The end of central directory record: 22 bytes and its comment.
    let low = zip.len().saturating_sub(22 + ZIP_COMMENT_MAX);
    let end = (low..=zip.len().saturating_sub(22))
        .rev()
        .find(|&i| u32_at(i) == Some(0x0605_4b50))
        .ok_or("not a zip")?;
    let count = u16_at(end + 10).ok_or("not a zip")?;
    let mut at = u32_at(end + 16).ok_or("not a zip")? as usize;
    if count == 0xFFFF || at == 0xFFFF_FFFF as usize {
        return Err("a zip64 archive is not taken".into());
    }
    if count == 0 {
        return Err("the zip is empty".into());
    }
    for _ in 0..count {
        if u32_at(at) != Some(0x0201_4b50) {
            return Err("the zip's central directory is broken".into());
        }
        let field = |off: usize| {
            u16_at(at + off)
                .map(usize::from)
                .ok_or("the zip is cut short")
        };
        let (name_len, extra_len, comment_len) = (field(28)?, field(30)?, field(32)?);
        let made_on_unix = zip.get(at + 5) == Some(&3);
        let mode = u32_at(at + 38).ok_or("the zip is cut short")? >> 16;
        let name = zip
            .get(at + 46..at + 46 + name_len)
            .ok_or("the zip is cut short")?;
        let name = String::from_utf8_lossy(name);
        let inside = name.strip_prefix("Floe.app/").is_some_and(|rest| {
            !rest.starts_with('/') && rest.split(['/', '\\']).all(|part| part != "..")
        }) && !name.contains('\\');
        if !inside {
            return Err(format!("the zip holds {name:?}, not in Floe.app"));
        }
        // S_IFLNK: a link could lead out of the bundle.
        if made_on_unix && mode & 0o170_000 == 0o120_000 {
            return Err(format!("the zip holds a link, {name:?}"));
        }
        at += 46 + name_len + extra_len + comment_len;
    }
    Ok(())
}

/// The first link in the folder `dir`, if any: an unpacked bundle has
/// none.
#[cfg(target_os = "macos")]
fn first_link(dir: &Path) -> std::io::Result<Option<PathBuf>> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            return Ok(Some(entry.path()));
        }
        if kind.is_dir()
            && let Some(link) = first_link(&entry.path())?
        {
            return Ok(Some(link));
        }
    }
    Ok(None)
}

/// Whether macOS takes the bundle `app` as Floe, signed and sealed:
/// `codesign --verify --strict`, and the identifier Floe is signed under.
#[cfg(target_os = "macos")]
fn verify_bundle(app: &Path) -> Result<(), String> {
    let out = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(format!("-R=identifier \"{AGENT_LABEL}\""))
        .arg(app)
        .output()
        .map_err(|e| format!("codesign: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "codesign: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}

/// Puts the bundle in `zip`, a release's Floe.app zipped, in the place of
/// the bundle `app`, at once (see [`swap_in`]). Unpacked by `ditto`, as the
/// Finder does, so the bundle keeps its signature. Not put in place when the
/// zip holds anything but Floe.app, a link, or a bundle macOS does not take
/// as Floe signed and sealed.
#[cfg(target_os = "macos")]
pub fn replace_bundle(app: &Path, zip: &[u8]) -> Result<(), String> {
    zip_holds_floe_app(zip)?;
    let archive = staging(app, "zip");
    let stage = staging(app, "unpacked");
    let _ = remove_dir(&stage);
    let put = (|| {
        if let Some(dir) = app.parent() {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        fs::write(&archive, zip).map_err(|e| format!("{}: {e}", archive.display()))?;
        let out = Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&archive)
            .arg(&stage)
            .output()
            .map_err(|e| format!("ditto: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "ditto: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let new = stage.join("Floe.app");
        if !new.join("Contents/MacOS/floe").is_file() {
            return Err("the download has no Floe.app/Contents/MacOS/floe".into());
        }
        if let Some(link) = first_link(&stage).map_err(|e| format!("{}: {e}", stage.display()))? {
            return Err(format!("the download holds a link, {}", link.display()));
        }
        verify_bundle(&new)?;
        swap_in(&new, app).map_err(|e| format!("{}: {e}", app.display()))
    })();
    let _ = fs::remove_file(&archive);
    // The old bundle, after the swap.
    let _ = remove_dir(&stage);
    put?;
    register(app, true);
    Ok(())
}

/// Floe 0.1 installed the program alone as `~/.local/bin/floe`, and its
/// updates put a newer program there. Run from there as `role` (`None`: the
/// settings file says), this moves the installation into the app bundle:
/// Floe.app put in place as [`put_bundle`] does, the launch agent starting the bundle,
/// the old program removed. The program in the bundle to run instead, once
/// moved; `None` when this program is not that old one.
#[cfg(target_os = "macos")]
pub fn move_old_install(role: Option<&str>) -> Result<Option<PathBuf>, String> {
    let me = proto::exe::current_exe().map_err(|e| e.to_string())?;
    let old = paths::old_bin();
    if managed().is_some() || bundle_of(&me).is_some() || !same_file(&me, &old) {
        return Ok(None);
    }
    let role = match role {
        Some(r) => Some(r),
        None => role_from_file(),
    };
    let role = match (autostart_enabled(), role) {
        (false, _) => None,
        (true, Some(r)) => Some(r),
        (true, None) => {
            return Err("neither the command nor the settings file says server or client".into());
        }
    };
    put_bundle(&paths::app())?;
    if let Some(role) = role {
        set_autostart(role, true)?;
    }
    remove(&old).map_err(|e| format!("{}: {e}", old.display()))?;
    Ok(Some(paths::bin()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn autostart_enabled() -> bool {
    false
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn set_autostart(_role: &str, _on: bool) -> Result<(), String> {
    Err("not available on this system yet".into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn do_install(_role: &str) -> Result<PathBuf, String> {
    let _ = copy_self;
    Err("not available on this system yet".into())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn do_uninstall(_purge: bool) -> Vec<(&'static str, std::io::Result<()>)> {
    let _ = (remove, remove_dir);
    vec![(
        "uninstall",
        Err(std::io::Error::other("not available on this system yet")),
    )]
}

#[cfg(test)]
mod start_tests {
    use super::*;

    #[test]
    fn started_only_when_nothing_runs() {
        assert_eq!(already("client", None), None);
        assert_eq!(
            already("client", Some(Some("client".into()))),
            Some(Started::Running)
        );
        assert_eq!(
            already("client", Some(Some("server".into()))),
            Some(Started::RunningAs("server".into()))
        );
        // Running, its role not said yet.
        assert_eq!(already("server", Some(None)), Some(Started::Running));
    }

    #[test]
    fn a_reopen_mark_opens_the_windows_once_and_only_while_fresh() {
        use crate::settings_ui::OpenWindows;
        use std::time::SystemTime;
        let dir = std::env::temp_dir().join(format!("floe-reopen-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mark = dir.join(REOPEN_MARK);
        let now = SystemTime::now();
        assert_eq!(take_reopen_at(&mark, now), OpenWindows::default());

        fs::write(&mark, "settings,info\n").unwrap();
        let both = OpenWindows {
            settings: true,
            info: true,
        };
        assert_eq!(take_reopen_at(&mark, now), both);
        assert!(!mark.exists(), "taken away as read");
        assert_eq!(take_reopen_at(&mark, now), OpenWindows::default());

        // Left by a start that did not come: taken away, nothing opened.
        fs::write(&mark, "info").unwrap();
        let later = now + REOPEN_MARK_AGE + Duration::from_secs(1);
        assert_eq!(take_reopen_at(&mark, later), OpenWindows::default());
        assert!(!mark.exists());
        fs::write(&mark, "info").unwrap();
        let soon = now + REOPEN_MARK_AGE - Duration::from_secs(5);
        assert_eq!(
            take_reopen_at(&mark, soon),
            OpenWindows {
                settings: false,
                info: true,
            }
        );
        fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn windows_closed_for_a_start_that_failed_open_again_from_here() {
        use crate::settings_ui::OpenWindows;
        let dir = std::env::temp_dir().join(format!("floe-reopening-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mark = dir.join(REOPEN_MARK);
        let both = OpenWindows {
            settings: true,
            info: true,
        };

        // Started: the one started opens them, from the mark it finds.
        let mut here = None;
        let started = reopening(
            both,
            Some(mark.clone()),
            || {
                assert!(mark.exists(), "the mark is there before it starts");
                Started::Now
            },
            |w| here = Some(w),
        );
        assert_eq!(started, Started::Now);
        assert_eq!(here, None);
        assert_eq!(fs::read_to_string(&mark).unwrap(), "settings,info");
        fs::remove_file(&mark).unwrap();

        // Not started: this process opens them, the mark taken away.
        let mut here = None;
        let started = reopening(
            both,
            Some(mark.clone()),
            || Started::Failed("no".into()),
            |w| here = Some(w),
        );
        assert_eq!(started, Started::Failed("no".into()));
        assert_eq!(here, Some(both));
        assert!(!mark.exists());

        // Also without a mark (no settings folder).
        let mut here = None;
        reopening(
            both,
            None,
            || Started::Failed("no".into()),
            |w| here = Some(w),
        );
        assert_eq!(here, Some(both));

        // None were closed: none to open.
        let mut here = None;
        reopening(
            OpenWindows::default(),
            Some(mark.clone()),
            || Started::Failed("no".into()),
            |w| here = Some(w),
        );
        assert_eq!(here, None);
        assert!(!mark.exists());
        fs::remove_dir(&dir).unwrap();
    }
}

#[cfg(test)]
mod firewall_tests {
    use super::*;

    #[test]
    fn rules_allow_only_the_port_on_every_network_type() {
        let r = firewall_rules(Path::new(r"C:\Users\u\AppData\Local\floe\floe.exe"), 25000);
        assert!(
            r.starts_with(
                "Remove-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' "
            ),
            "{r}"
        );
        for proto in ["TCP", "UDP"] {
            let rule = format!(
                "New-NetFirewallRule -DisplayName 'Floe server ({proto})' -Direction Inbound \
                 -Program 'C:\\Users\\u\\AppData\\Local\\floe\\floe.exe' -Protocol {proto} \
                 -LocalPort 25000 -Profile Any -Action Allow"
            );
            assert!(r.contains(&rule), "{r}");
        }
        // Passed inside double quotes to the elevated PowerShell.
        assert!(!r.contains('"'), "{r}");
    }
}

#[cfg(test)]
mod shortcut_tests {
    use super::*;

    #[test]
    fn the_start_menu_entry_runs_the_role_under_floes_app_id() {
        let bin = Path::new(r"C:\Users\u\AppData\Local\floe\floe.exe");
        assert_eq!(
            shortcut(bin, "client", Some(r"D:\Win")),
            Shortcut {
                target: r"D:\Win\System32\conhost.exe".into(),
                args: r#"--headless "C:\Users\u\AppData\Local\floe\floe.exe" client"#.into(),
                icon: r"C:\Users\u\AppData\Local\floe\floe.exe".into(),
                app_id: "Floe",
            }
        );
        assert_eq!(
            shortcut(bin, "server", None).target,
            r"C:\Windows\System32\conhost.exe"
        );
    }

    #[test]
    fn the_toast_icon_is_an_icon_file() {
        // ICONDIR: reserved 0, type 1 (icon), then the number of images.
        assert_eq!(ICON[..4], [0, 0, 1, 0]);
        assert!(u16::from_le_bytes([ICON[4], ICON[5]]) > 0);
    }
}

#[cfg(test)]
mod agent_tests {
    use super::*;

    #[test]
    fn the_launch_agent_runs_the_role_at_login() {
        let a = launch_agent(
            Path::new("/Users/u/.local/bin/floe"),
            "server",
            Path::new("/Users/u/.local/state/floe/floe.log"),
        );
        assert!(
            a.contains("<string>io.github.jollaman999.floe</string>"),
            "{a}"
        );
        assert!(
            a.contains(
                "<array>\n\t\t<string>/Users/u/.local/bin/floe</string>\n\t\t<string>server</string>\n\t</array>"
            ),
            "{a}"
        );
        assert!(a.contains("<key>RunAtLoad</key>\n\t<true/>"), "{a}");
        assert!(
            a.contains("<key>AbandonProcessGroup</key>\n\t<true/>"),
            "{a}"
        );
        assert!(
            a.contains("<key>StandardErrorPath</key>\n\t<string>/Users/u/.local/state/floe/floe.log</string>"),
            "{a}"
        );
        let odd = launch_agent(Path::new("/Users/a&b/<x>/floe"), "client", Path::new("/l"));
        assert!(
            odd.contains("<string>/Users/a&amp;b/&lt;x&gt;/floe</string>"),
            "{odd}"
        );
    }

    #[test]
    fn an_agent_that_ended_is_told_from_launchctl_print() {
        let running = "gui/501/io.github.jollaman999.floe = {\n\tstate = running\n\tpid = 812\n\tlast exit code = (never exited)\n}";
        assert_eq!(agent_ended(running), None);
        let never = "\tstate = spawn scheduled\n\tlast exit code = (never exited)\n";
        assert_eq!(agent_ended(never), None);
        let ended = "\tstate = not running\n\tlast exit code = 1\n";
        assert_eq!(agent_ended(ended).as_deref(), Some("1"));
    }
}

#[cfg(test)]
mod bundle_tests {
    use super::*;

    #[test]
    fn the_bundle_of_a_program_is_told_by_its_path() {
        let b = |p: &str| bundle_of(Path::new(p));
        assert_eq!(
            b("/Users/u/Applications/Floe.app/Contents/MacOS/floe"),
            Some(PathBuf::from("/Users/u/Applications/Floe.app"))
        );
        assert_eq!(
            b("/private/var/folders/x/AppTranslocation/1/d/Floe 2.app/Contents/MacOS/floe"),
            Some(PathBuf::from(
                "/private/var/folders/x/AppTranslocation/1/d/Floe 2.app"
            ))
        );
        for alone in [
            "/Users/u/.local/bin/floe",
            "/Users/u/Downloads/floe-macos-aarch64",
            "/x/Floe.app/Contents/Resources/floe",
            "/x/Floe/Contents/MacOS/floe",
            "/x/Floe.app/MacOS/floe",
            "floe",
        ] {
            assert_eq!(b(alone), None, "{alone}");
        }
    }

    /// A zip's central directory and its end, with entries `(name, mode)`
    /// made on Unix: what [`zip_holds_floe_app`] reads.
    fn zip_of(entries: &[(&str, u32)]) -> Vec<u8> {
        let mut z = b"PK\x03\x04 local entries".to_vec();
        let start = z.len();
        for (name, mode) in entries {
            z.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            z.extend_from_slice(&[20, 3, 20, 0]);
            z.extend_from_slice(&[0; 20]);
            z.extend_from_slice(&(name.len() as u16).to_le_bytes());
            z.extend_from_slice(&[0; 8]);
            z.extend_from_slice(&(mode << 16).to_le_bytes());
            z.extend_from_slice(&[0; 4]);
            z.extend_from_slice(name.as_bytes());
        }
        let size = z.len() - start;
        z.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        z.extend_from_slice(&[0; 4]);
        let n = (entries.len() as u16).to_le_bytes();
        z.extend_from_slice(&n);
        z.extend_from_slice(&n);
        z.extend_from_slice(&(size as u32).to_le_bytes());
        z.extend_from_slice(&(start as u32).to_le_bytes());
        z.extend_from_slice(&[0; 2]);
        z
    }

    #[test]
    fn only_a_zip_of_floe_app_alone_is_unpacked() {
        const DIR: u32 = 0o040_755;
        const FILE: u32 = 0o100_644;
        const EXE: u32 = 0o100_755;
        const LINK: u32 = 0o120_777;
        let good = [
            ("Floe.app/", DIR),
            ("Floe.app/Contents/", DIR),
            ("Floe.app/Contents/Info.plist", FILE),
            ("Floe.app/Contents/MacOS/floe", EXE),
            ("Floe.app/Contents/_CodeSignature/CodeResources", FILE),
        ];
        assert_eq!(zip_holds_floe_app(&zip_of(&good)), Ok(()));
        for bad in [
            ("Floe.app/../evil", FILE),
            ("Floe.app/Contents/../../evil", FILE),
            ("../Floe.app/x", FILE),
            ("/Floe.app/x", FILE),
            ("Floe.app//etc/x", FILE),
            ("Other.app/Contents/MacOS/floe", EXE),
            ("Floe.app", FILE),
            ("Floe.app/Contents\\..\\..\\evil", FILE),
            ("Floe.app/Contents/Resources/out", LINK),
        ] {
            let mut entries = good.to_vec();
            entries.push(bad);
            assert!(zip_holds_floe_app(&zip_of(&entries)).is_err(), "{bad:?}");
        }
        assert!(zip_holds_floe_app(&zip_of(&[])).is_err());
        assert!(zip_holds_floe_app(b"not a zip").is_err());
        assert!(zip_holds_floe_app(b"").is_err());
        // Cut short within the central directory.
        let whole = zip_of(&good);
        let mut cut = whole[..40].to_vec();
        cut.extend_from_slice(&whole[whole.len() - 22..]);
        assert!(zip_holds_floe_app(&cut).is_err());
    }

    #[test]
    fn a_bundle_is_staged_beside_its_place() {
        let s = staging(Path::new("/Users/u/Applications/Floe.app"), "new");
        assert_eq!(s.parent(), Some(Path::new("/Users/u/Applications")));
        assert_eq!(
            s.file_name().unwrap().to_string_lossy(),
            format!(".Floe.app.new-{}", std::process::id())
        );
    }
}

#[cfg(all(test, unix))]
mod bundle_file_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("floe-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_bundle_is_made_around_the_program_and_copied_whole() {
        let dir = scratch("bundle");
        let exe = dir.join("floe-macos-aarch64");
        fs::write(&exe, b"program").unwrap();
        let app = dir.join("Floe.app");
        write_bundle(&app, &exe, b"plist", b"icns").unwrap();
        let read = |p: &Path| fs::read(p).unwrap();
        assert_eq!(read(&app.join("Contents/Info.plist")), b"plist");
        assert_eq!(read(&app.join("Contents/Resources/floe.icns")), b"icns");
        let bin = app.join("Contents/MacOS/floe");
        assert_eq!(read(&bin), b"program");
        assert_eq!(
            fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(bundle_of(&bin), Some(app.clone()));

        // A signed bundle has its seal in a folder of its own, and may hold
        // links.
        fs::create_dir(app.join("Contents/_CodeSignature")).unwrap();
        fs::write(app.join("Contents/_CodeSignature/CodeResources"), b"seal").unwrap();
        std::os::unix::fs::symlink("MacOS/floe", app.join("Contents/link")).unwrap();
        let copy = dir.join("copy/Floe.app");
        fs::create_dir(dir.join("copy")).unwrap();
        copy_tree(&app, &copy).unwrap();
        assert_eq!(read(&copy.join("Contents/MacOS/floe")), b"program");
        assert_eq!(
            fs::metadata(copy.join("Contents/MacOS/floe"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            read(&copy.join("Contents/_CodeSignature/CodeResources")),
            b"seal"
        );
        assert_eq!(
            fs::read_link(copy.join("Contents/link")).unwrap(),
            Path::new("MacOS/floe")
        );
        // Not over a bundle already there: that one is swapped.
        assert!(copy_tree(&app, &copy).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(all(test, target_os = "macos"))]
mod mac_bundle_tests {
    use super::*;

    /// Floe.app around this test program (a Mach-O), its icon `icns`,
    /// signed ad hoc (`sign`) under Floe's identifier, zipped as the
    /// release zips it (links kept as links).
    fn zipped_bundle(dir: &Path, icns: &[u8], sign: bool, link: bool) -> Vec<u8> {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir).unwrap();
        let app = dir.join("Floe.app");
        let exe = std::env::current_exe().unwrap();
        write_bundle(&app, &exe, INFO_PLIST, icns).unwrap();
        if link {
            std::os::unix::fs::symlink("/etc", app.join("Contents/Resources/out")).unwrap();
        }
        if sign {
            let signed = Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(&app)
                .status()
                .unwrap();
            assert!(signed.success());
        }
        let zip = dir.join("floe.app.zip");
        let zipped = Command::new("/usr/bin/zip")
            .current_dir(dir)
            .arg("-qryX")
            .arg(&zip)
            .arg("Floe.app")
            .status()
            .unwrap();
        assert!(zipped.success());
        fs::read(&zip).unwrap()
    }

    #[test]
    fn an_update_swaps_the_bundle_for_the_one_downloaded() {
        let dir = std::env::temp_dir().join(format!("floe-swap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let old = dir.join("old");
        fs::create_dir_all(&old).unwrap();
        let app = old.join("Floe.app");
        let exe = dir.join("floe");
        fs::write(&exe, b"old program").unwrap();
        write_bundle(&app, &exe, b"old plist", b"old icns").unwrap();
        let zip = zipped_bundle(&dir.join("new"), b"new icns", true, false);
        // A running program keeps its file across the swap.
        let running = fs::File::open(app.join("Contents/MacOS/floe")).unwrap();
        replace_bundle(&app, &zip).unwrap();
        let read = |p: &Path| fs::read(p).unwrap();
        assert_eq!(read(&app.join("Contents/Resources/floe.icns")), b"new icns");
        assert_eq!(read(&app.join("Contents/Info.plist")), INFO_PLIST);
        verify_bundle(&app).unwrap();
        let mut was = Vec::new();
        std::io::Read::read_to_end(&mut &running, &mut was).unwrap();
        assert_eq!(was, b"old program");
        // Nothing left beside it.
        let left: Vec<_> = fs::read_dir(&old)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["Floe.app"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_download_that_is_not_a_signed_floe_app_is_not_put_in_place() {
        let dir = std::env::temp_dir().join(format!("floe-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let old = dir.join("old");
        fs::create_dir_all(&old).unwrap();
        let app = old.join("Floe.app");
        let exe = dir.join("floe");
        fs::write(&exe, b"old program").unwrap();
        write_bundle(&app, &exe, b"old plist", b"old icns").unwrap();
        let unsigned = zipped_bundle(&dir.join("unsigned"), b"new icns", false, false);
        let e = replace_bundle(&app, &unsigned).unwrap_err();
        assert!(e.contains("codesign"), "{e}");
        let linked = zipped_bundle(&dir.join("linked"), b"new icns", false, true);
        let e = replace_bundle(&app, &linked).unwrap_err();
        assert!(e.contains("link"), "{e}");
        assert!(replace_bundle(&app, b"not a zip").is_err());
        // The bundle is as it was, and nothing is left beside it.
        assert_eq!(
            fs::read(app.join("Contents/MacOS/floe")).unwrap(),
            b"old program"
        );
        let left: Vec<_> = fs::read_dir(&old)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["Floe.app"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_bundle_swapped_in_where_there_is_none_is_moved_there() {
        let dir = std::env::temp_dir().join(format!("floe-put-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("floe");
        fs::write(&exe, b"program").unwrap();
        let stage = dir.join("stage.app");
        write_bundle(&stage, &exe, b"plist", b"icns").unwrap();
        let app = dir.join("Floe.app");
        swap_in(&stage, &app).unwrap();
        assert!(!stage.exists());
        assert_eq!(
            fs::read(app.join("Contents/MacOS/floe")).unwrap(),
            b"program"
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn a_package_install_is_told_by_where_the_program_is() {
        let m = |p: &str| managed_at(Path::new(p));
        let deb = m("/usr/bin/floe").unwrap();
        assert!(deb.has_menu);
        assert_eq!(deb.program, Path::new("/usr/bin/floe"));
        let brew = m("/home/linuxbrew/.linuxbrew/Cellar/floe/0.1.2/bin/floe").unwrap();
        assert_eq!(brew.by, "Homebrew");
        assert_eq!(
            brew.program,
            Path::new("/home/linuxbrew/.linuxbrew/bin/floe")
        );
        let mac = m("/opt/homebrew/Cellar/floe/0.1.2/bin/floe").unwrap();
        assert_eq!(mac.program, Path::new("/opt/homebrew/bin/floe"));
        let scoop = m(r"C:\Users\u\scoop\apps\floe\0.1.2\floe.exe").unwrap();
        assert_eq!(scoop.by, "Scoop");
        assert_eq!(
            scoop.program,
            Path::new(r"C:\Users\u\scoop\apps\floe\current\floe.exe")
        );
        let winget = m(r"C:\Users\u\AppData\Local\Microsoft\WinGet\Packages\jollaman999.Floe_Microsoft.Winget.Source_8wekyb3d8bbwe\floe.exe").unwrap();
        assert_eq!(winget.by, "winget");
        assert!(!winget.has_menu);
        for own in [
            "/home/u/.local/bin/floe",
            "/home/u/Downloads/floe-linux-x86_64",
            r"C:\Users\u\AppData\Local\floe\floe.exe",
            r"C:\Users\u\Downloads\floe-windows-x86_64.exe",
        ] {
            assert_eq!(m(own), None, "{own}");
        }
    }

    #[test]
    fn desktop_entries_run_the_role() {
        let e = desktop_entry(Path::new("/home/u/.local/bin/floe"), "client", true);
        assert!(
            e.contains("Exec=\"/home/u/.local/bin/floe\" client\n"),
            "{e}"
        );
        assert!(e.contains("X-GNOME-Autostart-enabled=true"));
        assert!(!desktop_entry(Path::new("/x"), "server", false).contains("Autostart"));
    }
}
