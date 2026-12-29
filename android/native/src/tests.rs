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
            loop {
                let frame = EncodedFrame {
                    data: Bytes::from(vec![0x56; 8_192]),
                    is_keyframe: true,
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

/// 用只绑回环、查不到任何地址的端点顶替公网端点：测试不访问外网，会话要是改走信令就直接连不上。
/// 已配对的会话连上后会另起端点探测对方能力，不顶替的话会和画面抢先后。
fn keep_offline(core: &Core) -> Result<()> {
    let endpoint = core.runtime.block_on(async {
        anyhow::Ok(
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .clear_ip_transports()
                .bind_addr("127.0.0.1:0")?
                .bind()
                .await?,
        )
    })?;
    let responder = core.runtime.spawn(async {});
    let client = crate::ControllerEndpoint {
        endpoint,
        _responder: tokio_util::task::AbortOnDropHandle::new(responder),
    };
    anyhow::ensure!(core.network.endpoint.set(client).is_ok(), "端点已经建立");
    Ok(())
}

fn connect(target: Value, control: bool) -> Request {
    serde_json::from_value(json!({"op":"start","id":11,"task":{
        "kind":"connect","name":"Android","target":target,"control":control,"codecs":["h264"],
        "sim":{"kind":0,"delay":20,"loss":0,"limit":null,"queues":false},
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
    keep_offline(&core)?;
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
    // 会话里改模拟网络，从性能角标的数据里看到它生效
    let hud = |what: &str, ready: &dyn Fn(&Value) -> bool| {
        let events = core.jobs.lock()[&11].events.clone();
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < end {
            if events.next().is_some_and(|e| e["kind"] == "hud" && ready(&e)) {
                return;
            }
        }
        panic!("{what}");
    };
    hud("连接时选的模拟网络", &|h| h["sim"] == "20 ms 0%" && h["limit"].is_null());
    let options = core.request(Request::NetworkSims)?;
    let mobile = &options["presets"][3];
    let sim = json!({"kind":3,"delay":mobile["delay"],"loss":mobile["loss"],"limit":options["limits"][1],"queues":true});
    core.request(serde_json::from_value(json!({"op":"action","id":11,"action":{"kind":"network_sim","sim":sim}}))?)?;
    hud("会话中改的模拟网络", &|h| h["sim"] == mobile["label"] && h["limit"] == 50_000 && h["rtt"].as_f64() > Some(40.));
    core.request(serde_json::from_value(json!({"op":"action","id":11,"action":{"kind":"network_sim","sim":
        {"kind":0,"delay":0,"loss":0,"limit":null,"queues":false}}}))?)?;
    hud("关掉模拟网络", &|h| h["sim"].is_null() && h["limit"].is_null());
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

/// 界面用到的全部文件传输命令走一遍：浏览、上传、同名询问、下载、关闭后保留记录。
#[test]
fn files_go_both_ways_through_the_json_commands() -> Result<()> {
    use stream_proto::discovery::{FoundHost, LanHint};
    let dir = tempfile::tempdir()?;
    let host = Store::at(dir.path().join("host"))?;
    let core = Core::open(dir.path().join("client"))?;
    let device = host.secret_key()?.public().to_string();
    core.network.store.add_device("Test", host.secret_key()?.public())?;
    host.add_device("Android", core.network.store.secret_key()?.public())?;
    let server = core.runtime.block_on(async { LanServer::bind("127.0.0.1:0".parse()?) })?;
    let found = FoundHost { name: "Test".into(), device_id: device.clone(), addrs: vec![server.local_addr()], platform: String::new() };
    let hint = LanHint::find(&[found], &device, std::time::Instant::now()).unwrap();
    core.network.lan_hints.lock().insert(device.clone(), hint);
    core.runtime.spawn(async move {
        let files = Arc::new(file_transfer::FileServer::default());
        while let Some(incoming) = server.accept().await {
            let conn = incoming.await?;
            assert!(stream_proto::quic::is_files(&conn));
            lan_auth::identify(&conn, &host, "Test").await?.finish(true, "").await?;
            while let Ok((tx, mut rx)) = conn.accept_bi().await {
                let files = files.clone();
                tokio::spawn(async move {
                    if tokio::io::AsyncReadExt::read_u8(&mut rx).await.is_ok_and(|kind| kind == file_transfer::proto::STREAM_OP) {
                        let _ = files.serve_stream(rx, tx).await;
                    }
                });
            }
        }
        Ok::<_, anyhow::Error>(())
    });

    let run = |command: Value| core.request(serde_json::from_value(json!({"op":"files","device":device,"command":command}))?);
    let until = |what: &str, ready: &dyn Fn(&Value) -> bool| -> Result<Value> {
        let end = std::time::Instant::now() + Duration::from_secs(15);
        let mut last = json!({});
        while std::time::Instant::now() < end {
            last = run(json!({"do":"state","version":0}))?;
            if ready(&last) {
                return Ok(last);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        anyhow::bail!("timed out: {what}: {last}")
    };
    let browse = |id: i64, device: Value, browse: Value| -> Result<Value> {
        core.request(serde_json::from_value(json!({"op":"start","id":id,"task":{"kind":"files","device":device,"browse":browse}}))?)?;
        let events = core.jobs.lock()[&id].events.clone();
        let end = std::time::Instant::now() + Duration::from_secs(10);
        let event = loop {
            if let Some(event) = events.next() {
                break event;
            }
            anyhow::ensure!(std::time::Instant::now() < end, "browse timed out");
        };
        core.request(Request::Close { id })?;
        Ok(event)
    };

    assert!(run(json!({"do":"state","version":0})).is_err(), "还没打开");
    run(json!({"do":"open","name":"Android"}))?;
    let state = until("connected", &|s| s["link"]["state"] == "connected")?;
    assert!(!state["places"]["places"].as_array().unwrap().is_empty());
    assert_eq!(run(json!({"do":"state","version":state["version"]}))?, json!({}), "没有变化时不重发");

    let (near, far) = (dir.path().join("near"), dir.path().join("far"));
    std::fs::create_dir_all(&near)?;
    std::fs::create_dir_all(&far)?;
    std::fs::write(near.join("照片.jpg"), vec![7; 700_000])?;
    let made = browse(31, json!(device), json!({"do":"mkdir","parent":far,"name":"相册"}))?;
    let album = made["result"]["path"].as_str().unwrap().to_owned();
    let failed = browse(32, json!(device), json!({"do":"mkdir","parent":far,"name":"相册"}))?;
    assert_eq!(failed["kind"], "error");
    let item = |folder: &str| json!([{"path": std::path::Path::new(folder).join("照片.jpg"), "name":"照片.jpg", "size":700_000}]);

    run(json!({"do":"add","upload":true,"items":item(near.to_str().unwrap()),"dest":album}))?;
    until("uploaded", &|s| s["tasks"][0]["state"] == "done")?;
    let listed = browse(33, json!(device), json!({"do":"list","path":album}))?["result"].clone();
    assert_eq!((&listed["entries"][0]["name"], &listed["entries"][0]["size"], &listed["files"]), (&json!("照片.jpg"), &json!(700_000), &json!(true)));

    // 下载回原处：先问同名，选保留两者
    run(json!({"do":"add","upload":false,"items":item(&album),"dest":near}))?;
    let asked = until("asked", &|s| s["conflict"].is_object())?["conflict"].clone();
    assert_eq!((&asked["upload"], &asked["existing"]["size"]), (&json!(false), &json!(700_000)));
    run(json!({"do":"resolve","conflict":asked["id"],"decision":"keep_both","always":false}))?;
    let done = until("downloaded", &|s| s["tasks"][1]["state"] == "done")?;
    assert_eq!(done["tasks"][1]["local"], json!(near.join("照片 (1).jpg")));
    let local = browse(34, json!(null), json!({"do":"list","path":near}))?;
    assert_eq!(local["result"]["entries"].as_array().unwrap().len(), 2);

    // 两侧各自管理文件：复制出副本、改名、整个文件夹删除
    std::fs::create_dir(near.join("旅行"))?;
    std::fs::write(near.join("旅行/一.txt"), "1")?;
    std::fs::create_dir(far.join("旅行"))?;
    std::fs::write(far.join("旅行/一.txt"), "1")?;
    for (id, target, root) in [(40, json!(null), &near), (50, json!(device), &far)] {
        let copied = browse(id, target.clone(), json!({"do":"copy","dir":root,"names":["旅行","没有"],"to":root}))?;
        assert_eq!((&copied["result"]["done"], &copied["result"]["failed"]), (&json!(1), &json!(1)), "{copied}");
        assert!(copied["result"]["reason"].is_string());
        assert_eq!(std::fs::read(root.join("旅行 - 副本/一.txt"))?, b"1");

        let renamed = browse(id + 1, target.clone(), json!({"do":"rename","dir":root,"name":"旅行 - 副本","to":"夏天"}))?;
        assert_eq!(renamed["kind"], "done", "{renamed}");
        let taken = browse(id + 2, target.clone(), json!({"do":"rename","dir":root,"name":"夏天","to":"旅行"}))?;
        assert_eq!(taken["kind"], "error");

        let removed = browse(id + 3, target.clone(), json!({"do":"remove","dir":root,"names":["夏天"]}))?;
        assert_eq!(removed["result"], json!({"done":1,"failed":0,"reason":null}));
        assert!(!root.join("夏天").exists() && root.join("旅行/一.txt").exists());
        // 名字里不能带路径
        let escaped = browse(id + 4, target, json!({"do":"remove","dir":root.join("旅行"),"names":["../旅行"]}))?;
        assert_eq!(escaped["result"]["failed"], 1);
        assert!(root.join("旅行/一.txt").exists());
    }

    run(json!({"do":"close"}))?;
    assert!(run(json!({"do":"pause","id":null})).is_err());
    run(json!({"do":"open","name":"Android"}))?;
    let past = until("history", &|s| s["tasks"].as_array().is_some_and(|t| t.len() == 2))?;
    assert_eq!(past["tasks"][0]["past"], true);
    // 取消配对时一起清掉
    core.request(Request::Forget { device: device.clone() })?;
    let saved = dir.path().join("client/files").join(format!("{device}.json"));
    for _ in 0..100 {
        if !saved.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!saved.exists());
    Ok(())
}

/// 任务自己崩了也要给界面一个结果，不然会一直停在“连接中”。
#[test]
fn a_crashed_task_still_reports_an_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let core = Core::open(dir.path().to_owned())?;
    let job = Arc::new(crate::Job {
        cancel: Default::default(),
        events: Default::default(),
        exclusive: false,
        media: None,
        tickets: Default::default(),
    });
    let task = core.runtime.spawn(crate::finish(job.clone(), async { panic!("任务崩溃") }));
    let _ = core.runtime.block_on(task);
    let event = job.events.next().expect("崩溃后没有任何结果");
    assert_eq!(event["kind"], "error");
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
