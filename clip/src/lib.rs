//! Clipboard sharing between server and client.
//!
//! Each side has a [`Clipboard`]: [`watch`](Clipboard::watch) reports what another
//! program put on the desktop clipboard, [`set`](Clipboard::set) puts what the peer
//! sent. Contents travel as (MIME type, bytes) pairs, the `formats` of
//! `proto::Msg::ClipOffer`, in three types:
//!
//! | MIME | bytes |
//! |------|-------|
//! | [`MIME_TEXT`] | UTF-8 text, LF line ends |
//! | [`MIME_HTML`] | UTF-8 HTML fragment or document |
//! | [`MIME_PNG`] | a PNG file |
//! | [`files::MIME_FILES`] | local files copied in a file manager, as `file://` URIs; never sent as is (see [`files`]) |
//!
//! Loops are cut in two places. A backend ignores changes it made itself, and a
//! change whose [`fingerprint`] equals what the peer last sent is not reported:
//! the other side holds it already. A clipboard manager that copies what was
//! just set would otherwise send it back. Nor is what was last reported from
//! here, read again; but text copied again in other formatting is, and so are
//! files copied again, which may have changed since, save right after they were
//! reported, as a clipboard manager puts them back. A change
//! reported but not sent ([`OnChange`] says so) and copied files whose copy
//! did not get to the peer are not held there: copied again, they are
//! reported again ([`files_not_shared`]). Nor is what the peer sent once the
//! clipboard did not take it.
//!
//! What of a copy does not fit in one message (`proto::MAX_FRAME_LEN`) stays
//! here, a picture first, and the rest goes; the user is told what did not.
//!
//! A copy the copying program marked secret (a password manager's, see
//! [`mark`]) is not reported. When what this side reported goes off the
//! clipboard and leaves it empty, an empty list is reported, for the peer to
//! empty its clipboard with [`Clipboard::clear`] if it still holds that.
//!
//! Backends: [`portal::PortalClipboard`] on Linux (the Clipboard portal on a
//! RemoteDesktop or InputCapture session), [`x11::X11Clipboard`] in an X11
//! session, [`wlr::WlrClipboard`] on wlroots desktops
//! (Sway, Hyprland: the data-control protocol), [`windows::WinClipboard`] on Windows,
//! [`mac::MacClipboard`] on macOS (text, HTML and PNG, an image there as TIFF
//! only read as PNG, and copied files).

use std::fmt;

pub mod age;
pub mod bitmap;
pub mod convert;
pub mod files;
mod gate;
pub mod mark;
pub mod used;

#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(target_os = "linux")]
pub mod portal;
#[cfg(windows)]
pub mod windows;
#[cfg(target_os = "linux")]
pub mod wlr;
#[cfg(target_os = "linux")]
pub mod x11;

pub use files::list::said;
pub use gate::{Delivery, Gate, Here, Sharing, files_not_shared, fingerprint, offer_len};

/// UTF-8 text with LF line ends.
pub const MIME_TEXT: &str = "text/plain;charset=utf-8";
/// UTF-8 HTML.
pub const MIME_HTML: &str = "text/html";
/// A PNG file.
pub const MIME_PNG: &str = "image/png";

/// Clipboard contents as (MIME type, bytes) pairs.
pub type Formats = Vec<(String, Vec<u8>)>;

/// Called with each change another program made to the desktop clipboard;
/// an empty list when what was reported last went off it, leaving it empty.
/// Returns whether the change went to the peer: one that did not (nothing
/// connected, or the connection went) is not taken for what the peer
/// holds, so copied again it is reported again. Of an empty list the
/// answer is not looked at.
pub type OnChange = Box<dyn FnMut(Formats) -> bool + Send>;

/// The desktop clipboard of one side.
pub trait Clipboard {
    /// Reports later changes made by other programs to `on_change`, replacing an
    /// earlier callback. It runs on a thread of the backend; it must not call
    /// `watch` itself, and a slow one delays the next change.
    fn watch(&mut self, on_change: OnChange);

    /// Puts `formats` on the desktop clipboard. A [`files::MIME_FILES`] list
    /// is put as files, alone; on Linux with [`mark::kde_secret_hint`] too
    /// when `formats` hold it, for clipboard history not to keep them.
    /// Otherwise types other than the three MIME constants are skipped, and
    /// none of them left is [`ClipError::NoUsableFormat`].
    fn set(&mut self, formats: Formats) -> Result<(), ClipError> {
        let fp = fingerprint(&formats);
        self.put(formats, fp, &|| true).map(|_| ())
    }

    /// [`set`](Clipboard::set) of `formats`, whose [`fingerprint`] is `fp`,
    /// if they are still `wanted`; returns whether they were put. Asked
    /// right before they go there, once a change being read then was
    /// reported, and now and then while that is waited for. Must not wait
    /// for the clipboard itself.
    fn put(
        &mut self,
        formats: Formats,
        fp: Option<u64>,
        wanted: &dyn Fn() -> bool,
    ) -> Result<bool, ClipError>;

    /// Empties the desktop clipboard if it still holds what `set` put
    /// last, of [`fingerprint`] `fp`, nothing having changed it since;
    /// returns whether it did.
    fn clear(&mut self, fp: u64) -> Result<bool, ClipError>;

    /// The clipboard as one that takes a received copy of files before it
    /// is in (see [`files::paste`]), when it can.
    fn paste(&self) -> Option<std::sync::Arc<dyn files::Paste>> {
        None
    }

    /// What the clipboard takes both sides to hold, as a handle apart from
    /// it, for when the peer is another one ([`Sharing::rejoined`]); `None`
    /// when it keeps no such thing.
    fn sharing(&self) -> Option<Sharing> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipError {
    /// None of the formats is one this crate handles.
    NoUsableFormat,
    /// An offer or a single format is larger than allowed.
    TooLarge { len: usize, max: usize },
    /// The clipboard session is gone (Linux: the portal closed it).
    Closed,
    /// An image could not be decoded or converted.
    Image(String),
    /// A system call failed (Windows, macOS).
    Os(String),
    /// A portal call failed (Linux).
    Portal(String),
    /// The clipboard took what was put and dropped it again (macOS: file
    /// URLs it cannot hand on to other programs, as those of files on a
    /// network volume).
    Refused(String),
}

impl fmt::Display for ClipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoUsableFormat => f.write_str("no clipboard format this side can use"),
            Self::TooLarge { len, max } => write!(f, "clipboard of {len} bytes exceeds {max}"),
            Self::Closed => f.write_str("the clipboard session is closed"),
            Self::Image(e) => write!(f, "image: {e}"),
            Self::Os(e) => write!(f, "system: {e}"),
            Self::Portal(e) => write!(f, "portal: {e}"),
            Self::Refused(e) => write!(f, "refused: {e}"),
        }
    }
}

impl std::error::Error for ClipError {}

/// The canonical MIME type `mime` stands for, ignoring ASCII case. Plain
/// `text/plain` is taken as UTF-8.
pub fn canonical_mime(mime: &str) -> Option<&'static str> {
    [
        (MIME_TEXT, MIME_TEXT),
        ("text/plain", MIME_TEXT),
        (MIME_HTML, MIME_HTML),
        (MIME_PNG, MIME_PNG),
    ]
    .into_iter()
    .find(|(m, _)| m.eq_ignore_ascii_case(mime))
    .map(|(_, c)| c)
}

/// `formats` with canonical MIME types, unknown ones and repeats dropped, in
/// the order text, HTML, PNG.
pub fn usable(mut formats: Formats) -> Result<Formats, ClipError> {
    let mut out: Formats = Vec::new();
    for want in [MIME_TEXT, MIME_HTML, MIME_PNG] {
        if let Some((_, data)) = formats
            .iter_mut()
            .find(|(m, _)| canonical_mime(m) == Some(want))
        {
            out.push((want.to_owned(), std::mem::take(data)));
        }
    }
    if out.is_empty() {
        return Err(ClipError::NoUsableFormat);
    }
    Ok(out)
}

/// The most types [`sizes_said`] lists.
const SAID_MAX: usize = 16;

/// "text/plain;charset=utf-8 5 B, image/png 300 B", for the log. The peer
/// chose the types: each is shown as [`said`] shows it, and the first
/// [`SAID_MAX`] alone.
pub fn sizes_said<'a>(sizes: impl IntoIterator<Item = (&'a str, usize)>) -> String {
    let mut sizes = sizes.into_iter();
    let mut parts: Vec<String> = sizes
        .by_ref()
        .take(SAID_MAX)
        .map(|(m, len)| format!("{} {len} B", said(m)))
        .collect();
    let more = sizes.count();
    if more > 0 {
        parts.push(format!("{more} more"));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_of_the_peer_stay_on_one_short_line() {
        assert_eq!(
            sizes_said([(MIME_TEXT, 5), (MIME_PNG, 300)]),
            "text/plain;charset=utf-8 5 B, image/png 300 B"
        );
        assert_eq!(sizes_said([("a\n[1.0] forged", 1)]), "a\\n[1.0] forged 1 B");
        let long = "x".repeat(1000);
        let line = sizes_said(vec![(long.as_str(), 1); 1000]);
        assert!(line.ends_with(", 984 more"), "{line}");
        assert!(line.len() < 2000, "{}", line.len());
    }

    #[test]
    fn mimes_are_matched_without_case_and_ordered() {
        assert_eq!(canonical_mime("TEXT/PLAIN"), Some(MIME_TEXT));
        assert_eq!(canonical_mime("text/plain;charset=UTF-8"), Some(MIME_TEXT));
        assert_eq!(canonical_mime("text/uri-list"), None);
        let got = usable(vec![
            ("image/png".into(), b"p".to_vec()),
            ("text/uri-list".into(), b"u".to_vec()),
            ("text/plain".into(), b"t".to_vec()),
            (MIME_TEXT.into(), b"second".to_vec()),
        ])
        .unwrap();
        assert_eq!(
            got,
            vec![
                (MIME_TEXT.to_owned(), b"t".to_vec()),
                (MIME_PNG.to_owned(), b"p".to_vec()),
            ]
        );
        assert_eq!(
            usable(vec![("x/y".into(), Vec::new())]),
            Err(ClipError::NoUsableFormat)
        );
    }
}
