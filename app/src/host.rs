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
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use peerlink::{Sink, Store, code::ShortCode, lan_auth::LanPeer, punch::Tunnel};
use stream_proto::stream_transport_config;
use tokio::sync::Notify;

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
    /// 弹窗问本机用户是否允许 `name` 连进来
    fn ask_allow(&self, name: String) -> BoxFuture<bool>;
    /// 已配对设备找本机用的信令端点（被控身份）
    fn signal_endpoint(&self) -> BoxFuture<Result<peerlink::tunnel::Endpoint>>;
}

/// 运行中的被控循环。
pub struct HostHandle {
    stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    disconnect_peer: Arc<Mutex<Option<quinn::Connection>>>,
}

impl HostHandle {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(conn) = self.disconnect_peer.lock().unwrap().take() {
            conn.close(0u32.into(), &stream_proto::host_ended_reason("stop"));
        }
        self.stop_notify.notify_waiters();
    }

    /// 断开当前连进来的人（被控循环接着等下一个）。
    pub fn disconnect_peer(&self) {
        if let Some(conn) = self.disconnect_peer.lock().unwrap().take() {
            conn.close(0u32.into(), &stream_proto::host_ended_reason("disconnect"));
        }
    }
}

/// 加载被控端要用的 GStreamer 插件（采集和编码）。
pub fn init_plugins() -> Result<()> {
    let dir = crate::backend::resolve_plugin_dir_auto()?;
    media_win::init_gstreamer(&dir)
}

/// 在 `rt` 上启动被控循环。循环结束（停止或出错）时状态报为 `Off` 或 `Error`。
pub fn spawn(rt: &tokio::runtime::Handle, hooks: Arc<dyn HostHooks>) -> HostHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_notify = Arc::new(Notify::new());
    let disconnect_peer: Arc<Mutex<Option<quinn::Connection>>> = Arc::new(Mutex::new(None));
    let handle =
        HostHandle { stop: stop.clone(), stop_notify: stop_notify.clone(), disconnect_peer: disconnect_peer.clone() };
    hooks.set_status(HostStatus::Starting);
    rt.spawn(async move {
        let status = match run(hooks.clone(), stop, stop_notify, disconnect_peer).await {
            Ok(()) => HostStatus::Off,
            Err(err) => HostStatus::Error(format!("{err:#}")),
        };
        hooks.set_status(status);
    });
    handle
}

/// 等到的一个连接：连接、显示用的对方名字、打洞通道（局域网直连没有）、是不是用临时连接码连的。
type Accepted = (quinn::Connection, String, Option<Tunnel>, bool);

async fn run(
    hooks: Arc<dyn HostHooks>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    disconnect_peer: Arc<Mutex<Option<quinn::Connection>>>,
) -> Result<()> {
    use media_win::WinPipelineFactory;
    use stream_host::{HostSessionConfig, run_host_session};
    use stream_proto::LanServer;

    init_plugins()?;
    let config = hooks.config();

    let bind_addr: SocketAddr =
        format!("0.0.0.0:{}", config.port).parse().unwrap_or_else(|_| "0.0.0.0:50680".parse().unwrap());
    let server = match LanServer::bind(bind_addr) {
        Ok(s) => s,
        Err(_) => LanServer::bind("0.0.0.0:0".parse().unwrap())
            .map_err(|err| anyhow::anyhow!("启动局域网监听失败：{err:#}"))?,
    };
    let lan_addr = server.local_addr().to_string();

    let p2p_sink: Sink = Arc::new(|ev| diag::log!("host-p2p: {ev:?}"));
    let mut p2p = match hooks.signal_endpoint().await {
        Ok(ep) => Some(ep),
        Err(err) => {
            diag::warn!("host: P2P signaling endpoint failed to start (LAN direct only): {err:#}");
            None
        }
    };

    // 回答局域网里的自动发现请求，带上实际的串流端口和被控身份；被控循环停了就不再回答
    let discovery = {
        let announce = stream_proto::discovery::Announce {
            name: hooks.local_name(),
            device_id: hooks.store().secret_key().map(|k| k.public().to_string()).unwrap_or_default(),
            port: server.local_addr().port(),
        };
        tokio::spawn(async move {
            if let Err(err) = stream_proto::discovery::serve(announce).await {
                diag::warn!("host: LAN discovery unavailable (manual IP connect still works): {err:#}");
            }
        })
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

    while !stop.load(Ordering::Relaxed) {
        // 码换了（手动换、按天到期、口令错太多次、被用过）就用新码重新上线
        let code = hooks.temp_code();
        if temp.as_ref().map(|(_, c)| c) != Some(&code) {
            if let Some((ep, _)) = temp.take() {
                ep.close().await;
            }
            match peerlink::tunnel::bind_temp(&code).await {
                Ok(ep) => temp = Some((ep, code)),
                Err(err) => diag::warn!("host: temp connection endpoint failed to start: {err:#}"),
            }
        }

        let listening = HostStatus::Listening { lan_addr: lan_addr.clone(), p2p_online: p2p.is_some() };
        if Some(&listening) != last_listening.as_ref() {
            diag::log!("host: waiting for connections lan={lan_addr} p2p={} temp={}", p2p.is_some(), temp.is_some());
            last_listening = Some(listening.clone());
        }
        hooks.set_status(listening);

        let accepted: Option<Accepted> = tokio::select! {
            _ = stop_notify.notified() => break,
            _ = temp_changed.notified() => continue,
            // 定期回到循环开头，检查临时连接码是否按天到期
            _ = tokio::time::sleep(Duration::from_secs(600)) => continue,
            incoming = server.accept() => {
                let Some(inc) = incoming else { break };
                let Ok(conn) = inc.await else { continue };
                match admit_lan(hooks.as_ref(), &conn).await {
                    Some(label) => Some((conn, label, None, false)),
                    None => continue,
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

        *disconnect_peer.lock().unwrap() = Some(conn.clone());
        hooks.set_status(HostStatus::Controlled { peer: peer.clone(), since_unix: now_unix_secs(), lan_addr: lan_addr.clone() });
        diag::log!("host: controller connected: {peer}");

        // 无人操作自动断开计时
        let config = hooks.config();
        let idle_mins = config.idle_disconnect_mins;
        let mut session = tokio::spawn(run_host_session(conn.clone(), factory.clone(), cfg.clone()));

        tokio::select! {
            _ = &mut session => {}
            _ = stop_notify.notified() => {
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

    discovery.abort();
    drop(p2p);
    if let Some((ep, _)) = temp.take() {
        ep.close().await;
    }
    server.close();
    Ok(())
}

/// 局域网直连：核对对方身份。已配对设备直接放行；没配对的按临时连接对待（锁屏时拒绝，
/// 按设置弹窗确认）。放行时返回显示用的名字，拒绝时已经断开连接，返回 `None`。
async fn admit_lan(hooks: &dyn HostHooks, conn: &quinn::Connection) -> Option<String> {
    let addr = conn.remote_address();
    let hs = match peerlink::lan_auth::identify(conn, hooks.store()).await {
        Ok(hs) => hs,
        Err(err) => {
            diag::warn!("host: LAN connection from {addr} rejected: {err:#}");
            conn.close(1u32.into(), b"identify failed");
            return None;
        }
    };
    let (ok, reason, label) = match &hs.peer {
        LanPeer::Paired(device) => (true, String::new(), format!("{}（{addr}）", device.name)),
        LanPeer::Unpaired { id, name } => {
            diag::log!("host: unpaired LAN connection from {addr}: {name} {id}");
            let label = format!("{name}（局域网，未配对）");
            match hooks.unattended_check() {
                Err(reason) => (false, reason, label),
                Ok(()) if !hooks.config().temp_require_confirm => (true, String::new(), label),
                Ok(()) => {
                    let allowed = hooks.ask_allow(label.clone()).await;
                    (allowed, if allowed { String::new() } else { "对方电脑上的人没有允许".into() }, label)
                }
            }
        }
    };
    if let Err(err) = hs.finish(ok, &reason).await {
        diag::warn!("host: LAN handshake with {addr} failed: {err:#}");
        return None;
    }
    if !ok {
        diag::warn!("host: LAN connection from {addr} refused: {reason}");
        // 让答复先送到对方再断开
        tokio::time::sleep(Duration::from_millis(300)).await;
        conn.close(1u32.into(), b"refused");
        return None;
    }
    Some(label)
}
