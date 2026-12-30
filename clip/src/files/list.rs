//! File lists: the names sent in `FileOffer`, the local paths behind them, and
//! the `file://` URI lists desktops keep on the clipboard.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use proto::bidi_control;
use unicode_normalization::UnicodeNormalization;

use super::MAX_ENTRIES;
use super::meta::{self, FileMeta};
use super::notice::{Fault, NameFault};

/// Longest name in an offer, in bytes.
pub const NAME_MAX: usize = 4096;
/// Longest part of a name in an offer, in UTF-16 units: what Windows and
/// macOS take. A receiver whose system takes less shortens it (see
/// [`Rules`]).
pub const PART_MAX: usize = 255;
/// Most bytes the names and sizes of one offer take on the wire. An offer
/// goes in parts of a frame each (`Msg::FileOfferMore`); this bounds what a
/// receiver holds while they come.
pub const OFFER_MAX: usize = 64 << 20;
/// Deepest folder followed when listing, and taken in an offer: no Floe
/// has ever offered a deeper one.
pub const DEPTH_MAX: usize = 64;

/// One entry of an offer: a file, or a folder when `dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative path with `/` between parts, without the folder mark.
    pub name: String,
    pub size: u64,
    pub dir: bool,
    /// Where the bytes come from (sending side only).
    pub src: Option<PathBuf>,
    /// When it was changed last, and whether it may be run: at its source.
    pub meta: FileMeta,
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
    // Most names: none of the devices' is longer.
    if stem.len() > "CONOUT$".len() {
        return false;
    }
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

/// `name`, which the peer chose, as error texts and notifications show it:
/// quoted, with control and direction characters escaped, and cut after
/// [`SHOWN_MAX`] characters.
pub fn shown(name: &str) -> String {
    format!("\"{}\"", said(name))
}

/// [`shown`] without the quotes.
pub fn said(name: &str) -> String {
    let mut out = String::new();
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
    out
}

/// Checks that `name` (an offer name without the folder mark) stays inside
/// the folder it is written to on either system: relative, `/` between
/// non-empty parts, no `.` or `..` part (nor one Windows reads as such, like
/// `...` or `. `), no `\`, `:` (drive letters, streams), NUL or other control
/// characters, no direction characters ([`bidi_control`]), and no Windows
/// device name. Error texts show the name as [`shown`] does.
pub fn check_name(name: &str) -> Result<(), NameFault> {
    if name.is_empty() {
        return Err(NameFault::Empty);
    }
    if name.len() > NAME_MAX {
        return Err(NameFault::TooLong);
    }
    // A drag of many files is named while the cursor crosses: ASCII, most of
    // them, goes by its bytes.
    let plain = |b: u8| matches!(b, b' '..=b'~') && !matches!(b, b'\\' | b':');
    if !name.bytes().all(plain)
        && let Some(ch) = name
            .chars()
            .find(|&c| matches!(c, '\\' | ':') || c.is_control() || bidi_control(c))
    {
        return Err(NameFault::Char {
            name: name.to_owned(),
            ch,
        });
    }
    if name.starts_with('/') {
        return Err(NameFault::Absolute(name.to_owned()));
    }
    for part in name.split('/') {
        if part.is_empty() {
            return Err(NameFault::EmptyPart(name.to_owned()));
        }
        if part.len() > PART_MAX && part.encode_utf16().count() > PART_MAX {
            return Err(NameFault::PartTooLong(name.to_owned()));
        }
        let fault = |part: &str| (name.to_owned(), part.to_owned());
        if part.trim_end_matches(['.', ' ']).is_empty() {
            let (name, part) = fault(part);
            return Err(NameFault::PartNotAllowed { name, part });
        }
        if reserved_on_windows(part) {
            let (name, part) = fault(part);
            return Err(NameFault::Device { name, part });
        }
    }
    Ok(())
}

/// Bytes the entry `name` (with its folder mark) takes in an encoded
/// `FileOffer`: its length, the name and the size.
pub fn wire_len(name: &str) -> usize {
    4 + name.len() + 8
}

/// How the system files land on tells the names in a folder apart, and
/// how long a part of one may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rules {
    /// Names that differ only in case or in how they are composed (NFC
    /// aside: Hangul jamo or syllables, `e` and an accent or `é`) are the
    /// same (Windows, macOS); else names are compared byte by byte.
    pub folds: bool,
    /// A part may be [`PART_MAX`] UTF-16 units long (Windows, macOS); else
    /// [`PART_MAX`] bytes (Linux).
    pub utf16: bool,
    /// The characters [`WINDOWS_REFUSES`] are swapped for `_` (Windows).
    pub swaps: bool,
}

/// Characters Windows takes in no name, besides those [`check_name`]
/// refuses everywhere. Linux and macOS take them, so an offer carries
/// them and a Windows receiver changes them.
const WINDOWS_REFUSES: [char; 6] = ['"', '*', '<', '>', '?', '|'];

impl Rules {
    pub const WINDOWS_MACOS: Rules = Rules {
        folds: true,
        utf16: true,
        swaps: false,
    };
    pub const WINDOWS: Rules = Rules {
        swaps: true,
        ..Rules::WINDOWS_MACOS
    };
    pub const LINUX: Rules = Rules {
        folds: false,
        utf16: false,
        swaps: false,
    };
    /// What an offer may carry: any part Windows or macOS takes, names in a
    /// folder told apart byte by byte.
    const WIRE: Rules = Rules {
        folds: false,
        utf16: true,
        swaps: false,
    };
    /// The rules of this system.
    pub const HERE: Rules = if cfg!(windows) {
        Rules::WINDOWS
    } else if cfg!(target_os = "macos") {
        Rules::WINDOWS_MACOS
    } else {
        Rules::LINUX
    };

    /// `part` with the characters this system takes in no name swapped for
    /// `_`.
    fn swapped(self, part: &str) -> std::borrow::Cow<'_, str> {
        if self.swaps && part.contains(WINDOWS_REFUSES) {
            part.replace(WINDOWS_REFUSES, "_").into()
        } else {
            part.into()
        }
    }

    /// How much of [`PART_MAX`] `text` takes.
    fn size(self, text: &str) -> usize {
        if self.utf16 {
            text.encode_utf16().count()
        } else {
            text.len()
        }
    }

    /// What two names in a folder are the same by.
    fn key(self, part: &str) -> String {
        if self.folds {
            folded(part)
        } else {
            part.to_owned()
        }
    }
}

/// `text` in NFC: Hangul jamo composed into syllables, a letter and a
/// combining accent into one character where Unicode has one. macOS keeps
/// many names decomposed.
pub fn composed(text: &str) -> String {
    text.nfc().collect()
}

/// Whether `c` is ASCII, or a Hangul syllable, kana or Han character, which
/// have no case and stay as they are in NFC next to each other: [`folded`]
/// need not look them up, which takes most of its time.
fn folds_as_ascii(c: char) -> bool {
    matches!(
        c,
        '\0'..='\u{7f}'
            | '\u{3041}'..='\u{3096}'
            | '\u{30a1}'..='\u{30fc}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{ac00}'..='\u{d7a3}'
    )
}

/// `part` without the dots and spaces Windows drops at its end, in NFC
/// (as [`composed`]), and each letter folded
/// (upper case, then lower case: `ß`, `ς` and `ſ` fold as Windows and macOS
/// compare them, or more).
fn folded(part: &str) -> String {
    let part = part.trim_end_matches(['.', ' ']);
    if part.chars().all(folds_as_ascii) {
        return part.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(part.len());
    for c in part.nfc() {
        for u in c.to_uppercase() {
            out.extend(u.to_lowercase());
        }
    }
    out
}

/// `part` with ` (n)` before its extension when `n` is past 1, its stem cut
/// short where it must be to fit `rules`. A stem cut short does not end in a
/// dot or space, and an empty one is `_`.
fn numbered(part: &str, n: usize, rules: Rules) -> String {
    // No longer in UTF-16 units than in bytes.
    if n <= 1 && (1..=PART_MAX).contains(&part.len()) {
        return part.to_owned();
    }
    let tag = if n > 1 {
        format!(" ({n})")
    } else {
        String::new()
    };
    let (stem, ext) = match part.rfind('.') {
        Some(i) if i > 0 && part.len() - i <= 16 => part.split_at(i),
        _ => (part, ""),
    };
    let room = PART_MAX.saturating_sub(rules.size(&tag) + rules.size(ext));
    let mut over = rules.size(stem).saturating_sub(room);
    let mut stem = stem;
    while over > 0
        && let Some((i, c)) = stem.char_indices().next_back()
    {
        let cut = stem[..i].trim_end_matches(['.', ' ']);
        let took = if rules.utf16 {
            c.len_utf16()
        } else {
            c.len_utf8()
        };
        over = over.saturating_sub(took + i - cut.len());
        stem = cut;
    }
    let stem = if stem.is_empty() { "_" } else { stem };
    format!("{stem}{tag}{ext}")
}

/// The names given in one folder, told apart by [`Rules`].
pub struct Names {
    rules: Rules,
    taken: HashSet<String>,
    /// The number the next ` (n)` tries, once one was needed: by the name
    /// with the first number of as many digits. Names cut short to the same
    /// one there go on from each other's, else each would try all of them.
    next: HashMap<String, usize>,
}

impl Names {
    pub fn new(rules: Rules) -> Names {
        Names {
            rules,
            taken: HashSet::new(),
            next: HashMap::new(),
        }
    }

    /// A name for `part`, a part [`check_name`] takes, that no other in the
    /// folder has: `part` itself when it fits and is free, else `part` cut
    /// short or with ` (2)`, ` (3)`, ... before its extension. Characters
    /// the system takes in no name are `_` in it first (see [`Rules::swaps`]).
    pub fn unique(&mut self, part: &str) -> String {
        let swapped = self.rules.swapped(part);
        let part = swapped.as_ref();
        let rules = self.rules;
        let taken = &mut self.taken;
        let mut free = |name: &str| check_name(name).is_ok() && taken.insert(rules.key(name));
        let name = numbered(part, 1, rules);
        if free(&name) {
            return name;
        }
        let (mut first, mut end) = (2, 10);
        loop {
            let alike = rules.key(&numbered(part, first, rules));
            let n = self.next.entry(alike).or_insert(first);
            while *n < end {
                let name = numbered(part, *n, rules);
                *n += 1;
                if free(&name) {
                    return name;
                }
            }
            (first, end) = (end, end * 10);
        }
    }
}

/// The names top-level items `names` (those of a `DragFiles`) are received
/// at here: as [`from_wire`] names them on this system.
pub fn local_top_names(names: &[String]) -> Result<Vec<String>, NameFault> {
    let mut here = Names::new(Rules::HERE);
    here.taken.reserve(names.len());
    names
        .iter()
        .map(|n| {
            check_name(n)?;
            Ok(here.unique(n))
        })
        .collect()
}

/// The entries of a received offer, checked, named for a system of
/// `rules`, and how many of them were renamed for it. Checked: names (see
/// [`check_name`]), no repeats, at most [`MAX_ENTRIES`], sizes that add up
/// within a `u64`, no folder deeper than [`DEPTH_MAX`], and every entry
/// inside a folder listed before it. A name
/// the system cannot take (too long, or the same as another in its folder
/// there) is cut short or gets a number (see [`Names::unique`]); what is in
/// a renamed folder goes with it. How large a copy may be is up to the room
/// where it lands (see `super::space`).
pub fn from_wire(files: &[(String, u64)], rules: Rules) -> Result<(Vec<Entry>, usize), Fault> {
    if files.len() > MAX_ENTRIES {
        return Err(Fault::TooManyEntries(files.len()));
    }
    let mut out = Vec::with_capacity(files.len());
    let mut seen = HashSet::new();
    // Each folder by its name in the offer: its name here, and the names
    // given in it.
    let mut dirs: HashMap<&str, (String, Names)> = HashMap::new();
    let mut top = Names::new(rules);
    let mut renamed = 0;
    let mut total: u64 = 0;
    for (raw, size) in files {
        let (name, dir) = match raw.strip_suffix('/') {
            Some(n) => (n, true),
            None => (raw.as_str(), false),
        };
        check_name(name).map_err(Fault::Name)?;
        if dir && *size != 0 {
            return Err(Fault::FolderWithSize {
                name: name.to_owned(),
                size: *size,
            });
        }
        if dir && name.split('/').count() > DEPTH_MAX {
            return Err(Fault::TooDeep(said(name).into()));
        }
        if !seen.insert(name) {
            return Err(Fault::Twice(name.to_owned()));
        }
        let local = match name.rsplit_once('/') {
            Some((parent, part)) => {
                let Some((at, names)) = dirs.get_mut(parent) else {
                    return Err(Fault::BeforeFolder(name.to_owned()));
                };
                let given = names.unique(part);
                if given != part {
                    renamed += 1;
                }
                format!("{at}/{given}")
            }
            None => {
                let given = top.unique(name);
                if given != name {
                    renamed += 1;
                }
                given
            }
        };
        if dir {
            dirs.insert(name, (local.clone(), Names::new(rules)));
        }
        total = total.checked_add(*size).ok_or(Fault::SizeOverflow)?;
        out.push(Entry {
            name: local,
            size: *size,
            dir,
            src: None,
            meta: FileMeta::default(),
        });
    }
    Ok((out, renamed))
}

/// The top-level names of `entries`, each once, in order.
pub fn top_level(entries: &[Entry]) -> Vec<&str> {
    let mut seen = HashSet::new();
    let mut out: Vec<&str> = Vec::new();
    for e in entries {
        let first = e.name.split('/').next().unwrap_or(&e.name);
        if seen.insert(first) {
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

/// `raw`, a part of a local name, as an offer can carry it: as it is when
/// [`check_name`] takes it; else with `_` for each character that it
/// refuses, then with `_` in front when that is not enough (`aux.c`,
/// `...`), cut short where it must be. `None` when nothing makes it do.
fn for_wire(raw: &str) -> Option<String> {
    if !raw.contains('/') && check_name(raw).is_ok() {
        return Some(raw.to_owned());
    }
    let swapped: String = raw
        .chars()
        .map(|c| {
            if c == '/' || check_name(&format!("x{c}x")).is_err() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let fitted = numbered(&swapped, 1, Rules::WIRE);
    if check_name(&fitted).is_ok() {
        return Some(fitted);
    }
    Some(numbered(&format!("_{fitted}"), 1, Rules::WIRE)).filter(|n| check_name(n).is_ok())
}

/// The names `raw` (local names of items in one folder, `None` for one
/// with no name) go by in an offer, given in `names`; `None` for one left
/// out, with no name or none an offer can carry. Each is made fit for an
/// offer (see [`for_wire`]) and numbered when an earlier one has the same
/// name. Those that need no change are named first: a name made fit does
/// not take the name of an item that has it.
fn give_names(raw: &[Option<String>], names: &mut Names) -> Vec<Option<String>> {
    let fit: Vec<Option<String>> = raw
        .iter()
        .map(|n| n.as_deref().and_then(for_wire))
        .collect();
    names.taken.reserve(raw.len());
    let mut out = vec![None; raw.len()];
    for changed in [false, true] {
        for (i, (r, f)) in raw.iter().zip(&fit).enumerate() {
            if let Some(f) = f
                && (r.as_ref() != Some(f)) == changed
            {
                out[i] = Some(names.unique(f));
            }
        }
    }
    out
}

/// The top-level names `paths` go by in a copy, in order; `None` for an
/// item left out (see [`give_names`]). Told apart as Windows and macOS
/// compare names, so that a receiver need not rename one: then
/// [`local_top_names`] gives the names the copy has.
fn top_names(paths: &[PathBuf]) -> Vec<Option<String>> {
    let raw: Vec<Option<String>> = paths.iter().map(|p| file_name(p)).collect();
    give_names(&raw, &mut Names::new(Rules::WINDOWS_MACOS))
}

/// The top-level names a copy of `paths` has, in order, as [`list`] names
/// them.
pub fn names_of(paths: &[PathBuf]) -> Vec<String> {
    top_names(paths).into_iter().flatten().collect()
}

/// What [`list`] made of the copied paths.
#[derive(Debug, Default)]
pub struct Listed {
    pub entries: Vec<Entry>,
    /// Items whose name in the copy is not their name here.
    pub renamed: usize,
    /// Items left out for a name no copy can carry (with what is in them).
    pub left_out: usize,
}

/// Lists `paths` (files and folders, folders with everything in them) as
/// offer entries, folders before their contents and siblings by name.
/// Linked files are followed, linked folders inside a folder skipped, and so
/// is anything not a file or folder. A name an offer cannot carry as it is
/// (`a:b`, `aux.c`, one not UTF-8, one the same as an earlier one's, see
/// [`top_names`]) is changed, and an item whose name in the offer would be
/// past [`NAME_MAX`] bytes is left out; [`Listed`] says how many. What goes
/// while its folder is listed is left out too; what cannot be read fails the
/// whole copy, naming it. Fails past
/// [`MAX_ENTRIES`] (with a [`TooMany`] inside the error) or [`OFFER_MAX`]
/// (with a [`TooLarge`]).
pub fn list(paths: &[PathBuf]) -> io::Result<Listed> {
    list_until(paths, &AtomicBool::new(false))
}

/// [`list`], given up on once `stop` is set (with a [`Stopped`] inside the
/// error): a large folder takes long to list.
pub fn list_until(paths: &[PathBuf], stop: &AtomicBool) -> io::Result<Listed> {
    let mut l = Lister {
        stop: Some(stop),
        ..Lister::default()
    };
    for (p, name) in paths.iter().zip(top_names(paths)) {
        l.go_on()?;
        let Some(name) = name else {
            if file_name(p).is_some() {
                l.left_out(p, "has a name no copy can carry");
            } else {
                l.skipped(p, "has no name");
            }
            continue;
        };
        let meta = fs::metadata(p).map_err(|e| at(p, e))?;
        if meta.is_dir() {
            l.named(p, &name);
            l.dir(p, name, 0, meta::of(&meta))?;
        } else if meta.is_file() {
            l.named(p, &name);
            l.file(p, name, meta.len(), meta::of(&meta))?;
        } else {
            l.skipped(p, "is not a file or folder");
        }
    }
    Ok(Listed {
        entries: l.out,
        renamed: l.renamed,
        left_out: l.left_out,
    })
}

/// The entries of [`list`].
pub fn expand(paths: &[PathBuf]) -> io::Result<Vec<Entry>> {
    list(paths).map(|l| l.entries)
}

#[derive(Default)]
struct Lister<'a> {
    stop: Option<&'a AtomicBool>,
    out: Vec<Entry>,
    total: u64,
    /// Bytes the entries take in the offer.
    offer: usize,
    renamed: usize,
    left_out: usize,
}

fn invalid(fault: Fault) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, fault)
}

/// `e`, what the system said of `p`, saying of what.
fn at(p: &Path, e: io::Error) -> io::Error {
    let said = Fault::Listing(format!("{}: {e}", p.display()));
    io::Error::new(e.kind(), said)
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

/// The error inside what [`list_until`] returns once told to stop.
#[derive(Debug)]
pub struct Stopped;

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "listing stopped")
    }
}

impl std::error::Error for Stopped {}

/// Whether `e`, from [`list_until`], is for being told to stop.
pub fn is_stopped(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<Stopped>())
}

/// The error inside what [`expand`] returns past [`OFFER_MAX`].
#[derive(Debug)]
pub struct TooLarge;

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "names past {OFFER_MAX} bytes in all")
    }
}

impl std::error::Error for TooLarge {}

/// Whether `e`, from [`expand`], is for names too long in all.
pub fn is_too_large(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<TooLarge>())
}

/// Why an item is not listed that was there as its folder was read: not
/// worth a word to the user, who sees no such item either.
const GONE: &str = "went while its folder was listed";

/// Whether `e` says that there is no such item any more.
fn gone(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

/// What `ask` says of an item of a folder just read. Windows refuses one that
/// another program is deleting as it does one that may not be read, until it
/// is gone: refused, it is asked for a moment longer.
fn settled<T>(ask: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let mut wait = std::time::Duration::from_millis(1);
    loop {
        match ask() {
            Err(e)
                if cfg!(windows)
                    && e.kind() == io::ErrorKind::PermissionDenied
                    && wait.as_millis() <= 32 =>
            {
                std::thread::sleep(wait);
                wait *= 2;
            }
            r => return r,
        }
    }
}

impl Lister<'_> {
    /// Fails once told to stop.
    fn go_on(&self) -> io::Result<()> {
        if self.stop.is_some_and(|s| s.load(Ordering::Acquire)) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, Stopped));
        }
        Ok(())
    }

    fn skipped(&self, p: &Path, why: &str) {
        proto::logln!("clip: files: {} {why}; left out", p.display());
    }

    fn left_out(&mut self, p: &Path, why: &str) {
        self.left_out += 1;
        self.skipped(p, why);
    }

    /// Counts `p` as renamed when `given` is not its name.
    fn named(&mut self, p: &Path, given: &str) {
        if p.file_name().and_then(|n| n.to_str()) != Some(given) {
            self.renamed += 1;
            proto::logln!("clip: files: {} goes as {given:?}", p.display());
        }
    }

    fn push(&mut self, e: Entry) -> io::Result<()> {
        check_name(&e.name).map_err(|n| invalid(Fault::Name(n)))?;
        if self.out.len() >= MAX_ENTRIES {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, TooMany));
        }
        self.offer += wire_len(&e.name) + usize::from(e.dir);
        if self.offer > OFFER_MAX {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, TooLarge));
        }
        self.total = self
            .total
            .checked_add(e.size)
            .ok_or_else(|| invalid(Fault::SizeOverflow))?;
        self.out.push(e);
        Ok(())
    }

    fn file(&mut self, p: &Path, name: String, size: u64, meta: FileMeta) -> io::Result<()> {
        self.push(Entry {
            name,
            size,
            dir: false,
            src: Some(p.to_path_buf()),
            meta,
        })
    }

    /// The names and paths of what `inside`, the reading of the folder `p`,
    /// has. None when that is a folder in another and is gone: macOS says so
    /// only as its items are read, where it went after it was opened.
    fn children(
        &self,
        p: &Path,
        depth: usize,
        inside: io::Result<impl Iterator<Item = io::Result<PathBuf>>>,
    ) -> io::Result<Option<Vec<(String, PathBuf)>>> {
        let went = |e: &io::Error| depth > 0 && gone(e);
        let inside = match inside {
            Err(e) if went(&e) => return Ok(None),
            r => r.map_err(|e| at(p, e))?,
        };
        let mut children = Vec::new();
        for child in inside {
            self.go_on()?;
            let child = match child {
                Err(e) if went(&e) => return Ok(None),
                r => r.map_err(|e| at(p, e))?,
            };
            match file_name(&child) {
                Some(n) => children.push((n, child)),
                None => self.skipped(&child, "has no name"),
            }
        }
        Ok(Some(children))
    }

    fn dir(&mut self, p: &Path, name: String, depth: usize, meta: FileMeta) -> io::Result<()> {
        if depth >= DEPTH_MAX {
            return Err(invalid(Fault::TooDeep(p.to_path_buf())));
        }
        let inside = settled(|| fs::read_dir(p)).map(|i| i.map(|e| e.map(|e| e.path())));
        let Some(mut children) = self.children(p, depth, inside)? else {
            self.skipped(p, GONE);
            return Ok(());
        };
        self.push(Entry {
            name: name.clone(),
            size: 0,
            dir: true,
            src: Some(p.to_path_buf()),
            meta,
        })?;
        children.sort();
        let raw: Vec<Option<String>> = children.iter().map(|(n, _)| Some(n.clone())).collect();
        let given = give_names(&raw, &mut Names::new(Rules::WIRE));
        for ((_, child), part) in children.into_iter().zip(given) {
            self.go_on()?;
            let Some(part) = part else {
                self.left_out(&child, "has a name no copy can carry");
                continue;
            };
            let full = format!("{name}/{part}");
            if full.len() > NAME_MAX {
                self.left_out(
                    &child,
                    &format!("would be past {NAME_MAX} bytes in the copy"),
                );
                continue;
            }
            let meta = match settled(|| fs::symlink_metadata(&child)) {
                Err(e) if gone(&e) => {
                    self.skipped(&child, GONE);
                    continue;
                }
                r => r.map_err(|e| at(&child, e))?,
            };
            if meta.file_type().is_symlink() {
                match fs::metadata(&child) {
                    Ok(m) if m.is_file() => {
                        self.named(&child, &part);
                        self.file(&child, full, m.len(), meta::of(&m))?
                    }
                    Ok(_) => self.skipped(&child, "is a link to a folder"),
                    Err(_) => self.skipped(&child, "is a broken link"),
                }
            } else if meta.is_dir() {
                self.named(&child, &part);
                self.dir(&child, full, depth + 1, meta::of(&meta))?;
            } else if meta.is_file() {
                self.named(&child, &part);
                self.file(&child, full, meta.len(), meta::of(&meta))?;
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

/// The URIs of a `text/uri-list`, comment and blank lines left out, as is a
/// NUL byte ending it, which PCManFM (libfm) sends.
fn uris(data: &[u8]) -> Option<Vec<&str>> {
    let data = data.strip_suffix(b"\0").unwrap_or(data);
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
    fn characters_folded_as_ascii_have_no_other_case_and_stay_in_nfc() {
        use unicode_normalization::{IsNormalized, is_nfc_quick};
        let mut n = 0;
        for c in ('\0'..=char::MAX).filter(|&c| folds_as_ascii(c)) {
            assert_eq!(is_nfc_quick([c].into_iter()), IsNormalized::Yes, "{c:?}");
            let slow: String = c.to_uppercase().flat_map(char::to_lowercase).collect();
            assert_eq!(slow, c.to_ascii_lowercase().to_string(), "{c:?}");
            n += 1;
        }
        assert!(n > 32_000, "{n}");
        // Jamo after a syllable compose with it.
        assert_eq!(folded("\u{ac00}\u{11a8}A"), "\u{ac01}a");
    }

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
        // Parts count in UTF-16 units: 255 Hangul syllables are 765 bytes.
        assert!(check_name(&"\u{d55c}".repeat(255)).is_ok());
        assert!(check_name(&"\u{d55c}".repeat(256)).is_err());
        assert!(check_name(&"\u{1f600}".repeat(128)).is_err());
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
        let e = check_name(&bad).unwrap_err().to_string();
        assert!(e.chars().count() < 2 * SHOWN_MAX, "{e}");
        assert!(e.ends_with("character \\u{202e} not allowed"), "{e}");
        assert!(!e.contains('\u{202e}'), "{e}");
        let e = from_wire(&[(format!("{}/x", "d".repeat(200)), 1)], Rules::HERE)
            .unwrap_err()
            .to_string();
        assert!(e.chars().count() < 2 * SHOWN_MAX, "{e}");
    }

    #[test]
    fn an_offer_is_checked_as_a_whole() {
        let w = |v: &[(&str, u64)]| -> Vec<(String, u64)> {
            v.iter().map(|(n, s)| (n.to_string(), *s)).collect()
        };
        let (got, renamed) = from_wire(
            &w(&[("a.txt", 3), ("d/", 0), ("d/e/", 0), ("d/e/f", 9)]),
            Rules::HERE,
        )
        .unwrap();
        assert_eq!(renamed, 0);
        assert_eq!(got.len(), 4);
        assert!(got[1].dir && got[2].dir && !got[3].dir);
        assert_eq!(got[3].name, "d/e/f");
        assert_eq!(top_level(&got), vec!["a.txt", "d"]);
        assert_eq!(total_size(&got), 12);

        for bad in [
            w(&[("../a", 1)]),
            w(&[("a", 1), ("a", 1)]),
            w(&[("d/", 0), ("d/", 0)]),
            w(&[("d/x", 1)]),
            w(&[("d/", 5)]),
            w(&[("a", u64::MAX), ("b", 1)]),
            w(&[("a", u64::MAX), ("b", u64::MAX)]),
        ] {
            assert!(from_wire(&bad, Rules::HERE).is_err(), "{bad:?}");
        }
        // No fixed limit on the size: past 4 GiB in one file and in all.
        let (big, _) = from_wire(
            &w(&[("a", 5 << 30), ("b", u64::MAX - (5 << 30))]),
            Rules::HERE,
        )
        .unwrap();
        assert_eq!(total_size(&big), u64::MAX);
        let many: Vec<(String, u64)> = (0..=MAX_ENTRIES).map(|i| (format!("f{i}"), 0)).collect();
        assert!(from_wire(&many, Rules::HERE).is_err());
    }

    #[test]
    fn an_offer_goes_as_deep_as_a_listing_and_no_deeper() {
        // Folders `depth` deep, one in the other, and a file in the last.
        let offer = |depth: usize| -> Vec<(String, u64)> {
            let mut files: Vec<(String, u64)> = (1..=depth)
                .map(|n| (vec!["d"; n].join("/") + "/", 0))
                .collect();
            files.push((vec!["d"; depth].join("/") + "/f", 1));
            files
        };
        let (got, _) = from_wire(&offer(DEPTH_MAX), Rules::HERE).unwrap();
        assert_eq!(got.len(), DEPTH_MAX + 1);
        assert!(matches!(
            from_wire(&offer(DEPTH_MAX + 1), Rules::HERE),
            Err(Fault::TooDeep(_))
        ));

        // The deepest that lists is taken; one more does not list.
        let t = super::super::tests::TempDir::new("depth");
        let top = t.path().join("d");
        fs::create_dir_all(t.path().join(vec!["d"; DEPTH_MAX].join("/"))).unwrap();
        let listed = expand(std::slice::from_ref(&top)).unwrap();
        let wire: Vec<(String, u64)> = listed.iter().map(Entry::wire).collect();
        assert_eq!(wire.len(), DEPTH_MAX);
        assert_eq!(from_wire(&wire, Rules::HERE).unwrap().0.len(), DEPTH_MAX);
        fs::create_dir_all(t.path().join(vec!["d"; DEPTH_MAX + 1].join("/"))).unwrap();
        assert!(expand(&[top]).is_err());
    }

    #[test]
    fn entries_go_back_to_wire_names() {
        let d = Entry {
            name: "d".into(),
            size: 0,
            dir: true,
            src: None,
            meta: Default::default(),
        };
        assert_eq!(d.wire(), ("d/".to_owned(), 0));
        let f = Entry {
            name: "d/f".into(),
            size: 7,
            dir: false,
            src: None,
            meta: Default::default(),
        };
        assert_eq!(
            from_wire(&[d.wire(), f.wire()], Rules::HERE).unwrap(),
            (vec![d, f], 0)
        );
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

        // PCManFM (libfm) ends both lists with a NUL byte.
        assert_eq!(
            parse_uri_list(b"file:///tmp/a%20b\r\nfile:///tmp/d\0").unwrap(),
            paths
        );
        assert_eq!(
            parse_gnome_copied_files(b"copy\nfile:///tmp/a%20b\nfile:///tmp/d\0").unwrap(),
            paths
        );
        assert_eq!(parse_uri_list(b"file:///tmp/a\0b"), None);
    }

    #[cfg(unix)]
    #[test]
    fn what_cannot_be_read_fails_the_copy_and_is_named() {
        use std::os::unix::fs::PermissionsExt;
        let t = super::super::tests::TempDir::new("list-locked");
        let locked = t.path().join("d/locked");
        fs::create_dir_all(locked.join("in")).unwrap();
        // The folder itself, then what is in it.
        for mode in [0, 0o400] {
            fs::set_permissions(&locked, fs::Permissions::from_mode(mode)).unwrap();
            let all = fs::read_dir(locked.join("in")).is_ok();
            let e = list(&[t.path().join("d")]);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
            if all {
                eprintln!("run as root, which reads anything: not tested");
                return;
            }
            let e = e.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
            assert!(e.to_string().contains(locked.to_str().unwrap()), "{e}");
        }
        let none = t.path().join("none");
        let e = list(std::slice::from_ref(&none)).unwrap_err();
        assert!(e.to_string().contains(none.to_str().unwrap()), "{e}");
    }

    #[test]
    fn what_goes_while_its_folder_is_listed_is_left_out() {
        let t = super::super::tests::TempDir::new("list-gone");
        let root = t.path().join("d");
        fs::create_dir_all(&root).unwrap();
        for i in 0..200 {
            fs::write(root.join(format!("stays{i}")), b"x").unwrap();
        }
        // As a program building or saving there does.
        let done = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                while !done.load(Ordering::Acquire) {
                    for i in 0..20 {
                        let _ = fs::write(root.join(format!("tmp{i}")), b"x");
                        let _ = fs::create_dir(root.join(format!("dir{i}")));
                    }
                    for i in 0..20 {
                        let _ = fs::remove_file(root.join(format!("tmp{i}")));
                        let _ = fs::remove_dir(root.join(format!("dir{i}")));
                    }
                }
            });
            let lists: Vec<_> = (0..300)
                .map(|_| list(std::slice::from_ref(&root)))
                .collect();
            done.store(true, Ordering::Release);
            for l in lists {
                let l = l.unwrap();
                let stays = l.entries.iter().filter(|e| e.name.contains("stays"));
                assert_eq!(stays.count(), 200);
                assert_eq!((l.left_out, l.renamed), (0, 0));
            }
        });
    }

    #[test]
    fn a_folder_that_goes_while_its_items_are_read_is_left_out() {
        let l = Lister::default();
        let p = Path::new("/d/sub");
        let read = |depth, kind: io::ErrorKind| {
            let inside = [Ok(p.join("a")), Err(kind.into())];
            l.children(p, depth, Ok(inside.into_iter()))
        };
        assert!(read(1, io::ErrorKind::NotFound).unwrap().is_none());
        // The one that was copied, and what may not be read, are told of.
        assert!(gone(&read(0, io::ErrorKind::NotFound).unwrap_err()));
        let e = read(1, io::ErrorKind::PermissionDenied).unwrap_err();
        assert!(e.to_string().contains("/d/sub"), "{e}");
    }

    #[test]
    fn listing_stops_when_told_to() {
        let t = super::super::tests::TempDir::new("list-stop");
        let root = t.path();
        fs::create_dir_all(root.join("d/sub")).unwrap();
        for i in 0..10 {
            fs::write(root.join(format!("d/sub/{i}.txt")), b"x").unwrap();
        }
        let go = AtomicBool::new(false);
        let got = list_until(&[root.join("d")], &go).unwrap();
        assert_eq!(got.entries.len(), 12);

        let stop = AtomicBool::new(true);
        let e = list_until(&[root.join("d")], &stop).unwrap_err();
        assert!(is_stopped(&e), "{e}");
        assert!(!is_too_many(&e) && !is_too_large(&e));
        // Inside a folder, not only between the paths given.
        let mut l = Lister {
            stop: Some(&stop),
            ..Lister::default()
        };
        let e = l
            .dir(&root.join("d"), "d".into(), 0, FileMeta::default())
            .unwrap_err();
        assert!(is_stopped(&e), "{e}");
        assert!(l.out.is_empty(), "nothing that is in it");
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
        want.push(("top (2).bin".to_owned(), 1, false));
        assert_eq!(names, want);
        assert_eq!(got[2].src.as_deref(), Some(root.join("d/b.txt").as_path()));
        let wire: Vec<(String, u64)> = got.iter().map(Entry::wire).collect();
        assert_eq!(from_wire(&wire, Rules::HERE).unwrap().1, 0);

        assert!(expand(&[root.join("missing")]).is_err());
        #[cfg(unix)]
        {
            fs::write(root.join("bad\\name"), b"").unwrap();
            let got = list(&[root.join("bad\\name")]).unwrap();
            assert_eq!(got.entries[0].name, "bad_name");
            assert_eq!((got.renamed, got.left_out), (1, 0));
        }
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
                    meta: Default::default(),
                };
                MAX_ENTRIES
            ],
            ..Lister::default()
        };
        let e = l
            .file(Path::new("/y"), "y".into(), 1, FileMeta::default())
            .unwrap_err();
        assert!(is_too_many(&e), "{e}");
        assert_eq!(e.to_string(), format!("more than {MAX_ENTRIES} entries"));
        let other = l
            .file(Path::new("/z"), "../z".into(), 1, FileMeta::default())
            .unwrap_err();
        assert!(!is_too_many(&other));
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.name.as_str()).collect()
    }

    /// Thousands of names that are the same once cut short, each of which
    /// tried the numbers of all before it: minutes for a list of 1.5 MB.
    #[test]
    fn many_names_cut_short_to_the_same_one_are_told_apart_in_time() {
        let begun = std::time::Instant::now();
        let head = "\u{d55c}".repeat(245);
        let files: Vec<_> = (0..4000).map(|i| (format!("{head}{i:05}"), 0)).collect();
        let (got, renamed) = from_wire(&files, Rules::LINUX).unwrap();
        assert_eq!(renamed, files.len());
        let apart: HashSet<&str> = got.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(apart.len(), files.len());
        assert!(apart.iter().all(|n| n.len() <= PART_MAX));

        // The same when each first name is another, and only those with a
        // number after it are the same.
        let head = "n".repeat(PART_MAX - 1);
        let mut names = Names::new(Rules::LINUX);
        let mut apart = HashSet::new();
        for c in (0..4000).filter_map(|i| char::from_u32(0x4e00 + i)) {
            for tail in ["", "a", "b"] {
                assert!(apart.insert(names.unique(&format!("{head}{c}{tail}"))));
            }
        }
        for c in 'a'..='z' {
            for _ in 0..200 {
                let given = names.unique(&format!("{}{c}", &head[1..]));
                assert!(apart.insert(given));
            }
        }
        let took = begun.elapsed();
        assert!(took < std::time::Duration::from_secs(60), "{took:?}");
    }

    #[test]
    fn a_name_cut_short_is_the_longest_that_fits() {
        for rules in [Rules::LINUX, Rules::WINDOWS_MACOS] {
            for c in ["n", "\u{d55c}", "\u{1f600}"] {
                for ext in ["", ".txt"] {
                    for n in [1, 2, 10, 12345] {
                        let part = format!("{}{ext}", c.repeat(PART_MAX));
                        let cut = numbered(&part, n, rules);
                        assert!(cut.ends_with(ext) && rules.size(&cut) <= PART_MAX, "{cut}");
                        assert!(rules.size(&cut) + rules.size(c) > PART_MAX, "{cut}");
                    }
                }
            }
            assert_eq!(numbered("a.txt", 1, rules), "a.txt");
            assert_eq!(numbered("a.txt", 2, rules), "a (2).txt");
            // No space is left at the end of a stem that was cut.
            let spaces = format!("a{}b", " ".repeat(PART_MAX));
            assert_eq!(numbered(&spaces, 2, rules), "a (2)");
        }
    }

    #[test]
    fn names_are_made_to_fit_the_system_they_land_on() {
        let long = format!("{}.txt", "\u{d55c}".repeat(100));
        let nfd = "\u{1112}\u{1161}\u{11ab}";
        let files: Vec<(String, u64)> = [
            "d/".to_owned(),
            "d/a.txt".to_owned(),
            "d/A.TXT".to_owned(),
            "d/A (2).TXT".to_owned(),
            "d/\u{d55c}".to_owned(),
            format!("d/{nfd}"),
            "d/\u{3c3}".to_owned(),
            "d/\u{3a3}".to_owned(),
            "d/\u{3c2}".to_owned(),
            "d/\u{e9}".to_owned(),
            "d/e\u{301}".to_owned(),
            long.clone(),
            "x/".to_owned(),
            "X/".to_owned(),
            "X/f".to_owned(),
            "x/f".to_owned(),
        ]
        .into_iter()
        .map(|n| (n, 1u64))
        .map(|(n, s)| if n.ends_with('/') { (n, 0) } else { (n, s) })
        .collect();

        // Linux: byte by byte, 255 bytes a part.
        let (got, renamed) = from_wire(&files, Rules::LINUX).unwrap();
        let cut = format!("{}.txt", "\u{d55c}".repeat(83));
        assert_eq!(cut.len(), 253);
        let mut want: Vec<String> = files
            .iter()
            .map(|(n, _)| n.trim_end_matches('/').to_owned())
            .collect();
        want[11] = cut.clone();
        assert_eq!(names(&got), want);
        assert_eq!(renamed, 1);

        // Windows and macOS: case and composition (NFC) aside, 255 UTF-16
        // units a part; what is in a renamed folder goes with it.
        let (got, renamed) = from_wire(&files, Rules::WINDOWS_MACOS).unwrap();
        assert_eq!(
            names(&got),
            [
                "d",
                "d/a.txt",
                "d/A (2).TXT",
                "d/A (2) (2).TXT",
                "d/\u{d55c}",
                &format!("d/{nfd} (2)"),
                "d/\u{3c3}",
                "d/\u{3a3} (2)",
                "d/\u{3c2} (3)",
                "d/\u{e9}",
                "d/e\u{301} (2)",
                &long,
                "x",
                "X (2)",
                "X (2)/f",
                "x/f",
            ]
        );
        assert_eq!(renamed, 7);
        // Each name is one the receiving side takes, and no two collide.
        let keys: HashSet<String> = got.iter().map(|e| folded(&e.name)).collect();
        assert_eq!(keys.len(), got.len());
        for e in &got {
            assert_eq!(check_name(&e.name), Ok(()), "{}", e.name);
        }

        // Windows takes none of `"*<>?|`: they are `_` there, and the name
        // made does not take one an item already has.
        let marked: Vec<(String, u64)> = [
            ("what?.txt", 1),
            ("what_.txt", 1),
            ("a<b>|c*\"d", 1),
            ("d/", 0),
            ("d/x?y", 1),
        ]
        .iter()
        .map(|&(n, s)| (n.to_owned(), s))
        .collect();
        let (got, renamed) = from_wire(&marked, Rules::WINDOWS).unwrap();
        assert_eq!(
            names(&got),
            ["what_.txt", "what_ (2).txt", "a_b__c__d", "d", "d/x_y"]
        );
        assert_eq!(renamed, 4);
        for rules in [Rules::LINUX, Rules::WINDOWS_MACOS] {
            let (got, renamed) = from_wire(&marked, rules).unwrap();
            assert_eq!(
                names(&got),
                ["what?.txt", "what_.txt", "a<b>|c*\"d", "d", "d/x?y"]
            );
            assert_eq!(renamed, 0, "{rules:?}");
        }
        assert_eq!(
            local_top_names(&["why?".to_owned(), "why_".to_owned()]).unwrap(),
            if cfg!(windows) {
                ["why_", "why_ (2)"]
            } else {
                ["why?", "why_"]
            }
        );

        // Windows drops dots and spaces at the end of a name.
        let dotted = [("f".to_owned(), 0), ("f.".to_owned(), 0)];
        let (got, _) = from_wire(&dotted, Rules::WINDOWS_MACOS).unwrap();
        assert_eq!(names(&got), ["f", "f (2)."]);
        let (got, _) = from_wire(&dotted, Rules::LINUX).unwrap();
        assert_eq!(names(&got), ["f", "f."]);

        // A stem cut short does not end in a space.
        let spaced = format!(
            "{}{}{}.txt",
            "\u{ac00}".repeat(80),
            " ".repeat(15),
            "b".repeat(10)
        );
        let (got, _) = from_wire(&[(spaced, 0)], Rules::LINUX).unwrap();
        assert_eq!(got[0].name, format!("{}.txt", "\u{ac00}".repeat(80)));
    }

    #[test]
    fn every_hangul_syllable_is_the_same_name_as_its_jamo() {
        // Unicode's arithmetic for Hangul (3.12, Conjoining Jamo Behavior).
        for s in 0xAC00u32..=0xD7A3 {
            let i = s - 0xAC00;
            let mut jamo = String::new();
            jamo.push(char::from_u32(0x1100 + i / (21 * 28)).unwrap());
            jamo.push(char::from_u32(0x1161 + i % (21 * 28) / 28).unwrap());
            if i % 28 != 0 {
                jamo.push(char::from_u32(0x11A7 + i % 28).unwrap());
            }
            let syllable = char::from_u32(s).unwrap().to_string();
            assert_eq!(folded(&jamo), syllable, "{s:x}");
            assert_eq!(folded(&syllable), syllable, "{s:x}");
        }
        // Jamo with nothing to join stay as they are.
        assert_eq!(folded("\u{1100}"), "\u{1100}");
        assert_eq!(folded("\u{11a8}x"), "\u{11a8}x");
    }

    #[test]
    fn top_level_names_are_kept_in_order_once() {
        let e = |n: &str| Entry {
            name: n.into(),
            size: 0,
            dir: false,
            src: None,
            meta: Default::default(),
        };
        let entries: Vec<Entry> = ["a", "d", "d/x", "b", "d/y", "a2"].map(e).into();
        assert_eq!(top_level(&entries), ["a", "d", "b", "a2"]);
    }

    // Linux keeps names that are not UTF-8 and names that differ in case
    // only.
    #[cfg(target_os = "linux")]
    #[test]
    fn names_an_offer_cannot_carry_are_changed_and_the_rest_sent() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let t = super::super::tests::TempDir::new("rename");
        let root = t.path();
        let d = root.join("d");
        fs::create_dir_all(&d).unwrap();
        for n in [
            &b"a:b"[..],
            b"a_b",
            b"c\\d",
            b"aux.c",
            b"CON",
            b"...",
            b"x\xff",
            b"x\xfe",
            b"fine.txt",
            b"Fine.TXT",
        ] {
            fs::write(d.join(OsStr::from_bytes(n)), b"").unwrap();
        }
        fs::create_dir_all(root.join("o")).unwrap();
        fs::write(root.join("o/D"), b"z").unwrap();
        fs::create_dir_all(root.join("p")).unwrap();
        fs::write(root.join("p/d"), b"zz").unwrap();
        let paths = vec![d.clone(), root.join("o/D"), root.join("p/d")];
        let got = list(&paths).unwrap();
        assert_eq!(
            names(&got.entries),
            [
                "d",
                "d/_...",
                "d/_CON",
                "d/Fine.TXT",
                "d/a_b (2)",
                "d/a_b",
                "d/_aux.c",
                "d/c_d",
                "d/fine.txt",
                "d/x\u{fffd}",
                "d/x\u{fffd} (2)",
                "D (2)",
                "d (3)",
            ]
        );
        assert_eq!(got.entries[4].src.as_deref(), Some(d.join("a:b").as_path()));
        assert_eq!(
            got.entries[9].src.as_deref(),
            Some(d.join(OsStr::from_bytes(b"x\xfe")).as_path())
        );
        assert_eq!((got.renamed, got.left_out), (9, 0));
        // The names a drag tells are those of the copy, and the receiver
        // keeps them.
        let top = names_of(&paths);
        assert_eq!(top, ["d", "D (2)", "d (3)"]);
        assert_eq!(local_top_names(&top).unwrap(), top);
        let wire: Vec<(String, u64)> = got.entries.iter().map(Entry::wire).collect();
        for rules in [Rules::LINUX, Rules::WINDOWS_MACOS] {
            let (back, renamed) = from_wire(&wire, rules).unwrap();
            assert_eq!(top_level(&back), top, "{rules:?}");
            assert_eq!(renamed, usize::from(rules.folds), "{rules:?}");
        }
    }

    #[test]
    fn an_offer_too_large_in_all_is_told_apart() {
        let mut l = Lister {
            offer: OFFER_MAX - wire_len("y"),
            ..Lister::default()
        };
        l.file(Path::new("/y"), "y".into(), 1, FileMeta::default())
            .unwrap();
        let e = l
            .file(Path::new("/z"), "z".into(), 1, FileMeta::default())
            .unwrap_err();
        assert!(is_too_large(&e) && !is_too_many(&e), "{e}");
    }
}
