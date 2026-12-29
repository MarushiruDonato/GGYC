//! ScreenCaptureKit 采集和 VideoToolbox 编码。原始像素留在系统的 CVPixelBuffer 中，
//! 跨到 Rust 的只有压缩后的 Annex B 访问单元和按需编码的 Opus 包。

use std::{
    ffi::{CStr, c_char, c_int, c_void},
    ptr::NonNull,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use stream_host::{
    CaptureApi, CaptureConfig, CaptureMode, CaptureSource, EncodedFrame, PipelineEvent,
    VideoPipeline, VideoPipelineFactory,
};
use stream_proto::{Codec, EncoderOption, MonitorInfo, VideoProfile};
use tokio::sync::mpsc;

mod audio;
#[cfg(test)]
mod audio_loopback;
mod cursor;
mod input;
pub use input::{input_access, request_input_access};
use stream_host::{InputInjector, InputTarget};

pub(crate) const ENCODER_ID: &str = "videotoolbox";
pub const SCREEN_ACCESS_HELP: &str =
    "请在「系统设置 → 隐私与安全性 → 屏幕与系统录音」中允许 GG远程 录制屏幕，按提示重新打开应用。";

// 对应 native/mac-host/GGMacCapture.h
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Display {
    id: u32,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    points_w: i32,
    points_h: i32,
}

#[repr(C)]
struct Params {
    display: u32,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    key_interval: u32,
    hevc: c_int,
    test: c_int,
    keep_awake: c_int,
    compact_refresh: c_int,
    relay_playback: c_int,
    cursor_embedded: c_int,
}

type FrameHandler =
    unsafe extern "C" fn(*const c_void, *const u8, usize, c_int, u32, u32, *const c_char) -> c_int;
type AudioHandler = unsafe extern "C" fn(*const c_void, u64, *const u8, usize) -> u64;
type GateWait = unsafe extern "C" fn(*const c_void);

unsafe extern "C" {
    fn gg_displays(out: *mut Display, capacity: usize) -> usize;
    fn gg_screen_access(request: c_int) -> c_int;
    fn gg_desktop_active() -> c_int;
    fn gg_session_active() -> c_int;
    fn gg_wake_display();
    fn gg_hardware_encoder(hevc: c_int) -> c_int;
    fn gg_capture_create(
        params: *const Params,
        handler: FrameHandler,
        audio: Option<AudioHandler>,
        diagnostic: unsafe extern "C" fn(*const c_char),
        gate_wait: Option<GateWait>,
        context: *const c_void,
        error: *mut c_char,
        size: usize,
    ) -> *mut c_void;
    fn gg_capture_keyframe(handle: *mut c_void);
    fn gg_capture_bitrate(handle: *mut c_void, kbps: u32) -> c_int;
    fn gg_capture_set_cursor_embedded(handle: *mut c_void, embedded: c_int);
    fn gg_capture_stop(handle: *mut c_void);
}

/// 只检查，不触发系统授权窗口。
pub fn screen_access() -> bool {
    unsafe { gg_screen_access(0) != 0 }
}

/// 只从用户主动开启被控端的操作调用。
pub fn request_screen_access() -> bool {
    unsafe { gg_screen_access(1) != 0 }
}

/// 已登录、在前台并且没有锁屏。
pub fn desktop_active() -> bool {
    unsafe { gg_desktop_active() != 0 }
}

/// 已登录并且在前台，锁屏时也算。锁屏界面属于当前用户的会话，可以采集，也可以输入密码解锁。
pub fn session_active() -> bool {
    unsafe { gg_session_active() != 0 }
}

/// 屏幕熄了就点亮，不等它亮起来。
pub fn wake_display() {
    unsafe { gg_wake_display() }
}

/// 有没有能采集的显示器。屏幕熄着时没有，点亮后过一会儿才出现。
pub fn display_ready() -> bool {
    !displays().is_empty()
}

const SYNTHETIC_STRIDE: i32 = 65_536;

/// 为每个显示器分配互不重叠的合成物理像素框，保持 `right - left == width`、`bottom - top == height`，
/// 并把几何变化哈希进 `tag`，以便在混合 DPI（Retina + 普通屏）下仍能无损换算光标坐标与检测布局变化。
fn layout_fingerprint(list: &[Display]) -> Vec<(isize, i32, i32, i32, i32)> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    list.iter()
        .enumerate()
        .map(|(i, d)| {
            let mut h = DefaultHasher::new();
            (d.id, d.x, d.y, d.points_w, d.points_h, d.width, d.height).hash(&mut h);
            let left = (i as i32) * SYNTHETIC_STRIDE;
            (h.finish() as isize, left, 0, left + d.width as i32, d.height as i32)
        })
        .collect()
}

fn map_cursor_point(list: &[Display], gx: f64, gy: f64) -> Option<(i32, i32)> {
    for (i, d) in list.iter().enumerate() {
        let (dx, dy) = (f64::from(d.x), f64::from(d.y));
        let (pw, ph) = (f64::from(d.points_w), f64::from(d.points_h));
        if pw <= 0.0 || ph <= 0.0 || d.width == 0 || d.height == 0 {
            continue;
        }
        if gx >= dx && gx < dx + pw && gy >= dy && gy < dy + ph {
            let px = ((gx - dx) * f64::from(d.width) / pw)
                .floor()
                .clamp(0.0, f64::from(d.width - 1)) as i32;
            let py = ((gy - dy) * f64::from(d.height) / ph)
                .floor()
                .clamp(0.0, f64::from(d.height - 1)) as i32;
            return Some(((i as i32) * SYNTHETIC_STRIDE + px, py));
        }
    }
    None
}

fn displays() -> Vec<Display> {
    let mut list = [Display::default(); 32];
    let n = unsafe { gg_displays(list.as_mut_ptr(), list.len()) };
    list[..n].to_vec()
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    displays()
        .into_iter()
        .enumerate()
        .map(|(i, d)| MonitorInfo {
            index: i as u32,
            name: format!("显示器 {}", i + 1),
            width: d.width,
            height: d.height,
            is_primary: i == 0,
        })
        .collect()
}

pub fn hardware_codecs() -> &'static [Codec] {
    static CODECS: OnceLock<Vec<Codec>> = OnceLock::new();
    CODECS.get_or_init(|| {
        [Codec::H264, Codec::Hevc]
            .into_iter()
            .filter(|codec| unsafe { gg_hardware_encoder((*codec == Codec::Hevc).into()) != 0 })
            .collect()
    })
}

pub fn check_host(source: CaptureSource) -> Result<()> {
    ensure!(
        hardware_codecs().contains(&Codec::H264),
        "当前 Mac 无可用的 H.264 硬件编码器"
    );
    if source == CaptureSource::Desktop {
        ensure!(screen_access(), "{SCREEN_ACCESS_HELP}");
        ensure!(session_active(), "请先登录这台 Mac 再共享屏幕");
        ensure!(!displays().is_empty(), "未检测到可用的显示器");
    }
    Ok(())
}

struct Callback {
    tx: mpsc::Sender<PipelineEvent>,
    need_key: AtomicBool,
    control: Option<(input::Input, Display, InputTarget)>,
    audio: Option<audio::Audio>,
    gate: Arc<stream_host::FrameGate>,
}

unsafe extern "C" fn on_gate_wait(context: *const c_void) {
    let _ = std::panic::catch_unwind(|| {
        let cb = unsafe { &*context.cast::<Callback>() };
        let _ = cb.gate.pass();
    });
}

unsafe extern "C" fn on_diagnostic(message: *const c_char) {
    let _ = std::panic::catch_unwind(|| {
        if !message.is_null() {
            diag::log!(
                "mac-host: {}",
                unsafe { CStr::from_ptr(message) }.to_string_lossy()
            );
        }
    });
}

// 和 on_frame 共用 context。原生串行队列在 gg_capture_stop 返回前停止访问它。
unsafe extern "C" fn on_audio(
    context: *const c_void,
    generation: u64,
    packet: *const u8,
    len: usize,
) -> u64 {
    std::panic::catch_unwind(|| {
        let cb = unsafe { &*context.cast::<Callback>() };
        let Some(audio) = &cb.audio else { return 0 };
        let data = if packet.is_null() {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(packet, len) }
        };
        audio.packet(generation, data)
    })
    .unwrap_or(0)
}

impl Callback {
    /// 返回 false 表示要原生端让下一帧出关键帧。
    fn frame(&self, data: &[u8], key: bool, capture_us: u32, encode_us: u32) -> bool {
        // 丢了参考帧后，已经在硬件中排队的 P 帧也不能再发。永远为停止事件留一个位置。
        // 丢第一帧时已经要过关键帧，这里再要会连出两张。
        if !key && self.need_key.load(Ordering::Relaxed) {
            return true;
        }
        if self.tx.capacity() <= 1 {
            self.need_key.store(true, Ordering::Relaxed);
            return false;
        }
        let ok = self
            .tx
            .try_send(PipelineEvent::Frame(EncodedFrame {
                data: Bytes::copy_from_slice(data),
                is_keyframe: key,
                capture_us,
                encode_us,
            }))
            .is_ok();
        if ok
            && key
            && let Some((control, display, target)) = &self.control
        {
            control.activate(*display, *target);
        }
        self.need_key.store(!ok, Ordering::Relaxed);
        ok
    }
}

// 由原生串行队列调用。SCStream/VTCompressionSession 的借用数据仅在本次调用有效。
unsafe extern "C" fn on_frame(
    context: *const c_void,
    data: *const u8,
    len: usize,
    key: c_int,
    capture_us: u32,
    encode_us: u32,
    error: *const c_char,
) -> c_int {
    std::panic::catch_unwind(|| {
        let cb = unsafe { &*context.cast::<Callback>() };
        if !error.is_null() {
            if let Some((input, ..)) = &cb.control {
                input.stop();
            }
            let message = unsafe { CStr::from_ptr(error) }
                .to_string_lossy()
                .into_owned();
            let _ = cb.tx.try_send(PipelineEvent::Error {
                source: "macOS".into(),
                message,
            });
            return 0;
        }
        if data.is_null() || len == 0 {
            return 0;
        }
        let data = unsafe { std::slice::from_raw_parts(data, len) };
        cb.frame(data, key != 0, capture_us, encode_us).into()
    })
    .unwrap_or(0)
}

struct Pipeline {
    handle: NonNull<c_void>,
    callback: Arc<Callback>,
    profile: VideoProfile,
    kbps: AtomicU32,
}

// SAFETY: 所有原生状态都由同一个 GCD 串行队列保护。stop 返回后，回调不会再访问 Rust。
unsafe impl Send for Pipeline {}
unsafe impl Sync for Pipeline {}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.callback.gate.close();
        unsafe { gg_capture_stop(self.handle.as_ptr()) }
        if let Some((input, ..)) = &self.callback.control {
            input.stop();
        }
    }
}

impl VideoPipeline for Pipeline {
    fn update_profile(
        &self,
        profile: VideoProfile,
        bitrate: Option<u32>,
        _: Option<i32>,
        _: u32,
    ) -> Result<()> {
        ensure!(
            profile.height == self.profile.height
                && profile.fps == self.profile.fps
                && profile.codec == self.profile.codec,
            "分辨率、帧率或编码格式变化，需重建采集管线"
        );
        self.set_bitrate_kbps(profile.target_bitrate_kbps(bitrate))?;
        self.force_keyframe()
    }

    fn force_keyframe(&self) -> Result<()> {
        unsafe { gg_capture_keyframe(self.handle.as_ptr()) }
        Ok(())
    }

    fn set_bitrate_kbps(&self, kbps: u32) -> Result<()> {
        ensure!(kbps > 0, "码率必须大于 0");
        let status = unsafe { gg_capture_bitrate(self.handle.as_ptr(), kbps) };
        ensure!(status == 0, "VideoToolbox 更新码率失败 ({status})");
        self.kbps.store(kbps, Ordering::Relaxed);
        Ok(())
    }

    fn current_bitrate_kbps(&self) -> u32 {
        self.kbps.load(Ordering::Relaxed)
    }

    fn encoder_id(&self) -> Option<String> {
        Some(ENCODER_ID.into())
    }

    fn frame_gate(&self) -> Option<Arc<stream_host::FrameGate>> {
        Some(self.callback.gate.clone())
    }

    fn set_cursor_embedded(&self, embedded: bool) -> Result<()> {
        unsafe { gg_capture_set_cursor_embedded(self.handle.as_ptr(), embedded.into()) };
        Ok(())
    }
}

/// 每次会话独立创建，默认仅观看。模拟画面不会激活键鼠注入器。
#[derive(Default)]
pub struct MacPipelineFactory {
    input: Option<input::Input>,
    keep_awake: bool,
    audio: Option<audio::Audio>,
    clipboard: bool,
}

impl MacPipelineFactory {
    pub fn new(allow_input: bool, keep_awake: bool) -> Self {
        let input = (allow_input && input_access()).then(input::Input::default);
        diag::log!(
            "mac-host: keyboard/mouse injector enabled={}",
            input.is_some()
        );
        Self {
            input,
            keep_awake,
            audio: None,
            clipboard: true,
        }
    }

    pub fn with_system_audio(mut self, allowed: Arc<AtomicBool>) -> Self {
        self.audio = Some(audio::Audio::new(allowed));
        self
    }
}

impl VideoPipelineFactory for MacPipelineFactory {
    fn wan_startup_kbps(&self) -> Option<u32> {
        // VideoToolbox 在第一次接收报告之前就可能连续输出几百 KB。
        Some(3_200)
    }

    fn wan_refresh_after_frames(&self, codec: Codec) -> Option<u32> {
        // GGMacCapture 对 HEVC 设了 1800 帧的安全上限。留 50 帧给在途帧和编码器切换，
        // 避免 VideoToolbox 自行插入一个未经过码率调整的大关键帧。
        (codec == Codec::Hevc).then_some(1_750)
    }

    // 要不要连同本应用播放的声音一起采，在建采集流时就定了（见 `create` 里的 relay_playback）。
    fn start_audio_capture(&self, tx: mpsc::Sender<Bytes>, _relay_playback: bool) -> Option<Box<dyn Send>> {
        if let Some(audio) = &self.audio {
            return Some(audio.subscribe(tx));
        }
        diag::log!("mac-host: system audio sharing is off on this Mac");
        None
    }

    fn create_input_injector(&self) -> Option<Box<dyn InputInjector>> {
        self.input
            .clone()
            .map(|i| Box::new(i) as Box<dyn InputInjector>)
    }

    fn automatic_capture_api(&self, _: CaptureSource, _: CaptureMode) -> CaptureApi {
        CaptureApi::ScreenCaptureKit
    }

    fn retry_capture_errors(&self) -> bool {
        false
    }

    fn enumerate_monitors(&self) -> Vec<MonitorInfo> {
        enumerate_monitors()
    }

    fn display_layout_fingerprint(&self) -> Vec<(isize, i32, i32, i32, i32)> {
        layout_fingerprint(&displays())
    }

    fn supports_cursor_position(&self) -> bool {
        true
    }

    fn watch_cursor(
        &self,
        tx: mpsc::Sender<stream_host::CursorUpdate>,
        position: Option<stream_host::CursorPositionSender>,
    ) -> Option<Box<dyn Send>> {
        cursor::watch_cursor(tx, position).map(|w| Box::new(w) as Box<dyn Send>)
    }

    fn create_clipboard_session(&self) -> Option<Box<dyn stream_host::HostClipboardSession>> {
        self.clipboard
            .then(|| Box::new(crate::clipboard::MacHostClipboardSession::new()) as Box<dyn stream_host::HostClipboardSession>)
    }

    fn supported_codecs(&self) -> Vec<Codec> {
        hardware_codecs().to_vec()
    }

    fn encoders(&self) -> Vec<EncoderOption> {
        vec![EncoderOption {
            id: ENCODER_ID.into(),
            label: "Apple VideoToolbox".into(),
            codecs: self.supported_codecs(),
        }]
    }

    fn create(
        &self,
        config: &CaptureConfig,
        tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Box<dyn VideoPipeline>> {
        let profile = config.profile;
        ensure!(profile.is_valid(), "无效的视频档位");
        ensure!(
            hardware_codecs().contains(&profile.codec),
            "不支持 {} 硬件编码",
            profile.codec
        );
        ensure!(
            config
                .encoder_id
                .as_deref()
                .is_none_or(|id| id == ENCODER_ID),
            "未知的 Mac 编码器"
        );
        ensure!(tx.max_capacity() >= 2, "视频队列至少需要两个位置");
        let test = config.source == CaptureSource::Test;
        let display = if test {
            Display::default()
        } else {
            let i = config.monitor_index.max(0) as usize;
            *displays().get(i).context("所选显示器已断开")?
        };
        let target = profile.target_bitrate_kbps(config.bitrate_override_kbps);
        let kbps = config.wan_initial_kbps.unwrap_or(target).min(target);
        ensure!(kbps > 0, "码率必须大于 0");
        let params = Params {
            display: display.id,
            width: profile.width().unwrap().into(),
            height: profile.height.into(),
            fps: profile.fps.into(),
            kbps,
            key_interval: config.keyframe_interval_secs,
            hevc: (profile.codec == Codec::Hevc).into(),
            test: test.into(),
            keep_awake: self.keep_awake.into(),
            compact_refresh: config.wan_initial_kbps.is_some().into(),
            relay_playback: config.relay_playback.into(),
            cursor_embedded: config.cursor_embedded.into(),
        };
        let cb = Arc::new(Callback {
            audio: self.audio.clone().filter(|_| !test),
            control: self.input.clone().filter(|_| !test).map(|input| {
                (
                    input,
                    display,
                    InputTarget {
                        monitor_index: config.monitor_index,
                        video_width: params.width as u16,
                        video_height: profile.height,
                    },
                )
            }),
            tx,
            need_key: AtomicBool::new(true),
            gate: Arc::default(),
        });
        let mut error = [0; 1024];
        let handle = unsafe {
            gg_capture_create(
                &params,
                on_frame,
                cb.audio.as_ref().map(|_| on_audio as AudioHandler),
                on_diagnostic,
                Some(on_gate_wait),
                Arc::as_ptr(&cb).cast(),
                error.as_mut_ptr(),
                error.len(),
            )
        };
        let Some(handle) = NonNull::new(handle) else {
            if let Some((input, ..)) = &cb.control {
                input.stop();
            }
            let error = unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy();
            bail!("Mac 画面采集启动失败：{error}");
        };
        diag::log!(
            "mac-host: {} {} kbps display={} source={:?}",
            profile.log_label(),
            kbps,
            display.id,
            config.source
        );
        Ok(Box::new(Pipeline {
            handle,
            callback: cb,
            profile,
            kbps: AtomicU32::new(kbps),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn mixed_dpi_layout_and_cursor_mapping_match_physical_pixels() {
        let monitors = [
            Display {
                id: 1,
                width: 1920,
                height: 1080,
                x: 0,
                y: 0,
                points_w: 1920,
                points_h: 1080,
            },
            Display {
                id: 2,
                width: 3024,
                height: 1964,
                x: -1512,
                y: -200,
                points_w: 1512,
                points_h: 982,
            },
        ];
        let fp = layout_fingerprint(&monitors);
        assert_eq!(fp[0].3 - fp[0].1, 1920);
        assert_eq!(fp[0].4 - fp[0].2, 1080);
        assert_eq!(fp[1].3 - fp[1].1, 3024);
        assert_eq!(fp[1].4 - fp[1].2, 1964);
        assert!(fp[0].3 < fp[1].1);

        // Moving Retina display changes fingerprint even when dimensions stay identical.
        let moved = [monitors[0], Display { y: -150, ..monitors[1] }];
        assert_ne!(fp, layout_fingerprint(&moved));

        // 1x primary screen
        assert_eq!(map_cursor_point(&monitors, 100.0, 200.0), Some((100, 200)));
        // 2x Retina left display with negative origin: midpoint maps to exact physical center.
        let (mx, my) = map_cursor_point(&monitors, -1512.0 + 756.0, -200.0 + 491.0).unwrap();
        assert_eq!((mx - fp[1].1, my - fp[1].2), (1512, 982));
        // Outside all displays returns None.
        assert_eq!(map_cursor_point(&monitors, 2000.0, 100.0), None);
    }

    #[test]
    fn wan_refresh_precedes_the_hevc_encoder_limit_only() {
        let factory = MacPipelineFactory::default();
        assert_eq!(factory.wan_refresh_after_frames(Codec::H264), None);
        assert_eq!(factory.wan_refresh_after_frames(Codec::Hevc), Some(1_750));
    }

    #[test]
    fn full_queue_requires_keyframe_and_still_delivers_errors() {
        let (tx, mut rx) = mpsc::channel(3);
        let cb = Callback {
            audio: None,
            control: None,
            tx,
            need_key: AtomicBool::new(true),
            gate: Arc::default(),
        };
        cb.frame(&[1], false, 1, 2);
        assert!(rx.try_recv().is_err());
        assert!(cb.frame(&[2], true, 1, 2));
        assert!(cb.frame(&[3], false, 1, 2));
        assert!(!cb.frame(&[4], false, 1, 2));
        rx.try_recv().unwrap();
        cb.frame(&[5], false, 1, 2);
        assert!(cb.frame(&[6], true, 1, 2));
        unsafe {
            on_frame(
                (&raw const cb).cast(),
                std::ptr::null(),
                0,
                0,
                0,
                0,
                c"stopped".as_ptr(),
            );
        }
        rx.try_recv().unwrap();
        let PipelineEvent::Frame(f) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(f.is_keyframe);
        assert_eq!(f.data.as_ref(), &[6]);
        assert!(
            matches!(rx.try_recv(), Ok(PipelineEvent::Error {message, ..}) if message == "stopped")
        );
    }

    #[test]
    fn a_full_queue_asks_for_only_one_keyframe() {
        let (tx, mut rx) = mpsc::channel(3);
        let cb = Callback {
            audio: None,
            control: None,
            tx,
            need_key: AtomicBool::new(true),
            gate: Arc::default(),
        };
        assert!(cb.frame(&[1], true, 1, 2));
        assert!(cb.frame(&[2], false, 1, 2));
        assert!(!cb.frame(&[3], false, 1, 2), "队列满丢了参考帧，要补一张关键帧");
        // 丢帧时已经在编码器里的 P 帧照样丢，但不能再要一张
        assert!(cb.frame(&[4], false, 1, 2), "同一次丢帧只要一张关键帧");
        // 要来的关键帧还是放不下，得再要一次
        assert!(!cb.frame(&[5], true, 1, 2));
        rx.try_recv().unwrap();
        assert!(cb.frame(&[6], true, 1, 2));
        let sent: Vec<u8> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|event| {
                let PipelineEvent::Frame(frame) = event else { panic!() };
                frame.data[0]
            })
            .collect();
        assert_eq!(sent, [2, 6]);
    }

    #[test]
    fn invalid_profile_cannot_start_capture() {
        let mut cfg = CaptureConfig::default();
        cfg.profile.fps = 0;
        assert!(
            MacPipelineFactory::default()
                .create(&cfg, mpsc::channel(16).0)
                .is_err()
        );
        assert!(!MacPipelineFactory::default().retry_capture_errors());
        assert!(
            MacPipelineFactory::default()
                .create_input_injector()
                .is_none()
        );
    }

    fn next_frame(rx: &mut mpsc::Receiver<PipelineEvent>, want_key: bool) -> EncodedFrame {
        let start = Instant::now();
        loop {
            match rx.try_recv() {
                Ok(PipelineEvent::Frame(f)) if !want_key || f.is_keyframe => return f,
                Ok(PipelineEvent::Frame(_)) => {}
                Err(mpsc::error::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                other => panic!("unexpected capture result {other:?}"),
            }
            assert!(
                start.elapsed() < Duration::from_secs(4),
                "capture timed out"
            );
        }
    }

    /// 闸门关着时，调码率和请求关键帧都不能跟着等；放行后先出来的就是请求的关键帧。
    #[test]
    #[ignore = "需要硬件编码器"]
    fn a_held_frame_does_not_block_the_session() {
        for &codec in hardware_codecs() {
            let cfg = CaptureConfig {
                source: CaptureSource::Test,
                profile: VideoProfile { codec, height: 1080, ..Default::default() },
                wan_initial_kbps: Some(3_200),
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(64);
            let pipeline = MacPipelineFactory::default().create(&cfg, tx).unwrap();
            assert!(next_frame(&mut rx, false).is_keyframe);
            let gate = pipeline.frame_gate().unwrap();
            let start = Instant::now();
            while !gate.set_hold(true) {
                assert!(start.elapsed() < Duration::from_secs(2), "no frame reached the gate");
                std::thread::sleep(Duration::from_millis(1));
            }
            let start = Instant::now();
            pipeline.set_bitrate_kbps(2_000).unwrap();
            pipeline.force_keyframe().unwrap();
            pipeline.set_bitrate_kbps(1_800).unwrap();
            let took = start.elapsed();
            assert!(took < Duration::from_millis(300), "session blocked for {took:?}");
            std::thread::sleep(Duration::from_millis(100));
            while rx.try_recv().is_ok() {}
            gate.set_hold(false);
            assert!(next_frame(&mut rx, false).is_keyframe);
            let keys = (0..20).filter(|_| next_frame(&mut rx, false).is_keyframe).count();
            assert_eq!(keys, 0, "{codec:?}: extra keyframes after the requested one");
            // 关着闸时也能停下
            while !gate.set_hold(true) {
                std::thread::sleep(Duration::from_millis(1));
            }
            let start = Instant::now();
            drop(pipeline);
            assert!(start.elapsed() < Duration::from_millis(500));
        }
    }

    /// 线路一直堵着、对方又反复请求关键帧时，仍要每秒放出一帧，否则会话会被当成采集停顿而断开。
    #[test]
    #[ignore = "需要硬件编码器"]
    fn a_congested_link_still_gets_a_frame_every_second() {
        for (height, request_ms) in [(1080, 150), (1080, 900), (2160, 400)] {
            let cfg = CaptureConfig {
                source: CaptureSource::Test,
                profile: VideoProfile { codec: Codec::H264, height, ..Default::default() },
                wan_initial_kbps: Some(3_200),
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(64);
            let pipeline = MacPipelineFactory::default().create(&cfg, tx).unwrap();
            next_frame(&mut rx, false);
            let gate = pipeline.frame_gate().unwrap();
            gate.set_hold(true);
            let start = Instant::now();
            let (mut last, mut requested) = (start, start);
            let (mut frames, mut longest) = (0, Duration::ZERO);
            while start.elapsed() < Duration::from_millis(4_500) {
                if requested.elapsed() >= Duration::from_millis(request_ms) {
                    requested = Instant::now();
                    pipeline.force_keyframe().unwrap();
                }
                while let Ok(PipelineEvent::Frame(_)) = rx.try_recv() {
                    longest = longest.max(last.elapsed());
                    last = Instant::now();
                    frames += 1;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            longest = longest.max(last.elapsed());
            eprintln!("{height}p request every {request_ms} ms: frames={frames} longest gap={longest:?}");
            assert!(longest < Duration::from_millis(1_500), "no frame for {longest:?}");
            // 闸门仍然要起作用
            assert!(frames <= 9, "{frames} frames passed a closed gate");
        }
    }

    /// 闸门一直没开、画面等到超时才放行：请求一次关键帧也只能出一张，排在后面的旧画面不能再补一张。
    #[test]
    #[ignore = "需要硬件编码器"]
    fn a_request_on_a_congested_link_makes_one_keyframe() {
        for &codec in hardware_codecs() {
            let cfg = CaptureConfig {
                source: CaptureSource::Test,
                profile: VideoProfile { codec, height: 1080, ..Default::default() },
                wan_initial_kbps: Some(3_200),
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(64);
            let pipeline = MacPipelineFactory::default().create(&cfg, tx).unwrap();
            assert!(next_frame(&mut rx, false).is_keyframe);
            let gate = pipeline.frame_gate().unwrap();
            let start = Instant::now();
            while !gate.set_hold(true) {
                assert!(start.elapsed() < Duration::from_secs(2), "no frame reached the gate");
                std::thread::sleep(Duration::from_millis(1));
            }
            // 只有一帧在等时请求，关键帧才会排在它后面
            pipeline.force_keyframe().unwrap();
            let start = Instant::now();
            let (mut frames, mut keys) = (0, 0);
            while start.elapsed() < Duration::from_millis(3_500) {
                while let Ok(PipelineEvent::Frame(frame)) = rx.try_recv() {
                    frames += 1;
                    keys += usize::from(frame.is_keyframe);
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(frames >= 3, "{codec:?}: only {frames} frames");
            assert_eq!(keys, 1, "{codec:?}: keyframes in {frames} frames");
        }
    }

    /// 等待期间请求了两次关键帧，放行后也只出一张。
    #[test]
    #[ignore = "需要硬件编码器"]
    fn a_repeated_request_while_held_makes_one_keyframe() {
        for &codec in hardware_codecs() {
            let cfg = CaptureConfig {
                source: CaptureSource::Test,
                profile: VideoProfile { codec, height: 1080, ..Default::default() },
                wan_initial_kbps: Some(3_200),
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(64);
            let pipeline = MacPipelineFactory::default().create(&cfg, tx).unwrap();
            assert!(next_frame(&mut rx, false).is_keyframe);
            let gate = pipeline.frame_gate().unwrap();
            let start = Instant::now();
            while !gate.set_hold(true) {
                assert!(start.elapsed() < Duration::from_secs(2), "no frame reached the gate");
                std::thread::sleep(Duration::from_millis(1));
            }
            for _ in 0..2 {
                pipeline.force_keyframe().unwrap();
                // 等被请求的帧排进闸门
                std::thread::sleep(Duration::from_millis(60));
            }
            while rx.try_recv().is_ok() {}
            gate.set_hold(false);
            let keys = (0..30).filter(|_| next_frame(&mut rx, false).is_keyframe).count();
            assert_eq!(keys, 1, "{codec:?}");
        }
    }

    fn assert_random_access(first: &EncodedFrame, codec: Codec) {
        assert!(first.is_keyframe);
        assert!(first.data.starts_with(&[0, 0, 0, 1]));
        let kinds: Vec<_> = first
            .data
            .windows(5)
            .filter(|w| w[..4] == [0, 0, 0, 1])
            .map(|w| {
                if codec == Codec::Hevc {
                    (w[4] >> 1) & 63
                } else {
                    w[4] & 31
                }
            })
            .collect();
        if codec == Codec::Hevc {
            assert!([32, 33, 34].iter().all(|k| kinds.contains(k)));
            assert!(kinds.iter().any(|k| (16..=21).contains(k)));
        } else {
            assert!([7, 8, 5].iter().all(|k| kinds.contains(k)));
        }
    }

    fn exercise(source: CaptureSource, height: u16) {
        check_host(source).unwrap();
        for &codec in hardware_codecs() {
            let profile = VideoProfile {
                codec,
                height,
                ..Default::default()
            };
            let cfg = CaptureConfig {
                source,
                profile,
                wan_initial_kbps: (source == CaptureSource::Test && height == 1080)
                    .then_some(3_200),
                ..Default::default()
            };
            let (tx, mut rx) = mpsc::channel(16);
            let pipeline = MacPipelineFactory::default().create(&cfg, tx).unwrap();
            let first = next_frame(&mut rx, false);
            assert_random_access(&first, codec);
            if let Some(initial) = cfg.wan_initial_kbps {
                assert_eq!(pipeline.current_bitrate_kbps(), initial);
            }
            let _ = next_frame(&mut rx, false);
            pipeline.set_bitrate_kbps(3500).unwrap();
            assert_eq!(pipeline.current_bitrate_kbps(), 3500);
            pipeline.force_keyframe().unwrap();
            let kf = next_frame(&mut rx, true);
            assert_random_access(&kf, codec);
            if cfg.wan_initial_kbps.is_some() {
                pipeline.set_bitrate_kbps(3_200).unwrap();
                pipeline.force_keyframe().unwrap();
                assert_random_access(&next_frame(&mut rx, true), codec);
                assert_eq!(pipeline.current_bitrate_kbps(), 3_200);
            }
            eprintln!(
                "{source:?} {} keyframe={} bytes encode={}us",
                profile.log_label(),
                kf.data.len(),
                kf.encode_us
            );
            let mut changed = profile;
            changed.height = if height == 720 { 1080 } else { 720 };
            assert!(pipeline.update_profile(changed, None, None, 0).is_err());
            drop(pipeline);
            assert!(rx.is_closed());
        }
    }

    #[test]
    #[ignore = "requires VideoToolbox hardware encoding"]
    fn hardware_encode_and_restart() {
        exercise(CaptureSource::Test, 720);
        exercise(CaptureSource::Test, 2160);
        exercise(CaptureSource::Test, 1080);
    }

    #[test]
    #[ignore = "requires unlocked desktop and screen recording permission, no networking or files"]
    fn local_desktop_encode() {
        exercise(CaptureSource::Desktop, 720);
        exercise(CaptureSource::Desktop, 2160);
    }
}
