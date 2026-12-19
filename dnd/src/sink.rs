//! The side a file drag ends on: files dragged from another screen onto
//! this one.
//!
//! A [`DragSink`] (one per OS) starts a drag of its own here that carries
//! where the files will be ([`paths_in`]), before they are in.

use std::path::{Path, PathBuf};

/// Starts and ends the native drag on this system.
///
/// When `begin` runs, Enter is injected, and so is the button-down of the
/// drag unless [`DragSink::press_after_begin`]; the cursor goes on moving as
/// usual. Calls never overlap; `cancel` only follows a `begin` that went
/// through.
pub trait DragSink: Send {
    /// Starts a drag at the cursor carrying `paths`. They do not exist yet:
    /// they do, complete and checked, by the time the held button-up is
    /// injected. Returns at once (the drag runs on a thread or loop of the
    /// sink's own); an error calls the drag off.
    fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String>;

    /// Ends the drag without a drop. The held button-up, if any, is injected
    /// right after this returns and must not drop.
    fn cancel(&mut self);

    /// The held button-up was just injected: the drop happens.
    fn dropped(&mut self) {}

    /// True when the drag's button-down must land on a window of the
    /// sink's own: the core calls `begin` first (it returns once that
    /// window is under the cursor) and injects the button-down after it.
    /// False: the button-down is injected first, then `begin` runs.
    fn press_after_begin(&self) -> bool {
        false
    }
}

/// The paths `names` (top-level names from `DragFiles`) are received at
/// under `dir`; an error when one could leave `dir`.
pub fn paths_in(dir: &Path, names: &[String]) -> Result<Vec<PathBuf>, String> {
    if names.is_empty() {
        return Err("no files".into());
    }
    names
        .iter()
        .map(|n| {
            clip::files::check_name(n)?;
            if n.contains('/') {
                return Err(format!("{n:?} is not a top-level name"));
            }
            Ok(dir.join(n))
        })
        .collect()
}
