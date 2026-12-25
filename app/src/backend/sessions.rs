//! 主控会话从开始建窗到窗口关闭一直占用目标，重连和重试沿用同一条记录。

use std::{net::SocketAddr, sync::Arc};

use super::ConnectTarget;

#[derive(Debug, Clone, Default)]
pub(crate) struct ActiveSessions(Vec<Arc<ActiveSession>>);

#[derive(Debug)]
pub(crate) struct ActiveSession {
    pub(crate) display_name: String,
    target: Target,
    // 快照不能延长窗口的寿命。窗口里的设置回调也持有 Backend。
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    window: std::sync::OnceLock<std::sync::Weak<super::SessionHandle>>,
}

#[derive(Debug)]
enum Target {
    Device(String),
    Lan(SocketAddr, Option<String>),
    // 历史记录的 "temp" 和窗口标题里的半截码都不能区分不同临时会话。快照只留临时身份。
    Temp(peerlink::EndpointId),
}

impl Target {
    fn device_id(&self) -> Option<&str> {
        match self {
            Self::Device(id) | Self::Lan(_, Some(id)) => Some(id),
            _ => None,
        }
    }

    fn matches(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (self.device_id(), other.device_id()) {
            return a == b;
        }
        match (self, other) {
            (Self::Lan(a, _), Self::Lan(b, _)) => a == b,
            (Self::Temp(a), Self::Temp(b)) => a == b,
            _ => false,
        }
    }
}

impl ActiveSessions {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn for_device(&self, id: &str) -> Option<Arc<ActiveSession>> {
        self.0.iter().find(|s| s.target.device_id() == Some(id)).cloned()
    }

    /// 没有对应设备行的窗口也需要切回入口，例如临时协助、手动输入 IP。
    pub(crate) fn unlisted(&self, devices: &[peerlink::Device]) -> impl Iterator<Item = Arc<ActiveSession>> {
        self.0
            .iter()
            .filter(|s| s.target.device_id().is_none_or(|id| !devices.iter().any(|d| d.id.to_string() == id)))
            .cloned()
    }

    /// 在快照锁内检查并占位，快速连点同一目标时返回原会话。
    pub(super) fn reserve(&mut self, target: &ConnectTarget) -> Result<Arc<ActiveSession>, Arc<ActiveSession>> {
        let key = match target {
            ConnectTarget::Device { id_str, .. } => Target::Device(id_str.clone()),
            ConnectTarget::Lan { addr, device_id, .. } => Target::Lan(*addr, device_id.clone()),
            ConnectTarget::Temp(code) => Target::Temp(code.endpoint_id(peerlink::code::CodeKind::Temp)),
        };
        if let Some(existing) = self.0.iter().find(|s| s.target.matches(&key)) {
            return Err(existing.clone());
        }
        let session = Arc::new(ActiveSession {
            display_name: target.display_name(),
            target: key,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            window: Default::default(),
        });
        self.0.push(session.clone());
        Ok(session)
    }

    pub(super) fn remove(&mut self, session: &Arc<ActiveSession>) {
        self.0.retain(|s| !Arc::ptr_eq(s, session));
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub(crate) fn set_shortcut_prefix(&self, prefix: stream_client::window::ShortcutPrefix) {
        for session in &self.0 {
            if let Some(window) = session.window.get().and_then(std::sync::Weak::upgrade) {
                window.set_shortcut_prefix(prefix);
            }
        }
    }
}

impl ActiveSession {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub(super) fn attach(&self, handle: &Arc<super::SessionHandle>) {
        let _ = self.window.set(Arc::downgrade(handle));
    }

    pub(super) fn device_id(&self) -> Option<peerlink::EndpointId> {
        self.target.device_id()?.parse().ok()
    }

    pub(super) fn activity(&self) -> Option<peerlink::presence::Activity> {
        use peerlink::presence::Activity;
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if let Some(window) = self.window.get() {
            use stream_client::window::SessionStage;
            return match window.upgrade()?.stage() {
                SessionStage::Streaming => Some(Activity::Connected),
                SessionStage::Connecting { .. } => Some(Activity::Connecting),
                SessionStage::Reconnecting { .. } | SessionStage::Recovering { .. } => Some(Activity::Reconnecting),
                SessionStage::Failed { .. } | SessionStage::Ended { .. } => None,
            };
        }
        // Reserved, still opening the window.
        Some(Activity::Connecting)
    }

    pub(crate) fn activate(&self) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if let Some(window) = self.window.get().and_then(std::sync::Weak::upgrade) {
            window.activate();
        }
    }

    pub(crate) fn revoke_clipboard(&self) {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if let Some(window) = self.window.get().and_then(std::sync::Weak::upgrade) {
            window.revoke_clipboard();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DEFAULT_HOST_PORT, parse_target_addr};
    use peerlink::code::ShortCode;

    fn device(id: &str) -> ConnectTarget {
        ConnectTarget::Device { name: "同名电脑".into(), id_str: id.into() }
    }

    fn lan(addr: &str, id: Option<&str>) -> ConnectTarget {
        ConnectTarget::Lan {
            addr: parse_target_addr(addr, DEFAULT_HOST_PORT).unwrap(),
            name: None,
            device_id: id.map(String::from),
        }
    }

    #[test]
    fn independent_windows_survive_duplicates_and_out_of_order_closes() {
        let mut sessions = ActiveSessions::default();
        let a = sessions.reserve(&device("a")).unwrap();
        let b = sessions.reserve(&device("b")).unwrap();
        assert!(Arc::ptr_eq(&sessions.reserve(&device("a")).unwrap_err(), &a));
        assert_eq!(sessions.len(), 2);
        sessions.remove(&a);
        assert!(sessions.for_device("a").is_none());
        assert!(Arc::ptr_eq(&sessions.for_device("b").unwrap(), &b));
        let next = sessions.reserve(&device("a")).unwrap();
        sessions.remove(&a);
        sessions.remove(&b);
        assert!(Arc::ptr_eq(&sessions.for_device("a").unwrap(), &next));
        sessions.remove(&next);
        assert!(sessions.is_empty());
    }

    #[test]
    fn lan_matches_known_id_or_normalized_socket_address() {
        let mut sessions = ActiveSessions::default();
        let found = sessions.reserve(&lan("192.168.1.2", Some("a"))).unwrap();
        for same in [device("a"), lan("192.168.2.2", Some("a")), lan("192.168.1.2:50680", None)] {
            assert!(Arc::ptr_eq(&sessions.reserve(&same).unwrap_err(), &found));
        }
        sessions.reserve(&lan("192.168.1.2:50681", None)).unwrap();
        sessions.reserve(&lan("192.168.1.3", None)).unwrap();
        assert_eq!(sessions.len(), 3);
    }

    #[test]
    fn temporary_windows_use_full_identity_without_exposing_the_code() {
        let mut sessions = ActiveSessions::default();
        let temp = |raw| ConnectTarget::Temp(ShortCode::parse(raw).unwrap());
        let first = sessions.reserve(&temp("K7QM-3XFD")).unwrap();
        sessions.reserve(&temp("K7QM-3XFA")).unwrap();
        let duplicate = sessions.reserve(&temp("k7qm3xfd")).unwrap_err();
        assert!(Arc::ptr_eq(&first, &duplicate));
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions.unlisted(&[]).count(), 2);
        assert_eq!(first.display_name, "临时连接 K7QM-****");
        assert!(!format!("{sessions:?}").contains("3XFD"));
    }
}
