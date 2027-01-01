//! Ends the drag of files that crossed to a client on the server's desktop
//! (KDE Plasma, GNOME), with one Escape key press.
//!
//! The button-up of a drag that crossed to a client goes to the client: the
//! input capture swallows it, so KWin's drag lives on when the cursor comes
//! back. KWin then gives the drop target no button event at all (the first
//! click after coming back does nothing), and the program the drag came from
//! never hears that it ended, so its later drags cross without files. GNOME
//! ends its drag with the button-up of that click, which does nothing else. An
//! Escape press makes both call the drag off at once: the program gets
//! `cancelled`.
//!
//! The key goes through the RemoteDesktop portal session of
//! `remote_desktop` (`NotifyKeyboardKeycode`), which the server opens next
//! to the input capture's. Refused or unavailable: drags go on as before.
//!
//! The press is asked for only as the drop target is told of a drag while it
//! sweeps (after `end_drag`): that comes only while a compositor drag is alive
//! and the pointer is on the server (KWin's input capture holds it back while
//! the cursor is on a client; on GNOME the drop target does), so the key is not
//! sent with no drag to end. Once per sweep.

use std::time::Instant;

use dnd::source_wayland::StaleEscape;

use crate::remote_desktop;

/// Whether a drop target ends stale drags with Escape, and for which sweep
/// it last did.
#[derive(Default)]
pub(crate) struct DragEscape {
    on: bool,
    sent_for: Option<Instant>,
}

impl DragEscape {
    /// Escape on: the portal session is opened the first time in this
    /// process, which may show the desktop's dialog.
    pub(crate) fn start() -> DragEscape {
        remote_desktop::open();
        DragEscape {
            on: true,
            sent_for: None,
        }
    }
}

impl StaleEscape for DragEscape {
    fn drag_seen(&mut self, sweeping: Option<Instant>) {
        if !press_now(self.on, sweeping, self.sent_for) {
            return;
        }
        self.sent_for = sweeping;
        remote_desktop::escape(Instant::now());
    }
}

/// Whether a drag seen now is a stale one to end with Escape: on, sweeping,
/// and not yet sent for this sweep.
fn press_now(on: bool, sweeping: Option<Instant>, sent_for: Option<Instant>) -> bool {
    on && sweeping.is_some() && sweeping != sent_for
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn escape_is_pressed_once_per_sweep_and_only_while_sweeping() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        // No sweep: no drag that crossed is left, whatever is over the strip.
        assert!(!press_now(true, None, None));
        assert!(!press_now(true, None, Some(t0)));
        // The first drag event of a sweep, then not again in it.
        assert!(press_now(true, Some(t0), None));
        assert!(!press_now(true, Some(t0), Some(t0)));
        // The next sweep presses again.
        assert!(press_now(true, Some(t1), Some(t0)));
        // Off (GNOME, the toplevel drop target): never.
        assert!(!press_now(false, Some(t0), None));
        assert!(!press_now(false, Some(t1), Some(t0)));
    }

    #[test]
    fn drag_seen_remembers_the_sweep_it_pressed_for() {
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let mut e = DragEscape {
            on: true,
            sent_for: None,
        };
        e.drag_seen(None);
        assert_eq!(e.sent_for, None);
        e.drag_seen(Some(t0));
        assert_eq!(e.sent_for, Some(t0));
        e.drag_seen(None);
        assert_eq!(e.sent_for, Some(t0));
        e.drag_seen(Some(t1));
        assert_eq!(e.sent_for, Some(t1));

        let mut off = DragEscape::default();
        off.drag_seen(Some(t0));
        assert_eq!(off.sent_for, None);
    }
}
