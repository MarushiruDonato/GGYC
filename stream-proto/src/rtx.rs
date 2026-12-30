//! 发送端重传缓存与接收端按需重组 / NACK / FEC 恢复状态机。

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};

use crate::{
    datagram::{VideoFec, VideoNack, VideoShard},
    erasure,
    fec::recover_group_shard,
    profile::Codec,
};

/// 主机留着已发帧的分片供补发。要盖住控制端等关键帧的耐心（[`KEYFRAME_PATIENCE`]）。
const MAX_SEND_CACHE_FRAMES: usize = 2 * 144;
const MAX_SEND_CACHE_AGE: Duration = Duration::from_millis(2000);
/// 每个分片最多请求补发的次数。普通帧等不了这么多轮就过期了，主要是给关键帧用的。
const MAX_SHARD_RETRIES: u8 = 6;
/// 正在等关键帧时，对一个没收齐的关键帧最多等这么久（期间不断请求补发缺的分片）。
///
/// 等关键帧的时候本来就没有别的画面可以显示，放弃它只能再要一个同样大的，
/// 线路不好时会一直收不齐（公网实测：4K 关键帧每个丢 6%，按 45 毫秒就放弃，画面卡死）。
pub(crate) const KEYFRAME_PATIENCE: Duration = Duration::from_millis(1500);
/// 一个普通帧从第一个包到收齐最多等这么久，超过就放弃（哪怕包还在陆续到）。
///
/// 主机是限速发包的，一个大帧要几十到一两百毫秒才发得完。判断"这一帧丢了"要看它多久没有新包到，
/// 而不是看它开始了多久：公网实测画面剧烈变化时一包没丢，却因为大帧 45 毫秒内发不完被当成丢帧，
/// 反复要关键帧，造成卡顿。
const MAX_INCOMPLETE_AGE: Duration = Duration::from_millis(400);
/// 一帧看样子补不回来时，先请求关键帧，但不马上扔掉它和后面的帧，最多再留这么久：
/// 补发常常只是晚到一两个往返，补齐了就能接着放，不用等一张大关键帧。
const KEEP_AFTER_REPORT: Duration = Duration::from_millis(1500);
/// 留着的帧里已经收齐的不超过这么多。补齐后它们会一起送去解码，再多就会让解码器积压
/// （Windows 上积压 24 帧、超过 400 ms 会重建播放）。
const MAX_KEPT_COMPLETE: usize = 30;
/// 关键帧这么久没有新分片（往返时间长时按比例放宽），就不再等它，可以要下一张。
const KEYFRAME_DEAD_AFTER: Duration = Duration::from_millis(200);
/// 一个包都没收到的帧，最多同时替这么多帧请求补发。缺得更多就是断流，直接要关键帧。
const MAX_LOST_FRAMES: usize = 32;
/// 不知道这样的帧有几片，先要前这么多片；主机忽略超出范围的序号。
const LOST_FRAME_PROBE: u16 = 16;
/// 补发间隔和补发等待跟着往返时间走，最多这么长；播放缓冲更长时，最多等到缓冲用完。
const MAX_REPAIR_WAIT: Duration = Duration::from_millis(250);
/// 一帧这么久没有新包，就当它剩下的包丢了，不等后面的帧来证明。
const MAX_TAIL_WAIT: Duration = Duration::from_millis(20);
/// 单帧分片数上限（4K 高清 IDR 约 1500 片，按最小 256 B 分片也够用）。超过的包直接丢弃。
pub(crate) const MAX_SHARDS_PER_FRAME: usize = 8192;
/// 同时在重组中的帧数上限，超出时丢弃最旧的帧。等一张关键帧补齐时，后面的帧都留着，
/// 所以一次最多会交付这么多帧，接收方的队列要装得下。
pub const MAX_PENDING_FRAMES: usize = 216 + 1;
/// 所有重组中的帧加起来最多预留这么多个槽位（数据分片 + FEC），超出时丢弃最旧的帧。
///
/// 每个槽位约百来字节，64K 个约 10 MB。正常情况：4K IDR 约 1500 片，P 帧几十到几百片，
/// 远到不了这个数；它只用来挡住异常包（每帧都声称有 8192 片）把内存撑爆。
const MAX_PENDING_SLOTS: usize = 65_536;
/// 只接受距最近已交付帧不超过这么多帧号的包，防止异常帧号把会话卡死。
const MAX_FRAME_ID_AHEAD: u32 = 1024;
/// 单个 NACK 最多携带的分片序号数（7 + 2×480 = 967 B，保证装得进一个 datagram）。
pub(crate) const MAX_NACK_INDICES: usize = 480;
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
    bytes: usize,
    shards: Vec<CachedShard>,
}

/// 主机端帧分片缓存：用于响应控制端的 `VideoNack`。
#[derive(Debug, Default)]
pub struct FrameSendCache {
    frames: BTreeMap<u32, CachedFrame>,
    bytes: usize,
}

impl FrameSendCache {
    pub fn insert(&mut self, frame_id: u32, shards: Vec<VideoShard>, now: Instant) {
        // 帧号回绕后旧帧与新帧不再按 BTreeMap 键排序。
        if self.frames.last_key_value().is_some_and(|(&id, _)| id >= frame_id) {
            self.clear();
        }
        let bytes = shards.iter().map(|s| s.payload.len() + std::mem::size_of::<CachedShard>()).sum::<usize>();
        self.bytes += bytes;
        self.frames.insert(
            frame_id,
            CachedFrame {
                created: now,
                bytes,
                shards: shards
                    .into_iter()
                    .map(|shard| CachedShard { shard, retries: 0 })
                    .collect(),
            },
        );
        // 正常最大档 100 Mbps 的 2s 约 25 MB，给关键帧和槽位留出余量。
        while self.frames.first_key_value().is_some_and(|(_, f)| {
            self.frames.len() > MAX_SEND_CACHE_FRAMES || self.bytes > 48 * 1024 * 1024
                || now.saturating_duration_since(f.created) > MAX_SEND_CACHE_AGE
        }) {
            if let Some((_, old)) = self.frames.pop_first() { self.bytes -= old.bytes; }
        }
    }

    /// Backpressure must not consume the retry budget of unsent shards.
    pub fn retransmit(&mut self, nack: &VideoNack, mut enqueue: impl FnMut(VideoShard) -> bool) {
        let Some(frame) = self.frames.get_mut(&nack.frame_id) else { return };
        let mut seen = [0u64; MAX_SHARDS_PER_FRAME / 64];
        for &idx in nack.missing_shards.iter().take(MAX_NACK_INDICES) {
            let Some(word) = seen.get_mut(usize::from(idx) / 64) else { continue };
            let bit = 1u64 << (idx % 64);
            if *word & bit != 0 { continue; }
            *word |= bit;
            if let Some(entry) = frame.shards.get_mut(idx as usize)
                && entry.retries < MAX_SHARD_RETRIES
            {
                let mut dup = entry.shard.clone();
                dup.is_retransmit = true;
                if !enqueue(dup) { break; }
                entry.retries += 1;
            }
        }
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }
}

#[derive(Debug, Clone)]
pub struct CompletedFrame {
    pub frame_id: u32,
    pub capture_ts_us: u64,
    pub codec: Codec,
    pub is_keyframe: bool,
    pub payload: Bytes,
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
pub(crate) const REORDER_WAIT: Duration = Duration::from_millis(3);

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
    /// 整帧冗余拆成的块数；0 表示分组异或
    blocks: usize,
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
    /// 每个 FEC 组（整帧冗余时是每块）里还缺几片（不管有没有越过接收前沿），用来 O(1) 判断能不能做 FEC 恢复
    group_missing: Vec<u16>,
    /// 已越过接收前沿、但还没收到的分片序号。NACK 只扫这里，不再每次从 0 扫到前沿
    gaps: BTreeSet<u16>,
    /// `gaps` 已经覆盖到的位置：`[0, scanned_to)` 里缺的片都已登记在 `gaps` 里
    scanned_to: usize,
    next_gap_scan: Option<Instant>,
}

/// 帧布局（分片数、FEC 分组大小、FEC 组数）是否合理且自洽。不合理的包直接丢弃，
/// 不能拿它去分配内存（例如 `fec_count = 65535` 会让每帧预留几 MB）。
fn layout_is_valid(shard_count: usize, fec_group_size: usize, fec_count: usize) -> bool {
    (1..=MAX_SHARDS_PER_FRAME).contains(&shard_count)
        && fec_group_size >= 1
        && fec_count == shard_count.div_ceil(fec_group_size)
}

/// 测试用：重组器逐片扫描的累计次数（按线程计，测试并行互不干扰），用来验证热路径的复杂度。
#[cfg(test)]
// 初始化本来就是 const：这条 lint 在宏展开里误报
#[allow(clippy::missing_const_for_thread_local)]
mod scan_counter {
    use std::cell::Cell;

    thread_local! {
        static SCAN_STEPS: Cell<u64> = const { Cell::new(0) };
    }

    pub(super) fn bump() {
        SCAN_STEPS.with(|c| c.set(c.get() + 1));
    }

    pub(super) fn get() -> u64 {
        SCAN_STEPS.with(Cell::get)
    }
}

#[inline(always)]
fn count_scan_step() {
    #[cfg(test)]
    scan_counter::bump();
}

impl PendingFrame {
    #[allow(clippy::too_many_arguments)]
    fn new(
        frame_id: u32,
        capture_ts_us: u64,
        codec: Codec,
        is_keyframe: bool,
        whole_frame_fec: bool,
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
        let blocks = if whole_frame_fec { erasure::block_count(shard_count, fec_count) } else { 0 };
        let group_missing = if whole_frame_fec {
            (0..blocks).map(|b| (shard_count - b).div_ceil(blocks) as u16).collect()
        } else {
            (0..fec_count)
                .map(|g| {
                    let start = g * fec_group_size;
                    (shard_count.min(start + fec_group_size) - start) as u16
                })
                .collect()
        };
        Self {
            frame_id,
            capture_ts_us,
            codec,
            is_keyframe,
            blocks,
            fec_group_size,
            shard_count,
            first_seen: now,
            last_progress: now,
            slots,
            fecs,
            received_shards: 0,
            highest_shard_seen: 0,
            highest_fec_group_end: 0,
            group_missing,
            gaps: BTreeSet::new(),
            scanned_to: 0,
            next_gap_scan: None,
        }
    }

    /// 槽位数（数据分片 + FEC），用于总量限制。
    fn slot_count(&self) -> usize {
        self.slots.len() + self.fecs.len()
    }

    fn is_complete(&self) -> bool {
        self.received_shards == self.shard_count
    }

    /// 同一帧的所有包必须给出一致的元数据（分片布局、关键帧标记、编解码器、采集时间），
    /// 否则视为异常包丢弃。
    #[allow(clippy::too_many_arguments)]
    fn meta_matches(
        &self,
        whole_frame_fec: bool,
        shard_count: usize,
        fec_group_size: usize,
        fec_count: usize,
        is_keyframe: bool,
        codec: Codec,
        capture_ts_us: u64,
    ) -> bool {
        (self.blocks > 0) == whole_frame_fec
            && self.shard_count == shard_count
            && self.fec_group_size == fec_group_size
            && self.fecs.len() == fec_count
            && self.is_keyframe == is_keyframe
            && self.codec == codec
            && self.capture_ts_us == capture_ts_us
    }

    /// 分片属于哪个 FEC 组；整帧冗余时是哪一块。
    fn group_of(&self, idx: usize) -> usize {
        if self.blocks > 0 { idx % self.blocks } else { idx / self.fec_group_size }
    }

    /// 填入一个之前缺的分片，并维护各项计数。调用方保证该槽位为空。
    fn fill(&mut self, idx: usize, shard: VideoShard) {
        debug_assert!(self.slots[idx].shard.is_none());
        self.slots[idx].shard = Some(shard);
        self.received_shards += 1;
        let group = self.group_of(idx);
        self.group_missing[group] -= 1;
        if idx < self.scanned_to {
            self.gaps.remove(&(idx as u16));
        }
    }

    /// 整帧冗余：这一块缺的片数不超过收到的冗余包数，就一次全部补出来。
    fn try_recover_block(&mut self, block: usize) -> usize {
        let missing = usize::from(self.group_missing[block]);
        if missing == 0 {
            return 0;
        }
        let parities: Vec<erasure::Parity> = self
            .fecs
            .iter()
            .skip(block)
            .step_by(self.blocks)
            .enumerate()
            .filter_map(|(index, fec)| {
                fec.as_ref().map(|f| erasure::Parity { index, payload: &f.payload, coded_len: f.coded_payload_len })
            })
            .take(missing)
            .collect();
        if parities.len() < missing {
            return 0;
        }
        let shards: Vec<Option<&[u8]>> = self
            .slots
            .iter()
            .skip(block)
            .step_by(self.blocks)
            .map(|slot| slot.shard.as_ref().map(|s| &s.payload[..]))
            .collect();
        let Some(repaired) = erasure::decode(&shards, &parities) else {
            return 0;
        };
        let count = repaired.len();
        for (i, payload) in repaired {
            let idx = block + i * self.blocks;
            let shard = VideoShard {
                is_keyframe: self.is_keyframe,
                is_retransmit: false,
                codec: self.codec,
                whole_frame_fec: true,
                fec_group_size: self.fec_group_size as u8,
                frame_id: self.frame_id,
                capture_ts_us: self.capture_ts_us,
                shard_idx: idx as u16,
                shard_count: self.shard_count as u16,
                fec_count: self.fecs.len() as u16,
                seq: 0,
                payload: payload.into(),
            };
            self.fill(idx, shard);
        }
        count
    }

    fn try_recover_group(&mut self, group_idx: usize) -> usize {
        if self.blocks > 0 {
            return self.try_recover_block(group_idx);
        }
        // 组内恰好缺 1 片才能恢复；按计数判断，不必每来一片都扫整组
        if self.group_missing.get(group_idx) != Some(&1) {
            return 0;
        }
        let start = group_idx * self.fec_group_size;
        let end = (start + self.fec_group_size).min(self.shard_count);
        let recovered = {
            let Some(Some(fec)) = self.fecs.get(group_idx) else {
                return 0;
            };
            let Some(missing_idx) = (start..end).find(|&i| {
                count_scan_step();
                self.slots[i].shard.is_none()
            }) else {
                return 0;
            };
            let refs: Vec<Option<&VideoShard>> = (start..end)
                .map(|i| self.slots[i].shard.as_ref())
                .collect();
            recover_group_shard(&refs, fec, missing_idx as u16).map(|s| (missing_idx, s))
        };
        if let Some((missing_idx, shard)) = recovered {
            self.fill(missing_idx, shard);
            return 1;
        }
        0
    }

    /// 收集该帧要请求补发的分片。
    ///
    /// `force_since` 为 `Some(origin)` 时把扫描范围拉满到帧尾（已有更新帧到达，或尾部很久没有新包），
    /// 新发现的尾部缺口按 `origin` 起算乱序等待；为 `None` 时只扫到接收前沿。
    ///
    /// 复杂度：前沿只前进不后退，每个分片位置只被登记一次；之后只遍历仍缺的分片（`gaps`），
    /// 不丢包时每片摊还 O(1)，丢包时每次 O(缺片数 × log)。
    fn collect_nacks(&mut self, now: Instant, cooldown: Duration, force_since: Option<Instant>) -> Vec<VideoNack> {
        let frontier = if force_since.is_some() {
            self.shard_count
        } else {
            (self.highest_shard_seen + 1)
                .max(self.highest_fec_group_end)
                .min(self.shard_count)
        };
        if frontier > self.scanned_to {
            let origin = force_since.unwrap_or(now).min(now);
            for idx in self.scanned_to..frontier {
                count_scan_step();
                let slot = &mut self.slots[idx];
                if slot.shard.is_none() {
                    // 第一次发现这一片缺了（后面的片已经到了，或已判定尾部丢了）
                    slot.gap_since = Some(origin);
                    let due = origin + REORDER_WAIT;
                    self.next_gap_scan = Some(self.next_gap_scan.map_or(due, |t| t.min(due)));
                    self.gaps.insert(idx as u16);
                }
            }
            self.scanned_to = frontier;
        }
        // 乱序批量到达时，未到首次重传时间无需在每个包上扫描整棵缺口树。
        if self.gaps.is_empty() || self.next_gap_scan.is_some_and(|t| now < t) {
            return Vec::new();
        }
        self.next_gap_scan = Some(now + Duration::from_millis(1));
        // 主机先发完整帧的分片再发 FEC：组内只缺 1 片且该组 FEC 还没到时，先等 FEC 恢复，不立刻 NACK。
        // 已有更新帧到达 / 尾部久等、帧已等待超过一个冷却期、或后面组的 FEC 已到（本组 FEC 丢了）时不再等。
        let fec_wait_over =
            force_since.is_some() || now.saturating_duration_since(self.first_seen) >= cooldown;
        // 整帧冗余：缺的还在冗余包能补的范围内，就等最后一个冗余包到
        if self.blocks > 0 && !fec_wait_over && self.fecs.last().is_some_and(Option::is_none)
            && self.gaps.len() <= self.fecs.len()
        {
            return Vec::new();
        }
        let gs = self.fec_group_size;
        let mut missing = Vec::new();
        for &idx16 in &self.gaps {
            count_scan_step();
            let idx = usize::from(idx16);
            if self.slots[idx].nack_count >= MAX_SHARD_RETRIES {
                continue;
            }
            let group = idx / gs;
            if self.blocks == 0 && !fec_wait_over && self.fecs[group].is_none() {
                let start = group * gs;
                let end = (start + gs).min(self.shard_count);
                let later_fec_seen = self.highest_fec_group_end > end;
                // 只数已越过接收前沿的缺口（前沿之后的片可能还在路上）：gaps 里本来就只有前沿之前的
                let missing_in_group = self
                    .gaps
                    .range(start as u16..end as u16)
                    .take(2)
                    .inspect(|_| count_scan_step())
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
                missing.push(idx16);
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
        }
    }
}

/// 一个包都没收到的帧的补发进度。
struct LostFrame {
    noticed: Instant,
    last_nack: Option<Instant>,
    nack_count: u8,
}

/// 控制端接收重组器：支持 0 RTT FEC 恢复、NACK 按需重传与超时丢弃/关键帧请求。
///
/// 解码依赖保护：一旦有帧丢失（超时、整帧丢失、缓存溢出），在下一个关键帧到达前，
/// 之后收齐的非关键帧都不交付（计入 `frames_skipped`），避免解码器拿残缺参考帧花屏。
/// 会话刚开始时同样先等关键帧。
pub struct FrameReassembler {
    pending: BTreeMap<u32, PendingFrame>,
    last_delivered_frame: Option<u32>,
    last_delivery: Option<Instant>,
    // 按序号取模，窗口大于 SEQ_RESYNC_GAP，记录已到达的首发包，防止重复迟到反复扣减。
    seen_seq: Box<[Option<u32>]>,
    tracked_span: u32,
    jitter_timeout: Duration,
    rtt: Option<Duration>,
    nack_cooldown: Duration,
    repair_wait: Duration,
    need_keyframe: bool,
    awaiting_keyframe_since: Option<Instant>,
    /// 队头这一帧多半补不回来了，已经请求关键帧，但还留着它（见 [`KEEP_AFTER_REPORT`]）
    reported: Option<(u32, Instant)>,
    lost_frames: BTreeMap<u32, LostFrame>,

    // 网络统计（以连续发送序号 seq 衡量原始丢包）
    /// 收到过包的最新一张关键帧
    newest_keyframe: Option<u32>,
    /// 见 [`Self::failed_keyframes`]
    failed_keyframes: u32,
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
    /// 最近一次发现自己卡过、恢复推进的时刻（见 [`SELF_STALL`]）
    stall_resumed_at: Option<Instant>,
}

/// 两次推进状态机隔了这么久，说明控制端自己卡住过（线程被占住、系统调度），没在收包。
/// 这时没收到的包可能还躺在接收缓冲里，这一轮先不按“很久没收到新包”放弃帧，等把缓冲里的包读完。
///
/// 2026-12-10 公网实测：网络丢包 0，补发后丢包却有 2.3%，还请求了关键帧，也没有任何补发。
/// 是控制端卡了 30 ms 以上，恢复后先跑了超时检查，把后半截还在缓冲里的帧当成超时丢掉了。
/// 正常每 10 ms 检查一次（Windows 定时器精度约 16 ms），超过 25 ms 就是卡过。
///
/// 保护按时间持续，而不是只管醒来后的第一次推进：醒来后 10 ms 定时器会连发补上错过的 tick，
/// 每读一个缓冲里的包也会推进一次，只保护一次的话第二次推进就把帧丢了。
/// 醒来后 [`SELF_STALL`] 之内一律不放弃帧；之后判断"多久没有新包"也从醒来时算起，卡住的时间不算。
const SELF_STALL: Duration = Duration::from_millis(25);

impl FrameReassembler {
    pub fn new(jitter_timeout: Duration) -> Self {
        Self {
            pending: BTreeMap::new(),
            last_delivered_frame: None,
            last_delivery: None,
            seen_seq: vec![None; 16384].into_boxed_slice(),
            tracked_span: 0,
            jitter_timeout,
            rtt: None,
            nack_cooldown: Duration::from_millis(6),
            repair_wait: Duration::ZERO,
            need_keyframe: false,
            awaiting_keyframe_since: Some(Instant::now()),
            reported: None,
            lost_frames: BTreeMap::new(),
            newest_keyframe: None,
            failed_keyframes: 0,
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
            stall_resumed_at: None,
        }
    }

    /// 正在等关键帧时返回开始等待的时刻（用于控制端判断是否需要重发关键帧请求）。
    pub fn awaiting_keyframe_since(&self) -> Option<Instant> {
        self.awaiting_keyframe_since.or(self.reported.map(|(_, at)| at))
    }

    /// 外部（例如解码端丢帧）要求重新同步：之后的非关键帧不再交付，并请求关键帧。
    pub fn force_resync(&mut self, now: Instant) {
        self.mark_damaged(now);
    }

    fn mark_damaged(&mut self, now: Instant) {
        self.need_keyframe = true;
        if self.awaiting_keyframe_since.is_none() {
            // 已经请求过一次的话，从那时算起
            self.awaiting_keyframe_since = Some(self.reported.map_or(now, |(_, at)| at));
        }
        self.reported = None;
    }

    /// 队头这一帧现在能不能先留着：参考帧还完好，留的时间和帧数也没超限。
    fn can_keep(&self, head_id: u32, now: Instant) -> bool {
        if self.awaiting_keyframe_since.is_some() || self.jitter_timeout.is_zero()
            || self.reported.is_some_and(|(_, at)| now.saturating_duration_since(at) >= KEEP_AFTER_REPORT)
        {
            return false;
        }
        // 前面整帧丢了太多，或者后面已经收齐了很多
        let lost = self.last_delivered_frame.map_or(0, |last| head_id.wrapping_sub(last).wrapping_sub(1));
        // 播放缓冲还没用完时不看攒了多少：补齐后它们各自准点送去解码，不会一下子压过去
        let buffered = now.saturating_duration_since(self.pending[&head_id].first_seen) < self.jitter_timeout;
        lost as usize <= MAX_LOST_FRAMES
            && (buffered || self.pending.values().filter(|f| f.is_complete()).take(MAX_KEPT_COMPLETE + 1).count() <= MAX_KEPT_COMPLETE)
    }

    /// 多久没有新包才请求关键帧：给补发两个来回。往返很长时不等满，早点要，反正放弃可以反悔。
    fn report_after(&self) -> Duration {
        self.repair_wait + self.repair_wait.min(Duration::from_millis(100))
    }

    /// 请求关键帧，但先留着队头。同一帧只请求一次，之后没恢复由调用方按间隔重发。
    fn report_stuck(&mut self, head_id: u32, now: Instant) {
        if self.reported.is_none_or(|(id, _)| id != head_id) {
            self.reported = Some((head_id, now));
            self.need_keyframe = true;
        }
    }

    /// 有的帧一个包都没到（小帧的数据包和冗余包常常一起丢）：不知道它有几片，直接要开头几片。
    fn nack_lost_frames(&mut self, now: Instant, nacks: &mut Vec<VideoNack>) {
        let missing = match (self.last_delivered_frame, self.pending.keys().next_back()) {
            (Some(last), Some(&newest)) if self.awaiting_keyframe_since.is_none() && newest > last => {
                (newest - last) as usize - self.pending.range(last + 1..).count()
            }
            _ => 0,
        };
        if missing == 0 || missing > MAX_LOST_FRAMES {
            self.lost_frames.clear();
            return;
        }
        let (last, newest) = (self.last_delivered_frame.unwrap_or(0), self.pending.keys().next_back().copied().unwrap_or(0));
        let pending = &self.pending;
        self.lost_frames.retain(|id, _| *id > last && !pending.contains_key(id));
        for id in (last + 1..newest).filter(|id| !pending.contains_key(id)) {
            let lost = self.lost_frames.entry(id).or_insert(LostFrame { noticed: now, last_nack: None, nack_count: 0 });
            if lost.nack_count >= MAX_SHARD_RETRIES
                || now.saturating_duration_since(lost.noticed) < REORDER_WAIT
                || lost.last_nack.is_some_and(|t| now.saturating_duration_since(t) < self.nack_cooldown)
            {
                continue;
            }
            lost.last_nack = Some(now);
            lost.nack_count += 1;
            nacks.push(VideoNack { frame_id: id, missing_shards: (0..LOST_FRAME_PROBE).collect() });
        }
    }

    fn accepts_frame_id(&mut self, frame_id: u32, key: bool, now: Instant) -> bool {
        if let Some(last) = self.last_delivered_frame {
            let ahead = frame_id.wrapping_sub(last);
            if ahead == 0 || ahead > i32::MAX as u32 { return false; }
            if ahead > MAX_FRAME_ID_AHEAD {
                // 只有视频长时间没有进展，才允许超窗的关键帧重新建立基准。
                // 不完整的关键帧不能提前推进 last_delivered_frame。
                // 一帧都没显示过时没有进展可等。
                if self.last_delivery.is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(1)) {
                    return false;
                }
                if self.awaiting_keyframe_since.is_none() {
                    self.mark_damaged(now);
                }
                if !key { return false; }
                if !self.pending.contains_key(&frame_id) { self.pending.clear(); }
            } else if frame_id < last && key {
                self.pending.clear();
            }
            return true;
        }
        match self.pending.keys().next() {
            Some(&first) => frame_id.abs_diff(first) <= MAX_FRAME_ID_AHEAD,
            None => true,
        }
    }

    /// 超出同时重组帧数上限或槽位总量上限时，丢弃最旧的帧。
    fn enforce_pending_cap(&mut self, now: Instant) {
        let mut total_slots: usize = self.pending.values().map(PendingFrame::slot_count).sum();
        while self.pending.len() > MAX_PENDING_FRAMES
            || (total_slots > MAX_PENDING_SLOTS && self.pending.len() > 1)
        {
            let Some((id, old)) = self.pending.pop_first() else {
                break;
            };
            total_slots -= old.slot_count();
            let missing = old.shard_count.saturating_sub(old.received_shards) as u64;
            self.frames_dropped += 1;
            self.record_window(now, 0, 0, missing);
            self.last_delivered_frame = Some(id);
            self.mark_damaged(now);
        }
    }

    /// 关键帧请求发出时记下进度，避免把播放缓冲里的旧解码样本当成恢复。
    pub fn frame_watermark(&self) -> Option<u32> {
        self.last_delivered_frame
    }

    pub fn set_jitter_timeout(&mut self, timeout: Duration) {
        self.jitter_timeout = timeout;
        self.update_repair_times();
    }

    pub fn set_rtt(&mut self, rtt: Duration) {
        self.rtt = Some(rtt);
        self.update_repair_times();
    }

    fn update_repair_times(&mut self) {
        let Some(rtt) = self.rtt else { return };
        let longest = MAX_REPAIR_WAIT.max(self.jitter_timeout);
        // 间隔短于一个往返，同一片就会重复请求
        self.nack_cooldown = rtt.clamp(Duration::from_millis(6), longest);
        // 低延迟模式收到更新帧时通常只等 15 ms，公网补发还来不及往返。
        // 给一次往返留出调度和排队余量，RTT 尖峰不能无限拉长等待。
        self.repair_wait = if rtt <= Duration::from_millis(8) {
            Duration::ZERO
        } else {
            rtt.saturating_add(Duration::from_millis(12)).min(longest)
        };
    }

    fn incomplete_timeout(&self, has_newer_complete: bool, missing: usize) -> Duration {
        let normal = if has_newer_complete { self.jitter_timeout / 2 } else { self.jitter_timeout };
        // 仅为可补齐的小缺口预留一次补发。首发包全部丢失、已有更新关键帧、
        // 已丢失参考帧或明确指定零等待时仍按原策略处理。完整帧不额外缓冲。
        if self.jitter_timeout.is_zero() || self.awaiting_keyframe_since.is_some()
            || missing > crate::fec::INTERFRAME_FEC_GROUP
        {
            return normal;
        }
        // 没有更新帧时，尾部分片的首次 NACK 要等一会儿才发出。
        normal.max(self.tail_wait() + self.repair_wait)
    }

    /// 没有更新帧时，一帧多久没有新包就请求补发它的尾部。播放缓冲再长也不多等：
    /// 晚请求一会儿，补回来的包就晚到一会儿。
    fn tail_wait(&self) -> Duration {
        (self.jitter_timeout / 2).clamp(REORDER_WAIT * 2, MAX_TAIL_WAIT)
    }

    // 首次补发也可能丢。只剩一两片、已经再次请求补发且两轮往返
    // 预计在 100 ms 内时，等在途的包。额外给扫描定时器留一拍，
    // 持续请求本身不能重置空闲计时，整帧的年龄上限也不变。
    fn retry_in_flight(&self, frame: &PendingFrame, idle: Duration, now: Instant) -> bool {
        let missing = frame.shard_count - frame.received_shards;
        if self.awaiting_keyframe_since.is_some() || self.jitter_timeout.is_zero()
            || self.repair_wait.is_zero() || self.repair_wait + self.nack_cooldown > Duration::from_millis(100)
            || idle >= Duration::from_millis(110) || missing > 2 || frame.gaps.len() != missing
        {
            return false;
        }
        frame.gaps.iter().all(|&idx| {
            let slot = &frame.slots[usize::from(idx)];
            slot.nack_count >= 2
                && slot.last_nack.is_some_and(|at| now.saturating_duration_since(at) < self.repair_wait)
        })
    }

    fn record_primary_seq(&mut self, seq: u32, now: Instant) {
        let idx = seq as usize % self.seen_seq.len();
        let mut lost = 0i64;
        if let Some(prev) = self.max_seq_seen {
            let diff = seq.wrapping_sub(prev) as i32;
            if diff > 0 {
                if diff < SEQ_RESYNC_GAP {
                    lost = i64::from(diff - 1);
                    self.packets_lost_raw += lost as u64;
                    self.tracked_span = (self.tracked_span + diff as u32).min(SEQ_RESYNC_GAP as u32);
                } else {
                    self.tracked_span = 0;
                }
                self.max_seq_seen = Some(seq);
            } else {
                if diff == 0 || diff.unsigned_abs() >= SEQ_RESYNC_GAP as u32
                    || diff.unsigned_abs() > self.tracked_span || self.seen_seq[idx] == Some(seq) {
                    return;
                }
                self.packets_lost_raw = self.packets_lost_raw.saturating_sub(1);
                lost = -1;
            }
        } else {
            self.max_seq_seen = Some(seq);
        }
        self.seen_seq[idx] = Some(seq);
        self.packets_received += 1;
        self.record_window(now, 1, lost, 0);
    }

    // 按 5ms 分桶，3s 的统计窗口最多约 601 项，不随包速膨胀。
    fn record_window(&mut self, now: Instant, received: u64, lost: i64, missing: u64) {
        if let Some((at, r, l, m)) = self.window.back_mut()
            && now.saturating_duration_since(*at) < Duration::from_millis(5)
        {
            *r += received;
            *l += lost;
            *m += missing;
        } else {
            self.window.push_back((now, received, lost, missing));
        }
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
        let shard_count = shard.shard_count as usize;
        let shard_idx = shard.shard_idx as usize;
        let fec_group_size = shard.fec_group_size as usize;
        let fec_count = shard.fec_count as usize;
        if !layout_is_valid(shard_count, fec_group_size, fec_count) || shard_idx >= shard_count {
            return (Vec::new(), Vec::new());
        }

        if let Some(frame) = self.pending.get(&shard.frame_id)
            && !frame.meta_matches(
            shard.whole_frame_fec,
            shard_count,
            fec_group_size,
            fec_count,
            shard.is_keyframe,
            shard.codec,
            shard.capture_ts_us,
        ) {
            return (Vec::new(), Vec::new());
        }
        // 交付后到达的冗余包仍是有效的网络样本，不能误算成丢包。
        let accepted = self.accepts_frame_id(shard.frame_id, shard.is_keyframe, now);
        let late = self.last_delivered_frame.is_some_and(|last| last.wrapping_sub(shard.frame_id) <= MAX_FRAME_ID_AHEAD);
        if !accepted && !late { return (Vec::new(), Vec::new()); }
        if !shard.is_retransmit { self.record_primary_seq(shard.seq, now); }
        if !accepted { return (Vec::new(), Vec::new()); }
        let is_new = !self.pending.contains_key(&shard.frame_id);
        let (shard_frame, shard_key) = (shard.frame_id, shard.is_keyframe);
        let frame = self.pending.entry(shard.frame_id).or_insert_with(|| {
            PendingFrame::new(
                shard.frame_id,
                shard.capture_ts_us,
                shard.codec,
                shard.is_keyframe,
                shard.whole_frame_fec,
                fec_group_size,
                shard_count,
                fec_count,
                now,
            )
        });

        if frame.slots[shard_idx].shard.is_some() {
            if shard.is_retransmit {
                // 补发的包到了，但原来那个包其实已经到了：这次补发是白要的
                self.packets_rtx_unneeded += 1;
            }
        } else {
            if shard.is_retransmit {
                self.packets_recovered_rtx += 1;
            }
            frame.fill(shard_idx, shard);
            frame.last_progress = now;
            if shard_idx > frame.highest_shard_seen {
                frame.highest_shard_seen = shard_idx;
            }
            let group_idx = frame.group_of(shard_idx);
            let rec = frame.try_recover_group(group_idx);
            self.packets_recovered_fec += rec as u64;
        }
        if is_new {
            self.note_new_frame(shard_frame, shard_key);
            self.enforce_pending_cap(now);
        }

        self.tick(now)
    }

    pub fn push_fec(&mut self, fec: VideoFec, now: Instant) -> (Vec<CompletedFrame>, Vec<VideoNack>) {
        let shard_count = fec.shard_count as usize;
        let group_idx = fec.group_idx as usize;
        let fec_count = fec.fec_count as usize;
        let fec_group_size = fec.fec_group_size as usize;
        if !layout_is_valid(shard_count, fec_group_size, fec_count) || group_idx >= fec_count {
            return (Vec::new(), Vec::new());
        }

        if let Some(frame) = self.pending.get(&fec.frame_id)
            && !frame.meta_matches(
            fec.whole_frame_fec,
            shard_count,
            fec_group_size,
            fec_count,
            fec.is_keyframe,
            fec.codec,
            fec.capture_ts_us,
        ) {
            return (Vec::new(), Vec::new());
        }
        // 交付后到达的冗余包仍是有效的网络样本，不能误算成丢包。
        let accepted = self.accepts_frame_id(fec.frame_id, fec.is_keyframe, now);
        let late = self.last_delivered_frame.is_some_and(|last| last.wrapping_sub(fec.frame_id) <= MAX_FRAME_ID_AHEAD);
        if !accepted && !late { return (Vec::new(), Vec::new()); }
        self.record_primary_seq(fec.seq, now);
        if !accepted { return (Vec::new(), Vec::new()); }
        let is_new = !self.pending.contains_key(&fec.frame_id);
        let (fec_frame, fec_key) = (fec.frame_id, fec.is_keyframe);
        let frame = self.pending.entry(fec.frame_id).or_insert_with(|| {
            PendingFrame::new(
                fec.frame_id,
                fec.capture_ts_us,
                fec.codec,
                fec.is_keyframe,
                fec.whole_frame_fec,
                fec_group_size,
                shard_count,
                fec_count,
                now,
            )
        });

        if frame.fecs.get(group_idx).is_some_and(Option::is_none) {
            let (group, group_end) = if frame.blocks > 0 {
                // 冗余包排在全部数据包后面：收到一个，就说明数据包都已经发过了
                (group_idx % frame.blocks, frame.shard_count)
            } else {
                (group_idx, ((group_idx + 1) * frame.fec_group_size).min(frame.shard_count))
            };
            frame.highest_fec_group_end = frame.highest_fec_group_end.max(group_end);
            frame.fecs[group_idx] = Some(fec);
            frame.last_progress = now;
            let rec = frame.try_recover_group(group);
            if frame.blocks > 0 && group_idx + 1 == fec_count {
                // 冗余包到齐了还补不上：不用等下一轮扫描，马上看要不要请求补发。
                // 前面还有没到的，可能只是乱序，和数据包缺口一样先等一小会儿
                frame.next_gap_scan = frame.fecs.iter().any(Option::is_none).then(|| now + REORDER_WAIT);
            }
            self.packets_recovered_fec += rec as u64;
        }
        if is_new {
            self.note_new_frame(fec_frame, fec_key);
            self.enforce_pending_cap(now);
        }

        self.tick(now)
    }

    fn note_new_frame(&mut self, id: u32, key: bool) {
        // 同一张关键帧只数一次，被清掉后又收到它的包也不重复
        if key && self.newest_keyframe.is_none_or(|last| (id.wrapping_sub(last) as i32) > 0) {
            self.newest_keyframe = Some(id);
            self.failed_keyframes += 1;
        }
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
            self.stall_resumed_at = Some(now);
        }
        // 刚从卡顿里醒来：缓冲里可能还有没读的包，这段时间内不放弃任何帧
        let in_stall_grace = self
            .stall_resumed_at
            .is_some_and(|t| now.saturating_duration_since(t) < SELF_STALL);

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
                        self.record_window(now, 0, 0, missing);
                    }
                }
            }
        }

        // 先按顺序交付队头已收齐的帧，以及已超时的陈旧残缺帧清理
        while let Some(&head_id) = self.pending.keys().next() {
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
                if gap && !head.is_keyframe && self.can_keep(head_id, now) {
                    // 整帧没到：已经在请求补发，给它两个来回
                    if !in_stall_grace && head_age >= self.tail_wait() + self.report_after() {
                        self.report_stuck(head_id, now);
                    }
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
                    self.failed_keyframes = 0;
                    self.awaiting_keyframe_since = None;
                    self.need_keyframe = false;
                    self.reported = None;
                }
                if self.awaiting_keyframe_since.is_none() && self.reported.take().is_some() {
                    // 补齐了：还没发出去的关键帧请求也不用发了
                    self.need_keyframe = false;
                }
                if self.awaiting_keyframe_since.is_some() {
                    // 参考帧已损坏：不送解码，等关键帧
                    self.frames_skipped += 1;
                    continue;
                }
                self.last_delivery = Some(now);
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
            // "多久没有新包"不把自己卡住的时间算进去
            let idle = now.saturating_duration_since(self.idle_since(head));
            let give_up = if in_stall_grace {
                false
            } else if patient {
                head_age >= KEYFRAME_PATIENCE
            } else {
                head_age >= MAX_INCOMPLETE_AGE
                    || (idle >= self.incomplete_timeout(has_newer_complete, head.shard_count - head.received_shards)
                        && !self.retry_in_flight(head, idle, now))
            };
            if give_up && !patient && self.can_keep(head_id, now) {
                if idle >= self.report_after() {
                    self.report_stuck(head_id, now);
                }
                break;
            }
            if give_up {
                let dropped = self.pending.remove(&head_id).unwrap();
                let missing = dropped.shard_count.saturating_sub(dropped.received_shards) as u64;
                self.frames_dropped += 1;
                self.record_window(now, 0, 0, missing);
                self.last_delivered_frame = Some(head_id);
                self.mark_damaged(now);
                continue;
            }
            break;
        }

        // 为仍未完成的帧收集 NACK；若已有更新帧到达，则把旧帧扫描范围拉满到末尾。
        // 没有更新帧（例如事件驱动采集、画面静止）时，尾部几片连同最后一组 FEC 一起丢了的话，
        // 接收前沿永远到不了帧尾：这一帧已经有一会儿没有新包到，也把范围拉满，
        // 否则只能干等超时（P 帧被丢掉再要关键帧，关键帧要卡 1.5 秒）。
        let tail_wait = self.tail_wait();
        let newest_id = self.pending.keys().next_back().copied();
        let stall_resumed_at = self.stall_resumed_at;
        for (&id, frame) in &mut self.pending {
            if frame.is_complete() {
                continue;
            }
            let has_newer = newest_id.is_some_and(|n| n > id);
            let idle_since = Self::idle_since_with(stall_resumed_at, frame);
            let force_since = if now.saturating_duration_since(idle_since) >= tail_wait {
                // 已经等够了：尾部缺口不再额外等乱序
                Some(idle_since)
            } else if has_newer {
                Some(now)
            } else {
                None
            };
            nacks.extend(frame.collect_nacks(now, self.nack_cooldown, force_since));
        }

        self.nack_lost_frames(now, &mut nacks);
        self.prune_window(now);
        (delivered, nacks)
    }

    /// 判断一帧"多久没有新包"的起点：最近一次收到它的包，但不早于卡顿醒来的时刻。
    fn idle_since(&self, frame: &PendingFrame) -> Instant {
        Self::idle_since_with(self.stall_resumed_at, frame)
    }

    fn idle_since_with(stall_resumed_at: Option<Instant>, frame: &PendingFrame) -> Instant {
        match stall_resumed_at {
            Some(t) => frame.last_progress.max(t),
            None => frame.last_progress,
        }
    }

    /// 有没有一个关键帧正在接收、还没收齐也还没放弃。这段时间不要再请求新的关键帧。
    pub fn keyframe_in_progress(&self, now: Instant) -> bool {
        self.pending.values().any(|f| {
            f.is_keyframe && !f.is_complete() && now.saturating_duration_since(f.first_seen) < KEYFRAME_PATIENCE
                // 很久没有新分片：多半补不回来了，允许再要一张。这张仍然留着，万一补齐了照样用
                && now.saturating_duration_since(self.idle_since(f)) < KEYFRAME_DEAD_AFTER.max(self.repair_wait * 3)
        })
    }

    /// 上次收齐关键帧之后，有几张关键帧只收到一部分（不同的关键帧才算，等太久已经放弃的也算）。
    /// 一片都没收到的不算：那是断网。正在接收的那张也在内，所以要在
    /// [`Self::keyframe_in_progress`] 为假时才能当成失败的张数。
    pub fn failed_keyframes(&self) -> u32 {
        self.failed_keyframes
    }

    /// 换了分辨率，之前失败的不算数了。
    pub fn forget_failed_keyframes(&mut self) {
        self.failed_keyframes = 0;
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
    use crate::fec::{FecPlan, packetize_bytes};

    /// 缓存按这个请求补发出来的分片（发送队列不设限）。
    pub(super) fn resend(cache: &mut FrameSendCache, nack: &VideoNack) -> Vec<VideoShard> {
        let mut out = Vec::new();
        cache.retransmit(nack, |shard| {
            out.push(shard);
            true
        });
        out
    }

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
        let (shards, fecs) = packetize_frame(1, 1000, Codec::H264, true, &payload, 1000, &mut seq).unwrap();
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
        let (shards, fecs) = packetize_frame(1, 1000, Codec::H264, true, &payload, 1000, &mut seq).unwrap();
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
            for rtx in resend(&mut cache, &nack) {
                let (done, _) = reassembler.push_shard(rtx, t1);
                delivered.extend(done);
            }
        }
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].payload, payload);
        assert!(reassembler.stats(t1).packets_recovered_rtx >= 1);
    }

    /// 先收齐一个关键帧，结束会话开头"等关键帧"的状态（那时对关键帧本来就多等，会掩盖别的逻辑）。
    fn start_with_keyframe(r: &mut FrameReassembler, seq: &mut u32, now: Instant) {
        let (s, f) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 2000], 1000, seq).unwrap();
        assert_eq!(deliver_all(r, s, f, now).len(), 1);
        assert!(r.awaiting_keyframe_since().is_none());
    }

    #[test]
    fn newer_delta_waits_for_one_wan_repair_without_delaying_healthy_frames() {
        let ms = Duration::from_millis;
        let now = Instant::now();
        let mut rx = FrameReassembler::new(ms(30));
        rx.set_rtt(ms(36));
        let mut seq = 1;
        start_with_keyframe(&mut rx, &mut seq, now);
        let (s, f) = packetize_frame(2, 0, Codec::H264, false, &[2; 5000], 1000, &mut seq).unwrap();
        let mut cache = FrameSendCache::default();
        cache.insert(2, s.clone(), now);
        // 同组缺两片，单靠冗余无法恢复。下一帧先到了，旧逻辑会在 15 ms 后放弃。
        for i in [0, 2, 4] {
            rx.push_shard(s[i].clone(), now);
        }
        rx.push_fec(f[0].clone(), now);
        let (_, nacks) = rx.tick(now + ms(5));
        assert_eq!(nacks.len(), 1);
        let (s, f) = packetize_frame(3, 0, Codec::H264, false, &[3; 1200], 1000, &mut seq).unwrap();
        assert!(deliver_all(&mut rx, s, f, now + ms(17)).is_empty());
        rx.tick(now + ms(30));
        assert!(!rx.take_keyframe_request());
        let repair = resend(&mut cache, &nacks[0]).remove(0);
        let (frames, _) = rx.push_shard(repair, now + ms(41));
        assert_eq!(frames.iter().map(|f| f.frame_id).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(frames[0].payload.as_ref(), &[2; 5000]);
        let (s, f) = packetize_frame(4, 0, Codec::H264, false, &[4; 900], 1000, &mut seq).unwrap();
        assert_eq!(deliver_all(&mut rx, s, f, now + ms(42)).len(), 1);
        let stats = rx.stats(now + ms(42));
        assert_eq!((stats.frames_dropped, stats.frames_skipped), (0, 0));
        assert_eq!((stats.packets_recovered_rtx, stats.packets_recovered_fec), (1, 1));
    }

    #[test]
    fn second_repair_can_save_a_small_gap_but_cannot_extend_its_own_deadline() {
        let ms = Duration::from_millis;
        let now = Instant::now();
        for arrives in [true, false] {
            let mut rx = FrameReassembler::new(ms(30));
            rx.set_rtt(ms(40));
            let mut seq = 1;
            start_with_keyframe(&mut rx, &mut seq, now);
            let (s, _) = packetize_frame(2, 0, Codec::H264, false, &[2; 3000], 1000, &mut seq).unwrap();
            let mut cache = FrameSendCache::default();
            cache.insert(2, s.clone(), now);
            rx.push_shard(s[0].clone(), now);
            rx.push_shard(s[2].clone(), now);
            let (s, f) = packetize_frame(3, 0, Codec::H264, false, &[3; 900], 1000, &mut seq).unwrap();
            assert!(deliver_all(&mut rx, s, f, now).is_empty());
            let (_, first) = rx.tick(now + ms(5));
            assert_eq!(first.len(), 1);
            rx.tick(now + ms(25));
            let (_, second) = rx.tick(now + ms(45));
            assert_eq!(second.len(), 1);
            for at in [60, 75] {
                rx.tick(now + ms(at));
                assert!(!rx.take_keyframe_request());
            }
            if arrives {
                let repair = resend(&mut cache, &second[0]).remove(0);
                let (frames, _) = rx.push_shard(repair, now + ms(90));
                assert_eq!(frames.iter().map(|f| f.frame_id).collect::<Vec<_>>(), [2, 3]);
                assert_eq!(rx.stats(now + ms(90)).frames_dropped, 0);
            } else {
                rx.tick(now + ms(90));
                rx.tick(now + ms(109));
                assert!(!rx.take_keyframe_request());
                rx.tick(now + ms(110));
                assert!(rx.take_keyframe_request());
                assert!(rx.awaiting_keyframe_since().is_some());
                assert_eq!(rx.stats(now + ms(110)).frames_dropped, 0);
                // 已经要了关键帧，补发却晚到了：照样接着放
                let repair = resend(&mut cache, &second[0]).remove(0);
                let (frames, _) = rx.push_shard(repair, now + ms(130));
                assert_eq!(frames.iter().map(|f| f.frame_id).collect::<Vec<_>>(), [2, 3]);
                assert!(rx.awaiting_keyframe_since().is_none());
            }
        }
    }

    #[test]
    fn repair_window_is_bounded_and_does_not_delay_unrecoverable_gaps() {
        let ms = Duration::from_millis;
        let now = Instant::now();
        let mut rx = FrameReassembler::new(ms(30));
        let mut seq = 1;
        start_with_keyframe(&mut rx, &mut seq, now);
        for rtt in [1, 6, 8] {
            rx.set_rtt(ms(rtt));
            assert_eq!(rx.incomplete_timeout(true, 2), ms(15));
        }
        rx.set_rtt(ms(350));
        assert_eq!(rx.incomplete_timeout(true, 100), ms(15));
        assert_eq!(rx.incomplete_timeout(false, 100), ms(30));
        let (s, _) = packetize_frame(2, 0, Codec::H264, false, &[2; 3000], 1000, &mut seq).unwrap();
        rx.push_shard(s[0].clone(), now);
        // 往返 350 ms：补发不可能在 90 ms 内回来，这时要关键帧只会白发一张
        for i in 1..=34 {
            rx.tick(now + ms(10 * i));
            assert!(!rx.take_keyframe_request());
        }
        rx.tick(now + ms(350));
        assert!(rx.take_keyframe_request());
        // 要了关键帧也先留着，到时限才真正丢掉
        assert_eq!(rx.stats(now + ms(350)).frames_dropped, 0);
        for i in 36..=185 {
            rx.tick(now + ms(10 * i));
        }
        assert_eq!(rx.stats(now + ms(1850)).frames_dropped, 1);
        assert_eq!(rx.incomplete_timeout(true, 1), ms(15));
        rx.set_jitter_timeout(Duration::ZERO);
        assert_eq!(rx.incomplete_timeout(false, 1), Duration::ZERO);
    }

    /// 控制端自己卡了 60 ms：这期间 P 帧的后半截还在接收缓冲里，恢复后不能先把它判成超时丢掉。
    /// 醒来后 10 ms 定时器会连发补上错过的 tick，读缓冲里的每个包也都会推进一次：
    /// 保护只管第一次推进的话，第二次推进就把帧丢了。
    #[test]
    fn does_not_drop_a_frame_while_we_ourselves_were_stalled() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut r = FrameReassembler::new(ms(30));
        let mut seq = 1u32;
        start_with_keyframe(&mut r, &mut seq, t0);
        let (shards, _) = packetize_frame(2, 0, Codec::H264, false, &[2u8; 5000], 1000, &mut seq).unwrap();
        assert!(shards.len() >= 3);
        r.push_shard(shards[0].clone(), t0);
        r.tick(t0 + ms(10));
        // 卡住 60 ms 后定时器连发补 tick
        for at in [70, 70, 71] {
            let (done, _) = r.tick(t0 + ms(at));
            assert!(done.is_empty());
        }
        assert_eq!(r.stats(t0 + ms(71)).frames_dropped, 0);
        // 再把缓冲里的包一个个读进来：帧照样收齐
        let mut done = Vec::new();
        for s in &shards[1..] {
            done.extend(r.push_shard(s.clone(), t0 + ms(72)).0);
        }
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].frame_id, 2);
        let st = r.stats(t0 + ms(72));
        assert_eq!(st.frames_dropped, 0);
        assert_eq!(st.self_stalls, 1);
    }

    /// 卡顿保护不是永久的：醒来后真的再也没有包到，过了抖动窗口照样放弃。
    #[test]
    fn stall_protection_expires() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut r = FrameReassembler::new(ms(30));
        let mut seq = 1u32;
        start_with_keyframe(&mut r, &mut seq, t0);
        let (shards, _) = packetize_frame(2, 0, Codec::H264, false, &[2u8; 5000], 1000, &mut seq).unwrap();
        r.push_shard(shards[0].clone(), t0);
        r.tick(t0 + ms(10));
        r.tick(t0 + ms(70)); // 卡过
        for at in [80, 90] {
            r.tick(t0 + ms(at));
        }
        assert!(!r.take_keyframe_request(), "醒来后不足一个抖动窗口，不该放弃");
        for at in [100, 110] {
            r.tick(t0 + ms(at));
        }
        assert!(r.take_keyframe_request());
    }

    /// 帧尾几片连同最后一组 FEC 一起丢了、又没有更新的帧（事件驱动采集，画面静止）：
    /// 接收前沿到不了帧尾，也要在等一会儿后请求补发尾部，而不是干等超时。
    #[test]
    fn lost_tail_is_nacked_without_newer_frame() {
        let ms = Duration::from_millis;
        // 播放缓冲再长，也不能拖着不请求补发
        for (is_keyframe, jitter) in [(false, 30), (true, 30), (false, 270), (true, 480)] {
            let t0 = Instant::now();
            let mut r = FrameReassembler::new(ms(jitter));
            let mut seq = 1u32;
            let mut cache = FrameSendCache::default();
            let fid = if is_keyframe {
                1
            } else {
                start_with_keyframe(&mut r, &mut seq, t0);
                2
            };
            let payload = vec![3u8; 40_000];
            let (shards, fecs) = packetize_frame(fid, 0, Codec::H264, is_keyframe, &payload, 1000, &mut seq).unwrap();
            assert_eq!(shards.len(), 40);
            cache.insert(fid, shards.clone(), t0);
            let last_group = fecs.len() - 1;
            let mut nacks = Vec::new();
            // 最后两片和最后一组的 FEC 丢了
            for s in &shards[..38] {
                nacks.extend(r.push_shard(s.clone(), t0).1);
            }
            for f in &fecs[..last_group] {
                nacks.extend(r.push_fec(f.clone(), t0).1);
            }
            for at in [5, 10, 15, 20] {
                nacks.extend(r.tick(t0 + ms(at)).1);
            }
            let asked: Vec<u16> = nacks.iter().flat_map(|n| n.missing_shards.clone()).collect();
            assert_eq!(asked, vec![38, 39], "keyframe={is_keyframe}: 尾部缺片要请求补发");
            let mut done = Vec::new();
            for n in &nacks {
                for rtx in resend(&mut cache, n) {
                    done.extend(r.push_shard(rtx, t0 + ms(25)).0);
                }
            }
            assert_eq!(done.len(), 1, "keyframe={is_keyframe}");
            assert_eq!(done[0].payload, payload);
            assert_eq!(r.stats(t0 + ms(25)).frames_dropped, 0);
        }
    }

    /// 还在陆续收到包（主机限速发送中）时不该提前请求补发尾部。
    #[test]
    fn tail_is_not_nacked_while_shards_keep_arriving() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut r = FrameReassembler::new(ms(30));
        let mut seq = 1u32;
        start_with_keyframe(&mut r, &mut seq, t0);
        let (shards, _) = packetize_frame(2, 0, Codec::H264, false, &vec![1u8; 40_000], 1000, &mut seq).unwrap();
        let mut nacks = Vec::new();
        for (i, s) in shards.into_iter().enumerate() {
            let at = t0 + ms(2 * i as u64);
            nacks.extend(r.push_shard(s, at).1);
            nacks.extend(r.tick(at).1);
        }
        assert!(nacks.is_empty(), "按节奏到达的包不应触发 NACK: {nacks:?}");
    }

    /// 异常的 FEC 参数不能拿去分配内存：fec_count 必须与分片数、分组大小一致，分组大小不能为 0。
    #[test]
    fn bogus_fec_layout_is_rejected() {
        let now = Instant::now();
        let mut seq = 1u32;
        let (shards, fecs) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 100], 1000, &mut seq).unwrap();

        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut bad = shards[0].clone();
        bad.fec_count = u16::MAX;
        r.push_shard(bad, now);
        assert!(r.pending.is_empty(), "fec_count=65535 必须丢弃");

        let mut bad = shards[0].clone();
        bad.fec_group_size = 0;
        bad.fec_count = 1;
        r.push_shard(bad, now);
        assert!(r.pending.is_empty(), "fec_group_size=0 必须丢弃");

        let mut bad = fecs[0].clone();
        bad.fec_count = u16::MAX;
        bad.group_idx = 100;
        r.push_fec(bad, now);
        assert!(r.pending.is_empty(), "FEC 包的 fec_count 不一致必须丢弃");

        // 正常的包照样能用
        let (done, _) = r.push_shard(shards[0].clone(), now);
        assert_eq!(done.len(), 1);
    }

    /// 同一帧后续分片的元数据与首片不一致时丢弃，不能混进这一帧。
    #[test]
    fn shard_with_inconsistent_metadata_is_dropped() {
        let now = Instant::now();
        let mut seq = 1u32;
        let (shards, _) = packetize_frame(1, 77, Codec::H264, true, &[1u8; 3000], 1000, &mut seq).unwrap();
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        r.push_shard(shards[0].clone(), now);
        let mut bad_kf = shards[1].clone();
        bad_kf.is_keyframe = false;
        let mut bad_codec = shards[1].clone();
        bad_codec.codec = Codec::Hevc;
        let mut bad_ts = shards[1].clone();
        bad_ts.capture_ts_us = 78;
        for bad in [bad_kf, bad_codec, bad_ts] {
            r.push_shard(bad, now);
            assert_eq!(r.pending[&1].received_shards, 1);
        }
        r.push_shard(shards[1].clone(), now);
        let (done, _) = r.push_shard(shards[2].clone(), now);
        assert_eq!(done.len(), 1);
    }

    /// 大量帧都声称有最多的分片时，重组器预留的槽位总量有上限（防内存被撑爆）。
    #[test]
    fn pending_slot_budget_is_bounded() {
        let now = Instant::now();
        let mut seq = 1u32;
        let (shards, _) = packetize_frame(1, 0, Codec::H264, false, &[1u8; 10], 1000, &mut seq).unwrap();
        let mut r = FrameReassembler::new(Duration::from_secs(60));
        let shard_count = MAX_SHARDS_PER_FRAME as u16;
        for fid in 1..=MAX_PENDING_FRAMES as u32 {
            let mut s = shards[0].clone();
            s.frame_id = fid;
            s.shard_count = shard_count;
            s.fec_group_size = 1;
            s.fec_count = shard_count;
            r.push_shard(s, now);
        }
        let total: usize = r.pending.values().map(PendingFrame::slot_count).sum();
        assert!(total <= MAX_PENDING_SLOTS, "pending slots {total}");
        assert!(!r.pending.is_empty());
    }

    fn scan_steps() -> u64 {
        scan_counter::get()
    }

    /// 热路径复杂度：一帧 1500 片，每来一片都推进一次状态机。旧实现每次从 0 扫到接收前沿，
    /// 累计约 112 万次；现在每片摊还 O(1)（有缺口时与缺片数成正比）。
    #[test]
    fn reassembly_scan_is_linear_in_shard_count() {
        const N: usize = 1500;
        let ms = Duration::from_millis;
        for lost in [&[][..], &[1usize, 2][..]] {
            let t0 = Instant::now();
            let mut r = FrameReassembler::new(ms(30));
            let mut seq = 1u32;
            start_with_keyframe(&mut r, &mut seq, t0);
            let payload = vec![9u8; N * 1000];
            let (shards, fecs) = packetize_frame(2, 0, Codec::H264, false, &payload, 1000, &mut seq).unwrap();
            assert_eq!(shards.len(), N);
            let mut cache = FrameSendCache::default();
            cache.insert(2, shards.clone(), t0);

            let before = scan_steps();
            let mut done = Vec::new();
            let mut nacks = Vec::new();
            for (i, s) in shards.into_iter().enumerate() {
                if lost.contains(&i) {
                    continue;
                }
                let at = t0 + Duration::from_micros(10 * i as u64);
                let (d, n) = r.push_shard(s, at);
                done.extend(d);
                nacks.extend(n);
            }
            for f in fecs.into_iter().skip(1) {
                let (d, n) = r.push_fec(f, t0 + ms(15));
                done.extend(d);
                nacks.extend(n);
            }
            nacks.extend(r.tick(t0 + ms(20)).1);
            for n in &nacks {
                for rtx in resend(&mut cache, n) {
                    done.extend(r.push_shard(rtx, t0 + ms(22)).0);
                }
            }
            done.extend(r.tick(t0 + ms(23)).0);
            let steps = scan_steps() - before;
            assert_eq!(done.len(), 1, "lost={lost:?}");
            assert_eq!(done[0].payload, payload);
            // 不丢包约 1×N；缺 2 片时每次推进还要看这 2 个缺口（及组内计数），约 5×N。旧实现约 N²/2。
            assert!(steps <= (8 * N) as u64, "lost={lost:?}: {steps} scan steps for {N} shards");
        }
    }

    /// 正常每 10 ms 检查一次时，真的缺包、很久没有新包到，照样按原来的时间放弃。
    #[test]
    fn still_gives_up_on_a_stuck_frame_when_running_normally() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut r = FrameReassembler::new(ms(30));
        let mut seq = 1u32;
        // 先收齐一个关键帧（会话开头等关键帧时对关键帧本来就多等）
        let (key, _) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 2000], 1000, &mut seq).unwrap();
        for s in key {
            r.push_shard(s, t0);
        }
        let (shards, _) = packetize_frame(2, 0, Codec::H264, false, &[2u8; 5000], 1000, &mut seq).unwrap();
        r.push_shard(shards[0].clone(), t0);
        for i in 1..=5 {
            r.tick(t0 + ms(10 * i));
        }
        assert!(r.take_keyframe_request());
        assert!(r.awaiting_keyframe_since().is_some());
        // 只请求一次；补不齐的话到时限才丢
        for i in 6..=160 {
            r.tick(t0 + ms(10 * i));
            assert_eq!(r.take_keyframe_request(), i == 153, "{i}");
        }
        assert_eq!(r.stats(t0 + ms(1600)).frames_dropped, 1);
    }

    #[test]
    fn mismatched_shard_layout_is_ignored_without_panic() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let (shards, _) = packetize_frame(7, 0, Codec::H264, true, &[1u8; 1500], 1000, &mut seq).unwrap();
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
        let (shards, _) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 100], 1000, &mut seq).unwrap();
        let mut bad = shards[0].clone();
        bad.shard_count = u16::MAX;
        bad.shard_idx = 3;
        r.push_shard(bad, Instant::now());
        assert!(r.pending.is_empty());
    }

    #[test]
    fn wholly_lost_frame_is_repaired_without_a_keyframe() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut r = FrameReassembler::new(ms(30));
        r.set_rtt(ms(40));
        let mut seq = 1u32;
        start_with_keyframe(&mut r, &mut seq, t0);
        let mut cache = FrameSendCache::default();
        let (s, _) = packetize_frame(2, 0, Codec::H264, false, &[2; 1800], 1000, &mut seq).unwrap();
        cache.insert(2, s, t0);
        let (s, f) = packetize_frame(3, 0, Codec::H264, false, &[3; 900], 1000, &mut seq).unwrap();
        assert!(deliver_all(&mut r, s, f, t0).is_empty());
        let (_, nacks) = r.tick(t0 + ms(5));
        assert_eq!(nacks.iter().map(|n| n.frame_id).collect::<Vec<_>>(), [2]);
        // 一个往返之内不重复要
        assert!(r.tick(t0 + ms(20)).1.is_empty());
        let repairs = resend(&mut cache, &nacks[0]);
        assert_eq!(repairs.len(), 2);
        let mut got = Vec::new();
        for s in repairs {
            got.extend(r.push_shard(s, t0 + ms(45)).0);
        }
        assert_eq!(got.iter().map(|f| f.frame_id).collect::<Vec<_>>(), [2, 3]);
        assert!(!r.take_keyframe_request());
        assert_eq!(r.stats(t0 + ms(45)).frames_dropped, 0);
    }

    /// 流畅模式在往返很长的丢包线路上把缓冲加长到够等一次补发：补发回来之前，
    /// 不能因为后面攒的帧多就丢帧，也不能重复请求补发或者去要关键帧。
    #[test]
    fn long_playout_buffer_waits_for_one_repair_at_any_frame_rate() {
        let ms = Duration::from_millis;
        for (fps, rtt, whole_frame_lost) in [120, 144, 60]
            .into_iter()
            .flat_map(|fps| [260, 300, 360, 410].map(|rtt| (fps, rtt)))
            .flat_map(|(fps, rtt)| [(fps, rtt, false), (fps, rtt, true)])
        {
            let case = format!("{fps} fps, rtt {rtt}, whole {whole_frame_lost}");
            let t0 = Instant::now();
            let mut r = FrameReassembler::new(ms(30));
            r.set_rtt(ms(rtt));
            // 缓冲后来才加长，补发的时限也要跟着变
            r.set_jitter_timeout(ms(30 + rtt + 40));
            let mut seq = 1u32;
            start_with_keyframe(&mut r, &mut seq, t0);
            let mut cache = FrameSendCache::default();
            let (s, _) = packetize_frame(2, 0, Codec::H264, false, &[2; 3000], 1000, &mut seq).unwrap();
            cache.insert(2, s.clone(), t0);
            if !whole_frame_lost {
                r.push_shard(s[0].clone(), t0);
            }
            let (mut next_id, mut requests, mut repairs, mut delivered) = (3u32, 0, Vec::new(), Vec::new());
            for at in (0..rtt + 30).step_by(5) {
                let now = t0 + ms(at);
                let mut frames = Vec::new();
                for (_, s) in repairs.extract_if(.., |(due, _)| *due <= at) {
                    frames.extend(r.push_shard(s, now).0);
                }
                let (f, mut nacks) = r.tick(now);
                frames.extend(f);
                while u64::from(next_id - 2) * 1000 <= at * fps {
                    let (s, _) = packetize_frame(next_id, 0, Codec::H264, false, &[3; 900], 1000, &mut seq).unwrap();
                    let (f, n) = r.push_shard(s[0].clone(), now);
                    frames.extend(f);
                    nacks.extend(n);
                    next_id += 1;
                }
                for nack in nacks {
                    assert_eq!(nack.frame_id, 2, "{case}");
                    requests += 1;
                    repairs.extend(resend(&mut cache, &nack).into_iter().map(|s| (at + rtt, s)));
                }
                assert!(!r.take_keyframe_request(), "{case}: 第 {at} 毫秒要了关键帧");
                delivered.extend(frames.iter().map(|f| f.frame_id));
            }
            assert_eq!(requests, 1, "{case}");
            assert_eq!(delivered, (2..next_id).collect::<Vec<_>>(), "{case}");
            assert_eq!(r.stats(t0 + ms(rtt + 30)).frames_dropped, 0, "{case}");
        }
    }

    #[test]
    fn kept_frames_are_bounded_so_the_decoder_is_not_flooded() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut r = FrameReassembler::new(ms(30));
        r.set_rtt(ms(40));
        let mut seq = 1u32;
        start_with_keyframe(&mut r, &mut seq, t0);
        let (s, _) = packetize_frame(2, 0, Codec::H264, false, &[2; 3000], 1000, &mut seq).unwrap();
        r.push_shard(s[0].clone(), t0);
        for id in 3..60u32 {
            let at = t0 + ms(u64::from(id) * 16);
            r.tick(at - ms(8));
            let (s, f) = packetize_frame(id, 0, Codec::H264, false, &[3; 900], 1000, &mut seq).unwrap();
            assert!(deliver_all(&mut r, s, f, at).is_empty());
            assert!(r.pending.len() <= MAX_KEPT_COMPLETE + 2, "{id}: {}", r.pending.len());
        }
        // 超出后按老规矩处理：跳过这些帧，等关键帧
        assert!(r.take_keyframe_request());
        assert!(r.stats(t0 + ms(1000)).frames_skipped > 0);
    }

    #[test]
    fn failed_keyframes_count_each_one_once_until_one_completes() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let t0 = Instant::now();
        let mut seq = 1;
        let mut key = |id| packetize_frame(id, 10, Codec::H264, true, &[7u8; 6400], 64, &mut seq).unwrap().0;
        let first = key(1);
        for (i, s) in first.iter().take(40).enumerate() {
            r.push_shard(s.clone(), t0 + Duration::from_millis(i as u64));
        }
        // 只有一张，等多久、问多少次都是一张
        for ms in (50..1400).step_by(10) {
            r.tick(t0 + Duration::from_millis(ms));
            assert_eq!(r.failed_keyframes(), 1);
        }
        // 等太久放弃了也仍然算，迟到的包不重复数
        let mut now = t0 + KEYFRAME_PATIENCE;
        for _ in 0..10 {
            now += Duration::from_millis(10);
            r.tick(now);
        }
        assert!(r.pending.is_empty());
        r.push_shard(first[50].clone(), now);
        assert_eq!(r.failed_keyframes(), 1);
        r.push_shard(key(2)[0].clone(), now);
        assert_eq!(r.failed_keyframes(), 2);
        // 收齐一张就重新数
        let done: Vec<_> = key(3).into_iter().flat_map(|s| r.push_shard(s, now).0).collect();
        assert_eq!((done.len(), r.failed_keyframes()), (1, 0));
    }

    #[test]
    fn stalled_keyframe_allows_another_request_but_can_still_complete() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut r = FrameReassembler::new(ms(30));
        r.set_rtt(ms(20));
        let mut seq = 1u32;
        let (s, _) = packetize_frame(1, 0, Codec::H264, true, &[1; 5000], 1000, &mut seq).unwrap();
        for x in &s[..3] {
            r.push_shard(x.clone(), t0);
        }
        for i in 1..=30 {
            r.tick(t0 + ms(10 * i));
            assert_eq!(r.keyframe_in_progress(t0 + ms(10 * i)), i < 20, "{i}");
        }
        let mut got = Vec::new();
        for x in &s[3..] {
            got.extend(r.push_shard(x.clone(), t0 + ms(310)).0);
        }
        assert_eq!(got.len(), 1);
        assert!(r.awaiting_keyframe_since().is_none());
    }

    #[test]
    fn whole_lost_frame_triggers_skip_and_keyframe_request() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let t0 = Instant::now();
        let (s, f) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 900], 1000, &mut seq).unwrap();
        assert_eq!(deliver_all(&mut r, s, f, t0).len(), 1);
        assert!(r.awaiting_keyframe_since().is_none());

        // 帧 2 的所有包全丢
        let _lost = packetize_frame(2, 0, Codec::H264, false, &[2u8; 900], 1000, &mut seq).unwrap();
        // 帧 3 完整到达：在宽限期内先等待
        let (s3, f3) = packetize_frame(3, 0, Codec::H264, false, &[3u8; 900], 1000, &mut seq).unwrap();
        assert!(deliver_all(&mut r, s3, f3, t0).is_empty());
        // 宽限期过后判定帧 2 整帧丢失：帧 3 不交付，并请求关键帧
        let (done, _) = r.tick(t0 + Duration::from_millis(20));
        assert!(done.is_empty(), "frame depending on a lost frame must not be decoded");
        assert!(r.take_keyframe_request());
        assert!(r.awaiting_keyframe_since().is_some());

        // 更多 P 帧仍不交付，直到关键帧到达
        let (s4, f4) = packetize_frame(4, 0, Codec::H264, false, &[4u8; 900], 1000, &mut seq).unwrap();
        assert!(deliver_all(&mut r, s4, f4, t0).is_empty());
        let (s5, f5) = packetize_frame(5, 0, Codec::H264, true, &[5u8; 900], 1000, &mut seq).unwrap();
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
        let (s, f) = packetize_frame(1, 0, Codec::H264, false, &[1u8; 500], 1000, &mut seq).unwrap();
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
        let (shards, fecs) = packetize_frame(1, 0, Codec::Hevc, true, &vec![1u8; 4000], 1000, &mut seq).unwrap();
        assert_eq!(deliver_all(&mut r, shards, fecs, t0).len() + r.tick(t0).0.len(), 1);

        let (shards, fecs) = packetize_frame(2, 0, Codec::Hevc, false, &vec![2u8; 40_000], 1000, &mut seq).unwrap();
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
        let (s, f) = packetize_frame(1, 0, Codec::H264, true, &[1u8; 500], 1000, &mut seq).unwrap();
        assert_eq!(deliver_all(&mut r, s, f, t0).len(), 1);

        let (bad, _) = packetize_frame(0xFFFF_FFF0, 0, Codec::H264, false, &[9u8; 500], 1000, &mut seq).unwrap();
        r.push_shard(bad[0].clone(), t0);
        r.tick(t0 + Duration::from_secs(1));

        let (s2, f2) = packetize_frame(2, 0, Codec::H264, false, &[2u8; 500], 1000, &mut seq).unwrap();
        assert_eq!(deliver_all(&mut r, s2, f2, t0 + Duration::from_secs(1)).len(), 1);
    }

    /// 顺序被打乱（后发的先到）不算丢包：晚到的那片在等待时间内到了，就不该请求补发。
    #[test]
    fn reordered_shards_do_not_trigger_nack() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let t0 = Instant::now();
        let (shards, _) = packetize_frame(1, 0, Codec::H264, true, &[5u8; 8000], 1000, &mut seq).unwrap();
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
        let extra = 50;
        for fid in 1..=(MAX_PENDING_FRAMES + extra) as u32 {
            let (s, _) = packetize_frame(fid, 0, Codec::H264, false, &[0u8; 3000], 1000, &mut seq).unwrap();
            r.push_shard(s[0].clone(), now);
        }
        assert_eq!(r.pending.len(), MAX_PENDING_FRAMES);
        assert_eq!(r.pending.keys().next(), Some(&(extra as u32 + 1)), "丢的是最旧的");
        assert_eq!(r.stats(now).frames_dropped, extra as u64);
    }

    /// 一次都没显示过画面（第一张关键帧没收齐就放弃了），之后帧号落后再多也要能从关键帧接上。
    #[test]
    fn keyframe_far_ahead_is_accepted_when_nothing_was_ever_shown() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let t0 = Instant::now();
        let (first, _) = packetize_frame(1, 0, Codec::H264, true, &[0u8; 3000], 1000, &mut seq).unwrap();
        r.push_shard(first[0].clone(), t0);
        let t1 = t0 + KEYFRAME_PATIENCE;
        // 隔了很久才推进会按自己卡过处理，保护期内不放弃帧；分两步走过保护期
        r.tick(t1);
        r.tick(t1 + SELF_STALL - Duration::from_millis(5));
        let t2 = t1 + SELF_STALL + Duration::from_millis(5);
        r.tick(t2);
        assert_eq!(r.stats(t2).frames_dropped, 1);
        let (shards, fecs) = packetize_frame(MAX_FRAME_ID_AHEAD + 100, 0, Codec::H264, true, &[1u8; 500], 1000, &mut seq).unwrap();
        let done = deliver_all(&mut r, shards, fecs, t2);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].frame_id, MAX_FRAME_ID_AHEAD + 100);
    }

    #[test]
    fn large_nack_is_split_to_fit_datagram() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let now = Instant::now();
        let payload = vec![7u8; 1200 * 1000];
        let (shards, _) = packetize_frame(1, 0, Codec::H264, true, &payload, 1000, &mut seq).unwrap();
        assert_eq!(shards.len(), 1200);
        // 只收到第一片和最后一片，中间全丢；更新帧到达后强制扫描到末尾
        let mut nacks = r.push_shard(shards[0].clone(), now).1;
        nacks.extend(r.push_shard(shards[1199].clone(), now).1);
        let (s2, _) = packetize_frame(2, 0, Codec::H264, false, &[1u8; 10], 1000, &mut seq).unwrap();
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
            rng.is_multiple_of(100) // 1% 丢包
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
                packetize_frame(fid, fid as u64 * 16_667, Codec::H264, is_kf, &payload, 1000, &mut seq).unwrap();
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
                    for rtx in resend(&mut cache, &nack) {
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
    /// 带位置花纹的内容：补错位置或长度不对都能比出来。
    fn patterned(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 37 + i / 251 + 11) % 256) as u8).collect()
    }

    fn whole_frame(
        frame_id: u32,
        is_keyframe: bool,
        payload: &[u8],
        max_payload: usize,
        seq: &mut u32,
    ) -> (Vec<VideoShard>, Vec<VideoFec>) {
        let plan = FecPlan { group_size: if is_keyframe { 3 } else { 8 }, whole_frame: true };
        let bytes = Bytes::copy_from_slice(payload);
        packetize_bytes(frame_id, 0, Codec::H264, is_keyframe, bytes, max_payload, plan, seq).unwrap()
    }

    /// 整帧冗余：缺哪几个都行，只要剩下的冗余包够数，不发补发请求就能交付。
    #[test]
    fn whole_frame_fec_repairs_any_losses_without_nack() {
        let ms = Duration::from_millis;
        let payload = patterned(20 * 1000 + 77);
        // （丢掉的数据包，丢掉的冗余包）：含末尾短包、连续丢、冗余包自己也丢
        let cases: [(&[usize], &[usize]); 4] = [
            (&[20], &[]),
            (&[0, 1, 2, 3, 4, 5, 6], &[]),
            (&[2, 9, 10, 17, 20], &[0, 3]),
            (&[0, 7, 8, 19, 20], &[1, 6]),
        ];
        for (lost, lost_fec) in cases {
            let t0 = Instant::now();
            let mut r = FrameReassembler::new(ms(30));
            let mut seq = 1u32;
            let (shards, fecs) = whole_frame(1, true, &payload, 1000, &mut seq);
            assert_eq!((shards.len(), fecs.len()), (21, 7));
            let mut nacks = Vec::new();
            let mut done = Vec::new();
            for (_, s) in shards.into_iter().enumerate().filter(|(i, _)| !lost.contains(i)) {
                nacks.extend(r.push_shard(s, t0).1);
            }
            // 冗余包晚几毫秒到：缺口已经过了乱序等待，也不该请求补发
            for (_, f) in fecs.into_iter().enumerate().filter(|(i, _)| !lost_fec.contains(i)) {
                let (d, n) = r.push_fec(f, t0 + ms(4));
                done.extend(d);
                nacks.extend(n);
            }
            assert!(nacks.is_empty(), "{lost:?} {lost_fec:?}: {nacks:?}");
            assert_eq!(done.len(), 1, "{lost:?} {lost_fec:?}");
            assert_eq!(done[0].payload, payload, "{lost:?} {lost_fec:?}");
            assert_eq!(r.stats(t0 + ms(4)).packets_recovered_fec, lost.len() as u64);
        }
    }

    /// 大帧分成多块，连续丢包摊到各块上。
    #[test]
    fn whole_frame_fec_repairs_a_long_burst_across_blocks() {
        let payload = patterned(1499 * 64 + 13);
        let plan = FecPlan::standard(true, true);
        let mut seq = 1u32;
        let (shards, fecs) =
            packetize_bytes(1, 0, Codec::Hevc, true, Bytes::from(payload.clone()), 64, plan, &mut seq).unwrap();
        assert_eq!((shards.len(), fecs.len()), (1500, 188));
        // 7 块：前 6 块各 27 个冗余包，最后一块 26 个
        assert_eq!(erasure::block_count(1500, 188), 7);
        let push = |lost: std::ops::Range<usize>| {
            let now = Instant::now();
            let mut r = FrameReassembler::new(Duration::from_millis(30));
            let kept = shards.iter().enumerate().filter(|(i, _)| !lost.contains(i)).map(|(_, s)| s.clone());
            let done = deliver_all(&mut r, kept.collect(), fecs.clone(), now);
            (done, r.stats(now).packets_recovered_fec)
        };
        // 从 700（7 的倍数）起丢 188 个，正好用完每块的冗余；末尾连短包丢 182 个，每块 26 个
        for lost in [700..888, 1318..1500] {
            let (done, recovered) = push(lost.clone());
            assert_eq!(done.len(), 1, "{lost:?}");
            assert_eq!(done[0].payload, payload, "{lost:?}");
            assert_eq!(recovered, lost.len() as u64);
        }
        // 同样丢 188 个，起点错开一个，最后一块要补 27 个，超过它的冗余
        assert!(push(701..889).0.is_empty());
    }

    /// 缺的比冗余多：请求补发，补回来的加上冗余够数就交付，不用等全部补到。
    #[test]
    fn whole_frame_fec_needs_only_part_of_the_retransmits() {
        let t0 = Instant::now();
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut cache = FrameSendCache::default();
        let mut seq = 1u32;
        let payload = patterned(20 * 1000 + 77);
        let (shards, fecs) = whole_frame(1, true, &payload, 1000, &mut seq);
        cache.insert(1, shards.clone(), t0);
        assert!(deliver_all(&mut r, shards[10..].to_vec(), fecs, t0).is_empty());
        let t1 = t0 + REORDER_WAIT;
        let nacks = r.tick(t1).1;
        let asked: Vec<u16> = nacks.iter().flat_map(|n| n.missing_shards.clone()).collect();
        assert_eq!(asked, (0..10).collect::<Vec<u16>>());

        let rtx: Vec<VideoShard> = nacks.iter().flat_map(|n| resend(&mut cache, n)).collect();
        // 缺 10 个、有 7 个冗余包：补发回来 3 个就够
        let mut done = Vec::new();
        for (i, s) in rtx.into_iter().take(3).enumerate() {
            assert!(done.is_empty(), "第 {i} 个补发到达前不该交付");
            done = r.push_shard(s, t1).0;
        }
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].payload, payload);
        let stats = r.stats(t1);
        assert_eq!((stats.packets_recovered_rtx, stats.packets_recovered_fec), (3, 7));
    }

    /// 冗余包还在路上时，能补的缺口不请求补发；最后一个冗余包丢了，下一帧到了就请求。
    #[test]
    fn whole_frame_fec_waits_for_last_parity_until_newer_frame() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut r = FrameReassembler::new(ms(30));
        let mut seq = 1u32;
        let (shards, fecs) = whole_frame(1, true, &patterned(20 * 1000 + 77), 1000, &mut seq);
        let mut nacks = Vec::new();
        for s in &shards[5..] {
            nacks.extend(r.push_shard(s.clone(), t0).1);
        }
        nacks.extend(r.tick(t0 + ms(4)).1);
        assert!(nacks.is_empty(), "冗余包一个没到: {nacks:?}");
        // 缺 5 个，只到 4 个冗余包，后 3 个丢了
        for f in &fecs[..4] {
            nacks.extend(r.push_fec(f.clone(), t0 + ms(4)).1);
        }
        nacks.extend(r.tick(t0 + ms(5)).1);
        assert!(nacks.is_empty(), "最后一个冗余包还没到: {nacks:?}");

        let (next, _) = whole_frame(2, false, &patterned(3000), 1000, &mut seq);
        let (_, n) = r.push_shard(next[0].clone(), t0 + ms(5) + ms(1) / 2);
        nacks.extend(n);
        nacks.extend(r.tick(t0 + ms(7)).1);
        let asked: Vec<u16> =
            nacks.iter().filter(|n| n.frame_id == 1).flat_map(|n| n.missing_shards.clone()).collect();
        assert_eq!(asked, vec![0, 1, 2, 3, 4]);
    }

    /// 最后一个冗余包可能只是乱序先到，前面的马上就到：先等一小会儿，不请求补发。
    #[test]
    fn whole_frame_fec_waits_for_reordered_parity() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut r = FrameReassembler::new(ms(30));
        let mut seq = 1u32;
        let payload = patterned(20 * 1000 + 77);
        let (shards, fecs) = whole_frame(1, true, &payload, 1000, &mut seq);
        let mut nacks = Vec::new();
        for (_, s) in shards.into_iter().enumerate().filter(|(i, _)| ![2, 9].contains(i)) {
            nacks.extend(r.push_shard(s, t0).1);
        }
        nacks.extend(r.push_fec(fecs[6].clone(), t0 + ms(4)).1);
        let (done, n) = r.push_fec(fecs[5].clone(), t0 + ms(5));
        nacks.extend(n);
        assert!(nacks.is_empty(), "{nacks:?}");
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].payload, payload);
    }

    /// 前面的冗余包真丢了：等过乱序时间照样请求补发。
    #[test]
    fn whole_frame_fec_requests_after_reorder_wait() {
        let ms = Duration::from_millis;
        let t0 = Instant::now();
        let mut r = FrameReassembler::new(ms(30));
        let mut seq = 1u32;
        let (shards, fecs) = whole_frame(1, true, &patterned(20 * 1000 + 77), 1000, &mut seq);
        for s in &shards[2..] {
            r.push_shard(s.clone(), t0);
        }
        let t1 = t0 + ms(4);
        assert!(r.push_fec(fecs[6].clone(), t1).1.is_empty());
        let nacks = r.tick(t1 + REORDER_WAIT).1;
        assert_eq!(nacks.iter().flat_map(|n| n.missing_shards.clone()).collect::<Vec<u16>>(), vec![0, 1]);
    }

    /// 同一帧里冗余方式标志不一致的包丢弃，不影响正常交付。
    #[test]
    fn packets_with_mismatched_fec_mode_are_dropped() {
        for whole in [false, true] {
            let now = Instant::now();
            let mut r = FrameReassembler::new(Duration::from_millis(30));
            let mut seq = 1u32;
            let payload = patterned(3000);
            let plan = FecPlan::standard(true, whole);
            let (shards, fecs) =
                packetize_bytes(1, 0, Codec::H264, true, Bytes::from(payload.clone()), 1000, plan, &mut seq).unwrap();
            r.push_shard(shards[0].clone(), now);

            let mut bad_shard = shards[1].clone();
            bad_shard.whole_frame_fec = !whole;
            bad_shard.payload = Bytes::from(vec![0xee; 1000]);
            let mut bad_fec = fecs[0].clone();
            bad_fec.whole_frame_fec = !whole;
            r.push_shard(bad_shard, now);
            r.push_fec(bad_fec, now);
            assert_eq!(r.pending[&1].received_shards, 1, "whole={whole}");
            assert!(r.pending[&1].fecs[0].is_none(), "whole={whole}");

            let done = deliver_all(&mut r, shards[1..2].to_vec(), fecs, now);
            assert_eq!(done.len(), 1, "whole={whole}");
            assert_eq!(done[0].payload, payload, "whole={whole}");
        }
    }

}

#[cfg(test)]
mod review_regressions {
    use super::*;
    use super::tests::resend;

    #[test]
    fn review_recover_after_video_gap() {
        use crate::fec::packetize_frame;
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let mut seq = 1u32;
        let now = Instant::now();
        let frame = |r: &mut FrameReassembler, id: u32, seq: &mut u32, at: Instant| {
            let (s, f) = packetize_frame(id, 0, Codec::H264, true, &[1u8; 500], 1000, seq).unwrap();
            let mut count = 0;
            for x in s {
                count += r.push_shard(x, at).0.len();
            }
            for x in f {
                count += r.push_fec(x, at).0.len();
            }
            count
        };
        assert_eq!(frame(&mut r, 1, &mut seq, now), 1);
        seq += 2200;
        let later = now + Duration::from_secs(8);
        r.force_resync(later);
        let mut count = 0;
        for id in 1101..=1110 {
            count += frame(
                &mut r,
                id,
                &mut seq,
                later + Duration::from_millis((id - 1101) as u64 * 150),
            );
        }
        assert!(count > 0, "delivered {count} of 10 complete keyframes after gap");
    }

    #[test]
    fn review_keyframe_retention_at_144fps() {
        let now = Instant::now();
        let mut seq = 1;
        let mut cache = FrameSendCache::default();
        for id in 1..=151 {
            let (shards, _) =
                crate::packetize_frame(id, 0, Codec::H264, id == 1, &[1u8; 500], 1000, &mut seq).unwrap();
            let elapsed = Duration::from_secs_f64(f64::from(id - 1) / 144.0);
            assert!(elapsed < KEYFRAME_PATIENCE);
            cache.insert(id, shards, now + elapsed);
        }
        let reply = resend(&mut cache, &VideoNack {
            frame_id: 1,
            missing_shards: vec![0],
        });
        assert_eq!(
            reply.len(),
            1,
            "keyframe expired at 1042ms, earlier than client patience"
        );
    }

    #[test]
    fn reverse_arrival_and_repeated_nacks_are_bounded() {
        let now = Instant::now();
        let mut seq = 1;
        let (mut shards, _) = crate::packetize_frame(1, 0, Codec::H264, true, &[0; 64 * 1024], 64, &mut seq).unwrap();
        let mut cache = FrameSendCache::default();
        cache.insert(1, shards.clone(), now);
        assert_eq!(resend(&mut cache, &VideoNack {frame_id: 1, missing_shards: vec![1; 128]}).len(), 1);
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let before = scan_counter::get();
        shards.reverse();
        for shard in shards { r.push_shard(shard, now); }
        assert_eq!(r.frames_delivered, 1);
        assert!(scan_counter::get() - before < 3 * 1024);
    }

    #[test]
    fn invalid_and_duplicate_packets_do_not_change_loss() {
        let mut r = FrameReassembler::new(Duration::from_millis(30));
        let now = Instant::now();
        for seq in [1, 5, 2, 2, 2, 5] { r.record_primary_seq(seq, now); }
        let (mut shards, _) = crate::packetize_frame(1, 0, Codec::H264, true, &[1; 128], 64, &mut 7).unwrap();
        shards[0].fec_count = u16::MAX;
        r.push_shard(shards.remove(0), now);
        assert_eq!((r.packets_received, r.packets_lost_raw), (3, 2));
        for i in 6..100_000 { r.record_primary_seq(i, now); }
        assert_eq!(r.window.len(), 1);
    }

}
