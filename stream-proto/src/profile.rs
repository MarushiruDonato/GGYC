//! 视频档位、码率表、QP 限制与编解码器自动协商。

use std::fmt;

use serde::{Deserialize, Serialize};

pub const SUPPORTED_HEIGHTS: [u16; 4] = [720, 1080, 1440, 2160];
pub const SUPPORTED_FPS: [u8; 5] = [30, 60, 90, 120, 144];
/// 自适应码率及测速报告使用相同的链路余量。
pub const CAPACITY_SHARE: f64 = 0.7;
pub const MAX_H264_BITRATE_KBPS: u32 = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264 = 0,
    Hevc = 1,
    Av1 = 2,
    PyroWave = 3,
}

impl Codec {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::H264),
            1 => Some(Self::Hevc),
            2 => Some(Self::Av1),
            3 => Some(Self::PyroWave),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
            Self::PyroWave => "PyroWave",
        }
    }
}

impl fmt::Display for Codec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Standard = 0,
    High = 1,
}

impl Quality {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Standard),
            1 => Some(Self::High),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Standard => "标准",
            Self::High => "高清",
        }
    }
}

impl fmt::Display for Quality {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VideoProfile {
    pub height: u16,
    pub fps: u8,
    pub quality: Quality,
    pub codec: Codec,
}

impl Default for VideoProfile {
    fn default() -> Self {
        Self {
            height: 1080,
            fps: 60,
            quality: Quality::Standard,
            codec: Codec::H264,
        }
    }
}

impl VideoProfile {
    pub fn width(self) -> Option<u16> {
        width_for_height(self.height)
    }

    pub fn is_valid(self) -> bool {
        self.width().is_some() && SUPPORTED_FPS.contains(&self.fps)
    }

    /// 按 lan-stream 档位表计算目标码率（kbps）：
    /// 60 fps 标准档：720p=6000, 1080p=12000, 1440p=24000, 2160p=48000；
    /// 90 帧以内按 `fps / 60` 线性缩放，再往上按平方根增长；高清档为标准档 1.5 倍，上限 100 Mbps。
    /// `override_kbps` 与 lan-stream 的 `--bitrate` 一致：覆盖标准档码率，高清档仍乘 1.5。
    /// 非法档位（未知分辨率或帧率）按默认 1080p60 计算，避免得到 0 或异常值。
    pub fn target_bitrate_kbps(self, override_kbps: Option<u32>) -> u32 {
        let p = if self.is_valid() {
            self
        } else {
            Self {
                quality: self.quality,
                codec: self.codec,
                ..Self::default()
            }
        };
        let base_60: u64 = match p.height {
            720 => 6_000,
            1440 => 24_000,
            2160 => 48_000,
            _ => 12_000,
        };
        let base = override_kbps.map_or_else(|| scale_by_fps(base_60, p.fps), u64::from);
        let scaled = base * (2 + p.quality as u64) / 2;
        scaled.min(u64::from(MAX_H264_BITRATE_KBPS)) as u32
    }

    /// 编码器允许用到的最粗量化（数值越大画面越糊、码率越低）。
    ///
    /// 默认 51，也就是不设画质下限。原来按分辨率设成 28 / 30 / 36，画面变化大时编码器为了守住画质
    /// 会远远超出目标码率（最坏情况实测 12 Mbps 的目标编出 530 Mbps），多出来的数据只能排队，
    /// 表现为"慢动作"。不设下限时，变化剧烈的那一瞬间画面会糊一下，但码率守得住、延迟不涨；
    /// 画面静下来后编码器自己会把画质补回去。想要回画质下限可以用主机的 `--max-qp`。
    pub fn max_qp(self, override_qp: Option<i32>) -> i32 {
        override_qp.unwrap_or(51)
    }

    pub fn resolution_label(self) -> &'static str {
        match self.height {
            720 => "720p",
            1080 => "1080p",
            1440 => "2K",
            2160 => "4K",
            _ => "自定义",
        }
    }

    /// 写日志用的英文描述，如 `2160p60 high HEVC`。
    pub fn log_label(self) -> String {
        let quality = match self.quality {
            Quality::Standard => "standard",
            Quality::High => "high",
        };
        format!("{}p{} {quality} {}", self.height, self.fps, self.codec.label())
    }

    pub fn display_label(self) -> String {
        format!(
            "{} {} fps · {} · {}",
            self.resolution_label(),
            self.fps,
            self.quality.label(),
            self.codec.label()
        )
    }
}

/// 60 帧的码率换算到 `fps`：90 帧以内按帧数线性；再往上每帧之间变化更小，按平方根增长
/// （2K 标准档：90 帧 36、120 帧约 41.6、144 帧约 45.5 Mbps），不然 144 帧要 57.6 Mbps，公网吃不消。
fn scale_by_fps(base_60: u64, fps: u8) -> u64 {
    let fps = u64::from(fps);
    if fps <= 90 {
        return base_60 * fps / 60;
    }
    let at_90 = (base_60 * 90 / 60) as f64;
    (at_90 * (fps as f64 / 90.0).sqrt()).round() as u64
}

pub fn width_for_height(height: u16) -> Option<u16> {
    match height {
        720 => Some(1280),
        1080 => Some(1920),
        1440 => Some(2560),
        2160 => Some(3840),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub codecs: Vec<Codec>,
    /// 这两项没有代码读取，但旧版解析时必填，不发就连不上
    pub max_height: u16,
    pub max_fps: u8,
    /// 主机会按控制端的接收报告（`ControlMessage::ReceiverReport`）自动调码率。
    /// 旧版主机不带这个字段（也不认识那条消息），控制端就不发。
    #[serde(default)]
    pub rate_control: bool,
    /// 主机上可以选的视频编码器（比如独显、核显各一个）。空表示不能选（旧版主机也是空），
    /// 不空时控制端可以发 `ControlMessage::SetEncoder` 切换。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub encoders: Vec<EncoderOption>,
    /// 主机认识 `ControlMessage::SetLatencyMode`，会按延迟模式调发送节奏和编码器。
    /// 旧版主机没有，控制端就不发（控制端自己的播放缓冲照样起作用）。
    #[serde(default)]
    pub latency_modes: bool,
    /// 主机支持接收输入法提交的 Unicode 字符。旧主机只认识 HID，收到新事件会关闭输入流。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unicode_input: bool,
    /// 主机支持接收鼠标相对位移事件（`InputEvent::MouseMoveRel`），用于 3D 游戏视角控制。
    /// 旧版主机不认识该事件（收到会关闭输入流），默认 false。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relative_mouse: bool,
    /// 双方都支持时，控制和仅观看都在客户端绘制光标。仅观看时主机另外发送光标位置。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cursor_position: bool,
    /// 支持双向按需剪贴板同步（独立 QUIC 双向流 `0x02`/`0x03`）。旧版默认 false。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clipboard: bool,
    /// 本端的系统（[`std::env::consts::OS`]），只用于显示。旧版为空。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub platform: String,
    /// 控制端自己不能被别人控制（手机）。它是控制链的终点，主机把 GGYC 正在播放的远程声音
    /// 一起传给它也不会绕回来形成回声。旧版默认 false。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub controller_only: bool,
    /// 控制端能解整帧冗余（见 [`crate::fec`]）。旧版默认 false，会把它当成分组异或，拼出错误的画面，
    /// 所以主机只在这里为 true 时才用。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole_frame_fec: bool,
}

/// 延迟模式：用多少延迟换画面流畅。
///
/// - 低延迟：收齐一帧就解码显示，补发只等很短时间。局域网、打游戏用。
/// - 均衡：多攒约 20–50 ms，吸收一般的网络抖动，补发能多等一轮。
/// - 流畅：多攒 50–150 ms（按线路抖动自动调），补发能等两三轮；线路丢包、往返又长时
///   攒到够等一次补发，最多 450 ms。主机也把关键帧摊得更开、编码器换成画质更稳的低延迟预设。看视频、抖动大的公网用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LatencyMode {
    #[default]
    LowLatency,
    Balanced,
    Smooth,
}

impl LatencyMode {
    pub const ALL: [LatencyMode; 3] = [LatencyMode::LowLatency, LatencyMode::Balanced, LatencyMode::Smooth];

    pub fn label(self) -> &'static str {
        match self {
            Self::LowLatency => "低延迟",
            Self::Balanced => "均衡",
            Self::Smooth => "流畅",
        }
    }

    /// 命令行和日志用的英文名。
    pub fn key(self) -> &'static str {
        match self {
            Self::LowLatency => "low",
            Self::Balanced => "balanced",
            Self::Smooth => "smooth",
        }
    }

}

/// 主机上一个可选的视频编码器。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderOption {
    /// 主机内部用的标识，切换时原样发回
    pub id: String,
    /// 给人看的名字，比如“AMD Radeon(TM) Graphics · Media Foundation”
    pub label: String,
    /// 这个编码器能编的格式
    pub codecs: Vec<Codec>,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            codecs: vec![Codec::H264],
            max_height: 2160,
            max_fps: 144,
            rate_control: false,
            encoders: Vec::new(),
            latency_modes: false,
            unicode_input: false,
            relative_mouse: false,
            cursor_position: false,
            platform: String::new(),
            controller_only: false,
            clipboard: false,
            whole_frame_fec: false,
        }
    }
}

/// 编解码器自动协商：
/// 局域网优先 H.264 / HEVC；公网优先 AV1 → HEVC → H.264。
pub fn negotiate_codec(host: &Capabilities, client: &Capabilities, is_lan: bool) -> Option<Codec> {
    let order = if is_lan {
        [Codec::H264, Codec::Hevc, Codec::Av1]
    } else {
        [Codec::Av1, Codec::Hevc, Codec::H264]
    };
    order
        .into_iter()
        .find(|c| host.codecs.contains(c) && client.codecs.contains(c))
}

/// 决定一次会话用哪种编码：用户指定了并且双方都支持就用它，否则按 [`negotiate_codec`] 自动选。
pub fn choose_codec(
    host: &Capabilities,
    client: &Capabilities,
    is_lan: bool,
    preferred: Option<Codec>,
) -> Option<Codec> {
    preferred
        .filter(|c| host.codecs.contains(c) && client.codecs.contains(c))
        .or_else(|| negotiate_codec(host, client, is_lan))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_table_matches_spec() {
        let p = |height, fps, quality| VideoProfile {
            height,
            fps,
            quality,
            codec: Codec::H264,
        };
        assert_eq!(p(720, 60, Quality::Standard).target_bitrate_kbps(None), 6_000);
        assert_eq!(p(720, 60, Quality::High).target_bitrate_kbps(None), 9_000);
        assert_eq!(p(1080, 60, Quality::Standard).target_bitrate_kbps(None), 12_000);
        assert_eq!(p(1080, 60, Quality::High).target_bitrate_kbps(None), 18_000);
        assert_eq!(p(1440, 60, Quality::Standard).target_bitrate_kbps(None), 24_000);
        assert_eq!(p(1440, 60, Quality::High).target_bitrate_kbps(None), 36_000);
        assert_eq!(p(2160, 60, Quality::Standard).target_bitrate_kbps(None), 48_000);
        assert_eq!(p(2160, 60, Quality::High).target_bitrate_kbps(None), 72_000);
        // 4K90 高清按 100 Mbps 上限截断
        assert_eq!(p(2160, 90, Quality::High).target_bitrate_kbps(None), 100_000);
        assert_eq!(p(1080, 30, Quality::Standard).target_bitrate_kbps(None), 6_000);
        // 90 帧以上按平方根增长
        assert_eq!(p(1440, 90, Quality::Standard).target_bitrate_kbps(None), 36_000);
        assert_eq!(p(1440, 120, Quality::Standard).target_bitrate_kbps(None), 41_569);
        assert_eq!(p(1440, 144, Quality::Standard).target_bitrate_kbps(None), 45_537);
        assert!(p(1080, 144, Quality::Standard).is_valid());
    }

    #[test]
    fn max_qp_matches_spec() {
        for height in [720, 1080, 1440, 2160] {
            assert_eq!(VideoProfile { height, ..Default::default() }.max_qp(None), 51);
        }
        assert_eq!(VideoProfile::default().max_qp(Some(24)), 24);
    }

    #[test]
    fn codec_negotiation_respects_lan_and_wan_order() {
        let host = Capabilities {
            codecs: vec![Codec::H264, Codec::Hevc, Codec::Av1],
            max_height: 2160,
            max_fps: 90,
            ..Capabilities::default()
        };
        let m1_pro = Capabilities {
            codecs: vec![Codec::H264, Codec::Hevc],
            max_height: 2160,
            max_fps: 90,
            ..Capabilities::default()
        };
        let modern = Capabilities {
            codecs: vec![Codec::H264, Codec::Hevc, Codec::Av1],
            max_height: 2160,
            max_fps: 90,
            ..Capabilities::default()
        };

        assert_eq!(negotiate_codec(&host, &m1_pro, true), Some(Codec::H264));
        assert_eq!(negotiate_codec(&host, &m1_pro, false), Some(Codec::Hevc));
        assert_eq!(negotiate_codec(&host, &modern, false), Some(Codec::Av1));

        // 用户指定的编码优先；对方不支持时退回自动协商
        assert_eq!(choose_codec(&host, &m1_pro, true, Some(Codec::Hevc)), Some(Codec::Hevc));
        assert_eq!(choose_codec(&host, &m1_pro, false, Some(Codec::Av1)), Some(Codec::Hevc));
        let h264_only = Capabilities::default();
        assert_eq!(choose_codec(&h264_only, &m1_pro, false, Some(Codec::Hevc)), Some(Codec::H264));
    }

    #[test]
    fn whole_frame_fec_is_absent_for_old_peers() {
        // 为 false 时不带这个字段，序列化结果就是旧版发来的样子
        let old = serde_json::to_string(&Capabilities::default()).unwrap();
        assert!(!old.contains("whole_frame_fec"), "{old}");
        assert!(!serde_json::from_str::<Capabilities>(&old).unwrap().whole_frame_fec);

        let new = Capabilities { whole_frame_fec: true, ..Capabilities::default() };
        let json = serde_json::to_string(&new).unwrap();
        assert_eq!(serde_json::from_str::<Capabilities>(&json).unwrap(), new);
    }

    #[test]
    fn relative_mouse_is_absent_for_old_peers() {
        let old = serde_json::to_string(&Capabilities::default()).unwrap();
        assert!(!old.contains("relative_mouse"), "{old}");
        assert!(!serde_json::from_str::<Capabilities>(&old).unwrap().relative_mouse);

        let new = Capabilities { relative_mouse: true, ..Capabilities::default() };
        let json = serde_json::to_string(&new).unwrap();
        assert_eq!(serde_json::from_str::<Capabilities>(&json).unwrap(), new);
    }
}
