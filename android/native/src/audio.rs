//! 声音队列：按序交给播放线程，缺的包先等重发，等不到就让解码器补一段近似的声音。
//!
//! 声卡里有多少余量只有播放线程知道，所以由它决定还能等多久，这里决定给什么：
//! - 接得上的包立即给，不额外缓冲。
//! - 缺的包等到声卡快没声音了才放弃，用补的声音占住它的位置。少播一包，声卡余量就永远少 10 ms，
//!   丢几包以后每个包都压着点，持续卡顿。
//! - 放弃以后包又到了，说明余量不够等到重发：多补一段，余量加深 10 ms。一段时间没丢包再减回去。
//! - 断流后一起到的包攒成了延迟：连着一段时间都取不空，就跳过一个。

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use bytes::Bytes;

/// 一包的时长。
const FRAME_MS: u32 = 10;
const FRAME: Duration = Duration::from_millis(FRAME_MS as u64);
/// 有播放延迟时，包一直比排期晚（对方时钟偏慢、停过一阵、线路变慢），排期每包往后追上差距的几分之一。
const CATCH_UP: u32 = 100;
/// 等缺的包时，后面的包会在这里排队，声卡余量越深排得越多，这不算积压。
const CAPACITY: usize = 30;
/// 这么久都没取空就是真的积压了，只留这么多包。
const BACKLOG: Duration = Duration::from_millis(500);
const BACKLOG_KEEP: usize = 6;
/// 有意的播放延迟（最长 450 ms 的画面缓冲加 300 ms 的手动延后）最多再占这么多包。
const MAX_HELD: u128 = 88;
/// 没有新包时最多连着补这么多段，再长就停下来等：补的声音会越来越不像。
const MAX_EXPAND: u32 = 5;
/// 缺得比这还多就不补，直接接后面的。
const MAX_GAP: u32 = 10;
/// 停下来以后只从最近这么多包接着播。电脑端每 20 ms 一起发两包。
const RESUME: usize = 2;
/// 比该播的早这么多包以内算晚到，更早就是对方重新计数了。
const LATE: u32 = 100;
/// 声卡余量最多加深这么多。
const MAX_EXTRA_MS: u32 = 60;
/// 这么久没有缺包，余量减一档。
const CALM: Duration = Duration::from_secs(30);
/// 连着这么久都取不空才算积压。
const STANDING: Duration = Duration::from_secs(2);

struct Packet {
    seq: u32,
    data: Bytes,
    due: Instant,
}

/// 交给播放线程的一段声音，都能直接送进 Opus 解码器。
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Sound {
    pub data: Bytes,
    pub seq: u32,
    /// 声卡余量要比平时多多少毫秒
    pub extra_ms: u32,
    /// 是补的，不是收到的
    pub concealed: bool,
}

pub(crate) struct AudioQueue {
    packets: VecDeque<Packet>,
    /// 下一个该播的序号
    expected: Option<u32>,
    /// 没在播：还没开始，或断流后停了下来
    idle: bool,
    /// 后面的包没到时先补了几段。之后发现那几包确实丢了，就不用再补
    filled: u32,
    /// 最近放弃的包，再到就是等得不够久
    given_up: VecDeque<u32>,
    grow: bool,
    /// 播放延迟变大时，连着补了几段来等
    stretched: u32,
    /// 有播放延迟时的排期：(序号, 不耽搁的话什么时候到)
    pace: Option<(u32, Instant)>,
    extra_ms: u32,
    last_gap: Option<Instant>,
    /// 上次取空的时刻
    emptied: Option<Instant>,
    toc: u8,
}

impl Default for AudioQueue {
    fn default() -> Self {
        Self {
            packets: VecDeque::new(), expected: None, idle: true, filled: 0, given_up: VecDeque::new(),
            grow: false, stretched: 0, pace: None, extra_ms: 0, last_gap: None, emptied: None, toc: 0,
        }
    }
}

impl AudioQueue {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// 收到一包。`hold` 是有意的播放延迟。
    pub fn push(&mut self, seq: u32, payload: &[u8], hold: Duration, now: Instant) {
        let Some(toc) = payload.first() else { return };
        self.toc = *toc;
        if let Some(expected) = self.expected {
            let behind = expected.wrapping_sub(seq);
            if (1..=LATE).contains(&behind) {
                if let Some(at) = self.given_up.iter().position(|s| *s == seq) {
                    self.given_up.remove(at);
                    self.grow |= self.deepen(now);
                }
                return;
            }
            if behind > LATE && behind < u32::MAX / 2 {
                self.clear();
                self.toc = *toc;
            }
        }
        // 队列只跨几十个序号，用回绕差排序
        let at = self.packets.partition_point(|p| seq.wrapping_sub(p.seq) as i32 > 0);
        let next = self.packets.get(at);
        if next.is_some_and(|p| p.seq == seq) {
            return;
        }
        let due = self.due(seq, hold, now);
        // 延迟调小以后，前面按旧延迟排的包也要提前
        for earlier in self.packets.range_mut(..at) {
            earlier.due = earlier.due.min(due);
        }
        let due = self.packets.get(at).map_or(due, |next| next.due.min(due));
        self.packets.insert(at, Packet { seq, data: Bytes::copy_from_slice(payload), due });
        let capacity = CAPACITY + (hold.as_millis() / u128::from(FRAME_MS)).min(MAX_HELD) as usize;
        if self.packets.len() > capacity {
            self.packets.drain(..self.packets.len() - capacity);
            self.skip_to_front();
        }
    }

    /// 不延迟就马上能播。有延迟时按序号等间隔地播，不跟着每包到达的早晚走，延迟才能吸收抖动。
    fn due(&mut self, seq: u32, hold: Duration, now: Instant) -> Instant {
        if hold.is_zero() {
            self.pace = None;
            return now;
        }
        let on_time = self.pace.and_then(|(from, at)| {
            let ahead = seq.wrapping_sub(from) as i32;
            let shift = FRAME * ahead.unsigned_abs();
            if ahead < 0 { at.checked_sub(shift) } else { Some(at + shift) }
        });
        // 比排期早到说明线路变快了，马上跟上。声音已经停了又晚得连延迟都盖不住，
        // 就重新排；还在补声音时照旧，晚到的一批才能接着播
        let on_time = on_time.filter(|at| !self.idle || now.saturating_duration_since(*at) <= hold).map_or(now, |at| at.min(now));
        if self.pace.is_none_or(|(from, _)| seq.wrapping_sub(from) as i32 > 0) {
            self.pace = Some((seq, on_time + now.saturating_duration_since(on_time) / CATCH_UP));
        }
        on_time + hold
    }

    /// 取下一段声音。`urgent` 表示声卡快没声音了，缺的包不能再等。
    pub fn next(&mut self, now: Instant, urgent: bool) -> Option<Sound> {
        let front = self.packets.front().filter(|p| p.due <= now).map(|p| p.seq);
        if self.idle {
            front?;
            while self.packets.len() > RESUME && self.packets[1].due <= now {
                self.packets.pop_front();
            }
            self.idle = false;
            self.emptied = Some(now);
            self.skip_to_front();
            return self.play(now);
        }
        let expected = self.expected?;
        // 声卡快空了，前面又缺着包：后面的包没到点也按缺包处理
        let front = front.or_else(|| self.packets.front().map(|p| p.seq).filter(|seq| urgent && *seq != expected));
        let Some(front) = front else {
            if !urgent {
                return None;
            }
            if let Some(due) = self.packets.front().map(|p| p.due) {
                // 只差一点就提前播。差得多是播放延迟调大了，补几段声音过渡，还不够就停下来等
                if due <= now + FRAME {
                    return self.play(now);
                }
                if self.stretched >= MAX_EXPAND {
                    self.idle = true;
                    return None;
                }
                self.stretched += 1;
                return Some(self.conceal(expected));
            }
            if self.filled >= MAX_EXPAND {
                self.idle = true;
                return None;
            }
            self.filled += 1;
            self.last_gap = Some(now);
            return Some(self.conceal(expected));
        };
        if std::mem::take(&mut self.grow) {
            return Some(self.conceal(expected));
        }
        let gap = front.wrapping_sub(expected);
        if gap == 0 {
            // 没丢，只是来晚了，声卡差点断：余量加深。补过的那几段已经让余量变多了
            if self.filled > 0 {
                self.deepen(now);
            }
            return self.play(now);
        }
        self.last_gap = Some(now);
        if gap > MAX_GAP {
            self.skip_to_front();
            return self.next(now, urgent);
        }
        if self.filled > 0 {
            for _ in 0..self.filled.min(gap) {
                self.give_up();
            }
            self.filled = 0;
            return self.next(now, urgent);
        }
        if !urgent {
            return None;
        }
        let seq = self.give_up();
        Some(self.conceal(seq))
    }

    /// 下一次值得再取的时刻；没有就等新包。
    pub fn wake_at(&self, now: Instant) -> Option<Instant> {
        self.packets.front().map(|p| p.due).filter(|due| *due > now)
    }

    /// 现在没在播，补声音没有意义，只能等新包。
    pub fn idle(&self) -> bool {
        self.idle
    }

    fn skip_to_front(&mut self) {
        self.expected = self.packets.front().map(|p| p.seq);
        self.filled = 0;
        self.grow = false;
    }

    fn give_up(&mut self) -> u32 {
        let seq = self.expected.unwrap_or_default();
        self.expected = Some(seq.wrapping_add(1));
        if self.given_up.len() == MAX_GAP as usize {
            self.given_up.pop_front();
        }
        self.given_up.push_back(seq);
        seq
    }

    fn deepen(&mut self, now: Instant) -> bool {
        self.last_gap = Some(now);
        let deeper = self.extra_ms < MAX_EXTRA_MS;
        if deeper {
            self.extra_ms += FRAME_MS;
        }
        deeper
    }

    fn play(&mut self, now: Instant) -> Option<Sound> {
        if self.emptied.is_some_and(|at| now.saturating_duration_since(at) >= BACKLOG) {
            let ready = self.packets.iter().take_while(|p| p.due <= now).count();
            self.packets.drain(..ready.saturating_sub(BACKLOG_KEEP));
        }
        let mut packet = self.packets.pop_front()?;
        self.filled = 0;
        self.stretched = 0;
        if self.extra_ms > 0 && self.last_gap.is_none_or(|at| now.saturating_duration_since(at) >= CALM) {
            self.extra_ms -= FRAME_MS;
            self.last_gap = Some(now);
        }
        let next_ready = self.packets.front().is_some_and(|p| p.due <= now && p.seq == packet.seq.wrapping_add(1));
        if !next_ready {
            self.emptied = Some(now);
        } else if self.emptied.is_none_or(|at| now.saturating_duration_since(at) >= STANDING) {
            self.emptied = Some(now);
            packet = self.packets.pop_front()?;
        }
        self.expected = Some(packet.seq.wrapping_add(1));
        Some(Sound { data: packet.data, seq: packet.seq, extra_ms: self.extra_ms, concealed: false })
    }

    /// 只有首字节、没有内容的 Opus 包表示这一段丢了，解码器会按前面的声音补出同样长的一段。
    fn conceal(&self, seq: u32) -> Sound {
        Sound { data: Bytes::copy_from_slice(&[self.toc & 0xfc]), seq, extra_ms: self.extra_ms, concealed: true }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Duration = Duration::ZERO;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn payload(seq: u32) -> [u8; 3] {
        [0xf7, seq as u8, 0]
    }

    /// 现在能取出的全部声音，补的记作负数。
    fn drain(q: &mut AudioQueue, now: Instant, urgent: bool) -> Vec<i64> {
        std::iter::from_fn(|| q.next(now, urgent)).map(|s| if s.concealed { -i64::from(s.seq) } else { s.seq.into() }).collect()
    }

    #[test]
    fn missing_packets_are_awaited_then_concealed() {
        let (mut q, now) = (AudioQueue::default(), Instant::now());
        for seq in [u32::MAX, 1, 0, 3, 3, 4] {
            q.push(seq, &payload(seq), NONE, now);
        }
        // 开始时只留最近两包，重复的不算；2 号还可以等
        assert_eq!(drain(&mut q, now, false), [3, 4]);
        q.push(6, &payload(6), NONE, now);
        assert!(drain(&mut q, now, false).is_empty());
        q.push(5, &payload(5), NONE, now + ms(10));
        assert_eq!(drain(&mut q, now + ms(10), false), [5, 6]);
        q.push(8, &payload(8), NONE, now + ms(20));
        let sound = q.next(now + ms(20), true).unwrap();
        assert_eq!(sound, Sound { data: Bytes::from_static(&[0xf4]), seq: 7, extra_ms: 0, concealed: true });
        assert_eq!(drain(&mut q, now + ms(20), true)[..1], [8]);
    }

    /// 声卡余量深时，缺的包能等上一两百毫秒，这期间排队的包一个都不能丢。
    #[test]
    fn packets_queued_behind_a_missing_one_are_all_played() {
        let (mut q, now) = (AudioQueue::default(), Instant::now());
        q.push(0, &payload(0), NONE, now);
        assert_eq!(drain(&mut q, now, false), [0]);
        for seq in 2..=16 {
            q.push(seq, &payload(seq), NONE, now + ms(10) * seq);
            assert!(q.next(now + ms(10) * seq, false).is_none());
        }
        assert_eq!(q.next(now + ms(170), true).unwrap().seq, 1);
        assert_eq!(drain(&mut q, now + ms(170), false), (2..=16).collect::<Vec<_>>());
    }

    #[test]
    fn repeats_that_come_too_late_deepen_the_buffer_until_calm() {
        let (mut q, now) = (AudioQueue::default(), Instant::now());
        for seq in [0, 2] {
            q.push(seq, &payload(seq), NONE, now);
        }
        assert_eq!(drain(&mut q, now, false), [0]);
        assert_eq!(q.next(now, true).unwrap().seq, 1);
        assert_eq!(q.next(now, true).unwrap().seq, 2);
        // 多补一段，声卡余量才会真的变多；同一个包再到不算
        q.push(1, &payload(1), NONE, now + ms(5));
        q.push(1, &payload(1), NONE, now + ms(6));
        q.push(3, &payload(3), NONE, now + ms(20));
        let sound = q.next(now + ms(20), false).unwrap();
        assert!(sound.concealed && sound.extra_ms == 10);
        assert_eq!(drain(&mut q, now + ms(20), false), [3]);
        q.push(4, &payload(4), NONE, now + CALM + ms(20));
        assert_eq!(q.next(now + CALM + ms(20), false).unwrap().extra_ms, 0);
    }

    #[test]
    fn sound_filled_in_during_a_stall_counts_for_packets_that_never_arrive() {
        let (mut q, now) = (AudioQueue::default(), Instant::now());
        q.push(0, &payload(0), NONE, now);
        assert_eq!(drain(&mut q, now, false), [0]);
        assert!(q.next(now, true).unwrap().concealed);
        assert!(q.next(now, true).unwrap().concealed);
        q.push(3, &payload(3), NONE, now);
        assert_eq!(drain(&mut q, now, false), [3]);
        // 彻底断流只补一小段，恢复后从最近的包接着播
        assert_eq!(drain(&mut q, now, true).len(), MAX_EXPAND as usize);
        assert!(q.idle());
        for seq in 10..15 {
            q.push(seq, &payload(seq), NONE, now + ms(200));
        }
        assert_eq!(drain(&mut q, now + ms(200), false), [13, 14]);
    }

    #[test]
    fn backlog_is_bounded_and_worked_off() {
        let (mut q, now) = (AudioQueue::default(), Instant::now());
        q.push(0, &payload(0), NONE, now);
        assert_eq!(drain(&mut q, now, false), [0]);
        for seq in 1..=20 {
            q.push(seq, &payload(seq), NONE, now);
        }
        // 声卡一次取一包，每 10 ms 又来一包，积压不会自己变少：先裁到 6 包，再隔一阵跳过一个，直到只剩正要播的
        for i in 0..2000u32 {
            let at = now + ms(10) * i;
            assert!(!q.next(at, false).unwrap().concealed);
            q.push(21 + i, &payload(i), NONE, at);
            assert!(q.packets.len() <= if i < 51 { 20 } else { BACKLOG_KEEP }, "{i}");
        }
        assert_eq!(q.packets.len(), 1);
    }

    #[test]
    fn playout_delay_holds_packets_and_a_restarted_count_is_followed() {
        let (mut q, now) = (AudioQueue::default(), Instant::now());
        for i in 0..80 {
            q.push(1000 + i, &payload(i), ms(100), now);
        }
        assert_eq!(q.packets.len(), 40);
        assert_eq!(q.wake_at(now), Some(now + ms(100)));
        assert!(q.next(now + ms(99), true).is_none());
        // 同时到的一批按序号排开，最后到的那个最准
        assert!(q.next(now + ms(100), false).is_some());
        q.push(5, &payload(5), NONE, now + ms(100));
        assert_eq!(drain(&mut q, now + ms(100), false), [5]);
    }

    /// 流畅模式和声音延后都有播放延迟，它要能吸收抖动，不能丢好包，也不能补声音。
    #[test]
    fn playout_delay_absorbs_jitter() {
        for hold in [40, 60, 300] {
            let start = Instant::now();
            let mut seed = 7u64;
            let mut q = AudioQueue::default();
            let mut arrivals: Vec<_> = (0..20_000u64).map(|i| {
                if i % 2 == 0 {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                }
                // 平时起伏 6 ms，每秒有一对晚 30 ms
                (i / 2 * 20 + (seed >> 33) % 6 + if i % 100 / 2 == 40 { 30 } else { 0 }, i as u32)
            }).collect();
            arrivals.sort();
            let mut arrivals = arrivals.into_iter().peekable();
            let (mut level, mut last, mut underruns, mut delay) = (0i64, None, 0, 0);
            for t in 0..199_900 {
                let now = start + ms(t);
                while let Some((_, seq)) = arrivals.next_if(|(at, _)| *at <= t) {
                    q.push(seq, &payload(seq), ms(hold), now);
                }
                while level <= 30 {
                    let Some(sound) = q.next(now, level <= 8) else { break };
                    level = if level == 0 { 40 } else { level + 10 };
                    if t > hold + 200 {
                        assert!(!sound.concealed && last.is_none_or(|last| sound.seq == last + 1), "{hold}: {last:?} {sound:?}");
                        delay = t as i64 - i64::from(sound.seq) * 10;
                    }
                    last = Some(sound.seq);
                }
                level = (level - 1).max(0);
                underruns += u32::from(level == 0 && t > hold + 200);
            }
            println!("hold={hold} underruns={underruns} delay={delay}");
            assert_eq!(underruns, 0, "{hold}");
            assert!((delay - hold as i64).abs() <= 45, "{hold}: {delay}");
        }
    }

    /// 有播放延迟时停 `gap` 毫秒，再播 `after` 毫秒，返回 (补了几段, 收到却没播的包数, 最后的延迟)。
    /// `burst`：网络卡住，积下的包一起到；否则是对方停发，序号接着往下走。
    fn pause(hold: u64, gap: u64, burst: bool, after: u64) -> (u32, u32, i64) {
        let (mut q, start) = (AudioQueue::default(), Instant::now());
        let arrive = |seq: u32| {
            let at = u64::from(seq) * 10;
            if at < 2_000 { at } else if burst { at.max(2_000 + gap) } else { at + gap }
        };
        let (mut level, mut next, mut concealed, mut played, mut delay) = (0i64, 0u32, 0, 0, 0);
        for t in 0..2_000 + gap + after {
            let now = start + ms(t);
            while arrive(next) <= t {
                q.push(next, &payload(next), ms(hold), now);
                next += 1;
            }
            while level <= 30 {
                let Some(sound) = q.next(now, level <= 8) else { break };
                level = if level == 0 { 40 } else { level + 10 };
                if sound.concealed {
                    concealed += 1;
                } else {
                    played += 1;
                    delay = t as i64 - arrive(sound.seq) as i64;
                }
            }
            level = (level - 1).max(0);
        }
        (concealed, next - played - q.packets.len() as u32, delay)
    }

    #[test]
    fn playout_delay_survives_a_pause_at_the_other_end() {
        for (hold, gap) in [60, 100, 300].into_iter().flat_map(|hold| [hold / 2, hold + 40, 3_000].map(|gap| (hold, gap))) {
            let (concealed, lost, delay) = pause(hold, gap, false, 3_000);
            println!("hold={hold} gap={gap} concealed={concealed} lost={lost} delay={delay}");
            assert!(lost == 0 && (hold as i64 - 45..=hold as i64).contains(&delay), "{hold} {gap}: {lost} {delay}");
        }
    }

    /// 网络卡一下，积下的包一起到：马上接着播，不能多补，也不能扔。
    #[test]
    fn a_stall_longer_than_the_playout_delay_wastes_nothing() {
        for gap in [70, 100, 120] {
            let (concealed, lost, _) = pause(60, gap, true, 1_000);
            assert!(concealed <= 5 && lost == 0, "{gap}: {concealed} {lost}");
        }
    }

    /// 有播放延迟时连丢几包，补的和丢的一样多，否则多出来的要靠跳过好包消掉。
    #[test]
    fn a_burst_lost_under_playout_delay_is_filled_exactly() {
        for (hold, lost) in [60, 90, 200].into_iter().flat_map(|hold| (1..=MAX_GAP).map(move |lost| (hold, lost))) {
            let (mut q, start) = (AudioQueue::default(), Instant::now());
            let (mut level, mut concealed) = (0i64, 0);
            for t in 0..3_000u64 {
                let (now, seq) = (start + ms(t), (t / 10) as u32);
                if t % 10 == 0 && !(100..100 + lost).contains(&seq) {
                    q.push(seq, &payload(seq), ms(hold), now);
                }
                while level <= 30 {
                    let Some(sound) = q.next(now, level <= 8) else { break };
                    level = if level == 0 { 40 } else { level + 10 };
                    concealed += u32::from(sound.concealed);
                }
                level = (level - 1).max(0);
            }
            assert_eq!(concealed, lost, "{hold}");
        }
    }

    /// 有播放延迟时丢了一长串，后面的包早早到了但还没到点：补几段就停，到点再接着播。
    #[test]
    fn a_long_burst_under_playout_delay_stops_filling_in() {
        for hold in [60, 200, 500] {
            let (mut q, start) = (AudioQueue::default(), Instant::now());
            let (mut level, mut concealed, mut resumed) = (0i64, 0, None);
            for t in 0..4_000u64 {
                let (now, seq) = (start + ms(t), (t / 10) as u32);
                if t % 10 == 0 && !(100..120).contains(&seq) {
                    q.push(seq, &payload(seq), ms(hold), now);
                }
                while level <= 30 {
                    let Some(sound) = q.next(now, level <= 8) else { break };
                    level = if level == 0 { 40 } else { level + 10 };
                    concealed += u32::from(sound.concealed);
                    if sound.seq == 120 && !sound.concealed {
                        resumed = Some(t);
                    }
                }
                level = (level - 1).max(0);
            }
            println!("hold={hold} concealed={concealed} resumed={resumed:?}");
            assert!(concealed <= MAX_EXPAND * 2, "{hold}: {concealed}");
            assert!(resumed.is_some_and(|t| (1_190 + hold..=1_200 + hold).contains(&t)), "{hold}: {resumed:?}");
        }
    }

    #[test]
    fn changing_the_playout_delay_takes_effect_without_losing_packets_for_good() {
        let (mut q, start) = (AudioQueue::default(), Instant::now());
        let (mut level, mut seen) = (0i64, Vec::new());
        for t in 0..60_000u64 {
            let (now, seq) = (start + ms(t), (t / 10) as u32);
            let hold = if (20_000..40_000).contains(&t) { 200 } else { 0 };
            if t % 10 == 0 {
                q.push(seq, &payload(seq), ms(hold), now);
            }
            while level <= 30 {
                let Some(sound) = q.next(now, level <= 8) else { break };
                level = if level == 0 { 40 } else { level + 10 };
                if !sound.concealed {
                    seen.push((t, t as i64 - i64::from(sound.seq) * 10));
                }
            }
            level = (level - 1).max(0);
        }
        let at = |t: u64| seen.iter().rfind(|(when, _)| *when <= t).unwrap().1;
        println!("{} {} {} {}", at(19_000), at(21_000), at(39_000), at(59_000));
        assert!(at(19_000) <= 30 && (160..=230).contains(&at(21_000)) && (160..=230).contains(&at(39_000)) && at(59_000) <= 30);
    }

    /// 按电脑端的节奏每 20 ms 发两包，`base` 是声卡平时的余量。返回 (补的比例, 收到却没播的包, 声卡断的次数, 最后的加深量)。
    fn play_over(base: i64, loss: f64, copies: u64) -> (f64, u32, u32, u32) {
        let start = Instant::now();
        let mut seed = 7u64;
        let mut random = move || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as f64 / (1u64 << 31) as f64
        };
        const COUNT: u64 = 60_000;
        let mut arrivals: Vec<_> = (0..COUNT)
            .flat_map(|i| (0..=copies).map(move |c| (i / 2 * 20 + c * 10, i as u32)))
            .filter(|_| random() >= loss)
            .collect();
        arrivals.sort();
        let mut arrivals = arrivals.into_iter().peekable();
        let mut q = AudioQueue::default();
        let (mut level, mut depth, mut played, mut concealed, mut underruns) = (0i64, base, 0u32, 0u32, 0u32);
        let (mut skipped, mut last) = (0, None);
        for t in 0..COUNT * 10 {
            let now = start + ms(t);
            while let Some((_, seq)) = arrivals.next_if(|(at, _)| *at <= t) {
                q.push(seq, &payload(seq), NONE, now);
            }
            while level <= depth - 10 {
                let Some(sound) = q.next(now, level <= 8) else { break };
                if level == 0 {
                    // 声卡空了，先垫一段静音
                    level = depth - 10;
                }
                depth = base + i64::from(sound.extra_ms);
                level += 10;
                played += 1;
                concealed += u32::from(sound.concealed);
                if let Some(last) = last.replace(sound.seq) {
                    skipped += sound.seq.saturating_sub(last + 1);
                }
            }
            level = (level - 1).max(0);
            underruns += u32::from(level == 0);
        }
        (f64::from(concealed) / f64::from(played), skipped, underruns, q.extra_ms)
    }

    #[test]
    fn lossy_links_neither_drain_the_sound_card_nor_waste_the_repeats() {
        for (loss, copies, most) in [(0.0, 0, 0.0), (0.05, 0, 0.06), (0.05, 1, 0.006), (0.05, 2, 0.002), (0.1, 2, 0.006)] {
            for base in [40, 90, 200] {
                let (concealed, skipped, underruns, extra) = play_over(base, loss, copies);
                println!("base={base} loss={loss} copies={copies}: concealed={concealed:.4} skipped={skipped} underruns={underruns} extra={extra}");
                assert!(concealed <= most, "{base} {loss} {copies}: {concealed}");
                // 余量加深后又减回去时，会跳过多攒的那一包
                assert!(skipped <= 25, "{base} {loss} {copies}: {skipped}");
                assert_eq!(underruns, 0, "{base} {loss} {copies}");
            }
        }
    }
}
