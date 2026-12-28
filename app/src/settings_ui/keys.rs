//! Taking a combination of keys from the keyboard, and saying one.

use eframe::egui::{self, Event, Key};
use proto::{Combo, Mods};

use super::{Lang, T};

/// What a combination is taken for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// The keys held while the cursor crosses.
    Held,
    /// The hotkey to the next screen.
    Next,
}

impl Slot {
    fn takes(self, c: Combo) -> bool {
        match self {
            Slot::Held => c.can_be_held(),
            Slot::Next => c.can_be_hotkey(),
        }
    }
}

/// How taking a combination ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    Keys(Combo),
    Cancelled,
}

/// A field that waits for a combination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listening {
    pub slot: Slot,
    /// The modifiers down now.
    pub held: Mods,
    /// The desktop tells of the modifiers only: no other key is taken.
    pub modifiers_only: bool,
    /// A key came that cannot be taken, or needs a modifier with it.
    pub refused: bool,
}

/// The modifier keys, as egui names them.
fn modifier(key: Key) -> Option<Mods> {
    Some(match key {
        Key::ControlLeft | Key::ControlRight => Mods::CTRL,
        Key::AltLeft | Key::AltRight => Mods::ALT,
        Key::ShiftLeft | Key::ShiftRight => Mods::SHIFT,
        Key::SuperLeft | Key::SuperRight => Mods::META,
        _ => return None,
    })
}

/// The modifiers egui says are down. It does not know of the Windows key.
fn told(m: egui::Modifiers) -> Mods {
    [
        (m.ctrl, Mods::CTRL),
        (m.alt, Mods::ALT),
        (m.shift, Mods::SHIFT),
        (m.mac_cmd, Mods::META),
    ]
    .into_iter()
    .filter(|(down, _)| *down)
    .fold(Mods::NONE, |all, (_, m)| all.with(m))
}

/// The evdev code of the key at egui's place `key`; none for one a
/// combination cannot hold.
fn code(key: Key) -> Option<u32> {
    let name = match key {
        Key::Minus => "minus".to_string(),
        Key::Equals | Key::Plus => "equal".to_string(),
        Key::OpenBracket => "leftbracket".to_string(),
        Key::CloseBracket => "rightbracket".to_string(),
        Key::Quote => "apostrophe".to_string(),
        Key::Backtick => "grave".to_string(),
        Key::ArrowUp => "up".to_string(),
        Key::ArrowDown => "down".to_string(),
        Key::ArrowLeft => "left".to_string(),
        Key::ArrowRight => "right".to_string(),
        // The others go by the same name in both.
        other => format!("{other:?}")
            .trim_start_matches("Num")
            .to_lowercase(),
    };
    name.parse::<Combo>().ok()?.key
}

impl Listening {
    pub fn new(slot: Slot) -> Listening {
        Listening {
            slot,
            held: Mods::NONE,
            modifiers_only: false,
            refused: false,
        }
    }

    /// Takes what the keyboard did out of `events`, so nothing else in the
    /// window hears it, until a combination is there or Esc calls it off.
    /// Modifiers alone count once one of them is let go of.
    pub fn hear(&mut self, events: &mut Vec<Event>) -> Option<Taken> {
        let mut taken = None;
        events.retain(|e| {
            let keyboard = matches!(
                e,
                Event::Key { .. }
                    | Event::Text(_)
                    | Event::Copy
                    | Event::Cut
                    | Event::Paste(_)
                    | Event::PasteImage(_)
                    | Event::Ime(_)
            );
            if taken.is_none() {
                taken = self.event(e);
            }
            !keyboard
        });
        taken
    }

    fn event(&mut self, e: &Event) -> Option<Taken> {
        let Event::Key {
            key,
            physical_key,
            pressed,
            modifiers,
            ..
        } = e
        else {
            // The keys then go elsewhere, and their letting go of is not told.
            return matches!(e, Event::WindowFocused(false)).then_some(Taken::Cancelled);
        };
        let key = physical_key.unwrap_or(*key);
        if let Some(m) = modifier(key) {
            if *pressed {
                self.held = self.held.with(m);
                return None;
            }
            let was = Combo {
                mods: self.held,
                key: None,
            };
            self.held = self.held.without(m);
            return (was.mods.has(m) && self.slot.takes(was)).then_some(Taken::Keys(was));
        }
        if key == Key::Escape {
            return pressed.then_some(Taken::Cancelled);
        }
        let mods = self.held.with(told(*modifiers));
        // Of Ctrl+C, X and V only the letting go of the key is told: the
        // press comes as a copy, a cut or a paste.
        if !pressed && mods.is_empty() {
            return None;
        }
        let combo = Combo {
            mods,
            key: Some(code(key)?),
        };
        let takes = !self.modifiers_only && self.slot.takes(combo);
        self.refused = !takes;
        takes.then_some(Taken::Keys(combo))
    }
}

/// The names of `mods` on the keys of this computer: a Mac's (`mac`), or
/// with `windows` the Windows key's own.
fn mod_names(mods: Mods, mac: bool, windows: bool) -> Vec<&'static str> {
    [
        (Mods::CTRL, "Control", "Ctrl"),
        (Mods::ALT, "Option", "Alt"),
        (Mods::SHIFT, "Shift", "Shift"),
        (Mods::META, "Command", if windows { "Win" } else { "Super" }),
    ]
    .into_iter()
    .filter(|(m, ..)| mods.has(*m))
    .map(|(_, on_mac, other)| if mac { on_mac } else { other })
    .collect()
}

/// `mods` as the keys of this computer name them.
pub fn mods_text(mods: Mods, between: &str) -> String {
    mod_names(mods, cfg!(target_os = "macos"), cfg!(windows)).join(between)
}

/// `c` as the keys of this computer name it. `arrows`: the font has them.
pub fn combo_text(c: Combo, lang: Lang, arrows: bool) -> String {
    let mac = cfg!(target_os = "macos");
    said(c, lang, arrows, mac, cfg!(windows))
}

fn said(c: Combo, lang: Lang, arrows: bool, mac: bool, windows: bool) -> String {
    let mut parts: Vec<String> = mod_names(c.mods, mac, windows)
        .into_iter()
        .map(String::from)
        .collect();
    if let Some(name) = c.key.and_then(proto::key_name) {
        let arrow = |glyph: &str, word: T| match arrows {
            true => glyph.to_string(),
            false => word.text(lang).to_string(),
        };
        parts.push(match name {
            "up" => arrow("\u{2191}", T::Top),
            "down" => arrow("\u{2193}", T::Bottom),
            "left" => arrow("\u{2190}", T::Left),
            "right" => arrow("\u{2192}", T::Right),
            "minus" => "-".into(),
            "equal" => "=".into(),
            "leftbracket" => "[".into(),
            "rightbracket" => "]".into(),
            "semicolon" => ";".into(),
            "apostrophe" => "'".into(),
            "grave" => "`".into(),
            "backslash" => "\\".into(),
            "comma" => ",".into(),
            "period" => ".".into(),
            "slash" => "/".into(),
            "pageup" => "Page Up".into(),
            "pagedown" => "Page Down".into(),
            "enter" if mac => "Return".into(),
            "backspace" if mac => "Delete".into(),
            "delete" if mac => "Forward Delete".into(),
            other => {
                let mut c = other.chars();
                let first = c.next().map(|c| c.to_ascii_uppercase());
                first.into_iter().chain(c).collect()
            }
        });
    }
    parts.join(" + ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn combo(s: &str) -> Combo {
        s.parse().unwrap()
    }

    fn key(key: Key, pressed: bool, modifiers: egui::Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        }
    }

    /// What `slot` takes of `events`, one a frame, and what is left of them.
    fn hear(slot: Slot, events: Vec<Event>) -> (Option<Taken>, Listening, usize) {
        let mut l = Listening::new(slot);
        let mut left = 0;
        for e in events {
            let mut frame = vec![e];
            let taken = l.hear(&mut frame);
            left += frame.len();
            if taken.is_some() {
                return (taken, l, left);
            }
        }
        (None, l, left)
    }

    const NONE: egui::Modifiers = egui::Modifiers::NONE;
    const CTRL: egui::Modifiers = egui::Modifiers::CTRL;

    #[test]
    fn a_hotkey_is_a_key_with_modifiers_and_nothing_else_hears_it() {
        let (got, _, left) = hear(
            Slot::Next,
            vec![
                key(Key::ControlLeft, true, NONE),
                key(Key::AltLeft, true, CTRL),
                key(Key::ArrowRight, true, CTRL | egui::Modifiers::ALT),
            ],
        );
        assert_eq!(got, Some(Taken::Keys(combo("ctrl+alt+right"))));
        assert_eq!(left, 0);
        // The Windows key, which egui does not count among the modifiers.
        let (got, ..) = hear(
            Slot::Next,
            vec![key(Key::SuperRight, true, NONE), key(Key::F5, true, NONE)],
        );
        assert_eq!(got, Some(Taken::Keys(combo("meta+f5"))));
        // On another layout the place of the key counts, not its letter.
        let e = Event::Key {
            key: Key::Z,
            physical_key: Some(Key::Y),
            pressed: true,
            repeat: false,
            modifiers: CTRL,
        };
        assert_eq!(
            hear(Slot::Next, vec![e]).0,
            Some(Taken::Keys(combo("ctrl+y")))
        );
    }

    #[test]
    fn a_key_that_types_is_no_hotkey_and_the_field_goes_on_waiting() {
        for (k, m) in [(Key::A, NONE), (Key::A, egui::Modifiers::SHIFT)] {
            let (got, l, _) = hear(Slot::Next, vec![key(k, true, m)]);
            assert_eq!((got, l.refused), (None, true));
        }
        // Modifiers alone are none either.
        let alone = vec![
            key(Key::ControlLeft, true, NONE),
            key(Key::ControlLeft, false, CTRL),
        ];
        let (got, l, _) = hear(Slot::Next, alone.clone());
        assert_eq!((got, l.refused, l.held), (None, false, Mods::NONE));
        assert_eq!(hear(Slot::Held, alone).0, Some(Taken::Keys(combo("ctrl"))));
    }

    #[test]
    fn keys_to_hold_may_be_modifiers_alone() {
        let (got, ..) = hear(
            Slot::Held,
            vec![
                key(Key::ControlLeft, true, NONE),
                key(Key::ShiftLeft, true, CTRL),
                key(Key::ShiftLeft, false, CTRL | egui::Modifiers::SHIFT),
            ],
        );
        assert_eq!(got, Some(Taken::Keys(combo("ctrl+shift"))));
        let (got, ..) = hear(Slot::Held, vec![key(Key::Space, true, CTRL)]);
        assert_eq!(got, Some(Taken::Keys(combo("ctrl+space"))));
        assert_eq!(hear(Slot::Held, vec![key(Key::Space, true, NONE)]).0, None);
    }

    #[test]
    fn copy_and_paste_keys_can_be_taken_too() {
        // egui-winit tells these as a copy and the letting go of C.
        let events = vec![
            key(Key::ControlLeft, true, NONE),
            Event::Copy,
            key(Key::C, false, CTRL),
        ];
        let (got, _, left) = hear(Slot::Next, events);
        assert_eq!((got, left), (Some(Taken::Keys(combo("ctrl+c"))), 0));
        // The Enter that pressed the button, let go of.
        let (got, l, _) = hear(Slot::Next, vec![key(Key::Enter, false, NONE)]);
        assert_eq!((got, l.refused), (None, false));
    }

    #[test]
    fn esc_or_another_window_calls_it_off() {
        for e in [key(Key::Escape, true, NONE), Event::WindowFocused(false)] {
            assert_eq!(hear(Slot::Next, vec![e]).0, Some(Taken::Cancelled));
        }
    }

    #[test]
    fn every_key_a_combination_can_hold_can_be_pressed() {
        let pressable: std::collections::HashSet<u32> =
            Key::ALL.iter().filter_map(|k| code(*k)).collect();
        for c in 0..256 {
            if let Some(name) = proto::key_name(c) {
                assert!(pressable.contains(&c), "{name}");
            }
        }
    }

    #[test]
    fn a_combination_is_named_as_on_the_keys() {
        let c = combo("ctrl+alt+shift+meta+right");
        let on = |arrows, mac, windows| said(c, Lang::Ko, arrows, mac, windows);
        assert_eq!(on(true, false, true), "Ctrl + Alt + Shift + Win + \u{2192}");
        assert_eq!(
            on(false, false, false),
            "Ctrl + Alt + Shift + Super + 오른쪽"
        );
        assert_eq!(
            on(true, true, false),
            "Control + Option + Shift + Command + \u{2192}"
        );
        let on = |c: &str, mac| said(combo(c), Lang::En, true, mac, false);
        assert_eq!(on("ctrl+f5", false), "Ctrl + F5");
        assert_eq!(on("ctrl+a", false), "Ctrl + A");
        assert_eq!(on("ctrl+pageup", false), "Ctrl + Page Up");
        assert_eq!(on("ctrl+enter", true), "Control + Return");
    }
}
