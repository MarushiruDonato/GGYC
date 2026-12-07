//! 可靠流上的长度前缀 JSON 控制消息。

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::profile::{Capabilities, MonitorInfo, VideoProfile};

pub const PROTOCOL_VERSION: u16 = 1;
/// 最大的消息是光标形状：256x256 的 RGBA 经 base64 后约 350 KB
const MAX_CONTROL_FRAME: usize = 512 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlMessage {
    Hello {
        protocol_version: u16,
        role: String,
        capabilities: Capabilities,
    },
    HostState {
        monitors: Vec<MonitorInfo>,
        active_monitor: i32,
        active_profile: VideoProfile,
        /// 主机能编码的格式；旧版主机不带这个字段，按只支持 H.264 处理
        #[serde(default)]
        capabilities: Capabilities,
    },
    StartStream {
        profile: VideoProfile,
        monitor_index: i32,
    },
    StopStream,
    SetProfile {
        profile: VideoProfile,
    },
    SetMonitor {
        monitor_index: i32,
    },
    RequestKeyframe,
    HostStats {
        capture_us: u32,
        encode_us: u32,
        bitrate_kbps: u32,
        profile: VideoProfile,
    },
    Heartbeat {
        seq: u64,
    },
    HeartbeatAck {
        seq: u64,
    },
    /// 控制端 → 主机：开始 / 停止传输系统声音（默认不传）。声音走数据报里的 `AudioPacket`。
    SetAudio {
        enabled: bool,
    },
    /// 控制端 → 主机：光标画进视频（true，默认），还是由主机单独下发形状、控制端本地绘制（false）。
    SetCursorMode {
        embedded: bool,
    },
    /// 主机 → 控制端：光标形状变了（不预乘 RGBA，base64 编码）。只在非内嵌模式下发送。
    CursorShape {
        width: u16,
        height: u16,
        hot_x: u16,
        hot_y: u16,
        /// 主机实际把这张图放大到百分之多少来显示（100 = 原样）
        #[serde(default = "default_cursor_scale")]
        scale_percent: u16,
        rgba_base64: String,
        /// 这是哪个系统标准光标；旧版主机不发，旧版控制端忽略
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system: Option<crate::cursor::SystemCursor>,
    },
    /// 主机 → 控制端：光标被应用隐藏 / 重新显示。
    CursorVisible {
        visible: bool,
    },
}

fn default_cursor_scale() -> u16 {
    100
}

pub async fn write_control<W: AsyncWrite + Unpin>(tx: &mut W, msg: &ControlMessage) -> Result<()> {
    let body = serde_json::to_vec(msg).context("序列化控制消息失败")?;
    if body.len() > MAX_CONTROL_FRAME {
        bail!("控制消息过大: {} 字节", body.len());
    }
    tx.write_all(&(body.len() as u32).to_be_bytes()).await?;
    tx.write_all(&body).await?;
    tx.flush().await?;
    Ok(())
}

pub async fn read_control<R: AsyncRead + Unpin>(rx: &mut R) -> Result<ControlMessage> {
    let mut len_buf = [0u8; 4];
    rx.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_CONTROL_FRAME {
        bail!("对端发来的控制消息过大: {len} 字节");
    }
    let mut body = vec![0u8; len];
    rx.read_exact(&mut body).await?;
    serde_json::from_slice(&body).context("解析控制消息失败")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn control_roundtrip() {
        let msg = ControlMessage::StartStream {
            profile: VideoProfile::default(),
            monitor_index: -1,
        };
        let (mut tx, mut rx) = tokio::io::duplex(4096);
        write_control(&mut tx, &msg).await.unwrap();
        let got = read_control(&mut rx).await.unwrap();
        assert_eq!(got, msg);
    }
}
