//! The side a file drag ends on: files dragged from another screen onto
//! this one.
//!
//! The server sends `Msg::DragFiles` when a file drag crosses over, between
//! the Enter and the button-down of the drag; the files follow on the file
//! channel. A [`DragSink`] (one per OS) starts a drag of its own here that
//! carries where they will be, before or after that button-down goes in as
//! it asks. A button-down that comes right after an Enter waits up to
//! [`PRESS_WAIT`] for a `DragFiles` behind it. When the button goes up, the drop waits
//! until every file is in and its SHA-256 checked: the button-up is held
//! back until then and injected after. Escape, the cursor leaving, the copy
//! failing, [`HOLD_TIMEOUT`] passing or `Msg::DragCancel` from the server
//! call the drag off instead.

use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clip::files::{Finished, Notice, Reason};
use proto::Msg;

/// Longest the drop waits for the files after the button went up.
pub const HOLD_TIMEOUT: Duration = Duration::from_secs(60);
/// Evdev code of Escape.
const KEY_ESC: u32 = 1;
/// Copies that ended before their `DragFiles` came, kept to match it.
const EARLY_MAX: usize = 4;
/// How long a button-down right after an Enter waits for a `DragFiles`
/// that may come after it (a server that sends the press first).
pub const PRESS_WAIT: Duration = Duration::from_millis(50);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts and ends the native drag on this system.
///
/// When `begin` runs, Enter is injected, and so is the button-down of the
/// drag unless [`DragSink::press_after_begin`]; the cursor goes on moving as
/// usual. Calls never overlap; `cancel` only follows a `begin` that went
/// through.
pub trait DragSink: Send {
    /// Starts a drag at the cursor carrying `paths`. They do not exist yet:
    /// they do, complete and checked, by the time the held button-up is
    /// injected. Returns at once (the drag runs on a thread or loop of the
    /// sink's own); an error calls the drag off.
    fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String>;

    /// Ends the drag without a drop. The held button-up, if any, is injected
    /// right after this returns and must not drop.
    fn cancel(&mut self);

    /// The held button-up was just injected: the drop happens.
    fn dropped(&mut self) {}

    /// True when the drag's button-down must land on a window of the
    /// sink's own: the core calls `begin` first (it returns once that
    /// window is under the cursor) and injects the button-down after it.
    /// False: the button-down is injected first, then `begin` runs.
    fn press_after_begin(&self) -> bool {
        false
    }
}

/// The sink, kept across connections.
pub type SharedSink = Arc<Mutex<Box<dyn DragSink>>>;

/// The paths `names` (top-level names from `DragFiles`) are received at
/// under `dir`; an error when one could leave `dir`.
pub fn paths_in(dir: &Path, names: &[String]) -> Result<Vec<PathBuf>, String> {
    if names.is_empty() {
        return Err("no files".into());
    }
    names
        .iter()
        .map(|n| {
            clip::files::check_name(n)?;
            if n.contains('/') {
                return Err(format!("{n:?} is not a top-level name"));
            }
            Ok(dir.join(n))
        })
        .collect()
}

/// What a [`Drag`] needs to know of an input command on its way in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// The cursor came onto this screen.
    Enter,
    Button {
        button: u8,
        down: bool,
    },
    /// A key, by evdev code.
    Key {
        code: u32,
        down: bool,
    },
    /// The cursor left this screen.
    Leave,
    /// The connection to the server ended.
    Disconnected,
    /// Anything else (motion, wheel): passed on.
    Other,
}

/// An input command on its way to the injector, which a [`Drag`] passes on
/// or holds back.
pub trait Command: Copy {
    fn input(&self) -> Input;
}

impl Command for Input {
    fn input(&self) -> Input {
        *self
    }
}

/// What a [`Drag`] needs of the program it runs in.
pub trait Host: Send {
    /// Puts a mouse button in on this system: the presses and button-ups
    /// the drag held back.
    fn button(&self, button: u8, down: bool);

    /// Writes a log line with the program's prefix.
    fn log(&self, args: fmt::Arguments<'_>);
}

/// The drag going on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Active {
    id: u64,
    /// The sink's `begin` went through (else it waits for the press).
    begun: bool,
    /// The copy is in and checked.
    done: bool,
    /// The button whose up is held back, and until when.
    held: Option<(u8, Instant)>,
}

/// Why a drag is called off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// Here (Escape, the cursor left, the copy failed, timeout): the server
    /// is told.
    Here,
    /// By the server, or the connection ended: nobody is told.
    Quiet,
}

/// Whether the user is told that a drag was called off (see
/// [`clip::files::report`]). A drag the user ends (Escape, moving away) is
/// not told unless its drop was waiting for the files; one whose files did
/// not come is told by the file copy itself.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Tell {
    /// When the drop was waiting for the files.
    Held(Reason),
    Always(Reason),
    Never,
}

impl Tell {
    /// What to tell, if anything, for a drag whose drop was waiting when
    /// `held`.
    fn reason(self, held: bool) -> Option<Reason> {
        match self {
            Tell::Always(r) => Some(r),
            Tell::Held(r) if held => Some(r),
            Tell::Held(_) | Tell::Never => None,
        }
    }
}

/// The drag state of one connection; see the module comment.
pub struct Drag {
    sink: SharedSink,
    host: Box<dyn Host>,
    /// To the server.
    reply: Box<dyn Fn(Msg) + Send>,
    active: Option<Active>,
    /// The paths of an active drag that waits for its press to begin.
    waiting: Option<Vec<PathBuf>>,
    /// Until when a button-down counts as following an Enter right away.
    after_enter: Option<Instant>,
    /// A button-down that followed an Enter, held until `DragFiles` comes
    /// or the time passes, then injected.
    press: Option<(u8, Instant)>,
    /// Copies that ended before their `DragFiles` came, newest last: the
    /// file channel is a connection of its own.
    early: VecDeque<(u64, bool)>,
}

impl Drag {
    pub fn new(
        sink: SharedSink,
        host: impl Host + 'static,
        reply: Box<dyn Fn(Msg) + Send>,
    ) -> Drag {
        Drag {
            sink,
            host: Box::new(host),
            reply,
            active: None,
            waiting: None,
            after_enter: None,
            press: None,
            early: VecDeque::new(),
        }
    }

    #[cfg(test)]
    pub fn active(&self) -> bool {
        self.active.is_some()
    }

    /// Whether commands have to come through [`Drag::cmd`]; otherwise only
    /// an Enter does.
    pub fn busy(&self) -> bool {
        self.active.is_some() || self.press.is_some() || self.after_enter.is_some()
    }

    fn button(&self, button: u8, down: bool) {
        self.host.button(button, down);
    }

    /// Injects the held button-down, if any.
    fn let_press_go(&mut self) {
        if let Some((button, _)) = self.press.take() {
            self.button(button, true);
        }
    }

    /// Starts the sink's drag of the active one: `Err` calls it off.
    fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
        let r = lock(&self.sink).begin(paths);
        match (&r, self.active.as_mut()) {
            (Ok(()), Some(a)) => {
                a.begun = true;
                self.host
                    .log(format_args!("drag of copy {:016x} started", a.id));
            }
            (Err(e), Some(a)) => {
                let id = a.id;
                self.host
                    .log(format_args!("drag of copy {id:016x} refused: {e}"));
                self.active = None;
                (self.reply)(Msg::DragCancel { transfer_id: id });
            }
            _ => {}
        }
        r
    }

    /// `Msg::DragFiles`: copy `id` of `names` is on its way into `dir`
    /// (`None`: file copy is off here). The drag's button-down comes next,
    /// or came right before; it is injected before or after the sink's
    /// `begin` as [`DragSink::press_after_begin`] says.
    pub fn files(&mut self, id: u64, names: &[String], dir: Option<&Path>) {
        if self.active.is_some() {
            self.call_off(Why::Here, "a new drag came");
        }
        self.after_enter = None;
        let paths = match dir {
            Some(d) => paths_in(d, names),
            None => Err("file copy is off".into()),
        };
        let paths = match paths {
            Ok(p) => p,
            Err(e) => {
                self.host
                    .log(format_args!("drag of copy {id:016x} refused: {e}"));
                self.let_press_go();
                (self.reply)(Msg::DragCancel { transfer_id: id });
                return;
            }
        };
        self.active = Some(Active {
            id,
            begun: false,
            done: false,
            held: None,
        });
        let press = self.press.take().map(|(b, _)| b);
        let after = lock(&self.sink).press_after_begin();
        match (press, after) {
            (Some(button), true) => {
                let _ = self.begin(paths);
                self.button(button, true);
            }
            (Some(button), false) => {
                self.button(button, true);
                let _ = self.begin(paths);
            }
            (None, true) => {
                let _ = self.begin(paths);
            }
            (None, false) => self.waiting = Some(paths),
        }
        if self.active.is_none() {
            return;
        }
        if let Some(i) = self.early.iter().position(|(e, _)| *e == id) {
            let (_, ok) = self.early.remove(i).expect("found above");
            self.copied(id, ok);
        }
    }

    /// `Msg::DragCancel` from the server.
    pub fn server_cancel(&mut self, id: u64) {
        if self.active.is_some_and(|a| a.id == id) {
            self.call_off(Why::Quiet, "called off by the server");
        }
    }

    /// A command from the server on its way to the injector: returns it
    /// when it goes on now, `None` when the drag holds it back or injected
    /// it itself.
    pub fn cmd<C: Command>(&mut self, cmd: C, now: Instant) -> Option<C> {
        // Whatever comes after a held press goes after it.
        self.let_press_go();
        let after_enter = self.after_enter.take().filter(|t| now < *t);
        let input = cmd.input();
        if let Input::Enter = input {
            if self.active.is_some() {
                self.call_off(Why::Here, "the cursor entered again");
            }
            self.after_enter = Some(now + PRESS_WAIT);
            return Some(cmd);
        }
        let Some(mut a) = self.active else {
            if let (Input::Button { button, down: true }, Some(until)) = (input, after_enter) {
                self.press = Some((button, until));
                return None;
            }
            return Some(cmd);
        };
        match input {
            Input::Button { button, down: true } if !a.begun => {
                self.button(button, true);
                if let Some(paths) = self.waiting.take() {
                    let _ = self.begin(paths);
                }
                None
            }
            Input::Button { down: false, .. } if !a.begun => {
                // Its press never came: nothing to drop.
                self.call_off(Why::Here, "the button went up before the drag began");
                Some(cmd)
            }
            Input::Button {
                button,
                down: false,
            } if a.held.is_none() => {
                if a.done {
                    self.drop_now(button);
                    return None;
                }
                self.host.log(format_args!(
                    "drop of copy {:016x} waits for the files",
                    a.id
                ));
                a.held = Some((button, now + HOLD_TIMEOUT));
                self.active = Some(a);
                None
            }
            Input::Key {
                code: KEY_ESC,
                down: true,
            } => {
                self.call_off(Why::Here, "Escape");
                Some(cmd)
            }
            Input::Leave => {
                self.call_off(Why::Here, "the cursor left");
                Some(cmd)
            }
            Input::Disconnected => {
                self.call_off_as(
                    Why::Quiet,
                    "disconnected",
                    Tell::Held(Reason::ConnectionLost),
                );
                Some(cmd)
            }
            _ => Some(cmd),
        }
    }

    /// The file copy says how copy `id` ended. True when it is this drag's
    /// (it is then not put on the clipboard).
    pub fn finished(&mut self, f: &Finished) -> bool {
        let (id, ok) = match f {
            Finished::Received { id, .. } => (*id, true),
            Finished::ReceiveFailed { id, .. } => (*id, false),
            _ => return false,
        };
        if self.active.is_some_and(|a| a.id == id) {
            if let Finished::ReceiveFailed { why, .. } = f {
                self.host
                    .log(format_args!("files of the drag of copy {id:016x}: {why}"));
            }
            self.copied(id, ok);
            return true;
        }
        if self.early.len() == EARLY_MAX {
            self.early.pop_front();
        }
        self.early.push_back((id, ok));
        false
    }

    /// When [`Drag::tick`] has something to do.
    pub fn deadline(&self) -> Option<Instant> {
        let held = self.active.and_then(|a| a.held).map(|(_, t)| t);
        let press = self.press.map(|(_, t)| t);
        match (held, press) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Injects a held press whose `DragFiles` did not come, and calls the
    /// drag off when the drop waited too long.
    pub fn tick(&mut self, now: Instant) {
        if self.press.is_some_and(|(_, t)| now >= t) {
            self.let_press_go();
        }
        if self.after_enter.is_some_and(|t| now >= t) {
            self.after_enter = None;
        }
        if self
            .active
            .and_then(|a| a.held)
            .is_some_and(|(_, t)| now >= t)
        {
            let secs = HOLD_TIMEOUT.as_secs();
            self.call_off_as(
                Why::Here,
                &format!("the files took longer than {secs} s"),
                Tell::Always(Reason::Timeout { secs }),
            );
        }
    }

    /// The connection ends.
    pub fn close(&mut self) {
        self.let_press_go();
        self.after_enter = None;
        if self.active.is_some() {
            self.call_off_as(
                Why::Quiet,
                "the connection ended",
                Tell::Held(Reason::ConnectionLost),
            );
        }
    }

    fn copied(&mut self, id: u64, ok: bool) {
        let Some(mut a) = self.active.filter(|a| a.id == id) else {
            return;
        };
        if !ok {
            self.call_off_as(Why::Here, "the files did not come", Tell::Never);
            return;
        }
        match a.held {
            Some((button, _)) => self.drop_now(button),
            None => {
                a.done = true;
                self.active = Some(a);
            }
        }
    }

    fn drop_now(&mut self, button: u8) {
        let Some(a) = self.active.take() else {
            return;
        };
        self.host
            .log(format_args!("files of copy {:016x} in: dropping", a.id));
        self.button(button, false);
        lock(&self.sink).dropped();
    }

    fn call_off(&mut self, why: Why, reason: &str) {
        self.call_off_as(why, reason, Tell::Held(Reason::CalledOff));
    }

    fn call_off_as(&mut self, why: Why, reason: &str, tell: Tell) {
        let Some(a) = self.active.take() else {
            return;
        };
        self.waiting = None;
        self.host.log(format_args!(
            "drag of copy {:016x} called off: {reason}",
            a.id
        ));
        if let Some(why) = tell.reason(a.held.is_some()) {
            clip::files::report(&Notice::DragCalledOff { id: a.id, why });
        }
        if a.begun {
            lock(&self.sink).cancel();
        }
        if let Some((button, _)) = a.held {
            self.button(button, false);
        }
        if why == Why::Here {
            (self.reply)(Msg::DragCancel { transfer_id: a.id });
        }
    }
}

struct Shared {
    drag: Mutex<Drag>,
    /// `drag` has a drag going on: commands skip the lock otherwise.
    busy: AtomicBool,
    wake: Condvar,
    stop: AtomicBool,
}

impl Shared {
    fn with<R>(&self, f: impl FnOnce(&mut Drag) -> R) -> R {
        let mut d = lock(&self.drag);
        let r = f(&mut d);
        self.busy.store(d.busy(), Ordering::Release);
        drop(d);
        self.wake.notify_all();
        r
    }
}

/// [`Drag`] for the threads of one connection, with a thread of its own
/// for [`HOLD_TIMEOUT`].
pub struct DragCtl {
    shared: Arc<Shared>,
    timer: Option<JoinHandle<()>>,
}

impl DragCtl {
    pub fn start(drag: Drag) -> std::io::Result<DragCtl> {
        let shared = Arc::new(Shared {
            drag: Mutex::new(drag),
            busy: AtomicBool::new(false),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let timer = {
            let s = shared.clone();
            thread::Builder::new()
                .name("drag-timer".into())
                .spawn(move || timer_loop(&s))?
        };
        Ok(DragCtl {
            shared,
            timer: Some(timer),
        })
    }

    /// See [`Drag::cmd`]. Without a drag going on, and but for an Enter
    /// and what follows right after it: one atomic load.
    pub fn cmd<C: Command>(&self, cmd: C) -> Option<C> {
        self.cmd_at(cmd, Instant::now)
    }

    /// [`DragCtl::cmd`] with the clock passed in, read only on the slow
    /// path.
    fn cmd_at<C: Command>(&self, cmd: C, now: impl FnOnce() -> Instant) -> Option<C> {
        if !self.shared.busy.load(Ordering::Acquire) && !matches!(cmd.input(), Input::Enter) {
            return Some(cmd);
        }
        self.shared.with(|d| d.cmd(cmd, now()))
    }

    pub fn files(&self, id: u64, names: &[String], dir: Option<&Path>) {
        self.shared.with(|d| d.files(id, names, dir));
    }

    pub fn server_cancel(&self, id: u64) {
        self.shared.with(|d| d.server_cancel(id));
    }

    /// A handle for the file copy's watcher.
    pub fn watcher(&self) -> clip::files::Watcher {
        let s = Arc::downgrade(&self.shared);
        Box::new(move |f| s.upgrade().is_some_and(|s| s.with(|d| d.finished(f))))
    }
}

impl Drop for DragCtl {
    fn drop(&mut self) {
        self.shared.with(Drag::close);
        {
            let _d = lock(&self.shared.drag);
            self.shared.stop.store(true, Ordering::Release);
        }
        self.shared.wake.notify_all();
        if let Some(t) = self.timer.take() {
            let _ = t.join();
        }
    }
}

fn timer_loop(s: &Shared) {
    let mut d = lock(&s.drag);
    loop {
        if s.stop.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        match d.deadline() {
            Some(t) if now >= t => {
                d.tick(now);
                s.busy.store(d.busy(), Ordering::Release);
            }
            Some(t) => {
                d = s
                    .wake
                    .wait_timeout(d, t - now)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            None => d = s.wake.wait(d).unwrap_or_else(|e| e.into_inner()),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::Input as Cmd;
    use super::*;
    use proto::{BUTTON_LEFT, BUTTON_RIGHT};
    use std::fmt;
    use std::sync::mpsc::{self, Receiver, Sender};

    impl Host for Sender<Cmd> {
        fn button(&self, button: u8, down: bool) {
            let _ = self.send(Cmd::Button { button, down });
        }

        fn log(&self, args: fmt::Arguments<'_>) {
            eprintln!("{args}");
        }
    }

    /// What a fake sink was asked to do.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Call {
        Begin(Vec<PathBuf>),
        Cancel,
        Dropped,
    }

    /// Records its calls; refuses `begin` when `refuse` is set.
    #[derive(Clone, Default)]
    pub(crate) struct FakeSink {
        pub calls: Arc<Mutex<Vec<Call>>>,
        pub refuse: bool,
        pub press_after: bool,
    }

    impl DragSink for FakeSink {
        fn begin(&mut self, paths: Vec<PathBuf>) -> Result<(), String> {
            lock(&self.calls).push(Call::Begin(paths));
            if self.refuse {
                return Err("refused".into());
            }
            Ok(())
        }

        fn cancel(&mut self) {
            lock(&self.calls).push(Call::Cancel);
        }

        fn dropped(&mut self) {
            lock(&self.calls).push(Call::Dropped);
        }

        fn press_after_begin(&self) -> bool {
            self.press_after
        }
    }

    struct Rig {
        drag: Drag,
        calls: Arc<Mutex<Vec<Call>>>,
        injected: Receiver<Cmd>,
        replies: Receiver<Msg>,
    }

    fn rig_with(sink: FakeSink) -> Rig {
        let calls = sink.calls.clone();
        let (inject, injected) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        let reply_tx = Mutex::new(reply_tx);
        let drag = Drag::new(
            Arc::new(Mutex::new(Box::new(sink))),
            inject,
            Box::new(move |m| {
                let _ = lock(&reply_tx).send(m);
            }),
        );
        Rig {
            drag,
            calls,
            injected,
            replies,
        }
    }

    fn rig() -> Rig {
        rig_with(FakeSink::default())
    }

    fn dir() -> PathBuf {
        PathBuf::from("/in/000000000000002a")
    }

    fn names() -> Vec<String> {
        vec!["a.txt".into(), "folder".into()]
    }

    const UP: Cmd = Cmd::Button {
        button: BUTTON_LEFT,
        down: false,
    };
    const DOWN: Cmd = Cmd::Button {
        button: BUTTON_LEFT,
        down: true,
    };
    const ENTER: Cmd = Cmd::Enter;

    fn received(id: u64) -> Finished {
        Finished::Received {
            id,
            paths: Vec::new(),
        }
    }

    impl Rig {
        fn calls(&self) -> Vec<Call> {
            lock(&self.calls).clone()
        }

        fn injected(&self) -> Vec<Cmd> {
            self.injected.try_iter().collect()
        }

        fn replies(&self) -> Vec<Msg> {
            self.replies.try_iter().collect()
        }

        /// DragFiles then the press, as the server sends them: the press
        /// goes in before the sink begins.
        fn begin(&mut self) {
            self.drag.files(42, &names(), Some(&dir()));
            assert!(self.drag.active());
            assert_eq!(self.drag.cmd(DOWN, Instant::now()), None);
            assert_eq!(self.injected(), [DOWN]);
            assert_eq!(
                lock(&self.calls).last(),
                Some(&Call::Begin(vec![
                    dir().join("a.txt"),
                    dir().join("folder")
                ]))
            );
        }
    }

    #[test]
    fn the_button_up_waits_for_the_files_then_drops() {
        let mut r = rig();
        let now = Instant::now();
        r.begin();
        assert_eq!(
            r.calls(),
            [Call::Begin(vec![dir().join("a.txt"), dir().join("folder")])]
        );
        // Moves, keys and other buttons go on while the drag does.
        let key = Cmd::Key {
            code: 30,
            down: true,
        };
        assert_eq!(r.drag.cmd(key, now), Some(key));
        assert_eq!(r.drag.cmd(UP, now), None, "held back");
        assert!(r.injected().is_empty());
        assert_eq!(r.drag.deadline(), Some(now + HOLD_TIMEOUT));
        // Another copy ending changes nothing.
        assert!(!r.drag.finished(&received(7)));
        assert!(r.injected().is_empty());

        assert!(r.drag.finished(&received(42)), "taken off the clipboard");
        assert_eq!(r.injected(), [UP]);
        assert_eq!(r.calls().last(), Some(&Call::Dropped));
        assert!(!r.drag.active());
        assert!(r.replies().is_empty());
        // Back to passing everything on.
        assert_eq!(r.drag.cmd(UP, now), Some(UP));
    }

    #[test]
    fn files_in_before_the_button_up_drop_at_once() {
        let mut r = rig();
        r.begin();
        assert!(r.drag.finished(&received(42)));
        assert!(r.drag.active());
        assert!(r.injected().is_empty());
        let right_up = Cmd::Button {
            button: BUTTON_RIGHT,
            down: false,
        };
        assert_eq!(r.drag.cmd(right_up, Instant::now()), None);
        assert_eq!(r.injected(), [right_up], "injected by the drag");
        assert_eq!(r.calls().last(), Some(&Call::Dropped));
        assert!(!r.drag.active());
    }

    #[test]
    fn files_in_before_drag_files_came_are_matched() {
        let mut r = rig();
        assert!(!r.drag.finished(&received(42)));
        r.begin();
        assert_eq!(r.drag.cmd(UP, Instant::now()), None);
        assert_eq!(r.injected(), [UP]);
        assert!(!r.drag.active());
    }

    #[test]
    fn a_failed_copy_calls_the_drag_off_and_lets_the_button_go() {
        let mut r = rig();
        r.begin();
        assert_eq!(r.drag.cmd(UP, Instant::now()), None);
        assert!(r.drag.finished(&Finished::ReceiveFailed {
            id: 42,
            why: "SHA-256 does not match".into()
        }));
        assert_eq!(r.calls().last(), Some(&Call::Cancel));
        assert_eq!(r.injected(), [UP], "after the cancel");
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
        assert!(!r.drag.active());
    }

    #[test]
    fn escape_and_leave_call_the_drag_off() {
        let esc = Cmd::Key {
            code: KEY_ESC,
            down: true,
        };
        for (cmd, held) in [(esc, false), (Cmd::Leave, false), (Cmd::Leave, true)] {
            let mut r = rig();
            let now = Instant::now();
            r.begin();
            if held {
                assert_eq!(r.drag.cmd(UP, now), None);
            }
            assert_eq!(r.drag.cmd(cmd, now), Some(cmd), "passed on too");
            assert_eq!(r.calls().last(), Some(&Call::Cancel));
            let up: &[Cmd] = if held { &[UP] } else { &[] };
            assert_eq!(r.injected(), up);
            assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
            assert!(!r.drag.active());
            // The files coming later go to the clipboard as a copy.
            assert!(!r.drag.finished(&received(42)));
        }
    }

    #[test]
    fn the_drop_waits_no_longer_than_the_timeout() {
        let mut r = rig();
        let now = Instant::now();
        r.begin();
        r.drag.tick(now + HOLD_TIMEOUT * 2);
        assert!(r.drag.active(), "no timeout before the button-up");
        assert_eq!(r.drag.cmd(UP, now), None);
        r.drag.tick(now + HOLD_TIMEOUT - Duration::from_millis(1));
        assert!(r.drag.active());
        r.drag.tick(now + HOLD_TIMEOUT);
        assert!(!r.drag.active());
        assert_eq!(r.injected(), [UP]);
        assert_eq!(r.calls().last(), Some(&Call::Cancel));
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
    }

    #[test]
    fn the_server_or_the_end_of_the_connection_call_it_off_without_a_reply() {
        let mut r = rig();
        r.begin();
        r.drag.server_cancel(7);
        assert!(r.drag.active(), "another copy");
        assert_eq!(r.drag.cmd(UP, Instant::now()), None);
        r.drag.server_cancel(42);
        assert!(!r.drag.active());
        assert_eq!(r.injected(), [UP]);
        assert!(r.replies().is_empty());

        r.begin();
        assert_eq!(
            r.drag.cmd(Cmd::Disconnected, Instant::now()),
            Some(Cmd::Disconnected)
        );
        assert!(!r.drag.active());
        r.begin();
        r.drag.close();
        assert!(!r.drag.active());
        assert!(r.replies().is_empty());
    }

    #[test]
    fn coming_back_over_a_window_that_takes_files_drops_nothing() {
        // The files are in and the cursor is over a window that would take
        // them when the server's cursor comes back with the button held:
        // the server calls the drag off before that button goes up.
        let mut r = rig();
        let now = Instant::now();
        r.begin();
        assert!(r.drag.finished(&received(42)));
        r.drag.server_cancel(42);
        assert!(!r.drag.active());
        assert_eq!(r.drag.cmd(UP, now), Some(UP), "a plain button-up now");
        assert_eq!(r.drag.cmd(Cmd::Leave, now), Some(Cmd::Leave));
        assert_eq!(
            r.calls(),
            [
                Call::Begin(vec![dir().join("a.txt"), dir().join("folder")]),
                Call::Cancel
            ],
            "cancelled before the button-up, never dropped"
        );
        assert!(r.injected().is_empty(), "nothing held to let go");
        assert!(r.replies().is_empty());
    }

    #[test]
    fn a_refused_or_bad_drag_is_called_off_at_once() {
        let mut r = rig_with(FakeSink {
            refuse: true,
            ..FakeSink::default()
        });
        r.drag.files(42, &names(), Some(&dir()));
        assert!(r.drag.active(), "begins at the press");
        assert_eq!(r.drag.cmd(DOWN, Instant::now()), None);
        assert_eq!(r.injected(), [DOWN]);
        assert!(!r.drag.active());
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
        assert_eq!(r.drag.cmd(UP, Instant::now()), Some(UP));
        assert_eq!(r.calls().len(), 1, "no cancel without a begin");

        let mut r = rig();
        for bad in [
            vec!["../x".to_string()],
            vec!["a/b".into()],
            vec!["C:x".into()],
            Vec::new(),
        ] {
            r.drag.files(42, &bad, Some(&dir()));
            assert!(!r.drag.active(), "{bad:?}");
        }
        r.drag.files(42, &names(), None);
        assert!(!r.drag.active(), "file copy off");
        assert!(r.calls().is_empty(), "the sink never saw them");
        assert_eq!(r.replies().len(), 5);
    }

    #[test]
    fn a_sink_that_wants_the_press_on_its_window_begins_first() {
        let mut r = rig_with(FakeSink {
            press_after: true,
            ..FakeSink::default()
        });
        let now = Instant::now();
        assert_eq!(r.drag.cmd(ENTER, now), Some(ENTER));
        r.drag.files(42, &names(), Some(&dir()));
        assert!(matches!(r.calls()[..], [Call::Begin(_)]));
        assert_eq!(r.drag.cmd(DOWN, now), Some(DOWN), "after the begin");
        assert_eq!(r.drag.cmd(UP, now), None);
        assert!(r.drag.finished(&received(42)));
        assert_eq!(r.injected(), [UP]);
    }

    #[test]
    fn a_press_right_after_enter_waits_for_drag_files() {
        for after in [false, true] {
            let mut r = rig_with(FakeSink {
                press_after: after,
                ..FakeSink::default()
            });
            let now = Instant::now();
            assert_eq!(r.drag.cmd(ENTER, now), Some(ENTER));
            assert_eq!(r.drag.cmd(DOWN, now), None, "held");
            assert_eq!(r.drag.deadline(), Some(now + PRESS_WAIT));
            assert!(r.injected().is_empty());
            r.drag.files(42, &names(), Some(&dir()));
            assert_eq!(r.injected(), [DOWN]);
            assert!(matches!(r.calls()[..], [Call::Begin(_)]));
            // Which went first is told apart by a sink that records both.
            assert!(r.drag.active());
        }
    }

    #[test]
    fn a_press_after_enter_without_drag_files_goes_in_order_or_in_time() {
        let mut r = rig();
        let now = Instant::now();
        r.drag.cmd(ENTER, now);
        assert_eq!(r.drag.cmd(DOWN, now), None);
        r.drag.tick(now + PRESS_WAIT - Duration::from_millis(1));
        assert!(r.injected().is_empty());
        r.drag.tick(now + PRESS_WAIT);
        assert_eq!(r.injected(), [DOWN]);
        assert!(!r.drag.busy());

        // Anything after it goes after it.
        r.drag.cmd(ENTER, now);
        assert_eq!(r.drag.cmd(DOWN, now), None);
        assert_eq!(r.drag.cmd(UP, now), Some(UP));
        assert_eq!(r.injected(), [DOWN]);

        // A press later than that is not held.
        r.drag.cmd(ENTER, now);
        assert_eq!(r.drag.cmd(DOWN, now + PRESS_WAIT), Some(DOWN));
        assert!(r.calls().is_empty());
    }

    /// Says whether the press was injected when `begin` ran.
    struct OrderSink {
        injected: Arc<Mutex<Receiver<Cmd>>>,
        press_after: bool,
        pressed_at_begin: Arc<Mutex<Option<bool>>>,
    }

    impl DragSink for OrderSink {
        fn begin(&mut self, _paths: Vec<PathBuf>) -> Result<(), String> {
            let pressed = lock(&self.injected).try_iter().any(|c| c == DOWN);
            *lock(&self.pressed_at_begin) = Some(pressed);
            Ok(())
        }

        fn cancel(&mut self) {}

        fn press_after_begin(&self) -> bool {
            self.press_after
        }
    }

    #[test]
    fn the_press_goes_in_before_or_after_begin_as_the_sink_asks() {
        // (press after begin, press held after Enter before DragFiles)
        for (after, early) in [(false, false), (false, true), (true, false), (true, true)] {
            let (inject, injected) = mpsc::channel();
            let injected = Arc::new(Mutex::new(injected));
            let pressed_at_begin = Arc::new(Mutex::new(None));
            let sink = OrderSink {
                injected: injected.clone(),
                press_after: after,
                pressed_at_begin: pressed_at_begin.clone(),
            };
            let mut d = Drag::new(
                Arc::new(Mutex::new(Box::new(sink))),
                inject,
                Box::new(|_| {}),
            );
            let now = Instant::now();
            assert_eq!(d.cmd(ENTER, now), Some(ENTER));
            if early {
                assert_eq!(d.cmd(DOWN, now), None);
            }
            d.files(42, &names(), Some(&dir()));
            if !early {
                let passed = d.cmd(DOWN, now);
                // The core passes it on itself when it goes after begin.
                if after {
                    assert_eq!(passed, Some(DOWN));
                } else {
                    assert_eq!(passed, None);
                }
            }
            assert_eq!(
                *lock(&pressed_at_begin),
                Some(!after),
                "press after begin {after}, early {early}"
            );
        }
    }

    #[test]
    fn a_new_drag_replaces_one_going_on() {
        let mut r = rig();
        r.begin();
        r.drag.files(43, &names(), Some(&dir()));
        assert!(r.drag.active());
        assert_eq!(r.replies(), [Msg::DragCancel { transfer_id: 42 }]);
        assert!(!r.drag.finished(&received(42)));
        assert!(r.drag.finished(&received(43)));
    }

    /// How long the test waits for the timer thread to act: only a bound
    /// against hanging, it acts as soon as it gets the CPU.
    const THREAD_WAIT: Duration = Duration::from_secs(60);

    #[test]
    fn the_controller_holds_the_button_up_across_threads_and_times_out() {
        let sink = FakeSink::default();
        let calls = sink.calls.clone();
        let (inject, injected) = mpsc::channel();
        let (reply_tx, replies) = mpsc::channel();
        let reply_tx = Mutex::new(reply_tx);
        let ctl = DragCtl::start(Drag::new(
            Arc::new(Mutex::new(Box::new(sink))),
            inject,
            Box::new(move |m| {
                let _ = lock(&reply_tx).send(m);
            }),
        ))
        .unwrap();
        assert_eq!(ctl.cmd(UP), Some(UP), "no drag: passed on");
        ctl.files(42, &names(), Some(&dir()));
        assert_eq!(ctl.cmd(DOWN), None);
        assert_eq!(injected.try_recv().unwrap(), DOWN);
        assert_eq!(ctl.cmd(UP), None);
        let watcher = ctl.watcher();
        let t = thread::spawn(move || watcher(&received(42)));
        assert!(t.join().unwrap());
        // The watcher injected it before it returned.
        assert_eq!(injected.try_recv().unwrap(), UP);
        assert_eq!(lock(&calls).last(), Some(&Call::Dropped));

        // The timer thread calls a drop off that waits too long: wound back
        // here by putting the deadline in the past.
        ctl.files(43, &names(), Some(&dir()));
        assert_eq!(ctl.cmd(DOWN), None);
        assert_eq!(injected.try_recv().unwrap(), DOWN);
        assert_eq!(ctl.cmd(UP), None);
        ctl.shared.with(|d| {
            if let Some(a) = &mut d.active {
                a.held = Some((BUTTON_LEFT, Instant::now()));
            }
        });
        assert_eq!(injected.recv_timeout(THREAD_WAIT).unwrap(), UP);
        assert_eq!(
            replies.recv_timeout(THREAD_WAIT).unwrap(),
            Msg::DragCancel { transfer_id: 43 }
        );
        // The timer thread clears `busy` after the reply, still holding the
        // lock: taking it here waits for that.
        drop(lock(&ctl.shared.drag));
        assert!(!ctl.shared.busy.load(Ordering::Acquire));

        // A press right after an Enter is let go by the timer thread. Both
        // carry the same time so the press counts as right after the Enter
        // however long this thread is kept off the CPU between them.
        let now = Instant::now();
        assert_eq!(ctl.cmd_at(ENTER, || now), Some(ENTER));
        assert_eq!(ctl.cmd_at(DOWN, || now), None);
        assert_eq!(injected.recv_timeout(THREAD_WAIT).unwrap(), DOWN);

        // Dropping it in the middle of a drag calls it off quietly.
        ctl.files(44, &names(), Some(&dir()));
        assert_eq!(ctl.cmd(DOWN), None);
        drop(ctl);
        assert_eq!(lock(&calls).last(), Some(&Call::Cancel));
        assert!(replies.try_recv().is_err());
    }

    #[test]
    fn only_a_drop_left_waiting_or_timed_out_is_told() {
        let lost = Reason::ConnectionLost;
        assert_eq!(Tell::Held(lost.clone()).reason(true), Some(lost.clone()));
        assert_eq!(
            Tell::Held(lost).reason(false),
            None,
            "moved away before the drop"
        );
        let late = Reason::Timeout { secs: 60 };
        assert_eq!(Tell::Always(late.clone()).reason(false), Some(late));
        assert_eq!(Tell::Never.reason(true), None, "the file copy tells it");
    }
}
