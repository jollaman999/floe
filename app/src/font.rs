//! A system font for Korean, which egui's built-in fonts cannot draw. Nothing
//! is bundled: the font comes from fontconfig (Linux) or from known file names
//! under the system font folders. Without one the settings window is shown in
//! English.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui;
use eframe::egui::{FontData, FontDefinitions, FontFamily};

/// A font face: the file and, for a collection (.ttc), which face in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontFile {
    pub path: PathBuf,
    pub index: u32,
}

impl FontFile {
    fn new(path: impl Into<PathBuf>, index: u32) -> Self {
        FontFile {
            path: path.into(),
            index,
        }
    }
}

/// Reads what `fc-match -f '%{file}\n%{index}\n%{lang}'` printed. None when the
/// best match does not cover `lang`: fontconfig answers with some font even
/// when none has the script.
#[cfg(any(target_os = "linux", test))]
pub fn parse_fc_match(out: &str, lang: &str) -> Option<FontFile> {
    let mut lines = out.splitn(3, '\n');
    let file = lines.next()?.trim();
    let index = lines.next()?.trim().parse().ok()?;
    let covers = lines
        .next()
        .unwrap_or("")
        .trim()
        .split('|')
        .any(|l| l == lang);
    (!file.is_empty() && covers).then(|| FontFile::new(file, index))
}

/// The Korean sans font fontconfig picks, if `fc-match` runs and the font
/// covers Korean.
#[cfg(target_os = "linux")]
fn fontconfig() -> Option<FontFile> {
    let out = std::process::Command::new("fc-match")
        .arg("-f")
        .arg("%{file}\n%{index}\n%{lang}")
        .arg("sans:lang=ko")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_fc_match(&String::from_utf8_lossy(&out.stdout), "ko")
}

#[cfg(not(target_os = "linux"))]
fn fontconfig() -> Option<FontFile> {
    None
}

/// Font files known to cover Korean, best first, as distributions install
/// them. Noto Sans CJK collections hold JP, KR, SC, TC and HK in this order.
#[cfg(not(windows))]
pub fn known_fonts() -> Vec<FontFile> {
    [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto-cjk/NotoSansCJK-Regular.ttc",
    ]
    .map(|p| FontFile::new(p, 1))
    .into_iter()
    .chain(
        [
            "/usr/share/fonts/truetype/nanum/NanumGothic.ttf",
            "/usr/share/fonts/nanum/NanumGothic.ttf",
            "/usr/share/fonts/naver-nanum/NanumGothic.ttf",
            "/usr/share/fonts/TTF/NanumGothic.ttf",
            "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        ]
        .map(|p| FontFile::new(p, 0)),
    )
    .collect()
}

/// Font files known to cover Korean, as Windows installs them.
#[cfg(windows)]
pub fn known_fonts() -> Vec<FontFile> {
    let dir = std::env::var_os("WINDIR")
        .or_else(|| std::env::var_os("SystemRoot"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"))
        .join("Fonts");
    ["malgun.ttf", "gulim.ttc"]
        .iter()
        .map(|n| FontFile::new(dir.join(n), 0))
        .collect()
}

/// A font on this system that draws Korean, or None.
pub fn find() -> Option<FontFile> {
    fontconfig().or_else(|| known_fonts().into_iter().find(|f| f.path.is_file()))
}

/// egui's default fonts with `font` added as a fallback for both families, or
/// None when it cannot be read.
pub fn definitions(
    font: &FontFile,
    read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
) -> Option<FontDefinitions> {
    let bytes = match read(&font.path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("fonts: cannot read {}: {e}", font.path.display());
            return None;
        }
    };
    let mut defs = FontDefinitions::default();
    let name = "system-ko".to_string();
    let data = FontData::from_blob(Arc::new(bytes), font.index);
    defs.font_data.insert(name.clone(), Arc::new(data));
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        defs.families.entry(family).or_default().push(name.clone());
    }
    Some(defs)
}

/// Gives `ctx` a Korean font; false (and nothing changed) when there is none.
pub fn install_korean(ctx: &egui::Context) -> bool {
    let Some(font) = find() else {
        eprintln!("fonts: no Korean font found on this system, showing English");
        return false;
    };
    match definitions(&font, |p| std::fs::read(p)) {
        Some(defs) => {
            ctx.set_fonts(defs);
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fc_match_output_must_cover_korean() {
        let out = "/usr/share/fonts/x/NotoSansCJK-Regular.ttc\n1\naa|ja|ko|zh-cn|zh-tw";
        assert_eq!(
            parse_fc_match(out, "ko"),
            Some(FontFile::new(
                "/usr/share/fonts/x/NotoSansCJK-Regular.ttc",
                1
            ))
        );
        let dejavu = "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf\n0\naa|af|de|en|fr";
        assert_eq!(parse_fc_match(dejavu, "ko"), None);
        assert_eq!(parse_fc_match("", "ko"), None);
        assert_eq!(parse_fc_match("/a.ttf\nx\nko", "ko"), None);
        assert_eq!(parse_fc_match("\n0\nko", "ko"), None);
    }

    #[test]
    fn an_unreadable_font_changes_nothing() {
        let f = FontFile::new("/nowhere/x.ttc", 0);
        let unreadable = |_: &Path| Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(definitions(&f, unreadable).is_none());
        let defs = definitions(&f, |_| Ok(vec![0u8; 4])).unwrap();
        assert_eq!(defs.font_data["system-ko"].index, 0);
        let fallbacks = &defs.families[&FontFamily::Proportional];
        assert_eq!(fallbacks.last().map(String::as_str), Some("system-ko"));
    }
}
