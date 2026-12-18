use ring::aead::{self, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use ring::{hkdf, hmac};

use crate::error::ProtoError;

pub(crate) const RANDOM_LEN: usize = 32;
pub(crate) const CONFIRM_LEN: usize = 32;
pub(crate) const TAG_LEN: usize = 16;

const INFO_TCP_C2S: &[u8] = b"jolla-kvm v1 tcp c2s";
const INFO_TCP_S2C: &[u8] = b"jolla-kvm v1 tcp s2c";
const INFO_UDP_S2C: &[u8] = b"jolla-kvm v1 udp s2c";
const INFO_UDP_C2S: &[u8] = b"jolla-kvm v1 udp c2s";
const INFO_CONFIRM: &[u8] = b"jolla-kvm v1 confirm";

pub(crate) const LABEL_SERVER: &[u8] = b"server";
pub(crate) const LABEL_CLIENT: &[u8] = b"client";

pub(crate) struct SessionKeys {
    pub(crate) tcp_c2s: LessSafeKey,
    pub(crate) tcp_s2c: LessSafeKey,
    pub(crate) udp_s2c: LessSafeKey,
    pub(crate) udp_c2s: LessSafeKey,
    confirm: hmac::Key,
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn expand(prk: &hkdf::Prk, info: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    prk.expand(&[info], Len(out.len()))
        .and_then(|okm| okm.fill(&mut out))
        .expect("32 bytes is within the HKDF-SHA256 output limit");
    out
}

pub(crate) fn aead_key(bytes: &[u8; 32]) -> LessSafeKey {
    LessSafeKey::new(
        UnboundKey::new(&CHACHA20_POLY1305, bytes).expect("ChaCha20-Poly1305 key is 32 bytes"),
    )
}

pub(crate) fn random() -> Result<[u8; RANDOM_LEN], ProtoError> {
    let mut out = [0u8; RANDOM_LEN];
    SystemRandom::new()
        .fill(&mut out)
        .map_err(|_| ProtoError::Random)?;
    Ok(out)
}

impl SessionKeys {
    pub(crate) fn derive(
        secret: &[u8],
        client_random: &[u8; RANDOM_LEN],
        server_random: &[u8; RANDOM_LEN],
    ) -> Self {
        let mut salt = [0u8; RANDOM_LEN * 2];
        salt[..RANDOM_LEN].copy_from_slice(client_random);
        salt[RANDOM_LEN..].copy_from_slice(server_random);
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(secret);
        Self {
            tcp_c2s: aead_key(&expand(&prk, INFO_TCP_C2S)),
            tcp_s2c: aead_key(&expand(&prk, INFO_TCP_S2C)),
            udp_s2c: aead_key(&expand(&prk, INFO_UDP_S2C)),
            udp_c2s: aead_key(&expand(&prk, INFO_UDP_C2S)),
            confirm: hmac::Key::new(hmac::HMAC_SHA256, &expand(&prk, INFO_CONFIRM)),
        }
    }

    pub(crate) fn confirm(&self, label: &[u8], transcript: &[u8]) -> [u8; CONFIRM_LEN] {
        let mut ctx = hmac::Context::with_key(&self.confirm);
        ctx.update(label);
        ctx.update(transcript);
        let mut out = [0u8; CONFIRM_LEN];
        out.copy_from_slice(ctx.sign().as_ref());
        out
    }

    pub(crate) fn verify_confirm(&self, label: &[u8], transcript: &[u8], tag: &[u8]) -> bool {
        let mut data = Vec::with_capacity(label.len() + transcript.len());
        data.extend_from_slice(label);
        data.extend_from_slice(transcript);
        hmac::verify(&self.confirm, &data, tag).is_ok()
    }
}

pub(crate) fn nonce(counter: u64) -> Nonce {
    let mut n = [0u8; aead::NONCE_LEN];
    n[4..].copy_from_slice(&counter.to_be_bytes());
    Nonce::assume_unique_for_key(n)
}

/// Encrypts `buf[start..]` in place and appends the tag.
pub(crate) fn seal(
    key: &LessSafeKey,
    counter: u64,
    aad: &[u8],
    buf: &mut Vec<u8>,
    start: usize,
) -> Result<(), ProtoError> {
    let tag = key
        .seal_in_place_separate_tag(nonce(counter), Aad::from(aad), &mut buf[start..])
        .map_err(|_| ProtoError::Decrypt)?;
    buf.extend_from_slice(tag.as_ref());
    Ok(())
}

/// Decrypts `buf` (ciphertext followed by tag) in place and returns the plaintext.
pub(crate) fn open<'a>(
    key: &LessSafeKey,
    counter: u64,
    aad: &[u8],
    buf: &'a mut [u8],
) -> Result<&'a mut [u8], ProtoError> {
    key.open_in_place(nonce(counter), Aad::from(aad), buf)
        .map_err(|_| ProtoError::Decrypt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_inputs_give_same_keys_and_confirm() {
        let (c, s) = ([1u8; 32], [2u8; 32]);
        let a = SessionKeys::derive(b"pw", &c, &s);
        let b = SessionKeys::derive(b"pw", &c, &s);
        let tag = a.confirm(LABEL_SERVER, b"t");
        assert!(b.verify_confirm(LABEL_SERVER, b"t", &tag));
        assert!(!b.verify_confirm(LABEL_CLIENT, b"t", &tag));
        assert!(!SessionKeys::derive(b"pw2", &c, &s).verify_confirm(LABEL_SERVER, b"t", &tag));
        assert!(!SessionKeys::derive(b"pw", &s, &c).verify_confirm(LABEL_SERVER, b"t", &tag));
    }

    #[test]
    fn direction_keys_differ() {
        let k = SessionKeys::derive(b"pw", &[1; 32], &[2; 32]);
        let mut buf = b"xyz".to_vec();
        seal(&k.tcp_c2s, 0, b"", &mut buf, 0).unwrap();
        for other in [&k.tcp_s2c, &k.udp_s2c, &k.udp_c2s] {
            let mut copy = buf.clone();
            assert!(open(other, 0, b"", &mut copy).is_err());
        }
        let mut copy = buf.clone();
        assert!(open(&k.tcp_c2s, 1, b"", &mut copy).is_err());
        assert_eq!(open(&k.tcp_c2s, 0, b"", &mut buf).unwrap(), b"xyz");
    }
}
