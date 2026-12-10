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
use iroh::endpoint::Connection;

use crate::{
    code::{CodeKind, ShortCode},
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

/// 常驻程序（图形界面）用的设备端点：主机、发起连接、在线探测、网络诊断、输入配对码全部共用这一个。
///
/// 同一个设备密钥同时开两个端点时，信令服务器只认其中一个，另一个收不到对方的回应，
/// 表现为“信令超时”；所以常驻程序必须只开一个。没人 `accept` 时，进来的连接握手不会完成，
/// 对方按超时处理（主机没开时在线探测显示离线）。显示配对码和临时连接码用的是由码推出的
/// 临时身份，另开端点，不受这个限制。
pub async fn bind_shared(store: &Store) -> Result<Endpoint> {
    net::bind(store.secret_key()?, &[ALPN_STREAM, ALPN_PING]).await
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
        if conn.alpn() != ALPN_STREAM {
            conn.close(1u32.into(), b"not streaming");
            continue;
        }
        sink(Event::Punching);
        diag::log!("tunnel: paired device {} ({}) connected via signaling, punching", device.name, device.id);

        let local_ips = net::lan_ips(endpoint);
        let outcome = answer_rounds(
            &conn,
            &local_ips,
            &transport,
            || peer_hints(store, &device),
            |result| remember_hints(store, &device, result),
        )
        .await;
        match outcome {
            Ok((tunnel, report)) => {
                sink(Event::Connected { device: device.name.clone(), addr: tunnel.peer_addr() });
                return Ok((device, tunnel, report));
            }
            Err(error) => sink(Event::TunnelFailed { device: device.name, error }),
        }
    }
}

/// 被动的一方：对方在同一条信令连接上一轮一轮地试，每轮开一条新的流；
/// 它放弃或断开时 `accept_bi` 出错，返回给 [`Event::TunnelFailed`] 用的说明。
async fn answer_rounds(
    conn: &Connection,
    local_ips: &[Ipv4Addr],
    transport: &Arc<quinn::TransportConfig>,
    hints: impl Fn() -> punch::PeerHints,
    remember: impl Fn(&Result<(Tunnel, PunchReport)>),
) -> std::result::Result<(Tunnel, PunchReport), String> {
    let mut rounds = 0u32;
    let mut last_err: Option<anyhow::Error> = None;
    loop {
        let Ok((mut tx, mut rx)) = conn.accept_bi().await else { break };
        rounds += 1;
        diag::log!("tunnel: punch round={rounds}");
        let established =
            punch::establish_with(&mut tx, &mut rx, false, local_ips, transport.clone(), &hints()).await;
        remember(&established);
        match established {
            Ok(done) => return Ok(done),
            Err(err) => {
                diag::log!("tunnel: punch round={rounds} failed: {err:#}");
                last_err = Some(err);
            }
        }
    }
    Err(match last_err {
        Some(err) => format!("{rounds} 轮都没有打通，最后一轮：\n{err:#}"),
        None => "对方没有发起打洞协商就断开了".to_string(),
    })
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
    diag::log!("tunnel: contacting {} ({}) via signaling", device.name, device.id);

    let conn = tokio::time::timeout(SIGNAL_TIMEOUT, endpoint.connect(device.id, ALPN_STREAM))
        .await
        .ok()
        .context("联系不上对方：信令超时，确认对方的主机程序正在运行并且能上网")?
        .context("联系不上对方，确认对方的主机程序正在运行")?;
    sink(Event::Exchanging);
    sink(Event::Punching);
    diag::log!("tunnel: reached {} ({}) via signaling, punching", device.name, device.id);

    let local_ips = net::lan_ips(endpoint);
    let (tunnel, report) = initiate_rounds(
        &conn,
        &local_ips,
        &transport,
        sink,
        || peer_hints(store, &device),
        |result| remember_hints(store, &device, result),
    )
    .await?;
    sink(Event::Connected { device: device.name.clone(), addr: tunnel.peer_addr() });
    Ok((device, tunnel, report))
}

/// 主动的一方：在信令连接上一轮一轮地开流打洞，能重试的失败换端口再试。
async fn initiate_rounds(
    conn: &Connection,
    local_ips: &[Ipv4Addr],
    transport: &Arc<quinn::TransportConfig>,
    sink: &Sink,
    hints: impl Fn() -> punch::PeerHints,
    remember: impl Fn(&Result<(Tunnel, PunchReport)>),
) -> Result<(Tunnel, PunchReport)> {
    let began = std::time::Instant::now();
    let mut round = 0u32;
    let established = loop {
        round += 1;
        sink(Event::PunchRound { round, max: MAX_ROUNDS });
        diag::log!("tunnel: punch round={round}");
        let hints = hints();
        let attempt = async {
            let (mut tx, mut rx) = conn.open_bi().await?;
            punch::establish_with(&mut tx, &mut rx, true, local_ips, transport.clone(), &hints).await
        }
        .await;
        remember(&attempt);
        let err = match attempt {
            Ok(done) => break Ok(done),
            Err(err) => err,
        };
        diag::log!("tunnel: punch round={round} failed: {err:#}");
        // 只有"地址都交换好了、包没打通"这种情况值得换端口重试；
        // 探测不到公网地址、两边都是对称型之类的结果重试也不会变。
        let retryable = err
            .downcast_ref::<PunchReport>()
            .is_some_and(|r| r.i_open.is_some() && matches!(r.stage, "punch" | "IPv6 direct"));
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
        Ok(done) => {
            conn.close(0u32.into(), b"done");
            Ok(done)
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

// ─── 临时连接 ─────────────────────────────────────────────────────────────────
//
// 被控方用临时连接码推出的临时身份上线（见 [`crate::code`]），控制方推出同一个身份去连。
// 连上之后控制方先在第一条流上出示口令和自己的名字，被控方核对口令、问过本机用户后回复是否允许，
// 之后和已配对设备一样一轮一轮打洞。双方都不把对方存进设备列表。

/// 临时连接码连续输错这么多次后，被控方应当换一个新码（[`accept_temp`] 返回 [`TempCodeExhausted`]）。
pub const MAX_TEMP_FAILURES: usize = 5;

/// 控制方等被控方点“允许”的时限。被控方那边的确认框应当比这个短。
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(serde::Serialize, serde::Deserialize)]
struct TempHello {
    token: String,
    name: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct TempVerdict {
    ok: bool,
    #[serde(default)]
    reason: String,
}

/// 用临时连接码连进来的一方。
#[derive(Debug, Clone)]
pub struct TempPeer {
    /// 对方自报的名字（没经过配对，只作显示用）。
    pub name: String,
    /// 对方的设备 ID。
    pub id: iroh::EndpointId,
}

/// 被控方询问本机用户是否允许：参数是对方自报的名字，返回是否允许。
pub type Approver =
    Arc<dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync>;

/// 临时连接码连续输错次数到了上限，调用方应当换一个新码。
#[derive(Debug)]
pub struct TempCodeExhausted;

impl std::fmt::Display for TempCodeExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "临时连接码连续 {MAX_TEMP_FAILURES} 次口令不对，需要换一个新码")
    }
}

impl std::error::Error for TempCodeExhausted {}

/// 被控方：用临时连接码推出的身份上线。和本机设备端点不冲突。
pub async fn bind_temp(code: &ShortCode) -> Result<Endpoint> {
    net::bind(code.secret_key(CodeKind::Temp), &[ALPN_STREAM]).await
}

/// 被控方：等下一个用临时连接码连进来、并经本机用户允许的控制方，打通直连通道。
///
/// 口令不对或用户拒绝时继续等；口令连续错到 [`MAX_TEMP_FAILURES`] 次返回 [`TempCodeExhausted`]。
pub async fn accept_temp(
    endpoint: &Endpoint,
    code: &ShortCode,
    approve: &Approver,
    transport: Arc<quinn::TransportConfig>,
    sink: &Sink,
) -> Result<(TempPeer, Tunnel, PunchReport)> {
    let token = code.token(CodeKind::Temp);
    let mut failures = 0usize;
    loop {
        let incoming = endpoint.accept().await.context("临时连接端点已关闭")?;
        let Ok(conn) = incoming.await else { continue };
        if conn.alpn() != ALPN_STREAM {
            conn.close(1u32.into(), b"not streaming");
            continue;
        }
        let Ok(Ok((mut tx, mut rx))) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await else {
            conn.close(1u32.into(), b"no hello");
            continue;
        };
        let hello: TempHello = match tokio::time::timeout(Duration::from_secs(10), net::read_frame(&mut rx)).await {
            Ok(Ok(hello)) => hello,
            _ => {
                conn.close(1u32.into(), b"bad hello");
                continue;
            }
        };
        let peer = TempPeer { name: hello.name.chars().take(64).collect(), id: conn.remote_id() };

        let verdict = if hello.token != token {
            failures += 1;
            diag::warn!("tunnel: incoming connection with wrong temp code ({failures}/{MAX_TEMP_FAILURES})");
            TempVerdict { ok: false, reason: "临时连接码不对".into() }
        } else {
            diag::log!("tunnel: {} ({}) connected with temp code, awaiting local approval", peer.name, peer.id);
            if approve(peer.name.clone()).await {
                TempVerdict { ok: true, reason: String::new() }
            } else {
                TempVerdict { ok: false, reason: "对方拒绝了这次连接".into() }
            }
        };
        let ok = verdict.ok;
        let _ = net::write_frame(&mut tx, &verdict).await;
        let _ = tx.finish();
        if !ok {
            // 等对方读完回复后自己断开
            let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
            if failures >= MAX_TEMP_FAILURES {
                return Err(TempCodeExhausted.into());
            }
            continue;
        }

        sink(Event::Punching);
        let local_ips = net::lan_ips(endpoint);
        match answer_rounds(&conn, &local_ips, &transport, punch::PeerHints::default, |_| {}).await {
            Ok((tunnel, report)) => {
                sink(Event::Connected { device: peer.name.clone(), addr: tunnel.peer_addr() });
                return Ok((peer, tunnel, report));
            }
            Err(error) => sink(Event::TunnelFailed { device: peer.name, error }),
        }
    }
}

/// 控制方：用对方给的临时连接码连过去，等对方允许后打通直连通道。
///
/// `endpoint` 用本机的设备端点即可（对方只看口令，不要求配对）。
pub async fn connect_temp(
    endpoint: &Endpoint,
    code: &str,
    my_name: &str,
    transport: Arc<quinn::TransportConfig>,
    sink: &Sink,
) -> Result<(Tunnel, PunchReport)> {
    let code = ShortCode::parse(code)?;
    let target = code.endpoint_id(CodeKind::Temp);
    sink(Event::Connecting { device: code.display() });
    diag::log!("tunnel: looking up peer by temp code (temp id {target})");

    let conn = tokio::time::timeout(SIGNAL_TIMEOUT, endpoint.connect(target, ALPN_STREAM))
        .await
        .ok()
        .context("找不到这个临时连接码对应的设备：确认码没输错，对方开着“允许远程控制”并且能上网")?
        .context("找不到这个临时连接码对应的设备：确认码没输错，对方开着“允许远程控制”")?;

    let (mut tx, mut rx) = conn.open_bi().await?;
    net::write_frame(&mut tx, &TempHello { token: code.token(CodeKind::Temp), name: my_name.to_string() }).await?;
    tx.finish()?;
    sink(Event::AwaitingApproval);
    let verdict: TempVerdict = tokio::time::timeout(APPROVAL_TIMEOUT, net::read_frame(&mut rx))
        .await
        .ok()
        .context("对方一直没有回应，可能没人在电脑前确认")?
        .context("对方断开了连接")?;
    if !verdict.ok {
        conn.close(0u32.into(), b"refused");
        bail!("{}", if verdict.reason.is_empty() { "对方拒绝了这次连接" } else { &verdict.reason });
    }

    sink(Event::Exchanging);
    sink(Event::Punching);
    diag::log!("tunnel: peer approved temp connection, punching");
    let local_ips = net::lan_ips(endpoint);
    let (tunnel, report) =
        initiate_rounds(&conn, &local_ips, &transport, sink, punch::PeerHints::default, |_| {}).await?;
    sink(Event::Connected { device: code.display(), addr: tunnel.peer_addr() });
    Ok((tunnel, report))
}
