//! 串流 QUIC 传输配置（BBR + 大容量 datagram 缓冲）与局域网直连封装。

use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};

pub const STREAM_ALPN: &[u8] = b"ggyc-stream/1";

/// 低延迟串流专用 QUIC 传输参数：
/// - 4 MB datagram 收发缓冲，避免高码率 IDR 突发被丢弃
/// - BBR 拥塞控制 + 256 KB 初始窗口，减少局域网/公网突发拥塞排队
/// - 500 ms 保活与 5 s 空闲超时
pub fn stream_transport_config() -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport.datagram_receive_buffer_size(Some(4 * 1024 * 1024));
    transport.datagram_send_buffer_size(4 * 1024 * 1024);
    transport.keep_alive_interval(Some(Duration::from_millis(500)));
    transport.max_idle_timeout(Some(Duration::from_secs(5).try_into().unwrap()));

    let mut bbr = quinn::congestion::BbrConfig::default();
    bbr.initial_window(256 * 1024);
    transport.congestion_controller_factory(Arc::new(bbr));

    Arc::new(transport)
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
        tls.alpn_protocols = vec![STREAM_ALPN.to_vec()];

        let mut server_cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
        server_cfg.transport_config(stream_transport_config());

        let endpoint = quinn::Endpoint::server(server_cfg, addr)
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
}

/// 局域网直连主机（M1 阶段局域网明址直连，使用自签名 TLS 1.3 加密；M3 接入 peerlink 指纹校验）。
pub async fn connect_lan(addr: SocketAddr) -> Result<(quinn::Endpoint, quinn::Connection)> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyLanCert))
        .with_no_client_auth();
    tls.alpn_protocols = vec![STREAM_ALPN.to_vec()];

    let mut client_cfg = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    client_cfg.transport_config(stream_transport_config());

    let bind_ip = if addr.is_ipv6() {
        SocketAddr::from(([0u16; 8], 0))
    } else {
        SocketAddr::from(([0u8; 4], 0))
    };
    let mut endpoint = quinn::Endpoint::client(bind_ip)?;
    endpoint.set_default_client_config(client_cfg);
    let conn = endpoint
        .connect(addr, "ggyc-lan")?
        .await
        .with_context(|| format!("连接主机 {addr} 失败"))?;
    Ok((endpoint, conn))
}

#[derive(Debug)]
struct AcceptAnyLanCert;

impl ServerCertVerifier for AcceptAnyLanCert {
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
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        CryptoProvider::get_default()
            .map(|p| p.signature_verification_algorithms.supported_schemes())
            .unwrap_or_else(|| {
                rustls::crypto::ring::default_provider()
                    .signature_verification_algorithms
                    .supported_schemes()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{ControlMessage, PROTOCOL_VERSION, read_control, write_control};
    use crate::profile::Capabilities;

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
