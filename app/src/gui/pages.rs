//! GPUI 主窗口右侧各功能页与磨玻璃添加设备模态框（柔和现代浅色平面风）。

use std::sync::Arc;

use gpui_kit::{
    assets::IconName,
    component::{Icon, input::Input, switch::Switch},
    prelude::FluentBuilder as _,
    *,
};
#[cfg(target_os = "macos")]
use gpui_kit::component::{Sizable as _, tooltip::Tooltip};
use stream_client::{RouteKind, window::ShortcutPrefix};

use crate::{
    backend::{DeviceOnline, DoctorStatus, HostStatus, PairJoinStatus, PairListenStatus, StatusGroup},
    gui::{
        GgycApp, NavPage, PairTab, SettingsTab, c_amber, c_amber_soft, c_amber_text, c_block,
        c_block_hover, c_blue, c_blue_border, c_blue_hover, c_blue_soft, c_card, c_green,
        c_green_soft, c_green_text, c_hairline, c_ice_block, c_ink, c_ink_muted, c_ink_sub, c_rose,
        c_rose_hover, c_rose_soft, c_seg_track, icon_el, status_colors,
        pixel::{
            pixel_accent_bar, pixel_corner_ornament, pixel_dot, pixel_monitor_badge,
            pixel_p2p_bridge, pixel_signal_bars,
        },
        platform_icon, preset::PresetScope, seg_face, seg_item, seg_track,
    },
    platform,
    state::TempCodeRotation,
};

/// 局域网、临时连接、设置这几页最宽到这里，输入框和文字拉太长不好读
const FORM_WIDTH: f32 = 920.0;

pub(super) fn tonal_block() -> Div {
    div().p(px(16.0)).rounded(px(12.0)).bg(c_block())
}

/// 色块里的次要按钮：白底小按钮（同“诊断日志 · 打开目录”）
fn small_white_btn(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(c_card())
        .hover(|s| s.bg(c_block_hover()))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(icon_el(icon, 13.0, c_ink_sub()))
        .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(c_ink()).child(label))
        .on_click(on_click)
}

/// 下载进度：`45%（8.1 / 18.0 MB）`，不知道总大小时只显示已下载多少。
pub(crate) fn download_progress(done: u64, total: u64) -> String {
    let mb = |b: u64| b as f64 / 1_000_000.0;
    if total > 0 {
        format!("{}%（{:.1} / {:.1} MB）", (done * 100 / total).min(100), mb(done), mb(total))
    } else {
        format!("{:.1} MB", mb(done))
    }
}

/// 把后台给的编码器说明（见 `Backend::new` 里按 `media_win::EncoderVendor` 生成的文字）缩成本机页上的短名，
/// 第二个值表示有没有可用的硬件编码器。
fn short_encoder_name(raw: &str) -> (&'static str, bool) {
    // 先排除“不可用”的几种说明：出错信息里可能带着显卡厂商的名字
    if raw.starts_with("主机编码不可用") || raw.starts_with("未检测到") {
        ("未检测到硬编", false)
    } else if raw.contains("控制端") {
        ("仅控制端", false)
    } else if raw.contains("NVIDIA") || raw.contains("NVENC") {
        ("NVIDIA NVENC", true)
    } else if raw.contains("AMD") || raw.contains("AMF") {
        ("AMD AMF", true)
    } else if raw.contains("Intel") || raw.contains("Quick Sync") || raw.contains("QSV") {
        ("Intel Quick Sync", true)
    } else if raw.contains("Media Foundation") {
        ("Media Foundation", true)
    } else {
        ("未检测到硬编", false)
    }
}

pub(super) fn primary_btn(
    id: impl Into<SharedString>,
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id: SharedString = id.into();
    let label: SharedString = label.into();
    div()
        .id(id)
        .px(px(16.0))
        .py(px(9.0))
        .rounded(px(9.0))
        .bg(c_blue())
        .hover(|s| s.bg(c_blue_hover()))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(7.0))
        .when_some(icon, |el, ic| el.child(icon_el(ic, 15.0, rgb(0xffffff).into())))
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(0xffffff))
                .child(label),
        )
        .on_click(on_click)
}

pub(super) fn soft_btn(
    id: impl Into<SharedString>,
    icon: Option<IconName>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id: SharedString = id.into();
    let label: SharedString = label.into();
    div()
        .id(id)
        .px(px(15.0))
        .py(px(9.0))
        .rounded(px(9.0))
        .bg(c_block())
        .hover(|s| s.bg(c_block_hover()))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .gap(px(7.0))
        .when_some(icon, |el, ic| el.child(icon_el(ic, 15.0, c_ink())))
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(c_ink())
                .child(label),
        )
        .on_click(on_click)
}

pub(super) fn danger_btn(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id: SharedString = id.into();
    let label: SharedString = label.into();
    div()
        .id(id)
        .px(px(14.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(c_rose())
        .hover(|s| s.bg(c_rose_hover()))
        .cursor_pointer()
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(0xffffff))
        .child(label)
        .on_click(on_click)
}

fn icon_square_btn(
    id: impl Into<SharedString>,
    icon: IconName,
    wide: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id: SharedString = id.into();
    div()
        .id(id)
        .size(px(if wide { 36.0 } else { 32.0 }))
        .rounded(px(if wide { 10.0 } else { 9.0 }))
        .bg(c_block())
        .hover(|s| s.bg(c_block_hover()))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .child(icon_el(icon, 15.0, c_ink_sub()))
        .on_click(on_click)
}

/// 操作条左侧的大按钮：主按钮是蓝底带箭头，另一种是白底描边。
fn cta_btn(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    primary: bool,
    wide: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let fg: Hsla = if primary { rgb(0xffffff).into() } else { c_ink() };
    let pad = match (primary, wide) {
        (true, true) => 24.0,
        (true, false) => 20.0,
        (false, true) => 16.0,
        (false, false) => 14.0,
    };
    div()
        .id(id)
        .flex_shrink_0()
        .h(px(if wide { 44.0 } else { 40.0 }))
        .px(px(pad))
        .rounded(px(if wide { 11.0 } else { 10.0 }))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(8.0))
        .whitespace_nowrap()
        .text_sm()
        .text_color(fg)
        .map(|el| {
            if primary {
                el.bg(c_blue())
                    .font_weight(FontWeight::SEMIBOLD)
                    .shadow(vec![
                        BoxShadow::new(px(0.0), px(4.0), rgba(0x2563eb8c).into())
                            .blur_radius(px(14.0))
                            .spread_radius(px(-6.0)),
                    ])
                    .hover(|s| s.bg(c_blue_hover()))
            } else {
                el.bg(c_card())
                    .font_weight(FontWeight::MEDIUM)
                    .border_1()
                    .border_color(c_hairline())
                    .hover(|s| s.bg(rgb(0xf8fafc)))
            }
        })
        .child(icon_el(icon, 15.0, fg))
        .child(label)
        .when(primary, |el| el.child(icon_el(IconName::ArrowRight, 14.0, fg)))
        .on_click(on_click)
}

/// 操作条右侧的无边框文字按钮。
fn tool_btn(
    id: &'static str,
    icon: IconName,
    label: &'static str,
    wide: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .h(px(if wide { 40.0 } else { 36.0 }))
        .px(px(if wide { 14.0 } else { 12.0 }))
        .rounded(px(9.0))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(7.0))
        .whitespace_nowrap()
        .text_sm()
        .text_color(c_ink_sub())
        .hover(|s| s.bg(c_card()).text_color(c_ink()))
        .child(Icon::new(icon).size(px(15.0)))
        .child(label)
        .on_click(on_click)
}

/// 标题下面那行信息之间的竖线。
fn meta_divider() -> Div {
    div().w(px(1.0)).h(px(13.0)).flex_shrink_0().bg(c_hairline())
}

/// 标题旁的状态徽章。
fn status_badge(bg: Hsla, fg: Hsla, dot: Option<Hsla>, label: impl Into<SharedString>) -> Div {
    div()
        .flex_shrink_0()
        .px(px(9.0))
        .py(px(3.0))
        .rounded_full()
        .bg(bg)
        .flex()
        .items_center()
        .gap(px(5.0))
        .children(dot.map(|c| pixel_dot(6.0, c)))
        .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(fg).child(label.into()))
}

fn short_device_id(id: &str) -> String {
    if id.len() > 16 {
        format!("{}...{}", &id[..4], &id[id.len() - 4..])
    } else {
        id.to_string()
    }
}

/// 本机页宽屏时并排的两张卡。
fn host_card() -> Div {
    div().flex_1().min_w_0().p(px(18.0)).rounded(px(16.0)).bg(c_block()).flex().flex_col().gap(px(10.0))
}

/// 一项系统授权的状态。
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq)]
enum PermissionState {
    /// 功能没开，用不到这项授权
    Off,
    Missing,
    Granted,
}

/// 授权行里的一格：左边点了去系统设置，右边是功能开关。
#[cfg(target_os = "macos")]
fn permission_item(
    id: &'static str,
    label: &'static str,
    state: PermissionState,
    tip: &'static str,
    open: fn(),
    switch: Option<Switch>,
) -> Div {
    let (dot, note, note_color) = match state {
        PermissionState::Off => (c_ink_muted(), "未开启", c_ink_muted()),
        PermissionState::Missing => (c_amber(), "去授权", c_amber_text()),
        PermissionState::Granted => (c_green(), "已授权", c_green_text()),
    };
    div()
        .flex_auto()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(
            div()
                .id(id)
                .flex_auto()
                .min_w_0()
                .h(px(32.0))
                .px(px(8.0))
                .rounded(px(8.0))
                .hover(|s| s.bg(c_block_hover()))
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(6.0))
                .whitespace_nowrap()
                .text_xs()
                .child(pixel_dot(6.0, dot))
                .child(div().flex_shrink_0().font_weight(FontWeight::MEDIUM).text_color(c_ink()).child(label))
                .child(div().min_w_0().truncate().text_color(note_color).child(note))
                .child(icon_el(IconName::ChevronRight, 12.0, c_ink_muted()))
                .tooltip(move |window, cx| Tooltip::new(tip).max_w(px(300.0)).text_xs().build(window, cx))
                .on_click(move |_, _, _| open()),
        )
        .children(switch.map(|s| div().flex_shrink_0().pr(px(6.0)).child(s.small().color(c_blue()))))
}

impl GgycApp {
    /// 各页共用的骨架：上下排开，宽屏时块与块之间更松。
    fn page(&self) -> Div {
        div().flex().flex_col().gap(px(if self.wide { 24.0 } else { 12.0 }))
    }

    /// 页顶的大标题。
    fn page_title(&self, text: impl Into<SharedString>) -> Div {
        div()
            .min_w_0()
            .truncate()
            .text_size(px(if self.wide { 26.0 } else { 22.0 }))
            .line_height(relative(1.4))
            .font_weight(FontWeight::BOLD)
            .text_color(c_ink())
            .child(text.into())
    }

    /// 页顶：标题、像素条和一行说明，右边放这一页的按钮，下面一条横贯的分隔线。
    fn page_header(&self, title: impl IntoElement, meta: impl IntoElement, side: Option<AnyElement>) -> Div {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.0))
            .pb(px(if self.wide { 20.0 } else { 12.0 }))
            .border_b_1()
            .border_color(c_hairline())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(if self.wide { 8.0 } else { 6.0 }))
                    .child(title)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .text_xs()
                            .text_color(c_ink_muted())
                            .child(div().flex_shrink_0().child(pixel_accent_bar()))
                            .child(div().flex_1().min_w_0().child(meta)),
                    ),
            )
            .children(side.map(|side| div().flex_shrink_0().child(side)))
    }

    // ─── 1. 本机被控页（glass_02_host） ──────────────────────────────────────

    /// 三项授权排成一行。点名称打开系统设置里对应的那一页，说明放在悬停提示里。
    #[cfg(target_os = "macos")]
    fn mac_host_permissions(&self) -> Div {
        use crate::backend::MacInputState;
        let input_backend = self.backend.clone();
        let audio_backend = self.backend.clone();
        let input = self.snap.mac_input();
        let share_audio = self.snap.ui_state.settings.mac_share_audio;
        let screen = media_mac::host::screen_access();
        let connected = matches!(self.snap.host_status, HostStatus::Controlled { .. });

        let screen_tip = if screen {
            "已允许录屏。锁屏时已配对的设备仍可连接，退出应用会结束共享。点击打开系统的录屏授权页。"
        } else {
            "共享屏幕需要允许录屏。点击去授权，系统提示时请重新打开 GG远程。"
        };
        let input_tip = match input {
            MacInputState::Off if connected => "当前仅可观看。开启并授权后会断开连接，请从对方电脑重连。",
            MacInputState::Off => "当前仅可观看。开启后还要在辅助功能里允许 GG远程。",
            MacInputState::NeedsPermission => "仅可观看。点击去辅助功能里允许 GG远程，授权后请从对方电脑重连。",
            MacInputState::Ready if connected => "辅助功能已授权。关闭开关会断开当前连接。",
            MacInputState::Ready => "辅助功能已授权。请在对方电脑上选择“远程控制”。",
        };
        // 系统声音和画面一起由 ScreenCaptureKit 采集，用的是同一项录屏授权
        let audio_tip = "让对方听到这台 Mac 的声音，不含麦克风和 GG远程 播放的声音。使用录屏权限，不用另外授权。";
        let need = |missing: bool| if missing { PermissionState::Missing } else { PermissionState::Granted };

        tonal_block().px(px(6.0)).py(px(6.0)).flex().items_center().gap(px(6.0))
            .child(permission_item(
                "mac-screen-permission", "录屏", need(!screen), screen_tip,
                platform::open_screen_capture_settings, None,
            ))
            .child(meta_divider())
            .child(permission_item(
                "mac-input-permission", "键鼠控制",
                match input {
                    MacInputState::Off => PermissionState::Off,
                    other => need(other == MacInputState::NeedsPermission),
                },
                input_tip, platform::open_accessibility_settings,
                Some(Switch::new("mac-host-input").checked(input != MacInputState::Off)
                    .on_click(move |value, _, _| input_backend.set_mac_input(*value))),
            ))
            .child(meta_divider())
            .child(permission_item(
                "mac-audio-permission", "系统声音",
                if share_audio { need(!screen) } else { PermissionState::Off },
                audio_tip, platform::open_screen_capture_settings,
                Some(Switch::new("mac-host-audio").checked(share_audio)
                    .on_click(move |value, _, _| audio_backend.update_settings(|s| s.mac_share_audio = *value))),
            ))
    }

    pub(crate) fn render_local_host_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = &self.snap.ui_state.settings;
        let allow_host = settings.allow_host;
        let backend_sw = self.backend.clone();
        let view_only = self.host_view_only();
        #[cfg(target_os = "macos")]
        let mac_permissions = Some(self.mac_host_permissions());
        #[cfg(not(target_os = "macos"))]
        let mac_permissions = None::<Div>;

        let (badge_bg, badge_fg, badge_label, status_line, controlled) =
            match &self.snap.host_status {
                HostStatus::Listening {
                    lan_addr,
                    p2p_online,
                } => (
                    c_green_soft(),
                    c_green_text(),
                    if view_only { "等待连接 · 仅观看" } else { "等待连接" }.to_string(),
                    format!(
                        "{lan_addr}  ·  {}",
                        if *p2p_online { "信令已连接" } else { "信令未就绪" }
                    ),
                    None,
                ),
                HostStatus::Controlled {
                    sessions,
                    lan_addr,
                    p2p_online,
                } => (
                    c_rose_soft(),
                    c_rose(),
                    {
                        let mut label = if sessions.iter().any(|c| c.is_probe) { "正在测速" }
                            else if view_only { "正在共享 · 仅观看" }
                            else { "正在被控" }.to_string();
                        if sessions.len() > 1 {
                            label += &format!(" · {} 台", sessions.len());
                        }
                        label
                    },
                    format!("{lan_addr}  ·  {}", if *p2p_online { "信令已连接" } else { "信令未就绪" }),
                    Some(sessions.clone()),
                ),
                HostStatus::Starting => (
                    c_amber_soft(),
                    c_amber_text(),
                    "启动中".to_string(),
                    "正在初始化采集与网络监听…".to_string(),
                    None,
                ),
                HostStatus::Off => (
                    c_block(),
                    c_ink_muted(),
                    "已关闭".to_string(),
                    "开启右侧开关即可接收连接".to_string(),
                    None,
                ),
                HostStatus::Unavailable(msg) => (
                    c_block(),
                    c_ink_muted(),
                    "仅控制端".to_string(),
                    msg.clone(),
                    None,
                ),
                HostStatus::Error(err) => (
                    c_rose_soft(),
                    c_rose(),
                    "启动失败".to_string(),
                    err.clone(),
                    None,
                ),
            };

        // 临时连接码：主机运行时才有效
        let host_running = matches!(
            self.snap.host_status,
            HostStatus::Listening { .. } | HostStatus::Controlled { .. }
        );
        // 装了系统服务时显示服务的码（只在内存里），否则是界面自己的
        let temp_code = self
            .snap
            .shown_temp_code()
            .and_then(|st| peerlink::code::ShortCode::parse(&st.code).ok())
            .map(|c| c.display())
            .filter(|_| host_running);
        let temp_hint = format!(
            "把码告诉对方，对方在“临时连接”里输入 · {} · {}",
            match settings.temp_code_rotation {
                TempCodeRotation::EachSession => "每次连接后换码",
                TempCodeRotation::Daily => "每天换码",
                TempCodeRotation::Manual => "只在手动时换码",
            },
            if settings.temp_require_confirm {
                "连进来时要你点“允许”"
            } else {
                "不用确认，拿到码就能直接连"
            }
        );
        let show_temp = self.show_temp_code;

        let running = matches!(self.snap.host_status, HostStatus::Listening { .. } | HostStatus::Controlled { .. });
        let title = div()
            .flex()
            .items_center()
            .gap(px(12.0))
            .child(self.page_title(self.snap.local_name.clone()))
            .child(status_badge(badge_bg, badge_fg, running.then_some(badge_fg), badge_label));
        let side = div()
            .flex()
            .items_center()
            .gap(px(12.0))
            .when(cfg!(any(target_os = "windows", target_os = "macos")), |el| {
                el.child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(c_ink_sub()).child(
                    if cfg!(target_os = "macos") { "允许共享这台 Mac 的屏幕" } else { "允许远程控制" },
                ))
                .child(
                    Switch::new("local-host-master-switch")
                        .checked(allow_host)
                        .color(c_blue())
                        .on_click(move |checked, _, _| backend_sw.set_host_enabled(*checked)),
                )
            })
            .child(soft_btn(
                "local-add-device",
                Some(IconName::Plus),
                "配对",
                cx.listener(|this, _, _, cx| this.open_pair_modal(PairTab::ShowCode, cx)),
            ));

        self.page()
            .child(self.page_header(title, status_line, Some(side.into_any_element())))
            .children(mac_permissions)
            // 临时连接码
            .when_some(temp_code, |el, code| {
                let shown = if show_temp { code.clone() } else { "••••-••••".to_string() };
                el.child(
                    tonal_block()
                        .px(px(18.0))
                        .py(px(14.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(14.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(c_ink())
                                                .child("临时连接码"),
                                        )
                                        .child(
                                            div()
                                                .text_lg()
                                                .font_family("Consolas")
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(c_ink())
                                                .child(shown),
                                        ),
                                )
                                .child(div().text_xs().text_color(c_ink_muted()).child(temp_hint)),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(icon_square_btn(
                                    "temp-code-eye",
                                    if show_temp { IconName::EyeOff } else { IconName::Eye },
                                    self.wide,
                                    cx.listener(|this, _, _, cx| {
                                        this.show_temp_code = !this.show_temp_code;
                                        cx.notify();
                                    }),
                                ))
                                .child(icon_square_btn(
                                    "temp-code-copy",
                                    IconName::Copy,
                                    self.wide,
                                    cx.listener(move |this, _, _, cx| {
                                        this.copy_text(&code, "临时连接码", cx);
                                    }),
                                ))
                                .child(icon_square_btn(
                                    "temp-code-rotate",
                                    IconName::RefreshCw,
                                    self.wide,
                                    cx.listener(|this, _, _, cx| {
                                        this.backend.rotate_temp_code();
                                        this.show_toast("已换新的临时连接码，旧码立即失效");
                                        cx.notify();
                                    }),
                                )),
                        ),
                )
            })
            // 正在被控柔和浅玫警示条
            .when_some(controlled, |el, sessions| {
                let all = (sessions.len() > 1).then(|| {
                    let b = self.backend.clone();
                    div().flex().items_center().justify_between()
                        .child(div().text_xs().text_color(c_ink_muted())
                            .child("这些设备共用同一个桌面和光标"))
                        .child(danger_btn("local-disconnect-all", "全部断开", move |_, _, _| {
                            b.disconnect_incoming_peer(None);
                        }))
                });
                let rows = sessions.into_iter().map(|c| {
                    let b = self.backend.clone();
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(div().size(px(7.0)).rounded_full().bg(c_rose()))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(c_ink())
                                        .child(format!(
                                            "{} {} · {}",
                                            c.peer,
                                            self.controller_verb(&c),
                                            elapsed_label(crate::state::now_unix_secs().saturating_sub(c.since_unix))
                                        )),
                                ),
                        )
                        .child(danger_btn(format!("local-disconnect-{}", c.id), "断开", move |_, _, _| {
                            b.disconnect_incoming_peer(Some(c.id));
                        }))
                });
                el.child(
                    div()
                        .px(px(16.0))
                        .py(px(12.0))
                        .rounded(px(12.0))
                        .bg(c_rose_soft())
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .children(rows)
                        .children(all),
                )
            })
            .map(|el| {
                let monitors = cfg!(any(target_os = "windows", target_os = "macos")).then(|| self.render_monitors(cx));
                let status = self.render_host_status(cx);
                if self.wide {
                    el.child(div().flex().gap(px(16.0)).children(monitors).child(status))
                } else {
                    el.children(monitors).child(status)
                }
            })
    }

    /// 默认显示器：宽屏是一张卡里逐行列出，常规窗口是横排的编号瓷砖。
    fn render_monitors(&self, cx: &mut Context<Self>) -> Div {
        let wide = self.wide;
        let selected = self.snap.ui_state.settings.host_monitor;
        let refresh = div()
            .id("refresh-monitors")
            .px(px(8.0))
            .py(px(2.0))
            .rounded(px(7.0))
            .hover(|s| s.bg(c_block_hover()))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap(px(5.0))
            .child(icon_el(IconName::RefreshCw, 12.0, c_ink_muted()))
            .child(div().text_xs().text_color(c_ink_sub()).child("刷新"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.backend.refresh_monitors();
                this.show_toast("已刷新显示器列表");
                cx.notify();
            }));
        let head = div()
            .flex()
            .items_center()
            .justify_between()
            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(c_ink()).child("默认显示器"))
            .child(refresh);

        let auto = (-1, "AUTO".to_string(), "自动主屏", None);
        let options = std::iter::once(auto).chain(self.snap.monitors.iter().map(|m| {
            let role = if m.is_primary { "主屏" } else { "副屏" };
            (m.index as i32, (m.index + 1).to_string(), role, Some(format!("{} × {}", m.width, m.height)))
        }));
        let items = options.map(|(idx, badge, name, size)| {
            let active = selected == idx;
            let b = self.backend.clone();
            let idle = if wide { c_card() } else { c_block() };
            let name = div().text_sm().font_weight(FontWeight::MEDIUM).text_color(c_ink()).child(name);
            let size = size.map(|size| div().text_xs().text_color(c_ink_muted()).child(size));
            div()
                .id(SharedString::from(format!("host-mon-{idx}")))
                .relative()
                .px(px(14.0))
                .rounded(px(12.0))
                .bg(if active { c_blue_soft() } else { idle })
                .border_1()
                .border_color(if active { c_blue_border() } else { gpui_kit::transparent_black() })
                .hover(|s| if active { s } else { s.bg(c_block_hover()) })
                .cursor_pointer()
                .flex()
                .items_center()
                .on_click(move |_, _, _| b.update_settings(|s| s.host_monitor = idx))
                .when(active, |el| el.child(pixel_corner_ornament()))
                .child(pixel_monitor_badge(badge, active))
                .map(|el| {
                    if wide {
                        el.py(px(9.0)).gap(px(14.0)).child(name).children(size)
                    } else {
                        el.flex_1().min_w(px(140.0)).py(px(14.0)).flex_col().justify_center().gap(px(6.0)).child(name).children(size)
                    }
                })
        });
        if wide {
            host_card().child(head).children(items)
        } else {
            div().flex().flex_col().gap(px(10.0)).child(head).child(div().flex().flex_wrap().gap(px(10.0)).children(items))
        }
    }

    /// 运行状态：硬件编码、运行权限、当前控制方、设备 ID。
    fn render_host_status(&self, cx: &mut Context<Self>) -> Div {
        let wide = self.wide;
        let (encoder, encoder_ok) = if cfg!(target_os = "macos") {
            (self.snap.encoder_label.as_str(), self.snap.encoder_label == "VideoToolbox")
        } else {
            short_encoder_name(&self.snap.encoder_label)
        };
        let state = |ok: bool| Some(if ok { c_green() } else { c_amber() });
        let mut rows = vec![("硬件编码", state(encoder_ok), encoder.to_string())];
        if cfg!(target_os = "windows") {
            let elevated = self.snap.is_elevated;
            rows.push(("运行权限", state(elevated), if elevated { "管理员权限" } else { "常规权限" }.to_string()));
        }
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            let now = self.snap.host_status.sessions().len();
            let dot = (now > 0).then(c_rose);
            rows.push(("当前控制方", dot, format!("{now} / {} 台", crate::host::MAX_CONTROLLERS)));
        }
        let device_id = self.snap.local_device_id.clone();
        rows.push(("设备 ID", None, short_device_id(&device_id)));

        let last = rows.len() - 1;
        let items = rows.into_iter().enumerate().map(|(i, (label, dot, value))| {
            let id = device_id.clone();
            let copy = (i == last).then(|| {
                div()
                    .id("copy-local-id")
                    .flex_shrink_0()
                    .p(px(4.0))
                    .my(px(-4.0))
                    .rounded(px(6.0))
                    .hover(|s| s.bg(c_block_hover()))
                    .cursor_pointer()
                    .child(icon_el(IconName::Copy, 13.0, c_ink_muted()))
                    .on_click(cx.listener(move |this, _, _, cx| this.copy_text(&id, "本机设备 ID", cx)))
            });
            let value = div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(7.0))
                .children(dot.map(|c| pixel_dot(6.0, c)))
                .child(
                    div().min_w_0().truncate().text_sm().font_weight(FontWeight::MEDIUM).text_color(c_ink()).child(value),
                )
                .children(copy);
            let label = div().flex_shrink_0().text_xs().text_color(c_ink_muted()).child(label);
            if wide {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .px(px(14.0))
                    .py(px(12.0))
                    .rounded(px(12.0))
                    .bg(c_card())
                    .child(label)
                    .child(value)
            } else {
                tonal_block()
                    .flex_1()
                    .min_w(px(150.0))
                    .p(px(14.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(label)
                    .child(value)
            }
        });
        if wide {
            let head = div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(c_ink()).child("运行状态");
            host_card().child(head).children(items)
        } else {
            div().flex().flex_wrap().gap(px(10.0)).children(items)
        }
    }

    // ─── 2. 已配对设备详情页（glass_01_devices） ─────────────────────────────

    pub(crate) fn render_device_page(
        &self,
        device_id: String,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(device) = self
            .snap
            .devices
            .iter()
            .find(|d| d.id.to_string() == device_id)
            .cloned()
        else {
            return div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(c_ink())
                        .child("设备已移除"),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(c_ink_muted())
                        .child("请从左侧选择其他设备或点击 + 配对新设备。"),
                )
                .into_any_element();
        };

        let online = self
            .snap
            .online_map
            .get(&device_id)
            .copied()
            .unwrap_or(DeviceOnline::Unknown);
        let lan_found = self.snap.lan_hint(&device_id).is_some();
        let on_label = online.group().label();
        let (on_bg, on_fg, on_dot) = status_colors(online);
        let needs_pairing = online.group() == StatusGroup::NeedsPairing;
        let status_note = match online.group() {
            StatusGroup::NeedsPairing => None,
            StatusGroup::Offline if lan_found => Some("在局域网里发现了这台设备，可以直接连接。"),
            _ if device.controller_only() => None,
            _ => online.detail(),
        };

        let meta = self
            .snap
            .ui_state
            .device_meta
            .get(&device_id)
            .cloned()
            .unwrap_or_default();
        let preset = self.snap.ui_state.preset_for_device(&device_id);

        let is_renaming = self.renaming_device.as_deref() == Some(device_id.as_str());
        let is_confirming_unpair = self.confirm_unpair.as_deref() == Some(device_id.as_str());
        let session = self.snap.active_sessions.for_device(&device_id);
        let short_id = short_device_id(&device_id);

        let dev_for_ctrl = device.clone();
        let dev_for_view = device.clone();
        let dev_for_test = device.clone();
        let dev_for_rename = device.clone();
        let id_for_preset = device_id.clone();
        let id_for_unpair = device_id.clone();
        let id_for_copy = device_id.clone();
        let backend_preset = self.backend.clone();

        // 从没连过时只写一次“尚未连接”
        let route = match (meta.last_route, meta.last_rtt_ms) {
            (Some(r), Some(ms)) => format!("{} · {ms:.1} ms", r.label()),
            (Some(r), None) => r.label().to_string(),
            _ => "尚未连接".to_string(),
        };
        let punch = match (meta.last_route, meta.last_punch_rounds) {
            (Some(RouteKind::Lan), _) => Some("无需打洞".to_string()),
            (Some(_), Some(n)) => Some(format!("第 {n} 轮打通")),
            _ => None,
        };
        let wide = self.wide;
        // 竖线跟着后面那一项走，窗口太窄放不下时整项一起收起，不折成两行
        let item = |first: bool| {
            div().flex().items_center().gap(px(10.0)).when(!first, |el| el.child(meta_divider()))
        };
        let meta_line = div()
            .h(px(20.0))
            .overflow_hidden()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(10.0))
            .line_height(px(20.0))
            .whitespace_nowrap()
            .when_some(device.platform, |el, platform| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .text_color(c_ink_sub())
                        .child(icon_el(platform_icon(Some(platform)), 13.0, c_ink_muted()))
                        .child(platform.label()),
                )
            })
            .child(
                item(device.platform.is_none()).child(
                    div()
                        .id("copy-peer-id")
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .hover(|s| s.text_color(c_ink()))
                        .child(short_id)
                        .child(Icon::new(IconName::Copy).size(px(12.0)))
                        .on_click(cx.listener(move |this, _, _, cx| this.copy_text(&id_for_copy, "设备 ID", cx))),
                ),
            )
            .when(!device.controller_only(), |el| {
                let known = meta.last_route.is_some();
                el.child(
                    item(false).child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .text_color(if known { c_ink() } else { c_ink_muted() })
                            .when(known, |el| el.child(pixel_signal_bars(meta.last_rtt_ms)))
                            .child(route),
                    ),
                )
                .children(punch.map(|punch| item(false).child(punch)))
            });
        let title = if is_renaming {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(div().w(px(240.0)).child(Input::new(&self.rename_input)))
                .child(primary_btn(
                    "save-rename",
                    None,
                    "保存",
                    cx.listener(move |this, _, _, cx| {
                        let new_name = this.rename_input.read(cx).value().to_string();
                        match this.backend.rename_device(dev_for_rename.clone(), &new_name) {
                            Ok(saved) => {
                                this.renaming_device = None;
                                this.show_toast(format!("已改名为：{saved}"));
                            }
                            Err(err) => this.show_toast(format!("改名失败：{err:#}")),
                        }
                        cx.notify();
                    }),
                ))
                .child(soft_btn(
                    "cancel-rename",
                    None,
                    "取消",
                    cx.listener(|this, _, _, cx| {
                        this.renaming_device = None;
                        cx.notify();
                    }),
                ))
        } else {
            div()
                .flex()
                .items_center()
                .gap(px(12.0))
                .child(self.page_title(device.name.clone()))
                .child(status_badge(on_bg, on_fg, Some(on_dot), on_label))
        };
        let side = (!is_renaming).then(|| {
            let name_init = device.name.clone();
            let id_init = device_id.clone();
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(icon_square_btn(
                    "start-rename",
                    IconName::Pencil,
                    wide,
                    cx.listener(move |this, _, window, cx| {
                        this.renaming_device = Some(id_init.clone());
                        this.device_more_open = false;
                        this.rename_input.update(cx, |s, cx| s.set_value(name_init.clone(), window, cx));
                        cx.notify();
                    }),
                ))
                .child(icon_square_btn(
                    "device-more-btn",
                    IconName::Ellipsis,
                    wide,
                    cx.listener(|this, _, _, cx| {
                        this.device_more_open = !this.device_more_open;
                        if !this.device_more_open {
                            this.confirm_unpair = None;
                        }
                        cx.notify();
                    }),
                ))
                .into_any_element()
        });

        self.page()
            .child(self.page_header(title, meta_line, side))
            .when_some(status_note, |el, note| {
                el.child(div().text_xs().text_color(c_ink_muted()).child(note))
            })
            .when_some(online.detail().filter(|_| needs_pairing), |el, note| {
                el.child(
                    div()
                        .flex().items_center().gap(px(12.0))
                        .rounded(px(10.0)).bg(c_amber_soft()).px(px(14.0)).py(px(10.0))
                        .child(div().flex_1().text_sm().text_color(c_amber_text()).child(note))
                        .child(small_white_btn(
                            "repair-device", IconName::Plus, "重新配对",
                            cx.listener(|this, _, _, cx| this.open_pair_modal(PairTab::ShowCode, cx)),
                        )),
                )
            })
            // “···”展开的取消配对轻栏（平时隐藏）
            .when(self.device_more_open || is_confirming_unpair, |el| {
                let id_ask = device_id.clone();
                el.child(
                    div()
                        .px(px(14.0))
                        .py(px(10.0))
                        .rounded(px(10.0))
                        .bg(if is_confirming_unpair {
                            c_rose_soft()
                        } else {
                            c_block()
                        })
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .text_color(if is_confirming_unpair {
                                    c_rose()
                                } else {
                                    c_ink_sub()
                                })
                                .child(if is_confirming_unpair {
                                    "确认取消配对？移除后需重新输入配对码才能连接"
                                } else {
                                    "设备管理"
                                }),
                        )
                        .child(if is_confirming_unpair {
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(danger_btn(
                                    "confirm-unpair-yes",
                                    "确认移除",
                                    cx.listener(move |this, _, _, cx| {
                                        if let Ok(removed) =
                                            this.backend.unpair_device(&id_for_unpair)
                                        {
                                            this.show_toast(format!(
                                                "已取消配对：{}",
                                                removed.name
                                            ));
                                            this.nav = NavPage::LocalHost;
                                            #[cfg(any(target_os = "windows", target_os = "macos"))]
                                            super::files::close_window(&removed.id.to_string(), cx);
                                        }
                                        this.confirm_unpair = None;
                                        this.device_more_open = false;
                                        cx.notify();
                                    }),
                                ))
                                .child(soft_btn(
                                    "confirm-unpair-no",
                                    None,
                                    "取消",
                                    cx.listener(|this, _, _, cx| {
                                        this.confirm_unpair = None;
                                        this.device_more_open = false;
                                        cx.notify();
                                    }),
                                ))
                                .into_any_element()
                        } else {
                            danger_btn(
                                "ask-unpair",
                                "取消配对",
                                cx.listener(move |this, _, _, cx| {
                                    this.confirm_unpair = Some(id_ask.clone());
                                    cx.notify();
                                }),
                            )
                            .into_any_element()
                        }),
                )
            })
            .when(device.controller_only(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .rounded(px(10.0))
                        .bg(c_block())
                        .px(px(14.0))
                        .py(px(12.0))
                        .child(icon_el(platform_icon(device.platform), 16.0, c_ink_sub()))
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .text_color(c_ink_sub())
                                .child("这台设备只能用来控制别的电脑，不能被连接。要远程控制，请在它上面选择本机。"),
                        ),
                )
            })
            .when(!device.controller_only(), |el| {
                el
                // 操作条：左边进会话，右边是工具
                .child(
                    div()
                        .p(px(if wide { 10.0 } else { 8.0 }))
                        .rounded(px(if wide { 16.0 } else { 14.0 }))
                        .bg(c_block())
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(div().flex().items_center().gap(px(10.0)).map(|el| match session {
                            Some(session) => el.child(cta_btn(
                                "btn-show-session",
                                IconName::Monitor,
                                "返回会话",
                                true,
                                wide,
                                move |_, _, _| session.activate(),
                            )),
                            None => el
                                .child(cta_btn(
                                    "btn-remote-control",
                                    IconName::MousePointer,
                                    "远程控制",
                                    true,
                                    wide,
                                    cx.listener(move |this, _, _, cx| {
                                        this.backend.connect_device(dev_for_ctrl.clone(), true);
                                        cx.notify();
                                    }),
                                ))
                                .child(cta_btn(
                                    "btn-view-only",
                                    IconName::Eye,
                                    "仅观看",
                                    false,
                                    wide,
                                    cx.listener(move |this, _, _, cx| {
                                        this.backend.connect_device(dev_for_view.clone(), false);
                                        cx.notify();
                                    }),
                                )),
                        }))
                        .child(
                            div().flex().items_center().gap(px(4.0)).children(self.render_files_button(&device, cx)).child(
                                tool_btn(
                                    "btn-link-test",
                                    IconName::Activity,
                                    "网络测试",
                                    wide,
                                    cx.listener(move |this, _, _, cx| {
                                        this.backend.start_link_test(dev_for_test.clone());
                                        cx.notify();
                                    }),
                                ),
                            ),
                        ),
                )
                .child(self.render_preset_editor(
                    "dev-preset",
                    preset,
                    PresetScope::Device,
                    Arc::new(move |next| backend_preset.set_device_preset(&id_for_preset, next)),
                    cx,
                ))
            })
            .into_any_element()
    }

    // ─── 3. 局域网页：自动发现同一网络里开着主机的电脑 ─────────────────────

    pub(crate) fn render_lan_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let preset = self.snap.ui_state.settings.default_preset.clone();
        let backend_p = self.backend.clone();
        let found = self.snap.lan_found.clone();
        let scanning = self.snap.lan_scanning;
        let scanned = self.snap.lan_scanned;
        let paired: std::collections::HashSet<String> =
            self.snap.devices.iter().map(|d| d.id.to_string()).collect();
        let manual_open = self.lan_manual_open;
        let p_ctrl = preset.clone();
        let p_view = preset.clone();

        let list: AnyElement = if found.is_empty() {
            tonal_block()
                .py(px(26.0))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .text_sm()
                        .text_color(c_ink_sub())
                        .child(if scanned { "没有找到" } else { "正在查找…" }),
                )
                .when(scanned, |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(c_ink_muted())
                            .child("确认对方开着“允许远程控制”，并且和本机连在同一个路由器上"),
                    )
                })
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(10.0))
                .children(found.into_iter().enumerate().map(|(i, host)| {
                    let pairing = match self.snap.online_map.get(&host.device_id) {
                        Some(st) if st.group() == StatusGroup::NeedsPairing => {
                            Some((st.group().label(), c_amber_soft(), c_amber_text()))
                        }
                        _ if paired.contains(&host.device_id) => Some(("已配对", c_green_soft(), c_green_text())),
                        _ => None,
                    };
                    let session = self.snap.active_sessions.for_device(&host.device_id);
                    // 只显示要连的那个地址（多网卡时其余的多半是虚拟网卡）
                    let addr_text = host.addrs.first().map(|a| a.ip().to_string()).unwrap_or_default();
                    let platform = peerlink::Platform::parse(&host.platform);
                    let addr_text = match platform {
                        Some(platform) => format!("{} · {addr_text}", platform.label()),
                        None => addr_text,
                    };
                    let (h_ctrl, h_view) = (host.clone(), host.clone());
                    let (pc, pv) = (preset.clone(), preset.clone());
                    tonal_block()
                        .px(px(18.0))
                        .py(px(14.0))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(12.0))
                                .child(icon_el(platform_icon(platform), 18.0, c_ink_sub()))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.0))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(8.0))
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(c_ink())
                                                        .child(host.name.clone()),
                                                )
                                                .when_some(pairing, |el, (label, bg, fg)| {
                                                    el.child(lan_tag(label, bg, fg))
                                                }),
                                        )
                                        .child(div().text_xs().text_color(c_ink_muted()).child(addr_text)),
                                ),
                        )
                        .when_some(session.clone(), |el, session| {
                            el.child(primary_btn(
                                SharedString::from(format!("lan-found-show-{i}")),
                                Some(IconName::Monitor),
                                "返回会话",
                                move |_, _, _| session.activate(),
                            ))
                        })
                        .when(session.is_none(), |el| el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(primary_btn(
                                    SharedString::from(format!("lan-found-ctrl-{i}")),
                                    Some(IconName::MousePointer),
                                    "远程控制",
                                    cx.listener(move |this, _, _, cx| {
                                        this.backend.connect_found(h_ctrl.clone(), pc.clone(), true);
                                        cx.notify();
                                    }),
                                ))
                                .child(soft_btn(
                                    SharedString::from(format!("lan-found-view-{i}")),
                                    Some(IconName::Eye),
                                    "仅观看",
                                    cx.listener(move |this, _, _, cx| {
                                        this.backend.connect_found(h_view.clone(), pv.clone(), false);
                                        cx.notify();
                                    }),
                                )),
                        ))
                }))
                .into_any_element()
        };

        let rescan = div()
            .id("lan-rescan")
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(8.0))
            .hover(|s| s.bg(c_block()))
            .cursor_pointer()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(icon_el(IconName::RefreshCw, 13.0, c_ink_muted()))
            .child(div().text_xs().text_color(c_ink_sub()).child(if scanning { "查找中…" } else { "重新查找" }))
            .on_click(cx.listener(|this, _, _, cx| {
                this.backend.scan_lan();
                cx.notify();
            }));

        self.page()
            .max_w(px(FORM_WIDTH))
            .child(self.page_header(
                self.page_title("局域网"),
                "自动列出同一网络里开着“允许远程控制”的电脑，不用填地址。",
                Some(rescan.into_any_element()),
            ))
            .child(list)
            // 找不到时的退路：手动填地址（广播被路由器拦掉、或者不在同一网段时用）
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .id("lan-manual-toggle")
                            .cursor_pointer()
                            .text_xs()
                            .text_color(c_ink_muted())
                            .hover(|s| s.text_color(c_ink()))
                            .child(if manual_open { "收起手动输入" } else { "找不到？手动输入地址" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.lan_manual_open = !this.lan_manual_open;
                                cx.notify();
                            })),
                    )
                    .when(manual_open, |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(10.0))
                                .child(div().flex_1().child(Input::new(&self.lan_input)))
                                .child(primary_btn(
                                    "lan-connect-ctrl",
                                    Some(IconName::MousePointer),
                                    "远程控制",
                                    cx.listener(move |this, _, _, cx| {
                                        let addr = this.lan_input.read(cx).value().to_string();
                                        this.backend.connect_lan(addr, p_ctrl.clone(), true);
                                        cx.notify();
                                    }),
                                ))
                                .child(soft_btn(
                                    "lan-connect-view",
                                    Some(IconName::Eye),
                                    "仅观看",
                                    cx.listener(move |this, _, _, cx| {
                                        let addr = this.lan_input.read(cx).value().to_string();
                                        this.backend.connect_lan(addr, p_view.clone(), false);
                                        cx.notify();
                                    }),
                                )),
                        )
                    }),
            )
            .child(self.render_preset_editor(
                "lan-preset",
                preset,
                PresetScope::Default,
                Arc::new(move |next| backend_p.update_settings(|s| s.default_preset = next)),
                cx,
            ))
    }

    // ─── 临时连接页：用对方给的临时连接码连一次，不配对 ─────────────────────

    pub(crate) fn render_temp_connect_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let preset = self.snap.ui_state.settings.default_preset.clone();
        let backend_p = self.backend.clone();
        let p_ctrl = preset.clone();
        let p_view = preset.clone();

        self.page()
            .max_w(px(FORM_WIDTH))
            .child(self.page_header(
                self.page_title("临时连接"),
                "不用配对，连一次就断。请对方在本机页上把“临时连接码”告诉你，连上前对方要点一次“允许”。两边都不会保存对方。",
                None,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(div().flex_1().child(Input::new(&self.temp_input)))
                    .child(primary_btn(
                        "temp-connect-ctrl",
                        Some(IconName::MousePointer),
                        "远程控制",
                        cx.listener(move |this, _, _, cx| {
                            let code = this.temp_input.read(cx).value().to_string();
                            this.backend.connect_temp(code, p_ctrl.clone(), true);
                            cx.notify();
                        }),
                    ))
                    .child(soft_btn(
                        "temp-connect-view",
                        Some(IconName::Eye),
                        "仅观看",
                        cx.listener(move |this, _, _, cx| {
                            let code = this.temp_input.read(cx).value().to_string();
                            this.backend.connect_temp(code, p_view.clone(), false);
                            cx.notify();
                        }),
                    )),
            )
            .child(self.render_preset_editor(
                "temp-preset",
                preset,
                PresetScope::Default,
                Arc::new(move |next| backend_p.update_settings(|s| s.default_preset = next)),
                cx,
            ))
    }

    // ─── 4. 网络诊断页（glass_03_doctor） ───────────────────────────────────

    pub(crate) fn render_diagnostics_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let copy_payload = match &self.snap.doctor {
            DoctorStatus::Done(rep) => Some(rep.to_string()),
            DoctorStatus::Error(err) => Some(err.clone()),
            _ => None,
        };
        let running = matches!(self.snap.doctor, DoctorStatus::Running);
        let local_id = self.snap.local_device_id.clone();
        let short_local = short_device_id(&local_id);

        let side = div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .when_some(copy_payload, |el, text| {
                el.child(soft_btn(
                    "copy-doctor",
                    Some(IconName::Copy),
                    "复制",
                    cx.listener(move |this, _, _, cx| this.copy_text(&text, "诊断报告", cx)),
                ))
            })
            .child(primary_btn(
                "run-doctor-btn",
                Some(IconName::RefreshCw),
                if running { "检测中…" } else { "重新检测" },
                cx.listener(|this, _, _, cx| {
                    this.backend.run_doctor();
                    cx.notify();
                }),
            ));

        self.page()
            .child(self.page_header(
                self.page_title("网络诊断"),
                "看看这台电脑的网络能不能和别的电脑直接连上。",
                Some(side.into_any_element()),
            ))
            .child(match &self.snap.doctor {
                DoctorStatus::Idle => tonal_block()
                    .text_sm()
                    .text_color(c_ink_sub())
                    .child("点击右上角「重新检测」开始网络诊断")
                    .into_any_element(),
                DoctorStatus::Running => tonal_block()
                    .bg(c_blue_soft())
                    .text_sm()
                    .text_color(c_blue())
                    .child("正在探测信令连通性、IPv6 与 NAT 映射类型…")
                    .into_any_element(),
                DoctorStatus::Error(err) => tonal_block()
                    .bg(c_rose_soft())
                    .text_sm()
                    .text_color(c_rose())
                    .child(format!("诊断失败：{err}"))
                    .into_any_element(),
                DoctorStatus::Done(rep) => {
                    let lan_str = if rep.lan_ips.is_empty() {
                        "无".to_string()
                    } else {
                        rep.lan_ips
                            .iter()
                            .map(|ip| ip.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    let has_v6 = rep.ipv6.is_some();
                    let v6_ip = rep.ipv6.map(|a| a.ip().to_string());

                    let (nat_ip, nat_ports, nat_kind, verdict_bg, verdict_fg, verdict_title, verdict_sub) =
                        match &rep.nat {
                            peerlink::doctor::Nat::Unknown { error } => (
                                "探测失败".to_string(),
                                "—".to_string(),
                                "未知".to_string(),
                                c_rose_soft(),
                                c_rose(),
                                "NAT 探测失败",
                                error.clone(),
                            ),
                            peerlink::doctor::Nat::Probed {
                                public_ip,
                                ports,
                                kind,
                            } => {
                                let (k_lbl, bg, fg, title, sub) = match kind {
                                    peerlink::punch::NatKind::Fixed => (
                                        "映射固定",
                                        c_green_soft(),
                                        c_green_text(),
                                        "适合 P2P 直连",
                                        if has_v6 {
                                            "映射固定型 NAT · 公网 IPv6 可用"
                                        } else {
                                            "映射固定型 NAT · 一般都能直连"
                                        },
                                    ),
                                    peerlink::punch::NatKind::SymmetricPredictable => (
                                        "对称型（端口有规律）",
                                        c_amber_soft(),
                                        c_amber_text(),
                                        "支持端口预测打洞",
                                        "对端为映射固定 NAT 时可直连",
                                    ),
                                    peerlink::punch::NatKind::SymmetricRandom => (
                                        "对称型（端口随机）",
                                        c_amber_soft(),
                                        c_amber_text(),
                                        "打洞要多等几秒",
                                        "对端为映射固定 NAT 时可直连",
                                    ),
                                };
                                (
                                    public_ip.to_string(),
                                    format!("端口 {ports:?}"),
                                    k_lbl.to_string(),
                                    bg,
                                    fg,
                                    title,
                                    sub.to_string(),
                                )
                            }
                        };

                    let value = |text: String| {
                        div().text_base().font_weight(FontWeight::SEMIBOLD).text_color(c_ink()).child(text)
                    };
                    let (signal_dot, signal) =
                        if rep.signaling_online { (c_green(), "已连接") } else { (c_rose(), "未连接") };
                    let signal =
                        div().flex().items_center().gap(px(7.0)).child(pixel_dot(6.0, signal_dot)).child(value(signal.into()));
                    let mut tiles = vec![
                        diag_tile(IconName::Server, "信令服务", signal, None),
                        diag_tile(IconName::Share2, "NAT 类型", value(nat_kind), Some(nat_ports)),
                        diag_tile(IconName::Globe, "IPv4", value(nat_ip), Some(format!("局域网 {lan_str}"))),
                        diag_tile(
                            IconName::Waypoints,
                            "IPv6",
                            value(if has_v6 { "可用" } else { "未分配" }.into()),
                            v6_ip,
                        ),
                    ];
                    // 宽屏一行四个，常规窗口两行各两个
                    let second = if self.wide { Vec::new() } else { tiles.split_off(2) };
                    let rows = [tiles, second]
                        .into_iter()
                        .filter(|row| !row.is_empty())
                        .map(|row| div().flex().gap(px(12.0)).children(row));

                    div()
                        .flex()
                        .flex_col()
                        .gap(px(14.0))
                        // 结论柔和色块（带像素角标）
                        .child(
                            div()
                                .relative()
                                .px(px(18.0))
                                .py(px(16.0))
                                .rounded(px(12.0))
                                .bg(verdict_bg)
                                .flex()
                                .items_center()
                                .gap(px(14.0))
                                .child(pixel_corner_ornament())
                                .child(icon_el(IconName::CircleCheck, 24.0, verdict_fg))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(verdict_fg)
                                                .child(verdict_title),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(c_ink_sub())
                                                .child(verdict_sub),
                                        ),
                                ),
                        )
                        .children(rows)
                        .into_any_element()
                }
            })
            // 底部安静本机设备 ID 行
            .child(
                div()
                    .pt(px(8.0))
                    .border_t_1()
                    .border_color(c_hairline())
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(c_ink_muted())
                            .child("本机设备 ID"),
                    )
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(6.0))
                            .bg(c_block())
                            .text_xs()
                            .text_color(c_ink_sub())
                            .child(short_local),
                    )
                    .child(
                        div()
                            .id("copy-doctor-id")
                            .p(px(4.0))
                            .rounded(px(6.0))
                            .hover(|s| s.bg(c_block()))
                            .cursor_pointer()
                            .child(icon_el(IconName::Copy, 13.0, c_ink_muted()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_text(&local_id, "本机设备 ID", cx);
                            })),
                    ),
            )
    }

    // ─── 5. 系统设置页（glass_05_settings） ─────────────────────────────────

    pub(crate) fn render_settings_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs: [(SettingsTab, &'static str); 5] = [
            (SettingsTab::General, "常规"),
            (SettingsTab::Media, "画面和声音"),
            (SettingsTab::Keyboard, "键盘"),
            (SettingsTab::Security, "安全"),
            (SettingsTab::About, "关于"),
        ];

        let tab_body: AnyElement = match self.settings_tab {
            SettingsTab::General => self.render_settings_general().into_any_element(),
            SettingsTab::Media => self.render_settings_media(cx).into_any_element(),
            SettingsTab::Keyboard => self.render_settings_keyboard().into_any_element(),
            SettingsTab::Security => self.render_settings_security(cx).into_any_element(),
            SettingsTab::About => self.render_settings_about(cx).into_any_element(),
        };

        let tab_bar = seg_track().children(tabs.into_iter().map(|(tab, label)| {
            let active = self.settings_tab == tab;
            seg_face(format!("set-tab-{tab:?}"), label, active, 14.0).on_click(cx.listener(move |this, _, _, cx| {
                this.settings_tab = tab;
                cx.notify();
            }))
        }));

        self.page()
            .max_w(px(FORM_WIDTH))
            .child(self.page_header(
                self.page_title("设置"),
                "按需要调整 GG远程",
                Some(tab_bar.into_any_element()),
            ))
            .child(tab_body)
    }

    /// 关于：版本号和第三方开源软件的版权说明。
    fn render_settings_about(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // 主要组件；完整清单（含 600 多个 Rust 库和全部许可全文）在 THIRD-PARTY-NOTICES.txt
        let components: [(&str, &str); 9] = [
            ("GStreamer 1.28.7", "LGPL-2.0-or-later"),
            ("GLib", "LGPL-2.1-or-later"),
            ("proxy-libintl", "LGPL-2.0-or-later"),
            ("Opus", "BSD-3-Clause"),
            ("libffi、ORC、PCRE2、zlib", "MIT、BSD、Zlib"),
            ("GPUI、gpui-kit", "Apache-2.0"),
            ("iroh、quinn、tokio", "MIT 或 Apache-2.0"),
            ("AMD AMF SDK 头文件", "MIT"),
            ("其余 Rust 开源库", "MIT、Apache-2.0、BSD 等"),
        ];
        let notices = platform::third_party_notices_path();

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            // 名称和版本
            .child(
                tonal_block()
                    .px(px(18.0))
                    .py(px(16.0))
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .child(img("logo/logo-square.png").size(px(40.0)).object_fit(ObjectFit::Contain))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(c_ink())
                                    .child("GG远程"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(c_ink_muted())
                                    .child(format!("版本 {}　·　低延迟远程桌面", env!("CARGO_PKG_VERSION"))),
                            ),
                    )
                    .when(cfg!(target_os = "windows"), |el| el.child(div().ml_auto().child(self.render_update_check(cx))))
                    .when(cfg!(target_os = "macos"), |el| el.child(
                        div().ml_auto().text_xs().text_color(c_ink_muted()).child("macOS · 手动更新"),
                    )),
            )
            // 第三方开源软件
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c_ink_muted())
                            .child("第三方开源软件"),
                    )
                    .child(
                        tonal_block()
                            .p(px(0.0))
                            .flex()
                            .flex_col()
                            .children(components.into_iter().enumerate().map(|(i, (name, license))| {
                                div()
                                    .px(px(16.0))
                                    .py(px(9.0))
                                    .when(i > 0, |el| el.border_t_1().border_color(c_hairline()))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .child(div().text_sm().text_color(c_ink()).child(name))
                                    .child(div().text_xs().text_color(c_ink_muted()).child(license))
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(c_ink_muted())
                            .child("这些软件的版权归各自的作者所有。按 LGPL 授权的运行库以独立 DLL 随程序分发，可以自行替换；源码获取方式和全部许可全文见完整的许可声明。"),
                    )
                    .child(div().flex().child(soft_btn(
                        "about-open-notices",
                        Some(IconName::FileText),
                        "查看完整许可声明",
                        cx.listener(move |this, _, _, cx| {
                            match &notices {
                                Some(path) => platform::open_file(path),
                                None => this.show_toast("找不到许可声明文件 THIRD-PARTY-NOTICES.txt"),
                            }
                            cx.notify();
                        }),
                    ))),
            )
    }

    /// 关于页右上角：新版本检查、更新进度和对应的按钮。
    fn render_update_check(&self, cx: &mut Context<Self>) -> impl IntoElement {
        use crate::update::UpdateStatus;
        let (text, color): (SharedString, Hsla) = match &self.update_status {
            UpdateStatus::NotChecked => ("".into(), c_ink_muted()),
            UpdateStatus::Checking => ("正在检查…".into(), c_ink_muted()),
            UpdateStatus::UpToDate => ("已是最新版本".into(), c_green_text()),
            UpdateStatus::Available(r) => (format!("发现新版本 {}", r.version).into(), c_blue()),
            UpdateStatus::Failed(_) => ("检查失败，请稍后重试".into(), c_rose()),
            UpdateStatus::Downloading { release, done, total } => (
                format!("正在下载 {}　{}", release.version, download_progress(*done, *total)).into(),
                c_blue(),
            ),
            UpdateStatus::Starting(_) => ("请在弹出的窗口里允许安装…".into(), c_blue()),
            UpdateStatus::Launched(_) => ("正在安装，程序即将退出…".into(), c_blue()),
            UpdateStatus::InstallFailed { reason, .. } => (format!("更新失败：{reason}").into(), c_rose()),
        };

        let mut buttons: Vec<AnyElement> = Vec::new();
        match &self.update_status {
            UpdateStatus::Checking | UpdateStatus::Downloading { .. } | UpdateStatus::Starting(_) | UpdateStatus::Launched(_) => {}
            UpdateStatus::Available(r) | UpdateStatus::InstallFailed { release: r, .. } => {
                let url = r.url.clone();
                let failed = matches!(self.update_status, UpdateStatus::InstallFailed { .. });
                if r.installer.is_some() {
                    buttons.push(
                        small_white_btn(
                            "about-update-notes",
                            IconName::ExternalLink,
                            if failed { "手动下载" } else { "更新说明" },
                            move |_, _, _| platform::open_url(&url),
                        )
                        .into_any_element(),
                    );
                    buttons.push(
                        primary_btn(
                            "about-update-install",
                            Some(IconName::ArrowUp),
                            if failed { "重试" } else { "立即更新" },
                            cx.listener(|this, _, _, cx| {
                                this.confirm_update = true;
                                cx.notify();
                            }),
                        )
                        .into_any_element(),
                    );
                } else {
                    // 发布里没有安装包或校验文件：只能去网页下载
                    buttons.push(
                        primary_btn("about-update-open", Some(IconName::ExternalLink), "前往下载", move |_, _, _| {
                            platform::open_url(&url)
                        })
                        .into_any_element(),
                    );
                }
            }
            _ => buttons.push(
                small_white_btn(
                    "about-update-check",
                    IconName::RefreshCw,
                    "检查更新",
                    cx.listener(|this, _, _, cx| {
                        this.update.check_now();
                        this.update_status = this.update.status();
                        cx.notify();
                    }),
                )
                .into_any_element(),
            ),
        }
        div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(div().max_w(px(280.0)).text_xs().text_color(color).child(text))
            .children(buttons)
    }

    /// 设备页上的“文件传输”按钮。对方报告过支持传文件才显示。
    /// 设备离线也能打开，看得到暂停着的任务。
    fn render_files_button(&self, device: &peerlink::Device, cx: &mut Context<Self>) -> Option<AnyElement> {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        if device.files {
            let id = device.id.to_string();
            return Some(
                tool_btn(
                    "btn-file-transfer",
                    IconName::ArrowRightLeft,
                    "文件传输",
                    self.wide,
                    cx.listener(move |this, _, window, cx| {
                        let display = window.display(cx).map(|d| d.id());
                        if let Err(err) = super::files::open(this.backend.clone(), &id, display, cx) {
                            diag::warn!("gui: cannot open file transfer window: {err:#}");
                            this.show_toast(format!("打不开文件传输：{err:#}"));
                        }
                        cx.notify();
                    }),
                )
                .into_any_element(),
            );
        }
        let _ = (device, cx);
        None
    }

    /// 安装时程序会退出：有没传完的文件传输任务时先问，用户不同意就不装。
    fn start_update(&mut self, release: crate::update::Release, cx: &mut Context<Self>) {
        #[cfg(target_os = "windows")]
        {
            let app = cx.weak_entity();
            super::files::confirm_leave(&self.backend, true, cx, move |cx| {
                let _ = app.update(cx, |this, cx| {
                    this.update.install(release);
                    this.update_status = this.update.status();
                    cx.notify();
                });
            });
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = cx;
            self.update.install(release);
            self.update_status = self.update.status();
        }
    }

    /// 自动更新的确认框：说明会发生什么，正在远程连接时提醒会断开。
    pub(crate) fn render_update_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let release = self.update_status.installable()?.clone();
        let size = release.installer.as_ref()?.size;
        let connected = self.snap.has_session();
        let url = release.url.clone();
        let size_text = if size > 0 { format!("（约 {:.0} MB）", size as f64 / 1_000_000.0) } else { String::new() };

        Some(
            div()
                .id("update-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0xe2e8f099))
                .flex()
                .items_center()
                .justify_center()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.confirm_update = false;
                    cx.notify();
                }))
                .child(
                    div()
                        .id("update-modal")
                        .w(px(420.0))
                        .p(px(24.0))
                        .rounded(px(16.0))
                        .bg(rgba(0xfffffff5))
                        .border_1()
                        .border_color(rgba(0x0f172a14))
                        .flex()
                        .flex_col()
                        .gap(px(14.0))
                        // 点框内不关闭
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_lg()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(c_ink())
                                        .child(format!("更新到 {}", release.version)),
                                )
                                .child(pixel_accent_bar()),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(c_ink_sub())
                                .child(format!(
                                    "将下载安装包{size_text}并自动安装，期间需要允许一次管理员权限。安装时 GG远程 会先退出，装完自动重新打开，设置和配对记录都会保留。"
                                )),
                        )
                        .when(connected, |el| {
                            el.child(
                                div()
                                    .px(px(12.0))
                                    .py(px(8.0))
                                    .rounded(px(8.0))
                                    .bg(c_amber_soft())
                                    .text_xs()
                                    .text_color(c_amber_text())
                                    .child("当前有远程连接，更新时会断开。"),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .id("update-modal-notes")
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(c_blue())
                                        .hover(|s| s.text_color(c_blue_hover()))
                                        .child("查看更新说明")
                                        .on_click(move |_, _, _| platform::open_url(&url)),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(10.0))
                                        .child(soft_btn(
                                            "update-modal-cancel",
                                            None,
                                            "取消",
                                            cx.listener(|this, _, _, cx| {
                                                this.confirm_update = false;
                                                cx.notify();
                                            }),
                                        ))
                                        .child(primary_btn(
                                            "update-modal-confirm",
                                            Some(IconName::ArrowUp),
                                            "立即更新",
                                            cx.listener(move |this, _, _, cx| {
                                                this.confirm_update = false;
                                                this.start_update(release.clone(), cx);
                                                cx.notify();
                                            }),
                                        )),
                                ),
                        ),
                ),
        )
    }

    fn render_settings_general(&self) -> impl IntoElement {
        let s = &self.snap.ui_state.settings;
        let b1 = self.backend.clone();
        let b2 = self.backend.clone();
        let b3 = self.backend.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            // 分组 1：基础开关
            .when(cfg!(target_os = "macos"), |el| {
                #[cfg(target_os = "macos")]
                let el = {
                    let b = self.backend.clone();
                    let tray = self.backend.clone();
                    el.child(tonal_block().p(px(0.0)).flex().flex_col()
                        .child(setting_toggle_row(
                            "mac-tray", IconName::Minimize2,
                            "关闭主窗口后继续在菜单栏运行", s.minimize_to_tray, false,
                            move |v| tray.update_settings(|st| st.minimize_to_tray = v),
                        ))
                        .child(setting_toggle_row(
                            "mac-keep-awake", IconName::Moon,
                            "共享期间保持屏幕唤醒（下次连接生效）", s.mac_keep_awake, true,
                            move |v| b.update_settings(|st| st.mac_keep_awake = v),
                        )))
                };
                el
            })
            .when(cfg!(target_os = "windows"), |el| el.child(
                tonal_block()
                    .p(px(0.0))
                    .flex()
                    .flex_col()
                    .child(setting_toggle_row(
                        "set-autostart",
                        IconName::Power,
                        "开机自启",
                        s.auto_start,
                        false,
                        move |v| b1.update_settings(|st| st.auto_start = v),
                    ))
                    .child(setting_toggle_row(
                        "set-prevent-sleep",
                        IconName::Moon,
                        "防止系统休眠",
                        s.prevent_sleep,
                        true,
                        move |v| b2.update_settings(|st| st.prevent_sleep = v),
                    ))
                    .child(setting_toggle_row(
                        "set-tray",
                        IconName::Minimize2,
                        "关闭时最小化到托盘",
                        s.minimize_to_tray,
                        true,
                        move |v| b3.update_settings(|st| st.minimize_to_tray = v),
                    )),
            ))
            // 分组 2：诊断日志
            .child(self.render_logs())
    }

    /// 诊断日志写在哪里、占多大。装了系统服务时服务另有一个目录。
    fn render_logs(&self) -> impl IntoElement {
        let keep = format!("保留 {} 天", diag::KEEP_DAYS);
        // 有一处读不到就不写总数，免得把一部分当成全部
        let summary = match self.logs.iter().map(|l| l.size).sum::<Option<u64>>() {
            Some(total) => format!("共 {}，{keep}", super::format_size(total)),
            None => keep,
        };
        tonal_block()
            .p(px(0.0))
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(16.0))
                    .py(px(13.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(icon_el(IconName::FileText, 16.0, c_ink_sub()))
                            .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(c_ink()).child("诊断日志")),
                    )
                    .child(div().text_xs().text_color(c_ink_muted()).child(summary)),
            )
            .children(self.logs.iter().enumerate().map(|(i, log)| {
                let dir = log.dir.clone();
                let size = log.size.map_or_else(|| "没有权限查看大小".to_owned(), super::format_size);
                div()
                    .px(px(16.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(c_hairline())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(div().text_sm().text_color(c_ink()).child(format!("{} · {size}", log.label)))
                            .child(div().text_xs().text_color(c_ink_muted()).truncate().child(dir.display().to_string())),
                    )
                    .child(
                        div()
                            .id(("open-logs-dir", i))
                            .flex_shrink_0()
                            .px(px(12.0))
                            .py(px(6.0))
                            .rounded(px(8.0))
                            .bg(c_card())
                            .hover(|s| s.bg(c_block_hover()))
                            .cursor_pointer()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c_ink())
                            .child("打开目录")
                            .on_click(move |_, _, _| platform::open_directory(&dir)),
                    )
            }))
    }

    fn render_settings_media(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = &self.snap.ui_state.settings;
        let b1 = self.backend.clone();
        let b4 = self.backend.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(self.render_preset_editor(
                "default-preset",
                s.default_preset.clone(),
                PresetScope::Default,
                Arc::new(move |next| b1.update_settings(|st| st.default_preset = next)),
                cx,
            ))
            .child(
                tonal_block()
                    .p(px(0.0))
                    .flex()
                    .flex_col()
                    .child(setting_toggle_row(
                        "set-toolbar-handle",
                        IconName::PanelTopOpen,
                        "工具条收成顶部小把手（点开，可左右拖动）",
                        s.toolbar_handle,
                        false,
                        move |v| b4.update_settings(|st| st.toolbar_handle = v),
                    )),
            )
            .child(self.render_network_sim())
    }

    /// 测试用的模拟网络：在本机模拟延迟、丢包和限速，体验不同网络下的表现。
    fn render_network_sim(&self) -> impl IntoElement {
        use stream_proto::netsim::{NetworkSim, loss_label};
        let sim = self.snap.network_sim;
        // 一行：名字在左，一排选项在右
        let row = |name: &'static str, choices: Vec<(String, bool, NetworkSim)>| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(div().text_sm().text_color(c_ink()).child(name))
                .child(seg_track().flex_wrap().children(choices.into_iter().enumerate().map(|(i, (label, active, next))| {
                    let b = self.backend.clone();
                    seg_item(format!("netsim-{name}-{i}"), label, active, move || b.set_network_sim(next))
                })))
        };
        let presets = NetworkSim::PRESETS.iter().enumerate()
            .map(|(i, (label, _))| (label.to_string(), sim.preset() == Some(i), sim.with_preset(i)))
            .collect();
        let delays = NetworkSim::DELAYS_MS.into_iter()
            .map(|ms| (if ms == 0 { "不加".into() } else { format!("{ms} ms") }, sim.delay_ms == ms, sim.with_delay(ms)))
            .collect();
        let losses = NetworkSim::LOSSES_PERMILLE.into_iter()
            .map(|l| (if l == 0 { "不丢".into() } else { loss_label(l) }, sim.loss_permille == l, sim.with_loss(l)))
            .collect();
        let limits = stream_client::window::BANDWIDTH_LIMITS.into_iter()
            .map(|(kbps, label)| (label.trim_end_matches(" Mbps").to_string(), sim.limit_kbps == kbps, NetworkSim { limit_kbps: kbps, ..sim }))
            .collect();
        let over = [("直接丢包", false), ("先排队", true)].into_iter()
            .map(|(label, queues)| (label.to_string(), sim.limit_queues == queues, NetworkSim { limit_queues: queues, ..sim }))
            .collect();

        tonal_block()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(icon_el(IconName::Activity, 16.0, c_ink_sub()))
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(c_ink()).child("模拟网络（测试）")),
            )
            .child(
                div().text_xs().text_color(c_ink_muted()).child(
                    "在本机模拟较差的网络，延迟会自然起伏，丢包时好时坏。对之后打开的远程窗口生效；窗口里也能随时在“画质”菜单中改。通过打洞连接时，同一台设备的文件传输走同一条线路，也会受影响。重启程序后恢复为不模拟。",
                ),
            )
            .child(row("网络类型", presets))
            .child(row("增加延迟", delays))
            .child(row("丢包率", losses))
            .child(row("限制带宽（Mbps）", limits))
            .when(sim.limit_kbps.is_some(), |el| el.child(row("超出带宽时", over)))
    }

    fn render_settings_keyboard(&self) -> impl IntoElement {
        let prefix = self.snap.ui_state.settings.shortcut_prefix;
        if cfg!(any(target_os = "windows", target_os = "macos")) {
            let hint = if cfg!(target_os = "macos") {
                "一次只启用一组；默认留出右 Option 输入特殊字符，与远端编辑器冲突时可切回旧组合"
            } else {
                "一次只启用一组；默认留出右 Alt 给 AltGr，与远端编辑器冲突时可切回旧组合"
            };
            div()
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(
                    tonal_block()
                        .px(px(16.0))
                        .py(px(12.0))
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.0))
                                        .child(icon_el(IconName::Keyboard, 16.0, c_ink_sub()))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(c_ink())
                                                .child("快捷键前缀"),
                                        ),
                                )
                                .child(seg_track().children(
                                    [ShortcutPrefix::CtrlLeftAlt, ShortcutPrefix::CtrlAltShift]
                                        .into_iter()
                                        .map(|p| {
                                            let b = self.backend.clone();
                                            seg_item(
                                                format!("shortcut-prefix-{}", p.to_u8()),
                                                p.platform_label(),
                                                prefix == p,
                                                move || {
                                                    b.update_settings(|st| st.shortcut_prefix = p);
                                                },
                                            )
                                        }),
                                )),
                        )
                        .child(div().text_xs().text_color(c_ink_muted()).child(hint)),
                )
                .child(render_shortcuts_block(prefix))
                .into_any_element()
        } else {
            render_shortcuts_block(prefix).into_any_element()
        }
    }

    fn render_settings_security(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = &self.snap.ui_state.settings;
        let idle = s.idle_disconnect_mins;
        let rotation = s.temp_code_rotation;
        let b_confirm = self.backend.clone();
        let devices = self.snap.devices.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .when(cfg!(any(target_os = "windows", target_os = "macos")), |el| el.child(
                tonal_block()
                    .p(px(0.0))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(16.0))
                            .py(px(12.0))
                            .border_t_1()
                            .border_color(c_hairline())
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(icon_el(IconName::Clock, 16.0, c_ink_sub()))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c_ink())
                                            .child("超时自动断开"),
                                    ),
                            )
                            .child(seg_track().children(
                                [(0u32, "关闭"), (15, "15 分"), (30, "30 分"), (60, "60 分")]
                                    .into_iter()
                                    .map(|(mins, label)| {
                                        let b = self.backend.clone();
                                        seg_item(
                                            format!("idle-{mins}"),
                                            label,
                                            idle == mins,
                                            move || {
                                                b.update_settings(|st| {
                                                    st.idle_disconnect_mins = mins;
                                                });
                                            },
                                        )
                                    }),
                            )),
                    ),
            ))
            // 临时连接码
            .when(cfg!(any(target_os = "windows", target_os = "macos")), |el| el.child(
                tonal_block()
                    .p(px(0.0))
                    .flex()
                    .flex_col()
                    .child(setting_toggle_row(
                        "set-temp-confirm",
                        IconName::Shield,
                        "临时连接需要我点“允许”",
                        s.temp_require_confirm,
                        false,
                        move |v| b_confirm.update_settings(|st| st.temp_require_confirm = v),
                    ))
                    .child(
                        div()
                            .px(px(16.0))
                            .py(px(12.0))
                            .border_t_1()
                            .border_color(c_hairline())
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(icon_el(IconName::Ticket, 16.0, c_ink_sub()))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c_ink())
                                            .child("临时连接码自动更换"),
                                    ),
                            )
                            .child(seg_track().children(
                                [
                                    TempCodeRotation::EachSession,
                                    TempCodeRotation::Daily,
                                    TempCodeRotation::Manual,
                                ]
                                .into_iter()
                                .map(|r| {
                                    let b = self.backend.clone();
                                    seg_item(
                                        format!("temp-rot-{}", r.label()),
                                        r.label(),
                                        rotation == r,
                                        move || {
                                            b.update_settings(|st| st.temp_code_rotation = r);
                                        },
                                    )
                                }),
                            )),
                    ),
            ))
            // 已信任设备列表
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c_ink_muted())
                            .child(format!("已信任设备 ({})", devices.len())),
                    )
                    .child(if devices.is_empty() {
                        tonal_block()
                            .text_xs()
                            .text_color(c_ink_muted())
                            .child("暂无已配对设备")
                            .into_any_element()
                    } else {
                        tonal_block()
                            .p(px(0.0))
                            .flex()
                            .flex_col()
                            .children(devices.into_iter().enumerate().map(|(i, d)| {
                                let id_str = d.id.to_string();
                                let short = short_device_id(&id_str);
                                let id_rm = id_str.clone();
                                div()
                                    .px(px(16.0))
                                    .py(px(11.0))
                                    .when(i > 0, |el| el.border_t_1().border_color(c_hairline()))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(10.0))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(c_ink())
                                                    .child(d.name),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(c_ink_muted())
                                                    .child(short),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("sec-rm-{id_str}")))
                                            .px(px(10.0))
                                            .py(px(4.0))
                                            .rounded(px(7.0))
                                            .bg(c_card())
                                            .hover(|s| s.bg(c_rose_soft()).text_color(c_rose()))
                                            .cursor_pointer()
                                            .text_xs()
                                            .text_color(c_ink_sub())
                                            .child("移除")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                if let Ok(r) = this.backend.unpair_device(&id_rm) {
                                                    this.show_toast(format!(
                                                        "已移除：{}",
                                                        r.name
                                                    ));
                                                    #[cfg(any(target_os = "windows", target_os = "macos"))]
                                                    super::files::close_window(&r.id.to_string(), cx);
                                                }
                                                cx.notify();
                                            })),
                                    )
                            }))
                            .into_any_element()
                    }),
            )
    }

    // ─── 6. 透明磨玻璃「添加设备」模态框（glass_04_pair_modal） ──────────────

    pub(crate) fn render_pair_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_show = self.pair_tab == PairTab::ShowCode;

        div()
            .absolute()
            .inset_0()
            .bg(rgba(0xe2e8f099))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(440.0))
                    .p(px(24.0))
                    .rounded(px(16.0))
                    .bg(rgba(0xfffffff5))
                    .border_1()
                    .border_color(rgba(0x0f172a14))
                    .flex()
                    .flex_col()
                    .gap(px(18.0))
                    // 标题行（带像素 P2P 桥接图示与品牌像素条）
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(10.0))
                                            .child(
                                                div()
                                                    .text_lg()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(c_ink())
                                                    .child("添加设备"),
                                            )
                                            .child(pixel_p2p_bridge(true)),
                                    )
                                    .child(
                                        div()
                                            .id("close-pair-modal")
                                            .size(px(28.0))
                                            .rounded(px(8.0))
                                            .hover(|s| s.bg(c_block()))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon_el(IconName::X, 16.0, c_ink_sub()))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_pair_modal(cx);
                                            })),
                                    ),
                            )
                            .child(pixel_accent_bar()),
                    )
                    // 双段切换
                    .child(
                        div()
                            .p(px(3.0))
                            .rounded(px(10.0))
                            .bg(c_seg_track())
                            .flex()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .id("pair-tab-show")
                                    .flex_1()
                                    .py(px(7.0))
                                    .rounded(px(8.0))
                                    .cursor_pointer()
                                    .bg(if is_show {
                                        c_card()
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .text_xs()
                                    .font_weight(if is_show {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if is_show { c_ink() } else { c_ink_sub() })
                                    .flex()
                                    .justify_center()
                                    .child("本机配对码")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pair_tab = PairTab::ShowCode;
                                        if matches!(
                                            this.snap.pair_listen,
                                            PairListenStatus::Idle | PairListenStatus::Error(_)
                                        ) {
                                            this.backend.start_pair_listen();
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("pair-tab-enter")
                                    .flex_1()
                                    .py(px(7.0))
                                    .rounded(px(8.0))
                                    .cursor_pointer()
                                    .bg(if !is_show {
                                        c_card()
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .text_xs()
                                    .font_weight(if !is_show {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::NORMAL
                                    })
                                    .text_color(if !is_show { c_ink() } else { c_ink_sub() })
                                    .flex()
                                    .justify_center()
                                    .child("输入对方配对码")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.pair_tab = PairTab::EnterCode;
                                        this.backend.cancel_pair_listen();
                                        cx.notify();
                                    })),
                            ),
                    )
                    // 页签内容
                    .child(if is_show {
                        match &self.snap.pair_listen {
                            PairListenStatus::Idle | PairListenStatus::Starting => div()
                                .py(px(28.0))
                                .rounded(px(12.0))
                                .bg(c_ice_block())
                                .flex()
                                .justify_center()
                                .text_xs()
                                .text_color(c_ink_sub())
                                .child("正在生成配对码…")
                                .into_any_element(),
                            PairListenStatus::Waiting { code, note, expires_at } => {
                                let code_copy = code.clone();
                                let left = expires_at.saturating_duration_since(std::time::Instant::now()).as_secs();
                                let countdown =
                                    format!("{}:{:02} 后过期，到时自动换新码", left / 60, left % 60);
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(14.0))
                                    .child(
                                        div()
                                            .relative()
                                            .px(px(18.0))
                                            .py(px(18.0))
                                            .rounded(px(12.0))
                                            .bg(c_ice_block())
                                            .flex()
                                            .flex_col()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(pixel_corner_ornament())
                                            .child(
                                                div()
                                                    .text_3xl()
                                                    .font_family("Consolas")
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(c_ink())
                                                    .child(code.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(c_ink_muted())
                                                    .child(countdown),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .gap(px(6.0))
                                            .child(pixel_dot(6.0, c_green()))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(c_ink_muted())
                                                    .child(
                                                        note.clone()
                                                            .unwrap_or_else(|| "等待对方输入…".into()),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(10.0))
                                            .child(
                                                div().flex_1().child(soft_btn(
                                                    "regen-pair-code",
                                                    None,
                                                    "重新生成",
                                                    cx.listener(|this, _, _, cx| {
                                                        this.backend.start_pair_listen();
                                                        cx.notify();
                                                    }),
                                                )),
                                            )
                                            .child(
                                                div().flex_1().child(primary_btn(
                                                    "copy-pair-code",
                                                    None,
                                                    "复制配对码",
                                                    cx.listener(move |this, _, _, cx| {
                                                        this.copy_text(&code_copy, "配对码", cx);
                                                    }),
                                                )),
                                            ),
                                    )
                                    .into_any_element()
                            }
                            PairListenStatus::Succeeded(name) => div()
                                .p(px(16.0))
                                .rounded(px(12.0))
                                .bg(c_green_soft())
                                .text_sm()
                                .text_color(c_green_text())
                                .child(format!("已配对：{name}"))
                                .into_any_element(),
                            PairListenStatus::Error(err) => div()
                                .flex()
                                .flex_col()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .p(px(12.0))
                                        .rounded(px(10.0))
                                        .bg(c_rose_soft())
                                        .text_xs()
                                        .text_color(c_rose())
                                        .child(err.clone()),
                                )
                                .child(primary_btn(
                                    "retry-pair-listen",
                                    None,
                                    "重试",
                                    cx.listener(|this, _, _, cx| {
                                        this.backend.start_pair_listen();
                                        cx.notify();
                                    }),
                                ))
                                .into_any_element(),
                        }
                    } else {
                        let joining = matches!(self.snap.pair_join, PairJoinStatus::Joining);
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(14.0))
                            .child(Input::new(&self.pair_code_input))
                            .when_some(
                                match &self.snap.pair_join {
                                    PairJoinStatus::Error(e) => {
                                        Some((c_rose_soft(), c_rose(), e.clone()))
                                    }
                                    PairJoinStatus::Succeeded(n) => Some((
                                        c_green_soft(),
                                        c_green_text(),
                                        format!("已配对：{n}"),
                                    )),
                                    _ => None,
                                },
                                |el, (bg, fg, msg)| {
                                    el.child(
                                        div()
                                            .p(px(10.0))
                                            .rounded(px(10.0))
                                            .bg(bg)
                                            .text_xs()
                                            .text_color(fg)
                                            .child(msg),
                                    )
                                },
                            )
                            .child(primary_btn(
                                "submit-pair-join",
                                None,
                                if joining { "配对中…" } else { "开始配对" },
                                cx.listener(|this, _, _, cx| {
                                    let code =
                                        this.pair_code_input.read(cx).value().to_string();
                                    this.backend.start_pair_join(code);
                                    cx.notify();
                                }),
                            ))
                            .into_any_element()
                    }),
            )
    }
}

fn diag_tile(
    icon: IconName,
    label: &'static str,
    value: impl IntoElement,
    sub: Option<String>,
) -> Div {
    tonal_block()
        .flex_1()
        .min_w_0()
        .p(px(16.0))
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(icon_el(icon, 17.0, c_ink_sub()))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.0))
                .child(div().text_xs().text_color(c_ink_muted()).child(label))
                .child(value)
                .when_some(sub, |el, s| {
                    el.child(div().text_xs().text_color(c_ink_muted()).child(s))
                }),
        )
}

fn setting_toggle_row(
    id: &'static str,
    icon: IconName,
    title: &'static str,
    checked: bool,
    top_divider: bool,
    on_change: impl Fn(bool) + 'static,
) -> impl IntoElement {
    div()
        .px(px(16.0))
        .py(px(13.0))
        .when(top_divider, |el| el.border_t_1().border_color(c_hairline()))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(icon_el(icon, 16.0, c_ink_sub()))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c_ink())
                        .child(title),
                ),
        )
        .child(
            Switch::new(id)
                .checked(checked)
                .color(c_blue())
                .on_click(move |val, _, _| on_change(*val)),
        )
}

fn render_shortcuts_block(prefix: ShortcutPrefix) -> impl IntoElement {
    let keys_for = |tail: &'static str| -> Vec<&'static str> {
        let mut keys = prefix.platform_mod_keys().to_vec();
        keys.push(tail);
        keys
    };
    let cycle_keys = keys_for("~");
    let slot_keys = keys_for("1～4");
    let control_keys = keys_for("Z");
    let settings_keys = keys_for("S");
    let pin_keys = keys_for("T");
    let full_keys = keys_for("F");
    let quit_keys = keys_for("Q");
    tonal_block()
        .p(px(0.0))
        .flex()
        .flex_col()
        .child(
            div()
                .px(px(16.0))
                .py(px(12.0))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(icon_el(IconName::Keyboard, 15.0, c_ink_sub()))
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c_ink())
                                .child("会话快捷键"),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(c_ink_muted())
                        .child("~ 为 Esc 下方键（无需按 Shift）· 1～4 为主键盘数字键"),
                ),
        )
        .child(shortcut_row(
            IconName::Monitor,
            "循环切换远端屏幕",
            &cycle_keys,
        ))
        .child(shortcut_row(
            IconName::Monitor,
            "直达远端屏 1～4",
            &slot_keys,
        ))
        .child(shortcut_row(
            IconName::ArrowLeftRight,
            "切换控制 / 仅观看",
            &control_keys,
        ))
        .when(cfg!(target_os = "macos"), |el| {
            el.child(shortcut_row(
                IconName::Settings,
                "串流设置",
                &settings_keys,
            ))
            .child(shortcut_row(
                IconName::PanelTopOpen,
                "固定 / 取消固定工具条",
                &pin_keys,
            ))
        })
        .child(shortcut_row(
            IconName::Maximize2,
            "进入 / 退出全屏",
            &full_keys,
        ))
        .child(shortcut_row(
            IconName::Unlink,
            "断开会话",
            &quit_keys,
        ))
}

fn shortcut_row(icon: IconName, label: &'static str, keys: &[&'static str]) -> impl IntoElement {
    div()
        .px(px(16.0))
        .py(px(11.0))
        .border_t_1()
        .border_color(c_hairline())
        .flex()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .child(icon_el(icon, 15.0, c_ink_sub()))
                .child(div().text_sm().text_color(c_ink()).child(label)),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.0))
                .children(keys.iter().map(|&k| {
                    div()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .bg(c_card())
                        .border_1()
                        .border_color(c_hairline())
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(c_ink_sub())
                        .child(k)
                })),
        )
}

fn lan_tag(label: &'static str, bg: Hsla, fg: Hsla) -> impl IntoElement {
    div()
        .px(px(7.0))
        .py(px(1.0))
        .rounded(px(5.0))
        .bg(bg)
        .text_xs()
        .text_color(fg)
        .child(label)
}

fn elapsed_label(secs: u64) -> String {
    if secs >= 3600 { format!("{}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60) }
    else { format!("{:02}:{:02}", secs / 60, secs % 60) }
}

#[cfg(test)]
mod tests {
    use super::short_encoder_name;

    /// 后台四种硬件编码器的说明都要认成“有硬编”，不可用的几种说明不能因为带着厂商名被认错。
    #[test]
    fn encoder_labels_are_recognized() {
        assert_eq!(short_encoder_name("NVIDIA NVENC 硬件编码"), ("NVIDIA NVENC", true));
        assert_eq!(short_encoder_name("AMD AMF 硬件编码"), ("AMD AMF", true));
        assert_eq!(short_encoder_name("Intel Quick Sync 硬件编码"), ("Intel Quick Sync", true));
        assert_eq!(short_encoder_name("Media Foundation 硬件编码"), ("Media Foundation", true));
        assert_eq!(short_encoder_name("当前平台仅作为控制端运行"), ("仅控制端", false));
        assert_eq!(
            short_encoder_name("未检测到可用硬件编码器（需要能硬件编码的显卡，核显也可以）"),
            ("未检测到硬编", false)
        );
        assert_eq!(short_encoder_name("主机编码不可用：加载 NVIDIA 插件失败"), ("未检测到硬编", false));
    }
}
