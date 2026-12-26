//! 设备的系统类型：配对、在线检测和接入会话时由对方报告，只用于显示和提前拦下连不了的设备，不参与认证。

use serde::{Deserialize, Deserializer, Serialize};

/// 线上和存盘都用 [`std::env::consts::OS`] 的写法。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Windows,
    Macos,
    Android,
    Ios,
    Linux,
}

impl Platform {
    pub fn current() -> Option<Self> {
        Self::parse(std::env::consts::OS)
    }

    /// 不认识的写法（以后的新系统）当作未知。
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "windows" => Self::Windows,
            "macos" => Self::Macos,
            "android" => Self::Android,
            "ios" => Self::Ios,
            "linux" => Self::Linux,
            _ => return None,
        })
    }

    pub fn wire(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Macos => "macos",
            Self::Android => "android",
            Self::Ios => "ios",
            Self::Linux => "linux",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Windows => "Windows",
            Self::Macos => "Mac",
            Self::Android => "Android",
            Self::Ios => "iOS",
            Self::Linux => "Linux",
        }
    }

    /// 只能控制别人、不能被连接。
    pub fn controller_only(self) -> bool {
        matches!(self, Self::Android | Self::Ios)
    }

    /// 读设备列表和对端消息用：新版本写的未知系统不能让整份数据读不出来。
    pub(crate) fn lenient<'de, D: Deserializer<'de>>(de: D) -> Result<Option<Self>, D::Error> {
        Ok(Option::<String>::deserialize(de)?.as_deref().and_then(Self::parse))
    }
}
