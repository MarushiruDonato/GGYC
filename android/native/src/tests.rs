//! 仅本机回环。使用正式双方的协议与身份握手，画面和键鼠都由隔离的测试后端接管。
use crate::{Core, Request, media::Action};
use anyhow::Result;
use bytes::Bytes;
use peerlink::{Store, lan_auth};
use serde_json::{Value, json};
use std::{
    sync::{Arc, mpsc},
    time::Duration,
};
use stream_host::{
    CaptureConfig, EncodedFrame, InputInjector, InputTarget, PipelineEvent, VideoPipeline,
    VideoPipelineFactory, run_host_session,
};
use stream_proto::{InputEvent, LanServer, MonitorInfo, VideoProfile};

struct Pipeline;
impl VideoPipeline for Pipeline {
    fn update_profile(
        &self,
        _: VideoProfile,
        _: Option<u32>,
        _: Option<i32>,
        _: u32,
    ) -> Result<()> {
        Ok(())
    }
    fn force_keyframe(&self) -> Result<()> {
        Ok(())
    }
    fn set_bitrate_kbps(&self, _: u32) -> Result<()> {
        Ok(())
    }
    fn current_bitrate_kbps(&self) -> u32 {
        12_000
    }
}
#[derive(Clone)]
struct TestHost(mpsc::Sender<InputEvent>);
impl InputInjector for TestHost {
    fn supports_unicode_input(&self) -> bool {
        true
    }

    fn inject(&mut self, event: InputEvent, _: InputTarget) {
        let _ = self.0.send(event);
    }
    fn release_all(&mut self) {
        let _ = self.0.send(InputEvent::ReleaseAll);
    }
}
impl VideoPipelineFactory for TestHost {
    fn enumerate_monitors(&self) -> Vec<MonitorInfo> {
        vec![MonitorInfo {
            index: 0,
            name: "Test".into(),
            width: 1920,
            height: 1080,
            is_primary: true,
        }]
    }
    fn display_layout_fingerprint(&self) -> Vec<(isize, i32, i32, i32, i32)> {
        vec![(1, 0, 0, 1920, 1080)]
    }
    fn create_input_injector(&self) -> Option<Box<dyn InputInjector>> {
        Some(Box::new(self.clone()))
    }
    fn create(
        &self,
        _: &CaptureConfig,
        tx: tokio::sync::mpsc::Sender<PipelineEvent>,
    ) -> Result<Box<dyn VideoPipeline>> {
        tokio::spawn(async move {
            let clock = stream_proto::clock::MonotonicClock::new();
            loop {
                let frame = EncodedFrame {
                    data: Bytes::from(vec![0x56; 8_192]),
                    is_keyframe: true,
                    capture_ts_us: clock.now_us(),
                    capture_us: 100,
                    encode_us: 100,
                };
                if tx.send(PipelineEvent::Frame(frame)).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        });
        Ok(Box::new(Pipeline))
    }
}

fn connect(target: Value, control: bool) -> Request {
    serde_json::from_value(json!({"op":"start","id":11,"task":{
        "kind":"connect","name":"Android","target":target,"control":control,"codecs":["h264"],
        "preset":{"height":1080,"fps":60,"quality":"standard","follow":false,"auto_resolution":true,"latency":"low_latency","audio":false,"offset":0}
    }})).unwrap()
}

#[test]
fn cancelling_a_probe_frees_the_slot_before_the_next_event_poll() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let core = Core::open(dir.path().to_owned())?;
    // 无效 ID 和地址保证不发起网络请求。即使任务已产生错误，名额也要到 close 才释放。
    core.request(Request::Start {
        id: 22,
        task: crate::network::Task::Probe {
            name: "Android".into(),
            device: "?".into(),
        },
    })?;
    let old_events = core.jobs.lock()[&22].events.clone();
    let connection = || connect(json!({"kind":"lan","addr":"invalid-address"}), true);
    assert!(core.request(connection()).is_err());
    core.request(Request::Close { id: 22 })?;
    core.request(connection())?;
    core.request(Request::Close { id: 22 })?;
    assert!(core.media(11).is_some());
    assert!(old_events.next().is_none());
    core.request(Request::Close { id: 11 })?;
    Ok(())
}

#[test]
fn closing_an_online_check_frees_its_devices_before_the_old_task_is_dropped() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let core = Core::open(dir.path().join("app"))?;
    let remote = Store::at(dir.path().join("remote"))?.secret_key()?.public();
    core.network.store.add_device("Test", remote)?;
    let devices = core.network.store.devices()?;
    let start = |id| {
        let job = Arc::new(crate::Job {
            cancel: Default::default(),
            events: Default::default(),
            exclusive: false,
            media: None,
            tickets: Default::default(),
        });
        core.jobs.lock().insert(id, job.clone());
        job
    };
    let schedule = |job: &crate::Job| core.network.schedule(job, &devices, None, None, true);

    let old = start(1);
    // 握住旧任务的名额，相当于运行时还没来得及析构它。
    let stale = schedule(&old);
    assert_eq!(stale.tickets.len(), 1);
    assert!(schedule(&start(2)).tickets.is_empty());
    core.request(Request::Close { id: 1 })?;
    assert!(schedule(&old).tickets.is_empty(), "已关闭的任务不能再占名额");

    let current = schedule(&start(3));
    assert_eq!(current.tickets.len(), 1);
    drop(stale);
    assert!(
        core.network.presence.lock().finish(
            current.tickets[0],
            peerlink::tunnel::ProbeResult::NoReply,
            std::time::Instant::now(),
        ),
        "旧任务析构不能取消新任务的检测"
    );
    Ok(())
}

#[test]
fn closing_wakes_a_blocked_event_consumer_and_discards_late_events() -> Result<()> {
    let events = Arc::new(crate::Events::default());
    let reader = events.clone();
    let (tx, rx) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        // 持锁报到，确保 close 一定在消费者进入 wait 之后才有机会拿到锁。
        let mut queue = reader.queue.lock();
        tx.send(()).unwrap();
        let result = reader.ready.wait_for(&mut queue, Duration::from_secs(3));
        assert!(!result.timed_out() && queue.closed);
    });
    rx.recv()?;
    events.close();
    events.send(json!({"kind":"progress"}));
    thread.join().unwrap();
    assert!(events.next().is_none());
    Ok(())
}

#[test]
fn authenticated_lan_video_input_and_release() -> Result<()> {
    stream_on_loopback(false)
}

#[test]
fn paired_device_uses_the_verified_lan_hint_without_signaling() -> Result<()> {
    stream_on_loopback(true)
}

fn stream_on_loopback(automatic: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let host = Store::at(dir.path().join("host"))?;
    let core = Core::open(dir.path().join("client"))?;
    let host_id = host.secret_key()?.public();
    core.network.store.add_device("Test", host_id)?;
    host.add_device("Android", core.network.store.secret_key()?.public())?;
    let server = core
        .runtime
        .block_on(async { LanServer::bind("127.0.0.1:0".parse()?) })?;
    let addr = server.local_addr();
    let (tx, rx) = mpsc::channel();
    let host_task = core.runtime.spawn(async move {
        let conn = server.accept().await.unwrap().await?;
        assert_eq!(stream_proto::quic::paired_lan_only(&conn), automatic);
        let handshake = lan_auth::identify(&conn, &host, "Test").await?;
        handshake.finish(true, "").await?;
        let summary = run_host_session(conn, Arc::new(TestHost(tx)), Default::default()).await?;
        Ok::<_, anyhow::Error>(summary.frames_sent)
    });
    let target = if automatic {
        use stream_proto::discovery::{FoundHost, LanHint};
        let id = host_id.to_string();
        let host = FoundHost { name: "Test".into(), device_id: id.clone(), addrs: vec![addr], platform: String::new() };
        let hint = LanHint::find(&[host], &id, std::time::Instant::now()).unwrap();
        core.network.lan_hints.lock().insert(id.clone(), hint);
        json!({"kind":"device","device":id})
    } else {
        json!({"kind":"lan","addr":addr,"expected":host_id.to_string()})
    };
    core.request(connect(target, false))?;
    let session = core.media(11).unwrap();
    let commit = |text: &str| session.action(Action::Text { text: text.into() });
    let key = InputEvent::Key {
        hid: 0xe0,
        down: true,
    };
    session.action(Action::Foreground { enabled: true })?;
    session.action(Action::Surface { enabled: true })?;
    assert!(!session.send(key));
    let packet = session
        .take(false, Duration::from_secs(5))
        .expect("timeout receiving reassembled video");
    assert_eq!(packet.data, vec![0x56; 8192]);
    assert!(core.network.endpoint.get().is_none());
    assert!(!commit("首帧前")?);
    session.action(Action::Displayed {
        epoch: packet.meta[4],
    })?;
    assert!(!session.send(key), "仅观看不可操作");
    assert!(!commit("仅观看")?);
    session.action(Action::Control { enabled: true })?;
    assert!(!commit("禁止部分发送\u{0}")?);
    assert!(commit("你好你好，A🦀\r\n\t")?);
    assert!(session.send(key));
    for c in "你好你好，A🦀".chars() {
        assert_eq!(rx.recv_timeout(Duration::from_secs(2))?, InputEvent::Text(c));
    }
    for hid in [40, 43] {
        for down in [true, false] {
            assert_eq!(rx.recv_timeout(Duration::from_secs(2))?, InputEvent::Key { hid, down });
        }
    }
    assert_eq!(rx.recv_timeout(Duration::from_secs(2))?, key);
    session.action(Action::Foreground { enabled: false })?;
    assert!(!commit("后台")?);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2))?,
        InputEvent::ReleaseAll
    );
    assert!(!session.send(key));
    session.action(Action::Foreground { enabled: true })?;
    session.action(Action::Surface { enabled: false })?;
    session.action(Action::Surface { enabled: true })?;
    assert!(!session.action(Action::Displayed {
        epoch: packet.meta[4],
    })?);
    assert!(!session.send(key), "重建前的过期回调不能恢复输入");
    let probe = Request::Start {
        id: 22,
        task: crate::network::Task::Probe {
            name: "Android".into(),
            device: host_id.to_string(),
        },
    };
    assert!(core.request(probe).is_err());
    core.request(Request::Close { id: 11 })?;
    let sent = core
        .runtime
        .block_on(async { tokio::time::timeout(Duration::from_secs(4), host_task).await })???;
    assert!(sent > 0);
    Ok(())
}

#[test]
fn malformed_discovered_identity_does_not_fall_back_to_manual_ip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let core = Core::open(dir.path().to_owned())?;
    core.request(connect(
        json!({"kind":"lan","addr":"127.0.0.1:50680","expected":"?"}),
        true,
    ))?;
    let events = core.jobs.lock()[&11].events.clone();
    let failure = events
        .next()
        .expect("invalid identity must fail before attempting network I/O");
    assert_eq!(failure["kind"], "error");
    assert!(failure["message"].as_str().unwrap().contains("ID"));
    Ok(())
}

#[test]
fn private_store_survives_restart_and_forget_uses_exact_id() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let remote = Store::at(dir.path().join("remote"))?.secret_key()?.public();
    let path = dir.path().join("app");
    let core = Core::open(path.clone())?;
    core.network.store.add_device("Test", remote)?;
    let info = core.request(Request::Info)?;
    assert_eq!(info["devices"][0]["platform"], json!(null));
    drop(core);
    let core = Core::open(path)?;
    assert_eq!(info, core.request(Request::Info)?);
    assert!(
        core.request(Request::Forget {
            device: "Test".into()
        })
        .is_err()
    );
    core.request(Request::Rename {
        device: remote.to_string(),
        name: "工作站".into(),
    })?;
    // 电脑可以连，另一台手机直接拒绝
    core.network.store.set_platform(remote, peerlink::Platform::Windows)?;
    assert_eq!(core.request(Request::Info)?["devices"][0]["platform"], "windows");
    core.network.controllable(remote)?;
    core.network.store.set_platform(remote, peerlink::Platform::Android)?;
    assert!(core.network.controllable(remote).is_err());
    assert_eq!(core.request(Request::Info)?["devices"][0]["name"], "工作站");
    core.request(Request::Forget {
        device: remote.to_string(),
    })?;
    assert_eq!(core.request(Request::Info)?["devices"], json!([]));
    Ok(())
}
