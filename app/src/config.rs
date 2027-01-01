//! The settings file and how it combines with command line options.
//!
//! The file holds one `key = value` per line; `#` starts a comment, blank lines
//! are skipped. Every key is optional, and a command line option wins over the
//! same key in the file. Keys (the option of the same meaning in brackets):
//!
//! - `secret` (`--secret`, or `--secret-file` to read it from a file):
//!   pairing string, the same on the server and its clients: the
//!   secret, and when made on the server the fingerprint of its key after it
//! - `listen` (`--listen`): server address and port, default `0.0.0.0:24900`
//! - `side` (`--side`): where the client screen is: left, right, top, bottom
//! - `align` (`--align`): proportional (default), top, center, bottom
//! - `offset` (`--offset`): pixels the client screen is moved along the side
//! - `server_monitor` (`--server-monitor`): server monitor number to attach to
//! - `split` (`--split`): puts the server between the client's monitors,
//!   cut in two at the Nth place from the left (top) where no monitor is
//!   crossed: one part on each side of the server, the whole screen on
//!   `side` when they cannot be cut there (see `server::layout::Placement`)
//! - `server` (`--server`): the client's server, HOST[:PORT]
//! - `name` (`--name`): the client's name, sent to the server
//! - `notify`: `on` (default) or `off`, desktop notifications about file
//!   copies
//! - `max_copy_size`: the largest copy taken from the other computer, such
//!   as `64G` (K, M, G, T: binary units), or `off` (default): only the free
//!   space where it lands limits it
//! - `secure_desktop`: `on` (default) or `off`, the Windows input
//!   helper: on a client the input also reaches the lock screen and UAC
//!   prompts, on a server the cursor also goes over to a client while a
//!   window run as administrator is in front (see `service`)
//! - `update_check`: `on` (default) or `off`, a running server or client
//!   looks for a newer Floe now and then and tells of it (see
//!   `update_check`)
//! - `update_check_every`: how often it looks, as `1h`, `6h` (default),
//!   `1d` or `1w` (hours, days, weeks)
//! - `swap_control_command`: `on` or `off` (default), a macOS client posts
//!   the server's Ctrl keys as Command and its Windows (Command) keys as
//!   Control, so Ctrl+C and Ctrl+V copy and paste there
//! - `reverse_wheel`: `on` or `off` (default), a client turns the wheel
//!   the other way, up and down and left and right
//! - `cross`: how the cursor leaves the server's screen at an edge: `free`
//!   (default), `held`, only while `cross_keys` are held, or `hotkey`, not
//!   at all
//! - `cross_keys`: those keys, such as `ctrl` (default), `alt`, `shift`,
//!   `ctrl+shift` or `ctrl+space`
//! - `next_screen_hotkey`: takes the cursor to the next screen, such as
//!   `ctrl+alt+n`, or `off` (default)
//!
//! `side`, `align`, `offset`, `server_monitor` and `split` place one client
//! next to the server whatever its name. More clients are placed by name,
//! file only:
//!
//! - `client.NAME.side`: left, right, top or bottom of the screen it is next to
//! - `client.NAME.of`: that screen, `server` (default) or another client's NAME
//! - `client.NAME.align`, `client.NAME.offset`: as `align` and `offset`
//! - `client.NAME.server_monitor`: as `server_monitor`, next to the server only
//! - `client.NAME.split`: as `split`, next to the server only
//!
//! A client whose name is not placed takes the place `side` gives, if any.
//!
//! The keys above are the layout in use. Other layouts are kept as
//! profiles in [`PROFILES_FILE`] beside the settings file, which only the
//! settings window reads, in the same `key = value` lines:
//!
//! - `profile`: the name of the profile in use, `default` when not given
//! - `profile.NAME.KEY`: a layout key of profile NAME, such as
//!   `profile.NAME.side` or `profile.NAME.client.LAPTOP.side`
//!
//! The settings window takes a profile in use by writing its keys as the
//! layout keys, and keeps the one it leaves under `profile.NAME.`. So the
//! settings file stays one a Floe 0.1 reads. A settings file with profile
//! keys, as a development build wrote them, is still read, and its profile
//! lines are moved to [`PROFILES_FILE`] as it is ([`load`]).
//! An unknown key, a key given twice or a bad value stops the program with
//! the line number.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clip::files::list::composed;
use proto::{FINGERPRINT_TEXT_LEN, Fingerprint, Identity, Trust};
use server::{Align, Placement, Side};

/// Where a server keeps its key, beside the settings file.
pub const KEY_FILE: &str = "server.key";
/// Where a client notes the servers it took on first use, beside the
/// settings file.
pub const KNOWN_FILE: &str = "known_servers";
/// Where a server notes the input helpers of its Windows clients
/// (`proto::HelperPins`), beside the settings file.
pub const HELPERS_FILE: &str = "known_helpers";
/// Where the settings window keeps the profiles of screen layouts, beside
/// the settings file: the name of the one in use and the layouts of the
/// others.
pub const PROFILES_FILE: &str = "profiles.conf";

/// Why a value, a setting or the settings file is refused. Said in English
/// by [`std::fmt::Display`], as the command line shows it; the settings
/// window says it in its own language. What the system or a parser said
/// is kept as it said it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A secret not made by `floe pair`.
    WeakSecret,
    /// Not a size such as 64G, or off.
    NotASize(String),
    /// A size of 0.
    ZeroSize,
    /// A size past 2^64 bytes.
    SizeTooLarge(String),
    /// Not an address with a port: the value and what reading it said.
    NotAddress(String, String),
    /// Not a whole number: the value and what reading it said.
    NotNumber(String, String),
    /// Not left, right, top or bottom.
    BadSide(String),
    /// Not proportional, top, center or bottom.
    BadAlign(String),
    /// A server address with a space in it.
    NotHostPort(String),
    /// A role other than server or client.
    BadRole(String),
    /// A language that is not one of the window's.
    BadLanguage(String),
    /// A theme other than system, light or dark.
    BadTheme(String),
    /// A notify value other than on or off.
    BadNotify(String),
    /// A secure_desktop value other than on or off.
    BadSecureDesktop(String),
    /// `cross`.
    BadCross(String),
    /// `cross_keys`.
    BadCrossKeys(String),
    /// `next_screen_hotkey`.
    BadHotkey(String),
    /// A value other than on or off.
    NotOnOff(String),
    /// Not a time such as `6h`, `1d` or `1w`.
    NotAnEvery(String),
    /// `client_monitor`, not taken yet.
    ClientMonitor,
    UnknownKey(String),
    /// A client name that is not letters, digits and [`NAME_PUNCT`].
    BadName(String),
    /// A profile name that [`profile_name_ok`] refuses.
    BadProfileName(String),
    /// `server` as a client name.
    ServerName,
    /// A line without `=`: the key it starts with, if it is one. Nothing
    /// else of the line is kept: it may be the secret, and errors are logged.
    NoEquals(Option<String>),
    /// A key set on line `first` already.
    SetTwice {
        key: String,
        first: usize,
    },
    /// A key without a value.
    NoValue(String),
    /// What is wrong on line `.0` (from 1).
    Line(usize, Box<Error>),
    /// What is wrong with key or option `.0`.
    Key(String, Box<Error>),
    /// What is wrong in the settings file at `.0`.
    File(PathBuf, Box<Error>),
    /// The file at `.0` could not be read: what the system said.
    Read(PathBuf, String),
    /// The file at `.0` could not be written: what the system said.
    Write(PathBuf, String),
    /// The server's key at `.0` could not be read or made: what the system
    /// said.
    KeyFile(PathBuf, String),
    /// No settings folder to keep the server's key in.
    NoKeyFolder,
    /// The pairing string names the key `named`, the server's is `ours`.
    OtherKey {
        named: String,
        ours: String,
    },
    /// No secret; the settings file at the path could hold it.
    NoSecret(Option<PathBuf>),
    /// No client screen is placed; the settings file at the path could
    /// place one.
    NoSide(Option<PathBuf>),
    /// `align`, `offset`, `server_monitor` or `split` without `side`.
    NeedsSide(Option<PathBuf>),
    /// A split other than 1 to [`SPLIT_MAX`].
    BadSplit(String),
    /// `client.NAME.*` keys without `client.NAME.side`.
    NoClientSide(String),
    /// An offset with proportional align.
    OffsetNeedsAlign,
    /// The client screens do not hold together.
    Layout(server::layout::PlanError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::WeakSecret => f.write_str(WEAK_SECRET),
            Error::NotASize(t) => write!(f, "{t:?} is not a size such as 64G, or off"),
            Error::ZeroSize => f.write_str("0 takes nothing; use off for no limit"),
            Error::SizeTooLarge(t) => write!(f, "{t:?} is too large"),
            Error::NotAddress(v, why) | Error::NotNumber(v, why) => write!(f, "{v:?}: {why}"),
            Error::BadSide(v) => write!(f, "unknown side {v:?}, expected left/right/top/bottom"),
            Error::BadAlign(v) => write!(
                f,
                "unknown align {v:?}, expected proportional/top/center/bottom"
            ),
            Error::NotHostPort(v) => write!(f, "{v:?} is not HOST[:PORT]"),
            Error::BadRole(v) => write!(f, "role: {v:?} is not server or client"),
            Error::BadLanguage(v) => write!(
                f,
                "language: {v:?} is not one of system, en, ko, ja, zh-CN, zh-TW, de, fr, es"
            ),
            Error::BadTheme(v) => write!(f, "theme: {v:?} is not system, light or dark"),
            Error::BadNotify(v) => write!(f, "notify: {v:?} is not on or off"),
            Error::BadSecureDesktop(v) => write!(f, "secure_desktop: {v:?} is not on or off"),
            Error::BadCross(v) => write!(f, "cross: {v:?} is not free, held or hotkey"),
            Error::BadCrossKeys(v) => write!(
                f,
                "cross_keys: {v:?} is not a key combination such as ctrl or ctrl+shift"
            ),
            Error::BadHotkey(v) => write!(
                f,
                "next_screen_hotkey: {v:?} is not off or a hotkey such as ctrl+alt+n"
            ),
            Error::NotOnOff(v) => write!(f, "{v:?} is not on or off"),
            Error::NotAnEvery(v) => write!(f, "{v:?} is not a time such as 6h, 1d or 1w"),
            Error::ClientMonitor => f.write_str("client_monitor is not supported yet"),
            Error::UnknownKey(k) => write!(f, "unknown key {k:?}"),
            Error::BadName(n) => {
                write!(f, "client name {n:?}: use letters, digits, '-', '_' or '.'")
            }
            Error::ServerName => f.write_str("\"server\" cannot be a client name"),
            Error::BadProfileName(n) => write!(
                f,
                "profile name {n:?}: at most {NAME_MAX} characters, without '.', '#', '=' \
                 or a space at either end"
            ),
            Error::NoEquals(Some(k)) => {
                write!(f, "expected `key = value`, but {k:?} has no `=` after it")
            }
            Error::NoEquals(None) => f.write_str("expected `key = value`"),
            Error::SetTwice { key, first } => {
                write!(f, "{key} is already set on line {first}")
            }
            Error::NoValue(k) => write!(f, "{k} has no value"),
            Error::Line(n, e) => write!(f, "line {n}: {e}"),
            Error::Key(k, e) => write!(f, "{k}: {e}"),
            Error::File(p, e) => write!(f, "{}: {e}", p.display()),
            Error::Read(p, e) | Error::Write(p, e) | Error::KeyFile(p, e) => {
                write!(f, "{}: {e}", p.display())
            }
            Error::NoKeyFolder => f.write_str(
                "no settings folder to keep the server's key in: set HOME (APPDATA on Windows)",
            ),
            Error::OtherKey { named, ours } => write!(
                f,
                "secret: this pairing string names the key {named}, and this server's is {ours}: \
                 it was made on another computer, or before this server's key was made anew. \
                 Press New in this server's settings window (or run `floe pair --save` here) \
                 and paste the new one on each client"
            ),
            Error::NoSecret(p) => write!(
                f,
                "--secret is required{} (make one with `floe pair --save`)",
                or_in("secret", p.as_deref())
            ),
            Error::NoSide(p) => write!(f, "--side is required{}", or_in("side", p.as_deref())),
            Error::NeedsSide(p) => write!(
                f,
                "align, offset, server_monitor and split need --side{}",
                or_in("side", p.as_deref())
            ),
            Error::BadSplit(v) => write!(f, "split {v:?} is not a number from 1 to {SPLIT_MAX}"),
            Error::NoClientSide(n) => write!(f, "client.{n}.side is required"),
            Error::OffsetNeedsAlign => f.write_str("offset needs align = top, center or bottom"),
            Error::Layout(e) => write!(f, "{e}"),
        }
    }
}

/// For the command line, which says errors as text.
impl From<Error> for String {
    fn from(e: Error) -> String {
        e.to_string()
    }
}

/// Settings read from the file or the command line; `None` = not given.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    pub secret: Option<String>,
    pub listen: Option<SocketAddr>,
    pub side: Option<Side>,
    pub align: Option<Align>,
    pub offset: Option<i32>,
    pub server_monitor: Option<usize>,
    pub split: Option<u8>,
    pub server: Option<String>,
    pub name: Option<String>,
    /// Language of the settings window: a `Lang` code; none for the system's.
    pub language: Option<String>,
    /// Look of the settings and info windows: `light` or `dark`; none
    /// follows the system.
    pub theme: Option<String>,
    /// `server` or `client`, as the settings window last saved it.
    pub role: Option<String>,
    /// Desktop notifications about file copies; `None` = on.
    pub notify: Option<bool>,
    /// Largest copy received, in bytes; `None` = off.
    pub max_copy_size: Option<u64>,
    /// The Windows input helper (client or server); `None` = on.
    pub secure_desktop: Option<bool>,
    /// Looking for a newer Floe while running; `None` = on.
    pub update_check: Option<bool>,
    /// How often, in hours; `None` = [`UPDATE_EVERY_HOURS`].
    pub update_check_every: Option<u32>,
    /// A macOS client swaps Control and Command; `None` = off.
    pub swap_control_command: Option<bool>,
    /// A client turns the wheel the other way; `None` = off.
    pub reverse_wheel: Option<bool>,
    /// How the cursor leaves the server's screen at an edge; `None` = free.
    pub cross: Option<CrossMode>,
    /// The keys held for [`CrossMode::Held`]; `None` = [`CROSS_KEYS`].
    pub cross_keys: Option<proto::Combo>,
    /// Takes the cursor to the next screen; `None` = off.
    pub next_screen_hotkey: Option<proto::Combo>,
    /// `client.NAME.*` keys, in the order each name first appears.
    pub clients: Vec<ClientKeys>,
    /// The name of the profile in use; `None` = [`DEFAULT_PROFILE`].
    pub profile: Option<String>,
    /// `profile.NAME.*` keys, in the order each name first appears.
    pub profiles: Vec<ProfileKeys>,
}

/// The `cross` key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CrossMode {
    #[default]
    Free,
    Held,
    Hotkey,
}

impl CrossMode {
    pub const ALL: [CrossMode; 3] = [CrossMode::Free, CrossMode::Held, CrossMode::Hotkey];

    pub fn as_str(self) -> &'static str {
        match self {
            CrossMode::Free => "free",
            CrossMode::Held => "held",
            CrossMode::Hotkey => "hotkey",
        }
    }
}

/// What `cross_keys` is when not given: Ctrl.
pub const CROSS_KEYS: proto::Combo = proto::Combo {
    mods: proto::Mods::CTRL,
    key: None,
};

/// The `profile.NAME.*` keys of one name: the layout keys after
/// `profile.NAME.`, read as the same keys of the file are.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProfileKeys {
    pub name: String,
    pub layout: Config,
}

/// The name of the profile in use when `profile` is not given.
pub const DEFAULT_PROFILE: &str = "default";

/// The `client.NAME.*` keys of one name; `None` = not given.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClientKeys {
    pub name: String,
    pub side: Option<Side>,
    pub of: Option<String>,
    pub align: Option<Align>,
    pub offset: Option<i32>,
    pub server_monitor: Option<usize>,
    pub split: Option<u8>,
}

/// The largest `split`: one place fewer than the monitors a client lists.
pub const SPLIT_MAX: u8 = proto::MAX_MONITORS as u8 - 1;

/// The most characters of a client name the settings window takes new: as
/// many as error texts and notifications show of a name the peer chose. A
/// longer one written before there was a limit still reads.
pub const NAME_MAX: usize = 64;

/// Characters a client name may have besides letters and digits.
const NAME_PUNCT: &[char] = &['-', '_', '.'];

/// Whether `name` is made as a client name must be: letters or digits of
/// any script, `-`, `_` or `.`, at least one. No space, control or direction
/// character, `#` or `=`, so it stays one word in a `client.NAME.side` line.
/// The settings file checks names with it.
pub fn name_chars_ok(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || NAME_PUNCT.contains(&c))
}

/// Whether the settings window takes `name` as a new client name:
/// [`name_chars_ok`] and at most [`NAME_MAX`] characters.
pub fn name_ok(name: &str) -> bool {
    name_chars_ok(name) && name.chars().count() <= NAME_MAX
}

/// Whether `name` can be a profile name: up to [`NAME_MAX`] characters,
/// none of them `.`, `#`, `=` or a control character, and no space at
/// either end, so it stays whole in a `profile.NAME.side` line.
pub fn profile_name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= NAME_MAX
        && !name
            .chars()
            .any(|c| c.is_control() || ['.', '#', '='].contains(&c))
}

fn check_profile_name(name: &str) -> Result<(), Error> {
    if profile_name_ok(name) {
        Ok(())
    } else {
        Err(Error::BadProfileName(name.to_string()))
    }
}

/// Whether `name` is the server's own, which no client can have.
pub fn is_server_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("server")
}

fn check_name(name: &str) -> Result<(), Error> {
    if !name_chars_ok(name) {
        return Err(Error::BadName(name.to_string()));
    }
    if is_server_name(name) {
        return Err(Error::ServerName);
    }
    Ok(())
}

/// The option that names the file the secret is read from ([`secret_of`]).
const SECRET_FILE: &str = "--secret-file";

pub const SERVER_OPTIONS: &[&str] = &[
    "--secret",
    SECRET_FILE,
    "--side",
    "--align",
    "--offset",
    "--server-monitor",
    "--listen",
];
pub const CLIENT_OPTIONS: &[&str] = &["--server", "--secret", SECRET_FILE, "--name"];

/// Where the settings file is: `%APPDATA%\floe\floe.conf` on Windows,
/// `$XDG_CONFIG_HOME/floe/floe.conf` or `~/.config/floe/floe.conf` elsewhere.
pub fn path() -> Option<PathBuf> {
    path_from(cfg!(windows), |k| std::env::var_os(k))
}

fn path_from(windows: bool, var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let set = |k: &str| var(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let dir = if windows {
        set("APPDATA")?
    } else {
        match set("XDG_CONFIG_HOME").filter(|p| p.is_absolute()) {
            Some(p) => p,
            None => set("HOME")?.join(".config"),
        }
    };
    Some(dir.join("floe").join("floe.conf"))
}

/// Checks that `s` is written as `floe pair` writes a pairing string: six
/// groups of five letters from [`crate::ALPHABET`] joined by `-`, about 148
/// random bits, then, when made on a server, `-` and the fingerprint of its
/// key (five groups more). Nothing else is taken: the handshake (a PAKE)
/// gives no offline guess, but a secret a person made up could still be
/// tried online, one connection per guess.
/// Whether `s` reads as a whole server address: an IPv4 address with its
/// four parts, an IPv6 one (in brackets when a port follows), or a host
/// name, each with an optional `:PORT` (1-65535). A half typed one
/// (`10.10.`, `10.0.0`, `host.`, `host:`) is not: saved, it would leave a
/// client with nothing to reach.
pub fn server_address_ok(s: &str) -> bool {
    let s = s.trim();
    if s.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    if let Ok(a) = s.parse::<std::net::SocketAddr>() {
        return a.port() != 0;
    }
    let host = match s.rsplit_once(':') {
        Some((h, p)) => match p.parse::<u16>() {
            Ok(n) if n != 0 => h,
            _ => return false,
        },
        None => s,
    };
    host_name_ok(host)
}

/// A host name: dot separated labels of letters, digits, `-` and `_`, none
/// empty or longer than 63, none starting or ending with `-`; not all
/// numbers (that would be a part of an IPv4 address).
fn host_name_ok(h: &str) -> bool {
    if h.is_empty() || h.len() > 253 {
        return false;
    }
    let labels: Vec<&str> = h.split('.').collect();
    let well_formed = labels.iter().all(|l| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.chars()
                .all(|c| c.is_alphanumeric() || c == '-' || c == '_')
    });
    well_formed && !labels.iter().all(|l| l.chars().all(|c| c.is_ascii_digit()))
}

pub fn check_secret(s: &str) -> Result<(), Error> {
    let (secret, key) = split_pairing(s);
    if key.is_err() {
        return Err(Error::WeakSecret);
    }
    let letters = &crate::ALPHABET[..crate::ALPHABET.len() - 1];
    let groups: Vec<&str> = secret.split('-').collect();
    let made_by_pair = groups.len() == crate::SECRET_GROUPS
        && groups
            .iter()
            .all(|g| g.len() == crate::SECRET_GROUP_LEN && g.bytes().all(|b| letters.contains(&b)));
    if made_by_pair {
        Ok(())
    } else {
        Err(Error::WeakSecret)
    }
}

/// The length of the secret part of a pairing string.
const SECRET_TEXT_LEN: usize = crate::SECRET_GROUPS * (crate::SECRET_GROUP_LEN + 1) - 1;

/// A pairing string's secret and, when it names one, the fingerprint of the
/// server's key; `Err` when it is as long as one with a fingerprint but the
/// end is not one. Only the secret goes into the PAKE.
pub fn split_pairing(s: &str) -> (&str, Result<Option<Fingerprint>, String>) {
    if s.len() != SECRET_TEXT_LEN + 1 + FINGERPRINT_TEXT_LEN || !s.is_char_boundary(SECRET_TEXT_LEN)
    {
        return (s, Ok(None));
    }
    let (secret, rest) = s.split_at(SECRET_TEXT_LEN);
    match rest.strip_prefix('-') {
        Some(fp) => (secret, fp.parse().map(Some)),
        None => (s, Ok(None)),
    }
}

/// The pairing string a server gives out: the secret of `pairing` (with or
/// without a fingerprint) and the fingerprint of its key `key`.
pub fn with_key(pairing: &str, key: &Fingerprint) -> String {
    format!("{}-{key}", split_pairing(pairing).0)
}

/// The key of the server whose settings file is at `path`, made the first
/// time and kept beside it.
pub fn server_identity(path: Option<&Path>) -> Result<Arc<Identity>, Error> {
    let path = path.ok_or(Error::NoKeyFolder)?.with_file_name(KEY_FILE);
    Identity::load_or_create(&path)
        .map(Arc::new)
        .map_err(|e| Error::KeyFile(path, e.to_string()))
}

/// Why a secret is refused.
const WEAK_SECRET: &str = "not a secret made by `floe pair`: on the server run `floe pair --save` \
     or press New in the settings window, and paste the new one on each client \
     (a secret a person made up can be guessed from a recorded connection)";

impl Config {
    /// Sets `key` (a file key) from `value`, checking the value.
    fn set(&mut self, key: &str, value: &str) -> Result<(), Error> {
        match key {
            "secret" => {
                check_secret(value)?;
                self.secret = Some(value.to_string());
            }
            "listen" => {
                self.listen = Some(
                    value
                        .parse()
                        .map_err(|e| Error::NotAddress(value.into(), format!("{e}")))?,
                )
            }
            "side" => self.side = Some(parse_side(value)?),
            "align" => self.align = Some(parse_align(value)?),
            "offset" => self.offset = Some(parse_number(value)?),
            "server_monitor" => self.server_monitor = Some(parse_number(value)?),
            "split" => self.split = Some(parse_split(value)?),
            "server" => {
                if value.chars().any(char::is_whitespace) {
                    return Err(Error::NotHostPort(value.to_string()));
                }
                self.server = Some(value.to_string());
            }
            "name" => self.name = Some(composed(value)),
            "role" => {
                if value != "server" && value != "client" {
                    return Err(Error::BadRole(value.to_string()));
                }
                self.role = Some(value.to_string());
            }
            "language" => {
                if crate::i18n::Lang::from_code(value).is_none() && value != "system" {
                    return Err(Error::BadLanguage(value.to_string()));
                }
                self.language = (value != "system").then(|| value.to_string());
            }
            "theme" => {
                if !["system", "light", "dark"].contains(&value) {
                    return Err(Error::BadTheme(value.to_string()));
                }
                self.theme = (value != "system").then(|| value.to_string());
            }
            "notify" => {
                self.notify = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(Error::BadNotify(value.to_string())),
                })
            }
            "secure_desktop" => {
                self.secure_desktop = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => return Err(Error::BadSecureDesktop(value.to_string())),
                })
            }
            "max_copy_size" => {
                self.max_copy_size =
                    parse_size(value).map_err(|e| Error::Key(key.into(), Box::new(e)))?
            }
            "update_check" => {
                self.update_check = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => {
                        return Err(Error::Key(
                            key.into(),
                            Box::new(Error::NotOnOff(value.to_string())),
                        ));
                    }
                })
            }
            "update_check_every" => {
                self.update_check_every =
                    Some(parse_every(value).map_err(|e| Error::Key(key.into(), Box::new(e)))?)
            }
            "swap_control_command" => {
                self.swap_control_command = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => {
                        return Err(Error::Key(
                            key.into(),
                            Box::new(Error::NotOnOff(value.to_string())),
                        ));
                    }
                })
            }
            "reverse_wheel" => {
                self.reverse_wheel = Some(match value {
                    "on" => true,
                    "off" => false,
                    _ => {
                        return Err(Error::Key(
                            key.into(),
                            Box::new(Error::NotOnOff(value.to_string())),
                        ));
                    }
                })
            }
            "cross" => {
                self.cross = Some(
                    CrossMode::ALL
                        .into_iter()
                        .find(|m| m.as_str() == value)
                        .ok_or_else(|| Error::BadCross(value.to_string()))?,
                )
            }
            "cross_keys" => {
                self.cross_keys = Some(
                    value
                        .parse()
                        .ok()
                        .filter(|c: &proto::Combo| c.can_be_held())
                        .ok_or_else(|| Error::BadCrossKeys(value.to_string()))?,
                )
            }
            "next_screen_hotkey" => {
                self.next_screen_hotkey = match value {
                    "off" => None,
                    _ => Some(
                        value
                            .parse()
                            .ok()
                            .filter(|c: &proto::Combo| c.can_be_hotkey())
                            .ok_or_else(|| Error::BadHotkey(value.to_string()))?,
                    ),
                }
            }
            "client_monitor" => return Err(Error::ClientMonitor),
            "profile" => {
                let name = composed(value);
                check_profile_name(&name)?;
                self.profile = Some(name);
            }
            _ => {
                if let Some((name, rest)) = key
                    .strip_prefix("profile.")
                    .and_then(|rest| rest.split_once('.'))
                {
                    return self.set_profile(name, rest, value);
                }
                match key
                    .strip_prefix("client.")
                    .and_then(|rest| rest.rsplit_once('.'))
                {
                    Some((name, prop)) => self.set_client(name, prop, value)?,
                    None => return Err(Error::UnknownKey(key.to_string())),
                }
            }
        }
        Ok(())
    }

    /// Sets layout key `key` of profile `name` (`profile.NAME.KEY`).
    /// Names are taken in NFC, as the settings window saves them.
    fn set_profile(&mut self, name: &str, key: &str, value: &str) -> Result<(), Error> {
        let name = composed(name);
        check_profile_name(&name)?;
        let layout_key = ["side", "align", "offset", "server_monitor", "split"].contains(&key)
            || key.starts_with("client.");
        if !layout_key {
            return Err(Error::UnknownKey(format!("profile.{name}.{key}")));
        }
        let i = match self.profiles.iter().position(|p| p.name == name) {
            Some(i) => i,
            None => {
                self.profiles.push(ProfileKeys {
                    name,
                    ..ProfileKeys::default()
                });
                self.profiles.len() - 1
            }
        };
        self.profiles[i].layout.set(key, value)
    }

    /// Sets the `client.NAME.PROP` key. Names are taken in NFC, as the
    /// settings window saves them.
    fn set_client(&mut self, name: &str, prop: &str, value: &str) -> Result<(), Error> {
        let name = composed(name);
        let name = name.as_str();
        check_name(name)?;
        let i = match self.clients.iter().position(|c| c.name == name) {
            Some(i) => i,
            None => {
                self.clients.push(ClientKeys {
                    name: name.to_string(),
                    ..ClientKeys::default()
                });
                self.clients.len() - 1
            }
        };
        let c = &mut self.clients[i];
        match prop {
            "side" => c.side = Some(parse_side(value)?),
            "of" => {
                let value = composed(value);
                if !value.eq_ignore_ascii_case("server") {
                    check_name(&value)?;
                }
                c.of = Some(value);
            }
            "align" => c.align = Some(parse_align(value)?),
            "offset" => c.offset = Some(parse_number(value)?),
            "server_monitor" => c.server_monitor = Some(parse_number(value)?),
            "split" => c.split = Some(parse_split(value)?),
            _ => return Err(Error::UnknownKey(format!("client.{name}.{prop}"))),
        }
        Ok(())
    }

    /// Settings from command line `--key value` pairs.
    pub fn from_options(opts: &[(&str, &str)]) -> Result<Self, Error> {
        let mut cfg = Config::default();
        for (opt, value) in opts {
            if *opt == SECRET_FILE {
                secret_of(value)
                    .map_err(|e| Error::Read(value.into(), e.to_string()))
                    .and_then(|s| cfg.set("secret", &s))
                    .map_err(|e| Error::Key(opt.to_string(), Box::new(e)))?;
                continue;
            }
            let key = opt.trim_start_matches("--").replace('-', "_");
            cfg.set(&key, value)
                .map_err(|e| Error::Key(opt.to_string(), Box::new(e)))?;
        }
        Ok(cfg)
    }

    /// Each setting of `self`, or of `under` where `self` has none.
    pub fn over(self, under: Config) -> Config {
        Config {
            secret: self.secret.or(under.secret),
            listen: self.listen.or(under.listen),
            side: self.side.or(under.side),
            align: self.align.or(under.align),
            offset: self.offset.or(under.offset),
            server_monitor: self.server_monitor.or(under.server_monitor),
            split: self.split.or(under.split),
            server: self.server.or(under.server),
            name: self.name.or(under.name),
            language: self.language.or(under.language),
            theme: self.theme.or(under.theme),
            role: self.role.or(under.role),
            notify: self.notify.or(under.notify),
            max_copy_size: self.max_copy_size.or(under.max_copy_size),
            secure_desktop: self.secure_desktop.or(under.secure_desktop),
            update_check: self.update_check.or(under.update_check),
            update_check_every: self.update_check_every.or(under.update_check_every),
            swap_control_command: self.swap_control_command.or(under.swap_control_command),
            reverse_wheel: self.reverse_wheel.or(under.reverse_wheel),
            cross: self.cross.or(under.cross),
            cross_keys: self.cross_keys.or(under.cross_keys),
            next_screen_hotkey: self.next_screen_hotkey.or(under.next_screen_hotkey),
            clients: if self.clients.is_empty() {
                under.clients
            } else {
                self.clients
            },
            profile: self.profile.or(under.profile),
            profiles: if self.profiles.is_empty() {
                under.profiles
            } else {
                self.profiles
            },
        }
    }

    /// How the cursor goes from screen to screen on a server.
    pub fn crossing(&self) -> proto::Crossing {
        proto::Crossing {
            cross: match self.cross.unwrap_or_default() {
                CrossMode::Free => proto::Cross::Free,
                CrossMode::Held => proto::Cross::Held(self.cross_keys.unwrap_or(CROSS_KEYS)),
                CrossMode::Hotkey => proto::Cross::HotkeyOnly,
            },
            next_screen: self.next_screen_hotkey,
        }
    }

    /// Whether a server or client running with these settings has to run
    /// again to take `after`, which cuts off the file copies going. Not for
    /// the language, the notifications, the largest copy received,
    /// Control and Command swapped and the wheel turned the other way,
    /// which it takes as it goes (`notify::apply_settings`), nor for the theme,
    /// which only the windows read, nor for the input helper, which the
    /// settings window turns on or off: the rest
    /// is read only as it starts ([`ReadAtStart`]).
    pub fn reruns(&self, after: &Config) -> bool {
        ReadAtStart::of(self) != ReadAtStart::of(after)
    }
}

/// The secrets read for `--secret-file`, by the path given: the options are
/// read again as the server or client runs again, and the standard input or
/// a pipe gives its secret only once.
static SECRETS_READ: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

/// The secret in the file at `path`, or on the standard input for `-`.
fn secret_of(path: &str) -> io::Result<String> {
    let mut read = SECRETS_READ.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = read.iter().find(|(p, _)| p == path) {
        return Ok(s.clone());
    }
    let secret = if path == "-" {
        first_line(io::stdin().lock())?
    } else {
        first_line(io::BufReader::new(fs::File::open(path)?))?
    };
    read.push((path.to_string(), secret.clone()));
    Ok(secret)
}

/// The first line of `from`, without the space around it: a file `floe pair`
/// wrote ends in a line break, and a secret typed ends with Enter.
fn first_line(from: impl io::BufRead) -> io::Result<String> {
    /// Far past any secret, so that a wrong file is not read whole.
    const MOST: u64 = 4096;
    let mut line = String::new();
    io::BufRead::read_line(&mut io::Read::take(from, MOST), &mut line)?;
    Ok(without_bom(&line).trim().to_string())
}

/// `args` to start this program again with, and the secret to write to its
/// standard input: a `--secret-file` read here may give nothing a second time
/// ([`SECRETS_READ`]), so the new process takes the secret from this one.
pub fn secret_to_stdin(mut args: Vec<String>) -> (Vec<String>, Option<String>) {
    let read = SECRETS_READ.lock().unwrap_or_else(|e| e.into_inner());
    let mut secret = None;
    // Options and their values take turns.
    for pair in args.chunks_mut(2) {
        if let [opt, path] = pair
            && opt == SECRET_FILE
            && let Some((_, s)) = read.iter().find(|(p, _)| p == path)
        {
            *path = "-".into();
            secret = Some(s.clone());
        }
    }
    (args, secret)
}

/// What a server or client takes of the settings only as it starts, with
/// the defaults it takes for those not given: the same for settings that
/// are written another way (as the settings window writes them out) but
/// mean the same. Not the role: another one starts the other program.
#[derive(PartialEq)]
struct ReadAtStart<'a> {
    secret: Option<&'a str>,
    listen: SocketAddr,
    /// The screen layout, or why the server refuses it.
    layout: Result<Vec<Placement>, Error>,
    server: Option<&'a str>,
    name: Option<&'a str>,
}

impl ReadAtStart<'_> {
    fn of(c: &Config) -> ReadAtStart<'_> {
        ReadAtStart {
            secret: c.secret.as_deref(),
            listen: c.listen.unwrap_or_else(default_listen),
            layout: placements(c, None),
            server: c.server.as_deref(),
            name: c.name.as_deref(),
        }
    }
}

/// The address a server listens on when none is set.
fn default_listen() -> SocketAddr {
    SocketAddr::from(([0, 0, 0, 0], proto::DEFAULT_PORT))
}

fn parse_side(v: &str) -> Result<Side, Error> {
    v.parse().map_err(|_| Error::BadSide(v.to_string()))
}

fn parse_align(v: &str) -> Result<Align, Error> {
    v.parse().map_err(|_| Error::BadAlign(v.to_string()))
}

fn parse_split(v: &str) -> Result<u8, Error> {
    v.parse::<u8>()
        .ok()
        .filter(|n| (1..=SPLIT_MAX).contains(n))
        .ok_or_else(|| Error::BadSplit(v.to_string()))
}

fn parse_number<T: std::str::FromStr>(v: &str) -> Result<T, Error>
where
    T::Err: std::fmt::Display,
{
    v.parse::<T>()
        .map_err(|e| Error::NotNumber(v.to_string(), e.to_string()))
}

/// A size as `max_copy_size` takes it: bytes, or a number with K, M, G or
/// T (powers of 1024; `GB`, `GiB` and lower case read the same); `off`
/// gives `None`.
pub fn parse_size(text: &str) -> Result<Option<u64>, Error> {
    let t = text.trim();
    if t.eq_ignore_ascii_case("off") {
        return Ok(None);
    }
    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
    let (num, unit) = t.split_at(digits);
    let unit = unit.trim().to_ascii_uppercase();
    let shift = match unit.trim_end_matches("IB").trim_end_matches('B') {
        "" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        _ => return Err(Error::NotASize(text.to_string())),
    };
    let n: u64 = num.parse().map_err(|_| Error::NotASize(text.to_string()))?;
    if n == 0 {
        return Err(Error::ZeroSize);
    }
    n.checked_mul(1u64 << shift)
        .map(Some)
        .ok_or_else(|| Error::SizeTooLarge(text.to_string()))
}

/// How often a running server or client looks for a newer Floe when
/// `update_check_every` is not set: every 6 hours.
pub const UPDATE_EVERY_HOURS: u32 = 6;

/// A time as `update_check_every` takes it, in hours: a whole number with
/// `h`, `d` or `w` (hours, days, weeks), an hour at least and a year at
/// most.
pub fn parse_every(text: &str) -> Result<u32, Error> {
    let t = text.trim().to_ascii_lowercase();
    let bad = || Error::NotAnEvery(text.to_string());
    let (num, hours) = match t.char_indices().last() {
        Some((i, 'h')) => (&t[..i], 1),
        Some((i, 'd')) => (&t[..i], 24),
        Some((i, 'w')) => (&t[..i], 24 * 7),
        _ => return Err(bad()),
    };
    let n: u32 = num.trim().parse().map_err(|_| bad())?;
    n.checked_mul(hours)
        .filter(|h| (1..=24 * 366).contains(h))
        .ok_or_else(bad)
}

/// `hours` as [`parse_every`] reads them back, in the largest unit that
/// holds them whole: `1w`, `2d`, `6h`.
pub fn every_value(hours: u32) -> String {
    match hours {
        h if h > 0 && h % (24 * 7) == 0 => format!("{}w", h / (24 * 7)),
        h if h > 0 && h % 24 == 0 => format!("{}d", h / 24),
        h => format!("{h}h"),
    }
}

/// `n` bytes as [`parse_size`] reads them back, in the largest unit that
/// holds it whole: `64G`, `1536M`, `100`.
pub fn size_value(n: u64) -> String {
    for (shift, unit) in [(40, "T"), (30, "G"), (20, "M"), (10, "K")] {
        if n >= 1u64 << shift && n % (1u64 << shift) == 0 {
            return format!("{}{unit}", n >> shift);
        }
    }
    n.to_string()
}

/// `text` without the UTF-8 byte order mark an editor may put first
/// (Notepad does): read as nothing, and not written back.
pub fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// The key of a settings line, or `None` for a blank or comment line.
fn line_key(line: &str) -> Option<&str> {
    let text = line.split('#').next().unwrap_or("").trim();
    if text.is_empty() {
        return None;
    }
    Some(text.split_once('=').map_or(text, |(k, _)| k).trim())
}

/// The first word of `text`, a line without `=`, when it is a key. Any other
/// word may be the secret itself, on a line of its own or with a separator
/// other than `=`.
fn first_key(text: &str) -> Option<String> {
    let word = text.split_whitespace().next()?;
    // Known: whatever is said of the value, it is not that of the key.
    let known = !matches!(
        Config::default().set(word, "x"),
        Err(Error::UnknownKey(_) | Error::BadName(_) | Error::BadProfileName(_))
    );
    known.then(|| word.to_string())
}

/// Reads settings file text; errors name the line (from 1).
pub fn parse(text: &str) -> Result<Config, Error> {
    parse_with(text, true).map(|(cfg, _)| cfg)
}

/// [`parse`] when `strict`; else a secret not made by `floe pair` is kept,
/// with why it is refused beside the settings, so the settings window can
/// show the rest of the file and offer a new secret instead of showing nothing.
fn parse_with(text: &str, strict: bool) -> Result<(Config, Option<Error>), Error> {
    let mut refused = None;
    let cfg = parse_lines(text, strict, &mut refused, |_, e| Err(e))?;
    Ok((cfg, refused))
}

/// The settings of the lines of `text` that can be read. `bad` is given the
/// key and the error of each other line, which it passes over or ends the
/// reading with. Unless `strict`, a secret not made by `floe pair` is kept,
/// and why it is refused goes to `refused`.
fn parse_lines(
    text: &str,
    strict: bool,
    refused: &mut Option<Error>,
    mut bad: impl FnMut(&str, Error) -> Result<(), Error>,
) -> Result<Config, Error> {
    let mut cfg = Config::default();
    let mut seen: Vec<(String, usize)> = Vec::new();
    for (i, line) in without_bom(text).lines().enumerate() {
        let n = i + 1;
        let text = line.split('#').next().unwrap_or("").trim();
        if text.is_empty() {
            continue;
        }
        let at_line = |e: Error| Error::Line(n, Box::new(e));
        let Some((key, value)) = text.split_once('=') else {
            bad(text, at_line(Error::NoEquals(first_key(text))))?;
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if let Some((_, first)) = seen.iter().find(|(k, _)| k == key) {
            let twice = Error::SetTwice {
                key: key.to_string(),
                first: *first,
            };
            bad(key, at_line(twice))?;
            continue;
        }
        if value.is_empty() {
            bad(key, at_line(Error::NoValue(key.to_string())))?;
            continue;
        }
        if key == "secret" && !strict {
            *refused = check_secret(value).err();
            cfg.secret = Some(value.to_string());
        } else if let Err(e) = cfg.set(key, value) {
            bad(key, at_line(e))?;
        }
        seen.push((key.to_string(), n));
    }
    Ok(cfg)
}

/// Why the first line of `text` whose key `of` picks cannot be read, if one
/// cannot.
pub fn first_bad_line(text: &str, of: impl Fn(&str) -> bool) -> Option<Error> {
    parse_lines(text, false, &mut None, |key, e| match of(key) {
        true => Err(e),
        false => Ok(()),
    })
    .err()
}

/// `text` with the lines of `keys` that cannot be read made comments, so what
/// was written there is still in the file beside the value saved anew.
/// Not one of the secret, which would stay readable in the file.
pub fn bad_lines_commented(text: &str, keys: &[&str]) -> String {
    let mut bad = Vec::new();
    let _ = parse_lines(text, false, &mut None, |key, e| {
        if let Error::Line(n, _) = e
            && key != "secret"
            && keys.contains(&key)
        {
            bad.push(n);
        }
        Ok(())
    });
    if bad.is_empty() {
        return text.to_string();
    }
    let mut out = String::new();
    for (i, line) in without_bom(text).lines().enumerate() {
        if bad.contains(&(i + 1)) {
            out.push_str("# ");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Settings from the file at `path`; a missing file gives no settings.
pub fn load(path: &Path) -> Result<Config, Error> {
    load_with(path, true).map(|(cfg, _)| cfg)
}

/// Like [`load`], but a secret not made by `floe pair` is kept, with why it
/// is refused beside the settings (see [`parse_with`]).
pub fn load_keeping_secret(path: &Path) -> Result<(Config, Option<Error>), Error> {
    load_with(path, false)
}

/// Like [`load_keeping_secret`] for the settings window: a line that cannot
/// be read is left out, not the whole file, so the form shows what the other
/// lines say. With why the first such line cannot be read, else why the
/// secret is refused.
pub fn load_what_reads(path: &Path) -> Result<(Config, Option<Error>), Error> {
    let e = match load_with(path, false) {
        Err(e @ Error::File(..)) => e,
        read => return read,
    };
    let text = read_private(path).map_err(|e| Error::Read(path.into(), e.to_string()))?;
    let cfg = parse_lines(&text, false, &mut None, |_, _| Ok(()))?;
    Ok((cfg, Some(e)))
}

/// Reads the settings file at `path`, which holds the secret. One that other
/// users can read, as an editor may leave it, is taken from them first (0600
/// on Unix); where that is not allowed (a file of another user, a read-only
/// file system a link leads to) it is read all the same, and told once.
fn read_private(path: &Path) -> io::Result<String> {
    let mut f = fs::File::open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        static TOLD: std::sync::Once = std::sync::Once::new();
        let m = f.metadata()?;
        let mode = m.permissions().mode();
        if m.is_file()
            && mode & 0o077 != 0
            && let Err(e) = f.set_permissions(fs::Permissions::from_mode(mode & 0o600))
        {
            TOLD.call_once(|| {
                eprintln!(
                    "floe: {} holds the pairing secret and other users of this computer may \
                     read it; its permissions cannot be changed: {e}",
                    path.display()
                );
            });
        }
    }
    let mut text = String::new();
    io::Read::read_to_string(&mut f, &mut text)?;
    Ok(text)
}

fn load_with(path: &Path, strict: bool) -> Result<(Config, Option<Error>), Error> {
    match read_private(path) {
        Ok(text) => {
            let read =
                parse_with(&text, strict).map_err(|e| Error::File(path.into(), Box::new(e)))?;
            if read.0.profile.is_some() || !read.0.profiles.is_empty() {
                move_profiles(path, &text);
            }
            Ok(read)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((Config::default(), None)),
        Err(e) => Err(Error::Read(path.into(), e.to_string())),
    }
}

/// The profiles file beside the settings file at `path`.
pub fn profiles_path(path: &Path) -> PathBuf {
    path.with_file_name(PROFILES_FILE)
}

/// Whether `key` is `profile` or one of the `profile.NAME.*` keys.
fn is_profile_line_key(key: &str) -> bool {
    key == "profile" || key.starts_with("profile.")
}

/// Reads profiles file text: the `profile` and `profile.NAME.*` keys, kept
/// in [`Config::profile`] and [`Config::profiles`]; any other key is an
/// error, as one the settings file does not know is.
pub fn parse_profiles(text: &str) -> Result<Config, Error> {
    for (i, line) in without_bom(text).lines().enumerate() {
        if let Some(key) = line_key(line)
            && !is_profile_line_key(key)
        {
            return Err(Error::Line(i + 1, Box::new(Error::UnknownKey(key.into()))));
        }
    }
    parse(text)
}

/// The profiles in the profiles file beside the settings file at `path`
/// ([`parse_profiles`]); none when there is no such file.
pub fn load_profiles(path: &Path) -> Result<Config, Error> {
    let at = profiles_path(path);
    match fs::read_to_string(&at) {
        Ok(text) => parse_profiles(&text).map_err(|e| Error::File(at, Box::new(e))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(Error::Read(at, e.to_string())),
    }
}

/// `text` without its `profile` and `profile.NAME.*` lines; other lines
/// are kept as they are.
pub fn drop_profile_keys(text: &str) -> String {
    let mut out = String::new();
    for line in without_bom(text).lines() {
        if !line_key(line).is_some_and(is_profile_line_key) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// The first lines of a profiles file the settings window makes.
pub const PROFILES_HEAD: &str = "# Screen layout profiles of Floe's settings window. The layout in use is\n\
                                 # the one in floe.conf; `profile` names it.\n";

/// The profiles file text `old` (empty when there is none) with the
/// profile lines of settings file text `settings` moved into it: its
/// `profile`, and each of its profiles in place of one of the same name.
fn moved_profiles(old: &str, settings: &str) -> String {
    let old = without_bom(old);
    let mut out = if old.is_empty() {
        PROFILES_HEAD.to_string()
    } else {
        old.to_string()
    };
    let name_of = |key: &str| {
        key.strip_prefix("profile.")
            .and_then(|rest| rest.split_once('.'))
            .map(|(name, _)| composed(name))
    };
    let mut moved: Vec<(String, String)> = Vec::new();
    for line in without_bom(settings).lines() {
        let Some(key) = line_key(line) else {
            continue;
        };
        let value = line.split('#').next().unwrap_or("");
        let value = value.split_once('=').map_or("", |(_, v)| v).trim();
        if key == "profile" {
            out = set_value(&out, key, value);
        } else if is_profile_line_key(key) {
            moved.push((key.to_string(), value.to_string()));
        }
    }
    let names: Vec<String> = moved.iter().filter_map(|(k, _)| name_of(k)).collect();
    let mut kept = String::new();
    for line in out.lines() {
        if !line_key(line).is_some_and(|k| name_of(k).is_some_and(|n| names.contains(&n))) {
            kept.push_str(line);
            kept.push('\n');
        }
    }
    for (k, v) in moved {
        kept.push_str(&format!("{k} = {v}\n"));
    }
    kept
}

/// Moves the `profile` and `profile.NAME.*` lines of the settings file at
/// `path`, whose text is `text`, to the profiles file beside it, so a
/// Floe 0.1 can read the settings file again. The profiles file is written
/// first, then the settings file without those lines: cut off between the
/// two, the lines are in both and are moved again the next time. Not done,
/// both files stay as they were and why is said on stderr.
fn move_profiles(path: &Path, text: &str) {
    let to = profiles_path(path);
    let done = (|| -> Result<(), String> {
        let old = match fs::read_to_string(&to) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("{}: {e}", to.display())),
        };
        let profiles = moved_profiles(&old, text);
        parse_profiles(&profiles).map_err(|e| format!("{}: {e}", to.display()))?;
        let settings = drop_profile_keys(text);
        parse(&settings).map_err(|e| format!("{}: {e}", path.display()))?;
        write_file(&to, &profiles).map_err(|e| format!("{}: {e}", to.display()))?;
        write_file(path, &settings).map_err(|e| format!("{}: {e}", path.display()))
    })();
    match done {
        Ok(()) => eprintln!(
            "floe: moved the screen layout profiles of {} to {}",
            path.display(),
            to.display()
        ),
        Err(e) => eprintln!("floe: the profiles stay in the settings file: {e}"),
    }
}

/// Writes `text` as the file at `path` whole or not at all: into a file
/// beside it first (readable by its owner only on Unix), which then takes
/// its place. Makes the folder when missing. Where `path` is a link, the
/// file it leads to is the one written, and the link stays.
pub fn write_file(path: &Path, text: &str) -> io::Result<()> {
    write_whole(path, text, true)
}

/// [`write_file`], without waiting for the disk: a computer that goes down
/// right after may leave the file empty. For one that can be done without.
pub fn write_file_soon(path: &Path, text: &str) -> io::Result<()> {
    write_whole(path, text, false)
}

fn write_whole(path: &Path, text: &str, sync: bool) -> io::Result<()> {
    fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))?;
    let path = &link_end(path);
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.new", std::process::id()));
    let new = dir.join(name);
    let mut open = fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let written = open
        .open(&new)
        .and_then(|mut f| {
            io::Write::write_all(&mut f, text.as_bytes())?;
            if sync { f.sync_all() } else { Ok(()) }
        })
        .and_then(|()| fs::rename(&new, path));
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written
}

/// The file `path` leads to through links, there or not; `path` when it is
/// no link.
fn link_end(path: &Path) -> PathBuf {
    /// As many links in a row as Linux follows: more go round in a circle.
    const MOST: usize = 40;
    let mut at = path.to_path_buf();
    for _ in 0..MOST {
        let Ok(to) = fs::read_link(&at) else {
            return at;
        };
        at = at.parent().unwrap_or(Path::new("")).join(to);
    }
    path.to_path_buf()
}

/// `text` with `key = value` in place of the first `key` line, later `key`
/// lines dropped, or added at the end. Other lines are kept as they are; a
/// byte order mark is not (see [`without_bom`]).
pub fn set_value(text: &str, key: &str, value: &str) -> String {
    let mut out = String::new();
    let mut done = false;
    for line in without_bom(text).lines() {
        if line_key(line) == Some(key) {
            if !done {
                out.push_str(&format!("{key} = {value}\n"));
                done = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !done {
        out.push_str(&format!("{key} = {value}\n"));
    }
    out
}

/// Writes `key = value` into the settings file at `path`, whole or not at all
/// ([`write_file`]), making it and its folder when missing.
pub fn save_value(path: &Path, key: &str, value: &str) -> io::Result<()> {
    crate::update_check::before_settings(path);
    let old = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    write_file(path, &set_value(&old, key, value))
}

/// " (or `key` in PATH)", for errors about a missing setting.
fn or_in(key: &str, file: Option<&Path>) -> String {
    match file {
        Some(p) => format!(" (or `{key}` in {})", p.display()),
        None => String::new(),
    }
}

/// Server settings from `cli` over `file` (read from `path`), for the
/// server whose key is `identity`.
pub fn server_settings(
    cli: Config,
    file: Config,
    path: Option<&Path>,
    identity: Arc<Identity>,
) -> Result<server::ServerConfig, Error> {
    let c = cli.over(file);
    let pairing = c
        .secret
        .as_deref()
        .ok_or_else(|| Error::NoSecret(path.map(Path::to_path_buf)))?;
    let (secret, key) = split_pairing(pairing);
    if let Ok(Some(key)) = key
        && key != identity.fingerprint()
    {
        return Err(Error::OtherKey {
            named: key.to_string(),
            ours: identity.fingerprint().to_string(),
        });
    }
    let secret = secret.to_string();
    let clients = placements(&c, path)?;
    Ok(server::ServerConfig {
        listen: c.listen.unwrap_or_else(default_listen),
        secret,
        identity,
        clients,
        helpers: path.map(|p| p.with_file_name(HELPERS_FILE)),
    })
}

/// The client screens `c` (read from `path`) places, checked as the server
/// takes them.
fn placements(c: &Config, path: Option<&Path>) -> Result<Vec<Placement>, Error> {
    let mut clients = Vec::new();
    if let Some(side) = c.side {
        clients.push(Placement {
            name: None,
            of: None,
            side,
            align: c.align.unwrap_or(Align::Proportional),
            offset: c.offset.unwrap_or(0),
            server_monitor: c.server_monitor,
            split: c.split,
        });
    } else if c.align.is_some()
        || c.offset.is_some()
        || c.server_monitor.is_some()
        || c.split.is_some()
    {
        return Err(Error::NeedsSide(path.map(Path::to_path_buf)));
    }
    for k in &c.clients {
        let side = k.side.ok_or_else(|| Error::NoClientSide(k.name.clone()))?;
        clients.push(Placement {
            name: Some(k.name.clone()),
            of: k.of.clone().filter(|of| !of.eq_ignore_ascii_case("server")),
            side,
            align: k.align.unwrap_or(Align::Proportional),
            offset: k.offset.unwrap_or(0),
            server_monitor: k.server_monitor,
            split: k.split,
        });
    }
    if clients.is_empty() {
        return Err(Error::NoSide(path.map(Path::to_path_buf)));
    }
    if clients
        .iter()
        .any(|p| p.name.is_none() && p.offset != 0 && p.align == Align::Proportional)
    {
        return Err(Error::OffsetNeedsAlign);
    }
    server::layout::Plan::new(clients.clone()).map_err(Error::Layout)?;
    Ok(clients)
}

/// Client settings from `cli` over `file` (read from `path`); `hostname` is the
/// name used when none is set.
pub fn client_settings(
    cli: Config,
    file: Config,
    path: Option<&Path>,
    hostname: Option<String>,
) -> Result<client::ClientConfig, String> {
    let c = cli.over(file);
    let host = c
        .server
        .ok_or_else(|| format!("--server is required{}", or_in("server", path)))?;
    let pairing = c.secret.ok_or_else(|| {
        format!(
            "--secret is required{} (use the server's secret)",
            or_in("secret", path)
        )
    })?;
    let (secret, key) = split_pairing(&pairing);
    let trust = match (key?, path) {
        (Some(key), _) => Trust::Pinned(key),
        (None, Some(p)) => Trust::FirstUse(p.with_file_name(KNOWN_FILE)),
        (None, None) => {
            return Err(
                "the pairing string names no server key, and there is no settings \
                 folder to note the server's in: set HOME (APPDATA on Windows), or use the \
                 pairing string from the server's settings window"
                    .into(),
            );
        }
    };
    let secret = secret.to_string();
    let server = client::Server::parse(&host).map_err(|e| format!("server {host}: {e}"))?;
    Ok(client::ClientConfig {
        server,
        secret,
        trust,
        name: c.name.or(hostname).unwrap_or_else(|| "floe-client".into()),
    })
}

/// The settings file's path and contents (none when no path can be found).
fn file() -> Result<(Option<PathBuf>, Config), Error> {
    match path() {
        Some(p) => {
            let cfg = load(&p)?;
            Ok((Some(p), cfg))
        }
        None => Ok((None, Config::default())),
    }
}

pub fn server_config(args: &[String]) -> Result<server::ServerConfig, String> {
    let cli = Config::from_options(&crate::options(args, SERVER_OPTIONS)?)?;
    let (path, file) = file()?;
    let identity = server_identity(path.as_deref())?;
    Ok(server_settings(cli, file, path.as_deref(), identity)?)
}

pub fn client_config(args: &[String]) -> Result<client::ClientConfig, String> {
    let cli = Config::from_options(&crate::options(args, CLIENT_OPTIONS)?)?;
    let (path, file) = file()?;
    client_settings(cli, file, path.as_deref(), hostname())
}

/// This computer's name: `HOSTNAME` or `COMPUTERNAME` when exported, else the
/// kernel's host name on Linux.
pub fn hostname() -> Option<String> {
    ["HOSTNAME", "COMPUTERNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok())
        .or_else(|| fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_whole_server_address_is_taken() {
        for good in [
            "10.0.0.101",
            "10.0.0.101:24900",
            "my-pc",
            "my-pc.local",
            "my_pc:1",
            "nas.example.com:65535",
            "::1",
            "fe80::1",
            "[::1]:24900",
            "\u{c9d1}-pc",
        ] {
            assert!(server_address_ok(good), "{good:?}");
        }
        for bad in [
            "",
            "10.",
            "10.10.",
            "10.0.0",
            "10.0.0.",
            "10.0.0.101:",
            "10.0.0.101:0",
            "10.0.0.101:65536",
            "10.0.0.101:x",
            "host.",
            ".host",
            "-host",
            "host-",
            "a..b",
            "a b",
            "[::1]:0",
            "[::1",
            "host:24900:1",
        ] {
            assert!(!server_address_ok(bad), "{bad:?}");
        }
    }

    use super::*;

    const SECRET: &str = "abcde-fghjk-mnpqr-stuvw-xyz23-45678";
    const OTHER: &str = "zzzzz-yyyyy-xxxxx-wwwww-vvvvv-uuuuu";

    fn opts<'a>(pairs: &[(&'a str, &'a str)]) -> Config {
        Config::from_options(pairs).unwrap()
    }

    fn id() -> Arc<Identity> {
        Arc::new(Identity::generate().unwrap())
    }

    #[test]
    fn a_byte_order_mark_is_read_as_nothing_and_not_written_back() {
        let text = "\u{feff}role = server\nside = left\n";
        assert_eq!(parse(text).unwrap().role.as_deref(), Some("server"));
        let role = set_value(text, "role", "client");
        assert_eq!(role, "role = client\nside = left\n");
        assert_eq!(parse(&role).unwrap().role.as_deref(), Some("client"));
        assert_eq!(
            set_value(text, "side", "top"),
            "role = server\nside = top\n"
        );
        let profiles = "\u{feff}profile = home\nprofile.home.client.a.side = left\n";
        assert_eq!(
            parse_profiles(profiles).unwrap().profile.as_deref(),
            Some("home")
        );
        assert_eq!(drop_profile_keys(profiles), "");
        assert_eq!(
            moved_profiles(profiles, "\u{feff}profile = work\n"),
            "profile = work\nprofile.home.client.a.side = left\n"
        );
    }

    #[test]
    fn reads_every_key_with_comments_and_spaces() {
        let text = format!(
            "\u{feff}# floe settings\n\
             \n\
             secret = {SECRET}\n\
             listen=192.0.2.1:25000\r\n\
             \tside = Right   # client on the right\n\
             align = center\n\
             offset = -40\n\
             server_monitor = 1\n\
             server = example.invalid:25000\n\
             name = desk\n"
        );
        let cfg = parse(&text).unwrap();
        assert_eq!(
            cfg,
            Config {
                secret: Some(SECRET.into()),
                language: None,
                theme: None,
                role: None,
                listen: Some("192.0.2.1:25000".parse().unwrap()),
                side: Some(Side::Right),
                align: Some(Align::Center),
                offset: Some(-40),
                server_monitor: Some(1),
                split: None,
                server: Some("example.invalid:25000".into()),
                name: Some("desk".into()),
                notify: None,
                max_copy_size: None,
                secure_desktop: None,
                update_check: None,
                update_check_every: None,
                swap_control_command: None,
                reverse_wheel: None,
                cross: None,
                cross_keys: None,
                next_screen_hotkey: None,
                clients: Vec::new(),
                profile: None,
                profiles: Vec::new(),
            }
        );
        assert_eq!(parse("").unwrap(), Config::default());
        assert_eq!(parse("# only\n\n   \n").unwrap(), Config::default());
    }

    #[test]
    fn profiles_are_read_beside_the_layout_in_use() {
        let cfg = parse(
            "side = left\nprofile = Home\nprofile.Office desk.side = top\n\
             profile.Office desk.client.tab.side = right\nprofile.Office desk.client.tab.of = laptop\n",
        )
        .unwrap();
        assert_eq!(cfg.side, Some(Side::Left));
        assert_eq!(cfg.profile.as_deref(), Some("Home"));
        assert_eq!(cfg.profiles.len(), 1);
        let p = &cfg.profiles[0];
        assert_eq!(p.name, "Office desk");
        assert_eq!(p.layout.side, Some(Side::Top));
        assert_eq!(p.layout.clients[0].name, "tab");
        assert_eq!(p.layout.clients[0].of.as_deref(), Some("laptop"));
        assert!(p.layout.profiles.is_empty());
        // The server's layout is the one in use only.
        let s = server_settings(Config::default(), cfg, None, id()).unwrap_err();
        assert_eq!(s, Error::NoSecret(None));
        let with_secret = parse(&format!(
            "secret = {SECRET}\nside = left\nprofile.x.side = top\nprofile.x.client.a.side = right\n"
        ))
        .unwrap();
        let clients = server_settings(Config::default(), with_secret, None, id())
            .unwrap()
            .clients;
        assert_eq!(clients.len(), 1);
        assert_eq!(clients[0].side, Side::Left);
    }

    #[test]
    fn bad_profile_keys_are_refused() {
        let line = |text: &str| match parse(text) {
            Err(Error::Line(1, e)) => *e,
            other => panic!("{text}: {other:?}"),
        };
        assert_eq!(
            line("profile.x.secret = a\n"),
            Error::UnknownKey("profile.x.secret".into())
        );
        assert_eq!(
            line("profile.x.profile.y.side = left\n"),
            Error::UnknownKey("profile.x.profile.y.side".into())
        );
        assert_eq!(
            line("profile.x.side = middle\n"),
            Error::BadSide("middle".into())
        );
        assert_eq!(line("profile = a=b\n"), Error::BadProfileName("a=b".into()));
        assert!(matches!(line("profile.x\n"), Error::NoEquals(_)));
        assert_eq!(
            line("profile..side = left\n"),
            Error::BadProfileName(String::new())
        );
        assert!(profile_name_ok("Profile 2"));
        assert!(profile_name_ok("프로필 2"));
        for bad in ["", " a", "a ", "a.b", "a#b", "a=b", "a\tb"] {
            assert!(!profile_name_ok(bad), "{bad:?}");
        }
        assert!(profile_name_ok(&"x".repeat(NAME_MAX)));
        assert!(!profile_name_ok(&"x".repeat(NAME_MAX + 1)));
    }

    #[test]
    fn a_line_without_equals_is_named_without_what_is_on_it() {
        let said = |line: &str| {
            let e = parse(&format!("side = left\n{line}\n")).unwrap_err();
            for t in [e.to_string(), format!("{e:?}")] {
                assert!(!t.contains("abcde") && !t.contains("45678"), "{line}: {t}");
            }
            for lang in crate::i18n::Lang::ALL {
                let t = crate::error_text::config(&e, lang);
                assert!(!t.contains("abcde") && !t.contains("45678"), "{line}: {t}");
            }
            e.to_string()
        };
        assert_eq!(
            said(&format!("secret {SECRET}")),
            "line 2: expected `key = value`, but \"secret\" has no `=` after it"
        );
        assert_eq!(
            said(&format!("client.lap.side {SECRET}")),
            "line 2: expected `key = value`, but \"client.lap.side\" has no `=` after it"
        );
        for line in [
            SECRET.to_string(),
            format!("secret:{SECRET}"),
            format!("sercet {SECRET}"),
            format!("client.{SECRET}"),
        ] {
            assert_eq!(said(&line), "line 2: expected `key = value`", "{line}");
        }
    }

    #[test]
    fn only_secrets_made_by_pair_are_taken() {
        assert_eq!(check_secret(SECRET), Ok(()));
        assert_eq!(check_secret(OTHER), Ok(()));
        for _ in 0..20 {
            let made = crate::new_secret().unwrap();
            assert_eq!(check_secret(&made), Ok(()), "{made}");
        }
        let refused = [
            "",
            "short",
            // Long enough for the old check (20 letters or digits), but chosen.
            "correcthorsebatterystaple",
            "MySecretPassword12345678",
            // The shape of one, with letters `floe pair` never writes.
            "abcde-fghij-mnpqr-stuvw-xyz23-45678",
            "abcde-fghjk-mnpqr-stuvw-xyz23-45670",
            "ABCDE-FGHJK-MNPQR-STUVW-XYZ23-45678",
            // Groups missing, too long, too short, or not joined by `-`.
            "abcde-fghjk-mnpqr-stuvw-xyz23",
            "abcde-fghjk-mnpqr-stuvw-xyz23-45678-abcde",
            "abcde-fghjk-mnpqr-stuvw-xyz23-4567",
            "abcde-fghjk-mnpqr-stuvw-xyz23-456789",
            "abcdefghjkmnpqrstuvwxyz2345678",
            "abcde fghjk mnpqr stuvw xyz23 45678",
            "abcde-fghjk-mnpqr-stuvw-xyz23-45678-",
            "-abcde-fghjk-mnpqr-stuvw-xyz23-45678",
            "abcde--fghjk-mnpqr-stuvw-xyz23-4567",
        ];
        for s in refused {
            let e = check_secret(s).unwrap_err().to_string();
            assert!(e.contains("floe pair"), "{s:?}: {e}");
        }
        let e = Config::from_options(&[("--secret", "correcthorsebatterystaple")])
            .unwrap_err()
            .to_string();
        assert!(
            e.starts_with("--secret: not a secret made by `floe pair`"),
            "{e}"
        );
    }

    #[test]
    fn a_refused_secret_can_be_read_beside_the_rest() {
        let text = "side = left\nsecret = correcthorsebatterystaple\nlisten = 127.0.0.1:1\n";
        let e = parse(text).unwrap_err().to_string();
        assert!(e.starts_with("line 2: not a secret made by"), "{e}");
        let (cfg, refused) = parse_with(text, false).unwrap();
        assert_eq!(cfg.secret.as_deref(), Some("correcthorsebatterystaple"));
        assert_eq!(cfg.side, Some(Side::Left));
        assert_eq!(cfg.listen, Some("127.0.0.1:1".parse().unwrap()));
        assert!(refused.unwrap().to_string().contains("floe pair"));
        // A good secret is not refused, and other bad values still stop it.
        let (cfg, refused) = parse_with(&format!("secret = {SECRET}\n"), false).unwrap();
        assert_eq!((cfg.secret.as_deref(), refused), (Some(SECRET), None));
        assert!(parse_with("secret = x\nside = middle\n", false).is_err());
    }

    #[test]
    fn a_line_that_does_not_read_can_be_left_out() {
        let text = "listen = nowhere\nclient.mac.side = left\nclient.mac.align = up\n\
                    port\nnotify = off\nnotify = on\n";
        let mut bad = Vec::new();
        let cfg = parse_lines(text, true, &mut None, |key, _| {
            bad.push(key.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(bad, ["listen", "client.mac.align", "port", "notify"]);
        assert_eq!(cfg.listen, None);
        assert_eq!(cfg.clients[0].side, Some(Side::Left));
        assert_eq!(cfg.notify, Some(false));
        let e = first_bad_line(text, |k| k.starts_with("client.")).unwrap();
        assert!(e.to_string().starts_with("line 3: "), "{e}");
        assert_eq!(first_bad_line(text, |k| k == "client.mac.side"), None);
    }

    #[test]
    fn errors_name_the_line() {
        let cases = [
            (
                "side = right\ncolour = blue\n",
                "line 2: unknown key \"colour\"",
            ),
            ("\n\nside = middle\n", "line 3: unknown side"),
            ("side = right\nalign = diagonal\n", "line 2: unknown align"),
            ("offset = 1.5\n", "line 1: \"1.5\""),
            ("server_monitor = -1\n", "line 1: \"-1\""),
            ("listen = nowhere\n", "line 1: \"nowhere\""),
            (
                "secret = short\n",
                "line 1: not a secret made by `floe pair`",
            ),
            ("side right\n", "line 1: expected `key = value`"),
            ("side =\n", "line 1: side has no value"),
            (
                "side = left\n# x\nside = right\n",
                "line 3: side is already set on line 1",
            ),
            (
                "server = two words\n",
                "line 1: \"two words\" is not HOST[:PORT]",
            ),
            (
                "client_monitor = 1\n",
                "line 1: client_monitor is not supported yet",
            ),
        ];
        for (text, want) in cases {
            match parse(text) {
                Err(e) => assert!(e.to_string().starts_with(want), "{text:?}: {e}"),
                Ok(c) => panic!("{text:?} parsed as {c:?}"),
            }
        }
    }

    #[test]
    fn command_line_wins_over_the_file() {
        let file = parse(&format!(
            "secret = {SECRET}\nside = left\nalign = top\noffset = 30\nlisten = 127.0.0.1:1\n"
        ))
        .unwrap();
        let cli = opts(&[
            ("--side", "bottom"),
            ("--offset", "-5"),
            ("--secret", OTHER),
        ]);
        let s = server_settings(cli, file.clone(), None, id()).unwrap();
        assert_eq!(s.clients[0].side, Side::Bottom);
        assert_eq!(s.clients[0].offset, -5);
        assert_eq!(s.secret, OTHER);
        assert_eq!(s.clients[0].align, Align::Top);
        assert_eq!(s.listen, "127.0.0.1:1".parse().unwrap());
        assert_eq!(s.clients[0].server_monitor, None);

        // Nothing on the command line: everything from the file.
        let s = server_settings(Config::default(), file, None, id()).unwrap();
        assert_eq!(s.clients[0].side, Side::Left);
        assert_eq!(s.clients[0].offset, 30);
        assert_eq!(s.secret, SECRET);

        let mon = opts(&[
            ("--server-monitor", "2"),
            ("--side", "top"),
            ("--secret", SECRET),
        ]);
        let s = server_settings(mon, Config::default(), None, id()).unwrap();
        assert_eq!(s.clients[0].server_monitor, Some(2));
        assert_eq!(s.clients[0].align, Align::Proportional);
        assert_eq!(s.clients[0].offset, 0);
        assert_eq!(
            s.listen,
            SocketAddr::from(([0, 0, 0, 0], proto::DEFAULT_PORT))
        );
    }

    #[test]
    fn missing_and_conflicting_server_settings() {
        let path = Path::new("/cfg/floe.conf");
        let e = server_settings(
            opts(&[("--side", "left")]),
            Config::default(),
            Some(path),
            id(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("--secret is required (or `secret` in /cfg/floe.conf)"),
            "{e}"
        );
        let e = server_settings(opts(&[("--secret", SECRET)]), Config::default(), None, id())
            .unwrap_err()
            .to_string();
        assert_eq!(e, "--side is required");
        let file = parse("offset = 10\nside = right\n").unwrap();
        let e = server_settings(opts(&[("--secret", SECRET)]), file.clone(), None, id())
            .unwrap_err()
            .to_string();
        assert_eq!(e, "offset needs align = top, center or bottom");
        let cli = opts(&[("--secret", SECRET), ("--align", "bottom")]);
        assert_eq!(
            server_settings(cli, file, None, id()).unwrap().clients[0].offset,
            10
        );
        assert!(
            Config::from_options(&[("--offset", "x")])
                .unwrap_err()
                .to_string()
                .starts_with("--offset: ")
        );
        assert!(Config::from_options(&[("--secret", "short")]).is_err());
    }

    #[test]
    fn client_settings_from_both_places() {
        let conf = Some(Path::new("/cfg/floe.conf"));
        let file = parse(&format!(
            "secret = {SECRET}\nserver = 127.0.0.1\nname = filed\n"
        ))
        .unwrap();
        let c =
            client_settings(Config::default(), file.clone(), conf, Some("host".into())).unwrap();
        assert_eq!(
            c.server,
            SocketAddr::from(([127, 0, 0, 1], proto::DEFAULT_PORT)).into()
        );
        assert_eq!(c.name, "filed");
        assert_eq!(c.secret, SECRET);
        let cli = opts(&[("--server", "127.0.0.2:7"), ("--name", "given")]);
        let c = client_settings(cli, file, conf, None).unwrap();
        assert_eq!(c.server, SocketAddr::from(([127, 0, 0, 2], 7)).into());
        assert_eq!(c.name, "given");
        let only = opts(&[("--server", "127.0.0.1"), ("--secret", SECRET)]);
        let c =
            client_settings(only.clone(), Config::default(), conf, Some("host".into())).unwrap();
        assert_eq!(c.name, "host");
        let c = client_settings(only, Config::default(), conf, None).unwrap();
        assert_eq!(c.name, "floe-client");
        let e = client_settings(Config::default(), Config::default(), None, None)
            .unwrap_err()
            .to_string();
        assert_eq!(e, "--server is required");
    }

    #[test]
    fn a_server_name_not_known_now_is_kept_and_one_that_cannot_be_is_refused() {
        let with = |server: &str| {
            let cli = opts(&[("--server", server), ("--secret", SECRET)]);
            client_settings(
                cli,
                Config::default(),
                Some(Path::new("/cfg/floe.conf")),
                None,
            )
        };
        let c = with("no-such-host.invalid").unwrap();
        assert_eq!(c.server.to_string(), "no-such-host.invalid:24900");
        for bad in ["host:65536", "host:x", "a..b"] {
            let e = with(bad).unwrap_err();
            assert!(e.starts_with(&format!("server {bad}: ")), "{e}");
        }
    }

    #[test]
    fn a_pairing_string_carries_the_servers_key() {
        let key = id().fingerprint();
        let pairing = with_key(SECRET, &key);
        assert_eq!(pairing.split('-').count(), 11, "{pairing}");
        assert_eq!(check_secret(&pairing), Ok(()));
        assert_eq!(split_pairing(&pairing), (SECRET, Ok(Some(key))));
        assert_eq!(split_pairing(SECRET), (SECRET, Ok(None)));
        // Made again from one with a key, the key is the new one.
        let other = id().fingerprint();
        assert_eq!(with_key(&pairing, &other), with_key(SECRET, &other));
        // The secret part is still checked, and a broken key refused.
        let weak = format!("abcde-fghij-mnpqr-stuvw-xyz23-45678-{key}");
        assert!(check_secret(&weak).is_err());
        let mut broken = pairing.clone();
        broken.replace_range(pairing.len() - 1.., "i");
        assert!(check_secret(&broken).is_err());
        assert!(split_pairing(&broken).1.is_err());
        let six_more = format!("{SECRET}-{OTHER}");
        assert!(check_secret(&six_more).is_err());
    }

    #[test]
    fn a_server_refuses_a_pairing_string_made_for_another_key() {
        let mine = id();
        let file = parse("side = left\n").unwrap();
        let ours = with_key(SECRET, &mine.fingerprint());
        let s = server_settings(
            opts(&[("--secret", &ours)]),
            file.clone(),
            None,
            mine.clone(),
        )
        .unwrap();
        // Only the secret goes into the handshake.
        assert_eq!(s.secret, SECRET);
        assert_eq!(s.identity.fingerprint(), mine.fingerprint());
        let s = server_settings(
            opts(&[("--secret", SECRET)]),
            file.clone(),
            None,
            mine.clone(),
        )
        .unwrap();
        assert_eq!(s.secret, SECRET);
        let theirs = with_key(SECRET, &id().fingerprint());
        let e = server_settings(opts(&[("--secret", &theirs)]), file, None, mine)
            .unwrap_err()
            .to_string();
        assert!(
            e.starts_with("secret: this pairing string names the key"),
            "{e}"
        );
    }

    #[test]
    fn a_client_pins_the_key_in_its_pairing_string_or_takes_the_first() {
        let conf = Path::new("/cfg/floe.conf");
        let key = id().fingerprint();
        let only = |secret: &str| opts(&[("--server", "127.0.0.1"), ("--secret", secret)]);
        let c =
            client_settings(only(&with_key(SECRET, &key)), Config::default(), None, None).unwrap();
        assert_eq!(c.secret, SECRET);
        assert_eq!(c.trust, Trust::Pinned(key));
        let c = client_settings(only(SECRET), Config::default(), Some(conf), None).unwrap();
        assert_eq!(c.secret, SECRET);
        assert_eq!(
            c.trust,
            Trust::FirstUse(PathBuf::from("/cfg").join(KNOWN_FILE))
        );
        // Nowhere to note the first one: not taken without a key.
        let e = client_settings(only(SECRET), Config::default(), None, None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("names no server key"), "{e}");
    }

    #[test]
    fn the_server_key_is_kept_beside_the_settings() {
        let dir = std::env::temp_dir().join(format!("floe-key-test-{}", std::process::id()));
        let conf = dir.join("floe.conf");
        let a = server_identity(Some(&conf)).unwrap();
        let b = server_identity(Some(&conf)).unwrap();
        assert_eq!(a.fingerprint(), b.fingerprint());
        assert!(dir.join(KEY_FILE).exists());
        assert!(server_identity(None).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// `s`, a path from the root, made absolute on this system: on Windows
    /// a path without a drive is not.
    fn abs(s: &str) -> String {
        if cfg!(windows) && s.starts_with('/') {
            format!("C:{s}")
        } else {
            s.to_string()
        }
    }

    #[test]
    fn path_per_system() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| OsString::from(abs(v)))
            }
        };
        assert_eq!(
            path_from(false, env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")])),
            Some(PathBuf::from(abs("/x/floe/floe.conf")))
        );
        assert_eq!(
            path_from(false, env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "")])),
            Some(PathBuf::from(abs("/h/.config/floe/floe.conf")))
        );
        assert_eq!(
            path_from(false, env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "rel")])),
            Some(PathBuf::from(abs("/h/.config/floe/floe.conf")))
        );
        assert_eq!(path_from(false, env(&[])), None);
        assert_eq!(
            path_from(true, env(&[("APPDATA", "/a"), ("HOME", "/h")])),
            Some(PathBuf::from(abs("/a")).join("floe").join("floe.conf"))
        );
        assert_eq!(path_from(true, env(&[("HOME", "/h")])), None);
    }

    #[test]
    fn set_value_replaces_or_appends_and_keeps_the_rest() {
        let text = "# mine\nside = right # keep\nsecret = old # c\nsecret=older\n";
        assert_eq!(
            set_value(text, "secret", SECRET),
            format!("# mine\nside = right # keep\nsecret = {SECRET}\n")
        );
        assert_eq!(
            set_value("side = left", "offset", "-3"),
            "side = left\noffset = -3\n"
        );
        assert_eq!(set_value("", "secret", "x"), "secret = x\n");
        assert_eq!(
            set_value("# secret = commented\n", "secret", "x"),
            "# secret = commented\nsecret = x\n"
        );
        let back = parse(&set_value(text, "secret", SECRET)).unwrap();
        assert_eq!(back.secret.as_deref(), Some(SECRET));
        assert_eq!(back.side, Some(Side::Right));
    }

    #[test]
    fn profile_lines_move_to_the_profiles_file_as_the_settings_are_read() {
        let dir = std::env::temp_dir().join(format!("floe-profiles-test-{}", std::process::id()));
        let path = dir.join("floe").join("floe.conf");
        let to = profiles_path(&path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let dev = "side = left\nprofile = Home\n# kept\nprofile.Office.side = top\n\
                   profile.Office.client.tab.side = right\n";
        fs::write(&path, dev).unwrap();
        let cfg = load(&path).unwrap();
        let settings = fs::read_to_string(&path).unwrap();
        let profiles = fs::read_to_string(&to).unwrap();
        // Read once more: nothing left to move.
        let again = load(&path).unwrap();
        let moved = load_profiles(&path).unwrap();
        // A profiles file that cannot be read: both files stay.
        fs::remove_file(&to).unwrap();
        fs::create_dir(&to).unwrap();
        fs::write(&path, dev).unwrap();
        let kept = load(&path).unwrap();
        let unmoved = fs::read_to_string(&path).unwrap();
        fs::remove_dir(&to).unwrap();
        fs::remove_file(&path).unwrap();
        fs::remove_dir(dir.join("floe")).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert_eq!(cfg.side, Some(Side::Left));
        assert_eq!(cfg.profile.as_deref(), Some("Home"));
        assert_eq!(settings, "side = left\n# kept\n");
        assert!(profiles.starts_with(PROFILES_HEAD), "{profiles}");
        assert_eq!(
            parse_profiles(&profiles).unwrap(),
            parse("profile = Home\nprofile.Office.side = top\nprofile.Office.client.tab.side = right\n")
                .unwrap()
        );
        assert_eq!(again.side, Some(Side::Left));
        assert_eq!(again.profile, None);
        assert!(again.profiles.is_empty());
        assert_eq!(moved.profile.as_deref(), Some("Home"));
        assert_eq!(moved.profiles[0].name, "Office");
        assert_eq!(moved.profiles[0].layout.clients[0].side, Some(Side::Right));
        assert_eq!(kept.profile.as_deref(), Some("Home"));
        assert_eq!(unmoved, dev);
    }

    #[test]
    fn moved_profile_lines_take_the_place_of_those_of_the_same_name() {
        let old = "# mine\nprofile = Home\nprofile.Office.side = top\nprofile.Office.client.a.side = left\n\
                   profile.Car.side = bottom\n";
        let settings = "secret = x\nprofile = Desk\nprofile.Office.side = right # new\n";
        let text = moved_profiles(old, settings);
        assert_eq!(
            text,
            "# mine\nprofile = Desk\nprofile.Car.side = bottom\nprofile.Office.side = right\n"
        );
        // Lines already moved, as a move cut off leaves them: the same file.
        assert_eq!(moved_profiles(&text, settings), text);
        assert_eq!(
            moved_profiles("", "profile.x.side = top\n"),
            format!("{PROFILES_HEAD}profile.x.side = top\n")
        );
    }

    #[test]
    fn the_profiles_file_holds_only_profile_keys() {
        assert_eq!(
            parse_profiles("# c\nprofile = a\nprofile.b.side = left\n")
                .unwrap()
                .profiles[0]
                .name,
            "b"
        );
        assert_eq!(
            parse_profiles("profile = a\nside = left\n"),
            Err(Error::Line(2, Box::new(Error::UnknownKey("side".into()))))
        );
        assert_eq!(parse_profiles(""), Ok(Config::default()));
        assert_eq!(
            drop_profile_keys(
                "side = left\nprofile = a\n# c\nprofile.b.side = top\nprofiles = 1\n"
            ),
            "side = left\n# c\nprofiles = 1\n"
        );
    }

    #[test]
    fn write_file_puts_the_whole_text_in_place() {
        let dir = std::env::temp_dir().join(format!("floe-write-test-{}", std::process::id()));
        let path = dir.join("floe").join("profiles.conf");
        write_file(&path, "a = 1\n").unwrap();
        write_file(&path, "b = 2\n").unwrap();
        let text = fs::read_to_string(&path).unwrap();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(&path).unwrap().permissions().mode() & 0o777
        };
        let left = fs::read_dir(path.parent().unwrap()).unwrap().count();
        fs::remove_file(&path).unwrap();
        fs::remove_dir(dir.join("floe")).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert_eq!(text, "b = 2\n");
        assert_eq!(left, 1);
        #[cfg(unix)]
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn the_secret_is_read_from_the_file_the_option_names() {
        let dir = std::env::temp_dir().join(format!("floe-secret-file-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, text: &str| {
            let p = dir.join(name);
            fs::write(&p, text).unwrap();
            p.to_str().unwrap().to_string()
        };
        let good = file("good", &format!("\u{feff}{SECRET}\r\nnot this\n"));
        let bad = file("bad", "hunter2hunter2\n");
        let empty = file("empty", "");
        let none = dir.join("none").to_str().unwrap().to_string();
        let read = |path: &str| Config::from_options(&[("--secret-file", path)]);
        let from_good = read(&good);
        let errors = [&bad, &empty, &none].map(|p| read(p).unwrap_err().to_string());
        // As one started again is given it: a pipe reads only once.
        fs::remove_file(&good).unwrap();
        let again = read(&good);
        let args = ["--secret-file", good.as_str(), "--side", "left"].map(String::from);
        let to_new = secret_to_stdin(args.to_vec());
        let other = ["--side", "left", "--secret", OTHER].map(String::from);
        let as_given = secret_to_stdin(other.to_vec());
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(from_good.unwrap().secret.as_deref(), Some(SECRET));
        assert_eq!(again.unwrap().secret.as_deref(), Some(SECRET));
        for e in &errors[..2] {
            assert!(e.starts_with("--secret-file: not a secret made"), "{e}");
            assert!(!e.contains("hunter2"), "{e}");
        }
        assert!(errors[2].starts_with("--secret-file: ") && errors[2].contains("none"));
        assert_eq!(
            to_new,
            (
                ["--secret-file", "-", "--side", "left"]
                    .map(String::from)
                    .to_vec(),
                Some(SECRET.to_string())
            )
        );
        assert_eq!(as_given, (other.to_vec(), None));
        for known in [SERVER_OPTIONS, CLIENT_OPTIONS] {
            assert!(crate::options(&args[..2], known).is_ok());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_saved_value_never_cuts_the_file_short_and_keeps_a_link_to_it() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("floe-save-whole-{}", std::process::id()));
        fs::create_dir_all(dir.join("floe")).unwrap();
        fs::create_dir_all(dir.join("dots")).unwrap();
        let path = dir.join("floe/floe.conf");
        let real = dir.join("dots/real.conf");
        // Through two links, each from its own folder.
        symlink("../dots/link.conf", &path).unwrap();
        symlink("real.conf", dir.join("dots/link.conf")).unwrap();
        fs::write(&real, "side = top\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o644)).unwrap();
        let mut before = fs::File::open(&real).unwrap();
        save_value(&path, "secret", SECRET).unwrap();
        // The file from before is whole: it was not written over.
        let mut old = String::new();
        io::Read::read_to_string(&mut before, &mut old).unwrap();
        let is_link = |p: &Path| fs::symlink_metadata(p).unwrap().is_symlink();
        let links = [is_link(&path), is_link(&dir.join("dots/link.conf"))];
        let text = fs::read_to_string(&real).unwrap();
        let mode = fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        // One that leads to no file yet makes it there.
        fs::remove_file(&real).unwrap();
        save_value(&path, "side", "left").unwrap();
        let made = fs::read_to_string(&real).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(old, "side = top\n");
        assert_eq!(links, [true, true]);
        assert_eq!(text, format!("side = top\nsecret = {SECRET}\n"));
        assert_eq!(mode, 0o600);
        assert_eq!(made, "side = left\n");
    }

    #[test]
    fn save_value_makes_the_folder_and_a_private_file() {
        let dir = std::env::temp_dir().join(format!("floe-config-test-{}", std::process::id()));
        let path = dir.join("floe").join("floe.conf");
        save_value(&path, "secret", SECRET).unwrap();
        fs::write(
            &path,
            format!("side = top\n{}", fs::read_to_string(&path).unwrap()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }
        save_value(&path, "secret", OTHER).unwrap();
        let cfg = load(&path).unwrap();
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(&path).unwrap().permissions().mode() & 0o777
        };
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(cfg.secret.as_deref(), Some(OTHER));
        assert_eq!(cfg.side, Some(Side::Top));
        #[cfg(unix)]
        assert_eq!(mode, 0o600);
        assert_eq!(load(&path).unwrap(), Config::default());
    }

    #[cfg(unix)]
    #[test]
    fn a_settings_file_others_can_read_is_taken_from_them_as_it_is_read() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("floe-conf-mode-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let (path, link) = (dir.join("floe.conf"), dir.join("link.conf"));
        fs::write(&path, format!("secret = {SECRET}\n")).unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        // Read at `at` with `mode`: the mode after.
        let after = |at: &Path, mode: u32| {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(load(at).unwrap().secret.as_deref(), Some(SECRET));
            fs::metadata(&path).unwrap().permissions().mode() & 0o777
        };
        let modes = [
            after(&path, 0o644),
            after(&path, 0o444),
            after(&path, 0o600),
            after(&link, 0o664),
        ];
        fs::remove_dir_all(&dir).unwrap();
        // One kept from being written stays so.
        assert_eq!(modes, [0o600, 0o400, 0o600, 0o600]);
    }

    /// `/proc` takes no change of permissions, not even from root.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_settings_file_that_stays_open_to_others_is_still_read() {
        let path = Path::new("/proc/sys/kernel/ostype");
        let e = load(path).unwrap_err();
        assert!(matches!(e, Error::File(..)), "read, and not settings: {e}");
    }

    #[test]
    fn clients_are_placed_by_name() {
        let text = format!(
            "secret = {SECRET}\n\
             client.laptop.side = right\n\
             client.tab.of = laptop\n\
             client.tab.side = bottom\n\
             client.tab.align = center\n\
             client.tab.offset = -20\n\
             client.laptop.server_monitor = 1\n\
             client.desk.pc.side = left\n\
             client.desk.pc.of = Server\n"
        );
        let cfg = parse(&text).unwrap();
        assert_eq!(cfg.clients.len(), 3);
        assert_eq!(cfg.clients[2].name, "desk.pc");
        let s = server_settings(Config::default(), cfg, None, id()).unwrap();
        let named = |name: &str, of: Option<&str>, side| Placement {
            name: Some(name.into()),
            of: of.map(String::from),
            side,
            align: Align::Proportional,
            offset: 0,
            server_monitor: None,
            split: None,
        };
        assert_eq!(
            s.clients,
            vec![
                Placement {
                    server_monitor: Some(1),
                    ..named("laptop", None, Side::Right)
                },
                Placement {
                    align: Align::Center,
                    offset: -20,
                    ..named("tab", Some("laptop"), Side::Bottom)
                },
                named("desk.pc", None, Side::Left),
            ]
        );
    }

    #[test]
    fn single_client_keys_still_place_one_client_next_to_the_others() {
        let file = parse(&format!(
            "secret = {SECRET}\nside = top\nalign = top\noffset = 7\nclient.a.side = left\n"
        ))
        .unwrap();
        let s = server_settings(Config::default(), file.clone(), None, id()).unwrap();
        assert_eq!(s.clients.len(), 2);
        assert_eq!(
            s.clients[0],
            Placement {
                align: Align::Top,
                offset: 7,
                ..Placement::unnamed(Side::Top)
            }
        );
        assert_eq!(s.clients[1].name.as_deref(), Some("a"));
        // Only named clients: no --side needed.
        let named = parse(&format!("secret = {SECRET}\nclient.a.side = left\n")).unwrap();
        let s = server_settings(Config::default(), named, None, id()).unwrap();
        assert_eq!(s.clients.len(), 1);
        // The command line --side replaces the file's unnamed client only.
        let s = server_settings(opts(&[("--side", "right")]), file, None, id()).unwrap();
        assert_eq!(s.clients[0].side, Side::Right);
        assert_eq!(s.clients[1].side, Side::Left);
    }

    #[test]
    fn split_puts_the_server_between_a_clients_monitors() {
        let settings = |text: &str| {
            server_settings(
                Config::default(),
                parse(&format!("secret = {SECRET}\n{text}"))?,
                None,
                id(),
            )
            .map(|s| s.clients)
        };
        let c = settings("side = right\nsplit = 1\n").unwrap();
        assert_eq!(
            c,
            [Placement {
                split: Some(1),
                ..Placement::unnamed(Side::Right)
            }]
        );
        let c = settings("client.mac.side = left\nclient.mac.split = 15\nclient.pc.side = top\nclient.pc.of = mac\n")
            .unwrap();
        assert_eq!((c[0].split, c[1].split), (Some(15), None));
        // Without it, as before.
        let c = settings("side = right\n").unwrap();
        assert_eq!(c, [Placement::unnamed(Side::Right)]);
        for (text, want) in [
            (
                "side = right\nsplit = 0\n",
                "line 3: split \"0\" is not a number from 1 to 15",
            ),
            ("side = right\nsplit = 16\n", "line 3: split \"16\""),
            ("side = right\nsplit = -1\n", "line 3: split \"-1\""),
            ("client.a.split = x\n", "line 2: split \"x\""),
            (
                "split = 1\n",
                "align, offset, server_monitor and split need --side",
            ),
            (
                "client.a.side = left\nclient.b.side = top\nclient.b.of = a\nclient.b.split = 1\n",
                "client b: split is only for a client next to the server",
            ),
        ] {
            let e = settings(text).unwrap_err().to_string();
            assert!(e.starts_with(want), "{text:?}: {e}");
        }
        // Next to the server by name is next to the server.
        assert!(
            settings("client.a.side = left\nclient.a.of = server\nclient.a.split = 1\n").is_ok()
        );
    }

    #[test]
    fn client_key_errors() {
        let cases = [
            (
                "client.a.colour = red\n",
                "line 1: unknown key \"client.a.colour\"",
            ),
            ("client.a.side = middle\n", "line 1: unknown side"),
            ("client..side = left\n", "line 1: client name \"\""),
            ("client.a b.side = left\n", "line 1: client name \"a b\""),
            (
                "client.server.side = left\n",
                "line 1: \"server\" cannot be",
            ),
            ("client.a.offset = x\n", "line 1: \"x\""),
            (
                "client.a.of = two words\n",
                "line 1: client name \"two words\"",
            ),
            (
                "client.a.side = left\nclient.a.side = right\n",
                "line 2: client.a.side is already set on line 1",
            ),
            (
                "client.side = left\n",
                "line 1: unknown key \"client.side\"",
            ),
        ];
        for (text, want) in cases {
            match parse(text) {
                Err(e) => assert!(e.to_string().starts_with(want), "{text:?}: {e}"),
                Ok(c) => panic!("{text:?} parsed as {c:?}"),
            }
        }
        let settings = |text: &str| {
            server_settings(
                Config::default(),
                parse(&format!("secret = {SECRET}\n{text}")).unwrap(),
                None,
                id(),
            )
        };
        assert_eq!(
            settings("client.a.of = b\n").unwrap_err().to_string(),
            "client.a.side is required"
        );
        assert_eq!(
            settings("client.a.side = left\nclient.a.of = b\n")
                .unwrap_err()
                .to_string(),
            "client a is next to \"b\", which is not placed"
        );
        assert_eq!(
            settings(
                "client.a.side = left\nclient.a.of = b\nclient.b.side = left\nclient.b.of = a\n"
            )
            .unwrap_err()
            .to_string(),
            "client a does not lead back to the server"
        );
        assert_eq!(
            settings("align = top\nclient.a.side = left\n")
                .unwrap_err()
                .to_string(),
            "align, offset, server_monitor and split need --side"
        );
        assert_eq!(
            settings("client.a.side = left\nclient.a.offset = 3\n")
                .unwrap_err()
                .to_string(),
            "client a: offset needs align = top, center or bottom"
        );
    }

    #[test]
    fn client_names_take_letters_of_any_script_as_the_settings_window_does() {
        let long = "가나다라마바사아자차카타";
        let text = format!(
            "client.노트북.side = left\nclient.{long}.side = top\nclient.{long}.of = 노트북\n\
             client.old-pc_2.side = right\n"
        );
        let cfg = parse(&text).unwrap();
        let names: Vec<_> = cfg.clients.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["노트북", long, "old-pc_2"]);
        assert_eq!(cfg.clients[1].of.as_deref(), Some("노트북"));
        let max = "가".repeat(NAME_MAX);
        assert!(parse(&format!("client.{max}.side = left\n")).is_ok());
        for bad in [
            "client.a\u{202e}b.side = left\n".to_string(),
            "client.a\u{7}b.side = left\n".into(),
            "client.a=b.side = left\n".into(),
            "client.노트북.of = 노 트북\n".into(),
            "client.SERVER.side = left\n".into(),
        ] {
            assert!(parse(&bad).is_err(), "{bad:?}");
        }
        for name in ["노트북", long, "desk-2", "a.b", "x"] {
            assert!(name_chars_ok(name), "{name}");
        }
        for name in ["", "a b", "a#b", "a=b", "a\tb", "a\u{200f}b"] {
            assert!(!name_chars_ok(name), "{name:?}");
        }
    }

    #[test]
    fn a_long_name_written_before_names_had_a_limit_still_reads() {
        // ASCII names had no limit then; the settings window keeps new ones
        // to NAME_MAX.
        let long = format!("{}x", "desktop-livingroom-".repeat(4));
        assert!(long.chars().count() > NAME_MAX);
        let text = format!(
            "client.{long}.side = left\nclient.b.side = top\nclient.b.of = {long}\n\
             client.{long}가.side = right\nname = {long}\nsecret = {SECRET}\n"
        );
        let cfg = parse(&text).unwrap();
        assert_eq!(cfg.clients[0].name, long);
        assert_eq!(cfg.clients[1].of.as_deref(), Some(long.as_str()));
        assert_eq!(cfg.clients[2].name, format!("{long}가"));
        assert_eq!(cfg.name.as_deref(), Some(long.as_str()));
        let s = server_settings(Config::default(), cfg, None, id()).unwrap();
        assert_eq!(s.clients[0].name.as_deref(), Some(long.as_str()));
        assert!(name_chars_ok(&long));
        assert!(!name_ok(&long));
        assert!(name_ok(&"가".repeat(NAME_MAX)));
    }

    #[test]
    fn names_read_in_nfc_however_they_were_composed() {
        // 노트북 as jamo, as macOS keeps many file names.
        let nfd = "\u{1102}\u{1169}\u{1110}\u{1173}\u{1107}\u{116e}\u{11a8}";
        let text = format!(
            "client.{nfd}.side = left\nclient.b.side = top\nclient.b.of = {nfd}\nname = {nfd}\n"
        );
        let cfg = parse(&text).unwrap();
        assert_eq!(cfg.clients[0].name, "노트북");
        assert_eq!(cfg.clients[1].of.as_deref(), Some("노트북"));
        assert_eq!(cfg.name.as_deref(), Some("노트북"));
        // An accent apart from its letter is no letter on its own.
        let cfg = parse("client.cafe\u{301}.side = left\n").unwrap();
        assert_eq!(cfg.clients[0].name, "caf\u{e9}");
    }

    #[test]
    fn config_lines_read_back_the_same() {
        let placements = vec![
            Placement {
                align: Align::Bottom,
                offset: -4,
                server_monitor: Some(2),
                ..Placement::unnamed(Side::Left)
            },
            Placement {
                name: Some("a".into()),
                of: None,
                side: Side::Right,
                align: Align::Proportional,
                offset: 0,
                server_monitor: None,
                split: Some(2),
            },
            Placement {
                name: Some("b-2".into()),
                of: Some("a".into()),
                side: Side::Top,
                align: Align::Center,
                offset: 12,
                server_monitor: None,
                split: None,
            },
        ];
        let mut text = format!("secret = {SECRET}\n");
        for p in &placements {
            for (k, v) in p.config_lines() {
                text = set_value(&text, &k, &v);
            }
        }
        assert!(text.contains("client.b-2.of = a\n"), "{text}");
        assert!(text.contains("\nside = left\n"), "{text}");
        assert!(!text.contains("client.a.align"), "{text}");
        let s = server_settings(Config::default(), parse(&text).unwrap(), None, id()).unwrap();
        assert_eq!(s.clients, placements);
    }

    #[test]
    fn update_check_and_how_often_are_read_and_written_back() {
        let cfg = parse("update_check = off\nupdate_check_every = 1d\n").unwrap();
        assert_eq!(
            (cfg.update_check, cfg.update_check_every),
            (Some(false), Some(24))
        );
        assert_eq!(
            Config::default()
                .update_check_every
                .unwrap_or(UPDATE_EVERY_HOURS),
            6
        );
        let e = parse("update_check = yes\n").unwrap_err().to_string();
        assert!(e.contains("line 1") && e.contains("update_check"), "{e}");
        for (text, want) in [
            ("1h", Ok(1)),
            ("6h", Ok(6)),
            ("12H", Ok(12)),
            ("1d", Ok(24)),
            ("1w", Ok(168)),
            (" 2 d ", Ok(48)),
            ("0h", Err(())),
            ("6", Err(())),
            ("h", Err(())),
            ("-1h", Err(())),
            ("1y", Err(())),
            ("53w", Err(())),
            ("99999999999w", Err(())),
        ] {
            assert_eq!(parse_every(text).map_err(|_| ()), want, "{text}");
        }
        for hours in [1, 6, 12, 24, 48, 168, 336, 30] {
            assert_eq!(parse_every(&every_value(hours)), Ok(hours), "{hours}");
        }
        assert_eq!(every_value(168), "1w");
        assert_eq!(every_value(24), "1d");
        assert_eq!(every_value(6), "6h");
    }

    #[test]
    fn how_the_cursor_crosses_is_read() {
        use proto::{Cross, Crossing};
        let of = |text: &str| parse(text).unwrap().crossing();
        let combo = |s: &str| s.parse::<proto::Combo>().unwrap();
        assert_eq!(of(""), Crossing::default());
        assert_eq!(of("cross = held\n").cross, Cross::Held(combo("ctrl")));
        assert_eq!(
            of("cross = held\ncross_keys = ctrl+shift\nnext_screen_hotkey = ctrl+alt+right\n"),
            Crossing {
                cross: Cross::Held(combo("ctrl+shift")),
                next_screen: Some(combo("ctrl+alt+right")),
            }
        );
        // Kept, and without effect, while the cursor crosses freely.
        assert_eq!(of("cross_keys = alt\n").cross, Cross::Free);
        assert_eq!(of("cross = hotkey\n").cross, Cross::HotkeyOnly);
        assert_eq!(of("next_screen_hotkey = off\n").next_screen, None);
        for bad in [
            "cross = maybe\n",
            "cross_keys = a\n",
            "cross_keys = off\n",
            "next_screen_hotkey = shift+a\n",
            "next_screen_hotkey = ctrl\n",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn swap_control_command_is_on_or_off_and_off_when_left_out() {
        assert_eq!(parse("").unwrap().swap_control_command, None);
        assert_eq!(
            parse("swap_control_command = on\n")
                .unwrap()
                .swap_control_command,
            Some(true)
        );
        assert_eq!(
            parse("swap_control_command = off\n")
                .unwrap()
                .swap_control_command,
            Some(false)
        );
        assert_eq!(
            parse("swap_control_command = yes\n").unwrap_err(),
            Error::Line(
                1,
                Box::new(Error::Key(
                    "swap_control_command".into(),
                    Box::new(Error::NotOnOff("yes".into()))
                ))
            )
        );
        let file = parse("swap_control_command = on\n").unwrap();
        assert_eq!(
            Config::default().over(file).swap_control_command,
            Some(true)
        );
    }

    #[test]
    fn reverse_wheel_is_on_or_off_and_off_when_left_out() {
        assert_eq!(parse("").unwrap().reverse_wheel, None);
        assert_eq!(
            parse("reverse_wheel = on\n").unwrap().reverse_wheel,
            Some(true)
        );
        assert_eq!(
            parse("reverse_wheel = off\n").unwrap().reverse_wheel,
            Some(false)
        );
        assert_eq!(
            parse("reverse_wheel = yes\n").unwrap_err(),
            Error::Line(
                1,
                Box::new(Error::Key(
                    "reverse_wheel".into(),
                    Box::new(Error::NotOnOff("yes".into()))
                ))
            )
        );
        let file = parse("reverse_wheel = on\n").unwrap();
        assert_eq!(Config::default().over(file).reverse_wheel, Some(true));
    }

    #[test]
    fn notify_and_max_copy_size_are_read() {
        let cfg = parse("notify = off\nmax_copy_size = 64G\n").unwrap();
        assert_eq!(
            (cfg.notify, cfg.max_copy_size),
            (Some(false), Some(64 << 30))
        );
        let cfg = parse("notify = on\nmax_copy_size = off\n").unwrap();
        assert_eq!((cfg.notify, cfg.max_copy_size), (Some(true), None));
        assert!(
            parse("notify = maybe\n")
                .unwrap_err()
                .to_string()
                .contains("line 1")
        );
        assert!(parse("max_copy_size = 12X\n").is_err());
        for (text, want) in [
            ("100", Some(100)),
            ("64G", Some(64 << 30)),
            ("64gb", Some(64 << 30)),
            ("64 GiB", Some(64 << 30)),
            ("1536m", Some(1536 << 20)),
            ("2T", Some(2 << 40)),
            ("OFF", None),
        ] {
            assert_eq!(parse_size(text), Ok(want), "{text}");
        }
        for bad in ["", "0", "G", "-1", "1.5G", "99999999999T"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        for n in [100u64, 1536 << 20, 64 << 30, 2 << 40, (64 << 30) + 1] {
            assert_eq!(parse_size(&size_value(n)), Ok(Some(n)));
        }
        assert_eq!(size_value(64 << 30), "64G");
        assert_eq!(size_value(1536 << 20), "1536M");
    }

    #[test]
    fn secure_desktop_is_read_and_left_out_means_none() {
        assert_eq!(parse("").unwrap().secure_desktop, None);
        assert_eq!(
            parse("secure_desktop = off\n").unwrap().secure_desktop,
            Some(false)
        );
        assert_eq!(
            parse("secure_desktop = on\n").unwrap().secure_desktop,
            Some(true)
        );
        let e = parse("secure_desktop = yes\n").unwrap_err();
        assert_eq!(
            e,
            Error::Line(1, Box::new(Error::BadSecureDesktop("yes".into())))
        );
        let file = parse("secure_desktop = off\n").unwrap();
        assert_eq!(Config::default().over(file).secure_desktop, Some(false));
    }

    #[test]
    fn the_theme_is_light_dark_or_left_to_the_system() {
        assert_eq!(parse("").unwrap().theme, None);
        assert_eq!(parse("theme = system\n").unwrap().theme, None);
        assert_eq!(
            parse("theme = light\n").unwrap().theme.as_deref(),
            Some("light")
        );
        assert_eq!(
            parse("theme = dark\n").unwrap().theme.as_deref(),
            Some("dark")
        );
        assert_eq!(
            parse("theme = Dark\n").unwrap_err(),
            Error::Line(1, Box::new(Error::BadTheme("Dark".into())))
        );
        let file = parse("theme = dark\n").unwrap();
        assert_eq!(Config::default().over(file).theme.as_deref(), Some("dark"));
    }

    #[test]
    fn only_what_is_read_as_it_starts_runs_it_again() {
        let text =
            format!("role = server\nsecret = {SECRET}\nlanguage = en\nclient.desk.side = right\n");
        let base = parse(&text).unwrap();
        let with = |key: &str, value: &str| parse(&set_value(&text, key, value)).unwrap();
        assert!(!base.reruns(&base), "no change");
        assert!(!base.reruns(&parse(&format!("# saved\n{text}")).unwrap()));
        let no_role = parse(&text.replace("role = server\n", "")).unwrap();
        assert!(!no_role.reruns(&base), "the role written out");
        // Taken as it goes: the copies going go on.
        for (key, value) in [
            ("language", "ko"),
            ("language", "system"),
            ("theme", "dark"),
            ("notify", "off"),
            ("max_copy_size", "1G"),
            ("secure_desktop", "off"),
            ("update_check", "off"),
            ("update_check_every", "1d"),
            ("swap_control_command", "on"),
            ("reverse_wheel", "on"),
            ("cross", "held"),
            ("cross_keys", "alt"),
            ("next_screen_hotkey", "ctrl+alt+right"),
            // Written out as the settings window does, meaning the same.
            ("listen", "0.0.0.0:24900"),
            ("client.desk.align", "proportional"),
            ("client.desk.of", "server"),
            ("client.desk.offset", "0"),
            // Another role starts the other program instead (`main`).
            ("role", "client"),
        ] {
            assert!(!base.reruns(&with(key, value)), "{key}");
        }
        // Read only as it starts.
        for (key, value) in [
            ("secret", OTHER),
            ("listen", "0.0.0.0:25000"),
            ("client.desk.side", "left"),
            ("client.desk.align", "center"),
            ("client.laptop.side", "left"),
            ("side", "left"),
            ("server", "example.invalid"),
            ("name", "desk"),
            ("client.desk.of", "laptop"),
        ] {
            assert!(base.reruns(&with(key, value)), "{key}");
        }
        // A layout refused as it was and as it is: running again tells nothing new.
        let refused = parse("align = center\n").unwrap();
        assert!(!refused.reruns(&parse("align = center\nnotify = off\n").unwrap()));
        assert!(refused.reruns(&parse("side = left\nalign = center\n").unwrap()));
    }
}
