//! The server port carries two kinds of connection (`proto::Channel`): the
//! control channel of a session, and the file channel the client opens next
//! to it for copying files. [`listen`] tells them apart and hands control
//! connections to the session loop; a file channel goes to the clipboard link
//! of the running session ([`bind`]), or waits for it.

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::Duration;

use proto::{Channel, Conn};

use crate::cliplink::ClipLink;

/// Longest wait for the first bytes, and for the handshake of a file channel.
const FIRST_BYTES_TIMEOUT: Duration = Duration::from_secs(5);

/// The session's link and a file channel that came before it.
#[derive(Default)]
struct Slot {
    /// Where received files go; `None` until [`listen`] runs.
    root: Option<PathBuf>,
    link: Option<Weak<ClipLink>>,
    pending: Option<(Conn, TcpStream)>,
}

static SLOT: Mutex<Slot> = Mutex::new(Slot {
    root: None,
    link: None,
    pending: None,
});

fn slot() -> MutexGuard<'static, Slot> {
    SLOT.lock().unwrap_or_else(|e| e.into_inner())
}

/// A connection the session loop serves, or why accepting stopped.
pub(crate) type Accepted = io::Result<(TcpStream, SocketAddr)>;

/// Accepts on `listener` from a thread of its own: control connections come
/// out of the returned receiver, file channels go to the session's link.
/// Turns file copy on for the sessions that follow, and removes old received
/// copies.
pub(crate) fn listen(
    listener: TcpListener,
    secret: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> Receiver<Accepted> {
    match clip::files::incoming_root() {
        Some(root) => {
            clip::files::clean_stale(&root, clip::files::STALE_AFTER);
            log!("received files go to {}", root.display());
            slot().root = Some(root);
        }
        None => log!("no folder for received files; file copy is off"),
    }
    dispatch(listener, secret, stop, attach)
}

/// [`listen`] without the global state: `on_files` gets each file channel
/// after its handshake, with a clone of its stream.
pub(crate) fn dispatch<F>(
    listener: TcpListener,
    secret: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
    on_files: F,
) -> Receiver<Accepted>
where
    F: Fn(Conn, TcpStream) + Send + Sync + 'static,
{
    let (tx, rx) = mpsc::channel();
    let on_files = Arc::new(on_files);
    let secret: Arc<str> = secret.into();
    thread::spawn(move || {
        loop {
            let (stream, addr) = match listener.accept() {
                // Woken to end: the listener goes with this thread.
                _ if stop.load(std::sync::atomic::Ordering::Acquire) => return,
                Ok(a) => a,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            let (tx, on_files, secret) = (tx.clone(), on_files.clone(), secret.clone());
            thread::spawn(move || match Channel::peek(&stream, FIRST_BYTES_TIMEOUT) {
                Ok(Some(Channel::Control)) => {
                    let _ = stream.set_read_timeout(None);
                    let _ = tx.send(Ok((stream, addr)));
                }
                Ok(Some(Channel::Files)) => match file_channel(stream, &secret) {
                    Ok((conn, socket)) => {
                        log!("file channel from {addr}");
                        on_files(conn, socket);
                    }
                    Err(e) => log!("file channel from {addr} failed: {e}"),
                },
                Ok(None) => log!("connection from {addr} is not a Floe client; closed"),
                Err(e) => log!("connection from {addr} sent nothing: {e}"),
            });
        }
    });
    rx
}

fn file_channel(stream: TcpStream, secret: &str) -> Result<(Conn, TcpStream), proto::ProtoError> {
    let socket = stream.try_clone()?;
    stream.set_read_timeout(Some(FIRST_BYTES_TIMEOUT))?;
    let conn = Conn::server_for(stream, secret, Channel::Files)?;
    conn.set_read_timeout(None)?;
    socket.set_read_timeout(None)?;
    Ok((conn, socket))
}

fn attach(conn: Conn, socket: TcpStream) {
    let mut s = slot();
    match s.link.as_ref().and_then(Weak::upgrade) {
        Some(link) => {
            drop(s);
            link.attach_files(conn, socket);
        }
        None => s.pending = Some((conn, socket)),
    }
}

/// Shares copied files through `link` for the session it belongs to, when
/// [`listen`] turned file copy on.
pub(crate) fn bind(link: &Arc<ClipLink>) {
    let mut s = slot();
    let Some(root) = s.root.clone() else {
        return;
    };
    link.enable_files(root);
    s.link = Some(Arc::downgrade(link));
    if let Some((conn, socket)) = s.pending.take() {
        drop(s);
        link.attach_files(conn, socket);
    }
}

/// Ends [`bind`] at the end of the session.
pub(crate) fn unbind() {
    let mut s = slot();
    s.link = None;
    s.pending = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_and_file_channels_are_told_apart() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (files_tx, files_rx) = mpsc::channel();
        let files_tx = Mutex::new(files_tx);
        let incoming = dispatch(
            listener,
            "pw".into(),
            Arc::default(),
            move |conn, socket| {
                let _ = files_tx.lock().unwrap().send((conn, socket));
            },
        );

        let file = thread::spawn(move || {
            let s = TcpStream::connect(addr).unwrap();
            let mut c = Conn::client_for(s, "pw", Channel::Files).unwrap();
            c.send(&proto::Msg::Bye).unwrap();
            c
        });
        let (mut conn, _socket) = files_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(conn.recv().unwrap(), proto::Msg::Bye);
        let _client = file.join().unwrap();

        let control = thread::spawn(move || {
            let s = TcpStream::connect(addr).unwrap();
            Conn::client(s, "pw").map(|_| ())
        });
        let (stream, _) = incoming
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .unwrap();
        let server = Conn::server(stream, "pw").unwrap();
        control.join().unwrap().unwrap();
        assert!(server.peer_addr().is_ok());

        let mut junk = TcpStream::connect(addr).unwrap();
        io::Write::write_all(&mut junk, b"GET / HTTP/1.0\r\n\r\n").unwrap();
        drop(junk);
        assert!(incoming.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(files_rx.recv_timeout(Duration::from_millis(10)).is_err());
    }

    #[test]
    fn a_file_channel_stays_open_while_nothing_is_sent() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (files_tx, files_rx) = mpsc::channel();
        let files_tx = Mutex::new(files_tx);
        let _incoming = dispatch(
            listener,
            "pw".into(),
            Arc::default(),
            move |conn, socket| {
                let _ = files_tx.lock().unwrap().send((conn, socket));
            },
        );
        let file = thread::spawn(move || {
            let s = TcpStream::connect(addr).unwrap();
            let mut c = Conn::client_for(s, "pw", Channel::Files).unwrap();
            // Longer than every timeout used while the channel was set up,
            // with the server already waiting to read.
            thread::sleep(FIRST_BYTES_TIMEOUT + Duration::from_secs(1));
            c.send(&proto::Msg::Bye).unwrap();
            c
        });
        let (conn, _socket) = files_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let (mut reader, _writer) = conn.split();
        assert_eq!(reader.recv().unwrap(), proto::Msg::Bye);
        let _client = file.join().unwrap();
    }
}
