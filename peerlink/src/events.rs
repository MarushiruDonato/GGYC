//! 核心库向界面层报告的事件。库本身不打印任何东西，命令行、图形界面各自决定怎么显示。

use std::{net::SocketAddr, sync::Arc};

#[derive(Debug, Clone)]
pub enum Event {
    /// 没连上信令服务器，对方可能找不到本机。
    SignalingOffline,

    // 配对
    /// 配对码已生成，等待对方输入。`expires_in_secs` 秒后过期，到时会换一个新的再报告一次。
    PairCode { code: String, expires_in_secs: u64 },
    /// 收到一次口令错误的配对请求。
    PairRejected { failures: usize, max: usize },
    /// 一次配对请求出错（不影响继续等待）。
    PairError { error: String },

    // 建立连接
    /// 正在通过信令联系对方。
    Connecting { device: String },
    /// 临时连接：已找到对方，正在等对方的用户点“允许”。
    AwaitingApproval,
    /// 已连上对方信令，正在探测并交换候选地址。
    Exchanging,
    /// 正在打洞。
    Punching,
    /// 正在进行第 `round` 轮打洞（最多 `max` 轮）。
    PunchRound { round: u32, max: u32 },
    /// 打洞失败，准备重试。
    Retrying { error: String },
    /// 直连通道已建立。`device` 是对方的设备名。
    Connected { device: String, addr: SocketAddr },

    // 被控端
    /// 拒绝了一台未配对的设备。
    Unpaired { id: String },

    // 串流隧道
    /// 一台已配对设备请求建立串流隧道，但打洞失败（继续等待下一次）。
    /// `error` 里带完整的打洞诊断信息。
    TunnelFailed { device: String, error: String },
}

/// 事件接收者。可能在任意线程被调用，不要在里面做耗时的事。
pub type Sink = Arc<dyn Fn(Event) + Send + Sync>;
