//! iroh 端点和带长度前缀的控制消息。
//!
//! iroh 在这里只负责信令：按设备 ID 找到对方、互相认证，并传递配对和打洞用的
//! 几条小消息（可能经过中继）。文件数据走 [`crate::punch`] 建立的直连通道。

use std::{
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use iroh::{Endpoint, SecretKey, endpoint::presets};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const ALPN_PAIR: &[u8] = b"ggyc/pair/1";
pub const ALPN_XFER: &[u8] = b"ggyc/xfer/1";

/// 控制消息的大小上限。
const MAX_FRAME: usize = 64 * 1024;

/// 创建 iroh 端点。连接由 QUIC + TLS 1.3 端到端加密，双方用设备密钥互相认证。
pub async fn bind(key: SecretKey, alpns: &[&[u8]]) -> Result<Endpoint> {
    let builder = Endpoint::builder(presets::N0)
        .secret_key(key)
        .alpns(alpns.iter().map(|a| a.to_vec()).collect());
    #[cfg(target_os = "ios")]
    let builder = builder.dns_resolver(crate::ios_dns::resolver());
    let endpoint = builder
        .bind()
        .await
        .context("无法创建网络端点")?;
    Ok(endpoint)
}

/// 等待端点上线（地址发布出去后对方才能找到本机）。10 秒内没连上返回 `false`。
pub async fn wait_online(endpoint: &Endpoint) -> bool {
    tokio::time::timeout(Duration::from_secs(10), endpoint.online())
        .await
        .is_ok()
}

/// 本机的局域网 IPv4 地址：iroh 端点已经枚举好的网卡地址，加上默认路由所在网卡的地址。
pub fn lan_ips(endpoint: &Endpoint) -> Vec<Ipv4Addr> {
    let mut ips: Vec<Ipv4Addr> = endpoint
        .addr()
        .ip_addrs()
        .filter_map(|addr| match addr.ip() {
            IpAddr::V4(ip) if ip.is_private() => Some(ip),
            _ => None,
        })
        .collect();
    ips.extend(default_route_ip().filter(Ipv4Addr::is_private));
    ips.sort();
    ips.dedup();
    ips
}

/// 默认路由所在网卡的 IPv4 地址。
///
/// 安卓不允许应用枚举网卡，上面那种办法在手机上拿不到地址，同一个局域网里的两台设备
/// 就只能绕到公网去打洞。这里让系统为一个发往公网的 UDP 套接字选路，再读它的本地地址；
/// `connect` 对 UDP 只是记下目的地，不会发出任何数据。
fn default_route_ip() -> Option<Ipv4Addr> {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(223, 5, 5, 5), 53)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

pub async fn write_frame<W, T>(send: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let body = serde_json::to_vec(msg)?;
    if body.len() > MAX_FRAME { bail!("控制消息过大"); }
    send.write_all(&(body.len() as u32).to_be_bytes()).await?;
    send.write_all(&body).await?;
    send.flush().await?;
    Ok(())
}

pub async fn read_frame<R, T>(recv: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    FrameReader::new(recv).read().await
}

/// Keep this state across timeouts if a later phase needs to resume the same frame.
pub(crate) struct FrameReader<'a, R> {
    recv: &'a mut R,
    header: [u8; 4],
    body: Vec<u8>,
    offset: usize,
}

impl<'a, R: AsyncRead + Unpin> FrameReader<'a, R> {
    pub(crate) fn new(recv: &'a mut R) -> Self {
        Self { recv, header: [0; 4], body: Vec::new(), offset: 0 }
    }

    pub(crate) async fn read<T: DeserializeOwned>(&mut self) -> Result<T> {
        while self.offset < 4 {
            let n = self.recv.read(&mut self.header[self.offset..]).await?;
            if n == 0 { bail!("对方已关闭控制流"); }
            self.offset += n;
        }
        let len = u32::from_be_bytes(self.header) as usize;
        if len > MAX_FRAME { bail!("对方发来的控制消息过大"); }
        self.body.resize(len, 0);
        while self.offset < len + 4 {
            let n = self.recv.read(&mut self.body[self.offset - 4..]).await?;
            if n == 0 { bail!("对方提前关闭了控制流"); }
            self.offset += n;
        }
        self.offset = 0;
        Ok(serde_json::from_slice(&self.body)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reading_resumes_after_timeout_at_every_frame_boundary() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &"Opened").await.unwrap();
        for split in 1..bytes.len() {
            let (mut tx, mut rx) = tokio::io::duplex(128);
            let mut reader = FrameReader::new(&mut rx);
            tx.write_all(&bytes[..split]).await.unwrap();
            assert!(tokio::time::timeout(Duration::from_millis(2), reader.read::<String>()).await.is_err());
            tx.write_all(&bytes[split..]).await.unwrap();
            write_frame(&mut tx, &"Next").await.unwrap();
            drop(tx);
            assert_eq!(reader.read::<String>().await.unwrap(), "Opened");
            assert_eq!(reader.read::<String>().await.unwrap(), "Next");
        }
    }
}
