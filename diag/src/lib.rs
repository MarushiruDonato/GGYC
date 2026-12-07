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
    if LOG.set(Log { file: Mutex::new(file), started: Instant::now() }).is_err() {
        let _ = std::fs::remove_file(&path);
        return Err(io::Error::other("日志已经初始化过"));
    }
    prune(dir);
    Ok(path)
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

/// 写一行。一般用 [`log!`] 宏。
pub fn write(args: fmt::Arguments<'_>) {
    let Some(log) = LOG.get() else { return };
    let (_, _, _, h, mi, s, ms) = utc_now();
    let elapsed = log.started.elapsed().as_secs_f64();
    let line = format!("{h:02}:{mi:02}:{s:02}.{ms:03}Z +{elapsed:9.3}s  {args}\n");
    if let Ok(mut file) = log.file.lock() {
        let _ = file.write_all(line.as_bytes());
    }
}

/// 只写进日志文件。
#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {
        if $crate::enabled() {
            $crate::write(format_args!($($arg)*));
        }
    };
}

/// 打印到标准错误，同时写进日志文件。
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => {{
        eprintln!($($arg)*);
        $crate::log!($($arg)*);
    }};
}

#[cfg(test)]
mod tests {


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
