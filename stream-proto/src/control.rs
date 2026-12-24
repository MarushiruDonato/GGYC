//! 可靠流上的长度前缀 JSON 控制消息。

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    chain::ChainHop,
    profile::{Capabilities, MonitorInfo, VideoProfile},
};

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
        /// 控制链：正在控制本机的那一串设备（从源头开始）加上本机，主机据此发现回环（见 [`crate::chain`]）。
        /// 旧版控制端不带
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        chain: Vec<ChainHop>,
        /// 用户已经确认过：是回环也照样连
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        allow_loop: bool,
    },
    /// 主机 → 控制端：控制链绕回了主机自己（本机连本机，或 A → B → A 这样绕回来），没有开始会话。
    /// 控制端问过用户后可以带 `allow_loop: true` 重新连。
    LoopDetected {
        /// 从主机出发绕回主机经过的设备名
        path: Vec<String>,
    },
    HostState {
        monitors: Vec<MonitorInfo>,
        active_monitor: i32,
        active_profile: VideoProfile,
        /// 主机能编码的格式；旧版主机不带这个字段，按只支持 H.264 处理
        #[serde(default = "legacy_capabilities")]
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
        /// 正在用的编码器（`Capabilities::encoders` 里的 id，自动选的也报实际那个）；旧版主机不带
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encoder: Option<String>,
        /// 现在选中的编码器（`None` 是自动）。控制端选的那个起不来、主机退回自动后，这里就变回 `None`，
        /// 控制端据此更新菜单。只有 `Capabilities::encoders` 不空的主机才有意义
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected_encoder: Option<String>,
        /// 线路带不动当前档位：自动调码率反复因为塞满往下降，或者码率长时间不到档位的 60%。
        /// 控制端据此提示降分辨率。旧版主机不带
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        bandwidth_limited: bool,
    },
    Heartbeat {
        seq: u64,
    },
    HeartbeatAck {
        seq: u64,
        /// 仍保持连接，但主机正在重建采集或编码管线。旧端不发或忽略此字段。
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        video_recovering: bool,
    },
    /// 控制端 → 主机：开始 / 停止传输系统声音（默认不传）。声音走数据报里的 `AudioPacket`。
    SetAudio {
        enabled: bool,
    },
    /// 旧端兼容：仅观看时光标画进视频（true），控制时由控制端本地绘制（false）。
    SetCursorMode {
        embedded: bool,
    },
    /// 双方都有 `cursor_position` 时替代 `SetCursorMode`。只切换控制状态，不改采集器。
    SetControl {
        enabled: bool,
    },
    /// 仅观看时，主机下发光标热点在当前显示器内的物理像素位置。
    /// 光标离开该屏或位置不可用时为 None。显示器序号沿用 StartStream / SetMonitor，-1 表示主屏。
    CursorPosition {
        monitor_index: i32,
        position: Option<(u32, u32)>,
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
    /// 控制端 → 主机：上一个报告周期（约 500 ms）里视频包的接收情况，主机据此自动调码率。
    /// 只在主机的 `Capabilities::rate_control` 为 true 时发送（旧版主机不认识这条消息）。
    ReceiverReport {
        /// 收到的视频包数（不含重传）
        received: u32,
        /// 按序号算出的丢包数
        lost: u32,
        /// 这段时间实际收到的视频数据速率（含冗余包、重传）
        rx_kbps: u32,
    },
    /// 控制端 → 主机：换一个视频编码器（`Capabilities::encoders` 里的 id，`None` 表示自动选）。
    /// 只在主机的 `encoders` 不空时发送。主机会重建编码管线；选的编码器起不来时退回自动。
    SetEncoder {
        id: Option<String>,
    },
    /// 控制端 → 主机：换延迟模式。只在主机的 `Capabilities::latency_modes` 为 true 时发送。
    /// 主机按模式调发送节奏；编码器预设不同时会重建编码管线（出一个关键帧）。
    SetLatencyMode {
        mode: crate::LatencyMode,
    },
    /// 网络测试（见 [`crate::probe`]）：主机 → 控制端，接受了 `Hello { role: "probe" }`，可以开始测。
    /// 旧版主机不认识这个角色，照常回 `HostState`。
    ProbeReady {
        /// 主机肯按多快的速率发测试包（kbps）
        max_kbps: u32,
    },
    /// 网络测试：控制端 → 主机，请按 `kbps` 匀速发 `duration_ms` 毫秒的测试数据报，记为第 `step` 级。
    ProbeSend {
        step: u16,
        kbps: u32,
        duration_ms: u32,
    },
    /// 网络测试：主机 → 控制端，第 `step` 级发完了（发送队列也排空了）。
    ProbeSent {
        step: u16,
        /// 交给连接发出去的包
        sent: u32,
        /// 发送队列已满、主机自己没发的包
        own_drops: u32,
        /// 这一级实际用了多久
        duration_us: u64,
    },
    /// 网络测试：控制端 → 主机，第 `step` 级（控制端发的上行测试包）收到了多少。
    ProbeCount {
        step: u16,
    },
    /// 网络测试：主机 → 控制端，对 [`ControlMessage::ProbeCount`] 的回答。
    ProbeCounted {
        step: u16,
        received: u32,
        bytes: u64,
    },
}

fn legacy_capabilities() -> Capabilities {
    Capabilities { max_fps: crate::profile::LEGACY_MAX_FPS, ..Default::default() }
}

impl ControlMessage {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Hello { chain, .. } => crate::chain::check_chain(chain)?,
            Self::LoopDetected { path } if path.len() > crate::chain::MAX_CHAIN_HOPS + 1
                || path.iter().any(|name| name.len() > 320) => bail!("回环路径过长"),
            _ => {}
        }
        Ok(())
    }
}

fn default_cursor_scale() -> u16 {
    100
}

pub async fn write_control<W: AsyncWrite + Unpin>(tx: &mut W, msg: &ControlMessage) -> Result<()> {
    msg.validate()?;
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
    let mut msg: ControlMessage = serde_json::from_slice(&body).context("解析控制消息失败")?;
    msg.validate()?;
    match &mut msg {
        ControlMessage::Hello { chain, .. } => {
            for hop in chain { hop.name = crate::chain::display_name(&hop.name); }
        }
        ControlMessage::LoopDetected { path } => {
            for name in path { *name = crate::chain::display_name(name); }
        }
        _ => {}
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_hosts_default_to_hid_and_unicode_support_is_explicit() {
        let mut capabilities = Capabilities::default();
        let legacy = serde_json::to_value(&capabilities).unwrap();
        assert!(legacy.get("unicode_input").is_none());
        assert!(!serde_json::from_value::<Capabilities>(legacy).unwrap().unicode_input);
        capabilities.unicode_input = true;
        let current = serde_json::to_value(&capabilities).unwrap();
        assert!(serde_json::from_value::<Capabilities>(current).unwrap().unicode_input);
    }

    #[test]
    fn cursor_position_is_opt_in_in_both_directions() {
        let mut caps = Capabilities::default();
        let old = serde_json::to_value(&caps).unwrap();
        assert!(old.get("cursor_position").is_none());
        assert!(!serde_json::from_value::<Capabilities>(old).unwrap().cursor_position);
        caps.cursor_position = true;
        assert!(serde_json::from_value::<Capabilities>(serde_json::to_value(caps).unwrap()).unwrap().cursor_position);
        for msg in [
            ControlMessage::SetControl { enabled: false },
            ControlMessage::CursorPosition { monitor_index: -1, position: Some((2559, 1439)) },
            ControlMessage::CursorPosition { monitor_index: 1, position: None },
        ] {
            assert_eq!(serde_json::from_slice::<ControlMessage>(&serde_json::to_vec(&msg).unwrap()).unwrap(), msg);
        }
    }

    /// 旧版控制端的 `Hello` 没有控制链：照样能解析（不做回环检测）；带控制链的能原样往返。
    #[test]
    fn hello_chain_is_backward_compatible() {
        let msg = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: "client".into(),
            capabilities: Capabilities::default(),
            chain: vec![ChainHop { name: "A".into(), ids: vec!["a1".into()] }],
            allow_loop: true,
        };
        let json = serde_json::to_string(&msg).unwrap();
        assert_eq!(serde_json::from_str::<ControlMessage>(&json).unwrap(), msg);
        // 不带控制链时不写这两个字段，发给旧版主机的报文和原来一样
        let plain = ControlMessage::Hello {
            protocol_version: PROTOCOL_VERSION,
            role: "client".into(),
            capabilities: Capabilities::default(),
            chain: vec![],
            allow_loop: false,
        };
        let json = serde_json::to_string(&plain).unwrap();
        assert!(!json.contains("chain") && !json.contains("allow_loop"), "{json}");
        // 这正是旧版控制端发的报文：新版主机解析出空控制链
        let ControlMessage::Hello { chain, allow_loop, .. } = serde_json::from_str(&json).unwrap() else {
            panic!("应当解析成 Hello");
        };
        assert!(chain.is_empty() && !allow_loop);
    }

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

    #[test]
    fn legacy_host_and_chain_limits() {
        let old = serde_json::json!({"type":"host_state", "monitors":[], "active_monitor":0,
                                     "active_profile": VideoProfile::default()});
        let ControlMessage::HostState { capabilities, .. } = serde_json::from_value(old).unwrap() else { panic!() };
        assert_eq!(capabilities.max_fps, 90);
        assert!(crate::chain::check_chain(&vec![ChainHop::default(); 17]).is_err());
        assert_eq!(crate::chain::display_name("A\r\nB\u{202e}"), "A B");
    }

}
