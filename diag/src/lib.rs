//! 诊断日志：把打洞和串流过程里的关键步骤、每秒统计写进一个文本文件，出问题后把文件发回来排查。
//!
//! - 没有调用 [`init`] 时所有写入都是空操作（测试和库的其他使用方不受影响）。
//! - 每行开头是 UTC 时间（两台机器的日志可以直接按时间对照）和距离启动的秒数。
//! - 不记录按键内容、画面或声音数据，只记录数量、耗时和网络地址。

use std::{
    fmt,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// 日志目录里最多保留这么多个文件，超出的删最旧的。
const KEEP_FILES: usize = 30;
/// 超过这么久没写过的日志删掉。
const KEEP_AGE: Duration = Duration::from_secs(14 * 24 * 3600);
/// 整个日志目录最多占这么大，超出从最旧的删起。
const MAX_TOTAL_BYTES: u64 = 200 * 1024 * 1024;
/// 单个文件写到这么大就换一个新文件接着写（GUI 常驻托盘，一开好几天，不换的话一个文件会无限变大）。
const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// 运行中隔这么久清理一次。
const PRUNE_EVERY: Duration = Duration::from_secs(3600);

struct Current {
    file: File,
    path: PathBuf,
    written: u64,
}

struct Log {
    current: Mutex<Current>,
    started: Instant,
    dir: PathBuf,
    role: String,
}

static LOG: OnceLock<Log> = OnceLock::new();

/// (年, 月, 日, 时, 分, 秒, 毫秒)，UTC。
fn utc_now() -> (i64, u32, u32, u32, u32, u32, u32) {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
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
        current: Mutex::new(Current { file, path: path.clone(), written: 0 }),
        started: Instant::now(),
        dir: dir.to_path_buf(),
        role: role.to_string(),
    };
    if LOG.set(log).is_err() {
        let _ = std::fs::remove_file(&path);
        return Err(io::Error::other("log already initialized"));
    }
    prune(dir, &path, SystemTime::now());
    // 常驻进程定时清理；短命令（connect、probe 等）进程退出时这个线程跟着结束
    let _ = std::thread::Builder::new().name("ggyc-log-prune".into()).spawn(|| loop {
        std::thread::sleep(PRUNE_EVERY);
        if let Some(log) = LOG.get() {
            let current = log.current.lock().map(|c| c.path.clone()).unwrap_or_default();
            prune(&log.dir, &current, SystemTime::now());
        }
    });
    Ok(path)
}

fn create_file(dir: &Path, role: &str) -> io::Result<(PathBuf, File)> {
    let (y, mo, d, h, mi, s, _) = utc_now();
    let mut path = dir.join(format!("{role}-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}Z.log"));
    // 同一秒里换文件时（极少见）别覆盖刚写完的那个
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("{role}-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}Z-{n}.log"));
        n += 1;
    }
    let file = File::create(&path)?;
    Ok((path, file))
}

/// 当前日志文件的路径；还没开始写日志时为 None。
pub fn current_path() -> Option<PathBuf> {
    LOG.get().and_then(|l| l.current.lock().ok().map(|c| c.path.clone()))
}

/// 清理日志目录：超过 [`KEEP_AGE`] 没写过的删掉，再从最旧的删起，直到不超过 [`KEEP_FILES`] 个、
/// 总共不超过 [`MAX_TOTAL_BYTES`]。正在写的文件 `keep` 不删。
fn prune(dir: &Path, keep: &Path, now: SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<(PathBuf, u64, SystemTime)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.extension().is_none_or(|ext| ext != "log") || path == keep {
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

/// 从 (路径, 大小, 最后写入时间) 里挑出要删的；`kept_bytes` 是正在写的文件的大小（它占一个名额）。
fn pick_for_removal(logs: &mut Vec<(PathBuf, u64, SystemTime)>, now: SystemTime, kept_bytes: u64) -> Vec<PathBuf> {
    // 新的在前
    logs.sort_by_key(|log| std::cmp::Reverse(log.2));
    let mut remove = Vec::new();
    let (mut count, mut total) = (1usize, kept_bytes);
    for (path, len, modified) in logs.drain(..) {
        let old = now.duration_since(modified).is_ok_and(|age| age > KEEP_AGE);
        if old || count >= KEEP_FILES || total + len > MAX_TOTAL_BYTES {
            remove.push(path);
        } else {
            count += 1;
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
    }
    if body.is_empty() {
        out.push_str(prefix.trim_end());
        out.push('\n');
    }
    out
}

/// 写一条（可以是多行）。一般用 [`log!`] / [`warn!`] 宏。
pub fn write_at(level: Level, args: fmt::Arguments<'_>) {
    let Some(log) = LOG.get() else { return };
    let elapsed = log.started.elapsed().as_secs_f64();
    let line = format_line(utc_now(), elapsed, level, &args.to_string());
    let Ok(mut cur) = log.current.lock() else { return };
    if cur.written >= MAX_FILE_BYTES
        && let Ok((path, file)) = create_file(&log.dir, &log.role)
    {
        let _ = writeln!(cur.file, "(continued in {})", path.file_name().unwrap_or_default().to_string_lossy());
        *cur = Current { file, path, written: 0 };
    }
    if cur.file.write_all(line.as_bytes()).is_ok() {
        cur.written += line.len() as u64;
    }
}

/// 按普通级别写一条。
pub fn write(args: fmt::Arguments<'_>) {
    write_at(Level::Info, args);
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
    fn prune_keeps_recent_files_within_count_and_size() {
        let now = UNIX_EPOCH + Duration::from_secs(1_000 * 24 * 3600);
        let day = Duration::from_secs(24 * 3600);
        let entry = |name: &str, len: u64, age: Duration| (PathBuf::from(name), len, now - age);
        // 太旧的删
        let mut logs = vec![entry("fresh.log", 10, day), entry("stale.log", 10, day * 15)];
        assert_eq!(pick_for_removal(&mut logs, now, 0), vec![PathBuf::from("stale.log")]);
        // 超过个数：正在写的占一个名额，留最新的 KEEP_FILES - 1 个
        let mut logs: Vec<_> = (0..40).map(|i| entry(&format!("{i}.log"), 1, Duration::from_secs(i))).collect();
        let removed = pick_for_removal(&mut logs, now, 0);
        assert_eq!(removed.len(), 40 - (KEEP_FILES - 1));
        assert!(removed.contains(&PathBuf::from("39.log")) && !removed.contains(&PathBuf::from("0.log")));
        // 超过总大小：从旧的删起
        let big = MAX_TOTAL_BYTES / 3;
        let mut logs = vec![entry("a.log", big, day), entry("b.log", big, day * 2), entry("c.log", big, day * 3)];
        assert_eq!(pick_for_removal(&mut logs, now, big), vec![PathBuf::from("c.log")]);
    }

    #[test]
    fn date_conversion_matches_known_values() {
        // 只检查换算公式本身：1970-01-01 之后第 20_000 天是 2024-10-04
        let days = 20_000i64;
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        assert_eq!((year, month, day), (2024, 10, 4));
    }
}
