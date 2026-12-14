//! 光标形状：主机采集，经控制流下发，控制端在本地绘制。

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};

use crate::control::ControlMessage;

/// 光标边长上限（像素）。系统的"特大光标"也在这个范围内。
pub const MAX_CURSOR_SIZE: u16 = 256;

/// 系统自带的标准光标。
///
/// 主机上显示的是这些光标之一时，把是哪一个也告诉控制端，控制端就可以直接用自己系统里的同一个光标：
/// 那是系统按本机分辨率画好的，比把主机的小位图传过来再放大清楚得多（单色、反色的指针样式尤其明显）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemCursor {
    Arrow,
    IBeam,
    Hand,
    Wait,
    AppStarting,
    Cross,
    SizeAll,
    SizeNs,
    SizeWe,
    SizeNwse,
    SizeNesw,
    No,
    Help,
    UpArrow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    /// 热点：光标图像里对应鼠标实际位置的那个像素（从左上角算起）
    pub hot_x: u16,
    pub hot_y: u16,
    /// 主机实际把这张图放大到百分之多少来显示（100 = 原样）。
    /// Windows 的"鼠标指针大小"设置和显示器缩放不会体现在光标位图上，要靠这个比例还原。
    pub scale_percent: u16,
    /// 自上而下、不预乘的 RGBA，长度为 `width * height * 4`
    pub rgba: Vec<u8>,
    /// 这是哪个系统标准光标（应用自己画的光标为 None）。图像仍然照发，认不出来的控制端用图像。
    pub system: Option<SystemCursor>,
}

impl CursorShape {
    pub fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.hot_x < self.width
            && self.hot_y < self.height
            && self.width <= MAX_CURSOR_SIZE
            && self.height <= MAX_CURSOR_SIZE
            && self.rgba.len() == usize::from(self.width) * usize::from(self.height) * 4
    }

    pub fn to_message(&self) -> ControlMessage {
        ControlMessage::CursorShape {
            width: self.width,
            height: self.height,
            hot_x: self.hot_x,
            hot_y: self.hot_y,
            scale_percent: self.scale_percent,
            rgba_base64: STANDARD.encode(&self.rgba),
            system: self.system,
        }
    }

    /// 从 [`ControlMessage::CursorShape`] 的字段还原，并校验尺寸。
    pub fn from_message_fields(
        width: u16,
        height: u16,
        hot_x: u16,
        hot_y: u16,
        scale_percent: u16,
        rgba_base64: &str,
    ) -> Result<Self> {
        let rgba = STANDARD.decode(rgba_base64).context("光标图像不是合法的 base64")?;
        let scale_percent = scale_percent.clamp(25, 1600);
        let shape = Self { width, height, hot_x, hot_y, scale_percent, rgba, system: None };
        if !shape.is_valid() {
            bail!("光标尺寸不合法: {width}x{height}，数据 {} 字节", shape.rgba.len());
        }
        Ok(shape)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shape_roundtrips_through_control_message() {
        let shape = CursorShape {
            width: 3,
            height: 2,
            hot_x: 1,
            hot_y: 0,
            scale_percent: 175,
            rgba: (0u8..24).collect(),
            system: None,
        };
        let ControlMessage::CursorShape { width, height, hot_x, hot_y, scale_percent, rgba_base64, .. } =
            shape.to_message()
        else {
            panic!("消息类型不对");
        };
        let back = CursorShape::from_message_fields(
            width, height, hot_x, hot_y, scale_percent, &rgba_base64,
        )
        .unwrap();
        assert_eq!(back, shape);

        // 数据长度和尺寸对不上要拒绝
        assert!(CursorShape::from_message_fields(4, 2, 0, 0, 100, &rgba_base64).is_err());
        assert!(CursorShape::from_message_fields(3, 2, 0, 0, 100, "不是 base64").is_err());
    }
}
