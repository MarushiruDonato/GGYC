//! 登录用户的文件进程（`ggyc.exe file-worker`）。
//!
//! SYSTEM 代理只转发网络数据。文件进程用登录账号可用的管理员权限读取；
//! 和主控本机一样，所有修改都由 file-transfer::fs 限制在普通令牌下。
//!
//! 每条流一个本地命名管道连接。父子进程双向核对 PID，避免有其他本机进程借道读文件。

use std::{
    ffi::c_void,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use file_transfer::{Code, Failure, FileServer};
use tokio::{
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, ServerOptions},
    sync::Mutex,
};
use windows_sys::Win32::{
    Foundation::{GetLastError, WAIT_OBJECT_0},
    System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION, STARTUPINFOW, WaitForSingleObject,
    },
};

/// 没有连接后再留这么久：锁屏期间断线重连时，进程还记得哪些任务是锁屏前开始的。
const LINGER: Duration = Duration::from_secs(30 * 60);
const START_TIMEOUT: Duration = Duration::from_secs(10);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// 当前会话是不是锁屏了。问不到时按锁屏处理。
pub(crate) fn session_locked() -> bool {
    use windows_sys::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
    };
    const UNLOCKED: i32 = 1;
    unsafe {
        let (mut buf, mut len) = (null_mut(), 0);
        if WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTSSessionInfoEx, &mut buf, &mut len) == 0 {
            diag::warn!("files: cannot query session lock state ({})", GetLastError());
            return true;
        }
        let info = &*(buf as *const WTSINFOEXW);
        let unlocked = len as usize >= size_of::<WTSINFOEXW>()
            && info.Level == 1
            && info.Data.WTSInfoExLevel1.SessionFlags == UNLOCKED;
        WTSFreeMemory(buf.cast());
        !unlocked
    }
}

/// `ggyc.exe file-worker` 的主函数，由启动它的进程结束。
pub(crate) fn run(pipe: &str, parent: u32) -> Result<()> {
    if crate::agent::running_as_system() || parent == 0 {
        bail!("文件进程需要由代理或主程序以登录用户身份启动");
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(serve(pipe, parent))
}

async fn serve(pipe: &str, parent: u32) -> Result<()> {
    // 开发机锁着屏也能跑测试；正式版没有这个开关
    #[cfg(debug_assertions)]
    let locked = if std::env::var_os("GGYC_TEST_UNLOCKED").is_some() { || false } else { session_locked };
    #[cfg(not(debug_assertions))]
    let locked = session_locked;
    let server = Arc::new(FileServer::new(locked));
    let acl = if media_win::input::is_elevated() {
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)"
    } else {
        "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)"
    };
    let mut first = true;
    loop {
        let mut security = crate::agent::security_attributes(acl)?;
        let created = unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .in_buffer_size(256 * 1024)
                .out_buffer_size(256 * 1024)
                .create_with_security_attributes_raw(pipe, &mut security as *mut _ as *mut c_void)
        };
        unsafe { windows_sys::Win32::Foundation::LocalFree(security.lpSecurityDescriptor) };
        let instance = created.context("创建文件管道失败")?;
        first = false;
        if instance.connect().await.is_err() {
            continue;
        }
        let mut pid = 0;
        let ok = unsafe { windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(instance.as_raw_handle(), &mut pid) };
        if ok == 0 || pid != parent {
            continue;
        }
        let server = server.clone();
        tokio::spawn(async move {
            let (rx, tx) = tokio::io::split(instance);
            let _ = server.serve_stream(rx, tx).await;
        });
    }
}

/// 启动它的一方：按需启动，进程退出后下次再启动。
#[derive(Default)]
pub(crate) struct Worker(Mutex<Option<Running>>);

struct Running {
    pipe: String,
    pid: u32,
    process: OwnedHandle,
    /// 关闭时系统结束里面的进程，本进程崩溃也一样
    _job: OwnedHandle,
    used: Instant,
}

impl Running {
    fn alive(&self) -> bool {
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) != WAIT_OBJECT_0 }
    }

    async fn connect(&self) -> Result<NamedPipeClient> {
        const ERROR_PIPE_BUSY: i32 = 231;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            match ClientOptions::new().open(&self.pipe) {
                Ok(client) => {
                    let mut pid = 0;
                    let ok = unsafe {
                        windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(client.as_raw_handle(), &mut pid)
                    };
                    if ok == 0 || pid != self.pid {
                        bail!("文件管道不属于本程序启动的进程");
                    }
                    return Ok(client);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {}
                Err(e) => return Err(e).context("打开文件管道失败"),
            }
            if !self.alive() || Instant::now() > deadline {
                bail!("文件进程没有响应");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

impl Worker {
    /// 开一条到文件进程的流。没人登录等原因起不来时，返回可以给对方看的原因。
    pub async fn open(&self) -> Result<NamedPipeClient, Failure> {
        let mut slot = self.0.lock().await;
        if slot.as_ref().is_some_and(|w| !w.alive()) {
            *slot = None;
        }
        if slot.is_none() {
            *slot = Some(tokio::task::spawn_blocking(launch).await.map_err(|e| failed(e.into()))??);
        }
        let worker = slot.as_mut().expect("just started");
        worker.used = Instant::now();
        let result = worker.connect().await;
        if result.is_err() {
            *slot = None;
        }
        result.map_err(failed)
    }

    /// 还有连接时记一下；闲置太久就结束进程。
    pub async fn idle_check(&self, in_use: bool) {
        let mut slot = self.0.lock().await;
        if let Some(worker) = slot.as_mut() {
            if in_use {
                worker.used = Instant::now();
            } else if worker.used.elapsed() > LINGER {
                *slot = None;
            }
        }
    }
}

fn failed(err: anyhow::Error) -> Failure {
    diag::warn!("files: worker unavailable: {err:#}");
    Failure::new(Code::Other, "对方电脑无法启动文件服务，请稍后再试")
}

fn launch() -> Result<Running, Failure> {
    let user = if crate::agent::running_as_system() {
        let logged_in = crate::service::console_user_token().map_err(|e| {
            diag::log!("files: no interactive user: {e:#}");
            Failure::new(Code::NoUser, "对方电脑还没有人登录，登录后才能传文件")
        })?;
        Some(read_token(logged_in))
    } else {
        // 主程序已在登录用户的会话中，沿用它的读取权限。
        None
    };
    start(user).map_err(failed)
}

/// 仅服务代理调用。UAC 拆分的管理员账号使用同一个登录用户的完整令牌。
/// 普通账号没有配对令牌，沿用其自身权限；取不到时也一样，只是读不了管理员的文件夹。绝不回退到 SYSTEM。
fn read_token(user: OwnedHandle) -> OwnedHandle {
    match full_token(&user) {
        Ok(Some(full)) => full,
        Ok(None) => user,
        Err(err) => {
            diag::warn!("files: reading with the user's ordinary rights: {err:#}");
            user
        }
    }
}

fn full_token(user: &OwnedHandle) -> Result<Option<OwnedHandle>> {
    use windows_sys::Win32::Security::{
        DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, TOKEN_ELEVATION_TYPE, TOKEN_LINKED_TOKEN,
        TokenElevationType, TokenElevationTypeLimited, TokenLinkedToken, TokenPrimary,
    };
    unsafe {
        let mut kind: TOKEN_ELEVATION_TYPE = 0;
        let mut len = 0;
        if GetTokenInformation(
            user.as_raw_handle(), TokenElevationType, (&mut kind as *mut TOKEN_ELEVATION_TYPE).cast(),
            size_of_val(&kind) as u32, &mut len,
        ) == 0 {
            bail!("无法确定登录用户的权限（错误 {}）", GetLastError());
        }
        if kind != TokenElevationTypeLimited {
            return Ok(None);
        }
        let mut pair = TOKEN_LINKED_TOKEN::default();
        if GetTokenInformation(
            user.as_raw_handle(), TokenLinkedToken, (&mut pair as *mut TOKEN_LINKED_TOKEN).cast(),
            size_of_val(&pair) as u32, &mut len,
        ) == 0 {
            bail!("无法取得登录用户的管理员令牌（错误 {}）", GetLastError());
        }
        // 启动进程要主令牌。只能用来识别身份的配对令牌在这里就会失败
        let pair = OwnedHandle::from_raw_handle(pair.LinkedToken);
        let mut full = null_mut();
        if DuplicateTokenEx(
            pair.as_raw_handle(), 0x0200_0000 /* MAXIMUM_ALLOWED */, null(), SecurityImpersonation, TokenPrimary, &mut full,
        ) == 0 {
            bail!("登录用户的管理员令牌不能用来启动进程（错误 {}）", GetLastError());
        }
        Ok(Some(OwnedHandle::from_raw_handle(full)))
    }
}

fn start(user: Option<OwnedHandle>) -> Result<Running> {
    use windows_sys::Win32::System::{
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectExtendedLimitInformation, SetInformationJobObject,
        },
        Threading::{CreateProcessAsUserW, CreateProcessW, ResumeThread, TerminateProcess},
    };
    #[cfg(not(test))]
    let exe = std::env::current_exe()?;
    #[cfg(test)]
    let exe = std::path::PathBuf::from(std::env::var_os("GGYC_EXE").context("GGYC_EXE is not set")?);
    let mut guid = windows_sys::core::GUID::default();
    if unsafe { windows_sys::Win32::System::Com::CoCreateGuid(&mut guid) } < 0 {
        bail!("生成管道名失败");
    }
    let pipe = format!(r"\\.\pipe\ggyc-files-{:08x}{:04x}{:04x}{:016x}", guid.data1, guid.data2, guid.data3, u64::from_be_bytes(guid.data4));
    let app = wide(&exe.to_string_lossy());
    let mut cmd = wide(&format!("\"{}\" file-worker --pipe={pipe} --parent={}", exe.display(), std::process::id()));
    let dir = exe.parent().map(|p| wide(&p.to_string_lossy()));
    let dir = dir.as_ref().map_or(null(), |d| d.as_ptr());
    let mut desktop = wide("winsta0\\default");
    unsafe {
        let job = CreateJobObjectW(null(), null());
        if job.is_null() {
            bail!("创建作业对象失败（错误 {}）", GetLastError());
        }
        let job = OwnedHandle::from_raw_handle(job);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = size_of_val(&limits) as u32;
        if SetInformationJobObject(job.as_raw_handle(), JobObjectExtendedLimitInformation, (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(), size) == 0 {
            bail!("设置作业对象失败（错误 {}）", GetLastError());
        }

        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = size_of::<STARTUPINFOW>() as u32;
        si.lpDesktop = desktop.as_mut_ptr();
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
        // 先挂起，放进作业对象再运行，不会漏掉
        let flags = CREATE_NO_WINDOW | CREATE_SUSPENDED;
        let ok = match &user {
            None => CreateProcessW(app.as_ptr(), cmd.as_mut_ptr(), null(), null(), 0, flags, null(), dir, &si, &mut pi),
            Some(user) => {
                let env = crate::service::user_environment(user, &exe)?;
                let (token, env, flags) = (user.as_raw_handle(), env.as_ptr().cast(), flags | CREATE_UNICODE_ENVIRONMENT);
                CreateProcessAsUserW(token, app.as_ptr(), cmd.as_mut_ptr(), null(), null(), 0, flags, env, dir, &si, &mut pi)
            }
        };
        if ok == 0 {
            bail!("启动文件进程失败（错误 {}）", GetLastError());
        }
        let process = OwnedHandle::from_raw_handle(pi.hProcess);
        let thread = OwnedHandle::from_raw_handle(pi.hThread);
        if AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) == 0 {
            let err = GetLastError();
            TerminateProcess(process.as_raw_handle(), 1);
            bail!("文件进程无法加入作业对象（错误 {err}）");
        }
        ResumeThread(thread.as_raw_handle());
        diag::log!("files: worker started pid={}", pi.dwProcessId);
        Ok(Running { pipe, pid: pi.dwProcessId, process, _job: job, used: Instant::now() })
    }
}
