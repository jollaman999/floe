//! Files dragged from this screen onto another one.
//!
//! The server sends `Msg::DragEdges` with the sides of this screen that lead
//! to another screen. A [`DragSource`] (one per side, so its reports tell the
//! side) watches the border there while a button is down. When a drag of
//! files from another program reaches it, `Msg::DragOver` tells the server
//! the side and the names; an empty list when the drag leaves. When the
//! cursor crosses, the server sends `Msg::DragSend`: the files go out on the
//! file channel as that copy, and the drag here is called off, since its
//! button-up (sent next by the server) must not drop it on any window here.
//!
//! The drag this client's own sink started (files coming from the server,
//! `Msg::DragFiles`) is not reported.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use dnd::source::{CursorState, DragSource, Edge, OnFiles, names_of};
use dnd::{Rect, Side};
use proto::Msg;

use crate::cliplink::ClipLink;

/// The sides in `DragEdges` bit order (and `DragOver` numbers).
const SIDES: [Side; 4] = [Side::Left, Side::Right, Side::Top, Side::Bottom];
/// Folders of the sink's drags kept to tell them apart.
const SINK_DIRS_MAX: usize = 4;

fn log(msg: impl AsRef<str>) {
    eprintln!("{} client: {}", crate::APP, msg.as_ref());
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The number of `side` in `DragEdges` and `DragOver`.
fn number(side: Side) -> u8 {
    match side {
        Side::Left => 0,
        Side::Right => 1,
        Side::Top => 2,
        Side::Bottom => 3,
    }
}

/// Whether `n` lies against `m` on `side` of `m`, sharing part of that border.
fn against(side: Side, m: &Rect, n: &Rect) -> bool {
    let rows = n.top < m.bottom && m.top < n.bottom;
    let columns = n.left < m.right && m.left < n.right;
    match side {
        Side::Left => n.right == m.left && rows,
        Side::Right => n.left == m.right && rows,
        Side::Top => n.bottom == m.top && columns,
        Side::Bottom => n.top == m.bottom && columns,
    }
}

/// The edges to watch for the sides in `sides` (`DragEdges` bits) on a
/// desktop of `monitors`, numbered as the source numbers them: on each side,
/// every monitor with no other monitor against it there, where the cursor
/// stops when pushed past that side; the whole desktop when the monitors are
/// not known.
fn edges(sides: u8, monitors: &[Rect]) -> Vec<Edge> {
    let mut out = Vec::new();
    for (bit, side) in SIDES.into_iter().enumerate() {
        if sides & (1 << bit) == 0 {
            continue;
        }
        if monitors.is_empty() {
            out.push(Edge {
                side,
                server_monitor: None,
            });
            continue;
        }
        for (i, m) in monitors.iter().enumerate() {
            if m.width() <= 0 || m.height() <= 0 {
                continue;
            }
            if !monitors.iter().any(|n| against(side, m, n)) {
                out.push(Edge {
                    side,
                    server_monitor: Some(i),
                });
            }
        }
    }
    out
}

/// What the drag needs from the file copy.
pub(crate) trait Outbox {
    /// Sends the files at `paths` as copy `id`; false when they cannot go
    /// (file copy is off or has no channel).
    fn send_as(&self, id: u64, paths: Vec<PathBuf>) -> bool;

    /// Where copy `id` from the server is received; `None` when file copy
    /// is off.
    fn dir_of(&self, id: u64) -> Option<PathBuf>;
}

impl Outbox for Option<&ClipLink> {
    fn send_as(&self, id: u64, paths: Vec<PathBuf>) -> bool {
        match self.and_then(ClipLink::files) {
            Some(f) => f.send_as(id, paths),
            None => false,
        }
    }

    fn dir_of(&self, id: u64) -> Option<PathBuf> {
        self.and_then(ClipLink::files).map(|f| f.dir_of(id))
    }
}

/// How this system watches for drags.
pub(crate) struct System {
    /// A new, unstarted source; `None` when this system has none.
    pub source: Box<dyn Fn() -> Option<Box<dyn DragSource>> + Send>,
    /// The monitors, in the order [`Edge::server_monitor`] numbers them.
    pub monitors: Box<dyn Fn() -> Vec<Rect> + Send>,
}

/// The drag source of this system.
pub(crate) fn system() -> System {
    #[cfg(windows)]
    {
        System {
            source: Box::new(|| {
                Some(Box::new(dnd::WinSource::new(|args| log(args.to_string())))
                    as Box<dyn DragSource>)
            }),
            monitors: Box::new(dnd::WinSource::monitors),
        }
    }
    #[cfg(not(windows))]
    {
        System {
            source: Box::new(|| None),
            monitors: Box::new(Vec::new),
        }
    }
}

/// What the sources report into, on their threads.
#[derive(Default)]
struct Seen {
    /// The file drag over a border now: its side and local paths.
    over: Option<(Side, Vec<PathBuf>)>,
    /// The folders the sink's drags carry their files from, newest last.
    sink_dirs: VecDeque<PathBuf>,
    /// The cursor is not on this screen.
    away: bool,
    /// How many times the cursor left this screen.
    crossings: u64,
}

struct Shared {
    seen: Mutex<Seen>,
    /// To the server.
    send: Box<dyn Fn(Msg) + Send + Sync>,
}

impl CursorState for Shared {
    fn away(&self) -> bool {
        lock(&self.seen).away
    }

    fn crossings(&self) -> u64 {
        lock(&self.seen).crossings
    }
}

impl Shared {
    /// The source on `side` reports the drag over it (`paths` empty: gone).
    /// Sent with the lock held, so reports of two sides go out in order.
    fn report(&self, side: Side, paths: Vec<PathBuf>) {
        let mut seen = lock(&self.seen);
        if !paths.is_empty()
            && seen
                .sink_dirs
                .iter()
                .any(|d| paths.iter().all(|p| p.starts_with(d)))
        {
            log(format!(
                "file drag at the {side} border is the one from the server: not reported"
            ));
            return;
        }
        let names = names_of(&paths);
        if names.is_empty() {
            if seen.over.as_ref().is_some_and(|(s, _)| *s == side) {
                seen.over = None;
                log(format!("file drag left the {side} border"));
                (self.send)(Msg::DragOver {
                    side: number(side),
                    names,
                });
            }
            return;
        }
        log(format!(
            "file drag of {} item(s) at the {side} border",
            names.len()
        ));
        seen.over = Some((side, paths));
        (self.send)(Msg::DragOver {
            side: number(side),
            names,
        });
    }
}

/// The drags out of this screen for one connection; see the module comment.
/// Its sources stop when it is dropped.
pub(crate) struct DragOut {
    system: System,
    shared: Arc<Shared>,
    /// The running sources, one per side.
    sources: Vec<(Side, Box<dyn DragSource>)>,
    /// The edges they watch.
    edges: Vec<Edge>,
    /// The side whose drag crossed, until the source is told it is over.
    crossed: Option<Side>,
    /// This system has no source; logged once.
    no_source: bool,
}

impl DragOut {
    /// `send` takes messages to the server; it may be called on any thread.
    pub fn new(system: System, send: Box<dyn Fn(Msg) + Send + Sync>) -> DragOut {
        DragOut {
            system,
            shared: Arc::new(Shared {
                seen: Mutex::new(Seen {
                    away: true,
                    ..Seen::default()
                }),
                send,
            }),
            sources: Vec::new(),
            edges: Vec::new(),
            crossed: None,
            no_source: false,
        }
    }

    /// A control message from the server, in order: true when it was for
    /// the drags out only. `files` sends the files of a drag that crossed.
    pub fn msg(&mut self, msg: &Msg, files: &dyn Outbox) -> bool {
        match msg {
            Msg::DragEdges { sides } => {
                self.watch(*sides);
                true
            }
            Msg::DragSend { transfer_id } => {
                self.send(*transfer_id, files);
                true
            }
            Msg::DragFiles { transfer_id, .. } => {
                if let Some(dir) = files.dir_of(*transfer_id) {
                    let mut seen = lock(&self.shared.seen);
                    if seen.sink_dirs.len() == SINK_DIRS_MAX {
                        seen.sink_dirs.pop_front();
                    }
                    seen.sink_dirs.push_back(dir);
                }
                false
            }
            Msg::Enter { .. } => {
                lock(&self.shared.seen).away = false;
                self.end_crossed();
                false
            }
            Msg::Leave => {
                let mut seen = lock(&self.shared.seen);
                seen.away = true;
                seen.crossings += 1;
                false
            }
            _ => false,
        }
    }

    /// Watches the borders on `sides`, in place of the ones before.
    fn watch(&mut self, sides: u8) {
        let edges = edges(sides, &(self.system.monitors)());
        if edges == self.edges {
            return;
        }
        self.stop();
        if edges.is_empty() {
            log("file drag out: no side of this screen leads to another screen");
            return;
        }
        let mut watching = Vec::new();
        for side in SIDES {
            let mine: Vec<Edge> = edges.iter().copied().filter(|e| e.side == side).collect();
            if mine.is_empty() {
                continue;
            }
            let Some(mut source) = (self.system.source)() else {
                if !self.no_source {
                    log("file drag out is not supported on this system yet");
                    self.no_source = true;
                }
                break;
            };
            let report = {
                let shared = self.shared.clone();
                Box::new(move |paths: Vec<PathBuf>| shared.report(side, paths))
            };
            let n = mine.len();
            match source.start(mine, OnFiles::new(report, self.shared.clone())) {
                Ok(()) => {
                    watching.push(format!("{side} ({n})"));
                    self.sources.push((side, source));
                }
                Err(e) => log(format!("file drag out at the {side} border is off: {e}")),
            }
        }
        if !watching.is_empty() {
            log(format!(
                "file drag out: watching the borders {}",
                watching.join(", ")
            ));
        }
        self.edges = edges;
    }

    /// `Msg::DragSend`: the drag over a border crossed as copy `id`.
    fn send(&mut self, id: u64, files: &dyn Outbox) {
        let over = lock(&self.shared.seen).over.take();
        let Some((side, paths)) = over else {
            log(format!(
                "file drag crossed as copy {id:016x}, but none is over a border here: called off"
            ));
            (self.shared.send)(Msg::DragCancel { transfer_id: id });
            return;
        };
        let n = paths.len();
        if files.send_as(id, paths) {
            log(format!(
                "file drag crossed the {side} border: sending {n} item(s) as copy {id:016x}"
            ));
        } else {
            log(format!(
                "file drag crossed the {side} border, but file copy is off or has no \
                 channel: called off copy {id:016x}"
            ));
            (self.shared.send)(Msg::DragCancel { transfer_id: id });
        }
        // The cursor is on the other screen either way: the drag here ends.
        self.end_crossed();
        if let Some((_, s)) = self.sources.iter_mut().find(|(s, _)| *s == side) {
            s.crossed();
            self.crossed = Some(side);
        }
    }

    /// Tells the source of the drag that crossed that it is over.
    fn end_crossed(&mut self) {
        let Some(side) = self.crossed.take() else {
            return;
        };
        if let Some((_, s)) = self.sources.iter_mut().find(|(s, _)| *s == side) {
            s.end_drag();
        }
    }

    /// Stops the sources; a drag reported over a border is gone with them.
    fn stop(&mut self) {
        self.end_crossed();
        for (_, mut s) in self.sources.drain(..) {
            s.stop();
        }
        self.edges.clear();
        let mut seen = lock(&self.shared.seen);
        if let Some((side, _)) = seen.over.take() {
            (self.shared.send)(Msg::DragOver {
                side: number(side),
                names: Vec::new(),
            });
        }
    }
}

impl Drop for DragOut {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MON: Rect = Rect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    const RIGHT_MON: Rect = Rect {
        left: 1920,
        top: -180,
        right: 4480,
        bottom: 1260,
    };

    fn edge(side: Side, m: Option<usize>) -> Edge {
        Edge {
            side,
            server_monitor: m,
        }
    }

    #[test]
    fn each_side_gets_the_monitors_with_nothing_against_them_there() {
        assert_eq!(
            edges(0b1111, &[MON]),
            vec![
                edge(Side::Left, Some(0)),
                edge(Side::Right, Some(0)),
                edge(Side::Top, Some(0)),
                edge(Side::Bottom, Some(0)),
            ]
        );
        assert_eq!(
            edges(0b1111, &[RIGHT_MON, MON]),
            vec![
                edge(Side::Left, Some(1)),
                edge(Side::Right, Some(0)),
                edge(Side::Top, Some(0)),
                edge(Side::Top, Some(1)),
                edge(Side::Bottom, Some(0)),
                edge(Side::Bottom, Some(1)),
            ]
        );
        // Stacked: the lower one is against the upper one on its top.
        let below = Rect {
            top: 1080,
            bottom: 2160,
            ..MON
        };
        assert_eq!(
            edges(0b1100, &[MON, below]),
            vec![edge(Side::Top, Some(0)), edge(Side::Bottom, Some(1))]
        );
        assert_eq!(edges(0b0010, &[]), vec![edge(Side::Right, None)]);
        assert!(edges(0, &[MON]).is_empty());
    }

    #[derive(Debug, Clone, PartialEq)]
    enum Call {
        Start(Vec<Edge>),
        Crossed,
        EndDrag,
        Stop,
    }

    /// What the fake sources were told, one entry per source made.
    #[derive(Default)]
    struct Made {
        calls: Vec<Vec<Call>>,
        on_files: Vec<Option<Arc<OnFiles>>>,
    }

    struct FakeSource {
        n: usize,
        made: Arc<Mutex<Made>>,
    }

    impl DragSource for FakeSource {
        fn start(&mut self, edges: Vec<Edge>, on_files: OnFiles) -> Result<(), String> {
            let mut made = lock(&self.made);
            made.calls[self.n].push(Call::Start(edges));
            made.on_files[self.n] = Some(Arc::new(on_files));
            Ok(())
        }

        fn crossed(&mut self) {
            lock(&self.made).calls[self.n].push(Call::Crossed);
        }

        fn end_drag(&mut self) {
            lock(&self.made).calls[self.n].push(Call::EndDrag);
        }

        fn stop(&mut self) {
            lock(&self.made).calls[self.n].push(Call::Stop);
        }
    }

    #[derive(Default)]
    struct FakeFiles {
        refuse: bool,
        sent: Mutex<Vec<(u64, Vec<PathBuf>)>>,
    }

    impl Outbox for FakeFiles {
        fn send_as(&self, id: u64, paths: Vec<PathBuf>) -> bool {
            if self.refuse {
                return false;
            }
            lock(&self.sent).push((id, paths));
            true
        }

        fn dir_of(&self, id: u64) -> Option<PathBuf> {
            Some(PathBuf::from(format!("/incoming/{id:x}")))
        }
    }

    struct Rig {
        out: DragOut,
        made: Arc<Mutex<Made>>,
        to_server: Arc<Mutex<Vec<Msg>>>,
        files: FakeFiles,
    }

    fn rig_with(has_source: bool, monitors: Vec<Rect>) -> Rig {
        let made: Arc<Mutex<Made>> = Arc::default();
        let to_server: Arc<Mutex<Vec<Msg>>> = Arc::default();
        let system = System {
            source: {
                let made = made.clone();
                Box::new(move || {
                    if !has_source {
                        return None;
                    }
                    let mut m = lock(&made);
                    m.calls.push(Vec::new());
                    m.on_files.push(None);
                    Some(Box::new(FakeSource {
                        n: m.calls.len() - 1,
                        made: made.clone(),
                    }) as Box<dyn DragSource>)
                })
            },
            monitors: Box::new(move || monitors.clone()),
        };
        let out = {
            let to_server = to_server.clone();
            DragOut::new(system, Box::new(move |m| lock(&to_server).push(m)))
        };
        Rig {
            out,
            made,
            to_server,
            files: FakeFiles::default(),
        }
    }

    fn rig() -> Rig {
        rig_with(true, vec![MON])
    }

    impl Rig {
        fn msg(&mut self, m: Msg) -> bool {
            self.out.msg(&m, &self.files)
        }

        /// Source number `n` reports `paths`, as from its thread.
        fn report(&self, n: usize, paths: &[&str]) {
            let on = lock(&self.made).on_files[n].clone().expect("started");
            on(paths.iter().map(PathBuf::from).collect());
        }

        fn calls(&self, n: usize) -> Vec<Call> {
            lock(&self.made).calls[n].clone()
        }

        fn sources(&self) -> usize {
            lock(&self.made).calls.len()
        }

        fn to_server(&self) -> Vec<Msg> {
            std::mem::take(&mut *lock(&self.to_server))
        }

        fn away(&self) -> (bool, u64) {
            let on = lock(&self.made).on_files[0].clone().expect("started");
            (on.away(), on.crossings())
        }
    }

    fn over(side: u8, names: &[&str]) -> Msg {
        Msg::DragOver {
            side,
            names: names.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn drag_edges_start_a_source_for_each_side_and_again_only_on_a_change() {
        let mut r = rig();
        assert!(r.msg(Msg::DragEdges { sides: 0b0101 }));
        assert_eq!(r.sources(), 2);
        assert_eq!(
            r.calls(0),
            vec![Call::Start(vec![edge(Side::Left, Some(0))])]
        );
        assert_eq!(
            r.calls(1),
            vec![Call::Start(vec![edge(Side::Top, Some(0))])]
        );

        assert!(r.msg(Msg::DragEdges { sides: 0b0101 }));
        assert_eq!(r.sources(), 2, "the same sides: kept");

        assert!(r.msg(Msg::DragEdges { sides: 0b0010 }));
        assert_eq!(r.calls(0).last(), Some(&Call::Stop));
        assert_eq!(r.calls(1).last(), Some(&Call::Stop));
        assert_eq!(
            r.calls(2),
            vec![Call::Start(vec![edge(Side::Right, Some(0))])]
        );

        assert!(r.msg(Msg::DragEdges { sides: 0 }));
        assert_eq!(r.calls(2).last(), Some(&Call::Stop));
        assert_eq!(r.sources(), 3);
        assert!(r.to_server().is_empty());

        assert!(!r.msg(Msg::Ping { t_us: 1 }), "not for the drag");
    }

    #[test]
    fn a_drag_over_a_border_goes_to_the_server_with_its_side() {
        let mut r = rig();
        r.msg(Msg::DragEdges { sides: 0b1010 });
        r.report(0, &["/home/u/a.txt", "/home/u/Dir", "/tmp/A.TXT"]);
        assert_eq!(r.to_server(), vec![over(1, &["a.txt", "Dir"])]);

        // Gone from another side than the one it is at: nothing.
        r.report(1, &[]);
        assert!(r.to_server().is_empty());
        r.report(0, &[]);
        assert_eq!(r.to_server(), vec![over(1, &[])]);
        r.report(0, &[]);
        assert!(r.to_server().is_empty(), "told once");

        r.report(1, &["/x/b"]);
        assert_eq!(r.to_server(), vec![over(3, &["b"])]);
        // The borders change under the drag: it is gone with them.
        r.msg(Msg::DragEdges { sides: 0b0001 });
        assert_eq!(r.to_server(), vec![over(3, &[])]);
    }

    #[test]
    fn drag_send_sends_the_files_as_that_copy_and_ends_the_drag_here() {
        let mut r = rig();
        r.msg(Msg::DragEdges { sides: 0b0011 });
        r.report(1, &["/d/a", "/d/b"]);
        r.to_server();
        assert!(r.msg(Msg::DragSend { transfer_id: 7 }));
        assert_eq!(
            *lock(&r.files.sent),
            vec![(7, vec![PathBuf::from("/d/a"), PathBuf::from("/d/b")])]
        );
        assert_eq!(r.calls(1).last(), Some(&Call::Crossed));
        assert!(!r.calls(0).contains(&Call::Crossed), "only the drag's side");
        assert!(r.to_server().is_empty(), "no call-off");

        // The button-up and Leave follow; coming back tells the source once.
        assert!(!r.msg(Msg::Leave));
        assert!(!r.msg(Msg::Enter { x: 0, y: 0 }));
        assert_eq!(r.calls(1).last(), Some(&Call::EndDrag));
        r.msg(Msg::Enter { x: 0, y: 0 });
        let ends = r.calls(1).iter().filter(|c| **c == Call::EndDrag).count();
        assert_eq!(ends, 1);

        // That drag is used up: another DragSend has nothing to send.
        r.msg(Msg::DragSend { transfer_id: 8 });
        assert_eq!(r.to_server(), vec![Msg::DragCancel { transfer_id: 8 }]);
        assert_eq!(lock(&r.files.sent).len(), 1);
    }

    #[test]
    fn files_that_cannot_go_call_the_copy_off_and_still_end_the_drag() {
        let mut r = rig();
        r.files.refuse = true;
        r.msg(Msg::DragEdges { sides: 0b0001 });
        r.report(0, &["/d/a"]);
        r.to_server();
        r.msg(Msg::DragSend { transfer_id: 9 });
        assert_eq!(r.to_server(), vec![Msg::DragCancel { transfer_id: 9 }]);
        assert_eq!(r.calls(0).last(), Some(&Call::Crossed));
    }

    #[test]
    fn the_drag_the_sink_started_is_not_reported() {
        let mut r = rig();
        r.msg(Msg::DragEdges { sides: 0b0001 });
        let names = vec!["a".to_string()];
        assert!(
            !r.msg(Msg::DragFiles {
                transfer_id: 0x2a,
                names
            }),
            "the sink still gets it"
        );
        let dir = r.files.dir_of(0x2a).unwrap();
        let inside = dir.join("a");
        r.report(0, &[inside.to_str().unwrap()]);
        r.report(0, &[]);
        assert!(r.to_server().is_empty());

        r.report(0, &["/home/u/a"]);
        assert_eq!(r.to_server(), vec![over(0, &["a"])]);
    }

    #[test]
    fn the_sources_learn_when_the_cursor_leaves_this_screen() {
        let mut r = rig();
        r.msg(Msg::DragEdges { sides: 0b0001 });
        assert_eq!(r.away(), (true, 0), "not entered yet");
        r.msg(Msg::Enter { x: 5, y: 5 });
        assert_eq!(r.away(), (false, 0));
        r.msg(Msg::Leave);
        assert_eq!(r.away(), (true, 1));
    }

    #[test]
    fn without_a_source_drags_out_are_off_and_a_crossing_is_called_off() {
        let mut r = rig_with(false, Vec::new());
        assert!(r.msg(Msg::DragEdges { sides: 0b1111 }));
        assert_eq!(r.sources(), 0);
        assert!(r.msg(Msg::DragSend { transfer_id: 3 }));
        assert_eq!(r.to_server(), vec![Msg::DragCancel { transfer_id: 3 }]);
        assert!(lock(&r.files.sent).is_empty());
    }

    #[test]
    fn dropping_it_stops_the_sources() {
        let mut r = rig();
        r.msg(Msg::DragEdges { sides: 0b0001 });
        let made = r.made.clone();
        drop(r.out);
        assert_eq!(lock(&made).calls[0].last(), Some(&Call::Stop));
    }
}
