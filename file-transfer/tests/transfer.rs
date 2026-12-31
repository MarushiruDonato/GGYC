//! 主控端队列和被控端服务通过内存里的字节流对接，走完整的协议和真实的文件。

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use file_transfer::{
    Direction, FileServer, Outcome, Queue, Remote, TaskState,
    proto::{Code, STREAM_OP, TaskRoot},
    queue::{Decision, Item, SavedQueue, TaskView},
};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("ggyc-files-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn sub(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 一台“对方电脑”：可以断线，也可以限制每条流能传多少字节后卡住。
#[derive(Clone)]
struct Peer {
    server: Arc<FileServer>,
    link: Arc<Mutex<tokio_util::sync::CancellationToken>>,
    /// 所有流合计还能传的字节数，用完就卡住
    budget: Arc<AtomicU64>,
}

impl Peer {
    fn new() -> Self {
        Self {
            server: Arc::default(),
            link: Arc::default(),
            budget: Arc::new(AtomicU64::new(u64::MAX)),
        }
    }

    fn remote(&self) -> Remote {
        let peer = self.clone();
        *peer.link.lock() = Default::default();
        Remote::new(
            move || {
                let (peer, link) = (peer.clone(), peer.link.lock().clone());
                Box::pin(async move {
                    if link.is_cancelled() {
                        return Err(std::io::ErrorKind::ConnectionReset.into());
                    }
                    let (near, wire_a) = tokio::io::duplex(64 * 1024);
                    let (wire_b, far) = tokio::io::duplex(64 * 1024);
                    tokio::spawn(async move {
                        let (mut ar, mut aw) = tokio::io::split(wire_a);
                        let (mut br, mut bw) = tokio::io::split(wire_b);
                        tokio::select! {
                            _ = link.cancelled() => {}
                            _ = pump(&mut ar, &mut bw, &peer.budget) => {}
                            _ = pump(&mut br, &mut aw, &peer.budget) => {}
                        }
                    });
                    let server = peer.server.clone();
                    tokio::spawn(async move {
                        let (mut rx, tx) = tokio::io::split(far);
                        assert_eq!(rx.read_u8().await.unwrap(), STREAM_OP);
                        let _ = server.serve_stream(rx, tx).await;
                    });
                    let (rx, tx) = tokio::io::split(near);
                    Ok((Box::new(rx) as _, Box::new(tx) as _))
                })
            },
        )
    }

    fn disconnect(&self) {
        self.link.lock().cancel();
    }
}

async fn pump(rx: &mut (impl AsyncReadExt + Unpin), tx: &mut (impl AsyncWriteExt + Unpin), budget: &AtomicU64) {
    let mut buf = vec![0u8; 16 * 1024];
    while let Ok(n @ 1..) = rx.read(&mut buf).await {
        while budget.try_update(Ordering::SeqCst, Ordering::SeqCst, |b| b.checked_sub(n as u64)).is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if tx.write_all(&buf[..n]).await.is_err() {
            // 和被控端的转发一样：一侧先结束时，它留下的答复要转发完
            std::future::pending::<()>().await;
        }
    }
}

fn queue() -> (Queue, Arc<Mutex<SavedQueue>>) {
    let saved = Arc::new(Mutex::new(SavedQueue::default()));
    let sink = saved.clone();
    (Queue::new(tokio::runtime::Handle::current(), SavedQueue::default(), move |s| *sink.lock() = s.clone()), saved)
}

fn item(path: &Path) -> Item {
    let meta = path.metadata().unwrap();
    Item {
        path: path.to_str().unwrap().into(),
        name: path.file_name().unwrap().to_str().unwrap().into(),
        dir: meta.is_dir(),
        size: if meta.is_dir() { 0 } else { meta.len() },
    }
}

fn data(len: usize, seed: u8) -> Vec<u8> {
    // 压不动，这样预算用掉多少就是传了多少
    let mut out = vec![0; len];
    blake3::Hasher::new().update(&[seed]).finalize_xof().fill(&mut out);
    out
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..2000 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("等不到：{what}");
}

fn first(q: &Queue) -> TaskView {
    q.snapshot().tasks[0].clone()
}

async fn wait_state(q: &Queue, state: TaskState) -> TaskView {
    let seen = q.clone();
    for _ in 0..2000 {
        if first(&seen).state == state {
            return first(q);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("等不到 {state:?}，现在是 {:?}", first(q));
}

fn visible(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread")]
async fn folders_go_both_ways_with_empty_ones_and_times() {
    let dir = Dir::new();
    let (src, dst, back) = (dir.sub("源"), dir.sub("dst"), dir.sub("back"));
    let tree = src.join("资料 夹");
    std::fs::create_dir_all(tree.join("空的/更深")).unwrap();
    std::fs::create_dir_all(tree.join("a")).unwrap();
    std::fs::write(tree.join("a/空文件.txt"), b"").unwrap();
    std::fs::write(tree.join("a/大的.bin"), data(9_000_000, 7)).unwrap();
    for i in 0..60 {
        std::fs::write(tree.join(format!("{i}.txt")), data(i * 100, i as u8)).unwrap();
    }
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    std::fs::File::options().write(true).open(tree.join("5.txt")).unwrap().set_modified(old).unwrap();

    let (q, saved) = queue();
    q.set_remote(Some(Peer::new().remote()));
    q.add(Direction::Upload, vec![item(&tree)], dst.to_str().unwrap());
    let task = wait_state(&q, TaskState::Done).await;
    assert_eq!((task.files_done, task.files_total, task.done), (62, 62, task.total));
    q.clear_finished();
    q.add(Direction::Download, vec![item(&dst.join("资料 夹"))], back.to_str().unwrap());
    wait_state(&q, TaskState::Done).await;

    let out = back.join("资料 夹");
    assert!(out.join("空的/更深").is_dir());
    assert_eq!(std::fs::read(out.join("a/大的.bin")).unwrap(), data(9_000_000, 7));
    assert_eq!(out.join("a/空文件.txt").metadata().unwrap().len(), 0);
    assert_eq!(out.join("5.txt").metadata().unwrap().modified().unwrap(), old);
    assert_eq!(visible(&out), visible(&tree));
    until("存盘", || saved.lock().tasks.is_empty()).await;
}

/// 安卓选择器给的文件没有路径，每次都通过系统重新打开。
#[tokio::test(flavor = "multi_thread")]
async fn files_without_a_path_are_opened_through_the_system() {
    let dir = Dir::new();
    let (src, dst) = (dir.sub("src"), dir.sub("dst"));
    let file = src.join("1.bin");
    std::fs::write(&file, data(3_000_000, 9)).unwrap();
    let real = file.clone();
    file_transfer::fs::set_source_opener(move |uri| match uri {
        "content://media/picker/1" => std::fs::File::open(&real),
        _ => Err(std::io::ErrorKind::PermissionDenied.into()),
    });
    let picked = |id: u32| Item { path: format!("content://media/picker/{id}"), name: format!("照片{id}.jpg"), dir: false, size: 0 };
    let (q, _) = queue();
    q.set_remote(Some(Peer::new().remote()));
    q.add(Direction::Upload, vec![picked(1)], dst.to_str().unwrap());
    assert_eq!(wait_state(&q, TaskState::Done).await.total, 3_000_000);
    assert_eq!(std::fs::read(dst.join("照片1.jpg")).unwrap(), data(3_000_000, 9));

    q.clear_finished();
    q.add(Direction::Upload, vec![picked(2)], dst.to_str().unwrap());
    // 授权没了：说明原因，不把内部地址显示给用户
    until("a failure", || first(&q).state.can_resume()).await;
    assert_eq!(first(&q).state, TaskState::Failed("所选的文件 没有访问权限".into()));
    // 对方不能借这种地址读文件
    let raw = "content://media/picker/1";
    let peer = Peer::new().remote();
    assert!(peer.begin("t", TaskRoot::Read { path: raw.into() }).await.is_err());
}

/// 断线、换一个队列（重启程序）、再继续：从断点接着传，两个方向都一样。
#[tokio::test(flavor = "multi_thread")]
async fn interrupted_transfers_resume_after_a_restart() {
    for direction in [Direction::Upload, Direction::Download] {
        let dir = Dir::new();
        let (src, dst) = (dir.sub("src"), dir.sub("dst"));
        let file = src.join("big.bin");
        std::fs::write(&file, data(6_000_000, 1)).unwrap();
        let peer = Peer::new();
        let (q, saved) = queue();
        peer.budget.store(3_000_000, Ordering::SeqCst);
        q.set_remote(Some(peer.remote()));
        q.add(direction, vec![item(&file)], dst.to_str().unwrap());
        until("预算用完", || peer.budget.load(Ordering::SeqCst) < 20_000).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        peer.disconnect();
        wait_state(&q, TaskState::Interrupted).await;
        q.shutdown().await;
        // 没传完的不会以正式名字出现
        assert!(!dst.join("big.bin").exists());

        let saved = saved.lock().clone();
        assert_eq!(saved.tasks.len(), 1);
        let json = serde_json::to_string(&saved).unwrap();
        let q = Queue::new(tokio::runtime::Handle::current(), serde_json::from_str(&json).unwrap(), |_| {});
        assert_eq!(first(&q).state, TaskState::Paused);
        // 剩下的预算不够从头再传一遍
        peer.budget.store(4_000_000, Ordering::SeqCst);
        q.set_remote(Some(peer.remote()));
        assert_eq!(first(&q).state, TaskState::Paused);
        q.resume_all();
        let task = wait_state(&q, TaskState::Done).await;
        assert!(!task.restarted);
        assert_eq!(std::fs::read(dst.join("big.bin")).unwrap(), data(6_000_000, 1));
        assert_eq!(visible(&dst), ["big.bin"]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_source_starts_over_with_a_notice() {
    let dir = Dir::new();
    let (src, dst) = (dir.sub("src"), dir.sub("dst"));
    let file = src.join("a.bin");
    std::fs::write(&file, data(6_000_000, 1)).unwrap();
    let peer = Peer::new();
    let (q, _) = queue();
    peer.budget.store(3_000_000, Ordering::SeqCst);
    q.set_remote(Some(peer.remote()));
    q.add(Direction::Upload, vec![item(&file)], dst.to_str().unwrap());
    until("预算用完", || peer.budget.load(Ordering::SeqCst) < 20_000).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    q.pause_all();
    wait_state(&q, TaskState::Paused).await;
    std::fs::write(&file, data(5_000_000, 2)).unwrap();
    peer.budget.store(u64::MAX, Ordering::SeqCst);
    q.resume_all();
    let task = wait_state(&q, TaskState::Done).await;
    assert!(task.restarted);
    assert_eq!(q.take_notices().len(), 1);
    assert_eq!(std::fs::read(dst.join("a.bin")).unwrap(), data(5_000_000, 2));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_removes_the_partial_file_even_after_reconnecting() {
    for (direction, offline) in [(Direction::Upload, false), (Direction::Upload, true), (Direction::Download, false)] {
        let dir = Dir::new();
        let (src, dst) = (dir.sub("src"), dir.sub("dst"));
        let file = src.join("a.bin");
        std::fs::write(&file, data(6_000_000, 1)).unwrap();
        let peer = Peer::new();
        let (q, saved) = queue();
        peer.budget.store(2_000_000, Ordering::SeqCst);
        q.set_remote(Some(peer.remote()));
        q.add(direction, vec![item(&file)], dst.to_str().unwrap());
        until("预算用完", || peer.budget.load(Ordering::SeqCst) < 20_000).await;
        assert_eq!(visible(&dst).len(), 1);
        if offline {
            peer.disconnect();
            q.set_remote(None);
            wait_state(&q, TaskState::Interrupted).await;
        }
        peer.budget.store(u64::MAX, Ordering::SeqCst);
        q.cancel_all();
        wait_state(&q, TaskState::Cancelled).await;
        if offline {
            until("记下待清理", || saved.lock().discards.len() == 1).await;
            q.set_remote(Some(peer.remote()));
        }
        until("清掉未完成部分", || visible(&dst).is_empty()).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn same_names_ask_and_follow_the_answer() {
    for (decision, names) in [
        (Decision::Skip, vec!["a.txt"]),
        (Decision::KeepBoth, vec!["a (1).txt", "a.txt"]),
        (Decision::Overwrite, vec!["a.txt"]),
    ] {
        let dir = Dir::new();
        let (src, dst) = (dir.sub("src"), dir.sub("dst"));
        std::fs::write(src.join("a.txt"), b"new content").unwrap();
        std::fs::write(dst.join("a.txt"), b"old").unwrap();
        let (q, _) = queue();
        q.set_remote(Some(Peer::new().remote()));
        q.add(Direction::Upload, vec![item(&src.join("a.txt"))], dst.to_str().unwrap());
        until("询问", || q.snapshot().conflict.is_some()).await;
        let conflict = q.snapshot().conflict.unwrap();
        assert_eq!((conflict.source.size, conflict.existing.size), (11, 3));
        q.resolve(conflict.id, decision, false);
        if decision == Decision::Skip {
            // 什么也没传，不留记录
            until("记录去掉", || q.snapshot().tasks.is_empty()).await;
        } else {
            wait_state(&q, TaskState::Done).await;
        }
        assert_eq!(visible(&dst), names);
        let kept = std::fs::read(dst.join("a.txt")).unwrap();
        assert_eq!(kept, if decision == Decision::Overwrite { &b"new content"[..] } else { b"old" });
    }
}

/// 目标位置的旧文件大小和修改时间都和来源一样，内容不同：看起来像上次已经传完。
fn look_alike(dir: &Dir) -> (PathBuf, PathBuf) {
    let (src, dst) = (dir.sub("src").join("a.bin"), dir.sub("dst"));
    std::fs::write(&src, data(6_000_000, 1)).unwrap();
    std::fs::write(dst.join("a.bin"), data(6_000_000, 2)).unwrap();
    let time = src.metadata().unwrap().modified().unwrap();
    std::fs::File::options().write(true).open(dst.join("a.bin")).unwrap().set_modified(time).unwrap();
    (src, dst)
}

/// 选了覆盖或保留两者，传到一半暂停再继续（或者重启程序再继续）：从断点接着传完，不能把旧文件当成已经传完的。
#[tokio::test(flavor = "multi_thread")]
async fn pausing_after_answering_does_not_mistake_the_old_file_for_the_new_one() {
    for direction in [Direction::Upload, Direction::Download] {
        for (decision, restart) in [(Decision::Overwrite, false), (Decision::Overwrite, true), (Decision::KeepBoth, false)] {
            let dir = Dir::new();
            let (file, dst) = look_alike(&dir);
            let peer = Peer::new();
            let (mut q, saved) = queue();
            peer.budget.store(3_000_000, Ordering::SeqCst);
            q.set_remote(Some(peer.remote()));
            q.add(direction, vec![item(&file)], dst.to_str().unwrap());
            until("询问", || q.snapshot().conflict.is_some()).await;
            q.resolve(q.snapshot().conflict.unwrap().id, decision, false);
            until("预算用完", || peer.budget.load(Ordering::SeqCst) < 20_000).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            q.pause_all();
            wait_state(&q, TaskState::Paused).await;
            assert_eq!(std::fs::read(dst.join("a.bin")).unwrap(), data(6_000_000, 2));
            if restart {
                q.shutdown().await;
                let json = serde_json::to_string(&*saved.lock()).unwrap();
                q = Queue::new(tokio::runtime::Handle::current(), serde_json::from_str(&json).unwrap(), |_| {});
                q.set_remote(Some(peer.remote()));
            }
            // 不够从头再传一遍
            peer.budget.store(4_000_000, Ordering::SeqCst);
            q.resume_all();
            assert!(!wait_state(&q, TaskState::Done).await.restarted);
            let (new, old) = (data(6_000_000, 1), data(6_000_000, 2));
            if decision == Decision::Overwrite {
                assert_eq!(visible(&dst), ["a.bin"]);
                assert!(std::fs::read(dst.join("a.bin")).unwrap() == new, "{direction:?} 重启 {restart}");
            } else {
                assert_eq!(visible(&dst), ["a (1).bin", "a.bin"]);
                assert!(std::fs::read(dst.join("a (1).bin")).unwrap() == new);
                assert!(std::fs::read(dst.join("a.bin")).unwrap() == old);
            }
        }
    }
}

/// 重启后，还没轮到的文件碰巧和目标位置的旧文件大小、时间都相同：内容不同就要问用户，不能当成传完了；
/// 内容相同说明上次已经传完，不用再传。
#[tokio::test(flavor = "multi_thread")]
async fn after_a_restart_only_identical_files_count_as_sent() {
    for direction in [Direction::Upload, Direction::Download] {
        for same in [false, true] {
            let dir = Dir::new();
            let (file, dst) = look_alike(&dir);
            if same {
                let time = file.metadata().unwrap().modified().unwrap();
                std::fs::write(dst.join("a.bin"), data(6_000_000, 1)).unwrap();
                std::fs::File::options().write(true).open(dst.join("a.bin")).unwrap().set_modified(time).unwrap();
            }
            // 还没连上就退出，一个文件也没开始传
            let (q, saved) = queue();
            q.add(direction, vec![item(&file)], dst.to_str().unwrap());
            q.shutdown().await;
            let json = serde_json::to_string(&*saved.lock()).unwrap();
            let q = Queue::new(tokio::runtime::Handle::current(), serde_json::from_str(&json).unwrap(), |_| {});
            let peer = Peer::new();
            if same {
                // 不够传一遍
                peer.budget.store(1_000_000, Ordering::SeqCst);
            }
            q.set_remote(Some(peer.remote()));
            q.resume_all();
            if !same {
                until("询问", || q.snapshot().conflict.is_some()).await;
                assert_eq!(std::fs::read(dst.join("a.bin")).unwrap(), data(6_000_000, 2));
                q.resolve(q.snapshot().conflict.unwrap().id, Decision::Overwrite, false);
            }
            assert!(!wait_state(&q, TaskState::Done).await.restarted, "{direction:?} {same}");
            assert!(std::fs::read(dst.join("a.bin")).unwrap() == data(6_000_000, 1), "{direction:?} {same}");
            assert_eq!(visible(&dst), ["a.bin"]);
        }
    }
}

/// 还没回答就暂停：继续时要再问，不能当成已经传完。
#[tokio::test(flavor = "multi_thread")]
async fn pausing_before_answering_asks_again() {
    let dir = Dir::new();
    let (file, dst) = look_alike(&dir);
    let (q, _) = queue();
    q.set_remote(Some(Peer::new().remote()));
    q.add(Direction::Upload, vec![item(&file)], dst.to_str().unwrap());
    until("询问", || q.snapshot().conflict.is_some()).await;
    q.pause_all();
    wait_state(&q, TaskState::Paused).await;
    q.resume_all();
    until("再问一次", || q.snapshot().conflict.is_some()).await;
    q.resolve(q.snapshot().conflict.unwrap().id, Decision::Overwrite, false);
    wait_state(&q, TaskState::Done).await;
    assert!(std::fs::read(dst.join("a.bin")).unwrap() == data(6_000_000, 1));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_answer_can_cover_a_whole_folder() {
    let dir = Dir::new();
    let (src, dst) = (dir.sub("src/f"), dir.sub("dst"));
    std::fs::create_dir_all(dst.join("f")).unwrap();
    for i in 0..30 {
        std::fs::write(src.join(format!("{i}")), b"new!").unwrap();
        std::fs::write(dst.join(format!("f/{i}")), b"old").unwrap();
    }
    let (q, _) = queue();
    q.set_remote(Some(Peer::new().remote()));
    q.add(Direction::Download, vec![item(&src)], dst.to_str().unwrap());
    until("询问", || q.snapshot().conflict.is_some()).await;
    q.resolve(q.snapshot().conflict.unwrap().id, Decision::Overwrite, true);
    wait_state(&q, TaskState::Done).await;
    assert!((0..30).all(|i| std::fs::read(dst.join(format!("f/{i}"))).unwrap() == b"new!"));
}

#[tokio::test(flavor = "multi_thread")]
async fn skipped_files_do_not_count_as_sent() {
    let dir = Dir::new();
    let (src, dst) = (dir.sub("src/f"), dir.sub("dst"));
    std::fs::create_dir_all(dst.join("f")).unwrap();
    std::fs::write(src.join("a"), b"new!").unwrap();
    std::fs::write(src.join("b"), b"another").unwrap();
    std::fs::write(dst.join("f/a"), b"old").unwrap();
    let (q, _) = queue();
    q.set_remote(Some(Peer::new().remote()));
    q.add(Direction::Upload, vec![item(&src)], dst.to_str().unwrap());
    until("询问", || q.snapshot().conflict.is_some()).await;
    q.resolve(q.snapshot().conflict.unwrap().id, Decision::Skip, true);
    let task = wait_state(&q, TaskState::Done).await;
    assert_eq!((task.files_done, task.files_total, task.done, task.total), (1, 1, 7, 7));

    // 再发一次，两个都已经有了，全部跳过
    q.remove(task.id);
    q.add(Direction::Upload, vec![item(&src)], dst.to_str().unwrap());
    until("记录去掉", || q.snapshot().tasks.is_empty()).await;
    assert_eq!(std::fs::read(dst.join("f/a")).unwrap(), b"old");
}

/// 关窗后再打开，传完的记录还在，并且知道文件在本机哪里；没传过内容就取消的不留记录。
#[tokio::test(flavor = "multi_thread")]
async fn finished_records_are_kept_until_cleared() {
    let dir = Dir::new();
    let (src, dst) = (dir.sub("src"), dir.sub("dst"));
    std::fs::write(src.join("a.txt"), b"new content").unwrap();
    std::fs::write(dst.join("a.txt"), b"old").unwrap();
    let (q, saved) = queue();
    q.set_remote(Some(Peer::new().remote()));
    q.add(Direction::Download, vec![item(&src.join("a.txt"))], dst.to_str().unwrap());
    until("询问", || q.snapshot().conflict.is_some()).await;
    q.resolve(q.snapshot().conflict.unwrap().id, Decision::KeepBoth, false);
    let task = wait_state(&q, TaskState::Done).await;
    assert_eq!(q.local_path(task.id).unwrap(), dst.join("a (1).txt"));
    q.shutdown().await;

    let json = serde_json::to_string(&*saved.lock()).unwrap();
    let kept = saved.clone();
    let q = Queue::new(tokio::runtime::Handle::current(), serde_json::from_str(&json).unwrap(), move |s| *kept.lock() = s.clone());
    let again = first(&q);
    assert_eq!((&again.state, again.at, again.files_done, again.total), (&TaskState::Done, task.at, 1, 11));
    assert!(again.at > 0 && again.past && !task.past);
    assert_eq!(q.local_path(again.id).unwrap(), dst.join("a (1).txt"));

    q.add(Direction::Upload, vec![item(&src.join("a.txt"))], dst.to_str().unwrap());
    q.cancel_all();
    assert_eq!(q.snapshot().tasks.len(), 1);
    q.clear_finished();
    until("清空记录", || saved.lock().is_empty()).await;
}

/// 一次选几千个文件：加入、暂停、取消都不等磁盘，保存合并成几次，关窗时存下的是最新的。
#[tokio::test(flavor = "multi_thread")]
async fn thousands_of_files_do_not_wait_for_the_disk() {
    const FILES: usize = 5000;
    let (saves, saved) = (Arc::new(AtomicU64::new(0)), Arc::new(Mutex::new(SavedQueue::default())));
    let (count, sink) = (saves.clone(), saved.clone());
    let q = Queue::new(tokio::runtime::Handle::current(), SavedQueue::default(), move |s| {
        count.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        *sink.lock() = s.clone();
    });
    let items = || -> Vec<_> {
        (0..FILES).map(|n| Item { path: format!("C:\\src\\{n}"), name: n.to_string(), dir: false, size: 1 }).collect()
    };
    let began = std::time::Instant::now();
    q.add(Direction::Upload, items(), "D:\\dst");
    // 同样的不重复加
    q.add(Direction::Upload, items(), "D:\\dst");
    let tasks = q.snapshot().tasks;
    assert_eq!(tasks.len(), FILES);
    q.pause_all();
    for task in &tasks[..50] {
        q.cancel(task.id);
    }
    assert!(began.elapsed() < Duration::from_millis(1000), "{:?}", began.elapsed());
    q.shutdown().await;
    assert_eq!(saved.lock().tasks.len(), FILES - 50);
    assert!(saves.load(Ordering::SeqCst) <= 3);

    // 取消配对时删掉存盘文件，之后的变化不能再写出来
    q.stop_saving();
    let before = saves.load(Ordering::SeqCst);
    q.cancel_all();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(saves.load(Ordering::SeqCst), before);
}

/// 关窗时等写盘，不能卡住同一运行时上的其他任务。这里只有一个线程，卡住就看得出来。
#[tokio::test]
async fn closing_does_not_block_other_tasks_while_saving() {
    let q = Queue::new(tokio::runtime::Handle::current(), SavedQueue::default(), |_| {
        std::thread::sleep(Duration::from_millis(600));
    });
    let began = std::time::Instant::now();
    let other = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        began.elapsed()
    };
    let (_, waited) = tokio::join!(q.shutdown(), other);
    assert!(waited < Duration::from_millis(300), "{waited:?}");
    assert!(began.elapsed() >= Duration::from_millis(600), "要等存完才返回");
}

/// “文档”里有“我的音乐”这样禁止列目录的系统联接点，跳过它，不算失败。
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn system_links_inside_a_folder_are_skipped() {
    let run = |program: &str, args: &[&std::ffi::OsStr]| {
        let out = std::process::Command::new(program).args(args).output().unwrap();
        assert!(out.status.success(), "{program}: {out:?}");
    };
    let dir = Dir::new();
    let (docs, music, dst) = (dir.sub("文档"), dir.sub("音乐"), dir.sub("dst"));
    std::fs::write(docs.join("a.txt"), b"a").unwrap();
    std::fs::write(music.join("b.mp3"), b"b").unwrap();
    // 用户自己建的联接照常跟随
    for link in ["我的音乐", "自己的链接"] {
        run("cmd", &["/c".as_ref(), "mklink".as_ref(), "/J".as_ref(), docs.join(link).as_ref(), music.as_ref()]);
    }
    let link = docs.join("我的音乐");
    run("attrib", &["+h".as_ref(), "+s".as_ref(), link.as_ref(), "/l".as_ref()]);
    run("icacls", &[link.as_ref(), "/deny".as_ref(), "*S-1-1-0:(RD)".as_ref(), "/L".as_ref()]);
    let (q, _) = queue();
    q.set_remote(Some(Peer::new().remote()));
    q.add(Direction::Upload, vec![item(&docs)], dst.to_str().unwrap());
    until("传完", || first(&q).state.is_finished() || first(&q).state.can_resume()).await;
    let state = first(&q).state;
    run("icacls", &[link.as_ref(), "/remove:d".as_ref(), "*S-1-1-0".as_ref(), "/L".as_ref()]);
    assert_eq!(state, TaskState::Done);
    assert_eq!(visible(&dst.join("文档")), ["a.txt", "自己的链接"]);
    assert_eq!(std::fs::read(dst.join("文档/自己的链接/b.mp3")).unwrap(), b"b");
}

/// 能压缩的文件少走网络，传完内容不变。
#[tokio::test(flavor = "multi_thread")]
async fn compressible_files_use_less_bandwidth() {
    for direction in [Direction::Upload, Direction::Download] {
        let dir = Dir::new();
        let (src, dst) = (dir.sub("src"), dir.sub("dst"));
        let text = "同一句话重复很多遍，应该能压得很小。".repeat(80_000).into_bytes();
        std::fs::write(src.join("a.log"), &text).unwrap();
        let (peer, (q, _)) = (Peer::new(), queue());
        peer.budget.store(text.len() as u64 / 10, Ordering::SeqCst);
        q.set_remote(Some(peer.remote()));
        q.add(direction, vec![item(&src.join("a.log"))], dst.to_str().unwrap());
        let task = wait_state(&q, TaskState::Done).await;
        assert_eq!((task.done, task.total), (text.len() as u64, text.len() as u64));
        assert!(std::fs::read(dst.join("a.log")).unwrap() == text);
    }
}

/// 任务只能碰登记的范围。
#[tokio::test(flavor = "multi_thread")]
async fn a_task_cannot_leave_its_registered_root() {
    let dir = Dir::new();
    let src = dir.sub("src");
    std::fs::write(src.join("a.bin"), b"a").unwrap();
    std::fs::write(src.join("secret"), b"x").unwrap();
    let remote = Peer::new().remote();
    remote.begin("t", TaskRoot::Read { path: src.join("a.bin").to_str().unwrap().into() }).await.unwrap();
    assert!(remote.walk("t", src.join("a.bin").to_str().unwrap()).await.is_ok());
    for outside in [src.join("secret"), src.clone()] {
        assert_eq!(remote.walk("t", outside.to_str().unwrap()).await.unwrap_err().code, Code::Denied);
    }
    let parent_code = remote.walk("t", src.join("a.bin/../secret").to_str().unwrap()).await.unwrap_err().code;
    assert_eq!(parent_code, if cfg!(windows) { Code::Denied } else { Code::Invalid });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_single_bad_file_does_not_stop_the_folder() {
    let dir = Dir::new();
    let (src, dst) = (dir.sub("src/f"), dir.sub("dst"));
    for name in ["a", "b", "c"] {
        std::fs::write(src.join(name), name).unwrap();
    }
    // 目标位置是同名文件夹，这个文件写不进去
    std::fs::create_dir_all(dst.join("f/b")).unwrap();
    let (q, _) = queue();
    q.set_remote(Some(Peer::new().remote()));
    q.add(Direction::Upload, vec![item(&src)], dst.to_str().unwrap());
    until("结束", || matches!(first(&q).state, TaskState::Failed(_))).await;
    assert!(dst.join("f/a").is_file() && dst.join("f/c").is_file());
    std::fs::remove_dir(dst.join("f/b")).unwrap();
    q.resume_all();
    let task = wait_state(&q, TaskState::Done).await;
    assert_eq!((task.files_done, task.done), (3, 3));
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|n| (*n).to_owned()).collect()
}

#[test]
fn old_directory_batches_without_access_still_decode() {
    let batch: file_transfer::proto::Batch = serde_json::from_str(
        r#"{"entries":[{"name":"folder","dir":true}],"last":true}"#,
    ).unwrap();
    assert!(batch.access.is_none() && batch.entries[0].access.is_none());
    let place: file_transfer::proto::Place = serde_json::from_str(r#"{"label":"磁盘","path":"C:\\"}"#).unwrap();
    assert!(place.access.is_none());
    assert!(serde_json::to_value(place).unwrap().get("access").is_none());
}

#[test]
fn plain_items_are_sent_without_the_dimmed_field() {
    let old: file_transfer::proto::Entry = serde_json::from_str(r#"{"name":"旧版隐藏项","hidden":true}"#).unwrap();
    assert!(old.hidden && !old.dimmed);
    assert!(serde_json::to_value(old).unwrap().get("dimmed").is_none());
}

/// 和资源管理器打开“显示隐藏的项目”时一样，未传完的临时文件不列出。
#[cfg(windows)]
#[test]
fn hidden_items_are_listed_but_protected_system_files_are_not_shown() {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_SYSTEM, SetFileAttributesW,
    };
    let dir = Dir::new();
    let set = |name: &str, flags| {
        let wide: Vec<u16> = dir.0.join(name).as_os_str().encode_wide().chain([0]).collect();
        assert_ne!(unsafe { SetFileAttributesW(wide.as_ptr(), flags) }, 0);
    };
    std::fs::create_dir(dir.0.join("隐藏文件夹")).unwrap();
    for name in ["普通", "隐藏", "系统", "受保护", ".ggyc-0123456789abcdef.part"] {
        std::fs::write(dir.0.join(name), b"x").unwrap();
    }
    set("隐藏文件夹", FILE_ATTRIBUTE_HIDDEN);
    set("隐藏", FILE_ATTRIBUTE_HIDDEN);
    set("系统", FILE_ATTRIBUTE_SYSTEM);
    set("受保护", FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM);
    set(".ggyc-0123456789abcdef.part", FILE_ATTRIBUTE_HIDDEN);

    let mut seen: Vec<_> =
        file_transfer::fs::listing(&dir.0).unwrap().entries.into_iter().map(|e| (e.name, e.hidden, e.dimmed)).collect();
    seen.sort();
    let mut expected = vec![
        ("普通".to_owned(), false, false),
        ("隐藏".to_owned(), false, true),
        ("隐藏文件夹".to_owned(), false, true),
        ("系统".to_owned(), false, false),
        ("受保护".to_owned(), true, false),
    ];
    expected.sort();
    assert_eq!(seen, expected);
    set("受保护", FILE_ATTRIBUTE_NORMAL);
}

#[cfg(windows)]
#[path = "windows/access.rs"]
mod access;

#[tokio::test(flavor = "multi_thread")]
async fn copying_never_overwrites() {
    let dir = Dir::new();
    let (peer, home, away) = (Peer::new(), dir.sub("home"), dir.sub("away"));
    let remote = peer.remote();
    let (home_s, away_s) = (home.to_str().unwrap(), away.to_str().unwrap());
    std::fs::create_dir_all(home.join("相册.2026/空")).unwrap();
    std::fs::write(home.join("相册.2026/a.txt"), b"in folder").unwrap();
    std::fs::write(home.join("报告.pdf"), b"report").unwrap();
    std::fs::write(home.join(".env"), b"dot").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(86_400);
    std::fs::File::options().write(true).open(home.join("报告.pdf")).unwrap().set_modified(old).unwrap();

    // 换个文件夹，名字不变
    let all = names(&["相册.2026", "报告.pdf", ".env"]);
    assert_eq!(remote.copy(home_s, all.clone(), away_s).await.unwrap(), Outcome { done: 3, ..Default::default() });
    assert_eq!(visible(&away), [".env", "报告.pdf", "相册.2026"]);
    assert!(away.join("相册.2026/空").is_dir());
    assert_eq!(std::fs::read(away.join("相册.2026/a.txt")).unwrap(), b"in folder");
    let copied = away.join("报告.pdf").metadata().unwrap().modified().unwrap();
    assert!(old.duration_since(copied).unwrap_or_else(|e| e.duration()) < Duration::from_secs(2));

    // 原地复制两次
    for _ in 0..2 {
        assert_eq!(remote.copy(home_s, all.clone(), home_s).await.unwrap().done, 3);
    }
    let mut expected = names(&[
        ".env", ".env - 副本", ".env - 副本 (2)", "报告.pdf", "报告 - 副本.pdf", "报告 - 副本 (2).pdf",
        "相册.2026", "相册.2026 - 副本", "相册.2026 - 副本 (2)",
    ]);
    expected.sort();
    assert_eq!(visible(&home), expected);

    // 同名的是另一种东西
    std::fs::create_dir(away.join("混")).unwrap();
    std::fs::write(home.join("混"), b"file").unwrap();
    assert_eq!(remote.copy(home_s, names(&["混"]), away_s).await.unwrap().done, 1);
    assert_eq!(std::fs::read(away.join("混 - 副本")).unwrap(), b"file");

    // 复制到自己里面，只复制原来的内容
    let inside = home.join("相册.2026");
    assert_eq!(remote.copy(home_s, names(&["相册.2026"]), inside.to_str().unwrap()).await.unwrap().done, 1);
    assert_eq!(visible(&inside), ["a.txt", "相册.2026", "空"]);
    assert_eq!(visible(&inside.join("相册.2026")), ["a.txt", "空"]);

    // 一项不在了，不影响别的
    let some = remote.copy(home_s, names(&["没有", ".env"]), away_s).await.unwrap();
    assert_eq!((some.done, some.failed, some.reason.unwrap().code), (1, 1, Code::NotFound));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_copy_leaves_nothing_behind() {
    let dir = Dir::new();
    let (peer, home, away) = (Peer::new(), dir.sub("home"), dir.sub("away"));
    let folder = home.join("大");
    std::fs::create_dir(&folder).unwrap();
    for i in 0..40u8 {
        std::fs::write(folder.join(format!("{i}.bin")), data(8 << 20, i)).unwrap();
    }
    let remote = peer.remote();
    let (from, to) = (home.to_str().unwrap().to_owned(), away.to_str().unwrap().to_owned());
    let task = tokio::spawn(async move { remote.copy(&from, names(&["大"]), &to).await });
    let made = away.join("大");
    until("copy started", || made.join("0.bin").exists()).await;
    assert!(!task.is_finished(), "too fast to test cancelling");
    task.abort();
    until("cleaned up", || !made.exists()).await;
    assert_eq!(visible(&folder).len(), 40);
}

#[tokio::test(flavor = "multi_thread")]
async fn renaming_never_overwrites() {
    let dir = Dir::new();
    let (peer, home) = (Peer::new(), dir.sub("home"));
    let (remote, home_s) = (peer.remote(), home.to_str().unwrap());
    std::fs::write(home.join("a.txt"), b"a").unwrap();
    std::fs::write(home.join("b.txt"), b"b").unwrap();
    std::fs::create_dir(home.join("dir")).unwrap();
    assert_eq!(remote.rename(home_s, "a.txt", "b.txt").await.unwrap_err().code, Code::Exists);
    // Linux 的磁盘区分大小写，B.TXT 是另一个文件
    #[cfg(any(windows, target_os = "macos"))]
    assert_eq!(remote.rename(home_s, "a.txt", "B.TXT").await.unwrap_err().code, Code::Exists);
    assert_eq!(remote.rename(home_s, "dir", "a.txt").await.unwrap_err().code, Code::Exists);
    for bad in ["", "x/y", "..", "a:b", "con", "尾 ", ".ggyc-1.part"] {
        assert_eq!(remote.rename(home_s, "a.txt", bad).await.unwrap_err().code, Code::Invalid, "{bad}");
    }
    assert_eq!(remote.rename(home_s, "..", "x").await.unwrap_err().code, Code::Invalid);
    remote.rename(home_s, "a.txt", "A.txt").await.unwrap();
    remote.rename(home_s, "dir", "文件夹").await.unwrap();
    assert_eq!(visible(&home), ["A.txt", "b.txt", "文件夹"]);
    assert_eq!(std::fs::read(home.join("b.txt")).unwrap(), b"b");
    assert_eq!(remote.rename(home_s, "gone", "x").await.unwrap_err().code, Code::NotFound);
}

#[tokio::test(flavor = "multi_thread")]
async fn removing_stays_inside_what_was_named() {
    let dir = Dir::new();
    let (peer, home, kept) = (Peer::new(), dir.sub("home"), dir.sub("kept"));
    let (remote, home_s) = (peer.remote(), home.to_str().unwrap());
    std::fs::write(kept.join("important.txt"), b"keep").unwrap();
    std::fs::create_dir_all(home.join("旧/里面")).unwrap();
    for file in ["旧/里面/x", "旧/只读", "只读", "留下"] {
        std::fs::write(home.join(file), b"x").unwrap();
    }
    for file in ["旧/只读", "只读"] {
        let mut p = home.join(file).metadata().unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(home.join(file), p).unwrap();
    }
    // 目录联接：只删它自己。建它不需要管理员权限
    #[cfg(windows)]
    for link in ["链接", "旧\\链接"] {
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(home.join(link)).arg(&kept).output().unwrap();
        assert!(made.status.success(), "{made:?}");
    }
    #[cfg(not(windows))]
    for link in ["链接", "旧/链接"] {
        std::os::unix::fs::symlink(&kept, home.join(link)).unwrap();
    }
    let out = remote.remove(home_s, names(&["旧", "只读", "链接", "没有", "..", "..\\kept", ""])).await.unwrap();
    assert_eq!((out.done, out.failed), (3, 4), "{out:?}");
    assert_eq!(visible(&home), ["留下"]);
    assert_eq!(std::fs::read(kept.join("important.txt")).unwrap(), b"keep");
}

#[test]
fn names_and_paths_from_the_peer_are_checked() {
    #[cfg(windows)]
    use file_transfer::fs::abs_path;
    use file_transfer::fs::{check_name, join_rel};
    for bad in ["", ".", "..", "a/b", "a\\b", "c:", "a:stream", "NUL", "con.txt", "COM1", "lpt9.log", "x.", "x ", "a\0b", "a*"] {
        assert!(check_name(bad).is_err(), "{bad:?}");
    }
    for good in ["a.txt", ".gitignore", "中文 名.tar.gz", "console", "COM", "COM10", "nul-file"] {
        assert!(check_name(good).is_ok(), "{good:?}");
    }
    assert!(join_rel(Path::new("d"), "a/../b").is_err());
    assert!(join_rel(Path::new("d"), "/a").is_err());
    #[cfg(windows)]
    for bad in ["a", "\\a", "C:a", r"\\.\PhysicalDrive0", r"\\?\C:\a", r"\\.\pipe\x", r"C:\a:b", r"C:\x\NUL"] {
        assert!(abs_path(bad).is_err(), "{bad:?} -> {:?}", abs_path(bad));
    }
    #[cfg(windows)]
    for good in [r"C:\", r"D:\a\b.txt", r"\\nas\share\a"] {
        assert!(abs_path(good).is_ok(), "{good:?}");
    }
}

/// 很多层空文件夹，展开要花一阵。返回展开一遍的时间。
fn slow_tree(root: &Path) -> Duration {
    for i in 0..3000 {
        std::fs::create_dir_all(root.join(format!("{}/{i}", i % 30))).unwrap();
    }
    let walk = || {
        let began = std::time::Instant::now();
        file_transfer::fs::walk(root, &AtomicBool::new(false)).unwrap();
        began.elapsed()
    };
    walk();
    walk()
}

/// 只有一个阻塞线程，列目录不停下，后面的任务就排不上。
fn one_blocking_thread() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).max_blocking_threads(1).enable_all().build().unwrap()
}

/// 取消以后多久空出阻塞线程。
async fn freed_after(cancel: impl FnOnce()) -> Duration {
    let began = std::time::Instant::now();
    cancel();
    tokio::task::spawn_blocking(|| {}).await.unwrap();
    began.elapsed()
}

/// 列到五分之一时取消，剩下的不再列。`cancel` 返回空出线程的时间，已经列完了就返回 `None`。
/// 机器忙的时候计时会偏长，多试几次；没停下的话每次都至少要剩下的五分之四。
fn assert_stops_listing(whole: Duration, mut cancel: impl FnMut(Duration) -> Option<Duration>) {
    let mut tries = Vec::new();
    for _ in 0..5 {
        let took = cancel(whole / 5);
        if took.is_some_and(|t| t < whole / 2) {
            return;
        }
        tries.push(took);
    }
    panic!("列目录还在继续：{tries:?} / {whole:?}");
}

#[test]
fn cancelling_an_upload_stops_listing_the_folder() {
    let dir = Dir::new();
    let (src, dst) = (dir.sub("src"), dir.sub("dst"));
    let whole = slow_tree(&src);
    assert_stops_listing(whole, |wait| {
        one_blocking_thread().block_on(async {
            let (q, _) = queue();
            q.set_remote(Some(Peer::new().remote()));
            q.add(Direction::Upload, vec![item(&src)], dst.to_str().unwrap());
            tokio::time::sleep(wait).await;
            let listing = first(&q).state == TaskState::Preparing;
            let took = freed_after(|| q.cancel(first(&q).id)).await;
            listing.then_some(took)
        })
    });
}

#[test]
fn cancelling_a_copy_stops_listing_the_folder() {
    let dir = Dir::new();
    let src = dir.sub("src");
    let whole = slow_tree(&src.join("多"));
    let mut tries = 0;
    assert_stops_listing(whole, |wait| {
        tries += 1;
        let dst = dir.sub(&format!("dst{tries}"));
        one_blocking_thread().block_on(async {
            let copy = tokio::spawn(file_transfer::fs::copy_until_dropped(
                src.to_str().unwrap().into(), vec!["多".into()], dst.to_str().unwrap().into(), (),
            ));
            tokio::time::sleep(wait).await;
            let listing = visible(&dst).is_empty();
            let took = freed_after(|| copy.abort()).await;
            assert!(!listing || visible(&dst).is_empty());
            listing.then_some(took)
        })
    });
}

/// 单线程运行时：两次操作之间任务来不及停下。
#[tokio::test]
async fn pausing_right_after_cancelling_still_cancels() {
    for all in [false, true] {
        let dir = Dir::new();
        let (src, dst) = (dir.sub("src"), dir.sub("dst"));
        std::fs::write(src.join("big.bin"), data(2_000_000, 3)).unwrap();
        let peer = Peer::new();
        peer.budget.store(500_000, Ordering::SeqCst);
        let (q, _) = queue();
        q.set_remote(Some(peer.remote()));
        q.add(Direction::Upload, vec![item(&src.join("big.bin"))], dst.to_str().unwrap());
        until("传到一半", || first(&q).done > 0).await;
        let id = first(&q).id;
        q.cancel(id);
        if all { q.pause_all() } else { q.pause(id) }
        peer.budget.store(u64::MAX, Ordering::SeqCst);
        until("停下", || !first(&q).state.is_active()).await;
        assert_eq!(first(&q).state, TaskState::Cancelled);
    }
}

/// 清理对方的未完成部分还没做完就退出程序，下次连上要接着清。取消运行中的和停着的任务都一样。
#[tokio::test(flavor = "multi_thread")]
async fn quitting_during_cleanup_still_removes_the_partial_file_later() {
    for running in [true, false] {
        let dir = Dir::new();
        let (src, dst) = (dir.sub("src"), dir.sub("dst"));
        std::fs::write(src.join("big.bin"), data(2_000_000, 4)).unwrap();
        let peer = Peer::new();
        peer.budget.store(500_000, Ordering::SeqCst);
        let (q, saved) = queue();
        q.set_remote(Some(peer.remote()));
        q.add(Direction::Upload, vec![item(&src.join("big.bin"))], dst.to_str().unwrap());
        until("传到一半", || first(&q).done > 0).await;
        let id = first(&q).id;
        if !running {
            q.pause(id);
            wait_state(&q, TaskState::Paused).await;
        }
        // 清理请求发不出去
        peer.budget.store(0, Ordering::SeqCst);
        q.cancel(id);
        q.shutdown().await;
        // 程序退出，连接跟着断
        peer.disconnect();
        assert!(!visible(&dst).is_empty());

        let saved = saved.lock().clone();
        let q = Queue::new(tokio::runtime::Handle::current(), saved, |_| {});
        q.set_remote(Some(Peer::new().remote()));
        until("清掉未完成部分", || visible(&dst).is_empty()).await;
    }
}

/// 选了“本次会话均按此方式处理”：排着队的询问和之后加的任务都照办，重新打开窗口后恢复询问。
#[tokio::test(flavor = "multi_thread")]
async fn answering_for_all_covers_queued_and_later_files_until_the_window_reopens() {
    for decision in [Decision::Skip, Decision::Overwrite] {
        let dir = Dir::new();
        let (src, dst) = (dir.sub("src"), dir.sub("dst"));
        let names = ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"];
        for name in names {
            std::fs::write(src.join(name), b"new").unwrap();
            std::fs::write(dst.join(name), b"old").unwrap();
        }
        let expected: &[u8] = if decision == Decision::Skip { b"old" } else { b"new" };
        let send = |q: &Queue, name: &str| q.add(Direction::Upload, vec![item(&src.join(name))], dst.to_str().unwrap());
        let settled = |q: &Queue| q.snapshot().tasks.iter().all(|t| t.state == TaskState::Done);

        let (q, saved) = queue();
        q.set_remote(Some(Peer::new().remote()));
        // 超过同时运行的任务数，最后一个还没轮到
        for name in &names[..4] {
            send(&q, name);
        }
        until("询问", || q.snapshot().conflict.is_some()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        q.resolve(q.snapshot().conflict.unwrap().id, decision, true);
        until("都处理完", || settled(&q)).await;
        send(&q, names[4]);
        until("后加的也照办", || settled(&q)).await;
        assert!(q.snapshot().conflict.is_none());
        for name in names {
            assert_eq!(std::fs::read(dst.join(name)).unwrap(), expected, "{decision:?} {name}");
        }
        q.shutdown().await;

        std::fs::write(dst.join("a.txt"), b"old").unwrap();
        let reopened = Queue::new(tokio::runtime::Handle::current(), saved.lock().clone(), |_| {});
        reopened.set_remote(Some(Peer::new().remote()));
        send(&reopened, "a.txt");
        until("重新询问", || reopened.snapshot().conflict.is_some()).await;
    }
}

/// 中断以后本机或对方的残片被改坏、截短，接着传完也要和源文件一致。
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_partial_file_never_ends_up_in_the_result() {
    for direction in [Direction::Upload, Direction::Download] {
        for truncate in [false, true] {
            let dir = Dir::new();
            let (src, dst) = (dir.sub("src"), dir.sub("dst"));
            let file = src.join("big.bin");
            std::fs::write(&file, data(6_000_000, 1)).unwrap();
            let peer = Peer::new();
            let (q, _) = queue();
            peer.budget.store(3_000_000, Ordering::SeqCst);
            q.set_remote(Some(peer.remote()));
            q.add(direction, vec![item(&file)], dst.to_str().unwrap());
            until("预算用完", || peer.budget.load(Ordering::SeqCst) < 20_000).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            peer.disconnect();
            wait_state(&q, TaskState::Interrupted).await;
            until("连接两头都停下", || !first(&q).state.is_active()).await;
            tokio::time::sleep(Duration::from_millis(200)).await;

            let part = dst.join(&visible(&dst)[0]);
            let mut content = std::fs::read(&part).unwrap();
            assert!(content.len() > 1_000_000);
            if truncate {
                content.truncate(content.len() / 2);
            } else {
                let at = content.len() / 2;
                content[at] ^= 0xff;
            }
            // 隐藏文件不能整个重建，原地改
            let mut damaged = std::fs::File::options().write(true).open(&part).unwrap();
            std::io::Write::write_all(&mut damaged, &content).unwrap();
            damaged.set_len(content.len() as u64).unwrap();
            drop(damaged);

            peer.budget.store(u64::MAX, Ordering::SeqCst);
            q.set_remote(Some(peer.remote()));
            q.resume_all();
            let task = wait_state(&q, TaskState::Done).await;
            // 改坏的要从头传，只是短了一截的接着传
            assert_eq!(task.restarted, !truncate, "{direction:?}");
            assert!(std::fs::read(dst.join("big.bin")).unwrap() == data(6_000_000, 1), "{direction:?} {truncate}");
            assert_eq!(visible(&dst), ["big.bin"]);
        }
    }
}
