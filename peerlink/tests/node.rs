//! 两个节点在同一台机器上配对并互传文件。需要能访问互联网（信令和 STUN）。

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use peerlink::{Event, Node, Sink, Store};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("peerlink-test-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 记录所有事件的接收者。
fn recorder() -> (Sink, Arc<Mutex<Vec<Event>>>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink: Sink = Arc::new({
        let events = events.clone();
        move |event| events.lock().unwrap().push(event)
    });
    (sink, events)
}

async fn wait_for(events: &Arc<Mutex<Vec<Event>>>, what: &str, hit: impl Fn(&Event) -> bool) {
    for _ in 0..600 {
        if events.lock().unwrap().iter().any(&hit) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("等不到事件：{what}，已有 {:?}", events.lock().unwrap());
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_then_send_both_ways() {
    let (a_sink, a_events) = recorder();
    let (b_sink, b_events) = recorder();
    let (a_inbox, b_inbox) = (scratch("a-inbox"), scratch("b-inbox"));
    let a = Node::start(Store::at(scratch("a")).unwrap(), "alpha", &a_inbox, a_sink).await.unwrap();
    let b = Node::start(Store::at(scratch("b")).unwrap(), "beta", &b_inbox, b_sink).await.unwrap();
    wait_for(&a_events, "a 上线", |e| matches!(e, Event::Listening { .. })).await;
    wait_for(&b_events, "b 上线", |e| matches!(e, Event::Listening { .. })).await;

    // 没在配对时，配对请求被拒绝。
    let stale = format!("{}:0000000000", a.id());
    assert!(b.join(&stale).await.is_err());

    // 口令不对被拒绝，口令对了双方都保存对方。
    let code = a.start_pairing();
    assert!(b.join(&stale).await.is_err());
    assert_eq!(b.join(&code).await.unwrap(), "alpha");
    wait_for(&a_events, "a 配对完成", |e| matches!(e, Event::Paired { device } if device == "beta")).await;
    // 配对码只能用一次。
    assert!(b.join(&code).await.is_err());

    // 一个文件夹加一个文件，b → a。
    let src = scratch("src");
    std::fs::create_dir_all(src.join("folder/sub")).unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
    std::fs::write(src.join("folder/sub/big.bin"), &big).unwrap();
    std::fs::write(src.join("folder/空.txt"), b"").unwrap();
    std::fs::write(src.join("single.txt"), "你好").unwrap();
    let (send_sink, send_events) = recorder();
    b.send("alpha", &[src.join("folder"), src.join("single.txt")], &send_sink).await.unwrap();
    wait_for(&a_events, "a 收完", |e| matches!(e, Event::Saved { path, .. } if path == "single.txt")).await;
    assert_eq!(std::fs::read(a_inbox.join("folder/sub/big.bin")).unwrap(), big);
    assert_eq!(std::fs::read(a_inbox.join("folder/空.txt")).unwrap(), b"");
    assert_eq!(std::fs::read_to_string(a_inbox.join("single.txt")).unwrap(), "你好");
    let sent = send_events.lock().unwrap().iter().filter(|e| matches!(e, Event::Sent { .. })).count();
    assert_eq!(sent, 3);

    // 反方向，用同一对端点：a → b。
    let (send_sink, _) = recorder();
    a.send("beta", &[src.join("single.txt")], &send_sink).await.unwrap();
    wait_for(&b_events, "b 收完", |e| matches!(e, Event::Saved { .. })).await;
    assert_eq!(std::fs::read_to_string(b_inbox.join("single.txt")).unwrap(), "你好");

    a.shutdown().await;
    b.shutdown().await;
}
