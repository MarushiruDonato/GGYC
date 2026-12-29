//! 视频帧分片与前向纠错（FEC）。
//!
//! 两种冗余，每帧用哪种由 [`FecPlan`] 决定，写在每个包的头里：
//! - 分组异或：每组一个冗余包，一组只能补一个缺的包。所有版本都认识。
//! - 整帧冗余（纠删码，见 `erasure`）：冗余包覆盖整帧，收到几个就能补几个，不管缺在哪里。
//!   同样的流量能补回的丢包多得多，要控制端声明 [`crate::Capabilities::whole_frame_fec`] 才能用。

use bytes::Bytes;

use crate::{
    datagram::{VideoFec, VideoShard},
    erasure,
    profile::Codec,
};

pub const KEYFRAME_FEC_GROUP: usize = 8;
pub const INTERFRAME_FEC_GROUP: usize = 16;

/// 一帧的冗余怎么配。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecPlan {
    /// 每这么多个数据包配一个冗余包
    pub group_size: u8,
    pub whole_frame: bool,
}

impl FecPlan {
    /// 默认的冗余量。
    pub fn standard(is_keyframe: bool, whole_frame: bool) -> Self {
        let group_size = if is_keyframe { KEYFRAME_FEC_GROUP } else { INTERFRAME_FEC_GROUP };
        Self { group_size: group_size as u8, whole_frame }
    }
}

/// 把编码帧切分为多个 `VideoShard`，按默认冗余量为每组生成一个异或 `VideoFec`。
pub fn packetize_frame(
    frame_id: u32,
    capture_ts_us: u64,
    codec: Codec,
    is_keyframe: bool,
    payload: &[u8],
    max_payload_bytes: usize,
    seq: &mut u32,
) -> anyhow::Result<(Vec<VideoShard>, Vec<VideoFec>)> {
    let plan = FecPlan::standard(is_keyframe, false);
    packetize_bytes(frame_id, capture_ts_us, codec, is_keyframe, Bytes::copy_from_slice(payload), max_payload_bytes, plan, seq)
}

/// 保留编码器已有的 Bytes 存储，按切片共享给重传缓存。分片过多时不消耗发送序号。
#[allow(clippy::too_many_arguments)]
pub fn packetize_bytes(
    frame_id: u32,
    capture_ts_us: u64,
    codec: Codec,
    is_keyframe: bool,
    payload: Bytes,
    max_payload_bytes: usize,
    plan: FecPlan,
    seq: &mut u32,
) -> anyhow::Result<(Vec<VideoShard>, Vec<VideoFec>)> {
    let chunk_size = max_payload_bytes.min(usize::from(u16::MAX));
    anyhow::ensure!(chunk_size >= 64, "视频分片上限过小: {chunk_size}");
    let count = payload.len().div_ceil(chunk_size).max(1);
    anyhow::ensure!(count <= crate::rtx::MAX_SHARDS_PER_FRAME,
        "视频帧过大，{} 字节需要 {count} 个分片", payload.len());
    let shard_count = count as u16;
    let group_size = usize::from(plan.group_size.max(1));
    let fec_count = count.div_ceil(group_size) as u16;
    let fec_group_u8 = group_size as u8;

    let mut shards = Vec::with_capacity(count);
    for idx in 0..count {
        let start = idx * chunk_size;
        let s = *seq;
        *seq = seq.wrapping_add(1);
        shards.push(VideoShard {
            is_keyframe,
            is_retransmit: false,
            codec,
            whole_frame_fec: plan.whole_frame,
            fec_group_size: fec_group_u8,
            frame_id,
            capture_ts_us,
            shard_idx: idx as u16,
            shard_count,
            fec_count,
            seq: s,
            payload: payload.slice(start..(start + chunk_size).min(payload.len())),
        });
    }

    let mut fecs = Vec::with_capacity(fec_count as usize);
    let blocks = erasure::block_count(count, usize::from(fec_count));
    for (group_idx, group) in shards.chunks(group_size).enumerate() {
        let (coded, coded_payload_len) = if plan.whole_frame {
            // 第一片总是最长的
            let block = shards.iter().skip(group_idx % blocks).step_by(blocks).map(|s| &s.payload[..]);
            erasure::encode(block, group_idx / blocks, shards[0].payload.len())
        } else {
            xor_group(group)
        };
        let s = *seq;
        *seq = seq.wrapping_add(1);
        fecs.push(VideoFec {
            is_keyframe,
            codec,
            whole_frame_fec: plan.whole_frame,
            fec_group_size: fec_group_u8,
            frame_id,
            capture_ts_us,
            group_idx: group_idx as u16,
            shard_count,
            fec_count,
            coded_payload_len,
            seq: s,
            payload: Bytes::from(coded),
        });
    }

    Ok((shards, fecs))
}

fn xor_group(group: &[VideoShard]) -> (Vec<u8>, u16) {
    let max_len = group.iter().map(|c| c.payload.len()).max().unwrap_or(0);
    let mut xor_buf = vec![0u8; max_len];
    let mut xor_len = 0u16;
    for shard in group {
        let chunk = &shard.payload;
        xor_len ^= chunk.len() as u16;
        for (dst, &src) in xor_buf.iter_mut().zip(chunk.iter()) {
            *dst ^= src;
        }
    }
    (xor_buf, xor_len)
}

/// 分组异或：当同一 FEC 组内恰好缺少 1 片且已收到对应 `VideoFec` 时，无损恢复缺失的 `VideoShard`。
pub(crate) fn recover_group_shard(
    group_shards: &[Option<&VideoShard>],
    fec: &VideoFec,
    missing_shard_idx: u16,
) -> Option<VideoShard> {
    let missing_count = group_shards.iter().filter(|s| s.is_none()).count();
    if missing_count != 1 {
        return None;
    }

    let mut recovered_len = fec.coded_payload_len;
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
        whole_frame_fec: false,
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
    use crate::datagram::FLAG_WHOLE_FRAME_FEC;

    #[test]
    fn recovers_any_single_missing_shard_including_short_tail() {
        // 长度刻意不对齐分片上限，测试最后一包变长恢复
        let frame_data: Vec<u8> = (0..10_503u32).map(|i| ((i * 37 + 11) % 251) as u8).collect();
        let mut seq = 1u32;
        let (shards, fecs) =
            packetize_frame(7, 999, Codec::H264, true, &frame_data, 1000, &mut seq).unwrap();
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

    #[test]
    fn rejects_frames_larger_than_receiver_before_consuming_seq() {
        let mut seq = 17;
        let bytes = Bytes::from(vec![0; 8192 * 64 + 1]);
        assert!(packetize_bytes(1, 0, Codec::Hevc, true, bytes, 64, FecPlan::standard(true, false), &mut seq).is_err());
        assert_eq!(seq, 17);
    }

    /// 只有整帧冗余的包带新标志位，默认的包和旧版一样。
    #[test]
    fn whole_frame_flag_is_only_set_when_asked() {
        let flags = |shards: &[VideoShard], fecs: &[VideoFec]| -> Vec<u8> {
            let shards = shards.iter().map(|s| s.encode().unwrap()[1]);
            shards.chain(fecs.iter().map(|f| f.encode()[1])).map(|f| f & FLAG_WHOLE_FRAME_FEC).collect()
        };
        let data = Bytes::from(vec![7u8; 3000]);
        for is_keyframe in [false, true] {
            let mut seq = 1u32;
            let (s, f) = packetize_frame(1, 0, Codec::H264, is_keyframe, &data, 1000, &mut seq).unwrap();
            assert!(flags(&s, &f).iter().all(|&f| f == 0));
            let plan = FecPlan::standard(is_keyframe, true);
            let (s, f) =
                packetize_bytes(1, 0, Codec::H264, is_keyframe, data.clone(), 1000, plan, &mut seq).unwrap();
            assert!(flags(&s, &f).iter().all(|&f| f == FLAG_WHOLE_FRAME_FEC));
        }
    }

}
