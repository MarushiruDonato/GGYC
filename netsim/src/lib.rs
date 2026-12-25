//! 测试用的模拟网络：在本机的 UDP 套接字上模拟延迟、丢包和限速。
//!
//! 放在套接字这一层，是为了让画面、声音、键鼠、控制消息和 QUIC 的确认一起受影响，两个方向都算。
//! 在收到画面之后再丢包、延迟，操作手感和往返时间都不会变，码率控制看到的也不是真实情况。
//!
//! 延迟和丢包都不是固定值：
//! - **延迟**围绕设定值连续地起伏，不会一个包快一个包慢；偶尔突然升高再回落，期间的包先憋着、
//!   然后一起到，和无线网络抢不到信道时一样。
//! - **丢包**一部分零星，一部分成串；线路有好有坏，十几秒一变。长时间平均下来等于设定值。
//!
//! 模拟按“本机套接字 + 对方地址”认线路，只影响用这个套接字收发的连接。局域网直连时每条连接各有
//! 套接字，互不影响；打洞打通的线路上，画面和文件传输共用一对套接字，本来就是同一条线路，会一起受影响。
//!
//! 没有打开模拟的套接字，每次收发只多读两个原子量。

use std::{
    collections::{BTreeMap, HashMap},
    io::{self, IoSliceMut},
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, PoisonError, RwLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
    time::{Duration, Instant},
};

use quinn::{
    AsyncTimer, AsyncUdpSocket, Runtime, UdpPoller,
    udp::{EcnCodepoint, RecvMeta, Transmit},
};

/// 线路的脾气：延迟怎么起伏、丢包怎么成串。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LinkKind {
    /// 用户自己选了延迟或丢包
    #[default]
    Custom,
    GoodWifi,
    BusyWifi,
    Mobile,
    Distant,
}

struct Traits {
    /// 平时起伏的幅度：固定部分（毫秒）加往返延迟的一个比例
    jitter_ms: f64,
    jitter_share: f64,
    /// 平均多少秒突然升高一次，升高多少毫秒，多少毫秒回落
    spike_every: f64,
    spike_ms: f64,
    spike_fall_ms: f64,
    /// 一阵丢包平均持续多少毫秒，期间丢多少
    burst_ms: f64,
    burst_loss: f64,
    /// 零星丢包占全部丢包的比例
    scattered: f64,
}

impl LinkKind {
    /// 量级参考公开的测量：无线网络往返延迟的 99 分位约是中位数的 4 倍；手机网络的丢包成串
    /// （平均约 4 个包一串），Wi-Fi 以零星为主。具体数字是按这个量级取的，不是某条线路的实测。
    fn traits(self) -> Traits {
        let t = |jitter_ms, jitter_share, spike_every, spike_ms, spike_fall_ms, burst_ms, burst_loss, scattered| Traits {
            jitter_ms, jitter_share, spike_every, spike_ms, spike_fall_ms, burst_ms, burst_loss, scattered,
        };
        match self {
            Self::Custom => t(1.0, 0.06, 20.0, 50.0, 120.0, 40.0, 0.4, 0.3),
            Self::GoodWifi => t(1.0, 0.0, 30.0, 20.0, 40.0, 10.0, 0.4, 0.7),
            Self::BusyWifi => t(6.0, 0.0, 4.0, 70.0, 80.0, 25.0, 0.4, 0.5),
            Self::Mobile => t(8.0, 0.0, 8.0, 120.0, 200.0, 40.0, 0.5, 0.2),
            Self::Distant => t(3.0, 0.0, 15.0, 50.0, 150.0, 60.0, 0.4, 0.4),
        }
    }
}

/// 模拟的网络条件。默认值是不模拟。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NetworkSim {
    pub kind: LinkKind,
    /// 在真实线路之上再加多少往返延迟（毫秒，平均值）
    pub delay_ms: u32,
    /// 平均丢包率（千分之几），两个方向各自按这个比例丢
    pub loss_permille: u32,
    /// 下行限速（kbps）
    pub limit_kbps: Option<u32>,
    /// 超过限速的包先排队，排满约 300 毫秒才丢（家用路由器常见）；否则直接丢掉（运营商限速常见）
    pub limit_queues: bool,
}

impl NetworkSim {
    /// 现成的几种网络：(名字, 条件)。不含限速，限速单独选。
    pub const PRESETS: [(&'static str, Self); 5] = [
        ("不模拟", Self::link(LinkKind::Custom, 0, 0)),
        ("良好 Wi-Fi", Self::link(LinkKind::GoodWifi, 5, 1)),
        ("拥挤 Wi-Fi", Self::link(LinkKind::BusyWifi, 20, 20)),
        ("手机网络", Self::link(LinkKind::Mobile, 60, 10)),
        ("跨地区公网", Self::link(LinkKind::Distant, 120, 10)),
    ];
    /// 单独选延迟、丢包时的选项
    pub const DELAYS_MS: [u32; 6] = [0, 20, 50, 100, 200, 300];
    pub const LOSSES_PERMILLE: [u32; 6] = [0, 5, 10, 30, 50, 100];

    const fn link(kind: LinkKind, delay_ms: u32, loss_permille: u32) -> Self {
        Self { kind, delay_ms, loss_permille, limit_kbps: None, limit_queues: false }
    }

    /// 换成现成网络 `i` 的延迟和丢包，限速不变。
    pub fn with_preset(self, i: usize) -> Self {
        let p = Self::PRESETS.get(i).map_or_else(Self::default, |p| p.1);
        Self { limit_kbps: self.limit_kbps, limit_queues: self.limit_queues, ..p }
    }

    pub fn with_delay(self, delay_ms: u32) -> Self {
        Self { kind: LinkKind::Custom, delay_ms, ..self }
    }

    pub fn with_loss(self, loss_permille: u32) -> Self {
        Self { kind: LinkKind::Custom, loss_permille, ..self }
    }

    /// 现在的延迟和丢包是哪一种现成网络。
    pub fn preset(self) -> Option<usize> {
        Self::PRESETS.iter().position(|(_, p)| (p.kind, p.delay_ms, p.loss_permille) == (self.kind, self.delay_ms, self.loss_permille))
    }

    pub fn is_off(self) -> bool {
        self.delay_ms == 0 && self.loss_permille == 0 && self.limit_kbps.is_none()
    }

    /// 延迟和丢包的简短说明，用在菜单和角标上；没有模拟这两项时为 None。
    pub fn link_label(self) -> Option<String> {
        if self.delay_ms == 0 && self.loss_permille == 0 {
            return None;
        }
        Some(match self.preset() {
            Some(i) => Self::PRESETS[i].0.to_string(),
            None => format!("{} ms {}", self.delay_ms, loss_label(self.loss_permille)),
        })
    }
}

/// 千分之几写成百分数：5 → `0.5%`，10 → `1%`。
pub fn loss_label(permille: u32) -> String {
    format!("{}%", f64::from(permille) / 10.0)
}

/// 自带的小随机数，不为测试功能引入依赖。
struct Rng(u64);

impl Rng {
    fn unit(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 53) as f64
    }

    /// 平均值为 `mean` 的指数分布。
    fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.unit()).ln()
    }

    fn normal(&mut self) -> f64 {
        (-2.0 * (1.0 - self.unit()).ln()).sqrt() * (std::f64::consts::TAU * self.unit()).cos()
    }
}

/// 一个慢慢游走、平均值为 0、标准差为 1 的量。`tau` 是忘掉过去要多少秒。
#[derive(Default)]
struct Drift(f64);

impl Drift {
    fn step(&mut self, dt: f64, tau: f64, rng: &mut Rng) -> f64 {
        let keep = (-dt / tau).exp();
        self.0 = self.0 * keep + (1.0 - keep * keep).sqrt() * rng.normal();
        self.0
    }
}

/// 限速的令牌桶深约 20 ms 的量，至少 16 KB。
const BUCKET_SECS: f64 = 0.02;
const BUCKET_MIN: f64 = 16.0 * 1024.0;
/// 排队方式的限速最多排这么久。
const QUEUE_LIMIT: Duration = Duration::from_millis(300);
/// 延迟每隔这么久重新算一次，中间的包用同一个值。
const DELAY_STEP: f64 = 0.005;

/// 一个方向的线路。时间由外面传入，方便测试。
struct Direction {
    sim: NetworkSim,
    traits: Traits,
    rng: Rng,
    /// 上次更新延迟的时刻
    at: Instant,
    jitter: Drift,
    spike_ms: f64,
    next_spike: Instant,
    delay: Duration,
    /// 线路好坏：影响隔多久出现一阵丢包
    weather: Drift,
    in_burst: bool,
    burst_switch: Instant,
    tokens: f64,
    tokens_at: Instant,
    queue_free: Instant,
    /// 上一个包放行的时刻：不打乱顺序
    last_release: Instant,
}

impl Direction {
    fn new(sim: NetworkSim, seed: u64, now: Instant) -> Self {
        let mut d = Self {
            sim, traits: sim.kind.traits(), rng: Rng(seed), at: now, jitter: Drift::default(), spike_ms: 0.0,
            next_spike: now, delay: Duration::ZERO, weather: Drift::default(), in_burst: false, burst_switch: now,
            tokens: 0.0, tokens_at: now, queue_free: now, last_release: now,
        };
        d.reset(sim, now);
        d
    }

    fn reset(&mut self, sim: NetworkSim, now: Instant) {
        self.sim = sim;
        self.traits = sim.kind.traits();
        self.spike_ms = 0.0;
        self.next_spike = now + Duration::from_secs_f64(self.rng.exp(self.traits.spike_every));
        self.in_burst = false;
        self.burst_switch = now + Duration::from_secs_f64(self.calm_secs());
        self.tokens = self.bucket();
        self.tokens_at = now;
        self.queue_free = now;
        self.at = now;
        self.update_delay(1.0);
    }

    fn bucket(&self) -> f64 {
        (self.bytes_per_sec() * BUCKET_SECS).max(BUCKET_MIN)
    }

    fn bytes_per_sec(&self) -> f64 {
        f64::from(self.sim.limit_kbps.unwrap_or(0).max(100)) * 125.0
    }

    /// 两阵丢包之间平均隔多少秒：让成串的部分平均下来正好是该占的比例。
    fn calm_secs(&mut self) -> f64 {
        let clustered = f64::from(self.sim.loss_permille) / 1000.0 * (1.0 - self.traits.scattered);
        // 对数正态，均值为 1
        let weather = (self.weather.0 * 0.5 - 0.125).exp();
        let share = (clustered * weather / self.traits.burst_loss).min(0.9);
        if share <= 0.0 { return 3600.0; }
        self.rng.exp(self.traits.burst_ms / 1000.0 * (1.0 - share) / share).min(3600.0)
    }

    fn update_delay(&mut self, dt: f64) {
        if self.sim.delay_ms == 0 {
            self.delay = Duration::ZERO;
            return;
        }
        let half = f64::from(self.sim.delay_ms) / 2.0;
        let swing = (self.traits.jitter_ms + self.traits.jitter_share * half * 2.0) / 2.0;
        let wander = self.jitter.step(dt, 0.25, &mut self.rng) * swing;
        self.spike_ms *= (-dt * 1000.0 / self.traits.spike_fall_ms).exp();
        self.delay = Duration::from_secs_f64((half + wander).max(half * 0.5) / 1000.0 + self.spike_ms / 1000.0);
    }

    fn advance(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        if dt >= DELAY_STEP {
            self.at = now;
            self.weather.step(dt, 12.0, &mut self.rng);
            if now >= self.next_spike {
                self.next_spike = now + Duration::from_secs_f64(self.rng.exp(self.traits.spike_every));
                self.spike_ms += self.rng.exp(self.traits.spike_ms);
            }
            self.update_delay(dt);
        }
        // 很久没有包时不逐次补算
        if now.saturating_duration_since(self.burst_switch) > Duration::from_secs(5) {
            self.in_burst = false;
            self.burst_switch = now + Duration::from_secs_f64(self.calm_secs());
        }
        while now >= self.burst_switch {
            self.in_burst = !self.in_burst;
            let secs = if self.in_burst { self.rng.exp(self.traits.burst_ms / 1000.0) } else { self.calm_secs() };
            self.burst_switch += Duration::from_secs_f64(secs.max(0.0001));
        }
    }

    /// 这个包什么时候到；`None` 是丢了。
    fn admit(&mut self, len: usize, limited: bool, now: Instant) -> Option<Instant> {
        self.advance(now);
        let mut leaves = now;
        if limited && self.sim.limit_kbps.is_some() {
            let rate = self.bytes_per_sec();
            if self.sim.limit_queues {
                let start = self.queue_free.max(now);
                if start.saturating_duration_since(now) > QUEUE_LIMIT { return None; }
                self.queue_free = start + Duration::from_secs_f64(len as f64 / rate);
                leaves = self.queue_free;
            } else {
                let dt = now.saturating_duration_since(self.tokens_at).as_secs_f64();
                self.tokens_at = now;
                self.tokens = (self.tokens + dt * rate).min(self.bucket());
                if self.tokens < len as f64 { return None; }
                self.tokens -= len as f64;
            }
        }
        if self.sim.loss_permille > 0 {
            let average = f64::from(self.sim.loss_permille) / 1000.0;
            let chance = average * self.traits.scattered + if self.in_burst { self.traits.burst_loss } else { 0.0 };
            if self.rng.unit() < chance { return None; }
        }
        self.last_release = (leaves + self.delay).max(self.last_release);
        Some(self.last_release)
    }
}

/// 一条正在模拟的线路。
struct Link {
    down: Mutex<Direction>,
    up: Mutex<Direction>,
    dropped: AtomicU64,
}

/// 一个套接字上正在模拟的线路，按对方地址找。
#[derive(Default)]
struct Links {
    by_peer: RwLock<HashMap<SocketAddr, Arc<Link>>>,
    active: AtomicBool,
}

impl Links {
    fn to(&self, addr: SocketAddr) -> Option<Arc<Link>> {
        self.by_peer.read().unwrap_or_else(PoisonError::into_inner).get(&canonical(addr)).cloned()
    }

    fn edit(&self, f: impl FnOnce(&mut HashMap<SocketAddr, Arc<Link>>)) {
        let mut links = self.by_peer.write().unwrap_or_else(PoisonError::into_inner);
        f(&mut links);
        self.active.store(!links.is_empty(), Ordering::Release);
    }
}

/// 用 [`runtime`] 建的套接字，按本机地址找。
static SOCKETS: LazyLock<Mutex<HashMap<SocketAddr, Weak<Links>>>> = LazyLock::new(Default::default);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 双栈套接字上同一个 IPv4 地址有两种写法，统一成一种。
fn canonical(addr: SocketAddr) -> SocketAddr {
    SocketAddr::new(addr.ip().to_canonical(), addr.port())
}

/// 一个会话对自己那条线路的模拟。丢弃时停止。
pub struct SimHandle {
    /// 会话所用套接字上的线路；套接字不是用 [`runtime`] 建的时为 `None`，不能模拟
    socket: Option<Arc<Links>>,
    addr: SocketAddr,
    sim: NetworkSim,
    seed: u64,
    link: Option<Arc<Link>>,
}

impl SimHandle {
    /// `endpoint` 是这条连接所在的端点。
    pub fn new(endpoint: &quinn::Endpoint, remote: SocketAddr, sim: NetworkSim) -> Self {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_micros() as u64);
        Self::with_seed(endpoint, remote, sim, seed)
    }

    /// 指定随机种子，能重现同一组起伏。
    pub fn with_seed(endpoint: &quinn::Endpoint, remote: SocketAddr, sim: NetworkSim, seed: u64) -> Self {
        let socket = endpoint.local_addr().ok().and_then(|local| lock(&SOCKETS).get(&local)?.upgrade());
        if socket.is_none() {
            diag::warn!("netsim: the socket to {remote} cannot be simulated");
        }
        let mut handle = Self { socket, addr: canonical(remote), sim: NetworkSim::default(), seed, link: None };
        handle.set(sim);
        handle
    }

    pub fn current(&self) -> NetworkSim {
        self.sim
    }

    /// 换条件，马上生效。已经在路上的包按原来的时间到。
    pub fn set(&mut self, sim: NetworkSim) {
        if sim == self.sim || self.socket.is_none() { return; }
        self.sim = sim;
        if sim.is_off() {
            self.detach();
            return;
        }
        let now = Instant::now();
        if let Some(link) = &self.link {
            lock(&link.down).reset(sim, now);
            lock(&link.up).reset(sim, now);
        } else {
            self.link = Some(Arc::new(Link {
                down: Mutex::new(Direction::new(sim, self.seed, now)),
                up: Mutex::new(Direction::new(sim, self.seed ^ 0x5555_AAAA_5555_AAAA, now)),
                dropped: AtomicU64::new(0),
            }));
            self.attach();
        }
        diag::log!("netsim: {} {sim:?} seed={}", self.addr, self.seed);
    }

    /// 连接换了地址时跟过去。
    pub fn follow(&mut self, remote: SocketAddr) {
        let remote = canonical(remote);
        if remote == self.addr { return; }
        self.unregister();
        self.addr = remote;
        self.attach();
    }

    /// 到现在为止模拟丢掉的包。
    pub fn dropped(&self) -> u64 {
        self.link.as_ref().map_or(0, |l| l.dropped.load(Ordering::Relaxed))
    }

    fn attach(&self) {
        let (Some(socket), Some(link)) = (&self.socket, &self.link) else { return };
        socket.edit(|links| { links.insert(self.addr, link.clone()); });
    }

    fn unregister(&self) {
        let (Some(socket), Some(link)) = (&self.socket, &self.link) else { return };
        socket.edit(|links| {
            // 同一条线路上开了两个会话时，后打开的说了算，先关的不能把它的也关掉
            if links.get(&self.addr).is_some_and(|l| Arc::ptr_eq(l, link)) {
                links.remove(&self.addr);
            }
        });
    }

    fn detach(&mut self) {
        self.unregister();
        self.link = None;
    }
}

impl Drop for SimHandle {
    fn drop(&mut self) {
        self.unregister();
    }
}

struct Packet {
    /// 收到的包是来源地址，要发的包是目的地址
    addr: SocketAddr,
    /// 收到的包是本机地址，要发的包是指定的源地址
    local_ip: Option<std::net::IpAddr>,
    ecn: Option<EcnCodepoint>,
    data: bytes::Bytes,
}

/// 等着放行的包，按时刻排序；同一时刻按先后。
type Waiting = BTreeMap<(Instant, u64), Packet>;

#[derive(Default)]
struct Queues {
    inbound: Waiting,
    outbound: Waiting,
    order: u64,
    waker: Option<Waker>,
    pumping: bool,
}

impl Queues {
    fn next_order(&mut self) -> u64 {
        self.order += 1;
        self.order
    }

    /// 把到时间的包放进 `bufs`。连续的同来源、同大小的包合在一个缓冲里，和系统的合并接收一样。
    fn take_due(&mut self, now: Instant, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> usize {
        let mut used = 0;
        while used < bufs.len().min(meta.len()) {
            let Some(first) = self.inbound.first_entry().filter(|e| e.key().0 <= now) else { break };
            let first = first.remove();
            let buf = &mut bufs[used];
            let stride = first.data.len();
            if stride > buf.len() || stride == 0 { continue; }
            buf[..stride].copy_from_slice(&first.data);
            let mut len = stride;
            while let Some(next) = self.inbound.first_entry().filter(|e| {
                let p = e.get();
                e.key().0 <= now && p.data.len() <= stride && !p.data.is_empty() && len + p.data.len() <= buf.len()
                    && (p.addr, p.local_ip, p.ecn) == (first.addr, first.local_ip, first.ecn)
            }) {
                let next = next.remove();
                buf[len..len + next.data.len()].copy_from_slice(&next.data);
                len += next.data.len();
                // 只有最后一个可以比较短
                if next.data.len() < stride { break; }
            }
            let mut m = RecvMeta::default();
            (m.addr, m.len, m.stride, m.ecn, m.dst_ip) = (first.addr, len, stride, first.ecn, first.local_ip);
            meta[used] = m;
            used += 1;
        }
        used
    }
}

/// 一个方向最多积这么多包，防止条件极端时内存一直涨。
const MAX_WAITING: usize = 65_536;

struct Shared {
    inner: Arc<dyn AsyncUdpSocket>,
    links: Arc<Links>,
    queues: Mutex<Queues>,
    /// 队列里有包：关掉模拟之后也要先放完
    waiting: AtomicBool,
}

impl Drop for Shared {
    fn drop(&mut self) {
        let mut sockets = lock(&SOCKETS);
        // 端口可能已经被新的套接字用了
        if let Ok(local) = self.inner.local_addr() && sockets.get(&local).is_some_and(|l| l.as_ptr() == Arc::as_ptr(&self.links)) {
            sockets.remove(&local);
        }
    }
}

impl Shared {
    fn new(inner: Arc<dyn AsyncUdpSocket>) -> io::Result<Self> {
        let links = Arc::<Links>::default();
        lock(&SOCKETS).insert(inner.local_addr()?, Arc::downgrade(&links));
        Ok(Self { inner, links, queues: Mutex::default(), waiting: AtomicBool::new(false) })
    }

    /// 没有线路在模拟、也没有还没放完的包：直接收发。
    fn bypass(&self) -> bool {
        !self.links.active.load(Ordering::Acquire) && !self.waiting.load(Ordering::Acquire)
    }

    /// 从系统里取包排队。调用前已经把到时间的都交出去了，所以最多只积下还没到时间的和这一次取的。
    fn receive(&self, cx: &mut Context, queues: &mut Queues, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta], now: Instant) -> io::Result<()> {
        for round in 0.. {
            if round == 32 {
                cx.waker().wake_by_ref();
                break;
            }
            let Poll::Ready(received) = self.inner.poll_recv(cx, bufs, meta) else { break };
            for (m, buf) in meta.iter().zip(bufs.iter()).take(received?) {
                let link = self.links.to(m.addr);
                let mut down = link.as_ref().map(|l| lock(&l.down));
                for data in buf[..m.len].chunks(m.stride.max(1)) {
                    let at = match &mut down {
                        Some(down) => down.admit(data.len(), true, now),
                        None => Some(now),
                    };
                    let Some(at) = at.filter(|_| queues.inbound.len() < MAX_WAITING) else {
                        if let Some(link) = &link { link.dropped.fetch_add(1, Ordering::Relaxed); }
                        continue;
                    };
                    let order = queues.next_order();
                    queues.inbound.insert((at, order), Packet {
                        addr: m.addr, local_ip: m.dst_ip, ecn: m.ecn, data: bytes::Bytes::copy_from_slice(data),
                    });
                }
            }
        }
        Ok(())
    }

    /// 放行线程：每毫秒看一次。标准库的 sleep 在 Windows 上用高精度定时器，
    /// 而 tokio 的定时器精度约 16 ms，会把包攒成一团再放。
    fn start_pump(self: &Arc<Self>, queues: &mut Queues) {
        if queues.pumping { return; }
        let weak = Arc::downgrade(self);
        queues.pumping = std::thread::Builder::new().name("ggyc-netsim".into()).spawn(move || pump(weak)).is_ok();
    }

    fn release(&self, queues: &mut Queues, now: Instant) {
        while let Some(entry) = queues.outbound.first_entry().filter(|e| e.key().0 <= now) {
            let p = entry.get();
            let transmit = Transmit { destination: p.addr, ecn: p.ecn, contents: &p.data, segment_size: None, src_ip: p.local_ip };
            match self.inner.try_send(&transmit) {
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                _ => { entry.remove(); }
            }
        }
        if queues.inbound.first_key_value().is_some_and(|(k, _)| k.0 <= now)
            && let Some(waker) = queues.waker.take()
        {
            waker.wake();
        }
        self.waiting.store(!queues.inbound.is_empty() || !queues.outbound.is_empty(), Ordering::Release);
    }
}

fn pump(shared: Weak<Shared>) {
    let mut idle = 0;
    while let Some(shared) = shared.upgrade() {
        {
            let mut queues = lock(&shared.queues);
            shared.release(&mut queues, Instant::now());
            idle = if queues.inbound.is_empty() && queues.outbound.is_empty() { idle + 1 } else { 0 };
            if idle > 2000 {
                queues.pumping = false;
                return;
            }
        }
        drop(shared);
        std::thread::sleep(Duration::from_millis(1));
    }
}

struct SimSocket(Arc<Shared>);

impl std::fmt::Debug for SimSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.inner.fmt(f)
    }
}

impl AsyncUdpSocket for SimSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.0.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        if self.0.bypass() {
            return self.0.inner.try_send(transmit);
        }
        let Some(link) = self.0.links.to(transmit.destination) else {
            return self.0.inner.try_send(transmit);
        };
        let now = Instant::now();
        let mut queues = lock(&self.0.queues);
        let mut up = lock(&link.up);
        for data in transmit.contents.chunks(transmit.segment_size.unwrap_or(transmit.contents.len()).max(1)) {
            let Some(at) = up.admit(data.len(), false, now).filter(|_| queues.outbound.len() < MAX_WAITING) else {
                link.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let order = queues.next_order();
            queues.outbound.insert((at, order), Packet {
                addr: transmit.destination, local_ip: transmit.src_ip, ecn: transmit.ecn, data: bytes::Bytes::copy_from_slice(data),
            });
        }
        drop(up);
        self.0.release(&mut queues, now);
        self.0.start_pump(&mut queues);
        Ok(())
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        if self.0.bypass() {
            return self.0.inner.poll_recv(cx, bufs, meta);
        }
        let mut queues = lock(&self.0.queues);
        // 先交到时间的，一个都没有了才去系统里取。反过来的话，上层处理得比到得慢时会越积越多；
        // 现在来不及处理的留在系统缓冲里，满了由系统丢，和不模拟时一样
        let mut taken = queues.take_due(Instant::now(), bufs, meta);
        if taken == 0 {
            let now = Instant::now();
            self.0.receive(cx, &mut queues, bufs, meta, now)?;
            taken = queues.take_due(now, bufs, meta);
        }
        self.0.waiting.store(!queues.inbound.is_empty() || !queues.outbound.is_empty(), Ordering::Release);
        if taken > 0 {
            return Poll::Ready(Ok(taken));
        }
        queues.waker = Some(cx.waker().clone());
        if !queues.inbound.is_empty() { self.0.start_pump(&mut queues); }
        Poll::Pending
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.0.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.0.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.0.inner.may_fragment()
    }
}

/// 和 [`quinn::TokioRuntime`] 一样，只是套接字能模拟网络。
#[derive(Debug)]
struct SimRuntime;

impl Runtime for SimRuntime {
    fn new_timer(&self, t: Instant) -> Pin<Box<dyn AsyncTimer>> {
        quinn::TokioRuntime.new_timer(t)
    }

    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        quinn::TokioRuntime.spawn(future);
    }

    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        let inner = quinn::TokioRuntime.wrap_udp_socket(socket)?;
        Ok(Arc::new(SimSocket(Arc::new(Shared::new(inner)?))))
    }

    fn now(&self) -> Instant {
        quinn::TokioRuntime.now()
    }
}

/// 建立 QUIC 端点用的运行时。所有端点都用它，会话才能随时打开模拟网络。
pub fn runtime() -> Arc<dyn Runtime> {
    Arc::new(SimRuntime)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每 `gap_us` 一个包，跑 `secs` 秒。返回每个包的（发出毫秒, 延迟毫秒），丢了的延迟为 None。
    fn run(sim: NetworkSim, secs: u64, gap_us: u64, seed: u64) -> Vec<(f64, Option<f64>)> {
        let start = Instant::now();
        let mut d = Direction::new(sim, seed, start);
        (0..secs * 1_000_000 / gap_us).map(|i| {
            let now = start + Duration::from_micros(i * gap_us);
            let ms = i as f64 * gap_us as f64 / 1000.0;
            (ms, d.admit(1200, true, now).map(|at| (at - now).as_secs_f64() * 1000.0))
        }).collect()
    }

    fn loss_of(packets: &[(f64, Option<f64>)]) -> f64 {
        packets.iter().filter(|p| p.1.is_none()).count() as f64 / packets.len() as f64
    }

    #[test]
    fn loss_averages_out_to_the_setting_but_comes_in_bursts() {
        for (_, sim) in &NetworkSim::PRESETS[1..] {
            let packets = run(*sim, 1200, 1000, 7);
            let want = f64::from(sim.loss_permille) / 1000.0;
            let got = loss_of(&packets);
            assert!((got / want - 1.0).abs() < 0.35, "{:?}: {got} 应接近 {want}", sim.kind);
            // 前一个包丢了，后一个也丢的可能性远大于平均
            let after_loss: Vec<_> = packets.windows(2).filter(|w| w[0].1.is_none()).map(|w| w[1].1.is_none()).collect();
            let again = after_loss.iter().filter(|x| **x).count() as f64 / after_loss.len() as f64;
            assert!(again > want * 3.0, "{:?}: {again}", sim.kind);
        }
    }

    #[test]
    fn loss_varies_between_good_and_bad_periods() {
        let packets = run(NetworkSim::default().with_loss(20), 600, 1000, 3);
        let per_5s: Vec<f64> = packets.chunks(5000).map(loss_of).collect();
        assert!(per_5s.iter().any(|l| *l < 0.01) && per_5s.iter().any(|l| *l > 0.035), "{per_5s:?}");
    }

    #[test]
    fn delay_wanders_smoothly_around_the_setting_without_reordering() {
        let packets = run(NetworkSim::default().with_delay(100), 300, 1000, 5);
        let mut delays: Vec<f64> = packets.iter().filter_map(|p| p.1).collect();
        let arrivals: Vec<f64> = packets.iter().filter_map(|p| p.1.map(|d| p.0 + d)).collect();
        assert!(arrivals.windows(2).all(|w| w[1] >= w[0] - 1e-6), "不能乱序");
        // 平时相邻两个包差得很少，只有偶尔突然升高时例外
        let jumps = delays.windows(2).filter(|w| (w[1] - w[0]).abs() > 5.0).count();
        assert!(jumps * 100 < delays.len(), "{jumps}/{}", delays.len());
        delays.sort_by(f64::total_cmp);
        let at = |p: f64| delays[(delays.len() as f64 * p) as usize];
        assert!((at(0.5) - 50.0).abs() < 5.0, "单程中位数 {}", at(0.5));
        assert!(at(0.9) - at(0.1) > 5.0, "应当有起伏：{} {}", at(0.1), at(0.9));
        assert!(at(0.999) > 80.0, "应当偶尔突然升高：{}", at(0.999));
    }

    #[test]
    fn limit_either_drops_or_queues_the_excess() {
        // 每 0.5 ms 一个 1200 字节的包约 19 Mbps，限到 9.6 Mbps
        let limit = NetworkSim { limit_kbps: Some(9_600), ..Default::default() };
        let policed = run(limit, 10, 500, 1);
        assert!((loss_of(&policed) - 0.5).abs() < 0.03);
        assert!(policed.iter().filter_map(|p| p.1).all(|d| d < 0.01), "直接丢的限速不增加延迟");
        let queued = run(NetworkSim { limit_queues: true, ..limit }, 10, 500, 1);
        let worst = queued.iter().filter_map(|p| p.1).fold(0.0, f64::max);
        assert!((290.0..310.0).contains(&worst), "排满约 300 ms：{worst}");
        // 够用时既不丢也不等
        let fits = run(NetworkSim { limit_kbps: Some(30_000), limit_queues: true, ..Default::default() }, 5, 500, 1);
        assert_eq!(loss_of(&fits), 0.0);
        assert!(fits.iter().filter_map(|p| p.1).all(|d| d < 1.0));
    }

    /// 收得比处理得快时，多出来的要留在系统缓冲里，不能在这里越积越多。
    #[tokio::test]
    async fn receiving_faster_than_the_consumer_does_not_pile_up() {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let to = socket.local_addr().unwrap();
        let shared = Arc::new(Shared::new(quinn::TokioRuntime.wrap_udp_socket(socket).unwrap()).unwrap());
        let sim = SimSocket(shared.clone());
        assert!(shared.bypass());
        // 模拟的是另一个地址，下面这些包都没有对应的线路
        let other: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let sim_on = NetworkSim::default().with_delay(50);
        shared.links.edit(|l| {
            l.insert(other, Arc::new(Link {
                down: Mutex::new(Direction::new(sim_on, 1, Instant::now())),
                up: Mutex::new(Direction::new(sim_on, 2, Instant::now())),
                dropped: AtomicU64::new(0),
            }));
        });
        let sender = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let (mut got, mut most) = (0, 0);
        for step in 0..6000 {
            if step == 4000 { shared.links.edit(|l| l.clear()); }
            for _ in 0..5 { sender.send_to(&[1; 1000], to).unwrap(); }
            if step % 16 == 0 { tokio::task::yield_now().await; }
            let mut buf = [0u8; 1000];
            let mut meta = [RecvMeta::default()];
            let polled = std::future::poll_fn(|cx| {
                Poll::Ready(sim.poll_recv(cx, &mut [IoSliceMut::new(&mut buf)], &mut meta))
            }).await;
            if let Poll::Ready(n) = polled { got += n.unwrap(); }
            most = most.max(lock(&shared.queues).inbound.len());
        }
        assert!(got > 1000, "{got}");
        assert!(most <= 32 * 64, "积了 {most} 个包");
    }

    #[test]
    fn same_seed_repeats_the_same_network() {
        let sim = NetworkSim::PRESETS[3].1;
        assert!(run(sim, 20, 2000, 9) == run(sim, 20, 2000, 9));
        assert!(run(sim, 20, 2000, 9) != run(sim, 20, 2000, 10));
    }

    #[test]
    fn choices_keep_the_limit_and_know_their_name() {
        let limited = NetworkSim { limit_kbps: Some(10_000), limit_queues: true, ..Default::default() };
        let mobile = limited.with_preset(3);
        assert_eq!((mobile.preset(), mobile.limit_kbps, mobile.limit_queues), (Some(3), Some(10_000), true));
        assert_eq!(mobile.link_label().as_deref(), Some("手机网络"));
        let custom = mobile.with_delay(100);
        assert_eq!((custom.preset(), custom.link_label().as_deref()), (None, Some("100 ms 1%")));
        assert_eq!(limited.link_label(), None);
        assert!(!limited.is_off() && NetworkSim::default().is_off());
    }
}
