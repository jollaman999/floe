//! What a running server or client is doing, for the settings window: the
//! tray's status lines and the priority its input threads got, written to a
//! small file every second.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime};

use proto::prio::{PrioOutcome, Via};
use proto::status::Status;

use crate::i18n::Lang;

/// A status line older than this is from a server or client that is gone.
const STALE: Duration = Duration::from_secs(3);

/// The status file: in the user's runtime folder on Linux, else the temporary
/// folder (per user on Windows and macOS).
fn path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join("floe-status")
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
    publish_to(path(), role, status)
}

fn publish_to(path: PathBuf, role: tray::Role, status: Arc<Status>) -> Publisher {
    let stop = Arc::new(AtomicBool::new(false));
    let (done_tx, done) = mpsc::channel::<()>();
    let started = {
        let stop = stop.clone();
        thread::Builder::new().name("live".into()).spawn(move || {
            // Dropped as the thread ends, which `Publisher::stop` waits for.
            let _done = done_tx;
            while !stop.load(Ordering::Acquire) {
                let view = tray::View::new(role, &status.snapshot());
                let role = match role {
                    tray::Role::Server => "server",
                    tray::Role::Client => "client",
                };
                let peer = view.peer_line.unwrap_or_default();
                let prio = proto::prio::encode(&proto::prio::threads());
                let _ = fs::write(
                    &path,
                    format!("{role}\n{}\n{peer}\n{prio}\n", view.status_line),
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
    let _ = fs::remove_file(path());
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

fn read_raw() -> Option<String> {
    let path = path();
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
        assert_eq!(text.lines().count(), 4, "{text:?}");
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
}
