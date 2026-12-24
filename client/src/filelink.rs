//! The file channel: a second connection to the server, next to the control
//! channel, that copied files travel over (see `clip::files`).

use std::net::TcpStream;
use std::time::Duration;

use proto::{Channel, Conn, Fingerprint, Msg, PROTOCOL_VERSION};

use crate::ClientConfig;
use crate::cliplink::ClipLink;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

fn log(msg: impl AsRef<str>) {
    eprintln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Turns file copy on for `link`, receiving into the usual folder, and
/// removes old received copies there.
pub(crate) fn enable(link: &ClipLink) {
    let Some(root) = clip::files::incoming_root() else {
        log("no folder for received files; file copy is off");
        return;
    };
    clip::files::clean_stale(&root, clip::files::STALE_AFTER);
    log(format!("received files go to {}", root.display()));
    link.enable_files(root);
}

/// Opens a file channel to the server for session `session` (from its
/// `Welcome`) and gives it to `link`. The server must prove it holds `key`,
/// the key its control channel proved. A failure is logged: the session goes
/// on without file copy.
pub(crate) fn open(cfg: &ClientConfig, key: Fingerprint, link: &ClipLink, session: u64) {
    match connect(cfg, key, session) {
        Ok((conn, socket)) => {
            log("file channel open");
            link.attach_files(conn, socket);
        }
        Err(e) => log(format!(
            "file channel to {}: {e}; files not shared",
            cfg.server
        )),
    }
}

/// Opens a file channel for session `session` to the server holding `key`,
/// without attaching it; returns it with a clone of its stream.
pub(crate) fn connect(
    cfg: &ClientConfig,
    key: Fingerprint,
    session: u64,
) -> Result<(Conn, TcpStream), proto::ProtoError> {
    let stream = TcpStream::connect_timeout(&cfg.server, CONNECT_TIMEOUT)?;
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
