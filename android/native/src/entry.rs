//! JNI 和 C 接口共用的进程级入口：唯一的主控端实例，以及输入事件的数字编码。
use crate::Core;
use anyhow::{Context, Result};
use std::sync::OnceLock;
use stream_proto::{InputEvent, MouseButton};

pub(crate) static CORE: OnceLock<Core> = OnceLock::new();

pub(crate) fn core() -> Result<&'static Core> {
    CORE.get().context("主控端尚未初始化")
}

pub(crate) fn input(kind: i32, a: i32, b: i32) -> Option<InputEvent> {
    Some(match kind {
        1 => InputEvent::MouseMove {
            x: a.try_into().ok()?,
            y: b.try_into().ok()?,
        },
        2 => InputEvent::MouseButton {
            button: MouseButton::from_u8(a.try_into().ok()?)?,
            down: b != 0,
        },
        3 => InputEvent::Wheel {
            dx: a.try_into().ok()?,
            dy: b.try_into().ok()?,
        },
        4 => InputEvent::Key {
            hid: a.try_into().ok()?,
            down: b != 0,
        },
        5 => InputEvent::ReleaseAll,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn input_uses_the_existing_wire_format() {
        assert_eq!(input(1, 65535, 0).unwrap().encode(), [1, 255, 255, 0, 0]);
        assert_eq!(input(3, -120, 120).unwrap().encode(), [3, 255, 136, 0, 120]);
        assert_eq!(input(4, 0xe3, 1).unwrap().encode(), [4, 0, 0xe3, 1, 0]);
        assert_eq!(input(5, 0, 0), Some(InputEvent::ReleaseAll));
        assert_eq!(input(2, 5, 1), None);
        assert_eq!(input(1, -1, 0), None);
    }
}
