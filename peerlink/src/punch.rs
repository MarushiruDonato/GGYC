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
//!   端口完全随机、没有规律可猜时开得更多，开门方不重复地扫描整个端口范围。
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
/// 拨号方的公网端口完全随机时开这么多个，开门方扫描端口去碰。
const SCAN_SOCKETS: usize = 64;
/// 开门方扫描端口的总时限。拨号方开 64 个套接字时，这段时间里一个都碰不到的可能性约万分之三。
const SCAN_TIME: Duration = Duration::from_secs(10);
/// 旧版拨号方从准备好起只等 10 秒，要在那之前扫完并通知它。
const SCAN_TIME_OLD_PEER: Duration = Duration::from_secs(8);
/// 扫描先慢后快：前一段每秒这么多个，之后每秒这么多个。
const SCAN_SLOW: Duration = Duration::from_secs(3);
const SCAN_SLOW_RATE: u64 = 250;
const SCAN_FAST_RATE: u64 = 1000;
/// 扫描的端口范围：NAT 一般不分配 1024 以下的端口。
const SCAN_FROM: u16 = 1024;
/// 开门方等拨号方"可以开始了"通知的时限，超时照常开门。
const READY_TIMEOUT: Duration = Duration::from_secs(4);
/// 拨号方等"已开门"通知的时限：要盖住开门方等 Ready 的时限加第一轮发包的时限，再留些余量。
const OPENED_TIMEOUT: Duration = Duration::from_secs(10);
/// IPv6 直连：拨号方尝试这么久，不通就改走 IPv4 打洞。只有 IPv6 一条路时多等一会儿，
/// 可能在同一个局域网时少等一会儿。
const V6_DIAL_TIMEOUT: Duration = Duration::from_millis(2000);
const V6_ONLY_DIAL_TIMEOUT: Duration = Duration::from_millis(3500);
const V6_LAN_DIAL_TIMEOUT: Duration = Duration::from_millis(1200);
/// 可能在同一个局域网时，局域网地址先走，IPv6 晚这么久才开始。
const V6_LAN_DELAY: Duration = Duration::from_millis(250);
/// IPv6 直连：等连接的一方最多等这么久（拨号方放弃时会提前通知，一般等不到这个时限）。
const V6_ACCEPT_TIMEOUT: Duration = Duration::from_secs(8);
const V6_STUN_SERVERS: [&str; 2] = ["stun.cloudflare.com:3478", "stun.l.google.com:19302"];
/// 拨号方每隔这么久重新发起一次连接：QUIC 自己的重发间隔是 1、2、4 秒，太稀。
const REDIAL_INTERVAL: Duration = Duration::from_millis(400);
/// 对方扫描期间，另开的那个套接字每隔这么久重新发起一次连接。
const SCAN_REDIAL_INTERVAL: Duration = Duration::from_secs(1);
/// 最多认对方报告的这么多个其他出口 IP。
const MAX_OTHER_IPS: usize = 4;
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
    /// 本方有多条出口线路时，STUN 服务器看到的其他公网 IP。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    other_ips: Vec<Ipv4Addr>,
    /// 本方会把局域网、IPv6、公网几条路都试一遍，也会处理端口完全随机的网络。
    /// 旧版没有这一项：可能在同一个局域网时它不试 IPv6，公网 IP 相同时不试公网，
    /// 对方端口随机时不肯开门。双方走哪几条路必须一致，所以对方是旧版时照旧版的来。
    #[serde(default)]
    all_paths: bool,
    /// 试 IPv6 时一起试局域网地址用的套接字端口，和 `local` 里的端口不同：
    /// 没连上时后面的打洞要用一个干净的套接字。0 表示没有。
    #[serde(default)]
    lan_port: u16,
}

impl Hello {
    /// 本方出现过的所有公网 IP，`ip` 排最前面。
    fn exits(&self) -> Vec<Ipv4Addr> {
        let mut exits = vec![self.ip];
        for ip in self.other_ips.iter().take(MAX_OTHER_IPS) {
            if !exits.contains(ip) {
                exits.push(*ip);
            }
        }
        exits
    }

    fn lan_direct(&self) -> Vec<SocketAddr> {
        if self.lan_port == 0 {
            return Vec::new();
        }
        self.local.iter().map(|addr| SocketAddr::from((*addr.ip(), self.lan_port))).collect()
    }

    fn random_ports(&self) -> bool {
        classify(&self.ports) == NatKind::SymmetricRandom
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Signal {
    /// 开门方已经发完第一轮包（要扫描端口时是扫描完了），拨号方可以开始连接。
    Opened,
    /// 拨号方准备好走 IPv4 打洞了（IPv6 没有或没打通），开门方可以开始发包。
    /// 开门方要扫描端口、而拨号方还在等 IPv6 时，开门方也发它，让拨号方转到 IPv4 来。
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
    /// 前几轮 IPv6 没连上，这一轮不试了。由发起方决定，对方看到没有 IPv6 地址也就不等。
    pub skip_v6: bool,
}

/// 开门方的一级目标：打洞开始 `after` 之后启用，之后每轮都发。
struct Tier {
    after: Duration,
    label: &'static str,
    targets: Vec<SocketAddr>,
}

/// 对方的公网端口完全随机时，开门方怎么扫描。
struct Scan {
    ips: Vec<Ipv4Addr>,
    time: Duration,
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
    /// 有多条出口线路时看到的其他公网 IP
    pub other_ips: Vec<Ipv4Addr>,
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
        let public: Vec<String> =
            std::iter::once(&self.public_ip).chain(&self.other_ips).map(|ip| ip.to_string()).collect();
        write!(
            f,
            "public {}, ports {:?}, NAT {nat}; LAN candidates {}",
            public.join(" / "),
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
    /// 这一轮试过 IPv6，没连上
    pub v6_failed: bool,
    /// 拨号方的公网端口完全随机，这一轮靠开门方扫描端口
    pub scan: bool,
    /// 开门方：扫描发了多少个包
    pub scan_sent: Option<u32>,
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
        if self.scan {
            let sent = self.scan_sent.map_or(String::new(), |n| format!(", {n} packets sent"));
            writeln!(f, "  scan      dialer ports are random, opener scans the port range{sent}")?;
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
    let lan_socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok();
    for socket in std::iter::once(&socket).chain(&socket6).chain(&lan_socket) {
        grow_receive_buffer(socket);
    }
    let (v4, my_v6) = tokio::join!(stun_probe(&socket), async {
        match &socket6 {
            Some(socket6) if !hints.skip_v6 => probe_v6_on(socket6).await,
            _ => None,
        }
    });
    let Seen { ip, other_ips, ports } = v4?;
    diag::log!("punch: local IPv6 {my_v6:?}");
    report.v6_mine = my_v6;
    report.stun_ms = Some(started.elapsed().as_millis() as u64);
    let fixed = ports.iter().all(|p| *p == ports[0]);
    let local_port = socket.local_addr()?.port();
    diag::log!(
        "punch: start as {}, local_port={local_port} public={ip} other_ips={other_ips:?} stun_ports={ports:?} lan={local_ips:?}",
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
        other_ips,
        all_paths: true,
        lan_port: lan_socket.as_ref().and_then(|s| s.local_addr().ok()).map_or(0, |addr| addr.port()),
    };
    let side = |h: &Hello| PunchSide {
        public_ip: h.ip,
        other_ips: h.exits().split_off(1),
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
        "punch: got peer candidates public={:?} ports={:?} fixed={} lan={:?} all_paths={} hints={hints:?}",
        peer.exits(), peer.ports, peer.fixed, peer.local, peer.all_paths
    );
    if !peer.ports.is_empty() {
        report.peer = Some(side(&peer));
    }
    let token = if initiator { mine.token.clone() } else { peer.token.clone() };
    if peer.ports.is_empty() {
        bail!("对方没有给出公网地址");
    }

    // 公网 IP 相同，可能在同一个路由器后面，也可能只是同一个运营商 NAT 下的两户人家，
    // 所以局域网地址要试，公网和 IPv6 也要试（对方是旧版时它只试局域网）。
    let same_nat = mine.exits().iter().any(|ip| peer.exits().contains(ip))
        && !peer.local.is_empty()
        && !mine.local.is_empty();
    // 公网 IP 不同也可能在同一个局域网（路由器有多条出口时就是这样）。双方有同网段的
    // 地址时，局域网地址和公网地址一起试；碰巧同网段的两个不同局域网只是多发几个包。
    let try_lan = same_nat || shares_subnet(&mine.local, &peer.local);

    // 走公网时由映射固定的一方开门，都固定时由被发起方开门；两边都不固定就走不了公网。
    let public_opener = match (mine.fixed, peer.fixed) {
        _ if same_nat && !peer.all_paths => None,
        (true, false) => Some(true),
        (false, true) => Some(false),
        (true, true) => Some(!initiator),
        (false, false) => None,
    };
    // 旧版的开门方见到本机端口随机就不开门了，公网这条路走不通
    let refused = public_opener == Some(false) && mine.random_ports() && !peer.all_paths;
    let try_public = public_opener.is_some() && !refused;
    // 拨号方的端口完全随机：开门方扫描，拨号方多开套接字
    let scanning = try_public && if public_opener == Some(true) { peer.random_ports() } else { mine.random_ports() };

    // 双方都有公网 IPv6 时先试 IPv6 直连：地址和端口都是确定的，两边同时往对方发包，
    // 各自的防火墙就会放行回程，不需要猜端口。可能在同一个局域网时，局域网地址一起试并且先走。
    report.v6_peer = peer.v6;
    // 这个阶段提前读到的 IPv4 阶段信令（见 [`accept_direct`]），留给后面的 IPv4 流程用
    let mut early: Option<Signal> = None;
    let mut signal_reader = crate::net::FrameReader::new(rx);
    let mut dialed_v6 = false;
    match (socket6, my_v6, peer.v6) {
        (Some(socket6), Some(_), Some(peer_v6)) if !try_lan || peer.all_paths => {
            report.stage = "IPv6 direct";
            let started = Instant::now();
            let lan = peer.lan_direct();
            let mut paths = Vec::new();
            if let Some(socket) = lan_socket.filter(|_| try_lan && !lan.is_empty()) {
                paths.push(DirectPath { socket: socket.into_std()?, targets: lan, after: Duration::ZERO });
            }
            let after = if paths.is_empty() { Duration::ZERO } else { V6_LAN_DELAY };
            paths.push(DirectPath { socket: socket6.into_std()?, targets: vec![peer_v6.into()], after });
            let outcome = if initiator {
                dialed_v6 = true;
                let limit = match (try_lan, try_public) {
                    (true, _) => V6_LAN_DIAL_TIMEOUT,
                    (false, true) => V6_DIAL_TIMEOUT,
                    (false, false) => V6_ONLY_DIAL_TIMEOUT,
                };
                dial_direct(paths, &peer.cert_fp, &token, transport.clone(), limit).await
            } else {
                accept_direct(
                    paths,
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
                    diag::log!("punch: connected directly peer={} in {ms} ms", tunnel.peer_addr());
                    if tunnel.peer_addr().is_ipv6() {
                        report.v6_result = Some(format!("connected directly in {ms} ms"));
                    } else {
                        report.try_lan = true;
                        report.v6_result = Some("not needed, LAN connected first".to_string());
                    }
                    report.connect_ms = Some(ms as u64);
                    return Ok(tunnel);
                }
                Err(err) => {
                    diag::log!("punch: IPv6 failed after {} ms, falling back to IPv4: {err:#}", started.elapsed().as_millis());
                    report.v6_result = Some(format!("failed ({err:#})"));
                    report.v6_failed = true;
                }
            }
        }
        _ if hints.skip_v6 => report.v6_result = Some("skipped, failed in an earlier round".to_string()),
        (_, None, _) => report.v6_result = Some("no usable local IPv6".to_string()),
        (_, _, None) => report.v6_result = Some("peer has no usable IPv6".to_string()),
        _ => report.v6_result = Some("same LAN, not needed".to_string()),
    }

    if refused && !try_lan {
        bail!("打洞失败：本机的公网端口是随机分配的，对方的 GG远程 版本太旧，处理不了这种网络，请先把对方更新到最新版");
    }
    // 只走局域网时也由被发起方开门：一方先向对方发包，系统防火墙才会放行对方随后发来的连接。
    let i_open = match public_opener {
        Some(i_open) => i_open,
        None if try_lan => !initiator,
        None => bail!(
            "打洞失败：双方的网络都是对称型 NAT（本机 {}，对方 {}），端口都无法事先确定，只能走 IPv6，但{}",
            mine.ip,
            peer.ip,
            match (mine.v6, peer.v6) {
                (Some(_), Some(_)) => "这次 IPv6 没有连上",
                (None, Some(_)) => "本机没有可用的 IPv6",
                (Some(_), None) => "对方没有可用的 IPv6",
                (None, None) => "双方都没有可用的 IPv6",
            }
        ),
    };

    diag::log!(
        "punch: role={} same_nat={same_nat} try_lan={try_lan} try_public={try_public} scanning={scanning}",
        if i_open { "opener" } else { "dialer" },
    );
    report.i_open = Some(i_open);
    report.try_lan = try_lan;
    report.try_public = try_public;
    report.scan = scanning;
    report.stage = "punch";
    let started = Instant::now();

    let lan: Vec<SocketAddr> =
        if try_lan { peer.local.iter().map(|a| SocketAddr::V4(*a)).collect() } else { Vec::new() };
    let result = if i_open {
        let mut tiers = vec![Tier { after: Duration::ZERO, label: "LAN addresses", targets: lan }];
        let scan = scanning.then(|| Scan {
            ips: peer.exits(),
            time: if peer.all_paths { SCAN_TIME } else { SCAN_TIME_OLD_PEER },
        });
        if try_public && !scanning {
            let exits = peer.exits();
            report.alt_ips = hints.ips.iter().copied().filter(|ip| !exits.contains(ip)).collect();
            tiers.extend(public_tiers(&peer, hints)?);
        }
        tiers.retain(|t| !t.targets.is_empty());
        // IPv6 没连上时对方可能还在等它。平时由 Opened 告诉对方转到 IPv4；扫描时 Opened 要等
        // 扫描完才发，所以先发 Ready 叫醒它。旧版不认识这种用法，只能一开始就发 Opened。
        let wake = scanning && dialed_v6;
        if wake && peer.all_paths {
            write_frame(tx, &Signal::Ready).await?;
        }
        let notify_early = wake && !peer.all_paths;
        // 等拨号方说可以开始（它可能刚试完 IPv6）。旧版本的对方不会发这个通知，超时就照常开门。
        // When our IPv6 dial timed out, Opened also tells the IPv6 listener
        // to switch to IPv4. Waiting for Ready first would strand both peers.
        let ready = if opener_has_ready(early)? || (dialed_v6 && !(wake && peer.all_paths)) {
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
        let plan = OpenPlan { tiers, scan, notify_early };
        open_and_accept(socket.into_std()?, plan, cert_der, key_der, &token, tx, transport, report).await
    } else {
        let public: Vec<SocketAddr> = if try_public {
            peer.exits().into_iter().map(|ip| SocketAddr::from((ip, peer.ports[0]))).collect()
        } else {
            Vec::new()
        };
        let mut servers = lan;
        servers.extend(&public);
        let mut sockets = vec![socket];
        if try_public && !mine.fixed {
            for _ in 1..if scanning { SCAN_SOCKETS } else { DIAL_SOCKETS } {
                sockets.extend(UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok());
            }
        }
        // 对方是全锥或公网地址时，陌生来包直接就能进，不用等它扫描。普通包可能让对方的路由器
        // 记下陌生来包，所以另开一个套接字来试，不影响等着被扫描的那些。
        let direct = if scanning { UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok() } else { None };
        // 对方做开门方而本机还在等 IPv6 时，它的"已开门"可能已经在 IPv6 阶段读到了：
        // 这时对方已经不再读信令，不用再发 Ready，直接开始连接。
        let already_open = dialer_has_opened(early, scanning)?;
        if !already_open {
            write_frame(tx, &Signal::Ready).await?;
        }
        let opened = async {
            if !already_open {
                let limit = if scanning { SCAN_TIME + READY_TIMEOUT } else { OPENED_TIMEOUT };
                let signal = tokio::time::timeout(limit, signal_reader.read())
                    .await
                    .ok()
                    .with_context(|| format!("{} 秒内没有等到对方开门", limit.as_secs()))??;
                if matches!(signal, Signal::Ready) {
                    bail!("打洞协商出错：拨号方收到了映射通知");
                }
            }
            diag::log!("punch: peer opened after {} ms", started.elapsed().as_millis());
            anyhow::Ok(())
        };
        let knocked = async {
            let (socket, heard, port) = knock(sockets, &servers, opened).await?;
            report.probes_heard = Some(heard);
            report.probe_port = port;
            let timing = DialTiming { limit: PUNCH_TIMEOUT, redial: REDIAL_INTERVAL };
            dial(socket.into_std()?, servers.clone(), &peer.cert_fp, &token, transport.clone(), timing).await
        };
        match direct {
            None => knocked.await,
            Some(direct) => {
                #[cfg(windows)]
                ignore_icmp_errors(&direct);
                grow_receive_buffer(&direct);
                let timing = DialTiming { limit: SCAN_TIME, redial: SCAN_REDIAL_INTERVAL };
                let direct = dial(direct.into_std()?, public, &peer.cert_fp, &token, transport.clone(), timing);
                tokio::pin!(knocked, direct);
                tokio::select! {
                    // 这条连上就用它；没连上不算失败，继续等扫描的结果
                    Ok(tunnel) = &mut direct => Ok(tunnel),
                    result = &mut knocked => result,
                }
            }
        }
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
/// 开门方要扫描时先发来的是 Ready，只是叫本机转到 IPv4，后面照常发 Ready、等 Opened。
fn dialer_has_opened(early: Option<Signal>, scanning: bool) -> Result<bool> {
    match early {
        None => Ok(false),
        Some(Signal::Opened) => Ok(true),
        Some(Signal::Ready) if scanning => Ok(false),
        Some(Signal::Ready) => bail!("打洞协商出错：拨号方收到了映射通知"),
    }
}

/// 地址已经确定、不用打洞的一条路：IPv6，或者局域网。
struct DirectPath {
    socket: std::net::UdpSocket,
    targets: Vec<SocketAddr>,
    /// 晚这么久才开始发起连接
    after: Duration,
}

/// 直连里等连接的一方：一边往对方地址发小包（让本方防火墙放行对方的来包），一边等对方连进来。
///
/// 对方放弃后接着走 IPv4 打洞流程，会发来那个阶段的信令：对方做拨号方时是 [`Signal::Ready`]，
/// 对方做开门方时是 [`Signal::Opened`]（它等 Ready 超时后照常开门）。这条信令属于 IPv4 打洞阶段，
/// 不能当成错误丢掉，存进 `early` 留给调用方。读到之后没有在校验中的连接就立刻返回；
/// 有的话等它们校验完，全部失败也立刻返回，不再等满时限。
/// 信令流断开时也一样：发起方连上之后可能马上就关掉信令流，这时它的口令往往还在路上。
#[allow(clippy::too_many_arguments)]
async fn accept_direct<R: AsyncRead + Unpin>(
    paths: Vec<DirectPath>,
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    token: &str,
    transport: Arc<quinn::TransportConfig>,
    rx: &mut crate::net::FrameReader<'_, R>,
    early: &mut Option<Signal>,
) -> Result<Tunnel> {
    let config = quic_server_config(cert, key, vec![ALPN.to_vec()], transport)?;
    let (arrived, mut incoming) = tokio::sync::mpsc::unbounded_channel();
    let mut endpoints = Vec::new();
    // 守卫随本函数的 future 一起丢弃：上层取消打洞时这些任务也停下
    let mut tasks = Vec::new();
    for (index, path) in paths.into_iter().enumerate() {
        let sprayer = path.socket.try_clone()?;
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(config.clone()),
            path.socket,
            netsim::runtime(),
        )?;
        diag::log!("punch: waiting for direct connection, spraying {:?}", path.targets);
        endpoints.push(endpoint.clone());
        let arrived = arrived.clone();
        tasks.push(AbortOnDropHandle::new(tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                if arrived.send((index, incoming)).is_err() {
                    break;
                }
            }
        })));
        tasks.push(AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                for target in &path.targets {
                    let _ = sprayer.send_to(&[0u8], target);
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })));
    }
    drop(arrived);
    // 读信令的动作只创建一次、跨循环保留：读到一半被别的分支打断再重读，会把一条消息读坏
    let already = early.is_some();
    let mut seen: Option<Signal> = None;
    let mut closed: Option<anyhow::Error> = None;
    let next_signal = rx.read::<Signal>();
    tokio::pin!(next_signal);
    let accepted = tokio::time::timeout(V6_ACCEPT_TIMEOUT, async {
        let mut candidates = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                next = incoming.recv() => {
                    let (index, incoming) = next.context("通道已关闭")?;
                    diag::log!("punch: direct incoming connection from {}", incoming.remote_address());
                    let token = token.to_string();
                    candidates.spawn(async move { Some((index, check_candidate(incoming, token).await?)) });
                }
                Some(joined) = candidates.join_next() => {
                    if let Ok(Some(found)) = joined {
                        return anyhow::Ok(Some(found));
                    }
                    // 对方已经转去打洞，在途的连接也都没通过：不用再等
                    if candidates.is_empty() {
                        if let Some(err) = closed.take() {
                            return Err(err);
                        }
                        if seen.is_some() {
                            return Ok(None);
                        }
                    }
                }
                signal = &mut next_signal, if !already && seen.is_none() && closed.is_none() => {
                    let signal = match signal {
                        Ok(signal) => signal,
                        Err(err) if candidates.is_empty() => return Err(err),
                        Err(err) => {
                            closed = Some(err);
                            continue;
                        }
                    };
                    diag::log!("punch: got punch-phase signal {signal:?}, peer gave up direct paths");
                    seen = Some(signal);
                    // 对方已经开门：它的直连早就放弃了，在途的连接不会再有结果。
                    // 对方是拨号方时，已经有连接在校验口令就再等一下，否则对方确实放弃了。
                    if signal == Signal::Opened || candidates.is_empty() {
                        return Ok(None);
                    }
                }
            }
        }
    })
    .await;
    drop(tasks);
    if seen.is_some() {
        *early = seen;
    }
    match accepted {
        Ok(Ok(Some((index, conn)))) => Ok(Tunnel { conn, endpoint: endpoints.swap_remove(index) }),
        Ok(Ok(None)) => bail!("对方放弃了直连"),
        Ok(Err(err)) => Err(err),
        Err(_) => bail!("{} 秒内没有连接进来", V6_ACCEPT_TIMEOUT.as_secs()),
    }
}

/// 直连里发起连接的一方：反复向对方的地址发起 QUIC 连接，用最先连上的那条。
async fn dial_direct(
    paths: Vec<DirectPath>,
    cert_fp: &str,
    token: &str,
    transport: Arc<quinn::TransportConfig>,
    limit: Duration,
) -> Result<Tunnel> {
    let config = quic_client_config(Some(cert_fp), ALPN, transport)?;
    let mut routes = Vec::new();
    for path in paths {
        let mut endpoint =
            quinn::Endpoint::new(quinn::EndpointConfig::default(), None, path.socket, netsim::runtime())?;
        endpoint.set_default_client_config(config.clone());
        diag::log!("punch: dialing directly {:?} after {} ms", path.targets, path.after.as_millis());
        routes.push((endpoint, path.targets, path.after));
    }
    let mut attempts = tokio::task::JoinSet::new();
    let started = tokio::time::Instant::now();
    let first_ok = async {
        let mut redial = tokio::time::interval(Duration::from_millis(50));
        let mut next: Vec<Duration> = routes.iter().map(|(_, _, after)| *after).collect();
        loop {
            tokio::select! {
                _ = redial.tick() => for (index, (endpoint, targets, _)) in routes.iter().enumerate() {
                    if started.elapsed() < next[index] {
                        continue;
                    }
                    next[index] = started.elapsed() + Duration::from_millis(300);
                    for target in targets {
                        if let Ok(connecting) = endpoint.connect(*target, "ggyc") {
                            attempts.spawn(async move { connecting.await.map(|conn| (index, conn)) });
                        }
                    }
                },
                Some(joined) = attempts.join_next() => {
                    if let Ok(Ok(found)) = joined {
                        return found;
                    }
                }
            }
        }
    };
    let Ok((index, conn)) = tokio::time::timeout(limit, first_ok).await else {
        bail!("{} ms 内没有连上", limit.as_millis());
    };
    let mut stream = conn.open_uni().await?;
    stream.write_all(token.as_bytes()).await?;
    stream.finish()?;
    Ok(Tunnel { conn, endpoint: routes.swap_remove(index).0 })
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
    let seen = stun_probe(&socket).await?;
    Ok((seen.ip, seen.ports))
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
///
/// 对方报告了多个出口 IP 时，每一级都发到所有出口上。
fn public_tiers(peer: &Hello, hints: &PeerHints) -> Result<Vec<Tier>> {
    let on = |ips: &[Ipv4Addr], ports: &std::collections::BTreeSet<u16>| -> Vec<SocketAddr> {
        ips.iter().flat_map(|ip| ports.iter().map(move |port| SocketAddr::from((*ip, *port)))).collect()
    };
    let span = |ports: &mut std::collections::BTreeSet<u16>, center: u16, before: u16, after: u16| {
        ports.extend(center.saturating_sub(before).max(1024)..=center.saturating_add(after));
    };
    let exits = peer.exits();
    let others: Vec<Ipv4Addr> = hints.ips.iter().copied().filter(|ip| !exits.contains(ip)).collect();
    let lo = *peer.ports.iter().min().context("对方没有给出公网地址")?;

    if peer.fixed {
        let targets = exits.iter().chain(&others).map(|ip| SocketAddr::from((*ip, lo))).collect();
        return Ok(vec![Tier { after: Duration::ZERO, label: "peer fixed address", targets }]);
    }
    let hi = *peer.ports.iter().max().context("对方没有给出公网地址")?;
    let full = (lo.saturating_sub(PREDICT_BEFORE).max(1024)..=hi.saturating_add(PREDICT_AFTER)).collect();
    let likely = likely_ports(lo, hints);
    let mut around = std::collections::BTreeSet::new();
    for &seen in &peer.ports {
        span(&mut around, seen, 4, 16);
    }
    let mut wider = std::collections::BTreeSet::new();
    span(&mut wider, lo, 64, 256);

    Ok(vec![
        Tier { after: Duration::ZERO, label: "likely ports", targets: on(&exits, &likely) },
        Tier { after: Duration::ZERO, label: "other public IPs", targets: on(&others, &likely) },
        Tier { after: Duration::from_millis(500), label: "near observed ports", targets: on(&exits, &around) },
        Tier { after: Duration::from_millis(1000), label: "wider range above min port", targets: on(&exits, &wider) },
        Tier { after: Duration::from_millis(2000), label: "full predicted range", targets: on(&exits, &full) },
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

/// 扫描的顺序：不重复地走遍每个出口 IP 的整个端口范围，相邻的包隔得很开。
fn scan_order(ips: &[Ipv4Addr], seed: u64) -> impl Iterator<Item = SocketAddr> {
    let gcd = |mut a: u64, mut b: u64| {
        while b != 0 {
            (a, b) = (b, a % b);
        }
        a
    };
    let ports = u64::from(u16::MAX - SCAN_FROM) + 1;
    let total = ports * ips.len() as u64;
    // 步长和总数互质，走完一圈之前不会重复
    let mut step = total * 618 / 1000 + seed % 1000;
    while total > 0 && gcd(step, total) != 1 {
        step += 1;
    }
    (0..total).map(move |i| {
        let at = (seed % total + i * step) % total;
        SocketAddr::from((ips[(at / ports) as usize], SCAN_FROM + (at % ports) as u16))
    })
}

/// 扫描到 `elapsed` 时总共该发多少个包。
fn scan_due(elapsed: Duration) -> u64 {
    let slow = elapsed.min(SCAN_SLOW).as_millis() as u64;
    let fast = elapsed.saturating_sub(SCAN_SLOW).as_millis() as u64;
    (slow * SCAN_SLOW_RATE + fast * SCAN_FAST_RATE) / 1000
}

/// 开门方扫描对方的端口，时限到了就返回。
async fn run_scan(socket: &std::net::UdpSocket, scan: &Scan, sent: &std::sync::atomic::AtomicU32) {
    let seed = u64::from_le_bytes(iroh::SecretKey::generate().to_bytes()[..8].try_into().unwrap_or_default()) >> 16;
    let mut order = scan_order(&scan.ips, seed);
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let started = tokio::time::Instant::now();
    let mut count = 0u64;
    while started.elapsed() < scan.time {
        tick.tick().await;
        // 每次最多补这么多个：程序卡了一下也不会一口气发出去一大批
        for _ in 0..scan_due(started.elapsed()).saturating_sub(count).min(40) {
            let Some(target) = order.next() else { return };
            let port = target.port().to_be_bytes();
            let _ = socket.send_to(&[0u8, port[0], port[1]], target);
            count += 1;
        }
        sent.store(count as u32, std::sync::atomic::Ordering::Relaxed);
    }
}

/// 开门方这一轮怎么发包。
struct OpenPlan {
    tiers: Vec<Tier>,
    scan: Option<Scan>,
    /// 要扫描，但一开始就得通知拨号方（见调用处）
    notify_early: bool,
}

/// 开门方：反复向目标地址发包，同时等待对方的 QUIC 连接进来。
///
/// 分级的目标：先发最早启用的那一级，通知对方，之后每 [`TIER_INTERVAL`] 把已启用的各级重发一轮。
/// 要扫描端口时，扫描完才通知：拨号方在收到通知之前一直安静地等着，被扫到就马上连过来。
#[allow(clippy::too_many_arguments)]
async fn open_and_accept<W: AsyncWrite + Unpin>(
    socket: std::net::UdpSocket,
    plan: OpenPlan,
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    token: &str,
    tx: &mut W,
    transport: Arc<quinn::TransportConfig>,
    report: &mut PunchReport,
) -> Result<Tunnel> {
    let OpenPlan { tiers, scan, notify_early } = plan;
    let timeout = OPEN_TIMEOUT + scan.as_ref().map_or(Duration::ZERO, |scan| scan.time);
    let config = quic_server_config(cert, key, vec![ALPN.to_vec()], transport)?;
    let sprayer = socket.try_clone()?;
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(config),
        socket,
        netsim::runtime(),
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
    if let Some(scan) = &scan {
        diag::log!("punch: scanning peer ports ips={:?} for {} ms", scan.ips, scan.time.as_millis());
        report.scan_sent = Some(0);
    }
    let open_started = Instant::now();
    let (first_sent, mut first_round) = tokio::sync::oneshot::channel();
    let scan_sent = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let sent_count = scan_sent.clone();
    // 守卫随本函数的 future 一起丢弃：上层取消打洞时发包任务也停下
    let keep_open = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut first_sent = Some(first_sent);
        let mut notify = || {
            if let Some(tx) = first_sent.take() {
                let _ = tx.send(());
            }
        };
        if let Some(scan) = scan {
            if notify_early {
                notify();
            }
            // 局域网地址照常反复发，和扫描同时进行
            let steady = async {
                loop {
                    for tier in &tiers {
                        spray(&sprayer, &tier.targets).await;
                    }
                    tokio::time::sleep(TIER_INTERVAL).await;
                }
            };
            tokio::select! {
                _ = run_scan(&sprayer, &scan, &sent_count) => {}
                _ = steady => {}
            }
            diag::log!("punch: scan finished after {} ms, notifying peer", open_started.elapsed().as_millis());
            notify();
            return;
        }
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
        notify();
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
    let accepted = tokio::time::timeout(timeout, async {
        let mut candidates = tokio::task::JoinSet::new();
        let mut notified = false;
        loop {
            tokio::select! {
                Ok(()) = &mut first_round, if !notified => {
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
    if let Some(sent) = &mut report.scan_sent {
        *sent = scan_sent.load(std::sync::atomic::Ordering::Relaxed);
    }

    match accepted {
        Ok(Ok(conn)) => Ok(Tunnel { conn, endpoint }),
        Ok(Err(err)) => Err(err),
        Err(_) => bail!(
            "打洞失败：已向对方开门，但 {:.1} 秒内没有连接成功",
            timeout.as_secs_f32()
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
/// 套接字很多时（对方要扫描端口）分批发：先让每个都发一次，之后每个大约每秒一次，够保住映射就行。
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
    let many = sockets.len() > DIAL_SOCKETS;
    let mut next = 0usize;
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
                let batch = match many {
                    false => sockets.len(),
                    true if next < sockets.len() => 32,
                    true => sockets.len().div_ceil(10),
                };
                for _ in 0..batch {
                    for server in servers {
                        let _ = sockets[next % sockets.len()].send_to(&[0u8], server).await;
                    }
                    next += 1;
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

/// 拨号方试多久、每隔多久重新发起一次连接。
struct DialTiming {
    limit: Duration,
    redial: Duration,
}

/// 拨号方：向开门方的地址发起 QUIC 连接，只接受指纹匹配的证书。
/// 有多个候选地址（局域网地址、公网地址）时同时尝试，用最先连上的那个。
async fn dial(
    socket: std::net::UdpSocket,
    servers: Vec<SocketAddr>,
    cert_fp: &str,
    token: &str,
    transport: Arc<quinn::TransportConfig>,
    timing: DialTiming,
) -> Result<Tunnel> {
    let config = quic_client_config(Some(cert_fp), ALPN, transport)?;
    let mut endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        netsim::runtime(),
    )?;
    endpoint.set_default_client_config(config);

    // 每隔一小段时间向每个地址重新发起一次连接，直到有一条握手成功或总时限到。
    // 开门方是分批、分阶段开门的，拨号方的包要够密，才能在门刚打开时就进去。
    let mut attempts = tokio::task::JoinSet::new();
    let last_err = std::sync::Mutex::new(String::new());
    let first_ok = async {
        let (mut dials, mut failures) = (0u32, 0u32);
        let mut redial = tokio::time::interval(timing.redial);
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
    let conn = match tokio::time::timeout(timing.limit, first_ok).await {
        Ok(conn) => conn,
        Err(_) => bail!(
            "打洞失败：对方 {servers:?} 已开门，但 {} 秒内本机的包没能打通（最后一次连接的结果：{}）",
            timing.limit.as_secs(),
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

/// 各 STUN 服务器看到的本机公网地址。
#[derive(Debug, PartialEq)]
struct Seen {
    ip: Ipv4Addr,
    /// 有多条出口线路时看到的其他公网 IP
    other_ips: Vec<Ipv4Addr>,
    ports: Vec<u16>,
}

impl Seen {
    /// 看到次数最多的 IP 当主要出口，其余的按出现的先后排。
    fn from_answers(seen: &[SocketAddrV4]) -> Option<Self> {
        let mut ips: Vec<Ipv4Addr> = Vec::new();
        for addr in seen {
            if !ips.contains(addr.ip()) {
                ips.push(*addr.ip());
            }
        }
        ips.sort_by_key(|ip| std::cmp::Reverse(seen.iter().filter(|a| a.ip() == ip).count()));
        let mut ips = ips.into_iter();
        Some(Self { ip: ips.next()?, other_ips: ips.collect(), ports: seen.iter().map(|a| a.port()).collect() })
    }
}

/// 向多个 STUN 服务器询问本套接字的公网地址。
async fn stun_probe(socket: &UdpSocket) -> Result<Seen> {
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
    let answered = pending.iter().zip(answers).filter_map(|((server, _, _), answer)| Some((*server, answer?)));
    let seen = without_proxied(answered.collect());
    if seen.len() < 2 {
        bail!("探测不到本机的公网地址：UDP 可能被屏蔽（{} 个 STUN 服务器只有 {} 个有回应）", pending.len(), seen.len());
    }
    Seen::from_answers(&seen).context("探测不到本机的公网地址")
}

/// 去掉经代理转发的回应。代理软件开着虚拟网卡时会把一些域名解析成 198.18.0.0/15 里的假地址，
/// 再用自己的套接字转发：看到的公网端口是代理的，和本套接字的不同，端口固定的网络会被误判成不固定。
/// 真实服务器的回应不够用时仍全部留下。
fn without_proxied(answers: Vec<(SocketAddr, SocketAddrV4)>) -> Vec<SocketAddrV4> {
    let proxied = |server: &SocketAddr| {
        matches!(server.ip(), std::net::IpAddr::V4(ip) if ip.octets()[0] == 198 && ip.octets()[1] & 0xfe == 18)
    };
    let enough = answers.iter().filter(|(server, _)| !proxied(server)).count() >= 2;
    answers.into_iter().filter(|(server, _)| !enough || !proxied(server)).map(|(_, seen)| seen).collect()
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
            other_ips: Vec::new(),
            all_paths: true,
            lan_port: 0,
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
                skip_v6: false,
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
    fn every_reported_exit_ip_is_tried() {
        let other = Ipv4Addr::new(198, 51, 100, 9);
        let known = Ipv4Addr::new(192, 0, 2, 1);
        let hints = PeerHints { ips: vec![other, known], ..Default::default() };
        let mut fixed = peer(true, vec![50_000, 50_000]);
        fixed.other_ips = vec![other];
        let targets: Vec<String> = public_tiers(&fixed, &hints).unwrap()[0].targets.iter().map(|a| a.to_string()).collect();
        assert_eq!(targets, ["203.0.113.7:50000", "198.51.100.9:50000", "192.0.2.1:50000"]);

        let mut moving = peer(false, vec![40_000, 40_010]);
        moving.other_ips = vec![other];
        let tiers = public_tiers(&moving, &PeerHints::default()).unwrap();
        for tier in tiers.iter().filter(|t| !t.targets.is_empty()) {
            let on = |ip: Ipv4Addr| tier.targets.iter().filter(|a| a.ip() == ip).count();
            assert_eq!(on(other), on(moving.ip), "{}", tier.label);
        }
    }

    #[test]
    fn stun_answers_from_several_exits_are_kept() {
        let seen: Vec<SocketAddrV4> =
            ["198.51.100.9:4000", "203.0.113.7:4000", "203.0.113.7:4000"].iter().map(|a| a.parse().unwrap()).collect();
        let seen = Seen::from_answers(&seen).unwrap();
        assert_eq!((seen.ip, seen.other_ips), (Ipv4Addr::new(203, 0, 113, 7), vec![Ipv4Addr::new(198, 51, 100, 9)]));
        assert_eq!(classify(&seen.ports), NatKind::Fixed);
        assert_eq!(Seen::from_answers(&[]), None);
    }

    #[test]
    fn stun_answers_through_a_proxy_do_not_make_the_nat_look_symmetric() {
        let answer = |server: &str, port| -> (SocketAddr, SocketAddrV4) {
            (server.parse().unwrap(), SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), port))
        };
        let ports = |answers| without_proxied(answers).iter().map(|a| a.port()).collect::<Vec<_>>();
        let (a, b) = (answer("192.0.2.1:3478", 34764), answer("192.0.2.2:3478", 34764));
        assert_eq!(ports(vec![a, answer("198.18.0.9:3478", 34767), b]), [34764, 34764]);
        assert_eq!(ports(vec![a, answer("198.19.0.9:3478", 34767), b]), [34764, 34764]);
        // 198.17、198.20 是普通地址；真实的不到两个时，有多少用多少
        assert_eq!(ports(vec![a, answer("198.17.0.9:3478", 1), answer("198.20.0.9:3478", 2)]), [34764, 1, 2]);
        assert_eq!(ports(vec![a, answer("198.18.0.9:3478", 34767)]), [34764, 34767]);
    }

    /// 旧版发来的消息没有新字段；发给旧版的消息里，它认识的字段都还在。
    #[test]
    fn hello_stays_compatible_with_older_versions() {
        let old = r#"{"fixed":true,"ip":"203.0.113.7","ports":[1,1],"local":[],"cert_fp":"x","token":"y"}"#;
        let old: Hello = serde_json::from_str(old).unwrap();
        assert!(!old.all_paths && old.other_ips.is_empty() && old.v6.is_none());
        let new = serde_json::to_value(peer(true, vec![1, 1])).unwrap();
        for key in ["fixed", "ip", "ports", "local", "cert_fp", "token", "v6"] {
            assert!(new.get(key).is_some(), "{key}");
        }
    }

    #[test]
    fn scan_visits_every_port_once() {
        let ips = [Ipv4Addr::new(203, 0, 113, 7), Ipv4Addr::new(198, 51, 100, 9)];
        for (ips, seed) in [(&ips[..1], 0), (&ips[..], 12_345), (&ips[..], u64::MAX >> 16)] {
            let mut seen = std::collections::HashSet::new();
            let mut count = 0;
            for addr in scan_order(ips, seed) {
                assert!(addr.port() >= SCAN_FROM);
                seen.insert(addr);
                count += 1;
            }
            assert_eq!((count, seen.len()), (64_512 * ips.len(), 64_512 * ips.len()));
        }
        assert_eq!(scan_order(&[], 7).count(), 0);
    }

    #[test]
    fn scan_starts_slow_and_stays_bounded() {
        assert_eq!(scan_due(Duration::from_secs(1)), 250);
        assert_eq!(scan_due(SCAN_SLOW), 750);
        assert_eq!(scan_due(SCAN_TIME), 7_750);
        // 旧版拨号方从准备好起只等 OPENED_TIMEOUT，要在那之前扫完
        assert!(SCAN_TIME_OLD_PEER + Duration::from_secs(1) < OPENED_TIMEOUT);
    }

    /// 要扫描时，扫描完才通知拨号方；提前通知的情况除外。
    #[tokio::test]
    async fn dialer_is_told_only_after_the_scan() {
        for (notify_early, told) in [(false, false), (true, true)] {
            let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            socket.set_nonblocking(true).unwrap();
            let scan = Scan { ips: vec![Ipv4Addr::LOCALHOST], time: Duration::from_millis(700) };
            let plan = OpenPlan { tiers: Vec::new(), scan: Some(scan), notify_early };
            let (cert, key) = test_cert();
            let (mut writer, mut reader) = tokio::io::duplex(1024);
            let mut report = PunchReport::default();
            let opening = open_and_accept(socket, plan, cert, key, "token", &mut writer, transport(), &mut report);
            let listening = async {
                let early = tokio::time::timeout(Duration::from_millis(400), read_frame::<_, Signal>(&mut reader)).await;
                assert_eq!(early.is_ok(), told, "notify_early={notify_early}");
                if !told {
                    let late = tokio::time::timeout(Duration::from_secs(2), read_frame::<_, Signal>(&mut reader)).await;
                    assert_eq!(late.unwrap().unwrap(), Signal::Opened);
                }
            };
            tokio::select! {
                _ = opening => panic!("没人连进来，不该这么快结束"),
                _ = listening => {}
            }
        }
    }

    #[test]
    fn early_signals_are_routed_by_role() {
        assert!(!opener_has_ready(None).unwrap());
        assert!(opener_has_ready(Some(Signal::Ready)).unwrap());
        assert!(opener_has_ready(Some(Signal::Opened)).is_err());
        assert!(!dialer_has_opened(None, false).unwrap());
        assert!(dialer_has_opened(Some(Signal::Opened), false).unwrap());
        assert!(dialer_has_opened(Some(Signal::Ready), false).is_err());
        // 开门方要扫描时，Ready 只是叫拨号方转到 IPv4
        assert!(!dialer_has_opened(Some(Signal::Ready), true).unwrap());
    }

    /// 本机能开 IPv6 回环套接字时返回一对：等连接的一方用的套接字、"对方"的地址。
    fn v6_pair() -> Option<(std::net::UdpSocket, SocketAddrV6)> {
        let mine = std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).ok()?;
        let other = std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).ok()?;
        let SocketAddr::V6(addr) = other.local_addr().ok()? else { return None };
        mine.set_nonblocking(true).ok()?;
        Some((mine, addr))
    }

    async fn run_accept_with_signal(signal: Signal) -> Option<(Result<Tunnel>, Option<Signal>, Duration)> {
        let (socket, peer_addr) = v6_pair()?;
        let (cert, key) = test_cert();
        let (mut writer, mut reader) = tokio::io::duplex(1024);
        let started = Instant::now();
        let mut early = None;
        let mut reader = crate::net::FrameReader::new(&mut reader);
        let paths = vec![DirectPath { socket, targets: vec![peer_addr.into()], after: Duration::ZERO }];
        let accepting = accept_direct(paths, cert, key, "token", transport(), &mut reader, &mut early);
        let sending = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            write_frame(&mut writer, &signal).await.unwrap();
        };
        let (result, ()) = tokio::join!(accepting, sending);
        Some((result, early, started.elapsed()))
    }

    #[tokio::test]
    async fn accept_direct_keeps_opened_for_ipv4_phase() {
        // 发起方做开门方：它等 Ready 超时后发的 Opened 会落在本机还在等 IPv6 的时候
        let Some((result, early, took)) = run_accept_with_signal(Signal::Opened).await else {
            eprintln!("没有 IPv6 回环，跳过");
            return;
        };
        assert!(result.is_err());
        assert_eq!(early, Some(Signal::Opened), "Opened 不能被丢掉");
        assert!(took < Duration::from_secs(2), "读到信令应立刻退出，用了 {took:?}");
        // 之后的 IPv4 拨号流程不再等 Opened
        assert!(dialer_has_opened(early, false).unwrap());
    }

    #[tokio::test]
    async fn accept_direct_returns_on_ready_without_candidates() {
        let Some((result, early, took)) = run_accept_with_signal(Signal::Ready).await else {
            eprintln!("没有 IPv6 回环，跳过");
            return;
        };
        assert!(result.is_err());
        assert_eq!(early, Some(Signal::Ready));
        assert!(took < Duration::from_secs(2), "用了 {took:?}");
        assert!(opener_has_ready(early).unwrap());
    }

    #[tokio::test]
    async fn accept_direct_gives_up_when_pending_candidate_fails_after_ready() {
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
        let paths = vec![DirectPath { socket, targets: vec![dialer_addr.into()], after: Duration::ZERO }];
        let accepting = accept_direct(paths, cert, key, "right", transport(), &mut reader, &mut early);
        let peer_side = async {
            let mut endpoint = quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                None,
                dialer_socket,
                netsim::runtime(),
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

    /// 发起方一连上就关掉信令流，口令后到：这条连接仍然要用。没有连接时信令流断开就立刻失败。
    #[tokio::test]
    async fn closed_signaling_does_not_drop_a_connection_being_checked() {
        for connects in [true, false] {
            let bind = || {
                let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                socket.set_nonblocking(true).unwrap();
                let addr = socket.local_addr().unwrap();
                (socket, addr)
            };
            let ((host, host_addr), (client, client_addr)) = (bind(), bind());
            let (cert, key) = test_cert();
            let fp = blake3::hash(&cert).to_hex().to_string();
            let (writer, mut reader) = tokio::io::duplex(64);
            let mut reader = crate::net::FrameReader::new(&mut reader);
            let mut early = None;
            let started = Instant::now();
            let paths = vec![DirectPath { socket: host, targets: vec![client_addr], after: Duration::ZERO }];
            let accepting = accept_direct(paths, cert, key, "token", transport(), &mut reader, &mut early);
            let peer_side = async {
                let mut endpoint =
                    quinn::Endpoint::new(quinn::EndpointConfig::default(), None, client, netsim::runtime()).unwrap();
                endpoint.set_default_client_config(quic_client_config(Some(&fp), ALPN, transport()).unwrap());
                if !connects {
                    drop(writer);
                    return None;
                }
                let conn = endpoint.connect(host_addr, "ggyc").unwrap().await.unwrap();
                drop(writer);
                tokio::time::sleep(Duration::from_millis(200)).await;
                let mut stream = conn.open_uni().await.unwrap();
                stream.write_all(b"token").await.unwrap();
                stream.finish().unwrap();
                Some((endpoint, conn))
            };
            let (accepted, dialed) = tokio::join!(accepting, peer_side);
            assert_eq!(accepted.is_ok(), connects);
            assert_eq!(dialed.is_some_and(|(_, conn)| conn.close_reason().is_none()), connects);
            assert!(started.elapsed() < Duration::from_secs(2));
        }
    }

    /// 回环上的一条直连路。
    fn loopback(ip: std::net::IpAddr) -> (std::net::UdpSocket, SocketAddr) {
        let socket = std::net::UdpSocket::bind((ip, 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let addr = socket.local_addr().unwrap();
        (socket, addr)
    }

    /// 局域网应答慢一点也仍然用局域网：IPv6 要晚 V6_LAN_DELAY 才开始拨。
    #[tokio::test]
    async fn a_slightly_slow_lan_still_beats_ipv6() {
        if v6_pair().is_none() {
            eprintln!("没有 IPv6 回环，跳过");
            return;
        }
        let ((v4_host, v4_host_addr), (v4_client, v4_client_addr)) =
            (loopback(Ipv4Addr::LOCALHOST.into()), loopback(Ipv4Addr::LOCALHOST.into()));
        let ((v6_host, v6_host_addr), (v6_client, v6_client_addr)) =
            (loopback(Ipv6Addr::LOCALHOST.into()), loopback(Ipv6Addr::LOCALHOST.into()));
        let path = |socket, target, after| DirectPath { socket, targets: vec![target], after };
        let (cert, key) = test_cert();
        let fp = blake3::hash(&cert).to_hex().to_string();
        let (_w4, mut r4) = tokio::io::duplex(64);
        let (_w6, mut r6) = tokio::io::duplex(64);
        let mut r4 = crate::net::FrameReader::new(&mut r4);
        let mut r6 = crate::net::FrameReader::new(&mut r6);
        let (mut e4, mut e6) = (None, None);
        let (cert4, key4) = (cert.clone(), key.clone_key());
        let lan_host = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let paths = vec![path(v4_host, v4_client_addr, Duration::ZERO)];
            accept_direct(paths, cert4, key4, "token", transport(), &mut r4, &mut e4).await
        };
        let v6_host = accept_direct(
            vec![path(v6_host, v6_client_addr, Duration::ZERO)], cert, key, "token", transport(), &mut r6, &mut e6,
        );
        let client = vec![path(v4_client, v4_host_addr, Duration::ZERO), path(v6_client, v6_host_addr, V6_LAN_DELAY)];
        let dialed = tokio::select! {
            dialed = dial_direct(client, &fp, "token", transport(), V6_LAN_DIAL_TIMEOUT) => dialed.unwrap(),
            _ = async { tokio::join!(lan_host, v6_host) } => panic!("接收方先结束了"),
        };
        assert_eq!(dialed.peer_addr(), v4_host_addr);
    }

    /// 设了延后的路，时间没到不发起连接。
    #[tokio::test]
    async fn a_delayed_path_is_not_dialed_early() {
        let ((host, host_addr), (client, client_addr)) =
            (loopback(Ipv4Addr::LOCALHOST.into()), loopback(Ipv4Addr::LOCALHOST.into()));
        let (cert, key) = test_cert();
        let fp = blake3::hash(&cert).to_hex().to_string();
        let (_writer, mut reader) = tokio::io::duplex(64);
        let mut reader = crate::net::FrameReader::new(&mut reader);
        let mut early = None;
        let after = Duration::from_millis(400);
        let started = Instant::now();
        let (accepted, dialed) = tokio::join!(
            accept_direct(
                vec![DirectPath { socket: host, targets: vec![client_addr], after: Duration::ZERO }],
                cert, key, "token", transport(), &mut reader, &mut early,
            ),
            dial_direct(
                vec![DirectPath { socket: client, targets: vec![host_addr], after }],
                &fp, "token", transport(), V6_LAN_DIAL_TIMEOUT,
            ),
        );
        accepted.unwrap();
        dialed.unwrap();
        assert!(started.elapsed() >= after, "{:?}", started.elapsed());
    }

    /// 局域网和 IPv6 都能通时用局域网；局域网不通时用 IPv6。
    #[tokio::test]
    async fn lan_goes_first_and_ipv6_covers_for_it() {
        for lan_works in [true, false] {
            let Some((v6_host, v6_client_addr)) = v6_pair() else {
                eprintln!("没有 IPv6 回环，跳过");
                return;
            };
            let v4 = || {
                let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                socket.set_nonblocking(true).unwrap();
                let addr = socket.local_addr().unwrap();
                (socket, addr)
            };
            let ((v4_host, v4_host_addr), (v4_client, v4_client_addr), (_silent, silent_addr)) = (v4(), v4(), v4());
            let v6_host_addr = v6_host.local_addr().unwrap();
            let v6_client = std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).unwrap();
            let path = |socket, target, after| DirectPath { socket, targets: vec![target], after };
            let (cert, key) = test_cert();
            let fp = blake3::hash(&cert).to_hex().to_string();
            let (_writer, mut reader) = tokio::io::duplex(64);
            let mut reader = crate::net::FrameReader::new(&mut reader);
            let mut early = None;
            let host = vec![
                path(v4_host, v4_client_addr, Duration::ZERO),
                path(v6_host, v6_client_addr.into(), Duration::ZERO),
            ];
            let client = vec![
                path(v4_client, if lan_works { v4_host_addr } else { silent_addr }, Duration::ZERO),
                path(v6_client, v6_host_addr, V6_LAN_DELAY),
            ];
            let (accepted, dialed) = tokio::join!(
                accept_direct(host, cert, key, "token", transport(), &mut reader, &mut early),
                dial_direct(client, &fp, "token", transport(), V6_LAN_DIAL_TIMEOUT),
            );
            let (accepted, dialed) = (accepted.unwrap(), dialed.unwrap());
            assert_eq!(dialed.peer_addr(), if lan_works { v4_host_addr } else { v6_host_addr });
            assert_eq!(accepted.peer_addr().is_ipv4(), lan_works);
            // 交出来的端点就是这条连接所在的那个
            assert_eq!(dialed.endpoint.open_connections(), 1);
            assert_eq!(accepted.endpoint.local_addr().unwrap(), dialed.peer_addr());
        }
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
        let plan = OpenPlan { tiers, scan: None, notify_early: false };
        let opening = open_and_accept(socket, plan, cert, key, "token", &mut writer, transport(), &mut report);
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
