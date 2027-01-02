//! Wire protocol shared by the Floe server and client.
//!
//! - Control channel (TCP): [`Conn`] runs a PAKE handshake on the pairing secret, then carries
//!   [`Msg`] values as `u32 len | ciphertext` frames, sealed with the connection's [`Cipher`]. A
//!   large clipboard goes in parts ([`ClipSender`], [`ClipJoiner`]) so keys
//!   and pings are not held up behind it.
//! - Motion channel (UDP): [`MotionSender`] / [`MotionReceiver`] carry absolute
//!   cursor positions as encrypted datagrams; only the newest one is accepted.
//! - Input datagrams (UDP): [`InputSender`] / [`InputReader`] carry the
//!   server's control messages, the keys and buttons among them, beside the
//!   control channel; each counts once, from whichever comes first.
//! - [`log`]: log lines the threads the input goes through do not wait for.
//! - [`status::Status`]: what a running server or client shows in its tray.
//!
//! Handshake (before any `Msg`), all integers big-endian:
//!
//! ```text
//! C -> S  magic | version:u16 | client_random:[u8;32]
//! S -> C  magic | version:u16 | server_random:[u8;32]
//! C -> S  pake1:[u8;48]                       session id and CPace point
//! S -> C  pake2:[u8;32] | server_confirm:[u8;32]
//! C -> S  client_confirm:[u8;32]
//! S -> C  sealed(server_key:[u8;32] | signature:[u8;64]) | tag:[u8;16]
//! ```
//!
//! `magic` is `FLOE` for the control channel and `FLOF` for a file channel. The
//! pairing secret goes only into CPace (a balanced PAKE over ristretto255), with
//! `"<magic> client"` and `"<magic> server"` as the two identities and both
//! hellos as associated data. The secret reaches the wire only through the
//! PAKE: the two points, which look random to anyone without it, and the
//! confirm values, keyed by the PAKE's output. Testing a guess against them
//! needs one side's private scalar, so a recorded connection gives nothing to
//! guess against offline, and an active attacker gets one guess per connection.
//!
//! The connection's [`Cipher`] is AES-256-GCM where both processors have
//! instructions for it, ChaCha20-Poly1305 otherwise. A client that has them
//! ends its random with a fixed mark, and a server that has them too answers
//! with the same mark. To a Floe that does not know the mark it is random
//! bytes, so the protocol version stays. The hellos are covered by the PAKE and
//! the confirm values: a mark changed on the way ends the handshake.
//!
//! Keys come from HKDF-SHA256 with salt = client_random | server_random and the
//! PAKE's shared secret as input key material. The confirm values are
//! HMAC-SHA256 over the transcript (hellos, pake1, pake2) with a role label, so
//! a wrong secret is reported as [`ProtoError::SecretMismatch`] on both sides
//! before any message is exchanged.
//!
//! The secret is the same on every computer paired with a server, so it only
//! tells that the other end belongs to the pairing. Who the server is, its
//! last flight tells: its long-term Ed25519 key ([`Identity`]) and its
//! signature over `"floe v7 server identity\0" | transcript`, sealed with
//! the connection's cipher under a key of its own from the same HKDF (nonce 0). It
//! goes only to a client whose confirm checked out. The client takes the key
//! only when the signature checks out and the key is the one it expects
//! ([`Trust`]), else [`ProtoError::ServerChanged`]. A client that holds the
//! secret and answers in the server's place has no such signature; relaying
//! the server's own does not help, as the transcript it signed holds the
//! PAKE points of the server's connection, not those of the relayed one.

#[cfg(target_os = "linux")]
pub mod bus;
pub mod child;
mod clipparts;
mod combo;
mod conn;
#[cfg(target_os = "linux")]
pub mod crash;
mod crypto;
mod error;
pub mod exe;
mod identity;
mod input;
pub mod log;
pub mod mac_keys;
pub mod mem;
mod motion;
mod msg;
pub mod prio;
pub mod remote;
pub mod repeat;
pub mod sock;
pub mod status;
mod tail;
mod trail;
#[cfg(target_os = "linux")]
pub mod wake;
mod wire;

pub use clipparts::{CLIP_WINDOW, ClipJoiner, ClipSender, ClipWhole};
pub use combo::{BadCombo, Combo, Cross, Crossing, Mods, key_name};
pub use conn::{Channel, Conn, ConnReader, ConnWriter, LastHeard};
pub use crypto::{Cipher, random_word};
pub use error::ProtoError;
pub use identity::{
    BINDING_LEN, FINGERPRINT_TEXT_LEN, Fingerprint, HelperPins, HelperProof, Identity,
    KnownHelpers, ServerKey, Trust,
};
pub use input::{InputAcks, InputPeer, InputReader, InputSender, is_numbered};
pub use motion::{
    Form, Frac, KEEPALIVE_BEAT, KEEPALIVE_FRACTIONS, KEEPALIVE_HELPER, KEEPALIVE_LATE,
    KEEPALIVE_OWN, KEEPALIVE_STROKES, MOTION_FINE_PACKET_LEN, MOTION_PACKET_LEN, MOTION_PACKET_MAX,
    MOTION_PROBE, Motion, MotionDrop, MotionFilter, MotionKey, MotionReceiver, MotionSender,
    SUBPIXELS, Waiting,
};
pub use msg::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, DragExit, FILES_SAY_IN,
    FILES_TAKE_METAS, FileMeta, HelperNote, LatePress, LateWheel, MAX_DRAG_EXITS, MAX_LATE,
    MAX_LATE_WHEEL, MAX_MONITORS, Monitor, Msg, WHEEL_DELTA,
};
pub use tail::{TAIL_AFTER, TAIL_EVERY, TAIL_PING, Tail};
pub use trail::{BUTTON_COUNTS, Spot};

/// Protocol version sent in the handshake and in `Hello` / `Welcome`. When it
/// goes up, add the release that speaks it to [`RELEASES`].
pub const PROTOCOL_VERSION: u16 = 8;

/// `dwExtraInfo` of what an input helper puts in with the mouse on Windows,
/// for its user's Floe to tell it. Not what a server marks its own input with:
/// the hooks of one on the same computer pass that by, and drop button-ups.
pub const HELPER_INPUT: usize = 0x466C_6F68;

/// The most characters of the Floe version a peer says it runs that are kept.
pub const APP_MAX: usize = 64;

/// The characters that turn the direction text is shown in (Unicode's
/// `Bidi_Control`): in a name they make it look like another, `exe.txt`
/// shown for `txt.exe`.
pub fn bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// `text`, which the peer chose, as menus, windows and notifications show
/// it: on one line, with a blank for each character that breaks the line,
/// controls or turns the direction, and at most `max` characters.
pub fn plain(text: &str, max: usize) -> String {
    text.chars()
        .take(max)
        .map(|c| match c {
            '\u{2028}' | '\u{2029}' => ' ',
            c if c.is_control() || bidi_control(c) => ' ',
            c => c,
        })
        .collect()
}

/// The Floe releases that speak each protocol version, oldest first, so a
/// peer refused for another version can be named by the release to install.
/// Versions without a row were never released. Add a row with every new
/// [`PROTOCOL_VERSION`], and name a new release here that keeps the last one.
pub const RELEASES: &[(u16, &str)] = &[
    (2, "0.1.0"),
    (3, "0.1.1"),
    (5, "0.1.2/0.1.3"),
    (7, "0.2.x"),
    (8, "0.3.x/0.4.x"),
];

/// The releases that speak protocol `version`, if any was released.
pub fn release_of(version: u16) -> Option<&'static str> {
    RELEASES
        .iter()
        .find(|(v, _)| *v == version)
        .map(|(_, name)| *name)
}

/// This Floe's version, sent in `Hello` and `Welcome` so each side can tell
/// the other's release apart within one protocol version.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Default port for both the TCP control channel and the UDP motion channel.
pub const DEFAULT_PORT: u16 = 24900;

/// Largest encoded message (frame payload before encryption).
pub const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Largest `data` in a single `ClipPart`; a `ClipOffer` whose encoding is
/// larger goes in parts.
pub const CLIP_PART_MAX: usize = 64 * 1024;

/// Largest `data` in a single `FileChunk`.
pub const FILE_CHUNK_MAX: usize = 64 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_protocol_version_names_its_release() {
        assert_eq!(RELEASES.last().map(|r| r.0), Some(PROTOCOL_VERSION));
        assert!(RELEASES.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(release_of(5), Some("0.1.2/0.1.3"));
        assert_eq!(release_of(6), None);
        assert_eq!(release_of(7), Some("0.2.x"));
        assert_eq!(release_of(PROTOCOL_VERSION), Some("0.3.x/0.4.x"));
    }

    #[test]
    fn what_the_peer_says_is_shown_on_one_line_and_not_turned_around() {
        for kept in [
            "0.3.3",
            "거실 노트북",
            "my desk 🐧👩\u{200d}💻",
            "ü\u{301}",
            "",
        ] {
            assert_eq!(plain(kept, 64), kept);
        }
        assert_eq!(plain("a\nb\tc\u{202e}d\u{2028}e\u{7f}", 64), "a b c d e ");
        assert_eq!(plain("거실 노트북", 3), "거실 ");
    }
}
