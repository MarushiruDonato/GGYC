//! GPUI 主窗口右侧各功能页与磨玻璃添加设备模态框（柔和现代浅色平面风）。

use std::sync::Arc;

use gpui_kit::{
    assets::IconName,
    component::{input::Input, switch::Switch},
    prelude::FluentBuilder as _,
    *,
};
use stream_client::{RouteKind, window::ShortcutPrefix};

use crate::{
    backend::{DeviceOnline, DoctorStatus, HostStatus, PairJoinStatus, PairListenStatus, StatusGroup},
    gui::{
        GgycApp, NavPage, PairTab, SettingsTab, c_amber, c_amber_soft, c_amber_text, c_block,
        c_block_hover, c_blue, c_blue_border, c_blue_hover, c_blue_soft, c_card, c_green,
        c_green_soft, c_green_text, c_hairline, c_ice_block, c_ink, c_ink_muted, c_ink_sub, c_rose,
        c_rose_hover, c_rose_soft, c_seg_track, c_violet, c_violet_soft, icon_el, status_colors,
        pixel::{
            pixel_accent_bar, pixel_corner_ornament, pixel_dot, pixel_monitor_badge,
            pixel_p2p_bridge, pixel_signal_bars,
        },
        platform_icon, seg_item, seg_track,
    },
    platform,
    state::TempCodeRotation,
};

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

fn route_dot_color(route: RouteKind) -> Hsla {
    match route {
        RouteKind::Lan => c_green(),
        RouteKind::WanDirect => c_blue(),
        RouteKind::Ipv6 => c_violet(),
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
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id: SharedString = id.into();
    div()
        .id(id)
        .size(px(32.0))
        .rounded(px(8.0))
        .bg(c_block())
        .hover(|s| s.bg(c_block_hover()))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .child(icon_el(icon, 15.0, c_ink_sub()))
        .on_click(on_click)
}

fn short_device_id(id: &str) -> String {
    if id.len() > 16 {
        format!("{}...{}", &id[..4], &id[id.len() - 4..])
    } else {
        id.to_string()
    }
}

impl GgycApp {
    // ─── 1. 本机被控页（glass_02_host） ──────────────────────────────────────

    #[cfg(target_os = "macos")]
    fn mac_host_permissions(&self) -> Div {
        use crate::backend::MacInputState;
        let backend = self.backend.clone();
        let audio = self.backend.clone();
        let input = self.snap.mac_input();
        let capture_hint = if media_mac::host::screen_access() {
            "已允许录屏。开启后已配对设备可直接连接，锁屏或退出应用会结束共享。"
        } else {
            "首次共享需允许录制屏幕。授权后如果系统提示，请重新打开 GG远程。"
        };
        let connected = matches!(self.snap.host_status, HostStatus::Controlled { .. });
        let (input_hint, hint_color) = match input {
            MacInputState::Off => (
                if connected { "当前仅可观看。开启并授权后会断开连接，请从对方电脑重连。" }
                else { "当前仅可观看。开启后还需允许 GG远程 使用辅助功能。" },
                c_ink_muted(),
            ),
            MacInputState::NeedsPermission => (
                "仅可观看。点“辅助功能”允许 GG远程，授权后请从对方电脑重连。",
                c_amber_text(),
            ),
            MacInputState::Ready => (
                if connected { "辅助功能已授权。关闭键鼠控制会断开当前连接。" }
                else { "辅助功能已授权。请在对方电脑上选择“远程控制”。" },
                c_green_text(),
            ),
        };
        div().flex().flex_col().gap(px(12.0))
            .child(div().flex().items_center().gap(px(12.0))
                .child(div().flex_1().text_xs().text_color(c_ink_muted()).child(capture_hint))
                .child(small_white_btn("mac-screen-permission", IconName::Settings, "录屏权限", |_, _, _| {
                    platform::open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture");
                })))
            .child(tonal_block().flex().items_center().gap(px(12.0))
                .child(div().flex_1().flex().flex_col().gap(px(4.0))
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(c_ink()).child("允许远程操作键鼠"))
                    .child(div().text_xs().text_color(hint_color).child(input_hint)))
                .child(small_white_btn("mac-input-permission", IconName::Settings, "辅助功能", |_, _, _| {
                    platform::open_accessibility_settings();
                }))
                .child(Switch::new("mac-host-input").checked(input != MacInputState::Off).color(c_blue())
                    .on_click(move |value, _, _| backend.set_mac_input(*value))))
            .child(tonal_block().flex().items_center().gap(px(12.0))
                .child(div().flex_1().flex().flex_col().gap(px(4.0))
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(c_ink()).child("共享系统声音"))
                    .child(div().text_xs().text_color(c_ink_muted())
                        .child("对方打开声音后可听到这台 Mac 的系统音频，不含麦克风和 GG远程 播放的声音。")))
                .child(Switch::new("mac-host-audio").checked(self.snap.ui_state.settings.mac_share_audio).color(c_blue())
                    .on_click(move |value, _, _| audio.update_settings(|s| s.mac_share_audio = *value))))
    }

    pub(crate) fn render_local_host_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = &self.snap.ui_state.settings;
        let allow_host = settings.allow_host;
        let selected_mon = settings.host_monitor;
        let device_id = self.snap.local_device_id.clone();
        let short_id = short_device_id(&device_id);
        let backend_sw = self.backend.clone();
        #[cfg(target_os = "macos")]
        let view_only = self.snap.mac_input() != crate::backend::MacInputState::Ready;
        #[cfg(not(target_os = "macos"))]
        let view_only = false;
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

        let monitors = self.snap.monitors.clone();
        let (enc_name, enc_ok) = if cfg!(target_os = "macos") {
            (self.snap.encoder_label.as_str(), self.snap.encoder_label == "VideoToolbox")
        } else {
            short_encoder_name(&self.snap.encoder_label)
        };

        div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .max_w(px(740.0))
            // 顶部标题行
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
                                    .text_xl()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(c_ink())
                                    .child(self.snap.local_name.clone()),
                            )
                            .child(
                                div()
                                    .px(px(10.0))
                                    .py(px(3.0))
                                    .rounded_full()
                                    .bg(badge_bg)
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(badge_fg)
                                    .child(badge_label),
                            ),
                    )
                    .child(soft_btn(
                        "local-add-device",
                        Some(IconName::Plus),
                        "配对",
                        cx.listener(|this, _, _, cx| {
                            this.open_pair_modal(PairTab::ShowCode, cx);
                        }),
                    )),
            )
            // 允许远程控制总开关柔和块（带像素角标点缀）
            .child(
                tonal_block()
                    .relative()
                    .px(px(18.0))
                    .py(px(16.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(pixel_corner_ornament())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c_ink())
                                    .child(if cfg!(target_os = "macos") { "允许共享这台 Mac 的屏幕" } else { "允许远程控制" }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(c_ink_muted())
                                    .child(status_line),
                            ),
                    )
                    .when(cfg!(any(target_os = "windows", target_os = "macos")), |el| {
                        el.child(
                            Switch::new("local-host-master-switch")
                                .checked(allow_host)
                                .color(c_blue())
                                .on_click(move |checked, _, _| {
                                    let v = *checked;
                                    backend_sw.set_host_enabled(v);
                                }),
                        )
                    }),
            )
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
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(icon_square_btn(
                                    "temp-code-eye",
                                    if show_temp { IconName::EyeOff } else { IconName::Eye },
                                    cx.listener(|this, _, _, cx| {
                                        this.show_temp_code = !this.show_temp_code;
                                        cx.notify();
                                    }),
                                ))
                                .child(icon_square_btn(
                                    "temp-code-copy",
                                    IconName::Copy,
                                    cx.listener(move |this, _, _, cx| {
                                        this.copy_text(&code, "临时连接码", cx);
                                    }),
                                ))
                                .child(icon_square_btn(
                                    "temp-code-rotate",
                                    IconName::RefreshCw,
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
                                            if c.is_probe { "正在测速" } else if view_only { "正在观看" } else { "正在控制" },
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
            // 采集屏幕（极简扁平编号瓷砖）
            .when(cfg!(any(target_os = "windows", target_os = "macos")), |el| el.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(c_ink())
                                    .child("采集屏幕"),
                            )
                            .child(
                                div()
                                    .id("refresh-monitors")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(7.0))
                                    .hover(|s| s.bg(c_block()))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(icon_el(IconName::RefreshCw, 12.0, c_ink_muted()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(c_ink_sub())
                                            .child("刷新"),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.backend.refresh_monitors();
                                        this.show_toast("已刷新显示器列表");
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(10.0))
                            // 自动主屏瓷砖
                            .child({
                                let active = selected_mon < 0;
                                let b = self.backend.clone();
                                div()
                                    .id("host-mon-auto")
                                    .relative()
                                    .flex_1()
                                    .min_w(px(140.0))
                                    .py(px(16.0))
                                    .px(px(14.0))
                                    .rounded(px(12.0))
                                    .bg(if active { c_blue_soft() } else { c_block() })
                                    .border_1()
                                    .border_color(if active {
                                        c_blue_border()
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .hover(|s| if active { s } else { s.bg(c_block_hover()) })
                                    .cursor_pointer()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(8.0))
                                    .on_click(move |_, _, _| {
                                        b.update_settings(|s| s.host_monitor = -1);
                                    })
                                    .when(active, |el| el.child(pixel_corner_ornament()))
                                    .child(pixel_monitor_badge("AUTO", active))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c_ink())
                                            .child("自动主屏"),
                                    )
                            })
                            // 各物理显示器瓷砖
                            .children(monitors.into_iter().map(|m| {
                                let idx = m.index as i32;
                                let active = selected_mon == idx;
                                let b = self.backend.clone();
                                let num_str = format!("{}", m.index + 1);
                                let role_str = if m.is_primary { "主屏" } else { "副屏" };
                                let res_str = format!("{} × {}", m.width, m.height);

                                div()
                                    .id(SharedString::from(format!("host-mon-{idx}")))
                                    .relative()
                                    .flex_1()
                                    .min_w(px(140.0))
                                    .py(px(16.0))
                                    .px(px(14.0))
                                    .rounded(px(12.0))
                                    .bg(if active { c_blue_soft() } else { c_block() })
                                    .border_1()
                                    .border_color(if active {
                                        c_blue_border()
                                    } else {
                                        gpui_kit::transparent_black()
                                    })
                                    .hover(|s| if active { s } else { s.bg(c_block_hover()) })
                                    .cursor_pointer()
                                    .flex()
                                    .flex_col()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(6.0))
                                    .on_click(move |_, _, _| {
                                        b.update_settings(|s| s.host_monitor = idx);
                                    })
                                    .when(active, |el| el.child(pixel_corner_ornament()))
                                    .child(pixel_monitor_badge(num_str, active))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c_ink())
                                            .child(role_str),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(c_ink_muted())
                                            .child(res_str),
                                    )
                            })),
                    ),
            ))
            // 底部三列极简状态块：设备 ID / 硬件编码 / 运行权限
            .child(
                div()
                    .flex()
                    .gap(px(10.0))
                    .child(
                        tonal_block()
                            .flex_1()
                            .p(px(14.0))
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(c_ink_muted())
                                    .child("设备 ID"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c_ink())
                                            .truncate()
                                            .child(short_id),
                                    )
                                    .child(
                                        div()
                                            .id("copy-local-id")
                                            .p(px(4.0))
                                            .rounded(px(6.0))
                                            .hover(|s| s.bg(c_block_hover()))
                                            .cursor_pointer()
                                            .child(icon_el(IconName::Copy, 13.0, c_ink_muted()))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.copy_text(&device_id, "本机设备 ID", cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        tonal_block()
                            .flex_1()
                            .p(px(14.0))
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(c_ink_muted())
                                    .child("硬件编码"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(7.0))
                                    .child(pixel_dot(6.0, if enc_ok { c_green() } else { c_amber() }))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(c_ink())
                                            .truncate()
                                            .child(enc_name.to_owned()),
                                    ),
                            ),
                    )
                    .when(cfg!(target_os = "windows"), |el| {
                        let (dot, txt) = if self.snap.is_elevated {
                            (c_green(), "管理员权限")
                        } else {
                            (c_amber(), "常规权限")
                        };
                        el.child(
                            tonal_block()
                                .flex_1()
                                .p(px(14.0))
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(c_ink_muted())
                                        .child("运行权限"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(7.0))
                                        .child(pixel_dot(6.0, dot))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(c_ink())
                                                .child(txt),
                                        ),
                                ),
                        )
                    }),
            )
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

        let route_summary = match (meta.last_route, meta.last_rtt_ms) {
            (Some(r), Some(ms)) => format!("{} · {:.1} ms", r.label(), ms),
            (Some(r), None) => r.label().to_string(),
            _ => "尚未连接".to_string(),
        };
        let punch_summary = match (meta.last_route, meta.last_punch_rounds) {
            (Some(RouteKind::Lan), _) => "直连 · 无需打洞".to_string(),
            (_, Some(n)) => format!("第 {n} 轮打通"),
            _ => "尚未连接".to_string(),
        };

        div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .max_w(px(740.0))
            // 顶部标题与精简操作图标
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(if is_renaming {
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .flex_1()
                            .child(div().w(px(240.0)).child(Input::new(&self.rename_input)))
                            .child(primary_btn(
                                "save-rename",
                                None,
                                "保存",
                                cx.listener(move |this, _, _, cx| {
                                    let new_name =
                                        this.rename_input.read(cx).value().to_string();
                                    match this
                                        .backend
                                        .rename_device(dev_for_rename.clone(), &new_name)
                                    {
                                        Ok(saved) => {
                                            this.renaming_device = None;
                                            this.show_toast(format!("已改名为：{saved}"));
                                        }
                                        Err(err) => {
                                            this.show_toast(format!("改名失败：{err:#}"));
                                        }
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
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(c_ink())
                                    .child(device.name.clone()),
                            )
                            .child(
                                div()
                                    .px(px(9.0))
                                    .py(px(3.0))
                                    .rounded_full()
                                    .bg(on_bg)
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(pixel_dot(6.0, on_dot))
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(on_fg)
                                            .child(on_label),
                                    ),
                            )
                            .when_some(device.platform, |el, platform| {
                                el.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .child(icon_el(platform_icon(Some(platform)), 13.0, c_ink_muted()))
                                        .child(div().text_xs().text_color(c_ink_sub()).child(platform.label())),
                                )
                            })
                            .child(
                                div()
                                    .w(px(1.0))
                                    .h(px(14.0))
                                    .bg(c_hairline()),
                            )
                            .child(
                                div()
                                    .id("copy-peer-id")
                                    .px(px(6.0))
                                    .py(px(3.0))
                                    .rounded(px(6.0))
                                    .hover(|s| s.bg(c_block()))
                                    .cursor_pointer()
                                    .flex()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(c_ink_muted())
                                            .child(short_id),
                                    )
                                    .child(icon_el(IconName::Copy, 12.0, c_ink_muted()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.copy_text(&id_for_copy, "设备 ID", cx);
                                    })),
                            )
                            .into_any_element()
                    })
                    .when(!is_renaming, |el| {
                        let name_init = device.name.clone();
                        let id_init = device_id.clone();
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(icon_square_btn(
                                    "start-rename",
                                    IconName::Pencil,
                                    cx.listener(move |this, _, window, cx| {
                                        this.renaming_device = Some(id_init.clone());
                                        this.device_more_open = false;
                                        this.rename_input.update(cx, |s, cx| {
                                            s.set_value(name_init.clone(), window, cx);
                                        });
                                        cx.notify();
                                    }),
                                ))
                                .child(icon_square_btn(
                                    "device-more-btn",
                                    IconName::Ellipsis,
                                    cx.listener(|this, _, _, cx| {
                                        this.device_more_open = !this.device_more_open;
                                        if !this.device_more_open {
                                            this.confirm_unpair = None;
                                        }
                                        cx.notify();
                                    }),
                                )),
                        )
                    }),
            )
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
                                            #[cfg(target_os = "windows")]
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
                // 主操作按钮：远程控制 / 仅观看
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .when(session.is_none(), |el| {
                            el.child(primary_btn(
                                "btn-remote-control",
                                Some(IconName::MousePointer),
                                "远程控制",
                                cx.listener(move |this, _, _, cx| {
                                    this.backend.connect_device(dev_for_ctrl.clone(), true);
                                    cx.notify();
                                }),
                            ))
                            .child(soft_btn(
                                "btn-view-only",
                                Some(IconName::Eye),
                                "仅观看",
                                cx.listener(move |this, _, _, cx| {
                                    this.backend.connect_device(dev_for_view.clone(), false);
                                    cx.notify();
                                }),
                            ))
                        })
                        .when_some(session, |el, session| {
                            el.child(primary_btn(
                                "btn-show-session",
                                Some(IconName::Monitor),
                                "返回会话",
                                move |_, _, _| session.activate(),
                            ))
                        })
                        .children(self.render_files_button(&device, cx))
                        .child(soft_btn(
                            "btn-link-test",
                            Some(IconName::Activity),
                            "网络测试",
                            cx.listener(move |this, _, _, cx| {
                                this.backend.start_link_test(dev_for_test.clone());
                                cx.notify();
                            }),
                        )),
                )
                // 双列柔和无框遥测块：上次线路 / 连接方式
                .child(
                    div()
                        .flex()
                        .gap(px(12.0))
                        .child(
                            tonal_block()
                                .flex_1()
                                .p(px(14.0))
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(pixel_dot(
                                                    6.0,
                                                    meta.last_route
                                                        .map_or(rgb(0xcbd5e1).into(), route_dot_color),
                                                ))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(c_ink_muted())
                                                        .child("上次线路"),
                                                ),
                                        )
                                        .child(pixel_signal_bars(meta.last_rtt_ms)),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c_ink())
                                        .child(route_summary),
                                ),
                        )
                        .child(
                            tonal_block()
                                .flex_1()
                                .p(px(14.0))
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(icon_el(IconName::Link2, 13.0, c_ink_muted()))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(c_ink_muted())
                                                        .child("连接方式"),
                                                ),
                                        )
                                        .child(pixel_p2p_bridge(matches!(online, DeviceOnline::Available | DeviceOnline::Connected))),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c_ink())
                                        .child(punch_summary),
                                ),
                        ),
                )
                // 预设（直接平铺展示，无需二级点击）
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(c_ink())
                                .child("预设"),
                        )
                        .child(self.render_preset_editor(
                            "dev-preset",
                            preset,
                            Arc::new(move |next| {
                                backend_preset.set_device_preset(&id_for_preset, next);
                            }),
                        )),
                )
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

        div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .max_w(px(740.0))
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(c_ink())
                                    .child("局域网"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(c_ink_muted())
                                    .child("自动列出同一网络里开着“允许远程控制”的电脑，不用填地址。"),
                            ),
                    )
                    .child(
                        div()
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
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(c_ink_sub())
                                    .child(if scanning { "查找中…" } else { "重新查找" }),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.backend.scan_lan();
                                cx.notify();
                            })),
                    ),
            )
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
            // 预设块
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c_ink())
                            .child("预设"),
                    )
                    .child(self.render_preset_editor(
                        "lan-preset",
                        preset,
                        Arc::new(move |next| {
                            backend_p.update_settings(|s| s.default_preset = next);
                        }),
                    )),
            )
    }

    // ─── 临时连接页：用对方给的临时连接码连一次，不配对 ─────────────────────

    pub(crate) fn render_temp_connect_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let preset = self.snap.ui_state.settings.default_preset.clone();
        let backend_p = self.backend.clone();
        let p_ctrl = preset.clone();
        let p_view = preset.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .max_w(px(740.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .text_color(c_ink())
                            .child("临时连接"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(c_ink_muted())
                            .child("不用配对，连一次就断。请对方在本机页上把“临时连接码”告诉你，连上前对方要点一次“允许”。两边都不会保存对方。"),
                    ),
            )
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
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(c_ink())
                            .child("预设"),
                    )
                    .child(self.render_preset_editor(
                        "temp-preset",
                        preset,
                        Arc::new(move |next| {
                            backend_p.update_settings(|s| s.default_preset = next);
                        }),
                    )),
            )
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

        div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .max_w(px(740.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .text_color(c_ink())
                            .child("网络诊断"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .when_some(copy_payload, |el, text| {
                                el.child(soft_btn(
                                    "copy-doctor",
                                    Some(IconName::Copy),
                                    "复制",
                                    cx.listener(move |this, _, _, cx| {
                                        this.copy_text(&text, "诊断报告", cx);
                                    }),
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
                            )),
                    ),
            )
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
                    let v6_ip = rep
                        .ipv6
                        .map_or("未分配".to_string(), |a| a.ip().to_string());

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
                                            "映射固定型 NAT · 对端非随机对称时可直连"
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
                                        c_rose_soft(),
                                        c_rose(),
                                        "公网打洞受限",
                                        "端口随机分配，建议优先使用 IPv6 或局域网直连",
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
                        // 2×2 无框柔和遥测块
                        .child(
                            div()
                                .flex()
                                .gap(px(12.0))
                                .child(diag_tile(
                                    IconName::Server,
                                    "信令服务",
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(7.0))
                                        .child(div().size(px(6.5)).rounded_full().bg(
                                            if rep.signaling_online {
                                                c_green()
                                            } else {
                                                c_rose()
                                            },
                                        ))
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(c_ink())
                                                .child(if rep.signaling_online {
                                                    "已连接"
                                                } else {
                                                    "未连接"
                                                }),
                                        ),
                                    None,
                                ))
                                .child(diag_tile(
                                    IconName::Share2,
                                    "NAT 类型",
                                    div()
                                        .text_base()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c_ink())
                                        .child(nat_kind),
                                    Some(nat_ports),
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(12.0))
                                .child(diag_tile(
                                    IconName::Globe,
                                    "IPv4",
                                    div()
                                        .text_base()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c_ink())
                                        .child(nat_ip),
                                    Some(format!("局域网 {lan_str}")),
                                ))
                                .child(diag_tile(
                                    IconName::Waypoints,
                                    "IPv6",
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(c_ink())
                                                .truncate()
                                                .child(v6_ip),
                                        )
                                        .when(has_v6, |el| {
                                            el.child(
                                                div()
                                                    .px(px(7.0))
                                                    .py(px(2.0))
                                                    .rounded_full()
                                                    .bg(c_violet_soft())
                                                    .text_xs()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(c_violet())
                                                    .child("可用"),
                                            )
                                        }),
                                    None,
                                )),
                        )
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
            (SettingsTab::Media, "画面"),
            (SettingsTab::Keyboard, "键盘"),
            (SettingsTab::Security, "安全"),
            (SettingsTab::About, "关于"),
        ];

        let tab_body: AnyElement = match self.settings_tab {
            SettingsTab::General => self.render_settings_general().into_any_element(),
            SettingsTab::Media => self.render_settings_media().into_any_element(),
            SettingsTab::Keyboard => self.render_settings_keyboard().into_any_element(),
            SettingsTab::Security => self.render_settings_security(cx).into_any_element(),
            SettingsTab::About => self.render_settings_about(cx).into_any_element(),
        };

        div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .max_w(px(740.0))
            // 标题 + 右对齐四分段胶囊页签
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::BOLD)
                            .text_color(c_ink())
                            .child("设置"),
                    )
                    .child(
                        seg_track().children(tabs.into_iter().map(|(tab, label)| {
                            let active = self.settings_tab == tab;
                            div()
                                .id(SharedString::from(format!("set-tab-{tab:?}")))
                                .px(px(14.0))
                                .py(px(5.0))
                                .rounded(px(7.0))
                                .cursor_pointer()
                                .bg(if active {
                                    c_card()
                                } else {
                                    gpui_kit::transparent_black()
                                })
                                .text_xs()
                                .font_weight(if active {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if active { c_ink() } else { c_ink_sub() })
                                .hover(|s| if active { s } else { s.bg(rgba(0xffffff77)) })
                                .child(label)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.settings_tab = tab;
                                    cx.notify();
                                }))
                        })),
                    ),
            )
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
        #[cfg(target_os = "windows")]
        if device.files {
            let id = device.id.to_string();
            return Some(
                soft_btn(
                    "btn-file-transfer",
                    Some(IconName::ArrowRightLeft),
                    "文件传输",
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
        let logs_dir = self.snap.logs_dir.clone();
        let logs_short = logs_dir
            .file_name()
            .map(|f| {
                let parent = logs_dir.parent().and_then(|p| p.file_name()).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
                format!(".../{parent}/{}", f.to_string_lossy())
            })
            .unwrap_or_else(|| logs_dir.display().to_string());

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
            // 分组 2：会话快捷键速览（平铺键帽）
            .child(render_shortcuts_block(s.shortcut_prefix))
            // 分组 3：诊断日志目录
            .child(
                tonal_block()
                    .px(px(16.0))
                    .py(px(12.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(icon_el(IconName::FileText, 16.0, c_ink_sub()))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(c_ink())
                                    .child("诊断日志"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(c_ink_muted())
                                    .child(logs_short),
                            ),
                    )
                    .child(
                        div()
                            .id("open-logs-dir")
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
                            .on_click(move |_, _, _| {
                                platform::open_directory(&logs_dir);
                            }),
                    ),
            )
    }

    fn render_settings_media(&self) -> impl IntoElement {
        let s = &self.snap.ui_state.settings;
        let b1 = self.backend.clone();
        let b4 = self.backend.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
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
                            .child("新连接默认预设"),
                    )
                    .child(self.render_preset_editor(
                        "default-preset",
                        s.default_preset.clone(),
                        Arc::new(move |next| {
                            b1.update_settings(|st| st.default_preset = next);
                        }),
                    )),
            )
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
    }

    fn render_settings_keyboard(&self) -> impl IntoElement {
        let prefix = self.snap.ui_state.settings.shortcut_prefix;
        if cfg!(target_os = "windows") {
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
                                                p.label(),
                                                prefix == p,
                                                move || {
                                                    b.update_settings(|st| st.shortcut_prefix = p);
                                                },
                                            )
                                        }),
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(c_ink_muted())
                                .child("一次只启用一组；默认留出右 Alt 给 AltGr，与远端编辑器冲突时可切回旧组合"),
                        ),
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
                                                    #[cfg(target_os = "windows")]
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
) -> impl IntoElement {
    tonal_block()
        .flex_1()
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
        let mut keys = prefix.mod_keys().to_vec();
        keys.push(tail);
        keys
    };
    let cycle_keys = keys_for("~");
    let slot_keys = keys_for("1～4");
    let control_keys = keys_for("Z");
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
                .when(!cfg!(target_os = "macos"), |el| {
                    el.child(
                        div()
                            .text_xs()
                            .text_color(c_ink_muted())
                            .child("~ 为 Esc 下方键（无需按 Shift）· 1～4 为主键盘数字键"),
                    )
                }),
        )
        .when(!cfg!(target_os = "macos"), |el| {
            el.child(shortcut_row(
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
        })
        .when(cfg!(target_os = "macos"), |el| {
            el.child(shortcut_row(
                IconName::ArrowLeftRight,
                "切换控制 / 仅观看",
                &["Ctrl", "Option", "Shift", "Z"],
            ))
            .child(shortcut_row(
                IconName::Settings,
                "串流设置",
                &["Ctrl", "Option", "Shift", "S"],
            ))
            .child(shortcut_row(
                IconName::PanelTopOpen,
                "固定 / 取消固定工具条",
                &["Ctrl", "Option", "Shift", "T"],
            ))
            .child(shortcut_row(
                IconName::Maximize2,
                "进入 / 退出全屏",
                &["Ctrl", "Option", "Shift", "F"],
            ))
            .child(shortcut_row(
                IconName::Unlink,
                "断开会话",
                &["Ctrl", "Option", "Shift", "Q"],
            ))
        })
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
