//! Windows 零阻塞双向剪贴板引擎：独立 STA `HWND_MESSAGE` 线程、延迟呈现、焦点边界与防冲突。
//!
//! - 主控端使用进程级单例 [`ControllerClipboardHub`]，按会话 ID 隔离，遵守焦点边界
//!   （远端复制不立即写本机占位，失焦切回本机才写入，减少惊动微信/豆包输入法与 `Win+V`）。
//! - 被控端使用每会话独立的 [`WinHostClipboardSession`]，绑定 `Default` 桌面，
//!   锁屏/UAC/切换用户时立即暂停并取消在途请求，恢复后不补发旧内容。
//! - 绝不在 `WM_RENDERFORMAT` / `WM_RENDERALLFORMATS` 中等待网络；取回后只在占位仍归自己时补写，
//!   用户新复制始终优先。
//! - 状态机测试通过 [`ClipboardOs`] trait 使用内存假实现，真实 Win32 行为在独立窗口站的子进程里测，
//!   绝不污染开发者剪贴板。

use std::{
    borrow::Cow,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    io::Cursor,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use stream_client::clipboard::{ClientClipboardEvent, ClientClipboardSession};
use stream_host::{HostClipboardEvent, HostClipboardSession};
use stream_proto::clipboard::{
    ClipboardErrorCode, ClipboardFormat, ClipboardPayload,
    MAX_CLIPBOARD_IMAGE_DECODED_BYTES, MAX_CLIPBOARD_IMAGE_DIM, MAX_CLIPBOARD_IMAGE_WIRE_BYTES,
    MAX_CLIPBOARD_TEXT_BYTES, RecentHashCache, content_hash,
};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM},
    System::{
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
            GetClipboardOwner, GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
            RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock},
    },
    UI::WindowsAndMessaging::*,
};

const CF_DIB: u32 = 8;
const CF_UNICODETEXT: u32 = 13;
const CF_HDROP: u32 = 15;
const CF_DIBV5: u32 = 17;

const WM_CLIPBOARDUPDATE: u32 = 0x031D;
const WM_RENDERFORMAT: u32 = 0x0305;
const WM_RENDERALLFORMATS: u32 = 0x0306;
const WM_DESTROYCLIPBOARD: u32 = 0x0307;

const WM_APP_RUN_CMD: u32 = WM_APP + 40;
const WM_APP_STOP: u32 = WM_APP + 41;

const TIMER_DEBOUNCE: usize = 1;
const TIMER_DESKTOP: usize = 2;
const TIMER_WRITE: usize = 3;

const DEBOUNCE_MS: u32 = 40;
const DESKTOP_CHECK_MS: u32 = 250;
/// 剪贴板被其他程序占用时，隔这么久再查一次变化，之后每次加倍。
const BUSY_RETRY_MS: u32 = 200;
/// 连续这么多次都查不到就放弃（共约 13 秒），等下一次变化通知。锁屏或程序卡住时可能一直打不开。
const BUSY_RETRY_MAX: u32 = 6;
/// 远端复制后立刻切回本机时，通知可能比失焦晚到，这段时间内到达仍写入本机。
const LATE_OFFER_GRACE: Duration = Duration::from_secs(1);
const MAX_HASH_PRECOMPUTE_BYTES: usize = 256 * 1024;
const OPEN_RETRY_DELAYS_MS: [u64; 4] = [10, 15, 25, 30];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FormatFlags {
    pub has_text: bool,
    pub has_image: bool,
    pub has_hdrop: bool,
    pub has_exclude: bool,
    pub has_internal: bool,
    /// 写入方要求不记入系统剪贴板历史（Win+V）
    pub no_history: bool,
}

impl FormatFlags {
    /// 可以同步的格式，只有文件时为空。看图软件和浏览器复制图片时会同时放入图片和文件路径，
    /// 这时只同步图片，伴随的文字多半是本机路径。
    pub fn supported_formats(self) -> Vec<ClipboardFormat> {
        let mut out = Vec::new();
        if self.has_text && !self.has_hdrop {
            out.push(ClipboardFormat::Text);
        }
        if self.has_image {
            out.push(ClipboardFormat::Image);
        }
        out
    }
}

pub(crate) enum RawImage {
    Png(Vec<u8>),
    Dib(Vec<u8>),
}

/// 剪贴板底层操作系统操作抽象（生产用 Win32，测试用内存假实现）。
pub(crate) trait ClipboardOs: Send {
    fn sequence_number(&self) -> u32;
    fn inspect_formats(&self) -> Option<FormatFlags>;
    fn read_text_utf8(&self) -> Result<String, (ClipboardErrorCode, String)>;
    fn read_image_raw(&self) -> Result<RawImage, (ClipboardErrorCode, String)>;
    /// 清空剪贴板并写入延迟呈现占位。
    fn write_placeholder(&mut self, formats: &[ClipboardFormat]) -> bool;
    /// 占位仍归自己时换成真实内容，`formats` 中还没取到的格式继续占位；`record` 为是否允许记入
    /// 系统剪贴板历史（Win+V）。`contents` 是 `filled` 转成的 [`system_formats`]。
    /// 剪贴板已被别人改写则返回 `false`。
    fn fill_placeholder(
        &mut self,
        formats: &[ClipboardFormat],
        filled: &[ClipboardPayload],
        contents: &[SystemFormat],
        record: bool,
    ) -> bool;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct RegisteredFormats {
    png: u32,
    internal: u32,
    can_history: u32,
    can_cloud: u32,
    exclude_monitor: u32,
    viewer_ignore: u32,
}

impl RegisteredFormats {
    fn get() -> &'static Self {
        static FMTS: OnceLock<RegisteredFormats> = OnceLock::new();
        FMTS.get_or_init(|| unsafe {
            let reg = |name: &str| RegisterClipboardFormatW(wide(name).as_ptr());
            Self {
                png: reg("PNG"),
                internal: reg("GGYC.Internal"),
                can_history: reg("CanIncludeInClipboardHistory"),
                can_cloud: reg("CanUploadToCloudClipboard"),
                exclude_monitor: reg("ExcludeClipboardContentFromMonitorProcessing"),
                viewer_ignore: reg("Clipboard Viewer Ignore"),
            }
        })
    }
}

struct ClipboardGuard;

impl ClipboardGuard {
    fn open_with_backoff(hwnd: HWND) -> Option<Self> {
        unsafe {
            if OpenClipboard(hwnd) != 0 {
                return Some(Self);
            }
        }
        for delay_ms in OPEN_RETRY_DELAYS_MS {
            std::thread::sleep(Duration::from_millis(delay_ms));
            unsafe {
                if OpenClipboard(hwnd) != 0 {
                    return Some(Self);
                }
            }
        }
        None
    }
}

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

/// 调用时剪贴板已经由本线程打开。
pub(crate) unsafe fn set_global_bytes(format: u32, bytes: &[u8]) -> bool {
    unsafe {
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
        if hmem.is_null() {
            return false;
        }
        let ptr = GlobalLock(hmem).cast::<u8>();
        if ptr.is_null() {
            GlobalFree(hmem);
            return false;
        }
        if !bytes.is_empty() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
        } else {
            *ptr = 0;
        }
        GlobalUnlock(hmem);
        if SetClipboardData(format, hmem as HANDLE).is_null() {
            GlobalFree(hmem);
            return false;
        }
        true
    }
}

/// 标明内容由本程序写入，并限制谁可以读走。
///
/// 占位期间不让剪贴板历史来读，否则一复制就会触发传输。取到内容后可以放行 Win+V（`record`），
/// 但始终不上传云剪贴板，也请第三方剪贴板工具忽略，免得它们改写后又传回对端。
unsafe fn set_markers(fmts: &RegisteredFormats, record: bool) {
    let zero = 0u32.to_le_bytes();
    let restrict = if record { [fmts.viewer_ignore, 0] } else { [fmts.can_history, fmts.exclude_monitor] };
    for format in [fmts.internal, fmts.can_cloud].into_iter().chain(restrict) {
        if format != 0 {
            unsafe { set_global_bytes(format, &zero) };
        }
    }
}

/// 剪贴板已打开时，为各格式登记“用到时再给内容”的占位。
unsafe fn set_delayed(formats: impl Iterator<Item = ClipboardFormat>) {
    let png = RegisteredFormats::get().png;
    for format in formats {
        unsafe {
            match format {
                ClipboardFormat::Text => {
                    SetClipboardData(CF_UNICODETEXT, null_mut());
                }
                ClipboardFormat::Image => {
                    SetClipboardData(CF_DIB, null_mut());
                    if png != 0 {
                        SetClipboardData(png, null_mut());
                    }
                }
            }
        }
    }
}

unsafe fn read_global_bytes(format: u32, max_bytes: usize) -> Result<Vec<u8>, (ClipboardErrorCode, String)> {
    unsafe {
        let handle = GetClipboardData(format);
        if handle.is_null() {
            return Err((ClipboardErrorCode::Stale, "剪贴板内容已变更".into()));
        }
        let hmem = handle as HGLOBAL;
        let size = GlobalSize(hmem);
        if size == 0 {
            return Err((ClipboardErrorCode::Stale, "剪贴板内容为空".into()));
        }
        if size > max_bytes {
            return Err((ClipboardErrorCode::TooLarge, "剪贴板内容超过上限".into()));
        }
        let ptr = GlobalLock(hmem).cast::<u8>();
        if ptr.is_null() {
            return Err((ClipboardErrorCode::Busy, "剪贴板忙，请稍后重试".into()));
        }
        let slice = std::slice::from_raw_parts(ptr, size);
        let out = slice.to_vec();
        GlobalUnlock(hmem);
        Ok(out)
    }
}

/// 一个系统格式的编号和内容。
type SystemFormat<'a> = (u32, Cow<'a, [u8]>);

/// 转成要写入的各个系统格式。解码较慢，在打开剪贴板之前做完。
fn system_formats(payload: &ClipboardPayload) -> Vec<SystemFormat<'_>> {
    match payload {
        ClipboardPayload::Text(text) => {
            vec![(CF_UNICODETEXT, wide(text).into_iter().flat_map(u16::to_ne_bytes).collect::<Vec<_>>().into())]
        }
        ClipboardPayload::ImagePng(png) => {
            let mut out = Vec::new();
            if let Ok(dib) = png_to_dib(png) {
                out.push((CF_DIB, dib.into()));
            }
            let png_format = RegisteredFormats::get().png;
            if png_format != 0 {
                out.push((png_format, png.into()));
            }
            out
        }
    }
}

struct Win32ClipboardOs {
    hwnd: HWND,
}

unsafe impl Send for Win32ClipboardOs {}

impl ClipboardOs for Win32ClipboardOs {
    fn sequence_number(&self) -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    fn inspect_formats(&self) -> Option<FormatFlags> {
        let fmts = RegisteredFormats::get();
        let _guard = ClipboardGuard::open_with_backoff(self.hwnd)?;
        unsafe {
            let has = |f: u32| f != 0 && IsClipboardFormatAvailable(f) != 0;
            let refuses_history = has(fmts.can_history)
                && read_global_bytes(fmts.can_history, 64).is_ok_and(|v| v.starts_with(&0u32.to_le_bytes()));
            Some(FormatFlags {
                has_text: has(CF_UNICODETEXT),
                has_image: has(fmts.png) || has(CF_DIB) || has(CF_DIBV5),
                has_hdrop: has(CF_HDROP),
                has_exclude: has(fmts.exclude_monitor) || has(fmts.viewer_ignore),
                has_internal: has(fmts.internal),
                no_history: has(fmts.exclude_monitor) || refuses_history,
            })
        }
    }

    fn read_text_utf8(&self) -> Result<String, (ClipboardErrorCode, String)> {
        let _guard = ClipboardGuard::open_with_backoff(self.hwnd)
            .ok_or_else(|| (ClipboardErrorCode::Busy, "剪贴板忙，请稍后重试".into()))?;
        let raw = unsafe { read_global_bytes(CF_UNICODETEXT, MAX_CLIPBOARD_TEXT_BYTES * 2 + 2)? };
        drop(_guard);
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|c| u16::from_ne_bytes([c[0], c[1]]))
            .take_while(|&u| u != 0)
            .collect();
        let text = String::from_utf16_lossy(&units);
        if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
            return Err((ClipboardErrorCode::TooLarge, "剪贴板文本超过上限（4 MB）".into()));
        }
        Ok(text)
    }

    fn read_image_raw(&self) -> Result<RawImage, (ClipboardErrorCode, String)> {
        let fmts = RegisteredFormats::get();
        let _guard = ClipboardGuard::open_with_backoff(self.hwnd)
            .ok_or_else(|| (ClipboardErrorCode::Busy, "剪贴板忙，请稍后重试".into()))?;
        unsafe {
            if fmts.png != 0 && IsClipboardFormatAvailable(fmts.png) != 0 {
                let bytes = read_global_bytes(fmts.png, MAX_CLIPBOARD_IMAGE_WIRE_BYTES)?;
                return Ok(RawImage::Png(bytes));
            }
            if IsClipboardFormatAvailable(CF_DIB) != 0 {
                let bytes = read_global_bytes(CF_DIB, MAX_CLIPBOARD_IMAGE_DECODED_BYTES + 1024)?;
                return Ok(RawImage::Dib(bytes));
            }
            if IsClipboardFormatAvailable(CF_DIBV5) != 0 {
                let bytes = read_global_bytes(CF_DIBV5, MAX_CLIPBOARD_IMAGE_DECODED_BYTES + 1024)?;
                return Ok(RawImage::Dib(bytes));
            }
        }
        Err((ClipboardErrorCode::UnsupportedFormat, "剪贴板中没有可用图片".into()))
    }

    fn write_placeholder(&mut self, formats: &[ClipboardFormat]) -> bool {
        let Some(_guard) = ClipboardGuard::open_with_backoff(self.hwnd) else { return false };
        unsafe {
            // 旧占位也是自己写的时候，这里会同步回调本窗口的 WM_DESTROYCLIPBOARD
            if EmptyClipboard() == 0 {
                return false;
            }
            set_delayed(formats.iter().copied());
            set_markers(RegisteredFormats::get(), false);
        }
        true
    }

    fn fill_placeholder(
        &mut self,
        formats: &[ClipboardFormat],
        filled: &[ClipboardPayload],
        contents: &[SystemFormat],
        record: bool,
    ) -> bool {
        let Some(_guard) = ClipboardGuard::open_with_backoff(self.hwnd) else { return false };
        unsafe {
            // 打开期间别人改不了，归属仍是自己就说明用户没有复制新内容
            if GetClipboardOwner() != self.hwnd {
                return false;
            }
            // 占位上的“不记入历史”标记只有清空才能去掉
            if EmptyClipboard() == 0 {
                return false;
            }
            let mut ok = false;
            for (format, bytes) in contents {
                ok |= set_global_bytes(*format, bytes);
            }
            set_delayed(formats.iter().copied().filter(|f| filled.iter().all(|p| p.format() != *f)));
            set_markers(RegisteredFormats::get(), record);
            ok
        }
    }
}

// ---------- 图像编解码（纯 Rust，在剪贴板线程上执行，绝不持剪贴板锁） ----------

fn channel_shift_and_scale(mask: u32) -> Option<(u32, u32)> {
    if mask == 0 {
        return None;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    if max_val == 0 {
        return None;
    }
    Some((shift, max_val))
}

/// 将 Windows `CF_DIB` / `CF_DIBV5` 解码为自顶向下的 RGBA（支持 24/32 位、`BI_RGB` 与 `BI_BITFIELDS`）。
fn dib_to_rgba(dib: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    if dib.len() < 40 {
        bail!("DIB 头部过短");
    }
    let header_size = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    if header_size < 40 || header_size > dib.len() {
        bail!("无效的 DIB 头部长度: {header_size}");
    }
    let width_i = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]);
    let height_i = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]);
    let bit_count = u16::from_le_bytes([dib[14], dib[15]]);
    let compression = u32::from_le_bytes([dib[16], dib[17], dib[18], dib[19]]);

    if width_i <= 0 || height_i == 0 {
        bail!("无效的 DIB 尺寸: {width_i}x{height_i}");
    }
    let top_down = height_i < 0;
    let width = width_i as u32;
    let height = height_i.unsigned_abs();
    if width > MAX_CLIPBOARD_IMAGE_DIM || height > MAX_CLIPBOARD_IMAGE_DIM {
        bail!("剪贴板图片尺寸超出上限: {width}x{height}");
    }
    if bit_count != 24 && bit_count != 32 {
        bail!("不支持的 DIB 位深: {bit_count}");
    }

    let (pixel_offset, r_mask, g_mask, b_mask, a_mask) = match compression {
        0 => (header_size, 0x00FF_0000u32, 0x0000_FF00u32, 0x0000_00FFu32, 0u32), // BI_RGB
        3 => {
            // BI_BITFIELDS
            let mask_base = if header_size >= 52 { 40 } else { header_size };
            if mask_base + 12 > dib.len() {
                bail!("BI_BITFIELDS 掩码越界");
            }
            let r = u32::from_le_bytes(dib[mask_base..mask_base + 4].try_into()?);
            let g = u32::from_le_bytes(dib[mask_base + 4..mask_base + 8].try_into()?);
            let b = u32::from_le_bytes(dib[mask_base + 8..mask_base + 12].try_into()?);
            let a = if header_size >= 56 && mask_base + 16 <= dib.len() {
                u32::from_le_bytes(dib[mask_base + 12..mask_base + 16].try_into()?)
            } else {
                0
            };
            let offset = if header_size >= 52 { header_size } else { mask_base + 12 };
            (offset, r, g, b, a)
        }
        other => bail!("不支持的 DIB 压缩方式: {other}"),
    };

    let bytes_per_px = usize::from(bit_count) / 8;
    let stride = (width as usize)
        .checked_mul(bytes_per_px)
        .and_then(|s| s.checked_add(3))
        .map(|s| s & !3)
        .context("DIB 行步长溢出")?;
    let expected_src = stride.checked_mul(height as usize).context("DIB 数据大小溢出")?;
    if expected_src > MAX_CLIPBOARD_IMAGE_DECODED_BYTES {
        bail!("剪贴板图片原始大小超出上限");
    }
    if pixel_offset + expected_src > dib.len() {
        bail!("DIB 像素数据不完整");
    }

    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .context("RGBA 大小溢出")?;
    if rgba_len > MAX_CLIPBOARD_IMAGE_DECODED_BYTES {
        bail!("剪贴板图片解码大小超出上限");
    }
    let mut rgba = vec![0u8; rgba_len];
    let src = &dib[pixel_offset..pixel_offset + expected_src];

    let rs = channel_shift_and_scale(r_mask);
    let gs = channel_shift_and_scale(g_mask);
    let bs = channel_shift_and_scale(b_mask);
    let as_ = channel_shift_and_scale(a_mask);

    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        let row = &src[src_y * stride..src_y * stride + width as usize * bytes_per_px];
        let dst_row = &mut rgba[y * width as usize * 4..(y + 1) * width as usize * 4];
        if bit_count == 24 && compression == 0 {
            for x in 0..width as usize {
                let s = &row[x * 3..x * 3 + 3];
                let d = &mut dst_row[x * 4..x * 4 + 4];
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
        } else if bit_count == 32 && compression == 0 {
            for x in 0..width as usize {
                let s = &row[x * 4..x * 4 + 4];
                let d = &mut dst_row[x * 4..x * 4 + 4];
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
        } else if bit_count == 32 {
            let (Some((rsh, rm)), Some((gsh, gm)), Some((bsh, bm))) = (rs, gs, bs) else {
                bail!("无效的 BI_BITFIELDS 通道掩码");
            };
            let norm = |v: u32, max_v: u32| -> u8 { ((u64::from(v) * 255) / u64::from(max_v)) as u8 };
            for x in 0..width as usize {
                let px = u32::from_le_bytes(row[x * 4..x * 4 + 4].try_into()?);
                let d = &mut dst_row[x * 4..x * 4 + 4];
                d[0] = norm((px & r_mask) >> rsh, rm);
                d[1] = norm((px & g_mask) >> gsh, gm);
                d[2] = norm((px & b_mask) >> bsh, bm);
                d[3] = match as_ {
                    Some((ash, am)) => norm((px & a_mask) >> ash, am),
                    None => 255,
                };
            }
        } else {
            bail!("不支持的 24 位 BI_BITFIELDS DIB");
        }
    }
    Ok((width, height, rgba))
}

/// 将 Windows `CF_DIB` / `CF_DIBV5` 无损编码为 PNG。
pub(crate) fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
    let (width, height, rgba) = dib_to_rgba(dib)?;
    let mut out = Vec::new();
    {
        let opaque = rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255);
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(if opaque { png::ColorType::Rgb } else { png::ColorType::Rgba });
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header().context("写入 PNG 头失败")?;
        if opaque {
            // 照片和截图都不透明，去掉透明通道能明显变小
            let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|px| [px[0], px[1], px[2]]).collect();
            writer.write_image_data(&rgb).context("编码 PNG 失败")?;
        } else {
            writer.write_image_data(&rgba).context("编码 PNG 失败")?;
        }
    }
    if out.len() > MAX_CLIPBOARD_IMAGE_WIRE_BYTES {
        bail!("编码后的 PNG 图片超出上限");
    }
    Ok(out)
}

/// 把自上而下、每像素 `N` 字节的图按自底向上写进 32 位的 `dst`。
fn flip_to_bgra<const N: usize>(dst: &mut [u8], src: &[u8], width: usize, bgra: impl Fn([u8; N]) -> [u8; 4]) {
    for (dst_row, src_row) in dst.chunks_exact_mut(width * 4).rev().zip(src.chunks_exact(width * N)) {
        for (out, pixel) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(src_row.as_chunks::<N>().0) {
            *out = bgra(*pixel);
        }
    }
}

/// 将 PNG 无损解码为 32-bit 自底向上 BGRA `CF_DIB`（先校验头尺寸与解码预算）。
pub(crate) fn png_to_dib(png_bytes: &[u8]) -> Result<Vec<u8>> {
    if png_bytes.len() > MAX_CLIPBOARD_IMAGE_WIRE_BYTES {
        bail!("PNG 图片超出上限");
    }
    let mut decoder = png::Decoder::new(Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().context("读取 PNG 信息失败")?;
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    if width == 0 || height == 0 || width > MAX_CLIPBOARD_IMAGE_DIM || height > MAX_CLIPBOARD_IMAGE_DIM {
        bail!("PNG 图片尺寸无效或超出上限: {width}x{height}");
    }
    let out_size = reader.output_buffer_size().context("PNG 输出缓冲大小溢出")?;
    if out_size > MAX_CLIPBOARD_IMAGE_DECODED_BYTES {
        bail!("PNG 解码后超出大小上限");
    }
    let rgba_size = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .context("DIB 尺寸溢出")?;
    if rgba_size > MAX_CLIPBOARD_IMAGE_DECODED_BYTES {
        bail!("DIB 尺寸超出上限");
    }

    let mut buf = vec![0u8; out_size];
    let frame_info = reader.next_frame(&mut buf).context("解码 PNG 像素失败")?;
    let src = &buf[..frame_info.buffer_size()];
    let mut dib = vec![0u8; 40 + rgba_size];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&(width as i32).to_le_bytes());
    dib[8..12].copy_from_slice(&(height as i32).to_le_bytes()); // 正数 = 自底向上
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[20..24].copy_from_slice(&(rgba_size as u32).to_le_bytes());

    let (pixels, w) = (&mut dib[40..], width as usize);
    match frame_info.color_type {
        png::ColorType::Rgba => flip_to_bgra(pixels, src, w, |[r, g, b, a]| [b, g, r, a]),
        png::ColorType::Rgb => flip_to_bgra(pixels, src, w, |[r, g, b]| [b, g, r, 255]),
        png::ColorType::Grayscale => flip_to_bgra(pixels, src, w, |[v]| [v, v, v, 255]),
        png::ColorType::GrayscaleAlpha => flip_to_bgra(pixels, src, w, |[v, a]| [v, v, v, a]),
        other => bail!("不支持的 PNG 颜色类型: {other:?}"),
    }
    Ok(dib)
}

fn read_local_payload(os: &dyn ClipboardOs, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
    match format {
        ClipboardFormat::Text => Ok(ClipboardPayload::Text(os.read_text_utf8()?)),
        ClipboardFormat::Image => match os.read_image_raw()? {
            RawImage::Png(bytes) => {
                if bytes.len() > MAX_CLIPBOARD_IMAGE_WIRE_BYTES {
                    return Err((ClipboardErrorCode::TooLarge, "剪贴板图片超过上限".into()));
                }
                Ok(ClipboardPayload::ImagePng(bytes))
            }
            RawImage::Dib(dib) => dib_to_png(&dib)
                .map(ClipboardPayload::ImagePng)
                .map_err(|err| {
                    if err.to_string().contains("上限") {
                        (ClipboardErrorCode::TooLarge, "剪贴板图片超过上限".into())
                    } else {
                        (ClipboardErrorCode::UnsupportedFormat, "无法转换剪贴板图片格式".into())
                    }
                }),
        },
    }
}

/// 用来判断两份内容是否相同。不同工具写出的换行和图片编码可能不同，所以比较统一换行后的文字和解码后的像素。
fn text_key(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.replace("\r\n", "\n").hash(&mut hasher);
    hasher.finish()
}

fn image_key(dib: &[u8]) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    // 透明度各工具写法不一，不比较
    if let Some((width, height, pixels)) = plain_bgra(dib) {
        (width, height).hash(&mut hasher);
        for row in pixels.chunks_exact(width as usize * 4).rev() {
            for &[b, g, r, _] in row.as_chunks::<4>().0 {
                hasher.write(&[r, g, b]);
            }
        }
    } else {
        let (width, height, rgba) = dib_to_rgba(dib).ok()?;
        (width, height).hash(&mut hasher);
        for px in rgba.as_chunks::<4>().0 {
            hasher.write(&px[..3]);
        }
    }
    Some(hasher.finish())
}

/// 自底向上的 32 位 `BI_RGB`（[`png_to_dib`] 的输出和多数截图）可以直接读像素，不必先转换出一份。
fn plain_bgra(dib: &[u8]) -> Option<(u32, u32, &[u8])> {
    let (header, pixels) = dib.split_at_checked(40)?;
    let field = |at: usize| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    let (width, height) = (field(4), field(8));
    let in_range = |n: u32| (1..=MAX_CLIPBOARD_IMAGE_DIM).contains(&n);
    // 14 字节处是位深，16 字节处是压缩方式
    if field(0) != 40 || header[14..20] != [32, 0, 0, 0, 0, 0] || !in_range(width) || !in_range(height) {
        return None;
    }
    let len = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    Some((width, height, pixels.get(..len)?))
}

/// 剪贴板历史（Win+V）最新一条的内容。
///
/// 不直接查询系统历史：被控端以系统服务身份运行，读不到登录用户的历史。
/// 写占位之前剪贴板里可记入历史的内容，就是历史里最新的一条。
#[derive(Default)]
struct HistoryTop {
    text: Option<u64>,
    image: Option<u64>,
}

impl HistoryTop {
    /// `contents` 是 `filled` 转成的系统格式，图片已在其中解码好。
    fn of(filled: &[ClipboardPayload], contents: &[SystemFormat]) -> Self {
        Self {
            text: filled.iter().find_map(|p| match p {
                ClipboardPayload::Text(text) => Some(text_key(text)),
                ClipboardPayload::ImagePng(_) => None,
            }),
            image: contents.iter().find(|(format, _)| *format == CF_DIB).and_then(|(_, dib)| image_key(dib)),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        (self.text.is_some() && self.text == other.text) || (self.image.is_some() && self.image == other.image)
    }
}

/// 记住哪些内容两端已经都有，避免来回传，也避免和其他剪贴板同步工具重复写入。
#[derive(Default)]
struct SyncedContent {
    /// 当前剪贴板内容取自远端时的哈希，剪贴板换成别的内容后即清空。
    recent: RecentHashCache,
    /// 最近一次写成占位的远端内容，可能还没取回。
    offered: Option<String>,
    history_top: HistoryTop,
}

impl SyncedContent {
    fn forget(&mut self) {
        self.recent.clear();
        self.offered = None;
    }

    /// 本机刚出现的内容其实来自远端，由输入法等工具改写或抢先同步过来。
    fn came_from_remote(&mut self, hash: &str, now: Instant) -> bool {
        self.recent.contains(hash, now) || self.offered.as_deref() == Some(hash)
    }

    /// 写入远端内容的占位。本机剪贴板里已经是同样的内容时不写，直接算成功。
    /// 返回是否写了占位，剪贴板忙时为 `None`。
    fn write_placeholder(
        &mut self,
        os: &mut dyn ClipboardOs,
        formats: &[ClipboardFormat],
        hash: Option<&str>,
        now: Instant,
    ) -> Option<bool> {
        if hash.is_some_and(|h| self.recent.contains(h, now)) {
            return Some(false);
        }
        let flags = os.inspect_formats()?;
        if !flags.has_internal && !flags.no_history {
            let text = if flags.has_text { os.read_text_utf8().ok() } else { None };
            if formats == [ClipboardFormat::Text]
                && let (Some(text), Some(hash)) = (&text, hash)
                && content_hash(text.as_bytes()) == hash
            {
                self.forget();
                self.recent.remember(hash, now);
                return Some(false);
            }
            let image = if flags.has_image && formats.contains(&ClipboardFormat::Image) {
                os.read_image_raw().ok()
            } else {
                None
            };
            if flags.has_text || flags.has_image {
                self.history_top = HistoryTop {
                    text: text.as_deref().map(text_key),
                    image: image.and_then(|image| match image {
                        RawImage::Png(png) => image_key(&png_to_dib(&png).ok()?),
                        RawImage::Dib(dib) => image_key(&dib),
                    }),
                };
            }
        }
        if !os.write_placeholder(formats) {
            return None;
        }
        self.forget();
        self.offered = hash.map(str::to_owned);
        Some(true)
    }

    /// 把新取到的内容并入已写入的内容，重写剪贴板。历史里最新一条已是同样内容时不再记入。
    fn add_content(
        &mut self,
        os: &mut dyn ClipboardOs,
        formats: &[ClipboardFormat],
        filled: &mut Vec<ClipboardPayload>,
        payload: ClipboardPayload,
        hash: String,
        now: Instant,
    ) -> bool {
        if filled.iter().any(|p| p.format() == payload.format()) {
            return true;
        }
        filled.push(payload);
        let contents: Vec<_> = filled.iter().flat_map(system_formats).collect();
        let content = HistoryTop::of(filled, &contents);
        let record = !content.matches(&self.history_top);
        let written = os.fill_placeholder(formats, filled, &contents, record);
        drop(contents);
        if !written {
            filled.pop();
            return false;
        }
        if record {
            self.history_top = content;
        }
        self.recent.remember(hash, now);
        true
    }
}

fn probe_text_hash(os: &dyn ClipboardOs, flags: FormatFlags) -> Option<String> {
    if !flags.supported_formats().contains(&ClipboardFormat::Text) {
        return None;
    }
    let text = os.read_text_utf8().ok()?;
    (text.len() <= MAX_HASH_PRECOMPUTE_BYTES).then(|| content_hash(text.as_bytes()))
}

// ---------- 纯逻辑状态机（主控端多会话中枢） ----------

#[derive(Debug, Clone)]
enum LocalOrigin {
    None,
    User {
        seq: u64,
        os_seq: u32,
        formats: Vec<ClipboardFormat>,
        content_hash: Option<String>,
    },
    Remote {
        session_id: u64,
        remote_seq: u64,
        formats: Vec<ClipboardFormat>,
        /// 已经取到并写入的内容
        filled: Vec<ClipboardPayload>,
    },
}

#[derive(Debug, Clone)]
struct PendingRemoteOffer {
    seq: u64,
    formats: Vec<ClipboardFormat>,
    content_hash: Option<String>,
}

/// 最近一次从远程窗口切回本机。
struct LastBlur {
    session_id: u64,
    at: Instant,
    /// 当时（或之后自己写完占位时）的系统剪贴板序号。对不上说明本机已有新内容，哪怕通知还没处理到。
    os_seq: u32,
}

struct ControllerSessionEntry {
    tx: mpsc::Sender<ClientClipboardEvent>,
    active: bool,
    pending_remote_offer: Option<PendingRemoteOffer>,
    last_sent_local_seq: Option<u64>,
    initial_sent: bool,
}

pub(crate) struct ControllerClipboardCore {
    next_local_seq: u64,
    origin: LocalOrigin,
    last_seen_os_seq: u32,
    focused_session: Option<u64>,
    last_blurred: Option<LastBlur>,
    sessions: HashMap<u64, ControllerSessionEntry>,
    synced: SyncedContent,
    /// 剪贴板被占用、占位还没写进去的会话，和当时的剪贴板序号
    unwritten: Option<(u64, u32)>,
}

impl ControllerClipboardCore {
    pub fn new(initial_os_seq: u32) -> Self {
        Self {
            next_local_seq: 1,
            origin: LocalOrigin::None,
            last_seen_os_seq: initial_os_seq,
            focused_session: None,
            last_blurred: None,
            sessions: HashMap::new(),
            synced: SyncedContent::default(),
            unwritten: None,
        }
    }

    pub fn register(&mut self, session_id: u64, tx: mpsc::Sender<ClientClipboardEvent>) {
        self.sessions.insert(session_id, ControllerSessionEntry {
            tx,
            active: false,
            pending_remote_offer: None,
            last_sent_local_seq: None,
            initial_sent: false,
        });
    }

    pub fn unregister(&mut self, session_id: u64) {
        self.sessions.remove(&session_id);
        if self.focused_session == Some(session_id) {
            self.focused_session = None;
        }
    }

    pub fn set_sync_active(&mut self, session_id: u64, active: bool) {
        if let Some(entry) = self.sessions.get_mut(&session_id) {
            entry.active = active;
            if !active {
                entry.pending_remote_offer = None;
            }
        }
    }

    /// 本机剪贴板有了更新的内容：较早的远端条目作废，不能在失焦时再盖上去。
    fn local_content_changed(&mut self) {
        self.synced.forget();
        self.last_blurred = None;
        for entry in self.sessions.values_mut() {
            entry.pending_remote_offer = None;
        }
    }

    fn capture_user_if_needed(&mut self, os: &dyn ClipboardOs) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)> {
        let os_seq = os.sequence_number();
        if let LocalOrigin::User { seq, os_seq: saved, ref formats, ref content_hash } = self.origin
            && saved == os_seq
        {
            return Some((seq, formats.clone(), content_hash.clone()));
        }
        let flags = os.inspect_formats()?;
        if flags.has_internal || flags.has_exclude {
            return None;
        }
        let formats = flags.supported_formats();
        if formats.is_empty() {
            return None;
        }
        let hash = probe_text_hash(os, flags);
        self.local_content_changed();
        let seq = self.next_local_seq;
        self.next_local_seq += 1;
        self.last_seen_os_seq = os_seq;
        self.origin = LocalOrigin::User {
            seq,
            os_seq,
            formats: formats.clone(),
            content_hash: hash.clone(),
        };
        Some((seq, formats, hash))
    }

    pub fn initial_offer(
        &mut self,
        session_id: u64,
        os: &dyn ClipboardOs,
    ) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)> {
        let entry = self.sessions.get(&session_id)?;
        if !entry.active || entry.initial_sent {
            return None;
        }
        let offer = self.capture_user_if_needed(os)?;
        if let Some(entry) = self.sessions.get_mut(&session_id) {
            entry.initial_sent = true;
            entry.last_sent_local_seq = Some(offer.0);
        }
        Some(offer)
    }

    /// 回给等着的会话线程；读得太慢、对方不再等时改从事件通道补发。
    fn reply_initial_offer(
        &mut self,
        session_id: u64,
        os: &dyn ClipboardOs,
        reply: std::sync::mpsc::Sender<Option<(u64, Vec<ClipboardFormat>, Option<String>)>>,
    ) {
        let offer = self.initial_offer(session_id, os);
        if let Err(std::sync::mpsc::SendError(Some((seq, formats, content_hash)))) = reply.send(offer)
            && let Some(entry) = self.sessions.get(&session_id)
        {
            let _ = entry.tx.try_send(ClientClipboardEvent::LocalOffer { seq, formats, content_hash });
        }
    }

    pub fn on_remote_offer(
        &mut self,
        session_id: u64,
        seq: u64,
        formats: Vec<ClipboardFormat>,
        content_hash: Option<String>,
        os: &mut dyn ClipboardOs,
        now: Instant,
    ) -> bool {
        let Some(entry) = self.sessions.get_mut(&session_id) else { return true };
        if !entry.active || formats.is_empty() {
            return true;
        }
        entry.pending_remote_offer = Some(PendingRemoteOffer { seq, formats, content_hash });
        if self.focused_session.is_none()
            && let Some(blur) = &self.last_blurred
            && blur.session_id == session_id
            && now.saturating_duration_since(blur.at) < LATE_OFFER_GRACE
            && blur.os_seq == os.sequence_number()
        {
            let at = blur.at;
            let written = self.publish_pending(session_id, os, now);
            self.unwritten = (!written).then(|| (session_id, os.sequence_number()));
            self.last_blurred = Some(LastBlur { session_id, at, os_seq: os.sequence_number() });
            return written;
        }
        true
    }

    /// 返回 `false` 表示剪贴板正被占用，条目留着。
    fn publish_pending(&mut self, session_id: u64, os: &mut dyn ClipboardOs, now: Instant) -> bool {
        let Some(entry) = self.sessions.get_mut(&session_id) else { return true };
        let Some(offer) = entry.pending_remote_offer.take() else { return true };
        if !entry.active {
            return true;
        }
        match self.synced.write_placeholder(os, &offer.formats, offer.content_hash.as_deref(), now) {
            Some(true) => {
                self.origin = LocalOrigin::Remote {
                    session_id,
                    remote_seq: offer.seq,
                    formats: offer.formats,
                    filled: Vec::new(),
                };
            }
            Some(false) => {}
            None => {
                entry.pending_remote_offer = Some(offer);
                return false;
            }
        }
        true
    }

    /// 上次剪贴板被占用没写成，再写一次。返回 `false` 表示还被占着。
    pub fn retry_publish(&mut self, os: &mut dyn ClipboardOs, now: Instant) -> bool {
        let Some((session_id, os_seq)) = self.unwritten else { return true };
        // 切回了那个会话，或本机已经有了新内容：不再补写
        if self.focused_session != Some(session_id) && os.sequence_number() == os_seq {
            if !self.publish_pending(session_id, os, now) {
                return false;
            }
            if let Some(blur) = &mut self.last_blurred
                && blur.session_id == session_id
            {
                blur.os_seq = os.sequence_number();
            }
        }
        self.unwritten = None;
        true
    }

    /// 焦点切入会话窗口：仅当本机当前是用户主动复制的新内容（非来自任何远端会话）才推 `Offer`。
    pub fn on_focus_gained(&mut self, session_id: u64) {
        self.focused_session = Some(session_id);
        let LocalOrigin::User { seq, ref formats, ref content_hash, .. } = self.origin else {
            return;
        };
        let Some(entry) = self.sessions.get_mut(&session_id) else { return };
        if !entry.active || entry.last_sent_local_seq == Some(seq) {
            return;
        }
        if entry.tx.try_send(ClientClipboardEvent::LocalOffer {
            seq,
            formats: formats.clone(),
            content_hash: content_hash.clone(),
        }).is_ok() {
            entry.last_sent_local_seq = Some(seq);
        }
    }

    /// 焦点离开会话窗口：若该会话有待发布的远端最新条目，此刻写入延迟呈现占位。
    pub fn on_focus_lost(&mut self, session_id: u64, os: &mut dyn ClipboardOs, now: Instant) -> bool {
        if self.focused_session == Some(session_id) {
            self.focused_session = None;
        }
        let written = self.publish_pending(session_id, os, now);
        self.unwritten = (!written).then(|| (session_id, os.sequence_number()));
        self.last_blurred = Some(LastBlur { session_id, at: now, os_seq: os.sequence_number() });
        written
    }

    /// 占位被其他程序的新内容替换。自己换占位时的回调在窗口过程里就被忽略，不会到这里。
    pub fn on_destroy_clipboard(&mut self) {
        if let LocalOrigin::Remote { session_id, remote_seq, .. } = &self.origin {
            if let Some(entry) = self.sessions.get(session_id) {
                let _ = entry.tx.try_send(ClientClipboardEvent::LocalOverride {
                    cancelled_remote_seq: *remote_seq,
                });
            }
            self.origin = LocalOrigin::None;
        }
    }

    /// 返回 `false` 表示剪贴板正被占用、没能查看，需要稍后再试。
    pub fn on_clipboard_updated(&mut self, os: &dyn ClipboardOs, now: Instant) -> bool {
        let os_seq = os.sequence_number();
        if os_seq == self.last_seen_os_seq {
            return true;
        }
        let Some(flags) = os.inspect_formats() else { return false };
        if flags.has_internal && matches!(self.origin, LocalOrigin::Remote { .. }) {
            // 自己写的占位或补写的内容
            self.last_seen_os_seq = os_seq;
            return true;
        }
        let formats = flags.supported_formats();
        if flags.has_internal || flags.has_exclude || formats.is_empty() {
            diag::log!(
                "clipboard: local copy not synced files={} image={} excluded={} from_ggyc={}",
                flags.has_hdrop, flags.has_image, flags.has_exclude, flags.has_internal
            );
            self.last_seen_os_seq = os_seq;
            self.origin = LocalOrigin::None;
            self.local_content_changed();
            return true;
        }
        let hash = probe_text_hash(os, flags);
        if let Some(h) = hash.as_deref()
            && (self.synced.came_from_remote(h, now)
                || self.sessions.values().any(|entry| {
                    entry.pending_remote_offer.as_ref().and_then(|o| o.content_hash.as_deref()) == Some(h)
                }))
        {
            // 输入法等工具改写了刚同步的内容，或抢先把远端的内容同步了过来：不是用户新复制的，不回传。
            self.last_seen_os_seq = os_seq;
            self.origin = LocalOrigin::None;
            return true;
        }
        self.local_content_changed();
        let seq = self.next_local_seq;
        self.next_local_seq += 1;
        self.last_seen_os_seq = os_seq;
        self.origin = LocalOrigin::User {
            seq,
            os_seq,
            formats: formats.clone(),
            content_hash: hash.clone(),
        };
        // 只同步给当前聚焦的会话，绝不向后台其他会话广播
        if let Some(fid) = self.focused_session
            && let Some(entry) = self.sessions.get_mut(&fid)
            && entry.active
            && entry.tx.try_send(ClientClipboardEvent::LocalOffer { seq, formats, content_hash: hash }).is_ok()
        {
            entry.last_sent_local_seq = Some(seq);
        }
        true
    }

    /// 响应 `WM_RENDERFORMAT`：占位还没有内容，只发起后台拉取，不等待。
    pub fn on_render_format(&mut self, format: ClipboardFormat) {
        if let LocalOrigin::Remote { session_id, remote_seq, formats, .. } = &self.origin
            && formats.contains(&format)
            && let Some(entry) = self.sessions.get(session_id)
            && entry.active
        {
            let _ = entry.tx.try_send(ClientClipboardEvent::FetchRequested {
                remote_seq: *remote_seq,
                format,
            });
        }
    }

    /// 后台拉取完成后的安全写回：核对会话仍启用、仍为同一占位且未被用户改写。
    pub fn complete_remote_fetch(
        &mut self,
        session_id: u64,
        remote_seq: u64,
        payload: ClipboardPayload,
        hash: String,
        os: &mut dyn ClipboardOs,
        now: Instant,
    ) -> bool {
        let Some(entry) = self.sessions.get(&session_id) else { return false };
        if !entry.active {
            return false;
        }
        let LocalOrigin::Remote { session_id: s, remote_seq: r, formats, filled } = &mut self.origin else {
            return false;
        };
        *s == session_id
            && *r == remote_seq
            && self.synced.add_content(os, formats, filled, payload, hash, now)
    }

    pub fn read_local(
        &self,
        session_id: u64,
        seq: u64,
        format: ClipboardFormat,
        os: &dyn ClipboardOs,
    ) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
        if !self.sessions.get(&session_id).is_some_and(|e| e.active) {
            return Err((ClipboardErrorCode::Disabled, "剪贴板同步已关闭".into()));
        }
        let os_seq = match &self.origin {
            LocalOrigin::User { seq: cur, os_seq, .. } if *cur == seq => *os_seq,
            _ => return Err((ClipboardErrorCode::Stale, "本机剪贴板已更新".into())),
        };
        if os.sequence_number() != os_seq {
            return Err((ClipboardErrorCode::Stale, "本机剪贴板已更新".into()));
        }
        read_local_payload(os, format)
    }
}

// ---------- 纯逻辑状态机（被控端单会话） ----------

#[derive(Debug, Clone)]
enum HostOrigin {
    None,
    Local {
        seq: u64,
        os_seq: u32,
    },
    Remote {
        remote_seq: u64,
        formats: Vec<ClipboardFormat>,
        /// 已经取到并写入的内容
        filled: Vec<ClipboardPayload>,
    },
}

pub(crate) struct HostClipboardCore {
    next_local_seq: u64,
    enabled: bool,
    desktop_available: bool,
    /// 同步暂停（锁屏、仅观看等）期间占位还在系统剪贴板里，来源也要留着，恢复后才能粘贴。
    origin: HostOrigin,
    last_seen_os_seq: u32,
    tx: mpsc::Sender<HostClipboardEvent>,
    synced: SyncedContent,
    /// 剪贴板被占用、还没写进去的远端条目，和当时的剪贴板序号
    unwritten: Option<(u64, Vec<ClipboardFormat>, Option<String>, u32)>,
}

impl HostClipboardCore {
    pub fn new(initial_os_seq: u32, desktop_available: bool, tx: mpsc::Sender<HostClipboardEvent>) -> Self {
        Self {
            next_local_seq: 1,
            enabled: false,
            desktop_available,
            origin: HostOrigin::None,
            last_seen_os_seq: initial_os_seq,
            tx,
            synced: SyncedContent::default(),
            unwritten: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool, os: &dyn ClipboardOs) {
        self.enabled = enabled;
        self.last_seen_os_seq = os.sequence_number();
        self.synced.forget();
    }

    pub fn on_desktop_available(&mut self, avail: bool, os: &dyn ClipboardOs) {
        if self.desktop_available == avail {
            return;
        }
        self.desktop_available = avail;
        self.last_seen_os_seq = os.sequence_number();
        self.synced.forget();
        let _ = self.tx.try_send(HostClipboardEvent::DesktopAvailable(avail));
    }

    pub fn set_remote_offer(
        &mut self,
        seq: u64,
        formats: Vec<ClipboardFormat>,
        content_hash: Option<String>,
        os: &mut dyn ClipboardOs,
        now: Instant,
    ) -> bool {
        if formats.is_empty() {
            return true;
        }
        self.unwritten = Some((seq, formats, content_hash, os.sequence_number()));
        self.write_remote_offer(os, now)
    }

    /// 写入还没写成的远端条目。返回 `false` 表示剪贴板被占用，需要稍后再试。
    pub fn write_remote_offer(&mut self, os: &mut dyn ClipboardOs, now: Instant) -> bool {
        let Some((seq, formats, hash, os_seq)) = self.unwritten.take() else { return true };
        // 同步停了，或本机在此期间复制了新内容：不再写
        if !self.enabled || !self.desktop_available || os.sequence_number() != os_seq {
            return true;
        }
        match self.synced.write_placeholder(os, &formats, hash.as_deref(), now) {
            Some(true) => self.origin = HostOrigin::Remote { remote_seq: seq, formats, filled: Vec::new() },
            Some(false) => {}
            None => {
                self.unwritten = Some((seq, formats, hash, os_seq));
                return false;
            }
        }
        true
    }

    /// 占位被其他程序的新内容替换。自己换占位时的回调在窗口过程里就被忽略，不会到这里。
    pub fn on_destroy_clipboard(&mut self) {
        if let HostOrigin::Remote { remote_seq, .. } = self.origin {
            let _ = self.tx.try_send(HostClipboardEvent::LocalOverride {
                cancelled_remote_seq: remote_seq,
            });
            self.origin = HostOrigin::None;
        }
    }

    /// 返回 `false` 表示剪贴板正被占用、没能查看，需要稍后再试。
    pub fn on_clipboard_updated(&mut self, os: &dyn ClipboardOs, now: Instant) -> bool {
        if !self.enabled || !self.desktop_available {
            return true;
        }
        let os_seq = os.sequence_number();
        if os_seq == self.last_seen_os_seq {
            return true;
        }
        let Some(flags) = os.inspect_formats() else { return false };
        if flags.has_internal && matches!(self.origin, HostOrigin::Remote { .. }) {
            // 自己写的占位或补写的内容
            self.last_seen_os_seq = os_seq;
            return true;
        }
        let formats = flags.supported_formats();
        if flags.has_internal || flags.has_exclude || formats.is_empty() {
            diag::log!(
                "clipboard: local copy not synced files={} image={} excluded={} from_ggyc={}",
                flags.has_hdrop, flags.has_image, flags.has_exclude, flags.has_internal
            );
            self.last_seen_os_seq = os_seq;
            self.origin = HostOrigin::None;
            self.synced.forget();
            return true;
        }
        let hash = probe_text_hash(os, flags);
        if let Some(h) = hash.as_deref()
            && self.synced.came_from_remote(h, now)
        {
            self.last_seen_os_seq = os_seq;
            self.origin = HostOrigin::None;
            return true;
        }
        self.synced.forget();
        let seq = self.next_local_seq;
        self.next_local_seq += 1;
        self.last_seen_os_seq = os_seq;
        self.origin = HostOrigin::Local { seq, os_seq };
        let _ = self.tx.try_send(HostClipboardEvent::LocalChanged {
            seq,
            formats,
            content_hash: hash,
        });
        true
    }

    /// 响应 `WM_RENDERFORMAT`：占位还没有内容，只发起后台拉取，不等待。
    pub fn on_render_format(&mut self, format: ClipboardFormat) {
        if self.enabled
            && self.desktop_available
            && let HostOrigin::Remote { remote_seq, formats, .. } = &self.origin
            && formats.contains(&format)
        {
            let _ = self.tx.try_send(HostClipboardEvent::FetchRequested { remote_seq: *remote_seq, format });
        }
    }

    pub fn complete_remote_fetch(
        &mut self,
        remote_seq: u64,
        payload: ClipboardPayload,
        hash: String,
        os: &mut dyn ClipboardOs,
        now: Instant,
    ) -> bool {
        if !self.enabled || !self.desktop_available {
            return false;
        }
        let HostOrigin::Remote { remote_seq: r, formats, filled } = &mut self.origin else { return false };
        *r == remote_seq && self.synced.add_content(os, formats, filled, payload, hash, now)
    }

    pub fn read_local(
        &self,
        seq: u64,
        format: ClipboardFormat,
        os: &dyn ClipboardOs,
    ) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
        if !self.desktop_available {
            return Err((ClipboardErrorCode::DesktopLocked, "远程桌面已锁定或处于安全桌面".into()));
        }
        if !self.enabled {
            return Err((ClipboardErrorCode::Disabled, "剪贴板同步已关闭".into()));
        }
        let os_seq = match &self.origin {
            HostOrigin::Local { seq: cur, os_seq } if *cur == seq => *os_seq,
            _ => return Err((ClipboardErrorCode::Stale, "远程剪贴板已更新".into())),
        };
        if os.sequence_number() != os_seq {
            return Err((ClipboardErrorCode::Stale, "远程剪贴板已更新".into()));
        }
        read_local_payload(os, format)
    }
}

// ---------- Win32 STA 消息窗口：主控端单例中枢 ----------

enum CtrlThreadCmd {
    Register { session_id: u64, tx: mpsc::Sender<ClientClipboardEvent> },
    FocusGained { session_id: u64 },
    FocusLost { session_id: u64 },
    SetSyncActive { session_id: u64, active: bool },
    Unregister { session_id: u64 },
    RemoteOffer { session_id: u64, seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String> },
    CompleteFetch {
        session_id: u64,
        seq: u64,
        payload: ClipboardPayload,
        hash: String,
        reply: std::sync::mpsc::Sender<bool>,
    },
    InitialOffer {
        session_id: u64,
        reply: std::sync::mpsc::Sender<Option<(u64, Vec<ClipboardFormat>, Option<String>)>>,
    },
    ReadLocal {
        session_id: u64,
        seq: u64,
        format: ClipboardFormat,
        reply: std::sync::mpsc::Sender<Result<ClipboardPayload, (ClipboardErrorCode, String)>>,
    },
}

/// 剪贴板被占用时的重试次数，每次收到新的变化通知后重新计。
#[derive(Default)]
struct BusyRetry(u32);

impl BusyRetry {
    /// 查完一次后多久再查，不用再查时为 `None`。
    fn retry_after(&mut self, done: bool) -> Option<u32> {
        if done {
            self.0 = 0;
            return None;
        }
        if self.0 >= BUSY_RETRY_MAX {
            diag::warn!("clipboard: still held by another program, skipping this change");
            return None;
        }
        let delay = BUSY_RETRY_MS << self.0;
        self.0 += 1;
        Some(delay)
    }
}

/// 占位没写成时定个时间再写；写成了就清掉重试次数。
fn schedule_write(hwnd: HWND, busy: &mut BusyRetry, written: bool) {
    if let Some(delay) = busy.retry_after(written) {
        unsafe { SetTimer(hwnd, TIMER_WRITE, delay, None) };
    }
}

struct CtrlWorkerState {
    os: Win32ClipboardOs,
    core: ControllerClipboardCore,
    rx: std::sync::mpsc::Receiver<CtrlThreadCmd>,
    busy: BusyRetry,
    busy_write: BusyRetry,
}

impl ClipboardWorker for CtrlWorkerState {
    fn retries(&mut self) -> (&mut BusyRetry, &mut BusyRetry) {
        (&mut self.busy, &mut self.busy_write)
    }

    fn on_destroy_clipboard(&mut self) {
        self.core.on_destroy_clipboard();
    }

    fn on_clipboard_updated(&mut self) -> bool {
        self.core.on_clipboard_updated(&self.os, Instant::now())
    }

    fn write_pending(&mut self) -> bool {
        self.core.retry_publish(&mut self.os, Instant::now())
    }

    fn on_render_format(&mut self, format: ClipboardFormat) {
        self.core.on_render_format(format);
    }

    /// 执行一条排队的命令，队列为空时返回 `false`。
    fn run_next(&mut self) -> bool {
        let Ok(cmd) = self.rx.try_recv() else { return false };
        let now = Instant::now();
        let (core, os) = (&mut self.core, &mut self.os);
        let mut written = true;
        match cmd {
            CtrlThreadCmd::Register { session_id, tx } => core.register(session_id, tx),
            CtrlThreadCmd::FocusGained { session_id } => core.on_focus_gained(session_id),
            CtrlThreadCmd::SetSyncActive { session_id, active } => core.set_sync_active(session_id, active),
            CtrlThreadCmd::Unregister { session_id } => core.unregister(session_id),
            CtrlThreadCmd::FocusLost { session_id } => written = core.on_focus_lost(session_id, os, now),
            CtrlThreadCmd::RemoteOffer { session_id, seq, formats, content_hash } => {
                written = core.on_remote_offer(session_id, seq, formats, content_hash, os, now);
            }
            CtrlThreadCmd::CompleteFetch { session_id, seq, payload, hash, reply } => {
                let _ = reply.send(core.complete_remote_fetch(session_id, seq, payload, hash, os, now));
            }
            CtrlThreadCmd::InitialOffer { session_id, reply } => {
                core.reply_initial_offer(session_id, os, reply);
            }
            CtrlThreadCmd::ReadLocal { session_id, seq, format, reply } => {
                let _ = reply.send(core.read_local(session_id, seq, format, os));
            }
        }
        if !written {
            self.busy_write = BusyRetry::default();
            schedule_write(self.os.hwnd, &mut self.busy_write, false);
        }
        true
    }
}

thread_local! {
    static CTRL_STATE: std::cell::RefCell<Option<CtrlWorkerState>> = const { std::cell::RefCell::new(None) };
    static HOST_STATE: std::cell::RefCell<Option<HostWorkerState>> = const { std::cell::RefCell::new(None) };
}

/// 在窗口过程里取用线程状态。
///
/// 清空或读取剪贴板时，系统可能同步回调同一个窗口，此时状态正被外层占用。这类回调直接忽略：
/// 要么是自己换掉自己的占位，要么是读到自己尚无内容的占位，都没有要处理的事。
/// panic 也在这里截住，否则会越过系统回调的边界，让整个远控进程中止。
fn with_state<S, R>(
    state: &'static std::thread::LocalKey<std::cell::RefCell<Option<S>>>,
    f: impl FnOnce(&mut S) -> R,
) -> Option<R> {
    state.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        let st = guard.as_mut()?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(st))) {
            Ok(out) => Some(out),
            Err(_) => {
                diag::warn!("clipboard: handler panicked, request dropped");
                None
            }
        }
    })
}

fn format_from_wm_render(wparam: WPARAM) -> Option<ClipboardFormat> {
    let fmt = wparam as u32;
    let fmts = RegisteredFormats::get();
    if fmt == CF_UNICODETEXT {
        Some(ClipboardFormat::Text)
    } else if fmt == CF_DIB || (fmts.png != 0 && fmt == fmts.png) {
        Some(ClipboardFormat::Image)
    } else {
        None
    }
}

/// 两端剪贴板线程的状态在共同消息上要做的事。
trait ClipboardWorker {
    /// 查看变化、补写占位各自的重试次数。
    fn retries(&mut self) -> (&mut BusyRetry, &mut BusyRetry);
    fn on_destroy_clipboard(&mut self);
    /// 返回 `false` 表示剪贴板被占用，需要稍后再查。
    fn on_clipboard_updated(&mut self) -> bool;
    /// 返回 `false` 表示剪贴板被占用，需要稍后再写。
    fn write_pending(&mut self) -> bool;
    fn on_render_format(&mut self, format: ClipboardFormat);
    /// 执行一条排队的命令，队列为空时返回 `false`。
    fn run_next(&mut self) -> bool;
}

/// 两端窗口过程的公共部分。返回 `None` 的消息由调用方继续处理。
fn worker_message<S: ClipboardWorker>(
    state: &'static std::thread::LocalKey<std::cell::RefCell<Option<S>>>,
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
) -> Option<LRESULT> {
    match msg {
        WM_CLIPBOARDUPDATE => {
            with_state(state, |st| *st.retries().0 = BusyRetry::default());
            unsafe { SetTimer(hwnd, TIMER_DEBOUNCE, DEBOUNCE_MS, None) };
        }
        WM_DESTROYCLIPBOARD => {
            with_state(state, S::on_destroy_clipboard);
        }
        WM_TIMER if wparam == TIMER_DEBOUNCE => {
            unsafe { KillTimer(hwnd, TIMER_DEBOUNCE) };
            let retry = with_state(state, |st| {
                let done = st.on_clipboard_updated();
                st.retries().0.retry_after(done)
            });
            if let Some(delay) = retry.flatten() {
                unsafe { SetTimer(hwnd, TIMER_DEBOUNCE, delay, None) };
            }
        }
        WM_TIMER if wparam == TIMER_WRITE => {
            unsafe { KillTimer(hwnd, TIMER_WRITE) };
            with_state(state, |st| {
                let written = st.write_pending();
                schedule_write(hwnd, st.retries().1, written);
            });
        }
        WM_RENDERFORMAT => {
            if let Some(fmt) = format_from_wm_render(wparam) {
                with_state(state, |st| st.on_render_format(fmt));
            }
        }
        // 退出时绝不发起网络请求
        WM_RENDERALLFORMATS => {}
        WM_APP_RUN_CMD => while with_state(state, S::run_next) == Some(true) {},
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => return None,
    }
    Some(0)
}

/// 建一个接收剪贴板变化通知的消息窗口。
unsafe fn create_listener_window(class: &str, wnd_proc: WNDPROC) -> Option<HWND> {
    unsafe {
        let hinstance = GetModuleHandleW(null());
        let cls = wide(class);
        let wc = WNDCLASSW {
            lpfnWndProc: wnd_proc,
            hInstance: hinstance,
            lpszClassName: cls.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            cls.as_ptr(),
            wide("").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            hinstance,
            null(),
        );
        if hwnd.is_null() {
            return None;
        }
        if AddClipboardFormatListener(hwnd) == 0 {
            DestroyWindow(hwnd);
            return None;
        }
        Some(hwnd)
    }
}

unsafe fn run_message_loop() {
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe extern "system" fn ctrl_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    worker_message(&CTRL_STATE, hwnd, msg, wparam)
        .unwrap_or_else(|| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

pub struct ControllerClipboardHub {
    hwnd: HWND,
    next_session_id: AtomicU64,
    cmd_tx: std::sync::mpsc::Sender<CtrlThreadCmd>,
}

/// 没有剪贴板线程的中枢，以及取出排着的命令的函数，测试用。
#[cfg(test)]
pub(crate) fn detached_hub() -> (&'static ControllerClipboardHub, impl Fn() -> Vec<&'static str>) {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let hub = Box::leak(Box::new(ControllerClipboardHub { hwnd: null_mut(), next_session_id: AtomicU64::new(1), cmd_tx }));
    let queued = move || {
        let name = |cmd| match cmd {
            CtrlThreadCmd::Register { .. } => "register",
            CtrlThreadCmd::SetSyncActive { active: true, .. } => "active",
            CtrlThreadCmd::SetSyncActive { active: false, .. } => "inactive",
            CtrlThreadCmd::Unregister { .. } => "unregister",
            CtrlThreadCmd::FocusGained { .. } => "focus gained",
            CtrlThreadCmd::FocusLost { .. } => "focus lost",
            _ => "other",
        };
        cmd_rx.try_iter().map(name).collect()
    };
    (hub, queued)
}

unsafe impl Send for ControllerClipboardHub {}
unsafe impl Sync for ControllerClipboardHub {}

impl ControllerClipboardHub {
    pub fn global() -> Option<&'static Self> {
        static HUB: OnceLock<Option<ControllerClipboardHub>> = OnceLock::new();
        HUB.get_or_init(Self::spawn).as_ref()
    }

    fn spawn() -> Option<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Option<usize>>();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("ggyc-clip-client".into())
            .spawn(move || unsafe {
                let Some(hwnd) = create_listener_window("GgycClientClipboardWnd", Some(ctrl_wnd_proc)) else {
                    let _ = ready_tx.send(None);
                    return;
                };
                CTRL_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(CtrlWorkerState {
                        os: Win32ClipboardOs { hwnd },
                        core: ControllerClipboardCore::new(GetClipboardSequenceNumber()),
                        rx: cmd_rx,
                        busy: BusyRetry::default(),
                        busy_write: BusyRetry::default(),
                    });
                });
                let _ = ready_tx.send(Some(hwnd as usize));
                run_message_loop();
                CTRL_STATE.with(|cell| { cell.borrow_mut().take(); });
            })
            .ok()?;
        let hwnd = ready_rx.recv().ok()??;
        Some(Self {
            hwnd: hwnd as HWND,
            next_session_id: AtomicU64::new(1),
            cmd_tx,
        })
    }

    fn post_cmd(&self, cmd: CtrlThreadCmd) -> bool {
        if self.cmd_tx.send(cmd).is_err() {
            return false;
        }
        unsafe { PostMessageW(self.hwnd, WM_APP_RUN_CMD, 0, 0) != 0 }
    }

    pub fn register_session(&'static self) -> (WinClientClipboardControl, Box<dyn ClientClipboardSession>) {
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (ev_tx, ev_rx) = mpsc::channel(32);
        let _ = self.post_cmd(CtrlThreadCmd::Register { session_id, tx: ev_tx });
        let ctrl = WinClientClipboardControl { hub: self, session_id };
        let session = Box::new(WinClientClipboardSession {
            hub: self,
            session_id,
            events_rx: Mutex::new(Some(ev_rx)),
        });
        (ctrl, session)
    }
}

#[derive(Clone)]
pub struct WinClientClipboardControl {
    hub: &'static ControllerClipboardHub,
    session_id: u64,
}

impl WinClientClipboardControl {
    pub fn on_focus_gained(&self) {
        let _ = self.hub.post_cmd(CtrlThreadCmd::FocusGained { session_id: self.session_id });
    }

    pub fn on_focus_lost(&self) {
        let _ = self.hub.post_cmd(CtrlThreadCmd::FocusLost { session_id: self.session_id });
    }

    pub fn revoke(&self) {
        let _ = self.hub.post_cmd(CtrlThreadCmd::SetSyncActive { session_id: self.session_id, active: false });
    }

    pub fn unregister(&self) {
        let _ = self.hub.post_cmd(CtrlThreadCmd::Unregister { session_id: self.session_id });
    }
}

struct WinClientClipboardSession {
    hub: &'static ControllerClipboardHub,
    session_id: u64,
    events_rx: Mutex<Option<mpsc::Receiver<ClientClipboardEvent>>>,
}

impl ClientClipboardSession for WinClientClipboardSession {
    fn take_events(&mut self) -> Option<mpsc::Receiver<ClientClipboardEvent>> {
        self.events_rx.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn initial_offer(&self) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)> {
        let (tx, rx) = std::sync::mpsc::channel();
        if !self.hub.post_cmd(CtrlThreadCmd::InitialOffer { session_id: self.session_id, reply: tx }) {
            return None;
        }
        rx.recv_timeout(Duration::from_millis(500)).ok().flatten()
    }

    fn on_remote_offer(&self, seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String>) {
        let _ = self.hub.post_cmd(CtrlThreadCmd::RemoteOffer {
            session_id: self.session_id,
            seq,
            formats,
            content_hash,
        });
    }

    fn complete_remote_fetch(&self, seq: u64, payload: ClipboardPayload, content_hash: String) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        if !self.hub.post_cmd(CtrlThreadCmd::CompleteFetch {
            session_id: self.session_id,
            seq,
            payload,
            hash: content_hash,
            reply: tx,
        }) {
            return false;
        }
        rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false)
    }

    fn read_local(&self, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
        let (tx, rx) = std::sync::mpsc::channel();
        if !self.hub.post_cmd(CtrlThreadCmd::ReadLocal {
            session_id: self.session_id,
            seq,
            format,
            reply: tx,
        }) {
            return Err((ClipboardErrorCode::Internal, "剪贴板线程不可用".into()));
        }
        rx.recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| Err((ClipboardErrorCode::Busy, "读取本机剪贴板超时".into())))
    }

    fn set_sync_active(&self, active: bool) {
        let _ = self.hub.post_cmd(CtrlThreadCmd::SetSyncActive { session_id: self.session_id, active });
    }
}

// ---------- Win32 STA 消息窗口：被控端每会话独立实例 ----------

enum HostThreadCmd {
    SetEnabled(bool),
    SetRemoteOffer { seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String> },
    CompleteFetch {
        seq: u64,
        payload: ClipboardPayload,
        hash: String,
        reply: std::sync::mpsc::Sender<bool>,
    },
    ReadLocal {
        seq: u64,
        format: ClipboardFormat,
        reply: std::sync::mpsc::Sender<Result<ClipboardPayload, (ClipboardErrorCode, String)>>,
    },
}

/// 剪贴板测试跑在没有输入桌面的独立窗口站里，那里视为可用。
fn desktop_available() -> bool {
    #[cfg(test)]
    if std::env::var_os(real_clipboard::ISOLATED).is_some() {
        return true;
    }
    crate::desktop::is_default_input_desktop()
}

struct HostWorkerState {
    os: Win32ClipboardOs,
    core: HostClipboardCore,
    rx: std::sync::mpsc::Receiver<HostThreadCmd>,
    desktop_ok: Arc<AtomicBool>,
    busy: BusyRetry,
    busy_write: BusyRetry,
}

impl ClipboardWorker for HostWorkerState {
    fn retries(&mut self) -> (&mut BusyRetry, &mut BusyRetry) {
        (&mut self.busy, &mut self.busy_write)
    }

    fn on_destroy_clipboard(&mut self) {
        self.core.on_destroy_clipboard();
    }

    fn on_clipboard_updated(&mut self) -> bool {
        self.core.on_clipboard_updated(&self.os, Instant::now())
    }

    fn write_pending(&mut self) -> bool {
        self.core.write_remote_offer(&mut self.os, Instant::now())
    }

    fn on_render_format(&mut self, format: ClipboardFormat) {
        self.core.on_render_format(format);
    }

    fn run_next(&mut self) -> bool {
        let Ok(cmd) = self.rx.try_recv() else { return false };
        let now = Instant::now();
        let (core, os) = (&mut self.core, &mut self.os);
        match cmd {
            HostThreadCmd::SetEnabled(on) => core.set_enabled(on, os),
            HostThreadCmd::SetRemoteOffer { seq, formats, content_hash } => {
                if !core.set_remote_offer(seq, formats, content_hash, os, now) {
                    self.busy_write = BusyRetry::default();
                    schedule_write(os.hwnd, &mut self.busy_write, false);
                }
            }
            HostThreadCmd::CompleteFetch { seq, payload, hash, reply } => {
                let _ = reply.send(core.complete_remote_fetch(seq, payload, hash, os, now));
            }
            HostThreadCmd::ReadLocal { seq, format, reply } => {
                let _ = reply.send(core.read_local(seq, format, os));
            }
        }
        true
    }
}

unsafe extern "system" fn host_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if let Some(result) = worker_message(&HOST_STATE, hwnd, msg, wparam) {
        return result;
    }
    match msg {
        WM_TIMER if wparam == TIMER_DESKTOP => {
            let avail = desktop_available();
            with_state(&HOST_STATE, |st| {
                st.desktop_ok.store(avail, Ordering::Release);
                st.core.on_desktop_available(avail, &st.os);
            });
            return 0;
        }
        WM_APP_STOP => {
            unsafe {
                KillTimer(hwnd, TIMER_DESKTOP);
                RemoveClipboardFormatListener(hwnd);
                DestroyWindow(hwnd);
            }
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub struct WinHostClipboardSession {
    hwnd: AtomicU64,
    desktop_ok: Arc<AtomicBool>,
    cmd_tx: std::sync::mpsc::Sender<HostThreadCmd>,
    events_rx: Mutex<Option<mpsc::Receiver<HostClipboardEvent>>>,
}

impl WinHostClipboardSession {
    pub fn start() -> Option<Box<dyn HostClipboardSession>> {
        let (ev_tx, ev_rx) = mpsc::channel(32);
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Option<usize>>();
        let desktop_ok = Arc::new(AtomicBool::new(desktop_available()));
        let desk_flag = desktop_ok.clone();

        std::thread::Builder::new()
            .name("ggyc-clip-host".into())
            .spawn(move || unsafe {
                let Some(hwnd) = create_listener_window("GgycHostClipboardWnd", Some(host_wnd_proc)) else {
                    let _ = ready_tx.send(None);
                    return;
                };
                SetTimer(hwnd, TIMER_DESKTOP, DESKTOP_CHECK_MS, None);
                let initial_desktop = desktop_available();
                desk_flag.store(initial_desktop, Ordering::Release);
                HOST_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(HostWorkerState {
                        os: Win32ClipboardOs { hwnd },
                        core: HostClipboardCore::new(GetClipboardSequenceNumber(), initial_desktop, ev_tx),
                        rx: cmd_rx,
                        desktop_ok: desk_flag,
                        busy: BusyRetry::default(),
                        busy_write: BusyRetry::default(),
                    });
                });
                let _ = ready_tx.send(Some(hwnd as usize));
                run_message_loop();
                HOST_STATE.with(|cell| { cell.borrow_mut().take(); });
            })
            .ok()?;

        let hwnd = ready_rx.recv().ok()??;
        Some(Box::new(Self {
            hwnd: AtomicU64::new(hwnd as u64),
            desktop_ok,
            cmd_tx,
            events_rx: Mutex::new(Some(ev_rx)),
        }))
    }

    fn post_cmd(&self, cmd: HostThreadCmd) -> bool {
        let hwnd = self.hwnd.load(Ordering::Acquire) as HWND;
        if hwnd.is_null() || self.cmd_tx.send(cmd).is_err() {
            return false;
        }
        unsafe { PostMessageW(hwnd, WM_APP_RUN_CMD, 0, 0) != 0 }
    }
}

impl Drop for WinHostClipboardSession {
    fn drop(&mut self) {
        let hwnd = self.hwnd.swap(0, Ordering::AcqRel) as HWND;
        if !hwnd.is_null() {
            // 不等线程退出：这里在异步线程上，它可能正忙着打开剪贴板或转换图片
            unsafe { PostMessageW(hwnd, WM_APP_STOP, 0, 0) };
        }
    }
}

impl HostClipboardSession for WinHostClipboardSession {
    fn take_events(&mut self) -> Option<mpsc::Receiver<HostClipboardEvent>> {
        self.events_rx.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn is_desktop_available(&self) -> bool {
        self.desktop_ok.load(Ordering::Acquire)
    }

    fn set_remote_offer(&self, seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String>) {
        let _ = self.post_cmd(HostThreadCmd::SetRemoteOffer { seq, formats, content_hash });
    }

    fn complete_remote_fetch(&self, seq: u64, payload: ClipboardPayload, content_hash: String) -> bool {
        let (tx, rx) = std::sync::mpsc::channel();
        if !self.post_cmd(HostThreadCmd::CompleteFetch { seq, payload, hash: content_hash, reply: tx }) {
            return false;
        }
        rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false)
    }

    fn read_local(&self, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
        let (tx, rx) = std::sync::mpsc::channel();
        if !self.post_cmd(HostThreadCmd::ReadLocal { seq, format, reply: tx }) {
            return Err((ClipboardErrorCode::Internal, "剪贴板线程不可用".into()));
        }
        rx.recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| Err((ClipboardErrorCode::Busy, "读取远程剪贴板超时".into())))
    }

    fn set_enabled(&self, enabled: bool) {
        let _ = self.post_cmd(HostThreadCmd::SetEnabled(enabled));
    }
}

// ---------- 无系统副作用单元测试（FakeClipboardOs） ----------

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeOs {
        seq: u32,
        flags: FormatFlags,
        text: Option<String>,
        image: Option<Vec<u8>>,
        /// 当前占位是不是引擎自己写的
        owned: bool,
        /// 被别的程序占着，打不开
        busy: bool,
        /// 每次写入真实内容时是否允许记入历史
        recorded: Vec<bool>,
        placeholder_writes: Vec<Vec<ClipboardFormat>>,
    }

    impl FakeOs {
        fn new() -> Self {
            Self {
                seq: 1,
                flags: FormatFlags::default(),
                text: None,
                image: None,
                owned: false,
                busy: false,
                recorded: Vec::new(),
                placeholder_writes: Vec::new(),
            }
        }

        fn user_copy_text(&mut self, s: &str) {
            self.seq += 1;
            self.owned = false;
            self.text = Some(s.into());
            self.image = None;
            self.flags = FormatFlags { has_text: true, ..Default::default() };
        }
    }

    impl ClipboardOs for FakeOs {
        fn sequence_number(&self) -> u32 { self.seq }
        fn inspect_formats(&self) -> Option<FormatFlags> { (!self.busy).then_some(self.flags) }
        fn read_text_utf8(&self) -> Result<String, (ClipboardErrorCode, String)> {
            self.text.clone().ok_or_else(|| (ClipboardErrorCode::Stale, "empty".into()))
        }
        fn read_image_raw(&self) -> Result<RawImage, (ClipboardErrorCode, String)> {
            self.image.clone().map(RawImage::Png).ok_or_else(|| (ClipboardErrorCode::Stale, "empty".into()))
        }
        fn write_placeholder(&mut self, formats: &[ClipboardFormat]) -> bool {
            self.seq += 1;
            self.owned = true;
            self.text = None;
            self.image = None;
            self.flags = FormatFlags {
                has_text: formats.contains(&ClipboardFormat::Text),
                has_image: formats.contains(&ClipboardFormat::Image),
                has_internal: true,
                has_exclude: true,
                has_hdrop: false,
                no_history: true,
            };
            self.placeholder_writes.push(formats.to_vec());
            true
        }
        fn fill_placeholder(
            &mut self,
            _formats: &[ClipboardFormat],
            filled: &[ClipboardPayload],
            _contents: &[SystemFormat],
            record: bool,
        ) -> bool {
            if !self.owned {
                return false;
            }
            self.seq += 1;
            self.flags.has_exclude = false;
            self.flags.no_history = !record;
            self.recorded.push(record);
            for payload in filled {
                match payload {
                    ClipboardPayload::Text(s) => self.text = Some(s.clone()),
                    ClipboardPayload::ImagePng(b) => self.image = Some(b.clone()),
                }
            }
            true
        }
    }

    #[test]
    fn dib_and_png_roundtrip_and_reject_corrupt_or_oversized() {
        // 2x2 24-bit 自底向上 BI_RGB: 底行蓝/绿，顶行红/白
        let mut dib24 = vec![0u8; 40 + 2 * 8];
        dib24[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib24[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib24[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib24[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib24[14..16].copy_from_slice(&24u16.to_le_bytes());
        // y=0 (底行): B=255,G=0,R=0 | B=0,G=255,R=0
        dib24[40..46].copy_from_slice(&[255, 0, 0, 0, 255, 0]);
        // y=1 (顶行): B=0,G=0,R=255 | B=255,G=255,R=255
        dib24[48..54].copy_from_slice(&[0, 0, 255, 255, 255, 255]);

        let png = dib_to_png(&dib24).unwrap();
        let back = png_to_dib(&png).unwrap();
        assert_eq!(i32::from_le_bytes(back[4..8].try_into().unwrap()), 2);
        assert_eq!(i32::from_le_bytes(back[8..12].try_into().unwrap()), 2);
        assert_eq!(&back[40..48], &[255, 0, 0, 255, 0, 255, 0, 255]);
        assert_eq!(&back[48..56], &[0, 0, 255, 255, 255, 255, 255, 255]);

        // 32-bit 自顶向下 BI_BITFIELDS
        let mut dib32 = vec![0u8; 56 + 4];
        dib32[0..4].copy_from_slice(&56u32.to_le_bytes());
        dib32[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib32[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        dib32[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib32[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        dib32[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        dib32[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        dib32[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        dib32[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes());
        dib32[56..60].copy_from_slice(&[10, 20, 30, 255]);
        let png32 = dib_to_png(&dib32).unwrap();
        let back32 = png_to_dib(&png32).unwrap();
        assert_eq!(&back32[40..44], &[10, 20, 30, 255]);

        // 拒绝超大尺寸头
        let mut huge = vec![0u8; 40];
        huge[0..4].copy_from_slice(&40u32.to_le_bytes());
        huge[4..8].copy_from_slice(&16000i32.to_le_bytes());
        huge[8..12].copy_from_slice(&16000i32.to_le_bytes());
        huge[14..16].copy_from_slice(&32u16.to_le_bytes());
        assert!(dib_to_png(&huge).is_err());
        assert!(png_to_dib(b"corrupt").is_err());
    }

    #[test]
    fn focus_boundary_and_multi_session_isolation() {
        let mut os = FakeOs::new();
        os.user_copy_text("initial");
        let mut core = ControllerClipboardCore::new(os.seq);
        let (tx_a, mut rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        core.register(1, tx_a);
        core.register(2, tx_b);
        core.set_sync_active(1, true);
        core.set_sync_active(2, true);

        // 初始单向同步仅主控 → 被控发出 1 条，不写主控剪贴板
        let init = core.initial_offer(1, &os).unwrap();
        assert_eq!(init.1, vec![ClipboardFormat::Text]);
        assert!(os.placeholder_writes.is_empty());
        assert!(core.initial_offer(1, &os).is_none());

        // 聚焦 A 时收到 A 的远端 Offer：不立即写本机占位（避免惊动输入法/Win+V）
        core.on_focus_gained(1);
        core.on_remote_offer(1, 10, vec![ClipboardFormat::Text], None, &mut os, Instant::now());
        assert!(os.placeholder_writes.is_empty());

        // A 失焦切回本机应用：此刻才写延迟呈现占位
        core.on_focus_lost(1, &mut os, Instant::now());
        assert_eq!(os.placeholder_writes.len(), 1);

        // 切到 B：绝不把来自 A 的内容转发给 B
        let _ = rx_b.try_recv();
        core.on_focus_gained(2);
        assert!(rx_b.try_recv().is_err());

        // 本机在后台用户新复制后，切回 B 才推送给 B，不会广播给 A
        core.on_focus_lost(2, &mut os, Instant::now());
        let _ = rx_a.try_recv();
        os.user_copy_text("from-local-for-b");
        core.on_clipboard_updated(&os, Instant::now());
        assert!(rx_a.try_recv().is_err());
        assert!(rx_b.try_recv().is_err());
        core.on_focus_gained(2);
        assert!(matches!(rx_b.try_recv().unwrap(), ClientClipboardEvent::LocalOffer { .. }));
        assert!(rx_a.try_recv().is_err());
    }

    #[test]
    fn non_blocking_render_user_override_hdrop_and_ping_pong_dedup() {
        let mut os = FakeOs::new();
        let mut core = ControllerClipboardCore::new(os.seq);
        let (tx, mut rx) = mpsc::channel(8);
        core.register(1, tx);
        core.set_sync_active(1, true);
        let now = Instant::now();

        // 远端 Offer + 失焦占位
        core.on_remote_offer(1, 20, vec![ClipboardFormat::Text], None, &mut os, now);
        core.on_focus_lost(1, &mut os, now);

        // 第一次粘贴时占位还没有内容：只异步发起 FetchRequested
        core.on_render_format(ClipboardFormat::Text);
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientClipboardEvent::FetchRequested { remote_seq: 20, format: ClipboardFormat::Text }
        ));

        // 拉取期间用户在本机新复制：占位不再归自己 → 写回必须丢弃，用户内容完整保留
        os.user_copy_text("user-wins");
        let applied = core.complete_remote_fetch(
            1,
            20,
            ClipboardPayload::Text("remote-late".into()),
            content_hash(b"remote-late"),
            &mut os,
            now,
        );
        assert!(!applied);
        assert_eq!(os.text.as_deref(), Some("user-wins"));

        // 正常完成写回 + 模拟微信输入法把刚同步的内容复写回剪贴板 → 哈希滑窗去重不回传
        core.on_remote_offer(1, 21, vec![ClipboardFormat::Text], None, &mut os, now);
        core.on_focus_lost(1, &mut os, now);
        let hash = content_hash(b"synced-hello");
        assert!(core.complete_remote_fetch(
            1,
            21,
            ClipboardPayload::Text("synced-hello".into()),
            hash.clone(),
            &mut os,
            now,
        ));
        assert_eq!(os.text.as_deref(), Some("synced-hello"));
        core.on_focus_gained(1);
        let _ = rx.try_recv();
        os.user_copy_text("synced-hello"); // 外部输入法去掉 internal 标记重新写入同一文本
        core.on_clipboard_updated(&os, now + Duration::from_millis(50));
        assert!(rx.try_recv().is_err(), "哈希命中滑窗应掐断乒乓");

        // CF_HDROP 文件与密码管理器排除标记均跳过
        os.seq += 1;
        os.flags = FormatFlags { has_text: true, has_hdrop: true, ..Default::default() };
        core.on_clipboard_updated(&os, now + Duration::from_millis(100));
        assert!(rx.try_recv().is_err());

        // 看图软件复制图片时会同时放入图片和文件路径：只同步图片，不带路径
        os.seq += 1;
        os.flags = FormatFlags { has_text: true, has_hdrop: true, has_image: true, ..Default::default() };
        os.text = Some("C:\\private\\a.jpg".into());
        core.on_clipboard_updated(&os, now + Duration::from_millis(120));
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientClipboardEvent::LocalOffer { formats, content_hash: None, .. }) if formats == [ClipboardFormat::Image]
        ));

        os.seq += 1;
        os.flags = FormatFlags { has_text: true, has_exclude: true, ..Default::default() };
        core.on_clipboard_updated(&os, now + Duration::from_millis(150));
        assert!(rx.try_recv().is_err());
    }

    fn controller(os: &FakeOs) -> (ControllerClipboardCore, mpsc::Receiver<ClientClipboardEvent>) {
        let mut core = ControllerClipboardCore::new(os.seq);
        let (tx, rx) = mpsc::channel(8);
        core.register(1, tx);
        core.set_sync_active(1, true);
        (core, rx)
    }

    #[test]
    fn busy_clipboard_does_not_lose_the_hosts_offer() {
        let mut os = FakeOs::new();
        let (tx, _rx) = mpsc::channel(8);
        let mut core = HostClipboardCore::new(os.seq, true, tx);
        core.set_enabled(true, &os);
        let now = Instant::now();
        os.busy = true;
        assert!(!core.set_remote_offer(1, vec![ClipboardFormat::Text], None, &mut os, now));
        assert!(!core.write_remote_offer(&mut os, now));
        os.busy = false;
        assert!(core.write_remote_offer(&mut os, now));
        assert_eq!(os.placeholder_writes.len(), 1);
        assert!(matches!(core.origin, HostOrigin::Remote { remote_seq: 1, .. }));

        // 占着剪贴板的程序写了新内容：旧条目不能盖上去
        os.busy = true;
        assert!(!core.set_remote_offer(2, vec![ClipboardFormat::Text], None, &mut os, now));
        os.busy = false;
        os.user_copy_text("newer");
        assert!(core.write_remote_offer(&mut os, now));
        assert_eq!(os.placeholder_writes.len(), 1);
    }

    #[test]
    fn busy_clipboard_does_not_lose_the_controllers_offer() {
        let mut os = FakeOs::new();
        let (mut core, _rx) = controller(&os);
        let now = Instant::now();
        let text = || vec![ClipboardFormat::Text];
        core.on_focus_gained(1);
        core.on_remote_offer(1, 1, text(), None, &mut os, now);
        os.busy = true;
        assert!(!core.on_focus_lost(1, &mut os, now));
        assert!(!core.retry_publish(&mut os, now));
        os.busy = false;
        assert!(core.retry_publish(&mut os, now));
        assert_eq!(os.placeholder_writes.len(), 1);

        // 晚到的通知撞上占用，也要补写
        os.busy = true;
        assert!(!core.on_remote_offer(1, 2, text(), None, &mut os, now));
        os.busy = false;
        assert!(core.retry_publish(&mut os, now));
        assert_eq!(os.placeholder_writes.len(), 2);

        // 已经切回会话窗口就不写了
        core.on_focus_gained(1);
        core.on_remote_offer(1, 3, text(), None, &mut os, now);
        os.busy = true;
        assert!(!core.on_focus_lost(1, &mut os, now));
        core.on_focus_gained(1);
        os.busy = false;
        assert!(core.retry_publish(&mut os, now));
        assert_eq!(os.placeholder_writes.len(), 2);
    }

    #[test]
    fn initial_offer_read_too_slowly_is_sent_as_an_event() {
        let mut os = FakeOs::new();
        os.user_copy_text("copied before connecting");
        let (mut core, mut rx) = controller(&os);
        let (reply, waiting) = std::sync::mpsc::channel();
        drop(waiting);
        core.reply_initial_offer(1, &os, reply);
        assert!(matches!(rx.try_recv(), Ok(ClientClipboardEvent::LocalOffer { seq: 1, .. })));
    }

    /// 剪贴板线程正忙着转换大图时，打开会话、切换控制和结束会话都只是排队，不能跟着卡住。
    #[test]
    fn switching_control_does_not_wait_for_the_clipboard_thread() {
        let (hub, queued) = detached_hub();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (ctrl, session) = hub.register_session();
            session.set_sync_active(true);
            ctrl.revoke();
            ctrl.unregister();
            let _ = done.send(());
        });
        finished.recv_timeout(Duration::from_secs(2)).expect("在等剪贴板线程");
        assert_eq!(queued(), ["register", "active", "inactive", "unregister"]);
    }

    /// PNG 的四种颜色类型都要转成自底向上的 BGRA。
    #[test]
    fn png_color_types_become_bottom_up_bgra() {
        use png::ColorType::{Grayscale, GrayscaleAlpha, Rgb, Rgba};
        // 1×2 的图：上面一个像素、下面一个像素
        for (color, data, top, bottom) in [
            (Rgba, &[1u8, 2, 3, 4, 5, 6, 7, 8][..], [3u8, 2, 1, 4], [7u8, 6, 5, 8]),
            (Rgb, &[1, 2, 3, 5, 6, 7], [3, 2, 1, 255], [7, 6, 5, 255]),
            (Grayscale, &[1, 5], [1, 1, 1, 255], [5, 5, 5, 255]),
            (GrayscaleAlpha, &[1, 4, 5, 8], [1, 1, 1, 4], [5, 5, 5, 8]),
        ] {
            let mut file = Vec::new();
            let mut encoder = png::Encoder::new(&mut file, 1, 2);
            encoder.set_color(color);
            encoder.write_header().unwrap().write_image_data(data).unwrap();
            let dib = png_to_dib(&file).unwrap();
            assert_eq!(dib[40..], [bottom, top].concat(), "{color:?}");
        }
    }

    #[test]
    fn older_remote_offer_never_replaces_newer_local_copy() {
        let mut os = FakeOs::new();
        let (mut core, mut rx) = controller(&os);
        let now = Instant::now();
        core.on_remote_offer(1, 1, vec![ClipboardFormat::Text], None, &mut os, now);
        os.user_copy_text("local-newer");
        assert!(core.on_clipboard_updated(&os, now));

        // 切进远程窗口粘贴，再切回本机：本机内容还在，远端也仍能取到
        core.on_focus_gained(1);
        let ClientClipboardEvent::LocalOffer { seq, .. } = rx.try_recv().unwrap() else { panic!() };
        core.on_focus_lost(1, &mut os, now);
        assert!(os.placeholder_writes.is_empty());
        assert!(core.read_local(1, seq, ClipboardFormat::Text, &os).is_ok());
    }

    #[test]
    fn remote_offer_arriving_just_after_focus_lost_is_published() {
        let mut os = FakeOs::new();
        let (mut core, _rx) = controller(&os);
        let now = Instant::now();
        let offer = |core: &mut ControllerClipboardCore, os: &mut FakeOs, seq, at| {
            core.on_remote_offer(1, seq, vec![ClipboardFormat::Text], None, os, at);
            os.placeholder_writes.len()
        };
        core.on_focus_gained(1);
        core.on_focus_lost(1, &mut os, now);
        assert_eq!(offer(&mut core, &mut os, 1, now + Duration::from_millis(200)), 1);
        // 早已切回本机：远端后台的复制不打扰本机
        assert_eq!(offer(&mut core, &mut os, 2, now + Duration::from_secs(5)), 1);
        // 切回后用户已在本机复制过
        core.on_focus_gained(1);
        core.on_focus_lost(1, &mut os, now + Duration::from_secs(6));
        assert_eq!(os.placeholder_writes.len(), 2);
        os.user_copy_text("mine");
        core.on_clipboard_updated(&os, now + Duration::from_secs(6));
        assert_eq!(offer(&mut core, &mut os, 3, now + Duration::from_millis(6200)), 2);
    }

    #[test]
    fn late_remote_offer_never_replaces_a_copy_still_being_debounced() {
        let mut os = FakeOs::new();
        let (mut core, _rx) = controller(&os);
        let now = Instant::now();
        let text = vec![ClipboardFormat::Text];
        core.on_focus_gained(1);
        core.on_focus_lost(1, &mut os, now);
        // 连着两条迟到的都写入：自己写占位不算本机有新内容
        for seq in 1..=2 {
            core.on_remote_offer(1, seq, text.clone(), None, &mut os, now);
        }
        assert_eq!(os.placeholder_writes.len(), 2);
        // 本机刚复制，防抖或剪贴板忙，还没处理到
        os.user_copy_text("mine");
        core.on_remote_offer(1, 3, text, None, &mut os, now);
        assert_eq!(os.placeholder_writes.len(), 2);
        assert!(core.on_clipboard_updated(&os, now));
        assert!(matches!(core.origin, LocalOrigin::User { .. }));
    }

    #[test]
    fn busy_clipboard_is_retried_a_limited_number_of_times() {
        let mut busy = BusyRetry::default();
        let delays: Vec<_> = std::iter::from_fn(|| busy.retry_after(false)).collect();
        assert_eq!(delays, [200, 400, 800, 1600, 3200, 6400]);
        assert_eq!(busy.retry_after(false), None);
        assert_eq!(busy.retry_after(true), None);
        assert_eq!(busy.retry_after(false), Some(200));
    }

    #[test]
    fn copying_synced_content_again_after_other_content_is_sent() {
        let mut os = FakeOs::new();
        let (tx, mut rx) = mpsc::channel(8);
        let mut core = HostClipboardCore::new(os.seq, true, tx);
        core.set_enabled(true, &os);
        let now = Instant::now();
        let hash = content_hash(b"A");
        core.set_remote_offer(1, vec![ClipboardFormat::Text], Some(hash.clone()), &mut os, now);
        assert!(core.complete_remote_fetch(1, ClipboardPayload::Text("A".into()), hash.clone(), &mut os, now));
        assert!(core.on_clipboard_updated(&os, now));

        for text in ["B", "A", "B"] {
            os.user_copy_text(text);
            assert!(core.on_clipboard_updated(&os, now));
            assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalChanged { .. })), "{text}");
        }
        // 远端也一样：换过内容后再次复制 A，仍要写入
        core.set_remote_offer(2, vec![ClipboardFormat::Text], Some(hash), &mut os, now);
        assert_eq!(os.placeholder_writes.len(), 2);
    }

    #[test]
    fn content_already_delivered_by_another_tool_is_not_written_again() {
        let mut os = FakeOs::new();
        let (tx, mut rx) = mpsc::channel(8);
        let mut core = HostClipboardCore::new(os.seq, true, tx);
        core.set_enabled(true, &os);
        let now = Instant::now();
        let text = vec![ClipboardFormat::Text];

        // 别的工具先到：不再写占位，本机可直接粘贴
        os.user_copy_text("A");
        core.set_remote_offer(1, text.clone(), Some(content_hash(b"A")), &mut os, now);
        assert!(os.placeholder_writes.is_empty());

        // 别的工具后到，内容还没取回：不当成本机新复制传回对端
        core.set_remote_offer(2, text.clone(), Some(content_hash(b"B")), &mut os, now);
        os.user_copy_text("B");
        core.on_destroy_clipboard();
        assert!(matches!(rx.try_recv(), Ok(HostClipboardEvent::LocalOverride { .. })));
        core.on_clipboard_updated(&os, now);
        assert!(rx.try_recv().is_err());

        // 没带哈希的大段文字：换行写法不同也认得出，能粘贴但不重复记入历史
        os.user_copy_text("C\n1");
        core.set_remote_offer(3, text.clone(), None, &mut os, now);
        assert!(core.complete_remote_fetch(3, ClipboardPayload::Text("C\r\n1".into()), "c".into(), &mut os, now));
        // 新内容照常记入，连续再来一次则不再记
        for seq in 4..=5 {
            core.set_remote_offer(seq, text.clone(), None, &mut os, now);
            assert!(core.complete_remote_fetch(seq, ClipboardPayload::Text("D".into()), "d".into(), &mut os, now));
        }
        assert_eq!(os.recorded, [false, true, false]);
    }

    #[test]
    fn controller_ignores_remote_content_delivered_by_another_tool() {
        let mut os = FakeOs::new();
        let (mut core, mut rx) = controller(&os);
        let now = Instant::now();
        core.on_focus_gained(1);
        core.on_remote_offer(1, 1, vec![ClipboardFormat::Text], Some(content_hash(b"A")), &mut os, now);
        os.user_copy_text("A");
        core.on_clipboard_updated(&os, now);
        assert!(rx.try_recv().is_err());
        core.on_focus_lost(1, &mut os, now);
        assert!(os.placeholder_writes.is_empty());
        assert_eq!(os.text.as_deref(), Some("A"));
    }

    #[test]
    fn noisy_photo_from_a_phone_fits() {
        let (width, height) = (4032usize, 3024usize);
        let mut dib = vec![0u8; 40 + width * height * 4];
        dib[0] = 40;
        dib[4..8].copy_from_slice(&(width as u32).to_le_bytes());
        dib[8..12].copy_from_slice(&(height as u32).to_le_bytes());
        dib[12] = 1;
        dib[14] = 32;
        let mut noise = 1u32;
        for px in dib[40..].as_chunks_mut::<4>().0 {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            *px = (noise & 0x0F0F_0F0F).to_le_bytes();
        }
        let png = dib_to_png(&dib).unwrap();
        assert!(png.len() > 16 * 1024 * 1024);
        assert_eq!(image_key(&png_to_dib(&png).unwrap()), image_key(&dib));
    }

    #[test]
    fn same_picture_in_different_encodings_matches() {
        let mut dib = vec![0u8; 40 + 16];
        dib[0] = 40;
        dib[4] = 2;
        dib[8] = 2;
        dib[12] = 1;
        dib[14] = 32;
        dib[40..44].copy_from_slice(&[1, 2, 3, 0]);
        dib[48..52].copy_from_slice(&[4, 5, 6, 255]);
        let key = image_key(&dib);
        assert!(key.is_some());
        assert_eq!(image_key(&png_to_dib(&dib_to_png(&dib).unwrap()).unwrap()), key);
        // 同一张图写成自顶向下、或 24 位（每行补齐到 4 字节）
        let mut top_down = dib.clone();
        top_down[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        top_down[40..56].rotate_left(8);
        assert_eq!(image_key(&top_down), key);
        let mut rgb = dib[..40].to_vec();
        rgb[14] = 24;
        for row in dib[40..].chunks(8) {
            rgb.extend([&row[..3], &row[4..7], &[0, 0]].concat());
        }
        assert_eq!(image_key(&rgb), key);
        dib[40] = 9;
        assert_ne!(image_key(&dib), key);
        assert_eq!(image_key(&dib[..50]), None);
    }

    #[test]
    fn host_desktop_lock_pauses_and_skips_stale_content() {
        let mut os = FakeOs::new();
        let (tx, mut rx) = mpsc::channel(8);
        let mut core = HostClipboardCore::new(os.seq, true, tx);
        core.set_enabled(true, &os);

        os.user_copy_text("desktop-ok");
        core.on_clipboard_updated(&os, Instant::now());
        let HostClipboardEvent::LocalChanged { seq, .. } = rx.try_recv().unwrap() else { panic!() };
        assert!(core.read_local(seq, ClipboardFormat::Text, &os).is_ok());

        // 锁屏：通知不可用，拒绝读写，且不补发锁屏期间的变化
        core.on_desktop_available(false, &os);
        assert!(matches!(rx.try_recv().unwrap(), HostClipboardEvent::DesktopAvailable(false)));
        assert_eq!(core.read_local(seq, ClipboardFormat::Text, &os).unwrap_err().0, ClipboardErrorCode::DesktopLocked);
        os.user_copy_text("during-lock");
        core.on_clipboard_updated(&os, Instant::now());
        assert!(rx.try_recv().is_err());

        // 解锁：重设基线不补发锁屏时的数据
        core.on_desktop_available(true, &os);
        assert!(matches!(rx.try_recv().unwrap(), HostClipboardEvent::DesktopAvailable(true)));
        core.on_clipboard_updated(&os, Instant::now());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn host_can_still_paste_a_remote_copy_after_sync_was_paused() {
        let mut os = FakeOs::new();
        let (tx, mut rx) = mpsc::channel(8);
        let mut core = HostClipboardCore::new(os.seq, true, tx);
        core.set_enabled(true, &os);
        let fetched = |rx: &mut mpsc::Receiver<HostClipboardEvent>| {
            std::iter::from_fn(|| rx.try_recv().ok())
                .any(|ev| matches!(ev, HostClipboardEvent::FetchRequested { remote_seq: 5, .. }))
        };
        let text = || ClipboardPayload::Text("remote".into());

        core.set_remote_offer(5, vec![ClipboardFormat::Text], None, &mut os, Instant::now());
        // 锁屏或 UAC：期间不取内容，解锁后照常
        core.on_desktop_available(false, &os);
        core.set_enabled(false, &os);
        core.on_render_format(ClipboardFormat::Text);
        assert!(!fetched(&mut rx));
        assert!(!core.complete_remote_fetch(5, text(), "h".into(), &mut os, Instant::now()));
        core.on_desktop_available(true, &os);
        core.set_enabled(true, &os);
        core.on_render_format(ClipboardFormat::Text);
        assert!(fetched(&mut rx));

        // 切到仅观看再切回来，同样能取到
        core.set_enabled(false, &os);
        core.set_enabled(true, &os);
        core.on_render_format(ClipboardFormat::Text);
        assert!(fetched(&mut rx));
        assert!(core.complete_remote_fetch(5, text(), "h".into(), &mut os, Instant::now()));
        assert_eq!(os.text.as_deref(), Some("remote"));

        // 暂停期间本机复制了别的，恢复后不再去取
        core.set_remote_offer(6, vec![ClipboardFormat::Text], None, &mut os, Instant::now());
        core.on_desktop_available(false, &os);
        core.on_destroy_clipboard();
        os.user_copy_text("local");
        core.on_desktop_available(true, &os);
        while rx.try_recv().is_ok() {}
        core.on_render_format(ClipboardFormat::Text);
        assert!(rx.try_recv().is_err());
        assert!(!core.complete_remote_fetch(6, text(), "h".into(), &mut os, Instant::now()));
        assert_eq!(os.text.as_deref(), Some("local"));
    }
}

/// 用真实的 Win32 剪贴板验证：序号变化和同步回调这类行为，内存里的假剪贴板测不出来。
#[cfg(test)]
mod real_clipboard {
    use super::*;
    use windows_sys::Win32::{
        Foundation::GENERIC_ALL,
        System::StationsAndDesktops::{CreateDesktopW, CreateWindowStationW, SetProcessWindowStation, SetThreadDesktop},
    };

    pub(super) const ISOLATED: &str = "GGYC_TEST_ISOLATED_CLIPBOARD";

    /// 每个窗口站有自己的剪贴板。在子进程里新建一个再跑测试内容，不碰开发者正在用的剪贴板；
    /// 窗口过程里 panic 会直接中止进程，也只影响子进程。
    fn isolated(test: &str, body: impl FnOnce()) {
        if std::env::var_os(ISOLATED).is_some() {
            unsafe {
                let station = CreateWindowStationW(null(), 0, 0x000F_037F, null());
                assert!(!station.is_null() && SetProcessWindowStation(station) != 0);
                let desktop = CreateDesktopW(wide("Default").as_ptr(), null(), null(), 0, GENERIC_ALL, null());
                assert!(!desktop.is_null() && SetThreadDesktop(desktop) != 0);
            }
            return body();
        }
        // 普通权限只能用系统按登录会话命名的那一个窗口站，几个子进程会共用它，所以依次跑
        static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
        let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([&format!("clipboard::real_clipboard::{test}"), "--exact", "--nocapture"])
            .env(ISOLATED, "1")
            .output()
            .unwrap();
        let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success() && stdout.contains("1 passed"), "{}\n{stdout}\n{stderr}", out.status);
    }

    /// 模拟另一个程序：自己有窗口，会读也会写剪贴板。
    struct OtherApp(Win32ClipboardOs);

    impl OtherApp {
        fn new() -> Self {
            let class = wide("STATIC");
            let hwnd = unsafe {
                CreateWindowExW(
                    0, class.as_ptr(), null(), 0, 0, 0, 0, 0, HWND_MESSAGE, null_mut(), null_mut(), null(),
                )
            };
            assert!(!hwnd.is_null());
            Self(Win32ClipboardOs { hwnd })
        }

        /// 写完就关窗口：测试线程不处理消息，留着窗口会让之后清空剪贴板的一方等它回应。
        fn copy(&self, text: &str) {
            self.copy_formats(system_formats(&ClipboardPayload::Text(text.into())));
        }

        fn copy_formats(&self, contents: Vec<SystemFormat>) {
            let writer = Self::new();
            let _guard = ClipboardGuard::open_with_backoff(writer.0.hwnd).unwrap();
            unsafe {
                assert!(EmptyClipboard() != 0);
                for (format, bytes) in contents {
                    assert!(set_global_bytes(format, &bytes));
                }
            }
            drop(_guard);
            unsafe { DestroyWindow(writer.0.hwnd) };
        }

        fn paste(&self) -> Option<String> {
            self.0.read_text_utf8().ok()
        }

        /// (能否进 Win+V, 能否上传云剪贴板)
        fn history_and_cloud_allowed(&self) -> (bool, bool) {
            let fmts = RegisteredFormats::get();
            let has = |f: u32| unsafe { IsClipboardFormatAvailable(f) != 0 };
            let excluded = has(fmts.exclude_monitor);
            (!excluded && !has(fmts.can_history), !excluded && !has(fmts.can_cloud))
        }

        fn paste_image(&self) -> bool {
            self.0.read_image_raw().is_ok()
        }
    }

    fn test_png() -> Vec<u8> {
        let mut dib = vec![0u8; 40 + 16];
        dib[0] = 40;
        dib[4] = 2;
        dib[8] = 2;
        dib[12] = 1;
        dib[14] = 32;
        dib_to_png(&dib).unwrap()
    }

    const BOTH: [ClipboardFormat; 2] = [ClipboardFormat::Text, ClipboardFormat::Image];

    #[test]
    fn host_pastes_after_fetch_and_yields_to_new_copy() {
        isolated("host_pastes_after_fetch_and_yields_to_new_copy", || {
            let app = OtherApp::new();
            let mut host = WinHostClipboardSession::start().unwrap();
            let mut events = host.take_events().unwrap();
            host.set_enabled(true);
            // 连续三条：每条都会换掉自己的上一个占位
            for seq in 1..=3 {
                host.set_remote_offer(seq, BOTH.to_vec(), None);
                let _ = host.read_local(0, ClipboardFormat::Text); // 等上一条处理完
            }
            assert_eq!(app.history_and_cloud_allowed(), (false, false));
            assert_eq!(app.paste(), None);
            assert!(matches!(
                events.blocking_recv(),
                Some(HostClipboardEvent::FetchRequested { remote_seq: 3, format: ClipboardFormat::Text })
            ));
            assert!(!host.complete_remote_fetch(2, ClipboardPayload::Text("旧".into()), "old".into()));
            assert!(host.complete_remote_fetch(3, ClipboardPayload::Text("你好🙂".into()), "h".into()));
            assert_eq!(app.paste().as_deref(), Some("你好🙂"));
            // 粘贴过的内容进 Win+V，但不上传云剪贴板
            assert_eq!(app.history_and_cloud_allowed(), (true, false));

            // 取了文本后图片仍可按需取
            assert!(!app.paste_image());
            assert!(matches!(
                events.blocking_recv(),
                Some(HostClipboardEvent::FetchRequested { remote_seq: 3, format: ClipboardFormat::Image })
            ));
            assert!(host.complete_remote_fetch(3, ClipboardPayload::ImagePng(test_png()), "p".into()));
            assert!(app.paste_image());
            assert_eq!(app.paste().as_deref(), Some("你好🙂"));

            // 自己写的内容不回传；其他程序新复制的内容不被迟到的结果盖掉，并照常同步
            std::thread::sleep(Duration::from_millis(150));
            let extra = events.try_recv().ok();
            assert!(extra.is_none(), "{extra:?}");
            // 连续两次同样的图片：都能粘贴，只有第一次记入历史
            for (seq, recorded) in [(10, true), (11, false)] {
                host.set_remote_offer(seq, vec![ClipboardFormat::Image], None);
                assert!(host.complete_remote_fetch(seq, ClipboardPayload::ImagePng(test_png()), "p".into()));
                assert!(app.paste_image());
                assert_eq!(app.history_and_cloud_allowed(), (recorded, false));
            }
            // 其他工具先送到了同样的大段文字：不重复记入
            app.copy("别的工具\n送来的");
            host.set_remote_offer(12, vec![ClipboardFormat::Text], None);
            assert!(host.complete_remote_fetch(12, ClipboardPayload::Text("别的工具\r\n送来的".into()), "t".into()));
            assert_eq!(app.paste().as_deref(), Some("别的工具\r\n送来的"));
            assert_eq!(app.history_and_cloud_allowed(), (false, false));
            std::thread::sleep(Duration::from_millis(150));
            while events.try_recv().is_ok() {}

            host.set_remote_offer(4, BOTH.to_vec(), None);
            let _ = host.read_local(0, ClipboardFormat::Text);
            app.copy("用户新复制");
            assert!(!host.complete_remote_fetch(4, ClipboardPayload::Text("迟到".into()), "late".into()));
            assert_eq!(app.paste().as_deref(), Some("用户新复制"));
            assert!(matches!(
                events.blocking_recv(),
                Some(HostClipboardEvent::LocalOverride { cancelled_remote_seq: 4 })
            ));
            let Some(HostClipboardEvent::LocalChanged { seq, .. }) = events.blocking_recv() else { panic!() };
            assert_eq!(
                host.read_local(seq, ClipboardFormat::Text),
                Ok(ClipboardPayload::Text("用户新复制".into()))
            );
        });
    }

    #[test]
    fn picture_copied_with_its_file_is_synced() {
        isolated("picture_copied_with_its_file_is_synced", || {
            let app = OtherApp::new();
            let mut host = WinHostClipboardSession::start().unwrap();
            let mut events = host.take_events().unwrap();
            host.set_enabled(true);
            let _ = host.read_local(0, ClipboardFormat::Text);
            // DROPFILES：20 字节头 + 以空字符结尾的宽字符路径列表
            let mut files = vec![0u8; 20];
            files[0] = 20;
            files[16] = 1;
            files.extend(wide("C:\\a.jpg").into_iter().chain([0]).flat_map(u16::to_ne_bytes));

            app.copy_formats(vec![(CF_HDROP, files.clone().into())]);
            std::thread::sleep(Duration::from_millis(150));
            assert!(events.try_recv().is_err());

            let dib = png_to_dib(&test_png()).unwrap();
            app.copy_formats(vec![(CF_HDROP, files.into()), (CF_DIB, dib.into())]);
            let Some(HostClipboardEvent::LocalChanged { seq, formats, .. }) = events.blocking_recv() else { panic!() };
            assert_eq!(formats, [ClipboardFormat::Image]);
            assert!(matches!(host.read_local(seq, ClipboardFormat::Image), Ok(ClipboardPayload::ImagePng(_))));
        });
    }

    #[test]
    fn controller_pastes_after_fetch() {
        isolated("controller_pastes_after_fetch", || {
            let app = OtherApp::new();
            let hub = ControllerClipboardHub::global().unwrap();
            let (ctrl, mut session) = hub.register_session();
            let mut events = session.take_events().unwrap();
            session.set_sync_active(true);
            for seq in 1..=3 {
                ctrl.on_focus_gained();
                session.on_remote_offer(seq, vec![ClipboardFormat::Text], None);
                ctrl.on_focus_lost();
                let _ = session.read_local(0, ClipboardFormat::Text); // 等上一条处理完
            }
            assert_eq!(app.paste(), None);
            assert!(matches!(
                events.blocking_recv(),
                Some(ClientClipboardEvent::FetchRequested { remote_seq: 3, .. })
            ));
            assert!(session.complete_remote_fetch(3, ClipboardPayload::Text("远端内容".into()), "h".into()));
            assert_eq!(app.paste().as_deref(), Some("远端内容"));
            assert_eq!(app.history_and_cloud_allowed(), (true, false));
        });
    }
}
