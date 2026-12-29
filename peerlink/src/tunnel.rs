//! 串流隧道：按设备身份找到已配对的对方，打洞建立一条直连的 QUIC 通道。
//!
//! iroh 连接只做信令（按设备 ID 找人、用设备密钥互相认证、交换打洞用的候选地址，
//! 可能经过中继）；串流数据全部走 [`crate::punch`] 打通的直连通道，绝不经过中继。
//! 打洞失败就报错并给出诊断信息，不降级到中继转发。
//!
//! 认证链：iroh 连接由双方的设备密钥端到端认证 → 主机只接受设备列表里的设备 →
//! 直连通道的证书指纹和一次性口令都是经这条已认证的信令交换的。

use std::{
    net::{Ipv4Addr, SocketAddrV4},
    sync::Arc,
    time::Duration,
};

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

mod lan;
mod listener;
pub use listener::{
    ALPN_PRESENCE, ALPN_PRESENCE_FEATURES, ALPN_PRESENCE_INFO, Availability, Listener, PeerInfo, ProbeResult, StreamRequest, probe_device, probe_presence,
    signaling_online,
};

pub const ALPN_STREAM: &[u8] = b"ggyc/stream/1";
/// 文件传输。和串流用同样的打洞流程，另开一条直连通道。
pub const ALPN_FILES: &[u8] = b"ggyc/files/1";
/// 轻量在线探测 ALPN：用于界面刷新已配对设备的在线圆点，不触发打洞。
pub const ALPN_PING: &[u8] = b"ggyc/ping/1";

/// 经信令联系对方的时限（含找到对方和握手）。
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(20);
/// 控制端最多连续打洞这么多轮、这么久。每轮换一对新套接字，几秒钟一轮。
/// 实测单轮成功率只有三成左右，但能通的时候不到一秒就通，所以靠多试几轮把成功率堆上去。
const MAX_ROUNDS: u32 = 25;
const ROUNDS_BUDGET: Duration = Duration::from_secs(90);
/// 靠扫描端口打洞的网络最多打这么多轮：每轮约 10 秒、几千个包，一轮的成功率已经很高，
/// 多试的意义不大，还会给路由器添负担。
const MAX_SCAN_ROUNDS: u32 = 3;
/// 有一轮 IPv6 没连上之后，接下来这么多轮不再试 IPv6，免得每轮都先白等。
const V6_SKIP_ROUNDS: u32 = 4;
const CLOSE_NOT_PAIRED: &[u8] = b"not paired";
const CLOSE_FAILED_PREFIX: &str = "failed: ";

/// 主机端的信令端点：在线等待已配对设备来建立串流隧道。
///
/// 同一个设备密钥同时只能有一个端点在线，所以主机运行期间不能同时执行配对命令。
pub async fn bind_host(store: &Store) -> Result<Endpoint> {
    net::bind(store.secret_key()?, &[ALPN_STREAM, ALPN_FILES, ALPN_PRESENCE_FEATURES, ALPN_PRESENCE_INFO, ALPN_PRESENCE, ALPN_PING]).await
}

/// 常驻程序（图形界面）用的设备端点：主机、发起连接、在线探测、网络诊断、输入配对码全部共用这一个。
///
/// 同一个设备密钥同时开两个端点时，信令服务器只认其中一个，另一个收不到对方的回应，
/// 表现为“信令超时”；所以常驻程序必须只开一个。没人接听时，进来的连接握手不会完成，
/// 对方按超时处理（主机没开时无法确认可达）。显示配对码和临时连接码用的是由码推出的
/// 临时身份，另开端点，不受这个限制。
pub use bind_host as bind_shared;

/// 控制端的信令端点：只发起连接，不接受连接。
pub async fn bind_client(store: &Store) -> Result<Endpoint> {
    net::bind(store.secret_key()?, &[]).await
}

/// 每台设备最多记住这么多个公网 IP（最近出现的排前面）。
const MAX_KNOWN_IPS: usize = 6;

/// 端口线索（`last_port`、`min_port`）多久没有被新的观测确认就作废。
const PORT_HINT_TTL: Duration = Duration::from_secs(3 * 24 * 3600);
/// 新观测到的最小端口比记下的起点高出这么多，就认为对方 NAT 的起点已经变了（路由器重启、
/// 换了线路），改记新值。不然起点只减不增，一次偏低的观测会永远拖着开门方往低处发包。
const MIN_PORT_RAISE_GAP: u16 = 256;

/// 记在数据目录里的、关于一台设备的打洞线索。
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct SavedHints {
    #[serde(default)]
    ips: Vec<Ipv4Addr>,
    #[serde(default)]
    last_port: Option<u16>,
    #[serde(default)]
    min_port: Option<u16>,
    /// 端口线索最近一次被观测确认的时间（Unix 秒）。旧版本写的文件没有这一项，端口线索按已过期处理。
    #[serde(default)]
    ports_at: Option<u64>,
    /// 局域网直连用的地址，见 [`lan`]。
    #[serde(default)]
    lan: Option<lan::SavedLan>,
}

impl SavedHints {
    /// 端口线索在 `now` 时是否还有效。
    fn ports_fresh(&self, now: u64) -> bool {
        self.ports_at.is_some_and(|at| now.saturating_sub(at) <= PORT_HINT_TTL.as_secs())
    }

    fn to_hints(&self, now: u64) -> punch::PeerHints {
        let fresh = self.ports_fresh(now);
        punch::PeerHints {
            ips: self.ips.clone(),
            last_port: self.last_port.filter(|_| fresh),
            min_port: self.min_port.filter(|_| fresh),
            skip_v6: false,
        }
    }

    /// 按一次打洞里看到的对方端口更新端口线索。
    ///
    /// 只有对方是对称型 NAT 时端口线索才有意义（开门方只在对方是对称型时用它）：
    /// 对方映射固定时清掉旧线索。记下的起点只在更低、或者新观测明显更高（起点已经变了）时更新，
    /// 并且带时间戳，长期没有新观测就过期。
    fn observe_ports(&mut self, seen: &PortsSeen, now: u64) {
        if !seen.symmetric {
            self.last_port = None;
            self.min_port = None;
            self.ports_at = None;
            return;
        }
        if !self.ports_fresh(now) {
            self.last_port = None;
            self.min_port = None;
        }
        let Some(low) = seen.ports.iter().copied().chain(seen.connected).min() else { return };
        self.min_port = Some(match self.min_port {
            Some(old) if low >= old && low - old <= MIN_PORT_RAISE_GAP => old,
            _ => low,
        });
        if seen.connected.is_some() {
            self.last_port = seen.connected;
        }
        self.ports_at = Some(now);
    }
}

/// 一次打洞里看到的对方端口。
#[derive(Debug, Default)]
struct PortsSeen {
    /// 对方是不是对称型 NAT
    symmetric: bool,
    /// 对方报告的、各 STUN 服务器看到的公网端口
    ports: Vec<u16>,
    /// 打通时对方实际使用的公网端口
    connected: Option<u16>,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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

/// 加锁改打洞线索，`edit` 返回有没有变化。记不下来不影响本次连接。
fn update_hints(store: &Store, edit: impl FnOnce(&mut std::collections::HashMap<String, SavedHints>) -> bool) {
    let Ok(_lock) = store.lock() else { return };
    let mut all = load_hints(store);
    if edit(&mut all)
        && let Ok(data) = serde_json::to_vec_pretty(&all)
        && let Err(err) = crate::store::write_atomic(&hints_path(store), &data)
    {
        diag::warn!("tunnel: failed to persist peer hints: {err:#}");
    }
}

/// 上次和这台设备打洞时记下的线索。
fn peer_hints(store: &Store, device: &Device) -> punch::PeerHints {
    let saved = load_hints(store).remove(&device.id.to_string()).unwrap_or_default();
    saved.to_hints(unix_now())
}

/// 把这次打洞里看到的对方公网地址记下来：它自己探测到的 IP，以及成功时实际连过来的 IP 和端口。
/// 记不下来不影响本次连接。
fn remember_hints(store: &Store, device: &Device, outcome: &Result<(Tunnel, PunchReport)>) {
    let connected = match outcome {
        Ok((tunnel, _)) => match tunnel.peer_addr() {
            std::net::SocketAddr::V4(addr) => Some(addr),
            std::net::SocketAddr::V6(_) => None,
        },
        Err(_) => None,
    };
    let report = match outcome {
        Ok((_, report)) => Some(report),
        Err(err) => err.downcast_ref::<PunchReport>(),
    };
    let Some((seen, ports)) = observe(connected, report) else { return };
    update_hints(store, |all| {
        let count = all.len();
        let key = device.id.to_string();
        // 顺手去掉已经取消配对的设备的线索，文件不会随配对过的设备越积越多。读不到设备列表时不动。
        if let Ok(devices) = store.devices() {
            all.retain(|id, _| *id == key || devices.iter().any(|d| d.id.to_string() == *id));
        }
        let pruned = all.len() != count;
        let entry = all.entry(key).or_default();
        let before = entry.clone();
        merge_observation(entry, seen, ports.as_ref(), unix_now());
        pruned || *entry != before
    });
}

/// 从一次打洞的结果里取出对方的公网 IP（最先出现的排前面）和端口观测。
///
/// `connected` 是打通时对方实际使用的地址。返回 None 表示没有看到对方的公网 IP，什么也不用记。
/// 端口观测为 None 表示不知道对方的 NAT 类型（没走到交换地址那一步），不动端口线索。
fn observe(connected: Option<SocketAddrV4>, report: Option<&PunchReport>) -> Option<(Vec<Ipv4Addr>, Option<PortsSeen>)> {
    let public = |ip: &Ipv4Addr| !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified());
    let mut seen: Vec<Ipv4Addr> = Vec::new();
    // 局域网直连时对方的地址不是公网地址，端口和对方的 NAT 无关
    let connected = connected.filter(|addr| public(addr.ip()));
    if let Some(addr) = connected {
        seen.push(*addr.ip());
    }
    let mut ports = None;
    if let Some(side) = report.and_then(|r| r.peer.as_ref()) {
        seen.push(side.public_ip);
        seen.extend(&side.other_ips);
        // 对方是对称型时端口线索才有意义：映射固定的一方没有"起点"可言，开门方也用不上
        ports = Some(PortsSeen {
            symmetric: side.nat != punch::NatKind::Fixed,
            ports: side.ports.clone(),
            connected: connected.map(|addr| addr.port()),
        });
    }
    seen.retain(public);
    if seen.is_empty() {
        return None;
    }
    Some((seen, ports))
}

/// 把一次观测并进记下的线索。
fn merge_observation(entry: &mut SavedHints, seen: Vec<Ipv4Addr>, ports: Option<&PortsSeen>, now: u64) {
    for ip in seen.into_iter().rev() {
        entry.ips.retain(|known| *known != ip);
        entry.ips.insert(0, ip);
    }
    entry.ips.truncate(MAX_KNOWN_IPS);
    if let Some(ports) = ports {
        entry.observe_ports(ports, now);
    }
}

impl StreamRequest {
    /// Keep polling the listener while this request negotiates a direct tunnel.
    pub async fn establish(self, transport: Arc<quinn::TransportConfig>) -> Option<(Device, Tunnel, PunchReport)> {
        let Self { conn, device, store, sink, endpoint } = self;
        sink(Event::Punching);
        diag::log!("tunnel: paired device {} ({}) connected via signaling, punching", device.name, device.id);
        let outcome = answer_rounds(
            &conn,
            &net::lan_ips(&endpoint),
            &transport,
            || peer_hints(&store, &device),
            |result| remember_hints(&store, &device, result),
        ).await;
        match outcome {
            Ok((tunnel, report)) => {
                // A punch can take up to 90 seconds. The user may have
                // revoked the controller while negotiation was in progress.
                if let Err(error) = check_pairing(&store, &device) {
                    tunnel.conn.close(1u32.into(), CLOSE_NOT_PAIRED);
                    sink(Event::TunnelFailed { device: device.name, error: error.to_string() });
                    return None;
                }
                sink(Event::Connected { device: device.name.clone(), addr: tunnel.peer_addr() });
                Some((device, tunnel, report))
            }
            Err(error) => {
                sink(Event::TunnelFailed { device: device.name, error });
                None
            }
        }
    }
}

/// 在总时限剩下的时间里打一轮。到点时带上之前一轮的诊断，不然只剩一句超时。
async fn punch_within<T>(left: Duration, round: u32, last: &mut Option<anyhow::Error>, attempt: impl Future<Output = T>) -> Result<T> {
    tokio::time::timeout(left, attempt).await.map_err(|_| match last.take() {
        Some(err) => err.context(format!("打洞协商超时：第 {round} 轮没有做完，下面是之前一轮的结果")),
        None => anyhow::anyhow!("打洞协商超时"),
    })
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
    let (mut rounds, mut scans) = (0u32, 0u32);
    let mut last_err: Option<anyhow::Error> = None;
    let began = std::time::Instant::now();
    // 旧版的发起方不知道要少试几轮，这里替它停下
    while rounds < MAX_ROUNDS && scans < MAX_SCAN_ROUNDS && began.elapsed() < ROUNDS_BUDGET {
        let wait = SIGNAL_TIMEOUT.min(ROUNDS_BUDGET.saturating_sub(began.elapsed()));
        let Ok(Ok((mut tx, mut rx))) = tokio::time::timeout(wait, conn.accept_bi()).await else { break };
        rounds += 1;
        diag::log!("tunnel: punch round={rounds}");
        let established = punch_within(ROUNDS_BUDGET.saturating_sub(began.elapsed()), rounds, &mut last_err,
            punch::establish_with(&mut tx, &mut rx, false, local_ips, transport.clone(), &hints())).await
            .map_err(|err| format!("{err:#}"))?;
        remember(&established);
        match established {
            Ok(done) => return Ok(done),
            Err(err) => {
                diag::log!("tunnel: punch round={rounds} failed: {err:#}");
                scans += u32::from(err.downcast_ref::<PunchReport>().is_some_and(|r| r.scan));
                last_err = Some(err);
            }
        }
    }
    Err(match last_err {
        Some(err) => format!("{rounds} 轮都没有打通，最后一轮：\n{err:#}"),
        None => "对方没有发起打洞协商就断开了".to_string(),
    })
}

fn check_pairing(store: &Store, original: &Device) -> Result<()> {
    if store.paired_host(original.id)?.paired_at_ns != original.paired_at_ns {
        bail!("设备已重新配对，请重新连接");
    }
    Ok(())
}

/// Desktop and Android share the same routing policy. Neither future is
/// polled until needed. Local discovery cannot replace pairing or redirect
/// the authenticated fallback to a different identity.
pub async fn connect_prefer_lan(
    store: &Store, id: iroh::EndpointId, my_name: &str,
    candidate: impl Future<Output = Result<(quinn::Endpoint, quinn::Connection)>>,
    signaling: impl Future<Output = Result<Endpoint>>,
    transport: Arc<quinn::TransportConfig>, sink: &Sink,
) -> Result<Tunnel> {
    Ok(prefer_lan(store, id, my_name, candidate, signaling, ALPN_STREAM, transport, sink).await?.0)
}

/// 同 [`connect_prefer_lan`]，另外带回打洞诊断信息；局域网直连时没有打洞，是 None。
pub async fn connect_prefer_lan_report(
    store: &Store, id: iroh::EndpointId, my_name: &str,
    candidate: impl Future<Output = Result<(quinn::Endpoint, quinn::Connection)>>,
    signaling: impl Future<Output = Result<Endpoint>>,
    transport: Arc<quinn::TransportConfig>, sink: &Sink,
) -> Result<(Tunnel, Option<PunchReport>)> {
    prefer_lan(store, id, my_name, candidate, signaling, ALPN_STREAM, transport, sink).await
}

/// 同 [`connect_prefer_lan`]，建立传文件用的通道。`candidate` 也要是传文件用的局域网连接。
pub async fn connect_files(
    store: &Store, id: iroh::EndpointId, my_name: &str,
    candidate: impl Future<Output = Result<(quinn::Endpoint, quinn::Connection)>>,
    signaling: impl Future<Output = Result<Endpoint>>,
    transport: Arc<quinn::TransportConfig>, sink: &Sink,
) -> Result<Tunnel> {
    Ok(prefer_lan(store, id, my_name, candidate, signaling, ALPN_FILES, transport, sink).await?.0)
}

#[allow(clippy::too_many_arguments)]
async fn prefer_lan(
    store: &Store, id: iroh::EndpointId, my_name: &str,
    candidate: impl Future<Output = Result<(quinn::Endpoint, quinn::Connection)>>,
    signaling: impl Future<Output = Result<Endpoint>>,
    alpn: &'static [u8],
    transport: Arc<quinn::TransportConfig>, sink: &Sink,
) -> Result<(Tunnel, Option<PunchReport>)> {
    let paired = store.paired_host(id)?;
    let direct = lan::direct(store, &paired, my_name, candidate, alpn == ALPN_FILES);
    let direct = tokio::time::timeout(Duration::from_millis(800), direct).await;
    check_pairing(store, &paired)?;
    match direct {
        Ok(Ok(tunnel)) => {
            diag::log!("tunnel: paired LAN host authenticated at {}", tunnel.peer_addr());
            lan::remember(store, &paired, tunnel.peer_addr());
            return Ok((tunnel, None));
        }
        // 走信令找到的还是同一台电脑，没有外网时反而把原因换成“联系不上”
        Ok(Err(err)) if err.is::<crate::lan_auth::Refused>() => return Err(err),
        _ => {}
    }
    let endpoint = signaling.await?;
    check_pairing(store, &paired)?;
    let (_, tunnel, report) = connect_device(&endpoint, store, paired, alpn, transport, sink).await?;
    Ok((tunnel, Some(report)))
}

async fn connect_device(
    endpoint: &Endpoint, store: &Store, device: Device, alpn: &'static [u8],
    transport: Arc<quinn::TransportConfig>, sink: &Sink,
) -> Result<(Device, Tunnel, PunchReport)> {
    sink(Event::Connecting { device: device.name.clone() });
    diag::log!("tunnel: contacting {} ({}) via signaling", device.name, device.id);

    // 0.1.2 及更早的被控端在有画面连接时不接听别的连接，传文件时只会等到超时
    let silent = if alpn == ALPN_FILES {
        "对方没有应答，请确认对方的 GG远程 正在运行，并且已更新到支持传文件的版本"
    } else {
        "联系不上对方：信令超时，确认对方的主机程序正在运行并且能上网"
    };
    let conn = tokio::time::timeout(SIGNAL_TIMEOUT, listener::connect_signaling(endpoint, device.id, alpn))
        .await
        .ok()
        .context(silent)??;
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
    check_pairing(store, &device)?;
    lan::remember_punched(store, &device, tunnel.peer_addr());
    sink(Event::Connected { device: device.name.clone(), addr: tunnel.peer_addr() });
    Ok((device, tunnel, report))
}

/// 主动一方逐轮打洞的计数。
struct Rounds {
    round: u32,
    scans: u32,
    max: u32,
    v6_failed_at: Option<u32>,
}

impl Rounds {
    fn new() -> Self {
        Self { round: 0, scans: 0, max: MAX_ROUNDS, v6_failed_at: None }
    }

    fn next(&mut self) {
        self.round += 1;
    }

    fn skip_v6(&self) -> bool {
        self.v6_failed_at.is_some_and(|failed| self.round - failed <= V6_SKIP_ROUNDS)
    }

    /// 记下本轮的结果。
    fn note(&mut self, scan: bool, v6_failed: bool) {
        if v6_failed {
            self.v6_failed_at = Some(self.round);
        }
        if scan {
            self.scans += 1;
            // 很晚才第一次扫描时，算出来的会超过总轮数
            self.max = (self.round + MAX_SCAN_ROUNDS - self.scans).min(MAX_ROUNDS);
        }
    }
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
    let mut rounds = Rounds::new();
    let mut last_err = None;
    let established = loop {
        rounds.next();
        let round = rounds.round;
        sink(Event::PunchRound { round, max: rounds.max });
        diag::log!("tunnel: punch round={round}");
        let mut hints = hints();
        hints.skip_v6 = rounds.skip_v6();
        let attempt = punch_within(ROUNDS_BUDGET.saturating_sub(began.elapsed()), round, &mut last_err, async {
            // A busy/unpaired host closes the signaling connection immediately.
            // Don't wait for address discovery or tear down a successful direct
            // tunnel when signaling closes normally at the end of a punch.
            tokio::select! {
                true = async {
                    matches!(conn.closed().await, iroh::endpoint::ConnectionError::ApplicationClosed(close)
                        if matches!(close.reason.as_ref(), CLOSE_NOT_PAIRED | listener::CLOSE_REVOKED
                            | listener::CLOSE_BUSY | listener::CLOSE_TESTING))
                } => bail!("对方拒绝信令协商"),
                result = async {
                    let (mut tx, mut rx) = tokio::time::timeout(SIGNAL_TIMEOUT, conn.open_bi()).await.context("等待信令流超时")??;
                    punch::establish_with(&mut tx, &mut rx, true, local_ips, transport.clone(), &hints).await
                } => result,
            }
        }).await;
        let attempt = match attempt {
            Ok(attempt) => attempt,
            Err(err) => break Err(err),
        };
        remember(&attempt);
        let err = match attempt {
            Ok(done) => break Ok(done),
            Err(err) => err,
        };
        diag::log!("tunnel: punch round={round} failed: {err:#}");
        // 只有"地址都交换好了、包没打通"这种情况值得换端口重试；
        // 探测不到公网地址、两边都是对称型之类的结果重试也不会变。
        let report = err.downcast_ref::<PunchReport>();
        let retryable = report.is_some_and(|r| r.i_open.is_some() && matches!(r.stage, "punch" | "IPv6 direct"));
        rounds.note(report.is_some_and(|r| r.scan), report.is_some_and(|r| r.v6_failed));
        let max = rounds.max;
        if !retryable
            || round >= max
            || began.elapsed() >= ROUNDS_BUDGET
            || conn.close_reason().is_some()
        {
            break Err(err.context(format!("连续试了 {round} 轮（{} 秒）都没有打通", began.elapsed().as_secs())));
        }
        sink(Event::Retrying { error: format!("第 {round} 轮没有打通，换端口再试（最多 {max} 轮）") });
        last_err = Some(err);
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
                if close.error_code.into_inner() == 5 && reason.as_bytes() == listener::CLOSE_REVOKED {
                    bail!("对方已取消与本机的配对，请重新配对");
                }
                if reason.as_bytes() == CLOSE_NOT_PAIRED {
                    bail!("对方的设备列表里没有本机，请重新配对");
                }
                if matches!(reason.as_bytes(), listener::CLOSE_BUSY | listener::CLOSE_TESTING) {
                    bail!("对方电脑正在被其他设备控制或测速，暂时接不下新的连接，请稍后再试");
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

/// 临时连接码累计输错这么多次后，被控方应当换一个新码（[`accept_temp_with_attempts`] 返回 [`TempCodeExhausted`]）。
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

/// 临时连接码累计输错次数到了上限，调用方应当换一个新码。
#[derive(Debug)]
pub struct TempCodeExhausted;

impl std::fmt::Display for TempCodeExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "临时连接码累计 {MAX_TEMP_FAILURES} 次口令不对，需要换一个新码")
    }
}

impl std::error::Error for TempCodeExhausted {}

/// 被控方：用临时连接码推出的身份上线。和本机设备端点不冲突。
pub async fn bind_temp(code: &ShortCode) -> Result<Endpoint> {
    net::bind(code.secret_key(CodeKind::Temp), &[ALPN_STREAM]).await
}

/// Wrong attempts belong to a code, even when a competing session cancels
/// the current accept future or the signaling endpoint has to be rebound.
pub struct TempAttempts {
    code: ShortCode,
    failures: std::sync::atomic::AtomicUsize,
}

impl TempAttempts {
    pub fn new(code: ShortCode) -> Self {
        Self { code, failures: std::sync::atomic::AtomicUsize::new(0) }
    }

    pub fn code(&self) -> &ShortCode { &self.code }

    fn exhausted(&self) -> bool {
        self.failures.load(std::sync::atomic::Ordering::Relaxed) >= MAX_TEMP_FAILURES
    }

    fn reject(&self) -> usize {
        self.failures.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }
}

/// 被控方：等下一个用临时连接码连进来、并经本机用户允许的控制方，打通直连通道。
///
/// 口令不对或用户拒绝时继续等；口令累计错到 [`MAX_TEMP_FAILURES`] 次返回 [`TempCodeExhausted`]。
pub async fn accept_temp_with_attempts(
    endpoint: &Endpoint,
    attempts: &TempAttempts,
    approve: &Approver,
    transport: Arc<quinn::TransportConfig>,
    sink: &Sink,
) -> Result<(TempPeer, Tunnel, PunchReport)> {
    let token = attempts.code.token(CodeKind::Temp);
    loop {
        if attempts.exhausted() { return Err(TempCodeExhausted.into()); }
        let incoming = endpoint.accept().await.context("临时连接端点已关闭")?;
        let Ok(Ok(conn)) = tokio::time::timeout(SIGNAL_TIMEOUT, incoming).await else { continue };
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
        let peer = TempPeer { name: crate::store::clean_label(&hello.name, 64), id: conn.remote_id() };

        let verdict = if hello.token != token {
            let failures = attempts.reject();
            diag::warn!("tunnel: incoming connection with wrong temp code ({failures}/{MAX_TEMP_FAILURES})");
            TempVerdict { ok: false, reason: "临时连接码不对".into() }
        } else {
            diag::log!("tunnel: {} ({}) connected with temp code, awaiting local approval", peer.name, peer.id);
            // 对方等不及断开了就撤掉弹窗，免得它一直挡着别人
            let allowed = tokio::select! {
                allowed = tokio::time::timeout(APPROVAL_TIMEOUT, approve(peer.name.clone())) => allowed.unwrap_or(false),
                _ = conn.closed() => {
                    diag::log!("tunnel: {} hung up before the prompt was answered", peer.name);
                    continue;
                }
            };
            if allowed {
                TempVerdict { ok: true, reason: String::new() }
            } else {
                TempVerdict { ok: false, reason: "对方拒绝了这次连接".into() }
            }
        };
        let ok = verdict.ok;
        let delivered = matches!(tokio::time::timeout(SIGNAL_TIMEOUT, net::write_frame(&mut tx, &verdict)).await, Ok(Ok(())));
        if ok && !delivered { continue; }
        let _ = tx.finish();
        if !ok {
            // 等对方读完回复后自己断开
            let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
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

    let (mut tx, mut rx) = tokio::time::timeout(SIGNAL_TIMEOUT, conn.open_bi()).await.context("等待信令流超时")??;
    let hello = TempHello { token: code.token(CodeKind::Temp), name: crate::store::clean_label(my_name, 64) };
    tokio::time::timeout(SIGNAL_TIMEOUT, net::write_frame(&mut tx, &hello)).await.context("发送临时连接请求超时")??;
    tx.finish()?;
    sink(Event::AwaitingApproval);
    let verdict: TempVerdict = tokio::time::timeout(APPROVAL_TIMEOUT, net::read_frame(&mut rx))
        .await
        .ok()
        .context("对方一直没有回应，可能没人在电脑前确认")?
        .context("对方断开了连接")?;
    if !verdict.ok {
        conn.close(0u32.into(), b"refused");
        let reason = crate::store::clean_label(&verdict.reason, 160);
        bail!("{}", if reason.is_empty() { "对方拒绝了这次连接" } else { &reason });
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

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;
    const PEER_IP: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 7);

    fn report(nat: punch::NatKind, ports: Vec<u16>) -> PunchReport {
        PunchReport {
            peer: Some(punch::PunchSide { public_ip: PEER_IP, other_ips: Vec::new(), ports, nat, local: Vec::new() }),
            ..Default::default()
        }
    }

    fn symmetric(ports: Vec<u16>, connected: Option<u16>) -> PortsSeen {
        PortsSeen { symmetric: true, ports, connected }
    }

    #[test]
    fn every_exit_the_peer_reports_is_remembered() {
        let other = Ipv4Addr::new(198, 51, 100, 9);
        let mut multi = report(punch::NatKind::Fixed, vec![50_000, 50_000]);
        multi.peer.as_mut().unwrap().other_ips = vec![other];
        let (seen, _) = observe(None, Some(&multi)).unwrap();
        assert_eq!(seen, vec![PEER_IP, other]);
    }

    #[test]
    fn fixed_peer_does_not_leave_port_hints() {
        // 以前：对方映射固定、打通时连过来的端口也会写进 min_port，而且之后永远不会变大
        let connected = SocketAddrV4::new(PEER_IP, 50_000);
        let fixed = report(punch::NatKind::Fixed, vec![50_000, 50_000]);
        let (seen, ports) = observe(Some(connected), Some(&fixed)).unwrap();
        let mut entry = SavedHints { min_port: Some(3000), last_port: Some(3010), ports_at: Some(NOW), ..Default::default() };
        merge_observation(&mut entry, seen, ports.as_ref(), NOW);
        assert_eq!(entry.ips, vec![PEER_IP]);
        assert_eq!((entry.min_port, entry.last_port, entry.ports_at), (None, None, None));
    }

    #[test]
    fn symmetric_peer_records_lowest_port_and_connected_port() {
        let connected = SocketAddrV4::new(PEER_IP, 40_020);
        let sym = report(punch::NatKind::SymmetricPredictable, vec![40_050, 40_100]);
        let (seen, ports) = observe(Some(connected), Some(&sym)).unwrap();
        let mut entry = SavedHints::default();
        merge_observation(&mut entry, seen, ports.as_ref(), NOW);
        assert_eq!(entry.min_port, Some(40_020));
        assert_eq!(entry.last_port, Some(40_020));
        assert_eq!(entry.ports_at, Some(NOW));
    }

    #[test]
    fn min_port_lowers_keeps_nearby_and_raises_on_big_jump() {
        let mut entry = SavedHints { min_port: Some(40_000), ports_at: Some(NOW), ..Default::default() };
        // 更低：跟着降
        entry.observe_ports(&symmetric(vec![39_900, 39_950], None), NOW);
        assert_eq!(entry.min_port, Some(39_900));
        // 稍高（正常的递增漂移）：保留起点
        entry.observe_ports(&symmetric(vec![40_100, 40_150], None), NOW + 10);
        assert_eq!(entry.min_port, Some(39_900));
        assert_eq!(entry.ports_at, Some(NOW + 10));
        // 高出很多：起点已经变了，跟着升
        entry.observe_ports(&symmetric(vec![55_000, 55_010], None), NOW + 20);
        assert_eq!(entry.min_port, Some(55_000));
    }

    #[test]
    fn port_hints_expire() {
        let entry = SavedHints {
            ips: vec![PEER_IP],
            min_port: Some(1024),
            last_port: Some(1030),
            ports_at: Some(NOW),
            ..Default::default()
        };
        let fresh = entry.to_hints(NOW + 60);
        assert_eq!((fresh.min_port, fresh.last_port), (Some(1024), Some(1030)));
        let stale = entry.to_hints(NOW + PORT_HINT_TTL.as_secs() + 1);
        assert_eq!((stale.min_port, stale.last_port), (None, None));
        // IP 线索不过期
        assert_eq!(stale.ips, vec![PEER_IP]);
        // 旧版本写的文件没有时间戳：端口线索按已过期处理
        let legacy: SavedHints = serde_json::from_str(r#"{"ips":["203.0.113.7"],"min_port":1024}"#).unwrap();
        assert_eq!(legacy.to_hints(NOW).min_port, None);
    }

    #[test]
    fn stale_min_port_is_replaced_not_merged() {
        let mut entry = SavedHints { min_port: Some(1024), last_port: Some(1030), ports_at: Some(NOW), ..Default::default() };
        let later = NOW + PORT_HINT_TTL.as_secs() + 1;
        entry.observe_ports(&symmetric(vec![30_100, 30_200], None), later);
        assert_eq!(entry.min_port, Some(30_100));
        assert_eq!(entry.last_port, None);
        assert_eq!(entry.ports_at, Some(later));
    }

    #[test]
    fn unknown_nat_keeps_port_hints() {
        // 没走到交换地址那一步：只有打通的地址，不知道对方 NAT 类型，不动端口线索
        let connected = SocketAddrV4::new(PEER_IP, 50_000);
        let (seen, ports) = observe(Some(connected), None).unwrap();
        assert!(ports.is_none());
        let mut entry = SavedHints { min_port: Some(3000), ports_at: Some(NOW), ..Default::default() };
        merge_observation(&mut entry, seen, ports.as_ref(), NOW);
        assert_eq!(entry.min_port, Some(3000));
        // 局域网地址不记
        let lan = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 5), 50_000);
        assert!(observe(Some(lan), None).is_none());
    }

    /// 打洞线索只是缓存：坏了当没有，读的时候不动原文件，下次记线索时写回完整的内容。
    #[test]
    fn damaged_hints_are_ignored_and_replaced_with_what_was_just_seen() {
        let dir = std::env::temp_dir().join(format!("ggyc-hints-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::at(dir.clone()).unwrap();
        store.add_device("pc", iroh::SecretKey::generate().public()).unwrap();
        let device = store.devices().unwrap().remove(0);
        let id = device.id.to_string();
        let truncated = format!(r#"{{"{id}":{{"ips":["203.0"#);
        let wrong_type = format!(r#"{{"{id}":{{"ips":"203.0.113.7"}}}}"#);
        for bad in ["", &truncated, "not json", "[]", &wrong_type] {
            std::fs::write(hints_path(&store), bad).unwrap();
            assert!(peer_hints(&store, &device).ips.is_empty(), "{bad}");
            assert_eq!(std::fs::read_to_string(hints_path(&store)).unwrap(), bad);
            let seen: Result<(Tunnel, PunchReport)> =
                Err(anyhow::anyhow!("打洞失败").context(report(punch::NatKind::Fixed, vec![50_000])));
            remember_hints(&store, &device, &seen);
            assert_eq!(peer_hints(&store, &device).ips, vec![PEER_IP], "{bad}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_round_report_is_found_in_error() {
        let err = anyhow::anyhow!("打洞失败").context(report(punch::NatKind::SymmetricPredictable, vec![41_000, 41_010]));
        let outcome: Result<(Tunnel, PunchReport)> = Err(err);
        let Err(err) = &outcome else { unreachable!() };
        let (seen, ports) = observe(None, err.downcast_ref::<PunchReport>()).unwrap();
        assert_eq!(seen, vec![PEER_IP]);
        let ports = ports.unwrap();
        assert!(ports.symmetric);
        assert_eq!(ports.connected, None);
    }
}
#[cfg(test)]
mod rounds_tests {
    use super::*;

    /// 按 `scan(轮次)` 给出的结果一直打到轮数用完，返回一共打了几轮。
    fn run(scan: impl Fn(u32) -> bool) -> u32 {
        let mut rounds = Rounds::new();
        loop {
            rounds.next();
            rounds.note(scan(rounds.round), false);
            assert!(rounds.max <= MAX_ROUNDS, "第 {} 轮后 max={}", rounds.round, rounds.max);
            if rounds.round >= rounds.max {
                return rounds.round;
            }
        }
    }

    #[test]
    fn scanning_limits_the_number_of_rounds() {
        assert_eq!(run(|_| false), MAX_ROUNDS);
        assert_eq!(run(|_| true), MAX_SCAN_ROUNDS);
        // 中间夹一轮没扫描的，扫描的轮数仍然补足
        assert_eq!(run(|round| round != 2), MAX_SCAN_ROUNDS + 1);
        // 快到上限才第一次扫描，也不能超过总轮数
        assert_eq!(run(|round| round >= 24), MAX_ROUNDS);
    }

    #[tokio::test]
    async fn running_out_of_time_keeps_the_last_diagnostics() {
        let failed = anyhow::anyhow!("打洞失败").context(PunchReport { stage: "punch", ..Default::default() });
        let mut last = Some(failed);
        let err = punch_within(Duration::from_millis(10), 2, &mut last, std::future::pending::<()>())
            .await
            .unwrap_err();
        assert_eq!(err.downcast_ref::<PunchReport>().map(|r| r.stage), Some("punch"), "{err:#}");
        assert!(format!("{err:#}").contains("超时"), "{err:#}");
        // 一轮都没做完过：只能报超时
        let err = punch_within(Duration::from_millis(10), 1, &mut None, std::future::pending::<()>())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "打洞协商超时");
        assert_eq!(punch_within(Duration::from_secs(1), 1, &mut None, async { 7 }).await.unwrap(), 7);
    }

    #[test]
    fn a_failed_ipv6_round_skips_the_next_few() {
        let mut rounds = Rounds::new();
        rounds.next();
        assert!(!rounds.skip_v6());
        rounds.note(false, true);
        for _ in 0..V6_SKIP_ROUNDS {
            rounds.next();
            assert!(rounds.skip_v6(), "第 {} 轮", rounds.round);
            rounds.note(false, false);
        }
        rounds.next();
        assert!(!rounds.skip_v6(), "第 {} 轮", rounds.round);
    }
}

#[cfg(test)]
mod attempt_tests {
    use super::*;
    use iroh::{EndpointAddr, address_lookup::memory::MemoryLookup, endpoint::presets};

    /// 只走回环的端点，不经信令服务器。
    async fn local(lookup: &MemoryLookup, key: iroh::SecretKey) -> Endpoint {
        let ep = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .address_lookup(lookup.clone())
            .alpns(vec![ALPN_STREAM.to_vec()])
            .bind()
            .await
            .unwrap();
        lookup.add_endpoint_info(EndpointAddr::new(ep.id()).with_ip_addr(ep.bound_sockets()[0]));
        ep
    }

    /// 用错误的口令试一次，读到被控方的答复为止。
    async fn guess(client: &Endpoint, host: iroh::EndpointId) {
        let conn = client.connect(host, ALPN_STREAM).await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        net::write_frame(&mut tx, &TempHello { token: "wrong".into(), name: "stranger".into() }).await.unwrap();
        tx.finish().unwrap();
        let verdict: TempVerdict = net::read_frame(&mut rx).await.unwrap();
        assert!(!verdict.ok);
    }

    #[tokio::test]
    async fn wrong_attempts_add_up_across_cancelled_accepts() {
        let code = ShortCode::generate();
        let lookup = MemoryLookup::new();
        let host = local(&lookup, code.secret_key(CodeKind::Temp)).await;
        let client = local(&lookup, iroh::SecretKey::generate()).await;
        let attempts = TempAttempts::new(code);
        let approve: Approver = Arc::new(|_| Box::pin(async { panic!("口令不对不该问本机用户") }));
        let sink: Sink = Arc::new(|_| {});
        let test = async {
            for _ in 0..MAX_TEMP_FAILURES {
                // 每次答复完就取消这次等待，下次重新开始
                tokio::select! {
                    _ = accept_temp_with_attempts(&host, &attempts, &approve, Arc::default(), &sink) => {
                        panic!("还没到次数上限就结束了")
                    }
                    () = guess(&client, host.id()) => {}
                }
            }
            let again = accept_temp_with_attempts(&host, &attempts, &approve, Arc::default(), &sink).await;
            assert!(again.err().expect("应当要求换码").is::<TempCodeExhausted>());
        };
        tokio::time::timeout(Duration::from_secs(20), test).await.unwrap();
    }

    /// 对方在本机用户答复之前断开：撤掉弹窗，马上接着等下一个人。
    #[tokio::test]
    async fn hanging_up_withdraws_the_prompt_and_lets_the_next_peer_in() {
        struct Prompt(Arc<tokio::sync::Notify>);
        impl Drop for Prompt {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }
        let code = ShortCode::generate();
        let token = code.token(CodeKind::Temp);
        let lookup = MemoryLookup::new();
        let host = local(&lookup, code.secret_key(CodeKind::Temp)).await;
        let client = local(&lookup, iroh::SecretKey::generate()).await;
        let attempts = TempAttempts::new(code);
        let (shown, withdrawn) = (Arc::new(tokio::sync::Notify::new()), Arc::new(tokio::sync::Notify::new()));
        let approve: Approver = {
            let (shown, withdrawn) = (shown.clone(), withdrawn.clone());
            Arc::new(move |_| {
                let prompt = Prompt(withdrawn.clone());
                shown.notify_one();
                Box::pin(async move {
                    let _prompt = prompt;
                    std::future::pending().await
                })
            })
        };
        let sink: Sink = Arc::new(|_| {});
        let visit = async {
            let conn = client.connect(host.id(), ALPN_STREAM).await.unwrap();
            let (mut tx, _rx) = conn.open_bi().await.unwrap();
            net::write_frame(&mut tx, &TempHello { token, name: "impatient".into() }).await.unwrap();
            shown.notified().await;
            conn.close(0u32.into(), b"gave up");
            withdrawn.notified().await;
            guess(&client, host.id()).await;
        };
        // 比等本机用户答复的时限短得多
        let test = async {
            tokio::select! {
                _ = accept_temp_with_attempts(&host, &attempts, &approve, Arc::default(), &sink) => panic!("没人获准却结束了"),
                () = visit => {}
            }
        };
        tokio::time::timeout(Duration::from_secs(20), test).await.unwrap();
    }
}
