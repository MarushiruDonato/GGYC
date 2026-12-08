//! GPUI 主窗口右侧各功能页与磨玻璃添加设备模态框（柔和现代浅色平面风）。

use std::sync::Arc;

use gpui_kit::{
    assets::IconName,
    component::{input::Input, switch::Switch},
    prelude::FluentBuilder as _,
    *,
};
use stream_client::RouteKind;

use crate::{
    backend::{DeviceOnline, DoctorStatus, HostStatus, PairJoinStatus, PairListenStatus},
    gui::{
        GgycApp, NavPage, PairTab, SettingsTab, c_amber, c_amber_soft, c_amber_text, c_block,
        c_block_hover, c_blue, c_blue_border, c_blue_hover, c_blue_soft, c_card, c_green,
        c_green_soft, c_green_text, c_hairline, c_ice_block, c_ink, c_ink_muted, c_ink_sub, c_rose,
        c_rose_hover, c_rose_soft, c_seg_track, c_violet, c_violet_soft, icon_el,
        pixel::{
            pixel_accent_bar, pixel_corner_ornament, pixel_dot, pixel_monitor_badge,
            pixel_p2p_bridge, pixel_signal_bars,
        },
        seg_item, seg_track,
    },
    platform,
    state::{SessionRecord, format_duration, format_relative_time},
};

fn tonal_block() -> Div {
    div().p(px(16.0)).rounded(px(12.0)).bg(c_block())
}

fn route_dot_color(route: RouteKind) -> Hsla {
    match route {
        RouteKind::Lan => c_green(),
        RouteKind::WanDirect => c_blue(),
        RouteKind::Ipv6 => c_violet(),
    }
}

fn short_encoder_name(raw: &str) -> (&'static str, bool) {
    if raw.contains("NVIDIA") || raw.contains("NVENC") {
        ("NVIDIA NVENC", true)
    } else if raw.contains("AMD") || raw.contains("AMF") {
        ("AMD AMF", true)
    } else if raw.contains("控制端") {
        ("仅控制端", false)
    } else {
        ("未检测到硬编", false)
    }
}

fn primary_btn(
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

fn soft_btn(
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

fn danger_btn(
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

    pub(crate) fn render_local_host_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = &self.snap.ui_state.settings;
        let allow_host = settings.allow_host;
        let selected_mon = settings.host_monitor;
        let device_id = self.snap.local_device_id.clone();
        let short_id = short_device_id(&device_id);
        let backend_sw = self.backend.clone();

        let (badge_bg, badge_fg, badge_label, status_line, controlled) =
            match &self.snap.host_status {
                HostStatus::Listening {
                    lan_addr,
                    p2p_online,
                } => (
                    c_green_soft(),
                    c_green_text(),
                    "等待连接".to_string(),
                    format!(
                        "{lan_addr}  ·  {}",
                        if *p2p_online { "P2P 在线" } else { "仅局域网" }
                    ),
                    None,
                ),
                HostStatus::Controlled {
                    peer,
                    since_unix,
                    lan_addr,
                } => (
                    c_rose_soft(),
                    c_rose(),
                    "正在被控".to_string(),
                    format!("{lan_addr}  ·  P2P 在线"),
                    Some((peer.clone(), *since_unix)),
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

        let monitors = self.snap.monitors.clone();
        let (enc_name, enc_ok) = short_encoder_name(&self.snap.encoder_label);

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
                                    .child("允许远程控制"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(c_ink_muted())
                                    .child(status_line),
                            ),
                    )
                    .when(cfg!(target_os = "windows"), |el| {
                        el.child(
                            Switch::new("local-host-master-switch")
                                .checked(allow_host)
                                .color(c_blue())
                                .on_click(move |checked, _, _| {
                                    let v = *checked;
                                    backend_sw.update_settings(|s| s.allow_host = v);
                                }),
                        )
                    }),
            )
            // 正在被控柔和浅玫警示条
            .when_some(controlled, |el, (peer, since)| {
                let b = self.backend.clone();
                el.child(
                    div()
                        .px(px(16.0))
                        .py(px(12.0))
                        .rounded(px(12.0))
                        .bg(c_rose_soft())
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
                                            "{peer} 正在控制 · {}",
                                            format_relative_time(since)
                                        )),
                                ),
                        )
                        .child(danger_btn("local-disconnect-now", "断开", move |_, _, _| {
                            b.disconnect_incoming_peer();
                        })),
                )
            })
            // 采集屏幕（极简扁平编号瓷砖）
            .child(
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
            )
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
                                            .child(enc_name),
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
        let (on_bg, on_fg, on_dot, on_label) = match online {
            DeviceOnline::Online => (c_green_soft(), c_green_text(), c_green(), "在线"),
            DeviceOnline::Checking => (c_amber_soft(), c_amber_text(), c_amber(), "检测中"),
            DeviceOnline::Offline | DeviceOnline::Unknown => {
                (c_block(), c_ink_muted(), rgb(0xcbd5e1).into(), "离线")
            }
        };

        let meta = self
            .snap
            .ui_state
            .device_meta
            .get(&device_id)
            .cloned()
            .unwrap_or_default();
        let preset = self.snap.ui_state.preset_for_device(&device_id);
        let records: Vec<SessionRecord> = self
            .snap
            .ui_state
            .records_for_target(&device_id)
            .into_iter()
            .cloned()
            .collect();

        let is_renaming = self.renaming_device.as_deref() == Some(device_id.as_str());
        let is_confirming_unpair = self.confirm_unpair.as_deref() == Some(device_id.as_str());
        let short_id = short_device_id(&device_id);

        let dev_for_ctrl = device.clone();
        let dev_for_view = device.clone();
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
            // 主操作按钮：远程控制 / 仅观看
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(primary_btn(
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
                    .when_some(self.snap.active_session.clone(), |el, active| {
                        el.child(
                            div()
                                .px(px(10.0))
                                .py(px(5.0))
                                .rounded_full()
                                .bg(c_blue_soft())
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c_blue())
                                .child(format!("会话中：{active}")),
                        )
                    }),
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
                                    .child(pixel_p2p_bridge(online == DeviceOnline::Online)),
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
            // 最近连接（无重框极简行）
            .child(self.render_records_section("最近连接", records, cx))
            .into_any_element()
    }

    fn render_records_section(
        &self,
        title: &'static str,
        records: Vec<SessionRecord>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c_ink())
                    .child(title),
            )
            .child(if records.is_empty() {
                div()
                    .py(px(8.0))
                    .text_xs()
                    .text_color(c_ink_muted())
                    .child("暂无连接记录")
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .children(records.into_iter().map(|rec| {
                        let expanded = self.expanded_record_id == Some(rec.id);
                        let rec_id = rec.id;
                        let detail_copy = rec.detail.clone();
                        let rtt_str = rec
                            .rtt_ms
                            .map_or("—".to_string(), |m| format!("{m:.1} ms"));
                        let route_str = rec
                            .route_kind
                            .map_or("未建立".to_string(), |r| r.label().to_string());
                        let loss_str = rec
                            .net_loss_pct
                            .map(|v| format!("{v:.1}% 丢包"))
                            .unwrap_or_default();

                        div()
                            .id(SharedString::from(format!("record-{}", rec.id)))
                            .py(px(10.0))
                            .px(px(6.0))
                            .border_b_1()
                            .border_color(c_hairline())
                            .rounded(px(6.0))
                            .hover(|s| s.bg(c_block()))
                            .cursor_pointer()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.expanded_record_id =
                                    if this.expanded_record_id == Some(rec_id) {
                                        None
                                    } else {
                                        Some(rec_id)
                                    };
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(14.0))
                                    .child(pixel_dot(6.0, if rec.ok { c_green() } else { c_rose() }))
                                    .child(
                                        div()
                                            .w(px(76.0))
                                            .text_xs()
                                            .text_color(c_ink())
                                            .child(format_relative_time(rec.started_at)),
                                    )
                                    .child(
                                        div()
                                            .w(px(78.0))
                                            .text_xs()
                                            .text_color(c_ink_sub())
                                            .child(format_duration(rec.duration_secs)),
                                    )
                                    .child(
                                        div()
                                            .w(px(72.0))
                                            .text_xs()
                                            .text_color(c_ink_sub())
                                            .child(route_str),
                                    )
                                    .child(
                                        div()
                                            .w(px(68.0))
                                            .text_xs()
                                            .text_color(c_ink_sub())
                                            .child(rtt_str),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .text_xs()
                                            .text_color(c_ink_muted())
                                            .child(loss_str),
                                    ),
                            )
                            .when(expanded, |el| {
                                el.child(
                                    div()
                                        .px(px(12.0))
                                        .py(px(10.0))
                                        .rounded(px(8.0))
                                        .bg(c_block())
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(12.0))
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_xs()
                                                .text_color(c_ink_sub())
                                                .child(rec.detail.clone()),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "copy-rec-{}",
                                                    rec.id
                                                )))
                                                .px(px(10.0))
                                                .py(px(4.0))
                                                .rounded(px(6.0))
                                                .bg(c_card())
                                                .hover(|s| s.bg(c_block_hover()))
                                                .cursor_pointer()
                                                .text_xs()
                                                .text_color(c_ink())
                                                .child("复制")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.copy_text(&detail_copy, "记录摘要", cx);
                                                })),
                                        ),
                                )
                            })
                    }))
                    .into_any_element()
            })
    }

    // ─── 3. 局域网直连页（glass_04 背景） ────────────────────────────────────

    pub(crate) fn render_lan_page(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let preset = self.snap.ui_state.settings.default_preset.clone();
        let backend_p = self.backend.clone();
        let history = self.snap.ui_state.lan_history.clone();
        let lan_records: Vec<SessionRecord> = self
            .snap
            .ui_state
            .records
            .iter()
            .filter(|r| r.target_key.starts_with("lan:"))
            .take(6)
            .cloned()
            .collect();

        let p_ctrl = preset.clone();
        let p_view = preset.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(18.0))
            .max_w(px(740.0))
            .child(
                div()
                    .text_xl()
                    .font_weight(FontWeight::BOLD)
                    .text_color(c_ink())
                    .child("局域网直连"),
            )
            // 输入框与连接按钮
            .child(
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
            // 最近使用的局域网地址胶囊
            .when(!history.is_empty(), |el| {
                el.child(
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
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(c_ink_muted())
                                        .child("最近地址"),
                                )
                                .child(
                                    div()
                                        .id("clear-lan-history")
                                        .cursor_pointer()
                                        .text_xs()
                                        .text_color(c_ink_muted())
                                        .hover(|s| s.text_color(c_ink()))
                                        .child("清空")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.backend
                                                .mutate_ui_state(|u| u.lan_history.clear());
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap(px(8.0))
                                .children(history.into_iter().enumerate().map(|(i, item)| {
                                    let addr_fill = item.addr.clone();
                                    let addr_del = item.addr.clone();
                                    let rtt_txt = item
                                        .last_rtt_ms
                                        .map(|m| format!(" · {m:.1} ms"))
                                        .unwrap_or_default();
                                    div()
                                        .px(px(12.0))
                                        .py(px(6.0))
                                        .rounded_full()
                                        .bg(c_block())
                                        .hover(|s| s.bg(c_block_hover()))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "lan-hist-use-{i}"
                                                )))
                                                .cursor_pointer()
                                                .flex()
                                                .items_center()
                                                .gap(px(6.0))
                                                .child(
                                                    div()
                                                        .size(px(5.5))
                                                        .rounded_full()
                                                        .bg(if item.last_rtt_ms.is_some() {
                                                            c_green()
                                                        } else {
                                                            rgb(0xcbd5e1).into()
                                                        }),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(c_ink())
                                                        .child(format!("{}{rtt_txt}", item.addr)),
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.lan_input.update(cx, |s, cx| {
                                                            s.set_value(
                                                                addr_fill.clone(),
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                        cx.notify();
                                                    },
                                                )),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "lan-hist-del-{i}"
                                                )))
                                                .cursor_pointer()
                                                .text_xs()
                                                .text_color(c_ink_muted())
                                                .hover(|s| s.text_color(c_ink()))
                                                .child("×")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.backend.mutate_ui_state(|u| {
                                                        u.remove_lan_history(&addr_del);
                                                    });
                                                    cx.notify();
                                                })),
                                        )
                                })),
                        ),
                )
            })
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
            .child(self.render_records_section("最近局域网会话", lan_records, cx))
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
        let tabs: [(SettingsTab, &'static str); 4] = [
            (SettingsTab::General, "常规"),
            (SettingsTab::Media, "画面"),
            (SettingsTab::Keyboard, "键盘"),
            (SettingsTab::Security, "安全"),
        ];

        let tab_body: AnyElement = match self.settings_tab {
            SettingsTab::General => self.render_settings_general().into_any_element(),
            SettingsTab::Media => self.render_settings_media().into_any_element(),
            SettingsTab::Keyboard => self.render_settings_keyboard().into_any_element(),
            SettingsTab::Security => self.render_settings_security(cx).into_any_element(),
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

    fn render_settings_general(&self) -> impl IntoElement {
        let s = &self.snap.ui_state.settings;
        let b1 = self.backend.clone();
        let b2 = self.backend.clone();
        let b3 = self.backend.clone();
        let logs_dir = self.snap.logs_dir.clone();
        let logs_short = logs_dir
            .file_name()
            .map(|f| format!(".../ggyc/{}", f.to_string_lossy()))
            .unwrap_or_else(|| logs_dir.display().to_string());

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            // 分组 1：基础开关
            .child(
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
            )
            // 分组 2：会话快捷键速览（平铺键帽）
            .child(render_shortcuts_block())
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
        let b2 = self.backend.clone();
        let b3 = self.backend.clone();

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
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c_ink())
                            .child("码率模式"),
                    )
                    .child(
                        seg_track()
                            .child(seg_item("rate-cbr", "固定码率", !s.adaptive_bitrate, move || {
                                b2.update_settings(|st| st.adaptive_bitrate = false);
                            }))
                            .child(seg_item(
                                "rate-abr",
                                "自适应（计划中）",
                                s.adaptive_bitrate,
                                move || {
                                    b3.update_settings(|st| st.adaptive_bitrate = true);
                                },
                            )),
                    ),
            )
    }

    fn render_settings_keyboard(&self) -> impl IntoElement {
        let cur_map = self.snap.ui_state.settings.mac_command_key.clone();
        let b1 = self.backend.clone();
        let b2 = self.backend.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(render_shortcuts_block())
            .child(
                tonal_block()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c_ink())
                            .child("macOS Command 映射"),
                    )
                    .child(
                        seg_track()
                            .child(seg_item("cmd-win", "Win 键", cur_map == "Win", move || {
                                b1.update_settings(|st| st.mac_command_key = "Win".into());
                            }))
                            .child(seg_item("cmd-ctrl", "Ctrl 键", cur_map == "Ctrl", move || {
                                b2.update_settings(|st| st.mac_command_key = "Ctrl".into());
                            })),
                    ),
            )
    }

    fn render_settings_security(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let s = &self.snap.ui_state.settings;
        let b1 = self.backend.clone();
        let idle = s.idle_disconnect_mins;
        let devices = self.snap.devices.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                tonal_block()
                    .p(px(0.0))
                    .flex()
                    .flex_col()
                    .child(setting_toggle_row(
                        "set-controlled-banner",
                        IconName::Shield,
                        "被控时显示桌面浮条",
                        s.show_controlled_banner,
                        false,
                        move |v| b1.update_settings(|st| st.show_controlled_banner = v),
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
            )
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
                                .child("正在生成一次性配对码…")
                                .into_any_element(),
                            PairListenStatus::Waiting { code, note } => {
                                let code_copy = code.clone();
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(14.0))
                                    .child(
                                        div()
                                            .relative()
                                            .px(px(18.0))
                                            .py(px(20.0))
                                            .rounded(px(12.0))
                                            .bg(c_ice_block())
                                            .flex()
                                            .justify_center()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(c_ink())
                                            .child(pixel_corner_ornament())
                                            .child(code.clone()),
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

fn render_shortcuts_block() -> impl IntoElement {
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
        .child(shortcut_row(
            IconName::ArrowLeftRight,
            "切换控制 / 仅观看",
            &["Ctrl", "Alt", "Shift", "Z"],
        ))
        .child(shortcut_row(
            IconName::Maximize2,
            "进入 / 退出全屏",
            &["Ctrl", "Alt", "Shift", "F"],
        ))
        .child(shortcut_row(
            IconName::Unlink,
            "断开会话",
            &["Ctrl", "Alt", "Shift", "Q"],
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
