//! 右键菜单和文件管理：复制粘贴、行内改名、删除确认。
//!
//! 剪贴板只在这个窗口里有效。同一侧粘贴是在那台电脑上直接复制，跨侧粘贴走传输队列。

use std::{collections::HashSet, time::Duration};

use file_transfer::{Entry, Outcome, fs::READ_ONLY, proto::Reply, queue::Item};
use gpui_kit::{
    assets::IconName,
    component::{
        Sizable as _,
        input::{Escape, Input},
    },
    prelude::FluentBuilder as _,
    *,
};

use super::{
    FilesView, Side, logic, modal, motion,
    pane::{file_icon, icon_btn},
    small_icon,
};
use crate::{
    files::link::{BoxFuture, LinkState},
    gui::{
        c_amber_soft, c_amber_text, c_block, c_block_hover, c_blue, c_blue_hover, c_card, c_hairline, c_ink, c_ink_muted,
        c_ink_sub, c_rose, c_rose_hover, c_rose_soft,
        pixel::{pixel_accent_bar, pixel_dot},
    },
};

const MENU_W: f32 = 198.0;
/// 删除确认里最多列出这么多项
const PREVIEW: usize = 3;

/// 复制下来等着粘贴的文件。
pub(super) struct Clip {
    side: Side,
    dir: String,
    items: Vec<Item>,
}

#[derive(Clone)]
pub(super) struct FileMenu {
    side: Side,
    /// 在哪一行上点的；空白处为空
    row: Option<String>,
    at: Point<Pixels>,
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Copy,
    Paste,
    Rename,
    Delete,
    NewFolder,
    Refresh,
}

/// 等用户确认的删除。
#[derive(Clone)]
pub(super) struct Deletion {
    side: Side,
    dir: String,
    items: Vec<Entry>,
}

/// 正在进行的复制或删除，显示在栏底。
pub(super) struct Job {
    pub(super) id: u64,
    pub(super) label: String,
    /// 丢掉它就是取消；删除不能取消
    pub(super) task: Option<Task<()>>,
}

fn count(names: usize, first: &str) -> String {
    if names == 1 { format!("：{first}") } else { format!(" {names} 个项目") }
}

/// 操作做完后给用户的一句话。
fn report(verb: &str, first: &str, result: &Reply<Outcome>) -> String {
    match result {
        Err(failure) => failure.message.clone(),
        Ok(Outcome { done, failed: 0, .. }) => format!("已{verb}{}", count(*done, first)),
        Ok(Outcome { done, failed, reason }) => {
            let reason = reason.as_ref().map(|f| f.message.as_str()).unwrap_or_default();
            match done + failed {
                1 => reason.to_owned(),
                _ => format!("{failed} 项没能{verb}（{reason}），其余 {done} 项已完成"),
            }
        }
    }
}

impl FilesView {
    // ─── 菜单 ────────────────────────────────────────────────────────────

    /// 在一行（`row`）或列表空白处按了右键。
    pub(super) fn open_menu(
        &mut self, side: Side, row: Option<String>, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        if side == Side::Remote && self.link != LinkState::Connected {
            return;
        }
        self.active = side;
        window.focus(&self.focus, cx);
        self.queue_open = false;
        for pane in &mut self.panes {
            pane.dropdown = false;
            pane.renaming = None;
        }
        let pane = self.pane_mut(side);
        if let Some(name) = row.as_ref().filter(|n| pane.browsing() && !pane.selected.contains(*n)) {
            pane.selected = HashSet::from([name.clone()]);
            pane.anchor = Some(name.clone());
            pane.count_selected();
        }
        self.menu = Some(FileMenu { side, row, at });
        self.last_menu = self.menu.clone();
        cx.notify();
    }

    pub(super) fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    /// 菜单里的“粘贴”往哪放：右键点中单个文件夹时放进去，否则放在当前目录。
    fn paste_target(&self, menu: &FileMenu) -> (String, bool) {
        let pane = self.pane(menu.side);
        let folder = menu.row.as_ref().filter(|name| {
            pane.selected.len() <= 1 && pane.entries.iter().any(|e| e.dir && e.name == **name)
        });
        match folder {
            Some(name) => (logic::join(&pane.path, name), true),
            None => (pane.path.clone(), false),
        }
    }

    pub(super) fn render_menu(&self, menu: &FileMenu, shown: f32, cx: &mut Context<Self>) -> AnyElement {
        let pane = self.pane(menu.side);
        let clip = self.clip.as_ref().map_or(0, |c| c.items.len());
        let (dest, into_folder) = self.paste_target(menu);
        let paste = match clip {
            _ if into_folder => "粘贴到此文件夹".to_owned(),
            2.. => format!("粘贴 ({clip})"),
            _ => "粘贴".to_owned(),
        };
        // 快捷键粘贴到当前目录，和放进文件夹不是一回事
        let (copy_key, paste_key_label, del_key) = if cfg!(target_os = "macos") {
            ("⌘C", "⌘V", "⌫")
        } else {
            ("Ctrl+C", "Ctrl+V", "Del")
        };
        let paste_key = if into_folder { "" } else { paste_key_label };
        let may_paste = self.clip.as_ref().is_some_and(|c| pane.accepts(&dest, &c.items));
        let paste = (Action::Paste, IconName::ClipboardPaste, paste, paste_key, may_paste);
        let refresh = (Action::Refresh, IconName::RefreshCw, "刷新".to_owned(), "", true);
        let edit = pane.may_edit();
        let items = match (&menu.row, pane.browsing()) {
            (Some(_), true) => vec![
                (Action::Copy, IconName::Copy, "复制".to_owned(), copy_key, true),
                paste,
                (Action::Rename, IconName::Pencil, "重命名".to_owned(), "F2", edit && pane.selected.len() == 1),
                (Action::Delete, IconName::Trash, "删除".to_owned(), del_key, edit),
            ],
            (None, true) => {
                vec![paste, (Action::NewFolder, IconName::FolderPlus, "新建文件夹".to_owned(), "", pane.access().folders), refresh]
            }
            // “此电脑”里的盘符不能改，但可以往里放
            (Some(_), false) => vec![paste, refresh],
            (None, false) => vec![refresh],
        };
        let rows = items.into_iter().map(|(action, icon, label, key, enabled)| {
            let danger = action == Action::Delete;
            let ink = match (enabled, danger) {
                (false, _) => rgb(0xcbd5e1).into(),
                (true, true) => c_rose(),
                (true, false) => c_ink(),
            };
            let row = div()
                .id(SharedString::from(format!("ft-menu-{}", action as u8)))
                .h(px(30.0))
                .px(px(12.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .text_color(ink)
                .when(danger, |el| el.font_weight(FontWeight::MEDIUM))
                .child(small_icon(icon, 14.0, ink))
                .child(div().flex_1().min_w_0().truncate().child(label))
                .child(div().flex_shrink_0().text_color(if enabled { rgb(0x94a3b8) } else { rgb(0xcbd5e1) }).child(key))
                .when(enabled, |el| {
                    let hover = if danger { c_rose_soft() } else { c_block() };
                    el.cursor_pointer()
                        .hover(move |s| s.bg(hover))
                        .on_click(cx.listener(move |this, _, window, cx| this.run_action(action, window, cx)))
                });
            div()
                .when(danger, |el| el.mt(px(4.0)).pt(px(4.0)).border_t_1().border_color(c_hairline()))
                .child(row)
        });
        let card = div()
            .id("ft-context-menu")
            .w(px(MENU_W))
            .py(px(6.0))
            .rounded(px(12.0))
            .bg(c_card())
            .border_1()
            .border_color(c_hairline())
            .shadow(motion::shadow(shown))
            .occlude()
            .opacity(shown)
            .text_xs()
            .children(rows)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_menu(cx)));
        deferred(anchored().position(menu.at).snap_to_window_with_margin(px(8.0)).child(card)).with_priority(2).into_any_element()
    }

    fn run_action(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.menu.take() else { return };
        cx.notify();
        let side = menu.side;
        match action {
            Action::Copy => self.copy_selected(side, cx),
            Action::Paste => {
                let (dest, _) = self.paste_target(&menu);
                self.paste(side, dest, cx);
            }
            Action::Rename => self.start_rename(side, window, cx),
            Action::Delete => self.ask_delete(side, window, cx),
            Action::NewFolder => self.start_folder(side, window, cx),
            Action::Refresh => self.reload(side, cx),
        }
    }

    /// 文件列表的快捷键，焦点在窗口本身、没有弹窗时才有效。返回有没有用上。
    pub(super) fn manage_key(&mut self, key: &Keystroke, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let side = self.active;
        let primary = if cfg!(target_os = "macos") {
            key.modifiers.platform && !key.modifiers.control && !key.modifiers.alt && !key.modifiers.shift
        } else {
            key.modifiers.control && !key.modifiers.alt && !key.modifiers.shift
        };
        match key.key.as_str() {
            "c" if primary => self.copy_selected(side, cx),
            "v" if primary => self.paste(side, self.pane(side).path.clone(), cx),
            "f2" if !key.modifiers.modified() => self.start_rename(side, window, cx),
            "delete" if !key.modifiers.modified() => self.ask_delete(side, window, cx),
            "backspace" if cfg!(target_os = "macos") && primary => self.ask_delete(side, window, cx),
            _ => return false,
        }
        self.close_menu(cx);
        true
    }

    // ─── 复制粘贴 ─────────────────────────────────────────────────────────

    fn copy_selected(&mut self, side: Side, cx: &mut Context<Self>) {
        let pane = self.pane(side);
        let items = pane.items(&pane.selected);
        let Some(first) = items.first() else { return };
        let message = format!("已复制{}，可以粘贴到任意一侧", count(items.len(), &first.name));
        self.clip = Some(Clip { side, dir: pane.path.clone(), items });
        self.show_toast(message, cx);
    }

    /// 粘贴到 `side` 这一侧的 `dest` 目录。
    fn paste(&mut self, side: Side, dest: String, cx: &mut Context<Self>) {
        let Some(clip) = &self.clip else { return };
        if dest.is_empty() {
            return self.show_toast("请先打开一个文件夹", cx);
        }
        if clip.side != side {
            let (from, items) = (clip.side, clip.items.clone());
            return self.enqueue(from, items, &dest, cx);
        }
        if !self.pane(side).accepts(&dest, &clip.items) {
            return self.show_toast(READ_ONLY, cx);
        }
        let first = clip.items[0].name.clone();
        let names: Vec<String> = clip.items.iter().map(|i| i.name.clone()).collect();
        let label = format!("正在复制 {} 项…", names.len());
        let work = self.session.copy(side == Side::Local, clip.dir.clone(), names, dest.clone());
        // 栏底要显示进行中的复制
        self.clear_selection(side, cx);
        let id = self.next_job(side, label);
        let task = cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_job(side, id);
                this.show_toast(report("粘贴", &first, &result), cx);
                let pane = this.pane_mut(side);
                if logic::same_path(&pane.path, &dest) {
                    // 刷新后选中新出现的
                    if let Ok(out) = &result && pane.selected.is_empty() {
                        pane.known = Some((pane.entries.iter().map(|e| e.name.clone()).collect(), out.done));
                    }
                    this.reload(side, cx);
                }
            });
        });
        if let Some(job) = self.pane_mut(side).jobs.iter_mut().find(|j| j.id == id) {
            job.task = Some(task);
        }
        cx.notify();
    }

    fn next_job(&mut self, side: Side, label: String) -> u64 {
        self.job_id += 1;
        let id = self.job_id;
        self.pane_mut(side).jobs.push(Job { id, label, task: None });
        id
    }

    fn finish_job(&mut self, side: Side, id: u64) {
        self.pane_mut(side).jobs.retain(|j| j.id != id);
    }

    /// 取消这一栏里正在进行的复制，已经复制好的留着。
    pub(super) fn cancel_copies(&mut self, side: Side, cx: &mut Context<Self>) {
        self.pane_mut(side).jobs.retain(|j| j.task.is_none());
        self.show_toast("已取消复制", cx);
        // 没复制完的那一项要等一会儿才清掉
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(600)).await;
            let _ = this.update(cx, |this, cx| this.reload(side, cx));
        })
        .detach();
    }

    // ─── 重命名 ───────────────────────────────────────────────────────────

    fn start_rename(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane_mut(side);
        let mut picked = pane.selected.iter();
        let (Some(name), None) = (picked.next().cloned(), picked.next()) else { return };
        if !pane.may_edit() {
            return self.show_toast(READ_ONLY, cx);
        }
        let Some(row) = pane.view.iter().position(|&i| pane.entries[i].name == name) else { return };
        let dir = pane.entries[pane.view[row]].dir;
        pane.renaming = Some(name.clone());
        pane.creating = false;
        pane.scroll.scroll_to_item(row, ScrollStrategy::Nearest);
        pane.rename_input.update(cx, |input, cx| {
            let stem = logic::stem_len(&name, dir);
            input.set_value(name, window, cx);
            input.focus(window, cx);
            input.set_selected_range(0..stem, cx);
        });
        cx.notify();
    }

    pub(super) fn cancel_rename(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        self.pane_mut(side).renaming = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub(super) fn commit_rename(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane(side);
        let Some(old) = pane.renaming.clone() else { return };
        if !pane.may_edit() {
            return self.cancel_rename(side, window, cx);
        }
        let new = pane.rename_input.read(cx).value().trim().to_string();
        if new == old {
            return self.cancel_rename(side, window, cx);
        }
        if let Some(problem) = logic::name_problem(&new) {
            return self.show_toast(problem, cx);
        }
        if pane.entries.iter().any(|e| e.name != old && logic::same_path(&e.name, &new)) {
            return self.show_toast(format!("已存在同名项目：{new}"), cx);
        }
        let dir = pane.path.clone();
        self.cancel_rename(side, window, cx);
        let work: BoxFuture<Reply<()>> = match side {
            Side::Local => Box::pin(self.backend.local_rename(dir.clone(), old.clone(), new.clone())),
            Side::Remote => Box::pin(self.session.rename(dir.clone(), old.clone(), new.clone())),
        };
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.renamed(side, &dir, &old, &new, cx),
                    Err(failure) => this.show_toast(failure.message, cx),
                }
                if logic::same_path(&this.pane(side).path, &dir) {
                    this.reload(side, cx);
                }
            });
        })
        .detach();
    }

    /// 改名成功：列表马上换成新名字，收藏、历史和剪贴板里的路径跟着改。
    fn renamed(&mut self, side: Side, dir: &str, old: &str, new: &str, cx: &mut Context<Self>) {
        let (from, to) = (logic::join(dir, old), logic::join(dir, new));
        let moved = |path: &mut String| {
            if let Some(now) = logic::relocate(path, &from, &to) {
                *path = now;
            }
        };
        self.edit_favorites(side, |list| list.iter_mut().for_each(&moved));
        if let Some(clip) = self.clip.as_mut().filter(|c| c.side == side) {
            if logic::same_path(&clip.dir, dir) {
                for item in clip.items.iter_mut().filter(|i| i.name == old) {
                    item.name = new.to_owned();
                }
            }
            moved(&mut clip.dir);
            clip.items.iter_mut().for_each(|i| moved(&mut i.path));
        }
        let pane = self.pane_mut(side);
        pane.trail.paths_mut().for_each(&moved);
        if logic::same_path(&pane.path, dir) {
            if let Some(entry) = pane.entries.iter_mut().find(|e| e.name == old) {
                entry.name = new.to_owned();
            }
            if pane.selected.remove(old) {
                pane.selected.insert(new.to_owned());
            }
            self.rebuild_view(side, cx);
        } else {
            // 改名期间用户已经进到里面去了
            moved(&mut pane.path);
        }
        self.show_toast(format!("已重命名为：{new}"), cx);
    }

    /// 改名时代替文件名的输入框和两个按钮。
    pub(super) fn render_rename(&self, side: Side, cx: &mut Context<Self>) -> AnyElement {
        let button = |id: &'static str, icon: IconName, ink: Hsla, bg: Hsla, hover: Hsla| {
            div()
                .id((id, side.ix()))
                .size(px(22.0))
                .flex_shrink_0()
                .rounded(px(5.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .bg(bg)
                .hover(move |s| s.bg(hover))
                .child(small_icon(icon, 12.0, ink))
        };
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(4.0))
            .on_action(cx.listener(move |this, _: &Escape, window, cx| this.cancel_rename(side, window, cx)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(26.0))
                    .flex()
                    .items_center()
                    .rounded(px(6.0))
                    .bg(c_card())
                    .border_1()
                    .border_color(c_blue())
                    .child(Input::new(&self.pane(side).rename_input).appearance(false).xsmall()),
            )
            .child(
                button("ft-rename-ok", IconName::Check, rgb(0xffffff).into(), c_blue(), c_blue_hover())
                    .on_click(cx.listener(move |this, _, window, cx| this.commit_rename(side, window, cx))),
            )
            .child(
                button("ft-rename-cancel", IconName::X, c_ink_sub(), c_block(), c_block_hover())
                    .on_click(cx.listener(move |this, _, window, cx| this.cancel_rename(side, window, cx))),
            )
            .into_any_element()
    }

    // ─── 删除 ────────────────────────────────────────────────────────────

    fn ask_delete(&mut self, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let pane = self.pane(side);
        let items: Vec<Entry> =
            pane.view.iter().map(|&i| &pane.entries[i]).filter(|e| pane.selected.contains(&e.name)).cloned().collect();
        if items.is_empty() {
            return;
        }
        if !pane.may_edit() {
            return self.show_toast(READ_ONLY, cx);
        }
        self.deleting = Some(Deletion { side, dir: pane.path.clone(), items });
        self.last_deletion = self.deleting.clone();
        // 默认落在“取消”上，回车不会删除
        window.focus(&self.cancel_focus, cx);
        cx.notify();
    }

    pub(super) fn cancel_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.deleting.take().is_some() {
            window.focus(&self.focus, cx);
            cx.notify();
        }
    }

    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Deletion { side, dir, items }) = self.deleting.take() else { return };
        window.focus(&self.focus, cx);
        if !logic::same_path(&self.pane(side).path, &dir) || !self.pane(side).may_edit() {
            return self.show_toast(READ_ONLY, cx);
        }
        let first = items[0].name.clone();
        let names: Vec<String> = items.into_iter().map(|e| e.name).collect();
        let gone: Vec<String> = names.iter().map(|n| logic::join(&dir, n)).collect();
        self.clear_selection(side, cx);
        let id = self.next_job(side, format!("正在删除 {} 项…", names.len()));
        let work: BoxFuture<Reply<Outcome>> = match side {
            Side::Local => Box::pin(self.backend.local_remove(dir.clone(), names)),
            Side::Remote => Box::pin(self.session.remove(dir.clone(), names)),
        };
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                this.finish_job(side, id);
                if matches!(&result, Ok(out) if out.failed == 0) {
                    this.forget_paths(side, &gone);
                }
                this.show_toast(report("删除", &first, &result), cx);
                if logic::same_path(&this.pane(side).path, &dir) {
                    this.reload(side, cx);
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// 文件删掉后，收藏和剪贴板里不再留着它们。
    fn forget_paths(&mut self, side: Side, gone: &[String]) {
        let lost = |path: &str| gone.iter().any(|g| logic::relocate(path, g, "").is_some());
        self.edit_favorites(side, |list| list.retain(|p| !lost(p)));
        if let Some(clip) = self.clip.as_mut().filter(|c| c.side == side) {
            clip.items.retain(|i| !lost(&i.path));
            if clip.items.is_empty() {
                self.clip = None;
            }
        }
    }

    pub(super) fn render_deletion(&self, deletion: &Deletion, shown: f32, cx: &mut Context<Self>) -> AnyElement {
        let Deletion { side, dir, items } = deletion;
        let (host, scope) = match side {
            Side::Local => (&self.local_name, "本机"),
            Side::Remote => (&self.device_name, "远端电脑"),
        };
        let title = match items.as_slice() {
            [one] if one.dir => "确认删除此文件夹？".to_owned(),
            [_] => "确认删除此文件？".to_owned(),
            _ => format!("确认删除这 {} 个项目？", items.len()),
        };
        let row = |e: &Entry| {
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(file_icon(&e.name, e.dir))
                .child(div().flex_1().min_w_0().truncate().font_weight(FontWeight::MEDIUM).child(e.name.clone()))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(c_ink_muted())
                        .child(if e.dir { "文件夹".to_owned() } else { logic::format_size(e.size) }),
                )
        };
        let more = (items.len() > PREVIEW).then(|| {
            let mut text = format!("等共 {} 项", items.len());
            let total: u64 = items.iter().map(|e| e.size).sum();
            if total > 0 {
                text.push_str(&format!(" · 文件合计 {}", logic::format_size(total)));
            }
            div().text_color(c_ink_muted()).child(text)
        });
        let warning = items.iter().any(|e| e.dir).then(|| {
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(c_amber_soft())
                .text_color(c_amber_text())
                .child(small_icon(IconName::TriangleAlert, 14.0, c_amber_text()))
                .child("包含文件夹，其内部所有子文件也会一并删除")
        });
        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .h(px(34.0))
                .px(px(16.0))
                .rounded(px(9.0))
                .border_1()
                .flex()
                .items_center()
                .cursor_pointer()
                .text_xs()
                .child(label)
        };
        let content = div()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .size(px(36.0))
                            .flex_shrink_0()
                            .rounded(px(10.0))
                            .bg(c_rose_soft())
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(small_icon(IconName::Trash, 18.0, c_rose())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(div().text_size(px(15.0)).font_weight(FontWeight::BOLD).child(title))
                            .child(pixel_accent_bar()),
                    )
                    .child(icon_btn("ft-del-x", IconName::X, cx.listener(|this, _, window, cx| this.cancel_delete(window, cx)))),
            )
            .child(
                div()
                    .p(px(14.0))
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
                            .gap(px(6.0))
                            .pb(px(8.0))
                            .border_b_1()
                            .border_color(c_hairline())
                            .child(pixel_dot(6.0, side.color()))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .max_w(px(200.0))
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(side.text_color())
                                    .child(format!("{} · {host}", side.name())),
                            )
                            .child(div().min_w_0().truncate().text_color(c_ink_muted()).child(format!("· {dir}"))),
                    )
                    .child(div().flex().flex_col().gap(px(6.0)).children(items.iter().take(PREVIEW).map(row)).children(more))
                    .children(warning),
            )
            .child(div().text_xs().text_color(c_ink_sub()).child(format!("将从{scope}删除，此操作不可撤销。")))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap(px(8.0))
                    .child(
                        button("ft-del-cancel", "取消")
                            .track_focus(&self.cancel_focus)
                            .bg(c_block())
                            .border_color(c_block())
                            .focus(|s| s.border_color(c_ink_muted()))
                            .hover(|s| s.bg(c_block_hover()))
                            .font_weight(FontWeight::MEDIUM)
                            .on_click(cx.listener(|this, _, window, cx| this.cancel_delete(window, cx))),
                    )
                    .child(
                        button("ft-del-confirm", "确认删除")
                            .bg(c_rose())
                            .border_color(c_rose())
                            .hover(|s| s.bg(c_rose_hover()).border_color(c_rose_hover()))
                            .text_color(rgb(0xffffff))
                            .font_weight(FontWeight::SEMIBOLD)
                            .on_click(cx.listener(|this, _, window, cx| this.confirm_delete(window, cx))),
                    ),
            );
        modal(shown, 420.0, Some(Box::new(cx.listener(|this, _, window, cx| this.cancel_delete(window, cx)))), content)
    }
}
