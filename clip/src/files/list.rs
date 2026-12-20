//! File lists: the names sent in `FileOffer`, the local paths behind them, and
//! the `file://` URI lists desktops keep on the clipboard.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::MAX_ENTRIES;

/// Longest name in an offer, and longest part of one.
const NAME_MAX: usize = 4096;
const PART_MAX: usize = 255;
/// Deepest folder followed when listing.
const DEPTH_MAX: usize = 64;

/// One entry of an offer: a file, or a folder when `dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative path with `/` between parts, without the folder mark.
    pub name: String,
    pub size: u64,
    pub dir: bool,
    /// Where the bytes come from (sending side only).
    pub src: Option<PathBuf>,
}

impl Entry {
    /// The (name, size) pair `FileOffer` carries; a folder's name ends in `/`.
    pub fn wire(&self) -> (String, u64) {
        if self.dir {
            (format!("{}/", self.name), 0)
        } else {
            (self.name.clone(), self.size)
        }
    }
}

/// Longest part of a name the peer chose that an error text shows, in
/// characters.
const SHOWN_MAX: usize = 64;

/// Device names Windows opens instead of a file, with any extension: those
/// its documentation lists, the superscript digits and the console's
/// `CONIN$` and `CONOUT$` among them.
fn reserved_on_windows(part: &str) -> bool {
    let stem = part.split('.').next().unwrap_or("").trim_end_matches(' ');
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let Some(n) = upper
        .strip_prefix("COM")
        .or_else(|| upper.strip_prefix("LPT"))
    else {
        return false;
    };
    let mut digits = n.chars();
    matches!(
        (digits.next(), digits.next()),
        (Some('0'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
    )
}

/// The characters that turn the direction text is shown in (Unicode's
/// `Bidi_Control`): in a name they make it look like another, `exe.txt`
/// shown for `txt.exe`.
fn bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// `name`, which the peer chose, as error texts and notifications show it:
/// quoted, with control and direction characters escaped, and cut after
/// [`SHOWN_MAX`] characters.
pub fn shown(name: &str) -> String {
    let mut out = String::from("\"");
    for (i, c) in name.chars().enumerate() {
        if i == SHOWN_MAX {
            out.push('\u{2026}');
            break;
        }
        if bidi_control(c) {
            out.extend(c.escape_unicode());
        } else {
            out.extend(c.escape_debug());
        }
    }
    out.push('"');
    out
}

/// Checks that `name` (an offer name without the folder mark) stays inside
/// the folder it is written to on either system: relative, `/` between
/// non-empty parts, no `.` or `..` part (nor one Windows reads as such, like
/// `...` or `. `), no `\`, `:` (drive letters, streams), NUL or other control
/// characters, no direction characters ([`bidi_control`]), and no Windows
/// device name. Error texts show the name as [`shown`] does.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("empty name".into());
    }
    if name.len() > NAME_MAX {
        return Err(format!("name longer than {NAME_MAX} bytes"));
    }
    if let Some(c) = name
        .chars()
        .find(|&c| matches!(c, '\\' | ':') || c.is_control() || bidi_control(c))
    {
        return Err(format!(
            "{}: character {} not allowed",
            shown(name),
            c.escape_unicode()
        ));
    }
    if name.starts_with('/') {
        return Err(format!("{}: absolute path", shown(name)));
    }
    for part in name.split('/') {
        if part.is_empty() {
            return Err(format!("{}: empty part", shown(name)));
        }
        if part.len() > PART_MAX {
            return Err(format!(
                "{}: part longer than {PART_MAX} bytes",
                shown(name)
            ));
        }
        if part.trim_end_matches(['.', ' ']).is_empty() {
            return Err(format!("{}: part {} not allowed", shown(name), shown(part)));
        }
        if reserved_on_windows(part) {
            return Err(format!(
                "{}: {} is a device name on Windows",
                shown(name),
                shown(part)
            ));
        }
    }
    Ok(())
}

/// The entries of a received offer, checked: names (see [`check_name`]),
/// no repeats, at most [`MAX_ENTRIES`], sizes that add up within a `u64`, and
/// every entry inside a folder listed before it. How large a copy may be is
/// up to the room where it lands (see `super::space`).
pub fn from_wire(files: &[(String, u64)]) -> Result<Vec<Entry>, String> {
    if files.len() > MAX_ENTRIES {
        return Err(format!("{} entries, more than {MAX_ENTRIES}", files.len()));
    }
    let mut out = Vec::with_capacity(files.len());
    let mut seen = HashSet::new();
    let mut dirs = HashSet::new();
    let mut total: u64 = 0;
    for (raw, size) in files {
        let (name, dir) = match raw.strip_suffix('/') {
            Some(n) => (n, true),
            None => (raw.as_str(), false),
        };
        check_name(name)?;
        if dir && *size != 0 {
            return Err(format!("folder {} with size {size}", shown(name)));
        }
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(format!("{} listed twice", shown(name)));
        }
        if let Some((parent, _)) = name.rsplit_once('/')
            && !dirs.contains(parent)
        {
            return Err(format!("{} comes before its folder", shown(name)));
        }
        if dir {
            dirs.insert(name);
        }
        total = total
            .checked_add(*size)
            .ok_or_else(|| "sizes add up past 2^64 bytes".to_string())?;
        out.push(Entry {
            name: name.to_owned(),
            size: *size,
            dir,
            src: None,
        });
    }
    Ok(out)
}

/// The top-level names of `entries`, each once, in order.
pub fn top_level(entries: &[Entry]) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for e in entries {
        let first = e.name.split('/').next().unwrap_or(&e.name);
        if !out.contains(&first) {
            out.push(first);
        }
    }
    out
}

/// Total bytes of the files in `entries`.
pub fn total_size(entries: &[Entry]) -> u64 {
    entries.iter().map(|e| e.size).sum()
}

fn file_name(path: &Path) -> Option<String> {
    path.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Lists `paths` (files and folders, folders with everything in them) as
/// offer entries, folders before their contents and siblings by name.
/// Linked files are followed, linked folders inside a folder skipped, and so
/// is anything not a file or folder; a later top-level item with the name of
/// an earlier one is left out. Fails on a name [`check_name`] refuses, or past
/// [`MAX_ENTRIES`] (with a [`TooMany`] inside the error).
pub fn expand(paths: &[PathBuf]) -> io::Result<Vec<Entry>> {
    let mut l = Lister::default();
    for p in paths {
        let Some(name) = file_name(p) else {
            l.skipped(p, "has no name");
            continue;
        };
        if l.top.contains(&name.to_ascii_lowercase()) {
            l.skipped(p, "has the name of another copied item");
            continue;
        }
        let meta = fs::metadata(p)?;
        l.top.insert(name.to_ascii_lowercase());
        if meta.is_dir() {
            l.dir(p, name, 0)?;
        } else if meta.is_file() {
            l.file(p, name, meta.len())?;
        } else {
            l.skipped(p, "is not a file or folder");
        }
    }
    Ok(l.out)
}

#[derive(Default)]
struct Lister {
    out: Vec<Entry>,
    total: u64,
    top: HashSet<String>,
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

/// The error inside what [`expand`] returns past [`MAX_ENTRIES`].
#[derive(Debug)]
pub struct TooMany;

impl std::fmt::Display for TooMany {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "more than {MAX_ENTRIES} entries")
    }
}

impl std::error::Error for TooMany {}

/// Whether `e`, from [`expand`], is for too many entries.
pub fn is_too_many(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<TooMany>())
}

impl Lister {
    fn skipped(&self, p: &Path, why: &str) {
        eprintln!("clip: files: {} {why}; left out", p.display());
    }

    fn push(&mut self, e: Entry) -> io::Result<()> {
        check_name(&e.name).map_err(invalid)?;
        if self.out.len() >= MAX_ENTRIES {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, TooMany));
        }
        self.total = self
            .total
            .checked_add(e.size)
            .ok_or_else(|| invalid("sizes add up past 2^64 bytes".into()))?;
        self.out.push(e);
        Ok(())
    }

    fn file(&mut self, p: &Path, name: String, size: u64) -> io::Result<()> {
        self.push(Entry {
            name,
            size,
            dir: false,
            src: Some(p.to_path_buf()),
        })
    }

    fn dir(&mut self, p: &Path, name: String, depth: usize) -> io::Result<()> {
        if depth >= DEPTH_MAX {
            return Err(invalid(format!(
                "{}: more than {DEPTH_MAX} folders deep",
                p.display()
            )));
        }
        self.push(Entry {
            name: name.clone(),
            size: 0,
            dir: true,
            src: Some(p.to_path_buf()),
        })?;
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        for e in fs::read_dir(p)? {
            let e = e?;
            let child = e.path();
            match file_name(&child) {
                Some(n) => children.push((n, child)),
                None => self.skipped(&child, "has no name"),
            }
        }
        children.sort();
        for (n, child) in children {
            let full = format!("{name}/{n}");
            let meta = fs::symlink_metadata(&child)?;
            if meta.file_type().is_symlink() {
                match fs::metadata(&child) {
                    Ok(m) if m.is_file() => self.file(&child, full, m.len())?,
                    Ok(_) => self.skipped(&child, "is a link to a folder"),
                    Err(_) => self.skipped(&child, "is a broken link"),
                }
            } else if meta.is_dir() {
                self.dir(&child, full, depth + 1)?;
            } else if meta.is_file() {
                self.file(&child, full, meta.len())?;
            } else {
                self.skipped(&child, "is not a file or folder");
            }
        }
        Ok(())
    }
}

// ---- URIs ----

fn keep_in_uri(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/')
}

fn percent_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if keep_in_uri(b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

/// `file://` URI of an absolute Unix path.
pub fn unix_path_to_uri(path: &[u8]) -> String {
    format!("file://{}", percent_encode(path))
}

/// The local path of a `file://` URI on Unix: no host but `localhost`.
pub fn uri_to_unix_path(uri: &str) -> Option<Vec<u8>> {
    let rest = strip_file_scheme(uri)?;
    let path = match rest.strip_prefix("localhost") {
        Some(p) if p.starts_with('/') => p,
        _ if rest.starts_with('/') => rest,
        _ => return None,
    };
    let bytes = percent_decode(path)?;
    if bytes.contains(&0) {
        return None;
    }
    Some(bytes)
}

/// `file://` URI of a Windows path: `C:\a b` is `file:///C:/a%20b`, and
/// `\\host\share\x` is `file://host/share/x`.
pub fn windows_path_to_uri(path: &str) -> String {
    let slashed = path.replace('\\', "/");
    if let Some(unc) = slashed.strip_prefix("//") {
        let (host, rest) = unc.split_once('/').unwrap_or((unc, ""));
        return format!("file://{host}/{}", percent_encode(rest.as_bytes()));
    }
    let b = slashed.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return format!(
            "file:///{}:{}",
            b[0] as char,
            percent_encode(&slashed.as_bytes()[2..])
        );
    }
    format!("file:///{}", percent_encode(slashed.as_bytes()))
}

/// The Windows path of a `file://` URI, the reverse of
/// [`windows_path_to_uri`].
pub fn uri_to_windows_path(uri: &str) -> Option<String> {
    let rest = strip_file_scheme(uri)?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => return None,
    };
    let path = String::from_utf8(percent_decode(path)?).ok()?;
    if path.contains('\0') {
        return None;
    }
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return Some(format!(r"\\{host}{}", path.replace('/', "\\")));
    }
    let p = path.strip_prefix('/')?;
    let b = p.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && (b[1] == b':' || b[1] == b'|') {
        return Some(format!("{}:{}", b[0] as char, p[2..].replace('/', "\\")));
    }
    None
}

fn strip_file_scheme(uri: &str) -> Option<&str> {
    let head = uri.get(..7)?;
    head.eq_ignore_ascii_case("file://").then(|| &uri[7..])
}

#[cfg(unix)]
fn path_to_uri(p: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    unix_path_to_uri(p.as_os_str().as_bytes())
}

#[cfg(unix)]
fn uri_to_path(uri: &str) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let bytes = uri_to_unix_path(uri)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(&bytes)))
}

#[cfg(windows)]
fn path_to_uri(p: &Path) -> String {
    windows_path_to_uri(&p.to_string_lossy())
}

#[cfg(windows)]
fn uri_to_path(uri: &str) -> Option<PathBuf> {
    uri_to_windows_path(uri).map(PathBuf::from)
}

/// `text/uri-list` of `paths`: one URI per line, CRLF after each.
pub fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for p in paths {
        out.push_str(&path_to_uri(p));
        out.push_str("\r\n");
    }
    out.into_bytes()
}

/// The URIs of a `text/uri-list`, comment and blank lines left out.
fn uris(data: &[u8]) -> Option<Vec<&str>> {
    let text = std::str::from_utf8(data).ok()?;
    Some(
        text.split(['\r', '\n'])
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect(),
    )
}

/// The local paths of a `text/uri-list`; `None` unless it has at least one
/// URI and all of them are local `file://` ones.
pub fn parse_uri_list(data: &[u8]) -> Option<Vec<PathBuf>> {
    let uris = uris(data)?;
    if uris.is_empty() {
        return None;
    }
    uris.into_iter().map(uri_to_path).collect()
}

/// GNOME's `x-special/gnome-copied-files`: `copy`, then one URI per line.
pub fn gnome_copied_files(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::from("copy");
    for p in paths {
        out.push('\n');
        out.push_str(&path_to_uri(p));
    }
    out.into_bytes()
}

/// The paths of `x-special/gnome-copied-files`; a `cut` is taken as a copy,
/// since the files stay where they are.
pub fn parse_gnome_copied_files(data: &[u8]) -> Option<Vec<PathBuf>> {
    let text = std::str::from_utf8(data).ok()?;
    let (verb, rest) = text.split_once('\n')?;
    if !matches!(verb.trim(), "copy" | "cut") {
        return None;
    }
    parse_uri_list(rest.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_escape_the_folder_are_refused() {
        for ok in [
            "a.txt",
            "dir/sub/b c.bin",
            "\u{d55c}\u{ae00}.txt",
            "file.",
            ".hidden",
            "..x",
            "COMMA.txt",
            "console/x",
            "COM10",
            "LPT",
            "CONIN",
            "COM\u{b9}x",
            "\u{1f468}\u{200d}\u{1f469}.png",
        ] {
            assert_eq!(check_name(ok), Ok(()), "{ok}");
        }
        for bad in [
            "",
            "..",
            ".",
            "../x",
            "a/../b",
            "a/..",
            "./a",
            "/etc/passwd",
            "//host/share",
            "a//b",
            "a/",
            "C:x",
            "C:\\x",
            "a\\..\\b",
            "a\0b",
            "a\nb",
            "...",
            "a/. ./b",
            " ",
            "a:stream",
            "NUL",
            "con.txt",
            "dir/LPT1",
            "com9.log",
            "con.d/x",
            "COM0",
            "com\u{b9}",
            "LPT\u{b2}.txt",
            "d/lpt\u{b3} .log",
            "CONIN$",
            "conout$.txt",
            "a\u{202e}txt.exe",
            "\u{2066}x",
            "d/x\u{200f}",
            "a\u{61c}b",
        ] {
            assert!(check_name(bad).is_err(), "{bad:?} accepted");
        }
        assert!(check_name(&"a".repeat(256)).is_err());
        assert!(check_name(&format!("{}/b", "a".repeat(255))).is_ok());
    }

    #[test]
    fn errors_show_names_cut_and_escaped() {
        assert_eq!(shown("a\"b\nc"), "\"a\\\"b\\nc\"");
        assert_eq!(shown("x\u{202e}y"), "\"x\\u{202e}y\"");
        assert_eq!(shown("<b>&"), "\"<b>&\"");
        let long = format!("{}{}", "\u{d55c}".repeat(SHOWN_MAX), "tail");
        assert_eq!(
            shown(&long),
            format!("\"{}\u{2026}\"", "\u{d55c}".repeat(SHOWN_MAX))
        );
        let bad = format!("{}\u{202e}gpj.exe", "<b>x</b>".repeat(400));
        let e = check_name(&bad).unwrap_err();
        assert!(e.chars().count() < 2 * SHOWN_MAX, "{e}");
        assert!(e.ends_with("character \\u{202e} not allowed"), "{e}");
        assert!(!e.contains('\u{202e}'), "{e}");
        let e = from_wire(&[(format!("{}/x", "d".repeat(200)), 1)]).unwrap_err();
        assert!(e.chars().count() < 2 * SHOWN_MAX, "{e}");
    }

    #[test]
    fn an_offer_is_checked_as_a_whole() {
        let w = |v: &[(&str, u64)]| -> Vec<(String, u64)> {
            v.iter().map(|(n, s)| (n.to_string(), *s)).collect()
        };
        let got = from_wire(&w(&[("a.txt", 3), ("d/", 0), ("d/e/", 0), ("d/e/f", 9)])).unwrap();
        assert_eq!(got.len(), 4);
        assert!(got[1].dir && got[2].dir && !got[3].dir);
        assert_eq!(got[3].name, "d/e/f");
        assert_eq!(top_level(&got), vec!["a.txt", "d"]);
        assert_eq!(total_size(&got), 12);

        for bad in [
            w(&[("../a", 1)]),
            w(&[("a", 1), ("A", 1)]),
            w(&[("d/x", 1)]),
            w(&[("d/", 5)]),
            w(&[("a", u64::MAX), ("b", 1)]),
            w(&[("a", u64::MAX), ("b", u64::MAX)]),
        ] {
            assert!(from_wire(&bad).is_err(), "{bad:?}");
        }
        // No fixed limit on the size: past 4 GiB in one file and in all.
        let big = from_wire(&w(&[("a", 5 << 30), ("b", u64::MAX - (5 << 30))])).unwrap();
        assert_eq!(total_size(&big), u64::MAX);
        let many: Vec<(String, u64)> = (0..=MAX_ENTRIES).map(|i| (format!("f{i}"), 0)).collect();
        assert!(from_wire(&many).is_err());
    }

    #[test]
    fn entries_go_back_to_wire_names() {
        let d = Entry {
            name: "d".into(),
            size: 0,
            dir: true,
            src: None,
        };
        assert_eq!(d.wire(), ("d/".to_owned(), 0));
        let f = Entry {
            name: "d/f".into(),
            size: 7,
            dir: false,
            src: None,
        };
        assert_eq!(from_wire(&[d.wire(), f.wire()]).unwrap(), vec![d, f]);
    }

    #[test]
    fn unix_uris_round_trip() {
        let p = b"/home/u/a b/\xed\x95\x9c%#?.txt";
        let uri = unix_path_to_uri(p);
        assert_eq!(uri, "file:///home/u/a%20b/%ED%95%9C%25%23%3F.txt");
        assert_eq!(uri_to_unix_path(&uri).unwrap(), p);
        assert_eq!(uri_to_unix_path("file://localhost/x").unwrap(), b"/x");
        assert_eq!(uri_to_unix_path("FILE:///x%2Fy").unwrap(), b"/x/y");
        assert_eq!(uri_to_unix_path("file://otherhost/x"), None);
        assert_eq!(uri_to_unix_path("https://example.com/x"), None);
        assert_eq!(uri_to_unix_path("file:///a%00b"), None);
        assert_eq!(uri_to_unix_path("file:///a%zz"), None);
        assert_eq!(uri_to_unix_path("file:///a%2"), None);
    }

    #[test]
    fn windows_uris_round_trip() {
        for (path, uri) in [
            (r"C:\Users\me\a b.txt", "file:///C:/Users/me/a%20b.txt"),
            (r"D:\", "file:///D:/"),
            (r"\\nas\share\x y", "file://nas/share/x%20y"),
        ] {
            assert_eq!(windows_path_to_uri(path), uri, "{path}");
        }
        assert_eq!(
            uri_to_windows_path("file:///C:/Users/me/a%20b.txt").unwrap(),
            r"C:\Users\me\a b.txt"
        );
        assert_eq!(
            uri_to_windows_path("file://nas/share/x%20y").unwrap(),
            r"\\nas\share\x y"
        );
        assert_eq!(uri_to_windows_path("file:///c|/x").unwrap(), r"c:\x");
        let korean = "C:\\\u{d55c}\\b.txt";
        assert_eq!(
            uri_to_windows_path(&windows_path_to_uri(korean)).unwrap(),
            korean
        );
        assert_eq!(uri_to_windows_path("file:///home/x"), None);
        assert_eq!(uri_to_windows_path("http://x/y"), None);
    }

    #[cfg(unix)]
    #[test]
    fn uri_lists_and_gnome_copied_files() {
        let paths = vec![PathBuf::from("/tmp/a b"), PathBuf::from("/tmp/d")];
        let list = uri_list(&paths);
        assert_eq!(list, b"file:///tmp/a%20b\r\nfile:///tmp/d\r\n");
        assert_eq!(parse_uri_list(&list).unwrap(), paths);
        assert_eq!(
            parse_uri_list(b"# comment\nfile:///x\n\n").unwrap(),
            vec![PathBuf::from("/x")]
        );
        assert_eq!(parse_uri_list(b"file:///x\nhttps://e.com/\n"), None);
        assert_eq!(parse_uri_list(b"\r\n"), None);
        assert_eq!(parse_uri_list(b"\xff"), None);

        let g = gnome_copied_files(&paths);
        assert_eq!(g, b"copy\nfile:///tmp/a%20b\nfile:///tmp/d");
        assert_eq!(parse_gnome_copied_files(&g).unwrap(), paths);
        assert_eq!(
            parse_gnome_copied_files(b"cut\nfile:///x").unwrap(),
            vec![PathBuf::from("/x")]
        );
        assert_eq!(parse_gnome_copied_files(b"move\nfile:///x"), None);
        assert_eq!(parse_gnome_copied_files(b"copy"), None);
    }

    #[test]
    fn folders_are_listed_whole_in_order() {
        let t = super::super::tests::TempDir::new("expand");
        let root = t.path();
        fs::create_dir_all(root.join("d/sub")).unwrap();
        fs::create_dir_all(root.join("d/empty")).unwrap();
        fs::write(root.join("d/sub/z.txt"), b"zz").unwrap();
        fs::write(root.join("d/b.txt"), b"bbb").unwrap();
        fs::write(root.join("top.bin"), vec![1u8; 10]).unwrap();
        fs::create_dir_all(root.join("other")).unwrap();
        fs::write(root.join("other/top.bin"), b"x").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("d/sub"), root.join("d/linkdir")).unwrap();
            std::os::unix::fs::symlink(root.join("top.bin"), root.join("d/linkfile")).unwrap();
        }
        let got = expand(&[
            root.join("top.bin"),
            root.join("d"),
            root.join("other/top.bin"),
        ])
        .unwrap();
        let names: Vec<(String, u64, bool)> = got
            .iter()
            .map(|e| (e.name.clone(), e.size, e.dir))
            .collect();
        let mut want = vec![
            ("top.bin".to_owned(), 10, false),
            ("d".to_owned(), 0, true),
            ("d/b.txt".to_owned(), 3, false),
            ("d/empty".to_owned(), 0, true),
        ];
        #[cfg(unix)]
        want.push(("d/linkfile".to_owned(), 10, false));
        want.push(("d/sub".to_owned(), 0, true));
        want.push(("d/sub/z.txt".to_owned(), 2, false));
        assert_eq!(names, want);
        assert_eq!(got[2].src.as_deref(), Some(root.join("d/b.txt").as_path()));
        let wire: Vec<(String, u64)> = got.iter().map(Entry::wire).collect();
        assert!(from_wire(&wire).is_ok());

        assert!(expand(&[root.join("missing")]).is_err());
        fs::write(root.join("bad\\name"), b"").unwrap();
        assert!(expand(&[root.join("bad\\name")]).is_err());
    }

    #[test]
    fn too_many_entries_are_told_apart_from_other_errors() {
        let mut l = Lister {
            out: vec![
                Entry {
                    name: "x".into(),
                    size: 0,
                    dir: false,
                    src: None,
                };
                MAX_ENTRIES
            ],
            ..Lister::default()
        };
        let e = l.file(Path::new("/y"), "y".into(), 1).unwrap_err();
        assert!(is_too_many(&e), "{e}");
        assert_eq!(e.to_string(), format!("more than {MAX_ENTRIES} entries"));
        let other = l.file(Path::new("/z"), "../z".into(), 1).unwrap_err();
        assert!(!is_too_many(&other));
    }
}
