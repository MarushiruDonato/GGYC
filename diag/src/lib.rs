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
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// 日志目录里最多保留这么多个文件，超出的删最旧的。
const KEEP_FILES: usize = 30;

struct Log {
    file: Mutex<File>,
    started: Instant,
    path: PathBuf,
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
    let (y, mo, d, h, mi, s, _) = utc_now();
    let path = dir.join(format!("{role}-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}Z.log"));
    let file = File::create(&path)?;
    if LOG.set(Log { file: Mutex::new(file), started: Instant::now(), path: path.clone() }).is_err() {
        let _ = std::fs::remove_file(&path);
        return Err(io::Error::other("log already initialized"));
    }
    prune(dir);
    Ok(path)
}

/// 当前日志文件的路径；还没开始写日志时为 None。
pub fn current_path() -> Option<PathBuf> {
    LOG.get().map(|l| l.path.clone())
}

fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut logs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "log"))
        .collect();
    // 文件名里的时间在最后，按"日期-时间"部分排序才不受角色前缀影响
    logs.sort_by_key(|p| {
        let name = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        name.split_once('-').map(|(_, rest)| rest.to_string()).unwrap_or(name)
    });
    let excess = logs.len().saturating_sub(KEEP_FILES);
    for old in logs.into_iter().take(excess) {
        let _ = std::fs::remove_file(old);
    }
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
    if let Ok(mut file) = log.file.lock() {
        let _ = file.write_all(line.as_bytes());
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
