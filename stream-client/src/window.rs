//! 控制端会话的连接进度和用户操作。Windows 和 macOS 共用。

use serde::{Deserialize, Serialize};
use stream_proto::VideoProfile;

/// 会话快捷键前缀（Windows 控制端）：一次只启用一组，避免同时拦截多组组合键。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortcutPrefix {
    /// 默认：Ctrl + 左 Alt（左手单手可按，右 Alt 留给 AltGr 输入）。
    #[default]
    CtrlLeftAlt,
    /// 旧前缀：Ctrl + Alt + Shift（与远端编辑器快捷键冲突时可切回）。
    CtrlAltShift,
}

impl ShortcutPrefix {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::CtrlLeftAlt => 0,
            Self::CtrlAltShift => 1,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::CtrlAltShift,
            _ => Self::CtrlLeftAlt,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::CtrlLeftAlt => "Ctrl + 左 Alt",
            Self::CtrlAltShift => "Ctrl + Alt + Shift",
        }
    }

    pub fn mod_keys(self) -> &'static [&'static str] {
        match self {
            Self::CtrlLeftAlt => &["Ctrl", "左 Alt"],
            Self::CtrlAltShift => &["Ctrl", "Alt", "Shift"],
        }
    }

    pub fn platform_label(self) -> &'static str {
        if cfg!(target_os = "macos") {
            match self {
                Self::CtrlLeftAlt => "Ctrl + 左 Option",
                Self::CtrlAltShift => "Ctrl + Option + Shift",
            }
        } else {
            self.label()
        }
    }

    pub fn platform_mod_keys(self) -> &'static [&'static str] {
        if cfg!(target_os = "macos") {
            match self {
                Self::CtrlLeftAlt => &["Ctrl", "左 Option"],
                Self::CtrlAltShift => &["Ctrl", "Option", "Shift"],
            }
        } else {
            self.mod_keys()
        }
    }
}

/// 连接进度的四个阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectStep {
    Contacting = 0,
    Exchanging = 1,
    Punching = 2,
    StartingStream = 3,
}

impl ConnectStep {
    pub const ALL: [(ConnectStep, &'static str); 4] = [
        (ConnectStep::Contacting, "1. 联系对方"),
        (ConnectStep::Exchanging, "2. 交换地址"),
        (ConnectStep::Punching, "3. 打洞直连"),
        (ConnectStep::StartingStream, "4. 建立画面"),
    ];
}

/// 会话窗口当前所处的界面状态。
#[derive(Debug, Clone)]
pub enum SessionStage {
    Connecting {
        step: ConnectStep,
        round: Option<(u32, u32)>,
        detail: String,
    },
    Streaming,
    Recovering {
        detail: &'static str,
    },
    Reconnecting {
        round: u32,
        max: u32,
        detail: String,
    },
    Failed {
        reason: String,
        diagnostics: String,
    },
    /// 对方主动结束了会话：不自动重连，也不给重试按钮。
    Ended {
        reason: String,
    },
}

/// 会话窗口发回给主窗口 / 后台控制任务的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWindowEvent {
    CancelOrClose,
    Retry,
    OpenDiagnostics,
}

/// 状态角标显示成什么样。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsMode {
    Hidden,
    /// 一行：分辨率、帧率、编码、总延迟、丢包
    Compact,
    /// 七行加一条往返延迟走势
    Detailed,
}

impl StatsMode {
    pub fn to_u8(self) -> u8 {
        match self {
            Self::Hidden => 0,
            Self::Compact => 1,
            Self::Detailed => 2,
        }
    }

    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Hidden,
            1 => Self::Compact,
            _ => Self::Detailed,
        }
    }

    /// 存设置用的名字。
    pub fn key(self) -> &'static str {
        match self {
            Self::Hidden => "hidden",
            Self::Compact => "compact",
            Self::Detailed => "detailed",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "hidden" => Some(Self::Hidden),
            "compact" => Some(Self::Compact),
            "detailed" => Some(Self::Detailed),
            _ => None,
        }
    }
}

pub const BANDWIDTH_LIMITS: [(Option<u32>, &str); 8] = [
    (None, "不限制"),
    (Some(50_000), "50 Mbps"),
    (Some(30_000), "30 Mbps"),
    (Some(20_000), "20 Mbps"),
    (Some(10_000), "10 Mbps"),
    (Some(5_000), "5 Mbps"),
    (Some(3_000), "3 Mbps"),
    (Some(1_000), "1 Mbps"),
];

/// 线路带不动当前档位时建议降到哪一档：先降分辨率，已经是 720p 就降到 30 帧。
pub fn lower_profile(p: VideoProfile) -> Option<(VideoProfile, String)> {
    let height = match p.height {
        h if h > 1440 => Some(1440),
        h if h > 1080 => Some(1080),
        h if h > 720 => Some(720),
        _ => None,
    };
    if let Some(height) = height {
        let lower = VideoProfile { height, ..p };
        return Some((lower, lower.resolution_label().to_string()));
    }
    (p.fps > 30).then(|| (VideoProfile { fps: 30, ..p }, "30 帧".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_modes_survive_native_bridge_and_storage() {
        for mode in [StatsMode::Hidden, StatsMode::Compact, StatsMode::Detailed] {
            assert_eq!(StatsMode::from_key(mode.key()), Some(mode));
            assert_eq!(StatsMode::from_u8(mode.to_u8()), mode);
        }
        assert_eq!(StatsMode::from_key("unknown"), None);
    }

    #[test]
    fn suggestion_preserves_codec_and_quality() {
        let mut profile = VideoProfile {
            height: 2160,
            fps: 60,
            quality: stream_proto::Quality::High,
            codec: stream_proto::Codec::Hevc,
        };
        for (height, fps) in [(1440, 60), (1080, 60), (720, 60), (720, 30)] {
            let (next, _) = lower_profile(profile).unwrap();
            assert_eq!(
                next,
                VideoProfile {
                    height,
                    fps,
                    ..profile
                }
            );
            profile = next;
        }
        assert!(lower_profile(profile).is_none());
    }

    #[test]
    fn shortcut_prefix_roundtrips_u8() {
        assert_eq!(ShortcutPrefix::default(), ShortcutPrefix::CtrlLeftAlt);
        assert_eq!(ShortcutPrefix::from_u8(255), ShortcutPrefix::CtrlLeftAlt);
        for prefix in [ShortcutPrefix::CtrlLeftAlt, ShortcutPrefix::CtrlAltShift] {
            assert_eq!(ShortcutPrefix::from_u8(prefix.to_u8()), prefix);
        }
    }
}
