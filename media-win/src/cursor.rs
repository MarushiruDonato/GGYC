//! 读取 Windows 当前光标的形状，并监视形状、位置与显隐变化。
//!
//! 控制端在本地绘制光标时，主机不再把光标画进视频，而是把形状单独发过去；
//! 控制时跟着控制端自己的鼠标走，观看时使用主机发送的远端位置。
//!
//! **大号光标要另外藏起来**：光标显示出来超过 64 像素时显卡画不了，系统会直接画进桌面。
//! 系统服务（SYSTEM 身份）截屏去不掉它，控制端就会看到两个鼠标；A 再连 B 时每多一台就多一个。
//! 这时在会话期间用放大镜接口让系统不画光标（见 [`HiddenCursor`]），形状和显隐仍然读得到。
//! 这个接口对所有显示器生效，坐在这台电脑前的人也看不到光标，所以本机的鼠标一动就恢复，
//! 控制端再操作鼠标时才重新藏起来（见 [`LocalMouse`]）。

use std::{
    ffi::OsString,
    mem::size_of,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use stream_host::{CursorPositionSender, CursorUpdate};
use stream_proto::{CursorShape, SystemCursor};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_NO_TOKEN, GetLastError, POINT},
    Graphics::Gdi::{
        BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
        GetObjectW, HBITMAP, MONITOR_DEFAULTTONEAREST, MonitorFromPoint, ReleaseDC,
    },
    Security::{ImpersonateLoggedOnUser, RevertToSelf},
    System::{
        Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW,
            RegOpenCurrentUser,
        },
        RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken},
    },
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Magnification::{MagInitialize, MagShowSystemCursor},
        WindowsAndMessaging::{
            CURSORINFO, DestroyCursor, GetCursorInfo, GetIconInfo, GetSystemMetrics, HCURSOR, ICONINFO, IMAGE_CURSOR,
            LR_LOADFROMFILE, LoadCursorW, LoadImageW, SM_CXCURSOR,
        },
    },
};

const CURSOR_SHOWING: u32 = 0x1;
/// 轮询间隔：光标形状变化（比如移到输入框上变成 I 形）最多晚这么久发出去
const POLL_INTERVAL: Duration = Duration::from_millis(8);
/// 仅观看时每秒最多下发约 60 次位置，停下即不再发送。
const POSITION_INTERVAL: Duration = Duration::from_millis(16);
/// 显卡能单独画的光标最大边长（像素），更大的由系统直接画进桌面。
const MAX_HARDWARE_CURSOR_PX: u32 = 64;
/// 控制端操作鼠标后这么久之内，光标的移动都算它的：注入的移动晚一点才生效，两边同时动时也不会来回闪。
const REMOTE_MOUSE_GRACE: Duration = Duration::from_millis(500);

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
///   AND=1 且 XOR=1 表示"反色"（I 形光标、系统的"反色"指针样式就是这样画的）。控制端画不出反色，
///   这里画成白色并在外圈补一圈 `outline` 像素的黑边：带黑描边的反色箭头就成了普通的白箭头，
///   在深色和浅色背景上都看得见。
pub(crate) fn compose_cursor(color: Option<&[u8]>, mask: &[u8], w: usize, h: usize, outline: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    match color {
        Some(color) => {
            let has_alpha = color.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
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
                        [255, 255, 255, 255]
                    }
                };
                out[i * 4..i * 4 + 4].copy_from_slice(&px);
            }
            let mut near = inverted;
            for _ in 0..outline {
                let last = near.clone();
                for (i, near) in near.iter_mut().enumerate() {
                    let (x, y) = (i % w, i / w);
                    *near |= (x > 0 && last[i - 1])
                        || (x + 1 < w && last[i + 1])
                        || (y > 0 && last[i - w])
                        || (y + 1 < h && last[i + w]);
                }
            }
            for (px, near) in out.as_chunks_mut::<4>().0.iter_mut().zip(near) {
                if near && px[3] == 0 {
                    *px = [0, 0, 0, 255];
                }
            }
        }
    }
    out
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 读登录用户的注册表。另外返回本进程是不是系统服务的代理：它自己的注册表里没有用户的设置。
/// 没人登录或打不开时 `read` 拿到的是本进程自己的。
fn read_user_registry<T>(read: impl FnOnce(HKEY) -> T) -> (T, bool) {
    unsafe {
        let (mut session, mut token) = (0, std::ptr::null_mut());
        // 只有 SYSTEM 身份取得到登录用户的令牌
        if ProcessIdToSessionId(std::process::id(), &mut session) == 0 || WTSQueryUserToken(session, &mut token) == 0 {
            // 有权限取、只是没人登录（停在登录界面）时报的是这个错
            let as_service = GetLastError() == ERROR_NO_TOKEN;
            return (read(HKEY_CURRENT_USER), as_service);
        }
        let mut user: HKEY = std::ptr::null_mut();
        let mut opened = false;
        if ImpersonateLoggedOnUser(token) != 0 {
            opened = RegOpenCurrentUser(KEY_READ, &mut user) == 0;
            RevertToSelf();
        }
        CloseHandle(token);
        let value = read(if opened { user } else { HKEY_CURRENT_USER });
        if opened {
            RegCloseKey(user);
        }
        (value, true)
    }
}

/// 系统设置里的"鼠标指针大小"：32 是默认大小，每调大一档加 16。另外返回本进程是不是系统服务的代理。
fn cursor_base_size() -> (u32, bool) {
    read_user_registry(read_cursor_base_size)
}

fn read_cursor_base_size(root: HKEY) -> u32 {
    let (key, value) = (wide("Control Panel\\Cursors"), wide("CursorBaseSize"));
    let mut data: u32 = 0;
    let mut len = size_of::<u32>() as u32;
    let rc = unsafe {
        RegGetValueW(
            root,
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
pub(crate) fn displayed_cursor_px(base_size: u32, dpi: u32) -> u32 {
    (base_size * dpi.max(96) + 48) / 96
}

/// 光标在 `pos` 处实际显示的宽度（物理像素）。
fn cursor_px_at(pos: POINT, base: u32) -> u32 {
    let (mut dpi_x, mut dpi_y) = (96u32, 96u32);
    unsafe {
        let monitor = MonitorFromPoint(pos, MONITOR_DEFAULTTONEAREST);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) != 0 {
            dpi_x = 96;
        }
    }
    displayed_cursor_px(base, dpi_x)
}

/// 系统是不是把光标直接画进桌面。`px` 是标准光标的显示宽度，`custom` 是自定义光标的位图边长（标准光标为 0）：
/// 自定义光标不跟着指针大小的设置走，例如本机正在远程的另一台电脑传来的大光标。
fn drawn_into_desktop(px: u32, custom: u32) -> bool {
    px.max(custom) > MAX_HARDWARE_CURSOR_PX
}

/// 系统实际把光标位图放大到百分之多少来显示，`px` 是实际显示的宽度。
///
/// `GetIconInfo` 给出的位图不包含"鼠标指针大小"设置和显示器缩放带来的放大
/// （例如指针大小第 2 档、显示器 175% 缩放时位图是 48 像素，实际显示 84 像素），
/// 控制端要按这个比例放大才和主机上看到的一样大。
fn cursor_scale_percent(px: u32) -> u16 {
    let nominal = unsafe { GetSystemMetrics(SM_CXCURSOR) }.max(1) as u32;
    (px * 100 / nominal).clamp(25, 1600) as u16
}

/// 现在有几路会话要把光标藏起来。
static HIDING: Mutex<usize> = Mutex::new(0);

/// 让系统画或不画光标，返回是否成功。所有桌面（包括锁屏）共用这个状态，进程结束时系统会自己恢复。
fn draw_system_cursor(draw: bool) -> bool {
    // 整个进程只初始化一次，也不释放：释放一次就全部失效，别的会话再也藏不住
    static READY: AtomicBool = AtomicBool::new(false);
    unsafe {
        if !READY.load(Ordering::Relaxed) && MagInitialize() != 0 {
            READY.store(true, Ordering::Relaxed);
        }
        MagShowSystemCursor(draw.into()) != 0
    }
}

/// 多一路会话要藏光标：第一路才真的藏。
fn hide_for_one_more(hiding: &mut usize, draw: impl FnOnce(bool) -> bool) {
    if *hiding == 0 {
        if draw(false) {
            diag::log!("cursor: oversized system cursor hidden while a controller draws it");
        } else {
            diag::warn!("host: cannot hide the oversized system cursor, controllers may see two");
        }
    }
    *hiding += 1;
}

/// 少一路会话要藏光标：最后一路走了才恢复。
fn show_for_one_less(hiding: &mut usize, draw: impl FnOnce(bool) -> bool) {
    *hiding -= 1;
    if *hiding == 0 && !draw(true) {
        diag::warn!("host: cannot restore the system cursor");
    }
}

/// 判断现在用鼠标的是不是坐在这台电脑前的人：光标动了，而控制端最近没有操作鼠标。
/// 一直算到控制端下次操作鼠标为止。
#[derive(Default)]
struct LocalMouse {
    last_pos: Option<(i32, i32)>,
    active: bool,
}

impl LocalMouse {
    /// `since_remote` 是距离控制端最近一次操作鼠标多久，要在读到 `pos` 之后再取。
    fn update(&mut self, pos: (i32, i32), since_remote: Option<Duration>) -> bool {
        let moved = self.last_pos.replace(pos).is_some_and(|last| last != pos);
        if since_remote.is_some_and(|t| t < REMOTE_MOUSE_GRACE) {
            self.active = false;
        } else if moved {
            self.active = true;
        }
        self.active
    }
}

/// 存在期间系统不画光标，坐在这台电脑前的人也看不到。最后一个丢弃后恢复。
struct HiddenCursor {
    hiding: &'static Mutex<usize>,
    draw: fn(bool) -> bool,
}

impl HiddenCursor {
    fn new(hiding: &'static Mutex<usize>, draw: fn(bool) -> bool) -> Self {
        hide_for_one_more(&mut hiding.lock().unwrap_or_else(|e| e.into_inner()), draw);
        Self { hiding, draw }
    }
}

impl Drop for HiddenCursor {
    fn drop(&mut self) {
        show_for_one_less(&mut self.hiding.lock().unwrap_or_else(|e| e.into_inner()), self.draw);
    }
}

/// 单色光标重新描一遍时用的放大倍数：先放大这么多倍，在大图上把轮廓磨圆，再缩到实际显示的大小。
const REDRAW_UPSCALE: usize = 8;

/// 对一张 0～1 的灰度图做高斯模糊（图外当作 0）。
fn blur(src: &[f32], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    let radius = (sigma * 3.0).ceil() as isize;
    let kernel: Vec<f32> = (-radius..=radius).map(|d| (-((d * d) as f32) / (2.0 * sigma * sigma)).exp()).collect();
    let total: f32 = kernel.iter().sum();
    let pass = |input: &[f32], horizontal: bool| -> Vec<f32> {
        let mut out = vec![0f32; w * h];
        for y in 0..h as isize {
            for x in 0..w as isize {
                let mut acc = 0f32;
                for (k, weight) in kernel.iter().enumerate() {
                    let d = k as isize - radius;
                    let (sx, sy) = if horizontal { (x + d, y) } else { (x, y + d) };
                    if sx >= 0 && sy >= 0 && sx < w as isize && sy < h as isize {
                        acc += input[sy as usize * w + sx as usize] * weight;
                    }
                }
                out[y as usize * w + x as usize] = acc / total;
            }
        }
        out
    };
    pass(&pass(src, true), false)
}

/// 把图缩放到 `dw` x `dh`：每个目标像素取它盖住的那块区域的平均值（按透明度加权，透明像素的颜色不会渗进边缘）。
fn resample_area(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    const TAPS: usize = 6;
    let mut out = vec![0u8; dw * dh * 4];
    for y in 0..dh {
        for x in 0..dw {
            let mut acc = [0f64; 4];
            for ty in 0..TAPS {
                for tx in 0..TAPS {
                    let sx = ((x * TAPS + tx) * sw / (dw * TAPS)).min(sw - 1);
                    let sy = ((y * TAPS + ty) * sh / (dh * TAPS)).min(sh - 1);
                    let i = (sy * sw + sx) * 4;
                    let a = f64::from(src[i + 3]);
                    acc[0] += f64::from(src[i]) * a;
                    acc[1] += f64::from(src[i + 1]) * a;
                    acc[2] += f64::from(src[i + 2]) * a;
                    acc[3] += a;
                }
            }
            let o = (y * dw + x) * 4;
            if acc[3] > 0.0 {
                for c in 0..3 {
                    out[o + c] = (acc[c] / acc[3]).round() as u8;
                }
                out[o + 3] = (acc[3] / (TAPS * TAPS) as f64).round() as u8;
            }
        }
    }
    out
}

/// 把单色光标重新描成主机上实际显示的大小：轮廓平滑，黑边变细。
///
/// 单色光标只有 32 像素、没有半透明，直接放大的话边缘是一格一格的，1 像素的黑边也跟着放大成粗边
/// （公网实测：主机用"反色"指针样式时就是这样）。做法：
/// 1. 放大 8 倍，分成"整个形状"和"白色部分"两张图，各自模糊后再取阈值，一格一格的台阶就被磨成了斜线；
/// 2. 白色部分的阈值取低一点，让白色往外长半个原始像素，黑边就只剩原来一半粗；
/// 3. 按面积平均缩到目标大小，边缘得到半透明的过渡。
///
/// 结果的缩放比例是 100%，控制端不用再放大。
pub(crate) fn smooth_monochrome(shape: &CursorShape) -> CursorShape {
    let (w, h) = (usize::from(shape.width), usize::from(shape.height));
    let scale = f64::from(shape.scale_percent.max(100)) / 100.0;
    // 协议允许的最大边长
    let limit = 256usize;
    let dw = ((w as f64 * scale).round() as usize).clamp(1, limit);
    let dh = ((h as f64 * scale).round() as usize).clamp(1, limit);

    let up = REDRAW_UPSCALE;
    let (bw, bh) = (w * up, h * up);
    let mut solid = vec![0f32; bw * bh];
    let mut white = vec![0f32; bw * bh];
    for y in 0..bh {
        for x in 0..bw {
            let i = ((y / up) * w + x / up) * 4;
            if shape.rgba[i + 3] != 0 {
                solid[y * bw + x] = 1.0;
                if shape.rgba[i] > 127 {
                    white[y * bw + x] = 1.0;
                }
            }
        }
    }
    // 模糊半径是半个原始像素：刚好磨掉一格的台阶，又不会把尖角磨得太圆
    let sigma = up as f32 * 0.5;
    let solid = blur(&solid, bw, bh, sigma);
    let white = blur(&white, bw, bh, sigma);
    let mut big = vec![0u8; bw * bh * 4];
    for i in 0..bw * bh {
        if solid[i] <= 0.5 {
            continue;
        }
        // 白色往外长半个原始像素，但离形状边缘至少留半个原始像素的黑边
        let is_white = white[i] > 0.16 && solid[i] > 0.84;
        let v = if is_white { 255 } else { 0 };
        big[i * 4..i * 4 + 4].copy_from_slice(&[v, v, v, 255]);
    }
    CursorShape {
        width: dw as u16,
        height: dh as u16,
        hot_x: ((f64::from(shape.hot_x) * dw as f64 / w as f64).round() as usize).min(dw - 1) as u16,
        hot_y: ((f64::from(shape.hot_y) * dh as f64 / h as f64).round() as usize).min(dh - 1) as u16,
        scale_percent: 100,
        rgba: resample_area(&big, bw, bh, dw, dh),
        system: shape.system,
    }
}

/// 读取一个光标句柄的形状，另外返回它是不是单色光标。`outline` 见 [`compose_cursor`]。
/// 过大的光标（超过协议上限）返回 None。
fn read_cursor(hcursor: HCURSOR, outline: usize) -> Option<(CursorShape, bool)> {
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

        let monochrome = color.is_none();
        let (w, h, rgba) = match (color, mask) {
            (Some((w, h, color)), mask) => {
                let mask_px = mask.map(|m| m.2).unwrap_or_default();
                let has_alpha = color.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
                diag::log!("cursor: color cursor {w}x{h} {}", if has_alpha { "with alpha" } else { "with mask transparency" });
                (w, h, compose_cursor(Some(&color), &mask_px, w, h, outline))
            }
            (None, Some((w, h2, mask))) if h2 % 2 == 0 => {
                let h = h2 / 2;
                // 各类像素的个数：排查"光标颜色不对"时用（反色像素在控制端画成白色）
                let (mut black, mut white, mut inverted) = (0u32, 0u32, 0u32);
                for i in 0..w * h {
                    match (mask[i * 4] != 0, mask[(w * h + i) * 4] != 0) {
                        (false, false) => black += 1,
                        (false, true) => white += 1,
                        (true, true) => inverted += 1,
                        (true, false) => {}
                    }
                }
                diag::log!(
                    "cursor: mono cursor {w}x{h} black={black} white={white} inverted={inverted} system_cursor={:?}",
                    identify_system_cursor(hcursor)
                );
                (w, h, compose_cursor(None, &mask, w, h, outline))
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
            system: None,
        };
        shape.is_valid().then_some((shape, monochrome))
    }
}

/// 系统标准光标和它们在 Windows 里的编号（`IDC_*`）。主机和控制端共用这张表。
pub(crate) const SYSTEM_CURSOR_IDS: [(SystemCursor, u16); 14] = [
    (SystemCursor::Arrow, 32512),
    (SystemCursor::IBeam, 32513),
    (SystemCursor::Wait, 32514),
    (SystemCursor::Cross, 32515),
    (SystemCursor::UpArrow, 32516),
    (SystemCursor::SizeNwse, 32642),
    (SystemCursor::SizeNesw, 32643),
    (SystemCursor::SizeWe, 32644),
    (SystemCursor::SizeNs, 32645),
    (SystemCursor::SizeAll, 32646),
    (SystemCursor::No, 32648),
    (SystemCursor::Hand, 32649),
    (SystemCursor::AppStarting, 32650),
    (SystemCursor::Help, 32651),
];

/// 取一个系统标准光标的句柄（系统共享的，不能销毁）。
pub(crate) fn system_cursor_handle(which: SystemCursor) -> HCURSOR {
    let id = SYSTEM_CURSOR_IDS.iter().find(|(c, _)| *c == which).map_or(32512, |(_, id)| *id);
    // 标准光标用"整数资源号"来指定：把编号直接当作指针传进去
    unsafe { LoadCursorW(std::ptr::null_mut(), id as usize as *const u16) }
}

/// 一个光标句柄是不是系统标准光标之一。应用用标准光标时拿到的就是系统共享的那个句柄，比较句柄即可。
pub(crate) fn identify_system_cursor(hcursor: HCURSOR) -> Option<SystemCursor> {
    SYSTEM_CURSOR_IDS.iter().map(|(c, _)| *c).find(|c| system_cursor_handle(*c) == hcursor)
}

/// 系统标准光标在当前指针方案里用的文件，只认 Windows 自带的那些。
/// 系统服务会以 SYSTEM 身份打开它，不能让注册表里的路径指到别处。
fn system_cursor_file(which: SystemCursor) -> Option<PathBuf> {
    let name = match which {
        SystemCursor::Arrow => "Arrow",
        SystemCursor::IBeam => "IBeam",
        SystemCursor::Hand => "Hand",
        SystemCursor::Wait => "Wait",
        SystemCursor::AppStarting => "AppStarting",
        SystemCursor::Cross => "Crosshair",
        SystemCursor::SizeAll => "SizeAll",
        SystemCursor::SizeNs => "SizeNS",
        SystemCursor::SizeWe => "SizeWE",
        SystemCursor::SizeNwse => "SizeNWSE",
        SystemCursor::SizeNesw => "SizeNESW",
        SystemCursor::No => "No",
        SystemCursor::Help => "Help",
        SystemCursor::UpArrow => "UpArrow",
    };
    let (key, value) = (wide("Control Panel\\Cursors"), wide(name));
    let mut text = [0u16; 260];
    let mut len = size_of_val(&text) as u32;
    // 路径里的 %SystemRoot% 由系统展开
    let (rc, _) = read_user_registry(|root| unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            text.as_mut_ptr().cast(),
            &mut len,
        )
    });
    let end = text.iter().position(|c| *c == 0)?;
    let path = (rc == 0).then(|| PathBuf::from(String::from_utf16_lossy(&text[..end])))?;
    builtin_cursor_path(&path)
}

/// `path` 是系统自带的 `.cur` 文件时，返回可以直接打开的路径。
///
/// 返回的路径带 `\\?\` 前缀，系统按原样当文件找。不带时，`Cursors\NUL` 这样的名字会打开设备，
/// 有的系统上 `COM1.cur` 也会，而读串口、控制台会一直等下去。
fn builtin_cursor_path(path: &Path) -> Option<PathBuf> {
    let dir = Path::new(&std::env::var_os("SystemRoot")?).join("Cursors");
    let builtin = path.parent()?.as_os_str().eq_ignore_ascii_case(&dir)
        && path.extension()?.eq_ignore_ascii_case("cur");
    let mut verbatim = OsString::from(r"\\?\");
    verbatim.push(dir.join(path.file_name()?));
    builtin.then(|| verbatim.into())
}

/// 光标文件里有没有边长为 `side` 的图。没有时系统会拿别的尺寸硬拉伸。
fn cursor_file_has(file: &[u8], side: u8) -> bool {
    file.starts_with(&[0, 0, 2, 0])
        && file.get(4..6).is_some_and(|n| {
            let count = usize::from(u16::from_le_bytes([n[0], n[1]]));
            file[6..].as_chunks::<16>().0.iter().take(count).any(|entry| entry[0] == side)
        })
}

/// 用光标文件里的大图画出显示宽度为 `px` 的单色光标。
///
/// 显示器有缩放时，系统把 32 像素的单色光标硬拉伸到显示大小，黑边粗细不匀、台阶也不等宽，
/// [`smooth_monochrome`] 修不回来。大图缩小就没有这个问题，黑边补到显示出来约 1 像素宽。
fn redraw_from_file(path: &Path, px: u32) -> Option<CursorShape> {
    const SIDE: usize = 128;
    if !cursor_file_has(&std::fs::read(path).ok()?, SIDE as u8) {
        return None;
    }
    let name = wide(path.to_str()?);
    let side = SIDE as i32;
    let handle =
        unsafe { LoadImageW(std::ptr::null_mut(), name.as_ptr(), IMAGE_CURSOR, side, side, LR_LOADFROMFILE) };
    if handle.is_null() {
        return None;
    }
    let outline = (SIDE as f64 / f64::from(px.max(1))).round().clamp(1.0, 4.0) as usize;
    let big = read_cursor(handle, outline);
    unsafe { DestroyCursor(handle) };
    let (big, _) = big.filter(|(big, mono)| *mono && usize::from(big.width) == SIDE && usize::from(big.height) == SIDE)?;
    // 比大图还大时原样发，由控制端放大
    let side = (px as usize).clamp(1, SIDE);
    let hot = |v: u16| (usize::from(v) * side / SIDE) as u16;
    Some(CursorShape {
        width: side as u16,
        height: side as u16,
        hot_x: hot(big.hot_x),
        hot_y: hot(big.hot_y),
        scale_percent: (px as usize * 100 / side).min(1600) as u16,
        rgba: if side == SIDE { big.rgba } else { resample_area(&big.rgba, SIDE, SIDE, side, side) },
        system: None,
    })
}

/// 光标监视线程的句柄：丢弃后线程退出。
pub(crate) struct CursorWatcher {
    stop: Arc<AtomicBool>,
}

/// 只有系统成功返回、设置了 `CURSOR_SHOWING` 且光标句柄非空时才视为可见。
/// Unity 等游戏通过 `SetCursor(NULL)` 隐藏光标时，`CURSOR_SHOWING` 标志仍可能为 1。
fn cursor_is_showing(available: bool, flags: u32, hcursor: HCURSOR) -> bool {
    available && (flags & CURSOR_SHOWING != 0) && !hcursor.is_null()
}

impl Drop for CursorWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 启动光标监视线程：立刻发送当前状态，之后只在变化时发送。
pub(crate) fn watch_cursor(
    tx: mpsc::Sender<CursorUpdate>,
    position: Option<CursorPositionSender>,
) -> Option<CursorWatcher> {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let spawned = std::thread::Builder::new()
        .name("ggyc-cursor-watch".into())
        .spawn(move || {
            let (mut base, mut as_service) = cursor_base_size();
            let mut hidden: Option<HiddenCursor> = None;
            let mut local_mouse = LocalMouse::default();
            let mut sampled = std::time::Instant::now();
            let mut last_handle: usize = 0;
            let mut last_scale: u16 = 0;
            let mut custom_px = 0;
            let mut last_showing: Option<bool> = None;
            let mut next_position = std::time::Instant::now();
            while !thread_stop.load(Ordering::Relaxed) {
                // 跟到当前输入桌面，锁屏、UAC 确认框时也读得到那边的光标（只有 SYSTEM 身份切得过去）
                crate::desktop::follow_input_desktop(false);
                let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
                ci.cbSize = size_of::<CURSORINFO>() as u32;
                // 切到安全桌面时可能暂时读不到光标，先隐藏，避免停在上一桌面的位置。
                let available = unsafe { GetCursorInfo(&mut ci) } != 0;
                let showing = cursor_is_showing(available, ci.flags, ci.hCursor);
                if let Some(position) = &position
                    && std::time::Instant::now() >= next_position
                {
                    next_position = std::time::Instant::now() + POSITION_INTERVAL;
                    let point = showing.then_some((ci.ptScreenPos.x, ci.ptScreenPos.y));
                    position.send_if_modified(|old| {
                        let changed = *old != point;
                        *old = point;
                        changed
                    });
                }
                if available {
                    let handle = ci.hCursor as usize;
                    // 光标移到缩放比例不同的显示器上时，句柄不变但显示大小变了，也要重发
                    if sampled.elapsed() >= Duration::from_secs(2) {
                        (base, as_service) = cursor_base_size();
                        sampled = std::time::Instant::now();
                    }
                    let px = cursor_px_at(ci.ptScreenPos, base);
                    let scale = cursor_scale_percent(px);
                    if showing
                        && handle != 0
                        && (handle != last_handle || scale != last_scale)
                        && let Some((mut shape, monochrome)) = read_cursor(ci.hCursor, 1)
                    {
                        shape.scale_percent = scale;
                        shape.system = identify_system_cursor(ci.hCursor);
                        custom_px = if shape.system.is_some() { 0 } else { u32::from(shape.width.max(shape.height)) };
                        if monochrome {
                            shape = shape
                                .system
                                .and_then(|which| redraw_from_file(&system_cursor_file(which)?, px))
                                .map(|sharp| CursorShape { system: shape.system, ..sharp })
                                .unwrap_or_else(|| smooth_monochrome(&shape));
                        }
                        last_handle = handle;
                        last_scale = scale;
                        if tx.blocking_send(CursorUpdate::Shape(shape)).is_err() {
                            return;
                        }
                    }
                    let local = local_mouse
                        .update((ci.ptScreenPos.x, ci.ptScreenPos.y), crate::input::since_remote_mouse());
                    if (as_service && !local && drawn_into_desktop(px, custom_px)) != hidden.is_some() {
                        hidden = hidden.is_none().then(|| HiddenCursor::new(&HIDING, draw_system_cursor));
                    }
                    if last_showing != Some(showing) {
                        last_showing = Some(showing);
                        if tx.blocking_send(CursorUpdate::Visible(showing)).is_err() {
                            return;
                        }
                    }
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        });
    if let Err(err) = spawned {
        diag::warn!("host: 启动光标监视线程失败: {err}");
        return None;
    }
    Some(CursorWatcher { stop })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_cursors_are_the_ones_drawn_into_the_desktop() {
        assert!(!drawn_into_desktop(displayed_cursor_px(32, 168), 0)); // 默认大小，175% 缩放
        assert!(drawn_into_desktop(displayed_cursor_px(48, 168), 0)); // 第 2 档，175% 缩放
        assert!(drawn_into_desktop(32, 84)); // 远程的另一台电脑传来的大光标
        assert!(!drawn_into_desktop(32, 48));
    }

    #[test]
    fn moving_the_local_mouse_takes_over_until_the_controller_uses_it_again() {
        let ago = |ms| Some(Duration::from_millis(ms));
        let mut mouse = LocalMouse::default();
        // 刚连上、谁都没动：照旧藏着
        assert!(!mouse.update((10, 10), None));
        assert!(!mouse.update((10, 10), None));
        // 本机的人移到副屏，停下来以后也一直看得到
        assert!(mouse.update((-500, 2000), None));
        assert!(mouse.update((-500, 2000), None));
        // 控制端移动鼠标：重新藏起来，松手后光标不动就保持
        assert!(!mouse.update((300, 300), ago(0)));
        assert!(!mouse.update((310, 300), ago(100)));
        assert!(!mouse.update((310, 300), ago(5000)));
        // 本机的人又动了
        assert!(mouse.update((311, 300), ago(5008)));
        // 控制端只点击、没移动，也算它在用
        assert!(!mouse.update((311, 300), ago(0)));
    }

    #[test]
    fn cursor_is_restored_only_after_the_last_session() {
        let (mut hiding, calls) = (0, std::cell::RefCell::new(Vec::new()));
        let draw = |on| {
            calls.borrow_mut().push(on);
            true
        };
        hide_for_one_more(&mut hiding, draw);
        hide_for_one_more(&mut hiding, draw);
        show_for_one_less(&mut hiding, draw);
        assert_eq!(*calls.borrow(), [false]);
        show_for_one_less(&mut hiding, draw);
        assert_eq!(*calls.borrow(), [false, true]);
    }

    #[test]
    fn a_session_thread_that_dies_gives_up_its_share_of_the_hidden_cursor() {
        static HIDING: Mutex<usize> = Mutex::new(0);
        static CALLS: Mutex<Vec<bool>> = Mutex::new(Vec::new());
        fn draw(on: bool) -> bool {
            CALLS.lock().unwrap().push(on);
            true
        }
        let other = HiddenCursor::new(&HIDING, draw);
        let died = std::thread::spawn(|| {
            let _hidden = HiddenCursor::new(&HIDING, draw);
            // 不经 panic 钩子，免得测试输出里多一段堆栈
            std::panic::resume_unwind(Box::new(()));
        })
        .join();
        assert!(died.is_err());
        // 还有一路在控制：不能恢复，否则它会看到两个光标
        assert_eq!(*CALLS.lock().unwrap(), [false]);
        drop(other);
        assert_eq!(*CALLS.lock().unwrap(), [false, true]);
    }

    /// 只保证接口调得通、发给控制端的形状和显隐照样读得到。画面里还有没有光标要靠截屏看。
    #[test]
    #[ignore = "会让本机的鼠标指针消失约 1 秒"]
    fn hidden_cursor_is_still_readable() {
        // 每路会话各有一个线程，前一个退出后，后一个仍要藏得住
        for _ in 0..2 {
            let ok = std::thread::spawn(|| (draw_system_cursor(false), draw_system_cursor(true))).join().unwrap();
            assert_eq!(ok, (true, true));
        }
        let read = || unsafe {
            let mut ci: CURSORINFO = std::mem::zeroed();
            ci.cbSize = size_of::<CURSORINFO>() as u32;
            (GetCursorInfo(&mut ci) != 0).then_some((ci.flags, ci.hCursor as usize))
        };
        // 有人正在用这台电脑时指针会变形状，打字时会消失：等它显示出来再试，前后一致的那次才算
        let mut tried = 0;
        for _ in 0..200 {
            std::thread::sleep(Duration::from_millis(100));
            let before = read();
            if before.is_none_or(|(flags, _)| flags != CURSOR_SHOWING) {
                continue;
            }
            tried += 1;
            let hidden = HiddenCursor::new(&HIDING, draw_system_cursor);
            std::thread::sleep(Duration::from_millis(50));
            let during = read();
            drop(hidden);
            if during == before {
                return;
            }
        }
        panic!("试了 {tried} 次都没读到原来的光标；0 次说明指针一直没显示，动一下鼠标再跑");
    }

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
        let out = compose_cursor(None, &mask, w, h, 1);
        assert_eq!(&out[0..4], &[0, 0, 0, 255]); // 黑
        assert_eq!(&out[4..8], &[255, 255, 255, 255]); // 白
        // 透明像素紧挨着反色像素 → 补成黑边
        assert_eq!(&out[8..12], &[0, 0, 0, 255]);
        assert_eq!(&out[12..16], &[255, 255, 255, 255]); // 反色画成白
    }

    #[test]
    fn color_cursor_uses_own_alpha_or_falls_back_to_mask() {
        // 自带透明度：BGRA → RGBA，透明度原样保留
        let color = [10u8, 20, 30, 128, 1, 2, 3, 0];
        let out = compose_cursor(Some(&color), &[], 2, 1, 1);
        assert_eq!(out, vec![30, 20, 10, 128, 3, 2, 1, 0]);

        // 不带透明度：掩码为白的像素透明，其余不透明
        let color = [10u8, 20, 30, 0, 1, 2, 3, 0];
        let mask = [0u8, 0, 0, 0, 255, 255, 255, 0];
        let out = compose_cursor(Some(&color), &mask, 2, 1, 1);
        assert_eq!(out, vec![30, 20, 10, 255, 3, 2, 1, 0]);
    }

    #[test]
    fn displayed_size_follows_pointer_setting_and_monitor_scale() {
        assert_eq!(displayed_cursor_px(32, 96), 32); // 默认大小，100% 缩放
        assert_eq!(displayed_cursor_px(32, 144), 48); // 默认大小，150% 缩放
        assert_eq!(displayed_cursor_px(48, 168), 84); // 第 2 档，175% 缩放
        assert!((16..=512).contains(&cursor_base_size().0));
    }

    /// 单色光标按主机上的显示大小重新生成：尺寸、热点跟着放大，边缘出现半透明的过渡像素。
    #[test]
    fn monochrome_cursor_is_resized_with_smooth_edges() {
        // 16x16，左上到右下一个黑色三角形
        let (w, h) = (16usize, 16usize);
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..=y {
                rgba[(y * w + x) * 4 + 3] = 255;
            }
        }
        let shape = CursorShape { width: 16, height: 16, hot_x: 8, hot_y: 4, scale_percent: 150, rgba, system: None };
        let out = smooth_monochrome(&shape);
        assert_eq!((out.width, out.height, out.scale_percent), (24, 24, 100));
        assert_eq!((out.hot_x, out.hot_y), (12, 6));
        assert!(out.is_valid());
        let alphas: Vec<u8> = out.rgba.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
        assert!(alphas.contains(&255) && alphas.contains(&0));
        assert!(alphas.iter().any(|&a| a > 0 && a < 255), "斜边应该有半透明的过渡像素");
    }

    /// 系统自带的反色箭头按 150% 生成（光标文件不存在就跳过）。
    #[test]
    fn smooths_the_system_inverted_arrow() {
        let path = wide("C:\\Windows\\Cursors\\arrow_i.cur");
        let handle = unsafe { LoadImageW(std::ptr::null_mut(), path.as_ptr(), IMAGE_CURSOR, 32, 32, LR_LOADFROMFILE) };
        if handle.is_null() {
            return;
        }
        let (mut shape, monochrome) = read_cursor(handle, 1).expect("读取反色箭头失败");
        assert!(monochrome);
        shape.scale_percent = 150;
        let out = smooth_monochrome(&shape);
        assert_eq!((out.width, out.height), (48, 48));
    }

    /// 系统自带的反色手形从大图缩小：手指之间的分隔线还在，左右两边的黑边一样粗。
    #[test]
    fn system_monochrome_cursor_is_redrawn_from_the_large_image() {
        let path = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("Cursors\\aero_link_i.cur");
        if !path.exists() {
            return;
        }
        let path = builtin_cursor_path(&path).unwrap();
        for px in [32u32, 48, 84, 128, 200] {
            let out = redraw_from_file(&path, px).unwrap();
            let side = px.min(128) as usize;
            assert!(out.is_valid());
            assert_eq!((usize::from(out.width), usize::from(out.height)), (side, side));
            // 原样大小时不重新采样，结果要和采样一遍相同
            if side == 128 {
                assert_eq!(out.rgba, resample_area(&out.rgba, side, side, side, side));
            }
            assert!((u32::from(out.scale_percent) * side as u32 / 100).abs_diff(px) <= 1);
            assert_eq!(usize::from(out.hot_x), 25 * side / 128);
            // 一行里黑色的总量，按显示像素算
            let ink = |row: usize, cols: std::ops::Range<usize>| -> f64 {
                cols.map(|x| {
                    let p = &out.rgba[(row * side + x) * 4..][..4];
                    f64::from(255 - p[0]) * f64::from(p[3]) / 65025.0
                })
                .sum()
            };
            // 食指根部那一行只有左右两条竖边，中点在白色里；再往左是拇指，不算
            let (row, middle) = (side * 44 / 128, side * 42 / 128);
            assert_eq!(out.rgba[(row * side + middle) * 4..][..4], [255; 4]);
            let (left, right) = (ink(row, side * 16 / 128..middle), ink(row, middle..side));
            assert!(left > 0.5 && right > 0.5 && left / right < 1.8 && right / left < 1.8, "{px}: {left} {right}");
            // 食指右边三条分隔线，加上最右边的边
            let fingers = side * 30 / 128;
            let dark: Vec<bool> = (side * 22 / 128..side)
                .map(|x| {
                    let p = &out.rgba[(fingers * side + x) * 4..][..4];
                    p[3] > 100 && p[0] < 190
                })
                .collect();
            let lines = dark.windows(2).filter(|w| !w[0] && w[1]).count();
            assert_eq!(lines, 4, "{px}");
        }
    }

    #[test]
    fn only_builtin_cursor_files_are_opened() {
        let root = std::env::var("SystemRoot").unwrap();
        let opened = |name: &str| builtin_cursor_path(Path::new(&format!("{root}\\cursors\\{name}")));
        assert_eq!(opened("arrow_i.CUR").unwrap(), Path::new(&format!(r"\\?\{root}\Cursors\arrow_i.CUR")));
        // 设备名、上级目录和其他类型的文件都不打开
        for name in ["NUL", "CON", "COM1", "..", ".", ".cur", "", "aero_busy.ani", "arrow_i.cur."] {
            assert_eq!(opened(name), None, "{name}");
        }
        // 设备名加上扩展名时只会当普通文件找，找不到就算了
        for name in ["NUL.cur", "CON.cur", "COM1.cur"] {
            assert!(std::fs::read(opened(name).unwrap()).is_err(), "{name}");
        }
        for path in [
            format!("{root}\\Cursors\\..\\arrow_i.cur"),
            format!("{root}\\Cursors\\sub\\arrow_i.cur"),
            "\\\\server\\share\\arrow_i.cur".into(),
            "arrow_i.cur".into(),
            String::new(),
        ] {
            assert_eq!(builtin_cursor_path(Path::new(&path)), None, "{path}");
        }
        // 只有 32 像素的文件不能用
        let file = |side| [&[0, 0, 2, 0, 1, 0, side, side][..], &[0; 14]].concat();
        assert!(cursor_file_has(&file(128), 128));
        assert!(!cursor_file_has(&file(32), 128));
        assert!(!cursor_file_has(&[0, 0, 2, 0], 128) && !cursor_file_has(&[], 128));
    }

    /// 标准光标都认得出来，而且各不相同。
    #[test]
    fn standard_cursors_are_identified_by_handle() {
        for (which, _) in SYSTEM_CURSOR_IDS {
            let handle = system_cursor_handle(which);
            assert!(!handle.is_null(), "{which:?} 没有加载出来");
            assert_eq!(identify_system_cursor(handle), Some(which));
        }
        assert_eq!(identify_system_cursor(std::ptr::null_mut()), None);
    }

    #[test]
    fn reads_the_current_system_cursor() {
        let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
        ci.cbSize = size_of::<CURSORINFO>() as u32;
        if unsafe { GetCursorInfo(&mut ci) } == 0 || ci.hCursor.is_null() {
            return; // 没有交互式桌面（例如 CI），跳过
        }
        let (shape, _) = read_cursor(ci.hCursor, 1).expect("读取当前光标失败");
        assert!(shape.is_valid());
        assert!(shape.rgba.as_chunks::<4>().0.iter().any(|p| p[3] != 0), "光标不应完全透明");
        assert!(shape.hot_x < shape.width && shape.hot_y < shape.height);
    }

    #[test]
    fn cursor_is_hidden_when_handle_is_null_or_unavailable() {
        let fake = 1usize as HCURSOR;
        assert!(cursor_is_showing(true, CURSOR_SHOWING, fake));
        assert!(!cursor_is_showing(true, CURSOR_SHOWING, std::ptr::null_mut()));
        assert!(!cursor_is_showing(true, 0, fake));
        assert!(!cursor_is_showing(false, CURSOR_SHOWING, fake));
    }
}
