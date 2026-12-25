//! 画面和文件抢同一条线路时的表现。两条 QUIC 连接经过一个模拟的瓶颈：限速、固定延迟、队列满了就丢。
//! 耗时模拟单独跑：`cargo test --release -p stream-proto --lib -- --ignored courtesy::tests:: --test-threads=1`。

use std::{
    collections::VecDeque,
    net::{SocketAddr, UdpSocket},
    sync::atomic::AtomicBool,
};

use super::*;
use crate::quic::{LanServer, connect_files_on, connect_lan};

#[derive(Clone, Copy)]
struct Link {
    mbps: f64,
    /// 单程延迟
    delay: Duration,
    /// 队列能装多久的数据
    queue: Duration,
    /// 单程抖动的平均值（毫秒），和传多少无关
    jitter: f64,
    /// 线路自己的丢包率
    noise: f64,
    /// 下行单独延迟一部分包，允许后面的包先到
    reorder: f64,
    /// 运营商常见的限速：超过就丢，不排队，延迟看不出变化。`queue` 是允许的突发
    policed: bool,
}

impl Link {
    fn new(mbps: f64, delay: u64, queue: u64) -> Self {
        Self {
            mbps,
            delay: Duration::from_millis(delay),
            queue: Duration::from_millis(queue),
            jitter: 0.0,
            noise: 0.0,
            reorder: 0.0,
            policed: false,
        }
    }

    fn policed(self) -> Self {
        Self { policed: true, ..self }
    }

    /// 无线或公网线路：延迟忽高忽低，偶尔丢包。
    fn shaky(self, jitter: f64, noise: f64) -> Self {
        Self { jitter, noise, ..self }
    }
}

struct Pipe {
    link: Link,
    packets: VecDeque<(Instant, Vec<u8>)>,
    busy_until: Instant,
    /// 现在的额外延迟，到 `until` 换一个
    extra: Duration,
    until: Instant,
    /// 不计额外乱序时的到达时间
    last: Instant,
    seed: u64,
}

impl Pipe {
    fn new(link: Link) -> Self {
        let now = Instant::now();
        Self { link, packets: VecDeque::new(), busy_until: now, extra: Duration::ZERO, until: now, last: now, seed: 0x9e37_79b9_7f4a_7c15 }
    }

    /// 0 到 1 的伪随机数，每次运行都一样。
    fn random(&mut self) -> f64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        (self.seed >> 11) as f64 / (1u64 << 53) as f64
    }

    fn push(&mut self, packet: &[u8]) {
        let now = Instant::now();
        if self.link.jitter > 0.0 && now >= self.until {
            let ms = (-self.link.jitter * (1.0 - self.random()).ln()).min(self.link.jitter * 8.0);
            self.extra = Duration::from_secs_f64(ms / 1e3);
            self.until = now + Duration::from_millis(15);
        }
        if self.link.noise > 0.0 && self.random() < self.link.noise {
            return;
        }
        let start = self.busy_until.max(now);
        if start - now > self.link.queue {
            return;
        }
        self.busy_until = start + Duration::from_secs_f64((packet.len() + 28) as f64 * 8.0 / (self.link.mbps * 1e6));
        let leaves = if self.link.policed { now } else { self.busy_until };
        self.last = self.last.max(leaves + self.link.delay + self.extra);
        if self.link.reorder > 0.0 {
            let mut at = self.last;
            if self.random() < self.link.reorder {
                at += Duration::from_secs_f64(0.004 + self.random() * 0.004);
            }
            let index = self.packets.partition_point(|(due, _)| *due <= at);
            self.packets.insert(index, (at, packet.to_vec()));
        } else {
            self.packets.push_back((self.last, packet.to_vec()));
        }
    }

    fn pop(&mut self) -> Option<Vec<u8>> {
        self.packets.pop_front_if(|(at, _)| *at <= Instant::now()).map(|(_, p)| p)
    }
}

/// 测试提前失败时也要让轮询线程退出，避免影响下一项测试。
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Relaxed);
    }
}

/// 在 `server` 前面放一个瓶颈，返回要连的地址。系统定时器不够准，所以一直轮询。
fn bottleneck(server: SocketAddr, link: Link) -> (SocketAddr, StopOnDrop) {
    let bind = || -> UdpSocket {
        let socket = crate::quic::udp_socket(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        socket.set_nonblocking(true).unwrap();
        socket
    };
    let (front, back) = (bind(), bind());
    let addr = front.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let guard = StopOnDrop(stop.clone());
    std::thread::spawn(move || {
        let mut up = Pipe::new(Link { reorder: 0.0, ..link });
        let (mut down, mut client) = (Pipe::new(link), None);
        let mut buf = vec![0u8; 65536];
        while !stop.load(Relaxed) {
            for _ in 0..16 {
                let Ok((n, from)) = front.recv_from(&mut buf) else { break };
                client = Some(from);
                up.push(&buf[..n]);
            }
            for _ in 0..16 {
                let Ok((n, _)) = back.recv_from(&mut buf) else { break };
                down.push(&buf[..n]);
            }
            while let Some(p) = up.pop() {
                let _ = back.send_to(&p, server);
            }
            while let (Some(client), Some(p)) = (client, down.pop()) {
                let _ = front.send_to(&p, client);
            }
        }
    });
    (addr, guard)
}

#[derive(Debug)]
struct Outcome {
    loss_pct: f64,
    reordered_pct: f64,
    link_loss_pct: f64,
    p50_ms: f64,
    p99_ms: f64,
    file_mbps: f64,
}

const VIDEO_MBPS: f64 = 30.0;
const PACKET: usize = 1150;

/// 画面从主机传到客户端，文件和它同向。`tune` 在传文件的连接建立后调用；为空时不传文件。
async fn run(link: Link, secs: u64, tune: Option<&(dyn Fn(quinn::Connection) + Sync)>) -> Outcome {
    run_with(link, VIDEO_MBPS, None, secs, tune).await
}

/// 像真的画面那样每半秒报告一次丢包、发多少都登记。让路的一方全进程共用这些，所以不能和别的一起跑。
/// `Some(true)` 表示桌面平时不动，每 2 秒大变 300 毫秒。
async fn run_with(link: Link, video_mbps: f64, real: Option<bool>, secs: u64, tune: Option<&(dyn Fn(quinn::Connection) + Sync)>) -> Outcome {
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let (addr, guard) = bottleneck(server.local_addr(), link);
    let accept = || async { server.accept().await.unwrap().await.unwrap() };

    let (video_tx, video) = tokio::join!(accept(), connect_lan(addr));
    let (endpoint, video_rx) = video.unwrap();
    let start = Instant::now();
    let sent = Arc::new(AtomicU64::new(0));
    let bursty = real == Some(true);
    let sender = std::thread::spawn({
        let (stop, sent) = (guard.0.clone(), sent.clone());
        let video_tx = video_tx.clone();
        move || {
            let per_part = (video_mbps * 1e6 / 8.0 / 60.0 / 8.0 / PACKET as f64).round().max(1.0) as u64;
            for frame in 0u32.. {
                // 每帧分 8 份在 8 毫秒里发完
                for part in 0..8 {
                    let at = start + Duration::from_secs(1) * frame / 60 + Duration::from_millis(part);
                    std::thread::sleep(at.saturating_duration_since(Instant::now()));
                    if stop.load(Relaxed) {
                        return;
                    }
                    let still = bursty && frame % 120 >= 18;
                    for _ in 0..if still { u64::from(part == 0) } else { per_part } {
                        let mut packet = vec![0u8; PACKET];
                        packet[..8].copy_from_slice(&(start.elapsed().as_micros() as u64).to_le_bytes());
                        packet[8..16].copy_from_slice(&sent.load(Relaxed).to_le_bytes());
                        if video_tx.send_datagram(packet.into()).is_ok() {
                            sent.fetch_add(1, Relaxed);
                            if real.is_some() {
                                note_video_sent(PACKET);
                            }
                        }
                    }
                }
            }
        }
    });
    let receiver = tokio::spawn({
        let video_rx = video_rx.clone();
        async move {
            let mut received = Vec::new();
            let (mut expected, mut got0, mut lost0) = (0, 0, 0);
            let mut report = Instant::now();
            while let Ok(packet) = video_rx.read_datagram().await {
                let at = u64::from_le_bytes(packet[..8].try_into().unwrap());
                let seq = u64::from_le_bytes(packet[8..16].try_into().unwrap());
                let delay = (start.elapsed().as_micros() as u64).saturating_sub(at) as f64 / 1e3;
                received.push((seq, delay, seq < expected));
                expected = expected.max(seq + 1);
                // 按画面序号报告缺口。直接减发送量会把路上的包也算成丢包。
                if real.is_some() && report.elapsed() >= Duration::from_millis(500) {
                    let got = received.len() as u64;
                    let lost = expected.saturating_sub(got);
                    note_video_loss(got - got0, lost.saturating_sub(lost0));
                    (got0, lost0, report) = (got, lost, Instant::now());
                }
            }
            received
        }
    });
    tokio::time::sleep(Duration::from_millis(500)).await;

    let got = Arc::new(AtomicU64::new(0));
    let mut keep = None;
    if let Some(tune) = tune {
        let (near, far) = tokio::join!(accept(), connect_files_on(&endpoint, addr));
        let far = far.unwrap();
        tune(near.clone());
        tokio::spawn(async move {
            let mut tx = near.open_uni().await.unwrap();
            // 真实情况里连上后常常先空闲一阵，只有零星的小包
            for _ in 0..20 {
                tx.write_all(&[0; 64]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let chunk = vec![0u8; 256 * 1024];
            loop {
                if tx.write_all(&chunk).await.is_err() {
                    return;
                }
            }
        });
        let (got, conn) = (got.clone(), far.clone());
        tokio::spawn(async move {
            let mut rx = conn.accept_uni().await.unwrap();
            // 文件按顺序读取，丢了一个包后面要等它补齐。
            while let Ok(Some(chunk)) = rx.read_chunk(usize::MAX, true).await {
                got.fetch_add(chunk.bytes.len() as u64, Relaxed);
            }
        });
        keep = Some(far);
    }
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let path0 = video_tx.stats().path;
    let (sent0, got0, from) = (sent.load(Relaxed), got.load(Relaxed), Instant::now());
    tokio::time::sleep(Duration::from_secs(secs)).await;
    let (sent1, got1, took) = (sent.load(Relaxed), got.load(Relaxed), from.elapsed().as_secs_f64());
    let path1 = video_tx.stats().path;
    // 按发送序号划分采样区间，等最后一批在途包到齐。
    tokio::time::sleep(link.delay + link.queue + Duration::from_millis(50)).await;
    drop(guard);
    sender.join().unwrap();
    video_rx.close(0u32.into(), b"");
    drop(keep);
    let mut delays = Vec::new();
    let mut reordered = 0u64;
    for (seq, delay, late) in receiver.await.unwrap() {
        if (sent0..sent1).contains(&seq) {
            delays.push(delay);
            reordered += u64::from(late);
        }
    }
    assert!(!delays.is_empty(), "没有收到画面");
    delays.sort_by(f64::total_cmp);
    let at = |q: f64| delays[((delays.len() - 1) as f64 * q) as usize];
    Outcome {
        loss_pct: (1.0 - delays.len() as f64 / (sent1 - sent0) as f64).max(0.0) * 100.0,
        reordered_pct: reordered as f64 * 100.0 / delays.len() as f64,
        link_loss_pct: (path1.lost_packets - path0.lost_packets) as f64 * 100.0
            / (path1.sent_packets - path0.sent_packets) as f64,
        p50_ms: at(0.5),
        p99_ms: at(0.99),
        file_mbps: (got1 - got0) as f64 * 8.0 / took / 1e6,
    }
}

fn set(mode: Mode) -> impl Fn(quinn::Connection) {
    move |conn| Courtesy::of(&conn).expect("连接没有用让路的拥塞控制").set(mode)
}

/// 和现场相近的 10 ms RTT、约 17% 的包晚到 4～8 ms。只乱序，不主动丢包。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "模拟瓶颈要单独跑，不能和别的测试一起跑"]
async fn gives_way_without_mistaking_reordering_for_loss() {
    let link = Link { reorder: 0.17, ..Link::new(100.0, 5, 60) };
    let result = run_with(link, 24.0, Some(false), 8, Some(&set(Mode::Yield))).await;
    println!("乱序且让路 {result:.2?}");
    assert!(result.reordered_pct > 10.0, "没有产生足够的乱序");
    assert!(result.loss_pct < 0.5, "画面实际丢包过多");
    assert!(result.link_loss_pct < 1.0, "QUIC 把乱序当成了丢包");
    assert!(result.p99_ms < 30.0, "画面多等太久");
    assert!(result.file_mbps > 30.0, "文件因乱序过度让路");
}

/// 放宽判丢后，文件的可靠流仍需及时补齐真丢包。分别覆盖主机下发和客户端上传。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "模拟瓶颈要单独跑，不能和别的测试一起跑"]
async fn ordered_file_recovers_real_loss_in_both_directions() {
    let link = Link::new(50.0, 5, 80).shaky(0.0, 0.03);
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let (addr, _guard) = bottleneck(server.local_addr(), link);
    let (host, client) = tokio::join!(
        async { server.accept().await.unwrap().await.unwrap() },
        crate::quic::connect_files_lan(addr),
    );
    let (_endpoint, client) = client.unwrap();
    let data: Vec<u8> = (0..(12 << 20)).map(|i| (i ^ (i >> 8)) as u8).collect();
    let mut got = vec![0u8; data.len()];
    for (name, sender, receiver) in [("下载", &host, &client), ("上传", &client, &host)] {
        let before = sender.stats().path;
        let start = Instant::now();
        tokio::join!(
            async {
                let mut tx = sender.open_uni().await.unwrap();
                tx.write_all(&data).await.unwrap();
                tx.finish().unwrap();
            },
            async {
                let mut rx = receiver.accept_uni().await.unwrap();
                rx.read_exact(&mut got).await.unwrap();
                assert!(rx.read_chunk(1, true).await.unwrap().is_none());
            },
        );
        let mbps = data.len() as f64 * 8.0 / start.elapsed().as_secs_f64() / 1e6;
        let lost = sender.stats().path.lost_packets - before.lost_packets;
        println!("{name} {mbps:.2} Mbps，判丢 {lost} 包");
        assert!(got == data, "{name}文件不完整");
        assert!(lost > 0, "{name}没有检测到真丢包");
        assert!(mbps > 0.8 * link.mbps, "{name}文件太慢");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "模拟瓶颈要占满两个核，不能和别的测试一起跑"]
async fn gives_way_without_starving_the_file() {
    let one = |name, link| async move {
        let free = run(link, 3, Some(&set(Mode::Free))).await;
        let polite = run(link, 6, Some(&set(Mode::Yield))).await;
        println!("{name}\n  不让路 {free:.2?}\n  让路   {polite:.2?}");
        assert!(polite.loss_pct < 1.0, "{name} 画面丢包");
        let queued = polite.p99_ms - link.delay.as_secs_f64() * 1e3;
        assert!(queued < 15.0, "{name} 画面多等了 {queued:.1} 毫秒");
        assert!(polite.file_mbps > (link.mbps - VIDEO_MBPS) * 0.4, "{name} 文件太慢");
    };
    tokio::join!(
        one("100M，路由器队列深", Link::new(100.0, 5, 60)),
        one("200M，距离远", Link::new(200.0, 25, 40)),
    );
}

/// 照用户实际线路的延迟分布（中位 11.6、九成在 17 毫秒内）：不能把抖动和零星丢包当成拥堵，一路减到几乎不动。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "模拟瓶颈要占满两个核，不能和别的测试一起跑"]
async fn gives_way_on_a_shaky_link() {
    let one = |name, link: Link| async move {
        let alone = run(link, 8, None).await;
        let polite = run(link, 8, Some(&set(Mode::Yield))).await;
        println!("{name}\n  只有画面 {alone:.2?}\n  让路     {polite:.2?}");
        (name, link, alone, polite)
    };
    let (a, b, c) = tokio::join!(
        one("150M，抖动", Link::new(150.0, 4, 30).shaky(2.2, 0.0)),
        one("150M，抖动加 0.5% 丢包", Link::new(150.0, 4, 30).shaky(2.2, 0.005)),
        one("100M，抖动大，丢 1%", Link::new(100.0, 10, 30).shaky(4.0, 0.01)),
    );
    for (name, link, alone, polite) in [a, b, c] {
        assert!(polite.loss_pct < alone.loss_pct + 1.0, "{name} 画面丢包");
        assert!(polite.p50_ms < alone.p50_ms + 12.0, "{name} 画面多等太久");
        assert!(polite.file_mbps > (link.mbps - VIDEO_MBPS) * 0.4, "{name} 文件太慢");
    }
}

/// 文件先全速传着，再打开画面。限速 50M 的是用户的线路：超过就丢，文件跑满时延迟仍是 11 毫秒。
async fn full_speed_then_yield(name: &str, video: f64, bursty: bool, link: Link, at_least: f64) {
    let late = |conn: quinn::Connection| {
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2200)).await;
            set(Mode::Yield)(conn);
        });
    };
    let free = run_with(link, video, Some(bursty), 3, Some(&set(Mode::Free))).await;
    let polite = run_with(link, video, Some(bursty), 12, Some(&late)).await;
    println!("{name}\n  不让路 {free:.2?}\n  让路   {polite:.2?}");
    assert!(polite.loss_pct < 2.0, "{name} 画面丢包");
    assert!(polite.file_mbps > at_least, "{name} 文件太慢");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "模拟瓶颈要占满两个核，不能和别的测试一起跑"]
async fn gives_way_on_a_policed_link_to_steady_video() {
    full_speed_then_yield("50M 限速，画面一直 24M", 24.0, false, Link::new(50.0, 5, 10).policed().shaky(1.5, 0.001), 10.4).await;
}

/// 队列浅，延迟刚变长就已经在丢了。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "模拟瓶颈要占满两个核，不能和别的测试一起跑"]
async fn gives_way_on_a_shallow_queue() {
    full_speed_then_yield("100M，路由器队列浅", VIDEO_MBPS, false, Link::new(100.0, 5, 8), 28.0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "模拟瓶颈要占满两个核，不能和别的测试一起跑"]
async fn gives_way_on_a_policed_link_to_a_desktop() {
    full_speed_then_yield("50M 限速，桌面偶尔大变", 24.0, true, Link::new(50.0, 5, 10).policed().shaky(1.5, 0.001), 25.0).await;
}

const MTU: f64 = 1200.0;
const MS: Duration = Duration::from_millis(1);

/// 从全速切到让路，判丢晚于切换。旧窗口的丢包不应触发第二次减速，
/// 而新窗口真的过大时，第一轮就应正常收缩。
#[test]
fn yielding_uses_current_losses_and_the_first_round_trip() {
    let now = Instant::now();
    let mut c = Arc::new(Factory::new(256 * 1024)).build(now, MTU as u16)
        .into_any().downcast::<Control>().unwrap();
    c.peak = 6_000_000.0;
    c.recent = c.peak;
    c.idle_rtt = 10 * MS;
    Courtesy(c.mode.clone()).set(Mode::Yield);
    let start = now + 10 * MS;
    c.on_sent(start, MTU as u64, 1);
    let before = c.window();
    c.on_congestion_event(start + MS, now, false, 30_000);
    assert_eq!(c.polite.as_ref().unwrap().lost, 0.0);

    c.on_congestion_event(start + 9 * MS, start, false, 30_000);
    for i in 0..5 {
        let sent = start + i * 10 * MS;
        let ack = sent + 10 * MS;
        c.polite.as_mut().unwrap().on_ack(ack, sent, 24_000);
        c.on_end_acks(ack, 0, true, None);
    }
    let p = c.polite.as_ref().unwrap();
    assert_eq!(p.floor, 6_000.0);
    assert!(p.limit.is_some() && c.window() < before);
    c.on_congestion_event(start + 51 * MS, start + 40 * MS, false, 10_000);
    assert_eq!(c.polite.as_ref().unwrap().lost, 0.0);
}

/// 走 `ms` 毫秒：每个往返窗口里的包都确认，往返时间由 `rtt` 给出，其中 `loss` 这么大比例丢了。
fn go(p: &mut Polite, now: &mut Instant, ms: u32, rtt: impl Fn(&Polite) -> Duration, loss: f64, trouble: u64) {
    let end = *now + ms * MS;
    while *now < end {
        let sent = *now;
        *now += rtt(p);
        let bytes = p.window(MTU);
        p.lost += bytes * loss;
        p.on_ack(*now, sent, (bytes * (1.0 - loss)) as u64);
        p.on_end_acks(*now, MTU, trouble);
    }
}

/// 超过就丢、延迟不变的线路，每个往返装得下 `cap` 字节，画面每个往返要发 `video` 字节，每半秒报告一次丢包。
/// 返回画面的丢包率，和文件用掉的份额。
fn policed(p: &mut Polite, now: &mut Instant, ms: u32, cap: f64, video: f64) -> (f64, f64) {
    let (start, end) = (*now, *now + ms * MS);
    let (mut trouble, mut half) = (p.trouble_seen, (0, 0.0));
    let (mut rounds, mut video_lost, mut file) = (0.0, 0.0, 0.0);
    while *now < end {
        let sent = *now;
        *now += 11 * MS;
        let bytes = p.window(MTU);
        let loss = (1.0 - cap / (bytes + video)).max(0.0);
        p.lost += bytes * loss;
        p.on_ack(*now, sent, (bytes * (1.0 - loss)) as u64);
        p.on_end_acks(*now, MTU, trouble);
        half.1 += loss;
        let index = (*now - start).as_millis() / 500;
        if index != half.0 {
            if half.1 / 45.0 > 0.01 {
                trouble += 1;
            }
            half = (index, 0.0);
        }
        rounds += 1.0;
        video_lost += loss;
        file += bytes * (1.0 - loss) / cap;
    }
    (video_lost / rounds, file / rounds)
}

fn settled(now: &mut Instant) -> Polite {
    let mut p = Polite::new(*now, 100.0 * MTU);
    p.trouble_seen = 0;
    p.known_good = p.window;
    go(&mut p, now, 100, |_| 20 * MS, 0.0, 0);
    p
}

#[test]
fn a_longer_path_is_measured_with_the_queue_empty() {
    let ms = Duration::from_millis;
    let start = Instant::now();
    // 每 10 ms 一个确认。`propagation` 是线路本身的往返时间，`queue` 是没停下来时自己排的队
    let run = |p: &mut LongerPath, roomy: bool, from: u64, to: u64, propagation: u64, queue: u64| {
        let mut drains = 0;
        for t in (from..to).step_by(10) {
            let now = start + ms(t);
            let clear = p.draining.is_some_and(|d| now >= d.clear_at + ms(propagation));
            let rtt = if clear { propagation } else { propagation + queue };
            let before = p.draining.is_some();
            p.on_ack(now, now - ms(rtt), ms(propagation + queue), ms(5), roomy);
            drains += u32::from(!before && p.draining.is_some());
        }
        drains
    };
    let mut p = LongerPath::new(start);
    assert_eq!(run(&mut p, false, 200, 2_000, 5, 5), 0);
    // 窗口没卡着发送就不用量
    assert_eq!(run(&mut p, true, 2_000, 3_000, 5, 60), 0);
    // 只是自己在排队：量出来没变远，十秒内不再停
    assert_eq!(run(&mut p, false, 3_000, 11_000, 5, 60), 1);
    assert_eq!(p.rtt, None);
    // 真的变远了
    assert_eq!(run(&mut p, false, 11_000, 18_000, 80, 0), 1);
    assert_eq!(p.rtt, Some(ms(80)));
    assert_eq!(run(&mut p, false, 18_000, 40_000, 80, 20), 0);
    // 又变近
    assert_eq!(run(&mut p, false, 40_000, 43_000, 5, 0), 0);
    assert_eq!(p.rtt, None);
}

#[test]
fn shrinks_when_packets_queue_and_grows_when_they_do_not() {
    let mut now = Instant::now();
    let mut p = settled(&mut now);
    let before = p.window;
    go(&mut p, &mut now, 300, |_| 40 * MS, 0.0, 0);
    assert!(p.window < before * 0.75, "{} → {}", before, p.window);
    let low = p.window;
    go(&mut p, &mut now, 4000, |_| 20 * MS, 0.0, 0);
    assert!(p.window > low * 1.5);
}

/// 一阵抖动盖住整整一段，前后正常：不是排队。
#[test]
fn a_burst_of_jitter_is_not_a_queue() {
    let mut now = Instant::now();
    let mut p = settled(&mut now);
    let before = p.window;
    for _ in 0..20 {
        go(&mut p, &mut now, 50, |_| 35 * MS, 0.0, 0);
        go(&mut p, &mut now, 120, |_| 20 * MS, 0.0, 0);
    }
    assert!(p.window >= before);
}

/// 只看延迟时不会收到几乎不动。
#[test]
fn delay_alone_never_starves_the_file() {
    let mut now = Instant::now();
    let mut p = settled(&mut now);
    p.floor = 20.0 * MTU;
    go(&mut p, &mut now, 8000, |_| 60 * MS, 0.0, 0);
    assert!(p.window >= 20.0 * MTU);
}

#[test]
fn video_loss_slows_the_file_down_and_it_stays_down_if_that_helped() {
    let mut now = Instant::now();
    let mut p = settled(&mut now);
    let before = p.window;
    go(&mut p, &mut now, 60, |_| 20 * MS, 0.0, 7);
    assert!(p.window < before * 0.7);
    go(&mut p, &mut now, 1000, |_| 20 * MS, 0.0, 7);
    assert!(p.window < before * 0.7);
}

/// 减了两次画面照样丢，说明是线路自己的问题，不再白白让速度。
#[test]
fn video_loss_that_has_nothing_to_do_with_the_file_is_ignored() {
    let mut now = Instant::now();
    let mut p = settled(&mut now);
    let before = p.window;
    for trouble in 1..=8 {
        go(&mut p, &mut now, 500, |_| 20 * MS, 0.0, trouble);
    }
    assert!(p.window >= before * 0.55, "{} → {}", before, p.window);
    // 之后不再理会，慢慢涨回去
    for trouble in 9..=20 {
        go(&mut p, &mut now, 500, |_| 20 * MS, 0.0, trouble);
    }
    assert!(p.window >= before * 0.95, "{} → {}", before, p.window);
}

#[test]
fn own_loss_slows_the_file_down_unless_the_line_always_loses() {
    let mut now = Instant::now();
    let mut p = settled(&mut now);
    let before = p.window;
    go(&mut p, &mut now, 200, |_| 20 * MS, 0.05, 0);
    assert!(p.window < before);
    // 减速以后就不丢了
    go(&mut p, &mut now, 600, |_| 20 * MS, 0.0, 0);
    assert!(p.noise == 0.0 && p.trial.is_none() && p.window < before);

    let mut p = settled(&mut now);
    let before = p.window;
    go(&mut p, &mut now, 5000, |_| 20 * MS, 0.05, 0);
    assert!(p.noise > 0.02 && p.window >= before * 0.9, "{} → {}", before, p.window);
}

/// 一直有排队时，空闲时的往返时间不能慢慢被抬高。
#[test]
fn drains_the_queue_now_and_then_to_measure_the_idle_round_trip() {
    let mut now = Instant::now();
    let mut p = settled(&mut now);
    let end = now + Duration::from_secs(120);
    while now < end {
        // 自己的数据在队列里占 5 毫秒；放空时就没有
        go(&mut p, &mut now, 25, |p| if p.drain_until.is_some() { 20 * MS } else { 25 * MS }, 0.0, 0);
        // 这里的排队不随窗口变，不拦着会涨到溢出
        p.window = p.window.min(200.0 * MTU);
    }
    assert_eq!(p.base(), 20 * MS);
}

#[test]
fn a_slow_source_does_not_inflate_the_window() {
    let mut now = Instant::now();
    let mut p = settled(&mut now);
    let before = p.window;
    for _ in 0..100 {
        let sent = now;
        now += 20 * MS;
        p.on_ack(now, sent, 1200);
        p.on_end_acks(now, MTU, 0);
    }
    // 头一段里可能还混着之前的确认
    assert!(p.window <= before * 1.03);
}

/// 空闲时零星的小包要等对方攒着一起确认，往返时间看着长，不能因此收窗口。
#[test]
fn an_idle_connection_keeps_its_window() {
    let mut now = Instant::now();
    let mut p = settled(&mut now);
    let before = p.window;
    for i in 0..600 {
        let sent = now;
        now += 45 * MS;
        p.on_ack(now, sent, 60);
        // 画面这时丢包也和它无关
        p.on_end_acks(now, MTU, i / 20);
        now += 50 * MS;
    }
    assert!(p.window >= before && p.window <= before * 1.03);
    go(&mut p, &mut now, 60, |_| 20 * MS, 0.0, 29);
    assert!(p.drain_until.is_none() && p.window >= before);
}

/// 真的连一次：局域网里先空闲再传，马上就能跑快。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transfer_after_idling_is_fast_right_away() {
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let (near, far) = tokio::join!(
        async { server.accept().await.unwrap().await.unwrap() },
        crate::quic::connect_files_lan(server.local_addr()),
    );
    let (_endpoint, far) = far.unwrap();
    set(Mode::Yield)(far.clone());
    let mut tx = far.open_uni().await.unwrap();
    for _ in 0..40 {
        tx.write_all(&[0; 64]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let mut rx = near.accept_uni().await.unwrap();
    let began = Instant::now();
    let reading = tokio::spawn(async move { rx.read_to_end(64 << 20).await.unwrap().len() });
    tx.write_all(&vec![0; 20 << 20]).await.unwrap();
    tx.finish().unwrap();
    assert_eq!(reading.await.unwrap(), (20 << 20) + 40 * 64);
    assert!(began.elapsed() < Duration::from_secs(4), "20 MB 用了 {:?}", began.elapsed());
}

/// 刚从全速切过来时窗口可能比线路大几十倍，丢掉绝大部分。不能当成线路自己的丢包。
#[test]
fn a_hugely_oversized_window_is_brought_down_on_a_link_that_drops_the_excess() {
    let mut now = Instant::now();
    let cap = 69_000.0;
    let mut p = Polite::new(now, 28.0 * cap);
    p.trouble_seen = 0;
    policed(&mut p, &mut now, 200, cap, 3_000.0);
    let (loss, file) = policed(&mut p, &mut now, 20_000, cap, 3_000.0);
    println!("画面丢 {loss:.3}，文件用掉 {file:.2}，窗口 {:.0}，底噪 {:.2}", p.window, p.noise);
    assert!(loss < 0.01, "{loss}");
    assert!(file > 0.6, "{file}");
}
