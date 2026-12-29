//! GGYC 主机角色核心调度与平台隔离接口。

use anyhow::Result;
use bytes::Bytes;
use stream_proto::{CursorShape, InputEvent, MonitorInfo, VideoProfile};
use tokio::sync::mpsc;

mod annexb;
pub mod clipboard;
mod cursor;
mod gate;
pub mod rate;
mod redundancy;
pub mod session;
mod video_recovery;

pub use annexb::NalStats;
pub use clipboard::{HostClipboardEvent, HostClipboardSession};
pub use gate::FrameGate;
pub use session::{HostSessionConfig, HostSessionSummary, OpenedControl, accept_control, run_host_session, run_host_session_with};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureSource {
    Desktop,
    Test,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureApi {
    Auto,
    Wgc,
    Dxgi,
    #[cfg(target_os = "macos")]
    ScreenCaptureKit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureMode {
    Event,
    Tick,
}

#[derive(Debug, Clone)]
pub struct CaptureConfig {
    pub source: CaptureSource,
    pub capture_api: CaptureApi,
    pub capture_mode: CaptureMode,
    pub monitor_index: i32,
    pub profile: VideoProfile,
    pub bitrate_override_kbps: Option<u32>,
    /// 启用公网渐进提速时的实际起始码率，已包含画质倍率，首帧提交前就应生效。
    pub wan_initial_kbps: Option<u32>,
    pub max_qp_override: Option<i32>,
    pub keyframe_interval_secs: u32,
    /// 是否把光标画进视频。控制端在本地绘制光标时为 false。
    pub cursor_embedded: bool,
    /// 用哪个编码器（[`VideoPipelineFactory::encoders`] 里的 id），`None` 表示自动选。
    pub encoder_id: Option<String>,
    /// 控制端选的延迟模式。流畅模式下编码器换成画质更稳的预设（见 media-win 的 `configure_encoder`）。
    pub latency_mode: stream_proto::LatencyMode,
    /// 采集系统声音时连同本机 GGYC 正在播放的远程声音一起采（见 [`VideoPipelineFactory::start_audio_capture`]）。
    /// 只有随视频管线一起采声音的平台（Mac）看这个字段。
    pub relay_playback: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            source: CaptureSource::Desktop,
            capture_api: CaptureApi::Auto,
            capture_mode: CaptureMode::Event,
            monitor_index: -1,
            profile: VideoProfile::default(),
            bitrate_override_kbps: None,
            wan_initial_kbps: None,
            max_qp_override: None,
            keyframe_interval_secs: 0,
            cursor_embedded: true,
            encoder_id: None,
            latency_mode: stream_proto::LatencyMode::LowLatency,
            relay_playback: false,
        }
    }
}

/// 虚拟桌面上的光标热点（物理像素）。位置只保留最新值，不挤占形状 / 显隐的可靠队列。
pub type CursorPositionSender = tokio::sync::watch::Sender<Option<(i32, i32)>>;

/// 主机光标的变化：形状变了，或被应用隐藏 / 重新显示。
#[derive(Debug, Clone)]
pub enum CursorUpdate {
    Shape(CursorShape),
    Visible(bool),
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Bytes,
    pub is_keyframe: bool,
    pub capture_us: u32,
    pub encode_us: u32,
}

#[derive(Debug, Clone)]
pub enum PipelineEvent {
    Frame(EncodedFrame),
    Error {
        source: String,
        message: String,
    },
    Eos,
}

/// 视频采集与编码管线接口（由平台后端实现）。
pub trait VideoPipeline: Send + Sync {
    fn update_profile(
        &self,
        profile: VideoProfile,
        bitrate_override_kbps: Option<u32>,
        max_qp_override: Option<i32>,
        keyframe_interval_secs: u32,
    ) -> Result<()>;

    fn force_keyframe(&self) -> Result<()>;

    /// 只改编码码率（自动调码率用），不改分辨率帧率，也不强制关键帧。
    fn set_bitrate_kbps(&self, kbps: u32) -> Result<()>;

    fn current_bitrate_kbps(&self) -> u32;

    /// 实际协商的管线帧率。后端受硬件编码级别限制时可能比请求的低。
    fn effective_fps(&self) -> Option<u8> {
        None
    }

    /// 实际在用的编码器 id（[`VideoPipelineFactory::encoders`] 里的），不知道时为 `None`。
    fn encoder_id(&self) -> Option<String> {
        None
    }

    /// 画面进编码器之前经过的闸门。后端不支持在编码前拦画面时返回 `None`，
    /// 发送队列就仍然按较短的时限丢掉过时的包。
    fn frame_gate(&self) -> Option<std::sync::Arc<FrameGate>> {
        None
    }

    /// 采集环节有没有给编码器送过画面。一直没出帧时用它区分是采集坏了还是编码器坏了；
    /// 后端分不清时返回 true（按编码器算）。
    fn captured(&self) -> bool {
        true
    }

    /// 运行中切换是否把光标画进视频。
    fn set_cursor_embedded(&self, _embedded: bool) -> Result<()> {
        Ok(())
    }
}

/// 平台后端工厂：负责枚举显示器、检测显示布局变化并构建采集编码管线。
pub trait VideoPipelineFactory: Send + Sync {
    /// 对开流时连续几帧会过冲的编码器，在未知公网线路上先用较小的码率。
    fn wan_startup_kbps(&self) -> Option<u32> { None }

    /// 若编码器存在强制刷新的帧数上限，公网可提前按当前带宽安排一次小关键帧。
    fn wan_refresh_after_frames(&self, _codec: stream_proto::Codec) -> Option<u32> { None }

    /// 自动选择平台采集器。只有 Windows 的 WGC 需要在启动失败时回退到 DXGI。
    fn automatic_capture_api(&self, source: CaptureSource, mode: CaptureMode) -> CaptureApi {
        if source == CaptureSource::Desktop && mode == CaptureMode::Event {
            CaptureApi::Wgc
        } else {
            CaptureApi::Dxgi
        }
    }

    /// 平台的停止事件可能代表用户已撤销共享。此时必须结束会话，不能自动重新采集。
    fn retry_capture_errors(&self) -> bool { true }

    fn enumerate_monitors(&self) -> Vec<MonitorInfo>;

    /// 本机能编码的格式。
    fn supported_codecs(&self) -> Vec<stream_proto::Codec> {
        vec![stream_proto::Codec::H264]
    }

    fn display_layout_fingerprint(&self) -> Vec<(isize, i32, i32, i32, i32)>;

    /// 可以让控制端选的视频编码器；空表示不能选（只用自动选的那个）。
    fn encoders(&self) -> Vec<stream_proto::EncoderOption> {
        Vec::new()
    }

    /// 这个编码器连续几次启动都没出帧、被放弃了（平台可以借机清理缓存之类的）。
    fn encoder_gave_up(&self, _id: &str) {}

    /// 只在视频管线失败时查。旧进程里的硬件插件可能仍绑定驱动重载前的显卡。
    fn adapters_changed(&self) -> bool {
        false
    }

    /// Changes when the process excluded from loopback audio changes.
    fn audio_generation(&self) -> u64 { 0 }

    fn create(
        &self,
        config: &CaptureConfig,
        tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Box<dyn VideoPipeline>>;

    /// 键鼠注入器；返回 None 表示这个后端不接受远程键鼠。
    fn create_input_injector(&self) -> Option<Box<dyn InputInjector>> {
        None
    }

    /// 开始采集系统声音：编码好的 Opus 帧（48 kHz 立体声，每帧 10 ms）逐个送进 `tx`。
    /// 丢弃返回值即停止。返回 None 表示这个后端不支持或启动失败（会话照常进行，只是没有声音）。
    ///
    /// `relay_playback`：本机正在播放的远程声音（本机也在控制别的电脑）要不要一起传。平时排除掉，
    /// 免得声音绕回来无限回授；控制端不能被控制（手机）时不可能绕回来，一起传，
    /// 这样手机 → A → B 时手机也听得到 B。
    fn start_audio_capture(&self, _tx: mpsc::Sender<Bytes>, _relay_playback: bool) -> Option<Box<dyn Send>> {
        None
    }

    /// 能否提供光标位置。支持时，显示布局指纹须按显示器序号排列，主屏在首位。
    fn supports_cursor_position(&self) -> bool {
        false
    }

    /// 开始监视光标：立刻发送当前形状与显隐，之后只在变化时发送。
    /// 如果双方支持位置同步，另通过 `position` 提供当前光标热点的虚拟桌面坐标。丢弃返回值即停止。
    /// 返回 None 表示这个后端不支持单独下发光标（控制端只能看画进视频里的光标）。
    fn watch_cursor(
        &self,
        _tx: mpsc::Sender<CursorUpdate>,
        _position: Option<CursorPositionSender>,
    ) -> Option<Box<dyn Send>> {
        None
    }

    /// 创建剪贴板同步会话（Windows 被控端返回独立 STA 消息窗口线程实现）。
    fn create_clipboard_session(&self) -> Option<Box<dyn HostClipboardSession>> {
        None
    }
}

/// 键鼠事件要作用到的画面：正在串流的显示器，以及视频帧的尺寸
/// （显示器比例和视频不一致时画面带黑边，注入端据此换算坐标）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputTarget {
    /// 显示器序号，-1 表示系统主屏
    pub monitor_index: i32,
    pub video_width: u16,
    pub video_height: u16,
}

/// 键鼠输入注入接口（Windows 实现：`SendInput`）。
pub trait InputInjector: Send {
    /// 确实能将已提交的 Unicode 文本写入当前焦点控件时才声明支持。
    fn supports_unicode_input(&self) -> bool {
        false
    }

    /// 确实能注入相对鼠标位移（`InputEvent::MouseMoveRel`）时才声明支持。
    fn supports_relative_mouse(&self) -> bool {
        false
    }

    fn inject(&mut self, event: InputEvent, target: InputTarget);

    /// 抬起所有仍按着的键和鼠标键。会话结束或输入流断开时一定会被调用。
    fn release_all(&mut self);
}
