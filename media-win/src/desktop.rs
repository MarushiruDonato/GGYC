//! 跟随当前接收键鼠输入的桌面。
//!
//! 平时输入桌面是 `Default`；锁屏、登录界面、UAC 确认框时系统切到安全桌面 `Winlogon`。
//! 线程只能往自己所在的桌面注入键鼠（`SendInput` 发到别的桌面会失败），所以注入线程要跟着切。
//! 只有 SYSTEM 身份（系统服务的代理进程）才打得开、切得进安全桌面；普通进程切不过去就保持原样。
//!
//! 切桌面是线程级的状态：只应在专用的 OS 线程上调用（键鼠注入线程、光标监视线程），
//! 不要在 Tokio 等线程池的工作线程上调用，否则池里的线程会被永久留在别的桌面上。
//! 线程退出时（线程局部变量析构）会切回线程原来的桌面并关掉打开的桌面句柄。

use std::{cell::RefCell, ffi::c_void, time::Duration, time::Instant};

use windows_sys::Win32::{
    Foundation::GENERIC_ALL,
    System::StationsAndDesktops::{
        CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop,
        UOI_NAME,
    },
    System::Threading::GetCurrentThreadId,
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
        let h = OpenInputDesktop(0, 0, windows_sys::Win32::System::StationsAndDesktops::DESKTOP_READOBJECTS);
        if h.is_null() {
            return String::new();
        }
        let name = desktop_name(h);
        CloseDesktop(h);
        name
    }
}

/// 当前输入桌面是否为普通用户可交互的 `Default` 桌面（锁屏、UAC、切换用户时为 false）。
pub fn is_default_input_desktop() -> bool {
    input_desktop_name().eq_ignore_ascii_case("Default")
}

struct ThreadDesktop {
    /// 当前线程切过去的桌面（句柄要一直开着）；没切过时为空
    handle: HDESK,
    /// 第一次切换前线程所在的桌面。`GetThreadDesktop` 拿到的句柄不用（也不能）关
    original: HDESK,
    name: String,
    checked: Option<Instant>,
}

impl ThreadDesktop {
    /// 切回线程原来的桌面，关掉自己打开的桌面句柄。返回句柄是否关成功（没切过时返回 true）。
    ///
    /// 线程还在用的桌面关不掉（`CloseDesktop` 会失败），所以要先切回去再关。
    fn restore(&mut self) -> bool {
        if self.handle.is_null() {
            return true;
        }
        unsafe {
            if !self.original.is_null() {
                SetThreadDesktop(self.original);
            }
            let closed = CloseDesktop(self.handle) != 0;
            self.handle = std::ptr::null_mut();
            self.name.clear();
            self.checked = None;
            closed
        }
    }
}

impl Drop for ThreadDesktop {
    fn drop(&mut self) {
        // 线程退出：不关的话每个退出的线程都漏一个桌面句柄
        self.restore();
    }
}

thread_local! {
    static CURRENT: RefCell<ThreadDesktop> = const {
        RefCell::new(ThreadDesktop {
            handle: std::ptr::null_mut(),
            original: std::ptr::null_mut(),
            name: String::new(),
            checked: None,
        })
    };
}

/// 把当前线程切回原来的桌面，关掉 [`follow_input_desktop`] 打开的句柄。返回句柄是否关成功。
/// 线程退出时会自动做，一般不用手动调用。
pub fn restore_thread_desktop() -> bool {
    CURRENT.with(|cur| cur.borrow_mut().restore())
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
            if cur.original.is_null() {
                cur.original = GetThreadDesktop(GetCurrentThreadId());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_exit_restores_and_closes_desktop() {
        // 新线程（没建过窗口）跟到输入桌面，再手动恢复：句柄要能关掉（线程退出时走的是同一段代码）
        std::thread::spawn(|| {
            let original = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
            let switched = follow_input_desktop(true);
            // 没有交互桌面（例如在服务里跑测试）时打不开输入桌面，什么都不会做
            assert!(restore_thread_desktop(), "CloseDesktop failed (switched={switched})");
            assert_eq!(unsafe { GetThreadDesktop(GetCurrentThreadId()) }, original);
            // 再恢复一次什么也不做
            assert!(restore_thread_desktop());
        })
        .join()
        .unwrap();
    }

    #[test]
    fn thread_exit_without_restore_does_not_panic() {
        std::thread::spawn(|| {
            follow_input_desktop(true);
        })
        .join()
        .unwrap();
    }
}
