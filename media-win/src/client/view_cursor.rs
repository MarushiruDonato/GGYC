//! 仅观看时跟随远端热点的小型透明浮层。只在窗口线程更新窗口，不操作本机鼠标。

use std::{ptr::null_mut, sync::atomic::Ordering};

use stream_client::RemoteCursorPosition;
use stream_proto::CursorShape;
use windows_sys::Win32::{
    Foundation::{HWND, POINT, SIZE},
    Graphics::Gdi::ClientToScreen,
    UI::WindowsAndMessaging::{
        IsIconic, IsWindowVisible, SW_HIDE, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
        SWP_SHOWWINDOW, SetWindowPos, ShowWindow,
    },
};

use super::{Composed, Shared, cursor_bitmap, cursor_size};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Crop {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Placement {
    x: i32,
    y: i32,
    bitmap: (usize, usize),
    crop: Crop,
}

/// video 已扣掉标题栏和播放器黑边。源屏幕不是 16:9 时，视频内部还有采集端加的黑边。
fn placement(video: (f64, f64, f64, f64), point: RemoteCursorPosition, shape: &CursorShape) -> Option<Placement> {
    if point.x >= point.source_width || point.y >= point.source_height || !shape.is_valid() {
        return None;
    }
    let (x, y, width, height) = video;
    let (sw, sh) = (f64::from(point.source_width), f64::from(point.source_height));
    let scale = (width / sw).min(height / sh);
    let left = x + (width - sw * scale) / 2.0;
    let top = y + (height - sh * scale) / 2.0;
    let bitmap = cursor_size(shape, scale * f64::from(shape.scale_percent) / 100.0);
    // 按最终位图尺寸缩放热点，包括光标尺寸被限制到 1..=256 的情况。
    let axis = |origin: f64, extent: f64, value: u32, hot: u16, source: u16, size: usize| {
        let min = origin.round() as i32;
        let max = (origin + extent * scale).round() as i32;
        if max <= min {
            return None;
        }
        let size = size as i32;
        let offset = (f64::from(hot) * f64::from(size) / f64::from(source)).round() as i32;
        let pixel = ((origin + f64::from(value) * scale).round() as i32).clamp(min, max - 1);
        let start = pixel - offset.min(size - 1);
        let dst = start.max(min);
        Some((dst, dst - start, (start + size).min(max) - dst))
    };
    let (x, left, width) = axis(left, sw, point.x, shape.hot_x, shape.width, bitmap.0)?;
    let (y, top, height) = axis(top, sh, point.y, shape.hot_y, shape.height, bitmap.1)?;
    Some(Placement { x, y, bitmap, crop: Crop { left, top, width, height } })
}

/// 形状与尺寸不变时复用位图。只有碰到边缘、裁剪范围改变时才要重新贴图。
pub(super) struct Frame {
    image: Composed,
    size: (usize, usize),
    crop: Option<Crop>,
}

impl Shared {
    pub(super) fn sync_view_cursor(&self) {
        let hwnd = self.view_cursor_hwnd.load(Ordering::Relaxed) as HWND;
        if hwnd.is_null() {
            return;
        }
        if self.present_view_cursor(hwnd).is_none() && unsafe { IsWindowVisible(hwnd) } != 0 {
            unsafe { ShowWindow(hwnd, SW_HIDE) };
        }
    }

    fn present_view_cursor(&self, hwnd: HWND) -> Option<()> {
        let owner = self.hwnd();
        if self.control.load(Ordering::Relaxed)
            || !self.cursor_visible.load(Ordering::Relaxed)
            || !self.is_streaming()
            || unsafe { IsWindowVisible(owner) == 0 || IsIconic(owner) != 0 }
        {
            return None;
        }
        let point = (*self.view_cursor_position.lock())?;
        let video = self.video_rect()?;
        let src = self.cursor_src.lock();
        let (shape, _) = src.as_ref()?;
        let p = placement(video, point, shape)?;
        let mut cache = self.view_cursor_frame.lock();
        if cache.as_ref().is_none_or(|frame| frame.size != p.bitmap) {
            let (w, h) = p.bitmap;
            let image = Composed::cursor(w as i32, h as i32, &cursor_bitmap(shape, w, h))?;
            *cache = Some(Frame { image, size: p.bitmap, crop: None });
        }
        drop(src);
        let frame = cache.as_mut()?;
        let mut dest = POINT { x: p.x, y: p.y };
        if unsafe { ClientToScreen(owner, &mut dest) } == 0 {
            return None;
        }
        if frame.crop != Some(p.crop) {
            let origin = POINT { x: p.crop.left, y: p.crop.top };
            let size = SIZE { cx: p.crop.width, cy: p.crop.height };
            if !frame.image.apply_area(hwnd, 255, Some(dest), origin, size) {
                return None;
            }
            frame.crop = Some(p.crop);
        }
        drop(cache);
        let flags = SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE | SWP_NOSIZE | SWP_SHOWWINDOW;
        (unsafe { SetWindowPos(hwnd, null_mut(), dest.x, dest.y, 0, 0, flags) } != 0).then_some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape() -> CursorShape {
        CursorShape {
            width: 32,
            height: 32,
            hot_x: 4,
            hot_y: 8,
            scale_percent: 150,
            rgba: vec![255; 32 * 32 * 4],
            system: None,
        }
    }

    #[test]
    fn hotspot_follows_monitor_scale_inside_video_and_caption() {
        let video = (20., 50., 1280., 720.);
        // 1920x1440 放入 16:9 视频，左右各有 160 像素黑边，源屏幕缩小一半。
        let point = RemoteCursorPosition { x: 100, y: 202, source_width: 1920, source_height: 1440 };
        let p = placement(video, point, &shape()).unwrap();
        assert_eq!((p.x, p.y), (20 + 160 + 50 - 3, 50 + 101 - 6));
        assert_eq!(p.bitmap, (24, 24));
        assert_eq!(p.crop, Crop { left: 0, top: 0, width: 24, height: 24 });
        // 超宽屏的黑边在上下。
        let point = RemoteCursorPosition { x: 100, y: 202, source_width: 2560, source_height: 1080 };
        let p = placement(video, point, &shape()).unwrap();
        assert_eq!((p.x, p.y), (20 + 50 - 3, 50 + 90 + 101 - 6));
    }

    #[test]
    fn cursor_is_clipped_to_the_desktop_on_all_four_edges() {
        let video = (0., 33., 1280., 720.);
        let point = RemoteCursorPosition { x: 0, y: 0, source_width: 2560, source_height: 1440 };
        let p = placement(video, point, &shape()).unwrap();
        assert_eq!((p.x, p.y), (0, 33));
        assert_eq!(p.crop, Crop { left: 3, top: 6, width: 21, height: 18 });
        let bottom = RemoteCursorPosition { x: 2559, y: 1439, ..point };
        let p = placement(video, bottom, &shape()).unwrap();
        assert_eq!((p.x + p.crop.width, p.y + p.crop.height), (1280, 753));
        assert_eq!(p.crop, Crop { left: 0, top: 0, width: 4, height: 7 });
        assert_eq!(placement(video, RemoteCursorPosition { x: 2560, ..point }, &shape()), None);
        assert_eq!(placement(video, RemoteCursorPosition { source_height: 0, ..point }, &shape()), None);
    }
}
