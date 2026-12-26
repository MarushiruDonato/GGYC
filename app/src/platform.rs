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
            let cmd = auto_start_command()?;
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

    /// 开机自启项里写的命令：本程序加 `--tray`，开机时只放托盘图标、不弹主窗口。
    fn auto_start_command() -> Result<String> {
        let exe = std::env::current_exe().context("获取当前程序路径失败")?;
        Ok(format!("\"{}\" --tray", exe.display()))
    }

    /// 读开机自启项现在的内容；没有这一项时为 None。
    fn read_auto_start() -> Option<String> {
        use windows_sys::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};
        let subkey = wide(RUN_KEY);
        let value_name = wide(VALUE_NAME);
        let mut buf = vec![0u16; 1024];
        let mut bytes = (buf.len() * 2) as u32;
        let st = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                value_name.as_ptr(),
                RRF_RT_REG_SZ,
                null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if st != 0 {
            return None;
        }
        let len = (bytes as usize / 2).saturating_sub(1);
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    /// 旧版本写的自启项不带 `--tray`（开机会弹主窗口）：是本程序的就补上参数。
    /// 指向别的程序（比如开发时编的另一份）的不动。
    pub fn upgrade_auto_start() {
        let Some(old) = read_auto_start() else { return };
        let Ok(exe) = std::env::current_exe() else { return };
        if old == format!("\"{}\"", exe.display()) {
            match set_auto_start(true) {
                Ok(()) => diag::log!("platform: autostart entry now starts in the tray"),
                Err(err) => diag::warn!("platform: updating autostart entry failed: {err:#}"),
            }
        }
    }

    /// 开机自启的普通权限进程要经计划任务换成管理员进程，而计划任务带不了参数。
    /// 交出去之前在数据目录里放这个标记，新进程看到（1 分钟内的）就知道这次要进托盘。
    const TRAY_MARKER: &str = "start-in-tray";

    pub fn put_tray_marker(data_dir: &Path) {
        let _ = std::fs::write(data_dir.join(TRAY_MARKER), b"");
    }

    pub fn take_tray_marker(data_dir: &Path) -> bool {
        let path = data_dir.join(TRAY_MARKER);
        let fresh = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < std::time::Duration::from_secs(60)));
        let existed = std::fs::remove_file(&path).is_ok();
        existed && fresh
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
        shell_open(path);
    }

    /// 让资源管理器用默认方式打开文件或文件夹。
    ///
    /// 不能用 `Command::new("explorer")`：双击启动时程序把自带的命令行窗口释放了（见 `hide_own_console`），
    /// 之后标准输入输出句柄都是无效的，起子进程要继承这些句柄会直接失败，按钮点了没反应。
    ///
    /// 另起一个线程做：`ShellExecute` 要求调用线程以单线程套间初始化 COM，界面主线程不一定满足，
    /// 不满足时打开文件夹会悄悄什么都不做。
    pub fn shell_open(path: &Path) {
        use std::os::windows::ffi::OsStrExt;
        let file: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let shown = path.display().to_string();
        let _ = std::thread::Builder::new().name("ggyc-shell-open".into()).spawn(move || unsafe {
            use windows_sys::Win32::{
                System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
                UI::Shell::ShellExecuteW,
            };
            let com = CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
            let verb = wide("open");
            let result = ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), null(), null(), SW_SHOWNORMAL);
            // 返回值大于 32 表示成功
            if (result as isize) <= 32 {
                diag::warn!("platform: opening {shown} failed (ShellExecute returned {})", result as isize);
            } else {
                diag::log!("platform: opened {shown}");
            }
            if com >= 0 {
                CoUninitialize();
            }
        });
    }

    /// 在资源管理器里打开所在的文件夹并选中这个文件或文件夹。会阻塞，放到后台线程调用；不存在时返回 `false`。
    ///
    /// 日志里不写路径：这里打开的是用户传输的文件。
    pub fn reveal(path: &Path) -> bool {
        use std::os::windows::ffi::OsStrExt;
        // 斜杠和相对写法先理顺，系统接口只认标准写法
        let Ok(path) = std::path::absolute(path) else { return false };
        if std::fs::symlink_metadata(&path).is_err() {
            return false;
        }
        let file: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // 另起线程的原因同 `shell_open`
        let worker = std::thread::Builder::new().name("ggyc-reveal".into()).spawn(move || unsafe {
            use windows_sys::Win32::{
                System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
                UI::Shell::{ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems},
            };
            let com = CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
            let item = ILCreateFromPathW(file.as_ptr());
            let result = if item.is_null() { -1 } else { SHOpenFolderAndSelectItems(item, 0, null(), 0) };
            ILFree(item);
            if com >= 0 {
                CoUninitialize();
            }
            result
        });
        let result = worker.ok().and_then(|w| w.join().ok()).unwrap_or(-1);
        if result < 0 {
            // 路径太长等情况选不中，至少打开所在的文件夹
            diag::warn!("platform: selecting a file in Explorer failed ({result:#x})");
            if let Some(folder) = path.parent() {
                shell_open(folder);
            }
        }
        true
    }

    /// 带参数运行安装包，等到它真正启动（或用户在 UAC 确认框里点了“否”）才返回。
    /// 安装包的清单要求管理员权限，`ShellExecute` 会弹 UAC；`CreateProcess` 做不到这一点。
    pub fn run_installer(exe: &Path, params: &str) -> anyhow::Result<()> {
        use std::os::windows::ffi::OsStrExt;
        let file: Vec<u16> = exe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let args = wide(params);
        let worker = std::thread::Builder::new().name("ggyc-run-installer".into()).spawn(move || unsafe {
            use windows_sys::Win32::{
                System::Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
                UI::Shell::ShellExecuteW,
            };
            let com = CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
            let verb = wide("open");
            let result = ShellExecuteW(null_mut(), verb.as_ptr(), file.as_ptr(), args.as_ptr(), null(), SW_SHOWNORMAL);
            if com >= 0 {
                CoUninitialize();
            }
            result as isize
        })?;
        let result = worker.join().map_err(|_| anyhow::anyhow!("启动安装程序的线程异常退出"))?;
        // 返回值大于 32 表示成功；SE_ERR_ACCESSDENIED(5) 通常是 UAC 被拒绝
        match result {
            r if r > 32 => Ok(()),
            5 => anyhow::bail!("没有获得管理员权限，更新已取消"),
            r => anyhow::bail!("启动安装程序失败（ShellExecute 返回 {r}）"),
        }
    }

    // ─── Windows 系统托盘图标 ────────────────────────────────────────────────

    const WM_TRAY_CALLBACK: u32 = WM_APP + 31;
    const WM_TRAY_QUIT: u32 = WM_APP + 32;
    /// 又启动了一个主程序时，新进程发这个消息给已在运行的托盘窗口，让它把主窗口叫出来。
    const WM_TRAY_SHOW: u32 = WM_APP + 33;
    const TRAY_CLASS: &str = "GgycTrayWindow";

    /// 单实例的标识：同一个数据目录只能跑一个主程序（换了 GGYC_HOME 的测试副本互不影响）。
    static INSTANCE_KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();

    fn tray_title() -> String {
        format!("GGYC Tray {}", INSTANCE_KEY.get().map(String::as_str).unwrap_or(""))
    }

    /// 占住本数据目录的主程序名额。已经有一个在运行时返回 false；`activate` 时顺便把它的主窗口叫到前台。
    pub fn claim_single_instance(data_dir: &Path, activate: bool) -> bool {
        use windows_sys::Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
            System::Threading::CreateMutexW,
        };
        // 路径不区分大小写，做个小哈希当名字（互斥量名里不能有反斜杠）
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in data_dir.to_string_lossy().to_lowercase().bytes() {
            h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
        }
        let key = format!("{h:016x}");
        let _ = INSTANCE_KEY.set(key.clone());
        let name = wide(&format!("Local\\GGYC-Gui-{key}"));
        // 句柄平时不关，进程退出时系统自动释放（转交给管理员权限的新进程前会先关掉，见 release_single_instance）
        let mutex = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        let err = unsafe { GetLastError() };
        // 已在运行的那个是管理员权限时，普通权限的进程打不开它的互斥量（拒绝访问），同样说明已经有一个了
        let exists = if mutex.is_null() {
            err == windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED
        } else {
            err == ERROR_ALREADY_EXISTS
        };
        if !exists {
            if !mutex.is_null() {
                INSTANCE_MUTEX.store(mutex as usize, Ordering::Relaxed);
            }
            return true;
        }
        if !mutex.is_null() { unsafe { windows_sys::Win32::Foundation::CloseHandle(mutex); } }
        if !activate {
            return false;
        }
        // 已有的那个可能刚启动、托盘还没建好，等一会儿
        let cls = wide(TRAY_CLASS);
        let title = wide(&tray_title());
        for _ in 0..30 {
            let tray = unsafe {
                let top = FindWindowExW(null_mut(), null_mut(), cls.as_ptr(), title.as_ptr());
                if top.is_null() { FindWindowExW(HWND_MESSAGE, null_mut(), cls.as_ptr(), title.as_ptr()) } else { top }
            };
            if !tray.is_null() {
                unsafe {
                    // 新进程是用户刚点出来的，有前台权限；转给已有的进程，它才能把窗口顶到最前
                    AllowSetForegroundWindow(ASFW_ANY);
                    PostMessageW(tray, WM_TRAY_SHOW, 0, 0);
                }
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        false
    }

    static INSTANCE_MUTEX: AtomicUsize = AtomicUsize::new(0);

    /// 放掉名额之后又要接着运行时，把名额拿回来。返回 false 表示这期间已经有别的实例占上了。
    fn reclaim_single_instance() -> bool {
        use windows_sys::Win32::{
            Foundation::{ERROR_ALREADY_EXISTS, GetLastError},
            System::Threading::CreateMutexW,
        };
        let Some(key) = INSTANCE_KEY.get() else { return true };
        let name = wide(&format!("Local\\GGYC-Gui-{key}"));
        let mutex = unsafe { CreateMutexW(null(), 0, name.as_ptr()) };
        let err = unsafe { GetLastError() };
        if mutex.is_null() {
            return false;
        }
        if err == ERROR_ALREADY_EXISTS {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(mutex) };
            return false;
        }
        INSTANCE_MUTEX.store(mutex as usize, Ordering::Relaxed);
        true
    }

    /// 放掉单实例名额（马上要退出、把主程序交给另一个进程时用）。
    pub fn release_single_instance() {
        let h = INSTANCE_MUTEX.swap(0, Ordering::Relaxed);
        if h != 0 {
            unsafe { windows_sys::Win32::Foundation::CloseHandle(h as _) };
        }
    }

    // ─── 以管理员权限运行（不弹 UAC） ──────────────────────────────────────────
    //
    // 普通权限的程序发出的模拟键鼠，到了管理员权限的窗口（任务管理器、注册表编辑器、以管理员身份运行的程序）
    // 上会被系统悄悄丢掉（UIPI），远程那边就是“键鼠突然没反应了”。所以主程序要以管理员权限运行。
    //
    // 每次启动都弹 UAC 确认没法接受（开机自启、远程时没人点），所以安装包用计划任务登记一个
    // “以最高权限运行”的启动项：安装时已经确认过一次管理员权限，之后运行这个计划任务不再弹窗。
    // 程序被双击、从开始菜单或开机自启启动时，发现自己是普通权限、而这个账号能提权，
    // 就运行计划任务启动管理员权限的自己，然后退出。

    /// 本账号专用的计划任务名（每个账号一个，免得替别的账号启动程序）。
    fn elevated_task_name() -> String {
        let user = std::env::var("USERNAME").unwrap_or_default();
        format!("\\GGYC\\Elevated-{user}")
    }

    /// 当前进程是“管理员账号的普通权限”（UAC 拆分令牌）：能提权但还没提权。
    fn is_limited_admin() -> bool {
        use windows_sys::Win32::{
            Foundation::CloseHandle,
            Security::{GetTokenInformation, TOKEN_QUERY, TokenElevationType},
            System::Threading::{GetCurrentProcess, OpenProcessToken},
        };
        // TOKEN_ELEVATION_TYPE：1 默认（没开 UAC 或标准用户）、2 已提权、3 受限
        const TOKEN_ELEVATION_TYPE_LIMITED: i32 = 3;
        unsafe {
            let mut token = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return false;
            }
            let mut kind: i32 = 0;
            let mut len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevationType,
                (&raw mut kind).cast(),
                size_of::<i32>() as u32,
                &mut len,
            );
            CloseHandle(token);
            ok != 0 && kind == TOKEN_ELEVATION_TYPE_LIMITED
        }
    }

    fn run_hidden(program: &str, args: &[&str]) -> Option<i32> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // 双击启动时自带的命令行已经释放（hide_own_console），标准句柄无效，必须显式给空设备
        std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .ok()
            .and_then(|s| s.code())
    }

    fn schtasks() -> String {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        format!(r"{root}\System32\schtasks.exe")
    }

    /// 普通权限启动、而本账号能提权、安装包登记过计划任务时，用计划任务启动管理员权限的主程序。
    /// 返回 true 表示已经交出去了（或者已经有一个在运行），调用方应直接退出。
    ///
    /// 计划任务里登记的是安装目录下的程序。双击的不是它（比如开发时编出来的新版、拷到别处的便携版）时
    /// 不走这条路，否则会悄悄启动安装目录里的旧版、自己退出。
    pub fn relaunch_elevated() -> bool {
        // 测试用的独立数据目录不走这条路：计划任务启动的进程不带这个环境变量
        if std::env::var_os("GGYC_HOME").is_some() || !is_limited_admin() {
            return false;
        }
        let Some(task_exe) = elevated_task_exe() else {
            // 没装安装包（没有计划任务）
            return false;
        };
        if !same_file(&task_exe, &std::env::current_exe().unwrap_or_default()) {
            diag::log!(
                "platform: not relaunching elevated, the task starts {} but this is {}",
                task_exe.display(),
                std::env::current_exe().unwrap_or_default().display()
            );
            return false;
        }
        // 先放掉单实例名额，管理员权限的新进程才能占上
        release_single_instance();
        unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        if run_hidden(&schtasks(), &["/run", "/tn", &elevated_task_name()]) == Some(0) {
            return true;
        }
        // 没启动成功：自己接着以普通权限运行，把名额拿回来。拿回来时发现已经有别的实例了，就让给它
        diag::warn!("platform: starting the elevated task failed, running without elevation");
        !reclaim_single_instance()
    }

    /// 计划任务里登记的程序路径；没有这个计划任务时为 None。
    fn elevated_task_exe() -> Option<std::path::PathBuf> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new(schtasks())
            .args(["/query", "/tn", &elevated_task_name(), "/xml"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let xml = decode_ansi(&out.stdout);
        let start = xml.find("<Command>")? + "<Command>".len();
        let end = start + xml[start..].find("</Command>")?;
        let cmd = xml[start..end].trim().trim_matches('"').replace("&amp;", "&");
        Some(std::path::PathBuf::from(cmd))
    }

    /// schtasks 的输出是系统代码页（中文系统是 GBK），不是 UTF-8。
    fn decode_ansi(bytes: &[u8]) -> String {
        use windows_sys::Win32::Globalization::{CP_ACP, MultiByteToWideChar};
        if let Ok(s) = std::str::from_utf8(bytes) {
            return s.to_string();
        }
        let len = i32::try_from(bytes.len()).unwrap_or(i32::MAX);
        let n = unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, null_mut(), 0) };
        if n <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; n as usize];
        unsafe { MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), n) };
        String::from_utf16_lossy(&wide)
    }

    /// 两个路径是不是同一个文件（大小写、短文件名、相对路径都不影响）。
    fn same_file(a: &Path, b: &Path) -> bool {
        match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
            (Ok(a), Ok(b)) => a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase(),
            _ => false,
        }
    }

    /// 登记（或删除）本账号的“以最高权限启动 GG远程”计划任务。安装包以管理员权限调用。
    pub fn set_elevated_task(install: bool) -> Result<()> {
        let name = elevated_task_name();
        if !install {
            let _ = run_hidden(&schtasks(), &["/delete", "/tn", &name, "/f"]);
            return Ok(());
        }
        let exe = std::env::current_exe().context("获取当前程序路径失败")?;
        let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
            (Ok(d), Ok(u)) if !d.is_empty() => format!("{d}\\{u}"),
            (_, Ok(u)) => u,
            _ => bail!("取不到当前账号名"),
        };
        let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        // 优先级 4 是“正常”（计划任务默认 7 是“低于正常”，会拖慢采集编码）；不限运行时长；用电池也能启动
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>以管理员权限启动 GG远程，远程时才能操作任务管理器等管理员窗口</Description></RegistrationInfo>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>Parallel</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>false</AllowHardTerminate>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>4</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>"{exe}"</Command>
      <Arguments>gui</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
            user = esc(&user),
            exe = esc(&exe.display().to_string()),
        );
        let mut bytes = vec![0xFF, 0xFE];
        for u in xml.encode_utf16() {
            bytes.extend(u.to_le_bytes());
        }
        // 任务 XML 决定以最高权限运行什么程序，不能放在普通权限进程能改的地方（比如 %TEMP%），
        // 否则在写完到 schtasks 读取之间可以被换掉。放到只有管理员和 SYSTEM 能写的新建目录里。
        let dir = PrivateDir::create().context("创建临时目录失败")?;
        let path = dir.path.join("task.xml");
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .context("写临时文件失败")?;
            f.write_all(&bytes).context("写临时文件失败")?;
        }
        let code = run_hidden(
            &schtasks(),
            &["/create", "/tn", &name, "/xml", &path.to_string_lossy(), "/f"],
        );
        drop(dir);
        match code {
            Some(0) => Ok(()),
            other => bail!("登记计划任务失败（schtasks 返回 {other:?}）"),
        }
    }

    /// 只有 SYSTEM 和管理员组能访问的临时目录（不继承上级权限），用完连同里面的文件一起删掉。
    ///
    /// 建在 `%SystemRoot%\Temp` 下：普通用户在那里能新建东西，但删不了、改不了名别人的目录；
    /// 放在用户自己的 %TEMP% 下的话，即使目录本身锁住了，同一账号的普通权限进程也能把整个目录改名换掉。
    /// 目录名随机，已经存在（被人抢先占了）就换一个名字，不复用。
    struct PrivateDir {
        path: std::path::PathBuf,
    }

    impl PrivateDir {
        fn create() -> Result<Self> {
            use std::hash::{BuildHasher, Hasher};
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let parent = std::path::Path::new(&root).join("Temp");
            for _ in 0..16 {
                let mut h = std::collections::hash_map::RandomState::new().build_hasher();
                h.write_u32(std::process::id());
                h.write_u128(
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or_default(),
                );
                let path = parent.join(format!("ggyc-{:016x}", h.finish()));
                match std::fs::create_dir(&path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(err) => return Err(err).with_context(|| format!("创建 {} 失败", path.display())),
                }
                let dir = Self { path };
                // 刚建好时继承了上级的权限（普通用户能往里加文件），锁住以后才往里写
                lock_down_dir(&dir.path)?;
                return Ok(dir);
            }
            bail!("创建临时目录失败：随机名字一直冲突")
        }
    }

    impl Drop for PrivateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 把目录的访问权限换成只有 SYSTEM 和管理员组（完全控制，子项继承），不再继承上级目录的权限。
    fn lock_down_dir(path: &Path) -> Result<()> {
        use windows_sys::Win32::{
            Foundation::LocalFree,
            Security::{
                ACL, Authorization::{
                    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
                    SetNamedSecurityInfoW,
                },
                DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PROTECTED_DACL_SECURITY_INFORMATION,
                PSECURITY_DESCRIPTOR,
            },
        };
        let sddl = wide("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut())
        };
        if ok == 0 || sd.is_null() {
            bail!("生成目录权限失败");
        }
        let mut present = 0;
        let mut defaulted = 0;
        let mut dacl: *mut ACL = null_mut();
        let ok = unsafe { GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) };
        let status = if ok == 0 || present == 0 {
            u32::MAX
        } else {
            let p = wide(&path.to_string_lossy());
            unsafe {
                SetNamedSecurityInfoW(
                    p.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    null_mut(),
                    null_mut(),
                    dacl,
                    null(),
                )
            }
        };
        unsafe { LocalFree(sd) };
        if status != 0 {
            bail!("设置目录权限失败（错误码 {status}）");
        }
        Ok(())
    }

    const ID_TRAY_SHOW: usize = 1001;
    const ID_TRAY_QUIT: usize = 1002;
    const ID_TRAY_RESTART: usize = 1003;

    pub enum TrayEvent {
        ShowMain,
        RestartService,
        QuitApp,
    }

    #[allow(clippy::type_complexity)] // 仅此一处用到，不值得单独起类型别名
    static TRAY_CB: Mutex<Option<Arc<dyn Fn(TrayEvent) + Send + Sync>>> = Mutex::new(None);

    fn taskbar_created() -> u32 {
        static MSG: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        *MSG.get_or_init(|| unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) })
    }

    fn register_tray(w: HWND) -> NOTIFYICONDATAW {
        unsafe {
            let hinst = GetModuleHandleW(null());
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = w;
            nid.uID = 1;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAY_CALLBACK;
            let sm_w = GetSystemMetrics(SM_CXSMICON);
            let sm_h = GetSystemMetrics(SM_CYSMICON);
            #[allow(clippy::manual_dangling_ptr)] // 这里是 MAKEINTRESOURCE(1)：资源 ID 1，不是悬垂指针，不能换成 dangling()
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
            nid
        }
    }

    unsafe extern "system" fn tray_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg != 0 && msg == taskbar_created() {
            register_tray(hwnd);
            return 0;
        }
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
                            if crate::service::installed() {
                                AppendMenuW(menu, MF_STRING, ID_TRAY_RESTART, wide("重启被控服务…").as_ptr());
                            }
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
                                } else if cmd as usize == ID_TRAY_RESTART {
                                    cb(TrayEvent::RestartService);
                                } else if cmd as usize == ID_TRAY_QUIT {
                                    cb(TrayEvent::QuitApp);
                                }
                            }
                        }
                    }
                }
                return 0;
            }
            WM_TRAY_SHOW => {
                if let Some(cb) = TRAY_CB.lock().unwrap_or_else(|e| e.into_inner()).clone() {
                    cb(TrayEvent::ShowMain);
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

    /// 托盘线程和 [`TrayHandle::drop`] 之间交接窗口句柄。
    ///
    /// 托盘线程建好窗口后才有句柄；`drop` 可能在那之前就来了。两边在同一把锁里各做一件事：
    /// 托盘线程登记句柄时发现已经要求退出，就自己销毁窗口退出；否则 `drop` 一定能拿到句柄发退出消息。
    /// 不这样的话 `drop` 拿到 0 跳过发消息、直接等线程结束，线程随后进消息循环永远等不到退出消息。
    #[derive(Default)]
    pub(super) struct QuitLatch(Mutex<(usize, bool)>);

    impl QuitLatch {
        /// 托盘线程：登记窗口句柄。返回 false 表示已经要求退出，调用方应自己收尾退出。
        pub(super) fn publish(&self, hwnd: usize) -> bool {
            let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if g.1 {
                return false;
            }
            g.0 = hwnd;
            true
        }

        /// `drop`：要求退出。返回已登记的窗口句柄（还没登记时为 None，托盘线程会自己发现并退出）。
        pub(super) fn request_quit(&self) -> Option<usize> {
            let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
            g.1 = true;
            Some(std::mem::take(&mut g.0)).filter(|&h| h != 0)
        }
    }

    pub struct TrayHandle {
        hwnd: Arc<QuitLatch>,
        thread: Option<JoinHandle<()>>,
    }

    impl TrayHandle {
        pub fn start(on_event: Arc<dyn Fn(TrayEvent) + Send + Sync>) -> Self {
            *TRAY_CB.lock().unwrap_or_else(|e| e.into_inner()) = Some(on_event);
            let hwnd = Arc::new(QuitLatch::default());
            let hwnd_c = hwnd.clone();
            let thread = std::thread::Builder::new()
                .name("ggyc-tray".into())
                .spawn(move || unsafe {
                    let hinst = GetModuleHandleW(null());
                    let cls = wide(TRAY_CLASS);
                    let title = wide(&tray_title());
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(tray_proc),
                        hInstance: hinst,
                        lpszClassName: cls.as_ptr(),
                        ..std::mem::zeroed()
                    };
                    RegisterClassW(&wc);
                    // A hidden top-level tool window receives Explorer's TaskbarCreated broadcast.
                    let w = CreateWindowExW(
                        windows_sys::Win32::UI::WindowsAndMessaging::WS_EX_TOOLWINDOW,
                        cls.as_ptr(),
                        title.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        null_mut(),
                        null_mut(),
                        hinst,
                        null(),
                    );
                    if w.is_null() {
                        return;
                    }
                    if !hwnd_c.publish(w as usize) {
                        // 窗口建好之前就要求退出了
                        DestroyWindow(w);
                        UnregisterClassW(cls.as_ptr(), hinst);
                        return;
                    }
                    // 主程序以管理员权限运行时，普通权限的进程（资源管理器的托盘回调、再次启动的本程序）
                    // 发来的消息默认会被系统拦掉，这里显式放行
                    for m in [WM_TRAY_CALLBACK, WM_TRAY_SHOW, taskbar_created()] {
                        ChangeWindowMessageFilterEx(w, m, MSGFLT_ALLOW, null_mut());
                    }
                    let nid = register_tray(w);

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
            if let Some(h) = self.hwnd.request_quit() {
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
    use std::path::Path;
    #[cfg(not(target_os = "macos"))]
    use std::sync::Arc;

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

    pub fn claim_single_instance(_data_dir: &Path, _activate: bool) -> bool {
        true
    }

    pub fn upgrade_auto_start() {}

    pub fn put_tray_marker(_data_dir: &Path) {}

    pub fn take_tray_marker(_data_dir: &Path) -> bool {
        false
    }

    pub fn relaunch_elevated() -> bool {
        false
    }

    pub fn set_elevated_task(_install: bool) -> Result<()> {
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    pub enum TrayEvent {
        ShowMain,
        QuitApp,
    }

    #[cfg(not(target_os = "macos"))]
    pub struct TrayHandle;
    #[cfg(not(target_os = "macos"))]
    impl TrayHandle {
        pub fn start(_on_event: Arc<dyn Fn(TrayEvent) + Send + Sync>) -> Self {
            Self
        }
    }
}

#[cfg(target_os = "macos")]
mod mac_tray;
#[cfg(target_os = "macos")]
pub use mac_tray::{TrayEvent, TrayHandle};
#[cfg(target_os = "macos")]
pub(crate) use mac_tray::window_visible;
#[cfg(not(target_os = "macos"))]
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

pub fn set_auto_start(enabled: bool) -> Result<()> {
    imp::set_auto_start(enabled)
}

pub fn set_prevent_sleep(enabled: bool) {
    imp::set_prevent_sleep(enabled)
}

pub fn open_directory(path: &Path) {
    imp::open_directory(path)
}

#[cfg(target_os = "windows")]
pub fn reveal(path: &Path) -> bool {
    imp::reveal(path)
}

#[cfg(target_os = "macos")]
pub fn reveal(path: &Path) -> bool {
    if !path.exists() {
        return false;
    }
    std::process::Command::new("open").arg("-R").arg(path).spawn().is_ok()
}

/// 同一个数据目录只允许一个主程序（比如按住 Shift 点任务栏图标会再启动一个）。
/// 已经有一个在运行时返回 false，调用方应直接退出；`activate` 时顺便把它的主窗口叫到前台
/// （开机自启时不叫，免得弹窗）。
pub fn claim_single_instance(data_dir: &Path, activate: bool) -> bool {
    imp::claim_single_instance(data_dir, activate)
}

/// 旧版本写的开机自启项不带 `--tray`，启动时补上（只改指向本程序的那一项）。
pub fn upgrade_auto_start() {
    imp::upgrade_auto_start()
}

/// 开机自启的进程经计划任务换成管理员进程前留标记，让新进程也只进托盘。
pub fn put_tray_marker(data_dir: &Path) {
    imp::put_tray_marker(data_dir)
}

/// 取走（并删掉）进托盘的标记；有且是 1 分钟内放的才返回 true。
pub fn take_tray_marker(data_dir: &Path) -> bool {
    imp::take_tray_marker(data_dir)
}

/// Windows：普通权限启动时，经安装包登记的计划任务改以管理员权限启动（不弹 UAC），
/// 这样远程时才能操作任务管理器等管理员窗口。返回 true 表示已交给新进程，调用方应直接退出。
pub fn relaunch_elevated() -> bool {
    imp::relaunch_elevated()
}

/// 登记或删除“以管理员权限启动”的计划任务（安装、卸载时调用）。
pub fn set_elevated_task(install: bool) -> Result<()> {
    imp::set_elevated_task(install)
}

/// 主窗口的句柄，启动时记下，藏到托盘和恢复时用。
#[cfg(target_os = "windows")]
static MAIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// 记下主窗口句柄。
pub fn remember_main_window(window: &impl raw_window_handle::HasWindowHandle) {
    #[cfg(target_os = "windows")]
    if let Some(hwnd) = window_hwnd(window) {
        MAIN_HWND.store(hwnd, std::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(target_os = "macos")]
    mac_tray::bind(window);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = window;
}

/// 隐藏主窗口并保留后台运行；没有可用的恢复入口时让调用方正常退出。
pub fn hide_to_tray(window: &impl raw_window_handle::HasWindowHandle) -> bool {
    #[cfg(target_os = "windows")]
    {
        let Ok(handle) = window.window_handle() else { return false };
        if let raw_window_handle::RawWindowHandle::Win32(h) = handle.as_raw() {
            let hwnd = h.hwnd.get();
            MAIN_HWND.store(hwnd, std::sync::atomic::Ordering::Relaxed);
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                    hwnd as _,
                    windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
                );
            }
            return true;
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    let _ = window;
    #[cfg(target_os = "macos")]
    { mac_tray::hide() }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    { false }
}

/// 把主窗口显示回来（藏在托盘、最小化或被别的窗口挡住都行）并放到前台。
pub fn show_from_tray() {
    #[cfg(target_os = "macos")]
    mac_tray::show();
    #[cfg(target_os = "windows")]
    {
        let hwnd = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
        if hwnd != 0 {
            raise(hwnd);
        }
    }
}

/// 窗口句柄，交给 [`raise`] 用。
#[cfg(target_os = "windows")]
pub fn window_hwnd(window: &impl raw_window_handle::HasWindowHandle) -> Option<isize> {
    match window.window_handle().ok()?.as_raw() {
        raw_window_handle::RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

/// 显示本程序的一个窗口并放到前台，最小化的先还原。
#[cfg(target_os = "windows")]
pub fn raise(hwnd: isize) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        IsIconic, SW_RESTORE, SW_SHOW, SetForegroundWindow, ShowWindow,
    };
    unsafe {
        ShowWindow(hwnd as _, SW_SHOW);
        if IsIconic(hwnd as _) != 0 {
            ShowWindow(hwnd as _, SW_RESTORE);
        }
        SetForegroundWindow(hwnd as _);
    }
}

/// 打开“录屏与系统录音”授权页。没授权时先申请，否则列表里可能还没有 GG远程。
#[cfg(target_os = "macos")]
pub fn open_screen_capture_settings() {
    if !media_mac::host::screen_access() {
        media_mac::host::request_screen_access();
    }
    open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture");
}

/// 打开“辅助功能”授权页，没授权时同样先申请。
#[cfg(target_os = "macos")]
pub fn open_accessibility_settings() {
    if !media_mac::host::input_access() {
        media_mac::host::request_input_access();
    }
    open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility");
}

/// 用系统默认程序打开一个文件（比如用记事本打开第三方许可声明）。
pub fn open_file(path: &Path) {
    #[cfg(target_os = "windows")]
    imp::shell_open(path);
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(path).spawn();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = path;
}

/// 带参数运行安装包（会弹 UAC），见 `imp::run_installer`。
#[cfg(target_os = "windows")]
pub fn run_installer(exe: &Path, params: &str) -> anyhow::Result<()> {
    imp::run_installer(exe, params)
}

/// 用默认浏览器打开网址。
pub fn open_url(url: &str) {
    open_file(Path::new(url));
}

/// 第三方许可声明文件：安装后在程序旁边；开发时用仓库根目录那份。
pub fn third_party_notices_path() -> Option<std::path::PathBuf> {
    const NAME: &str = "THIRD-PARTY-NOTICES.txt";
    let beside_exe = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|d| d.join(NAME)));
    #[cfg(target_os = "macos")]
    if let Some(resources) = std::env::current_exe().ok().and_then(|exe| {
        Some(exe.parent()?.parent()?.join("Resources").join(NAME))
    }).filter(|path| path.is_file()) {
        return Some(resources);
    }
    let in_repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(NAME);
    beside_exe.into_iter().chain(std::iter::once(in_repo)).find(|p| p.is_file())
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::imp::QuitLatch;

    /// 托盘线程还没登记窗口句柄时就要求退出：托盘线程登记时要知道该自己退出，不能死等。
    #[test]
    fn quit_before_window_is_seen_by_tray_thread() {
        let latch = QuitLatch::default();
        assert_eq!(latch.request_quit(), None);
        assert!(!latch.publish(0x1234));
        // 再要求一次也不会拿到句柄（没人会往一个已经自己退出的窗口发消息）
        assert_eq!(latch.request_quit(), None);
    }

    /// 正常顺序：先登记再要求退出，`drop` 拿到句柄去发退出消息。
    #[test]
    fn quit_after_window_gets_handle() {
        let latch = QuitLatch::default();
        assert!(latch.publish(0x1234));
        assert_eq!(latch.request_quit(), Some(0x1234));
        assert_eq!(latch.request_quit(), None);
    }
}
