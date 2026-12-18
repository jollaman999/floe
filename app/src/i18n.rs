//! Languages of the settings window: which ones there are, the name of each in
//! itself, and the one the desktop runs in.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

/// A language the texts are translated to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Lang {
    En,
    Ko,
    Ja,
    ZhCn,
    ZhTw,
    De,
    Fr,
    Es,
}

impl Lang {
    pub const ALL: [Lang; 8] = [
        Lang::En,
        Lang::Ko,
        Lang::Ja,
        Lang::ZhCn,
        Lang::ZhTw,
        Lang::De,
        Lang::Fr,
        Lang::Es,
    ];

    /// The value of the `language` key: "en", "zh-CN" and so on.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ko => "ko",
            Lang::Ja => "ja",
            Lang::ZhCn => "zh-CN",
            Lang::ZhTw => "zh-TW",
            Lang::De => "de",
            Lang::Fr => "fr",
            Lang::Es => "es",
        }
    }

    /// The name of the language in itself, for the language list.
    pub fn native_name(self) -> &'static str {
        match self {
            Lang::En => "English",
            Lang::Ko => "한국어",
            Lang::Ja => "日本語",
            Lang::ZhCn => "简体中文",
            Lang::ZhTw => "繁體中文",
            Lang::De => "Deutsch",
            Lang::Fr => "Français",
            Lang::Es => "Español",
        }
    }

    /// The language whose `code` is `s`, ignoring case.
    pub fn from_code(s: &str) -> Option<Lang> {
        Lang::ALL
            .into_iter()
            .find(|l| l.code().eq_ignore_ascii_case(s.trim()))
    }

    /// True for languages egui's built-in fonts cannot draw.
    pub fn needs_cjk_font(self) -> bool {
        matches!(self, Lang::Ko | Lang::Ja | Lang::ZhCn | Lang::ZhTw)
    }
}

/// The language of a locale name such as "ko_KR.UTF-8", "zh_TW", "de-AT" or
/// "fr_FR@euro". Chinese goes by region: Taiwan, Hong Kong and Macau get
/// traditional, everything else simplified. Languages without a
/// translation get English.
pub fn from_locale(locale: &str) -> Lang {
    let name = locale.split(['.', '@']).next().unwrap_or("");
    let mut parts = name.split(['_', '-']);
    let lang = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest: Vec<String> = parts.map(|p| p.to_ascii_lowercase()).collect();
    match lang.as_str() {
        "ko" => Lang::Ko,
        "ja" => Lang::Ja,
        "de" => Lang::De,
        "fr" => Lang::Fr,
        "es" => Lang::Es,
        "zh" => {
            let traditional = rest
                .iter()
                .any(|p| matches!(p.as_str(), "tw" | "hk" | "mo" | "hant"));
            if traditional { Lang::ZhTw } else { Lang::ZhCn }
        }
        _ => Lang::En,
    }
}

/// The system language from POSIX locale variables: the first of
/// `LC_ALL`, `LC_MESSAGES` and `LANG` that is set to something other than
/// an empty value, "C" or "POSIX" decides. None set gives English.
pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Lang {
    env_locale(get).map_or(Lang::En, |l| from_locale(&l))
}

/// The locale `from_env` goes by, `None` when no variable names one.
pub fn env_locale(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        let Some(value) = get(var) else { continue };
        let base = value.split(['.', '@']).next().unwrap_or("");
        if base.is_empty() || base == "C" || base == "POSIX" {
            continue;
        }
        return Some(value);
    }
    None
}

/// The language of a Windows LANGID, as `GetUserDefaultUILanguage`
/// returns it: the primary language in the low 10 bits, the region above.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn from_langid(langid: u16) -> Lang {
    const LANG_CHINESE: u16 = 0x04;
    const LANG_GERMAN: u16 = 0x07;
    const LANG_SPANISH: u16 = 0x0a;
    const LANG_FRENCH: u16 = 0x0c;
    const LANG_JAPANESE: u16 = 0x11;
    const LANG_KOREAN: u16 = 0x12;
    const SUBLANG_CHINESE_TRADITIONAL: u16 = 0x01;
    const SUBLANG_CHINESE_HONGKONG: u16 = 0x03;
    const SUBLANG_CHINESE_MACAU: u16 = 0x05;
    let primary = langid & 0x3ff;
    let sub = langid >> 10;
    match primary {
        LANG_KOREAN => Lang::Ko,
        LANG_JAPANESE => Lang::Ja,
        LANG_GERMAN => Lang::De,
        LANG_FRENCH => Lang::Fr,
        LANG_SPANISH => Lang::Es,
        LANG_CHINESE => match sub {
            SUBLANG_CHINESE_TRADITIONAL | SUBLANG_CHINESE_HONGKONG | SUBLANG_CHINESE_MACAU => {
                Lang::ZhTw
            }
            _ => Lang::ZhCn,
        },
        _ => Lang::En,
    }
}

/// The language the user runs the desktop in.
#[cfg(windows)]
pub fn detect() -> Lang {
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    // SAFETY: plain call without arguments.
    from_langid(unsafe { GetUserDefaultUILanguage() })
}

/// The language the user runs the desktop in: the locale variables when
/// set (a terminal sets them), else the first of the preferred languages
/// in System Settings, as an app started from the Finder or at login has
/// no locale variables.
#[cfg(target_os = "macos")]
pub fn detect() -> Lang {
    env_locale(|var| std::env::var(var).ok())
        .or_else(macos::preferred_language)
        .map_or(Lang::En, |l| from_locale(&l))
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{CStr, c_char, c_void};

    type CfRef = *const c_void;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> CfRef;
        fn CFArrayGetCount(array: CfRef) -> isize;
        fn CFArrayGetValueAtIndex(array: CfRef, index: isize) -> CfRef;
        fn CFStringGetCString(s: CfRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
        fn CFRelease(cf: CfRef);
    }

    const UTF8: u32 = 0x0800_0100;

    /// The user's first preferred language, such as "ko-KR" or "zh-Hant-TW".
    pub fn preferred_language() -> Option<String> {
        // SAFETY: the array is released below; the string in it is only
        // read while the array holds it.
        unsafe {
            let langs = CFLocaleCopyPreferredLanguages();
            if langs.is_null() {
                return None;
            }
            let mut out = None;
            if CFArrayGetCount(langs) > 0 {
                let first = CFArrayGetValueAtIndex(langs, 0);
                let mut buf = [0 as c_char; 64];
                if !first.is_null()
                    && CFStringGetCString(first, buf.as_mut_ptr(), buf.len() as isize, UTF8) != 0
                {
                    out = Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned());
                }
            }
            CFRelease(langs);
            out
        }
    }
}

/// The language the user runs the desktop in.
#[cfg(not(any(windows, target_os = "macos")))]
pub fn detect() -> Lang {
    from_env(|var| std::env::var(var).ok())
}
