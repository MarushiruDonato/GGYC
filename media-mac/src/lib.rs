//! Mac 媒体与展示后端：VideoToolbox 硬件解码（vtdec_hw）+ Metal 零拷贝显示与原生中文 HUD。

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

    /// 解码队列（appsrc）积压超过这么多帧就丢帧并请求关键帧，防止内存无限增长和延迟累积
    const MAX_DECODE_QUEUE: u64 = 30;
    /// 等待解码完成记录的帧数上限
    const MAX_PENDING_PUSH: usize = 240;
    /// 声音的抖动缓冲：数据包到达时间的抖动在这个范围内不会断音，代价是声音晚这么久
    const AUDIO_JITTER_MS: u64 = 40;

    /// Opus 解码 + CoreAudio 播放。
    ///
    /// 帧按到达时间打时间戳（`do-timestamp`），播放端在"到达时间 + 抖动缓冲"的时刻播放；
    /// 网络抖动后积压的声音由音频输出自己的漂移校正丢掉，延迟不会越积越大。
    struct AudioPlayback {
        pipeline: gst::Pipeline,
        appsrc: gst_app::AppSrc,
        output: gst::Element,
    }

    impl AudioPlayback {
        fn new() -> Result<Self> {
            // 10ms Opus 包。覆盖最长 150ms 播放缓冲、300ms 正偏移和额外抖动。
            let desc = format!(
                "appsrc name=asrc is-live=true do-timestamp=true format=time min-latency={jitter_ns} \
                 max-buffers=64 leaky-type=downstream \
                 caps=\"audio/x-opus,channel-mapping-family=(int)0,channels=(int)2,rate=(int)48000\" ! \
                 opusdec plc=true ! audioconvert ! audioresample ! \
                 osxaudiosink name=output buffer-time={jitter_us} latency-time=10000",
                jitter_ns = AUDIO_JITTER_MS * 1_000_000,
                jitter_us = AUDIO_JITTER_MS * 1_000,
            );
            let pipeline = gst::parse::launch(&desc)
                .with_context(|| format!("创建音频播放管线失败: {desc}"))?
                .downcast::<gst::Pipeline>()
                .map_err(|_| anyhow::anyhow!("音频管线不是 GstPipeline"))?;
            let appsrc = pipeline
                .by_name("asrc")
                .context("找不到音频 appsrc")?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| anyhow::anyhow!("asrc 不是 AppSrc"))?;
            let output = pipeline.by_name("output").context("找不到音频输出")?;
            if let Err(e) = pipeline.set_state(gst::State::Playing) {
                let _ = pipeline.set_state(gst::State::Null);
                bail!("启动音频播放失败: {e:?}");
            }
            Ok(Self { pipeline, appsrc, output })
        }

        fn sync_timing(&self, timing: &Timing) {
            self.output.set_property("ts-offset", timing.audio_delay_ns());
        }

        fn push(&self, payload: &[u8]) -> Result<()> {
            if let Some(bus) = self.pipeline.bus()
                && let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error])
                && let gst::MessageView::Error(e) = msg.view()
            {
                bail!("音频播放出错: {}", e.error());
            }
            self.appsrc
                .push_buffer(gst::Buffer::from_slice(payload.to_vec()))
                .map_err(|e| anyhow::anyhow!("音频 push_buffer 失败: {e:?}"))?;
            Ok(())
        }
    }

    impl Drop for AudioPlayback {
        fn drop(&mut self) {
            let _ = self.pipeline.set_state(gst::State::Null);
        }
    }

    use anyhow::{Context, Result, bail};
    use gstreamer::{self as gst, glib::object::ObjectType, prelude::*};
    use gstreamer_app as gst_app;
    use stream_client::{DecodeSample, HudSnapshot, PresentSample, UiAction, VideoSink};
    use stream_proto::{
        Codec, CompletedFrame, CursorShape, InputEvent, MouseButton, Quality, VideoProfile,
        input::mac_keycode_to_hid,
    };

    const PWP_CODEC_H264: c_int = 1;
    const PWP_CODEC_HEVC: c_int = 3;
    const PWP_EVENT_QUIT: c_int = 2;
    const GGYC_ACTION_SET_PROFILE: i32 = 1;
    const GGYC_ACTION_SET_MONITOR: i32 = 2;
    const GGYC_ACTION_QUIT: i32 = 3;
    const GGYC_ACTION_SET_CONTROL: i32 = 4;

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

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct GgycMonitorEntry {
        index: i32,
        width: i32,
        height: i32,
        is_primary: i32,
        name: [u8; 64],
    }

    unsafe extern "C" {
        fn pwp_app_init();
        fn pwp_app_pump(timeout_sec: c_double);
        fn pwp_last_error() -> *const c_char;
        fn pwp_create(display_sync: c_int, drawables: c_int, title: *const c_char) -> *mut c_void;
        fn pwp_attach_sink(handle: *mut c_void, appsink: *mut c_void, codec: c_int) -> c_int;
        fn pwp_set_active(handle: *mut c_void, codec: c_int);
        fn pwp_hevc_supported() -> c_int;
        fn pwp_hevc_decode(
            handle: *mut c_void,
            data: *const u8,
            len: usize,
            pts: u64,
            is_keyframe: c_int,
        ) -> c_int;
        fn pwp_stop_sources(handle: *mut c_void);
        fn pwp_destroy(handle: *mut c_void);
        fn pwp_poll_event(handle: *mut c_void) -> c_int;
        fn pwp_drain_stats(handle: *mut c_void, out: *mut PwpStat, max: c_int) -> c_int;
        fn pwp_drain_decoded(handle: *mut c_void, pts: *mut u64, done: *mut u64, max: c_int) -> c_int;
        fn pwp_now() -> u64;
        fn pwp_stat_size() -> c_int;
        fn pwp_set_menu_state(
            handle: *mut c_void,
            height: c_int,
            fps: c_int,
            quality: c_int,
            active_monitor: c_int,
            monitors: *const GgycMonitorEntry,
            monitor_count: c_int,
        );
        fn pwp_poll_menu_action(handle: *mut c_void, out: *mut GgycMenuAction) -> c_int;
        fn pwp_set_input_callback(
            handle: *mut c_void,
            cb: Option<unsafe extern "C" fn(*mut c_void, i32, i32, i32)>,
            ctx: *mut c_void,
        );
        fn pwp_set_control_enabled(handle: *mut c_void, enabled: c_int);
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
        #[allow(clippy::too_many_arguments)]
        fn pwp_draw_hud(
            handle: *mut c_void,
            capture_ms: f64,
            encode_ms: f64,
            rtt_ms: f64,
            decode_ms: f64,
            cap_to_dec_ms: f64,
            dec_to_present_ms: f64,
            show_present_row: c_int,
            rx_mbps: f64,
            net_loss_pct: f64,
            final_loss_pct: f64,
            rtt_ages_s: *const f32,
            rtt_vals_ms: *const f32,
            rtt_len: c_int,
            profile_label_utf8: *const c_char,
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

    /// H.264 的解码管线（GStreamer 的 vtdec_hw），输出端挂在展示器上。
    ///
    /// HEVC 不走这里：vtdec 给 HEVC 固定排一个 16 帧的重排队列（1080p60 下约 270 ms），
    /// 没有开关可关，所以 HEVC 由展示器直接调用 VideoToolbox 解码（`pwp_hevc_decode`）。
    struct H264Chain {
        pipeline: gst::Pipeline,
        appsrc: gst_app::AppSrc,
    }

    impl H264Chain {
        fn start(presenter: *mut c_void) -> Result<Self> {
            let pipe_str = "appsrc name=src is-live=true format=time \
                 caps=\"video/x-h264,stream-format=byte-stream,alignment=au\" ! \
                 h264parse ! vtdec_hw name=decoder ! video/x-raw,format=NV12 ! \
                 appsink name=out sync=false async=false max-buffers=1 drop=true emit-signals=false";
            let element = gst::parse::launch(pipe_str)
                .with_context(|| format!("创建 Mac VideoToolbox 解码管线失败: {pipe_str}"))?;
            let pipeline = element
                .downcast::<gst::Pipeline>()
                .map_err(|_| anyhow::anyhow!("管线不是 GstPipeline"))?;
            let appsrc = pipeline
                .by_name("src")
                .context("找不到 appsrc")?
                .downcast::<gst_app::AppSrc>()
                .map_err(|_| anyhow::anyhow!("src 不是 AppSrc"))?;
            let out = pipeline.by_name("out").context("找不到解码输出 appsink")?;

            // 先启动再挂到展示器：展示器的拉取线程要求 appsink 已经在运行
            if let Err(err) = pipeline.set_state(gst::State::Playing) {
                let _ = pipeline.set_state(gst::State::Null);
                bail!("启动 H.264 解码管线失败: {err:?}");
            }
            if unsafe { pwp_attach_sink(presenter, out.as_ptr() as *mut c_void, PWP_CODEC_H264) } != 0 {
                let _ = pipeline.set_state(gst::State::Null);
                bail!("挂载 H.264 解码输出到 Metal 窗口失败");
            }
            Ok(Self { pipeline, appsrc })
        }
    }

    pub struct MacVideoSink {
        h264: H264Chain,
        /// 本机有 HEVC 硬件解码
        hevc_supported: bool,
        /// 当前在解的编码格式，跟着收到的帧切换
        active: Codec,
        timing: Timing,
        scheduled: VecDeque<(Instant, CompletedFrame)>,
        scheduled_bytes: usize,
        schedule_gate: ScheduleGate,
        presenter: *mut c_void,
        /// pts → (frame_id, capture_ts_us, 推入解码器的时刻 [pwp_now 纳秒])
        pending_push: BTreeMap<u64, (u32, u64, u64)>,
        decode_samples: VecDeque<DecodeSample>,
        present_samples: VecDeque<PresentSample>,
        /// 解码队列积压丢过帧：在关键帧到来前丢弃后续 P 帧
        dropping_until_keyframe: bool,
        keyframe_needed: bool,
        finished: bool,
        /// 交给展示器回调用的发送端（`Box::into_raw`），Drop 时注销回调后释放
        input_tx: *mut stream_client::LocalInputSender,
        input_rx: Option<stream_client::LocalInputReceiver>,
        /// 收到第一个音频帧时才创建；创建或播放失败后不再重试（只是没有声音）
        audio: Option<AudioPlayback>,
        audio_failed: bool,
    }

    // `presenter` 内部方法均为线程安全（通过 mutex/dispatch_async 同步）
    unsafe impl Send for MacVideoSink {}

    impl MacVideoSink {
        /// `control`：启动后是否立刻把键鼠转发给主机（之后可用 ⌃⌥⇧Z 或菜单切换）。
        pub fn new(title: &str, display_sync: bool, control: bool) -> Result<Self> {
            let native_stat = unsafe { pwp_stat_size() } as usize;
            if native_stat != std::mem::size_of::<PwpStat>() {
                bail!(
                    "Metal 展示器 FFI 结构不匹配: PwpStat C={} Rust={}",
                    native_stat,
                    std::mem::size_of::<PwpStat>()
                );
            }
            gst::init().context("GStreamer 初始化失败")?;

            let c_title = CString::new(title).unwrap_or_else(|_| CString::new("GGYC").unwrap());
            let presenter = unsafe {
                pwp_create(if display_sync { 1 } else { 0 }, 2, c_title.as_ptr())
            };
            if presenter.is_null() {
                bail!("创建 Metal 渲染窗口失败: {}", last_pwp_error());
            }

            let h264 = match H264Chain::start(presenter) {
                Ok(chain) => chain,
                Err(err) => {
                    unsafe { pwp_destroy(presenter) };
                    return Err(err);
                }
            };
            unsafe { pwp_set_active(presenter, PWP_CODEC_H264) };
            let hevc_supported = unsafe { pwp_hevc_supported() } != 0;

            let (tx, rx) = stream_client::input_channel();
            let input_tx = Box::into_raw(Box::new(tx));
            unsafe {
                pwp_set_input_callback(presenter, Some(input_trampoline), input_tx as *mut c_void);
                pwp_set_control_enabled(presenter, c_int::from(control));
            }

            Ok(Self {
                audio: None,
                audio_failed: false,
                input_tx,
                input_rx: Some(rx),
                h264,
                hevc_supported,
                active: Codec::H264,
                timing: Timing::default(),
                scheduled: VecDeque::new(),
                scheduled_bytes: 0,
                schedule_gate: ScheduleGate::default(),
                presenter,
                pending_push: BTreeMap::new(),
                decode_samples: VecDeque::new(),
                present_samples: VecDeque::new(),
                dropping_until_keyframe: false,
                keyframe_needed: false,
                finished: false,
            })
        }

        /// 解码器出错时（例如 VideoToolbox 会话失效）返回错误，而不是静默冻结。
        fn check_bus(&self) -> Result<()> {
            let Some(bus) = self.h264.pipeline.bus() else {
                return Ok(());
            };
            while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error]) {
                if let gst::MessageView::Error(e) = msg.view() {
                    let src = e.src().map(|s| s.name().to_string()).unwrap_or_default();
                    bail!("Mac 解码管线错误 [{src}]: {} ({:?})", e.error(), e.debug());
                }
            }
            Ok(())
        }

        /// 解码完成记录来自拉取线程（解码输出时刻），上屏记录只用于"解码 → 上屏"统计。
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
        fn supported_codecs(&self) -> Vec<Codec> {
            let mut codecs = vec![Codec::H264];
            if self.hevc_supported {
                codecs.push(Codec::Hevc);
            }
            codecs
        }

        fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()> {
            self.check_bus()?;

            // 主机换了编码格式：从关键帧开始切到对应的解码管线
            if self.active != frame.codec {
                let pwp_codec = match frame.codec {
                    Codec::H264 => PWP_CODEC_H264,
                    Codec::Hevc if self.hevc_supported => PWP_CODEC_HEVC,
                    other => bail!("收到本机不支持解码的 {other} 视频"),
                };
                if !frame.is_keyframe {
                    self.keyframe_needed = true;
                    return Ok(());
                }
                self.poll_presenter_stats();
                self.pending_push.clear();
                self.active = frame.codec;
                self.dropping_until_keyframe = false;
                unsafe { pwp_set_active(self.presenter, pwp_codec) };
            }

            if self.active == Codec::Hevc {
                let pts_ns = u64::from(frame.frame_id) * 1_000_000;
                while self.pending_push.len() >= MAX_PENDING_PUSH {
                    self.pending_push.pop_first();
                }
                self.pending_push
                    .insert(pts_ns, (frame.frame_id, frame.capture_ts_us, unsafe { pwp_now() }));
                let rc = unsafe {
                    pwp_hevc_decode(
                        self.presenter,
                        frame.payload.as_ptr(),
                        frame.payload.len(),
                        pts_ns,
                        c_int::from(frame.is_keyframe),
                    )
                };
                match rc {
                    0 => {}
                    // 解码器要从关键帧重新开始（会话失效或上一帧解码出错）
                    1 => {
                        self.pending_push.remove(&pts_ns);
                        self.keyframe_needed = true;
                    }
                    2 => { self.pending_push.remove(&pts_ns); } // 仅参数集，无输出
                    _ => {
                        self.pending_push.remove(&pts_ns);
                        bail!("VideoToolbox HEVC 解码失败: {}", last_pwp_error());
                    }
                }
                return Ok(());
            }
            let appsrc = &self.h264.appsrc;

            if self.dropping_until_keyframe {
                if !frame.is_keyframe {
                    return Ok(());
                }
                self.dropping_until_keyframe = false;
            }
            // 解码队列积压：丢掉这一帧，之后的 P 帧也不能再解，等关键帧
            let queued: u64 = appsrc.property("current-level-buffers");
            if queued > MAX_DECODE_QUEUE && !frame.is_keyframe {
                eprintln!("mac: 解码队列积压 {queued} 帧，丢帧并请求关键帧");
                self.dropping_until_keyframe = true;
                self.keyframe_needed = true;
                return Ok(());
            }

            let pts_ns = u64::from(frame.frame_id) * 1_000_000;
            // 只淘汰最旧的记录（pts 随帧号递增），不整体清空
            while self.pending_push.len() >= MAX_PENDING_PUSH {
                self.pending_push.pop_first();
            }
            self.pending_push
                .insert(pts_ns, (frame.frame_id, frame.capture_ts_us, unsafe { pwp_now() }));

            let mut buf = gst::Buffer::from_mut_slice(frame.payload.to_vec());
            {
                let buf_ref = buf.get_mut().unwrap();
                buf_ref.set_pts(gst::ClockTime::from_nseconds(pts_ns));
                buf_ref.set_flags(gst::BufferFlags::MARKER);
            }
            if let Err(err) = self.h264.appsrc.push_buffer(buf) {
                self.pending_push.remove(&pts_ns);
                bail!("appsrc push_buffer 失败: {err:?}");
            }
            Ok(())
        }

        fn set_playout_delay(&mut self, delay: Option<Duration>) {
            self.timing.playout = delay.unwrap_or_default();
            if let Some(playback) = &self.audio {
                playback.sync_timing(&self.timing);
            }
        }

        fn set_audio_offset(&mut self, ms: i32) {
            self.timing.offset_ms = stream_client::clamp_audio_offset(ms);
            if let Some(playback) = &self.audio {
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
            self.decode_samples.drain(..).collect()
        }

        fn drain_present_samples(&mut self) -> Vec<PresentSample> {
            self.poll_presenter_stats();
            self.present_samples.drain(..).collect()
        }

        fn update_hud(&mut self, hud: &HudSnapshot) {
            let mut entries = Vec::with_capacity(hud.monitors.len().min(16));
            for m in hud.monitors.iter().take(16) {
                let mut name_buf = [0u8; 64];
                let bytes = m.name.as_bytes();
                let copy_len = m.name.floor_char_boundary(bytes.len().min(63));
                name_buf[..copy_len].copy_from_slice(&bytes[..copy_len]);
                entries.push(GgycMonitorEntry {
                    index: m.index as i32,
                    width: m.width as i32,
                    height: m.height as i32,
                    is_primary: i32::from(m.is_primary),
                    name: name_buf,
                });
            }
            unsafe {
                pwp_set_menu_state(
                    self.presenter,
                    i32::from(hud.active_profile.height),
                    i32::from(hud.active_profile.fps),
                    hud.active_profile.quality as i32,
                    hud.active_monitor,
                    if entries.is_empty() {
                        std::ptr::null()
                    } else {
                        entries.as_ptr()
                    },
                    entries.len() as c_int,
                );
            }

            let ages: Vec<f32> = hud.rtt_history.iter().map(|(a, _)| *a).collect();
            let vals: Vec<f32> = hud
                .rtt_history
                .iter()
                .map(|(_, v)| v.unwrap_or(-1.0))
                .collect();
            let c_label = CString::new(hud.profile_label.as_str()).unwrap_or_default();
            unsafe {
                pwp_draw_hud(
                    self.presenter,
                    hud.capture_ms.unwrap_or(-1.0),
                    hud.encode_ms.unwrap_or(-1.0),
                    hud.rtt_ms.unwrap_or(-1.0),
                    hud.decode_ms.unwrap_or(-1.0),
                    hud.capture_to_decode_ms.unwrap_or(-1.0),
                    hud.decode_to_present_ms.unwrap_or(-1.0),
                    i32::from(hud.show_present_row),
                    hud.rx_mbps,
                    hud.net_loss_pct.unwrap_or(-1.0),
                    hud.final_loss_pct.unwrap_or(-1.0),
                    if ages.is_empty() {
                        std::ptr::null()
                    } else {
                        ages.as_ptr()
                    },
                    if vals.is_empty() {
                        std::ptr::null()
                    } else {
                        vals.as_ptr()
                    },
                    ages.len() as c_int,
                    c_label.as_ptr(),
                );
            }
        }

        fn poll_ui_action(&mut self) -> Option<UiAction> {
            loop {
                let ev = unsafe { pwp_poll_event(self.presenter) };
                if ev == 0 {
                    break;
                }
                if ev == PWP_EVENT_QUIT {
                    return Some(UiAction::Quit);
                }
            }
            let mut act = GgycMenuAction::default();
            if unsafe { pwp_poll_menu_action(self.presenter, &mut act) } != 0 {
                match act.kind {
                    GGYC_ACTION_SET_PROFILE => {
                        let quality = Quality::from_u8(act.arg3 as u8).unwrap_or(Quality::Standard);
                        return Some(UiAction::SetProfile(VideoProfile {
                            height: act.arg1 as u16,
                            fps: act.arg2 as u8,
                            quality,
                            // 会话按协商结果保留编码，只有 SetCodec 能切换。
                            codec: self.active,
                        }));
                    }
                    GGYC_ACTION_SET_MONITOR => return Some(UiAction::SetMonitor(act.arg1)),
                    GGYC_ACTION_QUIT => return Some(UiAction::Quit),
                    GGYC_ACTION_SET_CONTROL => return Some(UiAction::SetControl(act.arg1 != 0)),
                    _ => {}
                }
            }
            None
        }

        fn take_keyframe_request(&mut self) -> bool {
            std::mem::take(&mut self.keyframe_needed)
        }

        fn take_input_events(&mut self) -> Option<stream_client::LocalInputReceiver> {
            self.input_rx.take()
        }

        fn push_audio(&mut self, _seq: u32, payload: &[u8]) {
            if self.audio_failed || self.finished {
                return;
            }
            if self.audio.is_none() {
                match AudioPlayback::new() {
                    Ok(playback) => {
                        playback.sync_timing(&self.timing);
                        self.audio = Some(playback);
                    }
                    Err(err) => {
                        eprintln!("mac: {err:#}，本次会话没有声音");
                        self.audio_failed = true;
                        return;
                    }
                }
            }
            if let Some(playback) = &self.audio
                && let Err(err) = playback.push(payload)
            {
                eprintln!("mac: {err:#}，停止播放声音");
                self.audio = None;
                self.audio_failed = true;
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

        fn finish(&mut self) -> Result<()> {
            if self.finished {
                return Ok(());
            }
            self.finished = true;
            self.scheduled.clear();
            self.scheduled_bytes = 0;
            self.audio = None;
            let _ = self.h264.appsrc.end_of_stream();
            unsafe { pwp_stop_sources(self.presenter) };
            self.poll_presenter_stats();
            self.pending_push.clear();
            let _ = self.h264.pipeline.set_state(gst::State::Null);
            Ok(())
        }
    }

    impl Drop for MacVideoSink {
        fn drop(&mut self) {
            let _ = self.finish();
            if !self.presenter.is_null() {
                // 先注销回调（返回后保证没有回调在执行），再释放发送端
                unsafe { pwp_set_input_callback(self.presenter, None, std::ptr::null_mut()) };
                unsafe { pwp_destroy(self.presenter) };
                self.presenter = std::ptr::null_mut();
            }
            if !self.input_tx.is_null() {
                drop(unsafe { Box::from_raw(self.input_tx) });
                self.input_tx = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use macos_impl::{MacVideoSink, run_with_appkit};

#[cfg(not(target_os = "macos"))]
pub fn run_with_appkit<T, F>(worker: F) -> anyhow::Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    worker()
}
