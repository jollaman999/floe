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

/// Why the version line of a `SHA256SUMS` is refused. Said in English by
/// [`std::fmt::Display`]; the info window says it in its own language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SumsError {
    /// Not UTF-8.
    NotUtf8,
    /// No version line; the release is tagged `.0`.
    NoLine(String),
    /// A version line on `.0` lines.
    Lines(usize),
    /// The version line is line `.0`, not the first.
    NotFirst(usize),
    /// The version line `.0` is not `# floe` and a version.
    BadLine(String),
    /// The version line names `.0`, which is not a version.
    NotVersion(String),
    /// The tag `.0` is not a version.
    TagNotVersion(String),
    /// Signed as `version`, tagged `tag`.
    Differs { version: String, tag: String },
}

impl std::fmt::Display for SumsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SumsError::NotUtf8 => f.write_str("SHA256SUMS is not UTF-8"),
            SumsError::NoLine(tag) => write!(
                f,
                "SHA256SUMS has no first line \"{VERSION_PREFIX}{tag}\" naming the version"
            ),
            SumsError::Lines(n) => write!(
                f,
                "SHA256SUMS names a version on {n} lines, and a release has one"
            ),
            SumsError::NotFirst(n) => write!(
                f,
                "the version line of SHA256SUMS is line {n}, and a release has it first"
            ),
            SumsError::BadLine(line) => write!(
                f,
                "the version line of SHA256SUMS, {line:?}, is not \"{VERSION_PREFIX}\" and a version"
            ),
            SumsError::NotVersion(v) => write!(
                f,
                "the version line of SHA256SUMS names {v:?}, which is not a version"
            ),
            SumsError::TagNotVersion(tag) => write!(f, "the tag {tag:?} is not a version"),
            SumsError::Differs { version, tag } => write!(
                f,
                "SHA256SUMS is signed as {version} and the release is tagged {tag}"
            ),
        }
    }
}

/// Reads the version line of `sums` and holds it to `tag`, the tag the
/// release went up under; answers the version it names. Anything but one
/// line `# floe vX.Y.Z` at the top naming the version of `tag` is refused: a
/// comment whose first word is `floe` counts as an attempt at the line, so a
/// line that is nearly right is refused rather than passed over.
pub fn signed_version(sums: &[u8], tag: &str) -> Result<String, SumsError> {
    let text = std::str::from_utf8(sums).map_err(|_| SumsError::NotUtf8)?;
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
        [] => return Err(SumsError::NoLine(tag.to_string())),
        [one] => *one,
        more => return Err(SumsError::Lines(more.len())),
    };
    if number != 1 {
        return Err(SumsError::NotFirst(number));
    }
    let version = match line.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["#", "floe", v] => v.to_string(),
        _ => return Err(SumsError::BadLine(line.to_string())),
    };
    let signed = version_parts(&version).ok_or_else(|| SumsError::NotVersion(version.clone()))?;
    let tagged = version_parts(tag).ok_or_else(|| SumsError::TagNotVersion(tag.to_string()))?;
    if signed != tagged {
        return Err(SumsError::Differs {
            version,
            tag: tag.to_string(),
        });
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
