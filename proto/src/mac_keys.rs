//! macOS virtual key codes (`kVK_*` in Carbon's `Events.h`) to and from the
//! Linux evdev key codes `Msg::Key` carries.
//!
//! The codes name physical keys on an ANSI keyboard, so each side types with
//! its own layout. Keys a PC keyboard has and a Mac keyboard does not arrive
//! on macOS as the codes below: Insert as Help, Num Lock as keypad Clear,
//! Print Screen, Scroll Lock and Pause as F13, F14 and F15, the menu key as
//! the contextual menu key. They are mapped back to the PC keys. The Korean
//! Han/Yeong and Hanja keys (USB LANG1 and LANG2) arrive as the JIS Kana and
//! Eisu keys.

/// `(macOS virtual key code, evdev code)`; neither column repeats a value.
const TABLE: &[(u16, u32)] = &[
    (0x00, 30),  // A
    (0x01, 31),  // S
    (0x02, 32),  // D
    (0x03, 33),  // F
    (0x04, 35),  // H
    (0x05, 34),  // G
    (0x06, 44),  // Z
    (0x07, 45),  // X
    (0x08, 46),  // C
    (0x09, 47),  // V
    (0x0A, 86),  // ISO section, the key left of 1 on ISO keyboards: KEY_102ND
    (0x0B, 48),  // B
    (0x0C, 16),  // Q
    (0x0D, 17),  // W
    (0x0E, 18),  // E
    (0x0F, 19),  // R
    (0x10, 21),  // Y
    (0x11, 20),  // T
    (0x12, 2),   // 1
    (0x13, 3),   // 2
    (0x14, 4),   // 3
    (0x15, 5),   // 4
    (0x16, 7),   // 6
    (0x17, 6),   // 5
    (0x18, 13),  // =
    (0x19, 10),  // 9
    (0x1A, 8),   // 7
    (0x1B, 12),  // -
    (0x1C, 9),   // 8
    (0x1D, 11),  // 0
    (0x1E, 27),  // ]
    (0x1F, 24),  // O
    (0x20, 22),  // U
    (0x21, 26),  // [
    (0x22, 23),  // I
    (0x23, 25),  // P
    (0x24, 28),  // Return
    (0x25, 38),  // L
    (0x26, 36),  // J
    (0x27, 40),  // '
    (0x28, 37),  // K
    (0x29, 39),  // ;
    (0x2A, 43),  // backslash
    (0x2B, 51),  // ,
    (0x2C, 53),  // /
    (0x2D, 49),  // N
    (0x2E, 50),  // M
    (0x2F, 52),  // .
    (0x30, 15),  // Tab
    (0x31, 57),  // Space
    (0x32, 41),  // `
    (0x33, 14),  // Delete (Backspace)
    (0x35, 1),   // Escape
    (0x36, 126), // right Command: KEY_RIGHTMETA
    (0x37, 125), // left Command: KEY_LEFTMETA
    (0x38, 42),  // left Shift
    (0x39, 58),  // Caps Lock
    (0x3A, 56),  // left Option: KEY_LEFTALT
    (0x3B, 29),  // left Control
    (0x3C, 54),  // right Shift
    (0x3D, 100), // right Option: KEY_RIGHTALT
    (0x3E, 97),  // right Control
    (0x40, 187), // F17
    (0x41, 83),  // keypad .
    (0x43, 55),  // keypad *
    (0x45, 78),  // keypad +
    (0x47, 69),  // keypad Clear: KEY_NUMLOCK
    (0x48, 115), // volume up
    (0x49, 114), // volume down
    (0x4A, 113), // mute
    (0x4B, 98),  // keypad /
    (0x4C, 96),  // keypad Enter
    (0x4E, 74),  // keypad -
    (0x4F, 188), // F18
    (0x50, 189), // F19
    (0x51, 117), // keypad =
    (0x52, 82),  // keypad 0
    (0x53, 79),  // keypad 1
    (0x54, 80),  // keypad 2
    (0x55, 81),  // keypad 3
    (0x56, 75),  // keypad 4
    (0x57, 76),  // keypad 5
    (0x58, 77),  // keypad 6
    (0x59, 71),  // keypad 7
    (0x5A, 190), // F20
    (0x5B, 72),  // keypad 8
    (0x5C, 73),  // keypad 9
    (0x5D, 124), // JIS Yen: KEY_YEN
    (0x5E, 89),  // JIS underscore: KEY_RO
    (0x5F, 95),  // JIS keypad comma: KEY_KPJPCOMMA
    (0x60, 63),  // F5
    (0x61, 64),  // F6
    (0x62, 65),  // F7
    (0x63, 61),  // F3
    (0x64, 66),  // F8
    (0x65, 67),  // F9
    (0x66, 123), // JIS Eisu, USB LANG2: KEY_HANJA
    (0x67, 87),  // F11
    (0x68, 122), // JIS Kana, USB LANG1: KEY_HANGEUL
    (0x69, 99),  // F13, Print Screen on a PC keyboard: KEY_SYSRQ
    (0x6A, 186), // F16
    (0x6B, 70),  // F14, Scroll Lock on a PC keyboard: KEY_SCROLLLOCK
    (0x6D, 68),  // F10
    (0x6E, 127), // contextual menu: KEY_COMPOSE
    (0x6F, 88),  // F12
    (0x71, 119), // F15, Pause on a PC keyboard: KEY_PAUSE
    (0x72, 110), // Help, Insert on a PC keyboard: KEY_INSERT
    (0x73, 102), // Home
    (0x74, 104), // Page Up
    (0x75, 111), // forward Delete
    (0x76, 62),  // F4
    (0x77, 107), // End
    (0x78, 60),  // F2
    (0x79, 109), // Page Down
    (0x7A, 59),  // F1
    (0x7B, 105), // Left
    (0x7C, 106), // Right
    (0x7D, 108), // Down
    (0x7E, 103), // Up
];

/// The evdev code of the macOS key `keycode`; `None` for keys that are not
/// passed on, such as Fn.
pub fn mac_to_evdev(keycode: u16) -> Option<u32> {
    TABLE.iter().find(|(m, _)| *m == keycode).map(|(_, e)| *e)
}

/// The macOS key for the evdev code `code`.
pub fn evdev_to_mac(code: u32) -> Option<u16> {
    TABLE.iter().find(|(_, e)| *e == code).map(|(m, _)| *m)
}

/// Every mapped `(macOS key code, evdev code)` pair.
pub fn pairs() -> impl Iterator<Item = (u16, u32)> {
    TABLE.iter().copied()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_maps_one_to_one() {
        let mut mac: Vec<u16> = TABLE.iter().map(|p| p.0).collect();
        let mut evdev: Vec<u32> = TABLE.iter().map(|p| p.1).collect();
        mac.sort_unstable();
        mac.dedup();
        evdev.sort_unstable();
        evdev.dedup();
        assert_eq!(mac.len(), TABLE.len());
        assert_eq!(evdev.len(), TABLE.len());
        for &(m, e) in TABLE {
            assert_eq!(mac_to_evdev(m), Some(e), "mac {m:#x}");
            assert_eq!(evdev_to_mac(e), Some(m), "evdev {e}");
        }
    }

    #[test]
    fn left_and_right_modifiers_stay_apart() {
        // (left mac, right mac, left evdev, right evdev)
        for (lm, rm, le, re) in [
            (0x38, 0x3C, 42, 54),   // Shift
            (0x3B, 0x3E, 29, 97),   // Control
            (0x3A, 0x3D, 56, 100),  // Option / Alt
            (0x37, 0x36, 125, 126), // Command / Win
        ] {
            assert_eq!(mac_to_evdev(lm), Some(le));
            assert_eq!(mac_to_evdev(rm), Some(re));
            assert_eq!(evdev_to_mac(le), Some(lm));
            assert_eq!(evdev_to_mac(re), Some(rm));
        }
    }

    #[test]
    fn letters_digits_and_function_keys() {
        let letters = "ASDFHGZXCVBQWERYT";
        let codes = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0B, 0x0C, 0x0D, 0x0E,
            0x0F, 0x10, 0x11,
        ];
        let evdev = [
            30, 31, 32, 33, 35, 34, 44, 45, 46, 47, 48, 16, 17, 18, 19, 21, 20,
        ];
        assert_eq!(letters.len(), codes.len());
        for (k, e) in codes.iter().zip(evdev) {
            assert_eq!(mac_to_evdev(*k), Some(e), "mac {k:#x}");
        }
        let f1_to_f12 = [
            0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F,
        ];
        let got: Vec<u32> = f1_to_f12
            .iter()
            .map(|k| mac_to_evdev(*k).unwrap())
            .collect();
        assert_eq!(got, [59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88]);
        let digits = [0x1D, 0x12, 0x13, 0x14, 0x15, 0x17, 0x16, 0x1A, 0x1C, 0x19];
        let got: Vec<u32> = digits.iter().map(|k| mac_to_evdev(*k).unwrap()).collect();
        assert_eq!(got, [11, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
    }

    #[test]
    fn pc_keys_and_korean_keys() {
        assert_eq!(mac_to_evdev(0x6B), Some(70)); // Scroll Lock
        assert_eq!(mac_to_evdev(0x72), Some(110)); // Insert
        assert_eq!(mac_to_evdev(0x47), Some(69)); // Num Lock
        assert_eq!(mac_to_evdev(0x68), Some(122)); // Han/Yeong
        assert_eq!(mac_to_evdev(0x66), Some(123)); // Hanja
        assert_eq!(mac_to_evdev(0x3F), None); // Fn
        assert_eq!(evdev_to_mac(0), None);
        assert_eq!(evdev_to_mac(0x110), None); // BTN_LEFT is not a key
    }
}
