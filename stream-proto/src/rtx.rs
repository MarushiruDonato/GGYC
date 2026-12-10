//! 发送端重传缓存与接收端按需重组 / NACK / FEC 恢复状态机。

use std::{
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};

use crate::{
    datagram::{VideoFec, VideoNack, VideoShard},
    fec::recover_group_shard,
    profile::Codec,
};

/// 主机留着已发帧的分片供补发。要盖住控制端等关键帧的耐心（[`KEYFRAME_PATIENCE`]）。
const MAX_SEND_CACHE_FRAMES: usize = 150;
const MAX_SEND_CACHE_AGE: Duration = Duration::from_millis(2000);
/// 每个分片最多请求补发的次数。普通帧等不了这么多轮就过期了，主要是给关键帧用的。
const MAX_SHARD_RETRIES: u8 = 6;
/// 正在等关键帧时，对一个没收齐的关键帧最多等这么久（期间不断请求补发缺的分片）。
///
/// 等关键帧的时候本来就没有别的画面可以显示，放弃它只能再要一个同样大的，
/// 线路不好时会一直收不齐（公网实测：4K 关键帧每个丢 6%，按 45 毫秒就放弃，画面卡死）。
pub const KEYFRAME_PATIENCE: Duration = Duration::from_millis(1500);
/// 一个普通帧从第一个包到收齐最多等这么久，超过就放弃（哪怕包还在陆续到）。
///
/// 主机是限速发包的，一个大帧要几十到一两百毫秒才发得完。判断"这一帧丢了"要看它多久没有新包到，
/// 而不是看它开始了多久：公网实测画面剧烈变化时一包没丢，却因为大帧 45 毫秒内发不完被当成丢帧，
/// 反复要关键帧，造成卡顿。
const MAX_INCOMPLETE_AGE: Duration = Duration::from_millis(400);
/// 单帧分片数上限（4K 高清 IDR 约 1500 片，按最小 256 B 分片也够用）。超过的包直接丢弃。
pub const MAX_SHARDS_PER_FRAME: usize = 8192;
/// 同时在重组中的帧数上限，超出时丢弃最旧的帧。
const MAX_PENDING_FRAMES: usize = 160;
/// 只接受距最近已交付帧不超过这么多帧号的包，防止异常帧号把会话卡死。
const MAX_FRAME_ID_AHEAD: u32 = 1024;
/// 单个 NACK 最多携带的分片序号数（7 + 2×480 = 967 B，保证装得进一个 datagram）。
pub const MAX_NACK_INDICES: usize = 480;
/// 序号跳跃超过该值视为断流后重新对齐，不计入丢包。
const SEQ_RESYNC_GAP: i32 = 10_000;

#[derive(Debug, Clone)]
struct CachedShard {
    shard: VideoShard,
    retries: u8,
}

#[derive(Debug)]
struct CachedFrame {
    created: Instant,
    shards: Vec<CachedShard>,
}

/// 主机端帧分片缓存：用于响应控制端的 `VideoNack`。
#[derive(Debug, Default)]
pub struct FrameSendCache {
    frames: BTreeMap<u32, CachedFrame>,
}

impl FrameSendCache {
    pub fn insert(&mut self, frame_id: u32, shards: Vec<VideoShard>, now: Instant) {
        self.frames.insert(
            frame_id,
            CachedFrame {
                created: now,
                shards: shards
                    .into_iter()
                    .map(|shard| CachedShard { shard, retries: 0 })
                    .collect(),
            },
        );
        while self.frames.len() > MAX_SEND_CACHE_FRAMES {
            let oldest = *self.frames.keys().next().unwrap();
            self.frames.remove(&oldest);
        }
        self.frames
            .retain(|_, f| now.saturating_duration_since(f.created) <= MAX_SEND_CACHE_AGE);
    }

    pub fn handle_nack(&mut self, nack: &VideoNack) -> Vec<VideoShard> {
        let Some(frame) = self.frames.get_mut(&nack.frame_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &idx in &nack.missing_shards {
            if let Some(entry) = frame.shards.get_mut(idx as usize)
                && entry.retries < MAX_SHARD_RETRIES
            {
                entry.retries += 1;
                let mut dup = entry.shard.clone();
                dup.is_retransmit = true;
                out.push(dup);
            }
        }
        out
    }

    pub fn clear(&mut self) {
        self.frames.clear();
    }
}

#[derive(Debug, Clone)]
pub struct CompletedFrame {
    pub frame_id: u32,
    pub capture_ts_us: u64,
    pub codec: Codec,
    pub is_keyframe: bool,
    pub payload: Bytes,
    pub first_packet_at: Instant,
    pub completed_at: Instant,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LossStats {
    pub net_loss_pct: Option<f64>,
    pub final_loss_pct: Option<f64>,
    /// 控制端自己卡住过的次数（两次推进状态机隔了 [`SELF_STALL`] 以上），累计值
    pub self_stalls: u64,
    pub packets_received: u64,
    pub packets_lost_raw: u64,
    pub packets_recovered_fec: u64,
    pub packets_recovered_rtx: u64,
    /// 请求补发、但原包其实已经到了的次数（顺序被打乱造成的误判）
    pub packets_rtx_unneeded: u64,
    pub frames_delivered: u64,
    pub frames_dropped: u64,
    /// 丢帧后、等到关键帧之前被跳过（不送解码）的完整帧数
    pub frames_skipped: u64,
}

/// 发现一个分片缺了之后，先等这么久再请求补发。
///
/// 网络会把包的先后顺序打乱：后发的先到，看上去像前面那个丢了，其实一两毫秒后它自己就到了。
/// 公网实测（4K 90 帧）：一个包都没真丢，控制端却请求补发了 19 万个包，主机多发了三成流量，全是白发。
pub const REORDER_WAIT: Duration = Duration::from_millis(3);

struct PendingShardSlot {
    shard: Option<VideoShard>,
    nack_count: u8,
    last_nack: Option<Instant>,
    /// 第一次发现这一片缺了（后面的片已经到了）的时间
    gap_since: Option<Instant>,
}

struct PendingFrame {
    frame_id: u32,
    capture_ts_us: u64,
    codec: Codec,
    is_keyframe: bool,
    fec_group_size: usize,
    shard_count: usize,
    first_seen: Instant,
    /// 最近一次收到这一帧的新分片或 FEC 的时间
    last_progress: Instant,
    slots: Vec<PendingShardSlot>,
    fecs: Vec<Option<VideoFec>>,
    received_shards: usize,
    highest_shard_seen: usize,
    highest_fec_group_end: usize,
}

impl PendingFrame {
    #[allow(clippy::too_many_arguments)]
    fn new(
        frame_id: u32,
        capture_ts_us: u64,
        codec: Codec,
        is_keyframe: bool,
        fec_group_size: usize,
        shard_count: usize,
        fec_count: usize,
        now: Instant,
    ) -> Self {
        let slots = (0..shard_count)
            .map(|_| PendingShardSlot {
                shard: None,
                nack_count: 0,
                last_nack: None,
                gap_since: None,
            })
            .collect();
        let fecs = vec![None; fec_count];
        Self {
            frame_id,
            capture_ts_us,
            codec,
            is_keyframe,
            fec_group_size: fec_group_size.max(1),
            shard_count,
            first_seen: now,
            last_progress: now,
            slots,
            fecs,
            received_shards: 0,
            highest_shard_seen: 0,
            highest_fec_group_end: 0,
        }
    }

    fn is_complete(&self) -> bool {
        self.received_shards == self.shard_count
    }

    /// 同一帧的所有包必须给出一致的分片布局，否则视为异常包丢弃。
    fn layout_matches(&self, shard_count: usize, fec_group_size: usize, fec_count: usize) -> bool {
        self.shard_count == shard_count
            && self.fec_group_size == fec_group_size.max(1)
            && self.fecs.len() == fec_count
    }

    fn try_recover_group(&mut self, group_idx: usize) -> usize {
        let Some(Some(fec)) = self.fecs.get(group_idx) else {
            return 0;
        };
        let start = group_idx * self.fec_group_size;
        let end = (start + self.fec_group_size).min(self.shard_count);
        if start >= end {
            return 0;
        }
        let mut missing_local = None;
        let mut missing_count = 0usize;
        for i in start..end {
            if self.slots[i].shard.is_none() {
                missing_local = Some(i);
                missing_count += 1;
                if missing_count > 1 {
                    return 0;
                }
            }
        }
        let Some(missing_idx) = missing_local else {
            return 0;
        };
        let refs: Vec<Option<&VideoShard>> = (start..end)
            .map(|i| self.slots[i].shard.as_ref())
            .collect();
        if let Some(recovered) = recover_group_shard(&refs, fec, missing_idx as u16) {
            self.slots[missing_idx].shard = Some(recovered);
            self.received_shards += 1;
            return 1;
        }
        0
    }

    fn collect_nacks(&mut self, now: Instant, cooldown: Duration, force_up_to_end: bool) -> Vec<VideoNack> {
        let frontier = if force_up_to_end {
            self.shard_count
        } else {
            (self.highest_shard_seen + 1)
                .max(self.highest_fec_group_end)
                .min(self.shard_count)
        };
        // 主机先发完整帧的分片再发 FEC：组内只缺 1 片且该组 FEC 还没到时，先等 FEC 恢复，
        // 不立刻 NACK。已有更新帧到达、帧已等待超过一个冷却期、或后面组的 FEC 已到（本组 FEC 丢了）时不再等。
        let fec_wait_over =
            force_up_to_end || now.saturating_duration_since(self.first_seen) >= cooldown;
        let gs = self.fec_group_size;
        let mut missing = Vec::new();
        for idx in 0..frontier {
            if self.slots[idx].shard.is_some() || self.slots[idx].nack_count >= MAX_SHARD_RETRIES {
                continue;
            }
            let group = idx / gs;
            if !fec_wait_over && self.fecs.get(group).is_some_and(Option::is_none) {
                let start = group * gs;
                let end = (start + gs).min(self.shard_count);
                let later_fec_seen = self.highest_fec_group_end > end;
                // 只数已越过接收前沿的缺口（前沿之后的片可能还在路上）
                let missing_in_group = (start..end.min(frontier))
                    .filter(|&i| self.slots[i].shard.is_none())
                    .count();
                if missing_in_group == 1 && !later_fec_seen {
                    continue;
                }
            }
            let slot = &mut self.slots[idx];
            // 刚发现缺口：可能只是到得晚，先等一小会儿
            let gap_since = *slot.gap_since.get_or_insert(now);
            if now.saturating_duration_since(gap_since) < REORDER_WAIT {
                continue;
            }
            let ready = match slot.last_nack {
                None => true,
                Some(t) => now.saturating_duration_since(t) >= cooldown,
            };
            if ready {
                slot.nack_count += 1;
                slot.last_nack = Some(now);
                missing.push(idx as u16);
            }
        }
        missing
            .chunks(MAX_NACK_INDICES)
            .map(|chunk| VideoNack {
                frame_id: self.frame_id,
                missing_shards: chunk.to_vec(),
            })
            .collect()
    }

    fn assemble(self) -> CompletedFrame {
        let total_len: usize = self
            .slots
            .iter()
            .filter_map(|s| s.shard.as_ref())
            .map(|s| s.payload.len())
            .sum();
        let mut buf = BytesMut::with_capacity(total_len);
        for slot in self.slots {
            if let Some(shard) = slot.shard {
                buf.extend_from_slice(&shard.payload);
            }
        }
        CompletedFrame {
            frame_id: self.frame_id,
            capture_ts_us: self.capture_ts_us,
            codec: self.codec,
            is_keyframe: self.is_keyframe,
            payload: buf.freeze(),
            first_packet_at: self.first_seen,
            completed_at: Instant::now(),
        }
    }
}

/// 控制端接收重组器：支持 0 RTT FEC 恢复、NACK 按需重传与超时丢弃/关键帧请求。
///
/// 解码依赖保护：一旦有帧丢失（超时、整帧丢失、缓存溢出），在下一个关键帧到达前，
/// 之后收齐的非关键帧都不交付（计入 `frames_skipped`），避免解码器拿残缺参考帧花屏。
/// 会话刚开始时同样先等关键帧。
pub struct FrameReassembler {
    pending: BTreeMap<u32, PendingFrame>,
    last_delivered_frame: Option<u32>,
    jitter_timeout: Duration,
    nack_cooldown: Duration,
    need_keyframe: bool,
    awaiting_keyframe_since: Option<Instant>,

    // 网络统计（以连续发送序号 seq 衡量原始丢包）
    max_seq_seen: Option<u32>,
    packets_received: u64,
    packets_lost_raw: u64,
    packets_recovered_fec: u64,
    packets_recovered_rtx: u64,
    packets_rtx_unneeded: u64,
    frames_delivered: u64,
    frames_dropped: u64,
    frames_skipped: u64,
    window: VecDeque<(Instant, u64, i64, u64)>, // (ts, recv, raw_lost(迟到包为 -1), unrecovered)
    /// 上一次推进状态机的时刻，用来发现控制端自己卡住过（见 [`SELF_STALL`]）
    last_tick_at: Option<Instant>,
    self_stalls: u64,
}

/// 两次推进状态机隔了这么久，说明控制端自己卡住过（线程被占住、系统调度），没在收包。
/// 这时没收到的包可能还躺在接收缓冲里，这一轮先不按“很久没收到新包”放弃帧，等把缓冲里的包读完。
///
/// 2026-12-10 公网实测：网络丢包 0，补发后丢包却有 2.3%，还请求了关键帧，也没有任何补发。
/// 是控制端卡了 30 ms 以上，恢复后先跑了超时检查，把后半截还在缓冲里的帧当成超时丢掉了。
/// 正常每 10 ms 检查一次（Windows 定时器精度约 16 ms），超过 25 ms 就是卡过。
const SELF_STALL: Duration = Duration::from_millis(25);

impl FrameReassembler {
    pub fn new(jitter_timeout: Duration) -> Self {
        Self {
            pending: BTreeMap::new(),
            last_delivered_frame: None,
            jitter_timeout,
            nack_cooldown: Duration::from_millis(6),
            need_keyframe: false,
            awaiting_keyframe_since: Some(Instant::now()),
            max_seq_seen: None,
            packets_received: 0,
            packets_lost_raw: 0,
            packets_recovered_fec: 0,
            packets_recovered_rtx: 0,
            packets_rtx_unneeded: 0,
            frames_delivered: 0,
            frames_dropped: 0,
            frames_skipped: 0,
            window: VecDeque::new(),
            last_tick_at: None,
            self_stalls: 0,
        }
    }

    /// 正在等关键帧时返回开始等待的时刻（用于控制端判断是否需要重发关键帧请求）。
    pub fn awaiting_keyframe_since(&self) -> Option<Instant> {
        self.awaiting_keyframe_since
    }

    /// 外部（例如解码端丢帧）要求重新同步：之后的非关键帧不再交付，并请求关键帧。
    pub fn force_resync(&mut self, now: Instant) {
        self.mark_damaged(now);
    }

    fn mark_damaged(&mut self, now: Instant) {
        self.need_keyframe = true;
        if self.awaiting_keyframe_since.is_none() {
            self.awaiting_keyframe_since = Some(now);
        }
    }

    fn accepts_frame_id(&self, frame_id: u32) -> bool {
        if let Some(last) = self.last_delivered_frame {
            return frame_id > last && frame_id - last <= MAX_FRAME_ID_AHEAD;
        }
        match self.pending.keys().next() {
            Some(&first) => frame_id.abs_diff(first) <= MAX_FRAME_ID_AHEAD,
            None => true,
        }
    }

    /// 超出同时重组帧数上限时，丢弃最旧的帧。
    fn enforce_pending_cap(&mut self, now: Instant) {
        while self.pending.len() > MAX_PENDING_FRAMES {
            let Some((id, old)) = self.pending.pop_first() else {
                break;
            };
            let missing = old.shard_count.saturating_sub(old.received_shards) as u64;
            self.frames_dropped += 1;
            self.window.push_back((now, 0, 0, missing));
            self.last_delivered_frame = Some(id);
            self.mark_damaged(now);
        }
    }

    pub fn set_jitter_timeout(&mut self, timeout: Duration) {
        self.jitter_timeout = timeout;
    }

    pub fn set_rtt(&mut self, rtt: Duration) {
        self.nack_cooldown = rtt.max(Duration::from_millis(6)).min(Duration::from_millis(40));
    }

    fn record_primary_seq(&mut self, seq: u32, now: Instant) {
        self.packets_received += 1;
        let mut lost = 0i64;
        match self.max_seq_seen {
            None => self.max_seq_seen = Some(seq),
            Some(prev) => {
                let diff = seq.wrapping_sub(prev) as i32;
                if diff >= 1 {
                    if diff < SEQ_RESYNC_GAP {
                        lost = i64::from(diff - 1);
                        self.packets_lost_raw += lost as u64;
                    }
                    // 大跳跃（长时间断流后恢复）：直接重新对齐，不计丢包
                    self.max_seq_seen = Some(seq);
                } else if diff < 0 && diff > -SEQ_RESYNC_GAP && self.packets_lost_raw > 0 {
                    // 乱序迟到的包：之前已被算作丢失，这里扣回
                    self.packets_lost_raw -= 1;
                    lost = -1;
                }
            }
        }
        self.window.push_back((now, 1, lost, 0));
        self.prune_window(now);
    }

    fn prune_window(&mut self, now: Instant) {
        while let Some((t, _, _, _)) = self.window.front() {
            if now.saturating_duration_since(*t) > Duration::from_secs(3) {
                self.window.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn push_shard(
        &mut self,
        shard: VideoShard,
        now: Instant,
    ) -> (Vec<CompletedFrame>, Vec<VideoNack>) {
        if !shard.is_retransmit {
            self.record_primary_seq(shard.seq, now);
        }
        if !self.accepts_frame_id(shard.frame_id) {
            return (Vec::new(), Vec::new());
        }
        let shard_count = shard.shard_count as usize;
        let shard_idx = shard.shard_idx as usize;
        let fec_group_size = shard.fec_group_size as usize;
        let fec_count = shard.fec_count as usize;
        if shard_count == 0 || shard_count > MAX_SHARDS_PER_FRAME || shard_idx >= shard_count {
            return (Vec::new(), Vec::new());
        }

        let is_new = !self.pending.contains_key(&shard.frame_id);
        let frame = self.pending.entry(shard.frame_id).or_insert_with(|| {
            PendingFrame::new(
                shard.frame_id,
                shard.capture_ts_us,
                shard.codec,
                shard.is_keyframe,
                fec_group_size,
                shard_count,
                fec_count,
                now,
            )
        });
        if !frame.layout_matches(shard_count, fec_group_size, fec_count) {
            return (Vec::new(), Vec::new());
        }

        let slot = &mut frame.slots[shard_idx];
        if slot.shard.is_some() && shard.is_retransmit {
            // 补发的包到了，但原来那个包其实已经到了：这次补发是白要的
            self.packets_rtx_unneeded += 1;
        }
        if slot.shard.is_none() {
            if shard.is_retransmit {
                self.packets_recovered_rtx += 1;
            }
            slot.shard = Some(shard);
            frame.received_shards += 1;
            frame.last_progress = now;
            if shard_idx > frame.highest_shard_seen {
                frame.highest_shard_seen = shard_idx;
            }
            let group_idx = shard_idx / frame.fec_group_size;
            let rec = frame.try_recover_group(group_idx);
            self.packets_recovered_fec += rec as u64;
        }
        if is_new {
            self.enforce_pending_cap(now);
        }

        self.tick(now)
    }

    pub fn push_fec(&mut self, fec: VideoFec, now: Instant) -> (Vec<CompletedFrame>, Vec<VideoNack>) {
        self.record_primary_seq(fec.seq, now);
        if !self.accepts_frame_id(fec.frame_id) {
            return (Vec::new(), Vec::new());
        }
        let shard_count = fec.shard_count as usize;
        let group_idx = fec.group_idx as usize;
        let fec_count = fec.fec_count as usize;
        let fec_group_size = fec.fec_group_size as usize;
        if shard_count == 0 || shard_count > MAX_SHARDS_PER_FRAME || group_idx >= fec_count {
            return (Vec::new(), Vec::new());
        }

        let is_new = !self.pending.contains_key(&fec.frame_id);
        let frame = self.pending.entry(fec.frame_id).or_insert_with(|| {
            PendingFrame::new(
                fec.frame_id,
                fec.capture_ts_us,
                fec.codec,
                fec.is_keyframe,
                fec_group_size,
                shard_count,
                fec_count,
                now,
            )
        });
        if !frame.layout_matches(shard_count, fec_group_size, fec_count) {
            return (Vec::new(), Vec::new());
        }

        if frame.fecs.get(group_idx).is_some_and(Option::is_none) {
            let group_end = ((group_idx + 1) * frame.fec_group_size).min(frame.shard_count);
            frame.highest_fec_group_end = frame.highest_fec_group_end.max(group_end);
            frame.fecs[group_idx] = Some(fec);
            frame.last_progress = now;
            let rec = frame.try_recover_group(group_idx);
            self.packets_recovered_fec += rec as u64;
        }
        if is_new {
            self.enforce_pending_cap(now);
        }

        self.tick(now)
    }

    /// 推进状态机：返回可立即解码的完整帧与待发送的 NACK。
    pub fn tick(&mut self, now: Instant) -> (Vec<CompletedFrame>, Vec<VideoNack>) {
        let mut delivered = Vec::new();
        let mut nacks = Vec::new();
        let self_stalled = self
            .last_tick_at
            .is_some_and(|t| now.saturating_duration_since(t) >= SELF_STALL);
        self.last_tick_at = Some(now);
        if self_stalled {
            self.self_stalls += 1;
        }

        // 若更新的关键帧已收齐，直接跳过它之前未完成的旧帧
        let newest_complete_keyframe = self
            .pending
            .iter()
            .rev()
            .find(|(_, f)| f.is_keyframe && f.is_complete())
            .map(|(&id, _)| id);
        if let Some(kf_id) = newest_complete_keyframe {
            let stale: Vec<u32> = self.pending.keys().copied().filter(|&id| id < kf_id).collect();
            for id in stale {
                if let Some(old) = self.pending.remove(&id) {
                    let missing = old.shard_count.saturating_sub(old.received_shards) as u64;
                    if missing > 0 {
                        self.frames_dropped += 1;
                        self.window.push_back((now, 0, 0, missing));
                    }
                }
            }
        }

        // 先按顺序交付队头已收齐的帧，以及已超时的陈旧残缺帧清理
        loop {
            let Some(&head_id) = self.pending.keys().next() else {
                break;
            };
            let head = &self.pending[&head_id];
            let head_age = now.saturating_duration_since(head.first_seen);
            // 帧号不连续：中间有帧的包一个都没收到（整帧丢失）
            let gap = self
                .last_delivered_frame
                .is_some_and(|last| head_id != last.wrapping_add(1));

            if head.is_complete() {
                if gap && !head.is_keyframe && head_age < self.jitter_timeout / 2 {
                    // 缺失的帧可能只是乱序晚到，再等一会儿
                    break;
                }
                let frame = self.pending.remove(&head_id).unwrap();
                if gap
                    && !frame.is_keyframe
                    && let Some(last) = self.last_delivered_frame
                {
                    self.frames_dropped += u64::from(head_id.wrapping_sub(last).wrapping_sub(1));
                    self.mark_damaged(now);
                }
                self.last_delivered_frame = Some(head_id);
                if frame.is_keyframe {
                    self.awaiting_keyframe_since = None;
                    self.need_keyframe = false;
                }
                if self.awaiting_keyframe_since.is_some() {
                    // 参考帧已损坏：不送解码，等关键帧
                    self.frames_skipped += 1;
                    continue;
                }
                self.frames_delivered += 1;
                delivered.push(frame.assemble());
                continue;
            }

            let has_newer_complete = self
                .pending
                .iter()
                .skip(1)
                .any(|(_, f)| f.is_complete());
            // 正在等关键帧、队头就是一个没收齐的关键帧：多等，靠补发把它凑齐
            let patient = head.is_keyframe && self.awaiting_keyframe_since.is_some();
            // 还在陆续收到这一帧的包就继续等；很久没有新包到才算丢
            let idle = now.saturating_duration_since(head.last_progress);
            let give_up = if self_stalled {
                false
            } else if patient {
                head_age >= KEYFRAME_PATIENCE
            } else {
                head_age >= MAX_INCOMPLETE_AGE
                    || idle >= self.jitter_timeout
                    || (has_newer_complete && idle >= self.jitter_timeout / 2)
            };
            if give_up {
                let dropped = self.pending.remove(&head_id).unwrap();
                let missing = dropped.shard_count.saturating_sub(dropped.received_shards) as u64;
                self.frames_dropped += 1;
                self.window.push_back((now, 0, 0, missing));
                self.last_delivered_frame = Some(head_id);
                self.mark_damaged(now);
                continue;
            }
            break;
        }

        // 为仍未完成的帧收集 NACK；若已有更新帧到达，则把旧帧扫描范围拉满到末尾
        let newest_id = self.pending.keys().next_back().copied();
        for (&id, frame) in &mut self.pending {
            if frame.is_complete() {
                continue;
            }
            let has_newer = newest_id.is_some_and(|n| n > id);
            nacks.extend(frame.collect_nacks(now, self.nack_cooldown, has_newer));
        }

        self.prune_window(now);
        (delivered, nacks)
    }

    /// 有没有一个关键帧正在接收、还没收齐也还没放弃。这段时间不要再请求新的关键帧。
    pub fn keyframe_in_progress(&self, now: Instant) -> bool {
        self.pending.values().any(|f| {
            f.is_keyframe && !f.is_complete() && now.saturating_duration_since(f.first_seen) < KEYFRAME_PATIENCE
        })
    }

    /// 取出并清除"需要关键帧"标记。冷却由调用方负责：调用方在冷却期内不要调用，
    /// 标记会一直保留到冷却结束、真正发出请求时。
    pub fn take_keyframe_request(&mut self) -> bool {
        std::mem::take(&mut self.need_keyframe)
    }

    pub fn stats(&mut self, now: Instant) -> LossStats {
        self.prune_window(now);
        let (mut recv, mut raw_lost, mut unrecovered) = (0u64, 0i64, 0u64);
        for &(_, r, l, u) in &self.window {
            recv += r;
            raw_lost += l;
            unrecovered += u;
        }
        let raw_lost = raw_lost.max(0) as u64;
        let total = recv + raw_lost;
        let net_loss_pct = if total > 0 {
            Some((raw_lost as f64 / total as f64) * 100.0)
        } else {
            None
        };
        let final_loss_pct = if total > 0 {
            Some((unrecovered.min(total) as f64 / total as f64) * 100.0)
        } else {
            None
        };
        LossStats {
            net_loss_pct,
            final_loss_pct,
            self_stalls: self.self_stalls,
            packets_received: self.packets_received,
            packets_lost_raw: self.packets_lost_raw,
            packets_recovered_fec: self.packets_recovered_fec,
            packets_recovered_rtx: self.packets_recovered_rtx,
            packets_rtx_unneeded: self.packets_rtx_unneeded,
            frames_delivered: self.frames_delivered,
            frames_dropped: self.frames_dropped,
            frames_skipped: self.frames_skipped,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fec::packetize_frame;

    fn deliver_all(
        r: &mut FrameReassembler,
        shards: Vec<VideoShard>,
        fecs: Vec<VideoFec>,
        now: Instant,
    ) -> Vec<CompletedFrame> {
        let mut out = Vec::new();
        for s in shards {
            out.extend(r.push_shard(s, now).0);
        }
        for f in fecs {
            out.extend(r.push_fec(f, now).0);
        }
        out
    }

    #[test]
    fn fec_recovers_single_loss_with_zero_rtx() {
        let mut reassembler = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let payload = vec![0x5a; 4500];
        let (shards, fecs) = packetize_frame(1, 1000, Codec::H264, true, &payload, 1000, &mut seq);
        assert_eq!(shards.len(), 5);
        assert_eq!(fecs.len(), 1);

        let now = Instant::now();
        for shard in shards.into_iter().enumerate().filter(|(i, _)| *i != 2).map(|(_, s)| s) {
            let (done, nacks) = reassembler.push_shard(shard, now);
            assert!(done.is_empty());
            // 组内只缺 1 片且 FEC 还没到：先等 FEC，不发 NACK
            assert!(nacks.is_empty(), "should wait for FEC before NACKing a single loss");
        }
        let (done, _) = reassembler.push_fec(fecs.into_iter().next().unwrap(), now);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].payload, payload);
        assert_eq!(reassembler.stats(now).packets_recovered_fec, 1);
    }

    #[test]
    fn rtx_recovers_double_loss_within_rtt() {
        let mut cache = FrameSendCache::default();
        let mut reassembler = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let payload = vec![0x33; 5500];
        let (shards, fecs) = packetize_frame(1, 1000, Codec::H264, true, &payload, 1000, &mut seq);
        let t0 = Instant::now();
        cache.insert(1, shards.clone(), t0);

        // 丢掉 1 号与 3 号两片（同一组缺 2 片，FEC 不够，需要 NACK + RTX）
        let mut nacks = Vec::new();
        for (i, s) in shards.into_iter().enumerate() {
            if i == 1 || i == 3 {
                continue;
            }
            let (done, n) = reassembler.push_shard(s, t0);
            assert!(done.is_empty());
            nacks.extend(n);
        }
        let (done, n) = reassembler.push_fec(fecs.into_iter().next().unwrap(), t0);
        assert!(done.is_empty());
        nacks.extend(n);
        // 刚发现缺口时先不要：可能只是到得晚
        assert!(nacks.is_empty(), "should wait out reordering before NACKing");
        let (_, n) = reassembler.tick(t0 + REORDER_WAIT);
        nacks.extend(n);
        assert!(!nacks.is_empty());

        let t1 = t0 + Duration::from_millis(4);
        let mut delivered = Vec::new();
        for nack in nacks {
            for rtx in cache.handle_nack(&nack) {
                let (done, _) = reassembler.push_shard(rtx, t1);
                delivered.extend(done);
            }
        }
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].payload, payload);
        assert!(reassembler.stats(t1).packets_recovered_rtx >= 1);
    }

    /// 控制端自己卡了 60 ms：这期间帧的后半截还在接收缓冲里，恢复后不能先把它判成超时丢掉。
    #[test]
    fn does_not_drop_a_frame_while_we_ourselves_were_stalled() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut r = FrameReassembler::new(ms(30));
        let mut seq = 1u32;
        let (shards, _) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 5000], 1000, &mut seq);
        assert!(shards.len() >= 3);
        r.push_shard(shards[0].clone(), t0);
        r.tick(t0 + ms(10));
        // 卡住 60 ms 后先跑了一次定时检查
        let (done, _) = r.tick(t0 + ms(70));
        assert!(done.is_empty());
        assert_eq!(r.stats(t0 + ms(70)).frames_dropped, 0);
        // 再把缓冲里的包读进来：帧照样收齐
        let mut done = Vec::new();
        for s in &shards[1..] {
            done.extend(r.push_shard(s.clone(), t0 + ms(71)).0);
        }
        assert_eq!(done.len(), 1);
        assert_eq!(r.stats(t0 + ms(72)).frames_dropped, 0);
    }

    /// 正常每 10 ms 检查一次时，真的缺包、很久没有新包到，照样按原来的时间放弃。
    #[test]
    fn still_gives_up_on_a_stuck_frame_when_running_normally() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut r = FrameReassembler::new(ms(30));
        let mut seq = 1u32;
        // 先收齐一个关键帧（会话开头等关键帧时对关键帧本来就多等）
        let (key, _) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 2000], 1000, &mut seq);
        for s in key {
            r.push_shard(s, t0);
        }
        let (shards, _) = packetize_frame(2, 0, Codec::H264, false, &[2u8; 5000], 1000, &mut seq);
        r.push_shard(shards[0].clone(), t0);
        for i in 1..=5 {
            r.tick(t0 + ms(10 * i));
        }
        assert_eq!(r.stats(t0 + ms(50)).frames_dropped, 1);
    }

    #[test]
    fn mismatched_shard_layout_is_ignored_without_panic() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let (shards, _) = packetize_frame(7, 0, Codec::H264, true, &[1u8; 1500], 1000, &mut seq);
        let now = Instant::now();
        r.push_shard(shards[0].clone(), now);
        // 同一帧号却声称有 10 片、取第 5 片：旧实现会越界 panic
        let mut bad = shards[0].clone();
        bad.shard_count = 10;
        bad.shard_idx = 5;
        let (done, _) = r.push_shard(bad, now);
        assert!(done.is_empty());
        // 正常的第二片仍能把帧收齐
        let (done, _) = r.push_shard(shards[1].clone(), now);
        assert_eq!(done.len(), 1);
    }

    #[test]
    fn oversized_shard_count_is_rejected() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let (shards, _) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 100], 1000, &mut seq);
        let mut bad = shards[0].clone();
        bad.shard_count = u16::MAX;
        bad.shard_idx = 3;
        r.push_shard(bad, Instant::now());
        assert!(r.pending.is_empty());
    }

    #[test]
    fn whole_lost_frame_triggers_skip_and_keyframe_request() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let t0 = Instant::now();
        let (s, f) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 900], 1000, &mut seq);
        assert_eq!(deliver_all(&mut r, s, f, t0).len(), 1);
        assert!(r.awaiting_keyframe_since().is_none());

        // 帧 2 的所有包全丢
        let _lost = packetize_frame(2, 0, Codec::H264, false, &[2u8; 900], 1000, &mut seq);
        // 帧 3 完整到达：在宽限期内先等待
        let (s3, f3) = packetize_frame(3, 0, Codec::H264, false, &[3u8; 900], 1000, &mut seq);
        assert!(deliver_all(&mut r, s3, f3, t0).is_empty());
        // 宽限期过后判定帧 2 整帧丢失：帧 3 不交付，并请求关键帧
        let (done, _) = r.tick(t0 + Duration::from_millis(20));
        assert!(done.is_empty(), "frame depending on a lost frame must not be decoded");
        assert!(r.take_keyframe_request());
        assert!(r.awaiting_keyframe_since().is_some());
        assert_eq!(r.stats(t0).frames_dropped, 1);
        assert_eq!(r.stats(t0).frames_skipped, 1);

        // 更多 P 帧仍被跳过，直到关键帧到达
        let (s4, f4) = packetize_frame(4, 0, Codec::H264, false, &[4u8; 900], 1000, &mut seq);
        assert!(deliver_all(&mut r, s4, f4, t0).is_empty());
        let (s5, f5) = packetize_frame(5, 0, Codec::H264, true, &[5u8; 900], 1000, &mut seq);
        let done = deliver_all(&mut r, s5, f5, t0);
        assert_eq!(done.len(), 1);
        assert!(done[0].is_keyframe);
        assert!(r.awaiting_keyframe_since().is_none());
    }

    #[test]
    fn stream_waits_for_first_keyframe() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let now = Instant::now();
        let (s, f) = packetize_frame(1, 0, Codec::H264, false, &[1u8; 500], 1000, &mut seq);
        assert!(deliver_all(&mut r, s, f, now).is_empty());
        assert!(r.awaiting_keyframe_since().is_some());
    }

    /// 主机限速发包：一个大帧的分片在 200 毫秒里陆续到达，一个都没丢。不能因为超过抖动窗口就当成丢帧。
    #[test]
    fn slowly_arriving_frame_is_not_dropped() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 0u32;
        let t0 = Instant::now();
        // 先来一个关键帧，结束"等关键帧"状态
        let (shards, fecs) = packetize_frame(1, 0, Codec::Hevc, true, &vec![1u8; 4000], 1000, &mut seq);
        assert_eq!(deliver_all(&mut r, shards, fecs, t0).len() + r.tick(t0).0.len(), 1);

        let (shards, fecs) = packetize_frame(2, 0, Codec::Hevc, false, &vec![2u8; 40_000], 1000, &mut seq);
        let mut done = Vec::new();
        let mut now = t0;
        for shard in shards {
            now += Duration::from_millis(5);
            done.extend(r.push_shard(shard, now).0);
            done.extend(r.tick(now).0);
        }
        for fec in fecs {
            done.extend(r.push_fec(fec, now).0);
        }
        done.extend(r.tick(now).0);
        assert!(now.duration_since(t0) > Duration::from_millis(150), "测试本身要覆盖比抖动窗口长得多的时间");
        assert_eq!(done.len(), 1, "大帧应当完整交付");
        assert!(!r.take_keyframe_request(), "没有丢包就不该要关键帧");
    }

    #[test]
    fn far_future_frame_id_does_not_lock_up_stream() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let t0 = Instant::now();
        let (s, f) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 500], 1000, &mut seq);
        assert_eq!(deliver_all(&mut r, s, f, t0).len(), 1);

        let (bad, _) = packetize_frame(0xFFFF_FFF0, 0, Codec::H264, false, &[9u8; 500], 1000, &mut seq);
        r.push_shard(bad[0].clone(), t0);
        r.tick(t0 + Duration::from_secs(1));

        let (s2, f2) = packetize_frame(2, 0, Codec::H264, false, &[2u8; 500], 1000, &mut seq);
        assert_eq!(deliver_all(&mut r, s2, f2, t0 + Duration::from_secs(1)).len(), 1);
    }

    /// 顺序被打乱（后发的先到）不算丢包：晚到的那片在等待时间内到了，就不该请求补发。
    #[test]
    fn reordered_shards_do_not_trigger_nack() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let t0 = Instant::now();
        let (shards, _) = packetize_frame(1, 0, Codec::H264, true, &[5u8; 8000], 1000, &mut seq);
        let mut nacks = Vec::new();
        // 1 号和 2 号晚到 1 毫秒
        for i in [0usize, 3, 4, 5, 6, 7] {
            nacks.extend(r.push_shard(shards[i].clone(), t0).1);
        }
        let t1 = t0 + Duration::from_millis(1);
        nacks.extend(r.push_shard(shards[1].clone(), t1).1);
        let (done, n) = r.push_shard(shards[2].clone(), t1);
        nacks.extend(n);
        assert!(nacks.is_empty(), "late-but-arrived shards must not be NACKed");
        assert_eq!(done.len(), 1);
        assert!(r.tick(t0 + Duration::from_millis(20)).1.is_empty());
    }

    #[test]
    fn pending_frames_are_capped() {
        let mut r = FrameReassembler::new(Duration::from_secs(60));
        let mut seq = 1u32;
        let now = Instant::now();
        for fid in 1..=200u32 {
            let (s, _) = packetize_frame(fid, 0, Codec::H264, false, &[0u8; 3000], 1000, &mut seq);
            r.push_shard(s[0].clone(), now);
        }
        assert!(r.pending.len() <= MAX_PENDING_FRAMES);
    }

    #[test]
    fn large_nack_is_split_to_fit_datagram() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let now = Instant::now();
        let payload = vec![7u8; 1200 * 1000];
        let (shards, _) = packetize_frame(1, 0, Codec::H264, true, &payload, 1000, &mut seq);
        assert_eq!(shards.len(), 1200);
        // 只收到第一片和最后一片，中间全丢；更新帧到达后强制扫描到末尾
        let mut nacks = r.push_shard(shards[0].clone(), now).1;
        nacks.extend(r.push_shard(shards[1199].clone(), now).1);
        let (s2, _) = packetize_frame(2, 0, Codec::H264, false, &[1u8; 10], 1000, &mut seq);
        nacks.extend(r.push_shard(s2[0].clone(), now + Duration::from_millis(1)).1);
        nacks.extend(r.tick(now + Duration::from_millis(1) + REORDER_WAIT).1);
        assert!(nacks.len() >= 3);
        let total: usize = nacks.iter().map(|n| n.missing_shards.len()).sum();
        assert_eq!(total, 1198);
        for n in &nacks {
            assert!(n.missing_shards.len() <= MAX_NACK_INDICES);
            assert!(n.encode().len() <= 1100, "NACK must fit in one datagram");
        }
    }

    #[test]
    fn seq_stats_resync_after_big_jump_and_handle_reorder() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let now = Instant::now();
        r.record_primary_seq(1, now);
        r.record_primary_seq(3, now); // 2 暂记丢失
        r.record_primary_seq(2, now); // 迟到，扣回
        assert_eq!(r.stats(now).packets_lost_raw, 0);
        r.record_primary_seq(50_000, now); // 大跳跃：重新对齐，不计丢包
        r.record_primary_seq(50_002, now); // 之后继续统计
        let st = r.stats(now);
        assert_eq!(st.packets_lost_raw, 1);
        assert!(st.net_loss_pct.unwrap() > 0.0);
    }

    /// 1% 丢包（含重传包、NACK、关键帧请求本身丢失），模拟主机响应关键帧请求（主机冷却 100 ms）。
    /// 只统计真正送去解码的帧之间的间隔：丢帧后的 P 帧不交付，因此间隔如实反映画面冻结。
    #[test]
    fn simulated_one_percent_loss_never_stalls_over_100ms() {
        const KF_COOLDOWN: Duration = Duration::from_millis(100);
        const STALL: Duration = Duration::from_millis(150);

        let mut cache = FrameSendCache::default();
        let mut reassembler = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let mut t = Instant::now();
        let frame_interval = Duration::from_millis(16);
        let mut last_delivered_at = t;
        let mut max_gap = Duration::ZERO;
        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut lose = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            (rng % 100) == 0 // 1% 丢包
        };
        let mut record = |done: Vec<CompletedFrame>, at: Instant, max_gap: &mut Duration| {
            for _ in done {
                *max_gap = (*max_gap).max(at.saturating_duration_since(last_delivered_at));
                last_delivered_at = at;
            }
        };

        let mut in_flight_rtx: Vec<(Instant, VideoShard)> = Vec::new();
        let mut client_last_kf_req: Option<Instant> = None;
        let mut host_kf_pending_at: Option<Instant> = None;
        let mut host_last_kf: Option<Instant> = None;

        for fid in 1..=1200u32 {
            // 主机：只靠请求恢复（周期 IDR 10 s 远超测试时长），冷却期内的请求合并
            let host_wants_kf = host_kf_pending_at.is_some_and(|at| at <= t)
                && host_last_kf.is_none_or(|l| t.saturating_duration_since(l) >= KF_COOLDOWN);
            let is_kf = fid == 1 || host_wants_kf;
            if is_kf {
                host_last_kf = Some(t);
                host_kf_pending_at = None;
            }
            let size = if is_kf { 36_000 } else { 14_000 };
            let payload = vec![(fid & 0xff) as u8; size];
            let (shards, fecs) =
                packetize_frame(fid, fid as u64 * 16_667, Codec::H264, is_kf, &payload, 1000, &mut seq);
            cache.insert(fid, shards.clone(), t);

            let mut nacks = Vec::new();
            for s in shards {
                if !lose() {
                    let (done, n) = reassembler.push_shard(s, t);
                    nacks.extend(n);
                    record(done, t, &mut max_gap);
                }
            }
            for f in fecs {
                if !lose() {
                    let (done, n) = reassembler.push_fec(f, t);
                    nacks.extend(n);
                    record(done, t, &mut max_gap);
                }
            }

            // 帧间隔内的定时 tick：投递到达的重传包、发 NACK、执行控制端关键帧请求逻辑
            for step_ms in [5u64, 10, 15] {
                let tt = t + Duration::from_millis(step_ms);
                for nack in std::mem::take(&mut nacks) {
                    if lose() {
                        continue; // NACK 本身丢失
                    }
                    for rtx in cache.handle_nack(&nack) {
                        if !lose() {
                            in_flight_rtx.push((tt + Duration::from_millis(3), rtx));
                        }
                    }
                }
                for (arrive_at, pkt) in std::mem::take(&mut in_flight_rtx) {
                    if arrive_at <= tt {
                        let (done, n) = reassembler.push_shard(pkt, tt);
                        nacks.extend(n);
                        record(done, tt, &mut max_gap);
                    } else {
                        in_flight_rtx.push((arrive_at, pkt));
                    }
                }
                let (done, n) = reassembler.tick(tt);
                nacks.extend(n);
                record(done, tt, &mut max_gap);

                // 与 stream-client 一致：冷却期外才取请求标记；等关键帧超过 150 ms 则重发
                if client_last_kf_req.is_none_or(|l| tt.saturating_duration_since(l) >= KF_COOLDOWN) {
                    let mut req = reassembler.take_keyframe_request();
                    if let Some(since) = reassembler.awaiting_keyframe_since() {
                        let ref_t = client_last_kf_req.map_or(since, |l| l.max(since));
                        if tt.saturating_duration_since(ref_t) >= STALL {
                            req = true;
                        }
                    }
                    if req {
                        client_last_kf_req = Some(tt);
                        // 控制流走可靠 QUIC 流，请求不会丢，约 2 ms 后到达主机
                        host_kf_pending_at.get_or_insert(tt + Duration::from_millis(2));
                    }
                }
            }
            t += frame_interval;
        }

        let st = reassembler.stats(t);
        assert!(
            max_gap <= Duration::from_millis(100),
            "1% loss max decoded gap was {max_gap:?} (dropped={}, skipped={})",
            st.frames_dropped,
            st.frames_skipped
        );
        assert!(st.frames_delivered > 1100, "delivered only {}", st.frames_delivered);
    }
}
