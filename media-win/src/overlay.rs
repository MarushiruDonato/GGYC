//! Windows 会话窗口的原生叠加界面：连接进度 / 失败诊断页、居中悬浮磨玻璃风格胶囊工具条与右下角状态角标。
//!
//! 顶部工具条和右下角角标作为会话窗口的 owned `WS_POPUP | WS_EX_LAYERED | WS_EX_NOACTIVATE`
//! 顶层浮窗运行，浮在 D3D12 / D3D11 视频子窗口之上，不干扰硬件解码与零额外上屏延迟。

use std::{
    ptr::{null, null_mut},
    sync::atomic::Ordering,
    time::Instant,
};

use stream_client::{HudSnapshot, RouteKind, UiAction, hud::build_hud_rows};
use stream_proto::{Codec, InputEvent, Quality, VideoProfile};
use windows_sys::Win32::{
    Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, POINT, RECT},
    Graphics::Gdi::{
        BitBlt, CLEARTYPE_QUALITY, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC,
        CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush, DT_CENTER, DT_END_ELLIPSIS,
        DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK, DeleteDC,
        DeleteObject, DrawTextW, FillRect, HDC, LineTo, MoveToEx, PS_SOLID, RoundRect,
        SRCCOPY, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
    },
    System::{
        DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData},
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
    },
    UI::WindowsAndMessaging::*,
};

const CF_UNICODETEXT: u32 = 13;

/// 连接进度的四个阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectStep {
    Contacting = 0,
    Exchanging = 1,
    Punching = 2,
    StartingStream = 3,
}

impl ConnectStep {
    pub const ALL: [(ConnectStep, &'static str); 4] = [
        (ConnectStep::Contacting, "1. 联系对方"),
        (ConnectStep::Exchanging, "2. 交换地址"),
        (ConnectStep::Punching, "3. 打洞直连"),
        (ConnectStep::StartingStream, "4. 建立画面"),
    ];
}

/// 会话窗口当前所处的界面状态。
#[derive(Debug, Clone)]
pub enum SessionStage {
    Connecting {
        step: ConnectStep,
        round: Option<(u32, u32)>,
        detail: String,
    },
    Streaming,
    Reconnecting {
        round: u32,
        max: u32,
        detail: String,
    },
    Failed {
        reason: String,
        diagnostics: String,
    },
}

/// 会话窗口发回给主窗口 / 后台控制任务的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionWindowEvent {
    CancelOrClose,
    Retry,
    OpenDiagnostics,
}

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
    FileTransfer,
    Fullscreen,
    Pin,
    Disconnect,
}

#[derive(Clone)]
pub struct HitRect<T> {
    pub rect: RECT,
    pub kind: T,
}

pub const TOOLBAR_HEIGHT: i32 = 44;
pub const TOOLBAR_TOP_MARGIN: i32 = 12;
pub const STATS_COMPACT_W: i32 = 256;
pub const STATS_COMPACT_H: i32 = 54;
pub const STATS_EXPANDED_W: i32 = 280;
pub const STATS_EXPANDED_H: i32 = 304;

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

fn make_font(height: i32, weight: i32) -> windows_sys::Win32::Graphics::Gdi::HFONT {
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
        let pen = CreatePen(PS_SOLID as i32, 1, border);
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
pub fn paint_stage_screen(
    hdc: HDC,
    rc: RECT,
    device_name: &str,
    stage: &SessionStage,
    hover_btn: Option<MainButtonKind>,
    copied_notice: bool,
) -> Vec<HitRect<MainButtonKind>> {
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);
    let mut hits = Vec::new();

    unsafe {
        let mem_dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem_dc, bmp);
        SetBkMode(mem_dc, TRANSPARENT as i32);

        // 柔和浅灰蓝画布底色
        let bg = CreateSolidBrush(rgb(241, 245, 250));
        let full = RECT { left: 0, top: 0, right: w, bottom: h };
        FillRect(mem_dc, &full, bg);
        DeleteObject(bg);

        let f_title = make_font(22, 600);
        let f_sub = make_font(13, 400);
        let f_body = make_font(12, 400);
        let f_btn = make_font(13, 600);
        let f_mono = make_font(12, 400);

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
                        let pen = CreatePen(PS_SOLID as i32, 2, line_col);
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
            SessionStage::Reconnecting { round, max, detail } => {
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
                    "连接中断，正在重连…",
                    RECT { left: left + 24, top: top + 28, right: card.right - 24, bottom: top + 58 },
                    rgb(180, 83, 9),
                    DT_CENTER | DT_SINGLELINE,
                );
                SelectObject(mem_dc, f_sub);
                draw_text_in(
                    mem_dc,
                    &format!("{device_name} · 第 {round} / {max} 次"),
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
            SessionStage::Streaming => {}
        }

        DeleteObject(f_title);
        DeleteObject(f_sub);
        DeleteObject(f_body);
        DeleteObject(f_btn);
        DeleteObject(f_mono);

        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
    }
    hits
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
}

/// 双缓冲绘制乳白浅色磨玻璃风格顶部居中胶囊工具条（glass_06_session_hud），返回命中矩形。
pub fn paint_toolbar(hdc: HDC, rc: RECT, info: &ToolbarDrawInfo<'_>) -> Vec<HitRect<ToolbarItemKind>> {
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);
    let mut hits = Vec::new();

    unsafe {
        let mem_dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem_dc, bmp);
        SetBkMode(mem_dc, TRANSPARENT as i32);

        // 乳白柔和磨玻璃风格胶囊底板 + 细浅边框
        let full = RECT { left: 0, top: 0, right: w, bottom: h };
        let bg_fill = CreateSolidBrush(rgb(248, 250, 253));
        FillRect(mem_dc, &full, bg_fill);
        DeleteObject(bg_fill);
        fill_round_rect(
            mem_dc,
            RECT { left: 0, top: 0, right: w - 1, bottom: h - 1 },
            h,
            rgb(248, 250, 253),
            rgb(218, 226, 238),
        );

        let f_name = make_font(13, 600);
        let f_item = make_font(12, 500);

        // 左侧：线路圆点 + 设备名
        let route = info.hud.map_or(RouteKind::Lan, |h| h.route_kind);
        draw_dot(mem_dc, 20, h / 2, 5, route_color(route));
        SelectObject(mem_dc, f_name);
        let name_w = (info.device_name.chars().count() as i32 * 10).clamp(64, 148);
        draw_text_in(
            mem_dc,
            info.device_name,
            RECT { left: 32, top: 0, right: 32 + name_w, bottom: h },
            rgb(24, 24, 27),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        let mut lx = 32 + name_w + 10;

        // 细竖分割线
        let div_pen = CreatePen(PS_SOLID as i32, 1, rgb(226, 232, 240));
        let op = SelectObject(mem_dc, div_pen);
        MoveToEx(mem_dc, lx, 12, null_mut());
        LineTo(mem_dc, lx, h - 12);
        SelectObject(mem_dc, op);
        DeleteObject(div_pen);
        lx += 12;

        // 屏幕切换胶囊（屏 1 / 屏 2）
        SelectObject(mem_dc, f_item);
        if let Some(hud) = info.hud {
            let monitors = &hud.monitors;
            let active_idx = if hud.active_monitor < 0 {
                monitors.iter().find(|m| m.is_primary).map_or(0, |m| m.index as i32)
            } else {
                hud.active_monitor
            };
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
                    (rgb(241, 245, 249), rgb(241, 245, 249), rgb(82, 82, 91))
                };
                fill_round_rect(mem_dc, brc, h - 16, fill, border);
                draw_text_in(mem_dc, &label, brc, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
                hits.push(HitRect { rect: brc, kind: ToolbarItemKind::Monitor(idx) });
                lx += bw + 6;
            }
        }

        // 中间可选提示
        if let Some(toast) = info.toast {
            draw_text_in(
                mem_dc,
                toast,
                RECT { left: lx + 8, top: 0, right: (w - 490).max(lx + 100), bottom: h },
                rgb(180, 83, 9),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }

        // 右侧胶囊操作组（从右往左排）
        let right_items: [(ToolbarItemKind, &str, i32, u8); 7] = [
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
            (ToolbarItemKind::Quality, "画质 ▾", 62, 4),
            (
                ToolbarItemKind::Control,
                if info.control { "控制中" } else { "仅观看" },
                66,
                if info.control { 1 } else { 2 },
            ),
        ];

        let mut rx = w - 12;
        for (kind, label, bw, style) in right_items {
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
            fill_round_rect(mem_dc, brc, pill_r, fill, border);
            draw_text_in(mem_dc, label, brc, fg, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
            hits.push(HitRect { rect: brc, kind });
            rx -= bw + 6;
        }

        DeleteObject(f_name);
        DeleteObject(f_item);

        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
    }
    hits
}

/// 双缓冲绘制乳白浅色磨玻璃风格右下角状态角标（glass_06_session_hud）。
pub fn paint_stats_badge(hdc: HDC, rc: RECT, hud: Option<&HudSnapshot>, expanded: bool) {
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    unsafe {
        let mem_dc = CreateCompatibleDC(hdc);
        let bmp = CreateCompatibleBitmap(hdc, w, h);
        let old_bmp = SelectObject(mem_dc, bmp);
        SetBkMode(mem_dc, TRANSPARENT as i32);

        let full = RECT { left: 0, top: 0, right: w, bottom: h };
        let bg = CreateSolidBrush(rgb(248, 250, 253));
        FillRect(mem_dc, &full, bg);
        DeleteObject(bg);
        fill_round_rect(
            mem_dc,
            RECT { left: 0, top: 0, right: w - 1, bottom: h - 1 },
            24,
            rgb(248, 250, 253),
            rgb(218, 226, 238),
        );

        let f_bold = make_font(13, 600);
        let f_small = make_font(12, 400);
        let f_tiny = make_font(11, 500);

        let Some(hud) = hud else {
            SelectObject(mem_dc, f_small);
            draw_text_in(
                mem_dc,
                "等待统计数据…",
                full,
                rgb(113, 113, 122),
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            DeleteObject(f_bold);
            DeleteObject(f_small);
            DeleteObject(f_tiny);
            BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
            SelectObject(mem_dc, old_bmp);
            DeleteObject(bmp);
            DeleteDC(mem_dc);
            return;
        };

        let r_col = route_color(hud.route_kind);
        let ms = |v: Option<f64>| v.map_or("—".to_string(), |m| format!("{m:.1} ms"));
        let loss = hud.net_loss_pct.map_or("0.0%".to_string(), |p| format!("{p:.1}%"));

        if !expanded {
            draw_dot(mem_dc, 16, 17, 4, r_col);
            SelectObject(mem_dc, f_bold);
            let line1 = format!(
                "{}  {}  {:.0} fps",
                hud.route_kind.label(),
                ms(hud.rtt_ms),
                hud.fps
            );
            draw_text_in(
                mem_dc,
                &line1,
                RECT { left: 28, top: 7, right: w - 12, bottom: 27 },
                rgb(24, 24, 27),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            SelectObject(mem_dc, f_tiny);
            let line2 = format!(
                "{:.1} Mbps · 丢包 {} · {} {}",
                hud.rx_mbps,
                loss,
                hud.active_profile.resolution_label(),
                hud.active_profile.codec.label(),
            );
            draw_text_in(
                mem_dc,
                &line2,
                RECT { left: 14, top: 28, right: w - 12, bottom: 48 },
                rgb(100, 116, 139),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        } else {
            draw_dot(mem_dc, 18, 20, 4, r_col);
            SelectObject(mem_dc, f_bold);
            draw_text_in(
                mem_dc,
                hud.route_kind.label(),
                RECT { left: 28, top: 10, right: w - 76, bottom: 30 },
                rgb(24, 24, 27),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(mem_dc, f_small);
            let mins = hud.elapsed_secs / 60;
            let secs = hud.elapsed_secs % 60;
            draw_text_in(
                mem_dc,
                &format!("{:02}:{:02} ⌃", mins, secs),
                RECT { left: w - 76, top: 10, right: w - 14, bottom: 30 },
                rgb(100, 116, 139),
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
            );

            // 钴蓝档位与带宽副标题
            SelectObject(mem_dc, f_tiny);
            draw_text_in(
                mem_dc,
                &format!(
                    "{} · {:.0} fps · {} · {:.1} Mbps",
                    hud.active_profile.resolution_label(),
                    hud.fps,
                    hud.active_profile.codec.label(),
                    hud.rx_mbps,
                ),
                RECT { left: 14, top: 32, right: w - 14, bottom: 50 },
                rgb(37, 99, 235),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            // 分阶段延迟/丢包行
            let rows = build_hud_rows(hud);
            let mut y = 56;
            SelectObject(mem_dc, f_small);
            for row in rows {
                draw_text_in(
                    mem_dc,
                    &row.label,
                    RECT { left: 14, top: y, right: w / 2 + 16, bottom: y + 18 },
                    rgb(100, 116, 139),
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                draw_text_in(
                    mem_dc,
                    &row.value,
                    RECT { left: w / 2, top: y, right: w - 14, bottom: y + 18 },
                    rgb(24, 24, 27),
                    DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
                );
                y += 19;
            }

            // 底部柔和浅冰蓝 30s RTT 趋势折线槽
            let g_left = 14;
            let g_right = w - 14;
            let g_top = (h - 62).max(y + 8);
            let g_bottom = h - 14;
            let g_rc = RECT { left: g_left, top: g_top, right: g_right, bottom: g_bottom };
            fill_round_rect(mem_dc, g_rc, 12, rgb(239, 244, 252), rgb(226, 234, 246));

            SelectObject(mem_dc, f_tiny);
            draw_text_in(
                mem_dc,
                "30s RTT 趋势",
                RECT { left: g_left + 8, top: g_top + 4, right: g_right - 8, bottom: g_top + 20 },
                rgb(100, 116, 139),
                DT_LEFT | DT_SINGLELINE,
            );

            let plot_top = g_top + 20;
            let plot_bottom = g_bottom - 6;
            let peak = hud
                .rtt_history
                .iter()
                .filter_map(|(_, r)| *r)
                .fold(0.0f32, f32::max);
            let ceiling = (2.0f32).powf(peak.max(1.0).log2().ceil()).max(5.0);
            let line_pen = CreatePen(PS_SOLID as i32, 2, rgb(37, 99, 235));
            let op = SelectObject(mem_dc, line_pen);
            let mut prev: Option<(i32, i32, f32)> = None;
            for &(age_s, rtt_opt) in &hud.rtt_history {
                let Some(val) = rtt_opt else {
                    prev = None;
                    continue;
                };
                let tn = 1.0 - (age_s / 30.0).clamp(0.0, 1.0);
                let x = g_left + 8 + (tn * (g_right - g_left - 16) as f32).round() as i32;
                let yn = (val / ceiling).clamp(0.0, 1.0);
                let py = plot_bottom - (yn * (plot_bottom - plot_top).max(4) as f32).round() as i32;
                if let Some((px, ppy, prev_age)) = prev
                    && (prev_age - age_s).abs() <= 0.85
                {
                    MoveToEx(mem_dc, px, ppy, null_mut());
                    LineTo(mem_dc, x, py);
                }
                prev = Some((x, py, age_s));
            }
            SelectObject(mem_dc, op);
            DeleteObject(line_pen);
        }

        DeleteObject(f_bold);
        DeleteObject(f_small);
        DeleteObject(f_tiny);

        BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
        SelectObject(mem_dc, old_bmp);
        DeleteObject(bmp);
        DeleteDC(mem_dc);
    }
}

/// 弹出“画质”原生菜单并把用户选择转换为 `UiAction`。
pub fn show_quality_menu(owner: HWND, screen_pt: POINT, hud: Option<&HudSnapshot>) -> Option<UiAction> {
    let profile = hud.map_or_else(VideoProfile::default, |h| h.active_profile);
    let follow = hud.is_some_and(|h| h.follow_host_resolution);
    let codecs = hud.map_or_else(|| vec![Codec::H264, Codec::Hevc], |h| h.available_codecs.clone());

    const ID_FOLLOW: usize = 100;
    const ID_H_720: usize = 101;
    const ID_H_1080: usize = 102;
    const ID_H_1440: usize = 103;
    const ID_H_2160: usize = 104;
    const ID_FPS_30: usize = 201;
    const ID_FPS_60: usize = 202;
    const ID_FPS_90: usize = 203;
    const ID_Q_STD: usize = 301;
    const ID_Q_HIGH: usize = 302;
    const ID_C_H264: usize = 401;
    const ID_C_HEVC: usize = 402;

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

        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(menu, MF_STRING | MF_DISABLED | MF_GRAYED, 0, wide("帧率").as_ptr());
        add(ID_FPS_30, "30 fps", profile.fps == 30);
        add(ID_FPS_60, "60 fps", profile.fps == 60);
        add(ID_FPS_90, "90 fps", profile.fps == 90);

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
        ID_FOLLOW => Some(UiAction::SetFollowHostResolution(true)),
        ID_H_720 => Some(UiAction::SetProfile(VideoProfile { height: 720, ..profile })),
        ID_H_1080 => Some(UiAction::SetProfile(VideoProfile { height: 1080, ..profile })),
        ID_H_1440 => Some(UiAction::SetProfile(VideoProfile { height: 1440, ..profile })),
        ID_H_2160 => Some(UiAction::SetProfile(VideoProfile { height: 2160, ..profile })),
        ID_FPS_30 => Some(UiAction::SetProfile(VideoProfile { fps: 30, ..profile })),
        ID_FPS_60 => Some(UiAction::SetProfile(VideoProfile { fps: 60, ..profile })),
        ID_FPS_90 => Some(UiAction::SetProfile(VideoProfile { fps: 90, ..profile })),
        ID_Q_STD => Some(UiAction::SetProfile(VideoProfile { quality: Quality::Standard, ..profile })),
        ID_Q_HIGH => Some(UiAction::SetProfile(VideoProfile { quality: Quality::High, ..profile })),
        ID_C_H264 => Some(UiAction::SetCodec(Codec::H264)),
        ID_C_HEVC => Some(UiAction::SetCodec(Codec::Hevc)),
        _ => None,
    }
}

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

/// 将叠加窗口对齐到会话窗口顶部居中（圆角悬浮胶囊）和右下角（圆角状态角标）。
pub fn sync_overlay_positions(
    main_hwnd: HWND,
    toolbar_hwnd: HWND,
    stats_hwnd: HWND,
    streaming: bool,
    toolbar_visible: bool,
    stats_expanded: bool,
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
        let cw = (crc.right - crc.left).max(1);
        let ch = (crc.bottom - crc.top).max(1);
        let mut tl = POINT { x: 0, y: 0 };
        ClientToScreen(main_hwnd, &mut tl);

        if !toolbar_hwnd.is_null() {
            if toolbar_visible {
                let tb_w = (cw - 32).min(860).max(460.min(cw - 16).max(240));
                let tb_x = tl.x + (cw - tb_w) / 2;
                let tb_y = tl.y + TOOLBAR_TOP_MARGIN;
                SetWindowPos(
                    toolbar_hwnd,
                    HWND_TOP,
                    tb_x,
                    tb_y,
                    tb_w,
                    TOOLBAR_HEIGHT,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                let rgn = CreateRoundRectRgn(0, 0, tb_w + 1, TOOLBAR_HEIGHT + 1, TOOLBAR_HEIGHT, TOOLBAR_HEIGHT);
                if !rgn.is_null() {
                    SetWindowRgn(toolbar_hwnd, rgn, 1);
                }
            } else {
                ShowWindow(toolbar_hwnd, SW_HIDE);
            }
        }
        if !stats_hwnd.is_null() {
            let (sw, sh) = if stats_expanded {
                (STATS_EXPANDED_W, STATS_EXPANDED_H)
            } else {
                (STATS_COMPACT_W, STATS_COMPACT_H)
            };
            let sx = tl.x + (cw - sw - 16).max(8);
            let sy = tl.y + (ch - sh - 16).max(TOOLBAR_TOP_MARGIN + TOOLBAR_HEIGHT + 8);
            SetWindowPos(
                stats_hwnd,
                HWND_TOP,
                sx,
                sy,
                sw,
                sh,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let rgn = CreateRoundRectRgn(0, 0, sw + 1, sh + 1, 24, 24);
            if !rgn.is_null() {
                SetWindowRgn(stats_hwnd, rgn, 1);
            }
        }
    }
}

/// 检查鼠标当前是否在会话窗口顶边触发带内。
pub fn cursor_in_top_trigger(main_hwnd: HWND, currently_visible: bool) -> bool {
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
        let ry = pt.y - tl.y;
        let zone_h = if currently_visible {
            TOOLBAR_TOP_MARGIN + TOOLBAR_HEIGHT + 18
        } else {
            18
        };
        rx >= 0 && rx <= (crc.right - crc.left) && ry >= 0 && ry <= zone_h
    }
}

/// 保持工具条可见状态更新逻辑清晰。
pub fn update_toolbar_auto_visibility(
    main_hwnd: HWND,
    pinned: bool,
    menu_open: bool,
    peek_until: &mut Option<Instant>,
    leave_since: &mut Option<Instant>,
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
    if cursor_in_top_trigger(main_hwnd, currently_visible) {
        *leave_since = None;
        true
    } else if currently_visible {
        let since = leave_since.get_or_insert_with(Instant::now);
        since.elapsed().as_millis() < 450
    } else {
        *leave_since = None;
        false
    }
}

#[allow(dead_code)]
pub fn _check_ordering(_: Ordering) {}
