//! Wire protocol shared by the jolla-kvm server and client.
//!
//! - Control channel (TCP): [`Conn`] runs a pairing-secret handshake, then carries
//!   [`Msg`] values as `u32 len | ChaCha20-Poly1305 ciphertext` frames.
//! - Motion channel (UDP): [`MotionSender`] / [`MotionReceiver`] carry absolute
//!   cursor positions as encrypted datagrams; only the newest one is accepted.
//!
//! Handshake (before any `Msg`), all integers big-endian:
//!
//! ```text
//! C -> S  "JKVM" | version:u16 | client_random:[u8;32]
//! S -> C  "JKVM" | version:u16 | server_random:[u8;32] | server_confirm:[u8;32]
//! C -> S  client_confirm:[u8;32]
//! ```
//!
//! Keys come from HKDF-SHA256 with salt = client_random | server_random and the
//! pairing secret as input key material. The confirm values are HMAC-SHA256 over the
//! transcript, so a wrong secret is reported as [`ProtoError::SecretMismatch`] on both
//! sides before any message is exchanged.

mod conn;
mod crypto;
mod error;
mod motion;
mod msg;
mod wire;

pub use conn::{Conn, ConnReader, ConnWriter};
pub use error::ProtoError;
pub use motion::{
    MOTION_PACKET_LEN, Motion, MotionDrop, MotionFilter, MotionKey, MotionReceiver, MotionSender,
};
pub use msg::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Msg, WHEEL_DELTA,
};

/// Protocol version sent in the handshake and in `Hello` / `Welcome`.
pub const PROTOCOL_VERSION: u16 = 1;

/// Default port for both the TCP control channel and the UDP motion channel.
pub const DEFAULT_PORT: u16 = 24900;

/// Largest encoded message (frame payload before encryption).
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Largest `data` in a single `FileChunk`.
pub const FILE_CHUNK_MAX: usize = 64 * 1024;
