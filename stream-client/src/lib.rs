//! GGYC 控制端角色核心调度、HUD 渲染与平台隔离接口。

use std::{net::IpAddr, time::Instant};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use stream_proto::{Codec, CompletedFrame, CursorShape, InputEvent, MonitorInfo, VideoProfile};
use tokio::sync::mpsc;

pub mod hud;
pub mod session;

pub use hud::render_hud_bgra;
pub use session::{ClientOptions, ClientSessionSummary, follow_host_height, run_client_session};

/// 串流通道的实际网络线路类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteKind {
    #[default]
    Lan,
    WanDirect,
    Ipv6,
}

impl RouteKind {
    pub fn from_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => {
                if v4.is_private() || v4.is_loopback() || v4.is_link_local() {
                    Self::Lan
                } else {
                    Self::WanDirect
                }
            }
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Self::from_ip(IpAddr::V4(v4)),
                None => {
                    if v6.is_loopback()
                        || (v6.segments()[0] & 0xfe00) == 0xfc00
                        || (v6.segments()[0] & 0xffc0) == 0xfe80
                    {
                        Self::Lan
                    } else {
                        Self::Ipv6
                    }
                }
            },
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Lan => "局域网",
            Self::WanDirect => "公网直连",
            Self::Ipv6 => "IPv6 直连",
        }
    }
}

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
    /// 切换视频编码格式（立即生效）。
    SetCodec(Codec),
    /// 切换“跟随对方屏幕”分辨率模式。
    SetFollowHostResolution(bool),
    SetMonitor(i32),
    /// 用户打开 / 关闭了"控制远程电脑"。控制时光标由本地绘制，不控制时画进视频。
    SetControl(bool),
    /// 打开 / 关闭系统声音传输。
    SetAudio(bool),
    /// 测试用：在本机模拟一条限速线路（kbps，None 为不限），超出的视频和声音包直接丢掉，
    /// 用来看自动调码率的表现。
    SetBandwidthLimit(Option<u32>),
    /// 测试用：让主机换一个视频编码器（[`HudSnapshot::host_encoders`] 里的 id，None 为自动）。
    SetEncoder(Option<String>),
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
    pub fps: f64,
    pub net_loss_pct: Option<f64>,
    pub final_loss_pct: Option<f64>,
    pub rtt_history: Vec<(f32, Option<f32>)>,
    pub profile_label: String,
    pub active_profile: VideoProfile,
    pub monitors: Vec<MonitorInfo>,
    pub active_monitor: i32,
    pub route_kind: RouteKind,
    pub audio_enabled: bool,
    pub available_codecs: Vec<Codec>,
    pub elapsed_secs: u64,
    pub follow_host_resolution: bool,
    /// 主机编码器当前的码率（自动调码率后的值）；主机还没报告时为 None
    pub encoder_kbps: Option<u32>,
    /// 测试用的模拟限速（见 [`UiAction::SetBandwidthLimit`]）
    pub bandwidth_limit_kbps: Option<u32>,
    /// 主机上可以选的编码器；空表示主机不支持选（旧版主机）
    pub host_encoders: Vec<stream_proto::EncoderOption>,
    /// 控制端选的编码器（None 为自动）
    pub chosen_encoder: Option<String>,
    /// 主机实际在用的编码器 id；主机还没报告时为 None
    pub host_encoder: Option<String>,
    /// 主机说线路带不动当前档位（见 `ControlMessage::HostStats::bandwidth_limited`）
    pub bandwidth_limited: bool,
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

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    use super::*;

    #[test]
    fn route_kind_classifies_lan_wan_ipv6() {
        assert_eq!(RouteKind::from_ip(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))), RouteKind::Lan);
        assert_eq!(RouteKind::from_ip(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))), RouteKind::Lan);
        assert_eq!(RouteKind::from_ip(IpAddr::V4(Ipv4Addr::new(124, 90, 144, 97))), RouteKind::WanDirect);
        assert_eq!(
            RouteKind::from_ip(IpAddr::V6("2408:8207::1".parse::<Ipv6Addr>().unwrap())),
            RouteKind::Ipv6
        );
        assert_eq!(
            RouteKind::from_ip(IpAddr::V6("fe80::1".parse::<Ipv6Addr>().unwrap())),
            RouteKind::Lan
        );
    }

    #[test]
    fn follow_host_height_never_upscales() {
        let mons = vec![
            MonitorInfo { index: 0, name: "M1".into(), width: 2560, height: 1440, is_primary: true },
            MonitorInfo { index: 1, name: "M2".into(), width: 1920, height: 1080, is_primary: false },
            MonitorInfo { index: 2, name: "M3".into(), width: 3840, height: 2160, is_primary: false },
        ];
        assert_eq!(follow_host_height(&mons, -1), 1440);
        assert_eq!(follow_host_height(&mons, 1), 1080);
        assert_eq!(follow_host_height(&mons, 2), 2160);
    }
}
