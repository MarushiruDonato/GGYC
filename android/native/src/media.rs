//! 网络线程不能等待 MediaCodec 或 AudioTrack。每个消费者有一个有界队列，
//! 视频落后时丢弃整组依赖帧，由共享的关键帧退避器恢复。
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{Events, network::Preset};
use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use parking_lot::{Condvar, Mutex};
use serde::Deserialize;
use serde_json::json;
use stream_client::{
    DecodeSample, HudSnapshot, LocalInputReceiver, LocalInputSender, ProfileChange, UiAction,
    VideoSink,
    input_channel,
};
use stream_proto::{Codec, CompletedFrame, CursorShape, InputEvent, MAX_PENDING_FRAMES};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Action {
    Text { text: String },
    Control { enabled: bool },
    Foreground { enabled: bool },
    Surface { enabled: bool },
    Preparing { epoch: i64 },
    Displayed { epoch: i64 },
    Keyframe,
    Preset {
        preset: Preset,
        /// 用户点的是分辨率。选的和原来记着的相同也要发：实际可能正临时降了档
        #[serde(default)]
        picked: bool,
    },
    Monitor { index: i32 },
}

pub(crate) struct Packet {
    pub data: Bytes,
    /// 编码（0 AVC/1 HEVC/2 Opus）、序号、采集时间、关键帧、画面代次、档位高度。
    pub meta: [i64; 6],
    due: Instant,
}

#[derive(Default)]
struct Queue {
    packets: Mutex<VecDeque<Packet>>,
    ready: Condvar,
}

impl Queue {
    fn take(&self, timeout: Duration) -> Option<Packet> {
        let deadline = Instant::now() + timeout;
        let mut packets = self.packets.lock();
        loop {
            let now = Instant::now();
            if packets.front().is_some_and(|p| p.due <= now) {
                return packets.pop_front();
            }
            if now >= deadline {
                return None;
            }
            let due = packets.front().map_or(deadline, |p| p.due.min(deadline));
            self.ready.wait_until(&mut packets, due);
        }
    }
}

struct Input {
    tx: LocalInputSender,
    unicode_input: bool,
    control: bool,
    foreground: bool,
    surface: bool,
    rendered: bool,
    released: bool,
    epoch: i64,
    waiting_key: bool,
}

impl Input {
    fn commit_text(&mut self, text: &str) -> bool {
        if !self.unicode_input || !self.enabled() || text.len() > 4096 {
            return false;
        }
        let mut events = Vec::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            let hid = match c {
                '\r' => {
                    chars.next_if_eq(&'\n');
                    40
                }
                '\n' => 40,
                '\t' => 43,
                '\u{8}' => 42,
                c if c.is_control() => return false,
                _ => {
                    events.push(InputEvent::Text(c));
                    continue;
                }
            };
            events.push(InputEvent::Key { hid, down: true });
            events.push(InputEvent::Key { hid, down: false });
        }
        if !self.tx.try_send_batch(&events) {
            return false;
        }
        self.released = false;
        true
    }

    fn release(&mut self) {
        if !self.released {
            self.tx.send(InputEvent::ReleaseAll);
            self.released = true;
        }
    }
    fn enabled(&self) -> bool {
        self.control && self.foreground && self.surface && self.rendered
    }
    fn invalidate(&mut self) {
        if self.rendered {
            self.release()
        }
        self.rendered = false;
        self.waiting_key = true;
        self.epoch += 1;
    }
}

pub(crate) struct Media {
    input: Mutex<Input>,
    receiver: Mutex<Option<LocalInputReceiver>>,
    actions: Mutex<VecDeque<UiAction>>,
    preset: Mutex<Preset>,
    events: Arc<Events>,
    samples: Mutex<Vec<DecodeSample>>,
    keyframe: AtomicBool,
    video: Queue,
    audio: Queue,
}

impl Media {
    pub fn new(control: bool, preset: Preset, events: Arc<Events>) -> Self {
        let (tx, rx) = input_channel();
        Self {
            input: Mutex::new(Input {
                tx,
                unicode_input: false,
                control,
                foreground: false,
                surface: false,
                rendered: false,
                released: false,
                epoch: 0,
                waiting_key: true,
            }),
            receiver: Mutex::new(Some(rx)),
            actions: Mutex::new(VecDeque::from([UiAction::SetControl(control)])),
            preset: Mutex::new(preset),
            events,
            samples: Mutex::default(),
            keyframe: AtomicBool::new(false),
            video: Queue::default(),
            audio: Queue::default(),
        }
    }

    pub fn started(&self) -> bool {
        self.receiver.lock().is_none()
    }

    pub fn send(&self, event: InputEvent) -> bool {
        let mut input = self.input.lock();
        if event == InputEvent::ReleaseAll {
            input.release();
            return true;
        }
        if input.enabled() {
            input.released = false;
            input.tx.send(event);
            return true;
        }
        false
    }

    pub fn take(&self, audio: bool, timeout: Duration) -> Option<Packet> {
        if audio {
            self.audio.take(timeout)
        } else {
            self.video.take(timeout)
        }
    }

    pub fn decoded(&self, frame_id: u32, capture_ts_us: u64, elapsed_us: u64) {
        let mut samples = self.samples.lock();
        if samples.len() < 512 {
            samples.push(DecodeSample {
                frame_id,
                capture_ts_us,
                decode_ms: elapsed_us as f64 / 1000.,
                decoded_at: Instant::now(),
            });
        }
    }

    fn reset(&self, surface: Option<bool>, recovering: Option<bool>) {
        let mut input = self.input.lock();
        if let Some(on) = surface {
            input.surface = on
        }
        let was_rendered = input.rendered;
        input.invalidate();
        self.video.packets.lock().clear();
        // 首次开流已从关键帧开始。恢复 Surface 才需要额外向宿主请求。
        self.keyframe
            .store(input.surface && self.started(), Ordering::Release);
        if surface.is_none() && (was_rendered || recovering.is_some()) {
            self.events.send(json!({"kind":"recovering","epoch":input.epoch,"active":recovering.unwrap_or(false)}));
        }
    }

    pub fn stop(&self) {
        self.reset(Some(false), None);
        self.audio.packets.lock().clear();
        let mut actions = self.actions.lock();
        actions.clear();
        actions.push_back(UiAction::Quit);
    }

    pub fn action(&self, action: Action) -> Result<bool> {
        match action {
            Action::Text { text } => return Ok(self.input.lock().commit_text(&text)),
            Action::Control { enabled } => {
                let mut input = self.input.lock();
                if !enabled {
                    input.release()
                }
                input.control = enabled;
                self.actions.lock().push_back(UiAction::SetControl(enabled));
            }
            Action::Foreground { enabled } => {
                let mut input = self.input.lock();
                if !enabled {
                    input.release()
                }
                input.foreground = enabled;
            }
            Action::Surface { enabled } => self.reset(Some(enabled), None),
            Action::Keyframe => self.reset(None, None),
            Action::Preparing { epoch } | Action::Displayed { epoch } => {
                let mut input = self.input.lock();
                if input.epoch != epoch || !input.surface || input.waiting_key {
                    return Ok(false);
                }
                let ready = matches!(action, Action::Displayed { .. });
                if !ready && input.rendered {
                    input.release();
                }
                input.rendered = ready;
            }
            Action::Monitor { index } => {
                ensure!(index >= -1, "无效的显示器");
                self.actions.lock().push_back(UiAction::SetMonitor(index));
                self.reset(None, None);
            }
            Action::Preset { preset: p, picked } => {
                p.profile()?;
                let mut previous = self.preset.lock();
                let mut actions = self.actions.lock();
                // 只发用户改了的项。跟随时不发高度，否则会先跳回原来的固定分辨率。
                let picked_height = !p.follow && (picked || previous.follow || previous.height != p.height);
                let change = ProfileChange {
                    height: picked_height.then_some(p.height),
                    fps: (previous.fps != p.fps).then_some(p.fps),
                    quality: (previous.quality != p.quality).then_some(p.quality),
                };
                if change != ProfileChange::default() {
                    actions.push_back(UiAction::ChangeProfile(change));
                }
                if previous.follow != p.follow || (picked && p.follow) {
                    actions.push_back(UiAction::SetFollowHostResolution(p.follow));
                }
                if previous.auto_resolution != p.auto_resolution {
                    actions.push_back(UiAction::SetAutoResolution(p.auto_resolution));
                }
                if p.codec != previous.codec
                    && let Some(codec) = p.codec
                {
                    actions.push_back(UiAction::SetCodec(codec))
                }
                if previous.latency != p.latency {
                    actions.push_back(UiAction::SetLatencyMode(p.latency));
                }
                if previous.offset != p.offset {
                    actions.push_back(UiAction::SetAudioOffset(p.offset));
                }
                if previous.audio != p.audio {
                    actions.push_back(UiAction::SetAudio(p.audio));
                    self.audio.packets.lock().clear();
                }
                *previous = p;
            }
        }
        Ok(true)
    }
}

pub(crate) struct AndroidSink {
    media: Arc<Media>,
    events: Arc<Events>,
    codecs: Vec<Codec>,
    height: u16,
    offset: i32,
    delay: Duration,
    next_audio: Option<u32>,
    recovering: bool,
    backlog: Option<Backlog>,
}

/// 画面积压时的观察。
struct Backlog {
    /// 从什么时候起一直积压着
    began: Instant,
    /// 上一次明显变少（少掉四分之一）是什么时候，之后最多积了多少帧
    since: Instant,
    peak: usize,
}

/// 积压这么久都没有少掉四分之一就清空重来。补发补齐时会一次来一大批，
/// 只要解码器在追就等它追完，不能一超过帧数就清空，那样刚补回来的又全丢了。
const MAX_BEHIND: Duration = Duration::from_millis(400);
/// 时多时少、却一直追不完，最多忍这么久，否则延迟就一直这么高。
const MAX_CATCH_UP: Duration = Duration::from_secs(5);
/// 积压多少帧算跟不上（不含有意缓冲的）。
const BEHIND_FRAMES: usize = 8;
/// 无论如何最多留多少帧（不含有意缓冲的），要装得下重组器一次补齐的全部帧。
const MAX_QUEUED: usize = MAX_PENDING_FRAMES + BEHIND_FRAMES;

impl AndroidSink {
    pub fn new(media: Arc<Media>, events: Arc<Events>, codecs: Vec<Codec>, preset: Preset) -> Self {
        Self {
            media,
            events,
            codecs,
            height: preset.height,
            offset: 0,
            delay: Duration::ZERO,
            next_audio: None,
            recovering: false,
            backlog: None,
        }
    }

    fn push_audio_at(&mut self, seq: u32, payload: &[u8], now: Instant) {
        let preset = self.media.preset.lock();
        if !preset.audio {
            return;
        }
        let mut queue = self.media.audio.packets.lock();
        drop(preset);
        // 一包 10 ms，除有意播放延迟外最多积压 60 ms。降低延迟后也一次裁掉多余旧包。
        let hold = self.delay + Duration::from_millis(self.offset.max(0) as u64);
        let capacity = 6 + (hold.as_millis() / 10).min(58) as usize;
        let gap = self
            .next_audio
            .map_or(0, |next| seq.wrapping_sub(next) as i32);
        if gap < 0 && (queue.is_empty() || gap.unsigned_abs() > capacity as u32) {
            return;
        }
        // 队列只跨几十个序号，用回绕差排序。重复包不占用容量，也不挤掉有效的队首。
        let at = queue.partition_point(|p| seq.wrapping_sub(p.meta[1] as u32) as i32 > 0);
        if queue.get(at).is_some_and(|p| p.meta[1] == i64::from(seq)) {
            return;
        }
        if gap >= 0 {
            self.next_audio = Some(seq.wrapping_add(1));
        }
        // 只有跳号时才为迟到的相邻包留出 3 ms，正常低延迟路径不额外等待。
        let wait = if gap > 0 {
            hold.max(Duration::from_millis(3))
        } else {
            hold
        };
        let due = now + wait;
        let due = queue.get(at).map_or(due, |next| due.min(next.due));
        queue.insert(
            at,
            Packet {
                data: Bytes::copy_from_slice(payload),
                due,
                meta: [2, seq.into(), 0, 0, 0, 0],
            },
        );
        while queue.len() > capacity {
            queue.pop_front();
        }
        self.media.audio.ready.notify_one();
    }
}

impl VideoSink for AndroidSink {
    fn set_unicode_input_supported(&mut self, supported: bool) {
        self.media.input.lock().unicode_input = supported;
        self.events.send(json!({"kind":"input_capabilities","unicode":supported}));
    }

    fn supported_codecs(&self) -> Vec<Codec> {
        self.codecs.clone()
    }
    fn take_input_events(&mut self) -> Option<LocalInputReceiver> {
        self.media.receiver.lock().take()
    }
    fn poll_ui_action(&mut self) -> Option<UiAction> {
        self.media.actions.lock().pop_front()
    }
    fn set_video_height(&mut self, height: u16) {
        self.height = height;
    }
    fn take_keyframe_request(&mut self) -> bool {
        self.media.keyframe.swap(false, Ordering::AcqRel)
    }
    fn drain_decode_samples(&mut self) -> Vec<DecodeSample> {
        std::mem::take(&mut *self.media.samples.lock())
    }
    fn set_playout_delay(&mut self, delay: Option<Duration>) {
        self.delay = delay.unwrap_or_default()
    }
    fn set_audio_offset(&mut self, ms: i32) {
        self.offset = stream_client::clamp_audio_offset(ms)
    }

    fn check_video_health(&mut self, recovering: bool) -> Result<()> {
        if self.recovering != recovering {
            self.recovering = recovering;
            self.media.reset(None, Some(recovering));
        }
        Ok(())
    }

    fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()> {
        self.push_encoded_at(frame, None)
    }
    fn push_encoded_at(&mut self, frame: &CompletedFrame, due: Option<Instant>) -> Result<()> {
        let mut input = self.media.input.lock();
        if !input.surface || self.recovering {
            return Ok(());
        }
        let mut queue = self.media.video.packets.lock();
        let now = Instant::now();
        // 144 fps 下最多有 350 ms 是有意缓冲的，不算积压。
        let extra = Duration::from_millis((-self.offset).max(0) as u64);
        let due = due.unwrap_or(now) + extra;
        let wait = due.saturating_duration_since(now);
        let excess = queue.len().saturating_sub((wait.as_secs_f64() * 144.).ceil() as usize);
        let stuck = if excess < BEHIND_FRAMES {
            self.backlog = None;
            false
        } else {
            let backlog = self.backlog.get_or_insert(Backlog { began: now, since: now, peak: 0 });
            // 一变少就重新计时，不等到时间：否则紧接着又来一批时，会接着用上一批的时间
            if excess * 4 <= backlog.peak * 3 {
                (backlog.since, backlog.peak) = (now, 0);
            }
            // 加上马上要放进去的这一帧
            backlog.peak = backlog.peak.max(excess + 1);
            now.saturating_duration_since(backlog.since) >= MAX_BEHIND + wait
                || now.saturating_duration_since(backlog.began) >= MAX_CATCH_UP + wait
        };
        if stuck || excess >= MAX_QUEUED
            || queue.iter().map(|p| p.data.len()).sum::<usize>() > 24 * 1024 * 1024
        {
            self.backlog = None;
            queue.clear();
            input.invalidate();
            self.events
                .send(json!({"kind":"recovering","epoch":input.epoch,"active":false}));
            self.media
                .keyframe
                .store(!frame.is_keyframe, Ordering::Release);
        }
        if input.waiting_key && !frame.is_keyframe {
            return Ok(());
        }
        input.waiting_key = false;
        queue.push_back(Packet {
            data: frame.payload.clone(),
            due,
            meta: [
                frame.codec as i64,
                frame.frame_id.into(),
                frame.capture_ts_us as i64,
                frame.is_keyframe.into(),
                input.epoch,
                self.height.into(),
            ],
        });
        self.media.video.ready.notify_one();
        Ok(())
    }

    fn push_audio(&mut self, seq: u32, payload: &[u8]) {
        self.push_audio_at(seq, payload, Instant::now());
    }

    fn set_remote_cursor(&mut self, shape: &CursorShape, width: u32) {
        if shape.is_valid() {
            self.events.send(json!({"kind":"cursor","w":shape.width,"h":shape.height,"x":shape.hot_x,"y":shape.hot_y,
                "scale":shape.scale_percent,"source":width,"rgba":STANDARD.encode(&shape.rgba)}));
        }
    }
    fn set_remote_cursor_visible(&mut self, visible: bool) {
        self.events
            .send(json!({"kind":"visible","visible":visible}));
    }
    fn update_hud(&mut self, h: &HudSnapshot) {
        self.events.send(json!({"kind":"hud","label":h.profile_label,"profile":h.active_profile,"follow":h.follow_host_resolution,
            "monitors":h.monitors,"monitor":h.active_monitor,"route":h.route_kind.label(),"codecs":h.available_codecs,
            "fps":h.fps,"rx":h.rx_mbps,"kbps":h.encoder_kbps,"limited":h.bandwidth_limited,"time":h.elapsed_secs,
            "rtt":h.rtt_ms,"history":h.rtt_history,"loss":h.net_loss_pct,"finalLoss":h.final_loss_pct,
            "capture":h.capture_ms,"encode":h.encode_ms,"decode":h.decode_ms,"endToEnd":h.capture_to_decode_ms,
            "playout":h.playout_ms,"offset":h.audio_offset_ms,"audio":h.audio_enabled,"latency":h.latency_mode}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stream_proto::{LatencyMode, Quality};

    fn sink() -> (Arc<Media>, AndroidSink) {
        let preset = Preset {
            height: 1080,
            fps: 60,
            follow: true,
            auto_resolution: true,
            quality: Quality::Standard,
            codec: None,
            audio: true,
            latency: LatencyMode::LowLatency,
            offset: 0,
        };
        let events = Arc::new(Events::default());
        let media = Arc::new(Media::new(true, preset, events.clone()));
        let mut sink = AndroidSink::new(media.clone(), events, vec![Codec::H264], preset);
        assert_eq!(sink.poll_ui_action(), Some(UiAction::SetControl(true)));
        (media, sink)
    }

    fn frame(key: bool) -> CompletedFrame {
        CompletedFrame {
            frame_id: 10,
            capture_ts_us: 1,
            codec: Codec::H264,
            is_keyframe: key,
            payload: Bytes::from_static(b"frame"),
        }
    }

    const KEY: InputEvent = InputEvent::Key { hid: 4, down: true };

    #[test]
    fn text_needs_an_advertised_capability_and_a_live_control_surface() -> Result<()> {
        let (media, mut sink) = sink();
        let _receiver = sink.take_input_events().unwrap();
        let text = || Action::Text { text: "手机输入法".into() };
        media.action(Action::Surface { enabled: true })?;
        media.action(Action::Foreground { enabled: true })?;
        sink.push_encoded(&frame(true))?;
        let epoch = media.take(false, Duration::ZERO).unwrap().meta[4];
        assert!(media.action(Action::Displayed { epoch })?);
        assert!(!media.action(text())?);
        sink.set_unicode_input_supported(false);
        assert!(!media.action(text())?);
        assert!(media.send(KEY));
        sink.set_unicode_input_supported(true);
        assert!(media.action(text())?);
        assert!(!media.action(Action::Text { text: "字".repeat(2000) })?);
        media.action(Action::Surface { enabled: false })?;
        assert!(!media.action(text())?);
        Ok(())
    }

    #[test]
    fn only_a_newly_rendered_keyframe_can_restore_input() -> Result<()> {
        let (media, mut sink) = sink();
        let _receiver = sink.take_input_events().unwrap();
        media.action(Action::Surface { enabled: true })?;
        media.action(Action::Foreground { enabled: true })?;
        sink.push_encoded(&frame(false))?;
        assert!(media.take(false, Duration::ZERO).is_none());
        sink.push_encoded(&frame(true))?;
        let epoch = media.take(false, Duration::ZERO).unwrap().meta[4];
        assert!(!media.send(KEY));
        assert!(media.action(Action::Displayed { epoch })?);
        assert!(media.send(KEY));
        assert!(media.action(Action::Preparing { epoch })?);
        assert!(!media.send(KEY));
        assert!(media.action(Action::Displayed { epoch })?);
        sink.check_video_health(true)?;
        sink.push_encoded(&frame(true))?;
        assert!(media.take(false, Duration::ZERO).is_none());
        assert!(!media.send(KEY));
        sink.check_video_health(false)?;
        assert!(sink.take_keyframe_request());
        assert!(!sink.take_keyframe_request());
        sink.push_encoded(&frame(true))?;
        let fresh = media.take(false, Duration::ZERO).unwrap().meta[4];
        assert_ne!(epoch, fresh);
        assert!(!media.action(Action::Displayed { epoch })?);
        assert!(!media.send(KEY));
        assert!(media.action(Action::Displayed { epoch: fresh })?);
        assert!(media.send(KEY));
        media.action(Action::Monitor { index: 1 })?;
        assert!(!media.send(KEY));
        assert_eq!(sink.poll_ui_action(), Some(UiAction::SetMonitor(1)));
        Ok(())
    }

    #[test]
    fn video_backpressure_drops_dependencies_and_requests_a_keyframe() -> Result<()> {
        let (media, mut sink) = sink();
        media.action(Action::Surface { enabled: true })?;
        sink.take_keyframe_request();
        sink.push_encoded(&frame(true))?;
        for _ in 1..MAX_QUEUED {
            sink.push_encoded(&frame(false))?;
        }
        assert!(!sink.take_keyframe_request());
        sink.push_encoded(&frame(false))?;
        assert!(media.take(false, Duration::ZERO).is_none());
        assert!(sink.take_keyframe_request());
        sink.push_encoded(&frame(true))?;
        assert_eq!(media.take(false, Duration::ZERO).unwrap().meta[3], 1);
        Ok(())
    }

    #[test]
    fn mute_does_not_renegotiate_video_and_follow_uses_actual_height() -> Result<()> {
        let (media, mut sink) = sink();
        let mut preset = *media.preset.lock();
        sink.push_audio(0, b"sample");
        preset.audio = false;
        media.action(Action::Preset { preset, picked: false })?;
        assert_eq!(sink.poll_ui_action(), Some(UiAction::SetAudio(false)));
        assert_eq!(sink.poll_ui_action(), None);
        sink.push_audio(1, b"late sample");
        assert!(media.take(true, Duration::ZERO).is_none());
        preset.fps = 90;
        media.action(Action::Preset { preset, picked: false })?;
        assert_eq!(sink.poll_ui_action(), Some(UiAction::ChangeProfile(ProfileChange::fps(90))));
        assert_eq!(sink.poll_ui_action(), None, "跟随时不能改掉实际的高度");
        preset.auto_resolution = false;
        media.action(Action::Preset { preset, picked: false })?;
        assert_eq!(sink.poll_ui_action(), Some(UiAction::SetAutoResolution(false)));
        assert_eq!(sink.poll_ui_action(), None);
        // 关掉跟随就是选了固定的高度，和原来记着的相同也要发
        preset.follow = false;
        media.action(Action::Preset { preset, picked: false })?;
        assert_eq!(sink.poll_ui_action(), Some(UiAction::ChangeProfile(ProfileChange::height(1080))));
        assert_eq!(sink.poll_ui_action(), Some(UiAction::SetFollowHostResolution(false)));
        assert_eq!(sink.poll_ui_action(), None);
        Ok(())
    }

    /// 实际可能正临时降了档，所以点了分辨率就要发，和记着的一样也不能省。
    #[test]
    fn picking_a_resolution_is_sent_even_when_it_matches_the_stored_one() -> Result<()> {
        let (media, mut sink) = sink();
        let action = |follow: bool, picked: &str| -> Action {
            serde_json::from_str(&format!(
                r#"{{"kind":"preset","preset":{{"height":1080,"fps":60,"quality":"standard","follow":{follow},"auto_resolution":true,"latency":"low_latency","audio":true,"offset":0}}{picked}}}"#
            )).unwrap()
        };
        media.action(action(false, ""))?;
        while sink.poll_ui_action().is_some() {}
        media.action(action(false, ""))?;
        assert_eq!(sink.poll_ui_action(), None);
        media.action(action(false, r#","picked":true"#))?;
        assert_eq!(sink.poll_ui_action(), Some(UiAction::ChangeProfile(ProfileChange::height(1080))));
        assert_eq!(sink.poll_ui_action(), None);
        media.action(action(true, ""))?;
        assert_eq!(sink.poll_ui_action(), Some(UiAction::SetFollowHostResolution(true)));
        media.action(action(true, r#","picked":true"#))?;
        assert_eq!(sink.poll_ui_action(), Some(UiAction::SetFollowHostResolution(true)));
        assert_eq!(sink.poll_ui_action(), None);
        Ok(())
    }

    /// 关键帧缺一片，等了 0.9 秒才补上：后面攒的一百多帧一次交付，不能又全丢掉。
    #[test]
    fn everything_kept_behind_a_late_keyframe_reaches_the_decoder() -> Result<()> {
        let (media, mut sink) = sink();
        let _receiver = sink.take_input_events().unwrap();
        media.action(Action::Surface { enabled: true })?;
        assert!(sink.take_keyframe_request());
        sink.offset = -200;
        let start = Instant::now();
        let mut reassembler = stream_proto::FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1;
        let mut packets = |id: u32, key, len: usize| {
            stream_proto::packetize_frame(id, 1000, Codec::H264, key, &vec![7; len], 1000, &mut seq).unwrap().0
        };
        let mut key = packets(1, true, 4_500);
        let late = key.remove(2);
        for shard in key {
            assert!(reassembler.push_shard(shard, start).0.is_empty());
        }
        let mut now = start;
        for id in 2..=130 {
            now += Duration::from_micros(6_944);
            for shard in packets(id, false, 500) {
                assert!(reassembler.push_shard(shard, now).0.is_empty());
            }
        }
        let done = reassembler.push_shard(late, now).0;
        assert_eq!(done.len(), 130);
        for frame in &done {
            sink.push_encoded(frame)?;
        }
        assert!(!sink.take_keyframe_request());
        for id in 1..=130 {
            assert_eq!(media.take(false, Duration::from_millis(400)).unwrap().meta[1], id);
        }
        Ok(())
    }

    /// 两批补齐的帧挨得很近：第一批解掉了四分之一，第二批就从头计时，不能接着用第一批的。
    #[test]
    fn a_second_burst_gets_its_own_time() -> Result<()> {
        for (decoded, kept) in [(8, false), (9, true), (26, true)] {
            let (media, mut sink) = sink();
            let _receiver = sink.take_input_events().unwrap();
            media.action(Action::Surface { enabled: true })?;
            assert!(sink.take_keyframe_request());
            let frame = |id| CompletedFrame { frame_id: id, ..frame(id == 1) };
            for id in 1..=36 {
                sink.push_encoded(&frame(id))?;
            }
            for _ in 0..decoded {
                assert!(media.take(false, Duration::ZERO).is_some());
            }
            std::thread::sleep(MAX_BEHIND - Duration::from_millis(40));
            for id in 37..=58 {
                sink.push_encoded(&frame(id))?;
            }
            std::thread::sleep(Duration::from_millis(60));
            sink.push_encoded(&frame(59))?;
            assert_eq!(!sink.take_keyframe_request(), kept, "解掉 {decoded} 帧");
            assert_eq!(media.video.packets.lock().len(), if kept { 59 - decoded } else { 0 });
        }
        Ok(())
    }

    /// 积压时多时少，每次都算“变少了”，但一直追不完：延迟不能就这么一直高着。
    #[test]
    fn a_backlog_that_never_clears_is_dropped_eventually() -> Result<()> {
        let (media, mut sink) = sink();
        let _receiver = sink.take_input_events().unwrap();
        media.action(Action::Surface { enabled: true })?;
        assert!(sink.take_keyframe_request());
        let frame = |id| CompletedFrame { frame_id: id, ..frame(id == 1) };
        let start = Instant::now();
        let mut next = 1;
        'full: loop {
            assert!(start.elapsed() < MAX_CATCH_UP + Duration::from_secs(1), "一直没有清空");
            while media.video.packets.lock().len() < 30 {
                sink.push_encoded(&frame(next))?;
                next += 1;
                if sink.take_keyframe_request() {
                    break 'full;
                }
            }
            for _ in 0..18 {
                media.take(false, Duration::ZERO);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(start.elapsed() >= MAX_CATCH_UP, "{:?} 太早", start.elapsed());
        Ok(())
    }

    /// 一大批要解一阵子：在变少就继续等，不动了才清空。
    #[test]
    fn a_backlog_is_kept_while_the_decoder_is_catching_up() -> Result<()> {
        let (media, mut sink) = sink();
        let _receiver = sink.take_input_events().unwrap();
        media.action(Action::Surface { enabled: true })?;
        assert!(sink.take_keyframe_request());
        let frame = |id| CompletedFrame { frame_id: id, ..frame(id == 1) };
        for id in 1..=MAX_PENDING_FRAMES as u32 {
            sink.push_encoded(&frame(id))?;
        }
        let mut next = MAX_PENDING_FRAMES as u32;
        for _ in 0..2 {
            for _ in 0..80 {
                assert!(media.take(false, Duration::ZERO).is_some());
            }
            std::thread::sleep(MAX_BEHIND + Duration::from_millis(20));
            next += 1;
            sink.push_encoded(&frame(next))?;
            assert!(!sink.take_keyframe_request());
        }
        std::thread::sleep(MAX_BEHIND + Duration::from_millis(20));
        sink.push_encoded(&frame(next + 1))?;
        assert!(sink.take_keyframe_request());
        assert!(media.take(false, Duration::ZERO).is_none());
        Ok(())
    }

    #[test]
    fn a_burst_of_repaired_frames_is_kept_but_a_lasting_backlog_is_not() -> Result<()> {
        let (media, mut sink) = sink();
        let _receiver = sink.take_input_events().unwrap();
        media.action(Action::Surface { enabled: true })?;
        // 打开画面本来就会要一次关键帧
        assert!(sink.take_keyframe_request());
        let frame = |id| CompletedFrame { frame_id: id, ..frame(id == 1) };
        for id in 1..=31 {
            sink.push_encoded(&frame(id))?;
        }
        assert!(!sink.take_keyframe_request());
        for id in 1..=31 {
            assert_eq!(media.take(false, Duration::ZERO).unwrap().meta[1], id);
        }
        // 很久以后又来一批，不受上一批影响
        std::thread::sleep(MAX_BEHIND + Duration::from_millis(50));
        for id in 32..=50 {
            sink.push_encoded(&frame(id))?;
        }
        assert!(!sink.take_keyframe_request());
        // 一直没人取：到时间清空，要关键帧
        std::thread::sleep(MAX_BEHIND + Duration::from_millis(50));
        sink.push_encoded(&frame(51))?;
        assert!(sink.take_keyframe_request());
        assert!(media.take(false, Duration::ZERO).is_none());
        Ok(())
    }

    #[test]
    fn low_latency_audio_has_six_slots_and_corrects_adjacent_reordering() {
        let (media, mut sink) = sink();
        let now = Instant::now();
        for seq in 0..1000 {
            sink.push_audio_at(seq, b"audio", now);
        }
        sink.push_audio_at(1001, b"after", now);
        sink.push_audio_at(1000, b"missing", now + Duration::from_millis(1));
        sink.push_audio_at(1000, b"duplicate", now + Duration::from_millis(2));
        sink.push_audio_at(600, b"obsolete", now);
        let queue = media.audio.packets.lock();
        assert_eq!(queue.len(), 6);
        assert_eq!(
            queue.iter().map(|p| p.meta[1]).collect::<Vec<_>>(),
            (996..=1001).collect::<Vec<_>>()
        );
        assert_eq!(queue[4].data, &b"missing"[..]);
        assert_eq!(queue[0].due, now);
        assert_eq!(queue[4].due, now + Duration::from_millis(1));
        assert_eq!(queue[5].due, now + Duration::from_millis(3));
    }

    #[test]
    fn audio_reordering_crosses_wrap_and_reduces_buffer_after_offset_change() {
        let (media, mut sink) = sink();
        sink.set_playout_delay(Some(Duration::from_millis(30)));
        sink.set_audio_offset(55);
        for seq in u32::MAX - 20..u32::MAX {
            sink.push_audio(seq, b"normal");
        }
        sink.push_audio(0, b"after");
        sink.push_audio(u32::MAX, b"before");
        sink.push_audio(0, b"duplicate");
        {
            let queue = media.audio.packets.lock();
            assert_eq!(queue.len(), 14);
            assert_eq!(queue[12].meta[1], i64::from(u32::MAX));
            assert_eq!(queue[13].meta[1], 0);
            assert_eq!(queue[13].data, &b"after"[..]);
        }
        sink.set_playout_delay(None);
        sink.set_audio_offset(-100);
        sink.push_audio(1, b"fresh");
        let queue = media.audio.packets.lock();
        assert_eq!(queue.len(), 6);
        assert_eq!(queue.back().unwrap().meta[1], 1);
    }

    #[test]
    fn bounded_audio_keeps_latest_packets_and_respects_delay() {
        let (media, mut sink) = sink();
        sink.set_audio_offset(100);
        for i in 0..80 {
            sink.push_audio(i, b"audio");
        }
        assert_eq!(media.audio.packets.lock().len(), 16);
        assert_eq!(media.audio.packets.lock().front().unwrap().meta[1], 64);
        assert!(media.take(true, Duration::ZERO).is_none());
        assert!(media.take(true, Duration::from_millis(350)).is_some());
        media.stop();
        assert!(media.audio.packets.lock().is_empty());
    }
}
