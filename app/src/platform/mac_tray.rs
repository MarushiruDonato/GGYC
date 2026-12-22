//! macOS 菜单栏。AppKit 的回调只投递事件，交给 GPUI 下一次轮询处理。
use std::{
    cell::RefCell,
    ffi::{CString, c_char, c_int, c_void},
    marker::PhantomData,
    rc::Rc,
    sync::Arc,
};

use crate::backend::{HostStatus, MacInputState};

const LOGO: &[u8] = include_bytes!("../../../assets/logo/logo.png");

unsafe extern "C" {
    fn gg_status_start(png: *const u8, len: usize, callback: extern "C" fn(c_int)) -> c_int;
    fn gg_status_update(
        status: *const c_char,
        input: *const c_char,
        toggle: *const c_char,
        enable: c_int,
        connected: c_int,
        audio: c_int,
    );
    fn gg_status_bind(view: *mut c_void);
    fn gg_status_available() -> c_int;
    fn gg_status_visible() -> c_int;
    fn gg_status_hide() -> c_int;
    fn gg_status_show();
    fn gg_status_stop();
}

pub enum TrayEvent {
    ShowMain,
    ShowHost,
    SetInput(bool),
    SetAudio(bool),
    OpenAccessibility,
    Disconnect,
    QuitApp,
}

type Callback = Arc<dyn Fn(TrayEvent) + Send + Sync>;
thread_local! {
    static ACTION: RefCell<Option<Callback>> = const { RefCell::new(None) };
}

extern "C" fn on_action(tag: c_int) {
    let event = match tag {
        1 => TrayEvent::ShowMain,
        2 => TrayEvent::ShowHost,
        3 => TrayEvent::SetInput(true),
        4 => TrayEvent::OpenAccessibility,
        5 => TrayEvent::Disconnect,
        6 => TrayEvent::QuitApp,
        7 => TrayEvent::SetInput(false),
        8 => TrayEvent::SetAudio(true),
        9 => TrayEvent::SetAudio(false),
        _ => return,
    };
    ACTION.with(|slot| {
        if let Some(callback) = slot.borrow().as_ref() {
            callback(event);
        }
    });
}

#[derive(Debug, PartialEq, Eq)]
struct MenuState {
    status: &'static str,
    input: MacInputState,
    connected: bool,
    audio: bool,
}

impl MenuState {
    fn new(host: &HostStatus, input: MacInputState, audio: bool) -> Self {
        let status = match host {
            HostStatus::Off => "屏幕共享已关闭",
            HostStatus::Starting => "正在启动共享",
            HostStatus::Listening { .. } => "等待连接",
            HostStatus::Controlled { sessions, .. } if sessions.iter().any(|c| c.is_probe) => "正在测速",
            HostStatus::Controlled { .. } => "正在共享屏幕",
            HostStatus::Unavailable(_) | HostStatus::Error(_) => "屏幕共享不可用",
        };
        Self {
            status,
            input,
            audio,
            connected: matches!(host, HostStatus::Controlled { .. }),
        }
    }

    fn toggle(&self) -> &'static str {
        match (self.input, self.connected) {
            (MacInputState::Off, true) => "开启键鼠控制（授权后断开连接）",
            (MacInputState::Off, false) => "开启键鼠控制…",
            (MacInputState::NeedsPermission, _) => "取消开启键鼠控制",
            (MacInputState::Ready, true) => "关闭键鼠控制并断开连接",
            (MacInputState::Ready, false) => "关闭键鼠控制",
        }
    }
}

pub struct TrayHandle {
    // 只能在创建它的 AppKit 主线程更新和移除。
    _main_thread: PhantomData<Rc<()>>,
    state: Option<MenuState>,
    installed: bool,
}

impl TrayHandle {
    pub(crate) fn available(&self) -> bool {
        self.installed && unsafe { gg_status_available() != 0 }
    }

    pub fn start(on_event: Callback) -> Self {
        let installed = unsafe { gg_status_start(LOGO.as_ptr(), LOGO.len(), on_action) != 0 };
        if installed {
            ACTION.with(|slot| slot.replace(Some(on_event)));
        } else {
            diag::warn!("mac: menu bar item unavailable, closing the main window will quit");
        }
        Self {
            _main_thread: PhantomData,
            state: None,
            installed,
        }
    }

    pub(crate) fn update(&mut self, host: &HostStatus, input: MacInputState, audio: bool) {
        let state = MenuState::new(host, input, audio);
        if !self.installed || self.state.as_ref() == Some(&state) {
            return;
        }
        // 菜单只使用固定文案，不显示设备标识、连接码或远端提供的文本。
        let status = CString::new(state.status).unwrap();
        let input = CString::new(input.label()).unwrap();
        let toggle = CString::new(state.toggle()).unwrap();
        let enable = state.input == MacInputState::Off;
        unsafe {
            gg_status_update(
                status.as_ptr(),
                input.as_ptr(),
                toggle.as_ptr(),
                enable.into(),
                state.connected.into(),
                state.audio.into(),
            )
        };
        self.state = Some(state);
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        if self.installed {
            unsafe { gg_status_stop() };
            ACTION.with(|slot| slot.replace(None));
        }
    }
}

pub(super) fn bind(window: &impl raw_window_handle::HasWindowHandle) {
    if let Ok(handle) = window.window_handle()
        && let raw_window_handle::RawWindowHandle::AppKit(h) = handle.as_raw()
    {
        // AppKit 只保存指向所属窗口的弱引用。
        unsafe { gg_status_bind(h.ns_view.as_ptr()) };
    }
}

pub(crate) fn window_visible() -> bool {
    unsafe { gg_status_visible() != 0 }
}

pub(super) fn hide() -> bool {
    unsafe { gg_status_hide() != 0 }
}

pub(super) fn show() {
    unsafe { gg_status_show() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_status_tracks_host_and_permissions_without_showing_peer_details() {
        let host = HostStatus::Controlled {
            sessions: vec![crate::backend::Controller {
                id: 1,
                peer: "private name".into(),
                since_unix: 0,
                is_probe: false,
                chain: vec![],
                peer_id: None,
                peer_platform: None,
            }],
            p2p_online: false,
            lan_addr: "private address".into(),
        };
        let off = MenuState::new(&HostStatus::Off, MacInputState::Off, false);
        assert!(!off.connected);
        let view = MenuState::new(&host, MacInputState::NeedsPermission, false);
        assert!(view.connected);
        assert!(view.input.label().contains("仅观看"));
        assert!(view.toggle().contains("取消"));
        let control = MenuState::new(&host, MacInputState::Ready, true);
        assert_ne!(control, MenuState::new(&host, MacInputState::Ready, false));
        assert!(control.connected);
        assert!(!control.status.contains("private"));
        assert!(control.toggle().contains("断开连接"));
    }
}
