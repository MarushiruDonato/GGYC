//! 连接预设卡：宽屏是等高的“画面”和“延迟与声音”两张，常规窗口合成一张。
//!
//! 每一行上面是名称和控件，说明另起一行占满卡片，窄的时候不会和控件互相挤。

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::{component::switch::Switch, prelude::FluentBuilder as _, *};
use stream_proto::{Codec, LatencyMode, Quality};

use super::{
    GgycApp, NavPage, c_block, c_block_hover, c_blue, c_card, c_hairline, c_ink, c_ink_muted, c_ink_sub, seg_item_pad, seg_track,
};
use crate::state::ConnectionPreset;

type OnChange = Arc<dyn Fn(ConnectionPreset) + Send + Sync>;

/// 滑块弹一下的时长
const NUDGE: Duration = Duration::from_millis(280);
const THUMB_W: f32 = 64.0;
const THUMB_H: f32 = 26.0;
const STEP_W: f32 = 32.0;

/// 这张卡改的是哪一份预设。
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PresetScope {
    Device,
    /// 新连接用的默认预设，局域网、临时连接和设置页共用
    Default,
}

/// 刚点过的声音偏移滑块：往哪边弹、什么时候点的。
pub(super) struct Nudge {
    owner: &'static str,
    dir: i32,
    at: Instant,
    seq: usize,
}

impl GgycApp {
    pub(super) fn render_preset_editor(
        &self, id: &'static str, preset: ConnectionPreset, scope: PresetScope, on_change: OnChange,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let wide = self.wide;
        let pad = if wide { 8.0 } else { 10.0 };
        let choose = |key: String, label: SharedString, active: bool, pad: f32, next: ConnectionPreset| {
            let cb = on_change.clone();
            seg_item_pad(format!("{id}-{key}"), label, active, pad, move || cb(next.clone()))
        };

        let resolution = seg_track().children(
            [(true, preset.height, "跟随"), (false, 720, "720p"), (false, 1080, "1080p"), (false, 1440, "2K"), (false, 2160, "4K")]
                .into_iter()
                .enumerate()
                .map(|(i, (follow, height, label))| {
                    let active = preset.follow_host_resolution == follow && (follow || preset.height == height);
                    let next = ConnectionPreset { follow_host_resolution: follow, height, ..preset.clone() };
                    choose(format!("res-{i}"), label.into(), active, pad, next)
                }),
        );
        let fps = seg_track().children(stream_proto::profile::SUPPORTED_FPS.into_iter().map(|fps| {
            let next = ConnectionPreset { fps, ..preset.clone() };
            choose(format!("fps-{fps}"), fps.to_string().into(), preset.fps == fps, pad, next)
        }));
        let quality = seg_track().children([Quality::Standard, Quality::High].into_iter().map(|quality| {
            let next = ConnectionPreset { quality, ..preset.clone() };
            choose(format!("q-{}", quality as u8), quality.label().into(), preset.quality == quality, 14.0, next)
        }));
        let codec = seg_track().children(
            [(None, "自动"), (Some(Codec::Hevc), "HEVC"), (Some(Codec::H264), "H.264")].into_iter().enumerate().map(
                |(i, (codec, label))| {
                    let next = ConnectionPreset { codec, ..preset.clone() };
                    choose(format!("codec-{i}"), label.into(), preset.codec == codec, 14.0, next)
                },
            ),
        );
        let latency = seg_track().children(LatencyMode::ALL.into_iter().map(|mode| {
            let next = ConnectionPreset { latency_mode: mode, ..preset.clone() };
            choose(format!("lat-{}", mode.key()), mode.label().into(), preset.latency_mode == mode, 12.0, next)
        }));
        let latency_note = match preset.latency_mode {
            LatencyMode::LowLatency => "收齐就显示，适合局域网与游戏",
            LatencyMode::Balanced => "多缓冲 20–50 ms，公网波动更稳",
            LatencyMode::Smooth => "多缓冲 50–150 ms，丢包时最多 450 ms",
        };
        let auto_resolution = {
            let (cb, preset) = (on_change.clone(), preset.clone());
            Switch::new(SharedString::from(format!("{id}-auto-resolution"))).checked(preset.auto_resolution).color(c_blue()).on_click(
                move |checked, _, _| cb(ConnectionPreset { auto_resolution: *checked, ..preset.clone() }),
            )
        };
        let auto_note = if preset.auto_resolution {
            "线路太差、画面卡住时临时降低，恢复后升回"
        } else {
            "保持选定的分辨率，线路太差时画面可能长时间卡住"
        };
        let audio = {
            let (cb, preset) = (on_change.clone(), preset.clone());
            Switch::new(SharedString::from(format!("{id}-audio"))).checked(preset.audio).color(c_blue()).on_click(
                move |checked, _, _| cb(ConnectionPreset { audio: *checked, ..preset.clone() }),
            )
        };
        let offset = self.render_offset_stepper(id, &preset, scope, on_change.clone(), cx);

        let row = |label: &'static str, note: Option<&'static str>, first: bool, control: AnyElement| {
            div()
                .flex_grow(1.0)
                .flex()
                .flex_col()
                .justify_center()
                .gap(px(if wide { 6.0 } else { 3.0 }))
                .py(px(if wide { 12.0 } else { 7.0 }))
                .when(!first, |el| el.border_t_1().border_color(c_hairline()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.0))
                        .child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .text_size(px(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(c_ink())
                                .child(label),
                        )
                        .child(control),
                )
                .when_some(note, |el, note| el.child(div().text_xs().line_height(px(16.0)).text_color(c_ink_muted()).child(note)))
        };
        let picture = vec![
            row("分辨率", None, true, resolution.into_any_element()),
            row("自动降分辨率", Some(auto_note), false, auto_resolution.into_any_element()),
            row("帧率", None, false, fps.into_any_element()),
            row("画质", None, false, quality.into_any_element()),
            row("编码", None, false, codec.into_any_element()),
        ];
        let sound = vec![
            row("延迟", Some(latency_note), wide, latency.into_any_element()),
            row("声音", Some(if preset.audio { "播放远端系统声音" } else { "静音连接" }), false, audio.into_any_element()),
            row("声音偏移", Some("音画不同步时微调（− 声音提前，+ 声音延后）"), false, offset)
                .when(!preset.audio, |el| el.opacity(0.5)),
        ];

        // 设备恢复成“新连接默认预设”，默认预设恢复成出厂值。角标样式不在这张卡里，不动它
        let base = match scope {
            PresetScope::Device => self.snap.ui_state.settings.default_preset.clone(),
            PresetScope::Default => ConnectionPreset::default(),
        };
        let restored = ConnectionPreset { stats_mode: preset.stats_mode.clone(), ..base };
        let reset = div()
            .id(SharedString::from(format!("{id}-restore")))
            .px(px(10.0))
            .py(px(2.0))
            .rounded(px(7.0))
            .bg(c_card())
            .text_xs()
            .text_color(c_ink_sub())
            .cursor_pointer()
            .hover(|s| s.bg(c_block_hover()).text_color(c_ink()))
            .child("恢复默认")
            .on_click(cx.listener(move |this, _, _, cx| {
                on_change(restored.clone());
                this.snap = this.backend.snapshot();
                this.show_toast("已恢复默认预设");
                cx.notify();
            }));

        let card = |title: &'static str, side: AnyElement, rows: Vec<Div>| {
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .px(px(20.0))
                .pt(px(if wide { 16.0 } else { 10.0 }))
                .pb(px(if wide { 8.0 } else { 4.0 }))
                .rounded(px(16.0))
                .bg(c_block())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .pb(px(if wide { 10.0 } else { 7.0 }))
                        .border_b_1()
                        .border_color(c_hairline())
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(c_ink()).child(title))
                        .child(side),
                )
                .child(div().flex_grow(1.0).flex().flex_col().children(rows))
        };
        if wide {
            let note = match scope {
                PresetScope::Device => "仅作用于此设备",
                PresetScope::Default => "新连接默认预设",
            };
            let note = div().text_xs().text_color(c_ink_muted()).child(note).into_any_element();
            div()
                .flex()
                .gap(px(16.0))
                .child(card("画面", note, picture))
                .child(card("延迟与声音", reset.into_any_element(), sound))
                .into_any_element()
        } else {
            let title = match scope {
                PresetScope::Device => "预设",
                PresetScope::Default => "新连接默认预设",
            };
            let rows = picture.into_iter().chain(sound).collect();
            div().flex().child(card(title, reset.into_any_element(), rows)).into_any_element()
        }
    }

    fn current_preset(&self, scope: PresetScope) -> ConnectionPreset {
        let state = &self.snap.ui_state;
        match (scope, &self.nav) {
            (PresetScope::Device, NavPage::Device(id)) => state.preset_for_device(id),
            _ => state.settings.default_preset.clone(),
        }
    }

    /// 声音偏移：`− 数值 +`。点一下数值块往那边滑一点再弹回来，点数值归零。
    fn render_offset_stepper(
        &self, id: &'static str, preset: &ConnectionPreset, scope: PresetScope, on_change: OnChange,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let offset = preset.audio_offset_ms;
        let step = |dir: i32| {
            let cb = on_change.clone();
            cx.listener(move |this, _: &ClickEvent, _, cx| {
                // 从最新的数算起：点得很快时，几下会落在同一次画面刷新里
                let preset = this.current_preset(scope);
                let audio_offset_ms = match dir {
                    0 => 0,
                    _ => stream_client::clamp_audio_offset(preset.audio_offset_ms + dir * stream_client::AUDIO_OFFSET_STEP_MS),
                };
                cb(ConnectionPreset { audio_offset_ms, ..preset });
                this.snap = this.backend.snapshot();
                let seq = this.offset_nudge.as_ref().map_or(0, |n| n.seq + 1);
                this.offset_nudge = Some(Nudge { owner: id, dir, at: Instant::now(), seq });
                cx.notify();
            })
        };
        let side = |key: &'static str, sign: &'static str| {
            div()
                .id(SharedString::from(format!("{id}-offset-{key}")))
                .w(px(STEP_W))
                .h(px(THUMB_H))
                .rounded(px(7.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(c_ink_sub())
                .hover(|s| s.bg(rgba(0xffffffa6)).text_color(c_ink()))
                .child(sign)
        };
        let value = if offset > 0 { format!("+{offset} ms") } else { format!("{offset} ms") };
        let face = move |scale: f32| {
            div()
                .w(px(THUMB_W * scale))
                .h(px(THUMB_H * scale))
                .rounded(px(7.0))
                .bg(c_card())
                .shadow_xs()
                .flex()
                .items_center()
                .justify_center()
                .whitespace_nowrap()
                .text_xs()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if offset == 0 { c_ink() } else { c_blue() })
                .child(value.clone())
        };
        // 数值块盖在两个按钮上面，滑过去时不被挡住。它只管显示：要是能点，滑到按钮上时一下会点中两个
        let home = 3.0 + STEP_W + 2.0;
        let thumb = div()
            .absolute()
            .top(px(3.0))
            .left(px(home))
            .w(px(THUMB_W))
            .h(px(THUMB_H))
            .flex()
            .items_center()
            .justify_center();
        let thumb = match &self.offset_nudge {
            Some(n) if n.owner == id && n.at.elapsed() < NUDGE * 2 => {
                let dir = n.dir as f32;
                thumb
                    .with_animation(("offset-nudge", n.seq), Animation::new(NUDGE), move |el, t| {
                        let (shift, scale) = nudge(t, dir);
                        el.left(px(home + shift)).child(face(scale))
                    })
                    .into_any_element()
            }
            _ => thumb.child(face(1.0)).into_any_element(),
        };

        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .gap(px(8.0))
            .when(offset != 0, |el| {
                el.child(
                    div()
                        .id(SharedString::from(format!("{id}-offset-reset")))
                        .cursor_pointer()
                        .text_xs()
                        .text_color(c_ink_muted())
                        .hover(|s| s.text_color(c_ink()))
                        .child("归零")
                        .on_click(step(0)),
                )
            })
            .child(
                seg_track()
                    .relative()
                    .overflow_hidden()
                    .child(side("early", "−").on_click(step(-1)))
                    .child(
                        div()
                            .id(SharedString::from(format!("{id}-offset-value")))
                            .w(px(THUMB_W))
                            .h(px(THUMB_H))
                            .cursor_pointer()
                            .on_click(step(0)),
                    )
                    .child(side("late", "+").on_click(step(1)))
                    .child(thumb),
            )
            .into_any_element()
    }
}

/// 弹一下的过程：（横向位移, 大小）。`dir` 为 0 是归零，只按压不滑动。
fn nudge(t: f32, dir: f32) -> (f32, f32) {
    let ease = |from: f32, to: f32, start: f32, end: f32| {
        let x = ((t - start) / (end - start)).clamp(0.0, 1.0);
        from + (to - from) * (1.0 - (1.0 - x).powi(3))
    };
    if dir == 0.0 {
        return (0.0, if t < 0.42 { ease(1.0, 0.93, 0.0, 0.42) } else { ease(0.93, 1.0, 0.42, 1.0) });
    }
    let (shift, scale) = if t < 0.34 {
        (ease(0.0, 14.0, 0.0, 0.34), ease(1.0, 0.97, 0.0, 0.34))
    } else if t < 0.74 {
        (ease(14.0, -2.5, 0.34, 0.74), ease(0.97, 1.0, 0.34, 0.74))
    } else {
        (ease(-2.5, 0.0, 0.74, 1.0), 1.0)
    };
    (shift * dir, scale)
}

#[cfg(test)]
mod tests {
    use super::nudge;

    #[test]
    fn the_thumb_springs_out_and_settles_back() {
        for dir in [-1.0, 0.0, 1.0] {
            assert_eq!(nudge(0.0, dir), (0.0, 1.0));
            assert_eq!(nudge(1.0, dir), (0.0, 1.0));
        }
        assert!((nudge(0.34, 1.0).0 - 14.0).abs() < 0.01 && (nudge(0.34, -1.0).0 + 14.0).abs() < 0.01);
        assert!(nudge(0.74, 1.0).0 < 0.0, "回弹时要稍微过头一点");
        assert!(nudge(0.42, 0.0).1 < 0.94);
    }
}
