//! 桌面界面后台调度层：托管 Tokio 运行时、Windows 主机端服务、设备在线探测、配对、诊断与远程会话生命周期。

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use peerlink::{Device, Event, Sink, Store};
use stream_client::{ClientOptions, run_client_session};
use stream_proto::{Codec, MonitorInfo, connect_lan, stream_transport_config};
use tokio::sync::Notify;

use crate::{
    platform::{self, ControlledBanner},
    state::{
        AppSettings, ConnectionPreset, SessionRecord, UiState, now_unix_secs,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceOnline {
    Unknown,
    Checking,
    Online,
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairListenStatus {
    Idle,
    Starting,
    Waiting { code: String, note: Option<String> },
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
    pub logs_dir: PathBuf,
    pub banner_message: Option<String>,
    pub open_diagnostics_flag: bool,
    pub newly_paired_device: Option<String>,
}

struct HostControl {
    stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    disconnect_peer: Arc<Mutex<Option<quinn::Connection>>>,
}

pub struct Backend {
    rt: Arc<tokio::runtime::Runtime>,
    store: Store,
    snap: Arc<Mutex<BackendSnapshot>>,
    host_ctrl: Arc<Mutex<Option<HostControl>>>,
    host_paused_for_pair: Arc<AtomicBool>,
    pair_listen_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    /// 本进程唯一的信令端点（见 [`signal_endpoint`]）。
    signal: SignalSlot,
    /// 递增版本号，UI 定时轮询时仅在变化时重绘。
    version: Arc<std::sync::atomic::AtomicU64>,
}

type SignalSlot = Arc<tokio::sync::Mutex<Option<peerlink::tunnel::Endpoint>>>;

/// 取本进程唯一的信令端点，第一次用时创建，之后主机、连接、在线探测、网络诊断、配对都用它。
///
/// 同一个设备密钥同时开两个端点时，信令服务器只认其中一个，另一个收不到对方的回应，
/// 连接就报“信令超时”。所以这里的端点只开不关，也不能在别处另开。
async fn signal_endpoint(signal: &SignalSlot, store: &Store) -> Result<peerlink::tunnel::Endpoint> {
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
        let ui_state = UiState::load(store.dir());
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
                    None => "未检测到可用硬件编码器（需要 AMD / NVIDIA 显卡）".to_string(),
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

        let snap = BackendSnapshot {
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
            logs_dir,
            banner_message: None,
            open_diagnostics_flag: false,
            newly_paired_device: None,
        };

        let backend = Arc::new(Self {
            rt,
            store,
            snap: Arc::new(Mutex::new(snap)),
            host_ctrl: Arc::new(Mutex::new(None)),
            host_paused_for_pair: Arc::new(AtomicBool::new(false)),
            pair_listen_task: Arc::new(Mutex::new(None)),
            signal: Arc::new(tokio::sync::Mutex::new(None)),
            version: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        });

        // 启动时若开启了“允许被控”，自动拉起主机监听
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

    pub fn mutate_ui_state(&self, f: impl FnOnce(&mut UiState)) {
        let mut s = self.snap.lock().unwrap();
        f(&mut s.ui_state);
        if let Err(err) = s.ui_state.save(self.store.dir()) {
            diag::warn!("gui: 保存界面状态失败: {err:#}");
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

    pub fn refresh_devices(&self) {
        let devices = self.store.devices().unwrap_or_default();
        self.snap.lock().unwrap().devices = devices;
        self.bump();
    }

    pub fn rename_device(&self, id: peerlink::Device, new_name: &str) -> Result<String> {
        let saved = self.store.rename_device(id.id, new_name)?;
        self.refresh_devices();
        Ok(saved)
    }

    pub fn unpair_device(&self, id_str: &str) -> Result<Device> {
        let removed = self.store.remove_device(id_str)?;
        self.mutate_ui_state(|u| {
            u.device_meta.remove(&removed.id.to_string());
        });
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

    // ─── 添加设备（配对） ───────────────────────────────────────────────────

    pub fn start_pair_listen(self: &Arc<Self>) {
        self.cancel_pair_listen();
        // 配对和主机共用一个信令端点，同时只能有一方在等连接：配对期间自动暂停主机监听
        if self.host_ctrl.lock().unwrap().is_some() {
            self.host_paused_for_pair.store(true, Ordering::Relaxed);
            self.stop_host();
        }
        self.snap.lock().unwrap().pair_listen = PairListenStatus::Starting;
        self.bump();

        let this = self.clone();
        let handle = self.rt.spawn(async move {
            let name = peerlink::host_name();
            let this_sink = this.clone();
            let sink: Sink = Arc::new(move |ev| match ev {
                Event::PairCode { code } => {
                    this_sink.snap.lock().unwrap().pair_listen =
                        PairListenStatus::Waiting { code, note: None };
                    this_sink.bump();
                }
                Event::SignalingOffline => {
                    if let PairListenStatus::Waiting { note, .. } =
                        &mut this_sink.snap.lock().unwrap().pair_listen
                    {
                        *note = Some("暂未连上信令服务器，对方可能找不到本机".into());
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

            let res = match signal_endpoint(&this.signal, &this.store).await {
                Ok(ep) => peerlink::pair::listen_with(&ep, &this.store, &name, &sink).await,
                Err(err) => Err(err),
            };
            match res {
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
            if this.host_paused_for_pair.swap(false, Ordering::Relaxed) {
                this.start_host();
            }
        });
        *self.pair_listen_task.lock().unwrap() = Some(handle);
    }

    pub fn cancel_pair_listen(self: &Arc<Self>) {
        if let Some(h) = self.pair_listen_task.lock().unwrap().take() {
            h.abort();
        }
        self.snap.lock().unwrap().pair_listen = PairListenStatus::Idle;
        self.bump();
        if self.host_paused_for_pair.swap(false, Ordering::Relaxed) {
            self.start_host();
        }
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
                Ok(ep) => peerlink::pair::join_with(&ep, &this.store, &trimmed, &name).await,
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

    // ─── 本机主机端服务（Windows） ──────────────────────────────────────────

    #[cfg(target_os = "windows")]
    pub fn start_host(self: &Arc<Self>) {
        if self.host_ctrl.lock().unwrap().is_some() {
            return;
        }
        let settings = self.snap.lock().unwrap().ui_state.settings.clone();
        self.snap.lock().unwrap().host_status = HostStatus::Starting;
        self.bump();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());
        let disconnect_peer: Arc<Mutex<Option<quinn::Connection>>> = Arc::new(Mutex::new(None));
        *self.host_ctrl.lock().unwrap() = Some(HostControl {
            stop: stop.clone(),
            stop_notify: stop_notify.clone(),
            disconnect_peer: disconnect_peer.clone(),
        });

        let this = self.clone();
        self.rt.spawn(async move {
            use media_win::WinPipelineFactory;
            use stream_host::{HostSessionConfig, run_host_session};
            use stream_proto::LanServer;

            if let Err(err) = init_win_host_plugins() {
                this.snap.lock().unwrap().host_status = HostStatus::Error(format!("{err:#}"));
                *this.host_ctrl.lock().unwrap() = None;
                this.bump();
                return;
            }

            let bind_addr: SocketAddr = format!("0.0.0.0:{}", settings.host_port)
                .parse()
                .unwrap_or_else(|_| "0.0.0.0:50680".parse().unwrap());
            let server = match LanServer::bind(bind_addr) {
                Ok(s) => s,
                Err(_) => match LanServer::bind("0.0.0.0:0".parse().unwrap()) {
                    Ok(s) => s,
                    Err(err) => {
                        this.snap.lock().unwrap().host_status =
                            HostStatus::Error(format!("启动局域网监听失败：{err:#}"));
                        *this.host_ctrl.lock().unwrap() = None;
                        this.bump();
                        return;
                    }
                },
            };
            let lan_addr = server.local_addr().to_string();

            let p2p_sink: Sink = Arc::new(|ev| {
                diag::log!("gui-host-p2p: {ev:?}");
            });
            let mut p2p = match signal_endpoint(&this.signal, &this.store).await {
                Ok(ep) => Some(ep),
                Err(err) => {
                    diag::warn!("gui-host: P2P 信令端点启动失败（仅保留局域网直连）：{err:#}");
                    None
                }
            };

            let factory = Arc::new(WinPipelineFactory);
            let cfg = HostSessionConfig {
                default_monitor: settings.host_monitor,
                default_profile: settings.default_preset.to_video_profile(),
                ..Default::default()
            };

            while !stop.load(Ordering::Relaxed) {
                this.snap.lock().unwrap().host_status = HostStatus::Listening {
                    lan_addr: lan_addr.clone(),
                    p2p_online: p2p.is_some(),
                };
                this.bump();

                let accepted = tokio::select! {
                    _ = stop_notify.notified() => break,
                    incoming = server.accept() => {
                        let Some(inc) = incoming else { break };
                        match inc.await {
                            Ok(conn) => {
                                let peer = conn.remote_address().to_string();
                                Some((conn, peer, None))
                            }
                            Err(_) => continue,
                        }
                    }
                    res = async {
                        match &p2p {
                            Some(ep) => peerlink::tunnel::accept(ep, &this.store, stream_transport_config(), &p2p_sink).await,
                            None => std::future::pending().await,
                        }
                    } => match res {
                        Ok((dev, tunnel, _report)) => {
                            let peer = format!("{}（{}）", dev.name, tunnel.peer_addr());
                            Some((tunnel.conn.clone(), peer, Some(tunnel)))
                        }
                        Err(err) => {
                            diag::warn!("gui-host: P2P 停止等待：{err:#}");
                            p2p = None;
                            continue;
                        }
                    }
                };
                let Some((conn, peer, tunnel)) = accepted else {
                    continue;
                };

                *disconnect_peer.lock().unwrap() = Some(conn.clone());
                this.snap.lock().unwrap().host_status = HostStatus::Controlled {
                    peer: peer.clone(),
                    since_unix: now_unix_secs(),
                    lan_addr: lan_addr.clone(),
                };
                this.bump();

                // 按安全设置展示被控桌面浮条
                let show_banner = this.snap.lock().unwrap().ui_state.settings.show_controlled_banner;
                let conn_for_banner = conn.clone();
                let _banner = if show_banner {
                    Some(ControlledBanner::show(
                        peer.clone(),
                        Arc::new(move || {
                            conn_for_banner.close(0u32.into(), b"host-banner-disconnect");
                        }),
                    ))
                } else {
                    None
                };

                // 无人操作自动断开计时
                let idle_mins = this.snap.lock().unwrap().ui_state.settings.idle_disconnect_mins;
                let mut session =
                    tokio::spawn(run_host_session(conn.clone(), factory.clone(), cfg.clone()));

                tokio::select! {
                    _ = &mut session => {}
                    _ = stop_notify.notified() => {
                        conn.close(0u32.into(), b"host-stopped");
                        let _ = session.await;
                    }
                    _ = async {
                        if idle_mins > 0 {
                            tokio::time::sleep(Duration::from_secs(u64::from(idle_mins) * 60)).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        diag::warn!("gui-host: 会话达到 {idle_mins} 分钟安全上限，自动断开");
                        conn.close(0u32.into(), b"idle-timeout");
                        let _ = session.await;
                    }
                }
                drop(_banner);
                *disconnect_peer.lock().unwrap() = None;
                if let Some(t) = tunnel {
                    t.close().await;
                }
            }

            // 信令端点是共用的，停主机时不关它
            drop(p2p);
            server.close();
            this.snap.lock().unwrap().host_status = HostStatus::Off;
            *this.host_ctrl.lock().unwrap() = None;
            this.bump();
        });
    }

    #[cfg(not(target_os = "windows"))]
    pub fn start_host(self: &Arc<Self>) {}

    pub fn stop_host(&self) {
        if let Some(ctrl) = self.host_ctrl.lock().unwrap().take() {
            ctrl.stop.store(true, Ordering::Relaxed);
            if let Some(conn) = ctrl.disconnect_peer.lock().unwrap().take() {
                conn.close(0u32.into(), b"host-stop");
            }
            ctrl.stop_notify.notify_waiters();
        }
        if cfg!(target_os = "windows") {
            self.snap.lock().unwrap().host_status = HostStatus::Off;
            self.bump();
        }
    }

    pub fn disconnect_incoming_peer(&self) {
        if let Some(ctrl) = self.host_ctrl.lock().unwrap().as_ref()
            && let Some(conn) = ctrl.disconnect_peer.lock().unwrap().take()
        {
            conn.close(0u32.into(), b"host-disconnect");
        }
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
        self.mutate_ui_state(|u| u.touch_lan_history(&trimmed, None));
        self.launch_session(ConnectTarget::Lan(trimmed), preset, control);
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
                s.banner_message = Some("当前已有正在进行的远程会话，请先关闭当前会话窗口".into());
                drop(s);
                self.bump();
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
        let mut handle = match WinSessionHandle::open(
            &display_name,
            control,
            preset.audio,
            SessionStage::Connecting {
                step: ConnectStep::Contacting,
                round: None,
                detail: "正在初始化直连通道…".into(),
            },
        ) {
            Ok(h) => Arc::new(Mutex::new(h)),
            Err(err) => {
                self.set_banner(format!("创建会话窗口失败：{err:#}"));
                return;
            }
        };

        let mut preconnected: Option<GuiLink> = None;
        'session_loop: loop {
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
                        ConnectTarget::Lan(a) => format!("正在连接局域网主机 {a}…"),
                        ConnectTarget::Device { name, .. } => format!("正在通过信令联系 {name}…"),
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
                    handle.lock().unwrap().set_connecting(
                        ConnectStep::StartingStream,
                        None,
                        "直连已建立，正在协商视频参数并启动画面…",
                    );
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
                        audio: preset.audio,
                        follow_host_resolution: preset.follow_host_resolution,
                        ..Default::default()
                    };

                    let res = run_client_session(link.conn.clone(), Box::new(sink), opts).await;
                    link.close().await;

                    let rounds = punch_rounds.load(Ordering::Relaxed);
                    match res {
                        Ok(summary) => {
                            if let ConnectTarget::Lan(addr) = &target {
                                self.mutate_ui_state(|u| {
                                    u.touch_lan_history(addr, summary.rtt_ms_median);
                                });
                            }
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

        if let Ok(mut h) = handle.lock() {
            h.close();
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
                ConnectTarget::Lan(raw) => {
                    let addr = parse_addr(&raw, 50680)?;
                    handle_c.lock().unwrap().set_connecting(
                        ConnectStep::Exchanging,
                        None,
                        format!("正在与 {addr} 进行 QUIC 握手…"),
                    );
                    let (ep, conn) = connect_lan(addr).await?;
                    Ok::<GuiLink, anyhow::Error>(GuiLink {
                        conn,
                        lan: Some(ep),
                        p2p: None,
                    })
                }
                ConnectTarget::Device { id_str, .. } => {
                    let endpoint = signal_endpoint(&signal, &store).await?;
                    let sink: Sink = Arc::new(move |ev| match ev {
                        Event::Connecting { device } => {
                            handle_c.lock().unwrap().set_connecting(
                                ConnectStep::Contacting,
                                None,
                                format!("正在通过信令寻找 {device}…"),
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
                    match peerlink::tunnel::connect(
                        &endpoint,
                        &store,
                        &id_str,
                        stream_transport_config(),
                        &sink,
                    )
                    .await
                    {
                        Ok((_dev, tunnel, _report)) => Ok(GuiLink {
                            conn: tunnel.conn.clone(),
                            lan: None,
                            p2p: Some(tunnel),
                        }),
                        Err(err) => Err(err),
                    }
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
    Lan(String),
}

impl ConnectTarget {
    fn display_name(&self) -> String {
        match self {
            Self::Device { name, .. } => name.clone(),
            Self::Lan(addr) => addr.clone(),
        }
    }

    fn key(&self) -> String {
        match self {
            Self::Device { id_str, .. } => id_str.clone(),
            Self::Lan(addr) => format!("lan:{addr}"),
        }
    }
}

#[cfg(target_os = "windows")]
struct GuiLink {
    conn: quinn::Connection,
    lan: Option<quinn::Endpoint>,
    /// 打通的直连通道；信令端点是共用的，不随会话关闭。
    p2p: Option<peerlink::punch::Tunnel>,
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

#[cfg(target_os = "windows")]
/// 局域网直连没写端口时用的默认端口。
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
    let dir = resolve_plugin_dir_auto()?;
    media_win::init_gstreamer(&dir)
}

#[cfg(target_os = "windows")]
fn resolve_plugin_dir_auto() -> Result<PathBuf> {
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
