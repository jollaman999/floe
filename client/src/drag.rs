//! Files dragged from the server onto this screen: the drag sink of this
//! system, and the injector and log the drag core ([`dnd::sink::Drag`])
//! works through.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use dnd::sink::{Command, DragSink, Host, Input, Lease, Remove};

use crate::drag_out::OwnDrags;
use crate::inject::{Cmd, CmdSender};

fn log(msg: impl AsRef<str>) {
    eprintln!("{} client: {}", crate::APP, msg.as_ref());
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
    #[cfg(not(target_os = "linux"))]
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
            let cmds = cmds.clone();
            Box::new(dnd::sink_wayland::WaylandSink::repressing(
                |args| log(args.to_string()),
                Arc::new(move |button| {
                    for down in [false, true] {
                        Host::button(&cmds, button, down);
                    }
                }),
            ))
        } else {
            Box::new(NoSink)
        }
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(dnd::sink_mac::MacDragSink::new(
            |args| log(args.to_string()),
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
            Cmd::Disconnected | Cmd::Kept => Input::Disconnected,
            Cmd::Motion { .. }
            | Cmd::Wheel { .. }
            | Cmd::Turn
            | Cmd::Helped(_)
            | Cmd::Beside { .. }
            | Cmd::HoldsKey { .. }
            | Cmd::HoldsButton { .. } => Input::Other,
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
}

/// The host of the drag core of one connection: the injector, and the
/// drags out that must not take the core's drags for the user's.
pub(crate) struct DragHost {
    pub cmds: CmdSender,
    pub own: OwnDrags,
    pub count: Arc<DragCount>,
}

impl Host for DragHost {
    fn button(&self, button: u8, down: bool) {
        self.cmds.button(button, down);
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
}
