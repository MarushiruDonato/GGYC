//! 线路统计，主控端和被控端都用。

use std::time::{Duration, Instant};

/// 多久看一次要不要让路。
pub const TRAFFIC_CHECK: Duration = Duration::from_millis(100);
const REPORT: Duration = Duration::from_secs(10);

pub struct TrafficLog {
    at: Instant,
    moved: u64,
}

impl Default for TrafficLog {
    fn default() -> Self {
        Self::new()
    }
}

impl TrafficLog {
    pub fn new() -> Self {
        Self { at: Instant::now(), moved: 0 }
    }

    pub fn report(&mut self, conn: &quinn::Connection) {
        if self.at.elapsed() <= REPORT {
            return;
        }
        self.at = Instant::now();
        let stats = conn.stats();
        let (path, bytes) = (stats.path, stats.udp_tx.bytes + stats.udp_rx.bytes);
        // 没在传东西时只有保活包，不记
        if bytes - self.moved > 1 << 20 {
            diag::log!(
                "files: path rtt={:?} cwnd={} lost={}/{} mtu={} moved={}",
                path.rtt, path.cwnd, path.lost_packets, path.sent_packets, path.current_mtu, bytes - self.moved
            );
        }
        self.moved = bytes;
    }
}
