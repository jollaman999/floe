//! Marks a program puts on what it copies to keep it out of clipboard
//! history and sync: password managers put them on a password. A change
//! with one is not sent to the peer.
//!
//! | Desktop | Mark |
//! |---------|------|
//! | Linux (KDE's, which KeePassXC puts on every desktop) | [`KDE_HINT`] with the bytes `secret`, none, or none that can be read |
//! | Windows | [`WIN_EXCLUDE`] or [`WIN_VIEWER_IGNORE`] there, or [`WIN_HISTORY`] or [`WIN_CLOUD`] holding the DWORD 0 |
//! | macOS (nspasteboard.org) | [`MAC_CONCEALED`] or [`MAC_TRANSIENT`] there |
//!
//! The backends read the marks; what counts as one is decided here, so it is
//! tested on every system.

/// KDE's type: `secret` keeps Klipper from keeping the copy.
pub const KDE_HINT: &str = "x-kde-passwordManagerHint";
/// Windows: clipboard monitors are not to take the copy.
pub const WIN_EXCLUDE: &str = "ExcludeClipboardContentFromMonitorProcessing";
/// Windows: clipboard viewers are not to take the copy. Not Windows' own:
/// ClipMate's makers set it out for clipboard viewers, and some others,
/// such as Ditto, keep to it.
pub const WIN_VIEWER_IGNORE: &str = "Clipboard Viewer Ignore";
/// Windows: a DWORD, 0 keeps the copy out of the clipboard history (Win+V).
pub const WIN_HISTORY: &str = "CanIncludeInClipboardHistory";
/// Windows: a DWORD, 0 keeps the copy off the cloud clipboard (other
/// devices).
pub const WIN_CLOUD: &str = "CanUploadToCloudClipboard";
/// macOS: the copy is a password or other secret.
pub const MAC_CONCEALED: &str = "org.nspasteboard.ConcealedType";
/// macOS: the copy is there for a moment only (a program pasting through
/// the pasteboard and putting back what was there).
pub const MAC_TRANSIENT: &str = "org.nspasteboard.TransientType";

/// The Windows formats a mark may be in, to look for.
pub const WINDOWS: [&str; 4] = [WIN_EXCLUDE, WIN_VIEWER_IGNORE, WIN_HISTORY, WIN_CLOUD];

/// The offered type of [`KDE_HINT`] among `types`, to read, if any.
pub fn kde_hint(types: &[String]) -> Option<&String> {
    types.iter().find(|t| t.eq_ignore_ascii_case(KDE_HINT))
}

/// Whether `value`, read as [`KDE_HINT`], marks a secret: `secret`, or
/// nothing. A program that offers the type and gives no value is taken to
/// mean it, as one that cannot be read is: a copy kept back rather than a
/// password sent.
pub fn kde_secret(value: &[u8]) -> bool {
    let v = value.trim_ascii_end();
    let v = v.strip_suffix(b"\0").unwrap_or(v).trim_ascii();
    v.is_empty() || v.eq_ignore_ascii_case(b"secret")
}

/// [`KDE_HINT`] as `secret`, to go with files given to `Clipboard::set`
/// that clipboard history is not to keep: those of a copy still coming in,
/// whose paths go away with it.
pub fn kde_secret_hint() -> (String, Vec<u8>) {
    (KDE_HINT.to_owned(), b"secret".to_vec())
}

/// Whether `formats` given to `Clipboard::set` hold [`KDE_HINT`] as
/// `secret` ([`kde_secret_hint`]).
pub fn kde_secret_in(formats: &[(String, Vec<u8>)]) -> bool {
    formats
        .iter()
        .any(|(m, v)| m.eq_ignore_ascii_case(KDE_HINT) && kde_secret(v))
}

/// The mark among `present`, the [`WINDOWS`] formats the clipboard holds
/// with their bytes (`None` when they could not be read). A DWORD that
/// cannot be read is taken for 0: a copy is kept back rather than a
/// password sent.
pub fn windows(present: &[(&str, Option<Vec<u8>>)]) -> Option<&'static str> {
    WINDOWS.into_iter().find(|&want| {
        present.iter().any(|(name, data)| {
            *name == want
                && match want {
                    WIN_HISTORY | WIN_CLOUD => match data.as_deref() {
                        Some([a, b, c, d, ..]) => u32::from_le_bytes([*a, *b, *c, *d]) == 0,
                        _ => true,
                    },
                    _ => true,
                }
        })
    })
}

/// The mark among the pasteboard `types`, if any.
pub fn mac(types: &[String]) -> Option<&'static str> {
    [MAC_CONCEALED, MAC_TRANSIENT]
        .into_iter()
        .find(|want| types.iter().any(|t| t == want))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_kde_hint_is_found_and_only_secret_counts() {
        let types = strs(&["text/plain", "X-KDE-PasswordManagerHint", "UTF8_STRING"]);
        assert_eq!(
            kde_hint(&types).map(String::as_str),
            Some("X-KDE-PasswordManagerHint")
        );
        assert_eq!(kde_hint(&strs(&["text/plain", "x-kde-other"])), None);
        for v in [&b"secret"[..], b"secret\n", b"secret\0", b"SECRET"] {
            assert!(kde_secret(v), "{v:?}");
        }
        // Offered with no value: taken for a secret, as an unreadable one.
        for v in [&b""[..], b"\0", b" \n"] {
            assert!(kde_secret(v), "{v:?}");
        }
        for v in [&b"public"[..], b"secrets", b"not secret"] {
            assert!(!kde_secret(v), "{v:?}");
        }
    }

    #[test]
    fn files_kept_out_of_history_carry_the_kde_hint() {
        let files = ("text/uri-list".to_owned(), b"file:///a\r\n".to_vec());
        assert!(!kde_secret_in(std::slice::from_ref(&files)));
        assert!(kde_secret_in(&[files.clone(), kde_secret_hint()]));
        let public = (KDE_HINT.to_owned(), b"public".to_vec());
        assert!(!kde_secret_in(&[files, public]));
    }

    #[test]
    fn windows_marks_by_presence_or_a_dword_of_zero() {
        let dword = |n: u32| Some(n.to_le_bytes().to_vec());
        assert_eq!(windows(&[]), None);
        assert_eq!(windows(&[(WIN_EXCLUDE, None)]), Some(WIN_EXCLUDE));
        assert_eq!(
            windows(&[(WIN_VIEWER_IGNORE, Some(Vec::new()))]),
            Some(WIN_VIEWER_IGNORE)
        );
        assert_eq!(windows(&[(WIN_HISTORY, dword(0))]), Some(WIN_HISTORY));
        assert_eq!(windows(&[(WIN_CLOUD, dword(0))]), Some(WIN_CLOUD));
        // 1 lets the copy into the history and the cloud: no mark.
        assert_eq!(
            windows(&[(WIN_HISTORY, dword(1)), (WIN_CLOUD, dword(1))]),
            None
        );
        // Unreadable or short: kept back.
        assert_eq!(windows(&[(WIN_CLOUD, None)]), Some(WIN_CLOUD));
        assert_eq!(
            windows(&[(WIN_HISTORY, Some(vec![0, 0]))]),
            Some(WIN_HISTORY)
        );
        assert_eq!(windows(&[("CF_TEXT", None)]), None);
        // KeePassXC on Windows puts these three, with `1` in the first.
        let keepass = [
            (WIN_EXCLUDE, Some(b"1".to_vec())),
            (WIN_HISTORY, dword(0)),
            (WIN_CLOUD, dword(0)),
        ];
        assert_eq!(windows(&keepass), Some(WIN_EXCLUDE));
    }

    #[test]
    fn mac_marks_are_concealed_and_transient() {
        assert_eq!(mac(&strs(&["public.utf8-plain-text"])), None);
        assert_eq!(
            mac(&strs(&["public.utf8-plain-text", MAC_CONCEALED])),
            Some(MAC_CONCEALED)
        );
        assert_eq!(mac(&strs(&[MAC_TRANSIENT])), Some(MAC_TRANSIENT));
        assert_eq!(mac(&strs(&["org.nspasteboard.AutoGeneratedType"])), None);
        assert_eq!(mac(&[]), None);
    }
}
