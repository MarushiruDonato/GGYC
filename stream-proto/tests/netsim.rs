//! 模拟网络接在真实 QUIC 连接上的表现。

use std::time::{Duration, Instant};

use stream_proto::netsim::{NetworkSim, SimHandle};

async fn pair() -> (stream_proto::LanServer, quinn::Endpoint, quinn::Connection, quinn::Connection) {
    let server = stream_proto::LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let (client, host) = tokio::join!(stream_proto::connect_lan(addr), async { server.accept().await.unwrap().await.unwrap() });
    let (endpoint, conn) = client.unwrap();
    (server, endpoint, conn, host)
}

/// 发一个数据报、等对方原样送回，返回用了多久。
async fn echo(conn: &quinn::Connection, host: &quinn::Connection) -> Duration {
    let at = Instant::now();
    conn.send_datagram(bytes::Bytes::from_static(b"ping")).unwrap();
    host.send_datagram(host.read_datagram().await.unwrap()).unwrap();
    conn.read_datagram().await.unwrap();
    at.elapsed()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_real_connection_feels_the_delay_both_ways_until_it_is_turned_off() {
    let (_server, endpoint, conn, host) = pair().await;
    assert!(echo(&conn, &host).await < Duration::from_millis(40));
    let mut sim = SimHandle::with_seed(&endpoint, conn.remote_address(), NetworkSim::default().with_delay(200), 1);
    let slow = echo(&conn, &host).await;
    assert!((Duration::from_millis(140)..Duration::from_millis(400)).contains(&slow), "{slow:?}");
    sim.set(NetworkSim::default());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(echo(&conn, &host).await < Duration::from_millis(40));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_limited_connection_still_carries_streams_intact() {
    let (_server, endpoint, conn, host) = pair().await;
    let sim = SimHandle::with_seed(
        &endpoint, conn.remote_address(),
        NetworkSim { limit_kbps: Some(20_000), ..NetworkSim::default().with_loss(30).with_delay(20) },
        2,
    );
    let payload: Vec<u8> = (0..400_000u32).map(|i| (i * 7) as u8).collect();
    let sent = payload.clone();
    let sending = tokio::spawn(async move {
        let mut s = host.open_uni().await.unwrap();
        s.write_all(&sent).await.unwrap();
        s.finish().unwrap();
        host.closed().await;
    });
    let mut stream = conn.accept_uni().await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(1_000_000)).await.unwrap().unwrap();
    assert!(got == payload, "内容要完整");
    assert!(sim.dropped() > 0);
    conn.close(0u32.into(), b"");
    sending.await.unwrap();
}

/// 连接建好以后线路才变远，速度也要能跟上：窗口不能一直按原来的往返时间算。
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_becomes_longer_still_reaches_full_speed() {
    let (_server, endpoint, conn, host) = pair().await;
    echo(&conn, &host).await;
    let _sim = SimHandle::with_seed(&endpoint, conn.remote_address(), NetworkSim::default().with_delay(100), 3);
    let sending = tokio::spawn(async move {
        let mut s = host.open_uni().await.unwrap();
        let block = vec![7u8; 64 * 1024];
        while s.write_all(&block).await.is_ok() {}
    });
    let mut stream = conn.accept_uni().await.unwrap();
    let mut buf = vec![0u8; 64 * 1024];
    let started = Instant::now();
    let mut late = 0usize;
    while started.elapsed() < Duration::from_secs(6) {
        let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf)).await.unwrap().unwrap().unwrap();
        if started.elapsed() > Duration::from_secs(4) { late += n; }
    }
    conn.close(0u32.into(), b"");
    sending.await.unwrap();
    let mbps = late as f64 * 8.0 / 2.0 / 1e6;
    println!("{mbps:.0} Mbps");
    assert!(mbps > 30.0, "{mbps:.1} Mbps");
}

/// 两条连接到同一台主机、各用各的套接字：只模拟其中一条。
#[tokio::test(flavor = "multi_thread")]
async fn simulating_one_connection_leaves_others_to_the_same_host_alone() {
    let server = stream_proto::LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let connect = || async {
        let (client, host) = tokio::join!(stream_proto::connect_lan(addr), async { server.accept().await.unwrap().await.unwrap() });
        let (endpoint, conn) = client.unwrap();
        (endpoint, conn, host)
    };
    let (endpoint, stream, stream_host) = connect().await;
    let (_other, files, files_host) = connect().await;
    let sim = SimHandle::with_seed(&endpoint, stream.remote_address(), NetworkSim::default().with_delay(200), 1);
    for _ in 0..3 {
        assert!(echo(&stream, &stream_host).await > Duration::from_millis(140));
        let other = echo(&files, &files_host).await;
        assert!(other < Duration::from_millis(40), "另一条连接也变慢了：{other:?}");
    }
    drop(sim);
}
