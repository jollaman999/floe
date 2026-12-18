//! Wire protocol shared by the Floe server and client.
//!
//! - Control channel (TCP): [`Conn`] runs a pairing-secret handshake, then carries
//!   [`Msg`] values as `u32 len | ChaCha20-Poly1305 ciphertext` frames. A
//!   large clipboard goes in parts ([`ClipSender`], [`ClipJoiner`]) so keys
//!   and pings are not held up behind it.
//! - Motion channel (UDP): [`MotionSender`] / [`MotionReceiver`] carry absolute
//!   cursor positions as encrypted datagrams; only the newest one is accepted.
//! - [`status::Status`]: what a running server or client shows in its tray.
//!
//! Handshake (before any `Msg`), all integers big-endian:
//!
//! ```text
//! C -> S  "FLOE" | version:u16 | client_random:[u8;32]
//! S -> C  "FLOE" | version:u16 | server_random:[u8;32] | server_confirm:[u8;32]
//! C -> S  client_confirm:[u8;32]
//! ```
//!
//! Keys come from HKDF-SHA256 with salt = client_random | server_random and the
//! pairing secret as input key material. The confirm values are HMAC-SHA256 over the
//! transcript, so a wrong secret is reported as [`ProtoError::SecretMismatch`] on both
//! sides before any message is exchanged.

mod clipparts;
mod conn;
mod crypto;
mod error;
pub mod mac_keys;
mod motion;
mod msg;
pub mod status;
mod wire;

pub use clipparts::{CLIP_WINDOW, ClipJoiner, ClipSender};
pub use conn::{Channel, Conn, ConnReader, ConnWriter, LastHeard};
pub use error::ProtoError;
pub use motion::{
    MOTION_PACKET_LEN, Motion, MotionDrop, MotionFilter, MotionKey, MotionReceiver, MotionSender,
};
pub use msg::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Msg, WHEEL_DELTA,
};

/// Protocol version sent in the handshake and in `Hello` / `Welcome`.
pub const PROTOCOL_VERSION: u16 = 3;

/// Default port for both the TCP control channel and the UDP motion channel.
pub const DEFAULT_PORT: u16 = 24900;

/// Largest encoded message (frame payload before encryption).
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Largest `data` in a single `ClipPart`; a `ClipOffer` whose encoding is
/// larger goes in parts.
pub const CLIP_PART_MAX: usize = 64 * 1024;

/// Largest `data` in a single `FileChunk`.
pub const FILE_CHUNK_MAX: usize = 64 * 1024;
