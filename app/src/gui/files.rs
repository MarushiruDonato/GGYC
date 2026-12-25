//! 独立的文件传输窗口：一台设备一个。这里是窗口、顶栏、底行、弹窗和开关窗口、退出前的询问；
//! 单侧栏在 [`pane`]，右键菜单和文件管理在 [`manage`]，队列气泡在 [`queue`]，动效在 [`motion`]。
//!
//! 界面状态靠定时比较 [`FileSession::version`] 刷新。不能等 `backend.changed`：它只唤醒一个等待者，
//! 会抢走主窗口的通知。

mod logic;
mod manage;
mod motion;
mod pane;
mod queue;

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use file_transfer::{
    Direction, TaskState,
    queue::{Conflict, Decision, Snapshot},
};
use gpui_kit::{
    assets::IconName,
    component::{Icon, IconName as ComponentIconName},
    prelude::FluentBuilder as _,
    *,
};

use self::{
    logic::format_size,
    manage::{Clip, Deletion, FileMenu},
    motion::Flow,
    pane::{ColDrag, ColResize, Pane},
    queue::QueueFilter,
};
use super::{
    apply_ui_font, c_amber, c_block, c_blue, c_canvas, c_card, c_glass_rail, c_green, c_green_text, c_hairline, c_ink,
    c_ink_muted, c_ink_sub, c_rose, c_violet,
    pages::{primary_btn, soft_btn},
    pixel::{c_px_cyan, c_px_violet, pixel_accent_bar, pixel_dot, pixel_gg_watermark, pixel_nav_indicator},
    win_caption_btn,
};
use crate::{
    backend::Backend,
    files::link::{FileSession, LinkState},
    prompt::PromptKind,
};

/// 刷新间隔。
const TICK: Duration = Duration::from_millis(150);
const TOAST: Duration = Duration::from_millis(3200);
/// 底行（提示文字和队列胶囊）的高度，以及它离窗口下沿的空隙
const FOOT_H: f32 = 30.0;
const FOOT_GAP: f32 = 14.0;
/// 队列气泡浮在底行上方
const ABOVE_FOOT: f32 = FOOT_GAP + FOOT_H + 8.0;
/// 底行右侧留给队列胶囊的宽度，提示条不伸进去
const PILL_ROOM: f32 = 184.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Side {
    Local,
    Remote,
}

impl Side {
    fn other(self) -> Self {
        match self {
            Self::Local => Self::Remote,
            Self::Remote => Self::Local,
        }
    }

    fn ix(self) -> usize {
        self as usize
    }

    fn name(self) -> &'static str {
        match self {
            Self::Local => "本机",
            Self::Remote => "远端",
        }
    }

    fn color(self) -> Hsla {
        match self {
            Self::Local => c_px_cyan(),
            Self::Remote => c_px_violet(),
        }
    }

    fn text_color(self) -> Hsla {
        match self {
            Self::Local => rgb(0x0e7490).into(),
            Self::Remote => c_violet(),
        }
    }
}

/// 已经打开的文件传输窗口，按设备。
#[derive(Default)]
struct Windows(HashMap<String, (AnyWindowHandle, WeakEntity<FilesView>)>);

impl Global for Windows {}

/// 打开和一台设备的文件传输窗口；已经开着就叫到前面。
pub(crate) fn open(backend: Arc<Backend>, device_id: &str, display: Option<DisplayId>, cx: &mut App) -> anyhow::Result<()> {
    if let Some((handle, _)) = cx.default_global::<Windows>().0.get(device_id).cloned()
        && handle.update(cx, |_, _, _| ()).is_ok()
    {
        bring_to_front(handle, cx);
        return Ok(());
    }
    let snap = backend.snapshot();
    let device_name = snap
        .devices
        .iter()
        .find(|d| d.id.to_string() == device_id)
        .map_or_else(|| "远端电脑".to_owned(), |d| d.name.clone());
    let session = backend.open_files(device_id)?;
    let (w, h) = snap.ui_state.files.window_size.unwrap_or((980, 640));
    let bounds = Bounds::centered(display, size(px(w.max(680) as f32), px(h.max(480) as f32)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id: display,
        window_min_size: Some(size(px(680.0), px(480.0))),
        window_background: WindowBackgroundAppearance::Blurred,
        titlebar: Some(TitlebarOptions {
            title: Some(format!("文件传输 - {device_name}").into()),
            appears_transparent: true,
            traffic_light_position: cfg!(target_os = "macos").then_some(point(px(12.0), px(12.0))),
        }),
        ..Default::default()
    };
    let (id, local_name) = (device_id.to_owned(), snap.local_name.clone());
    let owner = backend.clone();
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        let view = cx.new(|cx| FilesView::new(owner, id, device_name, local_name, session, window, cx));
        // Alt+F4、任务栏关闭和自绘的关闭按钮都走这里
        let closing = view.downgrade();
        window.on_window_should_close(cx, move |_, cx| closing.update(cx, |v, cx| v.should_close(cx)).unwrap_or(true));
        view
    });
    match opened {
        Ok((handle, view)) => {
            cx.default_global::<Windows>().0.insert(device_id.to_owned(), (handle, view.downgrade()));
            bring_to_front(handle, cx);
            Ok(())
        }
        Err(err) => {
            backend.close_files(device_id);
            Err(err)
        }
    }
}

/// 从会话工具条打开时，前台是另一个线程的会话窗口，新窗口不会自己到前面来。
/// Windows 上 `cx.activate` 什么也不做，`activate_window` 会模拟按一下 Alt，可能被会话窗口传给对方，所以直接置前。
fn bring_to_front(handle: AnyWindowHandle, cx: &mut App) {
    #[cfg(target_os = "windows")]
    cx.spawn(async move |cx| {
        // 置前会马上触发窗口消息，要等手上的更新结束、也不能放在 `update` 里面
        if let Ok(Some(hwnd)) = handle.update(cx, |_, window, _| crate::platform::window_hwnd(&*window)) {
            crate::platform::raise(hwnd);
        }
    })
    .detach();
    #[cfg(not(target_os = "windows"))]
    {
        let _ = handle.update(cx, |_, window, _| window.activate_window());
        cx.activate(true);
    }
}

/// 设备取消配对后关掉它的窗口。
pub(crate) fn close_window(device_id: &str, cx: &mut App) {
    if let Some((handle, _)) = cx.default_global::<Windows>().0.remove(device_id) {
        cx.defer(move |cx| {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        });
    }
}

/// 同一时间只弹一个询问。
static ASKING: AtomicBool = AtomicBool::new(false);
/// 已经决定退出：主窗口的处理循环据此停下。
static QUITTING: AtomicBool = AtomicBool::new(false);

pub(crate) fn quitting() -> bool {
    QUITTING.load(Ordering::Relaxed)
}

/// 有没传完的任务时弹窗问一句，同意后执行 `then`；没有时马上（下一轮事件循环）执行。
/// 用户不同意就什么都不做。
pub(crate) fn confirm_leave(backend: &Arc<Backend>, update: bool, cx: &mut App, then: impl FnOnce(&mut App) + 'static) {
    let count = backend.unfinished_files(None);
    if count == 0 {
        cx.defer(then);
        return;
    }
    if ASKING.swap(true, Ordering::Relaxed) {
        return;
    }
    let answer = backend.ask_user(PromptKind::LeaveTransfers { count, update });
    cx.spawn(async move |cx| {
        let yes = answer.await;
        ASKING.store(false, Ordering::Relaxed);
        if yes {
            cx.update(then);
        }
    })
    .detach();
}

/// 退出程序前调用：记下窗口布局，暂停并保存全部任务。
pub(crate) fn shutdown(backend: &Backend, cx: &mut App) {
    let views: Vec<_> = cx.default_global::<Windows>().0.values().map(|(_, v)| v.clone()).collect();
    for view in views {
        let _ = view.update(cx, |v, _| v.save_layout());
    }
    backend.close_all_files();
}

/// 退出整个程序（已经问过、或者没什么可问的）。
pub(crate) fn quit(backend: &Arc<Backend>, cx: &mut App) {
    QUITTING.store(true, Ordering::Relaxed);
    shutdown(backend, cx);
    backend.stop_host();
    #[cfg(target_os = "macos")]
    backend.wait_for_host_shutdown();
    cx.quit();
}

pub(crate) struct FilesView {
    backend: Arc<Backend>,
    device_id: String,
    device_name: String,
    local_name: String,
    session: Arc<FileSession>,
    panes: [Pane; 2],
    /// 最后操作的那一栏，Ctrl+A 作用在它上面
    active: Side,
    seen: u64,
    link: LinkState,
    snap: Snapshot,
    /// 见过的任务以及它是不是已经停下（完成、失败），用来发现刚传完的
    settled: HashMap<u64, bool>,
    queue_open: bool,
    queue_filter: QueueFilter,
    queue_list: ListState,
    /// 队列里当前显示的任务：(编号, 是否单行)
    queue_rows: Vec<(u64, bool)>,
    /// 上次更新“几分钟前”的时间
    clock: Instant,
    /// 提示条显示到什么时候；文字单独留着，淡出时还要画
    toast: Option<Instant>,
    toast_text: String,
    /// 最近一次同名询问，弹窗淡出时还要画
    last_conflict: Option<Conflict>,
    /// 同名弹窗里勾了“均按此方式处理”
    apply_all: bool,
    confirm_close: bool,
    /// 右键菜单；`last_menu` 淡出时还要画
    menu: Option<FileMenu>,
    last_menu: Option<FileMenu>,
    clip: Option<Clip>,
    /// 等确认的删除；`last_deletion` 淡出时还要画
    deleting: Option<Deletion>,
    last_deletion: Option<Deletion>,
    /// 删除确认里的“取消”按钮
    cancel_focus: FocusHandle,
    job_id: u64,
    /// 拖动的起始栏和项目名。拖动选中项时整组都要能传入。
    drag_from: Option<(Side, String)>,
    resize: Option<ColResize>,
    cols_dirty: bool,
    /// 最近一次非最大化时的窗口大小
    window_size: Option<(u32, u32)>,
    focus: FocusHandle,
}

impl FilesView {
    fn new(
        backend: Arc<Backend>, device_id: String, device_name: String, local_name: String, session: Arc<FileSession>,
        window: &mut Window, cx: &mut Context<Self>,
    ) -> Self {
        let panes = [Pane::new(Side::Local, window, cx), Pane::new(Side::Remote, window, cx)];
        let snap = session.queue().snapshot();
        let settled = snap.tasks.iter().map(|t| (t.id, settled(&t.state))).collect();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        // 窗口关掉后 update_in 失败，定时器随之结束
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update_in(cx, |view, _, cx| view.tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let mut view = Self {
            backend,
            device_id,
            device_name,
            local_name,
            session,
            panes,
            active: Side::Local,
            seen: 0,
            link: LinkState::Connecting("正在联系对方…".into()),
            snap,
            settled,
            queue_open: false,
            queue_filter: QueueFilter::All,
            queue_list: ListState::new(0, ListAlignment::Top, px(200.0)),
            queue_rows: Vec::new(),
            clock: Instant::now(),
            toast: None,
            toast_text: String::new(),
            last_conflict: None,
            apply_all: false,
            confirm_close: false,
            menu: None,
            last_menu: None,
            clip: None,
            deleting: None,
            last_deletion: None,
            cancel_focus: cx.focus_handle(),
            job_id: 0,
            drag_from: None,
            resize: None,
            cols_dirty: false,
            window_size: None,
            focus,
        };
        view.load_saved(Side::Local);
        view.load_saved(Side::Remote);
        view.open_local_home(cx);
        view.tick(cx);
        view
    }

    fn pane(&self, side: Side) -> &Pane {
        &self.panes[side.ix()]
    }

    fn pane_mut(&mut self, side: Side) -> &mut Pane {
        &mut self.panes[side.ix()]
    }

    fn show_toast(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.toast_text = message.into();
        self.toast = Some(Instant::now() + TOAST);
        cx.notify();
    }

    fn tick(&mut self, cx: &mut Context<Self>) {
        if self.toast.as_ref().is_some_and(|until| Instant::now() >= *until) {
            self.toast = None;
            cx.notify();
        }
        if self.queue_open && self.clock.elapsed() >= queue::CLOCK {
            self.clock = Instant::now();
            cx.notify();
        }
        // 列宽拖完了再存
        if self.cols_dirty && !cx.has_active_drag() {
            self.cols_dirty = false;
            self.save_layout();
        }
        let version = self.session.version();
        if version == self.seen {
            return;
        }
        self.seen = version;
        let link = self.session.state();
        if link != self.link {
            let connected = link == LinkState::Connected;
            self.link = link;
            if connected {
                self.remote_connected(cx);
            }
        }
        self.refresh_queue(cx);
        if self.snap.conflict.is_none() {
            self.apply_all = false;
        }
        cx.notify();
    }

    /// 取队列的新状态：提示刚传完的，刷新受影响的目录。
    fn refresh_queue(&mut self, cx: &mut Context<Self>) {
        self.snap = self.session.queue().snapshot();
        if self.snap.conflict.is_some() {
            self.last_conflict = self.snap.conflict.clone();
        }
        let mut notices = self.session.queue().take_notices();
        let mut stale = HashSet::new();
        let mut finished = None;
        let mut settled_now = HashMap::with_capacity(self.snap.tasks.len());
        for task in &self.snap.tasks {
            let now = settled(&task.state);
            if now && !self.settled.get(&task.id).copied().unwrap_or(false) {
                let side = match task.direction {
                    Direction::Upload => Side::Remote,
                    Direction::Download => Side::Local,
                };
                if logic::same_path(&self.pane(side).path, &task.dest) {
                    stale.insert(side);
                }
                if task.state == TaskState::Done {
                    let verb = if side == Side::Remote { "已发送" } else { "已接收" };
                    finished = Some(format!("{verb}：{}", task.name));
                }
            }
            settled_now.insert(task.id, now);
        }
        self.settled = settled_now;
        // 需要用户知道的提示优先于“已发送”
        if let Some(message) = notices.pop().or(finished) {
            self.show_toast(message, cx);
        }
        for side in stale {
            self.reload(side, cx);
        }
        self.sync_queue_rows();
    }

    fn toggle_queue(&mut self, open: bool, cx: &mut Context<Self>) {
        self.queue_open = open;
        if open {
            for pane in &mut self.panes {
                pane.dropdown = false;
            }
        }
        cx.notify();
    }

    /// 返回是否现在就关。有没传完的任务时先在窗口里问。
    fn should_close(&mut self, cx: &mut Context<Self>) -> bool {
        if self.backend.unfinished_files(Some(&self.device_id)) > 0 {
            self.confirm_close = true;
            cx.notify();
            return false;
        }
        self.finish(cx);
        true
    }

    fn finish(&mut self, cx: &mut Context<Self>) {
        self.save_layout();
        cx.default_global::<Windows>().0.remove(&self.device_id);
        self.backend.close_files(&self.device_id);
    }

    fn save_layout(&mut self) {
        let size = self.window_size;
        let (local, remote) = (self.panes[0].columns, self.panes[1].columns);
        self.backend.mutate_ui_state(|u| {
            u.files.window_size = size.or(u.files.window_size);
            u.files.local_columns = local;
            u.files.remote_columns = remote;
        });
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        if key.key == "escape" {
            if self.confirm_close {
                self.confirm_close = false;
            } else if self.deleting.is_some() {
                self.cancel_delete(window, cx);
            } else if self.menu.is_some() {
                self.close_menu(cx);
            } else if self.panes.iter().any(|p| p.renaming.is_some()) {
                for pane in &mut self.panes {
                    pane.renaming = None;
                }
            } else if self.queue_open {
                self.queue_open = false;
            } else {
                for pane in &mut self.panes {
                    pane.dropdown = false;
                }
            }
            cx.notify();
            return;
        }
        // 输入框里的按键归输入框；弹窗开着时不动后面的文件
        let free = self.snap.conflict.is_none() && !self.confirm_close && self.deleting.is_none();
        if !free || !self.focus.is_focused(window) || self.manage_key(key, window, cx) {
            return;
        }
        let primary = if cfg!(target_os = "macos") { key.modifiers.platform } else { key.modifiers.control };
        if key.key == "a" && primary {
            self.select_all(self.active, cx);
        }
    }

    // ─── 渲染 ────────────────────────────────────────────────────────────

    fn render_header(&self, maximized: bool, narrow: bool, cx: &mut Context<Self>) -> AnyElement {
        let name_max = px(if narrow { 92.0 } else { 160.0 });
        let speed = match (self.snap.download_speed, self.snap.upload_speed) {
            (0, 0) => None,
            (down, 0) => Some(format!("↓ {}/s", format_size(down))),
            (0, up) => Some(format!("↑ {}/s", format_size(up))),
            (down, up) => Some(format!("⇅ {}/s", format_size(down + up))),
        };
        let (dot, color, text) = match &self.link {
            LinkState::Connecting(_) => (c_amber(), c_ink_sub(), "连接中".to_owned()),
            LinkState::Lost { .. } => (c_rose(), c_rose(), "连接中断".to_owned()),
            LinkState::Connected => match speed {
                Some(speed) => (c_blue(), c_blue(), speed),
                None => (c_green(), c_green_text(), "已连接".to_owned()),
            },
        };
        let flow = match &self.link {
            LinkState::Connecting(_) => Flow::Forward,
            LinkState::Lost { .. } => Flow::Off,
            LinkState::Connected => match (self.snap.upload_speed, self.snap.download_speed) {
                (0, 0) => Flow::Still,
                (up, down) if up >= down => Flow::Forward,
                _ => Flow::Backward,
            },
        };
        let end = |name: &str| div().max_w(name_max).truncate().font_weight(FontWeight::SEMIBOLD).child(name.to_owned());
        let pill = div()
            .flex_shrink_0()
            .h(px(30.0))
            .px(px(12.0))
            .rounded_full()
            .bg(rgba(0xffffffd1))
            .border_1()
            .border_color(c_hairline())
            .flex()
            .items_center()
            .gap(px(if narrow { 6.0 } else { 10.0 }))
            .text_xs()
            .child(pixel_dot(6.0, c_px_cyan()))
            .child(end(&self.local_name))
            .when(!narrow, |el| el.child(div().text_color(Side::Local.text_color()).child("本机")))
            .child(motion::bridge("ft-bridge", flow))
            .when(!narrow, |el| el.child(div().text_color(Side::Remote.text_color()).child("远端")))
            .child(end(&self.device_name))
            .child(pixel_dot(6.0, c_px_violet()))
            .child(div().w(px(1.0)).h(px(14.0)).bg(c_hairline()))
            .child(pixel_dot(6.0, dot))
            .child(div().font_weight(FontWeight::SEMIBOLD).text_color(color).child(text))
            .when(matches!(self.link, LinkState::Lost { .. }), |el| {
                el.child(
                    div()
                        .id("ft-pill-reconnect")
                        .cursor_pointer()
                        // 胶囊本身用来拖窗口，这里要能点
                        .occlude()
                        .text_color(c_blue())
                        .child("重新连接")
                        .on_click(cx.listener(|this, _, _, _| this.session.reconnect())),
                )
            });
        let drag = || div().h_full().window_control_area(WindowControlArea::Drag);
        div()
            .h(px(48.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .bg(c_glass_rail())
            .border_b_1()
            .border_color(c_hairline())
            .child(
                drag()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .pl(px(if cfg!(target_os = "macos") { 76.0 } else { 14.0 }))
                    .child(img("logo/logo-square.png").size(px(22.0)).flex_shrink_0())
                    .when(!narrow, |el| {
                        el.child(div().flex_shrink_0().text_sm().font_weight(FontWeight::BOLD).child("文件传输"))
                            .child(pixel_accent_bar())
                    }),
            )
            .child(drag().flex_shrink_0().flex().items_center().child(pill))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .child(drag().flex_1())
                    .when(!cfg!(target_os = "macos"), |el| {
                        el.child(win_caption_btn("ft-min", ComponentIconName::WindowMinimize, WindowControlArea::Min, false))
                            .child(win_caption_btn(
                                "ft-max",
                                if maximized { ComponentIconName::WindowRestore } else { ComponentIconName::WindowMaximize },
                                WindowControlArea::Max,
                                false,
                            ))
                            .child(win_caption_btn("ft-close", ComponentIconName::WindowClose, WindowControlArea::Close, true))
                    }),
            )
            .into_any_element()
    }

    /// 盖在底行的操作提示上：不挡栏底的已选项，也不碰队列气泡和胶囊。
    fn render_toast(&self, shown: f32, window_w: f32, cx: &mut Context<Self>) -> AnyElement {
        div()
            .absolute()
            .bottom(px(FOOT_GAP - 3.0 - 10.0 * (1.0 - shown)))
            .opacity(shown)
            .left(px(16.0))
            .max_w(px(window_w - 16.0 - PILL_ROOM))
            .px(px(14.0))
            .py(px(8.0))
            .rounded(px(10.0))
            .bg(rgba(0x18181beb))
            .flex()
            .items_center()
            .gap(px(10.0))
            .occlude()
            .child(pixel_nav_indicator())
            .child(div().min_w_0().truncate().text_xs().text_color(rgb(0xf8fafc)).child(self.toast_text.clone()))
            .child(
                div()
                    .id("ft-toast-close")
                    .size(px(18.0))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(0x94a3b8))
                    .hover(|s| s.text_color(rgb(0xffffff)))
                    .child("×")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toast = None;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_conflict(&self, conflict: &Conflict, shown: f32, cx: &mut Context<Self>) -> AnyElement {
        let id = conflict.id;
        let source = match conflict.direction {
            Direction::Upload => "本机源文件",
            Direction::Download => "远端源文件",
        };
        let card = |label: &str, info: file_transfer::proto::FileInfo| {
            div()
                .flex_1()
                .p(px(10.0))
                .rounded(px(8.0))
                .bg(c_card())
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(div().text_color(c_ink_muted()).child(label.to_owned()))
                .child(div().font_weight(FontWeight::SEMIBOLD).child(format_size(info.size)))
                .child(div().text_color(c_ink_muted()).child(logic::format_time(info.mtime)))
        };
        let apply_all = self.apply_all;
        modal(
            shown,
            440.0,
            None,
            div()
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_base().font_weight(FontWeight::BOLD).child("目标目录已有同名文件"))
                        .child(pane::icon_btn("ft-conflict-x", IconName::X, cx.listener(move |this, _, _, cx| this.resolve(id, Decision::Skip, false, cx)))),
                )
                .child(pixel_accent_bar())
                .child(
                    div()
                        .p(px(12.0))
                        .rounded(px(12.0))
                        .bg(c_block())
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .text_xs()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(pane::file_icon(&conflict.rel, false))
                                .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(conflict.rel.clone())),
                        )
                        .child(div().flex().gap(px(8.0)).child(card(source, conflict.source)).child(card("目标已有文件", conflict.existing))),
                )
                .child(
                    div()
                        .id("ft-apply-all")
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(c_ink_sub())
                        .child(pane::checkbox(apply_all, false))
                        .child("本次会话均按此方式处理")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.apply_all = !this.apply_all;
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(8.0))
                        .child(soft_btn("ft-skip", None, "跳过", cx.listener(move |this, _, _, cx| this.resolve(id, Decision::Skip, true, cx))))
                        .child(soft_btn("ft-keep", None, "保留两者", cx.listener(move |this, _, _, cx| this.resolve(id, Decision::KeepBoth, true, cx))))
                        .child(primary_btn("ft-overwrite", None, "覆盖文件", cx.listener(move |this, _, _, cx| this.resolve(id, Decision::Overwrite, true, cx)))),
                ),
        )
    }

    /// 答复同名询问；`remember` 时按弹窗里的勾选决定要不要记住。
    fn resolve(&mut self, conflict: u64, decision: Decision, remember: bool, cx: &mut Context<Self>) {
        self.session.queue().resolve(conflict, decision, remember && self.apply_all);
        cx.notify();
    }

    fn render_close_confirm(&self, shown: f32, cx: &mut Context<Self>) -> AnyElement {
        let count = self.backend.unfinished_files(Some(&self.device_id));
        let message = if count == 0 {
            "任务都已经完成了。".to_owned()
        } else if self.session.copying() {
            "还有文件正在复制或传输。关闭后复制会取消，没传完的会暂停，下次打开可以继续".to_owned()
        } else {
            format!("还有 {count} 个任务没传完，关闭后会暂停，下次打开可以继续")
        };
        modal(
            shown,
            440.0,
            None,
            div()
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(div().text_base().font_weight(FontWeight::BOLD).child("关闭文件传输"))
                .child(pixel_accent_bar())
                .child(div().text_sm().text_color(c_ink_sub()).child(message))
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(10.0))
                        .child(soft_btn(
                            "ft-keep-open",
                            None,
                            "继续传输",
                            cx.listener(|this, _, _, cx| {
                                this.confirm_close = false;
                                cx.notify();
                            }),
                        ))
                        .child(primary_btn(
                            "ft-pause-close",
                            None,
                            "暂停并关闭",
                            cx.listener(|this, _, window, cx| {
                                this.finish(cx);
                                window.remove_window();
                            }),
                        )),
                ),
        )
    }
}

/// 不会再自己往下走的状态（传完、取消、失败）。
fn settled(state: &TaskState) -> bool {
    state.is_finished() || matches!(state, TaskState::Failed(_))
}

type OnOutside = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App)>;

/// 盖住顶栏以下的浅色遮罩和居中白卡；顶栏留着，弹窗时仍能拖动、最小化、关窗。
/// `on_outside` 是点在卡片外面时做什么。
fn modal(shown: f32, width: f32, on_outside: Option<OnOutside>, content: impl IntoElement) -> AnyElement {
    div()
        .absolute()
        .top(px(48.0))
        .bottom_0()
        .left_0()
        .right_0()
        .occlude()
        .opacity(shown)
        .bg(rgba(0xe2e8f09e))
        .flex()
        .items_center()
        .justify_center()
        .p(px(16.0))
        .child(
            div()
                .relative()
                .top(px(12.0 * (1.0 - shown)))
                .w_full()
                .max_w(px(width))
                .p(px(24.0))
                .rounded(px(16.0))
                .bg(c_card())
                .border_1()
                .border_color(c_hairline())
                .shadow(motion::shadow(shown))
                .when_some(on_outside, |el, f| el.on_mouse_down_out(f))
                .child(content),
        )
        .into_any_element()
}

impl Render for FilesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let (width, height) = (f32::from(viewport.width), f32::from(viewport.height));
        let maximized = window.is_maximized();
        if !maximized && width >= 680.0 {
            self.window_size = Some((width as u32, height as u32));
        }
        // 两栏等宽：外边距 14×2、栏间距 14、栏内边距 10×2、表格描边
        let table = ((width - 28.0 - 14.0) / 2.0 - 22.0).max(200.0);
        let local = self.render_pane(Side::Local, table, width, window, cx);
        let remote = self.render_pane(Side::Remote, table, width, window, cx);
        let header = self.render_header(maximized, width < 900.0, cx);
        let pill = self.render_queue_pill(cx);
        let popover = motion::shown("ft-queue-in", self.queue_open, window, cx)
            .map(|shown| self.render_queue(shown, width, height, window, cx));
        let toasted = motion::shown("ft-toast-in", self.toast.is_some(), window, cx);
        let toast = toasted.map(|shown| self.render_toast(shown, width, cx));
        let menu = motion::shown("ft-menu-in", self.menu.is_some(), window, cx)
            .zip(self.last_menu.clone())
            .map(|(shown, m)| self.render_menu(&m, shown, cx));
        let deletion = motion::shown("ft-delete-in", self.deleting.is_some(), window, cx)
            .zip(self.last_deletion.clone())
            .map(|(shown, d)| self.render_deletion(&d, shown, cx));
        let conflict = motion::shown("ft-conflict-in", self.snap.conflict.is_some(), window, cx)
            .zip(self.last_conflict.clone())
            .map(|(shown, c)| self.render_conflict(&c, shown, cx));
        let confirm = motion::shown("ft-confirm-in", self.confirm_close, window, cx)
            .map(|shown| self.render_close_confirm(shown, cx));

        apply_ui_font(div().size_full().relative().flex().flex_col().text_color(c_ink()))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key))
            .on_drag_move(cx.listener(|this, event: &DragMoveEvent<ColDrag>, _, cx| this.resize_column(event, cx)))
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .bg(c_canvas())
                    .flex()
                    .flex_col()
                    .px(px(14.0))
                    .pt(px(14.0))
                    .child(div().absolute().bottom(px(ABOVE_FOOT)).right(px(24.0)).child(pixel_gg_watermark()))
                    .child(div().flex_1().min_h_0().flex().gap(px(14.0)).child(local).child(remote))
                    .child(
                        div()
                            .h(px(FOOT_H))
                            .mt(px(10.0))
                            .mb(px(FOOT_GAP))
                            // 和栏里的内容对齐
                            .pl(px(12.0))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    // 提示条盖在这行字上，字让开，免得露出半句
                                    .opacity(1.0 - toasted.unwrap_or(0.0))
                                    .text_xs()
                                    .text_color(rgb(0xa1a1aa))
                                    .child("双击进入文件夹 · 悬停/拖拽互传 · 右键管理文件"),
                            )
                            .child(pill),
                    ),
            )
            .children(popover)
            .children(toast)
            .children(menu)
            .children(deletion)
            .children(conflict)
            .children(confirm)
    }
}

fn small_icon(name: IconName, size: f32, color: Hsla) -> Icon {
    Icon::new(name).size(px(size)).text_color(color)
}

/// 跟着外层文字颜色走的图标，悬停时一起变色。
fn tinted_icon(name: IconName, size: f32) -> Icon {
    Icon::new(name).size(px(size))
}
