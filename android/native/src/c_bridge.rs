//! iOS 用的 C 接口，头文件在 `ios/GGYC/Native/ggyc.h`，约定和 JNI 那套一致：
//! 低频命令走 JSON，媒体包拷进调用方的缓冲区，不从 Tokio 线程反调界面。
use crate::{Core, entry::{CORE, core, input}};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString, c_char},
    ptr,
    time::Duration,
};

fn reply(run: impl FnOnce() -> Result<Value>) -> *mut c_char {
    let value = run().unwrap_or_else(|error| json!({"error": format!("{error:#}")}));
    // serde_json 会转义控制字符，输出里不会有 NUL
    CString::new(value.to_string()).unwrap_or_default().into_raw()
}

/// # Safety
/// `raw` 是调用期间有效、以 NUL 结尾的字符串。
unsafe fn text<'a>(raw: *const c_char) -> Result<&'a str> {
    anyhow::ensure!(!raw.is_null(), "参数为空");
    // SAFETY: 由调用方保证。
    unsafe { CStr::from_ptr(raw) }.to_str().context("参数不是 UTF-8")
}

/// 打开身份目录并返回本机信息，重复调用只返回信息。`logs` 不为空时把诊断日志写进这个目录。
/// 返回值都要用 [`ggyc_free`] 释放。
///
/// # Safety
/// `path` 是调用期间有效、以 NUL 结尾的字符串，`logs` 同样如此或者为空。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ggyc_init(path: *const c_char, logs: *const c_char) -> *mut c_char {
    static INIT: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    reply(|| {
        let _guard = INIT.lock();
        if CORE.get().is_none() {
            if !logs.is_null() {
                // 写不了日志不影响使用
                // SAFETY: 由调用方保证。
                let _ = diag::init(unsafe { text(logs) }?.as_ref(), "ios");
            }
            // SAFETY: 由调用方保证。
            let core = Core::open(unsafe { text(path) }?.into())?;
            let _ = CORE.set(core);
        }
        core()?.request(crate::Request::Info)
    })
}

/// # Safety
/// `request` 是调用期间有效、以 NUL 结尾的字符串。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ggyc_call(request: *const c_char) -> *mut c_char {
    // SAFETY: 由调用方保证。
    reply(|| core()?.request(serde_json::from_str(unsafe { text(request) }?)?))
}

/// 取任务的下一个事件，最多等 250 毫秒，没有事件时返回 `{}`。
#[unsafe(no_mangle)]
pub extern "C" fn ggyc_next(id: i64) -> *mut c_char {
    reply(|| {
        let job = core()?.jobs.lock().get(&id).cloned().context("任务已结束")?;
        Ok(job.events.next().unwrap_or_else(|| json!({})))
    })
}

/// # Safety
/// `raw` 是本文件返回的字符串，只能释放一次。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ggyc_free(raw: *mut c_char) {
    if !raw.is_null() {
        // SAFETY: 由调用方保证来自 `CString::into_raw`。
        drop(unsafe { CString::from_raw(raw) });
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn ggyc_input(id: i64, kind: i32, a: i32, b: i32) -> bool {
    let Some(event) = input(kind, a, b) else {
        return false;
    };
    CORE.get().and_then(|c| c.media(id)).is_some_and(|m| m.send(event))
}

#[unsafe(no_mangle)]
pub extern "C" fn ggyc_decoded(id: i64, frame: i64, capture_us: i64, elapsed_us: i64) {
    if let Some(media) = CORE.get().and_then(|c| c.media(id)) {
        media.decoded(frame as u32, capture_us as u64, elapsed_us.max(0) as u64)
    }
}

/// 取一个媒体包。返回字节数；0 为超时，-1 为会话已关闭，-2 为缓冲区太小（这一包已丢弃）。
///
/// # Safety
/// `buffer` 至少可写 `capacity` 字节，`meta` 至少可写 6 个 `i64`，调用期间没有别人访问。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ggyc_read(
    id: i64, audio: bool, buffer: *mut u8, capacity: usize, meta: *mut i64, timeout_ms: i32,
) -> i32 {
    let Some(media) = CORE.get().and_then(|c| c.media(id)) else {
        return -1;
    };
    if buffer.is_null() || meta.is_null() {
        return -1;
    }
    let Some(packet) = media.take(audio, Duration::from_millis(timeout_ms.clamp(0, 100) as u64)) else {
        return 0;
    };
    let len = packet.data.len();
    if len > capacity {
        return -2;
    }
    // SAFETY: 由调用方保证两块缓冲区可写；长度刚检查过，数据来自 Rust 自有的 Bytes，不会重叠。
    unsafe {
        ptr::copy_nonoverlapping(packet.meta.as_ptr(), meta, packet.meta.len());
        ptr::copy_nonoverlapping(packet.data.as_ptr(), buffer, len);
    }
    len as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(raw: *mut c_char) -> Value {
        // SAFETY: raw 刚由本文件返回，读完立即释放。
        unsafe {
            let value = serde_json::from_str(CStr::from_ptr(raw).to_str().unwrap()).unwrap();
            ggyc_free(raw);
            value
        }
    }

    #[test]
    fn errors_are_returned_as_json_and_closed_sessions_are_harmless() {
        let dir = tempfile::tempdir().unwrap();
        let path = CString::new(dir.path().join("id").to_str().unwrap()).unwrap();
        let call = |json: &str| {
            let raw = CString::new(json).unwrap();
            // SAFETY: raw 在调用期间有效。
            take(unsafe { ggyc_call(raw.as_ptr()) })
        };
        // SAFETY: 参数在调用期间有效；空指针由接口自己拦下。
        unsafe {
            let info = take(ggyc_init(path.as_ptr(), ptr::null()));
            assert!(info["id"].as_str().is_some_and(|id| id.len() == 64), "{info}");
            assert_eq!(info, take(ggyc_init(path.as_ptr(), ptr::null())));
            assert!(take(ggyc_call(ptr::null()))["error"].is_string());
            let mut meta = [0i64; 6];
            let mut data = [0u8; 8];
            assert_eq!(ggyc_read(99, false, data.as_mut_ptr(), 8, meta.as_mut_ptr(), 0), -1);
        }
        assert!(call("不是 JSON")["error"].is_string());
        assert_eq!(call(r#"{"op":"close","id":99}"#), json!({}));
        assert!(take(ggyc_next(99))["error"].is_string());
        assert!(!ggyc_input(99, 1, 0, 0));
        ggyc_decoded(99, 1, 1, 1);
    }
}
