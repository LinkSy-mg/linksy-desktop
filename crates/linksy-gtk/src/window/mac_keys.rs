//! A Mac's keys by their place on the keyboard.

/// GTK gives macOS's own virtual key code: the same key's code as GTK gives it on Linux (evdev's
/// plus 8), which is what Linksy's messages are made from. 0 for a key with none.
pub fn linux_keycode(keycode: u32) -> u32 {
    /// Letters, digits and signs, then Return, Tab and Space: 0 to 50.
    const PLACES: [u32; 51] = [
        30, 31, 32, 33, 35, 34, 44, 45, 46, 47, 86, 48, 16, 17, 18, 19, 21, 20, 2, 3, 4, 5, 7, 6, 13, 10, 8, 12, 9, 11, 27, 24, 22, 26, 23, 25, 28, 38, 36, 40, 37, 39, 43, 51, 53, 49, 50, 52, 15, 57, 41,
    ];
    let evdev = match keycode {
        0..=50 => PLACES[keycode as usize],
        // Backspace, Escape
        51 => 14,
        53 => 1,
        // Command, Shift, Caps Lock, Option and Control, and those on the right
        54 => 126,
        55 => 125,
        56 => 42,
        57 => 58,
        58 => 56,
        59 => 29,
        60 => 54,
        61 => 100,
        62 => 97,
        // Forward Delete, Home, End, Page Up, Page Down
        117 => 111,
        115 => 102,
        119 => 107,
        116 => 104,
        121 => 109,
        // Left, right, down, up
        123 => 105,
        124 => 106,
        125 => 108,
        126 => 103,
        // F1 to F12
        122 => 59,
        120 => 60,
        99 => 61,
        118 => 62,
        96 => 63,
        97 => 64,
        98 => 65,
        100 => 66,
        101 => 67,
        109 => 68,
        103 => 87,
        111 => 88,
        _ => return 0,
    };
    evdev + 8
}

#[cfg(test)]
mod tests {
    use super::linux_keycode;

    #[test]
    fn a_macs_keys_are_told_by_their_place() {
        // A, Q, 1, Return, Space, Command, Left, F12
        for (mac, evdev) in [(0, 30), (12, 16), (18, 2), (36, 28), (49, 57), (55, 125), (123, 105), (111, 88)] {
            assert_eq!(linux_keycode(mac), evdev + 8, "{mac}");
        }
        assert_eq!(linux_keycode(200), 0);
    }
}
