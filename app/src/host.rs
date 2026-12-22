//! Windows 和 macOS 被控端的主循环：等局域网直连、已配对设备的打洞直连、临时连接码连接，一次服务一个会话。
//!
//! 图形界面（没装系统服务时）和系统服务的代理进程（`ggyc agent`，SYSTEM 身份）共用这一份。
//! 两边不同的地方由 [`HostHooks`] 提供：设置从哪来、状态报给谁、临时连接码存哪、怎么问本机用户、
//! 锁屏时要不要拒绝没配对的连接。

use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use peerlink::{Sink, Store, code::ShortCode, lan_auth::LanPeer, punch::Tunnel};
use stream_proto::stream_transport_config;
use tokio::{
    sync::{Notify, Semaphore, watch},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::HostStatus,
    state::{HostConfig, TempCodeRotation, now_unix_secs},
};

mod paired;
pub(crate) use paired::PairedHost;

/// 被控服务重启代理和主控端自动重连共用的冷却时间。
pub(crate) const VIDEO_RESTART_COOLDOWN: Duration = Duration::from_secs(120);

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// 被控循环需要外面提供的东西。
pub trait HostHooks: Send + Sync + 'static {
    #[cfg(target_os = "macos")]
    fn mac_share_audio(&self) -> Arc<std::sync::atomic::AtomicBool> {
        Arc::new(std::sync::atomic::AtomicBool::new(false))
    }

    /// 只有被系统服务托管的代理可以重启，冷却期限按故障发生的时刻判断。
    fn video_restart_at(&self) -> Option<Instant> {
        None
    }
    fn request_video_restart(&self) -> bool {
        false
    }
    /// 被控身份和允许连进来的设备列表
    fn store(&self) -> &Store;
    /// 本机名字（局域网自动发现里显示）
    fn local_name(&self) -> String;
    /// 当前设置；监听地址和显示器只在启动时读一次，其余每个会话前读
    fn config(&self) -> HostConfig;
    fn set_status(&self, status: HostStatus);
    /// 当前的临时连接码（没有或到期就先换一个）
    fn temp_code(&self) -> ShortCode;
    fn rotate_temp_code(&self);
    /// 临时连接码换了的通知（被控循环收到后用新码重新上线）
    fn temp_code_changed(&self) -> Arc<Notify>;
    /// 没配对的人（临时连接码、没配对的局域网直连）现在能不能连；不能时返回给对方看的原因。
    fn unattended_check(&self) -> Result<(), String>;
    /// 要不要开局域网监听（false 时不绑端口、局域网直连和局域网发现都不开）。启动时读一次。
    fn lan_enabled(&self) -> bool {
        true
    }
    /// 要不要开临时连接码端点（false 时不上线临时连接码）。启动时读一次。
    fn temp_enabled(&self) -> bool {
        true
    }
    /// 要不要起 50681 局域网发现（没开局域网监听时也不会起）。启动时读一次。
    fn discovery_enabled(&self) -> bool {
        true
    }
    /// 每接入一路会话前（已配对打洞、局域网、临时连接码）都会问一次；`Err` 为拒绝原因（给对方看）。
    fn may_accept(&self) -> Result<(), String> {
        Ok(())
    }
    /// 弹窗问本机用户是否允许 `name` 连进来
    fn ask_allow(&self, name: String) -> BoxFuture<bool>;
    /// 已配对设备找本机用的信令端点（被控身份）
    fn signal_endpoint(&self) -> BoxFuture<Result<peerlink::tunnel::Endpoint>>;
}

/// 运行中的被控循环。
pub struct HostHandle {
    /// 停止信号：取消后主循环所有等待都会醒来（和 `Notify` 不同，取消状态会保留，不会因为循环
    /// 那一刻没在等而丢失）
    cancel: CancellationToken,
    disconnect_peer: Arc<Mutex<Option<quinn::Connection>>>,
    exited: watch::Receiver<bool>,
}

/// 等被控循环真正退出（端点已关、会话已结束、最终状态已报）的凭据，可复制、可以脱离句柄单独持有。
#[derive(Clone)]
pub struct HostExit(watch::Receiver<bool>);

impl HostExit {
    /// 等到循环退出；循环任务被丢弃（运行时关闭）也算退出。
    pub async fn wait(mut self) {
        let _ = self.0.wait_for(|exited| *exited).await;
    }
}

impl HostHandle {
    pub fn stop(&self) {
        self.cancel.cancel();
        if let Some(conn) = self.disconnect_peer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            conn.close(0u32.into(), &stream_proto::host_ended_reason("stop"));
        }
    }

    /// 断开当前连进来的人（被控循环接着等下一个）。
    pub fn disconnect_peer(&self) {
        if let Some(conn) = self.disconnect_peer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            conn.close(0u32.into(), &stream_proto::host_ended_reason("disconnect"));
        }
    }

    /// 取一个“等循环退出”的凭据。
    pub fn exit_waiter(&self) -> HostExit {
        HostExit(self.exited.clone())
    }
}

/// 随循环任务一起释放（含 panic、任务被取消）时报告“已退出”。
struct ExitGuard(watch::Sender<bool>);

impl Drop for ExitGuard {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// 加载被控端要用的 GStreamer 插件（采集和编码）。
#[cfg(target_os = "windows")]
pub fn init_plugins() -> Result<()> {
    let dir = crate::resolve_plugin_dir(None)?;
    media_win::init_gstreamer(&dir)
}

/// 在 `rt` 上启动被控循环。循环结束（停止或出错）时状态报为 `Off` 或 `Error`。
pub fn spawn(rt: &tokio::runtime::Handle, hooks: Arc<dyn HostHooks>) -> HostHandle {
    let cancel = CancellationToken::new();
    let disconnect_peer: Arc<Mutex<Option<quinn::Connection>>> = Arc::new(Mutex::new(None));
    let (exit_tx, exited) = watch::channel(false);
    let handle = HostHandle { cancel: cancel.clone(), disconnect_peer: disconnect_peer.clone(), exited };
    rt.spawn(async move {
        let _guard = ExitGuard(exit_tx);
        let task = tokio::spawn(run(hooks.clone(), cancel, disconnect_peer.clone()));
        let status = match task.await {
            Ok(Ok(())) => HostStatus::Off,
            Ok(Err(err)) => HostStatus::Error(format!("{err:#}")),
            Err(err) => HostStatus::Error(format!("被控任务异常结束：{err}")),
        };
        if let Some(conn) = disconnect_peer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            conn.close(0u32.into(), b"host ended");
        }
        hooks.set_status(status);
    });
    handle
}

/// 等到的一个连接：连接、显示用的对方名字、打洞通道（局域网直连没有）、是不是用临时连接码连的。
pub(crate) struct Accepted {
    pub conn: quinn::Connection,
    pub peer: String,
    pub tunnel: Option<Tunnel>,
    pub via_temp_code: bool,
    pub paired: bool,
    pub peer_id: Option<peerlink::EndpointId>,
    pub opened: stream_host::OpenedControl,
}

const MAX_PENDING_LAN: usize = 8;
const LAN_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const LAN_VERDICT_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const RETRY_AFTER: Duration = Duration::from_secs(3);

// Keep the named kernel object alive for the whole session. No thread ownership:
// the Tokio future can migrate between workers. A crash releases the handle too.
#[cfg(target_os = "windows")]
pub(crate) struct SessionLease { _handle: std::os::windows::io::OwnedHandle }

#[cfg(target_os = "windows")]
impl SessionLease {
    pub(crate) const NAME: &'static str = r"Global\GGYC.Host.Active";

    pub fn claim() -> Result<Self, String> {
        Self::named(Self::NAME)
    }

    // A presence query never creates a lease or displaces a controller. The
    // service and the legacy per-user host may own it under different ACLs.
    fn exists(name: &str) -> bool {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED},
            System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE},
        };
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        unsafe {
            let handle = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr());
            if handle.is_null() { return GetLastError() == ERROR_ACCESS_DENIED; }
            CloseHandle(handle);
            true
        }
    }

    fn named(name: &str) -> Result<Self, String> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::{Foundation::{GetLastError, ERROR_ALREADY_EXISTS}, System::Threading::CreateMutexW};
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let busy = || "对方电脑正在被控制或测速，请稍后再试".to_string();
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            if handle.is_null() { return Err(busy()); }
            let exists = GetLastError() == ERROR_ALREADY_EXISTS;
            let guard = Self { _handle: std::os::windows::io::OwnedHandle::from_raw_handle(handle) };
            if exists { return Err(busy()); }
            Ok(guard)
        }
    }
}

// GUI 和 CLI 共用当前用户的数据目录。关闭文件或进程退出均会释放内核文件锁。
#[cfg(target_os = "macos")]
pub(crate) struct SessionLease { _file: std::fs::File }

#[cfg(target_os = "macos")]
impl SessionLease {
    pub(crate) const NAME: &'static str = "host-session.lock";

    pub fn claim() -> Result<Self, String> {
        let store = Store::open().map_err(|e| e.to_string())?;
        Self::lock(store.dir().join(Self::NAME))
    }

    // 文件会在断开后保留。只检查当前是否持有独占锁，不创建文件。
    fn busy(path: &std::path::Path) -> bool {
        match std::fs::File::open(path) {
            Ok(file) => file.try_lock_shared().is_err(),
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    }

    fn lock(path: std::path::PathBuf) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true)
            .open(path).map_err(|e| e.to_string())?;
        file.try_lock().map_err(|_| "对方电脑正在被控制或测速，请稍后再试".to_string())?;
        Ok(Self { _file: file })
    }
}

pub(crate) type AcceptFuture = BoxFuture<Result<Option<Accepted>>>;

pub(crate) async fn poll_slot<T>(slot: &mut Option<BoxFuture<T>>) -> T {
    match slot {
        Some(wait) => wait.await,
        None => std::future::pending().await,
    }
}

/// During a stream or link test, actively refuse new LAN handshakes instead
/// of leaving them in the QUIC backlog until the current session ends.
pub(crate) async fn refuse_while_busy(server: Option<&stream_proto::LanServer>) {
    if let Some(server) = server {
        while let Some(incoming) = server.accept().await {
            incoming.refuse();
            tokio::task::yield_now().await;
        }
    }
    std::future::pending().await
}

pub(crate) async fn open_control(
    conn: quinn::Connection,
    peer: String,
    tunnel: Option<Tunnel>,
    via_temp_code: bool,
    paired: bool,
    peer_id: Option<peerlink::EndpointId>,
) -> Option<Accepted> {
    match stream_host::accept_control(&conn).await {
        Ok(opened) => Some(Accepted { conn, peer, tunnel, via_temp_code, paired, peer_id, opened }),
        Err(err) => {
            diag::warn!("host: {peer} control handshake failed: {err:#}");
            conn.close(1u32.into(), b"invalid hello");
            None
        }
    }
}

fn confirmed_gpu_change(previous: &mut Option<String>, current: Option<String>) -> bool {
    let confirmed = current.is_some() && *previous == current;
    *previous = current;
    confirmed
}

async fn run(
    hooks: Arc<dyn HostHooks>,
    cancel: CancellationToken,
    disconnect_peer: Arc<Mutex<Option<quinn::Connection>>>,
) -> Result<()> {
    #[cfg(target_os = "windows")]
    let make_factory = |_: &HostConfig| -> Arc<dyn stream_host::VideoPipelineFactory> {
        Arc::new(media_win::WinPipelineFactory)
    };
    #[cfg(target_os = "windows")]
    init_plugins()?;
    #[cfg(target_os = "macos")]
    let make_factory = {
        media_mac::host::check_host(stream_host::CaptureSource::Desktop)?;
        // 本次监听只允许降权，不能把原先的观看授权升级成键鼠控制。
        let allow_input = hooks.config().mac_allow_input;
        let audio = hooks.mac_share_audio();
        move |config: &HostConfig| -> Arc<dyn stream_host::VideoPipelineFactory> {
            Arc::new(media_mac::host::MacPipelineFactory::new(
                allow_input && config.mac_allow_input, config.mac_keep_awake,
            ).with_system_audio(audio.clone()))
        }
    };
    // The service owns the LAN socket when the GUI hosts a legacy identity.
    let server = if hooks.lan_enabled() {
        match bind_lan(hooks.config().port, &cancel).await {
            Some(res) => Some(res?),
            None => return Ok(()),
        }
    } else {
        None
    };
    serve(hooks, cancel, disconnect_peer, server, make_factory, SessionLease::NAME).await
}

async fn serve(
    hooks: Arc<dyn HostHooks>,
    cancel: CancellationToken,
    disconnect_peer: Arc<Mutex<Option<quinn::Connection>>>,
    server: Option<stream_proto::LanServer>,
    make_factory: impl Fn(&HostConfig) -> Arc<dyn stream_host::VideoPipelineFactory>,
    lease_name: &str,
) -> Result<()> {
    use stream_host::{HostSessionConfig, run_host_session_with};

    let config = hooks.config();
    let temp_on = hooks.temp_enabled();
    let discovery_on = server.is_some() && hooks.discovery_enabled();
    let lan_addr = server.as_ref().map(|s| s.local_addr().to_string()).unwrap_or_default();

    let p2p_sink: Sink = Arc::new(|ev| diag::log!("host-p2p: {ev:?}"));
    let mut p2p = PairedHost::new(hooks.store().clone(), p2p_sink.clone(), lease_name, {
        let hooks = hooks.clone();
        move || hooks.signal_endpoint()
    });
    let mut binding_temp: Option<BoxFuture<Result<peerlink::tunnel::Endpoint>>> = None;
    let discovery = match (&server, discovery_on) {
        (Some(server), true) => {
            let announce = stream_proto::discovery::Announce {
                name: hooks.local_name(),
                device_id: hooks.store().secret_key().map(|k| k.public().to_string()).unwrap_or_default(),
                port: server.local_addr().port(),
            };
            Some(tokio::spawn(async move {
                // 刚重启时旧循环的 50681 可能还没释放：2 秒内每 200ms 重试
                let started = tokio::time::Instant::now();
                loop {
                    match stream_proto::discovery::serve(announce.clone()).await {
                        Ok(()) => break,
                        Err(_) if started.elapsed() < BIND_RETRY_WINDOW => {
                            tokio::time::sleep(BIND_RETRY_INTERVAL).await;
                        }
                        Err(err) => {
                            diag::warn!("host: LAN discovery unavailable (manual IP connect still works): {err:#}");
                            break;
                        }
                    }
                }
            }))
        }
        _ => None,
    };

    let cfg = HostSessionConfig {
        default_monitor: config.monitor,
        default_profile: config.default_preset.to_video_profile(),
        ..Default::default()
    };

    // 临时连接：用临时连接码推出的临时身份另开一个端点等人，和设备端点互不干扰
    let confirm_gate = Arc::new(Semaphore::new(1));
    let approver: peerlink::tunnel::Approver = {
        let gate = confirm_gate.clone();
        let hooks = hooks.clone();
        Arc::new(move |name: String| {
            let gate = gate.clone();
            let hooks = hooks.clone();
            Box::pin(async move {
                if let Err(reason) = hooks.unattended_check() {
                    diag::warn!("host: refused temp connection from {name}: {reason}");
                    return false;
                }
                // 先问能不能接入，免得本机已经在服务别人时还弹窗
                if let Err(reason) = hooks.may_accept() {
                    diag::warn!("host: refused temp connection from {name}: {reason}");
                    return false;
                }
                if !hooks.config().temp_require_confirm {
                    return true;
                }
                let Ok(_permit) = gate.try_acquire() else { return false };
                hooks.ask_allow(name).await
            })
        })
    };
    let mut temp: Option<peerlink::tunnel::Endpoint> = None;
    let mut attempts: Option<Arc<peerlink::tunnel::TempAttempts>> = None;
    let temp_changed = hooks.temp_code_changed();
    let mut last_listening: Option<HostStatus> = None;

    // 局域网直连的握手和准入放到单独的任务里做：慢连接、等本机用户点“允许”都不能卡住主循环
    // （否则别的接入方式和停止都没反应）。结果回到主循环，由主循环决定放行哪一个。
    let mut lan_pending = JoinSet::<Option<Accepted>>::new();
    let mut temp_wait: Option<AcceptFuture> = None;
    let mut retry_temp = tokio::time::Instant::now();
    let mut refresh = tokio::time::interval(Duration::from_secs(600));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut gpu_check = tokio::time::interval(Duration::from_secs(10));
    gpu_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut gpu_probes = JoinSet::<Option<String>>::new();
    let mut changed_gpu = None;
    while !cancel.is_cancelled() {
        if temp_on {
            let code = hooks.temp_code();
            if attempts.as_ref().is_none_or(|a| a.code() != &code) {
                temp_wait = None;
                binding_temp = None;
                if let Some(ep) = temp.take() { close_endpoint(ep).await; }
                attempts = Some(Arc::new(peerlink::tunnel::TempAttempts::new(code.clone())));
                retry_temp = tokio::time::Instant::now();
            }
            if temp.is_none() && binding_temp.is_none() && tokio::time::Instant::now() >= retry_temp {
                binding_temp = Some(Box::pin(async move { peerlink::tunnel::bind_temp(&code).await }));
            }
        }
        if temp_wait.is_none() && let (Some(ep), Some(attempts)) = (temp.clone(), attempts.clone()) {
            let (approve, sink) = (approver.clone(), p2p_sink.clone());
            temp_wait = Some(Box::pin(async move {
                let (peer, tunnel, _) = peerlink::tunnel::accept_temp_with_attempts(&ep, &attempts, &approve, stream_transport_config(), &sink).await?;
                let label = format!("{}（临时连接）", peer.name);
                Ok(open_control(tunnel.conn.clone(), label, Some(tunnel), true, false, None).await)
            }));
        }
        let listening = HostStatus::Listening { lan_addr: lan_addr.clone(), p2p_online: p2p.online() };
        if Some(&listening) != last_listening.as_ref() {
            diag::log!("host: waiting for connections lan={lan_addr} relay={} temp={}", p2p.online(), temp.is_some());
            last_listening = Some(listening.clone());
            hooks.set_status(listening);
        }

        let accepted: Option<Accepted> = tokio::select! {
            _ = cancel.cancelled() => break,
            _ = temp_changed.notified() => continue,
            _ = refresh.tick() => continue,
            // DXGI 枚举可能被重载中的驱动阻塞。只在空闲时发起一次，不影响接入和停止。
            _ = gpu_check.tick(), if cfg!(target_os = "windows") => {
                if gpu_probes.is_empty() && lan_pending.is_empty() && confirm_gate.available_permits() > 0
                    && hooks.video_restart_at().is_some_and(|at| Instant::now() >= at)
                {
                    #[cfg(target_os = "windows")]
                    gpu_probes.spawn_blocking(media_win::changed_adapter_fingerprint);
                } else {
                    changed_gpu = None;
                }
                continue;
            }
            // 热插拔和驱动升级可能分几个阶段完成，等两次结果稳定，且没有用户正在确认接入。
            Some(result) = gpu_probes.join_next(), if !gpu_probes.is_empty() => {
                if confirmed_gpu_change(&mut changed_gpu, result.ok().flatten())
                    && lan_pending.is_empty() && confirm_gate.available_permits() > 0
                    && !cancel.is_cancelled() && hooks.request_video_restart()
                {
                    diag::log!("host: GPU adapters changed while idle, refreshing agent");
                    break;
                }
                continue;
            }
            _ = tokio::time::sleep_until(retry_temp), if temp_on && temp.is_none() && binding_temp.is_none() => continue,
            res = poll_slot(&mut binding_temp) => {
                binding_temp = None;
                match res {
                    Ok(ep) => temp = Some(ep),
                    Err(err) => {
                        diag::warn!("host: temp endpoint unavailable: {err:#}");
                        retry_temp = tokio::time::Instant::now() + RETRY_AFTER;
                    }
                }
                continue;
            }
            incoming = async {
                match &server {
                    Some(server) => server.accept().await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(inc) = incoming else { break };
                if lan_pending.len() >= MAX_PENDING_LAN {
                    diag::warn!("host: too many pending LAN connections, refusing {}", inc.remote_address());
                    inc.refuse();
                    continue;
                }
                lan_pending.spawn(admit_lan(hooks.clone(), confirm_gate.clone(), inc));
                continue;
            }
            Some(joined) = lan_pending.join_next(), if !lan_pending.is_empty() => {
                joined.ok().flatten()
            }
            res = poll_slot(&mut temp_wait) => {
                temp_wait = None;
                match res {
                    Ok(candidate) => candidate,
                    Err(err) => {
                        if let Some(ep) = temp.take() { close_endpoint(ep).await; }
                        if err.is::<peerlink::tunnel::TempCodeExhausted>() {
                            hooks.rotate_temp_code();
                        } else {
                            diag::warn!("host: temporary endpoint failed, retrying: {err:#}");
                            retry_temp = tokio::time::Instant::now() + RETRY_AFTER;
                        }
                        continue;
                    }
                }
            }
            candidate = p2p.accept() => candidate,
        };
        let Some(Accepted { conn, peer, tunnel, via_temp_code, paired, peer_id, opened }) = accepted else { continue };
        if let Err(reason) = hooks.may_accept() {
            diag::warn!("host: refused connection from {peer}: {reason}");
            conn.close(1u32.into(), &stream_proto::host_ended_reason("refused"));
            if let Some(t) = tunnel {
                t.close().await;
            }
            continue;
        }
        // 先读控制端的第一条消息：只来做网络测试的，陪它测完就接着等，不算“被控制”
        // Authentication and Hello have already completed in independent accept futures.
        let chain = match &opened.hello {
            stream_proto::ControlMessage::Hello { chain, .. } => chain.clone(),
            _ => Vec::new(),
        };
        if let Some(found) = loop_to_refuse(&opened.hello, hooks.as_ref()) {
            diag::warn!("host: {peer} would close a control loop ({}), asking controller to confirm", found.path.join(" -> "));
            let stream_host::OpenedControl { mut tx, .. } = opened;
            let _ = stream_proto::write_control(&mut tx, &stream_proto::ControlMessage::LoopDetected { path: found.path }).await;
            let _ = tx.finish();
            // 让答复先送到对方再断开
            tokio::time::sleep(Duration::from_millis(300)).await;
            conn.close(1u32.into(), b"loop");
            if let Some(t) = tunnel {
                t.close().await;
            }
            continue;
        }
        #[cfg(target_os = "windows")]
        let lease = SessionLease::named(lease_name);
        #[cfg(target_os = "macos")]
        let lease = SessionLease::lock(hooks.store().dir().join(lease_name));
        let Ok(lease) = lease else {
            conn.close(1u32.into(), &stream_proto::host_ended_reason("busy"));
            continue;
        };
        refuse_pending_lan(&mut lan_pending);
        temp_wait = None;
        p2p.cancel_negotiation();
        binding_temp = None;
        let is_probe = opened.is_probe();
        changed_gpu = None;
        *disconnect_peer.lock().unwrap_or_else(|e| e.into_inner()) = Some(conn.clone());
        let mut controlled = HostStatus::Controlled {
            peer: peer.clone(),
            since_unix: now_unix_secs(),
            is_probe,
            p2p_online: p2p.online(),
            lan_addr: lan_addr.clone(),
            chain,
        };
        hooks.set_status(controlled.clone());
        let update_relay = |online| {
            if let HostStatus::Controlled { p2p_online, .. } = &mut controlled {
                *p2p_online = online;
            }
            hooks.set_status(controlled.clone());
        };
        diag::log!("host: controller connected: {peer}");

        // 无人操作自动断开计时
        let config = hooks.config();
        let mut cfg = cfg.clone();
        cfg.default_profile = config.default_preset.to_video_profile();
        cfg.default_monitor = config.monitor;
        cfg.idle_timeout = (config.idle_disconnect_mins != 0)
            .then(|| Duration::from_secs(u64::from(config.idle_disconnect_mins) * 60));
        let mut restart_for_video = false;
        if is_probe {
            diag::log!("host: network test requested by {peer}");
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = refuse_while_busy(server.as_ref()) => unreachable!(),
                _ = p2p.while_busy(is_probe, update_relay) => unreachable!(),
                res = stream_proto::probe::serve(conn.clone(), opened.tx, opened.rx) => {
                    if let Err(err) = res { diag::warn!("host: network test with {peer} ended: {err:#}"); }
                }
            }
            conn.close(0u32.into(), b"probe done");
        } else {
            cfg.video_restart_at = hooks.video_restart_at();
            cfg.allow_clipboard = paired;
            cfg.clipboard_allowed_check = peer_id.map(|pid| {
                let store = hooks.store().clone();
                Arc::new(move || store.find_by_id(pid).ok().flatten().is_some())
                    as Arc<dyn Fn() -> bool + Send + Sync>
            });
            let mut session = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(
                run_host_session_with(conn.clone(), opened, make_factory(&config), cfg),
            ));
            tokio::select! {
                _ = refuse_while_busy(server.as_ref()) => unreachable!(),
                _ = p2p.while_busy(is_probe, update_relay) => unreachable!(),
                res = &mut session => match res {
                    Ok(Ok(summary)) => restart_for_video = summary.restart_for_video,
                    Ok(Err(err)) => diag::warn!("host: session failed: {err:#}"),
                    Err(err) => diag::warn!("host: session task failed: {err}"),
                },
                _ = cancel.cancelled() => {
                    conn.close(0u32.into(), &stream_proto::host_ended_reason("stopped"));
                    let _ = session.await;
                }
            }
        }
        *disconnect_peer.lock().unwrap_or_else(|e| e.into_inner()) = None;
        conn.close(0u32.into(), b"done");
        diag::log!("host: controller disconnected: {peer}");
        // 设置为“每次连接后换”时，用过的临时连接码作废
        if via_temp_code && hooks.config().temp_code_rotation == TempCodeRotation::EachSession {
            hooks.rotate_temp_code();
        }
        // 媒体、输入和临时码已清理。独立打洞端口的 QUIC 排空不应占用下一次准入。
        drop(lease);
        let listening = HostStatus::Listening { lan_addr: lan_addr.clone(), p2p_online: p2p.online() };
        hooks.set_status(listening.clone());
        last_listening = Some(listening);
        if let Some(t) = tunnel {
            tokio::spawn(t.close());
        }
        // 先完成断开、释放输入、临时码轮换，再通知服务。不能把失效的会话留给新代理。
        if restart_for_video && !cancel.is_cancelled() && hooks.request_video_restart() {
            break;
        }
    }

    // 收尾：关掉所有端点并等它们真正关完，端口才能马上被下一个循环重新绑定
    refuse_pending_lan(&mut lan_pending);
    drop((temp_wait, binding_temp));
    if let Some(d) = discovery {
        d.abort();
        let _ = d.await;
    }
    // 信令端点（p2p）是 `hooks.signal_endpoint()` 借来的、全进程共享的（界面里主动连接、在线探测、
    // 诊断、配对都在用），只放掉自己这份引用，不能关；临时码端点和局域网监听是本循环独占的，才关
    drop(p2p);
    if let Some(ep) = temp.take() {
        close_endpoint(ep).await;
    }
    if let Some(server) = server {
        // 关掉 QUIC 端点并等连接收尾、套接字释放；超时由下一个循环的绑定重试兜底
        if tokio::time::timeout(CLOSE_TIMEOUT, server.close_and_wait()).await.is_err() {
            diag::warn!("host: closing LAN server timed out after {CLOSE_TIMEOUT:?}");
        }
    }
    Ok(())
}

/// 控制端的 `Hello` 是否绕回了本机、且用户还没确认过要继续。
fn loop_to_refuse(hello: &stream_proto::ControlMessage, hooks: &dyn HostHooks) -> Option<stream_proto::LoopDetected> {
    let stream_proto::ControlMessage::Hello { chain, allow_loop: false, .. } = hello else {
        return None;
    };
    let own_id = hooks.store().secret_key().ok()?.public().to_string();
    stream_proto::find_loop(chain, &own_id, &hooks.local_name())
}

/// 绑定默认端口的重试窗口和间隔：旧循环刚退出时端口可能还没释放。
const BIND_RETRY_WINDOW: Duration = Duration::from_secs(2);
const BIND_RETRY_INTERVAL: Duration = Duration::from_millis(200);

/// 关端点的时限（端点关闭会等对端确认，不能无限等）。
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

async fn close_endpoint(ep: peerlink::tunnel::Endpoint) {
    if tokio::time::timeout(CLOSE_TIMEOUT, ep.close()).await.is_err() {
        diag::warn!("host: closing endpoint timed out after {CLOSE_TIMEOUT:?}");
    }
}

/// 绑定局域网监听：指定了端口（非 0）时，被占用先在 [`BIND_RETRY_WINDOW`] 内每 [`BIND_RETRY_INTERVAL`] 重试
/// （多半是上一个循环还没释放），仍不行才退到随机端口。绑定期间收到停止返回 `None`。
async fn bind_lan(port: u16, cancel: &CancellationToken) -> Option<Result<stream_proto::LanServer>> {
    use stream_proto::LanServer;
    let random = SocketAddr::from(([0, 0, 0, 0], 0));
    let bind_addr = SocketAddr::from(([0, 0, 0, 0], port));
    if bind_addr.port() != 0 {
        let started = tokio::time::Instant::now();
        loop {
            match LanServer::bind(bind_addr) {
                Ok(s) => return Some(Ok(s)),
                Err(err) if started.elapsed() < BIND_RETRY_WINDOW => {
                    diag::log!("host: port {} busy, retrying: {err:#}", bind_addr.port());
                    tokio::select! {
                        _ = cancel.cancelled() => return None,
                        _ = tokio::time::sleep(BIND_RETRY_INTERVAL) => {}
                    }
                }
                Err(err) => {
                    diag::warn!("host: port {} still busy, falling back to a random port: {err:#}", bind_addr.port());
                    break;
                }
            }
        }
    }
    Some(LanServer::bind(random).map_err(|err| anyhow::anyhow!("启动局域网监听失败：{err:#}")))
}

/// 告诉局域网对方“不行”（附原因），让答复先送到再断开；不占着调用方。
pub(crate) fn refuse_pending_lan(pending: &mut JoinSet<Option<Accepted>>) {
    let mut old = std::mem::take(pending);
    old.abort_all();
    tokio::spawn(async move {
        while let Some(joined) = old.join_next().await {
            if let Ok(Some(admission)) = joined {
                admission.conn.close(1u32.into(), &stream_proto::host_ended_reason("busy"));
            }
        }
    });
}

#[derive(Debug, PartialEq, Eq)]
enum UnpairedLan {
    /// 直接拒绝（给对方看的原因）
    Refuse(String),
    /// 弹窗问本机用户
    Ask,
}

/// 未配对的局域网来客既没配对、也不知道临时连接码，不管“临时连接要本机确认”怎么设，
/// 都必须本机用户点“允许”；无人值守（锁屏等）时直接拒绝。
fn unpaired_lan_policy(unattended: Result<(), String>) -> UnpairedLan {
    match unattended {
        Err(reason) => UnpairedLan::Refuse(reason),
        Ok(()) => UnpairedLan::Ask,
    }
}

/// 局域网直连：完成 QUIC 握手并核对对方身份。已配对设备直接通过；没配对的按 [`unpaired_lan_policy`]
/// 处理（同一时刻只弹一个确认窗口，已经有窗口在等时直接拒绝）。
/// 通过后在本任务中完成答复与 Hello 握手，再交回主循环。
async fn admit_lan(hooks: Arc<dyn HostHooks>, confirm_gate: Arc<Semaphore>, inc: quinn::Incoming) -> Option<Accepted> {
    let addr = inc.remote_address();
    let conn = match tokio::time::timeout(LAN_HANDSHAKE_TIMEOUT, inc).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            diag::warn!("host: LAN QUIC handshake from {addr} failed: {err:#}");
            return None;
        }
        Err(_) => {
            diag::warn!("host: LAN QUIC handshake from {addr} timed out");
            return None;
        }
    };
    let hs = match peerlink::lan_auth::identify(&conn, hooks.store(), &hooks.local_name()).await {
        Ok(hs) => hs,
        Err(err) => {
            diag::warn!("host: LAN connection from {addr} rejected: {err:#}");
            conn.close(1u32.into(), b"identify failed");
            return None;
        }
    };
    // 本机不能再接入（比如系统服务那边正被人控制）：不弹窗，直接带原因拒绝
    if let Err(reason) = hooks.may_accept() {
        diag::warn!("host: LAN connection from {addr} refused: {reason}");
        let _ = tokio::time::timeout(LAN_VERDICT_TIMEOUT, hs.finish(false, &reason)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        conn.close(1u32.into(), b"refused");
        return None;
    }
    let (ok, reason, label, paired, peer_id) = match &hs.peer {
        LanPeer::Paired(device) => (true, String::new(), format!("{}（{addr}）", device.name), true, Some(device.id)),
        LanPeer::Unpaired { .. } if stream_proto::quic::paired_lan_only(&conn) => {
            conn.close(1u32.into(), b"not paired");
            return None;
        }
        LanPeer::Unpaired { id, name } => {
            diag::log!("host: unpaired LAN connection from {addr}: {name} {id}");
            let label = format!("{name}（局域网，未配对）");
            match unpaired_lan_policy(hooks.unattended_check()) {
                UnpairedLan::Refuse(reason) => (false, reason, label, false, None),
                UnpairedLan::Ask => match confirm_gate.try_acquire() {
                    Err(_) => (false, "对方电脑正在处理另一个连接请求，请稍后再试".into(), label, false, None),
                    Ok(_permit) => {
                        let allowed = hooks.ask_allow(label.clone()).await;
                        (allowed, if allowed { String::new() } else { "对方电脑上的人没有允许".into() }, label, false, None)
                    }
                },
            }
        }
    };
    if ok {
        if let Err(reason) = hooks.may_accept() {
            let _ = hs.finish(false, &reason).await;
            return None;
        }
        if let Err(err) = hs.finish(true, "").await {
            diag::warn!("host: LAN handshake with {addr} failed: {err:#}");
            conn.close(1u32.into(), b"handshake failed");
            return None;
        }
        return open_control(conn, label, None, false, paired, peer_id).await;
    }
    diag::warn!("host: LAN connection from {addr} refused: {reason}");
    let _ = tokio::time::timeout(LAN_VERDICT_TIMEOUT, hs.finish(false, &reason)).await;
    // 让答复先送到对方再断开
    tokio::time::sleep(Duration::from_millis(300)).await;
    conn.close(1u32.into(), b"refused");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_restart_requires_two_consecutive_identical_changed_adapters() {
        let mut previous = None;
        for current in [None, Some("a"), None, Some("a"), Some("b")] {
            assert!(!confirmed_gpu_change(&mut previous, current.map(String::from)));
        }
        assert!(confirmed_gpu_change(&mut previous, Some("b".into())));
    }

    /// 关掉“临时连接要本机确认”也不能放过未配对的局域网来客：要么拒绝，要么问本机用户。
    #[cfg(target_os = "windows")]
    #[test]
    fn session_lease_is_exclusive_and_released_on_drop() {
        let name = format!(r"Local\GGYC.Test.{}", std::process::id());
        assert!(!SessionLease::exists(&name));
        let guard = SessionLease::named(&name).unwrap();
        assert!(SessionLease::exists(&name));
        assert!(SessionLease::named(&name).is_err());
        drop(guard);
        assert!(!SessionLease::exists(&name));
        assert!(SessionLease::named(&name).is_ok());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_session_lease_is_exclusive_and_released_on_drop() {
        let path = std::env::temp_dir().join(format!("ggyc-lease-{}", std::process::id()));
        assert!(!SessionLease::busy(&path));
        let lease = SessionLease::lock(path.clone()).unwrap();
        assert!(SessionLease::busy(&path));
        assert!(SessionLease::lock(path.clone()).is_err());
        drop(lease);
        assert!(!SessionLease::busy(&path));
        assert!(SessionLease::lock(path.clone()).is_ok());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn unpaired_lan_never_admitted_without_asking() {
        assert_eq!(unpaired_lan_policy(Ok(())), UnpairedLan::Ask);
        assert_eq!(unpaired_lan_policy(Err("锁屏了".into())), UnpairedLan::Refuse("锁屏了".into()));
    }
}
#[cfg(test)]
mod admission_tests;
