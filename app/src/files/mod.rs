//! 被控端接受连接，Windows 文件进程以登录用户可用的管理员权限读取、普通权限修改。
//! 主控端按设备管理连接和任务队列。协议和队列本身在 `file-transfer` 库里。

use std::time::{Duration, Instant};

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) mod host;
#[cfg(any(target_os = "windows", target_os = "macos"))]
pub(crate) mod link;
#[cfg(target_os = "windows")]
pub(crate) mod worker;

/// 两端都需要的线路统计，不能依赖仅在 Windows 编译的主控文件窗口。
const TRAFFIC_CHECK: Duration = Duration::from_millis(100);
const REPORT: Duration = Duration::from_secs(10);

struct TrafficLog {
    at: Instant,
    moved: u64,
}

impl TrafficLog {
    fn new() -> Self {
        Self { at: Instant::now(), moved: 0 }
    }

    fn report(&mut self, conn: &quinn::Connection) {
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
