//! Updates from the project's GitHub releases.
//!
//! The info window asks for the latest release when it opens. A newer one is
//! offered there; nothing is installed until it is chosen. Installing
//! downloads `SHA256SUMS` of the release and `SHA256SUMS.sig`, and believes
//! the checksums only once the release key's signature over them matches and
//! their version line names the release's tag (`release_sums`). A release
//! without the signature or the line, every one made before them, is not
//! installed here: it can still be downloaded by hand. Then it downloads the
//! program for this system, checks its SHA-256 against its line there, and
//! puts it in place of this one: on Windows by moving the running file aside
//! to `floe.old.exe` first, as a running program cannot be overwritten there,
//! elsewhere through a file beside it renamed over it. On macOS a Floe that
//! runs from its app bundle downloads the release's Floe.app instead
//! (`floe-macos-ARCH.app.zip`) and swaps the whole bundle for it at once, so
//! the bundle stays as it was signed. A running server or client then starts
//! again with it: touching the settings file asks it to, as a saved change
//! does.
//!
//! Releases keep the macOS program alone (`floe-macos-ARCH`) too: Floe 0.1
//! updates to that, over the program it installed as `~/.local/bin/floe`,
//! and the newer program moves itself into the bundle when it starts there
//! ([`clean_old`]), taking the release's Floe.app of its own version
//! (`own_bundle`).
//!
//! A Floe a .deb or .rpm put in /usr is updated with the release's own
//! package instead: the one of this architecture, checked against the same
//! signed SHA256SUMS, written to a fresh private folder and installed with
//! the system's package tool (`apt-get`, `dnf` or `zypper`) run as root
//! through `pkexec`, which asks for the password in a window of the
//! desktop. What root installs is a copy of its own that has the SHA-256
//! checked before ([`ROOT_INSTALL`]). When that cannot go (no pkexec, the
//! prompt closed, the password refused, the tool failed), the package stays
//! where it was written and the error gives the command that installs it by
//! hand. A Floe that
//! another package manager keeps (Homebrew, Scoop, winget, the AUR) is not
//! updated here: the error names the command that updates it there.
//!
//! A development build (the `dev` feature, which `make build` turns on)
//! installs a release on its checksum alone, without the signature: it is
//! built where the release key may not be, and is not one to run where a
//! release is trusted. It says so in the log when it installs. It also asks
//! `FLOE_LATEST` instead of GitHub for the latest release when that is set,
//! a `file://` JSON as GitHub gives it too, to try updates without a newer
//! release on GitHub.

#[path = "release_sums.rs"]
pub mod release_sums;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

/// Beside the settings file after an update: the running server or client
/// starts the new program instead of applying the settings in place.
pub const RESTART_MARK: &str = "restart";

const LATEST_URL: &str = "https://api.github.com/repos/jollaman999/floe/releases/latest";
/// Where a release that cannot be checked here can be downloaded by hand.
pub const RELEASES_PAGE: &str = "https://github.com/jollaman999/floe/releases";
/// Whether the signature over `SHA256SUMS` is checked: all but `dev` builds.
const CHECK_SIGNATURE: bool = !cfg!(feature = "dev");
/// Largest `SHA256SUMS.sig` taken: it is 64 bytes.
const SIG_LIMIT: u64 = 1 << 10;
/// How long asking for a small file (what is out, the checksums) may take.
const ASKING: Limits = Limits {
    whole: Duration::from_secs(60),
    still: Duration::from_secs(60),
};
/// How long downloading a program or package may take: a slow connection
/// goes on for as long as something comes, but not for ever.
const DOWNLOADING: Limits = Limits {
    whole: Duration::from_secs(60 * 60),
    still: Duration::from_secs(60),
};
/// Largest download taken: the program, or its bundle zipped, is a few MiB.
const LIMIT: u64 = 64 << 20;

/// The release asset for this system: the program, or on macOS when it
/// runs from its app bundle, the zipped bundle.
fn asset_name() -> Option<&'static str> {
    asset_for(
        std::env::consts::OS,
        std::env::consts::ARCH,
        crate::install::running_bundle().is_some(),
    )
}

fn asset_for(os: &str, arch: &str, bundle: bool) -> Option<&'static str> {
    match (os, arch, bundle) {
        ("windows", "x86_64", _) => Some("floe-windows-x86_64.exe"),
        ("windows", "aarch64", _) => Some("floe-windows-aarch64.exe"),
        ("linux", "x86_64", _) => Some("floe-linux-x86_64"),
        ("linux", "aarch64", _) => Some("floe-linux-aarch64"),
        ("macos", "aarch64", false) => Some("floe-macos-aarch64"),
        ("macos", "x86_64", false) => Some("floe-macos-x86_64"),
        ("macos", "aarch64", true) => Some("floe-macos-aarch64.app.zip"),
        ("macos", "x86_64", true) => Some("floe-macos-x86_64.app.zip"),
        _ => None,
    }
}

/// Why looking for or installing an update did not go. Said in English by
/// [`std::fmt::Display`], as the log has it; the info window says it in its
/// own language. What the network or the system said is kept as it said it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// No release is made for this system.
    NoRelease,
    /// No Floe.app release is made for this system.
    NoAppRelease,
    /// Asking for `url` failed: what was said.
    Get(String, String),
    /// Reading `url` failed: what was said.
    Read(String, String),
    /// `url` is larger than `.1` bytes.
    TooLarge(String, u64),
    /// The latest release names no tag.
    NoTag,
    /// The release `tag` has no `name` or no SHA256SUMS.
    NoAsset { tag: String, name: String },
    /// The release `.0` has no SHA256SUMS.sig.
    NoSig(String),
    /// The SHA256SUMS of release `.0` is not signed by the release key.
    BadSig(String),
    /// The version line of release `.0`'s SHA256SUMS is refused.
    Version(String, release_sums::SumsError),
    /// A package manager keeps this Floe: `by`, updated with `update`.
    Managed { by: &'static str, update: String },
    /// Installing the release's package did not go, for `why`; `command`
    /// installs it by hand, the package kept where it names it.
    Package {
        why: PackageFailure,
        command: String,
    },
    /// Writing the package downloaded to `.0` failed: what the system said.
    Keep(PathBuf, String),
    /// SHA256SUMS has no line for `.0`.
    NoSum(String),
    /// `name` has the SHA-256 `got`, the release says `want`.
    SumDiffers {
        name: String,
        got: String,
        want: String,
    },
    /// The package `.0` was not the one checked any more when root was to
    /// install it.
    Changed(String),
    /// Where this program is is not known: what the system said.
    NoProgram(String),
    /// Putting the new program at `.0` failed: what the system said.
    Replace(PathBuf, String),
    /// Putting the new bundle at `.0` failed.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    ReplaceBundle(PathBuf, crate::install::Error),
    /// Reading this program at `.0` failed: what the system said.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    ReadSelf(PathBuf, String),
    /// This program is not the release's `.0`.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    NotRelease(String, Box<Error>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::NoRelease => f.write_str("no release for this system"),
            Error::NoAppRelease => f.write_str("no Floe.app for this system"),
            Error::Get(url, e) => write!(f, "cannot get {url}: {e}"),
            Error::Read(url, e) => write!(f, "cannot read {url}: {e}"),
            Error::TooLarge(url, limit) => write!(f, "{url} is larger than {limit} bytes"),
            Error::NoTag => f.write_str("no tag in the latest release"),
            Error::NoAsset { tag, name } => write!(f, "release {tag} has no {name} or SHA256SUMS"),
            Error::NoSig(tag) => write!(
                f,
                "release {tag} has no SHA256SUMS.sig, so it cannot be checked and is not \
                 installed; download it by hand from {RELEASES_PAGE}"
            ),
            Error::BadSig(tag) => write!(
                f,
                "the SHA256SUMS of release {tag} is not signed by the release key: \
                 its SHA256SUMS.sig does not match it; not installed"
            ),
            Error::Version(tag, e) => write!(
                f,
                "release {tag}: {e}; not installed, download it by hand from {RELEASES_PAGE}"
            ),
            Error::Managed { by, update } => {
                write!(
                    f,
                    "this Floe was installed with {by}: update it there ({update})"
                )
            }
            Error::Package { why, command } => write!(
                f,
                "{why}. Install it by hand: {command}; or download it from {RELEASES_PAGE}"
            ),
            Error::Keep(p, e) => write!(f, "{}: {e}", p.display()),
            Error::NoSum(name) => write!(f, "SHA256SUMS has no line for {name}"),
            Error::SumDiffers { name, got, want } => {
                write!(f, "{name}: SHA-256 {got}, the release says {want}")
            }
            Error::Changed(name) => write!(
                f,
                "{name} changed after it was checked, so it was not installed: another program \
                 may have replaced it. Update again, or download it from {RELEASES_PAGE}"
            ),
            Error::NoProgram(e) => f.write_str(e),
            Error::Replace(p, e) => write!(f, "replacing {}: {e}", p.display()),
            Error::ReplaceBundle(p, e) => write!(f, "replacing {}: {e}", p.display()),
            Error::ReadSelf(p, e) => write!(f, "{}: {e}", p.display()),
            Error::NotRelease(alone, e) => {
                write!(f, "this program is not the release's {alone} ({e})")
            }
        }
    }
}

/// Why installing a release's package through pkexec did not go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PackageFailure {
    /// pkexec, which asks for the password, is not on this system.
    NoPkexec,
    /// The password prompt was closed (pkexec's 126).
    Cancelled,
    /// The password was refused or could not be asked for (pkexec's 127).
    NotAuthorized,
    /// The package tool ran and failed: what it or the system said.
    Failed(String),
}

impl std::fmt::Display for PackageFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PackageFailure::NoPkexec => {
                f.write_str("pkexec is not installed, so the password cannot be asked for")
            }
            PackageFailure::Cancelled => f.write_str("the password prompt was cancelled"),
            PackageFailure::NotAuthorized => f.write_str(
                "not authorized: the password was wrong, or no password prompt can show here",
            ),
            PackageFailure::Failed(e) => write!(f, "installing the package failed: {e}"),
        }
    }
}

/// For the input helper's log, which says errors as text.
impl From<Error> for String {
    fn from(e: Error) -> String {
        e.to_string()
    }
}

/// A newer release: its version and where its program, checksums and their
/// signature are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    tag: String,
    program_url: String,
    sums_url: String,
    sig_url: Option<String>,
    /// Every file of the release, as where it is downloaded: its package
    /// for a Floe that a .deb or .rpm put in place is among them.
    urls: Vec<String>,
    /// What changed in it, a line each, as its page says ([`changes`]).
    pub notes: Vec<String>,
}

/// How long getting a file may take.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// All of it.
    whole: Duration,
    /// Nothing coming, or no connection.
    still: Duration,
}

fn agent() -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(provider)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(format!("floe/{}", env!("CARGO_PKG_VERSION")))
        .https_only(true)
        .build()
        .new_agent()
}

fn get(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, Error> {
    get_limited(agent, url, LIMIT, ASKING)
}

/// [`get`] for a program or package, which takes long on a slow connection.
fn download(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, Error> {
    let got = get_limited(agent, url, LIMIT, DOWNLOADING);
    TO_GET.store(0, Relaxed);
    got
}

/// How much of the program or package being downloaded came, and its size: 0
/// while none is, or it is not known.
static GOT: AtomicU64 = AtomicU64::new(0);
static TO_GET: AtomicU64 = AtomicU64::new(0);

/// How many bytes of the program or package being downloaded came, and of how
/// many; `None` while none is.
pub fn downloaded() -> Option<(u64, u64)> {
    let all = TO_GET.load(Relaxed);
    (all > 0).then(|| (GOT.load(Relaxed).min(all), all))
}

/// Reads all of `from`, counting for [`downloaded`] what came.
fn read_counted(mut from: impl std::io::Read, all: u64) -> std::io::Result<Vec<u8>> {
    GOT.store(0, Relaxed);
    TO_GET.store(all, Relaxed);
    let mut bytes = Vec::new();
    let mut part = vec![0; 64 * 1024];
    loop {
        match from.read(&mut part) {
            Ok(0) => return Ok(bytes),
            Ok(n) => {
                bytes.extend_from_slice(&part[..n]);
                GOT.store(bytes.len() as u64, Relaxed);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn get_limited(
    agent: &ureq::Agent,
    url: &str,
    limit: u64,
    within: Limits,
) -> Result<Vec<u8>, Error> {
    // A development build may take a release from a folder (see
    // `releases_base`).
    if !CHECK_SIGNATURE && let Some(path) = url.strip_prefix("file://") {
        let bytes = std::fs::read(path).map_err(|e| Error::Read(url.into(), e.to_string()))?;
        if bytes.len() as u64 > limit {
            return Err(Error::TooLarge(url.into(), limit));
        }
        return Ok(bytes);
    }
    let mut resp = agent
        .get(url)
        .config()
        .timeout_global(Some(within.whole))
        .timeout_resolve(Some(within.still))
        .timeout_connect(Some(within.still))
        .timeout_per_read(Some(within.still))
        .timeout_per_write(Some(within.still))
        .build()
        .header(
            "Accept",
            "application/vnd.github+json, application/octet-stream",
        )
        .call()
        .map_err(|e| Error::Get(url.into(), e.to_string()))?;
    let failed = |e: String| Error::Read(url.into(), e);
    if within.whole == DOWNLOADING.whole {
        let all = resp.body().content_length().unwrap_or(0);
        let body = resp.body_mut().with_config().limit(limit).reader();
        return read_counted(body, all).map_err(|e| failed(e.to_string()));
    }
    resp.body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| failed(e.to_string()))
}

/// The string values of `"key": "..."` in `json`, in order. Enough for
/// GitHub's release JSON, whose values here have no escapes.
fn values<'a>(json: &'a str, key: &str) -> Vec<&'a str> {
    let pat = format!("\"{key}\"");
    let mut out = Vec::new();
    let mut rest = json;
    while let Some(i) = rest.find(&pat) {
        rest = &rest[i + pat.len()..];
        let after = rest.trim_start();
        let Some(after) = after.strip_prefix(':') else {
            continue;
        };
        let after = after.trim_start();
        if let Some(v) = after.strip_prefix('"')
            && let Some(end) = v.find('"')
        {
            out.push(&v[..end]);
        }
    }
    out
}

/// The first `"key": "..."` in `json`, its escapes read.
fn text_of(json: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let after = json[json.find(&pat)? + pat.len()..].trim_start();
    let mut chars = after
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?
        .chars();
    let mut units: Vec<u16> = Vec::new();
    loop {
        let c = match chars.next()? {
            '"' => return Some(String::from_utf16_lossy(&units)),
            '\\' => match chars.next()? {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                'b' | 'f' => ' ',
                'u' => {
                    let hex: String = chars.by_ref().take(4).collect();
                    units.push(u16::from_str_radix(&hex, 16).ok()?);
                    continue;
                }
                c => c,
            },
            c => c,
        };
        units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
    }
}

/// Most changes of a release shown, and the longest one, in characters.
const CHANGES: usize = 40;
const CHANGE_LONG: usize = 400;

/// What changed, from the text `page` of a release: the items of its lists
/// down to the files, without their markup.
fn changes(page: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    let mut in_item = false;
    for line in page.lines() {
        let text = line.trim();
        if let Some(title) = text.strip_prefix('#') {
            in_item = false;
            if title
                .trim_start_matches('#')
                .trim()
                .eq_ignore_ascii_case("files")
            {
                break;
            }
        } else if let Some(item) = text.strip_prefix("- ").or(text.strip_prefix("* ")) {
            items.push(item.trim().to_string());
            in_item = true;
        } else if text.is_empty() {
            in_item = false;
        } else if in_item && let Some(last) = items.last_mut() {
            // An item goes on where its line was broken.
            last.push(' ');
            last.push_str(text);
        }
    }
    items.truncate(CHANGES);
    items
        .iter()
        .map(|i| match plain(i) {
            t if t.chars().count() > CHANGE_LONG => {
                let cut: String = t.chars().take(CHANGE_LONG).collect();
                format!("{}\u{2026}", cut.trim_end())
            }
            t => t,
        })
        .filter(|t| !t.is_empty())
        .collect()
}

/// `text` without Markdown's marks for code and strong text, a link as what
/// it says, and no control characters.
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find('[') {
        let link = rest[i + 1..].split_once("](").and_then(|(said, after)| {
            let (_, after) = after.split_once(')')?;
            (!said.contains(['[', ']'])).then_some((said, after))
        });
        out.push_str(&rest[..i]);
        match link {
            Some((said, after)) => {
                out.push_str(said);
                rest = after;
            }
            None => {
                out.push('[');
                rest = &rest[i + 1..];
            }
        }
    }
    out.push_str(rest);
    out.replace("**", "")
        .chars()
        .filter(|c| *c != '`' && !c.is_control())
        .collect()
}

/// `a.b.c` as numbers, for comparing versions.
pub(crate) fn version_key(v: &str) -> Vec<u64> {
    v.trim_start_matches('v')
        .split(['.', '-'])
        .map_while(|p| p.parse().ok())
        .collect()
}

/// Where the latest release is asked for: GitHub, or in a development
/// build `FLOE_LATEST` when set.
fn latest_url() -> String {
    match std::env::var("FLOE_LATEST") {
        Ok(url) if !CHECK_SIGNATURE && !url.is_empty() => url,
        _ => LATEST_URL.to_string(),
    }
}

/// Asks GitHub for the latest release: `Some` when it is newer than this
/// program and has a program for this system.
pub fn check() -> Result<Option<Release>, Error> {
    let name = asset_name().ok_or(Error::NoRelease)?;
    let body = match get(&agent(), &latest_url()) {
        // No release made yet: nothing newer.
        Err(Error::Get(_, e)) if e.contains("404") => return Ok(None),
        r => r?,
    };
    let json = String::from_utf8_lossy(&body);
    let tag = values(&json, "tag_name")
        .first()
        .map(|s| s.to_string())
        .ok_or(Error::NoTag)?;
    if version_key(&tag) <= version_key(env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    let urls = values(&json, "browser_download_url");
    let find = |file: &str| url_of(&urls, file);
    let (Some(program_url), Some(sums_url)) = (find(name), find("SHA256SUMS")) else {
        return Err(Error::NoAsset {
            tag,
            name: name.to_string(),
        });
    };
    Ok(Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        sig_url: find("SHA256SUMS.sig"),
        tag,
        program_url,
        sums_url,
        urls: urls.iter().map(|u| u.to_string()).collect(),
        notes: text_of(&json, "body").map_or(Vec::new(), |b| changes(&b)),
    }))
}

impl Release {
    /// A release of `version` whose files are nowhere, for the windows'
    /// tests: installing it fails before downloading anything (no
    /// signature), or in a development build at its first file.
    #[cfg(test)]
    pub fn unreachable(version: &str) -> Release {
        let url = |f: &str| format!("file:///nonexistent/floe-test/{f}");
        Release {
            version: version.to_string(),
            tag: format!("v{version}"),
            program_url: url("floe-linux-x86_64"),
            sums_url: url("SHA256SUMS"),
            sig_url: None,
            urls: Vec::new(),
            notes: Vec::new(),
        }
    }
}

/// Where in `urls` the file `file` is.
fn url_of(urls: &[impl AsRef<str>], file: &str) -> Option<String> {
    urls.iter()
        .map(|u| u.as_ref())
        .find(|u| u.rsplit('/').next() == Some(file))
        .map(|u| u.to_string())
}

/// The SHA-256 `SHA256SUMS` gives for `file`, as hex.
fn sum_for<'a>(sums: &'a str, file: &str) -> Option<&'a str> {
    sums.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
        let mut parts = l.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == file).then_some(hash)
    })
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Holds the checksums of the release tagged `tag` to `sig`, the signature
/// `key` made over them (when `check_sig`), and their version line to `tag`.
/// The tag and the version line are held to each other in every build.
fn trust(
    sums: &[u8],
    sig: Option<&[u8]>,
    tag: &str,
    key: &[u8],
    check_sig: bool,
) -> Result<(), Error> {
    if check_sig {
        let sig = sig.ok_or_else(|| Error::NoSig(tag.to_string()))?;
        if !release_sums::verify(sums, sig, key) {
            return Err(Error::BadSig(tag.to_string()));
        }
    }
    release_sums::signed_version(sums, tag).map_err(|e| Error::Version(tag.to_string(), e))?;
    Ok(())
}

/// Downloads `rel`, checks it and puts it in place of this program. The
/// running server or client is not asked to start again with it yet:
/// [`restart_running`] does that once what goes with the update is done
/// (the input helper put in place too). A failure goes to the log as well
/// as back to the info window or the notification.
pub fn install_held(rel: &Release) -> Result<(), Error> {
    let r = install_checked(rel);
    if let Err(e) = &r {
        eprintln!("floe: update to {}: {e}", rel.tag);
    }
    r
}

/// How this Floe is updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Updater {
    /// By putting the release's program in place of this one.
    Itself,
    /// By installing the release's package with this tool, as root.
    Package(PackageTool),
    /// Not here: by the package manager `by`, with `update`.
    Elsewhere { by: &'static str, update: String },
}

/// The tool that installs a release's package of Floe, run as root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum PackageTool {
    /// Debian and Ubuntu: the .deb.
    Apt,
    /// Fedora, RHEL and the like: the .rpm.
    Dnf,
    /// openSUSE: the .rpm, which is not signed.
    Zypper,
}

impl PackageTool {
    /// The command that installs the package named after it, without
    /// asking.
    fn words(self) -> &'static [&'static str] {
        match self {
            PackageTool::Apt => &["apt-get", "install", "-y"],
            PackageTool::Dnf => &["dnf", "install", "-y"],
            PackageTool::Zypper => &[
                "zypper",
                "--non-interactive",
                "install",
                "--allow-unsigned-rpm",
            ],
        }
    }

    /// The command a user runs to install the package at `file`.
    fn by_hand(self, file: &Path) -> String {
        let file = file.display().to_string();
        let file = if file.contains(|c: char| c.is_whitespace() || c == '\'') {
            format!("'{}'", file.replace('\'', r"'\''"))
        } else {
            file
        };
        format!("sudo {} {file}", self.words().join(" "))
    }

    /// The release's package of `version` for this tool on `arch`.
    fn asset(self, arch: &str, version: &str) -> Option<String> {
        match (self, arch) {
            (PackageTool::Apt, "x86_64") => Some(format!("floe_{version}_amd64.deb")),
            (PackageTool::Apt, "aarch64") => Some(format!("floe_{version}_arm64.deb")),
            (PackageTool::Dnf | PackageTool::Zypper, "x86_64" | "aarch64") => {
                Some(format!("floe-{version}-1.{arch}.rpm"))
            }
            _ => None,
        }
    }
}

/// How the Floe that `managed` says a package manager keeps (`None`: none
/// does) is updated to `version`. In /usr, the package that has it says:
/// `owner`, with `has` telling which programs the system has.
fn updater_of(
    managed: Option<&crate::install::Managed>,
    owner: Option<&crate::install::Owner>,
    version: &str,
    has: impl Fn(&str) -> bool,
) -> Updater {
    use crate::install::{AUR_HELPER, Owner, SYSTEM_PACKAGES};
    let Some(m) = managed else {
        return Updater::Itself;
    };
    if let Some(update) = m.update {
        return Updater::Elsewhere {
            by: m.by,
            update: update.to_string(),
        };
    }
    match owner {
        Some(Owner::Dpkg(_)) => Updater::Package(PackageTool::Apt),
        Some(Owner::Rpm(_)) if has("dnf") || !has("zypper") => Updater::Package(PackageTool::Dnf),
        Some(Owner::Rpm(_)) => Updater::Package(PackageTool::Zypper),
        Some(Owner::Pacman(name)) => Updater::Elsewhere {
            by: AUR_HELPER,
            update: format!("yay -Syu {name}"),
        },
        None => Updater::Elsewhere {
            by: SYSTEM_PACKAGES,
            update: crate::install::system_packages_update(std::env::consts::ARCH, version),
        },
    }
}

/// How this running Floe is updated to `version`.
pub fn updater(version: &str) -> Updater {
    let managed = crate::install::managed();
    let owner = managed
        .as_ref()
        .filter(|m| m.update.is_none())
        .and_then(|_| crate::install::package_owner());
    updater_of(managed.as_ref(), owner.as_ref(), version, |p| {
        system_program(p).is_some()
    })
}

/// The command that updates this Floe to `version` when a package manager
/// does it rather than this program, for the notification.
pub fn update_elsewhere(version: &str) -> Option<String> {
    match updater(version) {
        Updater::Elsewhere { update, .. } => Some(update),
        _ => None,
    }
}

/// Where a system keeps the programs only root can change.
const SYSTEM_BIN: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

/// Where the system's program `name` is. Not looked for on the PATH: it is
/// run as root, and the PATH can name folders the user can write to.
fn system_program(name: &str) -> Option<PathBuf> {
    SYSTEM_BIN
        .iter()
        .map(|d| Path::new(d).join(name))
        .find(|p| p.is_file())
}

fn install_checked(rel: &Release) -> Result<(), Error> {
    let tool = match updater(&rel.version) {
        Updater::Itself => None,
        Updater::Package(tool) => Some(tool),
        Updater::Elsewhere { by, update } => return Err(Error::Managed { by, update }),
    };
    let name = match tool {
        Some(t) => t
            .asset(std::env::consts::ARCH, &rel.version)
            .ok_or(Error::NoRelease)?,
        None => asset_name().ok_or(Error::NoRelease)?.to_string(),
    };
    let url = match tool {
        Some(_) => url_of(&rel.urls, &name).ok_or_else(|| Error::NoAsset {
            tag: rel.tag.clone(),
            name: name.clone(),
        })?,
        None => rel.program_url.clone(),
    };
    let agent = agent();
    if CHECK_SIGNATURE && rel.sig_url.is_none() {
        // Said before anything is downloaded.
        trust(&[], None, &rel.tag, &release_sums::RELEASE_KEY, true)?;
    }
    let sums = get(&agent, &rel.sums_url)?;
    let sig = match (&rel.sig_url, CHECK_SIGNATURE) {
        (Some(url), true) => Some(get_limited(&agent, url, SIG_LIMIT, ASKING)?),
        _ => None,
    };
    trust(
        &sums,
        sig.as_deref(),
        &rel.tag,
        &release_sums::RELEASE_KEY,
        CHECK_SIGNATURE,
    )?;
    if !CHECK_SIGNATURE {
        eprintln!(
            "floe: development build: installing {} on its checksum alone, \
             without checking SHA256SUMS.sig",
            rel.tag
        );
    }
    let program = download(&agent, &url)?;
    matches_sum(&String::from_utf8_lossy(&sums), &name, &program)?;
    if let Some(tool) = tool {
        return install_package(tool, &name, &program);
    }
    let me = proto::exe::current_exe().map_err(|e| Error::NoProgram(e.to_string()))?;
    #[cfg(target_os = "macos")]
    if let Some(app) = crate::install::running_bundle() {
        crate::install::replace_bundle(&app, &program)
            .map_err(|e| Error::ReplaceBundle(app.clone(), e))?;
        return Ok(());
    }
    replace(&me, &program).map_err(|e| Error::Replace(me.clone(), e.to_string()))?;
    Ok(())
}

/// What root runs, as `sh -c ROOT_INSTALL NAME SHA256 PACKAGE OPTION TOOL
/// ARGS...`: copies the package to a new folder only root can open, and
/// installs that copy with the tool, told OPTION too unless it is empty,
/// when it has that SHA-256. The package itself is in a folder of the
/// user's, where any program of the user's can put something else in its
/// place while the password is asked for. So only a file is read, not what
/// a link names, without waiting for a pipe's other end, no more than a
/// download can have ([`LIMIT`]) and not for ever; and what root read is
/// not told, its SHA-256 included. A package that is not the one checked is
/// not installed: that ends with [`CHANGED`].
///
/// The first line is what the password prompt begins with: pkexec shows the
/// first 38 bytes of a long command and its last 37 ([`root_command`]).
const ROOT_INSTALL: &str = r#"# Install an update of Floe
PATH=/usr/sbin:/usr/bin:/sbin:/bin; export PATH
changed() { echo 'the package changed after it was checked' >&2; exit 65; }
[ -f "$2" ] && [ ! -L "$2" ] || changed
d=$(mktemp -d /tmp/floe-root.XXXXXXXXXX) || exit 1
f=$d/${2##*/}
trap 'rm -f -- "$f"; rmdir -- "$d"' EXIT
trap 'exit 1' HUP INT TERM
timeout -k 5 60 dd if="$2" of="$f" iflag=nofollow,nonblock bs=1M count=64 status=none || exit 1
got=$(sha256sum <"$f") || exit 1
[ "${got%% *}" = "$1" ] || changed
option=$3
shift 3
"$@" $option "$f"
exit $?"#;

/// [`ROOT_INSTALL`]'s exit code for a package that changed since it was
/// checked; no package tool here ends with it.
const CHANGED: i32 = 65;

/// The command root runs to install the package at `file`, of the SHA-256
/// `sum`, with `tool`, whose program is at `program`. The tool by its full
/// path and what it is to do come last, where the password prompt names
/// them.
fn root_command(tool: PackageTool, program: &Path, file: &Path, sum: &str) -> Vec<OsString> {
    let (option, args) = match tool {
        PackageTool::Apt | PackageTool::Dnf => ("", ["install", "-y"]),
        PackageTool::Zypper => ("--allow-unsigned-rpm", ["-n", "install"]),
    };
    ["/bin/sh", "-c", ROOT_INSTALL, "floe-update", sum]
        .map(OsString::from)
        .into_iter()
        .chain([file.into(), option.into(), program.into()])
        .chain(args.map(OsString::from))
        .collect()
}

/// Writes the package `name` (`package`, checked) to a fresh folder only
/// this user can open, which root reads too, and installs it with `tool`
/// through pkexec. The folder goes once it is installed, or found changed
/// since; else it stays, with the package, for the command the error gives.
fn install_package(tool: PackageTool, name: &str, package: &[u8]) -> Result<(), Error> {
    let dir = private_dir().map_err(|e| Error::Keep(std::env::temp_dir(), e.to_string()))?;
    let file = dir.join(name);
    if let Err(e) = std::fs::write(&file, package) {
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
        return Err(Error::Keep(file, e.to_string()));
    }
    let words = tool.words();
    eprintln!("floe: installing {name} with pkexec {}", words.join(" "));
    let failed = |why| Error::Package {
        why,
        command: tool.by_hand(&file),
    };
    let program =
        system_program(words[0]).unwrap_or_else(|| Path::new(SYSTEM_BIN[0]).join(words[0]));
    let sum = hex(ring::digest::digest(&ring::digest::SHA256, package).as_ref());
    let Some(pkexec) = system_program("pkexec") else {
        return Err(failed(PackageFailure::NoPkexec));
    };
    let out = std::process::Command::new(pkexec)
        .args(root_command(tool, &program, &file, &sum))
        .stdin(std::process::Stdio::null())
        .output();
    let out = match out {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(failed(PackageFailure::NoPkexec));
        }
        Err(e) => return Err(failed(PackageFailure::Failed(format!("pkexec: {e}")))),
    };
    let said = String::from_utf8_lossy(&out.stderr);
    if !out.stdout.is_empty() || !said.is_empty() {
        eprintln!(
            "floe: {}{}",
            String::from_utf8_lossy(&out.stdout),
            said.trim_end()
        );
    }
    let clear = || {
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    };
    if out.status.code() == Some(CHANGED) {
        // Not kept: the command by hand would install what was refused.
        clear();
        return Err(Error::Changed(name.to_string()));
    }
    match package_outcome(out.status.code(), &out.status.to_string(), &said) {
        None => {
            clear();
            Ok(())
        }
        Some(why) => Err(failed(why)),
    }
}

/// What pkexec's exit `code` (`status` as the system says it, `stderr` what
/// was written) says of the install: `None` when it went.
fn package_outcome(code: Option<i32>, status: &str, stderr: &str) -> Option<PackageFailure> {
    match code {
        Some(0) => None,
        Some(126) => Some(PackageFailure::Cancelled),
        Some(127) => Some(PackageFailure::NotAuthorized),
        _ => {
            let last = stderr.lines().rev().map(str::trim).find(|l| !l.is_empty());
            Some(PackageFailure::Failed(match last {
                Some(l) => format!("{status}: {l}"),
                None => status.to_string(),
            }))
        }
    }
}

/// A new folder in the temporary folder that only this user can open:
/// root, which installs from it, reads it all the same.
fn private_dir() -> std::io::Result<PathBuf> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 8];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| std::io::Error::other("no random bytes"))?;
    let dir = std::env::temp_dir().join(format!("floe-update-{}", hex(&bytes)));
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&dir)?;
    #[cfg(not(unix))]
    std::fs::DirBuilder::new().create(&dir)?;
    Ok(dir)
}

/// Whether `file`, named `name`, has the SHA-256 `sums` (a release's
/// SHA256SUMS, trusted) gives it.
fn matches_sum(sums: &str, name: &str, file: &[u8]) -> Result<(), Error> {
    let want = sum_for(sums, name).ok_or_else(|| Error::NoSum(name.to_string()))?;
    let got = hex(ring::digest::digest(&ring::digest::SHA256, file).as_ref());
    if !got.eq_ignore_ascii_case(want) {
        return Err(Error::SumDiffers {
            name: name.to_string(),
            got,
            want: want.to_string(),
        });
    }
    Ok(())
}

/// Where the files of a release are downloaded from, as `BASE/TAG/FILE`.
/// A development build takes another base from `FLOE_RELEASES`, a
/// `file://` folder too, to try this without GitHub; a release build
/// always downloads from GitHub.
#[cfg(target_os = "macos")]
fn releases_base() -> String {
    const DOWNLOADS: &str = "https://github.com/jollaman999/floe/releases/download";
    match std::env::var("FLOE_RELEASES") {
        Ok(base) if !CHECK_SIGNATURE => base.trim_end_matches('/').to_string(),
        _ => DOWNLOADS.to_string(),
    }
}

/// Floe.app of this very version, zipped (`floe-macos-ARCH.app.zip`), from
/// its release, checked as an update is: SHA256SUMS signed by the release
/// key and naming this version's tag, the zip's SHA-256 in it. For a
/// program alone that installs itself, or moves the installation of Floe
/// 0.1, into the bundle: the release's bundle is sealed as it was signed,
/// one made around the program is not. Only when this program `me` is that
/// release's program alone (`floe-macos-ARCH`, its SHA-256 the one in
/// SHA256SUMS): one built from source stays the program installed.
#[cfg(target_os = "macos")]
pub fn own_bundle(me: &Path) -> Result<Vec<u8>, Error> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let name = asset_for(os, arch, true).ok_or(Error::NoAppRelease)?;
    let alone = asset_for(os, arch, false).ok_or(Error::NoRelease)?;
    let tag = format!("v{}", env!("CARGO_PKG_VERSION"));
    let base = releases_base();
    let url = |file: &str| format!("{base}/{tag}/{file}");
    let agent = agent();
    let sums = get(&agent, &url("SHA256SUMS"))?;
    let sig = if CHECK_SIGNATURE {
        Some(get_limited(
            &agent,
            &url("SHA256SUMS.sig"),
            SIG_LIMIT,
            ASKING,
        )?)
    } else {
        None
    };
    trust(
        &sums,
        sig.as_deref(),
        &tag,
        &release_sums::RELEASE_KEY,
        CHECK_SIGNATURE,
    )?;
    let sums = String::from_utf8_lossy(&sums).into_owned();
    let program =
        std::fs::read(me).map_err(|e| Error::ReadSelf(me.to_path_buf(), e.to_string()))?;
    matches_sum(&sums, alone, &program)
        .map_err(|e| Error::NotRelease(alone.to_string(), Box::new(e)))?;
    let zip = download(&agent, &url(name))?;
    matches_sum(&sums, name, &zip)?;
    Ok(zip)
}

/// Has the running server or client start the new program: the mark says
/// so, and touching the settings file makes it look.
pub fn restart_running() {
    if let Some(p) = crate::config::path() {
        let _ = std::fs::write(p.with_file_name(RESTART_MARK), b"");
        if let Ok(f) = std::fs::File::options().append(true).open(&p) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }
}

/// Puts `program` in place of the one at `me`. It is written whole beside
/// it and on the disk first, and what was written goes when that fails (a
/// full disk): it would keep the disk full. One an update before this left
/// goes first, for its room.
fn replace(me: &Path, program: &[u8]) -> std::io::Result<()> {
    let _alone = putting_alone()?;
    let new = me.with_extension("new");
    let _ = std::fs::remove_file(&new);
    let put = write_program(&new, program).and_then(|()| {
        if cfg!(windows) {
            put_aside_and_in(&new, me, &me.with_extension("old.exe"))
        } else {
            std::fs::rename(&new, me)
        }
    });
    if put.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    put
}

/// The lock held while a program is put in place, with its name.
pub(crate) const PUT_LOCK: &str = "floe-put.lock";
/// How long one waits for another Floe putting a program in place, which
/// writes a few MB.
const PUT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Has this process alone put a program in place until what is given is
/// dropped: two at once (an update of the settings window and one of a
/// command) write the same file beside it, and take away each other's.
/// `None` when there is no folder for the lock.
pub(crate) fn putting_alone() -> std::io::Result<Option<crate::live::Held>> {
    match crate::live::lock(PUT_LOCK, PUT_WAIT) {
        Ok(Some(held)) => Ok(Some(held)),
        Ok(None) => Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "another Floe is putting a program in place",
        )),
        Err(_) => Ok(None),
    }
}

/// Writes `program` to `to`, where there is none, to be run, and waits until
/// it is on the disk: moved in place before, a computer that goes down right
/// after could be left with an empty program.
fn write_program(to: &Path, program: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::create_new(to)?;
    std::io::Write::write_all(&mut f, program)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    f.sync_all()
}

/// Moves the program at `bin`, which may run, aside to `old`, and `new` to
/// `bin`. When `new` cannot go there, the one moved aside comes back: there
/// is a program at `bin` either way.
pub(crate) fn put_aside_and_in(new: &Path, bin: &Path, old: &Path) -> std::io::Result<()> {
    let _ = std::fs::remove_file(old);
    let aside = bin.exists();
    if aside {
        std::fs::rename(bin, old)?;
    }
    std::fs::rename(new, bin).map_err(|e| {
        if !aside {
            return e;
        }
        match std::fs::rename(old, bin) {
            Ok(()) => e,
            Err(back) => std::io::Error::new(
                e.kind(),
                format!(
                    "{e}; {} could not be moved back either: {back}",
                    old.display()
                ),
            ),
        }
    })
}

/// Removes what the last update moved aside (Windows). On macOS, run as
/// the program Floe 0.1 installed (`~/.local/bin/floe`, where its updates
/// put this one), moves the installation into the app bundle and goes on
/// from there: this process becomes the bundle's program, with the same
/// arguments (see `install::move_old_install`).
pub fn clean_old() {
    if let Ok(me) = std::env::current_exe() {
        let _ = std::fs::remove_file(me.with_extension("old.exe"));
    }
    #[cfg(target_os = "macos")]
    move_into_bundle();
}

#[cfg(target_os = "macos")]
fn move_into_bundle() {
    use std::os::unix::process::CommandExt;
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let role = args
        .first()
        .and_then(|a| a.to_str())
        .filter(|a| matches!(*a, "server" | "client"));
    let bin = match crate::install::move_old_install(role) {
        Ok(Some(bin)) => bin,
        Ok(None) => return,
        Err(e) => {
            eprintln!("floe: not moved into the app bundle: {e}");
            return;
        }
    };
    eprintln!("floe: moved into {}, going on from there", bin.display());
    // Started again as after a settings change: the log goes on, and the
    // one-instance lock this process let go of (it is not inherited) is
    // waited for.
    let e = std::process::Command::new(&bin)
        .args(&args)
        .env(crate::RESTARTED, "1")
        .exec();
    eprintln!("floe: cannot start {}: {e}", bin.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_changed_is_read_from_the_page_of_a_release() {
        let json = r#"{"tag_name":"v9.0.0","body":"\u0023\u0023 Changes\r\n\r\n- The `cross` key says \"when\"\r\n  the cursor crosses\r\n* A **hotkey**, see [the page](https://example.invalid/a)\r\n- \ud83d\ude00 [not a link]\r\n\r\nWords between.\r\n\r\n### Files\r\n- `floe-linux-x86_64`\r\n","assets":[]}"#;
        let body = text_of(json, "body").unwrap();
        assert_eq!(
            changes(&body),
            [
                "The cross key says \"when\" the cursor crosses",
                "A hotkey, see the page",
                "\u{1f600} [not a link]",
            ]
        );
        assert_eq!(text_of(r#"{"body":null}"#, "body"), None);
        assert_eq!(text_of(r#"{"body":"cut off"#, "body"), None);
        assert!(changes("Only words.").is_empty());
        // Not more than fits a window, and nothing that is no text.
        let many = format!("- a\u{1b}[31m{}\n", "x".repeat(1000)).repeat(500);
        let got = changes(&many);
        assert_eq!(got.len(), CHANGES);
        assert!(got.iter().all(|c| c.chars().count() == CHANGE_LONG + 1));
        assert!(!got[0].contains('\u{1b}'));
    }

    #[test]
    fn a_download_says_how_far_it_is() {
        struct Slow(Vec<Option<(u64, u64)>>);
        impl std::io::Read for &mut Slow {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                self.0.push(downloaded());
                let n = if self.0.len() < 4 { 100 } else { 0 };
                b[..n].fill(7);
                Ok(n)
            }
        }
        let mut from = Slow(Vec::new());
        assert_eq!(read_counted(&mut from, 300).unwrap(), [7; 300]);
        let said = [0, 100, 200, 300].map(|n| Some((n, 300)));
        assert_eq!(from.0, said);
        TO_GET.store(0, Relaxed);
        assert_eq!(downloaded(), None);
    }

    #[test]
    fn release_json_and_sums_are_read() {
        let json = r#"{"tag_name": "v0.2.0", "assets": [
            {"name": "x", "browser_download_url": "https://h/d/floe-linux-x86_64"},
            {"browser_download_url":"https://h/d/SHA256SUMS"}]}"#;
        assert_eq!(values(json, "tag_name"), ["v0.2.0"]);
        assert_eq!(values(json, "browser_download_url").len(), 2);
        assert!(version_key("v0.2.0") > version_key("0.1.9"));
        assert!(version_key("0.1.0") <= version_key("0.1.0"));
        let sums = "ab12  floe-linux-x86_64\ncd34 *floe-windows-x86_64.exe\n";
        assert_eq!(sum_for(sums, "floe-windows-x86_64.exe"), Some("cd34"));
        assert_eq!(sum_for(sums, "nope"), None);
        assert_eq!(sum_for("# floe v0.2.0\nab12  floe\n", "floe"), Some("ab12"));
    }

    #[test]
    fn a_download_is_taken_only_with_the_sum_its_line_gives() {
        let zip = b"zipped Floe.app";
        let sum = hex(ring::digest::digest(&ring::digest::SHA256, zip).as_ref());
        let sums =
            format!("# floe v0.2.0\n{sum}  floe-macos-aarch64.app.zip\nab12  floe-macos-aarch64\n");
        assert_eq!(
            matches_sum(&sums, "floe-macos-aarch64.app.zip", zip),
            Ok(())
        );
        let upper = sums.replace(&sum, &sum.to_uppercase());
        assert_eq!(
            matches_sum(&upper, "floe-macos-aarch64.app.zip", zip),
            Ok(())
        );
        assert!(
            matches_sum(&sums, "floe-macos-aarch64.app.zip", b"another zip")
                .unwrap_err()
                .to_string()
                .contains("the release says")
        );
        // The line of the program alone is not the bundle's.
        assert!(matches_sum(&sums, "floe-macos-aarch64", zip).is_err());
        assert!(
            matches_sum(&sums, "floe-macos-x86_64.app.zip", zip)
                .unwrap_err()
                .to_string()
                .contains("no line for floe-macos-x86_64.app.zip")
        );
    }

    #[test]
    fn a_mac_bundle_takes_the_zipped_bundle_and_the_program_alone_the_program() {
        assert_eq!(
            asset_for("macos", "aarch64", true),
            Some("floe-macos-aarch64.app.zip")
        );
        assert_eq!(
            asset_for("macos", "x86_64", true),
            Some("floe-macos-x86_64.app.zip")
        );
        assert_eq!(
            asset_for("macos", "aarch64", false),
            Some("floe-macos-aarch64")
        );
        assert_eq!(
            asset_for("macos", "x86_64", false),
            Some("floe-macos-x86_64")
        );
        assert_eq!(
            asset_for("linux", "x86_64", false),
            Some("floe-linux-x86_64")
        );
        assert_eq!(
            asset_for("windows", "x86_64", false),
            Some("floe-windows-x86_64.exe")
        );
        assert_eq!(
            asset_for("linux", "aarch64", false),
            Some("floe-linux-aarch64")
        );
        assert_eq!(
            asset_for("windows", "aarch64", false),
            Some("floe-windows-aarch64.exe")
        );
        assert_eq!(asset_for("linux", "riscv64", false), None);
        assert_eq!(asset_for("windows", "x86", false), None);
        // The zipped bundle and the program alone have lines of their own.
        let sums = "ab12  floe-macos-aarch64\ncd34  floe-macos-aarch64.app.zip\n";
        assert_eq!(sum_for(sums, "floe-macos-aarch64"), Some("ab12"));
        assert_eq!(sum_for(sums, "floe-macos-aarch64.app.zip"), Some("cd34"));
    }

    fn key_pair() -> ring::signature::Ed25519KeyPair {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        ring::signature::Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
    }

    const SUMS: &[u8] = b"# floe v0.2.0\nab12  floe-linux-x86_64\ncd34  floe-windows-x86_64.exe\n";

    #[test]
    fn signed_sums_are_taken() {
        use ring::signature::KeyPair;
        let k = key_pair();
        let sig = k.sign(SUMS);
        let key = k.public_key().as_ref();
        assert_eq!(trust(SUMS, Some(sig.as_ref()), "v0.2.0", key, true), Ok(()));
        // Signed as v0.2.0 and put up as v0.3.0: refused, also unchecked.
        assert!(trust(SUMS, Some(sig.as_ref()), "v0.3.0", key, true).is_err());
        assert!(trust(SUMS, None, "v0.3.0", key, false).is_err());
    }

    #[test]
    fn tampered_sums_are_refused() {
        use ring::signature::KeyPair;
        let k = key_pair();
        let sig = k.sign(SUMS);
        let mut sums = SUMS.to_vec();
        let i = sums.iter().position(|&b| b == b'a').unwrap();
        sums[i] = b'b';
        let e = trust(
            &sums,
            Some(sig.as_ref()),
            "v0.2.0",
            k.public_key().as_ref(),
            true,
        );
        assert!(
            e.unwrap_err()
                .to_string()
                .contains("not signed by the release key")
        );
        let mut bad = sig.as_ref().to_vec();
        bad[0] ^= 1;
        assert!(trust(SUMS, Some(&bad), "v0.2.0", k.public_key().as_ref(), true).is_err());
        assert!(
            trust(
                SUMS,
                Some(&bad[..63]),
                "v0.2.0",
                k.public_key().as_ref(),
                true
            )
            .is_err()
        );
    }

    #[test]
    fn another_key_is_refused() {
        use ring::signature::KeyPair;
        let (k, other) = (key_pair(), key_pair());
        let sig = other.sign(SUMS);
        assert!(
            trust(
                SUMS,
                Some(sig.as_ref()),
                "v0.2.0",
                k.public_key().as_ref(),
                true
            )
            .is_err()
        );
        // Nor is the project's key one a test key matches.
        assert!(
            trust(
                SUMS,
                Some(sig.as_ref()),
                "v0.2.0",
                &release_sums::RELEASE_KEY,
                true
            )
            .is_err()
        );
    }

    /// SHA256SUMS for a made-up v0.0.0, signed by `make sign`'s tool with
    /// the release key itself.
    const FIXTURE: &[u8] = b"# floe v0.0.0\n\
        f16d05ec6b29248d2c61adb1e9263f78e4f7bace1b955014a2d17872cfe4064d  test-fixture\n";
    const FIXTURE_SIG: &str = "a6e4722bb739c52761f85a2a92db87923d824b352c3f0ba6dae82507d650ba9b\
                               6bf2125128f1064cb18a7f2a82bb65dc138113873d0d175da4c61d04e9019b0d";

    #[test]
    fn the_release_key_checks_a_real_signature() {
        let sig: Vec<u8> = (0..FIXTURE_SIG.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&FIXTURE_SIG[i..i + 2], 16).unwrap())
            .collect();
        let key = &release_sums::RELEASE_KEY;
        assert_eq!(trust(FIXTURE, Some(&sig), "v0.0.0", key, true), Ok(()));
        assert!(trust(FIXTURE, Some(&sig), "v0.0.1", key, true).is_err());
        let mut sums = FIXTURE.to_vec();
        *sums.last_mut().unwrap() = b' ';
        assert!(trust(&sums, Some(&sig), "v0.0.0", key, true).is_err());
    }

    #[test]
    fn missing_signature_is_refused() {
        let e = trust(SUMS, None, "v0.2.0", &release_sums::RELEASE_KEY, true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("no SHA256SUMS.sig") && e.contains(RELEASES_PAGE));
        // A development build goes on the version line alone.
        assert_eq!(
            trust(SUMS, None, "v0.2.0", &release_sums::RELEASE_KEY, false),
            Ok(())
        );
    }

    fn usr() -> crate::install::Managed {
        crate::install::Managed {
            by: crate::install::SYSTEM_PACKAGES,
            update: None,
            program: PathBuf::from("/usr/bin/floe"),
            has_menu: true,
        }
    }

    #[test]
    fn a_floe_a_deb_or_rpm_has_updates_with_its_package_tool() {
        use crate::install::Owner;
        let has = |progs: &'static [&'static str]| move |p: &str| progs.contains(&p);
        let m = usr();
        let deb = Owner::Dpkg("floe".into());
        let rpm = Owner::Rpm("floe".into());
        assert_eq!(updater_of(None, None, "0.3.2", has(&[])), Updater::Itself);
        assert_eq!(
            updater_of(Some(&m), Some(&deb), "0.3.2", has(&["apt-get"])),
            Updater::Package(PackageTool::Apt)
        );
        assert_eq!(
            updater_of(Some(&m), Some(&rpm), "0.3.2", has(&["dnf", "zypper"])),
            Updater::Package(PackageTool::Dnf)
        );
        assert_eq!(
            updater_of(Some(&m), Some(&rpm), "0.3.2", has(&["zypper"])),
            Updater::Package(PackageTool::Zypper)
        );
        assert_eq!(
            updater_of(Some(&m), Some(&rpm), "0.3.2", has(&[])),
            Updater::Package(PackageTool::Dnf)
        );
        // The AUR's: its helper, with the package's own name.
        assert_eq!(
            updater_of(
                Some(&m),
                Some(&Owner::Pacman("floe-kvm-bin".into())),
                "0.3.2",
                has(&[])
            ),
            Updater::Elsewhere {
                by: crate::install::AUR_HELPER,
                update: "yay -Syu floe-kvm-bin".into(),
            }
        );
        // No package has it: the commands, with the version.
        let Updater::Elsewhere { by, update } = updater_of(Some(&m), None, "0.3.2", has(&[]))
        else {
            panic!("updated here");
        };
        assert_eq!(by, crate::install::SYSTEM_PACKAGES);
        assert!(
            update.contains("0.3.2") && !update.contains("X.Y.Z"),
            "{update}"
        );
        // Homebrew, Scoop and winget as before, the package aside.
        let brew = crate::install::Managed {
            by: "Homebrew",
            update: Some("brew upgrade floe"),
            program: PathBuf::from("/opt/homebrew/bin/floe"),
            has_menu: false,
        };
        assert_eq!(
            updater_of(Some(&brew), Some(&deb), "0.3.2", has(&["apt-get"])),
            Updater::Elsewhere {
                by: "Homebrew",
                update: "brew upgrade floe".into(),
            }
        );
    }

    #[test]
    fn the_package_of_each_tool_and_architecture_is_the_release_s() {
        use PackageTool::*;
        assert_eq!(
            Apt.asset("x86_64", "0.3.1").as_deref(),
            Some("floe_0.3.1_amd64.deb")
        );
        assert_eq!(
            Apt.asset("aarch64", "0.3.1").as_deref(),
            Some("floe_0.3.1_arm64.deb")
        );
        assert_eq!(
            Dnf.asset("x86_64", "0.3.1").as_deref(),
            Some("floe-0.3.1-1.x86_64.rpm")
        );
        assert_eq!(
            Zypper.asset("aarch64", "0.3.1").as_deref(),
            Some("floe-0.3.1-1.aarch64.rpm")
        );
        assert_eq!(Apt.asset("riscv64", "0.3.1"), None);
        // As GitHub lists v0.3.1's.
        let urls = [
            "https://h/d/floe-0.3.1-1.aarch64.rpm",
            "https://h/d/floe-0.3.1-1.x86_64.rpm",
            "https://h/d/floe-linux-x86_64",
            "https://h/d/floe_0.3.1_amd64.deb",
            "https://h/d/floe_0.3.1_arm64.deb",
            "https://h/d/SHA256SUMS",
        ];
        for tool in [Apt, Dnf, Zypper] {
            for arch in ["x86_64", "aarch64"] {
                let name = tool.asset(arch, "0.3.1").unwrap();
                assert_eq!(
                    url_of(&urls, &name),
                    Some(format!("https://h/d/{name}")),
                    "{tool:?} {arch}"
                );
            }
        }
    }

    #[test]
    fn the_command_by_hand_installs_the_package_kept() {
        let at = Path::new("/tmp/floe-update-0a1b/floe_0.3.2_amd64.deb");
        assert_eq!(
            PackageTool::Apt.by_hand(at),
            "sudo apt-get install -y /tmp/floe-update-0a1b/floe_0.3.2_amd64.deb"
        );
        let rpm = Path::new("/tmp/floe-update-0a1b/floe-0.3.2-1.x86_64.rpm");
        assert_eq!(
            PackageTool::Dnf.by_hand(rpm),
            "sudo dnf install -y /tmp/floe-update-0a1b/floe-0.3.2-1.x86_64.rpm"
        );
        assert_eq!(
            PackageTool::Zypper.by_hand(rpm),
            "sudo zypper --non-interactive install --allow-unsigned-rpm \
             /tmp/floe-update-0a1b/floe-0.3.2-1.x86_64.rpm"
        );
        assert_eq!(
            PackageTool::Apt.by_hand(Path::new("/t m/it's.deb")),
            r"sudo apt-get install -y '/t m/it'\''s.deb'"
        );
    }

    #[test]
    fn root_is_given_the_tool_by_its_path_and_the_sum_checked() {
        let sum = "ab".repeat(32);
        let args = root_command(
            PackageTool::Zypper,
            Path::new("/usr/bin/zypper"),
            Path::new("/t m/it's.rpm"),
            &sum,
        );
        assert_eq!(
            args,
            [
                "/bin/sh",
                "-c",
                ROOT_INSTALL,
                "floe-update",
                &sum,
                "/t m/it's.rpm",
                "--allow-unsigned-rpm",
                "/usr/bin/zypper",
                "-n",
                "install",
            ]
        );
    }

    /// pkexec shows a command longer than 80 bytes as its first 38, " ... "
    /// and its last 37.
    #[test]
    fn the_password_prompt_says_what_is_installed_and_with_what() {
        use PackageTool::*;
        for (tool, program, file, does) in [
            (
                Apt,
                "/usr/bin/apt-get",
                "floe_0.3.3_amd64.deb",
                "/usr/bin/apt-get install -y",
            ),
            (
                Dnf,
                "/usr/bin/dnf",
                "floe-0.3.3-1.x86_64.rpm",
                "/usr/bin/dnf install -y",
            ),
            (
                Zypper,
                "/usr/bin/zypper",
                "floe-0.3.3-1.x86_64.rpm",
                "/usr/bin/zypper -n install",
            ),
        ] {
            let file = Path::new("/tmp/floe-update-0a1b").join(file);
            let line = root_command(tool, Path::new(program), &file, &"ab".repeat(32))
                .join(std::ffi::OsStr::new(" "))
                .into_string()
                .unwrap();
            assert_eq!(&line[..38], "/bin/sh -c # Install an update of Floe");
            let end = &line[line.len() - 37..];
            assert!(end.ends_with(&format!(" {does}")), "{end}");
        }
    }

    /// Runs `script`, [`ROOT_INSTALL`] or a part of it, as this user on the
    /// package `file`, with a tool that says which file it was given and
    /// what is in it, and ends with 7. Its exit code, 124 when it did not
    /// end in 10 s, and what it wrote.
    #[cfg(target_os = "linux")]
    fn as_root_would(script: &str, file: &Path, sum: &str) -> (Option<i32>, String, String) {
        let tool = r#"printf '%s\n' "$1"; stat -c %a "${1%/*}"; cat -- "$1"; exit 7"#;
        let mut args = root_command(PackageTool::Apt, Path::new("/bin/sh"), file, sum);
        args[2] = script.into();
        // `sh -c TOOL tool FILE` in place of `apt-get install -y FILE`.
        args.truncate(8);
        args.extend(["-c", tool, "tool"].map(OsString::from));
        let out = std::process::Command::new("timeout")
            .arg("10")
            .args(args)
            .output()
            .unwrap();
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
        (out.status.code(), text(&out.stdout), text(&out.stderr))
    }

    #[cfg(target_os = "linux")]
    fn sum_of(bytes: &[u8]) -> String {
        hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn root_installs_a_copy_of_its_own_only_when_the_sum_matches() {
        let dir = private_dir().unwrap();
        let file = dir.join("it's a $(false) `x`.deb");
        std::fs::write(&file, "checked").unwrap();
        let sum = sum_of(b"checked");

        let (code, said, err) = as_root_would(ROOT_INSTALL, &file, &sum);
        assert_eq!(code, Some(7), "the tool's own exit code: {err}");
        let lines: Vec<&str> = said.lines().collect();
        let [copy, mode, content] = lines[..] else {
            panic!("{said}")
        };
        assert_eq!((mode, content), ("700", "checked"));
        let copy = Path::new(copy);
        assert_ne!(copy, file);
        assert_eq!(copy.file_name(), file.file_name());
        assert!(!copy.parent().unwrap().exists(), "the copy goes");

        // Another package in its place since it was checked: the tool does
        // not run, and what is there is not told.
        std::fs::write(&file, "swapped").unwrap();
        let (code, said, err) = as_root_would(ROOT_INSTALL, &file, &sum);
        assert_eq!((code, said.as_str()), (Some(CHANGED), ""), "{err}");
        assert!(!err.contains(&sum_of(b"swapped")), "{err}");

        // Gone.
        std::fs::remove_file(&file).unwrap();
        let (code, said, err) = as_root_would(ROOT_INSTALL, &file, &sum);
        assert_eq!((code, said.as_str()), (Some(CHANGED), ""), "{err}");
        std::fs::remove_dir(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn root_reads_no_pipe_and_follows_no_link() {
        let dir = private_dir().unwrap();
        let (file, other) = (dir.join("floe.deb"), dir.join("other"));
        std::fs::write(&other, "secret").unwrap();
        // The sum of what the link names: a link is refused all the same.
        let sum = sum_of(b"secret");
        // Without the look at what the file is, as when it is changed right
        // after that look: opening it refuses it too.
        let look = "[ -f \"$2\" ] && [ ! -L \"$2\" ] || changed\n";
        let late = ROOT_INSTALL.replace(look, "");
        assert_ne!(late, ROOT_INSTALL);
        let pipe = || {
            let made = std::process::Command::new("mkfifo").arg(&file).status();
            assert!(made.unwrap().success());
        };
        let link = || std::os::unix::fs::symlink(&other, &file).unwrap();
        for (what, make) in [("pipe", &pipe as &dyn Fn()), ("link", &link)] {
            make();
            let now = as_root_would(ROOT_INSTALL, &file, &sum);
            let then = as_root_would(&late, &file, &sum);
            std::fs::remove_file(&file).unwrap();
            assert_eq!(
                (now.0, now.1.as_str()),
                (Some(CHANGED), ""),
                "{what}: {now:?}"
            );
            // An empty pipe reads as an empty file, a link does not open.
            assert!(matches!(then.0, Some(1 | CHANGED)), "{what}: {then:?}");
            assert_eq!(then.1, "", "{what}: the tool does not run");
            assert!(!then.2.contains(&sum), "{what}: {then:?}");
        }
        std::fs::remove_file(&other).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn pkexec_s_exit_says_what_happened() {
        assert_eq!(package_outcome(Some(0), "exit status: 0", ""), None);
        assert_eq!(
            package_outcome(Some(126), "exit status: 126", ""),
            Some(PackageFailure::Cancelled)
        );
        assert_eq!(
            package_outcome(Some(127), "exit status: 127", "Error executing command"),
            Some(PackageFailure::NotAuthorized)
        );
        assert_eq!(
            package_outcome(
                Some(100),
                "exit status: 100",
                "Reading package lists...\nE: Could not get lock /var/lib/dpkg/lock-frontend\n\n"
            ),
            Some(PackageFailure::Failed(
                "exit status: 100: E: Could not get lock /var/lib/dpkg/lock-frontend".into()
            ))
        );
        assert_eq!(
            package_outcome(None, "signal: 9 (SIGKILL)", ""),
            Some(PackageFailure::Failed("signal: 9 (SIGKILL)".into()))
        );
        let e = Error::Package {
            why: PackageFailure::Cancelled,
            command: "sudo apt-get install -y /tmp/x/floe_0.3.2_amd64.deb".into(),
        }
        .to_string();
        assert_eq!(
            e,
            format!(
                "the password prompt was cancelled. Install it by hand: \
                 sudo apt-get install -y /tmp/x/floe_0.3.2_amd64.deb; or download it from \
                 {RELEASES_PAGE}"
            )
        );
    }

    #[test]
    fn the_package_goes_to_a_folder_only_this_user_opens() {
        let dir = private_dir().unwrap();
        let other = private_dir().unwrap();
        assert_ne!(dir, other);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        std::fs::remove_dir(&dir).unwrap();
        std::fs::remove_dir(&other).unwrap();
    }

    /// A folder for one test, empty.
    fn folder(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("floe-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_program_that_cannot_be_put_in_place_leaves_the_one_before_it() {
        let dir = folder("put-aside");
        let (new, bin, old) = (
            dir.join("floe.new"),
            dir.join("floe.exe"),
            dir.join("floe.old.exe"),
        );
        let read = |p: &Path| std::fs::read_to_string(p).ok();
        // Put in place, the one before it aside, over one left there.
        std::fs::write(&bin, "1").unwrap();
        std::fs::write(&old, "0").unwrap();
        std::fs::write(&new, "2").unwrap();
        put_aside_and_in(&new, &bin, &old).unwrap();
        assert_eq!(read(&bin).as_deref(), Some("2"));
        assert_eq!(read(&old).as_deref(), Some("1"));
        assert!(!new.exists());
        // The new one gone (a virus scanner took it): that is the error, and
        // the program is where it was.
        let e = put_aside_and_in(&new, &bin, &old).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(read(&bin).as_deref(), Some("2"));
        assert!(!old.exists());
        // None there yet.
        std::fs::remove_file(&bin).unwrap();
        assert!(put_aside_and_in(&new, &bin, &old).is_err());
        assert!(!bin.exists());
        std::fs::write(&new, "3").unwrap();
        put_aside_and_in(&new, &bin, &old).unwrap();
        assert_eq!(read(&bin).as_deref(), Some("3"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_program_that_is_not_put_in_place_leaves_no_copy() {
        let dir = folder("replace");
        let me = dir.join("floe");
        let new = me.with_extension("new");
        let read = |p: &Path| std::fs::read_to_string(p).ok();
        std::fs::write(&me, "1").unwrap();
        // Over a longer one an update before this left.
        std::fs::write(&new, "left there").unwrap();
        replace(&me, b"2").unwrap();
        assert_eq!(read(&me).as_deref(), Some("2"));
        assert!(!new.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&me).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755, "{mode:o}");
        }
        // It cannot take the place of a folder with something in it.
        #[cfg(unix)]
        {
            let folder = dir.join("folder");
            std::fs::create_dir(&folder).unwrap();
            std::fs::write(folder.join("x"), "x").unwrap();
            assert!(replace(&folder, b"3").is_err());
            assert!(!folder.with_extension("new").exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_updates_at_once_both_put_their_program_in_place_whole() {
        let dir = folder("two-updates");
        let me = dir.join("floe");
        std::fs::write(&me, "0").unwrap();
        let updates: Vec<_> = [1u8, 2]
            .into_iter()
            .map(|n| {
                let me = me.clone();
                std::thread::spawn(move || {
                    (0..20)
                        .filter_map(|_| replace(&me, &vec![n; 1 << 20]).err())
                        .map(|e| e.to_string())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let failed: Vec<_> = updates.into_iter().map(|u| u.join().unwrap()).collect();
        let got = std::fs::read(&me).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(failed, [const { Vec::<String>::new() }; 2]);
        assert_eq!(got.len(), 1 << 20);
        assert!(got.iter().all(|b| *b == got[0]));
    }

    /// On a disk of under 64 MB, a small tmpfs say, that
    /// `FLOE_TEST_SMALL_DISK` names: run by hand.
    #[test]
    #[ignore]
    fn a_program_that_does_not_fit_on_the_disk_leaves_no_part_of_it() {
        let small = std::env::var_os("FLOE_TEST_SMALL_DISK").expect("FLOE_TEST_SMALL_DISK");
        let me = Path::new(&small).join("floe");
        std::fs::write(&me, "1").unwrap();
        let e = replace(&me, &vec![2; 64 << 20]).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::StorageFull);
        assert_eq!(std::fs::read_to_string(&me).unwrap(), "1");
        assert!(!me.with_extension("new").exists());
        std::fs::remove_file(&me).unwrap();
    }

    /// Gets a file of `pieces` ten-byte pieces, `every` apart, from a server
    /// here that says it has `says` of them and keeps the connection open.
    fn get_slowly(
        pieces: usize,
        says: usize,
        every: Duration,
        within: Limits,
    ) -> Result<Vec<u8>, Error> {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/floe", server.local_addr().unwrap());
        let serving = std::thread::spawn(move || {
            let (mut s, _) = server.accept().unwrap();
            let mut asked = Vec::new();
            let mut b = [0u8; 1024];
            while !asked.ends_with(b"\r\n\r\n") {
                let n = s.read(&mut b).unwrap_or(0);
                // It gave up before it asked.
                if n == 0 {
                    return;
                }
                asked.extend_from_slice(&b[..n]);
            }
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", says * 10);
            s.write_all(head.as_bytes()).unwrap();
            for _ in 0..pieces {
                std::thread::sleep(every);
                if s.write_all(&[7; 10]).is_err() {
                    return;
                }
            }
            // Until the other end lets go.
            let _ = s.read(&mut b);
        });
        let agent = ureq::Agent::config_builder().build().new_agent();
        let r = get_limited(&agent, &url, LIMIT, within);
        drop(agent);
        serving.join().unwrap();
        r
    }

    #[test]
    fn a_slow_download_goes_on_while_something_comes() {
        let ms = Duration::from_millis;
        let within = |whole, still| Limits {
            whole: ms(whole),
            still: ms(still),
        };
        // Longer in all than nothing may come for.
        let got = get_slowly(12, 12, ms(300), within(60_000, 3_000)).unwrap();
        assert_eq!(got.len(), 120);
        // Nothing more comes.
        let at = std::time::Instant::now();
        let r = get_slowly(2, 12, ms(10), within(60_000, 3_000));
        assert!(matches!(r, Err(Error::Read(..))), "{r:?}");
        assert!(at.elapsed() < ms(20_000), "{:?}", at.elapsed());
        // It comes, but for longer than all of it may take.
        let r = get_slowly(100, 100, ms(100), within(4_000, 20_000));
        assert!(matches!(r, Err(Error::Read(..))), "{r:?}");
        // The largest package at 0.2 Mbps.
        let slow = Duration::from_secs(35 * 8 * 1_000_000 / 200_000);
        assert!(DOWNLOADING.whole > slow);
    }
}
