//! Keys pressed together, as the settings write them: `ctrl+alt+right`.

use std::fmt;
use std::str::FromStr;

/// Which of the four kinds of modifier keys are down. Left and right count as
/// the same.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Mods(u8);

impl Mods {
    pub const NONE: Mods = Mods(0);
    pub const CTRL: Mods = Mods(1);
    pub const ALT: Mods = Mods(2);
    pub const SHIFT: Mods = Mods(4);
    /// The Windows key, Super, or Command.
    pub const META: Mods = Mods(8);

    const NAMED: [(Mods, &'static str); 4] = [
        (Mods::CTRL, "ctrl"),
        (Mods::ALT, "alt"),
        (Mods::SHIFT, "shift"),
        (Mods::META, "meta"),
    ];

    /// The kind the evdev key `code` is of; none for any other key.
    pub fn of_key(code: u32) -> Option<Mods> {
        Some(match code {
            29 | 97 => Mods::CTRL,
            56 | 100 => Mods::ALT,
            42 | 54 => Mods::SHIFT,
            125 | 126 => Mods::META,
            _ => return None,
        })
    }

    pub fn with(self, other: Mods) -> Mods {
        Mods(self.0 | other.0)
    }

    pub fn without(self, other: Mods) -> Mods {
        Mods(self.0 & !other.0)
    }

    /// Whether every kind in `other` is in this one too.
    pub fn has(self, other: Mods) -> bool {
        self.0 & other.0 == other.0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn count(self) -> u32 {
        self.0.count_ones()
    }
}

/// Modifier keys, and at most one key more, held together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Combo {
    pub mods: Mods,
    /// The other key's evdev code: a place on the keyboard, whatever the
    /// layout puts there, named after the US one.
    pub key: Option<u32>,
}

/// The keys a [`Combo`] can hold besides modifiers, by their evdev codes.
/// Escape is not one: it calls off setting a combination.
const KEYS: &[(u32, &str)] = &[
    (2, "1"),
    (3, "2"),
    (4, "3"),
    (5, "4"),
    (6, "5"),
    (7, "6"),
    (8, "7"),
    (9, "8"),
    (10, "9"),
    (11, "0"),
    (12, "minus"),
    (13, "equal"),
    (14, "backspace"),
    (15, "tab"),
    (16, "q"),
    (17, "w"),
    (18, "e"),
    (19, "r"),
    (20, "t"),
    (21, "y"),
    (22, "u"),
    (23, "i"),
    (24, "o"),
    (25, "p"),
    (26, "leftbracket"),
    (27, "rightbracket"),
    (28, "enter"),
    (30, "a"),
    (31, "s"),
    (32, "d"),
    (33, "f"),
    (34, "g"),
    (35, "h"),
    (36, "j"),
    (37, "k"),
    (38, "l"),
    (39, "semicolon"),
    (40, "apostrophe"),
    (41, "grave"),
    (43, "backslash"),
    (44, "z"),
    (45, "x"),
    (46, "c"),
    (47, "v"),
    (48, "b"),
    (49, "n"),
    (50, "m"),
    (51, "comma"),
    (52, "period"),
    (53, "slash"),
    (57, "space"),
    (59, "f1"),
    (60, "f2"),
    (61, "f3"),
    (62, "f4"),
    (63, "f5"),
    (64, "f6"),
    (65, "f7"),
    (66, "f8"),
    (67, "f9"),
    (68, "f10"),
    (87, "f11"),
    (88, "f12"),
    (102, "home"),
    (103, "up"),
    (104, "pageup"),
    (105, "left"),
    (106, "right"),
    (107, "end"),
    (108, "down"),
    (109, "pagedown"),
    (110, "insert"),
    (111, "delete"),
];

/// The name of the evdev key `code` in a [`Combo`]; none for a key it cannot
/// hold.
pub fn key_name(code: u32) -> Option<&'static str> {
    KEYS.iter().find(|k| k.0 == code).map(|k| k.1)
}

impl Combo {
    /// Whether it can be the keys held while the cursor crosses: a modifier
    /// at least, so that typing alone never lets it through.
    pub fn can_be_held(self) -> bool {
        !self.mods.is_empty()
    }

    /// Whether it can be a hotkey: a key pressed while modifiers are held.
    /// Shift alone is not enough, as that types.
    pub fn can_be_hotkey(self) -> bool {
        self.key.is_some() && !self.mods.without(Mods::SHIFT).is_empty()
    }
}

impl fmt::Display for Combo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mods = Mods::NAMED
            .iter()
            .filter(|(m, _)| self.mods.has(*m))
            .map(|(_, n)| *n);
        let mut plus = "";
        for n in mods.chain(self.key.and_then(key_name)) {
            write!(f, "{plus}{n}")?;
            plus = "+";
        }
        Ok(())
    }
}

/// The text is not a combination of keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadCombo;

impl FromStr for Combo {
    type Err = BadCombo;

    fn from_str(s: &str) -> Result<Self, BadCombo> {
        let mut c = Combo {
            mods: Mods::NONE,
            key: None,
        };
        for part in s.split('+') {
            let part = part.trim().to_ascii_lowercase();
            if let Some((m, _)) = Mods::NAMED.iter().find(|(_, n)| *n == part) {
                if c.mods.has(*m) {
                    return Err(BadCombo);
                }
                c.mods = c.mods.with(*m);
            } else if let Some((code, _)) = KEYS.iter().find(|(_, n)| *n == part) {
                if c.key.replace(*code).is_some() {
                    return Err(BadCombo);
                }
            } else {
                return Err(BadCombo);
            }
        }
        Ok(c)
    }
}

/// When the cursor goes to the next screen at an edge.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Cross {
    /// As soon as it is pushed against the edge.
    #[default]
    Free,
    /// Only while these keys are held; back to the server without them.
    Held(Combo),
    /// Never: only the hotkey moves it.
    HotkeyOnly,
}

/// How the cursor goes from screen to screen, as the user set it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Crossing {
    pub cross: Cross,
    /// Takes the cursor to the middle of the next screen, and from the last
    /// one back to the server.
    pub next_screen: Option<Combo>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combinations_read_back_as_written() {
        for s in [
            "ctrl",
            "ctrl+shift",
            "ctrl+alt+right",
            "meta+f12",
            "alt+grave",
        ] {
            assert_eq!(s.parse::<Combo>().unwrap().to_string(), s);
        }
        let c: Combo = " Shift + CTRL + a ".parse().unwrap();
        assert_eq!(c.to_string(), "ctrl+shift+a");
        for bad in ["", "+", "ctrl+", "ctrl+ctrl", "a+b", "ctrl+esc", "hyper"] {
            assert_eq!(bad.parse::<Combo>(), Err(BadCombo), "{bad:?}");
        }
    }

    #[test]
    fn what_can_be_held_and_what_can_be_a_hotkey() {
        let c = |s: &str| s.parse::<Combo>().unwrap();
        assert!(c("ctrl").can_be_held() && c("ctrl+a").can_be_held());
        assert!(!c("a").can_be_held());
        assert!(c("ctrl+a").can_be_hotkey() && c("meta+shift+a").can_be_hotkey());
        for no in ["ctrl", "a", "shift+a"] {
            assert!(!c(no).can_be_hotkey(), "{no}");
        }
    }
}
