//! What a running server or client is doing, for the settings window: the
//! tray's status lines, the priority its input threads got and the other
//! side's Floe version, written to a small file every second.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use proto::prio::{PrioOutcome, Via};
use proto::status::{Mismatch, Snapshot, Status};

use crate::i18n::Lang;

/// A status line older than this is from a server or client that is gone.
const STALE: Duration = Duration::from_secs(3);

/// The user's own folder for the status file and the one-instance locks
/// ([`lock`]), which other users can neither read nor take: the runtime
/// folder (`XDG_RUNTIME_DIR`), else the user's cache folder
/// (`~/Library/Caches/floe` on macOS, `$XDG_CACHE_HOME/floe` or
/// `~/.cache/floe` elsewhere), never the shared `/tmp`; on Windows the
/// temporary folder, which is the user's own.
pub fn dir() -> Option<PathBuf> {
    #[cfg(windows)]
    return Some(std::env::temp_dir());
    #[cfg(not(windows))]
    {
        let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
        dir_of(
            env("XDG_RUNTIME_DIR"),
            env("XDG_CACHE_HOME"),
            env("HOME"),
            cfg!(target_os = "macos"),
        )
    }
}

/// [`dir`] from `XDG_RUNTIME_DIR`, `XDG_CACHE_HOME` and `HOME`; relative
/// ones are not taken.
#[cfg(any(not(windows), test))]
fn dir_of(
    runtime: Option<PathBuf>,
    cache: Option<PathBuf>,
    home: Option<PathBuf>,
    mac: bool,
) -> Option<PathBuf> {
    let abs = |p: Option<PathBuf>| p.filter(|p| p.is_absolute());
    if let Some(r) = abs(runtime) {
        return Some(r);
    }
    let home = abs(home);
    if mac {
        return home.map(|h| h.join("Library/Caches/floe"));
    }
    abs(cache)
        .or_else(|| home.map(|h| h.join(".cache")))
        .map(|c| c.join("floe"))
}

/// Makes `dir`, if it is not there, for this user alone (0700 on Unix).
fn make_dir(dir: &Path) -> io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

/// Opens `path` to write, made if it is not there with only this user
/// allowed to read and write it (0600 on Unix); with `truncate`, emptied.
fn open_private(path: &Path, truncate: bool) -> io::Result<File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create(true).truncate(truncate);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)
}

/// Writes `bytes` into `path`, a file only this user may read
/// ([`open_private`]).
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    io::Write::write_all(&mut open_private(path, true)?, bytes)
}

/// Takes the lock `name`, a file in [`dir`], trying for `wait`: `Ok(None)`
/// while another process holds it. It is let go of when the file is dropped
/// or the process ends, and not handed to programs this one starts.
pub fn lock(name: &str, wait: Duration) -> io::Result<Option<File>> {
    let dir = dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no folder of the user's own: set XDG_RUNTIME_DIR or HOME",
        )
    })?;
    lock_in(&dir, name, wait)
}

/// [`lock`] in `dir`.
pub fn lock_in(dir: &Path, name: &str, wait: Duration) -> io::Result<Option<File>> {
    make_dir(dir)?;
    let f = open_private(&dir.join(name), false)?;
    let until = Instant::now() + wait;
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(Some(f)),
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        if Instant::now() >= until {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// The status file, in [`dir`].
fn path() -> Option<PathBuf> {
    dir().map(|d| d.join("floe-status"))
}

/// Where a server or client started again after a settings change writes
/// its output.
pub fn log_path() -> PathBuf {
    #[cfg(windows)]
    let dir = std::env::var_os("LOCALAPPDATA")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("floe");
    #[cfg(not(windows))]
    let dir = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map_or_else(std::env::temp_dir, PathBuf::from)
                .join(".local/state")
        })
        .join("floe");
    dir.join("floe.log")
}

/// How often the status file is written.
const EVERY: Duration = Duration::from_secs(1);
/// How often the writing thread looks whether it is to stop.
const STOP_POLL: Duration = Duration::from_millis(50);
/// Longest wait in [`Publisher::stop`] for the writing thread.
const STOP_WAIT: Duration = Duration::from_secs(1);

/// The thread that writes the status file; [`Publisher::stop`] ends it.
pub struct Publisher {
    stop: Arc<AtomicBool>,
    /// Disconnected once the thread is done writing.
    done: Option<mpsc::Receiver<()>>,
}

impl Publisher {
    /// Ends the writing thread, waiting a moment at most: after this no
    /// write comes, so [`clear`] can remove the file for good.
    pub fn stop(self) {
        self.stop.store(true, Ordering::Release);
        if let Some(done) = self.done {
            let _ = done.recv_timeout(STOP_WAIT);
        }
    }
}

/// Writes the status of `role` every second until [`Publisher::stop`]: a
/// quit that only runs the server or client again with new settings must
/// not take the status away. [`clear`] removes it as the process ends.
pub fn publish(role: tray::Role, status: Arc<Status>) -> Publisher {
    match path() {
        Some(path) => publish_to(path, role, status),
        None => {
            eprintln!("floe: no status for the settings window: set XDG_RUNTIME_DIR or HOME");
            Publisher {
                stop: Arc::default(),
                done: None,
            }
        }
    }
}

fn publish_to(path: PathBuf, role: tray::Role, status: Arc<Status>) -> Publisher {
    let stop = Arc::new(AtomicBool::new(false));
    let (done_tx, done) = mpsc::channel::<()>();
    if let Some(dir) = path.parent() {
        let _ = make_dir(dir);
    }
    let started = {
        let stop = stop.clone();
        thread::Builder::new().name("live".into()).spawn(move || {
            // Dropped as the thread ends, which `Publisher::stop` waits for.
            let _done = done_tx;
            while !stop.load(Ordering::Acquire) {
                let snap = status.snapshot();
                let view = tray::View::new(role, &snap);
                let role = match role {
                    tray::Role::Server => "server",
                    tray::Role::Client => "client",
                };
                let peer = view.peer_line.unwrap_or_default();
                let prio = proto::prio::encode(&proto::prio::threads());
                let _ = write_private(
                    &path,
                    format!(
                        "{role}\n{}\n{peer}\n{prio}\n{}\n",
                        view.status_line,
                        versions_lines(&snap)
                    )
                    .as_bytes(),
                );
                let mut waited = Duration::ZERO;
                while waited < EVERY && !stop.load(Ordering::Acquire) {
                    thread::sleep(STOP_POLL);
                    waited += STOP_POLL;
                }
            }
        })
    };
    Publisher {
        stop,
        done: started.is_ok().then_some(done),
    }
}

/// Removes the status file, as the process ends.
pub fn clear() {
    if let Some(path) = path() {
        let _ = fs::remove_file(path);
    }
}

/// The role (`server` or `client`), state and rate, and the other end of
/// the running one, if one runs.
pub fn read_parts() -> Option<(String, String, Option<String>)> {
    let text = read_raw()?;
    let mut lines = text.lines();
    let role = lines.next()?.to_string();
    let status = lines.next()?.to_string();
    let peer = lines.next().filter(|p| !p.is_empty()).map(str::to_string);
    Some((role, status, peer))
}

/// The info window's line on the input threads' priority: its label and
/// value in `lang`, if a server or client runs and raised any. Threads
/// with the same outcome share a line.
pub fn input_threads(lang: Lang) -> Option<(&'static str, String)> {
    let text = read_raw()?;
    input_threads_of(text.lines().nth(3)?, lang)
}

/// [`input_threads`] for the line of the status file `line`.
fn input_threads_of(line: &str, lang: Lang) -> Option<(&'static str, String)> {
    let threads = proto::prio::decode(line);
    let mut groups: Vec<(Vec<String>, PrioOutcome)> = Vec::new();
    for (name, o) in threads {
        match groups.iter_mut().find(|(_, g)| *g == o) {
            Some((names, _)) => names.push(name),
            None => groups.push((vec![name], o)),
        }
    }
    let value = match groups.as_slice() {
        [] => return None,
        [(_, o)] => outcome_text(o, lang),
        _ => groups
            .iter()
            .map(|(names, o)| format!("{}: {}", names.join(", "), outcome_text(o, lang)))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    Some((words(lang)[0], value))
}

/// "Input threads", "realtime", "normal" and "highest" in `lang`.
fn words(lang: Lang) -> [&'static str; 4] {
    match lang {
        Lang::En => ["Input threads", "realtime", "normal", "highest"],
        Lang::Ko => ["입력 스레드", "실시간", "보통", "가장 높음"],
        Lang::Ja => ["入力スレッド", "リアルタイム", "通常", "最高"],
        Lang::ZhCn => ["输入线程", "实时", "普通", "最高"],
        Lang::ZhTw => ["輸入執行緒", "即時", "一般", "最高"],
        Lang::De => ["Eingabe-Threads", "Echtzeit", "normal", "höchste"],
        Lang::Fr => ["Threads d'entrée", "temps réel", "normale", "la plus haute"],
        Lang::Es => ["Hilos de entrada", "tiempo real", "normal", "la más alta"],
    }
}

/// One outcome as the info window shows it. Error texts stay as the
/// system gave them.
fn outcome_text(o: &PrioOutcome, lang: Lang) -> String {
    let [_, realtime, normal, highest] = words(lang);
    match o {
        PrioOutcome::Realtime { priority } => format!("{realtime} (SCHED_RR {priority}, rtkit)"),
        PrioOutcome::Nice { nice, via, .. } => match via {
            Via::Rtkit => format!("nice {nice} (rtkit)"),
            Via::Setpriority => format!("nice {nice}"),
        },
        PrioOutcome::Highest => format!("{highest} (THREAD_PRIORITY_HIGHEST)"),
        PrioOutcome::UserInteractive => "QoS user-interactive".to_string(),
        PrioOutcome::Normal { reason } if reason.is_empty() => normal.to_string(),
        PrioOutcome::Normal { reason } => format!("{normal} ({reason})"),
    }
}

/// What the running server or client knows of the other side's Floe.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Versions {
    /// A peer refused for another protocol version.
    pub mismatch: Option<Mismatch>,
    /// Each connected peer and its Floe version.
    pub peers: Vec<(String, String)>,
}

/// [`Versions`] of the running server or client; empty if none runs.
pub fn versions() -> Versions {
    read_raw().map(|t| versions_of(&t)).unwrap_or_default()
}

/// A name or version as one field of a status file line.
fn field(s: &str) -> String {
    s.replace(|c: char| c.is_control(), " ")
}

/// The two lines of the status file after the priority: the mismatch as
/// `theirs<TAB>peer`, and the peers as `who<TAB>version` pairs.
fn versions_lines(s: &Snapshot) -> String {
    let mismatch = s
        .mismatch
        .as_ref()
        .map(|m| format!("{}\t{}", m.theirs, field(&m.peer)))
        .unwrap_or_default();
    let peers: Vec<String> = s
        .peer_apps
        .iter()
        .map(|(who, v)| format!("{}\t{}", field(who), field(v)))
        .collect();
    format!("{mismatch}\n{}", peers.join("\t"))
}

/// [`Versions`] from the whole status file `text`.
fn versions_of(text: &str) -> Versions {
    let mut lines = text.lines().skip(4);
    let mismatch = lines.next().and_then(|l| {
        let (theirs, peer) = l.split_once('\t')?;
        Some(Mismatch {
            peer: peer.to_string(),
            theirs: theirs.parse().ok()?,
        })
    });
    let fields: Vec<&str> = lines
        .next()
        .filter(|l| !l.is_empty())
        .map(|l| l.split('\t').collect())
        .unwrap_or_default();
    let peers = fields
        .chunks_exact(2)
        .map(|p| (p[0].to_string(), p[1].to_string()))
        .collect();
    Versions { mismatch, peers }
}

fn read_raw() -> Option<String> {
    let path = path()?;
    let fresh = fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age < STALE);
    if !fresh {
        return None;
    }
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_write_comes_after_stop() {
        let dir = std::env::temp_dir().join(format!("floe-live-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("floe-status");
        let p = publish_to(path.clone(), tray::Role::Server, Arc::new(Status::new()));
        let mut tries = 0;
        while !path.exists() && tries < 100 {
            thread::sleep(Duration::from_millis(10));
            tries += 1;
        }
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("server\n"), "{text:?}");
        assert_eq!(text.lines().count(), 6, "{text:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        }
        let at = std::time::Instant::now();
        p.stop();
        assert!(at.elapsed() < STOP_WAIT, "{:?}", at.elapsed());
        fs::remove_file(&path).unwrap();
        // Longer than the thread waits between writes.
        thread::sleep(EVERY + Duration::from_millis(300));
        let back = path.exists();
        fs::remove_dir(&dir).unwrap();
        assert!(!back, "the status file was written again after stop");
    }

    #[test]
    fn the_own_folder_is_never_the_shared_temporary_one() {
        let p = |s: &str| Some(PathBuf::from(s));
        let run = p("/run/user/1000");
        assert_eq!(dir_of(run.clone(), None, p("/home/u"), false), run);
        assert_eq!(
            dir_of(None, p("/home/u/.c"), p("/home/u"), false),
            p("/home/u/.c/floe")
        );
        assert_eq!(
            dir_of(None, None, p("/home/u"), false),
            p("/home/u/.cache/floe")
        );
        assert_eq!(
            dir_of(p("run"), p("cache"), p("/home/u"), false),
            p("/home/u/.cache/floe"),
            "relative ones are not taken"
        );
        assert_eq!(
            dir_of(None, p("/x"), p("/Users/u"), true),
            p("/Users/u/Library/Caches/floe")
        );
        assert_eq!(dir_of(None, None, None, false), None);
        assert_eq!(dir_of(None, None, p("home"), true), None);
    }

    #[test]
    fn a_lock_is_held_until_dropped() {
        let dir = std::env::temp_dir()
            .join(format!("floe-live-lock-{}", std::process::id()))
            .join("own");
        let first = lock_in(&dir, "x.lock", Duration::ZERO).unwrap();
        assert!(first.is_some());
        let at = Instant::now();
        assert!(
            lock_in(&dir, "x.lock", Duration::from_millis(300))
                .unwrap()
                .is_none()
        );
        assert!(at.elapsed() >= Duration::from_millis(300));
        assert!(lock_in(&dir, "y.lock", Duration::ZERO).unwrap().is_some());
        drop(first);
        assert!(lock_in(&dir, "x.lock", Duration::ZERO).unwrap().is_some());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join("x.lock")), 0o600);
        }
        for f in ["x.lock", "y.lock"] {
            fs::remove_file(dir.join(f)).unwrap();
        }
        fs::remove_dir(&dir).unwrap();
        fs::remove_dir(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn outcomes_read_in_every_language() {
        for lang in Lang::ALL {
            let [label, realtime, normal, highest] = words(lang);
            assert!(!label.is_empty() && !realtime.is_empty());
            let rt = outcome_text(&PrioOutcome::Realtime { priority: 10 }, lang);
            assert_eq!(rt, format!("{realtime} (SCHED_RR 10, rtkit)"));
            let n = outcome_text(
                &PrioOutcome::Normal {
                    reason: "rtkit: refused".into(),
                },
                lang,
            );
            assert_eq!(n, format!("{normal} (rtkit: refused)"));
            let h = outcome_text(&PrioOutcome::Highest, lang);
            assert!(h.starts_with(highest), "{h}");
        }
        let nice = PrioOutcome::Nice {
            nice: -15,
            via: Via::Rtkit,
            refused: "x".into(),
        };
        assert_eq!(outcome_text(&nice, Lang::En), "nice -15 (rtkit)");
    }

    #[test]
    fn threads_with_one_outcome_share_a_line() {
        let rt = PrioOutcome::Realtime { priority: 10 };
        let normal = PrioOutcome::Normal {
            reason: "rtkit: no".into(),
        };
        let same = proto::prio::encode(&[("capture", rt.clone()), ("motion out", rt.clone())]);
        assert_eq!(
            input_threads_of(&same, Lang::En),
            Some(("Input threads", "realtime (SCHED_RR 10, rtkit)".into()))
        );
        let mixed =
            proto::prio::encode(&[("inject", rt.clone()), ("motion in", normal), ("libei", rt)]);
        assert_eq!(
            input_threads_of(&mixed, Lang::Ko),
            Some((
                "입력 스레드",
                "inject, libei: 실시간 (SCHED_RR 10, rtkit)\nmotion in: 보통 (rtkit: no)".into()
            ))
        );
        assert_eq!(input_threads_of("", Lang::En), None);
    }

    #[test]
    fn the_other_sides_version_goes_through_the_status_file() {
        let s = Status::new();
        s.set_connected("desk, lap\ttop");
        s.set_peer_apps(vec![
            ("desk".into(), "0.2.0".into()),
            ("lap\ttop".into(), "0.2.1".into()),
        ]);
        s.set_mismatch("10.0.0.3", 5);
        let text = format!("server\nConnected\n\n\n{}\n", versions_lines(&s.snapshot()));
        // As read_raw gives it.
        let got = versions_of(text.trim());
        assert_eq!(
            got,
            Versions {
                mismatch: Some(Mismatch {
                    peer: "10.0.0.3".into(),
                    theirs: 5
                }),
                peers: vec![
                    ("desk".into(), "0.2.0".into()),
                    ("lap top".into(), "0.2.1".into())
                ],
            }
        );
        let none = format!(
            "client\nConnecting\n\n\n{}\n",
            versions_lines(&Status::new().snapshot())
        );
        assert_eq!(versions_of(none.trim()), Versions::default());
        // A status file of a server or client from before these lines.
        assert_eq!(versions_of("server\nWaiting\n\nx"), Versions::default());
    }
}
