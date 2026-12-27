//! 确认弹窗：临时连接请求、回环连接。自己画的置顶小窗，风格和主界面一致，不用系统消息框。
//!
//! 弹在主窗口所在的屏幕中间（主窗口藏在托盘里时也是它所在的那块屏幕）。默认不放行：
//! 没有回车快捷键，Esc、关掉窗口、倒计时到了都按拒绝 / 取消处理。

use std::time::{Duration, Instant};

use gpui_kit::{assets::IconName, *};
use tokio::sync::oneshot;

use crate::{
    gui::{
        c_amber, c_amber_soft, c_amber_text, c_blue, c_blue_soft, c_ink, c_ink_muted, c_ink_sub, icon_el,
        pages::{primary_btn, soft_btn},
        pixel::pixel_accent_bar,
    },
    prompt::{PromptKind, PromptRequest},
};

/// 弹窗宽度；高度按内容估（窗口不能随内容自动变高）。整个窗口就是一张卡片，圆角和描边由系统窗口画
/// （Windows 上无框窗口的透明背景不可靠，留阴影边距会露出一圈黑框）。
const DIALOG_W: f32 = 480.0;

fn prompt_label(raw: &str) -> String {
    let clean = stream_proto::chain::display_name(raw);
    if clean.chars().count() <= 32 { return clean; }
    let first: String = clean.chars().take(19).collect();
    let last: String = clean.chars().skip(clean.chars().count() - 12).collect();
    format!("{first}…{last}")
}

fn dialog_height(kind: &PromptKind) -> f32 {
    match kind {
        #[cfg(target_os = "windows")]
        PromptKind::RestartService => 276.0,
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        PromptKind::LeaveTransfers { .. } => 260.0,
        PromptKind::AllowIncoming { .. } => 296.0,
        PromptKind::Loop { found, .. } => 304.0 + 22.0 * found.path.len().min(5) as f32,
    }
}

pub(crate) fn open_prompt_window(req: PromptRequest, display: Option<DisplayId>, cx: &mut App) {
    let size = size(px(DIALOG_W), px(dialog_height(&req.kind)));
    let bounds = Bounds::centered(display, size, cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: display,
        // 置顶、不占任务栏按钮、没有系统标题栏
        kind: WindowKind::PopUp,
        titlebar: None,
        window_background: WindowBackgroundAppearance::Opaque,
        focus: true,
        show: true,
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        ..Default::default()
    };
    let title = match &req.kind {
        #[cfg(target_os = "windows")]
        PromptKind::RestartService => "重启被控服务",
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        PromptKind::LeaveTransfers { .. } => "文件还没传完",
        PromptKind::AllowIncoming { view_only: true, .. } => "屏幕共享请求",
        PromptKind::AllowIncoming { .. } => "远程控制请求",
        PromptKind::Loop { .. } => "回环连接",
    };
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        let view = cx.new(|cx| PromptDialog::new(req, window, cx));
        let on_close = view.clone();
        window.on_window_should_close(cx, move |_, cx| {
            on_close.update(cx, |v, _| v.answer(false));
            true
        });
        view
    });
    match opened {
        Ok(_) => diag::log!("gui: showing prompt window: {title}"),
        Err(err) => diag::warn!("gui: opening prompt window ({title}) failed, treated as declined: {err:#}"),
    }
}

struct PromptDialog {
    kind: PromptKind,
    reply: Option<oneshot::Sender<bool>>,
    /// 到这个时间没选就按拒绝处理（只有临时连接请求有）
    deadline: Option<Instant>,
    focus: FocusHandle,
}

impl PromptDialog {
    fn new(req: PromptRequest, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let deadline = match &req.kind {
            #[cfg(target_os = "windows")]
            PromptKind::RestartService => None,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            PromptKind::LeaveTransfers { .. } => None,
            PromptKind::AllowIncoming { timeout_secs, .. } => {
                Some(Instant::now() + Duration::from_secs(u64::from(*timeout_secs)))
            }
            PromptKind::Loop { .. } => None,
        };
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // 每 250 ms 刷新倒计时；时间到了、提问的一方不等了、或已经选了，就关窗口
        let handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(250)).await;
                let done = this
                    .update(cx, |v, cx| {
                        if v.reply.as_ref().is_some_and(|tx| tx.is_closed()) {
                            v.reply = None;
                        }
                        if v.deadline.is_some_and(|d| Instant::now() >= d) {
                            v.answer(false);
                        }
                        if v.deadline.is_some() { cx.notify(); }
                        v.reply.is_none()
                    })
                    .unwrap_or(true);
                if done {
                    let _ = handle.update(cx, |_, window, _| window.remove_window());
                    break;
                }
            }
        })
        .detach();
        Self { kind: req.kind, reply: Some(req.reply), deadline, focus }
    }

    fn answer(&mut self, allow: bool) {
        if let Some(tx) = self.reply.take() {
            let _ = tx.send(allow);
        }
    }

    fn answer_and_close(&mut self, allow: bool, window: &mut Window) {
        self.answer(allow);
        window.remove_window();
    }

    fn secs_left(&self) -> u64 {
        self.deadline.map_or(0, |d| d.saturating_duration_since(Instant::now()).as_secs_f32().ceil() as u64)
    }
}

impl Render for PromptDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (icon, icon_color, icon_bg, title, lines, no_label, yes_label): (
            IconName,
            Hsla,
            Hsla,
            String,
            Vec<AnyElement>,
            &str,
            String,
        ) = match &self.kind {
            #[cfg(target_os = "windows")]
            PromptKind::RestartService => (
                IconName::Shield,
                c_amber(),
                c_amber_soft(),
                "重启被控服务".into(),
                vec![
                    div().text_sm().text_color(c_ink())
                        .child("重启会中断当前连入本机的会话，恢复后对方需要重新连接。")
                        .into_any_element(),
                    div().text_sm().text_color(c_ink_sub())
                        .child("配对信息和设置会保留，本机连出去的会话不受影响。")
                        .into_any_element(),
                ],
                "取消",
                "确认重启".into(),
            ),
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            PromptKind::LeaveTransfers { count, update } => (
                IconName::ArrowRightLeft,
                c_amber(),
                c_amber_soft(),
                "文件还没传完".into(),
                vec![
                    div().text_sm().text_color(c_ink())
                        .child(format!("还有 {count} 个任务没完成，退出后传输会暂停，复制会取消。"))
                        .into_any_element(),
                    div().text_sm().text_color(c_ink_sub())
                        .child("进度会保存，下次打开文件传输可以继续。")
                        .into_any_element(),
                ],
                "继续传输",
                if *update { "暂停并更新" } else { "暂停并退出" }.into(),
            ),
            PromptKind::AllowIncoming { peer, view_only, system_audio, .. } => (
                IconName::Shield,
                c_blue(),
                c_blue_soft(),
                if *view_only { "屏幕共享请求" } else { "远程控制请求" }.into(),
                vec![
                    div()
                        .text_sm()
                        .text_color(c_ink())
                        .child(format!("“{}”请求{}。", prompt_label(peer), if *view_only { "查看本机屏幕" } else { "控制本机" }))
                        .into_any_element(),
                    div()
                        .text_sm()
                        .text_color(c_ink_sub())
                        .child(match (*view_only, *system_audio) {
                            (true, false) => "对方只能观看屏幕，不能操作键鼠。不认识的请求请拒绝。",
                            (true, true) => "对方可观看屏幕并收听系统声音，不能操作键鼠。不认识的请求请拒绝。",
                            (false, false) => "对方可观看屏幕并操作键鼠。不认识的请求请拒绝。",
                            (false, true) => "对方可观看屏幕、收听系统声音并操作键鼠。不认识的请求请拒绝。",
                        })
                        .into_any_element(),
                    div()
                        .text_xs()
                        .text_color(c_ink_muted())
                        .child(format!("{} 秒内不选择将自动拒绝", self.secs_left()))
                        .into_any_element(),
                ],
                "拒绝",
                if *view_only { "允许观看" } else { "允许控制" }.into(),
            ),
            PromptKind::Loop { found, what } => {
                let effect = if found.is_self() { "连到的是本机自己" } else { "这条连接会绕回本机" };
                (
                    IconName::Waypoints,
                    c_amber(),
                    c_amber_soft(),
                    "回环连接".into(),
                    vec![
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(c_amber_text())
                            .child(found.to_string())
                            .into_any_element(),
                        div()
                            .text_sm()
                            .text_color(c_ink_sub())
                            .child(format!(
                                "{effect}：画面里会套着本机自己的画面（无限嵌套），键鼠操作也可能互相干扰。"
                            ))
                            .into_any_element(),
                        div()
                            .text_sm()
                            .text_color(c_ink())
                            .child(format!("仍要继续{what}吗？"))
                            .into_any_element(),
                    ],
                    "取消",
                    format!("仍要继续{what}"),
                )
            }
        };

        super::apply_ui_font(
            div()
                .size_full()
                .bg(rgb(0xffffff)),
        )
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, _| {
                if ev.keystroke.key == "escape" {
                    this.answer_and_close(false, window);
                }
            }))
            .child(
                div()
                    .size_full()
                    .px(px(24.0))
                    .pt(px(20.0))
                    .pb(px(28.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    // 标题行：按住拖动窗口
                    .child(
                        div()
                            .id("prompt-title")
                            .flex_shrink_0()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .on_mouse_down(MouseButton::Left, |_, window, _| window.start_window_move())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .size(px(30.0))
                                            .rounded(px(9.0))
                                            .bg(icon_bg)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon_el(icon, 17.0, icon_color)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(c_ink_muted())
                                                    .child("GG远程"),
                                            )
                                            .child(
                                                div()
                                                    .text_base()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(c_ink())
                                                    .child(title),
                                            ),
                                    ),
                            )
                            .child(pixel_accent_bar()),
                    )
                    .child(div().id("prompt-body").flex_1().min_h_0().overflow_y_scroll()
                        .child(div().flex().flex_col().gap(px(6.0)).children(lines)))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .flex_shrink_0()
                            .gap(px(10.0))
                            .child(soft_btn(
                                "prompt-no",
                                None,
                                no_label.to_string(),
                                cx.listener(|this, _, window, _| this.answer_and_close(false, window)),
                            ))
                            .child(primary_btn(
                                "prompt-yes",
                                None,
                                yes_label,
                                cx.listener(|this, _, window, _| this.answer_and_close(true, window)),
                            )),
                    ),
            )
    }
}

/// `ggyc.exe prompt-allow`：系统服务的代理在没有界面连着时用它问临时连接请求。
/// 只开这一个弹窗（主屏幕中间），选完就退出，返回用户是否允许。
pub fn run_prompt_allow(peer: String, timeout_secs: u32) -> bool {
    let (reply, mut rx) = oneshot::channel();
    let req = PromptRequest { kind: PromptKind::AllowIncoming {
        peer, timeout_secs, view_only: false, system_audio: cfg!(target_os = "windows"),
    }, reply };
    gpui_kit::application().with_assets(super::AppAssets).run(move |cx| {
        super::init_ui_theme_and_fonts(cx);
        open_prompt_window(req, None, cx);
        // 窗口关了（选了、超时、打不开）就退出
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                if cx.update(|cx| cx.windows().is_empty()) {
                    cx.update(|cx| cx.quit());
                    break;
                }
            }
        })
        .detach();
    });
    rx.try_recv().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::{PromptKind, prompt_label, dialog_height};

    #[test]
    fn labels_cannot_insert_new_lines_or_expand_the_dialog() {
        let label = prompt_label(&format!("peer\n\n\u{202e}{}（局域网，未配对）", "界".repeat(50)));
        assert!(label.chars().count() <= 32);
        assert!(!label.contains(['\n', '\u{202e}']));
        assert!(label.ends_with("（局域网，未配对）"));
        let raw = "界".repeat(500);
        let direct = PromptKind::AllowIncoming {
            peer: raw.clone(), timeout_secs: 30, view_only: false, system_audio: cfg!(target_os = "windows"),
        };
        assert_eq!(dialog_height(&direct), 296.0);
        for (len, height) in [(0, 304.0), (1, 326.0), (5, 414.0), (1000, 414.0)] {
            let found = stream_proto::LoopDetected { path: vec![raw.clone(); len] };
            assert_eq!(dialog_height(&PromptKind::Loop { found, what: "测试" }), height);
        }
    }
}
