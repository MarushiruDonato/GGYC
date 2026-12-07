//! GGYC 控制端角色核心调度、HUD 渲染与平台隔离接口。

use std::time::Instant;

use anyhow::Result;
use serde::Serialize;
use stream_proto::{CompletedFrame, CursorShape, InputEvent, MonitorInfo, VideoProfile};
use tokio::sync::mpsc;

pub mod hud;
pub mod session;

pub use hud::render_hud_bgra;
pub use session::{ClientOptions, ClientSessionSummary, run_client_session};

#[derive(Debug, Clone, Copy)]
pub struct DecodeSample {
    pub frame_id: u32,
    pub capture_ts_us: u64,
    pub decode_ms: f64,
    pub decoded_at: Instant,
}

#[derive(Debug, Clone, Copy)]
pub struct PresentSample {
    pub decode_done_ns: u64,
    pub presented_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    SetProfile(VideoProfile),
    SetMonitor(i32),
    /// 用户打开 / 关闭了"控制远程电脑"。控制时光标由本地绘制，不控制时画进视频。
    SetControl(bool),
    Quit,
}

#[derive(Debug, Clone)]
pub struct HudSnapshot {
    pub capture_ms: Option<f64>,
    pub encode_ms: Option<f64>,
    pub rtt_ms: Option<f64>,
    pub decode_ms: Option<f64>,
    pub capture_to_decode_ms: Option<f64>,
    pub decode_to_present_ms: Option<f64>,
    pub show_present_row: bool,
    pub rx_mbps: f64,
    pub net_loss_pct: Option<f64>,
    pub final_loss_pct: Option<f64>,
    pub rtt_history: Vec<(f32, Option<f32>)>,
    pub profile_label: String,
    pub active_profile: VideoProfile,
    pub monitors: Vec<MonitorInfo>,
    pub active_monitor: i32,
}

#[derive(Debug, Clone, Serialize)]
pub struct HudRow {
    pub label: String,
    pub value: String,
}

/// 控制端视频解码与展示后端接口。
pub trait VideoSink: Send {
    fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()>;

    /// 本机能解码的格式，连接时告诉主机用于协商。
    fn supported_codecs(&self) -> Vec<stream_proto::Codec> {
        vec![stream_proto::Codec::H264]
    }

    fn drain_decode_samples(&mut self) -> Vec<DecodeSample>;

    fn drain_present_samples(&mut self) -> Vec<PresentSample> {
        Vec::new()
    }

    fn update_hud(&mut self, _hud: &HudSnapshot) {}

    fn poll_ui_action(&mut self) -> Option<UiAction> {
        None
    }

    /// 收到一个音频帧（Opus，48 kHz 立体声，10 ms）。`seq` 连续递增，跳号说明中间丢了包。
    fn push_audio(&mut self, _seq: u32, _payload: &[u8]) {}

    /// 主机光标的形状变了。`source_width_px` 是被串流的显示器的像素宽度，
    /// 后端据此把光标缩放到和画面一致的大小。
    fn set_remote_cursor(&mut self, _shape: &CursorShape, _source_width_px: u32) {}

    /// 主机光标被应用隐藏 / 重新显示。
    fn set_remote_cursor_visible(&mut self, _visible: bool) {}

    /// 键鼠事件来源，会话开始时取一次。返回 None 表示这个后端不采集键鼠（会话就不开输入流）。
    fn take_input_events(&mut self) -> Option<mpsc::UnboundedReceiver<InputEvent>> {
        None
    }

    /// 解码端自己丢过帧（例如解码队列积压时丢弃）后返回 true：
    /// 会话据此进入"等关键帧"状态并向主机请求关键帧。
    fn take_keyframe_request(&mut self) -> bool {
        false
    }

    fn finish(&mut self) -> Result<()> {
        Ok(())
    }
}

/// 视频解码抽象（平台后端细化）。
pub trait VideoDecoder: Send {}

/// 视频上屏展示抽象（平台后端细化）。
pub trait Presenter: Send {}
