//! 局域网直连的双向身份证明。
//!
//! 局域网直连走的是自签名证书的 QUIC，证书本身不说明对方是谁。连上以后两端各自用自己的身份密钥
//! 对这条连接的 TLS 导出密钥签名，互相核对：
//!
//! 1. 主控端开一条流，出示主控身份和签名；
//! 2. 被控端验签、认人后，先出示被控身份和签名（主控端据此确认连的确实是那台机器），
//!    再决定放不放行（未配对时可能要等本机用户点“允许”），最后把答复发给主控端。
//!
//! 导出密钥每条连接都不同，局域网里有人在中间转发时两段连接的导出密钥对不上，任何一边的签名都过不了，
//! 所以既冒充不了已配对的主控端，也冒充不了已配对的被控端。两个方向用不同的导出上下文，
//! 一边的签名不能拿去当另一边的签名用。
//!
//! 协议版本 v2（标签 `ggyc lan auth v2`）：与 v1 不兼容，两端要同版本。旧版主控端读到被控端的身份帧会
//! 当成格式不对的答复而失败，旧版被控端不发身份帧，新版主控端会报“对方版本太旧”，都不会放行。

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::{
    Device, Store,
    net::{read_frame, write_frame},
    store::to_hex,
};

const LABEL: &[u8] = b"ggyc lan auth v2";

/// 主控端签名用的导出上下文。
const CTX_CONTROLLER: &[u8] = b"controller";
/// 被控端签名用的导出上下文。
const CTX_HOST: &[u8] = b"host";

/// 等对方出示身份的时限。
const PROOF_TIMEOUT: Duration = Duration::from_secs(10);

/// 主控端等被控端答复的时限（未配对时被控端可能要弹窗等本机用户点“允许”）。
const VERDICT_TIMEOUT: Duration = Duration::from_secs(90);

/// 自报设备名的最大长度（字符）。
const MAX_NAME_CHARS: usize = 64;

#[derive(Serialize, Deserialize)]
struct Proof {
    /// 出示方的身份（公钥）
    id: String,
    name: String,
    /// 对 TLS 导出密钥的签名（十六进制）
    sig: String,
}

#[derive(Serialize, Deserialize)]
struct Verdict {
    ok: bool,
    #[serde(default)]
    reason: String,
}

/// 连进来的是谁（被控端视角）。
#[derive(Debug, Clone)]
pub enum LanPeer {
    /// 已配对的设备
    Paired(Device),
    /// 没配对过；`name` 是对方自报的设备名
    Unpaired { id: EndpointId, name: String },
}

impl LanPeer {
    pub fn name(&self) -> &str {
        match self {
            LanPeer::Paired(d) => &d.name,
            LanPeer::Unpaired { name, .. } => name,
        }
    }
}

/// 连上的被控端是谁（主控端视角）：签名已核对，`id` 确实是对方持有的身份。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanHost {
    pub id: EndpointId,
    /// 对方自报的设备名（只用于显示）
    pub name: String,
}

impl LanHost {
    /// 对方是不是已配对的设备（按被控身份找）。
    pub fn paired(&self, store: &Store) -> Result<Option<Device>> {
        Ok(store.devices()?.into_iter().find(|d| d.id == self.id))
    }
}

fn keying_material(conn: &quinn::Connection, ctx: &[u8]) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, LABEL, ctx)
        .map_err(|_| anyhow!("取不到连接的导出密钥"))?;
    Ok(out)
}

fn make_proof(ekm: &[u8; 32], key: &SecretKey, name: &str) -> Proof {
    let sig = key.sign(ekm);
    Proof { id: key.public().to_string(), name: crate::store::clean_label(name, MAX_NAME_CHARS), sig: to_hex(&sig.to_bytes()) }
}

/// 核对对方对 `ekm` 的签名，返回对方身份和（截短后的）自报名字。
fn check_proof(ekm: &[u8; 32], proof: &Proof) -> Result<(EndpointId, String)> {
    let id: EndpointId = proof.id.parse().ok().context("对方出示的身份无效")?;
    let sig = crate::store::from_hex(&proof.sig)
        .and_then(|b| <[u8; 64]>::try_from(b).ok())
        .context("对方的签名格式不对")?;
    id.verify(ekm, &Signature::from_bytes(&sig))
        .map_err(|_| anyhow!("对方的签名不对，可能有人在冒充"))?;
    Ok((id, crate::store::clean_label(&proof.name, MAX_NAME_CHARS)))
}

/// 主控端：出示身份、核对被控端身份并等被控端答复，不要求被控端是哪个身份。
/// 等同于 `prove_expect(conn, key, my_name, None)`，调用方应自己检查返回的 [`LanHost`]。
pub async fn prove(conn: &quinn::Connection, key: &SecretKey, my_name: &str) -> Result<LanHost> {
    prove_expect(conn, key, my_name, None).await
}

/// 主控端：出示身份，核对被控端身份，再等被控端答复。
///
/// `expect` 是事先知道的被控身份（已配对设备的 ID，或自动发现里带的 ID）：对方证明出来的身份
/// 不是它时直接断开报错。被控端身份核对不过、被拒绝时都返回错误（被拒绝时是对方给的原因）。
/// 只有返回 `Ok` 以后才能用这条连接串流、发键鼠输入。
pub async fn prove_expect(
    conn: &quinn::Connection,
    key: &SecretKey,
    my_name: &str,
    expect: Option<EndpointId>,
) -> Result<LanHost> {
    let (mut send, mut recv) = tokio::time::timeout(PROOF_TIMEOUT, conn.open_bi()).await.context("局域网身份验证：开流超时")?.context("局域网身份验证：开流失败")?;
    let proof = make_proof(&keying_material(conn, CTX_CONTROLLER)?, key, my_name);
    tokio::time::timeout(PROOF_TIMEOUT, write_frame(&mut send, &proof)).await.context("发送身份超时")??;
    send.finish()?;

    let host_proof: Proof = tokio::time::timeout(PROOF_TIMEOUT, read_frame(&mut recv))
        .await
        .ok()
        .context("对方没有出示身份（版本太旧？）")?
        .context("对方没有出示身份（版本太旧，或者拒绝了连接）")?;
    let host = match check_proof(&keying_material(conn, CTX_HOST)?, &host_proof) {
        Ok((id, name)) => LanHost { id, name },
        Err(err) => {
            conn.close(1u32.into(), b"host identify failed");
            return Err(err.context("核对对方身份失败"));
        }
    };
    if let Some(expect) = expect
        && expect != host.id
    {
        conn.close(1u32.into(), b"unexpected host");
        bail!("对方的身份和记录的不一致，可能有人在冒充（应为 {expect}，实际 {}）", host.id);
    }

    let verdict: Verdict = tokio::time::timeout(VERDICT_TIMEOUT, read_frame(&mut recv))
        .await
        .ok()
        .context("对方一直没有答复（可能在等对方电脑上的人点“允许”）")?
        .context("对方拒绝了连接")?;
    if !verdict.ok {
        let reason = crate::store::clean_label(&verdict.reason, 160);
        bail!("{}", if reason.is_empty() { "对方拒绝了连接" } else { &reason });
    }
    Ok(host)
}

/// 被控端核对出来的结果，答复主控端前连接还不能用来串流。
pub struct LanHandshake {
    pub peer: LanPeer,
    send: quinn::SendStream,
}

impl LanHandshake {
    /// 答复主控端：放行或拒绝（`reason` 会显示在对方界面上）。
    pub async fn finish(mut self, ok: bool, reason: &str) -> Result<()> {
        let verdict = Verdict { ok, reason: crate::store::clean_label(reason, 160) };
        tokio::time::timeout(Duration::from_secs(5), write_frame(&mut self.send, &verdict))
            .await.context("发送局域网确认结果超时")??;
        self.send.finish()?;
        Ok(())
    }
}

/// 被控端：读主控端出示的身份并验签，按 `store` 里的设备列表认人，再用 `store` 的身份
/// 向主控端出示本机身份（`my_name` 是给对方显示的本机名字）。
/// 签名不对、超时、格式不对都返回错误（调用方直接断开）。
pub async fn identify(conn: &quinn::Connection, store: &Store, my_name: &str) -> Result<LanHandshake> {
    let key = store.secret_key()?;
    let (mut send, mut recv) = tokio::time::timeout(PROOF_TIMEOUT, conn.accept_bi())
        .await
        .ok()
        .context("对方没有出示身份（版本太旧？）")??;
    let proof: Proof = tokio::time::timeout(PROOF_TIMEOUT, read_frame(&mut recv))
        .await
        .ok()
        .context("对方没有出示身份")??;
    let (id, name) = check_proof(&keying_material(conn, CTX_CONTROLLER)?, &proof)?;
    let peer = match store.find_by_id(id)? {
        Some(device) => LanPeer::Paired(device),
        None => LanPeer::Unpaired { id, name },
    };
    // 先出示本机身份：主控端核对过才会继续等答复，答复可能要等本机用户点“允许”
    let mine = make_proof(&keying_material(conn, CTX_HOST)?, &key, my_name);
    tokio::time::timeout(PROOF_TIMEOUT, write_frame(&mut send, &mine))
        .await
        .ok()
        .context("向对方出示本机身份超时")??;
    Ok(LanHandshake { peer, send })
}

#[cfg(test)]
mod tests {
    use std::{net::SocketAddr, path::PathBuf, sync::Arc};

    use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
    use rustls::{
        DigitallySignedStruct, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::CryptoProvider,
        pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
    };

    use super::*;

    const ALPN: &[u8] = b"ggyc-lan-auth-test";

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("peerlink-lanauth-{}-{name}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    #[test]
    fn proof_roundtrip_and_tamper() {
        let key = SecretKey::generate();
        let ekm = [7u8; 32];
        let proof = make_proof(&ekm, &key, "主控");
        let (id, name) = check_proof(&ekm, &proof).unwrap();
        assert_eq!(id, key.public());
        assert_eq!(name, "主控");

        // 换一条连接（导出密钥不同，相当于中间人两段连接）签名就对不上
        assert!(check_proof(&[8u8; 32], &proof).is_err());

        // 冒充别的身份：签名是自己的，身份写别人的
        let other = SecretKey::generate();
        let forged = Proof { id: other.public().to_string(), ..make_proof(&ekm, &key, "x") };
        assert!(check_proof(&ekm, &forged).is_err());

        // 签名格式不对
        let bad = Proof { sig: "00".into(), ..make_proof(&ekm, &key, "x") };
        assert!(check_proof(&ekm, &bad).is_err());
    }

    #[test]
    fn long_names_are_truncated() {
        let key = SecretKey::generate();
        let ekm = [1u8; 32];
        let (_, name) = check_proof(&ekm, &make_proof(&ekm, &key, &"名".repeat(500))).unwrap();
        assert_eq!(name.chars().count(), MAX_NAME_CHARS);
    }

    /// 测试用：不认证书，但握手签名照常核对（和 stream-proto 的局域网客户端一致）。
    #[derive(Debug)]
    struct AnyCert(Arc<CryptoProvider>);

    impl ServerCertVerifier for AnyCert {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            m: &[u8],
            c: &CertificateDer<'_>,
            d: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
        }
        fn verify_tls13_signature(
            &self,
            m: &[u8],
            c: &CertificateDer<'_>,
            d: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
        }
        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }

    fn server() -> quinn::Endpoint {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let cert = rcgen::generate_simple_self_signed(vec!["ggyc-lan".to_string()]).unwrap();
        let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        let mut tls = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.cert.der().clone()], key.into())
            .unwrap();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let cfg = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
        quinn::Endpoint::server(cfg, "127.0.0.1:0".parse().unwrap()).unwrap()
    }

    async fn connect(addr: SocketAddr) -> (quinn::Endpoint, quinn::Connection) {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut ep = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        ep.set_default_client_config(quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap())));
        let conn = ep.connect(addr, "ggyc-lan").unwrap().await.unwrap();
        (ep, conn)
    }

    /// 被控端核对主控端；主控端核对被控端身份并按 `expect` 检查；`allow` 是被控端的答复。
    async fn run(
        host_store: Store,
        controller_key: SecretKey,
        expect: Option<EndpointId>,
        allow: bool,
    ) -> (Option<LanPeer>, Result<LanHost>) {
        let server = server();
        let addr = server.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let peer = match identify(&conn, &host_store, "被控").await {
                Ok(hs) => {
                    let peer = hs.peer.clone();
                    let _ = hs.finish(allow, if allow { "" } else { "不让连" }).await;
                    Some(peer)
                }
                Err(_) => None,
            };
            // 等对方读完答复或主动断开
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            peer
        });
        let (ep, conn) = connect(addr).await;
        let res = prove_expect(&conn, &controller_key, "主控", expect).await;
        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
        (host.await.unwrap(), res)
    }

    #[tokio::test]
    async fn paired_both_ways() {
        let host_store = Store::at(scratch("paired")).unwrap();
        let host_id = host_store.secret_key().unwrap().public();
        let controller = SecretKey::generate();
        host_store.add_device("主控机", controller.public()).unwrap();

        let (peer, res) = run(host_store, controller, Some(host_id), true).await;
        assert!(matches!(peer, Some(LanPeer::Paired(d)) if d.name == "主控机"));
        let host = res.unwrap();
        assert_eq!(host.id, host_id);
        assert_eq!(host.name, "被控");
    }

    #[tokio::test]
    async fn unexpected_host_is_rejected_before_verdict() {
        let host_store = Store::at(scratch("unexpected")).unwrap();
        let controller = SecretKey::generate();
        // 主控端以为连的是另一台机器（比如伪造的发现响应把别人的 ID 指向了攻击者的地址）
        let expected = SecretKey::generate().public();
        let (peer, res) = run(host_store, controller, Some(expected), true).await;
        assert!(matches!(peer, Some(LanPeer::Unpaired { .. })));
        let err = format!("{:#}", res.unwrap_err());
        assert!(err.contains("冒充"), "{err}");
    }

    #[tokio::test]
    async fn refusal_reason_reaches_controller() {
        let host_store = Store::at(scratch("refused")).unwrap();
        let (peer, res) = run(host_store, SecretKey::generate(), None, false).await;
        assert!(matches!(peer, Some(LanPeer::Unpaired { .. })));
        let err = format!("{:#}", res.unwrap_err());
        assert!(err.contains("不让连"), "{err}");
    }

    /// 旧版（v1）被控端只回答复不出示身份：主控端不能放行。
    #[tokio::test]
    async fn host_without_proof_is_rejected() {
        let server = server();
        let addr = server.local_addr().unwrap();
        let host = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let _: Proof = read_frame(&mut recv).await.unwrap();
            write_frame(&mut send, &Verdict { ok: true, reason: String::new() }).await.unwrap();
            send.finish().unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
        });
        let (ep, conn) = connect(addr).await;
        assert!(prove(&conn, &SecretKey::generate(), "主控").await.is_err());
        conn.close(0u32.into(), b"done");
        ep.wait_idle().await;
        host.await.unwrap();
    }
}
