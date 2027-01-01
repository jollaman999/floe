//! In a process of its own: what is set holds for all of it.
#![cfg(all(target_os = "linux", target_env = "gnu"))]

use std::sync::{Arc, Barrier};
use std::{hint, thread};

/// Memory of the process that no file is behind, in KiB.
fn anon() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("RssAnon:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[test]
fn large_memory_goes_back_whichever_thread_had_it() {
    proto::mem::give_large_back();
    const THREADS: usize = 8;
    let all = Arc::new(Barrier::new(THREADS));
    let had: Vec<_> = (0..THREADS)
        .map(|_| {
            let all = all.clone();
            thread::spawn(move || {
                // glibc learns from the first one let go of.
                for _ in 0..3 {
                    all.wait();
                    hint::black_box(vec![1u8; 16 << 20]);
                }
            })
        })
        .collect();
    for t in had {
        t.join().unwrap();
    }
    let kept = anon();
    assert!(kept < 16 << 10, "{kept} KiB still there");
}
