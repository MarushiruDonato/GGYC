//! 会话接本机回环上的真实连接，被控端是内存里的文件服务。

use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, AtomicUsize},
};

use file_transfer::{Direction, FileServer, proto::STREAM_OP, queue::Item};
use stream_proto::quic;
use tokio::io::AsyncReadExt;

use super::*;

struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("ggyc-session-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 起一个对方电脑。`drop_after` 后主动断开；发给主控端的内容合计超过 `budget` 字节就卡住。
fn peer(drop_after: Option<Duration>, budget: u64) -> std::net::SocketAddr {
    let server = quic::LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let files = Arc::new(FileServer::default());
    let budget = Arc::new(AtomicU64::new(budget));
    tokio::spawn(async move {
        while let Some(incoming) = server.accept().await {
            let (files, budget) = (files.clone(), budget.clone());
            tokio::spawn(async move {
                let Ok(conn) = incoming.await else { return };
                if let Some(after) = drop_after {
                    let conn = conn.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(after).await;
                        conn.close(0u32.into(), b"done");
                    });
                }
                while let Ok((mut tx, mut rx)) = conn.accept_bi().await {
                    let (files, budget) = (files.clone(), budget.clone());
                    tokio::spawn(async move {
                        if rx.read_u8().await.ok() != Some(STREAM_OP) {
                            return;
                        }
                        let (near, mut far) = tokio::io::duplex(64 * 1024);
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 16 * 1024];
                            while let Ok(n @ 1..) = far.read(&mut buf).await {
                                if budget.try_update(Ordering::SeqCst, Ordering::SeqCst, |b| b.checked_sub(n as u64)).is_err() {
                                    std::future::pending::<()>().await;
                                }
                                if tx.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        });
                        let _ = files.serve_stream(rx, near).await;
                    });
                }
            });
        }
    });
    addr
}

/// 打开一个会话，`addr` 为空时每次连接花 `slow` 后失败。返回连接次数。
fn open(dir: &Dir, addr: Option<std::net::SocketAddr>, slow: Duration) -> (Arc<FileSession>, Arc<AtomicUsize>) {
    let dials = Arc::new(AtomicUsize::new(0));
    let counted = dials.clone();
    let env = Env {
        dial: Box::new(move |_| {
            counted.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let Some(addr) = addr else {
                    tokio::time::sleep(slow).await;
                    anyhow::bail!("连不上");
                };
                let (endpoint, conn) = stream_proto::discovery::connect_address(addr, true).await?;
                Ok(Tunnel { conn, endpoint })
            })
        }),
        traffic: Box::new(|| Mode::Free),
        state_file: state_file(dir),
    };
    (FileSession::open(tokio::runtime::Handle::current(), env), dials)
}

fn state_file(dir: &Dir) -> PathBuf {
    dir.0.join("files").join("device.json")
}

async fn until(what: &str, mut ready: impl FnMut() -> bool) {
    for _ in 0..1000 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("等不到：{what}");
}

fn given_up(session: &FileSession) -> bool {
    matches!(session.state(), LinkState::Lost { retrying: false, .. })
}

#[tokio::test(flavor = "multi_thread")]
async fn connecting_that_fails_slowly_still_stops_retrying() {
    let dir = Dir::new();
    let (session, dials) = open(&dir, None, STABLE + Duration::from_millis(100));
    until("放弃自动重连", || given_up(&session)).await;
    assert_eq!(dials.load(Ordering::SeqCst), 1 + RETRY.len());

    // 用户点了重连，次数重新给满
    session.reconnect();
    until("又试了几次", || dials.load(Ordering::SeqCst) == 2 * (1 + RETRY.len()) && given_up(&session)).await;
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_connection_that_lasted_refills_the_retries() {
    let dir = Dir::new();
    let (session, dials) = open(&dir, Some(peer(Some(Duration::from_millis(50)), u64::MAX)), Duration::ZERO);
    until("连上又马上断开，几次后放弃", || given_up(&session)).await;
    assert_eq!(dials.load(Ordering::SeqCst), 1 + RETRY.len());
    session.close().await;

    let (session, dials) = open(&dir, Some(peer(Some(STABLE + Duration::from_millis(200)), u64::MAX)), Duration::ZERO);
    until("一直自动重连", || dials.load(Ordering::SeqCst) > 2 + RETRY.len()).await;
    assert!(!given_up(&session));
    session.close().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn forgetting_a_device_leaves_nothing_behind() {
    let dir = Dir::new();
    let (src, dst) = (dir.0.join("src"), dir.0.join("dst"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&dst).unwrap();
    // 用压不动的内容，预算用掉多少就是传了多少
    let mut content = vec![0u8; 4 << 20];
    let mut x = 1u32;
    for b in &mut content {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        *b = x as u8;
    }
    std::fs::write(src.join("big.bin"), content).unwrap();
    let (session, _) = open(&dir, Some(peer(None, 1 << 20)), Duration::ZERO);
    until("连上", || session.state() == LinkState::Connected).await;
    let item = Item { path: src.join("big.bin").to_str().unwrap().into(), name: "big.bin".into(), dir: false, size: 4 << 20 };
    session.queue().add(Direction::Download, vec![item], dst.to_str().unwrap());
    let parts = |dst: &Path| std::fs::read_dir(dst).unwrap().count();
    until("收到一部分", || session.queue().snapshot().tasks[0].done > 0 && parts(&dst) == 1).await;
    until("进度已存盘", || state_file(&dir).exists()).await;

    forget(Some(session.clone()), &state_file(&dir)).await;
    until("删掉未完成部分", || parts(&dst) == 0).await;
    // 任务停下时也会触发保存，等过了保存间隔再看
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!state_file(&dir).exists());
    assert!(given_up(&session));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_progress_file_is_kept_aside() {
    let dir = Dir::new();
    let path = state_file(&dir);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{\"tasks\":[{").unwrap();
    let (session, _) = open(&dir, None, Duration::from_secs(60));
    assert!(session.queue().snapshot().tasks.is_empty());
    assert_eq!(std::fs::read_to_string(path.with_extension("bad")).unwrap(), "{\"tasks\":[{");
    assert!(!path.exists());
    session.close().await;
}
