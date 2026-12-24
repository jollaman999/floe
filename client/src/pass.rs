//! One pass of an injector thread that also looks at the system now and
//! then: what came goes in first, and the looks come after it.

use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use crate::inject::{Cmd, CmdReceiver};

/// Waits up to `wait` for input, hands all that came to `apply` (which marks
/// it applied, see [`CmdReceiver::applied`]), and only then calls `look`,
/// for the looks that can take a while (the monitors, say): a key or click
/// that came as one is due does not wait for it. `look` is called on every
/// pass, input or not, so input that never pauses does not put it off.
/// False once every command sender is gone and what they sent is applied.
pub(crate) fn pass(
    rx: &CmdReceiver,
    batch: &mut Vec<Cmd>,
    wait: Duration,
    apply: impl FnOnce(&mut Vec<Cmd>),
    look: impl FnOnce(),
) -> bool {
    match rx.recv_timeout(wait) {
        Ok(c) => {
            batch.push(c);
            batch.extend(rx.try_iter());
            apply(batch);
            batch.clear();
        }
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => return false,
    }
    look();
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inject::cmd_channel;
    use std::cell::RefCell;

    #[derive(Debug, PartialEq)]
    enum Did {
        Applied(Vec<Cmd>),
        Looked,
    }

    #[test]
    fn what_came_goes_in_before_the_looks_and_the_looks_come_on_every_pass() {
        let key = |code| Cmd::Key { code, down: true };
        let (tx, rx) = cmd_channel();
        let did = RefCell::new(Vec::new());
        let mut batch = Vec::new();
        let mut run = |wait| {
            pass(
                &rx,
                &mut batch,
                wait,
                |b| {
                    rx.applied(b.len());
                    did.borrow_mut().push(Did::Applied(b.clone()));
                },
                || did.borrow_mut().push(Did::Looked),
            )
        };
        let wait = Duration::from_secs(5);

        tx.send(key(30)).unwrap();
        tx.send(key(31)).unwrap();
        assert!(run(wait));
        // Input on every pass: a look on every pass all the same.
        tx.send(key(32)).unwrap();
        assert!(run(wait));
        // None: the look alone.
        assert!(run(Duration::ZERO));
        // What was sent before the senders went still goes in.
        tx.send(Cmd::Disconnected).unwrap();
        drop(tx);
        assert!(run(wait));
        assert!(!run(wait));
        assert_eq!(
            did.into_inner(),
            [
                Did::Applied(vec![key(30), key(31)]),
                Did::Looked,
                Did::Applied(vec![key(32)]),
                Did::Looked,
                Did::Looked,
                Did::Applied(vec![Cmd::Disconnected]),
                Did::Looked,
            ]
        );
    }
}
