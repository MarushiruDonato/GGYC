use super::*;
use iroh::{Endpoint, EndpointAddr, address_lookup::memory::MemoryLookup, endpoint::presets};
use peerlink::tunnel::{self, Availability::*, ProbeResult::Responded};
use stream_host::{CaptureConfig, PipelineEvent, VideoPipeline, VideoPipelineFactory};
use stream_proto::{
    discovery::{FoundHost, LanHint, connect_candidate},
    read_control,
};
use crate::host::slots::MAX_CONTROLLERS;
use tokio::time::timeout;

pub(super) struct NoCapture;

impl VideoPipelineFactory for NoCapture {
    fn enumerate_monitors(&self) -> Vec<stream_proto::MonitorInfo> {
        Vec::new()
    }
    fn display_layout_fingerprint(&self) -> Vec<(isize, i32, i32, i32, i32)> {
        Vec::new()
    }
    fn create(&self, _: &CaptureConfig, _: tokio::sync::mpsc::Sender<PipelineEvent>) -> Result<Box<dyn VideoPipeline>> {
        panic!("no StartStream was sent")
    }
}

pub(super) async fn signaling(hooks: &Hooks, lookup: &MemoryLookup) -> Endpoint {
    let ep = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .secret_key(hooks.store.secret_key().unwrap())
        .address_lookup(lookup.clone())
        .alpns(vec![
            tunnel::ALPN_STREAM.to_vec(),
            tunnel::ALPN_FILES.to_vec(),
            tunnel::ALPN_PRESENCE.to_vec(),
            tunnel::ALPN_PING.to_vec(),
        ])
        .bind()
        .await
        .unwrap();
    lookup.add_endpoint_info(EndpointAddr::new(ep.id()).with_ip_addr(ep.bound_sockets()[0]));
    hooks.signal.set(ep.clone()).unwrap();
    ep
}

async fn automatic_lan(client: &Hooks, id: iroh::EndpointId, addr: SocketAddr) -> Option<Tunnel> {
    let hosts = [FoundHost {
        name: "untrusted".into(),
        device_id: id.to_string(),
        addrs: vec![addr],
        platform: String::new(),
    }];
    let hint = LanHint::find(&hosts, &id.to_string(), Instant::now()).unwrap();
    let quiet: Sink = Arc::new(|_| {});
    tunnel::connect_prefer_lan(
        &client.store,
        id,
        "controller",
        connect_candidate(&id.to_string(), Some(hint)),
        async { anyhow::bail!("test LAN miss") },
        stream_proto::stream_transport_config(),
        &quiet,
    )
    .await
    .ok()
}

async fn wait_for_idle(hooks: &Hooks) {
    timeout(Duration::from_secs(2), async {
        while !matches!(*hooks.status.lock().unwrap(), HostStatus::Listening { .. }) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("host remained controlled");
}

async fn wait_for_controllers(hooks: &Hooks, count: usize) -> Vec<u64> {
    timeout(Duration::from_secs(3), async {
        loop {
            let ids: Vec<_> = hooks.status.lock().unwrap().sessions().iter().map(|c| c.id).collect();
            if ids.len() == count {
                return ids;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("unexpected number of controllers")
}

type Stream = (Tunnel, quinn::SendStream, stream_proto::ControlMessage);

/// 连上并发出 `Hello`，返回对方的第一条答复。
async fn open_as(client: &Hooks, id: iroh::EndpointId, addr: SocketAddr, role: &str) -> Option<Stream> {
    let tunnel = automatic_lan(client, id, addr).await?;
    let (mut tx, mut rx) = tunnel.conn.open_bi().await.ok()?;
    write_control(&mut tx, &hello(PROTOCOL_VERSION, role, vec![], false)).await.ok()?;
    let reply = read_control(&mut rx).await.ok()?;
    Some((tunnel, tx, reply))
}

#[tokio::test]
async fn several_controllers_share_one_host() {
    let host = Hooks::new(true);
    let lookup = MemoryLookup::new();
    let ep = signaling(&host, &lookup).await;
    let clients: Vec<_> = (0..=MAX_CONTROLLERS).map(|_| Hooks::new(false)).collect();
    let connected = signaling(&clients[0], &lookup).await;
    let observer = signaling(&clients[MAX_CONTROLLERS], &lookup).await;
    for (n, client) in clients.iter().enumerate() {
        host.store.add_device(&format!("device {n}"), client.store.secret_key().unwrap().public()).unwrap();
        client.store.add_device("host", ep.id()).unwrap();
    }
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let cancel = CancellationToken::new();
    let slots = Arc::new(Slots::new(test_lease(&host, "Several")));
    let service = serve(host.clone(), cancel.clone(), slots.clone(), Some(server), local_files(), |_| Arc::new(NoCapture));
    let scenario = async {
        wait_for_idle(&host).await;
        let probe = || tunnel::probe_presence(&observer, ep.id());
        let join = |n: usize| open_as(&clients[n], ep.id(), addr, "client");
        let mut live = Vec::new();
        for n in 0..MAX_CONTROLLERS {
            assert_eq!(probe().await, Responded(Available), "{n} connected");
            let stream = join(n).await.expect("host still has room");
            assert!(matches!(stream.2, ControlMessage::HostState { .. }));
            wait_for_controllers(&host, n + 1).await;
            live.push(stream);
        }
        // 满了：在线状态是忙碌，再来的在握手时就带原因拒绝；已经连着的不受影响
        assert_eq!(probe().await, Responded(Busy));
        // 已经连着的设备重连是顶掉自己，满了也接
        assert_eq!(tunnel::probe_presence(&connected, ep.id()).await, Responded(Available));
        assert!(slots.check(None).unwrap_err().contains("4 台"));
        assert!(join(MAX_CONTROLLERS).await.is_none());
        assert!(live.iter().all(|s| s.0.conn.close_reason().is_none()));

        // 同一台设备重连：顶掉自己的旧会话，不占新名额，别人不受影响
        let again = join(1).await.expect("the same device may replace its session");
        let ended = |why: Option<quinn::ConnectionError>| matches!(why,
            Some(quinn::ConnectionError::ApplicationClosed(ref c)) if stream_proto::host_ended_on_purpose(&c.reason));
        assert!(ended(Some(timeout(Duration::from_secs(2), live[1].0.conn.closed()).await.unwrap())));
        live[1] = again;
        let ids = wait_for_controllers(&host, MAX_CONTROLLERS).await;

        // 只断开其中一台，空出的名额马上能用
        slots.disconnect(Some(ids[0]), "disconnect");
        assert!(ended(Some(timeout(Duration::from_secs(2), live[0].0.conn.closed()).await.unwrap())));
        wait_for_controllers(&host, MAX_CONTROLLERS - 1).await;
        assert!(live[1..].iter().all(|s| s.0.conn.close_reason().is_none()));
        assert_eq!(probe().await, Responded(Available));

        // 有人在控制时不能测速
        let role = stream_proto::probe::PROBE_ROLE;
        assert!(open_as(&clients[MAX_CONTROLLERS], ep.id(), addr, role).await.is_none());
        wait_for_controllers(&host, MAX_CONTROLLERS - 1).await;

        // 停止被控时全部断开
        cancel.cancel();
        for s in &live[1..] {
            assert!(ended(Some(timeout(Duration::from_secs(2), s.0.conn.closed()).await.unwrap())));
        }
    };
    let (result, ()) = timeout(Duration::from_secs(24), async { tokio::join!(service, scenario) })
        .await
        .expect("host loop stalled");
    result.unwrap();
    assert!(slots.is_empty());
}

/// 取消配对：正在控制的那台马上断开且不能再连，别的设备不受影响。
#[tokio::test]
async fn unpairing_ends_only_that_controller() {
    let host = Hooks::new(true);
    let lookup = MemoryLookup::new();
    let ep = signaling(&host, &lookup).await;
    let clients = [Hooks::new(false), Hooks::new(false)];
    let key = |n: usize| clients[n].store.secret_key().unwrap().public();
    for (n, client) in clients.iter().enumerate() {
        host.store.add_device(&format!("device {n}"), key(n)).unwrap();
        client.store.add_device("host", ep.id()).unwrap();
    }
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let cancel = CancellationToken::new();
    let slots = Arc::new(Slots::new(test_lease(&host, "Unpair")));
    let service = serve(host.clone(), cancel.clone(), slots.clone(), Some(server), local_files(), |_| Arc::new(NoCapture));
    let scenario = async {
        wait_for_idle(&host).await;
        let removed = open_as(&clients[0], ep.id(), addr, "client").await.unwrap();
        let kept = open_as(&clients[1], ep.id(), addr, "client").await.unwrap();
        wait_for_controllers(&host, 2).await;

        // 列表一时读不出来不算取消配对
        let list = host.store.dir().join("devices.json");
        let saved = std::fs::read(&list).unwrap();
        std::fs::write(&list, "{").unwrap();
        tokio::time::sleep(UNPAIR_CHECK * 2).await;
        assert!(removed.0.conn.close_reason().is_none() && kept.0.conn.close_reason().is_none());
        std::fs::write(&list, saved).unwrap();

        host.store.remove_devices(&[key(0)]).unwrap();
        let why = timeout(UNPAIR_CHECK * 3, removed.0.conn.closed()).await.expect("still connected after unpairing");
        // 带着“主动结束”的理由，对方不会自动重连
        assert!(matches!(why, quinn::ConnectionError::ApplicationClosed(ref c) if &c.reason[..] == b"host-ended:unpaired"), "{why:?}");
        wait_for_controllers(&host, 1).await;
        assert!(kept.0.conn.close_reason().is_none());
        assert!(open_as(&clients[0], ep.id(), addr, "client").await.is_none());
        cancel.cancel();
    };
    let (result, ()) = timeout(Duration::from_secs(24), async { tokio::join!(service, scenario) })
        .await
        .expect("host loop stalled");
    result.unwrap();
    assert!(slots.is_empty());
}

#[tokio::test]
async fn real_host_releases_its_lease_and_accepts_the_next_device() {
    let host = Hooks::new(true);
    let first = Hooks::new(false);
    let second = Hooks::new(false);
    let lookup = MemoryLookup::new();
    let ep = signaling(&host, &lookup).await;
    let observer = signaling(&second, &lookup).await;
    for (name, client) in [("one", &first), ("two", &second)] {
        host.store
            .add_device(name, client.store.secret_key().unwrap().public())
            .unwrap();
        client.store.add_device("host", ep.id()).unwrap();
    }
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let cancel = CancellationToken::new();
    let lease = test_lease(&host, "Recovery");
    let slots = Arc::new(Slots::new(lease.clone()));
    let service = serve(
        host.clone(),
        cancel.clone(),
        slots.clone(),
        Some(server),
        local_files(),
        |_| Arc::new(NoCapture),
    );
    let scenario = async {
        wait_for_idle(&host).await;
        let probe = || tunnel::probe_presence(&observer, ep.id());
        assert_eq!(probe().await, Responded(Available));
        // 本机另一个被控端：有人在控制不影响这边，在测速时这边不接
        let busy = || SessionLease::test(&lease).is_err();
        let other_host = SessionLease::session(&lease).unwrap();
        assert_eq!(probe().await, Responded(Available));
        drop(other_host);
        let other_host = SessionLease::test(&lease).unwrap();
        assert_eq!(probe().await, Responded(Testing));
        drop(other_host);

        let silent = automatic_lan(&first, ep.id(), addr).await.unwrap();
        let (mut tx, mut rx) = silent.conn.open_bi().await.unwrap();
        write_control(&mut tx, &hello(PROTOCOL_VERSION, "client", vec![], false))
            .await
            .unwrap();
        assert!(matches!(
            read_control(&mut rx).await.unwrap(),
            ControlMessage::HostState { .. }
        ));
        assert!(busy());
        assert!(!slots.is_empty() && !slots.testing());
        wait_for_controllers(&host, 1).await;
        assert_eq!(probe().await, Responded(Available));
        // No app heartbeat, but keep the controller, streams and QUIC keepalive alive.
        let lost = timeout(Duration::from_secs(13), silent.conn.closed()).await.unwrap();
        assert!(matches!(lost, quinn::ConnectionError::ApplicationClosed(ref close)
            if close.reason.as_ref() == b"heartbeat timeout"));
        wait_for_idle(&host).await;
        assert!(!busy());
        assert!(slots.is_empty());
        assert_eq!(probe().await, Responded(Available));

        let next = automatic_lan(&second, ep.id(), addr).await.unwrap();
        let (mut tx2, mut rx2) = next.conn.open_bi().await.unwrap();
        write_control(&mut tx2, &hello(PROTOCOL_VERSION, "client", vec![], false))
            .await
            .unwrap();
        assert!(matches!(
            read_control(&mut rx2).await.unwrap(),
            ControlMessage::HostState { .. }
        ));
        tx2.finish().unwrap();
        wait_for_idle(&host).await;
        assert!(!busy());

        let test = automatic_lan(&second, ep.id(), addr).await.unwrap();
        let (mut tx3, mut rx3) = test.conn.open_bi().await.unwrap();
        write_control(
            &mut tx3,
            &hello(PROTOCOL_VERSION, stream_proto::probe::PROBE_ROLE, vec![], false),
        )
        .await
        .unwrap();
        assert!(matches!(
            read_control(&mut rx3).await.unwrap(),
            ControlMessage::ProbeReady { .. }
        ));
        assert_eq!(probe().await, Responded(Testing));
        tx3.finish().unwrap();
        wait_for_idle(&host).await;
        assert_eq!(probe().await, Responded(Available));
        assert_eq!(host.prompts.load(Ordering::Relaxed), 0);
        cancel.cancel();
    };
    let (result, ()) = timeout(Duration::from_secs(24), async { tokio::join!(service, scenario) })
        .await
        .expect("host loop stalled");
    result.unwrap();
}

#[tokio::test]
async fn stale_or_false_lan_hint_never_prompts_or_admits_a_different_identity() {
    for (paired, wrong_host) in [(false, false), (true, true)] {
        let host = Hooks::new(false);
        let client = Hooks::new(false);
        let expected = if wrong_host {
            iroh::SecretKey::generate().public()
        } else {
            host.store.secret_key().unwrap().public()
        };
        client.store.add_device("expected", expected).unwrap();
        if paired {
            host.store
                .add_device("client", client.store.secret_key().unwrap().public())
                .unwrap();
        }
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let slots = Arc::new(Slots::new(test_lease(&host, "Stale")));
        let serve = async {
            let inc = server.accept().await.unwrap();
            admit_lan(host.clone(), slots, file_host(&host), Arc::new(Semaphore::new(1)), inc).await
        };
        let controller = automatic_lan(&client, expected, server.local_addr());
        let (accepted, attempt) = timeout(Duration::from_secs(3), async { tokio::join!(serve, controller) })
            .await
            .unwrap();
        assert!(accepted.is_none() && attempt.is_none());
        assert_eq!(host.prompts.load(Ordering::Relaxed), 0);
    }
}
