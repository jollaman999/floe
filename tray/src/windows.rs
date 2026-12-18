//! The Windows notification area icon. tray-icon needs a message loop on
//! the thread that created the icon, so the icon lives on its own thread
//! and updates are posted to it.
//!
//! They are posted to a message-only window of that thread rather than to
//! the thread itself: while the menu is open its own loop runs and drops
//! messages that have no window, and a quit lost that way would leave
//! `Drop` waiting for the thread forever.

use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use proto::status::Status;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, CreateWindowExW, DestroyWindow, DispatchMessageW, EndMenu, GWLP_WNDPROC,
    GetMessageW, GetSystemMetrics, HWND_MESSAGE, MSG, PostMessageW, SM_CXSMICON, SetWindowLongPtrW,
    TranslateMessage, WM_APP, WNDPROC,
};

use super::{APP_NAME, Entry, View, icon, menu};

const WM_TRAY_UPDATE: u32 = WM_APP + 1;
const WM_TRAY_QUIT: u32 = WM_APP + 2;
/// Used when Windows does not tell the small icon size.
const ICON_SIZE: u32 = 16;
/// NOTIFYICONDATAW.szTip holds 128 UTF-16 units including the terminator.
const TOOLTIP_MAX: usize = 127;
const QUIT_ID: &str = "floe-quit";
const SETTINGS_ID: &str = "floe-settings";
const INFO_ID: &str = "floe-info";

/// The window procedure of the STATIC class, which the message window
/// passes on to for everything but its own messages.
static STATIC_PROC: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    /// Set on the tray thread when the quit message arrived.
    static QUITTING: Cell<bool> = const { Cell::new(false) };
}

pub struct Handle {
    /// The message window, as an integer so that the handle can be sent.
    window: usize,
    pending: Arc<Mutex<Option<View>>>,
    thread: Option<JoinHandle<()>>,
}

impl Handle {
    pub fn update(&self, view: View) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(view);
        unsafe {
            PostMessageW(self.window as HWND, WM_TRAY_UPDATE, 0, 0);
        }
    }
}

/// Removes the icon and waits for its thread.
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            PostMessageW(self.window as HWND, WM_TRAY_QUIT, 0, 0);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn tooltip(view: &View) -> String {
    let mut text = view.tooltip.clone();
    if let Some(p) = &view.peer_line {
        text.push('\n');
        text.push_str(p);
    }
    let mut units = 0;
    text.chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= TOOLTIP_MAX
        })
        .collect()
}

/// The notification area shows small icons; one drawn at that size is not
/// scaled. The size follows the display scaling.
fn icon_size() -> u32 {
    match unsafe { GetSystemMetrics(SM_CXSMICON) } {
        n if n > 0 => n as u32,
        _ => ICON_SIZE,
    }
}

fn make_icon(view: &View) -> Result<Icon, String> {
    let size = icon_size();
    let image = icon::cached(size, view.dot);
    Icon::from_rgba(image.rgba_bytes(), size, size).map_err(|e| e.to_string())
}

/// Win32 menus read a single ampersand as an access key marker.
fn escape_label(s: &str) -> String {
    s.replace('&', "&&")
}

fn build_menu(view: &View) -> Result<Menu, String> {
    let m = Menu::new();
    for entry in menu(view) {
        match entry {
            Entry::Line(line) => m.append(&MenuItem::new(escape_label(&line), false, None)),
            Entry::Separator => m.append(&PredefinedMenuItem::separator()),
            Entry::Settings => {
                m.append(&MenuItem::with_id(SETTINGS_ID, super::label(0), true, None))
            }
            Entry::Info => m.append(&MenuItem::with_id(INFO_ID, super::label(1), true, None)),
            Entry::Quit => m.append(&MenuItem::with_id(QUIT_ID, super::label(2), true, None)),
        }
        .map_err(|e| e.to_string())?;
    }
    Ok(m)
}

fn build(view: &View) -> Result<TrayIcon, String> {
    TrayIconBuilder::new()
        .with_id(APP_NAME)
        .with_menu(Box::new(build_menu(view)?))
        .with_menu_on_left_click(false)
        .with_tooltip(tooltip(view))
        .with_icon(make_icon(view)?)
        .build()
        .map_err(|e| e.to_string())
}

fn apply(tray: &TrayIcon, view: &View) {
    if let Ok(m) = build_menu(view) {
        tray.set_menu(Some(Box::new(m)));
    }
    let _ = tray.set_tooltip(Some(tooltip(view)));
    if let Ok(icon) = make_icon(view) {
        let _ = tray.set_icon(Some(icon));
    }
}

/// Handles the messages `Handle` posts. The menu's loop calls it too, so a
/// quit ends an open menu; an update is applied by `run` once the menu's
/// loop has returned.
unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TRAY_QUIT => {
            QUITTING.with(|q| q.set(true));
            unsafe {
                EndMenu();
            }
            0
        }
        WM_TRAY_UPDATE => 0,
        _ => {
            let previous = STATIC_PROC.load(Ordering::Relaxed);
            // SAFETY: `previous` is what SetWindowLongPtrW returned for
            // GWLP_WNDPROC, a window procedure or 0, the same size as WNDPROC.
            let previous = unsafe { std::mem::transmute::<isize, WNDPROC>(previous) };
            unsafe { CallWindowProcW(previous, window, message, wparam, lparam) }
        }
    }
}

/// A message-only window on this thread whose procedure is `window_proc`.
/// It is of the system's STATIC class, so no class has to be registered.
fn message_window() -> Result<HWND, String> {
    let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
    let window = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if window.is_null() {
        return Err(format!(
            "cannot create the tray message window: {}",
            std::io::Error::last_os_error()
        ));
    }
    let proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT = window_proc;
    let previous = unsafe { SetWindowLongPtrW(window, GWLP_WNDPROC, proc as usize as isize) };
    STATIC_PROC.store(previous, Ordering::Relaxed);
    Ok(window)
}

fn run(
    initial: View,
    status: Arc<Status>,
    pending: Arc<Mutex<Option<View>>>,
    ready: mpsc::Sender<Result<usize, String>>,
) {
    let tray = match build(&initial) {
        Ok(tray) => tray,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let window = match message_window() {
        Ok(window) => window,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        if event.id == QUIT_ID {
            status.request_quit();
        } else if event.id == SETTINGS_ID {
            super::open_settings();
        } else if event.id == INFO_ID {
            super::open_info();
        }
    })));
    // A left click on the icon opens the settings window; the right one the menu.
    TrayIconEvent::set_event_handler(Some(|event: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = event
        {
            super::open_settings();
        }
    }));
    let _ = ready.send(Ok(window as usize));

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let r = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if r <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if QUITTING.with(Cell::get) {
            break;
        }
        if let Some(view) = pending.lock().unwrap_or_else(|e| e.into_inner()).take() {
            apply(&tray, &view);
        }
    }
    unsafe {
        DestroyWindow(window);
    }
    MenuEvent::set_event_handler(None);
    TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
    drop(tray);
}

pub fn spawn(initial: View, status: Arc<Status>) -> Result<Handle, String> {
    // Before any window: the server measures the cursor in physical pixels.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let pending = Arc::new(Mutex::new(None));
    let (ready_tx, ready_rx) = mpsc::channel();
    let thread_pending = pending.clone();
    let thread = std::thread::Builder::new()
        .name("tray-windows".into())
        .spawn(move || run(initial, status, thread_pending, ready_tx))
        .map_err(|e| e.to_string())?;
    let window = match ready_rx.recv() {
        Ok(Ok(id)) => id,
        Ok(Err(e)) => {
            let _ = thread.join();
            return Err(e);
        }
        Err(_) => {
            let _ = thread.join();
            return Err("tray thread ended before the icon was created".to_string());
        }
    };
    Ok(Handle {
        window,
        pending,
        thread: Some(thread),
    })
}
