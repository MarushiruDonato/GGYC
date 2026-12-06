//! GGYC 主机角色核心调度与平台隔离接口。

use anyhow::Result;
use bytes::Bytes;
use stream_proto::{MonitorInfo, VideoProfile};
use tokio::sync::mpsc;

pub mod session;

pub use session::{HostSessionConfig, HostSessionSummary, run_host_session};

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
    pub max_qp_override: Option<i32>,
    pub keyframe_interval_secs: u32,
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
            max_qp_override: None,
            keyframe_interval_secs: 10,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Bytes,
    pub is_keyframe: bool,
    pub capture_ts_us: u64,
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

    fn current_bitrate_kbps(&self) -> u32;
}

/// 平台后端工厂：负责枚举显示器、检测显示布局变化并构建采集编码管线。
pub trait VideoPipelineFactory: Send + Sync {
    fn enumerate_monitors(&self) -> Vec<MonitorInfo>;

    fn display_layout_fingerprint(&self) -> Vec<(isize, i32, i32, i32, i32)>;

    fn create(
        &self,
        config: &CaptureConfig,
        tx: mpsc::Sender<PipelineEvent>,
    ) -> Result<Box<dyn VideoPipeline>>;
}

/// 屏幕采集抽象（M2/后续扩展细化）。
pub trait ScreenCapture: Send {}

/// 视频编码抽象（M2/后续扩展细化）。
pub trait VideoEncoder: Send {}

/// 系统声音采集接口（M2 实现：Windows WASAPI）。
pub trait AudioCapture: Send {}

/// 键鼠输入注入接口（M2 实现：Windows SendInput）。
pub trait InputInjector: Send {}
