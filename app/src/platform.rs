//! 桌面系统集成：开机自启、防止休眠、打开目录、系统托盘与被控提示浮条。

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
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            BeginPaint, CLEARTYPE_QUALITY, CreateFontW, CreatePen, CreateRoundRectRgn,
            CreateSolidBrush, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_SINGLELINE, DT_VCENTER,
            DeleteObject, DrawTextW, Ellipse, EndPaint, FW_MEDIUM, FW_SEMIBOLD, FillRect,
            InvalidateRect, PAINTSTRUCT, PS_SOLID, RoundRect, SelectObject, SetBkMode,
            SetTextColor, SetWindowRgn, TRANSPARENT,
        },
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

    // ─── 被控提示浮条 ───────────────────────────────────────────────────────

    const WM_BANNER_QUIT: u32 = WM_APP + 21;
    const BANNER_W: i32 = 316;
    const BANNER_H: i32 = 44;

    struct BannerState {
        peer: String,
        on_disconnect: Arc<dyn Fn() + Send + Sync>,
        btn_rc: RECT,
        hover_btn: bool,
    }

    static BANNER: Mutex<Option<Arc<Mutex<BannerState>>>> = Mutex::new(None);

    fn rgb(r: u8, g: u8, b: u8) -> u32 {
        u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
    }

    unsafe extern "system" fn banner_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let state_arc = BANNER.lock().unwrap_or_else(|e| e.into_inner()).clone();
        match msg {
            WM_PAINT => {
                let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
                let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
                let mut rc: RECT = unsafe { std::mem::zeroed() };
                unsafe { GetClientRect(hwnd, &mut rc) };

                // 乳白浅色磨玻璃风格胶囊底板
                let bg = unsafe { CreateSolidBrush(rgb(248, 250, 253)) };
                unsafe { FillRect(hdc, &rc, bg) };
                unsafe { DeleteObject(bg) };

                // 胶囊细边描边
                let pen = unsafe { CreatePen(PS_SOLID as i32, 1, rgb(218, 226, 238)) };
                let old_pen = unsafe { SelectObject(hdc, pen) };
                let inner_bg = unsafe { CreateSolidBrush(rgb(248, 250, 253)) };
                let old_brush = unsafe { SelectObject(hdc, inner_bg) };
                unsafe { RoundRect(hdc, 0, 0, rc.right - 1, rc.bottom - 1, BANNER_H, BANNER_H) };
                unsafe { SelectObject(hdc, old_brush) };
                unsafe { SelectObject(hdc, old_pen) };
                unsafe { DeleteObject(inner_bg) };
                unsafe { DeleteObject(pen) };

                // 翠绿状态点
                let dot_brush = unsafe { CreateSolidBrush(rgb(16, 185, 129)) };
                let dot_pen = unsafe { CreatePen(PS_SOLID as i32, 1, rgb(16, 185, 129)) };
                let op = unsafe { SelectObject(hdc, dot_pen) };
                let ob = unsafe { SelectObject(hdc, dot_brush) };
                unsafe { Ellipse(hdc, 16, 17, 26, 27) };
                unsafe { SelectObject(hdc, ob) };
                unsafe { SelectObject(hdc, op) };
                unsafe { DeleteObject(dot_brush) };
                unsafe { DeleteObject(dot_pen) };

                let font_name = wide("Microsoft YaHei UI");
                let font = unsafe {
                    CreateFontW(
                        -13,
                        0,
                        0,
                        0,
                        FW_MEDIUM as i32,
                        0,
                        0,
                        0,
                        1,
                        0,
                        0,
                        CLEARTYPE_QUALITY as u32,
                        0,
                        font_name.as_ptr(),
                    )
                };
                let old_font = unsafe { SelectObject(hdc, font) };
                unsafe { SetBkMode(hdc, TRANSPARENT as i32) };

                if let Some(st) = &state_arc {
                    let guard = st.lock().unwrap();
                    let label = format!("正在被 {} 控制", guard.peer);
                    let mut text_rc = RECT {
                        left: 34,
                        top: 0,
                        right: guard.btn_rc.left - 8,
                        bottom: rc.bottom,
                    };
                    unsafe { SetTextColor(hdc, rgb(24, 24, 27)) };
                    let wlabel = wide(&label);
                    unsafe {
                        DrawTextW(
                            hdc,
                            wlabel.as_ptr(),
                            -1,
                            &mut text_rc,
                            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                        );
                    }

                    // 绯红胶囊断开按钮
                    let btn_col = if guard.hover_btn {
                        rgb(190, 18, 60)
                    } else {
                        rgb(225, 29, 72)
                    };
                    let b_brush = unsafe { CreateSolidBrush(btn_col) };
                    let b_pen = unsafe { CreatePen(PS_SOLID as i32, 1, btn_col) };
                    let op = unsafe { SelectObject(hdc, b_pen) };
                    let ob = unsafe { SelectObject(hdc, b_brush) };
                    let brc = guard.btn_rc;
                    let pill_r = brc.bottom - brc.top;
                    unsafe { RoundRect(hdc, brc.left, brc.top, brc.right, brc.bottom, pill_r, pill_r) };
                    unsafe { SelectObject(hdc, ob) };
                    unsafe { SelectObject(hdc, op) };
                    unsafe { DeleteObject(b_brush) };
                    unsafe { DeleteObject(b_pen) };

                    let btn_font = unsafe {
                        CreateFontW(
                            -12,
                            0,
                            0,
                            0,
                            FW_SEMIBOLD as i32,
                            0,
                            0,
                            0,
                            1,
                            0,
                            0,
                            CLEARTYPE_QUALITY as u32,
                            0,
                            font_name.as_ptr(),
                        )
                    };
                    unsafe { SelectObject(hdc, btn_font) };
                    unsafe { SetTextColor(hdc, rgb(255, 255, 255)) };
                    let mut b_text = brc;
                    let wbtn = wide("断开");
                    unsafe {
                        DrawTextW(
                            hdc,
                            wbtn.as_ptr(),
                            -1,
                            &mut b_text,
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                        );
                    }
                    unsafe { SelectObject(hdc, old_font) };
                    unsafe { DeleteObject(btn_font) };
                } else {
                    unsafe { SelectObject(hdc, old_font) };
                }
                unsafe { DeleteObject(font) };
                unsafe { EndPaint(hwnd, &ps) };
                return 0;
            }
            WM_MOUSEMOVE => {
                if let Some(st) = &state_arc {
                    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                    let mut guard = st.lock().unwrap();
                    let inside = x >= guard.btn_rc.left
                        && x <= guard.btn_rc.right
                        && y >= guard.btn_rc.top
                        && y <= guard.btn_rc.bottom;
                    if guard.hover_btn != inside {
                        guard.hover_btn = inside;
                        drop(guard);
                        unsafe { InvalidateRect(hwnd, null(), 0) };
                    }
                }
                return 0;
            }
            WM_LBUTTONUP => {
                if let Some(st) = &state_arc {
                    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                    let cb = {
                        let guard = st.lock().unwrap();
                        let inside = x >= guard.btn_rc.left
                            && x <= guard.btn_rc.right
                            && y >= guard.btn_rc.top
                            && y <= guard.btn_rc.bottom;
                        if inside {
                            Some(guard.on_disconnect.clone())
                        } else {
                            None
                        }
                    };
                    if let Some(cb) = cb {
                        cb();
                    }
                }
                return 0;
            }
            WM_BANNER_QUIT => {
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

    pub struct ControlledBanner {
        hwnd: Arc<AtomicUsize>,
        thread: Option<JoinHandle<()>>,
    }

    impl ControlledBanner {
        pub fn show(peer: String, on_disconnect: Arc<dyn Fn() + Send + Sync>) -> Self {
            let hwnd = Arc::new(AtomicUsize::new(0));
            let hwnd_c = hwnd.clone();
            let state = Arc::new(Mutex::new(BannerState {
                peer,
                on_disconnect,
                btn_rc: RECT {
                    left: BANNER_W - 68,
                    top: 8,
                    right: BANNER_W - 10,
                    bottom: BANNER_H - 8,
                },
                hover_btn: false,
            }));
            *BANNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(state);

            let thread = std::thread::Builder::new()
                .name("ggyc-controlled-banner".into())
                .spawn(move || unsafe {
                    let hinst = GetModuleHandleW(null());
                    let cls = wide("GgycControlledBanner");
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(banner_proc),
                        hInstance: hinst,
                        hCursor: LoadCursorW(null_mut(), IDC_HAND),
                        lpszClassName: cls.as_ptr(),
                        ..std::mem::zeroed()
                    };
                    RegisterClassW(&wc);
                    let mut work: RECT = std::mem::zeroed();
                    SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut work).cast(), 0);
                    let x = work.right - BANNER_W - 18;
                    let y = work.bottom - BANNER_H - 18;
                    let w = CreateWindowExW(
                        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
                        cls.as_ptr(),
                        wide("GG远程 被控提示").as_ptr(),
                        WS_POPUP,
                        x,
                        y,
                        BANNER_W,
                        BANNER_H,
                        null_mut(),
                        null_mut(),
                        hinst,
                        null(),
                    );
                    if w.is_null() {
                        return;
                    }
                    SetLayeredWindowAttributes(w, 0, 238, LWA_ALPHA);
                    let rgn = CreateRoundRectRgn(0, 0, BANNER_W + 1, BANNER_H + 1, BANNER_H, BANNER_H);
                    if !rgn.is_null() {
                        SetWindowRgn(w, rgn, 1);
                    }
                    hwnd_c.store(w as usize, Ordering::Relaxed);
                    ShowWindow(w, SW_SHOWNOACTIVATE);
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    UnregisterClassW(cls.as_ptr(), hinst);
                })
                .ok();
            Self { hwnd, thread }
        }
    }

    impl Drop for ControlledBanner {
        fn drop(&mut self) {
            let h = self.hwnd.swap(0, Ordering::Relaxed);
            if h != 0 {
                unsafe { PostMessageW(h as HWND, WM_BANNER_QUIT, 0, 0) };
            }
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
            *BANNER.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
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

    pub struct ControlledBanner;
    impl ControlledBanner {
        pub fn show(_peer: String, _on_disconnect: Arc<dyn Fn() + Send + Sync>) -> Self {
            Self
        }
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

pub use imp::{ControlledBanner, TrayEvent, TrayHandle};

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

pub fn set_auto_start(enabled: bool) -> Result<()> {
    imp::set_auto_start(enabled)
}

pub fn set_prevent_sleep(enabled: bool) {
    imp::set_prevent_sleep(enabled)
}

pub fn open_directory(path: &Path) {
    imp::open_directory(path)
}
