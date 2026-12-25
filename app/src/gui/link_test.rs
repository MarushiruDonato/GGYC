//! 网络测试弹窗：测试进度、取消，以及一次性的报表（关掉就丢，不保存）。

use gpui_kit::{assets::IconName, prelude::FluentBuilder as _, *};
use peerlink::punch::{NatKind, PunchSide};
use stream_proto::probe::{BandwidthStats, LatencyStats, ProbePhase, ProbeResults, RttSample, format_kbps};

use crate::{
    backend::{LinkTestOutcome, LinkTestRoute, LinkTestState},
    gui::{
        GgycApp, c_amber, c_amber_soft, c_amber_text, c_blue, c_block, c_green, c_green_soft, c_green_text,
        c_hairline, c_ink, c_ink_muted, c_ink_sub, c_rose, c_rose_soft, c_violet, icon_el,
        pages::{danger_btn, primary_btn, soft_btn, tonal_block},
        pixel::{pixel_accent_bar, pixel_dot},
    },
};

/// 没测完的项目显示的字样。
const NOT_MEASURED: &str = "未测出";

/// 延迟曲线的柱子数和尺寸。
const CURVE_BARS: usize = 120;
const CURVE_BAR_W: f32 = 3.0;
const CURVE_GAP: f32 = 1.0;
const CURVE_H: f32 = 70.0;

impl GgycApp {
    pub(crate) fn render_link_test_modal(
        &self,
        test: &LinkTestState,
        body_max_h: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let running = test.outcome == LinkTestOutcome::Running;
        let device = self.snap.devices.iter().find(|d| d.id.to_string() == test.device_id).cloned();

        div()
            .absolute()
            .inset_0()
            .bg(rgba(0xe2e8f099))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(580.0))
                    .rounded(px(16.0))
                    .bg(rgba(0xfffffff5))
                    .border_1()
                    .border_color(rgba(0x0f172a14))
                    .flex()
                    .flex_col()
                    // 标题行
                    .child(
                        div()
                            .px(px(24.0))
                            .pt(px(22.0))
                            .pb(px(12.0))
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(10.0))
                                            .child(icon_el(IconName::Activity, 18.0, c_blue()))
                                            .child(
                                                div()
                                                    .text_lg()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(c_ink())
                                                    .child(format!("网络测试 · {}", test.device_name)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("close-link-test")
                                            .size(px(28.0))
                                            .rounded(px(8.0))
                                            .hover(|s| s.bg(c_block()))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(icon_el(IconName::X, 16.0, c_ink_sub()))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.backend.close_link_test();
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .child(pixel_accent_bar())
                            .child(render_status(test))
                            .child(render_phase_chips(test)),
                    )
                    // 报表正文（可滚动）
                    .child(
                        div()
                            .id("link-test-body")
                            .max_h(px(body_max_h))
                            .overflow_y_scroll()
                            .px(px(24.0))
                            .pb(px(8.0))
                            .flex()
                            .flex_col()
                            .gap(px(14.0))
                            .child(render_route_section(test.route.as_ref()))
                            .child(render_latency_section(test.results.latency.as_ref()))
                            .child(render_bandwidth_section(
                                "下行带宽",
                                "对方 → 本机，画面方向",
                                test.results.down.as_ref(),
                                true,
                            ))
                            .child(render_bandwidth_section(
                                "上行带宽",
                                "本机 → 对方，键鼠与回传方向",
                                test.results.up.as_ref(),
                                false,
                            ))
                            .child(render_curve_section(&test.results)),
                    )
                    // 底部按钮
                    .child(
                        div()
                            .px(px(24.0))
                            .pt(px(12.0))
                            .pb(px(20.0))
                            .border_t_1()
                            .border_color(c_hairline())
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(c_ink_muted())
                                    .child("结果仅供参考，不保存，也不影响连接设置"),
                            )
                            .child(if running {
                                div()
                                    .child(danger_btn(
                                        "cancel-link-test",
                                        "取消测试",
                                        cx.listener(|this, _, _, cx| {
                                            this.backend.cancel_link_test();
                                            cx.notify();
                                        }),
                                    ))
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .when_some(device, |el, device| {
                                        el.child(primary_btn(
                                            "rerun-link-test",
                                            Some(IconName::RefreshCw),
                                            "重新测试",
                                            cx.listener(move |this, _, _, cx| {
                                                this.backend.start_link_test(device.clone());
                                                cx.notify();
                                            }),
                                        ))
                                    })
                                    .child(soft_btn(
                                        "done-link-test",
                                        None,
                                        "关闭",
                                        cx.listener(|this, _, _, cx| {
                                            this.backend.close_link_test();
                                            cx.notify();
                                        }),
                                    ))
                                    .into_any_element()
                            }),
                    ),
            )
    }
}

/// 顶部一行状态：正在做什么 / 完成 / 取消 / 中断。
fn render_status(test: &LinkTestState) -> impl IntoElement {
    let (bg, fg, dot, text, detail): (Hsla, Hsla, Hsla, String, Option<String>) = match &test.outcome {
        LinkTestOutcome::Running => (c_amber_soft(), c_amber_text(), c_amber(), test.stage.clone(), None),
        LinkTestOutcome::Completed => (c_green_soft(), c_green_text(), c_green(), "测试完成".into(), None),
        LinkTestOutcome::Cancelled => (
            c_block(),
            c_ink_sub(),
            c_ink_muted(),
            "测试已取消，没测完的项目显示为“未测出”".into(),
            None,
        ),
        LinkTestOutcome::Failed(err) => {
            let first = err.lines().next().unwrap_or("测试中断").to_string();
            let rest = (err.trim() != first.trim()).then(|| err.clone());
            (c_rose_soft(), c_rose(), c_rose(), format!("测试中断：{first}"), rest)
        }
    };
    div()
        .px(px(12.0))
        .py(px(8.0))
        .rounded(px(9.0))
        .bg(bg)
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(pixel_dot(6.0, dot))
                .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(fg).child(text)),
        )
        .when_some(detail, |el, detail| {
            el.child(
                div()
                    .id("link-test-error-detail")
                    .max_h(px(110.0))
                    .overflow_y_scroll()
                    .text_xs()
                    .text_color(c_ink_sub())
                    .child(detail),
            )
        })
}

/// 四个步骤的小标签：已完成 / 进行中 / 没做。
fn render_phase_chips(test: &LinkTestState) -> impl IntoElement {
    let running = test.outcome == LinkTestOutcome::Running;
    let r = &test.results;
    let steps: [(&str, bool, bool); 4] = [
        ("建立直连", test.route.is_some(), running && test.route.is_none()),
        ("延迟", r.latency.is_some(), running && test.route.is_some() && test.phase == Some(ProbePhase::Latency) && r.latency.is_none()),
        ("下行带宽", r.down.is_some(), running && test.phase == Some(ProbePhase::Down) && r.down.is_none()),
        ("上行带宽", r.up.is_some(), running && test.phase == Some(ProbePhase::Up) && r.up.is_none()),
    ];
    div().flex().items_center().gap(px(6.0)).children(steps.into_iter().map(|(label, done, current)| {
        let (bg, fg, mark) = if done {
            (c_green_soft(), c_green_text(), "✓ ")
        } else if current {
            (rgba(0x3b82f61f).into(), c_blue(), "… ")
        } else {
            (c_block(), c_ink_muted(), "")
        };
        div()
            .px(px(9.0))
            .py(px(3.0))
            .rounded_full()
            .bg(bg)
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(fg)
            .child(format!("{mark}{label}"))
    }))
}

fn section(title: &str, subtitle: Option<&str>, body: impl IntoElement) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .child(
            div()
                .flex()
                .items_baseline()
                .gap(px(8.0))
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(c_ink()).child(title.to_string()))
                .when_some(subtitle, |el, s| el.child(div().text_xs().text_color(c_ink_muted()).child(s.to_string()))),
        )
        .child(body)
}

/// 一个数值小块：标签在上，数值在下；没有数值时显示“未测出”。
fn metric(label: &str, value: Option<String>) -> impl IntoElement {
    let measured = value.is_some();
    tonal_block()
        .flex_1()
        .p(px(10.0))
        .flex()
        .flex_col()
        .gap(px(3.0))
        .child(div().text_xs().text_color(c_ink_muted()).child(label.to_string()))
        .child(
            div()
                .text_sm()
                .font_weight(if measured { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                .text_color(if measured { c_ink() } else { c_ink_muted() })
                .child(value.unwrap_or_else(|| NOT_MEASURED.to_string())),
        )
}

/// 一行“名称 —— 值”。
fn kv_row(key: &str, value: String) -> impl IntoElement {
    div()
        .flex()
        .gap(px(12.0))
        .child(div().w(px(84.0)).flex_shrink_0().text_xs().text_color(c_ink_muted()).child(key.to_string()))
        .child(div().flex_1().text_xs().text_color(c_ink()).child(value))
}

fn nat_label(nat: NatKind) -> &'static str {
    match nat {
        NatKind::Fixed => "映射固定（适合打洞）",
        NatKind::SymmetricPredictable => "对称型，端口有规律",
        NatKind::SymmetricRandom => "对称型，端口随机",
    }
}

fn side_label(side: Option<&PunchSide>) -> String {
    match side {
        Some(s) => format!("{} · 公网 {}", nat_label(s.nat), s.public_ip),
        None => "没有探测到公网地址".into(),
    }
}

fn render_route_section(route: Option<&LinkTestRoute>) -> impl IntoElement {
    let body = match route {
        None => tonal_block()
            .p(px(12.0))
            .text_xs()
            .text_color(c_ink_muted())
            .child(NOT_MEASURED)
            .into_any_element(),
        Some(r) => {
            let block = tonal_block()
                .p(px(12.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(kv_row("线路", format!("{} · 对方地址 {}", r.route.label(), r.peer_addr)));
            match &r.punch {
                None => block.child(kv_row("打洞", "局域网直连，没有打洞".into())),
                Some(p) => {
                    let ms = |v: Option<u64>| v.map(|v| format!("{v} ms"));
                    let timing = [("探测公网地址", ms(p.stun_ms)), ("交换候选", ms(p.signal_ms)), ("打洞", ms(p.connect_ms))]
                        .into_iter()
                        .filter_map(|(k, v)| v.map(|v| format!("{k} {v}")))
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let v6 = |a: &Option<std::net::SocketAddrV6>| if a.is_some() { "有" } else { "无" };
                    block
                        .child(kv_row(
                            "打洞",
                            if timing.is_empty() {
                                format!("第 {} 轮打通", r.punch_rounds)
                            } else {
                                format!("第 {} 轮打通 · {timing}", r.punch_rounds)
                            },
                        ))
                        .child(kv_row("本机 NAT", side_label(p.mine.as_ref())))
                        .child(kv_row("对方 NAT", side_label(p.peer.as_ref())))
                        .child(kv_row(
                            "IPv6",
                            format!(
                                "本机{} · 对方{}{}",
                                v6(&p.v6_mine),
                                v6(&p.v6_peer),
                                p.v6_result.as_deref().map(|s| format!(" · {s}")).unwrap_or_default()
                            ),
                        ))
                }
            }
            .into_any_element()
        }
    };
    section("线路与 NAT", Some("和远程控制走同一条直连通道"), body)
}

fn render_latency_section(latency: Option<&LatencyStats>) -> impl IntoElement {
    let ms = |f: fn(&LatencyStats) -> f64| latency.map(|l| format!("{:.1} ms", f(l)));
    section(
        "往返延迟",
        Some("不加负载时测得"),
        div()
            .flex()
            .gap(px(8.0))
            .child(metric("平均", ms(|l| l.avg_ms)))
            .child(metric("最低", ms(|l| l.min_ms)))
            .child(metric("最高", ms(|l| l.max_ms)))
            .child(metric("抖动", ms(|l| l.jitter_ms)))
            .child(metric("丢包", latency.map(|l| format!("{:.1}%", l.loss_pct())))),
    )
}

/// 按测出的稳定带宽给一个参考档位（标准画质、60 帧），和自动调码率留的余量一致。
fn suggested_profile(stable_kbps: u32) -> String {
    let usable = f64::from(stable_kbps) * stream_proto::profile::CAPACITY_SHARE;
    let candidates = [(2160u16, "4K"), (1440, "2K"), (1080, "1080p"), (720, "720p")];
    for (height, label) in candidates {
        let profile = stream_proto::VideoProfile { height, fps: 60, ..Default::default() };
        let need = profile.target_bitrate_kbps(None);
        if usable >= f64::from(need) {
            return format!("够 {label} 60 帧标准画质（约 {}）", format_kbps(need));
        }
    }
    "带宽偏低，720p 60 帧也可能会糊或卡顿".into()
}

fn render_bandwidth_section(title: &str, subtitle: &str, bw: Option<&BandwidthStats>, suggest: bool) -> impl IntoElement {
    let stable = bw.map(|b| match b.stable_kbps {
        Some(k) if b.hit_ceiling => format!("≥ {}", format_kbps(k)),
        Some(k) => format_kbps(k),
        None => "低于 1 Mbps".into(),
    });
    let peak = bw.map(|b| format_kbps(b.peak_kbps));
    let rise = bw.map(|b| match (b.stable_kbps, b.loaded_rtt_rise_ms) {
        (Some(_), Some(r)) => format!("+{r:.1} ms"),
        _ => "—".into(),
    });
    let loss = bw.map(|b| b.stable_loss_pct.map_or("—".into(), |l| format!("{l:.1}%")));
    let hint = bw.and_then(|b| {
        let stable = b.stable_kbps?;
        suggest.then(|| format!("参考：{}", suggested_profile(stable)))
    });
    section(
        title,
        Some(subtitle),
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(metric("稳定可用", stable))
                    .child(metric("峰值", peak))
                    .child(metric("满载延迟上涨", rise))
                    .child(metric("满载丢包", loss)),
            )
            .when_some(hint, |el, hint| el.child(div().text_xs().text_color(c_ink_sub()).child(hint))),
    )
}

/// 把探测样本按时间分成 [`CURVE_BARS`] 段，每段取最高的往返时间；整段都丢了记为丢包。
#[derive(Debug, Clone, Copy, PartialEq)]
enum Bucket {
    Empty,
    Lost(ProbePhase),
    Rtt(f32, ProbePhase),
}

fn bucketize(samples: &[RttSample]) -> Vec<Bucket> {
    let mut buckets = vec![Bucket::Empty; CURVE_BARS];
    let Some(last) = samples.last() else { return buckets };
    let span = last.at_s.max(1.0);
    for s in samples {
        let idx = ((s.at_s / span) * (CURVE_BARS as f32 - 1.0)).round().clamp(0.0, CURVE_BARS as f32 - 1.0) as usize;
        buckets[idx] = match (buckets[idx], s.rtt_ms) {
            (Bucket::Rtt(old, p), Some(r)) => if r > old { Bucket::Rtt(r, s.phase) } else { Bucket::Rtt(old, p) },
            (Bucket::Rtt(old, p), None) => Bucket::Rtt(old, p),
            (_, Some(r)) => Bucket::Rtt(r, s.phase),
            (_, None) => Bucket::Lost(s.phase),
        };
    }
    buckets
}

fn phase_color(phase: ProbePhase) -> Hsla {
    match phase {
        ProbePhase::Latency => rgb(0x94a3b8).into(),
        ProbePhase::Down => c_blue(),
        ProbePhase::Up => c_violet(),
    }
}

fn legend(color: Hsla, label: &'static str) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(div().size(px(7.0)).bg(color))
        .child(div().text_xs().text_color(c_ink_muted()).child(label))
}

fn render_curve_section(results: &ProbeResults) -> impl IntoElement {
    let buckets = bucketize(&results.rtt_samples);
    let max = buckets
        .iter()
        .filter_map(|b| match b {
            Bucket::Rtt(r, _) => Some(*r),
            _ => None,
        })
        .fold(0.0f32, f32::max);
    let body = if buckets.iter().all(|b| matches!(b, Bucket::Empty)) {
        tonal_block().p(px(12.0)).text_xs().text_color(c_ink_muted()).child(NOT_MEASURED).into_any_element()
    } else {
        // 纵轴从 0 到最高值，留一点头部空间
        let top = max.max(1.0) * 1.1;
        tonal_block()
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .child(div().text_xs().text_color(c_ink_muted()).child(format!("最高 {max:.1} ms")))
                    .child(
                        div()
                            .flex()
                            .gap(px(10.0))
                            .child(legend(phase_color(ProbePhase::Latency), "空载"))
                            .child(legend(phase_color(ProbePhase::Down), "下行加载"))
                            .child(legend(phase_color(ProbePhase::Up), "上行加载"))
                            .child(legend(c_rose(), "丢包")),
                    ),
            )
            .child(
                div()
                    .h(px(CURVE_H))
                    .flex()
                    .items_end()
                    .gap(px(CURVE_GAP))
                    .border_b_1()
                    .border_color(c_hairline())
                    .children(buckets.into_iter().map(move |b| match b {
                        Bucket::Empty => div().w(px(CURVE_BAR_W)).h(px(0.0)),
                        Bucket::Lost(_) => div().w(px(CURVE_BAR_W)).h(px(CURVE_H)).bg(rgba(0xe11d4859)),
                        Bucket::Rtt(r, phase) => {
                            div().w(px(CURVE_BAR_W)).h(px((r / top * CURVE_H).max(2.0))).bg(phase_color(phase))
                        }
                    })),
            )
            .into_any_element()
    };
    section("延迟曲线", Some("每 50 ms 一个探测包，按时间排开"), body)
}

#[cfg(test)]
mod tests {
    use stream_proto::probe::{ProbePhase, RttSample};

    use super::{Bucket, CURVE_BARS, bucketize, suggested_profile};

    #[test]
    fn buckets_keep_highest_rtt_and_mark_losses() {
        let s = |at_s: f32, rtt: Option<f32>, phase| RttSample { at_s, rtt_ms: rtt, phase };
        let samples = vec![
            s(0.0, Some(5.0), ProbePhase::Latency),
            s(0.0, Some(9.0), ProbePhase::Latency),
            s(5.0, None, ProbePhase::Down),
            s(10.0, Some(30.0), ProbePhase::Up),
        ];
        let b = bucketize(&samples);
        assert_eq!(b.len(), CURVE_BARS);
        assert_eq!(b[0], Bucket::Rtt(9.0, ProbePhase::Latency));
        assert!(matches!(b[CURVE_BARS / 2], Bucket::Lost(ProbePhase::Down)));
        assert_eq!(b[CURVE_BARS - 1], Bucket::Rtt(30.0, ProbePhase::Up));
        assert!(bucketize(&[]).iter().all(|b| *b == Bucket::Empty));
    }

    #[test]
    fn profile_suggestion_uses_capacity_share() {
        // 2K 60 标准档 24 Mbps：需要 24 / 0.7 ≈ 34.3 Mbps
        assert!(suggested_profile(40_000).contains("2K"));
        assert!(suggested_profile(30_000).contains("1080p"));
        assert!(suggested_profile(2_000).contains("偏低"));
        assert!(suggested_profile(100_000).contains("4K"));
    }
}
