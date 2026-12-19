//! One copy on the wire: the sender's `FileOffer`, `FileChunk`s and
//! `FileDone`, and the receiver putting them back together on disk.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use proto::{FILE_CHUNK_MAX, Msg};
use ring::digest::{Context, SHA256};

use super::list::{self, Entry};

/// Name of the folder a copy is received into.
pub fn dir_name(id: u64) -> String {
    format!("{id:016x}")
}

/// The mark beside the folder `dir` of a copy while it is not complete:
/// `<id>.part`. A folder that still has one and has not changed for
/// [`super::UNFINISHED_AFTER`] (it was stopped mid-copy) is removed at a
/// start (see `super::clean_stale`).
pub(crate) fn part_mark(dir: &Path) -> PathBuf {
    dir.with_extension("part")
}

/// Where entry `name` goes under `dir`.
fn target(dir: &Path, name: &str) -> PathBuf {
    let mut p = dir.to_path_buf();
    p.extend(name.split('/'));
    p
}

/// How a send ended without an error.
#[derive(Debug, PartialEq, Eq)]
pub enum SendEnd {
    Done,
    /// `cancelled` said stop; nothing more was sent.
    Cancelled,
}

#[derive(Debug)]
pub enum SendError {
    /// The channel failed; it cannot be used any more.
    Channel(String),
    /// A file could not be read, or changed size; the copy was called off
    /// with an empty `FileOffer`.
    Source(String),
}

/// Sends copy `id` of `entries` through `out`: the offer, every file's bytes
/// in `FILE_CHUNK_MAX` pieces, and `FileDone`. `cancelled` is asked before
/// each piece; `progress` gets the bytes sent so far after each.
pub fn send(
    id: u64,
    entries: &[Entry],
    out: &mut dyn FnMut(&Msg) -> Result<(), String>,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64),
) -> Result<SendEnd, SendError> {
    let files = entries.iter().map(Entry::wire).collect();
    out(&Msg::FileOffer {
        transfer_id: id,
        files,
    })
    .map_err(SendError::Channel)?;
    let mut hash = Context::new(&SHA256);
    let mut sent = 0u64;
    let mut buf = vec![0u8; FILE_CHUNK_MAX];
    for (index, e) in entries.iter().enumerate() {
        if e.dir {
            continue;
        }
        let r = send_file(
            id,
            index as u32,
            e,
            &mut buf,
            &mut hash,
            out,
            cancelled,
            &mut |n| {
                sent += n;
                progress(sent)
            },
        );
        match r {
            Ok(SendEnd::Done) => {}
            Ok(SendEnd::Cancelled) => return Ok(SendEnd::Cancelled),
            Err(SendError::Source(why)) => {
                out(&Msg::FileOffer {
                    transfer_id: id,
                    files: Vec::new(),
                })
                .map_err(SendError::Channel)?;
                return Err(SendError::Source(why));
            }
            Err(e) => return Err(e),
        }
    }
    let digest = hash.finish();
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(digest.as_ref());
    out(&Msg::FileDone {
        transfer_id: id,
        sha256,
    })
    .map_err(SendError::Channel)?;
    Ok(SendEnd::Done)
}

#[allow(clippy::too_many_arguments)]
fn send_file(
    id: u64,
    index: u32,
    e: &Entry,
    buf: &mut [u8],
    hash: &mut Context,
    out: &mut dyn FnMut(&Msg) -> Result<(), String>,
    cancelled: &dyn Fn() -> bool,
    progress: &mut dyn FnMut(u64),
) -> Result<SendEnd, SendError> {
    let src = e
        .src
        .as_deref()
        .ok_or_else(|| SendError::Source(format!("{}: no source", e.name)))?;
    let source =
        |what: &str, err: io::Error| SendError::Source(format!("{}: {what}: {err}", src.display()));
    let mut f = File::open(src).map_err(|err| source("open", err))?;
    let mut offset = 0u64;
    while offset < e.size {
        if cancelled() {
            return Ok(SendEnd::Cancelled);
        }
        let want = (e.size - offset).min(buf.len() as u64) as usize;
        let n = match f.read(&mut buf[..want]) {
            Ok(0) => {
                return Err(SendError::Source(format!(
                    "{}: ended at {offset} of {} bytes",
                    src.display(),
                    e.size
                )));
            }
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(source("read", err)),
        };
        hash.update(&buf[..n]);
        out(&Msg::FileChunk {
            transfer_id: id,
            index,
            offset,
            data: buf[..n].to_vec(),
        })
        .map_err(SendError::Channel)?;
        offset += n as u64;
        progress(n as u64);
    }
    Ok(SendEnd::Done)
}

/// A copy being received into `root/<id>/`. The sender is held to its
/// offer: every byte must belong to a declared file, in order, and no file
/// may get more than its declared size; anything else drops the copy.
pub struct Incoming {
    id: u64,
    dir: PathBuf,
    entries: Vec<Entry>,
    /// The entry being written and how much of it is.
    cur: usize,
    written: u64,
    file: Option<File>,
    hash: Context,
    received: u64,
    total: u64,
}

impl Incoming {
    /// Checks the offer (see [`list::from_wire`]) and makes its folders under
    /// a fresh `root/<id>/`, marked as not complete until [`Incoming::finish`].
    pub fn start(root: &Path, id: u64, files: &[(String, u64)]) -> Result<Incoming, String> {
        let entries = list::from_wire(files)?;
        let dir = root.join(dir_name(id));
        let made = (|| -> io::Result<()> {
            fs::create_dir_all(root)?;
            File::create(part_mark(&dir))?;
            if dir.exists() {
                fs::remove_dir_all(&dir)?;
            }
            fs::create_dir(&dir)?;
            for e in entries.iter().filter(|e| e.dir) {
                fs::create_dir(target(&dir, &e.name))?;
            }
            Ok(())
        })();
        let total = list::total_size(&entries);
        let me = Incoming {
            id,
            dir,
            entries,
            cur: 0,
            written: 0,
            file: None,
            hash: Context::new(&SHA256),
            received: 0,
            total,
        };
        if let Err(e) = made {
            let why = format!("making {}: {e}", me.dir.display());
            me.abort();
            return Err(why);
        }
        Ok(me)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Bytes received so far, and in all.
    pub fn progress(&self) -> (u64, u64) {
        (self.received, self.total)
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// How many top-level items the copy has.
    pub fn items(&self) -> usize {
        list::top_level(&self.entries).len()
    }

    /// Moves past folders and finished files to the next file that wants
    /// bytes, creating it (and any empty file passed on the way).
    fn advance(&mut self) -> Result<(), String> {
        while let Some(e) = self.entries.get(self.cur) {
            if e.dir {
                self.cur += 1;
                continue;
            }
            if self.file.is_none() {
                let path = target(&self.dir, &e.name);
                let f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|err| format!("creating {}: {err}", path.display()))?;
                self.file = Some(f);
                self.written = 0;
            }
            if self.written < e.size {
                return Ok(());
            }
            self.file = None;
            self.cur += 1;
        }
        Ok(())
    }

    /// Writes one `FileChunk`; it must be the next piece of the copy.
    pub fn push(&mut self, index: u32, offset: u64, data: &[u8]) -> Result<(), String> {
        self.advance()?;
        if self.cur >= self.entries.len() {
            return Err(format!(
                "piece {index}@{offset} after the last of the {} entries the offer declared",
                self.entries.len()
            ));
        }
        if index as usize != self.cur || offset != self.written {
            return Err(format!(
                "piece {index}@{offset} out of order, expected {}@{}",
                self.cur, self.written
            ));
        }
        let size = self.entries[self.cur].size;
        if data.len() as u64 > size - self.written {
            return Err(format!("piece {index}@{offset} runs past the file's size"));
        }
        // Follows from the check above; kept on its own so that the total
        // the offer declared holds even if that one changes.
        if self.received + data.len() as u64 > self.total {
            return Err(format!(
                "piece {index}@{offset} runs past the {} bytes the offer declared",
                self.total
            ));
        }
        let file = self.file.as_mut().ok_or("no file open")?;
        file.write_all(data)
            .map_err(|e| format!("writing {}: {e}", self.entries[self.cur].name))?;
        self.hash.update(data);
        self.written += data.len() as u64;
        self.received += data.len() as u64;
        Ok(())
    }

    /// Ends the copy at `FileDone`: every byte must be in and the SHA-256
    /// must match. Returns the top-level items received; on an error the
    /// folder is removed.
    pub fn finish(mut self, sha256: [u8; 32]) -> Result<Vec<PathBuf>, String> {
        let checked = self.advance().and_then(|()| {
            if self.cur < self.entries.len() {
                return Err(format!(
                    "ended with {} of {} bytes",
                    self.received, self.total
                ));
            }
            let digest = std::mem::replace(&mut self.hash, Context::new(&SHA256)).finish();
            if digest.as_ref() != sha256 {
                return Err(super::notice::WHY_SHA.into());
            }
            Ok(())
        });
        self.file = None;
        if let Err(e) = checked {
            self.abort();
            return Err(e);
        }
        remove_mark(&self.dir);
        Ok(list::top_level(&self.entries)
            .into_iter()
            .map(|n| self.dir.join(n))
            .collect())
    }

    /// Drops the copy and removes its folder.
    pub fn abort(mut self) {
        self.file = None;
        remove_dir(&self.dir);
        remove_mark(&self.dir);
    }
}

/// Removes the not-complete mark of the copy folder `dir`, if any.
pub(crate) fn remove_mark(dir: &Path) {
    match fs::remove_file(part_mark(dir)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("clip: files: removing {}: {e}", part_mark(dir).display()),
    }
}

/// A copy folder something still reads from where it is, with how many
/// [`Keep`]s hold it and whether removing it waits for them.
struct Kept {
    dir: PathBuf,
    holders: usize,
    remove: bool,
}

/// The folders [`keep`] holds.
static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());

/// Holds a copy folder in place while it lives: see [`keep`].
#[derive(Debug)]
pub struct Keep {
    dir: PathBuf,
}

/// Keeps the copy folder `dir` in place while the returned [`Keep`] lives:
/// a drop whose target reads the files from there after the drag ended.
/// [`remove_dir`] of it meanwhile (a newer copy, the copy failing) waits
/// and removes it once the last `Keep` of it goes.
pub fn keep(dir: &Path) -> Keep {
    let mut kept = super::lock(&KEPT);
    match kept.iter_mut().find(|k| k.dir == dir) {
        Some(k) => k.holders += 1,
        None => kept.push(Kept {
            dir: dir.to_path_buf(),
            holders: 1,
            remove: false,
        }),
    }
    Keep {
        dir: dir.to_path_buf(),
    }
}

impl Drop for Keep {
    fn drop(&mut self) {
        let remove = {
            let mut kept = super::lock(&KEPT);
            let Some(i) = kept.iter().position(|k| k.dir == self.dir) else {
                return;
            };
            kept[i].holders -= 1;
            if kept[i].holders > 0 {
                return;
            }
            kept.swap_remove(i).remove
        };
        if remove {
            // Off the thread letting go: that may be a drag's, and the
            // folder may be large.
            let dir = self.dir.clone();
            let spawned = std::thread::Builder::new()
                .name("files-rm".into())
                .spawn(move || remove_now(&dir));
            if spawned.is_err() {
                remove_now(&self.dir);
            }
        }
    }
}

/// Removes `dir` and everything in it, if it is there; once nothing
/// [`keep`]s it.
pub fn remove_dir(dir: &Path) {
    {
        let mut kept = super::lock(&KEPT);
        if let Some(k) = kept.iter_mut().find(|k| k.dir == dir) {
            k.remove = true;
            return;
        }
    }
    remove_now(dir);
}

fn remove_now(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => eprintln!("clip: files: removing {}: {e}", dir.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::TempDir;
    use super::*;
    use std::cell::Cell;

    fn sha(data: &[u8]) -> [u8; 32] {
        let mut out = [0u8; 32];
        out.copy_from_slice(ring::digest::digest(&SHA256, data).as_ref());
        out
    }

    /// Two files and a folder with an empty file, a large file and an empty
    /// sub-folder, under `src`.
    fn sample(src: &Path) -> (Vec<PathBuf>, Vec<(String, Vec<u8>)>) {
        let big: Vec<u8> = (0..FILE_CHUNK_MAX * 2 + 123)
            .map(|i| (i % 251) as u8)
            .collect();
        let files = vec![
            ("a.txt".to_owned(), b"alpha".to_vec()),
            ("d/big.bin".to_owned(), big),
            ("d/empty".to_owned(), Vec::new()),
            ("z.bin".to_owned(), vec![7u8; 1000]),
        ];
        fs::create_dir_all(src.join("d/hollow")).unwrap();
        for (n, data) in &files {
            fs::write(target(src, n), data).unwrap();
        }
        let paths = vec![src.join("a.txt"), src.join("d"), src.join("z.bin")];
        (paths, files)
    }

    fn sent(entries: &[Entry], id: u64) -> (Vec<Msg>, Result<SendEnd, SendError>) {
        let mut msgs = Vec::new();
        let r = send(
            id,
            entries,
            &mut |m| {
                msgs.push(m.clone());
                Ok(())
            },
            &|| false,
            &mut |_| {},
        );
        (msgs, r)
    }

    /// Feeds `msgs` to a new `Incoming` under `root`.
    fn receive(root: &Path, msgs: &[Msg]) -> Result<Vec<PathBuf>, String> {
        let mut inc = None;
        for m in msgs {
            match m {
                Msg::FileOffer { transfer_id, files } => {
                    inc = Some(Incoming::start(root, *transfer_id, files)?)
                }
                Msg::FileChunk {
                    index,
                    offset,
                    data,
                    ..
                } => inc.as_mut().unwrap().push(*index, *offset, data)?,
                Msg::FileDone { sha256, .. } => return inc.take().unwrap().finish(*sha256),
                m => panic!("unexpected {m:?}"),
            }
        }
        Err("no FileDone".into())
    }

    #[test]
    fn a_kept_folder_is_removed_only_once_the_last_keep_goes() {
        let t = TempDir::new("keep");
        let dir = t.path().join(dir_name(9));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub/f"), b"x").unwrap();
        let first = keep(&dir);
        let second = keep(&dir);
        remove_dir(&dir);
        assert!(dir.join("sub/f").exists(), "kept");
        drop(first);
        assert!(dir.exists(), "still kept by the second");
        drop(second);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while dir.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(!dir.exists(), "removed when let go");

        // Kept but never asked to go: it stays.
        fs::create_dir_all(&dir).unwrap();
        drop(keep(&dir));
        assert!(dir.exists());
        remove_dir(&dir);
        assert!(!dir.exists(), "nothing keeps it now");
    }

    #[test]
    fn a_copy_comes_out_the_same_on_the_other_side() {
        let t = TempDir::new("copy");
        let (paths, files) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        let (msgs, r) = sent(&entries, 0xab);
        assert_eq!(r.unwrap(), SendEnd::Done);

        let chunks: Vec<(u32, u64, usize)> = msgs
            .iter()
            .filter_map(|m| match m {
                Msg::FileChunk {
                    index,
                    offset,
                    data,
                    ..
                } => Some((*index, *offset, data.len())),
                _ => None,
            })
            .collect();
        let big = FILE_CHUNK_MAX as u64;
        assert_eq!(
            chunks,
            vec![
                (0, 0, 5),
                (2, 0, FILE_CHUNK_MAX),
                (2, big, FILE_CHUNK_MAX),
                (2, 2 * big, 123),
                (5, 0, 1000),
            ],
            "{entries:?}"
        );
        let all: Vec<u8> = files.iter().flat_map(|(_, d)| d.clone()).collect();
        assert_eq!(
            msgs.last(),
            Some(&Msg::FileDone {
                transfer_id: 0xab,
                sha256: sha(&all)
            })
        );

        let root = t.path().join("incoming");
        let got = receive(&root, &msgs).unwrap();
        let dir = root.join(dir_name(0xab));
        assert_eq!(
            got,
            vec![dir.join("a.txt"), dir.join("d"), dir.join("z.bin")]
        );
        for (n, data) in &files {
            assert_eq!(&fs::read(target(&dir, n)).unwrap(), data, "{n}");
        }
        assert!(dir.join("d/hollow").is_dir());
    }

    #[test]
    fn a_wrong_hash_missing_or_misplaced_piece_drops_the_copy() {
        let t = TempDir::new("bad");
        let (paths, _) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        let (msgs, _) = sent(&entries, 5);
        let root = t.path().join("incoming");
        let dir = root.join(dir_name(5));

        let mut wrong = msgs.clone();
        if let Some(Msg::FileDone { sha256, .. }) = wrong.last_mut() {
            sha256[0] ^= 1;
        }
        assert_eq!(
            receive(&root, &wrong).unwrap_err(),
            "SHA-256 does not match"
        );
        assert!(!dir.exists());

        let mut short = msgs.clone();
        short.remove(short.len() - 2);
        assert!(
            receive(&root, &short)
                .unwrap_err()
                .starts_with("ended with")
        );
        assert!(!dir.exists());

        let mut swapped = msgs.clone();
        swapped.swap(2, 3);
        assert!(
            receive(&root, &swapped)
                .unwrap_err()
                .contains("out of order")
        );

        let mut flipped = msgs.clone();
        if let Msg::FileChunk { data, .. } = &mut flipped[1] {
            data[0] ^= 1;
        }
        assert!(receive(&root, &flipped).is_err());

        let mut long = msgs.clone();
        if let Msg::FileChunk { data, .. } = &mut long[1] {
            data.push(0);
        }
        assert!(
            receive(&root, &long)
                .unwrap_err()
                .contains("past the file's size")
        );
    }

    #[test]
    fn a_bad_offer_writes_nothing() {
        let t = TempDir::new("offer");
        let root = t.path().join("incoming");
        for files in [
            vec![("../escape".to_owned(), 1)],
            vec![("/etc/x".to_owned(), 1)],
            vec![("C:\\x".to_owned(), 1)],
            vec![("a".to_owned(), u64::MAX), ("b".to_owned(), 1)],
        ] {
            assert!(Incoming::start(&root, 1, &files).is_err(), "{files:?}");
        }
        assert!(!root.join(dir_name(1)).exists());
        assert!(!t.path().join("escape").exists());
    }

    #[test]
    fn cancelling_stops_before_the_next_piece() {
        let t = TempDir::new("cancel");
        let (paths, _) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        let pieces = Cell::new(0);
        let mut msgs = Vec::new();
        let r = send(
            9,
            &entries,
            &mut |m| {
                if matches!(m, Msg::FileChunk { .. }) {
                    pieces.set(pieces.get() + 1);
                }
                msgs.push(m.clone());
                Ok(())
            },
            &|| pieces.get() >= 2,
            &mut |_| {},
        );
        assert_eq!(r.unwrap(), SendEnd::Cancelled);
        assert_eq!(pieces.get(), 2);
        assert!(!msgs.iter().any(|m| matches!(m, Msg::FileDone { .. })));
    }

    #[test]
    fn a_file_that_shrank_calls_the_copy_off() {
        let t = TempDir::new("shrank");
        let (paths, _) = sample(&t.path().join("src"));
        let entries = list::expand(&paths).unwrap();
        fs::write(t.path().join("src/z.bin"), b"short").unwrap();
        let (msgs, r) = sent(&entries, 3);
        assert!(
            matches!(r, Err(SendError::Source(ref m)) if m.contains("ended at 5")),
            "{r:?}"
        );
        assert_eq!(
            msgs.last(),
            Some(&Msg::FileOffer {
                transfer_id: 3,
                files: Vec::new()
            })
        );
        let r = send(
            3,
            &entries,
            &mut |_| Err("gone".into()),
            &|| false,
            &mut |_| {},
        );
        assert!(
            matches!(r, Err(SendError::Channel(ref m)) if m == "gone"),
            "{r:?}"
        );
    }

    /// A sparse file of `size` bytes, zeros but for `tail` at its end.
    fn sparse(path: &Path, size: u64, tail: &[u8]) {
        use std::io::{Seek, SeekFrom};
        let mut f = File::create(path).unwrap();
        f.set_len(size).unwrap();
        f.seek(SeekFrom::Start(size - tail.len() as u64)).unwrap();
        f.write_all(tail).unwrap();
    }

    #[test]
    fn a_file_past_4_gib_goes_out_whole_with_offsets_past_32_bits() {
        let t = TempDir::new("sparse");
        let p = t.path().join("big.bin");
        let size = (4u64 << 30) + 3 * FILE_CHUNK_MAX as u64 + 17;
        sparse(&p, size, b"tail!");
        let entries = list::expand(std::slice::from_ref(&p)).unwrap();
        assert_eq!(entries[0].size, size);
        assert_eq!(Entry::wire(&entries[0]), ("big.bin".to_owned(), size));

        let mut hash = Context::new(&SHA256);
        let (mut next, mut last_data, mut done, mut offer) = (0u64, Vec::new(), None, None);
        let mut progress = 0u64;
        let r = send(
            0x4b,
            &entries,
            &mut |m| {
                match m {
                    Msg::FileOffer { files, .. } => offer = Some(files.clone()),
                    Msg::FileChunk {
                        offset,
                        data,
                        index,
                        ..
                    } => {
                        assert_eq!((*index, *offset), (0, next));
                        next += data.len() as u64;
                        hash.update(data);
                        last_data = data.clone();
                    }
                    Msg::FileDone { sha256, .. } => done = Some(*sha256),
                    _ => {}
                }
                Ok(())
            },
            &|| false,
            &mut |sent| progress = sent,
        );
        assert_eq!(r.unwrap(), SendEnd::Done);
        assert_eq!(offer, Some(vec![("big.bin".to_owned(), size)]));
        assert_eq!((next, progress), (size, size));
        assert!(next > u64::from(u32::MAX));
        assert!(last_data.ends_with(b"tail!"));
        assert_eq!(done.unwrap().as_slice(), hash.finish().as_ref());
        println!(
            "sent {size} bytes ({}), last offset past 2^32, SHA-256 matches",
            super::super::notice::size_text(size)
        );
    }

    #[test]
    fn an_offer_past_4_gib_is_taken_and_held_to_its_sizes() {
        let t = TempDir::new("big-offer");
        let root = t.path().join("in");
        let five = 5u64 << 30;
        let mut inc = Incoming::start(&root, 7, &[("a".into(), five), ("b".into(), 3)]).unwrap();
        assert_eq!(inc.progress(), (0, five + 3));
        assert!(part_mark(&root.join(dir_name(7))).exists());
        inc.push(0, 0, b"abc").unwrap();
        assert!(inc.push(0, 10, b"x").unwrap_err().contains("out of order"));
        inc.abort();
        assert!(!root.join(dir_name(7)).exists());
        assert!(!part_mark(&root.join(dir_name(7))).exists());
    }
}
