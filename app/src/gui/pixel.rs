//! 源自 GG 像素 Logo（青色 `#22d3ee` + 紫色 `#8b5cf6`）的克制像素风视觉微元素。
//!
//! 所有图形均用整数像素矩形拼出直角边缘，不抢主内容层级，为柔光浅色界面提供统一的像素品牌辨识度。

use gpui_kit::*;

/// Logo 左侧青色（#22d3ee）
pub(crate) fn c_px_cyan() -> Hsla {
    rgb(0x22d3ee).into()
}
/// Logo 右侧紫色（#8b5cf6）
pub(crate) fn c_px_violet() -> Hsla {
    rgb(0x8b5cf6).into()
}

/// 直角像素状态点（替代普通圆点，呼应 Logo 的像素块质感）。
pub(crate) fn pixel_dot(size: f32, color: Hsla) -> impl IntoElement {
    div().size(px(size)).flex_shrink_0().bg(color)
}

/// 侧栏选中项左侧的青紫双格像素指示条（3 × 15 px）。
pub(crate) fn pixel_nav_indicator() -> impl IntoElement {
    div()
        .w(px(3.0))
        .h(px(15.0))
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(1.0))
        .child(div().w(px(3.0)).h(px(7.0)).bg(c_px_cyan()))
        .child(div().w(px(3.0)).h(px(7.0)).bg(c_px_violet()))
}

/// 品牌双色像素装饰条（用于侧栏顶部、模态框顶边与 Toast 左侧）。
pub(crate) fn pixel_accent_bar() -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(2.0))
        .child(div().w(px(14.0)).h(px(3.0)).bg(c_px_cyan()))
        .child(div().w(px(5.0)).h(px(3.0)).bg(rgba(0x22d3ee99)))
        .child(div().w(px(3.0)).h(px(3.0)).bg(rgba(0x8b5cf680)))
        .child(div().w(px(10.0)).h(px(3.0)).bg(c_px_violet()))
        .child(div().w(px(3.0)).h(px(3.0)).bg(rgba(0x8b5cf640)))
}

/// 卡片右上角的 3 格像素阶梯角标（绝对定位在父级 `.relative()` 容器内）。
pub(crate) fn pixel_corner_ornament() -> impl IntoElement {
    div()
        .absolute()
        .top(px(8.0))
        .right(px(8.0))
        .flex()
        .flex_col()
        .items_end()
        .gap(px(2.0))
        .child(
            div()
                .flex()
                .gap(px(2.0))
                .child(div().size(px(4.0)).bg(rgba(0x22d3ee66)))
                .child(div().size(px(4.0)).bg(rgba(0x8b5cf688))),
        )
        .child(div().size(px(4.0)).bg(rgba(0x8b5cf644)))
}

/// 像素风迷你显示器剪影（用于本机页「采集屏幕」选择瓷砖）。
pub(crate) fn pixel_monitor_badge(label: impl Into<SharedString>, active: bool) -> impl IntoElement {
    let label: SharedString = label.into();
    let frame_col: Hsla = if active {
        c_px_violet()
    } else {
        rgb(0x94a3b8).into()
    };
    let screen_bg: Hsla = if active {
        rgba(0x22d3ee1f).into()
    } else {
        rgb(0xffffff).into()
    };
    let corner_col: Hsla = if active {
        c_px_cyan()
    } else {
        rgb(0xcbd5e1).into()
    };
    let text_col: Hsla = if active {
        rgb(0x4c1d95).into()
    } else {
        rgb(0x52525b).into()
    };

    div()
        .flex()
        .flex_col()
        .items_center()
        .child(
            // 像素外框（0 圆角 + 2px 粗边框 + 左上青色像素亮点）
            div()
                .relative()
                .w(px(46.0))
                .h(px(30.0))
                .border_2()
                .border_color(frame_col)
                .bg(screen_bg)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .absolute()
                        .top(px(2.0))
                        .left(px(2.0))
                        .size(px(4.0))
                        .bg(corner_col),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .text_color(text_col)
                        .child(label),
                ),
        )
        // 像素支架颈部
        .child(div().w(px(6.0)).h(px(4.0)).bg(frame_col))
        // 像素底座
        .child(div().w(px(20.0)).h(px(3.0)).bg(frame_col))
}

/// 像素风点对点连接图示：左侧本机青块 · 步进虚线像素点 · 右侧远端紫块。
pub(crate) fn pixel_p2p_bridge(active: bool) -> impl IntoElement {
    let dot_a: Hsla = if active {
        c_px_cyan()
    } else {
        rgba(0x22d3ee66).into()
    };
    let dot_mid: Hsla = if active {
        rgb(0x60a5fa).into()
    } else {
        rgb(0xcbd5e1).into()
    };
    let dot_b: Hsla = if active {
        c_px_violet()
    } else {
        rgba(0x8b5cf666).into()
    };

    div()
        .flex()
        .items_center()
        .gap(px(3.0))
        .child(div().size(px(8.0)).bg(c_px_cyan()))
        .child(div().size(px(3.0)).bg(dot_a))
        .child(div().size(px(3.0)).bg(dot_mid))
        .child(div().size(px(3.0)).bg(dot_b))
        .child(div().size(px(8.0)).bg(c_px_violet()))
}

/// 4 格像素信号强度条（按 RTT 延迟分级显示）。
pub(crate) fn pixel_signal_bars(rtt_ms: Option<f64>) -> impl IntoElement {
    let (level, active_col): (usize, Hsla) = match rtt_ms {
        Some(ms) if ms < 20.0 => (4, c_px_cyan()),
        Some(ms) if ms < 50.0 => (3, rgb(0x10b981).into()),
        Some(ms) if ms < 120.0 => (2, rgb(0xf59e0b).into()),
        Some(_) => (1, rgb(0xe11d48).into()),
        None => (0, rgb(0xcbd5e1).into()),
    };
    let heights = [4.0, 7.0, 10.0, 13.0];

    div()
        .flex()
        .items_end()
        .gap(px(2.0))
        .h(px(13.0))
        .children(heights.into_iter().enumerate().map(move |(i, h)| {
            let col: Hsla = if i < level {
                active_col
            } else {
                rgb(0xe2e8f0).into()
            };
            div().w(px(3.0)).h(px(h)).bg(col)
        }))
}

/// 右下角极浅像素 `gg` 矩阵水印（严格复刻 `assets/logo/logo.svg` 的 13×11 坐标）。
pub(crate) fn pixel_gg_watermark() -> impl IntoElement {
    const CELL: f32 = 5.0;
    const CYAN_CELLS: [(u8, u8); 21] = [
        (2, 1), (3, 1), (4, 1), (5, 1),
        (1, 2), (5, 2),
        (1, 3), (5, 3),
        (1, 4), (5, 4),
        (2, 5), (3, 5), (4, 5), (5, 5),
        (5, 6),
        (4, 7), (5, 7),
        (1, 8), (2, 8), (3, 8), (4, 8),
    ];
    const VIOLET_CELLS: [(u8, u8); 21] = [
        (8, 2), (9, 2), (10, 2), (11, 2),
        (7, 3), (11, 3),
        (7, 4), (11, 4),
        (7, 5), (11, 5),
        (8, 6), (9, 6), (10, 6), (11, 6),
        (11, 7),
        (10, 8), (11, 8),
        (7, 9), (8, 9), (9, 9), (10, 9),
    ];

    div()
        .relative()
        .w(px(13.0 * CELL))
        .h(px(11.0 * CELL))
        .children(CYAN_CELLS.into_iter().map(|(x, y)| {
            div()
                .absolute()
                .left(px(f32::from(x) * CELL))
                .top(px(f32::from(y) * CELL))
                .size(px(CELL))
                .bg(rgba(0x22d3ee1c))
        }))
        .children(VIOLET_CELLS.into_iter().map(|(x, y)| {
            div()
                .absolute()
                .left(px(f32::from(x) * CELL))
                .top(px(f32::from(y) * CELL))
                .size(px(CELL))
                .bg(rgba(0x8b5cf61c))
        }))
}
