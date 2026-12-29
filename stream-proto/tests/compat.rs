//! 新旧版本互通：`fixtures/` 里是各发布版本用它自己的代码序列化出来的真实消息，现在的代码必须都能读懂。
//! 每行是“种类 内容”。以后发新版时照样存一份，已有的文件不要用新代码重新生成。

use serde_json::Value;
use stream_proto::{
    ControlMessage, CursorShape, Datagram, FrameReassembler, InputEvent,
    clipboard::{read_fetch_request, read_fetch_response, read_signal},
    discovery::Announce,
    read_control,
};

/// 版本、样本、行数，以及样本里各视频帧的长度。
const RELEASES: [(&str, &str, usize, &[usize]); 3] = [
    ("v0.1.1", include_str!("fixtures/v0.1.1.txt"), 38, &[200]),
    ("v0.1.3", include_str!("fixtures/v0.1.3.txt"), 46, &[200]),
    // 第二帧用整帧冗余
    ("v0.2.0", include_str!("fixtures/v0.2.0.txt"), 54, &[200, 400]),
];
/// 故意丢掉的分片，用旧版算的冗余包补回来。第二帧丢的两片在同一组里，只有整帧冗余补得了。
const LOST_SHARDS: [usize; 3] = [2, 5, 6];

fn framed(json: &str) -> Vec<u8> {
    [&(json.len() as u32).to_be_bytes()[..], json.as_bytes()].concat()
}

fn bytes(hex: &str) -> Vec<u8> {
    (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect()
}

/// 旧版发来的每个字段，读进来再写出去还得在、值不变：serde 默认忽略不认识的字段，
/// 只看“解析成功”发现不了字段改名。
fn assert_contains(new: &Value, old: &Value, at: &str) {
    match old {
        Value::Object(map) => {
            for (key, value) in map {
                let kept = new.get(key).unwrap_or_else(|| panic!("{at}.{key} 丢了"));
                assert_contains(kept, value, &format!("{at}.{key}"));
            }
        }
        Value::Array(items) => {
            assert_eq!(new.as_array().map(Vec::len), Some(items.len()), "{at}");
            for (i, value) in items.iter().enumerate() {
                assert_contains(&new[i], value, &format!("{at}[{i}]"));
            }
        }
        _ => assert_eq!(new, old, "{at}"),
    }
}

fn check_json<T: serde::Serialize>(parsed: &T, original: &str, at: &str) {
    assert_contains(&serde_json::to_value(parsed).unwrap(), &serde_json::from_str(original).unwrap(), at);
}

#[tokio::test]
async fn messages_from_released_versions_are_still_understood() {
    for (release, fixture, count, sizes) in RELEASES {
        assert_eq!(fixture.lines().count(), count, "{release}");
        let mut reassembler = FrameReassembler::new(std::time::Duration::from_millis(30));
        let mut frames = Vec::new();
        let mut shards = 0;
        for line in fixture.lines() {
            let (kind, body) = line.split_once(' ').unwrap();
            let at = format!("{release} {line}");
            match kind {
                "control" => {
                    let msg: ControlMessage = read_control(&mut &framed(body)[..]).await.expect(&at);
                    if let ControlMessage::CursorShape { width, height, hot_x, hot_y, scale_percent, ref rgba_base64, .. } = msg {
                        CursorShape::from_message_fields(width, height, hot_x, hot_y, scale_percent, rgba_base64).expect(&at);
                    }
                    check_json(&msg, body, &at);
                }
                "shard" | "fec" | "nack" | "ping" | "pong" | "audio" => {
                    let wire = bytes(body);
                    let encoded = match Datagram::decode(&wire).expect(&at) {
                        Datagram::VideoShard(shard) => {
                            let encoded = shard.encode().unwrap();
                            shards += 1;
                            if !LOST_SHARDS.contains(&shards) {
                                frames.extend(reassembler.push_shard(shard, std::time::Instant::now()).0);
                            }
                            encoded
                        }
                        Datagram::VideoFec(fec) => {
                            let encoded = fec.encode();
                            frames.extend(reassembler.push_fec(fec, std::time::Instant::now()).0);
                            encoded
                        }
                        Datagram::VideoNack(nack) => nack.encode(),
                        Datagram::ClockPing(ping) => ping.encode(),
                        Datagram::ClockPong(pong) => pong.encode(),
                        Datagram::Audio(audio) => audio.encode(),
                    };
                    assert_eq!(encoded[..], wire[..], "{at}");
                }
                "input" => {
                    let wire: [u8; 5] = bytes(body).try_into().unwrap();
                    assert_eq!(InputEvent::decode(&wire).expect(&at).encode(), wire, "{at}");
                }
                "announce" => check_json(&serde_json::from_str::<Announce>(body).expect(&at), body, &at),
                "clip-signal" => check_json(&read_signal(&mut &framed(body)[..]).await.expect(&at), body, &at),
                "clip-request" => check_json(&read_fetch_request(&mut &framed(body)[..]).await.expect(&at), body, &at),
                "clip-response" => {
                    // 成功的回应后面跟着正文
                    let len = serde_json::from_str::<Value>(body).unwrap()["wire_len"].as_u64().unwrap_or(0);
                    let wire = [framed(body), vec![0; len as usize]].concat();
                    let (header, _) = read_fetch_response(&mut &wire[..]).await.expect(&at);
                    check_json(&header, body, &at);
                }
                other => panic!("{release}: 不认识的样本种类 {other}"),
            }
        }
        let payloads: Vec<_> = frames.iter().map(|f| f.payload.to_vec()).collect();
        let expected: Vec<_> = sizes.iter().map(|&len| (0..len).map(|i| i as u8).collect::<Vec<_>>()).collect();
        assert_eq!(payloads, expected, "{release}");
    }
}
