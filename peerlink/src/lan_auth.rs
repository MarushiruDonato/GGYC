//! 局域网直连的身份证明。
//!
//! 局域网直连走的是自签名证书的 QUIC，主控端不验证被控端证书，被控端也不知道连进来的是谁。
//! 连上以后主控端先开一条流，出示自己的主控身份，并用它的密钥对这条连接的 TLS 导出密钥签名。
//! 导出密钥每条连接都不同，局域网里有人在中间转发时两段连接的导出密钥对不上，签名就过不了，
//! 所以冒充不了已配对的设备。
//!
//! 被控端核对后得到 [`LanPeer`]：已配对设备直接放行；没配对的按临时连接对待（要不要弹窗确认、
//! 锁屏时拒绝由调用方决定），决定后用 [`LanHandshake::finish`] 告诉主控端。

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::{
    Device, Store,
    net::{read_frame, write_frame},
    store::to_hex,
};

const LABEL: &[u8] = b"ggyc lan auth v1";

/// 被控端等主控端出示身份的时限。
const PROOF_TIMEOUT: Duration = Duration::from_secs(10);

/// 主控端等被控端答复的时限（未配对时被控端可能要弹窗等本机用户点“允许”）。
const VERDICT_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Serialize, Deserialize)]
struct Proof {
    /// 主控身份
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

/// 连进来的是谁。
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

fn keying_material(conn: &quinn::Connection) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, LABEL, b"")
        .map_err(|_| anyhow!("取不到连接的导出密钥"))?;
    Ok(out)
}

/// 主控端：出示身份并等被控端答复。被拒绝时返回的错误里是对方给的原因。
pub async fn prove(conn: &quinn::Connection, key: &SecretKey, my_name: &str) -> Result<()> {
    let (mut send, mut recv) = conn.open_bi().await.context("局域网身份验证：开流失败")?;
    let sig = key.sign(&keying_material(conn)?);
    let proof = Proof { id: key.public().to_string(), name: my_name.to_string(), sig: to_hex(&sig.to_bytes()) };
    write_frame(&mut send, &proof).await?;
    send.finish()?;
    let verdict: Verdict = tokio::time::timeout(VERDICT_TIMEOUT, read_frame(&mut recv))
        .await
        .ok()
        .context("对方一直没有答复（可能在等对方电脑上的人点“允许”）")?
        .context("对方的版本太旧，或者拒绝了连接")?;
    if !verdict.ok {
        bail!("{}", if verdict.reason.is_empty() { "对方拒绝了连接" } else { &verdict.reason });
    }
    Ok(())
}

/// 被控端核对出来的结果，答复主控端前连接还不能用来串流。
pub struct LanHandshake {
    pub peer: LanPeer,
    send: quinn::SendStream,
}

impl LanHandshake {
    /// 答复主控端：放行或拒绝（`reason` 会显示在对方界面上）。
    pub async fn finish(mut self, ok: bool, reason: &str) -> Result<()> {
        write_frame(&mut self.send, &Verdict { ok, reason: reason.to_string() }).await?;
        self.send.finish()?;
        Ok(())
    }
}

/// 被控端：读主控端出示的身份并验签，按 `store` 里的设备列表认人。
/// 签名不对、超时、格式不对都返回错误（调用方直接断开）。
pub async fn identify(conn: &quinn::Connection, store: &Store) -> Result<LanHandshake> {
    let (send, mut recv) = tokio::time::timeout(PROOF_TIMEOUT, conn.accept_bi())
        .await
        .ok()
        .context("对方没有出示身份（版本太旧？）")??;
    let proof: Proof = tokio::time::timeout(PROOF_TIMEOUT, read_frame(&mut recv))
        .await
        .ok()
        .context("对方没有出示身份")??;
    let id: EndpointId = proof.id.parse().ok().context("对方出示的身份无效")?;
    let sig = crate::store::from_hex(&proof.sig)
        .and_then(|b| <[u8; 64]>::try_from(b).ok())
        .context("对方的签名格式不对")?;
    id.verify(&keying_material(conn)?, &Signature::from_bytes(&sig))
        .map_err(|_| anyhow!("对方的签名不对，可能有人在冒充"))?;
    let peer = match store.find_by_id(id)? {
        Some(device) => LanPeer::Paired(device),
        None => LanPeer::Unpaired { id, name: proof.name.chars().take(64).collect() },
    };
    Ok(LanHandshake { peer, send })
}
