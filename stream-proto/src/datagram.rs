//! 不可靠 QUIC 数据报上的紧凑大端二进制协议。

use anyhow::{Result, bail};
use bytes::{BufMut, Bytes, BytesMut};

use crate::profile::Codec;

pub const VIDEO_HEADER_LEN: usize = 28;
pub const FLAG_KEYFRAME: u8 = 0x01;
pub const FLAG_RETRANSMIT: u8 = 0x02;
/// 这一帧的冗余包覆盖整帧，而不是分组异或。只发给声明了 `Capabilities::whole_frame_fec` 的控制端。
pub const FLAG_WHOLE_FRAME_FEC: u8 = 0x04;

const KIND_VIDEO_SHARD: u8 = 0x01;
const KIND_VIDEO_FEC: u8 = 0x02;
const KIND_VIDEO_NACK: u8 = 0x03;
const KIND_CLOCK_PING: u8 = 0x04;
const KIND_CLOCK_PONG: u8 = 0x05;
const KIND_AUDIO: u8 = 0x06;
const AUDIO_HEADER_LEN: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoShard {
    pub is_keyframe: bool,
    pub is_retransmit: bool,
    pub codec: Codec,
    /// 冗余包覆盖整帧（见 [`crate::fec`]）
    pub whole_frame_fec: bool,
    pub fec_group_size: u8,
    pub frame_id: u32,
    pub capture_ts_us: u64,
    pub shard_idx: u16,
    pub shard_count: u16,
    pub fec_count: u16,
    pub seq: u32,
    pub payload: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFec {
    pub is_keyframe: bool,
    pub codec: Codec,
    /// 冗余包覆盖整帧（见 [`crate::fec`]）
    pub whole_frame_fec: bool,
    pub fec_group_size: u8,
    pub frame_id: u32,
    pub capture_ts_us: u64,
    pub group_idx: u16,
    pub shard_count: u16,
    pub fec_count: u16,
    /// 所覆盖的数据分片 `payload.len() as u16` 按同样方式编码的值，用于精确恢复变长末片。
    pub coded_payload_len: u16,
    pub seq: u32,
    pub payload: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoNack {
    pub frame_id: u32,
    pub missing_shards: Vec<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockPing {
    pub seq: u64,
    pub client_tx_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockPong {
    pub seq: u64,
    pub client_tx_us: u64,
    pub host_rx_us: u64,
    pub host_tx_us: u64,
}

/// 一个 Opus 音频帧（48 kHz 立体声，10 ms）。不请求补发：来回一趟多半就晚了，由主机在丢包时重复发。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    /// 连续递增的帧序号，接收端据此发现丢包
    pub seq: u32,
    pub payload: Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Datagram {
    VideoShard(VideoShard),
    VideoFec(VideoFec),
    VideoNack(VideoNack),
    ClockPing(ClockPing),
    ClockPong(ClockPong),
    Audio(AudioPacket),
}

impl AudioPacket {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(AUDIO_HEADER_LEN + self.payload.len());
        buf.put_u8(KIND_AUDIO);
        buf.put_u32(self.seq);
        buf.extend_from_slice(&self.payload);
        buf.freeze()
    }
}

impl VideoShard {
    pub fn encode(&self) -> Result<Bytes> {
        let payload_len = u16::try_from(self.payload.len())?;
        let mut buf = BytesMut::with_capacity(VIDEO_HEADER_LEN + self.payload.len());
        let mut flags = 0u8;
        if self.is_keyframe {
            flags |= FLAG_KEYFRAME;
        }
        if self.is_retransmit {
            flags |= FLAG_RETRANSMIT;
        }
        if self.whole_frame_fec {
            flags |= FLAG_WHOLE_FRAME_FEC;
        }
        buf.put_u8(KIND_VIDEO_SHARD);
        buf.put_u8(flags);
        buf.put_u8(self.codec as u8);
        buf.put_u8(self.fec_group_size);
        buf.put_u32(self.frame_id);
        buf.put_u64(self.capture_ts_us);
        buf.put_u16(self.shard_idx);
        buf.put_u16(self.shard_count);
        buf.put_u16(self.fec_count);
        buf.put_u16(payload_len);
        buf.put_u32(self.seq);
        buf.extend_from_slice(&self.payload);
        Ok(buf.freeze())
    }
}

impl VideoFec {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(VIDEO_HEADER_LEN + self.payload.len());
        let mut flags = if self.is_keyframe { FLAG_KEYFRAME } else { 0 };
        if self.whole_frame_fec {
            flags |= FLAG_WHOLE_FRAME_FEC;
        }
        buf.put_u8(KIND_VIDEO_FEC);
        buf.put_u8(flags);
        buf.put_u8(self.codec as u8);
        buf.put_u8(self.fec_group_size);
        buf.put_u32(self.frame_id);
        buf.put_u64(self.capture_ts_us);
        buf.put_u16(self.group_idx);
        buf.put_u16(self.shard_count);
        buf.put_u16(self.fec_count);
        buf.put_u16(self.coded_payload_len);
        buf.put_u32(self.seq);
        buf.extend_from_slice(&self.payload);
        buf.freeze()
    }
}

impl VideoNack {
    pub fn encode(&self) -> Bytes {
        let count = self.missing_shards.len().min(u16::MAX as usize);
        let mut buf = BytesMut::with_capacity(7 + count * 2);
        buf.put_u8(KIND_VIDEO_NACK);
        buf.put_u32(self.frame_id);
        buf.put_u16(count as u16);
        for &idx in self.missing_shards.iter().take(count) {
            buf.put_u16(idx);
        }
        buf.freeze()
    }
}

impl ClockPing {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(17);
        buf.put_u8(KIND_CLOCK_PING);
        buf.put_u64(self.seq);
        buf.put_u64(self.client_tx_us);
        buf.freeze()
    }
}

impl ClockPong {
    pub fn encode(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(33);
        buf.put_u8(KIND_CLOCK_PONG);
        buf.put_u64(self.seq);
        buf.put_u64(self.client_tx_us);
        buf.put_u64(self.host_rx_us);
        buf.put_u64(self.host_tx_us);
        buf.freeze()
    }
}

impl Datagram {
    pub fn decode(data: &[u8]) -> Result<Self> {
        Self::decode_bytes(Bytes::copy_from_slice(data))
    }

    /// QUIC 已返回 Bytes，正文直接切片，不为每个包再分配、复制一次。
    pub fn decode_bytes(data: Bytes) -> Result<Self> {
        let Some(&kind) = data.first() else {
            bail!("空数据报");
        };
        match kind {
            KIND_VIDEO_SHARD | KIND_VIDEO_FEC => {
                if data.len() < VIDEO_HEADER_LEN {
                    bail!("视频数据报过短: {} 字节", data.len());
                }
                let flags = data[1];
                let codec = Codec::from_u8(data[2])
                    .ok_or_else(|| anyhow::anyhow!("未知编解码器 ID: {}", data[2]))?;
                let fec_group_size = data[3];
                let frame_id = u32::from_be_bytes(data[4..8].try_into().unwrap());
                let capture_ts_us = u64::from_be_bytes(data[8..16].try_into().unwrap());
                let idx = u16::from_be_bytes(data[16..18].try_into().unwrap());
                let shard_count = u16::from_be_bytes(data[18..20].try_into().unwrap());
                let fec_count = u16::from_be_bytes(data[20..22].try_into().unwrap());
                let payload_len_field = u16::from_be_bytes(data[22..24].try_into().unwrap());
                let seq = u32::from_be_bytes(data[24..28].try_into().unwrap());
                let body = &data[VIDEO_HEADER_LEN..];

                if kind == KIND_VIDEO_SHARD {
                    let plen = payload_len_field as usize;
                    if body.len() != plen {
                        bail!("分片长度不匹配: 头={} 实际={}", plen, body.len());
                    }
                    Ok(Self::VideoShard(VideoShard {
                        is_keyframe: flags & FLAG_KEYFRAME != 0,
                        is_retransmit: flags & FLAG_RETRANSMIT != 0,
                        codec,
                        whole_frame_fec: flags & FLAG_WHOLE_FRAME_FEC != 0,
                        fec_group_size,
                        frame_id,
                        capture_ts_us,
                        shard_idx: idx,
                        shard_count,
                        fec_count,
                        seq,
                        payload: data.slice(VIDEO_HEADER_LEN..),
                    }))
                } else {
                    Ok(Self::VideoFec(VideoFec {
                        is_keyframe: flags & FLAG_KEYFRAME != 0,
                        codec,
                        whole_frame_fec: flags & FLAG_WHOLE_FRAME_FEC != 0,
                        fec_group_size,
                        frame_id,
                        capture_ts_us,
                        group_idx: idx,
                        shard_count,
                        fec_count,
                        coded_payload_len: payload_len_field,
                        seq,
                        payload: data.slice(VIDEO_HEADER_LEN..),
                    }))
                }
            }
            KIND_VIDEO_NACK => {
                if data.len() < 7 {
                    bail!("NACK 数据报过短");
                }
                let frame_id = u32::from_be_bytes(data[1..5].try_into().unwrap());
                let count = u16::from_be_bytes(data[5..7].try_into().unwrap()) as usize;
                if count > crate::rtx::MAX_NACK_INDICES || data.len() != 7 + count * 2 {
                    bail!("NACK 长度不匹配");
                }
                let mut missing_shards = Vec::with_capacity(count);
                for chunk in data[7..].as_chunks::<2>().0 {
                    missing_shards.push(u16::from_be_bytes(*chunk));
                }
                Ok(Self::VideoNack(VideoNack {
                    frame_id,
                    missing_shards,
                }))
            }
            KIND_CLOCK_PING => {
                if data.len() != 17 {
                    bail!("ClockPing 长度错误: {}", data.len());
                }
                Ok(Self::ClockPing(ClockPing {
                    seq: u64::from_be_bytes(data[1..9].try_into().unwrap()),
                    client_tx_us: u64::from_be_bytes(data[9..17].try_into().unwrap()),
                }))
            }
            KIND_CLOCK_PONG => {
                if data.len() != 33 {
                    bail!("ClockPong 长度错误: {}", data.len());
                }
                Ok(Self::ClockPong(ClockPong {
                    seq: u64::from_be_bytes(data[1..9].try_into().unwrap()),
                    client_tx_us: u64::from_be_bytes(data[9..17].try_into().unwrap()),
                    host_rx_us: u64::from_be_bytes(data[17..25].try_into().unwrap()),
                    host_tx_us: u64::from_be_bytes(data[25..33].try_into().unwrap()),
                }))
            }
            KIND_AUDIO => {
                if data.len() <= AUDIO_HEADER_LEN {
                    bail!("音频数据报过短: {} 字节", data.len());
                }
                Ok(Self::Audio(AudioPacket {
                    seq: u32::from_be_bytes(data[1..5].try_into().unwrap()),
                    payload: data.slice(AUDIO_HEADER_LEN..),
                }))
            }
            _ => bail!("未知数据报类型: {kind:#x}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datagram_roundtrips() {
        let shard = VideoShard {
            is_keyframe: true,
            is_retransmit: true,
            codec: Codec::H264,
            whole_frame_fec: true,
            fec_group_size: 8,
            frame_id: 42,
            capture_ts_us: 123_456_789,
            shard_idx: 3,
            shard_count: 10,
            fec_count: 2,
            seq: 999,
            payload: Bytes::from_static(b"hello-nalu"),
        };
        assert_eq!(
            Datagram::decode(&shard.encode().unwrap()).unwrap(),
            Datagram::VideoShard(shard)
        );

        let fec = VideoFec {
            is_keyframe: true,
            codec: Codec::H264,
            whole_frame_fec: true,
            fec_group_size: 8,
            frame_id: 42,
            capture_ts_us: 123_456_789,
            group_idx: 1,
            shard_count: 10,
            fec_count: 2,
            coded_payload_len: 512,
            seq: 1005,
            payload: Bytes::from_static(&[0xaa; 16]),
        };
        assert_eq!(
            Datagram::decode(&fec.encode()).unwrap(),
            Datagram::VideoFec(fec)
        );

        let nack = VideoNack {
            frame_id: 42,
            missing_shards: vec![0, 5, 9],
        };
        assert_eq!(
            Datagram::decode(&nack.encode()).unwrap(),
            Datagram::VideoNack(nack)
        );

        let ping = ClockPing {
            seq: 7,
            client_tx_us: 1000,
        };
        assert_eq!(
            Datagram::decode(&ping.encode()).unwrap(),
            Datagram::ClockPing(ping)
        );

        let pong = ClockPong {
            seq: 7,
            client_tx_us: 1000,
            host_rx_us: 2000,
            host_tx_us: 2010,
        };
        assert_eq!(
            Datagram::decode(&pong.encode()).unwrap(),
            Datagram::ClockPong(pong)
        );

        let audio = AudioPacket {
            seq: 0xDEAD_BEEF,
            payload: Bytes::from_static(&[0x7c; 160]),
        };
        assert_eq!(
            Datagram::decode(&audio.encode()).unwrap(),
            Datagram::Audio(audio)
        );
        // 只有头、没有负载的音频包要拒绝
        assert!(Datagram::decode(&[KIND_AUDIO, 0, 0, 0, 1]).is_err());
    }
}
