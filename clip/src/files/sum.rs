//! The SHA-256 of a copy's bytes, for its `FileDone`.
//!
//! A processor without instructions for it hashes a few hundred MB a second,
//! far less than it reads, seals and sends: done in turn with those, it held
//! a copy over a fast network to about half of what it can go at. So past
//! its first [`ASIDE`] bytes a copy is hashed on a thread of its own.

use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread::{self, JoinHandle};

use ring::digest::{Context, SHA256};

/// Bytes of a copy hashed where it is sent or written: a thread does not pay
/// for less.
pub(crate) const ASIDE: u64 = 4 << 20;
/// Pieces that wait for the thread at most; one more waits for room.
const WAITING: usize = 8;

/// Hashes the pieces of one copy, in order.
pub(crate) struct Sum {
    by: By,
    /// Bytes hashed here.
    len: u64,
}

enum By {
    Here(Context),
    Thread(SyncSender<Vec<u8>>, JoinHandle<Context>),
}

impl Sum {
    pub(crate) fn new() -> Sum {
        Sum {
            by: By::Here(Context::new(&SHA256)),
            len: 0,
        }
    }

    /// The next bytes of the copy.
    pub(crate) fn update(&mut self, data: Vec<u8>) {
        match &mut self.by {
            By::Here(c) => {
                c.update(&data);
                let before = self.len;
                self.len += data.len() as u64;
                // Asked for once: where no thread starts, all is hashed here.
                if before < ASIDE && self.len >= ASIDE {
                    let (tx, rx) = sync_channel::<Vec<u8>>(WAITING);
                    let mut c = c.clone();
                    let thread = thread::Builder::new().name("files-sum".into());
                    let started = thread.spawn(move || {
                        rx.iter().for_each(|d| c.update(&d));
                        c
                    });
                    if let Ok(t) = started {
                        self.by = By::Thread(tx, t);
                    }
                }
            }
            // It takes them until the sender goes. Had it ended, `finish`
            // says so.
            By::Thread(tx, _) => drop(tx.send(data)),
        }
    }

    /// The hash of every byte, and starts anew; `None` when it could not be
    /// made.
    pub(crate) fn finish(&mut self) -> Option<[u8; 32]> {
        let c = match std::mem::replace(self, Sum::new()).by {
            By::Here(c) => c,
            By::Thread(tx, t) => {
                drop(tx);
                t.join().ok()?
            }
        };
        c.finish().as_ref().try_into().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sum_is_that_of_all_the_bytes_in_order_whatever_the_size() {
        let size = ASIDE as usize;
        for len in [0, 1, size - 1, size, size + 1, 3 * size + 77] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
            let want = ring::digest::digest(&SHA256, &data);
            let mut sum = Sum::new();
            // Twice: it starts anew.
            for _ in 0..2 {
                for (i, piece) in data.chunks(65_521).enumerate() {
                    sum.update(piece.to_vec());
                    let aside = (i + 1) * 65_521 >= size;
                    assert_eq!(matches!(sum.by, By::Thread(..)), aside && len >= size);
                }
                assert_eq!(sum.finish().unwrap(), want.as_ref(), "{len}");
            }
        }
    }

    #[test]
    fn its_thread_ends_with_a_copy_called_off() {
        let mut sum = Sum::new();
        for _ in 0..80 {
            sum.update(vec![1; 65536]);
        }
        let By::Thread(tx, t) = sum.by else {
            panic!("hashed here");
        };
        drop(tx);
        t.join().unwrap();
    }
}
