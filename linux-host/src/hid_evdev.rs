//! USB HID Usage (`(page << 16) | id`) → Linux `evdev` keycode mapping.
//! Farwing `INPUT` frames send physical key HID usages on keyboard page `0x07`
//! and consumer page `0x0C`.

/// Map Farwing HID usage `(page << 16) | id` to Linux `input-event-codes.h` keycode.
pub fn hid_usage_to_evdev(usage: u32) -> Option<u32> {
    let page = usage >> 16;
    let id = usage & 0xFFFF;
    match page {
        0x07 => match id {
            0x04 => Some(30),  // A
            0x05 => Some(48),  // B
            0x06 => Some(46),  // C
            0x07 => Some(32),  // D
            0x08 => Some(18),  // E
            0x09 => Some(33),  // F
            0x0A => Some(34),  // G
            0x0B => Some(35),  // H
            0x0C => Some(23),  // I
            0x0D => Some(36),  // J
            0x0E => Some(37),  // K
            0x0F => Some(38),  // L
            0x10 => Some(50),  // M
            0x11 => Some(49),  // N
            0x12 => Some(24),  // O
            0x13 => Some(25),  // P
            0x14 => Some(16),  // Q
            0x15 => Some(19),  // R
            0x16 => Some(31),  // S
            0x17 => Some(20),  // T
            0x18 => Some(22),  // U
            0x19 => Some(47),  // V
            0x1A => Some(17),  // W
            0x1B => Some(45),  // X
            0x1C => Some(21),  // Y
            0x1D => Some(44),  // Z
            0x1E => Some(2),   // 1
            0x1F => Some(3),   // 2
            0x20 => Some(4),   // 3
            0x21 => Some(5),   // 4
            0x22 => Some(6),   // 5
            0x23 => Some(7),   // 6
            0x24 => Some(8),   // 7
            0x25 => Some(9),   // 8
            0x26 => Some(10),  // 9
            0x27 => Some(11),  // 0
            0x28 => Some(28),  // Enter
            0x29 => Some(1),   // Esc
            0x2A => Some(14),  // Backspace
            0x2B => Some(15),  // Tab
            0x2C => Some(57),  // Space
            0x2D => Some(12),  // Minus
            0x2E => Some(13),  // Equal
            0x2F => Some(26),  // LeftBrace
            0x30 => Some(27),  // RightBrace
            0x31 => Some(43),  // Backslash
            0x32 => Some(43),  // Non-US Hash
            0x33 => Some(39),  // Semicolon
            0x34 => Some(40),  // Apostrophe
            0x35 => Some(41),  // Grave
            0x36 => Some(51),  // Comma
            0x37 => Some(52),  // Dot
            0x38 => Some(53),  // Slash
            0x39 => Some(58),  // CapsLock
            0x3A => Some(59),  // F1
            0x3B => Some(60),  // F2
            0x3C => Some(61),  // F3
            0x3D => Some(62),  // F4
            0x3E => Some(63),  // F5
            0x3F => Some(64),  // F6
            0x40 => Some(65),  // F7
            0x41 => Some(66),  // F8
            0x42 => Some(67),  // F9
            0x43 => Some(68),  // F10
            0x44 => Some(87),  // F11
            0x45 => Some(88),  // F12
            0x46 => Some(99),  // SysRq / PrintScreen
            0x47 => Some(70),  // ScrollLock
            0x48 => Some(119), // Pause
            0x49 => Some(110), // Insert
            0x4A => Some(102), // Home
            0x4B => Some(104), // PageUp
            0x4C => Some(111), // Delete
            0x4D => Some(107), // End
            0x4E => Some(109), // PageDown
            0x4F => Some(106), // Right
            0x50 => Some(105), // Left
            0x51 => Some(108), // Down
            0x52 => Some(103), // Up
            0x53 => Some(69),  // NumLock
            0x54 => Some(98),  // KPSlash
            0x55 => Some(55),  // KPAsterisk
            0x56 => Some(74),  // KPMinus
            0x57 => Some(78),  // KPPlus
            0x58 => Some(96),  // KPEnter
            0x59 => Some(79),  // KP1
            0x5A => Some(80),  // KP2
            0x5B => Some(81),  // KP3
            0x5C => Some(75),  // KP4
            0x5D => Some(76),  // KP5
            0x5E => Some(77),  // KP6
            0x5F => Some(71),  // KP7
            0x60 => Some(72),  // KP8
            0x61 => Some(73),  // KP9
            0x62 => Some(82),  // KP0
            0x63 => Some(83),  // KPDot
            0x64 => Some(86),  // 102ND
            0x65 => Some(127), // Compose / Menu
            0x67 => Some(117), // KPEqual
            0x68 => Some(183), // F13
            0x69 => Some(184), // F14
            0x6A => Some(185), // F15
            0x6B => Some(186), // F16
            0x6C => Some(187), // F17
            0x6D => Some(188), // F18
            0x6E => Some(189), // F19
            0x6F => Some(190), // F20
            0x70 => Some(191), // F21
            0x71 => Some(192), // F22
            0x72 => Some(193), // F23
            0x73 => Some(194), // F24
            0xE0 => Some(29),  // LeftCtrl
            0xE1 => Some(42),  // LeftShift
            0xE2 => Some(56),  // LeftAlt
            0xE3 => Some(125), // LeftMeta (Super)
            0xE4 => Some(97),  // RightCtrl
            0xE5 => Some(54),  // RightShift
            0xE6 => Some(100), // RightAlt
            0xE7 => Some(126), // RightMeta (Super)
            _ => None,
        },
        0x0C => match id {
            0xB5 => Some(163), // NextSong
            0xB6 => Some(165), // PreviousSong
            0xB7 => Some(166), // StopCD
            0xCD => Some(164), // PlayPause
            0xE2 => Some(113), // Mute
            0xE9 => Some(115), // VolumeUp
            0xEA => Some(114), // VolumeDown
            _ => None,
        },
        _ => None,
    }
}

/// Map Farwing mouse button mask (`1=Left, 2=Right, 16=Middle, 32=X1, 64=X2`)
/// to Linux `BTN_*` evdev button code.
pub fn mouse_button_to_evdev(mask: u32) -> Option<u32> {
    match mask {
        1 => Some(0x110),  // BTN_LEFT
        2 => Some(0x111),  // BTN_RIGHT
        16 => Some(0x112), // BTN_MIDDLE
        32 => Some(0x113), // BTN_SIDE
        64 => Some(0x114), // BTN_EXTRA
        _ => None,
    }
}
