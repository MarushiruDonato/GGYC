//! Real authenticated iroh handshakes. No public relay, DNS or paired user data.
use iroh::{Endpoint, EndpointAddr, address_lookup::memory::MemoryLookup, endpoint::presets};
use peerlink::{
    Event, Platform, Sink, Store,
    tunnel::{
        self, ALPN_PING, ALPN_PRESENCE, ALPN_PRESENCE_FEATURES, ALPN_PRESENCE_INFO, ALPN_STREAM, Availability::*, Listener, PeerInfo, ProbeResult::*,
        probe_device, probe_presence,
    },
};
use std::{sync::Arc, time::Duration};
use tokio::time::timeout;

const HOST: &[&[u8]] = &[ALPN_STREAM, ALPN_PRESENCE_FEATURES, ALPN_PRESENCE_INFO, ALPN_PRESENCE, ALPN_PING];
/// 会报告系统、还不能传文件的被控端（0.1.3）
const NO_FILES_HOST: &[&[u8]] = &[ALPN_STREAM, ALPN_PRESENCE_INFO, ALPN_PRESENCE, ALPN_PING];
/// 还不会报告系统的旧版被控端
const OLD_HOST: &[&[u8]] = &[ALPN_STREAM, ALPN_PRESENCE, ALPN_PING];

async fn local(lookup: &MemoryLookup, protocols: &[&[u8]]) -> Endpoint {
    let ep = Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .address_lookup(lookup.clone())
        .alpns(protocols.iter().map(|p| p.to_vec()).collect())
        .bind()
        .await
        .unwrap();
    lookup.add_endpoint_info(EndpointAddr::new(ep.id()).with_ip_addr(ep.bound_sockets()[0]));
    ep
}

struct Devices(Store);

impl Devices {
    fn for_endpoint(ep: &Endpoint) -> Self {
        let dir = std::env::temp_dir().join(format!("ggyc-presence-{}", ep.id()));
        Self(Store::at(dir).unwrap())
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.dir());
    }
}

/// 按正式的连接入口去连（局域网这条路直接失败），返回错误。
async fn dial(endpoint: &Endpoint, store: &Store, id: iroh::EndpointId, sink: &Sink) -> anyhow::Error {
    let connect = tunnel::connect_prefer_lan(
        store, id, "controller", async { anyhow::bail!("LAN unavailable") },
        async { Ok(endpoint.clone()) }, Arc::default(), sink,
    );
    connect.await.err().expect("不该连上")
}

#[tokio::test]
async fn presence_is_authenticated_and_survives_repeated_accept_cancellation() {
    let lookup = MemoryLookup::new();
    let host = local(&lookup, HOST).await;
    let paired = local(&lookup, &[]).await;
    let stranger = local(&lookup, &[]).await;
    let devices = Devices::for_endpoint(&host);
    devices.0.add_device("paired", paired.id()).unwrap();
    let mut listener = Listener::new(host.clone(), devices.0.clone(), Arc::new(|_| {}));
    assert!(!tunnel::signaling_online(&paired));
    for state in [Available, Busy, Testing, Available] {
        let clients = async {
            let (good, bad) = tokio::join!(probe_presence(&paired, host.id()), probe_presence(&stranger, host.id()));
            assert_eq!(good, Responded(state));
            assert_eq!(bad, NotPaired);
        };
        tokio::select! {
            result = timeout(Duration::from_secs(3), clients) => result.unwrap(),
            _ = async {
                loop {
                    tokio::select! {
                        _ = listener.next(|_| state) => panic!("pings must never initiate a punch"),
                        _ = tokio::time::sleep(Duration::from_millis(1)) => {}
                    }
                }
            } => unreachable!(),
        }
    }
}

#[tokio::test]
async fn explicit_removal_is_distinct_from_unknown_and_repair_supersedes_it() {
    let lookup = MemoryLookup::new();
    let host = local(&lookup, HOST).await;
    let client = local(&lookup, &[]).await;
    let service = local(&lookup, &[]).await;
    let stranger = local(&lookup, &[]).await;
    let saved = Devices::for_endpoint(&host);
    let remote = Devices::for_endpoint(&client);
    remote.0.add_device("host", host.id()).unwrap();
    let quiet: Sink = Arc::new(|_| {});
    let mut listener = Listener::new(host.clone(), saved.0.clone(), quiet.clone());
    let test = async {
        let pair = || saved.0.add_paired("pc", service.id(), Some(client.id()), None).unwrap();
        assert_eq!(probe_presence(&client, host.id()).await, NotPaired);
        pair();
        assert_eq!(probe_presence(&client, host.id()).await, Responded(Available));
        assert_eq!(saved.0.remove_devices(&[service.id()]).unwrap(), 1);
        assert!(saved.0.has_revocations().unwrap());
        for ep in [&client, &service] {
            assert_eq!(probe_presence(ep, host.id()).await, Revoked);
        }
        assert_eq!(probe_presence(&stranger, host.id()).await, NotPaired);
        let old = client.connect(host.id(), ALPN_PING).await.unwrap();
        assert!(
            matches!(old.closed().await, iroh::endpoint::ConnectionError::ApplicationClosed(close)
            if close.error_code.into_inner() == 1 && close.reason.as_ref() == b"not paired")
        );
        let err = dial(&client, &remote.0, host.id(), &quiet).await;
        assert!(format!("{err:#}").contains("对方已取消"), "{err:#}");
        // The caller's local pairing and name survive the remote removal.
        assert_eq!(remote.0.paired_host(host.id()).unwrap().name, "host");
        pair();
        assert_eq!(probe_presence(&client, host.id()).await, Responded(Available));
        // A storage failure is never evidence of revocation.
        std::fs::write(saved.0.dir().join("revocations.json"), b"invalid").unwrap();
        assert_eq!(probe_presence(&client, host.id()).await, Unknown);
    };
    tokio::select! {
        result = timeout(Duration::from_secs(6), test) => result.unwrap(),
        _ = listener.next(|_| Available) => panic!("revoked connection reached stream admission"),
    }
}

#[tokio::test]
async fn controller_only_endpoint_answers_removal_without_accepting_media() {
    let lookup = MemoryLookup::new();
    let phone = local(&lookup, &[ALPN_PRESENCE]).await;
    let pc = local(&lookup, &[]).await;
    let saved = Devices::for_endpoint(&phone);
    saved.0.add_device("pc", pc.id()).unwrap();
    let mut listener = Listener::new(phone.clone(), saved.0.clone(), Arc::new(|_| {}));
    let test = async {
        assert_eq!(probe_presence(&pc, phone.id()).await, Responded(ControllerOnly));
        assert!(pc.connect(phone.id(), ALPN_STREAM).await.is_err());
        assert_eq!(saved.0.remove_devices(&[pc.id()]).unwrap(), 1);
        assert!(saved.0.devices().unwrap().is_empty());
        assert_eq!(probe_presence(&pc, phone.id()).await, Revoked);
        saved.0.add_device("pc", pc.id()).unwrap();
        assert_eq!(probe_presence(&pc, phone.id()).await, Responded(ControllerOnly));
    };
    tokio::select! {
        result = timeout(Duration::from_secs(4), test) => result.unwrap(),
        _ = listener.next(|_| ControllerOnly) => panic!("controller received a stream"),
    }
}

#[tokio::test]
async fn only_paired_devices_learn_the_platform_and_old_hosts_still_answer() {
    let lookup = MemoryLookup::new();
    let client = local(&lookup, &[]).await;
    let stranger = local(&lookup, &[]).await;
    let platform = Platform::current();
    // 旧版手机不报告系统，“仅主控”本身就说明是安卓
    let files_supported = cfg!(any(target_os = "windows", target_os = "macos"));
    let cases = [
        (HOST, Available, platform, files_supported),
        (HOST, Busy, platform, files_supported),
        (NO_FILES_HOST, Available, platform, false),
        (OLD_HOST, Available, None, false),
        (OLD_HOST, Busy, None, false),
        (&[ALPN_PRESENCE][..], ControllerOnly, Some(Platform::Android), false),
    ];
    for (protocols, state, platform, files) in cases {
        let host = local(&lookup, protocols).await;
        let saved = Devices::for_endpoint(&host);
        saved.0.add_device("pc", client.id()).unwrap();
        let mut listener = Listener::new(host.clone(), saved.0.clone(), Arc::new(|_| {}));
        let test = async {
            assert_eq!(probe_device(&client, host.id()).await, (Responded(state), PeerInfo { platform, files: Some(files) }));
            assert_eq!(probe_device(&stranger, host.id()).await, (NotPaired, PeerInfo::default()));
            saved.0.remove_devices(&[client.id()]).unwrap();
            assert_eq!(probe_device(&client, host.id()).await, (Revoked, PeerInfo::default()));
        };
        tokio::select! {
            result = timeout(Duration::from_secs(4), test) => result.unwrap(),
            _ = listener.next(|_| state) => panic!("probe reached stream admission"),
        }
    }
}

#[tokio::test]
async fn old_pong_stream_only_and_incomplete_handshake_are_distinct() {
    let lookup = MemoryLookup::new();
    let client = local(&lookup, &[]).await;
    let old = local(&lookup, &[ALPN_PING]).await;
    let stream_only = local(&lookup, &[ALPN_STREAM]).await;
    let serve = async {
        let conn = old.accept().await.unwrap().await.unwrap();
        assert_eq!(conn.alpn(), ALPN_PING);
        conn.close(0u32.into(), b"pong");
        assert!(stream_only.accept().await.unwrap().await.is_err());
        let silent = old.accept().await.unwrap().await.unwrap();
        let _ = silent.closed().await;
    };
    let test = async {
        assert_eq!(probe_presence(&client, old.id()).await, Responded(Available));
        assert_eq!(probe_presence(&client, stream_only.id()).await, Unsupported);
        // A successful TLS handshake alone is not an answer. Local endpoints
        // with no home relay must not infer that the peer is offline.
        assert_eq!(probe_presence(&client, old.id()).await, LocalUnavailable);
    };
    timeout(Duration::from_secs(10), async { tokio::join!(serve, test) })
        .await
        .unwrap();
}

#[tokio::test]
async fn delayed_authenticated_pong_counts_even_after_the_old_four_second_deadline() {
    let lookup = MemoryLookup::new();
    let client = local(&lookup, &[]).await;
    let host = local(&lookup, HOST).await;
    let serve = async {
        let conn = host.accept().await.unwrap().await.unwrap();
        assert_eq!(conn.alpn(), ALPN_PRESENCE_FEATURES);
        tokio::time::sleep(Duration::from_millis(4500)).await;
        conn.close(0u32.into(), b"pong");
    };
    let (_, reply) = timeout(Duration::from_secs(8), async {
        tokio::join!(serve, probe_presence(&client, host.id()))
    })
    .await
    .unwrap();
    assert_eq!(reply, Responded(Available));
}

#[tokio::test]
async fn automatic_routing_requires_an_unchanged_host_pairing() {
    let lookup = MemoryLookup::new();
    let client = local(&lookup, &[]).await;
    let host = local(&lookup, HOST).await;
    let other = local(&lookup, HOST).await;
    let devices = Devices::for_endpoint(&client);
    let quiet: Sink = Arc::new(|_| {});
    // Even a display name equal to the complete ID, or a matching controller
    // identity on a different device, is not a valid host pairing.
    devices
        .0
        .add_paired(&host.id().to_string(), other.id(), Some(host.id()), None)
        .unwrap();
    let attempt = tunnel::connect_prefer_lan(
        &devices.0,
        host.id(),
        "client",
        async { panic!("must not try LAN without a paired host") },
        async { panic!("must not try signaling without a paired host") },
        Arc::default(),
        &quiet,
    )
    .await;
    assert!(attempt.is_err());
    devices.0.add_device("host", host.id()).unwrap();
    let result = tunnel::connect_prefer_lan(
        &devices.0,
        host.id(),
        "client",
        async { anyhow::bail!("LAN unavailable") },
        async {
            devices.0.remove_devices(&[host.id()])?;
            devices.0.add_device("same ID paired again", host.id())?;
            Ok(client.clone())
        },
        Arc::default(),
        &quiet,
    )
    .await;
    let err = result.err().unwrap();
    assert!(err.to_string().contains("重新配对"), "{err:#}");
}

#[tokio::test]
async fn a_stalled_stream_does_not_block_presence_or_a_busy_rejection() {
    let lookup = MemoryLookup::new();
    let host = local(&lookup, HOST).await;
    let first = local(&lookup, &[]).await;
    let other = local(&lookup, &[]).await;
    let devices = Devices::for_endpoint(&host);
    devices.0.add_device("first", first.id()).unwrap();
    devices.0.add_device("other", other.id()).unwrap();
    let remote = Devices::for_endpoint(&other);
    remote.0.add_device("host", host.id()).unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sink: Sink = Arc::new(move |ev| {
        let _ = tx.send(ev);
    });
    let quiet: Sink = Arc::new(|_| {});
    // 和被控端主循环一样：打洞期间接着接听，答复“忙”
    let mut listener = Listener::new(host.clone(), devices.0.clone(), sink);
    let serve = async {
        let request = listener.next(|_| Available).await.unwrap();
        let establishing = request.establish(Arc::default());
        tokio::pin!(establishing);
        loop {
            tokio::select! {
                done = &mut establishing => break assert!(done.is_none()),
                other = listener.next(|_| Busy) => other.unwrap().refuse("not streaming"),
            }
        }
        listener.next(|_| Available).await
    };
    let verify = async {
        let stalled = first.connect(host.id(), ALPN_STREAM).await.unwrap();
        assert!(matches!(rx.recv().await, Some(Event::Punching)));
        assert_eq!(probe_presence(&other, host.id()).await, Responded(Busy));
        let err = dial(&other, &remote.0, host.id(), &quiet).await;
        assert!(format!("{err:#}").contains("请稍后再试"), "{err:#}");
        stalled.close(0u32.into(), b"cancel");
        assert!(matches!(rx.recv().await, Some(Event::TunnelFailed { .. })));
        assert_eq!(probe_presence(&other, host.id()).await, Responded(Available));
    };
    tokio::select! {
        _ = serve => panic!("no actual media tunnel requested"),
        result = timeout(Duration::from_secs(4), verify) => result.unwrap(),
    }
}
