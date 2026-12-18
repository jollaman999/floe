//! Dragging files from the server onto a client screen.
//!
//! A [`DragSource`] (one per OS) puts a drop target along the server borders
//! that lead to clients and reports the files of a drag that reaches one.
//! While it does, [`DragState`] has their paths and the engine lets the
//! cursor cross with the mouse button held (a held button blocks crossing
//! otherwise, so moving a window or selecting text stays on the server). On
//! crossing, the engine starts sending the files over the file channel and
//! tells the client with `Msg::DragFiles`; the client starts a drag of its
//! own and holds the drop until the files are in. The local drag lives on
//! (the local system never sees the release) until the source ends it at
//! [`DragSource::end_drag`].

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use proto::Msg;

use crate::Side;

/// Called by a source with the files of a drag; see [`DragSource::start`].
/// Also tells the source where the cursor is ([`OnFiles::away`]), for
/// drags it loses sight of on the way out.
pub(crate) struct OnFiles {
    report: Box<dyn Fn(Vec<PathBuf>) + Send + Sync>,
    state: Arc<DragState>,
}

impl Deref for OnFiles {
    type Target = dyn Fn(Vec<PathBuf>) + Send + Sync;

    fn deref(&self) -> &Self::Target {
        &*self.report
    }
}

impl OnFiles {
    /// Whether the cursor is on a client now.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn away(&self) -> bool {
        self.state.away.load(Ordering::Acquire)
    }

    /// How many times the cursor went over to a client, with a drag or
    /// without: a source sees a change even when the cursor is back by the
    /// time it looks.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn crossings(&self) -> u64 {
        self.state.crossings.load(Ordering::Acquire)
    }
}

/// Starts sending `paths` to the client; returns the transfer id, `None`
/// when they cannot be sent (no file channel).
pub(crate) type Starter = Box<dyn Fn(Vec<PathBuf>) -> Option<u64> + Send + Sync>;

/// A server border that leads to a client: where a source puts its drop
/// target. Same meaning as `layout::Root`: `side` of the server desktop, on
/// monitor number `server_monitor` of the OS monitor list when `Some`, else
/// the outer border of the whole desktop on that side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Edge {
    pub side: Side,
    pub server_monitor: Option<usize>,
}

/// Learns which files the user drags toward a client screen.
///
/// The hub calls [`open_source`] and then `start` when the input capture
/// starts, `crossed` when a drag went over to a client, `end_drag` when that
/// drag is over there, and `stop` when the capture stops; all on the hub
/// thread, so they must return quickly.
pub(crate) trait DragSource: Send {
    /// Watches `edges` for a drag of files from another program. While a
    /// file drag is over an edge, calls `on_files(paths)` with its local
    /// paths (absolute, non-empty). When that drag leaves the edge again, is
    /// dropped or called off locally, calls `on_files(vec![])`. `on_files`
    /// may be called from any thread; the last call counts. It also tells
    /// when the cursor goes over to a client and comes back. An error
    /// leaves file drag off.
    fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String>;

    /// The cursor crossed to a client with the drag last reported. The
    /// local button-up that follows goes to the client, not to the local
    /// system, so the local drag stays alive until [`DragSource::end_drag`].
    fn crossed(&mut self) {}

    /// The drag that crossed is over on the client side: its button went
    /// up there (the drop), it was called off there or here, or the cursor
    /// came back. The source ends the local drag by declining it on its own
    /// drop target, never letting it fall onto another window. Called once
    /// per crossed drag.
    fn end_drag(&mut self);

    /// Stops watching and removes what `start` made.
    fn stop(&mut self);
}

/// File drag off.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct NoSource;

impl DragSource for NoSource {
    fn start(&mut self, _edges: Vec<Edge>, _on_files: OnFiles) -> Result<(), String> {
        Err("dragging files to a client is not supported on this system yet".into())
    }

    fn end_drag(&mut self) {}

    fn stop(&mut self) {}
}

/// The drag source of this system.
pub(crate) fn open_source() -> Box<dyn DragSource> {
    #[cfg(windows)]
    {
        Box::new(crate::drag_win::WinSource::new())
    }
    #[cfg(target_os = "linux")]
    {
        if crate::x11::x11_session() {
            Box::new(crate::drag_x11::X11Source::new())
        } else if crate::wlr::running() {
            // Its capture edges are layer-shell strips of their own, which
            // a drop target strip on top would cover.
            Box::new(NoSource)
        } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            Box::new(crate::drag_wayland::WaylandSource::new())
        } else {
            Box::new(NoSource)
        }
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(crate::drag_mac::MacDragSource::new())
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Box::new(NoSource)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Inner {
    /// The files of the drag over an edge now.
    paths: Option<Vec<PathBuf>>,
    /// The transfer of the drag that crossed last, until it ends.
    crossed: Option<u64>,
    /// The drag that crossed last while the local system's drag of it
    /// lives on (until [`DragState::end_local`]).
    local: Option<u64>,
}

/// Told the transfer id of a crossed drag that is over on the client side.
pub(crate) type Ender = Box<dyn Fn(u64) + Send + Sync>;

/// What the source reported, shared by the source, the engine and the hub.
#[derive(Default)]
pub(crate) struct DragState {
    /// `inner.paths` is `Some`: lets the engine look without the lock.
    over: AtomicBool,
    /// The cursor is on a client.
    away: AtomicBool,
    /// How many times the cursor went over to a client.
    crossings: AtomicU64,
    inner: Mutex<Inner>,
    starter: Mutex<Option<Starter>>,
    ender: Mutex<Option<Ender>>,
}

/// The top-level names the client sees for `paths`, as the file copy names
/// them: each item's file name, a later one with the name of an earlier one
/// (case aside) left out.
pub(crate) fn names_of(paths: &[PathBuf]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for name in paths
        .iter()
        .filter_map(|p| Path::file_name(p))
        .map(|n| n.to_string_lossy().into_owned())
    {
        let key = name.to_ascii_lowercase();
        if !seen.contains(&key) {
            seen.push(key);
            out.push(name);
        }
    }
    out
}

impl DragState {
    pub fn new() -> Arc<DragState> {
        Arc::new(DragState::default())
    }

    /// What a source reports: the files of a drag over an edge, or none.
    pub fn set_files(&self, paths: Vec<PathBuf>) {
        let mut inner = lock(&self.inner);
        let over = !paths.is_empty();
        inner.paths = over.then_some(paths);
        self.over.store(over, Ordering::Release);
    }

    /// The callback for [`DragSource::start`].
    pub fn on_files(self: &Arc<Self>) -> OnFiles {
        let me = self.clone();
        OnFiles {
            report: Box::new(move |paths| me.set_files(paths)),
            state: self.clone(),
        }
    }

    /// The engine moved the cursor onto a client (`true`) or back.
    pub fn set_away(&self, away: bool) {
        if !self.away.swap(away, Ordering::AcqRel) && away {
            self.crossings.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Whether a file drag is over an edge; no lock.
    pub fn file_drag(&self) -> bool {
        self.over.load(Ordering::Acquire)
    }

    /// Sends the files of crossing drags through `starter` from now on.
    pub fn set_starter(&self, starter: Option<Starter>) {
        *lock(&self.starter) = starter;
    }

    /// Tells `ender` from now on when a crossed drag is over.
    pub fn set_ender(&self, ender: Option<Ender>) {
        *lock(&self.ender) = ender;
    }

    /// The crossed drag whose local drag is not over yet.
    pub fn local(&self) -> Option<u64> {
        lock(&self.inner).local
    }

    /// The crossed drag is over on the client side (dropped there, called
    /// off, or the cursor came back): tells the ender once.
    pub fn end_local(&self) {
        let Some(id) = lock(&self.inner).local.take() else {
            return;
        };
        if let Some(e) = lock(&self.ender).as_ref() {
            e(id);
        }
    }

    /// The cursor crosses to a client with the drag over the edge: starts
    /// sending its files and returns the message that tells the client, or
    /// `None` when there is no file drag or the files cannot be sent (then
    /// the cursor does not cross).
    pub fn cross(&self) -> Option<Msg> {
        let paths = lock(&self.inner).paths.clone()?;
        let names = names_of(&paths);
        if names.is_empty() {
            return None;
        }
        let id = {
            let starter = lock(&self.starter);
            (starter.as_ref()?)(paths)?
        };
        let mut inner = lock(&self.inner);
        // The drag is the client's now; a new one has to reach an edge again.
        inner.paths = None;
        inner.crossed = Some(id);
        inner.local = Some(id);
        self.over.store(false, Ordering::Release);
        Some(Msg::DragFiles {
            transfer_id: id,
            names,
        })
    }

    /// The transfer of the drag that crossed last, while it goes on.
    #[cfg(test)]
    pub fn crossed(&self) -> Option<u64> {
        lock(&self.inner).crossed
    }

    /// Transfer `id` ended (sent, failed or called off): true when it was
    /// the crossed drag's, which is then over.
    pub fn end(&self, id: u64) -> bool {
        let mut inner = lock(&self.inner);
        if inner.crossed == Some(id) {
            inner.crossed = None;
            return true;
        }
        false
    }

    /// The local buttons all went up: a drag still over an edge is over.
    pub fn buttons_up(&self) {
        if self.file_drag() {
            self.set_files(Vec::new());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|n| PathBuf::from("/src").join(n))
            .collect()
    }

    #[test]
    fn names_follow_the_file_copy() {
        assert_eq!(
            names_of(&paths(&["a.txt", "Dir", "A.TXT", "b"])),
            ["a.txt", "Dir", "b"]
        );
        assert!(names_of(&[PathBuf::from("/")]).is_empty());
    }

    #[test]
    fn crossing_starts_the_files_once_and_clears_the_drag() {
        let d = DragState::new();
        assert_eq!(d.cross(), None, "no drag");
        d.on_files()(paths(&["x", "y"]));
        assert!(d.file_drag());
        assert_eq!(d.cross(), None, "no file channel");
        assert!(d.file_drag(), "still over the edge");

        let sent = Arc::new(Mutex::new(Vec::new()));
        let next = Arc::new(AtomicU64::new(41));
        {
            let (sent, next) = (sent.clone(), next.clone());
            d.set_starter(Some(Box::new(move |p| {
                lock(&sent).push(p);
                Some(next.fetch_add(1, Ordering::Relaxed))
            })));
        }
        assert_eq!(
            d.cross(),
            Some(Msg::DragFiles {
                transfer_id: 41,
                names: vec!["x".into(), "y".into()]
            })
        );
        assert_eq!(*lock(&sent), [paths(&["x", "y"])]);
        assert!(!d.file_drag());
        assert_eq!(d.cross(), None, "the drag went over once");
        assert_eq!(d.crossed(), Some(41));
        assert!(!d.end(7));
        assert!(d.end(41));
        assert_eq!(d.crossed(), None);
    }

    #[test]
    fn the_end_of_a_crossed_drag_is_told_once() {
        let d = DragState::new();
        let ended = Arc::new(Mutex::new(Vec::new()));
        {
            let ended = ended.clone();
            d.set_ender(Some(Box::new(move |id| lock(&ended).push(id))));
        }
        d.set_starter(Some(Box::new(|_| Some(5))));
        d.end_local();
        assert!(lock(&ended).is_empty(), "nothing crossed");
        d.set_files(paths(&["x"]));
        assert!(d.cross().is_some());
        d.end_local();
        d.end_local();
        assert_eq!(*lock(&ended), [5]);
    }

    #[test]
    fn the_source_hears_where_the_cursor_is() {
        let d = DragState::new();
        let f = d.on_files();
        assert!(!f.away());
        assert_eq!(f.crossings(), 0);
        d.set_away(true);
        d.set_away(true);
        assert!(f.away());
        assert_eq!(f.crossings(), 1, "one crossing");
        d.set_away(false);
        assert!(!f.away());
        d.set_away(true);
        d.set_away(false);
        assert_eq!(f.crossings(), 2, "seen after the cursor came back");
        f(vec![PathBuf::from("/x")]);
        assert!(d.file_drag(), "still reports the files");
    }

    #[test]
    fn a_drag_that_leaves_the_edge_or_ends_is_forgotten() {
        let d = DragState::new();
        d.set_files(paths(&["x"]));
        d.set_files(Vec::new());
        assert!(!d.file_drag());
        d.set_files(paths(&["x"]));
        d.buttons_up();
        assert!(!d.file_drag());
    }
}
