//! GGYC 入口：不带参数或 `gui` 启动桌面图形界面；子命令支持主机（host）、控制端（connect）、设备配对（pair / devices）与本地回环基准（bench）。

mod backend;
mod gui;
mod platform;
mod state;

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

#[derive(Subcommand)]
enum Command {
    /// 启动桌面图形界面（不带子命令直接运行程序时默认进入）。
    Gui,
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
    /// 启动 Windows 主机端：等待局域网直连，以及已配对设备经打洞建立的直连。
    Host {
        #[arg(long, default_value = "0.0.0.0:50680")]
        bind: String,
        #[arg(long, value_enum, default_value = "desktop")]
        source: SourceArg,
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
        /// 或主机的 IP 地址，如 192.168.1.10、192.168.1.10:50680（局域网直连，不校验对方身份）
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
        /// 启动时只观看、不把键鼠发给主机（之后可在窗口里按 Ctrl+Option+Shift+Z 切换，Windows 上是 Ctrl+Alt+Shift+Z）
        #[arg(long)]
        view_only: bool,
        /// 不传输主机的系统声音
        #[arg(long)]
        no_audio: bool,
        #[arg(long)]
        frames: Option<u64>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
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
        Event::SignalingOffline => diag::warn!("没连上信令服务器，对方可能找不到本机"),
        Event::PairCode { code, expires_in_secs } => {
            diag::warn!("配对码：{code}（{} 分钟内有效，过期自动换新的）", expires_in_secs / 60);
            diag::warn!("在另一台设备上执行：ggyc pair {code}");
            diag::warn!("等待对方输入配对码……（Ctrl+C 取消）");
        }
        Event::AwaitingApproval => diag::warn!("已找到对方，等对方点“允许”……"),
        Event::PairRejected { failures, max } => {
            diag::warn!("收到一次口令错误的配对请求（{failures}/{max}）")
        }
        Event::PairError { error } => diag::warn!("一次配对请求出错：{error}"),
        Event::Connecting { device } => diag::warn!("正在联系 {device}……"),
        Event::Punching => diag::warn!("正在打洞……"),
        Event::Retrying { error } => diag::warn!("{error}"),
        Event::Connected { device, addr } => diag::warn!("已和 {device} 建立直连：{addr}"),
        Event::Unpaired { id } => diag::warn!("拒绝了一台未配对的设备：{id}"),
        Event::TunnelFailed { device, error } => diag::warn!("{device} 的连接请求失败：\n{error}"),
        _ => {}
    })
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
                    Some(code) => peerlink::pair::join(&store, &code, &name).await,
                    None => peerlink::pair::listen(&store, &name, &cli_sink()).await,
                }
            })?;
            println!("配对成功，对方已保存为：{saved}");
            Ok(())
        }
        Command::Devices => {
            let devices = store.devices()?;
            if devices.is_empty() {
                println!("还没有配对的设备。在一台设备上执行 ggyc pair，在另一台上执行 ggyc pair <配对码>。");
            }
            for d in devices {
                println!("{}\t{}", d.name, d.id);
            }
            Ok(())
        }
        Command::Unpair { device } => {
            let removed = store.remove_device(&device)?;
            println!("已删除：{}", removed.name);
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
    /// 局域网 IP 直连：不校验对方身份，调试和测延迟时用
    Addr(SocketAddr),
    /// 已配对设备的名字：经信令找到对方并打洞直连
    Device(String),
}

fn parse_target(raw: &str) -> Target {
    match parse_target_addr(raw, 50680) {
        Ok(addr) => Target::Addr(addr),
        Err(_) => Target::Device(raw.to_string()),
    }
}

/// 一条到主机的连接，以及维持它所需的端点。
struct Link {
    conn: quinn::Connection,
    lan: Option<quinn::Endpoint>,
    p2p: Option<(peerlink::punch::Tunnel, peerlink::tunnel::Endpoint)>,
}

impl Link {
    async fn open(target: &Target) -> Result<Self> {
        match target {
            Target::Addr(addr) => {
                let (ep, conn) = connect_lan(*addr).await?;
                Ok(Self { conn, lan: Some(ep), p2p: None })
            }
            Target::Device(name) => {
                let store = Store::open()?;
                let endpoint = peerlink::tunnel::bind_client(&store).await?;
                let connected = peerlink::tunnel::connect(
                    &endpoint,
                    &store,
                    name,
                    stream_transport_config(),
                    &cli_sink(),
                )
                .await;
                match connected {
                    Ok((_device, tunnel, report)) => {
                        diag::warn!("{report}");
                        Ok(Self { conn: tunnel.conn.clone(), lan: None, p2p: Some((tunnel, endpoint)) })
                    }
                    Err(err) => {
                        endpoint.close().await;
                        Err(err)
                    }
                }
            }
        }
    }

    async fn close(self) {
        self.conn.close(0u32.into(), b"done");
        if let Some(ep) = self.lan {
            ep.wait_idle().await;
        }
        if let Some((tunnel, endpoint)) = self.p2p {
            tunnel.close().await;
            endpoint.close().await;
        }
    }
}

fn parse_target_addr(raw: &str, default_port: u16) -> Result<SocketAddr> {
    if let Ok(addr) = raw.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let with_port = format!("{raw}:{default_port}");
    with_port
        .parse::<SocketAddr>()
        .with_context(|| format!("无效地址 {raw}（示例: 192.168.1.10 或 192.168.1.10:50680）"))
}

fn build_profile(height: u16, fps: u8, quality: QualityArg) -> Result<VideoProfile> {
    let profile = VideoProfile {
        height,
        fps,
        quality: quality.into(),
        codec: Codec::H264,
    };
    if !profile.is_valid() {
        bail!("不支持的档位参数: height={height}（可选 720/1080/1440/2160）, fps={fps}（可选 30/60/90）");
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
    diag::log!("app: 会话摘要 {}", serde_json::to_string(summary).unwrap_or_default());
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

#[cfg(target_os = "windows")]
fn run_windows_command(cmd: Command) -> Result<()> {
    use media_win::{WinPipelineFactory, WinVideoDecoder, init_gstreamer, verify_plugins_loaded};
    use stream_host::{
        CaptureApi, CaptureMode, CaptureSource, HostSessionConfig, run_host_session,
    };
    use stream_proto::LanServer;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    match cmd {
        Command::Host {
            bind,
            source,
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
            input_log,
            json,
        } => {
            media_win::init_dpi_awareness();
            // --json 时 stdout 只输出 JSON 行，人类可读的提示改走 stderr
            let info = |msg: String| {
                if json {
                    diag::warn!("{msg}");
                } else {
                    println!("{msg}");
                    diag::log!("{msg}");
                }
            };
            let emit = |value: serde_json::Value| {
                if json {
                    println!("{value}");
                }
            };

            let pdir = resolve_plugin_dir(plugin_dir)?;
            // init_gstreamer 内部已校验两个元素都来自自建插件，不一致会直接报错
            init_gstreamer(&pdir)?;
            let (sc_path, amf_path) = verify_plugins_loaded()?;
            info(format!("已加载插件:\n  采集: {}\n  编码: {}", sc_path.display(), amf_path.display()));

            let profile = build_profile(height, fps, quality)?;
            let bind_addr = parse_target_addr(&bind, 50680)?;
            let factory = Arc::new(WinPipelineFactory);
            let monitors = stream_host::VideoPipelineFactory::enumerate_monitors(factory.as_ref());
            info("检测到显示器:".into());
            for m in &monitors {
                info(format!(
                    "  [{}] {} ({}x{}){}",
                    m.index,
                    m.name,
                    m.width,
                    m.height,
                    if m.is_primary { " [主屏]" } else { "" }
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
                            "端口 {} 用不了（{err:#}），改用 {}。局域网按 IP 直连时要写这个新端口。",
                            bind_addr.port(),
                            server.local_addr().port()
                        );
                        server
                    }
                    Err(err) => return Err(err),
                };
                info(format!("GGYC 主机已就绪，监听 {}（按 Ctrl+C 停止）", server.local_addr()));
                if !media_win::input::is_elevated() {
                    info(
                        "提示：主机不是以管理员身份运行。远程键鼠对管理员窗口无效，以管理员权限运行的软件（如部分输入法的语音热键）也收不到按键；需要时请在“以管理员身份运行”的终端里启动主机。"
                            .to_string(),
                    );
                }
                // 已配对设备经信令找到本机后打洞直连；信令端点起不来时只保留局域网 IP 直连
                let p2p_sink = cli_sink();
                let mut p2p = if no_p2p {
                    None
                } else {
                    let opened = async {
                        let store = Store::open()?;
                        let endpoint = peerlink::tunnel::bind_host(&store).await?;
                        anyhow::Ok((store, endpoint))
                    }
                    .await;
                    match opened {
                        Ok((store, endpoint)) => {
                            let paired = store.devices().map(|d| d.len()).unwrap_or(0);
                            info(format!(
                                "已上线等待已配对设备（共 {paired} 台）。本机设备 ID：{}",
                                endpoint.id()
                            ));
                            Some((store, endpoint))
                        }
                        Err(err) => {
                            diag::warn!("无法上线等待已配对设备，只接受局域网 IP 直连：{err:#}");
                            None
                        }
                    }
                };
                emit(serde_json::json!({
                    "event": "ready",
                    "listen": server.local_addr().to_string(),
                    "device_id": p2p.as_ref().map(|(_, ep)| ep.id().to_string()),
                    "monitors": monitors,
                }));
                'accept: loop {
                    // 三个来源：Ctrl+C、局域网 IP 直连、已配对设备的打洞直连
                    let accepted = tokio::select! {
                        _ = tokio::signal::ctrl_c() => break 'accept,
                        incoming = server.accept() => {
                            let Some(inc) = incoming else { break 'accept };
                            match inc.await {
                                Ok(conn) => {
                                    let peer = conn.remote_address().to_string();
                                    Some((conn, peer, None))
                                }
                                Err(err) => {
                                    diag::warn!("握手失败: {err:#}");
                                    continue 'accept;
                                }
                            }
                        }
                        res = async {
                            match &p2p {
                                Some((store, endpoint)) => {
                                    peerlink::tunnel::accept(endpoint, store, stream_transport_config(), &p2p_sink).await
                                }
                                None => std::future::pending().await,
                            }
                        } => match res {
                            Ok((device, tunnel, report)) => {
                                info(format!("{report}"));
                                let peer = format!("{}（{}）", device.name, tunnel.peer_addr());
                                Some((tunnel.conn.clone(), peer, Some(tunnel)))
                            }
                            Err(err) => {
                                diag::warn!("已停止等待已配对设备：{err:#}");
                                None
                            }
                        },
                    };
                    let Some((conn, peer, tunnel)) = accepted else {
                        p2p = None;
                        continue;
                    };
                    info(format!("控制端已连接: {peer}"));
                    emit(serde_json::json!({ "event": "connected", "peer": peer }));
                    // 会话放到独立任务里：Ctrl+C 时先关闭连接，让会话正常拆除管线后再退出
                    let mut session = tokio::spawn(run_host_session(conn.clone(), factory.clone(), cfg.clone()));
                    let (res, quit) = tokio::select! {
                        res = &mut session => (res, false),
                        _ = tokio::signal::ctrl_c() => {
                            conn.close(0u32.into(), &stream_proto::host_ended_reason("exit"));
                            (session.await, true)
                        }
                    };
                    match res {
                        Ok(Ok(summary)) => {
                            info(format!("会话结束: {summary:?}"));
                            emit(serde_json::json!({ "event": "session_end", "peer": peer, "ok": true, "summary": summary }));
                        }
                        Ok(Err(err)) => {
                            diag::warn!("会话异常结束: {err:#}");
                            emit(serde_json::json!({ "event": "session_end", "peer": peer, "ok": false, "error": format!("{err:#}") }));
                        }
                        Err(err) => {
                            diag::warn!("会话任务崩溃: {err}");
                            emit(serde_json::json!({ "event": "session_end", "peer": peer, "ok": false, "error": err.to_string() }));
                        }
                    }
                    if let Some(tunnel) = tunnel {
                        tunnel.close().await;
                    }
                    if quit {
                        break;
                    }
                }
                info("收到退出信号，关闭主机...".into());
                if let Some((_, endpoint)) = p2p {
                    endpoint.close().await;
                }
                server.close();
                Ok::<(), anyhow::Error>(())
            })?;
            Ok(())
        }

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
            frames,
            json,
            plugin_dir: _,
        } => {
            if !(0.0..=0.2).contains(&loss) {
                bail!("--loss 必须在 0.0..=0.2 之间");
            }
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
                ..Default::default()
            };
            let summary = rt.block_on(async move {
                let link = Link::open(&target).await?;
                let res = run_client_session(link.conn.clone(), sink, opts).await;
                link.close().await;
                res
            })?;
            print_summary(&summary, json)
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
                let summary = run_client_session(conn.clone(), decoder, opts).await?;
                conn.close(0u32.into(), b"bench-done");
                ep.wait_idle().await;
                let _ = host_handle.await;
                Ok::<ClientSessionSummary, anyhow::Error>(summary)
            })?;
            print_summary(&summary, json)
        }
        Command::Gui | Command::Pair { .. } | Command::Devices | Command::Unpair { .. } | Command::Doctor => {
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
            frames,
            json,
            plugin_dir: _,
        } => {
            if !(0.0..=0.2).contains(&loss) {
                bail!("--loss 必须在 0.0..=0.2 之间");
            }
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
                    let res = run_client_session(link.conn.clone(), sink, opts).await;
                    link.close().await;
                    res
                })
            })?;
            print_summary(&summary, json)
        }
        Command::Host { .. } | Command::Bench { .. } => {
            bail!("目前只有 Windows 支持 host 与 bench，Mac 端请使用 `ggyc connect <设备名或 IP>`")
        }
        Command::Gui | Command::Pair { .. } | Command::Devices | Command::Unpair { .. } | Command::Doctor => {
            unreachable!("GUI 与配对类命令在 main 里已经处理")
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn run_other_command(_cmd: Command) -> Result<()> {
    bail!("当前仅支持 Windows 和 macOS")
}

fn main() -> Result<()> {
    // 打洞用的 UDP 不经过 HTTP 代理，而信令请求走系统代理时常常失败。
    // SAFETY: 此时还没有创建任何其他线程。
    unsafe { peerlink::ignore_system_proxy() };
    let cli = Cli::parse();
    let cmd = cli.cmd.unwrap_or(Command::Gui);
    if matches!(cmd, Command::Gui) {
        platform::hide_own_console();
        start_log(&cmd);
        let result = gui::run_gui();
        match &result {
            Ok(()) => diag::log!("app: GUI 正常退出"),
            Err(err) => diag::log!("app: GUI 出错退出：{err:#}"),
        }
        return result;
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
        Ok(()) => diag::log!("app: 正常退出"),
        Err(err) => diag::log!("app: 出错退出：{err:#}"),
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
        _ => return,
    };
    let Ok(store) = Store::open() else { return };
    match diag::init(&store.dir().join("logs"), role) {
        Ok(path) => {
            eprintln!("诊断日志：{}", path.display());
            let args: Vec<String> = std::env::args().skip(1).collect();
            diag::log!(
                "app: GGYC {}，系统 {}，参数 {args:?}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS
            );
        }
        Err(err) => eprintln!("无法创建诊断日志（{err}），继续运行"),
    }
}

fn run_platform_command(cmd: Command) -> Result<()> {
    #[cfg(target_os = "windows")]
    return run_windows_command(cmd);
    #[cfg(target_os = "macos")]
    return run_macos_command(cmd);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    return run_other_command(cmd);
}
