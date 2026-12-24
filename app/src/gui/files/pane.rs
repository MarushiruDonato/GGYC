//! 一侧的文件栏：地址栏与收藏、三列文件列表、选择、拖拽互传。
//!
//! 排序结果缓存在 [`Pane::view`]，只在内容、筛选或排序方式变化时重算；列表用 `uniform_list` 只画看得见的行。

use std::{collections::HashSet, future::Future};

use file_transfer::{Code, DirAccess, Direction, Entry, fs::{READ_ONLY, Tree}, proto::{Place, Reply}, queue::Item};
use gpui_kit::{
    assets::IconName,
    component::{
        Sizable as _,
        input::{Escape, Input, InputEvent, InputState},
    },
    prelude::FluentBuilder as _,
    *,
};

use super::{
    FilesView, Side,
    logic::{self, SortKey, Trail, format_size},
    manage::Job,
    motion::{self, Flow},
    small_icon, tinted_icon,
};
use crate::{
    files::link::LinkState,
    gui::{
        c_amber, c_amber_soft, c_amber_text, c_block, c_blue, c_blue_hover, c_blue_soft, c_card, c_hairline, c_ink, c_ink_muted, c_ink_sub,
        c_rose, c_rose_soft,
        pages::{primary_btn, soft_btn},
        pixel::{pixel_corner_ornament, pixel_dot},
    },
    state::FileColumns,
};

const ROW_H: f32 = 38.0;
/// 隐藏的文件和文件夹的不透明度
const DIMMED: f32 = 0.55;
/// 栏底：只有项数时、出现操作坞时的高度
const FOOT_H: f32 = 24.0;
const DOCK_H: f32 = 38.0;
/// 新建文件夹那一行
const CREATE_H: f32 = 36.0;
/// 栏里各块之间的空隙
const GAP: f32 = 8.0;

#[derive(Debug, Clone, PartialEq)]
enum Load {
    Ready,
    Loading,
    Failed(Code, String),
}

pub(super) struct Pane {
    side: Side,
    /// 当前目录；空串是“此电脑”
    pub(super) path: String,
    pub(super) trail: Trail,
    /// 远端栏：连上后定过初始目录没有
    started: bool,
    pub(super) entries: Vec<Entry>,
    /// 未加载、加载失败和“此电脑”均没有当前目录的写权限。
    access: Option<DirAccess>,
    /// 筛选、排序后的 `entries` 下标
    pub(super) view: Vec<usize>,
    load: Load,
    /// 每次列目录加一，结果回来时对不上就丢掉
    seq: u64,
    /// 列目录期间又有文件传完，回来后再列一次
    dirty: bool,
    sort: SortKey,
    ascending: bool,
    pub(super) selected: HashSet<String>,
    selected_bytes: u64,
    pub(super) anchor: Option<String>,
    pub(super) columns: FileColumns,
    favorites: Vec<String>,
    places: Vec<Place>,
    pub(super) dropdown: bool,
    filter: Entity<InputState>,
    filtering: bool,
    path_input: Entity<InputState>,
    editing_path: bool,
    folder_input: Entity<InputState>,
    pub(super) creating: bool,
    /// 正在改名的那一项
    pub(super) renaming: Option<String>,
    pub(super) rename_input: Entity<InputState>,
    /// 刚粘贴完：之前就有的名字和粘贴的项数，刷新后选中新出现的
    pub(super) known: Option<(HashSet<String>, usize)>,
    pub(super) jobs: Vec<Job>,
    pub(super) scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl Pane {
    pub(super) fn new(side: Side, window: &mut Window, cx: &mut Context<FilesView>) -> Self {
        let filter = cx.new(|cx| InputState::new(window, cx).placeholder("筛选当前目录"));
        let path_input = cx.new(|cx| InputState::new(window, cx).placeholder("输入路径，回车跳转"));
        let folder_input = cx.new(|cx| InputState::new(window, cx).placeholder("新文件夹名称，回车创建"));
        let rename_input = cx.new(|cx| InputState::new(window, cx).placeholder("新名称"));
        let subscriptions = vec![
            cx.subscribe_in(&rename_input, window, move |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.commit_rename(side, window, cx);
                }
            }),
            cx.subscribe_in(&filter, window, move |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.rebuild_view(side, cx);
                }
            }),
            cx.subscribe_in(&path_input, window, move |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    let path = logic::normalize(&input.read(cx).value());
                    // 输入框要收起来了，焦点交回窗口，快捷键才有效
                    window.focus(&this.focus, cx);
                    this.navigate(side, path, cx);
                }
                InputEvent::Blur => {
                    this.pane_mut(side).editing_path = false;
                    cx.notify();
                }
                _ => {}
            }),
            cx.subscribe_in(&folder_input, window, move |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.create_folder(side, cx);
                    if !this.pane(side).creating {
                        window.focus(&this.focus, cx);
                    }
                }
            }),
        ];
        Self {
            side,
            path: String::new(),
            trail: Trail::default(),
            started: false,
            entries: Vec::new(),
            access: None,
            view: Vec::new(),
            load: Load::Loading,
            seq: 0,
            dirty: false,
            sort: SortKey::Name,
            ascending: true,
            selected: HashSet::new(),
            selected_bytes: 0,
            anchor: None,
            columns: FileColumns::default(),
            favorites: Vec::new(),
            places: Vec::new(),
            dropdown: false,
            filter,
            filtering: false,
            path_input,
            editing_path: false,
            folder_input,
            creating: false,
            renaming: None,
            rename_input,
            known: None,
            jobs: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        }
    }

    fn entry(&self, row: usize) -> Option<&Entry> {
        self.view.get(row).map(|&i| &self.entries[i])
    }

    pub(super) fn count_selected(&mut self) {
        self.selected_bytes =
            self.entries.iter().filter(|e| self.selected.contains(&e.name)).map(|e| e.size).sum();
    }

    /// 按当前内容、筛选和排序重算要显示的行；看不见的不再算选中。
    fn rebuild(&mut self, filter: &str) {
        self.view = logic::sorted_view(&self.entries, filter, self.sort, self.ascending);
        if !self.selected.is_empty() {
            let visible: HashSet<&str> = self.view.iter().map(|&i| self.entries[i].name.as_str()).collect();
            self.selected.retain(|n| visible.contains(n.as_str()));
        }
        if self.renaming.as_ref().is_some_and(|n| !self.view.iter().any(|&i| self.entries[i].name == *n)) {
            self.renaming = None;
        }
        self.count_selected();
    }

    /// 名字在 `names` 里的条目，写成传输要的样子。
    pub(super) fn items(&self, names: &HashSet<String>) -> Vec<Item> {
        self.view
            .iter()
            .map(|&i| &self.entries[i])
            .filter(|e| names.contains(&e.name))
            .map(|e| Item {
                path: logic::join(&self.path, &e.name),
                name: e.name.clone(),
                dir: e.dir,
                size: if e.dir { 0 } else { e.size },
            })
            .collect()
    }

    /// 只读目录也能选中、复制、拖出。只有“此电脑”里的盘符不能选。
    pub(super) fn browsing(&self) -> bool {
        !self.path.is_empty()
    }

    pub(super) fn access(&self) -> DirAccess {
        self.access.unwrap_or_default()
    }

    pub(super) fn may_edit(&self) -> bool {
        logic::may_edit(self.access(), &self.entries, &self.selected)
    }

    pub(super) fn accepts(&self, dest: &str, items: &[Item]) -> bool {
        let access = logic::target_access(&self.path, self.access(), &self.entries, dest);
        items.iter().all(|item| access.accepts(item.dir))
    }
}

/// “此电脑”的内容：常用位置里的盘符。
fn drives(places: &[Place]) -> Vec<Entry> {
    places
        .iter()
        .filter(|p| logic::is_drive_root(&p.path))
        .map(|p| Entry {
            name: p.path.clone(),
            dir: true,
            size: 0,
            mtime: 0,
            hidden: false,
            dimmed: false,
            access: p.access,
        })
        .collect()
}

// ─── 导航、列目录、传输 ──────────────────────────────────────────────────

impl FilesView {
    /// 读回保存的收藏和列宽。
    pub(super) fn load_saved(&mut self, side: Side) {
        let saved = self.backend.snapshot().ui_state.files;
        let (favorites, columns) = match side {
            Side::Local => (saved.local_favorites, saved.local_columns),
            Side::Remote => {
                (saved.remote_favorites.get(&self.device_id).cloned().unwrap_or_default(), saved.remote_columns)
            }
        };
        let pane = self.pane_mut(side);
        pane.favorites = favorites;
        pane.columns = columns;
    }

    fn reload_favorites(&mut self, side: Side) {
        let columns = self.pane(side).columns;
        self.load_saved(side);
        self.pane_mut(side).columns = columns;
    }

    fn toggle_favorite(&mut self, side: Side, path: String, cx: &mut Context<Self>) {
        self.edit_favorites(side, |list| match list.iter().position(|f| logic::same_path(f, &path)) {
            Some(at) => drop(list.remove(at)),
            None => list.push(path),
        });
        cx.notify();
    }

    pub(super) fn edit_favorites(&mut self, side: Side, edit: impl FnOnce(&mut Vec<String>)) {
        let device = self.device_id.clone();
        self.backend.mutate_ui_state(|u| {
            edit(match side {
                Side::Local => &mut u.files.local_favorites,
                Side::Remote => u.files.remote_favorites.entry(device).or_default(),
            })
        });
        self.reload_favorites(side);
    }

    pub(super) fn open_local_home(&mut self, cx: &mut Context<Self>) {
        let places = self.backend.local_places();
        cx.spawn(async move |this, cx| {
            let places = places.await;
            let _ = this.update(cx, |this, cx| {
                let pane = this.pane_mut(Side::Local);
                pane.places = places.places;
                // 等常用位置时用户可能已经自己跳走了
                if pane.seq == 0 {
                    pane.path = places.home;
                    this.reload(Side::Local, cx);
                }
            });
        })
        .detach();
    }

    /// 连上或重新连上。
    pub(super) fn remote_connected(&mut self, cx: &mut Context<Self>) {
        let places = self.session.places();
        let pane = self.pane_mut(Side::Remote);
        if let Some(places) = places {
            pane.places = places.places;
            if !pane.started {
                pane.started = true;
                pane.path = places.home;
            }
        }
        self.reload(Side::Remote, cx);
    }

    pub(super) fn navigate(&mut self, side: Side, path: String, cx: &mut Context<Self>) {
        let from = self.pane(side).path.clone();
        if from != path {
            self.pane_mut(side).trail.leave(from);
        }
        self.show_path(side, path, cx);
    }

    /// 后退或前进一步。
    fn step(&mut self, side: Side, forward: bool, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        if let Some(path) = pane.trail.step(forward, &pane.path) {
            self.show_path(side, path, cx);
        }
    }

    /// 鼠标侧键：指着哪一栏，哪一栏后退或前进。弹窗、菜单和队列气泡自己挡住鼠标，到不了这里。
    fn side_button(&mut self, side: Side, forward: bool, window: &Window, cx: &mut Context<Self>) {
        if window.is_window_active() && !cx.has_active_drag() {
            self.active = side;
            self.step(side, forward, cx);
        }
    }

    fn show_path(&mut self, side: Side, path: String, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        if pane.path != path {
            pane.access = None;
            pane.entries.clear();
            pane.view.clear();
            pane.selected.clear();
            pane.selected_bytes = 0;
            pane.anchor = None;
            pane.filtering = false;
            pane.creating = false;
            pane.renaming = None;
            pane.known = None;
            pane.scroll = UniformListScrollHandle::new();
        }
        pane.path = path;
        pane.dropdown = false;
        pane.editing_path = false;
        self.reload_favorites(side);
        self.reload(side, cx);
    }

    /// 重新列当前目录。已经显示着内容时保留滚动位置和选择。
    pub(super) fn reload(&mut self, side: Side, cx: &mut Context<Self>) {
        let remote_down = side == Side::Remote && self.link != LinkState::Connected;
        let pane = self.pane_mut(side);
        if remote_down {
            return;
        }
        // 同一个目录正在列：等它回来再列一次，连续传完很多文件时列表才能一直更新
        if pane.load == Load::Loading && !pane.entries.is_empty() {
            pane.dirty = true;
            return;
        }
        pane.seq += 1;
        pane.dirty = false;
        let (seq, path) = (pane.seq, pane.path.clone());
        if path.is_empty() {
            let listed = Tree { entries: drives(&pane.places), ..Tree::default() };
            return self.listed(side, seq, Ok(listed), cx);
        }
        pane.load = Load::Loading;
        cx.notify();
        match side {
            Side::Local => {
                let listing = self.backend.local_list(path);
                self.await_listing(side, seq, listing, cx);
            }
            Side::Remote => {
                let listing = self.session.list(path);
                self.await_listing(side, seq, listing, cx);
            }
        }
    }

    fn await_listing(
        &mut self, side: Side, seq: u64, listing: impl Future<Output = Reply<Tree>> + 'static, cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = listing.await;
            let _ = this.update(cx, |this, cx| this.listed(side, seq, result, cx));
        })
        .detach();
    }

    fn listed(&mut self, side: Side, seq: u64, result: Reply<Tree>, cx: &mut Context<Self>) {
        let filter = self.filter_text(side, cx);
        let pane = self.pane_mut(side);
        // 用户已经跳到别处，或者又发了新的请求
        if pane.seq != seq {
            return;
        }
        match result {
            Ok(listed) => {
                pane.entries = listed.entries;
                pane.access = pane.browsing().then_some(listed.access.unwrap_or(DirAccess::WRITABLE));
                pane.load = Load::Ready;
                if let Some((known, pasted)) = pane.known.take() {
                    let new: HashSet<_> = pane.entries.iter().map(|e| &e.name).filter(|n| !known.contains(*n)).cloned().collect();
                    // 数目对不上说明还混进了别的文件，分不清就不选
                    if new.len() == pasted {
                        pane.selected = new;
                    }
                }
                pane.rebuild(&filter);
            }
            Err(failure) => {
                pane.access = None;
                pane.entries.clear();
                pane.rebuild("");
                pane.load = Load::Failed(failure.code, failure.message);
            }
        }
        if !pane.access().folders {
            pane.creating = false;
        }
        if pane.renaming.is_some() && !pane.may_edit() {
            pane.renaming = None;
        }
        if std::mem::take(&mut pane.dirty) {
            self.reload(side, cx);
        }
        cx.notify();
    }

    fn filter_text(&self, side: Side, cx: &App) -> String {
        let pane = self.pane(side);
        if pane.filtering { pane.filter.read(cx).value().to_string() } else { String::new() }
    }

    pub(super) fn rebuild_view(&mut self, side: Side, cx: &mut Context<Self>) {
        let filter = self.filter_text(side, cx);
        self.pane_mut(side).rebuild(&filter);
        cx.notify();
    }

    pub(super) fn select_all(&mut self, side: Side, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        // “此电脑”里的盘符不能传
        if pane.browsing() {
            pane.selected = pane.view.iter().map(|&i| pane.entries[i].name.clone()).collect();
            pane.count_selected();
            cx.notify();
        }
    }

    fn toggle_all(&mut self, side: Side, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        if !pane.view.is_empty() && pane.selected.len() == pane.view.len() {
            pane.selected.clear();
            pane.selected_bytes = 0;
            cx.notify();
        } else {
            self.select_all(side, cx);
        }
    }

    pub(super) fn clear_selection(&mut self, side: Side, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        pane.selected.clear();
        pane.selected_bytes = 0;
        cx.notify();
    }

    fn toggle_row(&mut self, side: Side, name: &str, range: bool, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        if !pane.browsing() {
            return;
        }
        if range {
            let names: Vec<&str> = pane.view.iter().map(|&i| pane.entries[i].name.as_str()).collect();
            logic::select_range(&mut pane.selected, &names, pane.anchor.as_deref(), name);
        } else {
            if !pane.selected.remove(name) {
                pane.selected.insert(name.to_owned());
            }
            pane.anchor = Some(name.to_owned());
        }
        pane.count_selected();
        cx.notify();
    }

    fn click_row(&mut self, side: Side, row: usize, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.active = side;
        window.focus(&self.focus, cx);
        let pane = self.pane(side);
        let Some(entry) = pane.entry(row) else { return };
        let (name, dir) = (entry.name.clone(), entry.dir);
        let range = event.modifiers().shift;
        if event.click_count() < 2 {
            return self.toggle_row(side, &name, range, cx);
        }
        if !dir && event.click_count() > 2 {
            return;
        }
        // 对方的文件不在这台电脑上，没有位置可打开：双击只选中
        if !dir && side == Side::Remote {
            if !self.pane(side).selected.contains(&name) {
                self.toggle_row(side, &name, false, cx);
            }
            return;
        }
        // 双击的第一下已经改过一次选中，改回来
        self.toggle_row(side, &name, false, cx);
        let path = logic::join(&self.pane(side).path, &name);
        if dir {
            self.navigate(side, path, cx);
        } else {
            self.reveal(path.into(), cx);
        }
    }

    /// 把 `from` 栏里这些名字传到对面的当前目录。
    fn send(&mut self, from: Side, names: &HashSet<String>, cx: &mut Context<Self>) {
        let source = self.pane(from);
        if !source.browsing() {
            return;
        }
        let items = source.items(names);
        if items.is_empty() {
            return;
        }
        let to = from.other();
        let dest = self.pane(to).path.clone();
        if dest.is_empty() {
            let message = if to == Side::Remote && !self.pane(to).started {
                "还没有连上对方".to_owned()
            } else {
                format!("{}栏停在“此电脑”，请先打开一个文件夹", to.name())
            };
            return self.show_toast(message, cx);
        }
        self.enqueue(from, items, &dest, cx);
    }

    /// 把 `from` 一侧的这些文件传到对面的 `dest`。
    pub(super) fn enqueue(&mut self, from: Side, items: Vec<Item>, dest: &str, cx: &mut Context<Self>) {
        if !self.pane(from.other()).accepts(dest, &items) {
            return self.show_toast(READ_ONLY, cx);
        }
        let direction = if from == Side::Local { Direction::Upload } else { Direction::Download };
        self.session.queue().add(direction, items, dest);
        self.session.reconnect();
        self.clear_selection(from, cx);
        self.toggle_queue(true, cx);
        self.refresh_queue(cx);
    }

    pub(super) fn start_folder(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pane(side).browsing() {
            return self.show_toast("请先打开一个文件夹", cx);
        }
        if !self.pane(side).access().folders {
            return self.show_toast(READ_ONLY, cx);
        }
        let pane = self.pane_mut(side);
        pane.creating = true;
        pane.renaming = None;
        pane.folder_input.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn create_folder(&mut self, side: Side, cx: &mut Context<Self>) {
        let pane = self.pane(side);
        let name = pane.folder_input.read(cx).value().trim().to_string();
        let parent = pane.path.clone();
        if !pane.creating || !pane.access().folders {
            return;
        }
        if let Some(problem) = logic::name_problem(&name) {
            return self.show_toast(problem, cx);
        }
        self.pane_mut(side).creating = false;
        cx.notify();
        match side {
            Side::Local => {
                let made = self.backend.local_mkdir(parent.clone(), name.clone());
                self.await_folder(side, parent, name, made, cx);
            }
            Side::Remote => {
                let made = self.session.mkdir(parent.clone(), name.clone());
                self.await_folder(side, parent, name, made, cx);
            }
        }
    }

    fn await_folder(
        &mut self, side: Side, parent: String, name: String, made: impl Future<Output = Reply<String>> + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = made.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(_) => {
                    this.show_toast(format!("已创建文件夹：{name}"), cx);
                    if this.pane(side).path == parent {
                        this.reload(side, cx);
                    }
                }
                Err(failure) => this.show_toast(failure.message, cx),
            });
        })
        .detach();
    }

    pub(super) fn resize_column(&mut self, event: &DragMoveEvent<ColDrag>, cx: &mut Context<Self>) {
        let drag = *event.drag(cx);
        let Some(resize) = self.resize else { return };
        let width = (resize.width + f32::from(event.event.position.x - resize.x)).round();
        let columns = &mut self.pane_mut(drag.side).columns;
        match drag.column {
            SortKey::Modified => columns.mtime = Some(width.clamp(80.0, 220.0)),
            _ => columns.name = Some(width.clamp(110.0, 560.0)),
        }
        self.cols_dirty = true;
        cx.notify();
    }

    /// 双击分隔线：名称列按最长的文件名适应（已经适应时还原），日期列还原。
    fn fit_column(&mut self, side: Side, column: SortKey, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        if column == SortKey::Name {
            let longest = pane.view.iter().map(|&i| {
                let entry = &pane.entries[i];
                let badge = if entry.access.is_some_and(DirAccess::read_only) { 40.0 } else { 0.0 };
                logic::text_width(&entry.name) + badge
            }).fold(0.0, f32::max);
            let fit = (longest + 62.0).round().clamp(110.0, 560.0);
            pane.columns.name = if pane.columns.name.is_some_and(|w| (w - fit).abs() <= 8.0) { None } else { Some(fit) };
        } else {
            pane.columns.mtime = None;
        }
        self.cols_dirty = true;
        cx.notify();
    }

    fn sort_by(&mut self, side: Side, key: SortKey, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        pane.ascending = pane.sort != key || !pane.ascending;
        pane.sort = key;
        self.rebuild_view(side, cx);
    }
}

// ─── 拖拽 ──────────────────────────────────────────────────────────────

/// 从一栏拖到另一栏的文件。拖着选中的一项时带走全部选中项。
#[derive(Clone)]
struct DragFiles {
    from: Side,
    name: String,
    label: SharedString,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ColDrag {
    side: Side,
    column: SortKey,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ColResize {
    x: Pixels,
    width: f32,
}

/// 跟着鼠标走的小卡片；拖列宽时是空的。
struct DragPreview(Option<SharedString>);

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().when_some(self.0.clone(), |el, label| {
            el.ml(px(12.0))
                .mt(px(8.0))
                .max_w(px(260.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(c_card())
                .border_1()
                .border_color(c_blue())
                .shadow_md()
                .text_xs()
                .text_color(c_ink())
                .truncate()
                .child(label)
        })
    }
}

// ─── 小部件 ────────────────────────────────────────────────────────────

pub(super) fn icon_btn(
    id: impl Into<ElementId>, icon: IconName, on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    icon_action(id, icon, true, on_click)
}

fn icon_action(
    id: impl Into<ElementId>, icon: IconName, enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .size(px(26.0))
        .flex_shrink_0()
        .rounded(px(7.0))
        .flex()
        .items_center()
        .justify_center()
        .text_color(c_ink_sub())
        .child(tinted_icon(icon, 14.0))
        .when(enabled, |el| el.cursor_pointer().hover(|s| s.bg(c_card()).text_color(c_ink())).on_click(on_click))
        .when(!enabled, |el| el.opacity(0.35))
}

fn read_only_badge() -> Div {
    div()
        .flex_shrink_0()
        .rounded(px(5.0))
        .px(px(5.0))
        .py(px(1.0))
        .text_size(px(11.0))
        .text_color(c_amber_text())
        .bg(c_amber_soft())
        .child("只读")
}

/// 15px 复选框；`partial` 画横线。
pub(super) fn checkbox(checked: bool, partial: bool) -> Div {
    let on = checked || partial;
    div()
        .size(px(15.0))
        .flex_shrink_0()
        .rounded(px(4.0))
        .border_1()
        .border_color(if on { c_blue() } else { rgb(0xcbd5e1).into() })
        .bg(if on { c_blue() } else { c_card() })
        .flex()
        .items_center()
        .justify_center()
        .when(on, |el| {
            let icon = if partial { IconName::Minus } else { IconName::Check };
            el.child(small_icon(icon, 11.0, rgb(0xffffff).into()))
        })
}

pub(super) fn file_icon(name: &str, dir: bool) -> impl IntoElement {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    let (icon, color): (IconName, u32) = if dir {
        (IconName::Folder, 0xf59e0b)
    } else {
        match ext.as_str() {
            "pdf" => (IconName::FileText, 0xe11d48),
            "exe" | "apk" | "msi" => (IconName::AppWindow, 0x2563eb),
            "mp4" | "mkv" | "mov" | "avi" => (IconName::FilePlay, 0x7c3aed),
            "zip" | "7z" | "tar" | "gz" | "rar" => (IconName::FileArchive, 0xb45309),
            "csv" | "xml" | "json" | "xls" | "xlsx" => (IconName::FileSpreadsheet, 0x059669),
            "lnk" => (IconName::SquareArrowUpRight, 0x64748b),
            _ => (IconName::File, 0x71717a),
        }
    };
    div().flex_shrink_0().child(small_icon(icon, 16.0, rgb(color).into()))
}

/// 输入框外面的白底蓝边框。
fn field() -> Div {
    div().flex().items_center().rounded(px(7.0)).bg(c_card()).border_1().border_color(c_blue())
}

// ─── 渲染 ──────────────────────────────────────────────────────────────

impl FilesView {
    pub(super) fn render_pane(
        &mut self, side: Side, table: f32, window_w: f32, window: &mut Window, cx: &mut Context<Self>,
    ) -> AnyElement {
        let tag = if side == Side::Local { "l" } else { "r" };
        let filtering = motion::shown(format!("ft-filter-in-{tag}"), self.pane(side).filtering, window, cx);
        let creating = motion::shown(format!("ft-create-in-{tag}"), self.pane(side).creating, window, cx);
        let docked = motion::shown(format!("ft-dock-in-{tag}"), !self.pane(side).selected.is_empty(), window, cx);
        let menu = motion::shown(format!("ft-menu-in-{tag}"), self.pane(side).dropdown, window, cx);
        let group = if side == Side::Local { "ft-pane-local" } else { "ft-pane-remote" };
        let pane = self.pane(side);
        let title = format!("{}文件", side.name());
        let host = if side == Side::Local { &self.local_name } else { &self.device_name }.clone();
        let drop_allowed = self.drag_from.as_ref()
            .filter(|(from, _)| *from != side && cx.has_active_drag())
            .map(|(from, name)| {
                let source = self.pane(*from);
                logic::may_send(pane.access(), &source.entries, &source.selected, Some(name))
            });

        let filter_tool = if let Some(shown) = filtering {
            field()
                .w(px(26.0 + 118.0 * shown))
                .overflow_hidden()
                .h(px(26.0))
                .px(px(8.0))
                .gap(px(4.0))
                .on_action(cx.listener(move |this, _: &Escape, window, cx| {
                    this.pane_mut(side).filtering = false;
                    window.focus(&this.focus, cx);
                    this.rebuild_view(side, cx);
                }))
                .child(small_icon(IconName::Search, 12.0, c_ink_muted()))
                .child(div().flex_1().min_w_0().text_xs().child(Input::new(&pane.filter).appearance(false).xsmall()))
                .child(
                    div()
                        .id(("ft-filter-close", side.ix()))
                        .size(px(18.0))
                        .flex_shrink_0()
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(c_block()).text_color(c_ink()))
                        .text_xs()
                        .text_color(c_ink_muted())
                        .child("×")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.pane_mut(side).filtering = false;
                            window.focus(&this.focus, cx);
                            this.rebuild_view(side, cx);
                        })),
                )
                .into_any_element()
        } else {
            icon_btn(
                ("ft-search", side.ix()),
                IconName::Search,
                cx.listener(move |this, _, window, cx| {
                    let pane = this.pane_mut(side);
                    pane.filtering = true;
                    pane.filter.update(cx, |input, cx| {
                        input.set_value("", window, cx);
                        input.focus(window, cx);
                    });
                    cx.notify();
                }),
            )
            .into_any_element()
        };

        let title_row = div()
            .h(px(28.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .px(px(2.0))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(div().w(px(3.0)).h(px(15.0)).flex_shrink_0().bg(side.color()))
                    .child(div().flex_shrink_0().text_size(px(13.0)).font_weight(FontWeight::BOLD).child(title))
                    .when(pane.access.is_some_and(DirAccess::read_only), |el| el.child(read_only_badge()))
                    .when(window_w >= 1100.0, |el| {
                        el.child(div().min_w_0().truncate().text_xs().text_color(c_ink_muted()).child(host))
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .child(filter_tool)
                    .child(icon_action(
                        ("ft-mkdir", side.ix()),
                        IconName::FolderPlus,
                        pane.access().folders,
                        cx.listener(move |this, _, window, cx| this.start_folder(side, window, cx)),
                    ))
                    .child(icon_btn(
                        ("ft-refresh", side.ix()),
                        IconName::RefreshCw,
                        cx.listener(move |this, _, _, cx| this.reload(side, cx)),
                    )),
            );

        let nav = self.render_address(side, table, menu, cx);
        let pane = self.pane(side);
        let creating = creating.map(|shown| {
            field()
                .h(px(CREATE_H * shown))
                .mt(px(-GAP * (1.0 - shown)))
                .opacity(shown)
                .overflow_hidden()
                .flex_shrink_0()
                .gap(px(8.0))
                .px(px(10.0))
                .bg(c_blue_soft())
                .on_action(cx.listener(move |this, _: &Escape, window, cx| {
                    this.pane_mut(side).creating = false;
                    window.focus(&this.focus, cx);
                    cx.notify();
                }))
                .child(file_icon("", true))
                .child(
                    div().flex_1().min_w_0().rounded(px(6.0)).bg(c_card()).text_xs()
                        .child(Input::new(&pane.folder_input).appearance(false).xsmall()),
                )
                .child(mini_btn(("ft-create", side.ix()), "创建", true, pane.access().folders, cx.listener(move |this, _, _, cx| this.create_folder(side, cx))))
                .child(mini_btn(
                    ("ft-create-cancel", side.ix()),
                    "取消",
                    false,
                    true,
                    cx.listener(move |this, _, _, cx| {
                        this.pane_mut(side).creating = false;
                        cx.notify();
                    }),
                ))
        });

        let body = match &self.link {
            LinkState::Connected => self.render_table(side, table, cx),
            _ if side == Side::Local => self.render_table(side, table, cx),
            link => self.render_offline(link.clone(), cx),
        };
        let footer = self.render_pane_footer(side, docked, cx);

        div()
            .id(group)
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(GAP))
            .p(px(10.0))
            .rounded(px(14.0))
            .bg(c_block())
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(move |this, _, window, cx| this.side_button(side, false, window, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(move |this, _, window, cx| this.side_button(side, true, window, cx)),
            )
            .can_drop(move |drag, _, _| drag.is::<DragFiles>() && drop_allowed == Some(true))
            .on_drop(cx.listener(move |this, drag: &DragFiles, _, cx| {
                if drag.from == side {
                    return;
                }
                let source = this.pane(drag.from);
                let names = if source.selected.contains(&drag.name) {
                    source.selected.clone()
                } else {
                    HashSet::from([drag.name.clone()])
                };
                this.send(drag.from, &names, cx);
            }))
            .child(title_row)
            .child(nav)
            .children(creating)
            .child(body)
            .child(footer)
            .when_some(drop_allowed, |el, allowed| {
                let pane = self.pane(side);
                let target = if pane.access.is_some_and(DirAccess::read_only) {
                    "此文件夹只读，无法传入".to_owned()
                } else if allowed {
                    format!("松开以传输到「{}」", logic::leaf(&pane.path))
                } else if pane.access.is_some() {
                    "此文件夹的权限不允许传入所选项目".to_owned()
                } else {
                    "这里不能接收文件，请先打开一个文件夹".to_owned()
                };
                el.child(
                    div()
                        .absolute()
                        .top(px(8.0))
                        .left(px(8.0))
                        .right(px(8.0))
                        .bottom(px(8.0))
                        .rounded(px(12.0))
                        .border_2()
                        .border_dashed()
                        .border_color(c_blue())
                        .bg(rgba(0xeff6ffeb))
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .invisible()
                        .drag_over::<DragFiles>(|s, _, _, _| s.visible())
                        .child(pixel_corner_ornament())
                        .when(allowed, |el| el.child(small_icon(IconName::Download, 24.0, c_blue())))
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(c_blue_hover()).child(target))
                        .child(div().max_w(relative(0.85)).truncate().text_xs().text_color(c_blue()).child(pane.path.clone())),
                )
            })
            .into_any_element()
    }

    /// 返回、上级，以及收藏下拉、面包屑或路径输入框、星标合在一起的地址栏。
    fn render_address(&mut self, side: Side, table: f32, menu: Option<f32>, cx: &mut Context<Self>) -> AnyElement {
        let pane = self.pane(side);
        let nav_btn = |id: &'static str, icon: IconName, enabled: bool| {
            div()
                .id((id, side.ix()))
                .w(px(28.0))
                .h(px(30.0))
                .flex_shrink_0()
                .rounded(px(8.0))
                .border_1()
                .border_color(c_hairline())
                .bg(if enabled { c_card() } else { rgb(0xeceff4).into() })
                .flex()
                .items_center()
                .justify_center()
                .text_color(if enabled { c_ink_sub() } else { rgb(0xcbd5e1).into() })
                .when(enabled, |el| el.cursor_pointer().hover(|s| s.bg(rgb(0xebf0f6)).text_color(c_ink())))
                .child(tinted_icon(icon, 14.0))
        };
        let up = logic::parent(&pane.path);
        let starred = pane.favorites.iter().any(|f| logic::same_path(f, &pane.path));

        let middle = if pane.editing_path {
            div()
                .flex_1()
                .min_w_0()
                .text_xs()
                .on_action(cx.listener(move |this, _: &Escape, window, cx| {
                    this.pane_mut(side).editing_path = false;
                    window.focus(&this.focus, cx);
                    cx.notify();
                }))
                .child(Input::new(&pane.path_input).appearance(false).xsmall())
                .into_any_element()
        } else {
            let crumbs = logic::crumbs(&pane.path);
            let labels: Vec<&str> = crumbs.iter().map(|c| c.0.as_str()).collect();
            // 两个导航按钮和地址栏里的图标约占 165px
            let cut = logic::collapsed_range(&labels, table - 165.0);
            let last = crumbs.len() - 1;
            let mut parts: Vec<AnyElement> = Vec::new();
            for (i, (label, path)) in crumbs.into_iter().enumerate() {
                if cut.contains(&i) && i != cut.start {
                    continue;
                }
                if i > 0 {
                    parts.push(div().px(px(2.0)).text_color(rgb(0xcbd5e1)).child("›").into_any_element());
                }
                // 省略号跳到被折掉的最后一级
                let (label, path) = if cut.contains(&i) {
                    ("…".to_owned(), logic::crumbs(&pane.path)[cut.end - 1].1.clone())
                } else {
                    (label, path)
                };
                parts.push(
                    div()
                        .id(SharedString::from(format!("ft-crumb-{}-{i}", side.ix())))
                        .min_w_0()
                        .when(i != last, |el| el.flex_shrink_0())
                        .truncate()
                        .px(px(4.0))
                        .py(px(2.0))
                        .rounded(px(5.0))
                        .cursor_pointer()
                        .text_color(if i == last { c_ink() } else { c_ink_sub() })
                        .hover(|s| s.bg(c_block()).text_color(c_ink()))
                        .when(i == last, |el| el.bg(c_block()).font_weight(FontWeight::SEMIBOLD))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.navigate(side, path.clone(), cx);
                        }))
                        .into_any_element(),
                );
            }
            div()
                .id(("ft-crumbs", side.ix()))
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .flex()
                .items_center()
                .px(px(6.0))
                .text_xs()
                .cursor_text()
                .children(parts)
                .on_click(cx.listener(move |this, _, window, cx| this.edit_path(side, window, cx)))
                .into_any_element()
        };

        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                nav_btn("ft-back", IconName::ArrowLeft, pane.trail.can_back())
                    .on_click(cx.listener(move |this, _, _, cx| this.step(side, false, cx))),
            )
            .child(nav_btn("ft-up", IconName::ArrowUp, up.is_some()).on_click(cx.listener(move |this, _, _, cx| {
                if let Some(up) = logic::parent(&this.pane(side).path) {
                    this.navigate(side, up, cx);
                }
            })))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .h(px(30.0))
                            .flex()
                            .items_center()
                            .rounded(px(8.0))
                            .bg(c_card())
                            .border_1()
                            .border_color(if pane.editing_path { c_blue() } else { c_hairline() })
                            .child(
                                div()
                                    .id(("ft-places", side.ix()))
                                    .h_full()
                                    .px(px(8.0))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .border_r_1()
                                    .border_color(c_hairline())
                                    .cursor_pointer()
                                    .hover(|s| s.bg(c_block()))
                                    .child(small_icon(IconName::Folder, 14.0, c_amber()))
                                    .child(small_icon(IconName::ChevronDown, 12.0, rgb(0x94a3b8).into()))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.reload_favorites(side);
                                        this.queue_open = false;
                                        for pane in &mut this.panes {
                                            pane.dropdown = pane.side == side && !pane.dropdown;
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(middle)
                            .child(
                                div()
                                    .id(("ft-edit-path", side.ix()))
                                    .w(px(24.0))
                                    .h_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_color(rgb(0xa1a1aa))
                                    .hover(|s| s.text_color(c_ink()))
                                    .child(tinted_icon(IconName::Pencil, 12.0))
                                    .on_click(cx.listener(move |this, _, window, cx| this.edit_path(side, window, cx))),
                            )
                            .child(
                                div()
                                    .id(("ft-star", side.ix()))
                                    .w(px(26.0))
                                    .h_full()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .text_color(if starred { c_amber() } else { rgb(0xa1a1aa).into() })
                                    .hover(|s| s.text_color(c_amber()))
                                    .child(tinted_icon(if starred { IconName::StarFill } else { IconName::Star }, 14.0))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let path = this.pane(side).path.clone();
                                        if !path.is_empty() {
                                            this.toggle_favorite(side, path, cx);
                                        }
                                    })),
                            ),
                    )
                    .when_some(menu, |el, shown| el.child(self.render_places(side, shown, cx))),
            )
            .into_any_element()
    }

    fn edit_path(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        pane.editing_path = true;
        let path = pane.path.clone();
        pane.path_input.update(cx, |input, cx| {
            input.set_value(path, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// 收藏的文件夹和常用位置。
    fn render_places(&self, side: Side, shown: f32, cx: &mut Context<Self>) -> AnyElement {
        let pane = self.pane(side);
        let heading = |text: &'static str| div().px(px(12.0)).py(px(4.0)).font_weight(FontWeight::MEDIUM).text_color(c_ink_muted()).child(text);
        let row = |id: String, path: &str| {
            let active = logic::same_path(path, &pane.path);
            div()
                .id(SharedString::from(id))
                .group("ft-place")
                .px(px(10.0))
                .py(px(6.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .cursor_pointer()
                .when(active, |el| el.bg(c_blue_soft()).text_color(c_blue()))
                .when(!active, |el| el.hover(|s| s.bg(c_block())))
        };
        let favorites = pane.favorites.iter().enumerate().map(|(i, path)| {
            let (go, remove) = (path.clone(), path.clone());
            row(format!("ft-fav-{}-{i}", side.ix()), path)
                .child(small_icon(IconName::StarFill, 13.0, c_amber()))
                .child(div().flex_shrink_0().max_w(px(120.0)).truncate().font_weight(FontWeight::MEDIUM).child(logic::leaf(path)))
                .child(div().flex_1().min_w_0().truncate().text_color(c_ink_muted()).child(path.clone()))
                .child(
                    div()
                        .id(SharedString::from(format!("ft-unfav-{}-{i}", side.ix())))
                        .size(px(20.0))
                        .flex_shrink_0()
                        .rounded(px(5.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .invisible()
                        .group_hover("ft-place", |s| s.visible())
                        .hover(|s| s.bg(c_rose_soft()).text_color(c_rose()))
                        .child("×")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.toggle_favorite(side, remove.clone(), cx);
                        })),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.navigate(side, go.clone(), cx)))
        });
        let places = pane.places.iter().enumerate().map(|(i, place)| {
            let go = place.path.clone();
            row(format!("ft-place-{}-{i}", side.ix()), &place.path)
                .px(px(12.0))
                .justify_between()
                .child(
                    div()
                        .flex_shrink_0()
                        .when(logic::same_path(&place.path, &pane.path), |el| el.font_weight(FontWeight::SEMIBOLD))
                        .child(place.label.clone()),
                )
                .child(div().min_w_0().truncate().text_color(c_ink_muted()).child(place.path.clone()))
                .on_click(cx.listener(move |this, _, _, cx| this.navigate(side, go.clone(), cx)))
        });
        let menu = div()
            .id(("ft-menu", side.ix()))
            .w(px(300.0))
            .rounded(px(12.0))
            .bg(c_card())
            .border_1()
            .border_color(c_hairline())
            .shadow(motion::shadow(shown))
            .occlude()
            .opacity(shown)
            .text_xs()
            .text_color(c_ink())
            .on_mouse_down_out(cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                // 点在自己的下拉按钮上时交给按钮收起
                let pane_w = (f32::from(window.viewport_size().width) - 42.0) / 2.0;
                let left = 14.0 + side.ix() as f32 * (pane_w + 14.0) + 78.0;
                let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                let on_button = (left..left + 44.0).contains(&x) && (106.0..140.0).contains(&y);
                if !on_button {
                    this.pane_mut(side).dropdown = false;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .py(px(4.0))
                    .child(heading("收藏的文件夹").flex().justify_between().child(pane.favorites.len().to_string()))
                    .child(div().id(("ft-favs", side.ix())).max_h(px(136.0)).overflow_y_scroll().children(favorites))
                    .when(pane.favorites.is_empty(), |el| {
                        el.child(div().px(px(12.0)).py(px(8.0)).text_color(rgb(0xa1a1aa)).child("点击地址栏右侧星标收藏文件夹"))
                    }),
            )
            .child(
                div()
                    .border_t_1()
                    .border_color(c_hairline())
                    .py(px(4.0))
                    .child(heading("常用位置"))
                    .child(div().id(("ft-quick", side.ix())).max_h(px(200.0)).overflow_y_scroll().children(places)),
            );
        div()
            .h(px(0.0))
            .child(deferred(anchored().snap_to_window().child(div().pt(px(4.0 - 8.0 * (1.0 - shown))).child(menu))).with_priority(1))
            .into_any_element()
    }

    /// 远端没连上时代替文件列表。
    fn render_offline(&self, link: LinkState, cx: &mut Context<Self>) -> AnyElement {
        let (title, detail, lost) = match link {
            LinkState::Connecting(stage) => ("正在连接对方电脑".to_owned(), stage, false),
            LinkState::Lost { reason, retrying } => {
                let title = if retrying { "连接中断，稍后会自动重试" } else { "连接中断" };
                (title.to_owned(), reason, true)
            }
            LinkState::Connected => unreachable!("连上时画文件列表"),
        };
        let sign = if lost {
            small_icon(IconName::CloudOff, 28.0, rgb(0xcbd5e1).into()).into_any_element()
        } else {
            div().h(px(28.0)).flex().items_center().child(motion::bridge("ft-connecting", Flow::Forward)).into_any_element()
        };
        notice(sign, title, detail)
            .when(lost, |el| {
                el.child(primary_btn("ft-reconnect", None, "重新连接", cx.listener(|this, _, _, _| this.session.reconnect())))
            })
            .into_any_element()
    }

    fn render_table(&self, side: Side, table: f32, cx: &mut Context<Self>) -> AnyElement {
        let pane = self.pane(side);
        let (name_w, mtime_w) = logic::fit_columns(table, pane.columns.name, pane.columns.mtime);
        let all = !pane.view.is_empty() && pane.selected.len() == pane.view.len();
        let some = !all && !pane.selected.is_empty();
        let mark = |key: SortKey| {
            (pane.sort == key).then(|| div().text_color(c_blue()).child(if pane.ascending { "↑" } else { "↓" }))
        };
        let label = |id: &'static str, text: &'static str, key: SortKey| {
            div()
                .id((id, side.ix()))
                .flex()
                .gap(px(2.0))
                .cursor_pointer()
                .hover(|s| s.text_color(c_ink()))
                .child(text)
                .children(mark(key))
                .on_click(cx.listener(move |this, _, _, cx| this.sort_by(side, key, cx)))
        };
        let resizer = |id: &'static str, column: SortKey, width: f32| {
            let view = cx.weak_entity();
            div()
                .id((id, side.ix()))
                .group("ft-resizer")
                .absolute()
                .top_0()
                .right(px(-4.0))
                .w(px(9.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_col_resize()
                .child(
                    div()
                        .w(px(1.0))
                        .h(px(14.0))
                        .bg(rgba(0x0f172a24))
                        .group_hover("ft-resizer", |s| s.w(px(2.0)).h_full().bg(c_blue())),
                )
                .on_drag(ColDrag { side, column }, move |_, _, window, cx| {
                    let x = window.mouse_position().x;
                    let _ = view.update(cx, |this, _| this.resize = Some(ColResize { x, width }));
                    cx.new(|_| DragPreview(None))
                })
                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                    if event.click_count() == 2 {
                        this.fit_column(side, column, cx);
                    }
                }))
        };
        let header = div()
            .h(px(32.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .px(px(10.0))
            .bg(rgb(0xf8fafc))
            .border_b_1()
            .border_color(c_hairline())
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(c_ink_muted())
            .child(
                div()
                    .relative()
                    .w(px(name_w))
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        checkbox(all, some)
                            .id(("ft-select-all", side.ix()))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.active = side;
                                this.toggle_all(side, cx);
                            })),
                    )
                    .child(label("ft-sort-name", "名称", SortKey::Name))
                    .child(resizer("ft-resize-name", SortKey::Name, name_w)),
            )
            .child(
                div()
                    .relative()
                    .w(px(mtime_w))
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .pl(px(12.0))
                    .whitespace_nowrap()
                    .child(label("ft-sort-mtime", "修改日期", SortKey::Modified))
                    .child(resizer("ft-resize-mtime", SortKey::Modified, mtime_w)),
            )
            .child(div().flex_1().min_w_0().flex().justify_end().child(label("ft-sort-size", "大小", SortKey::Size)));

        let body = match &pane.load {
            Load::Failed(code, message) => {
                let (title, detail) = if *code == Code::Locked {
                    ("对方电脑已锁屏，解锁后才能浏览".to_owned(), String::new())
                } else {
                    ("打不开这个文件夹".to_owned(), message.clone())
                };
                notice(small_icon(IconName::CircleAlert, 28.0, rgb(0xcbd5e1).into()), title, detail)
                    .child(soft_btn(
                        if side == Side::Local { "ft-retry-local" } else { "ft-retry-remote" },
                        Some(IconName::RefreshCw),
                        "重试",
                        cx.listener(move |this, _, _, cx| this.reload(side, cx)),
                    ))
                    .into_any_element()
            }
            _ if pane.view.is_empty() => {
                let text = match pane.load {
                    Load::Loading => "正在读取…",
                    _ if pane.filtering && !pane.entries.is_empty() => "没有匹配的文件",
                    _ => "此文件夹为空",
                };
                let empty = notice(small_icon(IconName::Folder, 28.0, rgb(0xcbd5e1).into()), text.to_owned(), String::new());
                if pane.load == Load::Loading {
                    motion::late(("ft-loading", side.ix()), empty).into_any_element()
                } else {
                    empty.into_any_element()
                }
            }
            _ => motion::list_in(
                SharedString::from(format!("ft-list-in-{}-{}", side.ix(), pane.path)),
                div().flex_1().min_h_0().flex().flex_col().child(uniform_list(
                ("ft-rows", side.ix()),
                pane.view.len(),
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                    range.filter_map(|row| this.render_row(side, row, name_w, mtime_w, cx)).collect::<Vec<_>>()
                }),
            )
            .track_scroll(&pane.scroll)
            .flex_1()
            .min_h_0()),
            )
            .into_any_element(),
        };

        div()
            .id(("ft-table", side.ix()))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .rounded(px(10.0))
            .bg(c_card())
            .border_1()
            .border_color(c_hairline())
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _, _, _| this.active = side))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| this.open_menu(side, None, event.position, window, cx)),
            )
            .on_scroll(cx.listener(|this, _, _, cx| this.close_menu(cx)))
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_row(&self, side: Side, row: usize, name_w: f32, mtime_w: f32, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pane = self.pane(side);
        let entry = pane.entry(row)?;
        let drive = !pane.browsing();
        let can_send = self.pane(side.other()).access().accepts(entry.dir);
        let checked = pane.selected.contains(&entry.name);
        let name = entry.name.clone();
        let renaming = pane.renaming.as_ref() == Some(&name);
        let menu_name = name.clone();
        let count = if checked { pane.selected.len() } else { 1 };
        let drag = DragFiles {
            from: side,
            name: name.clone(),
            label: if count > 1 { format!("{count} 项").into() } else { name.clone().into() },
        };
        let view = cx.weak_entity();
        let (check_name, send_name) = (name.clone(), name.clone());
        let send_label = if side == Side::Local { "发送 →" } else { "← 下载" };
        let size = if entry.dir { "—".to_owned() } else { format_size(entry.size) };

        Some(
            div()
                .id((if side == Side::Local { "ft-row-l" } else { "ft-row-r" }, row))
                .group("ft-row")
                .h(px(ROW_H))
                .w_full()
                .flex()
                .items_center()
                .px(px(10.0))
                .border_b_1()
                .border_color(rgba(0x0f172a0a))
                .text_xs()
                .when(checked || renaming, |el| el.bg(c_blue_soft()))
                .when(!checked && !renaming, |el| el.hover(|s| s.bg(c_block())))
                .child(
                    div()
                        .w(px(name_w))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .pr(px(8.0))
                        .child(
                            checkbox(checked, false)
                                .id(("ft-check", row))
                                .cursor_pointer()
                                .when(drive, |el| el.invisible())
                                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.active = side;
                                    this.toggle_row(side, &check_name, event.modifiers().shift, cx);
                                })),
                        )
                        // 隐藏的文件和文件夹淡一些，和资源管理器一样
                        .child(div().flex_shrink_0().when(entry.dimmed, |el| el.opacity(DIMMED)).child(file_icon(&entry.name, entry.dir)))
                        .child(if renaming {
                            self.render_rename(side, cx)
                        } else {
                            div()
                                .min_w_0()
                                .truncate()
                                .when(entry.dir, |el| el.font_weight(FontWeight::MEDIUM))
                                .when(entry.dimmed, |el| el.opacity(DIMMED))
                                .child(entry.name.clone())
                                .into_any_element()
                        })
                        .when(entry.access.is_some_and(DirAccess::read_only), |el| el.child(read_only_badge())),
                )
                // 悬停时日期换成直传按钮
                .child(
                    div()
                        .relative()
                        .w(px(mtime_w))
                        .flex_shrink_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .pl(px(12.0))
                        .child(
                            div()
                                .w_full()
                                .truncate()
                                .text_color(c_ink_muted())
                                .when(!drive && !renaming && can_send, |el| el.group_hover("ft-row", |s| s.invisible()))
                                .child(logic::time_in_column(entry.mtime, mtime_w)),
                        )
                        .when(!drive && !renaming && can_send, |el| {
                            el.child(
                                div()
                                    .id(("ft-send", row))
                                    .absolute()
                                    .left(px(8.0))
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(px(6.0))
                                    .bg(c_card())
                                    .border_1()
                                    .border_color(rgba(0x2563eb47))
                                    .text_color(c_blue())
                                    .font_weight(FontWeight::MEDIUM)
                                    .whitespace_nowrap()
                                    .cursor_pointer()
                                    .invisible()
                                    .group_hover("ft-row", |s| s.visible())
                                    .hover(|s| s.bg(c_blue()).text_color(rgb(0xffffff)))
                                    .child(send_label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.send(side, &HashSet::from([send_name.clone()]), cx);
                                    })),
                            )
                        }),
                )
                .child(div().flex_1().min_w_0().truncate().text_right().text_color(c_ink_sub()).child(size))
                .when(!drive && !renaming, |el| {
                    el.on_drag(drag, move |drag, _, _, cx| {
                        let from = drag.from;
                        let _ = view.update(cx, |this, cx| {
                            this.drag_from = Some((from, drag.name.clone()));
                            cx.notify();
                        });
                        cx.new(|_| DragPreview(Some(drag.label.clone())))
                    })
                })
                // 改名时点输入框不算点这一行
                .when(!renaming, |el| {
                    el.on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                        this.click_row(side, row, event, window, cx);
                    }))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.open_menu(side, Some(menu_name.clone()), event.position, window, cx);
                        }),
                    )
                })
                .into_any_element(),
        )
    }

    /// 栏底：项数，或者选中后的操作坞。
    fn render_pane_footer(&self, side: Side, docked: Option<f32>, cx: &mut Context<Self>) -> AnyElement {
        let pane = self.pane(side);
        let shown = docked.unwrap_or(0.0);
        let height = px(FOOT_H + (DOCK_H - FOOT_H) * shown);
        if pane.selected.is_empty() {
            let total = pane.entries.iter().filter(|e| !e.hidden).count();
            let text = if side == Side::Remote && self.link != LinkState::Connected {
                String::new()
            } else if pane.load == Load::Loading {
                "正在读取…".to_owned()
            } else if pane.filtering && pane.view.len() != total {
                format!("筛选到 {} / {total} 项", pane.view.len())
            } else {
                format!("共 {total} 项")
            };
            return div()
                .h(height)
                .flex_shrink_0()
                .px(px(6.0))
                .opacity(1.0 - shown)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .text_xs()
                .text_color(c_ink_muted())
                .child(div().min_w_0().truncate().child(text))
                .children(self.render_job(side, cx))
                .into_any_element();
        }
        let mut summary = format!("已选 {} 项", pane.selected.len());
        if pane.selected_bytes > 0 {
            summary.push_str(&format!(" · {}", format_size(pane.selected_bytes)));
        }
        let action = if side == Side::Local { "发送到远端 →" } else { "← 下载到本机" };
        let dest = self.pane(side.other()).access();
        let can_send = logic::may_send(dest, &pane.entries, &pane.selected, None);
        div()
            .h(height)
            .opacity(shown)
            .overflow_hidden()
            .flex_shrink_0()
            .px(px(10.0))
            .rounded(px(10.0))
            .bg(c_card())
            .border_1()
            .border_color(rgba(0x2563eb42))
            .when(docked == Some(1.0), |el| el.shadow_sm())
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .text_xs()
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(pixel_dot(6.0, c_blue()))
                    .child(div().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(summary))
                    .child(
                        div()
                            .id(("ft-clear-sel", side.ix()))
                            .flex_shrink_0()
                            .cursor_pointer()
                            .text_color(c_ink_muted())
                            .hover(|s| s.text_color(c_ink()))
                            .child("取消")
                            .on_click(cx.listener(move |this, _, _, cx| this.clear_selection(side, cx))),
                    ),
            )
            .child(mini_btn(
                ("ft-dock-send", side.ix()),
                action,
                true,
                can_send,
                cx.listener(move |this, _, _, cx| {
                    let names = this.pane(side).selected.clone();
                    this.send(side, &names, cx);
                }),
            ))
            .into_any_element()
    }
}

impl FilesView {
    /// 栏底右侧：正在进行的复制或删除。很快就做完的不显示。
    fn render_job(&self, side: Side, cx: &mut Context<Self>) -> Option<AnyElement> {
        let job = self.pane(side).jobs.last()?;
        let row = div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(pixel_dot(6.0, c_blue()))
            .child(job.label.clone())
            .when(job.task.is_some(), |el| {
                el.child(
                    div()
                        .id(("ft-cancel-copy", side.ix()))
                        .cursor_pointer()
                        .text_color(c_blue())
                        .hover(|s| s.text_color(c_blue_hover()))
                        .child("取消")
                        .on_click(cx.listener(move |this, _, _, cx| this.cancel_copies(side, cx))),
                )
            });
        Some(motion::late(SharedString::from(format!("ft-job-{}", job.id)), row).into_any_element())
    }
}

/// 栏里用的小按钮。
fn mini_btn(
    id: impl Into<ElementId>, label: &'static str, primary: bool, enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(10.0))
        .py(px(3.0))
        .rounded(px(7.0))
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .when(enabled && primary, |el| el.bg(c_blue()).text_color(rgb(0xffffff)).hover(|s| s.bg(c_blue_hover())))
        .when(enabled && !primary, |el| el.bg(c_card()).text_color(c_ink_sub()).hover(|s| s.bg(c_block())))
        .when(!enabled, |el| el.bg(c_block()).text_color(c_ink_muted()))
        .child(label)
        .when(enabled, |el| el.cursor_pointer().on_click(on_click))
}

/// 列表区中间的提示。
fn notice(sign: impl IntoElement, title: String, detail: String) -> Div {
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .px(px(16.0))
        .text_xs()
        .text_center()
        .child(sign)
        .child(div().text_color(c_ink_sub()).child(title))
        .when(!detail.is_empty(), |el| el.child(div().text_color(c_ink_muted()).child(detail)))
}
