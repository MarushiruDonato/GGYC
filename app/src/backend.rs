//! 桌面界面后台调度层：托管 Tokio 运行时、本机被控端、设备在线探测、配对、诊断与远程会话生命周期。

use parking_lot::Mutex;
use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::Ordering,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use peerlink::{Device, Event, Sink, Store, code::ShortCode};
use stream_client::{ClientOptions, run_client_session};
use stream_proto::{MonitorInfo, connect_lan, stream_transport_config};
use tokio::sync::Notify;

use crate::{
    DEFAULT_HOST_PORT, parse_target_addr as parse_addr,
    platform,
    state::{
        AppSettings, ConnectionPreset, SessionRecord, TempCodeState, UiState, now_unix_secs,
    },
};

/// 有人用临时连接码连进来时，确认框等本机用户多少秒（要比控制方等待的 45 秒短）。
pub(crate) const TEMP_CONFIRM_SECS: u32 = 30;

/// [`Backend::flash_banner`] 的提示显示多久。
const FLASH_BANNER_SECS: u64 = 4;

/// 配对码等待时连不上信令服务器的提示。
const OFFLINE_NOTE: &str = "暂未连上信令服务器，对方可能找不到本机";

pub use peerlink::presence::{DeviceStatus as DeviceOnline, StatusGroup, StatusTone};

/// 正连着本机的一台控制端（或来做网络测试的）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Controller {
    /// 断开时用它指明是哪一台，本机各进程之间也不重复
    pub id: u64,
    pub peer: String,
    pub since_unix: u64,
    pub is_probe: bool,
    /// 它带来的控制链（它的上游加上它自己）；本机再往外连时接在后面传下去，用来发现回环
    pub chain: Vec<stream_proto::ChainHop>,
    /// 是哪台已配对设备（没配对的为空）和它的系统，界面据此补上设备列表里的系统类型
    pub peer_id: Option<String>,
    pub peer_platform: Option<peerlink::Platform>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HostStatus {
    Off,
    Starting,
    Listening {
        lan_addr: String,
        p2p_online: bool,
    },
    Controlled {
        /// 按接入先后排列，不会为空
        sessions: Vec<Controller>,
        p2p_online: bool,
        lan_addr: String,
    },
    Unavailable(String),
    Error(String),
}

impl HostStatus {
    pub fn sessions(&self) -> &[Controller] {
        match self {
            Self::Controlled { sessions, .. } => sessions,
            _ => &[],
        }
    }

    /// 系统服务和界面里的兼容被控端可以同时各有人连着，合成一份给界面显示；没人连着时以服务的状态为准。
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn with_legacy(&self, legacy: &Self) -> Self {
        let Self::Controlled { sessions: extra, p2p_online, lan_addr } = legacy else { return self.clone() };
        let (p2p_online, lan_addr) = match self {
            Self::Controlled { p2p_online, lan_addr, .. } | Self::Listening { p2p_online, lan_addr } => (*p2p_online, lan_addr),
            _ => (*p2p_online, lan_addr),
        };
        let mut sessions = [self.sessions(), extra].concat();
        sessions.sort_by_key(|c| c.since_unix);
        Self::Controlled { sessions, p2p_online, lan_addr: lan_addr.clone() }
    }
}

#[derive(Debug, Clone)]
pub enum DoctorStatus {
    Idle,
    Running,
    Done(peerlink::doctor::Report),
    Error(String),
}

/// 网络测试的结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkTestOutcome {
    Running,
    Completed,
    /// 用户点了取消：已经测完的项目照常展示
    Cancelled,
    /// 连不上或中途断开：已经测完的项目照常展示
    Failed(String),
}

/// 测试走的线路（和正式串流一样打洞得到的直连通道）。
#[derive(Debug, Clone)]
pub struct LinkTestRoute {
    pub route: stream_client::RouteKind,
    pub peer_addr: SocketAddr,
    /// 第几轮打通
    pub punch_rounds: u32,
    /// 局域网直连没有打洞，是 None
    pub punch: Option<peerlink::punch::PunchReport>,
}

/// 一次网络测试。只在内存里，关掉报表就丢掉，不保存，也不用于任何功能。
#[derive(Debug, Clone)]
pub struct LinkTestState {
    generation: u64,
    pub device_id: String,
    pub device_name: String,
    pub outcome: LinkTestOutcome,
    /// 正在测哪一项；还在建立连接时为 None
    pub phase: Option<stream_proto::probe::ProbePhase>,
    /// 现在在做什么（一句话）
    pub stage: String,
    pub route: Option<LinkTestRoute>,
    pub results: stream_proto::probe::ProbeResults,
}

impl LinkTestState {
    fn update_if_current(&mut self, generation: u64, update: impl FnOnce(&mut Self)) -> bool {
        if self.generation != generation { return false; }
        update(self);
        true
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairListenStatus {
    Idle,
    Starting,
    Waiting { code: String, note: Option<String>, expires_at: Instant },
    Succeeded(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairJoinStatus {
    Idle,
    Joining,
    Succeeded(String),
    Error(String),
}

/// 用户允许控制与 macOS 授权是两件事。只有两项都满足才向被控循环提供键鼠。
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MacInputState {
    Off,
    NeedsPermission,
    Ready,
}

#[cfg(target_os = "macos")]
impl MacInputState {
    fn new(requested: bool, authorized: bool) -> Self {
        match (requested, authorized) {
            (false, _) => Self::Off,
            (true, false) => Self::NeedsPermission,
            (true, true) => Self::Ready,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Off => "仅观看 · 键鼠控制已关闭",
            Self::NeedsPermission => "仅观看 · 请授权辅助功能",
            Self::Ready => "已允许键鼠控制",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BackendSnapshot {
    /// 装了系统服务：被控端在服务的代理进程里跑，这里只显示它的状态、把设置发给它
    pub service_mode: bool,
    /// 装了系统服务时，服务和界面里的兼容被控端各自最近一次的状态，合起来就是 `host_status`
    pub agent_host_status: HostStatus,
    legacy_host_status: HostStatus,
    /// 测试用：之后打开的会话按这个条件模拟网络。只放在内存里，重启程序就恢复成不模拟
    pub network_sim: stream_proto::netsim::NetworkSim,
    pub local_name: String,
    pub local_device_id: String,
    pub is_elevated: bool,
    pub encoder_label: String,
    pub monitors: Vec<MonitorInfo>,
    pub host_status: HostStatus,
    #[cfg(target_os = "macos")]
    mac_input_access: bool,
    pub devices: Vec<Device>,
    pub online_map: HashMap<String, DeviceOnline>,
    pub doctor: DoctorStatus,
    pub pair_listen: PairListenStatus,
    pub pair_join: PairJoinStatus,
    pub(crate) active_sessions: sessions::ActiveSessions,
    pub ui_state: UiState,
    /// 装了系统服务时，服务推过来的临时连接码：只在界面上显示，不写进 `ui_state`（不落盘，
    /// 界面里的兼容被控端也不用它，免得和服务用同一个码开两个端点互相挤掉）
    pub service_temp_code: Option<TempCodeState>,
    pub logs_dir: PathBuf,
    pub banner_message: Option<String>,
    pub open_diagnostics_flag: bool,
    pub newly_paired_device: Option<String>,
    /// 局域网自动发现的结果。
    pub lan_found: Vec<stream_proto::discovery::FoundHost>,
    lan_scanned_at: Option<Instant>,
    /// 正在查找局域网主机。
    pub lan_scanning: bool,
    /// 至少查找完成过一次（区分“还没找”和“找了没有”）。
    pub lan_scanned: bool,
    /// 正在进行或刚做完的网络测试（报表关掉后为 None）
    pub link_test: Option<LinkTestState>,
}

impl BackendSnapshot {
    pub fn lan_hint(&self, id: &str) -> Option<stream_proto::discovery::LanHint> {
        stream_proto::discovery::LanHint::find(&self.lan_found, id, self.lan_scanned_at?)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn mac_input(&self) -> MacInputState {
        MacInputState::new(self.ui_state.settings.mac_allow_input, self.mac_input_access)
    }

    /// 网络测试需独占带宽，安装更新也会断开所有主控和被控会话。
    pub(crate) fn has_session(&self) -> bool {
        !self.active_sessions.is_empty()
            || !self.host_status.sessions().is_empty()
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn merge_host_status(&mut self) {
        self.host_status = self.agent_host_status.with_legacy(&self.legacy_host_status);
    }

    /// 本机页上显示的临时连接码：装了系统服务时是服务的码，否则是界面自己的。
    pub fn shown_temp_code(&self) -> Option<&TempCodeState> {
        if self.service_mode { self.service_temp_code.as_ref() } else { self.ui_state.temp_code.as_ref() }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod files;
mod persistence;
mod sessions;

#[cfg(target_os = "macos")]
use media_mac::MacSessionHandle as SessionHandle;
#[cfg(target_os = "windows")]
use media_win::WinSessionHandle as SessionHandle;
#[cfg(any(target_os = "windows", target_os = "macos"))]
use stream_client::window::{ConnectStep, SessionStage, SessionWindowEvent};

pub struct Backend {
    #[cfg(target_os = "macos")]
    mac_share_audio: Arc<std::sync::atomic::AtomicBool>,
    writer: persistence::StateWriter,
    /// 本地取消配对要先持久化待撤销项再删设备。同步线程不得把中间状态误判成重新配对。
    device_sync: Mutex<()>,
    pub(crate) changed: Arc<Notify>,
    presence: Mutex<peerlink::presence::Presence>,
    pair_generation: std::sync::atomic::AtomicU64,
    join_generation: std::sync::atomic::AtomicU64,
    pair_join_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    rt: Arc<tokio::runtime::Runtime>,
    store: Store,
    snap: Arc<Mutex<BackendSnapshot>>,
    /// 界面进程里的被控循环（没装服务时的被控端，或装了服务后的兼容被控端）
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    host: Arc<HostSlot>,
    /// 装了系统服务时到代理进程的连接
    #[cfg(target_os = "windows")]
    agent: Mutex<Option<crate::agent::AgentLink>>,
    /// 临时连接码换了（手动换、或设置改了），通知主机重新用新码上线。
    temp_code_changed: Arc<Notify>,
    pair_listen_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// 正在进行的网络测试：(编号, 取消信号)。编号用来丢掉已经被关掉的旧测试的进度
    link_test_task: Mutex<Option<(u64, tokio_util::sync::CancellationToken)>>,
    link_test_gen: std::sync::atomic::AtomicU64,
    /// 等着主窗口弹出来问用户的询问（见 [`Backend::ask_user`]）
    prompts: Mutex<Vec<crate::prompt::PromptRequest>>,
    /// 系统服务转来、正在弹窗问的临时连接请求：(询问编号, 等回答的任务)。服务那边不问了就停掉任务，弹窗跟着关
    #[cfg(target_os = "windows")]
    agent_ask: Mutex<Option<(u64, tokio::task::AbortHandle)>>,
    /// 本进程唯一的信令端点（见 [`signal_endpoint`]）。
    signal: SignalSlot,
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    files: files::FileSessions,
    /// 已经打通的线路，看画面和传文件谁先连上都能给另一个用
    paths: Arc<peerlink::path::Paths>,
    /// 递增版本号，UI 定时轮询时仅在变化时重绘。
    version: Arc<std::sync::atomic::AtomicU64>,
}

pub(crate) type SignalSlot = Arc<tokio::sync::Mutex<Option<peerlink::tunnel::Endpoint>>>;

/// 取本进程唯一的信令端点，第一次用时创建，之后主机、连接、在线探测、网络诊断、配对都用它。
///
/// 同一个设备密钥同时开两个端点时，信令服务器只认其中一个，另一个收不到对方的回应，
/// 连接就报“信令超时”。所以这里的端点只开不关，也不能在别处另开。
pub(crate) async fn signal_endpoint(signal: &SignalSlot, store: &Store) -> Result<peerlink::tunnel::Endpoint> {
    let mut slot = signal.lock().await;
    if let Some(ep) = slot.as_ref()
        && !ep.is_closed()
    {
        return Ok(ep.clone());
    }
    let ep = peerlink::tunnel::bind_shared(store).await?;
    *slot = Some(ep.clone());
    Ok(ep)
}

/// 只能控制别人的设备（手机）为什么连不上。
pub(crate) fn controller_only_note(device: &Device) -> String {
    let system = device.platform.map_or("该", peerlink::Platform::label);
    format!("“{}”是 {system} 设备，只能用来控制别的电脑，不能被连接", device.name)
}

/// 几台设备同时控制本机时，它们的控制链合成一条：接收方只看自己在不在里面。最长的那条完整放在最后，
/// 紧挨着本机；其余的去掉重复设备，放得下多少放多少。总长不超过协议上限，否则对方会拒绝整个连接；
/// 最长的那条自己就到上限时，去掉离本机最远的。
fn extend_control_chain(host: &HostStatus, local: stream_proto::ChainHop) -> Vec<stream_proto::ChainHop> {
    let mut chains: Vec<_> = host.sessions().iter().filter(|c| !c.is_probe).map(|c| &c.chain).collect();
    chains.sort_by_key(|c| std::cmp::Reverse(c.len()));
    let room = stream_proto::chain::MAX_CHAIN_HOPS - 1; // 留一个给本机
    let longest = chains.first().map_or(&[][..], |c| c.as_slice());
    let mut chain = longest[longest.len().saturating_sub(room)..].to_vec();
    for hop in chains.iter().skip(1).flat_map(|c| c.iter()) {
        let known = chain.iter().any(|h| h.ids.iter().any(|id| hop.ids.contains(id)));
        if !known && chain.len() < room {
            chain.insert(0, hop.clone());
        }
    }
    chain.push(local);
    chain
}

impl Backend {
    pub fn new() -> Result<Arc<Self>> {
        #[cfg(target_os = "windows")]
        let service_mode = crate::service::check_installed()?;
        #[cfg(not(target_os = "windows"))]
        let service_mode = false;
        Self::with(Store::open()?, service_mode)
    }

    /// `service_mode` 为真时连接本机的系统服务，并把界面里的被控设置同步过去。测试必须传假：
    /// 服务只有一个，数据目录换成临时的也照样会改到真正的服务。
    fn with(store: Store, service_mode: bool) -> Result<Arc<Self>> {
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("启动后台异步运行时失败")?,
        );
        let local_device_id = store.secret_key()?.public().to_string();
        let local_name = peerlink::host_name();
        let devices = store.devices().unwrap_or_default();
        let mut ui_state = UiState::load(store.dir())?;
        let logs_dir = store.dir().join("logs");

        // 应用持久化的系统设置
        platform::set_prevent_sleep(ui_state.settings.prevent_sleep);

        #[cfg(target_os = "windows")]
        let (is_elevated, monitors, encoder_label) = {
            media_win::init_dpi_awareness();
            let elev = media_win::input::is_elevated();
            let mons = media_win::enumerate_monitors();
            // 尽早尝试加载插件以便准确展示显卡编码器信息
            let enc = match init_win_host_plugins() {
                Ok(()) => match media_win::EncoderVendor::detect() {
                    Some(media_win::EncoderVendor::Amf) => "AMD AMF 硬件编码".to_string(),
                    Some(media_win::EncoderVendor::Nvidia) => "NVIDIA NVENC 硬件编码".to_string(),
                    Some(media_win::EncoderVendor::Qsv) => "Intel Quick Sync 硬件编码".to_string(),
                    Some(media_win::EncoderVendor::MediaFoundation) => "Media Foundation 硬件编码".to_string(),
                    None => "未检测到可用硬件编码器（需要能硬件编码的显卡，核显也可以）".to_string(),
                },
                Err(err) => {
                    let _ = media_win::init_gstreamer_client();
                    format!("主机编码不可用：{err}")
                }
            };
            (elev, mons, enc)
        };
        #[cfg(target_os = "macos")]
        let (is_elevated, monitors, encoder_label) = (
            false,
            media_mac::host::enumerate_monitors(),
            if media_mac::host::hardware_codecs().contains(&stream_proto::Codec::H264) {
                "VideoToolbox".to_string()
            } else {
                "硬件编码不可用".to_string()
            },
        );
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let (is_elevated, monitors, encoder_label) = (
            false,
            Vec::new(),
            "当前平台仅作为控制端运行".to_string(),
        );

        // 旧版本把服务的临时连接码也存进了界面的状态文件；装了服务时界面不用自己的码，清掉
        if service_mode && ui_state.temp_code.take().is_some()
            && let Err(err) = ui_state.save(store.dir())
        {
            diag::warn!("gui: saving UI state failed: {err:#}");
        }
        // 装了服务时本机给别人连的是被控身份
        let local_device_id = if service_mode {
            crate::machine_host_id().map(|id| id.to_string()).unwrap_or(local_device_id)
        } else {
            local_device_id
        };

        let snap = BackendSnapshot {
            service_mode,
            #[cfg(target_os = "macos")]
            mac_input_access: ui_state.settings.mac_allow_input && media_mac::host::input_access(),
            agent_host_status: HostStatus::Starting,
            legacy_host_status: HostStatus::Off,
            local_name,
            local_device_id,
            is_elevated,
            encoder_label,
            monitors,
            host_status: if cfg!(any(target_os = "windows", target_os = "macos")) {
                HostStatus::Off
            } else {
                HostStatus::Unavailable("此平台仅支持发起连接。".into())
            },
            devices,
            online_map: HashMap::new(),
            doctor: DoctorStatus::Idle,
            pair_listen: PairListenStatus::Idle,
            pair_join: PairJoinStatus::Idle,
            active_sessions: Default::default(),
            ui_state,
            service_temp_code: None,
            logs_dir,
            banner_message: None,
            open_diagnostics_flag: false,
            network_sim: Default::default(),
            newly_paired_device: None,
            lan_found: Vec::new(),
            lan_scanned_at: None,
            lan_scanning: false,
            lan_scanned: false,
            link_test: None,
        };

        let temp_code_changed = Arc::new(Notify::new());
        let backend = Arc::new(Self {
            #[cfg(target_os = "macos")]
            mac_share_audio: Arc::new(std::sync::atomic::AtomicBool::new(snap.ui_state.settings.mac_share_audio)),
            writer: persistence::StateWriter::new(store.dir())?,
            device_sync: Mutex::new(()),
            changed: Arc::new(Notify::new()),
            presence: Mutex::default(),
            pair_generation: 0.into(),
            join_generation: 0.into(),
            pair_join_task: Mutex::new(None),
            rt,
            store,
            snap: Arc::new(Mutex::new(snap)),
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            host: HostSlot::new(),
            #[cfg(target_os = "windows")]
            agent: Mutex::new(None),
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            files: Default::default(),
            temp_code_changed,
            pair_listen_task: Arc::new(Mutex::new(None)),
            link_test_task: Mutex::new(None),
            link_test_gen: std::sync::atomic::AtomicU64::new(0),
            prompts: Mutex::new(Vec::new()),
            #[cfg(target_os = "windows")]
            agent_ask: Mutex::new(None),
            signal: Arc::new(tokio::sync::Mutex::new(None)),
            paths: Default::default(),
            version: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        });

        #[cfg(target_os = "windows")]
        if service_mode {
            backend.connect_agent();
        }
        // 启动时若开启了“允许被控”，自动拉起主机监听（装了系统服务时由服务负责，
        // 只有还没重新配对的设备要用旧身份连时才在界面里另起一个，见 needs_legacy_host）
        if backend.snapshot().ui_state.settings.allow_host {
            backend.start_host();
        }
        Ok(backend)
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
        self.changed.notify_one();
    }

    pub fn snapshot(&self) -> BackendSnapshot {
        self.snap.lock().clone()
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn mac_tray_state(&self) -> (HostStatus, MacInputState, bool) {
        let s = self.snap.lock();
        (s.host_status.clone(), s.mac_input(), s.ui_state.settings.mac_share_audio)
    }

    pub fn take_open_diagnostics_flag(&self) -> bool {
        let mut s = self.snap.lock();
        std::mem::take(&mut s.open_diagnostics_flag)
    }

    pub fn take_newly_paired_device(&self) -> Option<String> {
        let mut s = self.snap.lock();
        s.newly_paired_device.take()
    }

    pub fn clear_banner(&self) {
        self.snap.lock().banner_message = None;
        self.bump();
    }

    pub fn set_banner(&self, msg: impl Into<String>) {
        self.snap.lock().banner_message = Some(msg.into());
        self.bump();
    }

    /// 弹窗问本机用户（主窗口所在的屏幕上，和主界面同风格的置顶小窗）。用户选了返回 true / false；
    /// 弹窗没能打开也按 false 处理。丢掉返回的 future（不等了）时弹窗自己关掉。
    pub fn ask_user(&self, kind: crate::prompt::PromptKind) -> impl std::future::Future<Output = bool> + use<> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.prompts.lock().push(crate::prompt::PromptRequest { kind, reply });
        self.bump();
        async move { rx.await.unwrap_or(false) }
    }

    /// 主窗口取走排队的询问去弹窗。
    pub fn take_prompts(&self) -> Vec<crate::prompt::PromptRequest> {
        std::mem::take(&mut *self.prompts.lock())
    }

    /// 显示一条只是告知一下的提示（比如“现在不能这么做”），[`FLASH_BANNER_SECS`] 秒后自动消失。
    /// 到时候提示已经换成别的了就不动它。
    pub fn flash_banner(self: &Arc<Self>, msg: impl Into<String>) {
        let msg = msg.into();
        self.set_banner(msg.clone());
        let this = self.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(FLASH_BANNER_SECS)).await;
            let cleared = {
                let mut s = this.snap.lock();
                let same = s.banner_message.as_deref() == Some(msg.as_str());
                if same {
                    s.banner_message = None;
                }
                same
            };
            if cleared {
                this.bump();
            }
        });
    }

    pub fn mutate_ui_state(&self, f: impl FnOnce(&mut UiState)) {
        let mut s = self.snap.lock();
        f(&mut s.ui_state);
        self.writer.save(&s.ui_state);
        drop(s);
        self.bump();
    }

    pub fn flush_settings(&self) -> Result<()> {
        self.writer.flush()
    }

    /// 只从用户点开关的路径申请系统权限。启动时和收到远端请求时都不能弹授权窗口。
    pub fn set_host_enabled(self: &Arc<Self>, enabled: bool) {
        #[cfg(target_os = "macos")]
        if enabled && !media_mac::host::request_screen_access() {
            self.snap.lock().host_status = HostStatus::Error("尚未允许录制屏幕，授权后请重新开启".into());
            self.set_banner(media_mac::host::SCREEN_ACCESS_HELP.to_owned());
            return;
        }
        self.update_settings(|s| s.allow_host = enabled);
    }

    #[cfg(target_os = "macos")]
    pub fn set_mac_input(self: &Arc<Self>, enabled: bool) {
        if self.snap.lock().ui_state.settings.mac_allow_input == enabled {
            return;
        }
        // 系统授权经常在请求返回后才完成。记住本机用户的选择，授权前仍只允许观看。
        if enabled {
            let access = media_mac::host::request_input_access();
            self.snap.lock().mac_input_access = access;
        }
        self.update_settings(|s| s.mac_allow_input = enabled);
        if enabled && self.snap.lock().mac_input() == MacInputState::NeedsPermission {
            self.flash_banner("请在系统设置的“辅助功能”中允许 GG远程。授权后从控制端重新连接。");
        }
    }

    /// 即使主窗口已隐藏也要发现授权变化。只做预检，不主动弹系统授权窗口。
    #[cfg(target_os = "macos")]
    pub fn refresh_mac_input(self: &Arc<Self>) {
        if !self.snap.lock().ui_state.settings.mac_allow_input {
            return;
        }
        let access = media_mac::host::input_access();
        let restart = {
            let mut s = self.snap.lock();
            if s.mac_input_access == access || !s.ui_state.settings.mac_allow_input {
                return;
            }
            s.mac_input_access = access;
            s.ui_state.settings.allow_host
        };
        diag::log!("mac: keyboard/mouse accessibility changed, authorized={access}");
        // 不升级已经按“仅观看”确认的会话，包括正在等待确认的请求。
        if restart {
            self.stop_host();
            self.start_host();
        }
        self.bump();
    }

    pub fn update_settings(self: &Arc<Self>, f: impl FnOnce(&mut AppSettings)) {
        let (old, new) = {
            let mut s = self.snap.lock();
            let old = s.ui_state.settings.clone();
            f(&mut s.ui_state.settings);
            #[cfg(target_os = "macos")]
            self.mac_share_audio.store(s.ui_state.settings.mac_share_audio, Ordering::Release);
            self.writer.save(&s.ui_state);
            (old, s.ui_state.settings.clone())
        };
        if old.prevent_sleep != new.prevent_sleep {
            platform::set_prevent_sleep(new.prevent_sleep);
        }
        if old.auto_start != new.auto_start && let Err(err) = platform::set_auto_start(new.auto_start) {
            self.mutate_ui_state(|s| s.settings.auto_start = old.auto_start);
            self.set_banner(format!("更新开机自启失败：{err:#}"));
        }
        if old.temp_code_rotation != new.temp_code_rotation {
            self.temp_code_changed.notify_one();
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if old.shortcut_prefix != new.shortcut_prefix {
            let sessions = self.snap.lock().active_sessions.clone();
            sessions.set_shortcut_prefix(new.shortcut_prefix);
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if old.host_config() != new.host_config() {
            let restart = old.host_monitor != new.host_monitor || old.host_config().port != new.host_config().port;
            #[cfg(target_os = "windows")]
            if self.send_agent_config() {
                if restart && self.host.is_running() { self.stop_host(); }
                self.sync_legacy_host();
                self.bump();
                return;
            }
            #[cfg(target_os = "macos")]
            let restart = restart || (old.mac_allow_input != new.mac_allow_input && self.snap.lock().mac_input_access);
            if !new.allow_host {
                if old.allow_host { self.stop_host(); }
            } else if !old.allow_host || restart {
                if old.allow_host { self.stop_host(); }
                self.start_host();
            }
        }
        self.bump();
    }

    pub fn set_device_preset(&self, device_id: &str, preset: ConnectionPreset) {
        self.mutate_ui_state(|u| u.set_device_preset(device_id, preset));
    }

    /// 会话里改的设置记进这台设备的预设（设备还没有自己的预设时，从默认预设复制一份再改）。
    fn remember_for_device(&self, device_id: &str, f: impl FnOnce(&mut ConnectionPreset)) {
        self.mutate_ui_state(|u| {
            let mut preset = u.preset_for_device(device_id);
            let before = preset.clone();
            f(&mut preset);
            if preset != before {
                u.set_device_preset(device_id, preset);
            }
        });
    }

    pub fn refresh_devices(self: &Arc<Self>) {
        let sync = self.device_sync.lock();
        // 读失败时保留界面上原来的列表，也不同步给服务（空列表不能当成“没有设备”）
        let devices = match self.store.devices() {
            Ok(devices) => devices,
            Err(err) => {
                diag::warn!("gui: reading paired devices failed: {err:#}");
                return;
            }
        };
        // 重新配对过的设备不再算“取消配对过的”
        let stale = {
            let s = self.snap.lock();
            s.ui_state.unpaired_ids.iter().any(|id| devices.iter().any(|d| d.id.to_string() == *id
                || d.controller_id.is_some_and(|c| c.to_string() == *id)))
        };
        if stale {
            self.mutate_ui_state(|u| u.forget_unpaired(&devices));
        }
        // 装了系统服务时，允许谁连进来以服务那边的列表为准：把这边的设备合并过去（不整份覆盖，
        // 取消配对单独发 RemoveDevices）
        #[cfg(target_os = "windows")]
        if !devices.is_empty()
            && let Some(link) = self.agent.lock().as_ref()
        {
            for batch in devices.chunks(128) {
                link.send(crate::agent::ToAgent::UpsertDevices { devices: batch.to_vec() });
            }
        }
        {
            let mut snap = self.snap.lock();
            let mut presence = self.presence.lock();
            presence.retain_devices(&devices);
            snap.devices = devices;
            snap.online_map = presence.statuses(Instant::now());
        }
        drop(sync);
        #[cfg(target_os = "windows")]
        self.sync_legacy_host();
        self.bump();
    }

    pub fn rename_device(self: &Arc<Self>, id: peerlink::Device, new_name: &str) -> Result<String> {
        let saved = self.store.rename_device(id.id, new_name)?;
        self.refresh_devices();
        Ok(saved)
    }

    pub fn unpair_device(self: &Arc<Self>, id_str: &str) -> Result<Device> {
        let sync = self.device_sync.lock();
        // A display name may itself look like another device's full ID.
        let device = self.store.paired_host(id_str.parse().context("被控设备 ID 无效")?)?;
        // 撤销以用户取消配对的这一刻为准：服务晚些才收到时，期间别的账户重新配对的记录不受影响。
        let at = peerlink::store::timestamp_ns().max(device.paired_at_ns);
        let ids: Vec<peerlink::EndpointId> = std::iter::once(device.id).chain(device.controller_id).collect();
        // Persist the pending revocation before its only source disappears.
        self.mutate_ui_state(|u| u.remember_unpaired(&device, at));
        self.flush_settings()?;
        // 本地也记下撤销时间，以后在这里重新配对时，配对时间一定晚于它（墙钟回调过也一样）。
        let entries: Vec<_> = ids.iter().map(|&id| (id, Some(at))).collect();
        self.store.remove_devices_at(&entries)?;
        let removed = device;
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        self.paths.forget(removed.id);
        self.forget_files(&removed.id.to_string());
        // 取消配对后立刻终止对应活跃会话的剪贴板同步
        if let Some(active) = self.snap.lock().active_sessions.for_device(&removed.id.to_string()) {
            active.revoke_clipboard();
        }
        // 记下来：服务这次没连上的话，下次连上时补发删除
        self.mutate_ui_state(|u| {
            u.device_meta.remove(&removed.id.to_string());
            u.files.remote_favorites.remove(&removed.id.to_string());
        });
        #[cfg(target_os = "windows")]
        if let Some(link) = self.agent.lock().as_ref() {
            let revoked_at = vec![Some(at); ids.len()];
            link.send(crate::agent::ToAgent::RemoveDevices { ids, revoked_at });
        }
        drop(sync);
        self.refresh_devices();
        Ok(removed)
    }

    pub fn refresh_monitors(&self) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            #[cfg(target_os = "windows")]
            let mons = media_win::enumerate_monitors();
            #[cfg(target_os = "macos")]
            let mons = media_mac::host::enumerate_monitors();
            self.snap.lock().monitors = mons;
            self.bump();
        }
    }

    pub fn probe_online_all(self: &Arc<Self>) {
        self.probe_due(None, true);
    }

    /// The main window drives this only while visible. Never hold a lock
    /// across network I/O or create a second identity endpoint for probing.
    pub fn probe_due(self: &Arc<Self>, selected: Option<&str>, force: bool) {
        use peerlink::{presence::Activity, tunnel::{PeerInfo, ProbeResult, probe_device}};
        let (tickets, changed, scan) = {
            let mut snap = self.snap.lock();
            let mut presence = self.presence.lock();
            let now = Instant::now();
            let tickets = presence.schedule(&snap.devices, |id| {
                if let Some(test) = &snap.link_test
                    && test.device_id == id && test.outcome == LinkTestOutcome::Running
                {
                    return Some(if test.route.is_some() { Activity::Testing } else { Activity::Connecting });
                }
                snap.active_sessions.for_device(id)?.activity()
            }, selected, force, now);
            let states = presence.statuses(now);
            let mut changed = snap.online_map != states;
            if changed { snap.online_map = states; }
            let stale = snap.lan_scanned_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(30));
            if stale && !snap.lan_found.is_empty() {
                snap.lan_found.clear();
                changed = true;
            }
            // No periodic broadcast for the whole list. Look locally when
            // the selected machine has no confirmed signaling route.
            let scan = stale && !snap.lan_scanning && selected.is_some_and(|id| {
                matches!(snap.online_map.get(id), Some(DeviceOnline::Unreachable | DeviceOnline::Retrying
                    | DeviceOnline::LocalUnavailable | DeviceOnline::Unsupported))
            });
            (tickets, changed, scan)
        };
        if scan { self.scan_lan(); }
        if changed { self.bump(); }
        if tickets.is_empty() { return; }
        let this = self.clone();
        self.rt.spawn(async move {
            let ep = tokio::time::timeout(Duration::from_secs(8), signal_endpoint(&this.signal, &this.store))
                .await.ok().and_then(Result::ok);
            for ticket in tickets {
                let this = this.clone();
                let ep = ep.clone();
                tokio::spawn(async move {
                    let (result, info) = match ep {
                        Some(ep) => probe_device(&ep, ticket.id).await,
                        None => (ProbeResult::LocalUnavailable, PeerInfo::default()),
                    };
                    this.learn_platform(ticket.id, info.platform);
                    this.learn_files(ticket.id, info.files);
                    // The next visible tick merges the result with the live
                    // window state. A hidden window need not wake or redraw.
                    this.presence.lock().finish(ticket, result, Instant::now());
                });
            }
        });
    }

    /// 记下已配对设备报告的系统。
    fn learn_platform(self: &Arc<Self>, id: peerlink::EndpointId, platform: Option<peerlink::Platform>) {
        let Some(platform) = platform else { return };
        // 大多数时候没有变化，先看快照，不读文件
        if !self.snap.lock().devices.iter().any(|d| d.is(id) && d.platform != Some(platform)) {
            return;
        }
        match self.store.set_platform(id, platform) {
            Ok(true) => self.refresh_devices(),
            Ok(false) => {}
            Err(err) => diag::warn!("gui: saving peer platform failed: {err:#}"),
        }
    }

    /// 记下已配对设备支不支持传文件，决定显不显示“文件传输”。
    fn learn_files(self: &Arc<Self>, id: peerlink::EndpointId, files: Option<bool>) {
        let Some(files) = files else { return };
        if !self.snap.lock().devices.iter().any(|d| d.is(id) && d.files != files) {
            return;
        }
        match self.store.set_files(id, files) {
            Ok(true) => self.refresh_devices(),
            Ok(false) => {}
            Err(err) => diag::warn!("gui: saving file transfer support failed: {err:#}"),
        }
    }

    /// 正在控制本机的已配对设备报告了系统。状态回调可能拿着被控端的锁，换个任务做。
    fn learn_controller_platform(self: &Arc<Self>, status: &HostStatus) {
        for c in status.sessions() {
            if let (Some(id), platform @ Some(_)) = (&c.peer_id, c.peer_platform)
                && let Ok(id) = id.parse()
            {
                let this = self.clone();
                self.rt.spawn(async move { this.learn_platform(id, platform) });
            }
        }
    }

    pub fn scan_lan(self: &Arc<Self>) {
        {
            let mut s = self.snap.lock();
            if s.lan_scanning {
                return;
            }
            s.lan_scanning = true;
        }
        self.bump();
        let this = self.clone();
        self.rt.spawn(async move {
            let ids = this.self_hop().ids;
            let found = stream_proto::discovery::discover_others(Duration::from_millis(1500), &ids).await;
            let mut s = this.snap.lock();
            match found {
                Ok(mut found) => {
                    // 服务可能在扫描期间刚刚报来它的被控身份。
                    found.retain(|h| h.device_id != s.local_device_id);
                    s.lan_found = found;
                }
                Err(err) => {
                    s.lan_found.clear();
                    diag::warn!("gui: LAN scan failed: {err:#}");
                }
            }
            s.lan_scanning = false;
            s.lan_scanned = true;
            s.lan_scanned_at = Some(Instant::now());
            drop(s);
            this.bump();
        });
    }

    // ─── 网络诊断 ───────────────────────────────────────────────────────────

    pub fn run_doctor(self: &Arc<Self>) {
        {
            let mut s = self.snap.lock();
            if matches!(s.doctor, DoctorStatus::Running) {
                return;
            }
            s.doctor = DoctorStatus::Running;
        }
        self.bump();
        let this = self.clone();
        self.rt.spawn(async move {
            let res = match signal_endpoint(&this.signal, &this.store).await {
                Ok(ep) => Ok(peerlink::doctor::run_with(&ep).await),
                Err(err) => Err(err),
            };
            let mut s = this.snap.lock();
            s.doctor = match res {
                Ok(report) => DoctorStatus::Done(report),
                Err(err) => DoctorStatus::Error(format!("{err:#}")),
            };
            drop(s);
            this.bump();
        });
    }

    // ─── 回环检测 ───────────────────────────────────────────────────────────

    /// 本机在控制链上的一跳：名字和本机所有身份（主控身份；装了系统服务时还有被控身份）。
    fn self_hop(&self) -> stream_proto::ChainHop {
        let (name, local_id) = {
            let s = self.snap.lock();
            (s.local_name.clone(), s.local_device_id.clone())
        };
        let mut ids = vec![local_id];
        if let Ok(key) = self.store.secret_key() {
            ids.push(key.public().to_string());
        }
        if let Some(id) = crate::machine_host_id() {
            ids.push(id.to_string());
        }
        ids.sort();
        ids.dedup();
        stream_proto::ChainHop { name: stream_proto::chain::display_name(&name), ids }
    }

    /// 系统不支持把 GGYC 自己播放的声音排除在采集之外（Windows 10 2004 之前）、而本机又正被别人控制时，
    /// 本机这次连出去的会话不播放声音：不然播出来的声音会被本机的被控端采进去传回去，形成回声。
    #[cfg(target_os = "windows")]
    fn mute_to_avoid_echo(self: &Arc<Self>) -> bool {
        static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *SUPPORTED.get_or_init(media_win::audio::process_loopback_supported) {
            return false;
        }
        // 控制端不能被控制（手机）时声音绕不回来，照常播放
        let controlled = self.snap.lock().host_status.sessions().iter()
            .any(|c| !c.peer_platform.is_some_and(peerlink::Platform::controller_only));
        if controlled {
            diag::warn!("gui: process loopback unsupported and this PC is being controlled, session audio muted");
            self.flash_banner("本机正被远程控制，这台电脑的系统版本没法排除回声，这次连接先不播放声音");
        }
        controlled
    }

    /// 测试用：设置之后打开的会话要模拟的网络。
    pub fn set_network_sim(&self, sim: stream_proto::netsim::NetworkSim) {
        self.snap.lock().network_sim = sim;
        self.bump();
    }

    /// 往外连时带给对方的控制链：正在控制本机的那一串设备（界面里的被控端或系统服务报来的），再加上本机。
    fn outgoing_chain(&self) -> Vec<stream_proto::ChainHop> {
        let local = self.self_hop();
        let s = self.snap.lock();
        extend_control_chain(&s.host_status, local)
    }

    // ─── 网络测试 ───────────────────────────────────────────────────────────

    /// 对一台已配对设备做一次完整的网络测试：和正式连接一样经信令打洞建立直连通道，
    /// 再测延迟、下行、上行。结果只放在快照里给界面展示，不保存。
    pub fn start_link_test(self: &Arc<Self>, device: Device) {
        if device.controller_only() {
            self.flash_banner(controller_only_note(&device));
            return;
        }
        let cancel = tokio_util::sync::CancellationToken::new();
        let generation;
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let lease;
        {
            let mut s = self.snap.lock();
            if s.has_session() {
                drop(s);
                self.flash_banner("正在远程连接中，网络测试会和画面抢带宽，请先关闭会话窗口");
                return;
            }
            if s.link_test.as_ref().is_some_and(|t| t.outcome == LinkTestOutcome::Running) {
                return;
            }
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            {
                let Ok(guard) = crate::host::SessionLease::test(&crate::host::SessionLease::default_name(&self.store)) else {
                    drop(s);
                    self.flash_banner("本机正忙，请在远程会话或测速结束后再试");
                    return;
                };
                lease = guard;
            }
            generation = self.link_test_gen.fetch_add(1, Ordering::Relaxed) + 1;
            if let Some((_, old)) = self.link_test_task.lock().replace((generation, cancel.clone())) {
                old.cancel();
            }
            s.link_test = Some(LinkTestState {
                generation,
                device_id: device.id.to_string(),
                device_name: device.name.clone(),
                outcome: LinkTestOutcome::Running,
                phase: None,
                stage: format!("正在通过信令联系 {}…", device.name),
                route: None,
                results: Default::default(),
            });
        }
        self.bump();

        let this = self.clone();
        self.rt.spawn(async move {
            let outcome = this.run_link_test(generation, &device, &cancel).await;
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            drop(lease);
            diag::log!("gui: network test with {} ended: {outcome:?}", device.name);
            this.update_link_test(generation, |t| {
                t.outcome = outcome;
                t.stage.clear();
            });
            let mut task = this.link_test_task.lock();
            if task.as_ref().is_some_and(|(g, _)| *g == generation) {
                *task = None;
            }
        });
    }

    /// 取消正在进行的网络测试；已经测完的项目留着展示。
    pub fn cancel_link_test(&self) {
        if let Some((_, cancel)) = self.link_test_task.lock().as_ref() {
            cancel.cancel();
        }
    }

    /// 关掉报表：还在测就先取消，结果直接丢掉。
    pub fn close_link_test(&self) {
        let mut s = self.snap.lock();
        if let Some((_, cancel)) = self.link_test_task.lock().take() {
            cancel.cancel();
        }
        s.link_test = None;
        drop(s);
        self.bump();
    }

    /// 只更新编号对得上的那次测试（报表关掉或重新开始后，旧测试的进度不再写进来）。
    fn update_link_test(&self, generation: u64, f: impl FnOnce(&mut LinkTestState)) {
        let mut s = self.snap.lock();
        let Some(test) = s.link_test.as_mut() else { return };
        if !test.update_if_current(generation, f) { return; }
        drop(s);
        self.bump();
    }

    async fn run_link_test(
        self: &Arc<Self>,
        generation: u64,
        device: &Device,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> LinkTestOutcome {
        // 测试本身不传画面，不会形成画面嵌套；只拦本机连本机（控制链里只放本机，不带上游）
        let chain = vec![self.self_hop()];
        let mut allow_loop = false;
        loop {
            match self.run_link_test_once(generation, device, cancel, &chain, allow_loop).await {
                Err(found) if !allow_loop => {
                    self.update_link_test(generation, |t| {
                        t.stage = format!("{found}，等你确认是否继续…");
                    });
                    let asked = found.clone();
                    let go = tokio::select! {
                        _ = cancel.cancelled() => return LinkTestOutcome::Cancelled,
                        go = self.ask_user(crate::prompt::PromptKind::Loop { found: asked, what: "网络测试" }) => go,
                    };
                    if !go {
                        return LinkTestOutcome::Failed(format!("{found}，已取消测试"));
                    }
                    diag::log!("gui: user confirmed loop for network test: {}", found.path.join(" -> "));
                    allow_loop = true;
                    self.update_link_test(generation, |t| {
                        t.route = None;
                        t.phase = None;
                        t.results = Default::default();
                        t.stage = format!("已确认，重新联系 {}…", device.name);
                    });
                }
                Err(found) => return LinkTestOutcome::Failed(found.to_string()),
                Ok(outcome) => return outcome,
            }
        }
    }

    /// 建一次直连并测一次。对方报回环（还没确认过）时返回 `Err`，由调用方问用户。
    async fn run_link_test_once(
        self: &Arc<Self>,
        generation: u64,
        device: &Device,
        cancel: &tokio_util::sync::CancellationToken,
        chain: &[stream_proto::ChainHop],
        allow_loop: bool,
    ) -> std::result::Result<LinkTestOutcome, stream_proto::LoopDetected> {
        use stream_proto::probe::ProbePhase;

        // 1. 建立直连通道：和正式连接同一条路（局域网直连 → 信令找人 → 多轮打洞），同样的 QUIC 传输参数
        let rounds = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let sink: Sink = {
            let this = self.clone();
            let rounds = rounds.clone();
            Arc::new(move |ev| {
                let stage = match ev {
                    Event::Exchanging => "已联系到对方，正在探测公网地址并交换候选列表…".to_string(),
                    Event::PunchRound { round, max } => {
                        rounds.store(round, Ordering::Relaxed);
                        format!("正在执行第 {round} 轮 UDP 打洞（最多 {max} 轮）…")
                    }
                    Event::Retrying { error } => error,
                    Event::Connected { addr, .. } => format!("已建立直连通道：{addr}"),
                    _ => return,
                };
                this.update_link_test(generation, |t| t.stage = stage);
            })
        };
        let id_str = device.id.to_string();
        let hint = self.snap.lock().lan_hint(&id_str);
        let name = peerlink::host_name();
        let connect = peerlink::tunnel::connect_prefer_lan_report(
            &self.store, device.id, &name,
            stream_proto::discovery::connect_candidate(&id_str, hint),
            signal_endpoint(&self.signal, &self.store), stream_transport_config(), &sink,
        );
        let (tunnel, punch) = tokio::select! {
            _ = cancel.cancelled() => return Ok(LinkTestOutcome::Cancelled),
            res = connect => match res {
                Ok(connected) => connected,
                Err(err) => return Ok(LinkTestOutcome::Failed(format!("{err:#}"))),
            },
        };
        let peer_addr = tunnel.peer_addr();
        let route = LinkTestRoute {
            route: stream_client::RouteKind::from_ip(peer_addr.ip()),
            peer_addr,
            punch_rounds: if punch.is_some() { rounds.load(Ordering::Relaxed).max(1) } else { 0 },
            punch,
        };
        self.update_link_test(generation, |t| {
            t.route = Some(route);
            t.phase = Some(ProbePhase::Latency);
            t.stage = "直连已建立，开始测试…".into();
        });

        // 2. 在这条通道上测；每一步的结果随时写进快照，取消或断开时已测完的项目照常展示
        let progress = {
            let this = self.clone();
            move |p: stream_proto::probe::ProbeProgress| {
                this.update_link_test(generation, |t| {
                    t.phase = Some(p.phase);
                    t.stage = p.detail;
                    t.results = p.results;
                });
            }
        };
        let outcome = tokio::select! {
            _ = cancel.cancelled() => LinkTestOutcome::Cancelled,
            res = stream_proto::probe::run_client(&tunnel.conn, chain, allow_loop, &progress) => match res {
                Ok(results) => {
                    self.update_link_test(generation, |t| t.results = results);
                    LinkTestOutcome::Completed
                }
                Err(err) if err.downcast_ref::<stream_proto::LoopDetected>().is_some() => {
                    tunnel.close().await;
                    return Err(err.downcast::<stream_proto::LoopDetected>().expect("checked above"));
                }
                Err(err) => {
                    // 对方主动断开（比如它那边停了被控）时，说明比“连接已关闭”更有用
                    let reason = match tunnel.conn.close_reason() {
                        Some(quinn::ConnectionError::ApplicationClosed(close))
                            if close.reason[..] == stream_proto::host_ended_reason("unpaired")[..] =>
                        {
                            "对方已取消与本机的配对".to_string()
                        }
                        Some(quinn::ConnectionError::ApplicationClosed(close))
                            if stream_proto::host_ended_on_purpose(&close.reason) =>
                        {
                            "对方结束了测试（可能关掉了被控，或正在被控制，测速要等没人控制时才能做）".to_string()
                        }
                        _ => format!("{err:#}"),
                    };
                    LinkTestOutcome::Failed(reason)
                }
            },
        };
        tunnel.close().await;
        Ok(outcome)
    }

    // ─── 添加设备（配对） ───────────────────────────────────────────────────

    pub fn start_pair_listen(self: &Arc<Self>) {
        let mut slot = self.pair_listen_task.lock();
        let generation = {
            let mut snap = self.snap.lock();
            if matches!(snap.pair_listen, PairListenStatus::Starting | PairListenStatus::Waiting { .. }) { return; }
            if let Some(task) = slot.take() { task.abort(); }
            snap.pair_listen = PairListenStatus::Starting;
            self.pair_generation.fetch_add(1, Ordering::Relaxed) + 1
        };
        self.bump();
        let this = self.clone();
        let handle = self.rt.spawn(async move {
            let name = peerlink::host_name();
            let this_sink = this.clone();
            // 信令离线的提示可能先于配对码到（旧版 peerlink 就是这个顺序），先记着，等进入“等待”时补上
            let offline_pending = std::sync::atomic::AtomicBool::new(false);
            let sink: Sink = Arc::new(move |ev| {
                let mut state = this_sink.snap.lock();
                if this_sink.pair_generation.load(Ordering::Relaxed) != generation { return; }
                match ev {
                Event::PairCode { code, expires_in_secs } => {
                    let note = offline_pending.swap(false, Ordering::Relaxed).then(|| OFFLINE_NOTE.to_string());
                    state.pair_listen = PairListenStatus::Waiting {
                        code,
                        note,
                        expires_at: Instant::now() + Duration::from_secs(expires_in_secs),
                    };
                    this_sink.bump();
                }
                Event::SignalingOffline => {
                    match &mut state.pair_listen {
                        PairListenStatus::Waiting { note, .. } => *note = Some(OFFLINE_NOTE.into()),
                        _ => offline_pending.store(true, Ordering::Relaxed),
                    }
                    this_sink.bump();
                }
                Event::PairRejected { failures, max } => {
                    if let PairListenStatus::Waiting { note, .. } =
                        &mut state.pair_listen
                    {
                        *note = Some(format!("收到一次口令错误的请求（{failures}/{max}）"));
                    }
                    this_sink.bump();
                }
                Event::PairError { error } => {
                    if let PairListenStatus::Waiting { note, .. } =
                        &mut state.pair_listen
                    {
                        *note = Some(format!("配对请求出错：{error}"));
                    }
                    this_sink.bump();
                }
                _ => {}
                }
            });

            match peerlink::pair::listen(&this.store, crate::machine_host_id(), &name, &sink).await {
                Ok(saved) => {
                    this.refresh_devices();
                    let mut s = this.snap.lock();
                    if this.pair_generation.load(Ordering::Relaxed) != generation { return; }
                    s.pair_listen = PairListenStatus::Succeeded(saved.clone());
                    s.newly_paired_device = Some(saved);
                    drop(s);
                    this.bump();
                    this.probe_online_all();
                }
                Err(err) => {
                    let mut s = this.snap.lock();
                    if this.pair_generation.load(Ordering::Relaxed) != generation { return; }
                    s.pair_listen =
                        PairListenStatus::Error(format!("{err:#}"));
                    this.bump();
                }
            }
        });
        *slot = Some(handle);
    }

    pub fn cancel_pair_listen(self: &Arc<Self>) {
        // 中止任务时临时身份的端点随之释放，配对码立即失效
        let mut slot = self.pair_listen_task.lock();
        self.pair_generation.fetch_add(1, Ordering::Relaxed);
        if let Some(h) = slot.take() {
            h.abort();
        }
        self.snap.lock().pair_listen = PairListenStatus::Idle;
        self.bump();
    }

    pub fn start_pair_join(self: &Arc<Self>, code: String) {
        let trimmed = code.trim().to_string();
        let mut slot = self.pair_join_task.lock();
        let generation = {
            let mut snap = self.snap.lock();
            if matches!(snap.pair_join, PairJoinStatus::Joining) { return; }
            if trimmed.is_empty() {
                snap.pair_join = PairJoinStatus::Error("请输入对方显示的配对码".into());
                self.bump();
                return;
            }
            snap.pair_join = PairJoinStatus::Joining;
            self.join_generation.fetch_add(1, Ordering::Relaxed) + 1
        };
        self.bump();
        let this = self.clone();
        *slot = Some(self.rt.spawn(async move {
            let name = peerlink::host_name();
            let res = match signal_endpoint(&this.signal, &this.store).await {
                Ok(ep) => peerlink::pair::join_with(&ep, &this.store, crate::machine_host_id(), &trimmed, &name).await,
                Err(err) => Err(err),
            };
            match res {
                Ok(saved) => {
                    this.refresh_devices();
                    let mut s = this.snap.lock();
                    if this.join_generation.load(Ordering::Relaxed) != generation { return; }
                    s.pair_join = PairJoinStatus::Succeeded(saved.clone());
                    s.newly_paired_device = Some(saved);
                    drop(s);
                    this.bump();
                    this.probe_online_all();
                }
                Err(err) => {
                    let mut s = this.snap.lock();
                    if this.join_generation.load(Ordering::Relaxed) != generation { return; }
                    s.pair_join =
                        PairJoinStatus::Error(format!("{err:#}"));
                    this.bump();
                }
            }
        }));
    }

    pub fn reset_pair_join(&self) {
        let mut slot = self.pair_join_task.lock();
        self.join_generation.fetch_add(1, Ordering::Relaxed);
        if let Some(task) = slot.take() { task.abort(); }
        self.snap.lock().pair_join = PairJoinStatus::Idle;
        self.bump();
    }

    // ─── 系统服务的代理（Windows，装了服务时） ──────────────────────────────

    /// 连上系统服务的代理进程：每次连上时把被控设置和设备列表发过去，之后显示它推过来的状态。
    #[cfg(target_os = "windows")]
    fn connect_agent(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        let on_connect = {
            let weak = weak.clone();
            move || {
                let Some(b) = weak.upgrade() else { return Vec::new() };
                let _sync = b.device_sync.lock();
                let (config, unpaired) = {
                    let s = b.snap.lock();
                    (s.ui_state.settings.host_config(), s.ui_state.pending_revocations())
                };
                let mut cmds = vec![
                    crate::agent::ToAgent::Config { config },
                    crate::agent::ToAgent::PlaybackPid { pid: std::process::id() },
                    crate::agent::ToAgent::PromptCapable,
                ];
                // 服务那边的设备列表只合并、不整份覆盖：这边读失败或换了个没配对过设备的 Windows 账号时，
                // 不能把服务里已配对的设备清掉
                let devices = match b.store.devices() {
                    Ok(devices) => devices,
                    Err(err) => {
                        // 读不到就不知道哪些已经重新配对了：设备和补发的删除都先不发，下次连上再说
                        diag::warn!("gui: reading paired devices failed, not syncing to the service: {err:#}");
                        return cmds;
                    }
                };
                // 取消配对后又重新配对上的（比如关掉界面后在命令行里重配）不能再删
                let is_paired = |id: &str| {
                    devices.iter().any(|d| d.id.to_string() == id || d.controller_id.is_some_and(|c| c.to_string() == id))
                };
                if unpaired.iter().any(|(id, _)| is_paired(id)) {
                    b.mutate_ui_state(|u| u.forget_unpaired(&devices));
                }
                let pending: Vec<(peerlink::EndpointId, Option<u64>)> = unpaired.iter()
                    .filter(|(id, _)| !is_paired(id))
                    .filter_map(|(id, at)| Some((id.parse().ok()?, *at)))
                    .collect();
                // 撤销优先，分批发送，避免断线积攒的命令突破单条管道消息上限。
                for batch in pending.chunks(128) {
                    cmds.push(crate::agent::ToAgent::RemoveDevices {
                        ids: batch.iter().map(|(id, _)| *id).collect(),
                        revoked_at: batch.iter().map(|(_, at)| *at).collect(),
                    });
                }
                for batch in devices.chunks(128) {
                    cmds.push(crate::agent::ToAgent::UpsertDevices { devices: batch.to_vec() });
                }
                cmds
            }
        };
        // 补发的删除送达服务后就忘掉这些记录：否则换个 Windows 账号重新配对上的同一台设备，
        // 每次这边打开界面都会被再删一次
        let on_delivered = {
            let weak = weak.clone();
            move |cmd: &crate::agent::ToAgent| {
                if let crate::agent::ToAgent::RemoveDevices { ids, .. } = cmd
                    && let Some(b) = weak.upgrade()
                {
                    let _sync = b.device_sync.lock();
                    let sent: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
                    let pending = b.snap.lock().ui_state.unpaired_ids.iter().any(|id| sent.contains(id));
                    if pending {
                        b.mutate_ui_state(|u| u.clear_unpaired(&sent));
                    }
                }
            }
        };
        let on_status = move |st: Option<crate::agent::AgentStatus>| {
            let Some(b) = weak.upgrade() else { return };
            b.sync_agent_ask(st.as_ref().and_then(|st| st.asks.first().cloned()));
            if let Some(st) = &st { b.learn_controller_platform(&st.host); }
            {
                let mut s = b.snap.lock();
                match st {
                    Some(st) => {
                        s.agent_host_status = st.host;
                        if s.local_device_id != st.host_id {
                            s.lan_found.retain(|h| h.device_id != st.host_id);
                            s.local_device_id = st.host_id;
                        }
                        // 服务的临时连接码只放在显示用的字段里，不写进界面自己的状态（会被存进 ui-state.json）
                        s.service_temp_code = st.temp_code;
                    }
                    None => {
                        s.agent_host_status = HostStatus::Unavailable(if !crate::service::running() {
                            "系统服务没有运行（可以在 Windows 的“服务”里启动“GG远程 服务”，或重新安装）".into()
                        } else if !s.is_elevated {
                            "要以管理员权限打开 GG远程 才能管理系统服务".into()
                        } else {
                            "正在连接系统服务…".into()
                        });
                    }
                }
                s.merge_host_status();
            }
            b.bump();
        };
        let link = crate::agent::AgentLink::start(self.rt.handle(), on_connect, on_status, on_delivered);
        *self.agent.lock() = Some(link);
    }

    /// 系统服务请界面帮忙问的临时连接请求：新的就弹窗问（答案发回服务），服务那边不问了就关掉弹窗。
    #[cfg(target_os = "windows")]
    fn sync_agent_ask(self: &Arc<Self>, want: Option<crate::agent::AgentAsk>) {
        let mut cur = self.agent_ask.lock();
        if let (Some((id, _)), Some(ask)) = (cur.as_ref(), want.as_ref())
            && *id == ask.id
        {
            return;
        }
        if let Some((_, task)) = cur.take() {
            task.abort();
        }
        let Some(ask) = want else { return };
        let id = ask.id;
        let asked =
            self.ask_user(crate::prompt::PromptKind::AllowIncoming {
                peer: ask.peer, timeout_secs: ask.timeout_secs, view_only: false, system_audio: true,
            });
        let weak = Arc::downgrade(self);
        let task = self.rt.spawn(async move {
            let allow = asked.await;
            if let Some(b) = weak.upgrade()
                && let Some(link) = b.agent.lock().as_ref()
            {
                link.send(crate::agent::ToAgent::AskAnswer { id, allow });
            }
        });
        *cur = Some((id, task.abort_handle()));
    }

    /// 装了系统服务、但设备列表里还有对方记着本机原来身份的设备（服务装上之前配对的）：
    /// 这些设备会去连原来的身份，服务那边用的是新的被控身份，所以界面还得用原来的身份接着当被控端
    /// （和没装服务时一样，登录后才能被控），直到重新配对。
    #[cfg(target_os = "windows")]
    fn needs_legacy_host(&self) -> bool {
        let s = self.snap.lock();
        if !s.service_mode {
            return false;
        }
        let Some(host) = crate::machine_host_id() else { return false };
        s.devices.iter().any(|d| d.known_host_id != Some(host))
    }

    /// 装了系统服务时按 [`Self::needs_legacy_host`] 起停界面里的兼容被控端。
    #[cfg(target_os = "windows")]
    fn sync_legacy_host(self: &Arc<Self>) {
        if !self.snap.lock().service_mode {
            return;
        }
        let enabled = self.snap.lock().ui_state.settings.allow_host;
        let want = enabled && self.needs_legacy_host();
        let running = self.host.is_running();
        if want && !running {
            diag::log!("gui: starting legacy host for devices paired before the system service");
            self.start_host();
        } else if !want && running {
            diag::log!("gui: legacy host no longer needed, stopping");
            self.stop_host();
        }
    }

    /// 装了系统服务时把被控设置发给它，返回 true；没装时返回 false（由界面进程自己起停被控端）。
    #[cfg(target_os = "windows")]
    fn send_agent_config(&self) -> bool {
        let Some(link) = self.agent.lock().clone() else { return false };
        let config = self.snap.lock().ui_state.settings.host_config();
        link.send(crate::agent::ToAgent::Config { config });
        true
    }

    // ─── 本机被控端 ──────────────────────────────────────────

    #[cfg(target_os = "windows")]
    pub fn request_service_restart(self: &Arc<Self>) {
        static RESTART: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let Ok(permit) = RESTART.try_acquire() else { return };
        if !self.snap.lock().is_elevated {
            self.set_banner("请先从托盘退出 GG远程，再以管理员身份打开，才能重启被控服务。");
            return;
        }
        let answer = self.ask_user(crate::prompt::PromptKind::RestartService);
        let this = self.clone();
        self.rt.spawn(async move {
            let _permit = permit;
            if !answer.await { return; }
            this.set_banner("正在重启被控服务，等待新代理就绪…");
            let result: anyhow::Result<()> = async {
                tokio::task::spawn_blocking(crate::service::restart).await??;
                let enabled = this.snap.lock().ui_state.settings.allow_host;
                crate::agent::wait_until_ready(enabled).await
            }.await;
            match result {
                Ok(()) => this.flash_banner("被控服务已重启，新代理已就绪。"),
                Err(err) => {
                    diag::warn!("gui: service restart failed: {err:#}");
                    this.set_banner(format!("重启被控服务失败，{err:#}"));
                }
            }
        });
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub fn start_host(self: &Arc<Self>) {
        #[cfg(target_os = "windows")]
        if self.agent.lock().is_some() && !self.needs_legacy_host() {
            return;
        }
        #[cfg(target_os = "macos")]
        diag::log!("mac: starting host, keyboard/mouse={:?}", self.snap.lock().mac_input());
        // 上一个循环还没退出完时，HostSlot 会先等它退出（让出端口）再起新的
        self.host.start(self.rt.handle(), Arc::new(GuiHost(self.clone())));
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn start_host(self: &Arc<Self>) {}

    pub fn stop_host(&self) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            self.host.stop_with(|| {
                let mut s = self.snap.lock();
                s.legacy_host_status = HostStatus::Off;
                if s.service_mode { s.merge_host_status() } else { s.host_status = HostStatus::Off }
            });
            self.bump();
        }
    }

    /// 退出应用前给断开通知、释放远程按键和 ScreenCaptureKit 拆除留出时间。
    #[cfg(target_os = "macos")]
    pub fn wait_for_host_shutdown(&self) {
        self.rt.block_on(async {
            if tokio::time::timeout(Duration::from_secs(3), self.host.wait_stopped()).await.is_err() {
                diag::warn!("gui: host teardown timed out on exit");
            }
        });
    }

    /// 当前的临时连接码，没有或到期就先换一个新的。
    fn current_temp_code(&self) -> ShortCode {
        let mut s = self.snap.lock();
        let (code, fresh) = s.ui_state.ensure_temp_code();
        if fresh {
            self.writer.save(&s.ui_state);
            drop(s);
            self.bump();
        }
        code
    }

    /// 手动换一个临时连接码，旧码立即失效。
    pub fn rotate_temp_code(&self) {
        #[cfg(target_os = "windows")]
        if let Some(link) = self.agent.lock().as_ref() {
            link.send(crate::agent::ToAgent::RotateTempCode);
            return;
        }
        self.mutate_ui_state(|u| {
            u.rotate_temp_code();
        });
        self.temp_code_changed.notify_one();
    }

    /// 断开正连着本机的一台设备（[`Controller::id`]），`None` 是全部断开。
    pub fn disconnect_incoming_peer(&self, id: Option<u64>) {
        #[cfg(target_os = "windows")]
        if let Some(link) = self.agent.lock().as_ref() {
            link.send(crate::agent::ToAgent::Disconnect { id });
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        self.host.disconnect_peer(id);
    }

    // ─── 发起远程连接（控制端会话窗口） ─────────────────────────────────────

    pub fn connect_device(self: &Arc<Self>, device: Device, control: bool) {
        if device.controller_only() {
            self.flash_banner(controller_only_note(&device));
            return;
        }
        let preset = self
            .snap
            .lock()
            .ui_state
            .preset_for_device(&device.id.to_string());
        self.launch_session(
            ConnectTarget::Device {
                name: device.name,
                id_str: device.id.to_string(),
            },
            preset,
            control,
        );
    }

    pub fn connect_lan(self: &Arc<Self>, addr_raw: String, preset: ConnectionPreset, control: bool) {
        let trimmed = normalize_addr_input(&addr_raw);
        if trimmed.is_empty() {
            self.set_banner("请先输入目标主机的局域网 IP 地址");
            return;
        }
        // 在主窗口里就拦住写错的地址：不为它开会话窗口，也不记进最近使用的地址
        let Ok(addr) = parse_addr(&trimmed, DEFAULT_HOST_PORT) else {
            self.set_banner(format!(
                "“{trimmed}”不是有效的地址，请填 IP，例如 192.168.1.10 或 192.168.1.10:50680"
            ));
            return;
        };
        self.clear_banner();
        self.launch_session(ConnectTarget::Lan { addr, name: None, device_id: None }, preset, control);
    }

    /// 连接局域网自动发现到的主机。多网卡主机有好几个地址时用最先回答的那个。
    pub fn connect_found(
        self: &Arc<Self>,
        host: stream_proto::discovery::FoundHost,
        preset: ConnectionPreset,
        control: bool,
    ) {
        let Some(addr) = host.addrs.first() else {
            return;
        };
        self.clear_banner();
        self.launch_session(
            ConnectTarget::Lan { addr: *addr, name: Some(host.name), device_id: Some(host.device_id) },
            preset,
            control,
        );
    }

    /// 用对方给的临时连接码连过去。码写错时只在主窗口提示，不开会话窗口。
    pub fn connect_temp(self: &Arc<Self>, code_raw: String, preset: ConnectionPreset, control: bool) {
        if code_raw.trim().is_empty() {
            self.set_banner("请先输入对方给的临时连接码");
            return;
        }
        match ShortCode::parse(&code_raw) {
            Ok(code) => {
                self.clear_banner();
                self.launch_session(ConnectTarget::Temp(code), preset, control);
            }
            Err(err) => self.set_banner(format!("临时连接码不对：{err:#}")),
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn launch_session(
        self: &Arc<Self>,
        target: ConnectTarget,
        preset: ConnectionPreset,
        control: bool,
    ) {
        let session = {
            let mut s = self.snap.lock();
            if s.link_test.as_ref().is_some_and(|t| t.outcome == LinkTestOutcome::Running) {
                drop(s);
                self.flash_banner("网络测试进行中，请等测试结束或取消后再连接");
                return;
            }
            match s.active_sessions.reserve(&target) {
                Ok(session) => {
                    if let Some(id) = session.device_id() {
                        self.presence.lock().forget(id);
                        s.online_map.insert(id.to_string(), DeviceOnline::Connecting);
                    }
                    session
                }
                Err(existing) => {
                    drop(s);
                    existing.activate();
                    return;
                }
            }
        };
        self.bump();

        // 在 spawn 前就持有守卫，取消、建窗失败、重试后退出都只移除自己的记录。
        struct SessionGuard {
            backend: Arc<Backend>,
            session: Arc<sessions::ActiveSession>,
        }
        impl Drop for SessionGuard {
            fn drop(&mut self) {
                let mut snap = self.backend.snap.lock();
                snap.active_sessions.remove(&self.session);
                if let Some(id) = self.session.device_id() {
                    self.backend.presence.lock().forget(id);
                    snap.online_map.remove(&id.to_string());
                }
                drop(snap);
                self.backend.bump();
            }
        }
        let guard = SessionGuard { backend: self.clone(), session };
        self.rt.spawn(async move {
            guard.backend.run_gui_session(&guard.session, target, preset, control).await;
        });
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    fn launch_session(
        self: &Arc<Self>,
        _target: ConnectTarget,
        _preset: ConnectionPreset,
        _control: bool,
    ) {
        self.set_banner("当前平台的图形会话窗口请使用命令行 `ggyc connect` 启动");
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    async fn run_gui_session(
        self: &Arc<Self>,
        session: &sessions::ActiveSession,
        target: ConnectTarget,
        preset: ConnectionPreset,
        control: bool,
    ) {
        #[cfg(target_os = "windows")]
        media_win::init_dpi_awareness();
        #[cfg(target_os = "windows")]
        if let Err(err) = media_win::init_gstreamer_client() {
            self.set_banner(format!("初始化 GStreamer 失败：{err:#}"));
            return;
        }

        #[cfg(target_os = "windows")]
        let audio = preset.audio && !self.mute_to_avoid_echo();
        #[cfg(target_os = "macos")]
        let audio = preset.audio;
        let display_name = session.display_name.clone();
        let last_size = self.snap.lock().ui_state.session_window_size;
        // 建窗、建立解码管线和最终关窗都可能同步等待其他线程，让运行时继续调度其他会话。
        let handle = match tokio::task::block_in_place(|| SessionHandle::open(
            &display_name,
            control,
            audio,
            SessionStage::Connecting {
                step: ConnectStep::Contacting,
                round: None,
                detail: "正在初始化直连通道…".into(),
            },
            last_size,
        )) {
            Ok(h) => Arc::new(h),
            Err(err) => {
                self.set_banner(format!("创建会话窗口失败：{err:#}"));
                return;
            }
        };
        session.attach(&handle);
        // 已配对设备：会话里改的角标样子、分辨率、帧率、画质、声音偏移按设备记住
        let device_id = match &target {
            ConnectTarget::Device { id_str, .. } => Some(id_str.clone()),
            _ => None,
        };
        {
            let (enabled, center, shortcut_prefix) = {
                let snap = self.snap.lock();
                (
                    snap.ui_state.settings.toolbar_handle,
                    snap.ui_state.toolbar_handle_center,
                    snap.ui_state.settings.shortcut_prefix,
                )
            };
            handle.set_toolbar_handle(enabled, center);
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            handle.set_shortcut_prefix(shortcut_prefix);
            // 小把手拖到哪，本机记住，之后所有会话都在那里
            let this = self.clone();
            handle.on_toolbar_handle_moved(move |center| {
                this.mutate_ui_state(|u| u.toolbar_handle_center = Some(center));
            });
        }
        if let Some(id) = &device_id {
            if let Some(mode) = preset.stats_mode.as_deref().and_then(stream_client::window::StatsMode::from_key) {
                handle.set_initial_stats_mode(mode);
            }
            let this = self.clone();
            let id = id.clone();
            handle.on_stats_mode_changed(move |mode| {
                this.remember_for_device(&id, |p| p.stats_mode = Some(mode.key().to_string()));
            });
        }
        let on_user_settings = device_id.clone().map(|id| {
            let this = self.clone();
            stream_client::UserSettingsCallback(Arc::new(move |s: stream_client::UserSettings| {
                diag::log!(
                    "gui: remembering for device: follow={} auto_resolution={} {}p{} {:?} audio_offset={}",
                    s.follow_host_resolution, s.auto_resolution, s.height, s.fps, s.quality, s.audio_offset_ms
                );
                this.remember_for_device(&id, |p| {
                    p.follow_host_resolution = s.follow_host_resolution;
                    p.auto_resolution = s.auto_resolution;
                    if !s.follow_host_resolution {
                        p.height = s.height;
                    }
                    p.fps = s.fps;
                    p.quality = s.quality;
                    p.audio_offset_ms = s.audio_offset_ms;
                });
            }))
        });

        let mut preconnected: Option<GuiLink> = None;
        let mut last_video_restart: Option<Instant> = None;
        // 用户确认过“是回环也照样连”（只对这个会话窗口有效）
        let mut allow_loop = false;
        'session_loop: loop {
            // 重连时用这台设备最新记住的设置（会话里可能刚改过）
            let preset = match &device_id {
                Some(id) => self.snap.lock().ui_state.preset_for_device(id),
                None => preset.clone(),
            };
            let started_at = now_unix_secs();
            let began = Instant::now();
            let punch_rounds = Arc::new(std::sync::atomic::AtomicU32::new(0));

            let link_result = if let Some(link) = preconnected.take() {
                ConnectAttempt::Connected(link)
            } else {
                handle.set_connecting(
                    ConnectStep::Contacting,
                    None,
                    match &target {
                        ConnectTarget::Lan { addr, .. } => format!("正在连接局域网主机 {addr}…"),
                        ConnectTarget::Device { name, .. } => format!("正在联系 {name}…"),
                        ConnectTarget::Temp(_) => "正在按临时连接码查找对方…".to_string(),
                    },
                );

                // 打开链路，同时监听会话窗口的取消/关闭按钮
                self.open_link_with_progress(&target, &handle, &punch_rounds)
                    .await
            };

            match link_result {
                ConnectAttempt::Cancelled => break 'session_loop,
                ConnectAttempt::Failed { reason, diagnostics } => {
                    let rounds = punch_rounds.load(Ordering::Relaxed);
                    self.mutate_ui_state(|u| {
                        u.push_record(SessionRecord {
                            id: 0,
                            target_key: target.key(),
                            target_name: display_name.clone(),
                            started_at,
                            duration_secs: began.elapsed().as_secs(),
                            profile_label: preset.summary_label(),
                            route_kind: None,
                            rtt_ms: None,
                            cap_to_dec_ms: None,
                            net_loss_pct: None,
                            punch_rounds: (rounds > 0).then_some(rounds),
                            ok: false,
                            detail: if diagnostics.is_empty() {
                                reason.clone()
                            } else {
                                format!("{reason}\n\n{diagnostics}")
                            },
                        });
                    });
                    handle.set_failed(reason, diagnostics);
                    match wait_failure_action(&handle).await {
                        FailureDecision::Retry => continue 'session_loop,
                        FailureDecision::OpenDiagnostics => {
                            self.snap.lock().open_diagnostics_flag = true;
                            self.bump();
                            self.run_doctor();
                            break 'session_loop;
                        }
                        FailureDecision::Close => break 'session_loop,
                    }
                }
                ConnectAttempt::Connected(link) => {
                    #[cfg(any(target_os = "windows", target_os = "macos"))]
                    self.offer_file_transfer(&handle, link.peer_id);
                    #[cfg(target_os = "macos")]
                    if let Some(id) = link.peer_id {
                        handle.set_peer(&id.to_string());
                    }
                    let starting = match &link.notice {
                        Some(notice) => {
                            self.set_banner(notice.clone());
                            format!("{notice}。直连已建立，正在协商视频参数并启动画面…")
                        }
                        None => "直连已建立，正在协商视频参数并启动画面…".to_string(),
                    };
                    handle.set_connecting(ConnectStep::StartingStream, None, starting);
                    if matches!(handle.poll_event(), Some(SessionWindowEvent::CancelOrClose)) {
                        link.close().await;
                        break 'session_loop;
                    }
                    let sink = match tokio::task::block_in_place(|| handle.attach_sink()) {
                        Ok(s) => s,
                        Err(err) => {
                            link.close().await;
                            handle.set_failed("初始化视频解码管线失败", format!("{err:#}"));
                            match wait_failure_action(&handle).await {
                                FailureDecision::Retry => continue 'session_loop,
                                FailureDecision::OpenDiagnostics => {
                                    self.snap.lock().open_diagnostics_flag = true;
                                    self.bump();
                                    self.run_doctor();
                                }
                                FailureDecision::Close => {}
                            }
                            break 'session_loop;
                        }
                    };

                    // 先取出来：写在下面的结构体里，锁要到整条语句结束才放开，outgoing_chain 再锁一次就死锁
                    let network_sim = self.snap.lock().network_sim;
                    let opts = ClientOptions {
                        desired_profile: preset.to_video_profile(),
                        desired_monitor: -1,
                        // Windows 端默认优先 HEVC（D3D11 H.264 会多压一帧）
                        #[cfg(target_os = "windows")]
                        preferred_codec: preset.codec.or(Some(stream_proto::Codec::Hevc)),
                        #[cfg(target_os = "macos")]
                        preferred_codec: preset.codec,
                        show_present_row: cfg!(target_os = "macos"),
                        audio,
                        follow_host_resolution: preset.follow_host_resolution,
                        auto_resolution: preset.auto_resolution,
                        latency_mode: preset.latency_mode,
                        audio_offset_ms: preset.audio_offset_ms,
                        on_user_settings: on_user_settings.clone(),
                        network_sim,
                        chain: self.outgoing_chain(),
                        allow_loop,
                        allow_clipboard: link.paired,
                        ..Default::default()
                    };

                    let res = run_client_session(&link.tunnel.endpoint, link.tunnel.conn.clone(), Box::new(sink), opts).await;
                    let remote_failure = res.as_ref().err()
                        .and_then(|e| e.downcast_ref::<stream_proto::VideoFailure>()).copied();
                    let paired = link.paired;
                    link.close().await;

                    let rounds = punch_rounds.load(Ordering::Relaxed);
                    let reconnect = match res {
                        Ok(summary) => {
                            let detail = format!(
                                "线路：{} | 档位：{} | 往返延迟：{} ms | 采集到解码：{} ms | 带宽：{:.1} Mbps | 网络丢包：{} | 解码 {} 帧",
                                summary.route_kind.label(),
                                summary.active_profile_label,
                                fmt_opt(summary.rtt_ms_median),
                                fmt_opt(summary.capture_to_decode_ms_median),
                                summary.rx_mbps,
                                summary
                                    .net_loss_pct
                                    .map_or("0.0%".into(), |v| format!("{v:.2}%")),
                                summary.frames_decoded,
                            );
                            self.mutate_ui_state(|u| {
                                u.push_record(SessionRecord {
                                    id: 0,
                                    target_key: target.key(),
                                    target_name: display_name.clone(),
                                    started_at,
                                    duration_secs: summary.duration_secs,
                                    profile_label: summary.active_profile_label.clone(),
                                    route_kind: Some(summary.route_kind),
                                    rtt_ms: summary.rtt_ms_median,
                                    cap_to_dec_ms: summary.capture_to_decode_ms_median,
                                    net_loss_pct: summary.net_loss_pct,
                                    punch_rounds: (rounds > 0).then_some(rounds),
                                    ok: true,
                                    detail,
                                });
                            });
                            if summary.user_closed {
                                break 'session_loop;
                            }
                            // 被控端主动断开：不自动重连，也不给重试
                            if summary.host_ended {
                                // 页面上只写“被对方断开”
                                handle.set_ended("");
                                while !matches!(
                                    wait_failure_action(&handle).await,
                                    FailureDecision::Close
                                ) {}
                                break 'session_loop;
                            }
                            Ok(ReconnectCause::Network)
                        }
                        Err(_) if should_retry_video(remote_failure, paired, last_video_restart) => {
                            last_video_restart = Some(Instant::now());
                            diag::log!("gui: reconnecting after remote video restart");
                            Ok(ReconnectCause::VideoRestart)
                        }
                        Err(err) => Err(err),
                    };
                    match reconnect {
                        Ok(cause) => {
                            // 临时连接不自动重连：对方可能已经换了码，重连还要对方再点一次“允许”
                            if matches!(target, ConnectTarget::Temp(_)) {
                                handle.set_failed(
                                    "连接已断开",
                                    "临时连接断开后不会自动重连。点“重试”会用同一个码再连一次（对方要重新点“允许”）；如果对方设置了每次连接后换码，需要请对方给新的码。",
                                );
                                match wait_failure_action(&handle).await {
                                    FailureDecision::Retry => continue 'session_loop,
                                    FailureDecision::OpenDiagnostics => {
                                        self.snap.lock().open_diagnostics_flag = true;
                                        self.bump();
                                        self.run_doctor();
                                        break 'session_loop;
                                    }
                                    FailureDecision::Close => break 'session_loop,
                                }
                            }
                            // 意外断线：自动重连（最多 3 次），超时转失败页
                            let mut last_err = ("连接意外中断".to_string(), "对端连接已关闭或网络超时".to_string());
                            for attempt in 1..=3u32 {
                                handle.set_reconnecting(
                                    attempt,
                                    3,
                                    cause.message(),
                                );
                                // 已经点了取消就直接退出；等待新代理时也继续响应窗口操作。
                                if matches!(
                                    handle.poll_event(),
                                    Some(SessionWindowEvent::CancelOrClose)
                                ) {
                                    break 'session_loop;
                                }
                                if tokio::time::timeout(cause.delay(attempt), wait_failure_action(&handle)).await.is_ok() {
                                    break 'session_loop;
                                }
                                let retry_rounds = Arc::new(std::sync::atomic::AtomicU32::new(0));
                                match self
                                    .open_link_with_progress(&target, &handle, &retry_rounds)
                                    .await
                                {
                                    ConnectAttempt::Cancelled => break 'session_loop,
                                    ConnectAttempt::Connected(new_link) => {
                                        preconnected = Some(new_link);
                                        break;
                                    }
                                    ConnectAttempt::Failed { reason, diagnostics } => {
                                        last_err = (reason, diagnostics);
                                    }
                                }
                            }
                            if preconnected.is_some() {
                                continue 'session_loop;
                            }
                            handle.set_failed(last_err.0, last_err.1);
                            match wait_failure_action(&handle).await {
                                FailureDecision::Retry => continue 'session_loop,
                                FailureDecision::OpenDiagnostics => {
                                    self.snap.lock().open_diagnostics_flag = true;
                                    self.bump();
                                    self.run_doctor();
                                    break 'session_loop;
                                }
                                FailureDecision::Close => break 'session_loop,
                            }
                        }
                        Err(err) if err.downcast_ref::<stream_proto::LoopDetected>().is_some() => {
                            // 对方发现绕回了本机（本机连本机，或 A → B → A）：问用户，确认了就重新连
                            let found = err.downcast::<stream_proto::LoopDetected>().expect("checked above");
                            handle.set_connecting(
                                ConnectStep::StartingStream,
                                None,
                                format!("{found}，等你确认是否继续…"),
                            );
                            let asked = found.clone();
                            let ask = self.ask_user(crate::prompt::PromptKind::Loop { found: asked, what: "连接" });
                            let go = tokio::select! {
                                biased;
                                _ = wait_failure_action(&handle) => false,
                                allow = ask => allow,
                            };
                            if !go || matches!(handle.poll_event(), Some(SessionWindowEvent::CancelOrClose)) {
                                break 'session_loop;
                            }
                            diag::log!("gui: user confirmed loop connection: {}", found.path.join(" -> "));
                            allow_loop = true;
                            continue 'session_loop;
                        }
                        Err(err) => {
                            let msg = match (remote_failure, &target) {
                                (Some(stream_proto::VideoFailure::Restarting), ConnectTarget::Temp(_)) =>
                                    "对方正在恢复画面。临时连接需要手动重连，如果连接码已轮换，请使用新码。".into(),
                                _ => format!("{err:#}"),
                            };
                            self.mutate_ui_state(|u| {
                                u.push_record(SessionRecord {
                                    id: 0,
                                    target_key: target.key(),
                                    target_name: display_name.clone(),
                                    started_at,
                                    duration_secs: began.elapsed().as_secs(),
                                    profile_label: preset.summary_label(),
                                    route_kind: None,
                                    rtt_ms: None,
                                    cap_to_dec_ms: None,
                                    net_loss_pct: None,
                                    punch_rounds: (rounds > 0).then_some(rounds),
                                    ok: false,
                                    detail: msg.clone(),
                                });
                            });
                            handle.set_failed("串流会话异常中断", msg);
                            match wait_failure_action(&handle).await {
                                FailureDecision::Retry => continue 'session_loop,
                                FailureDecision::OpenDiagnostics => {
                                    self.snap.lock().open_diagnostics_flag = true;
                                    self.bump();
                                    self.run_doctor();
                                    break 'session_loop;
                                }
                                FailureDecision::Close => break 'session_loop,
                            }
                        }
                    }
                }
            }
        }

        tokio::task::block_in_place(|| handle.close());
        if let Some(size) = handle.closed_size()
            && Some(size) != last_size
        {
            self.mutate_ui_state(|u| u.session_window_size = Some(size));
        }
    }

    /// 对方是已配对、并且报告过支持传文件的设备时，让会话工具条显示“文件传输”。
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn offer_file_transfer(self: &Arc<Self>, handle: &Arc<SessionHandle>, peer_id: Option<peerlink::EndpointId>) {
        self.show_file_transfer(handle, peer_id);
        // 看画面期间不做在线检测，对方可能刚更新过，所以连上后问一次。0.1.2 及更早的版本这时不会应答
        let Some(id) = peer_id.filter(|id| self.store.paired_host(*id).is_ok()) else { return };
        let (this, handle) = (self.clone(), Arc::downgrade(handle));
        self.rt.spawn(async move {
            let Ok(ep) = signal_endpoint(&this.signal, &this.store).await else { return };
            let (_, info) = peerlink::tunnel::probe_device(&ep, id).await;
            this.learn_files(id, info.files);
            if info.files.is_some() && let Some(handle) = handle.upgrade() {
                this.show_file_transfer(&handle, Some(id));
            }
        });
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn show_file_transfer(self: &Arc<Self>, handle: &SessionHandle, peer_id: Option<peerlink::EndpointId>) {
        let device = peer_id.and_then(|id| self.store.paired_host(id).ok()).filter(|d| d.files);
        let Some(device) = device else {
            // 手动填的地址重连后可能换了一台机器
            handle.clear_file_transfer();
            return;
        };
        let (weak, id) = (Arc::downgrade(self), device.id.to_string());
        handle.on_file_transfer(move || {
            if let Some(this) = weak.upgrade() {
                this.request_files(&id);
            }
        });
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    async fn open_link_with_progress(
        &self,
        target: &ConnectTarget,
        handle: &Arc<SessionHandle>,
        punch_rounds: &Arc<std::sync::atomic::AtomicU32>,
    ) -> ConnectAttempt {
        let store = self.store.clone();
        let signal = self.signal.clone();
        let target_c = target.clone();
        let hint = match target {
            ConnectTarget::Device { id_str, .. } => self.snap.lock().lan_hint(id_str),
            _ => None,
        };
        let handle_c = handle.clone();
        let rounds_c = punch_rounds.clone();
        let paths = self.paths.clone();

        let connect_fut = async move {
            match target_c {
                ConnectTarget::Lan { addr, device_id, .. } => {
                    handle_c.set_connecting(
                        ConnectStep::Exchanging,
                        None,
                        format!("正在与 {addr} 进行 QUIC 握手…"),
                    );
                    let (ep, conn) = connect_lan(addr).await?;
                    handle_c.set_connecting(
                        ConnectStep::Exchanging,
                        None,
                        "正在出示本机身份（没配对过时要等对方点“允许”）…".to_string(),
                    );
                    // 双向认证：自动发现时知道对方的被控身份，握手时核对，对不上就断开（防局域网里冒充）
                    // 带了设备 ID 却解析不了（自动发现的报文被篡改或格式不对）：不能悄悄降级成不核对
                    let expect: Option<peerlink::EndpointId> = match device_id.as_deref() {
                        Some(s) => Some(s.parse().ok().with_context(|| format!("{addr} 自报的设备 ID 无效，拒绝连接"))?),
                        None => None,
                    };
                    let host = peerlink::lan_auth::prove_expect(&conn, &store.secret_key()?, &peerlink::host_name(), expect)
                        .await?;
                    let mut notice = None;
                    let paired = host.paired(&store)?.is_some();
                    if expect.is_none() && !paired {
                        // 手动填的地址：对方身份没法事先核对，不是已配对设备时提示一下（不拦）。
                        // 连上后会被下一步的进度覆盖，所以带出去，连上后在主窗口横幅里留着
                        let short: String = host.id.to_string().chars().take(8).collect();
                        diag::warn!("gui: LAN host {addr} is not a paired device (id {short}…)");
                        notice = Some(format!("{addr} 不是已配对的设备（ID {short}…），请确认连的是你要控制的电脑"));
                    }
                    Ok::<GuiLink, anyhow::Error>(GuiLink {
                        paired: paired && expect.is_some(),
                        peer_id: Some(host.id),
                        tunnel: peerlink::punch::Tunnel { conn, endpoint: ep },
                        notice,
                    })
                }
                remote @ (ConnectTarget::Device { .. } | ConnectTarget::Temp(_)) => {
                    if matches!(remote, ConnectTarget::Device { .. }) {
                        handle_c.set_connecting(ConnectStep::Contacting, None, "正在检查局域网直连…".to_string());
                    }
                    let max_rounds = std::sync::atomic::AtomicU32::new(0);
                    let sink: Sink = Arc::new(move |ev| match ev {
                        Event::Connecting { device } => {
                            handle_c.set_connecting(
                                ConnectStep::Contacting,
                                None,
                                format!("正在通过信令寻找 {device}…"),
                            );
                        }
                        Event::AwaitingApproval => {
                            handle_c.set_connecting(
                                ConnectStep::Contacting,
                                None,
                                "已找到对方，正在等对方点“允许”（最多 30 秒）…",
                            );
                        }
                        Event::Exchanging => {
                            handle_c.set_connecting(
                                ConnectStep::Exchanging,
                                None,
                                "已联系到对方，正在探测公网地址并交换候选列表…",
                            );
                        }
                        Event::PunchRound { round, max } => {
                            rounds_c.store(round, Ordering::Relaxed);
                            max_rounds.store(max, Ordering::Relaxed);
                            handle_c.set_connecting(
                                ConnectStep::Punching,
                                Some((round, max)),
                                format!("正在执行第 {round} 轮 UDP 打洞（最多 {max} 轮）…"),
                            );
                        }
                        Event::Retrying { error } => {
                            let r = rounds_c.load(Ordering::Relaxed);
                            handle_c.set_connecting(
                                ConnectStep::Punching,
                                Some((r, max_rounds.load(Ordering::Relaxed))),
                                error,
                            );
                        }
                        Event::Connected { addr, .. } => {
                            handle_c.set_connecting(
                                ConnectStep::StartingStream,
                                None,
                                format!("已建立直连通道：{addr}"),
                            );
                        }
                        _ => {}
                    });
                    let paired = matches!(remote, ConnectTarget::Device { .. });
                    let peer_id = match &remote {
                        ConnectTarget::Device { id_str, .. } => id_str.parse().ok(),
                        _ => None,
                    };
                    let tunnel = match remote {
                        ConnectTarget::Device { id_str, .. } => {
                            let id = id_str.parse().ok().context("被控设备 ID 无效")?;
                            let name = peerlink::host_name();
                            let dial = peerlink::tunnel::connect_prefer_lan(
                                &store, id, &name,
                                stream_proto::discovery::connect_candidate(&id_str, hint),
                                signal_endpoint(&signal, &store), stream_transport_config(), &sink,
                            );
                            // 正在传文件的话线路已经通了，直接用
                            paths.connect(id, peerlink::path::Use::Stream, stream_transport_config(), dial).await?
                        }
                        ConnectTarget::Temp(code) => {
                            let endpoint = signal_endpoint(&signal, &store).await?;
                            peerlink::tunnel::connect_temp(
                                &endpoint,
                                code.as_str(),
                                &peerlink::host_name(),
                                stream_transport_config(),
                                &sink,
                            )
                            .await?
                            .0
                        }
                        ConnectTarget::Lan { .. } => unreachable!("局域网直连在上一个分支处理"),
                    };
                    Ok(GuiLink { paired, peer_id, tunnel, notice: None })
                }
            }
        };

        let cancel_fut = async {
            loop {
                tokio::time::sleep(Duration::from_millis(80)).await;
                if matches!(
                    handle.poll_event(),
                    Some(SessionWindowEvent::CancelOrClose)
                ) {
                    return;
                }
            }
        };

        tokio::select! {
            _ = cancel_fut => ConnectAttempt::Cancelled,
            res = connect_fut => match res {
                Ok(link) => ConnectAttempt::Connected(link),
                Err(err) => {
                    let full = format!("{err:#}");
                    let first_line = full.lines().next().unwrap_or("连接失败").to_string();
                    // 只有一行时，原因和诊断是同一句话，诊断区留空，免得同一句显示两遍
                    let diagnostics = if full.trim() == first_line.trim() { String::new() } else { full };
                    ConnectAttempt::Failed { reason: first_line, diagnostics }
                }
            }
        }
    }
}

#[derive(Clone)]
enum ConnectTarget {
    Device { name: String, id_str: String },
    /// 局域网直连。`name` 是自动发现到的主机名，`device_id` 是发现时对方报的被控身份
    /// （握手时核对）；手动填地址时都没有。
    Lan { addr: SocketAddr, name: Option<String>, device_id: Option<String> },
    /// 用对方给的临时连接码连，不存设备。
    Temp(ShortCode),
}

impl ConnectTarget {
    fn display_name(&self) -> String {
        match self {
            Self::Device { name, .. } => name.clone(),
            Self::Lan { addr, name: None, .. } => addr.to_string(),
            Self::Lan { name: Some(name), .. } => format!("{name}（局域网）"),
            // 码就是钥匙，窗口标题里只露前半截
            Self::Temp(code) => format!("临时连接 {}-****", &code.as_str()[..4]),
        }
    }

    fn key(&self) -> String {
        match self {
            Self::Device { id_str, .. } => id_str.clone(),
            Self::Lan { addr, .. } => format!("lan:{addr}"),
            Self::Temp(_) => "temp".to_string(),
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
enum ReconnectCause {
    Network,
    VideoRestart,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl ReconnectCause {
    fn message(&self) -> &'static str {
        match self {
            Self::Network => "正在重新打洞并恢复画面…",
            Self::VideoRestart => "远程设备正在重新初始化显卡，等待画面恢复…",
        }
    }

    fn delay(&self, attempt: u32) -> Duration {
        // 代理退出、服务新建进程和插件扫描需要时间。
        match self {
            Self::Network => Duration::from_millis(800),
            Self::VideoRestart => Duration::from_millis(1500 * u64::from(attempt)),
        }
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn should_retry_video(failure: Option<stream_proto::VideoFailure>, paired: bool, last: Option<Instant>) -> bool {
    paired && failure == Some(stream_proto::VideoFailure::Restarting)
        && last.is_none_or(|t| t.elapsed() >= crate::host::VIDEO_RESTART_COOLDOWN)
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
struct GuiLink {
    /// 自动恢复只连回身份已经固定的已配对设备，避免换 IP 后连错主机或重复请求授权。
    paired: bool,
    /// 握手核实过身份的对方设备；临时连接没有。决定工具条上有没有“文件传输”。
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    peer_id: Option<peerlink::EndpointId>,
    /// 独立的局域网或打洞直连通道。共享信令端点不随会话关闭。
    tunnel: peerlink::punch::Tunnel,
    /// 连上以后要提醒用户的事（比如手动 IP 连到了没配对过的电脑）
    notice: Option<String>,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl GuiLink {
    async fn close(self) {
        self.tunnel.close().await;
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
enum ConnectAttempt {
    Connected(GuiLink),
    Failed { reason: String, diagnostics: String },
    Cancelled,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
enum FailureDecision {
    Retry,
    OpenDiagnostics,
    Close,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
async fn wait_failure_action(handle: &SessionHandle) -> FailureDecision {
    loop {
        tokio::time::sleep(Duration::from_millis(80)).await;
        if let Some(ev) = handle.poll_event() {
            match ev {
                SessionWindowEvent::Retry => return FailureDecision::Retry,
                SessionWindowEvent::OpenDiagnostics => return FailureDecision::OpenDiagnostics,
                SessionWindowEvent::CancelOrClose => return FailureDecision::Close,
            }
        }
    }
}

/// 整理用户输入的地址：去掉空白，把中文输入法下打出来的全角句号、冒号和全角数字换成半角。
/// （中文输入法开着时按句点键出来的是“。”，看着像对的，其实解析不了。）
fn normalize_addr_input(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| match c {
            '。' | '．' | '｡' => '.',
            '：' => ':',
            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
            other => other,
        })
        .collect()
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn fmt_opt(v: Option<f64>) -> String {
    v.map_or("—".into(), |m| format!("{m:.1}"))
}

#[cfg(target_os = "windows")]
fn init_win_host_plugins() -> Result<()> {
    crate::host::init_plugins()
}

/// 没装系统服务时，被控循环在界面进程里跑，设置和状态都在界面这边。
///
/// 装了系统服务时它是“兼容被控端”：只给服务装上之前配对、还记着本机原来身份的设备用
/// （见 [`Backend::needs_legacy_host`]）。这时临时连接、局域网发现和 50680 端口都归服务，
/// 兼容被控端不用服务的临时连接码、不占默认端口、不放没配对的人进来，也不和服务同时被人连着。
#[cfg(any(target_os = "windows", target_os = "macos"))]
struct GuiHost(Arc<Backend>);

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl GuiHost {
    fn service_mode(&self) -> bool {
        self.0.snap.lock().service_mode
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl crate::host::HostHooks for GuiHost {
    #[cfg(target_os = "macos")]
    fn mac_share_audio(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.0.mac_share_audio.clone()
    }

    fn store(&self) -> &Store {
        &self.0.store
    }
    fn local_name(&self) -> String {
        self.0.snap.lock().local_name.clone()
    }
    fn config(&self) -> crate::state::HostConfig {
        let s = self.0.snap.lock();
        let config = s.ui_state.settings.host_config();
        #[cfg(target_os = "macos")]
        let config = crate::state::HostConfig {
            mac_allow_input: s.mac_input() == MacInputState::Ready,
            ..config
        };
        config
    }
    fn set_status(&self, status: HostStatus) {
        self.0.learn_controller_platform(&status);
        {
            let mut s = self.0.snap.lock();
            if s.service_mode {
                // 界面上显示服务的状态；兼容被控端只在有人连进来时显示
                diag::log!("gui: legacy host status {status:?}");
                s.legacy_host_status = status;
                s.merge_host_status();
            } else {
                s.host_status = status;
            }
        }
        self.0.bump();
    }
    fn temp_code(&self) -> ShortCode {
        // 服务模式下 `temp_enabled` 为 false，被控循环不会来取临时连接码
        self.0.current_temp_code()
    }
    fn rotate_temp_code(&self) {
        self.0.mutate_ui_state(|u| {
            u.rotate_temp_code();
        });
    }
    fn temp_code_changed(&self) -> Arc<Notify> {
        self.0.temp_code_changed.clone()
    }
    fn lan_enabled(&self) -> bool {
        // 服务模式：局域网监听（默认端口）归服务，兼容被控端只等打洞直连
        !self.service_mode()
    }
    fn temp_enabled(&self) -> bool {
        !self.service_mode()
    }
    fn discovery_enabled(&self) -> bool {
        !self.service_mode()
    }
    fn may_accept(&self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        if !media_mac::host::session_active() || !media_mac::host::screen_access() {
            return Err("对方 Mac 没有登录或未授权屏幕共享".into());
        }
        Ok(())
    }
    fn unattended_check(&self) -> Result<(), String> {
        if self.service_mode() {
            // （服务模式下已没有未配对的接入口，这里只是兜底）没配对的人（临时连接码、没配对的局域网直连）由系统服务接待
            return Err("请用对方界面上显示的临时连接码连接".into());
        }
        #[cfg(target_os = "macos")]
        if !media_mac::host::desktop_active() {
            return Err("对方 Mac 锁屏了，现在只有已配对的设备能连".into());
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    fn unpaired_may_stay(&self) -> bool {
        media_mac::host::desktop_active()
    }
    #[cfg(target_os = "macos")]
    fn may_transfer_files(&self) -> Result<(), String> {
        self.may_accept()?;
        if !media_mac::host::desktop_active() {
            return Err("对方 Mac 锁屏了，解锁后才能传文件".into());
        }
        Ok(())
    }
    fn ask_allow(&self, name: String) -> crate::host::BoxFuture<bool> {
        #[cfg(target_os = "macos")]
        let view_only = !self.config().mac_allow_input;
        #[cfg(target_os = "windows")]
        let view_only = false;
        #[cfg(target_os = "macos")]
        let system_audio = self.0.mac_share_audio.load(Ordering::Acquire);
        #[cfg(target_os = "windows")]
        let system_audio = true;
        let asked = self.0.ask_user(crate::prompt::PromptKind::AllowIncoming {
            peer: name, timeout_secs: TEMP_CONFIRM_SECS, view_only, system_audio,
        });
        Box::pin(async move {
            // 弹窗自己倒计时；这里多等两秒兜底，过了就当拒绝（丢掉等待，弹窗也跟着关）
            tokio::time::timeout(Duration::from_secs(u64::from(TEMP_CONFIRM_SECS) + 2), asked).await.unwrap_or(false)
        })
    }
    fn signal_endpoint(&self) -> crate::host::BoxFuture<Result<peerlink::tunnel::Endpoint>> {
        let b = self.0.clone();
        Box::pin(async move { signal_endpoint(&b.signal, &b.store).await })
    }
}

// ─── 被控循环的起停（界面和系统服务的代理共用） ────────────────────────────

/// 等旧被控循环退出的最长时间。超过了也照样起新的（只是可能抢不到默认端口）。
#[cfg(any(target_os = "windows", target_os = "macos"))]
const HOST_EXIT_WAIT: Duration = Duration::from_secs(8);

/// 被控循环的起停管理。
///
/// [`crate::host::spawn`] 起的循环停下来要一会儿（关端点、结束会话）。以前停了马上再起：新循环抢不到
/// 50680/50681 端口只好退到随机端口；旧循环最后报的 `Off`/`Error` 还会盖掉新循环的状态、
/// 甚至把新循环的句柄清掉，留下一个没人管的循环。
///
/// 现在每次起停都换一个代际号，旧循环的回调代际号对不上就不算数；起新循环前先等旧循环真正退出
/// （[`crate::host::HostExit`]，最多等 [`HOST_EXIT_WAIT`]）。
#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) struct HostSlot {
    inner: Mutex<SlotInner>,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
#[derive(Default)]
struct SlotInner {
    /// 每次起、停都加一
    generation: u64,
    running: Option<RunningHost>,
    /// 最近一次停掉的循环的退出凭据
    stopping: Option<crate::host::HostExit>,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
struct RunningHost {
    generation: u64,
    /// 还在等上一个循环退出时为空
    handle: Option<crate::host::HostHandle>,
    /// 正在等的上一个循环的退出凭据：等待期间又被停掉时要放回 `stopping`，
    /// 否则紧接着再起的循环不会等那个旧循环
    waiting_on: Option<crate::host::HostExit>,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl HostSlot {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { inner: Mutex::new(SlotInner::default()) })
    }

    #[cfg(test)]
    pub(crate) fn with_previous_exit(exit: crate::host::HostExit) -> Arc<Self> {
        let slot = Self::new();
        slot.inner.lock().stopping = Some(exit);
        slot
    }

    /// 有没有在运行（或正等着上一个退出后启动）的循环。
    #[cfg(any(test, target_os = "windows"))]
    pub(crate) fn is_running(&self) -> bool {
        self.inner.lock().running.is_some()
    }

    /// 起一个被控循环；已经有了就什么都不做。上一个循环还没退出时，先等它退出再起。
    pub(crate) fn start<H: crate::host::HostHooks>(self: &Arc<Self>, rt: &tokio::runtime::Handle, hooks: Arc<H>) {
        let (generation, prev) = {
            let mut g = self.inner.lock();
            if g.running.is_some() {
                return;
            }
            g.generation += 1;
            let generation = g.generation;
            let prev = g.stopping.take();
            g.running = Some(RunningHost { generation, handle: None, waiting_on: prev.clone() });
            hooks.set_status(HostStatus::Starting);
            (generation, prev)
        };
        match prev {
            None => self.launch(rt, generation, hooks),
            Some(exit) => {
                let this = self.clone();
                let rt2 = rt.clone();
                rt.spawn(async move {
                    wait_host_exit(exit).await;
                    this.launch(&rt2, generation, hooks);
                });
            }
        }
    }

    fn launch<H: crate::host::HostHooks>(self: &Arc<Self>, rt: &tokio::runtime::Handle, generation: u64, inner: Arc<H>) {
        let mut g = self.inner.lock();
        let Some(running) = g.running.as_mut().filter(|r| r.generation == generation) else { return };
        let hooks = Arc::new(GenHooks { inner, slot: Arc::downgrade(self), generation });
        // spawn only enqueues work. Publish the exit handle before stop can take the slot.
        running.handle = Some(crate::host::spawn(rt, hooks));
        running.waiting_on = None;
    }

    /// Publish Off before unlocking, so a concurrent start cannot be overwritten by this stop.
    pub(crate) fn stop_with(&self, publish: impl FnOnce()) {
        let mut g = self.inner.lock();
        g.generation += 1;
        publish();
        let Some(r) = g.running.take() else { return };
        if let Some(h) = r.handle {
            h.stop();
            g.stopping = Some(h.exit_waiter());
        } else if let Some(prev) = r.waiting_on {
            // 新循环还没起（在等上一个退出）就被停了：上一个可能还没退，凭据放回去给下次启动等
            g.stopping = Some(prev);
        }
    }

    /// 等待最近停止的主机循环释放其端点。
    pub(crate) async fn wait_stopped(&self) {
        let stopped = self.inner.lock().stopping.clone();
        if let Some(wait) = stopped { wait.wait().await; }
    }

    pub(crate) fn disconnect_peer(&self, id: Option<u64>) {
        if let Some(h) = self.inner.lock().running.as_ref().and_then(|r| r.handle.as_ref()) {
            h.disconnect_peer(id);
        }
    }
}

#[cfg(test)]
mod session_status_tests {
    use super::{extend_control_chain, Controller, HostStatus, LinkTestOutcome, LinkTestState};
    use stream_proto::ChainHop;

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_input_needs_both_local_opt_in_and_os_permission() {
        use super::MacInputState::*;
        use super::MacInputState;
        assert_eq!(MacInputState::new(false, false), Off);
        assert_eq!(MacInputState::new(false, true), Off);
        assert_eq!(MacInputState::new(true, false), NeedsPermission);
        assert_eq!(MacInputState::new(true, true), Ready);
    }

    fn controller(id: u64, is_probe: bool, chain: Vec<ChainHop>) -> Controller {
        Controller { id, peer: format!("peer {id}"), since_unix: id, is_probe, chain, peer_id: None, peer_platform: None }
    }

    fn controlled(sessions: Vec<Controller>) -> HostStatus {
        HostStatus::Controlled { sessions, p2p_online: false, lan_addr: String::new() }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    fn service_and_legacy_sessions_are_shown_together() {
        let ids = |st: &HostStatus| st.sessions().iter().map(|c| c.id).collect::<Vec<_>>();
        let listening = HostStatus::Listening { lan_addr: "lan".into(), p2p_online: true };
        let (one, two) = (controlled(vec![controller(1, false, vec![])]), controlled(vec![controller(2, false, vec![])]));
        assert_eq!(ids(&two.with_legacy(&one)), [1, 2]);
        // 一边的人走了，另一边的还在；都走了才回到等待连接
        assert_eq!(two.with_legacy(&listening), two);
        let only_legacy = listening.with_legacy(&one);
        assert_eq!(ids(&only_legacy), [1]);
        assert!(matches!(only_legacy, HostStatus::Controlled { p2p_online: true, ref lan_addr, .. } if lan_addr == "lan"));
        assert_eq!(listening.with_legacy(&HostStatus::Off), listening);
    }

    #[test]
    fn delayed_cancel_cannot_replace_a_new_measurement() {
        let mut next = LinkTestState {
            generation: 2, device_id: "id".into(), device_name: "test".into(),
            outcome: LinkTestOutcome::Running, phase: None, stage: String::new(), route: None, results: Default::default(),
        };
        assert!(!next.update_if_current(1, |state| state.outcome = LinkTestOutcome::Cancelled));
        assert_eq!(next.outcome, LinkTestOutcome::Running);
        assert!(next.update_if_current(2, |state| state.outcome = LinkTestOutcome::Completed));
        assert_eq!(next.outcome, LinkTestOutcome::Completed);
    }

    #[test]
    fn outgoing_chain_carries_control_but_not_a_probe() {
        let local = ChainHop { name: "local".into(), ids: vec!["controller".into(), "host".into()] };
        let remote = ChainHop { name: "peer".into(), ids: vec!["remote".into()] };
        let active = |is_probe| controlled(vec![controller(1, is_probe, vec![remote.clone()])]);
        let expected = vec![remote.clone(), local.clone()];
        assert_eq!(extend_control_chain(&active(false), local.clone()), expected);
        assert_eq!(extend_control_chain(&HostStatus::Off, local.clone()), vec![local.clone()]);
        assert_eq!(extend_control_chain(&active(true), local.clone()), vec![local]);
    }

    #[test]
    fn outgoing_chain_covers_every_controller() {
        let hop = |id: &str| ChainHop { name: id.into(), ids: vec![id.into()] };
        let host = controlled(vec![
            controller(1, false, vec![hop("a")]),
            controller(2, false, vec![hop("b"), hop("c")]),
            controller(3, false, vec![hop("a"), hop("d")]),
        ]);
        let chain = extend_control_chain(&host, hop("me"));
        let ids: Vec<_> = chain.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(ids[ids.len() - 3..], ["b", "c", "me"]);
        assert_eq!(ids.len(), 5);
        for id in ["a", "b", "c", "d"] {
            assert!(stream_proto::find_loop(&chain, id, id).is_some());
        }
        // 上游再多也不会超过协议允许的长度而被对方整个拒掉
        let many = controlled((0..4).map(|n| controller(n, false, (0..8).map(|i| hop(&format!("{n}-{i}"))).collect())).collect());
        let chain = extend_control_chain(&many, hop("me"));
        assert_eq!(chain.len(), stream_proto::chain::MAX_CHAIN_HOPS);
        assert_eq!(chain.last().unwrap().name, "me");
        // 单独一条上游就到上限：去掉最远的一台，给本机留位置
        for hops in [15, 16] {
            let upstream: Vec<_> = (0..hops).map(|i| hop(&i.to_string())).collect();
            let chain = extend_control_chain(&controlled(vec![controller(1, false, upstream.clone())]), hop("me"));
            assert!(stream_proto::chain::check_chain(&chain).is_ok(), "{hops}");
            assert_eq!(chain[..15], upstream[hops - 15..]);
            assert_eq!(chain[15].name, "me");
        }
    }
}

/// 等旧循环退出（它退出前已显式关掉端点，端口随之释放），最多等 [`HOST_EXIT_WAIT`]。
#[cfg(any(target_os = "windows", target_os = "macos"))]
async fn wait_host_exit(exit: crate::host::HostExit) {
    if tokio::time::timeout(HOST_EXIT_WAIT, exit.clone().wait()).await.is_err() {
        diag::warn!("host: previous loop still stopping after {HOST_EXIT_WAIT:?}, waiting for port release");
        exit.wait().await;
    }
}

/// 给一个被控循环的 hooks 套上代际号：循环被停掉（或换了新的）以后，它的状态回调不再算数。
#[cfg(any(target_os = "windows", target_os = "macos"))]
struct GenHooks<H> {
    inner: Arc<H>,
    slot: std::sync::Weak<HostSlot>,
    generation: u64,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl<H: crate::host::HostHooks> crate::host::HostHooks for GenHooks<H> {
    #[cfg(target_os = "macos")]
    fn mac_share_audio(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.inner.mac_share_audio()
    }

    fn video_restart_at(&self) -> Option<Instant> {
        self.inner.video_restart_at()
    }

    fn request_video_restart(&self) -> bool {
        let Some(slot) = self.slot.upgrade() else { return false };
        // 和状态回调一样，持锁核对代际并通知，防止旧会话重启了新循环。
        let g = slot.inner.lock();
        g.generation == self.generation && self.inner.request_video_restart()
    }

    fn store(&self) -> &Store {
        self.inner.store()
    }
    fn local_name(&self) -> String {
        self.inner.local_name()
    }
    fn config(&self) -> crate::state::HostConfig {
        self.inner.config()
    }
    fn set_status(&self, status: HostStatus) {
        let Some(slot) = self.slot.upgrade() else { return };
        // 拿着锁转发：免得刚核对完代际号就被停掉重起，旧状态又盖到新循环上
        let mut g = slot.inner.lock();
        if g.generation != self.generation {
            diag::log!("host: ignoring status from a stopped host loop: {status:?}");
            return;
        }
        if matches!(status, HostStatus::Off | HostStatus::Error(_)) {
            // 循环自己结束了（出错）：清掉句柄，下次打开“允许被控”时能重新启动
            if let Some(r) = g.running.take() {
                g.stopping = r.handle.as_ref().map(|h| h.exit_waiter());
            }
        }
        self.inner.set_status(status);
    }
    fn temp_code(&self) -> ShortCode {
        self.inner.temp_code()
    }
    fn rotate_temp_code(&self) {
        self.inner.rotate_temp_code()
    }
    fn temp_code_changed(&self) -> Arc<Notify> {
        self.inner.temp_code_changed()
    }
    fn unattended_check(&self) -> Result<(), String> {
        self.inner.unattended_check()
    }
    fn lan_enabled(&self) -> bool {
        self.inner.lan_enabled()
    }
    fn temp_enabled(&self) -> bool {
        self.inner.temp_enabled()
    }
    fn discovery_enabled(&self) -> bool {
        self.inner.discovery_enabled()
    }
    fn may_accept(&self) -> Result<(), String> {
        self.inner.may_accept()
    }
    fn unpaired_may_stay(&self) -> bool {
        self.inner.unpaired_may_stay()
    }
    fn may_transfer_files(&self) -> Result<(), String> {
        self.inner.may_transfer_files()
    }
    fn ask_allow(&self, name: String) -> crate::host::BoxFuture<bool> {
        self.inner.ask_allow(name)
    }
    fn signal_endpoint(&self) -> crate::host::BoxFuture<Result<peerlink::tunnel::Endpoint>> {
        self.inner.signal_endpoint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    fn only_retry_restarting_paired_hosts_once_per_cooldown() {
        use stream_proto::VideoFailure::{Restarting, Unavailable};
        assert!(should_retry_video(Some(Restarting), true, None));
        assert!(!should_retry_video(Some(Restarting), false, None));
        assert!(!should_retry_video(Some(Unavailable), true, None));
        assert!(!should_retry_video(None, true, None));
        assert!(!should_retry_video(Some(Restarting), true, Some(Instant::now())));
        let old = Instant::now().checked_sub(crate::host::VIDEO_RESTART_COOLDOWN);
        assert!(should_retry_video(Some(Restarting), true, old));
    }

    #[test]
    fn address_input_is_normalized_and_validated() {
        assert_eq!(normalize_addr_input(" 192。168。1。10 "), "192.168.1.10");
        assert_eq!(normalize_addr_input("１９２.168.1.10：50680"), "192.168.1.10:50680");
        assert!(parse_addr(&normalize_addr_input("127。0。0。1"), DEFAULT_HOST_PORT).is_ok());
        assert_eq!(parse_addr("192.168.1.10", DEFAULT_HOST_PORT).unwrap().port(), DEFAULT_HOST_PORT);
        assert_eq!(parse_addr("192.168.1.10:1234", DEFAULT_HOST_PORT).unwrap().port(), 1234);
        assert!(parse_addr("not-an-address", DEFAULT_HOST_PORT).is_err());
    }

    /// 从界面发起连接要能走到出画面。2026-12-24 打包后才发现：建立会话前把快照锁了两次，窗口停在
    /// “建立画面”、整个界面无响应，而命令行的连接不走这段代码，其他测试都没碰到。
    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "会开窗口；要先编好程序并设置 GGYC_EXE"]
    fn gui_session_reaches_video() {
        struct Host(std::process::Child);
        impl Drop for Host {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        /// 自己建的临时目录，不受环境变量影响。日志还开着，删不掉的留给系统清理
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let exe = std::env::var_os("GGYC_EXE").expect("GGYC_EXE not set");
        // 目录必须是自己新建的，已经存在就失败，免得结束时删掉别人的文件
        let home = std::env::temp_dir()
            .join(format!("ggyc-gui-test-{}-{}", std::process::id(), crate::state::now_unix_secs()));
        std::fs::create_dir(&home).unwrap();
        let _scratch = Scratch(home.clone());
        // 和程序入口一样先指好插件目录，否则找不到解码器
        // SAFETY: 这时还没用过 GStreamer，也没起别的线程
        unsafe { media_win::prepare_gstreamer_env() };
        std::fs::write(home.join("ui-state.json"), r#"{"settings":{"allow_host":false,"prevent_sleep":false}}"#).unwrap();
        let log = diag::init(&home.join("logs"), "test").unwrap();
        let addr = "127.0.0.1:50987";
        let _host = Host(
            std::process::Command::new(exe)
                .args(["host", "--source", "test", "--no-p2p", "--allow-unpaired-lan", "--bind", addr])
                .env("GGYC_HOME", home.join("host"))
                .env("GGYC_MACHINE_HOME", home.join("machine"))
                .spawn()
                .unwrap(),
        );
        let backend = Backend::with(Store::at(home.clone()).unwrap(), false).unwrap();
        assert!(backend.agent.lock().is_none() && !backend.snapshot().service_mode, "测试不能连真正的系统服务");
        std::thread::sleep(Duration::from_secs(3));
        backend.connect_lan(addr.into(), ConnectionPreset { audio: false, ..Default::default() }, false);
        let deadline = Instant::now() + Duration::from_secs(25);
        let playing = |text: &str| {
            text.lines()
                .filter_map(|l| l.split("stats decode_fps=").nth(1)?.split(' ').next()?.parse::<f64>().ok())
                .filter(|&fps| fps > 10.0)
                .count() >= 3
        };
        while !playing(&std::fs::read_to_string(&log).unwrap_or_default()) {
            assert!(backend.snap.try_lock_for(Duration::from_secs(3)).is_some(), "快照锁一直没放开，界面会无响应");
            assert!(Instant::now() < deadline, "没有出画面");
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(backend.snapshot().active_sessions.len(), 1);
    }
}
