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

use super::{Display, displays, map_cursor_point};

const POLL_INTERVAL: Duration = Duration::from_millis(16);

type ShapeCallback = unsafe extern "C" fn(*mut c_void, *const u8, usize, c_int, c_int, c_int, c_int, c_int);

unsafe extern "C" {
    fn gg_cursor_position(x: *mut f64, y: *mut f64, visible: *mut c_int) -> c_int;
    fn gg_cursor_main_alive(timeout_ms: c_int) -> c_int;
    fn gg_cursor_request_shape(cb: ShapeCallback, ctx: *mut c_void);
    fn gg_cursor_display_generation() -> u32;
}

/// 控制端该不该画光标。
///
/// macOS 打字时会藏起光标，等鼠标移动再显示，但它不理会我们发的移动，点击或移到程序坞才恢复。
/// 所以系统藏着光标时，只要位置变了就让控制端画出来。
#[derive(Default)]
struct Shown {
    /// 系统藏起光标时它在哪里，`None` 表示系统正显示着
    hidden_at: Option<(f64, f64)>,
    moved: bool,
}

impl Shown {
    fn update(&mut self, visible: bool, pos: (f64, f64)) -> bool {
        if visible {
            *self = Self::default();
            return true;
        }
        self.moved |= *self.hidden_at.get_or_insert(pos) != pos;
        self.moved
    }
}

/// 显示器布局。枚举一次要逐个查询显示模式，只在布局变化时重做。
#[derive(Default)]
struct Layout {
    displays: Vec<Display>,
    generation: u32,
}

impl Layout {
    fn get(&mut self, generation: u32, enumerate: impl FnOnce() -> Vec<Display>) -> &[Display] {
        // 连上时屏幕可能还熄着，列表是空的
        if self.displays.is_empty() || generation != self.generation {
            self.generation = generation;
            self.displays = enumerate();
        }
        &self.displays
    }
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
            let mut shown = Shown::default();
            let mut last_pos: Option<Option<(i32, i32)>> = None;
            let mut layout = Layout::default();
            while thread_alive.load(Ordering::Acquire) {
                let (mut x, mut y, mut visible) = (0.0f64, 0.0f64, 1 as c_int);
                if unsafe { gg_cursor_position(&mut x, &mut y, &mut visible) } != 0 {
                    let vis = shown.update(visible != 0, (x, y));
                    if last_visible != Some(vis) && tx.try_send(CursorUpdate::Visible(vis)).is_ok() {
                        // 控制端看不到光标时，据此分清是这台 Mac 让它藏的还是控制端没画
                        if !vis || last_visible.is_some() {
                            diag::log!("mac-host: cursor shown={vis} system_visible={} at {x:.0},{y:.0}", visible != 0);
                        }
                        last_visible = Some(vis);
                    }
                    if let Some(pos_tx) = &position {
                        let generation = unsafe { gg_cursor_display_generation() };
                        let mapped = map_cursor_point(layout.get(generation, displays), x, y);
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
    fn a_hidden_cursor_comes_back_when_the_mouse_moves() {
        let mut shown = Shown::default();
        assert!(shown.update(true, (5.0, 5.0)));
        assert!(!shown.update(false, (5.0, 5.0)));
        assert!(!shown.update(false, (5.0, 5.0)));
        assert!(shown.update(false, (6.0, 5.0)));
        // 移回原处、系统恢复显示都不该再闪一下
        assert!(shown.update(false, (5.0, 5.0)));
        assert!(shown.update(true, (5.0, 5.0)));
        // 再打字又藏起来
        assert!(!shown.update(false, (5.0, 5.0)));
        // 连上时已经藏着
        let mut shown = Shown::default();
        assert!(!shown.update(false, (5.0, 5.0)));
        assert!(shown.update(false, (6.0, 5.0)));
    }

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
    fn displays_are_enumerated_only_when_the_layout_changes() {
        let mut layout = Layout::default();
        let mut calls = 0;
        let mut get = |generation, count: usize| {
            layout
                .get(generation, || {
                    calls += 1;
                    vec![Display::default(); count]
                })
                .len()
        };
        // 连上时屏幕可能还熄着，拿到东西之前要一直查
        assert_eq!(get(0, 0), 0);
        assert_eq!(get(0, 1), 1);
        for _ in 0..100 {
            assert_eq!(get(0, 9), 1);
        }
        assert_eq!(get(1, 2), 2);
        assert_eq!(get(1, 9), 2);
        assert_eq!(calls, 3);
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
