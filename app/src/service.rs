//! 系统服务：开机就运行、不用登录，锁屏和 UAC 确认框也能远程看和操作。
//!
//! 做法和 UU 远程一样：一个 LocalSystem 服务 `GGYC`（`ggyc.exe service run`）在当前控制台会话里
//! 起一个 SYSTEM 身份的代理进程（`ggyc.exe agent`，见 [`crate::agent`]），由它当被控端。只有 SYSTEM
//! 能在登录界面、锁屏和 UAC 安全桌面上截屏和注入键鼠；服务本身在 0 号会话里，看不到任何桌面，
//! 所以要借代理进程进到用户的会话里。用户登录、注销、切换用户、远程桌面接管控制台时，
//! 控制台会话会变，服务把代理换到新会话里重新起。
//!
//! 服务的数据放在 `%ProgramData%\GGYC`（[`machine_dir`]）：被控身份、允许连进来的设备列表、
//! 被控设置和临时连接码（明文）、日志，都只有 SYSTEM 和管理员能读；普通用户只能读被控身份的公钥
//! （`host-id`，界面配对时要告诉对方）。界面进程通过命名管道 [`PIPE_NAME`] 和代理通信
//! （只有 SYSTEM 和管理员能连），不直接读这个目录里别的文件。

use std::{
    ffi::c_void,
    os::windows::io::{OwnedHandle, AsRawHandle, FromRawHandle},
    mem::{size_of, zeroed},
    path::PathBuf,
    ptr::{null, null_mut},
    sync::atomic::{AtomicPtr, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use peerlink::EndpointId;
use peerlink::Store;
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_SERVICE_DOES_NOT_EXIST, GetLastError, HANDLE, WAIT_OBJECT_0},
    Security::{
        DuplicateTokenEx, SID_AND_ATTRIBUTES, TOKEN_MANDATORY_LABEL, TokenIntegrityLevel,
        SecurityIdentification, SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY,
        TOKEN_DUPLICATE, TOKEN_QUERY, TokenPrimary, TokenSessionId,
    },
    System::{
        Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
        RemoteDesktop::{ProcessIdToSessionId, WTSGetActiveConsoleSessionId},
        Services::*,
        Threading::{
            CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessAsUserW, GetCurrentProcess,
            GetExitCodeProcess, OpenProcessToken, PROCESS_INFORMATION, STARTUPINFOW, SetEvent, TerminateProcess,
            WaitForMultipleObjects, WaitForSingleObject,
        },
    },
};

pub const SERVICE_NAME: &str = "GGYC";
pub(crate) const VIDEO_RESTART_EXIT: u32 = 75;
pub(crate) use crate::host::VIDEO_RESTART_COOLDOWN;
const DISPLAY_NAME: &str = "GG远程 服务";
const DESCRIPTION: &str = "让本机在开机未登录、锁屏和 UAC 确认框时也能被已配对的设备远程控制。停止后只能在登录后由 GG远程 主程序被控。";

/// 界面和代理之间的命名管道。
pub const PIPE_NAME: &str = r"\\.\pipe\ggyc-agent";

/// 服务的数据目录，可用环境变量 `GGYC_MACHINE_HOME` 覆盖（测试用）。
pub(crate) fn debug_machine_home() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    { std::env::var_os("GGYC_MACHINE_HOME").map(PathBuf::from) }
    #[cfg(not(debug_assertions))]
    { None }
}

pub fn machine_dir() -> PathBuf {
    if let Some(p) = debug_machine_home() {
        return p;
    }
    use windows_sys::Win32::{System::Com::CoTaskMemFree, UI::Shell::{FOLDERID_ProgramData, SHGetKnownFolderPath}};
    use std::os::windows::ffi::OsStringExt;
    let base = unsafe {
        let mut ptr = null_mut();
        if SHGetKnownFolderPath(&FOLDERID_ProgramData, 0, null_mut(), &mut ptr) >= 0 && !ptr.is_null() {
            let mut len = 0;
            while *ptr.add(len) != 0 { len += 1; }
            let path = PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(ptr, len)));
            CoTaskMemFree(ptr.cast());
            path
        } else {
            PathBuf::from(r"C:\ProgramData")
        }
    };
    base.join("GGYC")
}

/// 被控身份的公钥文件（谁都能读，界面配对时要告诉对方）。
fn host_id_path() -> PathBuf {
    machine_dir().join("host-id")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseServiceHandle(self.0) };
        }
    }
}

fn open_manager(access: u32) -> Result<ScHandle> {
    let h = unsafe { OpenSCManagerW(null(), null(), access) };
    if h.is_null() {
        bail!("打开服务管理器失败（错误 {}）", unsafe { GetLastError() });
    }
    Ok(ScHandle(h))
}

fn open_service(mgr: &ScHandle, access: u32) -> Result<Option<ScHandle>> {
    let name = wide(SERVICE_NAME);
    let h = unsafe { OpenServiceW(mgr.0, name.as_ptr(), access) };
    if !h.is_null() {
        return Ok(Some(ScHandle(h)));
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) {
        Ok(None)
    } else {
        Err(err).context("无法确认 GGYC 系统服务状态")
    }
}

/// 只有 SCM 明确报告服务不存在时才能跳过机器端授权同步。
pub(crate) fn check_installed() -> Result<bool> {
    let mgr = open_manager(SC_MANAGER_CONNECT)?;
    Ok(open_service(&mgr, SERVICE_QUERY_STATUS)?.is_some())
}

/// 只用于显示状态。会影响授权和身份选择的操作使用 check_installed。
pub fn installed() -> bool {
    check_installed().unwrap_or(false)
}

pub fn running() -> bool {
    let Ok(m) = open_manager(SC_MANAGER_CONNECT) else { return false };
    let Ok(Some(s)) = open_service(&m, SERVICE_QUERY_STATUS) else { return false };
    let mut st: SERVICE_STATUS = unsafe { zeroed() };
    unsafe { QueryServiceStatus(s.0, &mut st) != 0 && st.dwCurrentState == SERVICE_RUNNING }
}

/// 装了系统服务时，本机的被控身份（配对时告诉对方）；没装时返回 `None`（被控身份就是主控身份）。
pub fn host_id() -> Option<EndpointId> {
    if !installed() {
        return None;
    }
    std::fs::read_to_string(host_id_path()).ok()?.trim().parse().ok()
}

mod security;
pub(crate) use security::{Descriptor, create_private_dir};

/// Set all permissions before opening logs or loading existing credentials.
pub fn prepare_machine_dir() -> Result<EndpointId> {
    let dir = machine_dir();
    let verified = security::prepare(&dir)?;
    let store = Store::at(dir.clone())?;
    let id = store.secret_key()?.public();
    let hid = dir.join("host-id");
    if std::fs::read_to_string(&hid).ok().as_deref().map(str::trim) != Some(id.to_string().as_str()) {
        peerlink::store::write_atomic(&hid, id.to_string().as_bytes())?;
    }
    verified.protect_created_files()?;
    Ok(id)
}

/// 安装或更新本机服务。
pub fn install() -> Result<()> {
    let id = prepare_machine_dir()?;
    let exe = std::env::current_exe()?;
    // 服务要用窗口版的 ggyc.exe（命令行版会给代理进程带一个控制台）
    let gui_exe = exe.with_file_name("ggyc.exe");
    let exe = if gui_exe.exists() { gui_exe } else { exe };
    let cmd = wide(&format!("\"{}\" service run", exe.display()));
    let mgr = open_manager(SC_MANAGER_ALL_ACCESS).context("需要管理员权限")?;
    let name = wide(SERVICE_NAME);
    let display = wide(DISPLAY_NAME);
    let svc = match open_service(&mgr, SERVICE_ALL_ACCESS)? {
        Some(svc) => {
            let ok = unsafe {
                ChangeServiceConfigW(
                    svc.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    cmd.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    null(),
                    null(),
                    display.as_ptr(),
                )
            };
            if ok == 0 {
                bail!("更新服务配置失败（错误 {}）", unsafe { GetLastError() });
            }
            svc
        }
        None => {
            let h = unsafe {
                CreateServiceW(
                    mgr.0,
                    name.as_ptr(),
                    display.as_ptr(),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    cmd.as_ptr(),
                    null(),
                    null_mut(),
                    null(),
                    null(), // LocalSystem
                    null(),
                )
            };
            if h.is_null() {
                bail!("创建服务失败（错误 {}）", unsafe { GetLastError() });
            }
            ScHandle(h)
        }
    };
    unsafe {
        let mut desc_w = wide(DESCRIPTION);
        let desc = SERVICE_DESCRIPTIONW { lpDescription: desc_w.as_mut_ptr() };
        ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_DESCRIPTION, &desc as *const _ as *const c_void);
        // 崩溃了 5 秒后自动重启，一天后重新计数
        let mut actions = [
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 30000 },
        ];
        let fa = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 86400,
            lpRebootMsg: null_mut(),
            lpCommand: null_mut(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        ChangeServiceConfig2W(svc.0, SERVICE_CONFIG_FAILURE_ACTIONS, &fa as *const _ as *const c_void);
    }
    stop_service(&svc)?;
    if unsafe { StartServiceW(svc.0, 0, null()) } == 0 {
        bail!("启动服务失败（错误 {}）", unsafe { GetLastError() });
    }
    diag::log!("service: installed and started, host id {id}");
    println!("系统服务已安装并启动，被控身份 {id}");
    Ok(())
}

/// 停止并删除服务。数据目录（被控身份、设备列表）留着，重新安装后不用重新配对。需要管理员权限。
pub fn uninstall() -> Result<()> {
    let mgr = open_manager(SC_MANAGER_ALL_ACCESS).context("需要管理员权限")?;
    let Some(svc) = open_service(&mgr, SERVICE_ALL_ACCESS)? else {
        println!("系统服务没有安装");
        return Ok(());
    };
    stop_service(&svc)?;
    if unsafe { DeleteService(svc.0) } == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_SERVICE_DOES_NOT_EXIST {
            bail!("删除服务失败（错误 {err}）");
        }
    }
    println!("系统服务已删除");
    Ok(())
}

/// 托盘命令只重启已经安装的 GGYC，不改启动方式、服务身份或配对信息。
pub(crate) fn restart() -> Result<()> {
    let mgr = open_manager(SC_MANAGER_CONNECT)?;
    let svc = open_service(&mgr, SERVICE_QUERY_STATUS | SERVICE_START | SERVICE_STOP)
        .context("请以管理员身份运行 GG远程")?
        .context("本机没有安装 GG远程 服务")?;
    stop_service(&svc)?;
    if unsafe { StartServiceW(svc.0, 0, null()) } == 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(windows_sys::Win32::Foundation::ERROR_SERVICE_ALREADY_RUNNING as i32) {
            return Err(err).context("启动 GG远程 服务失败");
        }
    }
    Ok(())
}

/// 停止服务并等它停下（最多 20 秒）。
fn stop_service(svc: &ScHandle) -> Result<()> {
    let mut st: SERVICE_STATUS = unsafe { zeroed() };
    let started = Instant::now();
    let mut sent = false;
    loop {
        if unsafe { QueryServiceStatus(svc.0, &mut st) } == 0 {
            return Err(std::io::Error::last_os_error()).context("读取服务状态失败");
        }
        if st.dwCurrentState == SERVICE_STOPPED { return Ok(()); }
        if !sent && !matches!(st.dwCurrentState, SERVICE_STOP_PENDING | SERVICE_START_PENDING) {
            if unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) } == 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(windows_sys::Win32::Foundation::ERROR_SERVICE_NOT_ACTIVE as i32) {
                    return Err(err).context("停止服务失败");
                }
            }
            sent = true;
        }
        if started.elapsed() >= Duration::from_secs(20) { bail!("停止服务超时"); }
        std::thread::sleep(Duration::from_millis(200));
    }
}

static STATUS_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
/// 收到“停止”时置位
static SIGNALS: std::sync::Mutex<Option<(OwnedHandle, OwnedHandle)>> = std::sync::Mutex::new(None);

fn event(manual: bool, name: Option<&[u16]>) -> Result<OwnedHandle> {
    unsafe {
        let h = CreateEventW(null(), i32::from(manual), 0, name.map_or(null(), |n| n.as_ptr()));
        if h.is_null() { return Err(std::io::Error::last_os_error().into()); }
        let existed = name.is_some() && GetLastError() == windows_sys::Win32::Foundation::ERROR_ALREADY_EXISTS;
        let handle = OwnedHandle::from_raw_handle(h);
        if existed { bail!("停止事件已存在"); }
        Ok(handle)
    }
}

fn report(state: SERVICE_STATUS_CURRENT_STATE, exit_code: u32) {
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        },
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_RUNNING || state == SERVICE_STOPPED { 0 } else { 10000 },
    };
    let handle = STATUS_HANDLE.load(Ordering::SeqCst);
    if !handle.is_null() { unsafe { SetServiceStatus(handle, &st) }; }
}

unsafe extern "system" fn control_handler(control: u32, _ty: u32, _data: *mut c_void, _ctx: *mut c_void) -> u32 {
    let slot = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    let Some((stop, wake)) = slot.as_ref() else { return 0 };
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report(SERVICE_STOP_PENDING, 0);
            unsafe { SetEvent(stop.as_raw_handle()) };
            0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            unsafe { SetEvent(wake.as_raw_handle()) };
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
    let name = wide(SERVICE_NAME);
    // Publish live handles before registering the callback. Its mutex also
    // prevents an in-flight callback from using a closed/recycled handle.
    let signals = event(true, None).and_then(|stop| Ok((stop, event(false, None)?)));
    let handles = signals.as_ref().ok().map(|(stop, wake)| (stop.as_raw_handle(), wake.as_raw_handle()));
    *SIGNALS.lock().unwrap_or_else(|e| e.into_inner()) = signals.ok();
    let h = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control_handler), null()) };
    if h.is_null() {
        SIGNALS.lock().unwrap_or_else(|e| e.into_inner()).take();
        return;
    }
    STATUS_HANDLE.store(h, Ordering::SeqCst);
    report(SERVICE_START_PENDING, 0);
    let outcome = (|| -> Result<()> {
        let (stop, wake) = handles.context("初始化服务事件失败")?;
        prepare_machine_dir()?;
        diag::init(&machine_dir().join("logs"), "service")?;
        diag::log!("service: GGYC {} starting", env!("CARGO_PKG_VERSION"));
        if unsafe { WaitForSingleObject(stop, 0) } == WAIT_OBJECT_0 { return Ok(()); }
        report(SERVICE_RUNNING, 0);
        supervise(stop, wake)
    })();
    if let Err(err) = &outcome { diag::warn!("service: stopped with error: {err:#}"); }
    SIGNALS.lock().unwrap_or_else(|e| e.into_inner()).take();
    report(SERVICE_STOPPED, if outcome.is_ok() { 0 } else { windows_sys::Win32::Foundation::ERROR_GEN_FAILURE });
    STATUS_HANDLE.store(null_mut(), Ordering::SeqCst);
}

pub fn run() -> Result<()> {
    let mut name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW { lpServiceName: null_mut(), lpServiceProc: None },
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        bail!("只能由服务管理器启动（错误 {}）；安装用 ggyc-cli service install", unsafe { GetLastError() });
    }
    diag::log!("service: stopped");
    Ok(())
}

/// 正在运行的代理进程。
struct Agent {
    process: HANDLE,
    stop: OwnedHandle,
    pid: u32,
    session: u32,
    started: Instant,
}

impl Agent {
    fn exited(&self) -> Option<u32> {
        if unsafe { WaitForSingleObject(self.process, 0) } != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0u32;
        unsafe { GetExitCodeProcess(self.process, &mut code) };
        Some(code)
    }

    fn stop(self) {
        unsafe {
            SetEvent(self.stop.as_raw_handle());
            if WaitForSingleObject(self.process, 8000) != WAIT_OBJECT_0 {
                diag::warn!("service: agent did not stop in time, terminating pid={}", self.pid);
                TerminateProcess(self.process, 1);
                WaitForSingleObject(self.process, 2000);
            }
            CloseHandle(self.process);
        }
    }
}

/// 正常的显卡恢复只跳过一次崩溃退避。即使新代理马上退出，也不能丢掉父进程的冷却期限。
fn agent_retry_at(code: u32, started: Instant, now: Instant, gpu_retry_at: &mut Instant) -> Instant {
    if code == VIDEO_RESTART_EXIT && now >= *gpu_retry_at {
        *gpu_retry_at = now + VIDEO_RESTART_COOLDOWN;
        diag::log!("service: restarting agent to refresh video devices");
    } else if now.saturating_duration_since(started) < Duration::from_secs(30) {
        return now + Duration::from_secs(5);
    }
    now
}

/// 控制台换了会话，代理要跟过去重开。`u32::MAX` 是正在切换、哪个会话都还没接上。
fn session_moved(agent: u32, console: u32) -> bool {
    console != u32::MAX && agent != console
}

/// 现在能不能起代理。
fn may_start_agent(console: u32, now: Instant, retry_at: Instant) -> bool {
    console != u32::MAX && now >= retry_at
}

fn supervise(stop: HANDLE, wake: HANDLE) -> Result<()> {
    let mut agent: Option<Agent> = None;
    // 冷却期由父进程保存。驱动一直坏时，新代理仍能监听、接受配置和网络测试。
    let mut gpu_retry_at = Instant::now();
    // 代理刚起来就退出时等一会儿再起，免得出问题时不停地重启
    let mut retry_at = Instant::now();
    loop {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if let Some(a) = &agent {
            if let Some(code) = a.exited() {
                diag::warn!("service: agent pid={} exited with code {code} after {:?}", a.pid, a.started.elapsed());
                retry_at = agent_retry_at(code, a.started, Instant::now(), &mut gpu_retry_at);
                unsafe { CloseHandle(a.process) };
                agent = None;
            } else if session_moved(a.session, session) {
                diag::log!("service: console session changed {} -> {session}, restarting agent", a.session);
                agent.take().unwrap().stop();
            }
        }
        if agent.is_none() && may_start_agent(session, Instant::now(), retry_at) {
            match spawn_agent(session, gpu_retry_at.saturating_duration_since(Instant::now())) {
                Ok(a) => {
                    diag::log!("service: agent started pid={} session={session}", a.pid);
                    agent = Some(a);
                }
                Err(err) => {
                    diag::warn!("service: starting agent in session {session} failed: {err:#}");
                    retry_at = Instant::now() + Duration::from_secs(5);
                }
            }
        }
        // 代理退出后立即唤醒，不让重连中的控制端再等一轮两秒的会话轮询。
        let handles = [stop, wake, agent.as_ref().map_or(null_mut(), |a| a.process)];
        let count = if agent.is_some() { 3 } else { 2 };
        let r = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, 2000) };
        if r == WAIT_OBJECT_0 { break; }
        if r == windows_sys::Win32::Foundation::WAIT_FAILED {
            let err = std::io::Error::last_os_error();
            if let Some(a) = agent.take() { a.stop(); }
            return Err(err).context("等待服务事件失败");
        }
    }
    if let Some(a) = agent {
        diag::log!("service: stopping agent pid={}", a.pid);
        a.stop();
    }
    Ok(())
}

/// 复制服务自己的 SYSTEM 令牌，改到 `session` 会话里，在那里的 `winsta0\default` 桌面上起代理。
fn spawn_agent(session: u32, gpu_cooldown: Duration) -> Result<Agent> {
    let exe = std::env::current_exe()?;
    let mut guid = windows_sys::core::GUID::default();
    if unsafe { windows_sys::Win32::System::Com::CoCreateGuid(&mut guid) } < 0 {
        bail!("生成代理退出事件名失败");
    }
    let event_name = format!(r"Global\GGYC.Stop.{}-{}-{}-{}", guid.data1, guid.data2, guid.data3, u64::from_le_bytes(guid.data4));
    let stop = event(true, Some(&wide(&event_name)))?;
    let secs = gpu_cooldown.as_secs() + u64::from(gpu_cooldown.subsec_nanos() != 0);
    let mut cmd = wide(&format!("\"{}\" agent --stop-event {event_name} --gpu-cooldown-secs {secs}", exe.display()));
    unsafe {
        let mut own: HANDLE = null_mut();
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_SESSIONID | TOKEN_ADJUST_DEFAULT,
            &mut own,
        ) == 0
        {
            bail!("打开服务令牌失败（错误 {}）", GetLastError());
        }
        let mut tok: HANDLE = null_mut();
        let dup = DuplicateTokenEx(own, 0x0200_0000 /* MAXIMUM_ALLOWED */, null(), SecurityIdentification, TokenPrimary, &mut tok);
        CloseHandle(own);
        if dup == 0 {
            bail!("复制令牌失败（错误 {}）", GetLastError());
        }
        let sid = session;
        if SetTokenInformation(tok, TokenSessionId, &sid as *const u32 as *const c_void, size_of::<u32>() as u32) == 0 {
            let err = GetLastError();
            CloseHandle(tok);
            bail!("设置令牌会话失败（错误 {err}）");
        }
        let mut env: *mut c_void = null_mut();
        CreateEnvironmentBlock(&mut env, tok, 0);
        let mut desktop = wide("winsta0\\default");
        let mut si: STARTUPINFOW = zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
        let mut pi: PROCESS_INFORMATION = zeroed();
        let workdir = exe.parent().map(|p| wide(&p.to_string_lossy()));
        let ok = CreateProcessAsUserW(
            tok,
            null(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env,
            workdir.as_ref().map_or(null(), |w| w.as_ptr()),
            &si,
            &mut pi,
        );
        let err = GetLastError();
        if !env.is_null() {
            DestroyEnvironmentBlock(env);
        }
        CloseHandle(tok);
        if ok == 0 {
            bail!("启动代理失败（错误 {err}）");
        }
        CloseHandle(pi.hThread);
        let mut actual = u32::MAX;
        ProcessIdToSessionId(pi.dwProcessId, &mut actual);
        Ok(Agent { process: pi.hProcess, stop, pid: pi.dwProcessId, session: actual, started: Instant::now() })
    }
}

// Create the prompt with the logged-in user's token. This child is scoped to
// the approval future: cancellation or the original deadline closes it.
pub(crate) struct UserPrompt(Option<std::os::windows::io::OwnedHandle>);

impl UserPrompt {
    pub(crate) fn poll_exit(&mut self) -> Result<Option<u32>> {
        use std::os::windows::io::AsRawHandle;
        let Some(process) = self.0.as_ref() else { return Ok(None) };
        unsafe {
            let h = process.as_raw_handle();
            match WaitForSingleObject(h, 0) {
                windows_sys::Win32::Foundation::WAIT_TIMEOUT => return Ok(None),
                WAIT_OBJECT_0 => {}
                _ => return Err(std::io::Error::last_os_error().into()),
            }
            let mut code = 0;
            if GetExitCodeProcess(h, &mut code) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            self.0.take();
            Ok(Some(code))
        }
    }
}

impl Drop for UserPrompt {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        if let Some(process) = &self.0 {
            unsafe { TerminateProcess(process.as_raw_handle(), crate::prompt::EXIT_DENY as u32); }
        }
    }
}

/// 当前控制台会话里登录用户的普通权限令牌。只有 SYSTEM 能取到，没人登录时报错。
pub(crate) fn console_user_token() -> Result<OwnedHandle> {
    use windows_sys::Win32::System::RemoteDesktop::WTSQueryUserToken;
    unsafe {
        let mut session = u32::MAX;
        if ProcessIdToSessionId(std::process::id(), &mut session) == 0
            || session == 0 || session != WTSGetActiveConsoleSessionId() {
            bail!("没有可用的交互会话");
        }
        let mut token = null_mut();
        if WTSQueryUserToken(session, &mut token) == 0 {
            bail!("无法取得登录用户的令牌（错误 {}）", GetLastError());
        }
        Ok(OwnedHandle::from_raw_handle(token))
    }
}

/// 以 `user` 的身份起进程时用的环境变量，见 [`prompt_environment`]。
pub(crate) fn user_environment(user: &OwnedHandle, exe: &std::path::Path) -> Result<Vec<u16>> {
    let mut block = null_mut();
    let user_vars = unsafe {
        if CreateEnvironmentBlock(&mut block, user.as_raw_handle(), 0) == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let vars = environment_entries(block as *const u16);
        DestroyEnvironmentBlock(block);
        vars
    };
    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let exe_dir = exe.parent().map(|p| p.display().to_string()).unwrap_or_default();
    Ok(prompt_environment(user_vars, std::env::vars(), &exe_dir, &system_root))
}

pub(crate) fn start_user_prompt(peer: &str, timeout: u32) -> Result<UserPrompt> {
    let exe = std::env::current_exe()?;
    let app = wide(&exe.to_string_lossy());
    // The name is a display label, never an executable path or a command option.
    let label = stream_proto::chain::display_name(peer).replace('"', "”").replace('\\', "＼");
    let mut cmd = wide(&format!("\"{}\" prompt-allow --peer=\"{label}\" --timeout={timeout}", exe.display()));
    unsafe {
        let user = console_user_token()?;
        // The user's own token runs at medium integrity, where any program of the
        // same user could click "Allow" with SendInput or inject into the prompt.
        // Raise a copy to high integrity so UIPI and the no-write-up label keep
        // medium processes out, while the prompt keeps only the user's rights.
        let mut raised: HANDLE = null_mut();
        if DuplicateTokenEx(user.as_raw_handle(), 0x0200_0000 /* MAXIMUM_ALLOWED */, null(),
            SecurityIdentification, TokenPrimary, &mut raised) == 0 {
            bail!("复制登录用户令牌失败（错误 {}）", GetLastError());
        }
        let token = OwnedHandle::from_raw_handle(raised);
        let mut high = HIGH_INTEGRITY_SID;
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES { Sid: high.0.as_mut_ptr().cast(), Attributes: SE_GROUP_INTEGRITY },
        };
        if SetTokenInformation(token.as_raw_handle(), TokenIntegrityLevel, (&label as *const TOKEN_MANDATORY_LABEL).cast(),
            (size_of::<TOKEN_MANDATORY_LABEL>() + size_of::<HighSid>()) as u32) == 0 {
            bail!("无法提高确认窗口的完整性级别（错误 {}）", GetLastError());
        }
        // User environment variables are writable from medium integrity. Keep
        // them from steering DLL or plugin loading in the raised prompt.
        let mut env = user_environment(&user, &exe)?;
        let mut desktop = wide("winsta0\\default");
        let mut si: STARTUPINFOW = zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
        let mut pi: PROCESS_INFORMATION = zeroed();
        let dir = exe.parent().map(|p| wide(&p.to_string_lossy()));
        let ok = CreateProcessAsUserW(token.as_raw_handle(), app.as_ptr(), cmd.as_mut_ptr(), null(), null(),
            0, CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT, env.as_mut_ptr().cast(),
            dir.as_ref().map_or(null(), |d| d.as_ptr()), &si, &mut pi);
        let err = GetLastError();
        if ok == 0 { bail!("无法以登录用户身份启动确认窗口（错误 {err}）"); }
        CloseHandle(pi.hThread);
        Ok(UserPrompt(Some(OwnedHandle::from_raw_handle(pi.hProcess))))
    }
}

/// S-1-16-12288 (Mandatory Label\High Mandatory Level), laid out as a SID.
#[derive(Clone, Copy)]
#[repr(C, align(4))]
struct HighSid([u8; 12]);
const HIGH_INTEGRITY_SID: HighSid = HighSid([1, 1, 0, 0, 0, 0, 0, 16, 0x00, 0x30, 0, 0]);
const SE_GROUP_INTEGRITY: u32 = 0x20;

/// Variables of the machine, taken from the service's own environment.
const SYSTEM_VARS: &[&str] = &[
    "ALLUSERSPROFILE", "CommonProgramFiles", "CommonProgramFiles(x86)", "CommonProgramW6432", "COMPUTERNAME",
    "ComSpec", "NUMBER_OF_PROCESSORS", "OS", "PATHEXT", "PROCESSOR_ARCHITECTURE", "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL", "PROCESSOR_REVISION", "ProgramData", "ProgramFiles", "ProgramFiles(x86)", "ProgramW6432",
    "PUBLIC", "SystemDrive", "SystemRoot", "windir",
];
/// Variables that describe the user's profile; they only point at places the user can already write.
const USER_VARS: &[&str] = &[
    "APPDATA", "HOMEDRIVE", "HOMEPATH", "LOCALAPPDATA", "TEMP", "TMP", "USERDOMAIN", "USERNAME", "USERPROFILE",
];

/// Splits a `KEY=VALUE\0...\0\0` environment block.
///
/// # Safety
/// `block` must be a valid, double-NUL-terminated UTF-16 environment block or null.
unsafe fn environment_entries(block: *const u16) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if block.is_null() {
        return out;
    }
    let mut p = block;
    loop {
        let mut len = 0;
        while unsafe { *p.add(len) } != 0 { len += 1; }
        if len == 0 { break; }
        let entry = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) });
        // Hidden per-drive entries such as `=C:=C:\` start with '='.
        let first = entry.chars().next().map_or(0, char::len_utf8);
        if let Some((k, v)) = entry[first..].split_once('=') {
            out.push((format!("{}{k}", &entry[..first]), v.to_string()));
        }
        p = unsafe { p.add(len + 1) };
    }
    out
}

/// Builds the prompt's environment from an allow-list, with a `PATH` that only
/// names the install directory and the system directories.
fn prompt_environment(
    user: impl IntoIterator<Item = (String, String)>,
    service: impl IntoIterator<Item = (String, String)>,
    exe_dir: &str,
    system_root: &str,
) -> Vec<u16> {
    let pick = |names: &[&str], vars: Vec<(String, String)>| -> Vec<(String, String)> {
        vars.into_iter().filter(|(k, _)| names.iter().any(|n| n.eq_ignore_ascii_case(k))).collect()
    };
    let mut vars = pick(SYSTEM_VARS, service.into_iter().collect());
    vars.extend(pick(USER_VARS, user.into_iter().collect()));
    let path = [exe_dir.to_string(), format!(r"{system_root}\System32"), system_root.to_string(),
        format!(r"{system_root}\System32\Wbem")];
    vars.push(("PATH".into(), path.iter().filter(|p| !p.is_empty()).cloned().collect::<Vec<_>>().join(";")));
    // CreateProcess expects the block sorted by name, case-insensitively.
    vars.sort_by_key(|(k, _)| k.to_uppercase());
    vars.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
    let mut block: Vec<u16> = Vec::new();
    for (k, v) in vars {
        block.extend(format!("{k}={v}").encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

#[cfg(test)]
#[test]
fn only_the_first_gpu_restart_bypasses_the_crash_backoff() {
    let start = Instant::now();
    let mut allowed_at = start;
    let exit = start + Duration::from_secs(1);
    assert!(agent_retry_at(1, start, exit, &mut allowed_at) > exit);
    assert_eq!(allowed_at, start);
    assert_eq!(agent_retry_at(VIDEO_RESTART_EXIT, start, exit, &mut allowed_at), exit);
    let deadline = exit + VIDEO_RESTART_COOLDOWN;
    assert_eq!(allowed_at, deadline);
    let next = exit + Duration::from_secs(1);
    assert!(agent_retry_at(VIDEO_RESTART_EXIT, exit, next, &mut allowed_at) > next);
    assert_eq!(allowed_at, deadline);
    assert_eq!(agent_retry_at(VIDEO_RESTART_EXIT, deadline, deadline, &mut allowed_at), deadline);
    assert_eq!(allowed_at, deadline + VIDEO_RESTART_COOLDOWN);
}

#[cfg(test)]
#[test]
fn the_agent_follows_the_console_session() {
    assert!(!session_moved(1, 1));
    assert!(session_moved(1, 2));
    // 切换途中先不动
    assert!(!session_moved(1, u32::MAX));
    let now = Instant::now();
    assert!(may_start_agent(2, now, now));
    assert!(!may_start_agent(u32::MAX, now, now));
    assert!(!may_start_agent(2, now, now + Duration::from_secs(5)));
}

#[cfg(test)]
mod prompt_env_tests {
    use super::{environment_entries, prompt_environment, HIGH_INTEGRITY_SID};

    fn decode(block: &[u16]) -> Vec<String> {
        block.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
    }

    #[test]
    fn user_controlled_search_paths_do_not_reach_the_raised_prompt() {
        let user = vec![
            ("PATH".into(), r"C:\Users\u\evil".into()),
            ("GST_PLUGIN_PATH".into(), r"C:\Users\u\plugins".into()),
            ("SystemRoot".into(), r"C:\Users\u\fake".into()),
            ("LOCALAPPDATA".into(), r"C:\Users\u\AppData\Local".into()),
            ("TEMP".into(), r"C:\Users\u\Temp".into()),
        ];
        let service = vec![
            ("SystemRoot".into(), r"C:\Windows".into()),
            ("Path".into(), r"C:\Windows\system32;D:\tools".into()),
            ("GSTREAMER_1_0_ROOT_MSVC_X86_64".into(), r"D:\gst".into()),
        ];
        let vars = decode(&prompt_environment(user, service, r"C:\Program Files\GGYC", r"C:\Windows"));
        assert!(vars.contains(&r"SystemRoot=C:\Windows".to_string()));
        assert!(vars.contains(&r"LOCALAPPDATA=C:\Users\u\AppData\Local".to_string()));
        assert!(vars.contains(&r"PATH=C:\Program Files\GGYC;C:\Windows\System32;C:\Windows;C:\Windows\System32\Wbem".to_string()));
        assert!(!vars.iter().any(|v| v.contains("evil") || v.contains("plugins") || v.contains("fake") || v.contains("GST")));
        assert_eq!(vars.iter().filter(|v| v.to_uppercase().starts_with("PATH=")).count(), 1);
        let mut sorted = vars.clone();
        sorted.sort_by_key(|v| v.split('=').next().unwrap().to_uppercase());
        assert_eq!(vars, sorted);
    }

    #[test]
    fn environment_blocks_keep_hidden_drive_entries_and_stop_at_the_terminator() {
        let raw: Vec<u16> = "=C:=C:\\x\0A=1\0B=x=y\0\0junk=1\0\0".encode_utf16().collect();
        let got = unsafe { environment_entries(raw.as_ptr()) };
        assert_eq!(got, vec![("=C:".into(), "C:\\x".into()), ("A".into(), "1".into()), ("B".into(), "x=y".into())]);
    }

    #[test]
    fn the_raised_label_is_high_integrity() {
        // revision 1, one sub-authority, authority 16 (mandatory label), RID 0x3000
        assert_eq!(HIGH_INTEGRITY_SID.0[..8], [1, 1, 0, 0, 0, 0, 0, 16]);
        assert_eq!(u32::from_le_bytes(HIGH_INTEGRITY_SID.0[8..].try_into().unwrap()), 0x3000);
    }
}
