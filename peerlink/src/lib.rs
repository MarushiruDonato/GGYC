//! peerlink 核心库：设备配对、打洞和文件收发。
//!
//! 库不读写终端，进度和状态通过 [`events::Sink`] 报告，供命令行和图形界面复用。

pub mod doctor;
pub mod events;
pub mod net;
pub mod node;
pub mod pair;
pub mod punch;
pub mod store;
pub mod transfer;

pub use events::{Event, Sink};
pub use node::Node;
pub use store::{Device, Store};

/// 本机主机名，用作配对时默认的设备名。
pub fn host_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "device".to_string())
}

/// 让本进程忽略系统代理设置：打洞用的 UDP 本来就不经过 HTTP 代理，而地址查询请求
/// 走代理时常常失败。设置了环境变量 `GGYC_USE_PROXY` 时什么都不做。
///
/// # Safety
/// 修改环境变量，必须在创建任何其他线程之前调用。
pub unsafe fn ignore_system_proxy() {
    if std::env::var_os("GGYC_USE_PROXY").is_some() {
        return;
    }
    for var in ["http_proxy", "https_proxy", "all_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
        // SAFETY: 由调用方保证此时没有其他线程。
        unsafe { std::env::remove_var(var) };
    }
}

/// 把字节数写成 `1.5 MB` 这样的形式。
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}
