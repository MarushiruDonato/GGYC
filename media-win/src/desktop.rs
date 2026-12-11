//! 跟随当前接收键鼠输入的桌面。
//!
//! 平时输入桌面是 `Default`；锁屏、登录界面、UAC 确认框时系统切到安全桌面 `Winlogon`。
//! 线程只能往自己所在的桌面注入键鼠（`SendInput` 发到别的桌面会失败），所以注入线程要跟着切。
//! 只有 SYSTEM 身份（系统服务的代理进程）才打得开、切得进安全桌面；普通进程切不过去就保持原样。

use std::{cell::RefCell, ffi::c_void, time::Duration, time::Instant};

use windows_sys::Win32::{
    Foundation::GENERIC_ALL,
    System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop, UOI_NAME,
    },
};

/// 两次检查输入桌面的最短间隔（注入很频繁，不用每次都查）。
const CHECK_INTERVAL: Duration = Duration::from_millis(100);

fn desktop_name(h: HDESK) -> String {
    let mut buf = [0u16; 128];
    let mut need = 0u32;
    unsafe {
        GetUserObjectInformationW(h as _, UOI_NAME, buf.as_mut_ptr() as *mut c_void, (buf.len() * 2) as u32, &mut need);
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    String::from_utf16_lossy(&buf[..len])
}

/// 当前输入桌面的名字；打不开（普通进程在安全桌面时）返回空串。
pub fn input_desktop_name() -> String {
    unsafe {
        let h = OpenInputDesktop(0, 0, GENERIC_ALL);
        if h.is_null() {
            return String::new();
        }
        let name = desktop_name(h);
        CloseDesktop(h);
        name
    }
}

struct ThreadDesktop {
    /// 当前线程切过去的桌面（句柄要一直开着）
    handle: HDESK,
    name: String,
    checked: Option<Instant>,
}

thread_local! {
    static CURRENT: RefCell<ThreadDesktop> =
        const { RefCell::new(ThreadDesktop { handle: std::ptr::null_mut(), name: String::new(), checked: None }) };
}

/// 把当前线程切到输入桌面（和上次一样就不动）。距上次检查不到 100 ms 时什么都不做，`force` 时总是检查。
/// 返回是否切换了桌面。
pub fn follow_input_desktop(force: bool) -> bool {
    CURRENT.with(|cur| {
        let mut cur = cur.borrow_mut();
        if !force && cur.checked.is_some_and(|t| t.elapsed() < CHECK_INTERVAL) {
            return false;
        }
        cur.checked = Some(Instant::now());
        unsafe {
            let h = OpenInputDesktop(0, 0, GENERIC_ALL);
            if h.is_null() {
                return false;
            }
            let name = desktop_name(h);
            if name == cur.name {
                CloseDesktop(h);
                return false;
            }
            if SetThreadDesktop(h) == 0 {
                // 线程建过窗口或钩子时切不过去；普通权限进程也打不开安全桌面，走不到这里
                CloseDesktop(h);
                return false;
            }
            if !cur.handle.is_null() {
                CloseDesktop(cur.handle);
            }
            cur.handle = h;
            cur.name = name;
            true
        }
    })
}
