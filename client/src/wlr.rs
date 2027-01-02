//! wlroots injector (Sway, Hyprland, river, Wayfire): the compositor's own
//! virtual input protocols, on two threads of its own.
//!
//! The `inject` thread blocks on the commands and injects each batch as soon
//! as it arrives; the motion thread injects motion itself (see
//! `DirectMotion`). The `wayland` thread sleeps in `poll` on the Wayland
//! socket and on a [`Wake`], and reads the compositor's events. They share
//! the connection under a lock. Neither wakes up while nothing happens.
//!
//! A compositor that does not read for a moment lets the socket fill up.
//! Input is then kept on this side, only the newest position of moves in a
//! row, and the `wayland` thread sends it once the socket takes more. A
//! compositor that stays behind gets moves further apart (see [`Pace`]).
//!
//! These desktops have no RemoteDesktop portal with libei, so input goes in
//! through `zwlr_virtual_pointer_v1` (absolute motion over the whole output
//! layout, buttons, wheel) and `zwp_virtual_keyboard_v1` (evdev key codes).
//! The virtual keyboard gets the keymap the seat's keyboard has
//! (`wl_keyboard.keymap`), so keys come out in the user's layout; a seat
//! without a keyboard gets the layout named by `XKB_DEFAULT_LAYOUT`, else
//! US. The compositor does not work out modifiers from a virtual keyboard's
//! keys, so this side sends them, read from which keys of the keymap are
//! modifiers.
//!
//! The screen regions are the outputs in logical pixels: `zxdg_output_v1`
//! when the compositor has it, else position, mode and scale of `wl_output`.
//! They are watched, so an output change reaches the server.
//!
//! The clipboard is shared through data-control (see `clip::wlr`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::SUBPIXELS;
use proto::status::Status;
use proto::wake::Wake;
use rustix::event::{PollFd, PollFlags, poll};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use crate::ClientError;
use crate::cliplink::ClipLink;
use crate::ei::{Pace, Turn, only_moves};
use crate::inject::{
    Cmd, CmdReceiver, CmdSender, Ignored, InputCost, MoveNow, Op, Pos, Rect, Screen, Shared, State,
    cmd_channel, coalesce,
};
use crate::portal;
use crate::session::{Event, InjectorHandle};

const STATS_EVERY: Duration = Duration::from_secs(1);
/// Most bytes of requests written and not taken by the socket. Up to 1.22
/// the buffer of libwayland has 4096 bytes, and a request with no room there
/// while the socket is full breaks the connection; in newer ones it grows
/// without limit, and what the socket does not take is to stay in
/// [`Injector::pending`]. The rest is for `wl_seat.get_keyboard`, the one
/// request not counted (once, 12 bytes).
const BUFFER: usize = 4096 - 12;
/// Bytes of the requests that bind an output, let one go and set a keymap
/// with its modifiers.
const OUTPUT_ADD: usize = 52;
const OUTPUT_DROP: usize = 16;
const KEYMAP_SET: usize = 40;
/// A socket that is writable takes a full [`BUFFER`]. After this many
/// refusals in a row from one, the connection is broken: libwayland repeats
/// the error of a request it had no room for, which is the same one as for a
/// full socket.
const REFUSALS: u32 = 8;
/// Longest wait, once the command senders are gone, for a compositor that
/// does not read to take the last input (the release of what is held).
const LAST_WAIT: Duration = Duration::from_secs(1);
/// Longest wait for the portal to say what it has: this call may be the one
/// that starts it.
const PORTAL_WAIT: Duration = Duration::from_secs(25);
const NOTCH: i32 = proto::WHEEL_DELTA;
/// What one wheel notch scrolls, in `wl_pointer.axis` units (as libinput).
const NOTCH_AXIS: f64 = 15.0;
/// Largest keymap read from the seat.
const KEYMAP_MAX: u32 = 4 << 20;
/// X key codes (keymaps) are evdev key codes plus this.
const KEYCODE_OFFSET: u32 = 8;
const POINTER_MANAGER: &str = "zwlr_virtual_pointer_manager_v1";
const KEYBOARD_MANAGER: &str = "zwp_virtual_keyboard_manager_v1";
/// How much later one more virtual pointer move and frame before the newest
/// of a burst makes the newest (see [`crate::inject::STROKE_BUDGET`]). The
/// requests are only written, so it is not measured as it goes: taken as for
/// an X server, not measured on a compositor.
const MOVE_COST: InputCost = InputCost::new(Duration::from_micros(50));

fn log(msg: impl AsRef<str>) {
    proto::logln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Whether to inject through the compositor's wlroots protocols: the
/// RemoteDesktop portal cannot hand out libei (GNOME and KDE keep the portal),
/// and the compositor offers a virtual pointer and a virtual keyboard.
pub(crate) fn chosen() -> bool {
    let bus = zbus::connection::Builder::session().method_timeout(PORTAL_WAIT);
    let portal = proto::bus::Connection::open(bus)
        .map_err(|e| format!("session bus: {e}"))
        .and_then(|c| portal::check_remote_desktop(&c));
    if portal.is_ok() {
        return false;
    }
    match offered() {
        Ok(()) => {
            log(
                "no RemoteDesktop portal with libei; using the compositor's virtual pointer and keyboard",
            );
            true
        }
        Err(_) => false,
    }
}

/// Whether the compositor (`WAYLAND_DISPLAY`) offers both managers.
fn offered() -> Result<(), String> {
    let conn = Connection::connect_to_env().map_err(|e| e.to_string())?;
    let (globals, _queue) = registry_queue_init::<Wl>(&conn).map_err(|e| e.to_string())?;
    let missing = missing_globals(&globals);
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("the compositor has no {}", missing.join(" or ")))
    }
}

fn missing_globals(globals: &GlobalList) -> Vec<&'static str> {
    globals.contents().with_list(|list| {
        [POINTER_MANAGER, KEYBOARD_MANAGER]
            .into_iter()
            .filter(|want| !list.iter().any(|g| g.interface == *want))
            .collect()
    })
}

/// Connects to the compositor and starts the injector threads. The first
/// screen layout is sent as [`Event::Screen`] before this returns. The
/// returned thread ends when every command sender is dropped, after applying
/// what was queued, and once the `wayland` thread has ended.
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    let conn = Connection::connect_to_env()
        .map_err(|e| ClientError::Injector(format!("Wayland display: {e}")))?;
    crate::ei::keep_queue_short(&conn);
    let injector = open(conn, events, status)?;
    let clip = match clip::wlr::WlrClipboard::new()
        .map_err(|e| e.to_string())
        .and_then(|cb| {
            let protocol = cb.protocol();
            ClipLink::start(Box::new(cb))
                .map(|l| (l, protocol))
                .map_err(|e| e.to_string())
        }) {
        Ok((link, protocol)) => {
            log(format!("clipboard shared through {protocol}"));
            Some(Arc::new(link))
        }
        Err(e) => {
            log(format!("clipboard not shared: {e}"));
            None
        }
    };
    let screen = injector.state.screen().clone();
    let _ = injector.events.send(Event::Screen(screen));
    let (cmds, direct, thread) = spawn(injector)?;
    Ok((
        InjectorHandle {
            cmds,
            clip,
            direct: Some(direct),
        },
        thread,
    ))
}

/// Takes the seat, the outputs and the keymap of the compositor on `conn`,
/// and makes the virtual pointer and keyboard.
fn open(
    conn: Connection,
    events: Sender<Event>,
    status: Arc<Status>,
) -> Result<Injector, ClientError> {
    let fail =
        |what: &str, e: &dyn std::fmt::Display| ClientError::Injector(format!("{what}: {e}"));
    let (globals, mut queue) =
        registry_queue_init::<Wl>(&conn).map_err(|e| fail("Wayland registry", &e))?;
    let missing = missing_globals(&globals);
    if !missing.is_empty() {
        return Err(ClientError::Injector(format!(
            "the compositor has no {}",
            missing.join(" or ")
        )));
    }
    let qh = queue.handle();
    let bind_err = |e| fail("Wayland", &e);
    let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=4, ()).map_err(bind_err)?;
    let pointers: zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1 =
        globals.bind(&qh, 1..=2, ()).map_err(bind_err)?;
    let keyboards: zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1 =
        globals.bind(&qh, 1..=1, ()).map_err(bind_err)?;
    let mut wl = Wl {
        xdg: globals.bind(&qh, 1..=3, ()).ok(),
        outputs: Vec::new(),
        keyboard: None,
        keymap: None,
        keymap_new: false,
        outputs_changed: false,
        found: VecDeque::new(),
        gone: Vec::new(),
    };
    for g in globals.contents().clone_list() {
        if g.interface == "wl_output" {
            wl.add_output(globals.registry(), g.name, g.version, &qh);
        }
    }
    // Seat capabilities, output details and the keymap come in these.
    for _ in 0..2 {
        queue.roundtrip(&mut wl).map_err(|e| fail("Wayland", &e))?;
    }
    let screen = wl
        .screen()
        .ok_or_else(|| ClientError::Injector("the compositor shows no output".into()))?;
    let keymap = match wl.keymap.take() {
        Some(k) => {
            log(format!(
                "keymap from the seat's keyboard ({} bytes)",
                k.len()
            ));
            k
        }
        None => {
            let (k, layout) = fallback_keymap();
            log(format!(
                "the seat has no keyboard; keymap with layout {layout}"
            ));
            k
        }
    };
    wl.keymap_new = false;
    let pointer = pointers.create_virtual_pointer(Some(&seat), &qh, ());
    let keyboard = keyboards.create_virtual_keyboard(&seat, &qh, ());
    upload_keymap(&keyboard, &keymap).map_err(|e| fail("keymap", &e))?;
    queue.roundtrip(&mut wl).map_err(|e| fail("Wayland", &e))?;
    log(format!(
        "wlroots session: virtual pointer v{}, virtual keyboard, {} output(s), {}",
        pointers.version(),
        wl.outputs.len(),
        if wl.xdg.is_some() {
            "xdg-output"
        } else {
            "no xdg-output"
        }
    ));
    let wake = Arc::new(Wake::new().map_err(|e| fail("eventfd", &e))?);
    Ok(Injector {
        conn,
        queue,
        wl,
        pointer,
        keyboard,
        mods: Mods::new(&keymap),
        keymap,
        state: State::new(screen),
        wheel: Wheel::default(),
        events,
        status,
        moves: 0,
        coalesced: 0,
        stats_at: Instant::now(),
        ignored_logged: Ignored::default(),
        ops: Vec::new(),
        places: Vec::new(),
        pending: VecDeque::new(),
        unsent: 0,
        full: false,
        pace: Pace::default(),
        refused: 0,
        wake,
    })
}

/// Starts the threads of `injector`: its commands, the way in for the motion
/// thread, and the thread to join.
#[allow(clippy::type_complexity)]
fn spawn(
    injector: Injector,
) -> std::io::Result<(CmdSender, Arc<Shared<Injector>>, JoinHandle<()>)> {
    let (tx, rx) = cmd_channel();
    let (conn, wake) = (injector.conn.clone(), injector.wake.clone());
    let events = injector.events.clone();
    let shared = Arc::new(Shared::new(injector, &rx));
    let stop = Arc::new(AtomicBool::new(false));
    let (wl_shared, wl_wake, wl_stop) = (shared.clone(), wake.clone(), stop.clone());
    let wl_events = events.clone();
    let direct = shared.clone();
    let thread = thread::Builder::new()
        .name("inject".into())
        .spawn(move || {
            proto::prio::raise_current_thread("inject");
            let reading = thread::Builder::new()
                .name("wayland".into())
                .spawn(move || {
                    proto::prio::raise_current_thread("wayland");
                    if let Some(why) = watch(&wl_shared, &conn, &wl_wake, &wl_stop) {
                        let _ = wl_events.send(Event::InjectorFailed(why));
                    }
                });
            let reading = match reading {
                Ok(t) => t,
                Err(e) => {
                    let _ = events.send(Event::InjectorFailed(format!("wayland thread: {e}")));
                    return;
                }
            };
            let why = run(&shared, &rx);
            // The `wayland` thread sends what is left, unless it ended.
            let end = Instant::now() + LAST_WAIT;
            let waits = |inj: &Injector| inj.full || !inj.pending.is_empty();
            while waits(&shared.lock()) && !reading.is_finished() && Instant::now() < end {
                thread::sleep(Duration::from_millis(5));
            }
            stop.store(true, Ordering::Release);
            wake.wake();
            let _ = reading.join();
            let _ = events.send(Event::InjectorFailed(why));
        })?;
    Ok((tx, direct, thread))
}

/// Gives `keyboard` the keymap `text` (NUL-terminated, as `wl_keyboard`
/// hands it out).
fn upload_keymap(
    keyboard: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    text: &[u8],
) -> std::io::Result<()> {
    let fd = rustix::fs::memfd_create("floe-keymap", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut file = File::from(fd);
    file.write_all(text)?;
    keyboard.keymap(
        wl_keyboard::KeymapFormat::XkbV1.into(),
        file.as_fd(),
        text.len() as u32,
    );
    Ok(())
}

/// A keymap for a seat without a keyboard: the first layout and variant of
/// `XKB_DEFAULT_LAYOUT` and `XKB_DEFAULT_VARIANT` (US when unset), compiled
/// by the compositor from the system's XKB files. Returns it and the layout.
fn fallback_keymap() -> (Vec<u8>, String) {
    let var = |name| std::env::var(name).unwrap_or_default();
    keymap_for(&var("XKB_DEFAULT_LAYOUT"), &var("XKB_DEFAULT_VARIANT"))
}

fn keymap_for(layouts: &str, variants: &str) -> (Vec<u8>, String) {
    // Only names: anything else could break out of the include string.
    let first = |s: &str| {
        let f = s.split(',').next().unwrap_or("").trim().to_owned();
        let name = f
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if name { f } else { String::new() }
    };
    let layout = match first(layouts) {
        l if l.is_empty() => "us".to_owned(),
        l => l,
    };
    let symbols = match first(variants) {
        v if v.is_empty() => layout.clone(),
        v => format!("{layout}({v})"),
    };
    let text = format!(
        "xkb_keymap {{\n\
         \txkb_keycodes {{ include \"evdev+aliases(qwerty)\" }};\n\
         \txkb_types {{ include \"complete\" }};\n\
         \txkb_compat {{ include \"complete\" }};\n\
         \txkb_symbols {{ include \"pc+{symbols}+inet(evdev)\" }};\n\
         }};\n\0"
    );
    (text.into_bytes(), symbols)
}

/// Reads the keymap the seat's keyboard handed out.
fn read_keymap(fd: OwnedFd, size: u32) -> std::io::Result<Vec<u8>> {
    if size == 0 || size > KEYMAP_MAX {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!("keymap of {size} bytes"),
        ));
    }
    let mut buf = vec![0u8; size as usize];
    File::from(fd).read_exact_at(&mut buf, 0)?;
    Ok(buf)
}

// ---- modifiers ----

const MOD_SHIFT: u32 = 1 << 0;
const MOD_LOCK: u32 = 1 << 1;
const MOD_CONTROL: u32 = 1 << 2;
const MOD_MOD1: u32 = 1 << 3;
const MOD_MOD2: u32 = 1 << 4;
const MOD_MOD3: u32 = 1 << 5;
const MOD_MOD4: u32 = 1 << 6;
const MOD_MOD5: u32 = 1 << 7;

/// What a modifier key does: sets `mask` while held, or toggles it in the
/// locked modifiers on each press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ModKey {
    mask: u32,
    lock: bool,
}

fn real_mod(name: &str) -> Option<u32> {
    Some(match name.to_ascii_lowercase().as_str() {
        "shift" => MOD_SHIFT,
        "lock" => MOD_LOCK,
        "control" => MOD_CONTROL,
        "mod1" => MOD_MOD1,
        "mod2" => MOD_MOD2,
        "mod3" => MOD_MOD3,
        "mod4" => MOD_MOD4,
        "mod5" => MOD_MOD5,
        _ => return None,
    })
}

/// The modifier a key with first-level keysym `sym` sets when the keymap's
/// modifier map does not name the key itself. These are the mappings every
/// XKB keymap made from xkeyboard-config has. `sym` is a keysym name or, as
/// wlroots writes keymaps out, its value in hex.
fn sym_mod(sym: &str) -> Option<ModKey> {
    let value = match sym.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => match sym {
            "Shift_L" => 0xffe1,
            "Shift_R" => 0xffe2,
            "Control_L" => 0xffe3,
            "Control_R" => 0xffe4,
            "Caps_Lock" => 0xffe5,
            "Meta_L" => 0xffe7,
            "Meta_R" => 0xffe8,
            "Alt_L" => 0xffe9,
            "Alt_R" => 0xffea,
            "Super_L" => 0xffeb,
            "Super_R" => 0xffec,
            "Hyper_L" => 0xffed,
            "Hyper_R" => 0xffee,
            "Num_Lock" => 0xff7f,
            "Mode_switch" => 0xff7e,
            "ISO_Level3_Shift" => 0xfe03,
            "ISO_Level5_Shift" => 0xfe11,
            _ => return None,
        },
    };
    let (mask, lock) = match value {
        0xffe1 | 0xffe2 => (MOD_SHIFT, false),
        0xffe5 => (MOD_LOCK, true),
        0xffe3 | 0xffe4 => (MOD_CONTROL, false),
        0xffe7..=0xffea => (MOD_MOD1, false),
        0xff7f => (MOD_MOD2, true),
        0xfe11 => (MOD_MOD3, false),
        0xffeb..=0xffee => (MOD_MOD4, false),
        0xfe03 | 0xff7e => (MOD_MOD5, false),
        _ => return None,
    };
    Some(ModKey { mask, lock })
}

/// The modifier keys of a keymap in the text form compositors hand out
/// (`xkb_keymap_get_as_string`), by evdev key code. A key in the modifier
/// map sets that modifier; other keys by their first keysym (AltGr sets
/// Mod5 through `ISO_Level3_Shift`). Empty when the text has no key codes.
fn modifier_keys(keymap: &str) -> HashMap<u32, ModKey> {
    let mut codes: HashMap<&str, u32> = HashMap::new();
    let mut aliases: Vec<(&str, &str)> = Vec::new();
    let mut modmap: HashMap<&str, u32> = HashMap::new();
    let mut syms: HashMap<&str, String> = HashMap::new();
    let mut section = "";
    let mut lines = keymap.lines().peekable();
    while let Some(line) = lines.next() {
        let t = line.trim();
        for s in [
            "xkb_keycodes",
            "xkb_types",
            "xkb_compatibility",
            "xkb_symbols",
        ] {
            if t.starts_with(s) {
                section = s;
            }
        }
        if section == "xkb_keycodes" {
            // `<AC01> = 38;` and `alias <AC12> = <BKSL>;`
            if let Some(rest) = t.strip_prefix("alias ") {
                if let Some((a, b)) = rest.split_once('=') {
                    aliases.push((key_name(a), key_name(b)));
                }
            } else if t.starts_with('<')
                && let Some((name, code)) = t.split_once('=')
                && let Ok(code) = code.trim().trim_end_matches(';').trim().parse::<u32>()
            {
                codes.insert(key_name(name), code);
            }
        } else if section == "xkb_symbols" {
            if let Some(rest) = t.strip_prefix("modifier_map ") {
                // `modifier_map Mod1 { <LALT>, <META> };`
                if let Some((m, keys)) = rest.split_once('{')
                    && let Some(mask) = real_mod(m.trim())
                {
                    for k in keys.trim_end_matches(';').trim_end_matches('}').split(',') {
                        let k = k.trim();
                        if k.starts_with('<') {
                            *modmap.entry(key_name(k)).or_default() |= mask;
                        }
                    }
                }
            } else if let Some(rest) = t.strip_prefix("key ") {
                // `key <LFSH> { [ Shift_L ] };` or the symbols on the next
                // lines, after `symbols[1]=`.
                let name = key_name(rest.split('{').next().unwrap_or(""));
                let mut body = rest.to_owned();
                while !body.contains("};") {
                    let Some(next) = lines.next() else { break };
                    body.push(' ');
                    body.push_str(next.trim());
                }
                if let Some(sym) = first_symbol(&body) {
                    syms.insert(name, sym_of(&body, sym).to_owned());
                }
            }
        }
    }
    for (alias, real) in aliases {
        if let Some(&c) = codes.get(real) {
            codes.entry(alias).or_insert(c);
        }
    }
    let mut out = HashMap::new();
    for (name, code) in &codes {
        let Some(evdev) = code.checked_sub(KEYCODE_OFFSET) else {
            continue;
        };
        let by_sym = syms.get(name).and_then(|s| sym_mod(s));
        let key = match (modmap.get(name), by_sym) {
            (Some(&mask), s) => ModKey {
                mask,
                lock: s.is_some_and(|s| s.lock),
            },
            (None, Some(s)) => s,
            (None, None) => continue,
        };
        out.insert(evdev, key);
    }
    out
}

fn key_name(s: &str) -> &str {
    s.trim()
        .trim_end_matches(';')
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
}

/// Where the first keysym of a key body starts: after the first `[` that
/// opens a symbol list (followed by a space, unlike `symbols[1]`).
fn first_symbol(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    (0..bytes.len())
        .find(|&i| bytes[i] == b'[' && bytes.get(i + 1).is_some_and(|b| *b == b' ' || *b == b'\t'))
}

fn sym_of(body: &str, at: usize) -> &str {
    body[at + 1..]
        .trim_start()
        .split(|c: char| c == ',' || c == ']' || c.is_whitespace())
        .next()
        .unwrap_or("")
}

/// The usual modifier keys, for a keymap this side cannot read.
fn default_modifier_keys() -> HashMap<u32, ModKey> {
    let k = |mask, lock| ModKey { mask, lock };
    HashMap::from([
        (42, k(MOD_SHIFT, false)),   // KEY_LEFTSHIFT
        (54, k(MOD_SHIFT, false)),   // KEY_RIGHTSHIFT
        (58, k(MOD_LOCK, true)),     // KEY_CAPSLOCK
        (29, k(MOD_CONTROL, false)), // KEY_LEFTCTRL
        (97, k(MOD_CONTROL, false)), // KEY_RIGHTCTRL
        (56, k(MOD_MOD1, false)),    // KEY_LEFTALT
        (100, k(MOD_MOD1, false)),   // KEY_RIGHTALT
        (69, k(MOD_MOD2, true)),     // KEY_NUMLOCK
        (125, k(MOD_MOD4, false)),   // KEY_LEFTMETA
        (126, k(MOD_MOD4, false)),   // KEY_RIGHTMETA
    ])
}

/// The modifier state the virtual keyboard reports.
#[derive(Debug)]
struct Mods {
    keys: HashMap<u32, ModKey>,
    /// Modifier keys held down, with what each sets.
    held: BTreeMap<u32, u32>,
    locked: u32,
}

impl Mods {
    fn new(keymap: &[u8]) -> Mods {
        let mut keys = modifier_keys(&String::from_utf8_lossy(keymap));
        if keys.is_empty() {
            keys = default_modifier_keys();
        }
        Mods {
            keys,
            held: BTreeMap::new(),
            locked: 0,
        }
    }

    /// Takes the modifier keys of a new keymap; keeps what is held and locked.
    fn set_keymap(&mut self, keymap: &[u8]) {
        self.keys = Mods::new(keymap).keys;
    }

    /// Updates the state for evdev key `code`; true when it changed.
    fn key(&mut self, code: u32, down: bool) -> bool {
        let Some(k) = self.keys.get(&code).copied() else {
            return false;
        };
        if k.lock {
            if down {
                self.locked ^= k.mask;
            }
            return down;
        }
        if down {
            self.held.insert(code, k.mask) != Some(k.mask)
        } else {
            self.held.remove(&code).is_some()
        }
    }

    fn depressed(&self) -> u32 {
        self.held.values().fold(0, |a, m| a | m)
    }
}

// ---- wheel ----

/// Wheel amounts not yet a whole notch, per axis.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Wheel {
    x: i32,
    y: i32,
}

impl Wheel {
    /// Adds a scroll (120 per notch, positive = down / right, as
    /// [`Op::Scroll`]) and returns the whole notches to send per axis, (x, y).
    /// What is left over waits for the next scroll the same way: part of a
    /// notch sent as a continuous scroll goes 1.5 times as far in Qt, GTK 3
    /// and Xwayland and runs a wheel binding of Sway each time. A turn the
    /// other way starts anew, as in the kernel and wlroots, or what is left
    /// would swallow its first notch.
    fn notches(&mut self, dx: i32, dy: i32) -> (i32, i32) {
        let take = |rest: &mut i32, d: i32| {
            if rest.signum() == -d.signum() {
                *rest = 0;
            }
            *rest = rest.saturating_add(d);
            let n = *rest / NOTCH;
            *rest -= n * NOTCH;
            n
        };
        let nx = take(&mut self.x, dx);
        let ny = take(&mut self.y, dy);
        (nx, ny)
    }
}

/// `motion_absolute` arguments for a point in compositor coordinates: the
/// position in the layout's bounding box and its extent, both in
/// 1/[`SUBPIXELS`] of a pixel, so the point keeps its fractions.
fn absolute(bounds: Rect, x: f32, y: f32) -> (u32, u32, u32, u32) {
    let one = i64::from(SUBPIXELS);
    let extent = |len: u32| (i64::from(len.max(1)) * one).min(i64::from(u32::MAX));
    let along = |v: f32, origin: i32, len: u32| {
        let at = (f64::from(v) * one as f64).round() as i64 - i64::from(origin) * one;
        at.clamp(0, extent(len) - 1) as u32
    };
    (
        along(x, bounds.x, bounds.w),
        along(y, bounds.y, bounds.h),
        extent(bounds.w) as u32,
        extent(bounds.h) as u32,
    )
}

// ---- outputs ----

/// What the compositor said about an output.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct OutInfo {
    /// `wl_output.geometry` position.
    pos: (i32, i32),
    /// Current mode, in pixels.
    mode: (i32, i32),
    scale: i32,
    /// Rotated by 90 or 270 degrees.
    turned: bool,
    /// `zxdg_output_v1` position and size, in logical pixels.
    logical_pos: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
}

impl OutInfo {
    /// The mode as it lies in the layout, in pixels.
    fn pixels(&self) -> (i32, i32) {
        if self.turned {
            (self.mode.1, self.mode.0)
        } else {
            self.mode
        }
    }

    /// The area of the layout it shows, in logical pixels.
    fn region(&self) -> Option<Rect> {
        let (x, y) = self.logical_pos.unwrap_or(self.pos);
        let (w, h) = self.logical_size.unwrap_or_else(|| {
            let s = self.scale.max(1);
            let (w, h) = self.pixels();
            (w / s, h / s)
        });
        (w > 0 && h > 0).then(|| Rect {
            x,
            y,
            w: w as u32,
            h: h as u32,
        })
    }

    /// Pixels per logical pixel, in percent: fractional scales show only as
    /// the mode against the logical size.
    fn scale_pct(&self) -> u16 {
        let (pw, _) = self.pixels();
        match self.logical_size {
            Some((lw, _)) if lw > 0 && pw > 0 => {
                ((f64::from(pw) * 100.0 / f64::from(lw)).round() as u16).max(1)
            }
            _ => (self.scale.max(1) * 100).min(i32::from(u16::MAX)) as u16,
        }
    }
}

struct Output {
    global: u32,
    wl: wl_output::WlOutput,
    xdg: Option<zxdg_output_v1::ZxdgOutputV1>,
    info: OutInfo,
}

/// What the Wayland events update.
struct Wl {
    xdg: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    outputs: Vec<Output>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// The seat's keymap, as it last came.
    keymap: Option<Vec<u8>>,
    keymap_new: bool,
    outputs_changed: bool,
    /// Outputs that came and are not bound yet, and those that went and are
    /// not let go yet: that takes requests, which wait for room.
    found: VecDeque<(wl_registry::WlRegistry, u32, u32)>,
    gone: Vec<Output>,
}

impl Wl {
    fn add_output(
        &mut self,
        registry: &wl_registry::WlRegistry,
        global: u32,
        version: u32,
        qh: &QueueHandle<Wl>,
    ) {
        let wl: wl_output::WlOutput = registry.bind(global, version.min(4), qh, global);
        let xdg = self.xdg.as_ref().map(|m| m.get_xdg_output(&wl, qh, global));
        self.outputs.push(Output {
            global,
            wl,
            xdg,
            info: OutInfo {
                scale: 1,
                ..OutInfo::default()
            },
        });
    }

    fn output(&mut self, global: u32) -> Option<&mut OutInfo> {
        self.outputs
            .iter_mut()
            .find(|o| o.global == global)
            .map(|o| &mut o.info)
    }

    /// Every output's region, with the largest scale.
    fn screen(&self) -> Option<Screen> {
        let regions = self
            .outputs
            .iter()
            .filter_map(|o| o.info.region())
            .collect();
        let scale = self
            .outputs
            .iter()
            .map(|o| o.info.scale_pct())
            .max()
            .unwrap_or(100);
        Screen::new(regions).map(|s| s.with_scale_pct(scale))
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Wl {
    fn event(
        wl: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" => wl.found.push_back((registry.clone(), name, version)),
            wl_registry::Event::GlobalRemove { name } => {
                wl.found.retain(|(_, n, _)| *n != name);
                if let Some(i) = wl.outputs.iter().position(|o| o.global == name) {
                    let o = wl.outputs.remove(i);
                    wl.gone.push(o);
                    wl.outputs_changed = true;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Wl {
    fn event(
        wl: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let done = matches!(event, wl_output::Event::Done);
        let Some(info) = wl.output(*global) else {
            return;
        };
        match event {
            wl_output::Event::Geometry {
                x, y, transform, ..
            } => {
                info.pos = (x, y);
                info.turned = matches!(
                    transform,
                    WEnum::Value(
                        wl_output::Transform::_90
                            | wl_output::Transform::_270
                            | wl_output::Transform::Flipped90
                            | wl_output::Transform::Flipped270
                    )
                );
            }
            wl_output::Event::Mode {
                flags,
                width,
                height,
                ..
            } => {
                if let WEnum::Value(f) = flags
                    && f.contains(wl_output::Mode::Current)
                {
                    info.mode = (width, height);
                }
            }
            wl_output::Event::Scale { factor } => info.scale = factor,
            _ => {}
        }
        if done {
            wl.outputs_changed = true;
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, u32> for Wl {
    fn event(
        wl: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let done = matches!(event, zxdg_output_v1::Event::Done);
        let Some(info) = wl.output(*global) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => info.logical_pos = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                info.logical_size = Some((width, height))
            }
            _ => {}
        }
        if done {
            wl.outputs_changed = true;
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Wl {
    fn event(
        wl: &mut Self,
        seat: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(caps),
        } = event
            && caps.contains(wl_seat::Capability::Keyboard)
            && wl.keyboard.is_none()
        {
            wl.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Wl {
    fn event(
        wl: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap {
            format: WEnum::Value(wl_keyboard::KeymapFormat::XkbV1),
            fd,
            size,
        } = event
        {
            match read_keymap(fd, size) {
                Ok(k) => {
                    wl.keymap = Some(k);
                    wl.keymap_new = true;
                }
                Err(e) => log(format!("reading the seat's keymap: {e}")),
            }
        }
    }
}

delegate_noop!(Wl: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
delegate_noop!(Wl: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
delegate_noop!(Wl: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
delegate_noop!(Wl: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
delegate_noop!(Wl: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);

fn now_ms() -> u32 {
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    (t.tv_sec as u64 * 1_000 + t.tv_nsec as u64 / 1_000_000) as u32
}

struct Injector {
    conn: Connection,
    queue: EventQueue<Wl>,
    wl: Wl,
    pointer: zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
    keyboard: zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    /// The keymap the virtual keyboard has.
    keymap: Vec<u8>,
    mods: Mods,
    state: State,
    wheel: Wheel,
    events: Sender<Event>,
    status: Arc<Status>,
    moves: u64,
    coalesced: u64,
    stats_at: Instant,
    ignored_logged: Ignored,
    /// Kept from batch to batch and path to path, so they allocate nothing.
    ops: Vec<Op>,
    places: Vec<Pos>,
    /// Operations not written to the connection yet, in order, with when
    /// they came ([`now_ms`]); empty unless `full` or moves go apart (see
    /// [`Pace`]). A scroll in it is whole notches.
    pending: VecDeque<(u32, Op)>,
    /// Most bytes the library may still hold; at most [`BUFFER`].
    unsent: usize,
    /// The socket did not take everything written: the compositor is not
    /// reading. Until the `wayland` thread has it all sent, input waits in
    /// `pending`.
    full: bool,
    pace: Pace,
    /// Flushes in a row that a writable socket refused (see [`REFUSALS`]).
    refused: u32,
    /// Wakes the `wayland` thread, to wait for room in the socket or to end.
    wake: Arc<Wake>,
}

/// The `inject` thread: runs until the connection side goes away or the
/// Wayland connection breaks; returns why.
fn run(shared: &Shared<Injector>, rx: &CmdReceiver) -> String {
    let mut batch = Vec::new();
    loop {
        // Waits without limit unless a rate line is due.
        let due = shared.lock().stats_due();
        let first = match due {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(left) => rx.recv_timeout(left),
        };
        match first {
            Ok(c) => {
                batch.push(c);
                batch.extend(rx.try_iter());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return "stopped".into(),
        }
        let mut inj = shared.lock();
        inj.start_window();
        let received = batch.len();
        let applied = inj.apply(&mut batch);
        rx.applied(received);
        batch.clear();
        if let Err(why) = applied {
            return why;
        }
        inj.log_stats();
    }
}

/// The `wayland` thread: reads the compositor's events, and sends what waits
/// for room in the socket. Runs until the `inject` thread ends (`None`) or
/// the Wayland connection breaks (`Some(why)`).
fn watch(
    shared: &Shared<Injector>,
    conn: &Connection,
    wake: &Wake,
    stop: &AtomicBool,
) -> Option<String> {
    loop {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        let turn = match shared.lock().step() {
            Ok(turn) => turn,
            Err(why) => return Some(why),
        };
        if let Err(e) = wait(conn, wake, turn) {
            return Some(format!("Wayland poll: {e}"));
        }
    }
}

/// Blocks until the compositor sent something (or went away), a wake came
/// or it is the turn of what waits.
fn wait(conn: &Connection, wake: &Wake, turn: Turn) -> std::io::Result<()> {
    let fd = conn.as_fd();
    match turn {
        Turn::Send => return wake.wait(fd, None).map(|_| ()),
        Turn::After(left) => return wake.wait(fd, Some(left)).map(|_| ()),
        Turn::Room => {}
    }
    let mut fds = [
        PollFd::new(&fd, PollFlags::IN | PollFlags::OUT),
        PollFd::new(wake, PollFlags::IN),
    ];
    match poll(&mut fds, None) {
        Ok(_) | Err(rustix::io::Errno::INTR) => {}
        Err(e) => return Err(e.into()),
    }
    // Uses up a wake that came.
    wake.wait(fd, Some(Duration::ZERO)).map(|_| ())
}

pub(crate) fn writable(conn: impl AsFd) -> bool {
    let fd = conn.as_fd();
    let mut fds = [PollFd::new(&fd, PollFlags::OUT)];
    poll(&mut fds, Some(&Default::default())).is_ok_and(|n| n > 0)
}

/// Bytes of the requests [`Injector::write`] makes for `op`, at most.
fn size(op: &Op) -> usize {
    match op {
        Op::MoveTo { .. } => 28 + 8,
        Op::Button { .. } => 20 + 8,
        Op::Scroll { dx, dy } => 12 + 24 * (usize::from(*dx != 0) + usize::from(*dy != 0)) + 8,
        // With the modifiers.
        Op::Key { .. } => 20 + 24,
    }
}

impl Injector {
    /// What the `wayland` thread does each time it wakes up: reads the
    /// compositor's events and sends what waits, as far as it is its turn.
    /// [`Turn::Send`]: nothing is left.
    fn step(&mut self) -> Result<Turn, String> {
        self.read_wayland()?;
        self.check_screen();
        if self.full {
            self.flush()?;
        }
        if !self.full {
            self.pace.room(Instant::now());
        }
        self.check_outputs()?;
        self.check_keymap()?;
        if !self.full && !self.pending.is_empty() && self.moves_wait() {
            let turn = self.pace.turn(Instant::now(), || writable(&self.conn));
            if turn != Turn::Send {
                return Ok(turn);
            }
        }
        self.send_pending()?;
        Ok(if self.full { Turn::Room } else { Turn::Send })
    }

    /// Whether nothing but moves is in `pending`.
    fn moves_wait(&self) -> bool {
        only_moves(self.pending.iter().map(|(_, op)| op))
    }

    /// Hands what is written to the compositor. A socket with no room is no
    /// error: the library keeps the rest, and the `wayland` thread goes on
    /// once there is room.
    fn flush(&mut self) -> Result<(), String> {
        match self.queue.flush() {
            Ok(()) => {
                self.unsent = 0;
                self.full = false;
                self.refused = 0;
            }
            Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {
                if writable(&self.conn) {
                    self.refused += 1;
                    if self.refused >= REFUSALS {
                        return Err("Wayland connection: a request found no room".into());
                    }
                } else {
                    self.refused = 0;
                }
                if !self.full {
                    self.full = true;
                    self.pace.full(Instant::now());
                    self.wake.wake();
                }
            }
            Err(e) => return Err(format!("Wayland connection: {e}")),
        }
        Ok(())
    }

    /// Queues `op` behind what waits. While the socket is full or moves go
    /// apart, a move replaces the move right before it, unless both are of a
    /// stroke (see [`Pace::picked`]).
    fn queue_op(&mut self, t: u32, op: Op) {
        self.pace.came(&op);
        if (self.full || self.pace.apart(Instant::now()))
            && matches!(op, Op::MoveTo { .. })
            && let Some(last @ (_, Op::MoveTo { .. })) = self.pending.back_mut()
            && !self.pace.keeps(Instant::now())
        {
            *last = (t, op);
            return;
        }
        self.pending.push_back((t, op));
        if self.pace.many() {
            self.pick_pending();
        }
    }

    /// Leaves out the moves of a stroke its shape does not take.
    fn pick_pending(&mut self) {
        if let Some(goes) = self
            .pace
            .picked(Instant::now(), self.pending.iter().map(|(_, op)| op))
        {
            let mut goes = goes.into_iter();
            self.pending.retain(|_| goes.next() == Some(true));
        }
    }

    /// Whether requests of `bytes` may be written now; counts them.
    fn reserve(&mut self, bytes: usize) -> Result<bool, String> {
        if !self.full && self.unsent + bytes > BUFFER {
            self.flush()?;
        }
        if self.full {
            return Ok(false);
        }
        self.unsent += bytes;
        Ok(true)
    }

    /// [`Injector::send_pending`] for what was just queued, but moves alone
    /// are left to the `wayland` thread while they go apart.
    fn send_queued(&mut self) -> Result<(), String> {
        if !self.full && self.pace.apart(Instant::now()) && self.moves_wait() {
            if self.pace.ask() {
                self.wake.wake();
            }
            return Ok(());
        }
        self.send_pending()?;
        self.pace.moved(Instant::now(), || writable(&self.conn));
        Ok(())
    }

    /// Writes and flushes what waits, until the socket is full.
    fn send_pending(&mut self) -> Result<(), String> {
        if !self.full {
            self.pick_pending();
        }
        while let Some(&(t, op)) = self.pending.front() {
            if !self.reserve(size(&op))? {
                return Ok(());
            }
            self.pending.pop_front();
            self.pace.goes(&op);
            self.write(t, op);
        }
        self.pace.sent();
        if self.full { Ok(()) } else { self.flush() }
    }

    /// Dispatches the events that came in, without waiting for more.
    fn read_wayland(&mut self) -> Result<(), String> {
        let broken = |e: &dyn std::fmt::Display| format!("Wayland connection: {e}");
        self.queue
            .dispatch_pending(&mut self.wl)
            .map_err(|e| broken(&e))?;
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(broken(&e)),
            }
        }
        self.queue
            .dispatch_pending(&mut self.wl)
            .map(|_| ())
            .map_err(|e| broken(&e))
    }

    /// Gives the virtual keyboard the seat's keymap when it changed (the
    /// user switched layouts). The seat also reports the virtual keyboard's
    /// own keymap once its keys are used; that is the same one.
    fn check_keymap(&mut self) -> Result<(), String> {
        if !self.wl.keymap_new || !self.reserve(KEYMAP_SET)? {
            return Ok(());
        }
        self.wl.keymap_new = false;
        let Some(k) = self.wl.keymap.take() else {
            return Ok(());
        };
        if k == self.keymap {
            return Ok(());
        }
        match upload_keymap(&self.keyboard, &k) {
            Ok(()) => {
                log(format!("keymap changed ({} bytes)", k.len()));
                self.mods.set_keymap(&k);
                self.keymap = k;
                self.send_mods();
            }
            Err(e) => log(format!("keymap: {e}")),
        }
        Ok(())
    }

    /// Binds the outputs that came and lets go of those that went.
    fn check_outputs(&mut self) -> Result<(), String> {
        while !self.wl.found.is_empty() && self.reserve(OUTPUT_ADD)? {
            if let Some((registry, name, version)) = self.wl.found.pop_front() {
                let qh = self.queue.handle();
                self.wl.add_output(&registry, name, version, &qh);
            }
        }
        while !self.wl.gone.is_empty() && self.reserve(OUTPUT_DROP)? {
            if let Some(o) = self.wl.gone.pop() {
                if let Some(x) = o.xdg {
                    x.destroy();
                }
                if o.wl.version() >= 3 {
                    o.wl.release();
                }
            }
        }
        Ok(())
    }

    fn check_screen(&mut self) {
        if !std::mem::take(&mut self.wl.outputs_changed) {
            return;
        }
        let Some(screen) = self.wl.screen() else {
            return;
        };
        if *self.state.screen() != screen {
            log(format!("outputs changed: {screen}"));
            self.state.set_screen(screen.clone());
            let _ = self.events.send(Event::Screen(screen));
        }
    }

    fn send_mods(&self) {
        self.keyboard
            .modifiers(self.mods.depressed(), 0, self.mods.locked, 0);
    }

    fn apply(&mut self, batch: &mut Vec<Cmd>) -> Result<(), String> {
        self.coalesced += coalesce(batch, &self.state, MOVE_COST.keep()) as u64;
        let mut ops = std::mem::take(&mut self.ops);
        let was = self.state.entered();
        // wlroots looks again itself once a drag starts.
        for c in batch.iter().filter(|c| **c != Cmd::LookAgain) {
            self.state.handle(*c, &mut ops);
        }
        if was && !self.state.entered() {
            self.wheel = Wheel::default();
            if self.state.ignored != self.ignored_logged {
                log(format!("ignored so far: {:?}", self.state.ignored));
                self.ignored_logged = self.state.ignored;
            }
        }
        let t = now_ms();
        for op in ops.drain(..) {
            match op {
                Op::Scroll { dx, dy } => {
                    let (nx, ny) = self.wheel.notches(dx, dy);
                    if nx != 0 || ny != 0 {
                        self.queue_op(t, Op::Scroll { dx: nx, dy: ny });
                    }
                }
                op => self.queue_op(t, op),
            }
        }
        self.ops = ops;
        self.send_queued()
    }

    /// Writes the requests for an operation of [`Injector::pending`].
    fn write(&mut self, t: u32, op: Op) {
        match op {
            Op::MoveTo { x, y } => {
                self.moves += 1;
                self.status.count_motion();
                let (x, y, w, h) = absolute(self.state.screen().bounds(), x, y);
                self.pointer.motion_absolute(t, x, y, w, h);
                self.pointer.frame();
            }
            Op::Button { code, down } => {
                let state = if down {
                    wl_pointer::ButtonState::Pressed
                } else {
                    wl_pointer::ButtonState::Released
                };
                self.pointer.button(t, code, state);
                self.pointer.frame();
            }
            Op::Scroll { dx: nx, dy: ny } => {
                self.pointer.axis_source(wl_pointer::AxisSource::Wheel);
                for (axis, n) in [
                    (wl_pointer::Axis::VerticalScroll, ny),
                    (wl_pointer::Axis::HorizontalScroll, nx),
                ] {
                    if n != 0 {
                        self.pointer
                            .axis_discrete(t, axis, NOTCH_AXIS * f64::from(n), n);
                    }
                }
                self.pointer.frame();
            }
            Op::Key { code, down } => {
                let state = if down {
                    wl_keyboard::KeyState::Pressed
                } else {
                    wl_keyboard::KeyState::Released
                };
                self.keyboard.key(t, code, state.into());
                if self.mods.key(code, down) {
                    self.send_mods();
                }
            }
        }
    }

    /// The window of the next rate starts with its first move.
    fn start_window(&mut self) {
        if self.moves == 0 {
            self.stats_at = Instant::now();
            self.coalesced = 0;
        }
    }

    /// How long until a rate line is due; `None` when none is.
    fn stats_due(&self) -> Option<Duration> {
        (self.moves > 0 && proto::status::verbose())
            .then(|| STATS_EVERY.saturating_sub(self.stats_at.elapsed()))
    }

    fn log_stats(&mut self) {
        let elapsed = self.stats_at.elapsed();
        if self.moves == 0 || elapsed < STATS_EVERY {
            return;
        }
        if proto::status::verbose() {
            log(format!(
                "current rate {} Hz (coalesced {})",
                (self.moves as f64 / elapsed.as_secs_f64()).round(),
                self.coalesced
            ));
        }
        self.moves = 0;
        self.coalesced = 0;
        self.stats_at = Instant::now();
    }
}

impl MoveNow for Injector {
    /// A virtual pointer position is a fraction of an extent.
    const FRACTIONS: bool = true;

    fn cmds_now(&mut self, cmds: &mut Vec<Cmd>) -> bool {
        self.start_window();
        self.apply(cmds).is_ok()
    }

    /// A virtual pointer move, its frame and a flush (one write to the
    /// compositor), as `apply` does for a lone motion. The compositor's
    /// events are left for the `wayland` thread to read, and so is sending
    /// the move when the socket is full: this never waits for room.
    fn move_now(&mut self, p: Pos) -> bool {
        self.start_window();
        let Some(p) = self.state.motion(p) else {
            return true;
        };
        self.queue_op(now_ms(), p.move_to());
        let sent = self.send_queued().is_ok();
        self.log_stats();
        sent
    }

    /// A move and its frame for each place [`State::path`] keeps, and one
    /// flush: the compositor moves through them in order.
    fn path_now(&mut self, points: &[Pos]) -> bool {
        self.start_window();
        let mut places = std::mem::take(&mut self.places);
        self.state.path(points, MOVE_COST.keep(), &mut places);
        let t = now_ms();
        for p in &places {
            self.queue_op(t, p.move_to());
        }
        self.places = places;
        let sent = self.send_queued().is_ok();
        self.log_stats();
        sent
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inject::BTN_LEFT;
    use std::io::Read;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Mutex, MutexGuard};
    use wayland_client::ConnectError;

    /// Parts of `xkbcli compile-keymap --layout de` (xkbcommon 1.13).
    const DE: &str = "xkb_keymap {
xkb_keycodes \"evdev_aliases(qwertz)\" {
\tminimum = 8;
\t<LFSH>               = 50;
\t<CAPS>               = 66;
\t<NMLK>               = 77;
\t<LVL3>               = 92;
\t<RCTL>               = 105;
\t<RALT>               = 108;
\t<LALT>               = 64;
\t<LWIN>               = 133;
\t<AB01>               = 52;
\talias <ALGR>         = <RALT>;
};
xkb_types \"complete\" {
\tvirtual_modifiers NumLock,Alt,LevelThree;
};
xkb_symbols \"pc_de_inet(evdev)\" {
\tkey <LFSH>               {\t[         Shift_L ] };
\tkey <AB01>               {\t[               y,               Y,  guillemotright ] };
\tkey <CAPS>               {\t[       Caps_Lock ] };
\tkey <NMLK>               {\t[        Num_Lock ] };
\tkey <LVL3>               {\t[ ISO_Level3_Shift ] };
\tkey <RCTL>               {\t[       Control_R ] };
\tkey <RALT>               {
\t\ttype= \"ONE_LEVEL\",
\t\tsymbols[1]= [ ISO_Level3_Shift ]
\t};
\tkey <LALT>               {\t[           Alt_L ] };
\tkey <LWIN>               {\t[         Super_L ] };
\tmodifier_map Shift { <LFSH>, <RTSH> };
\tmodifier_map Lock { <CAPS> };
\tmodifier_map Control { <LCTL>, <RCTL> };
\tmodifier_map Mod1 { <LALT>, <ALT>, <META> };
\tmodifier_map Mod2 { <NMLK> };
\tmodifier_map Mod4 { <LWIN>, <RWIN>, <SUPR> };
\tmodifier_map Mod5 { <LVL3> };
};
};
";

    #[test]
    fn modifier_keys_come_from_the_keymap() {
        let keys = modifier_keys(DE);
        let k = |mask, lock| Some(ModKey { mask, lock });
        assert_eq!(keys.get(&42).copied(), k(MOD_SHIFT, false));
        assert_eq!(keys.get(&58).copied(), k(MOD_LOCK, true));
        assert_eq!(keys.get(&69).copied(), k(MOD_MOD2, true));
        assert_eq!(keys.get(&97).copied(), k(MOD_CONTROL, false));
        assert_eq!(keys.get(&56).copied(), k(MOD_MOD1, false));
        assert_eq!(keys.get(&125).copied(), k(MOD_MOD4, false));
        // AltGr: not in the modifier map, ISO_Level3_Shift is Mod5.
        assert_eq!(keys.get(&100).copied(), k(MOD_MOD5, false));
        assert_eq!(keys.get(&84).copied(), k(MOD_MOD5, false));
        // KEY_Z (y on a German keyboard) is no modifier.
        assert_eq!(keys.get(&44).copied(), None);

        let us = DE
            .replace("symbols[1]= [ ISO_Level3_Shift ]", "symbols[1]= [ Alt_R ]")
            .replace("{ <LALT>, <ALT>", "{ <LALT>, <RALT>, <ALT>");
        assert_eq!(modifier_keys(&us).get(&100).copied(), k(MOD_MOD1, false));
        assert!(modifier_keys("xkb_keymap { include \"x\" };").is_empty());

        // Sway hands keymaps out with keysyms in hex.
        let hex = DE
            .replace("Shift_L", "0xffe1")
            .replace("Caps_Lock", "0xffe5")
            .replace("ISO_Level3_Shift", "0xfe03")
            .replace("Num_Lock", "0xff7f");
        let keys = modifier_keys(&hex);
        assert_eq!(keys.get(&42).copied(), k(MOD_SHIFT, false));
        assert_eq!(keys.get(&58).copied(), k(MOD_LOCK, true));
        assert_eq!(keys.get(&69).copied(), k(MOD_MOD2, true));
        assert_eq!(keys.get(&100).copied(), k(MOD_MOD5, false));
    }

    #[test]
    fn held_and_locked_modifiers() {
        let mut m = Mods::new(DE.as_bytes());
        assert!(m.key(42, true));
        assert!(!m.key(42, true));
        assert!(m.key(100, true));
        assert_eq!(m.depressed(), MOD_SHIFT | MOD_MOD5);
        assert!(!m.key(30, true));
        assert!(m.key(42, false));
        assert!(m.key(100, false));
        assert_eq!(m.depressed(), 0);
        assert!(m.key(58, true));
        assert!(!m.key(58, false));
        assert_eq!(m.locked, MOD_LOCK);
        assert!(m.key(58, true));
        assert_eq!(m.locked, 0);
        // A keymap this side cannot read gets the usual keys.
        let mut m = Mods::new(b"xkb_keymap {};\0");
        assert!(m.key(100, true));
        assert_eq!(m.depressed(), MOD_MOD1);
    }

    #[test]
    fn fallback_keymap_names_only_the_layout() {
        let (text, layout) = keymap_for("", "");
        assert_eq!(layout, "us");
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("include \"pc+us+inet(evdev)\""), "{text}");
        assert!(text.ends_with('\0'));
        let (text, layout) = keymap_for("de,us", "nodeadkeys,");
        assert_eq!(layout, "de(nodeadkeys)");
        assert!(
            String::from_utf8(text)
                .unwrap()
                .contains("pc+de(nodeadkeys)+inet")
        );
        let (_, layout) = keymap_for("de\"};evil", "");
        assert_eq!(layout, "us");
    }

    #[test]
    fn wheel_sends_whole_notches_and_keeps_the_rest() {
        let mut w = Wheel::default();
        assert_eq!(w.notches(0, 120), (0, 1));
        assert_eq!(w.notches(-240, 0), (-2, 0));
        assert_eq!(w.notches(0, 60), (0, 0));
        assert_eq!(w.notches(0, 90), (0, 1));
        assert_eq!(w, Wheel { x: 0, y: 30 });
        assert_eq!(w.notches(0, -100), (0, 0));
        assert_eq!(w.notches(0, -60), (0, -1));
        // The other way what is left does not count; each axis on its own.
        assert_eq!(w.notches(180, 180), (1, 1));
        assert_eq!(w.notches(0, -120), (0, -1));
        assert_eq!(w, Wheel { x: 60, y: 0 });
    }

    #[test]
    fn absolute_positions_are_relative_to_the_layout_box() {
        let b = Rect {
            x: -1280,
            y: 0,
            w: 3200,
            h: 1080,
        };
        // In 256ths of a pixel, for the fractions.
        let (w, h) = (3200 * 256, 1080 * 256);
        assert_eq!(absolute(b, -1280.0, 0.0), (0, 0, w, h));
        assert_eq!(absolute(b, 0.5, 0.25), (1280 * 256 + 128, 64, w, h));
        assert_eq!(absolute(b, 1919.6, 1079.0), (819_098, 1079 * 256, w, h));
        assert_eq!(absolute(b, 5000.0, -5.0), (w - 1, 0, w, h));
    }

    #[test]
    fn output_regions_prefer_xdg_output() {
        let mut o = OutInfo {
            pos: (1920, 0),
            mode: (2560, 1440),
            scale: 2,
            ..OutInfo::default()
        };
        assert_eq!(
            o.region(),
            Some(Rect {
                x: 1920,
                y: 0,
                w: 1280,
                h: 720
            })
        );
        assert_eq!(o.scale_pct(), 200);
        // Scale 1.5: wl_output says 2, xdg-output has the logical size.
        o.logical_pos = Some((1920, 0));
        o.logical_size = Some((1707, 960));
        assert_eq!(
            o.region(),
            Some(Rect {
                x: 1920,
                y: 0,
                w: 1707,
                h: 960
            })
        );
        assert_eq!(o.scale_pct(), 150);
        let turned = OutInfo {
            mode: (1920, 1080),
            scale: 1,
            turned: true,
            ..OutInfo::default()
        };
        assert_eq!(turned.region().map(|r| (r.w, r.h)), Some((1080, 1920)));
        assert_eq!(OutInfo::default().region(), None);
    }

    /// The compositor's end of a Wayland connection, as far as [`open`] and
    /// the injector need one. It reads nothing by itself once it is made.
    struct Compositor {
        stream: UnixStream,
        unread: Vec<u8>,
        /// The interface of each object the client made.
        objects: HashMap<u32, String>,
        got: Vec<Got>,
        /// The times of the buttons in `got`.
        times: Vec<u32>,
        /// Bytes of input requests read.
        bytes: usize,
        /// The pointer requests that scroll, `frame` among them (opcodes 3
        /// to 7), with their arguments.
        scroll: Vec<(u32, Vec<u32>)>,
    }

    /// Input that reached the compositor.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Got {
        Move(u32, u32),
        Button(u32, bool),
        Key(u32, bool),
        Wheel(i32),
    }

    fn wire_str(s: &str) -> Vec<u8> {
        let mut v = (s.len() as u32 + 1).to_ne_bytes().to_vec();
        v.extend(s.as_bytes());
        v.push(0);
        v.resize(v.len().next_multiple_of(4), 0);
        v
    }

    fn word(b: &[u8], i: usize) -> u32 {
        u32::from_ne_bytes(b[i * 4..i * 4 + 4].try_into().unwrap())
    }

    impl Compositor {
        fn event(&mut self, object: u32, opcode: u32, args: &[u8]) {
            let mut m = object.to_ne_bytes().to_vec();
            m.extend((((args.len() as u32 + 8) << 16) | opcode).to_ne_bytes());
            m.extend(args);
            self.stream.write_all(&m).unwrap();
        }

        /// An output of `w` x `h` pixels.
        fn mode(&mut self, output: u32, w: u32, h: u32) {
            let args = [1, w, h, 60_000].map(u32::to_ne_bytes).concat();
            self.event(output, 1, &args);
            self.event(output, 2, &[]);
        }

        fn request(&mut self, object: u32, opcode: u32, args: &[u8]) {
            let interface = self.objects.get(&object).cloned().unwrap_or_default();
            if ["pointer", "keyboard"].contains(&interface.as_str()) {
                self.bytes += 8 + args.len();
            }
            if interface == "pointer" && (3..=7).contains(&opcode) {
                let args = (0..args.len() / 4).map(|i| word(args, i)).collect();
                self.scroll.push((opcode, args));
            }
            match (interface.as_str(), opcode) {
                ("wl_display", 0) => self.event(word(args, 0), 0, &[0; 4]),
                ("wl_display", 1) => {
                    let registry = word(args, 0);
                    self.objects.insert(registry, "wl_registry".into());
                    for (i, (name, version)) in [
                        ("wl_seat", 4u32),
                        ("wl_output", 3),
                        (POINTER_MANAGER, 2),
                        (KEYBOARD_MANAGER, 1),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        let mut a = (i as u32 + 1).to_ne_bytes().to_vec();
                        a.extend(wire_str(name));
                        a.extend(version.to_ne_bytes());
                        self.event(registry, 0, &a);
                    }
                }
                ("wl_registry", 0) => {
                    let len = word(args, 1) as usize;
                    let name = String::from_utf8(args[8..8 + len - 1].to_vec()).unwrap();
                    let id = word(args, args.len() / 4 - 1);
                    let output = name == "wl_output";
                    self.objects.insert(id, name);
                    if output {
                        self.mode(id, 1920, 1080);
                    }
                }
                (POINTER_MANAGER, 0) => {
                    self.objects.insert(word(args, 1), "pointer".into());
                }
                (KEYBOARD_MANAGER, 0) => {
                    self.objects.insert(word(args, 1), "keyboard".into());
                }
                ("pointer", 1) => self.got.push(Got::Move(
                    word(args, 1) / SUBPIXELS as u32,
                    word(args, 2) / SUBPIXELS as u32,
                )),
                ("pointer", 2) => {
                    self.times.push(word(args, 0));
                    self.got
                        .push(Got::Button(word(args, 1), word(args, 2) == 1));
                }
                ("pointer", 7) => self.got.push(Got::Wheel(word(args, 3) as i32)),
                ("keyboard", 1) => self.got.push(Got::Key(word(args, 1), word(args, 2) == 1)),
                _ => {}
            }
        }

        /// Reads until nothing more came for `quiet`.
        fn read(&mut self, quiet: Duration) {
            while self.read_once(quiet) {}
        }

        /// Reads what comes within `wait`, once; whether anything did.
        fn read_once(&mut self, wait: Duration) -> bool {
            self.stream.set_read_timeout(Some(wait)).unwrap();
            let mut buf = [0u8; 4096];
            let n = self.stream.read(&mut buf).unwrap_or(0);
            self.unread.extend(&buf[..n]);
            while self.unread.len() >= 8 {
                let len = (word(&self.unread, 1) >> 16) as usize;
                if self.unread.len() < len {
                    break;
                }
                let m: Vec<u8> = self.unread.drain(..len).collect();
                self.request(word(&m, 0), word(&m, 1) & 0xffff, &m[8..]);
            }
            n > 0
        }
    }

    /// Held by a test that runs the injector threads, for
    /// [`the_injector_sleeps_while_nothing_happens`] to find its own.
    fn threads() -> MutexGuard<'static, ()> {
        static THREADS: Mutex<()> = Mutex::new(());
        THREADS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An injector on a compositor that answered while it was made. `None`,
    /// with a note, where floe uses the system's libwayland and there is none.
    fn injector() -> Option<(Injector, Compositor, Receiver<Event>)> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let conn = match Connection::from_socket(ours) {
            Err(e @ ConnectError::NoWaylandLib) => {
                eprintln!("no libwayland-client here ({e}): wlroots injector test skipped");
                return None;
            }
            c => c.unwrap(),
        };
        let made = Arc::new(AtomicBool::new(false));
        let made2 = made.clone();
        let answering = thread::spawn(move || {
            let mut c = Compositor {
                stream: theirs,
                unread: Vec::new(),
                objects: HashMap::from([(1, "wl_display".to_owned())]),
                got: Vec::new(),
                times: Vec::new(),
                bytes: 0,
                scroll: Vec::new(),
            };
            while !made2.load(Ordering::Acquire) {
                c.read(Duration::from_millis(10));
            }
            c
        });
        let (tx, rx) = mpsc::channel();
        let inj = open(conn, tx, Arc::new(Status::new()));
        made.store(true, Ordering::Release);
        let c = answering.join().unwrap();
        Some((inj.unwrap(), c, rx))
    }

    /// Puts a motion in as the motion thread does.
    fn put(direct: &Shared<Injector>, cmds: &CmdSender, x: i32, y: i32) {
        let p = Pos::new(x, y);
        if !direct.motion(p) {
            let _ = cmds.send(Cmd::Motion(p));
        }
    }

    /// Reads until `done`, however long the machine takes.
    fn read_until(comp: &mut Compositor, done: impl Fn(&Compositor) -> bool) {
        let end = Instant::now() + Duration::from_secs(30);
        while !done(comp) {
            assert!(Instant::now() < end, "it never came: {:?}", comp.got.last());
            comp.read(Duration::from_millis(20));
        }
    }

    /// Enters, and once that is applied moves until the socket is full.
    fn stall(direct: &Shared<Injector>, cmds: &CmdSender) {
        cmds.send(Cmd::Enter { x: 5, y: 5 }).unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        while !direct.lock().state.entered() {
            assert!(Instant::now() < end, "the injector does not run");
            thread::sleep(Duration::from_millis(1));
        }
        // With the lock held no other thread sends or merges any of them.
        let mut inj = direct.lock();
        for x in 0..100_000 {
            if inj.full {
                return;
            }
            assert!(inj.move_now(Pos::new(x % 1900, 900)));
        }
        panic!("the socket never filled up");
    }

    fn still_running(events: &Receiver<Event>) {
        assert!(
            matches!(events.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "the injector ended"
        );
    }

    #[test]
    fn input_waits_for_a_compositor_that_does_not_read() {
        let _threads = threads();
        let Some((inj, mut comp, events)) = injector() else {
            return;
        };
        let (cmds, direct, thread) = spawn(inj).unwrap();
        stall(&direct, &cmds);
        let mut want = Vec::new();
        let mut moves = 0;
        for round in 0..1000 {
            for y in 0..5 {
                put(&direct, &cmds, 10 + round, y);
                moves += 1;
            }
            if round % 10 != 0 {
                continue;
            }
            for down in [true, false] {
                let button = proto::BUTTON_LEFT;
                let _ = cmds.send(Cmd::Button { button, down });
                let _ = cmds.send(Cmd::Key { code: 30, down });
                want.push((Got::Button(0x110, down), (10 + round as u32, 4)));
                want.push((Got::Key(30, down), (10 + round as u32, 4)));
            }
            let _ = cmds.send(Cmd::Wheel { dx: 0, dy: 120 });
            // Up is negative on Wayland.
            want.push((Got::Wheel(-1), (10 + round as u32, 4)));
        }
        put(&direct, &cmds, 1234, 567);
        still_running(&events);

        read_until(&mut comp, |c| c.got.last() == Some(&Got::Move(1234, 567)));
        // Everything but moves, each with the position it came at.
        let mut at = (0, 0);
        let mut got = Vec::new();
        for g in &comp.got {
            match *g {
                Got::Move(x, y) => at = (x, y),
                g => got.push((g, at)),
            }
        }
        assert_eq!(got.len(), want.len());
        assert_eq!(got, want);
        let arrived = comp.got.len() - got.len();
        assert!(arrived < moves / 2, "{arrived} of {moves} moves arrived");

        // Motion goes in at once again.
        let end = Instant::now() + Duration::from_secs(30);
        while !direct.motion(Pos::new(7, 8)) {
            assert!(Instant::now() < end, "motion is not taken");
        }
        read_until(&mut comp, |c| c.got.last() == Some(&Got::Move(7, 8)));

        // What is held is let go when the session ends in a stall.
        stall(&direct, &cmds);
        cmds.send(Cmd::Key {
            code: 31,
            down: true,
        })
        .unwrap();
        cmds.send(Cmd::Disconnected).unwrap();
        drop(cmds);
        read_until(&mut comp, |c| c.got.contains(&Got::Key(31, false)));
        thread.join().unwrap();
    }

    #[test]
    fn the_cursor_stays_put_where_the_compositor_looks_again_itself() {
        let _threads = threads();
        let Some((inj, mut comp, events)) = injector() else {
            return;
        };
        let (cmds, direct, thread) = spawn(inj).unwrap();
        stall(&direct, &cmds);
        let press = |down| Cmd::Button {
            button: proto::BUTTON_LEFT,
            down,
        };
        for c in [
            press(true),
            Cmd::Motion(Pos::new(0, 40)),
            Cmd::LookAgain,
            press(false),
        ] {
            cmds.send(c).unwrap();
        }
        read_until(&mut comp, |c| {
            c.got.last() == Some(&Got::Button(0x110, false))
        });
        still_running(&events);
        let end = &comp.got[comp.got.len() - 3..];
        assert_eq!(
            end,
            [
                Got::Button(0x110, true),
                Got::Move(0, 40),
                Got::Button(0x110, false)
            ]
        );
        cmds.send(Cmd::Disconnected).unwrap();
        drop(cmds);
        thread.join().unwrap();
    }

    /// A compositor that takes longer for each move than they come draws all
    /// the same, and the last move gets there (see [`Pace`]).
    #[test]
    fn a_compositor_that_stays_behind_gets_time_to_draw() {
        let _threads = threads();
        let Some((inj, mut comp, events)) = injector() else {
            return;
        };
        crate::ei::keep_queue_short(&inj.conn);
        let (cmds, direct, thread) = spawn(inj).unwrap();
        cmds.send(Cmd::Enter { x: 5, y: 5 }).unwrap();
        read_until(&mut comp, |c| c.got.last() == Some(&Got::Move(5, 5)));
        let done = AtomicBool::new(false);
        let enough = AtomicBool::new(false);
        let (drawn, end) = thread::scope(|s| {
            let sending = s.spawn(|| {
                let start = Instant::now();
                let most = Duration::from_secs(20);
                let mut i = 0;
                // Where either side gets no turn for a while, 2 s of them are
                // not enough to see it: they go on until it drew.
                while i < 2000 || (!enough.load(Ordering::Acquire) && start.elapsed() < most) {
                    i += 1;
                    put(&direct, &cmds, i % 1900, 100 + i / 1900);
                    let next = Duration::from_millis(i as u64);
                    thread::sleep(next.saturating_sub(start.elapsed()));
                }
                done.store(true, Ordering::Release);
                Got::Move((i % 1900) as u32, (100 + i / 1900) as u32)
            });
            let (mut drawn, mut last) = (0, Instant::now());
            while !done.load(Ordering::Acquire) {
                let had = comp.got.len();
                if comp.read_once(Duration::from_millis(1)) {
                    thread::sleep(Duration::from_millis(2) * (comp.got.len() - had) as u32);
                } else if last.elapsed() >= Duration::from_millis(16) {
                    drawn += 1;
                    enough.store(drawn >= 5, Ordering::Release);
                    last = Instant::now();
                }
            }
            (drawn, sending.join().unwrap())
        });
        read_until(&mut comp, |c| c.got.last() == Some(&end));
        assert!(drawn >= 5, "drew {drawn} times");
        still_running(&events);
        drop(cmds);
        thread.join().unwrap();
    }

    /// More requests at once than the socket takes, so the buffer of the
    /// library fills up too. The moves before them change where in the
    /// requests the socket is full.
    #[test]
    fn a_burst_larger_than_the_socket_arrives_whole() {
        let _threads = threads();
        for moves in (0..160).step_by(20) {
            let Some((inj, mut comp, events)) = injector() else {
                return;
            };
            let (cmds, direct, thread) = spawn(inj).unwrap();
            for x in 0..moves {
                let _ = cmds.send(Cmd::Enter { x, y: 9 });
            }
            let mut want = Vec::new();
            {
                // They wait for the lock, to go in as one batch.
                let _held = direct.lock();
                for i in 0..5_000 {
                    // Shift, for the modifiers sent with it.
                    let down = i % 2 == 0;
                    cmds.send(Cmd::Enter { x: 5, y: 5 }).unwrap();
                    cmds.send(Cmd::Key { code: 42, down }).unwrap();
                    cmds.send(Cmd::Wheel { dx: 120, dy: 120 }).unwrap();
                    want.extend([Got::Key(42, down), Got::Wheel(-1), Got::Wheel(1)]);
                }
            }
            let end = Instant::now() + Duration::from_secs(30);
            while !direct.lock().full {
                assert!(Instant::now() < end, "the socket never filled up");
                thread::sleep(Duration::from_millis(1));
            }
            still_running(&events);
            let input = |c: &Compositor| -> Vec<Got> {
                let all = c.got.iter().copied();
                all.filter(|g| !matches!(g, Got::Move(..))).collect()
            };
            read_until(&mut comp, |c| input(c).len() >= want.len());
            assert!(input(&comp) == want, "out of order after {moves} moves");
            drop(cmds);
            thread.join().unwrap();
        }
    }

    /// Input keeps the time it came at, or clicks kept back would arrive as
    /// a double click.
    #[test]
    fn input_kept_back_keeps_its_time() {
        let _threads = threads();
        let Some((inj, mut comp, _events)) = injector() else {
            return;
        };
        let (cmds, direct, thread) = spawn(inj).unwrap();
        stall(&direct, &cmds);
        let mut sent = Vec::new();
        for down in [true, false] {
            sent.push(now_ms());
            let button = proto::BUTTON_LEFT;
            cmds.send(Cmd::Button { button, down }).unwrap();
            thread::sleep(Duration::from_millis(300));
        }
        sent.push(now_ms());
        read_until(&mut comp, |c| c.times.len() == 2);
        for (i, t) in comp.times.iter().enumerate() {
            assert!(
                (sent[i]..=sent[i + 1]).contains(t),
                "{:?} {sent:?}",
                comp.times
            );
        }
        drop(cmds);
        thread.join().unwrap();
    }

    /// The requests for a wheel: whole notches as steps, parts of one once
    /// they fill it, and the first notch the other way whatever is left.
    #[test]
    fn the_wheel_is_sent_as_steps() {
        const FRAME: u32 = 4;
        const AXIS_SOURCE: u32 = 5;
        const AXIS_DISCRETE: u32 = 7;
        let _threads = threads();
        let Some((mut inj, mut comp, _events)) = injector() else {
            return;
        };
        inj.apply(&mut vec![Cmd::Enter { x: 5, y: 5 }]).unwrap();
        comp.read(Duration::from_millis(20));
        let notch = |axis: u32, n: i32| vec![AXIS_DISCRETE, axis, (n * 15 * 256) as u32, n as u32];
        let mut turns = vec![
            (0, -120, vec![notch(0, 1)]),
            (0, 120, vec![notch(0, -1)]),
            (0, 360, vec![notch(0, -3)]),
            (120, 0, vec![notch(1, 1)]),
            (-240, 0, vec![notch(1, -2)]),
            (120, -240, vec![notch(0, 2), notch(1, 1)]),
        ];
        for (dx, dy, want) in [(0, -15, notch(0, 1)), (15, 0, notch(1, 1))] {
            turns.extend(vec![(dx, dy, vec![]); 7]);
            turns.push((dx, dy, vec![want]));
        }
        turns.extend([
            (0, -180, vec![notch(0, 1)]),
            (0, 120, vec![notch(0, -1)]),
            (-180, 0, vec![notch(1, -1)]),
            (120, 0, vec![notch(1, 1)]),
        ]);
        for (i, (dx, dy, steps)) in turns.into_iter().enumerate() {
            comp.scroll.clear();
            // Positive dy is up, as the server sends it.
            inj.apply(&mut vec![Cmd::Wheel { dx, dy }]).unwrap();
            comp.read(Duration::from_millis(20));
            let mut want = Vec::new();
            if !steps.is_empty() {
                want.push(vec![AXIS_SOURCE, 0]);
                want.extend(steps);
                want.push(vec![FRAME]);
            }
            let got: Vec<Vec<u32>> = comp
                .scroll
                .drain(..)
                .map(|(opcode, mut args)| {
                    if opcode == AXIS_DISCRETE {
                        // The time.
                        args.remove(0);
                    }
                    args.insert(0, opcode);
                    args
                })
                .collect();
            assert_eq!(got, want, "{i}: {dx} {dy}");
        }
    }

    #[test]
    fn requests_are_counted_with_their_size() {
        let _threads = threads();
        let Some((mut inj, mut comp, _events)) = injector() else {
            return;
        };
        comp.read(Duration::from_millis(20));
        // Shift, for the modifiers sent with it.
        for op in [
            Op::MoveTo { x: 1.5, y: 2.0 },
            Op::Button {
                code: BTN_LEFT,
                down: true,
            },
            Op::Scroll { dx: 1, dy: 0 },
            Op::Scroll { dx: -1, dy: 2 },
            Op::Key {
                code: 42,
                down: true,
            },
        ] {
            comp.bytes = 0;
            inj.write(0, op);
            inj.flush().unwrap();
            let want = size(&op);
            read_until(&mut comp, |c| c.bytes >= want);
            comp.read(Duration::from_millis(5));
            assert_eq!(comp.bytes, want, "{op:?}");
        }
    }

    /// Requests libwayland had no room for break its connection, with the
    /// error of a full socket: the injector ends, for a new one to start,
    /// rather than trying again forever. From 1.23 on there is room.
    #[test]
    fn a_broken_connection_ends_the_injector() {
        let _threads = threads();
        let Some((inj, mut comp, events)) = injector() else {
            return;
        };
        let (cmds, direct, thread) = spawn(inj).unwrap();
        stall(&direct, &cmds);
        for x in 0..200 {
            // Not counted.
            direct.lock().write(
                0,
                Op::MoveTo {
                    x: x as f32,
                    y: 0.0,
                },
            );
        }
        direct.motion(Pos::new(1234, 567));
        let end = Instant::now() + Duration::from_secs(30);
        loop {
            assert!(Instant::now() < end, "neither goes on nor ends");
            comp.read(Duration::from_millis(20));
            if let Ok(Event::InjectorFailed(why)) = events.try_recv() {
                assert!(why.contains("found no room"), "{why}");
                break;
            }
            if comp.got.last() == Some(&Got::Move(1234, 567)) {
                break;
            }
        }
        drop(cmds);
        thread.join().unwrap();
    }

    #[test]
    fn a_compositor_that_went_away_ends_the_injector() {
        let _threads = threads();
        for stalled in [false, true] {
            let Some((inj, comp, events)) = injector() else {
                return;
            };
            let (cmds, direct, thread) = spawn(inj).unwrap();
            if stalled {
                stall(&direct, &cmds);
                still_running(&events);
            }
            drop(comp);
            let ended = events.recv_timeout(Duration::from_secs(30)).unwrap();
            let Event::InjectorFailed(why) = ended else {
                panic!("not the end of the injector");
            };
            assert!(why.contains("Wayland connection"), "{why}");
            drop(cmds);
            // With nobody to read, nothing waits for `LAST_WAIT`.
            let t = Instant::now();
            thread.join().unwrap();
            assert!(t.elapsed() < LAST_WAIT, "{:?}", t.elapsed());
        }
    }

    #[test]
    fn the_injector_sleeps_while_nothing_happens() {
        /// How often the threads of the injector went to sleep so far.
        fn sleeps() -> u64 {
            let mut n = 0;
            for t in std::fs::read_dir("/proc/self/task").unwrap() {
                let dir = t.unwrap().path();
                let read = |f| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
                if ["inject", "wayland"].contains(&read("comm").trim()) {
                    n += read("status")
                        .lines()
                        .find_map(|l| l.strip_prefix("voluntary_ctxt_switches:"))
                        .map_or(0, |v| v.trim().parse::<u64>().unwrap());
                }
            }
            n
        }
        let _threads = threads();
        let Some((inj, mut comp, events)) = injector() else {
            return;
        };
        let (cmds, _direct, thread) = spawn(inj).unwrap();
        // On a busy machine they may still be starting at first.
        let idle = (0..10).any(|_| {
            let before = sleeps();
            thread::sleep(Duration::from_millis(500));
            let idle = sleeps() - before;
            eprintln!("the injector woke up {idle} times in 500 ms");
            idle <= 2
        });
        assert!(idle);

        // It still sees what the compositor says, a new output too, and a
        // command.
        let find = |c: &Compositor, interface: &str| {
            let all = c.objects.iter().filter(|(_, i)| *i == interface);
            all.map(|(id, _)| *id).max().unwrap()
        };
        let width = |events: &Receiver<Event>| {
            let Event::Screen(s) = events.recv_timeout(Duration::from_secs(30)).unwrap() else {
                panic!("no new screen");
            };
            (s.bounds().w, s.bounds().h)
        };
        let output = find(&comp, "wl_output");
        comp.mode(output, 800, 600);
        assert_eq!(width(&events), (800, 600));
        let registry = find(&comp, "wl_registry");
        let mut a = 9u32.to_ne_bytes().to_vec();
        a.extend(wire_str("wl_output"));
        a.extend(3u32.to_ne_bytes());
        comp.event(registry, 0, &a);
        read_until(&mut comp, |c| find(c, "wl_output") != output);
        // Both at 0, 0.
        assert_eq!(width(&events), (1920, 1080));
        comp.event(registry, 1, &9u32.to_ne_bytes());
        assert_eq!(width(&events), (800, 600));
        cmds.send(Cmd::Enter { x: 3, y: 4 }).unwrap();
        read_until(&mut comp, |c| c.got == [Got::Move(3, 4)]);
        drop(cmds);
        thread.join().unwrap();
    }
}
