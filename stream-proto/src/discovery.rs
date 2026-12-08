//! 局域网自动发现：控制端广播一句“谁在”，开着主机的机器回答自己的名字、设备 ID 和串流端口。
//!
//! 用 UDP 广播，固定端口 [`DISCOVERY_PORT`]。控制端往每块局域网网卡的子网广播地址和
//! 255.255.255.255 各发一份（Windows 上后者只从一块网卡发出），收集一段时间内的回答。
//! 回答里带主机实际的串流端口，所以主机因为端口被占自动换了端口也不影响。
//!
//! 这里只负责“找到”，不做认证：连过去之后照常是局域网 QUIC 直连。

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

/// 主机等发现请求的 UDP 端口（紧挨着默认串流端口 50680）。
pub const DISCOVERY_PORT: u16 = 50681;

const QUERY: &[u8] = b"GGYC-DISCOVER/1";
const REPLY_PREFIX: &[u8] = b"GGYC-HERE/1\n";

/// 主机回答的内容。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Announce {
    /// 主机的设备名。
    pub name: String,
    /// 主机的设备 ID（用来去重，也用来认出已配对的设备和本机自己）。
    pub device_id: String,
    /// 主机局域网串流（QUIC）实际监听的端口。
    pub port: u16,
}

/// 控制端发现的一台主机。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundHost {
    pub name: String,
    pub device_id: String,
    /// 能连的地址：回答来自的 IP 加主机报告的串流端口。多网卡主机可能有好几个，按 [`addr_rank`] 排好，
    /// 连接时用第一个。
    pub addrs: Vec<SocketAddr>,
}

/// 主机端：在 [`DISCOVERY_PORT`] 上回答发现请求，直到任务被取消。
///
/// 端口被占用时返回错误（不影响主机本身，只是别人发现不了它，仍可手动连接）。
pub async fn serve(announce: Announce) -> Result<()> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, DISCOVERY_PORT))
        .await
        .with_context(|| format!("局域网发现端口 {DISCOVERY_PORT} 被占用"))?;
    let mut reply = REPLY_PREFIX.to_vec();
    reply.extend(serde_json::to_vec(&announce)?);
    let mut buf = [0u8; 64];
    loop {
        let Ok((n, from)) = socket.recv_from(&mut buf).await else {
            // Windows 上对方端口不可达时下一次 recv 会报错（ICMP），忽略继续
            continue;
        };
        if &buf[..n] == QUERY {
            let _ = socket.send_to(&reply, from).await;
        }
    }
}

/// 控制端：广播发现请求，在 `wait` 时间内收集回答。按设备 ID 去重，按名字排序。
pub async fn discover(wait: Duration) -> Result<Vec<FoundHost>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.context("无法创建发现用的套接字")?;
    socket.set_broadcast(true)?;
    let targets = broadcast_targets();
    // 发两遍，防一次丢包
    for _ in 0..2 {
        for target in &targets {
            let _ = socket.send_to(QUERY, SocketAddr::V4(SocketAddrV4::new(*target, DISCOVERY_PORT))).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }

    let mut found: Vec<FoundHost> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let deadline = tokio::time::Instant::now() + wait;
    let mut buf = [0u8; 2048];
    loop {
        let recv = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await;
        let Ok(result) = recv else { break };
        let Ok((n, from)) = result else { continue };
        let Some(announce) = parse_reply(&buf[..n]) else { continue };
        let addr = SocketAddr::new(from.ip(), announce.port);
        match index.get(&announce.device_id) {
            Some(&i) => {
                if !found[i].addrs.contains(&addr) {
                    found[i].addrs.push(addr);
                }
            }
            None => {
                index.insert(announce.device_id.clone(), found.len());
                found.push(FoundHost { name: announce.name, device_id: announce.device_id, addrs: vec![addr] });
            }
        }
    }
    for host in &mut found {
        host.addrs.sort_by_key(addr_rank);
    }
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(found)
}

/// 同一台主机有好几个地址时的优先顺序：回环（就是本机）最先，然后是家用路由器常见的
/// 192.168.x.x 和 10.x.x.x；172.16–31 往往是 Hyper-V、WSL、Docker 的虚拟网卡，放后面。
fn addr_rank(addr: &SocketAddr) -> u8 {
    match addr.ip() {
        IpAddr::V4(ip) if ip.is_loopback() => 0,
        IpAddr::V4(ip) if ip.octets()[0] == 192 && ip.octets()[1] == 168 => 1,
        IpAddr::V4(ip) if ip.octets()[0] == 10 => 2,
        IpAddr::V4(ip) if ip.is_private() => 3,
        _ => 4,
    }
}

fn parse_reply(data: &[u8]) -> Option<Announce> {
    let json = data.strip_prefix(REPLY_PREFIX)?;
    let announce: Announce = serde_json::from_slice(json).ok()?;
    (announce.port != 0 && !announce.device_id.is_empty()).then_some(announce)
}

/// 每块开着的、有局域网 IPv4 地址的网卡的子网广播地址，再加上 255.255.255.255 和本机回环。
fn broadcast_targets() -> Vec<Ipv4Addr> {
    let mut targets = vec![Ipv4Addr::BROADCAST, Ipv4Addr::LOCALHOST];
    for iface in netdev::get_interfaces() {
        if !iface.is_up() || iface.is_loopback() {
            continue;
        }
        for net in &iface.ipv4 {
            let ip = net.addr();
            // 只在局域网网段里找；点对点链路（/32）没有广播地址
            if !(ip.is_private() || ip.is_link_local()) || net.prefix_len() >= 31 {
                continue;
            }
            let broadcast = net.broadcast();
            if !targets.contains(&broadcast) {
                targets.push(broadcast);
            }
        }
    }
    targets
}

/// 回答来自本机时的地址（用来在列表里把本机标出来或排除）。
pub fn is_loopback(addr: &SocketAddr) -> bool {
    matches!(addr.ip(), IpAddr::V4(ip) if ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_roundtrip_and_garbage_is_ignored() {
        let mut reply = REPLY_PREFIX.to_vec();
        reply.extend(serde_json::to_vec(&Announce { name: "书房".into(), device_id: "abc".into(), port: 50999 }).unwrap());
        let parsed = parse_reply(&reply).unwrap();
        assert_eq!((parsed.name.as_str(), parsed.port), ("书房", 50999));
        assert!(parse_reply(b"hello").is_none());
        assert!(parse_reply(b"GGYC-HERE/1\n{\"name\":\"x\",\"device_id\":\"\",\"port\":1}").is_none());
    }

    #[test]
    fn targets_include_limited_broadcast() {
        let targets = broadcast_targets();
        assert!(targets.contains(&Ipv4Addr::BROADCAST));
        assert!(targets.contains(&Ipv4Addr::LOCALHOST));
    }

    /// 本机起一个回答者，再广播发现：至少能经回环找到它。
    #[tokio::test]
    async fn finds_a_host_on_this_machine() {
        let announce = Announce { name: "test-host".into(), device_id: format!("dev-{}", std::process::id()), port: 51234 };
        let server = tokio::spawn(serve(announce.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        if server.is_finished() {
            // 端口被本机正在运行的主机占着，跳过
            return;
        }
        let found = discover(Duration::from_millis(800)).await.unwrap();
        server.abort();
        let me = found.iter().find(|h| h.device_id == announce.device_id).expect("应当发现本机的回答者");
        assert_eq!(me.name, "test-host");
        assert!(me.addrs.iter().all(|a| a.port() == 51234));
    }
}
