//! 读取 Windows 当前光标的形状，并监视形状与显隐变化。
//!
//! 控制端在本地绘制光标时，主机不再把光标画进视频，而是把形状单独发过去；
//! 这样光标跟着控制端自己的鼠标走，没有视频那一段延迟。

use std::{
    mem::size_of,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use stream_host::CursorUpdate;
use stream_proto::CursorShape;
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::POINT,
    Graphics::Gdi::{
        BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
        GetObjectW, HBITMAP, MONITOR_DEFAULTTONEAREST, MonitorFromPoint, ReleaseDC,
    },
    System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        WindowsAndMessaging::{
            CURSORINFO, GetCursorInfo, GetIconInfo, GetSystemMetrics, HCURSOR, ICONINFO,
            SM_CXCURSOR,
        },
    },
};

const CURSOR_SHOWING: u32 = 0x1;
/// 轮询间隔：光标形状变化（比如移到输入框上变成 I 形）最多晚这么久发出去
const POLL_INTERVAL: Duration = Duration::from_millis(8);

/// 把一张位图读成自上而下的 32 位 BGRA 像素。
fn read_bitmap(hbm: HBITMAP) -> Option<(usize, usize, Vec<u8>)> {
    unsafe {
        let mut bm: BITMAP = std::mem::zeroed();
        if GetObjectW(hbm, size_of::<BITMAP>() as i32, (&raw mut bm).cast()) == 0 {
            return None;
        }
        let (w, h) = (bm.bmWidth, bm.bmHeight);
        if w <= 0 || h <= 0 || w > 1024 || h > 2048 {
            return None;
        }
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = w;
        info.bmiHeader.biHeight = -h; // 负数 = 自上而下
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = 0; // BI_RGB
        let mut buf = vec![0u8; w as usize * h as usize * 4];
        let hdc = GetDC(std::ptr::null_mut());
        let lines = GetDIBits(
            hdc,
            hbm,
            0,
            h as u32,
            buf.as_mut_ptr().cast(),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(std::ptr::null_mut(), hdc);
        (lines == h).then_some((w as usize, h as usize, buf))
    }
}

/// 把光标的颜色位图和掩码位图合成一张不预乘的 RGBA 图。
///
/// - 彩色光标自带透明度时直接用；不带透明度时，掩码为白的像素是透明的。
/// - 单色光标（`color` 为 None）的掩码有两倍高：上半是 AND 掩码，下半是 XOR 掩码。
///   AND=1 且 XOR=1 表示"反色"（I 形光标就是这样画的），这里画成黑色并在外圈补一圈白边，
///   在深色和浅色背景上都看得见。
pub fn compose_cursor(color: Option<&[u8]>, mask: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    match color {
        Some(color) => {
            let has_alpha = color.chunks_exact(4).any(|p| p[3] != 0);
            for i in 0..w * h {
                let (b, g, r, a) = (color[i * 4], color[i * 4 + 1], color[i * 4 + 2], color[i * 4 + 3]);
                let alpha = if has_alpha {
                    a
                } else if mask.get(i * 4).copied().unwrap_or(0) != 0 {
                    0
                } else {
                    255
                };
                out[i * 4..i * 4 + 4].copy_from_slice(&[r, g, b, alpha]);
            }
        }
        None => {
            let mut inverted = vec![false; w * h];
            for i in 0..w * h {
                let and = mask[i * 4] != 0;
                let xor = mask[(w * h + i) * 4] != 0;
                let px = match (and, xor) {
                    (false, false) => [0, 0, 0, 255],
                    (false, true) => [255, 255, 255, 255],
                    (true, false) => [0, 0, 0, 0],
                    (true, true) => {
                        inverted[i] = true;
                        [0, 0, 0, 255]
                    }
                };
                out[i * 4..i * 4 + 4].copy_from_slice(&px);
            }
            for y in 0..h {
                for x in 0..w {
                    let i = y * w + x;
                    if out[i * 4 + 3] != 0 {
                        continue;
                    }
                    let near = (x > 0 && inverted[i - 1])
                        || (x + 1 < w && inverted[i + 1])
                        || (y > 0 && inverted[i - w])
                        || (y + 1 < h && inverted[i + w]);
                    if near {
                        out[i * 4..i * 4 + 4].copy_from_slice(&[255, 255, 255, 255]);
                    }
                }
            }
        }
    }
    out
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 系统设置里的"鼠标指针大小"：32 是默认大小，每调大一档加 16。
fn cursor_base_size() -> u32 {
    let (key, value) = (wide("Control Panel\\Cursors"), wide("CursorBaseSize"));
    let mut data: u32 = 0;
    let mut len = size_of::<u32>() as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut data).cast(),
            &mut len,
        )
    };
    if rc == 0 && (16..=512).contains(&data) { data } else { 32 }
}

/// 光标在屏幕上实际显示的宽度（物理像素）= 指针大小设置 × 光标所在显示器的缩放比例。
pub fn displayed_cursor_px(base_size: u32, dpi: u32) -> u32 {
    (base_size * dpi.max(96) + 48) / 96
}

/// 系统实际把光标位图放大到百分之多少来显示。
///
/// `GetIconInfo` 给出的位图不包含"鼠标指针大小"设置和显示器缩放带来的放大
/// （例如指针大小第 2 档、显示器 175% 缩放时位图是 48 像素，实际显示 84 像素），
/// 控制端要按这个比例放大才和主机上看到的一样大。
fn cursor_scale_percent(pos: POINT) -> u16 {
    let nominal = unsafe { GetSystemMetrics(SM_CXCURSOR) }.max(1) as u32;
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    unsafe {
        let monitor = MonitorFromPoint(pos, MONITOR_DEFAULTTONEAREST);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) != 0 {
            dpi_x = 96;
        }
    }
    let percent = displayed_cursor_px(cursor_base_size(), dpi_x) * 100 / nominal;
    percent.clamp(25, 1600) as u16
}

/// 读取一个光标句柄的形状。过大的光标（超过协议上限）返回 None。
pub fn read_cursor_shape(hcursor: HCURSOR) -> Option<CursorShape> {
    unsafe {
        let mut info: ICONINFO = std::mem::zeroed();
        if GetIconInfo(hcursor, &mut info) == 0 {
            return None;
        }
        let mask = (!info.hbmMask.is_null()).then(|| read_bitmap(info.hbmMask)).flatten();
        let color = (!info.hbmColor.is_null()).then(|| read_bitmap(info.hbmColor)).flatten();
        if !info.hbmMask.is_null() {
            DeleteObject(info.hbmMask);
        }
        if !info.hbmColor.is_null() {
            DeleteObject(info.hbmColor);
        }

        let (w, h, rgba) = match (color, mask) {
            (Some((w, h, color)), mask) => {
                let mask_px = mask.map(|m| m.2).unwrap_or_default();
                (w, h, compose_cursor(Some(&color), &mask_px, w, h))
            }
            (None, Some((w, h2, mask))) if h2 % 2 == 0 => {
                let h = h2 / 2;
                (w, h, compose_cursor(None, &mask, w, h))
            }
            _ => return None,
        };
        let shape = CursorShape {
            width: w as u16,
            height: h as u16,
            hot_x: (info.xHotspot as usize).min(w.saturating_sub(1)) as u16,
            hot_y: (info.yHotspot as usize).min(h.saturating_sub(1)) as u16,
            scale_percent: 100,
            rgba,
        };
        shape.is_valid().then_some(shape)
    }
}

/// 光标监视线程的句柄：丢弃后线程退出。
pub struct CursorWatcher {
    stop: Arc<AtomicBool>,
}

impl Drop for CursorWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 启动光标监视线程：立刻发送当前的形状与显隐，之后只在变化时发送。
pub fn watch_cursor(tx: mpsc::UnboundedSender<CursorUpdate>) -> CursorWatcher {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let spawned = std::thread::Builder::new()
        .name("ggyc-cursor-watch".into())
        .spawn(move || {
            let mut last_handle: usize = 0;
            let mut last_scale: u16 = 0;
            let mut last_showing: Option<bool> = None;
            while !thread_stop.load(Ordering::Relaxed) {
                let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
                ci.cbSize = size_of::<CURSORINFO>() as u32;
                // 切到安全桌面（UAC、锁屏）时会失败，等它恢复即可
                if unsafe { GetCursorInfo(&mut ci) } != 0 {
                    let showing = ci.flags & CURSOR_SHOWING != 0;
                    let handle = ci.hCursor as usize;
                    // 光标移到缩放比例不同的显示器上时，句柄不变但显示大小变了，也要重发
                    let scale = cursor_scale_percent(ci.ptScreenPos);
                    if showing
                        && handle != 0
                        && (handle != last_handle || scale != last_scale)
                        && let Some(mut shape) = read_cursor_shape(ci.hCursor)
                    {
                        shape.scale_percent = scale;
                        last_handle = handle;
                        last_scale = scale;
                        if tx.send(CursorUpdate::Shape(shape)).is_err() {
                            return;
                        }
                    }
                    if last_showing != Some(showing) {
                        last_showing = Some(showing);
                        if tx.send(CursorUpdate::Visible(showing)).is_err() {
                            return;
                        }
                    }
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        });
    if let Err(err) = spawned {
        eprintln!("host: 启动光标监视线程失败: {err}");
    }
    CursorWatcher { stop }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(v: u8) -> [u8; 4] {
        [v, v, v, 0]
    }

    #[test]
    fn monochrome_cursor_maps_and_xor_masks() {
        // 2x2：黑、白、透明、反色
        let (w, h) = (2, 2);
        let and = [0u8, 0, 255, 255];
        let xor = [0u8, 255, 0, 255];
        let mut mask = Vec::new();
        for v in and.iter().chain(xor.iter()) {
            mask.extend_from_slice(&px(*v));
        }
        let out = compose_cursor(None, &mask, w, h);
        assert_eq!(&out[0..4], &[0, 0, 0, 255]); // 黑
        assert_eq!(&out[4..8], &[255, 255, 255, 255]); // 白
        // 透明像素紧挨着反色像素 → 补成白边
        assert_eq!(&out[8..12], &[255, 255, 255, 255]);
        assert_eq!(&out[12..16], &[0, 0, 0, 255]); // 反色画成黑
    }

    #[test]
    fn color_cursor_uses_own_alpha_or_falls_back_to_mask() {
        // 自带透明度：BGRA → RGBA，透明度原样保留
        let color = [10u8, 20, 30, 128, 1, 2, 3, 0];
        let out = compose_cursor(Some(&color), &[], 2, 1);
        assert_eq!(out, vec![30, 20, 10, 128, 3, 2, 1, 0]);

        // 不带透明度：掩码为白的像素透明，其余不透明
        let color = [10u8, 20, 30, 0, 1, 2, 3, 0];
        let mask = [0u8, 0, 0, 0, 255, 255, 255, 0];
        let out = compose_cursor(Some(&color), &mask, 2, 1);
        assert_eq!(out, vec![30, 20, 10, 255, 3, 2, 1, 0]);
    }

    #[test]
    fn displayed_size_follows_pointer_setting_and_monitor_scale() {
        assert_eq!(displayed_cursor_px(32, 96), 32); // 默认大小，100% 缩放
        assert_eq!(displayed_cursor_px(32, 144), 48); // 默认大小，150% 缩放
        assert_eq!(displayed_cursor_px(48, 168), 84); // 第 2 档，175% 缩放
        assert!((16..=512).contains(&cursor_base_size()));
    }

    #[test]
    fn reads_the_current_system_cursor() {
        let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
        ci.cbSize = size_of::<CURSORINFO>() as u32;
        if unsafe { GetCursorInfo(&mut ci) } == 0 || ci.hCursor.is_null() {
            return; // 没有交互式桌面（例如 CI），跳过
        }
        let shape = read_cursor_shape(ci.hCursor).expect("读取当前光标失败");
        assert!(shape.is_valid());
        assert!(shape.rgba.chunks_exact(4).any(|p| p[3] != 0), "光标不应完全透明");
        assert!(shape.hot_x < shape.width && shape.hot_y < shape.height);
    }
}
