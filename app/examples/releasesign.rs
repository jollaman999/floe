//! Writes `SHA256SUMS.sig`, the signature an update checks before it
//! believes anything `SHA256SUMS` says (`app/src/update.rs`).
//!
//! ```text
//! cargo run -p floe --example releasesign -- <private key> <SHA256SUMS> <tag>
//! cargo run -p floe --example releasesign -- --check <private key> <tag>
//! ```
//!
//! `make release` runs it: with `--check` before anything is built, to find
//! out the key and the tag are ones a release can be signed with, and then
//! on the checksums it wrote.
//!
//! The private key is a PKCS#8 PEM file holding an Ed25519 key, the form
//! `openssl genpkey -algorithm ed25519` writes; a link to it is followed. It
//! is refused unless its public half is the key the program checks releases
//! against (`release_sums::RELEASE_KEY`). The tag is the one the release
//! goes up under, `v` and three numbers, and the first line of `SHA256SUMS`
//! has to name it (`# floe v0.2.0`): checksums whose line is missing or says
//! anything else are not signed. The signature is the 64 raw bytes Ed25519
//! makes over every byte of `SHA256SUMS`, the line included, written beside
//! it as `SHA256SUMS.sig`, then read back and checked against the release
//! key. Nothing of the key, not even its public half, is printed.

#[path = "../src/release_sums.rs"]
mod release_sums;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use ring::signature::{Ed25519KeyPair, KeyPair};

/// `v` and three numbers: what an update reads as a version.
fn check_tag(tag: &str) -> Result<(), String> {
    if tag.starts_with('v') && release_sums::version_parts(tag).is_some() {
        Ok(())
    } else {
        Err(format!(
            "the tag {tag:?} is not v and three numbers, and an update takes no release whose \
             tag it cannot read as a version"
        ))
    }
}

/// Standard base64, as in a PEM file; whitespace is passed over.
fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut bits) = (0u32, 0);
    for c in s.bytes().filter(|c| !c.is_ascii_whitespace()) {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// The release key from the PEM file at `path`, refused unless it is the
/// one the program checks against. The messages say nothing of the key.
fn read_key(path: &Path) -> Result<Ed25519KeyPair, String> {
    let pem = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read the private key {}: {e}", path.display()))?;
    let (begin, end) = ("-----BEGIN PRIVATE KEY-----", "-----END PRIVATE KEY-----");
    let body = pem
        .split_once(begin)
        .and_then(|(_, rest)| rest.split_once(end))
        .map(|(body, _)| body)
        .ok_or("the private key file is not a PKCS#8 PEM private key")?;
    let der = base64(body).ok_or("the private key file is not a PKCS#8 PEM private key")?;
    // openssl writes PKCS#8 v1, without the public half.
    let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&der)
        .map_err(|_| "the private key file holds no Ed25519 key that can be read")?;
    if pair.public_key().as_ref() != release_sums::RELEASE_KEY {
        // A release signed with any other key is one every update refuses.
        return Err(
            "the private key is not the release key: its public half is not \
                    RELEASE_KEY in app/src/release_sums.rs"
                .into(),
        );
    }
    Ok(pair)
}

fn sign(key: &Path, sums_path: &Path, tag: &str) -> Result<PathBuf, String> {
    check_tag(tag)?;
    let pair = read_key(key)?;
    let sums = std::fs::read(sums_path)
        .map_err(|e| format!("cannot read {}: {e}", sums_path.display()))?;
    release_sums::signed_version(&sums, tag).map_err(|e| {
        format!(
            "{} cannot be signed as {tag} (its first line has to be \"{}{tag}\"): {e}",
            sums_path.display(),
            release_sums::VERSION_PREFIX
        )
    })?;
    let mut out = sums_path.as_os_str().to_owned();
    out.push(".sig");
    let out = PathBuf::from(out);
    std::fs::write(&out, pair.sign(&sums).as_ref())
        .map_err(|e| format!("cannot write {}: {e}", out.display()))?;
    let written =
        std::fs::read(&out).map_err(|e| format!("cannot read back {}: {e}", out.display()))?;
    if !release_sums::verify(&sums, &written, &release_sums::RELEASE_KEY) {
        // A file that is there and wrong is worse than none.
        let _ = std::fs::remove_file(&out);
        return Err(format!(
            "the signature written to {} does not check against the release key",
            out.display()
        ));
    }
    Ok(out)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["--check", key, tag] => check_tag(tag)
            .and_then(|()| read_key(Path::new(key)))
            .map(|_| println!("the key is the release key and {tag} is a release tag")),
        [key, sums, tag] => sign(Path::new(key), Path::new(sums), tag)
            .map(|out| println!("wrote {} for {tag}", out.display())),
        _ => {
            eprintln!(
                "usage: releasesign <private key> <SHA256SUMS> <tag>\n       \
                 releasesign --check <private key> <tag>"
            );
            return ExitCode::from(2);
        }
    };
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("releasesign: {e}");
            ExitCode::FAILURE
        }
    }
}
