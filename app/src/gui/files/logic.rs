//! 文件传输窗口里不依赖界面的部分：路径、排序筛选、格式化、选择区间、列宽。
//!
//! 路径按 Windows 的写法处理；空字符串表示“此电脑”（盘符列表）。

pub(super) use crate::gui::format_size;
use std::{collections::HashSet, time::Duration};

use file_transfer::{DirAccess, Entry, fs::READ_ONLY, queue::Conflict};

fn is_unix(path: &str) -> bool {
    path.starts_with('/')
}

/// 用户输入或收藏里的路径整理成统一写法：Unix 路径保留 `/`，Windows 路径用反斜杠，盘符根带 `\`。
pub(super) fn normalize(raw: &str) -> String {
    let text = raw.trim().trim_matches('"');
    if text == "此电脑" {
        return String::new();
    }
    if text.starts_with('/') {
        let parts: Vec<&str> = text.split('/').filter(|p| !p.is_empty()).collect();
        return if parts.is_empty() { "/".to_owned() } else { format!("/{}", parts.join("/")) };
    }
    let text = text.replace('/', "\\");
    let unc = text.starts_with("\\\\");
    let parts: Vec<&str> = text.split('\\').filter(|p| !p.is_empty()).collect();
    let mut out = parts.join("\\");
    if unc && !out.is_empty() {
        out.insert_str(0, "\\\\");
    } else if let [drive] = parts.as_slice()
        && drive.len() == 2
        && drive.ends_with(':')
    {
        out = format!("{}\\", drive.to_ascii_uppercase());
    }
    out
}

/// 去过的目录：后退和前进各一摞，最近的在末尾。
#[derive(Default)]
pub(super) struct Trail {
    back: Vec<String>,
    ahead: Vec<String>,
}

impl Trail {
    /// 从 `from` 打开了别的目录，之前能前进到的作废。
    pub(super) fn leave(&mut self, from: String) {
        self.back.push(from);
        self.ahead.clear();
    }

    /// 后退或前进一步，返回要去的目录；没有时什么也不变。
    pub(super) fn step(&mut self, forward: bool, current: &str) -> Option<String> {
        let (take, put) = if forward { (&mut self.ahead, &mut self.back) } else { (&mut self.back, &mut self.ahead) };
        let path = take.pop()?;
        put.push(current.to_owned());
        Some(path)
    }

    pub(super) fn can_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub(super) fn paths_mut(&mut self) -> impl Iterator<Item = &mut String> {
        self.back.iter_mut().chain(&mut self.ahead)
    }
}

pub(super) fn is_drive_root(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() == 3 && b[0].is_ascii_alphabetic() && &b[1..] == b":\\"
}

pub(super) fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else if is_unix(dir) {
        if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
    } else if dir.ends_with('\\') {
        format!("{dir}{name}")
    } else {
        format!("{dir}\\{name}")
    }
}

/// 面包屑的每一段：（显示的字, 点了跳到哪）。
pub(super) fn crumbs(path: &str) -> Vec<(String, String)> {
    if path.is_empty() {
        return vec![("此电脑".into(), String::new())];
    }
    let mut out: Vec<(String, String)> = Vec::new();
    if is_unix(path) {
        out.push(("/".into(), "/".into()));
        for part in path.split('/').filter(|p| !p.is_empty()) {
            let next = join(&out[out.len() - 1].1, part);
            out.push((part.to_owned(), next));
        }
        return out;
    }
    if let Some(rest) = path.strip_prefix("\\\\") {
        // 网络路径的根是“服务器\共享”，只有服务器名不能浏览
        let parts: Vec<&str> = rest.split('\\').filter(|p| !p.is_empty()).collect();
        let root = format!("\\\\{}", parts[..parts.len().min(2)].join("\\"));
        out.push((root.clone(), root));
        for part in parts.iter().skip(2) {
            let next = join(&out[out.len() - 1].1, part);
            out.push(((*part).to_owned(), next));
        }
    } else {
        for part in path.split('\\').filter(|p| !p.is_empty()) {
            let next = match out.last() {
                Some((_, up)) => join(up, part),
                None => format!("{part}\\"),
            };
            out.push((part.to_owned(), next));
        }
    }
    out
}

/// 上级目录；“此电脑”和 `/` 没有上级。
pub(super) fn parent(path: &str) -> Option<String> {
    if path.is_empty() || path == "/" {
        return None;
    }
    let all = crumbs(path);
    if is_unix(path) {
        return all.len().checked_sub(2).map(|i| all[i].1.clone());
    }
    Some(all.len().checked_sub(2).map(|i| all[i].1.clone()).unwrap_or_default())
}

/// 目录自己的名字，盘符根是 `C:`。
pub(super) fn leaf(path: &str) -> String {
    crumbs(path).pop().map(|c| c.0).unwrap_or_default()
}

pub(super) fn same_path(a: &str, b: &str) -> bool {
    if is_unix(a) || is_unix(b) { a == b } else { a.to_lowercase() == b.to_lowercase() }
}

/// 右键粘贴到子文件夹时只看那个文件夹自己的权限。老版本没有权限信息，
/// 仍可发起操作，由对方的普通用户进程执行检查。
pub(super) fn target_access(path: &str, access: DirAccess, entries: &[Entry], dest: &str) -> DirAccess {
    if dest.is_empty() {
        return DirAccess::default();
    }
    if same_path(path, dest) {
        return access;
    }
    entries.iter().find(|e| e.dir && join(path, &e.name) == dest)
        .map(|e| e.access.unwrap_or(DirAccess::WRITABLE)).unwrap_or_default()
}

/// 任务停着不动，是不是在等用户回答它的同名询问。
pub(super) fn waits_for_answer(task: u64, conflict: Option<&Conflict>) -> bool {
    conflict.is_some_and(|c| c.task == task)
}

/// `dest` 不接收时的原因。
pub(super) fn target_refusal(current: &str, access: Option<DirAccess>, failed: bool, dest: &str) -> &'static str {
    if failed && same_path(current, dest) {
        return "这个文件夹打不开";
    }
    // 列出来以前不知道权限
    if access.is_none() && same_path(current, dest) { "这个文件夹还没读取出来，请稍后再试" } else { READ_ONLY }
}

/// 确认删除后不能删的原因。
pub(super) fn delete_refusal(same_dir: bool, may_edit: bool) -> Option<&'static str> {
    if !same_dir {
        return Some("已经换到别的文件夹，没有删除");
    }
    (!may_edit).then_some(READ_ONLY)
}

/// 当前目录或选中项中有只读文件夹时，整组禁用删除和重命名，复制不受影响。
pub(super) fn may_edit(access: DirAccess, entries: &[Entry], selected: &HashSet<String>) -> bool {
    !access.read_only() && !selected.is_empty()
        && !entries.iter().any(|e| e.access.is_some_and(DirAccess::read_only) && selected.contains(&e.name))
}

/// 拖动未选中的项目时只传它，拖动选中项或按栏底按钮时传整组。
pub(super) fn may_send(
    dest: DirAccess, entries: &[Entry], selected: &HashSet<String>, dragged: Option<&str>,
) -> bool {
    if dest.read_only() {
        return false;
    }
    if let Some(name) = dragged.filter(|name| !selected.contains(*name)) {
        return entries.iter().any(|e| e.name == name && dest.accepts(e.dir));
    }
    !selected.is_empty() && (dest == DirAccess::WRITABLE
        || entries.iter().filter(|e| selected.contains(&e.name)).all(|e| dest.accepts(e.dir)))
}

/// `path` 是 `from` 或在它里面时，返回 `from` 换成 `to` 之后的路径。
pub(super) fn relocate(path: &str, from: &str, to: &str) -> Option<String> {
    let (head, rest) = (path.get(..from.len())?, path.get(from.len()..)?);
    (same_path(head, from) && (rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/')))
        .then(|| format!("{to}{rest}"))
}

/// 新名字哪里不对；没问题时为空。更细的规则由那台电脑检查。
pub(super) fn name_problem(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("名称不能为空")
    } else if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
        Some("名称不能包含 \\ / : * ? \" < > |")
    } else {
        None
    }
}

/// 改名时先选中多少字节：文件不含扩展名，文件夹是全部。
pub(super) fn stem_len(name: &str, dir: bool) -> usize {
    match name.rfind('.') {
        Some(dot) if dot > 0 && !dir => dot,
        _ => name.len(),
    }
}

/// 文字宽度的粗略估计（12px 字号），只用来决定面包屑折叠和列宽自适应。
pub(super) fn text_width(text: &str) -> f32 {
    text.chars().map(|c| if c.is_ascii() { 6.8 } else { 12.0 }).sum()
}

/// 地址栏放不下时折掉中间几段：保留第一段和尽量多的末尾段。返回要省略的区间。
pub(super) fn collapsed_range(labels: &[&str], width: f32) -> std::ops::Range<usize> {
    let cost = |s: &str| text_width(s) + 20.0;
    let total: f32 = labels.iter().map(|s| cost(s)).sum();
    if total <= width || labels.len() <= 2 {
        return 0..0;
    }
    let last = labels.len() - 1;
    let mut used = cost(labels[0]) + cost("…") + cost(labels[last]);
    let mut keep_from = last;
    while keep_from > 1 && used + cost(labels[keep_from - 1]) <= width {
        keep_from -= 1;
        used += cost(labels[keep_from]);
    }
    if keep_from > 1 { 1..keep_from } else { 0..0 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SortKey {
    Name,
    Modified,
    Size,
}

/// 要显示的条目下标。文件夹始终排在前面，降序只影响同类之间。
pub(super) fn sorted_view(entries: &[Entry], filter: &str, key: SortKey, ascending: bool) -> Vec<usize> {
    let filter = filter.trim().to_lowercase();
    let mut rows: Vec<(usize, String)> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.hidden)
        .map(|(i, e)| (i, e.name.to_lowercase()))
        .filter(|(_, name)| filter.is_empty() || name.contains(&filter))
        .collect();
    rows.sort_by(|(a, an), (b, bn)| {
        let (x, y) = (&entries[*a], &entries[*b]);
        y.dir.cmp(&x.dir).then_with(|| {
            let order = match key {
                SortKey::Name => an.cmp(bn),
                SortKey::Modified => x.mtime.cmp(&y.mtime).then_with(|| an.cmp(bn)),
                SortKey::Size => x.size.cmp(&y.size).then_with(|| an.cmp(bn)),
            };
            if ascending { order } else { order.reverse() }
        })
    });
    rows.into_iter().map(|(i, _)| i).collect()
}

/// Shift 点选：把锚点到目标之间的全部选上。锚点不在列表里时只选目标。
pub(super) fn select_range(selected: &mut HashSet<String>, names: &[&str], anchor: Option<&str>, target: &str) {
    let Some(to) = names.iter().position(|n| *n == target) else { return };
    let from = anchor.and_then(|a| names.iter().position(|n| *n == a)).unwrap_or(to);
    selected.extend(names[from.min(to)..=from.max(to)].iter().map(|n| (*n).to_owned()));
}

pub(super) fn format_remaining(left: Duration) -> String {
    let s = left.as_secs().max(1);
    if s < 60 {
        format!("剩余 {s} 秒")
    } else if s < 3600 {
        format!("剩余 {} 分 {} 秒", s / 60, s % 60)
    } else {
        format!("剩余 {} 小时 {} 分", s / 3600, s % 3600 / 60)
    }
}

/// 多久以前，粗略到能看懂就行。超过一个月直接写日期；没有记录时间时为空。
pub(super) fn format_ago(at: i64, now: i64) -> String {
    let minutes = (now - at).max(0) / 60_000;
    match minutes {
        _ if at == 0 => String::new(),
        0 => "刚刚".into(),
        1..60 => format!("{minutes} 分钟前"),
        60..1440 => format!("{} 小时前", minutes / 60),
        1440..43_200 => format!("{} 天前", minutes / 1440),
        _ => format_time(at).chars().take(10).collect(),
    }
}

/// Unix 毫秒按本机时区写成 `2026/12/19 16:30`。
#[cfg(windows)]
pub(super) fn format_time(ms: i64) -> String {
    use windows_sys::Win32::{
        Foundation::{FILETIME, SYSTEMTIME},
        System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime},
    };
    // FILETIME：1601 年起的 100 纳秒数
    let ticks = ms.checked_mul(10_000).and_then(|t| t.checked_add(116_444_736_000_000_000));
    let Some(ticks) = ticks.filter(|t| ms != 0 && *t > 0) else { return "—".into() };
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut utc: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let mut local: SYSTEMTIME = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        FileTimeToSystemTime(&ft, &mut utc) != 0 && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut local) != 0
    };
    if !ok {
        return "—".into();
    }
    format!("{}/{:02}/{:02} {:02}:{:02}", local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute)
}

/// Unix 毫秒按本机时区写成 `2026/12/19 16:30`。
#[cfg(not(windows))]
pub(super) fn format_time(ms: i64) -> String {
    use std::ffi::{c_char, c_int, c_long};
    #[repr(C)]
    #[derive(Default)]
    struct Tm {
        tm_sec: c_int,
        tm_min: c_int,
        tm_hour: c_int,
        tm_mday: c_int,
        tm_mon: c_int,
        tm_year: c_int,
        tm_wday: c_int,
        tm_yday: c_int,
        tm_isdst: c_int,
        tm_gmtoff: c_long,
        tm_zone: *const c_char,
    }
    unsafe extern "C" {
        fn localtime_r(timep: *const i64, result: *mut Tm) -> *mut Tm;
    }
    if ms == 0 {
        return "—".into();
    }
    let secs = ms.div_euclid(1000);
    let mut tm = Tm { tm_zone: std::ptr::null(), ..Tm::default() };
    let ptr = unsafe { localtime_r(&secs, &mut tm) };
    if ptr.is_null() {
        return "—".into();
    }
    format!("{:04}/{:02}/{:02} {:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

pub(super) const SIZE_COL: f32 = 74.0;
pub(super) const MTIME_COL: f32 = 118.0;
/// 只写得下日期、写不下时间的宽度
const DATE_ONLY: f32 = 82.0;
const NAME_COMFORT: f32 = 150.0;

/// 按表格实际宽度决定名称列和日期列画多宽；太窄时先挤日期列，大小列固定。
pub(super) fn fit_columns(table: f32, name: Option<f32>, mtime: Option<f32>) -> (f32, f32) {
    let inner = table - 20.0;
    let free = (inner - SIZE_COL).max(2.0 * DATE_ONLY);
    let mtime = mtime.unwrap_or(MTIME_COL).clamp(DATE_ONLY, 220.0);
    let name = name.map_or((free - mtime).max(NAME_COMFORT), |n| n.clamp(110.0, 560.0)).min(free - DATE_ONLY);
    (name, mtime.min(free - name))
}

/// 日期列写不下完整时间时只写日期。
pub(super) fn time_in_column(ms: i64, width: f32) -> String {
    let full = format_time(ms);
    match full.split_once(' ') {
        Some((date, _)) if width < MTIME_COL - 4.0 => date.to_owned(),
        _ => full,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_name_the_real_reason() {
        use file_transfer::{Direction, proto::FileInfo};
        let info = FileInfo { size: 1, mtime: 0, exec: false };
        let ask = Conflict { id: 9, task: 1, direction: Direction::Upload, rel: "a".into(), source: info, existing: info };
        assert!(waits_for_answer(1, Some(&ask)));
        assert!(!waits_for_answer(2, Some(&ask)), "别的任务在问，不是它在等");
        assert!(!waits_for_answer(1, None));

        // 对面的目录还没读出来
        assert_ne!(target_refusal("D:\\a", None, false, "D:\\a"), READ_ONLY);
        assert_eq!(target_refusal("D:\\a", Some(DirAccess::default()), false, "D:\\a"), READ_ONLY);
        assert_eq!(target_refusal("D:\\a", None, false, "D:\\a\\子"), READ_ONLY);
        assert!(target_refusal("D:\\a", None, true, "D:\\a").contains("打不开"));

        assert_eq!(delete_refusal(true, true), None);
        assert_eq!(delete_refusal(true, false), Some(READ_ONLY));
        assert_ne!(delete_refusal(false, true).unwrap(), READ_ONLY, "只是换了目录");
    }

    #[test]
    fn paths_drive_unc_and_this_pc() {
        assert_eq!(normalize(" c: "), "C:\\");
        assert_eq!(normalize("d:/a//b/"), "d:\\a\\b");
        assert_eq!(normalize("\\\\srv\\share\\"), "\\\\srv\\share");
        assert_eq!(normalize("此电脑"), "");
        assert_eq!(join("C:\\", "a"), "C:\\a");
        assert_eq!(join("C:\\a", "b"), "C:\\a\\b");
        let pairs = |p: &str| crumbs(p).into_iter().map(|c| c.1).collect::<Vec<_>>();
        assert_eq!(pairs("C:\\Users\\x"), ["C:\\", "C:\\Users", "C:\\Users\\x"]);
        assert_eq!(pairs("\\\\srv\\share\\x"), ["\\\\srv\\share", "\\\\srv\\share\\x"]);
        assert_eq!(pairs(""), [""]);
        assert_eq!(parent(""), None);
        assert_eq!(parent("C:\\").as_deref(), Some(""));
        assert_eq!(parent("C:\\a").as_deref(), Some("C:\\"));
        assert_eq!(parent("\\\\srv\\share").as_deref(), Some(""));
        assert_eq!(parent("\\\\srv\\share\\x").as_deref(), Some("\\\\srv\\share"));
        assert_eq!(leaf("C:\\"), "C:");
        assert!(is_drive_root("C:\\") && !is_drive_root("C:\\a"));
    }

    #[test]
    fn unix_paths_work_alongside_windows() {
        assert_eq!(normalize(" / "), "/");
        assert_eq!(normalize("///"), "/");
        assert_eq!(normalize("/Users//a/b/"), "/Users/a/b");
        assert_eq!(join("/", "a"), "/a");
        assert_eq!(join("/Users/a", "b"), "/Users/a/b");
        let pairs = |p: &str| crumbs(p).into_iter().map(|c| c.1).collect::<Vec<_>>();
        assert_eq!(pairs("/"), ["/"]);
        assert_eq!(pairs("/Users/a"), ["/", "/Users", "/Users/a"]);
        assert_eq!(parent("/"), None);
        assert_eq!(parent("/Users").as_deref(), Some("/"));
        assert_eq!(parent("/Users/a").as_deref(), Some("/Users"));
        assert_eq!(leaf("/"), "/");
        assert_eq!(leaf("/Users/a"), "a");
        assert!(same_path("/Users/a", "/Users/a") && !same_path("/Users/a", "/Users/A"));
        assert_eq!(relocate("/a/b", "/a", "/c").as_deref(), Some("/c/b"));
        assert_eq!(relocate("/ab", "/a", "/c"), None);
    }

    #[test]
    fn renaming_a_folder_moves_what_is_inside() {
        let moved = |p: &str| relocate(p, "C:\\a\\旧", "C:\\a\\新名");
        assert_eq!(moved("C:\\a\\旧").as_deref(), Some("C:\\a\\新名"));
        assert_eq!(moved("c:\\A\\旧\\x\\y").as_deref(), Some("C:\\a\\新名\\x\\y"));
        assert_eq!(moved("C:\\a\\旧的"), None);
        assert_eq!(moved("C:\\a"), None);
        // 切在汉字中间也不出错
        assert_eq!(moved("C:\\ab中文"), None);
        assert_eq!([stem_len("a.tar.gz", false), stem_len("a.b", true), stem_len(".env", false)], [5, 3, 4]);
        assert!(name_problem("").is_some() && name_problem("a?").is_some() && name_problem("报告 (1).pdf").is_none());
    }

    #[test]
    fn trail_steps_back_and_forward() {
        let mut trail = Trail::default();
        assert!(trail.step(false, "a").is_none() && trail.step(true, "a").is_none() && !trail.can_back());
        trail.leave("a".into());
        trail.leave("b".into());
        assert_eq!(trail.step(false, "c").as_deref(), Some("b"));
        assert_eq!(trail.step(false, "b").as_deref(), Some("a"));
        assert_eq!(trail.step(true, "a").as_deref(), Some("b"));
        assert_eq!(trail.paths_mut().map(|p| p.as_str()).collect::<Vec<_>>(), ["a", "c"]);
        // 从中间去了别处，原来前面的不再能去
        trail.leave("b".into());
        assert!(trail.step(true, "d").is_none());
        assert_eq!(trail.step(false, "d").as_deref(), Some("b"));
    }

    #[test]
    fn breadcrumbs_collapse_the_middle() {
        let labels = ["C:", "Users", "someone", "projects", "target"];
        assert_eq!(collapsed_range(&labels, 1000.0), 0..0);
        let cut = collapsed_range(&labels, 180.0);
        assert!(cut.start == 1 && cut.end > 1 && cut.end < labels.len());
    }

    fn entry(name: &str, dir: bool, size: u64) -> Entry {
        Entry { name: name.into(), dir, size, mtime: size as i64, hidden: false, dimmed: false, access: None }
    }

    #[test]
    fn read_only_folder_and_writable_child_have_independent_actions() {
        let (no, yes) = (DirAccess::default(), DirAccess::WRITABLE);
        let items = [
            Entry { access: Some(no), ..entry("限制", true, 0) },
            Entry { access: Some(yes), ..entry("可写", true, 0) },
            entry("文件", false, 1),
        ];
        let base = r"C:\test";
        assert_eq!(target_access(base, no, &items, base), no);
        assert_eq!(target_access(base, no, &items, &join(base, "可写")), yes);
        assert_eq!(target_access(base, yes, &items, &join(base, "限制")), no);
        assert_eq!(target_access(base, yes, &items, &join(base, "已消失")), no);
        let mut selected = HashSet::from(["文件".to_owned()]);
        assert!(!may_edit(no, &items, &selected));
        assert!(may_edit(yes, &items, &selected));
        selected.insert("限制".into());
        assert!(!may_edit(yes, &items, &selected));
        let folders = DirAccess { files: false, folders: true };
        assert!(!folders.read_only() && folders.accepts(true) && !folders.accepts(false));
        assert!(!may_send(no, &items, &selected, Some("可写")));
        assert!(may_send(yes, &items, &selected, None), "只读目录可以传出");
        assert!(!may_send(folders, &items, &selected, Some("限制")), "整组里有文件");
        assert!(may_send(folders, &items, &selected, Some("可写")), "只传这个目录");
        let drives = [Entry { access: Some(folders), ..entry("C:\\", true, 0) }];
        assert_eq!(target_access("", no, &drives, "C:\\"), folders);
    }

    #[test]
    fn folders_stay_on_top_and_filter_ignores_case() {
        let mut list = vec![entry("b.txt", false, 1), entry("A.txt", false, 9), entry("z", true, 0), entry("c", true, 0)];
        list.push(Entry { hidden: true, ..entry("pagefile.sys", false, 5) });
        assert_eq!(sorted_view(&list, "", SortKey::Name, true), [3, 2, 1, 0]);
        assert_eq!(sorted_view(&list, "", SortKey::Name, false), [2, 3, 0, 1]);
        assert_eq!(sorted_view(&list, "", SortKey::Size, false), [2, 3, 1, 0]);
        assert_eq!(sorted_view(&list, " a.TXT ", SortKey::Name, true), [1]);
        // 普通隐藏项照常显示、照常排序
        list.push(Entry { dimmed: true, ..entry("AppData", true, 0) });
        assert_eq!(sorted_view(&list, "", SortKey::Name, true), [5, 3, 2, 1, 0]);
    }

    #[test]
    fn sizes_and_remaining_time() {
        assert_eq!(format_size(12), "12 B");
        assert_eq!(format_size(2560), "2.5 KB");
        assert_eq!(format_size(1_520_435), "1.45 MB");
        assert_eq!(format_size(104 * 1024 * 1024 + 200_000), "104.2 MB");
        assert_eq!(format_size(3 << 30), "3.00 GB");
        assert_eq!(format_remaining(Duration::from_millis(10)), "剩余 1 秒");
        assert_eq!(format_remaining(Duration::from_secs(200)), "剩余 3 分 20 秒");
        assert_eq!(format_remaining(Duration::from_secs(3900)), "剩余 1 小时 5 分");
        assert_eq!(format_time(0), "—");
        assert_eq!(format_time(1_700_000_000_000).len(), 16);
    }

    #[test]
    fn how_long_ago() {
        const MINUTE: i64 = 60_000;
        let now = 1_700_000_000_000;
        let ago = |minutes: i64| format_ago(now - minutes * MINUTE, now);
        assert_eq!([ago(0), ago(1), ago(59)], ["刚刚", "1 分钟前", "59 分钟前"]);
        assert_eq!([ago(60), ago(1439)], ["1 小时前", "23 小时前"]);
        assert_eq!([ago(1440), ago(43_199)], ["1 天前", "29 天前"]);
        assert_eq!(ago(43_200).len(), 10);
        // 改过系统时间
        assert_eq!(ago(-5), "刚刚");
        assert_eq!(format_ago(0, now), "");
    }

    #[test]
    fn shift_selects_the_range_in_either_direction() {
        let names = ["a", "b", "c", "d"];
        let mut picked = HashSet::new();
        select_range(&mut picked, &names, Some("c"), "a");
        assert_eq!(picked.len(), 3);
        picked.clear();
        select_range(&mut picked, &names, Some("gone"), "d");
        assert_eq!(picked.into_iter().collect::<Vec<_>>(), ["d"]);
    }

    #[test]
    fn narrow_tables_shrink_the_date_column() {
        assert_eq!(fit_columns(420.0, None, None), (208.0, MTIME_COL));
        // 最窄的窗口：日期只剩年月日，名称仍有一百多像素
        assert_eq!(fit_columns(297.0, None, None), (121.0, DATE_ONLY));
        // 名称列拖宽时先占日期列的地方，拖窄时后面留空
        assert_eq!(fit_columns(420.0, Some(230.0), None), (230.0, 96.0));
        assert_eq!(fit_columns(420.0, Some(1000.0), None), (244.0, DATE_ONLY));
        assert_eq!(fit_columns(420.0, Some(120.0), None), (120.0, MTIME_COL));
        assert_eq!(time_in_column(1_700_000_000_000, DATE_ONLY).len(), 10);
        assert_eq!(time_in_column(1_700_000_000_000, MTIME_COL).len(), 16);
    }

    #[test]
    fn old_ui_state_still_loads() {
        let old: crate::state::UiState = serde_json::from_str(r#"{"session_window_size":[800,600]}"#).unwrap();
        assert!(old.files.local_favorites.is_empty() && old.files.window_size.is_none());
        let partial: crate::state::UiState =
            serde_json::from_str(r#"{"files":{"local_columns":{"name":200.0}}}"#).unwrap();
        assert_eq!(partial.files.local_columns.name, Some(200.0));
    }
}
