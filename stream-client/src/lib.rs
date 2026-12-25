//! GGYC 控制端角色核心调度、HUD 渲染与平台隔离接口。

use std::{
    net::IpAddr,
    time::{Duration, Instant},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use stream_proto::{Codec, CompletedFrame, CursorShape, LatencyMode, MonitorInfo, VideoProfile, netsim::NetworkSim};
pub use session::{input_channel, LocalInputReceiver, LocalInputSender};

pub mod audio;
pub mod clipboard;
mod fallback;
#[cfg(any(test, feature = "software-hud"))]
pub mod hud;
pub mod playout;
pub mod session;
pub mod window;

pub use clipboard::{ClientClipboardControl, ClientClipboardEvent, ClientClipboardSession};

#[cfg(any(test, feature = "software-hud"))]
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

/// 用户在菜单里选的画面档位，没选的项为 `None`。
///
/// 分辨率要和别的分开：线路太窄时会临时降分辨率，只改帧率或画质不影响之后升回去；
/// 用户自己选了分辨率就以它为准，哪怕正好是临时降到的那一档。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProfileChange {
    pub height: Option<u16>,
    pub fps: Option<u8>,
    pub quality: Option<stream_proto::Quality>,
}

impl ProfileChange {
    pub fn height(height: u16) -> Self {
        Self { height: Some(height), ..Self::default() }
    }

    pub fn fps(fps: u8) -> Self {
        Self { fps: Some(fps), ..Self::default() }
    }

    pub fn quality(quality: stream_proto::Quality) -> Self {
        Self { quality: Some(quality), ..Self::default() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    /// 换成整个档位，分辨率和现在不同才当成用户选的。不知道用户点了哪一项时用（Mac 菜单）。
    SetProfile(VideoProfile),
    /// 改分辨率、帧率、画质里用户点的那几项。
    ChangeProfile(ProfileChange),
    /// 切换视频编码格式（立即生效）。
    SetCodec(Codec),
    /// 切换“跟随对方屏幕”分辨率模式。
    SetFollowHostResolution(bool),
    /// 线路太窄、画面出不来时，是否允许临时降分辨率。关掉时如果正降着，马上恢复。
    SetAutoResolution(bool),
    SetMonitor(i32),
    /// 用户打开 / 关闭了"控制远程电脑"。仅观看时优先在本地按主机下发的位置绘制光标。
    SetControl(bool),
    /// 打开 / 关闭系统声音传输。
    SetAudio(bool),
    /// 设备已取消配对，本次会话停止剪贴板同步。
    RevokeClipboard,
    /// 测试用：只改模拟网络里的限速（kbps，None 为不限）。
    SetBandwidthLimit(Option<u32>),
    /// 测试用：在本机模拟延迟、丢包和限速，马上生效，用来体验不同网络下的表现。
    SetNetworkSim(NetworkSim),
    /// 测试用：让主机换一个视频编码器（[`HudSnapshot::host_encoders`] 里的 id，None 为自动）。
    SetEncoder(Option<String>),
    /// 换延迟模式（见 [`LatencyMode`]），立即生效。
    SetLatencyMode(LatencyMode),
    /// 声音相对画面的偏移（毫秒，正数声音更晚、负数声音更早），立即生效。
    SetAudioOffset(i32),
    Quit,
}

/// 用户在会话窗口里改的、要按设备记住的设置（分辨率、是否自动降、帧率、画质、声音偏移）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserSettings {
    pub follow_host_resolution: bool,
    pub auto_resolution: bool,
    pub height: u16,
    pub fps: u8,
    pub quality: stream_proto::Quality,
    pub audio_offset_ms: i32,
}

/// 用户在会话里改了 [`UserSettings`] 时调用（每改一次调一次，带完整的当前值）。
#[derive(Clone)]
pub struct UserSettingsCallback(pub std::sync::Arc<dyn Fn(UserSettings) + Send + Sync>);

impl std::fmt::Debug for UserSettingsCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UserSettingsCallback")
    }
}

/// 声音偏移每档多少毫秒。
pub const AUDIO_OFFSET_STEP_MS: i32 = 5;
/// 声音偏移的范围（毫秒）。
pub const AUDIO_OFFSET_MIN_MS: i32 = -200;
pub const AUDIO_OFFSET_MAX_MS: i32 = 300;

/// 夹到允许范围内，并对齐到 [`AUDIO_OFFSET_STEP_MS`]。
pub fn clamp_audio_offset(ms: i32) -> i32 {
    let ms = ms.clamp(AUDIO_OFFSET_MIN_MS, AUDIO_OFFSET_MAX_MS);
    (ms as f64 / f64::from(AUDIO_OFFSET_STEP_MS)).round() as i32 * AUDIO_OFFSET_STEP_MS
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
    pub host_max_fps: u8,
    pub elapsed_secs: u64,
    pub follow_host_resolution: bool,
    pub auto_resolution: bool,
    /// 主机编码器当前的码率（自动调码率后的值）；主机还没报告时为 None
    pub encoder_kbps: Option<u32>,
    /// 测试用的模拟网络（见 [`UiAction::SetNetworkSim`]）
    pub network_sim: NetworkSim,
    /// 主机上可以选的编码器；空表示主机不支持选（旧版主机）
    pub host_encoders: Vec<stream_proto::EncoderOption>,
    /// 控制端选的编码器（None 为自动）
    pub chosen_encoder: Option<String>,
    /// 主机实际在用的编码器 id；主机还没报告时为 None
    pub host_encoder: Option<String>,
    /// 主机说线路带不动当前档位（见 `ControlMessage::HostStats::bandwidth_limited`）
    pub bandwidth_limited: bool,
    /// 当前的延迟模式
    pub latency_mode: LatencyMode,
    /// 播放缓冲现在攒着多少毫秒；低延迟模式为 None
    pub playout_ms: Option<f64>,
    /// 声音偏移（毫秒，正数声音更晚）
    pub audio_offset_ms: i32,
}

#[cfg(any(test, feature = "software-hud"))]
#[derive(Debug, Clone, Serialize)]
pub struct HudRow {
    pub label: String,
    pub value: String,
}

/// 仅观看时，光标热点在当前显示器内的位置及其显示器尺寸，单位为物理像素。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteCursorPosition {
    pub x: u32,
    pub y: u32,
    pub source_width: u32,
    pub source_height: u32,
}

/// 控制端视频解码与展示后端接口。
pub trait VideoSink: Send {
    /// 每次心跳检查播放状态，即使暂时没有收到视频帧也会调用。
    fn check_video_health(&mut self, _host_recovering: bool) -> Result<()> {
        Ok(())
    }

    /// 还在收到画面数据，只是一直没收齐一张能解码的：线路的问题，不是本机解码坏了。
    /// 后端据此继续等，不按“太久没有画面”结束会话。
    fn network_starved(&mut self) {}

    fn push_encoded(&mut self, frame: &CompletedFrame) -> Result<()>;

    /// 接下来送的帧用的是哪一档分辨率。每次送帧前都会调用，不用等下一次 [`Self::update_hud`]。
    /// 刚换档时旧档位的帧可能还在路上，所以码流里读得到尺寸时以码流为准。
    fn set_video_height(&mut self, _height: u16) {}

    /// 同 [`Self::push_encoded`]，但要在 `due` 这个时刻才送去解码（均衡、流畅模式的播放缓冲，
    /// 见 [`playout`]）。`None` 是马上送。帧按调用顺序解码显示。
    /// 不支持准点送的后端用默认实现：马上送。
    fn push_encoded_at(&mut self, frame: &CompletedFrame, due: Option<Instant>) -> Result<()> {
        let _ = due;
        self.push_encoded(frame)
    }

    /// 在会话线程提交延迟帧的后端可以提供下一次唤醒时刻，避免阻塞收包。
    fn next_decode_deadline(&self) -> Option<Instant> {
        None
    }

    fn submit_due_frames(&mut self, _now: Instant) -> Result<()> {
        Ok(())
    }

    /// 播放缓冲变了（None 是不缓冲）：声音也要攒同样多，不然声音比画面早。
    fn set_playout_delay(&mut self, _delay: Option<Duration>) {}

    /// 声音相对画面的偏移（毫秒）。正数让声音晚这么多；负数让声音早这么多——声音已经在尽快播，
    /// 实现上是把画面推迟这么多。
    fn set_audio_offset(&mut self, _ms: i32) {}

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

    /// 每 10 ms 调用一次：没有新包时，也要把等不到前一个包的声音按时送出去。
    fn poll_audio(&mut self) {}

    /// 仅当能在视频上独立显示远端光标时才启用。其余平台沿用画面内光标。
    fn supports_cursor_position(&self) -> bool {
        false
    }

    /// None 表示光标已离开当前显示器或暂时不应显示。
    fn set_remote_cursor_position(&mut self, _position: Option<RemoteCursorPosition>) {}

    /// 主机光标的形状变了。`source_width_px` 是被串流的显示器的像素宽度，
    /// 后端据此把光标缩放到和画面一致的大小。
    fn set_remote_cursor(&mut self, _shape: &CursorShape, _source_width_px: u32) {}

    /// 主机光标被应用隐藏 / 重新显示。
    fn set_remote_cursor_visible(&mut self, _visible: bool) {}

    /// 收到主机首条 HostState 后、获取输入队列前通知。旧主机不能接收 Text。
    fn set_unicode_input_supported(&mut self, _supported: bool) {}

    /// 后端是否支持双向剪贴板同步。
    fn supports_clipboard(&self) -> bool {
        false
    }

    /// 取出剪贴板同步会话桥接对象（仅在双方都支持且允许时调用一次）。
    fn take_clipboard_session(&mut self) -> Option<Box<dyn ClientClipboardSession>> {
        None
    }

    /// 键鼠事件来源，会话开始时取一次。返回 None 表示这个后端不采集键鼠（会话就不开输入流）。
    fn take_input_events(&mut self) -> Option<LocalInputReceiver> {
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
