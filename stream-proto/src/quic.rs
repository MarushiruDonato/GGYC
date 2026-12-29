//! 串流 QUIC 传输配置（BBR + 大容量 datagram 缓冲）与局域网直连封装。

use std::{net::{IpAddr, SocketAddr}, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};

use crate::courtesy;

pub const DATAGRAM_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const INITIAL_WINDOW: u64 = 256 * 1024;

pub const STREAM_ALPN: &[u8] = b"ggyc-stream/1";
/// Automatic LAN attempts are paired-only, even if the host permits manual
/// access. A legacy host cannot negotiate this protocol or show a prompt.
const PAIRED_LAN_ALPN: &[u8] = b"ggyc-lan-paired/1";
/// 传文件，同样只接受已配对的设备。
const FILES_LAN_ALPN: &[u8] = b"ggyc-lan-files/1";

fn negotiated(conn: &quinn::Connection, alpn: &[u8]) -> bool {
    conn.handshake_data()
        .and_then(|data| data.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .is_some_and(|data| data.protocol.as_deref() == Some(alpn))
}

/// 只接受已配对设备、不能弹窗询问的连接。
pub fn paired_lan_only(conn: &quinn::Connection) -> bool {
    negotiated(conn, PAIRED_LAN_ALPN) || is_files(conn)
}

/// 局域网来的连接是不是要传文件。
pub fn is_files(conn: &quinn::Connection) -> bool {
    negotiated(conn, FILES_LAN_ALPN)
}

/// 发画面和文件的一方用的判丢等待时间，是往返时间的倍数。
const PATIENT: f32 = 2.5;
/// 看画面的一方用的。键鼠在这条连接上，真丢包时要等这么久才补发，所以短一些；
/// 上传文件也在这条连接上，再短就会把乱序当成丢包。
const PROMPT: f32 = 1.75;

/// 画面和文件可能共用同一条乱序线路，任一端也都可能是发送方。
fn base_transport(time_threshold: f32) -> quinn::TransportConfig {
    let mut transport = quinn::TransportConfig::default();
    // Quinn 按包号差、等待时间两者中先达到的判丢。RTT 约 10 ms 时，晚到 4～8 ms
    // 的包可能被一帧里的几十个包赶过。要同时留出余量，避免 BBR 和文件让路误判。
    // 真丢包仍由时间阈值兜底，视频分片的 NACK 和补发不依赖这个计时器。
    transport.packet_threshold(128).time_threshold(time_threshold);
    transport.congestion_controller_factory(Arc::new(courtesy::Factory::new(INITIAL_WINDOW)));
    transport
}

/// 对端是不是内网地址（私有、回环、链路本地，含映射成 IPv6 的）。
pub fn is_local_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_unique_local() || v6.is_loopback() || v6.is_unicast_link_local(),
    }
}

/// 低延迟串流专用 QUIC 传输参数：
/// - 4 MB datagram 收发缓冲，避免高码率 IDR 突发被丢弃
/// - BBR 拥塞控制 + 256 KB 初始窗口，减少局域网/公网突发拥塞排队
/// - 500 ms 保活与 5 s 空闲超时
///
/// 只给看画面的一方用，被控端用 [`host_transport_config`]。
pub fn stream_transport_config() -> Arc<quinn::TransportConfig> {
    let mut transport = base_transport(PROMPT);
    transport.datagram_receive_buffer_size(Some(DATAGRAM_BUFFER_BYTES));
    transport.datagram_send_buffer_size(DATAGRAM_BUFFER_BYTES);
    transport.keep_alive_interval(Some(Duration::from_millis(500)));
    transport.max_idle_timeout(Some(Duration::from_secs(5).try_into().unwrap()));
    Arc::new(transport)
}

/// 传文件用的参数：断线判定放宽，短暂抖动不打断传输。
pub fn file_transport_config() -> Arc<quinn::TransportConfig> {
    let mut transport = base_transport(PATIENT);
    transport.keep_alive_interval(Some(Duration::from_secs(2)));
    fit_files(&mut transport);
    Arc::new(transport)
}

/// 被控端接受连接用的参数。握手前还不知道对方要看画面还是传文件，所以两样都要能用；
/// 断线判定按两端里短的算，看画面的一方仍是 5 秒。
pub fn host_transport_config() -> Arc<quinn::TransportConfig> {
    let mut transport = base_transport(PATIENT);
    transport.datagram_receive_buffer_size(Some(DATAGRAM_BUFFER_BYTES));
    transport.datagram_send_buffer_size(DATAGRAM_BUFFER_BYTES);
    transport.keep_alive_interval(Some(Duration::from_millis(500)));
    fit_files(&mut transport);
    Arc::new(transport)
}

/// 窗口放大，高延迟的公网线路也能跑满。
fn fit_files(transport: &mut quinn::TransportConfig) {
    transport.max_idle_timeout(Some(Duration::from_secs(15).try_into().unwrap()));
    transport.stream_receive_window((8u32 << 20).into());
    transport.receive_window((32u32 << 20).into());
    transport.send_window(16 << 20);
}

pub struct LanServer {
    endpoint: quinn::Endpoint,
    local_addr: SocketAddr,
}

impl LanServer {
    pub fn bind(addr: SocketAddr) -> Result<Self> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cert = rcgen::generate_simple_self_signed(vec!["ggyc-lan".to_string()])?;
        let cert_der = cert.cert.der().clone();
        let key_der = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());

        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der.into())?;
        tls.alpn_protocols = vec![STREAM_ALPN.to_vec(), PAIRED_LAN_ALPN.to_vec(), FILES_LAN_ALPN.to_vec()];

        let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        server_cfg.transport_config(host_transport_config());

        let endpoint = udp_socket(addr)
            .and_then(|socket| quinn::Endpoint::new(
                quinn::EndpointConfig::default(), Some(server_cfg), socket, netsim::runtime(),
            ))
            .with_context(|| format!("无法在 {addr} 启动 QUIC 监听"))?;
        let local_addr = endpoint.local_addr()?;
        Ok(Self {
            endpoint,
            local_addr,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn accept(&self) -> Option<quinn::Incoming> {
        self.endpoint.accept().await
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"shutdown");
    }

    /// 关闭端点并等所有连接收尾（套接字随之释放），好让下一次立刻绑回同一端口。
    pub async fn close_and_wait(self) {
        self.close();
        self.endpoint.wait_idle().await;
    }
}

/// 系统默认的 UDP 接收缓冲只有几十 KB，装不下一个 4K 关键帧，同时收文件时更容易溢出。
/// QUIC 的队列只能保护已从内核取走的包，所以把系统缓冲也放大。系统不允许时保留原设置，
/// 不能因为调优失败阻止连接。
pub(crate) fn udp_socket(addr: SocketAddr) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    if addr.is_ipv6() {
        let _ = socket.set_only_v6(false);
    }
    socket.bind(&addr.into())?;
    let before = socket.recv_buffer_size().unwrap_or(0);
    for size in [DATAGRAM_BUFFER_BYTES, DATAGRAM_BUFFER_BYTES / 2, DATAGRAM_BUFFER_BYTES / 4] {
        if size <= before || socket.set_recv_buffer_size(size).is_ok() {
            break;
        }
    }
    diag::log!("quic: UDP receive buffer {} -> {} bytes", before, socket.recv_buffer_size().unwrap_or(0));
    Ok(socket.into())
}

/// 局域网直连主机：自签名 TLS 1.3 加密。证书本身不说明对方是谁，所以不校验证书链，
/// 但握手签名照常核对（对方必须持有所出示证书的私钥）。连上以后必须再用
/// `peerlink::lan_auth::prove_expect` 双向核对身份，核对过之前不能用这条连接发输入。
pub async fn connect_lan(addr: SocketAddr) -> Result<(quinn::Endpoint, quinn::Connection)> {
    connect_lan_with(addr, STREAM_ALPN, stream_transport_config()).await
}

pub(crate) async fn connect_paired_lan(addr: SocketAddr) -> Result<(quinn::Endpoint, quinn::Connection)> {
    connect_lan_with(addr, PAIRED_LAN_ALPN, stream_transport_config()).await
}

pub(crate) async fn connect_files_lan(addr: SocketAddr) -> Result<(quinn::Endpoint, quinn::Connection)> {
    connect_lan_with(addr, FILES_LAN_ALPN, file_transport_config()).await
}

fn lan_client_config(alpn: &[u8], transport: Arc<quinn::TransportConfig>) -> Result<quinn::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(LanCertVerifier { provider }))
        .with_no_client_auth();
    tls.alpn_protocols = vec![alpn.to_vec()];

    let mut client_cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    client_cfg.transport_config(transport);
    Ok(client_cfg)
}

/// 在已有的端点上再连一次 `addr`，和真实情况一样共用一个套接字。
#[cfg(test)]
pub(crate) async fn connect_files_on(endpoint: &quinn::Endpoint, addr: SocketAddr) -> Result<quinn::Connection> {
    let config = lan_client_config(FILES_LAN_ALPN, file_transport_config())?;
    Ok(endpoint.connect_with(config, addr, "ggyc-lan")?.await?)
}

async fn connect_lan_with(
    addr: SocketAddr, alpn: &[u8], transport: Arc<quinn::TransportConfig>,
) -> Result<(quinn::Endpoint, quinn::Connection)> {
    let client_cfg = lan_client_config(alpn, transport)?;
    let bind_ip = if addr.is_ipv6() {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0u8; 4], 0))
    };
    let mut endpoint = quinn::Endpoint::new(
        quinn::EndpointConfig::default(), None, udp_socket(bind_ip)?, netsim::runtime(),
    )?;
    endpoint.set_default_client_config(client_cfg);
    let conn = endpoint
        .connect(addr, "ggyc-lan")?
        .await
        .with_context(|| format!("连接主机 {addr} 失败"))?;
    Ok((endpoint, conn))
}

/// 局域网证书校验：被控端每次启动都换一张自签名证书，证书链没法校验，身份由连上后的
/// `lan_auth` 双向签名负责；但握手签名用 rustls 默认实现核对，不能直接放行。
#[derive(Debug)]
struct LanCertVerifier {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for LanCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{ControlMessage, PROTOCOL_VERSION, read_control, write_control};
    use crate::profile::Capabilities;

    /// 出示别人的证书、却没有它私钥的主机（握手签名对不上）必须连不上。
    #[tokio::test]
    async fn lan_client_rejects_bad_handshake_signature() {
        #[derive(Debug)]
        struct Fixed(Arc<rustls::sign::CertifiedKey>);
        impl rustls::server::ResolvesServerCert for Fixed {
            fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
                Some(self.0.clone())
            }
        }

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let victim = rcgen::generate_simple_self_signed(vec!["ggyc-lan".to_string()]).unwrap();
        let attacker = rcgen::generate_simple_self_signed(vec!["ggyc-lan".to_string()]).unwrap();
        let attacker_key = provider
            .key_provider
            .load_private_key(PrivatePkcs8KeyDer::from(attacker.signing_key.serialize_der()).into())
            .unwrap();
        let certified = rustls::sign::CertifiedKey::new(vec![victim.cert.der().clone()], attacker_key);
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Fixed(Arc::new(certified))));
        tls.alpn_protocols = vec![STREAM_ALPN.to_vec()];
        let cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
        let server = quinn::Endpoint::server(cfg, "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            if let Some(inc) = server.accept().await {
                let _ = inc.await;
            }
        });

        let res = tokio::time::timeout(Duration::from_secs(10), connect_lan(addr)).await.unwrap();
        assert!(res.is_err(), "握手签名不对的主机不能连上");
        srv.abort();
    }

    #[tokio::test]
    async fn lan_quic_control_and_datagram_roundtrip() {
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();

        let srv_task = tokio::spawn(async move {
            let incoming = server.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
            let msg = read_control(&mut rx).await.unwrap();
            write_control(&mut tx, &msg).await.unwrap();
            let dg = conn.read_datagram().await.unwrap();
            conn.send_datagram(dg).unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let (ep, conn) = connect_lan(addr).await.unwrap();
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        let hello = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: "client".into(),
            capabilities: Capabilities::default(),
            chain: vec![],
            allow_loop: false,
        };
        write_control(&mut tx, &hello).await.unwrap();
        assert_eq!(read_control(&mut rx).await.unwrap(), hello);

        conn.send_datagram(bytes::Bytes::from_static(b"ping-dgram"))
            .unwrap();
        let echoed = conn.read_datagram().await.unwrap();
        assert_eq!(echoed.as_ref(), b"ping-dgram");

        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
        srv_task.await.unwrap();
    }
}
