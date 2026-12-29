//! 串流隧道的端到端测试：同一台机器上用两个数据目录模拟两台设备。
//!
//! 联网的几条默认不跑，需要能访问信令服务器和 STUN 服务器，用 `-- --ignored` 运行；
//! 环境里设了 HTTP 代理时请先去掉（`http_proxy` 等）。

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use peerlink::{
    Event, EndpointId, Sink, Store, pair,
    punch::{PunchReport, Tunnel},
    tunnel::{self, Availability, Listener},
};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ggyc-tunnel-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn recorder() -> (Sink, Arc<Mutex<Vec<Event>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink: Sink = {
        let events = events.clone();
        Arc::new(move |event| events.lock().unwrap().push(event))
    };
    (sink, events)
}

fn transport() -> Arc<quinn::TransportConfig> {
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_millis(500)));
    Arc::new(transport)
}

/// 和被控端主循环一样：接听，对串流请求打洞。
async fn accept(endpoint: tunnel::Endpoint, store: Store, sink: Sink) -> (peerlink::Device, Tunnel, PunchReport) {
    let mut listener = Listener::new(endpoint, store, sink);
    loop {
        let request = listener.next(|_| Availability::Available).await.unwrap();
        if let Some(done) = request.establish(transport()).await {
            return done;
        }
    }
}

/// 按正式的连接入口去连（局域网这条路直接失败）。
async fn connect(endpoint: &tunnel::Endpoint, store: &Store, id: EndpointId, sink: &Sink) -> Result<(Tunnel, PunchReport)> {
    let (tunnel, report) = tunnel::connect_prefer_lan_report(
        store, id, "controller", async { anyhow::bail!("LAN unavailable") },
        async { Ok(endpoint.clone()) }, transport(), sink,
    )
    .await?;
    Ok((tunnel, report.expect("走信令打洞应当有诊断信息")))
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要访问外网的信令和 STUN 服务器"]
async fn paired_devices_get_a_direct_tunnel_and_strangers_are_rejected() {
    let host_store = Store::at(scratch("host")).unwrap();
    let client_store = Store::at(scratch("client")).unwrap();
    let stranger_store = Store::at(scratch("stranger")).unwrap();

    // ---- 配对：主机显示配对码，控制端输入 ----
    let (pair_sink, pair_events) = recorder();
    let listening = tokio::spawn({
        let store = host_store.clone();
        async move { pair::listen(&store, None, "test-host", &pair_sink).await }
    });
    let code = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let found = pair_events.lock().unwrap().iter().find_map(|e| match e {
                Event::PairCode { code, .. } => Some(code.clone()),
                _ => None,
            });
            if let Some(code) = found {
                return code;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("30 秒内没有生成配对码");
    let saved_host = pair::join(&client_store, None, &code, "test-client").await.unwrap();
    assert_eq!(saved_host, "test-host");
    assert_eq!(listening.await.unwrap().unwrap(), "test-client");
    for store in [&host_store, &client_store] {
        assert_eq!(store.devices().unwrap()[0].platform, peerlink::Platform::current());
    }

    // ---- 主机上线等待 ----
    let host_ep = tunnel::bind_host(&host_store).await.unwrap();
    let (host_sink, host_events) = recorder();
    let accepting = tokio::spawn(accept(host_ep.clone(), host_store.clone(), host_sink));
    tokio::time::timeout(Duration::from_secs(15), host_ep.online()).await.expect("主机没能上线");

    // ---- 没配对过的设备被拒绝 ----
    // 让陌生设备"认识"主机（否则它查不到主机），但主机的设备列表里没有它
    let host_id = client_store.find("test-host").unwrap().id;
    stranger_store.add_device("test-host", host_id).unwrap();
    let stranger_ep = tunnel::bind_client(&stranger_store).await.unwrap();
    let (quiet, _) = recorder();
    let Err(err) = connect(&stranger_ep, &stranger_store, host_id, &quiet).await else {
        panic!("未配对的设备不应该连得上");
    };
    assert!(format!("{err:#}").contains("重新配对"), "错误信息应说明没有配对: {err:#}");
    stranger_ep.close().await;

    // ---- 已配对的设备打通直连 ----
    let client_ep = tunnel::bind_client(&client_store).await.unwrap();
    let (client_tunnel, report) = connect(&client_ep, &client_store, host_id, &quiet)
        .await
        .unwrap_or_else(|err| panic!("建立隧道失败: {err:#}"));
    let (host_device, host_tunnel, host_report) = accepting.await.unwrap();
    assert_eq!(host_device.name, "test-client");

    // 诊断信息：成功时也有双方的地址和各阶段耗时
    for r in [&report, &host_report] {
        assert!(r.error.is_none());
        assert!(r.mine.is_some() && r.peer.is_some());
        assert!(r.stun_ms.is_some() && r.signal_ms.is_some() && r.connect_ms.is_some());
        assert!(r.to_string().contains("punch succeeded"), "{r}");
    }
    // 同一台机器：必然走局域网地址
    assert!(report.try_lan && host_report.try_lan);
    assert!(client_tunnel.peer_addr().is_ipv4(), "{}", client_tunnel.peer_addr());

    // ---- 隧道上数据报和流都能用，且两个方向都能开流 ----
    client_tunnel.conn.send_datagram(bytes_of(b"ping")).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), host_tunnel.conn.read_datagram())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got[..], b"ping");

    let (mut tx, _rx) = client_tunnel.conn.open_bi().await.unwrap();
    tx.write_all(b"hello").await.unwrap();
    tx.finish().unwrap();
    let (_htx, mut hrx) =
        tokio::time::timeout(Duration::from_secs(5), host_tunnel.conn.accept_bi()).await.unwrap().unwrap();
    assert_eq!(hrx.read_to_end(64).await.unwrap(), b"hello");

    // 主机报告过：拒绝了陌生设备，随后和已配对设备建立了直连
    let events = host_events.lock().unwrap().clone();
    assert!(events.iter().any(|e| matches!(e, Event::Unpaired { .. })));
    assert!(events.iter().any(|e| matches!(e, Event::Connected { device, .. } if device == "test-client")));

    client_tunnel.close().await;
    drop(host_tunnel);
    client_ep.close().await;
    host_ep.close().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要访问外网的信令和 STUN 服务器"]
async fn one_shared_endpoint_keeps_two_device_tunnels_independent() {
    let root = scratch("multi");
    let client = Store::at(root.join("client")).unwrap();
    let a = Store::at(root.join("a")).unwrap();
    let b = Store::at(root.join("b")).unwrap();
    for (name, host) in [("a", &a), ("b", &b)] {
        client.add_device(name, host.secret_key().unwrap().public()).unwrap();
        host.add_device("client", client.secret_key().unwrap().public()).unwrap();
    }
    let shared = tunnel::bind_shared(&client).await.unwrap();
    let ep_a = tunnel::bind_host(&a).await.unwrap();
    let ep_b = tunnel::bind_host(&b).await.unwrap();
    let (sink, _) = recorder();
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(ep_a.online(), ep_b.online());
        let (ca, cb, ha, hb) = tokio::join!(
            // An unresponsive LAN candidate must fall back to the authenticated
            // tunnel without waiting on or closing the other device's session.
            tunnel::connect_prefer_lan(
                &client, ep_a.id(), "client", std::future::pending(),
                async { Ok(shared.clone()) }, transport(), &sink,
            ),
            connect(&shared, &client, ep_b.id(), &sink),
            accept(ep_a.clone(), a.clone(), sink.clone()),
            accept(ep_b.clone(), b.clone(), sink.clone()),
        );
        let (ca, (cb, _)) = (ca.unwrap(), cb.unwrap());
        ca.conn.send_datagram(bytes_of(b"first")).unwrap();
        cb.conn.send_datagram(bytes_of(b"second")).unwrap();
        assert_eq!(&ha.1.conn.read_datagram().await.unwrap()[..], b"first");
        assert_eq!(&hb.1.conn.read_datagram().await.unwrap()[..], b"second");
        ca.close().await;
        drop(ha);
        assert!(!shared.is_closed());
        hb.1.conn.send_datagram(bytes_of(b"still here")).unwrap();
        assert_eq!(&cb.conn.read_datagram().await.unwrap()[..], b"still here");
        cb.close().await;
    }).await.unwrap();
    tokio::join!(shared.close(), ep_a.close(), ep_b.close());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "需要访问外网的信令和 STUN 服务器"]
async fn temporary_code_connects_without_pairing_after_approval() {
    let host_store = Store::at(scratch("temp-host")).unwrap();
    let client_store = Store::at(scratch("temp-client")).unwrap();
    let code = peerlink::code::ShortCode::generate();

    // 被控方：用临时连接码推出的身份上线。第一次拒绝，第二次允许。
    let asked = Arc::new(Mutex::new(Vec::<String>::new()));
    let approve: tunnel::Approver = {
        let asked = asked.clone();
        Arc::new(move |name| {
            let mut asked = asked.lock().unwrap();
            asked.push(name);
            let allow = asked.len() >= 2;
            Box::pin(async move { allow })
        })
    };
    let temp_ep = tunnel::bind_temp(&code).await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), temp_ep.online()).await.expect("临时身份没能上线");
    let (host_sink, _) = recorder();
    let accepting = tokio::spawn({
        let (ep, code) = (temp_ep.clone(), code.clone());
        async move {
            let attempts = tunnel::TempAttempts::new(code);
            tunnel::accept_temp_with_attempts(&ep, &attempts, &approve, transport(), &host_sink).await
        }
    });

    let client_ep = tunnel::bind_client(&client_store).await.unwrap();
    let (quiet, _) = recorder();

    // 码不对：找不到对方（推出的是另一个临时身份）
    let wrong = if code.as_str().starts_with('0') { "1" } else { "0" }.to_string() + &code.as_str()[1..];
    let Err(err) = tunnel::connect_temp(&client_ep, &wrong, "test-client", transport(), &quiet).await else {
        panic!("错误的临时连接码不应该连得上");
    };
    assert!(format!("{err:#}").contains("找不到"), "{err:#}");

    // 被控方拒绝
    let Err(err) = tunnel::connect_temp(&client_ep, &code.display(), "test-client", transport(), &quiet).await else {
        panic!("被拒绝时不应该连得上");
    };
    assert!(format!("{err:#}").contains("拒绝"), "{err:#}");

    // 被控方允许：打通直连，输入时大小写和短横线随意
    let input = code.as_str().to_lowercase();
    let (client_tunnel, _) = tunnel::connect_temp(&client_ep, &input, "test-client", transport(), &quiet)
        .await
        .unwrap_or_else(|err| panic!("临时连接失败: {err:#}"));
    let (peer, host_tunnel, _) = accepting.await.unwrap().unwrap();
    assert_eq!(peer.name, "test-client");
    assert_eq!(peer.id, client_ep.id());
    assert_eq!(asked.lock().unwrap().as_slice(), ["test-client", "test-client"]);

    client_tunnel.conn.send_datagram(bytes_of(b"temp")).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), host_tunnel.conn.read_datagram())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got[..], b"temp");

    // 双方都没有把对方存进设备列表
    assert!(host_store.devices().unwrap().is_empty());
    assert!(client_store.devices().unwrap().is_empty());

    client_tunnel.close().await;
    drop(host_tunnel);
    client_ep.close().await;
    temp_ep.close().await;
    let _ = host_store;
}

#[test]
fn failure_report_states_facts_without_advice() {
    let report = PunchReport {
        stage: "punch",
        error: Some("已向对方开门，但 15 秒内没有收到对方的连接".into()),
        i_open: Some(true),
        try_public: true,
        stun_ms: Some(120),
        signal_ms: Some(80),
        connect_ms: Some(15000),
        ..Default::default()
    };
    let text = report.to_string();
    assert!(text.contains("failed at stage \"punch\""));
    assert!(text.contains("local opens, peer dials"));
    assert!(text.contains("STUN 120 ms"));
    assert!(text.contains("punch 15000 ms"));
    // 需求：只给诊断信息，不给操作建议
    for word in ["suggest", "please", "should", "建议", "请", "可以"] {
        assert!(!text.contains(word), "诊断信息里不应出现「{word}」: {text}");
    }
}

fn bytes_of(data: &'static [u8]) -> bytes::Bytes {
    bytes::Bytes::from_static(data)
}
