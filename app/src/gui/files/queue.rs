//! 右下角的状态胶囊和传输队列气泡。

use std::time::Duration;

use file_transfer::{Direction, TaskState, queue::TaskView};
use gpui_kit::{assets::IconName, prelude::FluentBuilder as _, *};

use super::{
    ABOVE_FOOT, FilesView, Side,
    logic::{format_ago, format_remaining, format_size},
    motion,
    pane::file_icon,
    tinted_icon,
};
use crate::gui::{
    c_amber, c_amber_soft, c_amber_text, c_block, c_block_hover, c_blue, c_blue_hover, c_blue_soft, c_card, c_green, c_green_text,
    c_hairline, c_ink, c_ink_muted, c_ink_sub, c_rose, c_rose_soft, c_seg_track,
    pixel::{pixel_accent_bar, pixel_dot, pixel_p2p_bridge},
};

const WIDTH: f32 = 560.0;
const LIST_MAX: f32 = 356.0;
/// 没传完的（带进度条）和已结束的任务的高度
const OPEN_ROW: f32 = 92.0;
const DONE_ROW: f32 = 60.0;
const EMPTY_H: f32 = 132.0;
/// 气泡开着时，多久更新一次“几分钟前”
pub(super) const CLOCK: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueFilter {
    All,
    Active,
    Done,
}

impl QueueFilter {
    fn shows(self, state: &TaskState) -> bool {
        match self {
            Self::All => true,
            Self::Active => !state.is_finished(),
            Self::Done => state.is_finished(),
        }
    }
}

fn percent(fraction: f32) -> u32 {
    (fraction * 100.0).floor().clamp(0.0, 100.0) as u32
}

impl FilesView {
    /// 让列表的行和快照对上：没传完的在前，已结束的按时间从新到旧。尽量只改变化的部分，滚动位置才不会跳。
    pub(super) fn sync_queue_rows(&mut self) {
        let mut tasks: Vec<_> = self.snap.tasks.iter().filter(|t| self.queue_filter.shows(&t.state)).collect();
        tasks.sort_by_key(|t| if t.state.is_finished() { (true, -t.at) } else { (false, 0) });
        let rows: Vec<(u64, bool)> = tasks.iter().map(|t| (t.id, t.state.is_finished())).collect();
        let old = &self.queue_rows;
        let same_ids = old.len() <= rows.len() && old.iter().zip(&rows).all(|(a, b)| a.0 == b.0);
        if same_ids {
            for (i, (a, b)) in old.iter().zip(&rows).enumerate() {
                if a.1 != b.1 {
                    self.queue_list.splice(i..i + 1, 1);
                }
            }
            if rows.len() > old.len() {
                self.queue_list.splice(old.len()..old.len(), rows.len() - old.len());
            }
        } else {
            let top = self.queue_list.logical_scroll_top();
            self.queue_list.reset(rows.len());
            self.queue_list.scroll_to(top);
        }
        self.queue_rows = rows;
    }

    /// 这次打开窗口后传完的文件数。
    fn files_done(&self) -> usize {
        self.snap.tasks.iter().filter(|t| !t.past).map(|t| t.files_done).sum()
    }

    pub(super) fn render_queue_pill(&self, cx: &mut Context<Self>) -> AnyElement {
        let open = self.queue_open;
        let tasks = &self.snap.tasks;
        let has = |f: fn(&TaskState) -> bool| tasks.iter().any(|t| f(&t.state));
        let pct = percent(self.snap.fraction());
        let done = self.files_done();
        // （底色, 悬停底色, 强调色, 文字色, 点, 文字, 进度条宽度）
        let (bg, hover, strong, ink, dot, label, bar): (Hsla, Hsla, Hsla, Hsla, Hsla, String, Option<f32>) =
            if has(|s| s.can_pause()) {
                (c_blue_soft(), rgb(0xdbeafe).into(), c_blue(), c_blue(), c_blue(), format!("传输中 {pct}%"), Some(28.0))
            } else if has(|s| *s == TaskState::Interrupted) {
                (c_rose_soft(), rgb(0xffe4e6).into(), c_rose(), c_rose(), c_rose(), "已中断".into(), Some(22.0))
            } else if has(|s| *s == TaskState::Paused) {
                (c_amber_soft(), rgb(0xfef3c7).into(), c_amber(), c_amber_text(), c_amber(), format!("已暂停 {pct}%"), Some(22.0))
            } else if has(|s| matches!(s, TaskState::Failed(_))) {
                (c_rose_soft(), rgb(0xffe4e6).into(), c_rose(), c_rose(), c_rose(), "传输失败".into(), None)
            } else if done > 0 {
                (c_block(), c_block_hover(), c_ink(), c_ink_sub(), c_green(), format!("已传输 {done}"), None)
            } else {
                (c_block(), c_block_hover(), c_ink(), c_ink_muted(), rgb(0xcbd5e1).into(), "传输队列".into(), None)
            };
        let white: Hsla = rgb(0xffffff).into();
        let fill = if open { white } else { strong };
        div()
            .id("ft-queue-pill")
            .h(px(26.0))
            .flex_shrink_0()
            .px(px(10.0))
            .rounded_full()
            .flex()
            .items_center()
            .gap(px(6.0))
            .cursor_pointer()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .bg(if open { strong } else { bg })
            .text_color(if open { white } else { ink })
            .when(!open, |el| el.hover(move |s| s.bg(hover)))
            .child(pixel_dot(5.0, if open { white } else { dot }))
            .child(label)
            .when_some(bar, |el, width| {
                el.child(
                    div()
                        .w(px(width))
                        .h(px(3.0))
                        .bg(if open { rgba(0xffffff52).into() } else { strong.opacity(0.25) })
                        .child(div().h_full().w(px(width * pct as f32 / 100.0)).bg(fill)),
                )
            })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_queue(!this.queue_open, cx)))
            .into_any_element()
    }

    pub(super) fn render_queue(
        &self, shown: f32, window_w: f32, window_h: f32, window: &mut Window, cx: &mut Context<Self>,
    ) -> AnyElement {
        let tasks = &self.snap.tasks;
        let active = tasks.iter().filter(|t| !t.state.is_finished()).count();
        let segment = |id: &'static str, label: String, filter: QueueFilter| {
            let selected = self.queue_filter == filter;
            div()
                .id(id)
                .px(px(14.0))
                .py(px(4.0))
                .rounded(px(7.0))
                .cursor_pointer()
                .when(selected, |el| el.bg(c_card()).shadow_xs().font_weight(FontWeight::SEMIBOLD))
                .when(!selected, |el| el.text_color(c_ink_sub()).hover(|s| s.bg(rgba(0xffffff8c))))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.queue_filter = filter;
                    this.queue_rows.clear();
                    this.queue_list.reset(0);
                    this.sync_queue_rows();
                    cx.notify();
                }))
        };
        let header = div()
            .px(px(20.0))
            .pt(px(18.0))
            .pb(px(14.0))
            .flex()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(c_hairline())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(div().text_sm().font_weight(FontWeight::BOLD).child("传输队列"))
                    .child(pixel_accent_bar()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(2.0))
                    .p(px(3.0))
                    .rounded(px(9.0))
                    .bg(c_seg_track())
                    .text_xs()
                    .child(segment("ft-q-all", "全部".into(), QueueFilter::All))
                    .child(segment(
                        "ft-q-active",
                        if active > 0 { format!("进行中 {active}") } else { "进行中".into() },
                        QueueFilter::Active,
                    ))
                    .child(segment("ft-q-done", "已完成".into(), QueueFilter::Done)),
            );

        let height: f32 = self.queue_rows.iter().take(12).map(|r| if r.1 { DONE_ROW } else { OPEN_ROW }).sum();
        let height = if self.queue_rows.is_empty() { EMPTY_H } else { height.min(LIST_MAX) };
        let height = height.min((window_h - 220.0).max(80.0));
        let height = motion::follow("ft-queue-height", height, window, cx);
        let body = if self.queue_rows.is_empty() {
            div()
                .h(px(height))
                .overflow_hidden()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .text_xs()
                .child(pixel_p2p_bridge(false))
                .child(div().text_color(c_ink_sub()).font_weight(FontWeight::MEDIUM).child(if tasks.is_empty() {
                    "暂无传输任务"
                } else {
                    "该筛选下暂无任务"
                }))
                .child(div().text_color(c_ink_muted()).child("发起传输时这里会自动弹出显示进度"))
                .into_any_element()
        } else {
            list(
                self.queue_list.clone(),
                cx.processor(|this, ix: usize, window, cx| this.render_task(ix, window, cx)),
            )
            .h(px(height))
            .w_full()
            .into_any_element()
        };

        let foot = |id: &'static str, label: &'static str, enabled: bool, action: fn(&mut FilesView)| {
            // 清除记录找不回来，悬停时用红色提醒
            let (hover_bg, hover_ink) =
                if id == "ft-clear" { (c_rose_soft(), c_rose()) } else { (c_block_hover(), c_ink()) };
            div()
                .id(id)
                .px(px(10.0))
                .py(px(5.0))
                .rounded(px(6.0))
                .text_color(if enabled { c_ink_sub() } else { rgb(0xcbd5e1).into() })
                .when(enabled, |el| el.cursor_pointer().hover(move |s| s.bg(hover_bg).text_color(hover_ink)))
                .child(label)
                .when(enabled, |el| {
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        action(this);
                        this.refresh_queue(cx);
                        cx.notify();
                    }))
                })
        };
        let footer = div()
            .pl(px(20.0))
            .pr(px(12.0))
            .py(px(10.0))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .bg(rgb(0xf8fafc))
            .border_t_1()
            .border_color(c_hairline())
            .rounded_b(px(15.0))
            .text_xs()
            .child(div().text_color(c_ink_muted()).child(format!("本次已传输 {} 个文件", self.files_done())))
            .child(
                div()
                    .flex()
                    .gap(px(4.0))
                    .child(foot("ft-pause-all", "全部暂停", tasks.iter().any(|t| t.state.can_pause()), |v| {
                        v.session.queue().pause_all()
                    }))
                    .child(foot("ft-resume-all", "全部继续", tasks.iter().any(|t| t.state.can_resume()), |v| {
                        v.session.resume_all()
                    }))
                    .child(foot("ft-cancel-all", "全部取消", active > 0, |v| v.session.queue().cancel_all()))
                    .child(foot("ft-clear", "清除完结", active < tasks.len(), |v| v.session.queue().clear_finished())),
            );

        let right = 14.0;
        let width = WIDTH.min(window_w - 28.0);
        let card = div()
            .id("ft-queue")
            .absolute()
            .bottom(px(ABOVE_FOOT))
            .right(px(right))
            .w(px(width))
            .flex()
            .flex_col()
            .rounded(px(16.0))
            .bg(c_card())
            .border_1()
            .border_color(c_hairline())
            .shadow(motion::shadow(shown))
            .occlude()
            .on_mouse_down_out(cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                // 点在胶囊上时交给胶囊自己收起
                let size = window.viewport_size();
                let on_pill = event.position.y > size.height - px(ABOVE_FOOT - 6.0) && event.position.x > size.width - px(170.0);
                if !on_pill && this.snap.conflict.is_none() {
                    this.toggle_queue(false, cx);
                }
            }))
            .child(header)
            .child(body)
            .child(footer);
        // 指向胶囊的像素小尖角
        let tail = div()
            .absolute()
            .bottom(px(ABOVE_FOOT - 6.0))
            .right(px(right + 34.0))
            .w(px(14.0))
            .flex()
            .flex_col()
            .items_center()
            .children([12.0, 9.0, 6.0, 3.0].map(|w| div().w(px(w)).h(px(1.5)).bg(rgb(0xf8fafc))));
        let drop = 10.0 * (1.0 - shown);
        div()
            .absolute()
            .left_0()
            .right_0()
            .top(px(drop))
            .bottom(px(-drop))
            .opacity(shown)
            .child(card)
            .child(tail)
            .into_any_element()
    }

    fn render_task(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let task = self
            .queue_rows
            .get(ix)
            .and_then(|(id, _)| self.snap.tasks.iter().find(|t| t.id == *id));
        match task {
            Some(task) if task.state.is_finished() => self.render_finished(task, cx),
            Some(task) => self.render_open(task, window, cx),
            None => div().into_any_element(),
        }
    }

    fn render_open(&self, task: &TaskView, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let id = task.id;
        let pct = percent(task.fraction());
        let (bar, status_color, mut status): (Hsla, Hsla, String) = match &task.state {
            TaskState::Running if task.speed == 0 && self.snap.conflict.is_some() => {
                (c_blue(), c_ink_sub(), "等待确认同名文件".into())
            }
            TaskState::Running => {
                let mut text = format!("{}/s", format_size(task.speed));
                if let Some(left) = task.remaining() {
                    text = format!("{text} · {}", format_remaining(left));
                }
                (c_blue(), c_blue(), text)
            }
            TaskState::Preparing => (c_blue(), c_blue(), "正在准备…".into()),
            TaskState::Checking => (c_blue(), c_blue(), "正在核对…".into()),
            TaskState::Paused => (c_amber(), c_amber_text(), "已暂停".into()),
            TaskState::Interrupted => (c_rose(), c_rose(), "连接中断".into()),
            TaskState::Failed(reason) => (c_rose(), c_rose(), reason.clone()),
            _ => (rgb(0xcbd5e1).into(), c_ink_muted(), "等待中".into()),
        };
        // 正在走的有速度和剩余时间，停下的说明停了多久
        let ago = format_ago(task.at, now_ms());
        if task.state.can_resume() && !ago.is_empty() {
            status = format!("{ago} · {status}");
        }
        let mut amount = if matches!(task.state, TaskState::Failed(_)) {
            // 位置留给失败原因
            format!("{pct}%")
        } else if task.total == 0 && task.dir {
            "正在统计…".to_owned()
        } else {
            format!("{} / {} · {pct}%", format_size(task.done), format_size(task.total))
        };
        if task.dir && task.files_total > 0 && !matches!(task.state, TaskState::Failed(_)) {
            amount.push_str(&format!(" · {}/{} 个文件", task.files_done, task.files_total));
        }

        let filled = motion::follow(format!("ft-bar-{id}"), pct as f32 / 100.0, window, cx);
        let fill = div().h_full().w(relative(filled)).bg(bar);
        let track = div().w_full().h(px(4.0)).bg(c_seg_track());
        let track = if matches!(task.state, TaskState::Preparing | TaskState::Checking) {
            // 没有进度可报，整条起伏
            let fill = if pct == 0 { fill.w_full().bg(bar.opacity(0.35)) } else { fill };
            track.child(motion::breathe(("ft-busy", id as usize), fill))
        } else {
            track.child(fill)
        };

        let text_btn = |label: &'static str, primary: bool| {
            div()
                .id(("ft-resume", id as usize))
                .px(px(10.0))
                .py(px(2.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .font_weight(FontWeight::MEDIUM)
                .bg(if primary { c_blue() } else { c_blue_soft() })
                .text_color(if primary { rgb(0xffffff).into() } else { c_blue() })
                .hover(move |s| s.bg(if primary { c_blue_hover() } else { rgb(0xdbeafe).into() }))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.session.resume(id);
                    this.refresh_queue(cx);
                    cx.notify();
                }))
        };
        let pause = task.state.can_pause().then(|| {
            row_btn(("ft-pause", id as usize), IconName::Pause, false).on_click(cx.listener(move |this, _, _, cx| {
                this.session.queue().pause(id);
                this.refresh_queue(cx);
                cx.notify();
            }))
        });
        let resume = task.state.can_resume().then(|| text_btn("继续", task.state == TaskState::Interrupted));
        let cancel = row_btn(("ft-cancel", id as usize), IconName::X, true).on_click(cx.listener(move |this, _, _, cx| {
            this.session.queue().cancel(id);
            this.refresh_queue(cx);
            cx.notify();
        }));

        div()
            .w_full()
            .h(px(OPEN_ROW))
            .px(px(20.0))
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(9.0))
            .border_b_1()
            .border_color(rgba(0x0f172a0d))
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(file_icon(&task.name, task.dir))
                            .child(name(task))
                            .child(route(task)),
                    )
                    .child(div().flex().flex_shrink_0().items_center().gap(px(4.0)).children(pause).children(resume).child(cancel)),
            )
            .child(track)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap(px(8.0))
                    .child(div().flex_shrink_0().text_color(c_ink_muted()).child(amount))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .gap(px(4.0))
                            .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).text_color(status_color).child(status))
                            .when(task.restarted, |el| {
                                el.child(div().flex_shrink_0().text_color(c_ink_muted()).child("· 已重新开始"))
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_finished(&self, task: &TaskView, cx: &mut Context<Self>) -> AnyElement {
        let id = task.id;
        let done = task.state == TaskState::Done;
        let label = match (done, task.direction) {
            (false, _) => "已取消",
            (true, Direction::Upload) => "✓ 已发送",
            (true, Direction::Download) => "✓ 已接收",
        };
        let mut about = Vec::new();
        if done && task.dir {
            about.push(format!("{} 个文件", task.files_done));
        }
        if done {
            about.push(format_size(task.total));
        }
        about.push(format_ago(task.at, now_ms()));
        about.retain(|part| !part.is_empty());
        div()
            .w_full()
            .h(px(DONE_ROW))
            .px(px(20.0))
            .flex()
            .items_center()
            .gap(px(12.0))
            .border_b_1()
            .border_color(rgba(0x0f172a0a))
            .text_xs()
            .child(file_icon(&task.name, task.dir))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(div().flex().child(name(task)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(10.0))
                            .child(route(task))
                            .child(div().text_color(c_ink_muted()).child(about.join(" · "))),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(if done { c_green_text() } else { c_ink_muted() })
                    .child(label),
            )
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(4.0))
                    .when(done, |el| {
                        el.child(
                            row_btn(("ft-locate", id as usize), IconName::FolderOpen, false)
                                .on_click(cx.listener(move |this, _, _, cx| this.reveal_task(id, cx))),
                        )
                    })
                    .child(row_btn(("ft-remove", id as usize), IconName::Trash, true).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.session.queue().remove(id);
                            this.refresh_queue(cx);
                            cx.notify();
                        },
                    ))),
            )
            .into_any_element()
    }

    /// 在系统的资源管理器里选中任务的文件：收到的是保存的位置，发出的是本机的原文件。
    fn reveal_task(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(path) = self.session.queue().local_path(id) {
            self.reveal(path, cx);
        }
    }

    /// 在系统的资源管理器里打开本机文件所在的文件夹并选中它。
    pub(super) fn reveal(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        // 网络盘可能很慢，不在界面线程上碰文件
        cx.spawn(async move |this, cx| {
            let found = cx.background_executor().spawn(async move { crate::platform::reveal(&path) }).await;
            if !found {
                let _ = this.update(cx, |view, cx| view.show_toast("找不到这个文件，可能已被移动或删除", cx));
            }
        })
        .detach();
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn name(task: &TaskView) -> Div {
    div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(task.name.clone())
}

/// 从哪边到哪边。
fn route(task: &TaskView) -> Div {
    let (from, to) = match task.direction {
        Direction::Upload => (Side::Local, Side::Remote),
        Direction::Download => (Side::Remote, Side::Local),
    };
    let end = |side: Side| {
        div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .text_color(side.text_color())
            .child(pixel_dot(5.0, side.color()))
            .child(side.name())
    };
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap(px(4.0))
        .child(end(from))
        .child(div().text_color(rgb(0xcbd5e1)).child("→"))
        .child(end(to))
}

/// 任务行里的图标按钮；`danger` 是取消、移除这类，悬停时变红。
fn row_btn(id: impl Into<ElementId>, icon: IconName, danger: bool) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(28.0))
        .rounded(px(6.0))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(if danger { c_ink_muted() } else { c_ink_sub() })
        .hover(move |s| if danger { s.bg(c_rose_soft()).text_color(c_rose()) } else { s.bg(c_block_hover()).text_color(c_ink()) })
        .child(tinted_icon(icon, 15.0))
}
