//! Files dragged from the server onto this screen: the drag sink of this
//! system, and the injector and log the drag core ([`dnd::sink::Drag`])
//! works through.

use std::cell::Cell;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use dnd::sink::{Command, DragSink, Holder, Host, Input, Lease, Remove};

use crate::drag_out::OwnDrags;
use crate::inject::{Cmd, CmdSender, DirectMotion, Order, Pos, lock_order, queue_commands};
use proto::Spot;

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Refuses every drag; the server is told it is off.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct NoSink;

impl DragSink for NoSink {
    fn begin(&mut self, _paths: Vec<PathBuf>) -> Result<(), String> {
        Err("dropping dragged files is not supported on this system yet".into())
    }

    fn cancel(&mut self) {}
}

/// The drag sink of this system, opened once per [`crate::session::serve`];
/// `cmds` puts in what the sink asks for itself.
pub(crate) fn open_sink(cmds: &CmdSender) -> Box<dyn DragSink> {
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let _ = cmds;
    #[cfg(windows)]
    {
        Box::new(dnd::WinSink::new(|args| log(args.to_string())))
    }
    #[cfg(target_os = "linux")]
    {
        if crate::x11::x11_session() {
            Box::new(dnd::sink_x11::X11Sink::new(|args| log(args.to_string())))
        } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            let (cmds, at_rest) = (cmds.clone(), cmds.clone());
            Box::new(dnd::sink_wayland::WaylandSink::repressing(
                |args| log(args.to_string()),
                Arc::new(move |button, down| Host::button(&cmds, button, down)),
                Arc::new(move || {
                    let _ = at_rest.send(Cmd::Stir);
                }),
            ))
        } else {
            Box::new(NoSink)
        }
    }
    #[cfg(target_os = "macos")]
    {
        let cmds = cmds.clone();
        Box::new(dnd::sink_mac::MacDragSink::stirring(
            |args| log(args.to_string()),
            move || {
                let _ = cmds.send(Cmd::Stir);
            },
        ))
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Box::new(NoSink)
    }
}

/// Removes the copies of the drags from the server once the drag core is
/// done with them (see `dnd::sink`), and logs it.
pub(crate) fn remover() -> Remove {
    Arc::new(|id, dir| {
        log(format!(
            "copy {id:016x} of a drag from the server removed once nothing reads it"
        ));
        dnd::sink::remove_later(dir);
    })
}

impl Command for Cmd {
    fn input(&self) -> Input {
        match *self {
            Cmd::Enter { .. } => Input::Enter,
            Cmd::Button { button, down } => Input::Button { button, down },
            Cmd::Key { code, down } => Input::Key { code, down },
            Cmd::Leave => Input::Leave,
            Cmd::Kept => Input::Passed,
            Cmd::Disconnected | Cmd::Lost => Input::Disconnected,
            Cmd::Motion { .. }
            | Cmd::Wheel { .. }
            | Cmd::Turn
            | Cmd::Helped(_)
            | Cmd::LookAgain
            | Cmd::Doubted
            | Cmd::Stir
            | Cmd::Beside { .. }
            | Cmd::HoldsKey { .. }
            | Cmd::HoldsButton { .. }
            | Cmd::LetGo { .. }
            | Cmd::Word { .. }
            | Cmd::Ago(_) => Input::Other,
        }
    }

    fn with_button(self, button: u8) -> Cmd {
        match self {
            Cmd::Button { down, .. } => Cmd::Button { button, down },
            other => other,
        }
    }
}

impl Host for CmdSender {
    fn button(&self, button: u8, down: bool) {
        let _ = self.send(Cmd::Button { button, down });
    }

    fn log(&self, args: fmt::Arguments<'_>) {
        log(args.to_string());
    }
}

/// The drags from the server of one connection, counted for
/// `proto::HelperNote::DragDone`.
#[derive(Default)]
pub(crate) struct DragCount {
    came: AtomicU32,
    over: AtomicU32,
}

impl DragCount {
    /// The last drag that is over, counted from 1; 0 before any.
    pub fn over(&self) -> u32 {
        self.over.load(Ordering::Acquire)
    }

    /// The last drag that came, counted from 1; 0 before any.
    pub fn came(&self) -> u32 {
        self.came.load(Ordering::Acquire)
    }
}

/// The host of the drag core of one connection: the injector, and the
/// drags out that must not take the core's drags for the user's.
pub(crate) struct DragHost {
    pub cmds: CmdSender,
    pub own: OwnDrags,
    pub count: Arc<DragCount>,
    pub direct: Option<Arc<dyn DirectMotion>>,
    pub order: Arc<Mutex<Order>>,
    /// The cursor was put where a button held back was made, and is to go
    /// back.
    pub moved: Cell<bool>,
}

impl DragHost {
    /// Puts in what `decide` queues, at once for the motions beside it.
    fn put(&self, decide: &mut dyn FnMut(&mut Order, &mut Vec<Cmd>)) {
        let mut now = Vec::new();
        match &self.direct {
            Some(d) => d.commands(&self.order, &self.cmds, &mut now, decide),
            None => queue_commands(&self.order, &self.cmds, &mut now, decide),
        };
    }
}

impl Host for DragHost {
    fn button(&self, button: u8, down: bool) {
        self.cmds.button(button, down);
    }

    fn place(&self) -> Option<Spot> {
        lock_order(&self.order).at().map(Spot::from)
    }

    /// Where the user made it, for a drop or a click to land there.
    fn late_button(&self, button: u8, down: bool, at: Option<Spot>) {
        self.put(&mut |o, now| {
            let at = at.map(Pos::from);
            if self.moved.get() || o.at() != at {
                now.extend(at.map(Cmd::Motion));
                self.moved.set(self.moved.get() || at.is_some());
            }
            now.push(Cmd::Button { button, down });
        });
    }

    /// On Windows the drop goes where the button-up is put in, wherever the
    /// cursor is by then.
    fn leaves_after_drop(&self) -> bool {
        cfg!(windows)
    }

    fn late_over(&self) {
        if self.moved.take() {
            self.put(&mut |o, now| now.extend(o.at().map(Cmd::Motion)));
        }
    }

    fn leave(&self) {
        // Queued with `order` locked, as the control thread does.
        let mut o = lock_order(&self.order);
        o.crossed();
        let _ = self.cmds.send(Cmd::Leave);
    }

    fn holder(&self, holder: Holder) {
        self.own.held_with(holder);
    }

    fn log(&self, args: fmt::Arguments<'_>) {
        self.cmds.log(args);
    }

    fn lease(&self, id: u64) -> Lease {
        self.own.lease(id)
    }

    fn drag_lease(&self, id: u64) -> Lease {
        let lease = self.lease(id);
        let count = self.count.clone();
        let n = count.came.fetch_add(1, Ordering::AcqRel) + 1;
        Lease::new(Box::new(move || {
            drop(lease);
            count.over.fetch_max(n, Ordering::AcqRel);
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{BUTTON_LEFT, BUTTON_RIGHT};

    #[test]
    fn commands_map_to_what_the_drag_core_looks_at_and_back() {
        let cases = [
            (Cmd::Enter { x: 0, y: 9 }, Input::Enter),
            (Cmd::Motion(crate::inject::Pos::new(3, 4)), Input::Other),
            (Cmd::Leave, Input::Leave),
            (
                Cmd::Key {
                    code: 1,
                    down: true,
                },
                Input::Key {
                    code: 1,
                    down: true,
                },
            ),
            (
                Cmd::Key {
                    code: 30,
                    down: false,
                },
                Input::Key {
                    code: 30,
                    down: false,
                },
            ),
            (
                Cmd::Button {
                    button: BUTTON_LEFT,
                    down: true,
                },
                Input::Button {
                    button: BUTTON_LEFT,
                    down: true,
                },
            ),
            (
                Cmd::Button {
                    button: BUTTON_RIGHT,
                    down: false,
                },
                Input::Button {
                    button: BUTTON_RIGHT,
                    down: false,
                },
            ),
            (Cmd::Wheel { dx: 0, dy: 120 }, Input::Other),
            (Cmd::Kept, Input::Passed),
            (Cmd::Disconnected, Input::Disconnected),
        ];
        for (cmd, input) in cases {
            assert_eq!(cmd.input(), input, "{cmd:?}");
        }

        // And the buttons the core puts in go to the injector as commands.
        let (tx, rx) = std::sync::mpsc::channel();
        let sender = CmdSender::from(tx);
        sender.button(BUTTON_RIGHT, true);
        sender.button(BUTTON_LEFT, false);
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                Cmd::Button {
                    button: BUTTON_RIGHT,
                    down: true,
                },
                Cmd::Button {
                    button: BUTTON_LEFT,
                    down: false,
                },
            ]
        );
    }

    #[test]
    fn a_button_put_in_late_goes_in_where_it_was_made_and_the_cursor_back() {
        let (tx, rx) = std::sync::mpsc::channel();
        let order: Arc<Mutex<Order>> = Arc::default();
        let nothing = crate::drag_out::System {
            source: Box::new(|| None),
            monitors: Box::new(Vec::new),
            sink_dirs: Box::new(|_| Vec::new()),
            local: Box::new(|| None),
        };
        let out = crate::drag_out::DragOut::new(nothing, Box::new(|_| {}));
        let host = DragHost {
            cmds: tx.into(),
            own: out.own_drags(),
            count: Arc::default(),
            direct: None,
            order: order.clone(),
            moved: Cell::default(),
        };
        let button = |button, down| Cmd::Button { button, down };
        let motion = |x| Cmd::Motion(Pos::new(x, 0));
        let made = |b, down, x| {
            let at = Spot {
                x,
                y: 0,
                frac: (0, 0),
            };
            let mut o = order.lock().unwrap();
            o.before_button((b, down, 1), at, 0, &[], &mut Vec::new());
            o.after_button(&mut Vec::new());
            drop(o);
            let place = host.place();
            assert_eq!(place, Some(at));
            place
        };
        let got = || rx.try_iter().collect::<Vec<_>>();
        assert_eq!(host.place(), None);
        host.late_button(BUTTON_LEFT, false, None);
        host.late_over();
        assert_eq!(got(), [button(BUTTON_LEFT, false)], "not known where");

        let up = made(BUTTON_LEFT, false, 20);
        host.late_button(BUTTON_LEFT, false, up);
        host.late_over();
        assert_eq!(got(), [button(BUTTON_LEFT, false)], "the cursor is there");

        let right = made(BUTTON_RIGHT, true, 300);
        let right_up = made(BUTTON_RIGHT, false, 310);
        let down = made(BUTTON_LEFT, true, 500);
        let again = made(BUTTON_LEFT, false, 510);
        // The cursor goes on by motions.
        let on = proto::Motion {
            seq: 1,
            index: 1,
            t_us: 0,
            x: 800,
            y: 0,
            frac: (0, 0),
            held: false,
            count: 1,
        };
        let mut path = Vec::new();
        order.lock().unwrap().moved(&[on], &mut path);
        assert_eq!(path, [Pos::new(800, 0)]);
        host.late_button(BUTTON_LEFT, false, up);
        host.late_button(BUTTON_RIGHT, true, right);
        host.late_button(BUTTON_RIGHT, false, right_up);
        host.late_button(BUTTON_LEFT, true, down);
        host.late_button(BUTTON_LEFT, false, again);
        host.late_over();
        host.late_over();
        assert_eq!(
            got(),
            [
                motion(20),
                button(BUTTON_LEFT, false),
                motion(300),
                button(BUTTON_RIGHT, true),
                motion(310),
                button(BUTTON_RIGHT, false),
                motion(500),
                button(BUTTON_LEFT, true),
                motion(510),
                button(BUTTON_LEFT, false),
                motion(800),
            ]
        );
    }
}
