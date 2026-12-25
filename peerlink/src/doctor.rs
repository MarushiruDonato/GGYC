//! 网络诊断：用和实际打洞相同的 STUN 探测，报告本机的 NAT 情况。

use std::{fmt, net::{Ipv4Addr, SocketAddrV6}, time::Duration};

use anyhow::Result;

use crate::{net, punch, store::Store};

#[derive(Debug, Clone)]
pub struct Report {
    pub id: String,
    /// 是否连上了信令服务器（连不上时对方找不到本机）。
    pub signaling_online: bool,
    pub lan_ips: Vec<Ipv4Addr>,
    pub nat: Nat,
    /// 本机的公网 IPv6 地址（没有可用的 IPv6 时为 None）。双方都有时可以不打洞直接连。
    pub ipv6: Option<SocketAddrV6>,
}

#[derive(Debug, Clone)]
pub enum Nat {
    /// 探测失败，通常是 UDP 被屏蔽。
    Unknown { error: String },
    Probed {
        public_ip: Ipv4Addr,
        /// 各 STUN 服务器看到的公网端口。
        ports: Vec<u16>,
        kind: punch::NatKind,
    },
}

/// 给用户看的诊断报告。
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "设备 ID        {}", self.id)?;
        let signaling = if self.signaling_online { "已连上" } else { "连不上（对方将找不到本机）" };
        writeln!(f, "信令服务器     {signaling}")?;
        let lan: Vec<String> = self.lan_ips.iter().map(|ip| ip.to_string()).collect();
        writeln!(f, "局域网地址     {}", if lan.is_empty() { "无".into() } else { lan.join(", ") })?;
        match &self.ipv6 {
            Some(addr) => writeln!(f, "公网 IPv6      {}（对方也有 IPv6 时可以不打洞直接连）", addr.ip())?,
            None => writeln!(f, "公网 IPv6      无")?,
        }
        match &self.nat {
            Nat::Unknown { error } => {
                writeln!(f, "公网地址       探测失败")?;
                write!(f, "\n结论：{error}")
            }
            Nat::Probed { public_ip, ports, kind } => {
                writeln!(f, "公网 IP        {public_ip}")?;
                writeln!(f, "观测到的端口   {ports:?}")?;
                let (label, verdict) = match kind {
                    punch::NatKind::Fixed => (
                        "映射固定",
                        "本机网络适合打洞，一般都能直连。对方是端口随机的对称型 NAT 时要多等几秒。",
                    ),
                    punch::NatKind::SymmetricPredictable => (
                        "对称型，端口有规律",
                        "对方映射固定时可以靠端口预测直连；对方也是对称型时，双方都有 IPv6 才能直连。",
                    ),
                    punch::NatKind::SymmetricRandom => (
                        "对称型，端口随机分配",
                        "对方映射固定时可以直连，要多等几秒；对方也是对称型时，双方都有 IPv6 才能直连。",
                    ),
                };
                writeln!(f, "NAT 类型       {label}")?;
                write!(f, "\n结论：{verdict}")
            }
        }
    }
}

pub async fn run(store: &Store) -> Result<Report> {
    let endpoint = net::bind(store.secret_key()?, &[]).await?;
    let report = run_with(&endpoint).await;
    endpoint.close().await;
    Ok(report)
}

/// 同 [`run`]，使用已有的端点。
pub async fn run_with(endpoint: &iroh::Endpoint) -> Report {
    let signaling_online = tokio::time::timeout(Duration::from_secs(10), endpoint.online())
        .await
        .is_ok();
    let lan_ips = net::lan_ips(endpoint);
    let id = endpoint.id().to_string();

    let ipv6 = punch::probe_v6().await;
    let nat = match punch::probe().await {
        Ok((public_ip, ports)) => {
            let kind = punch::classify(&ports);
            Nat::Probed { public_ip, ports, kind }
        }
        Err(err) => Nat::Unknown { error: format!("{err:#}") },
    };
    Report { id, signaling_online, lan_ips, nat, ipv6 }
}
