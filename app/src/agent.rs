//! 系统服务的代理进程（`ggyc.exe agent`）：SYSTEM 身份，运行在当前控制台会话里，当被控端。
//!
//! 由 [`crate::service`] 起停。数据都在服务的数据目录里（被控身份、允许连进来的设备、被控设置、
//! 临时连接码），开机还没人登录时也能用。界面进程通过命名管道连过来：发设置、同步设备列表、
//! 换临时连接码、断开当前连进来的人；代理把被控状态推给界面（[`AgentStatus`]）。
//!
//! 管道协议：每行一个 JSON。界面发 [`ToAgent`]，代理发 [`AgentStatus`]（连上时先发一次，之后每次变化发一次）。
//!
//! 临时连接请求的确认弹窗：有能弹窗的界面连着（发过 [`ToAgent::PromptCapable`]）时，把要问的事放进
//! [`AgentStatus::asks`]，界面用自己画的弹窗问完发回 [`ToAgent::AskAnswer`]；没有这样的界面时，
//! 起一个只显示这个弹窗的 `ggyc.exe prompt-allow` 进程来问。

use std::{
    ffi::c_void,
    path::PathBuf,
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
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
    service::{Descriptor, PIPE_NAME, machine_dir},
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
    /// 正等着本机用户确认的临时连接请求（由界面弹窗问）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub asks: Vec<AgentAsk>,
}

/// 代理请界面帮忙问的一个临时连接请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentAsk {
    pub id: u64,
    pub peer: String,
    /// 多少秒内不选按拒绝处理
    pub timeout_secs: u32,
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
    /// 去掉这些设备（被控身份或主控身份都算）：界面里取消配对了。`revoked_at` 与 `ids` 一一对应，
    /// 是用户取消配对的时间（旧版本不带或为 `None` 时按收到时撤销），见 `Store::remove_devices_at`。
    RemoveDevices {
        ids: Vec<EndpointId>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        revoked_at: Vec<Option<u64>>,
    },
    RotateTempCode,
    /// 断开连进来的一台设备（[`crate::backend::Controller::id`]），不带 `id` 是全部断开
    Disconnect {
        #[serde(default)]
        id: Option<u64>,
    },
    /// 界面进程的 PID：远程声音在界面进程里播放，采集系统声音时要排除它，免得声音回环
    PlaybackPid { pid: u32 },
    /// 这个界面能弹窗问临时连接请求（[`AgentStatus::asks`]）。只在这条连接上有效
    PromptCapable,
    /// 界面弹窗问完了：`id` 是 [`AgentAsk::id`]
    AskAnswer { id: u64, allow: bool },
}

/// 等界面回答的临时连接请求。
#[derive(Default)]
struct Asks {
    next_id: AtomicU64,
    state: Mutex<UiState>,
}

#[derive(Default)]
struct UiState {
    waiting: HashMap<u64, tokio::sync::oneshot::Sender<bool>>,
    capable_uis: usize,
    playback: Vec<(u64, u32)>,
}

struct PipeClient {
    asks: Arc<Asks>,
    id: u64,
    capable: bool,
    pid: u32,
}

impl PipeClient {
    fn new(asks: Arc<Asks>, pid: u32) -> Self {
        let id = asks.next_id.fetch_add(1, Ordering::Relaxed);
        Self { asks, id, capable: false, pid }
    }

    fn register(&mut self) {
        if !self.capable {
            self.capable = true;
            self.asks.state.lock().unwrap_or_else(|e| e.into_inner()).capable_uis += 1;
        }
    }

    fn playback(&self, pid: u32) {
        if pid == 0 || self.pid != pid {
            diag::warn!("agent: ignoring playback PID that does not belong to pipe client");
            return;
        }
        let mut state = self.asks.state.lock().unwrap_or_else(|e| e.into_inner());
        state.playback.retain(|(id, _)| *id != self.id);
        state.playback.push((self.id, pid));
        media_win::audio::set_playback_pid(pid);
    }
}

impl Drop for PipeClient {
    fn drop(&mut self) {
        let mut state = self.asks.state.lock().unwrap_or_else(|e| e.into_inner());
        if self.capable {
            state.capable_uis -= 1;
            if state.capable_uis == 0 { state.waiting.clear(); }
        }
        if state.playback.iter().any(|(id, _)| *id == self.id) {
            state.playback.retain(|(id, _)| *id != self.id);
            media_win::audio::set_playback_pid(state.playback.last().map_or(0, |(_, pid)| *pid));
        }
    }
}

// Cancellation of the containing handshake must also dismiss its prompt.
struct PendingAsk {
    asks: Arc<Asks>,
    status: watch::Sender<AgentStatus>,
    id: u64,
}

impl Drop for PendingAsk {
    fn drop(&mut self) {
        self.asks.state.lock().unwrap_or_else(|e| e.into_inner()).waiting.remove(&self.id);
        self.status.send_modify(|s| s.asks.retain(|a| a.id != self.id));
    }
}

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
    fn load(path: &std::path::Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).with_context(|| format!("代理配置已损坏，保留原文件 {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("无法读取代理配置 {}", path.display())),
        }
    }

    /// 代理启动时用。内容损坏时把原件改名留着，按“没开被控”接着跑：直接退出的话服务会一直重启代理，
    /// 界面永远停在正在连接。界面连上后会把设置发过来。
    fn load_or_set_aside(path: &std::path::Path) -> Result<Self> {
        match Self::load(path) {
            Err(err) if err.downcast_ref::<serde_json::Error>().is_some() => {
                let kept = path.with_extension("json.bad");
                std::fs::rename(path, &kept).with_context(|| format!("{err:#}；改名也失败"))?;
                diag::warn!("agent: {err:#}; moved to {}", kept.display());
                Ok(Self { config: HostConfig { enabled: false, ..Default::default() }, temp_code: None })
            }
            loaded => loaded,
        }
    }

    fn save(&self, store: &Store) -> Result<()> {
        std::fs::create_dir_all(store.dir())?;
        peerlink::store::write_atomic(&store.dir().join("host-state.json"), &serde_json::to_vec_pretty(self)?)
    }
}

struct Agent {
    rt: tokio::runtime::Handle,
    store: Store,
    name: String,
    file: Mutex<AgentFile>,
    config_gate: Mutex<()>,
    status: watch::Sender<AgentStatus>,
    temp_changed: Arc<Notify>,
    signal: SignalSlot,
    /// 被控循环（带代际号，停了马上再起时先等旧的退出，见 [`HostSlot`]）
    host: Arc<HostSlot>,
    asks: Arc<Asks>,
    video_restart: Notify,
    restart_allowed_at: Option<Instant>,
}

impl Agent {
    fn publish_temp_code(&self) {
        let code = self.file.lock().unwrap_or_else(|e| e.into_inner()).temp_code.clone();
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
        self.host.stop_with(|| self.status.send_modify(|s| s.host = HostStatus::Off));
    }

    fn apply(self: &Arc<Self>, cmd: ToAgent) {
        match cmd {
            ToAgent::Config { config } => {
                let _serial = self.config_gate.lock().unwrap_or_else(|e| e.into_inner());
                let old = {
                    let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
                    if f.config == config {
                        return;
                    }
                    let old = std::mem::replace(&mut f.config, config.clone());
                    if let Err(err) = f.save(&self.store) {
                        f.config = old;
                        diag::warn!("agent: config update failed: {err:#}");
                        return;
                    }
                    old
                };
                diag::log!("agent: config updated enabled={} monitor={} port={}", config.enabled, config.monitor, config.port);
                let restart = old.monitor != config.monitor || old.port != config.port;
                if !config.enabled {
                    self.stop_host();
                } else if !old.enabled || restart {
                    self.stop_host();
                    self.start_host();
                }
                // 关掉确认后码只有 1 小时有效，已经过期的要马上换
                if (old.temp_code_rotation, old.temp_require_confirm) != (config.temp_code_rotation, config.temp_require_confirm) {
                    self.temp_changed.notify_one();
                }
            }
            // 这几种要写盘、要回执或者跟着单条管道走，由 serve_client 处理
            ToAgent::Devices { .. } | ToAgent::UpsertDevices { .. } | ToAgent::RemoveDevices { .. }
            | ToAgent::PlaybackPid { .. } | ToAgent::PromptCapable => {}
            ToAgent::RotateTempCode => self.rotate_temp_code(),
            ToAgent::Disconnect { id } => self.host.disconnect_peer(id),
            ToAgent::AskAnswer { id, allow } => {
                if let Some(tx) = self.asks.state.lock().unwrap_or_else(|e| e.into_inner()).waiting.remove(&id) {
                    diag::log!("agent: UI answered temporary connection request {id}: allow={allow}");
                    let _ = tx.send(allow);
                }
            }
        }
    }
}

impl HostHooks for Agent {
    fn video_restart_at(&self) -> Option<Instant> {
        self.restart_allowed_at
    }

    fn request_video_restart(&self) -> bool {
        if self.restart_allowed_at.is_none_or(|at| Instant::now() < at) || !self.status.borrow().asks.is_empty() {
            return false;
        }
        self.video_restart.notify_one();
        true
    }

    fn store(&self) -> &Store {
        &self.store
    }
    fn local_name(&self) -> String {
        self.name.clone()
    }
    fn config(&self) -> HostConfig {
        self.file.lock().unwrap_or_else(|e| e.into_inner()).config.clone()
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
            let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
            let (rotation, confirm) = (f.config.temp_code_rotation, f.config.temp_require_confirm);
            let (code, fresh) = crate::state::ensure_temp_code(&mut f.temp_code, rotation, confirm);
            if fresh && let Err(e) = f.save(&self.store) {
                diag::warn!("agent: saving temporary code failed: {e:#}");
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
            let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
            crate::state::rotate_temp_code(&mut f.temp_code);
            if let Err(e) = f.save(&self.store) { diag::warn!("agent: saving temporary code failed: {e:#}"); }
        }
        self.publish_temp_code();
        self.temp_changed.notify_one();
    }
    fn temp_code_changed(&self) -> Arc<Notify> {
        self.temp_changed.clone()
    }
    fn unattended_check(&self) -> Result<(), String> {
        let desk = media_win::desktop::input_desktop_name();
        if desk.eq_ignore_ascii_case("Default") {
            Ok(())
        } else {
            diag::log!("agent: input desktop is {desk:?}, refusing unpaired connections");
            Err("对方电脑锁屏了、还没登录或正在确认管理员权限，现在只有已配对的设备能连".into())
        }
    }
    fn ask_allow(&self, name: String) -> BoxFuture<bool> {
        let (asks, status) = (self.asks.clone(), self.status.clone());
        Box::pin(async move {
            let deadline = Instant::now() + Duration::from_secs(u64::from(TEMP_CONFIRM_SECS));
            let name = stream_proto::chain::display_name(&name);
            let pending = {
                let mut state = asks.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.capable_uis == 0 {
                    None
                } else {
                    let id = asks.next_id.fetch_add(1, Ordering::Relaxed) + 1;
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    state.waiting.insert(id, tx);
                    Some((PendingAsk { asks: asks.clone(), status: status.clone(), id }, rx))
                }
            };
            if let Some((guard, rx)) = pending {
                status.send_modify(|s| s.asks.push(AgentAsk { id: guard.id, peer: name.clone(), timeout_secs: TEMP_CONFIRM_SECS }));
                let answer = tokio::time::timeout_at(deadline.into(), rx).await;
                drop(guard);
                match answer {
                    Ok(Ok(allow)) => return allow,
                    Err(_) => return false,
                    // 界面断开了：剩下的时间里自己弹窗问
                    Ok(Err(_)) => diag::warn!("agent: UI went away while asking, asking in own window"),
                }
            }
            let left = deadline.saturating_duration_since(Instant::now()).as_secs() as u32;
            if left < 3 {
                return false;
            }
            tokio::time::timeout_at(deadline.into(), ask_in_own_window(&name, left)).await.unwrap_or(false)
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

/// 在登录用户的会话里起确认框进程问“是否允许”；起不来或出错按拒绝算。
async fn ask_in_own_window(peer: &str, timeout_secs: u32) -> bool {
    let mut child = match crate::service::start_user_prompt(peer, timeout_secs) {
        Ok(child) => child,
        Err(err) => {
            diag::warn!("agent: cannot open prompt in interactive user session, declining: {err:#}");
            return false;
        }
    };
    loop {
        match child.poll_exit() {
            Ok(Some(code)) => return code == crate::prompt::EXIT_ALLOW as u32,
            Ok(None) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(err) => {
                diag::warn!("agent: prompt failed, declining: {err:#}");
                return false;
            }
        }
    }
}

/// 返回 true 时，代理已完成清理，需要服务为新显卡环境启动一个新进程。
pub fn run(stop_event: Option<&str>, gpu_cooldown_secs: u64) -> Result<bool> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::{Foundation::WAIT_TIMEOUT, Storage::FileSystem::SYNCHRONIZE, System::Threading::{OpenEventW, WaitForSingleObject}};
    // A command-line event is only a shutdown signal. It is not proof that
    // this process was started by the service or that its storage is secure.
    if crate::service::debug_machine_home().is_none() {
        crate::service::prepare_machine_dir()?;
    }
    let stop = if let Some(name) = stop_event {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let handle = unsafe { OpenEventW(SYNCHRONIZE, 0, wide.as_ptr()) };
        if handle.is_null() { return Err(std::io::Error::last_os_error().into()); }
        Some(unsafe { OwnedHandle::from_raw_handle(handle) })
    } else {
        None
    };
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
    let file = AgentFile::load_or_set_aside(&state_path())?;
    let enabled = file.config.enabled;
    let temp_changed = Arc::new(Notify::new());
    let (status, _) = watch::channel(AgentStatus {
        host: HostStatus::Off,
        host_id,
        temp_code: file.temp_code.clone(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        asks: Vec::new(),
    });
    let agent = Arc::new(Agent {
        rt: rt.handle().clone(),
        store,
        name: peerlink::host_name(),
        file: Mutex::new(file),
        config_gate: Mutex::new(()),
        status,
        host: HostSlot::new(),
        temp_changed,
        signal: Arc::new(tokio::sync::Mutex::new(None)),
        asks: Arc::default(),
        video_restart: Notify::new(),
        restart_allowed_at: stop.as_ref().map(|_| {
            Instant::now() + Duration::from_secs(gpu_cooldown_secs).min(crate::service::VIDEO_RESTART_COOLDOWN)
        }),
    });
    if enabled {
        agent.start_host();
    }
    let result = rt.block_on(async {
        let exit = async {
            let Some(stop) = stop else { return std::future::pending::<()>().await };
            while unsafe { WaitForSingleObject(stop.as_raw_handle(), 0) } == WAIT_TIMEOUT {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        };
        let result = tokio::select! {
            result = serve_pipe(agent.clone()) => result.map(|_| false),
            _ = exit => Ok(false),
            _ = agent.video_restart.notified() => Ok(true),
        };
        agent.stop_host();
        let _ = tokio::time::timeout(Duration::from_secs(5), agent.host.wait_stopped()).await;
        result
    });
    rt.shutdown_timeout(Duration::from_secs(1));
    result
}

/// 管道的访问权限：只有 SYSTEM 和管理员能连（界面是以管理员权限运行的）。
fn pipe_security() -> Result<Descriptor> {
    // 测试时（数据目录指到别处）也让交互登录的普通用户连，方便不用管理员权限试管道协议
    let mut sddl = String::from("D:P(A;;GA;;;SY)(A;;GA;;;BA)");
    if crate::service::debug_machine_home().is_some() {
        sddl.push_str("(A;;GA;;;IU)");
    }
    Descriptor::parse(&sddl).context("管道权限描述无效")
}

const MAX_PIPE_LINE: usize = 512 * 1024;
const PIPE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Reply {
    Status(AgentStatus),
    Removed { removed: Vec<EndpointId> },
}

// fill_buf is cancellation safe. Keep the partial line outside select!.
async fn read_line<R: tokio::io::AsyncBufRead + Unpin>(rd: &mut R, buf: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    loop {
        let next = rd.fill_buf().await?;
        if next.is_empty() {
            if buf.is_empty() { return Ok(None); }
            bail!("管道消息不完整");
        }
        let end = next.iter().position(|&c| c == b'\n');
        let n = end.unwrap_or(next.len());
        if buf.len() + n > MAX_PIPE_LINE { bail!("管道消息过大"); }
        buf.extend_from_slice(&next[..n]);
        rd.consume(n + usize::from(end.is_some()));
        if end.is_some() { return Ok(Some(std::mem::take(buf))); }
    }
}

async fn write_line<W: tokio::io::AsyncWrite + Unpin, T: Serialize>(wr: &mut W, value: &T) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    if line.len() > MAX_PIPE_LINE { bail!("管道消息过大"); }
    line.push(b'\n');
    tokio::time::timeout(PIPE_TIMEOUT, wr.write_all(&line)).await.context("管道写入超时")??;
    Ok(())
}

async fn serve_client(
    agent: Arc<Agent>,
    server: tokio::net::windows::named_pipe::NamedPipeServer,
) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    let mut pid = 0;
    unsafe { windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId(server.as_raw_handle(), &mut pid); }
    let mut client = PipeClient::new(agent.asks.clone(), pid);
    let (rd, mut wr) = tokio::io::split(server);
    let mut rd = BufReader::new(rd);
    let mut buf = Vec::new();
    let mut status = agent.status.subscribe();
    status.mark_changed();
    // 这条管道上有设备列表没存下来的原因，等对方来要回执时用
    let mut unsaved = None;
    loop {
        tokio::select! {
            changed = status.changed() => {
                if changed.is_err() { break; }
                let st = status.borrow_and_update().clone();
                write_line(&mut wr, &st).await?;
            }
            line = read_line(&mut rd, &mut buf) => {
                let Some(line) = line? else { break };
                match serde_json::from_slice::<ToAgent>(&line)? {
                    ToAgent::PromptCapable => client.register(),
                    ToAgent::PlaybackPid { pid } => client.playback(pid),
                    ToAgent::Devices { devices } | ToAgent::UpsertDevices { devices } => {
                        let (store, count) = (agent.store.clone(), devices.len());
                        match tokio::task::spawn_blocking(move || store.upsert_devices(&devices)).await? {
                            Ok(true) => diag::log!("agent: paired devices merged ({count} from UI)"),
                            Ok(false) => {}
                            // 不在这里断开：界面断线会马上重连补发，磁盘一直写不进就会反复断
                            Err(err) => {
                                diag::warn!("agent: saving device list failed: {err:#}");
                                unsaved = Some(err);
                            }
                        }
                    }
                    ToAgent::RemoveDevices { ids, revoked_at } => {
                        // 空的撤销只用来确认前面的合并都存好了（见 sync_devices_at），没存好就不能给回执
                        if ids.is_empty() && let Some(err) = unsaved.take() {
                            return Err(err.context("设备列表没存下来"));
                        }
                        let store = agent.store.clone();
                        let removed = tokio::task::spawn_blocking(move || {
                            let entries: Vec<_> = ids.iter().enumerate()
                                .map(|(i, &id)| (id, revoked_at.get(i).copied().flatten())).collect();
                            store.remove_devices_at(&entries)?;
                            anyhow::Ok(ids)
                        }).await??;
                        // Ack only after atomic persistence, including idempotent retries.
                        write_line(&mut wr, &Reply::Removed { removed }).await?;
                    }
                    cmd => agent.apply(cmd),
                }
            }
        }
    }
    Ok(())
}

async fn serve_pipe(agent: Arc<Agent>) -> Result<()> {
    let mut first = true;
    loop {
        let server = {
            let security = pipe_security()?;
            let mut sa = security.attributes();
            let result = unsafe {
                ServerOptions::new().first_pipe_instance(first).reject_remote_clients(true)
                    .create_with_security_attributes_raw(PIPE_NAME, &mut sa as *mut _ as *mut c_void)
            };
            result.with_context(|| format!("创建管道 {PIPE_NAME} 失败（已经有一个代理在运行？）"))?
        };
        first = false;
        if let Err(err) = server.connect().await {
            diag::warn!("agent: pipe connect failed: {err}");
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        let agent = agent.clone();
        tokio::spawn(async move {
            if let Err(err) = serve_client(agent, server).await {
                diag::warn!("agent: pipe connection ended: {err:#}");
            }
        });
    }
}

/// 连上代理的管道，并确认对面就是系统服务的代理。
///
/// 管道名谁都能抢先创建（代理重启的间隙）：不核对的话，冒充的服务端能伪造撤销回执，
/// 界面和命令行就以为授权已经撤销了。
fn open_agent_pipe(pipe: &str) -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    let client = ClientOptions::new().open(pipe)?;
    // 调试时（数据目录指到别处）代理以当前用户身份运行。
    let allow_current_user = cfg!(test) || crate::service::debug_machine_home().is_some();
    pipe_server::verify(&client, allow_current_user)?;
    Ok(client)
}

pub(crate) use pipe_server::running_as_system;

mod pipe_server {
    use std::{os::windows::io::AsRawHandle, ptr::null_mut};

    use anyhow::{Result, bail};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GetLastError, HANDLE},
        Security::{EqualSid, GetTokenInformation, IsWellKnownSid, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid},
        System::{
            Pipes::GetNamedPipeServerProcessId,
            Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
        },
    };

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) { unsafe { CloseHandle(self.0); } }
    }

    /// 进程令牌里的用户 SID（按 `TOKEN_USER` 布局存放）。
    fn token_user(process: HANDLE) -> std::io::Result<Vec<u64>> {
        unsafe {
            let mut token = null_mut();
            if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let token = Handle(token);
            let mut len = 0;
            GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut len);
            let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
            if GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(buf)
        }
    }

    fn sid_of(user: &[u64]) -> windows_sys::Win32::Security::PSID {
        unsafe { (*(user.as_ptr() as *const TOKEN_USER)).User.Sid }
    }

    /// 本进程是不是 SYSTEM 身份（服务拉起的代理）。
    pub(crate) fn running_as_system() -> bool {
        unsafe { token_user(GetCurrentProcess()).is_ok_and(|user| IsWellKnownSid(sid_of(&user), WinLocalSystemSid) != 0) }
    }

    pub(super) fn verify(pipe: &impl AsRawHandle, allow_current_user: bool) -> Result<()> {
        unsafe {
            let mut pid = 0;
            if GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) == 0 {
                bail!("无法确认管道服务端（错误 {}）", GetLastError());
            }
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process.is_null() {
                bail!("无法确认管道服务端进程 {pid}（错误 {}）", GetLastError());
            }
            let process = Handle(process);
            let user = match token_user(process.0) {
                Ok(user) => user,
                Err(err) => bail!("无法确认管道服务端进程 {pid} 的身份：{err}"),
            };
            if IsWellKnownSid(sid_of(&user), WinLocalSystemSid) != 0 {
                return Ok(());
            }
            if allow_current_user && let Ok(me) = token_user(GetCurrentProcess())
                && EqualSid(sid_of(&user), sid_of(&me)) != 0 {
                return Ok(());
            }
            bail!("管道服务端进程 {pid} 不是系统服务，拒绝连接");
        }
    }
}

/// 服务报告 Running 时代理可能还在加载插件。单独连接一条经过身份验证的管道，
/// 等新代理报告可用，不拿界面里残留的旧状态判断是否启动成功。
pub(crate) async fn wait_until_ready(enabled: bool) -> Result<()> {
    wait_until_ready_at(PIPE_NAME, enabled).await
}

async fn wait_until_ready_at(pipe: &str, enabled: bool) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Ok(client) = open_agent_pipe(pipe) {
                let mut reader = BufReader::new(client);
                let mut buf = Vec::new();
                while let Some(line) = read_line(&mut reader, &mut buf).await? {
                    let Reply::Status(status) = serde_json::from_slice(&line)? else { continue };
                    match status.host {
                        HostStatus::Listening { .. } | HostStatus::Controlled { .. } => return Ok(()),
                        HostStatus::Off if !enabled => return Ok(()),
                        HostStatus::Error(reason) => bail!("被控端启动失败，{reason}"),
                        _ => {}
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }).await.context("被控服务已请求启动，但尚未收到新代理的就绪确认")?
}

/// 让服务撤销这些身份的授权，`at` 是用户取消配对的时间。服务落盘后才返回成功。
pub(crate) async fn revoke(ids: Vec<EndpointId>, at: u64) -> Result<()> {
    revoke_at(PIPE_NAME, ids, at).await
}

async fn revoke_at(pipe: &str, ids: Vec<EndpointId>, at: u64) -> Result<()> {
    let cmd = ToAgent::RemoveDevices { ids: ids.clone(), revoked_at: vec![Some(at); ids.len()] };
    request_at(pipe, &[cmd], &ids, "系统服务尚未确认解除配对").await
}

/// 把已配对设备合并进服务（命令行配对后用），服务处理完才返回。
pub(crate) async fn sync_devices(devices: Vec<Device>) -> Result<()> {
    sync_devices_at(PIPE_NAME, devices).await
}

async fn sync_devices_at(pipe: &str, devices: Vec<Device>) -> Result<()> {
    let mut cmds: Vec<_> = devices.chunks(128).map(|batch| ToAgent::UpsertDevices { devices: batch.to_vec() }).collect();
    // 合并没有回执：跟一条什么都不删的撤销，收到它的回执说明前面的都存好了
    cmds.push(ToAgent::RemoveDevices { ids: Vec::new(), revoked_at: Vec::new() });
    request_at(pipe, &cmds, &[], "系统服务没有确认存好设备列表").await
}

/// 单独开一条管道发命令，等到撤销回执里正好是 `ids`。
async fn request_at(pipe: &str, cmds: &[ToAgent], ids: &[EndpointId], unanswered: &str) -> Result<()> {
    tokio::time::timeout(PIPE_TIMEOUT, async {
        let client = open_agent_pipe(pipe).context("无法连接系统服务，请检查服务和管理员权限")?;
        let (rd, mut wr) = tokio::io::split(client);
        let mut rd = BufReader::new(rd);
        let mut buf = Vec::new();
        for cmd in cmds {
            write_line(&mut wr, cmd).await?;
        }
        while let Some(line) = read_line(&mut rd, &mut buf).await? {
            if let Reply::Removed { removed } = serde_json::from_slice(&line)? && removed == ids {
                return Ok(());
            }
        }
        bail!("{unanswered}")
    }).await.context("等系统服务确认超时")?
}

#[derive(Clone)]
pub struct AgentLink {
    tx: mpsc::UnboundedSender<ToAgent>,
    connected: Arc<AtomicBool>,
}

impl AgentLink {
    /// 返回现在连没连着服务。没连着时命令会丢掉：设置和设备列表连上后整份补发，其他操作要告诉用户没生效。
    pub fn send(&self, cmd: ToAgent) -> bool {
        let _ = self.tx.send(cmd);
        self.connected.load(Ordering::Relaxed)
    }

    /// `on_status` 报告连接状态。只有收到代理落盘后的回执才调用 `on_delivered`。
    pub fn start(
        rt: &tokio::runtime::Handle,
        on_connect: impl Fn() -> Vec<ToAgent> + Send + Sync + 'static,
        on_status: impl Fn(Option<AgentStatus>) + Send + Sync + 'static,
        on_delivered: impl Fn(&ToAgent) + Send + Sync + 'static,
    ) -> Self {
        Self::start_at(PIPE_NAME.to_string(), rt, on_connect, on_status, on_delivered)
    }

    fn start_at(
        pipe: String,
        rt: &tokio::runtime::Handle,
        on_connect: impl Fn() -> Vec<ToAgent> + Send + Sync + 'static,
        on_status: impl Fn(Option<AgentStatus>) + Send + Sync + 'static,
        on_delivered: impl Fn(&ToAgent) + Send + Sync + 'static,
    ) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<ToAgent>();
        let connected = Arc::new(AtomicBool::new(false));
        let up = connected.clone();
        rt.spawn(async move {
            let mut reported_down = false;
            loop {
                if rx.is_closed() { return; }
                let client = match open_agent_pipe(&pipe) {
                    Ok(c) => {
                        reported_down = false;
                        c
                    }
                    Err(err) => {
                        if !reported_down {
                            diag::log!("gui: system service agent not reachable yet: {err}");
                            reported_down = true;
                        }
                        // 每次都报：连不上的原因会变（服务后来启动了、停了）
                        on_status(None);
                        // 连不上时攒着的命令没用了（连上时会补发完整的设置和设备列表）
                        if rx.is_closed() { return; }
                        let retry = tokio::time::sleep(Duration::from_secs(1));
                        tokio::pin!(retry);
                        loop {
                            tokio::select! {
                                _ = &mut retry => break,
                                cmd = rx.recv() => if cmd.is_none() { return; },
                            }
                        }
                        continue;
                    }
                };
                diag::log!("gui: connected to system service agent");
                up.store(true, Ordering::Relaxed);
                let (rd, mut wr) = tokio::io::split(client);
                let mut rd = BufReader::new(rd);
                let mut buf = Vec::new();
                let mut ok = true;
                for cmd in on_connect() {
                    if !ok {
                        break;
                    }
                    ok = write_line(&mut wr, &cmd).await.is_ok();
                }
                while ok {
                    tokio::select! {
                        line = read_line(&mut rd, &mut buf) => match line {
                            Ok(Some(line)) => match serde_json::from_slice::<Reply>(&line) {
                                Ok(Reply::Status(st)) => on_status(Some(st)),
                                Ok(Reply::Removed { removed: ids }) => on_delivered(&ToAgent::RemoveDevices { ids, revoked_at: Vec::new() }),
                                Err(err) => diag::warn!("gui: bad status from agent: {err}"),
                            },
                            _ => break,
                        },
                        cmd = rx.recv() => match cmd {
                            Some(cmd) => {
                                ok = write_line(&mut wr, &cmd).await.is_ok();
                            }
                            None => return,
                        },
                    }
                }
                up.store(false, Ordering::Relaxed);
                diag::warn!("gui: connection to system service agent lost");
                on_status(None);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
        Self { tx, connected }
    }
}

#[cfg(test)]
mod review_regressions {
    use super::*;

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn isolated_agent() -> (Scratch, Arc<Agent>, watch::Receiver<AgentStatus>) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("ggyc-agent-test-{}-{}-{}",
            std::process::id(), crate::state::now_unix_secs(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir(&dir).unwrap();
        let (status, reader) = watch::channel(AgentStatus {
            host: HostStatus::Off,
            host_id: String::new(),
            temp_code: None,
            version: String::new(),
            asks: vec![],
        });
        let agent = Agent {
            rt: tokio::runtime::Handle::current(),
            store: Store::at(dir.clone()).unwrap(),
            name: "local-test".into(),
            file: Mutex::new(AgentFile::default()),
            config_gate: Mutex::new(()),
            status,
            host: HostSlot::new(),
            temp_changed: Arc::new(Notify::new()),
            signal: Arc::new(tokio::sync::Mutex::new(None)),
            asks: Arc::default(),
            video_restart: Notify::new(),
            restart_allowed_at: None,
        };
        (Scratch(dir), Arc::new(agent), reader)
    }

    #[tokio::test]
    async fn video_restart_requires_supervision_cooldown_and_no_pending_prompt() {
        let (_scratch, mut agent, mut reader) = isolated_agent();
        assert!(!agent.request_video_restart());
        Arc::get_mut(&mut agent).unwrap().restart_allowed_at = Some(Instant::now() + Duration::from_secs(15));
        assert!(!agent.request_video_restart());
        Arc::get_mut(&mut agent).unwrap().restart_allowed_at = Some(Instant::now());

        let mut client = PipeClient::new(agent.asks.clone(), 0);
        client.register();
        let task = tokio::spawn(agent.ask_allow("peer".into()));
        reader.changed().await.unwrap();
        assert!(!agent.request_video_restart());
        let id = reader.borrow().asks[0].id;
        agent.apply(ToAgent::AskAnswer { id, allow: false });
        assert!(!task.await.unwrap());
        tokio::select! {
            biased;
            _ = agent.video_restart.notified() => panic!("unexpected restart"),
            _ = std::future::ready(()) => {}
        }
        assert!(agent.request_video_restart());
        tokio::time::timeout(Duration::from_secs(1), agent.video_restart.notified()).await.unwrap();
    }

    #[tokio::test]
    async fn service_restart_waits_for_a_fresh_ready_status_on_the_verified_pipe() {
        let (_scratch, agent, reader) = isolated_agent();
        for (case, (enabled, state)) in [
            (true, HostStatus::Listening { lan_addr: "127.0.0.1:0".into(), p2p_online: false }),
            (true, HostStatus::Error("test-error".into())),
            (false, HostStatus::Off),
        ].into_iter().enumerate() {
            let name = format!(r"\\.\pipe\ggyc-ready-{}-{case}", std::process::id());
            let mut server = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name).unwrap();
            let check = wait_until_ready_at(&name, enabled);
            tokio::pin!(check);
            let send = async {
                server.connect().await.unwrap();
                agent.set_status(HostStatus::Starting);
                let starting = reader.borrow().clone();
                write_line(&mut server, &starting).await.unwrap();
                if enabled {
                    agent.set_status(HostStatus::Off);
                    let off = reader.borrow().clone();
                    write_line(&mut server, &off).await.unwrap();
                }
            };
            tokio::select! {
                res = &mut check => panic!("premature result: {res:?}"),
                _ = send => {}
            }
            assert!(tokio::time::timeout(Duration::from_millis(30), &mut check).await.is_err());
            agent.set_status(state.clone());
            let final_status = reader.borrow().clone();
            write_line(&mut server, &final_status).await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(2), check).await.unwrap();
            if let HostStatus::Error(reason) = state {
                assert!(result.unwrap_err().to_string().contains(&reason));
            } else {
                result.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn review_cancel_prompt_removes_pending_entry() {
        let (_scratch, agent, mut reader) = isolated_agent();
        let mut client = PipeClient::new(agent.asks.clone(), 0);
        client.register();
        let task = tokio::spawn(agent.ask_allow("peer A".into()));
        reader.changed().await.unwrap();
        assert_eq!(reader.borrow().asks.len(), 1);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let waiting = agent.asks.state.lock().unwrap().waiting.len();
        let visible = reader.borrow().asks.len();
        assert_eq!((waiting, visible), (0, 0), "cancel should remove both entries");
    }

    #[tokio::test]
    async fn line_limits_and_partial_reads_survive_select_cancellation() {
        let (mut tx, rx) = tokio::io::duplex(64);
        let mut reader = BufReader::new(rx);
        let mut buf = Vec::new();
        tx.write_all(b"half").await.unwrap();
        tokio::select! {
            biased;
            _ = read_line(&mut reader, &mut buf) => panic!("incomplete line"),
            _ = std::future::ready(()) => {}
        }
        assert_eq!(buf, b"half");
        tx.write_all(b"-line\nnext\nend").await.unwrap();
        drop(tx);
        for expected in ["half-line", "next"] {
            assert_eq!(read_line(&mut reader, &mut buf).await.unwrap().unwrap(), expected.as_bytes());
        }
        assert!(read_line(&mut reader, &mut buf).await.is_err());
        let mut over = vec![b'x'; MAX_PIPE_LINE + 1];
        assert!(read_line(&mut over.as_slice(), &mut Vec::new()).await.is_err());
        over[MAX_PIPE_LINE] = b'\n';
        assert_eq!(read_line(&mut over.as_slice(), &mut Vec::new()).await.unwrap().unwrap().len(), MAX_PIPE_LINE);
        assert!(write_line(&mut tokio::io::sink(), &"a".repeat(MAX_PIPE_LINE)).await.is_err());
    }

    #[tokio::test]
    async fn disconnect_only_drops_the_last_capable_ui_and_its_playback() {
        let asks = Arc::new(Asks::default());
        let mut first = PipeClient::new(asks.clone(), 123);
        let mut second = PipeClient::new(asks.clone(), 456);
        first.register();
        first.register();
        second.register();
        first.playback(456);
        assert!(asks.state.lock().unwrap().playback.is_empty());
        first.playback(123);
        second.playback(456);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        asks.state.lock().unwrap().waiting.insert(1, tx);
        drop(second);
        assert_eq!(asks.state.lock().unwrap().playback, vec![(first.id, 123)]);
        assert!(matches!(rx.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty)));
        drop(first);
        assert!(rx.await.is_err());
        let state = asks.state.lock().unwrap();
        assert!(state.playback.is_empty());
        assert_eq!(state.capable_uis, 0);
    }

    #[tokio::test]
    async fn status_and_prompt_answers_survive_cancellation() {
        let (_scratch, agent, mut reader) = isolated_agent();
        let mut client = PipeClient::new(agent.asks.clone(), 0);
        client.register();
        let task = tokio::spawn(agent.ask_allow("device\nname".into()));
        reader.changed().await.unwrap();
        let ask = reader.borrow_and_update().asks[0].clone();
        assert_eq!(ask.peer, "device name");
        agent.apply(ToAgent::AskAnswer { id: ask.id + 1, allow: false });
        assert!(!task.is_finished());
        agent.apply(ToAgent::AskAnswer { id: ask.id, allow: true });
        assert!(task.await.unwrap());
        assert!(reader.borrow().asks.is_empty());
    }

    #[tokio::test]
    async fn corrupt_configuration_is_preserved_and_does_not_change_the_running_config() {
        let (scratch, agent, _) = isolated_agent();
        let path = scratch.0.join("host-state.json");
        assert_eq!(AgentFile::load(&path).unwrap().config, HostConfig::default());
        std::fs::write(&path, b"bad json").unwrap();
        assert!(AgentFile::load(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"bad json");
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        let disabled = HostConfig { enabled: false, ..Default::default() };
        agent.apply(ToAgent::Config { config: disabled.clone() });
        assert_eq!(agent.config(), HostConfig::default());
        std::fs::remove_dir(&path).unwrap();
        agent.apply(ToAgent::Config { config: disabled.clone() });
        assert_eq!(agent.config(), disabled);
        agent.apply(ToAgent::RotateTempCode);
        let saved = AgentFile::load(&path).unwrap();
        assert_eq!(saved.config, disabled);
        assert!(saved.temp_code.is_some());
    }

    #[test]
    fn a_corrupt_host_state_is_set_aside_instead_of_stopping_the_agent() {
        let dir = std::env::temp_dir().join(format!("ggyc-agent-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let _scratch = Scratch(dir.clone());
        let path = dir.join("host-state.json");
        std::fs::write(&path, b"bad json").unwrap();
        let file = AgentFile::load_or_set_aside(&path).unwrap();
        // 不知道用户原来开没开“允许被控”，等界面发设置过来之前按没开
        assert!(!file.config.enabled && file.temp_code.is_none());
        assert_eq!(std::fs::read(dir.join("host-state.json.bad")).unwrap(), b"bad json");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_missing_service_keeps_being_reported_and_commands_say_they_were_lost() {
        let reports = Arc::new(AtomicU64::new(0));
        let seen = reports.clone();
        let link = AgentLink::start_at(
            format!(r"\\.\pipe\ggyc-absent-{}", std::process::id()),
            &tokio::runtime::Handle::current(),
            Vec::new,
            move |status| {
                assert!(status.is_none());
                seen.fetch_add(1, Ordering::Relaxed);
            },
            |_| {},
        );
        // 原因会变（服务后来启动了、停了），只报一次的话界面上一直是旧提示
        tokio::time::timeout(Duration::from_secs(5), async {
            while reports.load(Ordering::Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("reported only once");
        assert!(!link.send(ToAgent::RotateTempCode));
    }

    #[tokio::test]
    async fn devices_paired_from_the_command_line_reach_the_service() {
        let (_scratch, agent, _) = isolated_agent();
        let name = format!(r"\\.\pipe\ggyc-sync-{}", std::process::id());
        let key = peerlink::code::ShortCode::generate().endpoint_id(peerlink::code::CodeKind::Pair);
        let device = Device { name: "pc".into(), id: key, controller_id: None, known_host_id: None, paired_at_ns: 1, platform: None, files: false };
        let server = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name).unwrap();
        let serving = tokio::spawn({
            let agent = agent.clone();
            async move {
                server.connect().await?;
                serve_client(agent, server).await
            }
        });
        sync_devices_at(&name, vec![device.clone()]).await.unwrap();
        assert_eq!(agent.store.devices().unwrap(), vec![device]);
        serving.abort();
    }

    /// 服务那边存不下设备列表时，命令行不能当成同步好了。
    #[tokio::test]
    async fn a_device_list_the_service_could_not_save_is_not_confirmed() {
        let (scratch, agent, _) = isolated_agent();
        let name = format!(r"\\.\pipe\ggyc-unsaved-{}", std::process::id());
        let key = peerlink::code::ShortCode::generate().endpoint_id(peerlink::code::CodeKind::Pair);
        let device = Device { name: "pc".into(), id: key, controller_id: None, known_host_id: None, paired_at_ns: 1, platform: None, files: false };
        // 同名目录占着位置，写不进去
        std::fs::create_dir(scratch.0.join("devices.json")).unwrap();
        let server = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name).unwrap();
        let serving = tokio::spawn(async move {
            server.connect().await?;
            serve_client(agent, server).await
        });
        let err = sync_devices_at(&name, vec![device]).await.unwrap_err();
        assert!(format!("{err:#}").contains("没有确认存好"), "{err:#}");
        assert!(serving.await.unwrap().is_err());
    }

    /// 关掉或打开确认会改变码的有效期，被控循环要马上重新检查。
    #[tokio::test]
    async fn switching_confirmation_rechecks_the_temporary_code() {
        let (_scratch, agent, _) = isolated_agent();
        let off = HostConfig { enabled: false, temp_require_confirm: false, ..Default::default() };
        let on = HostConfig { temp_require_confirm: true, ..off.clone() };
        for config in [off, on] {
            agent.apply(ToAgent::Config { config });
            tokio::time::timeout(Duration::from_secs(1), agent.temp_changed.notified()).await.expect("没有重新检查");
        }
    }

    #[tokio::test]
    async fn live_private_pipe_acknowledges_only_a_persisted_removal() {
        let (scratch, agent, _) = isolated_agent();
        let name = format!(r"\\.\pipe\ggyc-unit-{}", std::process::id());
        let server = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name).unwrap();
        let client = ClientOptions::new().open(&name).unwrap();
        server.connect().await.unwrap();
        let key = agent.store.secret_key().unwrap().public();
        agent.store.add_device("test", key).unwrap();
        let old = agent.store.devices().unwrap();
        let serving = tokio::spawn(serve_client(agent.clone(), server));
        let (rd, mut wr) = tokio::io::split(client);
        let mut rd = BufReader::new(rd);
        let mut buf = Vec::new();
        write_line(&mut wr, &ToAgent::RemoveDevices { ids: vec![key], revoked_at: Vec::new() }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(line) = read_line(&mut rd, &mut buf).await.unwrap() {
                if let Reply::Removed { removed } = serde_json::from_slice(&line).unwrap() {
                    assert_eq!(removed, vec![key]);
                    assert!(Store::at(scratch.0.clone()).unwrap().devices().unwrap().is_empty());
                    return;
                }
            }
            panic!("missing removal receipt");
        }).await.unwrap();
        agent.store.upsert_devices(&old).unwrap();
        assert!(agent.store.devices().unwrap().is_empty());
        drop((rd, wr));
        tokio::time::timeout(Duration::from_secs(2), serving).await.unwrap().unwrap().unwrap();
    }

    /// 离线排队的撤销晚于另一个账户的重新配对送到：按取消配对的时间判断，新配对保留。
    #[tokio::test]
    async fn a_queued_revocation_keeps_a_newer_pairing_from_another_account() {
        let (scratch, agent, _) = isolated_agent();
        let name = format!(r"\\.\pipe\ggyc-late-revoke-{}", std::process::id());
        let key = agent.store.secret_key().unwrap().public();
        let unpaired_at = peerlink::store::timestamp_ns();
        let newer = Device { name: "pc".into(), id: key, controller_id: None, known_host_id: None, paired_at_ns: unpaired_at + 1, platform: None, files: false };
        agent.store.upsert_devices(std::slice::from_ref(&newer)).unwrap();
        let server = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name).unwrap();
        let serving = tokio::spawn({
            let agent = agent.clone();
            async move {
                server.connect().await?;
                serve_client(agent, server).await
            }
        });
        revoke_at(&name, vec![key], unpaired_at).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), serving).await.unwrap().unwrap().unwrap();
        assert_eq!(Store::at(scratch.0.clone()).unwrap().devices().unwrap(), vec![newer]);
    }

    /// 抢先占了管道名的普通进程不被当成服务：只认 LocalSystem（测试和调试时另认当前用户）。
    #[tokio::test]
    async fn a_pipe_server_that_is_not_the_service_is_refused() {
        let name = format!(r"\\.\pipe\ggyc-impostor-{}", std::process::id());
        let server = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name).unwrap();
        let client = ClientOptions::new().open(&name).unwrap();
        server.connect().await.unwrap();
        let err = super::pipe_server::verify(&client, false).unwrap_err();
        assert!(err.to_string().contains("不是系统服务"), "{err:#}");
        super::pipe_server::verify(&client, true).unwrap();
    }

    #[test]
    fn removal_without_revocation_times_still_parses() {
        let key = peerlink::code::ShortCode::generate().endpoint_id(peerlink::code::CodeKind::Pair);
        let old = format!(r#"{{"type":"remove_devices","ids":["{key}"]}}"#);
        let parsed: ToAgent = serde_json::from_str(&old).unwrap();
        assert!(matches!(parsed, ToAgent::RemoveDevices { ids, revoked_at } if ids == vec![key] && revoked_at.is_empty()));
    }

    #[tokio::test]
    async fn failed_revocation_does_not_ack_and_can_be_retried() {
        let (scratch, agent, _) = isolated_agent();
        let name = format!(r"\\.\pipe\ggyc-revoke-test-{}", std::process::id());
        let key = agent.store.secret_key().unwrap().public();
        agent.store.add_device("test", key).unwrap();
        let block = scratch.0.join("revocations.json");
        std::fs::create_dir(&block).unwrap();
        // 模拟第一次落盘失败、重连成功和回执丢失后的重复投递。
        for attempt in 0..3 {
            let server = ServerOptions::new().first_pipe_instance(true).reject_remote_clients(true).create(&name).unwrap();
            let agent = agent.clone();
            let serving = tokio::spawn(async move {
                server.connect().await?;
                serve_client(agent, server).await
            });
            let result = revoke_at(&name, vec![key], peerlink::store::timestamp_ns()).await;
            let served = tokio::time::timeout(Duration::from_secs(5), serving).await.unwrap().unwrap();
            let store = Store::at(scratch.0.clone()).unwrap();
            if attempt == 0 {
                assert!(result.is_err() && served.is_err());
                std::fs::remove_dir(&block).unwrap();
                assert_eq!(store.devices().unwrap().len(), 1);
            } else {
                result.unwrap();
                served.unwrap();
                assert!(store.devices().unwrap().is_empty());
            }
        }
    }
}
