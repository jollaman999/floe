//! Updates from the project's GitHub releases.
//!
//! The info window asks for the latest release when it opens. A newer one is
//! offered there; nothing is installed until it is chosen. Installing
//! downloads the program for this system and `SHA256SUMS` of the release,
//! checks the program's SHA-256 against its line there, and puts it in place
//! of this one: on Windows by moving the running file aside to `floe.old.exe`
//! first, as a running program cannot be overwritten there, elsewhere through
//! a file beside it renamed over it. A running server or client then starts
//! again with it: touching the settings file asks it to, as a saved change
//! does. There is no signature check: the checksum guards against a broken
//! download, not against a release that is not the project's.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Beside the settings file after an update: the running server or client
/// starts the new program instead of applying the settings in place.
pub const RESTART_MARK: &str = "restart";

const LATEST_URL: &str = "https://api.github.com/repos/jollaman999/floe/releases/latest";
const TIMEOUT: Duration = Duration::from_secs(60);
/// Largest download taken: the program is a few MiB.
const LIMIT: u64 = 64 << 20;

/// The release asset for this system.
fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("floe-windows-x86_64.exe"),
        ("linux", "x86_64") => Some("floe-linux-x86_64"),
        ("macos", "aarch64") => Some("floe-macos-aarch64"),
        ("macos", "x86_64") => Some("floe-macos-x86_64"),
        _ => None,
    }
}

/// A newer release: its version and where its program and checksums are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    program_url: String,
    sums_url: String,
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

fn get(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
    let mut resp = agent
        .get(url)
        .header(
            "Accept",
            "application/vnd.github+json, application/octet-stream",
        )
        .call()
        .map_err(|e| format!("cannot get {url}: {e}"))?;
    resp.body_mut()
        .with_config()
        .limit(LIMIT)
        .read_to_vec()
        .map_err(|e| format!("cannot read {url}: {e}"))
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
fn version_key(v: &str) -> Vec<u64> {
    v.trim_start_matches('v')
        .split(['.', '-'])
        .map_while(|p| p.parse().ok())
        .collect()
}

/// Asks GitHub for the latest release: `Some` when it is newer than this
/// program and has a program for this system.
pub fn check() -> Result<Option<Release>, String> {
    let name = asset_name().ok_or("no release for this system")?;
    let body = match get(&agent(), LATEST_URL) {
        // No release made yet: nothing newer.
        Err(e) if e.contains("404") => return Ok(None),
        r => r?,
    };
    let json = String::from_utf8_lossy(&body);
    let tag = values(&json, "tag_name")
        .first()
        .map(|s| s.to_string())
        .ok_or("no tag in the latest release")?;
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
        return Err(format!("release {tag} has no {name} or SHA256SUMS"));
    };
    Ok(Some(Release {
        version: tag.trim_start_matches('v').to_string(),
        program_url,
        sums_url,
    }))
}

/// The SHA-256 `SHA256SUMS` gives for `file`, as hex.
fn sum_for<'a>(sums: &'a str, file: &str) -> Option<&'a str> {
    sums.lines().find_map(|l| {
        let mut parts = l.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == file).then_some(hash)
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Downloads `rel`, checks it and puts it in place of this program; then
/// asks a running server or client to start again with it.
pub fn install(rel: &Release) -> Result<(), String> {
    let name = asset_name().ok_or("no release for this system")?;
    let agent = agent();
    let sums = String::from_utf8_lossy(&get(&agent, &rel.sums_url)?).into_owned();
    let want = sum_for(&sums, name).ok_or(format!("SHA256SUMS has no line for {name}"))?;
    let program = get(&agent, &rel.program_url)?;
    let got = hex(ring::digest::digest(&ring::digest::SHA256, &program).as_ref());
    if !got.eq_ignore_ascii_case(want) {
        return Err(format!("{name}: SHA-256 {got}, the release says {want}"));
    }
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    replace(&me, &program).map_err(|e| format!("replacing {}: {e}", me.display()))?;
    // The running server or client starts the new program: the mark says
    // so, and touching the settings file makes it look.
    if let Some(p) = crate::config::path() {
        let _ = std::fs::write(p.with_file_name(RESTART_MARK), b"");
        if let Ok(f) = std::fs::File::options().append(true).open(&p) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
    }
    Ok(())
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

/// Removes what the last update moved aside (Windows).
pub fn clean_old() {
    if let Ok(me) = std::env::current_exe() {
        let _ = std::fs::remove_file(me.with_extension("old.exe"));
    }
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
    }
}
