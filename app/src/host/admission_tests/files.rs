//! 文件传输的端到端测试：真实的被控端循环 + 主控端的会话，局域网直连。
use super::*;
use crate::files::link::{Env, FileSession, LinkState};
use file_transfer::{Direction, TaskState, queue::Item};
use stream_proto::courtesy::Mode;
use iroh::address_lookup::memory::MemoryLookup;
use peerlink::{path::{Paths, Use}, tunnel};
use std::{net::SocketAddr, path::Path};
use stream_proto::read_control;
use stream_proto::discovery::{FoundHost, LanHint, connect_files_candidate};

fn session(client: &Arc<Hooks>, host: iroh::EndpointId, lan: Option<SocketAddr>) -> Arc<FileSession> {
    session_on(client, host, lan, &Default::default())
}

fn session_on(client: &Arc<Hooks>, host: iroh::EndpointId, lan: Option<SocketAddr>, paths: &Arc<Paths>) -> Arc<FileSession> {
    let (hooks, paths) = (client.clone(), paths.clone());
    let env = Env {
        dial: Box::new(move |sink| {
            let (client, paths) = (hooks.clone(), paths.clone());
            Box::pin(async move {
                let hint = lan.and_then(|addr| {
                    let found = [FoundHost {
                        name: "host".into(), device_id: host.to_string(), addrs: vec![addr], platform: String::new(),
                    }];
                    LanHint::find(&found, &host.to_string(), Instant::now())
                });
                let id = host.to_string();
                let candidate = async move {
                    anyhow::ensure!(hint.is_some(), "no LAN");
                    connect_files_candidate(&id, hint).await
                };
                let signaling = async {
                    match client.signal.get().cloned() {
                        Some(ep) => Ok(ep),
                        None => anyhow::bail!("no signaling"),
                    }
                };
                let transport = stream_proto::file_transport_config();
                let dial = tunnel::connect_files(&client.store, host, "controller", candidate, signaling, transport.clone(), &sink);
                paths.connect(host, Use::Files, transport, dial).await
            })
        }),
        traffic: Box::new(|| Mode::Free),
        state_file: client.store.dir().join("files").join("host.json"),
    };
    FileSession::open(tokio::runtime::Handle::current(), env)
}

async fn until(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(secs), async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

fn item(path: &Path) -> Item {
    Item {
        path: path.to_string_lossy().into_owned(),
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        dir: path.is_dir(),
        size: path.metadata().map_or(0, |m| m.len()),
    }
}

struct Pair {
    host: Arc<Hooks>,
    client: Arc<Hooks>,
    id: iroh::EndpointId,
}

fn paired() -> Pair {
    // 锁屏策略不允许无人值守接入时也一样：配对过就能传文件
    let (host, client) = (Hooks::new(true), Hooks::new(false));
    let id = host.store.secret_key().unwrap().public();
    host.store.add_device("client", client.store.secret_key().unwrap().public()).unwrap();
    client.store.add_device("host", id).unwrap();
    Pair { host, client, id }
}

/// 双向各传一个目录，内容一致。
async fn exchange(session: &FileSession, root: &Path) {
    let (near, far) = (root.join("near"), root.join("far"));
    std::fs::create_dir_all(near.join("上传/子目录")).unwrap();
    std::fs::create_dir_all(&far).unwrap();
    let data: Vec<u8> = (0..3_000_000u32).map(|n| ((n * 7) >> 3) as u8).collect();
    std::fs::write(near.join("上传/子目录/大.bin"), &data).unwrap();
    std::fs::write(near.join("上传/空.txt"), b"").unwrap();
    let queue = session.queue();
    let before = queue.snapshot().tasks.len();
    let finished = |n: usize| {
        let tasks = queue.snapshot().tasks;
        assert!(!tasks.iter().any(|t| matches!(t.state, TaskState::Failed(_))), "{tasks:?}");
        tasks.iter().filter(|t| t.state == TaskState::Done).count() == n
    };
    queue.add(Direction::Upload, vec![item(&near.join("上传"))], &far.to_string_lossy());
    until("upload", 20, || finished(before + 1)).await;
    assert_eq!(std::fs::read(far.join("上传/子目录/大.bin")).unwrap(), data);
    assert!(far.join("上传/空.txt").exists());

    let back = root.join("back");
    std::fs::create_dir(&back).unwrap();
    queue.add(Direction::Download, vec![item(&far.join("上传"))], &back.to_string_lossy());
    until("download", 20, || finished(before + 2)).await;
    assert_eq!(std::fs::read(back.join("上传/子目录/大.bin")).unwrap(), data);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_need_pairing_only_and_never_take_a_controller_slot() {
    let Pair { host, client, id } = paired();
    // 现在不能看屏幕（比如 Mac 没有录屏授权）也不影响传文件
    host.closed.store(true, Ordering::Relaxed);
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let cancel = CancellationToken::new();
    let slots = Arc::new(Slots::new(test_lease(&host, "Files")));
    let service = tokio::spawn(serve(host.clone(), cancel.clone(), slots.clone(), Some(server), local_files(), |_| {
        panic!("files never start a video pipeline")
    }));

    // 没配对的设备连不上，也不弹窗
    let stranger = Hooks::new(false);
    stranger.store.add_device("host", id).unwrap();
    let refused = session(&stranger, id, Some(addr));
    until("refusal", 10, || matches!(refused.state(), LinkState::Lost { .. })).await;
    refused.close().await;
    assert_eq!(host.prompts.load(Ordering::Relaxed), 0);

    let files = session(&client, id, Some(addr));
    until("connected", 10, || files.state() == LinkState::Connected).await;
    assert!(files.places().is_some_and(|p| !p.places.is_empty()));
    let root = host.store.dir().join("exchange");
    exchange(&files, &root).await;
    let far = root.join("far").to_string_lossy().into_owned();
    let made = files.mkdir(far.clone(), "新建".into()).await.unwrap();
    assert!(Path::new(&made).is_dir());
    let listing = files.list(far.clone()).await.unwrap();
    assert_eq!(listing.access, Some(file_transfer::DirAccess::WRITABLE));
    let names: Vec<_> = listing.entries.into_iter().map(|e| e.name).collect();
    assert!(names.contains(&"新建".into()) && names.contains(&"上传".into()), "{names:?}");
    // 改名、复制、删除都在对方电脑上做
    files.rename(far.clone(), "新建".into(), "改过".into()).await.unwrap();
    let both = || vec!["改过".to_owned(), "上传".to_owned()];
    assert_eq!(files.copy(false, far.clone(), both(), far.clone()).await.unwrap().done, 2);
    assert!(Path::new(&far).join("上传 - 副本/子目录/大.bin").exists() && !files.copying());
    assert_eq!(files.remove(far.clone(), both()).await.unwrap().done, 2);
    let mut names: Vec<_> = files.list(far.clone()).await.unwrap().entries.into_iter().map(|e| e.name).collect();
    names.sort();
    assert_eq!(names, ["上传 - 副本", "改过 - 副本"]);
    assert!(slots.is_empty());
    assert!(matches!(*host.status.lock().unwrap(), HostStatus::Listening { .. }));

    // 对方取消配对：几秒内断开，说明原因，也不能再连上
    host.store.remove_devices_at(&[(client.store.secret_key().unwrap().public(), None)]).unwrap();
    until("revoked", 8, || matches!(files.state(), LinkState::Lost { ref reason, .. } if reason.contains("取消"))).await;
    until("no way back", 20, || matches!(files.state(), LinkState::Lost { retrying: false, .. })).await;
    files.close().await;
    cancel.cancel();
    timeout_join(service).await;
}

/// 被控端停下时会话显示断开；重新开始后自动接上，中断的任务由用户继续并从断点接着传。
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_host_is_rejoined_and_the_task_continues() {
    let Pair { host, client, id } = paired();
    let bind = |addr: SocketAddr| LanServer::bind(addr).unwrap();
    let server = bind("127.0.0.1:0".parse().unwrap());
    let addr = server.local_addr();
    let run = |server| {
        let cancel = CancellationToken::new();
        let slots = Arc::new(Slots::new(test_lease(&host, "Rejoin")));
        (cancel.clone(), tokio::spawn(serve(host.clone(), cancel, slots, Some(server), local_files(), |_| unreachable!())))
    };
    let (cancel, service) = run(server);
    let files = session(&client, id, Some(addr));
    until("connected", 10, || files.state() == LinkState::Connected).await;
    let root = host.store.dir().join("resume");
    std::fs::create_dir_all(root.join("far")).unwrap();
    let source = root.join("big.bin");
    let data: Vec<u8> = (0..120_000_000u32).map(|n| (n >> 5) as u8).collect();
    std::fs::write(&source, &data).unwrap();
    files.queue().add(Direction::Upload, vec![item(&source)], &root.join("far").to_string_lossy());
    let task = || files.queue().snapshot().tasks[0].clone();
    until("some progress", 20, || task().done > 4_000_000).await;
    cancel.cancel();
    timeout_join(service).await;
    until("interrupted", 20, || matches!(files.state(), LinkState::Lost { .. })).await;
    until("task stops", 5, || task().state == TaskState::Interrupted).await;

    let (cancel, service) = run(bind(addr));
    until("rejoined", 20, || files.state() == LinkState::Connected).await;
    assert_eq!(task().state, TaskState::Interrupted, "only the user continues a task");
    files.resume_all();
    until("finished", 40, || task().state == TaskState::Done).await;
    assert!(!task().restarted);
    assert_eq!(std::fs::read(root.join("far/big.bin")).unwrap(), data);
    files.close().await;
    let saved = std::fs::read(client.store.dir().join("files/host.json")).unwrap();
    let saved: file_transfer::queue::SavedQueue = serde_json::from_slice(&saved).unwrap();
    assert!(saved.tasks.is_empty() && saved.history.len() == 1, "only the finished record is kept");
    cancel.cancel();
    timeout_join(service).await;
}

/// 关掉会话时正在进行的本机复制会停下，并且等它清理完。
#[tokio::test(flavor = "multi_thread")]
async fn closing_waits_for_a_running_copy_to_clean_up() {
    let client = Hooks::new(false);
    let files = session(&client, client.store.secret_key().unwrap().public(), None);
    let root = client.store.dir().join("closing");
    std::fs::create_dir_all(root.join("大")).unwrap();
    std::fs::create_dir_all(root.join("to")).unwrap();
    for i in 0..60 {
        std::fs::write(root.join(format!("大/{i}.bin")), vec![i as u8; 8 << 20]).unwrap();
    }
    let path = |p: &Path| p.to_string_lossy().into_owned();
    let copy = tokio::spawn(files.copy(true, path(&root), vec!["大".into()], path(&root.join("to"))));
    until("copy started", 10, || std::fs::read_dir(root.join("to/大")).is_ok_and(|d| d.count() > 1)).await;
    assert!(files.copying());
    files.close().await;
    assert!(!root.join("to/大").exists() && !files.copying());
    assert!(copy.await.unwrap().is_err());
}

async fn timeout_join(service: tokio::task::JoinHandle<Result<()>>) {
    tokio::time::timeout(Duration::from_secs(10), service).await.expect("host did not stop").unwrap().unwrap();
}

/// 经信令打洞传文件，再在同一条线路上看画面，两样互不影响，也不再打洞。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "打洞要访问 STUN 服务器"]
async fn files_punch_through_signaling() {
    let Pair { host, client, id } = paired();
    let lookup = MemoryLookup::new();
    recovery::signaling(&host, &lookup).await;
    recovery::signaling(&client, &lookup).await;
    let cancel = CancellationToken::new();
    let slots = Arc::new(Slots::new(test_lease(&host, "Punch")));
    let service = tokio::spawn(serve(host.clone(), cancel.clone(), slots.clone(), None, local_files(), |_| Arc::new(recovery::NoCapture)));
    let paths = Arc::new(Paths::default());
    let files = session_on(&client, id, None, &paths);
    until("connected", 30, || files.state() == LinkState::Connected).await;
    exchange(&files, &host.store.dir().join("punch")).await;

    let watch = || async {
        let no_punch = async { anyhow::bail!("must reuse the open path") };
        let tunnel = paths.connect(id, Use::Stream, stream_proto::stream_transport_config(), no_punch).await.unwrap();
        let (mut tx, mut rx) = tunnel.conn.open_bi().await.unwrap();
        write_control(&mut tx, &hello(PROTOCOL_VERSION, "client", vec![], false)).await.unwrap();
        assert!(matches!(read_control(&mut rx).await.unwrap(), ControlMessage::HostState { .. }));
        (tunnel, tx)
    };
    let (stream, _tx) = watch().await;
    until("controlled", 5, || !slots.is_empty()).await;
    stream.close().await;
    until("released", 5, || slots.is_empty()).await;
    assert_eq!(files.state(), LinkState::Connected);
    exchange(&files, &host.store.dir().join("after")).await;

    // 反过来：画面开着，文件窗口关了再开
    let (stream, _tx) = watch().await;
    files.close().await;
    let began = Instant::now();
    let files = session_on(&client, id, None, &paths);
    until("reused", 5, || files.state() == LinkState::Connected).await;
    eprintln!("reopened in {:?}", began.elapsed());
    assert!(stream.conn.close_reason().is_none());
    files.close().await;
    cancel.cancel();
    timeout_join(service).await;
}

/// 真的启动 `ggyc file-worker`，经命名管道读写。`GGYC_EXE` 是要用的程序。
#[cfg(target_os = "windows")]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "要先编好程序并设置 GGYC_EXE"]
async fn files_go_through_the_user_worker_process() {
    let Pair { host, client, id } = paired();
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let cancel = CancellationToken::new();
    let slots = Arc::new(Slots::new(test_lease(&host, "Worker")));
    let service = tokio::spawn(serve(host.clone(), cancel.clone(), slots, Some(server), Files::default(), |_| unreachable!()));
    let files = session(&client, id, Some(addr));
    until("connected", 20, || matches!(files.state(), LinkState::Connected | LinkState::Lost { .. })).await;
    assert_eq!(files.state(), LinkState::Connected);
    let root = host.store.dir().join("worker");
    exchange(&files, &root).await;

    let source = root.join("speed.bin");
    std::fs::write(&source, vec![7u8; 1 << 30]).unwrap();
    std::fs::create_dir(root.join("speed")).unwrap();
    let began = Instant::now();
    files.queue().add(Direction::Upload, vec![item(&source)], &root.join("speed").to_string_lossy());
    until("1 GB", 50, || files.queue().snapshot().tasks.last().unwrap().state == TaskState::Done).await;
    eprintln!("upload 1 GiB in {:?}, elevated={}", began.elapsed(), media_win::input::is_elevated());

    // 只修改本测试创建的目录。管理员运行测试时，普通令牌连列目录都不允许。
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::{Foundation::LocalFree, Security::{DACL_SECURITY_INFORMATION, SetFileSecurityW}};
    let restricted = root.join("只读");
    std::fs::create_dir(&restricted).unwrap();
    std::fs::write(restricted.join("样本"), b"fixture").unwrap();
    let elevated = media_win::input::is_elevated();
    let acl = if elevated {
        "D:P(A;;FA;;;SY)(A;;FA;;;BA)"
    } else {
        "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;AU)"
    };
    let protect = |p: &Path| {
        let wide: Vec<_> = p.as_os_str().encode_wide().chain(Some(0)).collect();
        let security = crate::agent::security_attributes(acl).unwrap();
        unsafe {
            let ok = SetFileSecurityW(wide.as_ptr(), DACL_SECURITY_INFORMATION, security.lpSecurityDescriptor);
            LocalFree(security.lpSecurityDescriptor);
            assert_ne!(ok, 0);
        }
    };
    if elevated {
        // 普通令牌即使能穿过上级目录，也不能单独打开文件读取。
        protect(&restricted.join("样本"));
    }
    protect(&restricted);
    let path = restricted.to_string_lossy().into_owned();
    let listed = files.list(path.clone()).await.unwrap();
    assert!(listed.access.unwrap().read_only() && listed.entries[0].name == "样本");
    let denied = |failure: file_transfer::Failure| {
        assert_eq!(failure.code, file_transfer::Code::Denied);
        assert!(failure.message.contains(file_transfer::fs::READ_ONLY), "{failure:?}");
    };
    denied(files.mkdir(path.clone(), "无法创建".into()).await.unwrap_err());
    denied(files.rename(path.clone(), "样本".into(), "无法修改".into()).await.unwrap_err());
    let removed = files.remove(path.clone(), vec!["样本".into()]).await.unwrap();
    assert_eq!((removed.done, removed.failed), (0, 1));
    denied(removed.reason.unwrap());
    let to = root.join("back");
    assert_eq!(files.copy(false, path.clone(), vec!["样本".into()], to.to_string_lossy().into_owned()).await.unwrap().done, 1);
    assert_eq!(std::fs::read(to.join("样本")).unwrap(), b"fixture");
    let input = to.join("传入");
    std::fs::write(&input, b"new").unwrap();
    for local in [true, false] {
        let pasted = files.copy(local, to.to_string_lossy().into_owned(), vec!["传入".into()], path.clone()).await.unwrap();
        assert_eq!((pasted.done, pasted.failed), (0, 1));
        denied(pasted.reason.unwrap());
    }

    // 绕过界面直接把任务送进队列，实际接收端也必须拒绝写入。
    let queue = files.queue();
    let latest = || queue.snapshot().tasks.last().unwrap().state.clone();
    for direction in [Direction::Upload, Direction::Download] {
        queue.add(direction, vec![item(&input)], &path);
        until("denied transfer", 10, || !latest().can_pause()).await;
        let state = latest();
        assert!(matches!(&state, TaskState::Failed(why) if why.contains(file_transfer::fs::READ_ONLY)), "{state:?}");
    }
    assert_eq!(std::fs::read_dir(&restricted).unwrap().count(), 1, "只读目录中不应留下临时文件");
    assert_eq!(std::fs::read(restricted.join("样本")).unwrap(), b"fixture");
    let download = root.join("普通目录");
    std::fs::create_dir(&download).unwrap();
    queue.add(Direction::Download, vec![item(&restricted.join("样本"))], &download.to_string_lossy());
    until("download read-only file", 10, || !latest().can_pause()).await;
    assert_eq!(latest(), TaskState::Done);
    assert_eq!(std::fs::read(download.join("样本")).unwrap(), b"fixture");
    files.close().await;
    cancel.cancel();
    timeout_join(service).await;
}
