//! The side a file drag starts on: learns which files the user drags toward
//! another screen.

use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use crate::Side;

/// Longest the button-up of a drag that crossed waits for the drag to be
/// declined ([`DragSource::crossing`]).
pub const DECLINE_WAIT: Duration = Duration::from_millis(200);

/// Told that a drag may begin: see [`CursorState::on_stir`]. It returns at
/// once, on any thread.
pub type Stir = Arc<dyn Fn() + Send + Sync>;

/// Where the cursor is, for an [`OnFiles`] to tell its source.
pub trait CursorState: Send + Sync {
    /// Whether the cursor is on a client now.
    fn away(&self) -> bool;

    /// How many times the cursor went over to a client.
    fn crossings(&self) -> u64;

    /// How many times the source was asked to catch up (see
    /// [`DragSource::catches_up`]). Never, by default.
    fn catch_up(&self) -> u64 {
        0
    }

    /// The source handled every event of a drag that reached it before it
    /// saw catch-up `n`.
    fn caught_up(&self, n: u64) {
        let _ = n;
    }

    /// Whether a drag may be on its way to the border the source watches: a
    /// button is held with the cursor near it. Always, by default.
    fn near(&self) -> bool {
        true
    }

    /// Has `stir` called from now on, in place of the one before, whenever
    /// a drag may begin: a button went down here, or on a client, the cursor
    /// came here, where its buttons are then to be looked at until it is
    /// away. False when it is not told of that, as by default.
    fn on_stir(&self, stir: Stir) -> bool {
        let _ = stir;
        false
    }
}

/// Called by a source with the files of a drag; see [`DragSource::start`].
/// Also tells the source where the cursor is ([`OnFiles::away`]), for
/// drags it loses sight of on the way out.
pub struct OnFiles {
    report: Box<dyn Fn(Vec<PathBuf>) + Send + Sync>,
    state: Arc<dyn CursorState>,
}

impl Deref for OnFiles {
    type Target = dyn Fn(Vec<PathBuf>) + Send + Sync;

    fn deref(&self) -> &Self::Target {
        &*self.report
    }
}

impl OnFiles {
    /// Reports files through `report`, and the cursor as `state` says.
    pub fn new(
        report: Box<dyn Fn(Vec<PathBuf>) + Send + Sync>,
        state: Arc<dyn CursorState>,
    ) -> OnFiles {
        OnFiles { report, state }
    }

    /// Whether the cursor is on a client now.
    pub fn away(&self) -> bool {
        self.state.away()
    }

    /// How many times the cursor went over to a client, with a drag or
    /// without: a source sees a change even when the cursor is back by the
    /// time it looks.
    pub fn crossings(&self) -> u64 {
        self.state.crossings()
    }

    /// How many times the source was asked to catch up.
    pub fn catch_up(&self) -> u64 {
        self.state.catch_up()
    }

    /// Every drag event that reached the source before it saw catch-up `n`
    /// was handled (and its files reported).
    pub fn caught_up(&self, n: u64) {
        self.state.caught_up(n);
    }

    /// Whether a drag may be on its way to the border the source watches
    /// (see [`CursorState::near`]).
    pub fn near(&self) -> bool {
        self.state.near()
    }

    /// Has `stir` called whenever a drag may begin (see
    /// [`CursorState::on_stir`]).
    pub fn on_stir(&self, stir: Stir) -> bool {
        self.state.on_stir(stir)
    }
}

/// A server border that leads to a client: where a source puts its drop
/// target. Same meaning as the server's `layout::Root`: `side` of the server
/// desktop, on monitor number `server_monitor` of the OS monitor list when
/// `Some`, else the outer border of the whole desktop on that side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    pub side: Side,
    pub server_monitor: Option<usize>,
}

/// Learns which files the user drags toward a client screen.
///
/// The server's hub opens one and calls `start` when the input capture
/// starts, `crossed` when a drag went over to a client, `end_drag` when that
/// drag is over there, and `stop` when the capture stops; all on the hub
/// thread, so they must return quickly.
pub trait DragSource: Send {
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

    /// As `crossed`, which it calls by default, for a caller that keeps the
    /// button-up back itself: told or hung up on once the drag is declined,
    /// for the button-up to drop nothing. `None`: it need not wait.
    fn crossing(&mut self) -> Option<Receiver<()>> {
        self.crossed();
        None
    }

    /// The drag that crossed is over on the client side: its button went
    /// up there (the drop), it was called off there or here, or the cursor
    /// came back. The source ends the local drag by declining it on its own
    /// drop target, never letting it fall onto another window. Called once
    /// per crossed drag.
    fn end_drag(&mut self);

    /// Stops watching and removes what `start` made.
    fn stop(&mut self);

    /// True when the source may report a drag after the drag is over (it
    /// learns of it from a queue of its own): it then answers each catch-up
    /// ([`OnFiles::catch_up`]) once it handled what came before it. False
    /// when it reports a drag only while the drag runs, as a drop target
    /// the drag calls.
    fn catches_up(&self) -> bool {
        false
    }
}

/// The top-level names the client sees for `paths`, as the file copy names
/// them (see `clip::files::list::names_of`): each item's file name, made fit
/// for a copy, with a number when an earlier one has the same name.
pub fn names_of(paths: &[PathBuf]) -> Vec<String> {
    clip::files::list::names_of(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            ["a.txt", "Dir", "A (2).TXT", "b"]
        );
        // A name with a colon, which only a system other than Windows has
        // (there `c:` starts a path on drive C).
        #[cfg(not(windows))]
        assert_eq!(names_of(&paths(&["c:d"])), ["c_d"]);
        assert!(names_of(&[PathBuf::from("/")]).is_empty());
    }
}
