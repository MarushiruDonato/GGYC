//! Windows 系统声音采集：WASAPI 环回 → Opus 编码。
//!
//! 采集的是默认播放设备正在播放的声音（本机照常出声）。每个 Opus 帧 10 ms，
//! 约 160 字节，一个 QUIC 数据报就能装下。
//!
//! **防声音回环**：本机同时在播放别人传来的声音（本机也在远程控制别的电脑）时，普通环回会把这些声音
//! 一起采进来再传出去：本机连本机、A → B → A 这样绕回来时就是自己的声音无限回授。所以采集时用
//! 进程环回的“排除”模式，把负责播放远程声音的 GGYC 进程（及其子进程）播的声音排除掉，
//! 见 [`set_playback_pid`]。系统不支持进程环回（Windows 10 2004 之前）时退回普通环回，
//! [`process_loopback_supported`] 为 false，由界面另做兜底。
//! 控制端不能被控制（手机）时声音不可能绕回来，连同远程声音一起传：手机 → A → B 时也听得到 B。
//! 这时仍走进程环回（排除 [`SYSTEM_PID`]），和平时是同一条采集路径，只差排除的进程。
//!
//! **采集时垫一路静音**：进程环回在系统从安静到突然出声时会停约 45 ms，并丢掉开头约 30 ms，通知声这类
//! 短促的声音听着就是失真的（2026-12-26 实测，加大缓冲没用）。声音引擎一直有东西在播就只丢 0～10 ms，
//! 见 [`play_silence`]。普通环回不丢，但只采得到默认播放设备，走别的设备的声音会没有。
//!
//! 2026-12-09 试过 5 ms 一帧：整条声音链路只快约 5 ms，音质（频谱偏差）略差，包数翻倍，已改回。

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app as gst_app;
use tokio::sync::mpsc;

pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u32 = 2;
pub const AUDIO_FRAME_MS: u32 = 10;
const AUDIO_BITRATE_BPS: u32 = 128_000;
/// 告诉编码器线路可能丢包：每帧的音量少依赖前一帧，丢了以后马上恢复，否则之后几十毫秒都失真。
/// 用类似音乐的信号实测，丢一包后的恢复时间从 50 ms 降到 10 ms，不丢包时信噪比只低 0.14 dB。
const AUDIO_EXPECTED_LOSS: u32 = 10;
/// 管线出错后隔这么久重建一次
const AUDIO_RETRY: Duration = Duration::from_secs(1);

/// 声音编码器和它的参数；测试也用它，避免各抄一份。
/// restricted-lowdelay：降低编码器自身的延迟。
pub(crate) fn opus_encoder() -> String {
    format!(
        "opusenc bitrate={AUDIO_BITRATE_BPS} frame-size={AUDIO_FRAME_MS} audio-type=restricted-lowdelay \
         bitrate-type=cbr packet-loss-percentage={AUDIO_EXPECTED_LOSS}"
    )
}

/// 负责播放远程声音的进程；0 表示就是本进程（界面里的被控端和播放在同一个进程）。
static PLAYBACK_PID: AtomicU32 = AtomicU32::new(0);

/// 告诉采集端哪个进程在播放远程声音（系统服务的代理进程里由界面进程告知），采集时排除它。
/// 会话检测到 PID 改变后只重启声音采集。
pub fn set_playback_pid(pid: u32) {
    PLAYBACK_PID.store(pid, Ordering::Relaxed);
}

/// 采集时要排除的进程。
pub(crate) fn playback_pid() -> u32 {
    match PLAYBACK_PID.load(Ordering::Relaxed) {
        0 => std::process::id(),
        pid => pid,
    }
}

/// 这台电脑能不能用进程环回排除指定进程的声音（`wasapi2src` 只在系统支持时才有这个属性）。
pub fn process_loopback_supported() -> bool {
    gst::ElementFactory::make("wasapi2src")
        .build()
        .is_ok_and(|el| el.find_property("loopback-mode").is_some())
}

/// 采集管线的句柄：丢弃后停止采集。
pub struct WinAudioCapture {
    _capture: Supervised,
    /// 见 [`play_silence`]
    _silence: Option<Supervised>,
}

impl WinAudioCapture {
    /// 开始采集。编码好的 Opus 帧逐个送进 `tx`；接收端来不及取时丢弃新帧（声音宁可断一下也不能越积越晚）。
    /// `relay_playback` 为 true 时连同 GGYC 播放的远程声音一起采。
    pub fn start(tx: mpsc::Sender<Bytes>, relay_playback: bool) -> Result<Self> {
        if relay_playback {
            diag::log!("host-audio: controller cannot be controlled, relaying remote playback too");
        }
        let target = process_loopback_supported()
            .then(|| if relay_playback { SYSTEM_PID } else { playback_pid() });
        let (mut capture, excluding) = select_loopback(target, |source| Self::start_with(source, tx.clone()))?;
        // 普通环回自己会垫静音
        if excluding.is_some() {
            capture._silence = supervise("静音播放（短促的声音可能丢开头）", AUDIO_RETRY, play_silence)
                .inspect_err(|err| diag::warn!("host-audio: short sounds may lose their beginning: {err:#}"))
                .ok();
        }
        Ok(capture)
    }

    fn start_with(source: &str, tx: mpsc::Sender<Bytes>) -> Result<Self> {
        let source = source.to_string();
        // 出错（例如播放设备被拔掉）时重建：没有声音不应该影响画面和键鼠
        let capture = supervise("系统声音采集", AUDIO_RETRY, move || capture_pipeline(&source, tx.clone()))
            .context("启动系统声音采集失败")?;
        Ok(Self { _capture: capture, _silence: None })
    }
}

/// 建好采集管线，还没启动。
fn capture_pipeline(source: &str, tx: mpsc::Sender<Bytes>) -> Result<gst::Pipeline> {
    let desc = format!(
        "{source} ! \
         audioconvert ! audioresample ! \
         audio/x-raw,rate={AUDIO_SAMPLE_RATE},channels={AUDIO_CHANNELS} ! \
         {} ! \
         appsink name=sink sync=false async=false max-buffers=8 drop=true emit-signals=false",
        opus_encoder()
    );
    let pipeline = gst::parse::launch(&desc)
        .with_context(|| format!("创建系统声音采集管线失败: {desc}"))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow::anyhow!("launch 结果不是 GstPipeline"))?;
    let sink = pipeline
        .by_name("sink")
        .context("找不到音频 appsink")?
        .downcast::<gst_app::AppSink>()
        .map_err(|_| anyhow::anyhow!("sink 不是 AppSink"))?;

    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Some(buffer) = sample.buffer()
                    && let Ok(map) = buffer.map_readable()
                    && !map.is_empty()
                {
                    // 会话已经结束（接收端关闭）时停止这条流
                    if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(Bytes::copy_from_slice(&map)) {
                        return Err(gst::FlowError::Eos);
                    }
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    Ok(pipeline)
}

/// 出错后会自动重建的管线；丢弃时停止。
struct Supervised {
    events: Sender<PipelineEvent>,
    thread: Option<JoinHandle<()>>,
}

enum PipelineEvent {
    /// 第几次建的管线出错了，以及原因
    Failed(u32, String),
    Stop,
}

impl Drop for Supervised {
    fn drop(&mut self) {
        let _ = self.events.send(PipelineEvent::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 启动 `build` 建出的管线；运行中出错就停掉，每隔 `retry` 重建一次直到成功。第一次启动失败直接返回错误。
fn supervise(
    what: &'static str,
    retry: Duration,
    mut build: impl FnMut() -> Result<gst::Pipeline> + Send + 'static,
) -> Result<Supervised> {
    let (events, rx) = channel();
    let failures = events.clone();
    let mut launch = move |generation: u32| -> Result<gst::Pipeline> {
        let pipeline = build()?;
        let failures = failures.clone();
        if let Some(bus) = pipeline.bus() {
            bus.set_sync_handler(move |_, msg| {
                if let gst::MessageView::Error(e) = msg.view() {
                    let src = e.src().map(|s| s.name().to_string()).unwrap_or_default();
                    // 这里是管线自己的线程，停止和重建交给看护线程
                    let _ = failures.send(PipelineEvent::Failed(generation, format!("[{src}]: {}", e.error())));
                }
                gst::BusSyncReply::Drop
            });
        }
        crate::start_pipeline(&pipeline)?;
        Ok(pipeline)
    };
    let mut generation = 0;
    let mut pipeline = Some(launch(generation)?);
    let mut started = Instant::now();
    let mut logged = false;
    let thread = std::thread::Builder::new().name("ggyc-audio-watch".into()).spawn(move || {
        loop {
            // 在跑时等出错，停着时到点重建
            let event = match pipeline {
                Some(_) => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                None => rx.recv_timeout(retry),
            };
            match event {
                Ok(PipelineEvent::Failed(failed, reason)) if failed == generation => {
                    if let Some(old) = pipeline.take() {
                        // 设备一直不可用时每次重建都会出错，只记第一次和稳定运行过之后的
                        if !logged || started.elapsed() > Duration::from_secs(10) {
                            diag::warn!("host-audio: {what}出错，稍后重建 {reason}");
                            logged = true;
                        }
                        let _ = old.set_state(gst::State::Null);
                    }
                }
                Ok(PipelineEvent::Failed(..)) => {}
                Err(RecvTimeoutError::Timeout) => {
                    generation += 1;
                    pipeline = launch(generation).ok();
                    started = Instant::now();
                }
                Ok(PipelineEvent::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        if let Some(pipeline) = pipeline {
            let _ = pipeline.set_state(gst::State::Null);
        }
    })?;
    Ok(Supervised { events, thread: Some(thread) })
}

/// Windows 的 System 进程，固定是 4，从不播放声音。排除它就等于采集全部声音。
const SYSTEM_PID: u32 = 4;

/// 普通环回：默认播放设备上的全部声音。
const LOOPBACK: &str = "wasapi2src name=capture loopback=true low-latency=true";

// Keep the actual mode with the capture so the fallback cannot report a stale PID.
fn select_loopback<T>(target: Option<u32>, mut launch: impl FnMut(&str) -> Result<T>) -> Result<(T, Option<u32>)> {
    if let Some(pid) = target.filter(|pid| *pid != 0) {
        let source = format!("{LOOPBACK} loopback-mode=exclude-process-tree loopback-target-pid={pid}");
        match launch(&source) {
            Ok(capture) => {
                diag::log!("host-audio: capturing system sound, excluding playback process {pid}");
                return Ok((capture, Some(pid)));
            }
            Err(err) => diag::warn!(
                "host-audio: cannot exclude process {pid}, plain loopback may echo: {err:#}"
            ),
        }
    } else {
        diag::warn!("host-audio: process loopback unavailable, using plain loopback");
    }
    Ok((launch(LOOPBACK)?, None))
}

/// 在默认播放设备上一直播放静音，让声音引擎不进入空闲。
fn play_silence() -> Result<gst::Pipeline> {
    const CHUNK: gst::ClockTime = gst::ClockTime::from_mseconds(100);
    let pipeline = gst::parse::launch(&format!(
        "appsrc name=src format=time max-bytes=1 \
         caps=audio/x-raw,format=F32LE,rate={AUDIO_SAMPLE_RATE},channels={AUDIO_CHANNELS},layout=interleaved ! \
         audioconvert ! audioresample ! wasapi2sink"
    ))?
    .downcast::<gst::Pipeline>()
    .map_err(|_| anyhow::anyhow!("launch 结果不是 GstPipeline"))?;
    let src = pipeline
        .by_name("src")
        .and_then(|src| src.downcast::<gst_app::AppSrc>().ok())
        .context("找不到音频 appsrc")?;
    let mut pts = gst::ClockTime::ZERO;
    src.set_callbacks(
        gst_app::AppSrcCallbacks::builder()
            .need_data(move |src, _| {
                let samples = CHUNK.mseconds() * u64::from(AUDIO_SAMPLE_RATE / 1000 * AUDIO_CHANNELS);
                let mut buffer = gst::Buffer::from_slice(vec![0u8; samples as usize * size_of::<f32>()]);
                let timing = buffer.get_mut().expect("刚建的缓冲没有别的引用");
                timing.set_pts(pts);
                timing.set_duration(CHUNK);
                pts += CHUNK;
                let _ = src.push_buffer(buffer);
            })
            .build(),
    );
    Ok(pipeline)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 支持进程环回的系统上，采集要排除播放远程声音的进程（默认是本进程），不能退回普通环回。
    #[test]
    fn capture_excludes_playback_process() {
        gst::init().unwrap();
        if !process_loopback_supported() {
            eprintln!("系统不支持进程环回，跳过");
            return;
        }
        let (tx, _rx) = mpsc::channel(8);
        let (_capture, excluding) =
            select_loopback(Some(playback_pid()), |source| WinAudioCapture::start_with(source, tx.clone())).unwrap();
        assert_eq!(excluding, Some(std::process::id()));
    }

    /// 解码收到的全部 Opus 帧，得到单声道采样。
    fn decode(rx: &mut mpsc::Receiver<Bytes>) -> Vec<f64> {
        let decoder = gst::parse::launch(
            "appsrc name=in format=time caps=audio/x-opus,channel-mapping-family=0,rate=48000,channels=2 ! \
             opusdec ! audioconvert ! audio/x-raw,format=F32LE,channels=1,rate=48000 ! appsink name=out sync=false",
        )
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let input = decoder.by_name("in").unwrap().downcast::<gst_app::AppSrc>().unwrap();
        let output = decoder.by_name("out").unwrap().downcast::<gst_app::AppSink>().unwrap();
        decoder.set_state(gst::State::Playing).unwrap();
        for index in 0u64.. {
            let Ok(packet) = rx.try_recv() else { break };
            let mut buffer = gst::Buffer::from_slice(packet);
            buffer.get_mut().unwrap().set_pts(gst::ClockTime::from_mseconds(index * u64::from(AUDIO_FRAME_MS)));
            input.push_buffer(buffer).unwrap();
        }
        input.end_of_stream().unwrap();
        let mut samples = Vec::new();
        while let Ok(sample) = output.pull_sample() {
            let map = sample.buffer().unwrap().map_readable().unwrap();
            samples.extend(map.chunks(4).map(|b| f64::from(f32::from_le_bytes(b.try_into().unwrap()))));
        }
        decoder.set_state(gst::State::Null).unwrap();
        samples
    }

    /// 从安静到突然出声（通知声就是这样）时，开头不能丢。
    #[test]
    #[ignore = "需要播放设备，会播放几声很轻的短音，运行时不要有别的声音"]
    fn short_sounds_keep_their_beginning() {
        gst::init().unwrap();
        // 用系统播放通知声的那套接口：自己建的 GStreamer 管线会先播一点静音，测不出问题
        #[link(name = "winmm")]
        unsafe extern "system" {
            fn PlaySoundW(sound: *const u8, module: *const u8, flags: u32) -> i32;
        }
        const SND_MEMORY: u32 = 4;
        // 一声 200 ms，后面接静音：停止播放时最后几毫秒可能播不出来，不算采集丢的
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36u32 + 28_800).to_le_bytes());
        wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
        wav.extend([48_000u32, 96_000].map(u32::to_le_bytes).concat());
        wav.extend(b"\x02\0\x10\0data");
        wav.extend(28_800u32.to_le_bytes());
        for i in 0..14_400u32 {
            let v = if i < 9_600 { (std::f32::consts::TAU * i as f32 / 48.0).sin() * 327.0 } else { 0.0 };
            wav.extend((v as i16).to_le_bytes());
        }
        // 返回各声采到的毫秒数
        let lengths = |start: &dyn Fn(mpsc::Sender<Bytes>) -> Result<WinAudioCapture>| {
            let (tx, mut rx) = mpsc::channel(1024);
            let capture = start(tx).unwrap();
            for _ in 0..4 {
                std::thread::sleep(std::time::Duration::from_millis(1200));
                assert_ne!(unsafe { PlaySoundW(wav.as_ptr(), std::ptr::null(), SND_MEMORY) }, 0);
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(capture);
            let loud: Vec<bool> =
                decode(&mut rx).chunks(48).map(|ms| ms.iter().any(|s| s.abs() > 0.004)).collect();
            loud.split(|on| !on).map(<[bool]>::len).filter(|ms| *ms > 20).collect::<Vec<_>>()
        };
        let process = format!("{LOOPBACK} loopback-mode=exclude-process-tree loopback-target-pid={SYSTEM_PID}");
        let old = lengths(&|tx| WinAudioCapture::start_with(&process, tx));
        // 声音是本进程播的，按转发来采才不会被排除。平时静音在被排除的进程里播，效果一样（2026-12-26 单独测过），
        // 这里测不到：子进程的声音也会被一起排除
        let new = lengths(&|tx| WinAudioCapture::start(tx, true));
        eprintln!("captured ms of 200: without silence {old:?}, now {new:?}");
        assert!(old.iter().any(|ms| *ms < 185), "不垫静音也没丢，这次测不出来：可能有别的程序正在播放或采集声音 {old:?}");
        // 垫了静音仍可能丢 10 ms
        assert!(new.len() == 4 && new.iter().all(|ms| *ms >= 188), "{new:?}");
    }

    /// 本进程播放很轻的 1 kHz 声音（约 -46 dB）：平时要排除掉，转发给手机时要采到。
    #[test]
    #[ignore = "需要播放设备，会播放约 3 秒很轻的声音"]
    fn own_playback_is_only_captured_when_relaying() {
        gst::init().unwrap();
        if !process_loopback_supported() {
            eprintln!("系统不支持进程环回，跳过");
            return;
        }
        let player = gst::parse::launch(
            "audiotestsrc is-live=true freq=1000 volume=0.005 ! audio/x-raw,rate=48000,channels=2 ! \
             audioconvert ! audioresample ! wasapi2sink",
        )
        .unwrap();
        crate::start_pipeline(player.downcast_ref().unwrap()).unwrap();
        let tone = |relay| {
            let (tx, mut rx) = mpsc::channel(256);
            let capture = WinAudioCapture::start(tx, relay).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1200));
            drop(capture);
            let samples = decode(&mut rx);
            // 只看 1 kHz 的幅度，用户同时在放别的声音也不容易误判
            let (mut re, mut im) = (0.0, 0.0);
            for (i, s) in samples.iter().enumerate() {
                let phase = std::f64::consts::TAU * 1000.0 * i as f64 / 48_000.0;
                re += s * phase.cos();
                im += s * phase.sin();
            }
            2.0 * re.hypot(im) / samples.len().max(1) as f64
        };
        let (normal, relayed) = (tone(false), tone(true));
        let failed = player.bus().unwrap().pop_filtered(&[gst::MessageType::Error]);
        player.set_state(gst::State::Null).unwrap();
        assert!(failed.is_none(), "测试音没有播放出来: {failed:?}");
        eprintln!("1 kHz amplitude: excluded={normal:.6} relayed={relayed:.6}");
        assert!(relayed > 0.002, "转发时没有采到本进程播放的声音");
        assert!(normal < relayed / 10.0, "平时应当排除本进程播放的声音");
    }

    /// 用测试音源走一遍同样的编码设置，确认帧长是 `AUDIO_FRAME_MS` 且能装进一个数据报。
    #[test]
    fn opus_frames_are_small_and_frame_sized() {
        gst::init().unwrap();
        let desc = format!(
            "audiotestsrc num-buffers=50 samplesperbuffer=480 ! \
             audio/x-raw,rate={AUDIO_SAMPLE_RATE},channels={AUDIO_CHANNELS} ! \
             {} ! appsink name=sink sync=false",
            opus_encoder()
        );
        let pipeline = gst::parse::launch(&desc).unwrap().downcast::<gst::Pipeline>().unwrap();
        let sink = pipeline.by_name("sink").unwrap().downcast::<gst_app::AppSink>().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let mut frames = 0;
        while let Ok(sample) = sink.pull_sample() {
            let buffer = sample.buffer().unwrap();
            assert!(buffer.size() > 0 && buffer.size() <= 400, "帧大小 {}", buffer.size());
            frames += 1;
        }
        pipeline.set_state(gst::State::Null).unwrap();
        // 输入 50 个 10 ms 的缓冲（共 0.5 秒），应得到 500 / AUDIO_FRAME_MS 帧左右
        let want = (500 / AUDIO_FRAME_MS) as i32;
        assert!((want - 2..=want + 2).contains(&frames), "编码出 {frames} 帧，应为 {want} 左右");
    }

    #[test]
    fn a_failed_pipeline_is_rebuilt() {
        gst::init().unwrap();
        let (flow, flowed) = channel();
        let mut builds = 0;
        let _running = supervise("测试管线", Duration::from_millis(20), move || {
            // 第一条管线送几个缓冲后出错，重建的正常
            builds += 1;
            let first = builds == 1;
            let pipeline = gst::parse::launch(&format!(
                "fakesrc is-live=true ! identity sleep-time=5000 error-after={} ! fakesink name=sink signal-handoffs=true",
                if first { 3 } else { -1 }
            ))?
            .downcast::<gst::Pipeline>()
            .unwrap();
            let flow = flow.clone();
            pipeline.by_name("sink").unwrap().connect("handoff", false, move |_| {
                if !first {
                    let _ = flow.send(());
                }
                None
            });
            Ok(pipeline)
        })
        .unwrap();
        flowed.recv_timeout(Duration::from_secs(5)).expect("出错后没有重建");
    }

    #[test]
    fn loopback_uses_the_supplied_pid_and_reports_actual_fallback() {
        let (src, pid) = select_loopback(Some(123), |s| Ok(s.to_string())).unwrap();
        assert_eq!(pid, Some(123));
        assert!(src.contains("loopback-target-pid=123"));
        for target in [Some(456), Some(0), None] {
            let mut calls = 0;
            let (source, pid) = select_loopback(target, |source| {
                calls += 1;
                anyhow::ensure!(!source.contains("loopback-target-pid"), "process has exited");
                Ok(source.to_string())
            }).unwrap();
            assert_eq!(calls, if target == Some(456) { 2 } else { 1 });
            assert_eq!(pid, None);
            assert!(!source.contains("exclude-process-tree"));
        }
        assert!(select_loopback::<()>(Some(23), |_| anyhow::bail!("no sound device")).is_err());
    }
}
