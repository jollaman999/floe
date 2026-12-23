//! Each client's monitors as the settings window last saw them, kept in a
//! file beside the settings file: a client that is not connected now is
//! still drawn with its own monitors, and its screen can still be split by
//! them. One client a line, `name<TAB>monitors`, the monitors as `x,y,w,h`
//! with a space between, the client seen last first.

use std::fs;
use std::path::{Path, PathBuf};

use crate::config;
use crate::layout::same_name;

/// The file's name, in the settings folder.
pub const FILE: &str = "client-monitors";

/// At most this many clients are kept: those seen last.
const KEEP: usize = 64;

/// The file beside the settings file `conf`.
pub fn path_beside(conf: &Path) -> PathBuf {
    conf.with_file_name(FILE)
}

/// The clients kept in the file at `path`; none when it cannot be read.
/// A monitor or a line that does not read is left out.
pub fn read(path: &Path) -> Vec<(String, Vec<proto::Monitor>)> {
    fs::read_to_string(path)
        .map(|t| parse(&t))
        .unwrap_or_default()
}

fn parse(text: &str) -> Vec<(String, Vec<proto::Monitor>)> {
    text.lines()
        .filter_map(|line| {
            let (name, list) = line.split_once('\t')?;
            let list: Vec<proto::Monitor> = list
                .split(' ')
                .filter_map(|m| {
                    let mut n = m.split(',');
                    let mon = proto::Monitor {
                        x: n.next()?.parse().ok()?,
                        y: n.next()?.parse().ok()?,
                        w: n.next()?.parse().ok()?,
                        h: n.next()?.parse().ok()?,
                    };
                    n.next().is_none().then_some(mon)
                })
                .collect();
            (!name.is_empty() && !list.is_empty()).then(|| (name.to_string(), list))
        })
        .collect()
}

fn text(list: &[(String, Vec<proto::Monitor>)]) -> String {
    list.iter()
        .map(|(name, monitors)| {
            let monitors: Vec<String> = monitors
                .iter()
                .map(|m| format!("{},{},{},{}", m.x, m.y, m.w, m.h))
                .collect();
            let name = name.replace(|c: char| c.is_control(), " ");
            format!("{name}\t{}\n", monitors.join(" "))
        })
        .collect()
}

/// `kept` with `seen` over it: each client of `seen` first, in its place
/// of the same name (ASCII case aside), then the others as they were, at
/// most [`KEEP`] in all. A client of `seen` without a monitor with an area
/// is not taken.
pub fn merged(
    kept: &[(String, Vec<proto::Monitor>)],
    seen: &[(String, Vec<proto::Monitor>)],
) -> Vec<(String, Vec<proto::Monitor>)> {
    let seen: Vec<_> = seen
        .iter()
        .filter(|(n, list)| !n.is_empty() && list.iter().any(|m| m.w > 0 && m.h > 0))
        .cloned()
        .collect();
    let others = kept
        .iter()
        .filter(|(n, _)| !seen.iter().any(|(s, _)| same_name(s, n)))
        .cloned();
    seen.iter().cloned().chain(others).take(KEEP).collect()
}

/// Writes `list` as the file at `path`, when the folder is there: it is
/// not made for this.
pub fn write(path: &Path, list: &[(String, Vec<proto::Monitor>)]) -> std::io::Result<()> {
    if !path.parent().is_some_and(Path::is_dir) {
        return Ok(());
    }
    config::write_file(path, &text(list))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(x: i32, w: u32) -> proto::Monitor {
        proto::Monitor {
            x,
            y: 0,
            w,
            h: 1080,
        }
    }

    #[test]
    fn what_was_seen_comes_first_and_stays_after_the_client_goes() {
        let kept = vec![
            ("pc".to_string(), vec![m(0, 1920)]),
            ("mac".to_string(), vec![m(0, 1512)]),
        ];
        let seen = vec![("MAC".to_string(), vec![m(0, 2560), m(2560, 1512)])];
        assert_eq!(
            merged(&kept, &seen),
            [
                ("MAC".to_string(), vec![m(0, 2560), m(2560, 1512)]),
                ("pc".to_string(), vec![m(0, 1920)]),
            ]
        );
        // Nothing seen now: what was kept, as it was.
        assert_eq!(merged(&kept, &[]), kept);
        // A client without a monitor with an area does not wipe what was kept.
        let none = vec![("pc".to_string(), vec![m(0, 0)])];
        assert_eq!(merged(&kept, &none), kept);
    }

    #[test]
    fn the_file_reads_as_it_was_written() {
        let dir = std::env::temp_dir().join(format!("floe-known-{}", std::process::id()));
        let path = path_beside(&dir.join("floe.conf"));
        let list = vec![
            ("mac".to_string(), vec![m(0, 2560), m(2560, 1512)]),
            ("pc".to_string(), vec![m(-1920, 1920)]),
        ];
        // No folder: nothing is written and nothing made.
        write(&path, &list).unwrap();
        assert!(!dir.exists());
        fs::create_dir_all(&dir).unwrap();
        write(&path, &list).unwrap();
        assert_eq!(read(&path), list);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "mac\t0,0,2560,1080 2560,0,1512,1080\npc\t-1920,0,1920,1080\n"
        );
        // A line that does not read is left out, the rest kept.
        fs::write(&path, "bad\nmac\t0,0,10\npc\t0,0,1920,1080\n").unwrap();
        assert_eq!(read(&path), [("pc".to_string(), vec![m(0, 1920)])]);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir(&dir);
        assert!(read(&path).is_empty());
    }
}
