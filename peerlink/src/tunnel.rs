//! 串流隧道：按设备身份找到已配对的对方，打洞建立一条直连的 QUIC 通道。
//!
//! 和文件传输一样，iroh 连接只做信令（按设备 ID 找人、用设备密钥互相认证、交换打洞用的
//! 候选地址，可能经过中继）；串流数据全部走 [`crate::punch`] 打通的直连通道，绝不经过中继。
//! 打洞失败就报错并给出诊断信息，不降级到中继转发。
//!
//! 认证链：iroh 连接由双方的设备密钥端到端认证 → 主机只接受设备列表里的设备 →
//! 直连通道的证书指纹和一次性口令都是经这条已认证的信令交换的。

use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
pub use iroh::Endpoint;

use crate::{
    events::{Event, Sink},
    net,
    punch::{self, PunchReport, Tunnel},
    store::{Device, Store},
};

pub const ALPN_STREAM: &[u8] = b"ggyc/stream/1";
/// 轻量在线探测 ALPN：用于界面刷新已配对设备的在线圆点，不触发打洞。
pub const ALPN_PING: &[u8] = b"ggyc/ping/1";

/// 经信令联系对方的时限（含找到对方和握手）。
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(20);
/// 控制端最多连续打洞这么多轮、这么久。每轮换一对新套接字，几秒钟一轮。
/// 实测单轮成功率只有三成左右，但能通的时候不到一秒就通，所以靠多试几轮把成功率堆上去。
const MAX_ROUNDS: u32 = 25;
const ROUNDS_BUDGET: Duration = Duration::from_secs(90);
const CLOSE_NOT_PAIRED: &[u8] = b"not paired";
const CLOSE_FAILED_PREFIX: &str = "failed: ";

/// 主机端的信令端点：在线等待已配对设备来建立串流隧道。
///
/// 同一个设备密钥同时只能有一个端点在线，所以主机运行期间不能同时执行配对命令。
pub async fn bind_host(store: &Store) -> Result<Endpoint> {
    net::bind(store.secret_key()?, &[ALPN_STREAM, ALPN_PING]).await
}

/// 轻量探测一台已配对设备的主机端是否在线（不触发打洞）。
pub async fn probe_online(endpoint: &Endpoint, id: iroh::EndpointId) -> bool {
    match tokio::time::timeout(Duration::from_secs(4), endpoint.connect(id, ALPN_PING)).await {
        Ok(Ok(conn)) => {
            conn.close(0u32.into(), b"ok");
            true
        }
        // 旧版主机只注册了 ALPN_STREAM，收到 ALPN_PING 会立即拒绝而非超时，也能证明在线
        Ok(Err(err)) if format!("{err:#}").to_ascii_lowercase().contains("alpn") => true,
        _ => false,
    }
}

/// 常驻程序（图形界面）用的信令端点：主机、连接、在线探测、网络诊断、配对全部共用这一个。
///
/// 同一个设备密钥同时开两个端点时，信令服务器只认其中一个，另一个收不到对方的回应，
/// 表现为“信令超时”；所以常驻程序必须只开一个。没人 `accept` 时，进来的连接握手不会完成，
/// 对方按超时处理（主机没开时在线探测显示离线）。
pub async fn bind_shared(store: &Store) -> Result<Endpoint> {
    net::bind(store.secret_key()?, &[ALPN_STREAM, ALPN_PING, net::ALPN_PAIR]).await
}

/// 控制端的信令端点：只发起连接，不接受连接。
pub async fn bind_client(store: &Store) -> Result<Endpoint> {
    net::bind(store.secret_key()?, &[]).await
}

/// 每台设备最多记住这么多个公网 IP（最近出现的排前面）。
const MAX_KNOWN_IPS: usize = 6;

/// 记在数据目录里的、关于一台设备的打洞线索。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct SavedHints {
    #[serde(default)]
    ips: Vec<Ipv4Addr>,
    #[serde(default)]
    last_port: Option<u16>,
    #[serde(default)]
    min_port: Option<u16>,
}

fn hints_path(store: &Store) -> std::path::PathBuf {
    store.dir().join("peer-hints.json")
}

fn load_hints(store: &Store) -> std::collections::HashMap<String, SavedHints> {
    std::fs::read(hints_path(store))
        .ok()
        .and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_default()
}

/// 上次和这台设备打洞时记下的线索。
fn peer_hints(store: &Store, device: &Device) -> punch::PeerHints {
    let saved = load_hints(store).remove(&device.id.to_string()).unwrap_or_default();
    punch::PeerHints { ips: saved.ips, last_port: saved.last_port, min_port: saved.min_port }
}

/// 把这次打洞里看到的对方公网地址记下来：它自己探测到的 IP，以及成功时实际连过来的 IP 和端口。
/// 记不下来不影响本次连接。
fn remember_hints(store: &Store, device: &Device, outcome: &Result<(Tunnel, PunchReport)>) {
    let public = |ip: &Ipv4Addr| !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified());
    let mut seen: Vec<Ipv4Addr> = Vec::new();
    let mut port = None;
    let report = match outcome {
        Ok((tunnel, report)) => {
            if let std::net::SocketAddr::V4(addr) = tunnel.peer_addr()
                && public(addr.ip())
            {
                seen.push(*addr.ip());
                port = Some(addr.port());
            }
            Some(report)
        }
        Err(err) => err.downcast_ref::<PunchReport>(),
    };
    let mut lowest = port;
    if let Some(side) = report.and_then(|r| r.peer.as_ref()) {
        seen.push(side.public_ip);
        // 对方是对称型时才有意义：映射固定的一方每次端口都不同，没有"起点"可言
        if side.nat != punch::NatKind::Fixed {
            lowest = side.ports.iter().copied().chain(port).min();
        }
    }
    seen.retain(public);
    if seen.is_empty() {
        return;
    }
    let mut all = load_hints(store);
    let entry = all.entry(device.id.to_string()).or_default();
    let before = entry.clone();
    for ip in seen.into_iter().rev() {
        entry.ips.retain(|known| *known != ip);
        entry.ips.insert(0, ip);
    }
    entry.ips.truncate(MAX_KNOWN_IPS);
    if port.is_some() {
        entry.last_port = port;
    }
    if let Some(low) = lowest {
        entry.min_port = Some(entry.min_port.map_or(low, |old| old.min(low)));
    }
    if *entry != before
        && let Ok(data) = serde_json::to_vec_pretty(&all)
    {
        let _ = std::fs::write(hints_path(store), data);
    }
}

/// 等下一台已配对的设备连进来并打通直连通道。
///
/// 未配对的设备被拒绝（报告 [`Event::Unpaired`]），单次打洞失败报告 [`Event::TunnelFailed`]，
/// 两种情况都继续等下一次。只有端点关闭时才返回错误。
pub async fn accept(
    endpoint: &Endpoint,
    store: &Store,
    transport: Arc<quinn::TransportConfig>,
    sink: &Sink,
) -> Result<(Device, Tunnel, PunchReport)> {
    loop {
        let incoming = endpoint.accept().await.context("信令端点已关闭")?;
        let Ok(conn) = incoming.await else { continue };
        let device = match store.find_by_id(conn.remote_id()) {
            Ok(Some(device)) => device,
            _ => {
                sink(Event::Unpaired { id: conn.remote_id().to_string() });
                conn.close(1u32.into(), CLOSE_NOT_PAIRED);
                continue;
            }
        };
        if conn.alpn() == ALPN_PING {
            conn.close(0u32.into(), b"pong");
            continue;
        }
        // 共用端点时也可能收到配对之类的连接，主机这边不处理
        if conn.alpn() != ALPN_STREAM {
            conn.close(1u32.into(), b"not streaming");
            continue;
        }
        sink(Event::Punching);
        diag::log!("tunnel: 已配对设备 {}（{}）经信令连进来，开始打洞", device.name, device.id);

        // 对方会在同一条信令连接上一轮一轮地试，每轮开一条新的流；它放弃或断开时这里的 accept_bi 出错。
        let local_ips = net::lan_ips(endpoint);
        let mut rounds = 0u32;
        let mut last_err: Option<anyhow::Error> = None;
        let outcome = loop {
            let Ok((mut tx, mut rx)) = conn.accept_bi().await else { break None };
            rounds += 1;
            diag::log!("tunnel: 第 {rounds} 轮打洞");
            let hints = peer_hints(store, &device);
            let established =
                punch::establish_with(&mut tx, &mut rx, false, &local_ips, transport.clone(), &hints).await;
            remember_hints(store, &device, &established);
            match established {
                Ok(done) => break Some(done),
                Err(err) => {
                    diag::log!("tunnel: 第 {rounds} 轮没有打通：{err:#}");
                    last_err = Some(err);
                }
            }
        };
        match outcome {
            Some((tunnel, report)) => {
                sink(Event::Connected { device: device.name.clone(), addr: tunnel.peer_addr() });
                return Ok((device, tunnel, report));
            }
            None => {
                let error = match last_err {
                    Some(err) => format!("{rounds} 轮都没有打通，最后一轮：\n{err:#}"),
                    None => "对方没有发起打洞协商就断开了".to_string(),
                };
                sink(Event::TunnelFailed { device: device.name, error });
            }
        }
    }
}

/// 连接一台已配对的设备（按名字或设备 ID 前缀查找），打通直连通道。
///
/// 失败时错误里带打洞诊断信息，可以用 `err.downcast_ref::<PunchReport>()` 取出。
pub async fn connect(
    endpoint: &Endpoint,
    store: &Store,
    device: &str,
    transport: Arc<quinn::TransportConfig>,
    sink: &Sink,
) -> Result<(Device, Tunnel, PunchReport)> {
    let device = store.find(device)?;
    sink(Event::Connecting { device: device.name.clone() });
    diag::log!("tunnel: 正在经信令联系 {}（{}）", device.name, device.id);

    let conn = tokio::time::timeout(SIGNAL_TIMEOUT, endpoint.connect(device.id, ALPN_STREAM))
        .await
        .ok()
        .context("联系不上对方：信令超时，确认对方的主机程序正在运行并且能上网")?
        .context("联系不上对方，确认对方的主机程序正在运行")?;
    sink(Event::Exchanging);
    sink(Event::Punching);
    diag::log!("tunnel: 经信令联系上 {}（{}），开始打洞", device.name, device.id);

    let local_ips = net::lan_ips(endpoint);
    let began = std::time::Instant::now();
    let mut round = 0u32;
    let established = loop {
        round += 1;
        sink(Event::PunchRound { round, max: MAX_ROUNDS });
        diag::log!("tunnel: 第 {round} 轮打洞");
        let hints = peer_hints(store, &device);
        let attempt = async {
            let (mut tx, mut rx) = conn.open_bi().await?;
            punch::establish_with(&mut tx, &mut rx, true, &local_ips, transport.clone(), &hints).await
        }
        .await;
        remember_hints(store, &device, &attempt);
        let err = match attempt {
            Ok(done) => break Ok(done),
            Err(err) => err,
        };
        diag::log!("tunnel: 第 {round} 轮没有打通：{err:#}");
        // 只有"地址都交换好了、包没打通"这种情况值得换端口重试；
        // 探测不到公网地址、两边都是对称型之类的结果重试也不会变。
        let retryable = err
            .downcast_ref::<PunchReport>()
            .is_some_and(|r| r.i_open.is_some() && matches!(r.stage, "打洞连接" | "IPv6 直连"));
        if !retryable
            || round >= MAX_ROUNDS
            || began.elapsed() >= ROUNDS_BUDGET
            || conn.close_reason().is_some()
        {
            break Err(err.context(format!("连续试了 {round} 轮（{} 秒）都没有打通", began.elapsed().as_secs())));
        }
        sink(Event::Retrying { error: format!("第 {round} 轮没有打通，换端口再试（最多 {MAX_ROUNDS} 轮）") });
    };
    match established {
        Ok((tunnel, report)) => {
            sink(Event::Connected { device: device.name.clone(), addr: tunnel.peer_addr() });
            conn.close(0u32.into(), b"done");
            Ok((device, tunnel, report))
        }
        Err(err) => {
            // 对方主动断开时，优先给出它的理由，而不是本端看到的读写错误
            let closed = tokio::time::timeout(Duration::from_millis(300), conn.closed()).await;
            if let Ok(iroh::endpoint::ConnectionError::ApplicationClosed(close)) = closed {
                let reason = String::from_utf8_lossy(&close.reason).to_string();
                if reason.as_bytes() == CLOSE_NOT_PAIRED {
                    bail!("对方的设备列表里没有本机，请重新配对");
                }
                if let Some(theirs) = reason.strip_prefix(CLOSE_FAILED_PREFIX) {
                    return Err(err.context(format!("对方报告：{theirs}")));
                }
            }
            Err(err)
        }
    }
}
