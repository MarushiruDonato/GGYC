//! 面向 Android 界面的诊断与一次性测速快照。
use peerlink::{
    doctor::{Nat, Report},
    punch::{NatKind, PunchReport, PunchSide},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use stream_client::RouteKind;
use stream_proto::{
    VideoProfile,
    probe::{BandwidthStats, ProbePhase, ProbeResults, RttSample, format_kbps},
    profile::{CAPACITY_SHARE, SUPPORTED_HEIGHTS},
};

fn nat(kind: NatKind) -> &'static str {
    match kind {
        NatKind::Fixed => "映射固定",
        NatKind::SymmetricPredictable => "对称型，端口有规律",
        NatKind::SymmetricRandom => "对称型，端口随机",
    }
}

pub(super) fn doctor(report: Report) -> Value {
    let (kind, ip, ports, detail) = match &report.nat {
        Nat::Unknown { error } => ("未测出", None, vec![], error.as_str()),
        Nat::Probed {
            public_ip,
            ports,
            kind,
        } => (
            nat(*kind),
            Some(*public_ip),
            ports.clone(),
            match kind {
                NatKind::Fixed => "本机端口映射固定，能否直连还取决于对方的网络。",
                NatKind::SymmetricPredictable => {
                    "对方映射固定时可尝试端口预测，双方都有公网 IPv6 时优先用 IPv6。"
                }
                NatKind::SymmetricRandom => {
                    "端口随机分配。对方映射固定时可以直连，要多等几秒；对方也是对称型时，双方都要有公网 IPv6。"
                }
            },
        ),
    };
    let verdict = match (&report.nat, report.signaling_online) {
        (_, false) => "信令未连接",
        (Nat::Unknown { .. }, _) => "无法探测公网地址",
        (
            Nat::Probed {
                kind: NatKind::Fixed,
                ..
            },
            _,
        ) => "适合 P2P 直连",
        _ if report.ipv6.is_some() => "优先使用 IPv6",
        _ => "直连可能受限",
    };
    json!({"verdict":verdict,"signaling":report.signaling_online,"nat":kind,"ip":ip,"ports":ports,"detail":detail,
           "ipv6":report.ipv6.map(|s|s.ip().to_string()),"lan":report.lan_ips,"text":report.to_string()})
}

fn side(s: &PunchSide) -> String {
    format!("{} · {} {:?}", nat(s.nat), s.public_ip, s.ports)
}

/// `report` 为 None 表示局域网直连，没有打洞。
pub(super) fn route(addr: SocketAddr, report: Option<&PunchReport>, rounds: u32) -> Value {
    let Some(report) = report else {
        return json!({"kind":"route","route":RouteKind::from_ip(addr.ip()).label(),"addr":addr.to_string(),"direct":true});
    };
    json!({"kind":"route","route":RouteKind::from_ip(addr.ip()).label(),"addr":addr.to_string(),"rounds":rounds,
        "local":report.mine.as_ref().map(side),"remote":report.peer.as_ref().map(side),
        "local6":report.v6_mine,"remote6":report.v6_peer,"stun":report.stun_ms,"signal":report.signal_ms,"connect":report.connect_ms})
}

fn phase(p: ProbePhase) -> u8 {
    match p {
        ProbePhase::Latency => 1,
        ProbePhase::Down => 2,
        ProbePhase::Up => 3,
    }
}

fn suggested(kbps: u32) -> String {
    let usable = kbps as f64 * CAPACITY_SHARE;
    for &height in SUPPORTED_HEIGHTS.iter().rev() {
        let profile = VideoProfile {
            height,
            ..Default::default()
        };
        if profile.target_bitrate_kbps(None) as f64 <= usable {
            return format!("参考档位 · {} 60 帧标准画质", profile.resolution_label());
        }
    }
    "带宽偏低，720p 60 帧也可能卡顿".into()
}

fn bandwidth(b: &BandwidthStats) -> Value {
    json!({"stable":b.stable_kbps.map(format_kbps),"ceiling":b.hit_ceiling,"peak":format_kbps(b.peak_kbps),"rise":b.loaded_rtt_rise_ms,"loss":b.stable_loss_pct})
}

/// 每个时间段保留最高 RTT。-1 表示整段丢包，空桶为 null。
fn curve(samples: &[RttSample]) -> Vec<Option<(u8, f32)>> {
    let mut bars = vec![None; 120];
    let Some(last) = samples.last() else {
        return bars;
    };
    let span = last.at_s.max(1.0);
    for sample in samples {
        let i = (sample.at_s / span * 119.0).round().clamp(0., 119.) as usize;
        let rtt = sample.rtt_ms.unwrap_or(-1.);
        if bars[i].is_none_or(|(_, old)| rtt > old) {
            bars[i] = Some((phase(sample.phase), rtt))
        }
    }
    bars
}

pub(super) fn probe(data: &ProbeResults, stage: ProbePhase, detail: &str) -> Value {
    let latency=data.latency.as_ref().map(|l|json!({"avg":l.avg_ms,"min":l.min_ms,"max":l.max_ms,"jitter":l.jitter_ms,"loss":l.loss_pct()}));
    json!({"kind":"probe","step":phase(stage),"text":detail,"latency":latency,
        "down":data.down.as_ref().map(bandwidth),"up":data.up.as_ref().map(bandwidth),
        "suggestion":data.down.as_ref().and_then(|b|b.stable_kbps).map(suggested),"bars":curve(&data.rtt_samples)})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn peaks_and_losses_are_distinct() {
        let point = |at_s, rtt_ms| RttSample {
            at_s,
            rtt_ms,
            phase: ProbePhase::Up,
        };
        let bars = curve(&[
            point(0., None),
            point(0.01, Some(2.)),
            point(0.02, Some(8.)),
            point(12., None),
        ]);
        assert_eq!(bars.len(), 120);
        assert_eq!(bars[0], Some((3, 8.)));
        assert_eq!(bars[60], None);
        assert_eq!(bars[119], Some((3, -1.)));
        assert!(suggested(40_000).contains("2K"));
    }
}
