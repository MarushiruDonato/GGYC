//! 系统服务的代理进程（`ggyc.exe agent`）：SYSTEM 身份，运行在当前控制台会话里，当被控端。
//!
//! 由 [`crate::service`] 起停。数据都在服务的数据目录里（被控身份、允许连进来的设备、被控设置、
//! 临时连接码），开机还没人登录时也能用。界面进程通过命名管道连过来：发设置、同步设备列表、
//! 换临时连接码、断开当前连进来的人；代理把被控状态推给界面（[`AgentStatus`]）。
//!
//! 管道协议：每行一个 JSON。界面发 [`ToAgent`]，代理发 [`AgentStatus`]（连上时先发一次，之后每次变化发一次）。

use std::{
    ffi::c_void,
    path::PathBuf,
    ptr::null_mut,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use peerlink::{Device, EndpointId, Store, code::ShortCode};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::windows::named_pipe::{ClientOptions, ServerOptions},
    sync::{Notify, mpsc, watch},
};

use crate::{
    backend::{HostSlot, HostStatus, SignalSlot, TEMP_CONFIRM_SECS},
    host::{BoxFuture, HostHooks},
    service::{PIPE_NAME, machine_dir},
    state::{HostConfig, TempCodeState},
};

/// 代理推给界面的状态。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentStatus {
    pub host: HostStatus,
    /// 被控身份
    pub host_id: String,
    pub temp_code: Option<TempCodeState>,
    pub version: String,
}

/// 界面发给代理的命令。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToAgent {
    /// 被控设置（界面里改了、或者刚连上时发）
    Config { config: HostConfig },
    /// 旧版界面发的已配对设备完整列表。现在按 [`ToAgent::UpsertDevices`] 合并处理，不再整份覆盖：
    /// 界面读设备列表失败、或换了个没配对过设备的 Windows 账号登录时，会发来空的或不全的列表。
    Devices { devices: Vec<Device> },
    /// 加入或更新这些已配对设备（允许它们连进来），列表里没有的设备不动
    UpsertDevices { devices: Vec<Device> },
    /// 去掉这些设备（被控身份或主控身份都算）：界面里取消配对了
    RemoveDevices { ids: Vec<EndpointId> },
    RotateTempCode,
    /// 断开当前连进来的人
    Disconnect,
}

/// 代理存在数据目录里的状态。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct AgentFile {
    #[serde(default)]
    config: HostConfig,
    #[serde(default)]
    temp_code: Option<TempCodeState>,
}

fn state_path() -> PathBuf {
    machine_dir().join("host-state.json")
}

impl AgentFile {
    fn load() -> Self {
        std::fs::read_to_string(state_path()).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    fn save(&self) {
        let path = state_path();
        let tmp = path.with_extension("json.tmp");
        let result = serde_json::to_vec_pretty(self)
            .map_err(anyhow::Error::from)
            .and_then(|data| Ok(std::fs::write(&tmp, data)?))
            .and_then(|()| Ok(std::fs::rename(&tmp, &path)?));
        if let Err(err) = result {
            diag::warn!("agent: saving {} failed: {err:#}", path.display());
        }
    }
}

struct Agent {
    rt: tokio::runtime::Handle,
    store: Store,
    name: String,
    file: Mutex<AgentFile>,
    status: watch::Sender<AgentStatus>,
    temp_changed: Arc<Notify>,
    signal: SignalSlot,
    /// 被控循环（带代际号，停了马上再起时先等旧的退出，见 [`HostSlot`]）
    host: Arc<HostSlot>,
}

impl Agent {
    fn publish_temp_code(&self) {
        let code = self.file.lock().unwrap().temp_code.clone();
        self.status.send_if_modified(|s| {
            let changed = s.temp_code != code;
            s.temp_code = code;
            changed
        });
    }

    fn start_host(self: &Arc<Self>) {
        self.host.start(&self.rt, self.clone());
    }

    fn stop_host(&self) {
        self.host.stop();
        self.status.send_modify(|s| s.host = HostStatus::Off);
    }

    fn apply(self: &Arc<Self>, cmd: ToAgent) {
        match cmd {
            ToAgent::Config { config } => {
                let old = {
                    let mut f = self.file.lock().unwrap();
                    if f.config == config {
                        return;
                    }
                    let old = std::mem::replace(&mut f.config, config.clone());
                    f.save();
                    old
                };
                diag::log!("agent: config updated enabled={} monitor={} port={}", config.enabled, config.monitor, config.port);
                let restart = old.monitor != config.monitor
                    || old.port != config.port
                    || old.default_preset != config.default_preset;
                if !config.enabled {
                    self.stop_host();
                } else if !old.enabled || restart {
                    self.stop_host();
                    self.start_host();
                }
                if old.temp_code_rotation != config.temp_code_rotation {
                    self.temp_changed.notify_one();
                }
            }
            ToAgent::Devices { devices } | ToAgent::UpsertDevices { devices } => match self.store.upsert_devices(&devices) {
                Ok(true) => diag::log!("agent: paired devices merged ({} from UI)", devices.len()),
                Ok(false) => {}
                Err(err) => diag::warn!("agent: saving device list failed: {err:#}"),
            },
            ToAgent::RemoveDevices { ids } => match self.store.remove_devices(&ids) {
                Ok(0) => {}
                Ok(n) => diag::log!("agent: {n} unpaired devices removed"),
                Err(err) => diag::warn!("agent: saving device list failed: {err:#}"),
            },
            ToAgent::RotateTempCode => self.rotate_temp_code(),
            ToAgent::Disconnect => self.host.disconnect_peer(),
        }
    }
}

impl HostHooks for Agent {
    fn store(&self) -> &Store {
        &self.store
    }
    fn local_name(&self) -> String {
        self.name.clone()
    }
    fn config(&self) -> HostConfig {
        self.file.lock().unwrap().config.clone()
    }
    fn set_status(&self, status: HostStatus) {
        // 循环出错结束时清句柄由 HostSlot 负责（它也挡掉了已停掉的旧循环的回调）
        self.status.send_if_modified(|s| {
            let changed = s.host != status;
            s.host = status;
            changed
        });
    }
    fn temp_code(&self) -> ShortCode {
        let (code, fresh) = {
            let mut f = self.file.lock().unwrap();
            let rotation = f.config.temp_code_rotation;
            let (code, fresh) = crate::state::ensure_temp_code(&mut f.temp_code, rotation);
            if fresh {
                f.save();
            }
            (code, fresh)
        };
        if fresh {
            self.publish_temp_code();
        }
        code
    }
    fn rotate_temp_code(&self) {
        {
            let mut f = self.file.lock().unwrap();
            crate::state::rotate_temp_code(&mut f.temp_code);
            f.save();
        }
        self.publish_temp_code();
        self.temp_changed.notify_one();
    }
    fn temp_code_changed(&self) -> Arc<Notify> {
        self.temp_changed.clone()
    }
    fn unattended_check(&self) -> Result<(), String> {
        let desk = input_desktop_name();
        if desk.eq_ignore_ascii_case("Default") {
            Ok(())
        } else {
            diag::log!("agent: input desktop is {desk:?}, refusing unpaired connections");
            Err("对方电脑锁屏了、还没登录或正在确认管理员权限，现在只有已配对的设备能连".into())
        }
    }
    fn ask_allow(&self, name: String) -> BoxFuture<bool> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || crate::platform::ask_allow_incoming(&name, TEMP_CONFIRM_SECS))
                .await
                .unwrap_or(false)
        })
    }
    fn signal_endpoint(&self) -> BoxFuture<Result<peerlink::tunnel::Endpoint>> {
        let (signal, store) = (self.signal.clone(), self.store.clone());
        Box::pin(async move {
            // 代理里只有被控端用信令端点，用的是被控身份
            let mut slot = signal.lock().await;
            if let Some(ep) = slot.as_ref()
                && !ep.is_closed()
            {
                return Ok(ep.clone());
            }
            let ep = peerlink::tunnel::bind_host(&store).await?;
            *slot = Some(ep.clone());
            Ok(ep)
        })
    }
}

/// 当前接收键鼠输入的桌面名字：平时是 `Default`，锁屏、登录界面、UAC 确认框时是 `Winlogon`。
pub fn input_desktop_name() -> String {
    use windows_sys::Win32::{
        Foundation::GENERIC_ALL,
        System::StationsAndDesktops::{CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME},
    };
    unsafe {
        let h = OpenInputDesktop(0, 0, GENERIC_ALL);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 128];
        let mut need = 0u32;
        GetUserObjectInformationW(h as _, UOI_NAME, buf.as_mut_ptr() as *mut c_void, (buf.len() * 2) as u32, &mut need);
        CloseDesktop(h);
        let len = buf.iter().position(|&c| c == 0).unwrap_or(0);
        String::from_utf16_lossy(&buf[..len])
    }
}

/// `ggyc.exe agent`：由系统服务以 SYSTEM 身份起在控制台会话里，一直运行到服务把它结束。
pub fn run() -> Result<()> {
    if let Err(err) = diag::init(&machine_dir().join("logs"), "agent") {
        eprintln!("无法创建诊断日志（{err}）");
    }
    let mut session = 0u32;
    unsafe {
        windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(std::process::id(), &mut session);
    }
    diag::log!("agent: GGYC {} starting in session {session}", env!("CARGO_PKG_VERSION"));
    media_win::init_dpi_awareness();
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().context("启动异步运行时失败")?;
    let store = Store::at(machine_dir())?;
    let host_id = store.secret_key()?.public().to_string();
    let file = AgentFile::load();
    let enabled = file.config.enabled;
    let temp_changed = Arc::new(Notify::new());
    let (status, _) = watch::channel(AgentStatus {
        host: HostStatus::Off,
        host_id,
        temp_code: file.temp_code.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
    });
    let agent = Arc::new(Agent {
        rt: rt.handle().clone(),
        store,
        name: peerlink::host_name(),
        file: Mutex::new(file),
        status,
        host: HostSlot::new(),
        temp_changed,
        signal: Arc::new(tokio::sync::Mutex::new(None)),
    });
    if enabled {
        agent.start_host();
    }
    rt.block_on(serve_pipe(agent))
}

/// 管道的访问权限：只有 SYSTEM 和管理员能连（界面是以管理员权限运行的）。
fn pipe_security() -> Result<windows_sys::Win32::Security::SECURITY_ATTRIBUTES> {
    use windows_sys::Win32::Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    };
    // 测试时（数据目录指到别处）也让交互登录的普通用户连，方便不用管理员权限试管道协议
    let mut sddl = String::from("D:P(A;;GA;;;SY)(A;;GA;;;BA)");
    if std::env::var_os("GGYC_MACHINE_HOME").is_some() {
        sddl.push_str("(A;;GA;;;IU)");
    }
    let sddl: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, null_mut()) }
        == 0
    {
        bail!("管道权限描述无效");
    }
    // 描述符一直用到进程结束，不释放
    Ok(SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 })
}

async fn serve_pipe(agent: Arc<Agent>) -> Result<()> {
    let mut sa = pipe_security()?;
    let mut first = true;
    loop {
        let server = unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .create_with_security_attributes_raw(PIPE_NAME, &mut sa as *mut _ as *mut c_void)
        }
        .with_context(|| format!("创建管道 {PIPE_NAME} 失败（已经有一个代理在运行？）"))?;
        first = false;
        if let Err(err) = server.connect().await {
            diag::warn!("agent: pipe connect failed: {err}");
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        let agent = agent.clone();
        tokio::spawn(async move {
            diag::log!("agent: UI connected");
            let (rd, mut wr) = tokio::io::split(server);
            let mut status = agent.status.subscribe();
            let writer = tokio::spawn(async move {
                loop {
                    let line = {
                        let st = status.borrow_and_update();
                        serde_json::to_string(&*st).unwrap_or_default()
                    };
                    if wr.write_all(format!("{line}\n").as_bytes()).await.is_err() {
                        break;
                    }
                    if status.changed().await.is_err() {
                        break;
                    }
                }
            });
            let mut lines = BufReader::new(rd).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                match serde_json::from_str::<ToAgent>(&line) {
                    Ok(cmd) => agent.apply(cmd),
                    Err(err) => diag::warn!("agent: bad message from UI: {err}"),
                }
            }
            writer.abort();
            diag::log!("agent: UI disconnected");
        });
    }
}

// ─── 界面这边 ────────────────────────────────────────────────────────────────

/// 界面到代理的连接。断了会自动重连；每次连上时先调 `on_connect` 取要补发的命令（设置、设备列表）。
#[derive(Clone)]
pub struct AgentLink {
    tx: mpsc::UnboundedSender<ToAgent>,
}

impl AgentLink {
    pub fn send(&self, cmd: ToAgent) {
        let _ = self.tx.send(cmd);
    }

    /// `on_status` 收到代理的最新状态；连不上时收到 `None`。`on_delivered` 在每条命令成功写进管道后调用
    /// （比如补发的删除已送达，就可以忘掉那些待补发的记录）。
    pub fn start(
        rt: &tokio::runtime::Handle,
        on_connect: impl Fn() -> Vec<ToAgent> + Send + Sync + 'static,
        on_status: impl Fn(Option<AgentStatus>) + Send + Sync + 'static,
        on_delivered: impl Fn(&ToAgent) + Send + Sync + 'static,
    ) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<ToAgent>();
        rt.spawn(async move {
            let mut reported_down = false;
            loop {
                let client = match ClientOptions::new().open(PIPE_NAME) {
                    Ok(c) => {
                        reported_down = false;
                        c
                    }
                    Err(err) => {
                        if !reported_down {
                            diag::log!("gui: system service agent not reachable yet: {err}");
                            on_status(None);
                            reported_down = true;
                        }
                        // 连不上时攒着的命令没用了（连上时会补发完整的设置和设备列表）
                        while rx.try_recv().is_ok() {}
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                diag::log!("gui: connected to system service agent");
                let (rd, mut wr) = tokio::io::split(client);
                let mut lines = BufReader::new(rd).lines();
                let mut ok = true;
                for cmd in on_connect() {
                    if !ok {
                        break;
                    }
                    ok = write_cmd(&mut wr, &cmd).await;
                    if ok {
                        on_delivered(&cmd);
                    }
                }
                while ok {
                    tokio::select! {
                        line = lines.next_line() => match line {
                            Ok(Some(line)) => match serde_json::from_str::<AgentStatus>(&line) {
                                Ok(st) => on_status(Some(st)),
                                Err(err) => diag::warn!("gui: bad status from agent: {err}"),
                            },
                            _ => break,
                        },
                        cmd = rx.recv() => match cmd {
                            Some(cmd) => {
                                ok = write_cmd(&mut wr, &cmd).await;
                                if ok {
                                    on_delivered(&cmd);
                                }
                            }
                            None => return,
                        },
                    }
                }
                diag::warn!("gui: connection to system service agent lost");
                on_status(None);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        Self { tx }
    }
}

async fn write_cmd<W: tokio::io::AsyncWrite + Unpin>(wr: &mut W, cmd: &ToAgent) -> bool {
    let line = serde_json::to_string(cmd).unwrap_or_default();
    wr.write_all(format!("{line}\n").as_bytes()).await.is_ok()
}
