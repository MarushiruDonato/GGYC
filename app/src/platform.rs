//! 桌面系统集成：开机自启、防止休眠、打开目录、系统托盘、临时连接确认框。

use std::path::Path;

use anyhow::Result;

#[cfg(target_os = "windows")]
mod imp {
    use std::{
        path::Path,
        ptr::{null, null_mut},
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        thread::JoinHandle,
    };

    use anyhow::{Context, Result, bail};
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState},
            Registry::{
                HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ, RegCloseKey, RegDeleteValueW,
                RegOpenKeyExW, RegSetValueExW,
            },
        },
        UI::{
            Shell::{
                NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
                Shell_NotifyIconW,
            },
            WindowsAndMessaging::*,
        },
    };

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const VALUE_NAME: &str = "GGYC";

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn set_auto_start(enabled: bool) -> Result<()> {
        let subkey = wide(RUN_KEY);
        let value_name = wide(VALUE_NAME);
        let mut hkey: HKEY = null_mut();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                0,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if status != 0 {
            bail!("打开注册表自启项失败（错误码 {status}）");
        }
        let res = if enabled {
            let exe = std::env::current_exe().context("获取当前程序路径失败")?;
            let cmd = format!("\"{}\"", exe.display());
            let data = wide(&cmd);
            let bytes = (data.len() * 2) as u32;
            let st = unsafe {
                RegSetValueExW(
                    hkey,
                    value_name.as_ptr(),
                    0,
                    REG_SZ,
                    data.as_ptr().cast::<u8>(),
                    bytes,
                )
            };
            if st != 0 {
                Err(anyhow::anyhow!("写入开机自启失败（错误码 {st}）"))
            } else {
                Ok(())
            }
        } else {
            let st = unsafe { RegDeleteValueW(hkey, value_name.as_ptr()) };
            // 2 = ERROR_FILE_NOT_FOUND（本来就没有，算成功）
            if st == 0 || st == 2 {
                Ok(())
            } else {
                Err(anyhow::anyhow!("取消开机自启失败（错误码 {st}）"))
            }
        };
        unsafe { RegCloseKey(hkey) };
        res
    }

    pub fn set_prevent_sleep(enabled: bool) {
        let flags = if enabled {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        unsafe { SetThreadExecutionState(flags) };
    }

    pub fn open_directory(path: &Path) {
        let _ = std::fs::create_dir_all(path);
        let _ = std::process::Command::new("explorer").arg(path).spawn();
    }

    // ─── Windows 系统托盘图标 ────────────────────────────────────────────────

    const WM_TRAY_CALLBACK: u32 = WM_APP + 31;
    const WM_TRAY_QUIT: u32 = WM_APP + 32;
    const ID_TRAY_SHOW: usize = 1001;
    const ID_TRAY_QUIT: usize = 1002;

    pub enum TrayEvent {
        ShowMain,
        QuitApp,
    }

    static TRAY_CB: Mutex<Option<Arc<dyn Fn(TrayEvent) + Send + Sync>>> = Mutex::new(None);

    unsafe extern "system" fn tray_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAY_CALLBACK => {
                let ev = (lparam & 0xFFFF) as u32;
                if ev == WM_LBUTTONDBLCLK || ev == WM_LBUTTONUP {
                    if let Some(cb) = TRAY_CB.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                        cb(TrayEvent::ShowMain);
                    }
                } else if ev == WM_RBUTTONUP {
                    unsafe {
                        let menu = CreatePopupMenu();
                        if !menu.is_null() {
                            AppendMenuW(menu, MF_STRING, ID_TRAY_SHOW, wide("显示主窗口").as_ptr());
                            AppendMenuW(menu, MF_SEPARATOR, 0, null());
                            AppendMenuW(menu, MF_STRING, ID_TRAY_QUIT, wide("退出 GG远程").as_ptr());
                            let mut pt: POINT = std::mem::zeroed();
                            GetCursorPos(&mut pt);
                            SetForegroundWindow(hwnd);
                            let cmd = TrackPopupMenu(
                                menu,
                                TPM_RETURNCMD | TPM_RIGHTBUTTON,
                                pt.x,
                                pt.y,
                                0,
                                hwnd,
                                null(),
                            );
                            DestroyMenu(menu);
                            if let Some(cb) =
                                TRAY_CB.lock().unwrap_or_else(|e| e.into_inner()).clone()
                            {
                                if cmd as usize == ID_TRAY_SHOW {
                                    cb(TrayEvent::ShowMain);
                                } else if cmd as usize == ID_TRAY_QUIT {
                                    cb(TrayEvent::QuitApp);
                                }
                            }
                        }
                    }
                }
                return 0;
            }
            WM_TRAY_QUIT => {
                unsafe { DestroyWindow(hwnd) };
                return 0;
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                return 0;
            }
            _ => {}
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub struct TrayHandle {
        hwnd: Arc<AtomicUsize>,
        thread: Option<JoinHandle<()>>,
    }

    impl TrayHandle {
        pub fn start(on_event: Arc<dyn Fn(TrayEvent) + Send + Sync>) -> Self {
            *TRAY_CB.lock().unwrap_or_else(|e| e.into_inner()) = Some(on_event);
            let hwnd = Arc::new(AtomicUsize::new(0));
            let hwnd_c = hwnd.clone();
            let thread = std::thread::Builder::new()
                .name("ggyc-tray".into())
                .spawn(move || unsafe {
                    let hinst = GetModuleHandleW(null());
                    let cls = wide("GgycTrayWindow");
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(tray_proc),
                        hInstance: hinst,
                        lpszClassName: cls.as_ptr(),
                        ..std::mem::zeroed()
                    };
                    RegisterClassW(&wc);
                    let w = CreateWindowExW(
                        0,
                        cls.as_ptr(),
                        wide("GGYC Tray").as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        HWND_MESSAGE,
                        null_mut(),
                        hinst,
                        null(),
                    );
                    if w.is_null() {
                        return;
                    }
                    hwnd_c.store(w as usize, Ordering::Relaxed);
                    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
                    nid.hWnd = w;
                    nid.uID = 1;
                    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
                    nid.uCallbackMessage = WM_TRAY_CALLBACK;
                    let sm_w = GetSystemMetrics(SM_CXSMICON);
                    let sm_h = GetSystemMetrics(SM_CYSMICON);
                    let custom_icon = LoadImageW(
                        hinst,
                        1 as *const u16,
                        IMAGE_ICON,
                        sm_w,
                        sm_h,
                        LR_DEFAULTCOLOR | LR_SHARED,
                    ) as HICON;
                    nid.hIcon = if !custom_icon.is_null() {
                        custom_icon
                    } else {
                        LoadIconW(null_mut(), IDI_APPLICATION)
                    };
                    let tip = wide("GG远程 · 低延迟远程桌面");
                    let len = tip.len().min(nid.szTip.len());
                    nid.szTip[..len].copy_from_slice(&tip[..len]);
                    Shell_NotifyIconW(NIM_ADD, &nid);

                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    Shell_NotifyIconW(NIM_DELETE, &nid);
                    UnregisterClassW(cls.as_ptr(), hinst);
                })
                .ok();
            Self { hwnd, thread }
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            let h = self.hwnd.swap(0, Ordering::Relaxed);
            if h != 0 {
                unsafe { PostMessageW(h as HWND, WM_TRAY_QUIT, 0, 0) };
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            *TRAY_CB.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use std::{path::Path, sync::Arc};

    use anyhow::Result;

    pub fn set_auto_start(_enabled: bool) -> Result<()> {
        Ok(())
    }

    pub fn set_prevent_sleep(_enabled: bool) {}

    pub fn open_directory(path: &Path) {
        let _ = std::fs::create_dir_all(path);
        #[cfg(target_os = "macos")]
        let _ = std::process::Command::new("open").arg(path).spawn();
    }

    pub enum TrayEvent {
        ShowMain,
        QuitApp,
    }

    pub struct TrayHandle;
    impl TrayHandle {
        pub fn start(_on_event: Arc<dyn Fn(TrayEvent) + Send + Sync>) -> Self {
            Self
        }
    }
}

pub use imp::{TrayEvent, TrayHandle};

/// 图形界面启动时，把系统专门为本程序开的那个黑色命令行窗口关掉。
///
/// 程序同时是命令行工具，所以双击启动时系统会附带开一个命令行窗口。判断办法：这个命令行里只有本程序
/// 一个进程，说明是系统为它新开的，可以关；从终端里运行时终端自己也在里面，不动它，日志照常打印。
pub fn hide_own_console() {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
        let mut pids = [0u32; 2];
        if GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) == 1 {
            FreeConsole();
        }
    }
}

/// 有人用临时连接码连进来时，弹一个置顶的确认框问本机用户。点“是”返回 true；
/// `timeout_secs` 秒内没人点按拒绝处理。会阻塞调用线程，要放在阻塞线程里调用。
pub fn ask_allow_incoming(peer: &str, timeout_secs: u32) -> bool {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "user32")]
        unsafe extern "system" {
            // 系统自带的带超时消息框（文档里没写，但从 XP 起一直在），超时返回 32000
            fn MessageBoxTimeoutW(
                hwnd: *mut std::ffi::c_void,
                text: *const u16,
                caption: *const u16,
                flags: u32,
                language: u16,
                milliseconds: u32,
            ) -> i32;
        }
        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }
        const MB_YESNO: u32 = 0x4;
        const MB_ICONQUESTION: u32 = 0x20;
        const MB_DEFBUTTON2: u32 = 0x100;
        const MB_SYSTEMMODAL: u32 = 0x1000;
        const MB_SETFOREGROUND: u32 = 0x1_0000;
        const MB_TOPMOST: u32 = 0x4_0000;
        const IDYES: i32 = 6;

        let text = wide(&format!(
            "“{peer}”正在用临时连接码请求控制本机。\n\n允许吗？{timeout_secs} 秒内不选择将自动拒绝。"
        ));
        let caption = wide("GG远程 · 临时连接请求");
        // 默认按钮是“否”，免得误按回车就放行
        let flags = MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SYSTEMMODAL | MB_SETFOREGROUND | MB_TOPMOST;
        let answer = unsafe {
            MessageBoxTimeoutW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), flags, 0, timeout_secs * 1000)
        };
        answer == IDYES
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (peer, timeout_secs);
        false
    }
}

pub fn set_auto_start(enabled: bool) -> Result<()> {
    imp::set_auto_start(enabled)
}

pub fn set_prevent_sleep(enabled: bool) {
    imp::set_prevent_sleep(enabled)
}

pub fn open_directory(path: &Path) {
    imp::open_directory(path)
}
