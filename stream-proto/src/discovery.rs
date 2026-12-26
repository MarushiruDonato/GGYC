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
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;

/// 主机等发现请求的 UDP 端口（紧挨着默认串流端口 50680）。
pub const DISCOVERY_PORT: u16 = 50681;
/// 主机默认的串流端口。
pub const DEFAULT_HOST_PORT: u16 = 50680;
/// 找指定设备时，它一直没回答的话最多等这么久。
const TARGET_WAIT: Duration = Duration::from_millis(300);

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
    /// 主机的系统（[`std::env::consts::OS`]），只用于显示；旧版主机不带。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub platform: String,
}

/// 控制端发现的一台主机。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundHost {
    pub name: String,
    pub device_id: String,
    /// 能连的地址：回答来自的 IP 加主机报告的串流端口。多网卡主机可能有好几个，按 [`addr_rank`] 排好，
    /// 连接时用第一个。
    pub addrs: Vec<SocketAddr>,
    /// 主机自报的系统，旧版为空
    pub platform: String,
}

/// A hint is only a candidate address. Never trust the identity or availability
/// claimed by a discovery packet. Keep it in memory briefly, on this network.
#[derive(Clone, Copy, Debug)]
pub struct LanHint {
    addr: SocketAddr,
    seen: Instant,
}

impl LanHint {
    pub fn find(hosts: &[FoundHost], id: &str, seen: Instant) -> Option<Self> {
        if id.is_empty() || seen.elapsed() >= Duration::from_secs(30) { return None; }
        let host = hosts.iter().find(|h| h.device_id == id)?;
        let addr = host.addrs.iter().copied().find(|addr| {
            addr.port() != 0 && matches!(addr.ip(), IpAddr::V4(ip) if ip.is_private() || ip.is_loopback() || ip.is_link_local())
        })?;
        Some(Self { addr, seen })
    }
}

/// Try a recent local hint, or a single short discovery when a user actually
/// connects. The caller must still verify the host's exact paired key.
pub async fn connect_candidate(id: &str, hint: Option<LanHint>) -> Result<(quinn::Endpoint, quinn::Connection)> {
    crate::quic::connect_paired_lan(candidate(id, hint).await?).await
}

/// 同 [`connect_candidate`]，建立传文件用的连接。
pub async fn connect_files_candidate(id: &str, hint: Option<LanHint>) -> Result<(quinn::Endpoint, quinn::Connection)> {
    crate::quic::connect_files_lan(candidate(id, hint).await?).await
}

/// 直接连一个记下的地址（`files` 表示传文件用）。调用方必须再核对对方身份。
pub async fn connect_address(addr: SocketAddr, files: bool) -> Result<(quinn::Endpoint, quinn::Connection)> {
    if files {
        crate::quic::connect_files_lan(addr).await
    } else {
        crate::quic::connect_paired_lan(addr).await
    }
}

async fn candidate(id: &str, hint: Option<LanHint>) -> Result<SocketAddr> {
    let candidate = match hint.filter(|hint| hint.seen.elapsed() < Duration::from_secs(30)) {
        Some(hint) => hint,
        None => {
            let socket = query_socket().await?;
            let targets: Vec<SocketAddr> = broadcast_targets().0.into_iter()
                .map(|ip| SocketAddr::V4(SocketAddrV4::new(ip, DISCOVERY_PORT)))
                .collect();
            find_target(&socket, &targets, id).await.context("局域网中未发现此设备")?
        }
    };
    Ok(candidate.addr)
}

/// 只找一台设备：最多发三遍，一收到它的回答就返回。
async fn find_target(socket: &UdpSocket, targets: &[SocketAddr], id: &str) -> Option<LanHint> {
    let deadline = tokio::time::Instant::now() + TARGET_WAIT;
    let mut resend = tokio::time::interval(Duration::from_millis(60));
    let mut sent = 0;
    let mut buf = [0u8; 2048];
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return None,
            _ = resend.tick(), if sent < 3 => {
                sent += 1;
                for target in targets {
                    let _ = socket.send_to(QUERY, target).await;
                }
            }
            received = socket.recv_from(&mut buf) => {
                let Ok((n, from)) = received else { continue };
                let Some(announce) = parse_reply(&buf[..n]) else { continue };
                let host = FoundHost {
                    name: String::new(),
                    addrs: vec![SocketAddr::new(from.ip(), announce.port)],
                    device_id: announce.device_id,
                    platform: String::new(),
                };
                if let Some(hint) = LanHint::find(std::slice::from_ref(&host), id, Instant::now()) {
                    return Some(hint);
                }
            }
        }
    }
}

async fn query_socket() -> Result<UdpSocket> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.context("无法创建发现用的套接字")?;
    socket.set_broadcast(true)?;
    Ok(socket)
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
    discover_inner(wait, None).await
}

/// 设备列表不展示本机。服务和用户端可能使用不同的 ID，服务刚启动时
/// 也可能还拿不到 ID，此时用实际 UDP 来源地址识别本机，不能按名字去重。
pub async fn discover_others(wait: Duration, local_ids: &[String]) -> Result<Vec<FoundHost>> {
    discover_inner(wait, Some(local_ids)).await
}

fn is_local_reply(id: &str, ip: IpAddr, local_ids: &[String], local_ips: &[Ipv4Addr]) -> bool {
    local_ids.iter().any(|local| local.eq_ignore_ascii_case(id))
        || ip.is_loopback()
        || matches!(ip, IpAddr::V4(ip) if local_ips.contains(&ip))
}

async fn discover_inner(wait: Duration, local_ids: Option<&[String]>) -> Result<Vec<FoundHost>> {
    let socket = query_socket().await?;
    let (targets, local_ips) = broadcast_targets();
    // 发两遍，防一次丢包
    for _ in 0..2 {
        for target in &targets {
            if local_ids.is_some() && target.is_loopback() { continue; }
            let _ = socket.send_to(QUERY, SocketAddr::V4(SocketAddrV4::new(*target, DISCOVERY_PORT))).await;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    collect_replies(&socket, wait, local_ids, &local_ips).await
}

async fn collect_replies(
    socket: &UdpSocket, wait: Duration, local_ids: Option<&[String]>, local_ips: &[Ipv4Addr],
) -> Result<Vec<FoundHost>> {
    let mut found: Vec<FoundHost> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let deadline = tokio::time::Instant::now() + wait;
    let mut buf = [0u8; 2048];
    while tokio::time::Instant::now() < deadline && found.len() < 256 {
        let recv = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await;
        let Ok(result) = recv else { break };
        let Ok((n, from)) = result else { continue };
        let Some(announce) = parse_reply(&buf[..n]) else { continue };
        if local_ids.is_some_and(|ids| is_local_reply(&announce.device_id, from.ip(), ids, local_ips)) {
            continue;
        }
        let addr = SocketAddr::new(from.ip(), announce.port);
        match index.get(&announce.device_id) {
            Some(&i) => {
                if found[i].addrs.len() < 16 && !found[i].addrs.contains(&addr) {
                    found[i].addrs.push(addr);
                }
            }
            None => {
                index.insert(announce.device_id.clone(), found.len());
                found.push(FoundHost { name: crate::chain::display_name(&announce.name), device_id: announce.device_id, addrs: vec![addr], platform: announce.platform });
            }
        }
    }
    for host in &mut found {
        host.addrs.sort_by_key(addr_rank);
    }
    found.sort_by_key(|a| a.name.to_lowercase());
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
    (announce.port != 0 && !announce.device_id.is_empty() && announce.device_id.len() <= 128).then_some(announce)
}

/// 每块开着的、有局域网 IPv4 地址的网卡的子网广播地址，再加上 255.255.255.255 和本机回环。
fn broadcast_targets() -> (Vec<Ipv4Addr>, Vec<Ipv4Addr>) {
    let mut targets = vec![Ipv4Addr::BROADCAST, Ipv4Addr::LOCALHOST];
    let mut local_ips = Vec::new();
    for iface in netdev::get_interfaces() {
        if !iface.is_up() || iface.is_loopback() {
            continue;
        }
        for net in &iface.ipv4 {
            let ip = net.addr();
            local_ips.push(ip);
            // 只在局域网网段里找；点对点链路（/32）没有广播地址
            if !(ip.is_private() || ip.is_link_local()) || net.prefix_len() >= 31 {
                continue;
            }
            let broadcast = net.broadcast();
            if !targets.contains(&broadcast) {
                targets.push(broadcast);
            }
            if cfg!(target_os = "ios") {
                targets.extend(neighbors(ip, net.prefix_len()));
            }
        }
    }
    (targets, local_ips)
}

/// 同网段里其他设备的地址，最多取本机所在的 /24。
///
/// iOS 真机发广播需要向 Apple 单独申请组播权限，没有权限时系统直接拒绝发送；逐个单播只需要用户允许
/// “本地网络”。被控端收到单播询问一样会回答。
fn neighbors(ip: Ipv4Addr, prefix: u8) -> impl Iterator<Item = Ipv4Addr> {
    let size = 1u32 << (32 - prefix.clamp(24, 32));
    let first = u32::from(ip) & !(size - 1);
    (first + 1..(first + size).saturating_sub(1).max(first + 1)).map(Ipv4Addr::from).filter(move |other| *other != ip)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neighbors_cover_the_subnet_without_self_network_or_broadcast() {
        let list = |ip: &str, prefix| neighbors(ip.parse().unwrap(), prefix).map(|ip| ip.to_string()).collect::<Vec<_>>();
        assert_eq!(list("192.168.1.10", 29), ["192.168.1.9", "192.168.1.11", "192.168.1.12", "192.168.1.13", "192.168.1.14"]);
        let wide = list("10.1.2.3", 8);
        assert_eq!((wide.len(), wide[0].as_str(), wide[252].as_str()), (253, "10.1.2.1", "10.1.2.254"));
        assert_eq!(list("172.20.10.2", 28).len(), 13);
        assert!(list("192.168.1.10", 32).is_empty());
    }

    #[test]
    fn automatic_hints_require_a_recent_matching_local_address() {
        let mut host = FoundHost {
            name: "desk".into(), device_id: "exact-id".into(),
            addrs: vec!["203.0.113.1:50680".parse().unwrap(), "192.168.1.2:0".parse().unwrap()], platform: String::new(),
        };
        let now = Instant::now();
        assert!(LanHint::find(std::slice::from_ref(&host), "exact-id", now).is_none());
        let addr = "192.168.1.5:50680".parse().unwrap();
        host.addrs.push(addr);
        let hosts = [host];
        assert_eq!(LanHint::find(&hosts, "exact-id", now).unwrap().addr, addr);
        assert!(LanHint::find(&hosts, "desk", now).is_none());
        assert!(LanHint::find(&hosts, "exact", now).is_none());
        assert!(LanHint::find(&hosts, "exact-id", now - Duration::from_secs(31)).is_none());
    }

    #[tokio::test]
    async fn target_reply_returns_at_once_and_silence_is_asked_three_times() {
        let asker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let targets = [host.local_addr().unwrap()];
        let reply = |id: &str| {
            let mut reply = REPLY_PREFIX.to_vec();
            reply.extend(serde_json::to_vec(&Announce { name: "pc".into(), device_id: id.into(), port: 50999, platform: String::new() }).unwrap());
            reply
        };

        let answer = async {
            let mut buf = [0u8; 64];
            let (_, from) = host.recv_from(&mut buf).await.unwrap();
            // 别的设备先回答也不算
            host.send_to(&reply("other"), from).await.unwrap();
            host.send_to(&reply("wanted"), from).await.unwrap();
        };
        let began = Instant::now();
        let (_, found) = tokio::join!(answer, find_target(&asker, &targets, "wanted"));
        assert_eq!(found.unwrap().addr, "127.0.0.1:50999".parse().unwrap());
        assert!(began.elapsed() < TARGET_WAIT / 2, "{:?}", began.elapsed());

        let asker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let host = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let targets = [host.local_addr().unwrap()];
        let began = Instant::now();
        assert!(find_target(&asker, &targets, "wanted").await.is_none());
        assert!(began.elapsed() >= TARGET_WAIT - Duration::from_millis(20));
        let mut buf = [0u8; 64];
        let mut queries = 0;
        while tokio::time::timeout(Duration::from_millis(50), host.recv_from(&mut buf)).await.is_ok() {
            queries += 1;
        }
        assert_eq!(queries, 3);
    }

    #[test]
    fn reply_roundtrip_and_garbage_is_ignored() {
        let mut reply = REPLY_PREFIX.to_vec();
        reply.extend(serde_json::to_vec(&Announce { name: "书房".into(), device_id: "abc".into(), port: 50999, platform: "windows".into() }).unwrap());
        let parsed = parse_reply(&reply).unwrap();
        assert_eq!((parsed.name.as_str(), parsed.port), ("书房", 50999));
        assert!(parse_reply(b"hello").is_none());
        assert!(parse_reply(b"GGYC-HERE/1\n{\"name\":\"x\",\"device_id\":\"\",\"port\":1}").is_none());
    }

    #[test]
    fn targets_include_limited_broadcast() {
        let (targets, _) = broadcast_targets();
        assert!(targets.contains(&Ipv4Addr::BROADCAST));
        assert!(targets.contains(&Ipv4Addr::LOCALHOST));
    }

    #[test]
    fn device_list_excludes_service_user_and_local_addresses_not_other_hosts() {
        let ids = vec!["user-id".to_owned(), "service-id".to_owned()];
        let ips = [Ipv4Addr::new(192, 168, 1, 8), Ipv4Addr::new(10, 0, 0, 5)];
        let remote = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9));
        assert!(is_local_reply("USER-ID", remote, &ids, &ips));
        assert!(is_local_reply("service-id", remote, &ids, &ips));
        assert!(is_local_reply("unknown", Ipv4Addr::LOCALHOST.into(), &[], &ips));
        for ip in ips {
            assert!(is_local_reply("pending-id", ip.into(), &[], &ips));
        }
        assert!(!is_local_reply("user-id-2", remote, &ids, &ips));
    }

    #[test]
    fn announcements_from_hosts_without_a_platform_still_parse() {
        let old: Announce = serde_json::from_str(r#"{"name":"pc","device_id":"abc","port":1}"#).unwrap();
        assert_eq!(old.platform, "");
        assert!(!serde_json::to_string(&old).unwrap().contains("platform"));
    }

    // 使用独立端口。即使电脑上已有正式被控服务，仍会实际收发本机广播的应答格式。
    #[tokio::test]
    async fn local_reply_is_hidden_from_the_list_but_remains_available_to_loopback_tests() {
        let receiver = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut reply = REPLY_PREFIX.to_vec();
        reply.extend(serde_json::to_vec(&Announce {
            name: "office".into(), device_id: "service-not-yet-known".into(), port: 50680, platform: String::new(),
        }).unwrap());
        for ids in [None, Some(&[][..])] {
            sender.send_to(&reply, receiver.local_addr().unwrap()).await.unwrap();
            let found = collect_replies(&receiver, Duration::from_millis(100), ids, &[]).await.unwrap();
            assert_eq!(found.len(), usize::from(ids.is_none()));
        }
    }

    /// 本机起一个回答者，再广播发现：至少能经回环找到它。
    #[tokio::test]
    async fn finds_a_host_on_this_machine() {
        let announce = Announce { name: "test-host".into(), device_id: format!("dev-{}", std::process::id()), port: 51234, platform: String::new() };
        let server = tokio::spawn(serve(announce.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        if server.is_finished() {
            // 端口被本机正在运行的主机占着，跳过
            return;
        }
        let found = discover(Duration::from_millis(800)).await.unwrap();
        let others = discover_others(Duration::from_millis(250), &[]).await.unwrap();
        server.abort();
        assert!(!others.iter().any(|h| h.device_id == announce.device_id));
        let me = found.iter().find(|h| h.device_id == announce.device_id).expect("应当发现本机的回答者");
        assert_eq!(me.name, "test-host");
        assert!(me.addrs.iter().all(|a| a.port() == 51234));
    }
}
