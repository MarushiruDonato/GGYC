//! 视频档位、码率表、QP 限制与编解码器自动协商。

use std::fmt;

use serde::{Deserialize, Serialize};

pub const SUPPORTED_HEIGHTS: [u16; 4] = [720, 1080, 1440, 2160];
pub const SUPPORTED_FPS: [u8; 3] = [30, 60, 90];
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
    /// 按 `fps / 60` 线性缩放，高清档为标准档 1.5 倍，上限 100 Mbps。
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
        let base = override_kbps.map_or_else(|| base_60 * u64::from(p.fps) / 60, u64::from);
        let scaled = base * (2 + p.quality as u64) / 2;
        scaled.min(u64::from(MAX_H264_BITRATE_KBPS)) as u32
    }

    /// 按分辨率限制编码器最大 QP（720p/1080p=28, 2K=30, 4K=36）。
    pub fn max_qp(self, override_qp: Option<i32>) -> i32 {
        override_qp.unwrap_or(match self.height {
            720 | 1080 => 28,
            1440 => 30,
            2160 => 36,
            _ => 28,
        })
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
    pub max_height: u16,
    pub max_fps: u8,
}

impl Default for Capabilities {
    fn default() -> Self {
        Self {
            codecs: vec![Codec::H264],
            max_height: 2160,
            max_fps: 90,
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
    }

    #[test]
    fn max_qp_matches_spec() {
        assert_eq!(VideoProfile { height: 720, ..Default::default() }.max_qp(None), 28);
        assert_eq!(VideoProfile { height: 1080, ..Default::default() }.max_qp(None), 28);
        assert_eq!(VideoProfile { height: 1440, ..Default::default() }.max_qp(None), 30);
        assert_eq!(VideoProfile { height: 2160, ..Default::default() }.max_qp(None), 36);
        assert_eq!(VideoProfile::default().max_qp(Some(24)), 24);
    }

    #[test]
    fn codec_negotiation_respects_lan_and_wan_order() {
        let host = Capabilities {
            codecs: vec![Codec::H264, Codec::Hevc, Codec::Av1],
            max_height: 2160,
            max_fps: 90,
        };
        let m1_pro = Capabilities {
            codecs: vec![Codec::H264, Codec::Hevc],
            max_height: 2160,
            max_fps: 90,
        };
        let modern = Capabilities {
            codecs: vec![Codec::H264, Codec::Hevc, Codec::Av1],
            max_height: 2160,
            max_fps: 90,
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
}
