//! 会话窗口上的浮层（顶部工具条、状态角标）的绘制。
//!
//! 分两步：
//! 1. [`render_content`]：把文字、按钮这些“内容”按 3 倍大小分别画在黑底和白底上，缩小后由两次结果
//!    算出每个像素的颜色和不透明度。这样内容本身（字、按钮）是实的，只有底板按需要透明。
//! 2. [`compose`]：把内容叠到半透明底板上，按圆角轮廓抗锯齿（可在后台线程做）；
//!    [`Composed::apply`] 在窗口线程上用 `UpdateLayeredWindow` 贴到分层窗口上。
//!
//! 内容按窗口 DPI 放大，高分屏上不会显得很小；圆角边缘平滑（以前用 `SetWindowRgn` 裁圆角有锯齿）。

use std::ptr::{null, null_mut};

use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT, SIZE},
    Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
        GM_ADVANCED, GdiFlush, GetDC, HDC, ReleaseDC, SelectObject, SetGraphicsMode,
        SetWorldTransform, XFORM,
    },
    UI::WindowsAndMessaging::{ULW_ALPHA, UpdateLayeredWindow},
};

/// 超采样倍数：先画成 2 倍大，再每 2×2 个像素平均成一个。
/// （3 倍更细但重画太慢，会拖住窗口线程。）
const SS: i32 = 2;

/// 32 位自上而下的 DIB，连同选进去的内存 DC。
struct Dib {
    dc: HDC,
    bmp: *mut core::ffi::c_void,
    old: *mut core::ffi::c_void,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Dib {
    unsafe fn new(screen: HDC, w: i32, h: i32) -> Option<Self> {
        unsafe {
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            };
            let mut bits: *mut core::ffi::c_void = null_mut();
            let bmp = CreateDIBSection(screen, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if bmp.is_null() { return None; }
            if bits.is_null() { DeleteObject(bmp); return None; }
            let dc = CreateCompatibleDC(screen);
            if dc.is_null() { DeleteObject(bmp); return None; }
            let old = SelectObject(dc, bmp);
            if old.is_null() || old as isize == -1 {
                DeleteDC(dc);
                DeleteObject(bmp);
                return None;
            }
            Some(Self { dc, bmp, old, bits: bits.cast(), w, h })
        }
    }

    fn pixels(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.bits, (self.w * self.h * 4) as usize) }
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

/// 画好的内容：每个像素预乘过的颜色（0..1）和不透明度。
pub struct Content {
    w: i32,
    h: i32,
    color: Vec<[f32; 3]>,
    alpha: Vec<f32>,
}

/// 内容下面垫什么。
#[derive(Clone, Copy)]
pub enum Backdrop {
    /// 纯色底板，`alpha` 是底板的不透明度。
    Tint { rgb: (u8, u8, u8), alpha: f32 },
}

/// 圆角矩形在像素中心 (px, py) 处的覆盖率（0..1），边缘做 1 像素宽的抗锯齿。
fn rounded_coverage(px: f32, py: f32, w: f32, h: f32, r: f32) -> f32 {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let cx = px.clamp(r, w - r);
    let cy = py.clamp(r, h - r);
    let dist = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt();
    (r - dist + 0.5).clamp(0.0, 1.0)
}

/// 按 `phys_w × phys_h`（物理像素）画内容。`paint` 会被调用两次（黑底一次、白底一次），
/// 不要在里面画整块底色；收到的 DC 已经设好缩放，坐标是 96 DPI 下的逻辑像素。
pub fn render_content<R>(
    phys_w: i32,
    phys_h: i32,
    scale: f32,
    paint: impl Fn(HDC, RECT) -> R,
) -> Option<(Content, R)> {
    if phys_w <= 0 || phys_h <= 0 {
        return None;
    }
    unsafe {
        let screen = GetDC(null_mut());
        let result = (|| {
            let mut big = Dib::new(screen, phys_w * SS, phys_h * SS)?;
            SetGraphicsMode(big.dc, GM_ADVANCED);
            let k = scale * SS as f32;
            let xf = XFORM { eM11: k, eM12: 0.0, eM21: 0.0, eM22: k, eDx: 0.0, eDy: 0.0 };
            SetWorldTransform(big.dc, &xf);
            let logical = RECT {
                left: 0,
                top: 0,
                right: (phys_w as f32 / scale).round() as i32,
                bottom: (phys_h as f32 / scale).round() as i32,
            };

            let mut layers = Vec::with_capacity(2);
            let mut value = None;
            for fill in [0u8, 255u8] {
                big.pixels().fill(fill);
                let v = paint(big.dc, logical);
                GdiFlush();
                layers.push(downsample(big.pixels(), phys_w, phys_h));
                value = Some(v);
            }
            let (on_black, on_white) = (&layers[0], &layers[1]);
            let n = (phys_w * phys_h) as usize;
            let mut color = Vec::with_capacity(n);
            let mut alpha = Vec::with_capacity(n);
            for i in 0..n {
                let (b, wv) = (on_black[i], on_white[i]);
                // 画在黑底上 = 颜色 × 不透明度；黑白两次的差 = 1 − 不透明度
                let diff = ((wv[0] - b[0]) + (wv[1] - b[1]) + (wv[2] - b[2])) / 3.0;
                let a = (1.0 - diff).clamp(0.0, 1.0);
                color.push([b[0].min(a), b[1].min(a), b[2].min(a)]);
                alpha.push(a);
            }
            Some((Content { w: phys_w, h: phys_h, color, alpha }, value?))
        })();
        ReleaseDC(null_mut(), screen);
        result
    }
}

/// 3×3 平均缩小，返回 0..1 的 RGB。
fn downsample(src: &[u8], w: i32, h: i32) -> Vec<[f32; 3]> {
    let bw = (w * SS) as usize;
    let area = (SS * SS) as f32 * 255.0;
    let mut out = Vec::with_capacity((w * h) as usize);
    for y in 0..h as usize {
        for x in 0..w as usize {
            let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
            for sy in 0..SS as usize {
                let row = (y * SS as usize + sy) * bw;
                for sx in 0..SS as usize {
                    let i = (row + x * SS as usize + sx) * 4;
                    b += u32::from(src[i]);
                    g += u32::from(src[i + 1]);
                    r += u32::from(src[i + 2]);
                }
            }
            out.push([r as f32 / area, g as f32 / area, b as f32 / area]);
        }
    }
    out
}

/// 合成好、等着贴到分层窗口上的一帧（预乘 alpha 的 BGRA 位图）。
///
/// 合成费时，放在后台绘制线程上做；[`Composed::apply`]（`UpdateLayeredWindow`）要在窗口线程上调，
/// 这样同一个窗口不会被两个线程同时更新（工具条动画每帧也在窗口线程上改它的透明度）。
pub struct Composed {
    dib: Dib,
}

// Dib 里只有 GDI 句柄（进程内各线程通用）和它自己的像素内存；同一时刻只有一个线程拿着它。
unsafe impl Send for Composed {}

impl Composed {
    /// 将光标的不预乘 BGRA 转成分层窗口使用的预乘位图。只在形状或缩放改变时创建。
    pub fn cursor(width: i32, height: i32, bgra: &[u8]) -> Option<Self> {
        let max = i32::from(stream_proto::cursor::MAX_CURSOR_SIZE);
        if !(1..=max).contains(&width) || !(1..=max).contains(&height)
            || bgra.len() != (width * height * 4) as usize
        {
            return None;
        }
        let mut dib = unsafe { Dib::new(null_mut(), width, height) }?;
        for (src, dst) in bgra.as_chunks::<4>().0.iter().zip(dib.pixels().as_chunks_mut::<4>().0) {
            for c in 0..3 {
                dst[c] = ((u16::from(src[c]) * u16::from(src[3]) + 127) / 255) as u8;
            }
            dst[3] = src[3];
        }
        Some(Self { dib })
    }

    /// 贴到分层窗口上。`opacity` 是整个窗口再乘的不透明度（动画用，255 为不变）。在窗口所属线程上调用。
    pub fn apply(&self, hwnd: HWND, opacity: u8) {
        let size = SIZE { cx: self.dib.w, cy: self.dib.h };
        self.apply_area(hwnd, opacity, None, POINT { x: 0, y: 0 }, size);
    }

    /// 光标靠近画面边沿时只贴出落在画面内的部分；位置和裁剪同时生效。
    pub fn apply_area(&self, hwnd: HWND, opacity: u8, dest: Option<POINT>, origin: POINT, size: SIZE) -> bool {
        if hwnd.is_null() {
            return false;
        }
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: opacity,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let screen = GetDC(null_mut());
            let at = dest.as_ref().map_or(null(), std::ptr::from_ref);
            let ok = UpdateLayeredWindow(hwnd, screen, at, &size, self.dib.dc, &origin, 0, &blend, ULW_ALPHA);
            ReleaseDC(null_mut(), screen);
            ok != 0
        }
    }
}

/// 把内容叠到底板上，按圆角轮廓（`radius` 逻辑像素）抗锯齿，得到可以贴到分层窗口上的一帧。
/// 可以在任何线程上调用。`dump_name` 是调试转储（`GGYC_OVERLAY_DUMP`）用的文件名。
pub fn compose(
    content: &Content,
    scale: f32,
    radius: f32,
    backdrop: Backdrop,
    border: Option<((u8, u8, u8), f32)>,
    dump_name: &str,
) -> Option<Composed> {
    let (w, h) = (content.w, content.h);
    if w <= 0 || h <= 0 {
        return None;
    }
    let r_phys = radius * scale;
    let unit = |c: u8| f32::from(c) / 255.0;
    unsafe {
        let screen = GetDC(null_mut());
        let out = Dib::new(screen, w, h);
        ReleaseDC(null_mut(), screen);
        let mut out = out?;
        {
            let dst = out.pixels();
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let i = y * w as usize + x;
                    let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                    let cov = rounded_coverage(fx, fy, w as f32, h as f32, r_phys);
                    if cov <= 0.0 {
                        dst[i * 4..i * 4 + 4].fill(0);
                        continue;
                    }
                    // 底板（预乘）
                    let Backdrop::Tint { rgb, alpha } = backdrop;
                    let mut back = [unit(rgb.0) * alpha, unit(rgb.1) * alpha, unit(rgb.2) * alpha];
                    let mut back_a = alpha;
                    // 内侧描边：外轮廓和缩进 1 像素的轮廓之差
                    if let Some((rgb, ba)) = border {
                        let inner = rounded_coverage(fx - 1.0, fy - 1.0, w as f32 - 2.0, h as f32 - 2.0, (r_phys - 1.0).max(0.0));
                        let edge = (cov - inner).clamp(0.0, 1.0) * ba;
                        let bc = [unit(rgb.0), unit(rgb.1), unit(rgb.2)];
                        for c in 0..3 {
                            back[c] = bc[c] * edge + back[c] * (1.0 - edge);
                        }
                        back_a = edge + back_a * (1.0 - edge);
                    }
                    // 内容叠在底板上
                    let (ca, cc) = (content.alpha[i], content.color[i]);
                    let a = (ca + back_a * (1.0 - ca)) * cov;
                    let px = [
                        (cc[0] + back[0] * (1.0 - ca)) * cov,
                        (cc[1] + back[1] * (1.0 - ca)) * cov,
                        (cc[2] + back[2] * (1.0 - ca)) * cov,
                    ];
                    let o = i * 4;
                    dst[o] = (px[2].clamp(0.0, 1.0) * 255.0).round() as u8;
                    dst[o + 1] = (px[1].clamp(0.0, 1.0) * 255.0).round() as u8;
                    dst[o + 2] = (px[0].clamp(0.0, 1.0) * 255.0).round() as u8;
                    dst[o + 3] = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            // 调试用：设了 GGYC_OVERLAY_DUMP=目录 时把合成结果存成 BMP（工具条不进截屏，只能这样看）
            if let Some(dir) = std::env::var_os("GGYC_OVERLAY_DUMP") {
                dump_bmp(&std::path::Path::new(&dir).join(format!("{dump_name}.bmp")), dst, w, h);
            }
        }
        // 像素是直接写进 DIB 内存的，交给别的线程贴之前确保 GDI 那边没有挂着的批处理
        GdiFlush();
        Some(Composed { dib: out })
    }
}

/// 点到线段的距离。
fn seg_dist(px: f32, py: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((px - a.0) * dx + (py - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    ((px - a.0 - t * dx).powi(2) + (py - a.1 - t * dy).powi(2)).sqrt()
}

/// 顶部工具条收起时的小把手：贴着顶边的半圆（平边朝上），中间一个向下的箭头。
/// 窗口大小 `w × h`（物理像素）应为 2:1；`hover` 时底色深一点。整块直接算像素，不经过 GDI。
pub fn present_handle(hwnd: HWND, w: i32, h: i32, scale: f32, hover: bool) {
    if hwnd.is_null() || w <= 0 || h <= 0 {
        return;
    }
    let (wf, hf) = (w as f32, h as f32);
    let r = hf.min(wf / 2.0);
    let cx = wf / 2.0;
    let back = if hover { [0.90f32, 0.93, 0.98] } else { [0.973f32, 0.98, 0.992] };
    // 底板 60% 不透明（悬停时 80%），能透出后面的画面；箭头保持实色看得清
    let back_a = if hover { 0.80f32 } else { 0.60f32 };
    let border = ([0.0f32, 0.0, 0.0], 0.18f32);
    let arrow_c = [0.22f32, 0.25, 0.30];
    // 向下的箭头（“V” 形折线），在半圆里偏上一点居中
    let (ay, aw, ah) = (r * 0.40, r * 0.30, r * 0.17);
    let (p0, p1, p2) = ((cx - aw, ay - ah), (cx, ay + ah), (cx + aw, ay - ah));
    let stroke = (1.7 * scale).max(1.2);
    unsafe {
        let screen = GetDC(null_mut());
        if let Some(mut out) = Dib::new(screen, w, h) {
            let dst = out.pixels();
            for y in 0..h as usize {
                for x in 0..w as usize {
                    let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                    let dist = ((fx - cx).powi(2) + fy.powi(2)).sqrt();
                    let cov = (r - dist + 0.5).clamp(0.0, 1.0);
                    let o = (y * w as usize + x) * 4;
                    if cov <= 0.0 {
                        dst[o..o + 4].fill(0);
                        continue;
                    }
                    // 圆弧内侧 1 像素描边（顶上的平边不描，它贴着标题栏或屏幕顶边）
                    let inner = (r - 1.0 - dist + 0.5).clamp(0.0, 1.0);
                    let edge = (cov - inner).clamp(0.0, 1.0) * border.1;
                    let mut c = [0f32; 3];
                    for i in 0..3 {
                        c[i] = border.0[i] * edge + back[i] * back_a * (1.0 - edge);
                    }
                    let mut a = edge + back_a * (1.0 - edge);
                    let d = seg_dist(fx, fy, p0, p1).min(seg_dist(fx, fy, p1, p2));
                    let ac = (stroke / 2.0 - d + 0.5).clamp(0.0, 1.0);
                    for i in 0..3 {
                        c[i] = arrow_c[i] * ac + c[i] * (1.0 - ac);
                    }
                    a = ac + a * (1.0 - ac);
                    dst[o] = (c[2] * cov * 255.0).round() as u8;
                    dst[o + 1] = (c[1] * cov * 255.0).round() as u8;
                    dst[o + 2] = (c[0] * cov * 255.0).round() as u8;
                    dst[o + 3] = (a * cov * 255.0).round() as u8;
                }
            }
            if let Some(dir) = std::env::var_os("GGYC_OVERLAY_DUMP") {
                dump_bmp(&std::path::Path::new(&dir).join("overlay-handle.bmp"), dst, w, h);
            }
            let size = SIZE { cx: w, cy: h };
            let origin = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(hwnd, screen, null(), &size, out.dc, &origin, 0, &blend, ULW_ALPHA);
        }
        ReleaseDC(null_mut(), screen);
    }
}

/// 把预乘 alpha 的 BGRA 像素存成 32 位 BMP（铺在白底上，方便直接看）。
fn dump_bmp(path: &std::path::Path, bgra: &[u8], w: i32, h: i32) {
    let mut px = Vec::with_capacity(bgra.len());
    for p in bgra.as_chunks::<4>().0.iter() {
        let a = u16::from(p[3]);
        for c in &p[..3] {
            px.push((u16::from(*c) + (255 - a)).min(255) as u8);
        }
        px.push(255);
    }
    let size = 54 + px.len() as u32;
    let mut data = Vec::with_capacity(size as usize);
    data.extend(b"BM");
    data.extend(size.to_le_bytes());
    data.extend(0u32.to_le_bytes());
    data.extend(54u32.to_le_bytes());
    data.extend(40u32.to_le_bytes());
    data.extend(w.to_le_bytes());
    data.extend((-h).to_le_bytes());
    data.extend(1u16.to_le_bytes());
    data.extend(32u16.to_le_bytes());
    data.extend([0u8; 24]);
    data.extend(px);
    let _ = std::fs::write(path, data);
}

/// 只改分层窗口整体的不透明度，内容不动（工具条滑入滑出的动画每帧调一次，不重画）。
/// 窗口还没贴过内容时什么也不做。
pub fn set_opacity(hwnd: HWND, opacity: u8) {
    if hwnd.is_null() {
        return;
    }
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: opacity,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    unsafe {
        UpdateLayeredWindow(hwnd, null_mut(), null(), null(), null_mut(), null(), 0, &blend, ULW_ALPHA);
    }
}

#[cfg(test)]
mod tests {
    use super::{Composed, rounded_coverage};

    #[test]
    fn cursor_bitmap_is_premultiplied_in_the_offscreen_dib() {
        let pixels = [30, 80, 255, 128, 255, 20, 50, 0, 15, 25, 35, 255];
        let mut image = Composed::cursor(3, 1, &pixels).unwrap();
        assert_eq!(image.dib.pixels(), [15, 40, 128, 128, 0, 0, 0, 0, 15, 25, 35, 255]);
        assert!(Composed::cursor(3, 2, &pixels).is_none());
        assert!(Composed::cursor(0, 0, &[]).is_none());
    }

    /// 使用副屏上的隐藏窗口验证真实的 UpdateLayeredWindow 裁剪，不显示窗口或接收输入。
    #[test]
    fn cursor_layer_crops_without_showing_or_activating_the_window() {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::{
            Foundation::{POINT, RECT, SIZE},
            UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, GetForegroundWindow, GetWindowRect, IsWindowVisible,
                WS_DISABLED, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
            },
        };

        let Some((left, top, _, _)) = crate::displays::monitor_rects().get(1).copied() else {
            return;
        };
        let dest = POINT { x: left + 32, y: top + 32 };
        let image = Composed::cursor(32, 32, &[255; 32 * 32 * 4]).unwrap();
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        let (applied, positioned, hidden) = unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
                windows_sys::core::w!("STATIC"), null(), WS_POPUP | WS_DISABLED,
                dest.x, dest.y, 1, 1, null_mut(), null_mut(), null_mut(), null(),
            );
            assert!(!hwnd.is_null());
            let applied = image.apply_area(hwnd, 255, Some(dest), POINT { x: 7, y: 8 }, SIZE { cx: 25, cy: 24 });
            let positioned = GetWindowRect(hwnd, &mut rect) != 0;
            let hidden = IsWindowVisible(hwnd) == 0 && GetForegroundWindow() != hwnd;
            DestroyWindow(hwnd);
            (applied, positioned, hidden)
        };
        assert!(applied && positioned && hidden);
        assert_eq!((rect.left, rect.top, rect.right, rect.bottom), (dest.x, dest.y, dest.x + 25, dest.y + 24));
    }

    #[test]
    fn coverage_is_full_inside_and_fades_at_corners() {
        let (w, h, r) = (100.0, 40.0, 20.0);
        assert_eq!(rounded_coverage(50.0, 20.0, w, h, r), 1.0);
        assert_eq!(rounded_coverage(50.0, 0.5, w, h, r), 1.0);
        // 最角上的像素在圆外
        assert_eq!(rounded_coverage(0.5, 0.5, w, h, r), 0.0);
        // 圆弧上的像素是部分覆盖
        let d = 20.0 - 20.0 * std::f32::consts::FRAC_1_SQRT_2;
        let edge = rounded_coverage(d, d, w, h, r);
        assert!(edge > 0.2 && edge < 0.8, "{edge}");
    }
}
