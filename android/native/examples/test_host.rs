//! 移动端联调用的被控端：循环播放预先编好的画面和声音，收到的键鼠事件只打印出来。
//! 不采集屏幕，不注入输入，局域网部分只监听回环地址。
//!
//! 用法：`test_host <素材目录> [端口] [--pair]`。素材由 `ios/scripts/test-host.sh` 生成。
//! 身份默认是临时的，设了 `GGYC_TEST_IDENTITY` 就存在那个目录，重启后仍是同一台设备。
//! 已配对的设备还可以传文件。能看到什么由 `HOME` 决定，测试时换成一个临时目录，不要碰真实文件。
//! 标准输出每行一条 JSON。`--pair` 会经公网信令生成配对码，并等已配对的设备打洞连入。
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use file_transfer::{
    FileServer,
    proto::{LinkSignal, STREAM_LINK, STREAM_OP, read_frame},
};
use peerlink::{Event, Sink, Store, lan_auth, pair, tunnel};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use stream_host::{
    CaptureConfig, CursorPositionSender, CursorUpdate, EncodedFrame, InputInjector, InputTarget,
    PipelineEvent, VideoPipeline, VideoPipelineFactory, run_host_session,
};
use stream_proto::{Codec, CursorShape, InputEvent, LanServer, MonitorInfo, VideoProfile, clock::MonotonicClock};
use tokio::{io::AsyncReadExt, sync::mpsc};

fn say(value: Value) {
    println!("{value}");
}

/// 一段编好的画面，按访问单元切开。
struct Clip(Vec<(Bytes, bool)>);

impl Clip {
    /// 编码时要求每帧以 AUD 开头，按它切。
    fn open(path: &Path, codec: Codec) -> Result<Self> {
        let data = Bytes::from(std::fs::read(path).with_context(|| format!("读不了 {}", path.display()))?);
        let kind = |header: u8| if codec == Codec::Hevc { (header >> 1) & 63 } else { header & 31 };
        let (aud, keys) = if codec == Codec::Hevc { (35, 16..=21) } else { (9, 5..=5) };
        let mut cuts = Vec::new();
        let mut key = Vec::new();
        for i in 0..data.len().saturating_sub(3) {
            if data[i..].starts_with(&[0, 0, 1]) {
                let kind = kind(data[i + 3]);
                if kind == aud {
                    cuts.push(if i > 0 && data[i - 1] == 0 { i - 1 } else { i });
                    key.push(false);
                } else if keys.contains(&kind)
                    && let Some(last) = key.last_mut()
                {
                    *last = true;
                }
            }
        }
        ensure!(key.first() == Some(&true), "素材要以关键帧开头");
        cuts.push(data.len());
        Ok(Self(cuts.windows(2).zip(key).map(|(cut, key)| (data.slice(cut[0]..cut[1]), key)).collect()))
    }

    fn next_key(&self, from: usize) -> usize {
        (0..self.0.len()).map(|i| (from + i) % self.0.len()).find(|&i| self.0[i].1).unwrap_or(0)
    }
}

/// 从 Ogg 里取出 Opus 包，跳过开头两个描述包。
fn opus_packets(path: &Path) -> Result<Vec<Bytes>> {
    let data = std::fs::read(path)?;
    let (mut packets, mut packet, mut at) = (Vec::new(), Vec::new(), 0);
    while data[at..].starts_with(b"OggS") {
        let count = data[at + 26] as usize;
        let mut body = at + 27 + count;
        for &size in &data[at + 27..at + 27 + count] {
            packet.extend_from_slice(&data[body..body + size as usize]);
            body += size as usize;
            if size < 255 {
                packets.push(Bytes::from(std::mem::take(&mut packet)));
            }
        }
        at = body;
    }
    Ok(packets.split_off(2))
}

struct Media {
    h264: Clip,
    hevc: Clip,
    audio: Vec<Bytes>,
}

struct Pipeline {
    key: Arc<AtomicBool>,
    task: tokio::task::AbortHandle,
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl VideoPipeline for Pipeline {
    fn update_profile(&self, profile: VideoProfile, _: Option<u32>, _: Option<i32>, _: u32) -> Result<()> {
        say(json!({"event":"profile","label":format!("{profile:?}")}));
        self.force_keyframe()
    }
    fn force_keyframe(&self) -> Result<()> {
        self.key.store(true, Ordering::Release);
        Ok(())
    }
    fn set_bitrate_kbps(&self, _: u32) -> Result<()> {
        Ok(())
    }
    fn current_bitrate_kbps(&self) -> u32 {
        8_000
    }
}

#[derive(Clone)]
struct Host(Arc<Media>);

impl InputInjector for Host {
    fn supports_unicode_input(&self) -> bool {
        true
    }
    fn inject(&mut self, event: InputEvent, _: InputTarget) {
        say(json!({"event":"input","input":format!("{event:?}")}));
    }
    fn release_all(&mut self) {
        say(json!({"event":"input","input":"ReleaseAll"}));
    }
}

struct Task(tokio::task::AbortHandle);
impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl VideoPipelineFactory for Host {
    fn enumerate_monitors(&self) -> Vec<MonitorInfo> {
        [(0, "左屏", 1920, 1080), (1, "右屏", 2560, 1440)]
            .map(|(index, name, width, height)| MonitorInfo { index, name: name.into(), width, height, is_primary: index == 0 })
            .into()
    }
    fn supported_codecs(&self) -> Vec<Codec> {
        vec![Codec::H264, Codec::Hevc]
    }
    fn display_layout_fingerprint(&self) -> Vec<(isize, i32, i32, i32, i32)> {
        vec![(1, 0, 0, 1920, 1080), (2, 1920, 0, 4480, 1440)]
    }
    fn create_input_injector(&self) -> Option<Box<dyn InputInjector>> {
        Some(Box::new(self.clone()))
    }

    fn create(&self, config: &CaptureConfig, tx: mpsc::Sender<PipelineEvent>) -> Result<Box<dyn VideoPipeline>> {
        let codec = config.profile.codec;
        say(json!({"event":"video","codec":format!("{codec:?}"),"fps":config.profile.fps,"height":config.profile.height,"monitor":config.monitor_index}));
        let key = Arc::new(AtomicBool::new(true));
        let wanted = key.clone();
        let media = self.0.clone();
        let mut tick = tokio::time::interval(Duration::from_secs_f64(1. / f64::from(config.profile.fps.min(60))));
        let task = tokio::spawn(async move {
            let clip = if codec == Codec::Hevc { &media.hevc } else { &media.h264 };
            let clock = MonotonicClock::new();
            let mut at = 0;
            loop {
                tick.tick().await;
                if wanted.swap(false, Ordering::AcqRel) {
                    at = clip.next_key(at);
                }
                let (data, is_keyframe) = clip.0[at].clone();
                at = (at + 1) % clip.0.len();
                let frame = EncodedFrame { data, is_keyframe, capture_ts_us: clock.now_us(), capture_us: 900, encode_us: 2_100 };
                if tx.send(PipelineEvent::Frame(frame)).await.is_err() {
                    break;
                }
            }
        });
        Ok(Box::new(Pipeline { key, task: task.abort_handle() }))
    }

    fn start_audio_capture(&self, tx: mpsc::Sender<Bytes>, _: bool) -> Option<Box<dyn Send>> {
        let media = self.0.clone();
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            for packet in media.audio.iter().cycle() {
                tick.tick().await;
                if tx.send(packet.clone()).await.is_err() {
                    break;
                }
            }
        });
        Some(Box::new(Task(task.abort_handle())))
    }

    fn watch_cursor(&self, tx: mpsc::Sender<CursorUpdate>, _: Option<CursorPositionSender>) -> Option<Box<dyn Send>> {
        // 24 × 24 的洋红色三角，一眼能看出用的是远端下发的形状
        let rgba = (0..24 * 24).flat_map(|i| if i % 24 <= i / 24 { [255, 0, 200, 255] } else { [0; 4] }).collect();
        let shape = CursorShape { width: 24, height: 24, hot_x: 0, hot_y: 0, scale_percent: 100, rgba, system: None };
        let task = tokio::spawn(async move {
            let _ = tx.send(CursorUpdate::Shape(shape)).await;
            let _ = tx.send(CursorUpdate::Visible(true)).await;
            std::future::pending::<()>().await;
        });
        Some(Box::new(Task(task.abort_handle())))
    }
}

async fn session(conn: quinn::Connection, host: Host) {
    say(json!({"event":"connected"}));
    let result = run_host_session(conn, Arc::new(host), Default::default()).await;
    say(json!({"event":"closed","result":match result {
        Ok(summary) => format!("{} frames", summary.frames_sent),
        Err(error) => format!("{error:#}"),
    }}));
}

/// 传文件的连接，每条流是一个操作。
async fn files(conn: quinn::Connection, server: Arc<FileServer>) {
    say(json!({"event":"files"}));
    while let Ok((tx, mut rx)) = conn.accept_bi().await {
        let server = server.clone();
        tokio::spawn(async move {
            match rx.read_u8().await {
                // 对方取走结果就会断开这条流，不算出错
                Ok(STREAM_OP) => drop(server.serve_stream(rx, tx).await),
                Ok(STREAM_LINK) => while read_frame::<_, LinkSignal>(&mut rx).await.is_ok() {},
                _ => {}
            }
        });
    }
    say(json!({"event":"files_closed"}));
}

async fn paired(store: Store, host: Host) -> Result<()> {
    let sink: Sink = Arc::new(|event| {
        if let Event::PairCode { code, .. } = event {
            say(json!({"event":"code","code":code}));
        }
    });
    let name = pair::listen(&store, None, "测试电脑", &sink).await?;
    say(json!({"event":"paired","name":name}));
    let endpoint = tunnel::bind_host(&store).await?;
    loop {
        match tunnel::accept(&endpoint, &store, stream_proto::stream_transport_config(), &sink).await {
            Ok((_, tunnel, _)) => session(tunnel.conn.clone(), host.clone()).await,
            Err(error) => say(json!({"event":"tunnel_error","error":format!("{error:#}")})),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().context("缺少素材目录")?);
    let rest: Vec<_> = args.collect();
    let port = rest.iter().find_map(|a| a.parse::<u16>().ok()).unwrap_or(50780);
    let host = Host(Arc::new(Media {
        h264: Clip::open(&dir.join("v.h264"), Codec::H264)?,
        hevc: Clip::open(&dir.join("v.hevc"), Codec::Hevc)?,
        audio: opus_packets(&dir.join("a.opus"))?,
    }));
    let temporary = tempfile::tempdir()?;
    let identity = std::env::var_os("GGYC_TEST_IDENTITY").map_or_else(|| temporary.path().to_owned(), PathBuf::from);
    let store = Store::at(identity)?;
    if rest.iter().any(|a| a == "--pair") {
        let (store, host) = (store.clone(), host.clone());
        tokio::spawn(async move {
            if let Err(error) = paired(store, host).await {
                say(json!({"event":"pair_error","error":format!("{error:#}")}));
            }
        });
    }
    let shared = Arc::new(FileServer::default());
    let server = LanServer::bind(([127, 0, 0, 1], port).into())?;
    say(json!({"event":"ready","addr":server.local_addr().to_string(),
        "frames":[host.0.h264.0.len(), host.0.hevc.0.len()],"audio":host.0.audio.len()}));
    while let Some(incoming) = server.accept().await {
        let (store, host, shared) = (store.clone(), host.clone(), shared.clone());
        tokio::spawn(async move {
            let Ok(conn) = incoming.await else { return };
            match lan_auth::identify(&conn, &store, "测试电脑").await {
                Ok(guest) if stream_proto::quic::is_files(&conn) => {
                    let known = matches!(guest.peer, lan_auth::LanPeer::Paired(_));
                    if guest.finish(known, "没有配对").await.is_ok() && known {
                        files(conn, shared).await;
                    }
                }
                Ok(guest) => match guest.finish(true, "").await {
                    Ok(()) => session(conn, host).await,
                    Err(error) => say(json!({"event":"auth_error","error":format!("{error:#}")})),
                },
                Err(error) => say(json!({"event":"auth_error","error":format!("{error:#}")})),
            }
        });
    }
    Ok(())
}
