//! 桌面界面后台调度层：托管 Tokio 运行时、Windows 主机端服务、设备在线探测、配对、诊断与远程会话生命周期。

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::Ordering,
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use peerlink::{Device, Event, Sink, Store, code::ShortCode};
use stream_client::{ClientOptions, run_client_session};
use stream_proto::{Codec, MonitorInfo, connect_lan, stream_transport_config};
use tokio::sync::Notify;

use crate::{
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceOnline {
    Unknown,
    Checking,
    Online,
    Offline,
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
        peer: String,
        since_unix: u64,
        lan_addr: String,
        /// 控制方带来的控制链（它的上游加上它自己）；本机再往外连时接在它后面传下去，用来发现回环
        #[serde(default)]
        chain: Vec<stream_proto::ChainHop>,
    },
    Unavailable(String),
    Error(String),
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
    pub punch: peerlink::punch::PunchReport,
}

/// 一次网络测试。只在内存里，关掉报表就丢掉，不保存，也不用于任何功能。
#[derive(Debug, Clone)]
pub struct LinkTestState {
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

#[derive(Debug, Clone)]
pub struct BackendSnapshot {
    /// 装了系统服务：被控端在服务的代理进程里跑，这里只显示它的状态、把设置发给它
    pub service_mode: bool,
    /// 装了系统服务时，服务最近一次报来的被控状态（兼容被控端的会话结束后恢复显示它）
    pub agent_host_status: HostStatus,
    pub local_name: String,
    pub local_device_id: String,
    pub is_elevated: bool,
    pub encoder_label: String,
    pub monitors: Vec<MonitorInfo>,
    pub host_status: HostStatus,
    pub devices: Vec<Device>,
    pub online_map: HashMap<String, DeviceOnline>,
    pub doctor: DoctorStatus,
    pub pair_listen: PairListenStatus,
    pub pair_join: PairJoinStatus,
    pub active_session: Option<String>,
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
    /// 正在查找局域网主机。
    pub lan_scanning: bool,
    /// 至少查找完成过一次（区分“还没找”和“找了没有”）。
    pub lan_scanned: bool,
    /// 正在进行或刚做完的网络测试（报表关掉后为 None）
    pub link_test: Option<LinkTestState>,
}

impl BackendSnapshot {
    /// 本机页上显示的临时连接码：装了系统服务时是服务的码，否则是界面自己的。
    pub fn shown_temp_code(&self) -> Option<&TempCodeState> {
        if self.service_mode { self.service_temp_code.as_ref() } else { self.ui_state.temp_code.as_ref() }
    }
}

pub struct Backend {
    rt: Arc<tokio::runtime::Runtime>,
    store: Store,
    snap: Arc<Mutex<BackendSnapshot>>,
    /// 界面进程里的被控循环（没装服务时的被控端，或装了服务后的兼容被控端）
    #[cfg(target_os = "windows")]
    host: Arc<HostSlot>,
    /// 兼容被控端正被人连着（和服务那边的会话互斥用）
    #[cfg(target_os = "windows")]
    legacy_busy: std::sync::atomic::AtomicBool,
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

impl Backend {
    pub fn new() -> Result<Arc<Self>> {
        let rt = Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("启动后台异步运行时失败")?,
        );
        let store = Store::open()?;
        let local_device_id = store.secret_key()?.public().to_string();
        let local_name = peerlink::host_name();
        let devices = store.devices().unwrap_or_default();
        let mut ui_state = UiState::load(store.dir());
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
        #[cfg(not(target_os = "windows"))]
        let (is_elevated, monitors, encoder_label) = (
            false,
            Vec::new(),
            "当前平台仅作为控制端运行".to_string(),
        );

        #[cfg(target_os = "windows")]
        let service_mode = crate::service::installed();
        #[cfg(not(target_os = "windows"))]
        let service_mode = false;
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
            agent_host_status: HostStatus::Starting,
            local_name,
            local_device_id,
            is_elevated,
            encoder_label,
            monitors,
            host_status: if cfg!(target_os = "windows") {
                HostStatus::Off
            } else {
                HostStatus::Unavailable("当前版本仅 Windows 支持作为主机被控".into())
            },
            devices,
            online_map: HashMap::new(),
            doctor: DoctorStatus::Idle,
            pair_listen: PairListenStatus::Idle,
            pair_join: PairJoinStatus::Idle,
            active_session: None,
            ui_state,
            service_temp_code: None,
            logs_dir,
            banner_message: None,
            open_diagnostics_flag: false,
            newly_paired_device: None,
            lan_found: Vec::new(),
            lan_scanning: false,
            lan_scanned: false,
            link_test: None,
        };

        let temp_code_changed = Arc::new(Notify::new());
        let backend = Arc::new(Self {
            rt,
            store,
            snap: Arc::new(Mutex::new(snap)),
            #[cfg(target_os = "windows")]
            host: HostSlot::new(),
            #[cfg(target_os = "windows")]
            #[cfg(target_os = "windows")]
            legacy_busy: std::sync::atomic::AtomicBool::new(false),
            #[cfg(target_os = "windows")]
            agent: Mutex::new(None),
            temp_code_changed,
            pair_listen_task: Arc::new(Mutex::new(None)),
            link_test_task: Mutex::new(None),
            link_test_gen: std::sync::atomic::AtomicU64::new(0),
            prompts: Mutex::new(Vec::new()),
            #[cfg(target_os = "windows")]
            agent_ask: Mutex::new(None),
            signal: Arc::new(tokio::sync::Mutex::new(None)),
            version: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        });

        #[cfg(target_os = "windows")]
        if service_mode {
            backend.connect_agent();
        }
        // 启动时若开启了“允许被控”，自动拉起主机监听（装了系统服务时由服务负责，
        // 只有还没重新配对的设备要用旧身份连时才在界面里另起一个，见 needs_legacy_host）
        if cfg!(target_os = "windows") && backend.snapshot().ui_state.settings.allow_host {
            backend.start_host();
        }
        // 启动后异步刷新一次已配对设备在线状态
        backend.probe_online_all();
        Ok(backend)
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> BackendSnapshot {
        self.snap.lock().unwrap().clone()
    }

    pub fn take_open_diagnostics_flag(&self) -> bool {
        let mut s = self.snap.lock().unwrap();
        std::mem::take(&mut s.open_diagnostics_flag)
    }

    pub fn take_newly_paired_device(&self) -> Option<String> {
        let mut s = self.snap.lock().unwrap();
        s.newly_paired_device.take()
    }

    pub fn clear_banner(&self) {
        self.snap.lock().unwrap().banner_message = None;
        self.bump();
    }

    pub fn set_banner(&self, msg: impl Into<String>) {
        self.snap.lock().unwrap().banner_message = Some(msg.into());
        self.bump();
    }

    /// 显示一条只是告知一下的提示（比如“现在不能这么做”），[`FLASH_BANNER_SECS`] 秒后自动消失。
    /// 到时候提示已经换成别的了就不动它。
    /// 弹窗问本机用户（主窗口所在的屏幕上，和主界面同风格的置顶小窗）。用户选了返回 true / false；
    /// 弹窗没能打开也按 false 处理。丢掉返回的 future（不等了）时弹窗自己关掉。
    pub fn ask_user(&self, kind: crate::prompt::PromptKind) -> impl std::future::Future<Output = bool> + use<> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        self.prompts.lock().unwrap().push(crate::prompt::PromptRequest { kind, reply });
        self.bump();
        async move { rx.await.unwrap_or(false) }
    }

    /// 主窗口取走排队的询问去弹窗。
    pub fn take_prompts(&self) -> Vec<crate::prompt::PromptRequest> {
        std::mem::take(&mut *self.prompts.lock().unwrap())
    }

    pub fn flash_banner(self: &Arc<Self>, msg: impl Into<String>) {
        let msg = msg.into();
        self.set_banner(msg.clone());
        let this = self.clone();
        self.rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(FLASH_BANNER_SECS)).await;
            let cleared = {
                let mut s = this.snap.lock().unwrap();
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
        let mut s = self.snap.lock().unwrap();
        f(&mut s.ui_state);
        if let Err(err) = s.ui_state.save(self.store.dir()) {
            diag::warn!("gui: saving UI state failed: {err:#}");
        }
        drop(s);
        self.bump();
    }

    pub fn update_settings(self: &Arc<Self>, f: impl FnOnce(&mut AppSettings)) {
        let (old_allow, new_allow, old_mon, new_mon, auto_start, prevent_sleep) = {
            let mut s = self.snap.lock().unwrap();
            let old_allow = s.ui_state.settings.allow_host;
            let old_mon = s.ui_state.settings.host_monitor;
            f(&mut s.ui_state.settings);
            let st = &s.ui_state.settings;
            let res = (
                old_allow,
                st.allow_host,
                old_mon,
                st.host_monitor,
                st.auto_start,
                st.prevent_sleep,
            );
            let _ = s.ui_state.save(self.store.dir());
            res
        };
        platform::set_prevent_sleep(prevent_sleep);
        if let Err(err) = platform::set_auto_start(auto_start) {
            self.set_banner(format!("更新开机自启失败：{err:#}"));
        }
        #[cfg(target_os = "windows")]
        if self.send_agent_config() {
            self.sync_legacy_host();
            self.bump();
            return;
        }
        if cfg!(target_os = "windows") {
            if !old_allow && new_allow {
                self.start_host();
            } else if old_allow && !new_allow {
                self.stop_host();
            } else if new_allow && old_mon != new_mon {
                self.stop_host();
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
            let s = self.snap.lock().unwrap();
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
            && let Some(link) = self.agent.lock().unwrap().as_ref()
        {
            link.send(crate::agent::ToAgent::UpsertDevices { devices: devices.clone() });
        }
        self.snap.lock().unwrap().devices = devices;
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
        let removed = self.store.remove_device(id_str)?;
        // 记下来：服务这次没连上的话，下次连上时补发删除
        self.mutate_ui_state(|u| {
            u.device_meta.remove(&removed.id.to_string());
            u.remember_unpaired(&removed);
        });
        #[cfg(target_os = "windows")]
        if let Some(link) = self.agent.lock().unwrap().as_ref() {
            let ids = std::iter::once(removed.id).chain(removed.controller_id).collect();
            link.send(crate::agent::ToAgent::RemoveDevices { ids });
        }
        self.refresh_devices();
        Ok(removed)
    }

    pub fn refresh_monitors(&self) {
        #[cfg(target_os = "windows")]
        {
            let mons = media_win::enumerate_monitors();
            self.snap.lock().unwrap().monitors = mons;
            self.bump();
        }
    }

    /// 轻量探测所有已配对设备在线状态。
    pub fn probe_online_all(self: &Arc<Self>) {
        let devices = self.store.devices().unwrap_or_default();
        if devices.is_empty() {
            return;
        }
        {
            let mut s = self.snap.lock().unwrap();
            for d in &devices {
                s.online_map
                    .entry(d.id.to_string())
                    .or_insert(DeviceOnline::Checking);
            }
        }
        self.bump();

        let this = self.clone();
        self.rt.spawn(async move {
            let Ok(ep) = signal_endpoint(&this.signal, &this.store).await else {
                return;
            };
            let ep = Arc::new(ep);
            let mut handles = Vec::new();
            for dev in devices {
                let ep_c = ep.clone();
                let this_c = this.clone();
                handles.push(tokio::spawn(async move {
                    let online = peerlink::tunnel::probe_online(&ep_c, dev.id).await;
                    this_c.snap.lock().unwrap().online_map.insert(
                        dev.id.to_string(),
                        if online {
                            DeviceOnline::Online
                        } else {
                            DeviceOnline::Offline
                        },
                    );
                    this_c.bump();
                }));
            }
            for h in handles {
                let _ = h.await;
            }
        });
    }

    // ─── 局域网自动发现 ─────────────────────────────────────────────────────

    /// 广播查找局域网里开着主机的机器，约 1.5 秒后更新结果。正在找时再调用不重复发起。
    pub fn scan_lan(self: &Arc<Self>) {
        {
            let mut s = self.snap.lock().unwrap();
            if s.lan_scanning {
                return;
            }
            s.lan_scanning = true;
        }
        self.bump();
        let this = self.clone();
        self.rt.spawn(async move {
            let found = stream_proto::discovery::discover(Duration::from_millis(1500)).await;
            let mut s = this.snap.lock().unwrap();
            match found {
                Ok(found) => s.lan_found = found,
                Err(err) => diag::warn!("gui: LAN scan failed: {err:#}"),
            }
            s.lan_scanning = false;
            s.lan_scanned = true;
            drop(s);
            this.bump();
        });
    }

    // ─── 网络诊断 ───────────────────────────────────────────────────────────

    pub fn run_doctor(self: &Arc<Self>) {
        {
            let mut s = self.snap.lock().unwrap();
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
            let mut s = this.snap.lock().unwrap();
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
        let s = self.snap.lock().unwrap();
        let mut ids = vec![s.local_device_id.clone()];
        if let Ok(key) = self.store.secret_key() {
            ids.push(key.public().to_string());
        }
        if let Some(id) = crate::machine_host_id() {
            ids.push(id.to_string());
        }
        ids.sort();
        ids.dedup();
        stream_proto::ChainHop { name: s.local_name.clone(), ids }
    }

    /// 系统不支持把 GGYC 自己播放的声音排除在采集之外（Windows 10 2004 之前）、而本机又正被别人控制时，
    /// 本机这次连出去的会话不播放声音：不然播出来的声音会被本机的被控端采进去传回去，形成回声。
    #[cfg(target_os = "windows")]
    fn mute_to_avoid_echo(self: &Arc<Self>) -> bool {
        static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *SUPPORTED.get_or_init(media_win::audio::process_loopback_supported) {
            return false;
        }
        let controlled = {
            let s = self.snap.lock().unwrap();
            [&s.host_status, &s.agent_host_status].into_iter().any(|st| matches!(st, HostStatus::Controlled { .. }))
        };
        if controlled {
            diag::warn!("gui: process loopback unsupported and this PC is being controlled, session audio muted");
            self.flash_banner("本机正被远程控制，这台电脑的系统版本没法排除回声，这次连接先不播放声音");
        }
        controlled
    }

    /// 往外连时带给对方的控制链：正在控制本机的那一串设备（界面里的被控端或系统服务报来的），再加上本机。
    fn outgoing_chain(&self) -> Vec<stream_proto::ChainHop> {
        let mut chain = {
            let s = self.snap.lock().unwrap();
            [&s.host_status, &s.agent_host_status]
                .into_iter()
                .find_map(|st| match st {
                    HostStatus::Controlled { chain, .. } => Some(chain.clone()),
                    _ => None,
                })
                .unwrap_or_default()
        };
        chain.push(self.self_hop());
        chain
    }

    // ─── 网络测试 ───────────────────────────────────────────────────────────

    /// 对一台已配对设备做一次完整的网络测试：和正式连接一样经信令打洞建立直连通道，
    /// 再测延迟、下行、上行。结果只放在快照里给界面展示，不保存。
    pub fn start_link_test(self: &Arc<Self>, device: Device) {
        {
            let mut s = self.snap.lock().unwrap();
            if s.active_session.is_some() {
                drop(s);
                self.flash_banner("正在远程连接中，网络测试会和画面抢带宽，请先关闭会话窗口");
                return;
            }
            if s.link_test.as_ref().is_some_and(|t| t.outcome == LinkTestOutcome::Running) {
                return;
            }
            s.link_test = Some(LinkTestState {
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

        let generation = self.link_test_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = tokio_util::sync::CancellationToken::new();
        if let Some((_, old)) = self.link_test_task.lock().unwrap().replace((generation, cancel.clone())) {
            old.cancel();
        }
        let this = self.clone();
        self.rt.spawn(async move {
            let outcome = this.run_link_test(generation, &device, &cancel).await;
            diag::log!("gui: network test with {} ended: {outcome:?}", device.name);
            this.update_link_test(generation, |t| {
                t.outcome = outcome;
                t.stage.clear();
            });
            let mut task = this.link_test_task.lock().unwrap();
            if task.as_ref().is_some_and(|(g, _)| *g == generation) {
                *task = None;
            }
        });
    }

    /// 取消正在进行的网络测试；已经测完的项目留着展示。
    pub fn cancel_link_test(&self) {
        if let Some((_, cancel)) = self.link_test_task.lock().unwrap().as_ref() {
            cancel.cancel();
        }
    }

    /// 关掉报表：还在测就先取消，结果直接丢掉。
    pub fn close_link_test(&self) {
        if let Some((_, cancel)) = self.link_test_task.lock().unwrap().take() {
            cancel.cancel();
        }
        self.snap.lock().unwrap().link_test = None;
        self.bump();
    }

    /// 只更新编号对得上的那次测试（报表关掉或重新开始后，旧测试的进度不再写进来）。
    fn update_link_test(&self, generation: u64, f: impl FnOnce(&mut LinkTestState)) {
        if self.link_test_gen.load(Ordering::Relaxed) != generation {
            return;
        }
        let mut s = self.snap.lock().unwrap();
        let Some(test) = s.link_test.as_mut() else { return };
        f(test);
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

        // 1. 建立直连通道：和正式连接同一条路（信令找人 → 多轮打洞），同样的 QUIC 传输参数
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
        let connect = async {
            let endpoint = signal_endpoint(&self.signal, &self.store).await?;
            peerlink::tunnel::connect(&endpoint, &self.store, &device.id.to_string(), stream_transport_config(), &sink).await
        };
        let (tunnel, punch) = tokio::select! {
            _ = cancel.cancelled() => return Ok(LinkTestOutcome::Cancelled),
            res = connect => match res {
                Ok((_, tunnel, punch)) => (tunnel, punch),
                Err(err) => return Ok(LinkTestOutcome::Failed(format!("{err:#}"))),
            },
        };
        let peer_addr = tunnel.peer_addr();
        let route = LinkTestRoute {
            route: stream_client::RouteKind::from_ip(peer_addr.ip()),
            peer_addr,
            punch_rounds: rounds.load(Ordering::Relaxed).max(1),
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
                            if stream_proto::host_ended_on_purpose(&close.reason) =>
                        {
                            "对方结束了测试（可能关掉了被控，或正在被别人控制）".to_string()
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
        self.cancel_pair_listen();
        // 配对码用的是由码推出的临时身份，和主机的设备端点不冲突，主机不用暂停
        self.snap.lock().unwrap().pair_listen = PairListenStatus::Starting;
        self.bump();

        let this = self.clone();
        let handle = self.rt.spawn(async move {
            let name = peerlink::host_name();
            let this_sink = this.clone();
            // 信令离线的提示可能先于配对码到（旧版 peerlink 就是这个顺序），先记着，等进入“等待”时补上
            let offline_pending = std::sync::atomic::AtomicBool::new(false);
            let sink: Sink = Arc::new(move |ev| match ev {
                Event::PairCode { code, expires_in_secs } => {
                    let note = offline_pending.swap(false, Ordering::Relaxed).then(|| OFFLINE_NOTE.to_string());
                    this_sink.snap.lock().unwrap().pair_listen = PairListenStatus::Waiting {
                        code,
                        note,
                        expires_at: Instant::now() + Duration::from_secs(expires_in_secs),
                    };
                    this_sink.bump();
                }
                Event::SignalingOffline => {
                    match &mut this_sink.snap.lock().unwrap().pair_listen {
                        PairListenStatus::Waiting { note, .. } => *note = Some(OFFLINE_NOTE.into()),
                        _ => offline_pending.store(true, Ordering::Relaxed),
                    }
                    this_sink.bump();
                }
                Event::PairRejected { failures, max } => {
                    if let PairListenStatus::Waiting { note, .. } =
                        &mut this_sink.snap.lock().unwrap().pair_listen
                    {
                        *note = Some(format!("收到一次口令错误的请求（{failures}/{max}）"));
                    }
                    this_sink.bump();
                }
                Event::PairError { error } => {
                    if let PairListenStatus::Waiting { note, .. } =
                        &mut this_sink.snap.lock().unwrap().pair_listen
                    {
                        *note = Some(format!("配对请求出错：{error}"));
                    }
                    this_sink.bump();
                }
                _ => {}
            });

            match peerlink::pair::listen(&this.store, crate::machine_host_id(), &name, &sink).await {
                Ok(saved) => {
                    this.refresh_devices();
                    let mut s = this.snap.lock().unwrap();
                    s.pair_listen = PairListenStatus::Succeeded(saved.clone());
                    s.newly_paired_device = Some(saved);
                    drop(s);
                    this.bump();
                    this.probe_online_all();
                }
                Err(err) => {
                    this.snap.lock().unwrap().pair_listen =
                        PairListenStatus::Error(format!("{err:#}"));
                    this.bump();
                }
            }
        });
        *self.pair_listen_task.lock().unwrap() = Some(handle);
    }

    pub fn cancel_pair_listen(self: &Arc<Self>) {
        // 中止任务时临时身份的端点随之释放，配对码立即失效
        if let Some(h) = self.pair_listen_task.lock().unwrap().take() {
            h.abort();
        }
        self.snap.lock().unwrap().pair_listen = PairListenStatus::Idle;
        self.bump();
    }

    pub fn start_pair_join(self: &Arc<Self>, code: String) {
        let trimmed = code.trim().to_string();
        if trimmed.is_empty() {
            self.snap.lock().unwrap().pair_join = PairJoinStatus::Error("请输入对方显示的配对码".into());
            self.bump();
            return;
        }
        self.snap.lock().unwrap().pair_join = PairJoinStatus::Joining;
        self.bump();
        let this = self.clone();
        self.rt.spawn(async move {
            let name = peerlink::host_name();
            let res = match signal_endpoint(&this.signal, &this.store).await {
                Ok(ep) => peerlink::pair::join_with(&ep, &this.store, crate::machine_host_id(), &trimmed, &name).await,
                Err(err) => Err(err),
            };
            match res {
                Ok(saved) => {
                    this.refresh_devices();
                    let mut s = this.snap.lock().unwrap();
                    s.pair_join = PairJoinStatus::Succeeded(saved.clone());
                    s.newly_paired_device = Some(saved);
                    drop(s);
                    this.bump();
                    this.probe_online_all();
                }
                Err(err) => {
                    this.snap.lock().unwrap().pair_join =
                        PairJoinStatus::Error(format!("{err:#}"));
                    this.bump();
                }
            }
        });
    }

    pub fn reset_pair_join(&self) {
        self.snap.lock().unwrap().pair_join = PairJoinStatus::Idle;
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
                let (config, unpaired) = {
                    let s = b.snap.lock().unwrap();
                    (s.ui_state.settings.host_config(), s.ui_state.unpaired_ids.clone())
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
                if unpaired.iter().any(|id| is_paired(id)) {
                    b.mutate_ui_state(|u| u.forget_unpaired(&devices));
                }
                let ids: Vec<peerlink::EndpointId> =
                    unpaired.iter().filter(|id| !is_paired(id)).filter_map(|id| id.parse().ok()).collect();
                if !devices.is_empty() {
                    cmds.push(crate::agent::ToAgent::UpsertDevices { devices });
                }
                if !ids.is_empty() {
                    cmds.push(crate::agent::ToAgent::RemoveDevices { ids });
                }
                cmds
            }
        };
        // 补发的删除送达服务后就忘掉这些记录：否则换个 Windows 账号重新配对上的同一台设备，
        // 每次这边打开界面都会被再删一次
        let on_delivered = {
            let weak = weak.clone();
            move |cmd: &crate::agent::ToAgent| {
                if let crate::agent::ToAgent::RemoveDevices { ids } = cmd
                    && let Some(b) = weak.upgrade()
                {
                    let sent: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
                    let pending = b.snap.lock().unwrap().ui_state.unpaired_ids.iter().any(|id| sent.contains(id));
                    if pending {
                        b.mutate_ui_state(|u| u.unpaired_ids.retain(|id| !sent.contains(id)));
                    }
                }
            }
        };
        let on_status = move |st: Option<crate::agent::AgentStatus>| {
            let Some(b) = weak.upgrade() else { return };
            b.sync_agent_ask(st.as_ref().and_then(|st| st.asks.first().cloned()));
            let mut kick_agent = false;
            {
                let mut s = b.snap.lock().unwrap();
                match st {
                    Some(st) => {
                        let agent_now_controlled = matches!(st.host, HostStatus::Controlled { .. });
                        // 服务那边刚有人连进来，而兼容被控端已经有人连着：一次只服务一个，后来的断掉
                        kick_agent = agent_now_controlled
                            && !matches!(s.agent_host_status, HostStatus::Controlled { .. })
                            && b.legacy_busy.load(Ordering::Relaxed);
                        s.agent_host_status = st.host.clone();
                        if show_agent_status(kick_agent, agent_now_controlled, b.legacy_busy.load(Ordering::Relaxed)) {
                            s.host_status = st.host;
                        }
                        s.local_device_id = st.host_id;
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
                        s.host_status = s.agent_host_status.clone();
                    }
                }
            }
            if kick_agent {
                diag::warn!("gui: legacy host is busy, disconnecting the session that just came in through the service");
                if let Some(link) = b.agent.lock().unwrap().as_ref() {
                    link.send(crate::agent::ToAgent::Disconnect);
                }
            }
            b.bump();
        };
        let link = crate::agent::AgentLink::start(self.rt.handle(), on_connect, on_status, on_delivered);
        *self.agent.lock().unwrap() = Some(link);
    }

    /// 系统服务请界面帮忙问的临时连接请求：新的就弹窗问（答案发回服务），服务那边不问了就关掉弹窗。
    #[cfg(target_os = "windows")]
    fn sync_agent_ask(self: &Arc<Self>, want: Option<crate::agent::AgentAsk>) {
        let mut cur = self.agent_ask.lock().unwrap();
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
            self.ask_user(crate::prompt::PromptKind::AllowIncoming { peer: ask.peer, timeout_secs: ask.timeout_secs });
        let weak = Arc::downgrade(self);
        let task = self.rt.spawn(async move {
            let allow = asked.await;
            if let Some(b) = weak.upgrade()
                && let Some(link) = b.agent.lock().unwrap().as_ref()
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
        let s = self.snap.lock().unwrap();
        if !s.service_mode {
            return false;
        }
        let Some(host) = crate::machine_host_id() else { return false };
        s.devices.iter().any(|d| d.known_host_id != Some(host))
    }

    /// 装了系统服务时按 [`Self::needs_legacy_host`] 起停界面里的兼容被控端。
    #[cfg(target_os = "windows")]
    fn sync_legacy_host(self: &Arc<Self>) {
        if !self.snap.lock().unwrap().service_mode {
            return;
        }
        let want = self.snap.lock().unwrap().ui_state.settings.allow_host && self.needs_legacy_host();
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
        let Some(link) = self.agent.lock().unwrap().clone() else { return false };
        let config = self.snap.lock().unwrap().ui_state.settings.host_config();
        link.send(crate::agent::ToAgent::Config { config });
        true
    }

    // ─── 本机主机端服务（Windows） ──────────────────────────────────────────

    #[cfg(target_os = "windows")]
    pub fn start_host(self: &Arc<Self>) {
        if self.agent.lock().unwrap().is_some() && !self.needs_legacy_host() {
            return;
        }
        // 上一个循环还没退出完时，HostSlot 会先等它退出（让出端口）再起新的
        self.host.start(self.rt.handle(), Arc::new(GuiHost(self.clone())));
    }

    #[cfg(not(target_os = "windows"))]
    pub fn start_host(self: &Arc<Self>) {}

    pub fn stop_host(&self) {
        #[cfg(target_os = "windows")]
        {
            self.host.stop();
            self.legacy_busy.store(false, Ordering::Relaxed);
        }
        if cfg!(target_os = "windows") && !self.snap.lock().unwrap().service_mode {
            self.snap.lock().unwrap().host_status = HostStatus::Off;
            self.bump();
        }
    }

    /// 当前的临时连接码，没有或到期就先换一个新的。
    fn current_temp_code(&self) -> ShortCode {
        let mut s = self.snap.lock().unwrap();
        let (code, fresh) = s.ui_state.ensure_temp_code();
        if fresh {
            if let Err(err) = s.ui_state.save(self.store.dir()) {
                diag::warn!("gui: saving UI state failed: {err:#}");
            }
            drop(s);
            self.bump();
        }
        code
    }

    /// 手动换一个临时连接码，旧码立即失效。
    pub fn rotate_temp_code(&self) {
        #[cfg(target_os = "windows")]
        if let Some(link) = self.agent.lock().unwrap().as_ref() {
            link.send(crate::agent::ToAgent::RotateTempCode);
            return;
        }
        self.mutate_ui_state(|u| {
            u.rotate_temp_code();
        });
        self.temp_code_changed.notify_one();
    }

    pub fn disconnect_incoming_peer(&self) {
        #[cfg(target_os = "windows")]
        if let Some(link) = self.agent.lock().unwrap().as_ref() {
            link.send(crate::agent::ToAgent::Disconnect);
        }
        #[cfg(target_os = "windows")]
        self.host.disconnect_peer();
    }

    // ─── 发起远程连接（控制端会话窗口） ─────────────────────────────────────

    pub fn connect_device(self: &Arc<Self>, device: Device, control: bool) {
        let preset = self
            .snap
            .lock()
            .unwrap()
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
        if parse_addr(&trimmed, DEFAULT_HOST_PORT).is_err() {
            self.set_banner(format!(
                "“{trimmed}”不是有效的地址，请填 IP，例如 192.168.1.10 或 192.168.1.10:50680"
            ));
            return;
        }
        self.clear_banner();
        self.launch_session(ConnectTarget::Lan { addr: trimmed, name: None, device_id: None }, preset, control);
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
            ConnectTarget::Lan { addr: addr.to_string(), name: Some(host.name), device_id: Some(host.device_id) },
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

    #[cfg(target_os = "windows")]
    fn launch_session(
        self: &Arc<Self>,
        target: ConnectTarget,
        preset: ConnectionPreset,
        control: bool,
    ) {
        {
            let mut s = self.snap.lock().unwrap();
            if s.active_session.is_some() {
                drop(s);
                self.flash_banner("当前已有正在进行的远程会话，请先关闭当前会话窗口");
                return;
            }
            if s.link_test.as_ref().is_some_and(|t| t.outcome == LinkTestOutcome::Running) {
                drop(s);
                self.flash_banner("网络测试进行中，请等测试结束或取消后再连接");
                return;
            }
            s.active_session = Some(target.display_name());
        }
        self.bump();

        let this = self.clone();
        self.rt.spawn(async move {
            this.run_windows_gui_session(target, preset, control).await;
            this.snap.lock().unwrap().active_session = None;
            this.bump();
        });
    }

    #[cfg(not(target_os = "windows"))]
    fn launch_session(
        self: &Arc<Self>,
        _target: ConnectTarget,
        _preset: ConnectionPreset,
        _control: bool,
    ) {
        self.set_banner("当前平台的图形会话窗口请使用命令行 `ggyc connect` 启动");
    }

    #[cfg(target_os = "windows")]
    async fn run_windows_gui_session(
        self: &Arc<Self>,
        target: ConnectTarget,
        preset: ConnectionPreset,
        control: bool,
    ) {
        use media_win::{ConnectStep, SessionStage, SessionWindowEvent, WinSessionHandle};

        media_win::init_dpi_awareness();
        if let Err(err) = media_win::init_gstreamer_client() {
            self.set_banner(format!("初始化 GStreamer 失败：{err:#}"));
            return;
        }

        let display_name = target.display_name();
        let last_size = self.snap.lock().unwrap().ui_state.session_window_size;
        let mut handle = match WinSessionHandle::open(
            &display_name,
            control,
            preset.audio,
            SessionStage::Connecting {
                step: ConnectStep::Contacting,
                round: None,
                detail: "正在初始化直连通道…".into(),
            },
            last_size,
        ) {
            Ok(h) => Arc::new(Mutex::new(h)),
            Err(err) => {
                self.set_banner(format!("创建会话窗口失败：{err:#}"));
                return;
            }
        };
        // 已配对设备：会话里改的角标样子、分辨率、帧率、画质、声音偏移按设备记住
        let device_id = match &target {
            ConnectTarget::Device { id_str, .. } => Some(id_str.clone()),
            _ => None,
        };
        {
            let (enabled, center) = {
                let snap = self.snap.lock().unwrap();
                (snap.ui_state.settings.toolbar_handle, snap.ui_state.toolbar_handle_center)
            };
            let h = handle.lock().unwrap();
            h.set_toolbar_handle(enabled, center);
            // 小把手拖到哪，本机记住，之后所有会话都在那里
            let this = self.clone();
            h.on_toolbar_handle_moved(move |center| {
                this.mutate_ui_state(|u| u.toolbar_handle_center = Some(center));
            });
        }
        if let Some(id) = &device_id {
            let h = handle.lock().unwrap();
            if let Some(mode) = preset.stats_mode.as_deref().and_then(media_win::StatsMode::from_key) {
                h.set_initial_stats_mode(mode);
            }
            let this = self.clone();
            let id = id.clone();
            h.on_stats_mode_changed(move |mode| {
                this.remember_for_device(&id, |p| p.stats_mode = Some(mode.key().to_string()));
            });
        }
        let on_user_settings = device_id.clone().map(|id| {
            let this = self.clone();
            stream_client::UserSettingsCallback(Arc::new(move |s: stream_client::UserSettings| {
                diag::log!(
                    "gui: remembering for device: follow={} {}p{} {:?} audio_offset={}",
                    s.follow_host_resolution, s.height, s.fps, s.quality, s.audio_offset_ms
                );
                this.remember_for_device(&id, |p| {
                    p.follow_host_resolution = s.follow_host_resolution;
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
        // 用户确认过“是回环也照样连”（只对这个会话窗口有效）
        let mut allow_loop = false;
        'session_loop: loop {
            // 重连时用这台设备最新记住的设置（会话里可能刚改过）
            let preset = match &device_id {
                Some(id) => self.snap.lock().unwrap().ui_state.preset_for_device(id),
                None => preset.clone(),
            };
            let started_at = now_unix_secs();
            let began = Instant::now();
            let punch_rounds = Arc::new(std::sync::atomic::AtomicU32::new(0));

            let link_result = if let Some(link) = preconnected.take() {
                ConnectAttempt::Connected(link)
            } else {
                handle.lock().unwrap().set_connecting(
                    ConnectStep::Contacting,
                    None,
                    match &target {
                        ConnectTarget::Lan { addr, .. } => format!("正在连接局域网主机 {addr}…"),
                        ConnectTarget::Device { name, .. } => format!("正在通过信令联系 {name}…"),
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
                    handle.lock().unwrap().set_failed(reason, diagnostics);
                    match wait_failure_action(&handle).await {
                        FailureDecision::Retry => continue 'session_loop,
                        FailureDecision::OpenDiagnostics => {
                            self.snap.lock().unwrap().open_diagnostics_flag = true;
                            self.bump();
                            self.run_doctor();
                            break 'session_loop;
                        }
                        FailureDecision::Close => break 'session_loop,
                    }
                }
                ConnectAttempt::Connected(link) => {
                    let starting = match &link.notice {
                        Some(notice) => {
                            self.set_banner(notice.clone());
                            format!("{notice}。直连已建立，正在协商视频参数并启动画面…")
                        }
                        None => "直连已建立，正在协商视频参数并启动画面…".to_string(),
                    };
                    handle.lock().unwrap().set_connecting(ConnectStep::StartingStream, None, starting);
                    let sink_res = handle.lock().unwrap().attach_sink();
                    let sink = match sink_res {
                        Ok(s) => s,
                        Err(err) => {
                            link.close().await;
                            handle
                                .lock()
                                .unwrap()
                                .set_failed("初始化视频解码管线失败", format!("{err:#}"));
                            if matches!(wait_failure_action(&handle).await, FailureDecision::Retry) {
                                continue 'session_loop;
                            }
                            break 'session_loop;
                        }
                    };

                    let opts = ClientOptions {
                        desired_profile: preset.to_video_profile(),
                        desired_monitor: -1,
                        // Windows 端默认优先 HEVC（D3D11 H.264 会多压一帧）
                        preferred_codec: preset.codec.or(Some(Codec::Hevc)),
                        audio: preset.audio && !self.mute_to_avoid_echo(),
                        follow_host_resolution: preset.follow_host_resolution,
                        latency_mode: preset.latency_mode,
                        audio_offset_ms: preset.audio_offset_ms,
                        on_user_settings: on_user_settings.clone(),
                        chain: self.outgoing_chain(),
                        allow_loop,
                        ..Default::default()
                    };

                    let res = run_client_session(link.conn.clone(), Box::new(sink), opts).await;
                    link.close().await;

                    let rounds = punch_rounds.load(Ordering::Relaxed);
                    match res {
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
                                handle.lock().unwrap().set_ended("");
                                while !matches!(
                                    wait_failure_action(&handle).await,
                                    FailureDecision::Close
                                ) {}
                                break 'session_loop;
                            }
                            // 临时连接不自动重连：对方可能已经换了码，重连还要对方再点一次“允许”
                            if matches!(target, ConnectTarget::Temp(_)) {
                                handle.lock().unwrap().set_failed(
                                    "连接已断开",
                                    "临时连接断开后不会自动重连。点“重试”会用同一个码再连一次（对方要重新点“允许”）；如果对方设置了每次连接后换码，需要请对方给新的码。",
                                );
                                match wait_failure_action(&handle).await {
                                    FailureDecision::Retry => continue 'session_loop,
                                    FailureDecision::OpenDiagnostics => {
                                        self.snap.lock().unwrap().open_diagnostics_flag = true;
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
                                handle.lock().unwrap().set_reconnecting(
                                    attempt,
                                    3,
                                    "正在重新打洞并恢复画面…",
                                );
                                tokio::time::sleep(Duration::from_millis(800)).await;
                                if matches!(
                                    handle.lock().unwrap().poll_event(),
                                    Some(SessionWindowEvent::CancelOrClose)
                                ) {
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
                            handle.lock().unwrap().set_failed(last_err.0, last_err.1);
                            match wait_failure_action(&handle).await {
                                FailureDecision::Retry => continue 'session_loop,
                                FailureDecision::OpenDiagnostics => {
                                    self.snap.lock().unwrap().open_diagnostics_flag = true;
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
                            handle.lock().unwrap().set_connecting(
                                ConnectStep::StartingStream,
                                None,
                                format!("{found}，等你确认是否继续…"),
                            );
                            let asked = found.clone();
                            let go = self.ask_user(crate::prompt::PromptKind::Loop { found: asked, what: "连接" }).await;
                            if !go {
                                break 'session_loop;
                            }
                            diag::log!("gui: user confirmed loop connection: {}", found.path.join(" -> "));
                            allow_loop = true;
                            continue 'session_loop;
                        }
                        Err(err) => {
                            let msg = format!("{err:#}");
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
                            handle.lock().unwrap().set_failed("串流会话异常中断", msg);
                            match wait_failure_action(&handle).await {
                                FailureDecision::Retry => continue 'session_loop,
                                FailureDecision::OpenDiagnostics => {
                                    self.snap.lock().unwrap().open_diagnostics_flag = true;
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

        let closed_size = handle.lock().ok().and_then(|mut h| {
            h.close();
            h.closed_size()
        });
        if let Some(size) = closed_size
            && Some(size) != last_size
        {
            self.mutate_ui_state(|u| u.session_window_size = Some(size));
        }
        let _ = &mut handle;
    }

    #[cfg(target_os = "windows")]
    async fn open_link_with_progress(
        &self,
        target: &ConnectTarget,
        handle: &Arc<Mutex<media_win::WinSessionHandle>>,
        punch_rounds: &Arc<std::sync::atomic::AtomicU32>,
    ) -> ConnectAttempt {
        use media_win::{ConnectStep, SessionWindowEvent};

        let store = self.store.clone();
        let signal = self.signal.clone();
        let target_c = target.clone();
        let handle_c = handle.clone();
        let rounds_c = punch_rounds.clone();

        let connect_fut = async move {
            match target_c {
                ConnectTarget::Lan { addr: raw, device_id, .. } => {
                    let addr = parse_addr(&raw, DEFAULT_HOST_PORT)?;
                    handle_c.lock().unwrap().set_connecting(
                        ConnectStep::Exchanging,
                        None,
                        format!("正在与 {addr} 进行 QUIC 握手…"),
                    );
                    let (ep, conn) = connect_lan(addr).await?;
                    handle_c.lock().unwrap().set_connecting(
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
                    if expect.is_none() && host.paired(&store)?.is_none() {
                        // 手动填的地址：对方身份没法事先核对，不是已配对设备时提示一下（不拦）。
                        // 连上后会被下一步的进度覆盖，所以带出去，连上后在主窗口横幅里留着
                        let short: String = host.id.to_string().chars().take(8).collect();
                        diag::warn!("gui: LAN host {addr} is not a paired device (id {short}…)");
                        notice = Some(format!("{addr} 不是已配对的设备（ID {short}…），请确认连的是你要控制的电脑"));
                    }
                    Ok::<GuiLink, anyhow::Error>(GuiLink {
                        conn,
                        lan: Some(ep),
                        p2p: None,
                        notice,
                    })
                }
                remote @ (ConnectTarget::Device { .. } | ConnectTarget::Temp(_)) => {
                    let endpoint = signal_endpoint(&signal, &store).await?;
                    let sink: Sink = Arc::new(move |ev| match ev {
                        Event::Connecting { device } => {
                            handle_c.lock().unwrap().set_connecting(
                                ConnectStep::Contacting,
                                None,
                                format!("正在通过信令寻找 {device}…"),
                            );
                        }
                        Event::AwaitingApproval => {
                            handle_c.lock().unwrap().set_connecting(
                                ConnectStep::Contacting,
                                None,
                                "已找到对方，正在等对方点“允许”（最多 30 秒）…",
                            );
                        }
                        Event::Exchanging => {
                            handle_c.lock().unwrap().set_connecting(
                                ConnectStep::Exchanging,
                                None,
                                "已联系到对方，正在探测公网地址并交换候选列表…",
                            );
                        }
                        Event::PunchRound { round, max } => {
                            rounds_c.store(round, Ordering::Relaxed);
                            handle_c.lock().unwrap().set_connecting(
                                ConnectStep::Punching,
                                Some((round, max)),
                                format!("正在执行第 {round} 轮 UDP 打洞（最多 {max} 轮）…"),
                            );
                        }
                        Event::Retrying { error } => {
                            let r = rounds_c.load(Ordering::Relaxed);
                            handle_c.lock().unwrap().set_connecting(
                                ConnectStep::Punching,
                                Some((r, 25)),
                                error,
                            );
                        }
                        Event::Connected { addr, .. } => {
                            handle_c.lock().unwrap().set_connecting(
                                ConnectStep::StartingStream,
                                None,
                                format!("已建立直连通道：{addr}"),
                            );
                        }
                        _ => {}
                    });
                    let tunnel = match remote {
                        ConnectTarget::Device { id_str, .. } => {
                            peerlink::tunnel::connect(&endpoint, &store, &id_str, stream_transport_config(), &sink)
                                .await?
                                .1
                        }
                        ConnectTarget::Temp(code) => {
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
                    Ok(GuiLink { conn: tunnel.conn.clone(), lan: None, p2p: Some(tunnel), notice: None })
                }
            }
        };

        let cancel_fut = async {
            loop {
                tokio::time::sleep(Duration::from_millis(80)).await;
                if matches!(
                    handle.lock().unwrap().poll_event(),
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
    Lan { addr: String, name: Option<String>, device_id: Option<String> },
    /// 用对方给的临时连接码连，不存设备。
    Temp(ShortCode),
}

impl ConnectTarget {
    fn display_name(&self) -> String {
        match self {
            Self::Device { name, .. } => name.clone(),
            Self::Lan { addr, name: None, .. } => addr.clone(),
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

#[cfg(target_os = "windows")]
struct GuiLink {
    conn: quinn::Connection,
    lan: Option<quinn::Endpoint>,
    /// 打通的直连通道；信令端点是共用的，不随会话关闭。
    p2p: Option<peerlink::punch::Tunnel>,
    /// 连上以后要提醒用户的事（比如手动 IP 连到了没配对过的电脑）
    notice: Option<String>,
}

#[cfg(target_os = "windows")]
impl GuiLink {
    async fn close(self) {
        self.conn.close(0u32.into(), b"done");
        if let Some(ep) = self.lan {
            ep.wait_idle().await;
        }
        if let Some(tunnel) = self.p2p {
            tunnel.close().await;
        }
    }
}

#[cfg(target_os = "windows")]
enum ConnectAttempt {
    Connected(GuiLink),
    Failed { reason: String, diagnostics: String },
    Cancelled,
}

#[cfg(target_os = "windows")]
enum FailureDecision {
    Retry,
    OpenDiagnostics,
    Close,
}

#[cfg(target_os = "windows")]
async fn wait_failure_action(handle: &Arc<Mutex<media_win::WinSessionHandle>>) -> FailureDecision {
    use media_win::SessionWindowEvent;
    loop {
        tokio::time::sleep(Duration::from_millis(80)).await;
        if let Some(ev) = handle.lock().unwrap().poll_event() {
            match ev {
                SessionWindowEvent::Retry => return FailureDecision::Retry,
                SessionWindowEvent::OpenDiagnostics => return FailureDecision::OpenDiagnostics,
                SessionWindowEvent::CancelOrClose => return FailureDecision::Close,
            }
        }
    }
}

/// 局域网直连没写端口时用的默认端口（`connect_lan` 在所有平台上都用它校验地址，不能只在 Windows 上编译）。
const DEFAULT_HOST_PORT: u16 = 50680;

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

fn parse_addr(raw: &str, default_port: u16) -> Result<SocketAddr> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    format!("{raw}:{default_port}")
        .parse::<SocketAddr>()
        .with_context(|| format!("无效的局域网地址：{raw}（示例：192.168.1.10 或 192.168.1.10:50680）"))
}

#[cfg(target_os = "windows")]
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
#[cfg(target_os = "windows")]
struct GuiHost(Arc<Backend>);

#[cfg(target_os = "windows")]
impl GuiHost {
    fn service_mode(&self) -> bool {
        self.0.snap.lock().unwrap().service_mode
    }
}

#[cfg(target_os = "windows")]
impl crate::host::HostHooks for GuiHost {
    fn store(&self) -> &Store {
        &self.0.store
    }
    fn local_name(&self) -> String {
        self.0.snap.lock().unwrap().local_name.clone()
    }
    fn config(&self) -> crate::state::HostConfig {
        let s = self.0.snap.lock().unwrap();
        s.ui_state.settings.host_config()
    }
    fn set_status(&self, status: HostStatus) {
        let mut kick_self = false;
        {
            let mut s = self.0.snap.lock().unwrap();
            if s.service_mode {
                // 界面上显示服务的状态；兼容被控端只在有人连进来时显示
                diag::log!("gui: legacy host status {status:?}");
                let controlled = matches!(status, HostStatus::Controlled { .. });
                // 服务那边已经有人连着：一次只服务一个。正常情况下 `may_accept` 已经事前拒绝了，
                // 这里是竞态兜底（两边几乎同时接入），后来的断掉
                kick_self = controlled && matches!(s.agent_host_status, HostStatus::Controlled { .. });
                self.0.legacy_busy.store(controlled && !kick_self, Ordering::Relaxed);
                if controlled && !kick_self {
                    s.host_status = status;
                } else if matches!(s.host_status, HostStatus::Controlled { .. })
                    && !matches!(s.agent_host_status, HostStatus::Controlled { .. })
                {
                    s.host_status = s.agent_host_status.clone();
                }
            } else {
                s.host_status = status;
            }
        }
        if kick_self {
            diag::warn!("gui: the service is already being controlled, disconnecting the legacy host session");
            // 这里是 HostSlot 拿着锁回调进来的，断开要换个任务做
            let host = self.0.host.clone();
            self.0.rt.spawn(async move { host.disconnect_peer() });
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
        let s = self.0.snap.lock().unwrap();
        if s.service_mode && matches!(s.agent_host_status, HostStatus::Controlled { .. }) {
            // 一次只服务一个：服务那边已经有人连着
            return Err("对方电脑正在被别人控制".into());
        }
        Ok(())
    }
    fn unattended_check(&self) -> Result<(), String> {
        if self.service_mode() {
            // （服务模式下已没有未配对的接入口，这里只是兜底）没配对的人（临时连接码、没配对的局域网直连）由系统服务接待
            return Err("请用对方界面上显示的临时连接码连接".into());
        }
        // 界面进程只在用户登录着的桌面上运行，锁屏时也截不到画面，不用另外拦
        Ok(())
    }
    fn ask_allow(&self, name: String) -> crate::host::BoxFuture<bool> {
        let asked = self.0.ask_user(crate::prompt::PromptKind::AllowIncoming { peer: name, timeout_secs: TEMP_CONFIRM_SECS });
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
#[cfg(target_os = "windows")]
const HOST_EXIT_WAIT: Duration = Duration::from_secs(8);

/// 被控循环的起停管理。
///
/// [`crate::host::spawn`] 起的循环停下来要一会儿（关端点、结束会话）。以前停了马上再起：新循环抢不到
/// 50680/50681 端口只好退到随机端口；旧循环最后报的 `Off`/`Error` 还会盖掉新循环的状态、
/// 甚至把新循环的句柄清掉，留下一个没人管的循环。
///
/// 现在每次起停都换一个代际号，旧循环的回调代际号对不上就不算数；起新循环前先等旧循环真正退出
/// （[`crate::host::HostExit`]，最多等 [`HOST_EXIT_WAIT`]）。
#[cfg(target_os = "windows")]
pub(crate) struct HostSlot {
    inner: Mutex<SlotInner>,
}

#[cfg(target_os = "windows")]
#[derive(Default)]
struct SlotInner {
    /// 每次起、停都加一
    generation: u64,
    running: Option<RunningHost>,
    /// 最近一次停掉的循环的退出凭据
    stopping: Option<crate::host::HostExit>,
}

#[cfg(target_os = "windows")]
struct RunningHost {
    generation: u64,
    /// 还在等上一个循环退出时为空
    handle: Option<crate::host::HostHandle>,
    /// 正在等的上一个循环的退出凭据：等待期间又被停掉时要放回 `stopping`，
    /// 否则紧接着再起的循环不会等那个旧循环
    waiting_on: Option<crate::host::HostExit>,
}

#[cfg(target_os = "windows")]
impl HostSlot {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self { inner: Mutex::new(SlotInner::default()) })
    }

    /// 有没有在运行（或正等着上一个退出后启动）的循环。
    pub(crate) fn is_running(&self) -> bool {
        self.inner.lock().unwrap().running.is_some()
    }

    /// 起一个被控循环；已经有了就什么都不做。上一个循环还没退出时，先等它退出再起。
    pub(crate) fn start<H: crate::host::HostHooks>(self: &Arc<Self>, rt: &tokio::runtime::Handle, hooks: Arc<H>) {
        let (generation, prev) = {
            let mut g = self.inner.lock().unwrap();
            if g.running.is_some() {
                return;
            }
            g.generation += 1;
            let generation = g.generation;
            let prev = g.stopping.take();
            g.running = Some(RunningHost { generation, handle: None, waiting_on: prev.clone() });
            (generation, prev)
        };
        match prev {
            None => self.launch(rt, generation, hooks),
            Some(exit) => {
                hooks.set_status(HostStatus::Starting);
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
        if self.inner.lock().unwrap().generation != generation {
            // 等旧循环退出的时候又被停了
            return;
        }
        let hooks = Arc::new(GenHooks { inner, slot: Arc::downgrade(self), generation });
        // 不能拿着锁调：spawn 里会同步回调 set_status，那里要拿这把锁
        let handle = crate::host::spawn(rt, hooks);
        let mut g = self.inner.lock().unwrap();
        match g.running.as_mut() {
            Some(r) if r.generation == generation => {
                r.handle = Some(handle);
            }
            _ => {
                // 刚起来就被停了（或者自己出错结束了）
                handle.stop();
                g.stopping = Some(handle.exit_waiter());
            }
        }
    }

    /// 停掉当前的循环（不等它退出；下次 [`Self::start`] 时会等）。返回原来有没有在运行。
    pub(crate) fn stop(&self) -> bool {
        let mut g = self.inner.lock().unwrap();
        g.generation += 1;
        let Some(r) = g.running.take() else { return false };
        if let Some(h) = r.handle {
            h.stop();
            g.stopping = Some(h.exit_waiter());
        } else if let Some(prev) = r.waiting_on {
            // 新循环还没起（在等上一个退出）就被停了：上一个可能还没退，凭据放回去给下次启动等
            g.stopping = Some(prev);
        }
        true
    }

    /// 断开当前连进来的人（循环接着等下一个）。
    pub(crate) fn disconnect_peer(&self) {
        if let Some(h) = self.inner.lock().unwrap().running.as_ref().and_then(|r| r.handle.as_ref()) {
            h.disconnect_peer();
        }
    }
}

/// 服务推来新状态时界面要不要显示它：兼容被控端正被人连着时先显示那个（除非服务那边也有人连进来）。
///
/// 以前看的是界面当前显示的是不是“被控”：服务自己的会话断开后推来“在等待”，界面上还是服务的“被控”，
/// 于是新状态被挡掉，“正在控制”条和断开按钮一直留着（2026-12-11）。
#[cfg(target_os = "windows")]
fn show_agent_status(kick_agent: bool, agent_now_controlled: bool, legacy_busy: bool) -> bool {
    !kick_agent && (agent_now_controlled || !legacy_busy)
}

#[cfg(target_os = "windows")]
#[cfg(test)]
mod agent_status_tests {
    use super::show_agent_status;

    #[test]
    fn agent_session_end_clears_controlled_banner() {
        // 服务的会话结束、兼容被控端没人连：显示服务的新状态（在等待）
        assert!(show_agent_status(false, false, false));
        // 兼容被控端有人连着：继续显示那个
        assert!(!show_agent_status(false, false, true));
        // 服务有人连进来：显示；要被踢掉的不显示
        assert!(show_agent_status(false, true, false));
        assert!(!show_agent_status(true, true, true));
    }
}

/// 等旧循环退出（它退出前已显式关掉端点，端口随之释放），最多等 [`HOST_EXIT_WAIT`]。
#[cfg(target_os = "windows")]
async fn wait_host_exit(exit: crate::host::HostExit) {
    if tokio::time::timeout(HOST_EXIT_WAIT, exit.wait()).await.is_err() {
        diag::warn!("host: previous host loop did not exit within {HOST_EXIT_WAIT:?}, starting anyway");
    }
}

/// 给一个被控循环的 hooks 套上代际号：循环被停掉（或换了新的）以后，它的状态回调不再算数。
#[cfg(target_os = "windows")]
struct GenHooks<H> {
    inner: Arc<H>,
    slot: std::sync::Weak<HostSlot>,
    generation: u64,
}

#[cfg(target_os = "windows")]
impl<H: crate::host::HostHooks> crate::host::HostHooks for GenHooks<H> {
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
        let mut g = slot.inner.lock().unwrap();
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
    fn ask_allow(&self, name: String) -> crate::host::BoxFuture<bool> {
        self.inner.ask_allow(name)
    }
    fn signal_endpoint(&self) -> crate::host::BoxFuture<Result<peerlink::tunnel::Endpoint>> {
        self.inner.signal_endpoint()
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn resolve_plugin_dir_auto() -> Result<PathBuf> {
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let beside = parent.join("plugins");
        if beside.is_dir() {
            return Ok(beside);
        }
    }
    let workspace_plugins = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("native/build/plugins");
    if workspace_plugins.is_dir() {
        return Ok(workspace_plugins);
    }
    let rel = PathBuf::from("native/build/plugins");
    if rel.is_dir() {
        return Ok(rel);
    }
    bail!("找不到自建 GStreamer 插件目录（plugins/ 或 native/build/plugins/）")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_input_is_normalized_and_validated() {
        assert_eq!(normalize_addr_input(" 192。168。1。10 "), "192.168.1.10");
        assert_eq!(normalize_addr_input("１９２.168.1.10：50680"), "192.168.1.10:50680");
        assert!(parse_addr(&normalize_addr_input("127。0。0。1"), DEFAULT_HOST_PORT).is_ok());
        assert_eq!(parse_addr("192.168.1.10", DEFAULT_HOST_PORT).unwrap().port(), DEFAULT_HOST_PORT);
        assert_eq!(parse_addr("192.168.1.10:1234", DEFAULT_HOST_PORT).unwrap().port(), 1234);
        assert!(parse_addr("not-an-address", DEFAULT_HOST_PORT).is_err());
    }
}
