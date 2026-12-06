//! 可靠流上的长度前缀 JSON 控制消息。

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::profile::{Capabilities, MonitorInfo, VideoProfile};

pub const PROTOCOL_VERSION: u16 = 1;
const MAX_CONTROL_FRAME: usize = 64 * 1024;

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
