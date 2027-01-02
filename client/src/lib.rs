//! Linux client: injects input received from the server.
//!
//! [`run`] opens a RemoteDesktop session through the xdg desktop portal, takes
//! the libei socket it hands out, and injects what the server sends: absolute
//! pointer positions from the UDP motion channel, and Enter / Leave, keys,
//! buttons and wheel from the TCP control channel. The screen size sent in
//! `Hello` is the bounding box of the absolute pointer regions libei reports.
//!
//! The motion channel: the client binds an ephemeral UDP port and, right after
//! `Welcome` and then every 2 seconds, sends a motion datagram (position 0, 0)
//! from it to the server's UDP port (the TCP port). The server sends motion to
//! where that came from; NATs and stateful firewalls keep the path open. The
//! server's `Ping` is answered with a `Pong` carrying the same value.
//!
//! When the portal grants clipboard access, the desktop clipboard is shared
//! with the server both ways: a change made by another program goes out as
//! `ClipOffer`, and the server's offers are put on the clipboard; an offer
//! emptied on one side (`ClipClear`) is emptied on the other while it is
//! still there. Files
//! copied in a file manager travel both ways too, over a second connection.
//!
//! In an X11 session (Xfce and other X11 desktops: `XDG_SESSION_TYPE=x11`, or
//! `DISPLAY` set without `WAYLAND_DISPLAY`) the injector uses XTEST instead,
//! the screen is the RandR monitors, and the clipboard is shared through the
//! `CLIPBOARD` selection (text, HTML, PNG and files).
//!
//! On wlroots desktops (Sway, Hyprland), whose portal cannot hand out a libei
//! socket, the injector uses the compositor's virtual pointer and virtual
//! keyboard protocols instead, the screen is the outputs, and the clipboard
//! is shared through data-control (text, HTML, PNG and files).
//!
//! On macOS the injector posts Quartz events instead, the screen is every
//! active display together, and the pasteboard is shared (text, HTML and
//! PNG). Files come over too, but copied ones are not put on the
//! pasteboard: dragged ones are dropped as file promises, written where they
//! land while they come.

use std::fmt;
use std::io;
use std::sync::Arc;

use proto::status::Status;

#[cfg(target_os = "linux")]
mod answers;
#[cfg(windows)]
mod board;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
mod cliplink;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
mod dial;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
mod drag;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
mod drag_out;
#[cfg(target_os = "linux")]
mod ei;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
mod filelink;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
mod inject;
#[cfg_attr(not(windows), allow(dead_code))]
mod late;
#[cfg(target_os = "macos")]
mod mac;
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod mac_logic;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
mod mine;
#[cfg(windows)]
mod others;
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
mod pass;
#[cfg(target_os = "linux")]
pub mod portal;
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
mod session;
#[cfg(windows)]
mod stray;
#[cfg_attr(not(windows), allow(dead_code))]
mod turn;
#[cfg(windows)]
mod win;
#[cfg(windows)]
pub mod windesk;
#[cfg_attr(not(windows), allow(dead_code))]
mod winmap;
#[cfg(windows)]
pub use winmap::{HeldPage, has_input, holds_any};
#[cfg(target_os = "linux")]
mod wlr;
#[cfg(target_os = "linux")]
mod x11;

pub use dial::Server;

/// Name used for the log prefix, the libei client name and the state folder.
pub const APP: &str = "floe";

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Where the server is; a name is looked up each time the client connects.
    pub server: Server,
    /// Pairing secret shared with the server.
    pub secret: String,
    /// Which server key is taken: the server must prove it holds it.
    pub trust: proto::Trust,
    /// Name of this machine, sent in `Hello`.
    pub name: String,
}

/// The key of a Windows client's input helper, which only SYSTEM and
/// Administrators read. The helper proves with it to the server that it is
/// the helper its service started (`proto::HelperNote::Proof`): the server
/// then sends what is typed for a UAC prompt, the lock screen or an
/// administrator's window to nobody else under this client's name, whoever
/// knows the pairing secret.
pub struct HelperKey {
    key: proto::Identity,
    /// The helper is taken away: the server is to forget the key.
    forget: std::sync::atomic::AtomicBool,
    /// Hears whether the server takes the key, each time it says so.
    hears: Option<Box<dyn Fn(bool) + Send + Sync>>,
}

impl HelperKey {
    pub fn new(key: proto::Identity) -> HelperKey {
        HelperKey {
            key,
            forget: std::sync::atomic::AtomicBool::new(false),
            hears: None,
        }
    }

    /// `hears` is called with whether the server takes this key (false: it
    /// knows another one for this client), each time a server says so.
    pub fn hearing(mut self, hears: impl Fn(bool) + Send + Sync + 'static) -> HelperKey {
        self.hears = Some(Box::new(hears));
        self
    }

    /// The helper is taken away for good: as it ends, it tells the server to
    /// forget its key.
    pub fn forget(&self) {
        self.forget
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn forgets(&self) -> bool {
        self.forget.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn key(&self) -> &proto::Identity {
        &self.key
    }

    pub(crate) fn told(&self, known: bool) {
        if let Some(hears) = &self.hears {
            hears(known);
        }
    }
}

#[derive(Debug)]
pub enum ClientError {
    /// This platform has no injector.
    Unsupported,
    Io(io::Error),
    Proto(proto::ProtoError),
    /// The server sent something this client does not expect.
    Protocol(String),
    /// The injector (portal session and libei, or the X display) could not
    /// be opened, or stopped.
    Injector(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => {
                f.write_str("input injection is only implemented on Linux, Windows and macOS")
            }
            Self::Io(e) => write!(f, "i/o error: {e}"),
            Self::Proto(e) => write!(f, "{e}"),
            Self::Protocol(e) => write!(f, "protocol: {e}"),
            Self::Injector(e) => write!(f, "injector: {e}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<proto::ProtoError> for ClientError {
    fn from(e: proto::ProtoError) -> Self {
        Self::Proto(e)
    }
}

/// Whether the client turns the wheel the other way, up and down and left
/// and right, from the next wheel move on.
pub fn set_reverse_wheel(on: bool) {
    inject::set_reverse_wheel(on);
}

/// Whether a macOS client posts the server's Control keys as Command and
/// its Command (Windows) keys as Control, from the next key on. Other
/// clients post every key as it is.
pub fn set_swap_control_command(on: bool) {
    mac_logic::set_swap_control_command(on);
}

/// Whether this process may post input now (macOS: the Accessibility
/// permission), without asking for it.
#[cfg(target_os = "macos")]
pub fn may_post_input() -> bool {
    mac::access_granted(false)
}

/// Whether this session is used from another computer (see
/// `proto::remote`); not known is taken as not.
pub(crate) fn remote_session() -> bool {
    #[cfg(windows)]
    return windesk::remote_session();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    return proto::remote::session() == Some(true);
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    false
}

/// Runs the client: opens the injector, then connects to the server and
/// reconnects 2 seconds after each disconnect. Blocks; returns only when the
/// injector cannot go on (portal refused or closed, libei disconnected).
pub fn run(cfg: ClientConfig) -> Result<(), ClientError> {
    run_with(cfg, Arc::new(Status::new()))
}

/// Like [`run`], and keeps `status` up to date. Also returns, with `Ok`, once
/// [`Status::request_quit`] was called and the keys and buttons held down on
/// this desktop are released. A program that has [`proto::log::start`] run
/// first keeps the input going while its standard error takes no text.
pub fn run_with(cfg: ClientConfig, status: Arc<Status>) -> Result<(), ClientError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        // macOS: without the permission to post input, waits for it.
        #[cfg(target_os = "macos")]
        if !mac::wait_for_access(&status) {
            return Ok(());
        }
        status.set_connecting(&cfg.server.to_string());
        let (events_tx, events) = std::sync::mpsc::channel();
        #[cfg(target_os = "linux")]
        let (inj, injector) = if x11::x11_session() {
            x11::start(events_tx.clone(), status.clone())?
        } else if wlr::chosen() {
            wlr::start(events_tx.clone(), status.clone())?
        } else {
            match ei::start(events_tx.clone(), status.clone()) {
                // The dialog was called off for it.
                Err(_) if status.quit_requested() => return Ok(()),
                started => started?,
            }
        };
        #[cfg(target_os = "macos")]
        let (inj, injector) = mac::start(events_tx.clone(), status.clone())?;
        if let Some(link) = &inj.clip {
            filelink::enable(link);
        }
        #[cfg(target_os = "macos")]
        if let Some(files) = inj.clip.as_ref().and_then(|l| l.files()) {
            let files = Arc::downgrade(&files);
            dnd::sink_mac::stop_copies_with(move |id| {
                if let Some(f) = files.upgrade() {
                    f.cancel_copy(id);
                }
            });
        }
        let r = match session::wait_screen(&events, &status)? {
            Some(screen) => {
                // It may have waited for a monitor, which showed as an error.
                status.set_connecting(&cfg.server.to_string());
                session::serve(&cfg, screen, &inj, &status, &events_tx, &events)
            }
            None => Ok(()),
        };
        // The injector applies what is queued, the release of held keys
        // included, and stops once its last command sender is gone.
        drop(inj);
        let _ = injector.join();
        r
    }
    #[cfg(windows)]
    {
        proto::prio::keep_fine_timer();
        status.set_connecting(&cfg.server.to_string());
        let (events_tx, events) = std::sync::mpsc::channel();
        let (inj, injector) = win::start(events_tx.clone(), status.clone(), false, None)?;
        if let Some(link) = &inj.clip {
            filelink::enable(link);
        }
        let Some(screen) = session::wait_screen(&events, &status)? else {
            return Ok(());
        };
        // Takes turns with the input helper when its service runs.
        windesk::tell_turns(events_tx.clone(), false);
        let mode = session::Mode {
            turn: &windesk::UserTurn::new(),
            grace: session::TURN_GRACE,
            drags: true,
            helper: false,
            proof: None,
            remote: &remote_session,
        };
        let r = session::serve_with(&cfg, screen, &inj, &status, &events_tx, &events, &mode);
        drop(inj);
        let _ = injector.join();
        r
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        let _ = (cfg, status);
        Err(ClientError::Unsupported)
    }
}

/// Lets go of what `held` says the input helper that is gone left down
/// in this session, on the desktop that gets the input now, for a service that
/// starts the next helper only later. Connects to nothing.
#[cfg(windows)]
pub fn let_go_of_held(held: &HeldPage) {
    win::let_go_of_held(held);
}

/// The input helper of a Windows client (`floe agent`, run as SYSTEM
/// in the session at the console by the `Floe` service): connected under
/// the client's name next to the user's client while its service runs,
/// and sent all of the client's input, or, by turns, only what the user's
/// client cannot inject: while the UAC prompt, the lock screen or the logon
/// screen gets it, or an elevated window is in the way (see `turn`).
/// Input only: no clipboard, no files, no drags. Returns as [`run_with`]
/// does: after [`Status::request_quit`], which its service asks for before
/// it ends the process, with the keys and buttons held down let go of. Those
/// are noted in `held`, which the service keeps for the next helper.
#[cfg(windows)]
pub fn run_agent(
    cfg: ClientConfig,
    status: Arc<Status>,
    held: Option<&'static HeldPage>,
    proof: Option<Arc<HelperKey>>,
) -> Result<(), ClientError> {
    proto::prio::keep_fine_timer();
    let (events_tx, events) = std::sync::mpsc::channel();
    let (inj, injector) = win::start(events_tx.clone(), status.clone(), true, held)?;
    let Some(screen) = session::wait_screen(&events, &status)? else {
        return Ok(());
    };
    windesk::tell_turns(events_tx.clone(), true);
    // The helper takes its turn only in the session at the console
    // (`AgentTurn`), not in one used from another computer.
    let mode = session::Mode {
        turn: &windesk::AgentTurn::new(),
        grace: session::TURN_GRACE,
        drags: false,
        helper: true,
        proof,
        remote: &|| false,
    };
    let r = session::serve_with(&cfg, screen, &inj, &status, &events_tx, &events, &mode);
    drop(inj);
    let _ = injector.join();
    r
}
