use std::fmt;
use std::io;

#[derive(Debug)]
pub enum ProtoError {
    Io(io::Error),
    /// Input ended before a complete value was read.
    Truncated,
    /// Bytes were left over after a complete message.
    TrailingBytes,
    UnknownTag(u8),
    BadBool(u8),
    BadUtf8,
    /// A drag side outside left, right, top and bottom, or a set of sides
    /// with other bits set.
    BadSide(u8),
    /// A length field or an encoded message is larger than allowed.
    TooLarge {
        len: usize,
        max: usize,
    },
    /// The peer does not speak this protocol.
    BadMagic,
    VersionMismatch {
        ours: u16,
        theirs: u16,
    },
    /// The peers were configured with different pairing secrets.
    SecretMismatch,
    EmptySecret,
    /// A frame failed authentication (tampered, reordered or wrong key).
    Decrypt,
    NonceExhausted,
    /// The system random number generator failed.
    Random,
}

impl fmt::Display for ProtoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "i/o error: {e}"),
            Self::Truncated => f.write_str("truncated input"),
            Self::TrailingBytes => f.write_str("trailing bytes after message"),
            Self::UnknownTag(t) => write!(f, "unknown message tag {t}"),
            Self::BadBool(b) => write!(f, "invalid bool byte {b}"),
            Self::BadUtf8 => f.write_str("invalid utf-8 string"),
            Self::BadSide(s) => write!(f, "invalid drag side {s}"),
            Self::TooLarge { len, max } => write!(f, "length {len} exceeds limit {max}"),
            Self::BadMagic => f.write_str("peer is not a Floe endpoint"),
            Self::VersionMismatch { ours, theirs } => {
                write!(f, "protocol version mismatch: ours {ours}, peer {theirs}")
            }
            Self::SecretMismatch => f.write_str("pairing secret does not match the peer"),
            Self::EmptySecret => f.write_str("pairing secret is empty"),
            Self::Decrypt => f.write_str("frame failed authentication"),
            Self::NonceExhausted => f.write_str("nonce counter exhausted"),
            Self::Random => f.write_str("system random number generator failed"),
        }
    }
}

impl std::error::Error for ProtoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for ProtoError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
