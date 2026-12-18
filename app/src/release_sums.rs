//! What makes a release's `SHA256SUMS` worth believing: the release key's
//! signature over it, and its first line naming the version of the release.
//!
//! The checksums and the programs come from the same place, so whoever can
//! change one file of a release can change both, and a checksum that matches
//! says only that the two agree. `SHA256SUMS.sig`, the 64 raw bytes Ed25519
//! makes over every byte of `SHA256SUMS`, is something only the holder of the
//! private key can make, and that key is kept on the computer the releases
//! are made on, nowhere a release is.
//!
//! The first line of `SHA256SUMS` is the comment `# floe vX.Y.Z`, covered by
//! the signature. An update refuses a release whose tag is not the version
//! that line names, so an old release put up again under a newer tag is not
//! taken. It is a comment so that `sha256sum -c` and `shasum -c` read the
//! file as before.
//!
//! Used by the updater (`update.rs`) and by the signing tool
//! (`examples/releasesign.rs`), so what is signed is held to what is checked.

/// The public half of the release key, the 32 raw bytes Ed25519 works on.
/// The same key signs tunnel-manager's releases.
pub const RELEASE_KEY: [u8; 32] = [
    0xe7, 0xb4, 0x2c, 0x34, 0x52, 0x62, 0x74, 0xe4, 0xb6, 0x9d, 0xc3, 0x1c, 0x9c, 0x15, 0x38, 0x9c,
    0x08, 0x96, 0xbe, 0xec, 0x3e, 0x33, 0x5f, 0x8c, 0xf5, 0x42, 0xac, 0x22, 0x37, 0x6c, 0xbc, 0xbc,
];

/// How the version line starts.
pub const VERSION_PREFIX: &str = "# floe ";

/// Whether `sig` is the signature `key` made over `sums`.
pub fn verify(sums: &[u8], sig: &[u8], key: &[u8]) -> bool {
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(sums, sig)
        .is_ok()
}

/// `vX.Y.Z` or `X.Y.Z` as three numbers.
pub fn version_parts(v: &str) -> Option<[u64; 3]> {
    let mut it = v.strip_prefix('v').unwrap_or(v).split('.');
    let mut out = [0; 3];
    for p in &mut out {
        let s = it.next()?;
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *p = s.parse().ok()?;
    }
    it.next().is_none().then_some(out)
}

/// Reads the version line of `sums` and holds it to `tag`, the tag the
/// release went up under; answers the version it names. Anything but one
/// line `# floe vX.Y.Z` at the top naming the version of `tag` is refused: a
/// comment whose first word is `floe` counts as an attempt at the line, so a
/// line that is nearly right is refused rather than passed over.
pub fn signed_version(sums: &[u8], tag: &str) -> Result<String, String> {
    let text = std::str::from_utf8(sums).map_err(|_| "SHA256SUMS is not UTF-8".to_string())?;
    let lines: Vec<(usize, &str)> = text
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l.trim_end_matches('\r')))
        .filter(|(_, l)| {
            l.strip_prefix('#')
                .and_then(|r| r.split_whitespace().next())
                .is_some_and(|w| w == "floe")
        })
        .collect();
    let (number, line) = match lines.as_slice() {
        [] => {
            return Err(format!(
                "SHA256SUMS has no first line \"{VERSION_PREFIX}{tag}\" naming the version"
            ));
        }
        [one] => *one,
        more => {
            return Err(format!(
                "SHA256SUMS names a version on {} lines, and a release has one",
                more.len()
            ));
        }
    };
    if number != 1 {
        return Err(format!(
            "the version line of SHA256SUMS is line {number}, and a release has it first"
        ));
    }
    let version = match line.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["#", "floe", v] => v.to_string(),
        _ => {
            return Err(format!(
                "the version line of SHA256SUMS, {line:?}, is not \"{VERSION_PREFIX}\" and a version"
            ));
        }
    };
    let signed = version_parts(&version).ok_or(format!(
        "the version line of SHA256SUMS names {version:?}, which is not a version"
    ))?;
    let tagged = version_parts(tag).ok_or(format!("the tag {tag:?} is not a version"))?;
    if signed != tagged {
        return Err(format!(
            "SHA256SUMS is signed as {version} and the release is tagged {tag}"
        ));
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_line_is_held_to_the_tag() {
        let ok = b"# floe v0.2.0\nab12  floe-linux-x86_64\n";
        assert_eq!(signed_version(ok, "v0.2.0").as_deref(), Ok("v0.2.0"));
        assert!(signed_version(ok, "v0.3.0").is_err());
        assert!(signed_version(b"ab12  floe-linux-x86_64\n", "v0.2.0").is_err());
        assert!(signed_version(b"ab12  x\n# floe v0.2.0\n", "v0.2.0").is_err());
        assert!(signed_version(b"# floe v0.2.0\n# floe v0.2.0\n", "v0.2.0").is_err());
        assert!(signed_version(b"# floe  v0.2.0 x\n", "v0.2.0").is_err());
        assert!(signed_version(b"# floe v0.2\n", "v0.2.0").is_err());
        assert_eq!(version_parts("v1.20.3"), Some([1, 20, 3]));
        assert_eq!(version_parts("1.2.3-rc1"), None);
    }
}
