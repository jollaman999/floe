//! Blocking on a socket while staying wakeable (Linux).
//!
//! A thread that reads a socket (libei, the X server) and also takes
//! commands from other threads blocks in `poll` on the socket and on a
//! [`Wake`]; whoever queues a command for it calls [`Wake::wake`] afterwards.
//! An idle thread then sleeps until there is something to do instead of
//! waking up on a timer to look.

use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::Duration;

use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};

/// An eventfd: readable from a [`wake`](Wake::wake) until a
/// [`wait`](Wake::wait) has seen it.
#[derive(Debug)]
pub struct Wake {
    fd: OwnedFd,
}

impl Wake {
    pub fn new() -> io::Result<Wake> {
        let fd = eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        Ok(Wake { fd })
    }

    /// Makes the current or the next [`wait`](Wake::wait) return. Call it
    /// after queueing what the waiting thread is to look at.
    pub fn wake(&self) {
        // EAGAIN means the counter is full, which leaves it readable.
        let _ = rustix::io::write(&self.fd, &1u64.to_ne_bytes());
    }

    /// Blocks until `fd` is readable (or hung up), a wake came, or `timeout`
    /// passed (`None`: no limit). Returns whether `fd` is ready. A wake is
    /// used up here, so look at what was queued after this returns. A signal
    /// interrupting the wait counts as a wake.
    pub fn wait(&self, fd: BorrowedFd<'_>, timeout: Option<Duration>) -> io::Result<bool> {
        let mut fds = [
            PollFd::new(&fd, PollFlags::IN),
            PollFd::new(&self.fd, PollFlags::IN),
        ];
        match poll(&mut fds, timespec(timeout).as_ref()) {
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        let (ready, woken) = (!fds[0].revents().is_empty(), !fds[1].revents().is_empty());
        if woken {
            self.clear();
        }
        Ok(ready)
    }

    /// Uses up the wakes so far, for a thread that polls it along with
    /// others itself. Look at what was queued after it.
    pub fn clear(&self) {
        let mut count = [0u8; 8];
        let _ = rustix::io::read(&self.fd, &mut count);
    }
}

impl AsFd for Wake {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// Blocks until `fd` is readable (or hung up) or `timeout` passed; returns
/// whether it is ready. A signal interrupting the wait returns `false`.
pub fn readable(fd: BorrowedFd<'_>, timeout: Option<Duration>) -> io::Result<bool> {
    let mut fds = [PollFd::new(&fd, PollFlags::IN)];
    match poll(&mut fds, timespec(timeout).as_ref()) {
        Ok(n) => Ok(n > 0),
        Err(rustix::io::Errno::INTR) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn timespec(timeout: Option<Duration>) -> Option<Timespec> {
    timeout.map(|d| Timespec {
        tv_sec: d.as_secs().min(i64::MAX as u64) as _,
        tv_nsec: d.subsec_nanos() as _,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    #[test]
    fn a_wake_ends_a_wait_once() {
        let (a, _b) = UnixStream::pair().unwrap();
        let w = Wake::new().unwrap();
        w.wake();
        w.wake();
        assert!(!w.wait(a.as_fd(), Some(Duration::from_secs(5))).unwrap());
        // Both wakes were used up by that wait.
        let t = Instant::now();
        assert!(!w.wait(a.as_fd(), Some(Duration::from_millis(30))).unwrap());
        assert!(t.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn a_wake_from_another_thread_ends_a_wait_without_limit() {
        let (a, _b) = UnixStream::pair().unwrap();
        let w = Arc::new(Wake::new().unwrap());
        let w2 = w.clone();
        let t = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            w2.wake();
        });
        assert!(!w.wait(a.as_fd(), None).unwrap());
        t.join().unwrap();
    }

    #[test]
    fn data_on_the_socket_ends_a_wait() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let w = Wake::new().unwrap();
        assert!(!readable(a.as_fd(), Some(Duration::ZERO)).unwrap());
        b.write_all(b"x").unwrap();
        assert!(w.wait(a.as_fd(), None).unwrap());
        assert!(readable(a.as_fd(), Some(Duration::ZERO)).unwrap());
        drop(b);
        // A hung up socket stays ready, so the reader sees its end.
        let mut a = a;
        let mut buf = [0u8; 4];
        let _ = std::io::Read::read(&mut a, &mut buf);
        assert!(w.wait(a.as_fd(), Some(Duration::from_secs(5))).unwrap());
    }
}
