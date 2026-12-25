//! 统计面板格式化与纯 Rust BGRA 预乘软件渲染（供非 CoreGraphics 环境或测试使用）。

use crate::{HudRow, HudSnapshot};

pub const HUD_WIDTH: usize = 276;
pub const HUD_BASE_HEIGHT: usize = 272;

pub fn format_ms(v: Option<f64>) -> String {
    match v {
        Some(ms) => format!("{ms:.1} ms"),
        None => "—".to_string(),
    }
}

pub fn format_loss(v: Option<f64>) -> String {
    match v {
        Some(pct) => format!("{pct:.2}%"),
        None => "—".to_string(),
    }
}

pub fn build_hud_rows(hud: &HudSnapshot) -> Vec<HudRow> {
    let mut rows = vec![
        HudRow {
            label: "采集时间".into(),
            value: format_ms(hud.capture_ms),
        },
        HudRow {
            label: "编码输出".into(),
            value: format_ms(hud.encode_ms),
        },
        HudRow {
            label: "网络延迟 RTT".into(),
            value: format_ms(hud.rtt_ms),
        },
        HudRow {
            label: "解码输出".into(),
            value: format_ms(hud.decode_ms),
        },
        HudRow {
            label: "采集 → 解码".into(),
            value: format_ms(hud.capture_to_decode_ms),
        },
    ];
    if hud.show_present_row {
        rows.push(HudRow {
            label: "解码 → 上屏".into(),
            value: format_ms(hud.decode_to_present_ms),
        });
    }
    rows.push(HudRow {
        label: "接收带宽".into(),
        value: format!("{:.2} Mbps", hud.rx_mbps),
    });
    rows.push(HudRow {
        label: "网络丢包".into(),
        value: format_loss(hud.net_loss_pct),
    });
    rows.push(HudRow {
        label: "重传后丢包".into(),
        value: format_loss(hud.final_loss_pct),
    });
    rows
}

/// 生成半透明深蓝灰背景与 30 秒 RTT 折线的预乘 BGRA 图像（供测试或纯软件叠加）。
pub fn render_hud_bgra(hud: &HudSnapshot) -> (Vec<u8>, usize, usize) {
    let shift = if hud.show_present_row { 20 } else { 0 };
    let width = HUD_WIDTH;
    let height = HUD_BASE_HEIGHT + shift;
    let mut buf = vec![0u8; width * height * 4];

    // 预乘背景 rgba(0.06, 0.095, 0.125, 0.76) -> BGRA
    let a = (0.76f32 * 255.0).round() as u8;
    let b = (0.125f32 * 0.76 * 255.0).round() as u8;
    let g = (0.095f32 * 0.76 * 255.0).round() as u8;
    let r = (0.06f32 * 0.76 * 255.0).round() as u8;
    for px in buf.as_chunks_mut::<4>().0.iter_mut() {
        px[0] = b;
        px[1] = g;
        px[2] = r;
        px[3] = a;
    }

    // 绘制底部 RTT 折线区域（13..width-13, 193+shift..217+shift）
    let left = 13usize;
    let right = width - 13;
    let top = 193 + shift;
    let bottom = 217 + shift;
    for x in left..=right {
        put_pixel(&mut buf, width, height, x as i32, bottom as i32, [51, 51, 51, 80]);
    }

    let peak = hud
        .rtt_history
        .iter()
        .filter_map(|(_, rtt)| *rtt)
        .fold(0.0f32, f32::max);
    let ceiling = (2.0f32).powf(peak.max(1.0).log2().ceil()).max(5.0);
    let mut prev: Option<(i32, i32, f32)> = None;
    for &(age_s, rtt_opt) in &hud.rtt_history {
        let Some(ms) = rtt_opt else {
            prev = None;
            continue;
        };
        let t_norm = 1.0 - (age_s / 30.0).clamp(0.0, 1.0);
        let x = (left as f32 + t_norm * (right - left) as f32).round() as i32;
        let y_norm = (ms / ceiling).clamp(0.0, 1.0);
        let y = (bottom as f32 - y_norm * (bottom - top) as f32).round() as i32;
        if let Some((px, py, prev_age)) = prev
            && (prev_age - age_s).abs() <= 0.85
        {
            draw_line(&mut buf, width, height, px, py, x, y, [212, 224, 97, 255]);
        } else {
            put_pixel(&mut buf, width, height, x, y, [212, 224, 97, 255]);
        }
        prev = Some((x, y, age_s));
    }

    (buf, width, height)
}

fn put_pixel(buf: &mut [u8], width: usize, height: usize, x: i32, y: i32, bgra: [u8; 4]) {
    if x < 0 || y < 0 || x as usize >= width || y as usize >= height {
        return;
    }
    let idx = (y as usize * width + x as usize) * 4;
    buf[idx..idx + 4].copy_from_slice(&bgra);
}

#[allow(clippy::too_many_arguments)] // 绘制参数均为独立标量，拆结构体收益不大
fn draw_line(
    buf: &mut [u8],
    width: usize,
    height: usize,
    mut x0: i32,
    mut y0: i32,
    x1: i32,
    y1: i32,
    bgra: [u8; 4],
) {
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        put_pixel(buf, width, height, x0, y0, bgra);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }
}

#[cfg(test)]
mod tests {
    use stream_proto::VideoProfile;

    use super::*;

    #[test]
    fn formats_and_renders_hud() {
        let hud = HudSnapshot {
            host_max_fps: 144,
            capture_ms: Some(1.2),
            encode_ms: Some(3.3),
            rtt_ms: Some(2.4),
            decode_ms: Some(2.8),
            capture_to_decode_ms: Some(10.5),
            decode_to_present_ms: Some(2.1),
            show_present_row: true,
            rx_mbps: 12.34,
            fps: 60.0,
            net_loss_pct: Some(0.0),
            final_loss_pct: Some(0.0),
            rtt_history: vec![(5.0, Some(2.4)), (0.0, Some(2.1))],
            profile_label: VideoProfile::default().display_label(),
            active_profile: VideoProfile::default(),
            monitors: Vec::new(),
            active_monitor: -1,
            route_kind: crate::RouteKind::Lan,
            audio_enabled: true,
            available_codecs: vec![stream_proto::Codec::H264, stream_proto::Codec::Hevc],
            elapsed_secs: 42,
            follow_host_resolution: true,
            auto_resolution: true,
            encoder_kbps: Some(12_000),
            network_sim: Default::default(),
            host_encoders: Vec::new(),
            chosen_encoder: None,
            host_encoder: None,
            bandwidth_limited: false,
            latency_mode: stream_proto::LatencyMode::LowLatency,
            playout_ms: None,
            audio_offset_ms: 0,
        };
        let rows = build_hud_rows(&hud);
        assert_eq!(rows.len(), 9);
        assert_eq!(rows[4].label, "采集 → 解码");
        assert_eq!(rows[5].label, "解码 → 上屏");

        let (buf, w, h) = render_hud_bgra(&hud);
        assert_eq!(w, HUD_WIDTH);
        assert_eq!(h, HUD_BASE_HEIGHT + 20);
        assert_eq!(buf.len(), w * h * 4);
    }
}
