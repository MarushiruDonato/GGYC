use super::*;
use iroh::{Endpoint, EndpointAddr, address_lookup::memory::MemoryLookup, endpoint::presets};
use peerlink::tunnel::{self, Availability::*, ProbeResult::Responded};
use stream_host::{CaptureConfig, PipelineEvent, VideoPipeline, VideoPipelineFactory};
use stream_proto::{
    discovery::{FoundHost, LanHint, connect_candidate},
    read_control,
};
use tokio::time::timeout;

struct NoCapture;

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

async fn signaling(hooks: &Hooks, lookup: &MemoryLookup) -> Endpoint {
    let ep = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .secret_key(hooks.store.secret_key().unwrap())
        .address_lookup(lookup.clone())
        .alpns(vec![
            tunnel::ALPN_STREAM.to_vec(),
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
    }];
    let hint = LanHint::find(&hosts, &id.to_string(), Instant::now()).unwrap();
    let quiet: Sink = Arc::new(|_| {});
    tunnel::connect_prefer_lan(
        &client.store,
        id,
        "controller",
        connect_candidate(&id.to_string(), Some(hint)),
        async { anyhow::bail!("test LAN miss") },
        stream_transport_config(),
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
    let disconnect = Arc::new(Mutex::new(None));
    let lease = format!(r"Local\GGYC.Recovery.{}", std::process::id());
    let service = serve(
        host.clone(),
        cancel.clone(),
        disconnect.clone(),
        Some(server),
        |_| Arc::new(NoCapture),
        &lease,
    );
    let scenario = async {
        wait_for_idle(&host).await;
        let probe = || tunnel::probe_presence(&observer, ep.id());
        assert_eq!(probe().await, Responded(Available));
        // Simulate the second, legacy host sharing the machine-wide exclusion.
        #[cfg(target_os = "windows")]
        let other_host = SessionLease::named(&lease).unwrap();
        #[cfg(target_os = "macos")]
        let other_host = SessionLease::lock(host.store.dir().join(&lease)).unwrap();
        #[cfg(target_os = "windows")]
        let busy = || SessionLease::exists(&lease);
        #[cfg(target_os = "macos")]
        let busy = || SessionLease::busy(&host.store.dir().join(&lease));
        assert_eq!(probe().await, Responded(Busy));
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
        assert!(disconnect.lock().unwrap().is_some());
        assert!(matches!(
            *host.status.lock().unwrap(),
            HostStatus::Controlled { is_probe: false, .. }
        ));
        assert_eq!(probe().await, Responded(Busy));
        // No app heartbeat, but keep the controller, streams and QUIC keepalive alive.
        let lost = timeout(Duration::from_secs(13), silent.conn.closed()).await.unwrap();
        assert!(matches!(lost, quinn::ConnectionError::ApplicationClosed(ref close)
            if close.reason.as_ref() == b"heartbeat timeout"));
        wait_for_idle(&host).await;
        assert!(!busy());
        assert!(disconnect.lock().unwrap().is_none());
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
        assert_eq!(probe().await, Responded(Busy));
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
        let serve = async {
            let inc = server.accept().await.unwrap();
            admit_lan(host.clone(), Arc::new(Semaphore::new(1)), inc).await
        };
        let controller = automatic_lan(&client, expected, server.local_addr());
        let (accepted, attempt) = timeout(Duration::from_secs(3), async { tokio::join!(serve, controller) })
            .await
            .unwrap();
        assert!(accepted.is_none() && attempt.is_none());
        assert_eq!(host.prompts.load(Ordering::Relaxed), 0);
    }
}
