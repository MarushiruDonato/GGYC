//! GGYC 命令行入口：主机（host）、控制端（connect）与本地回环基准（bench）。

use std::{
    net::SocketAddr,
    path::PathBuf,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use stream_client::{
    ClientOptions, ClientSessionSummary, DecodeSample, VideoSink, run_client_session,
};
use stream_proto::{Capabilities, Codec, CompletedFrame, Quality, VideoProfile, connect_lan};

#[derive(Parser)]
#[command(name = "ggyc", version, about = "GGYC 低延迟远程桌面与串流")]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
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
    /// 启动 Windows 主机端，等待局域网控制端直连。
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
        #[arg(long, default_value_t = 10)]
        keyframe_interval: u32,
        #[arg(long)]
        plugin_dir: Option<PathBuf>,
        /// 调试用：把收到的键鼠事件追加写到这个文件（会记录每一次按键，排查完就关掉）
        #[arg(long)]
        input_log: Option<PathBuf>,
        /// 以 JSON 行输出事件与会话摘要（stdout 只有 JSON，提示信息改走 stderr）
        #[arg(long)]
        json: bool,
    },
    /// 作为控制端连接局域网主机（Mac 上打开 Metal 零拷贝窗口）。
    Connect {
        /// 主机地址，如 192.168.1.10 或 192.168.1.10:50680
        target: String,
        #[arg(long, default_value_t = 1080)]
        height: u16,
        #[arg(long, default_value_t = 60)]
        fps: u8,
        #[arg(long, value_enum, default_value = "standard")]
        quality: QualityArg,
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
        /// 启动时只观看、不把键鼠发给主机（之后可在窗口里按 Ctrl+Option+Shift+Z 切换）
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
    use std::sync::Arc;
    use media_win::{WinH264Decoder, WinPipelineFactory, init_gstreamer, verify_plugins_loaded};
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
            input_log,
            json,
        } => {
            media_win::init_dpi_awareness();
            // --json 时 stdout 只输出 JSON 行，人类可读的提示改走 stderr
            let info = |msg: String| {
                if json {
                    eprintln!("{msg}");
                } else {
                    println!("{msg}");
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
            info(format!("已加载自建插件:\n  screencap: {}\n  amf: {}", sc_path.display(), amf_path.display()));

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
                let server = LanServer::bind(bind_addr)?;
                info(format!("GGYC 主机已就绪，监听 {}（按 Ctrl+C 停止）", server.local_addr()));
                if !media_win::input::is_elevated() {
                    info(
                        "提示：主机不是以管理员身份运行。远程键鼠对管理员窗口无效，以管理员权限运行的软件（如部分输入法的语音热键）也收不到按键；需要时请在“以管理员身份运行”的终端里启动主机。"
                            .to_string(),
                    );
                }
                emit(serde_json::json!({
                    "event": "ready",
                    "listen": server.local_addr().to_string(),
                    "monitors": monitors,
                }));
                'accept: loop {
                    let incoming = tokio::select! {
                        _ = tokio::signal::ctrl_c() => break 'accept,
                        incoming = server.accept() => incoming,
                    };
                    let Some(inc) = incoming else { break };
                    let conn = match inc.await {
                        Ok(conn) => conn,
                        Err(err) => {
                            eprintln!("握手失败: {err:#}");
                            continue;
                        }
                    };
                    let peer = conn.remote_address().to_string();
                    info(format!("控制端已连接: {peer}"));
                    emit(serde_json::json!({ "event": "connected", "peer": peer }));
                    // 会话放到独立任务里：Ctrl+C 时先关闭连接，让会话正常拆除管线后再退出
                    let mut session = tokio::spawn(run_host_session(conn.clone(), factory.clone(), cfg.clone()));
                    let (res, quit) = tokio::select! {
                        res = &mut session => (res, false),
                        _ = tokio::signal::ctrl_c() => {
                            conn.close(0u32.into(), b"host-exit");
                            (session.await, true)
                        }
                    };
                    match res {
                        Ok(Ok(summary)) => {
                            info(format!("会话结束: {summary:?}"));
                            emit(serde_json::json!({ "event": "session_end", "peer": peer, "ok": true, "summary": summary }));
                        }
                        Ok(Err(err)) => {
                            eprintln!("会话异常结束: {err:#}");
                            emit(serde_json::json!({ "event": "session_end", "peer": peer, "ok": false, "error": format!("{err:#}") }));
                        }
                        Err(err) => {
                            eprintln!("会话任务崩溃: {err}");
                            emit(serde_json::json!({ "event": "session_end", "peer": peer, "ok": false, "error": err.to_string() }));
                        }
                    }
                    if quit {
                        break;
                    }
                }
                info("收到退出信号，关闭主机...".into());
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
            monitor,
            loss,
            jitter_ms,
            no_display,
            display_sync: _,
            view_only: _,
            no_audio: _,
            frames,
            json,
            plugin_dir,
        } => {
            if !(0.0..=0.2).contains(&loss) {
                bail!("--loss 必须在 0.0..=0.2 之间");
            }
            let addr = parse_target_addr(&target, 50680)?;
            let profile = build_profile(height, fps, quality)?;
            if !no_display {
                let pdir = resolve_plugin_dir(plugin_dir)?;
                init_gstreamer(&pdir)?;
            }
            let sink: Box<dyn VideoSink> = if no_display {
                Box::new(NullVideoSink::new())
            } else {
                Box::new(WinH264Decoder::new()?)
            };
            let opts = ClientOptions {
                desired_profile: profile,
                desired_monitor: monitor,
                jitter_ms,
                simulated_loss: loss,
                max_frames: frames,
                capabilities: Capabilities::default(),
                ..Default::default()
            };
            let summary = rt.block_on(async move {
                let (ep, conn) = connect_lan(addr).await?;
                let res = run_client_session(conn.clone(), sink, opts).await;
                conn.close(0u32.into(), b"done");
                ep.wait_idle().await;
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
            let switch_schedule = if switch_test {
                vec![
                    (
                        (frames / 3).max(20),
                        VideoProfile {
                            height: 720,
                            fps,
                            quality: Quality::High,
                            codec: Codec::H264,
                        },
                    ),
                    ((frames * 2 / 3).max(40), profile),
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
                capabilities: Capabilities::default(),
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

                let decoder = Box::new(WinH264Decoder::new()?);
                let (ep, conn) = connect_lan(addr).await?;
                let summary = run_client_session(conn.clone(), decoder, opts).await?;
                conn.close(0u32.into(), b"bench-done");
                ep.wait_idle().await;
                let _ = host_handle.await;
                Ok::<ClientSessionSummary, anyhow::Error>(summary)
            })?;
            print_summary(&summary, json)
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
            let addr = parse_target_addr(&target, 50680)?;
            let profile = build_profile(height, fps, quality)?;
            let opts = ClientOptions {
                desired_profile: profile,
                desired_monitor: monitor,
                jitter_ms,
                simulated_loss: loss,
                max_frames: frames,
                capabilities: Capabilities::default(),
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
                    let (ep, conn) = connect_lan(addr).await?;
                    let res = run_client_session(conn.clone(), sink, opts).await;
                    conn.close(0u32.into(), b"done");
                    ep.wait_idle().await;
                    res
                })
            })?;
            print_summary(&summary, json)
        }
        Command::Host { .. } | Command::Bench { .. } => {
            bail!("当前阶段（M1）仅 Windows 支持 host 与 bench，Mac 端请使用 `ggyc connect <HOST:PORT>`")
        }
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn run_other_command(_cmd: Command) -> Result<()> {
    bail!("当前仅支持 Windows 和 macOS")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    #[cfg(target_os = "windows")]
    return run_windows_command(cli.cmd);
    #[cfg(target_os = "macos")]
    return run_macos_command(cli.cmd);
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    return run_other_command(cli.cmd);
}
