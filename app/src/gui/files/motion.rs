//! 文件窗口的动效。都是一次性的短动画，停下后不再重绘；循环的几个按格跳动，每秒只重画几次，
//! 不和画面抢显卡。系统关掉“动画效果”时 GPUI 会直接给出最终状态。

use std::time::Duration;

use gpui_kit::{
    base::{Interpolate, Presence, Transition, TransitionId, transition},
    *,
};

use crate::gui::pixel::{c_px_cyan, c_px_violet, pixel_p2p_bridge};

const ENTER: Duration = Duration::from_millis(180);
const LEAVE: Duration = Duration::from_millis(120);
const FOLLOW: Duration = Duration::from_millis(260);
/// 三个像素点亮一轮
const FLOW: Duration = Duration::from_millis(780);

/// 弹出层的进出场：不该画时是 `None`，否则是 0～1 的可见程度。每次渲染都要调用，退场才有始有终。
pub(super) fn shown(id: impl Into<TransitionId>, present: bool, window: &mut Window, cx: &mut App) -> Option<f32> {
    let sample = Presence::new(id, present)
        .transition(Transition::new(if present { ENTER } else { LEAVE }))
        .sample(window, cx);
    sample.should_render().then_some(sample.progress)
}

/// 弹出层的阴影，和 `shadow_lg` 一样。淡入淡出时它会从半透明的卡片里透出来显得发灰，所以比卡片淡得更快。
pub(super) fn shadow(shown: f32) -> Vec<BoxShadow> {
    let color = hsla(0.0, 0.0, 0.0, 0.1 * shown * shown);
    vec![
        BoxShadow::new(px(0.0), px(10.0), color).blur_radius(px(15.0)).spread_radius(px(-3.0)),
        BoxShadow::new(px(0.0), px(4.0), color).blur_radius(px(6.0)).spread_radius(px(-4.0)),
    ]
}

/// 让数值平滑地跟到新目标，用于进度条和高度。
pub(super) fn follow<T: Interpolate + PartialEq + 'static>(
    id: impl Into<TransitionId>, target: T, window: &mut Window, cx: &mut App,
) -> T {
    transition(id, target, Transition::new(FOLLOW), window, cx)
}

/// 换了目录后列表淡入并上移一点。
pub(super) fn list_in(id: impl Into<ElementId>, list: Div) -> impl IntoElement {
    list.relative().with_animation(id, Animation::new(ENTER).with_easing(ease_out_quint()), |el, t| {
        el.opacity(t).top(px(6.0 * (1.0 - t)))
    })
}

/// 等一会儿才淡入：很快就读完的目录不闪“正在读取”。
pub(super) fn late(id: impl Into<ElementId>, el: Div) -> impl IntoElement {
    el.with_animation(id, Animation::new(Duration::from_millis(450)), |el, t| {
        el.opacity(((t - 0.5) * 2.0).max(0.0))
    })
}

/// 没有进度可报时（准备、核对）让进度条明暗起伏。
pub(super) fn breathe(id: impl Into<ElementId>, bar: Div) -> impl IntoElement {
    bar.with_animation(id, Animation::new(Duration::from_millis(1400)).repeat().with_steps(12), |el, t| {
        el.opacity(0.45 + 0.55 * (2.0 * t - 1.0).abs())
    })
}

/// 顶栏和连接提示里两端之间的像素桥。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Flow {
    /// 没连上
    Off,
    /// 连上了，没在传
    Still,
    /// 从本机往远端跑（连接中、上传）
    Forward,
    /// 从远端往本机跑
    Backward,
}

pub(super) fn bridge(id: impl Into<ElementId>, flow: Flow) -> AnyElement {
    let forward = match flow {
        Flow::Off | Flow::Still => return pixel_p2p_bridge(flow == Flow::Still).into_any_element(),
        Flow::Forward => true,
        Flow::Backward => false,
    };
    let colors: [Hsla; 3] = [c_px_cyan(), rgb(0x60a5fa).into(), c_px_violet()];
    let dots = div().flex().items_center().gap(px(3.0)).with_animation(
        id,
        Animation::new(FLOW).repeat().with_steps(3),
        move |el, t| {
            let step = ((t * 3.0).round() as usize).min(2);
            let lit = if forward { step } else { 2 - step };
            el.children(colors.iter().enumerate().map(|(i, color)| {
                div().size(px(3.0)).bg(if i == lit { *color } else { color.opacity(0.25) })
            }))
        },
    );
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(3.0))
        .child(div().size(px(8.0)).bg(c_px_cyan()))
        .child(dots)
        .child(div().size(px(8.0)).bg(c_px_violet()))
        .into_any_element()
}
