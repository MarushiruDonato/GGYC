//! macOS 被控端光标监视：位置走线程安全的 CoreGraphics，形状在主队列异步读取并去重。
//! 没有运行 AppKit 主队列（例如命令行 `ggyc host`）时返回 `None`，保留画面内光标。

use std::{
    ffi::{c_int, c_void},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use stream_host::{CursorPositionSender, CursorUpdate};
use stream_proto::CursorShape;
use tokio::sync::mpsc;

use super::{displays, map_cursor_point};

const POLL_INTERVAL: Duration = Duration::from_millis(16);

type ShapeCallback = unsafe extern "C" fn(*mut c_void, *const u8, usize, c_int, c_int, c_int, c_int, c_int);

unsafe extern "C" {
    fn gg_cursor_position(x: *mut f64, y: *mut f64, visible: *mut c_int) -> c_int;
    fn gg_cursor_main_alive(timeout_ms: c_int) -> c_int;
    fn gg_cursor_request_shape(cb: ShapeCallback, ctx: *mut c_void);
}

struct ShapeState {
    tx: mpsc::Sender<CursorUpdate>,
    alive: Arc<AtomicBool>,
    in_flight: AtomicBool,
    last_hash: std::sync::Mutex<Option<u64>>,
}

fn shape_hash(w: u16, h: u16, hot_x: u16, hot_y: u16, scale_percent: u16, rgba: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    (w, h, hot_x, hot_y, scale_percent, rgba).hash(&mut hasher);
    hasher.finish()
}

unsafe extern "C" fn on_shape(
    ctx: *mut c_void,
    rgba: *const u8,
    len: usize,
    w: c_int,
    h: c_int,
    hot_x: c_int,
    hot_y: c_int,
    scale_pct: c_int,
) {
    let state = unsafe { Arc::from_raw(ctx.cast::<ShapeState>()) };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !state.alive.load(Ordering::Acquire) || rgba.is_null() || w <= 0 || h <= 0 || len == 0 {
            return;
        }
        let pixels = unsafe { std::slice::from_raw_parts(rgba, len) };
        let (w, h) = (w as u16, h as u16);
        let (hot_x, hot_y) = (hot_x.clamp(0, w as i32 - 1) as u16, hot_y.clamp(0, h as i32 - 1) as u16);
        let scale_percent = scale_pct.clamp(25, 1600) as u16;
        let hash = shape_hash(w, h, hot_x, hot_y, scale_percent, pixels);
        let mut last = state.last_hash.lock().unwrap_or_else(|e| e.into_inner());
        if *last == Some(hash) {
            return;
        }
        let shape = CursorShape {
            width: w,
            height: h,
            hot_x,
            hot_y,
            scale_percent,
            rgba: pixels.to_vec(),
            system: None,
        };
        if shape.is_valid() {
            // 通道满时不记，下一轮再发
            if state.tx.try_send(CursorUpdate::Shape(shape)).is_ok() {
                *last = Some(hash);
            }
        }
    }));
    state.in_flight.store(false, Ordering::Release);
}

pub(super) struct CursorWatch {
    alive: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for CursorWatch {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(super) fn watch_cursor(
    tx: mpsc::Sender<CursorUpdate>,
    position: Option<CursorPositionSender>,
) -> Option<CursorWatch> {
    if unsafe { gg_cursor_main_alive(100) } == 0 {
        return None;
    }
    let alive = Arc::new(AtomicBool::new(true));
    let thread_alive = alive.clone();
    let state = Arc::new(ShapeState {
        tx: tx.clone(),
        alive: alive.clone(),
        in_flight: AtomicBool::new(false),
        last_hash: std::sync::Mutex::new(None),
    });
    let thread = std::thread::Builder::new()
        .name("ggyc-mac-cursor".into())
        .spawn(move || {
            let mut last_visible: Option<bool> = None;
            let mut last_pos: Option<Option<(i32, i32)>> = None;
            while thread_alive.load(Ordering::Acquire) {
                let (mut x, mut y, mut visible) = (0.0f64, 0.0f64, 1 as c_int);
                if unsafe { gg_cursor_position(&mut x, &mut y, &mut visible) } != 0 {
                    let vis = visible != 0;
                    if last_visible != Some(vis) && tx.try_send(CursorUpdate::Visible(vis)).is_ok() {
                        last_visible = Some(vis);
                    }
                    if let Some(pos_tx) = &position {
                        let mapped = map_cursor_point(&displays(), x, y);
                        if last_pos != Some(mapped) {
                            last_pos = Some(mapped);
                            pos_tx.send_replace(mapped);
                        }
                    }
                }
                if state
                    .in_flight
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let ptr = Arc::into_raw(state.clone());
                    unsafe { gg_cursor_request_shape(on_shape, ptr.cast_mut().cast()) };
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        })
        .ok()?;
    Some(CursorWatch { alive, thread: Some(thread) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shape_dropped_by_a_full_channel_is_sent_again() {
        let (tx, mut rx) = mpsc::channel(1);
        let state = Arc::new(ShapeState {
            tx,
            alive: Arc::new(AtomicBool::new(true)),
            in_flight: AtomicBool::new(true),
            last_hash: std::sync::Mutex::new(None),
        });
        let poll = |pixel: u8| {
            let rgba = [pixel; 16];
            let ctx = Arc::into_raw(state.clone()).cast_mut().cast();
            unsafe { on_shape(ctx, rgba.as_ptr(), rgba.len(), 2, 2, 0, 0, 100) };
        };
        let mut received = || match rx.try_recv() {
            Ok(CursorUpdate::Shape(s)) => Some(s.rgba[0]),
            _ => None,
        };
        poll(1);
        poll(2);
        assert_eq!(received(), Some(1));
        poll(2);
        assert_eq!(received(), Some(2));
        poll(2);
        assert_eq!(received(), None);
    }

    #[test]
    fn shape_hash_tracks_pixels_and_hotspot() {
        let a = shape_hash(2, 2, 0, 0, 100, &[0; 16]);
        let b = shape_hash(2, 2, 1, 0, 100, &[0; 16]);
        let c = shape_hash(2, 2, 0, 0, 100, &[1; 16]);
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(a, shape_hash(2, 2, 0, 0, 100, &[0; 16]));
    }
}
