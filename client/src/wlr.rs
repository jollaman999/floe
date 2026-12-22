//! wlroots injector (Sway, Hyprland, river, Wayfire): the compositor's own
//! virtual input protocols, on a thread of its own.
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

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use proto::SUBPIXELS;
use proto::status::Status;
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
use crate::inject::{
    Cmd, CmdReceiver, Ignored, InputCost, MoveNow, Op, Pos, Rect, Screen, Shared, State,
    cmd_channel, coalesce,
};
use crate::portal;
use crate::session::{Event, InjectorHandle};

const POLL: Duration = Duration::from_millis(10);
const STATS_EVERY: Duration = Duration::from_secs(1);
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
    eprintln!("{} client: {}", crate::APP, msg.as_ref());
}

/// Whether to inject through the compositor's wlroots protocols: the
/// RemoteDesktop portal cannot hand out libei (GNOME and KDE keep the portal),
/// and the compositor offers a virtual pointer and a virtual keyboard.
pub(crate) fn chosen() -> bool {
    let portal = zbus::blocking::Connection::session()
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

/// Connects to the compositor and starts the injector thread. The first
/// screen layout is sent as [`Event::Screen`] before this returns. The thread
/// ends when every command sender is dropped, after applying what was queued.
pub(crate) fn start(
    events: Sender<Event>,
    status: Arc<Status>,
) -> Result<(InjectorHandle, JoinHandle<()>), ClientError> {
    let fail =
        |what: &str, e: &dyn std::fmt::Display| ClientError::Injector(format!("{what}: {e}"));
    let conn = Connection::connect_to_env().map_err(|e| fail("Wayland display", &e))?;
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
    let _ = events.send(Event::Screen(screen.clone()));
    let (tx, rx) = cmd_channel();
    let shared = Arc::new(Shared::new(
        Injector {
            _conn: conn,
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
            places: Vec::new(),
        },
        &rx,
    ));
    let direct = shared.clone();
    let thread = thread::Builder::new()
        .name("inject".into())
        .spawn(move || {
            proto::prio::raise_current_thread("inject");
            let why = run(&shared, &rx);
            let _ = shared.lock().events.send(Event::InjectorFailed(why));
        })?;
    Ok((
        InjectorHandle {
            cmds: tx,
            clip,
            direct: Some(direct),
        },
        thread,
    ))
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
    /// What is left over waits for the next scroll.
    fn notches(&mut self, dx: i32, dy: i32) -> (i32, i32) {
        let take = |rest: &mut i32, d: i32| {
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
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == "wl_output" => wl.add_output(registry, name, version, qh),
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(i) = wl.outputs.iter().position(|o| o.global == name) {
                    let o = wl.outputs.remove(i);
                    if let Some(x) = o.xdg {
                        x.destroy();
                    }
                    if o.wl.version() >= 3 {
                        o.wl.release();
                    }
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
    /// Kept open for the proxies below.
    _conn: Connection,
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
    /// Kept from path to path, so a path allocates nothing.
    places: Vec<Pos>,
}

/// The `inject` thread: runs until the connection side goes away or the
/// Wayland connection breaks; returns why.
fn run(shared: &Shared<Injector>, rx: &CmdReceiver) -> String {
    let mut batch = Vec::new();
    loop {
        let first = rx.recv_timeout(POLL);
        let mut inj = shared.lock();
        match first {
            Ok(c) => {
                batch.push(c);
                batch.extend(rx.try_iter());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                let _ = inj.queue.flush();
                return "stopped".into();
            }
        }
        let received = batch.len();
        let step = inj.step(&mut batch);
        rx.applied(received);
        batch.clear();
        if let Err(why) = step {
            return why;
        }
    }
}

impl Injector {
    /// What the `inject` thread does each time it wakes up: reads the
    /// compositor's events, then applies `batch`.
    fn step(&mut self, batch: &mut Vec<Cmd>) -> Result<(), String> {
        self.read_wayland()?;
        self.check_keymap();
        self.check_screen();
        if !batch.is_empty() {
            self.apply(batch);
        }
        if let Err(e) = self.queue.flush() {
            return Err(format!("Wayland connection: {e}"));
        }
        self.log_stats();
        Ok(())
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
    fn check_keymap(&mut self) {
        if !std::mem::take(&mut self.wl.keymap_new) {
            return;
        }
        let Some(k) = self.wl.keymap.take() else {
            return;
        };
        if k == self.keymap {
            return;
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

    fn apply(&mut self, batch: &mut Vec<Cmd>) {
        self.coalesced += coalesce(batch, &self.state, MOVE_COST.keep()) as u64;
        let mut ops = Vec::new();
        let was = self.state.entered();
        for c in batch.iter() {
            self.state.handle(*c, &mut ops);
        }
        if was && !self.state.entered() {
            self.wheel = Wheel::default();
            if self.state.ignored != self.ignored_logged {
                log(format!("ignored so far: {:?}", self.state.ignored));
                self.ignored_logged = self.state.ignored;
            }
        }
        let bounds = self.state.screen().bounds();
        for op in &ops {
            let t = now_ms();
            match *op {
                Op::MoveTo { x, y } => {
                    self.moves += 1;
                    self.status.count_motion();
                    let (x, y, w, h) = absolute(bounds, x, y);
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
                Op::Scroll { dx, dy } => {
                    let (nx, ny) = self.wheel.notches(dx, dy);
                    if nx == 0 && ny == 0 {
                        continue;
                    }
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
    }

    fn log_stats(&mut self) {
        let elapsed = self.stats_at.elapsed();
        if elapsed < STATS_EVERY {
            return;
        }
        if self.moves > 0 && proto::status::verbose() {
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

    /// A virtual pointer move, its frame and a flush (one write to the
    /// compositor), as `apply` does for a lone motion. The compositor's
    /// events are left for the injector thread to read.
    fn move_now(&mut self, p: Pos) -> bool {
        let Some(p) = self.state.motion(p) else {
            return true;
        };
        self.moves += 1;
        self.status.count_motion();
        let (x, y) = p.xy();
        let (x, y, w, h) = absolute(self.state.screen().bounds(), x, y);
        self.pointer.motion_absolute(now_ms(), x, y, w, h);
        self.pointer.frame();
        let flushed = self.queue.flush().is_ok();
        self.log_stats();
        flushed
    }

    /// A move and its frame for each place [`State::path`] keeps, and one
    /// flush: the compositor moves through them in order.
    fn path_now(&mut self, points: &[Pos]) -> bool {
        let mut places = std::mem::take(&mut self.places);
        self.state.path(points, MOVE_COST.keep(), &mut places);
        let bounds = self.state.screen().bounds();
        let t = now_ms();
        for p in &places {
            self.moves += 1;
            self.status.count_motion();
            let (x, y) = p.xy();
            let (x, y, w, h) = absolute(bounds, x, y);
            self.pointer.motion_absolute(t, x, y, w, h);
            self.pointer.frame();
        }
        let flushed = places.is_empty() || self.queue.flush().is_ok();
        self.places = places;
        self.log_stats();
        flushed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
