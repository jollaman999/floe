//! Windows virtual-key and scan codes to Linux evdev keycodes.
//!
//! The scan code (physical key) is used first so the client applies its own layout;
//! the virtual key is the fallback for input that carries no scan code.

pub const VK_SCROLL: u32 = 0x91;
pub const VK_ESCAPE: u32 = 0x1B;
pub const VK_HANGUL: u32 = 0x15;
pub const VK_HANJA: u32 = 0x19;

pub const KEY_HANGEUL: u32 = 122;
pub const KEY_HANJA: u32 = 123;

/// Shift that keyboards insert around extended keys while Num Lock is on
/// (E0 2A). E0 36 is not one: the low-level hook reports the right Shift key
/// itself with the extended flag.
pub fn is_fake_shift(scan: u32, extended: bool) -> bool {
    extended && scan == 0x2A
}

/// Linux evdev keycode for a key event seen by the low-level keyboard hook.
pub fn to_evdev(vk: u32, scan: u32, extended: bool) -> Option<u32> {
    if let Some(code) = from_vk_override(vk) {
        return Some(code);
    }
    if scan != 0
        && let Some(code) = from_scan(scan, extended)
    {
        return Some(code);
    }
    from_vk(vk, extended)
}

/// Keys whose scan code is ambiguous or layout specific.
fn from_vk_override(vk: u32) -> Option<u32> {
    Some(match vk {
        VK_HANGUL => KEY_HANGEUL,
        VK_HANJA => KEY_HANJA,
        0x13 => 119, // VK_PAUSE: reported with the Num Lock scan code 0x45
        0x90 => 69,  // VK_NUMLOCK
        0x2C => 99,  // VK_SNAPSHOT
        _ => return None,
    })
}

/// Set 1 scan codes. Non-extended codes up to 0x53 equal the evdev codes.
fn from_scan(scan: u32, extended: bool) -> Option<u32> {
    if !extended {
        return Some(match scan {
            0x01..=0x53 => scan,
            0x56 => 86, // KEY_102ND
            0x57 => 87, // KEY_F11
            0x58 => 88, // KEY_F12
            _ => return None,
        });
    }
    Some(match scan {
        0x10 => 165, // KEY_PREVIOUSSONG
        0x19 => 163, // KEY_NEXTSONG
        0x1C => 96,  // KEY_KPENTER
        0x1D => 97,  // KEY_RIGHTCTRL
        0x20 => 113, // KEY_MUTE
        0x22 => 164, // KEY_PLAYPAUSE
        0x24 => 166, // KEY_STOPCD
        0x2E => 114, // KEY_VOLUMEDOWN
        0x30 => 115, // KEY_VOLUMEUP
        0x35 => 98,  // KEY_KPSLASH
        0x36 => 54,  // KEY_RIGHTSHIFT, reported extended by the low-level hook
        0x37 => 99,  // KEY_SYSRQ
        0x38 => 100, // KEY_RIGHTALT
        0x47 => 102, // KEY_HOME
        0x48 => 103, // KEY_UP
        0x49 => 104, // KEY_PAGEUP
        0x4B => 105, // KEY_LEFT
        0x4D => 106, // KEY_RIGHT
        0x4F => 107, // KEY_END
        0x50 => 108, // KEY_DOWN
        0x51 => 109, // KEY_PAGEDOWN
        0x52 => 110, // KEY_INSERT
        0x53 => 111, // KEY_DELETE
        0x5B => 125, // KEY_LEFTMETA
        0x5C => 126, // KEY_RIGHTMETA
        0x5D => 127, // KEY_COMPOSE
        _ => return None,
    })
}

/// Virtual keys of a US layout.
fn from_vk(vk: u32, extended: bool) -> Option<u32> {
    const LETTERS: [u32; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17,
        45, 21, 44,
    ];
    const DIGITS: [u32; 10] = [11, 2, 3, 4, 5, 6, 7, 8, 9, 10];
    const KEYPAD: [u32; 10] = [82, 79, 80, 81, 75, 76, 77, 71, 72, 73];
    const F1_TO_F12: [u32; 12] = [59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88];
    Some(match vk {
        0x41..=0x5A => LETTERS[(vk - 0x41) as usize],
        0x30..=0x39 => DIGITS[(vk - 0x30) as usize],
        0x60..=0x69 => KEYPAD[(vk - 0x60) as usize],
        0x70..=0x7B => F1_TO_F12[(vk - 0x70) as usize],
        0x08 => 14, // VK_BACK
        0x09 => 15, // VK_TAB
        0x0D if extended => 96,
        0x0D => 28,  // VK_RETURN
        0x10 => 42,  // VK_SHIFT
        0x11 => 29,  // VK_CONTROL
        0x12 => 56,  // VK_MENU
        0x14 => 58,  // VK_CAPITAL
        0x1B => 1,   // VK_ESCAPE
        0x20 => 57,  // VK_SPACE
        0x21 => 104, // VK_PRIOR
        0x22 => 109, // VK_NEXT
        0x23 => 107, // VK_END
        0x24 => 102, // VK_HOME
        0x25 => 105, // VK_LEFT
        0x26 => 103, // VK_UP
        0x27 => 106, // VK_RIGHT
        0x28 => 108, // VK_DOWN
        0x2D => 110, // VK_INSERT
        0x2E => 111, // VK_DELETE
        0x5B => 125, // VK_LWIN
        0x5C => 126, // VK_RWIN
        0x5D => 127, // VK_APPS
        0x6A => 55,  // VK_MULTIPLY
        0x6B => 78,  // VK_ADD
        0x6D => 74,  // VK_SUBTRACT
        0x6E => 83,  // VK_DECIMAL
        0x6F => 98,  // VK_DIVIDE
        VK_SCROLL => 70,
        0xA0 => 42,  // VK_LSHIFT
        0xA1 => 54,  // VK_RSHIFT
        0xA2 => 29,  // VK_LCONTROL
        0xA3 => 97,  // VK_RCONTROL
        0xA4 => 56,  // VK_LMENU
        0xA5 => 100, // VK_RMENU
        0xAD => 113, // VK_VOLUME_MUTE
        0xAE => 114, // VK_VOLUME_DOWN
        0xAF => 115, // VK_VOLUME_UP
        0xB0 => 163, // VK_MEDIA_NEXT_TRACK
        0xB1 => 165, // VK_MEDIA_PREV_TRACK
        0xB2 => 166, // VK_MEDIA_STOP
        0xB3 => 164, // VK_MEDIA_PLAY_PAUSE
        0xBA => 39,  // VK_OEM_1 ;
        0xBB => 13,  // VK_OEM_PLUS =
        0xBC => 51,  // VK_OEM_COMMA
        0xBD => 12,  // VK_OEM_MINUS
        0xBE => 52,  // VK_OEM_PERIOD
        0xBF => 53,  // VK_OEM_2 /
        0xC0 => 41,  // VK_OEM_3 `
        0xDB => 26,  // VK_OEM_4 [
        0xDC => 43,  // VK_OEM_5 backslash
        0xDD => 27,  // VK_OEM_6 ]
        0xDE => 40,  // VK_OEM_7 '
        0xE2 => 86,  // VK_OEM_102
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (vk, scan, extended, evdev) as a US keyboard reports them to the hook.
    const US: &[(u32, u32, bool, u32)] = &[
        (0x1B, 0x01, false, 1),  // Esc
        (0x31, 0x02, false, 2),  // 1
        (0x39, 0x0A, false, 10), // 9
        (0x30, 0x0B, false, 11), // 0
        (0xBD, 0x0C, false, 12), // -
        (0xBB, 0x0D, false, 13), // =
        (0x08, 0x0E, false, 14), // Backspace
        (0x09, 0x0F, false, 15), // Tab
        (0x51, 0x10, false, 16), // Q
        (0x57, 0x11, false, 17), // W
        (0x45, 0x12, false, 18), // E
        (0x50, 0x19, false, 25), // P
        (0xDB, 0x1A, false, 26), // [
        (0xDD, 0x1B, false, 27), // ]
        (0x0D, 0x1C, false, 28), // Enter
        (0xA2, 0x1D, false, 29), // Left Ctrl
        (0x41, 0x1E, false, 30), // A
        (0x53, 0x1F, false, 31), // S
        (0x4C, 0x26, false, 38), // L
        (0xBA, 0x27, false, 39), // ;
        (0xDE, 0x28, false, 40), // '
        (0xC0, 0x29, false, 41), // `
        (0xA0, 0x2A, false, 42), // Left Shift
        (0xDC, 0x2B, false, 43), // backslash
        (0x5A, 0x2C, false, 44), // Z
        (0x4D, 0x32, false, 50), // M
        (0xBC, 0x33, false, 51), // ,
        (0xBE, 0x34, false, 52), // .
        (0xBF, 0x35, false, 53), // /
        (0xA1, 0x36, false, 54), // Right Shift
        (0x6A, 0x37, false, 55), // keypad *
        (0xA4, 0x38, false, 56), // Left Alt
        (0x20, 0x39, false, 57), // Space
        (0x14, 0x3A, false, 58), // Caps Lock
        (0x70, 0x3B, false, 59), // F1
        (0x79, 0x44, false, 68), // F10
        (0x7A, 0x57, false, 87), // F11
        (0x7B, 0x58, false, 88), // F12
        (0x91, 0x46, false, 70), // Scroll Lock
        (0x67, 0x47, false, 71), // keypad 7
        (0x6D, 0x4A, false, 74), // keypad -
        (0x6B, 0x4E, false, 78), // keypad +
        (0x60, 0x52, false, 82), // keypad 0
        (0x6E, 0x53, false, 83), // keypad .
        (0xE2, 0x56, false, 86), // 102nd key
        (0x0D, 0x1C, true, 96),  // keypad Enter
        (0xA3, 0x1D, true, 97),  // Right Ctrl
        (0x6F, 0x35, true, 98),  // keypad /
        (0xA5, 0x38, true, 100), // Right Alt
        (0x24, 0x47, true, 102), // Home
        (0x26, 0x48, true, 103), // Up
        (0x21, 0x49, true, 104), // Page Up
        (0x25, 0x4B, true, 105), // Left
        (0x27, 0x4D, true, 106), // Right
        (0x23, 0x4F, true, 107), // End
        (0x28, 0x50, true, 108), // Down
        (0x22, 0x51, true, 109), // Page Down
        (0x2D, 0x52, true, 110), // Insert
        (0x2E, 0x53, true, 111), // Delete
        (0x5B, 0x5B, true, 125), // Left Win
        (0x5C, 0x5C, true, 126), // Right Win
        (0x5D, 0x5D, true, 127), // Menu
        (0xAD, 0x20, true, 113), // Mute
        (0xAE, 0x2E, true, 114), // Volume down
        (0xAF, 0x30, true, 115), // Volume up
        (0xB3, 0x22, true, 164), // Play/Pause
    ];

    #[test]
    fn scan_codes_and_virtual_keys_agree() {
        for &(vk, scan, ext, want) in US {
            assert_eq!(
                to_evdev(vk, scan, ext),
                Some(want),
                "scan {scan:#x} ext {ext}"
            );
            assert_eq!(from_vk(vk, ext), Some(want), "vk {vk:#x} ext {ext}");
        }
    }

    #[test]
    fn virtual_key_only_input_is_mapped() {
        assert_eq!(to_evdev(0x41, 0, false), Some(30)); // A
        assert_eq!(to_evdev(0x5A, 0, false), Some(44)); // Z
        assert_eq!(to_evdev(0x30, 0, false), Some(11)); // 0
        assert_eq!(to_evdev(0x26, 0, false), Some(103)); // Up
        assert_eq!(to_evdev(0x7B, 0, false), Some(88)); // F12
        assert_eq!(to_evdev(0x0D, 0, true), Some(96)); // keypad Enter
    }

    #[test]
    fn all_letters_and_function_keys() {
        let letters: Vec<u32> = (0x41..=0x5A)
            .map(|vk| from_vk(vk, false).unwrap())
            .collect();
        let mut sorted = letters.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 26);
        let fkeys: Vec<u32> = (0x70..=0x7B)
            .map(|vk| from_vk(vk, false).unwrap())
            .collect();
        assert_eq!(fkeys, [59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88]);
    }

    #[test]
    fn korean_keys() {
        // Dedicated Han/Eng and Hanja keys.
        assert_eq!(to_evdev(VK_HANGUL, 0x72, false), Some(KEY_HANGEUL));
        assert_eq!(to_evdev(VK_HANJA, 0x71, false), Some(KEY_HANJA));
        // Right Alt and Right Ctrl acting as Han/Eng and Hanja on a Korean layout.
        assert_eq!(to_evdev(VK_HANGUL, 0x38, true), Some(KEY_HANGEUL));
        assert_eq!(to_evdev(VK_HANJA, 0x1D, true), Some(KEY_HANJA));
    }

    #[test]
    fn pause_num_lock_and_print_screen() {
        assert_eq!(to_evdev(0x13, 0x45, false), Some(119));
        assert_eq!(to_evdev(0x90, 0x45, true), Some(69));
        assert_eq!(to_evdev(0x2C, 0x37, true), Some(99));
    }

    #[test]
    fn fake_shift_and_unknown_keys() {
        assert!(is_fake_shift(0x2A, true));
        assert!(!is_fake_shift(0x2A, false));
        // The right Shift key comes with the extended flag from the hook.
        assert!(!is_fake_shift(0x36, true));
        assert_eq!(to_evdev(0xA1, 0x36, true), Some(54));
        assert_eq!(to_evdev(0xA1, 0x36, false), Some(54));
        assert_eq!(to_evdev(0xA0, 0x2A, false), Some(42));
        assert_eq!(to_evdev(0xFF, 0x7E, true), None);
        assert_eq!(to_evdev(0xFF, 0, false), None);
    }
}
