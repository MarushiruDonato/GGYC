//! 自建直连通道：STUN 探测 NAT、协调打洞，然后在打通的 UDP 套接字上跑 QUIC。
//!
//! iroh 连接只用来传这里的几条协调消息（信令），文件数据全部走本模块建立的通道。
//!
//! 打洞方法（对照 UU 远程的抓包结果实现）：
//! - 双方各开一个新的 UDP 套接字，向几个 STUN 服务器询问自己的公网地址。
//!   各服务器看到的地址相同 → 映射固定；不同 → 对称型 NAT。
//! - 映射固定的一方做“开门方”：先向对方可能使用的地址发包，在自己的 NAT 上开出口子。
//!   对方是对称型时，目标是按其端口分配规律预测出的一段端口。
//! - 另一方做“拨号方”：等开门方发完才发起 QUIC 连接。**顺序不能反**——拨号方的包
//!   先到的话，开门方的路由器可能记下一条陌生来包记录，之后就对不上了。
//!
//! 认证：开门方是 QUIC 服务端，使用临时自签名证书，证书指纹经信令（已由设备密钥
//! 端到端认证）告诉对方，拨号方只接受这个指纹。拨号方再出示信令里约定的一次性口令。

use std::{
    fmt,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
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

const SPRAY_INTERVAL: Duration = Duration::from_millis(500);
const PUNCH_TIMEOUT: Duration = Duration::from_secs(15);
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
}

#[derive(Serialize, Deserialize)]
enum Signal {
    /// 开门方已经发完第一轮包，拨号方可以开始连接。
    Opened,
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
        self.endpoint.wait_idle().await;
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
            NatKind::Fixed => "映射固定",
            NatKind::SymmetricPredictable => "对称型（端口有规律）",
            NatKind::SymmetricRandom => "对称型（端口随机）",
        };
        let local: Vec<String> = self.local.iter().map(|a| a.to_string()).collect();
        write!(
            f,
            "公网 {}，端口 {:?}，NAT {nat}；局域网候选 {}",
            self.public_ip,
            self.ports,
            if local.is_empty() { "无".to_string() } else { local.join(", ") }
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
}

impl fmt::Display for PunchReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = |v: Option<u64>| v.map_or("未进行".to_string(), |v| format!("{v} ms"));
        match &self.error {
            Some(err) => writeln!(f, "打洞失败，失败在「{}」阶段：{err}", self.stage)?,
            None => writeln!(f, "打洞成功")?,
        }
        match &self.mine {
            Some(side) => writeln!(f, "  本机      {side}")?,
            None => writeln!(f, "  本机      未探测到公网地址")?,
        }
        match &self.peer {
            Some(side) => writeln!(f, "  对方      {side}")?,
            None => writeln!(f, "  对方      未收到对方的地址")?,
        }
        let role = match self.i_open {
            Some(true) => "本机开门，对方拨号",
            Some(false) => "对方开门，本机拨号",
            None => "未确定",
        };
        let path = match (self.try_lan, self.try_public) {
            (true, true) => "局域网地址和公网地址同时尝试",
            (true, false) => "只尝试局域网地址",
            (false, true) => "只尝试公网地址",
            (false, false) => "没有可尝试的地址",
        };
        writeln!(f, "  分工      {role}；{path}")?;
        write!(
            f,
            "  耗时      STUN 探测 {}，交换候选地址 {}，打洞连接 {}",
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
    establish_inner(tx, rx, initiator, local_ips, transport(), &mut report).await
}

/// 同 [`establish`]，但直连通道使用调用方给的 QUIC 传输参数（串流需要数据报和更短的保活间隔），
/// 并返回这次打洞的诊断信息。失败时诊断信息作为错误的上下文，可以 `downcast_ref::<PunchReport>()`。
pub async fn establish_with<W, R>(
    tx: &mut W,
    rx: &mut R,
    initiator: bool,
    local_ips: &[Ipv4Addr],
    transport: Arc<quinn::TransportConfig>,
) -> Result<(Tunnel, PunchReport)>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let mut report = PunchReport::default();
    match establish_inner(tx, rx, initiator, local_ips, transport, &mut report).await {
        Ok(tunnel) => Ok((tunnel, report)),
        Err(err) => {
            report.error = Some(format!("{err:#}"));
            Err(err.context(report))
        }
    }
}

async fn establish_inner<W, R>(
    tx: &mut W,
    rx: &mut R,
    initiator: bool,
    local_ips: &[Ipv4Addr],
    transport: Arc<quinn::TransportConfig>,
    report: &mut PunchReport,
) -> Result<Tunnel>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    report.stage = "STUN 探测";
    let started = Instant::now();
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    let (ip, ports) = stun_probe(&socket).await?;
    report.stun_ms = Some(started.elapsed().as_millis() as u64);
    let fixed = ports.iter().all(|p| *p == ports[0]);
    let local_port = socket.local_addr()?.port();

    let cert = rcgen::generate_simple_self_signed(vec!["ggyc".to_string()])?;
    let cert_der = cert.cert.der().clone();
    let key_der = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());

    let mine = Hello {
        fixed,
        ip,
        ports,
        local: local_ips.iter().map(|ip| SocketAddrV4::new(*ip, local_port)).collect(),
        cert_fp: blake3::hash(&cert_der).to_hex().to_string(),
        token: crate::store::to_hex(&iroh::SecretKey::generate().to_bytes()),
    };
    let side = |h: &Hello| PunchSide {
        public_ip: h.ip,
        ports: h.ports.clone(),
        nat: classify(&h.ports),
        local: h.local.clone(),
    };
    report.mine = Some(side(&mine));
    report.stage = "交换候选地址";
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

    report.i_open = Some(i_open);
    report.try_lan = try_lan;
    report.try_public = public_opener.is_some();
    report.stage = "打洞连接";
    let started = Instant::now();

    let mut addrs: Vec<SocketAddr> = Vec::new();
    if try_lan {
        addrs.extend(peer.local.iter().map(|a| SocketAddr::V4(*a)));
    }
    let socket = socket.into_std()?;
    let result = if i_open {
        if public_opener.is_some() {
            match spray_targets(&peer) {
                Ok(targets) => addrs.extend(targets),
                // 公网这条路走不通，还有局域网可以试。
                Err(_) if try_lan => report.try_public = false,
                Err(err) => return Err(err),
            }
        }
        open_and_accept(socket, addrs, cert_der, key_der, &token, tx, transport).await
    } else {
        let Signal::Opened = read_frame(rx).await?;
        if public_opener.is_some() {
            addrs.push(SocketAddr::V4(SocketAddrV4::new(peer.ip, peer.ports[0])));
        }
        dial(socket, addrs, &peer.cert_fp, &token, transport).await
    };
    report.connect_ms = Some(started.elapsed().as_millis() as u64);
    result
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
async fn open_and_accept<W: AsyncWrite + Unpin>(
    socket: std::net::UdpSocket,
    targets: Vec<SocketAddr>,
    cert: CertificateDer<'static>,
    key: PrivatePkcs8KeyDer<'static>,
    token: &str,
    tx: &mut W,
    transport: Arc<quinn::TransportConfig>,
) -> Result<Tunnel> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(transport);

    // 发包用套接字的副本，和 QUIC 共用同一个本地端口，NAT 看到的是同一个来源。
    let sprayer = socket.try_clone()?;
    let endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(config),
        socket,
        Arc::new(quinn::TokioRuntime),
    )?;

    spray(&sprayer, &targets).await;
    write_frame(tx, &Signal::Opened).await?;
    let keep_open = tokio::spawn(async move {
        loop {
            tokio::time::sleep(SPRAY_INTERVAL).await;
            spray(&sprayer, &targets).await;
        }
    });

    // 拨号方可能经多个地址同时发起连接，只留下最先成功的那条，其余的随即关闭。
    // 每条进来的连接各自校验，一条被关掉或卡住的不影响其他的。
    let accepted = tokio::time::timeout(PUNCH_TIMEOUT, async {
        let mut candidates = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                incoming = endpoint.accept() => {
                    let incoming = incoming.context("通道已关闭")?;
                    candidates.spawn(check_candidate(incoming, token.to_string()));
                }
                // 模式只写 `Some`：模式不匹配时 select! 会在本轮禁用这个分支，
                // 写成 `Some(Ok(Some(conn)))` 的话，一条被拒的连接就会让后面通过的那条没人理。
                Some(joined) = candidates.join_next() => {
                    if let Ok(Some(conn)) = joined {
                        return anyhow::Ok(conn);
                    }
                }
            }
        }
    })
    .await;
    keep_open.abort();

    match accepted {
        Ok(Ok(conn)) => Ok(Tunnel { conn, endpoint }),
        Ok(Err(err)) => Err(err),
        Err(_) => bail!("打洞失败：已向对方开门，但 15 秒内没有收到对方的连接"),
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
    for chunk in targets.chunks(16) {
        for target in chunk {
            // 套接字是非阻塞的，偶尔发不出去没关系，下一轮会再发。
            let _ = socket.send_to(&[0u8], target);
        }
        // 放慢节奏：短时间内向大量端口发包容易被路由器当成扫描丢弃。
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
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
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = PinnedCert { fingerprint: cert_fp.to_string(), provider: provider.clone() };
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(transport);

    let mut endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        Arc::new(quinn::TokioRuntime),
    )?;
    endpoint.set_default_client_config(config);

    let mut attempts = tokio::task::JoinSet::new();
    for server in &servers {
        attempts.spawn(endpoint.connect(*server, "ggyc")?);
    }
    let first_ok = async {
        let mut last_err = None;
        while let Some(joined) = attempts.join_next().await {
            match joined {
                Ok(Ok(conn)) => return Ok(conn),
                Ok(Err(err)) => last_err = Some(err.to_string()),
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        Err(last_err.unwrap_or_default())
    };
    let conn = match tokio::time::timeout(PUNCH_TIMEOUT, first_ok).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => bail!("打洞失败：连接对方 {servers:?} 出错：{err}"),
        Err(_) => bail!("打洞失败：对方 {servers:?} 已开门，但本机的包没能打通"),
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
    fingerprint: String,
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
        if blake3::hash(end_entity).to_hex().as_str() == self.fingerprint {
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
    for (i, server) in STUN_SERVERS.iter().enumerate() {
        let Ok(mut addrs) = tokio::net::lookup_host(server).await else { continue };
        let Some(addr) = addrs.find(|a| a.is_ipv4()) else { continue };
        // 事务 ID 里带上序号，用来把回包对应到服务器。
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
    // 发两轮，防止个别包丢失。
    for _ in 0..2 {
        for (i, (addr, _, request)) in pending.iter().enumerate() {
            if answers[i].is_none() {
                let _ = socket.send_to(request, addr).await;
            }
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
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
        }
        if answers.iter().all(Option::is_some) {
            break;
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
