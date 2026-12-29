//! 键鼠输入事件：控制端采集，主机端注入。
//!
//! 走一条独立的可靠单向 QUIC 流（首字节为 [`STREAM_TAG_INPUT`]），之后每个事件固定 5 字节。
//! 用可靠有序流而不是数据报：按键抬起丢了会卡键，点击必须排在它之前的移动之后。
//!
//! 键盘用 USB HID 键码（键盘页 0x07）表示物理按键，与两端系统和键盘布局无关：
//! Mac 的 Command 是 HID 的 GUI 键，到 Windows 自然就是 Win 键。
//! 输入法已经上屏的文字用独立的 Unicode 标量表示，只有主机声明支持时才发送。

use anyhow::{Result, bail};

/// 单向流的首字节：标明这条流承载键鼠输入。
pub const STREAM_TAG_INPUT: u8 = 0x01;
pub const INPUT_EVENT_LEN: usize = 5;

const KIND_MOUSE_MOVE: u8 = 1;
const KIND_MOUSE_BUTTON: u8 = 2;
const KIND_WHEEL: u8 = 3;
const KIND_KEY: u8 = 4;
const KIND_RELEASE_ALL: u8 = 5;
const KIND_TEXT: u8 = 6;
const KIND_MOUSE_MOVE_REL: u8 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
    Back = 3,
    Forward = 4,
}

impl MouseButton {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            3 => Some(Self::Back),
            4 => Some(Self::Forward),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// 光标在视频画面内的位置，两个方向都归一化到 0..=65535（含黑边的整幅画面）。
    MouseMove { x: u16, y: u16 },
    /// 鼠标相对位移（像素/设备原始增量），用于 3D 游戏视角控制。
    MouseMoveRel { dx: i16, dy: i16 },
    MouseButton { button: MouseButton, down: bool },
    /// 滚轮，单位是 1/120 格（Windows 的 WHEEL_DELTA）。dy 为正表示向上滚，dx 为正表示向右滚。
    Wheel { dx: i16, dy: i16 },
    /// USB HID 键盘页键码。
    Key { hid: u16, down: bool },
    /// 输入法提交的一个字符。快捷键、回车和退格等仍走 Key。
    Text(char),
    /// 抬起所有按下的键和鼠标键（控制端失去焦点或关闭控制时发送）。
    ReleaseAll,
}

impl InputEvent {
    pub fn encode(self) -> [u8; INPUT_EVENT_LEN] {
        match self {
            Self::MouseMove { x, y } => {
                let (x, y) = (x.to_be_bytes(), y.to_be_bytes());
                [KIND_MOUSE_MOVE, x[0], x[1], y[0], y[1]]
            }
            Self::MouseMoveRel { dx, dy } => {
                let (x, y) = (dx.to_be_bytes(), dy.to_be_bytes());
                [KIND_MOUSE_MOVE_REL, x[0], x[1], y[0], y[1]]
            }
            Self::MouseButton { button, down } => {
                [KIND_MOUSE_BUTTON, button as u8, u8::from(down), 0, 0]
            }
            Self::Wheel { dx, dy } => {
                let (x, y) = (dx.to_be_bytes(), dy.to_be_bytes());
                [KIND_WHEEL, x[0], x[1], y[0], y[1]]
            }
            Self::Key { hid, down } => {
                let h = hid.to_be_bytes();
                [KIND_KEY, h[0], h[1], u8::from(down), 0]
            }
            Self::ReleaseAll => [KIND_RELEASE_ALL, 0, 0, 0, 0],
            Self::Text(c) => {
                let [a, b, c, d] = (c as u32).to_be_bytes();
                [KIND_TEXT, a, b, c, d]
            }
        }
    }

    pub fn decode(b: &[u8; INPUT_EVENT_LEN]) -> Result<Self> {
        Ok(match b[0] {
            KIND_MOUSE_MOVE => Self::MouseMove {
                x: u16::from_be_bytes([b[1], b[2]]),
                y: u16::from_be_bytes([b[3], b[4]]),
            },
            KIND_MOUSE_MOVE_REL => Self::MouseMoveRel {
                dx: i16::from_be_bytes([b[1], b[2]]),
                dy: i16::from_be_bytes([b[3], b[4]]),
            },
            KIND_MOUSE_BUTTON => Self::MouseButton {
                button: MouseButton::from_u8(b[1])
                    .ok_or_else(|| anyhow::anyhow!("未知鼠标键: {}", b[1]))?,
                down: b[2] != 0,
            },
            KIND_WHEEL => Self::Wheel {
                dx: i16::from_be_bytes([b[1], b[2]]),
                dy: i16::from_be_bytes([b[3], b[4]]),
            },
            KIND_KEY => Self::Key {
                hid: u16::from_be_bytes([b[1], b[2]]),
                down: b[3] != 0,
            },
            KIND_RELEASE_ALL => Self::ReleaseAll,
            KIND_TEXT => {
                let scalar = u32::from_be_bytes([b[1], b[2], b[3], b[4]]);
                Self::Text(char::from_u32(scalar).filter(|c| !c.is_control())
                    .ok_or_else(|| anyhow::anyhow!("无效的输入法字符"))?)
            }
            other => bail!("未知输入事件类型: {other}"),
        })
    }
}

/// macOS 虚拟键码（`NSEvent.keyCode`，即 Carbon 的 `kVK_*`）→ USB HID 键码。
pub fn mac_keycode_to_hid(keycode: u16) -> Option<u16> {
    Some(match keycode {
        0x00 => 0x04, // A
        0x01 => 0x16, // S
        0x02 => 0x07, // D
        0x03 => 0x09, // F
        0x04 => 0x0B, // H
        0x05 => 0x0A, // G
        0x06 => 0x1D, // Z
        0x07 => 0x1B, // X
        0x08 => 0x06, // C
        0x09 => 0x19, // V
        0x0A => 0x64, // ISO 键盘多出的那个键
        0x0B => 0x05, // B
        0x0C => 0x14, // Q
        0x0D => 0x1A, // W
        0x0E => 0x08, // E
        0x0F => 0x15, // R
        0x10 => 0x1C, // Y
        0x11 => 0x17, // T
        0x12 => 0x1E, // 1
        0x13 => 0x1F, // 2
        0x14 => 0x20, // 3
        0x15 => 0x21, // 4
        0x16 => 0x23, // 6
        0x17 => 0x22, // 5
        0x18 => 0x2E, // 等号
        0x19 => 0x26, // 9
        0x1A => 0x24, // 7
        0x1B => 0x2D, // 减号
        0x1C => 0x25, // 8
        0x1D => 0x27, // 0
        0x1E => 0x30, // 右方括号
        0x1F => 0x12, // O
        0x20 => 0x18, // U
        0x21 => 0x2F, // 左方括号
        0x22 => 0x0C, // I
        0x23 => 0x13, // P
        0x24 => 0x28, // Return
        0x25 => 0x0F, // L
        0x26 => 0x0D, // J
        0x27 => 0x34, // 单引号
        0x28 => 0x0E, // K
        0x29 => 0x33, // 分号
        0x2A => 0x31, // 反斜杠
        0x2B => 0x36, // 逗号
        0x2C => 0x38, // 斜杠
        0x2D => 0x11, // N
        0x2E => 0x10, // M
        0x2F => 0x37, // 句号
        0x30 => 0x2B, // Tab
        0x31 => 0x2C, // Space
        0x32 => 0x35, // 反引号
        0x33 => 0x2A, // Delete（即退格）
        0x35 => 0x29, // Escape
        0x36 => 0xE7, // 右 Command → 右 GUI
        0x37 => 0xE3, // 左 Command → 左 GUI
        0x38 => 0xE1, // 左 Shift
        0x39 => 0x39, // Caps Lock
        0x3A => 0xE2, // 左 Option → 左 Alt
        0x3B => 0xE0, // 左 Control
        0x3C => 0xE5, // 右 Shift
        0x3D => 0xE6, // 右 Option → 右 Alt
        0x3E => 0xE4, // 右 Control
        0x40 => 0x6C, // F17
        0x41 => 0x63, // 小键盘 .
        0x43 => 0x55, // 小键盘 *
        0x45 => 0x57, // 小键盘 +
        0x47 => 0x53, // 小键盘 Clear → Num Lock
        0x4B => 0x54, // 小键盘 /
        0x4C => 0x58, // 小键盘 Enter
        0x4E => 0x56, // 小键盘 -
        0x4F => 0x6D, // F18
        0x50 => 0x6E, // F19
        0x51 => 0x67, // 小键盘 =
        0x52 => 0x62, // 小键盘 0
        0x53 => 0x59, // 小键盘 1
        0x54 => 0x5A, // 小键盘 2
        0x55 => 0x5B, // 小键盘 3
        0x56 => 0x5C, // 小键盘 4
        0x57 => 0x5D, // 小键盘 5
        0x58 => 0x5E, // 小键盘 6
        0x59 => 0x5F, // 小键盘 7
        0x5A => 0x6F, // F20
        0x5B => 0x60, // 小键盘 8
        0x5C => 0x61, // 小键盘 9
        0x60 => 0x3E, // F5
        0x61 => 0x3F, // F6
        0x62 => 0x40, // F7
        0x63 => 0x3C, // F3
        0x64 => 0x41, // F8
        0x65 => 0x42, // F9
        0x67 => 0x44, // F11
        0x69 => 0x68, // F13
        0x6A => 0x6B, // F16
        0x6B => 0x69, // F14
        0x6D => 0x43, // F10
        0x6F => 0x45, // F12
        0x71 => 0x6A, // F15
        0x5D => 0x89, // 日文键盘 ¥
        0x5E => 0x87, // 日文键盘 _（ろ）
        0x5F => 0x85, // 日文键盘的小键盘逗号
        0x66 => 0x91, // 英数
        0x68 => 0x90, // かな
        0x72 => 0x49, // Help → Insert
        0x73 => 0x4A, // Home
        0x74 => 0x4B, // Page Up
        0x75 => 0x4C, // 向前删除（Delete）
        0x76 => 0x3D, // F4
        0x77 => 0x4D, // End
        0x78 => 0x3B, // F2
        0x79 => 0x4E, // Page Down
        0x7A => 0x3A, // F1
        0x7B => 0x50, // 左方向键
        0x7C => 0x4F, // 右方向键
        0x7D => 0x51, // 下方向键
        0x7E => 0x52, // 上方向键
        _ => return None,
    })
}

/// USB HID 键码 → Windows 扫描码（Set 1）与是否带 E0 扩展前缀。
pub fn hid_to_win_scancode(hid: u16) -> Option<(u16, bool)> {
    const LETTERS: [u16; 26] = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ];
    const KEYPAD_1_TO_0: [u16; 10] = [0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49, 0x52];
    const F13_TO_F24: [u16; 12] = [
        0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x76,
    ];
    let plain = |sc: u16| Some((sc, false));
    let ext = |sc: u16| Some((sc, true));
    match hid {
        0x04..=0x1D => plain(LETTERS[usize::from(hid - 0x04)]),
        0x1E..=0x27 => plain(hid - 0x1E + 0x02), // 1..9, 0
        0x28 => plain(0x1C),                     // Enter
        0x29 => plain(0x01),                     // Esc
        0x2A => plain(0x0E),                     // Backspace
        0x2B => plain(0x0F),                     // Tab
        0x2C => plain(0x39),                     // Space
        0x2D => plain(0x0C),                     // 减号
        0x2E => plain(0x0D),                     // 等号
        0x2F => plain(0x1A),                     // 左方括号
        0x30 => plain(0x1B),                     // 右方括号
        0x31 | 0x32 => plain(0x2B),              // 反斜杠
        0x33 => plain(0x27),                     // 分号
        0x34 => plain(0x28),                     // 单引号
        0x35 => plain(0x29),                     // 反引号
        0x36 => plain(0x33),                     // 逗号
        0x37 => plain(0x34),                     // 句号
        0x38 => plain(0x35),                     // 斜杠
        0x39 => plain(0x3A),                     // Caps Lock
        0x3A..=0x43 => plain(hid - 0x3A + 0x3B), // F1..F10
        0x44 => plain(0x57),                     // F11
        0x45 => plain(0x58),                     // F12
        0x46 => ext(0x37),                       // Print Screen
        0x47 => plain(0x46),                     // Scroll Lock
        // Pause。系统给它的扫描码和 Num Lock 一样，只是不带扩展标志
        0x48 => plain(0x45),
        0x49 => ext(0x52),                       // Insert
        0x4A => ext(0x47),                       // Home
        0x4B => ext(0x49),                       // Page Up
        0x4C => ext(0x53),                       // Delete
        0x4D => ext(0x4F),                       // End
        0x4E => ext(0x51),                       // Page Down
        0x4F => ext(0x4D),                       // 右方向键
        0x50 => ext(0x4B),                       // 左方向键
        0x51 => ext(0x50),                       // 下方向键
        0x52 => ext(0x48),                       // 上方向键
        0x53 => ext(0x45),                       // Num Lock
        0x54 => ext(0x35),                       // 小键盘 /
        0x55 => plain(0x37),                     // 小键盘 *
        0x56 => plain(0x4A),                     // 小键盘 -
        0x57 => plain(0x4E),                     // 小键盘 +
        0x58 => ext(0x1C),                       // 小键盘 Enter
        0x59..=0x62 => plain(KEYPAD_1_TO_0[usize::from(hid - 0x59)]),
        0x63 => plain(0x53),                     // 小键盘 .
        0x64 => plain(0x56),                     // ISO 多出的那个键
        0x65 => ext(0x5D),                       // 菜单键
        0x67 => plain(0x59),                     // 小键盘 =
        0x68..=0x73 => plain(F13_TO_F24[usize::from(hid - 0x68)]),
        0x85 => plain(0x7E),                     // 小键盘逗号（日文、巴西键盘）
        0x87 => plain(0x73),                     // ろ
        0x88 => plain(0x70),                     // かな/カタカナ
        0x89 => plain(0x7D),                     // ¥
        0x8A => plain(0x79),                     // 変換
        0x8B => plain(0x7B),                     // 無変換
        0x90 => plain(0x72),                     // 韩/英，Mac 的かな
        0x91 => plain(0x71),                     // 汉字，Mac 的英数
        0xE0 => plain(0x1D),                     // 左 Ctrl
        0xE1 => plain(0x2A),                     // 左 Shift
        0xE2 => plain(0x38),                     // 左 Alt
        0xE3 => ext(0x5B),                       // 左 Win
        0xE4 => ext(0x1D),                       // 右 Ctrl
        0xE5 => plain(0x36),                     // 右 Shift
        0xE6 => ext(0x38),                       // 右 Alt
        0xE7 => ext(0x5C),                       // 右 Win
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_roundtrip() {
        let events = [
            InputEvent::MouseMove { x: 0, y: 65535 },
            InputEvent::MouseMove { x: 12345, y: 54321 },
            InputEvent::MouseMoveRel { dx: 0, dy: 0 },
            InputEvent::MouseMoveRel { dx: -120, dy: 360 },
            InputEvent::MouseMoveRel { dx: i16::MIN, dy: i16::MAX },
            InputEvent::MouseButton { button: MouseButton::Forward, down: true },
            InputEvent::MouseButton { button: MouseButton::Left, down: false },
            InputEvent::Wheel { dx: -120, dy: 360 },
            InputEvent::Key { hid: 0xE3, down: true },
            InputEvent::Key { hid: 0x04, down: false },
            InputEvent::Text('汉'),
            InputEvent::Text('🦀'),
            InputEvent::Text('\u{301}'),
            InputEvent::ReleaseAll,
        ];
        for ev in events {
            assert_eq!(InputEvent::decode(&ev.encode()).unwrap(), ev);
        }
        assert!(InputEvent::decode(&[0, 0, 0, 0, 0]).is_err());
        assert!(InputEvent::decode(&[KIND_MOUSE_BUTTON, 9, 1, 0, 0]).is_err());
        assert_eq!(InputEvent::Text('🦀').encode(), [6, 0, 1, 0xf9, 0x80]);
        for scalar in [0u32, 0x0a, 0x1b, 0x7f, 0xd800, 0xdfff, 0x110000, u32::MAX] {
            let [a, b, c, d] = scalar.to_be_bytes();
            assert!(InputEvent::decode(&[KIND_TEXT, a, b, c, d]).is_err());
        }
    }

    #[test]
    fn pause_and_japanese_korean_keys_have_scancodes() {
        // Pause 和 Num Lock 扫描码相同，靠扩展标志区分
        assert_eq!(hid_to_win_scancode(0x48), Some((0x45, false)));
        assert_eq!(hid_to_win_scancode(0x53), Some((0x45, true)));
        for (hid, scan) in [
            (0x85, 0x7E), (0x87, 0x73), (0x88, 0x70), (0x89, 0x7D), (0x8A, 0x79), (0x8B, 0x7B),
            (0x90, 0x72), (0x91, 0x71),
        ] {
            assert_eq!(hid_to_win_scancode(hid), Some((scan, false)), "HID {hid:#x}");
        }
        // 不同的键不能撞到同一个扫描码（0x31 和 0x32 本来就是同一个位置的反斜杠）
        let mut seen = std::collections::HashSet::new();
        for hid in (0u16..=0xE7).filter(|&hid| hid != 0x32) {
            if let Some(scan) = hid_to_win_scancode(hid) {
                assert!(seen.insert(scan), "HID {hid:#x} {scan:?}");
            }
        }
        // Mac 的日文键盘
        for (keycode, hid) in [(0x5D, 0x89), (0x5E, 0x87), (0x5F, 0x85), (0x66, 0x91), (0x68, 0x90)] {
            assert_eq!(mac_keycode_to_hid(keycode), Some(hid), "Mac {keycode:#x}");
        }
    }

    #[test]
    fn command_maps_to_win_and_keys_are_unique() {
        // Mac Command → HID GUI → Windows Win 键
        assert_eq!(mac_keycode_to_hid(0x37).and_then(hid_to_win_scancode), Some((0x5B, true)));
        assert_eq!(mac_keycode_to_hid(0x36).and_then(hid_to_win_scancode), Some((0x5C, true)));
        // Option → Alt，A → A，方向键带扩展前缀
        assert_eq!(mac_keycode_to_hid(0x3A).and_then(hid_to_win_scancode), Some((0x38, false)));
        assert_eq!(mac_keycode_to_hid(0x00).and_then(hid_to_win_scancode), Some((0x1E, false)));
        assert_eq!(mac_keycode_to_hid(0x7E).and_then(hid_to_win_scancode), Some((0x48, true)));

        // 每个 Mac 键码都能落到 Windows 扫描码，且不同的键不会撞到同一个扫描码
        let mut seen = std::collections::HashMap::new();
        for kc in 0u16..0x80 {
            let Some(hid) = mac_keycode_to_hid(kc) else { continue };
            let sc = hid_to_win_scancode(hid)
                .unwrap_or_else(|| panic!("Mac 键码 {kc:#x} (HID {hid:#x}) 没有 Windows 扫描码"));
            if let Some(prev) = seen.insert(sc, kc) {
                panic!("Mac 键码 {prev:#x} 和 {kc:#x} 映射到同一个扫描码 {sc:?}");
            }
        }
        assert!(seen.len() > 100);
    }
}
