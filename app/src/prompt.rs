//! 需要本机用户当场确认的询问（临时连接请求、回环连接）。
//!
//! 用自己画的弹窗问，和主界面同一个风格，不用系统消息框：
//! - 界面进程里：排进 [`crate::backend::Backend::ask_user`] 的队列，主窗口那边在主窗口所在的屏幕上弹出来。
//! - 系统服务的代理进程里：交给连着的界面去问（界面在跑时），没有界面时起一个只显示这个弹窗的
//!   `ggyc.exe prompt-allow` 进程，见 `agent.rs`。

use tokio::sync::oneshot;

/// 问什么。
#[derive(Debug, Clone)]
pub enum PromptKind {
    #[cfg(target_os = "windows")]
    RestartService,
    /// 还有 `count` 个文件传输任务没传完，就要退出程序（`update` 为真时是为了安装更新）。
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    LeaveTransfers { count: usize, update: bool },
    /// 有人用临时连接码请求控制本机。`timeout_secs` 秒内不选按拒绝处理。
    AllowIncoming { peer: String, timeout_secs: u32, view_only: bool, system_audio: bool },
    /// 本机往外连时发现绕回了本机（本机连本机、A → B → A）。`what` 是要继续的事（“连接”“网络测试”）。
    Loop { found: stream_proto::LoopDetected, what: &'static str },
}

/// 一个排队等着弹出来的询问。用户选了就从 `reply` 发回 true / false；提问的一方不等了（丢掉接收端），
/// 弹窗自己关掉。
pub struct PromptRequest {
    pub kind: PromptKind,
    pub reply: oneshot::Sender<bool>,
}

/// `ggyc.exe prompt-allow` 进程的退出码：允许。其他正常结束（拒绝、超时、关掉）退出码为 [`EXIT_DENY`]。
pub const EXIT_ALLOW: i32 = 10;
pub const EXIT_DENY: i32 = 11;
