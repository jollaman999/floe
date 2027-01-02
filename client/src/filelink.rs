//! The file channel: a second connection to the server, next to the control
//! channel, that copied files travel over (see `clip::files`).

use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use proto::{Channel, Conn, Fingerprint, Msg, PROTOCOL_VERSION};

use crate::ClientConfig;
use crate::cliplink::ClipLink;
use crate::dial::CONNECT_TIMEOUT;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Turns file copy on for `link`, receiving into the usual folder, and
/// removes old received copies there.
pub(crate) fn enable(link: &ClipLink) {
    let Some(root) = clip::files::incoming_root() else {
        log("no folder for received files; file copy is off");
        return;
    };
    clip::files::clean_stale(&root, clip::files::STALE_AFTER);
    clip::files::clean_stale_later(&root);
    log(format!("received files go to {}", root.display()));
    link.enable_files(root);
}

/// Opens a file channel for session `session` (from its `Welcome`) to the
/// server, reached at `server`, which must prove it holds `key`, the key its
/// control channel proved; returns it, not attached, with a clone of its
/// stream.
pub(crate) fn connect(
    cfg: &ClientConfig,
    server: SocketAddr,
    key: Fingerprint,
    session: u64,
) -> Result<(Conn, TcpStream), proto::ProtoError> {
    let stream = TcpStream::connect_timeout(&server, CONNECT_TIMEOUT)?;
    // On the handles the handshake reads and writes through: on Windows each
    // handle keeps its own timeouts.
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let mut conn = Conn::client_for(stream, &cfg.secret, Some(&key), Channel::Files)?;
    // The server keeps a file channel per client: this names ours.
    conn.send(&Msg::Welcome {
        version: PROTOCOL_VERSION,
        session_id: session,
        app: proto::APP_VERSION.into(),
    })?;
    conn.set_read_timeout(None)?;
    conn.set_write_timeout(None)?;
    let socket = conn.try_clone_socket()?;
    Ok((conn, socket))
}
