//! The local clipboard, shared with the peer over one connection at a time.
//!
//! Changes another program makes go to the connected peer as `ClipOffer`.
//! Offers from the peer are put on the clipboard by a thread of their own, so a
//! slow clipboard (an image to convert, another program holding it) does not
//! hold up the connection; when several arrive meanwhile only the newest is
//! put.
//!
//! With [`ClipLink::enable_files`], files copied in a file manager go to the
//! peer as files over a file channel (see `clip::files`) instead of in
//! `ClipOffer`, and files the peer copied are put on the clipboard when they
//! have all come in.

use std::io;
use std::net::TcpStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use clip::files::{self, Files};
use clip::{Clipboard, Formats};
use proto::{Conn, Msg};

fn note(msg: &str) {
    eprintln!("{} client: {msg}", crate::APP);
}

/// `formats` without the ones that carry no bytes.
fn without_empty(formats: Formats) -> Formats {
    formats.into_iter().filter(|(_, d)| !d.is_empty()).collect()
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Offers from the peer waiting for the clipboard.
#[derive(Default)]
struct Incoming {
    latest: Option<Formats>,
    closed: bool,
}

struct Inner {
    clipboard: Mutex<Box<dyn Clipboard + Send>>,
    incoming: Mutex<Incoming>,
    wake: Condvar,
}

impl Inner {
    /// Hands `formats` to the setter thread.
    fn queue(&self, formats: Formats) {
        lock(&self.incoming).latest = Some(formats);
        self.wake.notify_one();
    }
}

type FilesSlot = Mutex<Option<Arc<Files>>>;

pub(crate) struct ClipLink {
    inner: Arc<Inner>,
    /// `seq` of the next `ClipOffer`; kept across connections.
    seq: Arc<AtomicU32>,
    setter: Option<JoinHandle<()>>,
    files: Arc<FilesSlot>,
}

/// "text/plain;charset=utf-8 5 B, image/png 300 B", for the log.
pub(crate) fn describe(formats: &[(String, Vec<u8>)]) -> String {
    let parts: Vec<String> = formats
        .iter()
        .map(|(m, d)| format!("{m} {} B", d.len()))
        .collect();
    parts.join(", ")
}

impl ClipLink {
    pub fn start(clipboard: Box<dyn Clipboard + Send>) -> io::Result<ClipLink> {
        let inner = Arc::new(Inner {
            clipboard: Mutex::new(clipboard),
            incoming: Mutex::new(Incoming::default()),
            wake: Condvar::new(),
        });
        let setter = {
            let inner = inner.clone();
            thread::Builder::new()
                .name("clip-set".into())
                .spawn(move || set_loop(&inner))?
        };
        Ok(ClipLink {
            inner,
            seq: Arc::new(AtomicU32::new(0)),
            setter: Some(setter),
            files: Arc::new(Mutex::new(None)),
        })
    }

    /// Shares copied files too, receiving them into folders under `root`.
    /// Does nothing when on already.
    pub fn enable_files(&self, root: PathBuf) {
        let mut slot = lock(&self.files);
        if slot.is_some() {
            return;
        }
        let inner = self.inner.clone();
        let paste = lock(&self.inner.clipboard).paste();
        let f = Files::new(root, Box::new(move |formats| inner.queue(formats)));
        f.paste_to(paste);
        *slot = Some(Arc::new(f));
    }

    pub fn files_enabled(&self) -> bool {
        lock(&self.files).is_some()
    }

    /// Copies files over `conn`, a file channel whose stream `socket` is a
    /// clone of, from now on; closes the one before. Dropped when files are
    /// off.
    pub fn attach_files(&self, conn: Conn, socket: TcpStream) {
        let Some(f) = lock(&self.files).clone() else {
            note("file channel dropped: file copy is off");
            return;
        };
        if let Err(e) = f.attach(conn, socket) {
            note(&format!("file channel: {e}"));
        }
    }

    /// The file copy, when on.
    pub fn files(&self) -> Option<Arc<Files>> {
        lock(&self.files).clone()
    }

    /// Closes the file channel, if any.
    pub fn detach_files(&self) {
        let f = lock(&self.files).clone();
        if let Some(f) = f {
            f.detach();
        }
    }

    /// Sends later local changes through `send`, replacing an earlier peer.
    /// `send` runs on a thread of the clipboard backend and must not block for
    /// long; a change too large for one message is logged and dropped.
    pub fn connect(&self, mut send: impl FnMut(Msg) -> bool + Send + 'static) {
        let seq = self.seq.clone();
        let files = self.files.clone();
        lock(&self.inner.clipboard).watch(Box::new(move |formats| {
            let shared = lock(&files).clone();
            let formats = match shared {
                Some(f) => match f.route(formats) {
                    Some(rest) => rest,
                    None => return,
                },
                None => files::without_files(formats),
            };
            // A format with no bytes says nothing; a desktop that failed to
            // take the peer's clipboard can report one (Plasma 6.5), and
            // sending it would wipe the peer's clipboard.
            let formats = without_empty(formats);
            if formats.is_empty() {
                return;
            }
            let len = clip::offer_len(&formats);
            if len > proto::MAX_FRAME_LEN {
                note(&format!(
                    "clipboard change of {len} bytes exceeds {}; not sent",
                    proto::MAX_FRAME_LEN
                ));
                return;
            }
            let seq = seq.fetch_add(1, Ordering::Relaxed);
            note(&format!(
                "clipboard {seq} to the peer: {}",
                describe(&formats)
            ));
            if !send(Msg::ClipOffer { seq, formats }) {
                note("clipboard change not sent: the connection is gone");
            }
        }));
    }

    /// Stops sending local changes; drops the `send` given to `connect`.
    pub fn disconnect(&self) {
        lock(&self.inner.clipboard).watch(Box::new(|_| {}));
    }

    /// Puts what the peer offered on the clipboard, soon; returns at once.
    pub fn offer(&self, seq: u32, formats: Formats) {
        note(&format!(
            "clipboard {seq} from the peer: {}",
            describe(&formats)
        ));
        let shared = lock(&self.files).clone();
        if let Some(f) = shared {
            f.cancel_incoming();
        }
        let formats = files::without_files(formats);
        if !formats.is_empty() {
            self.inner.queue(formats);
        }
    }
}

impl Drop for ClipLink {
    fn drop(&mut self) {
        lock(&self.inner.incoming).closed = true;
        self.inner.wake.notify_one();
        if let Some(t) = self.setter.take() {
            let _ = t.join();
        }
        self.disconnect();
        self.detach_files();
    }
}

fn set_loop(inner: &Inner) {
    loop {
        let formats = {
            let mut q = lock(&inner.incoming);
            loop {
                if q.closed {
                    return;
                }
                if let Some(f) = q.latest.take() {
                    break f;
                }
                q = inner.wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        if let Err(e) = lock(&inner.clipboard).set(formats) {
            note(&format!("setting the clipboard: {e}"));
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use clip::{ClipError, MIME_PNG, MIME_TEXT, OnChange};
    use std::sync::mpsc;
    use std::time::Duration;

    /// A clipboard whose changes the test makes and whose sets it reads.
    #[derive(Clone, Default)]
    pub(crate) struct FakeClipboard {
        pub watcher: Arc<Mutex<Option<OnChange>>>,
        pub sets: Arc<Mutex<Vec<Formats>>>,
        /// When set, each `set` reports its start here and waits for a go.
        pub hold: Arc<Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>>,
        pub dropped: Arc<Mutex<bool>>,
    }

    impl FakeClipboard {
        /// Another program changed the clipboard.
        pub fn change(&self, formats: Formats) {
            if let Some(cb) = lock(&self.watcher).as_mut() {
                cb(formats);
            }
        }

        pub fn wait_sets(&self, n: usize) -> Vec<Formats> {
            for _ in 0..500 {
                if lock(&self.sets).len() >= n {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            lock(&self.sets).clone()
        }
    }

    pub(crate) struct Boxed(pub FakeClipboard);

    impl Clipboard for Boxed {
        fn watch(&mut self, on_change: OnChange) {
            *lock(&self.0.watcher) = Some(on_change);
        }

        fn set(&mut self, formats: Formats) -> Result<(), ClipError> {
            if let Some((started, go)) = lock(&self.0.hold).as_ref() {
                started.send(()).unwrap();
                go.recv().unwrap();
            }
            lock(&self.0.sets).push(formats);
            Ok(())
        }
    }

    impl Drop for Boxed {
        fn drop(&mut self) {
            *lock(&self.0.dropped) = true;
        }
    }

    pub(crate) fn text(t: &str) -> Formats {
        vec![(MIME_TEXT.to_owned(), t.as_bytes().to_vec())]
    }

    fn collector() -> (
        Arc<Mutex<Vec<Msg>>>,
        impl FnMut(Msg) -> bool + Send + 'static,
    ) {
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        (got, move |m| {
            lock(&g).push(m);
            true
        })
    }

    #[test]
    fn local_changes_go_to_the_connected_peer_only() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        fake.change(text("before"));

        let (first, send) = collector();
        link.connect(send);
        fake.change(text("a"));
        let room = proto::MAX_FRAME_LEN - clip::offer_len(&text(""));
        fake.change(vec![(MIME_TEXT.to_owned(), vec![b'x'; room + 1])]);
        fake.change(vec![(MIME_PNG.to_owned(), vec![1, 2, 3])]);
        link.disconnect();
        fake.change(text("between"));

        let (second, send) = collector();
        link.connect(send);
        fake.change(text("c"));

        assert_eq!(
            *lock(&first),
            vec![
                Msg::ClipOffer {
                    seq: 0,
                    formats: text("a")
                },
                Msg::ClipOffer {
                    seq: 1,
                    formats: vec![(MIME_PNG.to_owned(), vec![1, 2, 3])]
                },
            ]
        );
        assert_eq!(
            *lock(&second),
            vec![Msg::ClipOffer {
                seq: 2,
                formats: text("c")
            }]
        );
    }

    #[test]
    fn a_change_with_no_bytes_is_not_sent_and_empty_formats_are_left_out() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let (got, send) = collector();
        link.connect(send);
        fake.change(text(""));
        let mut both = text("");
        both.push((MIME_PNG.to_owned(), vec![1, 2, 3]));
        fake.change(both);

        assert_eq!(
            *lock(&got),
            vec![Msg::ClipOffer {
                seq: 0,
                formats: vec![(MIME_PNG.to_owned(), vec![1, 2, 3])]
            }]
        );
    }

    #[test]
    fn offers_waiting_for_a_slow_clipboard_collapse_to_the_newest() {
        let fake = FakeClipboard::default();
        let (started_tx, started) = mpsc::channel();
        let (go, go_rx) = mpsc::channel();
        *lock(&fake.hold) = Some((started_tx, go_rx));
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();

        link.offer(1, text("A"));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        link.offer(2, text("B"));
        link.offer(3, text("C"));
        go.send(()).unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        go.send(()).unwrap();
        assert_eq!(fake.wait_sets(2), vec![text("A"), text("C")]);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(lock(&fake.sets).len(), 2);
    }

    #[test]
    fn dropping_ends_the_setter_and_releases_the_clipboard_and_peer() {
        let fake = FakeClipboard::default();
        let link = ClipLink::start(Box::new(Boxed(fake.clone()))).unwrap();
        let (got, send) = collector();
        link.connect(send);
        link.offer(1, text("A"));
        assert_eq!(fake.wait_sets(1), vec![text("A")]);
        // The peer's sender is the only other owner of `got`.
        assert_eq!(Arc::strong_count(&got), 2);
        drop(link);
        assert!(*lock(&fake.dropped));
        assert_eq!(Arc::strong_count(&got), 1);
    }

    #[test]
    fn describe_lists_types_and_sizes() {
        let mut f = text("hello");
        f.push((MIME_PNG.to_owned(), vec![0; 300]));
        assert_eq!(
            describe(&f),
            "text/plain;charset=utf-8 5 B, image/png 300 B"
        );
        assert_eq!(describe(&[]), "");
    }
}
