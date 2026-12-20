//! The Windows `CF_HDROP` clipboard format: a `DROPFILES` header, then the
//! paths, each NUL-terminated, and one more NUL at the end.
//!
//! ```text
//! pFiles:u32  pt.x:i32  pt.y:i32  fNC:u32  fWide:u32   (little-endian, 20 bytes)
//! ```
//!
//! `pFiles` is the offset of the first path; `fWide` says UTF-16 rather than
//! the ANSI code page.

const HEADER_LEN: usize = 20;
/// Most paths read from one `CF_HDROP`.
const PATHS_MAX: usize = 100_000;

/// `CF_HDROP` bytes for `paths`, in UTF-16.
pub fn build(paths: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(HEADER_LEN as u32).to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    for p in paths {
        for u in p.encode_utf16().chain([0]) {
            out.extend_from_slice(&u.to_le_bytes());
        }
    }
    out.extend_from_slice(&[0, 0]);
    out
}

/// The paths in `CF_HDROP` bytes. ANSI paths are read as Latin-1, which is
/// right for ASCII; programs today write UTF-16.
pub fn parse(data: &[u8]) -> Option<Vec<String>> {
    let word = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
    };
    let start = word(0)? as usize;
    let wide = word(16)? != 0;
    if start < HEADER_LEN || start > data.len() {
        return None;
    }
    let body = &data[start..];
    let mut out = Vec::new();
    if wide {
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        for s in units.split(|u| *u == 0) {
            if s.is_empty() {
                break;
            }
            out.push(String::from_utf16(s).ok()?);
            if out.len() > PATHS_MAX {
                return None;
            }
        }
    } else {
        for s in body.split(|b| *b == 0) {
            if s.is_empty() {
                break;
            }
            out.push(s.iter().map(|b| *b as char).collect());
            if out.len() > PATHS_MAX {
                return None;
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_round_trip_in_utf16() {
        let paths = vec![
            r"C:\Users\me\a b.txt".to_owned(),
            "D:\\\u{d55c}\u{ae00}\\folder".to_owned(),
        ];
        let data = build(&paths);
        assert_eq!(&data[..4], &[20, 0, 0, 0]);
        assert_eq!(&data[16..20], &[1, 0, 0, 0]);
        assert_eq!(&data[data.len() - 4..], &[0, 0, 0, 0]);
        assert_eq!(parse(&data).unwrap(), paths);
    }

    #[test]
    fn every_path_of_a_drag_of_three_files_is_read() {
        // As a drag source hands it over: a drop point set, and the memory
        // block (`GlobalSize`) larger than the list.
        let paths = vec![
            r"C:\Users\me\Desktop\a.txt".to_owned(),
            r"C:\Users\me\Desktop\b c.bin".to_owned(),
            "C:\\Users\\me\\Desktop\\\u{d30c}\u{c77c}.zip".to_owned(),
        ];
        let mut data = build(&paths);
        data[4..8].copy_from_slice(&120i32.to_le_bytes());
        data[8..12].copy_from_slice(&(-40i32).to_le_bytes());
        data.extend_from_slice(&[0; 14]);
        assert_eq!(parse(&data).unwrap(), paths);
    }

    #[test]
    fn ansi_lists_and_bad_headers() {
        let mut data = vec![0u8; 20];
        data[0] = 20;
        data.extend_from_slice(b"C:\\a.txt\0C:\\b\0\0");
        assert_eq!(
            parse(&data).unwrap(),
            vec![r"C:\a.txt".to_owned(), r"C:\b".to_owned()]
        );
        assert_eq!(parse(&data[..10]), None);
        let mut far = data.clone();
        far[0] = 200;
        assert_eq!(parse(&far), None);
        let mut inside = data.clone();
        inside[0] = 4;
        assert_eq!(parse(&inside), None);
        assert_eq!(parse(&build(&[])), None);
        let mut lone = build(&["x".to_owned()]);
        lone[20..22].copy_from_slice(&0xD800u16.to_le_bytes());
        assert_eq!(parse(&lone), None);
    }
}
