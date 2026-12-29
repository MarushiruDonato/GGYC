//! GGYC 主体：不带参数或 `gui` 启动桌面图形界面；子命令支持主机（host）、控制端（connect）、设备配对（pair / devices）与本地回环基准（bench）。
//!
//! 编出两个程序，代码完全一样，只是 Windows 上的程序类型不同（`src/bin/`）：
//! - `ggyc.exe`：窗口程序。双击、开始菜单、开机自启、计划任务都启动它，系统不会给它开黑色命令行窗口。
//! - `ggyc-cli.exe`：命令行程序。在终端里跑子命令用，输出直接打在终端里。

mod backend;
mod files;
mod gui;
/// GUI、CLI 和服务共用的默认局域网串流端口。
const DEFAULT_HOST_PORT: u16 = stream_proto::discovery::DEFAULT_HOST_PORT;

#[cfg(target_os = "windows")]
mod agent;
#[cfg(any(target_os = "windows", target_os = "macos"))]
mod host;
#[cfg(target_os = "windows")]
mod service;
mod platform;
mod prompt;
mod state;
mod update;

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use stream_client::{
    ClientOptions, ClientSessionSummary, DecodeSample, VideoSink, run_client_session,
};
use peerlink::{Event, Sink, Store};
use stream_proto::{
    Codec, CompletedFrame, Quality, VideoProfile, connect_lan,
    stream_transport_config,
};

#[derive(Parser)]
#[command(name = "ggyc", version, about = "GGYC 低延迟远程桌面与串流")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Command>,
    /// 开机自启用：不弹主窗口，只放托盘图标。已经在运行时什么都不做。
    #[arg(long, hide = true, global = true)]
    tray: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum SourceArg {
    Desktop,
    Test,
}

#[derive(Clone, Copy, ValueEnum)]
enum CaptureApiArg {
    Auto,
    Wgc,
    Dxgi,
}

#[derive(Clone, Copy, ValueEnum)]
enum CaptureModeArg {
    Event,
    Tick,
}

#[derive(Clone, Copy, ValueEnum)]
enum CodecArg {
    Auto,
    H264,
    Hevc,
}

impl From<CodecArg> for Option<Codec> {
    fn from(value: CodecArg) -> Self {
        match value {
            CodecArg::Auto => None,
            CodecArg::H264 => Some(Codec::H264),
            CodecArg::Hevc => Some(Codec::Hevc),
        }
    }
}

/// 延迟模式（见 `stream_proto::LatencyMode`）。
#[derive(Clone, Copy, ValueEnum)]
enum LatencyArg {
    Low,
    Balanced,
    Smooth,
}

impl From<LatencyArg> for stream_proto::LatencyMode {
    fn from(value: LatencyArg) -> Self {
        match value {
            LatencyArg::Low => Self::LowLatency,
            LatencyArg::Balanced => Self::Balanced,
            LatencyArg::Smooth => Self::Smooth,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum QualityArg {
    Standard,
    High,
}

impl From<QualityArg> for Quality {
    fn from(value: QualityArg) -> Self {
        match value {
            QualityArg::Standard => Quality::Standard,
            QualityArg::High => Quality::High,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum ServiceAction {
    /// 由服务管理器调用
    Run,
    /// 安装并启动（需要管理员权限）
    Install,
    /// 停止并删除（数据目录保留）
    Uninstall,
    /// 看是否装了、在不在运行
    Status,
}

#[derive(Clone, Copy, ValueEnum)]
enum TaskAction {
    Install,
    Remove,
}

#[derive(Subcommand)]
enum Command {
    /// 启动桌面图形界面（不带子命令直接运行程序时默认进入）。
    Gui,
    /// 内部用：在单独的进程里扫描 GStreamer 插件、写好缓存就退出（图形界面进程里扫会扫坏 NVENC）。
    #[command(hide = true)]
    ScanGstPlugins,
    /// 安装包用：登记或删除“以管理员权限启动”的计划任务（需要管理员权限）。
    #[command(hide = true)]
    ElevationTask {
        #[arg(value_enum)]
        action: TaskAction,
    },
    /// 系统服务（开机未登录、锁屏和 UAC 确认框时也能被控），见 src/service.rs。
    #[command(hide = true)]
    Service {
        #[arg(value_enum)]
        action: ServiceAction,
    },
    /// 内部用：系统服务在用户会话里起的 SYSTEM 代理进程，当被控端。
    #[command(hide = true)]
    Agent {
        #[arg(long, hide = true)]
        stop_event: Option<String>,
        #[arg(long, hide = true, default_value_t = 0)]
        gpu_cooldown_secs: u64,
    },
    /// 内部用：系统服务的代理在没有界面连着时，用它弹窗问临时连接请求。
    /// 退出码 10 表示允许，11 表示拒绝（含超时、关掉弹窗）。
    #[command(hide = true)]
    PromptAllow {
        #[arg(long, allow_hyphen_values = true)]
        peer: String,
        #[arg(long)]
        timeout: u32,
    },
    /// 内部用：以登录用户身份读取，只用普通权限修改文件，见 src/files/worker.rs。
    #[command(hide = true)]
    FileWorker {
        #[arg(long)]
        pipe: String,
        #[arg(long)]
        parent: u32,
    },
    /// 设备配对。不带参数：显示配对码并等待对方；带配对码：向显示配对码的设备发起配对。
    /// 配对期间本机的主机程序不能同时运行。
    Pair {
        /// 对方显示的配对码
        code: Option<String>,
        /// 本机在对方设备列表里显示的名字（默认用主机名）
        #[arg(long)]
        name: Option<String>,
    },
    /// 列出已配对的设备。
    Devices,
    /// 从设备列表里删除一台设备（按名字或设备 ID 前缀）。
    Unpair { device: String },
    /// 网络诊断：信令是否在线、局域网地址、公网地址与 NAT 类型。
    Doctor,
    /// 编码器诊断：列出本机每个硬件编码器的属性和取值范围，并把每个编码器各试跑几秒，
    /// 结果写进日志（默认跑完自动用记事本打开）。
    ProbeEncoders {
        /// 每个编码器每种格式跑几秒
        #[arg(long, default_value_t = 8)]
        seconds: u64,
        /// 只用 1440p60 静止测试图检查码率和填充，不采集桌面，不打开记事本
        #[arg(long)]
        static_only: bool,
    },
    /// 启动主机端：等待局域网直连，以及已配对设备经打洞建立的直连。
    Host {
        #[arg(long, default_value_t = format!("0.0.0.0:{DEFAULT_HOST_PORT}"))]
        bind: String,
        #[arg(long, value_enum, default_value = "desktop")]
        source: SourceArg,
        /// 允许已配对的控制端接收 Mac 系统声音，不采集麦克风。
        #[cfg(target_os = "macos")]
        #[arg(long)]
        system_audio: bool,
        #[arg(long, default_value_t = -1)]
        monitor: i32,
        #[arg(long, value_enum, default_value = "auto")]
        capture_api: CaptureApiArg,
        #[arg(long, value_enum, default_value = "event")]
        capture_mode: CaptureModeArg,
        #[arg(long, default_value_t = 1080)]
        height: u16,
        #[arg(long, default_value_t = 60)]
        fps: u8,
        #[arg(long, value_enum, default_value = "standard")]
        quality: QualityArg,
        #[arg(long)]
        bitrate: Option<u32>,
        #[arg(long)]
        max_qp: Option<i32>,
        /// 每隔多少秒固定发一个关键帧；0（默认）表示不定时发，只在控制端请求时发
        #[arg(long, default_value_t = 0)]
        keyframe_interval: u32,
        #[arg(long)]
        plugin_dir: Option<PathBuf>,
        /// 只接受局域网 IP 直连，不上线等待已配对设备
        #[arg(long)]
        no_p2p: bool,
        /// 调试用，跳过局域网配对检查。Windows 会允许网络中的任何设备控制本机。
        /// Mac 只对 --source test 的合成画面开放此选项。默认只放行已配对设备
        #[arg(long)]
        allow_unpaired_lan: bool,
        /// 调试用：把收到的键鼠事件追加写到这个文件（会记录每一次按键，排查完就关掉）
        #[arg(long)]
        input_log: Option<PathBuf>,
        /// 以 JSON 行输出事件与会话摘要（stdout 只有 JSON，提示信息改走 stderr）
        #[arg(long)]
        json: bool,
    },
    /// 作为控制端连接主机：打开窗口显示画面，转发键鼠，播放主机的声音。
    Connect {
        /// 已配对设备的名字（经打洞直连，局域网和公网都可用），
        /// 或主机的 IP 地址，如 192.168.1.10、192.168.1.10:50680（局域网直连，会核对对方身份并提示是否为已配对设备）
        target: String,
        #[arg(long, default_value_t = 1080)]
        height: u16,
        #[arg(long, default_value_t = 60)]
        fps: u8,
        #[arg(long, value_enum, default_value = "standard")]
        quality: QualityArg,
        /// 视频编码：auto 按网络自动选（局域网 H.264，公网优先 HEVC），也可以指定 h264 / hevc
        #[arg(long, value_enum, default_value = "auto")]
        codec: CodecArg,
        #[arg(long, default_value_t = -1)]
        monitor: i32,
        #[arg(long, default_value_t = 0.0)]
        loss: f64,
        #[arg(long, default_value_t = 30)]
        jitter_ms: u64,
        #[arg(long)]
        no_display: bool,
        #[arg(long)]
        display_sync: bool,
        /// 启动时只观看、不把键鼠发给主机（之后可在窗口里按 Ctrl+Option+Shift+Z 切换，Windows 上默认是 Ctrl+左 Alt+Z）
        #[arg(long)]
        view_only: bool,
        /// 不传输主机的系统声音
        #[arg(long)]
        no_audio: bool,
        /// 测试用：在本机模拟一条这么快的限速线路（Mbps），超出的包直接丢掉，用来看自动调码率的表现。
        /// 会话窗口的“画质”菜单里也能改。
        #[arg(long)]
        bandwidth_limit_mbps: Option<f64>,
        /// 测试用：让主机用这个编码器，比如 amf:0、mf:1、qsv:0（主机日志里 `gpus: encoders` 那行有全部 id）。
        /// 会话窗口的“画质”菜单里也能改。
        #[arg(long)]
        encoder: Option<String>,
        /// 延迟模式：low 收齐就显示；balanced 多攒 20–50 ms 吸收抖动；
        /// smooth 多攒 50–150 ms（按线路抖动自动调，丢包时最多 450 ms），补发能多等几轮。会话窗口的“画质”菜单里也能改
        #[arg(long, value_enum, default_value = "low")]
        latency_mode: LatencyArg,
        /// 声音相对画面的偏移（毫秒，5 ms 一档）：正数声音更晚，负数声音更早（把画面推迟实现）。
        /// 会话窗口的“画质”菜单里也能调
        #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
        audio_offset_ms: i32,
        /// 测试用：在本机模拟更远的线路，往返延迟平均增加这么多毫秒，会自然起伏。会话窗口的“画质”菜单里也能改
        #[arg(long, default_value_t = 0)]
        sim_delay_ms: u32,
        /// 测试用：在本机模拟丢包，平均丢百分之几，会成串出现、时好时坏。会话窗口的“画质”菜单里也能改
        #[arg(long, default_value_t = 0.0)]
        sim_loss_pct: f64,
        /// 测试用：在本机模拟网络抖动，每个收到的包随机多等 0 到这么多毫秒（不乱序）
        #[arg(long, default_value_t = 0)]
        sim_jitter_ms: u32,
        #[arg(long)]
        frames: Option<u64>,
        #[arg(long)]
        json: bool,
        /// 控制端额外扫描的 GStreamer 插件目录。仅在启动时设置。
        #[arg(long, conflicts_with = "no_display")]
        plugin_dir: Option<PathBuf>,
    },
    /// 本机 QUIC 回环基准测试（测量采集、编码、传输、丢包恢复与硬解延迟）。
    Bench {
        #[arg(long, default_value_t = 180)]
        frames: u64,
        #[arg(long, value_enum, default_value = "desktop")]
        source: SourceArg,
        #[arg(long, value_enum, default_value = "auto")]
        capture_api: CaptureApiArg,
        #[arg(long, value_enum, default_value = "event")]
        capture_mode: CaptureModeArg,
        #[arg(long, default_value_t = 1080)]
        height: u16,
        #[arg(long, default_value_t = 60)]
        fps: u8,
        #[arg(long, value_enum, default_value = "standard")]
        quality: QualityArg,
        /// 视频编码：auto 按网络自动选（局域网 H.264，公网优先 HEVC），也可以指定 h264 / hevc
        #[arg(long, value_enum, default_value = "auto")]
        codec: CodecArg,
        #[arg(long, default_value_t = 0.0)]
        loss: f64,
        #[arg(long, default_value_t = 30)]
        jitter_ms: u64,
        #[arg(long)]
        switch_test: bool,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        plugin_dir: Option<PathBuf>,
    },
}

struct NullVideoSink {
    samples: Vec<DecodeSample>,
}

impl NullVideoSink {
    fn new() -> Self {
        Self {
            samples: Vec::new(),
        }
    }
}

impl VideoSink for NullVideoSink {
    fn supported_codecs(&self) -> Vec<Codec> {
        // 不解码，收到什么都只计数
        vec![Codec::H264, Codec::Hevc]
    }

    fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()> {
        self.samples.push(DecodeSample {
            frame_id: frame.frame_id,
            capture_ts_us: frame.capture_ts_us,
            decode_ms: 0.0,
            decoded_at: Instant::now(),
        });
        Ok(())
    }

    fn drain_decode_samples(&mut self) -> Vec<DecodeSample> {
        std::mem::take(&mut self.samples)
    }
}

/// 命令行里把 peerlink 的事件打印到 stderr。
fn cli_sink() -> Sink {
    Arc::new(|event| match event {
        Event::SignalingOffline => diag::warn!("app: signaling server unreachable, peers may not find this device"),
        Event::PairCode { code, expires_in_secs } => {
            diag::warn!("pair: pairing code {code} (valid for {} min, renewed automatically)", expires_in_secs / 60);
            diag::warn!("pair: on the other device run: ggyc pair {code}");
            diag::warn!("pair: waiting for peer to enter the code (Ctrl+C to cancel)");
        }
        Event::AwaitingApproval => diag::warn!("pair: peer found, waiting for peer to click \"Allow\""),
        Event::PairRejected { failures, max } => {
            diag::warn!("pair: rejected a pairing request with wrong code ({failures}/{max})")
        }
        Event::PairError { error } => diag::warn!("pair: pairing request error: {error}"),
        Event::Connecting { device } => diag::warn!("tunnel: contacting {device}"),
        Event::Punching => diag::warn!("tunnel: punching"),
        Event::Retrying { error } => diag::warn!("tunnel: retrying: {error}"),
        Event::Connected { device, addr } => diag::warn!("tunnel: direct connection to {device} established: {addr}"),
        Event::Unpaired { id } => diag::warn!("tunnel: rejected unpaired device {id}"),
        Event::TunnelFailed { device, error } => diag::warn!("tunnel: connection request from {device} failed:\n{error}"),
        _ => {}
    })
}

/// 装了系统服务时本机的被控身份（配对时告诉对方），没装时 `None`。
pub(crate) fn machine_host_id() -> Option<peerlink::EndpointId> {
    #[cfg(target_os = "windows")]
    return service::host_id();
    #[cfg(not(target_os = "windows"))]
    return None;
}

/// 配对、设备列表和网络诊断：两个平台通用。
fn run_peer_command(cmd: Command) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let store = Store::open()?;
    match cmd {
        Command::Pair { code, name } => {
            let name = name.unwrap_or_else(peerlink::host_name);
            let saved = rt.block_on(async {
                match code {
                    Some(code) => peerlink::pair::join(&store, machine_host_id(), &code, &name).await,
                    None => peerlink::pair::listen(&store, machine_host_id(), &name, &cli_sink()).await,
                }
            })?;
            println!("配对成功，对方已保存为：{saved}");
            // 装了系统服务时，允许谁连进来以服务那边的列表为准
            #[cfg(target_os = "windows")]
            if let Err(err) = service::check_installed().and_then(|installed| match installed {
                true => rt.block_on(agent::sync_devices(store.devices()?)),
                false => Ok(()),
            }) {
                diag::warn!("pair: syncing to the system service failed: {err:#}");
                println!("还没能告诉系统服务（{err:#}），以管理员身份打开一次 GG远程 后对方才能连进来。");
            }
            Ok(())
        }
        Command::Devices => {
            let devices = store.devices()?;
            if devices.is_empty() {
                println!("还没有配对的设备。在一台设备上执行 ggyc pair，在另一台上执行 ggyc pair <配对码>。");
            }
            for d in devices {
                println!("{}\t{}\t{}", d.name, d.id, d.platform.map_or("-", peerlink::Platform::label));
            }
            Ok(())
        }
        Command::Unpair { device } => {
            let target = store.find(&device)?;
            // 撤销以此刻为准，服务保留之后别的账户重新配对的记录。
            let at = peerlink::store::timestamp_ns().max(target.paired_at_ns);
            let ids: Vec<_> = std::iter::once(target.id).chain(target.controller_id).collect();
            #[cfg(target_os = "windows")]
            if service::check_installed().context("未能确认系统服务状态，本地记录已保留")? {
                rt.block_on(agent::revoke(ids.clone(), at)).context("服务授权撤销未获确认，本地记录已保留")?;
            }
            let entries: Vec<_> = ids.iter().map(|&id| (id, Some(at))).collect();
            store.remove_devices_at(&entries)?;
            println!("已删除：{}", target.name);
            Ok(())
        }
        Command::Doctor => {
            let report = rt.block_on(peerlink::doctor::run(&store))?;
            println!("{report}");
            Ok(())
        }
        _ => unreachable!("不是配对类命令"),
    }
}

/// 控制端的连接目标。
enum Target {
    /// 局域网 IP 直连：双向核对身份，但事先不知道对方该是谁，只提示对方是不是已配对设备；调试和测延迟时用
    Addr(SocketAddr),
    /// 已配对设备的名字：局域网能连就直接连，否则经信令找到对方并打洞直连
    Device(String),
}

fn parse_target(raw: &str) -> Target {
    match parse_target_addr(raw, DEFAULT_HOST_PORT) {
        Ok(addr) => Target::Addr(addr),
        Err(_) => Target::Device(raw.to_string()),
    }
}

/// 一条到主机的连接，以及维持它所需的端点。
struct Link {
    conn: quinn::Connection,
    /// `conn` 所在的端点
    endpoint: quinn::Endpoint,
    paired: bool,
    /// 打洞打通时才有（局域网直连没有信令端点）
    p2p: Option<(peerlink::punch::Tunnel, peerlink::tunnel::Endpoint)>,
}

impl Link {
    async fn open(target: &Target) -> Result<Self> {
        match target {
            Target::Addr(addr) => {
                let (ep, conn) = connect_lan(*addr).await?;
                // 出示本机身份；没配对过时对方可能要弹窗确认
                let store = Store::open()?;
                let host = peerlink::lan_auth::prove(&conn, &store.secret_key()?, &peerlink::host_name()).await?;
                // 对方身份已核对；按 IP 直连不知道事先该是谁，只能提示是不是已配对的设备
                let paired = match host.paired(&store)? {
                    Some(d) => {
                        diag::warn!("connect: host verified as paired device {} ({})", d.name, host.id);
                        true
                    }
                    None => {
                        diag::warn!(
                            "connect: host {addr} is NOT a paired device (claims name {:?}, id {}); make sure this is the machine you meant",
                            host.name,
                            host.id
                        );
                        false
                    }
                };
                Ok(Self { conn, endpoint: ep, paired, p2p: None })
            }
            Target::Device(name) => {
                let store = Store::open()?;
                let device = store.find(name)?;
                if device.controller_only() {
                    bail!("{}", backend::controller_only_note(&device));
                }
                // 局域网直连时不会创建信令端点
                let mut signal = None;
                let connected = peerlink::tunnel::connect_prefer_lan_report(
                    &store,
                    device.id,
                    &peerlink::host_name(),
                    stream_proto::discovery::connect_candidate(&device.id.to_string(), None),
                    async {
                        let endpoint = peerlink::tunnel::bind_client(&store).await?;
                        signal = Some(endpoint.clone());
                        Ok(endpoint)
                    },
                    stream_transport_config(),
                    &cli_sink(),
                )
                .await;
                match connected {
                    Ok((tunnel, report)) => {
                        match report {
                            Some(report) => diag::warn!("tunnel: {report}"),
                            None => diag::warn!("tunnel: LAN direct to {}, no punching", tunnel.peer_addr()),
                        }
                        Ok(Self {
                            conn: tunnel.conn.clone(), endpoint: tunnel.endpoint.clone(), paired: true,
                            p2p: signal.map(|signal| (tunnel, signal)),
                        })
                    }
                    Err(err) => {
                        if let Some(endpoint) = signal {
                            endpoint.close().await;
                        }
                        Err(err)
                    }
                }
            }
        }
    }

    async fn close(self) {
        self.conn.close(0u32.into(), b"done");
        if let Some((tunnel, endpoint)) = self.p2p {
            tunnel.close().await;
            endpoint.close().await;
        } else {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.endpoint.wait_idle()).await;
        }
    }
}

fn parse_target_addr(raw: &str, default_port: u16) -> Result<SocketAddr> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    if let Ok(ip) = raw.parse::<std::net::IpAddr>() {
        return Ok(SocketAddr::new(ip, default_port));
    }
    let with_port = format!("{raw}:{default_port}");
    with_port
        .parse::<SocketAddr>()
        .with_context(|| format!("无效地址 {raw}（示例: 192.168.1.10 或 192.168.1.10:50680）"))
}

/// 命令行里的模拟网络参数。
fn network_sim(limit_mbps: Option<f64>, delay_ms: u32, loss_pct: f64) -> Result<stream_proto::netsim::NetworkSim> {
    if delay_ms > 2000 || !(0.0..=30.0).contains(&loss_pct) {
        bail!("--sim-delay-ms 不能超过 2000，--sim-loss-pct 必须在 0..=30 之间");
    }
    Ok(stream_proto::netsim::NetworkSim {
        delay_ms,
        loss_permille: (loss_pct * 10.0).round() as u32,
        limit_kbps: limit_mbps.map(|m| (m * 1000.0).max(100.0) as u32),
        ..Default::default()
    })
}

fn build_profile(height: u16, fps: u8, quality: QualityArg) -> Result<VideoProfile> {
    let profile = VideoProfile {
        height,
        fps,
        quality: quality.into(),
        codec: Codec::H264,
    };
    if !profile.is_valid() {
        bail!("不支持的档位参数: height={height}（可选 720/1080/1440/2160）, fps={fps}（可选 30/60/90/120/144）");
    }
    Ok(profile)
}

#[cfg(target_os = "windows")]
fn resolve_plugin_dir(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = explicit {
        return Ok(dir);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let beside = parent.join("plugins");
        if beside.is_dir() {
            return Ok(beside);
        }
    }
    let workspace_plugins = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("native/build/plugins");
    if workspace_plugins.is_dir() {
        return Ok(workspace_plugins);
    }
    let rel = PathBuf::from("native/build/plugins");
    if rel.is_dir() {
        return Ok(rel);
    }
    bail!("找不到自建 GStreamer 插件目录，请先运行 native/build.ps1 或通过 --plugin-dir 指定")
}

fn print_summary(summary: &ClientSessionSummary, json: bool) -> Result<()> {
    diag::log!("app: session summary {}", serde_json::to_string(summary).unwrap_or_default());
    if json {
        println!("{}", serde_json::to_string_pretty(summary)?);
        return Ok(());
    }
    println!(
        "decoded={} delivered={} dropped={} rx_mbps={:.2}",
        summary.frames_decoded, summary.frames_delivered, summary.frames_dropped, summary.rx_mbps
    );
    println!(
        "packets recv={} lost_raw={} fec_rec={} rtx_rec={} net_loss={} final_loss={} kf_req={}",
        summary.packets_received,
        summary.packets_lost_raw,
        summary.packets_recovered_fec,
        summary.packets_recovered_rtx,
        summary
            .net_loss_pct
            .map_or("—".into(), |v| format!("{v:.2}%")),
        summary
            .final_loss_pct
            .map_or("—".into(), |v| format!("{v:.2}%")),
        summary.keyframe_requests_sent,
    );
    println!(
        "latency_ms capture_med={} encode_med={} rtt_med={} decode_med={} decode_p95={} cap_to_dec_med={} cap_to_dec_p95={} dec_to_present_med={} longest_gap_ms={:.2} freezes_over_100ms={}",
        fmt_opt(summary.capture_ms_median),
        fmt_opt(summary.encode_ms_median),
        fmt_opt(summary.rtt_ms_median),
        fmt_opt(summary.decode_ms_median),
        fmt_opt(summary.decode_ms_p95),
        fmt_opt(summary.capture_to_decode_ms_median),
        fmt_opt(summary.capture_to_decode_ms_p95),
        fmt_opt(summary.decode_to_present_ms_median),
        summary.longest_decoded_gap_ms,
        summary.freeze_over_100ms_count,
    );
    Ok(())
}

fn fmt_opt(v: Option<f64>) -> String {
    v.map_or("—".into(), |ms| format!("{ms:.2}"))
}

/// 命令行主机核对过、只差答复的局域网连接：连接、显示用的对方名字、待答复的握手。
#[cfg(any(target_os = "windows", target_os = "macos"))]
type CliLanAdmitted = host::Accepted;

/// 命令行主机的局域网准入：完成握手、双向核对身份。已配对设备通过；没配对的默认拒绝，
/// 只有 `--allow-unpaired-lan` 时放行（命令行主机没有确认窗口）。拒绝时已经答复并断开。
#[cfg(any(target_os = "windows", target_os = "macos"))]
async fn cli_admit_lan(
    inc: quinn::Incoming, allow_unpaired: bool, store: Store, files: Arc<files::host::FileHost>,
) -> Option<CliLanAdmitted> {
    let addr = inc.remote_address();
    let conn = match tokio::time::timeout(std::time::Duration::from_secs(10), inc).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            diag::warn!("host: handshake failed: {err:#}");
            return None;
        }
        Err(_) => {
            diag::warn!("host: handshake from {addr} timed out");
            return None;
        }
    };
    let identified = peerlink::lan_auth::identify(&conn, &store, &peerlink::host_name()).await;
    let hs = match identified {
        Ok(hs) => hs,
        Err(err) => {
            diag::warn!("host: LAN connection from {addr} rejected: {err:#}");
            conn.close(1u32.into(), b"identify failed");
            return None;
        }
    };
    let (peer, paired, peer_id) = match &hs.peer {
        peerlink::lan_auth::LanPeer::Paired(d) => (format!("{} ({addr})", d.name), true, Some(d.id)),
        peerlink::lan_auth::LanPeer::Unpaired { id, name } => {
            if !allow_unpaired || stream_proto::quic::paired_lan_only(&conn) {
                diag::warn!("host: refused unpaired LAN connection from {addr}: {name} {id} (pair first, or start with --allow-unpaired-lan)");
                let _ = hs.finish(false, "对方只接受已配对的设备，请先配对").await;
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                conn.close(1u32.into(), b"refused");
                return None;
            }
            (format!("{name} ({addr}, unpaired {id})"), false, None)
        }
    };
    hs.finish(true, "").await.ok()?;
    // 没配对的传文件连接在上面已经拒绝（它只接受已配对的设备）
    if stream_proto::quic::is_files(&conn) {
        files.serve(conn, peer_id?, None);
        return None;
    }
    host::open_control(conn, peer, None, false, paired, peer_id).await
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn run_host_command(cmd: Command) -> Result<()> {
    #[cfg(target_os = "windows")]
    use media_win::{WinPipelineFactory, init_gstreamer, verify_plugins_loaded};
    use stream_host::{
        CaptureApi, CaptureMode, CaptureSource, HostSessionConfig,
    };
    use stream_proto::LanServer;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    match cmd {
        Command::Host {
            bind,
            source,
            #[cfg(target_os = "macos")]
            system_audio,
            monitor,
            capture_api,
            capture_mode,
            height,
            fps,
            quality,
            bitrate,
            max_qp,
            keyframe_interval,
            plugin_dir,
            no_p2p,
            allow_unpaired_lan,
            input_log,
            json,
        } => {
            #[cfg(target_os = "windows")]
            media_win::init_dpi_awareness();
            // --json 时 stdout 只输出 JSON 行，人类可读的提示改走 stderr
            let info = |msg: String| {
                if json {
                    diag::warn!("host: {msg}");
                } else {
                    println!("{msg}");
                    diag::log!("host: {msg}");
                }
            };
            let emit = |value: serde_json::Value| {
                if json {
                    println!("{value}");
                }
            };

            #[cfg(target_os = "windows")]
            let new_factory = {
                let pdir = resolve_plugin_dir(plugin_dir)?;
                init_gstreamer(&pdir)?;
                let (sc_path, amf_path) = verify_plugins_loaded()?;
                info(format!("plugins loaded\n  capture: {}\n  encoder: {}", sc_path.display(), amf_path.display()));
                || Arc::new(WinPipelineFactory)
            };
            #[cfg(target_os = "macos")]
            let new_factory = {
                if !matches!(capture_api, CaptureApiArg::Auto) || !matches!(capture_mode, CaptureModeArg::Event)
                    || plugin_dir.is_some() || max_qp.is_some() || input_log.is_some() {
                    bail!("Mac 使用 ScreenCaptureKit 和 VideoToolbox，不支持 Windows 采集、插件、QP 或输入日志选项");
                }
                let src = match source {
                    SourceArg::Test => CaptureSource::Test,
                    SourceArg::Desktop => CaptureSource::Desktop,
                };
                if allow_unpaired_lan && src == CaptureSource::Desktop {
                    bail!("Mac 命令行共享真实桌面只接受已配对设备；临时连接请在图形界面确认");
                }
                if system_audio && src != CaptureSource::Desktop {
                    bail!("合成测试画面不能采集 Mac 系统声音");
                }
                media_mac::host::check_host(src)?;
                info("ScreenCaptureKit + Apple VideoToolbox".into());
                // 一个 factory 只有一路声音订阅，几台同时连入时每个会话要各用一个，只共用开关
                let audio = system_audio.then(|| Arc::new(std::sync::atomic::AtomicBool::new(true)));
                move || {
                    let factory = media_mac::host::MacPipelineFactory::default();
                    Arc::new(match &audio {
                        Some(audio) => factory.with_system_audio(audio.clone()),
                        None => factory,
                    })
                }
            };

            let profile = build_profile(height, fps, quality)?;
            let bind_addr = parse_target_addr(&bind, DEFAULT_HOST_PORT)?;
            let monitors = stream_host::VideoPipelineFactory::enumerate_monitors(new_factory().as_ref());
            info(format!("monitors found: {}", monitors.len()));
            for m in &monitors {
                info(format!(
                    "  monitor [{}] {} {}x{}{}",
                    m.index,
                    m.name,
                    m.width,
                    m.height,
                    if m.is_primary { " primary" } else { "" }
                ));
            }

            let cfg = HostSessionConfig {
                source: match source {
                    SourceArg::Desktop => CaptureSource::Desktop,
                    SourceArg::Test => CaptureSource::Test,
                },
                capture_api: match capture_api {
                    CaptureApiArg::Auto => CaptureApi::Auto,
                    CaptureApiArg::Wgc => CaptureApi::Wgc,
                    CaptureApiArg::Dxgi => CaptureApi::Dxgi,
                },
                capture_mode: match capture_mode {
                    CaptureModeArg::Event => CaptureMode::Event,
                    CaptureModeArg::Tick => CaptureMode::Tick,
                },
                default_monitor: monitor,
                default_profile: profile,
                bitrate_override_kbps: bitrate,
                max_qp_override: max_qp,
                keyframe_interval_secs: keyframe_interval,
                input_log,
                ..Default::default()
            };

            rt.block_on(async move {
                // 端口被占用或被系统保留（装了 Hyper-V、WSL 的机器常见）时让系统另挑一个，不直接退出：
                // 已配对设备走公网打洞用不到这个端口，只有局域网按 IP 直连才需要知道它。
                let server = match LanServer::bind(bind_addr) {
                    Ok(server) => server,
                    Err(err) if bind_addr.port() != 0 => {
                        let fallback = SocketAddr::new(bind_addr.ip(), 0);
                        let server = LanServer::bind(fallback).with_context(|| format!("{err:#}；换端口也失败"))?;
                        diag::warn!(
                            "host: port {} unavailable ({err:#}), using {} instead; LAN direct-by-IP must use the new port",
                            bind_addr.port(),
                            server.local_addr().port()
                        );
                        server
                    }
                    Err(err) => return Err(err),
                };
                info(format!("host ready, listening on {} (Ctrl+C to stop)", server.local_addr()));
                #[cfg(target_os = "windows")]
                if !media_win::input::is_elevated() {
                    info(
                        "note: host is not elevated; remote input cannot reach admin windows or apps running as admin. Start the host from an elevated terminal if needed"
                            .to_string(),
                    );
                }
                // 已配对设备经信令找到本机后打洞直连；信令端点起不来时只保留局域网 IP 直连
                let lan_store = Store::open()?;
                let slots = Arc::new(host::Slots::new(host::SessionLease::default_name(&lan_store)));
                let quit = tokio_util::sync::CancellationToken::new();
                let files = files::host::FileHost::new(lan_store.clone(), Default::default(), quit.child_token(), {
                    let slots = slots.clone();
                    move || slots.traffic()
                });
                let mut p2p = host::PairedHost::new(lan_store.clone(), cli_sink(), slots.clone(), files.clone(), {
                    let store = lan_store.clone();
                    move || {
                        let store = store.clone();
                        Box::pin(async move { peerlink::tunnel::bind_host(&store).await })
                    }
                });
                if !no_p2p {
                    p2p.ensure_bound().await;
                    if let Some(endpoint) = p2p.endpoint() {
                        let paired = lan_store.devices().map(|d| d.len()).unwrap_or(0);
                        info(format!("listening for paired devices paired={paired} device_id={}", endpoint.id()));
                    }
                }
                emit(serde_json::json!({
                    "event": "ready",
                    "listen": server.local_addr().to_string(),
                    "device_id": p2p.endpoint().map(|ep| ep.id().to_string()),
                    "monitors": monitors,
                }));
                if allow_unpaired_lan {
                    #[cfg(target_os = "windows")]
                    diag::warn!("host: --allow-unpaired-lan is on: any device on the LAN can connect and control this machine");
                    #[cfg(target_os = "macos")]
                    diag::warn!("host: --allow-unpaired-lan is on: unpaired devices can view the test pattern");
                }
                let mut lan_pending: tokio::task::JoinSet<Option<CliLanAdmitted>> = tokio::task::JoinSet::new();
                // 每个控制端一个任务；结束时返回它的名字和结果
                let mut sessions = tokio::task::JoinSet::new();
                let report_ended = |ended: Result<(String, Result<stream_host::HostSessionSummary>), tokio::task::JoinError>| match ended {
                    Ok((peer, Ok(summary))) => {
                        info(format!("session end peer={peer} {summary:?}"));
                        emit(serde_json::json!({ "event": "session_end", "peer": peer, "ok": true, "summary": summary }));
                    }
                    Ok((peer, Err(err))) => {
                        diag::warn!("host: session with {peer} ended with error: {err:#}");
                        emit(serde_json::json!({ "event": "session_end", "peer": peer, "ok": false, "error": format!("{err:#}") }));
                    }
                    Err(err) => diag::warn!("host: session task panicked: {err}"),
                };
                'accept: loop {
                    // 三个来源：Ctrl+C、局域网 IP 直连、已配对设备的打洞直连
                    let accepted = tokio::select! {
                        _ = tokio::signal::ctrl_c() => break 'accept,
                        incoming = server.accept() => {
                            let Some(inc) = incoming else { break 'accept };
                            // 握手和核对身份放到单独的任务里，慢连接卡不住 Ctrl+C 和别的接入
                            if lan_pending.len() >= 8 || slots.testing() {
                                inc.refuse();
                            } else {
                                lan_pending.spawn(cli_admit_lan(inc, allow_unpaired_lan, lan_store.clone(), files.clone()));
                            }
                            continue 'accept;
                        }
                        Some(joined) = lan_pending.join_next(), if !lan_pending.is_empty() => {
                            joined.ok().flatten()
                        }
                        candidate = p2p.accept(), if !no_p2p => candidate,
                        Some(ended) = sessions.join_next(), if !sessions.is_empty() => {
                            report_ended(ended);
                            continue;
                        }
                    };
                    let Some(accepted) = accepted else { continue };
                    let slot = match slots.admit(&accepted) {
                        Ok(slot) => slot,
                        Err(reason) => {
                            diag::warn!("host: refused connection from {}: {reason}", accepted.peer);
                            accepted.conn.close(1u32.into(), &stream_proto::host_ended_reason("busy"));
                            if let Some(tunnel) = accepted.tunnel {
                                tokio::spawn(tunnel.close());
                            }
                            continue;
                        }
                    };
                    let host::Accepted { conn, peer, tunnel, paired, peer_id, opened, .. } = accepted;
                    let is_probe = opened.is_probe();
                    if is_probe {
                        p2p.cancel_negotiation();
                        host::refuse_pending_lan(&mut lan_pending);
                    }
                    info(format!("controller connected peer={peer}"));
                    emit(serde_json::json!({ "event": "connected", "peer": peer }));
                    let (session_factory, mut session_cfg) = (new_factory(), cfg.clone());
                    session_cfg.allow_clipboard = paired;
                    let check_store = lan_store.clone();
                    session_cfg.clipboard_allowed_check = peer_id.map(|pid| {
                        Arc::new(move || check_store.find_by_id(pid).ok().flatten().is_some())
                            as Arc<dyn Fn() -> bool + Send + Sync>
                    });
                    let (quit, store) = (quit.clone(), lan_store.clone());
                    sessions.spawn(async move {
                        // Ctrl+C 时先关闭连接，让会话正常拆除管线后再退出
                        let session_conn = conn.clone();
                        let mut session = tokio::spawn(async move {
                            if is_probe {
                                stream_proto::probe::serve(session_conn, opened.tx, opened.rx).await?;
                                return anyhow::Ok(stream_host::HostSessionSummary::default());
                            }
                            stream_host::run_host_session_with(session_conn, opened, session_factory, session_cfg).await
                        });
                        let stopped = async {
                            tokio::select! {
                                _ = quit.cancelled() => "exit",
                                _ = host::until_unpaired(&store, peer_id) => "unpaired",
                            }
                        };
                        let res = tokio::select! {
                            res = &mut session => res,
                            why = stopped => {
                                conn.close(0u32.into(), &stream_proto::host_ended_reason(why));
                                session.await
                            }
                        };
                        conn.close(0u32.into(), b"done");
                        drop(slot);
                        if let Some(tunnel) = tunnel {
                            tokio::spawn(tunnel.close());
                        }
                        (peer, res.map_err(anyhow::Error::from).flatten())
                    });
                }
                quit.cancel();
                while let Some(ended) = sessions.join_next().await {
                    report_ended(ended);
                }
                info("exit signal received, shutting down host".into());
                if let Some(endpoint) = p2p.endpoint() {
                    endpoint.close().await;
                }
                server.close();
                Ok::<(), anyhow::Error>(())
            })?;
            Ok(())
        }

        _ => unreachable!("仅处理 host"),
    }
}

#[cfg(target_os = "windows")]
fn run_windows_command(cmd: Command) -> Result<()> {
    use media_win::{WinPipelineFactory, WinVideoDecoder, init_gstreamer};
    use stream_host::{
        CaptureApi, CaptureMode, CaptureSource, HostSessionConfig, run_host_session,
    };
    use stream_proto::LanServer;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    match cmd {
        Command::Host { .. } => unreachable!("host 已在 run_platform_command 处理"),
        Command::Connect {
            target,
            height,
            fps,
            quality,
            codec,
            monitor,
            loss,
            jitter_ms,
            no_display,
            display_sync: _,
            view_only,
            no_audio,
            bandwidth_limit_mbps,
            encoder,
            latency_mode,
            audio_offset_ms,
            sim_delay_ms,
            sim_loss_pct,
            sim_jitter_ms,
            frames,
            json,
            plugin_dir: _,
        } => {
            if !(0.0..=0.2).contains(&loss) {
                bail!("--loss 必须在 0.0..=0.2 之间");
            }
            let network_sim = network_sim(bandwidth_limit_mbps, sim_delay_ms, sim_loss_pct)?;
            let target = parse_target(&target);
            let profile = build_profile(height, fps, quality)?;
            let sink: Box<dyn VideoSink> = if no_display {
                Box::new(NullVideoSink::new())
            } else {
                // 窗口坐标和光标大小都按物理像素算
                media_win::init_dpi_awareness();
                media_win::init_gstreamer_client()?;
                Box::new(media_win::WinVideoSink::new("GGYC", !view_only)?)
            };
            let opts = ClientOptions {
                desired_profile: profile,
                desired_monitor: monitor,
                jitter_ms,
                simulated_loss: loss,
                max_frames: frames,
                // Windows 的 D3D11 H.264 解码器会多压一帧才输出（实测解码耗时 16.7 ms，HEVC 是 0.1 ms），
                // 所以没指定编码时在 Windows 上优先用 HEVC；主机不支持时协商会退回 H.264。
                preferred_codec: Option::<Codec>::from(codec).or(Some(Codec::Hevc)),
                audio: !no_display && !no_audio,
                network_sim,
                encoder,
                latency_mode: latency_mode.into(),
                audio_offset_ms,
                simulated_jitter_ms: sim_jitter_ms,
                ..Default::default()
            };
            let summary = rt.block_on(async move {
                let link = Link::open(&target).await?;
                let mut opts = opts;
                opts.allow_clipboard = link.paired;
                let res = run_client_session(&link.endpoint, link.conn.clone(), sink, opts).await;
                link.close().await;
                res
            })?;
            print_summary(&summary, json)
        }

        Command::ProbeEncoders { seconds, static_only } => {
            init_gstreamer(&resolve_plugin_dir(None)?)?;
            if static_only {
                eprintln!("正在用静止测试图检测编码器……");
                media_win::probe::probe_static_encoders(seconds);
            } else {
                eprintln!("正在检测编码器，大约要一两分钟……");
                media_win::probe::probe_encoders(seconds);
            }
            if let Some(path) = diag::current_path() {
                eprintln!("报告：{}", path.display());
                if !static_only {
                    let _ = std::process::Command::new("notepad.exe").arg(&path).spawn();
                }
            }
            Ok(())
        }
        Command::Bench {
            frames,
            source,
            capture_api,
            capture_mode,
            height,
            fps,
            quality,
            codec,
            loss,
            jitter_ms,
            switch_test,
            json,
            plugin_dir,
        } => {
            if !(0.0..=0.2).contains(&loss) {
                bail!("--loss 必须在 0.0..=0.2 之间");
            }
            let pdir = resolve_plugin_dir(plugin_dir)?;
            init_gstreamer(&pdir)?;
            let profile = build_profile(height, fps, quality)?;
            let factory = Arc::new(WinPipelineFactory);
            let host_cfg = HostSessionConfig {
                source: match source {
                    SourceArg::Desktop => CaptureSource::Desktop,
                    SourceArg::Test => CaptureSource::Test,
                },
                capture_api: match capture_api {
                    CaptureApiArg::Auto => CaptureApi::Auto,
                    CaptureApiArg::Wgc => CaptureApi::Wgc,
                    CaptureApiArg::Dxgi => CaptureApi::Dxgi,
                },
                capture_mode: match capture_mode {
                    CaptureModeArg::Event => CaptureMode::Event,
                    CaptureModeArg::Tick => CaptureMode::Tick,
                },
                default_profile: profile,
                keyframe_interval_secs: 2,
                ..Default::default()
            };
            let bench_codec = Option::<Codec>::from(codec).unwrap_or(Codec::H264);
            let switch_schedule = if switch_test {
                vec![
                    (
                        (frames / 3).max(20),
                        VideoProfile {
                            height: 720,
                            fps,
                            quality: Quality::High,
                            codec: bench_codec,
                        },
                    ),
                    ((frames * 2 / 3).max(40), VideoProfile { codec: bench_codec, ..profile }),
                ]
            } else {
                Vec::new()
            };
            let opts = ClientOptions {
                desired_profile: profile,
                jitter_ms,
                simulated_loss: loss,
                max_frames: Some(frames),
                switch_schedule,
                preferred_codec: codec.into(),
                ..Default::default()
            };

            let summary = rt.block_on(async move {
                let server = LanServer::bind("127.0.0.1:0".parse().unwrap())?;
                let addr = server.local_addr();
                let host_handle = tokio::spawn(async move {
                    let inc = server.accept().await.context("accept failed")?;
                    let conn = inc.await?;
                    run_host_session(conn, factory, host_cfg).await
                });

                let decoder = Box::new(WinVideoDecoder::new()?);
                let (ep, conn) = connect_lan(addr).await?;
                let summary = run_client_session(&ep, conn.clone(), decoder, opts).await?;
                conn.close(0u32.into(), b"bench-done");
                ep.wait_idle().await;
                let _ = host_handle.await;
                Ok::<ClientSessionSummary, anyhow::Error>(summary)
            })?;
            print_summary(&summary, json)
        }
        Command::Gui
        | Command::FileWorker { .. }
        | Command::ScanGstPlugins
        | Command::ElevationTask { .. }
        | Command::Service { .. }
        | Command::Agent { .. }
        | Command::PromptAllow { .. }
        | Command::Pair { .. }
        | Command::Devices
        | Command::Unpair { .. }
        | Command::Doctor => {
            unreachable!("GUI 与配对类命令在 main 里已经处理")
        }
    }
}

#[cfg(target_os = "macos")]
fn run_macos_command(cmd: Command) -> Result<()> {
    match cmd {
        Command::Connect {
            target,
            height,
            fps,
            quality,
            codec,
            monitor,
            loss,
            jitter_ms,
            no_display,
            display_sync,
            view_only,
            no_audio,
            bandwidth_limit_mbps,
            encoder,
            latency_mode,
            audio_offset_ms,
            sim_delay_ms,
            sim_loss_pct,
            sim_jitter_ms,
            frames,
            json,
            plugin_dir: _,
        } => {
            if !(0.0..=0.2).contains(&loss) {
                bail!("--loss 必须在 0.0..=0.2 之间");
            }
            let network_sim = network_sim(bandwidth_limit_mbps, sim_delay_ms, sim_loss_pct)?;
            let target = parse_target(&target);
            let profile = build_profile(height, fps, quality)?;
            let opts = ClientOptions {
                desired_profile: profile,
                desired_monitor: monitor,
                jitter_ms,
                simulated_loss: loss,
                max_frames: frames,
                preferred_codec: codec.into(),
                show_present_row: !no_display,
                audio: !no_display && !no_audio,
                network_sim,
                encoder,
                latency_mode: latency_mode.into(),
                audio_offset_ms,
                simulated_jitter_ms: sim_jitter_ms,
                ..Default::default()
            };
            let summary = media_mac::run_with_appkit(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()?;
                let sink: Box<dyn VideoSink> = if no_display {
                    Box::new(NullVideoSink::new())
                } else {
                    Box::new(media_mac::MacVideoSink::new("GGYC", display_sync, !view_only)?)
                };
                rt.block_on(async move {
                    let link = Link::open(&target).await?;
                    let mut opts = opts;
                    opts.allow_clipboard = link.paired;
                    let res = run_client_session(&link.endpoint, link.conn.clone(), sink, opts).await;
                    link.close().await;
                    res
                })
            })?;
            print_summary(&summary, json)
        }
        Command::Host { .. } => unreachable!("host 已在 run_platform_command 处理"),
        Command::Bench { .. } | Command::ProbeEncoders { .. } => {
            bail!("bench 与 probe-encoders 仅适用于 Windows。Mac 可用 host --source test 测试编码")
        }
        Command::Gui
        | Command::FileWorker { .. }
        | Command::ScanGstPlugins
        | Command::ElevationTask { .. }
        | Command::Service { .. }
        | Command::Agent { .. }
        | Command::PromptAllow { .. }
        | Command::Pair { .. }
        | Command::Devices
        | Command::Unpair { .. }
        | Command::Doctor => {
            unreachable!("GUI 与配对类命令在 main 里已经处理")
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn run_other_command(_cmd: Command) -> Result<()> {
    bail!("当前仅支持 Windows 和 macOS")
}

/// 两个入口（`src/bin/ggyc.rs`、`src/bin/ggyc-cli.rs`）共用的主函数。
pub fn run() -> Result<()> {
    // 打洞用的 UDP 不经过 HTTP 代理，而信令请求走系统代理时常常失败。
    // SAFETY: 此时还没有创建任何其他线程。
    unsafe { peerlink::ignore_system_proxy() };
    #[cfg(target_os = "macos")]
    // SAFETY: 同上，必须在 AppKit、Tokio 和 GStreamer 启动前设置。
    unsafe { media_mac::prepare_bundle_env()? };
    let cli = Cli::parse();
    let mut to_tray = cli.tray;
    // 不带参数启动（双击、开始菜单、开机自启）；终端里明确写 `ggyc gui` 的不换成管理员进程
    let plain_launch = cli.cmd.is_none();
    let cmd = cli.cmd.unwrap_or(Command::Gui);
    if matches!(cmd, Command::ScanGstPlugins) {
        #[cfg(target_os = "windows")]
        return unsafe { media_win::scan_gst_plugins() };
        #[cfg(target_os = "macos")]
        return media_mac::check_plugins();
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    if matches!(cmd, Command::Service { .. } | Command::Agent { .. } | Command::ElevationTask { .. }) {
        bail!("Mac 的被控功能在当前登录用户的应用里运行，不支持 Windows 系统服务");
    }
    if let Command::PromptAllow { peer, timeout } = &cmd {
        start_log(&cmd);
        let allow = gui::run_prompt_allow(stream_proto::chain::display_name(peer), (*timeout).min(120));
        std::process::exit(if allow { prompt::EXIT_ALLOW } else { prompt::EXIT_DENY });
    }
    if let Command::ElevationTask { action } = &cmd {
        return platform::set_elevated_task(matches!(action, TaskAction::Install));
    }
    #[cfg(target_os = "windows")]
    match &cmd {
        Command::FileWorker { pipe, parent } => return files::worker::run(pipe, *parent),
        Command::Service { action } => {
            return match action {
                ServiceAction::Run => service::run(),
                ServiceAction::Install => service::install(),
                ServiceAction::Uninstall => service::uninstall(),
                ServiceAction::Status => {
                    println!(
                        "installed={} running={} host_id={}",
                        service::installed(),
                        service::running(),
                        service::host_id().map(|id| id.to_string()).unwrap_or_default()
                    );
                    Ok(())
                }
            };
        }
        Command::Agent { stop_event, gpu_cooldown_secs } => {
            // 改环境变量必须赶在起 Tokio 运行时等其他线程之前（Rust 2024 起 set_var 为 unsafe）
            unsafe { media_win::prepare_gstreamer_env() };
            if agent::run(stop_event.as_deref(), *gpu_cooldown_secs)? {
                std::process::exit(service::VIDEO_RESTART_EXIT as i32);
            }
            return Ok(());
        }
        _ => {}
    }
    if matches!(cmd, Command::Gui) {
        platform::hide_own_console();
        let store = Store::open().ok();
        // 主程序只允许一个：已经在运行就把它叫出来（开机自启的除外），自己退出
        if let Some(store) = &store {
            if !platform::claim_single_instance(store.dir(), !to_tray) {
                return Ok(());
            }
            // 由开机自启的普通权限进程经计划任务拉起来的：计划任务带不了参数，靠标记文件知道要进托盘
            to_tray |= platform::take_tray_marker(store.dir());
        }
        // 换成管理员权限的主程序，远程时才能操作管理员窗口
        if plain_launch {
            if to_tray && let Some(store) = &store {
                platform::put_tray_marker(store.dir());
            }
            if platform::relaunch_elevated() {
                return Ok(());
            }
            // 没换成：自己接着运行，标记留着会让下次手动打开也进托盘
            if let Some(store) = &store {
                platform::take_tray_marker(store.dir());
            }
        }
        // 放在单实例检查和提权重启之后：退出的那份进程不必白白扫描插件
        #[cfg(target_os = "windows")]
        unsafe { media_win::prepare_gstreamer_env() };
        start_log(&cmd);
        if to_tray {
            diag::log!("app: started in tray (autostart)");
        }
        platform::upgrade_auto_start();
        let result = gui::run_gui(to_tray);
        match &result {
            Ok(()) => diag::log!("app: GUI exited normally"),
            Err(err) => diag::log!("app: GUI exited with error: {err:#}"),
        }
        return result;
    }
    // 其余子命令（host、connect、probe 等）同样在起运行时之前准备好 GStreamer 环境变量
    #[cfg(target_os = "windows")]
    unsafe { media_win::prepare_gstreamer_env() };
    if let Command::Connect { plugin_dir: Some(dir), .. } = &cmd {
        if !dir.is_dir() {
            bail!("插件目录不存在：{}", dir.display());
        }
        let mut paths = vec![dir.canonicalize()?];
        if let Some(existing) = std::env::var_os("GST_PLUGIN_PATH_1_0")
            .or_else(|| std::env::var_os("GST_PLUGIN_PATH"))
        {
            paths.extend(std::env::split_paths(&existing));
        }
        // SAFETY: CLI 初始化期间，无日志线程、媒体线程或 Tokio 运行时。
        unsafe { std::env::set_var("GST_PLUGIN_PATH_1_0", std::env::join_paths(paths)?) };
    }
    if matches!(
        cmd,
        Command::Pair { .. } | Command::Devices | Command::Unpair { .. } | Command::Doctor
    ) {
        return run_peer_command(cmd);
    }
    start_log(&cmd);
    let result = run_platform_command(cmd);
    match &result {
        Ok(()) => diag::log!("app: exited normally"),
        Err(err) => diag::log!("app: exited with error: {err:#}"),
    }
    result
}

/// 主机和控制端运行时把诊断日志写到数据目录下的 `logs` 里，并在启动时打印文件位置。
/// 建不了日志文件不影响运行。
fn start_log(cmd: &Command) {
    let role = match cmd {
        Command::Gui => "gui",
        Command::Host { .. } => "host",
        Command::Connect { .. } => "client",
        Command::ProbeEncoders { .. } => "probe",
        _ => return,
    };
    let Ok(store) = Store::open() else { return };
    match diag::init(&store.dir().join("logs"), role) {
        Ok(path) => {
            eprintln!("log file: {}", path.display());
            let args: Vec<String> = std::env::args().skip(1).collect();
            diag::log!(
                "app: GGYC {} os={} args={args:?}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS
            );
        }
        Err(err) => eprintln!("无法创建诊断日志（{err}），继续运行"),
    }
}

fn run_platform_command(cmd: Command) -> Result<()> {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if matches!(cmd, Command::Host { .. }) {
        return run_host_command(cmd);
    }
    #[cfg(target_os = "windows")]
    return run_windows_command(cmd);
    #[cfg(target_os = "macos")]
    return run_macos_command(cmd);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    return run_other_command(cmd);
}
#[cfg(test)]
mod command_tests {
    use super::*;

    #[test]
    fn static_probe_is_opt_in() {
        let defaults = Cli::try_parse_from(["ggyc-cli", "probe-encoders"]).unwrap();
        assert!(matches!(defaults.cmd, Some(Command::ProbeEncoders { static_only: false, .. })));
        let probe = Cli::try_parse_from(["ggyc-cli", "probe-encoders", "--static-only", "--seconds", "5"]).unwrap();
        assert!(matches!(probe.cmd, Some(Command::ProbeEncoders { static_only: true, seconds: 5 })));
    }

    #[test]
    fn prompt_peer_is_data_even_if_it_looks_like_an_option() {
        for name in ["-x", "--help", "--tray", "名字 有 空格"] {
            let cli = Cli::try_parse_from(["ggyc", "prompt-allow", &format!("--peer={name}"), "--timeout", "10"]).unwrap();
            assert!(!cli.tray);
            assert!(matches!(cli.cmd, Some(Command::PromptAllow { peer, timeout: 10 }) if peer == name));
        }
    }
}
