//! 相对鼠标模式要占用的两样东西：Raw Input 鼠标注册全进程只有一份，光标裁剪全系统只有一份。
//! 每个会话窗口有自己的线程，切窗时新窗口可能先占用、旧窗口后释放，所以记着现在归谁，只有占用者能释放。

use std::io;

use parking_lot::Mutex;
use windows_sys::Win32::Foundation::{HWND, RECT};

pub(super) use os::cursor_pos;

/// 占用着鼠标的窗口，0 表示没有。调用系统接口时一直拿着锁，两个窗口的占用和释放不会交错。
static OWNER: Mutex<usize> = Mutex::new(0);

/// 让 `hwnd` 收 Raw Input，并把光标限制在 `clip` 里。已经占用时只更新 `clip`。失败时全部撤销。
pub(super) fn grab(hwnd: HWND, clip: &RECT) -> io::Result<()> {
    let mut owner = OWNER.lock();
    let registered = if *owner == hwnd as usize { Ok(()) } else { os::register(hwnd) };
    let result = registered.and_then(|()| os::clip(clip));
    *owner = if result.is_ok() {
        hwnd as usize
    } else {
        os::release();
        0
    };
    result
}

/// 已经被别的窗口占用时什么都不做。
pub(super) fn release(hwnd: HWND) {
    let mut owner = OWNER.lock();
    if *owner == hwnd as usize {
        os::release();
        *owner = 0;
    }
}

#[cfg(not(test))]
mod os {
    use std::{io, ptr::{null, null_mut}};

    use windows_sys::Win32::{
        Foundation::{HWND, POINT, RECT},
        UI::{
            Input::{RAWINPUTDEVICE, RIDEV_REMOVE, RegisterRawInputDevices},
            WindowsAndMessaging::{ClipCursor, GetCursorPos},
        },
    };

    fn set_raw_mouse(flags: u32, target: HWND) -> io::Result<()> {
        let rid = RAWINPUTDEVICE { usUsagePage: 0x01, usUsage: 0x02, dwFlags: flags, hwndTarget: target };
        match unsafe { RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    pub(in super::super) fn cursor_pos() -> Option<POINT> {
        let mut pt = POINT { x: 0, y: 0 };
        (unsafe { GetCursorPos(&mut pt) } != 0).then_some(pt)
    }

    pub(super) fn register(hwnd: HWND) -> io::Result<()> {
        set_raw_mouse(0, hwnd)
    }

    pub(super) fn clip(rect: &RECT) -> io::Result<()> {
        match unsafe { ClipCursor(rect) } {
            0 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        }
    }

    pub(super) fn release() {
        let _ = set_raw_mouse(RIDEV_REMOVE, null_mut());
        unsafe { ClipCursor(null()) };
    }
}

/// 测试里不碰用户的真实鼠标，只记下会调用什么。
#[cfg(test)]
pub(super) mod os {
    use std::io;

    use parking_lot::Mutex;
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};

    pub(in super::super) struct FakeMouse {
        pub cursor: (i32, i32),
        pub raw_target: usize,
        pub clipped: bool,
        pub refuse_clip: bool,
    }

    pub(in super::super) static MOUSE: Mutex<FakeMouse> =
        Mutex::new(FakeMouse { cursor: (0, 0), raw_target: 0, clipped: false, refuse_clip: false });

    pub(in super::super) fn cursor_pos() -> Option<POINT> {
        let (x, y) = MOUSE.lock().cursor;
        Some(POINT { x, y })
    }

    pub(super) fn register(hwnd: HWND) -> io::Result<()> {
        MOUSE.lock().raw_target = hwnd as usize;
        Ok(())
    }

    pub(super) fn clip(rect: &RECT) -> io::Result<()> {
        let mut mouse = MOUSE.lock();
        if mouse.refuse_clip {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        mouse.cursor = (rect.left, rect.top);
        mouse.clipped = true;
        Ok(())
    }

    pub(super) fn release() {
        let mut mouse = MOUSE.lock();
        (mouse.raw_target, mouse.clipped) = (0, false);
    }
}
