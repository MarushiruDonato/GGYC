//! 不把主动切屏、心跳暂停、网络丢包算成显卡故障。只有采集/编码实际失败才计数。

use std::time::{Duration, Instant};

// 给 WGC → DXGI、切换编码器、驱动短暂复位留机会。管线启动成功但马上又挂掉也要计数。
const MAX_FAILURES: u32 = 6;
const FAILURE_WINDOW: Duration = Duration::from_secs(15);
const STABLE_VIDEO: Duration = Duration::from_secs(5);
const DRIVER_TIMEOUT: Duration = Duration::from_secs(10);

/// 原生驱动调用不能强制取消。只有服务能替换整个进程时才可放弃等待，放弃后必须
/// 结束会话并请求新代理，不能在旧线程还占着显卡时再创建另一条管线。
pub(crate) async fn wait_for_driver<F: Future>(restart_at: Option<Instant>, operation: F) -> Option<F::Output> {
    let Some(at) = restart_at else { return Some(operation.await) };
    let deadline = at.max(Instant::now() + DRIVER_TIMEOUT);
    tokio::time::timeout_at(deadline.into(), operation).await.ok()
}

#[derive(Default)]
pub(crate) struct VideoRecovery {
    failures: u32,
    since: Option<Instant>,
    stable_since: Option<Instant>,
    check_adapters: bool,
    pub(crate) recovering: bool,
}

impl VideoRecovery {
    pub(crate) fn failed(&mut self) {
        self.failures += 1;
        self.since.get_or_insert_with(Instant::now);
        self.stable_since = None;
        self.check_adapters = true;
        self.recovering = true;
    }

    pub(crate) fn frame(&mut self, now: Instant) {
        self.recovering = false;
        if self.failures > 0 && now.saturating_duration_since(*self.stable_since.get_or_insert(now)) >= STABLE_VIDEO {
            *self = Self::default();
        }
    }

    pub(crate) fn take_check(&mut self) -> bool {
        std::mem::take(&mut self.check_adapters)
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.failures >= MAX_FAILURES || self.since.is_some_and(|t| t.elapsed() >= FAILURE_WINDOW)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief_success_clears_the_notice_but_not_the_budget() {
        let mut r = VideoRecovery::default();
        for attempt in 1..=MAX_FAILURES {
            r.failed();
            assert!(r.recovering && r.take_check());
            assert!(!r.take_check());
            assert_eq!(r.exhausted(), attempt == MAX_FAILURES);
            r.frame(Instant::now());
            assert!(!r.recovering);
        }
        r.frame(Instant::now() + STABLE_VIDEO);
        assert!(!r.exhausted());
        r.failed();
        r.since = Instant::now().checked_sub(FAILURE_WINDOW);
        assert!(r.exhausted());
    }
}
