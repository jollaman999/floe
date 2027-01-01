//! The `floe` command: run the server (the computer with the mouse), the
//! client (the computer the cursor crosses over to), or make a pairing
//! secret for the two.

// A Windows GUI program: no console window of its own, not even for a
// moment; typed in a console, it writes there (see `attach_parent_console`).
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use proto::repeat::Repeats;
use proto::status::Status;

mod config;
mod error_text;
mod font;
mod glass;
mod i18n;
mod install;
mod known_screens;
mod layout;
mod layout_conf;
mod live;
#[cfg(any(windows, unix))]
mod logfile;
mod notify;
#[cfg(target_os = "linux")]
mod own_xkb;
mod peer_version;
mod service;
mod settings_ui;
mod signer;
#[cfg(all(windows, target_env = "gnu"))]
mod system32;
mod update;
mod update_check;

const USAGE: &str = "usage:
  floe
      with no arguments, run the server or client the settings are set up for,
      with its tray icon, and open the settings window; until the settings are
      enough to run, only the settings window, which then starts it
  floe run
      run the server or client the settings are set up for, with its tray
      icon, without the settings window: what starts at login
  floe pair [--save]
      on the server: print a new pairing string, a secret and this server's key
      fingerprint; give it to each client. --save also writes it to the
      settings file
  floe server [--secret-file FILE | --secret SECRET]
              [--side left|right|top|bottom] [--listen ADDR:PORT]
              [--align proportional|top|center|bottom] [--offset PIXELS]
              [--server-monitor N]
      share this computer's mouse and keyboard; --side says where the client's
      screen is (default listen 0.0.0.0:24900)
  floe client [--server HOST[:PORT]] [--secret-file FILE | --secret SECRET]
              [--name NAME]
      take the mouse and keyboard of the server at HOST (default port 24900)
  --secret-file reads the pairing string from FILE, or from the standard
      input when FILE is -; use it rather than --secret, which other users of
      this computer may see in the list of running programs
  floe settings
      open the settings window: pairing secret, address, and where the
      client screens are next to this one
  floe install [server|client [--secure-desktop]]
      copy floe to a fixed place, start it at login and right away, add it to
      the app menu (and on a Windows or macOS server allow it through the
      firewall);
      --secure-desktop: on a Windows client, also let the server's mouse and
      keyboard reach the UAC prompt, the lock and logon screens and windows
      run as administrator, even one someone opened as administrator in a
      standard account (a service run as SYSTEM, after asking for
      administrator approval)
  floe uninstall [--purge]
      undo install; --purge also removes the settings and received files
  floe --version
  floe --help (or -h)
      print this
  --verbose (or FLOE_LOG=debug) also logs the motion rate every second

options left out are read from the settings file floe.conf in
$XDG_CONFIG_HOME/floe (~/.config/floe), or %APPDATA%\\floe on Windows;
more clients are placed there by name with client.NAME.* keys";

/// Letters a pairing secret is written in: no 0/o, 1/l/i, so it reads back.
const ALPHABET: &[u8; 32] = b"abcdefghjkmnpqrstuvwxyz23456789-";
/// A pairing secret is this many groups of [`SECRET_GROUP_LEN`] letters.
const SECRET_GROUPS: usize = 6;
const SECRET_GROUP_LEN: usize = 5;

/// How long Quit in the tray waits for the server or client to let go of
/// the input before the process ends anyway.
const QUIT_WAIT: Duration = Duration::from_secs(3);
/// When the process was first asked to end, which `QUIT_WAIT` counts from.
static QUIT_ASKED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// Asks the server or client to return for the process to end.
fn request_end(status: &Status) {
    QUIT_ASKED.get_or_init(Instant::now);
    status.request_quit();
}

/// A file drag that macOS does not end keeps this process from starting
/// another: starts it again, as after an update. Not yet (false) while copies
/// go, and not at all within [`UNSTUCK_AGAIN`] of the last time.
#[cfg(target_os = "macos")]
fn unstick(status: &Status, restart: &AtomicBool) -> bool {
    if clip::files::copies_going() > 0 {
        return false;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.unwrap_or_default().as_secs();
    let last = std::env::var(UNSTUCK_AT).ok().and_then(|t| t.parse().ok());
    if last.is_some_and(|t: u64| now.saturating_sub(t) < UNSTUCK_AGAIN.as_secs()) {
        proto::logln!("floe: a file drag does not end again so soon; not starting again for it");
        return true;
    }
    proto::logln!("floe: a file drag does not end and keeps others from starting: starting again");
    UNSTUCK.store(now, Ordering::Release);
    restart.store(true, Ordering::Release);
    request_end(status);
    true
}

/// When this process started again for that, for the one it starts
/// ([`UNSTUCK_AT`]); 0 when it did not.
static UNSTUCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The environment variable that says so, in seconds since 1970.
const UNSTUCK_AT: &str = "FLOE_UNSTUCK_AT";
#[cfg(target_os = "macos")]
const UNSTUCK_AGAIN: Duration = Duration::from_secs(600);

/// How often the main loop looks at the status for something to tell; the
/// server or client ending wakes it at once.
const LOOK: Duration = Duration::from_secs(1);
/// The same on Windows until a window above the user's integrity level in
/// the way was told: the cursor may be held at a border by one, or be on
/// this client under one, for a moment only.
const LOOK_RAISED: Duration = Duration::from_millis(250);

fn main() -> ExitCode {
    log_panics_whole();
    proto::mem::give_large_back();
    // Remembered before an update can replace the program's file.
    let _ = proto::exe::current_exe();
    // For this process only: the windows it opens do not get it.
    if let Some(w) = std::env::var_os(REOPEN) {
        let _ = TO_REOPEN.set(settings_ui::OpenWindows::parse(&w.to_string_lossy()));
        // SAFETY: no other thread exists yet in this process.
        unsafe { std::env::remove_var(REOPEN) };
    }
    if let Some(f) = std::env::var_os(settings_ui::WINDOW_FAILED) {
        settings_ui::window_failed_before(&f);
        // SAFETY: no other thread exists yet in this process.
        unsafe { std::env::remove_var(settings_ui::WINDOW_FAILED) };
    }
    #[cfg(target_os = "linux")]
    if let Some(signal) = std::env::var_os(settings_ui::WINDOW_CRASHED) {
        // SAFETY: no other thread exists yet in this process.
        unsafe { std::env::remove_var(settings_ui::WINDOW_CRASHED) };
        let info = std::env::args().nth(1).is_some_and(|a| a == "info");
        return settings_ui::window_crashed(info, &signal.to_string_lossy());
    }
    #[cfg(target_os = "linux")]
    x_authority();
    #[cfg(windows)]
    attach_parent_console();
    #[cfg(windows)]
    notify::set_app_id();
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--verbose") {
        args.retain(|a| a != "--verbose");
        proto::status::set_verbose(true);
    }
    let rest = args.get(1..).unwrap_or_default();
    match command(args.first().map(String::as_str)) {
        Command::Version => {
            println!("floe {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Command::Help => {
            println!("{USAGE}");
            #[cfg(floe_xkb)]
            println!("{}", own_xkb::USAGE);
            ExitCode::SUCCESS
        }
        #[cfg(floe_xkb)]
        Command::Licenses => {
            print!("{}", own_xkb::LICENSES);
            ExitCode::SUCCESS
        }
        Command::Start => start(),
        Command::Run => run_set_up(),
        Command::AskNewer => {
            // SAFETY: no other thread exists yet in this process.
            let display = unsafe { settings_ui::choose_display() };
            settings_ui::run_ask_newer(display)
        }
        Command::Settings => {
            // SAFETY: no other thread exists yet in this process.
            let display = unsafe { settings_ui::choose_display() };
            logfile::follow_std(false);
            settings_ui::run(rest, display)
        }
        Command::Info => {
            // SAFETY: no other thread exists yet in this process.
            let display = unsafe { settings_ui::choose_display() };
            logfile::follow_std(false);
            settings_ui::run_info(display)
        }
        Command::Install => install::install(rest),
        Command::Uninstall => install::uninstall(rest),
        Command::Pair => pair(rest),
        Command::Server => run_server(rest),
        Command::Client => run_client(rest),
        Command::Service => service::command(rest),
        Command::Agent => service::agent(),
        Command::MacFirewall => install::mac_firewall_command(rest),
        Command::AccessCheck => {
            if access_given() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Command::Unknown => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// Typed in a cmd or PowerShell, Floe (a GUI program, so without a console
/// of its own) attaches to that console and writes its output there, unless
/// the output was sent elsewhere (`> file`, a pipe). Started from Explorer,
/// the Start menu or at login there is none: the output then goes to the log
/// file (`log_to_file_without_console`), and nothing is printed through a
/// standard handle that is not set.
#[cfg(windows)]
fn attach_parent_console() {
    use std::os::windows::io::IntoRawHandle;
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };
    // SAFETY: plain calls; the console handle stays open for the process.
    unsafe {
        let ids = [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE];
        let given = ids.map(|id| GetStdHandle(id));
        let set = |h: HANDLE| !h.is_null() && h != INVALID_HANDLE_VALUE;
        // All sent elsewhere already: no console needed, and attaching to
        // one would put console handles in their place.
        if given.into_iter().all(set) || AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        let Ok(out) = std::fs::File::options().write(true).open("CONOUT$") else {
            return;
        };
        let console = out.into_raw_handle();
        for (id, h) in ids.into_iter().zip(given) {
            SetStdHandle(id, if set(h) { h } else { console });
        }
    }
}

/// What the first argument asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Version,
    Help,
    /// See [`own_xkb::LICENSES`].
    #[cfg(floe_xkb)]
    Licenses,
    /// No arguments: see [`start`].
    Start,
    /// See [`run_set_up`].
    Run,
    Settings,
    Info,
    Install,
    Uninstall,
    Pair,
    Server,
    Client,
    /// Not in the usage: the input helper's service and the helper
    /// itself (service.rs).
    Service,
    Agent,
    /// Not in the usage: see [`watch_access`].
    AccessCheck,
    /// Not in the usage: see [`take_installed_place`].
    AskNewer,
    /// Not in the usage: see [`install::mac_firewall_command`].
    MacFirewall,
    Unknown,
}

/// The command `first` names. None is a start with no arguments, as by a
/// double-click on the downloaded file (see [`start`]).
fn command(first: Option<&str>) -> Command {
    match first {
        None => Command::Start,
        Some("settings") => Command::Settings,
        Some("--version") => Command::Version,
        Some("--help" | "-h") => Command::Help,
        #[cfg(floe_xkb)]
        Some("licenses") => Command::Licenses,
        Some("info") => Command::Info,
        Some("install") => Command::Install,
        Some("uninstall") => Command::Uninstall,
        Some("pair") => Command::Pair,
        Some("server") => Command::Server,
        Some("client") => Command::Client,
        Some("service") => Command::Service,
        Some("agent") => Command::Agent,
        Some(ACCESS_CHECK) => Command::AccessCheck,
        Some(ASK_NEWER) => Command::AskNewer,
        Some(MAC_FIREWALL) => Command::MacFirewall,
        Some(install::LOGIN_COMMAND) => Command::Run,
        Some(_) => Command::Unknown,
    }
}

/// The command a process of this program is started with to ask what to do
/// with it, newer than the Floe installed ([`take_installed_place`]).
const ASK_NEWER: &str = "ask-newer";

/// The command the macOS checks look at the firewall with
/// ([`install::mac_firewall_command`]).
const MAC_FIREWALL: &str = "macos-firewall";

/// The command a process of this program is started with to look whether
/// the Accessibility permission is given; it ends with success when it is.
const ACCESS_CHECK: &str = "access-check";
/// How often [`watch_access`] looks.
#[cfg(target_os = "macos")]
const ACCESS_POLL: Duration = Duration::from_secs(2);

/// Whether this process has the Accessibility permission (macOS; given
/// elsewhere).
fn access_given() -> bool {
    #[cfg(target_os = "macos")]
    return client::may_post_input();
    #[cfg(not(target_os = "macos"))]
    true
}

/// While the server or client waits for the Accessibility permission (see
/// `Status::wait_for_permission`), a new process of this program looks for
/// it every [`ACCESS_POLL`]: the waiting one keeps seeing the permission as
/// it was when it first asked. Once it is given, this process starts again
/// as after an update (`restart`), and the new one has it. Ends when the
/// wait ends otherwise.
#[cfg(target_os = "macos")]
fn watch_access(status: Arc<Status>, restart: Arc<AtomicBool>) {
    let watch = move || {
        let Ok(exe) = proto::exe::current_exe() else {
            return;
        };
        loop {
            thread::sleep(ACCESS_POLL);
            if !status.waits_for_permission() {
                return;
            }
            // Settings being applied: the wait starts over.
            if status.quit_requested() {
                continue;
            }
            let given = std::process::Command::new(&exe)
                .arg(ACCESS_CHECK)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if given && status.waits_for_permission() {
                proto::logln!("floe: Accessibility allowed, starting again");
                restart.store(true, Ordering::Release);
                request_end(&status);
                return;
            }
        }
    };
    if let Err(e) = thread::Builder::new().name("access".into()).spawn(watch) {
        proto::logln!("floe: cannot watch for the Accessibility permission: {e}");
    }
}

fn fail(msg: &str) -> ExitCode {
    proto::logln!("floe: {msg}");
    ExitCode::FAILURE
}

/// A random secret of about 148 bits: 30 letters from `ALPHABET` (the last one,
/// `-`, is never drawn), in groups of five for reading aloud.
fn new_secret() -> Result<String, String> {
    use ring::rand::{SecureRandom, SystemRandom};
    let rng = SystemRandom::new();
    let mut letters = Vec::with_capacity(SECRET_GROUPS * SECRET_GROUP_LEN);
    while letters.len() < SECRET_GROUPS * SECRET_GROUP_LEN {
        let mut bytes = [0u8; 64];
        rng.fill(&mut bytes)
            .map_err(|_| "no random numbers from the system".to_string())?;
        letters.extend(bytes.iter().filter_map(|&b| letter(b)));
    }
    letters.truncate(SECRET_GROUPS * SECRET_GROUP_LEN);
    Ok(letters
        .chunks(SECRET_GROUP_LEN)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-"))
}

/// The letter random byte `b` stands for, each of the 31 drawn as often as
/// any other: the bytes past the last whole 31 (248 to 255) stand for none.
fn letter(b: u8) -> Option<char> {
    (b < 248).then(|| ALPHABET[(b % 31) as usize] as char)
}

fn pair(args: &[String]) -> ExitCode {
    let save = match args {
        [] => false,
        [a] if a == "--save" => true,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let path = config::path();
    let s = match new_secret().and_then(|s| {
        let id = config::server_identity(path.as_deref())?;
        Ok(config::with_key(&s, &id.fingerprint()))
    }) {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    println!("{s}");
    if save {
        let Some(path) = path else {
            return fail("no settings folder: set HOME (APPDATA on Windows)");
        };
        if let Err(e) = config::save_value(&path, "secret", &s) {
            return fail(&format!("{}: {e}", path.display()));
        }
        eprintln!("saved to {}", path.display());
    }
    ExitCode::SUCCESS
}

/// `--key value` pairs; an unknown key or a key without a value is an error.
fn options<'a>(args: &'a [String], known: &[&str]) -> Result<Vec<(&'a str, &'a str)>, String> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(key) = it.next() {
        if !known.contains(&key.as_str()) {
            return Err(format!("unknown option {key}\n{USAGE}"));
        }
        let value = it.next().ok_or_else(|| format!("{key} needs a value"))?;
        out.push((key.as_str(), value.as_str()));
    }
    Ok(out)
}

/// Started with no arguments, as by a double-click on the downloaded file:
/// when the settings are enough to run the role they are set up for, that
/// role runs with its tray icon and the settings window opens beside it.
/// Else only the settings window opens, where Floe is set up, and it starts
/// the server or client once the settings are enough. Set up, a newer Floe
/// than the one installed takes its place instead ([`take_installed_place`]).
fn start() -> ExitCode {
    let role = set_up_role(&settings());
    let server = role == "server";
    let ready = if server {
        config::server_config(&[]).is_ok()
    } else {
        config::client_config(&[]).is_ok()
    };
    if !ready {
        // SAFETY: no other thread exists yet in this process.
        let display = unsafe { settings_ui::choose_display() };
        return settings_ui::run_until_ready(display);
    }
    if let Some(code) = take_installed_place(role) {
        return code;
    }
    let _ = TO_REOPEN.set(settings_ui::OpenWindows {
        settings: true,
        info: false,
    });
    BY_HAND.store(true, Ordering::Release);
    if server {
        run_server(&[])
    } else {
        run_client(&[])
    }
}

/// The settings file as it is; the defaults when it cannot be read.
fn settings() -> config::Config {
    config::path()
        .and_then(|p| config::load_keeping_secret(&p).ok())
        .map(|(c, _)| c)
        .unwrap_or_default()
}

/// The role, `server` or `client`, Floe runs as when started without one
/// (with no arguments, at login, from the app menu): the one the settings
/// `cfg` are set up for. The settings window saves it there, so a role
/// changed there holds at the next start.
fn set_up_role(cfg: &config::Config) -> &'static str {
    match settings_ui::role_of(cfg, cfg!(windows)) {
        settings_ui::Role::Server => "server",
        settings_ui::Role::Client => "client",
    }
}

/// `floe run`, what starts at login: the server or client the settings
/// file is set up for ([`set_up_role`]), with its tray icon, without the
/// settings window.
fn run_set_up() -> ExitCode {
    if set_up_role(&settings()) == "server" {
        run_server(&[])
    } else {
        run_client(&[])
    }
}

/// Started by hand, a newer Floe than the one installed, or another build
/// of its version, first asks in a small window what to do ([`ask_newer`]).
/// Update puts it in place of the installed one and starts it there as
/// `role` instead of running from where it is, as Update in the settings
/// window does: the running server or client quits for it, and the input
/// helper, when it is on and behind, is put in place too (one
/// administrator approval; declined, it stays behind and the settings
/// window says so). The one started there says in a notification that it is
/// done ([`update_check::started`]). Cancel ends here.
/// `None` when it is not for this one, Run this time was chosen or the
/// update did not go, and it goes on as before: an older one, the same
/// build, a Floe a package manager keeps or copies going (Update asks
/// first then).
fn take_installed_place(role: &str) -> Option<ExitCode> {
    if install::compared() != install::Compared::Newer || live::copies_going() > 0 {
        return None;
    }
    match ask_newer() {
        settings_ui::Newer::Update => {}
        settings_ui::Newer::RunOnce => {
            eprintln!("floe: newer than the Floe installed: running from here this time");
            return None;
        }
        settings_ui::Newer::Cancel => return Some(ExitCode::SUCCESS),
    }
    let before = install::installed_version();
    eprintln!(
        "floe: newer than the Floe installed ({}): putting this one in its place",
        before.as_deref().unwrap_or("?")
    );
    let (put, started) = install::take_place(role);
    if let Err(e) = put {
        eprintln!("floe: not put in place of the installed Floe: {e}");
        return None;
    }
    if let Some(install::Started::Failed(e)) = &started {
        eprintln!("floe: put in place, but cannot start it: {e}");
        return None;
    }
    if service::available() && service::behind_this() {
        eprintln!("floe: putting this program in place of the input helper");
        match service::update() {
            Ok(()) => {}
            Err(e @ service::Problem::NoFirewall) => eprintln!("floe: {e}"),
            Err(p) => eprintln!("floe: the input helper was not updated: {p}"),
        }
    }
    Some(ExitCode::SUCCESS)
}

/// What to do with this Floe, newer than the one installed, as asked in a
/// process of its own ([`ASK_NEWER`]): its window is the only one this
/// process opens before the server or client runs.
fn ask_newer() -> settings_ui::Newer {
    let exe = match proto::exe::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            eprintln!("floe: cannot ask whether to update the installed Floe: {e}");
            return settings_ui::Newer::RunOnce;
        }
    };
    let asked = std::process::Command::new(exe)
        .arg(ASK_NEWER)
        .stdin(std::process::Stdio::null())
        .status();
    match asked {
        Ok(s) => settings_ui::Newer::of_code(s.code()),
        Err(e) => {
            eprintln!("floe: cannot ask whether to update the installed Floe: {e}");
            settings_ui::Newer::RunOnce
        }
    }
}

fn run_server(args: &[String]) -> ExitCode {
    if let Err(e) = config::server_config(args) {
        return fail(&e);
    }
    let _ = STARTED_WITH.set(("server".into(), args.to_vec()));
    let args = args.to_vec();
    // Once the settings changed the settings file alone: what the settings
    // window saved is all there.
    with_tray(tray::Role::Server, "server", move |s, unchanged| {
        let a = if unchanged { args.clone() } else { Vec::new() };
        let cfg = config::server_config(&a)?;
        notify::apply_settings();
        server::run_with(cfg, s).map_err(|e| e.to_string())
    })
}

fn run_client(args: &[String]) -> ExitCode {
    if let Err(e) = config::client_config(args) {
        return fail(&e);
    }
    let _ = STARTED_WITH.set(("client".into(), args.to_vec()));
    let args = args.to_vec();
    with_tray(tray::Role::Client, "client", move |s, unchanged| {
        let a = if unchanged { args.clone() } else { Vec::new() };
        let cfg = config::client_config(&a)?;
        notify::apply_settings();
        client::run_with(cfg, s).map_err(|e| e.to_string())
    })
}

/// Runs `run` on a thread of its own, with a tray icon showing the status it
/// keeps. Quit in the tray asks it to return; after `QUIT_WAIT` (stuck on a
/// connect, or on the desktop's permission dialog) the process ends anyway.
/// When the settings file changes (the settings window saved), it stops the
/// same way and starts again as `floe COMMAND`, reading the new settings.
fn with_tray(
    role: tray::Role,
    command: &str,
    run: impl Fn(Arc<Status>, bool) -> Result<(), String> + Send + 'static,
) -> ExitCode {
    // One server or client at a time: one started again after a settings
    // change waits for the one before to let go; one started by hand while
    // another runs shows that one's settings instead.
    let restarted = std::env::var_os(RESTARTED).is_some();
    let lock = take_lock(if restarted { LOCK_WAIT } else { Duration::ZERO });
    if lock.is_none() {
        eprintln!("floe: already running; opening the settings window");
        return match std::env::current_exe()
            .and_then(|exe| proto::child::spawn(std::process::Command::new(exe).arg("settings")))
        {
            Ok(_) => ExitCode::SUCCESS,
            Err(e) => fail(&format!("cannot open the settings window: {e}")),
        };
    }
    log_to_file_without_console();
    proto::log::start();
    proto::logln!(
        "floe {} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("FLOE_COMMIT")
    );
    update::clean_old();
    let replaced = install::note_installed_version();
    install::refresh_entries(command);
    install::allow_server(command);
    notify::start();
    // The language first, for what is told at once.
    notify::apply_settings();
    update_check::started(replaced);
    if role == tray::Role::Server {
        let told = std::sync::Mutex::new(notify::Limiter::default());
        server::report_takeovers(move |t| {
            let mut told = told.lock().unwrap_or_else(|e| e.into_inner());
            if told.takeover(&t, Instant::now()) {
                notify::taken_over(t);
            }
        });
    }
    update_check::start();
    if lock.as_ref().is_some_and(|l| l._file.is_some()) {
        clip::files::receiving_alone();
    }
    let _lock = lock;
    let status = Arc::new(Status::new());
    let live = live::publish(role, status.clone());
    let restart = Arc::new(AtomicBool::new(false));
    let reload = Arc::new(AtomicBool::new(false));
    // Quit in the tray: the process ends, even while new settings are being
    // applied (`reload`, which shares the status's quit request).
    let exit = Arc::new(AtomicBool::new(false));
    let next = Arc::new(std::sync::Mutex::new(command.to_string()));
    // Asked to quit by `floe install` run again, which starts the program it
    // put in place: the settings window it may run in stays open.
    let handed_over = Arc::new(AtomicBool::new(false));
    // Started again for an update: the windows still run the old program.
    let updated = Arc::new(AtomicBool::new(false));
    watch_settings(
        status.clone(),
        restart.clone(),
        reload.clone(),
        next.clone(),
        [exit.clone(), handed_over.clone(), updated.clone()],
    );
    let (done_tx, done) = mpsc::channel();
    let worker = {
        let (status, reload, exit) = (status.clone(), reload.clone(), exit.clone());
        thread::Builder::new().name("floe".into()).spawn(move || {
            let _ = done_tx.send(run_until_done(&run, &status, &reload, &exit));
        })
    };
    if let Err(e) = worker {
        return fail(&e.to_string());
    }
    tray::set_labels(settings_ui::tray_labels());
    tray::on_quit(|| {
        QUIT_ASKED.get_or_init(Instant::now);
    });
    let tray = tray::spawn(role, status.clone(), exit.clone())
        .map_err(|e| proto::logln!("floe: no tray icon: {e}"))
        .ok();
    if BY_HAND.load(Ordering::Acquire) {
        install::ask_for_helper_at_start();
    }
    update_check::helper_at_start();
    // Also the windows install run again closed, as it started this one.
    settings_ui::reopen(
        TO_REOPEN
            .get()
            .copied()
            .unwrap_or_default()
            .with(install::take_reopen()),
    );
    // Whether the wait for a permission was told, once per process.
    let mut told = false;
    // The peers of another protocol version told.
    let mut told_versions = notify::Limiter::default();
    // Whether the server's identity changed at the last look: told each time
    // it does.
    let mut changed = false;
    // Whether the input injected here was told dropped (a Windows client
    // without the input helper, under a window above the user's
    // integrity level), once per process.
    let mut told_dropped = false;
    // Whether the cursor held at a client's border by a window above the
    // user's integrity level in front was told (a Windows server), once per
    // process.
    let mut told_unseen = false;
    // Whether this computer's session was used from another computer at the
    // last look: told each time it comes to be.
    let mut remote = false;
    #[cfg(unix)]
    {
        let (status, exit) = (status.clone(), exit.clone());
        let caught = stop_signal::catch(move || {
            if !exit.swap(true, Ordering::AcqRel) {
                proto::logln!("floe: asked to stop by a signal, quitting");
                request_end(&status);
            }
        });
        if let Err(e) = caught {
            proto::logln!("floe: a stop signal ends this at once: {e}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let (status, restart) = (status.clone(), restart.clone());
        server::restart_with(move || unstick(&status, &restart));
    }
    let result = loop {
        // macOS: the main thread runs the AppKit event loop the file drags need.
        #[cfg(target_os = "macos")]
        server::pump_main(Duration::from_millis(100));
        if !told && status.waits_for_permission() {
            told = true;
            notify::permission_missing();
            #[cfg(target_os = "macos")]
            watch_access(status.clone(), restart.clone());
        }
        if let Some(m) = status.mismatch()
            && told_versions.mismatch(&m, Instant::now())
        {
            notify::version_mismatch(m);
        }
        let now_changed = status.server_changed();
        if now_changed && !changed {
            notify::server_changed();
        }
        changed = now_changed;
        if !told_dropped && status.input_dropped() {
            told_dropped = true;
            notify::input_dropped();
        }
        if !told_unseen && status.cross_unseen() && front_raised() {
            told_unseen = true;
            notify::cross_unseen();
        }
        let now_remote = status.remote_session();
        if now_remote && !remote {
            notify::remote_session();
        }
        remote = now_remote;
        let raised_untold = match role {
            tray::Role::Server => !told_unseen,
            tray::Role::Client => !told_dropped,
        };
        let wait = if cfg!(target_os = "macos") {
            // Waited in `pump_main` above.
            Duration::from_millis(1)
        } else if ending(&status, &reload, &exit) {
            Duration::from_millis(100)
        } else if cfg!(windows) && raised_untold {
            LOOK_RAISED
        } else {
            LOOK
        };
        match done.recv_timeout(wait) {
            Ok(r) => break r,
            Err(RecvTimeoutError::Disconnected) => break Err("stopped unexpectedly".into()),
            Err(RecvTimeoutError::Timeout) if ending(&status, &reload, &exit) => {
                if QUIT_ASKED.get_or_init(Instant::now).elapsed() > QUIT_WAIT {
                    proto::logln!("floe: did not stop within {QUIT_WAIT:?}, quitting anyway");
                    break Ok(());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    };
    // The tray icon is taken away (or it stays as a ghost until hovered),
    // waiting a moment at most for its thread.
    let (gone_tx, gone) = mpsc::channel();
    let _ = thread::Builder::new()
        .name("tray-end".into())
        .spawn(move || {
            drop(tray);
            let _ = gone_tx.send(());
        });
    let _ = gone.recv_timeout(Duration::from_secs(1));
    // Stopped first: a write after the removal would leave a status line of
    // a process that is gone.
    live.stop();
    live::clear();
    let code = if restart.load(Ordering::Acquire) {
        // The info window that installed the update would go on saying it
        // starts again, and the windows run the old program: they close, and
        // open from the new one's tray.
        let open = if updated.load(Ordering::Acquire) {
            settings_ui::close_windows()
        } else {
            settings_ui::OpenWindows::default()
        };
        let cmd = next.lock().unwrap_or_else(|e| e.into_inner()).clone();
        start_again(&cmd, open)
    } else {
        if !handed_over.load(Ordering::Acquire) {
            settings_ui::close_windows();
        }
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e),
        }
    };
    // Copies called off while something of this program still read them:
    // nothing does from now on.
    clip::files::remove_kept_asked();
    // The standard error itself is not touched here: whoever is held up
    // writing to it holds its lock.
    proto::log::flush(proto::log::FLUSH_WAIT);
    let _written = panics_written(&PANIC_WRITE, PANIC_WRITE_WAIT);
    std::process::exit(if code == ExitCode::SUCCESS { 0 } else { 1 })
}

/// Held while a panic message is written, and by the process as it ends
/// ([`panics_written`]): a thread that panics just as the process ends
/// writes its whole message first.
static PANIC_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Longest the end of the process waits for a panic message being written.
const PANIC_WRITE_WAIT: Duration = Duration::from_secs(2);

/// Writes the message of every panic to the standard error (the log file)
/// in one piece, under [`PANIC_WRITE`]. Rust's own writes a long message in
/// parts, and the process ending in between left only `thread '` of one.
fn log_panics_whole() {
    std::panic::set_hook(Box::new(|info| {
        let backtrace = std::backtrace::Backtrace::capture();
        let backtrace = (backtrace.status() == std::backtrace::BacktraceStatus::Captured)
            .then(|| backtrace.to_string());
        let text = panic_text(
            thread::current().name(),
            info.location(),
            panic_message(info.payload()),
            backtrace.as_deref(),
        );
        let _writing = PANIC_WRITE.lock().unwrap_or_else(|e| e.into_inner());
        let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), text.as_bytes());
    }));
}

/// What a panic carries, as text.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s
    } else {
        "Box<dyn Any>"
    }
}

/// The whole message of a panic of the thread `name` at `location`, as
/// Rust's own says it, with `backtrace` when one was taken.
fn panic_text(
    name: Option<&str>,
    location: Option<&std::panic::Location<'_>>,
    msg: &str,
    backtrace: Option<&str>,
) -> String {
    let name = name.unwrap_or("<unnamed>");
    let mut text = match location {
        Some(l) => format!("\nthread '{name}' panicked at {l}:\n{msg}\n"),
        None => format!("\nthread '{name}' panicked:\n{msg}\n"),
    };
    if let Some(b) = backtrace {
        text.push_str("stack backtrace:\n");
        text.push_str(b);
        if !b.ends_with('\n') {
            text.push('\n');
        }
    }
    text
}

/// Waits up to `wait` for a panic message being written under `lock` to be
/// all out, then holds `lock`: a panic after that writes nothing, as the
/// process is ending. `None` when the wait ran out.
fn panics_written(
    lock: &'static std::sync::Mutex<()>,
    wait: Duration,
) -> Option<std::sync::MutexGuard<'static, ()>> {
    let until = Instant::now() + wait;
    loop {
        match lock.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) if Instant::now() >= until => return None,
            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// A stop signal (`SIGTERM` at logout, from systemd or `kill`; `SIGINT`
/// typed in the terminal; `SIGHUP` when it closes) ends the process as Quit
/// in the tray does, so that what it holds goes: mounts, notifications,
/// copies coming in. The handler only writes to a pipe, which wakes the
/// thread that asks for the quit, and puts the default back: a second signal
/// ends the process at once. A signal ignored when the process started
/// (`nohup`) stays ignored.
#[cfg(unix)]
mod stop_signal {
    use std::ffi::{c_int, c_void};
    use std::io::Read;
    use std::os::fd::IntoRawFd;
    use std::sync::atomic::{AtomicI32, Ordering};

    // The same on Linux and macOS.
    const SIGHUP: c_int = 1;
    const SIGINT: c_int = 2;
    const SIGTERM: c_int = 15;
    const SIG_DFL: usize = 0;
    const SIG_IGN: usize = 1;

    /// The writing end of the pipe, open for the life of the process.
    static WAKE: AtomicI32 = AtomicI32::new(-1);

    unsafe extern "C" {
        fn signal(signum: c_int, handler: usize) -> usize;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    }

    extern "C" fn on_signal(sig: c_int) {
        // SAFETY: `write` and `signal` are safe to call in a signal handler;
        // the byte lives through the call.
        unsafe {
            write(WAKE.load(Ordering::SeqCst), [1u8].as_ptr().cast(), 1);
            signal(sig, SIG_DFL);
        }
    }

    /// Catches the stop signals from now on: each calls `on_stop`, on a
    /// thread of its own. Once per process.
    pub fn catch(on_stop: impl Fn() + Send + 'static) -> std::io::Result<()> {
        let (mut woken, wake) = std::io::pipe()?;
        std::thread::Builder::new()
            .name("stop-signal".into())
            .spawn(move || {
                while woken.read_exact(&mut [0]).is_ok() {
                    on_stop();
                }
            })?;
        WAKE.store(wake.into_raw_fd(), Ordering::SeqCst);
        let handler = on_signal as extern "C" fn(c_int) as usize;
        for sig in [SIGHUP, SIGINT, SIGTERM] {
            // SAFETY: the handler only stores to an atomic and calls `signal`.
            let before = unsafe { signal(sig, handler) };
            if before == SIG_IGN {
                // SAFETY: as above.
                unsafe { signal(sig, SIG_IGN) };
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        unsafe extern "C" {
            fn raise(sig: c_int) -> c_int;
        }

        #[test]
        fn a_stop_signal_is_caught_once_and_an_ignored_one_stays_ignored() {
            let (tx, stops) = std::sync::mpsc::channel();
            let soon = std::time::Duration::from_secs(5);
            // SAFETY: plain calls; no other test of this program handles signals.
            unsafe {
                signal(SIGINT, SIG_IGN);
                catch(move || tx.send(()).unwrap()).unwrap();
                assert_eq!(raise(SIGINT), 0);
                assert_eq!(raise(SIGHUP), 0);
                assert_eq!(stops.recv_timeout(soon), Ok(()), "told of the signal");
                assert!(stops.try_recv().is_err(), "the ignored one was told");
                assert_eq!(signal(SIGHUP, SIG_DFL), SIG_DFL, "the default is back");
                assert_eq!(signal(SIGINT, SIG_DFL), SIG_IGN, "still ignored");
                let handler = on_signal as extern "C" fn(c_int) as usize;
                assert_eq!(signal(SIGTERM, SIG_DFL), handler, "caught");
            }
        }
    }
}

/// How long a server or client that could not start (a server address half
/// typed, a port taken) waits before it tries again, unless the settings
/// change first.
const RUN_RETRY: Duration = Duration::from_secs(5);

/// Points `XAUTHORITY` at the desktop's X authority file when the process
/// was started with an X display but without it (from a terminal over SSH,
/// by `systemd-run`, by a tool): its windows and the drop targets on
/// Xwayland then reach the X server as when it is started from the
/// desktop, instead of a bare Wayland window frame and no file drags.
#[cfg(target_os = "linux")]
fn x_authority() {
    if std::env::var_os("DISPLAY").is_none() || std::env::var_os("XAUTHORITY").is_some() {
        return;
    }
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from);
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    if let Some(found) = find_x_authority(runtime.as_deref(), home.as_deref()) {
        eprintln!("floe: no XAUTHORITY: using {}", found.display());
        // SAFETY: no other thread exists yet in this process.
        unsafe { std::env::set_var("XAUTHORITY", &found) };
    }
}

/// The X authority file to use: the newest of GNOME's (mutter's Xwayland)
/// and KDE's in the runtime folder, else `~/.Xauthority`.
#[cfg(any(target_os = "linux", test))]
fn find_x_authority(
    runtime: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    let newest = runtime
        .and_then(|r| std::fs::read_dir(r).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with(".mutter-Xwaylandauth.") || name.starts_with("xauth_")
        })
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            meta.is_file().then(|| (meta.modified().ok(), e.path()))
        })
        .max_by_key(|(at, _)| *at)
        .map(|(_, path)| path);
    newest.or_else(|| home.map(|h| h.join(".Xauthority")).filter(|p| p.is_file()))
}

/// How long a server or client ran at least when one that ends with the
/// error of the one before it did not just fail again: the error is logged
/// again then.
const RAN_WELL: Duration = Duration::from_secs(60);

/// Runs the server or client, again each time the settings changed
/// (`reload`), until it returns for good: Quit in the tray (`exit`) ends it
/// even when the settings changed too. `run` is told whether they did not
/// change yet: the startup options still apply. One that fails to start does
/// not end the process: its error shows, and it runs again after
/// [`RUN_RETRY`] or as soon as the settings change. An error that stays the
/// same is not logged each time ([`Repeats`]).
fn run_until_done(
    run: &impl Fn(Arc<Status>, bool) -> Result<(), String>,
    status: &Arc<Status>,
    reload: &AtomicBool,
    exit: &AtomicBool,
) -> Result<(), String> {
    let mut unchanged = true;
    let mut failures = Repeats::new();
    loop {
        let started = Instant::now();
        let r = run(status.clone(), unchanged);
        if started.elapsed() >= RAN_WELL {
            failures.over();
        }
        if !exit.load(Ordering::Acquire) && reload.swap(false, Ordering::AcqRel) {
            unchanged = false;
            status.reset_quit();
            // A Quit between the look above and the reset: its request was
            // just taken back, so end here.
            if !exit.load(Ordering::Acquire) {
                failures.over();
                proto::logln!("floe: the settings changed, applying them");
                continue;
            }
        }
        if let Err(e) = &r
            && !exit.load(Ordering::Acquire)
            && !status.quit_requested()
        {
            let line = format!(
                "floe: {e}; trying again every {} s, or when the settings change",
                RUN_RETRY.as_secs()
            );
            if let Some(line) = failures.say(&line, Instant::now()) {
                proto::logln!("{line}");
            }
            // What the run said of this error itself stays: what kind it is.
            if status.snapshot().error != *e {
                status.set_error(e);
            }
            let until = Instant::now() + RUN_RETRY;
            while Instant::now() < until && !reload.load(Ordering::Acquire) {
                if exit.load(Ordering::Acquire) || status.quit_requested() {
                    return r;
                }
                thread::sleep(Duration::from_millis(100));
            }
            if reload.swap(false, Ordering::AcqRel) {
                unchanged = false;
                status.reset_quit();
                failures.over();
                proto::logln!("floe: the settings changed, applying them");
            }
            continue;
        }
        return r;
    }
}

/// Whether the process is ending, so a server or client that does not
/// return within `QUIT_WAIT` is left behind: Quit in the tray, or a quit
/// request that is not for applying new settings.
fn ending(status: &Status, reload: &AtomicBool, exit: &AtomicBool) -> bool {
    exit.load(Ordering::Acquire) || (status.quit_requested() && !reload.load(Ordering::Acquire))
}

/// Set for a server or client started again after its settings changed: the
/// one before may still show as running for a moment.
const RESTARTED: &str = "FLOE_RESTARTED";
/// Set for a server or client started again after an update: the windows
/// the one before closed (`settings`, `info`), which it opens again, as they
/// ran the program before the update.
const REOPEN: &str = "FLOE_REOPEN";
/// What [`REOPEN`] said when this process started.
static TO_REOPEN: std::sync::OnceLock<settings_ui::OpenWindows> = std::sync::OnceLock::new();

/// Whether the server or client was started by hand, with no arguments, and
/// not at login or by another Floe.
static BY_HAND: AtomicBool = AtomicBool::new(false);

/// The command and the options this process was started with.
static STARTED_WITH: std::sync::OnceLock<(String, Vec<String>)> = std::sync::OnceLock::new();
/// Set once the settings file was read again: from then on it holds
/// everything, and the startup options no longer apply.
static SETTINGS_RELOADED: AtomicBool = AtomicBool::new(false);

/// The options to start `command` again with: the startup ones while they
/// still apply (an update before any settings change, same role), else none.
fn options_again(command: &str) -> Vec<String> {
    options_for(
        STARTED_WITH.get(),
        SETTINGS_RELOADED.load(Ordering::Acquire),
        command,
    )
}

fn options_for(
    started: Option<&(String, Vec<String>)>,
    reloaded: bool,
    command: &str,
) -> Vec<String> {
    match started {
        Some((c, args)) if c == command && !reloaded => args.clone(),
        _ => Vec::new(),
    }
}

/// Without a console (the Start menu entry, autostart) the output goes to the
/// log file, so a failure leaves a trace. Windows only: on Linux the desktop
/// session keeps it, on macOS the launch agent sends it to the log file. The
/// log file is kept in bounds while it runs (`logfile`), on Unix when the
/// output was sent there (the launch agent, `start_again`, `floe install`).
fn log_to_file_without_console() {
    #[cfg(unix)]
    logfile::follow_std(true);
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::GetConsoleWindow;
        // SAFETY: a plain call.
        if !unsafe { GetConsoleWindow() }.is_null() {
            return;
        }
        let log = live::log_path();
        if let Some(dir) = log.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Started again (`start_again`): after what the one before wrote.
        let again = std::env::var_os(RESTARTED).is_some();
        keep_last_log(&log, again);
        let opened = std::fs::File::options()
            .create(true)
            .write(true)
            .append(again)
            .truncate(!again)
            .open(&log);
        if let Ok(f) = opened {
            logfile::write_to(f);
        }
    }
}

/// A new start keeps the log of the one before beside its own, as
/// `floe.log.old`: that one may have ended without a word, and its last lines
/// tell how. One started again writes after them instead.
#[cfg(any(windows, test))]
fn keep_last_log(log: &std::path::Path, again: bool) {
    if !again {
        let _ = std::fs::rename(log, log.with_file_name("floe.log.old"));
    }
}

/// The lock the running server or client holds: a file in the user's own
/// folder (`live::dir`), so one per user, which other users cannot take.
const LOCK_NAME: &str = "floe.lock";
/// How long one started again waits for the one before to end.
const LOCK_WAIT: Duration = Duration::from_secs(30);

/// Whether the window in front is of a process above the user's integrity
/// level (Windows; elsewhere there is none).
fn front_raised() -> bool {
    #[cfg(windows)]
    return client::windesk::front_raised();
    #[cfg(not(windows))]
    false
}

/// The one-instance lock, held until dropped or the process ends.
struct Lock {
    /// `None` when there is no folder to keep it in: then nothing is locked.
    _file: Option<live::Held>,
}

/// Takes the one-instance lock, trying for `wait`: `None` while another
/// server or client of this user holds it.
fn take_lock(wait: Duration) -> Option<Lock> {
    match live::lock(LOCK_NAME, wait) {
        Ok(Some(f)) => Some(Lock { _file: Some(f) }),
        Ok(None) => None,
        Err(e) => {
            eprintln!("floe: no one-instance lock ({e}); not looking for another one running");
            Some(Lock { _file: None })
        }
    }
}

/// How often the settings file is looked at for a change.
const SETTINGS_CHECK_EVERY: Duration = Duration::from_secs(1);

/// The mark an update leaves beside the settings file at `settings` for the
/// running server or client, as one starts. One there already is from an
/// update while none ran: this is the new program, and the first change of
/// the settings would only start it again.
fn restart_mark(settings: &std::path::Path) -> std::path::PathBuf {
    let mark = settings.with_file_name(update::RESTART_MARK);
    let _ = std::fs::remove_file(&mark);
    mark
}

/// When the settings file changes, takes in place what it takes as it goes
/// ([`Change::Apply`]); else asks the running server or client to stop
/// with `reload` set, so it runs again with them in this process; with
/// `restart` instead when an update put a new program in place
/// ([`update::RESTART_MARK`] beside the settings file); with `exit` and
/// `handed_over` when install was run again and starts the program itself,
/// or uninstall runs ([`install::QUIT_MARK`]); `updated` says the restart
/// is for an update.
fn watch_settings(
    status: Arc<Status>,
    restart: Arc<AtomicBool>,
    reload: Arc<AtomicBool>,
    command: Arc<std::sync::Mutex<String>>,
    [exit, handed_over, updated]: [Arc<AtomicBool>; 3],
) {
    let Some(path) = config::path() else {
        return;
    };
    let mark = restart_mark(&path);
    let quit_mark = path.with_file_name(install::QUIT_MARK);
    let file = path.clone();
    let read = move || config::load_keeping_secret(&file).ok().map(|(c, _)| c);
    let stamp = move || std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    let mut last = stamp();
    let mut settings = read();
    let _ = thread::Builder::new()
        .name("settings".into())
        .spawn(move || {
            loop {
                thread::sleep(SETTINGS_CHECK_EVERY);
                let now = stamp();
                if now == last {
                    continue;
                }
                last = now;
                let quit = std::fs::read_to_string(&quit_mark).unwrap_or_default();
                if std::fs::remove_file(&quit_mark).is_ok() {
                    proto::logln!("{}", install::quit_note(&quit));
                    handed_over.store(true, Ordering::Release);
                    exit.store(true, Ordering::Release);
                    request_end(&status);
                    return;
                }
                if std::fs::remove_file(&mark).is_ok() {
                    proto::logln!("floe: updated, starting the new program");
                    updated.store(true, Ordering::Release);
                    restart.store(true, Ordering::Release);
                    request_end(&status);
                    return;
                }
                let now_settings = read();
                let mut cmd = command.lock().unwrap_or_else(|e| e.into_inner());
                let change = change_of(settings.as_ref(), now_settings.as_ref(), &cmd);
                settings = now_settings;
                match change {
                    Change::Role(r) => {
                        proto::logln!("floe: the role changed to {r}, starting again");
                        *cmd = r;
                        restart.store(true, Ordering::Release);
                        request_end(&status);
                        return;
                    }
                    Change::Apply => {
                        drop(cmd);
                        proto::logln!("floe: the settings changed, applying them as it runs");
                        notify::apply_settings();
                    }
                    Change::Rerun => {
                        drop(cmd);
                        SETTINGS_RELOADED.store(true, Ordering::Release);
                        reload.store(true, Ordering::Release);
                        status.request_quit();
                    }
                }
            }
        });
}

/// What a change of the settings file asks of the server or client running.
#[derive(Debug, PartialEq)]
enum Change {
    /// The other role chosen: start again as that.
    Role(String),
    /// Settings it reads only as it starts: run again, which cuts off the
    /// file copies going (the settings window asks first).
    Rerun,
    /// Only settings it takes as it goes ([`notify::apply_settings`]): the
    /// connection and the copies going go on.
    Apply,
}

/// The [`Change`] from the settings `before` to `after` (`None` for a file
/// that does not read) for the server or client running as `command`.
fn change_of(
    before: Option<&config::Config>,
    after: Option<&config::Config>,
    command: &str,
) -> Change {
    if let Some(r) = after.and_then(|c| c.role.as_deref())
        && r != command
    {
        return Change::Role(r.to_string());
    }
    match (before, after) {
        (Some(b), Some(a)) if !b.reruns(a) => Change::Apply,
        _ => Change::Rerun,
    }
}

/// Starts this program again as `floe COMMAND`: every setting is in the file
/// now, as the settings window saved it. After an update the new one opens
/// `reopen` again, the windows this one closed.
fn start_again(command: &str, reopen: settings_ui::OpenWindows) -> ExitCode {
    let mut cmd = std::process::Command::new(match proto::exe::current_exe() {
        Ok(exe) => exe,
        Err(e) => return fail(&format!("cannot start again: {e}")),
    });
    let (options, secret) = config::secret_to_stdin(options_again(command));
    cmd.arg(command).args(options).env(RESTARTED, "1");
    match UNSTUCK.load(Ordering::Acquire) {
        0 => cmd.env_remove(UNSTUCK_AT),
        at => cmd.env(UNSTUCK_AT, at.to_string()),
    };
    if secret.is_some() {
        cmd.stdin(std::process::Stdio::piped());
    }
    if reopen != settings_ui::OpenWindows::default() {
        cmd.env(REOPEN, reopen.text());
    }
    if proto::status::verbose() {
        cmd.arg("--verbose");
    }
    // Started without the console it had: its output goes to the log file,
    // added after what this one wrote there, which may write more.
    if let Ok(f) = live::open_log(&live::log_path()) {
        if let Ok(f2) = f.try_clone() {
            cmd.stdout(f2);
        }
        cmd.stderr(f);
    }
    match proto::child::spawn(&mut cmd) {
        Ok(mut child) => {
            if let (Some(s), Some(mut to)) = (secret, child.stdin.take())
                && let Err(e) = std::io::Write::write_all(&mut to, format!("{s}\n").as_bytes())
            {
                return fail(&format!("cannot hand the secret on: {e}"));
            }
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("cannot start again: {e}")),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_letter_of_a_secret_is_as_likely_as_any_other() {
        let mut count = [0u32; 31];
        for b in 0..=255u8 {
            if let Some(c) = letter(b) {
                count[ALPHABET.iter().position(|&a| a as char == c).unwrap()] += 1;
            }
        }
        assert_eq!(count, [8; 31], "each letter from 8 of the 256 bytes");
        assert_eq!((248..=255u8).filter_map(letter).count(), 0);
        assert!(!(0..=255u8).filter_map(letter).any(|c| c == '-'));
    }

    use super::*;

    #[test]
    fn started_without_a_role_floe_runs_the_one_the_settings_file_says() {
        let cfg = |text: &str| config::parse(text).unwrap();
        // Set up as a server, then changed to a client in the settings
        // window: the clients placed stay in the file.
        let switched = cfg("role = client\nserver = desk.lan\nclient.lap.side = right\n");
        assert_eq!(set_up_role(&switched), "client");
        let back = cfg("role = server\nserver = desk.lan\nclient.lap.side = right\n");
        assert_eq!(set_up_role(&back), "server");
        assert_eq!(command(Some(install::LOGIN_COMMAND)), Command::Run);
        assert_eq!(command(Some(ASK_NEWER)), Command::AskNewer);
        assert_eq!(command(None), Command::Start);
    }

    #[test]
    fn a_panic_is_told_whole_with_its_thread_and_place() {
        let at = std::panic::Location::caller();
        let long = "x".repeat(4000);
        let text = panic_text(Some("server-sink"), Some(at), &long, None);
        assert_eq!(
            text,
            format!(
                "\nthread 'server-sink' panicked at {}:{}:{}:\n{long}\n",
                at.file(),
                at.line(),
                at.column()
            )
        );
        assert_eq!(
            panic_text(None, None, "boom", Some("   0: main")),
            "\nthread '<unnamed>' panicked:\nboom\nstack backtrace:\n   0: main\n"
        );
        let s: Box<dyn std::any::Any + Send> = Box::new("static");
        assert_eq!(panic_message(&*s), "static");
        let s: Box<dyn std::any::Any + Send> = Box::new(String::from("owned"));
        assert_eq!(panic_message(&*s), "owned");
        let s: Box<dyn std::any::Any + Send> = Box::new(7u8);
        assert_eq!(panic_message(&*s), "Box<dyn Any>");
    }

    #[test]
    fn the_process_ends_once_a_panic_message_being_written_is_out() {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let (held, released) = mpsc::channel();
        let writer = thread::spawn(move || {
            let _writing = LOCK.lock().unwrap();
            held.send(()).unwrap();
            thread::sleep(Duration::from_millis(300));
        });
        released.recv().unwrap();
        let start = Instant::now();
        let ending = panics_written(&LOCK, Duration::from_secs(30));
        assert!(ending.is_some());
        assert!(
            start.elapsed() >= Duration::from_millis(250),
            "{:?}",
            start.elapsed()
        );
        writer.join().unwrap();

        // A write that never ends holds the end up only as long as given.
        drop(ending);
        let (held, released) = mpsc::channel();
        let (stop, stopped) = mpsc::channel::<()>();
        let writer = thread::spawn(move || {
            let _writing = LOCK.lock().unwrap();
            held.send(()).unwrap();
            let _ = stopped.recv();
        });
        released.recv().unwrap();
        let start = Instant::now();
        assert!(panics_written(&LOCK, Duration::from_millis(100)).is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
        drop(stop);
        writer.join().unwrap();
    }

    #[test]
    fn settings_taken_as_it_goes_do_not_run_it_again() {
        let secret = new_secret().unwrap();
        let text = format!("role = client\nsecret = {secret}\nserver = example.invalid\n");
        let read = |t: &str| config::parse(t).ok();
        let before = read(&text);
        let with = |key: &str, value: &str| read(&config::set_value(&text, key, value));
        let change =
            |after: Option<config::Config>| change_of(before.as_ref(), after.as_ref(), "client");
        assert_eq!(change(with("language", "ko")), Change::Apply);
        assert_eq!(change(with("notify", "off")), Change::Apply);
        assert_eq!(change(with("max_copy_size", "2G")), Change::Apply);
        assert_eq!(change(with("secure_desktop", "off")), Change::Apply);
        assert_eq!(change(with("swap_control_command", "on")), Change::Apply);
        assert_eq!(change(with("reverse_wheel", "on")), Change::Apply);
        assert_eq!(change(with("server", "other.invalid")), Change::Rerun);
        assert_eq!(change(with("name", "desk")), Change::Rerun);
        assert_eq!(
            change(with("role", "server")),
            Change::Role("server".into())
        );
        // A file that does not read: run again, which says what is wrong.
        assert_eq!(change(read("colour = blue\n")), Change::Rerun);
        assert_eq!(
            change_of(None, with("language", "ko").as_ref(), "client"),
            Change::Rerun
        );
    }

    #[test]
    fn a_restart_mark_left_while_nothing_ran_does_not_start_it_again() {
        let dir = std::env::temp_dir().join(format!("floe-mark-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("floe.conf");
        std::fs::write(&settings, "role = server\n").unwrap();
        let left = dir.join(update::RESTART_MARK);
        std::fs::write(&left, "").unwrap();
        let mark = restart_mark(&settings);
        let (same, still) = (mark == left, left.exists());
        // One an update leaves from now on is seen.
        std::fs::write(&left, "").unwrap();
        let seen = mark.exists();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(same && seen);
        assert!(!still, "the mark from before it started is gone");
    }

    #[test]
    fn a_new_start_keeps_the_log_before_and_a_restart_writes_after_it() {
        let dir = std::env::temp_dir().join(format!("floe-log-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("floe.log");
        let old = dir.join("floe.log.old");
        let read = |p: &std::path::Path| std::fs::read_to_string(p).unwrap();
        std::fs::write(&log, "first").unwrap();
        keep_last_log(&log, false);
        assert_eq!(read(&old), "first");
        assert!(!log.exists());
        std::fs::write(&log, "second").unwrap();
        keep_last_log(&log, true);
        assert_eq!(read(&log), "second");
        assert_eq!(read(&old), "first");
        // The one before that goes.
        keep_last_log(&log, false);
        assert_eq!(read(&old), "second");
        // Nothing to keep on the first start.
        keep_last_log(&log, false);
        assert_eq!(read(&old), "second");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn secrets_are_long_random_and_readable() {
        let a = new_secret().unwrap();
        let b = new_secret().unwrap();
        assert_ne!(a, b);
        let letters: String = a.chars().filter(|c| *c != '-').collect();
        assert_eq!(letters.len(), 30);
        assert!(letters.bytes().all(|c| ALPHABET[..31].contains(&c)), "{a}");
        assert_eq!(a.split('-').count(), 6);
    }

    #[test]
    fn an_update_starts_again_with_the_startup_options_until_the_settings_take_over() {
        let started = (
            "server".to_string(),
            vec!["--side".to_string(), "right".to_string()],
        );
        let opts = |reloaded, command| options_for(Some(&started), reloaded, command);
        assert_eq!(opts(false, "server"), ["--side", "right"]);
        assert!(opts(true, "server").is_empty());
        assert!(opts(false, "client").is_empty());
        assert!(options_for(None, false, "server").is_empty());
    }

    #[test]
    fn the_newest_x_authority_of_the_desktop_is_found() {
        let dir = std::env::temp_dir().join(format!("floe-xauth-{}", std::process::id()));
        let (run, home) = (dir.join("run"), dir.join("home"));
        std::fs::create_dir_all(&run).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        // Nothing: none.
        assert_eq!(find_x_authority(Some(&run), Some(&home)), None);
        // Only ~/.Xauthority.
        std::fs::write(home.join(".Xauthority"), b"x").unwrap();
        assert_eq!(
            find_x_authority(Some(&run), Some(&home)),
            Some(home.join(".Xauthority"))
        );
        // GNOME's: the newest of two, before ~/.Xauthority.
        let now = std::time::SystemTime::now();
        for (name, ago) in [
            (".mutter-Xwaylandauth.OLD", 3600),
            (".mutter-Xwaylandauth.NEW", 10),
        ] {
            let f = std::fs::File::create(run.join(name)).unwrap();
            f.set_modified(now - Duration::from_secs(ago)).unwrap();
        }
        std::fs::write(run.join("something-else"), b"x").unwrap();
        assert_eq!(
            find_x_authority(Some(&run), Some(&home)),
            Some(run.join(".mutter-Xwaylandauth.NEW"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_that_cannot_start_waits_for_new_settings_instead_of_ending() {
        let status = Arc::new(Status::new());
        let (reload, exit) = (AtomicBool::new(false), AtomicBool::new(false));
        let runs = std::cell::Cell::new(0);
        let started = Instant::now();
        // A half typed server address: the first run fails, and the
        // settings change while it waits; the second one runs.
        let r = run_until_done(
            &|_: Arc<Status>, first| {
                runs.set(runs.get() + 1);
                if first {
                    reload.store(true, Ordering::Release);
                    return Err("server 10.10.: no address".into());
                }
                Ok(())
            },
            &status,
            &reload,
            &exit,
        );
        assert_eq!((r, runs.get()), (Ok(()), 2));
        assert!(started.elapsed() < RUN_RETRY, "{:?}", started.elapsed());

        // They do not change: it runs again as it was started.
        let (reload, exit) = (AtomicBool::new(false), AtomicBool::new(false));
        runs.set(0);
        let r = run_until_done(
            &|_: Arc<Status>, unchanged| {
                runs.set(runs.get() + 1);
                assert!(unchanged);
                if runs.get() == 1 {
                    return Err("no address".into());
                }
                Ok(())
            },
            &Arc::new(Status::new()),
            &reload,
            &exit,
        );
        assert_eq!((r, runs.get()), (Ok(()), 2));

        // The settings change only once it waits: it runs again at once.
        let status = Arc::new(Status::new());
        let reload = Arc::new(AtomicBool::new(false));
        let exit = AtomicBool::new(false);
        runs.set(0);
        let started = Instant::now();
        let r = run_until_done(
            &|_: Arc<Status>, first| {
                runs.set(runs.get() + 1);
                if first {
                    let reload = reload.clone();
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(300));
                        reload.store(true, Ordering::Release);
                    });
                    return Err("no address".into());
                }
                Ok(())
            },
            &status,
            &reload,
            &exit,
        );
        assert_eq!((r, runs.get()), (Ok(()), 2));
        assert!(started.elapsed() < RUN_RETRY, "{:?}", started.elapsed());

        // Quit while it waits ends it with its error.
        let status = Arc::new(Status::new());
        let (reload, exit) = (AtomicBool::new(false), AtomicBool::new(false));
        runs.set(0);
        let r = run_until_done(
            &|s: Arc<Status>, _| {
                runs.set(runs.get() + 1);
                let s = s.clone();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(200));
                    s.request_quit();
                });
                Err("no address".into())
            },
            &status,
            &reload,
            &exit,
        );
        assert_eq!((r, runs.get()), (Err("no address".into()), 1));
        assert_eq!(status.snapshot().error, "no address");
    }

    #[test]
    fn quit_while_new_settings_are_applied_still_ends() {
        let status = Arc::new(Status::new());
        let (reload, exit) = (AtomicBool::new(false), AtomicBool::new(false));
        let runs = std::cell::Cell::new(0);
        // The settings change, and Quit is clicked before the run returns.
        let r = run_until_done(
            &|s: Arc<Status>, _| {
                runs.set(runs.get() + 1);
                reload.store(true, Ordering::Release);
                s.request_quit();
                exit.store(true, Ordering::Release);
                s.request_quit();
                Ok(())
            },
            &status,
            &reload,
            &exit,
        );
        assert_eq!((r, runs.get()), (Ok(()), 1));
        assert!(ending(&status, &reload, &exit));

        // Without Quit the run starts again with the new settings, the quit
        // request taken back; the process is not ending meanwhile.
        let status = Arc::new(Status::new());
        let (reload, exit) = (AtomicBool::new(false), AtomicBool::new(false));
        runs.set(0);
        let r = run_until_done(
            &|s: Arc<Status>, first| {
                runs.set(runs.get() + 1);
                if first {
                    reload.store(true, Ordering::Release);
                    s.request_quit();
                    assert!(!ending(&s, &reload, &exit));
                    return Ok(());
                }
                assert!(!s.quit_requested());
                // It fails and Quit is clicked: it ends with the error.
                s.request_quit();
                Err("second run".into())
            },
            &status,
            &reload,
            &exit,
        );
        assert_eq!((r, runs.get()), (Err("second run".into()), 2));
        // A quit request of its own (an update) ends it.
        status.request_quit();
        assert!(ending(&status, &reload, &exit));
    }

    #[test]
    fn no_arguments_open_the_settings_window() {
        assert_eq!(command(None), Command::Start);
        assert_eq!(command(Some("settings")), Command::Settings);
        assert_eq!(command(Some("--help")), Command::Help);
        assert_eq!(command(Some("-h")), Command::Help);
        assert_eq!(command(Some("--version")), Command::Version);
        assert_eq!(command(Some("install")), Command::Install);
        assert_eq!(command(Some("client")), Command::Client);
        assert_eq!(command(Some("access-check")), Command::AccessCheck);
        assert!(!USAGE.contains("access-check"));
        assert_eq!(command(Some("service")), Command::Service);
        assert_eq!(command(Some("agent")), Command::Agent);
        assert!(!USAGE.contains("floe agent"));
        assert_eq!(command(Some("macos-firewall")), Command::MacFirewall);
        assert!(!USAGE.contains("macos-firewall"));
        assert_eq!(command(Some("bogus")), Command::Unknown);
        assert_eq!(command(Some("")), Command::Unknown);
        assert!(USAGE.contains("with no arguments, run the server or client"));
    }

    #[test]
    fn options_are_checked() {
        let args: Vec<String> = ["--side", "right", "--secret", "x"]
            .map(String::from)
            .to_vec();
        let opts = options(&args, &["--side", "--secret"]).unwrap();
        assert_eq!(opts, [("--side", "right"), ("--secret", "x")]);
        assert!(options(&args, &["--side"]).is_err());
        let dangling: Vec<String> = vec!["--side".into()];
        assert!(options(&dangling, &["--side"]).is_err());
    }

    /// Not a test of its own: a client that fails the same way three times,
    /// run by the next one in a process of its own, for its log.
    #[test]
    #[ignore = "run by an_error_that_stays_the_same_is_logged_once"]
    fn fail_the_same_way_three_times() {
        let runs = std::cell::Cell::new(0);
        let r = run_until_done(
            &|_: Arc<Status>, _| {
                runs.set(runs.get() + 1);
                if runs.get() > 3 {
                    return Ok(());
                }
                Err("no monitor".into())
            },
            &Arc::new(Status::new()),
            &AtomicBool::new(false),
            &AtomicBool::new(false),
        );
        assert_eq!((r, runs.get()), (Ok(()), 4));
    }

    #[test]
    fn an_error_that_stays_the_same_is_logged_once() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("tests::fail_the_same_way_three_times")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{log}");
        let said = log.lines().filter(|l| l.contains("no monitor")).count();
        assert_eq!(said, 1, "{log}");
    }
}
