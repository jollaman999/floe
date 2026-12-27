//! How the cursor goes from screen to screen, as the user set it, kept where
//! every capture's engine reads it without a lock, and which of it the
//! desktop here allows.

use std::sync::atomic::{AtomicU64, Ordering};

use proto::{Combo, Cross, Crossing, Mods};

/// The [`Crossing`] in use ([`pack`]); 0 is the default one.
pub(crate) static CROSSING: AtomicU64 = AtomicU64::new(0);

/// How the cursor goes from screen to screen from now on, also in a capture
/// that runs.
pub fn set_crossing(to: Crossing) {
    CROSSING.store(pack(to), Ordering::Relaxed);
}

const KINDS: [Mods; 4] = [Mods::CTRL, Mods::ALT, Mods::SHIFT, Mods::META];
const COMBO_BITS: u32 = 12;

/// Bits 0 to 3 the modifiers, 4 to 11 the key (0: none).
fn pack_combo(c: Combo) -> u64 {
    let mods = KINDS
        .iter()
        .enumerate()
        .filter(|(_, m)| c.mods.has(**m))
        .fold(0, |bits, (i, _)| bits | 1 << i);
    mods | u64::from(c.key.unwrap_or(0) & 0xff) << 4
}

fn unpack_combo(bits: u64) -> Combo {
    let mods = KINDS
        .iter()
        .enumerate()
        .filter(|(i, _)| bits & 1 << i != 0)
        .fold(Mods::NONE, |mods, (_, m)| mods.with(*m));
    let key = (bits >> 4 & 0xff) as u32;
    Combo {
        mods,
        key: (key != 0).then_some(key),
    }
}

/// Bits 0 and 1 how the edges are crossed, then the keys held for it, then
/// the hotkey, all 0 without one.
pub(crate) fn pack(c: Crossing) -> u64 {
    let (how, held) = match c.cross {
        Cross::Free => (0, 0),
        Cross::Held(keys) => (1, pack_combo(keys)),
        Cross::HotkeyOnly => (2, 0),
    };
    how | held << 2 | c.next_screen.map_or(0, pack_combo) << (2 + COMBO_BITS)
}

pub(crate) fn unpack(bits: u64) -> Crossing {
    let combo = |at: u32| bits >> at & ((1 << COMBO_BITS) - 1);
    Crossing {
        cross: match bits & 3 {
            0 => Cross::Free,
            1 => Cross::Held(unpack_combo(combo(2))),
            _ => Cross::HotkeyOnly,
        },
        next_screen: match combo(2 + COMBO_BITS) {
            0 => None,
            keys => Some(unpack_combo(keys)),
        },
    }
}

/// Whether the packed `bits` need the key of the evdev code `code` seen: a
/// modifier, or the other key of a combination. None is when no combination
/// is set.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn watches(bits: u64, code: u32) -> bool {
    let c = unpack(bits);
    let held = match c.cross {
        Cross::Held(keys) => Some(keys),
        _ => None,
    };
    let mut combos = [held, c.next_screen].into_iter().flatten().peekable();
    combos.peek().is_some() && (Mods::of_key(code).is_some() || combos.any(|c| c.key == Some(code)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_keys_of_the_combinations_are_watched() {
        let combo = |s: &str| s.parse::<Combo>().unwrap();
        let of = |cross, next_screen| pack(Crossing { cross, next_screen });
        let (ctrl, shift, a, right) = (97, 42, 30, 106);
        for none in [of(Cross::Free, None), of(Cross::HotkeyOnly, None)] {
            assert!(![ctrl, shift, a, right].iter().any(|k| watches(none, *k)));
        }
        let held = of(Cross::Held(combo("ctrl")), None);
        assert!(watches(held, ctrl) && watches(held, shift));
        assert!(!watches(held, a) && !watches(held, right));
        let both = of(Cross::Held(combo("ctrl+a")), Some(combo("ctrl+alt+right")));
        assert!(watches(both, a) && watches(both, right));
        assert!(!watches(both, 31));
    }

    #[test]
    fn a_crossing_unpacks_as_packed() {
        assert_eq!(pack(Crossing::default()), 0);
        let combo = |s: &str| s.parse::<Combo>().unwrap();
        for cross in [
            Cross::Free,
            Cross::HotkeyOnly,
            Cross::Held(combo("ctrl")),
            Cross::Held(combo("meta+shift+space")),
        ] {
            for next_screen in [None, Some(combo("ctrl+alt+delete")), Some(combo("meta+1"))] {
                let c = Crossing { cross, next_screen };
                assert_eq!(unpack(pack(c)), c);
            }
        }
    }
}
