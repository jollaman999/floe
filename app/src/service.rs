//! The input helper of a Windows client: the input reaches the UAC
//! prompt, the lock screen and the logon screen too.
//!
//! Those are on secure desktops, which only SYSTEM opens, so the user's
//! client cannot inject there. The settings want it unless they say
//! `secure_desktop = off`. Turned on (the settings window, the first
//! `floe install client` while the settings want it, or
//! `floe install client --secure-desktop`), after one UAC prompt:
//!
//! - the program is copied to `%ProgramFiles%\Floe\floe.exe`, where users
//!   cannot change it, with its version beside it (`floe.version`), which
//!   users can read; the helper, as it starts, writes there the version it
//!   runs (`floe.running`), which the settings window compares with its
//!   own: the program put in place may not be the one that runs;
//! - `%ProgramData%\floe` is made anew, for SYSTEM and Administrators
//!   alone, and holds the helper's settings (`agent.conf`: the server, the
//!   pairing string with the server's key, the client's name, as the user's
//!   settings have them), its log (`agent.log`) and its key (`helper.key`),
//!   with which it proves to the server that it is the helper: a program of
//!   the user's that knows the pairing string cannot pass for it. The key
//!   stays when the folder is made anew, as the server knows the helper by
//!   it, and goes when the helper is taken away, which it tells the server;
//! - the service `Floe` (LocalSystem, started at boot) is registered and
//!   started. It keeps one `floe agent` running as SYSTEM in the session at
//!   the console, started again when it ends or the console session changes.
//!   It asks the helper to end, through an event only SYSTEM opens, before
//!   it ends the process: the helper lets go of the keys and buttons it
//!   holds down. While `%ProgramData%\floe` is missing or a user's, who
//!   could name another server there, it starts no helper and says it is
//!   paused: the user's client then does as without a helper, and the
//!   settings window says to install it again.
//!
//! The helper connects under the client's name only while another desktop
//! than the user's gets the input, or a window there of a process above the
//! user's integrity level (an elevated program, the "Windows Security"
//! credential prompt) is in front, which drops the user's client's input,
//! and after a sign-in until the user's client, which starts at login, is there;
//! the user's client lets go then, and the server hands the cursor from one
//! to the other (see the client's `turn`).
//! It injects input and nothing else: no clipboard, files or drags.
//!
//! On a Windows server (`role = server` in the helper's settings, from the
//! user's settings) the helper reads instead of injecting, and only on the
//! user's desktop: while a window above the user's integrity level is in
//! front, Windows keeps the mouse and keyboard from the user's server and
//! its `SetCursorPos` fails, so the cursor stops at a client's border. The
//! helper then puts the cursor where the server asks, and hands it the
//! input while the cursor is on a client, and the keys set to cross with
//! while it is not (see the server's `helper`). The
//! UAC prompt and the lock and logon screens are left alone: the server's
//! own mouse and keyboard reach them as they are.
//!
//! The elevated process (`floe service install|config|update|uninstall`) is
//! this program started through UAC. It reads the user's settings from the
//! file named on its command line, never the secret itself from there, and
//! tells how it went in its exit code only: it writes nothing where the
//! user may. `install` and `update` put in place the program UAC started,
//! which already runs as administrator, of whatever version. Its file is
//! read again for that, and a program of the user may have put another there
//! meanwhile: a released Floe takes only a file signed as the releases are
//! ([`crate::signer`]), looked at where only administrators can write. One
//! not released is not signed and takes the file as it is.

// Elsewhere only the parts its tests try are used.
#![cfg_attr(not(windows), allow(dead_code))]

use std::path::{Path, PathBuf};

use crate::config;

/// The helper's settings, in its folder.
const AGENT_CONF: &str = "agent.conf";
/// The log of the service and the helper, in its folder.
const AGENT_LOG: &str = "agent.log";
/// The helper's program version, beside its program.
const VERSION_FILE: &str = "floe.version";
/// Beside the helper's program: the version of the helper that runs, as
/// it wrote it when it started.
const RUNNING_FILE: &str = "floe.running";
/// The input helper's key in its folder, which only SYSTEM and Administrators
/// read: it proves to the server that it is the helper the service started,
/// not a program of the user's that knows the pairing secret
/// (`proto::HelperNote::Proof`). Kept when the helper is installed again or
/// updated: the server knows the helper of a client by it.
const HELPER_KEY: &str = "helper.key";
/// Put in the helper's folder before the helper is taken away: it then tells
/// the server to forget its key (`proto::HelperNote::Leaves`).
const FORGET_FILE: &str = "helper.forget";
/// More than a key is long (PKCS #8 of Ed25519 is 83 bytes): no more than
/// this is carried over from the folder that was there.
const HELPER_KEY_MOST: u64 = 1024;

/// The key in the helper's folder `dir` that was there, to be put in the one
/// made anew: `read` reads it, and is asked only when that folder was `ours`.
/// A user's folder could hold a key the user knows.
fn kept_key(ours: bool, read: impl FnOnce() -> std::io::Result<Vec<u8>>) -> Option<Vec<u8>> {
    if !ours {
        return None;
    }
    read()
        .ok()
        .filter(|key| !key.is_empty() && key.len() as u64 <= HELPER_KEY_MOST)
}
/// Beside the user's settings: a hash of the helper's settings as last
/// given, to tell when they are out of date.
const GIVEN_FILE: &str = "helper.sum";
/// Beside the user's settings: the UAC prompt to turn the helper on was
/// declined, and it was not turned on since.
const DECLINED_FILE: &str = "helper.declined";

/// Exit codes of the elevated `floe service`.
const OK: u32 = 0;
const FAILED: u32 = 1;
const USAGE: u32 = 2;
const NO_SETTINGS: u32 = 3;
const NO_SERVER_KEY: u32 = 4;
/// All was done but the firewall rules ([`udp_rules`]).
const NO_FIREWALL: u32 = 5;
/// The service is not registered.
const NOT_INSTALLED: u32 = 6;
/// The helper's folder cannot be used ([`data_dir`]).
const BAD_FOLDER: u32 = 7;
/// The program to put in place is not the released one ([`crate::signer`]).
const NOT_RELEASED: u32 = 8;
/// What starting it through UAC gives when the prompt was declined
/// (`ERROR_CANCELLED`).
const CANCELLED: u32 = 1223;

/// Why turning the helper on or off, giving it the settings or updating it
/// did not happen. The windows tell it in their own language; the command
/// line in English ([`std::fmt::Display`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    /// The administrator approval (UAC) was declined.
    Declined,
    /// The settings name no server or no pairing string yet.
    NoSettings,
    /// The server's key is not known yet.
    NoServerKey,
    /// All was done but the firewall rules: the helper runs, and Windows
    /// may drop the mouse's movements to it.
    NoFirewall,
    /// The helper to give settings to or to update is not installed.
    NotInstalled,
    /// The helper's folder is missing, could not be made, or was made by a
    /// user, who could read and change what is in it.
    BadFolder,
    /// This program's file is not as Floe's releases are signed: it was
    /// changed.
    NotReleased,
    /// The elevated process failed with this exit code: why is in
    /// [`log_path`], for administrators.
    Failed(u32),
    /// The input helper is for Windows only.
    #[cfg_attr(windows, allow(dead_code))]
    NotWindows,
    /// Where this program is could not be found: what the system said.
    NoProgram(String),
    /// Windows did not ask for administrator approval: what it said.
    CannotAsk(String),
    /// The elevated program did not start.
    NotStarted,
    /// No settings folder: `APPDATA` is not set.
    NoFolder,
}

impl Problem {
    /// The problem an exit code of the elevated `floe service` stands for;
    /// `None` for success.
    fn of_exit(code: u32) -> Option<Problem> {
        match code {
            OK => None,
            CANCELLED => Some(Problem::Declined),
            NO_SETTINGS => Some(Problem::NoSettings),
            NO_SERVER_KEY => Some(Problem::NoServerKey),
            NO_FIREWALL => Some(Problem::NoFirewall),
            NOT_INSTALLED => Some(Problem::NotInstalled),
            BAD_FOLDER => Some(Problem::BadFolder),
            NOT_RELEASED => Some(Problem::NotReleased),
            code => Some(Problem::Failed(code)),
        }
    }
}

/// Whether the elevated process did what it was asked, as `r` says: all
/// of it, or all but the firewall rules.
fn went(r: &Result<(), Problem>) -> bool {
    matches!(r, Ok(()) | Err(Problem::NoFirewall))
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Problem::Declined => f.write_str("the administrator approval (UAC) was declined"),
            Problem::NoSettings => {
                f.write_str("the settings name no server or no pairing string yet")
            }
            Problem::NoServerKey => f.write_str(
                "the server's key is not known yet: let this client connect to the server \
                 once, then try again",
            ),
            Problem::NoFirewall => f.write_str(
                "the input helper runs, but Windows Firewall was not told to let it take \
                 the mouse's movements (UDP), so the cursor may not move here: turn the \
                 helper off and on again to try once more",
            ),
            Problem::NotInstalled => f.write_str("the input helper is not installed"),
            Problem::BadFolder => write!(
                f,
                "{} is missing, in use, or was not made by an administrator, so the input \
                 helper does not use it: turn the helper off and on again to make it anew",
                data_dir().display()
            ),
            Problem::NotReleased => f.write_str(
                "Floe's program file is not the one released, so the input helper was not \
                 changed: download Floe again and install it",
            ),
            Problem::Failed(code) => write!(
                f,
                "it did not work (exit code {code}); an administrator can read why in {}",
                log_path().display()
            ),
            Problem::NotWindows => f.write_str("the input helper is for Windows"),
            Problem::NoProgram(e) => write!(f, "cannot find this program: {e}"),
            Problem::CannotAsk(e) => write!(f, "cannot ask for administrator approval: {e}"),
            Problem::NotStarted => f.write_str("the elevated program did not start"),
            Problem::NoFolder => f.write_str("no settings folder: set APPDATA"),
        }
    }
}

/// The log of the service and the helper.
pub fn log_path() -> PathBuf {
    data_dir().join(AGENT_LOG)
}

/// Why the helper's settings cannot be made, and the exit code for it.
#[derive(Debug, PartialEq, Eq)]
struct Refusal {
    code: u32,
    why: String,
}

/// The role the helper's settings are made for, from the user's settings
/// `cfg`: as `role` says, else a server where clients are placed and a
/// client where a server is named, as `floe install` reads them; `None`
/// when they say neither.
fn helper_role(cfg: &config::Config) -> Option<&'static str> {
    match cfg.role.as_deref() {
        Some("server") => Some("server"),
        Some(_) => Some("client"),
        None if cfg.side.is_some() || !cfg.clients.is_empty() => Some("server"),
        None if cfg.server.is_some() => Some("client"),
        None => None,
    }
}

/// The helper's settings for a server: the role alone.
const SERVER_AGENT_TEXT: &str = "# The settings of Floe's input helper, for the server of this\n\
     # computer's user. Written by `floe service`; only SYSTEM and\n\
     # Administrators may read this file.\n\
     role = server\n";

/// The helper's settings file, from the user's settings `cfg`: for a
/// server, the role alone; for a client, the same server and name, and the pairing string with the key of the server, as
/// the pairing string names it or as the client took it on first use
/// (noted in `known`). Without a key the helper would take another server
/// than the user's client does: refused until one is known.
fn agent_text_of(
    cfg: &config::Config,
    known: &Path,
    hostname: Option<String>,
) -> Result<String, Refusal> {
    if helper_role(cfg) == Some("server") {
        return Ok(SERVER_AGENT_TEXT.to_string());
    }
    let no_settings = |what: &str| Refusal {
        code: NO_SETTINGS,
        why: format!("the settings have no {what}"),
    };
    let server = cfg.server.as_deref().ok_or_else(|| no_settings("server"))?;
    let pairing = cfg
        .secret
        .as_deref()
        .ok_or_else(|| no_settings("pairing string"))?;
    let (secret, key) = config::split_pairing(pairing);
    let key = key.map_err(|e| Refusal {
        code: NO_SETTINGS,
        why: e,
    })?;
    let pinned = match key {
        Some(_) => pairing.to_string(),
        None => {
            let known = proto::Trust::FirstUse(known.to_path_buf())
                .expected(secret)
                .map_err(|e| Refusal {
                    code: FAILED,
                    why: format!("{}: {e}", known.display()),
                })?
                .ok_or_else(|| Refusal {
                    code: NO_SERVER_KEY,
                    why: "the server's key is not known yet".into(),
                })?;
            config::with_key(pairing, &known)
        }
    };
    let name = cfg
        .name
        .clone()
        .or(hostname)
        .unwrap_or_else(|| "floe-client".into());
    Ok(format!(
        "# The settings of Floe's input helper, as the client of this\n\
         # computer's user has them. Written by `floe service`; only SYSTEM and\n\
         # Administrators may read this file.\n\
         server = {server}\n\
         secret = {pinned}\n\
         name = {name}\n"
    ))
}

/// The helper's settings from the user's settings file `user_conf`.
fn agent_text(user_conf: &Path) -> Result<String, Refusal> {
    let cfg = config::load(user_conf).map_err(|e| Refusal {
        code: NO_SETTINGS,
        why: format!("{}: {e}", user_conf.display()),
    })?;
    agent_text_of(
        &cfg,
        &user_conf.with_file_name(config::KNOWN_FILE),
        config::hostname(),
    )
}

/// Why the helper's settings cannot be made now, as the elevated process
/// would say.
#[cfg_attr(not(windows), allow(dead_code))]
fn refused(r: Refusal) -> Problem {
    Problem::of_exit(r.code).unwrap_or(Problem::Failed(FAILED))
}

/// Turns the helper on for the user's settings `conf` with `elevate` (the
/// UAC prompt), calling `asking` right before it. When the helper's
/// settings cannot be made from them, why, without a prompt for nothing
/// and without `asking`.
#[cfg_attr(not(windows), allow(dead_code))]
fn on_asking(
    conf: &Path,
    asking: impl FnOnce(),
    elevate: impl FnOnce() -> Result<(), Problem>,
) -> Result<(), Problem> {
    agent_text(conf).map_err(refused)?;
    asking();
    elevate()
}

/// The SHA-256 of the helper's settings, noted beside the user's settings
/// once given.
fn sum(text: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, text.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `a` as one argument on a Windows command line: in quotes when it has
/// spaces or quotes, backslashes before a quote doubled, as
/// `CommandLineToArgvW` reads it back.
pub(crate) fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains([' ', '\t', '\n', '"']) {
        return a.to_string();
    }
    let mut out = String::from('"');
    let mut slashes = 0;
    for c in a.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        let n = if c == '"' { slashes * 2 + 1 } else { slashes };
        out.extend(std::iter::repeat_n('\\', n));
        out.push(c);
        slashes = 0;
    }
    out.extend(std::iter::repeat_n('\\', slashes * 2));
    out.push('"');
    out
}

/// The Windows Firewall rule that lets the helper's program take UDP. A
/// service gets no prompt to allow it, so without the rule Windows drops
/// what comes to it over UDP, the mouse's movements, without a word.
const HELPER_UDP_RULE: &str = "Floe input helper (UDP)";
/// The rule that lets the user's Floe take UDP, made with the helper's:
/// the one Windows made when it asked, as the user's Floe first ran, may
/// be for some network types alone, or a block.
pub(crate) const FLOE_UDP_RULE: &str = "Floe (UDP)";

/// `s` as a PowerShell string in single quotes, where only a quote is
/// read, written twice. PowerShell takes the curly ones for it as well.
pub(crate) fn ps_quoted(s: &str) -> String {
    let mut quoted = String::from("'");
    for c in s.chars() {
        quoted.push(c);
        if matches!(c, '\'' | '\u{2018}'..='\u{201b}') {
            quoted.push(c);
        }
    }
    quoted.push('\'');
    quoted
}

/// The PowerShell that takes away the firewall rules named `names`, where
/// there are such.
pub(crate) fn udp_rules_gone(names: &[&str]) -> String {
    let names: Vec<String> = names.iter().map(|n| ps_quoted(n)).collect();
    format!(
        "Remove-NetFirewallRule -DisplayName {} -ErrorAction SilentlyContinue",
        names.join(",")
    )
}

/// The PowerShell that lets each `(rule name, program)` of `rules` take UDP
/// on any port, on every network type, as a client's UDP port is any free
/// one: rules of those names made anew, failing when one is not made.
fn udp_rules(rules: &[(&str, &Path)]) -> String {
    let names: Vec<&str> = rules.iter().map(|(name, _)| *name).collect();
    let mut script = udp_rules_gone(&names);
    for (name, program) in rules {
        script.push_str(&format!(
            "; New-NetFirewallRule -DisplayName {} -Direction Inbound -Program {} \
             -Protocol UDP -Profile Any -Action Allow -ErrorAction Stop | Out-Null",
            ps_quoted(name),
            ps_quoted(&program.display().to_string())
        ));
    }
    script
}

/// The PowerShell that takes away the firewall rules named `names` and
/// fails only when one is left: PowerShell ends 1 after taking away rules
/// of which one is not there, as on a server that never had them, even
/// with its errors silenced.
fn udp_rules_gone_checked(names: &[&str]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| ps_quoted(n)).collect();
    format!(
        "{}; if (Get-NetFirewallRule -DisplayName {} -ErrorAction SilentlyContinue) \
         {{ exit 1 }} else {{ exit 0 }}",
        udp_rules_gone(names),
        quoted.join(",")
    )
}

/// The firewall rules for the helper at `helper` and the user's Floe at
/// `floe`, if named: a client's helper takes the mouse's movements over
/// UDP, so both are let in; a server's takes nothing from the network, and
/// its Floe has the server's own rules: the two go, done when none is left.
fn helper_udp_rules(server: bool, helper: &Path, floe: Option<&Path>) -> String {
    if server {
        return udp_rules_gone_checked(&[HELPER_UDP_RULE, FLOE_UDP_RULE]);
    }
    let mut rules = vec![(HELPER_UDP_RULE, helper)];
    if let Some(floe) = floe {
        rules.push((FLOE_UDP_RULE, floe));
    }
    udp_rules(&rules)
}

/// The firewall rules `floe service uninstall` takes away: the helper's,
/// and with `floe_too`, as Floe goes, the user's Floe's and the server's
/// too, so that uninstalling asks for one UAC approval, not two.
fn uninstall_rules(floe_too: bool) -> Vec<&'static str> {
    let mut rules = vec![HELPER_UDP_RULE];
    if floe_too {
        rules.push(FLOE_UDP_RULE);
        rules.extend(crate::install::SERVER_RULES);
    }
    rules
}

/// The program the elevated `floe service` runs, the one it puts in place
/// of the helper: this one, at `me`, but the installed one, at `installed`,
/// when this is older than it (`compared`): a settings window of an older
/// Floe started by hand would put the helper back to that version.
fn helper_program(
    compared: crate::install::Compared,
    me: PathBuf,
    installed: Option<PathBuf>,
) -> PathBuf {
    match installed {
        Some(p) if compared == crate::install::Compared::Older => p,
        _ => me,
    }
}

/// The version the helper is to run, as [`helper_program`] has it: this
/// program's, but the installed one's, `installed`, when this is older.
fn helper_version(compared: crate::install::Compared, installed: Option<String>) -> String {
    match installed {
        Some(v) if compared == crate::install::Compared::Older => v.trim().to_string(),
        _ => OWN_VERSION.to_string(),
    }
}

/// The arguments of the elevated `floe service` without the last
/// `--program PATH`, and that path: the user's Floe, for its firewall
/// rule.
fn split_program<'a>(args: &'a [&'a str]) -> (&'a [&'a str], Option<&'a str>) {
    match args {
        [rest @ .., "--program", program] => (rest, Some(program)),
        _ => (args, None),
    }
}

/// The security the helper's folder is made with, as Windows writes it:
/// owned by Administrators, nothing inherited (`P`), and all access for
/// SYSTEM and Administrators alone, to it and what is made in it.
const DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// The exit code of an elevated process that cannot use the helper as it
/// is: the service is not `registered`, or its folder is not `ours`. Said
/// before anything is written in that folder, the log included.
fn unusable(registered: bool, ours: impl FnOnce() -> bool) -> Option<u32> {
    if !registered {
        Some(NOT_INSTALLED)
    } else if !ours() {
        Some(BAD_FOLDER)
    } else {
        None
    }
}

/// The folder `id` as Windows has it, not as the environment says, which
/// the user can change for the elevated process too.
#[cfg(windows)]
fn known_folder(id: &windows::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: the path is read before it is freed, once, as the call asks.
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let dir = PathBuf::from(std::ffi::OsString::from_wide(path.as_wide()));
        CoTaskMemFree(Some(path.as_ptr().cast()));
        Some(dir)
    }
}

/// The folder of the helper's settings and log.
pub(crate) fn data_dir() -> PathBuf {
    #[cfg(windows)]
    let dir = known_folder(&windows::Win32::UI::Shell::FOLDERID_ProgramData);
    #[cfg(not(windows))]
    let dir = None;
    dir.unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join("floe")
}

/// The folder of the helper's program.
fn program_dir() -> PathBuf {
    #[cfg(windows)]
    let dir = known_folder(&windows::Win32::UI::Shell::FOLDERID_ProgramFiles);
    #[cfg(not(windows))]
    let dir = None;
    dir.unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("Floe")
}

/// This program's version as the helper's version file has it.
const OWN_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("FLOE_COMMIT"), ")");

/// Whether the version file's `text` names another program than this one:
/// another version, or another build of this version (its commit).
fn other_version(text: &str) -> bool {
    other_version_than(text, OWN_VERSION)
}

/// Whether the version file's `text` names another program than the one
/// of version `want`.
fn other_version_than(text: &str, want: &str) -> bool {
    text.trim() != want.trim()
}

/// The version the helper runs, as it wrote it in its program's folder
/// `dir` when it started; `None` when no helper of the program in place
/// did: none started since it was put there, or one from before Floe
/// wrote it. A Floe from before puts its program and version file in
/// place, and starts its service, without forgetting what the helper
/// wrote: what the helper wrote is taken only while the version file,
/// written then too, says the same.
fn running_version(dir: &Path) -> Option<String> {
    let read = |name: &str| {
        let text = std::fs::read_to_string(dir.join(name)).ok()?;
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_string())
    };
    read(RUNNING_FILE).filter(|r| read(VERSION_FILE).as_ref() == Some(r))
}

/// In the helper's program folder, which users read, while the server the
/// helper connects to knows another input helper's key for this client, and
/// so does not take this one (`proto::HelperNote::Proven`): the settings
/// window says so. It says nothing of the key.
const OTHER_KEY_FILE: &str = "floe.otherkey";

/// Notes in the helper's program folder `dir` whether the server knows
/// another input helper than this one (`other`).
fn note_other_key(dir: &Path, other: bool) -> std::io::Result<()> {
    let at = dir.join(OTHER_KEY_FILE);
    if other {
        return std::fs::write(at, b"");
    }
    match std::fs::remove_file(at) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Whether the helper noted so in `dir` ([`note_other_key`]).
fn other_key(dir: &Path) -> bool {
    dir.join(OTHER_KEY_FILE).exists()
}

/// Notes in the helper's program folder `dir` that a helper of this
/// program runs.
fn note_running(dir: &Path) -> std::io::Result<()> {
    std::fs::write(dir.join(RUNNING_FILE), OWN_VERSION)
}

/// Forgets in the helper's program folder `dir` which helper runs, as its
/// program is replaced.
fn forget_running(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(RUNNING_FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// What is found of a helper that is on: its service `running`, the
/// version the helper runs ([`running_version`]), and whether the user's
/// settings changed since it was given them (`stale`). A version not told
/// is another one than `want`, the one the helper is to run
/// ([`helper_version`]).
fn on_state(running: bool, version: Option<String>, stale: bool, want: &str) -> State {
    let other_version = version
        .as_deref()
        .is_none_or(|v| other_version_than(v, want));
    State {
        on: true,
        running,
        declined: false,
        version,
        other_version,
        stale,
        bad_folder: false,
        other_key: false,
    }
}

/// Most `agent.log` grows to: past it, the processes writing to it stop,
/// until the service starts again and keeps it as `agent.log.old`.
const LOG_MAX: u64 = 20 * 1024 * 1024;
/// How often a process writing to `agent.log` looks at its size.
const LOG_LOOK: std::time::Duration = std::time::Duration::from_secs(5);

/// Looks at the size of the log at `log` every `every`, on a thread of
/// its own, and calls `full` once it is past `max`.
fn bound_log(
    log: PathBuf,
    max: u64,
    every: std::time::Duration,
    full: impl FnOnce() + Send + 'static,
) {
    let _ = std::thread::Builder::new()
        .name("log-bound".into())
        .spawn(move || {
            while !std::fs::metadata(&log).is_ok_and(|m| m.len() > max) {
                std::thread::sleep(every);
            }
            full();
        });
}

/// Whether the helper's `log`, past its first `from` bytes, says the helper
/// started as this program. A log shorter than `from` was started anew
/// (kept as `agent.log.old`), and is read from its start.
fn agent_started_in(log: &[u8], from: u64) -> bool {
    let from = usize::try_from(from)
        .ok()
        .filter(|&f| f <= log.len())
        .unwrap_or(0);
    let said = format!("floe agent: Floe {OWN_VERSION}");
    String::from_utf8_lossy(&log[from..])
        .lines()
        .any(|l| l.trim_end() == said)
}

/// When the service starts the next helper after one that ended.
#[cfg(any(windows, test))]
struct Starts {
    delay: std::time::Duration,
    /// When it started one without a wait, within the last [`RAN_LONG`].
    at_once: Vec<std::time::Instant>,
}

/// The longest wait between starts of a helper that keeps ending.
#[cfg(any(windows, test))]
const START_DELAY_MAX: std::time::Duration = std::time::Duration::from_secs(60);
/// A helper that ran this long before it ended is started again soon.
#[cfg(any(windows, test))]
const RAN_LONG: std::time::Duration = std::time::Duration::from_secs(30);
/// How many are started without a wait within [`RAN_LONG`].
#[cfg(any(windows, test))]
const AT_ONCE_MAX: usize = 5;

#[cfg(any(windows, test))]
impl Starts {
    fn new() -> Starts {
        Starts {
            delay: std::time::Duration::from_secs(1),
            at_once: Vec::new(),
        }
    }

    /// How long to wait after the helper that ran for `ran` ended at `now`,
    /// or could not be started. One that held something down left it so,
    /// and only the next one lets go of it, or puts in what is typed where
    /// the user's Floe cannot: with the input there (`used`) that one is not
    /// waited for, unless too many ended that way.
    fn after(
        &mut self,
        ran: std::time::Duration,
        used: bool,
        now: std::time::Instant,
    ) -> std::time::Duration {
        self.delay = if ran >= RAN_LONG {
            std::time::Duration::from_secs(1)
        } else {
            (self.delay * 2).min(START_DELAY_MAX)
        };
        if !used {
            return self.delay;
        }
        self.at_once
            .retain(|at| now.saturating_duration_since(*at) < RAN_LONG);
        if self.at_once.len() < AT_ONCE_MAX {
            self.at_once.push(now);
            return std::time::Duration::ZERO;
        }
        self.delay.min(RAN_LONG)
    }
}

/// Whether the version file's `text` names a program this one is to take
/// the place of: another build of this version or an older version, as a
/// window gives way to a newer program (`settings_ui`).
fn behind(text: &str) -> bool {
    let version = |t: &str| crate::update::version_key(t.split_whitespace().next().unwrap_or(""));
    other_version(text) && version(text) <= version(OWN_VERSION)
}

/// Whether the helper can be had here (Windows).
pub fn available() -> bool {
    cfg!(windows)
}

/// What the settings and info windows show of the helper.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    /// The service is registered.
    pub on: bool,
    /// The service runs (or is starting).
    pub running: bool,
    /// Not registered: the UAC prompt to turn it on was declined last.
    pub declined: bool,
    /// The version the helper runs, as it said when it started.
    pub version: Option<String>,
    /// That is another version than this program's.
    pub other_version: bool,
    /// The user's settings changed since the helper was given them.
    pub stale: bool,
    /// The service starts no helper: its folder is missing or a user's.
    pub bad_folder: bool,
    /// The server knows another input helper's key for this client, and does
    /// not take this one until it was made to forget that.
    pub other_key: bool,
}

/// Whether the settings `cfg` want the helper: on unless they say
/// `secure_desktop = off`.
pub fn wanted_in(cfg: &config::Config) -> bool {
    cfg.secure_desktop.unwrap_or(true)
}

/// Whether the user's settings want the helper; on when they cannot be
/// read.
pub fn wanted() -> bool {
    config::path()
        .and_then(|p| config::load(&p).ok())
        .is_none_or(|c| wanted_in(&c))
}

/// Why the helper does not do what the settings ask, for the line under
/// its checkbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gap {
    /// Wanted, and never turned on: it needs administrator approval.
    NotInstalled,
    /// Wanted, and the UAC prompt to turn it on was declined.
    Declined,
    /// Turned on, but its service waits for a folder of its own: installing
    /// it again makes one.
    BadFolder,
    /// Turned on, but its service does not run.
    Stopped,
    /// Turned on and running, but the server knows another helper of this
    /// client by its key: mended there, in the server's settings.
    OtherKey,
    /// Turned on, with another version or build than this program.
    OtherVersion,
    /// Not wanted, but still turned on.
    StillOn,
}

/// The [`Gap`] between the settings wanting the helper (`wanted`) and the
/// helper as `s` finds it; `None` when it is as they ask.
pub fn gap(wanted: bool, s: &State) -> Option<Gap> {
    match (wanted, s.on) {
        (true, false) if s.declined => Some(Gap::Declined),
        (true, false) => Some(Gap::NotInstalled),
        (true, true) if s.bad_folder => Some(Gap::BadFolder),
        (true, true) if !s.running => Some(Gap::Stopped),
        (true, true) if s.other_key => Some(Gap::OtherKey),
        (true, true) if s.other_version => Some(Gap::OtherVersion),
        (true, true) => None,
        (false, on) => on.then_some(Gap::StillOn),
    }
}

/// Whether the helper, as `s` finds it, is on and runs another build of
/// this version or an older version than this program ([`behind`]).
pub fn behind_in(s: &State) -> bool {
    s.on && s.version.as_deref().is_none_or(behind)
}

/// Whether the helper is on and behind this program ([`behind_in`]), or a
/// build of the same version whose commit neither knows: then the programs
/// themselves are compared, as the helper takes no input from another one.
pub fn behind_this() -> bool {
    let s = state();
    behind_in(&s) || s.on && says_same_unknown(OWN_VERSION, s.version.as_deref()) && differs()
}

/// Whether the version `other` is `own`, and does not say which commit.
fn says_same_unknown(own: &str, other: Option<&str>) -> bool {
    own.ends_with("(unknown)") && other.is_some_and(|v| !other_version_than(v, own))
}

/// Whether the helper's program is another one than this.
#[cfg(windows)]
fn differs() -> bool {
    let helper = program_dir().join("floe.exe");
    proto::exe::current_exe()
        .and_then(|me| server::helper::same_program(&me, &helper))
        .is_ok_and(|same| !same)
}

#[cfg(not(windows))]
fn differs() -> bool {
    false
}

/// Whether the helper, as `s` finds it, is as the settings ask (`wanted`)
/// but has them from before they changed.
pub fn has_old_settings(wanted: bool, s: &State) -> bool {
    s.on && s.stale && gap(wanted, s).is_none()
}

/// Gives the helper the user's settings of now (UAC) when it has older
/// ones; `None` when there is nothing to give.
pub fn give_changed() -> Option<Result<(), Problem>> {
    has_old_settings(wanted(), &state()).then(give_settings)
}

/// Puts this program in place of the helper's, and gives it the user's
/// settings of now too when it has older ones: one approval for both.
pub fn update_and_give() -> Result<(), Problem> {
    if state().stale { turn_on() } else { update() }
}

/// Whether installing a client for the first time asks to turn the helper
/// on too: the settings want it, and it is neither on nor declined before.
/// Installed already, it is not asked: a user of a Floe from before the
/// helper was on by default turns it on in the settings window.
pub fn ask_on_first_install(first: bool, wanted: bool, s: &State) -> bool {
    first && wanted && !s.on && !s.declined
}

#[cfg(not(windows))]
pub fn state() -> State {
    State::default()
}

#[cfg(not(windows))]
pub fn turn_on() -> Result<(), Problem> {
    Err(Problem::NotWindows)
}

#[cfg(not(windows))]
pub fn turn_on_after(_wait: std::time::Duration, _asking: impl FnOnce()) -> Result<(), Problem> {
    turn_on()
}

#[cfg(not(windows))]
pub fn turn_off() -> Result<(), Problem> {
    Ok(())
}

#[cfg(not(windows))]
pub fn give_settings() -> Result<(), Problem> {
    Ok(())
}

#[cfg(not(windows))]
pub fn update() -> Result<(), Problem> {
    turn_on()
}

#[cfg(not(windows))]
pub fn command(_args: &[String]) -> std::process::ExitCode {
    eprintln!("floe: the input helper is for Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(not(windows))]
pub fn agent() -> std::process::ExitCode {
    eprintln!("floe: the input helper is for Windows");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
pub use win::{
    agent, command, give_settings, state, turn_off, turn_off_with_floe, turn_on, turn_on_after,
    update,
};

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicPtr, Ordering};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_CALL_NOT_IMPLEMENTED, GENERIC_ALL, GetLastError,
        HANDLE, INVALID_HANDLE_VALUE, LocalFree, NO_ERROR, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
        SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACL, ACL_REVISION, AddAccessAllowedAce, CreateWellKnownSid, DuplicateTokenEx,
        InitializeAcl, InitializeSecurityDescriptor, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
        SECURITY_ATTRIBUTES, SECURITY_DESCRIPTOR, SecurityImpersonation, SetSecurityDescriptorDacl,
        SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ALL_ACCESS,
        TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary, TokenSessionId,
        WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        READ_CONTROL,
    };
    use windows_sys::Win32::System::Console::{STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS,
        MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
    };
    use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    use windows_sys::Win32::System::Services::{
        ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
        CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
        RegisterServiceCtrlHandlerExW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE,
        SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SERVICE_ACCEPT_SESSIONCHANGE,
        SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
        SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
        SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE,
        SERVICE_PAUSED, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
        SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING, SERVICE_STOPPED,
        SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
        StartServiceCtrlDispatcherW, StartServiceW,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CreateEventW, CreateProcessAsUserW, GetCurrentProcess,
        GetExitCodeProcess, INFINITE, OpenEventW, OpenProcessToken, PROCESS_INFORMATION,
        STARTUPINFOW, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, TerminateProcess,
        WaitForMultipleObjects, WaitForSingleObject,
    };

    use super::*;

    const SERVICE: &str = client::windesk::SERVICE;
    /// The service's name as Windows shows it.
    const SHOWN_NAME: &str = "Floe input helper";
    /// How often the service looks at the console session and the helper,
    /// besides when told of a session change.
    const LOOK_EVERY: Duration = Duration::from_secs(1);
    /// How long the service is given to stop.
    const STOP_WAIT: Duration = Duration::from_secs(15);
    /// How long the helper is given to end once asked, before its process is
    /// ended; well below [`STOP_WAIT`].
    const LET_GO_WAIT: Duration = Duration::from_secs(1);
    /// See [`let_go_of_held`].
    const LET_GO: &str = "let-go";
    /// The longest the elevated process is waited for.
    const ELEVATED_WAIT: Duration = Duration::from_secs(300);
    /// How long the helper is given to start as the program put in place.
    const AGENT_WAIT: Duration = Duration::from_secs(20);
    /// A log past this size is kept as `agent.log.old` when the service
    /// starts: below [`LOG_MAX`], so that a helper started then says so.
    const LOG_LIMIT: u64 = 10 * 1024 * 1024;

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        s.as_ref().encode_wide().chain(Some(0)).collect()
    }

    // ---- What the user's windows ask (no elevation) ----

    /// A service handle, closed when dropped.
    struct Sc(SC_HANDLE);

    impl Drop for Sc {
        fn drop(&mut self) {
            // SAFETY: opened by OpenSCManagerW, OpenServiceW or CreateServiceW.
            unsafe { CloseServiceHandle(self.0) };
        }
    }

    fn manager(access: u32) -> io::Result<Sc> {
        // SAFETY: a plain call.
        let h = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Sc(h))
    }

    fn open_service(scm: &Sc, access: u32) -> io::Result<Sc> {
        let name = wide(SERVICE);
        // SAFETY: the name lives through the call.
        let h = unsafe { OpenServiceW(scm.0, name.as_ptr(), access) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Sc(h))
    }

    fn query(svc: &Sc) -> io::Result<SERVICE_STATUS> {
        // SAFETY: the status is written into a local.
        unsafe {
            let mut st: SERVICE_STATUS = std::mem::zeroed();
            if QueryServiceStatus(svc.0, &mut st) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(st)
        }
    }

    /// Whether the service is registered.
    fn registered() -> bool {
        manager(SC_MANAGER_CONNECT)
            .and_then(|m| open_service(&m, SERVICE_QUERY_STATUS))
            .is_ok()
    }

    pub fn state() -> State {
        let on = registered();
        if !on {
            let declined =
                crate::config::path().is_some_and(|p| p.with_file_name(DECLINED_FILE).exists());
            return State {
                declined,
                ..State::default()
            };
        }
        let service = manager(SC_MANAGER_CONNECT)
            .and_then(|m| open_service(&m, SERVICE_QUERY_STATUS))
            .and_then(|svc| query(&svc))
            .map(|st| st.dwCurrentState);
        let running = matches!(service, Ok(SERVICE_RUNNING | SERVICE_START_PENDING));
        let stale = crate::config::path()
            .and_then(|p| {
                let text = agent_text(&p).ok()?;
                let given = fs::read_to_string(p.with_file_name(GIVEN_FILE)).ok();
                Some(given.as_deref().map(str::trim) != Some(sum(&text).as_str()))
            })
            .unwrap_or(false);
        let want = helper_version(
            crate::install::compared(),
            crate::install::installed_version(),
        );
        State {
            bad_folder: matches!(service, Ok(SERVICE_PAUSED)),
            other_key: other_key(&program_dir()),
            ..on_state(running, running_version(&program_dir()), stale, &want)
        }
    }

    /// Runs this program as `floe service ARGS` through UAC and waits for it.
    fn elevated(args: &[&str]) -> Result<(), Problem> {
        use windows::Win32::UI::Shell::{
            SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
        };
        use windows::core::PCWSTR;
        let me = proto::exe::current_exe().map_err(|e| Problem::NoProgram(e.to_string()))?;
        let installed = crate::install::user_program().filter(|p| p.exists());
        let exe = helper_program(crate::install::compared(), me, installed);
        let params = std::iter::once("service")
            .chain(args.iter().copied())
            .map(quote_arg)
            .collect::<Vec<_>>()
            .join(" ");
        let (verb, file, params) = (wide("runas"), wide(&exe), wide(&params));
        let mut info = SHELLEXECUTEINFOW {
            cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
            lpVerb: PCWSTR(verb.as_ptr()),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: 0,
            ..Default::default()
        };
        // SAFETY: the strings live through the call.
        if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
            // HRESULT_FROM_WIN32(ERROR_CANCELLED): the prompt was declined.
            if e.code().0 as u32 == 0x8007_0000 | CANCELLED {
                return Err(Problem::Declined);
            }
            return Err(Problem::CannotAsk(e.to_string()));
        }
        let process = info.hProcess.0;
        if process.is_null() {
            return Err(Problem::NotStarted);
        }
        // SAFETY: the process handle is ours to wait on and close.
        let code = unsafe {
            let waited = WaitForSingleObject(process, ELEVATED_WAIT.as_millis() as u32);
            let mut code = FAILED;
            if waited != WAIT_OBJECT_0 || GetExitCodeProcess(process, &mut code) == 0 {
                code = FAILED;
            }
            CloseHandle(process);
            code
        };
        match Problem::of_exit(code) {
            None => Ok(()),
            Some(p) => Err(p),
        }
    }

    /// [`elevated`] with `args` and, last, the user's Floe, for its
    /// firewall rule.
    fn elevated_naming_floe(args: &[&str]) -> Result<(), Problem> {
        let floe = crate::install::user_program().map(|p| p.display().to_string());
        let mut all = args.to_vec();
        if let Some(floe) = &floe {
            all.extend(["--program", floe]);
        }
        elevated(&all)
    }

    /// Notes that the helper has the settings of now.
    fn note_given(conf: &Path) {
        if let Ok(text) = agent_text(conf) {
            let _ = fs::write(conf.with_file_name(GIVEN_FILE), sum(&text));
        }
    }

    fn user_conf() -> Result<PathBuf, Problem> {
        crate::config::path().ok_or(Problem::NoFolder)
    }

    /// Turns the helper on, or installs it again: asks for administrator
    /// approval once. A prompt declined while the helper is off is noted
    /// beside the settings, for the settings window to tell.
    pub fn turn_on() -> Result<(), Problem> {
        turn_on_asking(|| {})
    }

    /// [`turn_on`], calling `asking` right before the UAC prompt; not when
    /// it is refused here already ([`on_asking`]).
    fn turn_on_asking(asking: impl FnOnce()) -> Result<(), Problem> {
        let conf = user_conf()?;
        let from = conf.display().to_string();
        let declined = conf.with_file_name(DECLINED_FILE);
        let r = on_asking(&conf, asking, || {
            elevated_naming_floe(&["install", "--from", &from])
        });
        match r {
            Err(Problem::Declined) if !registered() => {
                let _ = fs::write(&declined, b"");
                return Err(Problem::Declined);
            }
            ref r if !went(r) => return r.clone(),
            _ => {}
        }
        let _ = fs::remove_file(&declined);
        note_given(&conf);
        r
    }

    /// [`turn_on`] once the helper's settings can be made, waiting up to
    /// `wait` for that (the server's key taken by a client just started),
    /// calling `asking` right before the UAC prompt, if there is one.
    pub fn turn_on_after(wait: Duration, asking: impl FnOnce()) -> Result<(), Problem> {
        let conf = user_conf()?;
        let until = Instant::now() + wait;
        while agent_text(&conf).is_err_and(|r| r.code == NO_SERVER_KEY) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(500));
        }
        turn_on_asking(asking)
    }

    /// Turns the helper off: the service, its program, its folder and its
    /// firewall rule go.
    pub fn turn_off() -> Result<(), Problem> {
        take_away(&["uninstall"])
    }

    /// [`turn_off`] as Floe goes: the firewall rule of the user's Floe made
    /// with the helper's goes too.
    pub fn turn_off_with_floe() -> Result<(), Problem> {
        take_away(&["uninstall", "--floe-too"])
    }

    fn take_away(args: &[&str]) -> Result<(), Problem> {
        let conf = user_conf().ok();
        if let Some(conf) = &conf {
            let _ = fs::remove_file(conf.with_file_name(DECLINED_FILE));
        }
        if !registered() {
            return Ok(());
        }
        elevated(args)?;
        if let Some(conf) = &conf {
            let _ = fs::remove_file(conf.with_file_name(GIVEN_FILE));
        }
        Ok(())
    }

    /// Gives the helper the user's settings of now.
    pub fn give_settings() -> Result<(), Problem> {
        let conf = user_conf()?;
        agent_text(&conf).map_err(refused)?;
        let from = conf.display().to_string();
        let r = elevated_naming_floe(&["config", "--from", &from]);
        if went(&r) {
            note_given(&conf);
        }
        r
    }

    /// Puts this program in place of the helper's, as installing it again
    /// does, but leaves its settings and log as they are.
    pub fn update() -> Result<(), Problem> {
        elevated_naming_floe(&["update"])
    }

    // ---- The elevated process ----

    /// `floe service [install --from FILE | config --from FILE | update]
    /// [--program FLOE]`, `floe service uninstall [--floe-too]`; with no
    /// arguments, the service itself, as the service manager starts it.
    /// FLOE is the user's Floe, let take UDP with the helper.
    pub fn command(args: &[String]) -> ExitCode {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (args, floe) = split_program(&args);
        let code = match *args {
            [] => return run_service(),
            ["install", "--from", from] => install(Path::new(from)),
            ["config", "--from", from] => give(Path::new(from)),
            ["update"] => replace_program(),
            ["uninstall"] | ["uninstall", "--floe-too"] => uninstall(),
            _ => USAGE,
        };
        let code = match *args {
            _ if code != OK => code,
            ["install", ..] | ["config", ..] | ["update"] => allow_udp(floe.map(Path::new)),
            ["uninstall"] => forget_udp(&uninstall_rules(false)),
            ["uninstall", _] => forget_udp(&uninstall_rules(true)),
            _ => code,
        };
        ExitCode::from(code as u8)
    }

    /// Lets the helper, and the user's Floe at `floe`, take UDP through
    /// Windows Firewall, or not on a server ([`helper_udp_rules`]). Not
    /// done, all else stays as it was done.
    fn allow_udp(floe: Option<&Path>) -> u32 {
        let server = crate::config::load(&data_dir().join(AGENT_CONF))
            .is_ok_and(|c| c.role.as_deref() == Some("server"));
        let script = helper_udp_rules(server, &program_dir().join("floe.exe"), floe);
        match crate::install::powershell(&script, false) {
            Ok(true) => {
                if !server {
                    log(format!(
                        "Windows Firewall lets {HELPER_UDP_RULE:?} take UDP"
                    ));
                }
                OK
            }
            r => {
                log(format!(
                    "the firewall rules for UDP were not made ({}): Windows may drop the \
                     mouse's movements to the helper",
                    r.map_or_else(|e| e.to_string(), |_| "PowerShell failed".into())
                ));
                NO_FIREWALL
            }
        }
    }

    /// Takes the firewall rules `names` away. Not logged: the log went
    /// with the helper's folder.
    fn forget_udp(names: &[&str]) -> u32 {
        let _ = crate::install::powershell(&udp_rules_gone(names), false);
        OK
    }

    /// Opens the log in the helper's folder `dir`, kept in bounds when
    /// `turn`; `None` when it cannot be, or the folder is not [`ours`]: a
    /// user's could have a link there to a file only SYSTEM may write.
    fn open_log(dir: &Path, turn: bool) -> Option<fs::File> {
        ours(dir).inspect_err(|e| log(e)).ok()?;
        let log = dir.join(AGENT_LOG);
        if turn && fs::metadata(&log).is_ok_and(|m| m.len() > LOG_LIMIT) {
            let _ = fs::rename(&log, log.with_extension("log.old"));
        }
        fs::File::options()
            .create(true)
            .append(true)
            .open(&log)
            .ok()
    }

    /// Sends the output to the helper's log ([`open_log`]). Without it the
    /// service and the helper run all the same. Whether it was opened.
    fn log_to_file(turn: bool) -> bool {
        let dir = data_dir();
        let Some(f) = open_log(&dir, turn) else {
            return false;
        };
        let log = dir.join(AGENT_LOG);
        use std::os::windows::io::IntoRawHandle;
        let h = f.into_raw_handle();
        // SAFETY: the handle stays open for the process.
        unsafe {
            SetStdHandle(STD_ERROR_HANDLE, h);
            SetStdHandle(STD_OUTPUT_HANDLE, h);
        }
        bound_log(log, LOG_MAX, LOG_LOOK, || {
            eprintln!(
                "floe: {AGENT_LOG} is past {} MiB: nothing more is written to it until the service starts again",
                LOG_MAX >> 20
            );
            // SAFETY: plain calls. Without a handle, the standard output
            // and error take what is written and drop it.
            unsafe {
                SetStdHandle(STD_ERROR_HANDLE, std::ptr::null_mut());
                SetStdHandle(STD_OUTPUT_HANDLE, std::ptr::null_mut());
            }
        });
        true
    }

    fn log(msg: impl AsRef<str>) {
        eprintln!("floe service: {}", msg.as_ref());
    }

    fn install(from: &Path) -> u32 {
        let text = match agent_text(from) {
            Ok(t) => t,
            Err(r) => return r.code,
        };
        let exe = match proto::exe::current_exe() {
            Ok(e) => e,
            Err(_) => return FAILED,
        };
        // Looked at before anything of the helper from before is touched.
        let new = match stage_program(&exe) {
            Ok(n) => n,
            Err(r) => return not_put(r),
        };
        if let Err(e) = stop_service() {
            log_to_file(false);
            return done(Err(e));
        }
        if let Err(e) = fresh_data_dir() {
            log(e);
            return BAD_FOLDER;
        }
        let r = (|| -> Result<(), String> {
            log_to_file(false);
            log(format!("installing Floe {OWN_VERSION} as the input helper"));
            write_conf(&text)?;
            put_program(&new)?;
            register()?;
            let from = log_len();
            start_service()?;
            runs_as_this(from)
        })();
        done(r)
    }

    /// [`unusable`], of the service and the folder as they are.
    fn unusable_now() -> Option<u32> {
        unusable(registered(), || {
            ours(&data_dir()).inspect_err(|e| log(e)).is_ok()
        })
    }

    fn give(from: &Path) -> u32 {
        let text = match agent_text(from) {
            Ok(t) => t,
            Err(r) => return r.code,
        };
        if let Some(code) = unusable_now() {
            return code;
        }
        log_to_file(false);
        let r = (|| -> Result<(), String> {
            stop_service()?;
            if let Err(e) = write_conf(&text) {
                // The settings from before are still there: it goes on.
                return Err(match start_service() {
                    Ok(()) => e,
                    Err(again) => format!("{e}; starting the helper again: {again}"),
                });
            }
            describe_registered();
            log("the helper's settings were given again");
            start_service()
        })();
        done(r)
    }

    fn replace_program() -> u32 {
        if let Some(code) = unusable_now() {
            return code;
        }
        log_to_file(false);
        let new = proto::exe::current_exe()
            .map_err(|e| Refusal {
                code: FAILED,
                why: e.to_string(),
            })
            .and_then(|exe| stage_program(&exe));
        let new = match new {
            Ok(n) => n,
            Err(r) => return not_put(r),
        };
        let r = (|| -> Result<(), String> {
            stop_service()?;
            if let Err(e) = put_program(&new) {
                // The program from before is still there: it goes on.
                return Err(match start_service() {
                    Ok(()) => e,
                    Err(again) => format!("{e}; starting the helper again: {again}"),
                });
            }
            describe_registered();
            log(format!("updated to Floe {OWN_VERSION}"));
            let from = log_len();
            start_service()?;
            runs_as_this(from)
        })();
        done(r)
    }

    fn log_len() -> u64 {
        fs::metadata(data_dir().join(AGENT_LOG)).map_or(0, |m| m.len())
    }

    /// Waits up to [`AGENT_WAIT`] for the service just started, from the
    /// log's first `from` bytes on, to have the helper run as this program,
    /// and for the program put aside (`floe.old.exe`) to be let go: a
    /// service or helper from before that still runs holds it.
    fn runs_as_this(from: u64) -> Result<(), String> {
        let log = data_dir().join(AGENT_LOG);
        let old = program_dir().join("floe.old.exe");
        let until = Instant::now() + AGENT_WAIT;
        loop {
            let started = fs::read(&log).is_ok_and(|l| agent_started_in(&l, from));
            let let_go = match fs::remove_file(&old) {
                Ok(()) => true,
                Err(e) => e.kind() == io::ErrorKind::NotFound,
            };
            if started && let_go {
                return Ok(());
            }
            if Instant::now() >= until {
                return Err(if let_go {
                    format!(
                        "the helper did not start as Floe {OWN_VERSION} within {} s",
                        AGENT_WAIT.as_secs()
                    )
                } else {
                    format!(
                        "{} is still in use: a helper from before still runs",
                        old.display()
                    )
                });
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    /// Not logged: the log goes with the folder.
    fn uninstall() -> u32 {
        let r = (|| -> Result<(), String> {
            // The helper tells the server to forget its key as it ends: the
            // key goes with the folder. Only in a folder of ours.
            let dir = data_dir();
            if ours(&dir).is_ok() {
                let _ = fs::write(dir.join(FORGET_FILE), b"");
            }
            stop_service()?;
            delete_service()?;
            // The settings there hold the pairing secret: they go even when
            // the program does not.
            let program = remove_dir(&program_dir());
            remove_dir(&data_dir())?;
            program
        })();
        done(r)
    }

    fn done(r: Result<(), String>) -> u32 {
        match r {
            Ok(()) => OK,
            Err(e) => {
                log(e);
                FAILED
            }
        }
    }

    /// Removes `dir` and what is in it, trying a few times: the program
    /// in it may still be held by a process that is ending.
    fn remove_dir(dir: &Path) -> Result<(), String> {
        let mut last = None;
        for _ in 0..10 {
            match fs::remove_dir_all(dir) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(e) => last = Some(e),
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        Err(format!(
            "{}: {}",
            dir.display(),
            last.map_or_else(String::new, |e| e.to_string())
        ))
    }

    /// Makes the helper's folder anew, for SYSTEM and Administrators alone.
    /// One that was there goes first, whoever made it: a user who made it
    /// would own it, and could change its permissions back.
    /// The helper's key that was there stays ([`HELPER_KEY`]).
    fn fresh_data_dir() -> Result<(), String> {
        fresh_dir(&data_dir())
    }

    /// [`fresh_data_dir`] of the folder `dir`.
    fn fresh_dir(dir: &Path) -> Result<(), String> {
        let at = dir.join(HELPER_KEY);
        let key = kept_key(ours(dir).is_ok(), || read_key_file(&at));
        remove_dir(dir)?;
        make_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        ours(dir)?;
        if let Some(key) = key {
            // Without it the helper makes a new one, which the server that
            // knows the one before does not take: said, not failed.
            if let Err(e) = crate::live::write_private(&at, &key) {
                log(format!("{}: {e}", at.display()));
            }
        }
        Ok(())
    }

    /// The key file at `at`, which is a plain file, not a link to one.
    fn read_key_file(at: &Path) -> io::Result<Vec<u8>> {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        let f = fs::File::options()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(at)?;
        let meta = f.metadata()?;
        if meta.file_attributes() & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0
            || meta.len() > HELPER_KEY_MOST
        {
            return Err(io::Error::other("not a key file"));
        }
        let mut key = Vec::new();
        io::Read::read_to_end(&mut io::Read::take(f, HELPER_KEY_MOST), &mut key)?;
        Ok(key)
    }

    /// Makes the folder `dir` with [`DIR_SDDL`] from the start: no user can
    /// put anything in it, or a junction in its place, before it is limited.
    /// Fails when something is there.
    fn make_dir(dir: &Path) -> io::Result<()> {
        let (path, sddl) = (wide(dir), wide(DIR_SDDL));
        let mut sd = std::ptr::null_mut();
        // SAFETY: the strings live through the calls; the descriptor is
        // freed once, after the folder is made.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let r = if CreateDirectoryW(path.as_ptr(), &attributes) == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            };
            LocalFree(sd);
            r
        }
    }

    /// Whether `dir` is a folder, not a junction or another link, owned by
    /// Administrators or SYSTEM; why not otherwise. All is asked of one
    /// handle, opened without following a link.
    fn ours(dir: &Path) -> Result<(), String> {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use std::os::windows::io::AsRawHandle;
        let failed = |e: io::Error| format!("{}: {e}", dir.display());
        let f = fs::File::options()
            .access_mode(READ_CONTROL | FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(dir)
            .map_err(failed)?;
        let attributes = f.metadata().map_err(failed)?.file_attributes();
        if attributes & FILE_ATTRIBUTE_DIRECTORY == 0
            || attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(format!("{} is a link or not a folder", dir.display()));
        }
        let (mut owner, mut sd) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: the handle is open; the owner points into the descriptor,
        // which is freed once, after the owner is read.
        let trusted = unsafe {
            let e = GetSecurityInfo(
                f.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            );
            if e != NO_ERROR {
                return Err(failed(io::Error::from_raw_os_error(e as i32)));
            }
            let trusted = !owner.is_null()
                && (IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0
                    || IsWellKnownSid(owner, WinLocalSystemSid) != 0);
            LocalFree(sd);
            trusted
        };
        if !trusted {
            return Err(format!(
                "{} is owned by neither Administrators nor SYSTEM",
                dir.display()
            ));
        }
        Ok(())
    }

    /// Whole or not at all: a full disk leaves the settings from before.
    fn write_conf(text: &str) -> Result<(), String> {
        let path = data_dir().join(AGENT_CONF);
        crate::live::write_private(&path, text.as_bytes())
            .map_err(|e| format!("{}: {e}", path.display()))
    }

    /// Copies the program at `exe` beside the helper's, where only
    /// administrators can write, and there holds it to the releases'
    /// signature, when this Floe is a release. The copy, to be put in place
    /// ([`put_program`]); a refused one is taken away.
    fn stage_program(exe: &Path) -> Result<PathBuf, Refusal> {
        let failed = |at: &Path, e: io::Error| Refusal {
            code: FAILED,
            why: format!("{}: {e}", at.display()),
        };
        let dir = program_dir();
        fs::create_dir_all(&dir).map_err(|e| failed(&dir, e))?;
        let new = dir.join("floe.new");
        let program = fs::read(exe).map_err(|e| failed(exe, e))?;
        fs::write(&new, program).map_err(|e| failed(&new, e))?;
        if let Some(signer) = crate::signer::SIGNER
            && let Err(e) = crate::signer::check(&new, signer)
        {
            let _ = fs::remove_file(&new);
            return Err(Refusal {
                code: NOT_RELEASED,
                why: format!("{} is not put in place: {e}", exe.display()),
            });
        }
        Ok(new)
    }

    /// Logs why nothing was put in place; its exit code.
    fn not_put(r: Refusal) -> u32 {
        log_to_file(false);
        log(r.why);
        r.code
    }

    /// Puts `new`, staged ([`stage_program`]), in place as the helper's
    /// program, with its version.
    fn put_program(new: &Path) -> Result<(), String> {
        let dir = program_dir();
        let bin = dir.join("floe.exe");
        let old = bin.with_extension("old.exe");
        let r = (|| {
            forget_running(&dir)?;
            crate::update::put_aside_and_in(new, &bin, &old)?;
            let _ = fs::remove_file(&old);
            Ok::<_, io::Error>(())
        })();
        r.map_err(|e| format!("{}: {e}", bin.display()))?;
        // The version of the program put there: this one's, or the
        // release of this version.
        let version = dir.join(VERSION_FILE);
        fs::write(&version, OWN_VERSION).map_err(|e| format!("{}: {e}", version.display()))
    }

    fn register() -> Result<(), String> {
        let scm = manager(SC_MANAGER_ALL_ACCESS).map_err(|e| format!("service manager: {e}"))?;
        let svc = match open_service(&scm, SERVICE_ALL_ACCESS) {
            Ok(s) => s,
            Err(_) => {
                let bin = program_dir().join("floe.exe");
                let cmd = wide(format!("\"{}\" service", bin.display()));
                let (name, shown) = (wide(SERVICE), wide(SHOWN_NAME));
                // SAFETY: the strings live through the call; LocalSystem is
                // the account when none is named.
                let h = unsafe {
                    CreateServiceW(
                        scm.0,
                        name.as_ptr(),
                        shown.as_ptr(),
                        SERVICE_ALL_ACCESS,
                        SERVICE_WIN32_OWN_PROCESS,
                        SERVICE_AUTO_START,
                        SERVICE_ERROR_NORMAL,
                        cmd.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        std::ptr::null(),
                        std::ptr::null(),
                        std::ptr::null(),
                    )
                };
                if h.is_null() {
                    return Err(format!(
                        "cannot register the service: {}",
                        io::Error::last_os_error()
                    ));
                }
                Sc(h)
            }
        };
        describe(&svc);
        Ok(())
    }

    /// Gives the registered service its name, description and restarts on
    /// failure as this version has them: a service registered by an older
    /// one keeps its key (`Floe`) and gets the rest here.
    fn describe_registered() {
        let svc = manager(SC_MANAGER_ALL_ACCESS).and_then(|m| open_service(&m, SERVICE_ALL_ACCESS));
        match svc {
            Ok(svc) => describe(&svc),
            Err(e) => log(format!("cannot name the service: {e}")),
        }
    }

    fn describe(svc: &Sc) {
        let shown = wide(SHOWN_NAME);
        // SAFETY: the name lives through the call; the rest is left as it is.
        let renamed = unsafe {
            ChangeServiceConfigW(
                svc.0,
                SERVICE_NO_CHANGE,
                SERVICE_NO_CHANGE,
                SERVICE_NO_CHANGE,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                shown.as_ptr(),
            )
        } != 0;
        if !renamed {
            log(format!(
                "cannot name the service {SHOWN_NAME:?}: {}",
                io::Error::last_os_error()
            ));
        }
        let mut text = wide(
            "Floe's input helper: lets the mouse and keyboard of a Floe server reach the \
             UAC prompt, the lock and logon screens and windows run as administrator of \
             this computer, or on a Floe server lets the cursor go over to a client while \
             such a window is in front.",
        );
        let description = SERVICE_DESCRIPTIONW {
            lpDescription: text.as_mut_ptr(),
        };
        let mut actions = [1_000, 5_000, 30_000].map(|delay| SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: delay,
        });
        let failure = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 24 * 60 * 60,
            lpRebootMsg: std::ptr::null_mut(),
            lpCommand: std::ptr::null_mut(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        // SAFETY: the structures and what they point to live through the calls.
        unsafe {
            ChangeServiceConfig2W(
                svc.0,
                SERVICE_CONFIG_DESCRIPTION,
                (&description as *const SERVICE_DESCRIPTIONW).cast(),
            );
            ChangeServiceConfig2W(
                svc.0,
                SERVICE_CONFIG_FAILURE_ACTIONS,
                (&failure as *const SERVICE_FAILURE_ACTIONSW).cast(),
            );
        }
    }

    /// Waits for the service to be in `state`, up to [`STOP_WAIT`].
    fn wait_state(svc: &Sc, state: u32) -> Result<(), String> {
        let until = Instant::now() + STOP_WAIT;
        loop {
            match query(svc) {
                Ok(st) if st.dwCurrentState == state => return Ok(()),
                Ok(_) if Instant::now() < until => std::thread::sleep(Duration::from_millis(200)),
                Ok(st) => {
                    return Err(format!(
                        "the service is in state {} instead of {state}",
                        st.dwCurrentState
                    ));
                }
                Err(e) => return Err(format!("the service: {e}")),
            }
        }
    }

    /// Stops the service, if it is there and runs.
    fn stop_service() -> Result<(), String> {
        let Ok(scm) = manager(SC_MANAGER_ALL_ACCESS) else {
            return Err("cannot open the service manager".into());
        };
        let Ok(svc) = open_service(&scm, SERVICE_ALL_ACCESS) else {
            return Ok(());
        };
        if query(&svc).is_ok_and(|st| st.dwCurrentState == SERVICE_STOPPED) {
            return Ok(());
        }
        // SAFETY: the status is written into a local.
        unsafe {
            let mut st: SERVICE_STATUS = std::mem::zeroed();
            ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st);
        }
        wait_state(&svc, SERVICE_STOPPED)
    }

    fn start_service() -> Result<(), String> {
        let scm = manager(SC_MANAGER_ALL_ACCESS).map_err(|e| format!("service manager: {e}"))?;
        let svc =
            open_service(&scm, SERVICE_ALL_ACCESS).map_err(|e| format!("the service: {e}"))?;
        // SAFETY: no arguments.
        if unsafe { StartServiceW(svc.0, 0, std::ptr::null()) } == 0 {
            return Err(format!(
                "cannot start the service: {}",
                io::Error::last_os_error()
            ));
        }
        wait_state(&svc, SERVICE_RUNNING)
    }

    fn delete_service() -> Result<(), String> {
        let scm = manager(SC_MANAGER_ALL_ACCESS).map_err(|e| format!("service manager: {e}"))?;
        let Ok(svc) = open_service(&scm, SERVICE_ALL_ACCESS) else {
            return Ok(());
        };
        // SAFETY: a plain call.
        if unsafe { DeleteService(svc.0) } == 0 {
            return Err(format!(
                "cannot remove the service: {}",
                io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    // ---- The service ----

    static STATUS: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static STOP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
    static WAKE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

    fn run_service() -> ExitCode {
        let mut name = wide(SERVICE);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: name.as_mut_ptr(),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW::default(),
        ];
        // SAFETY: the table lives until the dispatcher returns, after the
        // service stopped.
        if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
            eprintln!(
                "floe: `floe service` is run by the Windows service manager ({})",
                io::Error::last_os_error()
            );
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    fn set_status(state: u32) {
        let settled = state == SERVICE_RUNNING || state == SERVICE_PAUSED;
        let accepts = if settled {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        };
        let st = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: accepts,
            dwWin32ExitCode: NO_ERROR,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: if settled || state == SERVICE_STOPPED {
                0
            } else {
                STOP_WAIT.as_millis() as u32
            },
        };
        let h: SERVICE_STATUS_HANDLE = STATUS.load(Ordering::Acquire);
        // SAFETY: the handle came from RegisterServiceCtrlHandlerExW.
        unsafe { SetServiceStatus(h, &st) };
    }

    unsafe extern "system" fn handler(
        control: u32,
        _event: u32,
        _data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                set_status(SERVICE_STOP_PENDING);
                // SAFETY: the event lives as long as the service.
                unsafe { SetEvent(STOP.load(Ordering::Acquire)) };
                NO_ERROR
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                // SAFETY: as above.
                unsafe { SetEvent(WAKE.load(Ordering::Acquire)) };
                NO_ERROR
            }
            SERVICE_CONTROL_INTERROGATE => NO_ERROR,
            _ => ERROR_CALL_NOT_IMPLEMENTED,
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
        let name = wide(SERVICE);
        // SAFETY: plain calls; the events are never closed.
        unsafe {
            let h = RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(handler), std::ptr::null());
            if h.is_null() {
                return;
            }
            STATUS.store(h, Ordering::Release);
            STOP.store(
                CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()),
                Ordering::Release,
            );
            WAKE.store(
                CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()),
                Ordering::Release,
            );
        }
        set_status(SERVICE_START_PENDING);
        let logged = log_to_file(true);
        log(format!("Floe {OWN_VERSION} started"));
        let _ = fs::write(program_dir().join(VERSION_FILE), OWN_VERSION);
        supervise(logged);
        log("stopped");
        set_status(SERVICE_STOPPED);
    }

    fn random_name(what: &str) -> io::Result<String> {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut random = [0u8; 16];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| io::Error::other("no random numbers from the system"))?;
        let random = u128::from_le_bytes(random);
        Ok(format!(r"Global\floe-agent-{what}-{random:032x}"))
    }

    /// Makes a named event or memory that only SYSTEM opens, by `make`. Fails
    /// when there is one of that name: whoever made it could write to it.
    fn for_system(make: impl FnOnce(*const SECURITY_ATTRIBUTES) -> HANDLE) -> io::Result<HANDLE> {
        // Room for a SID (at most 68 bytes) and an ACL of one entry for
        // it, aligned as they have to be.
        let mut sid = [0u32; 17];
        let mut acl = [0u32; 32];
        // SAFETY: the buffers are as long as said and outlive the calls;
        // the event is closed when dropped, or here.
        unsafe {
            let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let sd = (&raw mut sd).cast::<c_void>();
            let mut len = size_of_val(&sid) as u32;
            let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
            if CreateWellKnownSid(
                WinLocalSystemSid,
                std::ptr::null_mut(),
                sid.as_mut_ptr().cast(),
                &mut len,
            ) == 0
                || InitializeAcl(acl_ptr, size_of_val(&acl) as u32, ACL_REVISION) == 0
                || AddAccessAllowedAce(
                    acl_ptr,
                    ACL_REVISION,
                    GENERIC_ALL,
                    sid.as_mut_ptr().cast(),
                ) == 0
                // SECURITY_DESCRIPTOR_REVISION
                || InitializeSecurityDescriptor(sd, 1) == 0
                || SetSecurityDescriptorDacl(sd, 1, acl_ptr, 0) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let handle = make(&attributes);
            let e = GetLastError();
            if handle.is_null() {
                return Err(io::Error::from_raw_os_error(e as i32));
            }
            if e == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return Err(io::Error::from_raw_os_error(e as i32));
            }
            Ok(handle)
        }
    }

    /// The event that asks a helper to end. No handle can be inherited by a
    /// process in another session, so it has a name; it is random, and only
    /// SYSTEM opens the event, so no program of the user's ends the helper.
    struct StopEvent {
        event: HANDLE,
        name: String,
    }

    impl StopEvent {
        fn new() -> io::Result<StopEvent> {
            StopEvent::named(random_name("stop")?)
        }

        /// Fails when there is an event of that name: whoever made it could
        /// set it.
        fn named(name: String) -> io::Result<StopEvent> {
            let wide_name = wide(&name);
            // SAFETY: the name and the attributes outlive the call; the
            // event is closed when dropped.
            let event = for_system(|a| unsafe { CreateEventW(a, 1, 0, wide_name.as_ptr()) })?;
            Ok(StopEvent { event, name })
        }
    }

    impl Drop for StopEvent {
        fn drop(&mut self) {
            // SAFETY: made by CreateEventW, closed once.
            unsafe { CloseHandle(self.event) };
        }
    }

    /// The memory in which a helper of a client notes what it holds down (see
    /// `client::HeldPage`). The service keeps it from helper to helper of
    /// one session, and looks only at whether anything is held and whether
    /// the input is there. Made as [`StopEvent`] is, and for the same reasons:
    /// only SYSTEM opens it.
    struct HeldMemory {
        map: HANDLE,
        /// Null when it could not be mapped.
        view: MEMORY_MAPPED_VIEW_ADDRESS,
        name: String,
    }

    impl HeldMemory {
        fn new() -> io::Result<HeldMemory> {
            let name = random_name("held")?;
            let (wide_name, len) = (wide(&name), size_of::<client::HeldPage>() as u32);
            // SAFETY: the name and the attributes outlive the call; the
            // memory, zeros at first, is closed when dropped.
            let map = for_system(|a| unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    a,
                    PAGE_READWRITE,
                    0,
                    len,
                    wide_name.as_ptr(),
                )
            })?;
            // SAFETY: the memory is that long.
            let view = unsafe { MapViewOfFile(map, FILE_MAP_READ, 0, 0, len as usize) };
            Ok(HeldMemory { map, view, name })
        }

        /// Whether the helper that ended held anything down.
        fn holds(&self) -> bool {
            // SAFETY: mapped as long as the page until dropped; read as
            // atomics.
            unsafe { self.view.Value.cast::<client::HeldPage>().as_ref() }
                .is_some_and(client::holds_any)
        }

        /// Whether the helper that ended had the input.
        fn used(&self) -> bool {
            // SAFETY: as in `holds`.
            unsafe { self.view.Value.cast::<client::HeldPage>().as_ref() }
                .is_some_and(client::has_input)
        }
    }

    impl Drop for HeldMemory {
        fn drop(&mut self) {
            // SAFETY: made by CreateFileMappingW and mapped here, closed
            // once.
            unsafe {
                if !self.view.Value.is_null() {
                    UnmapViewOfFile(self.view);
                }
                CloseHandle(self.map);
            }
        }
    }

    /// The helper: the service's [`HeldMemory`] of that name.
    fn held_memory(name: &str) -> io::Result<&'static client::HeldPage> {
        let access = FILE_MAP_READ | FILE_MAP_WRITE;
        let name = wide(name);
        // SAFETY: the view is as long as the page (mapping one that is longer
        // than the memory fails), aligned as any is, and stays for the life
        // of the process; any bits are a valid page, and what is written
        // there by others is read as atomics.
        unsafe {
            let map = OpenFileMappingW(access, 0, name.as_ptr());
            if map.is_null() {
                return Err(io::Error::last_os_error());
            }
            let view = MapViewOfFile(map, access, 0, 0, size_of::<client::HeldPage>());
            let e = io::Error::last_os_error();
            CloseHandle(map);
            view.Value.cast::<client::HeldPage>().as_ref().ok_or(e)
        }
    }

    /// The helper: calls `asked` on a thread of its own once the service
    /// asks it to end through the event `name`.
    fn when_asked_to_stop(name: &str, asked: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let name = wide(name);
        // SAFETY: a plain call; the handle stays open for the process.
        let event = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event = event as usize;
        std::thread::Builder::new()
            .name("stop".into())
            .spawn(move || {
                // SAFETY: as above.
                if unsafe { WaitForSingleObject(event as HANDLE, INFINITE) } == WAIT_OBJECT_0 {
                    asked();
                }
            })
            .map(drop)
    }

    /// A running helper.
    struct Agent {
        process: HANDLE,
        /// Asks it to end; `None` when the event could not be made.
        stop: Option<StopEvent>,
        session: u32,
        started: Instant,
    }

    impl Agent {
        /// Its exit code, once it ended.
        fn ended(&self) -> Option<u32> {
            // SAFETY: the handle is open until `stop`.
            unsafe {
                if WaitForSingleObject(self.process, 0) != WAIT_OBJECT_0 {
                    return None;
                }
                let mut code = 0;
                GetExitCodeProcess(self.process, &mut code);
                Some(code)
            }
        }

        /// Asks it to end, so that it lets go of what it holds down, and
        /// ends its process when it has not within [`LET_GO_WAIT`].
        fn stop(self) {
            // SAFETY: as above; closed once.
            unsafe {
                let asked = self.stop.as_ref().is_some_and(|s| SetEvent(s.event) != 0);
                let wait = if asked { LET_GO_WAIT } else { Duration::ZERO };
                if WaitForSingleObject(self.process, wait.as_millis() as u32) != WAIT_OBJECT_0 {
                    log(if asked {
                        "the helper did not end when asked: ending its process"
                    } else {
                        "the helper could not be asked to end: ending its process"
                    });
                    TerminateProcess(self.process, 1);
                    WaitForSingleObject(self.process, 5_000);
                }
                CloseHandle(self.process);
            }
        }
    }

    /// Keeps one helper running in the session at the console until the
    /// service is asked to stop; none is started while its folder is not
    /// [`ours`]. The service says it runs, or that it is paused while it
    /// waits for the folder: the user's client leaves input to the helper
    /// only while the service runs. `logged`: the log is open.
    fn supervise(mut logged: bool) {
        let state_for = |ready| {
            if ready {
                SERVICE_RUNNING
            } else {
                SERVICE_PAUSED
            }
        };
        let mut ready = ours(&data_dir()).is_ok();
        set_status(state_for(ready));
        let events = [STOP.load(Ordering::Acquire), WAKE.load(Ordering::Acquire)];
        // What a helper held is down in its session alone.
        let mut held: Option<(u32, HeldMemory)> = None;
        let mut agent: Option<Agent> = None;
        let mut starts = Starts::new();
        let mut next_start = Instant::now();
        loop {
            // The helper's end wakes it too.
            let mut handles = events.to_vec();
            handles.extend(agent.as_ref().map(|a| a.process));
            let wait = next_start.saturating_duration_since(Instant::now());
            let wait = if agent.is_none() && !wait.is_zero() {
                wait.min(LOOK_EVERY)
            } else {
                LOOK_EVERY
            };
            // SAFETY: the events and the process are open.
            let woke = unsafe {
                WaitForMultipleObjects(
                    handles.len() as u32,
                    handles.as_ptr(),
                    0,
                    wait.as_millis() as u32,
                )
            };
            if woke == WAIT_OBJECT_0 {
                break;
            }
            debug_assert!(woke <= WAIT_OBJECT_0 + 2 || woke == WAIT_TIMEOUT);
            // SAFETY: a plain call.
            let console = unsafe { WTSGetActiveConsoleSessionId() };
            if let Some(a) = agent.take() {
                if let Some(code) = a.ended() {
                    let ran = a.started.elapsed();
                    log(format!(
                        "the helper ended (exit code {code}) after {:.1} s",
                        ran.as_secs_f32()
                    ));
                    let its = held.as_ref().filter(|(session, _)| *session == a.session);
                    let holds = its.is_some_and(|(_, h)| h.holds());
                    if holds {
                        log("it held something down: the next one lets go of it");
                    }
                    let used = holds || its.is_some_and(|(_, h)| h.used());
                    let now = Instant::now();
                    next_start = now + starts.after(ran, used, now);
                    // The next one comes too late for what is down.
                    if next_start > now
                        && a.session == console
                        && let Some((_, h)) = its.filter(|(_, h)| h.holds())
                    {
                        let_go_of_held(console, h);
                    }
                    a.stop();
                } else if a.session != console {
                    log(format!(
                        "the console session is now {console}: starting the helper there"
                    ));
                    a.stop();
                } else {
                    agent = Some(a);
                }
            }
            if agent.is_none() {
                let folder = ours(&data_dir());
                if folder.is_ok() != ready {
                    ready = folder.is_ok();
                    if ready && !logged {
                        logged = log_to_file(false);
                    }
                    log(match folder {
                        Ok(()) => "the helper's folder can be used again".to_string(),
                        Err(e) => format!("{e}: starting no helper until it is installed again"),
                    });
                    set_status(state_for(ready));
                }
                if !ready {
                    continue;
                }
            }
            // No session at the console: one is being switched to.
            if agent.is_none() && console != u32::MAX && Instant::now() >= next_start {
                if held.as_ref().is_none_or(|(session, _)| *session != console) {
                    held = HeldMemory::new()
                        .inspect_err(|e| {
                            log(format!("no memory for what a helper holds down: {e}"));
                        })
                        .ok()
                        .map(|h| (console, h));
                }
                match start_agent(console, held.as_ref().map(|(_, h)| h)) {
                    Ok(a) => {
                        log(format!("started the helper in session {console}"));
                        agent = Some(a);
                    }
                    Err(e) => {
                        log(format!("cannot start the helper in session {console}: {e}"));
                        let now = Instant::now();
                        next_start = now + starts.after(Duration::ZERO, false, now);
                    }
                }
            }
        }
        if let Some(a) = agent {
            a.stop();
        }
    }

    /// Has a process of its own let go of what the helper that ended held down
    /// in `session`, as it is in that session that they are down; it gets
    /// [`LET_GO_WAIT`] for it. Whatever it did not do is left to the next helper.
    fn let_go_of_held(session: u32, held: &HeldMemory) {
        let started = proto::exe::current_exe().and_then(|exe| {
            let cmd = format!("\"{}\" agent {LET_GO} {}", exe.display(), held.name);
            start_in(session, &exe, cmd, None)
        });
        match started {
            Ok(a) => {
                // SAFETY: the handle is open until `stop`, which ends it if it
                // still runs.
                unsafe { WaitForSingleObject(a.process, LET_GO_WAIT.as_millis() as u32) };
                a.stop();
                if !held.holds() {
                    log("what it held is let go of already: the next one comes later");
                }
            }
            Err(e) => log(format!("cannot let go of what the helper held: {e}")),
        }
    }

    /// Starts `floe agent` in `session`.
    fn start_agent(session: u32, held: Option<&HeldMemory>) -> io::Result<Agent> {
        let exe = proto::exe::current_exe()?;
        let stop = StopEvent::new()
            .inspect_err(|e| log(format!("no event to ask the helper to end with: {e}")))
            .ok();
        let mut cmd = format!("\"{}\" agent", exe.display());
        if let Some(s) = &stop {
            cmd = format!("{cmd} {}", s.name);
            if let Some(h) = held {
                cmd = format!("{cmd} {}", h.name);
            }
        }
        start_in(session, &exe, cmd, stop)
    }

    /// Starts `exe` with the command line `cmd` as SYSTEM in `session`: this
    /// process's token, moved to that session.
    fn start_in(
        session: u32,
        exe: &Path,
        cmd: String,
        stop: Option<StopEvent>,
    ) -> io::Result<Agent> {
        let mut cmd = wide(cmd);
        let app = wide(exe);
        let mut desktop = wide(r"winsta0\default");
        // SAFETY: the handles are closed before returning, the process's
        // when the helper is stopped; the strings live through the calls.
        unsafe {
            let mut own: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE
                    | TOKEN_QUERY
                    | TOKEN_ASSIGN_PRIMARY
                    | TOKEN_ADJUST_DEFAULT
                    | TOKEN_ADJUST_SESSIONID,
                &mut own,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let mut token: HANDLE = std::ptr::null_mut();
            let duplicated = DuplicateTokenEx(
                own,
                TOKEN_ALL_ACCESS,
                std::ptr::null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut token,
            ) != 0;
            CloseHandle(own);
            if !duplicated {
                return Err(io::Error::last_os_error());
            }
            let moved = SetTokenInformation(
                token,
                TokenSessionId,
                (&session as *const u32).cast(),
                size_of::<u32>() as u32,
            ) != 0;
            if !moved {
                let e = io::Error::last_os_error();
                CloseHandle(token);
                return Err(e);
            }
            let si = STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                lpDesktop: desktop.as_mut_ptr(),
                ..Default::default()
            };
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
            let started = CreateProcessAsUserW(
                token,
                app.as_ptr(),
                cmd.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                CREATE_NO_WINDOW,
                std::ptr::null(),
                std::ptr::null(),
                &si,
                &mut pi,
            ) != 0;
            let e = io::Error::last_os_error();
            CloseHandle(token);
            if !started {
                return Err(e);
            }
            CloseHandle(pi.hThread);
            Ok(Agent {
                process: pi.hProcess,
                stop,
                session,
                started: Instant::now(),
            })
        }
    }

    // ---- The helper ----

    /// The helper's settings in its folder `dir`, read only when that is
    /// [`ours`]: a user's could name any server, which would then put input
    /// in as SYSTEM.
    fn read_conf(dir: &Path) -> Result<crate::config::Config, String> {
        ours(dir)?;
        crate::config::load(&dir.join(AGENT_CONF)).map_err(String::from)
    }

    /// `floe agent [event [memory]]`: the helper, as the service starts it,
    /// the event the service asks it to end with (see [`StopEvent`]) and
    /// where it notes what it holds down (see [`HeldMemory`]). Or `floe agent
    /// let-go memory`, which lets go of what a helper that is gone noted there,
    /// and ends; it does nothing without that memory, which only the service makes
    /// and only SYSTEM opens.
    pub fn agent() -> ExitCode {
        let mut args = std::env::args().skip(2);
        if args.next().as_deref() == Some(LET_GO) {
            if let Some(held) = args.next().and_then(|name| held_memory(&name).ok()) {
                client::let_go_of_held(held);
            }
            return ExitCode::SUCCESS;
        }
        log_to_file(false);
        proto::log::start();
        let code = run_agent();
        proto::log::flush(proto::log::FLUSH_WAIT);
        code
    }

    fn run_agent() -> ExitCode {
        let say = |m: &str| proto::logln!("floe agent: {m}");
        say(&format!("Floe {OWN_VERSION}"));
        let dir = program_dir();
        if let Err(e) = note_running(&dir) {
            say(&format!("{}: {e}", dir.join(RUNNING_FILE).display()));
        }
        let on_stop = |asked: Box<dyn FnOnce() + Send>| {
            if let Some(name) = std::env::args().nth(2)
                && let Err(e) = when_asked_to_stop(&name, asked)
            {
                say(&format!("cannot hear when the service asks to end: {e}"));
            }
        };
        let path = data_dir().join(AGENT_CONF);
        let file = read_conf(&data_dir());
        if let Ok(f) = &file
            && f.role.as_deref() == Some("server")
        {
            say("the helper of a server");
            // It puts no key or button in: nothing to let go of, and its
            // hooks go with the process.
            on_stop(Box::new(|| {
                proto::log::flush(proto::log::FLUSH_WAIT);
                std::process::exit(0)
            }));
            let raised = || {
                client::windesk::input_desktop().is_some_and(|d| d.eq_ignore_ascii_case("Default"))
                    && client::windesk::front_raised()
            };
            return match server::helper_agent::run(raised) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    say(&e);
                    ExitCode::FAILURE
                }
            };
        }
        let cfg = file.and_then(|file| {
            crate::config::client_settings(
                crate::config::Config::default(),
                file,
                Some(&path),
                None,
            )
        });
        let cfg = match cfg {
            Ok(c) => c,
            Err(e) => {
                say(&format!("{}: {e}", path.display()));
                return ExitCode::FAILURE;
            }
        };
        // The folder is ours, or its settings were not read.
        let at = data_dir().join(HELPER_KEY);
        let proof = match proto::Identity::load_or_create(&at) {
            Ok(key) => {
                // For an administrator to hold against what the server shows.
                say(&format!("this input helper's key: {}", key.fingerprint()));
                // Not known of this run yet.
                let _ = note_other_key(&dir, false);
                // It is not taken away, whatever was begun before.
                let _ = std::fs::remove_file(data_dir().join(FORGET_FILE));
                let at = dir.clone();
                let hears = move |known: bool| {
                    let _ = note_other_key(&at, !known);
                };
                let proof = client::HelperKey::new(key).hearing(hears);
                Some(std::sync::Arc::new(proof))
            }
            Err(e) => {
                say(&format!(
                    "{}: {e}: the server is not told which input helper this is",
                    at.display()
                ));
                None
            }
        };
        let status = std::sync::Arc::new(proto::status::Status::new());
        let (quit, leaves) = (status.clone(), proof.clone());
        on_stop(Box::new(move || {
            if let Some(proof) = leaves
                && data_dir().join(FORGET_FILE).exists()
            {
                proof.forget();
            }
            quit.request_quit()
        }));
        let held = std::env::args().nth(3).and_then(|name| {
            held_memory(&name)
                .inspect_err(|e| say(&format!("cannot note what is held down: {e}")))
                .ok()
        });
        match client::run_agent(cfg, status, held, proof) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                say(&e.to_string());
                ExitCode::FAILURE
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;

        /// A path in the temporary folder where nothing is yet.
        fn free(name: &str) -> PathBuf {
            let dir =
                std::env::temp_dir().join(format!("floe-service-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            dir
        }

        /// Whether this process may make a folder Administrators own.
        fn as_administrator() -> bool {
            manager(SC_MANAGER_ALL_ACCESS).is_ok()
        }

        #[test]
        fn a_folder_made_is_ours_and_what_was_there_is_not_taken() {
            let dir = free("made");
            if !as_administrator() {
                assert!(make_dir(&dir).is_err(), "not without its owner");
                eprintln!("skipped: not run as administrator");
                return;
            }
            make_dir(&dir).unwrap();
            ours(&dir).unwrap();
            fs::write(dir.join(AGENT_CONF), "x").unwrap();
            let again = make_dir(&dir).unwrap_err();
            assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
            fs::remove_dir_all(&dir).unwrap();
        }

        #[test]
        fn a_junction_is_not_ours() {
            let (to, link) = (free("to"), free("junction"));
            fs::create_dir(&to).unwrap();
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([&link, &to])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
            let said = ours(&link);
            // Taken away as itself: what it points at stays.
            fs::write(to.join("kept"), "x").unwrap();
            remove_dir(&link).unwrap();
            assert!(!link.exists() && to.join("kept").exists());
            fs::remove_dir_all(&to).unwrap();
            assert!(said.unwrap_err().contains("is a link"));
            assert!(ours(&link).is_err(), "nothing there");
        }

        #[test]
        fn the_helpers_key_stays_when_its_folder_is_made_anew_but_not_a_users() {
            let dir = free("key-kept");
            let admin = as_administrator();
            if admin {
                make_dir(&dir).unwrap();
            } else {
                fs::create_dir(&dir).unwrap();
            }
            let at = dir.join(HELPER_KEY);
            let key = proto::Identity::load_or_create(&at).unwrap().fingerprint();
            fs::write(dir.join(AGENT_CONF), "x").unwrap();
            let made = fresh_dir(&dir);
            if !admin {
                // Not made as a user: the folder is gone, with a key the user
                // could have put there.
                assert!(made.is_err() && !at.exists());
                eprintln!("skipped: not run as administrator");
                return;
            }
            made.unwrap();
            let kept = proto::Identity::load_or_create(&at).unwrap().fingerprint();
            let conf = dir.join(AGENT_CONF).exists();
            // A link in its place is not followed.
            let other = free("key-other");
            fs::create_dir(&other).unwrap();
            fs::write(other.join("k"), "not a key").unwrap();
            fs::remove_file(&at).unwrap();
            let linked = std::os::windows::fs::symlink_file(other.join("k"), &at).is_ok();
            let read = read_key_file(&at);
            fs::remove_dir_all(&dir).unwrap();
            fs::remove_dir_all(&other).unwrap();
            assert_eq!(kept, key, "the server knows the helper by it");
            assert!(!conf, "all else is made anew");
            assert!(!linked || read.is_err(), "a link is not read");
        }

        #[test]
        fn a_folder_of_a_user_is_not_ours() {
            if as_administrator() {
                eprintln!("skipped: what an administrator makes is Administrators'");
                return;
            }
            let dir = free("user");
            fs::create_dir(&dir).unwrap();
            let said = ours(&dir);
            fs::remove_dir(&dir).unwrap();
            assert!(said.unwrap_err().contains("is owned by neither"));
        }

        #[test]
        fn the_helpers_settings_are_read_only_in_a_folder_of_ours() {
            let dir = free("read-conf");
            if as_administrator() {
                make_dir(&dir).unwrap();
            } else {
                fs::create_dir(&dir).unwrap();
            }
            fs::write(dir.join(AGENT_CONF), "role = server\n").unwrap();
            let role = read_conf(&dir).map(|c| c.role);
            fs::remove_dir_all(&dir).unwrap();
            // What an administrator makes is ours, what a user makes is not.
            if as_administrator() {
                assert_eq!(role, Ok(Some("server".to_string())));
            } else {
                assert!(role.unwrap_err().contains("is owned by neither"));
            }
        }

        #[test]
        fn a_log_is_opened_only_in_a_folder_of_ours() {
            let (dir, to) = (free("log"), free("log-to"));
            let log = dir.join(AGENT_LOG);
            fs::create_dir(&to).unwrap();
            let link = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([&dir, &to])
                .output()
                .unwrap();
            assert!(link.status.success(), "{link:?}");
            let through = open_log(&dir, true).is_some();
            let written = to.join(AGENT_LOG).exists();
            remove_dir(&dir).unwrap();
            fs::remove_dir_all(&to).unwrap();
            assert!(!through && !written, "through a junction");

            if as_administrator() {
                make_dir(&dir).unwrap();
            } else {
                fs::create_dir(&dir).unwrap();
            }
            // Past the bound: turning the log would rename it.
            let long = fs::File::create(&log).unwrap();
            long.set_len(LOG_LIMIT + 1).unwrap();
            drop(long);
            let opened = open_log(&dir, true).is_some();
            let turned = log.with_extension("log.old").exists();
            fs::remove_dir_all(&dir).unwrap();
            // What an administrator makes is ours, what a user makes is not.
            assert_eq!((opened, turned), (as_administrator(), as_administrator()));
        }

        /// Only where no helper is installed: one there would be stopped.
        #[test]
        fn without_the_helper_nothing_is_written_in_its_folder() {
            let dir = data_dir();
            if registered() || fs::create_dir(&dir).is_err() {
                eprintln!("skipped: the helper, or its folder, is there");
                return;
            }
            let conf = free("conf");
            fs::write(&conf, "role = server\n").unwrap();
            let codes = (give(&conf), replace_program());
            let empty = fs::read_dir(&dir).unwrap().next().is_none();
            fs::remove_file(&conf).unwrap();
            let _ = fs::remove_file(dir.join(AGENT_LOG));
            fs::remove_dir(&dir).unwrap();
            assert!(empty, "nothing is written");
            assert_eq!(codes, (NOT_INSTALLED, NOT_INSTALLED));
        }

        /// Whether this process runs as SYSTEM.
        fn as_system() -> bool {
            std::env::var("USERNAME").is_ok_and(|u| u == "SYSTEM" || u.ends_with('$'))
        }

        #[test]
        fn only_system_opens_the_event_that_ends_the_helper() {
            let e = StopEvent::new().unwrap();
            assert!(e.name.starts_with(r"Global\floe-agent-stop-"));
            assert!(StopEvent::named(e.name.clone()).is_err(), "made twice");
            if !as_system() {
                let r = when_asked_to_stop(&e.name, || {});
                assert_eq!(
                    r.unwrap_err().raw_os_error(),
                    Some(ERROR_ACCESS_DENIED as i32)
                );
            }
            // The one who made it sets it all the same.
            // SAFETY: the event is open until dropped.
            unsafe {
                assert_eq!(WaitForSingleObject(e.event, 0), WAIT_TIMEOUT);
                assert_ne!(SetEvent(e.event), 0);
                assert_eq!(WaitForSingleObject(e.event, 0), WAIT_OBJECT_0);
            }
        }

        #[test]
        fn only_system_opens_the_memory_of_what_a_helper_holds() {
            use std::sync::atomic::Ordering;
            let held = match HeldMemory::new() {
                Ok(held) => held,
                Err(e) if !as_administrator() => {
                    eprintln!("skipped: not run as administrator: {e}");
                    return;
                }
                Err(e) => panic!("{e}"),
            };
            assert!(held.name.starts_with(r"Global\floe-agent-held-"));
            assert!(!held.view.Value.is_null() && !held.holds());
            assert!(held_memory(&format!("{}0", held.name)).is_err());
            match held_memory(&held.name) {
                Err(e) if !as_system() => {
                    assert_eq!(e.raw_os_error(), Some(ERROR_ACCESS_DENIED as i32));
                }
                // What one helper notes is there for the next.
                one => {
                    let (one, next) = (one.unwrap(), held_memory(&held.name).unwrap());
                    assert!(one.iter().all(|w| w.load(Ordering::Relaxed) == 0));
                    one[3].store(5, Ordering::Relaxed);
                    assert_eq!(next[3].load(Ordering::Relaxed), 5);
                    assert!(held.holds());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A helper that ends again and again as it holds something: what it
    /// left down does not wait for longer and longer starts.
    #[test]
    fn what_an_ended_helper_held_does_not_wait_for_the_next_one() {
        use std::time::{Duration, Instant};
        let (s, short) = (Duration::from_secs, Duration::from_secs(3));
        let now = Instant::now();
        let at = |sec| now + s(sec);
        // Holding nothing, one that keeps ending is started ever later.
        let mut starts = Starts::new();
        let waits = (0..8).map(|i| starts.after(short, false, at(i)).as_secs());
        assert_eq!(waits.collect::<Vec<_>>(), [2, 4, 8, 16, 32, 60, 60, 60]);
        // The next holds something: no wait, whatever was before.
        assert_eq!(starts.after(short, true, at(100)), s(0));
        // Not without an end: some at once, then not more often than those.
        let mut starts = Starts::new();
        let waits = (0..7).map(|i| starts.after(short, true, at(i)).as_secs());
        assert_eq!(waits.collect::<Vec<_>>(), [0, 0, 0, 0, 0, 30, 30]);
        assert_eq!(starts.after(short, true, at(31)), s(0));
        // One that ran long.
        assert_eq!(starts.after(s(30), false, at(90)), s(1));
        assert_eq!(starts.after(s(30), true, at(91)), s(0));
    }

    const SECRET: &str = "abcde-fghjk-mnpqr-stuvw-xyz23-45678";

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("floe-service-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn no_quote_ends_a_powershell_string() {
        let path = "C:\\Users\\Pat\u{2019}s 'own' \u{2018}\u{201a}\u{201b}\\floe.exe";
        assert_eq!(
            ps_quoted(path),
            "'C:\\Users\\Pat\u{2019}\u{2019}s ''own'' \u{2018}\u{2018}\u{201a}\u{201a}\u{201b}\u{201b}\\floe.exe'"
        );
        // Double quotes, curly or not, are read as they are there.
        assert_eq!(ps_quoted("a\u{201c}b\""), "'a\u{201c}b\"'");
    }

    #[test]
    fn the_log_is_told_full_once_past_its_bound_and_not_before() {
        use std::io::Write;
        let d = temp_dir("bound-log");
        let log = d.join(AGENT_LOG);
        std::fs::write(&log, [b'x'; 100]).unwrap();
        let (tx, full) = std::sync::mpsc::channel();
        let every = std::time::Duration::from_millis(10);
        bound_log(log.clone(), 150, every, move || tx.send(()).unwrap());
        assert!(
            full.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "full at 100 of 150 bytes"
        );
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        f.write_all(&[b'x'; 50]).unwrap();
        assert!(
            full.recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "full at 150 of 150 bytes"
        );
        f.write_all(b"x").unwrap();
        full.recv_timeout(std::time::Duration::from_secs(5))
            .expect("not told full past 150 bytes");
        drop(f);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_settings_want_the_helper_unless_they_say_off() {
        let read = |t: &str| wanted_in(&config::parse(t).unwrap());
        assert!(read(""), "a file without the key, as before it was written");
        assert!(read("secure_desktop = on\n"));
        assert!(!read("secure_desktop = off\n"));
    }

    #[test]
    fn the_line_under_the_checkbox_says_why_the_helper_is_not_as_asked() {
        let off = State::default();
        let declined = State {
            declined: true,
            ..State::default()
        };
        let runs = State {
            on: true,
            running: true,
            ..State::default()
        };
        let stopped = State {
            running: false,
            ..runs.clone()
        };
        let other = State {
            other_version: true,
            ..runs.clone()
        };
        assert_eq!(gap(true, &off), Some(Gap::NotInstalled));
        assert_eq!(gap(true, &declined), Some(Gap::Declined));
        assert_eq!(gap(true, &runs), None);
        assert_eq!(gap(true, &stopped), Some(Gap::Stopped));
        // Waiting for its folder, whatever else: only installing it again
        // helps.
        let waits = State {
            bad_folder: true,
            other_version: true,
            ..stopped.clone()
        };
        assert_eq!(gap(true, &waits), Some(Gap::BadFolder));
        assert_eq!(gap(false, &waits), Some(Gap::StillOn));
        // Installing again starts it and puts this program in place.
        let both = State {
            other_version: true,
            ..stopped.clone()
        };
        assert_eq!(gap(true, &both), Some(Gap::Stopped));
        assert_eq!(gap(true, &other), Some(Gap::OtherVersion));
        // The server does not take this helper: said before its version,
        // and not while it is stopped.
        let refused = State {
            other_key: true,
            ..other.clone()
        };
        assert_eq!(gap(true, &refused), Some(Gap::OtherKey));
        let refused_stopped = State {
            other_key: true,
            ..stopped.clone()
        };
        assert_eq!(gap(true, &refused_stopped), Some(Gap::Stopped));
        assert_eq!(gap(false, &refused), Some(Gap::StillOn));
        assert_eq!(gap(false, &off), None);
        assert_eq!(gap(false, &declined), None);
        assert_eq!(gap(false, &runs), Some(Gap::StillOn));
        assert_eq!(gap(false, &stopped), Some(Gap::StillOn));
    }

    #[test]
    fn only_a_first_install_asks_for_the_helper_and_not_after_a_no() {
        let off = State::default();
        assert!(ask_on_first_install(true, true, &off));
        assert!(!ask_on_first_install(false, true, &off), "installed before");
        assert!(
            !ask_on_first_install(true, false, &off),
            "off in the settings"
        );
        let declined = State {
            declined: true,
            ..State::default()
        };
        assert!(!ask_on_first_install(true, true, &declined));
        let on = State {
            on: true,
            running: true,
            ..State::default()
        };
        assert!(!ask_on_first_install(true, true, &on));
    }

    #[test]
    fn only_a_helper_otherwise_as_asked_is_given_changed_settings() {
        let old = State {
            on: true,
            running: true,
            stale: true,
            ..State::default()
        };
        assert!(has_old_settings(true, &old));
        let given = State {
            stale: false,
            ..old.clone()
        };
        assert!(!has_old_settings(true, &given));
        assert!(!has_old_settings(false, &old), "to be turned off");
        let stopped = State {
            running: false,
            ..old.clone()
        };
        assert!(!has_old_settings(true, &stopped), "to be installed again");
        let other = State {
            other_version: true,
            ..old
        };
        assert!(!has_old_settings(true, &other), "to be updated");
        assert!(!has_old_settings(true, &State::default()), "off");
    }

    #[test]
    fn only_builds_that_do_not_say_their_commit_are_compared_themselves() {
        let unknown = "0.5.0 (unknown)";
        assert!(says_same_unknown(unknown, Some("0.5.0 (unknown)\r\n")));
        assert!(!says_same_unknown(unknown, Some("0.4.4 (unknown)")));
        assert!(!says_same_unknown(unknown, None));
        assert!(!says_same_unknown(
            "0.5.0 (abc1234)",
            Some("0.5.0 (abc1234)")
        ));
    }

    #[test]
    fn installing_puts_this_program_in_place_of_a_helper_behind_it() {
        let own = format!("{} ({})", env!("CARGO_PKG_VERSION"), env!("FLOE_COMMIT"));
        let helper = |version: Option<&str>| State {
            on: true,
            running: true,
            version: version.map(str::to_string),
            ..State::default()
        };
        assert!(behind_in(&helper(Some("0.0.1 (abc1234)"))), "older");
        assert!(
            behind_in(&helper(Some(&format!("{own}x")))),
            "another build"
        );
        assert!(behind_in(&helper(None)), "no version file");
        assert!(!behind_in(&helper(Some(&own))), "this very build");
        assert!(!behind_in(&helper(Some("999.0.0 (abc1234)"))), "newer");
        let off = State {
            version: Some("0.0.1 (abc1234)".into()),
            ..State::default()
        };
        assert!(!behind_in(&off), "not on");
    }

    #[test]
    fn the_helper_is_told_started_by_its_own_line_after_the_update() {
        let before = "floe service: Floe 0.0.1 (abc1234) started\r\n\
                      floe agent: Floe 0.0.1 (abc1234)\r\n";
        let from = before.len() as u64;
        let after = format!(
            "{before}floe service: updated to Floe {OWN_VERSION}\r\n\
             floe agent: Floe {OWN_VERSION}\r\n"
        );
        assert!(agent_started_in(after.as_bytes(), from));
        assert!(
            !agent_started_in(before.as_bytes(), 0),
            "only the helper from before"
        );
        let service_only = format!("{before}floe service: Floe {OWN_VERSION} started\r\n");
        assert!(
            !agent_started_in(service_only.as_bytes(), from),
            "the service, not yet the helper"
        );
        let earlier = format!("floe agent: Floe {OWN_VERSION}\r\n{before}");
        assert!(
            !agent_started_in(earlier.as_bytes(), earlier.len() as u64),
            "a line from before the start"
        );
        let anew = format!("floe agent: Floe {OWN_VERSION}\n");
        assert!(
            agent_started_in(anew.as_bytes(), 10_000),
            "a log begun anew"
        );
        let other = format!("floe agent: Floe {OWN_VERSION}x\n");
        assert!(!agent_started_in(other.as_bytes(), 0), "another build");
    }

    #[test]
    fn the_helper_gets_the_users_server_name_and_the_servers_key() {
        let dir = temp_dir("conf");
        let known = dir.join(config::KNOWN_FILE);
        let key = proto::Identity::generate().unwrap().fingerprint();
        let pinned = config::with_key(SECRET, &key);
        let cfg = config::parse(&format!(
            "server = desk.lan:24901\nsecret = {pinned}\nname = laptop\n"
        ))
        .unwrap();
        let text = agent_text_of(&cfg, &known, Some("host".into())).unwrap();
        // Read back as the helper reads it: the same server and name, and
        // only that key.
        let back = config::parse(&text).unwrap();
        assert_eq!(back.server.as_deref(), Some("desk.lan:24901"));
        assert_eq!(back.name.as_deref(), Some("laptop"));
        assert_eq!(back.secret.as_deref(), Some(pinned.as_str()));

        // A secret alone: the key the client took on first use.
        let cfg = config::parse(&format!("server = desk.lan\nsecret = {SECRET}\n")).unwrap();
        let refused = agent_text_of(&cfg, &known, Some("host".into())).unwrap_err();
        assert_eq!(refused.code, NO_SERVER_KEY);
        proto::Trust::FirstUse(known.clone())
            .remember(SECRET, key)
            .unwrap();
        let text = agent_text_of(&cfg, &known, Some("host".into())).unwrap();
        let back = config::parse(&text).unwrap();
        assert_eq!(back.secret.as_deref(), Some(pinned.as_str()));
        // No name: the host name, as the user's client sends.
        assert_eq!(back.name.as_deref(), Some("host"));

        let cfg = config::parse(&format!("secret = {SECRET}\n")).unwrap();
        assert_eq!(
            agent_text_of(&cfg, &known, None).unwrap_err().code,
            NO_SETTINGS
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_servers_helper_is_given_the_role_alone() {
        let dir = temp_dir("server");
        let known = dir.join(config::KNOWN_FILE);
        for text in [
            "role = server\n".to_string(),
            format!("side = right\nsecret = {SECRET}\n"),
            "client.laptop.side = left\n".to_string(),
            // The role wins over a server named from before.
            format!("role = server\nserver = desk.lan\nsecret = {SECRET}\n"),
        ] {
            let cfg = config::parse(&text).unwrap();
            let given = agent_text_of(&cfg, &known, None).unwrap();
            let back = config::parse(&given).unwrap();
            assert_eq!(back.role.as_deref(), Some("server"), "{text}");
            assert_eq!(back.server, None, "{text}");
            assert_eq!(back.secret, None, "no secret for a server's helper: {text}");
        }
        // A client still needs its server, said or not.
        for text in [
            "role = client\n".to_string(),
            format!("role = client\nsecret = {SECRET}\n"),
            format!("secret = {SECRET}\n"),
        ] {
            let cfg = config::parse(&text).unwrap();
            assert_eq!(
                agent_text_of(&cfg, &known, None).unwrap_err().code,
                NO_SETTINGS,
                "{text}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_uac_prompt_is_announced_only_when_it_comes() {
        let dir = temp_dir("asking");
        let conf = dir.join("floe.conf");
        let key = proto::Identity::generate().unwrap().fingerprint();
        let pinned = config::with_key(SECRET, &key);
        let asked = std::cell::RefCell::new(Vec::new());
        let turn_on = |text: &str, answer: Result<(), Problem>| {
            std::fs::write(&conf, text).unwrap();
            asked.borrow_mut().clear();
            let r = on_asking(
                &conf,
                || asked.borrow_mut().push("asking"),
                || {
                    asked.borrow_mut().push("prompt");
                    answer
                },
            );
            (r, asked.borrow().clone())
        };
        // No server or no pairing string: no prompt, and nothing said of one.
        assert_eq!(turn_on("", Ok(())), (Err(Problem::NoSettings), vec![]));
        assert_eq!(
            turn_on(&format!("secret = {pinned}\n"), Ok(())),
            (Err(Problem::NoSettings), vec![])
        );
        // The server's key not known yet: no prompt either.
        assert_eq!(
            turn_on(&format!("server = desk.lan\nsecret = {SECRET}\n"), Ok(())),
            (Err(Problem::NoServerKey), vec![])
        );
        // Enough: said, then asked.
        let enough = format!("server = desk.lan\nsecret = {pinned}\n");
        assert_eq!(turn_on(&enough, Ok(())), (Ok(()), vec!["asking", "prompt"]));
        assert_eq!(
            turn_on(&enough, Err(Problem::Declined)),
            (Err(Problem::Declined), vec!["asking", "prompt"])
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn arguments_read_back_as_given_on_a_windows_command_line() {
        assert_eq!(quote_arg("install"), "install");
        assert_eq!(
            quote_arg(r"C:\Users\Kim Lee\AppData\Roaming\floe\floe.conf"),
            r#""C:\Users\Kim Lee\AppData\Roaming\floe\floe.conf""#
        );
        assert_eq!(quote_arg(r"C:\a b\"), r#""C:\a b\\""#);
        assert_eq!(quote_arg(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote_arg(r#"a\"b"#), r#""a\\\"b""#);
        assert_eq!(quote_arg(""), r#""""#);
    }

    #[test]
    fn a_clients_helper_and_floe_are_let_take_udp_by_rules_made_anew() {
        let helper = Path::new(r"C:\Program Files\Floe\floe.exe");
        let floe = Path::new(r"C:\Users\O'Neil\AppData\Local\floe\floe.exe");
        assert_eq!(
            helper_udp_rules(false, helper, Some(floe)),
            "Remove-NetFirewallRule -DisplayName 'Floe input helper (UDP)','Floe (UDP)' \
             -ErrorAction SilentlyContinue; \
             New-NetFirewallRule -DisplayName 'Floe input helper (UDP)' -Direction Inbound \
             -Program 'C:\\Program Files\\Floe\\floe.exe' -Protocol UDP -Profile Any \
             -Action Allow -ErrorAction Stop | Out-Null; \
             New-NetFirewallRule -DisplayName 'Floe (UDP)' -Direction Inbound \
             -Program 'C:\\Users\\O''Neil\\AppData\\Local\\floe\\floe.exe' -Protocol UDP \
             -Profile Any -Action Allow -ErrorAction Stop | Out-Null"
        );
        // The user's Floe not named: its rule is left as it is.
        assert_eq!(
            helper_udp_rules(false, helper, None),
            "Remove-NetFirewallRule -DisplayName 'Floe input helper (UDP)' \
             -ErrorAction SilentlyContinue; \
             New-NetFirewallRule -DisplayName 'Floe input helper (UDP)' -Direction Inbound \
             -Program 'C:\\Program Files\\Floe\\floe.exe' -Protocol UDP -Profile Any \
             -Action Allow -ErrorAction Stop | Out-Null"
        );
        // A server's helper takes nothing from the network: both go, and
        // that is done when neither is left, also when neither was there.
        assert_eq!(
            helper_udp_rules(true, helper, Some(floe)),
            "Remove-NetFirewallRule -DisplayName 'Floe input helper (UDP)','Floe (UDP)' \
             -ErrorAction SilentlyContinue; \
             if (Get-NetFirewallRule -DisplayName 'Floe input helper (UDP)','Floe (UDP)' \
             -ErrorAction SilentlyContinue) { exit 1 } else { exit 0 }"
        );
        assert_eq!(
            udp_rules_gone(&[HELPER_UDP_RULE]),
            "Remove-NetFirewallRule -DisplayName 'Floe input helper (UDP)' \
             -ErrorAction SilentlyContinue"
        );
    }

    #[test]
    fn the_users_floe_is_read_off_the_end_of_the_elevated_arguments() {
        let floe = r"C:\Users\Kim Lee\AppData\Local\floe\floe.exe";
        let args = ["install", "--from", "x.conf", "--program", floe];
        assert_eq!(
            split_program(&args),
            (&["install", "--from", "x.conf"][..], Some(floe))
        );
        let args = ["update", "--program", floe];
        assert_eq!(split_program(&args), (&["update"][..], Some(floe)));
        let args = ["update"];
        assert_eq!(split_program(&args), (&["update"][..], None));
        let args = ["uninstall", "--floe-too"];
        assert_eq!(split_program(&args), (&args[..], None));
        let args: [&str; 0] = [];
        assert_eq!(split_program(&args), (&args[..], None));
    }

    #[test]
    fn all_but_the_firewall_done_is_done_and_told() {
        assert_eq!(Problem::of_exit(NO_FIREWALL), Some(Problem::NoFirewall));
        assert!(went(&Ok(())));
        assert!(went(&Err(Problem::NoFirewall)));
        assert!(!went(&Err(Problem::Failed(FAILED))));
        assert!(!went(&Err(Problem::Declined)));
    }

    #[test]
    fn the_helpers_folder_is_for_system_and_administrators_alone() {
        let aces = DIR_SDDL
            .strip_prefix("O:BAD:P")
            .expect("owned by Administrators, nothing inherited");
        let granted: Vec<&str> = aces.trim_matches(['(', ')']).split(")(").collect();
        assert_eq!(granted, ["A;OICI;FA;;;SY", "A;OICI;FA;;;BA"]);
    }

    #[test]
    fn the_helper_notes_for_the_settings_window_that_the_server_knows_another_key() {
        let d = temp_dir("other-key");
        assert!(!other_key(&d));
        note_other_key(&d, false).unwrap();
        note_other_key(&d, true).unwrap();
        note_other_key(&d, true).unwrap();
        assert!(other_key(&d));
        assert_eq!(std::fs::read(d.join(OTHER_KEY_FILE)).unwrap(), b"");
        note_other_key(&d, false).unwrap();
        assert!(!other_key(&d));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_helpers_key_is_kept_only_from_a_folder_of_ours() {
        let key = || Ok(vec![7; 83]);
        assert_eq!(kept_key(true, key), Some(vec![7; 83]));
        assert_eq!(
            kept_key(false, || panic!("a user's folder is not read")),
            None
        );
        assert_eq!(kept_key(true, || Err(std::io::Error::other("none"))), None);
        assert_eq!(kept_key(true, || Ok(Vec::new())), None);
        let long = vec![0; HELPER_KEY_MOST as usize + 1];
        assert_eq!(kept_key(true, || Ok(long)), None);
    }

    #[test]
    fn the_helper_is_used_only_registered_and_with_a_folder_of_ours() {
        assert_eq!(unusable(true, || true), None);
        assert_eq!(unusable(true, || false), Some(BAD_FOLDER));
        assert_eq!(
            unusable(false, || panic!("no folder to look at")),
            Some(NOT_INSTALLED)
        );
        // Told without the log, which is not written then.
        for code in [NOT_INSTALLED, BAD_FOLDER] {
            let p = Problem::of_exit(code).unwrap();
            assert!(!matches!(p, Problem::Failed(_)), "{p:?}");
            assert!(!went(&Err(p.clone())));
            assert!(!p.to_string().contains(AGENT_LOG), "{p}");
        }
    }

    #[test]
    fn another_version_is_told_by_its_number_and_its_commit() {
        let own = env!("CARGO_PKG_VERSION");
        let commit = env!("FLOE_COMMIT");
        assert!(!other_version(&format!("{own} ({commit})")));
        assert!(!other_version(&format!("{own} ({commit})\n")));
        assert!(
            other_version(&format!("{own} ({commit}x)")),
            "another build"
        );
        assert!(other_version(own), "no commit");
        assert!(other_version("0.0.1 (abc1234)"));
        assert!(other_version(""));
        // Put in place of another build or an older version, not a newer.
        assert!(!behind(&format!("{own} ({commit})")));
        assert!(behind(&format!("{own} ({commit}x)")));
        assert!(behind("0.0.1 (abc1234)"));
        assert!(behind(""), "no version said");
        assert!(!behind("999.0.0 (abc1234)"));
        assert_eq!(Problem::of_exit(OK), None);
        assert_eq!(Problem::of_exit(CANCELLED), Some(Problem::Declined));
        assert_eq!(Problem::of_exit(NO_SERVER_KEY), Some(Problem::NoServerKey));
        assert_eq!(Problem::of_exit(USAGE), Some(Problem::Failed(USAGE)));
        assert!(Problem::NoServerKey.to_string().contains("connect"));
        assert!(Problem::Failed(FAILED).to_string().contains(AGENT_LOG));
    }

    #[test]
    fn the_settings_window_compares_the_version_the_helper_runs() {
        let dir = temp_dir("running");
        let found = || on_state(true, running_version(&dir), false, OWN_VERSION);
        // A helper from before Floe wrote it, or none started since the
        // program was put in place: whatever the version file says.
        std::fs::write(dir.join(VERSION_FILE), OWN_VERSION).unwrap();
        assert_eq!(found().version, None);
        assert_eq!(gap(true, &found()), Some(Gap::OtherVersion));
        assert!(behind_in(&found()));
        note_running(&dir).unwrap();
        assert_eq!(found().version.as_deref(), Some(OWN_VERSION));
        assert_eq!(gap(true, &found()), None);
        assert!(!behind_in(&found()));
        // Another build of this version runs, put in place by itself.
        let other = format!("{OWN_VERSION}x");
        std::fs::write(dir.join(VERSION_FILE), &other).unwrap();
        std::fs::write(dir.join(RUNNING_FILE), format!("{other}\r\n")).unwrap();
        assert_eq!(found().version, Some(other.clone()));
        assert_eq!(gap(true, &found()), Some(Gap::OtherVersion));
        // A Floe from before put its program in place of this one's: it
        // wrote the version file and not what runs.
        note_running(&dir).unwrap();
        assert_eq!(found().version, None, "what this helper wrote is stale");
        assert_eq!(gap(true, &found()), Some(Gap::OtherVersion));
        std::fs::write(dir.join(VERSION_FILE), OWN_VERSION).unwrap();
        std::fs::write(dir.join(RUNNING_FILE), " \n").unwrap();
        assert_eq!(found().version, None, "nothing said");
        // Stopped is told before the version.
        note_running(&dir).unwrap();
        let stopped = on_state(false, running_version(&dir), false, OWN_VERSION);
        assert_eq!(gap(true, &stopped), Some(Gap::Stopped));
        forget_running(&dir).unwrap();
        assert_eq!(gap(true, &found()), Some(Gap::OtherVersion));
        forget_running(&dir).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn floe_going_takes_its_server_rules_with_the_helper() {
        assert_eq!(uninstall_rules(false), [HELPER_UDP_RULE]);
        assert_eq!(
            uninstall_rules(true),
            [
                HELPER_UDP_RULE,
                FLOE_UDP_RULE,
                "Floe server (TCP)",
                "Floe server (UDP)"
            ]
        );
    }

    #[test]
    fn an_older_floe_puts_the_installed_one_in_place_of_the_helper() {
        use crate::install::Compared::*;
        let me = PathBuf::from(r"C:\Users\u\Downloads\floe.exe");
        let installed = PathBuf::from(r"C:\Users\u\AppData\Local\floe\floe.exe");
        assert_eq!(
            helper_program(Older, me.clone(), Some(installed.clone())),
            installed
        );
        assert_eq!(helper_program(Older, me.clone(), None), me);
        for c in [Newer, Same, NotInstalled, Managed, Installed] {
            assert_eq!(
                helper_program(c, me.clone(), Some(installed.clone())),
                me,
                "{c:?}"
            );
        }
        assert_eq!(
            helper_version(Older, Some("9.9.9 (abc1234)".into())),
            "9.9.9 (abc1234)"
        );
        assert_eq!(helper_version(Older, None), OWN_VERSION);
        assert_eq!(
            helper_version(Installed, Some("9.9.9 (abc1234)".into())),
            OWN_VERSION
        );
        // Running the installed version, the helper is not behind there.
        let s = on_state(
            true,
            Some("9.9.9 (abc1234)".into()),
            false,
            "9.9.9 (abc1234)",
        );
        assert!(!s.other_version, "{s:?}");
        let s = on_state(true, Some(OWN_VERSION.into()), false, "9.9.9 (abc1234)");
        assert!(s.other_version, "{s:?}");
    }
}
