//! GPUI 桌面主窗口入口、柔光浅色平面 + 透明磨玻璃主题、状态管理与极简双栏布局。

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod files;
mod link_test;
mod prompt;
pub use prompt::run_prompt_allow;
mod pages;
pub(crate) mod pixel;
mod preset;

use std::{
    borrow::Cow,
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use gpui_kit::{
    assets::{AllAssets, IconName},
    component::{Icon, IconName as ComponentIconName, input::InputState, switch::Switch},
    prelude::FluentBuilder as _,
    *,
};

const LOGO_SQUARE_PNG: &[u8] = include_bytes!("../../../assets/logo/logo-square.png");

#[cfg(target_os = "windows")]
pub(crate) const UI_FONT_FAMILY: &str = "GGYC Sans SC";
#[cfg(target_os = "macos")]
pub(crate) const UI_FONT_FAMILY: &str = "PingFang SC";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub(crate) const UI_FONT_FAMILY: &str = "Microsoft YaHei UI";

#[cfg(target_os = "windows")]
const FONT_SC_REGULAR: &[u8] = include_bytes!("../../../assets/fonts/GGYCSansSC-Regular.otf");
#[cfg(target_os = "windows")]
const FONT_SC_MEDIUM: &[u8] = include_bytes!("../../../assets/fonts/GGYCSansSC-Medium.otf");
#[cfg(target_os = "windows")]
const FONT_SC_BOLD: &[u8] = include_bytes!("../../../assets/fonts/GGYCSansSC-Bold.otf");

/// 初始化组件库主题与界面字体（Windows 仅注册静态嵌入的 GGYC Sans SC 子集字体）。
pub(crate) fn init_ui_theme_and_fonts(cx: &mut App) {
    gpui_kit::init(cx);
    #[cfg(target_os = "windows")]
    if let Err(err) = cx.text_system().add_fonts(vec![
        Cow::Borrowed(FONT_SC_REGULAR),
        Cow::Borrowed(FONT_SC_MEDIUM),
        Cow::Borrowed(FONT_SC_BOLD),
    ]) {
        diag::warn!("gui: failed to load embedded UI fonts: {err:#}");
    }
    // 组件库默认给整个窗口铺一层主题底色（白色），会把系统的磨玻璃完全盖住。
    // 改成透明，各区域的底色由界面自己画：左栏半透明露出磨玻璃，右侧画布不透明。
    gpui_kit::component::Theme::update(cx, |theme| {
        theme.colors.background = gpui_kit::transparent_black();
        theme.font_family = UI_FONT_FAMILY.into();
    });
}

/// 为窗口根元素设置界面字体（Windows 显式回退到 Microsoft YaHei UI，避免子集外生僻字落到宋体）。
pub(crate) fn apply_ui_font<E: Styled>(mut el: E) -> E {
    el = el.font_family(UI_FONT_FAMILY);
    #[cfg(target_os = "windows")]
    {
        el.text_style().font_fallbacks = Some(FontFallbacks::from_fonts(vec![
            "Microsoft YaHei UI".to_string(),
        ]));
    }
    el
}

/// 组合应用内置 Logo 资源与 `gpui_kit::assets::AllAssets`。
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<Cow<'static, [u8]>>> {
        match path {
            "logo/logo-square.png" => Ok(Some(Cow::Borrowed(LOGO_SQUARE_PNG))),
            _ => AllAssets.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut items = AllAssets.list(path)?;
        let logo = "logo/logo-square.png";
        if logo.starts_with(path) {
            items.push(logo.into());
        }
        Ok(items)
    }
}
use crate::{
    backend::{Backend, BackendSnapshot, DeviceOnline, HostStatus, StatusGroup, StatusTone},
    gui::pixel::{pixel_accent_bar, pixel_dot, pixel_gg_watermark, pixel_nav_indicator},
    platform::{TrayEvent, TrayHandle},
};

/// 窗口宽到这么多像素就用宽屏布局：左栏放宽，右侧铺满并分两列
const WIDE_FROM: f32 = 1180.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavPage {
    LocalHost,
    Device(String),
    TempConnect,
    LanDirect,
    Diagnostics,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Media,
    Keyboard,
    Security,
    About,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairTab {
    ShowCode,
    EnterCode,
}

// ─── 柔光浅色平面 + 透明磨玻璃色板 ───────────────────────────────────────────

/// 右侧纯净平面主画布
pub(crate) fn c_canvas() -> Hsla {
    rgba(0xfffffffa).into()
}
/// 左侧透明磨玻璃导航栏（搭配 WindowBackgroundAppearance::Blurred）
pub(crate) fn c_glass_rail() -> Hsla {
    rgba(0xf4f7fcc8).into()
}
/// 磨玻璃栏内选中胶囊
pub(crate) fn c_glass_active() -> Hsla {
    rgba(0xfffffff4).into()
}
/// 磨玻璃栏内悬停浅底
pub(crate) fn c_glass_hover() -> Hsla {
    rgba(0xffffff80).into()
}
/// 柔和无框平面色块
pub(crate) fn c_block() -> Hsla {
    rgb(0xf4f6f9).into()
}
pub(crate) fn c_block_hover() -> Hsla {
    rgb(0xebf0f6).into()
}
/// 分段控件浅底槽
pub(crate) fn c_seg_track() -> Hsla {
    rgb(0xeceff4).into()
}
/// 极细结构分割线
pub(crate) fn c_hairline() -> Hsla {
    rgba(0x0f172a12).into()
}
pub(crate) fn c_card() -> Hsla {
    rgb(0xffffff).into()
}
pub(crate) fn c_ink() -> Hsla {
    rgb(0x18181b).into()
}
pub(crate) fn c_ink_sub() -> Hsla {
    rgb(0x52525b).into()
}
pub(crate) fn c_ink_muted() -> Hsla {
    rgb(0x71717a).into()
}
pub(crate) fn c_blue() -> Hsla {
    rgb(0x2563eb).into()
}
pub(crate) fn c_blue_hover() -> Hsla {
    rgb(0x1d4ed8).into()
}
pub(crate) fn c_blue_soft() -> Hsla {
    rgb(0xeff6ff).into()
}
pub(crate) fn c_blue_border() -> Hsla {
    rgb(0x3b82f6).into()
}
pub(crate) fn c_ice_block() -> Hsla {
    rgb(0xf1f5fb).into()
}
pub(crate) fn c_green() -> Hsla {
    rgb(0x10b981).into()
}
pub(crate) fn c_green_soft() -> Hsla {
    rgb(0xecfdf5).into()
}
pub(crate) fn c_green_text() -> Hsla {
    rgb(0x059669).into()
}
pub(crate) fn c_amber() -> Hsla {
    rgb(0xf59e0b).into()
}
pub(crate) fn c_amber_soft() -> Hsla {
    rgb(0xfffbeb).into()
}
pub(crate) fn c_amber_text() -> Hsla {
    rgb(0xb45309).into()
}
/// 设备状态的颜色：（底色, 文字, 圆点）。
pub(crate) fn status_colors(status: DeviceOnline) -> (Hsla, Hsla, Hsla) {
    match status.group().tone() {
        StatusTone::Good => (c_green_soft(), c_green_text(), c_green()),
        StatusTone::Attention => (c_amber_soft(), c_amber_text(), c_amber()),
        StatusTone::Muted => (c_block(), c_ink_muted(), rgb(0xcbd5e1).into()),
    }
}
pub(crate) fn c_rose() -> Hsla {
    rgb(0xe11d48).into()
}
pub(crate) fn c_rose_hover() -> Hsla {
    rgb(0xbe123c).into()
}
pub(crate) fn c_rose_soft() -> Hsla {
    rgb(0xfff1f2).into()
}
pub(crate) fn c_violet() -> Hsla {
    rgb(0x7c3aed).into()
}

pub(crate) fn icon_el(name: IconName, sz: f32, color: Hsla) -> impl IntoElement {
    Icon::new(name).size(px(sz)).text_color(color)
}

/// 设备列表里按系统区分手机和电脑，还不知道系统时按电脑显示。
pub(crate) fn platform_icon(platform: Option<peerlink::Platform>) -> IconName {
    if platform.is_some_and(peerlink::Platform::controller_only) { IconName::Smartphone } else { IconName::Monitor }
}

fn platform_text(platform: peerlink::Platform) -> String {
    let only = if platform.controller_only() { " · 仅主控" } else { "" };
    format!("{}{only}", platform.label())
}

pub(crate) fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let n = bytes as f64;
    if n < KB {
        format!("{bytes} B")
    } else if n < KB * KB {
        format!("{:.1} KB", n / KB)
    } else if n < KB * KB * KB {
        let mb = n / KB / KB;
        if mb < 100.0 { format!("{mb:.2} MB") } else { format!("{mb:.1} MB") }
    } else {
        format!("{:.2} GB", n / KB / KB / KB)
    }
}

/// 一处诊断日志目录。
#[derive(Clone, PartialEq)]
pub(crate) struct LogDir {
    pub label: &'static str,
    pub dir: std::path::PathBuf,
    /// 占用的字节数，没有权限读取时为空
    pub size: Option<u64>,
}

/// 界面和命令行写在用户自己的数据目录；装了系统服务时，服务写在公用数据目录，只有管理员能读。
fn log_dirs(logs_dir: std::path::PathBuf, _service_mode: bool) -> Vec<LogDir> {
    let at = |label, dir: std::path::PathBuf| {
        let size = match diag::dir_size(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(0),
            size => size.ok(),
        };
        LogDir { label, dir, size }
    };
    #[allow(unused_mut)]
    let mut dirs = vec![at("界面日志", logs_dir)];
    #[cfg(target_os = "windows")]
    if _service_mode {
        dirs.push(at("系统服务日志", crate::service::machine_dir().join("logs")));
    }
    dirs
}

pub struct GgycApp {
    pub(crate) backend: Arc<Backend>,
    pub(crate) snap: BackendSnapshot,
    pub(crate) last_version: u64,
    pub(crate) nav: NavPage,
    pub(crate) settings_tab: SettingsTab,

    // 添加设备磨玻璃模态框
    pub(crate) show_pair_modal: bool,
    pub(crate) pair_tab: PairTab,
    pub(crate) pair_code_input: Entity<InputState>,

    // 局域网直连输入框
    pub(crate) lan_input: Entity<InputState>,

    // 设备改名内联编辑
    pub(crate) renaming_device: Option<String>,
    pub(crate) rename_input: Entity<InputState>,

    // 设备页“···”更多操作菜单与取消配对确认
    pub(crate) device_more_open: bool,
    pub(crate) confirm_unpair: Option<String>,
    // 安全页点了“移除”、等确认的设备
    pub(crate) confirm_remove: Option<String>,

    // 本机页上的临时连接码是否明文显示
    pub(crate) show_temp_code: bool,
    // 临时连接页的输入框
    pub(crate) temp_input: Entity<InputState>,
    // 配对码倒计时：上次按秒刷新的时刻
    last_tick_sec: u64,
    // 局域网页：是否展开手动输入地址；上次自动查找的时刻
    pub(crate) lan_manual_open: bool,
    last_lan_scan: Option<Instant>,
    // 设置页里显示的日志目录和大小，页面开着时每 5 秒更新
    pub(crate) logs: Vec<LogDir>,
    last_log_scan: Option<Instant>,
    // 主窗口藏在托盘里（或最小化）：这期间不发局域网发现广播、不刷新界面
    hidden: bool,
    // 显示着配对码时主窗口从什么时候起看不见；配对码因此作废后，等窗口再显示时提示一声
    pair_hidden_since: Option<Instant>,
    pair_withdrawn: bool,

    // 临时轻提示（如“已复制”）
    pub(crate) local_toast: Option<(String, Instant)>,

    // 新版本检查：后台线程和界面上显示的那份状态
    pub(crate) update: crate::update::UpdateChecker,
    pub(crate) update_status: crate::update::UpdateStatus,
    // 自动更新确认框
    pub(crate) confirm_update: bool,

    // 正按着设备列表：松手前保持按下时的先后
    held_order: Option<HashSet<peerlink::EndpointId>>,

    // 窗口够宽，用宽屏布局（每次画界面时按窗口宽度定）
    pub(crate) wide: bool,
    // 刚点过的声音偏移滑块，用来播回弹动画
    offset_nudge: Option<preset::Nudge>,

    // 系统托盘句柄（随主视图生命周期存活）
    _tray: TrayHandle,
}

impl GgycApp {
    fn new(backend: Arc<Backend>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let last_version = backend.version();
        let snap = backend.snapshot();
        let initial_nav = snap
            .devices
            .first()
            .map(|d| NavPage::Device(d.id.to_string()))
            .unwrap_or(NavPage::LocalHost);

        let pair_code_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("输入对方显示的 8 位配对码，如 K7QM-3XFD"));
        let temp_input = cx
            .new(|cx| InputState::new(window, cx).placeholder("输入对方给的 8 位临时连接码，如 R4TN-8WKC"));
        let lan_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("输入局域网 IP，如 192.168.1.10（端口可省）")
        });
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("输入新设备名"));

        let tray_action = Arc::new(std::sync::Mutex::new(Vec::<TrayEvent>::new()));
        let tray_cb_slot = tray_action.clone();
        let tray_wake = backend.changed.clone();
        let tray = TrayHandle::start(Arc::new(move |ev| {
            tray_cb_slot.lock().unwrap_or_else(|e| e.into_inner()).push(ev);
            tray_wake.notify_one();
        }));
        #[cfg(target_os = "macos")]
        let mut tray = tray;
        #[cfg(target_os = "macos")]
        tray.update(&snap.host_status, snap.mac_input(), snap.ui_state.settings.mac_share_audio);

        crate::platform::remember_main_window(&*window);
        #[cfg(target_os = "macos")]
        if !tray.available() {
            // 即使 --tray 启动时菜单栏不可用，也给用户留下能操作的窗口。
            window.activate_window();
        }
        let update = crate::update::UpdateChecker::start(backend.changed.clone());
        let backend_poll = backend.clone();
        let tray_poll = tray_action.clone();
        let win_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let mut last_probe_tick: Option<Instant> = None;
            #[cfg(target_os = "macos")]
            let (mut last_access_check, mut tray_version) = (Instant::now(), last_version);
            loop {
                tokio::select! {
                    _ = backend_poll.changed.notified() => {}
                    _ = cx.background_executor().timer(Duration::from_secs(1)) => {}
                }
                let pending_tray = std::mem::take(&mut *tray_poll.lock().unwrap_or_else(|e| e.into_inner()));
                #[cfg(target_os = "macos")]
                if last_access_check.elapsed() >= Duration::from_secs(1) {
                    last_access_check = Instant::now();
                    backend_poll.refresh_mac_input();
                }
                // 要问用户的事：弹在主窗口所在的屏幕上（主窗口藏在托盘里时也是它所在的那块屏幕）
                let prompts = backend_poll.take_prompts();
                if !prompts.is_empty() {
                    let display = win_handle.update(cx, |_, window, cx| window.display(cx).map(|d| d.id())).ok().flatten();
                    cx.update(|cx| {
                        for req in prompts {
                            if req.reply.is_closed() { continue; }
                            prompt::open_prompt_window(req, display, cx);
                        }
                    });
                }
                // 会话工具条上点了“文件传输”：主窗口藏在托盘里时也开窗，不把主窗口叫出来
                #[cfg(any(target_os = "windows", target_os = "macos"))]
                {
                    if files::quitting() {
                        break;
                    }
                    for id in backend_poll.take_files_requests() {
                        let display = win_handle.update(cx, |_, window, cx| window.display(cx).map(|d| d.id())).ok().flatten();
                        cx.update(|cx| {
                            if let Err(err) = files::open(backend_poll.clone(), &id, display, cx) {
                                diag::warn!("gui: cannot open file transfer window: {err:#}");
                                backend_poll.flash_banner(format!("打不开文件传输：{err:#}"));
                            }
                        });
                    }
                }
                let ver = backend_poll.version();
                let mut visible = win_handle.update(cx, |_, window, _| window_on_screen(window)).unwrap_or(true);
                let mut bring_to_front = false;
                let mut quitting = false;
                let stop = this
                    .update(cx, |view, cx| {
                        let mut changed = false;
                        for ev in pending_tray {
                            match ev {
                                TrayEvent::ShowMain => {
                                    crate::platform::show_from_tray();
                                    cx.activate(true);
                                    bring_to_front = true;
                                    changed = true;
                                    visible = true;
                                }
                                #[cfg(target_os = "macos")]
                                TrayEvent::ShowHost => {
                                    view.nav = NavPage::LocalHost;
                                    view.device_more_open = false;
                                    view.backend.refresh_monitors();
                                    crate::platform::show_from_tray();
                                    cx.activate(true);
                                    bring_to_front = true;
                                    changed = true;
                                    visible = true;
                                }
                                #[cfg(target_os = "macos")]
                                TrayEvent::SetInput(enabled) => view.backend.set_mac_input(enabled),
                                #[cfg(target_os = "macos")]
                                TrayEvent::SetAudio(enabled) => view.backend.update_settings(|s| s.mac_share_audio = enabled),
                                #[cfg(target_os = "macos")]
                                TrayEvent::OpenAccessibility => crate::platform::open_accessibility_settings(),
                                #[cfg(target_os = "macos")]
                                TrayEvent::Disconnect => view.backend.disconnect_incoming_peer(None),
                                #[cfg(target_os = "windows")]
                                TrayEvent::RestartService => {
                                    crate::platform::show_from_tray();
                                    cx.activate(true);
                                    bring_to_front = true;
                                    changed = true;
                                    visible = true;
                                    view.backend.request_service_restart();
                                }
                                #[cfg(any(target_os = "windows", target_os = "macos"))]
                                TrayEvent::QuitApp => {
                                    let backend = view.backend.clone();
                                    files::confirm_leave(&view.backend, false, cx, move |cx| files::quit(&backend, cx));
                                }
                                #[cfg(not(any(target_os = "windows", target_os = "macos")))]
                                TrayEvent::QuitApp => {
                                    quitting = true;
                                    view.backend.stop_host();
                                    cx.quit();
                                    return;
                                }
                            }
                        }
                        // 安装包已经启动：退出，好让它覆盖文件（装完它会重新打开程序）。藏在托盘里时也要退
                        if matches!(view.update.status(), crate::update::UpdateStatus::Launched(_)) {
                            diag::log!("gui: installer launched, quitting for update");
                            // 要不要装在确认框那里问过了，这里只管存好进度
                            #[cfg(any(target_os = "windows", target_os = "macos"))]
                            files::shutdown(&view.backend, cx);
                            view.backend.stop_host();
                            cx.quit();
                            // 只退一次：stop_host 会唤醒本循环，不结束循环会一直空转
                            quitting = true;
                            return;
                        }
                        // 主窗口隐藏后仍反映新连接、断开和权限变动，不依赖主窗口重绘。
                        #[cfg(target_os = "macos")]
                        if ver != tray_version {
                            tray_version = ver;
                            let (host, input, audio) = view.backend.mac_tray_state();
                            view._tray.update(&host, input, audio);
                        }
                        if !visible {
                            view.hidden = true;
                            view.withdraw_hidden_pair_code();
                            // 看不见时不查局域网、不重绘（界面状态等再显示时一次刷新）。只有会话窗口里
                            // 点了“打开诊断”要把主窗口叫出来
                            if ver != view.last_version && view.backend.take_open_diagnostics_flag() {
                                crate::platform::show_from_tray();
                                view.last_version = ver;
                                view.snap = view.backend.snapshot();
                                view.nav = NavPage::Diagnostics;
                                view.hidden = false;
                                cx.activate(true);
                                bring_to_front = true;
                                cx.notify();
                            }
                            return;
                        }
                        // 只看窗口现在是否可见，不看 hidden：关窗后马上重开、点“打开诊断”叫出窗口时，
                        // 不一定经过下面的恢复分支
                        view.pair_hidden_since = None;
                        if std::mem::take(&mut view.pair_withdrawn) {
                            view.show_toast("配对界面已关闭，之前的配对码已失效");
                            changed = true;
                        }
                        let resumed = std::mem::take(&mut view.hidden);
                        if resumed {
                            // 刚从托盘或最小化恢复：马上查一次局域网（局域网页开着时），界面状态下面一并刷新
                            view.last_lan_scan = None;
                            changed = true;
                        }
                        let first_probe = last_probe_tick.is_none();
                        if resumed || last_probe_tick.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                            last_probe_tick = Some(Instant::now());
                            let selected = match &view.nav {
                                NavPage::Device(id) => Some(id.as_str()),
                                _ => None,
                            };
                            // 刚启动和刚恢复都算打开设备页：全部重查一遍，查完给列表排一次序
                            view.backend.probe_due(selected, resumed || first_probe);
                        }
                        let ver = view.backend.version();
                        let update_status = view.update.status();
                        if update_status != view.update_status {
                            view.update_status = update_status;
                            changed = true;
                        }
                        if view
                            .local_toast
                            .as_ref()
                            .is_some_and(|(_, t)| Instant::now() >= *t)
                        {
                            view.local_toast = None;
                            changed = true;
                        }
                        // 局域网页开着时每 5 秒自动重新查找一次，新开机的电脑会自己出现
                        if view.nav == NavPage::LanDirect
                            && view.last_lan_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
                        {
                            view.last_lan_scan = Some(Instant::now());
                            view.backend.scan_lan();
                        }
                        if view.nav == NavPage::Settings
                            && view.settings_tab == SettingsTab::General
                            && view.last_log_scan.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
                        {
                            view.scan_logs(cx);
                        }
                        // 配对码显示中：每秒刷新一次倒计时
                        if matches!(view.snap.host_status, HostStatus::Controlled { .. })
                            || (view.show_pair_modal && matches!(view.snap.pair_listen, crate::backend::PairListenStatus::Waiting { .. }))
                        {
                            let sec = crate::state::now_unix_secs();
                            if sec != view.last_tick_sec {
                                view.last_tick_sec = sec;
                                changed = true;
                            }
                        }
                        if ver != view.last_version {
                            view.last_version = ver;
                            view.snap = view.backend.snapshot();
                            if view.backend.take_open_diagnostics_flag() {
                                view.nav = NavPage::Diagnostics;
                                cx.activate(true);
                                bring_to_front = true;
                            }
                            if let Some(saved_name) = view.backend.take_newly_paired_device() {
                                if let Some(dev) =
                                    view.snap.devices.iter().find(|d| d.name == saved_name)
                                {
                                    view.nav = NavPage::Device(dev.id.to_string());
                                }
                                view.show_pair_modal = false;
                                view.show_toast(format!("已添加设备：{saved_name}"));
                            }
                            changed = true;
                        }
                        if changed {
                            cx.notify();
                        }
                    })
                    .is_err();
                if bring_to_front {
                    let _ = win_handle.update(cx, |_, window, _| {
                        window.activate_window();
                    });
                }
                if stop || quitting {
                    break;
                }
            }
        })
        .detach();

        let mut view = Self {
            backend,
            snap,
            last_version,
            nav: initial_nav,
            settings_tab: SettingsTab::General,
            show_pair_modal: false,
            pair_tab: PairTab::ShowCode,
            pair_code_input,
            lan_input,
            renaming_device: None,
            rename_input,
            device_more_open: false,
            confirm_unpair: None,
            confirm_remove: None,
            show_temp_code: false,
            temp_input,
            last_tick_sec: 0,
            lan_manual_open: false,
            last_lan_scan: None,
            logs: Vec::new(),
            last_log_scan: None,
            hidden: false,
            pair_hidden_since: None,
            pair_withdrawn: false,
            local_toast: None,
            update,
            update_status: crate::update::UpdateStatus::NotChecked,
            confirm_update: false,
            held_order: None,
            wide: false,
            offset_nudge: None,
            _tray: tray,
        };
        view.scan_logs(cx);
        view
    }

    /// 读日志目录大小。在后台线程读，磁盘慢时界面不卡。
    fn scan_logs(&mut self, cx: &mut Context<Self>) {
        self.last_log_scan = Some(Instant::now());
        let (dir, service) = (self.snap.logs_dir.clone(), self.snap.service_mode);
        cx.spawn(async move |this, cx| {
            let logs = cx.background_executor().spawn(async move { log_dirs(dir, service) }).await;
            let _ = this.update(cx, |view, cx| {
                if logs != view.logs {
                    view.logs = logs;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn show_toast(&mut self, msg: impl Into<String>) {
        self.local_toast = Some((msg.into(), Instant::now() + Duration::from_secs(3)));
    }

    pub(crate) fn copy_text(&mut self, text: &str, label: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
        self.show_toast(format!("已复制{label}"));
        cx.notify();
    }

    pub(crate) fn open_pair_modal(&mut self, tab: PairTab, cx: &mut Context<Self>) {
        self.show_pair_modal = true;
        self.pair_tab = tab;
        self.backend.reset_pair_join();
        if tab == PairTab::ShowCode {
            self.backend.start_pair_listen();
        }
        cx.notify();
    }

    pub(crate) fn close_pair_modal(&mut self, cx: &mut Context<Self>) {
        self.show_pair_modal = false;
        self.backend.cancel_pair_listen();
        self.backend.reset_pair_join();
        cx.notify();
    }

    /// 主窗口看不见时每秒调用：配对码只在配对界面开着时有效，看不见太久就作废。
    fn withdraw_hidden_pair_code(&mut self) {
        if !self.show_pair_modal {
            return;
        }
        if self.pair_hidden_since.get_or_insert_with(Instant::now).elapsed() >= PAIR_HIDDEN_GRACE {
            self.withdraw_pair_code();
        }
    }

    /// 有配对码在等时作废它并关掉配对界面，等窗口再显示时提示一声。
    fn withdraw_pair_code(&mut self) {
        if !self.show_pair_modal
            || self.pair_tab != PairTab::ShowCode
            || !pair_code_live(&self.backend.snapshot().pair_listen)
        {
            return;
        }
        diag::log!("gui: pairing page hidden, pairing code withdrawn");
        self.backend.cancel_pair_listen();
        self.show_pair_modal = false;
        self.pair_withdrawn = true;
    }

    /// 这台控制端正在本机上做什么。
    pub(crate) fn controller_verb(&self, controller: &crate::backend::Controller) -> &'static str {
        if controller.is_probe {
            "正在测速"
        } else if self.host_view_only() {
            "正在观看"
        } else {
            "正在控制"
        }
    }

    /// Mac 没有授权远程键鼠时，对方只能看。
    pub(crate) fn host_view_only(&self) -> bool {
        #[cfg(target_os = "macos")]
        return self.snap.mac_input() != crate::backend::MacInputState::Ready;
        #[cfg(not(target_os = "macos"))]
        false
    }

    /// 在线的在前，两批各按添加顺序（设备记录就是按添加顺序存的）。
    fn sorted_devices(&self) -> Vec<(peerlink::Device, DeviceOnline)> {
        let first = self.held_order.as_ref().unwrap_or(&self.snap.online_first);
        let mut items: Vec<_> = self
            .snap
            .devices
            .iter()
            .cloned()
            .map(|d| {
                let st = self
                    .snap
                    .online_map
                    .get(&d.id.to_string())
                    .copied()
                    .unwrap_or(DeviceOnline::Unknown);
                (d, st)
            })
            .collect();
        items.sort_by_key(|(d, _)| !first.contains(&d.id));
        items
    }

    fn release_device_list(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.held_order.take().is_some_and(|held| held != self.snap.online_first) {
            cx.notify();
        }
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_local_selected = self.nav == NavPage::LocalHost;
        let allow_host = self.snap.ui_state.settings.allow_host;

        let host_dot_col = match &self.snap.host_status {
            HostStatus::Listening { .. } => c_green(),
            HostStatus::Controlled { .. } => c_rose(),
            HostStatus::Starting => c_amber(),
            HostStatus::Off | HostStatus::Unavailable(_) => rgb(0xcbd5e1).into(),
            HostStatus::Error(_) => c_rose(),
        };
        // 当前控制方：一台时写名字，多台时写台数
        let controlling = match self.snap.host_status.sessions() {
            [] => None,
            [one] => Some((one.peer.clone(), self.controller_verb(one))),
            [first, rest @ ..] => Some((format!("{} 台设备", rest.len() + 1), self.controller_verb(first))),
        };

        let devices = self.sorted_devices();
        let sessions = &self.snap.active_sessions;

        div()
            .w(px(if self.wide { 268.0 } else { 228.0 }))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(c_glass_rail())
            .border_r_1()
            .border_color(c_hairline())
            .px(px(12.0))
            .py(px(14.0))
            // 顶部品牌（可拖拽窗口）+ 添加设备 "+" 圆钮
            .child(
                div()
                    .px(px(4.0))
                    .pb(px(14.0))
                    .when(cfg!(target_os = "macos"), |el| el.pt(px(22.0)))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex_1()
                            .h(px(30.0))
                            .pl(px(2.0))
                            .window_control_area(WindowControlArea::Drag)
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                img("logo/logo-square.png")
                                    .size(px(22.0))
                                    .object_fit(ObjectFit::Contain),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_base()
                                            .line_height(px(18.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(c_ink())
                                            .child("GG远程"),
                                    )
                                    .child(pixel_accent_bar()),
                            ),
                    )
                    .child(
                        div()
                            .id("sidebar-add-device")
                            .size(px(28.0))
                            .rounded_full()
                            .bg(rgba(0xffffffb8))
                            .hover(|s| s.bg(c_glass_active()))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon_el(IconName::Plus, 15.0, c_ink_sub()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_pair_modal(PairTab::ShowCode, cx);
                            })),
                    ),
            )
            // 1. 紧凑本机行（单击进本机页，右侧直控开关）
            .child(
                div()
                    .id("local-host-row")
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(10.0))
                    .bg(if is_local_selected {
                        c_glass_active()
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .hover(|s| {
                        if is_local_selected {
                            s
                        } else {
                            s.bg(c_glass_hover())
                        }
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.nav = NavPage::LocalHost;
                        this.device_more_open = false;
                        this.backend.refresh_monitors();
                        cx.notify();
                    }))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().flex().items_center().justify_between().gap(px(8.0)).child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .when(is_local_selected, |el| el.child(pixel_nav_indicator()))
                            .child(icon_el(
                                IconName::Monitor,
                                15.0,
                                if is_local_selected { c_ink() } else { c_ink_sub() },
                            ))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(if is_local_selected {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(c_ink())
                                    .child("本机"),
                            )
                            .child(pixel_dot(6.0, host_dot_col)),
                    )
                    .when(cfg!(any(target_os = "windows", target_os = "macos")), |el| {
                        let backend = self.backend.clone();
                        el.child(
                            div().on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                Switch::new("sidebar-host-switch")
                                    .checked(allow_host)
                                    .color(c_blue())
                                    .on_click(move |checked, _, _| {
                                        let v = *checked;
                                        backend.set_host_enabled(v);
                                    }),
                            ),
                        )
                    }))
                    .when_some(controlling, |el, (who, verb)| {
                        el.child(
                            div()
                                .flex()
                                .gap(px(4.0))
                                .text_xs()
                                .text_color(c_rose())
                                .child(div().min_w_0().truncate().child(who))
                                .child(div().flex_shrink_0().child(verb)),
                        )
                    }),
            )
            // 2. 已配对设备列表（极简留白）
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .mt(px(14.0))
                    .child(
                        div()
                            .px(px(10.0))
                            .pb(px(6.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c_ink_muted())
                                    .child(if sessions.is_empty() {
                                        "设备".to_string()
                                    } else {
                                        format!("设备 · {} 个会话", sessions.len())
                                    }),
                            )
                            .child(
                                icon_box("refresh-online-btn", 22.0, 6.0)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c_glass_hover()))
                                    .child(icon_el(IconName::RefreshCw, 12.0, c_ink_muted()))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.backend.refresh_devices();
                                        this.backend.probe_online_all();
                                        this.show_toast("正在刷新在线状态");
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex_1()
                            .id("device-scroll-list")
                            .overflow_y_scroll()
                            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, _| {
                                this.held_order = Some(this.snap.online_first.clone());
                            }))
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::release_device_list))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::release_device_list))
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .children(sessions.unlisted(&self.snap.devices).enumerate().map(|(i, session)| {
                                div()
                                    .id(("direct-session", i))
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(px(10.0))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c_glass_hover()))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(icon_el(IconName::Monitor, 14.0, c_blue()))
                                    .child(div().flex_1().text_sm().text_color(c_ink()).truncate()
                                        .child(session.display_name.clone()))
                                    .child(icon_el(IconName::WindowRestore, 14.0, c_blue()))
                                    .on_click(move |_, _, _| session.activate())
                            }))
                            .when(devices.is_empty() && sessions.is_empty(), |el| {
                                el.child(
                                    div()
                                        .px(px(10.0))
                                        .py(px(10.0))
                                        .text_xs()
                                        .text_color(c_ink_muted())
                                        .child("点击右上角 + 配对设备"),
                                )
                            })
                            .children(devices.into_iter().map(|(dev, online)| {
                                let id_str = dev.id.to_string();
                                let selected = self.nav == NavPage::Device(id_str.clone());
                                let session = sessions.for_device(&id_str);
                                let rtt_label = self
                                    .snap
                                    .ui_state
                                    .device_meta
                                    .get(&id_str)
                                    .and_then(|m| m.last_rtt_ms)
                                    .filter(|_| session.is_none() && online == DeviceOnline::Available)
                                    .map(|ms| format!("上次 {ms:.0} ms"));
                                let (_, _, dot) = status_colors(online);
                                let name_col = match online.group().tone() {
                                    StatusTone::Good => c_ink(),
                                    StatusTone::Attention => c_ink_sub(),
                                    StatusTone::Muted => c_ink_muted(),
                                };
                                let id_for_click = id_str.clone();
                                div()
                                    .id(SharedString::from(format!("dev-row-{id_str}")))
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(px(10.0))
                                    .cursor_pointer()
                                    .bg(if selected {
                                        c_glass_active()
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .hover(|s| {
                                        if selected {
                                            s
                                        } else {
                                            s.bg(c_glass_hover())
                                        }
                                    })
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.nav = NavPage::Device(id_for_click.clone());
                                        this.renaming_device = None;
                                        this.device_more_open = false;
                                        this.confirm_unpair = None;
                                        cx.notify();
                                    }))
                                    .when(selected, |el| el.child(pixel_nav_indicator()))
                                    .child(icon_el(
                                        platform_icon(dev.platform),
                                        14.0,
                                        if selected { c_ink() } else { c_ink_muted() },
                                    ))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(if selected {
                                                        FontWeight::SEMIBOLD
                                                    } else {
                                                        FontWeight::NORMAL
                                                    })
                                                    .text_color(name_col)
                                                    .truncate()
                                                    .child(dev.name.clone()),
                                            )
                                            .when_some(dev.platform, |el, platform| {
                                                el.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(c_ink_muted())
                                                        .truncate()
                                                        .child(platform_text(platform)),
                                                )
                                            }),
                                    )
                                    .child(pixel_dot(6.0, dot))
                                    .when_some(session.clone(), |el, session| {
                                        el.child(
                                            div()
                                                .id(SharedString::from(format!("show-session-{id_str}")))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .px(px(7.0))
                                                .py(px(2.0))
                                                .bg(c_blue_soft())
                                                .hover(|s| s.bg(rgb(0xdbeafe)))
                                                .text_xs()
                                                .text_color(c_blue())
                                                .child("返回会话")
                                                .on_click(move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    session.activate();
                                                }),
                                        )
                                    })
                                    .when_some(if session.is_none() {
                                        // 其余的看圆点颜色就够了，这两种要用户知道现在连不上
                                        matches!(online.group(), StatusGroup::Busy | StatusGroup::NeedsPairing)
                                            .then(|| online.group().label())
                                    } else { None }, |el, label| {
                                        el.child(div().text_xs().text_color(c_amber_text()).flex_shrink_0().child(label))
                                    })
                                    .when_some(rtt_label, |el, rtt| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(c_ink_muted())
                                                .flex_shrink_0()
                                                .child(rtt),
                                        )
                                    })
                            })),
                    ),
            )
            // 3. 底部工具入口：（有新版本时的提示）/ 临时连接 / 局域网 / 诊断 / 设置
            .child(
                div()
                    .pt(px(10.0))
                    .border_t_1()
                    .border_color(c_hairline())
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(self.render_update_hint(cx))
                    .child(self.sidebar_nav_item(
                        "nav-temp",
                        IconName::Ticket,
                        "临时连接",
                        self.nav == NavPage::TempConnect,
                        cx.listener(|this, _, _, cx| {
                            this.nav = NavPage::TempConnect;
                            this.device_more_open = false;
                            cx.notify();
                        }),
                    ))
                    .child(self.sidebar_nav_item(
                        "nav-lan",
                        IconName::Share2,
                        "局域网",
                        self.nav == NavPage::LanDirect,
                        cx.listener(|this, _, _, cx| {
                            this.nav = NavPage::LanDirect;
                            this.device_more_open = false;
                            // 进页面立即查找一次
                            this.last_lan_scan = Some(Instant::now());
                            this.backend.scan_lan();
                            cx.notify();
                        }),
                    ))
                    .child(self.sidebar_nav_item(
                        "nav-doctor",
                        IconName::Activity,
                        "诊断",
                        self.nav == NavPage::Diagnostics,
                        cx.listener(|this, _, _, cx| {
                            this.nav = NavPage::Diagnostics;
                            this.device_more_open = false;
                            if matches!(this.snap.doctor, crate::backend::DoctorStatus::Idle) {
                                this.backend.run_doctor();
                            }
                            cx.notify();
                        }),
                    ))
                    .child(self.sidebar_nav_item(
                        "nav-settings",
                        IconName::Settings,
                        "设置",
                        self.nav == NavPage::Settings,
                        cx.listener(|this, _, _, cx| {
                            this.nav = NavPage::Settings;
                            this.device_more_open = false;
                            // 上次离开时没答的删除确认不留着
                            this.confirm_remove = None;
                            cx.notify();
                        }),
                    )),
            )
    }

    /// 有新版本或正在更新时左栏底部的一行提示。有新版本时点了弹更新确认框，其余跳到“关于”页。
    fn render_update_hint(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        use crate::update::UpdateStatus;
        // 左栏很窄：下载时只写百分比，下面再画一条进度条，详细的 MB 数留给“关于”页。
        let mut progress = None;
        let (text, fg, bg, ask) = match &self.update_status {
            UpdateStatus::Available(r) if r.installer.is_some() => {
                (format!("新版本 {} 可更新", r.version), c_blue(), c_blue_soft(), true)
            }
            UpdateStatus::Available(r) => (format!("新版本 {} 可下载", r.version), c_blue(), c_blue_soft(), false),
            UpdateStatus::Downloading { done, total, .. } => {
                let text = if *total > 0 {
                    let frac = (*done as f32 / *total as f32).clamp(0.0, 1.0);
                    progress = Some(frac);
                    format!("下载更新 {}%", (frac * 100.0) as u32)
                } else {
                    format!("下载更新 {:.1} MB", *done as f64 / 1_000_000.0)
                };
                (text, c_blue(), c_blue_soft(), false)
            }
            UpdateStatus::Starting(_) | UpdateStatus::Launched(_) => ("正在安装更新…".into(), c_blue(), c_blue_soft(), false),
            UpdateStatus::InstallFailed { .. } => ("更新失败，点此查看".into(), c_rose(), c_rose_soft(), false),
            _ => return None,
        };
        Some(
            div()
                .id("nav-update")
                .mb(px(4.0))
                .px(px(10.0))
                .py(px(7.0))
                .rounded(px(10.0))
                .cursor_pointer()
                .bg(bg)
                .hover(|s| s.bg(c_glass_active()))
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(icon_el(IconName::ArrowUp, 14.0, fg))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(fg)
                                .truncate()
                                .child(text),
                        )
                        .children(progress.map(|frac| {
                            div()
                                .h(px(3.0))
                                .w_full()
                                .rounded(px(2.0))
                                .bg(c_glass_active())
                                .child(div().h_full().w(relative(frac)).rounded(px(2.0)).bg(fg))
                        })),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if ask {
                        this.confirm_update = true;
                    } else {
                        this.nav = NavPage::Settings;
                        this.settings_tab = SettingsTab::About;
                    }
                    this.device_more_open = false;
                    cx.notify();
                })),
        )
    }

    fn sidebar_nav_item(
        &self,
        id: &'static str,
        icon: IconName,
        label: &'static str,
        active: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px(px(10.0))
            .py(px(8.0))
            .rounded(px(10.0))
            .cursor_pointer()
            .bg(if active {
                c_glass_active()
            } else {
                gpui_kit::transparent_black()
            })
            .hover(|s| if active { s } else { s.bg(c_glass_hover()) })
            .flex()
            .items_center()
            .gap(px(9.0))
            .when(active, |el| el.child(pixel_nav_indicator()))
            .child(icon_el(icon, 15.0, if active { c_ink() } else { c_ink_sub() }))
            .child(
                div()
                    .text_sm()
                    .font_weight(if active {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .text_color(if active { c_ink() } else { c_ink_sub() })
                    .child(label),
            )
            .on_click(on_click)
    }
}

/// 图标按钮的底子：固定大小的圆角方块，内容居中。颜色、悬停和点击由用的地方接。
pub(crate) fn icon_box(id: impl Into<ElementId>, size: f32, radius: f32) -> Stateful<Div> {
    div().id(id).size(px(size)).rounded(px(radius)).flex().items_center().justify_center()
}

pub(crate) fn seg_track() -> Div {
    div()
        .p(px(3.0))
        .rounded(px(9.0))
        .bg(c_seg_track())
        .flex()
        .items_center()
        .gap(px(2.0))
}

pub(crate) fn seg_item(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    seg_item_pad(id, label, active, 12.0, on_click)
}

/// 同 `seg_item`，左右内边距自己定：选项多的一行收紧一点才放得下。
pub(crate) fn seg_item_pad(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    pad: f32,
    on_click: impl Fn() + 'static,
) -> impl IntoElement {
    seg_face(id, label, active, pad).on_click(move |_, _, _| on_click())
}

/// 分段控件里一格的样子，点击由调用的地方接。
pub(crate) fn seg_face(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    active: bool,
    pad: f32,
) -> Stateful<Div> {
    let id: SharedString = id.into();
    let label: SharedString = label.into();
    div()
        .id(id)
        .px(px(pad))
        .py(px(4.0))
        .rounded(px(7.0))
        .cursor_pointer()
        .whitespace_nowrap()
        .text_xs()
        .when(active, |el| el.shadow_xs())
        .font_weight(if active {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .bg(if active {
            c_card()
        } else {
            gpui_kit::transparent_black()
        })
        .text_color(if active { c_ink() } else { c_ink_sub() })
        .hover(|s| if active { s } else { s.bg(rgba(0xffffff77)).text_color(c_ink()) })
        .child(label)
}

impl Render for GgycApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let banner = self
            .local_toast
            .as_ref()
            .map(|(s, _)| s.clone())
            .or_else(|| self.snap.banner_message.clone());

        let is_maximized = window.is_maximized();
        self.wide = window.viewport_size().width >= px(WIDE_FROM);
        let (pad_x, pad_top, pad_bottom) = if self.wide { (36.0, 12.0, 32.0) } else { (28.0, 4.0, 16.0) };
        let right_content: AnyElement = match &self.nav {
            NavPage::LocalHost => self.render_local_host_page(cx).into_any_element(),
            NavPage::Device(id) => self.render_device_page(id.clone(), cx).into_any_element(),
            NavPage::TempConnect => self.render_temp_connect_page(cx).into_any_element(),
            NavPage::LanDirect => self.render_lan_page(cx).into_any_element(),
            NavPage::Diagnostics => self.render_diagnostics_page(cx).into_any_element(),
            NavPage::Settings => self.render_settings_page(cx).into_any_element(),
        };

        apply_ui_font(
            div()
                .relative()
                .size_full()
                .flex()
                .bg(gpui_kit::transparent_black())
                .text_color(c_ink()),
        )
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .h_full()
                    .bg(c_canvas())
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    // 右下角极浅像素 GG 矩阵水印。常规窗口的设备页被预设卡占满，不画，免得从卡片下沿露出一条
                    .when(self.wide || !matches!(self.nav, NavPage::Device(_)), |el| {
                        el.child(
                            div()
                                .absolute()
                                .bottom(px(18.0))
                                .right(px(26.0))
                                .child(pixel_gg_watermark()),
                        )
                    })
                    // 自绘无边框顶部拖拽区与 Windows 窗口控制按钮（最小化 / 最大化 / 关闭）
                    .child(render_window_titlebar_strip(is_maximized))
                    .child(
                        div()
                            .id("main-right-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .px(px(pad_x))
                            .pt(px(pad_top))
                            .pb(px(pad_bottom))
                            .child(right_content),
                    )
                    // 底部轻盈悬浮 Toast（左侧带青紫像素点缀条）
                    .when_some(banner, |el, msg| {
                        el.child(
                            div()
                                .absolute()
                                .bottom(px(18.0))
                                .right(px(24.0))
                                .px(px(14.0))
                                .py(px(8.0))
                                .rounded(px(10.0))
                                .bg(rgba(0x18181be6))
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .child(pixel_nav_indicator())
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0xf8fafc))
                                        .child(msg),
                                )
                                .child(
                                    div()
                                        .id("dismiss-banner")
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(rgb(0x94a3b8))
                                        .hover(|s| s.text_color(rgb(0xffffff)))
                                        .child("×")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.local_toast = None;
                                            this.backend.clear_banner();
                                            cx.notify();
                                        })),
                                ),
                        )
                    }),
            )
            // 透明磨玻璃添加设备模态框
            .when(self.show_pair_modal, |el| {
                el.child(self.render_pair_modal(is_maximized, cx))
            })
            // 自动更新确认框
            .when(self.confirm_update, |el| el.children(self.render_update_modal(is_maximized, cx)))
            // 网络测试进度与报表
            .when_some(self.snap.link_test.clone(), |el, test| {
                // 报表正文按窗口高度留出标题和底部按钮的位置，小窗口里正文滚动
                let body_max = (f32::from(window.viewport_size().height) - 260.0).clamp(200.0, 560.0);
                el.child(self.render_link_test_modal(&test, body_max, is_maximized, cx))
            })
    }
}

/// 弹窗的遮罩，内容居中放进去。挡住鼠标，点击不会漏到底下的页面。
///
/// 底下的标题栏也一起被挡住了，所以在遮罩顶上再放一条，弹窗开着时仍能拖动、最小化和关窗。
fn modal_backdrop(id: &'static str, is_maximized: bool) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .occlude()
        .bg(rgba(0xe2e8f099))
        .flex()
        .items_center()
        .justify_center()
        .child(div().absolute().top_0().left_0().right_0().child(render_window_titlebar_strip(is_maximized)))
}

/// 右侧顶部自绘标题栏拖拽条与 Windows 窗口控制按钮（无原生黑条，无缝融入浅色画布）。
fn render_window_titlebar_strip(is_maximized: bool) -> impl IntoElement {
    div()
        .h(px(36.0))
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .child(
            div()
                .flex_1()
                .h_full()
                .window_control_area(WindowControlArea::Drag),
        )
        .when(!cfg!(target_os = "macos"), |el| {
            let max_icon = if is_maximized {
                ComponentIconName::WindowRestore
            } else {
                ComponentIconName::WindowMaximize
            };
            el.child(
                div()
                    .flex()
                    .items_center()
                    .h_full()
                    .child(win_caption_btn(
                        "win-btn-min",
                        ComponentIconName::WindowMinimize,
                        WindowControlArea::Min,
                        false,
                    ))
                    .child(win_caption_btn(
                        "win-btn-max",
                        max_icon,
                        WindowControlArea::Max,
                        false,
                    ))
                    .child(win_caption_btn(
                        "win-btn-close",
                        ComponentIconName::WindowClose,
                        WindowControlArea::Close,
                        true,
                    )),
            )
        })
}

fn win_caption_btn(
    id: &'static str,
    icon: ComponentIconName,
    area: WindowControlArea,
    is_close: bool,
) -> impl IntoElement {
    div()
        .id(id)
        .w(px(44.0))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .text_color(c_ink_sub())
        .hover(move |s| {
            if is_close {
                s.bg(c_rose()).text_color(rgb(0xffffff))
            } else {
                s.bg(c_block()).text_color(c_ink())
            }
        })
        .active(move |s| {
            if is_close {
                s.bg(c_rose_hover()).text_color(rgb(0xffffff))
            } else {
                s.bg(c_block_hover()).text_color(c_ink())
            }
        })
        .window_control_area(area)
        .child(Icon::new(icon).size(px(14.0)))
}

/// 主窗口现在是否在屏幕上：藏到托盘（隐藏）或最小化都算不在。
fn window_on_screen(window: &Window) -> bool {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows_sys::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};
        // Window 自己也有个 window_handle()（返回界面库的句柄），这里要的是系统窗口句柄
        if let Ok(handle) = HasWindowHandle::window_handle(window)
            && let RawWindowHandle::Win32(h) = handle.as_raw()
        {
            let hwnd = h.hwnd.get() as _;
            return unsafe { IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 };
        }
        true
    }
    #[cfg(target_os = "macos")]
    {
        let _ = window;
        crate::platform::window_visible()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = window;
        true
    }
}

/// 主窗口最小化后配对码还能用多久：够切到聊天软件把码发出去，和安卓端一致。
const PAIR_HIDDEN_GRACE: Duration = Duration::from_secs(60);

/// 有没有配对码在等对方输入。已经成功或出错时没有，结果要留着给用户看。
fn pair_code_live(listen: &crate::backend::PairListenStatus) -> bool {
    use crate::backend::PairListenStatus::*;
    match listen {
        Starting | Waiting { .. } => true,
        Idle | Succeeded(_) | Error(_) => false,
    }
}

/// 启动 GG远程 桌面图形界面主窗口。
/// `start_in_tray`：只显示 Windows 托盘或 Mac 菜单栏图标，点图标再打开主窗口。
pub fn run_gui(start_in_tray: bool) -> Result<()> {
    let start_hidden = start_in_tray && cfg!(any(target_os = "windows", target_os = "macos"));
    let backend = Backend::new().inspect_err(crate::platform::show_startup_error)?;
    let backend_for_app = backend.clone();

    let application = gpui_kit::application().with_assets(AppAssets);
    #[cfg(target_os = "macos")]
    application.on_reopen(|_| crate::platform::show_from_tray());
    application.run(move |cx| {
        init_ui_theme_and_fonts(cx);
        #[cfg(target_os = "macos")]
        {
            // AppKit 正常退出时不会返回 run 后面的代码。菜单、Dock 和安装器请求退出都走这里。
            let exiting = backend_for_app.clone();
            cx.on_app_quit(move |_| {
                exiting.close_all_files();
                exiting.stop_host();
                exiting.wait_for_host_shutdown();
                if let Err(err) = exiting.flush_settings() {
                    diag::warn!("gui: saving settings on exit failed: {err:#}");
                }
                std::future::ready(())
            }).detach();
        }

        let bounds = Bounds::centered(None, size(px(980.0), px(700.0)), cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(820.0), px(540.0))),
            window_background: WindowBackgroundAppearance::Blurred,
            titlebar: Some(TitlebarOptions {
                title: Some("GG远程".into()),
                appears_transparent: true,
                traffic_light_position: Some(point(px(12.0), px(12.0))),
            }),
            show: !start_hidden,
            focus: !start_hidden,
            ..Default::default()
        };

        let backend_close = backend_for_app.clone();
        if let Err(err) = gpui_kit::open_window(options, cx, move |window, cx| {
            let view = cx.new(|cx| GgycApp::new(backend_for_app, window, cx));
            let closing = view.downgrade();
            let b_should_close = backend_close.clone();
            window.on_window_should_close(cx, move |window, cx| {
                if b_should_close.snapshot().ui_state.settings.minimize_to_tray
                    && crate::platform::hide_to_tray(&*window)
                {
                    // 关掉窗口就等于关掉配对界面，配对码马上作废（最小化则留一会儿）。
                    // 要当场连界面一起关：等后台轮询的话，马上重开窗口就轮不到它
                    let _ = closing.update(cx, |view, cx| {
                        view.withdraw_pair_code();
                        cx.notify();
                    });
                    return false;
                }
                #[cfg(any(target_os = "windows", target_os = "macos"))]
                {
                    if b_should_close.unfinished_files(None) > 0 {
                        let backend = b_should_close.clone();
                        files::confirm_leave(&b_should_close, false, cx, move |cx| files::quit(&backend, cx));
                        return false;
                    }
                    files::shutdown(&b_should_close, cx);
                }
                b_should_close.stop_host();
                cx.quit();
                true
            });
            view
        }) {
            diag::warn!("gui: cannot open main window: {err:#}");
            cx.quit();
        }
    });

    backend.stop_host();
    #[cfg(target_os = "macos")]
    backend.wait_for_host_shutdown();
    backend.flush_settings()
}

#[cfg(test)]
mod pair_window_tests {
    use super::pair_code_live;
    use crate::backend::PairListenStatus;
    use std::time::Instant;

    #[test]
    fn only_a_pending_pairing_code_is_withdrawn_with_its_page() {
        let waiting = PairListenStatus::Waiting { code: "K7QM-3XFD".into(), note: None, expires_at: Instant::now() };
        assert!(pair_code_live(&waiting));
        assert!(pair_code_live(&PairListenStatus::Starting));
        // 没有码可作废：关掉界面会丢掉结果，还会误报“配对码已失效”
        assert!(!pair_code_live(&PairListenStatus::Idle));
        assert!(!pair_code_live(&PairListenStatus::Succeeded("书房".into())));
        assert!(!pair_code_live(&PairListenStatus::Error("网络不通".into())));
    }
}

#[cfg(all(test, target_os = "windows"))]
mod font_tests {
    use super::{FONT_SC_BOLD, FONT_SC_MEDIUM, FONT_SC_REGULAR, UI_FONT_FAMILY};

    #[test]
    fn embedded_windows_fonts_are_valid_otf() {
        assert_eq!(UI_FONT_FAMILY, "GGYC Sans SC");
        for bytes in [FONT_SC_REGULAR, FONT_SC_MEDIUM, FONT_SC_BOLD] {
            assert!(bytes.len() > 100_000, "embedded font unexpectedly small: {}", bytes.len());
            assert_eq!(&bytes[..4], b"OTTO");
        }
    }
}
