//! Tries copy placeholders ([`clip::files::cloud_win`]) on Windows with a
//! copy that comes in slowly, and a sync root of its own.
//!
//! `cloud_probe DIR MODE [MIB] [MIB_PER_S]`: `DIR\stream` is the sync root,
//! the copy (`d\small.bin` and `a.bin` of MIB MiB, default 32) comes into
//! `DIR\incoming` at MIB_PER_S (default 4), and PowerShell's `Copy-Item`
//! copies the placeholders to `DIR\out`. MODE:
//! - `ok`: the copy is checked at the end; prints both SHA-256s.
//! - `bad`: its SHA-256 does not match; `Copy-Item` is to fail.
//! - `stall`: nothing comes for 80 s halfway (the copy still moving).
//! - `kill`: `Copy-Item` is ended after 5 s; prints whether the copy was
//!   given up.
//! - `stop`: reads 16 MiB of `a.bin` and closes it; likewise.
//! - `netcancel`: reads near the end of `a.bin` and cancels the read after
//!   3 s (.NET, `CancelIoEx`); likewise.
//! - `peek`: reads the first page of `a.bin` and closes it; likewise.
//! - `clean`: unregisters the sync root and removes `DIR\stream`.

#[cfg(windows)]
fn main() {
    use std::fs::{self, File, OpenOptions};
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use clip::files::stream::{self, Feed};
    use clip::files::{Entry, cloud_win};

    fn sha(p: &Path) -> String {
        let mut f = File::open(p).expect("open");
        let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf).expect("read");
            if n == 0 {
                break;
            }
            ctx.update(&buf[..n]);
        }
        ctx.finish()
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn entry(name: &str, size: u64, dir: bool) -> Entry {
        Entry {
            name: name.into(),
            size,
            dir,
            src: None,
            meta: Default::default(),
        }
    }

    fn ps(script: &str) -> Command {
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile", "-NonInteractive", "-Command", script]);
        c
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let work = PathBuf::from(args.first().expect("DIR"));
    let mode = args.get(1).map_or("ok", String::as_str);
    let root = work.join("stream");
    if mode == "clean" {
        let r = cloud_win::remove_at(&root);
        println!("probe: clean: {r:?}; stream left: {}", root.exists());
        return;
    }
    let mib: u64 = args.get(2).map_or(32, |n| n.parse().expect("MIB"));
    let rate: u64 = args.get(3).map_or(4, |n| n.parse().expect("MIB_PER_S"));
    cloud_win::start_at(&root).expect("sync root");

    let id = clip::files::copy_id();
    let dir = work.join("incoming").join(format!("{id:016x}"));
    fs::create_dir_all(dir.join("d")).unwrap();
    let small: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
    let size = mib << 20;
    let entries: Arc<[Entry]> = Arc::from(vec![
        entry("d", 0, true),
        entry("d/small.bin", small.len() as u64, false),
        entry("a.bin", size, false),
    ]);
    let feed = Feed::new(id, dir.clone(), entries);
    let placed = cloud_win::place(&feed).expect("placeholders");
    for p in placed.paths() {
        println!("probe: placeholder {}", p.display());
    }

    let writer = {
        let (feed, dir, small) = (feed.clone(), dir.clone(), small.clone());
        let mode = mode.to_owned();
        thread::spawn(move || {
            fs::write(dir.join("d").join("small.bin"), &small).unwrap();
            feed.progress();
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join("a.bin"))
                .unwrap();
            let piece = 256u64 << 10;
            let pause = Duration::from_secs_f64(piece as f64 / (rate << 20) as f64);
            let mut written = 0u64;
            let mut stalled = false;
            while written < size {
                if mode == "stall" && !stalled && written >= size / 2 {
                    stalled = true;
                    println!("probe: nothing comes for 80 s");
                    for _ in 0..80 {
                        thread::sleep(Duration::from_secs(1));
                        feed.progress();
                    }
                }
                let n = piece.min(size - written);
                let b: Vec<u8> = (written..written + n).map(|i| (i % 251) as u8).collect();
                f.write_all(&b).unwrap();
                written += n;
                feed.progress();
                thread::sleep(pause);
            }
            drop(f);
            thread::sleep(Duration::from_millis(500));
            if mode == "bad" {
                feed.fail("SHA-256 does not match");
            } else {
                feed.done();
            }
            println!("probe: the copy is {:?}", feed.state());
        })
    };

    let out = work.join("out");
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&out).unwrap();
    let srcs: Vec<String> = placed
        .paths()
        .iter()
        .map(|p| format!("'{}'", p.display()))
        .collect();
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; $ErrorActionPreference='Stop'; Copy-Item -LiteralPath {} -Destination '{}' -Recurse",
        srcs.join(","),
        out.display()
    );
    let started = Instant::now();
    match mode {
        "stop" => {
            thread::sleep(Duration::from_secs(1));
            let script = format!(
                "$fs = [IO.File]::OpenRead('{}'); $b = New-Object byte[] 1048576; $n = 0; \
                 foreach ($i in 1..16) {{ $n += $fs.Read($b, 0, $b.Length) }}; \
                 $fs.Close(); \"read $n, closed at $(Get-Date -Format HH:mm:ss)\"",
                placed.paths()[1].display()
            );
            let o = ps(&script).output().unwrap();
            for l in String::from_utf8_lossy(&o.stdout).lines() {
                println!("probe: ps: {}", l.trim());
            }
            thread::sleep(Duration::from_secs(3));
            println!("probe: given up: {}", stream::given_up(feed.dir()));
        }
        "peek" => {
            thread::sleep(Duration::from_secs(2));
            let mut f = File::open(&placed.paths()[1]).unwrap();
            let mut page = vec![0u8; 4096];
            f.read_exact(&mut page).unwrap();
            drop(f);
            println!("probe: read the first page of a.bin and closed it");
            thread::sleep(Duration::from_secs(3));
            println!("probe: given up: {}", stream::given_up(feed.dir()));
        }
        "netcancel" => {
            thread::sleep(Duration::from_secs(1));
            let script = format!(
                "$fs = New-Object IO.FileStream -ArgumentList '{}', ([IO.FileMode]::Open), ([IO.FileAccess]::Read), ([IO.FileShare]::Read), 4096, ([IO.FileOptions]::Asynchronous); \
                 $fs.Position = {}; $buf = New-Object byte[] 1048576; \
                 $cts = [Threading.CancellationTokenSource]::new(); \
                 $t = $fs.ReadAsync($buf, 0, $buf.Length, $cts.Token); \
                 Start-Sleep 3; \"cancel at $(Get-Date -Format HH:mm:ss)\"; $cts.Cancel(); \
                 try {{ $n = $t.GetAwaiter().GetResult(); \"read $n at $(Get-Date -Format HH:mm:ss)\" }} catch {{ \"failed: $($_.Exception.GetType().Name) at $(Get-Date -Format HH:mm:ss)\" }}; \
                 $fs.Close(); \"closed at $(Get-Date -Format HH:mm:ss)\"",
                placed.paths()[1].display(),
                size - (8 << 20)
            );
            let o = ps(&script).output().unwrap();
            for l in String::from_utf8_lossy(&o.stdout).lines() {
                println!("probe: ps: {}", l.trim());
            }
            for l in String::from_utf8_lossy(&o.stderr).lines().take(3) {
                println!("probe: ps err: {}", l.trim());
            }
            thread::sleep(Duration::from_secs(2));
            println!("probe: given up: {}", stream::given_up(feed.dir()));
        }
        "kill" => {
            let mut child = ps(&script).spawn().unwrap();
            thread::sleep(Duration::from_secs(5));
            println!("probe: ending Copy-Item (pid {})", child.id());
            child.kill().unwrap();
            let _ = child.wait();
            thread::sleep(Duration::from_secs(3));
            println!("probe: given up: {}", stream::given_up(feed.dir()));
        }
        _ => {
            let o = ps(&script).output().unwrap();
            println!(
                "probe: Copy-Item exit {:?} after {:.1} s",
                o.status.code(),
                started.elapsed().as_secs_f64()
            );
            let err = String::from_utf8_lossy(&o.stderr);
            for line in err.lines().filter(|l| !l.trim().is_empty()).take(4) {
                println!("probe: stderr: {}", line.trim());
            }
            for (name, want) in [
                ("a.bin", dir.join("a.bin")),
                ("d\\small.bin", dir.join("d").join("small.bin")),
            ] {
                let got = out.join(name);
                if got.exists() {
                    println!(
                        "probe: {name}: copy {} bytes sha256 {}, source sha256 {}",
                        fs::metadata(&got).unwrap().len(),
                        sha(&got),
                        sha(&want)
                    );
                } else {
                    println!("probe: {name}: no copy");
                }
            }
            println!("probe: given up: {}", stream::given_up(feed.dir()));
            let a_bin = placed.paths()[1].clone();
            // Neither reads the file: a read would fill it again.
            let on_disk = move || {
                use std::os::windows::ffi::OsStrExt;
                use windows_sys::Win32::Storage::FileSystem::{
                    GetCompressedFileSizeW, GetFileAttributesW, INVALID_FILE_SIZE,
                };
                let wide: Vec<u16> = a_bin.as_os_str().encode_wide().chain([0]).collect();
                let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
                let mut high = 0u32;
                let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
                let e = std::io::Error::last_os_error();
                let size = if low == INVALID_FILE_SIZE && e.raw_os_error() != Some(0) {
                    format!("unknown ({e})")
                } else {
                    format!("{} bytes", (u64::from(high) << 32) | u64::from(low))
                };
                println!("probe: placeholder a.bin: attributes 0x{attrs:08x}; on disk {size}");
            };
            on_disk();
            thread::sleep(Duration::from_secs(4));
            println!("probe: 4 s later");
            on_disk();
            // Read again once emptied: filled again from the copy.
            let again = work.join("again.bin");
            let _ = fs::remove_file(&again);
            let o = ps(&format!(
                "Copy-Item -LiteralPath '{}' -Destination '{}'",
                placed.paths()[1].display(),
                again.display()
            ))
            .output()
            .unwrap();
            let got = if again.exists() {
                sha(&again)
            } else {
                "no copy".into()
            };
            println!("probe: copied again: exit {:?}, {got}", o.status.code());
        }
    }
    writer.join().unwrap();
    let copy_dir = placed.paths()[0].parent().unwrap().to_path_buf();
    drop(placed);
    drop(feed);
    println!("probe: let go; placeholders there: {}", copy_dir.exists());
    let let_go = Instant::now();
    while copy_dir.exists() && let_go.elapsed() < Duration::from_secs(60) {
        thread::sleep(Duration::from_millis(500));
    }
    println!(
        "probe: {:.1} s after letting go, placeholders there: {}",
        let_go.elapsed().as_secs_f64(),
        copy_dir.exists()
    );
}

#[cfg(not(windows))]
fn main() {
    eprintln!("cloud_probe runs on Windows only");
}
