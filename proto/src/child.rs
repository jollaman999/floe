//! Starting other programs, never while a FUSE mount is being made.
//!
//! The mount helper hands the new mount's `/dev/fuse` descriptor over a
//! socket, and fuser 0.22 takes it without close-on-exec, which it sets
//! only once the helper has ended. A program started from another thread
//! in between inherits the descriptor and holds the FUSE connection open
//! for as long as it runs. So a mount is made under [`mounting`], and every
//! program this one starts is started through [`spawn`], which waits for
//! that: programs still start alongside each other, only not alongside a
//! mount.

use std::io;
use std::process::{Child, Command};
use std::sync::{RwLock, RwLockWriteGuard};

static STARTING: RwLock<()> = RwLock::new(());

/// Held while a mount is made: no program starts through [`spawn`] until
/// it is dropped.
pub fn mounting() -> RwLockWriteGuard<'static, ()> {
    STARTING.write().unwrap_or_else(|e| e.into_inner())
}

/// Starts `cmd` as [`Command::spawn`] does, once no mount is being made.
/// For what `Command::output` or `Command::status` would do, set the
/// streams and wait for the child: the wait is not held up by a mount.
pub fn spawn(cmd: &mut Command) -> io::Result<Child> {
    let _starting = STARTING.read().unwrap_or_else(|e| e.into_inner());
    cmd.spawn()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn a_program_starts_only_once_the_mount_is_made() {
        let mount = mounting();
        let (tx, rx) = mpsc::channel();
        let starter = thread::spawn(move || {
            let status = spawn(&mut Command::new("true")).and_then(|mut c| c.wait());
            tx.send(status.map(|s| s.success()).unwrap_or(false))
                .unwrap();
        });
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(300)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        drop(mount);
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)), Ok(true));
        starter.join().unwrap();

        // Two at once, without a mount, do not wait for each other.
        let first = STARTING.read().unwrap();
        assert!(
            spawn(&mut Command::new("true"))
                .unwrap()
                .wait()
                .unwrap()
                .success()
        );
        drop(first);
    }
}
