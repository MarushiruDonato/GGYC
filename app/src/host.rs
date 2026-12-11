//! Windows 被控端的主循环：等局域网直连、已配对设备的打洞直连、临时连接码连接，一次服务一个会话。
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
    time::Duration,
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

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// 被控循环需要外面提供的东西。
pub trait HostHooks: Send + Sync + 'static {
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
        if let Some(conn) = self.disconnect_peer.lock().unwrap().take() {
            conn.close(0u32.into(), &stream_proto::host_ended_reason("stop"));
        }
    }

    /// 断开当前连进来的人（被控循环接着等下一个）。
    pub fn disconnect_peer(&self) {
        if let Some(conn) = self.disconnect_peer.lock().unwrap().take() {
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
pub fn init_plugins() -> Result<()> {
    let dir = crate::backend::resolve_plugin_dir_auto()?;
    media_win::init_gstreamer(&dir)
}

/// 在 `rt` 上启动被控循环。循环结束（停止或出错）时状态报为 `Off` 或 `Error`。
pub fn spawn(rt: &tokio::runtime::Handle, hooks: Arc<dyn HostHooks>) -> HostHandle {
    let cancel = CancellationToken::new();
    let disconnect_peer: Arc<Mutex<Option<quinn::Connection>>> = Arc::new(Mutex::new(None));
    let (exit_tx, exited) = watch::channel(false);
    let handle = HostHandle { cancel: cancel.clone(), disconnect_peer: disconnect_peer.clone(), exited };
    hooks.set_status(HostStatus::Starting);
    rt.spawn(async move {
        let _guard = ExitGuard(exit_tx);
        let status = match run(hooks.clone(), cancel, disconnect_peer).await {
            Ok(()) => HostStatus::Off,
            Err(err) => HostStatus::Error(format!("{err:#}")),
        };
        hooks.set_status(status);
    });
    handle
}

/// 等到的一个连接：连接、显示用的对方名字、打洞通道（局域网直连没有）、是不是用临时连接码连的。
type Accepted = (quinn::Connection, String, Option<Tunnel>, bool);

/// 同时在握手、核对身份、等本机用户确认的局域网连接最多几条；再多的直接拒绝。
const MAX_PENDING_LAN: usize = 8;

/// 局域网 QUIC 握手的时限（quinn 自己也有空闲超时，这里兜底）。
const LAN_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// 连上后等控制端打开控制流、发出第一条消息的时限。
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);

/// 给主控端发放行答复的时限。
const LAN_VERDICT_TIMEOUT: Duration = Duration::from_secs(5);

/// 核对过身份、本机也同意放行，只差答复主控端的局域网连接。答复由主循环在确定接下来
/// 服务它的时候再发，保证同一时刻只放行一路会话。
struct LanAdmitted {
    conn: quinn::Connection,
    label: String,
    hs: peerlink::lan_auth::LanHandshake,
}

async fn run(
    hooks: Arc<dyn HostHooks>,
    cancel: CancellationToken,
    disconnect_peer: Arc<Mutex<Option<quinn::Connection>>>,
) -> Result<()> {
    use media_win::WinPipelineFactory;
    use stream_host::{HostSessionConfig, run_host_session_with};
    use stream_proto::LanServer;

    init_plugins()?;
    let config = hooks.config();

    // 局域网监听和发现、临时连接码端点由 hooks 决定开不开（装了系统服务时，界面里的兼容被控端
    // 一个都不开，默认端口全归服务）；这些开关只在启动时读一次
    let lan_on = hooks.lan_enabled();
    let temp_on = hooks.temp_enabled();
    let discovery_on = lan_on && hooks.discovery_enabled();

    let server: Option<LanServer> = if lan_on {
        match bind_lan(config.port, &cancel).await {
            Some(res) => Some(res?),
            None => return Ok(()),
        }
    } else {
        None
    };
    let lan_addr = server.as_ref().map(|s| s.local_addr().to_string()).unwrap_or_default();

    let p2p_sink: Sink = Arc::new(|ev| diag::log!("host-p2p: {ev:?}"));
    let signal = tokio::select! {
        _ = cancel.cancelled() => None,
        res = hooks.signal_endpoint() => Some(res),
    };
    let Some(signal) = signal else {
        if let Some(s) = &server {
            s.close();
        }
        return Ok(());
    };
    let mut p2p = match signal {
        Ok(ep) => Some(ep),
        Err(err) => {
            diag::warn!("host: P2P signaling endpoint failed to start (LAN direct only): {err:#}");
            None
        }
    };

    // 回答局域网里的自动发现请求，带上实际的串流端口和被控身份；被控循环停了就不再回答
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

    let factory = Arc::new(WinPipelineFactory);
    let cfg = HostSessionConfig {
        default_monitor: config.monitor,
        default_profile: config.default_preset.to_video_profile(),
        ..Default::default()
    };

    // 临时连接：用临时连接码推出的临时身份另开一个端点等人，和设备端点互不干扰
    let approver: peerlink::tunnel::Approver = {
        let hooks = hooks.clone();
        Arc::new(move |name: String| {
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
                hooks.ask_allow(name).await
            })
        })
    };
    let mut temp: Option<(peerlink::tunnel::Endpoint, ShortCode)> = None;
    let temp_changed = hooks.temp_code_changed();
    let mut last_listening: Option<HostStatus> = None;

    // 局域网直连的握手和准入放到单独的任务里做：慢连接、等本机用户点“允许”都不能卡住主循环
    // （否则别的接入方式和停止都没反应）。结果回到主循环，由主循环决定放行哪一个。
    let mut lan_pending: JoinSet<Option<LanAdmitted>> = JoinSet::new();
    // 同一时刻只弹一个“是否允许”窗口
    let confirm_gate = Arc::new(Semaphore::new(1));

    while !cancel.is_cancelled() {
        // 码换了（手动换、按天到期、口令错太多次、被用过）就用新码重新上线
        if temp_on {
            let code = hooks.temp_code();
            if temp.as_ref().map(|(_, c)| c) != Some(&code) {
                if let Some((ep, _)) = temp.take() {
                    close_endpoint(ep).await;
                }
                // 绑定期间收到停止也要马上退出
                let bound = tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = peerlink::tunnel::bind_temp(&code) => res,
                };
                match bound {
                    Ok(ep) => temp = Some((ep, code)),
                    Err(err) => diag::warn!("host: temp connection endpoint failed to start: {err:#}"),
                }
            }
        }

        let listening = HostStatus::Listening { lan_addr: lan_addr.clone(), p2p_online: p2p.is_some() };
        if Some(&listening) != last_listening.as_ref() {
            diag::log!("host: waiting for connections lan={lan_addr} p2p={} temp={}", p2p.is_some(), temp.is_some());
            last_listening = Some(listening.clone());
        }
        hooks.set_status(listening);

        let accepted: Option<Accepted> = tokio::select! {
            _ = cancel.cancelled() => break,
            _ = temp_changed.notified() => continue,
            // 定期回到循环开头，检查临时连接码是否按天到期
            _ = tokio::time::sleep(Duration::from_secs(600)) => continue,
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
                let Ok(Some(LanAdmitted { conn, label, hs })) = joined else { continue };
                // 核对期间可能已经有别的会话占上了（比如服务那边被人连了）：放行前再问一次
                if let Err(reason) = hooks.may_accept() {
                    diag::warn!("host: LAN connection {label} refused at admission: {reason}");
                    refuse_lan_later(conn, hs, reason);
                    continue;
                }
                match tokio::time::timeout(LAN_VERDICT_TIMEOUT, hs.finish(true, "")).await {
                    Ok(Ok(())) => Some((conn, label, None, false)),
                    Ok(Err(err)) => {
                        diag::warn!("host: LAN handshake with {} failed: {err:#}", conn.remote_address());
                        conn.close(1u32.into(), b"handshake failed");
                        continue;
                    }
                    Err(_) => {
                        diag::warn!("host: LAN handshake with {} timed out", conn.remote_address());
                        conn.close(1u32.into(), b"handshake timeout");
                        continue;
                    }
                }
            }
            res = async {
                match &temp {
                    Some((ep, code)) => peerlink::tunnel::accept_temp(ep, code, &approver, stream_transport_config(), &p2p_sink).await,
                    None => std::future::pending().await,
                }
            } => match res {
                Ok((peer, tunnel, _report)) => {
                    let label = format!("{}（临时连接）", peer.name);
                    Some((tunnel.conn.clone(), label, Some(tunnel), true))
                }
                Err(err) => {
                    if err.is::<peerlink::tunnel::TempCodeExhausted>() {
                        diag::warn!("host: temp code rotated automatically: {err}");
                        hooks.rotate_temp_code();
                    } else {
                        diag::warn!("host: stopped waiting for temp connections: {err:#}");
                        temp = None;
                    }
                    continue;
                }
            },
            res = async {
                match &p2p {
                    Some(ep) => peerlink::tunnel::accept(ep, hooks.store(), stream_transport_config(), &p2p_sink).await,
                    None => std::future::pending().await,
                }
            } => match res {
                Ok((dev, tunnel, _report)) => {
                    let peer = format!("{}（{}）", dev.name, tunnel.peer_addr());
                    Some((tunnel.conn.clone(), peer, Some(tunnel), false))
                }
                Err(err) => {
                    diag::warn!("host: P2P stopped waiting: {err:#}");
                    p2p = None;
                    continue;
                }
            }
        };
        let Some((conn, peer, tunnel, via_temp_code)) = accepted else {
            continue;
        };
        // 每接入一路会话前问一次 hooks（临时码和局域网在准入时也问过，这里兜底竞态，也覆盖已配对打洞）
        if let Err(reason) = hooks.may_accept() {
            diag::warn!("host: refused connection from {peer}: {reason}");
            conn.close(1u32.into(), &stream_proto::host_ended_reason("refused"));
            if let Some(t) = tunnel {
                t.close().await;
            }
            continue;
        }
        // 先读控制端的第一条消息：只来做网络测试的，陪它测完就接着等，不算“被控制”
        let opened = tokio::select! {
            _ = cancel.cancelled() => None,
            res = tokio::time::timeout(HELLO_TIMEOUT, stream_host::accept_control(&conn)) => match res {
                Ok(Ok(opened)) => Some(opened),
                Ok(Err(err)) => {
                    diag::warn!("host: {peer} did not open a control stream: {err:#}");
                    None
                }
                Err(_) => {
                    diag::warn!("host: {peer} did not say hello within {HELLO_TIMEOUT:?}");
                    None
                }
            },
        };
        let Some(opened) = opened else {
            conn.close(1u32.into(), b"no hello");
            if let Some(t) = tunnel {
                t.close().await;
            }
            continue;
        };
        // 控制链绕回了本机（本机连本机，或 A → B → A 这样绕回来）：先不开始，告诉控制端，
        // 由它问用户要不要继续（确认后会带 allow_loop 重新连）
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
        if opened.is_probe() {
            diag::log!("host: network test requested by {peer}");
            *disconnect_peer.lock().unwrap() = Some(conn.clone());
            let stream_host::OpenedControl { tx, rx, .. } = opened;
            tokio::select! {
                _ = cancel.cancelled() => {}
                res = stream_proto::probe::serve(conn.clone(), tx, rx) => {
                    if let Err(err) = res {
                        diag::warn!("host: network test with {peer} ended: {err:#}");
                    }
                }
            }
            *disconnect_peer.lock().unwrap() = None;
            conn.close(0u32.into(), b"probe done");
            if let Some(t) = tunnel {
                t.close().await;
            }
            diag::log!("host: network test with {peer} finished");
            continue;
        }

        // 开始服务这一路：其余还在核对、等确认的局域网连接一律作废（和以前一样，会话期间不接新的）
        refuse_pending_lan(&mut lan_pending);

        *disconnect_peer.lock().unwrap() = Some(conn.clone());
        hooks.set_status(HostStatus::Controlled {
            peer: peer.clone(),
            since_unix: now_unix_secs(),
            lan_addr: lan_addr.clone(),
            chain,
        });
        diag::log!("host: controller connected: {peer}");

        // 无人操作自动断开计时
        let config = hooks.config();
        let idle_mins = config.idle_disconnect_mins;
        let mut session = tokio::spawn(run_host_session_with(conn.clone(), opened, factory.clone(), cfg.clone()));

        tokio::select! {
            _ = &mut session => {}
            _ = cancel.cancelled() => {
                conn.close(0u32.into(), &stream_proto::host_ended_reason("stopped"));
                let _ = session.await;
            }
            _ = async {
                if idle_mins > 0 {
                    tokio::time::sleep(Duration::from_secs(u64::from(idle_mins) * 60)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                diag::warn!("host: session hit {idle_mins} min safety limit, disconnecting");
                conn.close(0u32.into(), &stream_proto::host_ended_reason("idle-timeout"));
                let _ = session.await;
            }
        }
        *disconnect_peer.lock().unwrap() = None;
        diag::log!("host: controller disconnected: {peer}");
        if let Some(t) = tunnel {
            t.close().await;
        }
        // 设置为“每次连接后换”时，用过的临时连接码作废
        if via_temp_code && config.temp_code_rotation == TempCodeRotation::EachSession {
            hooks.rotate_temp_code();
        }
    }

    // 收尾：关掉所有端点并等它们真正关完，端口才能马上被下一个循环重新绑定
    refuse_pending_lan(&mut lan_pending);
    if let Some(d) = discovery {
        d.abort();
        let _ = d.await;
    }
    // 信令端点（p2p）是 `hooks.signal_endpoint()` 借来的、全进程共享的（界面里主动连接、在线探测、
    // 诊断、配对都在用），只放掉自己这份引用，不能关；临时码端点和局域网监听是本循环独占的，才关
    drop(p2p.take());
    if let Some((ep, _)) = temp.take() {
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
    let random: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let bind_addr: SocketAddr = format!("0.0.0.0:{port}").parse().unwrap_or_else(|_| "0.0.0.0:50680".parse().unwrap());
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
fn refuse_lan_later(conn: quinn::Connection, hs: peerlink::lan_auth::LanHandshake, reason: String) {
    tokio::spawn(async move {
        let _ = tokio::time::timeout(LAN_VERDICT_TIMEOUT, hs.finish(false, &reason)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        conn.close(1u32.into(), b"refused");
    });
}

/// 作废所有还没放行的局域网连接：已经核对完的告诉对方“正忙”，还在进行的直接取消（连接随之关闭）。
fn refuse_pending_lan(pending: &mut JoinSet<Option<LanAdmitted>>) {
    // 整个集合换出来：abort 对已经跑完（或正好在 abort 时跑完）的任务不起作用，它们的放行结果
    // 要是留在主循环的集合里，会话结束后会被 join_next 取出来直接放行
    let mut old = std::mem::take(pending);
    old.abort_all();
    tokio::spawn(async move {
        while let Some(joined) = old.join_next().await {
            if let Ok(Some(LanAdmitted { conn, hs, .. })) = joined {
                refuse_lan_later(conn, hs, "对方电脑正在被别人控制".into());
            }
        }
    });
}

/// 未配对的局域网来客要怎么处理。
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
/// 通过时返回待答复的连接（由主循环答复）；拒绝时已经答复并断开，返回 `None`。
async fn admit_lan(hooks: Arc<dyn HostHooks>, confirm_gate: Arc<Semaphore>, inc: quinn::Incoming) -> Option<LanAdmitted> {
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
    let (ok, reason, label) = match &hs.peer {
        LanPeer::Paired(device) => (true, String::new(), format!("{}（{addr}）", device.name)),
        LanPeer::Unpaired { id, name } => {
            diag::log!("host: unpaired LAN connection from {addr}: {name} {id}");
            let label = format!("{name}（局域网，未配对）");
            match unpaired_lan_policy(hooks.unattended_check()) {
                UnpairedLan::Refuse(reason) => (false, reason, label),
                UnpairedLan::Ask => match confirm_gate.try_acquire() {
                    Err(_) => (false, "对方电脑正在处理另一个连接请求，请稍后再试".into(), label),
                    Ok(_permit) => {
                        let allowed = hooks.ask_allow(label.clone()).await;
                        (allowed, if allowed { String::new() } else { "对方电脑上的人没有允许".into() }, label)
                    }
                },
            }
        }
    };
    if ok {
        return Some(LanAdmitted { conn, label, hs });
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

    /// 关掉“临时连接要本机确认”也不能放过未配对的局域网来客：要么拒绝，要么问本机用户。
    #[test]
    fn unpaired_lan_never_admitted_without_asking() {
        assert_eq!(unpaired_lan_policy(Ok(())), UnpairedLan::Ask);
        assert_eq!(unpaired_lan_policy(Err("锁屏了".into())), UnpairedLan::Refuse("锁屏了".into()));
    }
}
