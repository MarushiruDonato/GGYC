//! GGYC 会话协议、分片与 XOR FEC、按需重传、时钟同步与 QUIC 传输封装。

pub mod chain;
pub mod clock;
pub mod control;
pub mod cursor;
pub mod datagram;
pub mod discovery;
pub mod fec;
pub mod input;
pub mod probe;
pub mod profile;
pub mod quic;
pub mod rtx;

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
pub use quic::{LanServer, STREAM_ALPN, connect_lan, stream_transport_config};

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
pub use rtx::{CompletedFrame, FrameReassembler, FrameSendCache, LossStats};
