//! 控制链与回环检测。
//!
//! A 控制 B，再从 B 的桌面上控制 A（或经过更多设备绕回 A）时，A 的画面里会套着 A 自己的画面，
//! 无限嵌套，键鼠也会互相干扰；本机连本机也是一样。为了在开始串流前发现这种情况，控制端在 `Hello`
//! 里带上“控制链”：正在控制本机的那一串设备（从源头开始），再加上本机自己。主机在链里看到
//! 自己，就是绕回来了：不开始串流，回一条 `LoopDetected`，由控制端问用户要不要继续。
//!
//! 控制链在连接建立那一刻取：一般是一跳接一跳往下连（A 连 B，在 B 上连 C，在 C 上连回 A），
//! 每一跳都能拿到最新的上游。如果先连好了下游、后来才有人连进链的上游，已经建立的连接不会更新，
//! 这种顺序下绕回来的那一跳可能发现不了。

use std::fmt;

use serde::{Deserialize, Serialize};

/// 控制链上的一台设备。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainHop {
    /// 显示用的名字
    pub name: String,
    /// 这台设备的身份（装了系统服务的 Windows 有主控、被控两个身份，都放进来）
    pub ids: Vec<String>,
}

/// 发现回环：`path` 是从本机出发、绕一圈回到本机经过的设备名（首尾都是本机）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopDetected {
    pub path: Vec<String>,
}

impl LoopDetected {
    /// 本机直接连本机（中间没有别的设备）。
    pub fn is_self(&self) -> bool {
        self.path.len() <= 2
    }
}

impl fmt::Display for LoopDetected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_self() {
            write!(f, "这是本机连本机的回环连接")
        } else {
            write!(f, "检测到回环连接：{}", self.path.join(" → "))
        }
    }
}

impl std::error::Error for LoopDetected {}

/// 主机端：在控制端带来的控制链里找自己。找到时返回从自己出发、绕回自己的路径。
pub fn find_loop(chain: &[ChainHop], own_id: &str, own_name: &str) -> Option<LoopDetected> {
    let start = chain.iter().position(|hop| hop.ids.iter().any(|id| id == own_id))?;
    let mut path: Vec<String> = chain[start..].iter().map(|hop| hop.name.clone()).collect();
    path.push(own_name.to_string());
    Some(LoopDetected { path })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hop(name: &str, ids: &[&str]) -> ChainHop {
        ChainHop { name: name.into(), ids: ids.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn detects_self_and_longer_loops() {
        // 本机连本机：链里只有本机（主控身份 a1，被控身份 a2），主机用被控身份 a2 认出自己
        let lp = find_loop(&[hop("A", &["a1", "a2"])], "a2", "A").unwrap();
        assert!(lp.is_self());
        assert_eq!(lp.to_string(), "这是本机连本机的回环连接");

        // A → B → C → A：C 连 A 时带的链是 [A, B, C]
        let chain = [hop("A", &["a1"]), hop("B", &["b1"]), hop("C", &["c1"])];
        let lp = find_loop(&chain, "a1", "A").unwrap();
        assert_eq!(lp.path, ["A", "B", "C", "A"]);
        assert_eq!(lp.to_string(), "检测到回环连接：A → B → C → A");

        // 上游有别的设备时从自己那一跳算起：X → A → B → A
        let chain = [hop("X", &["x1"]), hop("A", &["a1"]), hop("B", &["b1"])];
        assert_eq!(find_loop(&chain, "a1", "A").unwrap().path, ["A", "B", "A"]);

        // 链里没有自己：不是回环
        assert!(find_loop(&chain, "z9", "Z").is_none());
        assert!(find_loop(&[], "a1", "A").is_none());
    }
}
