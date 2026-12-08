//! 会话窗口上的浮层（顶部工具条、状态角标）的绘制。
//!
//! 分两步：
//! 1. [`render_content`]：把文字、按钮这些“内容”按 3 倍大小分别画在黑底和白底上，缩小后由两次结果
//!    算出每个像素的颜色和不透明度。这样内容本身（字、按钮）是实的，只有底板按需要透明。
//! 2. [`present`]：把内容叠到半透明底板上，按圆角轮廓抗锯齿，用 `UpdateLayeredWindow` 贴到分层窗口上。
//!    需要毛玻璃时再对窗口打开系统模糊（[`enable_system_blur`]），模糊由系统合成器实时做。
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
            if bmp.is_null() || bits.is_null() {
                return None;
            }
            let dc = CreateCompatibleDC(screen);
            let old = SelectObject(dc, bmp);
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
            SetGraphicsMode(big.dc, GM_ADVANCED as i32);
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

/// 把内容叠到底板上，按圆角轮廓（`radius` 逻辑像素）抗锯齿后贴到分层窗口。
/// `border` 是轮廓内侧 1 像素描边的颜色和不透明度。
pub fn present(
    hwnd: HWND,
    content: &Content,
    scale: f32,
    radius: f32,
    backdrop: Backdrop,
    border: Option<((u8, u8, u8), f32)>,
) {
    let (w, h) = (content.w, content.h);
    if hwnd.is_null() || w <= 0 || h <= 0 {
        return;
    }
    let r_phys = radius * scale;
    let unit = |c: u8| f32::from(c) / 255.0;
    unsafe {
        let screen = GetDC(null_mut());
        if let Some(mut out) = Dib::new(screen, w, h) {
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
                dump_bmp(&std::path::Path::new(&dir).join(format!("overlay-{}.bmp", hwnd as usize)), dst, w, h);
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
    for p in bgra.chunks_exact(4) {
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

#[cfg(test)]
mod tests {
    use super::rounded_coverage;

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

/// 打开系统的“模糊窗口后面的内容”效果（毛玻璃）。由系统合成器实时完成，跟着下面的画面变，
/// 也不影响截屏。模糊范围是整个窗口矩形，圆角外面要再用窗口区域裁掉。
pub fn enable_system_blur(hwnd: HWND) {
    #[repr(C)]
    struct AccentPolicy {
        state: u32,
        flags: u32,
        gradient: u32,
        animation: u32,
    }
    #[repr(C)]
    struct CompositionData {
        attrib: u32,
        data: *mut core::ffi::c_void,
        size: usize,
    }
    type SetAttr = unsafe extern "system" fn(HWND, *mut CompositionData) -> i32;
    unsafe {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        let user32: Vec<u16> = "user32.dll\0".encode_utf16().collect();
        let module = GetModuleHandleW(user32.as_ptr());
        if module.is_null() {
            return;
        }
        let Some(proc) = GetProcAddress(module, c"SetWindowCompositionAttribute".as_ptr().cast()) else {
            return;
        };
        let set: SetAttr = std::mem::transmute(proc);
        // 3 = ACCENT_ENABLE_BLURBEHIND：普通模糊，分层窗口上也能用
        let mut policy = AccentPolicy { state: 3, flags: 0, gradient: 0, animation: 0 };
        let mut data = CompositionData {
            attrib: 19, // WCA_ACCENT_POLICY
            data: (&raw mut policy).cast(),
            size: size_of::<AccentPolicy>(),
        };
        set(hwnd, &mut data);
    }
}
