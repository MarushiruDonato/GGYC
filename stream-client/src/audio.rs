//! Windows 和 Mac 共用的 Opus 音频播放缓冲。
//!
//! 按序号计算时间戳，按包时长等间隔播放。
//! 起点比定起点那一刻晚 `target`，用来吸收网络抖动。播放按音频管线的运行时钟走。
//! - 跳号时先扣住后面的包，等缺的那个：公网线路会把连着发的两个包颠倒过来，晚几毫秒的包还来得及播。
//!   等到再不送就来不及播了，才当它丢了，由解码器补一段近似的声音；丢得太多就在时间戳里留出空当。
//! - 包来得太晚（抖动超过缓冲，或者对方时钟比声卡慢）：以这个包重新定起点，断一下，缓冲加深一档。
//! - 积压比目标多（对方时钟比声卡快，或者缓冲刚变浅）：丢掉一个包，后面的时间戳整体前移一帧，不留空当。
//! - 一段时间没有来晚的包，缓冲变浅一档。网络稳的时候保持在最浅。
//! - 画面的播放缓冲慢慢变深或变浅时，声音隔一会儿补一包或丢一包跟上，不重新定起点：
//!   画面缓冲连着变十几次，每次都断一下就是一串滋滋声。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 跳号后最多扣住往后这么多号以内的包，再远的不等缺的包。缓冲深时放宽，见 [`AudioJitter::hold_max`]。
const AUDIO_HOLD_MAX: i32 = 32;
/// 连着丢了不超过这么多包才补近似的声音，再长补出来的也不像了。
const AUDIO_CONCEAL_MAX: u32 = 5;
/// 缺的包提前这么久放弃：会话每 10 ms 才来问一次，留出半个周期。
const AUDIO_POLL_SLACK: Duration = Duration::from_millis(5);

/// 按播放顺序送给解码器的一段声音。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioFrame {
    /// Opus 包；空的表示这一段没收到，由解码器补。
    pub payload: Vec<u8>,
    pub pts: Duration,
    pub dur: Duration,
    pub discont: bool,
}

/// 等前面缺的包时扣住的包。
struct HeldPacket {
    seq: u32,
    payload: Vec<u8>,
    dur: Duration,
    arrived: Duration,
}

/// 抖动缓冲的排期部分（不碰 GStreamer，可以单独测试）：决定每个包丢掉还是在什么时刻播放。
pub struct AudioJitter {
    limits: AudioLimits,
    target: Duration,
    /// 缓冲最浅到多少：画面有播放缓冲时（均衡、流畅模式）声音攒同样多，不然声音比画面早；
    /// 再加上用户设的声音延后量
    floor: Duration,
    /// 画面的播放缓冲（均衡、流畅模式）
    video_delay: Option<Duration>,
    /// 用户设的声音延后量（声音偏移为正时）
    extra: Duration,
    /// 为跟上画面缓冲，排期还要往后挪多少微秒，负数是往前
    owed_us: i64,
    last_follow: Duration,
    /// (起点序号, 起点时间戳)
    base: Option<(u32, Duration)>,
    /// 最后推进去（或主动丢掉）的包相对起点的帧序号
    last_index: Option<i64>,
    discont: bool,
    /// 下一个该播的序号
    next: Option<u32>,
    /// 序号比 `next` 大、在等前面的包，按序号排好
    held: VecDeque<HeldPacket>,
    /// 最近一次放弃等待的 (起始序号, 个数)
    given_up: Option<(u32, u32)>,
    /// 最近一次来晚或缩短缓冲的管线运行时刻。
    last_late: Duration,
    stats: AudioJitterStats,
}

/// 抖动缓冲的调整次数。
#[derive(Debug, Default, Clone, Copy)]
pub struct AudioJitterStats {
    pub pushed: u64,
    pub rebased_late: u64,
    pub dropped_backlog: u64,
    pub dropped_old: u64,
    /// 序号乱跳（大幅往前或往回）后重新定起点的次数
    pub resynced: u64,
    /// 晚到但赶上播放、排回原位的包
    pub reordered: u64,
    /// 没等到、由解码器补声音的包
    pub concealed: u64,
    pub max_target_ms: u64,
}

/// 缓冲最浅（也是一开始）的深度。
const AUDIO_TARGET_MIN: Duration = Duration::from_millis(20);
/// 缓冲最深的深度。
const AUDIO_TARGET_MAX: Duration = Duration::from_millis(100);
/// 跟着画面的播放缓冲，声音缓冲最多攒这么深：装得下流畅模式等补发时的画面缓冲。
const AUDIO_FLOOR_MAX: Duration = Duration::from_millis(crate::playout::REPAIR_MAX_MS as u64 + 10);
/// 每次来晚加深这么多。
const AUDIO_TARGET_STEP_UP: Duration = Duration::from_millis(10);
/// 每次变浅这么多。
const AUDIO_TARGET_STEP_DOWN: Duration = Duration::from_millis(5);

/// 画面缓冲一次变化超过这么多（切换延迟模式）就立即重新排期，不一包一包地跟。
const AUDIO_FLOOR_JUMP: Duration = Duration::from_millis(25);
/// 跟着画面缓冲变化时，隔这么久才补或丢一包。
const AUDIO_FOLLOW_EVERY: Duration = Duration::from_millis(100);
/// 声音比画面多缓冲了这么多才开始丢包追上：这点偏差听不出来，画面缓冲来回变时也不用又丢又补。
const AUDIO_FOLLOW_LAG_US: i64 = 30_000;

/// 积压超过“目标 × 2 + 这么多”就丢包追上。上限跟着目标放宽：抖动大时，
/// 早到的包本来就会比目标多出将近一个目标的量，不该当成积压去丢。
const AUDIO_MAX_EXTRA: Duration = Duration::from_millis(10);
/// 目标里跟着画面缓冲的部分最多放宽这么多。流畅模式的画面缓冲有几百毫秒，照样放宽的话，
/// 网络停顿一次后声音会一直比画面晚几百毫秒。
const AUDIO_FLOOR_SLACK: Duration = Duration::from_millis(50);
/// 包的播放时刻比“积压上限”还晚这么多：不是积压，是序号往前乱跳了（对方重新开始计数、包被改坏等），
/// 按这个包重新定起点。以前这种包被当成积压丢掉，却把“最后的序号”记成了极大值，之后正常的包全被当成旧包丢掉，永久静音。
const AUDIO_RESYNC_AHEAD: Duration = Duration::from_secs(1);
/// 包比最后推进去的那个还早这么多：不是乱序晚到，是序号往回跳了（对方重新开始计数），按这个包重新定起点。
/// 要比最深的缓冲（画面缓冲加用户设的延后，再加抖动余量，约 900 毫秒）长：扣着后面的包等到最后才放弃的包，
/// 随后到了就会早这么多。不能按当时的缓冲算，切换延迟模式时缓冲会立即变浅。
const AUDIO_RESYNC_BACK: Duration = Duration::from_secs(1);

/// 从 Opus 包的 TOC 字节算出这一包的时长（RFC 6716 第 3.1 节）。
pub fn opus_packet_duration(packet: &[u8]) -> Option<Duration> {
    let toc = *packet.first()?;
    let config = toc >> 3;
    let frame_us: u64 = match config {
        0..=11 => [10_000, 20_000, 40_000, 60_000][(config & 3) as usize],
        12..=15 => [10_000, 20_000][(config & 1) as usize],
        _ => [2_500, 5_000, 10_000, 20_000][(config & 3) as usize],
    };
    let frames: u64 = match toc & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => u64::from(*packet.get(1)? & 0x3F),
    };
    (frames > 0 && frame_us * frames <= 120_000).then(|| Duration::from_micros(frame_us * frames))
}

/// 播放失败后隔这么久再试：可能是还没接上播放设备。
const AUDIO_RETRY: Duration = Duration::from_secs(5);

/// 声音播放不了时的重试节奏，每场会话一个。
#[derive(Default)]
pub struct AudioRetry {
    failed_at: Option<Instant>,
}

impl AudioRetry {
    pub fn ready(&self, now: Instant) -> bool {
        self.failed_at.is_none_or(|at| now.saturating_duration_since(at) >= AUDIO_RETRY)
    }

    /// 记下一次失败，返回是不是这场会话的第一次，只有第一次要写日志。
    pub fn failed(&mut self, now: Instant) -> bool {
        self.failed_at.replace(now).is_none()
    }
}

/// 输出设备取样周期不同，留给下一个音频回调的时间也不同。
#[derive(Clone, Copy)]
pub struct AudioLimits {
    min_lead: Duration,
    max_target: Duration,
    max_extra: Duration,
    decay_after: Duration,
}

impl AudioLimits {
    /// WASAPI 每 10 ms 取一块，至少留 15 ms，沿用原有缓冲上限。
    pub const WASAPI: Self = Self {
        min_lead: Duration::from_millis(15),
        max_target: AUDIO_TARGET_MAX,
        max_extra: Duration::MAX,
        decay_after: Duration::from_secs(15),
    };

    /// CoreAudio 以 5 ms 为单位输出。网络停顿后的积压不能把常态延迟抬到几百毫秒。
    pub const CORE_AUDIO: Self = Self {
        min_lead: Duration::from_millis(8),
        max_target: Duration::from_millis(50),
        max_extra: Duration::from_millis(25),
        decay_after: Duration::from_secs(3),
    };
}

impl AudioJitter {
    pub fn new(limits: AudioLimits) -> Self {
        Self {
            limits,
            target: AUDIO_TARGET_MIN,
            floor: AUDIO_TARGET_MIN,
            video_delay: None,
            extra: Duration::ZERO,
            owed_us: 0,
            last_follow: Duration::ZERO,
            base: None,
            last_index: None,
            discont: true,
            next: None,
            held: VecDeque::new(),
            given_up: None,
            last_late: Duration::ZERO,
            stats: AudioJitterStats {
                max_target_ms: AUDIO_TARGET_MIN.as_millis() as u64,
                ..Default::default()
            },
        }
    }

    pub fn target(&self) -> Duration {
        self.target
    }

    pub fn stats(&self) -> AudioJitterStats {
        self.stats
    }

    /// 跟着画面的播放缓冲。变化大时立即重新排期，小时由 [`Self::follow`] 一包一包地跟上。
    pub fn set_floor(&mut self, video_delay: Option<Duration>) {
        self.video_delay = video_delay;
        let floor = self.floor_now();
        let shrink = self.floor.saturating_sub(floor);
        // 从流畅切到低延迟，不能把旧画面缓冲当成网络抖动，逐档等几十秒。
        if floor > self.target + AUDIO_FLOOR_JUMP || shrink > AUDIO_FLOOR_JUMP {
            self.target = floor;
            self.base = None;
        } else {
            // 因为网络抖动而比画面多缓冲的那部分留着
            let target = self.target.saturating_sub(shrink).max(floor);
            self.owed_us += target.as_micros() as i64 - self.target.as_micros() as i64;
            self.target = target;
        }
        self.stats.max_target_ms = self.stats.max_target_ms.max(self.target.as_millis() as u64);
        self.floor = floor;
    }

    fn floor_now(&self) -> Duration {
        self.video_delay
            .unwrap_or(Duration::ZERO)
            .clamp(AUDIO_TARGET_MIN, AUDIO_FLOOR_MAX)
            + self.extra
    }

    /// 用户调整了声音延后量时立即重新排期。
    pub fn set_extra(&mut self, extra: Duration) {
        let extra = extra.min(Duration::from_millis(crate::AUDIO_OFFSET_MAX_MS as u64));
        if extra == self.extra {
            return;
        }
        self.extra = extra;
        self.floor = self.floor_now();
        self.target = self.floor;
        self.base = None;
        diag::log!(
            "client: audio buffer now {} ms (user delay {} ms)",
            self.target.as_millis(),
            extra.as_millis()
        );
        self.stats.max_target_ms = self.stats.max_target_ms.max(self.target.as_millis() as u64);
    }

    fn rebase(&mut self, seq: u32, now: Duration) {
        self.base = Some((seq, now + self.target));
        self.last_index = None;
        self.discont = true;
        self.owed_us = 0;
    }

    /// 序号乱跳：按这个包重新定起点（不加深缓冲，这不是网络抖动）。
    fn resync(&mut self, seq: u32, now: Duration, why: &str) {
        self.stats.resynced += 1;
        // 只记前几次，序号一直乱跳时不刷屏
        if self.stats.resynced <= 5 {
            diag::warn!("client: audio sequence jumped ({why}), resyncing at seq {seq}");
        }
        self.rebase(seq, now);
    }

    /// 第 `seq` 号包现在（管线运行时间 `now`）到了：返回可以送给解码器的声音，按播放顺序排好。
    pub fn push(
        &mut self,
        seq: u32,
        payload: &[u8],
        dur: Duration,
        now: Duration,
    ) -> Vec<AudioFrame> {
        let mut out = Vec::new();
        let ahead = self.next.map_or(0, |next| seq.wrapping_sub(next) as i32);
        let packet = HeldPacket {
            seq,
            payload: payload.to_vec(),
            dur,
            arrived: now,
        };
        if ahead < 0 && dur.saturating_mul(ahead.unsigned_abs()) <= AUDIO_RESYNC_BACK {
            self.stats.dropped_old += 1;
            if self
                .given_up
                .is_some_and(|(first, count)| seq.wrapping_sub(first) < count)
            {
                self.given_up = None;
                self.deepen(dur, now, &mut out);
            }
        } else if (1..=self.hold_max(dur)).contains(&ahead) {
            let next = self.next.unwrap_or(seq);
            let at = self
                .held
                .partition_point(|p| p.seq.wrapping_sub(next) < ahead as u32);
            if self.held.get(at).is_none_or(|p| p.seq != seq) {
                self.held.insert(at, packet);
            }
        } else {
            if ahead > 0 {
                // 跳得太远，缺的包不等了
                while let Some(p) = self.held.pop_front() {
                    self.emit(p, now, &mut out);
                }
            } else if ahead < 0 {
                // 对方重新开始计数，扣住的旧包没用了
                self.held.clear();
            } else if !self.held.is_empty() {
                self.stats.reordered += 1;
            }
            self.emit(packet, now, &mut out);
        }
        self.release(now, &mut out);
        out
    }

    /// 没有新包时也要定期调用：扣住的包到了非播不可的时候，返回要送给解码器的声音。
    pub fn poll(&mut self, now: Duration) -> Vec<AudioFrame> {
        let mut out = Vec::new();
        self.release(now, &mut out);
        out
    }

    /// 比目标多攒多少才算积压。画面缓冲变浅后还没追上的那部分归 [`Self::follow`] 管，不算积压。
    fn backlog_slack(&self) -> Duration {
        let jitter = self.target.saturating_sub(self.floor);
        let lagging = Duration::from_micros(self.owed_us.min(0).unsigned_abs());
        (jitter + self.floor.min(AUDIO_FLOOR_SLACK) + AUDIO_MAX_EXTRA).min(self.limits.max_extra)
            + lagging
    }

    /// 缺的包能等到快播它时，这期间到的包都要扣得住。放弃得早就来不及让解码器补，会留下空当。
    fn hold_max(&self, dur: Duration) -> i32 {
        let deepest = self.target + self.backlog_slack();
        AUDIO_HOLD_MAX.max(deepest.as_micros().checked_div(dur.as_micros()).unwrap_or(0) as i32)
    }

    /// `seq` 按现在的排期该在什么时刻播放。
    fn scheduled(&self, seq: u32, dur: Duration) -> Option<Duration> {
        let (base_seq, base_pts) = self.base?;
        let index = u32::try_from(seq.wrapping_sub(base_seq) as i32).ok()?;
        base_pts.checked_add(dur.checked_mul(index)?)
    }

    /// 送出已经接得上的包。缺的包到了最后期限还没来，就补上它的位置接着播。
    fn release(&mut self, now: Duration, out: &mut Vec<AudioFrame>) {
        while let Some((first, dur)) = self.held.front().map(|p| (p.seq, p.dur)) {
            let next = self.next.unwrap_or(first);
            let missing = first.wrapping_sub(next);
            if missing > 0 {
                let pts = self.scheduled(next, dur);
                if pts.is_some_and(|pts| pts > now + self.limits.min_lead + AUDIO_POLL_SLACK) {
                    return;
                }
                self.given_up = Some((next, missing));
                if let Some(pts) = pts.filter(|_| missing <= AUDIO_CONCEAL_MAX) {
                    for i in 0..missing {
                        out.push(AudioFrame {
                            payload: Vec::new(),
                            pts: pts + dur * i,
                            dur,
                            discont: false,
                        });
                    }
                    self.stats.concealed += u64::from(missing);
                }
            }
            let packet = self.held.pop_front().expect("held packet");
            self.emit(packet, now, out);
        }
    }

    fn emit(&mut self, packet: HeldPacket, now: Duration, out: &mut Vec<AudioFrame>) {
        let drop = self.next == Some(packet.seq) && self.follow(packet.dur, now, out);
        self.next = Some(packet.seq.wrapping_add(1));
        if drop {
            return;
        }
        // 扣住期间花掉的时间不算它来晚，只要现在送出去还赶得上播放
        let in_time = self
            .scheduled(packet.seq, packet.dur)
            .is_some_and(|pts| pts >= now + self.limits.min_lead / 2);
        let at = if in_time { packet.arrived } else { now };
        if let Some((pts, discont)) = self.place(packet.seq, packet.dur, at) {
            out.push(AudioFrame {
                payload: packet.payload,
                pts,
                dur: packet.dur,
                discont,
            });
        }
    }

    /// 放弃的包后来又到了，说明缓冲不够深：加深一包的时长，多出来的这段由解码器补，不留空当。
    fn deepen(&mut self, dur: Duration, now: Duration, out: &mut Vec<AudioFrame>) {
        self.last_late = now;
        let target = self.deeper_target();
        if target == self.target {
            return;
        }
        self.target = target;
        self.stats.max_target_ms = self.stats.max_target_ms.max(target.as_millis() as u64);
        self.postpone(dur, out);
    }

    /// 画面缓冲变了：该播下一包时补一段或者丢掉它，让声音逐渐跟上。返回 true 表示丢掉。
    fn follow(&mut self, dur: Duration, now: Duration, out: &mut Vec<AudioFrame>) -> bool {
        let step = dur.as_micros() as i64;
        let (Some((base_seq, base_pts)), true) = (
            self.base,
            now.saturating_sub(self.last_follow) >= AUDIO_FOLLOW_EVERY,
        ) else {
            return false;
        };
        if self.owed_us >= step {
            self.owed_us -= step;
            self.last_follow = now;
            self.postpone(dur, out);
        } else if self.owed_us <= -AUDIO_FOLLOW_LAG_US.max(step) {
            self.owed_us += step;
            self.last_follow = now;
            self.stats.dropped_backlog += 1;
            self.base = Some((base_seq.wrapping_add(1), base_pts));
            self.last_index = self.last_index.map(|last| last - 1);
            return true;
        }
        false
    }

    /// 下一包起整体晚播 `dur`，多出来的这段由解码器补。
    fn postpone(&mut self, dur: Duration, out: &mut Vec<AudioFrame>) {
        let next_pts = self.next.and_then(|next| self.scheduled(next, dur));
        if let (Some(pts), Some((_, base_pts))) = (next_pts, self.base.as_mut()) {
            *base_pts += dur;
            out.push(AudioFrame {
                payload: Vec::new(),
                pts,
                dur,
                discont: false,
            });
        }
    }

    /// 来晚一次后的缓冲深度。
    fn deeper_target(&self) -> Duration {
        (self.target + AUDIO_TARGET_STEP_UP).min(
            self.limits
                .max_target
                .max(self.floor + (AUDIO_TARGET_STEP_UP * 4).min(self.limits.max_extra)),
        )
    }

    /// 第 `seq` 号包（时长 `dur`）现在（管线运行时间 `now`）到了：返回它的播放时间戳和是否要标 DISCONT；
    /// 该丢掉时返回 None。
    ///
    /// 序号按“相对起点的有符号差”比较（`wrapping_sub` 后当 i32），`u32` 绕回 0 时照样连续。
    fn place(&mut self, seq: u32, dur: Duration, now: Duration) -> Option<(Duration, bool)> {
        // 一段时间没有来晚的包：缓冲变浅一档（多出来的积压由下面的“丢包追上”消化）
        if self.target > self.floor && now.saturating_sub(self.last_late) >= self.limits.decay_after
        {
            self.target = self
                .target
                .saturating_sub(AUDIO_TARGET_STEP_DOWN)
                .max(self.floor);
            self.last_late = now;
        }

        if self.base.is_none() {
            self.rebase(seq, now);
        }
        let (base_seq, base_pts) = self.base.unwrap();
        // 序号差按有符号算：比起点还早的（乱序晚到）是负数
        let index = i64::from(seq.wrapping_sub(base_seq) as i32);
        if index < 0 || self.last_index.is_some_and(|last| index <= last) {
            // 比最后推进去的早多少帧（没推过时和起点比）
            let back = self.last_index.unwrap_or(0).max(0) - index;
            if dur.as_nanos().saturating_mul(back.unsigned_abs() as u128)
                <= AUDIO_RESYNC_BACK.as_nanos()
            {
                self.stats.dropped_old += 1;
                return None;
            }
            // 往回跳了一大截：对方重新开始计数了，不然之后的包要等很久才会被当成新包
            self.resync(seq, now, "backward");
        } else {
            // 起点 + index 帧；算溢出了也当作序号乱跳
            let pts = dur
                .checked_mul(index as u32)
                .and_then(|off| base_pts.checked_add(off));
            let backlog_limit = now + self.target + self.backlog_slack();
            match pts {
                Some(pts) if pts < now + self.limits.min_lead => {
                    // 来晚了：缓冲加深一档，按这个包重新定起点
                    self.stats.rebased_late += 1;
                    self.target = self.deeper_target();
                    self.stats.max_target_ms =
                        self.stats.max_target_ms.max(self.target.as_millis() as u64);
                    self.last_late = now;
                    self.rebase(seq, now);
                }
                Some(pts) if pts <= backlog_limit => {}
                Some(pts) if pts <= backlog_limit + AUDIO_RESYNC_AHEAD => {
                    // 积压太多：丢掉这一包，后面的包接上不留空当。推进起点序号而不是回退起点时间戳：
                    // 管线预热时运行时钟停在 0，时间戳减到 0 就减不动了，之后每个包都会超限被丢，整场静音。
                    self.stats.dropped_backlog += 1;
                    self.base = Some((base_seq.wrapping_add(1), base_pts));
                    self.last_index = Some(index - 1);
                    return None;
                }
                _ => {
                    // 比积压上限还晚一大截：序号往前乱跳了
                    self.resync(seq, now, "forward");
                }
            }
        }
        let (base_seq, base_pts) = self.base.unwrap();
        let index = i64::from(seq.wrapping_sub(base_seq) as i32);
        self.last_index = Some(index);
        let pts = base_pts + dur * index as u32;
        let discont = std::mem::take(&mut self.discont);
        self.stats.pushed += 1;
        Some((pts, discont))
    }
}

#[cfg(test)]
mod audio_retry_tests {
    use super::*;

    #[test]
    fn failed_playback_is_retried_every_few_seconds_and_logged_once() {
        let (mut retry, start) = (AudioRetry::default(), Instant::now());
        assert!(retry.ready(start));
        assert!(retry.failed(start));
        assert!(!retry.ready(start + AUDIO_RETRY / 2));
        let later = start + AUDIO_RETRY;
        assert!(retry.ready(later));
        assert!(!retry.failed(later));
        assert!(!retry.ready(later + AUDIO_RETRY / 2));
        assert!(retry.ready(later + AUDIO_RETRY));
    }
}

#[cfg(test)]
mod opus_toc_tests {
    use super::opus_packet_duration;
    use std::time::Duration;

    #[test]
    fn reads_frame_length_from_toc() {
        // CELT 全频带 10 ms（config 30），单帧
        assert_eq!(
            opus_packet_duration(&[0xF0, 0]),
            Some(Duration::from_millis(10))
        );
        // CELT 全频带 5 ms（config 29）
        assert_eq!(
            opus_packet_duration(&[0xE8, 0]),
            Some(Duration::from_millis(5))
        );
        // SILK 窄带 20 ms（config 1），两帧
        assert_eq!(
            opus_packet_duration(&[0x09, 0]),
            Some(Duration::from_millis(40))
        );
        // 任意帧数（code 3），3 帧 × 10 ms
        assert_eq!(
            opus_packet_duration(&[0xF3, 0x03]),
            Some(Duration::from_millis(30))
        );
        assert_eq!(opus_packet_duration(&[]), None);
        assert_eq!(opus_packet_duration(&[0xf3]), None);
        assert_eq!(opus_packet_duration(&[0xf3, 0]), None);
        assert_eq!(opus_packet_duration(&[0xf3, 13]), None);
    }
}

#[cfg(test)]
mod audio_jitter_tests {
    use super::*;

    const DUR: Duration = Duration::from_millis(10);

    /// 依次送 `seqs`，每个包隔 10 ms 到达（从 `t0` 开始），返回每个包是否被推进去。
    fn feed(j: &mut AudioJitter, t0: u64, seqs: impl IntoIterator<Item = u32>) -> Vec<bool> {
        seqs.into_iter()
            .enumerate()
            .map(|(i, seq)| {
                j.place(seq, DUR, Duration::from_millis(t0 + i as u64 * 10))
                    .is_some()
            })
            .collect()
    }

    #[test]
    fn steady_stream_is_pushed_with_increasing_pts() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        let mut last = None;
        for i in 0..50u32 {
            let (pts, discont) = j
                .place(100 + i, DUR, Duration::from_millis(u64::from(i) * 10))
                .unwrap();
            assert_eq!(discont, i == 0);
            assert!(last.is_none_or(|l| pts > l));
            last = Some(pts);
        }
        assert_eq!(j.stats.pushed, 50);
    }

    #[test]
    fn slightly_reordered_packet_is_dropped_as_old() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        assert_eq!(
            feed(&mut j, 0, [10, 11, 12, 11, 13]),
            [true, true, true, false, true]
        );
        assert_eq!(j.stats.dropped_old, 1);
        assert_eq!(j.stats.resynced, 0);
    }

    #[test]
    fn huge_forward_jump_resyncs_instead_of_muting() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        assert!(feed(&mut j, 0, 0..20).iter().all(|&ok| ok));
        // 序号往前跳了一大截，然后按新序号继续
        let jumped: Vec<u32> = (0..50).map(|i| 1_000_000 + i).collect();
        let pushed = feed(&mut j, 200, jumped);
        assert!(pushed.iter().all(|&ok| ok), "{pushed:?}");
        assert_eq!(j.stats.resynced, 1);
    }

    #[test]
    fn single_bogus_forward_packet_does_not_mute_following_packets() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        assert!(feed(&mut j, 0, 0..20).iter().all(|&ok| ok));
        // 一个序号坏掉的包，之后接着原来的序号：后面的包不能全被当成旧包丢掉
        let mut seqs = vec![0x7FFF_0000u32];
        seqs.extend(20..60);
        let pushed = feed(&mut j, 200, seqs);
        assert!(pushed.iter().skip(1).all(|&ok| ok), "{pushed:?}");
        assert!(j.stats.dropped_old == 0, "{:?}", j.stats);
    }

    #[test]
    fn sequence_restart_resyncs() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        assert!(feed(&mut j, 0, 5000..5020).iter().all(|&ok| ok));
        // 对方重新从 0 开始计数
        let pushed = feed(&mut j, 200, 0..30);
        assert!(pushed.iter().all(|&ok| ok), "{pushed:?}");
        assert_eq!(j.stats.resynced, 1);
    }

    #[test]
    fn sequence_wraparound_is_continuous() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        let seqs: Vec<u32> = (0..40u32)
            .map(|i| (u32::MAX - 19).wrapping_add(i))
            .collect();
        let pushed = feed(&mut j, 0, seqs);
        assert!(pushed.iter().all(|&ok| ok), "{pushed:?}");
        assert_eq!(j.stats.resynced, 0);
        assert_eq!(j.stats.rebased_late, 0);
    }

    #[test]
    fn moderate_backlog_is_still_dropped_to_catch_up() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        assert!(j.place(0, DUR, Duration::ZERO).is_some());
        // 一下子来了一串（对方时钟快 / 突发）：超出积压上限的那些丢掉追上，不算序号乱跳
        let burst: Vec<bool> = (1..12)
            .map(|seq| j.place(seq, DUR, Duration::ZERO).is_some())
            .collect();
        assert!(burst.iter().any(|&ok| !ok), "{burst:?}");
        assert!(j.stats.dropped_backlog > 0);
        assert_eq!(j.stats.resynced, 0);
    }

    #[test]
    fn core_audio_places_batched_packets_on_a_regular_timeline() {
        let mut j = AudioJitter::new(AudioLimits::CORE_AUDIO);
        for seq in 0..1_000 {
            let now = DUR * (seq - seq % 2);
            let (pts, discont) = j.place(seq, DUR, now).unwrap();
            assert_eq!(pts, DUR * (seq + 2));
            assert_eq!(discont, seq == 0);
        }
        assert_eq!(j.stats().rebased_late, 0);
        assert_eq!(j.stats().dropped_backlog, 0);
    }

    #[test]
    fn core_audio_bounds_bursts_and_recovers_after_a_stall() {
        let mut j = AudioJitter::new(AudioLimits::CORE_AUDIO);
        for seq in 0..1500 {
            let mut now = DUR * seq;
            if (10..30).contains(&seq) {
                now = DUR * 30;
            }
            if let Some((pts, _)) = j.place(seq, DUR, now) {
                assert!(pts <= now + Duration::from_millis(75));
            }
        }
        assert_eq!(j.target(), Duration::from_millis(20));
        assert!(j.stats().rebased_late > 0);
        assert!(j.stats().dropped_backlog > 0);
        assert!(j.stats().pushed > 1470);
    }

    #[test]
    fn core_audio_does_not_double_count_video_hold_or_keep_old_offset() {
        let mut j = AudioJitter::new(AudioLimits::CORE_AUDIO);
        j.set_floor(Some(Duration::from_millis(150)));
        j.set_extra(Duration::from_millis(300));
        assert_eq!(
            j.place(0, DUR, Duration::ZERO).unwrap(),
            (Duration::from_millis(450), true)
        );
        j.set_extra(Duration::ZERO);
        assert_eq!(
            j.place(1, DUR, DUR).unwrap(),
            (Duration::from_millis(160), true)
        );
        j.set_floor(None);
        assert_eq!(j.place(2, DUR, DUR * 2).unwrap(), (DUR * 4, true));
        // 短暂缺口不压缩后面的声音。
        assert_eq!(j.place(4, DUR, DUR * 4).unwrap(), (DUR * 6, false));
        assert!(j.place(3, DUR, DUR * 4).is_none());
    }

    /// 管线预热时运行时钟一直是 0，到的包全按 now = 0 排期；时钟走起来后必须恢复出声。
    #[test]
    fn backlog_during_pipeline_warmup_does_not_mute_the_session() {
        for limits in [AudioLimits::WASAPI, AudioLimits::CORE_AUDIO] {
            for warmup in 1..60 {
                let mut j = AudioJitter::new(limits);
                for seq in 0..warmup {
                    j.place(seq, DUR, Duration::ZERO);
                }
                let mut last = None;
                for i in 0..100 {
                    let now = DUR * i;
                    let placed = j.place(warmup + i, DUR, now);
                    if i > 0 {
                        let (pts, _) = placed.unwrap_or_else(|| panic!("muted, warmup={warmup}"));
                        assert!(pts > now && last.is_none_or(|l| pts > l));
                        last = Some(pts);
                    }
                }
                assert_eq!(j.stats.resynced, 0);
            }
        }
    }

    #[test]
    fn dropped_backlog_packet_leaves_no_gap_and_stays_dropped() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        let burst: Vec<_> = (0..7)
            .map(|seq| j.place(seq, DUR, Duration::ZERO))
            .collect();
        let dropped = burst.iter().position(Option::is_none).unwrap() as u32;
        let (before, _) = burst[dropped as usize - 1].unwrap();
        assert!(j.place(dropped, DUR, DUR * 2).is_none());
        let next = burst.len() as u32;
        let (after, discont) = j.place(next, DUR, DUR * 4).unwrap();
        assert_eq!((after, discont), (before + DUR, false));
    }

    const MS: Duration = Duration::from_millis(1);

    /// 按到达时间送包，中间每 10 ms 问一次，返回送给解码器的 (序号, 时间戳)，补的声音序号是 None。
    fn play(
        j: &mut AudioJitter,
        mut arrivals: Vec<(u32, Duration)>,
    ) -> Vec<(Option<u32>, Duration)> {
        arrivals.sort_by_key(|&(_, at)| at);
        let mut out = Vec::new();
        let mut tick = Duration::ZERO;
        let mut take = |frames: Vec<AudioFrame>| {
            for f in frames {
                let seq = <[u8; 4]>::try_from(f.payload.as_slice())
                    .ok()
                    .map(u32::from_le_bytes);
                out.push((seq, f.pts));
            }
        };
        for (seq, at) in arrivals {
            while tick < at {
                take(j.poll(tick));
                tick += DUR;
            }
            take(j.push(seq, &seq.to_le_bytes(), DUR, at));
        }
        out
    }

    /// 和 WASAPI 采集一样每 20 ms 到两个包。
    fn paired(seq: u32) -> Duration {
        DUR * (seq - seq % 2)
    }

    fn assert_contiguous(frames: &[(Option<u32>, Duration)]) {
        for pair in frames.windows(2) {
            assert_eq!(pair[1].1, pair[0].1 + DUR, "{pair:?}");
        }
    }

    #[test]
    fn swapped_pairs_play_in_order_without_loss() {
        for limits in [AudioLimits::WASAPI, AudioLimits::CORE_AUDIO] {
            // 序号绕回 0 时照样排得对
            for first in [0, u32::MAX - 100] {
                let mut j = AudioJitter::new(limits);
                j.set_floor(Some(MS * 40));
                // 每隔几对就有一个包晚 6 ms，落到后一个包后面
                let arrivals = (0..400)
                    .map(|i| {
                        (
                            first.wrapping_add(i),
                            paired(i) + if i % 12 == 4 { MS * 6 } else { Duration::ZERO },
                        )
                    })
                    .collect();
                let frames = play(&mut j, arrivals);
                let seqs: Vec<_> = frames.iter().map(|f| f.0).collect();
                assert_eq!(
                    seqs,
                    (0..400)
                        .map(|i| Some(first.wrapping_add(i)))
                        .collect::<Vec<_>>()
                );
                assert_contiguous(&frames);
                assert_eq!((j.stats.dropped_old, j.stats.concealed), (0, 0));
                assert_eq!(j.stats.reordered, 33);
            }
        }
    }

    #[test]
    fn lost_packets_are_concealed_in_time_to_play() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        j.set_floor(Some(MS * 40));
        let lost = [20, 41, 60, 61];
        let arrivals = (0..100)
            .filter(|i| !lost.contains(i))
            .map(|i| (i, paired(i)))
            .collect();
        let frames = play(&mut j, arrivals);
        let seqs: Vec<_> = frames.iter().map(|f| f.0).collect();
        assert_eq!(
            seqs,
            (0..100)
                .map(|i| (!lost.contains(&i)).then_some(i))
                .collect::<Vec<_>>()
        );
        assert_contiguous(&frames);
        assert_eq!((j.stats.concealed, j.stats.rebased_late), (4, 0));
        // 真丢的包不是来晚，不加深缓冲
        assert_eq!(j.target(), MS * 40);
    }

    #[test]
    fn packet_given_up_too_early_deepens_the_buffer_without_a_gap() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        // 起始缓冲太浅，等不了晚 12 ms 的包；加深以后就等得到
        let arrivals = (0..400)
            .map(|i| {
                (
                    i,
                    paired(i) + if i % 12 == 4 { MS * 12 } else { Duration::ZERO },
                )
            })
            .collect();
        let frames = play(&mut j, arrivals);
        assert!(j.target() > AUDIO_TARGET_MIN);
        let tail = &frames[60..];
        assert!(tail.iter().all(|f| f.0.is_some()), "{tail:?}");
        assert_contiguous(tail);
    }

    #[test]
    fn long_outage_leaves_a_gap_and_recovers() {
        for outage in [10, 31, 60, 500] {
            let mut j = AudioJitter::new(AudioLimits::WASAPI);
            let arrivals = (0..20)
                .chain(20 + outage..200 + outage)
                .map(|i| (i, paired(i)))
                .collect();
            let frames = play(&mut j, arrivals);
            assert!(frames.iter().all(|f| f.0.is_some()), "{outage}");
            assert!(frames.len() > 190, "{outage}: {}", frames.len());
            assert_contiguous(&frames[frames.len() - 100..]);
            assert!(j.held.is_empty());
        }
    }

    #[test]
    fn duplicates_and_restarts_do_not_disturb_held_packets() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        j.set_floor(Some(MS * 60));
        assert_eq!(j.push(100, b"a", DUR, Duration::ZERO).len(), 1);
        assert!(j.push(102, b"c", DUR, MS).is_empty());
        assert!(j.push(102, b"c", DUR, MS).is_empty());
        assert!(j.push(100, b"a", DUR, MS).is_empty());
        let out = j.push(101, b"b", DUR, MS * 2);
        assert_eq!(
            out.iter().map(|f| f.payload.as_slice()).collect::<Vec<_>>(),
            [b"b", b"c"]
        );
        // 对方重新计数：扣着的旧包不再播
        assert!(j.push(104, b"e", DUR, MS * 3).is_empty());
        let out = j.push(0, b"new", DUR, MS * 4);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].payload, b"new");
        assert!(j.held.is_empty());
    }

    #[test]
    fn leaving_smooth_mode_drops_the_video_delay_at_once() {
        for limits in [AudioLimits::WASAPI, AudioLimits::CORE_AUDIO] {
            let mut j = AudioJitter::new(limits);
            j.set_floor(Some(Duration::from_millis(150)));
            j.place(0, DUR, Duration::ZERO).unwrap();
            j.set_floor(None);
            assert_eq!(j.target(), AUDIO_TARGET_MIN);
            assert_eq!(j.place(1, DUR, DUR).unwrap(), (DUR * 3, true));
        }
    }

    /// 缓冲超过 320 毫秒时，缺的包也要等到快播它时才放弃，并让解码器补上。
    #[test]
    fn lost_packets_are_concealed_however_deep_the_buffer_is() {
        for floor in [240, 330, 450] {
            let mut j = AudioJitter::new(AudioLimits::WASAPI);
            j.set_floor(Some(MS * floor));
            let arrivals = (0..600).filter(|i| i % 50 != 7).map(|i| (i, paired(i))).collect();
            let frames = play(&mut j, arrivals);
            assert_contiguous(&frames);
            assert!(j.stats.concealed >= 11, "{floor}: {:?}", j.stats);
            assert_eq!(j.stats.rebased_late, 0);
        }
    }

    /// 画面缓冲慢慢变深再变浅，声音不断开，最后和画面缓冲得一样多。
    #[test]
    fn sound_follows_a_moving_video_buffer_without_breaks() {
        for limits in [AudioLimits::WASAPI, AudioLimits::CORE_AUDIO] {
            let mut j = AudioJitter::new(limits);
            j.set_floor(Some(MS * 80));
            let mut frames = Vec::new();
            for i in 0..3000u32 {
                // 第 1 秒起每 50 毫秒加深 12，第 10 秒起每 100 毫秒变浅 10
                match i {
                    100..200 if i % 5 == 0 => j.set_floor(Some(MS * (80 + (i - 95) / 5 * 12).min(300))),
                    1000..1200 if i % 10 == 0 => j.set_floor(Some(MS * (300 - (i - 990) / 10 * 10).max(100))),
                    _ => {}
                }
                let now = DUR * i;
                frames.extend(j.push(i, b"x", DUR, now).into_iter().map(|f| (Some(i), f.pts)));
                let lead = frames.last().unwrap().1.saturating_sub(now);
                match i {
                    0..100 => assert_eq!(lead, MS * 80),
                    // 每 100 毫秒跟上一包，22 包用不了 3 秒
                    500..1000 => assert!(lead >= MS * 290 && lead <= MS * 300, "{lead:?}"),
                    1500.. => assert!(lead >= MS * 100 && lead <= MS * 130, "{lead:?}"),
                    _ => {}
                }
            }
            assert_contiguous(&frames);
        }
    }

    /// 网络停顿后按晚到的包重新排期，恢复后声音要追回来，不能一直比画面晚。
    #[test]
    fn sound_catches_up_with_a_deep_video_buffer_after_a_stall() {
        let mut j = AudioJitter::new(AudioLimits::WASAPI);
        j.set_floor(Some(MS * 240));
        // 第 2 秒起停 500 毫秒，憋住的包一起到
        let arrivals = (0..1000)
            .map(|i| (i, if (200..250).contains(&i) { MS * 2500 } else { paired(i) }))
            .collect();
        let frames = play(&mut j, arrivals);
        let (seq, pts) = *frames.last().unwrap();
        let lead = pts - paired(seq.unwrap());
        assert!(lead <= MS * 330, "{lead:?} {:?}", j.stats);
        assert_contiguous(&frames[frames.len() - 400..]);
    }

    /// 缓冲在小范围里来回变时不用又补又丢。成对到的包里后一个早到 10 毫秒，也不能当成积压丢掉。
    #[test]
    fn small_swings_of_the_video_buffer_leave_the_sound_alone() {
        for (limits, deep, shallow) in [
            (AudioLimits::WASAPI, 100, 80),
            (AudioLimits::WASAPI, 45, 20),
            (AudioLimits::CORE_AUDIO, 100, 80),
        ] {
            let mut j = AudioJitter::new(limits);
            j.set_floor(Some(MS * deep));
            let mut out = Vec::new();
            for i in 0..1000u32 {
                if i % 50 == 24 {
                    j.set_floor(Some(MS * if i % 100 == 24 { shallow } else { deep }));
                }
                out.extend(j.push(i, b"x", DUR, paired(i)));
            }
            assert_eq!(out.len(), 1000, "{deep}: {:?}", j.stats);
            assert!(out.iter().all(|f| !f.payload.is_empty()));
            assert_eq!(out[998].pts - paired(998), MS * deep);
        }
    }

    /// 缓冲很深时，刚放弃的包可能比播到的位置早半秒多，不能当成对方重新计数。
    #[test]
    fn packet_given_up_by_a_deep_buffer_is_not_a_restart() {
        // 切到低延迟模式时缓冲立即变浅，扣住的包全放出来，同样会放弃前面缺的包
        for leave_smooth in [false, true] {
            let mut j = AudioJitter::new(AudioLimits::WASAPI);
            j.set_floor(Some(MS * 450));
            j.set_extra(MS * 150);
            let mut out = Vec::new();
            for i in (0..100).chain(101..158) {
                out.extend(j.push(i, b"x", DUR, DUR * i));
            }
            if leave_smooth {
                j.set_extra(Duration::ZERO);
                j.set_floor(None);
            }
            out.extend(j.poll(DUR * 158));
            assert_eq!(j.next, Some(158), "{leave_smooth}");
            out.extend(j.push(100, b"late", DUR, DUR * 159));
            for i in 158..400 {
                out.extend(j.push(i, b"x", DUR, DUR * (i + 2)));
            }
            assert_eq!(j.stats.resynced, 0, "{leave_smooth}");
            assert_eq!(j.stats.dropped_old, 1);
            assert!(j.held.is_empty());
            if !leave_smooth {
                assert!(out.windows(2).all(|w| w[1].pts == w[0].pts + DUR));
            }
        }
    }
}

#[cfg(test)]
mod repeat_tests {
    use super::*;

    /// 主机发现丢包后，每包隔 10、20 ms 各重复一份。缓冲要自己加深到等得到重复的包。
    #[test]
    fn repeated_packets_replace_most_concealment() {
        for (copies, most) in [(0, 0.06), (2, 0.005)] {
            let mut seed = 7u64;
            let mut random = move || {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                (seed >> 33) as f64 / (1u64 << 31) as f64
            };
            const COUNT: u64 = 60_000;
            let mut arrivals: Vec<_> = (0..COUNT)
                .flat_map(|i| (0..=copies).map(move |c| (i / 2 * 20 + c * 10, i as u32)))
                .filter(|_| random() >= 0.05)
                .collect();
            arrivals.sort_unstable();
            let mut arrivals = arrivals.into_iter().peekable();
            let mut jitter = AudioJitter::new(AudioLimits::WASAPI);
            let dur = Duration::from_millis(10);
            let mut played = 0;
            for t in 0..COUNT * 10 {
                let now = Duration::from_millis(t);
                while let Some((_, seq)) = arrivals.next_if(|(at, _)| *at <= t) {
                    played += jitter.push(seq, b"x", dur, now).len();
                }
                if t % 10 == 5 {
                    played += jitter.poll(now).len();
                }
            }
            let stats = jitter.stats();
            println!("copies={copies} played={played} {stats:?}");
            let missed = played as u64 - stats.pushed + stats.rebased_late;
            assert!((missed as f64) < COUNT as f64 * most, "{copies}: {missed}");
            assert!(stats.max_target_ms <= 60, "{stats:?}");
        }
    }
}
