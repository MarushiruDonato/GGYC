//! Windows 零阻塞双向剪贴板引擎：独立 STA `HWND_MESSAGE` 线程、延迟呈现、焦点边界与防冲突。
//!
//! - 主控端使用进程级单例 [`ControllerClipboardHub`]，按会话 ID 隔离，遵守焦点边界
//!   （远端复制不立即写本机占位，失焦切回本机才写入，减少惊动微信/豆包输入法与 `Win+V`）。
//! - 被控端使用每会话独立的 [`WinHostClipboardSession`]，绑定 `Default` 桌面，
//!   锁屏/UAC/切换用户时立即暂停并取消在途请求，恢复后不补发旧内容。
//! - 绝不在 `WM_RENDERFORMAT` / `WM_RENDERALLFORMATS` 中等待网络；写回前严格校验
//!   `GetClipboardSequenceNumber() == expected_os_seq`，用户新复制始终优先。
//! - 单元测试通过 [`ClipboardOs`] trait 使用 `FakeClipboardOs`，绝不污染开发者剪贴板。

use std::{
    collections::HashMap,
    io::Cursor,
    ptr::{null, null_mut},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use stream_client::clipboard::{ClientClipboardEvent, ClientClipboardSession};
use stream_host::{HostClipboardEvent, HostClipboardSession};
use stream_proto::clipboard::{
    ClipboardErrorCode, ClipboardFormat, ClipboardPayload, ClipboardStatusKind,
    MAX_CLIPBOARD_IMAGE_DECODED_BYTES, MAX_CLIPBOARD_IMAGE_DIM, MAX_CLIPBOARD_IMAGE_WIRE_BYTES,
    MAX_CLIPBOARD_TEXT_BYTES, RecentHashCache, content_hash,
};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM},
    System::{
        DataExchange::{
            AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
            GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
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

const DEBOUNCE_MS: u32 = 40;
const DESKTOP_CHECK_MS: u32 = 250;
const MAX_HASH_PRECOMPUTE_BYTES: usize = 256 * 1024;
const OPEN_RETRY_DELAYS_MS: [u64; 4] = [10, 15, 25, 30];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FormatFlags {
    pub has_text: bool,
    pub has_image: bool,
    pub has_hdrop: bool,
    pub has_exclude: bool,
    pub has_internal: bool,
}

impl FormatFlags {
    pub fn supported_formats(self) -> Vec<ClipboardFormat> {
        let mut out = Vec::new();
        if self.has_text {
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
    fn write_delayed_placeholder(&mut self, formats: &[ClipboardFormat]) -> Option<u32>;
    fn write_materialized(&mut self, payload: &ClipboardPayload) -> Option<u32>;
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

unsafe fn set_global_bytes(format: u32, bytes: &[u8]) -> bool {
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

unsafe fn set_privacy_markers(fmts: &RegisteredFormats) {
    let zero_dword = 0u32.to_le_bytes();
    unsafe {
        if fmts.internal != 0 {
            let _ = set_global_bytes(fmts.internal, &[1u8]);
        }
        if fmts.can_history != 0 {
            let _ = set_global_bytes(fmts.can_history, &zero_dword);
        }
        if fmts.can_cloud != 0 {
            let _ = set_global_bytes(fmts.can_cloud, &zero_dword);
        }
        if fmts.exclude_monitor != 0 {
            let _ = set_global_bytes(fmts.exclude_monitor, &zero_dword);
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

unsafe fn write_payload_already_open(payload: &ClipboardPayload) -> bool {
    let fmts = RegisteredFormats::get();
    unsafe {
        match payload {
            ClipboardPayload::Text(text) => {
                let utf16 = wide(text);
                let byte_slice = std::slice::from_raw_parts(utf16.as_ptr().cast::<u8>(), utf16.len() * 2);
                set_global_bytes(CF_UNICODETEXT, byte_slice)
            }
            ClipboardPayload::ImagePng(png) => {
                let mut ok = false;
                if let Ok(dib) = png_to_dib(png) {
                    ok |= set_global_bytes(CF_DIB, &dib);
                }
                if fmts.png != 0 {
                    ok |= set_global_bytes(fmts.png, png);
                }
                ok
            }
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
            Some(FormatFlags {
                has_text: has(CF_UNICODETEXT),
                has_image: has(fmts.png) || has(CF_DIB) || has(CF_DIBV5),
                has_hdrop: has(CF_HDROP),
                has_exclude: has(fmts.exclude_monitor) || has(fmts.viewer_ignore),
                has_internal: has(fmts.internal),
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

    fn write_delayed_placeholder(&mut self, formats: &[ClipboardFormat]) -> Option<u32> {
        let fmts = RegisteredFormats::get();
        let _guard = ClipboardGuard::open_with_backoff(self.hwnd)?;
        unsafe {
            if EmptyClipboard() == 0 {
                return None;
            }
            for &fmt in formats {
                match fmt {
                    ClipboardFormat::Text => {
                        SetClipboardData(CF_UNICODETEXT, null_mut());
                    }
                    ClipboardFormat::Image => {
                        SetClipboardData(CF_DIB, null_mut());
                        if fmts.png != 0 {
                            SetClipboardData(fmts.png, null_mut());
                        }
                    }
                }
            }
            set_privacy_markers(fmts);
            Some(GetClipboardSequenceNumber())
        }
    }

    fn write_materialized(&mut self, payload: &ClipboardPayload) -> Option<u32> {
        let fmts = RegisteredFormats::get();
        let _guard = ClipboardGuard::open_with_backoff(self.hwnd)?;
        unsafe {
            if EmptyClipboard() == 0 {
                return None;
            }
            if !write_payload_already_open(payload) {
                return None;
            }
            set_privacy_markers(fmts);
            Some(GetClipboardSequenceNumber())
        }
    }
}

// ---------- 图像编解码（纯 Rust，后台线程执行，绝不持剪贴板锁） ----------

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

/// 将 Windows `CF_DIB` / `CF_DIBV5` 无损编码为 PNG（支持 24/32 位、`BI_RGB` 与 `BI_BITFIELDS`）。
pub(crate) fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>> {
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

    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut writer = enc.write_header().context("写入 PNG 头失败")?;
        writer.write_image_data(&rgba).context("编码 PNG 失败")?;
    }
    if out.len() > MAX_CLIPBOARD_IMAGE_WIRE_BYTES {
        bail!("编码后的 PNG 图片超出上限");
    }
    Ok(out)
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

    let px_base = 40;
    let w = width as usize;
    let h = height as usize;
    match frame_info.color_type {
        png::ColorType::Rgba => {
            for y in 0..h {
                let dst_y = h - 1 - y;
                for x in 0..w {
                    let s = &src[(y * w + x) * 4..(y * w + x) * 4 + 4];
                    let d = &mut dib[px_base + (dst_y * w + x) * 4..px_base + (dst_y * w + x) * 4 + 4];
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
        }
        png::ColorType::Rgb => {
            for y in 0..h {
                let dst_y = h - 1 - y;
                for x in 0..w {
                    let s = &src[(y * w + x) * 3..(y * w + x) * 3 + 3];
                    let d = &mut dib[px_base + (dst_y * w + x) * 4..px_base + (dst_y * w + x) * 4 + 4];
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
        }
        png::ColorType::Grayscale => {
            for y in 0..h {
                let dst_y = h - 1 - y;
                for x in 0..w {
                    let v = src[y * w + x];
                    let d = &mut dib[px_base + (dst_y * w + x) * 4..px_base + (dst_y * w + x) * 4 + 4];
                    d[0] = v;
                    d[1] = v;
                    d[2] = v;
                    d[3] = 255;
                }
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for y in 0..h {
                let dst_y = h - 1 - y;
                for x in 0..w {
                    let v = src[(y * w + x) * 2];
                    let a = src[(y * w + x) * 2 + 1];
                    let d = &mut dib[px_base + (dst_y * w + x) * 4..px_base + (dst_y * w + x) * 4 + 4];
                    d[0] = v;
                    d[1] = v;
                    d[2] = v;
                    d[3] = a;
                }
            }
        }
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
                    return Err((ClipboardErrorCode::TooLarge, "剪贴板图片超过上限（16 MB）".into()));
                }
                Ok(ClipboardPayload::ImagePng(bytes))
            }
            RawImage::Dib(dib) => dib_to_png(&dib)
                .map(ClipboardPayload::ImagePng)
                .map_err(|err| {
                    if err.to_string().contains("上限") {
                        (ClipboardErrorCode::TooLarge, "剪贴板图片超过上限（16 MB）".into())
                    } else {
                        (ClipboardErrorCode::UnsupportedFormat, "无法转换剪贴板图片格式".into())
                    }
                }),
        },
    }
}

fn probe_text_hash(os: &dyn ClipboardOs, flags: FormatFlags) -> Option<String> {
    if !flags.has_text {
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
    RemotePlaceholder {
        session_id: u64,
        remote_seq: u64,
        expected_os_seq: u32,
        formats: Vec<ClipboardFormat>,
        cached: Option<ClipboardPayload>,
    },
    RemoteMaterialized {
        cached: ClipboardPayload,
    },
}

#[derive(Debug, Clone)]
struct PendingRemoteOffer {
    seq: u64,
    formats: Vec<ClipboardFormat>,
    content_hash: Option<String>,
}

struct ControllerSessionEntry {
    tx: mpsc::Sender<ClientClipboardEvent>,
    on_status: Arc<dyn Fn(&str) + Send + Sync>,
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
    sessions: HashMap<u64, ControllerSessionEntry>,
    recent_hashes: RecentHashCache,
}

impl ControllerClipboardCore {
    pub fn new(initial_os_seq: u32) -> Self {
        Self {
            next_local_seq: 1,
            origin: LocalOrigin::None,
            last_seen_os_seq: initial_os_seq,
            focused_session: None,
            sessions: HashMap::new(),
            recent_hashes: RecentHashCache::default(),
        }
    }

    pub fn register(
        &mut self,
        session_id: u64,
        tx: mpsc::Sender<ClientClipboardEvent>,
        on_status: Arc<dyn Fn(&str) + Send + Sync>,
    ) {
        self.sessions.insert(session_id, ControllerSessionEntry {
            tx,
            on_status,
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

    pub fn notify_status(&self, session_id: u64, kind: ClipboardStatusKind, message: String) {
        let _ = kind;
        if let Some(entry) = self.sessions.get(&session_id) {
            (entry.on_status)(&message);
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
        if flags.has_internal || flags.has_hdrop || flags.has_exclude {
            return None;
        }
        let formats = flags.supported_formats();
        if formats.is_empty() {
            return None;
        }
        let hash = probe_text_hash(os, flags);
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

    pub fn on_remote_offer(
        &mut self,
        session_id: u64,
        seq: u64,
        formats: Vec<ClipboardFormat>,
        content_hash: Option<String>,
        now: Instant,
    ) {
        if let Some(hash) = content_hash.as_deref()
            && self.recent_hashes.contains(hash, now)
        {
            return;
        }
        let Some(entry) = self.sessions.get_mut(&session_id) else { return };
        if !entry.active || formats.is_empty() {
            return;
        }
        entry.pending_remote_offer = Some(PendingRemoteOffer { seq, formats, content_hash });
    }

    pub fn on_remote_cancel(&mut self, session_id: u64, seq: u64) {
        if let Some(entry) = self.sessions.get_mut(&session_id)
            && entry.pending_remote_offer.as_ref().is_some_and(|o| o.seq == seq)
        {
            entry.pending_remote_offer = None;
        }
        if matches!(
            &self.origin,
            LocalOrigin::RemotePlaceholder { session_id: s, remote_seq, .. }
            if *s == session_id && *remote_seq == seq
        ) {
            self.origin = LocalOrigin::None;
        }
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

    /// 焦点离开会话窗口（非打开菜单）：若该会话有待发布的远端最新条目，此刻写入延迟呈现占位。
    pub fn on_focus_lost(&mut self, session_id: u64, os: &mut dyn ClipboardOs, now: Instant) {
        if self.focused_session == Some(session_id) {
            self.focused_session = None;
        }
        let offer = {
            let Some(entry) = self.sessions.get_mut(&session_id) else { return };
            if !entry.active {
                entry.pending_remote_offer = None;
                return;
            }
            entry.pending_remote_offer.take()
        };
        let Some(offer) = offer else { return };
        if let Some(hash) = offer.content_hash.as_deref()
            && self.recent_hashes.contains(hash, now)
        {
            return;
        }
        if let Some(expected_os_seq) = os.write_delayed_placeholder(&offer.formats) {
            self.last_seen_os_seq = expected_os_seq;
            self.origin = LocalOrigin::RemotePlaceholder {
                session_id,
                remote_seq: offer.seq,
                expected_os_seq,
                formats: offer.formats,
                cached: None,
            };
        }
    }

    pub fn on_destroy_clipboard(&mut self) {
        if let LocalOrigin::RemotePlaceholder { session_id, remote_seq, .. } = &self.origin {
            if let Some(entry) = self.sessions.get(session_id) {
                let _ = entry.tx.try_send(ClientClipboardEvent::LocalOverride {
                    cancelled_remote_seq: *remote_seq,
                });
            }
            self.origin = LocalOrigin::None;
        }
    }

    pub fn on_clipboard_updated(&mut self, os: &dyn ClipboardOs, now: Instant) {
        let os_seq = os.sequence_number();
        if os_seq == self.last_seen_os_seq {
            return;
        }
        let Some(flags) = os.inspect_formats() else { return };
        if flags.has_internal {
            self.last_seen_os_seq = os_seq;
            return;
        }
        if flags.has_hdrop || flags.has_exclude {
            self.last_seen_os_seq = os_seq;
            self.origin = LocalOrigin::None;
            return;
        }
        let formats = flags.supported_formats();
        if formats.is_empty() {
            self.last_seen_os_seq = os_seq;
            self.origin = LocalOrigin::None;
            return;
        }
        let hash = probe_text_hash(os, flags);
        if let Some(h) = hash.as_deref()
            && self.recent_hashes.contains(h, now)
        {
            // 微信/豆包输入法把刚同步的内容重新写回剪贴板：命中滑窗直接丢弃防乒乓。
            self.last_seen_os_seq = os_seq;
            return;
        }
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
    }

    /// 非阻塞响应 `WM_RENDERFORMAT`：缓存命中返回数据立刻写，未命中触发异步拉取并返回 `None`。
    pub fn on_render_format(&mut self, format: ClipboardFormat) -> Option<ClipboardPayload> {
        match &self.origin {
            LocalOrigin::RemoteMaterialized { cached, .. } if cached.format() == format => {
                Some(cached.clone())
            }
            LocalOrigin::RemotePlaceholder { session_id, remote_seq, cached, formats, .. } => {
                if let Some(payload) = cached.as_ref()
                    && payload.format() == format
                {
                    return Some(payload.clone());
                }
                if formats.contains(&format)
                    && let Some(entry) = self.sessions.get(session_id)
                    && entry.active
                {
                    let _ = entry.tx.try_send(ClientClipboardEvent::FetchRequested {
                        remote_seq: *remote_seq,
                        format,
                    });
                }
                None
            }
            _ => None,
        }
    }

    /// 后台拉取完成后的安全写回：核对会话仍启用、仍为同一占位且 `sequence_number` 未被用户改写。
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
        let expected_os_seq = match &self.origin {
            LocalOrigin::RemotePlaceholder { session_id: s, remote_seq: r, expected_os_seq, .. }
                if *s == session_id && *r == remote_seq => *expected_os_seq,
            _ => return false,
        };
        if os.sequence_number() != expected_os_seq {
            return false;
        }
        let Some(new_os_seq) = os.write_materialized(&payload) else {
            return false;
        };
        self.last_seen_os_seq = new_os_seq;
        self.recent_hashes.remember(hash, now);
        self.origin = LocalOrigin::RemoteMaterialized { cached: payload };
        true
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
    RemotePlaceholder {
        remote_seq: u64,
        expected_os_seq: u32,
        formats: Vec<ClipboardFormat>,
        cached: Option<ClipboardPayload>,
    },
    RemoteMaterialized {
        cached: ClipboardPayload,
    },
}

pub(crate) struct HostClipboardCore {
    next_local_seq: u64,
    enabled: bool,
    desktop_available: bool,
    origin: HostOrigin,
    last_seen_os_seq: u32,
    tx: mpsc::Sender<HostClipboardEvent>,
    recent_hashes: RecentHashCache,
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
            recent_hashes: RecentHashCache::default(),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool, os: &dyn ClipboardOs) {
        self.enabled = enabled;
        self.last_seen_os_seq = os.sequence_number();
        if !enabled {
            if matches!(self.origin, HostOrigin::RemotePlaceholder { .. }) {
                self.origin = HostOrigin::None;
            }
        }
    }

    pub fn on_desktop_available(&mut self, avail: bool, os: &dyn ClipboardOs) {
        if self.desktop_available == avail {
            return;
        }
        self.desktop_available = avail;
        self.last_seen_os_seq = os.sequence_number();
        if !avail && matches!(self.origin, HostOrigin::RemotePlaceholder { .. }) {
            self.origin = HostOrigin::None;
        }
        let _ = self.tx.try_send(HostClipboardEvent::DesktopAvailable(avail));
    }

    pub fn set_remote_offer(
        &mut self,
        seq: u64,
        formats: Vec<ClipboardFormat>,
        content_hash: Option<String>,
        os: &mut dyn ClipboardOs,
        now: Instant,
    ) {
        if !self.enabled || !self.desktop_available || formats.is_empty() {
            return;
        }
        if let Some(h) = content_hash.as_deref()
            && self.recent_hashes.contains(h, now)
        {
            return;
        }
        if let Some(expected_os_seq) = os.write_delayed_placeholder(&formats) {
            self.last_seen_os_seq = expected_os_seq;
            self.origin = HostOrigin::RemotePlaceholder {
                remote_seq: seq,
                expected_os_seq,
                formats,
                cached: None,
            };
        }
    }

    pub fn on_destroy_clipboard(&mut self) {
        if let HostOrigin::RemotePlaceholder { remote_seq, .. } = self.origin {
            let _ = self.tx.try_send(HostClipboardEvent::LocalOverride {
                cancelled_remote_seq: remote_seq,
            });
            self.origin = HostOrigin::None;
        }
    }

    pub fn on_clipboard_updated(&mut self, os: &dyn ClipboardOs, now: Instant) {
        if !self.enabled || !self.desktop_available {
            return;
        }
        let os_seq = os.sequence_number();
        if os_seq == self.last_seen_os_seq {
            return;
        }
        let Some(flags) = os.inspect_formats() else { return };
        if flags.has_internal {
            self.last_seen_os_seq = os_seq;
            return;
        }
        if flags.has_hdrop || flags.has_exclude {
            self.last_seen_os_seq = os_seq;
            self.origin = HostOrigin::None;
            return;
        }
        let formats = flags.supported_formats();
        if formats.is_empty() {
            self.last_seen_os_seq = os_seq;
            self.origin = HostOrigin::None;
            return;
        }
        let hash = probe_text_hash(os, flags);
        if let Some(h) = hash.as_deref()
            && self.recent_hashes.contains(h, now)
        {
            self.last_seen_os_seq = os_seq;
            return;
        }
        let seq = self.next_local_seq;
        self.next_local_seq += 1;
        self.last_seen_os_seq = os_seq;
        self.origin = HostOrigin::Local { seq, os_seq };
        let _ = self.tx.try_send(HostClipboardEvent::LocalChanged {
            seq,
            formats,
            content_hash: hash,
        });
    }

    pub fn on_render_format(&mut self, format: ClipboardFormat) -> Option<ClipboardPayload> {
        if !self.enabled || !self.desktop_available {
            return None;
        }
        match &self.origin {
            HostOrigin::RemoteMaterialized { cached } if cached.format() == format => {
                Some(cached.clone())
            }
            HostOrigin::RemotePlaceholder { remote_seq, formats, cached, .. } => {
                if let Some(payload) = cached.as_ref()
                    && payload.format() == format
                {
                    return Some(payload.clone());
                }
                if formats.contains(&format) {
                    let _ = self.tx.try_send(HostClipboardEvent::FetchRequested {
                        remote_seq: *remote_seq,
                        format,
                    });
                }
                None
            }
            _ => None,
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
        let expected_os_seq = match &self.origin {
            HostOrigin::RemotePlaceholder { remote_seq: r, expected_os_seq, .. } if *r == remote_seq => {
                *expected_os_seq
            }
            _ => return false,
        };
        if os.sequence_number() != expected_os_seq {
            return false;
        }
        let Some(new_os_seq) = os.write_materialized(&payload) else {
            return false;
        };
        self.last_seen_os_seq = new_os_seq;
        self.recent_hashes.remember(hash, now);
        self.origin = HostOrigin::RemoteMaterialized { cached: payload };
        true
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
    FocusGained { session_id: u64 },
    FocusLost { session_id: u64 },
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

struct CtrlWorkerState {
    os: Win32ClipboardOs,
    core: Arc<Mutex<ControllerClipboardCore>>,
    rx: std::sync::mpsc::Receiver<CtrlThreadCmd>,
}

thread_local! {
    static CTRL_STATE: std::cell::RefCell<Option<CtrlWorkerState>> = const { std::cell::RefCell::new(None) };
    static HOST_STATE: std::cell::RefCell<Option<HostWorkerState>> = const { std::cell::RefCell::new(None) };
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

unsafe extern "system" fn ctrl_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            unsafe { SetTimer(hwnd, TIMER_DEBOUNCE, DEBOUNCE_MS, None) };
            return 0;
        }
        WM_DESTROYCLIPBOARD => {
            CTRL_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.core.lock().unwrap_or_else(|e| e.into_inner()).on_destroy_clipboard();
                }
            });
            return 0;
        }
        WM_TIMER if wparam == TIMER_DEBOUNCE => {
            unsafe { KillTimer(hwnd, TIMER_DEBOUNCE) };
            CTRL_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.core.lock().unwrap_or_else(|e| e.into_inner()).on_clipboard_updated(&st.os, Instant::now());
                }
            });
            return 0;
        }
        WM_RENDERFORMAT => {
            if let Some(fmt) = format_from_wm_render(wparam) {
                let cached = CTRL_STATE.with(|cell| {
                    cell.borrow_mut()
                        .as_mut()
                        .and_then(|st| st.core.lock().unwrap_or_else(|e| e.into_inner()).on_render_format(fmt))
                });
                if let Some(payload) = cached {
                    // 仅在内存缓存命中时直接写入；未命中立即返回空，绝不等待网络
                    unsafe { let _ = write_payload_already_open(&payload); }
                }
            }
            return 0;
        }
        WM_RENDERALLFORMATS => {
            // 退出时绝不发起网络请求
            return 0;
        }
        WM_APP_RUN_CMD => {
            CTRL_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    while let Ok(cmd) = st.rx.try_recv() {
                        match cmd {
                            CtrlThreadCmd::FocusGained { session_id } => {
                                st.core.lock().unwrap_or_else(|e| e.into_inner()).on_focus_gained(session_id);
                            }
                            CtrlThreadCmd::FocusLost { session_id } => {
                                st.core.lock().unwrap_or_else(|e| e.into_inner())
                                    .on_focus_lost(session_id, &mut st.os, Instant::now());
                            }
                            CtrlThreadCmd::RemoteOffer { session_id, seq, formats, content_hash } => {
                                st.core.lock().unwrap_or_else(|e| e.into_inner())
                                    .on_remote_offer(session_id, seq, formats, content_hash, Instant::now());
                            }
                            CtrlThreadCmd::CompleteFetch { session_id, seq, payload, hash, reply } => {
                                let ok = st.core.lock().unwrap_or_else(|e| e.into_inner())
                                    .complete_remote_fetch(session_id, seq, payload, hash, &mut st.os, Instant::now());
                                let _ = reply.send(ok);
                            }
                            CtrlThreadCmd::InitialOffer { session_id, reply } => {
                                let offer = st.core.lock().unwrap_or_else(|e| e.into_inner())
                                    .initial_offer(session_id, &st.os);
                                let _ = reply.send(offer);
                            }
                            CtrlThreadCmd::ReadLocal { session_id, seq, format, reply } => {
                                let res = st.core.lock().unwrap_or_else(|e| e.into_inner())
                                    .read_local(session_id, seq, format, &st.os);
                                let _ = reply.send(res);
                            }
                        }
                    }
                }
            });
            return 0;
        }
        WM_APP_STOP => {
            unsafe {
                RemoveClipboardFormatListener(hwnd);
                DestroyWindow(hwnd);
            }
            return 0;
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            return 0;
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

pub struct ControllerClipboardHub {
    hwnd: HWND,
    next_session_id: AtomicU64,
    core: Arc<Mutex<ControllerClipboardCore>>,
    cmd_tx: std::sync::mpsc::Sender<CtrlThreadCmd>,
}

unsafe impl Send for ControllerClipboardHub {}
unsafe impl Sync for ControllerClipboardHub {}

impl ControllerClipboardHub {
    pub fn global() -> Option<&'static Self> {
        static HUB: OnceLock<Option<ControllerClipboardHub>> = OnceLock::new();
        HUB.get_or_init(Self::spawn).as_ref()
    }

    fn spawn() -> Option<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Option<(usize, Arc<Mutex<ControllerClipboardCore>>)>>();
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("ggyc-clip-client".into())
            .spawn(move || unsafe {
                let hinstance = GetModuleHandleW(null());
                let cls = wide("GgycClientClipboardWnd");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(ctrl_wnd_proc),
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
                    let _ = ready_tx.send(None);
                    return;
                }
                if AddClipboardFormatListener(hwnd) == 0 {
                    DestroyWindow(hwnd);
                    let _ = ready_tx.send(None);
                    return;
                }
                let core = Arc::new(Mutex::new(ControllerClipboardCore::new(GetClipboardSequenceNumber())));
                CTRL_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(CtrlWorkerState {
                        os: Win32ClipboardOs { hwnd },
                        core: core.clone(),
                        rx: cmd_rx,
                    });
                });
                let _ = ready_tx.send(Some((hwnd as usize, core)));
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                CTRL_STATE.with(|cell| { cell.borrow_mut().take(); });
            })
            .ok()?;
        let (hwnd, core) = ready_rx.recv().ok()??;
        Some(Self {
            hwnd: hwnd as HWND,
            next_session_id: AtomicU64::new(1),
            core,
            cmd_tx,
        })
    }

    fn post_cmd(&self, cmd: CtrlThreadCmd) -> bool {
        if self.cmd_tx.send(cmd).is_err() {
            return false;
        }
        unsafe { PostMessageW(self.hwnd, WM_APP_RUN_CMD, 0, 0) != 0 }
    }

    pub fn register_session(
        &'static self,
        on_status: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> (WinClientClipboardControl, Box<dyn ClientClipboardSession>) {
        let session_id = self.next_session_id.fetch_add(1, Ordering::Relaxed);
        let (ev_tx, ev_rx) = mpsc::channel(32);
        self.core.lock().unwrap_or_else(|e| e.into_inner()).register(session_id, ev_tx, on_status);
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
        self.hub.core.lock().unwrap_or_else(|e| e.into_inner()).set_sync_active(self.session_id, false);
    }

    pub fn unregister(&self) {
        self.hub.core.lock().unwrap_or_else(|e| e.into_inner()).unregister(self.session_id);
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

    fn on_remote_cancel(&self, seq: u64) {
        self.hub.core.lock().unwrap_or_else(|e| e.into_inner()).on_remote_cancel(self.session_id, seq);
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
        self.hub.core.lock().unwrap_or_else(|e| e.into_inner()).set_sync_active(self.session_id, active);
    }

    fn notify_status(&self, kind: ClipboardStatusKind, message: String) {
        self.hub.core.lock().unwrap_or_else(|e| e.into_inner()).notify_status(self.session_id, kind, message);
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

struct HostWorkerState {
    os: Win32ClipboardOs,
    core: HostClipboardCore,
    rx: std::sync::mpsc::Receiver<HostThreadCmd>,
    desktop_ok: Arc<AtomicBool>,
}

unsafe extern "system" fn host_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            unsafe { SetTimer(hwnd, TIMER_DEBOUNCE, DEBOUNCE_MS, None) };
            return 0;
        }
        WM_DESTROYCLIPBOARD => {
            HOST_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.core.on_destroy_clipboard();
                }
            });
            return 0;
        }
        WM_TIMER if wparam == TIMER_DEBOUNCE => {
            unsafe { KillTimer(hwnd, TIMER_DEBOUNCE) };
            HOST_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.core.on_clipboard_updated(&st.os, Instant::now());
                }
            });
            return 0;
        }
        WM_TIMER if wparam == TIMER_DESKTOP => {
            let avail = crate::desktop::is_default_input_desktop();
            HOST_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    st.desktop_ok.store(avail, Ordering::Release);
                    st.core.on_desktop_available(avail, &st.os);
                }
            });
            return 0;
        }
        WM_RENDERFORMAT => {
            if let Some(fmt) = format_from_wm_render(wparam) {
                let cached = HOST_STATE.with(|cell| {
                    cell.borrow_mut().as_mut().and_then(|st| st.core.on_render_format(fmt))
                });
                if let Some(payload) = cached {
                    unsafe { let _ = write_payload_already_open(&payload); }
                }
            }
            return 0;
        }
        WM_RENDERALLFORMATS => return 0,
        WM_APP_RUN_CMD => {
            HOST_STATE.with(|cell| {
                if let Some(st) = cell.borrow_mut().as_mut() {
                    while let Ok(cmd) = st.rx.try_recv() {
                        match cmd {
                            HostThreadCmd::SetEnabled(on) => st.core.set_enabled(on, &st.os),
                            HostThreadCmd::SetRemoteOffer { seq, formats, content_hash } => {
                                st.core.set_remote_offer(seq, formats, content_hash, &mut st.os, Instant::now());
                            }
                            HostThreadCmd::CompleteFetch { seq, payload, hash, reply } => {
                                let ok = st.core.complete_remote_fetch(seq, payload, hash, &mut st.os, Instant::now());
                                let _ = reply.send(ok);
                            }
                            HostThreadCmd::ReadLocal { seq, format, reply } => {
                                let res = st.core.read_local(seq, format, &st.os);
                                let _ = reply.send(res);
                            }
                        }
                    }
                }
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
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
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
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl WinHostClipboardSession {
    pub fn start() -> Option<Box<dyn HostClipboardSession>> {
        let (ev_tx, ev_rx) = mpsc::channel(32);
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Option<usize>>();
        let desktop_ok = Arc::new(AtomicBool::new(crate::desktop::is_default_input_desktop()));
        let desk_flag = desktop_ok.clone();

        let thread = std::thread::Builder::new()
            .name("ggyc-clip-host".into())
            .spawn(move || unsafe {
                let hinstance = GetModuleHandleW(null());
                let cls = wide("GgycHostClipboardWnd");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(host_wnd_proc),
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
                    let _ = ready_tx.send(None);
                    return;
                }
                if AddClipboardFormatListener(hwnd) == 0 {
                    DestroyWindow(hwnd);
                    let _ = ready_tx.send(None);
                    return;
                }
                SetTimer(hwnd, TIMER_DESKTOP, DESKTOP_CHECK_MS, None);
                let initial_desktop = crate::desktop::is_default_input_desktop();
                desk_flag.store(initial_desktop, Ordering::Release);
                HOST_STATE.with(|cell| {
                    *cell.borrow_mut() = Some(HostWorkerState {
                        os: Win32ClipboardOs { hwnd },
                        core: HostClipboardCore::new(GetClipboardSequenceNumber(), initial_desktop, ev_tx),
                        rx: cmd_rx,
                        desktop_ok: desk_flag,
                    });
                });
                let _ = ready_tx.send(Some(hwnd as usize));
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                HOST_STATE.with(|cell| { cell.borrow_mut().take(); });
            })
            .ok()?;

        let hwnd = ready_rx.recv().ok()??;
        Some(Box::new(Self {
            hwnd: AtomicU64::new(hwnd as u64),
            desktop_ok,
            cmd_tx,
            events_rx: Mutex::new(Some(ev_rx)),
            thread: Mutex::new(Some(thread)),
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
            unsafe { PostMessageW(hwnd, WM_APP_STOP, 0, 0) };
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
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
        placeholder_writes: Vec<Vec<ClipboardFormat>>,
        materialized: Vec<ClipboardPayload>,
    }

    impl FakeOs {
        fn new() -> Self {
            Self {
                seq: 1,
                flags: FormatFlags::default(),
                text: None,
                image: None,
                placeholder_writes: Vec::new(),
                materialized: Vec::new(),
            }
        }

        fn user_copy_text(&mut self, s: &str) {
            self.seq += 1;
            self.text = Some(s.into());
            self.image = None;
            self.flags = FormatFlags { has_text: true, ..Default::default() };
        }
    }

    impl ClipboardOs for FakeOs {
        fn sequence_number(&self) -> u32 { self.seq }
        fn inspect_formats(&self) -> Option<FormatFlags> { Some(self.flags) }
        fn read_text_utf8(&self) -> Result<String, (ClipboardErrorCode, String)> {
            self.text.clone().ok_or_else(|| (ClipboardErrorCode::Stale, "empty".into()))
        }
        fn read_image_raw(&self) -> Result<RawImage, (ClipboardErrorCode, String)> {
            self.image.clone().map(RawImage::Png).ok_or_else(|| (ClipboardErrorCode::Stale, "empty".into()))
        }
        fn write_delayed_placeholder(&mut self, formats: &[ClipboardFormat]) -> Option<u32> {
            self.seq += 1;
            self.text = None;
            self.image = None;
            self.flags = FormatFlags {
                has_text: formats.contains(&ClipboardFormat::Text),
                has_image: formats.contains(&ClipboardFormat::Image),
                has_internal: true,
                has_exclude: true,
                has_hdrop: false,
            };
            self.placeholder_writes.push(formats.to_vec());
            Some(self.seq)
        }
        fn write_materialized(&mut self, payload: &ClipboardPayload) -> Option<u32> {
            self.seq += 1;
            match payload {
                ClipboardPayload::Text(s) => {
                    self.text = Some(s.clone());
                    self.image = None;
                    self.flags = FormatFlags { has_text: true, has_internal: true, has_exclude: true, ..Default::default() };
                }
                ClipboardPayload::ImagePng(b) => {
                    self.image = Some(b.clone());
                    self.text = None;
                    self.flags = FormatFlags { has_image: true, has_internal: true, has_exclude: true, ..Default::default() };
                }
            }
            self.materialized.push(payload.clone());
            Some(self.seq)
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
        core.register(1, tx_a, Arc::new(|_| {}));
        core.register(2, tx_b, Arc::new(|_| {}));
        core.set_sync_active(1, true);
        core.set_sync_active(2, true);

        // 初始单向同步仅主控 → 被控发出 1 条，不写主控剪贴板
        let init = core.initial_offer(1, &os).unwrap();
        assert_eq!(init.1, vec![ClipboardFormat::Text]);
        assert!(os.placeholder_writes.is_empty());
        assert!(core.initial_offer(1, &os).is_none());

        // 聚焦 A 时收到 A 的远端 Offer：不立即写本机占位（避免惊动输入法/Win+V）
        core.on_focus_gained(1);
        core.on_remote_offer(1, 10, vec![ClipboardFormat::Text], None, Instant::now());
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
        core.register(1, tx, Arc::new(|_| {}));
        core.set_sync_active(1, true);
        let now = Instant::now();

        // 远端 Offer + 失焦占位
        core.on_remote_offer(1, 20, vec![ClipboardFormat::Text], None, now);
        core.on_focus_lost(1, &mut os, now);

        // 第一次粘贴未命中缓存：立即返回 None 并异步发起 FetchRequested
        assert!(core.on_render_format(ClipboardFormat::Text).is_none());
        assert!(matches!(
            rx.try_recv().unwrap(),
            ClientClipboardEvent::FetchRequested { remote_seq: 20, format: ClipboardFormat::Text }
        ));

        // 拉取期间用户在本机新复制：sequence_number 变化 → 写回必须丢弃，用户内容完整保留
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
        core.on_remote_offer(1, 21, vec![ClipboardFormat::Text], None, now);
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

        os.seq += 1;
        os.flags = FormatFlags { has_text: true, has_exclude: true, ..Default::default() };
        core.on_clipboard_updated(&os, now + Duration::from_millis(150));
        assert!(rx.try_recv().is_err());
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
}
