//! 局域网直连用记下的地址。只走回环，不需要网络。

use std::{
    future::Future,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use peerlink::{Sink, Store, lan_auth, tunnel};
use stream_proto::quic::{LanServer, connect_lan};

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn store(name: &str) -> (Dir, Store) {
    let dir = std::env::temp_dir().join(format!("peerlink-lan-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    (Dir(dir.clone()), Store::at(dir).unwrap())
}

struct Host {
    addr: SocketAddr,
    /// 收到的连接数
    incoming: Arc<AtomicUsize>,
    /// 走到身份核对的连接数
    proofs: Arc<AtomicUsize>,
    _dir: Dir,
    id: peerlink::EndpointId,
}

/// 回环上的被控端：谁来都放行，拦人只能靠主控端核对身份。
fn host(name: &str) -> Host {
    host_answering(name, "")
}

/// 同 [`host`]，`refusal` 不为空时核对完身份后带这个原因拒绝。
fn host_answering(name: &str, refusal: &'static str) -> Host {
    let (dir, store) = store(name);
    let id = store.secret_key().unwrap().public();
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let (incoming, proofs) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let (seen, proven) = (incoming.clone(), proofs.clone());
    tokio::spawn(async move {
        while let Some(next) = server.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            let (store, proven) = (store.clone(), proven.clone());
            tokio::spawn(async move {
                let Ok(conn) = next.await else { return };
                let Ok(handshake) = lan_auth::identify(&conn, &store, "host").await else { return };
                proven.fetch_add(1, Ordering::SeqCst);
                let _ = handshake.finish(refusal.is_empty(), refusal).await;
                conn.closed().await;
            });
        }
    });
    Host { addr, incoming, proofs, _dir: dir, id }
}

fn save_lan(store: &Store, id: peerlink::EndpointId, addr: SocketAddr, net: &str) {
    let hints = format!(r#"{{"{id}":{{"lan":{{"addr":"{addr}","net":"{net}"}}}}}}"#);
    std::fs::write(store.dir().join("peer-hints.json"), hints).unwrap();
}

/// 返回连到的地址（没连上是 None）和有没有去碰信令。
async fn dial(
    store: &Store, id: peerlink::EndpointId,
    candidate: impl Future<Output = Result<(quinn::Endpoint, quinn::Connection)>>,
) -> (Option<SocketAddr>, bool) {
    let signaled = AtomicBool::new(false);
    let quiet: Sink = Arc::new(|_| {});
    let result = tunnel::connect_prefer_lan_report(
        store, id, "controller", candidate,
        async {
            signaled.store(true, Ordering::SeqCst);
            anyhow::bail!("测试里没有信令")
        },
        stream_proto::stream_transport_config(), &quiet,
    )
    .await;
    let addr = result.ok().map(|(tunnel, report)| {
        assert!(report.is_none(), "局域网直连没有打洞信息");
        tunnel.peer_addr()
    });
    (addr, signaled.load(Ordering::SeqCst))
}

async fn silent() -> Result<(quinn::Endpoint, quinn::Connection)> {
    anyhow::bail!("广播收不到")
}

#[tokio::test]
async fn a_remembered_address_connects_without_discovery_or_signaling() {
    let host = host("remembered-host");
    let (_dir, client) = store("remembered-client");
    client.add_device("host", host.id).unwrap();

    // 第一次靠广播找到，之后记下地址
    let addr = host.addr;
    let (connected, signaled) = dial(&client, host.id, async move { connect_lan(addr).await }).await;
    assert_eq!((connected, signaled), (Some(host.addr), false));

    assert_eq!(dial(&client, host.id, silent()).await, (Some(host.addr), false));

    // 两条路通向同一台电脑时只建一条连接，也只核对一条：传文件时第二条会顶掉第一条
    let before = host.proofs.load(Ordering::SeqCst);
    let incoming = host.incoming.load(Ordering::SeqCst);
    let (connected, signaled) = dial(&client, host.id, async move { connect_lan(addr).await }).await;
    assert_eq!((connected, signaled), (Some(host.addr), false));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(host.proofs.load(Ordering::SeqCst) - before, 1);
    assert_eq!(host.incoming.load(Ordering::SeqCst) - incoming, 1);
}

#[tokio::test]
async fn discovery_still_connects_when_the_remembered_address_is_dead() {
    // 只收包不回应
    let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let host = host("readdressed-host");
    let (_dir, client) = store("readdressed-client");
    client.add_device("host", host.id).unwrap();
    save_lan(&client, host.id, dead.local_addr().unwrap(), "127.0.0.0");

    let addr = host.addr;
    let connected = dial(&client, host.id, async move { connect_lan(addr).await }).await;
    assert_eq!(connected, (Some(host.addr), false));
}

#[tokio::test]
async fn a_remembered_address_is_ignored_on_another_network() {
    let host = host("moved-host");
    let (_dir, client) = store("moved-client");
    client.add_device("host", host.id).unwrap();
    save_lan(&client, host.id, host.addr, "10.9.9.0");

    assert_eq!(dial(&client, host.id, silent()).await, (None, true));
    assert_eq!(host.incoming.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn another_device_at_the_remembered_address_falls_back_to_signaling() {
    let other = host("reused-other");
    let (_wanted_dir, wanted) = store("reused-wanted");
    let wanted = wanted.secret_key().unwrap().public();
    let (_dir, client) = store("reused-client");
    client.add_device("host", wanted).unwrap();
    save_lan(&client, wanted, other.addr, "127.0.0.0");

    assert_eq!(dial(&client, wanted, silent()).await, (None, true));
    assert_eq!(other.proofs.load(Ordering::SeqCst), 1, "确实连上并核对过");
}

#[tokio::test]
async fn a_dead_remembered_address_does_not_hold_up_signaling() {
    // 只收包不回应
    let dead = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let (_wanted_dir, wanted) = store("dead-wanted");
    let wanted = wanted.secret_key().unwrap().public();
    let (_dir, client) = store("dead-client");
    client.add_device("host", wanted).unwrap();
    save_lan(&client, wanted, dead.local_addr().unwrap(), "127.0.0.0");

    let began = Instant::now();
    assert_eq!(dial(&client, wanted, silent()).await, (None, true));
    assert!(began.elapsed() < Duration::from_millis(600), "{:?}", began.elapsed());
}

#[tokio::test]
async fn re_pairing_while_dialing_the_lan_discards_the_connection() {
    let host = host("repaired-host");
    let (_dir, client) = store("repaired-client");
    client.add_device("host", host.id).unwrap();
    let (addr, again, id) = (host.addr, client.clone(), host.id);
    let candidate = async move {
        again.add_device("host", id).unwrap();
        connect_lan(addr).await
    };
    assert_eq!(dial(&client, host.id, candidate).await, (None, false));
}

#[tokio::test]
async fn re_pairing_while_signaling_stops_before_contacting_the_host() {
    let (_wanted_dir, wanted) = store("signal-wanted");
    let wanted = wanted.secret_key().unwrap().public();
    let (_dir, client) = store("signal-client");
    client.add_device("host", wanted).unwrap();
    let contacted = Arc::new(AtomicUsize::new(0));
    let seen = contacted.clone();
    let sink: Sink = Arc::new(move |_| {
        seen.fetch_add(1, Ordering::SeqCst);
    });
    let result = tunnel::connect_prefer_lan_report(
        &client, wanted, "controller", silent(),
        async {
            client.add_device("host", wanted)?;
            tunnel::bind_client(&client).await
        },
        stream_proto::stream_transport_config(), &sink,
    )
    .await;
    let err = result.err().expect("重新配对后不该连上");
    assert!(format!("{err:#}").contains("重新配对"), "{err:#}");
    assert_eq!(contacted.load(Ordering::SeqCst), 0, "不该再去联系对方");
}

/// 对方核对完身份后明确拒绝：直接报它给的原因，不再去找信令。
#[tokio::test]
async fn a_refusal_on_the_lan_is_reported_without_trying_signaling() {
    let host = host_answering("refusing-host", "对方正在被别的设备控制");
    let (_dir, client) = store("refusing-client");
    client.add_device("host", host.id).unwrap();
    let quiet: Sink = Arc::new(|_| {});
    let addr = host.addr;
    // 一次靠广播找到，一次靠记下的地址（广播这时收不到）
    for remembered in [false, true] {
        if remembered {
            save_lan(&client, host.id, addr, "127.0.0.0");
        }
        let signaled = AtomicBool::new(false);
        let candidate = async move {
            if remembered { silent().await } else { connect_lan(addr).await }
        };
        let signaling = async {
            signaled.store(true, Ordering::SeqCst);
            anyhow::bail!("测试里没有信令")
        };
        let result = tunnel::connect_prefer_lan(
            &client, host.id, "controller", candidate, signaling,
            stream_proto::stream_transport_config(), &quiet,
        )
        .await;
        let err = result.err().expect("被拒绝时不该连上");
        assert_eq!(err.to_string(), "对方正在被别的设备控制", "remembered={remembered}");
        assert!(!signaled.load(Ordering::SeqCst), "remembered={remembered}");
    }
}
