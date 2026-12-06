//! 视频帧分片与分组 XOR 前向纠错（FEC）。

use bytes::Bytes;

use crate::{
    datagram::{VideoFec, VideoShard},
    profile::Codec,
};

pub const KEYFRAME_FEC_GROUP: usize = 8;
pub const INTERFRAME_FEC_GROUP: usize = 16;

/// 把编码帧切分为多个 `VideoShard` 并为每组生成一个 XOR `VideoFec`。
pub fn packetize_frame(
    frame_id: u32,
    capture_ts_us: u64,
    codec: Codec,
    is_keyframe: bool,
    payload: &[u8],
    max_payload_bytes: usize,
    seq: &mut u32,
) -> (Vec<VideoShard>, Vec<VideoFec>) {
    // 分片长度与分片数都用 u16 编码，超出会被静默截断成无法解码的包
    let chunk_size = max_payload_bytes.clamp(64, usize::from(u16::MAX));
    let slices: Vec<&[u8]> = if payload.is_empty() {
        vec![&[][..]]
    } else {
        payload.chunks(chunk_size).collect()
    };
    assert!(
        slices.len() <= usize::from(u16::MAX),
        "frame too large to packetize: {} bytes",
        payload.len()
    );

    let shard_count = slices.len() as u16;
    let group_size = if is_keyframe {
        KEYFRAME_FEC_GROUP
    } else {
        INTERFRAME_FEC_GROUP
    };
    let fec_count = slices.len().div_ceil(group_size) as u16;
    let fec_group_u8 = group_size as u8;

    let mut shards = Vec::with_capacity(slices.len());
    for (idx, chunk) in slices.iter().enumerate() {
        let s = *seq;
        *seq = seq.wrapping_add(1);
        shards.push(VideoShard {
            is_keyframe,
            is_retransmit: false,
            codec,
            fec_group_size: fec_group_u8,
            frame_id,
            capture_ts_us,
            shard_idx: idx as u16,
            shard_count,
            fec_count,
            seq: s,
            payload: Bytes::copy_from_slice(chunk),
        });
    }

    let mut fecs = Vec::with_capacity(fec_count as usize);
    for (group_idx, group) in slices.chunks(group_size).enumerate() {
        let max_len = group.iter().map(|c| c.len()).max().unwrap_or(0);
        let mut xor_buf = vec![0u8; max_len];
        let mut xor_len = 0u16;
        for chunk in group {
            xor_len ^= chunk.len() as u16;
            for (dst, &src) in xor_buf.iter_mut().zip(chunk.iter()) {
                *dst ^= src;
            }
        }
        let s = *seq;
        *seq = seq.wrapping_add(1);
        fecs.push(VideoFec {
            is_keyframe,
            codec,
            fec_group_size: fec_group_u8,
            frame_id,
            capture_ts_us,
            group_idx: group_idx as u16,
            shard_count,
            fec_count,
            xor_payload_len: xor_len,
            seq: s,
            payload: Bytes::from(xor_buf),
        });
    }

    (shards, fecs)
}

/// 当同一 FEC 组内恰好缺少 1 片且已收到对应 `VideoFec` 时，无损恢复缺失的 `VideoShard`。
pub fn recover_group_shard(
    group_shards: &[Option<&VideoShard>],
    fec: &VideoFec,
    missing_shard_idx: u16,
) -> Option<VideoShard> {
    let missing_count = group_shards.iter().filter(|s| s.is_none()).count();
    if missing_count != 1 {
        return None;
    }

    let mut recovered_len = fec.xor_payload_len;
    let mut recovered = fec.payload.to_vec();
    for shard in group_shards.iter().flatten() {
        recovered_len ^= shard.payload.len() as u16;
        if shard.payload.len() > recovered.len() {
            return None;
        }
        for (dst, &src) in recovered.iter_mut().zip(shard.payload.iter()) {
            *dst ^= src;
        }
    }

    let recovered_len = recovered_len as usize;
    if recovered_len > recovered.len() {
        return None;
    }
    recovered.truncate(recovered_len);

    Some(VideoShard {
        is_keyframe: fec.is_keyframe,
        is_retransmit: false,
        codec: fec.codec,
        fec_group_size: fec.fec_group_size,
        frame_id: fec.frame_id,
        capture_ts_us: fec.capture_ts_us,
        shard_idx: missing_shard_idx,
        shard_count: fec.shard_count,
        fec_count: fec.fec_count,
        seq: fec.seq,
        payload: Bytes::from(recovered),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovers_any_single_missing_shard_including_short_tail() {
        // 长度刻意不对齐分片上限，测试最后一包变长恢复
        let frame_data: Vec<u8> = (0..10_503u32).map(|i| ((i * 37 + 11) % 251) as u8).collect();
        let mut seq = 1u32;
        let (shards, fecs) =
            packetize_frame(7, 999, Codec::H264, true, &frame_data, 1000, &mut seq);
        assert_eq!(shards.len(), 11);
        assert_eq!(fecs.len(), 2); // 8 + 3

        // 第一组（0..8）测试丢第 3 片
        let group0: Vec<Option<&VideoShard>> = (0..8)
            .map(|i| if i == 3 { None } else { Some(&shards[i]) })
            .collect();
        let rec0 = recover_group_shard(&group0, &fecs[0], 3).unwrap();
        assert_eq!(rec0.payload, shards[3].payload);

        // 第二组（8..11）测试丢最后一片（短尾包，503 字节）
        let group1: Vec<Option<&VideoShard>> = (8..11)
            .map(|i| if i == 10 { None } else { Some(&shards[i]) })
            .collect();
        let rec1 = recover_group_shard(&group1, &fecs[1], 10).unwrap();
        assert_eq!(rec1.payload, shards[10].payload);
    }
}
