//! 诊断日志：把打洞和串流过程里的关键步骤、每秒统计写进一个文本文件，出问题后把文件发回来排查。
//!
//! - 没有调用 [`init`] 时所有写入都是空操作（测试和库的其他使用方不受影响）。
//! - 每行开头是 UTC 时间（两台机器的日志可以直接按时间对照）和距离启动的秒数。
//! - 不记录按键内容、画面或声音数据，只记录数量、耗时和网络地址。
//! - 程序内部出错（panic）时记下代码位置，闪退后能从日志里查到原因。
//! - 公网 IP 只留前一半（`124.90.*.*`、`2408:8207::*`），能看出运营商和网段，认不出具体的人；
//!   内网地址和端口照记（排查打洞要用）。只影响写进文件的内容，界面上显示的地址不受影响。

use std::{
    fmt,
    fs::File,
    io::{self, Write},
    net::{Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// 日志保留这么多天，更久没写过的删掉。
pub const KEEP_DAYS: u64 = 7;
const KEEP_AGE: Duration = Duration::from_secs(KEEP_DAYS * 24 * 3600);
/// 整个日志目录最多占这么大，超出从最旧的删起。
const MAX_TOTAL_BYTES: u64 = 200 * 1024 * 1024;
/// 单个文件写到这么大就换一个新文件接着写（GUI 常驻托盘，一开好几天，不换的话一个文件会无限变大）。
const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// 运行中隔这么久清理一次。
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// 每个常驻进程每小时最多两份日志，其中最后 1 MiB 留给警告。
const HOURLY_BYTES: u64 = 2 * MAX_FILE_BYTES;
const WARN_RESERVE: u64 = 1024 * 1024;
const MAX_LINE_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct Budget {
    hour: u64,
    bytes: u64,
    /// 本小时已经写过“满了”的说明
    noted_info: bool,
    noted_warn: bool,
}

impl Budget {
    fn allow(&mut self, elapsed: Duration, level: Level, bytes: u64) -> bool {
        let hour = elapsed.as_secs() / 3600;
        if hour > self.hour {
            self.hour = hour;
            self.bytes = 0;
            self.noted_info = false;
            self.noted_warn = false;
        }
        let limit = if level == Level::Warn { HOURLY_BYTES } else { HOURLY_BYTES - WARN_RESERVE };
        if self.bytes.saturating_add(bytes) > limit {
            return false;
        }
        self.bytes += bytes;
        true
    }

    /// 某一级在本小时第一次写不下时返回要记的说明。
    fn note_full(&mut self, level: Level) -> Option<&'static str> {
        let (noted, note) = match level {
            Level::Info => (&mut self.noted_info, "log: hourly limit reached, only warnings are kept until the next hour"),
            Level::Warn => {
                // 已经说过什么都不写了，不能再说还留着警告
                self.noted_info = true;
                (&mut self.noted_warn, "log: hourly limit reached, nothing more is written until the next hour")
            }
        };
        (!std::mem::replace(noted, true)).then_some(note)
    }
}

struct Current {
    file: File,
    path: PathBuf,
    written: u64,
    budget: Budget,
}

struct Log {
    current: Mutex<Current>,
    started: Instant,
    dir: PathBuf,
    role: String,
}

static LOG: OnceLock<Log> = OnceLock::new();

thread_local! {
    /// 本线程正占着日志锁
    static IN_LOG: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl Log {
    /// 占住日志锁执行 `f`，别的线程正在写就等它写完。本线程已经占着时不执行、返回 `None`：
    /// 写日志途中 panic 会从 panic 钩子里再写一条，再去等锁就永远等不到。
    fn with_current<R>(&self, f: impl FnOnce(&mut Current) -> R) -> Option<R> {
        struct Leave;
        impl Drop for Leave {
            fn drop(&mut self) {
                IN_LOG.set(false);
            }
        }
        if IN_LOG.replace(true) {
            return None;
        }
        let _leave = Leave;
        // 写日志途中 panic 过也继续写，最多有一行不完整
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        Some(f(&mut current))
    }
}

/// (年, 月, 日, 时, 分, 秒, 毫秒)，UTC。
fn utc_now() -> (i64, u32, u32, u32, u32, u32, u32) {
    utc_parts(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default())
}

fn utc_parts(since: Duration) -> (i64, u32, u32, u32, u32, u32, u32) {
    let secs = since.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400) as u32);
    // 公历换算（Howard Hinnant 的 civil_from_days）
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, rem / 3600, rem % 3600 / 60, rem % 60, since.subsec_millis())
}

/// 开始写日志：在 `dir` 下新建 `<role>-<日期>-<时间>.log`，返回文件路径。重复调用只有第一次生效。
pub fn init(dir: &Path, role: &str) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let (path, file) = create_file(dir, role)?;
    let log = Log {
        current: Mutex::new(Current { file, path: path.clone(), written: 0, budget: Budget::default() }),
        started: Instant::now(),
        dir: dir.to_path_buf(),
        role: role.to_string(),
    };
    if LOG.set(log).is_err() {
        let _ = std::fs::remove_file(&path);
        return Err(io::Error::other("log already initialized"));
    }
    log_panics();
    prune(dir, &path, SystemTime::now());
    // 常驻进程定时清理；短命令（connect、probe 等）进程退出时这个线程跟着结束
    let _ = std::thread::Builder::new().name("ggyc-log-prune".into()).spawn(|| loop {
        std::thread::sleep(PRUNE_EVERY);
        if let Some(log) = LOG.get() {
            prune_unlocked(log, |dir, keep| prune(dir, keep, SystemTime::now()));
        }
    });
    Ok(path)
}

/// 清理时不占日志锁：磁盘慢时列目录、删文件要很久，别的线程不能等着。
fn prune_unlocked(log: &Log, prune: impl FnOnce(&Path, &Path)) {
    if let Some(keep) = log.with_current(|current| current.path.clone()) {
        prune(&log.dir, &keep);
    }
}

fn log_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let line = panic_line(
            info.payload().downcast_ref::<&'static str>().copied(),
            info.location().map(|at| format!("{}:{}", at.file(), at.line())),
            thread.name(),
        );
        write_at(Level::Warn, format_args!("{line}"));
        previous(info);
    }));
}

/// 只记写死在代码里的说明。运行时拼出来的说明可能带有用户内容，不写进日志。
fn panic_line(fixed_message: Option<&str>, location: Option<String>, thread: Option<&str>) -> String {
    format!(
        "panic: at {} thread={} {}",
        location.as_deref().unwrap_or("?"),
        thread.unwrap_or("?"),
        fixed_message.unwrap_or("(formatted message omitted)"),
    )
}

fn create_file(dir: &Path, role: &str) -> io::Result<(PathBuf, File)> {
    let (y, mo, d, h, mi, s, _) = utc_now();
    let stem = format!("{role}-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}Z");
    create_unique(dir, &stem)
}

fn create_unique(dir: &Path, stem: &str) -> io::Result<(PathBuf, File)> {
    for n in 0..10_000 {
        let name = if n == 0 { format!("{stem}.log") } else { format!("{stem}-{n}.log") };
        let path = dir.join(name);
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // 禁止另一进程轮换时删掉当前仍在写的文件，允许诊断工具读取。
            options.share_mode(1);
        }
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "too many log file collisions"))
}

/// 当前日志文件的路径；还没开始写日志时为 None。
pub fn current_path() -> Option<PathBuf> {
    LOG.get().and_then(|log| log.with_current(|c| c.path.clone()))
}

/// 目录里的日志现在占多少字节，和 [`prune`] 一样只看 `.log`。没有权限读取时报错。
pub fn dir_size(dir: &Path) -> io::Result<u64> {
    let logs = std::fs::read_dir(dir)?.flatten().filter(|e| is_log(&e.path()));
    Ok(logs.filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum())
}

fn is_log(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "log")
}

/// 清理日志目录：超过 [`KEEP_DAYS`] 天没写过的删掉，再从最旧的删起，直到总共不超过 [`MAX_TOTAL_BYTES`]。
/// 正在写的文件 `keep` 不删。
fn prune(dir: &Path, keep: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<(PathBuf, u64, SystemTime)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !is_log(&path) || path == keep {
                return None;
            }
            let meta = e.metadata().ok()?;
            Some((path, meta.len(), meta.modified().unwrap_or(UNIX_EPOCH)))
        })
        .collect();
    for path in pick_for_removal(&mut logs, now, std::fs::metadata(keep).map_or(0, |m| m.len())) {
        let _ = std::fs::remove_file(path);
    }
}

/// 从 (路径, 大小, 最后写入时间) 里挑出要删的；`kept_bytes` 是正在写的文件的大小。
fn pick_for_removal(logs: &mut Vec<(PathBuf, u64, SystemTime)>, now: SystemTime, kept_bytes: u64) -> Vec<PathBuf> {
    // 新的在前
    logs.sort_by_key(|log| std::cmp::Reverse(log.2));
    let mut remove = Vec::new();
    let mut total = kept_bytes;
    for (path, len, modified) in logs.drain(..) {
        let old = now.duration_since(modified).is_ok_and(|age| age > KEEP_AGE);
        if old || total.saturating_add(len) > MAX_TOTAL_BYTES {
            remove.push(path);
        } else {
            total += len;
        }
    }
    remove
}

pub fn enabled() -> bool {
    LOG.get().is_some()
}

/// 日志级别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Self::Info => "INFO",
            Self::Warn => "WARN",
        }
    }
}

/// 模块名这一栏的宽度。
const TAG_WIDTH: usize = 14;

/// 消息开头的 `模块: ` 拆出来单独成一栏；不是这种开头的，模块栏写 `-`。
fn split_tag(msg: &str) -> (&str, &str) {
    if let Some((tag, rest)) = msg.split_once(": ")
        && !tag.is_empty()
        && tag.len() <= 24
        && tag.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return (tag, rest);
    }
    ("-", msg)
}

/// 排一行：`2026-12-09T01:21:08.342Z   +12.345s INFO  tunnel         message`。
/// 消息有多行时，后面的行缩进到消息那一栏，方便对齐阅读。
fn format_line(date: (i64, u32, u32, u32, u32, u32, u32), elapsed: f64, level: Level, msg: &str) -> String {
    let (y, mo, d, h, mi, s, ms) = date;
    let (tag, body) = split_tag(msg);
    let prefix = format!(
        "{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{ms:03}Z {elapsed:>10.3}s {:<5} {tag:<TAG_WIDTH$} ",
        level.as_str()
    );
    let indent = " ".repeat(prefix.chars().count());
    let mut out = String::with_capacity(prefix.len() + body.len() + 1);
    for (i, line) in body.lines().enumerate() {
        out.push_str(if i == 0 { &prefix } else { &indent });
        out.push_str(line.trim_start_matches([' ']).trim_end());
        out.push('\n');
        if out.len() > MAX_LINE_BYTES {
            out.truncate(out.floor_char_boundary(MAX_LINE_BYTES - 4));
            out.push_str("…\n");
            break;
        }
    }
    if body.is_empty() {
        out.push_str(prefix.trim_end());
        out.push('\n');
    }
    out
}

/// 公网 IPv4：不是内网、本机、链路本地、运营商级 NAT（100.64/10）、组播、广播这些只在局部有意义的地址。
fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let shared = a == 100 && (64..128).contains(&b);
    !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified()
        || ip.is_broadcast() || ip.is_multicast() || shared)
}

/// 公网 IPv6：全局单播（2000::/3），不含文档示例段以外的特殊地址。映射的 IPv4 按 IPv4 判断。
fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    ip.segments()[0] & 0xe000 == 0x2000
}

/// 一段候选文本（只含十六进制字符、`.` 和 `:`）如果是公网地址，返回打码后的写法；端口照留。
fn mask_token(token: &str) -> Option<String> {
    if let Ok(ip) = token.parse::<Ipv4Addr>() {
        let [a, b, ..] = ip.octets();
        return is_public_v4(ip).then(|| format!("{a}.{b}.*.*"));
    }
    if let Some((host, port)) = token.rsplit_once(':')
        && !port.is_empty() && port.bytes().all(|c| c.is_ascii_digit())
        && let Some(masked) = host.parse::<Ipv4Addr>().ok().and_then(|_| mask_token(host))
    {
        return Some(format!("{masked}:{port}"));
    }
    if token.contains("::") || token.bytes().filter(|&c| c == b':').count() >= 7 {
        let ip = token.parse::<Ipv6Addr>().ok()?;
        if !is_public_v6(ip) {
            return None;
        }
        if let Some(v4) = ip.to_ipv4_mapped() {
            let [a, b, ..] = v4.octets();
            return Some(format!("::ffff:{a}.{b}.*.*"));
        }
        let s = ip.segments();
        return Some(format!("{:x}:{:x}::*", s[0], s[1]));
    }
    None
}

/// 把一行里的公网 IP 打码，其余原样保留。
fn mask_public_ips(msg: &str) -> std::borrow::Cow<'_, str> {
    let candidate = |c: char| c.is_ascii_hexdigit() || c == '.' || c == ':';
    let mut out = String::new();
    let mut last = 0;
    let mut rest = msg.char_indices().peekable();
    while let Some((start, c)) = rest.next() {
        if !candidate(c) {
            continue;
        }
        // 前面紧挨着字母数字的不算（比如 `v1.2.3.4`、标识符里的十六进制片段）
        let glued = c.is_ascii_hexdigit()
            && msg[..start].chars().next_back().is_some_and(|p| p.is_alphanumeric() || p == '_');
        let mut end = start + c.len_utf8();
        while let Some(&(i, c)) = rest.peek() {
            if !candidate(c) {
                break;
            }
            end = i + c.len_utf8();
            rest.next();
        }
        if glued || msg[end..].chars().next().is_some_and(|n| n.is_alphanumeric() || n == '_') {
            continue;
        }
        // 句末的点、前后多出的冒号（`ip:1.2.3.4`、`1.2.3.4.`、`1.2.3.4:`）不属于地址；
        // 但 `::ffff:1.2.3.4`、`2408::` 这类 IPv6 本身就以冒号开头或结尾，先按原样试
        let run = msg[start..end].trim_end_matches('.');
        let inner = run.trim_start_matches([':', '.']).trim_end_matches(':');
        let found = [run, inner].into_iter().find_map(|body| mask_token(body).map(|m| (body, m)));
        if let Some((body, masked)) = found {
            let from = start + (body.as_ptr() as usize - msg[start..].as_ptr() as usize);
            out.push_str(&msg[last..from]);
            out.push_str(&masked);
            last = from + body.len();
        }
    }
    if last == 0 {
        return std::borrow::Cow::Borrowed(msg);
    }
    out.push_str(&msg[last..]);
    std::borrow::Cow::Owned(out)
}

/// 写一条（可以是多行）。一般用 [`log!`] / [`warn!`] 宏。
pub fn write_at(level: Level, args: fmt::Arguments<'_>) {
    let Some(log) = LOG.get() else { return };
    let raw = args.to_string();
    let line = format_line(utc_now(), log.started.elapsed().as_secs_f64(), level, &mask_public_ips(&raw));
    append_line(log, level, &line);
}

fn append_line(log: &Log, level: Level, line: &str) {
    if log.with_current(|cur| append_to(log, cur, level, line)) == Some(true) {
        prune_unlocked(log, |dir, keep| prune(dir, keep, SystemTime::now()));
    }
}

/// 返回是否换了新文件。
fn append_to(log: &Log, cur: &mut Current, level: Level, line: &str) -> bool {
    let len = line.len() as u64;
    if !cur.budget.allow(log.started.elapsed(), level, len) {
        // 说明这一行不占额度，每小时每级只写一次
        if let Some(note) = cur.budget.note_full(level) {
            let note = format_line(utc_now(), log.started.elapsed().as_secs_f64(), Level::Warn, note);
            if cur.file.write_all(note.as_bytes()).is_ok() {
                cur.written += note.len() as u64;
            }
        }
        return false;
    }
    let rotate = cur.written.saturating_add(len) > MAX_FILE_BYTES;
    if rotate {
        let Ok((path, file)) = create_file(&log.dir, &log.role) else { return false };
        cur.file = file;
        cur.path = path;
        cur.written = 0;
    }
    if cur.file.write_all(line.as_bytes()).is_ok() {
        cur.written += len;
    }
    rotate
}

/// 只写进日志文件（INFO）。
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        if $crate::enabled() {
            $crate::write_at($crate::Level::Info, format_args!($($arg)*));
        }
    };
}

/// 打印到标准错误，同时写进日志文件（WARN）。
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => {{
        eprintln!($($arg)*);
        if $crate::enabled() {
            $crate::write_at($crate::Level::Warn, format_args!($($arg)*));
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: (i64, u32, u32, u32, u32, u32, u32) = (2026, 12, 9, 1, 21, 8, 342);

    #[test]
    fn line_has_timestamp_level_and_tag_columns() {
        let line = format_line(AT, 12.3456, Level::Warn, "tunnel: round 1 failed");
        assert_eq!(line, "2026-12-09T01:21:08.342Z     12.346s WARN  tunnel         round 1 failed\n");
    }

    #[test]
    fn untagged_message_gets_dash_and_continuation_lines_align() {
        let line = format_line(AT, 0.0, Level::Info, "first\n  second");
        let mut lines = line.lines();
        let first = lines.next().unwrap();
        let second = lines.next().unwrap();
        assert!(first.ends_with(" -              first"), "{first:?}");
        let col = first.len() - "first".len();
        assert_eq!(second, format!("{}second", " ".repeat(col)));
    }

    #[test]
    fn non_ascii_or_long_prefix_is_not_a_tag() {
        assert_eq!(split_tag("Error: x").0, "-");
        assert_eq!(split_tag("win-client: x"), ("win-client", "x"));
        assert_eq!(split_tag("a: b: c"), ("a", "b: c"));
    }

    #[test]
    fn prune_keeps_a_week_of_files_within_the_size_limit() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000 * 24 * 3600);
        let day = Duration::from_secs(24 * 3600);
        let entry = |name: &str, len: u64, age: Duration| (PathBuf::from(name), len, now - age);
        // 太旧的删
        let mut logs = vec![entry("fresh.log", 10, day), entry("edge.log", 10, day * 7), entry("stale.log", 10, day * 7 + PRUNE_EVERY)];
        assert_eq!(pick_for_removal(&mut logs, now, 0), vec![PathBuf::from("stale.log")]);
        // 一周内的不管有多少个都留着
        let mut logs: Vec<_> = (0..500).map(|i| entry(&format!("{i}.log"), 1, Duration::from_secs(i))).collect();
        assert!(pick_for_removal(&mut logs, now, 0).is_empty());
        // 超过总大小：从旧的删起
        let big = MAX_TOTAL_BYTES / 3;
        let mut logs = vec![entry("a.log", big, day), entry("b.log", big, day * 2), entry("c.log", big, day * 3)];
        assert_eq!(pick_for_removal(&mut logs, now, big), vec![PathBuf::from("c.log")]);
    }

    #[test]
    fn public_ips_are_masked_private_ones_and_ports_kept() {
        let m = |s: &str| mask_public_ips(s).into_owned();
        assert_eq!(
            m("start local_port=51395 public=124.90.12.34 stun_ports=[10707] lan=[172.17.0.5, 192.168.1.20]"),
            "start local_port=51395 public=124.90.*.* stun_ports=[10707] lan=[172.17.0.5, 192.168.1.20]"
        );
        assert_eq!(m("peer 8.8.4.4:40123 via 10.0.0.2:5000."), "peer 8.8.*.*:40123 via 10.0.0.2:5000.");
        assert_eq!(m("connected to 1.2.3.4."), "connected to 1.2.*.*.");
        assert_eq!(m("addr [2408:8207:1234:5678::1]:443"), "addr [2408:8207::*]:443");
        assert_eq!(m("ip:203.0.113.9"), "ip:203.0.*.*");
        assert_eq!(m("mapped ::ffff:9.9.9.9"), "mapped ::ffff:9.9.*.*");
        // 不是公网地址的照留
        for keep in ["fe80::1%12", "::1", "127.0.0.1:80", "100.64.1.2", "fd00::5", "0.0.0.0:0", "255.255.255.255"] {
            assert_eq!(m(keep), keep);
        }
        // 不是地址的照留：时间、版本号、标识符里的片段、哈希
        for keep in ["12:51:20.538", "GStreamer 1.28.7", "v1.2.3.4", "id=ab12cd34ef", "std::io::Error", "deadbeef:cafe"] {
            assert_eq!(m(keep), keep);
        }
        assert!(matches!(mask_public_ips("nothing here"), std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn date_conversion_matches_known_values() {
        assert_eq!(utc_parts(Duration::ZERO), (1970, 1, 1, 0, 0, 0, 0));
        assert_eq!(utc_parts(Duration::from_secs(20_000 * 86400)), (2024, 10, 4, 0, 0, 0, 0));
        assert_eq!(utc_parts(Duration::from_millis(951_868_799_999)), (2000, 2, 29, 23, 59, 59, 999));
    }

    #[test]
    fn panic_is_logged_without_runtime_text() {
        let dir = std::env::temp_dir().join(format!("ggyc-diag-panic-{}", std::process::id()));
        let path = init(&dir, "panic").unwrap();
        let secret = "用户内容";
        let _ = std::thread::Builder::new().name("worker".into()).spawn(move || panic!("bad {secret}")).unwrap().join();
        let _ = std::thread::spawn(|| panic!("fixed text")).join();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("thread=worker (formatted message omitted)"), "{text}");
        assert!(text.contains("lib.rs:") && text.contains("fixed text"), "{text}");
        assert!(!text.contains(secret), "{text}");
    }

    #[test]
    fn log_budget_survives_rotation_and_reserves_warnings() {
        let mut budget = Budget::default();
        assert!(budget.allow(Duration::ZERO, Level::Info, HOURLY_BYTES - WARN_RESERVE));
        assert!(!budget.allow(Duration::ZERO, Level::Info, 1));
        assert!(budget.allow(Duration::ZERO, Level::Warn, WARN_RESERVE));
        assert!(!budget.allow(Duration::from_secs(3599), Level::Warn, 1));
        assert!(budget.allow(Duration::from_secs(3600), Level::Info, 1));
    }

    #[test]
    fn multiline_records_are_bounded_at_utf8_boundaries() {
        let line = format_line(AT, 0.0, Level::Warn, &"测试\n".repeat(5000));
        assert!(line.len() <= MAX_LINE_BYTES);
        assert!(line.ends_with("…\n"));
    }

    #[test]
    fn exclusive_creation_and_rotation_keep_existing_content_and_prune_immediately() {
        let dir = std::env::temp_dir().join(format!("ggyc-log-{}-{}", std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir(&dir).unwrap();
        let old = dir.join("first.log");
        std::fs::write(&old, b"keep").unwrap();
        let (path, file) = create_unique(&dir, "first").unwrap();
        assert_eq!(path, dir.join("first-1.log"));
        assert_eq!(std::fs::read(old).unwrap(), b"keep");
        let stale = dir.join("stale.log");
        std::fs::write(&stale, b"x").unwrap();
        File::options().write(true).open(&stale).unwrap().set_modified(SystemTime::now() - KEEP_AGE - PRUNE_EVERY).unwrap();
        let log = Log {
            dir: dir.clone(), role: "test".to_owned(), started: Instant::now(),
            current: Mutex::new(Current { file, path, written: MAX_FILE_BYTES, budget: Budget::default() }),
        };
        append_line(&log, Level::Info, "next");
        assert_eq!(std::fs::read(&log.current.lock().unwrap().path).unwrap(), b"next");
        assert!(!stale.exists() && dir.join("first.log").exists());
        std::fs::write(dir.join("packed.zip"), b"not a log").unwrap();
        assert_eq!(dir_size(&dir).unwrap(), 8, "keep + next");
        drop(log);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn test_log(name: &str) -> (Log, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ggyc-diag-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, file) = create_unique(&dir, name).unwrap();
        let log = Log {
            dir, role: "test".to_owned(), started: Instant::now(),
            current: Mutex::new(Current { file, path: path.clone(), written: 0, budget: Budget::default() }),
        };
        (log, path)
    }

    #[test]
    fn pruning_does_not_hold_the_log_lock() {
        let (log, path) = test_log("prune");
        std::thread::scope(|s| {
            prune_unlocked(&log, |dir, keep| {
                assert_eq!((dir, keep), (log.dir.as_path(), path.as_path()));
                let (done, wait) = std::sync::mpsc::channel();
                let log = &log;
                s.spawn(move || {
                    append_line(log, Level::Warn, "while pruning;");
                    let _ = done.send(());
                });
                assert!(wait.recv_timeout(Duration::from_secs(2)).is_ok(), "清理时别的线程写不进日志");
            });
        });
        assert_eq!(std::fs::read(&path).unwrap(), b"while pruning;");
        let dir = log.dir.clone();
        drop(log);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_full_hour_is_noted_once_per_level() {
        let (log, path) = test_log("full");
        log.current.lock().unwrap().budget.bytes = HOURLY_BYTES - WARN_RESERVE;
        for _ in 0..3 {
            append_line(&log, Level::Info, "dropped info\n");
        }
        append_line(&log, Level::Warn, "kept warn\n");
        log.current.lock().unwrap().budget.bytes = HOURLY_BYTES;
        for _ in 0..3 {
            append_line(&log, Level::Warn, "dropped warn\n");
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].contains("WARN") && lines[0].contains("only warnings"), "{text}");
        assert_eq!(lines[1], "kept warn");
        assert!(lines[2].contains("WARN") && lines[2].contains("nothing more"), "{text}");
        // 警告先写不下的话，之后不再说“只留警告”
        let mut budget = Budget::default();
        assert!(budget.note_full(Level::Warn).is_some_and(|note| note.contains("nothing more")));
        assert_eq!(budget.note_full(Level::Info), None);
        let dir = log.dir.clone();
        drop(log);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lines_are_kept_while_another_thread_writes_and_after_a_panic_in_the_log() {
        let dir = std::env::temp_dir().join(format!("ggyc-log-busy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (path, file) = create_unique(&dir, "busy").unwrap();
        let log = Log {
            dir: dir.clone(), role: "test".to_owned(), started: Instant::now(),
            current: Mutex::new(Current { file, path: path.clone(), written: 0, budget: Budget::default() }),
        };
        std::thread::scope(|s| {
            let (held, wait) = std::sync::mpsc::channel();
            let log = &log;
            s.spawn(move || log.with_current(|_| {
                held.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(100));
            }));
            wait.recv().unwrap();
            append_line(log, Level::Warn, "other;");
        });
        // 占着锁时 panic：钩子里那一条跳过、不卡死，之后还能继续写
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            log.with_current(|_| {
                append_line(&log, Level::Warn, "nested;");
                std::panic::resume_unwind(Box::new(()));
            });
        }));
        assert!(crashed.is_err() && log.current.is_poisoned());
        append_line(&log, Level::Warn, "after;");
        assert_eq!(std::fs::read(&path).unwrap(), b"other;after;");
        drop(log);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
