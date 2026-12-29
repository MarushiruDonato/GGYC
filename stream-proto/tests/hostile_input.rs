//! 损坏和恶意的网络输入：解析和重组只能报错或丢弃，不能崩溃、不能照着对方给的长度分配内存。
//! 随机数种子固定，出错可以原样重现。

use std::time::{Duration, Instant};

use bytes::Bytes;
use stream_proto::{
    ClockSync, Codec, ControlMessage, CursorShape, Datagram, FrameReassembler, FrameSendCache, InputEvent,
    VideoFec, VideoShard,
    clipboard::{
        ClipboardFormat, PayloadEncoding, decode_payload, read_fetch_request, read_fetch_response, read_signal,
    },
    discovery::Announce,
    packetize_frame, read_control, write_control,
};

const SAMPLES: &str = include_str!("fixtures/v0.2.0.txt");

/// xorshift64，测试里用不着更好的随机数。
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// 改几个字节、截断、接长、把某处换成极端值。
    fn corrupt(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = data.to_vec();
        for _ in 0..1 + self.below(4) {
            match self.below(5) {
                0 if !out.is_empty() => {
                    let i = self.below(out.len());
                    out[i] ^= 1 << self.below(8);
                }
                1 if !out.is_empty() => {
                    let i = self.below(out.len());
                    out[i] = self.next() as u8;
                }
                2 => out.truncate(self.below(out.len() + 1)),
                3 => out.extend((0..self.below(40)).map(|_| self.next() as u8)),
                _ if !out.is_empty() => {
                    let i = self.below(out.len());
                    let fill = [0x00, 0xff, b'9'][self.below(3)];
                    let end = (i + 1 + self.below(8)).min(out.len());
                    out[i..end].fill(fill);
                }
                _ => {}
            }
        }
        out
    }
}

fn samples() -> Vec<(&'static str, Vec<u8>)> {
    SAMPLES
        .lines()
        .map(|line| {
            let (kind, body) = line.split_once(' ').unwrap();
            let binary = matches!(kind, "shard" | "fec" | "nack" | "ping" | "pong" | "audio" | "input");
            let data = if binary {
                (0..body.len()).step_by(2).map(|i| u8::from_str_radix(&body[i..i + 2], 16).unwrap()).collect()
            } else {
                body.as_bytes().to_vec()
            };
            (kind, data)
        })
        .collect()
}

fn framed(body: &[u8]) -> Vec<u8> {
    [&(body.len() as u32).to_be_bytes()[..], body].concat()
}

/// 所有解析入口都喂一遍。
async fn feed(data: &[u8]) {
    let _ = Datagram::decode(data);
    if let Some(event) = data.first_chunk() {
        let _ = InputEvent::decode(event);
    }
    let frame = framed(data);
    for wire in [&frame[..], data] {
        if let Ok(ControlMessage::CursorShape { width, height, hot_x, hot_y, scale_percent, rgba_base64, .. }) =
            read_control(&mut &*wire).await
        {
            let _ = CursorShape::from_message_fields(width, height, hot_x, hot_y, scale_percent, &rgba_base64);
        }
        let _ = read_signal(&mut &*wire).await;
        let _ = read_fetch_request(&mut &*wire).await;
        let _ = read_fetch_response(&mut &*wire).await;
    }
    let _ = serde_json::from_slice::<Announce>(data);
    for format in [ClipboardFormat::Text, ClipboardFormat::Image] {
        for encoding in [PayloadEncoding::Raw, PayloadEncoding::Deflate] {
            let _ = decode_payload(format, encoding, data, data.len() as u32, "00");
        }
    }
}

#[tokio::test]
async fn corrupted_messages_are_rejected_without_crashing() {
    let samples = samples();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..40 {
        for (_, sample) in &samples {
            feed(&rng.corrupt(sample)).await;
        }
        let noise: Vec<u8> = (0..rng.below(80)).map(|_| rng.next() as u8).collect();
        feed(&noise).await;
        let now = Instant::now();
        let mut clock = ClockSync::default();
        clock.ping(rng.next(), now);
        let _ = clock.on_pong(
            stream_proto::ClockPong { seq: 1, client_tx_us: rng.next(), host_rx_us: rng.next(), host_tx_us: rng.next() },
            rng.next(),
            now,
        );
    }
}

/// 视频包头自洽但内容乱填：分片数、冗余分组、帧号、长度都可能离谱。重组器和重传缓存都不能崩。
#[test]
fn hostile_video_packets_do_not_break_reassembly() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut reassembler = FrameReassembler::new(Duration::from_millis(30));
    let mut cache = FrameSendCache::default();
    let mut now = Instant::now();
    let mut seq = 0u32;
    for round in 0..12_000u32 {
        now += Duration::from_millis(rng.below(4) as u64);
        // 帧号大多挨着，偶尔跳到任意处或回绕边界
        let frame_id = match rng.below(20) {
            0 => rng.next() as u32,
            1 => u32::MAX - rng.below(3) as u32,
            _ => round / 8 + rng.below(3) as u32,
        };
        // 同一帧的包多半用同一种布局，这样才走得到冗余恢复
        let shard_count: u16 = match rng.below(20) {
            0 => rng.next() as u16,
            1 => 8192,
            _ => 1 + (frame_id % 5) as u16 * 7,
        };
        let group: u8 = if rng.below(20) == 0 { rng.next() as u8 } else { 1 + (frame_id % 3) as u8 * 4 };
        let fec_count = if rng.below(20) == 0 {
            rng.next() as u16
        } else {
            u32::from(shard_count).div_ceil(u32::from(group.max(1))) as u16
        };
        let idx = (rng.below(usize::from(shard_count) + 1)) as u16;
        let payload = Bytes::from(vec![rng.next() as u8; rng.below(4) * 30]);
        let (is_keyframe, whole_frame_fec) = (frame_id % 4 == 0, frame_id % 2 == 0);
        seq = seq.wrapping_add(1 + rng.below(3) as u32);
        let (_, nacks) = if rng.below(3) == 0 {
            let fec = VideoFec {
                is_keyframe, codec: Codec::H264, whole_frame_fec, fec_group_size: group, frame_id,
                capture_ts_us: 0, group_idx: idx % fec_count.max(1), shard_count, fec_count,
                // 多半给个说得通的长度，冗余恢复才走得到底
                coded_payload_len: if rng.below(4) == 0 { rng.next() as u16 } else { 0 }, seq,
                payload: if rng.below(4) == 0 { payload } else { Bytes::from(vec![rng.next() as u8; 90]) },
            };
            reassembler.push_fec(fec, now)
        } else {
            let shard = VideoShard {
                is_keyframe, is_retransmit: rng.below(8) == 0, codec: Codec::H264, whole_frame_fec,
                fec_group_size: group, frame_id, capture_ts_us: 0, shard_idx: idx, shard_count,
                fec_count, seq, payload,
            };
            if rng.below(16) == 0 {
                cache.insert(frame_id, vec![shard.clone()], now);
            }
            reassembler.push_shard(shard, now)
        };
        for nack in &nacks {
            cache.retransmit(nack, |_| true);
        }
        if rng.below(10) == 0 {
            now += Duration::from_millis(20);
            reassembler.tick(now);
            reassembler.stats(now);
        }
    }
    // 确认乱填的包确实走到了交付和冗余恢复，不是全在入口就被丢了
    let stats = reassembler.stats(now);
    assert!(stats.frames_delivered > 0 && stats.packets_recovered_fec > 0, "{stats:?}");
    // 折腾完之后正常的关键帧照样能接上
    // 先让残留的帧超时（隔久了的第一次推进不放弃帧，多推几次）
    for _ in 0..20 {
        now += Duration::from_millis(500);
        for _ in 0..4 {
            now += Duration::from_millis(10);
            reassembler.tick(now);
        }
    }
    let frame_id = reassembler.frame_watermark().map_or(1, |last| last.wrapping_add(10));
    let (shards, _) = packetize_frame(frame_id, 0, Codec::H264, true, &[7u8; 100], 1000, &mut seq).unwrap();
    let done = reassembler.push_shard(shards[0].clone(), now).0;
    assert!(done.iter().any(|f| f.frame_id == frame_id), "{frame_id} {done:?}");
}

#[tokio::test]
async fn oversized_messages_and_absurd_numbers_are_rejected() {
    // 长度前缀声称几个 G：读到前缀就拒绝，不去等、也不按它分配
    for len in [512 * 1024 + 1, u32::MAX] {
        let wire = u32::to_be_bytes(len);
        let error = read_control(&mut &wire[..]).await.unwrap_err().to_string();
        assert!(error.contains("过大"), "{error}");
        for error in [
            read_signal(&mut &wire[..]).await.unwrap_err(),
            read_fetch_request(&mut &wire[..]).await.unwrap_err(),
            read_fetch_response(&mut &wire[..]).await.unwrap_err(),
        ] {
            assert!(error.to_string().contains("过大"), "{error}");
        }
    }
    let huge = ControlMessage::SetEncoder { id: Some("x".repeat(600 * 1024)) };
    assert!(write_control(&mut Vec::new(), &huge).await.is_err());
    // 剪贴板回应声称正文有 4 GB
    let header = framed(
        br#"{"status":"ok","format":"image","encoding":"raw","wire_len":4294967295,"raw_len":4294967295,"content_hash":""}"#,
    );
    let error = read_fetch_response(&mut &header[..]).await.unwrap_err().to_string();
    assert!(error.contains("超过上限"), "{error}");
    // NACK 里的序号个数超过一个包装得下的
    let mut nack = vec![3, 0, 0, 0, 1];
    nack.extend(481u16.to_be_bytes());
    nack.resize(nack.len() + 481 * 2, 0);
    assert!(Datagram::decode(&nack).is_err());
    assert!(CursorShape::from_message_fields(u16::MAX, u16::MAX, 0, 0, 100, "").is_err());
    assert!(CursorShape::from_message_fields(1, 1, u16::MAX, u16::MAX, 100, "AQIDBA==").is_err());

    // 离谱但类型装得下的坐标和显示器编号原样读出来，由使用方判断；超出类型范围的直接报错
    for message in [
        ControlMessage::SetMonitor { monitor_index: i32::MIN },
        ControlMessage::SetMonitor { monitor_index: i32::MAX },
        ControlMessage::CursorPosition { monitor_index: i32::MAX, position: Some((u32::MAX, u32::MAX)) },
    ] {
        let mut wire = Vec::new();
        write_control(&mut wire, &message).await.unwrap();
        assert_eq!(read_control(&mut &wire[..]).await.unwrap(), message);
    }
    for body in [
        r#"{"type":"set_monitor","monitor_index":2147483648}"#,
        r#"{"type":"set_monitor","monitor_index":1e300}"#,
        r#"{"type":"cursor_position","monitor_index":0,"position":[-1,0]}"#,
    ] {
        assert!(read_control(&mut &framed(body.as_bytes())[..]).await.is_err(), "{body}");
    }
}
