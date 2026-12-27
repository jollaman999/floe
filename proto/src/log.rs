//! Log lines written by a thread of their own.
//!
//! Writing to the standard error waits as long as what takes it does not
//! read: a terminal stopped with Ctrl-S, text selected in a Windows console,
//! a pipe nobody empties. A thread the input goes through would hold up the
//! mouse and the keyboard meanwhile, or not let go of them. From [`start`]
//! on, [`line`] only queues the text and never waits; a full queue drops the
//! line, and the number dropped is written where they are missing.
//!
//! Before [`start`], as in the commands that only print something and end,
//! and in tests, a line is written at once.

use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Most lines waiting to be written.
const WAITING_MAX: usize = 1024;
/// How often [`flush`] looks whether the lines are written.
const FLUSH_POLL: Duration = Duration::from_millis(2);
/// How long a process that ends waits for its last lines with [`flush`].
pub const FLUSH_WAIT: Duration = Duration::from_millis(300);

static LOG: OnceLock<Queue> = OnceLock::new();

/// `eprintln!` through [`line`].
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {
        $crate::log::line(format_args!($($arg)*))
    };
}

/// Has the lines from now on written by a thread of their own. Without one
/// they are written by the threads that log them, as before.
pub fn start() {
    if LOG.get().is_some() {
        return;
    }
    // Not `eprint!`, which panics when the text cannot be written.
    let to_stderr = |text: &str| {
        let _ = io::stderr().write_all(text.as_bytes());
    };
    if let Ok(q) = Queue::start(WAITING_MAX, to_stderr) {
        // One started meanwhile stays; the thread of this one ends.
        let _ = LOG.set(q);
    }
}

/// Logs a line to the standard error. Does not wait for it once [`start`]
/// was called.
pub fn line(args: fmt::Arguments<'_>) {
    match LOG.get() {
        Some(q) => q.put(format!("{args}\n")),
        None => eprintln!("{args}"),
    }
}

/// Waits up to `wait` for the lines logged so far to be written; whether
/// they are.
pub fn flush(wait: Duration) -> bool {
    LOG.get().is_none_or(|q| q.flush(wait))
}

struct Line {
    /// How many lines were dropped just before this one.
    missed: u64,
    text: String,
}

#[derive(Default)]
struct Counts {
    /// Lines dropped and not told of yet.
    dropped: AtomicU64,
    queued: AtomicU64,
    written: AtomicU64,
}

struct Queue {
    lines: SyncSender<Line>,
    counts: Arc<Counts>,
}

impl Queue {
    /// A queue of at most `max` lines, and the `log-out` thread that hands them
    /// to `write`. The thread ends with the queue.
    fn start(max: usize, mut write: impl FnMut(&str) + Send + 'static) -> io::Result<Queue> {
        let (lines, waiting) = mpsc::sync_channel::<Line>(max);
        let counts = Arc::new(Counts::default());
        let its = counts.clone();
        thread::Builder::new()
            .name("log-out".into())
            .spawn(move || {
                let mut next = waiting.recv().ok();
                while let Some(line) = next {
                    if line.missed > 0 {
                        write(&missing(line.missed));
                    }
                    write(&line.text);
                    next = waiting.try_recv().ok();
                    if next.is_none() {
                        // Nothing came after them to tell of them with.
                        let missed = its.dropped.swap(0, Ordering::Relaxed);
                        if missed > 0 {
                            write(&missing(missed));
                        }
                    }
                    its.written.fetch_add(1, Ordering::Release);
                    next = next.or_else(|| waiting.recv().ok());
                }
            })?;
        Ok(Queue { lines, counts })
    }

    fn put(&self, text: String) {
        let missed = self.counts.dropped.swap(0, Ordering::Relaxed);
        if self.lines.try_send(Line { missed, text }).is_ok() {
            self.counts.queued.fetch_add(1, Ordering::Release);
        } else {
            self.counts.dropped.fetch_add(missed + 1, Ordering::Relaxed);
        }
    }

    fn flush(&self, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        let queued = self.counts.queued.load(Ordering::Acquire);
        while self.counts.written.load(Ordering::Acquire) < queued {
            if Instant::now() >= until {
                return false;
            }
            thread::sleep(FLUSH_POLL);
        }
        true
    }
}

fn missing(n: u64) -> String {
    format!("floe: {n} log lines are missing here: they came faster than they could be written\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const SOON: Duration = Duration::from_secs(10);

    /// A queue whose thread is held up in each write.
    struct Stuck {
        q: Queue,
        /// Hears of each write as it begins.
        begun: mpsc::Receiver<()>,
        /// Lets one write go on for each `()`, and all once dropped.
        free: mpsc::Sender<()>,
        wrote: Arc<Mutex<Vec<String>>>,
    }

    fn stuck(max: usize) -> Stuck {
        let (free, held) = mpsc::channel::<()>();
        let (begins, begun) = mpsc::channel();
        let wrote = Arc::new(Mutex::new(Vec::new()));
        let to = wrote.clone();
        let q = Queue::start(max, move |text| {
            let _ = begins.send(());
            let _ = held.recv();
            to.lock().unwrap().push(text.to_string());
        })
        .unwrap();
        Stuck {
            q,
            begun,
            free,
            wrote,
        }
    }

    #[test]
    fn a_line_waits_for_no_write_and_those_dropped_are_counted_where_they_miss() {
        let Stuck {
            q,
            begun,
            free,
            wrote,
        } = stuck(4);
        q.put("first\n".into());
        begun.recv_timeout(SOON).unwrap();
        let started = Instant::now();
        for i in 0..1000 {
            q.put(format!("{i}\n"));
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(wrote.lock().unwrap().is_empty());
        drop(free);
        assert!(q.flush(SOON));
        q.put("last\n".into());
        assert!(q.flush(SOON));
        let want = ["first\n", "0\n", "1\n", "2\n", "3\n"].map(String::from);
        let mut want = want.to_vec();
        want.extend([missing(996), "last\n".into()]);
        assert_eq!(*wrote.lock().unwrap(), want);
    }

    #[test]
    fn a_line_that_finds_room_tells_of_those_dropped_before_it() {
        let Stuck {
            q,
            begun,
            free,
            wrote,
        } = stuck(2);
        q.put("first\n".into());
        begun.recv_timeout(SOON).unwrap();
        for i in 0..5 {
            q.put(format!("{i}\n"));
        }
        // One write goes through: the thread takes the next line.
        free.send(()).unwrap();
        begun.recv_timeout(SOON).unwrap();
        q.put("after\n".into());
        drop(free);
        assert!(q.flush(SOON));
        assert_eq!(
            *wrote.lock().unwrap(),
            ["first\n", "0\n", "1\n", &missing(3), "after\n"]
        );
    }

    #[test]
    fn the_wait_for_the_last_lines_ends_though_they_cannot_be_written() {
        let Stuck { q, free, wrote, .. } = stuck(4);
        assert!(q.flush(Duration::ZERO), "nothing to wait for");
        q.put("held\n".into());
        let started = Instant::now();
        assert!(!q.flush(Duration::from_millis(50)));
        assert!(started.elapsed() < Duration::from_secs(5));
        drop(free);
        assert!(q.flush(SOON));
        assert_eq!(*wrote.lock().unwrap(), ["held\n"]);
    }
}
