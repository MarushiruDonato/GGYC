//! 盯着会话循环有没有卡住，卡住时记下当时在做什么。循环卡住时收包、送解码全停，
//! 看起来和断网一样，光看丢包率分不出来。

use std::time::{Duration, Instant};

/// 会话循环停顿超过这么久就记一次。
const LOOP_STALL: Duration = Duration::from_millis(100);

pub struct LoopWatch {
    who: &'static str,
    /// 定时器隔这么久本来就该到一次
    every: Duration,
    doing: &'static str,
    since: Instant,
    last_tick: Instant,
    /// 某件事处理得太久的次数
    pub blocked: u64,
    /// 没有哪件事做得久、循环却没轮到运行的次数
    pub unscheduled: u64,
}

impl LoopWatch {
    pub fn new(who: &'static str, every: Duration) -> Self {
        let now = Instant::now();
        Self { who, every, doing: "", since: now, last_tick: now, blocked: 0, unscheduled: 0 }
    }

    /// 开始处理一件事。
    pub fn enter(&mut self, doing: &'static str) {
        self.doing = doing;
        self.since = Instant::now();
    }

    /// 处理完了，回去等。
    pub fn idle(&mut self) {
        let took = self.since.elapsed();
        if !self.doing.is_empty() && took >= LOOP_STALL {
            self.blocked += 1;
            diag::warn!("{}: session loop blocked {} ms while handling {}", self.who, took.as_millis(), self.doing);
            // 已经说明原因了，不再按“没轮到运行”报一次
            self.last_tick = Instant::now();
        }
        self.doing = "";
    }

    /// 定时器到了。没有哪件事做得久、定时器却晚了很多，就是线程没轮到运行。
    pub fn tick(&mut self) {
        let gap = self.last_tick.elapsed();
        if gap >= LOOP_STALL.max(self.every * 2) {
            self.unscheduled += 1;
            diag::warn!("{}: session loop was not scheduled for {} ms", self.who, gap.as_millis());
        }
        self.last_tick = Instant::now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_slow_handling_and_missed_ticks_separately() {
        let mut w = LoopWatch::new("test", Duration::from_millis(10));
        w.enter("work");
        std::thread::sleep(LOOP_STALL);
        w.idle();
        w.tick();
        assert_eq!((w.blocked, w.unscheduled), (1, 0));
        std::thread::sleep(LOOP_STALL);
        w.tick();
        assert_eq!((w.blocked, w.unscheduled), (1, 1));
    }
}
