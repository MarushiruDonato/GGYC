//! Windows 会话窗口的原生叠加界面：连接进度 / 失败诊断页、居中悬浮磨玻璃风格胶囊工具条与右下角状态角标。
//!
//! 顶部工具条和右下角角标作为会话窗口的 owned `WS_POPUP | WS_EX_LAYERED | WS_EX_NOACTIVATE`
//! 顶层浮窗运行，浮在 D3D12 / D3D11 视频子窗口之上，不干扰硬件解码与零额外上屏延迟。

use std::{
    ptr::{null, null_mut},
    time::{Duration, Instant},
};

use stream_client::{HudSnapshot, ProfileChange, RouteKind, UiAction};
use stream_proto::{Codec, InputEvent, LatencyMode, Quality, VideoProfile};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, POINT, RECT},
    Graphics::Gdi::{
        BitBlt, CLEARTYPE_QUALITY, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, CreateRectRgn,
        CreateFontW, CreatePen, CreateSolidBrush, GM_ADVANCED, MWT_IDENTITY, ModifyWorldTransform,
        SetGraphicsMode, SetWorldTransform, XFORM, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS,
        DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC,
        DeleteObject, DrawTextW, FillRect, HDC, HFONT, HGDIOBJ, LineTo, MoveToEx, PS_SOLID, RoundRect,
        SRCCOPY, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
    },
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
    },
    UI::WindowsAndMessaging::*,
};

const CF_UNICODETEXT: u32 = 13;

pub use stream_client::window::{ConnectStep, SessionStage, SessionWindowEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MainButtonKind {
    Cancel,
    Retry,
    OpenDiagnostics,
    CopyDiagnostics,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolbarItemKind {
    Monitor(i32),
    Control,
    Quality,
    Audio,
    SpecialKeys,
    Fullscreen,
    Pin,
    Disconnect,
    /// 打开和被控端互传文件的窗口
    FileTransfer,
    /// 状态角标：详细 / 精简 / 隐藏
    Stats,
    /// 线路带不动时提示里的“降到 1080p”按钮
    LowerResolution,
}

pub use stream_client::window::StatsMode;

#[derive(Clone)]
pub struct HitRect<T> {
    pub rect: RECT,
    pub kind: T,
}

pub const TOOLBAR_HEIGHT: i32 = 44;
/// 工具条最宽多少（逻辑像素）。
pub const TOOLBAR_MAX_W: i32 = 928;
pub const TOOLBAR_TOP_MARGIN: i32 = 12;
/// “小把手”模式下顶边那个半圆的大小（逻辑像素，宽是高的两倍）。
pub const HANDLE_W: i32 = 40;
pub const HANDLE_H: i32 = 20;
/// 精简角标：一行。
pub const STATS_COMPACT_W: i32 = 236;
pub const STATS_COMPACT_H: i32 = 28;
/// 状态角标：窄而高，7 行文字加一条走势线。
pub const STATS_EXPANDED_W: i32 = 184;
pub const STATS_EXPANDED_H: i32 = 156;
/// 状态角标里文字的行数（走势线画在这些行下面）。
const STATS_ROWS: i32 = 7;

pub fn rgb(r: u8, g: u8, b: u8) -> u32 {
    u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16)
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn pt_in_rect(rc: &RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

pub fn route_color(route: RouteKind) -> u32 {
    match route {
        RouteKind::Lan => rgb(16, 185, 129),       // 翠绿：局域网
        RouteKind::WanDirect => rgb(37, 99, 235),  // 钴蓝：公网直连
        RouteKind::Ipv6 => rgb(124, 58, 237),      // 柔紫：IPv6
    }
}

pub fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let utf16 = wide(text);
    let byte_len = utf16.len() * 2;
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        EmptyClipboard();
        let hmem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(hmem).cast::<u16>();
        if ptr.is_null() {
            GlobalFree(hmem);
            CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
        GlobalUnlock(hmem);
        let ok = !SetClipboardData(CF_UNICODETEXT, hmem as HANDLE).is_null();
        if !ok {
            GlobalFree(hmem);
        }
        CloseClipboard();
        ok
    }
}

/// 一组画字用的字体。创建时把第一个选进 DC 并记下 DC 原来的字体，丢掉时先换回原来的再删。
///
/// 不要删仍选在 DC 里的字体（GDI 的约定）：系统只是先记下、等它被换出或 DC 删掉时才真正释放，
/// DC 一直留着用时（比如调用方传进来的 DC）字体就一直占着，DC 里还留着一个已删掉的句柄。
/// 用这个守卫，提前 `return` 的分支也会换回去。要在 DC 删掉之前丢掉。
struct ScopedFonts<const N: usize> {
    hdc: HDC,
    old: HGDIOBJ,
    fonts: [HFONT; N],
}

impl<const N: usize> ScopedFonts<N> {
    /// `specs` 是每个字体的（字号, 粗细）。
    fn new(hdc: HDC, specs: [(i32, i32); N]) -> Self {
        let fonts = specs.map(|(height, weight)| make_font(height, weight));
        let old = match fonts.first() {
            Some(&f) => unsafe { SelectObject(hdc, f) },
            None => null_mut(),
        };
        Self { hdc, old, fonts }
    }
}

impl<const N: usize> Drop for ScopedFonts<N> {
    fn drop(&mut self) {
        unsafe {
            if !self.old.is_null() {
                SelectObject(self.hdc, self.old);
            }
            for f in self.fonts {
                if !f.is_null() {
                    DeleteObject(f);
                }
            }
        }
    }
}

fn make_font(height: i32, weight: i32) -> HFONT {
    let face = wide("Microsoft YaHei UI");
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            1,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    }
}

fn fill_round_rect(hdc: HDC, rc: RECT, radius: i32, fill: u32, border: u32) {
    unsafe {
        let brush = CreateSolidBrush(fill);
        let pen = CreatePen(PS_SOLID, 1, border);
        let ob = SelectObject(hdc, brush);
        let op = SelectObject(hdc, pen);
        RoundRect(hdc, rc.left, rc.top, rc.right, rc.bottom, radius, radius);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(brush);
        DeleteObject(pen);
    }
}

fn draw_text_in(hdc: HDC, text: &str, mut rc: RECT, color: u32, flags: u32) {
    let w = wide(text);
    unsafe {
        SetTextColor(hdc, color);
        DrawTextW(hdc, w.as_ptr(), -1, &mut rc, flags);
    }
}

/// 直角像素状态块（呼应 GG 像素 Logo 风格）。
fn draw_dot(hdc: HDC, cx: i32, cy: i32, r: i32, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        let rc = RECT {
            left: cx - r,
            top: cy - r,
            right: cx + r,
            bottom: cy + r,
        };
        FillRect(hdc, &rc, brush);
        DeleteObject(brush);
    }
}

/// 在卡片左上/右上绘制迷你像素 GG Logo 与青紫阶梯角标。
fn draw_pixel_card_accents(hdc: HDC, card: RECT) {
    const CYAN_CELLS: [(i32, i32); 21] = [
        (2, 1), (3, 1), (4, 1), (5, 1),
        (1, 2), (5, 2),
        (1, 3), (5, 3),
        (1, 4), (5, 4),
        (2, 5), (3, 5), (4, 5), (5, 5),
        (5, 6),
        (4, 7), (5, 7),
        (1, 8), (2, 8), (3, 8), (4, 8),
    ];
    const VIOLET_CELLS: [(i32, i32); 21] = [
        (8, 2), (9, 2), (10, 2), (11, 2),
        (7, 3), (11, 3),
        (7, 4), (11, 4),
        (7, 5), (11, 5),
        (8, 6), (9, 6), (10, 6), (11, 6),
        (11, 7),
        (10, 8), (11, 8),
        (7, 9), (8, 9), (9, 9), (10, 9),
    ];
    unsafe {
        let cyan = CreateSolidBrush(rgb(34, 211, 238));
        let violet = CreateSolidBrush(rgb(139, 92, 246));
        let cell = 2;
        let ox = card.left + 16;
        let oy = card.top + 14;
        for (x, y) in CYAN_CELLS {
            let rc = RECT {
                left: ox + x * cell,
                top: oy + y * cell,
                right: ox + (x + 1) * cell,
                bottom: oy + (y + 1) * cell,
            };
            FillRect(hdc, &rc, cyan);
        }
        for (x, y) in VIOLET_CELLS {
            let rc = RECT {
                left: ox + x * cell,
                top: oy + y * cell,
                right: ox + (x + 1) * cell,
                bottom: oy + (y + 1) * cell,
            };
            FillRect(hdc, &rc, violet);
        }
        // 右上角 3 格青紫像素阶梯角标
        let rx = card.right - 14;
        let ry = card.top + 12;
        let p1 = RECT { left: rx - 10, top: ry, right: rx - 6, bottom: ry + 4 };
        let p2 = RECT { left: rx - 4, top: ry, right: rx, bottom: ry + 4 };
        let p3 = RECT { left: rx - 4, top: ry + 6, right: rx, bottom: ry + 10 };
        FillRect(hdc, &p1, cyan);
        FillRect(hdc, &p2, violet);
        FillRect(hdc, &p3, violet);
        DeleteObject(cyan);
        DeleteObject(violet);
    }
}

/// 在双缓冲 HDC 上绘制主窗口遮罩层（浅色柔光连接进度 / 断线重连 / 连接失败页），返回按钮命中区域。
///
/// 按 `scale`（窗口 DPI / 96）放大绘制；返回的命中区域是逻辑像素，相对 `rc` 的左上角。
pub fn paint_stage_screen(
    hdc: HDC,
    rc: RECT,
    scale: f32,
    device_name: &str,
    stage: &SessionStage,
    hover_btn: Option<MainButtonKind>,
    copied_notice: bool,
) -> Vec<HitRect<MainButtonKind>> {
    let pw = (rc.right - rc.left).max(1);
    let ph = (rc.bottom - rc.top).max(1);
    let scale = scale.max(1.0);
    // 下面的布局都按逻辑像素算，由世界变换放大到物理像素
    let w = (pw as f32 / scale).round() as i32;
    let h = (ph as f32 / scale).round() as i32;
    let mut hits = Vec::new();

    unsafe {
        let mem_dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, pw, ph);
        let old_bmp = SelectObject(mem_dc, bmp);
        SetGraphicsMode(mem_dc, GM_ADVANCED);
        let xf = XFORM { eM11: scale, eM12: 0.0, eM21: 0.0, eM22: scale, eDx: 0.0, eDy: 0.0 };
        SetWorldTransform(mem_dc, &xf);
        SetBkMode(mem_dc, TRANSPARENT as i32);

        // 柔和浅灰蓝画布底色
        let bg = CreateSolidBrush(rgb(241, 245, 250));
        let full = RECT { left: 0, top: 0, right: w, bottom: h };
        FillRect(mem_dc, &full, bg);
        DeleteObject(bg);

        let fonts = ScopedFonts::new(mem_dc, [(22, 600), (13, 400), (12, 400), (13, 600), (12, 400)]);
        let [f_title, f_sub, f_body, f_btn, f_mono] = fonts.fonts;

        match stage {
            SessionStage::Connecting { step, round, detail } => {
                let card_w = 560.min(w - 48).max(320);
                let card_h = 276;
                let left = (w - card_w) / 2;
                let top = (h - card_h) / 2;
                let card = RECT { left, top, right: left + card_w, bottom: top + card_h };
                fill_round_rect(mem_dc, card, 20, rgb(255, 255, 255), rgb(226, 232, 240));
                draw_pixel_card_accents(mem_dc, card);

                SelectObject(mem_dc, f_title);
                draw_text_in(
                    mem_dc,
                    &format!("正在连接 {device_name}"),
                    RECT { left: left + 28, top: top + 28, right: card.right - 28, bottom: top + 58 },
                    rgb(24, 24, 27),
                    DT_CENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                SelectObject(mem_dc, f_sub);
                let sub = match round {
                    Some((r, m)) if *step == ConnectStep::Punching => {
                        format!("第 {r} / {m} 轮 UDP 打洞直连 · 无中继")
                    }
                    _ => "正在建立端到端加密直连通道".to_string(),
                };
                draw_text_in(
                    mem_dc,
                    &sub,
                    RECT { left: left + 28, top: top + 62, right: card.right - 28, bottom: top + 84 },
                    rgb(113, 113, 122),
                    DT_CENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                // 四步进度条
                let step_top = top + 108;
                let pad_x = 32;
                let usable = card_w - pad_x * 2;
                let col_w = usable / 4;
                let cur_idx = *step as usize;
                for (i, (_, label)) in ConnectStep::ALL.iter().enumerate() {
                    let cx = left + pad_x + col_w * i as i32 + col_w / 2;
                    let cy = step_top + 12;
                    if i > 0 {
                        let prev_cx = left + pad_x + col_w * (i as i32 - 1) + col_w / 2;
                        let line_col = if i <= cur_idx { rgb(37, 99, 235) } else { rgb(226, 232, 240) };
                        let pen = CreatePen(PS_SOLID, 2, line_col);
                        let op = SelectObject(mem_dc, pen);
                        MoveToEx(mem_dc, prev_cx + 10, cy, null_mut());
                        LineTo(mem_dc, cx - 10, cy);
                        SelectObject(mem_dc, op);
                        DeleteObject(pen);
                    }
                    let (dot_col, txt_col) = if i < cur_idx {
                        (rgb(16, 185, 129), rgb(5, 150, 105))
                    } else if i == cur_idx {
                        (rgb(37, 99, 235), rgb(24, 24, 27))
                    } else {
                        (rgb(203, 213, 225), rgb(148, 163, 184))
                    };
                    draw_dot(mem_dc, cx, cy, 7, dot_col);
                    SelectObject(mem_dc, f_body);
                    draw_text_in(
                        mem_dc,
                        label,
                        RECT {
                            left: left + pad_x + col_w * i as i32,
                            top: step_top + 26,
                            right: left + pad_x + col_w * (i as i32 + 1),
                            bottom: step_top + 48,
                        },
                        txt_col,
                        DT_CENTER | DT_SINGLELINE,
                    );
                }

                // 实时状态详情轻色条
                let detail_rc = RECT {
                    left: left + 36,
                    top: top + 170,
                    right: card.right - 36,
                    bottom: top + 202,
                };
                fill_round_rect(mem_dc, detail_rc, 10, rgb(244, 246, 249), rgb(244, 246, 249));
                SelectObject(mem_dc, f_body);
                draw_text_in(
                    mem_dc,
                    detail,
                    RECT {
                        left: detail_rc.left + 12,
                        top: detail_rc.top,
                        right: detail_rc.right - 12,
                        bottom: detail_rc.bottom,
                    },
                    rgb(82, 82, 91),
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                // 取消按钮
                let btn_w = 104;
                let btn_h = 34;
                let btn_rc = RECT {
                    left: (w - btn_w) / 2,
                    top: card.bottom - 52,
                    right: (w + btn_w) / 2,
                    bottom: card.bottom - 52 + btn_h,
                };
                let hovered = hover_btn == Some(MainButtonKind::Cancel);
                fill_round_rect(
                    mem_dc,
                    btn_rc,
                    12,
                    if hovered { rgb(235, 240, 246) } else { rgb(244, 246, 249) },
                    rgb(226, 232, 240),
                );
                SelectObject(mem_dc, f_btn);
                draw_text_in(
                    mem_dc,
                    "取消",
                    btn_rc,
                    rgb(24, 24, 27),
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                hits.push(HitRect { rect: btn_rc, kind: MainButtonKind::Cancel });
            }
            SessionStage::Reconnecting { .. } | SessionStage::Recovering { .. } => {
                let (heading, subheading, detail) = match stage {
                    SessionStage::Reconnecting { round, max, detail } =>
                        ("连接中断，正在重连…", format!("{device_name} · 第 {round} / {max} 次"), detail.as_str()),
                    SessionStage::Recovering { detail } =>
                        ("正在恢复画面…", device_name.to_string(), *detail),
                    _ => unreachable!(),
                };
                let card_w = 460.min(w - 48).max(300);
                let card_h = 204;
                let left = (w - card_w) / 2;
                let top = (h - card_h) / 2;
                let card = RECT { left, top, right: left + card_w, bottom: top + card_h };
                fill_round_rect(mem_dc, card, 20, rgb(255, 255, 255), rgb(253, 230, 138));
                draw_pixel_card_accents(mem_dc, card);

                SelectObject(mem_dc, f_title);
                draw_text_in(
                    mem_dc,
                    heading,
                    RECT { left: left + 24, top: top + 28, right: card.right - 24, bottom: top + 58 },
                    rgb(180, 83, 9),
                    DT_CENTER | DT_SINGLELINE,
                );
                SelectObject(mem_dc, f_sub);
                draw_text_in(
                    mem_dc,
                    &subheading,
                    RECT { left: left + 24, top: top + 66, right: card.right - 24, bottom: top + 90 },
                    rgb(24, 24, 27),
                    DT_CENTER | DT_SINGLELINE,
                );
                SelectObject(mem_dc, f_body);
                draw_text_in(
                    mem_dc,
                    detail,
                    RECT { left: left + 24, top: top + 98, right: card.right - 24, bottom: top + 124 },
                    rgb(113, 113, 122),
                    DT_CENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                let btn_w = 108;
                let btn_h = 34;
                let btn_rc = RECT {
                    left: (w - btn_w) / 2,
                    top: card.bottom - 52,
                    right: (w + btn_w) / 2,
                    bottom: card.bottom - 52 + btn_h,
                };
                let hovered = hover_btn == Some(MainButtonKind::Cancel);
                fill_round_rect(
                    mem_dc,
                    btn_rc,
                    12,
                    if hovered { rgb(235, 240, 246) } else { rgb(244, 246, 249) },
                    rgb(226, 232, 240),
                );
                SelectObject(mem_dc, f_btn);
                draw_text_in(
                    mem_dc,
                    "断开退出",
                    btn_rc,
                    rgb(24, 24, 27),
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                hits.push(HitRect { rect: btn_rc, kind: MainButtonKind::Cancel });
            }
            SessionStage::Failed { reason, diagnostics } => {
                let card_w = 640.min(w - 48).max(380);
                let card_h = 408.min(h - 48).max(280);
                let left = (w - card_w) / 2;
                let top = (h - card_h) / 2;
                let card = RECT { left, top, right: left + card_w, bottom: top + card_h };
                fill_round_rect(mem_dc, card, 20, rgb(255, 255, 255), rgb(254, 205, 211));

                draw_dot(mem_dc, left + 36, top + 40, 8, rgb(225, 29, 72));
                SelectObject(mem_dc, f_title);
                draw_text_in(
                    mem_dc,
                    &format!("无法连接到 {device_name}"),
                    RECT { left: left + 54, top: top + 26, right: card.right - 28, bottom: top + 56 },
                    rgb(24, 24, 27),
                    DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
                );

                SelectObject(mem_dc, f_sub);
                draw_text_in(
                    mem_dc,
                    reason,
                    RECT { left: left + 28, top: top + 64, right: card.right - 28, bottom: top + 102 },
                    rgb(82, 82, 91),
                    DT_LEFT | DT_WORDBREAK,
                );

                // 浅雾诊断事实区
                let diag_rc = RECT {
                    left: left + 28,
                    top: top + 112,
                    right: card.right - 28,
                    bottom: card.bottom - 72,
                };
                fill_round_rect(mem_dc, diag_rc, 12, rgb(244, 246, 249), rgb(226, 232, 240));
                SelectObject(mem_dc, f_mono);
                let inner_diag = RECT {
                    left: diag_rc.left + 14,
                    top: diag_rc.top + 12,
                    right: diag_rc.right - 14,
                    bottom: diag_rc.bottom - 12,
                };
                draw_text_in(
                    mem_dc,
                    if diagnostics.is_empty() {
                        "没有更多诊断信息，完整记录保存在诊断日志目录。"
                    } else {
                        diagnostics
                    },
                    inner_diag,
                    rgb(82, 82, 91),
                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                );

                let btn_y = card.bottom - 52;
                let btn_h = 34;
                let btns = [
                    (MainButtonKind::Retry, "重试", 92, true),
                    (MainButtonKind::OpenDiagnostics, "网络诊断", 104, false),
                    (
                        MainButtonKind::CopyDiagnostics,
                        if copied_notice { "已复制 ✓" } else { "复制诊断" },
                        104,
                        false,
                    ),
                ];
                let mut bx = left + 28;
                SelectObject(mem_dc, f_btn);
                for (kind, label, bw, primary) in btns {
                    let brc = RECT { left: bx, top: btn_y, right: bx + bw, bottom: btn_y + btn_h };
                    let hovered = hover_btn == Some(kind);
                    let (fill, border, fg) = if primary {
                        (
                            if hovered { rgb(29, 78, 216) } else { rgb(37, 99, 235) },
                            rgb(37, 99, 235),
                            rgb(255, 255, 255),
                        )
                    } else {
                        (
                            if hovered { rgb(235, 240, 246) } else { rgb(244, 246, 249) },
                            rgb(244, 246, 249),
                            rgb(24, 24, 27),
                        )
                    };
                    fill_round_rect(mem_dc, brc, 12, fill, border);
                    draw_text_in(mem_dc, label, brc, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                    hits.push(HitRect { rect: brc, kind });
                    bx += bw + 10;
                }

                let close_rc = RECT {
                    left: card.right - 28 - 80,
                    top: btn_y,
                    right: card.right - 28,
                    bottom: btn_y + btn_h,
                };
                let hovered = hover_btn == Some(MainButtonKind::Cancel);
                fill_round_rect(
                    mem_dc,
                    close_rc,
                    12,
                    if hovered { rgb(235, 240, 246) } else { rgb(244, 246, 249) },
                    rgb(244, 246, 249),
                );
                draw_text_in(
                    mem_dc,
                    "关闭",
                    close_rc,
                    rgb(113, 113, 122),
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
                hits.push(HitRect { rect: close_rc, kind: MainButtonKind::Cancel });
            }
            SessionStage::Ended { reason } => {
                // 对方主动结束：一句话加“关闭”，不提供重试
                let _ = device_name;
                let card_w = 360.min(w - 48).max(280);
                let card_h = if reason.is_empty() { 132 } else { 172 };
                let left = (w - card_w) / 2;
                let top = (h - card_h) / 2;
                let card = RECT { left, top, right: left + card_w, bottom: top + card_h };
                fill_round_rect(mem_dc, card, 20, rgb(255, 255, 255), rgb(226, 232, 240));

                draw_dot(mem_dc, left + 32, top + 38, 7, rgb(161, 161, 170));
                SelectObject(mem_dc, f_title);
                draw_text_in(
                    mem_dc,
                    "被对方断开",
                    RECT { left: left + 48, top: top + 22, right: card.right - 24, bottom: top + 54 },
                    rgb(24, 24, 27),
                    DT_LEFT | DT_SINGLELINE | DT_VCENTER,
                );
                if !reason.is_empty() {
                    SelectObject(mem_dc, f_sub);
                    draw_text_in(
                        mem_dc,
                        reason,
                        RECT { left: left + 24, top: top + 64, right: card.right - 24, bottom: card.bottom - 60 },
                        rgb(82, 82, 91),
                        DT_LEFT | DT_WORDBREAK,
                    );
                }

                SelectObject(mem_dc, f_btn);
                let brc = RECT { left: card.right - 24 - 96, top: card.bottom - 52, right: card.right - 24, bottom: card.bottom - 18 };
                let hovered = hover_btn == Some(MainButtonKind::Cancel);
                fill_round_rect(
                    mem_dc,
                    brc,
                    12,
                    if hovered { rgb(29, 78, 216) } else { rgb(37, 99, 235) },
                    rgb(37, 99, 235),
                );
                draw_text_in(mem_dc, "关闭", brc, rgb(255, 255, 255), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                hits.push(HitRect { rect: brc, kind: MainButtonKind::Cancel });
            }
            SessionStage::Streaming => {}
        }

        // 先把原来的字体换回去再删（内存 DC 删掉之前）
        drop(fonts);

        // 画到 rc 指定的位置（会话窗口有自绘标题栏时，进度页从标题栏下面开始）。
        // 先撤掉缩放，否则拷贝时会被再放大一次。
        ModifyWorldTransform(mem_dc, null(), MWT_IDENTITY);
        BitBlt(hdc, rc.left, rc.top, pw, ph, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
    }
    hits
}

// ─── 自绘标题栏 ───────────────────────────────────────────────────────────────

/// 自绘标题栏在 96 DPI 下的高度。
pub const CAPTION_HEIGHT_96: i32 = 36;
/// 每个窗口按钮在 96 DPI 下的宽度。
const CAPTION_BUTTON_W_96: i32 = 46;

/// 标题栏右侧的三个窗口按钮。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionButton {
    Minimize,
    Maximize,
    Close,
}

/// 窗口当前的 DPI 缩放（96 DPI 为 1.0）。
pub fn window_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd) };
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

/// 自绘标题栏的实际高度（像素）。全屏（窗口没有标题栏样式）时为 0。
pub fn caption_height(hwnd: HWND) -> i32 {
    if hwnd.is_null() {
        return 0;
    }
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) } as u32;
    if style & WS_CAPTION != WS_CAPTION {
        return 0;
    }
    (CAPTION_HEIGHT_96 as f32 * window_scale(hwnd)).round() as i32
}

/// 三个窗口按钮的位置（客户区坐标），从左到右：最小化、最大化、关闭。
pub fn caption_buttons(width: i32, cap_h: i32, scale: f32) -> [(CaptionButton, RECT); 3] {
    let bw = (CAPTION_BUTTON_W_96 as f32 * scale).round() as i32;
    let at = |i: i32| RECT { left: width - bw * (3 - i), top: 0, right: width - bw * (2 - i), bottom: cap_h };
    [(CaptionButton::Minimize, at(0)), (CaptionButton::Maximize, at(1)), (CaptionButton::Close, at(2))]
}

/// 双缓冲绘制会话窗口的标题栏：浅色底、左边像素 Logo 和标题，右边最小化 / 最大化 / 关闭。
/// 配色和进度页、主窗口一致。
#[allow(clippy::too_many_arguments)] // 绘制参数均为独立的标量/句柄，拆结构体收益不大
pub fn paint_caption(
    hdc: HDC,
    width: i32,
    cap_h: i32,
    scale: f32,
    title: &str,
    subtitle: &str,
    maximized: bool,
    hover: Option<CaptionButton>,
) {
    let w = width.max(1);
    let h = cap_h.max(1);
    let s = |v: i32| (v as f32 * scale).round() as i32;
    unsafe {
        let mem_dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem_dc, bmp);
        SetBkMode(mem_dc, TRANSPARENT as i32);

        let bg = CreateSolidBrush(rgb(241, 245, 250));
        FillRect(mem_dc, &RECT { left: 0, top: 0, right: w, bottom: h }, bg);
        DeleteObject(bg);
        // 底部细分割线
        let line = CreateSolidBrush(rgb(226, 232, 240));
        FillRect(mem_dc, &RECT { left: 0, top: h - 1, right: w, bottom: h }, line);
        DeleteObject(line);

        // 左边：青紫两格像素点缀 + 标题
        let cell = s(4).max(3);
        let cy = h / 2;
        let lx = s(14);
        let cyan = CreateSolidBrush(rgb(34, 211, 238));
        let violet = CreateSolidBrush(rgb(139, 92, 246));
        FillRect(mem_dc, &RECT { left: lx, top: cy - cell, right: lx + cell, bottom: cy }, cyan);
        FillRect(mem_dc, &RECT { left: lx + cell + 2, top: cy - cell, right: lx + cell * 2 + 2, bottom: cy }, violet);
        FillRect(mem_dc, &RECT { left: lx + cell + 2, top: cy + 2, right: lx + cell * 2 + 2, bottom: cy + cell + 2 }, violet);
        DeleteObject(cyan);
        DeleteObject(violet);

        let buttons = caption_buttons(w, h, scale);
        let flags = DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX;
        let text_right = buttons[0].1.left - s(8);
        let font = make_font(s(13), 600);
        let old_font = SelectObject(mem_dc, font);
        let mut title_rc = RECT { left: lx + cell * 2 + s(12), top: 0, right: text_right, bottom: h };
        draw_text_in(mem_dc, title, title_rc, rgb(24, 24, 27), flags);
        // 量出设备名的宽度，灰字接在后面
        let wt = wide(title);
        DrawTextW(mem_dc, wt.as_ptr(), -1, &mut title_rc, flags | DT_CALCRECT);
        SelectObject(mem_dc, old_font);
        DeleteObject(font);
        if !subtitle.is_empty() && title_rc.right + s(16) < text_right {
            let small = make_font(s(12), 400);
            let old = SelectObject(mem_dc, small);
            let sub_rc = RECT { left: title_rc.right + s(16), top: 0, right: text_right, bottom: h };
            draw_text_in(mem_dc, subtitle, sub_rc, rgb(113, 113, 122), flags);
            SelectObject(mem_dc, old);
            DeleteObject(small);
        }

        // 右边三个按钮
        for (kind, rc) in buttons {
            let hovered = hover == Some(kind);
            let (fill, ink) = match (kind, hovered) {
                (CaptionButton::Close, true) => (Some(rgb(225, 29, 72)), rgb(255, 255, 255)),
                (_, true) => (Some(rgb(226, 232, 240)), rgb(24, 24, 27)),
                _ => (None, rgb(82, 82, 91)),
            };
            if let Some(fill) = fill {
                let b = CreateSolidBrush(fill);
                FillRect(mem_dc, &RECT { bottom: rc.bottom - 1, ..rc }, b);
                DeleteObject(b);
            }
            let pen = CreatePen(PS_SOLID, s(1).max(1), ink);
            let old_pen = SelectObject(mem_dc, pen);
            let (mx, my) = ((rc.left + rc.right) / 2, (rc.top + rc.bottom) / 2);
            let r = s(5);
            match kind {
                CaptionButton::Minimize => {
                    MoveToEx(mem_dc, mx - r, my, null_mut());
                    LineTo(mem_dc, mx + r + 1, my);
                }
                CaptionButton::Maximize if maximized => {
                    // 还原：两个错开的方框
                    let d = s(2);
                    draw_box(mem_dc, mx - r, my - r + d, mx + r - d, my + r);
                    MoveToEx(mem_dc, mx - r + d, my - r + d, null_mut());
                    LineTo(mem_dc, mx - r + d, my - r);
                    LineTo(mem_dc, mx + r, my - r);
                    LineTo(mem_dc, mx + r, my + r - d);
                    LineTo(mem_dc, mx + r - d, my + r - d);
                }
                CaptionButton::Maximize => draw_box(mem_dc, mx - r, my - r, mx + r, my + r),
                CaptionButton::Close => {
                    MoveToEx(mem_dc, mx - r, my - r, null_mut());
                    LineTo(mem_dc, mx + r + 1, my + r + 1);
                    MoveToEx(mem_dc, mx + r, my - r, null_mut());
                    LineTo(mem_dc, mx - r - 1, my + r + 1);
                }
            }
            SelectObject(mem_dc, old_pen);
            DeleteObject(pen);
        }

        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
    }
}

fn draw_box(hdc: HDC, l: i32, t: i32, r: i32, b: i32) {
    unsafe {
        MoveToEx(hdc, l, t, null_mut());
        LineTo(hdc, r, t);
        LineTo(hdc, r, b);
        LineTo(hdc, l, b);
        LineTo(hdc, l, t);
    }
}

/// 从远端显示器列表确定当前生效的显示器索引；`active_monitor < 0` 或已失效时回落主屏/首屏。
pub(crate) fn effective_monitor_index(monitors: &[stream_proto::MonitorInfo], active_monitor: i32) -> Option<i32> {
    if active_monitor >= 0 && monitors.iter().any(|m| m.index as i32 == active_monitor) {
        return Some(active_monitor);
    }
    monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .map(|m| m.index as i32)
}

/// 按远端显示器列表顺序取下一块屏（末屏回首屏）；0 块或 1 块屏返回 `None`。
pub(crate) fn next_monitor_index(monitors: &[stream_proto::MonitorInfo], active_monitor: i32) -> Option<i32> {
    if monitors.len() <= 1 {
        return None;
    }
    let current = effective_monitor_index(monitors, active_monitor)?;
    let pos = monitors.iter().position(|m| m.index as i32 == current)?;
    Some(monitors[(pos + 1) % monitors.len()].index as i32)
}

/// 按 1-based 序号（1..=4）取远端显示器索引；不存在返回 `None`。
pub(crate) fn nth_monitor_index(monitors: &[stream_proto::MonitorInfo], slot: usize) -> Option<i32> {
    slot.checked_sub(1).and_then(|i| monitors.get(i)).map(|m| m.index as i32)
}

/// 顶部居中悬浮胶囊工具条数据快照。
pub struct ToolbarDrawInfo<'a> {
    pub device_name: &'a str,
    pub hud: Option<&'a HudSnapshot>,
    pub control: bool,
    pub audio_enabled: bool,
    pub fullscreen: bool,
    pub pinned: bool,
    pub hover: Option<ToolbarItemKind>,
    pub toast: Option<&'a str>,
    /// 线路带不动当前档位时，建议降到的档位名（“1080p”）；工具条中间显示提示和按钮
    pub suggest: Option<&'a str>,
    /// 显示“文件传输”按钮（对方是已配对的 Windows 设备时）
    pub file_transfer: bool,
}

/// 绘制顶部居中胶囊工具条，返回命中矩形。直接画在 `hdc` 上，坐标是 96 DPI 下的逻辑像素
/// （由 [`crate::layered::render_layered`] 负责放大、抗锯齿和透明度）。
pub fn paint_toolbar(hdc: HDC, rc: RECT, info: &ToolbarDrawInfo<'_>) -> Vec<HitRect<ToolbarItemKind>> {
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);
    let mut hits = Vec::new();

    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);

        // 底板（毛玻璃）和外轮廓描边由 layered::compose 合成，这里只画内容

        // 丢掉时换回 DC 原来的字体再删（提前返回的分支也一样）
        let fonts = ScopedFonts::new(hdc, [(13, 600), (12, 500)]);
        let [f_name, f_item] = fonts.fonts;

        // 左侧：线路圆点 + 设备名
        let route = info.hud.map_or(RouteKind::Lan, |h| h.route_kind);
        draw_dot(hdc, 20, h / 2, 5, route_color(route));
        // 降档建议出来的那十秒里，左边的设备名和屏幕按钮让给它：窗口不宽时中间没有空地方
        if let Some(label) = info.suggest {
            SelectObject(hdc, f_item);
            let text = format!("带宽不够 · 降到 {label}");
            let bw = 158;
            let brc = RECT { left: 32, top: 8, right: 32 + bw, bottom: h - 8 };
            let hovered = info.hover == Some(ToolbarItemKind::LowerResolution);
            let fill = if hovered { rgb(254, 243, 199) } else { rgb(255, 251, 235) };
            fill_round_rect(hdc, brc, h - 16, fill, rgb(253, 230, 138));
            draw_text_in(hdc, &text, brc, rgb(180, 83, 9), DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            hits.push(HitRect { rect: brc, kind: ToolbarItemKind::LowerResolution });
            paint_toolbar_right(hdc, w, h, brc.right + 8, info, &mut hits);
            return hits;
        }
        if let Some(toast) = info.toast {
            SelectObject(hdc, f_item);
            let bw = (toast.chars().count() as i32 * 13 + 24)
                .clamp(112, 260)
                .min((w - 44).max(112));
            let brc = RECT { left: 32, top: 8, right: 32 + bw, bottom: h - 8 };
            fill_round_rect(hdc, brc, h - 16, rgb(255, 251, 235), rgb(253, 230, 138));
            draw_text_in(hdc, toast, brc, rgb(180, 83, 9), DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
            paint_toolbar_right(hdc, w, h, brc.right + 8, info, &mut hits);
            return hits;
        }
        // 设备名只在放得下时显示：按钮优先（窗口模式下标题栏里已经有设备名）
        let monitors_w = info.hud.map_or(0, |h| h.monitors.len().min(4) as i32 * 58);
        let right_w = if info.file_transfer { TOOLBAR_RIGHT_W } else { TOOLBAR_RIGHT_W - FILE_TRANSFER_W - 6 };
        let room = w - 32 - 22 - monitors_w - right_w - 8;
        let name_w = (info.device_name.chars().count() as i32 * 10).clamp(64, 148).min(room);
        let mut lx = if name_w >= 56 {
            SelectObject(hdc, f_name);
            draw_text_in(
                hdc,
                info.device_name,
                RECT { left: 32, top: 0, right: 32 + name_w, bottom: h },
                rgb(24, 24, 27),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            32 + name_w + 10
        } else {
            32
        };

        // 细竖分割线
        let div_pen = CreatePen(PS_SOLID, 1, rgb(226, 232, 240));
        let op = SelectObject(hdc, div_pen);
        MoveToEx(hdc, lx, 12, null_mut());
        LineTo(hdc, lx, h - 12);
        SelectObject(hdc, op);
        DeleteObject(div_pen);
        lx += 12;

        // 屏幕切换胶囊（屏 1 / 屏 2）
        SelectObject(hdc, f_item);
        if let Some(hud) = info.hud {
            let monitors = &hud.monitors;
            let active_idx = effective_monitor_index(monitors, hud.active_monitor).unwrap_or(-1);
            for m in monitors.iter().take(4) {
                let idx = m.index as i32;
                let active = idx == active_idx;
                let label = format!("屏 {}", m.index + 1);
                let bw = 52;
                let brc = RECT { left: lx, top: 8, right: lx + bw, bottom: h - 8 };
                let hovered = info.hover == Some(ToolbarItemKind::Monitor(idx));
                let (fill, border, fg) = if active {
                    (rgb(37, 99, 235), rgb(37, 99, 235), rgb(255, 255, 255))
                } else if hovered {
                    (rgb(235, 240, 246), rgb(235, 240, 246), rgb(24, 24, 27))
                } else {
                    (rgb(241, 245, 249), rgb(241, 245, 249), rgb(63, 63, 70))
                };
                if active || hovered {
                    fill_round_rect(hdc, brc, h - 16, fill, border);
                }
                draw_text_in(hdc, &label, brc, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                hits.push(HitRect { rect: brc, kind: ToolbarItemKind::Monitor(idx) });
                lx += bw + 6;
            }
        }

        paint_toolbar_right(hdc, w, h, lx, info, &mut hits);
        drop(fonts);
    }
    hits
}

const FILE_TRANSFER_W: i32 = 62;
/// 工具条右侧那组按钮全部显示时占的宽度（逻辑像素）：按钮、间距和右边留白。
const TOOLBAR_RIGHT_W: i32 = 58 + 54 + 62 + 60 + 54 + 60 + 62 + 66 + FILE_TRANSFER_W + 9 * 6 + 12;

/// 工具条右侧胶囊操作组（从右往左排），排到 `lx` 放不下就不排了（最左边的几个先省掉）。
fn paint_toolbar_right(hdc: HDC, w: i32, h: i32, lx: i32, info: &ToolbarDrawInfo<'_>, hits: &mut Vec<HitRect<ToolbarItemKind>>) {
    // 右侧胶囊操作组（从右往左排）
    let right_items: [(ToolbarItemKind, &str, i32, u8); 9] = [
        (ToolbarItemKind::Disconnect, "断开", 58, 3),
        (
            ToolbarItemKind::Pin,
            if info.pinned { "已固定" } else { "固定" },
            54,
            if info.pinned { 4 } else { 0 },
        ),
        (
            ToolbarItemKind::Fullscreen,
            if info.fullscreen { "退出全屏" } else { "全屏" },
            62,
            0,
        ),
        (ToolbarItemKind::SpecialKeys, "按键 ▾", 60, 0),
        (
            ToolbarItemKind::Audio,
            if info.audio_enabled { "声音" } else { "静音" },
            54,
            if info.audio_enabled { 0 } else { 2 },
        ),
        (ToolbarItemKind::Stats, "信息 ▾", 60, 0),
        (ToolbarItemKind::Quality, "画质 ▾", 62, 4),
        (
            ToolbarItemKind::Control,
            if info.control { "控制中" } else { "仅观看" },
            66,
            if info.control { 1 } else { 2 },
        ),
        // 排在最左边：窗口窄时最先省掉它，原有按钮不受影响
        (ToolbarItemKind::FileTransfer, "文件传输", FILE_TRANSFER_W, 0),
    ];

    let mut rx = w - 12;
    for (kind, label, bw, style) in right_items {
        if kind == ToolbarItemKind::FileTransfer && !info.file_transfer {
            continue;
        }
        if rx - bw < lx + 4 {
            break;
        }
        let brc = RECT { left: rx - bw, top: 8, right: rx, bottom: h - 8 };
        let hovered = info.hover == Some(kind);
        let pill_r = h - 16;
        let (fill, border, fg) = match style {
            1 => (
                if hovered { rgb(29, 78, 216) } else { rgb(37, 99, 235) },
                rgb(37, 99, 235),
                rgb(255, 255, 255),
            ),
            2 => (
                if hovered { rgb(254, 243, 199) } else { rgb(255, 251, 235) },
                rgb(253, 230, 138),
                rgb(180, 83, 9),
            ),
            3 => (
                if hovered { rgb(190, 18, 60) } else { rgb(225, 29, 72) },
                rgb(225, 29, 72),
                rgb(255, 255, 255),
            ),
            4 => (
                if hovered { rgb(226, 232, 240) } else { rgb(241, 245, 249) },
                rgb(226, 232, 240),
                rgb(24, 24, 27),
            ),
            _ => (
                if hovered { rgb(241, 245, 249) } else { rgb(248, 250, 253) },
                if hovered { rgb(226, 232, 240) } else { rgb(248, 250, 253) },
                rgb(24, 24, 27),
            ),
        };
        // 普通按钮平时透明，露出毛玻璃；悬停时才有底
        if style != 0 || hovered {
            fill_round_rect(hdc, brc, pill_r, fill, border);
        }
        draw_text_in(hdc, label, brc, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
        hits.push(HitRect { rect: brc, kind });
        rx -= bw + 6;
    }
}

/// 绘制状态角标。和工具条一样直接画在 `hdc` 上，逻辑像素坐标。
///
/// 一共四行加一条细折线（2026-12-08 精简）：
/// 1. 线路 · 分辨率 帧率 编码，右边是已连接时长
/// 2. 画面延迟（采集到解码）和网络往返
/// 3. 各环节耗时：采集、编码、解码
/// 4. 码率和丢包（网络丢包 / 补发后仍丢）
/// 5. 最近 30 秒往返延迟的走势
///
/// 这是“详细”的样子；`mode` 是精简时改画一行（见 [`paint_stats_compact`]），隐藏时角标窗口不显示、不会画。
pub fn paint_stats_badge(hdc: HDC, rc: RECT, hud: Option<&HudSnapshot>, mode: StatsMode) {
    if mode == StatsMode::Compact {
        paint_stats_compact(hdc, rc, hud);
        return;
    }
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);
        // 底板是 80% 透明的黑色（由 layered::compose 合成），字直接用白色，不加影子
        let full = RECT { left: 0, top: 0, right: w, bottom: h };
        // 丢掉时换回 DC 原来的字体再删（提前返回的分支也一样）
        let fonts = ScopedFonts::new(hdc, [(12, 600), (11, 500)]);
        let [f_head, f_line] = fonts.fonts;
        let white = rgb(255, 255, 255);
        let one_line = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX;

        let Some(hud) = hud else {
            SelectObject(hdc, f_line);
            draw_text_in(hdc, "Waiting for stats…", full, white, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            return;
        };

        let ms = |v: Option<f64>| v.map_or("—".to_string(), |m| format!("{m:.1}"));
        let pct = |v: Option<f64>| v.map_or("0.0%".to_string(), |p| format!("{p:.1}%"));
        let (pad, line_h) = (10, 17);
        let row = |i: i32| RECT { left: pad, top: 6 + i * line_h, right: w - pad, bottom: 6 + (i + 1) * line_h };
        // 窄而高：一行一项，名字靠左、数值靠右
        let kv = |i: i32, key: &str, value: &str| {
            draw_text_in(hdc, key, row(i), white, DT_LEFT | one_line);
            draw_text_in(hdc, value, row(i), white, DT_RIGHT | one_line);
        };

        // 1. 线路 · 档位
        draw_dot(hdc, pad + 3, 6 + line_h / 2, 3, route_color(hud.route_kind));
        SelectObject(hdc, f_head);
        let route = match hud.route_kind {
            RouteKind::Lan => "LAN",
            RouteKind::WanDirect => "P2P",
            RouteKind::Ipv6 => "IPv6",
        };
        let res = match hud.active_profile.height {
            720 | 1080 | 1440 | 2160 => hud.active_profile.resolution_label().to_string(),
            h => format!("{h}p"),
        };
        let head = format!("{route} · {res} {:.0}fps {}", hud.fps, hud.active_profile.codec.label());
        draw_text_in(hdc, &head, RECT { left: pad + 12, ..row(0) }, white, DT_LEFT | one_line);
        SelectObject(hdc, f_line);

        // 2..7. 每行一项
        let elapsed = format!("{:02}:{:02}", hud.elapsed_secs / 60, hud.elapsed_secs % 60);
        kv(1, "Time", &elapsed);
        // 均衡、流畅模式下总延迟里含着播放缓冲，标在名字后面
        let latency_key = hud.playout_ms.map_or("Latency".to_string(), |b| format!("Latency (buffer {b:.0})"));
        kv(2, &latency_key, &format!("{} ms", ms(hud.capture_to_decode_ms)));
        // 开着模拟网络时在受影响的那几项后面标出来，免得忘了关
        let sim = hud.network_sim;
        kv(3, if sim.delay_ms > 0 { "RTT (sim)" } else { "RTT" }, &format!("{} ms", ms(hud.rtt_ms)));
        kv(4, "Cap/Enc/Dec", &format!("{}/{}/{}", ms(hud.capture_ms), ms(hud.encode_ms), ms(hud.decode_ms)));
        // 收到的速率 / 主机编码器当前的码率（自动调码率后的值）；开了模拟限速时标在名字后面
        let enc = hud.encoder_kbps.map_or("—".to_string(), |k| format!("{:.1}", f64::from(k) / 1000.0));
        let key = sim
            .limit_kbps
            .map_or("Bitrate".to_string(), |k| format!("Bitrate (limit {})", f64::from(k) / 1000.0));
        kv(5, &key, &format!("{:.1} / {enc} Mbps", hud.rx_mbps));
        // 斜杠后面是补发之后仍然丢掉的
        kv(6, if sim.loss_permille > 0 { "Loss (sim)" } else { "Loss" }, &format!("{} / {}", pct(hud.net_loss_pct), pct(hud.final_loss_pct)));

        // 8. 往返延迟走势：一条细线，不画坐标和标题
        let (g_left, g_right) = (pad, w - pad);
        let (plot_top, plot_bottom) = (6 + STATS_ROWS * line_h + 3, h - 6);
        let peak = hud.rtt_history.iter().filter_map(|(_, r)| *r).fold(0.0f32, f32::max);
        let ceiling = (2.0f32).powf(peak.max(1.0).log2().ceil()).max(5.0);
        let line_pen = CreatePen(PS_SOLID, 2, rgb(147, 197, 253));
        let op = SelectObject(hdc, line_pen);
        let mut prev: Option<(i32, i32, f32)> = None;
        for &(age_s, rtt_opt) in &hud.rtt_history {
            let Some(val) = rtt_opt else {
                prev = None;
                continue;
            };
            let tn = 1.0 - (age_s / 30.0).clamp(0.0, 1.0);
            let x = g_left + (tn * (g_right - g_left) as f32).round() as i32;
            let yn = (val / ceiling).clamp(0.0, 1.0);
            let py = plot_bottom - (yn * (plot_bottom - plot_top).max(2) as f32).round() as i32;
            if let Some((px, ppy, prev_age)) = prev
                && (prev_age - age_s).abs() <= 0.85
            {
                MoveToEx(hdc, px, ppy, null_mut());
                LineTo(hdc, x, py);
            }
            prev = Some((x, py, age_s));
        }
        SelectObject(hdc, op);
        DeleteObject(line_pen);
        drop(fonts);
    }
}

/// 精简角标：一行，线路圆点 + 分辨率 帧率 编码，右边是总延迟（采集到解码）和丢包。
///
/// 丢包是网络丢包；补发后仍有丢包（画面会受影响）时整行数字变成琥珀色，后面跟上补发后的值。
fn paint_stats_compact(hdc: HDC, rc: RECT, hud: Option<&HudSnapshot>) {
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);
    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);
        let font = make_font(12, 600);
        let old = SelectObject(hdc, font);
        let white = rgb(255, 255, 255);
        let one_line = DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX;
        let full = RECT { left: 0, top: 0, right: w, bottom: h };
        match hud {
            None => draw_text_in(hdc, "Waiting for stats…", full, white, DT_CENTER | one_line),
            Some(hud) => {
                let pad = 10;
                draw_dot(hdc, pad + 3, h / 2, 3, route_color(hud.route_kind));
                let res = match hud.active_profile.height {
                    720 | 1080 | 1440 | 2160 => hud.active_profile.resolution_label().to_string(),
                    other => format!("{other}p"),
                };
                // 开着模拟网络时编码的位置改成 SIM，免得忘了关
                let tail = if hud.network_sim.is_off() { hud.active_profile.codec.label() } else { "SIM" };
                let head = format!("{res} {:.0}fps {tail}", hud.fps);
                draw_text_in(hdc, &head, RECT { left: pad + 12, top: 0, right: w - pad, bottom: h }, white, DT_LEFT | one_line);
                let latency = hud.capture_to_decode_ms.map_or("—".to_string(), |m| format!("{m:.0} ms"));
                let net = hud.net_loss_pct.unwrap_or(0.0);
                let fin = hud.final_loss_pct.unwrap_or(0.0);
                let (loss, color) = if fin >= 0.05 {
                    (format!("{net:.1}%/{fin:.1}%"), rgb(252, 211, 77))
                } else {
                    (format!("{net:.1}%"), white)
                };
                // 两列右对齐：丢包在最右，延迟在它左边
                let loss_w = if fin >= 0.05 { 78 } else { 44 };
                draw_text_in(hdc, &loss, RECT { left: w - pad - loss_w, top: 0, right: w - pad, bottom: h }, color, DT_RIGHT | one_line);
                draw_text_in(
                    hdc,
                    &latency,
                    RECT { left: w - pad - loss_w - 62, top: 0, right: w - pad - loss_w - 8, bottom: h },
                    white,
                    DT_RIGHT | one_line,
                );
            }
        }
        SelectObject(hdc, old);
        DeleteObject(font);
    }
}

/// 弹出“信息”菜单（状态角标显示成什么样），返回选中的样子；没选时为 None。
pub fn show_stats_menu(owner: HWND, screen_pt: POINT, current: StatsMode) -> Option<StatsMode> {
    const ID_DETAILED: usize = 901;
    const ID_COMPACT: usize = 902;
    const ID_HIDDEN: usize = 903;
    let cmd = unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return None;
        }
        let add = |id: usize, text: &str, checked: bool| {
            let flags = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(menu, flags, id, wide(text).as_ptr());
        };
        AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide("状态信息").as_ptr());
        add(ID_DETAILED, "详细（延迟分项、码率、走势）", current == StatsMode::Detailed);
        add(ID_COMPACT, "精简（分辨率、帧率、延迟、丢包）", current == StatsMode::Compact);
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        add(ID_HIDDEN, "不显示", current == StatsMode::Hidden);
        let res = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
            screen_pt.x,
            screen_pt.y,
            0,
            owner,
            null(),
        ) as usize;
        DestroyMenu(menu);
        res
    };
    match cmd {
        ID_DETAILED => Some(StatsMode::Detailed),
        ID_COMPACT => Some(StatsMode::Compact),
        ID_HIDDEN => Some(StatsMode::Hidden),
        _ => None,
    }
}

/// “画质”菜单里选了什么。
pub enum QualityChoice {
    /// 交给会话处理
    Action(UiAction),
    /// 换本机解码用的显卡（`gpus::available_decoders` 里的 device，None 为默认）
    Decoder(Option<u32>),
}

/// 弹出“画质”原生菜单并把用户选择转换为 [`QualityChoice`]。`decoder` 是现在选的解码显卡。
pub fn show_quality_menu(
    owner: HWND,
    screen_pt: POINT,
    hud: Option<&HudSnapshot>,
    decoder: Option<u32>,
) -> Option<QualityChoice> {
    let profile = hud.map_or_else(VideoProfile::default, |h| h.active_profile);
    let follow = hud.is_some_and(|h| h.follow_host_resolution);
    let auto_resolution = hud.is_none_or(|h| h.auto_resolution);
    let codecs = hud.map_or_else(|| vec![Codec::H264, Codec::Hevc], |h| h.available_codecs.clone());

    const ID_FOLLOW: usize = 100;
    const ID_H_720: usize = 101;
    const ID_H_1080: usize = 102;
    const ID_H_1440: usize = 103;
    const ID_H_2160: usize = 104;
    const ID_AUTO_RESOLUTION: usize = 105;
    const ID_FPS_30: usize = 201;
    const ID_FPS_60: usize = 202;
    const ID_FPS_90: usize = 203;
    const ID_FPS_120: usize = 204;
    const ID_FPS_144: usize = 205;
    const ID_Q_STD: usize = 301;
    const ID_Q_HIGH: usize = 302;
    const ID_C_H264: usize = 401;
    const ID_C_HEVC: usize = 402;
    const ID_LAT_BASE: usize = 500;
    // 声音偏移：提前、延后一档，归零
    const ID_AUDIO_EARLIER: usize = 901;
    const ID_AUDIO_LATER: usize = 902;
    const ID_AUDIO_RESET: usize = 903;
    let audio_offset = hud.map_or(0, |h| h.audio_offset_ms);
    let latency = hud.map_or(LatencyMode::LowLatency, |h| h.latency_mode);
    const ID_LIMIT_BASE: usize = 600;
    const ID_LIMIT_QUEUE: usize = 620;
    const ID_SIM_BASE: usize = 630;
    const ID_DELAY_BASE: usize = 640;
    const ID_LOSS_BASE: usize = 650;
    let sim = hud.map_or_else(Default::default, |h| h.network_sim);
    let limit = sim.limit_kbps;
    let limit_idx = BANDWIDTH_LIMITS.iter().position(|&(k, _)| k == limit).unwrap_or(0);
    // 主机的编码器：700 是自动，701.. 是列表里的第几个
    const ID_ENC_AUTO: usize = 700;
    let encoders = hud.map_or_else(Vec::new, |h| h.host_encoders.clone());
    let chosen_encoder = hud.and_then(|h| h.chosen_encoder.clone());
    let actual_encoder = hud.and_then(|h| h.host_encoder.clone());
    // 本机解码显卡：800 是默认，801.. 是列表里的第几个
    const ID_DEC_AUTO: usize = 800;
    let decoders = crate::gpus::available_decoders();

    let cmd = unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return None;
        }
        let add = |id: usize, text: &str, checked: bool| {
            let flags = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(menu, flags, id, wide(text).as_ptr());
        };
        AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide("分辨率").as_ptr());
        add(ID_FOLLOW, "跟随对方屏幕", follow);
        add(ID_H_720, "720p (1280×720)", !follow && profile.height == 720);
        add(ID_H_1080, "1080p (1920×1080)", !follow && profile.height == 1080);
        add(ID_H_1440, "2K (2560×1440)", !follow && profile.height == 1440);
        add(ID_H_2160, "4K (3840×2160)", !follow && profile.height == 2160);
        add(ID_AUTO_RESOLUTION, "线路太差时自动降低", auto_resolution);

        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide("帧率").as_ptr());
        add(ID_FPS_30, "30 fps", profile.fps == 30);
        add(ID_FPS_60, "60 fps", profile.fps == 60);
        add(ID_FPS_90, "90 fps", profile.fps == 90);
        add(ID_FPS_120, "120 fps", profile.fps == 120);
        add(ID_FPS_144, "144 fps", profile.fps == 144);

        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide("画质").as_ptr());
        add(ID_Q_STD, "标准", profile.quality == Quality::Standard);
        add(ID_Q_HIGH, "高清", profile.quality == Quality::High);

        if !codecs.is_empty() {
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide("视频编码").as_ptr());
            if codecs.contains(&Codec::Hevc) {
                add(ID_C_HEVC, "HEVC (H.265)", profile.codec == Codec::Hevc);
            }
            if codecs.contains(&Codec::H264) {
                add(ID_C_H264, "H.264", profile.codec == Codec::H264);
            }
        }

        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide("延迟模式").as_ptr());
        for (i, mode) in LatencyMode::ALL.into_iter().enumerate() {
            add(ID_LAT_BASE + i, latency_menu_label(mode), latency == mode);
        }

        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        let head = match audio_offset {
            0 => "声音偏移：0 ms".to_string(),
            ms if ms > 0 => format!("声音偏移：晚 {ms} ms"),
            ms => format!("声音偏移：早 {} ms（画面推迟）", -ms),
        };
        AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide(&head).as_ptr());
        let step = stream_client::AUDIO_OFFSET_STEP_MS;
        add(ID_AUDIO_EARLIER, &format!("声音提前 {step} ms"), false);
        add(ID_AUDIO_LATER, &format!("声音延后 {step} ms"), false);
        add(ID_AUDIO_RESET, "声音偏移归零", false);

        // 测试用：在本机模拟限速线路，看自动调码率的表现
        let sub = CreatePopupMenu();
        if !sub.is_null() {
            for (i, &(_, label)) in BANDWIDTH_LIMITS.iter().enumerate() {
                let flags = MF_STRING | if i == limit_idx { MF_CHECKED } else { MF_UNCHECKED };
                AppendMenuW(sub, flags, ID_LIMIT_BASE + i, wide(label).as_ptr());
            }
            AppendMenuW(sub, MF_SEPARATOR, 0, null());
            let flags = MF_STRING | if sim.limit_queues { MF_CHECKED } else { MF_UNCHECKED };
            AppendMenuW(sub, flags, ID_LIMIT_QUEUE, wide("超出时先排队，不直接丢包").as_ptr());
            AppendMenuW(menu, MF_SEPARATOR, 0, null());
            let title = if limit_idx == 0 { "限制带宽（测试）".to_string() } else {
                format!("限制带宽（测试）：{}", BANDWIDTH_LIMITS[limit_idx].1)
            };
            AppendMenuW(menu, MF_STRING | MF_POPUP, sub as usize, wide(&title).as_ptr());
        }

        // 测试用：在本机模拟延迟和丢包，键鼠和声音也一起受影响
        let (sub, delays, losses) = (CreatePopupMenu(), CreatePopupMenu(), CreatePopupMenu());
        if !sub.is_null() && !delays.is_null() && !losses.is_null() {
            let flags = |checked: bool| MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
            for (i, (label, _)) in NetworkSim::PRESETS.iter().enumerate() {
                AppendMenuW(sub, flags(sim.preset() == Some(i)), ID_SIM_BASE + i, wide(label).as_ptr());
            }
            for (i, ms) in NetworkSim::DELAYS_MS.iter().enumerate() {
                AppendMenuW(delays, flags(sim.delay_ms == *ms), ID_DELAY_BASE + i, wide(&format!("{ms} ms")).as_ptr());
            }
            for (i, loss) in NetworkSim::LOSSES_PERMILLE.iter().enumerate() {
                AppendMenuW(losses, flags(sim.loss_permille == *loss), ID_LOSS_BASE + i, wide(&netsim::loss_label(*loss)).as_ptr());
            }
            AppendMenuW(sub, MF_SEPARATOR, 0, null());
            AppendMenuW(sub, MF_STRING | MF_POPUP, delays as usize, wide("增加延迟").as_ptr());
            AppendMenuW(sub, MF_STRING | MF_POPUP, losses as usize, wide("丢包率").as_ptr());
            let title = sim.link_label().map_or("模拟网络（测试）".to_string(), |l| format!("模拟网络（测试）：{l}"));
            AppendMenuW(menu, MF_STRING | MF_POPUP, sub as usize, wide(&title).as_ptr());
        }

        // 测试用：主机用哪块显卡、哪家接口编码（旧版主机没有这个列表就不显示）
        if !encoders.is_empty() {
            let sub = CreatePopupMenu();
            if !sub.is_null() {
                let flags = |checked: bool| MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
                let auto_label = match actual_encoder.as_ref().filter(|_| chosen_encoder.is_none()) {
                    Some(id) => match encoders.iter().find(|e| &e.id == id) {
                        Some(e) => format!("自动（{}）", e.label),
                        None => "自动".to_string(),
                    },
                    None => "自动".to_string(),
                };
                AppendMenuW(sub, flags(chosen_encoder.is_none()), ID_ENC_AUTO, wide(&auto_label).as_ptr());
                for (i, e) in encoders.iter().enumerate() {
                    let codecs = e.codecs.iter().map(|c| c.label()).collect::<Vec<_>>().join("/");
                    let text = format!("{}（{codecs}）", e.label);
                    let checked = chosen_encoder.as_ref() == Some(&e.id);
                    AppendMenuW(sub, flags(checked), ID_ENC_AUTO + 1 + i, wide(&text).as_ptr());
                }
                // 选了但主机没用上（起不来、退回自动了）
                let title = match &chosen_encoder {
                    Some(id) if actual_encoder.as_ref().is_some_and(|a| a != id) => "编码器（测试）：没用上，已退回自动".to_string(),
                    Some(id) => match encoders.iter().find(|e| &e.id == id) {
                        Some(e) => format!("编码器（测试）：{}", e.label),
                        None => "编码器（测试）".to_string(),
                    },
                    None => "编码器（测试）".to_string(),
                };
                AppendMenuW(menu, MF_STRING | MF_POPUP, sub as usize, wide(&title).as_ptr());
            }
        }

        // 测试用：本机用哪块显卡解码
        if decoders.len() > 1 {
            let sub = CreatePopupMenu();
            if !sub.is_null() {
                let flags = |checked: bool| MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
                let default_label = format!("默认（{}）", decoders[0].adapter);
                AppendMenuW(sub, flags(decoder.is_none()), ID_DEC_AUTO, wide(&default_label).as_ptr());
                for (i, d) in decoders.iter().enumerate() {
                    AppendMenuW(sub, flags(decoder == Some(d.device)), ID_DEC_AUTO + 1 + i, wide(&d.adapter).as_ptr());
                }
                let title = match decoders.iter().find(|d| Some(d.device) == decoder) {
                    Some(d) => format!("解码显卡（测试）：{}", d.adapter),
                    None => "解码显卡（测试）".to_string(),
                };
                AppendMenuW(menu, MF_STRING | MF_POPUP, sub as usize, wide(&title).as_ptr());
            }
        }

        let res = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
            screen_pt.x,
            screen_pt.y,
            0,
            owner,
            null(),
        ) as usize;
        DestroyMenu(menu);
        res
    };

    if cmd == ID_ENC_AUTO {
        return Some(QualityChoice::Action(UiAction::SetEncoder(None)));
    }
    if let Some(e) = cmd.checked_sub(ID_ENC_AUTO + 1).and_then(|i| encoders.get(i)).filter(|_| cmd < ID_DEC_AUTO) {
        return Some(QualityChoice::Action(UiAction::SetEncoder(Some(e.id.clone()))));
    }
    if cmd == ID_DEC_AUTO {
        return Some(QualityChoice::Decoder(None));
    }
    if let Some(d) = cmd.checked_sub(ID_DEC_AUTO + 1).and_then(|i| decoders.get(i)).filter(|_| cmd < ID_DEC_AUTO + 100) {
        return Some(QualityChoice::Decoder(Some(d.device)));
    }
    let action = match cmd {
        ID_FOLLOW => Some(UiAction::SetFollowHostResolution(true)),
        ID_H_720 => Some(UiAction::ChangeProfile(ProfileChange::height(720))),
        ID_H_1080 => Some(UiAction::ChangeProfile(ProfileChange::height(1080))),
        ID_H_1440 => Some(UiAction::ChangeProfile(ProfileChange::height(1440))),
        ID_H_2160 => Some(UiAction::ChangeProfile(ProfileChange::height(2160))),
        ID_AUTO_RESOLUTION => Some(UiAction::SetAutoResolution(!auto_resolution)),
        ID_FPS_30 => Some(UiAction::ChangeProfile(ProfileChange::fps(30))),
        ID_FPS_60 => Some(UiAction::ChangeProfile(ProfileChange::fps(60))),
        ID_FPS_90 => Some(UiAction::ChangeProfile(ProfileChange::fps(90))),
        ID_FPS_120 => Some(UiAction::ChangeProfile(ProfileChange::fps(120))),
        ID_FPS_144 => Some(UiAction::ChangeProfile(ProfileChange::fps(144))),
        ID_Q_STD => Some(UiAction::ChangeProfile(ProfileChange::quality(Quality::Standard))),
        ID_Q_HIGH => Some(UiAction::ChangeProfile(ProfileChange::quality(Quality::High))),
        ID_C_H264 => Some(UiAction::SetCodec(Codec::H264)),
        ID_C_HEVC => Some(UiAction::SetCodec(Codec::Hevc)),
        ID_AUDIO_EARLIER => Some(UiAction::SetAudioOffset(audio_offset - stream_client::AUDIO_OFFSET_STEP_MS)),
        ID_AUDIO_LATER => Some(UiAction::SetAudioOffset(audio_offset + stream_client::AUDIO_OFFSET_STEP_MS)),
        ID_AUDIO_RESET => Some(UiAction::SetAudioOffset(0)),
        id if (ID_LAT_BASE..ID_LAT_BASE + LatencyMode::ALL.len()).contains(&id) => {
            Some(UiAction::SetLatencyMode(LatencyMode::ALL[id - ID_LAT_BASE]))
        }
        id if (ID_LIMIT_BASE..ID_LIMIT_BASE + BANDWIDTH_LIMITS.len()).contains(&id) => {
            Some(UiAction::SetNetworkSim(NetworkSim { limit_kbps: BANDWIDTH_LIMITS[id - ID_LIMIT_BASE].0, ..sim }))
        }
        ID_LIMIT_QUEUE => Some(UiAction::SetNetworkSim(NetworkSim { limit_queues: !sim.limit_queues, ..sim })),
        id if (ID_SIM_BASE..ID_SIM_BASE + NetworkSim::PRESETS.len()).contains(&id) => {
            Some(UiAction::SetNetworkSim(sim.with_preset(id - ID_SIM_BASE)))
        }
        id if (ID_DELAY_BASE..ID_DELAY_BASE + NetworkSim::DELAYS_MS.len()).contains(&id) => {
            Some(UiAction::SetNetworkSim(sim.with_delay(NetworkSim::DELAYS_MS[id - ID_DELAY_BASE])))
        }
        id if (ID_LOSS_BASE..ID_LOSS_BASE + NetworkSim::LOSSES_PERMILLE.len()).contains(&id) => {
            Some(UiAction::SetNetworkSim(sim.with_loss(NetworkSim::LOSSES_PERMILLE[id - ID_LOSS_BASE])))
        }
        _ => None,
    };
    action.map(QualityChoice::Action)
}

/// 画质菜单里延迟模式的说明文字。
fn latency_menu_label(mode: LatencyMode) -> &'static str {
    match mode {
        LatencyMode::LowLatency => "低延迟（局域网、打游戏）",
        LatencyMode::Balanced => "均衡（多 20–50 ms，吸收一般的抖动）",
        LatencyMode::Smooth => "流畅（多 50–150 ms，抖动大的公网、看视频）",
    }
}

/// “限制带宽（测试）”子菜单的选项：(kbps, 显示文字)，第一项是不限。
use stream_client::window::BANDWIDTH_LIMITS;
use stream_proto::netsim::{self, NetworkSim};

/// 弹出“特殊按键”原生菜单，返回要依次发送给主机的输入事件。
pub fn show_special_keys_menu(owner: HWND, screen_pt: POINT) -> Vec<InputEvent> {
    const ID_WIN: usize = 501;
    const ID_ALT_TAB: usize = 502;
    const ID_WIN_D: usize = 503;
    const ID_WIN_L: usize = 504;
    const ID_TASKMGR: usize = 505;
    const ID_ALT_F4: usize = 506;
    const ID_RELEASE: usize = 507;

    let cmd = unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return Vec::new();
        }
        AppendMenuW(menu, MF_STRING, ID_WIN, wide("Win 键").as_ptr());
        AppendMenuW(menu, MF_STRING, ID_ALT_TAB, wide("Alt + Tab（切换窗口）").as_ptr());
        AppendMenuW(menu, MF_STRING, ID_WIN_D, wide("Win + D（显示桌面）").as_ptr());
        AppendMenuW(menu, MF_STRING, ID_WIN_L, wide("Win + L（锁定屏幕）").as_ptr());
        AppendMenuW(menu, MF_STRING, ID_TASKMGR, wide("Ctrl + Shift + Esc（任务管理器）").as_ptr());
        AppendMenuW(menu, MF_STRING, ID_ALT_F4, wide("Alt + F4（关闭当前窗口）").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING, ID_RELEASE, wide("释放所有按键").as_ptr());

        let res = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN,
            screen_pt.x,
            screen_pt.y,
            0,
            owner,
            null(),
        ) as usize;
        DestroyMenu(menu);
        res
    };

    let chord = |keys: &[u16]| -> Vec<InputEvent> {
        let mut out = Vec::with_capacity(keys.len() * 2);
        for &k in keys {
            out.push(InputEvent::Key { hid: k, down: true });
        }
        for &k in keys.iter().rev() {
            out.push(InputEvent::Key { hid: k, down: false });
        }
        out
    };

    match cmd {
        ID_WIN => chord(&[0xE3]),
        ID_ALT_TAB => chord(&[0xE2, 0x2B]),
        ID_WIN_D => chord(&[0xE3, 0x07]),
        ID_WIN_L => chord(&[0xE3, 0x0F]),
        ID_TASKMGR => chord(&[0xE0, 0xE1, 0x29]),
        ID_ALT_F4 => chord(&[0xE2, 0x3D]),
        ID_RELEASE => vec![InputEvent::ReleaseAll],
        _ => Vec::new(),
    }
}

/// 将叠加窗口摆好：工具条在标题栏下方居中，状态角标在视频画面右下角、对方任务栏上方。
///
/// 尺寸按窗口 DPI 放大。`top_inset` 是自绘标题栏的高度；`video` 是视频画面在主窗口客户区里的位置，
/// 没有时按整个客户区算。`toolbar_shown` 是工具条滑出来的程度（0 收起，1 完全出来，见 [`place_toolbar`]）。
/// 只负责位置和大小，内容由调用方随后重画。
#[allow(clippy::too_many_arguments)]
pub fn sync_overlay_positions(
    main_hwnd: HWND,
    toolbar_hwnd: HWND,
    stats_hwnd: HWND,
    streaming: bool,
    toolbar_shown: f32,
    toolbar_center: f32,
    stats_mode: StatsMode,
    top_inset: i32,
    video: Option<RECT>,
) {
    unsafe {
        if main_hwnd.is_null() || IsIconic(main_hwnd) != 0 || !streaming {
            if !toolbar_hwnd.is_null() {
                ShowWindow(toolbar_hwnd, SW_HIDE);
            }
            if !stats_hwnd.is_null() {
                ShowWindow(stats_hwnd, SW_HIDE);
            }
            return;
        }
        let mut crc: RECT = std::mem::zeroed();
        if GetClientRect(main_hwnd, &mut crc) == 0 {
            return;
        }
        let scale = window_scale(main_hwnd);
        let px = |v: i32| (v as f32 * scale).round() as i32;
        let cw = (crc.right - crc.left).max(1);
        let ch = (crc.bottom - crc.top).max(1);
        let mut tl = POINT { x: 0, y: 0 };
        ClientToScreen(main_hwnd, &mut tl);

        place_toolbar(main_hwnd, toolbar_hwnd, toolbar_shown, toolbar_center, top_inset);
        if !stats_hwnd.is_null() && stats_mode == StatsMode::Hidden {
            ShowWindow(stats_hwnd, SW_HIDE);
        } else if !stats_hwnd.is_null() {
            let (sw, sh) = if stats_mode == StatsMode::Detailed {
                (px(STATS_EXPANDED_W), px(STATS_EXPANDED_H))
            } else {
                (px(STATS_COMPACT_W), px(STATS_COMPACT_H))
            };
            // 贴着视频画面（不是窗口）的右下角，再往上让出对方的任务栏：
            // 任务栏通常占对方屏幕高度的 3%–5%，这里让出 6%，通知区和时钟都露在外面。
            let v = video.unwrap_or(RECT { left: 0, top: top_inset, right: cw, bottom: ch });
            let taskbar = ((v.bottom - v.top) as f32 * 0.06).round() as i32;
            let min_y = top_inset + px(TOOLBAR_TOP_MARGIN + TOOLBAR_HEIGHT + 8);
            let sx = tl.x + (v.right - sw - px(12)).max(v.left + px(8));
            let sy = tl.y + (v.bottom - taskbar - sh - px(8)).max(min_y);
            SetWindowPos(
                stats_hwnd,
                null_mut(),
                sx,
                sy,
                sw,
                sh,
                SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
}

/// 工具条的宽度（物理像素）：窗口宽减两边留白，最宽 [`TOOLBAR_MAX_W`]。
fn toolbar_width(cw: i32, scale: f32) -> i32 {
    let px = |v: i32| (v as f32 * scale).round() as i32;
    (cw - px(32)).min(px(TOOLBAR_MAX_W)).max(px(460).min(cw - px(16)).max(px(240)))
}

/// 工具条在客户区里的左右边（物理像素）：中心对着 `center`（客户区宽度的比例，0.5 是正中），
/// 碰到窗口两边就贴边，不出界。
fn toolbar_x_range(cw: i32, scale: f32, center: f32) -> (i32, i32) {
    let tb_w = toolbar_width(cw, scale);
    let x = ((center.clamp(0.0, 1.0) * cw as f32).round() as i32 - tb_w / 2).clamp(0, (cw - tb_w).max(0));
    (x, x + tb_w)
}

/// 拖小把手时新的中心比例。`cursor_x` 是光标在客户区里的横坐标，`grab_dx` 是按下时光标相对
/// 把手中心的偏移，拖动中保持不变。存的是把手实际所在的位置（拖出窗口两边时贴边）。
pub fn handle_drag_center(cw: i32, handle_w: i32, cursor_x: i32, grab_dx: i32) -> f32 {
    let cw = cw.max(1);
    let left = handle_left(cw, handle_w, (cursor_x - grab_dx) as f32 / cw as f32);
    (left + handle_w / 2) as f32 / cw as f32
}

/// 小把手的左边（客户区物理像素）：中心对着 `center`，不出界。
pub fn handle_left(cw: i32, handle_w: i32, center: f32) -> i32 {
    ((center.clamp(0.0, 1.0) * cw as f32).round() as i32 - handle_w / 2).clamp(0, (cw - handle_w).max(0))
}

/// 摆小把手：贴着标题栏下沿（全屏时是屏幕顶边），水平中心在 `center`。`visible` 为假时藏起来。
/// 返回窗口的物理像素大小（调用方据此重画）。
pub fn place_handle(main_hwnd: HWND, handle_hwnd: HWND, center: f32, top_inset: i32, visible: bool) -> Option<(i32, i32)> {
    unsafe {
        if handle_hwnd.is_null() {
            return None;
        }
        if main_hwnd.is_null() || !visible || IsIconic(main_hwnd) != 0 {
            ShowWindow(handle_hwnd, SW_HIDE);
            return None;
        }
        let mut crc: RECT = std::mem::zeroed();
        if GetClientRect(main_hwnd, &mut crc) == 0 {
            return None;
        }
        let scale = window_scale(main_hwnd);
        let px = |v: i32| (v as f32 * scale).round() as i32;
        let (hw, hh) = (px(HANDLE_W), px(HANDLE_H));
        let mut tl = POINT { x: 0, y: 0 };
        ClientToScreen(main_hwnd, &mut tl);
        let x = tl.x + handle_left(crc.right - crc.left, hw, center);
        SetWindowPos(
            handle_hwnd,
            null_mut(),
            x,
            tl.y + top_inset,
            hw,
            hh,
            SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        Some((hw, hh))
    }
}

/// 摆工具条：`shown` 是滑出来的程度，0 收起（隐藏窗口），1 完全出来。
///
/// 像 macOS 程序坞那样从顶边滑进来：窗口往上错开 `(1 - shown)` 个自身高度，
/// 露出到标题栏（全屏时是屏幕顶边）上面的部分用窗口区域裁掉，看起来是从边上钻出来的；
/// 同时整体透明度从 35% 渐到 100%。缓动由调用方算好（见 client 里的 `ToolbarAnim`）。
pub fn place_toolbar(main_hwnd: HWND, toolbar_hwnd: HWND, shown: f32, center: f32, top_inset: i32) {
    unsafe {
        if toolbar_hwnd.is_null() {
            return;
        }
        if main_hwnd.is_null() || shown <= 0.0 {
            ShowWindow(toolbar_hwnd, SW_HIDE);
            return;
        }
        let mut crc: RECT = std::mem::zeroed();
        if GetClientRect(main_hwnd, &mut crc) == 0 {
            return;
        }
        let scale = window_scale(main_hwnd);
        let px = |v: i32| (v as f32 * scale).round() as i32;
        let cw = (crc.right - crc.left).max(1);
        let mut tl = POINT { x: 0, y: 0 };
        ClientToScreen(main_hwnd, &mut tl);
        let (tb_x, tb_x1) = toolbar_x_range(cw, scale, center);
        let tb_w = tb_x1 - tb_x;
        let tb_h = px(TOOLBAR_HEIGHT);
        let shown = shown.min(1.0);
        let travel = px(TOOLBAR_TOP_MARGIN + TOOLBAR_HEIGHT);
        let offset = ((1.0 - shown) * travel as f32).round() as i32;
        let y = tl.y + top_inset + px(TOOLBAR_TOP_MARGIN) - offset;
        // 只改位置和大小，不动 Z 序：叠加窗口归会话窗口所有，本来就一直在它上面。
        // 用 HWND_TOP 会把整组窗口（连同会话窗口）提到最前面。状态角标每秒刷新一次都会走到这里，
        // 程序以管理员权限运行时系统不拦，会话窗口就不断弹到别的窗口前面。
        SetWindowPos(
            toolbar_hwnd,
            null_mut(),
            tl.x + tb_x,
            y,
            tb_w,
            tb_h,
            SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        // 完全出来时不设窗口区域：区域裁出来的圆角没有抗锯齿；圆角外面的像素本来就是全透明的。
        // 滑动中只在顶上横着裁一刀（直边，不涉及圆角）
        let hidden_rows = (tl.y + top_inset - y).clamp(0, tb_h);
        if hidden_rows > 0 {
            let region = CreateRectRgn(0, hidden_rows, tb_w, tb_h);
            if !region.is_null() && SetWindowRgn(toolbar_hwnd, region, 0) == 0 {
                DeleteObject(region);
            }
        } else {
            SetWindowRgn(toolbar_hwnd, null_mut(), 0);
        }
        crate::layered::set_opacity(toolbar_hwnd, toolbar_opacity(shown));
    }
}

/// 工具条滑出来 `shown` 时整体的不透明度：从 35% 渐到 100%。
pub fn toolbar_opacity(shown: f32) -> u8 {
    (255.0 * (0.35 + 0.65 * shown.clamp(0.0, 1.0))).round() as u8
}

/// 检查鼠标当前是否在会话窗口顶边触发带内。
///
/// 工具条收着时只认顶边中间三分之一：鼠标沿着顶边划过去（比如去点别的窗口、拖标题栏）不会弹出来。
/// 出来之后整条工具条（左右再放宽一点）都算，方便点两头的按钮。`center` 是工具条的水平位置（见 [`place_toolbar`]）。
pub fn cursor_in_top_trigger(main_hwnd: HWND, currently_visible: bool, center: f32) -> bool {
    unsafe {
        if main_hwnd.is_null() || IsIconic(main_hwnd) != 0 {
            return false;
        }
        let mut pt: POINT = std::mem::zeroed();
        if GetCursorPos(&mut pt) == 0 {
            return false;
        }
        let mut tl = POINT { x: 0, y: 0 };
        ClientToScreen(main_hwnd, &mut tl);
        let mut crc: RECT = std::mem::zeroed();
        if GetClientRect(main_hwnd, &mut crc) == 0 {
            return false;
        }
        let rx = pt.x - tl.x;
        // 从自绘标题栏下沿算起：鼠标停在标题栏上（比如要拖窗口）不弹工具条
        let ry = pt.y - tl.y - caption_height(main_hwnd);
        let scale = window_scale(main_hwnd);
        let zone_h = (if currently_visible { TOOLBAR_TOP_MARGIN + TOOLBAR_HEIGHT + 18 } else { 18 } as f32
            * scale)
            .round() as i32;
        let cw = crc.right - crc.left;
        let (x0, x1) = if currently_visible {
            let (l, r) = toolbar_x_range(cw, scale, center);
            let pad = (16.0 * scale).round() as i32;
            (l - pad, r + pad)
        } else {
            (cw / 3, cw * 2 / 3)
        };
        // 多个会话窗口重叠时，只让鼠标实际指向的窗口（含它的视频子窗口和浮层）响应。
        rx >= x0.max(0) && rx <= x1.min(cw) && ry >= 0 && ry <= zone_h
            && GetAncestor(WindowFromPoint(pt), GA_ROOTOWNER) == main_hwnd
    }
}

/// 鼠标在触发带里停这么久工具条才出来：一扫而过不弹。
const TOOLBAR_DWELL: Duration = Duration::from_millis(150);

/// 保持工具条可见状态更新逻辑清晰。
///
/// `handle_mode`（只显示小把手）时鼠标停在顶边不会弹出来，只有点了把手（调用方直接把它设成可见）才出来；
/// 出来以后和平时一样，鼠标离开工具条一会儿就收回去。
#[allow(clippy::too_many_arguments)]
pub fn update_toolbar_auto_visibility(
    main_hwnd: HWND,
    pinned: bool,
    menu_open: bool,
    handle_mode: bool,
    center: f32,
    peek_until: &mut Option<Instant>,
    leave_since: &mut Option<Instant>,
    enter_since: &mut Option<Instant>,
    currently_visible: bool,
) -> bool {
    if pinned || menu_open {
        *leave_since = None;
        return true;
    }
    if let Some(until) = *peek_until {
        if Instant::now() < until {
            return true;
        }
        *peek_until = None;
    }
    if handle_mode && !currently_visible {
        *leave_since = None;
        *enter_since = None;
        return false;
    }
    if cursor_in_top_trigger(main_hwnd, currently_visible, center) {
        *leave_since = None;
        if currently_visible {
            return true;
        }
        let since = enter_since.get_or_insert_with(Instant::now);
        since.elapsed() >= TOOLBAR_DWELL
    } else if currently_visible {
        *enter_since = None;
        let since = leave_since.get_or_insert_with(Instant::now);
        since.elapsed().as_millis() < 450
    } else {
        *leave_since = None;
        *enter_since = None;
        false
    }
}

#[cfg(test)]
mod gdi_tests {
    use super::*;
    use windows_sys::Win32::{
        Graphics::Gdi::{GetCurrentObject, OBJ_FONT},
        System::Threading::{GR_GDIOBJECTS, GetCurrentProcess, GetGuiResources},
    };

    fn gdi_count() -> u32 {
        unsafe { GetGuiResources(GetCurrentProcess(), GR_GDIOBJECTS) }
    }

    #[test]
    fn painting_overlays_does_not_leak_fonts() {
        const ROUNDS: u32 = 200;
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        assert!(!dc.is_null());
        let rc = RECT { left: 0, top: 0, right: 640, bottom: 48 };
        let info = ToolbarDrawInfo {
            device_name: "test-device",
            hud: None,
            control: true,
            audio_enabled: true,
            fullscreen: false,
            pinned: false,
            hover: None,
            toast: None,
            suggest: None,
            file_transfer: true,
        };
        let suggest = ToolbarDrawInfo { suggest: Some("1080p"), ..info };
        let toast = ToolbarDrawInfo { toast: Some("已复制连接错误详情"), ..info };
        let stage = SessionStage::Ended { reason: "bye".into() };
        // 先各画一次，让系统里按需创建的东西（字体缓存等）先建好
        paint_toolbar(dc, rc, &info);
        paint_toolbar(dc, rc, &suggest);
        paint_toolbar(dc, rc, &toast);
        paint_stats_badge(dc, rc, None, StatsMode::Detailed);
        paint_stage_screen(dc, RECT { left: 0, top: 0, right: 320, bottom: 240 }, 1.0, "dev", &stage, None, false);
        let before = gdi_count();
        let original = unsafe { GetCurrentObject(dc, OBJ_FONT as u32) };
        for _ in 0..ROUNDS {
            paint_toolbar(dc, rc, &info);
            paint_toolbar(dc, rc, &suggest);
            paint_toolbar(dc, rc, &toast);
            paint_stats_badge(dc, rc, None, StatsMode::Detailed);
            paint_stage_screen(dc, RECT { left: 0, top: 0, right: 320, bottom: 240 }, 1.0, "dev", &stage, None, false);
            // 画完 DC 里还是原来的字体：自己建的字体没有在仍被选着时删掉
            assert_eq!(unsafe { GetCurrentObject(dc, OBJ_FONT as u32) }, original);
        }
        let after = gdi_count();
        unsafe { DeleteDC(dc) };
        // 留一点余量给并行跑的其他测试
        assert!(after < before + ROUNDS / 4, "GDI objects grew from {before} to {after}");
    }

    #[test]
    fn file_transfer_button_fits_every_width_and_takes_no_room_when_hidden() {
        let dc = unsafe { CreateCompatibleDC(null_mut()) };
        assert!(!dc.is_null());
        let hud = HudSnapshot {
            capture_ms: None,
            encode_ms: None,
            rtt_ms: None,
            decode_ms: None,
            capture_to_decode_ms: None,
            decode_to_present_ms: None,
            show_present_row: false,
            rx_mbps: 0.0,
            fps: 60.0,
            net_loss_pct: None,
            final_loss_pct: None,
            rtt_history: Vec::new(),
            profile_label: "1080p60".into(),
            active_profile: VideoProfile::default(),
            monitors: (0..4)
                .map(|index| stream_proto::MonitorInfo {
                    index,
                    name: format!("屏 {}", index + 1),
                    width: 1920,
                    height: 1080,
                    is_primary: index == 0,
                })
                .collect(),
            active_monitor: 0,
            route_kind: RouteKind::Lan,
            audio_enabled: true,
            available_codecs: Vec::new(),
            host_max_fps: 60,
            elapsed_secs: 1,
            follow_host_resolution: false,
            auto_resolution: true,
            encoder_kbps: None,
            network_sim: Default::default(),
            host_encoders: Vec::new(),
            chosen_encoder: None,
            host_encoder: None,
            bandwidth_limited: false,
            latency_mode: LatencyMode::LowLatency,
            playout_ms: None,
            audio_offset_ms: 0,
        };
        let paint = |w: i32, file_transfer: bool, toast: Option<&str>, suggest: Option<&str>| {
            let info = ToolbarDrawInfo {
                device_name: "很长的设备名字书房电脑",
                hud: Some(&hud),
                control: true,
                audio_enabled: true,
                fullscreen: true,
                pinned: true,
                hover: None,
                toast,
                suggest,
                file_transfer,
            };
            paint_toolbar(dc, RECT { left: 0, top: 0, right: w, bottom: TOOLBAR_HEIGHT }, &info)
        };
        let find = |hits: &[HitRect<ToolbarItemKind>], kind| hits.iter().find(|h| h.kind == kind).map(|h| h.rect);
        for w in 240..=TOOLBAR_MAX_W {
            for (toast, suggest) in [(None, None), (Some("已复制连接错误详情"), None), (None, Some("1080p"))] {
                let shown = paint(w, true, toast, suggest);
                for (i, a) in shown.iter().enumerate() {
                    // 屏幕切换按钮在极窄时本来就会超出右边，这里不管它
                    if !matches!(a.kind, ToolbarItemKind::Monitor(_)) {
                        assert!(a.rect.left >= 0 && a.rect.right <= w, "{w}: {:?} 出界", a.kind);
                    }
                    for b in &shown[i + 1..] {
                        assert!(
                            a.rect.right <= b.rect.left || b.rect.right <= a.rect.left,
                            "{w}: {:?} 和 {:?} 重叠",
                            a.kind,
                            b.kind
                        );
                    }
                }
                let hidden = paint(w, false, toast, suggest);
                assert!(find(&hidden, ToolbarItemKind::FileTransfer).is_none());
            }
        }
        // 最宽时全部按钮都在，按钮中心点得中它
        let shown = paint(TOOLBAR_MAX_W, true, None, None);
        let button = find(&shown, ToolbarItemKind::FileTransfer).expect("最宽时应该显示");
        let (x, y) = ((button.left + button.right) / 2, (button.top + button.bottom) / 2);
        let hit: Vec<_> = shown.iter().filter(|h| pt_in_rect(&h.rect, x, y)).map(|h| h.kind).collect();
        assert_eq!(hit, [ToolbarItemKind::FileTransfer]);
        assert!(find(&shown, ToolbarItemKind::Control).is_some());
        // 不显示时其他按钮和原来一样靠右排
        let hidden = paint(TOOLBAR_MAX_W, false, None, None);
        let (a, b) = (find(&shown, ToolbarItemKind::Control), find(&hidden, ToolbarItemKind::Control));
        assert_eq!(a.map(|r| (r.left, r.right)), b.map(|r| (r.left, r.right)));
        unsafe { DeleteDC(dc) };
    }
}

#[test]
fn handle_position_stays_inside_client_area() {
    assert_eq!(handle_left(1000, 80, 0.5), 460);
    assert_eq!(handle_left(1000, 80, -0.1), 0);
    assert_eq!(handle_left(1000, 80, 1.5), 920);
    assert_eq!(handle_left(32, 80, 0.5), 0);
}

#[test]
fn dragging_the_handle_keeps_the_grab_point_under_the_cursor() {
    // 1000px 宽、把手 40px，中心在 500，按在中心右边 10px 处
    let (cw, hw, grab_dx) = (1000, 40, 10);
    let center = |cursor_x| handle_drag_center(cw, hw, cursor_x, grab_dx);
    assert_eq!(center(510), 0.5, "刚按下还没动，把手不能跳");
    assert_eq!(center(520), 0.51, "右拖 10px，中心也只右移 10px");
    let left = handle_left(cw, hw, center(520));
    assert_eq!(left + hw / 2 + grab_dx, 520, "光标始终在按下时的那个点上");
    assert_eq!(center(5), hw as f32 / 2.0 / cw as f32, "拖出左边时贴边");
    assert_eq!(center(5000), (cw - hw / 2) as f32 / cw as f32, "拖出右边时贴边");
}
