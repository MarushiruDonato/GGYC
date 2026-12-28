//! Mac 媒体后端：ScreenCaptureKit 采集、VideoToolbox 硬件编解码、Metal 显示与原生中文 HUD。

#[cfg(target_os = "macos")]
mod clipboard;
#[cfg(target_os = "macos")]
pub mod host;

#[cfg(any(test, target_os = "macos"))]
mod timing;

#[cfg(target_os = "macos")]
mod macos_impl {
    use super::timing::{ScheduleDecision, ScheduleGate, Timing, cursor_source_width};
    use std::{
        collections::{BTreeMap, VecDeque},
        ffi::{CStr, CString, c_char, c_double, c_int, c_void},
        time::{Duration, Instant},
    };

    /// 等待解码完成记录的帧数上限
    const MAX_PENDING_PUSH: usize = 240;

    mod audio;
    use audio::AudioPlayback;

    use anyhow::{Context, Result, bail};
    use gstreamer as gst;
    use stream_client::audio::AudioRetry;
    use stream_client::{DecodeSample, HudSnapshot, PresentSample, UiAction, VideoSink};
    use stream_proto::{
        Codec, CompletedFrame, CursorShape, InputEvent, MouseButton, Quality, VideoProfile,
        input::mac_keycode_to_hid,
    };

    /// 只扫描随 .app 签名的插件。命令行开发构建继续用本地 SDK。
    ///
    /// # Safety
    /// 只能在进程尚未创建其他线程时调用。
    pub unsafe fn prepare_bundle_env() -> Result<()> {
        use std::env;
        let exe = env::current_exe()?;
        let Some(contents) = exe.parent().and_then(|p| p.parent()).filter(|p| p.ends_with("Contents")) else {
            return Ok(());
        };
        let plugins = contents.join("PlugIns");
        if !plugins.is_dir() {
            bail!("应用缺少媒体插件目录 {}", plugins.display());
        }
        unsafe {
            env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", env::join_paths([plugins])?);
            env::set_var("GST_PLUGIN_PATH_1_0", "");
            // 内置插件不需要在另一台 Mac 上寻找开发机的 gst-plugin-scanner。
            env::set_var("GST_REGISTRY_FORK", "no");
            if let Some(home) = env::var_os("HOME") {
                let cache = std::path::PathBuf::from(home).join("Library/Caches/GGYC");
                env::set_var("GST_REGISTRY_1_0", cache.join("gst-registry.bin"));
            }
        }
        Ok(())
    }

    /// 打包自检。单独验证音频插件，避免会话已开始才发现无声。
    pub fn check_plugins() -> Result<()> {
        gst::init().context("GStreamer 初始化失败")?;
        for name in ["appsrc", "capsfilter", "opusdec", "audioconvert", "audioresample", "osxaudiosink"] {
            gst::ElementFactory::make(name).build().with_context(|| format!("加载媒体组件 {name} 失败"))?;
        }
        Ok(())
    }

    const PWP_CODEC_H264: c_int = 1;
    const PWP_CODEC_HEVC: c_int = 3;
    const PWP_EVENT_QUIT: c_int = 2;
    mod session;
    pub use session::MacSessionHandle;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct PwpStat {
        pts: u64,
        decode_done_ns: u64,
        submit_ns: u64,
        presented_ns: u64,
        gpu_end_ns: u64,
        codec: i32,
        flags: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct GgycMenuAction {
        kind: i32,
        arg1: i32,
        arg2: i32,
        arg3: i32,
    }

    unsafe extern "C" {
        fn pwp_app_init();
        fn pwp_app_pump(timeout_sec: c_double);
        fn pwp_last_error() -> *const c_char;
        fn pwp_create(display_sync: c_int, drawables: c_int, title: *const c_char, w:u32, h:u32, control:c_int) -> *mut c_void;
        fn pwp_begin_stream(handle: *mut c_void) -> c_int;
        fn pwp_set_active(handle: *mut c_void, codec: c_int);
        fn pwp_hevc_supported() -> c_int;
        fn pwp_decode(
            handle: *mut c_void,
            codec: c_int,
            data: *const u8,
            len: usize,
            pts: u64,
            is_keyframe: c_int,
        ) -> c_int;
        fn pwp_end_stream(handle: *mut c_void);
        fn pwp_destroy(handle: *mut c_void);
        fn pwp_poll_event(handle: *mut c_void) -> c_int;
        fn pwp_drain_stats(handle: *mut c_void, out: *mut PwpStat, max: c_int) -> c_int;
        fn pwp_drain_decoded(handle: *mut c_void, pts: *mut u64, done: *mut u64, max: c_int) -> c_int;
        fn pwp_now() -> u64;
        fn pwp_stat_size() -> c_int;
        fn pwp_update_ui(handle:*mut c_void, bytes:*const u8, len:usize);
        fn pwp_window_size(handle:*mut c_void, width:*mut u32, height:*mut u32);
        fn pwp_poll_menu_action(handle: *mut c_void, out: *mut GgycMenuAction) -> c_int;
        fn pwp_set_input_callback(
            handle: *mut c_void,
            cb: Option<unsafe extern "C" fn(*mut c_void, i32, i32, i32)>,
            ctx: *mut c_void,
        );
        fn pwp_set_focus_callback(
            handle: *mut c_void,
            cb: Option<unsafe extern "C" fn(*mut c_void, i32)>,
            ctx: *mut c_void,
        );
        fn pwp_set_remote_cursor(
            handle: *mut c_void,
            rgba: *const u8,
            len: usize,
            width: c_int,
            height: c_int,
            hot_x: c_int,
            hot_y: c_int,
            source_width_px: c_int,
        );
        fn pwp_set_remote_cursor_visible(handle: *mut c_void, visible: c_int);
        fn pwp_set_remote_cursor_position(
            handle: *mut c_void,
            visible: c_int,
            x: u32,
            y: u32,
            source_width: u32,
            source_height: u32,
        );
    }

    fn last_pwp_error() -> String {
        unsafe {
            let ptr = pwp_last_error();
            if ptr.is_null() {
                "unknown presenter error".to_string()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }

    unsafe extern "C" fn focus_trampoline(ctx: *mut c_void, focused: i32) {
        let handle = unsafe { &*(ctx as *const super::clipboard::MacClientClipboardHandle) };
        handle.notify_focus(focused != 0);
    }

    /// 展示器在主线程上报键鼠事件（含义见 ggyc_mac_presenter.m 的 GgycInputCallback）。
    /// `ctx` 是 `MacVideoSink` 持有的发送端，注销回调之后才会释放。
    unsafe extern "C" fn input_trampoline(ctx: *mut c_void, kind: i32, a: i32, b: i32) {
        let tx = unsafe { &*(ctx as *const stream_client::LocalInputSender) };
        let event = match kind {
            1 => InputEvent::MouseMove { x: a as u16, y: b as u16 },
            2 => match MouseButton::from_u8(a as u8) {
                Some(button) => InputEvent::MouseButton { button, down: b != 0 },
                None => return,
            },
            3 => InputEvent::Wheel { dx: a as i16, dy: b as i16 },
            4 => match mac_keycode_to_hid(a as u16) {
                Some(hid) => InputEvent::Key { hid, down: b != 0 },
                None => return,
            },
            5 => InputEvent::ReleaseAll,
            6 => InputEvent::Key { hid: a as u16, down: b != 0 },
            _ => return,
        };
        tx.send(event);
    }

    /// 在 macOS 主线程运行 AppKit RunLoop，并在后台线程执行异步任务（保证 NSWindow 不死锁）。
    pub fn run_with_appkit<T, F>(worker: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T> + Send + 'static,
    {
        unsafe { pwp_app_init() };
        let handle = std::thread::Builder::new()
            .name("ggyc-mac-worker".into())
            .spawn(worker)
            .context("创建 macOS 工作线程失败")?;

        // 用 is_finished 判断：工作线程 panic 时也能退出循环，不会留下卡死的窗口
        while !handle.is_finished() {
            unsafe { pwp_app_pump(0.016) };
        }
        handle
            .join()
            .map_err(|_| anyhow::anyhow!("macOS 工作线程意外崩溃"))?
    }

    pub struct MacVideoSink {
        /// 本机有 HEVC 硬件解码
        hevc_supported: bool,
        /// 当前在解的编码格式，跟着收到的帧切换
        active: Codec,
        timing: Timing,
        scheduled: VecDeque<(Instant, CompletedFrame)>,
        scheduled_bytes: usize,
        schedule_gate: ScheduleGate,
        presenter: *mut c_void,
        window: std::sync::Arc<session::Presenter>,
        encoders: Vec<String>,
        queued_action: Option<UiAction>,
        last_sim: stream_proto::netsim::NetworkSim,
        waiting_for_frame: bool,
        host_recovering: bool,
        /// pts → (frame_id, capture_ts_us, 推入解码器的时刻 [pwp_now 纳秒])
        pending_push: BTreeMap<u64, (u32, u64, u64)>,
        decode_samples: VecDeque<DecodeSample>,
        present_samples: VecDeque<PresentSample>,
        keyframe_needed: bool,
        finished: bool,
        /// 交给展示器回调用的发送端（`Box::into_raw`），Drop 时注销回调后释放
        input_tx: *mut stream_client::LocalInputSender,
        input_rx: Option<stream_client::LocalInputReceiver>,
        focus_ctx: *mut super::clipboard::MacClientClipboardHandle,
        clip_session: Option<Box<dyn stream_client::ClientClipboardSession>>,
        /// 收到第一个音频帧时才创建；创建或播放失败后隔几秒再试
        audio: Option<AudioPlayback>,
        audio_retry: AudioRetry,
    }

    // `presenter` 内部方法均为线程安全（通过 mutex/dispatch_async 同步）
    unsafe impl Send for MacVideoSink {}

    impl MacVideoSink {
        /// `control`：启动后是否立刻把键鼠转发给主机（之后可用 ⌃⌥⇧Z 或菜单切换）。
        pub fn new(title: &str, display_sync: bool, control: bool) -> Result<Self> {
            MacSessionHandle::create(title, display_sync, control, true,
                stream_client::window::SessionStage::Streaming, None)?.attach_sink()
        }

        fn attach(window: std::sync::Arc<session::Presenter>) -> Result<Self> {
            let presenter = window.raw;
            if unsafe { pwp_begin_stream(presenter) } != 0 {
                bail!("会话窗口已关闭");
            }
            unsafe { pwp_set_active(presenter, PWP_CODEC_H264) };
            let hevc_supported = unsafe { pwp_hevc_supported() } != 0;

            let (tx, rx) = stream_client::input_channel();
            let input_tx = Box::into_raw(Box::new(tx));
            let (focus_handle, clip_session) = super::clipboard::MacClientClipboardSession::new_pair(&window.peer.lock().unwrap());
            let focus_ctx = Box::into_raw(Box::new(focus_handle));
            unsafe {
                pwp_set_input_callback(presenter, Some(input_trampoline), input_tx as *mut c_void);
                pwp_set_focus_callback(presenter, Some(focus_trampoline), focus_ctx as *mut c_void);
            }

            Ok(Self {
                audio: None,
                audio_retry: AudioRetry::default(),
                input_tx,
                input_rx: Some(rx),
                focus_ctx,
                clip_session: Some(clip_session),
                hevc_supported,
                active: Codec::H264,
                timing: Timing::default(),
                scheduled: VecDeque::new(),
                scheduled_bytes: 0,
                schedule_gate: ScheduleGate::default(),
                presenter,
                window,
                encoders: Vec::new(),
                queued_action: None,
                last_sim: stream_proto::netsim::NetworkSim::default(),
                waiting_for_frame: true,
                host_recovering: false,
                pending_push: BTreeMap::new(),
                decode_samples: VecDeque::new(),
                present_samples: VecDeque::new(),
                keyframe_needed: false,
                finished: false,
            })
        }

        fn audio_failed(&mut self, err: &anyhow::Error) {
            self.audio = None;
            if self.audio_retry.failed(Instant::now()) {
                diag::warn!("mac-client: 声音播放不了，之后会一直重试: {err:#}");
            }
        }

        /// 解码完成记录来自解码回调（解码输出时刻），上屏记录只用于"解码 → 上屏"统计。
        fn poll_presenter_stats(&mut self) {
            let mut pts = [0u64; 256];
            let mut done = [0u64; 256];
            loop {
                let n = unsafe {
                    pwp_drain_decoded(self.presenter, pts.as_mut_ptr(), done.as_mut_ptr(), 256)
                };
                if n <= 0 {
                    break;
                }
                let now = Instant::now();
                let now_ns = unsafe { pwp_now() };
                for i in 0..n as usize {
                    if let Some((frame_id, capture_ts_us, pushed_ns)) = self.pending_push.remove(&pts[i]) {
                        let decode_ms = done[i].saturating_sub(pushed_ns) as f64 / 1_000_000.0;
                        let decoded_at = now
                            .checked_sub(Duration::from_nanos(now_ns.saturating_sub(done[i])))
                            .unwrap_or(now);
                        self.decode_samples.push_back(DecodeSample {
                            frame_id,
                            capture_ts_us,
                            decode_ms,
                            decoded_at,
                        });
                    }
                }
                if (n as usize) < 256 {
                    break;
                }
            }

            let mut ring = [PwpStat::default(); 256];
            loop {
                let n = unsafe { pwp_drain_stats(self.presenter, ring.as_mut_ptr(), 256) };
                if n <= 0 {
                    break;
                }
                for st in &ring[..n as usize] {
                    if st.presented_ns > 0 && st.decode_done_ns > 0 {
                        self.present_samples.push_back(PresentSample {
                            decode_done_ns: st.decode_done_ns,
                            presented_ns: st.presented_ns,
                        });
                    }
                }
                if (n as usize) < 256 {
                    break;
                }
            }
        }
    }

    impl VideoSink for MacVideoSink {
        fn check_video_health(&mut self, host_recovering: bool) -> Result<()> {
            if host_recovering && !self.host_recovering {
                self.show_recovery();
            }
            self.host_recovering = host_recovering;
            Ok(())
        }

        fn supported_codecs(&self) -> Vec<Codec> {
            let mut codecs = vec![Codec::H264];
            if self.hevc_supported {
                codecs.push(Codec::Hevc);
            }
            codecs
        }

        fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()> {
            let pwp_codec = match frame.codec {
                Codec::H264 => PWP_CODEC_H264,
                Codec::Hevc if self.hevc_supported => PWP_CODEC_HEVC,
                other => bail!("收到本机不支持解码的 {other} 视频"),
            };
            // 主机换了编码格式：从关键帧开始切换
            if self.active != frame.codec {
                if !frame.is_keyframe {
                    self.keyframe_needed = true;
                    return Ok(());
                }
                self.poll_presenter_stats();
                self.pending_push.clear();
                self.active = frame.codec;
                unsafe { pwp_set_active(self.presenter, pwp_codec) };
            }

            let pts_ns = u64::from(frame.frame_id) * 1_000_000;
            // 只淘汰最旧的记录（pts 随帧号递增），不整体清空
            while self.pending_push.len() >= MAX_PENDING_PUSH {
                self.pending_push.pop_first();
            }
            self.pending_push
                .insert(pts_ns, (frame.frame_id, frame.capture_ts_us, unsafe { pwp_now() }));
            let rc = unsafe {
                pwp_decode(
                    self.presenter,
                    pwp_codec,
                    frame.payload.as_ptr(),
                    frame.payload.len(),
                    pts_ns,
                    c_int::from(frame.is_keyframe),
                )
            };
            if rc != 0 {
                self.pending_push.remove(&pts_ns);
            }
            match rc {
                0 | 2 => {} // 2：仅参数集，无输出
                // 解码器要从关键帧重新开始（会话失效或上一帧解码出错）
                1 => self.keyframe_needed = true,
                _ => bail!("VideoToolbox {} 解码失败: {}", frame.codec, last_pwp_error()),
            }
            Ok(())
        }

        fn set_playout_delay(&mut self, delay: Option<Duration>) {
            self.timing.playout = delay.unwrap_or_default();
            if let Some(playback) = &mut self.audio {
                playback.sync_timing(&self.timing);
            }
        }

        fn set_audio_offset(&mut self, ms: i32) {
            self.timing.offset_ms = stream_client::clamp_audio_offset(ms);
            if let Some(playback) = &mut self.audio {
                playback.sync_timing(&self.timing);
            }
        }

        fn push_encoded_at(&mut self, frame: &CompletedFrame, due: Option<Instant>) -> Result<()> {
            let decision = self.schedule_gate.decide(
                self.scheduled.len(), self.scheduled_bytes, frame.payload.len(), frame.is_keyframe,
            );
            match decision {
                ScheduleDecision::Drop => return Ok(()),
                ScheduleDecision::ClearAndRequest | ScheduleDecision::ReplaceWithKeyframe => {
                    self.scheduled.clear();
                    self.scheduled_bytes = 0;
                    if decision == ScheduleDecision::ClearAndRequest {
                        self.keyframe_needed = true;
                        return Ok(());
                    }
                }
                ScheduleDecision::Keep => {}
            }
            let now = Instant::now();
            let due = self.timing.video_due(now, due, self.scheduled.back().map(|(at, _)| *at));
            if self.scheduled.is_empty() && due <= now {
                return self.push_encoded(frame);
            }
            self.scheduled_bytes += frame.payload.len();
            self.scheduled.push_back((due, frame.clone()));
            Ok(())
        }

        fn next_decode_deadline(&self) -> Option<Instant> {
            self.scheduled.front().map(|(at, _)| *at)
        }

        fn submit_due_frames(&mut self, now: Instant) -> Result<()> {
            while self.scheduled.front().is_some_and(|(at, _)| *at <= now) {
                let (_, frame) = self.scheduled.pop_front().unwrap();
                self.scheduled_bytes -= frame.payload.len();
                self.push_encoded(&frame)?;
            }
            Ok(())
        }

        fn drain_decode_samples(&mut self) -> Vec<DecodeSample> {
            self.poll_presenter_stats();
            if !self.finished && self.waiting_for_frame && !self.decode_samples.is_empty() {
                self.waiting_for_frame = false;
                self.window.show_video();
            }
            self.decode_samples.drain(..).collect()
        }

        fn drain_present_samples(&mut self) -> Vec<PresentSample> {
            self.poll_presenter_stats();
            self.present_samples.drain(..).collect()
        }

        fn update_hud(&mut self, hud: &HudSnapshot) {
            self.update_controls(hud);
        }

        fn poll_ui_action(&mut self) -> Option<UiAction> {
            self.next_action()
        }

        fn take_keyframe_request(&mut self) -> bool {
            std::mem::take(&mut self.keyframe_needed)
        }

        fn take_input_events(&mut self) -> Option<stream_client::LocalInputReceiver> {
            self.input_rx.take()
        }

        fn supports_clipboard(&self) -> bool {
            true
        }

        fn take_clipboard_session(&mut self) -> Option<Box<dyn stream_client::ClientClipboardSession>> {
            self.clip_session.take()
        }

        fn push_audio(&mut self, seq: u32, payload: &[u8]) {
            if self.finished {
                return;
            }
            if self.audio.is_none() {
                if !self.audio_retry.ready(Instant::now()) {
                    return;
                }
                match AudioPlayback::new(&self.timing) {
                    Ok(playback) => {
                        self.audio = Some(playback);
                    }
                    Err(err) => {
                        self.audio_failed(&err);
                        return;
                    }
                }
            }
            if let Some(playback) = &mut self.audio
                && let Err(err) = playback.push(seq, payload)
            {
                self.audio_failed(&err);
            }
        }

        fn poll_audio(&mut self) {
            if let Some(playback) = &mut self.audio
                && let Err(err) = playback.poll()
            {
                self.audio_failed(&err);
            }
        }

        fn set_remote_cursor(&mut self, shape: &CursorShape, source_width_px: u32) {
            if !shape.is_valid() {
                return;
            }
            unsafe {
                pwp_set_remote_cursor(
                    self.presenter,
                    shape.rgba.as_ptr(),
                    shape.rgba.len(),
                    c_int::from(shape.width),
                    c_int::from(shape.height),
                    c_int::from(shape.hot_x),
                    c_int::from(shape.hot_y),
                    // 展示器按"画面宽度 ÷ 显示器宽度"缩放光标；主机还要再放大 scale_percent，
                    // 等价于把显示器宽度按同样比例缩小
                    cursor_source_width(source_width_px, shape.scale_percent.into()),
                );
            }
        }

        fn set_remote_cursor_visible(&mut self, visible: bool) {
            unsafe { pwp_set_remote_cursor_visible(self.presenter, c_int::from(visible)) };
        }

        fn supports_cursor_position(&self) -> bool {
            true
        }

        fn set_remote_cursor_position(&mut self, position: Option<stream_client::RemoteCursorPosition>) {
            unsafe {
                match position {
                    Some(p) => pwp_set_remote_cursor_position(
                        self.presenter,
                        1,
                        p.x,
                        p.y,
                        p.source_width,
                        p.source_height,
                    ),
                    None => pwp_set_remote_cursor_position(self.presenter, 0, 0, 0, 0, 0),
                }
            }
        }

        fn finish(&mut self) -> Result<()> {
            if self.finished {
                return Ok(());
            }
            self.finished = true;
            self.scheduled.clear();
            self.scheduled_bytes = 0;
            self.audio = None;
            unsafe { pwp_end_stream(self.presenter) };
            self.poll_presenter_stats();
            self.pending_push.clear();
            Ok(())
        }
    }

    impl Drop for MacVideoSink {
        fn drop(&mut self) {
            let _ = self.finish();
            if !self.presenter.is_null() {
                // 先注销回调（返回后保证没有回调在执行），再释放发送端
                unsafe {
                    pwp_set_input_callback(self.presenter, None, std::ptr::null_mut());
                    pwp_set_focus_callback(self.presenter, None, std::ptr::null_mut());
                }
                self.presenter = std::ptr::null_mut();
            }
            if !self.input_tx.is_null() {
                drop(unsafe { Box::from_raw(self.input_tx) });
                self.input_tx = std::ptr::null_mut();
            }
            if !self.focus_ctx.is_null() {
                drop(unsafe { Box::from_raw(self.focus_ctx) });
                self.focus_ctx = std::ptr::null_mut();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use stream_host::{CaptureConfig, CaptureSource, PipelineEvent, VideoPipelineFactory};

        unsafe extern "C" {
            fn pwp_create_offscreen() -> *mut c_void;
        }

        struct Decoder(*mut c_void);

        impl Decoder {
            fn new() -> Self {
                let raw = unsafe { pwp_create_offscreen() };
                assert!(!raw.is_null(), "{}", last_pwp_error());
                Self(raw)
            }

            fn decode(&self, codec: c_int, data: &[u8], pts: u64, key: bool) -> c_int {
                unsafe {
                    pwp_set_active(self.0, codec);
                    pwp_decode(self.0, codec, data.as_ptr(), data.len(), pts, key.into())
                }
            }

            /// 等下一帧解码完成，返回它的时间戳
            fn next(&self, wait: Duration) -> Option<u64> {
                let start = Instant::now();
                let (mut pts, mut done) = (0, 0);
                while start.elapsed() < wait {
                    if unsafe { pwp_drain_decoded(self.0, &mut pts, &mut done, 1) } == 1 {
                        return Some(pts);
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
                None
            }
        }

        impl Drop for Decoder {
            fn drop(&mut self) {
                unsafe { pwp_destroy(self.0) };
            }
        }

        fn encode(codec: Codec, height: u16, count: usize) -> Vec<(Vec<u8>, bool)> {
            let cfg = CaptureConfig {
                source: CaptureSource::Test,
                profile: VideoProfile { codec, height, ..Default::default() },
                ..Default::default()
            };
            let (tx, mut rx) = tokio::sync::mpsc::channel(256);
            let pipeline = crate::host::MacPipelineFactory::default().create(&cfg, tx).unwrap();
            let mut frames = Vec::new();
            while frames.len() < count {
                match rx.blocking_recv() {
                    Some(PipelineEvent::Frame(f)) => frames.push((f.data.to_vec(), f.is_keyframe)),
                    _ => panic!("encoder stopped"),
                }
            }
            drop(pipeline);
            frames
        }

        /// 每一帧送进去就要马上解出来，不能等后面的帧到了才输出。
        #[test]
        #[ignore = "需要硬件编解码器"]
        fn every_frame_is_decoded_without_waiting_for_later_ones() {
            let decoder = Decoder::new();
            for (codec, id, height) in [
                (Codec::H264, PWP_CODEC_H264, 1080),
                (Codec::Hevc, PWP_CODEC_HEVC, 1080),
                (Codec::H264, PWP_CODEC_H264, 2160),
            ] {
                let mut slowest = Duration::ZERO;
                let mut total = Duration::ZERO;
                let frames = encode(codec, height, 40);
                for (i, (data, key)) in frames.iter().enumerate() {
                    let start = Instant::now();
                    assert_eq!(decoder.decode(id, data, i as u64, *key), 0, "{}", last_pwp_error());
                    assert_eq!(decoder.next(Duration::from_millis(500)), Some(i as u64), "{codec} frame {i} was held back");
                    if i > 0 {
                        slowest = slowest.max(start.elapsed());
                        total += start.elapsed();
                    }
                }
                eprintln!("{codec} {height}p: average {:?}, slowest {slowest:?}", total / (frames.len() as u32 - 1));
            }
        }

        /// 数据损坏后要求关键帧，收到关键帧就能恢复。
        #[test]
        #[ignore = "需要硬件编解码器"]
        fn decoding_resumes_at_a_keyframe() {
            for (codec, id) in [(Codec::H264, PWP_CODEC_H264), (Codec::Hevc, PWP_CODEC_HEVC)] {
                let decoder = Decoder::new();
                let frames = encode(codec, 1080, 3);
                assert_eq!(decoder.decode(id, &frames[1].0, 1, false), 1, "no parameter sets yet");
                assert_eq!(decoder.decode(id, &frames[0].0, 2, true), 0);
                assert_eq!(decoder.next(Duration::from_secs(1)), Some(2));
                assert_eq!(decoder.decode(id, &[0, 0, 0, 1], 3, false), -1);
                assert_eq!(decoder.decode(id, &frames[0].0, 4, true), 0);
                assert_eq!(decoder.next(Duration::from_secs(1)), Some(4));
                assert_eq!(decoder.decode(id, &frames[1].0, 5, false), 0);
                assert_eq!(decoder.next(Duration::from_secs(1)), Some(5));
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_impl::{MacSessionHandle, MacVideoSink, check_plugins, prepare_bundle_env, run_with_appkit};

#[cfg(not(target_os = "macos"))]
pub fn run_with_appkit<T, F>(worker: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    worker()
}
