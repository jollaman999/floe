use pake_cpace::{CPace, STEP1_PACKET_BYTES, STEP2_PACKET_BYTES, Step1Out};
use ring::aead::{self, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::rand::{SecureRandom, SystemRandom};
use ring::{hkdf, hmac};

use crate::error::ProtoError;

pub(crate) const RANDOM_LEN: usize = 32;
pub(crate) const CONFIRM_LEN: usize = 32;
pub(crate) const TAG_LEN: usize = 16;
/// The client's PAKE message: a 16-byte session id and a ristretto255 point.
pub(crate) const PAKE1_LEN: usize = STEP1_PACKET_BYTES;
/// The server's PAKE message: a ristretto255 point.
pub(crate) const PAKE2_LEN: usize = STEP2_PACKET_BYTES;
/// The secret both sides hold once the PAKE is done.
pub(crate) const SHARED_LEN: usize = 64;

const INFO_TCP_C2S: &[u8] = b"floe v5 tcp c2s";
const INFO_TCP_S2C: &[u8] = b"floe v5 tcp s2c";
const INFO_UDP_S2C: &[u8] = b"floe v5 udp s2c";
const INFO_UDP_C2S: &[u8] = b"floe v5 udp c2s";
const INFO_CONFIRM: &[u8] = b"floe v5 confirm";
const INFO_IDENTITY: &[u8] = b"floe v7 identity";

pub(crate) const LABEL_SERVER: &[u8] = b"server";
pub(crate) const LABEL_CLIENT: &[u8] = b"client";

/// Who takes part in a PAKE run, and on what. Both sides must give the same
/// values or they end up with different secrets.
pub(crate) struct PakeContext<'a> {
    /// Name of the side that sends the first PAKE message.
    pub(crate) client_id: &'a str,
    /// Name of the side that answers it.
    pub(crate) server_id: &'a str,
    /// Everything said before the PAKE messages (both hellos), so a PAKE run
    /// cannot be lifted into another connection.
    pub(crate) transcript: &'a [u8],
}

/// The client's half-done PAKE (CPace over ristretto255), waiting for the
/// server's answer.
pub(crate) struct PakeClient(Step1Out);

fn shared(k: pake_cpace::SharedKeys) -> [u8; SHARED_LEN] {
    let mut out = [0u8; SHARED_LEN];
    out[..32].copy_from_slice(&k.k1);
    out[32..].copy_from_slice(&k.k2);
    out
}

fn pake_error(e: pake_cpace::Error) -> ProtoError {
    match e {
        pake_cpace::Error::Random(_) => ProtoError::Random,
        // A point that is not a valid group element, or the identity. A peer
        // that knows the secret never sends one, so it is told like a wrong
        // secret.
        pake_cpace::Error::InvalidPublicKey | pake_cpace::Error::Overflow(_) => {
            ProtoError::SecretMismatch
        }
    }
}

impl PakeClient {
    /// Starts the PAKE; the returned message goes to the server.
    pub(crate) fn start(
        secret: &str,
        ctx: &PakeContext<'_>,
    ) -> Result<(PakeClient, [u8; PAKE1_LEN]), ProtoError> {
        let step1 = CPace::step1(secret, ctx.client_id, ctx.server_id, Some(ctx.transcript))
            .map_err(pake_error)?;
        let msg = step1.packet();
        Ok((PakeClient(step1), msg))
    }

    /// Takes the server's message and gives the shared secret. With a wrong
    /// secret on either side the two results differ; nothing here tells.
    pub(crate) fn finish(&self, msg: &[u8; PAKE2_LEN]) -> Result<[u8; SHARED_LEN], ProtoError> {
        self.0.step3(msg).map(shared).map_err(pake_error)
    }
}

/// The server's side of the PAKE: answers the client's message, giving the
/// shared secret and the message to send back.
pub(crate) fn pake_answer(
    secret: &str,
    ctx: &PakeContext<'_>,
    msg: &[u8; PAKE1_LEN],
) -> Result<([u8; SHARED_LEN], [u8; PAKE2_LEN]), ProtoError> {
    let step2 = CPace::step2(
        msg,
        secret,
        ctx.client_id,
        ctx.server_id,
        Some(ctx.transcript),
    )
    .map_err(pake_error)?;
    Ok((shared(step2.shared_keys()), step2.packet()))
}

pub(crate) struct SessionKeys {
    pub(crate) tcp_c2s: LessSafeKey,
    pub(crate) tcp_s2c: LessSafeKey,
    pub(crate) udp_s2c: LessSafeKey,
    pub(crate) udp_c2s: LessSafeKey,
    /// Seals the server's key and signature, the handshake's last flight.
    pub(crate) identity: LessSafeKey,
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
    /// Keys from the PAKE's shared secret. The randoms go in as the salt.
    pub(crate) fn derive(
        shared: &[u8; SHARED_LEN],
        client_random: &[u8; RANDOM_LEN],
        server_random: &[u8; RANDOM_LEN],
    ) -> Self {
        let mut salt = [0u8; RANDOM_LEN * 2];
        salt[..RANDOM_LEN].copy_from_slice(client_random);
        salt[RANDOM_LEN..].copy_from_slice(server_random);
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(shared);
        Self {
            tcp_c2s: aead_key(&expand(&prk, INFO_TCP_C2S)),
            tcp_s2c: aead_key(&expand(&prk, INFO_TCP_S2C)),
            udp_s2c: aead_key(&expand(&prk, INFO_UDP_S2C)),
            udp_c2s: aead_key(&expand(&prk, INFO_UDP_C2S)),
            identity: aead_key(&expand(&prk, INFO_IDENTITY)),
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

    const CTX: PakeContext<'static> = PakeContext {
        client_id: "FLOE client",
        server_id: "FLOE server",
        transcript: b"hellos",
    };

    fn run(
        client_secret: &str,
        server_secret: &str,
        client_ctx: &PakeContext<'_>,
        server_ctx: &PakeContext<'_>,
    ) -> ([u8; SHARED_LEN], [u8; SHARED_LEN]) {
        let (client, msg1) = PakeClient::start(client_secret, client_ctx).unwrap();
        let (server_shared, msg2) = pake_answer(server_secret, server_ctx, &msg1).unwrap();
        (client.finish(&msg2).unwrap(), server_shared)
    }

    #[test]
    fn pake_agrees_only_on_the_same_secret_and_context() {
        let (c, s) = run("pw", "pw", &CTX, &CTX);
        assert_eq!(c, s);
        let (c2, s2) = run("pw", "pw", &CTX, &CTX);
        assert_eq!(c2, s2);
        assert_ne!(c, c2, "each run gives a fresh secret");

        let (c, s) = run("pw", "pw2", &CTX, &CTX);
        assert_ne!(c, s);
        let swapped = PakeContext {
            client_id: CTX.server_id,
            server_id: CTX.client_id,
            ..CTX
        };
        let (c, s) = run("pw", "pw", &CTX, &swapped);
        assert_ne!(c, s);
        let files = PakeContext {
            client_id: "FLOF client",
            server_id: "FLOF server",
            ..CTX
        };
        let (c, s) = run("pw", "pw", &CTX, &files);
        assert_ne!(c, s);
        let other = PakeContext {
            transcript: b"hellos!",
            ..CTX
        };
        let (c, s) = run("pw", "pw", &CTX, &other);
        assert_ne!(c, s);
    }

    #[test]
    fn invalid_points_are_refused() {
        let (client, mut msg1) = PakeClient::start("pw", &CTX).unwrap();
        // All zeros is the identity; all ones is not a canonical encoding.
        for bad in [[0u8; 32], [0xff; 32]] {
            msg1[16..].copy_from_slice(&bad);
            assert!(matches!(
                pake_answer("pw", &CTX, &msg1),
                Err(ProtoError::SecretMismatch)
            ));
            assert!(matches!(
                client.finish(&bad),
                Err(ProtoError::SecretMismatch)
            ));
        }
    }

    #[test]
    fn same_inputs_give_same_keys_and_confirm() {
        let (c, s) = ([1u8; 32], [2u8; 32]);
        let a = SessionKeys::derive(&[3; SHARED_LEN], &c, &s);
        let b = SessionKeys::derive(&[3; SHARED_LEN], &c, &s);
        let tag = a.confirm(LABEL_SERVER, b"t");
        assert!(b.verify_confirm(LABEL_SERVER, b"t", &tag));
        assert!(!b.verify_confirm(LABEL_CLIENT, b"t", &tag));
        assert!(!b.verify_confirm(LABEL_SERVER, b"u", &tag));
        assert!(
            !SessionKeys::derive(&[4; SHARED_LEN], &c, &s).verify_confirm(LABEL_SERVER, b"t", &tag)
        );
        assert!(
            !SessionKeys::derive(&[3; SHARED_LEN], &s, &c).verify_confirm(LABEL_SERVER, b"t", &tag)
        );
    }

    #[test]
    fn direction_keys_differ() {
        let k = SessionKeys::derive(&[3; SHARED_LEN], &[1; 32], &[2; 32]);
        let mut buf = b"xyz".to_vec();
        seal(&k.tcp_c2s, 0, b"", &mut buf, 0).unwrap();
        for other in [&k.tcp_s2c, &k.udp_s2c, &k.udp_c2s, &k.identity] {
            let mut copy = buf.clone();
            assert!(open(other, 0, b"", &mut copy).is_err());
        }
        let mut copy = buf.clone();
        assert!(open(&k.tcp_c2s, 1, b"", &mut copy).is_err());
        assert_eq!(open(&k.tcp_c2s, 0, b"", &mut buf).unwrap(), b"xyz");
    }
}
