//! The copy of files for the clipboard that went last, to send it again
//! once the peer is back when the connection was lost under it: the peer has
//! nothing of it then, and the user would have to copy the files again to
//! know. From the start, as what came of it there is gone.
//!
//! Not once anything newer was copied on either side, nor for ever.

use super::*;

/// How long after the connection was lost a copy still goes again.
pub const KEPT: Duration = Duration::from_secs(600);
/// How often one copy goes again: one that costs the connection each time is
/// not to do so for ever.
const TRIES: u32 = 3;
/// How long after a channel is there the copy goes again: the threads of the
/// one before are over, and what the peer copied meanwhile came, which is
/// newer.
pub(super) const SETTLES: Duration = Duration::from_secs(1);
/// A copy all written this long before the channel went may not have got
/// there: a peer that went silent is given up on after 3 to 4 seconds. Only
/// one of up to [`UNHEARD_MAX`] bytes, as one that did get there goes twice.
const UNHEARD: Duration = Duration::from_secs(6);
const UNHEARD_MAX: u64 = 64 << 20;

/// The copy for the clipboard that went last.
#[derive(Debug, Clone)]
pub struct Last {
    pub(super) id: u64,
    pub(super) paths: Vec<PathBuf>,
    pub(super) tries: u32,
    fate: Fate,
}

#[derive(Debug, Clone, Copy)]
enum Fate {
    /// Queued or being sent.
    Going,
    /// All of its bytes were written.
    Written(Instant, u64),
    /// The channel went before it was over.
    Cut(Instant),
}

impl Last {
    pub(super) fn new(id: u64, paths: Vec<PathBuf>, tries: u32) -> Last {
        Last {
            id,
            paths,
            tries,
            fate: Fate::Going,
        }
    }

    pub(super) fn written(&mut self, bytes: u64) {
        self.fate = Fate::Written(Instant::now(), bytes);
    }

    /// It ended as its channel did.
    pub(super) fn cut(&mut self) {
        if !matches!(self.fate, Fate::Cut(_)) {
            self.fate = Fate::Cut(Instant::now());
        }
    }

    /// The channel it went over is gone.
    pub(super) fn channel_gone(&mut self) {
        if let Fate::Written(at, bytes) = self.fate
            && at.elapsed() < UNHEARD
            && bytes <= UNHEARD_MAX
        {
            self.cut();
        }
    }

    /// Whether it is to go again.
    pub(super) fn due(&self) -> bool {
        matches!(self.fate, Fate::Cut(at) if at.elapsed() < KEPT) && self.tries < TRIES
    }
}

impl Files {
    /// The peer is `who` from now on: what did not get to another one does
    /// not go to it.
    pub fn peer_is(&self, who: proto::Fingerprint) {
        if lock(&self.shared.who)
            .replace(who)
            .is_some_and(|w| w != who)
        {
            self.changed_here();
        }
    }

    /// Something was copied here that does not go to the peer: the copy
    /// before it does not go again.
    pub fn changed_here(&self) {
        lock(&self.shared.out).last = None;
    }

    /// The copy for the clipboard that would not get to the peer if it went
    /// now, for [`Files::take_up`].
    pub fn unsent(&self) -> Option<Last> {
        let mut last = lock(&self.shared.out).last.clone()?;
        match last.fate {
            Fate::Going => last.cut(),
            _ => last.channel_gone(),
        }
        last.due().then_some(last)
    }

    /// Whether a copy of the peer's for the clipboard is coming in, or was
    /// as the connection was lost; `None` when it offered none.
    pub fn clip_coming(&self) -> Option<bool> {
        lock(&self.shared.incoming).clip.map(|(_, coming)| coming)
    }

    /// Takes over `last`, which did not get to the same peer through another
    /// [`Files`].
    pub fn take_up(&self, last: Last) {
        lock(&self.shared.out).last.get_or_insert(last);
    }

    /// Sends the copy the connection was lost under again, [`SETTLES`] from
    /// now, if there is one by then and a channel for it.
    pub fn send_again_soon(self: &Arc<Self>) {
        if lock(&self.shared.out).last.is_none() {
            return;
        }
        let me = Arc::downgrade(self);
        let spawned = thread::Builder::new()
            .name("files-resend".into())
            .spawn(move || {
                thread::sleep(SETTLES);
                if let Some(f) = me.upgrade() {
                    f.send_again();
                }
            });
        if let Err(e) = spawned {
            note(&format!("the copy cut off does not go again: {e}"));
        }
    }

    /// The id it goes as, when a copy goes again.
    pub(super) fn send_again(&self) -> Option<u64> {
        if !self.attached() {
            return None;
        }
        let last = lock(&self.shared.out).last.clone().filter(Last::due)?;
        let id = new_id();
        let sent = self.queue(id, last.paths, false, None, Some((last.id, last.tries + 1)));
        if sent {
            note(&format!(
                "copy {:016x} was cut off with the connection: sending it again as copy {id:016x}",
                last.id
            ));
        }
        sent.then_some(id)
    }
}
