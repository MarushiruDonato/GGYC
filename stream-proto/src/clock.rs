//! NTP 四时间戳时钟同步与最近 30 秒 RTT 历史记录。

use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use crate::datagram::ClockPong;

const MAX_OFFSET_SAMPLES: usize = 8;
const RTT_HISTORY_WINDOW: Duration = Duration::from_secs(30);

/// 进程单调时钟微秒计数（以创建基准为 0）。
#[derive(Debug, Clone)]
pub struct MonotonicClock {
    origin: Instant,
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self::new()
    }
}

impl MonotonicClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }

    pub fn now_us(&self) -> u64 {
        self.origin.elapsed().as_micros() as u64
    }
}

#[derive(Debug, Default)]
pub struct ClockSync {
    samples: VecDeque<(i64, f64)>, // (offset_us, rtt_ms)
    offset_us: Option<i64>,
    latest_rtt_ms: Option<f64>,
    history: VecDeque<(Instant, Option<f64>)>,
}

impl ClockSync {
    pub fn on_pong(&mut self, pong: ClockPong, client_rx_us: u64, now: Instant) {
        let t1 = pong.client_tx_us as i128;
        let t2 = pong.host_rx_us as i128;
        let t3 = pong.host_tx_us as i128;
        let t4 = client_rx_us as i128;

        let rtt_us = ((t4 - t1) - (t3 - t2)).max(0);
        let rtt_ms = rtt_us as f64 / 1000.0;
        let offset = (((t2 - t1) + (t3 - t4)) / 2) as i64;

        self.latest_rtt_ms = Some(rtt_ms);
        self.samples.push_back((offset, rtt_ms));
        while self.samples.len() > MAX_OFFSET_SAMPLES {
            self.samples.pop_front();
        }
        if let Some((best_offset, _)) = self
            .samples
            .iter()
            .copied()
            .min_by(|a, b| a.1.total_cmp(&b.1))
        {
            self.offset_us = Some(best_offset);
        }

        self.history.push_back((now, Some(rtt_ms)));
        self.prune_history(now);
    }

    pub fn record_timeout(&mut self, now: Instant) {
        self.history.push_back((now, None));
        self.prune_history(now);
    }

    fn prune_history(&mut self, now: Instant) {
        while let Some((t, _)) = self.history.front() {
            if now.saturating_duration_since(*t) > RTT_HISTORY_WINDOW {
                self.history.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn is_synced(&self) -> bool {
        self.offset_us.is_some()
    }

    pub fn latest_rtt_ms(&self) -> Option<f64> {
        self.latest_rtt_ms
    }

    /// 已知主机某帧采集时间 `host_capture_ts_us` 和当前本机单调时间 `client_now_us`，
    /// 估算该帧从主机采集到此刻的单程耗时（毫秒）。
    pub fn elapsed_since_host_capture_ms(&self, host_capture_ts_us: u64, client_now_us: u64) -> Option<f64> {
        let offset = self.offset_us?;
        let est_host_now = i128::from(client_now_us) + i128::from(offset);
        let diff_us = est_host_now - i128::from(host_capture_ts_us);
        if diff_us >= 0 {
            Some(diff_us as f64 / 1000.0)
        } else {
            Some(0.0)
        }
    }

    pub fn rtt_history(&self) -> Vec<(f32, Option<f32>)> {
        let Some(&(last_t, _)) = self.history.back() else {
            return Vec::new();
        };
        self.history
            .iter()
            .map(|&(t, rtt)| {
                let age_s = last_t.saturating_duration_since(t).as_secs_f32();
                (age_s, rtt.map(|v| v as f32))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_offset_and_capture_delay() {
        let mut sync = ClockSync::default();
        let now = Instant::now();
        // 主机时钟领先控制端 5_000_000 us，单程传播 2_000 us (RTT = 4 ms)
        let pong = ClockPong {
            seq: 1,
            client_tx_us: 100_000,
            host_rx_us: 5_102_000,
            host_tx_us: 5_102_100,
        };
        sync.on_pong(pong, 104_100, now);
        assert!(sync.is_synced());
        assert!((sync.latest_rtt_ms().unwrap() - 4.0).abs() < 0.01);
        let delay = sync
            .elapsed_since_host_capture_ms(5_100_000, 110_000)
            .unwrap();
        assert!((delay - 10.0).abs() < 0.1);
    }
}
