//! `floe install` and `floe uninstall`: the program in a fixed place, started
//! at login as the server or the client (a launch agent on macOS), an entry in
//! the app menu (Linux and Windows), and on a Windows server the firewall
//! rules (asked for once through UAC).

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
    code
}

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
        if let Some((r, _, _)) = crate::live::read_parts() {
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
    let mut child = match cmd.spawn() {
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
        Ok(true) => Some(start_program(role)),
        Ok(false) if installed.is_ok() => Some(start_program(role)),
        Ok(false) => None,
    };
    (installed, started)
}

/// Beside the settings file: the running server or client quits without
/// starting again, as install run again starts the program it put in place.
pub const QUIT_MARK: &str = "quit";
/// How long the running one is given to quit: it looks at the settings file
/// every second and may then take a few seconds to let go of the input.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Asks the running server or client to quit and waits for it: whether one
/// ran, or why it is still running.
fn stop_running() -> Result<bool, String> {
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
    pub fn bin() -> PathBuf {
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
    let rebuilt = Command::new("gtk-update-icon-cache")
        .args(["--force", "--ignore-theme-index", "--quiet"])
        .arg(theme)
        .status()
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
fn hidden(program: &str) -> Command {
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
             (TCP and UDP port {port}, private and domain networks)"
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

#[cfg(target_os = "macos")]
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
    Ok(bin)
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
        out.push(("program", remove(&paths::bin())));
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
