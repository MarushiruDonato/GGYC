//! GGYC 会话协议、分片与 XOR FEC、按需重传、时钟同步与 QUIC 传输封装。

pub mod clock;
pub mod control;
pub mod cursor;
pub mod datagram;
pub mod fec;
pub mod input;
pub mod profile;
pub mod quic;
pub mod rtx;

pub use clock::ClockSync;
pub use control::{ControlMessage, read_control, write_control};
pub use cursor::{CursorShape, SystemCursor};
pub use datagram::{
    AudioPacket, ClockPing, ClockPong, Datagram, VideoFec, VideoNack, VideoShard,
};
pub use fec::{packetize_frame, recover_group_shard};
pub use input::{InputEvent, MouseButton};
pub use profile::{Capabilities, Codec, MonitorInfo, Quality, VideoProfile, choose_codec, negotiate_codec};
pub use quic::{LanServer, STREAM_ALPN, connect_lan, stream_transport_config};
pub use rtx::{CompletedFrame, FrameReassembler, FrameSendCache, LossStats};
