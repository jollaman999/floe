//! Who a server is. Every computer that runs as a server makes an Ed25519 key
//! pair the first time and keeps it ([`Identity`]). In each handshake, after
//! the PAKE, the server signs the transcript with it, so a client can tell its
//! server from any other computer that holds the same pairing secret: another
//! client, say, that answers in the server's place.
//!
//! A client knows the key by its [`Fingerprint`]. The pairing string made on
//! the server carries it ([`Trust::Pinned`]); one paired by a secret alone
//! takes the key of the first server that proves it holds the secret, and only
//! that one from then on ([`Trust::FirstUse`]).

use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use ring::digest::{SHA256, digest};
use ring::rand::SystemRandom;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};

use crate::error::ProtoError;

pub(crate) const PUBLIC_LEN: usize = 32;
pub(crate) const SIGNATURE_LEN: usize = 64;

/// Put before a public key when it is hashed into its fingerprint.
const FINGERPRINT_DOMAIN: &[u8] = b"floe server key\0";
/// Put before a pairing secret when it is hashed into its line in the file of
/// servers taken on first use.
const KNOWN_DOMAIN: &[u8] = b"floe known server\0";
/// The letters a fingerprint is written in: those of a pairing secret.
const LETTERS: &[u8; 31] = b"abcdefghjkmnpqrstuvwxyz23456789";
/// How much of the key's hash a fingerprint keeps: finding another key with
/// the same fingerprint takes about 2^120 tries.
const FINGERPRINT_BITS: u32 = 120;
const GROUPS: usize = 5;
const GROUP_LEN: usize = 5;
/// The length of a fingerprint written out: five groups of five letters
/// joined by `-`, as many letters as 2^120 needs in base 31.
pub const FINGERPRINT_TEXT_LEN: usize = GROUPS * GROUP_LEN + GROUPS - 1;

/// A server's long-term key pair.
pub struct Identity {
    pair: Ed25519KeyPair,
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Identity({})", self.fingerprint())
    }
}

impl Identity {
    /// A new key pair, kept nowhere.
    pub fn generate() -> Result<Identity, ProtoError> {
        Identity::generate_pkcs8().map(|(id, _)| id)
    }

    fn generate_pkcs8() -> Result<(Identity, Vec<u8>), ProtoError> {
        let doc =
            Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| ProtoError::Random)?;
        let pair = Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|_| ProtoError::Random)?;
        Ok((Identity { pair }, doc.as_ref().to_vec()))
    }

    /// The key pair kept in the file at `path` (PKCS #8), made and written
    /// there, readable by its owner only, when there is none. Two processes
    /// making one at the same time end up with the same key.
    pub fn load_or_create(path: &Path) -> io::Result<Identity> {
        match fs::read(path) {
            Ok(bytes) => return read_key(path, &bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let (id, pkcs8) = Identity::generate_pkcs8().map_err(io::Error::other)?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = tmp_beside(path);
        write_private(&tmp, &pkcs8)?;
        // A link is not made over a file that is there: the key written first
        // is the one both keep, and no one reads a key half written.
        let linked = fs::hard_link(&tmp, path);
        let _ = fs::remove_file(&tmp);
        match linked {
            Ok(()) => Ok(id),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => read_key(path, &fs::read(path)?),
            Err(e) => Err(e),
        }
    }

    pub fn key(&self) -> ServerKey {
        let mut out = [0u8; PUBLIC_LEN];
        out.copy_from_slice(self.pair.public_key().as_ref());
        ServerKey(out)
    }

    pub fn fingerprint(&self) -> Fingerprint {
        self.key().fingerprint()
    }

    pub(crate) fn sign(&self, msg: &[u8]) -> [u8; SIGNATURE_LEN] {
        let mut out = [0u8; SIGNATURE_LEN];
        out.copy_from_slice(self.pair.sign(msg).as_ref());
        out
    }
}

fn read_key(path: &Path, bytes: &[u8]) -> io::Result<Identity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ed25519KeyPair::from_pkcs8(bytes)
        .map(|pair| Identity { pair })
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "not a Floe server key; remove it to make a new one (the clients then pair again)",
            )
        })
}

/// A file name beside `path` that no other writer, in this process or
/// another, uses at the same time.
fn tmp_beside(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    path.with_extension(format!("{}-{n}.tmp", std::process::id()))
}

/// Writes `bytes` to `path`, readable by its owner only on Unix.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut open = fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    let mut f = open.open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// A server's public key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ServerKey([u8; PUBLIC_LEN]);

impl fmt::Debug for ServerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ServerKey({})", self.fingerprint())
    }
}

impl ServerKey {
    pub(crate) fn from_bytes(bytes: [u8; PUBLIC_LEN]) -> ServerKey {
        ServerKey(bytes)
    }

    pub(crate) fn bytes(&self) -> &[u8; PUBLIC_LEN] {
        &self.0
    }

    /// Whether `signature` is this key's over `msg`.
    pub(crate) fn verifies(&self, msg: &[u8], signature: &[u8]) -> bool {
        UnparsedPublicKey::new(&ED25519, &self.0)
            .verify(msg, signature)
            .is_ok()
    }

    pub fn fingerprint(&self) -> Fingerprint {
        let mut data = FINGERPRINT_DOMAIN.to_vec();
        data.extend_from_slice(&self.0);
        let hash = digest(&SHA256, &data);
        let mut b = [0u8; 16];
        let keep = FINGERPRINT_BITS as usize / 8;
        b[16 - keep..].copy_from_slice(&hash.as_ref()[..keep]);
        Fingerprint(u128::from_be_bytes(b))
    }
}

/// What a person compares or a pairing string carries of a server's key: the
/// first 120 bits of its SHA-256 hash, written as five groups of five letters
/// like a pairing secret (`abcde-fghjk-mnpqr-stuvw-xyz23`).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fingerprint(u128);

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut v = self.0;
        let mut letters = [0u8; GROUPS * GROUP_LEN];
        for slot in letters.iter_mut().rev() {
            *slot = LETTERS[(v % LETTERS.len() as u128) as usize];
            v /= LETTERS.len() as u128;
        }
        for (i, group) in letters.chunks(GROUP_LEN).enumerate() {
            if i > 0 {
                f.write_str("-")?;
            }
            f.write_str(std::str::from_utf8(group).map_err(|_| fmt::Error)?)?;
        }
        Ok(())
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for Fingerprint {
    type Err = String;

    /// Reads back what [`Fingerprint`]'s `Display` wrote; nothing else.
    fn from_str(s: &str) -> Result<Fingerprint, String> {
        let bad = || format!("{s:?} is not a server fingerprint");
        if s.len() != FINGERPRINT_TEXT_LEN {
            return Err(bad());
        }
        let mut v: u128 = 0;
        for (i, b) in s.bytes().enumerate() {
            if i % (GROUP_LEN + 1) == GROUP_LEN {
                if b != b'-' {
                    return Err(bad());
                }
                continue;
            }
            let digit = LETTERS.iter().position(|l| *l == b).ok_or_else(bad)?;
            // 31^25 is below 2^124: this does not overflow.
            v = v * LETTERS.len() as u128 + digit as u128;
        }
        if v >> FINGERPRINT_BITS != 0 {
            return Err(bad());
        }
        Ok(Fingerprint(v))
    }
}

/// Which server key a client takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trust {
    /// The one the pairing string named.
    Pinned(Fingerprint),
    /// The pairing string named none: the first server that proves it holds
    /// the secret is noted in this file, by the secret's hash, and from then
    /// on only that one is taken for that secret.
    FirstUse(PathBuf),
}

impl Trust {
    /// The key to expect of a server paired by `secret`; `None` when any
    /// server that holds the secret is taken (and then remembered).
    pub fn expected(&self, secret: &str) -> io::Result<Option<Fingerprint>> {
        match self {
            Trust::Pinned(fp) => Ok(Some(*fp)),
            Trust::FirstUse(path) => {
                let id = known_id(secret);
                Ok(read_known(path)?
                    .lines()
                    .filter_map(|l| l.split_once(' '))
                    .find(|(k, _)| *k == id)
                    .and_then(|(_, fp)| fp.trim().parse().ok()))
            }
        }
    }

    /// Notes `fp` as the server of `secret`, in place of any noted before;
    /// nothing to note when pinned.
    pub fn remember(&self, secret: &str, fp: Fingerprint) -> io::Result<()> {
        let Trust::FirstUse(path) = self else {
            return Ok(());
        };
        let id = known_id(secret);
        let mut text = String::from(KNOWN_HEADER);
        for line in read_known(path)?.lines() {
            let keep = !line.starts_with('#') && line.split_once(' ').is_some_and(|(k, _)| k != id);
            if keep {
                text.push_str(line);
                text.push('\n');
            }
        }
        text.push_str(&format!("{id} {fp}\n"));
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = tmp_beside(path);
        write_private(&tmp, text.as_bytes())?;
        fs::rename(&tmp, path).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

const KNOWN_HEADER: &str = "# Floe servers taken on first use: a hash of the pairing secret and the\n\
     # server's key fingerprint. A pairing string with a fingerprint goes first.\n";

fn read_known(path: &Path) -> io::Result<String> {
    match fs::read_to_string(path) {
        Ok(t) => Ok(t),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e),
    }
}

/// How `secret` is named in the file of servers taken on first use: the
/// secret itself is not written there.
fn known_id(secret: &str) -> String {
    let mut data = KNOWN_DOMAIN.to_vec();
    data.extend_from_slice(secret.as_bytes());
    digest(&SHA256, &data).as_ref()[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "floe-identity-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn fingerprints_read_back_and_refuse_other_text() {
        for _ in 0..50 {
            let fp = Identity::generate().unwrap().fingerprint();
            let text = fp.to_string();
            assert_eq!(text.len(), FINGERPRINT_TEXT_LEN);
            assert_eq!(text.split('-').count(), GROUPS, "{text}");
            assert_eq!(text.parse::<Fingerprint>(), Ok(fp));
        }
        assert_eq!(Fingerprint(0).to_string(), "aaaaa-aaaaa-aaaaa-aaaaa-aaaaa");
        let top = Fingerprint((1u128 << FINGERPRINT_BITS) - 1);
        assert_eq!(top.to_string().parse::<Fingerprint>(), Ok(top));
        for bad in [
            "",
            "aaaaa-aaaaa-aaaaa-aaaaa",
            "aaaaa-aaaaa-aaaaa-aaaaa-aaaaa-",
            "aaaaa aaaaa-aaaaa-aaaaa-aaaaa",
            "aaaaa-aaaaa-aaaaa-aaaaa-aaaai",
            "AAAAA-AAAAA-AAAAA-AAAAA-AAAAA",
            // Above 2^120.
            "99999-99999-99999-99999-99999",
        ] {
            assert!(bad.parse::<Fingerprint>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_key_signs_and_only_it_verifies() {
        let (a, b) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        assert_ne!(a.fingerprint(), b.fingerprint());
        let sig = a.sign(b"transcript");
        assert!(a.key().verifies(b"transcript", &sig));
        assert!(!a.key().verifies(b"transcripT", &sig));
        assert!(!b.key().verifies(b"transcript", &sig));
        let back = ServerKey::from_bytes(*a.key().bytes());
        assert_eq!(back.fingerprint(), a.fingerprint());
    }

    #[test]
    fn the_key_file_is_made_once_and_kept() {
        let dir = temp_dir("key");
        let path = dir.join("server.key");
        let made = Identity::load_or_create(&path).unwrap();
        let again = Identity::load_or_create(&path).unwrap();
        assert_eq!(made.fingerprint(), again.fingerprint());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            Identity::load_or_create(&path).unwrap();
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Nothing left beside it.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["server.key"]);

        // Made by several at once, they all get the one key.
        let racing = temp_dir("key-race").join("server.key");
        let ids: Vec<Fingerprint> = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|_| s.spawn(|| Identity::load_or_create(&racing).unwrap().fingerprint()))
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(ids.iter().all(|f| *f == ids[0]), "{ids:?}");

        fs::write(&path, b"not a key").unwrap();
        let e = Identity::load_or_create(&path).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(racing.parent().unwrap()).unwrap();
    }

    #[test]
    fn first_use_remembers_per_secret_and_pinned_names_its_own() {
        let dir = temp_dir("known");
        let path = dir.join("known_servers");
        let trust = Trust::FirstUse(path.clone());
        let (a, b) = (
            Identity::generate().unwrap().fingerprint(),
            Identity::generate().unwrap().fingerprint(),
        );
        assert_eq!(trust.expected("one").unwrap(), None);
        trust.remember("one", a).unwrap();
        trust.remember("two", b).unwrap();
        assert_eq!(trust.expected("one").unwrap(), Some(a));
        assert_eq!(trust.expected("two").unwrap(), Some(b));
        assert_eq!(trust.expected("three").unwrap(), None);
        // Noted again, the new one takes the place of the old.
        trust.remember("one", b).unwrap();
        assert_eq!(trust.expected("one").unwrap(), Some(b));
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
        assert_eq!(lines.len(), 2, "{text}");
        // The secrets themselves are not written.
        assert!(
            lines
                .iter()
                .all(|l| !l.contains("one") && !l.contains("two"))
        );

        let pinned = Trust::Pinned(a);
        assert_eq!(pinned.expected("one").unwrap(), Some(a));
        pinned.remember("one", b).unwrap();
        assert_eq!(trust.expected("one").unwrap(), Some(b));
        fs::remove_dir_all(&dir).unwrap();
    }
}
