//! `floe install` and `floe uninstall`: the program in a fixed place, started
//! at login as the server or the client (a launch agent on macOS), an entry in
//! the app menu (Linux and Windows), and on a Windows server the firewall
//! rules (through UAC, asked again at a start that finds them missing or
//! wrong), on a macOS server Floe in the
//! application firewall's list of allowed apps (with an administrator
//! password, asked again at a start that finds it not let in).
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
use crate::settings_ui::{INFO_LOCK, INFO_PORT, SETTINGS_LOCK, SETTINGS_PORT};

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
    /// The command that updates Floe there; none for a program in /usr,
    /// which the package that has it updates ([`package_owner`]).
    pub update: Option<&'static str>,
    /// Where the program stays across updates: start at login runs it.
    pub program: PathBuf,
    /// Whether the package gives Floe its app menu entry and icon.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub has_menu: bool,
}

/// How [`Managed::by`] names the package manager of a .deb or .rpm.
pub const SYSTEM_PACKAGES: &str = "the system package manager";

/// How [`Managed::by`] names an AUR helper, which updates a Floe from the
/// AUR (`pacman` has its program).
pub const AUR_HELPER: &str = "an AUR helper";

/// How a .deb or .rpm of Floe is updated to `version` on `arch` by hand:
/// by installing that release's package of that architecture.
pub fn system_packages_update(arch: &str, version: &str) -> String {
    let (deb, rpm) = match arch {
        "aarch64" => ("arm64", "aarch64"),
        _ => ("amd64", "x86_64"),
    };
    format!(
        "sudo apt install ./floe_{version}_{deb}.deb, or sudo dnf install ./floe-{version}-1.{rpm}.rpm"
    )
}

/// The package that has a program in /usr, as the system's package tool
/// tells: its name.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum Owner {
    /// A .deb (`dpkg-query -S`).
    Dpkg(String),
    /// An .rpm (`rpm -qf`).
    Rpm(String),
    /// A pacman package, as the AUR's (`pacman -Qo`).
    Pacman(String),
}

/// The package that has this running Floe, asked once: `None` when no
/// package tool here says one has it, and off Linux.
pub fn package_owner() -> Option<Owner> {
    static OWNER: std::sync::OnceLock<Option<Owner>> = std::sync::OnceLock::new();
    OWNER
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            {
                let exe = proto::exe::current_exe().ok()?;
                owner_of(&exe, |tool, args| {
                    let out = Command::new(tool)
                        .args(args)
                        // Its words as it says them in English: pacman's are
                        // translated.
                        .env("LC_ALL", "C")
                        .stdin(std::process::Stdio::null())
                        .output()
                        .ok()?;
                    out.status
                        .success()
                        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
                })
            }
            #[cfg(not(target_os = "linux"))]
            None
        })
        .clone()
}

/// The package that has the program at `exe`: `run(tool, args)` gives what
/// the tool printed when it ran and ended well. dpkg first, then rpm (which
/// a Debian system may have too, with no packages), then pacman.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn owner_of(exe: &Path, run: impl Fn(&str, &[&str]) -> Option<String>) -> Option<Owner> {
    let exe = exe.to_str()?;
    if let Some(p) = run("dpkg-query", &["-S", exe]).and_then(|o| dpkg_owner(&o)) {
        return Some(Owner::Dpkg(p));
    }
    if let Some(p) = run("rpm", &["-qf", exe]).and_then(|o| rpm_owner(&o)) {
        return Some(Owner::Rpm(p));
    }
    run("pacman", &["-Qo", exe])
        .and_then(|o| pacman_owner(&o))
        .map(Owner::Pacman)
}

/// The package `dpkg-query -S PATH` names: `floe: /usr/bin/floe`, or
/// `floe:amd64: ...`, or several, `a, b: ...`; a diversion's line is not
/// one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn dpkg_owner(out: &str) -> Option<String> {
    out.lines()
        .filter(|l| !l.starts_with("diversion by "))
        .find_map(|l| {
            let (pkgs, path) = l.split_once(": ")?;
            if !path.starts_with('/') {
                return None;
            }
            let pkg = pkgs.split(", ").next()?.split(':').next()?.trim();
            (!pkg.is_empty() && !pkg.contains(' ')).then(|| pkg.to_string())
        })
}

/// The package `rpm -qf PATH` names, as `NAME-VERSION-RELEASE.ARCH`: the
/// name. Its "file ... is not owned by any package" is not one.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn rpm_owner(out: &str) -> Option<String> {
    let line = out.lines().next()?.trim();
    if line.is_empty() || line.contains(' ') {
        return None;
    }
    let mut parts = line.rsplitn(3, '-');
    let (_release, _version, name) = (parts.next()?, parts.next()?, parts.next()?);
    (!name.is_empty()).then(|| name.to_string())
}

/// The package `pacman -Qo PATH` names: `PATH is owned by NAME VERSION`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn pacman_owner(out: &str) -> Option<String> {
    out.lines().find_map(|l| {
        let (_, rest) = l.split_once(" is owned by ")?;
        let name = rest.split_whitespace().next()?;
        Some(name.to_string())
    })
}

/// Scoop, as [`Managed::by`] says it.
const SCOOP_NAME: &str = "Scoop";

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
            update: Some("brew upgrade floe"),
            program: PathBuf::from(format!("{}/bin/floe", &path[..i])),
            has_menu: false,
        });
    }
    if path.starts_with("/usr/") {
        return Some(Managed {
            by: SYSTEM_PACKAGES,
            update: None,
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
            by: SCOOP_NAME,
            update: Some("scoop update floe"),
            program: PathBuf::from(format!("{}current{rest}", &path[..start])),
            has_menu: false,
        });
    }
    if lower.contains(r"\microsoft\winget\packages\") {
        return Some(Managed {
            by: "winget",
            update: Some("winget upgrade jollaman999.Floe"),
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
        [a] if a == "--secure-desktop" && crate::service::available() => true,
        [a] if a == "--secure-desktop" => {
            return fail("install: --secure-desktop is for Windows");
        }
        [other, ..] => return fail(&format!("install: unknown option {other}")),
    };
    let first = !installed();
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
    // A helper on another build of this version or an older one would stay
    // behind the client just put in place.
    if !secure && code == ExitCode::SUCCESS && crate::service::behind_this() {
        let asking = || {
            println!(
                "floe: the input helper runs another build of Floe; asking Windows for \
                 administrator approval to put this one in its place"
            )
        };
        match crate::service::turn_on_after(SERVER_KEY_WAIT, asking) {
            Ok(()) => println!("floe: the input helper runs this build"),
            Err(e @ crate::service::Problem::NoFirewall) => eprintln!("floe: {e}"),
            Err(e) => eprintln!("floe: the input helper was not updated: {e}"),
        }
    }
    // The settings want the helper unless they say otherwise: asked once,
    // as Floe is first installed. Declined, Floe runs without it, and the
    // settings window says why under its checkbox.
    if !secure && code == ExitCode::SUCCESS {
        let asking = || {
            println!(
                "floe: asking Windows for administrator approval {} \
                 (secure_desktop = off in the settings leaves this out)",
                helper_purpose(&role)
            )
        };
        match helper_on_first_install(first, SERVER_KEY_WAIT, asking) {
            Some(Ok(())) => println!("floe: the input helper runs"),
            Some(Err(e @ crate::service::Problem::NoFirewall)) => eprintln!("floe: {e}"),
            Some(Err(e)) => eprintln!(
                "floe: the input helper is not on: {e}; Floe runs without it, and the \
                 settings window says why under its checkbox"
            ),
            None => {}
        }
    }
    if secure && code == ExitCode::SUCCESS {
        let asking = || {
            println!(
                "floe: asking Windows for administrator approval {}",
                helper_purpose(&role)
            )
        };
        // The client just started may still be taking the server's key.
        return match crate::service::turn_on_after(SERVER_KEY_WAIT, asking) {
            Ok(()) => {
                println!("floe: the input helper runs");
                ExitCode::SUCCESS
            }
            Err(e @ crate::service::Problem::NoFirewall) => {
                eprintln!("floe: {e}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(&format!("install: the input helper: {e}")),
        };
    }
    code
}

/// How long `install client --secure-desktop` waits for the client it
/// started to take the server's key, which the input helper is given.
const SERVER_KEY_WAIT: Duration = Duration::from_secs(15);

/// What the input helper does for `role`, as said before its UAC
/// prompt.
fn helper_purpose(role: &str) -> &'static str {
    if role == "server" {
        "to let the cursor go over to a client while a window run as administrator \
         is in front"
    } else {
        "to let the server reach the UAC prompt, the lock and logon screens and \
         windows run as administrator"
    }
}

/// After installing, the first time here when `first`: turns the input
/// helper on, as the settings of a client or a server want it unless
/// they say `secure_desktop = off`, waiting up to `wait` for a client's
/// server's key, and calling `asking` right before the UAC prompt: not when
/// a client's settings cannot give the helper a server and its key, as then
/// there is none. `None` when it is not asked for (see
/// [`crate::service::ask_on_first_install`]).
pub fn helper_on_first_install(
    first: bool,
    wait: Duration,
    asking: impl FnOnce(),
) -> Option<Result<(), crate::service::Problem>> {
    let ask = crate::service::available()
        && crate::service::ask_on_first_install(
            first,
            crate::service::wanted(),
            &crate::service::state(),
        );
    if !ask {
        return None;
    }
    Some(crate::service::turn_on_after(wait, asking))
}

/// Whether starting this Floe by hand asks to turn the input helper on, as
/// installing it does: one a package manager keeps (Scoop, winget) runs
/// without Install ever pressed. Not once it was declined.
pub fn start_asks_for_helper() -> bool {
    crate::service::available()
        && managed().is_some()
        && crate::service::ask_on_first_install(
            true,
            crate::service::wanted(),
            &crate::service::state(),
        )
}

/// Turns the input helper on after a start by hand, when
/// [`start_asks_for_helper`]: on a thread of its own, as it waits for the
/// server's key and the UAC prompt.
pub fn ask_for_helper_at_start() {
    let asked = std::thread::Builder::new().name("helper".into()).spawn(|| {
        if !start_asks_for_helper() {
            return;
        }
        match turn_helper_on() {
            Ok(()) => proto::logln!("floe: the input helper runs"),
            Err(e) => proto::logln!("floe: the input helper is not on: {e}"),
        }
    });
    if let Err(e) = asked {
        proto::logln!("floe: cannot start a thread for the input helper: {e}");
    }
}

/// Turns the input helper on, for a client just started once it took the
/// server's key.
pub fn turn_helper_on() -> Result<(), crate::service::Problem> {
    crate::service::turn_on_after(SERVER_KEY_WAIT, || {})
}

/// A part of an installation: what was made, or could not be made or taken
/// away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Part {
    CopyProgram,
    Program,
    OldProgram,
    Icon,
    IconFolder,
    MenuEntry,
    MenuEntryFolder,
    AutostartEntry,
    AutostartFolder,
    Autostart,
    LaunchAgent,
    LaunchAgentFolder,
    StartMenuEntry,
    CopyPlaceholders,
    NotificationName,
    NotificationIcon,
    RunningFloe,
    Helper,
    ReceivedFiles,
    Settings,
    Permissions,
    Log,
    Locks,
}

impl Part {
    /// Its name in English, as the command line says it.
    pub fn name(self) -> &'static str {
        match self {
            Part::CopyProgram => "copying the program",
            Part::Program => "program",
            Part::OldProgram => "program of Floe 0.1",
            Part::Icon => "icon",
            Part::IconFolder => "icon folder",
            Part::MenuEntry => "menu entry",
            Part::MenuEntryFolder => "menu entry folder",
            Part::AutostartEntry => "autostart entry",
            Part::AutostartFolder => "autostart folder",
            Part::Autostart => "autostart",
            Part::LaunchAgent => "launch agent",
            Part::LaunchAgentFolder => "launch agent folder",
            Part::StartMenuEntry => "Start menu entry",
            Part::CopyPlaceholders => "copy placeholders",
            Part::NotificationName => "notification name",
            Part::NotificationIcon => "notification icon",
            Part::RunningFloe => "running Floe",
            Part::Helper => "Floe input helper",
            Part::ReceivedFiles => "received files",
            Part::Settings => "settings",
            Part::Permissions => "remembered permissions",
            Part::Log => "log",
            Part::Locks => "lock files",
        }
    }
}

/// Why installing, uninstalling, start at login or starting did not go.
/// Said in English by [`std::fmt::Display`], as the command line shows it;
/// the windows say it in their own language. What the system said is kept
/// as it said it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Error {
    /// Making or writing `.0` failed: what the system said.
    Make(Part, String),
    /// Taking `.0` away failed.
    Remove(Part, Box<Error>),
    /// What the system said, alone.
    System(String),
    /// Where this program is is not known: what the system said.
    NoProgram(String),
    /// No settings folder: `HOME` or `APPDATA` is not set.
    NoFolder,
    /// The running Floe could not be asked to quit: what the system said.
    AskQuit(String),
    /// The running Floe did not quit.
    DidNotQuit,
    /// The program at `.0` could not be started: what the system said.
    Spawn(PathBuf, String),
    /// It ended at once (`.0`, as the system said it); the log is at `.1`.
    EndedAtOnce(String, PathBuf),
    /// Not on this system yet.
    Unsupported,
    /// `reg` did not set start at login.
    RegFailed,
    /// Installed at `.0`, but the firewall was not allowed.
    Firewall(PathBuf),
    /// Installed at `.0`, but the macOS firewall was not told to let Floe
    /// in.
    MacFirewall(PathBuf),
    /// The input helper refused.
    Helper(crate::service::Problem),
    /// The tool `.0` (with its first argument) failed: what it said.
    Tool(String, String),
    /// Something at `.0` could not be done: what the system said.
    At(PathBuf, String),
    /// Not a zip.
    NotZip,
    /// A zip64 archive.
    Zip64,
    /// An empty zip.
    ZipEmpty,
    /// The zip's central directory is broken.
    ZipBroken,
    /// The zip is cut short.
    ZipShort,
    /// The zip holds `.0`, not in Floe.app.
    ZipOutside(String),
    /// The zip holds the link `.0`.
    ZipLink(String),
    /// The download has no Floe.app/Contents/MacOS/floe.
    NoAppProgram,
    /// The download holds the link `.0`.
    DownloadLink(PathBuf),
    /// Neither the command nor the settings file says server or client.
    NoRole,
    /// Not started: this runs as administrator through UAC, and what it
    /// started would too.
    Elevated,
    /// The settings are not enough to run the role: what they lack, as the
    /// command line says it.
    NotSetUp(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Make(part, e) => write!(f, "{}: {e}", part.name()),
            Error::Remove(part, e) => write!(f, "{}: {e}", part.name()),
            Error::System(e) | Error::NoProgram(e) => f.write_str(e),
            Error::NoFolder => f.write_str("no settings folder: set HOME (APPDATA on Windows)"),
            Error::AskQuit(e) => write!(f, "cannot ask the running Floe to quit: {e}"),
            Error::DidNotQuit => f.write_str(
                "the running Floe did not quit (an older version?): \
                 quit it in its tray, then start Floe again",
            ),
            Error::Spawn(p, e) => write!(f, "{}: {e}", p.display()),
            Error::EndedAtOnce(status, log) => {
                write!(f, "it ended at once ({status}); see {}", log.display())
            }
            Error::Unsupported => f.write_str("not available on this system yet"),
            Error::RegFailed => f.write_str("autostart: reg failed"),
            Error::Firewall(at) => write!(
                f,
                "installed at {}, but the firewall was not allowed (UAC cancelled?): \
                 clients cannot connect until it is; install again to ask once more",
                at.display()
            ),
            Error::MacFirewall(at) => write!(
                f,
                "installed at {}, but the macOS firewall was not told to let Floe in \
                 (administrator password not given?): clients cannot connect until it is; \
                 install again to ask once more",
                at.display()
            ),
            Error::Helper(p) => write!(f, "{p}"),
            Error::Tool(tool, e) => write!(f, "{tool}: {e}"),
            Error::At(p, e) => write!(f, "{}: {e}", p.display()),
            Error::NotZip => f.write_str("not a zip"),
            Error::Zip64 => f.write_str("a zip64 archive is not taken"),
            Error::ZipEmpty => f.write_str("the zip is empty"),
            Error::ZipBroken => f.write_str("the zip's central directory is broken"),
            Error::ZipShort => f.write_str("the zip is cut short"),
            Error::ZipOutside(name) => write!(f, "the zip holds {name:?}, not in Floe.app"),
            Error::ZipLink(name) => write!(f, "the zip holds a link, {name:?}"),
            Error::NoAppProgram => f.write_str("the download has no Floe.app/Contents/MacOS/floe"),
            Error::DownloadLink(p) => write!(f, "the download holds a link, {}", p.display()),
            Error::NoRole => {
                f.write_str("neither the command nor the settings file says server or client")
            }
            Error::Elevated => f.write_str(
                "this runs as administrator, and Floe started from here would too: \
                 start Floe from the Start menu, or it starts at the next login",
            ),
            Error::NotSetUp(e) => write!(
                f,
                "the settings are not enough to run it yet: {e}. Set them in the settings \
                 window (`floe settings`) first"
            ),
        }
    }
}

/// What making or writing `part` met.
fn make(part: Part) -> impl Fn(std::io::Error) -> Error {
    move |e| Error::Make(part, e.to_string())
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
    Failed(Error),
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
    when_set_up(role, set_up, || start_program(role))
}

/// Starts `role` with `start` once its settings are enough to run it
/// (`check`): one started without them ends at once, on Windows before its
/// log is open, and why would be lost.
fn when_set_up(
    role: &str,
    check: impl FnOnce(&str) -> Result<(), String>,
    start: impl FnOnce() -> Started,
) -> Started {
    match check(role) {
        Ok(()) => start(),
        Err(e) => Started::Failed(Error::NotSetUp(e)),
    }
}

/// Whether the settings are enough to run `role`, as the server or client
/// checks them first when it starts.
fn set_up(role: &str) -> Result<(), String> {
    if role == "server" {
        config::server_config(&[]).map(drop)
    } else {
        config::client_config(&[]).map(drop)
    }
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
    when_set_up(role, set_up, || match proto::exe::current_exe() {
        Ok(exe) => spawn_detached(&exe, role),
        Err(e) => Started::Failed(Error::NoProgram(e.to_string())),
    })
}

#[cfg(any(target_os = "linux", windows))]
fn start_program(role: &str) -> Started {
    spawn_detached(&program(), role)
}

/// Starts `program` as `role`: no console, no terminal, not ended with the
/// window or command that started it.
#[cfg(unix)]
fn spawn_detached(program: &Path, role: &str) -> Started {
    use std::process::Stdio;
    let mut cmd = Command::new(program);
    // Marked as started again: its log goes on after the lines of the one
    // it replaces (Install again) instead of wiping them.
    cmd.arg(role)
        .env(crate::RESTARTED, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        unsafe extern "C" {
            fn setsid() -> i32;
        }
        // Its output goes to the log file, as when started again after a
        // settings change.
        let opened = crate::live::open_log(&crate::live::log_path());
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
    // The settings window removes it to open through X11 on GNOME; the
    // server and client need it to see the Wayland session.
    #[cfg(target_os = "linux")]
    if let Some(w) = crate::settings_ui::hidden_wayland_display() {
        cmd.env("WAYLAND_DISPLAY", w);
    }
    let mut child = match proto::child::spawn(&mut cmd) {
        Ok(c) => c,
        Err(e) => return Started::Failed(Error::Spawn(program.to_path_buf(), e.to_string())),
    };
    // One that cannot start (no desktop session, say) ends within a moment.
    let until = Instant::now() + START_WATCH;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
        if let Ok(Some(s)) = child.try_wait() {
            return Started::Failed(Error::EndedAtOnce(s.to_string(), crate::live::log_path()));
        }
    }
    // Waited for on a thread of its own, so it leaves no zombie behind when
    // it ends before this process.
    let _ = std::thread::Builder::new()
        .name("started".into())
        .spawn(move || child.wait());
    Started::Now
}

/// Starts `program` as `role` ([`detached::spawn`]): no console, so it
/// writes its own log file, and none of this process's handles, so a file
/// or pipe this one's output goes to is not held open by it. Not when this
/// runs as administrator through UAC: it would run so too, and the windows
/// it opens with it, above the user's others.
#[cfg(windows)]
fn spawn_detached(program: &Path, role: &str) -> Started {
    if detached::elevated() {
        return Started::Failed(Error::Elevated);
    }
    // Marked as started again: its log goes on after the lines of the one
    // it replaces (Install again) instead of wiping them.
    let child = match detached::spawn(program, &[role], &[(crate::RESTARTED, "1")]) {
        Ok(c) => c,
        Err(e) => return Started::Failed(Error::Spawn(program.to_path_buf(), e.to_string())),
    };
    // One that cannot start ends within a moment.
    let until = Instant::now() + START_WATCH;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
        if let Ok(Some(code)) = child.try_wait() {
            return Started::Failed(Error::EndedAtOnce(
                format!("exit code: {code}"),
                crate::live::log_path(),
            ));
        }
    }
    Started::Now
}

/// The command line that runs `program` with `args`, each quoted as
/// `CommandLineToArgvW` reads it back.
#[cfg_attr(not(windows), allow(dead_code))]
fn command_line(program: &str, args: &[&str]) -> String {
    std::iter::once(program)
        .chain(args.iter().copied())
        .map(crate::service::quote_arg)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Starting a program on Windows without handing it this process's handles.
///
/// `std::process::Command` lets the program inherit every inheritable handle
/// of this one (`CreateProcessW` with `bInheritHandles` set; turning that off
/// is not stable yet): run as `floe install > out.txt` in cmd, the client it
/// started held `out.txt` open, so it could not be removed, and with a pipe
/// instead cmd waited for the client to end.
#[cfg(windows)]
pub(crate) mod detached {
    use std::ffi::{OsStr, OsString, c_void};
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::null;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION_TYPE, TOKEN_QUERY, TokenElevationType,
        TokenElevationTypeFull,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DETACHED_PROCESS, GetCurrentProcess, GetExitCodeProcess, OpenProcessToken,
        PROCESS_INFORMATION, STARTUPINFOW, WaitForSingleObject,
    };

    /// A program started, its handle closed when dropped.
    pub struct Process(HANDLE);

    impl Drop for Process {
        fn drop(&mut self) {
            // SAFETY: the process handle CreateProcessW gave, closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    impl Process {
        /// Its exit code once it ended.
        pub fn try_wait(&self) -> io::Result<Option<u32>> {
            // SAFETY: a process handle of ours; the code goes to a local.
            unsafe {
                match WaitForSingleObject(self.0, 0) {
                    WAIT_OBJECT_0 => {
                        let mut code = 0;
                        if GetExitCodeProcess(self.0, &mut code) == 0 {
                            return Err(io::Error::last_os_error());
                        }
                        Ok(Some(code))
                    }
                    WAIT_TIMEOUT => Ok(None),
                    _ => Err(io::Error::last_os_error()),
                }
            }
        }
    }

    /// How this process runs as to UAC: `TokenElevationTypeDefault` (no UAC
    /// split: UAC off, a standard user), `TokenElevationTypeFull` (run as
    /// administrator) or `TokenElevationTypeLimited`. `None` when its token
    /// cannot be read.
    pub(super) fn elevation_type() -> Option<TOKEN_ELEVATION_TYPE> {
        // SAFETY: this process's own token, opened, read into a local and
        // closed here.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let mut t: TOKEN_ELEVATION_TYPE = 0;
            let mut len = 0;
            let read = GetTokenInformation(
                token,
                TokenElevationType,
                (&raw mut t).cast::<c_void>(),
                size_of::<TOKEN_ELEVATION_TYPE>() as u32,
                &mut len,
            );
            CloseHandle(token);
            (read != 0).then_some(t)
        }
    }

    /// Whether this process runs as administrator through UAC, while the
    /// user's desktop (and what starts at login) runs without. With UAC off
    /// everything runs as this does, and this is false.
    pub fn elevated() -> bool {
        elevation_type() == Some(TokenElevationTypeFull)
    }

    /// The environment block `CreateProcessW` takes, of `vars` with `add`
    /// in place of those of the same names: sorted by name as Windows wants
    /// it, each `NAME=value` and a NUL, and a NUL at the end.
    pub(super) fn environment(
        vars: impl IntoIterator<Item = (OsString, OsString)>,
        add: &[(&str, &str)],
    ) -> Vec<u16> {
        let mut vars: Vec<(OsString, OsString)> = vars
            .into_iter()
            .filter(|(k, _)| !add.iter().any(|(a, _)| k.eq_ignore_ascii_case(a)))
            .collect();
        vars.extend(add.iter().map(|(k, v)| ((*k).into(), (*v).into())));
        vars.sort_by_key(|(k, _)| k.to_ascii_uppercase());
        let mut out = Vec::new();
        for (k, v) in vars {
            out.extend(k.encode_wide());
            out.push(u16::from(b'='));
            out.extend(v.encode_wide());
            out.push(0);
        }
        if out.is_empty() {
            out.push(0);
        }
        out.push(0);
        out
    }

    fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(Some(0)).collect()
    }

    /// Starts `program` with `args`, and `env` set over this process's
    /// environment: detached (no console, its own process group) and
    /// inheriting no handle of this process, so it has no standard input or
    /// output; it starts in this process's folder.
    pub fn spawn(program: &Path, args: &[&str], env: &[(&str, &str)]) -> io::Result<Process> {
        let app = wide(program);
        let mut line = wide(super::command_line(&program.to_string_lossy(), args));
        let block = environment(std::env::vars_os(), env);
        let flags = DETACHED_PROCESS
            | CREATE_NEW_PROCESS_GROUP
            | CREATE_NO_WINDOW
            | CREATE_UNICODE_ENVIRONMENT;
        // SAFETY: zeroed is a valid STARTUPINFOW and PROCESS_INFORMATION;
        // every pointer handed on lives through the call.
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = size_of::<STARTUPINFOW>() as u32;
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            // bInheritHandles FALSE: no handle of this process goes with it.
            let made = CreateProcessW(
                app.as_ptr(),
                line.as_mut_ptr(),
                null(),
                null(),
                0,
                flags,
                block.as_ptr().cast::<c_void>(),
                null(),
                &si,
                &mut pi,
            );
            if made == 0 {
                return Err(io::Error::last_os_error());
            }
            CloseHandle(pi.hThread);
            Ok(Process(pi.hProcess))
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn start_program(_role: &str) -> Started {
    Started::Failed(Error::Unsupported)
}

/// The locks a Floe takes in [`crate::live::dir`], each with what its holder
/// keeps beside it there.
const LOCKS: [(&str, &[&str]); 4] = [
    (crate::LOCK_NAME, &[crate::live::STATUS_NAME]),
    (crate::update::PUT_LOCK, &[]),
    (SETTINGS_LOCK, &[SETTINGS_PORT]),
    (INFO_LOCK, &[INFO_PORT]),
];

/// Takes away the locks in `dir` that no Floe holds, with what is beside
/// them, and, when it is a folder of Floe's `own` that is empty then, `dir`.
fn remove_locks(dir: &Path, own: bool) -> std::io::Result<()> {
    crate::live::forget_locks(dir, &LOCKS)?;
    if own {
        // Another Floe holds a lock in it, or takes one just now: it stays.
        let _ = fs::remove_dir(dir);
    }
    Ok(())
}

/// Removes the cache folder `dir` and what is in it, but for the locks when
/// it is the folder `locks` they are in: [`remove_locks`] takes those that
/// may go.
#[cfg(any(target_os = "linux", target_os = "macos", test))]
fn remove_cache(dir: &Path, locks: Option<&Path>) -> std::io::Result<()> {
    if locks != Some(dir) {
        return remove_dir(dir);
    }
    let is_lock = |p: &Path| {
        LOCKS
            .iter()
            .flat_map(|(lock, beside)| beside.iter().chain([lock]))
            .any(|n| p.file_name().is_some_and(|f| f == *n))
    };
    match clear_dir_but(dir, is_lock) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// `floe uninstall [--purge]`: takes away what `install` made; with
/// `--purge` also the settings, received files and remembered permissions.
pub fn uninstall(args: &[String]) -> ExitCode {
    let purge = args.iter().any(|a| a == "--purge");
    let mut failed = false;
    for (what, r) in do_uninstall(purge) {
        if let Err(e) = r {
            eprintln!("floe: uninstall: {}: {e}", what.name());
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

/// This program's version and the commit it was built from, as the
/// installed program's version file has it.
pub const OWN_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("FLOE_COMMIT"), ")");

/// The name of the file beside the installed program saying its version.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
const VERSION_FILE: &str = "floe.version";

/// The version of the installed Floe, as its version file says; this
/// program's when a package manager keeps it, as that is the one installed.
/// `None` without the file: put in place by a Floe from before it was
/// written.
pub fn installed_version() -> Option<String> {
    if managed().is_some() {
        return Some(OWN_VERSION.to_string());
    }
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        version_in(&fs::read_to_string(paths::version()).ok()?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// The version a version file holding `text` says; `None` when empty.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
fn version_in(text: &str) -> Option<String> {
    Some(text.trim())
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// Writes this program's version beside it when it is the one Install put
/// in place: run as a server or client starts, so the file follows an
/// update that replaced the program too. The version it said before, when
/// that was another.
pub fn note_installed_version() -> Option<String> {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let me = proto::exe::current_exe()
            .ok()
            .and_then(|e| fs::canonicalize(e).ok());
        if managed().is_none() && me.is_some() && me == fs::canonicalize(paths::bin()).ok() {
            let before = installed_version();
            match write_version() {
                Ok(()) => return before.filter(|v| v != OWN_VERSION),
                Err(e) => eprintln!("floe: cannot write {}: {e}", paths::version().display()),
            }
        }
    }
    None
}

/// Has the program about to be put in place of the installed one, of the
/// version `before`, tell of the update as it starts. Called once the
/// running one has quit: it writes the same file.
fn note_replaced(before: Option<&str>) {
    if managed().is_none() {
        match before {
            Some(v) => crate::update_check::ran(v),
            None => crate::update_check::ran_unless_known(UNKNOWN_VERSION),
        }
    }
}

/// The version of an installed Floe from before the version file was
/// written: older than any.
const UNKNOWN_VERSION: &str = "0";

/// Writes this program's version as the installed one's.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn write_version() -> std::io::Result<()> {
    let path = paths::version();
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    fs::write(path, OWN_VERSION)
}

/// Installs for `role` (`server` or `client`) and starts it: where the
/// program went, and what starting it did (none when installing failed and
/// nothing had to be started again).
pub fn run_install(role: &str) -> (Result<PathBuf, Error>, Option<Started>) {
    install_and_start(role)
}

/// The first install starts the program unless Floe already runs here.
/// Installed already (install run again, after a new download, a role or a
/// port change), the running server or client is asked to quit first and
/// the program put in place is started in its stead.
fn install_and_start(role: &str) -> (Result<PathBuf, Error>, Option<Started>) {
    if !installed() {
        keep_role(role, false);
        return match do_install(role) {
            Ok(at) => {
                // Installed, not updated, whatever ran here before.
                crate::update_check::ran(OWN_VERSION);
                (Ok(at), Some(start(role)))
            }
            Err(e) => (Err(e), None),
        };
    }
    let before = installed_version();
    let stopped = stop_running(false);
    if stopped.is_ok() {
        note_replaced(before.as_deref());
    }
    keep_role(role, false);
    let installed = do_install(role);
    let started = match stopped {
        Err(e) => Some(Started::Failed(e)),
        // Started again even when installing failed: it ran before.
        Ok(ran) if ran || installed.is_ok() => Some(start_reopening(role)),
        Ok(_) => None,
    };
    (installed, started)
}

/// How this program stands to the Floe installed here, for one started by
/// hand (a downloaded file opened).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compared {
    /// A newer version, or another build of the installed version: it
    /// takes the installed one's place ([`take_place`]).
    Newer,
    /// An older version than the installed one.
    Older,
    /// The very build installed.
    Same,
    /// Floe is not installed here.
    NotInstalled,
    /// A package manager keeps this Floe: it updates it.
    Managed,
    /// This is the installed program.
    Installed,
}

/// How this program stands to the Floe installed here.
pub fn compared() -> Compared {
    let here = || {
        let canon = |p: PathBuf| fs::canonicalize(p).ok();
        let me = proto::exe::current_exe().ok().and_then(canon);
        me.is_some() && me == canon(installed_program())
    };
    compare(
        OWN_VERSION,
        managed().is_some(),
        installed(),
        here(),
        installed_version().as_deref(),
    )
}

/// [`compared`] of this program's version `own` (`VERSION (COMMIT)`), with
/// a package manager keeping it (`managed`), Floe `installed`, this program
/// being the installed one (`here`), and the installed one's version file
/// saying `version`. A Floe installed without the version file is from
/// before every one that compares: older.
pub(crate) fn compare(
    own: &str,
    managed: bool,
    installed: bool,
    here: bool,
    version: Option<&str>,
) -> Compared {
    if managed {
        return Compared::Managed;
    }
    if !installed {
        return Compared::NotInstalled;
    }
    if here {
        return Compared::Installed;
    }
    let Some(version) = version.map(str::trim) else {
        return Compared::Newer;
    };
    if version == own.trim() {
        return Compared::Same;
    }
    let key = |v: &str| crate::update::version_key(v.split_whitespace().next().unwrap_or(""));
    if key(own) < key(version) {
        Compared::Older
    } else {
        Compared::Newer
    }
}

/// The version to name, updated from the installed `version` to `own`:
/// with its commit when the version number is the same, as only the build
/// differs then.
pub fn updated_to(own: &str, version: Option<&str>) -> String {
    let number = |v: &str| v.split_whitespace().next().unwrap_or("").to_string();
    if version.map(number) == Some(number(own)) {
        own.trim().to_string()
    } else {
        number(own)
    }
}

/// Where the installed program is.
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn installed_program() -> PathBuf {
    paths::bin()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn installed_program() -> PathBuf {
    PathBuf::new()
}

/// Puts this program in place of the installed Floe and starts it there in
/// place of the running server or client, as install run again does, but
/// leaves the start at login, the menu entry and the firewall rules as they
/// are: for a newer Floe started by hand ([`Compared::Newer`]). When the
/// running one does not quit, nothing is put in place.
pub fn take_place(role: &str) -> (Result<PathBuf, Error>, Option<Started>) {
    let before = installed_version();
    let ran = match stop_running(false) {
        Ok(ran) => ran,
        Err(e) => return (Err(e), None),
    };
    note_replaced(before.as_deref());
    let put = put_program();
    // Started again even when putting it failed: it ran before.
    let started = (ran || put.is_ok()).then(|| start_reopening(role));
    (put, started)
}

/// Puts this program in place of the installed one, with its version file.
#[cfg(any(target_os = "linux", windows))]
fn put_program() -> Result<PathBuf, Error> {
    let bin = paths::bin();
    copy_self(&bin).map_err(make(Part::CopyProgram))?;
    if let Err(e) = write_version() {
        eprintln!("floe: cannot write {}: {e}", paths::version().display());
    }
    Ok(bin)
}

/// Puts this program's bundle in place of the installed one, with its
/// version file; the program Floe 0.1 installed goes.
#[cfg(target_os = "macos")]
fn put_program() -> Result<PathBuf, Error> {
    put_bundle(&paths::app())?;
    if let Err(e) = write_version() {
        eprintln!("floe: cannot write {}: {e}", paths::version().display());
    }
    let old = paths::old_bin();
    remove(&old).map_err(|e| Error::At(old.clone(), e.to_string()))?;
    Ok(paths::app())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn put_program() -> Result<PathBuf, Error> {
    Err(Error::Unsupported)
}

/// Starts the program put in place as `role`, closing first the settings
/// and info windows other processes have open: they run the program from
/// before. The one started opens them again ([`REOPEN_MARK`]); when it
/// cannot be started, this process does.
fn start_reopening(role: &str) -> Started {
    reopening(
        crate::settings_ui::close_other_windows(),
        config::path().map(|p| p.with_file_name(REOPEN_MARK)),
        || when_set_up(role, set_up, || start_program(role)),
        open_here,
    )
}

/// Opens `windows` from this process, when the program put in place could
/// not be started. On Windows as [`spawn_detached`] starts that: holding
/// none of this process's handles. Not when it was not started for running
/// as administrator ([`reopening`]).
fn open_here(windows: crate::settings_ui::OpenWindows) {
    #[cfg(windows)]
    crate::settings_ui::reopen_now_by(windows, |what| {
        let started = proto::exe::current_exe().and_then(|exe| detached::spawn(&exe, &[what], &[]));
        if let Err(e) = started {
            eprintln!("floe: opening the {what} window: {e}");
        }
    });
    #[cfg(not(windows))]
    crate::settings_ui::reopen_now(windows);
}

/// [`start_reopening`] of the windows `closed`, the reopen mark at `mark`:
/// `start` starts the program, `open_here` opens the windows from this one,
/// unless it was not started for running as administrator: they would run
/// so too.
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
        if closed != crate::settings_ui::OpenWindows::default()
            && started != Started::Failed(Error::Elevated)
        {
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
/// Uninstall writes [`QUIT_UNINSTALL`] in it.
pub const QUIT_MARK: &str = "quit";
/// What uninstall writes in the quit mark, so that the one quitting says
/// why.
const QUIT_UNINSTALL: &str = "uninstall";

/// The line the running server or client logs as it takes the quit mark
/// holding `text`.
pub fn quit_note(text: &str) -> &'static str {
    if text.trim() == QUIT_UNINSTALL {
        "floe: uninstalled, quitting"
    } else {
        "floe: installed again, letting the new one start"
    }
}
/// How long the running one is given to quit: it looks at the settings file
/// every second and may then take a few seconds to let go of the input.
const STOP_WAIT: Duration = Duration::from_secs(10);

/// Asks the running server or client, the one holding the one-instance
/// lock, to quit and waits for it: whether one ran, or why it is still
/// running. `uninstalling`: for uninstall, not for install run again.
fn stop_running(uninstalling: bool) -> Result<bool, Error> {
    if crate::take_lock(Duration::ZERO).is_some() {
        return Ok(false);
    }
    let path = config::path().ok_or(Error::NoFolder)?;
    let mark = path.with_file_name(QUIT_MARK);
    let asked = (|| {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&mark, if uninstalling { QUIT_UNINSTALL } else { "" })?;
        // Touching the settings file makes it look, as after an update.
        fs::File::options()
            .create(true)
            .append(true)
            .open(&path)?
            .set_modified(std::time::SystemTime::now())
    })();
    if let Err(e) = asked {
        let _ = fs::remove_file(&mark);
        return Err(Error::AskQuit(e.to_string()));
    }
    if crate::take_lock(STOP_WAIT).is_some() {
        return Ok(true);
    }
    // Left behind, it would end the next one at its first settings change.
    let _ = fs::remove_file(&mark);
    Err(Error::DidNotQuit)
}

/// Uninstalls; the first thing that could not be removed, if any.
pub fn run_uninstall(purge: bool) -> Result<(), Error> {
    match do_uninstall(purge).into_iter().find(|(_, r)| r.is_err()) {
        Some((what, Err(e))) => Err(Error::Remove(what, Box::new(e))),
        _ => Ok(()),
    }
}

fn fail(msg: &str) -> ExitCode {
    eprintln!("floe: {msg}");
    ExitCode::FAILURE
}

/// The role the settings file is set up for: as `role` says, else a server
/// where clients are placed and a client where a server is named; `None`
/// when it says neither.
fn role_from_file() -> Option<&'static str> {
    let (cfg, _) = config::load_keeping_secret(&config::path()?).ok()?;
    role_in(&cfg)
}

fn role_in(cfg: &config::Config) -> Option<&'static str> {
    match cfg.role.as_deref() {
        Some("server") => Some("server"),
        Some(_) => Some("client"),
        None if cfg.side.is_some() || !cfg.clients.is_empty() => Some("server"),
        None if cfg.server.is_some() => Some("client"),
        None => None,
    }
}

/// The command the start at login runs: the server or client the settings
/// file is set up for, without the settings window (main.rs).
pub const LOGIN_COMMAND: &str = "run";

/// Writes `role` in the settings file when it says another: installed as
/// `role`, Floe starts as it there from then on, at login too, which runs
/// the role the file says. With `only_unsaid`, only when the file says
/// none.
fn keep_role(role: &str, only_unsaid: bool) {
    let Some(path) = config::path() else {
        return;
    };
    let said = config::load_keeping_secret(&path)
        .ok()
        .and_then(|(c, _)| c.role);
    if said.as_deref() == Some(role) || (only_unsaid && said.is_some()) {
        return;
    }
    if let Err(e) = config::save_value(&path, "role", role) {
        eprintln!("floe: {}: {e}", path.display());
    }
}

/// The start command line `line` without the role a Floe before this one
/// wrote at its end (`floe server`, `floe client`): what goes before it, or
/// `None` when it ends with none.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn without_role(line: &str) -> Option<&str> {
    let line = line.trim_end();
    ["server", "client"]
        .iter()
        .find_map(|r| line.strip_suffix(r)?.strip_suffix(' '))
}

/// The entries that start Floe (at login, from the app menu) a Floe before
/// this one wrote with the role in them, written again without it, so that
/// they start the role the settings file says: one set up as the server and
/// changed to a client in the settings window started as the server again
/// at the next login. Only by the program they start, the installed one or
/// the package's: an older one would not know [`LOGIN_COMMAND`]. Entries
/// without a role are left as they are, as the user may have changed them;
/// on Windows but for the ones Floe wrote through conhost ([`conhost_args`]).
/// A settings file that does not say its role yet is given `role`, the one
/// this runs as, which the entries said: a server set up before the file
/// said it would otherwise start as what its other keys suggest.
pub fn refresh_entries(role: &str) {
    if !matches!(compared(), Compared::Installed | Compared::Managed) {
        return;
    }
    keep_role(role, true);
    refresh_own_entries();
}

/// Says how writing `path` again without the role went.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
fn said_refreshed(path: &Path, r: std::io::Result<()>) {
    match r {
        Ok(()) => eprintln!(
            "floe: {} starts the role the settings file says now",
            path.display()
        ),
        Err(e) => eprintln!("floe: {}: {e}", path.display()),
    }
}

#[cfg(target_os = "linux")]
fn refresh_own_entries() {
    for (path, autostart) in [(paths::autostart(), true), (paths::menu(), false)] {
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(fixed) = role_free_entry(&text, autostart) {
            said_refreshed(&path, fs::write(&path, fixed));
        }
    }
}

/// The desktop entry `text` without the role a Floe before this one wrote
/// in it: the start at login (`autostart`) runs [`LOGIN_COMMAND`], the menu
/// entry the program alone. `None` when it has none.
#[cfg(any(target_os = "linux", test))]
// Its tests run on Linux only.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn role_free_entry(text: &str, autostart: bool) -> Option<String> {
    let mut changed = false;
    let lines: Vec<String> = text
        .lines()
        .map(|l| {
            if let Some(head) = l.strip_prefix("Exec=").and_then(without_role) {
                changed = true;
                return if autostart {
                    format!("Exec={head} {LOGIN_COMMAND}")
                } else {
                    format!("Exec={head}")
                };
            }
            if let Some(head) = l.strip_prefix("Comment=").and_then(|c| {
                c.strip_suffix(" (server)")
                    .or_else(|| c.strip_suffix(" (client)"))
            }) {
                changed = true;
                return format!("Comment={head}");
            }
            l.to_string()
        })
        .collect();
    changed.then(|| lines.join("\n") + "\n")
}

#[cfg(windows)]
fn refresh_own_entries() {
    let bin = program();
    match refresh_run(RUN_KEY, &bin) {
        None => {}
        Some(Ok(line)) => eprintln!("floe: the start at login runs {line} now"),
        Some(Err(e)) => eprintln!("floe: the start at login stays as it was: {e}"),
    }
    let at = paths::shortcut();
    if at.exists() && scoop_has_menu_entry() {
        // One is enough: Scoop's goes with the package.
        if let Err(e) = remove(&at) {
            eprintln!("floe: {}: {e}", at.display());
        }
        return;
    }
    if at.exists() && shortcut_args(&at).is_some_and(|a| outdated(&a, &conhost_args(&bin))) {
        match save_shortcut(&shortcut(&bin), &at) {
            Ok(()) => eprintln!("floe: {} starts Floe as it is installed now", at.display()),
            Err(e) => eprintln!("floe: {}: {e}", at.display()),
        }
    }
}

/// Whether Scoop keeps this Floe and made its Start menu entry
/// (`shortcuts` in packaging/scoop/floe.json), for this user or, installed
/// with `--global`, for all.
#[cfg(windows)]
fn scoop_has_menu_entry() -> bool {
    managed().is_some_and(|m| m.by == SCOOP_NAME)
        && ["APPDATA", "ProgramData"].iter().any(|root| {
            std::env::var_os(root).is_some_and(|r| {
                PathBuf::from(r)
                    .join(r"Microsoft\Windows\Start Menu\Programs\Scoop Apps\Floe.lnk")
                    .exists()
            })
        })
}

/// Writes the start at login in the Run key `key` again when it is one an
/// older Floe wrote ([`outdated`]) for `bin`: what it runs then. `None` when
/// it is left alone, also when it is not there: turned off, it stays off.
#[cfg(windows)]
fn refresh_run(key: &str, bin: &Path) -> Option<Result<String, Error>> {
    let now = registry_text(key, RUN_NAME)?;
    if !outdated(&now, &conhost_line(bin)) {
        return None;
    }
    let line = autostart_line(bin);
    Some(set_run(key, Some(&line)).map(|()| line))
}

/// Whether what an entry runs, `line`, is what an older Floe wrote: with a
/// role at its end, or `conhost`, what it ran through conhost.
#[cfg(any(windows, test))]
fn outdated(line: &str, conhost: &str) -> bool {
    without_role(line).is_some() || line.trim().eq_ignore_ascii_case(conhost)
}

/// What conhost was given to run `bin` without a console window, by Floe
/// 0.3.3 and older: the arguments of the Start menu entry.
#[cfg(any(windows, test))]
fn conhost_args(bin: &Path) -> String {
    format!("--headless \"{}\"", bin.display())
}

/// The start at login Floe 0.2.0 to 0.3.3 wrote.
#[cfg(any(windows, test))]
fn conhost_line(bin: &Path) -> String {
    format!("conhost.exe {} {LOGIN_COMMAND}", conhost_args(bin))
}

/// The text value `name` of the current user's registry key `key`
/// (`HKCU\...`), as it is there: what `reg query` prints loses the letters
/// outside the console's code page. `None` when it is not there.
#[cfg(windows)]
fn registry_text(key: &str, name: &str) -> Option<String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::HSTRING;
    let key = HSTRING::from(key.strip_prefix(r"HKCU\")?);
    let mut text = [0u16; 2048];
    let mut bytes = std::mem::size_of_val(&text) as u32;
    // SAFETY: the buffer is as long as said, and the names live through the
    // call.
    let got = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if got != ERROR_SUCCESS {
        return None;
    }
    let n = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    Some(String::from_utf16_lossy(&text[..n]))
}

/// What the shortcut file `at` runs its program with.
#[cfg(windows)]
fn shortcut_args(at: &Path) -> Option<String> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{HSTRING, Interface};
    // SAFETY: no reserved pointer, as in `save_shortcut`.
    let init = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    // SAFETY: COM is set up; the path and the buffer live through the
    // calls; the objects are let go of before COM is.
    let read = || -> windows::core::Result<String> {
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.cast::<IPersistFile>()?
                .Load(&HSTRING::from(at.as_os_str()), STGM_READ)?;
            let mut args = [0u16; 2048];
            link.GetArguments(&mut args)?;
            let n = args.iter().position(|&c| c == 0).unwrap_or(args.len());
            Ok(String::from_utf16_lossy(&args[..n]))
        }
    };
    let r = read();
    if init.is_ok() {
        // SAFETY: once for the CoInitializeEx that went through.
        unsafe { CoUninitialize() };
    }
    r.ok()
}

#[cfg(target_os = "macos")]
fn refresh_own_entries() {
    let path = paths::agent();
    let Ok(text) = fs::read_to_string(&path) else {
        return;
    };
    if let Some(fixed) = role_free_agent(&text) {
        said_refreshed(&path, fs::write(&path, fixed));
    }
}

/// The launch agent `text` running [`LOGIN_COMMAND`] in place of the role a
/// Floe before this one wrote in it; `None` when it has none.
#[cfg(any(target_os = "macos", test))]
fn role_free_agent(text: &str) -> Option<String> {
    let mut changed = false;
    let lines: Vec<String> = text
        .lines()
        .map(|l| match l.trim() {
            t @ ("<string>server</string>" | "<string>client</string>") => {
                changed = true;
                l.replace(t, &format!("<string>{LOGIN_COMMAND}</string>"))
            }
            _ => l.to_string(),
        })
        .collect();
    changed.then(|| lines.join("\n") + "\n")
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn refresh_own_entries() {}

/// Copies this program to `to`, unless it already runs from there.
#[cfg(not(target_os = "macos"))]
fn copy_self(to: &Path) -> std::io::Result<()> {
    let me = proto::exe::current_exe()?;
    if same_file(&me, to) {
        return Ok(());
    }
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    put_copy(&me, to)
}

/// Whether `a` and `b` lead to the same file; not when either is not there.
#[cfg(not(target_os = "macos"))]
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Puts a copy of the program `from` in place at `to`. It is written whole
/// beside it and on the disk first, so what is at `to` stays when that fails
/// (a full disk, the computer going down).
#[cfg(not(target_os = "macos"))]
fn put_copy(from: &Path, to: &Path) -> std::io::Result<()> {
    let _alone = crate::update::putting_alone()?;
    let new = to.with_extension("new");
    // A running copy cannot be overwritten on Windows; moving it aside can.
    let old = to.with_extension("old");
    let r = copy_program(from, &new).and_then(|()| crate::update::put_aside_and_in(&new, to, &old));
    let _ = fs::remove_file(if r.is_ok() { &old } else { &new });
    r
}

/// Copies the program `from` to `to`.
#[cfg(not(any(target_os = "macos", windows)))]
fn copy_program(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::copy(from, to)?;
    fs::File::open(to)?.sync_all()
}

/// Copies the program `from` to `to`: what is in it alone, as an update
/// writes it. `fs::copy` would also copy the mark of a downloaded file, with
/// which Windows looks the program up before it starts it at login (half a
/// minute without the internet), and asks before the Start menu starts it.
#[cfg(windows)]
fn copy_program(from: &Path, to: &Path) -> std::io::Result<()> {
    let program = fs::read(from)?;
    let mut f = fs::File::create(to)?;
    std::io::Write::write_all(&mut f, &program)?;
    f.sync_all()
}

/// Removes `p` if it is there.
fn remove(p: &Path) -> std::io::Result<()> {
    match fs::remove_file(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Removes the installed program at `bin`. Windows does not let the program
/// this process runs go (the settings window's Uninstall, or `floe
/// uninstall` of the installed program itself): it is moved aside, as an
/// update moves a running copy ([`crate::update::clean_old`]), and a
/// PowerShell takes it away once this process has ended, with the folder
/// `folder` when that is empty then. What was moved aside, if it was.
#[cfg(windows)]
fn remove_program(bin: &Path, folder: Option<&Path>) -> std::io::Result<Option<PathBuf>> {
    match remove(bin) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && runs_here(bin) => {
            let aside = bin.with_extension("old.exe");
            let _ = fs::remove_file(&aside);
            fs::rename(bin, &aside)?;
            if let Err(e) = remove_after_exit(&aside, folder) {
                eprintln!("floe: {} stays: {e}", aside.display());
            }
            Ok(Some(aside))
        }
        r => r.map(|()| None),
    }
}

/// Whether this process runs the program at `bin`.
#[cfg(windows)]
fn runs_here(bin: &Path) -> bool {
    let canon = |p: &Path| fs::canonicalize(p).ok();
    proto::exe::current_exe().is_ok_and(|me| canon(&me).is_some() && canon(&me) == canon(bin))
}

/// Starts a PowerShell without a window that removes the file at `path`
/// once this process has ended, and the empty folder `folder`. It gets a
/// console of its own, which PowerShell needs, but none of this process's
/// standard handles.
#[cfg(windows)]
fn remove_after_exit(path: &Path, folder: Option<&Path>) -> std::io::Result<()> {
    use std::process::Stdio;
    let script = remove_after_exit_script(std::process::id(), path, folder);
    hidden(POWERSHELL)
        .args(["-NoProfile", "-Command", &system_modules(&script)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

/// The PowerShell that waits for the process `pid` to end and removes the
/// file at `path`, then the folder `folder`, which is refused while anything
/// is in it.
#[cfg(any(windows, test))]
fn remove_after_exit_script(pid: u32, path: &Path, folder: Option<&Path>) -> String {
    let quoted = |p: &Path| crate::service::ps_quoted(&p.display().to_string());
    let folder = folder.map_or_else(String::new, |f| {
        format!(
            "; try {{ [IO.Directory]::Delete({}) }} catch {{ }}",
            quoted(f)
        )
    });
    format!(
        "Wait-Process -Id {pid} -ErrorAction SilentlyContinue; \
         Remove-Item -LiteralPath {} -Force -ErrorAction SilentlyContinue{folder}",
        quoted(path)
    )
}

/// Removes the folder `p` and what is in it, if it is there.
fn remove_dir(p: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// What the system said taking something away, as an [`Error`].
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn said(r: std::io::Result<()>) -> Result<(), Error> {
    r.map_err(|e| Error::System(e.to_string()))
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
    /// The installed program's version file: beside it, and on macOS
    /// outside the bundle, which a file put in would break the signature of.
    #[cfg(target_os = "linux")]
    pub fn version() -> PathBuf {
        bin().with_file_name(super::VERSION_FILE)
    }
    #[cfg(target_os = "macos")]
    pub fn version() -> PathBuf {
        state().join(super::VERSION_FILE)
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

/// A desktop entry that runs `bin`, with `command` when there is one: the
/// role comes from the settings file, so a role changed in the settings
/// window holds at the next start.
#[cfg(any(target_os = "linux", test))]
// Its tests run on Linux only.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn desktop_entry(bin: &Path, command: Option<&str>, autostart: bool) -> String {
    let command = command.map(|c| format!(" {c}")).unwrap_or_default();
    let mut s = format!(
        "[Desktop Entry]\nType=Application\nName=Floe\nComment=Share one mouse and keyboard between computers\nExec=\"{}\"{command}\nIcon=floe\nTerminal=false\nCategories=Utility;\nStartupWMClass=floe\n",
        bin.display()
    );
    if autostart {
        s.push_str("X-GNOME-Autostart-enabled=true\n");
    }
    s
}

/// Whether Floe starts at login: its entry is there, and not turned off in
/// the desktop's own startup settings.
#[cfg(target_os = "linux")]
pub fn autostart_enabled() -> bool {
    match fs::read(paths::autostart()) {
        Ok(text) => !turned_off(&String::from_utf8_lossy(&text)),
        Err(_) => false,
    }
}

/// Whether the desktop's startup settings turned the autostart entry `text`
/// off: they leave the file and say `Hidden=true` in it (KDE and the
/// Autostart specification, for which it is as good as removed) or
/// `X-GNOME-Autostart-enabled=false` (GNOME and the desktops after it).
#[cfg(any(target_os = "linux", test))]
// Its tests run on Linux only.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn turned_off(text: &str) -> bool {
    let mut ours = false;
    let mut off = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            ours = line == "[Desktop Entry]";
        } else if ours && let Some((key, value)) = line.split_once('=') {
            off |= matches!(
                (key.trim_end(), value.trim_start()),
                ("Hidden", "true") | ("X-GNOME-Autostart-enabled", "false")
            );
        }
    }
    off
}

/// Makes Floe start at login, as the role the settings file says, or not.
#[cfg(target_os = "linux")]
pub fn set_autostart(on: bool) -> Result<(), Error> {
    let path = paths::autostart();
    if !on {
        return said(remove(&path)).map_err(|e| Error::Remove(Part::AutostartEntry, Box::new(e)));
    }
    let bin = match managed() {
        Some(m) => m.program,
        None if paths::bin().exists() => paths::bin(),
        None => std::env::current_exe().map_err(|e| Error::NoProgram(e.to_string()))?,
    };
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(make(Part::AutostartFolder))?;
    }
    fs::write(&path, desktop_entry(&bin, Some(LOGIN_COMMAND), true))
        .map_err(make(Part::AutostartEntry))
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
    let entry = desktop_entry(&bin, Some("settings"), false) + "NoDisplay=true\n";
    let _ = icon.parent().map(fs::create_dir_all);
    let _ = fs::write(&icon, include_bytes!("../../assets/floe-256.png"));
    refresh_icon_cache(&icon);
    let _ = menu.parent().map(fs::create_dir_all);
    let _ = fs::write(&menu, entry);
}

#[cfg(target_os = "linux")]
fn do_install(_role: &str) -> Result<PathBuf, Error> {
    let managed = managed();
    if let Some(m) = &managed
        && m.has_menu
    {
        set_autostart(true)?;
        return Ok(m.program.clone());
    }
    let bin = match managed {
        Some(m) => m.program,
        None => {
            let bin = paths::bin();
            copy_self(&bin).map_err(make(Part::CopyProgram))?;
            if let Err(e) = write_version() {
                eprintln!("floe: cannot write {}: {e}", paths::version().display());
            }
            bin
        }
    };
    let icon = paths::icon();
    if let Some(d) = icon.parent() {
        fs::create_dir_all(d).map_err(make(Part::IconFolder))?;
    }
    fs::write(&icon, include_bytes!("../../assets/floe-256.png")).map_err(make(Part::Icon))?;
    refresh_icon_cache(&icon);
    let menu = paths::menu();
    if let Some(d) = menu.parent() {
        fs::create_dir_all(d).map_err(make(Part::MenuEntryFolder))?;
    }
    fs::write(&menu, desktop_entry(&bin, None, false)).map_err(make(Part::MenuEntry))?;
    set_autostart(true)?;
    Ok(bin)
}

/// Whether a server or client runs from the installed `program`: a process
/// of it has the one-instance lock's file, `lock`, open. Those of other
/// users do not say what they run.
#[cfg(target_os = "linux")]
fn installed_runs(program: &Path, lock: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let id = |p: &Path| fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    let Some(lock) = id(lock) else {
        return false;
    };
    // As /proc names it: with the links followed, and as it was named when
    // another was put in its place, by an update or by `put_copy`.
    let mut names: Vec<PathBuf> = fs::canonicalize(program).into_iter().collect();
    if let Some(dir) = program.parent().and_then(|d| fs::canonicalize(d).ok())
        && let Some(name) = program.file_name()
    {
        names.push(dir.join(name));
        names.push(dir.join(name).with_extension("old"));
    }
    let runs = |proc_: &Path| {
        fs::read_link(proc_.join("exe")).is_ok_and(|exe| {
            let exe = exe.as_os_str().as_bytes();
            let exe = exe.strip_suffix(b" (deleted)").unwrap_or(exe);
            names.iter().any(|n| n.as_os_str().as_bytes() == exe)
        })
    };
    let holds = |proc_: &Path| {
        fs::read_dir(proc_.join("fd"))
            .is_ok_and(|fds| fds.flatten().any(|fd| id(&fd.path()) == Some(lock)))
    };
    fs::read_dir("/proc").is_ok_and(|all| {
        all.flatten()
            .filter(|p| p.file_name().as_bytes().iter().all(u8::is_ascii_digit))
            .any(|p| runs(&p.path()) && holds(&p.path()))
    })
}

#[cfg(target_os = "linux")]
fn do_uninstall(purge: bool) -> Vec<(Part, Result<(), Error>)> {
    let managed = managed();
    let program = managed
        .as_ref()
        .map_or_else(paths::bin, |m| m.program.clone());
    let mut out = Vec::new();
    // Asked to quit first: it would keep running, and make the folders and
    // files removed below again. One started from elsewhere (a downloaded
    // file) is not the one uninstalled.
    let lock = crate::live::dir().map(|d| d.join(crate::LOCK_NAME));
    if lock.is_some_and(|l| installed_runs(&program, &l))
        && let Err(e) = stop_running(true)
    {
        out.push((Part::RunningFloe, Err(e)));
    }
    out.push((Part::AutostartEntry, said(remove(&paths::autostart()))));
    // A package's program, menu entry and icon go with the package.
    if !managed.as_ref().is_some_and(|m| m.has_menu) {
        out.push((Part::MenuEntry, said(remove(&paths::menu()))));
        out.push((Part::Icon, said(remove(&paths::icon()))));
    }
    if managed.is_none() {
        out.push((Part::Program, said(remove(&paths::bin()))));
        let _ = remove(&paths::version());
    }
    if purge {
        out.push((Part::Permissions, said(remove_dir(&paths::state()))));
        let locks = crate::live::dir();
        let received = remove_cache(&paths::cache(), locks.as_deref());
        out.push((Part::ReceivedFiles, said(received)));
        if let Some(dir) = config::path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            out.push((Part::Settings, said(remove_dir(&dir))));
        }
        if let Some(dir) = locks {
            let own = dir == paths::cache();
            out.push((Part::Locks, said(remove_locks(&dir, own))));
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
    pub fn version() -> PathBuf {
        dir().join(super::VERSION_FILE)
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

/// Where Windows keeps which programs of [`RUN_KEY`] the user turned off in
/// Task Manager or Settings, by the same names ([`run_turned_off`]).
#[cfg(windows)]
const APPROVED_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";

/// The name of Floe's value in [`RUN_KEY`].
#[cfg(windows)]
const RUN_NAME: &str = "Floe";

/// Windows PowerShell, in [`system_dir`].
#[cfg(any(windows, test))]
const POWERSHELL: &str = r"WindowsPowerShell\v1.0\powershell.exe";

/// Windows' system folder, asked of Windows rather than read from the
/// environment, which the user can change for the elevated Floe too.
#[cfg(windows)]
fn system_dir() -> PathBuf {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    let mut buf = [0u16; 260];
    // SAFETY: the buffer is as long as said.
    let n = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return PathBuf::from(r"C:\Windows\System32");
    }
    PathBuf::from(std::ffi::OsString::from_wide(&buf[..n]))
}

/// `program`, a console program in [`system_dir`], run without a console
/// window of its own: the settings window opened by a double-click has let
/// its console go (see main.rs), and Windows would open a new window for
/// each one. By its full path: a program named alone is looked for in
/// Floe's own folder and on the PATH too, where the user can put another,
/// and Floe may be running as administrator.
#[cfg(windows)]
pub(crate) fn hidden(program: &str) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = Command::new(system_dir().join(program));
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// `script`, told first to find commands only in the modules Windows itself
/// has, beside PowerShell. Else PowerShell looks for them first in a folder
/// of the user's Documents and where the user's `PSModulePath` says, also
/// as administrator. Said in the script and not in the environment it is
/// started with: PowerShell adds the user's folder to that one as it starts,
/// and one started through UAC gets the user's.
#[cfg(any(windows, test))]
fn system_modules(script: &str) -> String {
    format!("$env:PSModulePath = $PSHOME + '\\Modules'; {script}")
}

/// Runs PowerShell with `script`; with `elevated`, in a new PowerShell
/// started through UAC, waiting for it.
#[cfg(windows)]
pub(crate) fn powershell(script: &str, elevated: bool) -> std::io::Result<bool> {
    let script = if elevated {
        elevated_script(&system_dir().join(POWERSHELL), script)
    } else {
        script.to_string()
    };
    hidden(POWERSHELL)
        .args(["-NoProfile", "-Command", &system_modules(&script)])
        .status()
        .map(|s| s.success())
}

/// Runs PowerShell with `script`, not elevated, and gives what it wrote,
/// read as UTF-8 (`script` sets the console's output to it): a path with
/// letters outside the console's code page reads back as it is.
#[cfg(windows)]
fn powershell_output(script: &str) -> std::io::Result<String> {
    let out = hidden(POWERSHELL)
        .args(["-NoProfile", "-Command", &system_modules(script)])
        .output()?;
    if !out.status.success() {
        return Err(std::io::Error::other(format!(
            "PowerShell ended with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The PowerShell that runs `script` in a new PowerShell, the program at
/// `powershell`, started through UAC, waits for it and ends as it did. The
/// script, with Windows' own modules alone ([`system_modules`]), is one
/// argument of the new PowerShell's command line, quoted as Windows reads it
/// back, and that line one single-quoted string here: neither PowerShell
/// reads a `$`, a backtick or a quote of a path in it.
#[cfg(any(windows, test))]
fn elevated_script(powershell: &Path, script: &str) -> String {
    let line = format!(
        "-NoProfile -Command {}",
        crate::service::quote_arg(&system_modules(script))
    );
    format!(
        "try {{ $p = Start-Process {} -Verb RunAs -Wait -PassThru -WindowStyle Hidden \
         -ErrorAction Stop -ArgumentList {}; exit $p.ExitCode }} catch {{ exit 1 }}",
        crate::service::ps_quoted(&powershell.display().to_string()),
        crate::service::ps_quoted(&line)
    )
}

/// Whether Floe starts at login: the Run key has it, and it is not turned
/// off in Windows' own startup settings.
#[cfg(windows)]
pub fn autostart_enabled() -> bool {
    run_value(RUN_KEY).is_some() && !turned_off_in_windows()
}

/// Whether the user turned Floe's start at login off in Task Manager or
/// Settings.
#[cfg(windows)]
fn turned_off_in_windows() -> bool {
    run_value(APPROVED_KEY).is_some_and(|v| run_turned_off(&v))
}

/// What `reg query` says of Floe's value in `key`; `None` when it has none.
#[cfg(windows)]
fn run_value(key: &str) -> Option<String> {
    let out = hidden("reg.exe")
        .args(["query", key, "/v", RUN_NAME])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether the value of `StartupApproved` in `query`, what `reg query` wrote
/// of it, says turned off: its first byte is then odd (`03`, `01`), and
/// even (`02`, `06`) when on. Microsoft does not document it.
#[cfg(any(windows, test))]
fn run_turned_off(query: &str) -> bool {
    let mut words = query
        .split_whitespace()
        .skip_while(|w| *w != "REG_BINARY")
        .skip(1);
    words
        .next()
        .and_then(|hex| u8::from_str_radix(hex.get(..2)?, 16).ok())
        .is_some_and(|first| first & 1 == 1)
}

/// The program of this user's Floe: the package's when a package manager
/// keeps Floe, else the copy Install put in its place, else this one.
#[cfg(windows)]
pub(crate) fn user_program() -> Option<PathBuf> {
    match managed() {
        Some(m) => Some(m.program),
        None if paths::bin().exists() => Some(paths::bin()),
        None => std::env::current_exe().ok(),
    }
}

/// What the Run key starts at login: `bin` itself running [`LOGIN_COMMAND`];
/// a GUI program, it gets no console window. Not through conhost: at a login
/// where no console program ran before it, the console driver is not loaded
/// yet, and conhost ends at once with "path not found".
#[cfg(any(windows, test))]
fn autostart_line(bin: &Path) -> String {
    format!("\"{}\" {LOGIN_COMMAND}", bin.display())
}

/// Makes Floe start at login, as the role the settings file says, or not.
#[cfg(windows)]
pub fn set_autostart(on: bool) -> Result<(), Error> {
    if !on {
        // What Windows keeps of its being turned off there would stay behind.
        for key in [RUN_KEY, APPROVED_KEY] {
            if run_value(key).is_some() {
                set_run(key, None)?;
            }
        }
        return Ok(());
    }
    let bin = match managed() {
        Some(m) => m.program,
        None if paths::bin().exists() => paths::bin(),
        None => std::env::current_exe().map_err(|e| Error::NoProgram(e.to_string()))?,
    };
    set_run(RUN_KEY, Some(&autostart_line(&bin)))?;
    // Windows would go on not starting it.
    if turned_off_in_windows() {
        set_run(APPROVED_KEY, None)?;
    }
    Ok(())
}

/// Has the Run key `key` run `line` as Floe's, or nothing.
#[cfg(windows)]
fn set_run(key: &str, line: Option<&str>) -> Result<(), Error> {
    let mut reg = hidden("reg.exe");
    match line {
        Some(line) => reg.args(["add", key, "/v", RUN_NAME, "/t", "REG_SZ", "/d", line, "/f"]),
        None => reg.args(["delete", key, "/v", RUN_NAME, "/f"]),
    };
    let ok = reg
        .output()
        .map_err(make(Part::Autostart))?
        .status
        .success();
    if ok { Ok(()) } else { Err(Error::RegFailed) }
}

#[cfg(windows)]
fn do_install(role: &str) -> Result<PathBuf, Error> {
    let bin = match managed() {
        Some(m) => m.program,
        None => {
            let bin = paths::bin();
            copy_self(&bin).map_err(make(Part::CopyProgram))?;
            if let Err(e) = write_version() {
                eprintln!("floe: cannot write {}: {e}", paths::version().display());
            }
            bin
        }
    };
    set_autostart(true)?;
    let icon = paths::icon();
    let wrote = icon
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| fs::write(&icon, ICON));
    if let Err(e) = wrote {
        eprintln!("floe: no icon for the notifications: {e}");
    }
    if !scoop_has_menu_entry()
        && let Err(e) = save_shortcut(&shortcut(&bin), &paths::shortcut())
    {
        eprintln!("floe: no Start menu entry: {e}");
    }
    if role == "server" {
        let port = server_port();
        let rules = firewall_rules(&bin, port);
        println!(
            "floe: asking Windows to allow the server through the firewall \
             (TCP and UDP port {port}, on private, domain and public networks)"
        );
        let asked = firewall_asked();
        if !powershell(&rules, true).unwrap_or(false) {
            // The server started right after does not ask again at once.
            if let Some(asked) = asked {
                let _ = fs::write(asked, "declined");
            }
            return Err(Error::Firewall(bin));
        }
        if let Some(asked) = asked {
            let _ = fs::remove_file(asked);
        }
    }
    Ok(bin)
}

/// Beside the settings: Install asked the firewall to let the server in
/// and was declined (UAC on Windows, the administrator password on macOS),
/// so the server it starts right after does not ask again at once
/// ([`ASK_DECLINED_AGE`]).
#[cfg(any(windows, target_os = "macos"))]
fn firewall_asked() -> Option<PathBuf> {
    Some(config::path()?.with_file_name("firewall.asked"))
}

/// Install's declined prompt older than this is from a start that did not
/// come: the next start asks.
#[cfg(any(windows, target_os = "macos", test))]
const ASK_DECLINED_AGE: Duration = Duration::from_secs(60);

/// Install makes the server's firewall rules only for a server, and they
/// can go or stop fitting since: one installed as a client and turned into
/// a server, rules taken away or turned off, a program in another place
/// than the rules name (a package manager's update, another copy), or a
/// rule of Windows' own that blocks Floe's program (made when its "allow
/// access" prompt was cancelled), which wins over Floe's rules. So each
/// start of a server as the installed or package-managed Floe looks at the
/// rules, on a thread of its own, and when they do not let the server in
/// asks for them again (UAC), once for that start, also after an earlier
/// decline; only not right after Install was declined. Left as they are
/// when a client starts: a UAC prompt at each change of role for rules that
/// only let Floe's own program in on the server's port.
#[cfg(windows)]
pub fn allow_server(role: &str) {
    let asked = firewall_asked();
    let declined = asked
        .as_deref()
        .is_some_and(|a| take_declined_at(a, std::time::SystemTime::now(), ASK_DECLINED_AGE));
    if !checks_server_rules(role, compared()) {
        return;
    }
    let Some(bin) = user_program() else {
        return;
    };
    let port = server_port();
    let asking = move || {
        let faults = match powershell_output(&server_rules_check(&bin)) {
            Ok(out) => rule_faults(&out, &bin, port),
            Err(e) => {
                eprintln!("floe: cannot look at the Windows Firewall rules: {e}");
                return;
            }
        };
        if faults.is_empty() {
            eprintln!(
                "floe: Windows Firewall rules let the server in on port {port} ({})",
                bin.display()
            );
            return;
        }
        for f in &faults {
            eprintln!("floe: Windows Firewall: {f}");
        }
        if declined {
            eprintln!(
                "floe: not asking again right after Install was declined; \
                 the next start asks again"
            );
            return;
        }
        eprintln!(
            "floe: asking Windows to allow the server through the firewall \
             (TCP and UDP port {port} for {}, on private, domain and public networks)",
            bin.display()
        );
        if powershell(&firewall_rules(&bin, port), true).unwrap_or(false) {
            eprintln!("floe: allowed: Windows Firewall lets the server in on port {port}");
        } else {
            eprintln!(
                "floe: declined (UAC cancelled?): clients cannot connect until the \
                 firewall lets the server in; the next start asks again"
            );
        }
    };
    if let Err(e) = std::thread::Builder::new()
        .name("firewall".into())
        .spawn(asking)
    {
        eprintln!("floe: cannot ask to allow the server through the firewall: {e}");
    }
}

/// As on Windows, for the macOS application firewall: the program it lets
/// in can stop being let in since Install (one installed as a client and
/// turned into a server, the firewall turned on later, Floe taken out of
/// its list or set to block there, as macOS's own "accept incoming
/// connections" prompt declined does, a Homebrew upgrade into another
/// Cellar folder). So each start of a server as the installed or
/// package-managed Floe looks at the firewall, on a thread of its own, and
/// while it is on and does not let Floe's program in asks for an
/// administrator password to put it in its list of allowed apps, once for
/// that start, also after an earlier decline; only not right after Install
/// was declined. While the firewall blocks all incoming connections no app
/// is let in: it does not ask, and says why in the log.
#[cfg(target_os = "macos")]
pub fn allow_server(role: &str) {
    let declined = firewall_asked()
        .as_deref()
        .is_some_and(|a| take_declined_at(a, std::time::SystemTime::now(), ASK_DECLINED_AGE));
    if !checks_server_rules(role, compared()) {
        return;
    }
    let Some(program) = firewall_program() else {
        return;
    };
    let asking = move || {
        let shown = program.display();
        let note = || {
            eprintln!("floe: macOS firewall: not allowed ({shown})");
            eprintln!("floe: {MAC_ASKING}");
        };
        match mac_let_in(&program, !declined, note) {
            LetIn::Open(wall) => eprintln!("floe: macOS firewall: {} ({shown})", wall.word()),
            LetIn::Allowed => eprintln!("floe: allowed: the macOS firewall lets Floe in ({shown})"),
            LetIn::NotAsked => eprintln!(
                "floe: macOS firewall: not allowed ({shown}); not asking again right after \
                 Install was declined; the next start asks again"
            ),
            LetIn::BlocksAll => eprintln!("floe: {MAC_BLOCKS_ALL}"),
            LetIn::Unknown(e) => {
                eprintln!("floe: cannot tell whether the macOS firewall lets Floe in: {e}")
            }
            LetIn::Failed(e) => eprintln!(
                "floe: declined ({e}): clients cannot connect until the macOS firewall lets \
                 Floe in; the next start asks again"
            ),
        }
    };
    if let Err(e) = std::thread::Builder::new()
        .name("firewall".into())
        .spawn(asking)
    {
        eprintln!("floe: cannot ask to let the server through the macOS firewall: {e}");
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn allow_server(_role: &str) {}

/// The macOS application firewall's tool. Reading its state needs no
/// administrator; changing its list does.
#[cfg(any(target_os = "macos", test))]
const SOCKETFILTERFW: &str = "/usr/libexec/ApplicationFirewall/socketfilterfw";

/// What a server says, in the log or on the command line, right before it
/// asks for the administrator password.
#[cfg(target_os = "macos")]
const MAC_ASKING: &str = "asking macOS for an administrator password to let the server \
     through the firewall (Floe's program in its list of allowed apps)";

/// Why a server is not let through the macOS firewall while it blocks all
/// incoming connections, as the log says it. The settings window says it
/// in its language ([`crate::error_text::E::MacFirewallBlocksAll`]).
#[cfg(any(target_os = "macos", test))]
pub const MAC_BLOCKS_ALL: &str = "the macOS firewall blocks all incoming connections, so \
     clients cannot connect: turn off \"Block all incoming connections\" in System Settings > \
     Network > Firewall > Options";

/// How the macOS application firewall stands to Floe's program.
#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum MacWall {
    /// The firewall is off: it lets every app in.
    Off,
    /// It blocks all incoming connections: no app in its list is let in.
    BlocksAll,
    /// It lets the program in.
    Allowed,
    /// It does not: the program is not in its list, or blocked there.
    NotAllowed,
    /// Its state could not be told: what `socketfilterfw` said.
    Unknown(String),
}

#[cfg(any(target_os = "macos", test))]
impl MacWall {
    /// As `floe macos-firewall state` prints it.
    fn word(&self) -> String {
        match self {
            MacWall::Off => "off".into(),
            MacWall::BlocksAll => "blocks all".into(),
            MacWall::Allowed => "allowed".into(),
            MacWall::NotAllowed => "not allowed".into(),
            MacWall::Unknown(e) => format!("unknown: {e}"),
        }
    }
}

/// How the macOS firewall stands to `program`, from what `socketfilterfw`
/// says to `--getglobalstate` (`global`), `--getblockall` (`block_all`) and
/// `--listapps` (`apps`). The older global state 2 is the firewall on for
/// essential services only: all incoming connections blocked.
#[cfg(any(target_os = "macos", test))]
fn mac_wall(global: &str, block_all: &str, apps: &str, program: &Path) -> MacWall {
    let lower = global.to_ascii_lowercase();
    let state = lower
        .split_once("state = ")
        .and_then(|(_, rest)| rest.chars().next())
        .and_then(|c| c.to_digit(10));
    let on = match state {
        Some(0) => false,
        Some(2) => return MacWall::BlocksAll,
        Some(_) => true,
        None if lower.contains("disabled") => false,
        None if lower.contains("enabled") => true,
        None => return MacWall::Unknown(global.trim().to_string()),
    };
    if !on {
        return MacWall::Off;
    }
    if says_enabled(block_all) {
        return MacWall::BlocksAll;
    }
    match mac_listed(apps, program) {
        Some(true) => MacWall::Allowed,
        _ => MacWall::NotAllowed,
    }
}

/// Whether `--getblockall` says all incoming connections are blocked:
/// "Block all ENABLED!" on older macOS, "... set to enabled." on newer.
#[cfg(any(target_os = "macos", test))]
fn says_enabled(said: &str) -> bool {
    let lower = said.to_ascii_lowercase();
    lower.contains("enabled") && !lower.contains("disabled")
}

/// Whether `--listapps` lists `program`, or the app bundle it is in, and
/// lets it in: `None` when not listed. Each app is a line `N : PATH`, and
/// the line after it says `( Allow incoming connections )` or
/// `( Block incoming connections )`.
#[cfg(any(target_os = "macos", test))]
fn mac_listed(apps: &str, program: &Path) -> Option<bool> {
    let bundle = bundle_of(program);
    let mut lines = apps.lines();
    while let Some(line) = lines.next() {
        let Some((n, path)) = line.split_once(':') else {
            continue;
        };
        let n = n.trim();
        if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let path = Path::new(path.trim());
        if path != program && Some(path) != bundle.as_deref() {
            continue;
        }
        let says = lines
            .find(|l| !l.trim().is_empty())
            .unwrap_or_default()
            .to_ascii_lowercase();
        return Some(says.contains("allow") && !says.contains("block"));
    }
    None
}

/// `s` as one word of `sh`: in single quotes, each of its own written as
/// `'\''`.
#[cfg(any(target_os = "macos", test))]
fn sh_quoted(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `s` as an AppleScript string literal.
#[cfg(any(target_os = "macos", test))]
fn applescript_quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The shell command that puts `program` in the firewall's list through
/// `tool` (`socketfilterfw`) and lets it in there.
#[cfg(any(target_os = "macos", test))]
fn mac_allow_script(tool: &str, program: &Path) -> String {
    let tool = sh_quoted(tool);
    let program = sh_quoted(&program.to_string_lossy());
    format!("{tool} --add {program} && {tool} --unblockapp {program}")
}

/// The AppleScript that runs `script` as root once an administrator's
/// password is given: macOS's own password prompt.
#[cfg(any(target_os = "macos", test))]
fn admin_applescript(script: &str) -> String {
    format!(
        "do shell script {} with administrator privileges",
        applescript_quoted(script)
    )
}

/// What letting Floe through the macOS firewall came to.
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
enum LetIn {
    /// Nothing to do: the firewall is off or lets Floe in already (which
    /// of the two).
    Open(MacWall),
    /// Let in now, the administrator password given.
    Allowed,
    /// Not let in, and not asked as told.
    NotAsked,
    /// All incoming connections are blocked: not asked.
    BlocksAll,
    /// Its state could not be told: not asked.
    Unknown(String),
    /// Asked, and not let in: what was said.
    Failed(String),
}

/// What a firewall standing as `wall` to Floe's program comes to without
/// asking for the administrator password: `None` when it is to be asked,
/// that is while the firewall is on, does not let the program in and does
/// not block all incoming connections, and `ask` says to.
#[cfg(any(target_os = "macos", test))]
fn without_asking(wall: MacWall, ask: bool) -> Option<LetIn> {
    match wall {
        MacWall::Off | MacWall::Allowed => Some(LetIn::Open(wall)),
        MacWall::BlocksAll => Some(LetIn::BlocksAll),
        MacWall::Unknown(e) => Some(LetIn::Unknown(e)),
        MacWall::NotAllowed if ask => None,
        MacWall::NotAllowed => Some(LetIn::NotAsked),
    }
}

/// Runs `socketfilterfw` with `arg`: what it said, or what went wrong.
#[cfg(target_os = "macos")]
fn socketfilterfw(arg: &str) -> Result<String, String> {
    let out = Command::new(SOCKETFILTERFW)
        .arg(arg)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{SOCKETFILTERFW}: {e}"))?;
    let mut said = String::from_utf8_lossy(&out.stdout).into_owned();
    said.push_str(&String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(said)
    } else {
        Err(format!("{SOCKETFILTERFW} {arg}: {}", said.trim()))
    }
}

/// How the macOS firewall stands to `program` now. Without administrator:
/// read only.
#[cfg(target_os = "macos")]
fn mac_wall_now(program: &Path) -> MacWall {
    let global = match socketfilterfw("--getglobalstate") {
        Ok(s) => s,
        Err(e) => return MacWall::Unknown(e),
    };
    // Each read only when it may change the answer.
    match mac_wall(&global, "", "", program) {
        MacWall::NotAllowed => {}
        other => return other,
    }
    let block_all = socketfilterfw("--getblockall").unwrap_or_default();
    if says_enabled(&block_all) {
        return MacWall::BlocksAll;
    }
    let apps = socketfilterfw("--listapps").unwrap_or_default();
    mac_wall(&global, &block_all, &apps, program)
}

/// Whether the macOS firewall blocks all incoming connections now, for
/// the settings window of a server.
pub fn mac_firewall_blocks_all() -> bool {
    #[cfg(target_os = "macos")]
    {
        let Ok(global) = socketfilterfw("--getglobalstate") else {
            return false;
        };
        let block_all = socketfilterfw("--getblockall").unwrap_or_default();
        mac_wall(&global, &block_all, "", Path::new("")) == MacWall::BlocksAll
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Lets `program` through the macOS firewall, when it is on and does not
/// yet and `ask` says to: macOS asks for an administrator password once,
/// `asking` called right before. Not asked while all incoming connections
/// are blocked, as no app is let in then.
#[cfg(target_os = "macos")]
fn mac_let_in(program: &Path, ask: bool, asking: impl FnOnce()) -> LetIn {
    if let Some(done) = without_asking(mac_wall_now(program), ask) {
        return done;
    }
    asking();
    let script = admin_applescript(&mac_allow_script(SOCKETFILTERFW, program));
    let out = match Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(out) => out,
        Err(e) => return LetIn::Failed(format!("osascript: {e}")),
    };
    if !out.status.success() {
        return LetIn::Failed(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    match mac_wall_now(program) {
        MacWall::Allowed | MacWall::Off => LetIn::Allowed,
        other => LetIn::Failed(format!("the firewall says {}", other.word())),
    }
}

/// The program the macOS firewall is told to let in: the one that starts
/// at login, the package's when Homebrew keeps Floe, as the file it is
/// (Homebrew's is a link into its Cellar).
#[cfg(target_os = "macos")]
fn firewall_program() -> Option<PathBuf> {
    let program = managed().map_or_else(paths::bin, |m| m.program);
    fs::canonicalize(program).ok()
}

/// `floe macos-firewall state|script|applescript`, not in the usage: how
/// the macOS firewall stands to the installed Floe as a server reads it,
/// the shell command that lets it in, or the AppleScript that runs that
/// command after macOS's administrator password prompt. For the macOS
/// checks, which cannot type a password.
pub fn mac_firewall_command(args: &[String]) -> ExitCode {
    #[cfg(target_os = "macos")]
    {
        let Some(program) = firewall_program() else {
            return fail("macos-firewall: Floe is not installed");
        };
        match args.first().map(String::as_str) {
            Some("state") => println!("{}", mac_wall_now(&program).word()),
            Some("script") => println!("{}", mac_allow_script(SOCKETFILTERFW, &program)),
            Some("applescript") => println!(
                "{}",
                admin_applescript(&mac_allow_script(SOCKETFILTERFW, &program))
            ),
            _ => return fail("macos-firewall: say state, script or applescript"),
        }
        ExitCode::SUCCESS
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = args;
        fail("macos-firewall: for macOS")
    }
}

/// The Start menu entry: it runs `target`, shows the program's icon, and
/// carries the app id of Floe's windows and toasts (notify.rs), so that the
/// taskbar groups and pins them as one.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
struct Shortcut {
    target: String,
    args: String,
    icon: String,
    app_id: &'static str,
}

/// The Start menu entry for `bin`: the program itself, as at login
/// ([`autostart_line`]). No role: started from it, Floe runs as the settings
/// file says and opens the settings window, as the downloaded program does.
#[cfg(any(windows, test))]
fn shortcut(bin: &Path) -> Shortcut {
    Shortcut {
        target: bin.display().to_string(),
        args: String::new(),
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
/// Inbound rules that block the program at `bin` go first: a block wins
/// over an allow, and Windows makes such rules itself when its own "allow
/// access" prompt for the program is cancelled.
#[cfg(any(windows, test))]
fn firewall_rules(bin: &Path, port: u16) -> String {
    let program = crate::service::ps_quoted(&bin.display().to_string());
    let rule = |proto: &str| {
        format!(
            "New-NetFirewallRule -DisplayName 'Floe server ({proto})' -Direction Inbound \
             -Program {program} -Protocol {proto} -LocalPort {port} -Profile Any \
             -Action Allow"
        )
    };
    format!(
        "{}; Remove-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' \
         -ErrorAction SilentlyContinue; {}; {}",
        program_block_rules(&program, "Remove-NetFirewallRule"),
        rule("TCP"),
        rule("UDP")
    )
}

/// The PowerShell that sends the inbound rules blocking the program
/// `program` (already quoted for PowerShell) to `then`. A rule's program
/// may be written with environment variables or in other letter case.
#[cfg(any(windows, test))]
fn program_block_rules(program: &str, then: &str) -> String {
    format!(
        "Get-NetFirewallApplicationFilter -All | Where-Object {{ \
         [Environment]::ExpandEnvironmentVariables($_.Program) -eq {program} }} | \
         Get-NetFirewallRule | Where-Object {{ $_.Direction -eq 'Inbound' -and \
         $_.Action -eq 'Block' }} | {then}"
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
    if !hidden("reg.exe")
        .args(["query", &key])
        .output()?
        .status
        .success()
    {
        return Ok(());
    }
    if hidden("reg.exe")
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
fn do_uninstall(purge: bool) -> Vec<(Part, Result<(), Error>)> {
    // A running floe.exe cannot be removed: it quits first.
    if let Err(e) = stop_running(true) {
        return vec![(Part::RunningFloe, Err(e))];
    }
    let _ = set_autostart(false);
    let mut out = vec![(Part::StartMenuEntry, said(remove(&paths::shortcut())))];
    out.push((
        Part::CopyPlaceholders,
        clip::files::cloud_win::remove().map_err(|e| Error::System(e.to_string())),
    ));
    out.push((Part::NotificationName, said(forget_app_id())));
    out.push((Part::NotificationIcon, said(remove(&paths::icon()))));
    // Asks for UAC only when the service is there.
    out.push((
        Part::Helper,
        crate::service::turn_off_with_floe().map_err(Error::Helper),
    ));
    // Asks for UAC only when a server installed rules, or the input helper
    // made the user's Floe's and was turned off before.
    let (found, gone) = uninstall_firewall();
    if powershell(&found, false).unwrap_or(false) {
        let _ = powershell(&gone, true);
    }
    // A package's program goes with the package. Last: the steps before
    // run this program as administrator, which may be the one going.
    let dir = paths::dir();
    let program = managed().is_none().then_some(|| {
        let left = remove_program(&paths::bin(), purge.then_some(dir.as_path()));
        let _ = remove(&paths::version());
        left
    });
    out.extend(program_and_files(&dir, program, purge));
    if purge && let Some(dir) = config::path().and_then(|p| p.parent().map(Path::to_path_buf)) {
        out.push((Part::Settings, said(remove_dir(&dir))));
    }
    if purge && let Some(dir) = crate::live::dir() {
        out.push((Part::Locks, said(remove_locks(&dir, false))));
    }
    out
}

/// Removes the program with `program` (`None`: it goes with its package),
/// then, with `purge`, what else is in its folder `dir`. In this order: a
/// folder with a program in it that runs does not go, and what `program`
/// leaves there until this process ends stays.
#[cfg(any(windows, test))]
// Its tests run where there is no `said`.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "macos", windows)),
    allow(dead_code)
)]
fn program_and_files(
    dir: &Path,
    program: Option<impl FnOnce() -> std::io::Result<Option<PathBuf>>>,
    purge: bool,
) -> Vec<(Part, Result<(), Error>)> {
    let mut out = Vec::new();
    let mut left = None;
    if let Some(program) = program {
        let gone = program();
        out.push((
            Part::Program,
            said(gone.map(|l| {
                left = l;
            })),
        ));
    }
    if purge {
        out.push((
            Part::ReceivedFiles,
            said(match &left {
                Some(left) => clear_dir_but(dir, |p| p == left),
                None => remove_dir(dir),
            }),
        ));
    }
    out
}

/// Removes what is in the folder `dir` except what `keep` says; the first
/// that could not go, after the others.
fn clear_dir_but(dir: &Path, keep: impl Fn(&Path) -> bool) -> std::io::Result<()> {
    let mut failed = Ok(());
    for e in fs::read_dir(dir)? {
        let e = e?;
        let path = e.path();
        if keep(&path) {
            continue;
        }
        let gone = if e.file_type()?.is_dir() {
            remove_dir(&path)
        } else {
            // A link to a folder goes as a folder on Windows.
            remove(&path).or_else(|e| fs::remove_dir(&path).map_err(|_| e))
        };
        failed = failed.and(gone);
    }
    failed
}

/// Whether a server or client starting as `role`, this program being as
/// `compared` to the installed one, looks at the firewall (the Windows
/// Firewall rules, the macOS application firewall) that lets the server
/// in: a server started as the installed or package-managed Floe, at
/// every start.
#[cfg(any(windows, target_os = "macos", test))]
fn checks_server_rules(role: &str, compared: Compared) -> bool {
    role == "server" && matches!(compared, Compared::Installed | Compared::Managed)
}

/// Whether Install's declined prompt, noted at `mark`, was at most `age`
/// before `now`: the server started right after it does not ask again.
/// The mark is taken away as read, so only that one start does not ask.
/// One of Floe 0.3.1 or before (the port or program a server asked for)
/// is old.
#[cfg(any(windows, target_os = "macos", test))]
fn take_declined_at(mark: &Path, now: std::time::SystemTime, age: Duration) -> bool {
    let Ok(modified) = fs::metadata(mark).and_then(|m| m.modified()) else {
        return false;
    };
    let _ = fs::remove_file(mark);
    now.duration_since(modified).unwrap_or_default() < age
}

/// The PowerShell that writes, one line each, the server's rules and the
/// inbound rules blocking the program at `bin`: [`RULE_LINE`], then the
/// rule's name, enabled, direction, action, protocol, local ports and
/// program, apart by tabs ([`rule_faults`] reads them). Its output is UTF-8.
#[cfg(any(windows, test))]
fn server_rules_check(bin: &Path) -> String {
    let program = crate::service::ps_quoted(&bin.display().to_string());
    let names: Vec<String> = SERVER_RULES
        .iter()
        .map(|n| crate::service::ps_quoted(n))
        .collect();
    format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         $own = @(Get-NetFirewallRule -DisplayName {} -ErrorAction SilentlyContinue); \
         $blocks = @({}); \
         foreach ($r in $own + $blocks) {{ \
         $a = $r | Get-NetFirewallApplicationFilter; $f = $r | Get-NetFirewallPortFilter; \
         @('{RULE_LINE}', $r.DisplayName, $r.Enabled, $r.Direction, $r.Action, $f.Protocol, \
         (@($f.LocalPort) -join ','), [Environment]::ExpandEnvironmentVariables($a.Program)) \
         -join [char]9 }}",
        names.join(","),
        program_block_rules(&program, "Write-Output")
    )
}

/// What starts each line of a rule [`server_rules_check`] writes.
#[cfg(any(windows, test))]
const RULE_LINE: &str = "floe-rule";

/// Why the Windows Firewall does not let the server in, as
/// [`rule_faults`] reads it.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum RuleFault {
    /// No rule of that name (`Floe server (TCP)`).
    Missing(String),
    /// The rule is there but turned off.
    Disabled(String),
    /// The rule does not allow (blocks) or is not for incoming connections.
    NotAllowing(String),
    /// The rule is for other ports than the server's.
    OtherPort(String, String),
    /// The rule lets another program in than the one the server runs as.
    OtherProgram(String, String),
    /// A rule blocks the server's program, which wins over an allow.
    Blocked(String),
}

impl std::fmt::Display for RuleFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RuleFault::Missing(n) => write!(f, "rule '{n}' is missing"),
            RuleFault::Disabled(n) => write!(f, "rule '{n}' is turned off"),
            RuleFault::NotAllowing(n) => {
                write!(f, "rule '{n}' does not allow incoming connections")
            }
            RuleFault::OtherPort(n, p) => write!(f, "rule '{n}' is for port {p}"),
            RuleFault::OtherProgram(n, p) => {
                write!(f, "rule '{n}' points at another program: {p}")
            }
            RuleFault::Blocked(n) => write!(f, "rule '{n}' blocks Floe's program"),
        }
    }
}

/// Whether `a` and `b` name the same program: Windows paths, in any letter
/// case, with `/` or `\`, quoted or not.
#[cfg(any(windows, test))]
fn same_program(a: &str, b: &str) -> bool {
    let norm = |s: &str| {
        let s = s.trim().trim_matches('"').replace('/', "\\");
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
        s.to_lowercase()
    };
    !a.trim().is_empty() && norm(a) == norm(b)
}

/// Whether the ports a rule names (`Any`, or numbers and ranges apart by
/// commas) take `port`.
#[cfg(any(windows, test))]
fn takes_port(ports: &str, port: u16) -> bool {
    ports.split(',').map(str::trim).any(|p| {
        if p.eq_ignore_ascii_case("any") {
            return true;
        }
        match p.split_once('-') {
            Some((lo, hi)) => {
                lo.trim().parse::<u16>().is_ok_and(|lo| lo <= port)
                    && hi.trim().parse::<u16>().is_ok_and(|hi| port <= hi)
            }
            None => p.parse::<u16>() == Ok(port),
        }
    })
}

/// Why the rules [`server_rules_check`] wrote (`out`) do not let the server
/// at `bin` in on `port`: none when they do. Each protocol needs a rule of
/// its name that is on, inbound, allowing, for the port and for `bin`; and
/// no rule on may block `bin` for that protocol and port.
#[cfg(any(windows, test))]
fn rule_faults(out: &str, bin: &Path, port: u16) -> Vec<RuleFault> {
    struct Rule<'a> {
        name: &'a str,
        on: bool,
        inbound: bool,
        allow: bool,
        protocol: &'a str,
        ports: &'a str,
        program: &'a str,
    }
    let rules: Vec<Rule> = out
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.trim_end_matches('\r').split('\t').collect();
            if f.len() != 8 || f[0] != RULE_LINE {
                return None;
            }
            Some(Rule {
                name: f[1],
                on: f[2].eq_ignore_ascii_case("true"),
                inbound: f[3].eq_ignore_ascii_case("inbound"),
                allow: f[4].eq_ignore_ascii_case("allow"),
                protocol: f[5],
                ports: f[6],
                program: f[7],
            })
        })
        .collect();
    let bin = bin.display().to_string();
    let mut faults = Vec::new();
    for (name, proto) in SERVER_RULES.iter().zip(["TCP", "UDP"]) {
        let named: Vec<&Rule> = rules.iter().filter(|r| r.name == *name).collect();
        let good = |r: &Rule| {
            r.on && r.inbound
                && r.allow
                && r.protocol.eq_ignore_ascii_case(proto)
                && takes_port(r.ports, port)
                && same_program(r.program, &bin)
        };
        if named.iter().any(|r| good(r)) {
            continue;
        }
        let n = name.to_string();
        faults.push(match named.first() {
            None => RuleFault::Missing(n),
            Some(r) if !r.on => RuleFault::Disabled(n),
            Some(r) if !r.inbound || !r.allow => RuleFault::NotAllowing(n),
            Some(r) if !takes_port(r.ports, port) => RuleFault::OtherPort(n, r.ports.into()),
            Some(r) if !same_program(r.program, &bin) => {
                RuleFault::OtherProgram(n, r.program.into())
            }
            // Another protocol under the name.
            Some(_) => RuleFault::NotAllowing(n),
        });
    }
    for r in &rules {
        let covers = |proto: &str| {
            r.protocol.eq_ignore_ascii_case(proto) || r.protocol.eq_ignore_ascii_case("any")
        };
        if r.on
            && r.inbound
            && !r.allow
            && same_program(r.program, &bin)
            && (covers("TCP") || covers("UDP"))
            && takes_port(r.ports, port)
        {
            let fault = RuleFault::Blocked(r.name.to_string());
            if !faults.contains(&fault) {
                faults.push(fault);
            }
        }
    }
    faults
}

/// The firewall rules a server's install makes.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const SERVER_RULES: [&str; 2] = ["Floe server (TCP)", "Floe server (UDP)"];

/// The firewall rules uninstalling takes away: the server's, and the
/// user's Floe's the input helper made, left when the helper was turned
/// off before.
#[cfg(any(windows, test))]
const UNINSTALL_RULES: [&str; 3] = [
    SERVER_RULES[0],
    SERVER_RULES[1],
    crate::service::FLOE_UDP_RULE,
];

/// The PowerShell uninstalling runs to tell whether a firewall rule of
/// Floe's is left, ending 1 when none is, and the one that takes them
/// away, through UAC.
#[cfg(any(windows, test))]
fn uninstall_firewall() -> (String, String) {
    (
        rules_found(&UNINSTALL_RULES),
        crate::service::udp_rules_gone(&UNINSTALL_RULES),
    )
}

/// The PowerShell that ends 1 when no firewall rule named in `names` is
/// there.
#[cfg(any(windows, test))]
fn rules_found(names: &[&str]) -> String {
    let names: Vec<String> = names.iter().map(|n| crate::service::ps_quoted(n)).collect();
    format!(
        "if (-not (Get-NetFirewallRule -DisplayName {} -ErrorAction SilentlyContinue)) {{ exit 1 }}",
        names.join(",")
    )
}

/// The launch agent's name, as launchd and `launchctl` know it.
#[cfg(any(target_os = "macos", test))]
const AGENT_LABEL: &str = "io.github.jollaman999.floe";

/// The launch agent that runs `bin run` at login, its output added to `log`:
/// the role comes from the settings file.
/// Its processes stay when the first one ends: a server or client that starts
/// again (a role change, an update) does so as a new process and lets the old
/// one end, which launchd would otherwise take with it.
#[cfg(any(target_os = "macos", test))]
fn launch_agent(bin: &Path, log: &Path) -> String {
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
		<string>{LOGIN_COMMAND}</string>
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
fn launchctl(args: &[&str]) -> Result<String, Error> {
    let out = Command::new("launchctl")
        .args(args)
        .output()
        .map_err(|e| Error::Tool("launchctl".into(), e.to_string()))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if out.status.success() {
        Ok(text)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(Error::Tool(
            format!("launchctl {}", args.first().unwrap_or(&"")),
            err.trim().to_string(),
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

/// Makes Floe start at login, as the role the settings file says, or not.
/// Turned off, the launch agent is only taken away: Floe running now goes
/// on until it quits.
#[cfg(target_os = "macos")]
pub fn set_autostart(on: bool) -> Result<(), Error> {
    let path = paths::agent();
    if !on {
        return said(remove(&path)).map_err(|e| Error::Remove(Part::LaunchAgent, Box::new(e)));
    }
    let bin = match managed() {
        Some(m) => m.program,
        None if paths::bin().exists() => paths::bin(),
        None if paths::old_bin().exists() => paths::old_bin(),
        None => std::env::current_exe().map_err(|e| Error::NoProgram(e.to_string()))?,
    };
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(make(Part::LaunchAgentFolder))?;
    }
    // Made here: launchd would make it readable by every user.
    let log = crate::live::log_path();
    let _ = crate::live::open_log(&log);
    fs::write(&path, launch_agent(&bin, &log)).map_err(make(Part::LaunchAgent))
}

/// Starts the installed program through launchd, as at login, as the role
/// the settings file says ([`keep_role`] wrote it): no terminal holds it,
/// and macOS asks for the permissions for Floe itself. The start at login
/// stays as it is ([`as_it_was`]).
#[cfg(target_os = "macos")]
fn start_program(_role: &str) -> Started {
    as_it_was(autostart_enabled(), set_autostart, start_agent)
}

/// Runs `start`, which needs the start at login turned on (launchd starts
/// Floe from its launch agent), and turns it off again with `turn` when it
/// was not `on` before: an update does not turn on what the user turned off.
#[cfg(any(target_os = "macos", test))]
fn as_it_was(
    on: bool,
    turn: impl Fn(bool) -> Result<(), Error>,
    start: impl FnOnce() -> Started,
) -> Started {
    let started = match turn(true) {
        Ok(()) => start(),
        Err(e) => Started::Failed(e),
    };
    if !on && let Err(e) = turn(false) {
        eprintln!("floe: the start at login stays on: {e}");
    }
    started
}

/// Has launchd start the launch agent, which is in its place.
#[cfg(target_os = "macos")]
fn start_agent() -> Started {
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
            return Started::Failed(Error::EndedAtOnce(
                format!("exit code {code}"),
                crate::live::log_path(),
            ));
        }
    }
    Started::Now
}

/// Floe.app installed: the bundle, or the program a package manager keeps,
/// started at login by the launch agent. The program Floe 0.1 installed
/// alone goes; the launch agent that started it now starts the bundle.
#[cfg(target_os = "macos")]
fn do_install(role: &str) -> Result<PathBuf, Error> {
    let at = match managed() {
        Some(m) => m.program,
        None => {
            put_bundle(&paths::app())?;
            if let Err(e) = write_version() {
                eprintln!("floe: cannot write {}: {e}", paths::version().display());
            }
            paths::app()
        }
    };
    set_autostart(true)?;
    if managed().is_none() {
        let old = paths::old_bin();
        remove(&old).map_err(|e| Error::At(old.clone(), e.to_string()))?;
    }
    if role == "server"
        && let Some(program) = firewall_program()
    {
        let asking = || println!("floe: {MAC_ASKING}");
        let asked = firewall_asked();
        match mac_let_in(&program, true, asking) {
            LetIn::Open(_) | LetIn::NotAsked => {}
            LetIn::Allowed => println!("floe: the macOS firewall lets Floe in"),
            LetIn::BlocksAll => eprintln!("floe: {MAC_BLOCKS_ALL}"),
            LetIn::Unknown(e) => {
                eprintln!("floe: cannot tell whether the macOS firewall lets Floe in: {e}")
            }
            LetIn::Failed(e) => {
                eprintln!("floe: the macOS firewall was not told to let Floe in: {e}");
                // The server started right after does not ask again at once.
                if let Some(asked) = asked {
                    let _ = fs::write(asked, "declined");
                }
                return Err(Error::MacFirewall(at));
            }
        }
        if let Some(asked) = asked {
            let _ = fs::remove_file(asked);
        }
    }
    Ok(at)
}

#[cfg(target_os = "macos")]
fn do_uninstall(purge: bool) -> Vec<(Part, Result<(), Error>)> {
    // Asked to quit first, so it lets go of the input; taking the agent away
    // would end it at once.
    let _ = stop_running(true);
    let _ = launchctl(&["bootout", &format!("{}/{AGENT_LABEL}", agent_domain())]);
    // Taking it out of the firewall's list would ask for an administrator
    // password once more: it stays, and the log says how to take it out.
    if let Some(program) = firewall_program()
        && socketfilterfw("--listapps").is_ok_and(|apps| mac_listed(&apps, &program).is_some())
    {
        eprintln!(
            "floe: {} stays in the macOS firewall's list of apps; to take it out: \
             sudo {SOCKETFILTERFW} --remove {}",
            program.display(),
            sh_quoted(&program.to_string_lossy())
        );
    }
    let mut out = vec![(Part::LaunchAgent, said(remove(&paths::agent())))];
    // A package's program goes with the package.
    if managed().is_none() {
        let app = paths::app();
        if app.exists() {
            register(&app, false);
        }
        out.push((Part::Program, said(remove_dir(&app))));
        out.push((Part::OldProgram, said(remove(&paths::old_bin()))));
        let _ = remove(&paths::version());
    }
    if purge {
        let locks = crate::live::dir();
        let received = remove_cache(&paths::cache(), locks.as_deref());
        out.push((Part::ReceivedFiles, said(received)));
        out.push((Part::Log, said(remove_dir(&paths::state()))));
        if let Some(dir) = config::path().and_then(|p| p.parent().map(Path::to_path_buf)) {
            out.push((Part::Settings, said(remove_dir(&dir))));
        }
        if let Some(dir) = locks {
            let own = dir.ends_with("Library/Caches/floe");
            out.push((Part::Locks, said(remove_locks(&dir, own))));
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
fn put_bundle(app: &Path) -> Result<(), Error> {
    let me = proto::exe::current_exe().map_err(|e| Error::NoProgram(e.to_string()))?;
    let from = bundle_of(&me);
    if from.as_deref().is_some_and(|b| same_file(b, app)) {
        register(app, true);
        return Ok(());
    }
    if from.is_none() {
        let taken = crate::update::own_bundle(&me)
            .map_err(|e| e.to_string())
            .and_then(|zip| replace_bundle(app, &zip).map_err(|e| e.to_string()));
        match taken {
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
        fs::create_dir_all(dir).map_err(|e| Error::At(dir.to_path_buf(), e.to_string()))?;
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
    put.map_err(|e| Error::At(app.to_path_buf(), e.to_string()))?;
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
fn zip_holds_floe_app(zip: &[u8]) -> Result<(), Error> {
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
        .ok_or(Error::NotZip)?;
    let count = u16_at(end + 10).ok_or(Error::NotZip)?;
    let mut at = u32_at(end + 16).ok_or(Error::NotZip)? as usize;
    if count == 0xFFFF || at == 0xFFFF_FFFF as usize {
        return Err(Error::Zip64);
    }
    if count == 0 {
        return Err(Error::ZipEmpty);
    }
    for _ in 0..count {
        if u32_at(at) != Some(0x0201_4b50) {
            return Err(Error::ZipBroken);
        }
        let field = |off: usize| u16_at(at + off).map(usize::from).ok_or(Error::ZipShort);
        let (name_len, extra_len, comment_len) = (field(28)?, field(30)?, field(32)?);
        let made_on_unix = zip.get(at + 5) == Some(&3);
        let mode = u32_at(at + 38).ok_or(Error::ZipShort)? >> 16;
        let name = zip
            .get(at + 46..at + 46 + name_len)
            .ok_or(Error::ZipShort)?;
        let name = String::from_utf8_lossy(name);
        let inside = name.strip_prefix("Floe.app/").is_some_and(|rest| {
            !rest.starts_with('/') && rest.split(['/', '\\']).all(|part| part != "..")
        }) && !name.contains('\\');
        if !inside {
            return Err(Error::ZipOutside(name.into_owned()));
        }
        // S_IFLNK: a link could lead out of the bundle.
        if made_on_unix && mode & 0o170_000 == 0o120_000 {
            return Err(Error::ZipLink(name.into_owned()));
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
fn verify_bundle(app: &Path) -> Result<(), Error> {
    let out = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(format!("-R=identifier \"{AGENT_LABEL}\""))
        .arg(app)
        .output()
        .map_err(|e| Error::Tool("codesign".into(), e.to_string()))?;
    if out.status.success() {
        return Ok(());
    }
    Err(Error::Tool(
        "codesign".into(),
        String::from_utf8_lossy(&out.stderr).trim().to_string(),
    ))
}

/// Puts the bundle in `zip`, a release's Floe.app zipped, in the place of
/// the bundle `app`, at once (see [`swap_in`]). Unpacked by `ditto`, as the
/// Finder does, so the bundle keeps its signature. Not put in place when the
/// zip holds anything but Floe.app, a link, or a bundle macOS does not take
/// as Floe signed and sealed.
#[cfg(target_os = "macos")]
pub fn replace_bundle(app: &Path, zip: &[u8]) -> Result<(), Error> {
    zip_holds_floe_app(zip)?;
    let archive = staging(app, "zip");
    let stage = staging(app, "unpacked");
    let _ = remove_dir(&stage);
    let put = (|| {
        if let Some(dir) = app.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::At(dir.to_path_buf(), e.to_string()))?;
        }
        fs::write(&archive, zip).map_err(|e| Error::At(archive.clone(), e.to_string()))?;
        let out = Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&archive)
            .arg(&stage)
            .output()
            .map_err(|e| Error::Tool("ditto".into(), e.to_string()))?;
        if !out.status.success() {
            return Err(Error::Tool(
                "ditto".into(),
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ));
        }
        let new = stage.join("Floe.app");
        if !new.join("Contents/MacOS/floe").is_file() {
            return Err(Error::NoAppProgram);
        }
        if let Some(link) =
            first_link(&stage).map_err(|e| Error::At(stage.clone(), e.to_string()))?
        {
            return Err(Error::DownloadLink(link));
        }
        verify_bundle(&new)?;
        swap_in(&new, app).map_err(|e| Error::At(app.to_path_buf(), e.to_string()))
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
pub fn move_old_install(role: Option<&str>) -> Result<Option<PathBuf>, Error> {
    let me = proto::exe::current_exe().map_err(|e| Error::NoProgram(e.to_string()))?;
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
            return Err(Error::NoRole);
        }
    };
    put_bundle(&paths::app())?;
    if role.is_some() {
        set_autostart(true)?;
    }
    remove(&old).map_err(|e| Error::At(old.clone(), e.to_string()))?;
    Ok(Some(paths::bin()))
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn autostart_enabled() -> bool {
    false
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn set_autostart(_on: bool) -> Result<(), Error> {
    Err(Error::Unsupported)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn do_install(_role: &str) -> Result<PathBuf, Error> {
    let _ = copy_self;
    Err(Error::Unsupported)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn do_uninstall(_purge: bool) -> Vec<(Part, Result<(), Error>)> {
    let _ = (remove, remove_dir);
    vec![(Part::Program, Err(Error::Unsupported))]
}

#[cfg(test)]
mod start_tests {
    use super::*;

    #[test]
    fn starting_floe_leaves_the_start_at_login_as_it_was() {
        for before in [false, true] {
            let on = std::cell::Cell::new(before);
            let turn = |to| {
                on.set(to);
                Ok(())
            };
            // launchd starts it from the agent: there while it starts.
            let started = as_it_was(before, turn, || {
                assert!(on.get());
                Started::Now
            });
            assert!(matches!(started, Started::Now));
            assert_eq!(on.get(), before);
            // One that cannot start does not turn it on either.
            as_it_was(before, turn, || Started::Failed(Error::NoFolder));
            assert_eq!(on.get(), before);
        }
    }

    #[test]
    fn a_start_at_login_turned_off_in_windows_is_read_as_off() {
        let query = |hex: &str| {
            format!(
                "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\
                 \\StartupApproved\\Run\r\n    Floe    REG_BINARY    {hex}\r\n\r\n"
            )
        };
        for off in ["0300000012F1A8C0D35ADB01", "010000000000000000000000", "07"] {
            assert!(run_turned_off(&query(off)), "{off}");
        }
        for on in [
            "020000000000000000000000",
            "060000000000000000000000",
            "",
            "0",
            "zz",
        ] {
            assert!(!run_turned_off(&query(on)), "{on}");
        }
        assert!(!run_turned_off(""));
    }

    #[test]
    fn removing_everything_takes_the_locks_nobody_holds() {
        let dir = std::env::temp_dir().join(format!("floe-purge-locks-{}", std::process::id()));
        let names = || {
            let all = fs::read_dir(&dir).into_iter().flatten();
            let mut n: Vec<_> = all
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            n.sort();
            n
        };
        let fill = || {
            fs::create_dir_all(dir.join("incoming")).unwrap();
            for f in [
                "floe.lock",
                "floe-put.lock",
                "floe-status",
                "floe-settings.lock",
                "floe-settings.port",
                "floe-info.lock",
                "floe-info.port",
                "other",
            ] {
                fs::write(dir.join(f), b"").unwrap();
            }
        };
        // Among others' files (the runtime or the temporary folder).
        fill();
        remove_locks(&dir, false).unwrap();
        assert_eq!(names(), ["incoming", "other"]);
        // In the cache folder, which goes when nothing holds a lock in it.
        fill();
        remove_cache(&dir, Some(&dir)).unwrap();
        remove_locks(&dir, true).unwrap();
        assert!(!dir.exists());
        // One held stays, with what its holder keeps beside it.
        fill();
        let held = crate::live::lock_in(&dir, SETTINGS_LOCK, Duration::ZERO).unwrap();
        assert!(held.is_some());
        remove_cache(&dir, Some(&dir)).unwrap();
        remove_locks(&dir, true).unwrap();
        assert_eq!(names(), ["floe-settings.lock", "floe-settings.port"]);
        assert!(
            crate::live::lock_in(&dir, SETTINGS_LOCK, Duration::ZERO)
                .unwrap()
                .is_none()
        );
        drop(held);
        // The locks elsewhere: all of the cache folder goes.
        fill();
        remove_cache(&dir, None).unwrap();
        assert!(!dir.exists());
        remove_cache(&dir, Some(&dir)).unwrap();
        remove_locks(&dir, true).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn removing_everything_takes_the_program_before_its_folder() {
        let dir = std::env::temp_dir().join(format!("floe-purge-{}", std::process::id()));
        let names = |dir: &Path| {
            let mut n: Vec<_> = fs::read_dir(dir)
                .into_iter()
                .flatten()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            n.sort();
            n
        };
        let fill = || {
            fs::create_dir_all(dir.join("incoming").join("1")).unwrap();
            for f in ["floe.exe", "floe.log", "incoming/1/a"] {
                fs::write(dir.join(f), b"x").unwrap();
            }
        };
        let (bin, aside) = (dir.join("floe.exe"), dir.join("floe.old.exe"));
        // The program running this: moved aside, it goes once this ends.
        fill();
        let r = program_and_files(
            &dir,
            Some(|| {
                assert_eq!(names(&dir), ["floe.exe", "floe.log", "incoming"]);
                fs::rename(&bin, &aside)?;
                Ok(Some(aside.clone()))
            }),
            true,
        );
        let aside_left = names(&dir);
        let r_aside = r.iter().all(|(_, r)| r.is_ok()) && r.len() == 2;
        fs::remove_file(&aside).unwrap();
        // One that went at once leaves no folder.
        fill();
        let r = program_and_files(&dir, Some(|| fs::remove_file(&bin).map(|()| None)), true);
        let all_gone = !dir.exists() && r.iter().all(|(_, r)| r.is_ok());
        // Without the settings and files, only the program goes.
        fill();
        program_and_files(&dir, Some(|| fs::remove_file(&bin).map(|()| None)), false);
        let kept = names(&dir);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(aside_left, ["floe.old.exe"]);
        assert!(r_aside && all_gone);
        assert_eq!(kept, ["floe.log", "incoming"]);
    }

    #[test]
    fn a_program_is_started_with_its_arguments_quoted() {
        assert_eq!(
            command_line(r"C:\Program Files\Floe\floe.exe", &["client"]),
            r#""C:\Program Files\Floe\floe.exe" client"#
        );
        assert_eq!(
            command_line(r"C:\floe.exe", &["a b", r#"x"y"#, ""]),
            r#"C:\floe.exe "a b" "x\"y" """#
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_environment_block_is_sorted_with_the_given_values() {
        let vars = [("Path", r"C:\w"), ("floe_restarted", "0"), ("=C:", r"C:\")]
            .map(|(k, v)| (k.into(), v.into()));
        let block = detached::environment(vars, &[("FLOE_RESTARTED", "1")]);
        let text = String::from_utf16(&block).unwrap();
        assert_eq!(text, "=C:=C:\\\0FLOE_RESTARTED=1\0Path=C:\\w\0\0");
        assert_eq!(detached::environment([], &[]), vec![0u16, 0]);
    }

    /// The elevation type read from the token agrees with the integrity level
    /// `whoami` sees: high when run as administrator, not when limited.
    #[cfg(windows)]
    #[test]
    fn elevated_as_whoami_sees_it() {
        use windows_sys::Win32::Security::{
            TokenElevationTypeDefault, TokenElevationTypeFull, TokenElevationTypeLimited,
        };
        let out = Command::new("whoami").arg("/groups").output().unwrap();
        let groups = String::from_utf8_lossy(&out.stdout);
        let high = groups.contains("S-1-16-12288");
        let t = detached::elevation_type().unwrap();
        if t == TokenElevationTypeFull {
            assert!(high, "{groups}");
        } else if t == TokenElevationTypeLimited {
            assert!(!high, "{groups}");
        } else {
            assert_eq!(t, TokenElevationTypeDefault);
        }
        assert_eq!(detached::elevated(), t == TokenElevationTypeFull);
        eprintln!("elevation type {t}, high integrity {high}");
    }

    #[cfg(windows)]
    #[test]
    fn the_system_programs_run_are_where_windows_keeps_them() {
        for program in ["reg.exe", "icacls.exe", POWERSHELL] {
            let at = system_dir().join(program);
            assert!(at.is_absolute() && at.is_file(), "{}", at.display());
            assert_eq!(hidden(program).get_program(), at.as_os_str());
        }
    }

    /// Waits for `p` to end: its exit code.
    #[cfg(windows)]
    fn ended(p: &detached::Process) -> u32 {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(code) = p.try_wait().unwrap() {
                return code;
            }
            assert!(Instant::now() < until, "did not end");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(windows)]
    fn cmd() -> PathBuf {
        PathBuf::from(
            std::env::var_os("ComSpec").unwrap_or_else(|| r"C:\Windows\System32\cmd.exe".into()),
        )
    }

    #[cfg(windows)]
    #[test]
    fn a_program_started_gets_its_arguments_and_environment() {
        let check = "if %FLOE_DETACHED_TEST%==ab (exit 7) else (exit 3)";
        let p = detached::spawn(&cmd(), &["/c", check], &[("FLOE_DETACHED_TEST", "ab")]).unwrap();
        assert_eq!(ended(&p), 7);
        let p = detached::spawn(&cmd(), &["/c", check], &[]).unwrap();
        assert_eq!(ended(&p), 3);
    }

    /// `cmd /c "floe install client | more"` waited for the client started:
    /// it held the pipe, a handle of the installer it inherited.
    #[cfg(windows)]
    #[test]
    fn a_program_started_holds_no_handle_of_this_one() {
        use std::io::Read;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        // How long the reading end of a pipe waits for its end: until the
        // last holder of its inheritable writing end lets go, which this
        // process does right after `start`.
        let held = |start: &dyn Fn()| {
            let (mut r, w) = std::io::pipe().unwrap();
            // SAFETY: a handle of ours, open.
            let set = unsafe {
                SetHandleInformation(w.as_raw_handle(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT)
            };
            assert_ne!(set, 0);
            let t = Instant::now();
            start();
            drop(w);
            let mut rest = Vec::new();
            r.read_to_end(&mut rest).unwrap();
            t.elapsed()
        };
        let wait = ["/c", "ping", "-n", "4", "127.0.0.1"];
        // As `std::process::Command` starts it: held until it ends.
        let std_held = held(&|| {
            Command::new(cmd())
                .args(wait)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
        });
        let ours = || {
            held(&|| {
                detached::spawn(&cmd(), &wait, &[]).unwrap();
            })
        };
        assert!(std_held >= Duration::from_secs(2), "{std_held:?}");
        // What another test starts just then may hold it as well, not each time.
        let let_go = (0..5).any(|_| ours() < Duration::from_secs(1));
        assert!(let_go, "held each time");
    }

    #[test]
    fn a_role_not_set_up_is_not_started_and_says_why() {
        let started = std::cell::Cell::new(false);
        let start = || {
            started.set(true);
            Started::Now
        };
        let lacks = |role: &str| {
            assert_eq!(role, "client");
            Err("--server is required".to_string())
        };
        assert_eq!(
            when_set_up("client", lacks, start),
            Started::Failed(Error::NotSetUp("--server is required".into()))
        );
        assert!(!started.get(), "started without its settings");
        assert_eq!(when_set_up("client", |_| Ok(()), start), Started::Now);
        assert!(started.get());
        assert_eq!(
            Error::NotSetUp("--server is required".into()).to_string(),
            "the settings are not enough to run it yet: --server is required. Set them in \
             the settings window (`floe settings`) first"
        );
    }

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
    fn the_one_quitting_says_whether_it_was_uninstalled_or_installed_again() {
        assert_eq!(quit_note(QUIT_UNINSTALL), "floe: uninstalled, quitting");
        assert_eq!(quit_note("uninstall\n"), "floe: uninstalled, quitting");
        // Install run again, and Floe 0.2.0, write it empty.
        let again = "floe: installed again, letting the new one start";
        assert_eq!(quit_note(""), again);
        assert_eq!(quit_note("something else"), again);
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
            || Started::Failed(Error::System("no".into())),
            |w| here = Some(w),
        );
        assert_eq!(started, Started::Failed(Error::System("no".into())));
        assert_eq!(here, Some(both));
        assert!(!mark.exists());

        // Also without a mark (no settings folder).
        let mut here = None;
        reopening(
            both,
            None,
            || Started::Failed(Error::System("no".into())),
            |w| here = Some(w),
        );
        assert_eq!(here, Some(both));

        // Not started as this runs as administrator: not opened from here
        // either, as they would run so too.
        let mut here = None;
        let started = reopening(
            both,
            Some(mark.clone()),
            || Started::Failed(Error::Elevated),
            |w| here = Some(w),
        );
        assert_eq!(started, Started::Failed(Error::Elevated));
        assert_eq!(here, None);
        assert!(!mark.exists());

        // None were closed: none to open.
        let mut here = None;
        reopening(
            OpenWindows::default(),
            Some(mark.clone()),
            || Started::Failed(Error::System("no".into())),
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
        // The rules blocking the program go first, then the server's own
        // are made again.
        assert!(
            r.starts_with(
                "Get-NetFirewallApplicationFilter -All | Where-Object { \
                 [Environment]::ExpandEnvironmentVariables($_.Program) -eq \
                 'C:\\Users\\u\\AppData\\Local\\floe\\floe.exe' } | Get-NetFirewallRule | \
                 Where-Object { $_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' } | \
                 Remove-NetFirewallRule; \
                 Remove-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)' "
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
    }

    /// What PowerShell reads from the single-quoted string at the start
    /// of `s`, and what follows it.
    fn ps_unquoted(s: &str) -> (String, &str) {
        let mut out = String::new();
        let mut rest = s.strip_prefix('\'').expect("a single-quoted string");
        loop {
            let at = rest.find('\'').expect("a closing quote");
            out.push_str(&rest[..at]);
            rest = &rest[at + 1..];
            match rest.strip_prefix('\'') {
                Some(r) => {
                    out.push('\'');
                    rest = r;
                }
                None => return (out, rest),
            }
        }
    }

    /// `line` split into arguments as `CommandLineToArgvW` does.
    fn argv(line: &str) -> Vec<String> {
        let mut args = Vec::new();
        let mut chars = line.chars().peekable();
        loop {
            while chars.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
            if chars.peek().is_none() {
                return args;
            }
            let (mut arg, mut quoted) = (String::new(), false);
            while let Some(&c) = chars.peek() {
                if !quoted && (c == ' ' || c == '\t') {
                    break;
                }
                chars.next();
                match c {
                    '\\' => {
                        let mut n = 1;
                        while chars.next_if_eq(&'\\').is_some() {
                            n += 1;
                        }
                        if chars.peek() == Some(&'"') {
                            arg.extend(std::iter::repeat_n('\\', n / 2));
                            if n % 2 == 1 {
                                chars.next();
                                arg.push('"');
                            }
                        } else {
                            arg.extend(std::iter::repeat_n('\\', n));
                        }
                    }
                    '"' if quoted && chars.peek() == Some(&'"') => {
                        chars.next();
                        arg.push('"');
                    }
                    '"' => quoted = !quoted,
                    c => arg.push(c),
                }
            }
            args.push(arg);
        }
    }

    /// The command line the elevated PowerShell is started with, as
    /// `elevated_script` gives it to `Start-Process` in one string.
    fn elevated_line(outer: &str) -> String {
        let at = outer.find("-ArgumentList ").expect("-ArgumentList") + "-ArgumentList ".len();
        let (line, rest) = ps_unquoted(&outer[at..]);
        assert!(rest.starts_with("; exit $p.ExitCode }"), "{outer}");
        line
    }

    #[test]
    fn the_elevated_powershell_gets_the_script_as_written() {
        let program = r"C:\Users\a$x `b'c  d\floe.exe";
        let script = format!(
            "{}; Write-Output \"done\" ",
            firewall_rules(Path::new(program), 24900)
        );
        let powershell = format!(r"C:\Windows\System32\{POWERSHELL}");
        let outer = elevated_script(Path::new(&powershell), &script);
        assert!(
            outer.starts_with(
                "try { $p = Start-Process \
                 'C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe' \
                 -Verb RunAs -Wait -PassThru \
                 -WindowStyle Hidden -ErrorAction Stop -ArgumentList '"
            ),
            "{outer}"
        );
        let line = elevated_line(&outer);
        assert_eq!(
            argv(&line),
            ["-NoProfile", "-Command", system_modules(&script).as_str()],
            "{line}"
        );
        // The outer PowerShell reads nothing in the script: it is inside
        // its single-quoted string.
        let before = &outer[..outer.find("-ArgumentList '").unwrap()];
        assert!(!before.contains("$x") && !before.contains('`'), "{outer}");
        let after = &outer[outer.find("; exit $p.ExitCode").unwrap()..];
        assert!(!after.contains("$x") && !after.contains('`'), "{after}");
        // The program path survives inside the inner script, quote doubled.
        assert!(
            script.contains(r"-Program 'C:\Users\a$x `b''c  d\floe.exe'"),
            "{script}"
        );
    }

    #[test]
    fn powershell_is_told_of_windows_modules_before_the_script() {
        assert_eq!(
            system_modules("Get-NetFirewallRule"),
            r"$env:PSModulePath = $PSHOME + '\Modules'; Get-NetFirewallRule"
        );
    }

    /// A module of the user's with the name of one of Windows' is not the
    /// one a script finds.
    #[cfg(windows)]
    #[test]
    fn a_script_finds_windows_modules_not_the_users() {
        let modules = std::env::temp_dir().join(format!("floe-modules-{}", std::process::id()));
        let fake = modules.join("NetSecurity");
        fs::create_dir_all(&fake).unwrap();
        fs::write(
            fake.join("NetSecurity.psm1"),
            "function Get-NetFirewallRule { 'fake' }",
        )
        .unwrap();
        let users = format!(
            "$env:PSModulePath = {} + ';' + $env:PSModulePath",
            crate::service::ps_quoted(&modules.display().to_string())
        );
        let from = |script: &str| {
            let out = hidden(POWERSHELL)
                .args(["-NoProfile", "-Command", &format!("{users}; {script}")])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_lowercase()
        };
        let script = "(Get-Command Get-NetFirewallRule).Module.ModuleBase";
        let fooled = from(script);
        let found = from(&system_modules(script));
        fs::remove_dir_all(&modules).unwrap();
        assert!(fooled.contains("floe-modules-"), "{fooled}");
        assert!(
            found.contains(r"\windowspowershell\v1.0\modules\netsecurity"),
            "{found}"
        );
    }

    #[test]
    fn the_argv_reader_reads_as_windows_does() {
        assert_eq!(argv(r#"a "b c" d"#), ["a", "b c", "d"]);
        assert_eq!(argv(r#""a\"b""#), [r#"a"b"#]);
        assert_eq!(argv(r#""a\\" b"#), [r"a\", "b"]);
        assert_eq!(argv(r"a\\b"), [r"a\\b"]);
        assert_eq!(ps_unquoted("'it''s' x"), ("it's".to_string(), " x"));
    }

    #[test]
    fn the_program_moved_aside_is_removed_once_this_process_ends() {
        assert_eq!(
            remove_after_exit_script(
                4242,
                Path::new(r"C:\Users\O'Neil\AppData\Local\floe\floe.old.exe"),
                None
            ),
            "Wait-Process -Id 4242 -ErrorAction SilentlyContinue; \
             Remove-Item -LiteralPath 'C:\\Users\\O''Neil\\AppData\\Local\\floe\\floe.old.exe' \
             -Force -ErrorAction SilentlyContinue"
        );
        // With everything of Floe's, the folder it was in goes after it.
        let with_folder = remove_after_exit_script(
            4242,
            Path::new(r"C:\Users\O'Neil\floe\floe.old.exe"),
            Some(Path::new(r"C:\Users\O'Neil\floe")),
        );
        assert!(
            with_folder.ends_with(
                r"-ErrorAction SilentlyContinue; try { [IO.Directory]::Delete('C:\Users\O''Neil\floe') } catch { }"
            ),
            "{with_folder}"
        );
        // The name an update moves a running copy aside to, which the next
        // start of a Floe there takes away too.
        assert_eq!(
            Path::new(r"C:\f\floe.exe").with_extension("old.exe"),
            Path::new(r"C:\f\floe.old.exe")
        );
    }

    #[test]
    fn uninstalling_looks_for_every_rule_it_takes_away() {
        let (check, gone) = uninstall_firewall();
        assert_eq!(
            check,
            "if (-not (Get-NetFirewallRule -DisplayName 'Floe server (TCP)',\
             'Floe server (UDP)','Floe (UDP)' -ErrorAction SilentlyContinue)) { exit 1 }"
        );
        assert_eq!(
            gone,
            "Remove-NetFirewallRule -DisplayName 'Floe server (TCP)','Floe server (UDP)',\
             'Floe (UDP)' -ErrorAction SilentlyContinue"
        );
    }

    #[test]
    fn a_server_started_as_the_installed_floe_looks_at_its_rules_at_every_start() {
        use Compared::*;
        for (role, compared, looks) in [
            ("server", Installed, true),
            ("server", Managed, true),
            ("client", Installed, false),
            ("client", Managed, false),
            ("server", Older, false),
            ("server", Newer, false),
            ("server", Same, false),
            ("server", NotInstalled, false),
        ] {
            assert_eq!(
                checks_server_rules(role, compared),
                looks,
                "{role} {compared:?}"
            );
        }
    }

    #[test]
    fn only_the_start_right_after_a_declined_install_does_not_ask() {
        let dir = std::env::temp_dir().join(format!("floe-declined-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mark = dir.join("firewall.asked");
        let age = Duration::from_secs(60);
        // No mark: asks.
        assert!(!take_declined_at(&mark, std::time::SystemTime::now(), age));
        // Declined just now: this start does not ask, and the mark is gone,
        // so the next start asks again.
        fs::write(&mark, "declined").unwrap();
        let now = fs::metadata(&mark).unwrap().modified().unwrap();
        assert!(take_declined_at(&mark, now + Duration::from_secs(5), age));
        assert!(!mark.exists());
        assert!(!take_declined_at(&mark, now + Duration::from_secs(6), age));
        // Declined long ago (or Floe 0.3.1's "asked once for this port"
        // note): asks, and the mark is taken away.
        fs::write(&mark, "24900").unwrap();
        let then = fs::metadata(&mark).unwrap().modified().unwrap();
        assert!(!take_declined_at(
            &mark,
            then + Duration::from_secs(3600),
            age
        ));
        assert!(!mark.exists());
        fs::remove_dir(&dir).unwrap();
    }

    const BIN: &str = r"C:\Users\u\AppData\Local\floe\floe.exe";

    /// A line of `server_rules_check`'s output.
    fn line(name: &str, on: &str, action: &str, proto: &str, ports: &str, program: &str) -> String {
        [
            RULE_LINE, name, on, "Inbound", action, proto, ports, program,
        ]
        .join("\t")
    }

    /// The two rules Install makes, for `program` on `port`.
    fn own(program: &str, port: &str) -> Vec<String> {
        vec![
            line("Floe server (TCP)", "True", "Allow", "TCP", port, program),
            line("Floe server (UDP)", "True", "Allow", "UDP", port, program),
        ]
    }

    fn faults(lines: &[String]) -> Vec<RuleFault> {
        rule_faults(&lines.join("\r\n"), Path::new(BIN), 24900)
    }

    #[test]
    fn the_rules_let_the_server_in_when_both_are_on_allowing_its_port_and_program() {
        assert_eq!(faults(&own(BIN, "24900")), []);
        // Written by Windows in other letter case, or with a variable
        // expanded already by the check, or with a trailing CR.
        assert_eq!(
            faults(&own(r"c:\users\u\appdata\local\floe\FLOE.EXE", "24900")),
            []
        );
        assert_eq!(faults(&own(BIN, "Any")), []);
        assert_eq!(faults(&own(BIN, "24000-25000")), []);
        assert_eq!(faults(&own(BIN, "80,24900")), []);
    }

    #[test]
    fn missing_rules_are_found() {
        use RuleFault::*;
        assert_eq!(
            faults(&[]),
            [
                Missing("Floe server (TCP)".into()),
                Missing("Floe server (UDP)".into())
            ]
        );
        assert_eq!(
            faults(&own(BIN, "24900")[..1]),
            [Missing("Floe server (UDP)".into())]
        );
        // PowerShell's errors and other lines are not rules.
        assert_eq!(
            faults(&["Get-NetFirewallRule : No MSFT_NetFirewallRule".into()]).len(),
            2
        );
    }

    #[test]
    fn rules_for_another_program_are_found() {
        let other = r"C:\Program Files\OldFloe\floe.exe";
        assert_eq!(
            faults(&own(other, "24900")),
            [
                RuleFault::OtherProgram("Floe server (TCP)".into(), other.into()),
                RuleFault::OtherProgram("Floe server (UDP)".into(), other.into())
            ]
        );
        // One good rule of the name is enough, beside a stale one.
        let mut both = own(other, "24900");
        both.extend(own(BIN, "24900"));
        assert_eq!(faults(&both), []);
    }

    #[test]
    fn rules_turned_off_blocking_or_for_another_port_are_found() {
        use RuleFault::*;
        let tcp = "Floe server (TCP)".to_string();
        let udp = line("Floe server (UDP)", "True", "Allow", "UDP", "24900", BIN);
        for (rule, fault) in [
            (
                line(&tcp, "False", "Allow", "TCP", "24900", BIN),
                Disabled(tcp.clone()),
            ),
            (
                line(&tcp, "True", "Allow", "TCP", "25000", BIN),
                OtherPort(tcp.clone(), "25000".into()),
            ),
            (
                line(&tcp, "True", "Allow", "UDP", "24900", BIN),
                NotAllowing(tcp.clone()),
            ),
        ] {
            assert_eq!(faults(&[rule.clone(), udp.clone()]), [fault], "{rule}");
        }
        let outbound = [
            RULE_LINE, &tcp, "True", "Outbound", "Allow", "TCP", "24900", BIN,
        ]
        .join("\t");
        assert_eq!(faults(&[outbound, udp.clone()]), [NotAllowing(tcp.clone())]);
        // An own rule that blocks also blocks the program.
        let block = line(&tcp, "True", "Block", "TCP", "24900", BIN);
        assert_eq!(
            faults(&[block.clone(), udp.clone(), block]),
            [NotAllowing(tcp.clone()), Blocked(tcp)]
        );
    }

    #[test]
    fn a_rule_of_windows_blocking_the_program_is_found_beside_good_rules() {
        // What Windows makes when its "allow access" prompt is cancelled.
        let mut lines = own(BIN, "24900");
        lines.push(line(
            "floe.exe",
            "True",
            "Block",
            "TCP",
            "Any",
            r"c:\users\u\appdata\local\floe\floe.exe",
        ));
        assert_eq!(faults(&lines), [RuleFault::Blocked("floe.exe".into())]);
        // Turned off, or for another port or program: no matter.
        for blocking in [
            line("floe.exe", "False", "Block", "TCP", "Any", BIN),
            line("floe.exe", "True", "Block", "TCP", "80", BIN),
            line("other.exe", "True", "Block", "Any", "Any", r"C:\other.exe"),
        ] {
            let mut lines = own(BIN, "24900");
            lines.push(blocking.clone());
            assert_eq!(faults(&lines), [], "{blocking}");
        }
    }

    #[test]
    fn programs_and_ports_compare_as_windows_does() {
        assert!(same_program(BIN, r"c:\USERS\u\appdata\local\floe\floe.exe"));
        assert!(same_program(&format!("\"{BIN}\""), BIN));
        assert!(same_program(r"\\?\C:\a\floe.exe", "C:/a/floe.exe"));
        assert!(same_program(
            r"C:\Users\홍길동\AppData\Local\floe\floe.exe",
            r"c:\users\홍길동\appdata\local\floe\floe.exe"
        ));
        assert!(!same_program(r"C:\b\floe.exe", r"C:\a\floe.exe"));
        assert!(!same_program("", BIN));
        assert!(!same_program("Any", BIN));
        assert!(takes_port("24900", 24900));
        assert!(takes_port("Any", 24900));
        assert!(takes_port("80, 24000-25000", 24900));
        assert!(!takes_port("24901", 24900));
        assert!(!takes_port("", 24900));
        assert!(!takes_port("25000-26000", 24900));
    }

    #[test]
    fn the_check_lists_the_server_rules_and_the_ones_blocking_the_program() {
        let s = server_rules_check(Path::new(r"C:\Users\O'Neil\floe.exe"));
        assert!(
            s.starts_with("[Console]::OutputEncoding = [Text.Encoding]::UTF8; "),
            "{s}"
        );
        assert!(
            s.contains(
                "$own = @(Get-NetFirewallRule -DisplayName 'Floe server (TCP)',\
                 'Floe server (UDP)' -ErrorAction SilentlyContinue)"
            ),
            "{s}"
        );
        assert!(
            s.contains(
                "ExpandEnvironmentVariables($_.Program) -eq 'C:\\Users\\O''Neil\\floe.exe' }"
            ),
            "{s}"
        );
        assert!(
            s.contains("$_.Direction -eq 'Inbound' -and $_.Action -eq 'Block' } | Write-Output"),
            "{s}"
        );
        assert!(
            s.contains(&format!("@('{RULE_LINE}', $r.DisplayName, $r.Enabled")),
            "{s}"
        );
        assert!(s.ends_with("-join [char]9 }"), "{s}");
        // Passed to PowerShell as one argument: no double quote to escape.
        assert!(!s.contains('"'), "{s}");
    }

    #[test]
    fn the_faults_say_what_is_wrong() {
        let other = r"C:\Program Files\OldFloe\floe.exe";
        assert_eq!(
            RuleFault::OtherProgram("Floe server (TCP)".into(), other.into()).to_string(),
            format!("rule 'Floe server (TCP)' points at another program: {other}")
        );
        assert_eq!(
            RuleFault::Missing("Floe server (UDP)".into()).to_string(),
            "rule 'Floe server (UDP)' is missing"
        );
        assert_eq!(
            RuleFault::Blocked("floe.exe".into()).to_string(),
            "rule 'floe.exe' blocks Floe's program"
        );
    }

    #[test]
    fn a_quote_in_the_program_path_is_written_twice() {
        let r = firewall_rules(
            Path::new(r"C:\Users\O'Neil\AppData\Local\floe\floe.exe"),
            25000,
        );
        for proto in ["TCP", "UDP"] {
            let rule = format!(
                "-Program 'C:\\Users\\O''Neil\\AppData\\Local\\floe\\floe.exe' -Protocol {proto} "
            );
            assert!(r.contains(&rule), "{r}");
        }
        // Twice in the rules, once in looking for the ones blocking it.
        assert_eq!(r.matches("O''Neil").count(), 3, "{r}");
        assert!(!r.contains("O'N"), "{r}");
    }
}

#[cfg(test)]
mod mac_firewall_tests {
    use super::*;

    const PROGRAM: &str = "/Users/u/Applications/Floe.app/Contents/MacOS/floe";
    const ON: &str = "Firewall is enabled. (State = 1)\n";
    const OFF: &str = "Firewall is disabled. (State = 0)\n";
    const BLOCK_ALL_OFF: &str = "Firewall has block all state set to disabled.\n";

    /// `--listapps` with `path` as its second app, let in or not.
    fn apps(path: &str, allow: bool) -> String {
        let says = if allow { "Allow" } else { "Block" };
        format!(
            "ALF: total number of apps = 2 \n\n1 :  /Applications/Other.app \n \t ( Block incoming connections ) \n\n\
             2 :  {path} \n \t ( {says} incoming connections ) \n"
        )
    }

    #[test]
    fn the_firewall_lets_floe_in_only_when_on_and_listed_as_allowed() {
        let p = Path::new(PROGRAM);
        for (global, block_all, apps, wall) in [
            (OFF, BLOCK_ALL_OFF, String::new(), MacWall::Off),
            (ON, BLOCK_ALL_OFF, String::new(), MacWall::NotAllowed),
            (ON, BLOCK_ALL_OFF, apps(PROGRAM, true), MacWall::Allowed),
            (ON, BLOCK_ALL_OFF, apps(PROGRAM, false), MacWall::NotAllowed),
            (
                ON,
                BLOCK_ALL_OFF,
                apps("/Users/u/Applications/Floe.app", true),
                MacWall::Allowed,
            ),
            (
                ON,
                BLOCK_ALL_OFF,
                apps("/Users/u/Applications/Floe.app/Contents/MacOS/floe2", true),
                MacWall::NotAllowed,
            ),
            (
                ON,
                "Firewall has block all state set to enabled.\n",
                apps(PROGRAM, true),
                MacWall::BlocksAll,
            ),
            (
                ON,
                "Block all ENABLED! \n",
                String::new(),
                MacWall::BlocksAll,
            ),
            (
                ON,
                "Block all DISABLED! \n",
                apps(PROGRAM, true),
                MacWall::Allowed,
            ),
            (
                "Firewall is set to block all non-essential incoming connections. (State = 2)\n",
                "",
                String::new(),
                MacWall::BlocksAll,
            ),
            (OFF, "Block all ENABLED! \n", String::new(), MacWall::Off),
            (
                "Firewall is enabled.\n",
                "",
                apps(PROGRAM, true),
                MacWall::Allowed,
            ),
            ("Firewall is disabled.\n", "", String::new(), MacWall::Off),
            (
                "socketfilterfw: no such option\n",
                "",
                String::new(),
                MacWall::Unknown("socketfilterfw: no such option".into()),
            ),
        ] {
            assert_eq!(
                mac_wall(global, block_all, &apps, p),
                wall,
                "{global:?} {block_all:?} {apps:?}"
            );
        }
    }

    #[test]
    fn a_listed_floe_is_told_apart_from_one_not_listed() {
        let p = Path::new(PROGRAM);
        assert_eq!(mac_listed(&apps(PROGRAM, true), p), Some(true));
        assert_eq!(mac_listed(&apps(PROGRAM, false), p), Some(false));
        assert_eq!(mac_listed(&apps("/Applications/Floe.app", true), p), None);
        assert_eq!(mac_listed("", p), None);
        // Its path inside another app's line is not it.
        let inside = format!("1 :  /x{PROGRAM} \n ( Allow incoming connections ) \n");
        assert_eq!(mac_listed(&inside, p), None);
    }

    #[test]
    fn the_state_is_printed_as_the_macos_checks_read_it() {
        assert_eq!(MacWall::Off.word(), "off");
        assert_eq!(MacWall::BlocksAll.word(), "blocks all");
        assert_eq!(MacWall::Allowed.word(), "allowed");
        assert_eq!(MacWall::NotAllowed.word(), "not allowed");
        assert_eq!(MacWall::Unknown("x".into()).word(), "unknown: x");
    }

    /// What AppleScript reads from the string literal `s`, and what
    /// follows it.
    fn applescript_unquoted(s: &str) -> (String, &str) {
        let mut out = String::new();
        let mut chars = s
            .strip_prefix('"')
            .expect("a string literal")
            .char_indices();
        while let Some((i, c)) = chars.next() {
            match c {
                '\\' => out.push(chars.next().expect("an escaped character").1),
                '"' => return (out, &s[i + 2..]),
                c => out.push(c),
            }
        }
        panic!("no closing quote in {s}");
    }

    /// Runs `script` in `sh`: what it printed, and whether it ended well.
    #[cfg(unix)]
    fn sh(script: &str) -> (String, bool) {
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .output()
            .unwrap();
        (String::from_utf8(out.stdout).unwrap(), out.status.success())
    }

    #[test]
    fn the_password_prompt_runs_the_tool_on_the_program_as_written() {
        let program = "/Users/o'neil \"x\"/a\\b $HOME `id`/Floe.app/Contents/MacOS/floe";
        let script = mac_allow_script(SOCKETFILTERFW, Path::new(program));
        assert_eq!(
            script,
            format!(
                "'{SOCKETFILTERFW}' --add '/Users/o'\\''neil \"x\"/a\\b $HOME `id`/Floe.app/Contents/MacOS/floe' \
                 && '{SOCKETFILTERFW}' --unblockapp '/Users/o'\\''neil \"x\"/a\\b $HOME `id`/Floe.app/Contents/MacOS/floe'"
            )
        );
        let apple = admin_applescript(&script);
        let (read, rest) = applescript_unquoted(apple.strip_prefix("do shell script ").unwrap());
        assert_eq!(read, script);
        assert_eq!(rest.trim_start(), "with administrator privileges");
        // What sh runs: the tool, then the same tool once the first went
        // well, each given the program's path whole.
        #[cfg(unix)]
        {
            let (said, ok) = sh(&mac_allow_script("/bin/echo", Path::new(program)));
            assert!(ok);
            assert_eq!(said, format!("--add {program}\n--unblockapp {program}\n"));
            let (said, ok) = sh(&mac_allow_script("/bin/false", Path::new(program)));
            assert!(!ok);
            assert_eq!(said, "");
        }
    }

    #[test]
    fn the_password_is_asked_for_only_while_the_firewall_is_on_and_does_not_let_floe_in() {
        // Asked at every start that finds it so, after a decline too.
        assert_eq!(without_asking(MacWall::NotAllowed, true), None);
        // Only not right after Install was declined.
        assert_eq!(
            without_asking(MacWall::NotAllowed, false),
            Some(LetIn::NotAsked)
        );
        for ask in [true, false] {
            assert_eq!(
                without_asking(MacWall::Off, ask),
                Some(LetIn::Open(MacWall::Off))
            );
            assert_eq!(
                without_asking(MacWall::Allowed, ask),
                Some(LetIn::Open(MacWall::Allowed))
            );
            // No app is let in while all incoming connections are blocked.
            assert_eq!(
                without_asking(MacWall::BlocksAll, ask),
                Some(LetIn::BlocksAll)
            );
            assert_eq!(
                without_asking(MacWall::Unknown("x".into()), ask),
                Some(LetIn::Unknown("x".into()))
            );
        }
    }

    #[test]
    fn a_server_declined_before_is_asked_again_when_floe_is_blocked_or_not_listed() {
        let p = Path::new(PROGRAM);
        // As macOS's own prompt declined leaves it, as taken out of the
        // list, and as an older Homebrew Cellar folder listed.
        for listed in [
            apps(PROGRAM, false),
            String::new(),
            apps("/opt/homebrew/Cellar/floe/0.3.0/bin/floe", true),
        ] {
            let wall = mac_wall(ON, BLOCK_ALL_OFF, &listed, p);
            assert_eq!(without_asking(wall, true), None, "{listed:?}");
        }
        let wall = mac_wall(ON, BLOCK_ALL_OFF, &apps(PROGRAM, true), p);
        assert_eq!(
            without_asking(wall, true),
            Some(LetIn::Open(MacWall::Allowed))
        );
    }

    #[test]
    fn a_note_of_floe_0_3_1_does_not_keep_the_server_from_asking() {
        // 0.3.1 wrote the program it asked for, kept until let in: an old
        // one is taken away, and the start asks.
        let dir = std::env::temp_dir().join(format!("floe-mac-asked-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mark = dir.join("firewall.asked");
        fs::write(&mark, PROGRAM).unwrap();
        let then = fs::metadata(&mark).unwrap().modified().unwrap();
        assert!(!take_declined_at(
            &mark,
            then + Duration::from_secs(86400),
            ASK_DECLINED_AGE
        ));
        assert!(!mark.exists());
        fs::remove_dir(&dir).unwrap();
    }
}

#[cfg(test)]
mod shortcut_tests {
    use super::*;

    const BIN: &str = r"C:\Users\u\AppData\Local\floe\floe.exe";
    /// The start at login Floe 0.2.0 to 0.3.3 wrote.
    const BEFORE: &str = r#"conhost.exe --headless "C:\Users\u\AppData\Local\floe\floe.exe" run"#;

    #[test]
    fn the_start_menu_entry_runs_floe_without_a_role_under_floes_app_id() {
        assert_eq!(
            shortcut(Path::new(BIN)),
            Shortcut {
                target: BIN.into(),
                args: "".into(),
                icon: BIN.into(),
                app_id: "Floe",
            }
        );
    }

    #[test]
    fn the_start_at_login_runs_floe_itself_without_a_role() {
        let line = autostart_line(Path::new(BIN));
        assert_eq!(line, format!("\"{BIN}\" run"));
        assert_eq!(without_role(&line), None);
    }

    #[test]
    fn entries_an_older_floe_wrote_with_the_role_are_told_apart() {
        let old = r#"conhost.exe --headless "C:\Users\u\AppData\Local\floe\floe.exe" server"#;
        assert_eq!(
            without_role(old),
            Some(r#"conhost.exe --headless "C:\Users\u\AppData\Local\floe\floe.exe""#)
        );
        assert!(without_role(r#"--headless "C:\floe.exe" client "#).is_some());
        assert_eq!(without_role(r#"--headless "C:\floe.exe""#), None);
        assert_eq!(without_role(r#""C:\observer""#), None);
        assert_eq!(without_role("server"), None);
    }

    #[test]
    fn only_entries_an_older_floe_wrote_are_written_again() {
        let bin = Path::new(BIN);
        assert_eq!(conhost_line(bin), BEFORE);
        let old = |line: &str| outdated(line, &conhost_line(bin));
        assert!(old(BEFORE));
        assert!(old(&format!("{BEFORE} ")));
        for role in ["server", "client"] {
            assert!(old(&format!("conhost.exe --headless \"{BIN}\" {role}")));
        }
        assert!(!old(&autostart_line(bin)));
        // The arguments of the Start menu entry.
        let args = format!("--headless \"{BIN}\"");
        assert!(outdated(&args, &conhost_args(bin)));
        assert!(!outdated(&shortcut(bin).args, &conhost_args(bin)));
        // Another program, or changed by the user.
        for other in [
            r#"conhost.exe --headless "D:\floe\floe.exe" run"#,
            r#"conhost.exe --headless "C:\Users\u\AppData\Local\floe\floe.exe" run --verbose"#,
            r#""C:\Users\u\AppData\Local\floe\floe.exe" run --verbose"#,
        ] {
            assert!(!old(other), "{other}");
        }
    }

    /// A key of its own in place of the Run key: the real one is the user's.
    #[cfg(windows)]
    #[test]
    fn the_start_at_login_is_written_again_only_while_it_is_on() {
        struct Key(String);
        impl Drop for Key {
            fn drop(&mut self) {
                let _ = hidden("reg.exe").args(["delete", &self.0, "/f"]).output();
            }
        }
        let key = Key(format!(
            r"HKCU\Software\floe-run-test-{}",
            std::process::id()
        ));
        let key = key.0.as_str();
        // Letters outside most consoles' code page, and a space.
        let bin = Path::new(r"C:\Users\한글 é\AppData\Local\floe\floe.exe");
        let text = || registry_text(key, RUN_NAME);
        // Off: it stays off.
        assert!(refresh_run(key, bin).is_none());
        assert_eq!(text(), None);
        let direct = autostart_line(bin);
        let before = conhost_line(bin);
        for old in [before.clone(), before.replace(" run", " client")] {
            set_run(key, Some(&old)).unwrap();
            assert_eq!(text().as_deref(), Some(old.as_str()));
            assert_eq!(refresh_run(key, bin).unwrap().unwrap(), direct);
            assert_eq!(text().as_deref(), Some(direct.as_str()));
            assert!(refresh_run(key, bin).is_none());
        }
        // Changed by the user: left alone.
        let own = format!("{direct} --verbose");
        set_run(key, Some(&own)).unwrap();
        assert!(refresh_run(key, bin).is_none());
        assert_eq!(text(), Some(own));
        // Turned off, or uninstalled: gone, and stays gone.
        set_run(key, None).unwrap();
        assert_eq!(text(), None);
        assert!(refresh_run(key, bin).is_none());
        assert_eq!(text(), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_downloaded_program_installed_loses_the_mark_of_one() {
        let dir = std::env::temp_dir().join(format!("floe-mark-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("download.exe"), dir.join("floe.exe"));
        fs::write(&from, b"program").unwrap();
        fs::write(
            dir.join("download.exe:Zone.Identifier"),
            "[ZoneTransfer]\r\nZoneId=3\r\n",
        )
        .unwrap();
        assert!(fs::read(dir.join("download.exe:Zone.Identifier")).is_ok());
        copy_program(&from, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"program");
        assert!(fs::metadata(dir.join("floe.exe:Zone.Identifier")).is_err());
        fs::remove_file(&from).unwrap();
        fs::remove_file(&to).unwrap();
        fs::remove_dir(&dir).unwrap();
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
    fn the_launch_agent_runs_the_role_of_the_settings_file_at_login() {
        let a = launch_agent(
            Path::new("/Users/u/.local/bin/floe"),
            Path::new("/Users/u/.local/state/floe/floe.log"),
        );
        assert!(
            a.contains("<string>io.github.jollaman999.floe</string>"),
            "{a}"
        );
        assert!(
            a.contains(
                "<array>\n\t\t<string>/Users/u/.local/bin/floe</string>\n\t\t<string>run</string>\n\t</array>"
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
        let odd = launch_agent(Path::new("/Users/a&b/<x>/floe"), Path::new("/l"));
        assert!(
            odd.contains("<string>/Users/a&amp;b/&lt;x&gt;/floe</string>"),
            "{odd}"
        );
    }

    #[test]
    fn a_launch_agent_an_older_floe_wrote_runs_the_role_of_the_settings_file() {
        let new = launch_agent(
            Path::new("/Applications/Floe.app/Contents/MacOS/floe"),
            Path::new("/l"),
        );
        assert_eq!(role_free_agent(&new), None);
        for role in ["server", "client"] {
            let old = new.replace("<string>run</string>", &format!("<string>{role}</string>"));
            assert_ne!(old, new);
            assert_eq!(
                role_free_agent(&old).as_deref(),
                Some(new.as_str()),
                "{role}"
            );
        }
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
        assert!(e.to_string().contains("codesign"), "{e}");
        let linked = zipped_bundle(&dir.join("linked"), b"new icns", false, true);
        let e = replace_bundle(&app, &linked).unwrap_err();
        assert!(e.to_string().contains("link"), "{e}");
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
    fn uninstall_stops_only_a_floe_of_the_installed_program() {
        use std::io::Read;
        use std::process::Stdio;
        let dir = std::env::temp_dir().join(format!("floe-runs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("bin")).unwrap();
        std::os::unix::fs::symlink(dir.join("bin"), dir.join("link")).unwrap();
        // Stands for Floe: a shell waiting for a line, with the lock open.
        // It says so once it runs: until then the process still is one of
        // this program, which Floe never is with the lock open.
        let run = |name: &str, lock: &Path| {
            let program = dir.join(name);
            fs::copy("/bin/sh", &program).unwrap();
            let lock = fs::File::options().append(true).create(true).open(lock);
            let mut cmd = Command::new(&program);
            cmd.args(["-c", "echo >&2; read x"])
                .stdin(Stdio::piped())
                .stdout(lock.unwrap())
                .stderr(Stdio::piped());
            let mut child = proto::child::spawn(&mut cmd).unwrap();
            let runs = child.stderr.as_mut().unwrap().read_exact(&mut [0]);
            runs.unwrap();
            child
        };
        let (bin, lock, other) = (
            dir.join("bin/floe"),
            dir.join("floe.lock"),
            dir.join("other"),
        );
        let mut got = Vec::new();
        let end = |mut c: std::process::Child| {
            drop(c.stdin.take());
            c.wait().unwrap();
        };
        got.push(installed_runs(&bin, &lock));
        // From elsewhere, holding the lock; and installed, without it.
        let elsewhere = run("downloaded", &lock);
        let window = run("bin/floe", &other);
        got.push(installed_runs(&bin, &lock));
        end(window);
        let installed = run("bin/floe", &lock);
        got.push(installed_runs(&bin, &lock));
        got.push(installed_runs(&dir.join("link/floe"), &lock));
        // Another put in its place since it started.
        fs::remove_file(&bin).unwrap();
        got.push(installed_runs(&bin, &lock));
        fs::write(&bin, b"newer").unwrap();
        got.push(installed_runs(&bin, &lock));
        end(installed);
        got.push(installed_runs(&bin, &lock));
        end(elsewhere);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(got, [false, false, true, true, true, true, false]);
    }

    #[test]
    fn programs_that_are_not_there_are_not_the_same() {
        let dir = std::env::temp_dir().join(format!("floe-same-file-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a"), dir.join("b"));
        // Neither there: taken as the same, install would copy nothing and
        // say it did.
        let neither = same_file(&a, &b);
        fs::write(&a, b"program").unwrap();
        let one = same_file(&a, &b);
        std::os::unix::fs::symlink(&a, &b).unwrap();
        let linked = same_file(&a, &b);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!((neither, one, linked), (false, false, true));
    }

    #[test]
    fn a_copy_that_fails_leaves_the_installed_program() {
        let dir = std::env::temp_dir().join(format!("floe-put-copy-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (from, to) = (dir.join("floe-new"), dir.join("floe"));
        fs::write(&to, b"installed").unwrap();
        // Nothing there to copy.
        assert!(put_copy(&from, &to).is_err());
        assert_eq!(fs::read(&to).unwrap(), b"installed");
        fs::write(&from, b"newer").unwrap();
        put_copy(&from, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"newer");
        let mut left: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["floe", "floe-new"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_version_file_says_this_program_as_it_reads_back() {
        assert_eq!(version_in(OWN_VERSION).as_deref(), Some(OWN_VERSION));
        assert_eq!(
            version_in("0.9.0 (abc1234)\r\n").as_deref(),
            Some("0.9.0 (abc1234)")
        );
        assert_eq!(version_in(" \n"), None);
        assert!(OWN_VERSION.starts_with(env!("CARGO_PKG_VERSION")));
        assert!(OWN_VERSION.ends_with(concat!("(", env!("FLOE_COMMIT"), ")")));
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        assert_eq!(
            paths::version().file_name().and_then(|n| n.to_str()),
            Some(VERSION_FILE)
        );
    }

    #[test]
    fn a_floe_started_by_hand_takes_the_place_of_an_older_one_or_another_build() {
        use Compared::*;
        let own = "0.2.1 (abc1234)";
        // (managed, installed, here, installed version) and what it is.
        let cases: [(bool, bool, bool, Option<&str>, Compared); 12] = [
            (false, true, false, Some("0.2.0 (def5678)"), Newer),
            (false, true, false, Some("0.1.9 (abc1234)"), Newer),
            (false, true, false, Some("0.2.1 (def5678)"), Newer),
            (false, true, false, Some("0.2.1 (abc1234)\n"), Same),
            (false, true, false, Some("0.2.2 (abc1234)"), Older),
            (false, true, false, Some("0.10.0 (abc1234)"), Older),
            (false, true, false, None, Newer),
            (false, false, false, None, NotInstalled),
            (false, false, false, Some("0.2.0 (def5678)"), NotInstalled),
            (true, true, false, Some("0.2.0 (def5678)"), Managed),
            (false, true, true, Some("0.2.0 (def5678)"), Installed),
            (false, true, true, Some("0.2.2 (def5678)"), Installed),
        ];
        for (managed, installed, here, version, want) in cases {
            assert_eq!(
                compare(own, managed, installed, here, version),
                want,
                "{managed} {installed} {here} {version:?}"
            );
        }
        // A release of the same version as a test build is another build.
        assert_eq!(
            compare("0.2.0 (wip)", false, true, false, Some("0.2.0 (abc1234)")),
            Newer
        );
        assert_eq!(
            compare(OWN_VERSION, false, true, false, Some(OWN_VERSION)),
            Same
        );
    }

    #[test]
    fn the_update_names_the_commit_only_when_the_version_is_the_same() {
        let own = "0.2.1 (abc1234)";
        assert_eq!(updated_to(own, Some("0.2.0 (def5678)")), "0.2.1");
        assert_eq!(updated_to(own, None), "0.2.1");
        assert_eq!(updated_to(own, Some("0.2.1 (def5678)")), own);
    }

    #[test]
    fn a_package_install_is_told_by_where_the_program_is() {
        let m = |p: &str| managed_at(Path::new(p));
        let deb = m("/usr/bin/floe").unwrap();
        assert!(deb.has_menu);
        assert_eq!(deb.update, None, "the package that has it updates it");
        assert_eq!(
            system_packages_update("x86_64", "0.3.2"),
            "sudo apt install ./floe_0.3.2_amd64.deb, or sudo dnf install ./floe-0.3.2-1.x86_64.rpm"
        );
        assert_eq!(
            system_packages_update("aarch64", "0.3.2"),
            "sudo apt install ./floe_0.3.2_arm64.deb, or sudo dnf install ./floe-0.3.2-1.aarch64.rpm"
        );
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
            "/home/u/Downloads/floe-linux-aarch64",
            r"C:\Users\u\AppData\Local\floe\floe.exe",
            r"C:\Users\u\Downloads\floe-windows-x86_64.exe",
            r"C:\Users\u\Downloads\floe-windows-aarch64.exe",
        ] {
            assert_eq!(m(own), None, "{own}");
        }
    }

    #[test]
    fn the_package_that_has_the_program_is_read_from_its_tool() {
        // As each tool prints it, owned and not.
        assert_eq!(dpkg_owner("floe: /usr/bin/floe\n").as_deref(), Some("floe"));
        assert_eq!(
            dpkg_owner("floe:amd64: /usr/bin/floe\n").as_deref(),
            Some("floe")
        );
        assert_eq!(
            dpkg_owner("diversion by x from: /usr/bin/floe\ndiversion by x to: /usr/bin/floe.real\nfloe, other: /usr/bin/floe\n")
                .as_deref(),
            Some("floe")
        );
        assert_eq!(
            dpkg_owner("dpkg-query: no path found matching pattern /usr/bin/floe\n"),
            None
        );
        assert_eq!(rpm_owner("floe-0.3.1-1.x86_64\n").as_deref(), Some("floe"));
        assert_eq!(
            rpm_owner("floe-kvm-0.3.1-1.fc41.aarch64\n").as_deref(),
            Some("floe-kvm")
        );
        assert_eq!(
            rpm_owner("file /usr/bin/floe is not owned by any package\n"),
            None
        );
        assert_eq!(
            pacman_owner("/usr/bin/floe is owned by floe-kvm-bin 0.3.1-1\n").as_deref(),
            Some("floe-kvm-bin")
        );
        assert_eq!(pacman_owner("error: No package owns /usr/bin/floe\n"), None);

        // The first tool that has it, in turn; a tool that is missing or
        // fails says nothing.
        let ask = |said: &'static [(&'static str, &'static str)]| {
            owner_of(Path::new("/usr/bin/floe"), move |tool, args| {
                assert_eq!(args.last(), Some(&"/usr/bin/floe"));
                said.iter()
                    .find(|(t, _)| *t == tool)
                    .map(|(_, o)| o.to_string())
            })
        };
        assert_eq!(
            ask(&[
                ("dpkg-query", "floe: /usr/bin/floe\n"),
                ("rpm", "x-1-1.x\n")
            ]),
            Some(Owner::Dpkg("floe".into()))
        );
        assert_eq!(
            ask(&[("rpm", "floe-0.3.1-1.x86_64\n")]),
            Some(Owner::Rpm("floe".into()))
        );
        assert_eq!(
            ask(&[("pacman", "/usr/bin/floe is owned by floe-kvm-bin 0.3.1-1\n")]),
            Some(Owner::Pacman("floe-kvm-bin".into()))
        );
        assert_eq!(ask(&[]), None);
    }

    #[test]
    fn desktop_entries_run_the_role_of_the_settings_file() {
        let e = desktop_entry(
            Path::new("/home/u/.local/bin/floe"),
            Some(LOGIN_COMMAND),
            true,
        );
        assert!(e.contains("Exec=\"/home/u/.local/bin/floe\" run\n"), "{e}");
        assert!(e.contains("X-GNOME-Autostart-enabled=true"));
        let menu = desktop_entry(Path::new("/x"), None, false);
        assert!(menu.contains("Exec=\"/x\"\n"), "{menu}");
        assert!(!menu.contains("Autostart"));
    }

    #[test]
    fn an_entry_turned_off_in_the_desktop_s_settings_does_not_start_floe() {
        let on = desktop_entry(Path::new("/x"), Some(LOGIN_COMMAND), true);
        assert!(!turned_off(&on));
        assert!(!turned_off(""));
        assert!(!turned_off(&format!("{on}Hidden=false\n")));
        for off in [
            on.replace("enabled=true", "enabled=false"),
            on.replace("enabled=true", "enabled = false"),
            format!("{on}Hidden=true\n"),
            format!("{on}Hidden=true\r\n[Desktop Action x]\nName=x\n"),
        ] {
            assert!(turned_off(&off), "{off}");
            // Still so once the role an older Floe wrote is out of it.
            let old = off.replace(&format!(" {LOGIN_COMMAND}\n"), " server\n");
            assert!(turned_off(&role_free_entry(&old, true).unwrap()), "{old}");
        }
        // Said of something else, or in a comment.
        for on in [
            format!("{on}#Hidden=true\n"),
            format!("{on}[Desktop Action x]\nHidden=true\n"),
        ] {
            assert!(!turned_off(&on), "{on}");
        }
    }

    #[test]
    fn desktop_entries_an_older_floe_wrote_lose_the_role() {
        let bin = Path::new("/home/u/.local/bin/floe");
        let old = |role: &str, autostart: bool| {
            desktop_entry(bin, None, autostart)
                .replace(
                    "Exec=\"/home/u/.local/bin/floe\"\n",
                    &format!("Exec=\"/home/u/.local/bin/floe\" {role}\n"),
                )
                .replace("computers\n", &format!("computers ({role})\n"))
        };
        for role in ["server", "client"] {
            assert_eq!(
                role_free_entry(&old(role, true), true).as_deref(),
                Some(desktop_entry(bin, Some(LOGIN_COMMAND), true).as_str()),
                "{role}"
            );
            assert_eq!(
                role_free_entry(&old(role, false), false).as_deref(),
                Some(desktop_entry(bin, None, false).as_str()),
                "{role}"
            );
        }
        assert_eq!(
            role_free_entry(&desktop_entry(bin, Some(LOGIN_COMMAND), true), true),
            None
        );
        assert_eq!(
            role_free_entry(&desktop_entry(bin, None, false), false),
            None
        );
        // Turned off in the desktop's startup settings: kept so.
        let off = old("server", true).replace("enabled=true", "enabled=false");
        assert!(
            role_free_entry(&off, true)
                .unwrap()
                .contains("enabled=false")
        );
    }

    #[test]
    fn the_role_of_the_settings_file_is_its_role_key_first() {
        let cfg = |text: &str| config::parse(text).unwrap();
        let switched = cfg("role = client\nserver = desk.lan\nclient.lap.side = right\n");
        assert_eq!(role_in(&switched), Some("client"));
        assert_eq!(
            role_in(&cfg("role = server\nserver = desk.lan\n")),
            Some("server")
        );
        assert_eq!(role_in(&cfg("client.lap.side = right\n")), Some("server"));
        assert_eq!(role_in(&cfg("server = desk.lan\n")), Some("client"));
        assert_eq!(role_in(&cfg("")), None);
    }
}
