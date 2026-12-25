//! 自建直连通道：STUN 探测 NAT、协调打洞，然后在打通的 UDP 套接字上跑 QUIC。
//!
//! iroh 连接只用来传这里的几条协调消息（信令），文件数据全部走本模块建立的通道。
//!
//! 打洞方法（对照 UU 远程的抓包结果实现）：
//! - 双方各开一个新的 UDP 套接字，向几个 STUN 服务器询问自己的公网地址。
//!   各服务器看到的地址相同 → 映射固定；不同 → 对称型 NAT。
//! - 映射固定的一方做“开门方”：先向对方可能使用的地址发包，在自己的 NAT 上开出口子。
//!   对方是对称型时，目标是按其端口分配规律预测出的一段端口。
//! - 另一方做“拨号方”：先用低 TTL 的包打开自己这边的 NAT（包到不了开门方），听到开门方的包
//!   才发起 QUIC 连接。**普通包不能先到**——先到的话，开门方的路由器可能记下一条陌生来包
//!   记录，之后再往那个端口开门就没用了。
//! - 拨号方是对称型时同时开好几个套接字，开门方猜中其中任何一个端口就能通。
//!
//! 认证：开门方是 QUIC 服务端，使用临时自签名证书，证书指纹经信令（已由设备密钥
//! 端到端认证）告诉对方，拨号方只接受这个指纹。拨号方再出示信令里约定的一次性口令。

use tokio_util::task::AbortOnDropHandle;
use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::UdpSocket,
};

use crate::net::{read_frame, write_frame};

const STUN_SERVERS: [&str; 5] = [
    "stun.miwifi.com:3478",
    "stun.chat.bilibili.com:3478",
    "stun.hitv.com:3478",
    "stun.cloudflare.com:3478",
    "stun.l.google.com:19302",
];
const STUN_MAGIC: u32 = 0x2112_A442;
const ALPN: &[u8] = b"ggyc-data/1";

/// 对称型 NAT 的端口预测范围：观测到的最小端口往前、最大端口往后各留的余量。
const PREDICT_BEFORE: u16 = 64;
const PREDICT_AFTER: u16 = 192;
/// 观测到的端口相差超过这个数，就认为端口是随机分配的，无法预测。
///
/// 有的 NAT 给每个目的地各记一个递增的计数（实测：同一个 STUN 服务器两次探测的端口只差 1，
/// 不同服务器之间差几百），端口都落在同一小段里。所以范围放宽到几千：一轮多发几千个包，
/// 约 3 秒发完。真正在整个端口空间随机分配的 NAT，相差通常远大于这个数。
const PREDICT_MAX_SPREAD: u16 = 4096;

/// 开门方每隔这么久把已经启用的各级目标重发一轮。
const TIER_INTERVAL: Duration = Duration::from_millis(300);
/// 第 0 级（发"已开门"通知之前同步发完的那一级）"最可能端口"最多这么多个。
///
/// 发包节奏是每 20 毫秒 8 个，512 个约 1.3 秒。以前这一级没有上限：历史线索里的起点端口
/// 离这次的最小端口很远时，一轮要发几万个包、阻塞两分钟以上，拨号方一直等不到通知。
const MAX_FIRST_TIER: usize = 512;
/// 历史起点端口（[`PeerHints::min_port`]）最多往这次的最小端口下面盖这么远。
const MAX_HINT_REACH: u16 = 256;
/// 第一轮发包最多花这么久，超时先通知对方，没发完的留给后面每轮的重发。
const FIRST_ROUND_BUDGET: Duration = Duration::from_millis(1500);
/// 最可能的端口：从最小观测端口往后这么多个（实网打通时最远见过 +70）。
const LIKELY_AFTER: u16 = 96;
/// 拨号方开自己 NAT 用的 TTL：够穿过家里的路由器和运营商 NAT，又到不了对方。
const OPENING_TTL: u32 = 8;
/// 拨号方是对称型 NAT 时同时开这么多个套接字。
const DIAL_SOCKETS: usize = 16;
/// 开门方等拨号方"可以开始了"通知的时限，超时照常开门。
const READY_TIMEOUT: Duration = Duration::from_secs(4);
/// 拨号方等"已开门"通知的时限：要盖住开门方等 Ready 的时限加第一轮发包的时限，再留些余量。
const OPENED_TIMEOUT: Duration = Duration::from_secs(10);
/// IPv6 直连：拨号方尝试这么久，不通就改走 IPv4 打洞。
const V6_DIAL_TIMEOUT: Duration = Duration::from_millis(3500);
/// IPv6 直连：等连接的一方最多等这么久（拨号方放弃时会提前通知，一般等不到这个时限）。
const V6_ACCEPT_TIMEOUT: Duration = Duration::from_secs(8);
const V6_STUN_SERVERS: [&str; 2] = ["stun.cloudflare.com:3478", "stun.l.google.com:19302"];
/// 拨号方每隔这么久重新发起一次连接：QUIC 自己的重发间隔是 1、2、4 秒，太稀。
const REDIAL_INTERVAL: Duration = Duration::from_millis(400);
/// 拨号方发起 QUIC 之前先"敲门"并等开门方的包，收到"已开门"通知后最多再等这么久。
/// 前 [`QUIET_PHASE`] 只发低 TTL 的包，之后改发普通包，照顾低 TTL 穿不过自己 NAT 的网络。
///
/// 一轮打洞故意很短：实测能通的时候 0.3～0.6 秒就通了，不通的时候等再久也不通，
/// 而换一对新套接字重来一轮又有相当的机会成功。所以每轮只等几秒，由上层连续多试几轮
/// （见 `tunnel.rs`），而不是在一轮里死等。
const KNOCK_PHASE: Duration = Duration::from_millis(1400);
const QUIET_PHASE: Duration = Duration::from_millis(700);
const KNOCK_INTERVAL: Duration = Duration::from_millis(100);
/// 开门方等连接的总时限：要盖住第一轮发包、拨号方的敲门阶段和连接阶段。
const OPEN_TIMEOUT: Duration = Duration::from_millis(4500);
/// 拨号方敲门之后发起连接的时限。
const PUNCH_TIMEOUT: Duration = Duration::from_millis(1200);
/// 连接进来后，拨号方出示口令的时限。
const CANDIDATE_TIMEOUT: Duration = Duration::from_secs(5);

/// 一方的 NAT 探测结果和通道参数，经信令发给对方。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Hello {
    /// 各 STUN 服务器看到的公网地址是否相同。
    fixed: bool,
    ip: Ipv4Addr,
    /// 各 STUN 服务器看到的公网端口。
    ports: Vec<u16>,
    /// 本方套接字的局域网地址，双方在同一个 NAT 后面时使用。
    local: Vec<SocketAddrV4>,
    /// 本方证书的 BLAKE3 指纹（做开门方时使用）。
    cert_fp: String,
    /// 发起方生成的一次性口令。
    token: String,
    /// 本方为这次打洞开的 IPv6 套接字在公网上的地址（没有可用的 IPv6 时为空）。
    /// IPv6 没有地址转换，对方直接往这个地址发包就行，不用猜端口。
    #[serde(default)]
    v6: Option<SocketAddrV6>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Signal {
    /// 开门方已经发完第一轮包，拨号方可以开始连接。
    Opened,
    /// 拨号方准备好走 IPv4 打洞了（IPv6 没有或没打通），开门方可以开始发包。
    Ready,
}

/// 上层记住的关于对方的信息，帮开门方把包发到更可能的地方。
#[derive(Debug, Clone, Default)]
pub struct PeerHints {
    /// 对方以前出现过的公网 IP。有的网络有多条出口线路，这些 IP 也一并发包。
    pub ips: Vec<Ipv4Addr>,
    /// 上次打通时对方实际使用的公网端口。对称型 NAT 给同一个目的地分配的端口通常是递增的，
    /// 下一次多半就在它后面不远。
    pub last_port: Option<u16>,
    /// 历史上见过的对方最小的公网端口。实测的 NAT 给每个目的地都从同一个起点往上找空闲端口，
    /// 连本机用的端口总在这个起点往上一点；而它这次探测到的端口会随着探测次数增加越来越大，
    /// 只按这次的最小值定位会把起点附近漏掉。
    pub min_port: Option<u16>,
}

/// 开门方的一级目标：打洞开始 `after` 之后启用，之后每轮都发。
struct Tier {
    after: Duration,
    label: &'static str,
    targets: Vec<SocketAddr>,
}

/// 建立好的直连通道。
pub struct Tunnel {
    pub conn: quinn::Connection,
    /// 需要一直持有，丢弃会关闭底层套接字。
    pub endpoint: quinn::Endpoint,
}

impl Tunnel {
    pub fn peer_addr(&self) -> SocketAddr {
        self.conn.remote_address()
    }

    pub async fn close(self) {
        self.conn.close(0u32.into(), b"done");
        // 同一条线路上还有别的连接时，套接字由它们留着，不用等
        if self.endpoint.open_connections() <= 1 {
            let _ = tokio::time::timeout(Duration::from_secs(2), self.endpoint.wait_idle()).await;
        }
    }
}

/// 一方的网络情况（诊断用）。
#[derive(Debug, Clone)]
pub struct PunchSide {
    pub public_ip: Ipv4Addr,
    /// 各 STUN 服务器看到的公网端口
    pub ports: Vec<u16>,
    pub nat: NatKind,
    /// 局域网候选地址
    pub local: Vec<SocketAddrV4>,
}

impl fmt::Display for PunchSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let nat = match self.nat {
            NatKind::Fixed => "mapping fixed",
            NatKind::SymmetricPredictable => "symmetric (predictable ports)",
            NatKind::SymmetricRandom => "symmetric (random ports)",
        };
        let local: Vec<String> = self.local.iter().map(|a| a.to_string()).collect();
        write!(
            f,
            "public {}, ports {:?}, NAT {nat}; LAN candidates {}",
            self.public_ip,
            self.ports,
            if local.is_empty() { "none".to_string() } else { local.join(", ") }
        )
    }
}

/// 一次打洞的诊断信息：NAT 类型、双方候选地址、各阶段耗时和失败点。
///
/// 只陈述事实，不给操作建议。[`establish_with`] 失败时把它作为错误的上下文返回，
/// 上层可以用 `err.downcast_ref::<PunchReport>()` 取出来单独展示。
#[derive(Debug, Clone, Default)]
pub struct PunchReport {
    /// 进行到（或失败在）哪个阶段
    pub stage: &'static str,
    /// 失败原因；成功时为 None
    pub error: Option<String>,
    pub mine: Option<PunchSide>,
    pub peer: Option<PunchSide>,
    /// 本机是开门方还是拨号方（还没走到这一步时为 None）
    pub i_open: Option<bool>,
    pub try_lan: bool,
    pub try_public: bool,
    pub stun_ms: Option<u64>,
    pub signal_ms: Option<u64>,
    pub connect_ms: Option<u64>,
    /// 拨号方：敲门阶段收到了多少个开门方的包（None 表示本机不是拨号方或没走到这一步）
    pub probes_heard: Option<u32>,
    /// 拨号方：收到的开门包是发往本机哪个公网端口的（开门方写在包里）
    pub probe_port: Option<u16>,
    /// 开门方：有多少条连接请求到达了本机（None 表示本机不是开门方或没走到这一步）
    pub incoming: Option<u32>,
    /// 开门方：除了对方这次报告的公网 IP，还向哪些它以前出现过的 IP 发了包
    pub alt_ips: Vec<Ipv4Addr>,
    /// 本机这次打洞用的 IPv6 地址（没有可用的 IPv6 时为 None）
    pub v6_mine: Option<SocketAddrV6>,
    pub v6_peer: Option<SocketAddrV6>,
    /// IPv6 直连的结果说明（没有尝试时为 None）
    pub v6_result: Option<String>,
}

impl fmt::Display for PunchReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = |v: Option<u64>| v.map_or("not run".to_string(), |v| format!("{v} ms"));
        match &self.error {
            Some(err) => writeln!(f, "punch failed at stage \"{}\": {err}", self.stage)?,
            None => writeln!(f, "punch succeeded")?,
        }
        match &self.mine {
            Some(side) => writeln!(f, "  local     {side}")?,
            None => writeln!(f, "  local     no public address detected")?,
        }
        match &self.peer {
            Some(side) => writeln!(f, "  peer      {side}")?,
            None => writeln!(f, "  peer      no address received from peer")?,
        }
        let role = match self.i_open {
            Some(true) => "local opens, peer dials",
            Some(false) => "peer opens, local dials",
            None => "undecided",
        };
        let path = match (self.try_lan, self.try_public) {
            (true, true) => "LAN and public addresses tried together",
            (true, false) => "LAN addresses only",
            (false, true) => "public addresses only",
            (false, false) => "no addresses to try",
        };
        writeln!(f, "  roles     {role}; {path}")?;
        {
            let show = |a: &Option<SocketAddrV6>| a.map_or("none".to_string(), |a| a.to_string());
            let result = self.v6_result.as_deref().unwrap_or("not tried");
            writeln!(f, "  IPv6      local {}, peer {}; {result}", show(&self.v6_mine), show(&self.v6_peer))?;
        }
        match (self.probes_heard, self.probe_port) {
            (Some(0), _) => writeln!(f, "  knock     waited {:.1} s after opened, none received", KNOCK_PHASE.as_secs_f32())?,
            (Some(n), Some(port)) => writeln!(f, "  knock     received {n}, peer hit local port {port}")?,
            (Some(n), None) => writeln!(f, "  knock     received {n}")?,
            (None, _) => {}
        }
        if let Some(n) = self.incoming {
            writeln!(f, "  incoming  {n} connection attempts reached local")?;
        }
        if !self.alt_ips.is_empty() {
            let ips: Vec<String> = self.alt_ips.iter().map(|ip| ip.to_string()).collect();
            writeln!(f, "  alt IPs   also sent to peer's previously seen public IPs: {}", ips.join(", "))?;
        }
        write!(
            f,
            "  timing    STUN {}, candidate exchange {}, punch {}",
            ms(self.stun_ms),
            ms(self.signal_ms),
            ms(self.connect_ms)
        )
    }
}

/// 通过信令流和对方协调打洞，返回直连通道。`initiator` 是发起信令的一方，
/// `local_ips` 是本机的局域网地址。
pub async fn establish<W, R>(
    tx: &mut W,
    rx: &mut R,
    initiator: bool,
    local_ips: &[Ipv4Addr],
) -> Result<Tunnel>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let mut report = PunchReport::default();
    establish_inner(tx, rx, initiator, local_ips, transport(), &PeerHints::default(), &mut report).await
}

/// 同 [`establish`]，但直连通道使用调用方给的 QUIC 传输参数（串流需要数据报和更短的保活间隔），
/// 并返回这次打洞的诊断信息。失败时诊断信息作为错误的上下文，可以 `downcast_ref::<PunchReport>()`。
///
/// `hints` 是上层记住的关于对方的信息（见 [`PeerHints`]），本机做开门方时用。
pub async fn establish_with<W, R>(
    tx: &mut W,
    rx: &mut R,
    initiator: bool,
    local_ips: &[Ipv4Addr],
    transport: Arc<quinn::TransportConfig>,
    hints: &PeerHints,
) -> Result<(Tunnel, PunchReport)>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let mut report = PunchReport::default();
    match establish_inner(tx, rx, initiator, local_ips, transport, hints, &mut report).await {
        Ok(tunnel) => Ok((tunnel, report)),
        Err(err) => {
            report.error = Some(format!("{err:#}"));
            Err(err.context(report))
        }
    }
}

/// 系统默认的接收缓冲只有几十 KB，关键帧突发、或者同时在收文件时，程序稍慢一点就会丢包。
/// 在把套接字交给 QUIC 前放大，失败保留系统默认值。
fn grow_receive_buffer(socket: &UdpSocket) {
    let socket = socket2::SockRef::from(socket);
    let before = socket.recv_buffer_size().unwrap_or_default();
    for size in [4 << 20, 2 << 20, 1 << 20] {
        if before >= size || socket.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    diag::log!("punch: UDP receive buffer {before} -> {} bytes", socket.recv_buffer_size().unwrap_or_default());
}

async fn establish_inner<W, R>(
    tx: &mut W,
    rx: &mut R,
    initiator: bool,
    local_ips: &[Ipv4Addr],
    transport: Arc<quinn::TransportConfig>,
    hints: &PeerHints,
    report: &mut PunchReport,
) -> Result<Tunnel>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    report.stage = "STUN";
    let started = Instant::now();
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    // IPv6 套接字开不出来（系统没有 IPv6）就只走 IPv4
    let socket6 = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await.ok();
    for socket in std::iter::once(&socket).chain(&socket6) {
        grow_receive_buffer(socket);
    }
    let (v4, my_v6) = tokio::join!(stun_probe(&socket), async {
        match &socket6 {
            Some(socket6) => probe_v6_on(socket6).await,
            None => None,
        }
    });
    let (ip, ports) = v4?;
    diag::log!("punch: local IPv6 {my_v6:?}");
    report.v6_mine = my_v6;
    report.stun_ms = Some(started.elapsed().as_millis() as u64);
    let fixed = ports.iter().all(|p| *p == ports[0]);
    let local_port = socket.local_addr()?.port();
    diag::log!(
        "punch: start as {}, local_port={local_port} public={ip} stun_ports={ports:?} lan={local_ips:?}",
        if initiator { "initiator" } else { "responder" }
    );

    let (cert_der, key_der) = self_signed()?;

    let mine = Hello {
        fixed,
        ip,
        ports,
        local: local_ips.iter().map(|ip| SocketAddrV4::new(*ip, local_port)).collect(),
        cert_fp: blake3::hash(&cert_der).to_hex().to_string(),
        token: crate::store::to_hex(&iroh::SecretKey::generate().to_bytes()),
        v6: my_v6,
    };
    let side = |h: &Hello| PunchSide {
        public_ip: h.ip,
        ports: h.ports.clone(),
        nat: classify(&h.ports),
        local: h.local.clone(),
    };
    report.mine = Some(side(&mine));
    report.stage = "candidate exchange";
    let started = Instant::now();
    let peer: Hello = if initiator {
        write_frame(tx, &mine).await?;
        read_frame(rx).await?
    } else {
        let peer = read_frame(rx).await?;
        write_frame(tx, &mine).await?;
        peer
    };
    report.signal_ms = Some(started.elapsed().as_millis() as u64);
    diag::log!(
        "punch: got peer candidates public={} ports={:?} fixed={} lan={:?} hints={hints:?}",
        peer.ip, peer.ports, peer.fixed, peer.local
    );
    if !peer.ports.is_empty() {
        report.peer = Some(side(&peer));
    }
    let token = if initiator { mine.token.clone() } else { peer.token.clone() };
    if peer.ports.is_empty() {
        bail!("对方没有给出公网地址");
    }

    // 公网 IP 相同说明双方在同一个 NAT 后面：不经过公网，直接用局域网地址。
    let same_nat = mine.ip == peer.ip && !peer.local.is_empty() && !mine.local.is_empty();
    // 公网 IP 不同也可能在同一个局域网（路由器有多条出口时就是这样）。双方有同网段的
    // 地址时，局域网地址和公网地址一起试；碰巧同网段的两个不同局域网只是多发几个包。
    let try_lan = same_nat || shares_subnet(&mine.local, &peer.local);

    // 双方都有公网 IPv6 时先试 IPv6 直连：地址和端口都是确定的，两边同时往对方发包，
    // 各自的防火墙就会放行回程，不需要猜端口。同一个局域网时不走这条路（局域网地址更直接）。
    report.v6_peer = peer.v6;
    // IPv6 阶段提前读到的 IPv4 阶段信令（见 [`accept_v6`]），留给后面的 IPv4 流程用
    let mut early: Option<Signal> = None;
    let mut signal_reader = crate::net::FrameReader::new(rx);
    let mut dialed_v6 = false;
    match (socket6, my_v6, peer.v6) {
        // GGYC_FORCE_V6：同一个局域网里也走 IPv6（本机自测这条路径用）
        (Some(socket6), Some(_), Some(peer_v6)) if !try_lan || std::env::var_os("GGYC_FORCE_V6").is_some() => {
            report.stage = "IPv6 direct";
            let started = Instant::now();
            let outcome = if initiator {
                dialed_v6 = true;
                dial_v6(socket6.into_std()?, peer_v6, &peer.cert_fp, &token, transport.clone()).await
            } else {
                accept_v6(
                    socket6.into_std()?,
                    peer_v6,
                    cert_der.clone(),
                    key_der.clone_key(),
                    &token,
                    transport.clone(),
                    &mut signal_reader,
                    &mut early,
                )
                .await
            };
            match outcome {
                Ok(tunnel) => {
                    let ms = started.elapsed().as_millis();
                    diag::log!("punch: IPv6 direct connected peer={} in {ms} ms", tunnel.peer_addr());
                    report.v6_result = Some(format!("connected directly in {ms} ms"));
                    report.connect_ms = Some(ms as u64);
                    return Ok(tunnel);
                }
                Err(err) => {
                    diag::log!("punch: IPv6 failed after {} ms, falling back to IPv4: {err:#}", started.elapsed().as_millis());
                    report.v6_result = Some(format!("failed ({err:#})"));
                }
            }
        }
        (_, None, _) => report.v6_result = Some("no usable local IPv6".to_string()),
        (_, _, None) => report.v6_result = Some("peer has no usable IPv6".to_string()),
        _ => report.v6_result = Some("same LAN, not needed".to_string()),
    }

    // 走公网时由映射固定的一方开门，都固定时由被发起方开门；两边都不固定就走不了公网。
    let public_opener = match (mine.fixed, peer.fixed) {
        _ if same_nat => None,
        (true, false) => Some(true),
        (false, true) => Some(false),
        (true, true) => Some(!initiator),
        (false, false) => None,
    };
    // 只走局域网时也由被发起方开门：一方先向对方发包，系统防火墙才会放行对方随后发来的连接。
    let i_open = match public_opener {
        Some(i_open) => i_open,
        None if try_lan => !initiator,
        None => bail!(
            "打洞失败：两边都是对称型 NAT（本机 {}，对方 {}），双方的端口都无法事先确定",
            mine.ip,
            peer.ip
        ),
    };

    diag::log!(
        "punch: role={} same_nat={same_nat} try_lan={try_lan} try_public={}",
        if i_open { "opener" } else { "dialer" },
        public_opener.is_some()
    );
    report.i_open = Some(i_open);
    report.try_lan = try_lan;
    report.try_public = public_opener.is_some();
    report.stage = "punch";
    let started = Instant::now();

    let lan: Vec<SocketAddr> =
        if try_lan { peer.local.iter().map(|a| SocketAddr::V4(*a)).collect() } else { Vec::new() };
    let result = if i_open {
        let mut tiers = vec![Tier { after: Duration::ZERO, label: "LAN addresses", targets: lan }];
        if public_opener.is_some() {
            report.alt_ips = hints.ips.iter().copied().filter(|ip| *ip != peer.ip).collect();
            match public_tiers(&peer, hints) {
                Ok(public) => tiers.extend(public),
                // 公网这条路走不通，还有局域网可以试。
                Err(_) if try_lan => report.try_public = false,
                Err(err) => return Err(err),
            }
        }
        tiers.retain(|t| !t.targets.is_empty());
        // 等拨号方说可以开始（它可能刚试完 IPv6）。旧版本的对方不会发这个通知，超时就照常开门。
        // When our IPv6 dial timed out, Opened also tells the IPv6 listener
        // to switch to IPv4. Waiting for Ready first would strand both peers.
        let ready = if opener_has_ready(early)? || dialed_v6 {
            Ok(Ok(Signal::Ready))
        } else {
            tokio::time::timeout(READY_TIMEOUT, signal_reader.read::<Signal>()).await
        };
        match ready {
            Ok(Ok(Signal::Ready)) => {
                diag::log!("punch: peer ready, opening after {} ms", started.elapsed().as_millis())
            }
            Ok(Ok(Signal::Opened)) => bail!("打洞协商出错：开门方收到了开门通知"),
            Ok(Err(err)) => return Err(err),
            Err(_) => diag::log!("punch: no ready signal from peer, opening anyway"),
        }
        open_and_accept(socket.into_std()?, tiers, cert_der, key_der, &token, tx, transport, report).await
    } else {
        let mut servers = lan;
        if public_opener.is_some() {
            servers.push(SocketAddr::V4(SocketAddrV4::new(peer.ip, peer.ports[0])));
        }
        let mut sockets = vec![socket];
        if public_opener.is_some() && !mine.fixed {
            for _ in 1..DIAL_SOCKETS {
                sockets.extend(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok());
            }
        }
        // 对方做开门方而本机还在等 IPv6 时，它的"已开门"可能已经在 IPv6 阶段读到了：
        // 这时对方已经不再读信令，不用再发 Ready，直接开始连接。
        let already_open = dialer_has_opened(early)?;
        if !already_open {
            write_frame(tx, &Signal::Ready).await?;
        }
        let opened = async {
            if !already_open {
                let signal = tokio::time::timeout(OPENED_TIMEOUT, signal_reader.read())
                    .await
                    .ok()
                    .with_context(|| format!("{} 秒内没有等到对方开门", OPENED_TIMEOUT.as_secs()))??;
                if matches!(signal, Signal::Ready) {
                    bail!("打洞协商出错：拨号方收到了映射通知");
                }
            }
            diag::log!("punch: peer opened after {} ms", started.elapsed().as_millis());
            anyhow::Ok(())
        };
        let (socket, heard, port) = knock(sockets, &servers, opened).await?;
        report.probes_heard = Some(heard);
        report.probe_port = port;
        dial(socket.into_std()?, servers, &peer.cert_fp, &token, transport).await
    };
    report.connect_ms = Some(started.elapsed().as_millis() as u64);
    match &result {
        Ok(tunnel) => diag::log!(
            "punch: succeeded peer={} in {} ms",
            tunnel.peer_addr(),
            started.elapsed().as_millis()
        ),
        Err(err) => diag::log!("punch: failed after {} ms: {err:#}", started.elapsed().as_millis()),
    }
    result
}

/// 握手时协商的协议。
pub(crate) fn negotiated(conn: &quinn::Connection) -> Option<Vec<u8>> {
    conn.handshake_data()?.downcast::<quinn::crypto::rustls::HandshakeData>().ok()?.protocol
}

/// 是不是打洞打通的连接。
pub(crate) fn is_punched(conn: &quinn::Connection) -> bool {
    negotiated(conn).as_deref() == Some(ALPN)
}

pub(crate) fn self_signed() -> Result<(CertificateDer<'static>, PrivatePkcs8KeyDer<'static>)> {
    let cert = rcgen::generate_simple_self_signed(vec!["ggyc".to_string()])?;
    Ok((cert.cert.der().clone(), PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der())))
}

pub(crate) fn quic_server_config(
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    alpns: Vec<Vec<u8>>,
    transport: Arc<quinn::TransportConfig>,
) -> Result<quinn::ServerConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())?;
    tls.alpn_protocols = alpns;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(transport);
    Ok(config)
}

/// `cert_fp` 为空时不核对证书是谁的，调用方连上后必须另外核对对方身份（见 [`crate::path`]）。
pub(crate) fn quic_client_config(
    cert_fp: Option<&str>, alpn: &[u8], transport: Arc<quinn::TransportConfig>,
) -> Result<quinn::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = PinnedCert { fingerprint: cert_fp.map(str::to_string), provider: provider.clone() };
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    tls.alpn_protocols = vec![alpn.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(transport);
    Ok(config)
}

/// 开门方：IPv6 阶段是否已经读到了拨号方的 Ready（读到了就不用再等）。
fn opener_has_ready(early: Option<Signal>) -> Result<bool> {
    match early {
        None => Ok(false),
        Some(Signal::Ready) => Ok(true),
        Some(Signal::Opened) => bail!("打洞协商出错：开门方收到了开门通知"),
    }
}

/// 拨号方：IPv6 阶段是否已经读到了开门方的 Opened（读到了就不用再发 Ready、再等通知）。
fn dialer_has_opened(early: Option<Signal>) -> Result<bool> {
    match early {
        None => Ok(false),
        Some(Signal::Opened) => Ok(true),
        Some(Signal::Ready) => bail!("打洞协商出错：拨号方收到了映射通知"),
    }
}

/// IPv6 直连里等连接的一方：一边往对方地址发小包（让本方防火墙放行对方的来包），一边等对方连进来。
///
/// 对方放弃 IPv6 后接着走 IPv4 流程，会发来 IPv4 阶段的信令：对方做拨号方时是 [`Signal::Ready`]，
/// 对方做开门方时是 [`Signal::Opened`]（它等 Ready 超时后照常开门）。这条信令属于 IPv4 阶段，
/// 不能当成错误丢掉，存进 `early` 留给调用方。读到之后没有在校验中的连接就立刻返回；
/// 有的话等它们校验完，全部失败也立刻返回，不再等满时限。
#[allow(clippy::too_many_arguments)]
async fn accept_v6<R: AsyncRead + Unpin>(
    socket: std::net::UdpSocket,
    peer: SocketAddrV6,
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    token: &str,
    transport: Arc<quinn::TransportConfig>,
    rx: &mut crate::net::FrameReader<'_, R>,
    early: &mut Option<Signal>,
) -> Result<Tunnel> {
    let sprayer = socket.try_clone()?;
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(quic_server_config(cert, key, vec![ALPN.to_vec()], transport)?),
        socket,
        Arc::new(quinn::TokioRuntime),
    )?;
    let target = SocketAddr::V6(peer);
    diag::log!("punch: IPv6 waiting for peer, spraying {target}");
    // 守卫随本函数的 future 一起丢弃：上层取消打洞时发包任务也停下
    let keep_open = AbortOnDropHandle::new(tokio::spawn(async move {
        loop {
            let _ = sprayer.send_to(&[0u8], target);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }));
    // 读信令的动作只创建一次、跨循环保留：读到一半被别的分支打断再重读，会把一条消息读坏
    let already = early.is_some();
    let mut seen: Option<Signal> = None;
    let next_signal = rx.read::<Signal>();
    tokio::pin!(next_signal);
    let accepted = tokio::time::timeout(V6_ACCEPT_TIMEOUT, async {
        let mut candidates = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                incoming = endpoint.accept() => {
                    let incoming = incoming.context("通道已关闭")?;
                    diag::log!("punch: IPv6 incoming connection from {}", incoming.remote_address());
                    candidates.spawn(check_candidate(incoming, token.to_string()));
                }
                Some(joined) = candidates.join_next() => {
                    if let Ok(Some(conn)) = joined {
                        return anyhow::Ok(Some(conn));
                    }
                    // 对方已经转去 IPv4，在途的连接也都没通过：不用再等
                    if seen.is_some() && candidates.is_empty() {
                        return Ok(None);
                    }
                }
                signal = &mut next_signal, if !already && seen.is_none() => {
                    let signal = signal?;
                    diag::log!("punch: IPv6 got IPv4-phase signal {signal:?}, peer gave up IPv6");
                    seen = Some(signal);
                    // 对方已经开门：它的 IPv6 拨号早就放弃了，在途的连接不会再有结果。
                    // 对方是拨号方时，已经有连接在校验口令就再等一下，否则对方确实放弃了。
                    if signal == Signal::Opened || candidates.is_empty() {
                        return Ok(None);
                    }
                }
            }
        }
    })
    .await;
    drop(keep_open);
    if seen.is_some() {
        *early = seen;
    }
    match accepted {
        Ok(Ok(Some(conn))) => Ok(Tunnel { conn, endpoint }),
        Ok(Ok(None)) => bail!("对方放弃了 IPv6"),
        Ok(Err(err)) => Err(err),
        Err(_) => bail!("{} 秒内没有连接进来", V6_ACCEPT_TIMEOUT.as_secs()),
    }
}

/// IPv6 直连里发起连接的一方：反复向对方的 IPv6 地址发起 QUIC 连接。
async fn dial_v6(
    socket: std::net::UdpSocket,
    peer: SocketAddrV6,
    cert_fp: &str,
    token: &str,
    transport: Arc<quinn::TransportConfig>,
) -> Result<Tunnel> {
    let mut endpoint =
        quinn::Endpoint::new(quinn::EndpointConfig::default(), None, socket, Arc::new(quinn::TokioRuntime))?;
    endpoint.set_default_client_config(quic_client_config(Some(cert_fp), ALPN, transport)?);
    let target = SocketAddr::V6(peer);
    diag::log!("punch: IPv6 dialing {target}");
    let mut attempts = tokio::task::JoinSet::new();
    let mut last_err = String::new();
    let first_ok = async {
        let mut redial = tokio::time::interval(Duration::from_millis(300));
        loop {
            tokio::select! {
                _ = redial.tick() => match endpoint.connect(target, "ggyc") {
                    Ok(connecting) => { attempts.spawn(connecting); }
                    Err(err) => last_err = err.to_string(),
                },
                Some(joined) = attempts.join_next() => match joined {
                    Ok(Ok(conn)) => return conn,
                    Ok(Err(err)) => last_err = err.to_string(),
                    Err(err) => last_err = err.to_string(),
                },
            }
        }
    };
    let Ok(conn) = tokio::time::timeout(V6_DIAL_TIMEOUT, first_ok).await else {
        bail!("{} ms 内没有连上", V6_DIAL_TIMEOUT.as_millis());
    };
    let mut stream = conn.open_uni().await?;
    stream.write_all(token.as_bytes()).await?;
    stream.finish()?;
    Ok(Tunnel { conn, endpoint })
}

/// 单独探测本机有没有可用的公网 IPv6（诊断用）。
pub async fn probe_v6() -> Option<SocketAddrV6> {
    let socket = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await.ok()?;
    probe_v6_on(&socket).await
}

/// 这个 IPv6 套接字在公网上的地址：问 STUN 服务器；问不到时，如果本机出口地址是公网地址就直接用它
/// （IPv6 一般没有地址转换，本机地址和端口就是对方看到的）。
async fn resolve_stun(servers: &[&'static str], ipv6: bool) -> Vec<SocketAddr> {
    let mut jobs = tokio::task::JoinSet::new();
    for (index, &server) in servers.iter().enumerate() {
        jobs.spawn(async move {
            let mut addrs = tokio::time::timeout(Duration::from_secs(2), tokio::net::lookup_host(server))
                .await.ok()?.ok()?;
            Some((index, addrs.find(|a| a.is_ipv6() == ipv6)?))
        });
    }
    let mut found = Vec::new();
    while let Some(joined) = jobs.join_next().await {
        if let Ok(Some(addr)) = joined { found.push(addr); }
    }
    found.sort_by_key(|(i, _)| *i);
    found.into_iter().map(|(_, addr)| addr).collect()
}

async fn probe_v6_on(socket: &UdpSocket) -> Option<SocketAddrV6> {
    let local_port = socket.local_addr().ok()?.port();
    let mut tids = Vec::new();
    for addr in resolve_stun(&V6_STUN_SERVERS, true).await {
        let mut tid = [0u8; 12];
        tid.copy_from_slice(&iroh::SecretKey::generate().to_bytes()[..12]);
        let mut request = [0u8; 20];
        request[1] = 1; // Binding Request
        request[4..8].copy_from_slice(&STUN_MAGIC.to_be_bytes());
        request[8..].copy_from_slice(&tid);
        if socket.send_to(&request, addr).await.is_ok() {
            tids.push((addr, tid));
        }
    }
    let mut buf = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
    while !tids.is_empty() {
        let Ok(Ok((len, _))) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await else {
            break;
        };
        let data = &buf[..len];
        if len < 20 {
            continue;
        }
        if let Some((server, tid)) = tids.iter().find(|(_, tid)| tid[..] == data[8..20])
            && let Some(mapped) = parse_mapped_address_v6(data, tid)
        {
            diag::log!("stun: {server} sees local IPv6 as {mapped}");
            return Some(mapped);
        }
    }
    // STUN 问不到（服务器被屏蔽等）：看本机访问公网 IPv6 时用的出口地址
    let probe = std::net::UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).ok()?;
    probe.connect(("2400:3200::1", 53)).ok()?;
    match probe.local_addr().ok()?.ip() {
        // 2000::/3 是公网单播地址
        std::net::IpAddr::V6(ip) if ip.segments()[0] & 0xe000 == 0x2000 => {
            diag::log!("stun: no IPv6 STUN response, assuming outbound address {ip}");
            Some(SocketAddrV6::new(ip, local_port, 0, 0))
        }
        _ => None,
    }
}

fn parse_mapped_address_v6(data: &[u8], tid: &[u8; 12]) -> Option<SocketAddrV6> {
    let mut pos = 20;
    while pos + 4 <= data.len() {
        let kind = u16::from_be_bytes([data[pos], data[pos + 1]]);
        let len = usize::from(u16::from_be_bytes([data[pos + 2], data[pos + 3]]));
        let value = data.get(pos + 4..pos + 4 + len)?;
        // XOR-MAPPED-ADDRESS，地址族 2 = IPv6
        if kind == 0x0020 && len >= 20 && value[1] == 2 {
            let port = u16::from_be_bytes([value[2], value[3]]) ^ (STUN_MAGIC >> 16) as u16;
            let mut mask = [0u8; 16];
            mask[..4].copy_from_slice(&STUN_MAGIC.to_be_bytes());
            mask[4..].copy_from_slice(tid);
            let mut ip = [0u8; 16];
            for (i, byte) in ip.iter_mut().enumerate() {
                *byte = value[4 + i] ^ mask[i];
            }
            return Some(SocketAddrV6::new(Ipv6Addr::from(ip), port, 0, 0));
        }
        pos += 4 + len + (4 - len % 4) % 4;
    }
    None
}

/// 两组局域网地址里有没有在同一个 /24 网段的。
fn shares_subnet(mine: &[SocketAddrV4], theirs: &[SocketAddrV4]) -> bool {
    mine.iter().any(|a| theirs.iter().any(|b| a.ip().octets()[..3] == b.ip().octets()[..3]))
}

/// 根据各 STUN 服务器看到的端口判断 NAT 的端口分配方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatKind {
    /// 对所有目的地使用同一个公网端口，最容易打洞。
    Fixed,
    /// 对称型，但端口挨得很近（通常是顺序分配），可以预测。
    SymmetricPredictable,
    /// 对称型且端口随机分配，无法预测。
    SymmetricRandom,
}

pub fn classify(ports: &[u16]) -> NatKind {
    let lo = ports.iter().min().copied().unwrap_or(0);
    let hi = ports.iter().max().copied().unwrap_or(0);
    if lo == hi {
        NatKind::Fixed
    } else if hi - lo <= PREDICT_MAX_SPREAD {
        NatKind::SymmetricPredictable
    } else {
        NatKind::SymmetricRandom
    }
}

/// 单独做一次 NAT 探测（诊断用）：返回公网 IP 和各 STUN 服务器看到的端口。
pub async fn probe() -> Result<(Ipv4Addr, Vec<u16>)> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    stun_probe(&socket).await
}

/// 开门方在公网上的各级目标，从最可能的少量端口开始，逐级扩大。
///
/// 对称型 NAT 连本机时用哪个端口事先不知道，只能猜。实测的规律是：每个目的地各记一个递增的计数，
/// 都从同一个起点开始，所以连本机的端口在"观测到的最小端口"往上不远，并且每连一次往后挪一点。
///
/// 一上来就向几百上千个端口发包效果反而差（实测成功率三成，失败时两个方向都不通，疑似被当成扫描）。
/// 所以先只发几十个，隔一秒没通再扩大（一轮总共只有几秒，后面两级基本只在最后一两秒起作用）：
/// 1. 最小观测端口附近，以及上次打通的端口往后的一小段；
/// 2. 对方出现过的其他公网 IP 上的同一段，和第 1 级一样在通知对方之前发；
/// 3. 每个观测端口周围的一小段；
/// 4. 最小观测端口往后更长的一段；
/// 5. 整段预测范围。
fn public_tiers(peer: &Hello, hints: &PeerHints) -> Result<Vec<Tier>> {
    let on = |ip: Ipv4Addr, ports: &std::collections::BTreeSet<u16>| -> Vec<SocketAddr> {
        ports.iter().map(|port| SocketAddr::V4(SocketAddrV4::new(ip, *port))).collect()
    };
    let span = |ports: &mut std::collections::BTreeSet<u16>, center: u16, before: u16, after: u16| {
        ports.extend(center.saturating_sub(before).max(1024)..=center.saturating_add(after));
    };
    let others: Vec<Ipv4Addr> = hints.ips.iter().copied().filter(|ip| *ip != peer.ip).collect();
    let lo = *peer.ports.iter().min().context("对方没有给出公网地址")?;

    if peer.fixed {
        let mut targets = vec![SocketAddr::V4(SocketAddrV4::new(peer.ip, lo))];
        targets.extend(others.iter().map(|ip| SocketAddr::V4(SocketAddrV4::new(*ip, lo))));
        return Ok(vec![Tier { after: Duration::ZERO, label: "peer fixed address", targets }]);
    }
    // 端口无法预测时在这里报错，不发任何包
    let full = spray_targets(peer)?;

    let likely = likely_ports(lo, hints);
    let mut around = std::collections::BTreeSet::new();
    for &seen in &peer.ports {
        span(&mut around, seen, 4, 16);
    }
    let mut wider = std::collections::BTreeSet::new();
    span(&mut wider, lo, 64, 256);

    let elsewhere = others.iter().flat_map(|ip| on(*ip, &likely)).collect();
    Ok(vec![
        Tier { after: Duration::ZERO, label: "likely ports", targets: on(peer.ip, &likely) },
        Tier { after: Duration::ZERO, label: "other public IPs", targets: elsewhere },
        Tier { after: Duration::from_millis(500), label: "near observed ports", targets: on(peer.ip, &around) },
        Tier { after: Duration::from_millis(1000), label: "wider range above min port", targets: on(peer.ip, &wider) },
        Tier { after: Duration::from_millis(2000), label: "full predicted range", targets: full },
    ])
}

/// 第 0 级的"最可能端口"：最小观测端口附近、历史起点到最小观测端口之间、上次打通的端口往后一小段。
///
/// 历史起点最多往下盖 [`MAX_HINT_REACH`] 个端口；总数最多 [`MAX_FIRST_TIER`] 个
/// （超出时留离最小观测端口最近的），保证第一轮很快发完。
fn likely_ports(lo: u16, hints: &PeerHints) -> std::collections::BTreeSet<u16> {
    let span = |ports: &mut std::collections::BTreeSet<u16>, center: u16, before: u16, after: u16| {
        ports.extend(center.saturating_sub(before).max(1024)..=center.saturating_add(after));
    };
    let mut likely = std::collections::BTreeSet::new();
    span(&mut likely, lo, 8, LIKELY_AFTER);
    if let Some(base) = hints.min_port.filter(|base| *base < lo) {
        // 从历史起点盖到这次的最小端口，但不超过 MAX_HINT_REACH：起点离得太远多半已经过时
        let from = base.saturating_sub(8).max(lo.saturating_sub(MAX_HINT_REACH)).max(1024);
        likely.extend(from..=lo);
    }
    if let Some(last) = hints.last_port {
        span(&mut likely, last, 8, 48);
    }
    if likely.len() > MAX_FIRST_TIER {
        let mut by_distance: Vec<u16> = likely.into_iter().collect();
        by_distance.sort_by_key(|port| port.abs_diff(lo));
        by_distance.truncate(MAX_FIRST_TIER);
        likely = by_distance.into_iter().collect();
    }
    likely
}

/// 开门方要发包的目标地址。
fn spray_targets(peer: &Hello) -> Result<Vec<SocketAddr>> {
    if peer.fixed {
        return Ok(vec![SocketAddr::V4(SocketAddrV4::new(peer.ip, peer.ports[0]))]);
    }
    let lo = *peer.ports.iter().min().unwrap();
    let hi = *peer.ports.iter().max().unwrap();
    if classify(&peer.ports) == NatKind::SymmetricRandom {
        bail!(
            "打洞失败：对方是对称型 NAT 且端口随机分配（观测到 {:?}），无法预测",
            peer.ports
        );
    }
    let from = lo.saturating_sub(PREDICT_BEFORE).max(1024);
    let to = hi.saturating_add(PREDICT_AFTER);
    Ok((from..=to)
        .map(|port| SocketAddr::V4(SocketAddrV4::new(peer.ip, port)))
        .collect())
}

/// 开门方：反复向目标地址发包，同时等待对方的 QUIC 连接进来。
///
/// `tiers` 是分级的目标：先发最早启用的那一级，通知对方，之后每 [`TIER_INTERVAL`] 把已启用的各级重发一轮。
#[allow(clippy::too_many_arguments)]
async fn open_and_accept<W: AsyncWrite + Unpin>(
    socket: std::net::UdpSocket,
    tiers: Vec<Tier>,
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    token: &str,
    tx: &mut W,
    transport: Arc<quinn::TransportConfig>,
    report: &mut PunchReport,
) -> Result<Tunnel> {
    let config = quic_server_config(cert, key, vec![ALPN.to_vec()], transport)?;
    let sprayer = socket.try_clone()?;
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(config),
        socket,
        Arc::new(quinn::TokioRuntime),
    )?;

    for tier in &tiers {
        let mut ips: Vec<String> = tier.targets.iter().map(|a| a.ip().to_string()).collect();
        ips.dedup();
        let (lo, hi) = (
            tier.targets.iter().map(|a| a.port()).min().unwrap_or(0),
            tier.targets.iter().map(|a| a.port()).max().unwrap_or(0),
        );
        diag::log!(
            "punch: open tier \"{}\" targets={} after_ms={} ips={ips:?} ports={lo}..={hi}",
            tier.label,
            tier.targets.len(),
            tier.after.as_millis()
        );
    }
    let open_started = Instant::now();
    let (first_sent, mut first_round) = tokio::sync::oneshot::channel();
    // 守卫随本函数的 future 一起丢弃：上层取消打洞时发包任务也停下
    let keep_open = AbortOnDropHandle::new(tokio::spawn(async move {
        // 第一轮有时限：发不完也先通知对方，剩下的由后面每轮重发补上，不让拨号方干等
        let sent = tokio::time::timeout(FIRST_ROUND_BUDGET, async {
            for tier in tiers.iter().filter(|t| t.after.is_zero()) {
                spray(&sprayer, &tier.targets).await;
            }
        })
        .await;
        diag::log!(
            "punch: first open round {} in {} ms, notifying peer",
            if sent.is_ok() { "sent" } else { "cut" },
            open_started.elapsed().as_millis()
        );
        let _ = first_sent.send(());
        let mut active = tiers.iter().filter(|t| t.after.is_zero()).count();
        let mut rounds = 1u32;
        loop {
            let elapsed = open_started.elapsed();
            let now_active = tiers.iter().filter(|t| t.after <= elapsed).count();
            for tier in &tiers[active..now_active] {
                diag::log!(
                    "punch: not connected after {} ms, widening to \"{}\" targets={}",
                    elapsed.as_millis(),
                    tier.label,
                    tier.targets.len()
                );
            }
            // 刚启用的先发，不排在重发的后面
            for tier in tiers[active..now_active].iter().chain(&tiers[..active]) {
                spray(&sprayer, &tier.targets).await;
            }
            active = now_active;
            rounds += 1;
            if rounds.is_multiple_of(10) {
                diag::log!("punch: still opening, round={rounds}");
            }
            tokio::time::sleep(TIER_INTERVAL).await;
        }
    }));

    // 拨号方可能经多个地址同时发起连接，只留下最先成功的那条，其余的随即关闭。
    // 每条进来的连接各自校验，一条被关掉或卡住的不影响其他的。
    let arrived = std::sync::atomic::AtomicU32::new(0);
    let accepted = tokio::time::timeout(OPEN_TIMEOUT, async {
        let mut candidates = tokio::task::JoinSet::new();
        let mut notified = false;
        loop {
            tokio::select! {
                _ = &mut first_round, if !notified => {
                    notified = true;
                    // 拨号方听到开门包就会直接连过来，这时它可能已经不读信令了，写不进去不算失败
                    if let Err(err) = write_frame(tx, &Signal::Opened).await {
                        diag::log!("punch: could not notify peer: {err:#}");
                    }
                }
                incoming = endpoint.accept() => {
                    let incoming = incoming.context("通道已关闭")?;
                    arrived.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    diag::log!(
                        "punch: incoming connection from {} at {} ms after open",
                        incoming.remote_address(),
                        open_started.elapsed().as_millis()
                    );
                    candidates.spawn(check_candidate(incoming, token.to_string()));
                }
                // 模式只写 `Some`：模式不匹配时 select! 会在本轮禁用这个分支，
                // 写成 `Some(Ok(Some(conn)))` 的话，一条被拒的连接就会让后面通过的那条没人理。
                Some(joined) = candidates.join_next() => {
                    if let Ok(Some(conn)) = joined {
                        return anyhow::Ok(conn);
                    }
                    diag::log!("punch: incoming connection rejected (handshake failed, timed out or bad token)");
                }
            }
        }
    })
    .await;
    drop(keep_open);
    report.incoming = Some(arrived.load(std::sync::atomic::Ordering::Relaxed));

    match accepted {
        Ok(Ok(conn)) => Ok(Tunnel { conn, endpoint }),
        Ok(Err(err)) => Err(err),
        Err(_) => bail!(
            "打洞失败：已向对方开门，但 {:.1} 秒内没有连接成功",
            OPEN_TIMEOUT.as_secs_f32()
        ),
    }
}

/// 校验一条进来的连接：拨号方必须出示信令里约定的口令，证明它就是信令另一端的设备。
/// 握手失败、被对方关掉、超时或口令不对时返回 `None`。
async fn check_candidate(incoming: quinn::Incoming, token: String) -> Option<quinn::Connection> {
    let conn = incoming.await.ok()?;
    let given = tokio::time::timeout(CANDIDATE_TIMEOUT, async {
        let mut stream = conn.accept_uni().await.ok()?;
        stream.read_to_end(256).await.ok()
    })
    .await;
    match given {
        Ok(Some(given)) if given == token.as_bytes() => Some(conn),
        _ => {
            conn.close(1u32.into(), b"bad token");
            None
        }
    }
}

async fn spray(socket: &std::net::UdpSocket, targets: &[SocketAddr]) {
    for chunk in targets.chunks(8) {
        for target in chunk {
            // 套接字是非阻塞的，偶尔发不出去没关系，下一轮会再发。
            // 包里写上目标端口：对方收到后就知道自己在公网上用的是哪个端口（诊断用）。
            let port = target.port().to_be_bytes();
            let _ = socket.send_to(&[0u8, port[0], port[1]], target);
        }
        // 放慢节奏：短时间内向大量端口发包容易被路由器当成扫描丢弃。
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 低 TTL 的包在半路过期时，路由器会回一个 ICMP 通知。Windows 默认把它（和“端口不可达”）
/// 变成套接字的接收错误，QUIC 收到就会停掉整个端点，所以关掉。其他系统默认不报。
#[cfg(windows)]
fn ignore_icmp_errors(socket: &UdpSocket) -> bool {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SIO_UDP_CONNRESET, SIO_UDP_NETRESET, WSAIoctl};
    let mut all = true;
    for code in [SIO_UDP_CONNRESET, SIO_UDP_NETRESET] {
        let (off, mut returned) = (0u32, 0u32);
        // SAFETY: 套接字在调用期间有效；输入是 4 字节的布尔值，没有输出缓冲，也不用重叠 I/O
        let failed = unsafe {
            WSAIoctl(
                socket.as_raw_socket() as usize,
                code,
                (&raw const off).cast(),
                size_of::<u32>() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
                None,
            )
        };
        if failed != 0 {
            diag::log!("punch: cannot turn off ICMP errors: {}", std::io::Error::last_os_error());
            all = false;
        }
    }
    all
}

/// 任意一个套接字收到包就返回 (套接字序号, 结果)。
async fn recv_any(sockets: &[UdpSocket], buf: &mut [u8]) -> (usize, std::io::Result<(usize, SocketAddr)>) {
    std::future::poll_fn(|cx| {
        for (index, socket) in sockets.iter().enumerate() {
            let mut buf = tokio::io::ReadBuf::new(buf);
            if let std::task::Poll::Ready(got) = socket.poll_recv_from(cx, &mut buf) {
                return std::task::Poll::Ready((index, got.map(|from| (buf.filled().len(), from))));
            }
        }
        std::task::Poll::Pending
    })
    .await
}

/// 拨号方在发起 QUIC 之前先"敲门"：从每个套接字向开门方的地址发小包（在自己的 NAT 上建立映射），
/// 同时听开门方发来的包。听到了说明开门方已经打中那个套接字的端口，路是通的，可以马上连接，
/// 不用等 `opened`（开门方的"已开门"通知）；一直听不到，也会在通知之后再过 [`KNOCK_PHASE`]
/// 照常尝试连接。
///
/// 通知之前和之后的 [`QUIET_PHASE`] 里只发低 TTL 的包：普通包先到的话，开门方的路由器会记下
/// 一条陌生来包，之后它再往这个端口开门就没用了。
///
/// 返回 (用来连接的套接字, 收到的开门包个数, 包里写的本机公网端口)。
async fn knock(
    mut sockets: Vec<UdpSocket>,
    servers: &[SocketAddr],
    opened: impl Future<Output = Result<()>>,
) -> Result<(UdpSocket, u32, Option<u16>)> {
    let started = tokio::time::Instant::now();
    let normal_ttl = sockets[0].ttl()?;
    let set_ttl = |sockets: &[UdpSocket], ttl: u32| {
        for socket in sockets {
            if let Err(err) = socket.set_ttl(ttl) {
                diag::log!("punch: cannot set TTL {ttl}: {err}");
            }
        }
    };
    #[cfg(windows)]
    for socket in &sockets {
        ignore_icmp_errors(socket);
    }
    set_ttl(&sockets, OPENING_TTL);
    let mut tick = tokio::time::interval(KNOCK_INTERVAL);
    let mut buf = [0u8; 64];
    let (mut heard, mut port, mut winner) = (0u32, None, 0);
    let (mut strangers, mut errors) = (0u32, 0u32);
    diag::log!("punch: knocking sockets={} targets={servers:?}", sockets.len());
    tokio::pin!(opened);
    // 收到通知之前没有截止时间；`loud` 是改发普通包的时刻
    let mut until: Option<tokio::time::Instant> = None;
    let mut loud: Option<tokio::time::Instant> = None;
    let mut notified = false;
    loop {
        let wait = |at: Option<tokio::time::Instant>| async move {
            match at {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = wait(until) => break,
            _ = wait(loud) => {
                loud = None;
                set_ttl(&sockets, normal_ttl);
            }
            result = &mut opened, if !notified => {
                notified = true;
                if heard == 0 {
                    result?;
                    let now = tokio::time::Instant::now();
                    until = Some(now + KNOCK_PHASE);
                    loud = Some(now + QUIET_PHASE);
                }
            }
            _ = tick.tick() => {
                for socket in &sockets {
                    for server in servers {
                        let _ = socket.send_to(&[0u8], server).await;
                    }
                }
            }
            (index, got) = recv_any(&sockets, &mut buf) => match got {
                Ok((len, from)) if servers.contains(&from) => {
                    if heard < 5 {
                        diag::log!(
                            "punch: open probe from {from} len={len} socket={index} at {} ms after knock start",
                            started.elapsed().as_millis()
                        );
                    }
                    if heard == 0 {
                        winner = index;
                        // 听到第一个之后再多听一小会儿，统计个数
                        until = Some(tokio::time::Instant::now() + Duration::from_millis(100));
                    }
                    heard += 1;
                    if index == winner && len >= 3 && buf[0] == 0 {
                        port = Some(u16::from_be_bytes([buf[1], buf[2]]));
                    }
                }
                Ok((len, from)) => {
                    strangers += 1;
                    if strangers <= 5 {
                        diag::log!("punch: knock got stray packet from {from} len={len}");
                    }
                }
                Err(err) => {
                    errors += 1;
                    if errors <= 3 {
                        diag::log!("punch: knock recv error: {err}");
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await
                }
            }
        }
    }
    diag::log!(
        "punch: knock done heard={heard} probed_port={port:?} strays={strangers} recv_errors={errors}"
    );
    set_ttl(&sockets, normal_ttl);
    let socket = sockets.swap_remove(winner);
    if winner != 0 {
        grow_receive_buffer(&socket);
    }
    Ok((socket, heard, port))
}

/// 拨号方：向开门方的地址发起 QUIC 连接，只接受指纹匹配的证书。
/// 有多个候选地址（局域网地址、公网地址）时同时尝试，用最先连上的那个。
async fn dial(
    socket: std::net::UdpSocket,
    servers: Vec<SocketAddr>,
    cert_fp: &str,
    token: &str,
    transport: Arc<quinn::TransportConfig>,
) -> Result<Tunnel> {
    let config = quic_client_config(Some(cert_fp), ALPN, transport)?;
    let mut endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        Arc::new(quinn::TokioRuntime),
    )?;
    endpoint.set_default_client_config(config);

    // 每隔一小段时间向每个地址重新发起一次连接，直到有一条握手成功或总时限到。
    // 开门方是分批、分阶段开门的，拨号方的包要够密，才能在门刚打开时就进去。
    let mut attempts = tokio::task::JoinSet::new();
    let last_err = std::sync::Mutex::new(String::new());
    let first_ok = async {
        let (mut dials, mut failures) = (0u32, 0u32);
        let mut redial = tokio::time::interval(REDIAL_INTERVAL);
        loop {
            tokio::select! {
                _ = redial.tick() => {
                    for server in &servers {
                        match endpoint.connect(*server, "ggyc") {
                            Ok(connecting) => {
                                dials += 1;
                                attempts.spawn(connecting);
                            }
                            Err(err) => *last_err.lock().unwrap_or_else(|e| e.into_inner()) = err.to_string(),
                        }
                    }
                }
                Some(joined) = attempts.join_next() => {
                    match joined {
                        Ok(Ok(conn)) => {
                            diag::log!("punch: handshake succeeded after dials={dials} peer={}", conn.remote_address());
                            return conn;
                        }
                        Ok(Err(err)) => {
                            failures += 1;
                            if failures <= 3 || failures % 10 == 0 {
                                diag::log!("punch: dial attempt failed (failures={failures}): {err}");
                            }
                            *last_err.lock().unwrap_or_else(|e| e.into_inner()) = err.to_string();
                        }
                        Err(err) => *last_err.lock().unwrap_or_else(|e| e.into_inner()) = err.to_string(),
                    }
                }
            }
        }
    };
    let conn = match tokio::time::timeout(PUNCH_TIMEOUT, first_ok).await {
        Ok(conn) => conn,
        Err(_) => bail!(
            "打洞失败：对方 {servers:?} 已开门，但 {} 秒内本机的包没能打通（最后一次连接的结果：{}）",
            PUNCH_TIMEOUT.as_secs(),
            last_err.lock().unwrap_or_else(|e| e.into_inner())
        ),
    };
    let mut stream = conn.open_uni().await?;
    stream.write_all(token.as_bytes()).await?;
    stream.finish()?;
    Ok(Tunnel { conn, endpoint })
}

fn transport() -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    // 保活间隔要短于常见 NAT 的 UDP 映射超时（约 30 秒）。
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_idle_timeout(Some(Duration::from_secs(30).try_into().unwrap()));
    Arc::new(transport)
}

/// 只接受指纹与信令中一致的那张证书。
#[derive(Debug)]
struct PinnedCert {
    /// 为空时不核对
    fingerprint: Option<String>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if self.fingerprint.as_deref().is_none_or(|expected| blake3::hash(end_entity).to_hex().as_str() == expected) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("对方证书与信令中的指纹不一致".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// 向多个 STUN 服务器询问本套接字的公网地址，返回公网 IP 和各服务器看到的端口。
async fn stun_probe(socket: &UdpSocket) -> Result<(Ipv4Addr, Vec<u16>)> {
    let mut pending = Vec::new();
    for (i, addr) in resolve_stun(&STUN_SERVERS, false).await.into_iter().enumerate() {
        let mut tid = [0u8; 12];
        tid[0] = i as u8;
        tid[1..].copy_from_slice(&iroh::SecretKey::generate().to_bytes()[..11]);
        let mut request = [0u8; 20];
        request[1] = 1; // Binding Request
        request[4..8].copy_from_slice(&STUN_MAGIC.to_be_bytes());
        request[8..].copy_from_slice(&tid);
        pending.push((addr, tid, request));
    }

    let mut answers: Vec<Option<SocketAddrV4>> = vec![None; pending.len()];
    let mut buf = [0u8; 1024];
    // 发两轮，防止个别包丢失。有 3 个以上服务器回应之后最多再等 150 毫秒就够用了：
    // 常有一两个服务器不回应，等满时限每轮打洞要白等一两秒。
    const ENOUGH: usize = 3;
    for _ in 0..2 {
        for (i, (addr, _, request)) in pending.iter().enumerate() {
            if answers[i].is_none() {
                let _ = socket.send_to(request, addr).await;
            }
        }
        let mut deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
        while answers.iter().any(Option::is_none) {
            let Ok(Ok((len, _))) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await else {
                break;
            };
            let data = &buf[..len];
            if len < 20 {
                continue;
            }
            if let Some(i) = pending.iter().position(|(_, tid, _)| tid[..] == data[8..20]) {
                answers[i] = parse_mapped_address(data);
            }
            if answers.iter().flatten().count() >= ENOUGH {
                deadline = deadline.min(tokio::time::Instant::now() + Duration::from_millis(150));
            }
        }
        if answers.iter().flatten().count() >= ENOUGH {
            break;
        }
    }

    for ((server, _, _), answer) in pending.iter().zip(&answers) {
        match answer {
            Some(mapped) => diag::log!("stun: {server} sees local as {mapped}"),
            None => diag::log!("stun: {server} no response"),
        }
    }
    let seen: Vec<SocketAddrV4> = answers.into_iter().flatten().collect();
    if seen.len() < 2 {
        bail!("探测不到本机的公网地址：UDP 可能被屏蔽（{} 个 STUN 服务器只有 {} 个有回应）", pending.len(), seen.len());
    }
    let ip = *seen[0].ip();
    if seen.iter().any(|a| *a.ip() != ip) {
        bail!("本机对不同目的地使用了不同的公网 IP，无法打洞");
    }
    Ok((ip, seen.iter().map(|a| a.port()).collect()))
}

fn parse_mapped_address(data: &[u8]) -> Option<SocketAddrV4> {
    let mut pos = 20;
    while pos + 4 <= data.len() {
        let kind = u16::from_be_bytes([data[pos], data[pos + 1]]);
        let len = u16::from_be_bytes([data[pos + 2], data[pos + 3]]) as usize;
        let value = data.get(pos + 4..pos + 4 + len)?;
        if (kind == 0x0020 || kind == 0x0001) && len >= 8 && value[1] == 1 {
            let mut port = u16::from_be_bytes([value[2], value[3]]);
            let mut ip = u32::from_be_bytes([value[4], value[5], value[6], value[7]]);
            if kind == 0x0020 {
                // XOR-MAPPED-ADDRESS
                port ^= (STUN_MAGIC >> 16) as u16;
                ip ^= STUN_MAGIC;
            }
            return Some(SocketAddrV4::new(Ipv4Addr::from(ip), port));
        }
        pos += 4 + len + (4 - len % 4) % 4;
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn growing_the_receive_buffer_keeps_the_socket() {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = socket.local_addr().unwrap();
        let before = socket2::SockRef::from(&socket).recv_buffer_size().unwrap();
        grow_receive_buffer(&socket);
        let after = socket2::SockRef::from(&socket).recv_buffer_size().unwrap();
        assert!(after >= before);
        assert_eq!(socket.local_addr().unwrap(), addr);
        socket.send_to(b"ok", addr).await.unwrap();
        let mut bytes = [0; 2];
        socket.recv_from(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"ok");
    }

    fn peer(fixed: bool, ports: Vec<u16>) -> Hello {
        Hello {
            fixed,
            ip: Ipv4Addr::new(203, 0, 113, 7),
            ports,
            local: Vec::new(),
            cert_fp: String::new(),
            token: String::new(),
            v6: None,
        }
    }

    fn test_cert() -> (CertificateDer<'static>, PrivatePkcs8KeyDer<'static>) {
        let cert = rcgen::generate_simple_self_signed(vec!["ggyc".to_string()]).unwrap();
        (cert.cert.der().clone(), PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()))
    }

    #[test]
    fn likely_ports_cover_a_near_hint_base() {
        let hints = PeerHints { min_port: Some(40_000), ..Default::default() };
        let likely = likely_ports(40_100, &hints);
        // 起点往下 8 个一直到最小端口往上 64 个
        assert!(likely.contains(&39_992));
        assert!(likely.contains(&40_164));
        assert!(likely.len() <= MAX_FIRST_TIER);
    }

    #[test]
    fn likely_ports_ignore_most_of_a_far_hint_base() {
        // 以前：起点 1024、这次最小端口 60000 时第 0 级要发约 59000 个包（约 150 秒）
        let hints = PeerHints { min_port: Some(1024), last_port: Some(2000), ..Default::default() };
        let likely = likely_ports(60_000, &hints);
        assert!(likely.len() <= MAX_FIRST_TIER, "第 0 级端口数 {}", likely.len());
        let below: Vec<u16> = likely.iter().copied().filter(|p| *p < 60_000 && *p > 3000).collect();
        assert_eq!(*below.first().unwrap(), 60_000 - MAX_HINT_REACH);
        // 上次打通的端口附近仍然照顾到
        assert!(likely.contains(&2000));
    }

    #[test]
    fn first_tier_is_bounded_for_any_hints() {
        for (lo, base, last) in [(65_000, 1024, 1024), (1024, 1024, 65_535), (30_000, 29_999, 30_500), (5000, 1, 65_535)] {
            let hints = PeerHints {
                ips: vec![Ipv4Addr::new(198, 51, 100, 1), Ipv4Addr::new(198, 51, 100, 2)],
                min_port: Some(base),
                last_port: Some(last),
            };
            let tiers = public_tiers(&peer(false, vec![lo, lo.saturating_add(3)]), &hints).unwrap();
            // 其他公网 IP 那一级排在后面，发不完由 FIRST_ROUND_BUDGET 截断
            let first = tiers[0].targets.len();
            assert!(first <= MAX_FIRST_TIER, "lo={lo} base={base} last={last}: 第 0 级 {first} 个");
            // 第一轮按每 20 毫秒 8 个的节奏，能在时限内发完
            let spray_ms = first.div_ceil(8) as u64 * 20;
            assert!(spray_ms <= FIRST_ROUND_BUDGET.as_millis() as u64);
        }
    }

    #[test]
    fn fixed_peer_ignores_port_hints() {
        let hints = PeerHints { min_port: Some(1024), last_port: Some(1100), ..Default::default() };
        let tiers = public_tiers(&peer(true, vec![50_000, 50_000]), &hints).unwrap();
        assert_eq!(tiers.len(), 1);
        assert_eq!(tiers[0].targets, vec![SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 50_000))]);
    }

    #[test]
    fn early_signals_are_routed_by_role() {
        assert!(!opener_has_ready(None).unwrap());
        assert!(opener_has_ready(Some(Signal::Ready)).unwrap());
        assert!(opener_has_ready(Some(Signal::Opened)).is_err());
        assert!(!dialer_has_opened(None).unwrap());
        assert!(dialer_has_opened(Some(Signal::Opened)).unwrap());
        assert!(dialer_has_opened(Some(Signal::Ready)).is_err());
    }

    /// 本机能开 IPv6 回环套接字时返回一对：等连接的一方用的套接字、"对方"的地址。
    fn v6_pair() -> Option<(std::net::UdpSocket, SocketAddrV6)> {
        let mine = std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).ok()?;
        let other = std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).ok()?;
        let SocketAddr::V6(addr) = other.local_addr().ok()? else { return None };
        mine.set_nonblocking(true).ok()?;
        Some((mine, addr))
    }

    async fn run_accept_v6_with_signal(signal: Signal) -> Option<(Result<Tunnel>, Option<Signal>, Duration)> {
        let (socket, peer_addr) = v6_pair()?;
        let (cert, key) = test_cert();
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let started = Instant::now();
        let mut early = None;
        let mut reader = crate::net::FrameReader::new(&mut reader);
        let accepting = accept_v6(socket, peer_addr, cert, key, "token", transport(), &mut reader, &mut early);
        let sending = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            write_frame(&mut writer, &signal).await.unwrap();
        };
        let (result, ()) = tokio::join!(accepting, sending);
        Some((result, early, started.elapsed()))
    }

    #[tokio::test]
    async fn accept_v6_keeps_opened_for_ipv4_phase() {
        // 发起方做开门方：它等 Ready 超时后发的 Opened 会落在本机还在等 IPv6 的时候
        let Some((result, early, took)) = run_accept_v6_with_signal(Signal::Opened).await else {
            eprintln!("没有 IPv6 回环，跳过");
            return;
        };
        assert!(result.is_err());
        assert_eq!(early, Some(Signal::Opened), "Opened 不能被丢掉");
        assert!(took < Duration::from_secs(2), "读到信令应立刻退出，用了 {took:?}");
        // 之后的 IPv4 拨号流程不再等 Opened
        assert!(dialer_has_opened(early).unwrap());
    }

    #[tokio::test]
    async fn accept_v6_returns_on_ready_without_candidates() {
        let Some((result, early, took)) = run_accept_v6_with_signal(Signal::Ready).await else {
            eprintln!("没有 IPv6 回环，跳过");
            return;
        };
        assert!(result.is_err());
        assert_eq!(early, Some(Signal::Ready));
        assert!(took < Duration::from_secs(2), "用了 {took:?}");
        assert!(opener_has_ready(early).unwrap());
    }

    #[tokio::test]
    async fn accept_v6_gives_up_when_pending_candidate_fails_after_ready() {
        let Some((socket, _)) = v6_pair() else {
            eprintln!("没有 IPv6 回环，跳过");
            return;
        };
        let SocketAddr::V6(server_addr) = socket.local_addr().unwrap() else { unreachable!() };
        // "对方"：真正发起 QUIC 连接、但口令不对的拨号方，让一条候选处在校验中
        let dialer_socket = std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V6(dialer_addr) = dialer_socket.local_addr().unwrap() else { unreachable!() };
        let (cert, key) = test_cert();
        let fp = blake3::hash(&cert).to_hex().to_string();
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let started = Instant::now();
        let mut early = None;
        let mut reader = crate::net::FrameReader::new(&mut reader);
        let accepting = accept_v6(socket, dialer_addr, cert, key, "right", transport(), &mut reader, &mut early);
        let peer_side = async {
            let mut endpoint = quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                None,
                dialer_socket,
                Arc::new(quinn::TokioRuntime),
            )
            .unwrap();
            endpoint.set_default_client_config(quic_client_config(Some(&fp), ALPN, transport()).unwrap());
            let conn = endpoint.connect(SocketAddr::V6(server_addr), "ggyc").unwrap().await.unwrap();
            // 候选已经在校验口令时，对方转去 IPv4（发 Ready），随后出示错误的口令
            write_frame(&mut writer, &Signal::Ready).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            let mut stream = conn.open_uni().await.unwrap();
            stream.write_all(b"wrong").await.unwrap();
            stream.finish().unwrap();
            let _ = conn.closed().await;
            endpoint
        };
        let (result, _endpoint) = tokio::join!(accepting, peer_side);
        assert!(result.is_err());
        assert_eq!(early, Some(Signal::Ready));
        // 以前要等满 V6_ACCEPT_TIMEOUT（8 秒）
        assert!(started.elapsed() < Duration::from_secs(4), "用了 {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn abort_on_drop_stops_task() {
        let ticks = Arc::new(AtomicUsize::new(0));
        let guard = AbortOnDropHandle::new(tokio::spawn({
            let ticks = ticks.clone();
            async move {
                loop {
                    ticks.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }));
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(guard);
        tokio::time::sleep(Duration::from_millis(20)).await;
        let stopped_at = ticks.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(stopped_at > 0);
        assert_eq!(ticks.load(Ordering::Relaxed), stopped_at);
    }

    /// 开门方只猜中其中一个套接字的端口：不等"已开门"通知，就该换用被猜中的那个。
    #[tokio::test]
    async fn knock_picks_the_socket_the_opener_hit() {
        let opener = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let server = opener.local_addr().unwrap();
        let mut sockets = Vec::new();
        for _ in 0..4 {
            sockets.push(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
        }
        let ttl = sockets[0].ttl().unwrap();
        let hit = sockets[2].local_addr().unwrap();
        let [high, low] = hit.port().to_be_bytes();
        opener.send_to(&[0, high, low], hit).await.unwrap();
        let servers = [server];
        let knocking = knock(sockets, &servers, std::future::pending());
        let (socket, heard, port) = tokio::time::timeout(Duration::from_secs(2), knocking).await.unwrap().unwrap();
        assert_eq!(socket.local_addr().unwrap(), hit);
        assert_eq!((heard, port), (1, Some(hit.port())));
        assert_eq!(socket.ttl().unwrap(), ttl, "连接前要改回正常的 TTL");
    }

    /// 对方回 ICMP 错误（这里用本机没人监听的端口触发“端口不可达”）后，接收不能报错。
    #[cfg(windows)]
    #[tokio::test]
    async fn icmp_errors_do_not_break_receiving() {
        let closed = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap();
        for quiet in [false, true] {
            let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            if quiet {
                assert!(ignore_icmp_errors(&socket), "两个开关都要设置成功");
            }
            socket.send_to(&[0], closed).await.unwrap();
            let mut buf = [0u8; 16];
            let got = tokio::time::timeout(Duration::from_millis(300), socket.recv_from(&mut buf)).await;
            assert_eq!(matches!(got, Ok(Err(_))), !quiet, "quiet={quiet}: {got:?}");
        }
    }

    /// 一直听不到时，通知之后等满 [`KNOCK_PHASE`] 就用第一个套接字照常连接；协商出错则立即失败。
    #[tokio::test]
    async fn knock_gives_up_after_opened_or_on_error() {
        let silent = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let server = silent.local_addr().unwrap();
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mine = socket.local_addr().unwrap();
        let started = Instant::now();
        let (socket, heard, _) = knock(vec![socket], &[server], async { Ok(()) }).await.unwrap();
        assert_eq!((socket.local_addr().unwrap(), heard), (mine, 0));
        assert!(started.elapsed() >= KNOCK_PHASE && started.elapsed() < KNOCK_PHASE * 2);
        assert!(knock(vec![socket], &[server], async { bail!("断了") }).await.is_err());
    }

    /// 开门的 future 被上层取消（`select!` 的其他分支先完成、会话退出）后，不能再往外发包。
    #[tokio::test]
    async fn cancelled_open_stops_spraying() {
        let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let target = receiver.local_addr().unwrap();
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let tiers = vec![Tier { after: Duration::ZERO, label: "test", targets: vec![target] }];
        let (cert, key) = test_cert();
        let (mut writer, _reader) = tokio::io::duplex(1024);
        let mut report = PunchReport::default();
        // 远短于 OPEN_TIMEOUT：外层 future 在等连接时被丢弃
        let opening = open_and_accept(socket, tiers, cert, key, "token", &mut writer, transport(), &mut report);
        assert!(tokio::time::timeout(Duration::from_millis(800), opening).await.is_err());

        let mut buf = [0u8; 16];
        let drain = |buf: &mut [u8]| {
            let mut n = 0;
            while receiver.try_recv_from(buf).is_ok() {
                n += 1;
            }
            n
        };
        assert!(drain(&mut buf) > 0, "取消之前应当发过包");
        tokio::time::sleep(TIER_INTERVAL * 3).await;
        assert_eq!(drain(&mut buf), 0, "取消之后不应再发包");
    }
}
