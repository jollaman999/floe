//! What a backend reports: drops echoes, stale reads and offers too large to send.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use crate::convert::{normalize_html, normalize_text};
use crate::{Formats, MIME_HTML, MIME_PNG, MIME_TEXT, OnChange, bitmap, canonical_mime};

/// Bytes `proto::Msg::ClipOffer` takes for `formats`: tag, seq, count, then
/// per format a length-prefixed MIME type and a length-prefixed body.
pub fn offer_len(formats: &[(String, Vec<u8>)]) -> usize {
    formats
        .iter()
        .fold(1 + 4 + 4, |n, (m, d)| n + 4 + m.len() + 4 + d.len())
}

fn find<'a>(formats: &'a [(String, Vec<u8>)], want: &str) -> Option<&'a [u8]> {
    formats
        .iter()
        .find(|(m, _)| canonical_mime(m) == Some(want))
        .map(|(_, d)| d.as_slice())
}

/// A digest of what the clipboard holds, the same however the desktop stored
/// it: of the file list if any, else of the text (line ends and trailing NULs
/// ignored), else of the image pixels, else of the HTML. `None` without any
/// of these.
pub fn fingerprint(formats: &[(String, Vec<u8>)]) -> Option<u64> {
    if let Some(paths) = crate::files::files_of(formats) {
        return Some(files_fingerprint(&paths));
    }
    let mut h = DefaultHasher::new();
    if let Some(t) = find(formats, MIME_TEXT) {
        (0u8, normalize_text(t)).hash(&mut h);
    } else if let Some(p) = find(formats, MIME_PNG) {
        match bitmap::png_pixels(p) {
            Ok(pixels) => (1u8, pixels).hash(&mut h),
            Err(_) => (2u8, p).hash(&mut h),
        }
    } else if let Some(html) = find(formats, MIME_HTML) {
        (3u8, normalize_html(html)).hash(&mut h);
    } else {
        return None;
    }
    Some(h.finish())
}

/// The [`fingerprint`] of a file list of `paths`.
pub(crate) fn files_fingerprint(paths: &[PathBuf]) -> u64 {
    let mut h = DefaultHasher::new();
    (4u8, paths).hash(&mut h);
    h.finish()
}

/// A copy of `paths` did not get to the peer (refused, stopped, called off,
/// or no file channel): no [`Gate`] of the process takes them for what both
/// sides hold any more, so copying them again sends them.
pub fn files_not_shared(paths: &[PathBuf]) {
    forget(files_fingerprint(paths));
}

/// What [`Gate::deliver`] did with a change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// The other side holds this already (it sent it, or it was sent last).
    Echo,
    /// The clipboard was set, or read again, after this read began.
    Stale,
    /// Larger than one message may be.
    TooLarge,
    /// None of the formats.
    Empty,
    /// Nobody watches yet.
    NoWatcher,
}

#[derive(Default)]
struct State {
    /// Fingerprint of what both sides are taken to hold.
    shared: Option<u64>,
    /// Bumped by every set and every read begun; a read delivers only while it
    /// is the latest.
    generation: u64,
}

/// Shared by a backend's threads and the caller of `set`.
pub struct Gate {
    state: Arc<Mutex<State>>,
    on_change: Mutex<Option<OnChange>>,
}

/// The state of every [`Gate`] of the process, for [`forget`]: the copy
/// code that learns a copy did not get through does not know the backend.
static ALL: Mutex<Vec<Weak<Mutex<State>>>> = Mutex::new(Vec::new());

/// No [`Gate`] of the process takes `fp` for what both sides hold any more.
pub(crate) fn forget(fp: u64) {
    let all: Vec<Arc<Mutex<State>>> = lock(&ALL).iter().filter_map(Weak::upgrade).collect();
    for s in all {
        let mut s = lock(&s);
        if s.shared == Some(fp) {
            s.shared = None;
        }
    }
}

impl Default for Gate {
    fn default() -> Self {
        let state = Arc::new(Mutex::new(State::default()));
        let mut all = lock(&ALL);
        all.retain(|w| w.strong_count() > 0);
        all.push(Arc::downgrade(&state));
        drop(all);
        Gate {
            state,
            on_change: Mutex::new(None),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn watch(&self, on_change: OnChange) {
        *lock(&self.on_change) = Some(on_change);
    }

    /// Records that `formats` from the peer are being put on the clipboard.
    pub fn peer_set(&self, formats: &[(String, Vec<u8>)]) {
        let fp = fingerprint(formats);
        let mut s = lock(&self.state);
        s.generation += 1;
        if fp.is_some() {
            s.shared = fp;
        }
    }

    /// Called before reading the clipboard after a change; pass the result to
    /// [`Gate::deliver`].
    pub fn begin_read(&self) -> u64 {
        let mut s = lock(&self.state);
        s.generation += 1;
        s.generation
    }

    /// Reports `formats`, read since [`Gate::begin_read`] returned
    /// `generation`, unless it is an echo, stale, empty or too large.
    pub fn deliver(&self, generation: u64, formats: Formats) -> Delivery {
        let max = proto::MAX_FRAME_LEN;
        let len = offer_len(&formats);
        if len > max {
            eprintln!("clip: clipboard change of {len} bytes exceeds {max}; not sent");
            return Delivery::TooLarge;
        }
        let Some(fp) = fingerprint(&formats) else {
            return Delivery::Empty;
        };
        // Held across the call, so two reads cannot report out of order.
        let mut on_change = lock(&self.on_change);
        let Some(cb) = on_change.as_mut() else {
            return Delivery::NoWatcher;
        };
        {
            let mut s = lock(&self.state);
            if s.generation != generation {
                return Delivery::Stale;
            }
            if s.shared == Some(fp) {
                return Delivery::Echo;
            }
            s.shared = Some(fp);
        }
        cb(formats);
        Delivery::Sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn text(t: &str) -> Formats {
        vec![(MIME_TEXT.to_owned(), t.as_bytes().to_vec())]
    }

    fn counting(gate: &Gate) -> Arc<Mutex<Vec<Formats>>> {
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        gate.watch(Box::new(move |f| g.lock().unwrap().push(f)));
        got
    }

    #[test]
    fn what_the_peer_set_is_not_sent_back() {
        let gate = Gate::new();
        let got = counting(&gate);
        gate.peer_set(&text("from peer\n"));
        // A clipboard manager takes a copy, stored with CRLF and a NUL.
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("from peer\r\n\0")), Delivery::Echo);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("from here")), Delivery::Sent);
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    #[test]
    fn the_same_change_is_sent_once_and_again_after_another() {
        let gate = Gate::new();
        let got = counting(&gate);
        gate.peer_set(&text("A"));
        for (t, want) in [
            ("A", Delivery::Echo),
            ("B", Delivery::Sent),
            ("B", Delivery::Echo),
            ("A", Delivery::Sent),
        ] {
            let g = gate.begin_read();
            assert_eq!(gate.deliver(g, text(t)), want, "{t}");
        }
        let sent: Vec<Formats> = got.lock().unwrap().clone();
        assert_eq!(sent, vec![text("B"), text("A")]);
    }

    #[test]
    fn a_read_overtaken_by_a_set_or_a_newer_read_is_dropped() {
        let gate = Gate::new();
        let got = counting(&gate);
        let old = gate.begin_read();
        gate.peer_set(&text("peer"));
        assert_eq!(gate.deliver(old, text("old local")), Delivery::Stale);
        let first = gate.begin_read();
        let second = gate.begin_read();
        assert_eq!(gate.deliver(first, text("x")), Delivery::Stale);
        assert_eq!(gate.deliver(second, text("y")), Delivery::Sent);
        assert_eq!(*got.lock().unwrap(), vec![text("y")]);
    }

    #[test]
    fn nothing_is_sent_or_remembered_without_a_watcher_or_formats() {
        let gate = Gate::new();
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("early")), Delivery::NoWatcher);
        let got = counting(&gate);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, text("early")), Delivery::Sent);
        let g = gate.begin_read();
        assert_eq!(
            gate.deliver(g, vec![("x/y".into(), vec![1])]),
            Delivery::Empty
        );
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    #[test]
    fn an_offer_over_the_frame_limit_is_not_sent() {
        let gate = Gate::new();
        let got = counting(&gate);
        let room = proto::MAX_FRAME_LEN - offer_len(&text(""));
        let fits = vec![(MIME_TEXT.to_owned(), vec![b'a'; room])];
        assert_eq!(offer_len(&fits), proto::MAX_FRAME_LEN);
        let over = vec![(MIME_TEXT.to_owned(), vec![b'b'; room + 1])];
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, over), Delivery::TooLarge);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, fits), Delivery::Sent);
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    #[test]
    fn offer_len_matches_the_encoded_message() {
        let formats = vec![
            (MIME_TEXT.to_owned(), b"hello".to_vec()),
            (MIME_PNG.to_owned(), vec![7; 300]),
        ];
        let msg = proto::Msg::ClipOffer {
            seq: 3,
            formats: formats.clone(),
        };
        assert_eq!(offer_len(&formats), msg.encode().unwrap().len());
    }

    #[test]
    fn fingerprints_follow_content_not_encoding() {
        let png = bitmap::tests::sample_png(4, 4, 255);
        let via_dib = bitmap::dib_to_png(&bitmap::png_to_dib(&png, 1 << 20).unwrap()).unwrap();
        assert_ne!(png, via_dib);
        let img = |p: &[u8]| vec![(MIME_PNG.to_owned(), p.to_vec())];
        assert_eq!(fingerprint(&img(&png)), fingerprint(&img(&via_dib)));
        let other = bitmap::tests::sample_png(4, 5, 255);
        assert_ne!(fingerprint(&img(&png)), fingerprint(&img(&other)));

        // Text decides when present; HTML only without text or image.
        let mut both = text("t");
        both.push((MIME_HTML.to_owned(), b"<b>t</b>".to_vec()));
        assert_eq!(fingerprint(&both), fingerprint(&text("t")));
        let html = |h: &str| vec![(MIME_HTML.to_owned(), h.as_bytes().to_vec())];
        assert_eq!(
            fingerprint(&html("<b>t</b>\r\n")),
            fingerprint(&html("<b>t</b>\n"))
        );
        assert_ne!(
            fingerprint(&html("<b>t</b>")),
            fingerprint(&text("<b>t</b>"))
        );
        assert_eq!(fingerprint(&[]), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_file_list_decides_the_fingerprint_and_echoes_are_dropped() {
        use crate::files::MIME_FILES;
        let files = |l: &str| vec![(MIME_FILES.to_owned(), l.as_bytes().to_vec())];
        let fp = fingerprint(&files("file:///tmp/a\r\nfile:///tmp/b\r\n"));
        assert!(fp.is_some());
        assert_eq!(fp, fingerprint(&files("file:///tmp/a\nfile:///tmp/b")));
        assert_ne!(fp, fingerprint(&files("file:///tmp/a")));
        let mut with_text = files("file:///tmp/a\nfile:///tmp/b");
        with_text.push((MIME_TEXT.to_owned(), b"/tmp/a".to_vec()));
        assert_eq!(fingerprint(&with_text), fp);
        assert_eq!(fingerprint(&files("https://e.com/")), None);

        let gate = Gate::new();
        let got = counting(&gate);
        gate.peer_set(&files("file:///tmp/a\r\n"));
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, files("file:///tmp/a\n")), Delivery::Echo);
        let g = gate.begin_read();
        assert_eq!(gate.deliver(g, files("file:///tmp/c\n")), Delivery::Sent);
        assert_eq!(got.lock().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn files_that_did_not_get_through_are_sent_again() {
        use crate::files::MIME_FILES;
        use std::path::PathBuf;
        // Paths no other test copies: every gate of the process hears it.
        let files = |l: &str| vec![(MIME_FILES.to_owned(), l.as_bytes().to_vec())];
        let (a, b) = (
            "file:///gate-test/not-shared-a\n",
            "file:///gate-test/not-shared-b\n",
        );
        let (one, two) = (Gate::new(), Gate::new());
        let (got_one, got_two) = (counting(&one), counting(&two));
        let copy = |gate: &Gate, l: &str| {
            let g = gate.begin_read();
            gate.deliver(g, files(l))
        };
        assert_eq!(copy(&one, a), Delivery::Sent);
        assert_eq!(copy(&one, a), Delivery::Echo);
        assert_eq!(copy(&two, b), Delivery::Sent);
        files_not_shared(&[PathBuf::from("/gate-test/not-shared-a")]);
        assert_eq!(copy(&one, a), Delivery::Sent);
        assert_eq!(copy(&one, a), Delivery::Echo);
        assert_eq!(copy(&two, b), Delivery::Echo, "other files stay shared");
        // Only what both sides hold is forgotten, not text set since.
        one.peer_set(&text("t"));
        files_not_shared(&[PathBuf::from("/gate-test/not-shared-a")]);
        let g = one.begin_read();
        assert_eq!(one.deliver(g, text("t")), Delivery::Echo);
        assert_eq!(got_one.lock().unwrap().len(), 2);
        assert_eq!(got_two.lock().unwrap().len(), 1);
    }
}
