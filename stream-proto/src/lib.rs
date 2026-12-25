//! GGYC 会话协议、分片与 XOR FEC、按需重传、时钟同步与 QUIC 传输封装。

pub mod chain;
pub mod clipboard;
pub mod clock;
pub mod control;
pub mod courtesy;
pub mod cursor;
pub mod datagram;
pub mod discovery;
mod erasure;
pub mod fec;
pub mod input;
pub mod probe;
pub mod profile;
pub mod quic;
pub mod rtx;

pub use netsim;

pub use chain::{ChainHop, LoopDetected, find_loop};
pub use clock::ClockSync;
pub use control::{ControlMessage, read_control, write_control};
pub use cursor::{CursorShape, SystemCursor};
pub use datagram::{
    AudioPacket, ClockPing, ClockPong, Datagram, VideoFec, VideoNack, VideoShard,
};
pub use fec::{packetize_frame, recover_group_shard};
pub use input::{InputEvent, MouseButton};
pub use profile::{Capabilities, Codec, EncoderOption, LatencyMode, MonitorInfo, Quality, VideoProfile, choose_codec, fps_within, negotiate_codec};
pub use quic::{LanServer, STREAM_ALPN, connect_lan, file_transport_config, host_transport_config, stream_transport_config};

/// 主机主动结束会话（被控端点了断开、关了“允许远程控制”、超时自动断开）时，关闭连接用的理由前缀。
/// 控制端看到它就不自动重连。
pub const HOST_ENDED_PREFIX: &[u8] = b"host-ended:";

/// 关闭理由是否表示主机主动结束了会话。
pub fn host_ended_on_purpose(reason: &[u8]) -> bool {
    reason.starts_with(HOST_ENDED_PREFIX)
}

/// 主机主动结束会话时用的关闭理由，`why` 是简短的英文标记（只进日志）。
pub fn host_ended_reason(why: &str) -> Vec<u8> {
    [HOST_ENDED_PREFIX, why.as_bytes()].concat()
}

/// 用 QUIC 关闭理由告知控制端是否值得重连，兼容不认识新字段的旧版。
/// 代理即将重启时不能用 host-ended 前缀，否则旧控制端会当成用户主动断开。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFailure {
    Restarting,
    Unavailable,
}

impl VideoFailure {
    pub fn reason(self) -> &'static [u8] {
        match self {
            Self::Restarting => b"video-restarting",
            Self::Unavailable => b"host-ended:video-unavailable",
        }
    }

    pub fn from_reason(reason: &[u8]) -> Option<Self> {
        [Self::Restarting, Self::Unavailable].into_iter().find(|kind| kind.reason() == reason)
    }
}

impl std::fmt::Display for VideoFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Restarting => "远程设备正在重新初始化显卡，请稍后重连。",
            Self::Unavailable => "远程设备的画面采集或编码连续失败。请检查远程设备的显卡驱动，或在那台电脑的 GG远程 托盘菜单中重启被控服务。",
        })
    }
}

impl std::error::Error for VideoFailure {}

#[cfg(test)]
#[test]
fn video_failure_reasons_are_specific_and_compatible() {
    for kind in [VideoFailure::Restarting, VideoFailure::Unavailable] {
        assert_eq!(VideoFailure::from_reason(kind.reason()), Some(kind));
        assert_eq!(host_ended_on_purpose(kind.reason()), kind == VideoFailure::Unavailable);
    }
    assert_eq!(VideoFailure::from_reason(&host_ended_reason("disconnect")), None);
    assert_eq!(VideoFailure::from_reason(b"video-restarting-extra"), None);
    let ack: ControlMessage = serde_json::from_str(r#"{"type":"heartbeat_ack","seq":5}"#).unwrap();
    assert_eq!(ack, ControlMessage::HeartbeatAck { seq: 5, video_recovering: false });
    assert!(!serde_json::to_string(&ack).unwrap().contains("video_recovering"));
}
pub use rtx::{CompletedFrame, FrameReassembler, FrameSendCache, LossStats, MAX_PENDING_FRAMES};
