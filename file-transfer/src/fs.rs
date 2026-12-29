//! 本机文件操作。全部是阻塞调用，由调用方放到阻塞线程里。
//!
//! 对方给的名字和路径只在这里变成真正的路径：绝对路径必须在盘符或网络共享下，相对路径的每一段
//! 都要是普通文件名，不能跳出目标目录，也不能是设备名或备用数据流。

use std::{
    collections::HashSet,
    fs::{File, Metadata, OpenOptions},
    io::{self, Read, Seek, SeekFrom},
    path::{Component, Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use crate::proto::{Code, DirAccess, Entry, Failure, FileInfo, Outcome, Place, Places, Policy, Reply, Target, VERSION};

#[cfg(windows)]
mod access;
#[cfg(windows)]
use access::{check_local, ordinary, reading};

#[cfg(not(windows))]
fn ordinary<T>(work: impl FnOnce() -> T) -> io::Result<T> {
    Ok(work())
}

#[cfg(not(windows))]
fn check_local(_: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn reading<T>(_: &Path, work: impl FnOnce() -> T) -> T {
    work()
}

pub const READ_ONLY: &str = "需要管理员权限，只能复制，不能修改";

fn denied(path: &Path) -> Failure {
    Failure::new(Code::Denied, format!("{READ_ONLY}（{}）", path.display()))
}

/// 文件名、目标目录等所有会改变磁盘的操作走这里。拒绝修改和源文件无法读取分开提示。
fn modify<T>(path: &Path, work: impl FnOnce() -> Reply<T>) -> Reply<T> {
    ordinary(|| {
        require_local(path)?;
        work()
    }).map_err(|_| denied(path))?
}

/// 没有普通登录会话的电脑不能改网络位置，见 `access::check_local`。
fn require_local(path: &Path) -> Reply<()> {
    check_local(path).map_err(|e| match e.kind() {
        io::ErrorKind::Unsupported => {
            Failure::new(Code::Denied, format!("这台电脑关闭了 UAC，不能修改网络位置（{}）", path.display()))
        }
        _ => write_failure(&e, path),
    })
}

pub(crate) fn write_failure(err: &io::Error, path: &Path) -> Failure {
    if err.kind() == io::ErrorKind::PermissionDenied { denied(path) } else { failure(err, path) }
}

/// 未完成部分的文件名：`.ggyc-<标识>.part`。和用户自己的文件不会重名，列目录时不显示。
const PART_PREFIX: &str = ".ggyc-";
const PART_SUFFIX: &str = ".part";

/// 系统选择器给的文件只有这种地址，没有路径（安卓）。只能当上传的来源，对方发来的路径过不了 [`abs_path`]。
const PROVIDED: &str = "content://";

type SourceOpener = Box<dyn Fn(&str) -> io::Result<File> + Send + Sync>;
static SOURCE_OPENER: OnceLock<SourceOpener> = OnceLock::new();

/// 设置怎么打开 `content://` 地址，每次都要返回新打开的文件。只有第一次设置有效。
pub fn set_source_opener(open: impl Fn(&str) -> io::Result<File> + Send + Sync + 'static) {
    let _ = SOURCE_OPENER.set(Box::new(open));
}

fn open_provided(path: &Path) -> Option<io::Result<File>> {
    let raw = path.to_str().filter(|raw| raw.starts_with(PROVIDED))?;
    let file = SOURCE_OPENER.get()?(raw);
    // 有的应用边下载边给，长度不知道，也不能从中间接着读
    Some(file.and_then(|file| if file.metadata()?.is_file() { Ok(file) } else { Err(io::ErrorKind::NotSeekable.into()) }))
}

/// 提示里怎么称呼这个文件。
pub(crate) fn shown(path: &Path) -> String {
    let path = path.to_string_lossy();
    if path.starts_with(PROVIDED) { "所选的文件".into() } else { path.into_owned() }
}

pub fn failure(err: &io::Error, path: &Path) -> Failure {
    let name = shown(path);
    // Windows：32/33 被占用，39/112 磁盘满
    let (code, what) = match (err.kind(), err.raw_os_error()) {
        (_, Some(32 | 33)) if cfg!(windows) => (Code::Busy, "正被其他程序占用"),
        (io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded, _) => (Code::DiskFull, "所在磁盘空间不足"),
        (_, Some(39 | 112)) if cfg!(windows) => (Code::DiskFull, "所在磁盘空间不足"),
        (io::ErrorKind::NotFound | io::ErrorKind::NotADirectory, _) => (Code::NotFound, "不存在"),
        (io::ErrorKind::PermissionDenied, _) => (Code::Denied, "没有访问权限"),
        (io::ErrorKind::NotSeekable, _) => (Code::Other, "不能直接发送，请先保存到本机"),
        _ => return Failure::new(Code::Other, format!("{name}：{err}")),
    };
    Failure::new(code, format!("{name} {what}"))
}

fn mtime(meta: &Metadata) -> i64 {
    match meta.modified().map(|t| t.duration_since(UNIX_EPOCH)) {
        Ok(Ok(d)) => d.as_millis() as i64,
        Ok(Err(before)) => -(before.duration().as_millis() as i64),
        Err(_) => 0,
    }
}

pub fn info(meta: &Metadata) -> FileInfo {
    #[cfg(unix)]
    let exec = {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o100 != 0
    };
    #[cfg(not(unix))]
    let exec = false;
    FileInfo { size: meta.len(), mtime: mtime(meta), exec }
}

/// 同一个文件：大小相同，修改时间相差不到 2 秒（FAT 的精度）。
fn same_file(a: FileInfo, b: FileInfo) -> bool {
    a.size == b.size && (a.mtime - b.mtime).abs() < 2000
}

/// 对方给的绝对路径。只接受盘符和网络共享，不接受设备路径。
pub fn abs_path(raw: &str) -> Reply<PathBuf> {
    let bad = || Failure::invalid(raw);
    if raw.contains('\0') || !Path::new(raw).is_absolute() {
        return Err(bad());
    }
    let path = std::path::absolute(raw).map_err(|_| bad())?;
    #[cfg(windows)]
    {
        use std::path::Prefix;
        let Some(Component::Prefix(prefix)) = path.components().next() else { return Err(bad()) };
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::UNC(..)) {
            return Err(bad());
        }
        // 盘符后面再出现冒号就是备用数据流
        if path.components().skip(1).any(|c| c.as_os_str().to_string_lossy().contains(':')) {
            return Err(bad());
        }
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(bad());
    }
    Ok(path)
}

/// 一段普通的文件名。按 Windows 的规则检查，别的系统上也不放过。
pub fn check_name(name: &str) -> Reply<()> {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(&stem[3..], "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³");
    let bad = name.is_empty()
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| c < ' ' || r#"<>:"/\|?*"#.contains(c))
        || device;
    if bad { Err(Failure::invalid(name)) } else { Ok(()) }
}

pub fn join_rel(dir: &Path, rel: &str) -> Reply<PathBuf> {
    let mut out = dir.to_path_buf();
    for part in rel.split('/') {
        check_name(part)?;
        out.push(part);
    }
    Ok(out)
}

pub fn is_part(name: &str) -> bool {
    name.starts_with(PART_PREFIX) && name.ends_with(PART_SUFFIX)
}

fn part_path(folder: &Path, id: &str) -> Reply<PathBuf> {
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Failure::invalid(id));
    }
    Ok(folder.join(format!("{PART_PREFIX}{id}{PART_SUFFIX}")))
}

#[cfg(unix)]
fn dir_access(path: &Path) -> DirAccess {
    use std::ffi::{CString, c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    const W_OK: c_int = 2;
    unsafe extern "C" {
        fn access(path: *const c_char, mode: c_int) -> c_int;
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return DirAccess::default();
    };
    if unsafe { access(c_path.as_ptr(), W_OK) } == 0 {
        DirAccess::WRITABLE
    } else {
        DirAccess::default()
    }
}

pub fn places() -> Places {
    let mut places = Vec::new();
    let mut add = |label: &str, path: Option<PathBuf>| {
        if let Some(path) = path.filter(|p| reading(p, || p.is_dir())) {
            places.push(Place { label: label.into(), path: path.to_string_lossy().into_owned(), access: None });
        }
    };
    add("桌面", dirs::desktop_dir());
    add("下载", dirs::download_dir());
    add("文档", dirs::document_dir());
    add("图片", dirs::picture_dir());
    add("视频", dirs::video_dir());
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = dirs::home_dir().filter(|p| p.is_dir()) {
            let s = home.to_string_lossy().into_owned();
            if !places.iter().any(|p| p.path == s) {
                places.push(Place { label: "主目录".into(), path: s, access: Some(dir_access(&home)) });
            }
        }
        if let Ok(entries) = std::fs::read_dir("/Volumes") {
            let mut vols = Vec::new();
            for item in entries.flatten() {
                let path = item.path();
                let name = item.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                if std::fs::canonicalize(&path).is_ok_and(|real| real == Path::new("/")) {
                    continue;
                }
                if path.is_dir() {
                    let access = Some(dir_access(&path));
                    vols.push(Place { label: name, path: path.to_string_lossy().into_owned(), access });
                }
            }
            vols.sort_by(|a, b| a.label.cmp(&b.label));
            places.extend(vols);
        }
        let root = Path::new("/");
        places.push(Place { label: "/".into(), path: "/".into(), access: Some(dir_access(root)) });
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::{
            Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives},
            System::WindowsProgramming::DRIVE_FIXED,
        };
        // 映射的网络盘只在用户平时的登录会话里有，管理员进程自己看不到
        let mapped = ordinary(|| (0..26u8).filter(|i| access::drive_exists(b'A' + i)).fold(0, |all, i| all | 1 << i));
        let drives = unsafe { GetLogicalDrives() } | mapped.unwrap_or_default();
        for i in (0..26u8).filter(|i| drives & (1 << i) != 0) {
            let letter = (b'A' + i) as char;
            let path = format!("{letter}:\\");
            let root = Path::new(&path);
            // “此电脑”可直接右键粘贴。只探测固定盘，不打开空光驱或断开的网络盘。
            let access = (unsafe { GetDriveTypeW(win::wide(root).as_ptr()) } == DRIVE_FIXED)
                .then(|| ordinary(|| access::directory(root)).unwrap_or_default());
            places.push(Place { label: format!("{letter}: 盘"), path, access });
        }
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    places.push(Place { label: "/".into(), path: "/".into(), access: Some(dir_access(Path::new("/"))) });
    let home = places.first().map(|p| p.path.clone()).unwrap_or_default();
    Places { version: VERSION, user: user(), home, places }
}

pub fn user() -> String {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    if cfg!(windows) { format!("{}\\{}", var("USERDOMAIN"), var("USERNAME")) } else { var("USER") }
}

/// 返回（不显示，淡显）。和资源管理器打开“显示隐藏的项目”时一样：
/// 同时带隐藏和系统属性的是受保护的系统文件，不显示；只带隐藏属性的淡显。
#[cfg(windows)]
fn visibility(meta: &Metadata, _: &str) -> (bool, bool) {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};
    let has = |flag| meta.file_attributes() & flag != 0;
    let (hidden, system) = (has(FILE_ATTRIBUTE_HIDDEN), has(FILE_ATTRIBUTE_SYSTEM));
    (hidden && system, hidden && !system)
}

#[cfg(not(windows))]
fn visibility(_: &Metadata, name: &str) -> (bool, bool) {
    (false, name.starts_with('.'))
}

/// “文档”里的“我的音乐”这类系统联接点：给旧程序兼容用的，指向别处的文件夹，系统禁止列出里面的内容。
#[cfg(windows)]
fn is_system_link(item: &std::fs::DirEntry) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_SYSTEM,
    };
    const ALL: u32 =
        FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_SYSTEM;
    item.metadata().is_ok_and(|m| m.file_attributes() & ALL == ALL)
}

#[cfg(not(windows))]
fn is_system_link(_: &std::fs::DirEntry) -> bool {
    false
}

fn entry(item: &std::fs::DirEntry, name: String) -> Option<Entry> {
    let own = item.metadata().ok()?;
    // 链接按它指向的东西显示，指向不存在的就按链接本身
    let meta = if own.is_symlink() { std::fs::metadata(item.path()).unwrap_or_else(|_| own.clone()) } else { own.clone() };
    let (hidden, dimmed) = visibility(&own, &name);
    let info = info(&meta);
    let dir = meta.is_dir();
    Some(Entry { name, dir, size: if dir { 0 } else { info.size }, mtime: info.mtime, hidden, dimmed, access: None })
}

pub fn list(path: &Path) -> Reply<Vec<Entry>> {
    reading(path, || list_here(path))
}

fn list_here(path: &Path) -> Reply<Vec<Entry>> {
    let items = std::fs::read_dir(path).map_err(|e| failure(&e, path))?;
    Ok(items
        .flatten()
        .filter_map(|item| {
            let name = item.file_name().into_string().ok()?;
            if is_part(&name) { None } else { entry(&item, name) }
        })
        .collect())
}

/// 探测子文件夹权限最多花这么久。网络共享或有上万个子文件夹时不能让列目录跟着变慢。
const PROBE_TIME: Duration = Duration::from_millis(500);

/// 先用进程的读取权限列出全部项目，再用普通用户身份探测当前目录和各子目录。
/// 每个目录单独判断，不沿用上级的结果。不能取得普通令牌时仍可浏览和复制出来。
/// 来不及探测的子目录不带权限，能不能改到操作时再由系统决定。
pub fn listing(path: &Path) -> Reply<Tree> {
    let mut entries = list(path)?;
    #[cfg(windows)]
    let access = ordinary(|| {
        let began = Instant::now();
        for item in entries.iter_mut().filter(|e| e.dir) {
            if began.elapsed() > PROBE_TIME {
                break;
            }
            item.access = Some(access::directory(&path.join(&item.name)));
        }
        access::directory(path)
    }).unwrap_or_else(|_| {
        for item in entries.iter_mut().filter(|e| e.dir) {
            item.access = Some(DirAccess::default());
        }
        DirAccess::default()
    });
    #[cfg(not(windows))]
    let access = {
        let began = Instant::now();
        for item in entries.iter_mut().filter(|e| e.dir) {
            if began.elapsed() > PROBE_TIME {
                break;
            }
            item.access = Some(dir_access(&path.join(&item.name)));
        }
        dir_access(path)
    };
    Ok(Tree { entries, access: Some(access), ..Tree::default() })
}

/// 展开结果：条目（目录在它的内容前面），以及读不了的子目录。
#[derive(Debug, Default)]
pub struct Tree {
    pub entries: Vec<Entry>,
    pub unreadable: Vec<String>,
    /// 浏览目录时返回，展开传输任务时省略。
    pub access: Option<DirAccess>,
}

/// 展开一个文件或文件夹。单个文件只有一项，相对路径为空。
/// 会跟随指向目录的链接，但跳过指回上层的，不会无限递归。系统自带的联接点也跳过。
pub fn walk(root: &Path, cancel: &AtomicBool) -> Reply<Tree> {
    walk_until(root, &|| cancel.load(Ordering::Relaxed))
}

fn walk_until(root: &Path, cancelled: &dyn Fn() -> bool) -> Reply<Tree> {
    reading(root, || walk_here(root, cancelled))
}

fn walk_here(root: &Path, cancelled: &dyn Fn() -> bool) -> Reply<Tree> {
    let meta = match open_provided(root) {
        Some(file) => file.and_then(|f| f.metadata()),
        None => std::fs::metadata(root),
    }
    .map_err(|e| failure(&e, root))?;
    let mut tree = Tree::default();
    if !meta.is_dir() {
        if !meta.is_file() {
            return Err(failure(&not_a_file(), root));
        }
        let info = info(&meta);
        tree.entries.push(Entry {
            name: String::new(),
            dir: false,
            size: info.size,
            mtime: info.mtime,
            hidden: false,
            dimmed: false,
            access: None,
        });
        return Ok(tree);
    }
    fn visit(dir: &Path, prefix: &str, above: &mut HashSet<PathBuf>, tree: &mut Tree, cancelled: &dyn Fn() -> bool) -> io::Result<()> {
        if cancelled() {
            return Ok(());
        }
        let real = std::fs::canonicalize(dir)?;
        if !above.insert(real.clone()) {
            return Ok(());
        }
        let items = std::fs::read_dir(dir).map(|items| items.flatten().take_while(|_| !cancelled()).collect::<Vec<_>>());
        for item in items.iter().flatten() {
            // 一个文件夹里可能有几十万个文件，逐个看也要很久
            if cancelled() {
                return Ok(());
            }
            let Ok(name) = item.file_name().into_string() else {
                tree.unreadable.push(format!("{prefix}{}", item.file_name().to_string_lossy()));
                continue;
            };
            if is_part(&name) || is_system_link(item) {
                continue;
            }
            let rel = format!("{prefix}{name}");
            let Some(e) = entry(item, rel.clone()) else {
                tree.unreadable.push(rel);
                continue;
            };
            let is_dir = e.dir;
            // 管道、套接字和设备没有内容可传，打开管道还会一直等
            #[cfg(unix)]
            if !is_dir && std::fs::metadata(item.path()).is_ok_and(|m| !m.is_file()) {
                tree.unreadable.push(rel);
                continue;
            }
            tree.entries.push(e);
            if is_dir && visit(&item.path(), &format!("{rel}/"), above, tree, cancelled).is_err() {
                tree.unreadable.push(rel);
            }
        }
        above.remove(&real);
        items.map(|_| ())
    }
    visit(root, "", &mut HashSet::new(), &mut tree, cancelled).map_err(|e| failure(&e, root))?;
    Ok(tree)
}

pub fn mkdir(parent: &Path, name: &str) -> Reply<PathBuf> {
    check_name(name)?;
    let path = parent.join(name);
    modify(parent, || match std::fs::create_dir(&path) {
        Ok(()) => Ok(path),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(Failure::new(Code::Exists, format!("“{name}”已经存在"))),
        Err(e) => Err(write_failure(&e, &path)),
    })
}

/// 目录里的一项，`name` 必须是普通文件名。
fn child(dir: &Path, name: &str) -> Reply<PathBuf> {
    check_name(name)?;
    Ok(dir.join(name))
}

/// 改名和删除不碰系统和用户的主目录，也不碰包着它们的文件夹。
fn check_expendable(path: &Path) -> Reply<()> {
    let vars = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "ProgramData"];
    #[cfg(target_os = "macos")]
    let system = [
        "/", "/System", "/Library", "/Applications", "/Users", "/Volumes",
        "/bin", "/sbin", "/usr", "/etc", "/var", "/private",
    ];
    #[cfg(not(target_os = "macos"))]
    let system: [&str; 0] = [];
    let mut kept = vars
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .chain(system.into_iter().map(PathBuf::from))
        .chain(dirs::home_dir());
    let low = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
    let target = low(path);
    if kept.any(|k| low(&k).starts_with(&target)) {
        return Err(Failure::new(Code::Denied, format!("{} 是系统需要的文件夹，不能改名或删除", path.display())));
    }
    Ok(())
}

fn check_editable(path: &Path) -> Reply<Metadata> {
    check_expendable(path)?;
    require_local(path)?;
    let meta = std::fs::symlink_metadata(path).map_err(|e| write_failure(&e, path))?;
    // 即便某个子项单独授予了 DELETE，也不能从只读目录里删掉它。
    #[cfg(windows)]
    {
        if let Some(parent) = path.parent() && access::directory(parent).read_only() {
            return Err(denied(parent));
        }
        if meta.is_dir() && access::directory(path).read_only() {
            return Err(denied(path));
        }
    }
    #[cfg(unix)]
    if let Some(parent) = path.parent() && dir_access(parent).read_only() {
        return Err(denied(parent));
    }
    Ok(meta)
}

/// Windows 有时允许靠父目录的 DELETE_CHILD 或文件自己的 DELETE 删除只读目录里的内容。
/// 先检查整棵树，避免删到一半才发现只读子目录。只遍历真正的目录，不跟随链接和联接点。
#[cfg(windows)]
fn check_remove_tree(path: &Path, meta: &Metadata) -> Reply<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let descend = |meta: &Metadata| meta.is_dir() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0;
    if !descend(meta) {
        return Ok(());
    }
    let mut todo = vec![path.to_owned()];
    while let Some(dir) = todo.pop() {
        for item in std::fs::read_dir(&dir).map_err(|e| write_failure(&e, &dir))? {
            let item = item.map_err(|e| write_failure(&e, &dir))?;
            if descend(&item.metadata().map_err(|e| write_failure(&e, &item.path()))?) {
                let child = item.path();
                if access::directory(&child).read_only() {
                    return Err(denied(&child));
                }
                todo.push(child);
            }
        }
    }
    Ok(())
}

/// 改名。只改大小写也可以；新名字已经有别的文件时报错，不会覆盖。
pub fn rename(dir: &Path, name: &str, to: &str) -> Reply<()> {
    let (from, target) = (child(dir, name)?, child(dir, to)?);
    if is_part(to) {
        return Err(Failure::invalid(to));
    }
    modify(dir, || rename_as_user(&from, &target, name, to))
}

fn rename_as_user(from: &Path, target: &Path, _name: &str, to: &str) -> Reply<()> {
    check_editable(from)?;
    #[cfg(windows)]
    let renamed = move_file(from, target, false);
    // 只改大小写时，不区分大小写的磁盘会说目标已存在，其实就是它自己
    #[cfg(not(windows))]
    let renamed = if _name.to_lowercase() == to.to_lowercase() && same_entry(from, target) {
        std::fs::rename(from, target)
    } else {
        move_file(from, target, false)
    };
    renamed.map_err(|e| match e.kind() {
        io::ErrorKind::AlreadyExists => Failure::new(Code::Exists, format!("已存在同名项目：{to}")),
        _ => write_failure(&e, from),
    })
}

/// 两个路径是不是磁盘上的同一项。
#[cfg(not(windows))]
fn same_entry(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |p: &Path| std::fs::symlink_metadata(p).map(|m| (m.dev(), m.ino())).ok();
    id(a).is_some_and(|a| id(b) == Some(a))
}

/// 永久删除，不进回收站。
pub fn remove(dir: &Path, names: &[String]) -> Outcome {
    ordinary(|| {
        let mut out = Outcome::default();
        for name in names {
            out.add(child(dir, name).and_then(|path| remove_as_user(&path)));
        }
        out
    }).unwrap_or_else(|_| Outcome { done: 0, failed: names.len(), reason: Some(denied(dir)) })
}

/// 删一个文件或整个文件夹。链接只删它自己，不碰它指向的内容。
fn remove_as_user(path: &Path) -> Reply<()> {
    let meta = check_editable(path)?;
    #[cfg(windows)]
    check_remove_tree(path, &meta)?;
    remove_one(path, &meta).map_err(|e| write_failure(&e, path))
}

fn remove_one(path: &Path, meta: &Metadata) -> io::Result<()> {
    if meta.is_dir() {
        return std::fs::remove_dir_all(path);
    }
    #[cfg(windows)]
    if std::os::windows::fs::FileTypeExt::is_symlink_dir(&meta.file_type()) {
        return std::fs::remove_dir(path);
    }
    match std::fs::remove_file(path) {
        #[cfg(windows)]
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && meta.permissions().readonly() => {
            unhide(path);
            std::fs::remove_file(path)
        }
        done => done,
    }
}

/// 把 `dir` 里的这些项复制到 `to`。`cancel` 变成非零时停下，删掉正在复制的那一项。
pub fn copy(dir: &Path, names: &[String], to: &Path, cancel: &AtomicI32) -> Reply<Outcome> {
    if !reading(to, || std::fs::metadata(to)).map_err(|e| failure(&e, to))?.is_dir() {
        return Err(Failure::new(Code::NotFound, format!("{} 不是文件夹", to.display())));
    }
    let mut out = Outcome::default();
    for name in names {
        if cancel.load(Ordering::Relaxed) != 0 {
            break;
        }
        out.add(child(dir, name).and_then(|from| copy_one(&from, name, to, cancel)));
    }
    Ok(out)
}

fn copy_one(from: &Path, name: &str, to: &Path, cancel: &AtomicI32) -> Reply<()> {
    // 先列完再动手：复制到自己里面时不会没完没了
    let tree = walk_until(from, &|| cancel.load(Ordering::Relaxed) != 0)?;
    // 没列完的清单不能拿去复制
    if cancel.load(Ordering::Relaxed) != 0 {
        return Err(Failure::new(Code::Other, "已取消复制"));
    }
    let total: u64 = tree.entries.iter().map(|e| e.size).sum();
    if reading(to, || lacks_space(to, total)) {
        return Err(Failure::new(Code::DiskFull, format!("{} 所在磁盘空间不足", to.display())));
    }
    let single = matches!(tree.entries.as_slice(), [only] if only.name.is_empty());
    let mut made = None;
    for candidate in copy_names(name, !single) {
        let target = to.join(&candidate);
        let result = copy_entry(from, &target, !single, cancel);
        match result {
            Ok(()) => {
                made = Some(target);
                break;
            }
            // 要写的文件和已有的文件夹同名时，系统报的是没有权限
            Err(e) if e.code == Code::Exists || single && reading(to, || target.is_dir()) => {}
            Err(e) => return Err(e),
        }
    }
    let made = made.ok_or_else(|| Failure::new(Code::Other, format!("“{name}”的副本太多")))?;
    if single {
        return Ok(());
    }

    let mut missed = tree.unreadable.len();
    let mut reason = None;
    for e in &tree.entries {
        // 名字来自本机的目录，不必再检查
        let rel: PathBuf = e.name.split('/').collect();
        let (source, target) = (from.join(&rel), made.join(&rel));
        let result = if cancel.load(Ordering::Relaxed) != 0 {
            Err(Failure::new(Code::Other, "已取消复制"))
        } else {
            copy_entry(&source, &target, e.dir, cancel)
        };
        let Err(failed) = result else { continue };
        if cancel.load(Ordering::Relaxed) != 0 || failed.code == Code::DiskFull {
            // 刚建的文件夹，里面只有复制来的东西
            let _ = ordinary(|| remove_as_user(&made));
            return Err(failed);
        }
        missed += 1;
        reason.get_or_insert(failed);
    }
    match missed {
        0 => Ok(()),
        _ => {
            let why = reason.map_or_else(|| "没有访问权限".to_owned(), |f| f.message);
            Err(Failure::new(Code::Other, format!("“{name}”里有 {missed} 项没能复制：{why}")))
        }
    }
}

/// `名字.ext`、`名字 - 副本.ext`、`名字 - 副本 (2).ext`……文件夹没有扩展名。
fn copy_names(name: &str, dir: bool) -> impl Iterator<Item = String> + '_ {
    let (stem, ext) = match name.rfind('.') {
        Some(dot) if dot > 0 && !dir => name.split_at(dot),
        _ => (name, ""),
    };
    let numbered = (2..10_000).map(move |n| format!("{stem} - 副本 ({n}){ext}"));
    [name.to_owned(), format!("{stem} - 副本{ext}")].into_iter().chain(numbered)
}

/// 普通用户读得了源文件时交给系统复制，属性、下载标记等都会带上。
/// 只有管理员读得了时要分开打开源和目标：CopyFileExW 会用同一个令牌打开两边。
fn copy_entry(from: &Path, to: &Path, dir: bool, cancel: &AtomicI32) -> Reply<()> {
    let source = if dir { None } else { Some(open_source(from).map_err(|e| failure(&e, from))?) };
    modify(to, || {
        let copied = match source {
            #[cfg(windows)]
            Some(_) if File::open(from).is_ok() => copy_native(from, to, cancel),
            Some(source) => copy_file(source, to, cancel),
            None => std::fs::create_dir(to),
        };
        copied.map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => Failure::new(Code::Exists, "目标已存在"),
            _ => write_failure(&e, to),
        })
    })
}

fn not_a_file() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "不是普通文件")
}

/// 打开要发送或复制的文件。
pub(crate) fn open_source(path: &Path) -> io::Result<File> {
    if let Some(file) = open_provided(path) {
        return file;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 别的程序还能改名、删除和写入。内容变没变最后再核对
        options.share_mode(7);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 没有写入方的管道会让打开一直等下去。对普通文件没有影响
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = reading(path, || options.open(path))?;
    #[cfg(unix)]
    {
        let meta = file.metadata()?;
        if !meta.is_file() && !meta.is_dir() {
            return Err(not_a_file());
        }
    }
    Ok(file)
}

/// 目标已经存在时报错。中途停下时系统会删掉半截文件。
#[cfg(windows)]
fn copy_native(from: &Path, to: &Path, cancel: &AtomicI32) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{COPY_FILE_FAIL_IF_EXISTS, CopyFileExW};
    let done = unsafe {
        CopyFileExW(
            win::wide(from).as_ptr(), win::wide(to).as_ptr(), None, std::ptr::null(), cancel.as_ptr(), COPY_FILE_FAIL_IF_EXISTS,
        )
    };
    if done == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// 目标已经存在时报错。中途停下不留半截文件。
fn copy_file(mut source: File, to: &Path, cancel: &AtomicI32) -> io::Result<()> {
    use std::io::Write;
    let mut target = OpenOptions::new().write(true).create_new(true).open(to)?;
    let mut buf = vec![0u8; 1 << 20];
    let copied = loop {
        if cancel.load(Ordering::Relaxed) != 0 {
            break Err(io::ErrorKind::Interrupted.into());
        }
        match source.read(&mut buf).and_then(|n| target.write_all(&buf[..n]).map(|()| n)) {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            Err(e) => break Err(e),
        }
    };
    if copied.is_err() {
        drop(target);
        let _ = std::fs::remove_file(to);
        return copied;
    }
    let meta = source.metadata()?;
    let _ = target.set_modified(meta.modified()?);
    // 安卓的共享存储不支持改权限
    #[cfg(target_os = "android")]
    let _ = target.set_permissions(meta.permissions());
    #[cfg(not(any(windows, target_os = "android")))]
    target.set_permissions(meta.permissions())?;
    Ok(())
}

/// 在后台线程复制，丢掉返回的 future 就停下。线程清理完才放开 `held`，调用方可以靠它等到真正停下。
pub async fn copy_until_dropped(dir: String, names: Vec<String>, to: String, held: impl Send + 'static) -> Reply<Outcome> {
    struct Stop(Arc<AtomicI32>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(1, Ordering::Relaxed);
        }
    }
    let cancel = Arc::new(AtomicI32::new(0));
    let _stop = Stop(cancel.clone());
    crate::server::blocking(move || {
        let _held = held;
        copy(&abs_path(&dir)?, &names, &abs_path(&to)?, &cancel)
    })
    .await
}

pub fn make_dirs(dir: &Path, rels: &[String]) -> Reply<()> {
    modify(dir, || {
        for rel in rels {
            let path = join_rel(dir, rel)?;
            require_local(&path)?;
            std::fs::create_dir_all(&path).map_err(|e| write_failure(&e, &path))?;
        }
        Ok(())
    })
}

pub fn discard(dir: &Path, parts: &[(String, String)]) -> Reply<()> {
    modify(dir, || discard_as_user(dir, parts))
}

fn discard_as_user(dir: &Path, parts: &[(String, String)]) -> Reply<()> {
    for (rel, part) in parts {
        let target = join_rel(dir, rel)?;
        let folder = target.parent().ok_or_else(|| Failure::invalid(rel))?;
        let part = part_path(folder, part)?;
        #[cfg(windows)]
        if access::directory(folder).read_only() {
            if part.try_exists().is_ok_and(|exists| !exists) {
                continue;
            }
            return Err(denied(folder));
        }
        // 刚取消的传输可能还没松手
        for attempt in 0..20 {
            match std::fs::remove_file(&part) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) if e.raw_os_error() == Some(32) && attempt < 19 => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => return Err(write_failure(&e, &part)),
            }
        }
    }
    Ok(())
}

/// 打开着的未完成部分，以及已有内容的哈希状态。
pub struct Partial {
    pub file: File,
    pub have: u64,
    pub hasher: blake3::Hasher,
    path: PathBuf,
    folder: PathBuf,
    name: String,
}

pub enum Ready {
    /// 上次可能已经传完：目标位置有大小和时间都相同的文件。`hash` 和发送方一致才算
    Complete { name: String, hash: String },
    Receive(Partial),
}

/// 开始收一个文件之前：处理同名，检查磁盘空间，接上上次的部分。
pub fn prepare(target: &Target, offer: FileInfo, cancel: &AtomicBool) -> Reply<Ready> {
    let dir = abs_path(&target.dir)?;
    modify(&dir, || prepare_as_user(&dir, target, offer, cancel))
}

fn prepare_as_user(dir: &Path, target: &Target, offer: FileInfo, cancel: &AtomicBool) -> Reply<Ready> {
    let path = join_rel(dir, &target.rel)?;
    let (Some(folder), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str())) else {
        return Err(Failure::invalid(&target.rel));
    };
    require_local(folder)?;
    std::fs::create_dir_all(folder).map_err(|e| write_failure(&e, folder))?;
    #[cfg(windows)]
    if !access::directory(folder).files {
        return Err(denied(folder));
    }

    let part = part_path(folder, &target.part)?;
    // 传完时未完成部分会改成正式名字。它还在就是没传完，大小和时间都相同的只是用户原来的文件
    if target.resumed && !part.exists() {
        let mut done = None;
        for candidate in names(name) {
            match std::fs::metadata(folder.join(&candidate)) {
                // 保留两者时，编号最大的才是刚传的
                Ok(meta) if meta.is_file() && same_file(info(&meta), offer) => done = Some(candidate),
                Ok(_) => {}
                Err(_) => break,
            }
            if target.policy == Policy::Overwrite {
                break;
            }
        }
        if let Some(name) = done {
            let read = open_source(&folder.join(&name)).and_then(|mut file| hash_prefix(&mut file, offer.size, cancel));
            match read {
                // 内容一致也可能是用户自己的文件，所以不改它的权限
                Ok(hasher) => return Ok(Ready::Complete { name, hash: hasher.finalize().to_hex().to_string() }),
                Err(e) if cancel.load(Ordering::Relaxed) => return Err(failure(&e, &path)),
                // 读不了就没法确认，当作同名文件处理
                Err(_) => {}
            }
        }
    }
    if target.policy != Policy::KeepBoth
        && let Ok(meta) = std::fs::metadata(&path)
    {
        if meta.is_dir() {
            return Err(Failure::new(Code::Other, format!("目标位置已有同名文件夹“{name}”")));
        }
        if target.policy == Policy::Ask {
            return Err(exists(name, &meta));
        }
        // 系统不让覆盖，别等全部传完才报错
        #[cfg(windows)]
        if meta.permissions().readonly() {
            return Err(Failure::new(Code::Other, format!("目标位置的“{name}”设成了只读，不能覆盖")));
        }
    }

    let mut file = open_part(&part)?;
    let mut have = file.metadata().map_err(|e| failure(&e, &part))?.len();
    if have > offer.size {
        file.set_len(0).map_err(|e| write_failure(&e, &part))?;
        have = 0;
    }
    if lacks_space(folder, offer.size - have) {
        if have == 0 {
            drop(file);
            let _ = std::fs::remove_file(&part);
        }
        return Err(Failure::new(Code::DiskFull, format!("{} 所在磁盘空间不足", folder.display())));
    }
    let hasher = hash_prefix(&mut file, have, cancel).map_err(|e| failure(&e, &part))?;
    Ok(Ready::Receive(Partial { file, have, hasher, path: part, folder: folder.to_path_buf(), name: name.to_owned() }))
}

fn exists(name: &str, meta: &Metadata) -> Failure {
    Failure { existing: Some(info(meta)), ..Failure::new(Code::Exists, format!("目标位置已有同名文件“{name}”")) }
}

fn open_part(path: &Path) -> Reply<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // 同时只允许一个写入者。没传完时对用户隐藏
        options.share_mode(1).attributes(2);
    }
    // 连接断开后马上续传时，旧的一路可能还没退出
    let mut tries = 0;
    loop {
        match options.open(path) {
            Ok(file) => return Ok(file),
            Err(e) if cfg!(windows) && e.raw_os_error() == Some(32) && tries < 50 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(write_failure(&e, path)),
        }
    }
}

/// 对前 `len` 字节做哈希，文件位置停在 `len`。`cancel` 置位时提前报错返回。
pub fn hash_prefix(file: &mut File, len: u64, cancel: &AtomicBool) -> io::Result<blake3::Hasher> {
    let mut hasher = blake3::Hasher::new();
    file.seek(SeekFrom::Start(0))?;
    let mut left = len;
    let mut buf = vec![0u8; if len == 0 { 0 } else { 1 << 20 }];
    while left > 0 {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let want = left.min(buf.len() as u64) as usize;
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        hasher.update(&buf[..n]);
        left -= n as u64;
    }
    Ok(hasher)
}

impl Partial {
    /// 丢掉已有内容，从头收。
    pub fn restart(&mut self) -> Reply<()> {
        self.have = 0;
        self.hasher.reset();
        self.file.set_len(0).and_then(|()| self.file.seek(SeekFrom::Start(0))).map(|_| ()).map_err(|e| write_failure(&e, &self.path))
    }

    /// 内容写完、校验过之后放到最终位置，返回保存的名字。
    pub fn publish(self, offer: FileInfo, policy: Policy) -> Reply<String> {
        let folder = self.folder.clone();
        modify(&folder, || self.publish_as_user(offer, policy))
    }

    fn publish_as_user(self, offer: FileInfo, policy: Policy) -> Reply<String> {
        let Self { file, path: part, folder, name, .. } = self;
        #[cfg(windows)]
        if !access::directory(&folder).files {
            return Err(denied(&folder));
        }
        // 时间设不上不影响内容
        let _ = file.set_modified(time(offer.mtime));
        // 上次收完没能放到最终位置时，留下的部分可能已经可以运行
        #[cfg(unix)]
        set_runnable(&file, offer.exec);
        drop(file);
        // 放到正式名字以后才取消隐藏，没放成的部分不该露出来
        if policy == Policy::Overwrite {
            let target = folder.join(&name);
            move_file(&part, &target, true).map_err(|e| write_failure(&e, &target))?;
            unhide(&target);
            return Ok(name);
        }
        for candidate in names(&name) {
            let target = folder.join(&candidate);
            match move_file(&part, &target, false) {
                Ok(()) => {
                    unhide(&target);
                    return Ok(candidate);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    // 传输期间冒出来的同名文件。内容已经收完，用户选好后不用重传
                    if policy == Policy::Ask && let Ok(meta) = std::fs::metadata(&target) {
                        return Err(exists(&name, &meta));
                    }
                }
                Err(e) => return Err(write_failure(&e, &target)),
            }
        }
        Err(Failure::new(Code::Other, format!("“{name}”的同名文件太多")))
    }

    pub fn remove(self) {
        let path = self.path.clone();
        drop(self);
        let _ = ordinary(|| {
            if check_editable(&path).is_ok() {
                let _ = std::fs::remove_file(path);
            }
        });
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// 可以运行时，能读这个文件的人也能运行它，和系统新建程序时的默认权限一致。
#[cfg(unix)]
fn set_runnable(file: &File, yes: bool) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = file.metadata() {
        let mode = meta.permissions().mode();
        let wanted = if yes { mode | (mode & 0o444) >> 2 } else { mode & !0o111 };
        if wanted != mode {
            let _ = file.set_permissions(std::fs::Permissions::from_mode(wanted));
        }
    }
}

fn time(ms: i64) -> SystemTime {
    let d = Duration::from_millis(ms.unsigned_abs());
    let t = if ms >= 0 { UNIX_EPOCH.checked_add(d) } else { UNIX_EPOCH.checked_sub(d) };
    t.unwrap_or(UNIX_EPOCH)
}

/// `名字.ext`、`名字 (1).ext`、`名字 (2).ext`……
fn names(name: &str) -> impl Iterator<Item = String> + '_ {
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    std::iter::once(name.to_owned()).chain((1..10_000).map(move |n| format!("{stem} ({n}){ext}")))
}

#[cfg(windows)]
mod win {
    use std::{ffi::OsString, os::windows::ffi::OsStrExt, path::Path};

    /// 标准库会给过长的路径加 `\\?\`，直接调系统接口时要自己加。
    pub fn wide(path: &Path) -> Vec<u16> {
        let text = path.as_os_str();
        let long = if text.len() < 240 || text.to_string_lossy().starts_with(r"\\?\") {
            text.to_owned()
        } else if let Some(share) = text.to_string_lossy().strip_prefix(r"\\") {
            OsString::from(format!(r"\\?\UNC\{share}"))
        } else {
            let mut long = OsString::from(r"\\?\");
            long.push(text);
            long
        };
        long.encode_wide().chain(Some(0)).collect()
    }
}

#[cfg(windows)]
fn move_file(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
    let flags = if replace { MOVEFILE_REPLACE_EXISTING } else { 0 };
    // 杀毒软件会在文件刚关闭时短暂占用
    for attempt in 0.. {
        if unsafe { MoveFileExW(win::wide(from).as_ptr(), win::wide(to).as_ptr(), flags) } != 0 {
            break;
        }
        let err = io::Error::last_os_error();
        if attempt >= 20 || err.raw_os_error() != Some(32) {
            return Err(err);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

#[cfg(not(windows))]
fn move_file(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    if replace {
        return std::fs::rename(from, to);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = |p: &Path| std::ffi::CString::new(p.as_os_str().as_bytes());
        let (a, b) = (c_path(from)?, c_path(to)?);
        if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) } == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EINVAL)) {
            return Err(err);
        }
    }
    // 先试硬链接，目标已存在时系统会直接拒绝。安卓的共享存储、exFAT 和目录用不了
    #[cfg(not(target_os = "macos"))]
    match std::fs::hard_link(from, to) {
        Ok(()) => return std::fs::remove_file(from),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(e),
        Err(_) => {}
    }
    move_checked(from, to)
}

/// 磁盘不支持“不覆盖的改名”时（例如安卓的共享存储、U 盘常用的 exFAT 和 FAT），先占住位置，再盖掉自己的占位。
/// 新建是原子的，别的程序同时新建同名文件时只有一方能成功。
#[cfg(not(windows))]
fn move_checked(from: &Path, to: &Path) -> io::Result<()> {
    let dir = std::fs::symlink_metadata(from)?.is_dir();
    if dir {
        std::fs::create_dir(to)?;
    } else {
        OpenOptions::new().write(true).create_new(true).open(to)?;
    }
    std::fs::rename(from, to).inspect_err(|_| {
        // 占位里已经有内容，说明被别的程序用上了，要留着
        if dir {
            let _ = std::fs::remove_dir(to);
        } else if std::fs::symlink_metadata(to).is_ok_and(|m| m.is_file() && m.len() == 0) {
            let _ = std::fs::remove_file(to);
        }
    })
}

#[cfg(windows)]
fn unhide(path: &Path) {
    use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, SetFileAttributesW};
    unsafe { SetFileAttributesW(win::wide(path).as_ptr(), FILE_ATTRIBUTE_NORMAL) };
}

#[cfg(not(windows))]
fn unhide(_: &Path) {}

#[cfg(windows)]
fn free_space(dir: &Path) -> Option<u64> {
    let mut free = 0u64;
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            win::wide(dir).as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut(),
        )
    };
    (ok != 0).then_some(free)
}

#[cfg(target_os = "macos")]
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    // statvfs 的块数只有 32 位，大磁盘会溢出
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    if unsafe { libc::statfs(path.as_ptr(), fs.as_mut_ptr()) } != 0 {
        return None;
    }
    let fs = unsafe { fs.assume_init() };
    // 有些网络位置不报告容量
    (fs.f_blocks > 0).then(|| fs.f_bavail.saturating_mul(fs.f_bsize.into()))
}

#[cfg(all(unix, not(target_os = "macos")))]
#[allow(clippy::unnecessary_cast)] // 字段宽度各系统不同
fn free_space(dir: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(dir.as_ptr(), &mut stat) } == 0).then(|| stat.f_bavail as u64 * stat.f_frsize as u64)
}

/// 算上系统会自动清理的部分（本地快照、缓存等），访达显示的可用空间也是这样算的。查询较慢。
#[cfg(target_os = "macos")]
fn reclaimable_space(dir: &Path) -> Option<u64> {
    use std::{ffi::c_void, os::unix::ffi::OsStrExt, ptr::null};
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFURLVolumeAvailableCapacityForImportantUsageKey: *const c_void;
        fn CFURLCreateFromFileSystemRepresentation(alloc: *const c_void, path: *const u8, len: isize, dir: u8) -> *const c_void;
        fn CFURLCopyResourcePropertyForKey(
            url: *const c_void, key: *const c_void, value: *mut *const c_void, error: *mut *const c_void,
        ) -> u8;
        fn CFNumberGetValue(number: *const c_void, kind: isize, value: *mut c_void) -> u8;
        fn CFRelease(object: *const c_void);
    }
    const SINT64: isize = 4;
    let path = dir.as_os_str().as_bytes();
    unsafe {
        let url = CFURLCreateFromFileSystemRepresentation(null(), path.as_ptr(), path.len() as isize, 1);
        if url.is_null() {
            return None;
        }
        let (mut number, mut bytes) = (null(), 0i64);
        let found = CFURLCopyResourcePropertyForKey(
            url, kCFURLVolumeAvailableCapacityForImportantUsageKey, &mut number, std::ptr::null_mut(),
        ) != 0;
        CFRelease(url);
        if !found || number.is_null() {
            return None;
        }
        let read = CFNumberGetValue(number, SINT64, (&raw mut bytes).cast()) != 0;
        CFRelease(number);
        read.then(|| bytes.max(0) as u64)
    }
}

/// 确定放不下 `need` 字节。查不到容量时不拦。
fn lacks_space(dir: &Path, need: u64) -> bool {
    if free_space(dir).is_none_or(|free| free >= need) {
        return false;
    }
    #[cfg(target_os = "macos")]
    if reclaimable_space(dir).is_some_and(|free| free >= need) {
        return false;
    }
    true
}

#[cfg(all(test, target_os = "macos"))]
mod mac_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn mac_places_include_root_and_home() {
        let p = places();
        assert!(p.places.iter().any(|x| x.path == "/"));
        if let Some(home) = dirs::home_dir() {
            let s = home.to_string_lossy();
            assert!(p.places.iter().any(|x| x.path == s));
        }
        assert!(p.places.iter().any(|x| x.path == "/").then_some(()).is_some());
    }

    /// 放在 `TMPDIR` 里，指到别的磁盘就能测那种文件系统。
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("ggyc-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn fifo(&self, name: &str) -> bool {
            let path = std::ffi::CString::new(self.0.join(name).to_str().unwrap()).unwrap();
            unsafe { libc::mkfifo(path.as_ptr(), 0o600) == 0 }
        }

        fn receive(&self, rel: &str, offer: FileInfo, policy: Policy) -> Reply<String> {
            self.receive_again(rel, offer, policy, false)
        }

        fn receive_again(&self, rel: &str, offer: FileInfo, policy: Policy, resumed: bool) -> Reply<String> {
            let target = Target {
                dir: self.0.to_str().unwrap().into(),
                rel: rel.into(),
                part: "00112233445566778899aabbccddeeff".into(),
                policy,
                resumed,
            };
            match prepare(&target, offer, &AtomicBool::new(false))? {
                Ready::Receive(mut partial) => {
                    if partial.have == 0 {
                        std::io::Write::write_all(&mut partial.file, b"new").unwrap();
                    }
                    partial.publish(offer, policy)
                }
                Ready::Complete { name, .. } => Ok(name),
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const OFFER: FileInfo = FileInfo { size: 3, mtime: 1_700_000_000_000, exec: false };

    #[test]
    fn mac_received_files_are_saved_without_replacing_others() {
        let dir = Scratch::new("publish");
        assert_eq!(dir.receive("a.txt", OFFER, Policy::Ask).unwrap(), "a.txt");
        assert_eq!(dir.receive("a.txt", OFFER, Policy::Ask).unwrap_err().code, Code::Exists);
        std::fs::write(dir.0.join("a.txt"), "old").unwrap();
        assert_eq!(dir.receive("a.txt", OFFER, Policy::KeepBoth).unwrap(), "a (1).txt");
        assert_eq!(std::fs::read(dir.0.join("a.txt")).unwrap(), b"old");
        assert_eq!(dir.receive("a.txt", OFFER, Policy::Overwrite).unwrap(), "a.txt");
        assert_eq!(std::fs::read(dir.0.join("a.txt")).unwrap(), b"new");
        assert!(!std::fs::read_dir(&dir.0).unwrap().flatten().any(|e| is_part(e.file_name().to_str().unwrap())));
    }

    #[test]
    fn mac_moving_without_system_support_still_never_replaces() {
        let dir = Scratch::new("move");
        let (from, to) = (dir.0.join("from"), dir.0.join("to"));
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();
        assert_eq!(move_checked(&from, &to).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&to).unwrap(), b"old");
        std::fs::remove_file(&to).unwrap();
        move_checked(&from, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
        assert!(!from.exists());
    }

    #[test]
    fn mac_rename_never_replaces_another_file() {
        let dir = Scratch::new("rename");
        std::fs::write(dir.0.join("readme.md"), "low").unwrap();
        std::fs::create_dir(dir.0.join("folder")).unwrap();
        std::fs::write(dir.0.join("other"), "other").unwrap();
        assert_eq!(rename(&dir.0, "readme.md", "other").unwrap_err().code, Code::Exists);
        rename(&dir.0, "folder", "Folder").unwrap();
        rename(&dir.0, "Folder", "moved").unwrap();
        let sensitive = !dir.0.join("README.md").exists();
        if sensitive {
            std::fs::write(dir.0.join("README.md"), "up").unwrap();
            assert_eq!(rename(&dir.0, "readme.md", "README.md").unwrap_err().code, Code::Exists);
            assert_eq!(std::fs::read(dir.0.join("README.md")).unwrap(), b"up");
        } else {
            rename(&dir.0, "readme.md", "README.md").unwrap();
            assert!(list(&dir.0).unwrap().iter().any(|e| e.name == "README.md"));
        }
        eprintln!("case sensitive: {sensitive}");
    }

    #[test]
    fn mac_full_disks_are_refused_up_front() {
        let dir = Scratch::new("space");
        assert!(free_space(&dir.0).is_some_and(|free| free > 0));
        assert!(!lacks_space(&dir.0, 1));
        assert!(lacks_space(&dir.0, 1 << 60));
        let huge = FileInfo { size: 1 << 60, ..OFFER };
        assert_eq!(dir.receive("huge", huge, Policy::Ask).unwrap_err().code, Code::DiskFull);
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
        eprintln!("free {:?}, reclaimable {:?}", free_space(&dir.0), reclaimable_space(&dir.0));
    }

    #[test]
    fn mac_programs_stay_runnable() {
        let dir = Scratch::new("exec");
        let mode = |name: &str| std::fs::metadata(dir.0.join(name)).unwrap().permissions().mode() & 0o111;
        dir.receive("tool", FileInfo { exec: true, ..OFFER }, Policy::Ask).unwrap();
        assert_ne!(mode("tool") & 0o100, 0);
        dir.receive("note", OFFER, Policy::Ask).unwrap();
        // exFAT 上所有文件都带可执行权限
        if info(&std::fs::metadata(dir.0.join("note")).unwrap()).exec {
            return;
        }
        assert_eq!(mode("note"), 0);
        // 旧版本不带这一项，也认不出这一项
        assert_eq!(serde_json::to_string(&OFFER).unwrap(), r#"{"size":3,"mtime":1700000000000}"#);
        assert_eq!(serde_json::from_str::<FileInfo>(r#"{"size":3,"mtime":1700000000000}"#).unwrap(), OFFER);
    }

    /// 传输中断期间，源文件的可执行权限变了。
    #[test]
    fn mac_resuming_follows_the_current_run_permission() {
        let dir = Scratch::new("exec-resume");
        let program = FileInfo { exec: true, ..OFFER };
        let runnable = |name: &str| info(&std::fs::metadata(dir.0.join(name)).unwrap()).exec;

        // 收完时冒出同名文件，留下的部分已经可以运行
        let target = |policy| Target {
            dir: dir.0.to_str().unwrap().into(),
            rel: "tool".into(),
            part: "00112233445566778899aabbccddeeff".into(),
            policy,
            resumed: false,
        };
        let Ready::Receive(mut partial) = prepare(&target(Policy::Ask), program, &AtomicBool::new(false)).unwrap() else {
            panic!("expected a new part");
        };
        std::io::Write::write_all(&mut partial.file, b"new").unwrap();
        std::fs::write(dir.0.join("tool"), "old").unwrap();
        if runnable("tool") {
            // exFAT 上所有文件都带可执行权限
            return;
        }
        assert_eq!(partial.publish(program, Policy::Ask).unwrap_err().code, Code::Exists);
        assert_eq!(dir.receive_again("tool", OFFER, Policy::Overwrite, true).unwrap(), "tool");
        assert_eq!(std::fs::read(dir.0.join("tool")).unwrap(), b"new");
        assert!(!runnable("tool"));

        // 大小和时间都相同，当作早就传完了。它也可能是用户自己的文件，权限不能动
        assert_eq!(dir.receive_again("tool", program, Policy::Ask, true).unwrap(), "tool");
        assert!(!runnable("tool"));
    }

    /// 别的程序同时在同一位置新建文件，谁先谁得，都不能被盖掉。
    #[test]
    fn mac_moving_without_system_support_respects_other_programs() {
        let dir = Scratch::new("move-race");
        let from = dir.0.join("from");
        let mut lost = 0;
        for i in 0..300 {
            let to = dir.0.join(format!("to{i}"));
            std::fs::write(&from, "ours").unwrap();
            let start = std::sync::Barrier::new(2);
            let (moved, created) = std::thread::scope(|s| {
                let other = s.spawn(|| {
                    start.wait();
                    let mut file = OpenOptions::new().write(true).create_new(true).open(&to)?;
                    std::io::Write::write_all(&mut file, b"theirs")
                });
                start.wait();
                (move_checked(&from, &to), other.join().unwrap())
            });
            lost += usize::from(moved.is_ok() == created.is_ok());
            let kept = std::fs::read(&to).unwrap();
            lost += usize::from(kept != if moved.is_ok() { &b"ours"[..] } else { b"theirs" });
        }
        assert_eq!(lost, 0);

        // 文件夹也一样
        let (from, to) = (dir.0.join("folder"), dir.0.join("taken"));
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join("x"), "x").unwrap();
        std::fs::create_dir(&to).unwrap();
        assert_eq!(move_checked(&from, &to).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        std::fs::remove_dir(&to).unwrap();
        move_checked(&from, &to).unwrap();
        assert_eq!(std::fs::read(to.join("x")).unwrap(), b"x");
    }

    #[test]
    fn mac_pipes_are_skipped_instead_of_waited_for() {
        let dir = Scratch::new("fifo");
        let source = dir.0.join("project");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("a"), "a").unwrap();
        if !dir.fifo("project/pipe") {
            return;
        }
        let tree = walk(&source, &AtomicBool::new(false)).unwrap();
        assert_eq!(tree.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["a"]);
        assert_eq!(tree.unreadable, ["pipe"]);
        assert!(walk(&source.join("pipe"), &AtomicBool::new(false)).is_err());
        assert!(open_source(&source.join("pipe")).is_err());
        let to = dir.0.join("to");
        std::fs::create_dir(&to).unwrap();
        let out = copy(&dir.0, &["project".into()], &to, &AtomicI32::new(0)).unwrap();
        assert_eq!((out.done, out.failed), (0, 1));
        assert_eq!(std::fs::read(to.join("project/a")).unwrap(), b"a");
    }

    #[test]
    fn mac_system_folders_and_home_are_kept() {
        let refused = |p: &str| check_expendable(Path::new(p)).is_err();
        for sys in ["/", "/System", "/system", "/Library", "/Applications", "/Users", "/Volumes", "/usr"] {
            assert!(refused(sys), "expected refused: {sys}");
        }
        let home = dirs::home_dir().unwrap();
        assert!(refused(home.to_str().unwrap()));
        assert!(!refused(home.join("Desktop").join("ggyc-test-file").to_str().unwrap()));
        assert!(!refused("/System.old"));
    }

    #[test]
    fn mac_listing_detects_read_only_directories() {
        let root_tree = listing(Path::new("/")).unwrap();
        assert!(root_tree.access.is_some());
        let dir = std::env::temp_dir().join(format!("ggyc-ro-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ro = dir.join("readonly");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let tree = listing(&dir).unwrap();
        assert_eq!(tree.access, Some(DirAccess::WRITABLE));
        let child = tree.entries.iter().find(|e| e.name == "readonly").unwrap();
        // Root user bypasses 0o555 checks, so only assert read-only when running unprivileged.
        if std::env::var("USER").as_deref() != Ok("root") {
            assert_eq!(child.access, Some(DirAccess::default()));
        }
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn folders_the_system_needs_are_kept() {
        let refused = |p: &str| check_expendable(Path::new(p)).is_err();
        let windows = std::env::var("SystemRoot").unwrap();
        let home = dirs::home_dir().unwrap();
        assert!(refused(&windows) && refused(&windows.to_uppercase()));
        assert!(refused(home.to_str().unwrap()) && refused(home.parent().unwrap().to_str().unwrap()));
        assert!(!refused(home.join("Desktop").join("x").to_str().unwrap()));
        assert!(!refused(&format!("{windows}.old")));
    }

    #[test]
    fn listing_stops_in_the_middle_of_one_big_folder() {
        let dir = std::env::temp_dir().join(format!("ggyc-flat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for i in 0..200 {
            std::fs::write(dir.join(format!("{i}.txt")), b"x").unwrap();
        }
        // 问到第 n 次时取消
        let listed = |n: u32| {
            let asked = std::cell::Cell::new(0);
            walk_until(&dir, &|| { asked.set(asked.get() + 1); asked.get() > n }).unwrap().entries.len()
        };
        assert_eq!(listed(u32::MAX), 200);
        assert_eq!(listed(50), 0);
        assert!((1..150).contains(&listed(250)), "{}", listed(250));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parts_stay_hidden_until_they_get_their_final_name() {
        use std::os::windows::fs::MetadataExt;
        const HIDDEN: u32 = 2;
        let dir = std::env::temp_dir().join(format!("ggyc-hidden-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let hidden = |name: &str| std::fs::metadata(dir.join(name)).unwrap().file_attributes() & HIDDEN != 0;
        let offer = FileInfo { size: 3, mtime: 1_700_000_000_000, exec: false };
        let target = |rel: &str, policy| Target {
            dir: dir.to_str().unwrap().into(),
            rel: rel.into(),
            part: "0011".into(),
            policy,
            resumed: false,
        };
        let receive = |rel: &str, policy| match prepare(&target(rel, policy), offer, &AtomicBool::new(false)).unwrap() {
            Ready::Receive(mut partial) => {
                partial.restart().unwrap();
                std::io::Write::write_all(&mut partial.file, b"new").unwrap();
                partial
            }
            Ready::Complete { .. } => unreachable!(),
        };

        // 收完时冒出同名文件，要等用户决定
        let partial = receive("a.txt", Policy::Ask);
        std::fs::write(dir.join("a.txt"), "old").unwrap();
        assert_eq!(partial.publish(offer, Policy::Ask).unwrap_err().code, Code::Exists);
        assert!(hidden(".ggyc-0011.part"), "等待确认时露出来了");

        // 改名失败
        let partial = receive("b", Policy::Overwrite);
        std::fs::create_dir(dir.join("b")).unwrap();
        assert!(partial.publish(offer, Policy::Overwrite).is_err());
        assert!(hidden(".ggyc-0011.part"), "改名失败后露出来了");

        assert_eq!(receive("c", Policy::Ask).publish(offer, Policy::Ask).unwrap(), "c");
        assert!(!hidden("c"));
        std::fs::write(dir.join("d"), "old").unwrap();
        assert_eq!(receive("d", Policy::Overwrite).publish(offer, Policy::Overwrite).unwrap(), "d");
        assert!(!hidden("d"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
