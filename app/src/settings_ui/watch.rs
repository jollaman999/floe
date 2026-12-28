//! Looks at what is outside a window on a thread of its own, so that the
//! window is drawn again only when something it shows changed.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use super::{Lang, Monitor, Role, read_files, system_monitors};

struct Shared<V> {
    /// What was seen since the window last took it.
    seen: Option<V>,
    /// To look again without waiting.
    now: bool,
    ended: bool,
}

/// A thread that looks at something now and then, as long as this is kept.
pub struct Watch<V> {
    shared: Arc<(Mutex<Shared<V>>, Condvar)>,
}

impl<V: Clone + PartialEq + Send + 'static> Watch<V> {
    /// Looks with `look`, given what it saw last (`first` to begin with),
    /// once `every` so often. `ctx` is drawn again only when it saw something
    /// else. `None` when no thread can be started.
    pub fn start(
        ctx: &egui::Context,
        every: Duration,
        first: V,
        mut look: impl FnMut(&V) -> V + Send + 'static,
    ) -> Option<Watch<V>> {
        let shared = Arc::new((
            Mutex::new(Shared {
                seen: None,
                now: false,
                ended: false,
            }),
            Condvar::new(),
        ));
        let (ours, ctx) = (shared.clone(), ctx.clone());
        let started = std::thread::Builder::new()
            .name("look".into())
            .spawn(move || {
                let (state, woken) = &*ours;
                let mut was = first;
                loop {
                    let s = state.lock().unwrap_or_else(|e| e.into_inner());
                    let (mut s, _) = woken
                        .wait_timeout_while(s, every, |s| !s.now && !s.ended)
                        .unwrap_or_else(|e| e.into_inner());
                    if s.ended {
                        return;
                    }
                    s.now = false;
                    drop(s);
                    let now = look(&was);
                    if now != was {
                        was = now.clone();
                        state.lock().unwrap_or_else(|e| e.into_inner()).seen = Some(now);
                        ctx.request_repaint();
                    }
                }
            });
        match started {
            Ok(_) => Some(Watch { shared }),
            Err(e) => {
                eprintln!("floe: cannot start a thread to look with: {e}");
                None
            }
        }
    }

    /// What was seen since the last call, when it is something else.
    pub fn take(&self) -> Option<V> {
        let mut s = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        s.seen.take()
    }

    /// Looks again without waiting for the next time.
    pub fn now(&self) {
        let mut s = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        s.now = true;
        self.shared.1.notify_all();
    }
}

impl<V> Drop for Watch<V> {
    fn drop(&mut self) {
        let mut s = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        s.ended = true;
        self.shared.1.notify_all();
    }
}

/// How often the settings window's files and the running one's state are
/// looked at.
pub const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How often the monitors, the installed Floe and the input helper are.
const SLOW_EVERY: Duration = Duration::from_secs(2);
/// How often whether the macOS firewall blocks all incoming connections is,
/// for a server: it runs a program each time.
const FIREWALL_EVERY: Duration = Duration::from_secs(10);

/// What the settings window wants looked at.
#[derive(Clone, PartialEq)]
pub struct Wants {
    pub path: Option<std::path::PathBuf>,
    /// The language the running one's state is said in.
    pub lang: Lang,
    pub role: Role,
    /// Another number has everything looked at again now.
    pub looks: u32,
}

/// What the settings window shows of what is outside it.
#[derive(Clone, Default, PartialEq)]
pub struct Around {
    /// The settings and profiles files ([`read_files`]).
    pub files: Option<String>,
    /// The role of the running one, and its state for the title bar: without
    /// the rate, which changes every second.
    pub running: Option<(String, String)>,
    pub versions: crate::live::Versions,
    pub shapes: Vec<(String, Vec<proto::Monitor>)>,
    /// `None` where the system cannot list them.
    pub monitors: Option<Vec<Monitor>>,
    pub installed: bool,
    pub version: Option<String>,
    pub helper: crate::service::State,
    /// The macOS firewall blocks all incoming connections.
    pub walled: bool,
}

/// When what is looked at less often was last.
#[derive(Default)]
pub struct Clock {
    slow: Option<Instant>,
    firewall: Option<Instant>,
    looks: u32,
}

/// Whether what was done `at` is to be done again after `every`, and then
/// notes that it is.
fn due(at: &mut Option<Instant>, every: Duration) -> bool {
    // Woken a little early, it is not put off to the next time.
    let early = Duration::from_millis(50);
    let due = at.is_none_or(|t| t.elapsed() + early >= every);
    if due {
        *at = Some(Instant::now());
    }
    due
}

impl Around {
    /// What there is now; `was` for what is not due yet by `clock`.
    pub fn look(wants: &Wants, was: &Around, clock: &mut Clock) -> Around {
        if clock.looks != wants.looks {
            *clock = Clock {
                looks: wants.looks,
                ..Clock::default()
            };
        }
        let mut now = was.clone();
        now.files = wants.path.as_deref().and_then(|p| read_files(p).ok());
        now.running = crate::live::read_running(wants.lang).map(|r| (r.role, r.title));
        now.versions = crate::live::versions();
        now.shapes = crate::live::client_screens();
        if due(&mut clock.slow, SLOW_EVERY) {
            now.monitors = system_monitors();
            now.installed = crate::install::installed();
            now.version = crate::install::installed_version();
            if crate::service::available() {
                now.helper = crate::service::state();
            }
        }
        if !cfg!(target_os = "macos") || wants.role != Role::Server {
            now.walled = false;
            clock.firewall = None;
        } else if due(&mut clock.firewall, FIREWALL_EVERY) {
            now.walled = crate::install::mac_firewall_blocks_all();
        }
        now
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

    fn wait_for(what: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(30);
        while !what() {
            assert!(Instant::now() < end, "it never came");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn a_window_is_drawn_again_only_when_what_is_looked_at_changed() {
        let ctx = egui::Context::default();
        let drawn = Arc::new(AtomicU32::new(0));
        let asked = drawn.clone();
        ctx.set_request_repaint_callback(move |_| {
            asked.fetch_add(1, SeqCst);
        });
        let (value, looks) = (Arc::new(AtomicU32::new(7)), Arc::new(AtomicU32::new(0)));
        let (v, l) = (value.clone(), looks.clone());
        let every = Duration::from_millis(1);
        let w = Watch::start(&ctx, every, 7, move |_| {
            l.fetch_add(1, SeqCst);
            v.load(SeqCst)
        })
        .unwrap();
        wait_for(|| looks.load(SeqCst) > 20);
        assert_eq!((drawn.load(SeqCst), w.take()), (0, None), "the same");
        value.store(8, SeqCst);
        wait_for(|| drawn.load(SeqCst) == 1);
        assert_eq!((w.take(), w.take()), (Some(8), None));
        let so_far = looks.load(SeqCst);
        wait_for(|| looks.load(SeqCst) > so_far + 20);
        assert_eq!(drawn.load(SeqCst), 1);
        // Gone with the window.
        drop(w);
        std::thread::sleep(Duration::from_millis(50));
        let last = looks.load(SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(looks.load(SeqCst), last);
    }

    #[test]
    fn what_takes_a_while_to_look_at_is_not_waited_for() {
        let ctx = egui::Context::default();
        let (answer, answered) = std::sync::mpsc::channel::<u32>();
        let hour = Duration::from_secs(3600);
        let w = Watch::start(&ctx, hour, 0, move |was| answered.recv().unwrap_or(*was)).unwrap();
        // Not before it is due, unless asked to.
        answer.send(1).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(w.take(), None);
        w.now();
        let end = Instant::now() + Duration::from_secs(30);
        let mut got = None;
        while got.is_none() && Instant::now() < end {
            got = w.take();
        }
        assert_eq!(got, Some(1));
        // One that has not answered yet holds nobody up.
        w.now();
        assert_eq!(w.take(), None);
    }

    #[test]
    fn what_costs_more_is_looked_at_less_often() {
        let mut at = None;
        assert!(due(&mut at, SLOW_EVERY));
        assert!(!due(&mut at, SLOW_EVERY));
        at = Instant::now().checked_sub(SLOW_EVERY);
        assert!(due(&mut at, SLOW_EVERY));
    }
}
