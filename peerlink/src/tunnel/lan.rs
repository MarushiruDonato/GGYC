//! 局域网直连：同时试广播找到的地址和上次记下的地址，用先通过身份核对的那个。

use std::{
    future::Future,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket},
    time::Duration,
};

use anyhow::{Context, Result};
use stream_proto::discovery;

use super::{hints_path, load_hints};
use crate::{
    punch::Tunnel,
    store::{Device, Store},
};

/// 记下的地址握手没回应时最多等这么久，免得在外网时拖慢连接。
const REMEMBERED_TIMEOUT: Duration = Duration::from_millis(300);
/// 有记下的地址时广播这条路晚这么久开始：两条多半通向同一台电脑，同时连会让对方白接一条。
const DISCOVERY_DELAY: Duration = Duration::from_millis(50);

/// 上次连上对方时它的局域网地址，以及当时本机所在的 /24 网段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct SavedLan {
    addr: SocketAddrV4,
    net: Ipv4Addr,
}

/// 两个地址都只是线索，必须核对过指定的配对身份才算数。
pub(super) async fn direct(
    store: &Store, device: &Device, my_name: &str,
    candidate: impl Future<Output = Result<(quinn::Endpoint, quinn::Connection)>>,
    files: bool,
) -> Result<Tunnel> {
    let key = store.secret_key()?;
    // 身份核对排队进行：两条连接常常通向同一台电脑，都核对的话，传文件时后到的会顶掉先到的
    let proving = tokio::sync::Mutex::new(());
    let prove = async |(endpoint, conn): (quinn::Endpoint, quinn::Connection)| {
        let _turn = proving.lock().await;
        crate::lan_auth::prove_expect(&conn, &key, my_name, Some(device.id)).await?;
        anyhow::Ok(Tunnel { endpoint, conn })
    };
    let address = remembered(store, device);
    let discovered = async {
        if address.is_some() {
            tokio::time::sleep(DISCOVERY_DELAY).await;
        }
        prove(candidate.await?).await
    };
    let saved = async {
        let address = address.context("没有可试的局域网地址")?;
        let link = tokio::time::timeout(REMEMBERED_TIMEOUT, discovery::connect_address(address, files)).await??;
        prove(link).await
    };
    tokio::pin!(discovered, saved);
    tokio::select! {
        result = &mut discovered => match result {
            Ok(tunnel) => Ok(tunnel),
            Err(_) => saved.await,
        },
        result = &mut saved => match result {
            Ok(tunnel) => Ok(tunnel),
            Err(_) => discovered.await,
        },
    }
}

/// 本机发往 `addr` 时用的地址所在的 /24。只查路由，不发数据；安卓上也能用。
fn local_net(addr: SocketAddrV4) -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(addr).ok()?;
    let IpAddr::V4(ip) = socket.local_addr().ok()?.ip() else { return None };
    let [a, b, c, _] = ip.octets();
    Some(Ipv4Addr::new(a, b, c, 0))
}

/// 记下的地址，只在本机还在当时那个网段时给出。
fn remembered(store: &Store, device: &Device) -> Option<SocketAddr> {
    let saved = load_hints(store).remove(&device.id.to_string())?.lan?;
    (local_net(saved.addr) == Some(saved.net)).then_some(saved.addr.into())
}

fn lan_v4(addr: SocketAddr) -> Option<SocketAddrV4> {
    let IpAddr::V4(ip) = addr.ip().to_canonical() else { return None };
    (ip.is_private() || ip.is_link_local() || ip.is_loopback()).then(|| SocketAddrV4::new(ip, addr.port()))
}

/// 记下对方的局域网串流地址。记不下来不影响本次连接。
pub(super) fn remember(store: &Store, device: &Device, addr: SocketAddr) {
    let Some(addr) = lan_v4(addr) else { return };
    let Some(net) = local_net(addr) else { return };
    let saved = Some(SavedLan { addr, net });
    let Ok(_lock) = store.lock() else { return };
    let mut all = load_hints(store);
    let entry = all.entry(device.id.to_string()).or_default();
    if entry.lan == saved {
        return;
    }
    entry.lan = saved;
    if let Ok(data) = serde_json::to_vec_pretty(&all)
        && let Err(err) = crate::store::write_atomic(&hints_path(store), &data)
    {
        diag::warn!("tunnel: failed to persist LAN address: {err:#}");
    }
}

/// 经打洞连上、但对方是内网地址（同一局域网的不同网段，广播过不去）：
/// 打洞用的端口下次连不上，记默认串流端口。
pub(super) fn remember_punched(store: &Store, device: &Device, peer: SocketAddr) {
    remember(store, device, SocketAddr::new(peer.ip(), discovery::DEFAULT_HOST_PORT));
}
