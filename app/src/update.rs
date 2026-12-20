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
//! A development build (the `dev` feature, which `make build` turns on)
//! installs a release on its checksum alone, without the signature: it is
//! built where the release key may not be, and is not one to run where a
//! release is trusted. It says so in the log when it installs.

#[path = "release_sums.rs"]
pub mod release_sums;

use std::path::{Path, PathBuf};
use std::sync::Arc;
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
const TIMEOUT: Duration = Duration::from_secs(60);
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
        ("linux", "x86_64", _) => Some("floe-linux-x86_64"),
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
    Managed {
        by: &'static str,
        update: &'static str,
    },
    /// SHA256SUMS has no line for `.0`.
    NoSum(String),
    /// `name` has the SHA-256 `got`, the release says `want`.
    SumDiffers {
        name: String,
        got: String,
        want: String,
    },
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
            Error::NoSum(name) => write!(f, "SHA256SUMS has no line for {name}"),
            Error::SumDiffers { name, got, want } => {
                write!(f, "{name}: SHA-256 {got}, the release says {want}")
            }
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

/// For the lock screen helper's log, which says errors as text.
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
        .timeout_global(Some(TIMEOUT))
        .build()
        .new_agent()
}

fn get(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, Error> {
    get_limited(agent, url, LIMIT)
}

fn get_limited(agent: &ureq::Agent, url: &str, limit: u64) -> Result<Vec<u8>, Error> {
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
        .header(
            "Accept",
            "application/vnd.github+json, application/octet-stream",
        )
        .call()
        .map_err(|e| Error::Get(url.into(), e.to_string()))?;
    resp.body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|e| Error::Read(url.into(), e.to_string()))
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

/// `a.b.c` as numbers, for comparing versions.
pub(crate) fn version_key(v: &str) -> Vec<u64> {
    v.trim_start_matches('v')
        .split(['.', '-'])
        .map_while(|p| p.parse().ok())
        .collect()
}

/// Asks GitHub for the latest release: `Some` when it is newer than this
/// program and has a program for this system.
pub fn check() -> Result<Option<Release>, Error> {
    let name = asset_name().ok_or(Error::NoRelease)?;
    let body = match get(&agent(), LATEST_URL) {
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
    let find = |file: &str| {
        urls.iter()
            .find(|u| u.rsplit('/').next() == Some(file))
            .map(|u| u.to_string())
    };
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
    }))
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

fn hex(bytes: &[u8]) -> String {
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

/// Downloads `rel`, checks it and puts it in place of this program; then
/// asks a running server or client to start again with it. A failure goes
/// to the log as well as back to the info window.
pub fn install(rel: &Release) -> Result<(), Error> {
    let r = install_checked(rel);
    if let Err(e) = &r {
        eprintln!("floe: update to {}: {e}", rel.tag);
    }
    r
}

fn install_checked(rel: &Release) -> Result<(), Error> {
    if let Some(m) = crate::install::managed() {
        return Err(Error::Managed {
            by: m.by,
            update: m.update,
        });
    }
    let name = asset_name().ok_or(Error::NoRelease)?;
    let agent = agent();
    if CHECK_SIGNATURE && rel.sig_url.is_none() {
        // Said before anything is downloaded.
        trust(&[], None, &rel.tag, &release_sums::RELEASE_KEY, true)?;
    }
    let sums = get(&agent, &rel.sums_url)?;
    let sig = match (&rel.sig_url, CHECK_SIGNATURE) {
        (Some(url), true) => Some(get_limited(&agent, url, SIG_LIMIT)?),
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
    let program = get(&agent, &rel.program_url)?;
    matches_sum(&String::from_utf8_lossy(&sums), name, &program)?;
    let me = proto::exe::current_exe().map_err(|e| Error::NoProgram(e.to_string()))?;
    #[cfg(target_os = "macos")]
    if let Some(app) = crate::install::running_bundle() {
        crate::install::replace_bundle(&app, &program)
            .map_err(|e| Error::ReplaceBundle(app.clone(), e))?;
        restart_running();
        return Ok(());
    }
    replace(&me, &program).map_err(|e| Error::Replace(me.clone(), e.to_string()))?;
    restart_running();
    Ok(())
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
#[cfg(any(target_os = "macos", windows))]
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
        Some(get_limited(&agent, &url("SHA256SUMS.sig"), SIG_LIMIT)?)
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
    let zip = get(&agent, &url(name))?;
    matches_sum(&sums, name, &zip)?;
    Ok(zip)
}

/// This very version's program, from its release, checked as an update
/// is: SHA256SUMS signed by the release key and naming this version's tag,
/// the program's SHA-256 in it. For the lock screen helper's copy of the
/// program (service.rs), which is not taken from the user's.
#[cfg(windows)]
pub fn own_release() -> Result<Vec<u8>, Error> {
    let name = asset_name().ok_or(Error::NoRelease)?;
    let tag = format!("v{}", env!("CARGO_PKG_VERSION"));
    let base = releases_base();
    let url = |file: &str| format!("{base}/{tag}/{file}");
    let agent = agent();
    let sums = get(&agent, &url("SHA256SUMS"))?;
    let sig = if CHECK_SIGNATURE {
        Some(get_limited(&agent, &url("SHA256SUMS.sig"), SIG_LIMIT)?)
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
    let program = get(&agent, &url(name))?;
    matches_sum(&String::from_utf8_lossy(&sums), name, &program)?;
    Ok(program)
}

/// Has the running server or client start the new program: the mark says
/// so, and touching the settings file makes it look.
fn restart_running() {
    if let Some(p) = crate::config::path() {
        let _ = std::fs::write(p.with_file_name(RESTART_MARK), b"");
        if let Ok(f) = std::fs::File::options().append(true).open(&p) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }
}

fn replace(me: &Path, program: &[u8]) -> std::io::Result<()> {
    let new = me.with_extension("new");
    std::fs::write(&new, program)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    if cfg!(windows) {
        let old: PathBuf = me.with_extension("old.exe");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(me, &old)?;
    }
    std::fs::rename(&new, me)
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
        assert_eq!(asset_for("linux", "aarch64", false), None);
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
}
