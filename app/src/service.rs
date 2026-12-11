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
    mem::{size_of, zeroed},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::atomic::{AtomicPtr, Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use peerlink::EndpointId;
use peerlink::Store;
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_SERVICE_DOES_NOT_EXIST, GetLastError, HANDLE, LocalFree, WAIT_OBJECT_0},
    Security::{
        ACL,
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
        },
        DACL_SECURITY_INFORMATION, DuplicateTokenEx, GetSecurityDescriptorDacl, GetSecurityDescriptorOwner,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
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
const DISPLAY_NAME: &str = "GG远程 服务";
const DESCRIPTION: &str = "让本机在开机未登录、锁屏和 UAC 确认框时也能被已配对的设备远程控制。停止后只能在登录后由 GG远程 主程序被控。";

/// 界面和代理之间的命名管道。
pub const PIPE_NAME: &str = r"\\.\pipe\ggyc-agent";

/// 服务的数据目录，可用环境变量 `GGYC_MACHINE_HOME` 覆盖（测试用）。
pub fn machine_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("GGYC_MACHINE_HOME") {
        return PathBuf::from(p);
    }
    let base = std::env::var_os("ProgramData").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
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

fn open_service(mgr: &ScHandle, access: u32) -> Option<ScHandle> {
    let name = wide(SERVICE_NAME);
    let h = unsafe { OpenServiceW(mgr.0, name.as_ptr(), access) };
    (!h.is_null()).then_some(ScHandle(h))
}

/// 系统服务装了没有（不管在不在运行）。
pub fn installed() -> bool {
    open_manager(SC_MANAGER_CONNECT).ok().is_some_and(|m| open_service(&m, SERVICE_QUERY_STATUS).is_some())
}

/// 系统服务在不在运行。
pub fn running() -> bool {
    let Ok(m) = open_manager(SC_MANAGER_CONNECT) else { return false };
    let Some(s) = open_service(&m, SERVICE_QUERY_STATUS) else { return false };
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

// ─── 数据目录和权限 ──────────────────────────────────────────────────────────

/// 数据目录的权限：SYSTEM 和管理员完全控制，并且继承给里面新建的文件和子目录（OICI）；
/// 普通用户只有这个目录本身的“遍历、读属性”（0x1000a0 = SYNCHRONIZE | FILE_TRAVERSE | FILE_READ_ATTRIBUTES），
/// 不能列目录、不继承：里面新建的文件（明文临时连接码 host-state.json、devices.json、日志、首次生成的
/// secret.key）一创建出来就只有 SYSTEM 和管理员能读，没有“先建好再改权限”之间的空档。
/// O:BA：所有者改成管理员组（目录如果是别人抢先建的，所有者不再是那个人）。
const DIR_SDDL: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;0x1000a0;;;BU)";

/// 设备身份私钥：只有 SYSTEM 和管理员能读写。
const SECRET_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";

/// 被控身份的公钥：普通用户也能读（界面以普通权限运行时配对要用）。
const HOST_ID_SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;BU)";

/// 用 SDDL 设置文件或目录的访问权限（替换掉继承来的权限；SDDL 里有 `O:` 时顺便改所有者）。
///
/// 用 `SetNamedSecurityInfoW`：设置目录时，它会把新的可继承权限重新传给目录里已有的文件和子目录
/// （`SetFileSecurityW` 不会，旧版本建的文件会一直留着当初继承来的“普通用户可读”）。自己有
/// 受保护权限的文件（如 secret.key）不受影响。
fn set_acl(path: &Path, sddl: &str) -> Result<()> {
    let sddl_w = wide(sddl);
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl_w.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) == 0 {
            bail!("权限描述无效（错误 {}）", GetLastError());
        }
        let (mut present, mut defaulted) = (0, 0);
        let mut dacl: *mut ACL = null_mut();
        let mut owner: PSID = null_mut();
        if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0 || present == 0 {
            LocalFree(sd as _);
            bail!("权限描述里没有访问列表");
        }
        GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted);
        let p = wide(&path.to_string_lossy());
        let err = SetNamedSecurityInfoW(
            p.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            dacl,
            null(),
        );
        // 所有者单独设，失败了不影响权限（要有对应的特权；SYSTEM 和管理员一般都有）
        let owner_err = if owner.is_null() {
            0
        } else {
            SetNamedSecurityInfoW(p.as_ptr(), SE_FILE_OBJECT, OWNER_SECURITY_INFORMATION, owner, null_mut(), null(), null())
        };
        LocalFree(sd as _);
        if err != 0 {
            bail!("设置 {} 的权限失败（错误 {err}）", path.display());
        }
        if owner_err != 0 {
            diag::warn!("service: setting owner of {} failed (error {owner_err})", path.display());
        }
    }
    Ok(())
}

/// 准备服务的数据目录：只有 SYSTEM 和管理员能读写（见 [`DIR_SDDL`]），普通用户只能读被控身份的公钥。
/// 第一次时生成被控身份。返回被控身份的公钥。
pub fn prepare_machine_dir() -> Result<EndpointId> {
    let dir = machine_dir();
    std::fs::create_dir_all(&dir).with_context(|| format!("创建 {} 失败", dir.display()))?;
    // 一定要在生成私钥、写任何文件之前设好：之后新建的文件一创建就继承这份权限
    set_acl(&dir, DIR_SDDL)?;
    let store = Store::at(dir.clone())?;
    let id = store.secret_key()?.public();
    // 旧版本建的私钥（继承过普通用户可读）也收紧
    set_acl(&dir.join("secret.key"), SECRET_SDDL)?;
    let hid = host_id_path();
    if std::fs::read_to_string(&hid).ok().as_deref().map(str::trim) != Some(id.to_string().as_str()) {
        std::fs::write(&hid, id.to_string()).with_context(|| format!("写入 {} 失败", hid.display()))?;
    }
    set_acl(&hid, HOST_ID_SDDL)?;
    Ok(id)
}

// ─── 安装、卸载 ──────────────────────────────────────────────────────────────

/// 安装（已装过就更新程序路径）并启动服务。需要管理员权限。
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
    let svc = match open_service(&mgr, SERVICE_ALL_ACCESS) {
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
    stop_service(&svc);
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
    let Some(svc) = open_service(&mgr, SERVICE_ALL_ACCESS) else {
        println!("系统服务没有安装");
        return Ok(());
    };
    stop_service(&svc);
    if unsafe { DeleteService(svc.0) } == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_SERVICE_DOES_NOT_EXIST {
            bail!("删除服务失败（错误 {err}）");
        }
    }
    println!("系统服务已删除");
    Ok(())
}

/// 停止服务并等它停下（最多 15 秒）。
fn stop_service(svc: &ScHandle) {
    let mut st: SERVICE_STATUS = unsafe { zeroed() };
    unsafe {
        if QueryServiceStatus(svc.0, &mut st) == 0 || st.dwCurrentState == SERVICE_STOPPED {
            return;
        }
        ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st);
    }
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(15) {
        std::thread::sleep(Duration::from_millis(200));
        if unsafe { QueryServiceStatus(svc.0, &mut st) } == 0 || st.dwCurrentState == SERVICE_STOPPED {
            return;
        }
    }
}

// ─── 服务本身 ────────────────────────────────────────────────────────────────

static STATUS_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
/// 收到“停止”时置位
static STOP_EVENT: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
/// 会话有变化（登录、注销、切换用户）时置位，让服务马上检查代理
static WAKE_EVENT: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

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
    unsafe { SetServiceStatus(STATUS_HANDLE.load(Ordering::SeqCst), &st) };
}

unsafe extern "system" fn control_handler(control: u32, _ty: u32, _data: *mut c_void, _ctx: *mut c_void) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report(SERVICE_STOP_PENDING, 0);
            unsafe { SetEvent(STOP_EVENT.load(Ordering::SeqCst)) };
            0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            unsafe { SetEvent(WAKE_EVENT.load(Ordering::SeqCst)) };
            0
        }
        SERVICE_CONTROL_INTERROGATE => 0,
        _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
    let name = wide(SERVICE_NAME);
    let h = unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(control_handler), null()) };
    if h.is_null() {
        return;
    }
    STATUS_HANDLE.store(h, Ordering::SeqCst);
    unsafe {
        STOP_EVENT.store(CreateEventW(null(), 1, 0, null()), Ordering::SeqCst);
        WAKE_EVENT.store(CreateEventW(null(), 0, 0, null()), Ordering::SeqCst);
    }
    report(SERVICE_RUNNING, 0);
    if let Err(err) = prepare_machine_dir() {
        diag::warn!("service: preparing data dir failed: {err:#}");
    }
    supervise();
    report(SERVICE_STOPPED, 0);
}

/// `ggyc.exe service run`：由服务管理器启动，交给 [`service_main`]，服务停止后返回。
pub fn run() -> Result<()> {
    if let Err(err) = diag::init(&machine_dir().join("logs"), "service") {
        eprintln!("无法创建诊断日志（{err}）");
    }
    diag::log!("service: GGYC {} starting", env!("CARGO_PKG_VERSION"));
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

    fn kill(self) {
        unsafe {
            TerminateProcess(self.process, 0);
            WaitForSingleObject(self.process, 5000);
            CloseHandle(self.process);
        }
    }
}

/// 让代理一直在当前控制台会话里运行，直到服务停止。
fn supervise() {
    let stop = STOP_EVENT.load(Ordering::SeqCst);
    let wake = WAKE_EVENT.load(Ordering::SeqCst);
    let mut agent: Option<Agent> = None;
    // 代理刚起来就退出时等一会儿再起，免得出问题时不停地重启
    let mut retry_at = Instant::now();
    loop {
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if let Some(a) = &agent {
            if let Some(code) = a.exited() {
                diag::warn!("service: agent pid={} exited with code {code} after {:?}", a.pid, a.started.elapsed());
                if a.started.elapsed() < Duration::from_secs(30) {
                    retry_at = Instant::now() + Duration::from_secs(5);
                }
                unsafe { CloseHandle(a.process) };
                agent = None;
            } else if a.session != session && session != u32::MAX {
                diag::log!("service: console session changed {} -> {session}, restarting agent", a.session);
                agent.take().unwrap().kill();
            }
        }
        if agent.is_none() && session != u32::MAX && Instant::now() >= retry_at {
            match spawn_agent(session) {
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
        let handles = [stop, wake];
        let r = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, 2000) };
        if r == WAIT_OBJECT_0 {
            break;
        }
    }
    if let Some(a) = agent {
        diag::log!("service: stopping agent pid={}", a.pid);
        a.kill();
    }
}

/// 复制服务自己的 SYSTEM 令牌，改到 `session` 会话里，在那里的 `winsta0\default` 桌面上起代理。
fn spawn_agent(session: u32) -> Result<Agent> {
    let exe = std::env::current_exe()?;
    let mut cmd = wide(&format!("\"{}\" agent", exe.display()));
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
        Ok(Agent { process: pi.hProcess, pid: pi.dwProcessId, session: actual, started: Instant::now() })
    }
}
