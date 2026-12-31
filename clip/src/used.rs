//! Whether somebody used this computer since a moment: pressed a key or a
//! button, or moved the mouse, the keys and moves Floe itself puts in too.
//! Asked of the desktop only when the [`Gate`](crate::Gate) has to know, so
//! nothing wakes up for it.

use std::sync::Arc;
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
use std::time::Duration;
use std::time::Instant;

/// Whether nobody used this computer since the given moment: false also when
/// that is not known.
pub type Unused = Arc<dyn Fn(Instant) -> bool + Send + Sync>;

/// Of a desktop that says how long ago it was used last.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) fn by(idle: impl Fn() -> Option<Duration> + Send + Sync + 'static) -> Unused {
    Arc::new(move |since| idle().is_some_and(|i| i > since.elapsed()))
}

/// Of an X server (`DISPLAY`), through its screen saver extension.
#[cfg(target_os = "linux")]
pub(crate) fn x11_idle() -> Option<Duration> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::screensaver::ConnectionExt as _;

    let (conn, screen) = x11rb::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let info = conn.screensaver_query_info(root).ok()?.reply().ok()?;
    Some(Duration::from_millis(info.ms_since_user_input.into()))
}

/// Of GNOME, on the session bus. No other desktop has this.
#[cfg(target_os = "linux")]
pub(crate) fn gnome_idle(bus: &proto::bus::Connection) -> Option<Duration> {
    let reply = bus
        .call_method(
            Some("org.gnome.Mutter.IdleMonitor"),
            "/org/gnome/Mutter/IdleMonitor/Core",
            Some("org.gnome.Mutter.IdleMonitor"),
            "GetIdletime",
            &(),
        )
        .ok()?;
    Some(Duration::from_millis(reply.body().deserialize().ok()?))
}

/// Of the Windows session this process is in.
#[cfg(windows)]
pub(crate) fn windows_idle() -> Option<Duration> {
    use windows_sys::Win32::System::SystemInformation::GetTickCount;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: a plain call; `info` is of the size it says.
    if unsafe { GetLastInputInfo(&mut info) } == 0 {
        return None;
    }
    // SAFETY: a plain call. Both count the same milliseconds, around 32 bits.
    let ms = unsafe { GetTickCount() }.wrapping_sub(info.dwTime);
    Some(Duration::from_millis(ms.into()))
}

/// Of the macOS login session this process is in.
#[cfg(target_os = "macos")]
pub fn mac() -> Unused {
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, ty: u32) -> f64;
    }
    /// kCGEventSourceStateCombinedSessionState: what programs put in too.
    const SESSION: i32 = 0;
    /// kCGAnyInputEventType.
    const ANY: u32 = !0;
    by(|| {
        // SAFETY: a plain call.
        let s = unsafe { CGEventSourceSecondsSinceLastEventType(SESSION, ANY) };
        Duration::try_from_secs_f64(s).ok()
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    use proto::bus::{Connection, block_on};
    use zbus::connection::Builder;

    use super::*;

    /// A GNOME that hangs does not answer. The connection's limit ends the
    /// wait, and what was read counts as copied then.
    #[test]
    fn a_gnome_that_does_not_answer_is_not_waited_for_long() {
        const LIMIT: Duration = Duration::from_secs(1);
        let mut daemon = match Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
        {
            Ok(d) => d,
            Err(e) => {
                eprintln!("no dbus-daemon here ({e}): not looked at");
                return;
            }
        };
        let mut address = String::new();
        BufReader::new(daemon.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let open = || Connection::open(Builder::address(address.trim()).method_timeout(LIMIT));
        let asks = open().unwrap();
        // Nobody of that name: known at once.
        let at = Instant::now();
        assert_eq!(gnome_idle(&asks), None);
        assert!(at.elapsed() < LIMIT, "{:?}", at.elapsed());

        let hangs = open().unwrap();
        block_on(hangs.inner().request_name("org.gnome.Mutter.IdleMonitor")).unwrap();
        let at = Instant::now();
        assert!(!by(move || gnome_idle(&asks))(at));
        let took = at.elapsed();
        let _ = daemon.kill();
        let _ = daemon.wait();
        assert!((LIMIT..LIMIT * 8).contains(&took), "{took:?}");
    }
}
