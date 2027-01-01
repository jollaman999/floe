//! Linux server in an X11 session (Xfce and other X11 desktops): input capture
//! through XInput 2 raw events and core grabs.
//!
//! While local, XInput 2 raw motion on the root window says that the mouse
//! moved; when that motion may have brought it onto a monitor border, the
//! pointer is looked up (`QueryPointer`) and checked against the client side
//! edges (see `Spare`). Raw button events keep track of buttons held
//! locally, so a drag does not cross over. Raw events are read on a second
//! connection: the X server sends none to the client that holds a core grab,
//! and they are wanted while grabbed too. On entering, the pointer and the
//! keyboard are grabbed, the cursor is hidden and held in the middle of the
//! monitor it entered from, and the moves are the raw (unaccelerated) motion
//! values, as Raw Input gives them on Windows. Buttons, wheel (buttons 4 to 7)
//! and keys come from the grab; an X key code is the evdev code plus 8. The
//! raw events of the buttons say where among the moves each was (see
//! `ButtonOrder`).
//! Leaving lets go of the grabs and puts the cursor just inside the edge it
//! left by.
//!
//! A file manager dragging files holds the pointer grab for the whole drag,
//! so a file drag that crosses (see `dnd::source_x11`) cannot be grabbed: then the
//! capture goes remote without the pointer grab. Raw motion, raw buttons and
//! (when the keyboard cannot be grabbed either) raw keys drive the client,
//! and every move puts the cursor back on the edge it crossed, over Floe's
//! drop target strip, which declines the drop when the button goes up.
//!
//! A file drag that comes back from a client with its button held is
//! dropped here by the server sink (`dnd::sink_x11`): the capture hands it
//! `Out::SinkStart` and `Out::SinkUp`, Escape pressed here (seen in the raw
//! keys) and the cursor leaving again call its drag off. The sink's drag
//! holds the pointer grab, so a cursor that leaves with its button still
//! held goes remote without the pointer grab as above until the button is
//! up.
//!
//! Raw keys say which keys are down while local, for crossing only while
//! some are held. The hotkey to the next screen is grabbed on the root window
//! (`XGrabKey`), so the window in front does not get it, and is taken from
//! that grab; where another program has it, from the raw keys.
//!
//! A pointer that reports where it is rather than how far it moved (the
//! tablet of a virtual machine) has its raw values turned into moves (see
//! `Absolute`).
//!
//! The capture thread sleeps in `poll` on both connections and on a [`Wake`]
//! that stopping it uses; it wakes on a timer only for a while after input.
//!
//! The clipboard is shared through the `CLIPBOARD` selection (text, HTML and
//! PNG; see `clip::x11`).

use std::cell::Cell;
use std::collections::VecDeque;
use std::os::fd::AsFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clip::{ClipError, Clipboard};
use proto::status::Status;
use proto::wake::Wake;
use proto::{
    BUTTON_BACK, BUTTON_FORWARD, BUTTON_LEFT, BUTTON_MIDDLE, BUTTON_RIGHT, Combo, Msg, SUBPIXELS,
};
use rustix::event::{PollFd, PollFlags, Timespec};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::Event as XEvent;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use crate::edge::Rect;
use crate::engine::{Engine, KEY_ESC, Out};
use crate::layout::{self, Root};
use crate::mac_logic::{desktop, monitor_at, source_size};
use crate::pointer;
use crate::{
    Capture, CaptureParams, Event, MotionOut, ServerConfig, ServerError, SinkSlot, serve,
    start_time,
};

const HOUSEKEEPING_EVERY: Duration = Duration::from_secs(1);
/// How far the hidden cursor may drift from where it is held before it is
/// put back, in pixels along either axis.
const DRIFT: i32 = 64;
/// How long after a failed grab the edges are not looked at.
const GRAB_RETRY: Duration = Duration::from_secs(1);
/// Longest wait for the sink's drag to let go of the pointer it holds, for a
/// crossing to grab it.
const SINK_LETS_GO: Duration = Duration::from_millis(200);
/// X key codes are evdev key codes plus this.
const KEYCODE_OFFSET: u8 = 8;
const NOTCH: i32 = proto::WHEEL_DELTA;
/// `XIAllDevices`.
const ALL_DEVICES: u16 = 0;
/// `XIAllMasterDevices`.
const ALL_MASTER_DEVICES: u16 = 1;
/// Caps Lock and Num Lock (Mod2) on or off, in the modifier bits.
const LOCKS: [u16; 4] = [0, 0x02, 0x10, 0x12];
/// How many X errors are logged before the rest are only counted.
const ERRORS_LOGGED: u64 = 10;

/// Whether this process runs in an X11 session rather than a Wayland one:
/// `XDG_SESSION_TYPE` says x11, or there is an X display and no Wayland one.
pub(crate) fn x11_session() -> bool {
    let var = |name| std::env::var(name).ok();
    is_x11(
        var("XDG_SESSION_TYPE").as_deref(),
        var("WAYLAND_DISPLAY").as_deref(),
        var("DISPLAY").as_deref(),
    )
}

fn is_x11(session_type: Option<&str>, wayland: Option<&str>, display: Option<&str>) -> bool {
    let set = |v: Option<&str>| v.is_some_and(|v| !v.is_empty());
    session_type == Some("x11") || (!set(wayland) && set(display))
}

/// Runs the server until a fatal error or a quit request. Blocks.
pub(crate) fn run(
    cfg: ServerConfig,
    watch: Arc<layout::Watch>,
    status: Arc<Status>,
) -> Result<(), ServerError> {
    start_time();
    // Before listening: a missing display or extension ends the server here.
    let x = X::connect().map_err(ServerError::Capture)?;
    log!("X11 session: input capture through XInput 2 and grabs");
    log_monitors(&x.monitors());
    drop(x);
    let Some((listener, udp)) = crate::bind_ports(cfg.listen, &status)? else {
        return Ok(());
    };
    log!("listening on {} (tcp+udp)", listener.local_addr()?);
    serve(
        listener,
        udp,
        &cfg,
        watch,
        status,
        start_capture,
        open_clipboard,
    )
}

fn open_clipboard() -> Result<Box<dyn Clipboard + Send>, ClipError> {
    Ok(Box::new(clip::x11::X11Clipboard::new()?))
}

/// The XTEST pointer device: its events are put in by clients (the sink's
/// buttons among them), not by a mouse.
fn xtest_pointer(raw: &RustConnection) -> Option<u16> {
    let reply = raw.xinput_xi_query_device(ALL_DEVICES).ok()?.reply().ok()?;
    reply
        .infos
        .iter()
        .find(|d| {
            d.type_ == xinput::DeviceType::SLAVE_POINTER && d.name.ends_with(b"XTEST pointer")
        })
        .map(|d| d.deviceid)
}

/// The X connections and what the capture uses of them.
struct X {
    /// Grabs, pointer queries and warps; the grabbed input arrives here.
    conn: RustConnection,
    /// Raw events. The X server does not send them to the client holding a
    /// core grab, so they come on a connection of their own.
    raw: RustConnection,
    root: xproto::Window,
    randr: bool,
    xfixes: bool,
    /// An empty cursor, shown while the pointer is grabbed.
    blank: xproto::Cursor,
    /// The XTEST pointer, through which the sink puts its buttons in.
    xtest_pointer: Option<u16>,
    /// The number of the last [`X::warp`] on `conn`.
    warped: Cell<u64>,
    /// The number of the event last read from `conn`: that of the last
    /// request the X server had done when it sent the event.
    read: Cell<u64>,
}

impl X {
    /// Connects twice to the display in `DISPLAY` and checks for XInput 2.2.
    fn connect() -> Result<X, String> {
        let open =
            || RustConnection::connect(None).map_err(|e| format!("cannot open the X display: {e}"));
        let (conn, screen_num) = open()?;
        let (raw, _) = open()?;
        let root = conn.setup().roots[screen_num].root;
        let xi = raw
            .extension_information(xinput::X11_EXTENSION_NAME)
            .map_err(|e| format!("X connection: {e}"))?
            .is_some();
        // 2.1 and later get raw events while another client grabs.
        let version = if xi {
            raw.xinput_xi_query_version(2, 2)
                .ok()
                .and_then(|c| c.reply().ok())
                .map(|v| (v.major_version, v.minor_version))
        } else {
            None
        };
        if !version.is_some_and(|v| v >= (2, 2)) {
            return Err(format!(
                "the X server has no XInput 2.2 (found {version:?}), which the input capture needs"
            ));
        }
        let randr = conn
            .randr_query_version(1, 5)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|v| (v.major_version, v.minor_version) >= (1, 5));
        let xfixes = conn
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|v| v.major_version >= 4);
        let blank = blank_cursor(&conn, root).map_err(|e| format!("X connection: {e}"))?;
        let xtest_pointer = xtest_pointer(&raw);
        Ok(X {
            conn,
            raw,
            root,
            randr,
            xfixes,
            blank,
            xtest_pointer,
            warped: Cell::new(0),
            read: Cell::new(0),
        })
    }

    /// Asks for raw motion, buttons and keys from every master device, and for key
    /// releases that are not sent for auto repeat.
    fn select_input(&self) -> Result<(), String> {
        // Raw keys are used while local, and while remote without the grabs.
        let mask = xinput::XIEventMask::RAW_MOTION
            | xinput::XIEventMask::RAW_BUTTON_PRESS
            | xinput::XIEventMask::RAW_BUTTON_RELEASE
            | xinput::XIEventMask::RAW_KEY_PRESS
            | xinput::XIEventMask::RAW_KEY_RELEASE;
        // Which devices there are, and what their axes are, may change.
        let devices = xinput::XIEventMask::HIERARCHY | xinput::XIEventMask::DEVICE_CHANGED;
        self.raw
            .xinput_xi_select_events(
                self.root,
                &[
                    xinput::EventMask {
                        deviceid: ALL_MASTER_DEVICES,
                        mask: vec![mask],
                    },
                    xinput::EventMask {
                        deviceid: ALL_DEVICES,
                        mask: vec![devices],
                    },
                ],
            )
            .map_err(|e| e.to_string())?
            .check()
            .map_err(|e| format!("selecting XInput 2 raw events: {e}"))?;
        let detectable = self
            .conn
            .xkb_use_extension(1, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .filter(|r| r.supported)
            .and_then(|_| {
                let flag = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
                let none = xkb::BoolCtrl::from(0u32);
                self.conn
                    .xkb_per_client_flags(
                        xkb::ID::USE_CORE_KBD.into(),
                        flag,
                        flag,
                        none,
                        none,
                        none,
                    )
                    .ok()?
                    .reply()
                    .ok()
            })
            .is_some_and(|r| {
                r.supported & xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT != 0u32.into()
            });
        if !detectable {
            log!("no detectable auto repeat: a held key reaches the client as repeated presses");
        }
        Ok(())
    }

    /// The pointers whose x and y are positions, with the range of each.
    fn absolute_devices(&self) -> Vec<(u16, Axes)> {
        let Ok(Ok(reply)) = self
            .raw
            .xinput_xi_query_device(ALL_DEVICES)
            .map(|c| c.reply())
        else {
            return Vec::new();
        };
        reply
            .infos
            .iter()
            .filter(|d| {
                matches!(
                    d.type_,
                    xinput::DeviceType::SLAVE_POINTER | xinput::DeviceType::FLOATING_SLAVE
                )
            })
            .filter_map(|d| {
                let axes: Vec<_> = d
                    .classes
                    .iter()
                    .filter_map(|c| c.data.as_valuator())
                    .map(|v| (v.number, v.mode, fp(v.min), fp(v.max)))
                    .collect();
                Some((d.deviceid, position_axes(&axes)?))
            })
            .collect()
    }

    /// The RandR monitors, or the root window when there are none.
    fn monitors(&self) -> Vec<Rect> {
        let mut out = Vec::new();
        if self.randr
            && let Ok(Ok(m)) = randr::get_monitors(&self.conn, self.root, true).map(|c| c.reply())
        {
            out.extend(m.monitors.iter().map(|m| Rect {
                left: i32::from(m.x),
                top: i32::from(m.y),
                right: i32::from(m.x) + i32::from(m.width),
                bottom: i32::from(m.y) + i32::from(m.height),
            }));
        }
        out.retain(|r| r.width() > 0 && r.height() > 0);
        if out.is_empty()
            && let Ok(Ok(g)) = self.conn.get_geometry(self.root).map(|c| c.reply())
        {
            out.push(Rect {
                left: 0,
                top: 0,
                right: i32::from(g.width),
                bottom: i32::from(g.height),
            });
        }
        out
    }

    fn pointer(&self) -> Result<(i32, i32), String> {
        let p = self
            .conn
            .query_pointer(self.root)
            .map_err(|e| e.to_string())?
            .reply()
            .map_err(|e| e.to_string())?;
        Ok((i32::from(p.root_x), i32::from(p.root_y)))
    }

    /// Has the raw events of all input so far here to be read.
    fn settle(&self) -> Result<(), String> {
        settle_on(&self.raw)
    }

    /// Whether the key `keycode` is Escape in the X server's keymap, which
    /// may have it on another key than the one so labelled.
    fn is_escape(&self, keycode: u8) -> bool {
        const XK_ESCAPE: u32 = 0xff1b;
        self.conn
            .get_keyboard_mapping(keycode, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|m| m.keysyms.first() == Some(&XK_ESCAPE))
    }

    /// The core buttons 1 to 5 held now (bit n for button n).
    fn buttons(&self) -> u32 {
        let Ok(Ok(p)) = self.conn.query_pointer(self.root).map(|c| c.reply()) else {
            return 0;
        };
        let mask = u32::from(u16::from(p.mask));
        (1..=5)
            .filter(|n| mask & (1 << (7 + n)) != 0)
            .fold(0, |acc, n| acc | (1 << n))
    }

    fn warp(&self, (x, y): (i32, i32)) {
        let c = |v: i32| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        let asked = self
            .conn
            .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, c(x), c(y));
        if let Ok(asked) = asked {
            self.warped.set(asked.sequence_number());
        }
    }

    /// Whether the event last read from `conn` was sent before the X server
    /// did the last [`X::warp`]: the pointer is no longer where it says.
    fn read_before_warp(&self) -> bool {
        self.read.get() < self.warped.get()
    }

    /// Grabs the pointer and the keyboard, hides the cursor and puts it at
    /// `at`. On failure nothing stays grabbed.
    fn grab(&self, at: (i32, i32)) -> Result<(), GrabError> {
        let mask = xproto::EventMask::BUTTON_PRESS
            | xproto::EventMask::BUTTON_RELEASE
            | xproto::EventMask::POINTER_MOTION;
        let pointer = self
            .conn
            .grab_pointer(
                false,
                self.root,
                mask,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
                x11rb::NONE,
                self.blank,
                x11rb::CURRENT_TIME,
            )
            .map_err(|e| GrabError::Other(e.to_string()))?
            .reply()
            .map_err(|e| GrabError::Other(e.to_string()))?
            .status;
        if pointer != xproto::GrabStatus::SUCCESS {
            return Err(GrabError::Pointer(pointer));
        }
        if let Err(e) = self.grab_keyboard() {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            let _ = self.conn.flush();
            return Err(GrabError::Other(e));
        }
        self.warp(at);
        if self.xfixes {
            let _ = self.conn.xfixes_hide_cursor(self.root);
        }
        let _ = self.conn.flush();
        Ok(())
    }

    /// Grabs the keyboard alone.
    fn grab_keyboard(&self) -> Result<(), String> {
        let keyboard = self
            .conn
            .grab_keyboard(
                false,
                self.root,
                x11rb::CURRENT_TIME,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
            )
            .map_err(|e| e.to_string())
            .and_then(|c| c.reply().map_err(|e| e.to_string()))
            .map(|r| r.status);
        match keyboard {
            Ok(s) if s == xproto::GrabStatus::SUCCESS => Ok(()),
            Ok(s) => Err(format!("the keyboard: {s:?}")),
            Err(e) => Err(format!("the keyboard: {e}")),
        }
    }

    /// The keys down now, bit `n` for the evdev code `n` below 128.
    fn keys_down(&self) -> Option<u128> {
        let keys = self.conn.query_keymap().ok()?.reply().ok()?.keys;
        // A bit for each X key code, from the lowest bit of the first byte.
        const FIRST: usize = KEYCODE_OFFSET as usize / 8;
        let codes: [u8; 16] = keys.get(FIRST..FIRST + 16)?.try_into().ok()?;
        Some(u128::from_le_bytes(codes))
    }

    /// The modifier bits the server's keymap gives the keys of `keys.mods`.
    fn modifier_mask(&self, keys: Combo) -> Option<u16> {
        let map = self.conn.get_modifier_mapping().ok()?.reply().ok()?;
        let per = usize::from(map.keycodes_per_modifier()).max(1);
        // Shift, Lock, Control, Mod1 to Mod5, `per` key codes each.
        let mut mask = 0;
        for (kind, pair) in crate::engine::MODIFIERS {
            if !keys.mods.has(kind) {
                continue;
            }
            let bit = map.keycodes.chunks(per).position(|row| {
                pair.iter()
                    .any(|k| row.contains(&(*k as u8 + KEYCODE_OFFSET)))
            })?;
            mask |= 1 << bit;
        }
        Some(mask)
    }

    /// Grabs the key of the hotkey `keys` on the root window, whatever Caps
    /// Lock and Num Lock are. False when not all of it could be, as another
    /// program has it.
    fn grab_hotkey(&self, keys: Combo) -> bool {
        let (Some(key), Some(mask)) = (keys.key, self.modifier_mask(keys)) else {
            return false;
        };
        let grabs: Vec<_> = LOCKS
            .iter()
            .map(|locks| {
                self.conn.grab_key(
                    false,
                    self.root,
                    xproto::ModMask::from(mask | locks),
                    key as u8 + KEYCODE_OFFSET,
                    xproto::GrabMode::ASYNC,
                    xproto::GrabMode::ASYNC,
                )
            })
            .collect();
        // Every one is waited for: an error left would come as an event.
        let mut all = true;
        for grab in grabs {
            all &= grab.is_ok_and(|g| g.check().is_ok());
        }
        all
    }

    fn let_go_of_hotkey(&self, key: u32) {
        let _ = self
            .conn
            .ungrab_key(key as u8 + KEYCODE_OFFSET, self.root, xproto::ModMask::ANY);
        let _ = self.conn.flush();
    }

    /// Hides the cursor and puts it at `at`, with no pointer grab: for a
    /// file drag whose file manager holds the pointer. Grabs the keyboard
    /// when it can; true when it did.
    fn hold_ungrabbed(&self, at: (i32, i32)) -> bool {
        let keyboard = self.grab_keyboard().is_ok();
        self.warp(at);
        if self.xfixes {
            let _ = self.conn.xfixes_hide_cursor(self.root);
        }
        let _ = self.conn.flush();
        keyboard
    }

    /// Watches the window at `at` for the pointer being let go of (see
    /// [`Watch`]). Floe's strip stays on top as long as it is there: a file
    /// manager told of the button only now looks for what it drops on.
    fn watch_pointer(
        &self,
        watch: &mut Watch,
        at: (i32, i32),
    ) -> Result<(), x11rb::errors::ReplyOrIdError> {
        self.unwatch_pointer(watch);
        let (x, y) = (at.0 as i16, at.1 as i16);
        let there = self
            .conn
            .translate_coordinates(self.root, self.root, x, y)?;
        let strip = there.reply()?.child;
        let mask = xproto::EventMask::ENTER_WINDOW | xproto::EventMask::STRUCTURE_NOTIFY;
        let aux = xproto::ChangeWindowAttributesAux::new().event_mask(mask);
        // Looked at once it is watched, or its going away would be missed.
        if strip != x11rb::NONE
            && self
                .conn
                .change_window_attributes(strip, &aux)?
                .check()
                .is_ok()
        {
            (watch.under, watch.own) = (Some(strip), false);
            let is = self.conn.get_window_attributes(strip)?.reply();
            if is.is_ok_and(|a| {
                a.class == xproto::WindowClass::INPUT_ONLY
                    && a.map_state == xproto::MapState::VIEWABLE
            }) {
                return Ok(());
            }
            self.unwatch_pointer(watch);
        }
        let own = self.conn.generate_id()?;
        let aux = xproto::CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(mask);
        let only = xproto::WindowClass::INPUT_ONLY;
        self.conn
            .create_window(0, own, self.root, x, y, 1, 1, 0, only, 0, &aux)?
            .check()?;
        (watch.under, watch.own) = (Some(own), true);
        self.conn.map_window(own)?.check()?;
        Ok(())
    }

    fn unwatch_pointer(&self, watch: &mut Watch) {
        let Some(w) = watch.under.take() else {
            return;
        };
        if watch.own {
            let _ = self.conn.destroy_window(w).map(|c| c.ignore_error());
        } else {
            self.select(w, xproto::EventMask::NO_EVENT);
        }
    }

    fn unwatch(&self, watch: &mut Watch) {
        self.unwatch_pointer(watch);
        self.unwatch_keyboard(watch);
        let _ = self.conn.flush();
    }

    /// Watches the window with the focus for the keyboard being let go of.
    fn watch_keyboard(&self, watch: &mut Watch) -> Result<(), String> {
        self.unwatch_keyboard(watch);
        let asked = self.conn.get_input_focus().map_err(|e| e.to_string())?;
        let focus = asked.reply().map_err(|e| e.to_string())?.focus;
        let pointer_root = u32::from(xproto::InputFocus::POINTER_ROOT);
        let w = match focus {
            x11rb::NONE => self.root,
            w if w == pointer_root => self.root,
            w => w,
        };
        self.select(w, xproto::EventMask::FOCUS_CHANGE);
        watch.focus = Some(w);
        Ok(())
    }

    fn unwatch_keyboard(&self, watch: &mut Watch) {
        if let Some(w) = watch.focus.take() {
            self.select(w, xproto::EventMask::NO_EVENT);
        }
    }

    /// Asks for `events` of the window `w` of another program, which may be
    /// gone.
    fn select(&self, w: xproto::Window, events: xproto::EventMask) {
        let aux = xproto::ChangeWindowAttributesAux::new().event_mask(events);
        let asked = self.conn.change_window_attributes(w, &aux);
        let _ = asked.map(|c| c.ignore_error());
    }

    /// Lets go of the grabs, shows the cursor and puts it at `to`. Waits
    /// until the X server has done so: when the capture stops, the connection
    /// closes next, and requests still unread then are dropped.
    fn release(&self, to: (i32, i32)) {
        let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
        if self.xfixes {
            let _ = self.conn.xfixes_show_cursor(self.root);
        }
        self.warp(to);
        let _ = self.conn.get_input_focus().map(|c| c.reply());
    }
}

/// Has the events the X server sent on `conn` so far here to be read.
fn settle_on(conn: &RustConnection) -> Result<(), String> {
    let asked = conn.get_input_focus().map_err(|e| e.to_string())?;
    asked.reply().map_err(|e| e.to_string())?;
    Ok(())
}

/// A 1x1 cursor with nothing drawn.
fn blank_cursor(
    conn: &RustConnection,
    root: xproto::Window,
) -> Result<xproto::Cursor, Box<dyn std::error::Error>> {
    let pixmap = conn.generate_id()?;
    conn.create_pixmap(1, pixmap, root, 1, 1)?;
    let gc = conn.generate_id()?;
    conn.create_gc(
        gc,
        pixmap,
        &xproto::CreateGCAux::new().foreground(0).background(0),
    )?;
    conn.poly_fill_rectangle(
        pixmap,
        gc,
        &[xproto::Rectangle {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }],
    )?;
    let cursor = conn.generate_id()?;
    conn.create_cursor(cursor, pixmap, pixmap, 0, 0, 0, 0, 0, 0, 0, 0)?;
    conn.free_gc(gc)?;
    conn.free_pixmap(pixmap)?;
    Ok(cursor)
}

fn log_monitors(monitors: &[Rect]) {
    for (i, r) in monitors.iter().enumerate() {
        log!(
            "monitor {i}: ({}, {}) {}x{}",
            r.left,
            r.top,
            r.width(),
            r.height()
        );
    }
}

/// What a core button press while grabbed is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Press {
    Button(u8),
    /// A wheel notch in the protocol's units (positive dy = up, dx = right).
    Wheel(i32, i32),
}

/// X pointer button numbers: 1 left, 2 middle, 3 right, 4 to 7 the wheel
/// (up, down, left, right), 8 back, 9 forward.
fn press_of(detail: u32) -> Option<Press> {
    Some(match detail {
        1 => Press::Button(BUTTON_LEFT),
        2 => Press::Button(BUTTON_MIDDLE),
        3 => Press::Button(BUTTON_RIGHT),
        4 => Press::Wheel(0, NOTCH),
        5 => Press::Wheel(0, -NOTCH),
        6 => Press::Wheel(-NOTCH, 0),
        7 => Press::Wheel(NOTCH, 0),
        8 => Press::Button(BUTTON_BACK),
        9 => Press::Button(BUTTON_FORWARD),
        _ => return None,
    })
}

fn fp(v: xinput::Fp3232) -> f64 {
    f64::from(v.integral) + f64::from(v.frac) / 4_294_967_296.0
}

/// The x and y motion of a raw event of a relative device (see [`raw_axes`]).
fn raw_xy(mask: &[u32], values: &[xinput::Fp3232]) -> (f64, f64) {
    let [x, y] = raw_axes(mask, values);
    (x.unwrap_or(0.0), y.unwrap_or(0.0))
}

/// The values of axes 0 and 1 in a raw event, where it has them. `mask` has
/// a bit for each axis that has a value, and `values` lists those in order.
fn raw_axes(mask: &[u32], values: &[xinput::Fp3232]) -> [Option<f64>; 2] {
    let mut xy = [None; 2];
    let mut i = 0;
    for axis in 0..mask.len() * 32 {
        if mask[axis / 32] & (1 << (axis % 32)) == 0 {
            continue;
        }
        let Some(v) = values.get(i) else {
            break;
        };
        let Some(slot) = xy.get_mut(axis) else {
            break;
        };
        *slot = Some(fp(*v));
        i += 1;
    }
    xy
}

/// The least and the greatest value of an axis that reports positions; none
/// when the greatest is not above the least.
type Range = (f64, f64);

/// Axes 0 and 1 of an absolute device: the range of one that reports
/// positions, `None` for one that reports moves.
type Axes = [Option<Range>; 2];

/// Axes 0 and 1 among a device's valuators (number, mode, least and greatest
/// value) when either reports positions.
fn position_axes(axes: &[(u16, xinput::ValuatorMode, f64, f64)]) -> Option<Axes> {
    let range = |n| {
        axes.iter()
            .find(|(number, mode, ..)| *number == n && *mode == xinput::ValuatorMode::ABSOLUTE)
            .map(|&(_, _, min, max)| (min, max))
    };
    let xy = [range(0), range(1)];
    (xy != [None, None]).then_some(xy)
}

/// Turns the positions of absolute devices into moves in pixels.
#[derive(Debug, Default)]
struct Absolute {
    /// The absolute devices, by id.
    devices: Vec<(u16, Axes)>,
    /// The device the pointer last moved by, when it is one of them, and the
    /// position it gave.
    last: Option<(u16, [Option<f64>; 2])>,
}

impl Absolute {
    /// The axes of `device` when it is absolute. Another kind forgets the
    /// last position: the pointer goes on from elsewhere.
    fn axes(&mut self, device: u16) -> Option<Axes> {
        let axes = self
            .devices
            .iter()
            .find(|(id, _)| *id == device)
            .map(|(_, axes)| *axes);
        if axes.is_none() {
            self.last = None;
        }
        axes
    }

    /// The move of each axis to `at` from where `device` was before, a range
    /// spanning `size` pixels as the X server maps it (a value is a pixel
    /// without a range); of an axis that reports moves, what `raw` says.
    /// `None` for the first position of a device after another one.
    fn step(
        &mut self,
        device: u16,
        axes: Axes,
        at: [Option<f64>; 2],
        raw: [Option<f64>; 2],
        size: (i32, i32),
    ) -> [Option<f64>; 2] {
        let was = self
            .last
            .filter(|(d, _)| *d == device)
            .map_or([None; 2], |(_, v)| v);
        self.last = Some((device, [at[0].or(was[0]), at[1].or(was[1])]));
        let size = [size.0, size.1];
        std::array::from_fn(|i| {
            let Some((min, max)) = axes[i] else {
                return Some(raw[i].unwrap_or(0.0));
            };
            let Some(at) = at[i] else {
                return Some(0.0);
            };
            let scale = if max > min {
                f64::from(size[i]) / (max - min + 1.0)
            } else {
                1.0
            };
            Some((at - was[i]?) * scale)
        })
    }

    fn set_devices(&mut self, devices: Vec<(u16, Axes)>) {
        if devices != self.devices {
            self.devices = devices;
            self.last = None;
        }
    }
}

/// Turns fractional motion into 1/[`SUBPIXELS`] of a pixel, keeping the
/// remainder.
#[derive(Debug, Default, Clone, Copy)]
struct Accum {
    x: f64,
    y: f64,
}

impl Accum {
    fn take(&mut self, dx: f64, dy: f64) -> (i32, i32) {
        self.x += dx * f64::from(SUBPIXELS);
        self.y += dy * f64::from(SUBPIXELS);
        let (ix, iy) = (self.x.trunc(), self.y.trunc());
        self.x -= ix;
        self.y -= iy;
        (ix as i32, iy as i32)
    }
}

/// How long a pointer position looked up while local is trusted: raw motion
/// does not see warps by other programs.
const SPARE_FOR: Duration = Duration::from_millis(100);
/// How many times the summed raw motion is taken as the farthest the pointer
/// may have gone, and how many pixels are added to it.
const SPARE_SLACK: f64 = 2.0;
const SPARE_MARGIN: f64 = 4.0;

/// Spares the `QueryPointer` round trip on local raw motion far from every
/// monitor border. The pointer can only enter a client on a monitor or
/// desktop border, and the raw (accelerated) motion since the last lookup
/// bounds how far it went, so the lookup is needed only once that sum may
/// reach the nearest border, or the last lookup is too old.
#[derive(Debug, Default)]
struct Spare {
    /// When the pointer was last looked up, and how far it then was from
    /// the nearest vertical and the nearest horizontal border line.
    last: Option<(Instant, i32, i32)>,
    /// The raw motion since then, the absolute values summed per axis.
    moved: (f64, f64),
    /// A motion was not looked up.
    spared: bool,
}

impl Spare {
    /// Adds a raw motion; true if the pointer may be on a border now.
    fn needs_lookup(&mut self, dx: f64, dy: f64) -> bool {
        self.moved.0 += dx.abs();
        self.moved.1 += dy.abs();
        let Some((t, room_x, room_y)) = self.last else {
            return true;
        };
        let far = |moved: f64, room: i32| moved * SPARE_SLACK + SPARE_MARGIN < f64::from(room);
        let spare =
            far(self.moved.0, room_x) && far(self.moved.1, room_y) && t.elapsed() < SPARE_FOR;
        self.spared |= spare;
        !spare
    }

    /// The pointer was looked up at `at`.
    fn looked_up(&mut self, at: (i32, i32), monitors: &[Rect]) {
        self.last = border_room(at, monitors).map(|(x, y)| (Instant::now(), x, y));
        self.moved = (0.0, 0.0);
        self.spared = false;
    }

    /// A motion went without a lookup and the last lookup is too old: the
    /// pointer may have stopped on a border.
    fn due(&self) -> bool {
        self.due_in() == Some(Duration::ZERO)
    }

    /// How long until [`Spare::due`], if it comes to that without motion.
    fn due_in(&self) -> Option<Duration> {
        self.spared.then(|| {
            self.last.map_or(Duration::ZERO, |(t, ..)| {
                SPARE_FOR.saturating_sub(t.elapsed())
            })
        })
    }

    fn forget(&mut self) {
        self.last = None;
    }
}

/// How far `at` is from the nearest vertical and the nearest horizontal
/// border line of any monitor or the desktop, in pixels; `None` outside the
/// desktop, where any point may count as on its border.
fn border_room((x, y): (i32, i32), monitors: &[Rect]) -> Option<(i32, i32)> {
    let desk = desktop(monitors)?;
    if !desk.contains(x, y) {
        return None;
    }
    let near = |v: i32, lines: &mut dyn Iterator<Item = i32>| {
        lines.map(|l| (v - l).abs()).min().unwrap_or(0)
    };
    let all = || monitors.iter().chain([&desk]);
    let room_x = near(x, &mut all().flat_map(|m| [m.left, m.right - 1]));
    let room_y = near(y, &mut all().flat_map(|m| [m.top, m.bottom - 1]));
    Some((room_x, room_y))
}

/// Ends the capture thread: the flag, and what wakes it to look at it, or
/// at a file drag reported (see [`Ctx::files_told`]).
struct Stop {
    flag: AtomicBool,
    wake: Wake,
}

struct X11Capture {
    stop: Arc<Stop>,
    thread: JoinHandle<()>,
}

impl Capture for X11Capture {
    fn stop(self: Box<Self>) {
        self.stop.flag.store(true, Ordering::Release);
        self.stop.wake.wake();
        let _ = self.thread.join();
    }
}

pub(crate) fn start_capture(p: CaptureParams) -> Result<Box<dyn Capture>, ServerError> {
    let stop = Arc::new(Stop {
        flag: AtomicBool::new(false),
        wake: Wake::new()?,
    });
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let thread = {
        let stop = stop.clone();
        thread::Builder::new()
            .name("capture".into())
            .spawn(move || capture_thread(p, stop, ready_tx))?
    };
    match ready_rx.recv() {
        Ok(Ok(())) => Ok(Box::new(X11Capture { stop, thread })),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(ServerError::Capture(e))
        }
        Err(_) => {
            let _ = thread.join();
            Err(ServerError::Capture("capture thread exited".into()))
        }
    }
}

/// Why grabbing failed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum GrabError {
    /// The pointer grab: another program holds it, or the like.
    Pointer(xproto::GrabStatus),
    Other(String),
}

impl std::fmt::Display for GrabError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GrabError::Pointer(s) => write!(f, "the pointer: {s:?}"),
            GrabError::Other(e) => f.write_str(e),
        }
    }
}

/// Whether a crossing whose grab failed with `err` goes remote anyway,
/// without the pointer grab: only a file drag that crossed, whose file
/// manager holds the pointer.
fn hold_without_grab(err: &GrabError, carrying: bool) -> bool {
    carrying && *err == GrabError::Pointer(xproto::GrabStatus::ALREADY_GRABBED)
}

/// Remote without the pointer grab: a file manager holds it for its drag.
#[derive(Debug, Clone, Copy)]
struct Ungrabbed {
    /// Where the cursor is kept: on the edge it crossed, over Floe's strip.
    edge: (i32, i32),
    /// Where it is held once the pointer can be grabbed again.
    center: (i32, i32),
    /// The keyboard is grabbed (else raw keys go to the client).
    keyboard: bool,
    /// X buttons held (bit n for button n), from the raw events.
    buttons: u32,
    /// The last try to grab the pointer again, and how many there were.
    tried: Option<Instant>,
    tries: u32,
    /// What tells that the pointer, or the keyboard, was let go of.
    watch: Watch,
}

/// How often a mouse that moves has the pointer grab tried again, should
/// nothing have told that the pointer was let go of.
const REGRAB_EVERY: Duration = Duration::from_millis(100);

/// The windows whose events tell that another program let go of a grab. As
/// one of the pointer ends, the X server has the pointer enter the window
/// under it (`NotifyUngrab`), and while it goes on no other program is told of
/// the pointer entering any. As one of the keyboard ends, the window with the
/// focus is told of it again.
#[derive(Debug, Clone, Copy, Default)]
struct Watch {
    /// The window under the cursor where it is kept: the strip that the drag
    /// went over, as long as it is there, else one put there.
    under: Option<xproto::Window>,
    /// `under` was put there.
    own: bool,
    /// The window with the focus, while the keyboard is waited for.
    focus: Option<xproto::Window>,
}

/// How long a button on one connection waits for the same one on the other.
/// The X server writes both at once, so it is there or about to be; one whose
/// other never comes (a button mapped to none) is not held up for longer.
const BUTTON_BOTH: Duration = Duration::from_millis(2);

/// How long the capture reads on before the moves it read go out. One that
/// was kept from running finds many, and reading them all took 11 ms while
/// more came.
const READ_ON: Duration = Duration::from_micros(500);

/// Puts the buttons, which come on the grab's connection, among the moves,
/// which come on the raw one: each is on both while grabbed, on the raw one
/// in its place among the moves. Without this a button read together with
/// moves made after it would go to the client at the place of the last one.
#[derive(Debug, Default)]
struct ButtonOrder {
    /// The raw event of a button came: the grab's comes next, waited for
    /// until then.
    due: Option<Instant>,
    /// The grab's event of a button whose raw one did not come yet, waited
    /// for until then.
    kept: Option<(XEvent, Instant)>,
}

impl ButtonOrder {
    /// The next event of either connection, `None` when there is none now.
    /// `raw` and `grab` read the next of theirs, waiting for it until the
    /// time given, if any.
    fn next<E>(
        &mut self,
        grabbed: bool,
        mut raw: impl FnMut(Option<Instant>) -> Result<Option<XEvent>, E>,
        mut grab: impl FnMut(Option<Instant>) -> Result<Option<XEvent>, E>,
    ) -> Result<Option<XEvent>, E> {
        if let Some(until) = self.due {
            let ev = match self.kept.take() {
                Some((ev, _)) => Some(ev),
                None => grab(Some(until))?,
            };
            if ev.as_ref().is_none_or(is_button) {
                self.due = None;
            }
            if ev.is_some() {
                return Ok(ev);
            }
        }
        if self.kept.is_none() {
            if let Some(ev) = raw(None)? {
                return Ok(Some(self.saw_raw(grabbed, ev)));
            }
            match grab(None)? {
                Some(ev) if grabbed && is_button(&ev) => {
                    self.kept = Some((ev, Instant::now() + BUTTON_BOTH));
                }
                ev => return Ok(ev),
            }
        }
        let until = self.kept.as_ref().map(|k| k.1);
        match raw(until)? {
            Some(ev) => Ok(Some(self.saw_raw(grabbed, ev))),
            None => Ok(self.kept.take().map(|k| k.0)),
        }
    }

    fn saw_raw(&mut self, grabbed: bool, ev: XEvent) -> XEvent {
        if let XEvent::XinputRawButtonPress(e) | XEvent::XinputRawButtonRelease(e) = &ev
            && grabbed
            && !WHEEL.contains(&e.detail)
        {
            self.due = Some(Instant::now() + BUTTON_BOTH);
        }
        ev
    }
}

/// The X buttons that are the wheel's notches: they have no place.
const WHEEL: std::ops::RangeInclusive<u32> = 4..=7;

/// Whether `ev` is the grab's event of a button other than the wheel.
fn is_button(ev: &XEvent) -> bool {
    matches!(ev, XEvent::ButtonPress(e) | XEvent::ButtonRelease(e)
        if !WHEEL.contains(&u32::from(e.detail)))
}

/// A button or a key going up or down: when, whether it is a key, and
/// whether it went down. The raw event and the grab's of the same have the
/// same time.
fn stroke(ev: &XEvent) -> Option<(u32, bool, bool)> {
    Some(match ev {
        XEvent::XinputRawButtonPress(e) => (e.time, false, true),
        XEvent::XinputRawButtonRelease(e) => (e.time, false, false),
        XEvent::XinputRawKeyPress(e) => (e.time, true, true),
        XEvent::XinputRawKeyRelease(e) => (e.time, true, false),
        XEvent::ButtonPress(e) => (e.time, false, true),
        XEvent::ButtonRelease(e) => (e.time, false, false),
        XEvent::KeyPress(e) => (e.time, true, true),
        XEvent::KeyRelease(e) => (e.time, true, false),
        _ => return None,
    })
}

/// Where the first of the `raw` events of buttons (of keys with `keys`) is
/// that the grab has an event of too: those before it went before the grab.
/// A button has another number in the two when the user swapped them.
fn grabbed_from<'a>(raw: &[XEvent], grab: impl Iterator<Item = &'a XEvent>, keys: bool) -> usize {
    let grab: Vec<_> = grab.filter_map(stroke).collect();
    raw.iter()
        .position(|ev| stroke(ev).is_some_and(|s| s.1 == keys && grab.contains(&s)))
        .unwrap_or(raw.len())
}

/// The next event on `conn` and its number, waiting for it until `until`, if
/// given.
fn next_on(
    conn: &RustConnection,
    until: Option<Instant>,
) -> Result<Option<(XEvent, u64)>, x11rb::errors::ConnectionError> {
    loop {
        let ev = conn.poll_for_event_with_sequence()?;
        let left = until.map_or(Duration::ZERO, |t| {
            t.saturating_duration_since(Instant::now())
        });
        if ev.is_some() || left.is_zero() {
            return Ok(ev);
        }
        let mut fds = [PollFd::new(conn.stream(), PollFlags::IN)];
        let left = Timespec {
            tv_sec: 0,
            tv_nsec: left.subsec_nanos() as _,
        };
        match rustix::event::poll(&mut fds, Some(&left)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(e) => return Err(std::io::Error::from(e).into()),
        }
    }
}

/// What to do with the local cursor after an event.
#[derive(Debug, Clone, Copy)]
enum CursorAction {
    /// Grab, hide the cursor and hold it at the point.
    Hold((i32, i32)),
    /// A file drag crossed, or the sink's drag was called off by the
    /// crossing: as `Hold`, but when the pointer cannot be grabbed (the
    /// file manager or the sink holds it) the cursor is held at the edge
    /// point `.1` without the grab.
    HoldDrag((i32, i32), (i32, i32)),
    /// Let go and put the cursor at the point.
    Release((i32, i32)),
}

#[derive(Default)]
struct Stats {
    moves: u64,
    motions_logged: u64,
    errors_logged: u64,
}

/// Events read already and not taken yet, oldest first.
#[derive(Default)]
struct Ahead {
    raw: VecDeque<XEvent>,
    /// With their numbers.
    grab: VecDeque<(XEvent, u64)>,
}

struct Ctx {
    x: X,
    roots: Vec<Root>,
    engine: Engine,
    /// Where a file drag that came over from a client is dropped.
    sink: SinkSlot,
    motion: MotionOut,
    events: mpsc::Sender<Event>,
    out: Vec<Out>,
    monitors: Vec<Rect>,
    moves: Accum,
    absolute: Absolute,
    spare: Spare,
    /// Where the hidden cursor is held while remote.
    held: Option<(i32, i32)>,
    /// When the last grab failed.
    grab_failed: Option<Instant>,
    /// The cursor goes over to a client, which the sink is not told yet: it
    /// calls off a drop that waits for its files, and the crossing may fail.
    leaving: bool,
    /// Remote without the pointer grab, while a file manager drags.
    ungrabbed: Option<Ungrabbed>,
    order: ButtonOrder,
    /// Events of each connection read ahead (see [`Ctx::before_grab`]).
    ahead: Ahead,
    /// The hotkey in use, and whether it is grabbed.
    hotkey: Option<(Combo, bool)>,
    x_errors: u64,
    stats: Stats,
}

impl Ctx {
    /// Grabs the hotkey as it is set now, if that changed. Done for each raw
    /// key: its modifiers go down before it.
    fn follow_hotkey(&mut self) {
        let now = self.engine.crossing().next_screen;
        if now == self.hotkey.map(|h| h.0) {
            return;
        }
        if let Some((Combo { key: Some(key), .. }, _)) = self.hotkey {
            self.x.let_go_of_hotkey(key);
        }
        self.hotkey = now.map(|keys| {
            let grabbed = self.x.grab_hotkey(keys);
            if !grabbed {
                log!("another program has the hotkey {keys}: it may not work here");
            }
            (keys, grabbed)
        });
    }

    /// Whether the key of `code` comes from the grab of the hotkey rather
    /// than from the raw events.
    fn is_grabbed_hotkey(&self, code: u32) -> bool {
        self.hotkey
            .is_some_and(|(keys, grabbed)| grabbed && keys.key == Some(code))
    }

    /// Takes which keys are down from the X server: before the first event,
    /// and once the keyboard is grabbed, as one let go of just before was
    /// seen by neither.
    fn sync_keys(&mut self) {
        if let Some(down) = self.x.keys_down() {
            self.engine.sync_keys(u128::MAX, down);
        }
    }

    /// The move of a raw motion in pixels: `raw` for a relative device, or
    /// the step between positions for an absolute one ([`Absolute::step`]).
    fn moved(
        &mut self,
        e: &xinput::RawButtonPressEvent,
        raw: &[xinput::Fp3232],
    ) -> [Option<f64>; 2] {
        let Some(axes) = self.absolute.axes(e.sourceid) else {
            let (x, y) = raw_xy(&e.valuator_mask, raw);
            return [Some(x), Some(y)];
        };
        // The range spans the whole desktop, with the device's transformation
        // (a tablet mapped to one monitor) in `axisvalues` only.
        let size = desktop(&self.monitors).map_or((0, 0), |d| (d.width(), d.height()));
        let at = raw_axes(&e.valuator_mask, &e.axisvalues);
        let raw = raw_axes(&e.valuator_mask, raw);
        self.absolute.step(e.sourceid, axes, at, raw, size)
    }

    /// A key the grab does not report.
    fn raw_key(&mut self, e: &xinput::RawKeyPressEvent) {
        if let Some(code) = e.detail.checked_sub(u32::from(KEYCODE_OFFSET)) {
            let down = e.event_type == xinput::RAW_KEY_PRESS_EVENT;
            self.engine.on_evdev_key(code, down, &mut self.out);
        }
    }

    /// A button the grab does not report.
    fn raw_button(&mut self, e: &xinput::RawButtonPressEvent) {
        let down = e.event_type == xinput::RAW_BUTTON_PRESS_EVENT;
        if let Some(u) = &mut self.ungrabbed
            && !(4..=7).contains(&e.detail)
            && e.detail < 32
        {
            if down {
                u.buttons |= 1 << e.detail;
            } else {
                u.buttons &= !(1 << e.detail);
            }
        }
        match press_of(e.detail) {
            Some(Press::Button(b)) => {
                self.engine.on_button(b, down, &mut self.out);
                // GTK and Qt end a drag here as any button goes up.
                if !down {
                    self.engine.rest_no_more();
                }
            }
            Some(Press::Wheel(dx, dy)) if down && self.engine.is_remote() => {
                self.engine.on_wheel(dx, dy, &mut self.out);
            }
            _ => {}
        }
    }

    fn on_event(&mut self, ev: XEvent) -> Result<(), String> {
        if let XEvent::XinputRawMotion(e) = &ev {
            return self.on_motion(e);
        }
        let out = &mut self.out;
        match ev {
            XEvent::XinputHierarchy(_) => self.absolute.set_devices(self.x.absolute_devices()),
            // The other reason is the pointer going from one device to another.
            XEvent::XinputDeviceChanged(e) if e.reason == xinput::ChangeReason::DEVICE_CHANGE => {
                self.absolute.set_devices(self.x.absolute_devices());
            }
            // While local, buttons held matter (the engine does not cross
            // with one held, but for a file drag). While remote the grab
            // reports them, or these do when there is no pointer grab; but
            // for those put in through XTEST here (the sink letting go of a
            // drag that went over with the cursor), which are not the
            // user's.
            XEvent::XinputRawButtonPress(e) | XEvent::XinputRawButtonRelease(e)
                if !self.engine.is_remote()
                    || self.ungrabbed.is_some() && Some(e.sourceid) != self.x.xtest_pointer =>
            {
                self.raw_button(&e);
                if e.event_type == xinput::RAW_BUTTON_RELEASE_EVENT {
                    self.regrab()?;
                }
            }
            XEvent::XinputRawKeyPress(e) | XEvent::XinputRawKeyRelease(e)
                if self.ungrabbed.is_some_and(|u| !u.keyboard) =>
            {
                self.raw_key(&e);
            }
            XEvent::XinputRawKeyPress(e) | XEvent::XinputRawKeyRelease(e)
                if !self.engine.is_remote() =>
            {
                let down = e.event_type == xinput::RAW_KEY_PRESS_EVENT;
                let code = e.detail.saturating_sub(u32::from(KEYCODE_OFFSET));
                // The sink's drag does not hold the keyboard: Escape here
                // ends it.
                if down
                    && code == KEY_ESC
                    && let Some(sink) = crate::lock(&self.sink).clone()
                {
                    sink.escape();
                }
                // Also as the hotkey's key, which the engine is not told of.
                let held = self.engine.holds_button();
                if down
                    && (code == KEY_ESC && (held || self.x.buttons() != 0)
                        || held && u8::try_from(e.detail).is_ok_and(|k| self.x.is_escape(k)))
                {
                    self.engine.call_off();
                }
                self.follow_hotkey();
                if !self.is_grabbed_hotkey(code) {
                    self.engine.on_evdev_key(code, down, &mut self.out);
                }
            }
            // Of a grab that did not last, as the keyboard was not to be had:
            // the raw events count.
            XEvent::ButtonPress(_) | XEvent::ButtonRelease(_) if self.ungrabbed.is_some() => {}
            XEvent::EnterNotify(e) => {
                // While the keyboard is waited for, of each try's own grab.
                if let Some(Watch {
                    under, focus: None, ..
                }) = self.ungrabbed.map(|u| u.watch)
                    && under == Some(e.event)
                {
                    self.regrab()?;
                }
            }
            XEvent::FocusIn(e) | XEvent::FocusOut(e) => {
                if let Some(u) = &self.ungrabbed
                    && u.watch.focus == Some(e.event)
                    && e.mode != xproto::NotifyMode::GRAB
                {
                    self.regrab()?;
                }
            }
            // The strip went down: another window is under the cursor now.
            XEvent::UnmapNotify(xproto::UnmapNotifyEvent { window, .. })
            | XEvent::DestroyNotify(xproto::DestroyNotifyEvent { window, .. }) => {
                if let Some(u) = &mut self.ungrabbed
                    && u.watch.under == Some(window)
                {
                    self.x.unwatch_pointer(&mut u.watch);
                    self.regrab()?;
                }
            }
            XEvent::ButtonPress(e) => match press_of(u32::from(e.detail)) {
                Some(Press::Button(b)) => {
                    self.engine.on_button(b, true, out);
                }
                Some(Press::Wheel(dx, dy)) => {
                    self.engine.on_wheel(dx, dy, out);
                }
                None => {}
            },
            XEvent::ButtonRelease(e) => {
                if let Some(Press::Button(b)) = press_of(u32::from(e.detail)) {
                    self.engine.on_button(b, false, out);
                }
            }
            XEvent::KeyPress(e) | XEvent::KeyRelease(e) => {
                if let Some(code) = e.detail.checked_sub(KEYCODE_OFFSET) {
                    let down = e.response_type & 0x7f == xproto::KEY_PRESS_EVENT;
                    self.engine.on_evdev_key(u32::from(code), down, out);
                }
            }
            XEvent::MotionNotify(e) => {
                // Of a backlog, each one would put the cursor back again.
                if let Some(at) = self.held
                    && !self.x.read_before_warp()
                {
                    let (x, y) = (i32::from(e.root_x), i32::from(e.root_y));
                    if (x - at.0).abs() > DRIFT || (y - at.1).abs() > DRIFT {
                        self.x.warp(at);
                        let _ = self.x.conn.flush();
                    }
                }
            }
            XEvent::Error(e) => {
                self.x_errors += 1;
                if self.x_errors <= ERRORS_LOGGED {
                    log!("X error: {e:?}");
                }
            }
            _ => {}
        }
        self.flush_all();
        Ok(())
    }

    fn on_motion(&mut self, e: &xinput::RawMotionEvent) -> Result<(), String> {
        if self.engine.is_remote() {
            self.stats.moves += 1;
            let [dx, dy] = self.moved(e, &e.axisvalues_raw);
            let (dx, dy) = self.moves.take(dx.unwrap_or(0.0), dy.unwrap_or(0.0));
            if dx != 0 || dy != 0 {
                self.engine.on_fine_motion(dx, dy, &mut self.out);
            }
            if let Some(u) = self.ungrabbed {
                self.x.warp(u.edge);
                let _ = self.x.conn.flush();
                if u.tried.is_none_or(|t| t.elapsed() >= REGRAB_EVERY) {
                    self.regrab()?;
                }
            }
        } else {
            let lookup = match self.moved(e, &e.axisvalues) {
                [Some(dx), Some(dy)] => self.spare.needs_lookup(dx, dy),
                _ => true,
            };
            if lookup {
                self.local_move()?;
            }
        }
        self.flush_all();
        Ok(())
    }

    /// Remote without the pointer grab and the file drag over (no button
    /// held): grabs the pointer again if the file manager let it go, and
    /// holds the cursor as usual. Else an event tells when it does (see
    /// [`Watch`]). True if it tried: that may have brought events along.
    fn regrab(&mut self) -> Result<bool, String> {
        let Some(u) = &mut self.ungrabbed else {
            return Ok(false);
        };
        if u.buttons != 0 {
            return Ok(false);
        }
        loop {
            // First, so that what comes after the try is told of.
            if u.watch.under.is_none()
                && let Err(e) = self.x.watch_pointer(&mut u.watch, u.edge)
            {
                log!("file drag over: cannot watch for the pointer: {e}");
            }
            u.tried = Some(Instant::now());
            u.tries += 1;
            match self.x.grab(u.center) {
                Ok(()) => break,
                Err(GrabError::Pointer(_)) => {
                    self.x.unwatch_keyboard(&mut u.watch);
                    return Ok(true);
                }
                Err(_) if u.watch.focus.is_some() => return Ok(true),
                Err(_) => self.x.watch_keyboard(&mut u.watch)?,
            }
        }
        let mut u = *u;
        self.ungrabbed = None;
        self.held = Some(u.center);
        self.moves = Accum::default();
        log!(
            "file drag over: the pointer is grabbed again (tries: {})",
            u.tries
        );
        self.x.unwatch(&mut u.watch);
        self.before_grab(!u.keyboard)?;
        Ok(true)
    }

    /// Takes what went before the pointer (and the keyboard, when `keys`)
    /// was grabbed just now and is not read yet. The grab has no event of
    /// it: a button pressed right after the move that led to the grab would
    /// be lost.
    fn before_grab(&mut self, keys: bool) -> Result<(), String> {
        let gone = |e: x11rb::errors::ConnectionError| e.to_string();
        let mut raw = Vec::new();
        self.x.settle()?;
        while let Some((ev, _)) = next_on(&self.x.raw, None).map_err(gone)? {
            raw.push(ev);
        }
        // Later, so that it has the grab's event of each of those after it.
        settle_on(&self.x.conn)?;
        while let Some(got) = next_on(&self.x.conn, None).map_err(gone)? {
            self.ahead.grab.push_back(got);
        }
        let grab = || self.ahead.grab.iter().map(|(ev, _)| ev);
        let buttons = grabbed_from(&raw, grab(), false);
        let keys = if keys {
            grabbed_from(&raw, grab(), true)
        } else {
            0
        };
        for (i, ev) in raw.into_iter().enumerate() {
            match ev {
                XEvent::XinputRawMotion(e) if i < buttons => self.on_motion(&e)?,
                XEvent::XinputRawButtonPress(e) | XEvent::XinputRawButtonRelease(e)
                    if i < buttons && Some(e.sourceid) != self.x.xtest_pointer =>
                {
                    self.raw_button(&e);
                }
                XEvent::XinputRawKeyPress(e) | XEvent::XinputRawKeyRelease(e) if i < keys => {
                    self.raw_key(&e);
                }
                ev => self.ahead.raw.push_back(ev),
            }
        }
        Ok(())
    }

    /// Looks up the local pointer and lets the engine see whether it is on
    /// an edge to cross; not for a while after a failed grab.
    fn local_move(&mut self) -> Result<(), String> {
        if self.grab_failed.is_some_and(|t| t.elapsed() < GRAB_RETRY) {
            return Ok(());
        }
        let at = self.x.pointer()?;
        self.spare.looked_up(at, &self.monitors);
        if let Some(desk) = desktop(&self.monitors) {
            let monitors = &self.monitors;
            let hits = layout::probe(&self.roots, at, desk, monitors, || monitor_at(monitors, at));
            self.engine.on_local_move(&hits, &mut self.out);
        }
        Ok(())
    }

    /// Looks up the local pointer when motion went without a lookup for a
    /// while (see [`Spare::due`]).
    /// True if it did: its replies may have brought events along.
    fn local_recheck(&mut self) -> Result<bool, String> {
        if self.recheck_in() != Some(Duration::ZERO) {
            return Ok(false);
        }
        self.local_move()?;
        self.flush_all();
        Ok(true)
    }

    /// Lets a file drag that rests on an edge go over once it is reported
    /// (see [`Engine::files_told`]), the pointer still being there and its
    /// button down, whose release may not be read yet. True if it asked the
    /// X server for that.
    fn files_told(&mut self) -> Result<bool, String> {
        let looks = self.engine.files_told(&mut self.out);
        if looks {
            // What was pressed before now may have called the drag off.
            self.x.settle()?;
            self.drain()?;
            if self.engine.rests_at_edge() && self.x.buttons() != 0 {
                self.local_move()?;
            }
        }
        self.flush_all();
        Ok(looks)
    }

    /// How long until [`Ctx::local_recheck`] has something to do; not before
    /// the edges are looked at again after a failed grab.
    fn recheck_in(&self) -> Option<Duration> {
        if self.engine.is_remote() {
            return None;
        }
        let due = self.spare.due_in()?;
        let grab = self
            .grab_failed
            .map_or(Duration::ZERO, |t| GRAB_RETRY.saturating_sub(t.elapsed()));
        Some(due.max(grab))
    }

    /// Carries out queued outputs and the cursor actions they lead to.
    fn flush_all(&mut self) {
        while let Some(action) = self.flush() {
            match action {
                CursorAction::HoldDrag(at, edge) => match self.x.grab(at) {
                    Ok(()) => {
                        self.held = Some(at);
                        self.moves = Accum::default();
                        self.grab_failed = None;
                        self.sync_keys();
                        self.sink_leaves();
                    }
                    Err(e) if hold_without_grab(&e, true) => {
                        let keyboard = self.x.hold_ungrabbed(edge);
                        self.ungrabbed = Some(Ungrabbed {
                            edge,
                            center: at,
                            keyboard,
                            buttons: self.x.buttons(),
                            tried: None,
                            tries: 0,
                            watch: Watch::default(),
                        });
                        self.moves = Accum::default();
                        self.sink_leaves();
                        log!(
                            "file drag: a drag holds the pointer; remote without the \
                             pointer grab{}, cursor kept at ({}, {})",
                            if keyboard {
                                ""
                            } else {
                                " or the keyboard grab"
                            },
                            edge.0,
                            edge.1
                        );
                    }
                    Err(e) => {
                        if self.grab_failed.is_none() {
                            log!("cannot grab {e} (another program holds it), staying here");
                        }
                        self.grab_failed = Some(Instant::now());
                        self.leaving = false;
                        self.engine.release(&mut self.out);
                    }
                },
                CursorAction::Hold(at) => match self.grab_from_sink(at) {
                    Ok(()) => {
                        self.held = Some(at);
                        self.moves = Accum::default();
                        self.grab_failed = None;
                        self.sync_keys();
                        self.sink_leaves();
                    }
                    Err(e) => {
                        if self.grab_failed.is_none() {
                            log!("cannot grab {e} (another program holds it), staying here");
                        }
                        self.grab_failed = Some(Instant::now());
                        // The cursor stays: a drop here goes on waiting.
                        self.leaving = false;
                        self.engine.release(&mut self.out);
                    }
                },
                CursorAction::Release(to) => {
                    self.held = None;
                    if let Some(mut u) = self.ungrabbed.take() {
                        self.x.unwatch(&mut u.watch);
                    }
                    self.x.release(to);
                }
            }
        }
    }

    /// [`X::grab`] for a crossing, also while the sink's drag, its button up
    /// or about to be, still holds the pointer: called off, it lets go of it
    /// in a moment.
    fn grab_from_sink(&mut self, at: (i32, i32)) -> Result<(), GrabError> {
        let sink = crate::lock(&self.sink).clone();
        // Asked before the grab: one let go of in between is not taken for
        // another program's.
        let held = sink.is_some_and(|s| s.holds_pointer());
        let mut grabbed = self.x.grab(at);
        if held && matches!(grabbed, Err(GrabError::Pointer(_))) {
            self.sink_leaves();
            let until = Instant::now() + SINK_LETS_GO;
            while matches!(grabbed, Err(GrabError::Pointer(_))) && Instant::now() < until {
                thread::sleep(Duration::from_millis(1));
                grabbed = self.x.grab(at);
            }
        }
        grabbed
    }

    /// Tells the sink that the cursor left, if it is not told yet: a drop it
    /// still holds would land on the server wherever the cursor is when its
    /// files come.
    fn sink_leaves(&mut self) {
        if std::mem::take(&mut self.leaving)
            && let Some(sink) = crate::lock(&self.sink).clone()
        {
            sink.leave();
        }
    }

    /// Carries out queued outputs; returns what to do with the cursor.
    fn flush(&mut self) -> Option<CursorAction> {
        let mut action = None;
        let mut edge = None;
        let mut carrying = false;
        let mut outs = std::mem::take(&mut self.out);
        for out in outs.drain(..) {
            if !matches!(out, Out::Motion(..)) {
                // Motion so far goes out before what follows it.
                self.motion.flush();
            }
            match out {
                Out::Send(msg) => {
                    carrying |= matches!(msg, Msg::DragFiles { .. });
                    self.motion.put(msg, &self.events);
                }
                Out::Motion(x, y, frac) => self.motion.send(x, y, frac),
                Out::Target(id) => {
                    let _ = self.events.send(Event::Target(id));
                    self.motion.select(id);
                }
                Out::Entered { client, server } => {
                    let enter = Msg::Enter {
                        x: client.0,
                        y: client.1,
                    };
                    self.motion.put(enter, &self.events);
                    let at = monitor_at(&self.monitors, server).map_or(server, pointer::center);
                    if let Some((w, h)) = source_size(&self.monitors, server) {
                        self.engine.set_source_size(w, h);
                    }
                    log!(
                        "enter: server ({}, {}) -> client ({}, {}), cursor held at ({}, {})",
                        server.0,
                        server.1,
                        client.0,
                        client.1,
                        at.0,
                        at.1
                    );
                    action = Some(CursorAction::Hold(at));
                    edge = Some(server);
                    self.leaving = true;
                }
                Out::Left { reason, warp } => {
                    self.motion.put(Msg::Leave, &self.events);
                    log!(
                        "leave ({reason:?}): server cursor at ({}, {})",
                        warp.0,
                        warp.1
                    );
                    self.sink_leaves();
                    action = Some(CursorAction::Release(warp));
                }
                // Queued: the sink's drag grabs the pointer once the
                // release that follows let go of it.
                Out::SinkStart { id, names, buttons } => {
                    if let Some(sink) = crate::lock(&self.sink).clone() {
                        sink.start(id, names, buttons);
                    }
                }
                Out::SinkUp(button) => {
                    // Gone over to a client with the button of the sink's
                    // drag held: that drag may hold the pointer still.
                    carrying |= self.engine.is_remote();
                    // Off first, or handed on: its button-up is no drop.
                    self.sink_leaves();
                    if let Some(sink) = crate::lock(&self.sink).clone() {
                        sink.up(button);
                    }
                }
            }
        }
        // Kept for its room: moves come by the thousand.
        self.out = outs;
        match (action, edge) {
            (Some(CursorAction::Hold(at)), Some(edge)) if carrying => {
                Some(CursorAction::HoldDrag(at, edge))
            }
            _ => action,
        }
    }

    /// Picks up a changed monitor layout while local.
    fn refresh_monitors(&mut self) {
        if self.engine.is_remote() {
            return;
        }
        let now = self.x.monitors();
        if !now.is_empty() && now != self.monitors {
            log_monitors(&now);
            self.engine.set_monitors(&now);
            self.monitors = now;
            self.spare.forget();
        }
    }

    /// At most one line per second, only while something happens and only
    /// when verbose logging is on.
    fn log_stats(&mut self) {
        let motions = self.motion.sent() - self.stats.motions_logged;
        let errors = self.motion.send_errors() - self.stats.errors_logged;
        let moves = self.stats.moves;
        self.stats = Stats {
            moves: 0,
            motions_logged: self.motion.sent(),
            errors_logged: self.motion.send_errors(),
        };
        if (motions == 0 && moves == 0 && errors == 0) || !proto::status::verbose() {
            return;
        }
        let at = self
            .engine
            .virtual_cursor()
            .map(|(x, y)| format!(", client cursor ({x}, {y})"))
            .unwrap_or_default();
        log!("current rate {motions} Hz (raw motion events {moves}/s, send errors {errors}){at}");
    }

    /// Handles every event that arrived on either connection, then sends the
    /// newest position, and each [`READ_ON`] while more are read; an error
    /// when a connection broke.
    fn drain(&mut self) -> Result<(), String> {
        let mut sent = Instant::now();
        loop {
            if sent.elapsed() >= READ_ON || self.motion.fills_a_trail() {
                self.motion.flush_newest();
                sent = Instant::now();
            }
            let ev = self.order.next(
                self.held.is_some(),
                |until| match self.ahead.raw.pop_front() {
                    Some(ev) => Ok(Some(ev)),
                    None => next_on(&self.x.raw, until).map(|got| got.map(|(ev, _)| ev)),
                },
                |until| {
                    let got = match self.ahead.grab.pop_front() {
                        Some(got) => Some(got),
                        None => next_on(&self.x.conn, until)?,
                    };
                    Ok(got.map(|(ev, number)| {
                        self.x.read.set(number);
                        ev
                    }))
                },
            );
            match ev {
                Ok(Some(ev)) => self.on_event(ev)?,
                Ok(None) => {
                    // Not tried at all yet: no button was held as it went over.
                    let first = self.ungrabbed.is_some_and(|u| u.tried.is_none());
                    let again = self
                        .local_recheck()
                        .and_then(|a| Ok(first && self.regrab()? || a));
                    self.flush_all();
                    self.motion.flush();
                    if !again? {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    /// Waits until an X connection is readable, the capture is to stop, or
    /// something is due: a lookup of the pointer, or at `housekeeping` the
    /// statistics of what happened since the last ones.
    fn wait(&self, stop: &Stop, housekeeping: Instant) -> Result<(), String> {
        let stats = (proto::status::verbose() && self.stats_pending())
            .then(|| housekeeping.saturating_duration_since(Instant::now()));
        let timeout = [self.recheck_in(), stats].into_iter().flatten().min();
        wait_ready(
            [self.x.conn.stream().as_fd(), self.x.raw.stream().as_fd()],
            stop,
            timeout,
        )
        .map_err(|e| format!("poll: {e}"))
    }

    fn stats_pending(&self) -> bool {
        self.stats.moves != 0
            || self.motion.sent() != self.stats.motions_logged
            || self.motion.send_errors() != self.stats.errors_logged
    }
}

/// Blocks until one of `fds` is readable (or hung up), `stop` was woken, or
/// `timeout` passed (`None`: no limit).
fn wait_ready(
    fds: [std::os::fd::BorrowedFd<'_>; 2],
    stop: &Stop,
    timeout: Option<Duration>,
) -> std::io::Result<()> {
    let mut fds = [
        PollFd::from_borrowed_fd(fds[0], PollFlags::IN),
        PollFd::from_borrowed_fd(fds[1], PollFlags::IN),
        PollFd::from_borrowed_fd(stop.wake.as_fd(), PollFlags::IN),
    ];
    let t = timeout.map(|d| Timespec {
        tv_sec: d.as_secs() as _,
        tv_nsec: d.subsec_nanos() as _,
    });
    match rustix::event::poll(&mut fds, t.as_ref()) {
        Ok(_) | Err(rustix::io::Errno::INTR) => {}
        Err(e) => return Err(e.into()),
    }
    if !fds[2].revents().is_empty() {
        stop.wake.clear();
    }
    Ok(())
}

fn capture_thread(p: CaptureParams, stop: Arc<Stop>, ready: mpsc::SyncSender<Result<(), String>>) {
    proto::prio::raise_current_thread("capture");
    // Dropped last: the hub hears of the end once the input is let go of.
    let mut end = p.end;
    let x = match X::connect().and_then(|x| x.select_input().map(|()| x)) {
        Ok(x) => x,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let monitors = x.monitors();
    if monitors.is_empty() {
        let _ = ready.send(Err("no monitor found".into()));
        return;
    }
    let roots = p.engine.roots();
    let mut motion = p.motion;
    // This loop reads the input itself: positions go out from here.
    motion.set_direct();
    let absolute = Absolute {
        devices: x.absolute_devices(),
        last: None,
    };
    let mut c = Ctx {
        x,
        roots,
        engine: p.engine,
        sink: p.sink,
        motion,
        events: p.events,
        out: Vec::new(),
        monitors,
        moves: Accum::default(),
        absolute,
        spare: Spare::default(),
        held: None,
        grab_failed: None,
        leaving: false,
        ungrabbed: None,
        order: ButtonOrder::default(),
        ahead: Ahead::default(),
        hotkey: None,
        x_errors: 0,
        stats: Stats::default(),
    };
    c.engine.set_monitors(&c.monitors);
    {
        let stop = stop.clone();
        c.engine.wake_with(move || stop.wake.wake());
    }
    c.follow_hotkey();
    c.sync_keys();
    let _ = ready.send(Ok(()));
    log!("input capture started");

    let mut next = Instant::now() + HOUSEKEEPING_EVERY;
    let mut broken = None;
    while !stop.flag.load(Ordering::Acquire) {
        // Housekeeping first: its replies may queue events, which the drain
        // below then handles before waiting on the socket again. After an
        // idle time it comes with the first event: the monitors matter only
        // once the pointer moves.
        if Instant::now() >= next {
            next = Instant::now() + HOUSEKEEPING_EVERY;
            c.refresh_monitors();
            c.log_stats();
        }
        let read = c.drain().and_then(|()| match c.files_told()? {
            // Its replies may have brought events along.
            true => c.drain(),
            false => Ok(()),
        });
        if let Err(e) = read {
            broken = Some(e);
            break;
        }
        if let Err(e) = c.wait(&stop, next) {
            broken = Some(e);
            break;
        }
    }

    let was_remote = c.engine.is_remote();
    c.engine.release(&mut c.out);
    c.flush_all();
    if let Some(sink) = crate::lock(&c.sink).clone() {
        sink.stop();
    }
    match broken {
        Some(e) => {
            log!("input capture ended, X connection: {e}");
            end.because(ServerError::Capture(format!("X connection: {e}")));
        }
        None if was_remote => log!("input capture stopped while remote, local input released"),
        None => log!("input capture stopped"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn v(integral: i32, frac: u32) -> xinput::Fp3232 {
        xinput::Fp3232 { integral, frac }
    }

    #[test]
    fn only_a_file_drag_held_by_another_program_goes_remote_ungrabbed() {
        let taken = GrabError::Pointer(xproto::GrabStatus::ALREADY_GRABBED);
        assert!(hold_without_grab(&taken, true));
        assert!(!hold_without_grab(&taken, false), "no file drag crossed");
        let frozen = GrabError::Pointer(xproto::GrabStatus::FROZEN);
        assert!(!hold_without_grab(&frozen, true));
        assert!(!hold_without_grab(&GrabError::Other("x".into()), true));
    }

    #[test]
    fn picks_x11_from_the_session_type_or_the_displays() {
        assert!(is_x11(Some("x11"), Some("wayland-0"), Some(":0")));
        assert!(is_x11(None, None, Some(":0")));
        assert!(!is_x11(Some("wayland"), Some("wayland-0"), Some(":0")));
        assert!(!is_x11(None, None, None));
        assert!(!is_x11(None, Some(""), Some("")));
    }

    #[test]
    fn x_buttons_map_to_protocol_buttons_and_wheel_notches() {
        assert_eq!(press_of(1), Some(Press::Button(BUTTON_LEFT)));
        assert_eq!(press_of(2), Some(Press::Button(BUTTON_MIDDLE)));
        assert_eq!(press_of(3), Some(Press::Button(BUTTON_RIGHT)));
        assert_eq!(press_of(8), Some(Press::Button(BUTTON_BACK)));
        assert_eq!(press_of(9), Some(Press::Button(BUTTON_FORWARD)));
        // Protocol: positive dy is up, positive dx is right.
        assert_eq!(press_of(4), Some(Press::Wheel(0, 120)));
        assert_eq!(press_of(5), Some(Press::Wheel(0, -120)));
        assert_eq!(press_of(6), Some(Press::Wheel(-120, 0)));
        assert_eq!(press_of(7), Some(Press::Wheel(120, 0)));
        assert_eq!(press_of(10), None);
    }

    #[test]
    fn raw_motion_takes_axes_0_and_1_only() {
        // Both axes, half a pixel on x.
        assert_eq!(raw_xy(&[0b11], &[v(3, 1 << 31), v(-2, 0)]), (3.5, -2.0));
        // Only y moved.
        assert_eq!(raw_xy(&[0b10], &[v(4, 0)]), (0.0, 4.0));
        // A scroll axis (3) after x is left out.
        assert_eq!(raw_xy(&[0b1001], &[v(1, 0), v(15, 0)]), (1.0, 0.0));
        // Too few values for the mask.
        assert_eq!(raw_xy(&[0b11], &[v(1, 0)]), (1.0, 0.0));
        assert_eq!(raw_xy(&[], &[]), (0.0, 0.0));
    }

    const TABLET: u16 = 9;
    const OTHER: u16 = 11;

    #[test]
    fn a_device_is_absolute_when_x_or_y_is_a_position() {
        use xinput::ValuatorMode as Mode;
        let tablet = [
            (0, Mode::ABSOLUTE, 0.0, 32767.0),
            (1, Mode::ABSOLUTE, 0.0, 32767.0),
            (2, Mode::RELATIVE, 0.0, -1.0),
        ];
        let range = Some((0.0, 32767.0));
        assert_eq!(position_axes(&tablet), Some([range, range]));
        let mouse = [
            (0, Mode::RELATIVE, -1.0, -1.0),
            (1, Mode::RELATIVE, -1.0, -1.0),
        ];
        assert_eq!(position_axes(&mouse), None);
        // An absolute dial on a mouse is not its position.
        let dial = [mouse[0], mouse[1], (2, Mode::ABSOLUTE, 0.0, 255.0)];
        assert_eq!(position_axes(&dial), None);
        assert_eq!(position_axes(&[tablet[0], mouse[1]]), Some([range, None]));
    }

    #[test]
    fn positions_of_an_absolute_device_become_moves_in_pixels() {
        let axes = [Some((0.0, 32767.0)); 2];
        let mut a = Absolute {
            devices: vec![(TABLET, axes), (OTHER, axes)],
            last: None,
        };
        let step = |a: &mut Absolute, device, x, y| {
            a.step(device, axes, [x, y], [Some(999.0); 2], (1920, 1080))
        };
        assert_eq!(a.axes(TABLET), Some(axes));
        // The first position moves nothing.
        let first = [None, None];
        assert_eq!(step(&mut a, TABLET, Some(16384.0), Some(16384.0)), first);
        // A quarter of the range is a quarter of the desktop.
        assert_eq!(
            step(&mut a, TABLET, Some(24576.0), Some(8192.0)),
            [Some(480.0), Some(-270.0)]
        );
        // Only one axis changed, and the other goes on from where it was.
        assert_eq!(
            step(&mut a, TABLET, None, Some(16384.0)),
            [Some(0.0), Some(270.0)]
        );
        assert_eq!(
            step(&mut a, TABLET, Some(16384.0), None),
            [Some(-480.0), Some(0.0)]
        );
        // Another absolute device, and back: no jump either way.
        assert_eq!(step(&mut a, OTHER, Some(0.0), Some(0.0)), first);
        assert_eq!(step(&mut a, TABLET, Some(32767.0), Some(0.0)), first);
        // A mouse in between: what it moved is not made up for.
        assert_eq!(a.axes(2), None);
        assert_eq!(step(&mut a, TABLET, Some(0.0), Some(0.0)), first);
        // The same devices listed again change nothing; others do.
        a.set_devices(vec![(TABLET, axes), (OTHER, axes)]);
        assert!(a.last.is_some());
        a.set_devices(vec![(TABLET, axes)]);
        assert!(a.last.is_none());
    }

    #[test]
    fn each_axis_is_turned_into_moves_by_its_own_mode() {
        let mut a = Absolute::default();
        let axes = [Some((0.0, 999.0)), None];
        let size = (2000, 1000);
        // The relative axis moves from the first event on, unscaled.
        assert_eq!(
            a.step(
                TABLET,
                axes,
                [Some(500.0), Some(7.0)],
                [Some(500.0), Some(3.0)],
                size
            ),
            [None, Some(3.0)]
        );
        assert_eq!(
            a.step(
                TABLET,
                axes,
                [Some(510.0), Some(9.0)],
                [Some(510.0), Some(-4.0)],
                size
            ),
            [Some(20.0), Some(-4.0)]
        );
        assert_eq!(
            a.step(TABLET, axes, [Some(500.0), None], [Some(500.0), None], size),
            [Some(-20.0), Some(0.0)]
        );
    }

    #[test]
    fn a_range_not_from_zero_or_none_is_scaled_as_the_x_server_does() {
        let mut a = Absolute::default();
        let axes = [Some((-100.0, 99.0)), Some((0.0, 0.0))];
        let none = [None; 2];
        a.step(TABLET, axes, [Some(-100.0), Some(5.0)], none, (400, 300));
        assert_eq!(
            a.step(TABLET, axes, [Some(-90.0), Some(8.0)], none, (400, 300)),
            [Some(20.0), Some(3.0)]
        );
    }

    #[test]
    fn an_idle_wait_ends_on_input_and_on_stop_only() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;
        let ((a, _a), (b, mut to_b)) = (UnixStream::pair().unwrap(), UnixStream::pair().unwrap());
        let stop = Arc::new(Stop {
            flag: AtomicBool::new(false),
            wake: Wake::new().unwrap(),
        });
        let t = {
            let stop = stop.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(200));
                to_b.write_all(b"x").unwrap();
                thread::sleep(Duration::from_millis(200));
                stop.wake.wake();
                to_b
            })
        };
        let began = Instant::now();
        wait_ready([a.as_fd(), b.as_fd()], &stop, None).unwrap();
        assert!(began.elapsed() >= Duration::from_millis(190), "woke idle");
        let (c, _c) = UnixStream::pair().unwrap();
        wait_ready([a.as_fd(), c.as_fd()], &stop, None).unwrap();
        assert!(began.elapsed() >= Duration::from_millis(390), "woke idle");
        t.join().unwrap();
    }

    /// How often thread `name` of this process went to sleep so far.
    fn sleeps(name: &str) -> u64 {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("status")).ok())
            .find(|s| s.starts_with(&format!("Name:\t{name}\n")))
            .and_then(|s| {
                let n = s
                    .lines()
                    .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))?;
                n.trim().parse().ok()
            })
            .unwrap()
    }

    fn raw_event(event_type: u16, detail: u32) -> XEvent {
        let e = xinput::RawButtonPressEvent {
            event_type,
            detail,
            ..Default::default()
        };
        match event_type {
            xinput::RAW_MOTION_EVENT => XEvent::XinputRawMotion(e),
            _ => XEvent::XinputRawButtonPress(e),
        }
    }

    fn grab_event(detail: u8) -> XEvent {
        XEvent::ButtonPress(xproto::ButtonPressEvent {
            detail,
            ..Default::default()
        })
    }

    /// What [`ButtonOrder`] makes of the events of both connections, those
    /// that come only once waited for behind a `None`: `m` a move, `r` the raw
    /// event of a button, `b` the grab's, `w` the grab's of the wheel.
    fn ordered(grabbed: bool, raw: &[Option<XEvent>], grab: &[Option<XEvent>]) -> String {
        type Events = std::collections::VecDeque<Option<XEvent>>;
        fn read(q: &mut Events, until: Option<Instant>) -> Result<Option<XEvent>, ()> {
            if until.is_some() && q.front().is_some_and(Option::is_none) {
                q.pop_front();
            }
            Ok(q.front_mut().and_then(Option::take).inspect(|_| {
                q.pop_front();
            }))
        }
        let (mut raw, mut grab): (Events, Events) = (
            raw.iter().cloned().collect(),
            grab.iter().cloned().collect(),
        );
        let mut order = ButtonOrder::default();
        let mut got = String::new();
        while let Some(ev) = order
            .next(grabbed, |t| read(&mut raw, t), |t| read(&mut grab, t))
            .unwrap()
        {
            got.push(match ev {
                XEvent::XinputRawMotion(_) => 'm',
                XEvent::XinputRawButtonPress(_) => 'r',
                XEvent::ButtonPress(e) if e.detail > 3 => 'w',
                _ => 'b',
            });
        }
        got
    }

    #[test]
    fn a_button_keeps_its_place_among_the_moves_whichever_connection_has_it_first() {
        let m = || Some(raw_event(xinput::RAW_MOTION_EVENT, 0));
        let r = |b| Some(raw_event(xinput::RAW_BUTTON_PRESS_EVENT, b));
        let b = |b| Some(grab_event(b));
        // Both read late.
        let raw = [m(), r(1), m(), m(), r(1), m()];
        assert_eq!(ordered(true, &raw, &[b(1), b(1)]), "mrbmmrbm");
        // The grab's comes a little later than the raw one.
        assert_eq!(ordered(true, &[m(), r(1), m()], &[None, b(1)]), "mrbm");
        // The raw one, and a move before it, a little later than the grab's.
        assert_eq!(ordered(true, &[None, m(), r(1), m()], &[b(1)]), "mrbm");
        // One of them never comes.
        assert_eq!(ordered(true, &[m(), r(1), m()], &[]), "mrm");
        assert_eq!(ordered(true, &[m()], &[b(1)]), "mb");
        // The wheel waits for nothing, and does not pass for the button.
        assert_eq!(ordered(true, &[r(4), m(), None], &[b(4)]), "rmw");
        assert_eq!(ordered(true, &[r(1), m()], &[b(4), b(1)]), "rwbm");
        // Not grabbed: the raw events alone count.
        assert_eq!(ordered(false, &[r(1), m()], &[]), "rm");
    }

    /// An X server of a test's own, which ends when this is dropped.
    struct XServer {
        process: std::process::Child,
        /// Keeps the server running: it ends by itself when the last
        /// connection closes, as this one does when the test program dies.
        open: Option<RustConnection>,
        _alone: std::sync::MutexGuard<'static, ()>,
    }

    impl XServer {
        fn end(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    impl Drop for XServer {
        fn drop(&mut self) {
            self.end();
        }
    }

    /// Starts an X server and makes it the one in `DISPLAY`, for as long as
    /// it is kept: one test at a time.
    fn x_server() -> XServer {
        use std::io::{BufRead, BufReader};
        static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        let process = std::process::Command::new("Xvfb")
            .args(["-displayfd", "1", "-screen", "0", "1280x720x24"])
            .args(["-nolisten", "tcp", "-terminate"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut server = XServer {
            process,
            open: None,
            _alone: alone,
        };
        let mut n = String::new();
        BufReader::new(server.process.stdout.take().unwrap())
            .read_line(&mut n)
            .unwrap();
        // SAFETY: run alone, no other thread reads the environment now.
        unsafe { std::env::set_var("DISPLAY", format!(":{}", n.trim())) };
        server.open = Some(RustConnection::connect(None).unwrap().0);
        server
    }

    /// See [`on_a_real_x_server_an_idle_capture_sleeps_and_its_end_is_told`].
    #[test]
    #[ignore = "needs Xvfb"]
    fn on_a_real_x_server_the_pointer_is_let_go_of_while_the_log_cannot_be_written() {
        use crate::tests::stuck_stderr;
        use x11rb::protocol::xtest::ConnectionExt as _;
        if stuck_stderr::again(
            "x11::tests::on_a_real_x_server_the_pointer_is_let_go_of_while_the_log_cannot_be_written",
        ) {
            return;
        }
        proto::log::start();
        let mut server = x_server();
        let plan = layout::Plan::new(vec![crate::Placement::unnamed(crate::Side::Right)]).unwrap();
        let live = Arc::new(layout::Live::new(plan.len()));
        live.set(
            0,
            Some(layout::Present {
                id: 7,
                size: crate::edge::Size { w: 800, h: 600 },
                scale_pct: 100,
                monitors: layout::Monitors::default(),
            }),
        );
        let (events, _rx) = mpsc::channel();
        let _capture = start_capture(CaptureParams {
            engine: Engine::new(layout::Shared {
                plan: Arc::new(plan),
                live,
            }),
            motion: MotionOut::start(Arc::default(), Arc::default()).unwrap(),
            events: events.clone(),
            sink: SinkSlot::default(),
            end: crate::CaptureEnd {
                run: 3,
                events,
                why: None,
            },
            may_ask: true,
            drag: crate::drag::DragState::new(),
        })
        .unwrap();
        let (user, screen) = RustConnection::connect(None).unwrap();
        let root = user.setup().roots[screen].root;
        let move_by = |x: i16| {
            user.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 1, 0, root, x, 0, 0)
                .unwrap();
            user.flush().unwrap();
        };
        // Another program can grab the pointer only while the capture does not.
        let free = || {
            let status = user
                .grab_pointer(
                    false,
                    root,
                    xproto::EventMask::NO_EVENT,
                    xproto::GrabMode::ASYNC,
                    xproto::GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .unwrap()
                .reply()
                .unwrap()
                .status;
            user.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
            user.flush().unwrap();
            status == xproto::GrabStatus::SUCCESS
        };
        thread::sleep(Duration::from_millis(300));
        move_by(2000);
        thread::sleep(Duration::from_millis(500));
        let held = !free();
        stuck_stderr::stick();
        let started = Instant::now();
        for _ in 0..5 {
            move_by(-2000);
            thread::sleep(Duration::from_millis(20));
        }
        while !free() && started.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(5));
        }
        let took = started.elapsed();
        server.end();
        stuck_stderr::end(
            held && took < Duration::from_secs(1),
            &format!("held on the client: {held}; let go of after {took:?}"),
        );
    }

    /// Starts an X server of its own, so run it alone:
    /// `cargo test -p server --lib -- --ignored on_a_real_x_server`.
    #[test]
    #[ignore = "needs Xvfb"]
    fn on_a_real_x_server_an_idle_capture_sleeps_and_its_end_is_told() {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let mut server = x_server();

        let plan = layout::Plan::new(vec![crate::Placement::unnamed(crate::Side::Right)]).unwrap();
        let live = Arc::new(layout::Live::new(plan.len()));
        live.set(
            0,
            Some(layout::Present {
                id: 7,
                size: crate::edge::Size { w: 800, h: 600 },
                scale_pct: 100,
                monitors: layout::Monitors::default(),
            }),
        );
        let (events, rx) = mpsc::channel();
        let capture = start_capture(CaptureParams {
            engine: Engine::new(layout::Shared {
                plan: Arc::new(plan),
                live,
            }),
            motion: MotionOut::start(Arc::default(), Arc::default()).unwrap(),
            events: events.clone(),
            sink: SinkSlot::default(),
            end: crate::CaptureEnd {
                run: 3,
                events,
                why: None,
            },
            may_ask: true,
            drag: crate::drag::DragState::new(),
        })
        .unwrap();
        let next = || rx.recv_timeout(Duration::from_secs(5)).unwrap();

        thread::sleep(Duration::from_millis(500));
        let before = sleeps("capture");
        thread::sleep(Duration::from_secs(3));
        let idle = sleeps("capture") - before;
        println!("idle: {idle} wakes in 3 s");
        assert!(idle <= 3, "{idle} wakes in 3 s idle");

        let (user, screen) = RustConnection::connect(None).unwrap();
        let root = user.setup().roots[screen].root;
        let put = |ty: u8, detail: u8, x: i16| {
            user.xtest_fake_input(ty, detail, 0, root, x, 0, 0).unwrap();
            user.flush().unwrap();
        };
        // Over the right edge, relative.
        let t = Instant::now();
        put(xproto::MOTION_NOTIFY_EVENT, 1, 2000);
        assert!(matches!(next(), Event::Target(7)));
        assert!(matches!(next(), Event::Send(Msg::Enter { .. })));
        println!("entered after {:?}", t.elapsed());
        thread::sleep(Duration::from_millis(300));
        let mut took = Vec::new();
        for i in 0..100u32 {
            let down = i % 2 == 0;
            let ty = if down {
                xproto::KEY_PRESS_EVENT
            } else {
                xproto::KEY_RELEASE_EVENT
            };
            let t = Instant::now();
            put(ty, 38, 0);
            assert!(matches!(next(), Event::Send(Msg::Key { down: d, .. }) if d == down));
            took.push(t.elapsed());
            thread::sleep(Duration::from_millis(7));
        }
        took.sort();
        println!("key to event: median {:?}, worst {:?}", took[50], took[99]);
        let before = sleeps("capture");
        thread::sleep(Duration::from_secs(2));
        println!(
            "idle on the client: {} wakes in 2 s",
            sleeps("capture") - before
        );

        // The X server goes while a key is held.
        put(xproto::KEY_PRESS_EVENT, 38, 0);
        assert!(matches!(next(), Event::Send(Msg::Key { down: true, .. })));
        server.end();
        assert!(matches!(next(), Event::Send(Msg::Key { down: false, .. })));
        assert!(matches!(next(), Event::Send(Msg::Leave)));
        assert!(matches!(
            next(),
            Event::CaptureEnded(3, ServerError::Capture(_))
        ));
        capture.stop();
    }

    /// Holds the pointer as a sink's drag does (`ours`) or as another
    /// program, and counts the times it is told that the cursor left.
    struct Holds {
        conn: RustConnection,
        ours: bool,
        held: AtomicBool,
        left: AtomicU32,
    }

    impl Holds {
        fn open(ours: bool) -> Arc<Holds> {
            let (conn, screen) = RustConnection::connect(None).unwrap();
            let root = conn.setup().roots[screen].root;
            let grab = conn.grab_pointer(
                false,
                root,
                xproto::EventMask::NO_EVENT,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            );
            let status = grab.unwrap().reply().unwrap().status;
            assert_eq!(status, xproto::GrabStatus::SUCCESS);
            Arc::new(Holds {
                conn,
                ours,
                held: AtomicBool::new(true),
                left: AtomicU32::new(0),
            })
        }

        fn let_go(&self) {
            self.conn.ungrab_pointer(x11rb::CURRENT_TIME).unwrap();
            self.conn.get_input_focus().unwrap().reply().unwrap();
            self.held.store(false, Ordering::SeqCst);
        }

        fn left(&self) -> u32 {
            self.left.load(Ordering::SeqCst)
        }
    }

    impl crate::SinkFiles for Arc<Holds> {
        fn files(&self, _: u64, _: Vec<std::path::PathBuf>) {}
        fn coming(&self, _: clip::files::Finished) {}
        fn cancel(&self, _: u64) {}
    }

    impl crate::sink::ServerSink for Arc<Holds> {
        fn start(&self, _: u64, _: Vec<String>, _: u32) {}
        fn up(&self, _: u8) {}
        fn leave(&self) {
            self.left.fetch_add(1, Ordering::SeqCst);
            if self.ours {
                // A little later, as the sink's thread does.
                let me = self.clone();
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(3));
                    me.let_go();
                });
            }
        }
        fn holds_pointer(&self) -> bool {
            self.ours && self.held.load(Ordering::SeqCst)
        }
    }

    /// Starts an X server of its own, as the test above.
    #[test]
    #[ignore = "needs Xvfb"]
    fn on_a_real_x_server_a_crossing_waits_for_the_sinks_own_drag_only() {
        use x11rb::protocol::xtest::ConnectionExt as _;
        for ours in [true, false] {
            let _server = x_server();
            let holds = Holds::open(ours);
            let plan =
                layout::Plan::new(vec![crate::Placement::unnamed(crate::Side::Right)]).unwrap();
            let live = Arc::new(layout::Live::new(plan.len()));
            live.set(
                0,
                Some(layout::Present {
                    id: 7,
                    size: crate::edge::Size { w: 800, h: 600 },
                    scale_pct: 100,
                    monitors: layout::Monitors::default(),
                }),
            );
            let (events, rx) = mpsc::channel();
            let capture = start_capture(CaptureParams {
                engine: Engine::new(layout::Shared {
                    plan: Arc::new(plan),
                    live,
                }),
                motion: MotionOut::start(Arc::default(), Arc::default()).unwrap(),
                events: events.clone(),
                sink: Arc::new(std::sync::Mutex::new(Some(Arc::new(holds.clone())))),
                end: crate::CaptureEnd {
                    run: 3,
                    events,
                    why: None,
                },
                may_ask: true,
                drag: crate::drag::DragState::new(),
            })
            .unwrap();
            thread::sleep(Duration::from_millis(300));
            let (user, screen) = RustConnection::connect(None).unwrap();
            let root = user.setup().roots[screen].root;
            // What the client is told of a move by `x`.
            let go = |x: i16| {
                user.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 1, 0, root, x, 0, 0)
                    .unwrap();
                user.flush().unwrap();
                thread::sleep(Duration::from_millis(400));
                rx.try_iter()
                    .filter_map(|e| match e {
                        Event::Send(Msg::Enter { .. }) => Some("enter"),
                        Event::Send(Msg::Leave) => Some("leave"),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
            if ours {
                assert_eq!(go(2000), ["enter"]);
            } else {
                // It stays, and what waits to drop here is not called off.
                assert_eq!(go(2000), ["enter", "leave"]);
                assert_eq!(holds.left(), 0, "told of a crossing that failed");
                holds.let_go();
                assert!(go(2).is_empty(), "tried again at once");
                thread::sleep(GRAB_RETRY);
                go(2);
            }
            assert_eq!(holds.left(), 1);
            capture.stop();
        }
    }

    /// A capture on the X server in `DISPLAY`, with a client to the right,
    /// to be read by the test itself. `motion` sends to that client, session
    /// `id`.
    fn remote_ctx(id: u64, mut motion: MotionOut) -> (Ctx, mpsc::Receiver<Event>) {
        let plan = layout::Plan::new(vec![crate::Placement::unnamed(crate::Side::Right)]).unwrap();
        let live = Arc::new(layout::Live::new(plan.len()));
        live.set(
            0,
            Some(layout::Present {
                id,
                size: crate::edge::Size { w: 1280, h: 720 },
                scale_pct: 100,
                monitors: layout::Monitors::default(),
            }),
        );
        let x = X::connect().unwrap();
        x.select_input().unwrap();
        let engine = Engine::new(layout::Shared {
            plan: Arc::new(plan),
            live,
        });
        let (events, rx) = mpsc::channel();
        motion.set_direct();
        let c = Ctx {
            roots: engine.roots(),
            monitors: x.monitors(),
            absolute: Absolute {
                devices: x.absolute_devices(),
                last: None,
            },
            x,
            engine,
            sink: SinkSlot::default(),
            motion,
            events,
            out: Vec::new(),
            moves: Accum::default(),
            spare: Spare::default(),
            held: None,
            grab_failed: None,
            leaving: false,
            ungrabbed: None,
            order: ButtonOrder::default(),
            ahead: Ahead::default(),
            hotkey: None,
            x_errors: 0,
            stats: Stats::default(),
        };
        (c, rx)
    }

    /// Starts an X server of its own, as the test above.
    #[test]
    #[ignore = "needs Xvfb"]
    fn on_a_real_x_server_a_file_drag_at_rest_on_the_edge_goes_over() {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let mut server = x_server();
        let mut failed = Vec::new();
        for (case, goes) in [
            ("at rest", true),
            ("back from the edge", false),
            ("let go", false),
            ("Escape", false),
            ("Escape, the keyboard grabbed", false),
            ("Escape, then pushed on", false),
            ("Escape on another key", false),
            ("a second button", true),
            ("a click of a second button", false),
        ] {
            let plan =
                layout::Plan::new(vec![crate::Placement::unnamed(crate::Side::Right)]).unwrap();
            let live = Arc::new(layout::Live::new(plan.len()));
            live.set(
                0,
                Some(layout::Present {
                    id: 7,
                    size: crate::edge::Size { w: 800, h: 600 },
                    scale_pct: 100,
                    monitors: layout::Monitors::default(),
                }),
            );
            let drag = crate::drag::DragState::new();
            drag.set_starter(Some(Box::new(|_| Some(100))));
            let (events, rx) = mpsc::channel();
            let capture = start_capture(CaptureParams {
                engine: Engine::new(layout::Shared {
                    plan: Arc::new(plan),
                    live,
                })
                .with_drag(drag.clone()),
                motion: MotionOut::start(Arc::default(), Arc::default()).unwrap(),
                events: events.clone(),
                sink: SinkSlot::default(),
                end: crate::CaptureEnd {
                    run: 3,
                    events,
                    why: None,
                },
                may_ask: true,
                drag: drag.clone(),
            })
            .unwrap();
            let (user, screen) = RustConnection::connect(None).unwrap();
            let root = user.setup().roots[screen].root;
            let put = |ty: u8, detail: u8, x: i16| {
                user.xtest_fake_input(ty, detail, 0, root, x, 0, 0).unwrap();
                user.flush().unwrap();
            };
            thread::sleep(Duration::from_millis(100));
            put(xproto::MOTION_NOTIFY_EVENT, 1, -300);
            thread::sleep(Duration::from_millis(50));
            put(xproto::BUTTON_PRESS_EVENT, 1, 0);
            thread::sleep(Duration::from_millis(50));
            put(xproto::MOTION_NOTIFY_EVENT, 1, 2000);
            // As long as a strip takes to know of the files.
            thread::sleep(Duration::from_millis(200));
            match case {
                "back from the edge" => put(xproto::MOTION_NOTIFY_EVENT, 1, -20),
                "let go" => put(xproto::BUTTON_RELEASE_EVENT, 1, 0),
                "a second button" => put(xproto::BUTTON_PRESS_EVENT, 3, 0),
                "a click of a second button" => {
                    put(xproto::BUTTON_PRESS_EVENT, 3, 0);
                    put(xproto::BUTTON_RELEASE_EVENT, 3, 0);
                }
                _ => {}
            }
            if case.starts_with("Escape") {
                const ESCAPE: u8 = 9;
                const CAPS_LOCK: u8 = 66;
                let mut key = ESCAPE;
                if case == "Escape, the keyboard grabbed" {
                    // As the program that drags does.
                    let grab = xproto::GrabMode::ASYNC;
                    let got = user.grab_keyboard(false, root, x11rb::CURRENT_TIME, grab, grab);
                    let got = got.unwrap().reply().unwrap().status;
                    assert_eq!(got, xproto::GrabStatus::SUCCESS);
                }
                if case == "Escape on another key" {
                    user.change_keyboard_mapping(1, CAPS_LOCK, 1, &[0xff1b])
                        .unwrap();
                    key = CAPS_LOCK;
                }
                put(xproto::KEY_PRESS_EVENT, key, 0);
                put(xproto::KEY_RELEASE_EVENT, key, 0);
            }
            // At once: the capture may not have read that yet.
            user.get_input_focus().unwrap().reply().unwrap();
            drag.set_files(vec!["/tmp/a".into()]);
            if case == "Escape, then pushed on" {
                thread::sleep(Duration::from_millis(50));
                put(xproto::MOTION_NOTIFY_EVENT, 1, 20);
            }
            thread::sleep(Duration::from_millis(300));
            let before = sleeps("capture");
            thread::sleep(Duration::from_millis(500));
            let idle = sleeps("capture") - before;
            if case == "a second button" {
                put(xproto::BUTTON_RELEASE_EVENT, 3, 0);
            }
            put(xproto::BUTTON_RELEASE_EVENT, 1, 0);
            thread::sleep(Duration::from_millis(100));
            let mut told = [0; 4];
            for e in rx.try_iter() {
                match e {
                    Event::Send(Msg::Enter { .. }) => told[0] += 1,
                    Event::Send(Msg::DragFiles { .. }) => told[1] += 1,
                    Event::Send(Msg::Button { down, .. }) => told[if down { 2 } else { 3 }] += 1,
                    Event::Send(Msg::ButtonAt { down, .. }) => told[if down { 2 } else { 3 }] += 1,
                    _ => {}
                }
            }
            capture.stop();
            // Each button held goes over with it.
            let held = if case == "a second button" { 2 } else { 1 };
            if told != [1, 1, held, held].map(|n| n * i32::from(goes)) || idle > 2 {
                failed.push(format!("{case}: {told:?}, woke {idle} times at rest"));
            }
        }
        server.end();
        assert!(failed.is_empty(), "{failed:?}");
    }

    /// Starts an X server of its own, as the test above.
    #[test]
    #[ignore = "needs Xvfb"]
    fn on_a_real_x_server_buttons_read_late_keep_their_place_among_the_moves() {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let mut server = x_server();
        let targets: crate::Motions = Arc::default();
        crate::lock(&targets.lines).insert(
            7,
            crate::Line {
                fine: Arc::default(),
                strokes: Arc::new(AtomicBool::new(true)),
                next: Arc::default(),
            },
        );
        let motion = MotionOut::start(targets, Arc::default()).unwrap();
        let (mut c, rx) = remote_ctx(7, motion);

        let (user, screen) = RustConnection::connect(None).unwrap();
        let root = user.setup().roots[screen].root;
        let put = |ty: u8, detail: u8, x: i16| {
            user.xtest_fake_input(ty, detail, 0, root, x, 0, 0).unwrap();
        };
        // The X server has written what came of the input so far.
        let done = || {
            user.get_input_focus().unwrap().reply().unwrap();
        };
        put(xproto::MOTION_NOTIFY_EVENT, 1, 2000);
        done();
        c.drain().unwrap();
        assert!(c.held.is_some(), "not on the client");
        put(xproto::MOTION_NOTIFY_EVENT, 1, 100);
        done();
        c.drain().unwrap();
        while rx.try_recv().is_ok() {}
        let start = c.engine.virtual_cursor().unwrap().0;

        // All of a stroke, and the moves after it, before any of it is read.
        let moves = |n: usize| (0..n).for_each(|_| put(xproto::MOTION_NOTIFY_EVENT, 1, 2));
        moves(3);
        put(xproto::BUTTON_PRESS_EVENT, 1, 0);
        moves(10);
        put(xproto::BUTTON_RELEASE_EVENT, 1, 0);
        moves(11);
        done();
        c.drain().unwrap();
        let buttons: Vec<_> = rx
            .try_iter()
            .filter_map(|e| match e {
                Event::Send(Msg::ButtonAt { down, at, .. }) => Some((down, at.x - start)),
                _ => None,
            })
            .collect();
        let end = c.engine.virtual_cursor().unwrap().0 - start;
        server.end();
        assert_eq!(end, 48);
        assert_eq!(buttons, [(true, 6), (false, 26)]);
    }

    /// Starts an X server of its own, as the tests above.
    #[test]
    #[ignore = "needs Xvfb"]
    fn on_a_real_x_server_what_goes_before_the_pointer_is_grabbed_again_goes_over() {
        use x11rb::protocol::xtest::ConnectionExt as _;
        let mut server = x_server();
        let motion = MotionOut::start(Arc::default(), Arc::default()).unwrap();
        let (mut c, rx) = remote_ctx(7, motion);
        // What is put in here is as the user's.
        c.x.xtest_pointer = None;
        let (user, screen) = RustConnection::connect(None).unwrap();
        let root = user.setup().roots[screen].root;
        let done = || {
            user.get_input_focus().unwrap().reply().unwrap();
        };
        let put = |ty: u8, detail: u8, x: i16| {
            user.xtest_fake_input(ty, detail, 0, root, x, 0, 0).unwrap();
        };
        let told = || -> String {
            let word = |down, a, b| if down { a } else { b };
            rx.try_iter()
                .filter_map(|e| match e {
                    Event::Send(
                        Msg::Button { button, down } | Msg::ButtonAt { button, down, .. },
                    ) => Some(format!("{}{button} ", word(down, "+", "-"))),
                    Event::Send(Msg::Key { down, .. }) => Some(word(down, "+k ", "-k ").into()),
                    Event::Send(Msg::Wheel { .. }) => Some("w ".into()),
                    _ => None,
                })
                .collect()
        };
        put(xproto::MOTION_NOTIFY_EVENT, 1, 2000);
        done();
        c.drain().unwrap();
        let center = c.held.expect("not on the client");
        put(xproto::MOTION_NOTIFY_EVENT, 1, 300);
        done();
        c.drain().unwrap();

        // A file manager's drag over, its pointer grab let go of.
        let edge = (1279, 360);
        let let_go = |c: &mut Ctx, keyboard: bool| {
            c.x.release(edge);
            if keyboard {
                c.x.grab_keyboard().unwrap();
            }
            c.held = None;
            c.drain().unwrap();
            let _ = told();
            c.ungrabbed = Some(Ungrabbed {
                edge,
                center,
                keyboard,
                buttons: 0,
                tried: None,
                tries: 0,
                watch: Watch::default(),
            });
        };
        const MOVE: (u8, u8) = (xproto::MOTION_NOTIFY_EVENT, 1);
        const DOWN: (u8, u8) = (xproto::BUTTON_PRESS_EVENT, 1);
        const UP: (u8, u8) = (xproto::BUTTON_RELEASE_EVENT, 1);
        const RIGHT: (u8, u8) = (xproto::BUTTON_PRESS_EVENT, 3);
        const RIGHT_UP: (u8, u8) = (xproto::BUTTON_RELEASE_EVENT, 3);
        const NOTCH_DOWN: (u8, u8) = (xproto::BUTTON_PRESS_EVENT, 5);
        const NOTCH_UP: (u8, u8) = (xproto::BUTTON_RELEASE_EVENT, 5);
        const KEY: (u8, u8) = (xproto::KEY_PRESS_EVENT, 38);
        const KEY_UP: (u8, u8) = (xproto::KEY_RELEASE_EVENT, 38);
        let mut failed = Vec::new();
        // Before the grab all at once, then after it.
        for (keyboard, before, after, want) in [
            (true, &[MOVE, DOWN][..], &[UP][..], "+1 -1 "),
            (true, &[MOVE, DOWN, UP], &[DOWN, UP], "+1 -1 +1 -1 "),
            (
                true,
                &[MOVE, RIGHT, MOVE],
                &[DOWN, RIGHT_UP, UP],
                "+3 +1 -3 -1 ",
            ),
            (true, &[MOVE, NOTCH_DOWN, NOTCH_UP], &[DOWN, UP], "w +1 -1 "),
            (true, &[MOVE, KEY, KEY_UP], &[KEY, KEY_UP], "+k -k +k -k "),
            (false, &[MOVE, KEY], &[KEY_UP], "+k -k "),
            (false, &[MOVE, KEY, KEY_UP, DOWN], &[UP], "+k -k +1 -1 "),
            (true, &[MOVE, MOVE], &[MOVE], ""),
        ] {
            let_go(&mut c, keyboard);
            let at = c.engine.virtual_cursor().unwrap().0;
            let moves = before.iter().chain(after).filter(|e| **e == MOVE).count();
            for part in [before, after] {
                part.iter().for_each(|&(ty, detail)| {
                    put(ty, detail, if ty == MOVE.0 { 3 } else { 0 });
                });
                done();
                c.drain().unwrap();
            }
            let (got, went) = (told(), c.engine.virtual_cursor().unwrap().0 - at);
            if got != want || c.ungrabbed.is_some() || went != 3 * moves as i32 {
                failed.push(format!("{before:?} {after:?}: {got:?}, moved {went}"));
            }
        }
        // A click that the grab comes anywhere in.
        for wait in 0..400 {
            let_go(&mut c, true);
            let over = AtomicBool::new(false);
            thread::scope(|s| {
                s.spawn(|| {
                    for &(ty, detail) in &[MOVE, DOWN, UP] {
                        put(ty, detail, 0);
                        user.flush().unwrap();
                        let until = Instant::now() + Duration::from_micros(wait);
                        while Instant::now() < until {}
                    }
                    done();
                    over.store(true, Ordering::Release);
                });
                while !over.load(Ordering::Acquire) {
                    c.drain().unwrap();
                }
            });
            c.drain().unwrap();
            let got = told();
            if got != "+1 -1 " {
                failed.push(format!("{wait} us between: {got:?}"));
            }
        }
        // With the mouse at rest as well, once the file manager lets go, and
        // with nothing to do until then.
        let mode = xproto::GrabMode::ASYNC;
        let mask = xproto::EventMask::NO_EVENT;
        let (none, now) = (x11rb::NONE, x11rb::CURRENT_TIME);
        let window = |class, x, width| {
            let w = user.generate_id().unwrap();
            let aux = xproto::CreateWindowAux::new().override_redirect(1);
            user.create_window(0, w, root, x, 0, width, 720, 0, class, 0, &aux)
                .unwrap();
            user.map_window(w).unwrap();
            w
        };
        let files = window(xproto::WindowClass::INPUT_OUTPUT, 0, 1280);
        let strip = window(xproto::WindowClass::INPUT_ONLY, 1264, 16);
        user.set_input_focus(xproto::InputFocus::PARENT, files, now)
            .unwrap();
        // Takes events for `ms`, and returns how often there were any.
        let serve = |c: &mut Ctx, ms: u64| {
            let mut woken = 0;
            let stop = Stop {
                flag: AtomicBool::new(false),
                wake: Wake::new().unwrap(),
            };
            thread::scope(|s| {
                s.spawn(|| {
                    thread::sleep(Duration::from_millis(ms));
                    stop.flag.store(true, Ordering::Release);
                    stop.wake.wake();
                });
                while !stop.flag.load(Ordering::Acquire) {
                    c.wait(&stop, Instant::now()).unwrap();
                    c.drain().unwrap();
                    woken += 1;
                }
            });
            woken - 1
        };
        // What stays where the cursor is kept as the button goes up, whether
        // the file manager holds the keyboard too, and which of its windows
        // holds them.
        for (stays, keyboard, by) in [
            (Some(true), false, root),
            (Some(true), true, files),
            (Some(false), false, files),
            (Some(false), true, root),
            (None, false, files),
            (None, true, files),
        ] {
            match stays {
                None => user.unmap_window(strip).unwrap(),
                Some(_) => user.map_window(strip).unwrap(),
            };
            done();
            c.x.release(edge);
            c.drain().unwrap();
            let got = user.grab_pointer(false, by, mask, mode, mode, none, none, now);
            let got = got.unwrap().reply().unwrap().status;
            assert_eq!(got, xproto::GrabStatus::SUCCESS);
            if keyboard {
                let got = user.grab_keyboard(false, by, now, mode, mode);
                let got = got.unwrap().reply().unwrap().status;
                assert_eq!(got, xproto::GrabStatus::SUCCESS);
            }
            let_go(&mut c, !keyboard);
            serve(&mut c, 20);
            if stays == Some(false) {
                user.unmap_window(strip).unwrap();
                done();
                serve(&mut c, 20);
            }
            let idle = serve(&mut c, 100);
            let tries = c.ungrabbed.expect("grabbed from another program").tries;
            user.ungrab_pointer(now).unwrap();
            done();
            let between = serve(&mut c, 50);
            if keyboard && c.ungrabbed.is_none() {
                failed.push(format!("{stays:?} {keyboard}: without the keyboard"));
            }
            let all = c.ungrabbed.map_or(tries, |u| u.tries);
            user.ungrab_keyboard(now).unwrap();
            done();
            serve(&mut c, 50);
            println!("{stays:?} {keyboard}: {tries} then {all} tries, woken {idle}, {between}");
            if c.ungrabbed.is_some() || idle != 0 || tries > 2 || all > tries + 2 {
                failed.push(format!(
                    "{stays:?} {keyboard}: grabbed {}, woken {idle} times while waiting, \
                     tries {tries}, {all}",
                    c.ungrabbed.is_none()
                ));
            }
        }
        server.end();
        assert!(failed.is_empty(), "{failed:#?}");
    }

    /// Starts an X server of its own, as the tests above.
    #[test]
    #[ignore = "needs Xvfb"]
    fn on_a_real_x_server_moves_go_out_while_more_are_still_read() {
        use crate::motion_tests::{client_socket, motion_out, take_strokes, taken};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let mut server = x_server();
        let sock = client_socket(Duration::from_millis(300));
        let (motion, client) = motion_out(&sock);
        take_strokes(&motion, false);
        let (mut c, rx) = remote_ctx(1, motion);
        let (user, screen) = RustConnection::connect(None).unwrap();
        let root = user.setup().roots[screen].root;
        let put = |ty: u8, detail: u8, x: i16| {
            user.xtest_fake_input(ty, detail, 0, root, x, 0, 0).unwrap();
        };
        let go = |x: i16| put(xproto::MOTION_NOTIFY_EVENT, 1, x);
        let done = || {
            user.get_input_focus().unwrap().reply().unwrap();
        };
        // What the client took, until nothing came for a while.
        let hear = |while_read: &mut dyn FnMut()| {
            let mut to = client.motion_receiver(sock.try_clone().unwrap());
            let over = AtomicBool::new(false);
            thread::scope(|s| {
                let hearing = s.spawn(|| {
                    let mut xs = Vec::new();
                    loop {
                        let last = over.load(Ordering::Acquire);
                        match to.recv() {
                            Ok((m, _)) => xs.push((Instant::now(), m.x)),
                            Err(_) if last => return xs,
                            Err(_) => {}
                        }
                    }
                });
                while_read();
                over.store(true, Ordering::Release);
                hearing.join().unwrap()
            })
        };
        go(2000);
        done();
        c.drain().unwrap();
        assert!(c.held.is_some(), "not on the client");
        go(600);
        done();
        c.drain().unwrap();
        while sock.recv(&mut [0; 2048]).is_ok() {}
        let start = c.engine.virtual_cursor().unwrap().0;

        // Read as they come: each goes out once, however long reading them
        // takes (the cursor is put back meanwhile, see [`DRIFT`]).
        let had = c.motion.sent();
        let mut xs = hear(&mut || {
            for _ in 0..50 {
                (0..4).for_each(|_| go(1));
                done();
                c.drain().unwrap();
            }
        });
        assert_eq!(c.motion.sent() - had, 200);
        xs.dedup_by_key(|x| x.1);
        let xs = Vec::from_iter(xs.iter().map(|x| x.1));
        assert_eq!(xs, Vec::from_iter(start + 1..=start + 200));

        // A backlog, as of a capture that did not run for a while.
        let had = c.motion.sent();
        for i in 0..20_000 {
            go(if i % 2 == 0 { 1 } else { -1 });
        }
        go(5);
        done();
        let began = Instant::now();
        let mut took = Duration::ZERO;
        let mut xs = hear(&mut || {
            c.drain().unwrap();
            took = began.elapsed();
        });
        let went = c.motion.sent() - had;
        assert_eq!(c.engine.virtual_cursor().unwrap().0 - start, 205);
        assert_eq!(
            xs.last().map(|x| x.1),
            Some(start + 205),
            "the client is elsewhere"
        );
        // Without the last one sent again.
        xs.dedup_by_key(|x| x.1);
        let last = xs.last().unwrap().0 - began;
        eprintln!("a backlog of {took:?}: {went} of 20001 went out, the last after {last:?}");

        // A stroke in one, with moves before it and after it.
        while rx.try_recv().is_ok() {}
        (0..400).for_each(|_| go(-1));
        go(200);
        go(200);
        put(xproto::BUTTON_PRESS_EVENT, 1, 0);
        (0..200).for_each(|_| go(1));
        done();
        c.drain().unwrap();
        let from = start + 205;
        let mut stroke = taken(&sock, &client, |m| m.held);
        put(xproto::BUTTON_RELEASE_EVENT, 1, 0);
        done();
        c.drain().unwrap();
        let mut buttons = Vec::new();
        for e in rx.try_iter() {
            if let Event::Send(Msg::ButtonAt {
                down, at, trail, ..
            }) = e
            {
                buttons.push((down, at.x - from));
                stroke.extend(trail.iter().map(|s| s.x));
            }
        }
        stroke.sort();
        stroke.dedup();
        stroke.retain(|x| *x > from);
        server.end();
        assert_eq!(buttons, [(true, 0), (false, 200)]);
        assert_eq!(stroke, Vec::from_iter(from + 1..=from + 200));

        // At most that many go out at once.
        let once = crate::QUEUE_MAX as u64;
        assert!(went > once, "{went} went out, all at the end of {took:?}");
    }

    /// Starts an X server of its own, as the tests above.
    #[test]
    #[ignore = "needs Xvfb"]
    fn on_a_real_x_server_moves_made_before_the_cursor_was_put_back_put_it_back_no_more() {
        use crate::motion_tests::{client_socket, motion_out};
        use x11rb::protocol::xtest::ConnectionExt as _;
        let _server = x_server();
        let sock = client_socket(Duration::from_millis(300));
        let (motion, _client) = motion_out(&sock);
        let (mut c, _rx) = remote_ctx(1, motion);
        let (user, screen) = RustConnection::connect(None).unwrap();
        let root = user.setup().roots[screen].root;
        let go = |x: i16| {
            user.xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 1, 0, root, x, 0, 0)
                .unwrap();
        };
        let done = || {
            user.get_input_focus().unwrap().reply().unwrap();
        };
        // How many requests a drain made: each puts the cursor back.
        let puts = |c: &mut Ctx| {
            let number = |c: &Ctx| {
                let asked = c.x.conn.get_input_focus().unwrap();
                let n = asked.sequence_number();
                asked.reply().unwrap();
                n
            };
            let had = number(c);
            // The X server may answer one connection before it writes the
            // last events to another.
            c.x.raw.get_input_focus().unwrap().reply().unwrap();
            c.drain().unwrap();
            number(c) - had - 1
        };
        let off = |held: (i32, i32)| {
            let p = user.query_pointer(root).unwrap().reply().unwrap();
            let (x, y) = (i32::from(p.root_x) - held.0, i32::from(p.root_y) - held.1);
            x.abs().max(y.abs())
        };
        go(2000);
        done();
        c.drain().unwrap();
        let held = c.held.expect("not on the client");
        go(600);
        done();
        puts(&mut c);
        // What putting it back made of moves.
        puts(&mut c);
        assert_eq!(off(held), 0);
        let start = c.engine.virtual_cursor().unwrap().0;

        // A backlog, all of it made before the first of it is read.
        (0..300).for_each(|_| go(1));
        done();
        assert_eq!(off(held), 300);
        assert_eq!(puts(&mut c), 1, "for 300 moves");
        assert_eq!(off(held), 0);
        assert_eq!(c.engine.virtual_cursor().unwrap().0 - start, 300);

        // Moves made after it.
        for _ in 0..3 {
            go(-100);
            done();
            assert_eq!(puts(&mut c), 1);
            assert_eq!(off(held), 0);
        }
        assert_eq!(c.engine.virtual_cursor().unwrap().0 - start, 0);

        // As far as the edge of the screen, and as if on past it.
        go(-500);
        done();
        assert_eq!(puts(&mut c), 1);
        go(1000);
        done();
        assert_eq!(off(held), 1279 - held.0);
        assert_eq!(puts(&mut c), 1);
        assert_eq!(off(held), 0);
        assert_eq!(c.engine.virtual_cursor().unwrap().0 - start, 500);
        go(-500);
        done();
        assert_eq!(puts(&mut c), 1);

        // After half as many requests as the 16 bits of an event's number
        // count, with no event in between.
        for i in 0..3 {
            for _ in 0..0x8000 {
                c.x.conn.no_operation().unwrap();
            }
            go(if i % 2 == 0 { -100 } else { 100 });
            done();
            assert_eq!(puts(&mut c), 1, "{i}");
            assert_eq!(off(held), 0);
        }
        go(100);
        done();
        assert_eq!(puts(&mut c), 1);

        // Moves made before those bits go round, put back for about there.
        for last in 0xfffa..=0xffff {
            while c.x.conn.no_operation().unwrap().sequence_number() & 0xffff != last {}
            c.x.conn.flush().unwrap();
            (0..200).for_each(|_| go(1));
            (0..200).for_each(|_| go(-1));
            go(100);
            done();
            assert_eq!(puts(&mut c), 1, "{last}");
            assert_eq!(off(held), 0);
            go(-100);
            done();
            assert_eq!(puts(&mut c), 1, "{last}");
        }
        assert_eq!(c.engine.virtual_cursor().unwrap().0 - start, 0);

        // Another program puts it elsewhere, before the capture reads that
        // it had moved, and after.
        for before in [true, false] {
            if before {
                (0..100).for_each(|_| go(1));
            }
            user.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, 3, 3)
                .unwrap();
            done();
            assert_eq!(puts(&mut c), 1, "moved before {before}");
            assert_eq!(off(held), 0);
        }
        go(-600);
        done();
        assert_eq!(puts(&mut c), 1);
        let start = c.engine.virtual_cursor().unwrap().0;

        // While it is read, back and forth, farther than the edge is.
        let over = AtomicBool::new(false);
        thread::scope(|s| {
            s.spawn(|| {
                for i in 0..40 {
                    (0..1000).for_each(|_| go(if i % 2 == 0 { 1 } else { -1 }));
                    done();
                }
                go(7);
                done();
                over.store(true, Ordering::Release);
            });
            while !over.load(Ordering::Acquire) {
                c.drain().unwrap();
            }
        });
        puts(&mut c);
        // What it was last put back for.
        puts(&mut c);
        assert!(off(held) <= DRIFT, "{} off", off(held));
        assert_eq!(c.engine.virtual_cursor().unwrap().0 - start, 7);
    }

    /// Starts an X server of its own, as the tests above, and changes how the
    /// cursor crosses for the whole process.
    #[test]
    #[ignore = "needs Xvfb"]
    fn on_a_real_x_server_held_keys_and_the_hotkey_take_the_cursor_over() {
        use proto::{Cross, Crossing};
        use x11rb::protocol::xtest::ConnectionExt as _;
        const CTRL: u8 = 37;
        const ALT: u8 = 64;
        const RIGHT: u8 = 114;
        const NUM_LOCK: u8 = 77;
        let _server = x_server();
        let plan = layout::Plan::new(vec![crate::Placement::unnamed(crate::Side::Right)]).unwrap();
        let live = Arc::new(layout::Live::new(plan.len()));
        live.set(
            0,
            Some(layout::Present {
                id: 7,
                size: crate::edge::Size { w: 800, h: 600 },
                scale_pct: 100,
                monitors: layout::Monitors::default(),
            }),
        );
        let (user, screen) = RustConnection::connect(None).unwrap();
        let root = user.setup().roots[screen].root;
        // The window in front, which gets the keys that are not Floe's.
        let window = user.generate_id().unwrap();
        user.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            0,
            0,
            100,
            100,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &xproto::CreateWindowAux::new()
                .event_mask(xproto::EventMask::KEY_PRESS | xproto::EventMask::EXPOSURE),
        )
        .unwrap();
        user.map_window(window).unwrap();
        user.flush().unwrap();
        while !matches!(user.wait_for_event().unwrap(), XEvent::Expose(_)) {}
        user.set_input_focus(xproto::InputFocus::NONE, window, x11rb::CURRENT_TIME)
            .unwrap();
        let typed = || {
            user.get_input_focus().unwrap().reply().unwrap();
            let mut keys = Vec::new();
            while let Some(e) = user.poll_for_event().unwrap() {
                if let XEvent::KeyPress(e) = e {
                    keys.push(e.detail);
                }
            }
            keys
        };
        let pointer = || {
            let p = user.query_pointer(root).unwrap().reply().unwrap();
            (p.root_x, p.root_y)
        };

        let (events, rx) = mpsc::channel();
        let capture = start_capture(CaptureParams {
            engine: Engine::new(layout::Shared {
                plan: Arc::new(plan),
                live,
            }),
            motion: MotionOut::start(Arc::default(), Arc::default()).unwrap(),
            events: events.clone(),
            sink: SinkSlot::default(),
            end: crate::CaptureEnd {
                run: 3,
                events,
                why: None,
            },
            may_ask: true,
            drag: crate::drag::DragState::new(),
        })
        .unwrap();
        let put = |ty: u8, detail: u8, x: i16| {
            user.xtest_fake_input(ty, detail, 0, root, x, 0, 0).unwrap();
            user.flush().unwrap();
            thread::sleep(Duration::from_millis(30));
        };
        let press = |k: u8| put(xproto::KEY_PRESS_EVENT, k, 0);
        let release = |k: u8| put(xproto::KEY_RELEASE_EVENT, k, 0);
        let push = |x: i16| put(xproto::MOTION_NOTIFY_EVENT, 1, x);
        // What the client was told, the moves left out.
        let told = || {
            thread::sleep(Duration::from_millis(100));
            rx.try_iter()
                .filter_map(|e| match e {
                    Event::Target(id) => Some(format!("target {id}")),
                    Event::Send(Msg::Enter { x, y }) => Some(format!("enter {x} {y}")),
                    Event::Send(Msg::Leave) => Some("leave".into()),
                    Event::Send(Msg::Key { code, down }) => Some(format!("key {code} {down}")),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let combo = |s: &str| Some(s.parse::<Combo>().unwrap());

        // Only with Ctrl held, which the client hears nothing of.
        crate::set_crossing(Crossing {
            cross: Cross::Held(combo("ctrl").unwrap()),
            next_screen: None,
        });
        push(2000);
        push(5);
        assert_eq!(told(), Vec::<String>::new());
        press(CTRL);
        assert_eq!(typed(), [CTRL]);
        push(5);
        let entered = told();
        assert_eq!(entered.len(), 2, "{entered:?}");
        assert!(entered[1].starts_with("enter 0 "), "{entered:?}");
        // It repeats, then goes up.
        thread::sleep(Duration::from_millis(900));
        release(CTRL);
        assert_eq!(told(), Vec::<String>::new());
        press(CTRL);
        release(CTRL);
        assert_eq!(told(), ["key 29 true", "key 29 false"]);
        // Back with none held.
        push(-10);
        assert_eq!(told(), ["leave"]);
        let keys = user.query_keymap().unwrap().reply().unwrap().keys;
        assert_eq!(keys, [0; 32], "a key is left down");
        typed();

        // The hotkey only, set while it runs; Num Lock does not matter.
        crate::set_crossing(Crossing {
            cross: Cross::HotkeyOnly,
            next_screen: combo("ctrl+alt+right"),
        });
        for num_lock in [false, true] {
            if num_lock {
                press(NUM_LOCK);
                release(NUM_LOCK);
                typed();
            }
            push(2000);
            assert_eq!(told(), Vec::<String>::new());
            press(CTRL);
            press(ALT);
            press(RIGHT);
            // Held on for as long as it takes to repeat.
            thread::sleep(Duration::from_millis(900));
            assert_eq!(told(), ["target 7", "enter 400 300"], "{num_lock}");
            release(RIGHT);
            release(ALT);
            release(CTRL);
            assert_eq!(told(), Vec::<String>::new());
            assert!(!typed().contains(&RIGHT), "the window got the hotkey");
            push(-3000);
            assert_eq!(told(), Vec::<String>::new());
            press(CTRL);
            press(ALT);
            press(RIGHT);
            thread::sleep(Duration::from_millis(900));
            assert_eq!(
                told(),
                [
                    "key 29 true",
                    "key 56 true",
                    "key 56 false",
                    "key 29 false",
                    "leave"
                ]
            );
            let size = user.get_geometry(root).unwrap().reply().unwrap();
            assert_eq!(
                pointer(),
                (size.width as i16 / 2, size.height as i16 / 2),
                "not in the middle"
            );
            release(RIGHT);
            release(ALT);
            release(CTRL);
            assert!(!typed().contains(&RIGHT), "the window got the hotkey");
        }

        // No hotkey any more: the key is the window's again.
        crate::set_crossing(Crossing::default());
        for k in [CTRL, ALT, RIGHT] {
            press(k);
        }
        assert_eq!(typed(), [CTRL, ALT, RIGHT]);
        for k in [RIGHT, ALT, CTRL] {
            release(k);
        }
        assert_eq!(told(), Vec::<String>::new());
        capture.stop();
    }

    #[test]
    fn fractions_add_up_to_256ths_of_a_pixel() {
        let mut a = Accum::default();
        assert_eq!(a.take(0.5, -0.25), (128, -64));
        assert_eq!(a.take(0.001, 0.0), (0, 0));
        assert_eq!(a.take(0.003, 0.0), (1, 0));
        assert_eq!(a.take(2.0, 0.0), (512, 0));
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn border_room_is_the_distance_to_the_nearest_border_line() {
        let one = [rect(0, 0, 1920, 1080)];
        assert_eq!(border_room((960, 540), &one), Some((959, 539)));
        assert_eq!(border_room((0, 1079), &one), Some((0, 0)));
        // Two monitors side by side: the shared border counts too.
        let two = [rect(0, 0, 1920, 1080), rect(1920, 0, 3840, 1080)];
        assert_eq!(border_room((1900, 540), &two), Some((19, 539)));
        assert_eq!(border_room((1930, 540), &two), Some((10, 539)));
        // Outside the desktop, or no monitor at all.
        assert_eq!(border_room((1920, 0), &one), None);
        assert_eq!(border_room((-1, 5), &one), None);
        assert_eq!(border_room((5, 5), &[]), None);
    }

    #[test]
    fn spares_lookups_only_while_motion_cannot_reach_a_border() {
        let one = [rect(0, 0, 1920, 1080)];
        let mut s = Spare::default();
        // Nothing looked up yet.
        assert!(s.needs_lookup(1.0, 0.0));
        s.looked_up((960, 540), &one);
        // 539 px of room up and down: 260 px of motion (520 with the slack,
        // 524 with the margin) still fits, 268 no longer does.
        assert!(!s.needs_lookup(0.0, 130.0));
        assert!(!s.needs_lookup(0.0, -130.0));
        assert!(!s.due());
        assert!(s.needs_lookup(0.0, 8.0));
        // Near a border every motion is looked up.
        s.looked_up((3, 540), &one);
        assert!(s.needs_lookup(0.0, 0.0));
        s.looked_up((1919, 540), &one);
        assert!(s.needs_lookup(0.25, 0.0));
        // A monitor change forgets the room.
        s.looked_up((960, 540), &one);
        s.forget();
        assert!(s.needs_lookup(0.0, 0.0));
    }

    #[test]
    fn an_old_lookup_is_redone() {
        let one = [rect(0, 0, 1920, 1080)];
        let mut s = Spare::default();
        s.looked_up((960, 540), &one);
        assert_eq!(s.due_in(), None, "nothing to wait for");
        assert!(!s.needs_lookup(1.0, 1.0));
        assert!(
            s.due_in()
                .is_some_and(|d| d > Duration::ZERO && d <= SPARE_FOR)
        );
        s.last = s.last.map(|(t, x, y)| (t - SPARE_FOR, x, y));
        assert!(s.due());
        assert!(s.needs_lookup(1.0, 1.0));
        s.looked_up((960, 540), &one);
        assert!(!s.due());
    }
}
