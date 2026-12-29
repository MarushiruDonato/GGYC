//! 主控端：一台设备的文件连接和任务队列，对应一个文件传输窗口。桌面和安卓共用。
//!
//! 连接断开后自动重试几次，方便继续浏览；断开时正在传的任务停在“连接中断”，由用户点继续。
//! 用户点继续时如果没连上，马上再试。

use std::{
    future::Future,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use file_transfer::{
    Code, Failure, Outcome, Places, Queue, Remote,
    fs::{self, Tree},
    proto::{LinkSignal, STREAM_LINK, VERSION, write_frame},
    queue::SavedQueue,
};
pub use file_transfer::proto::Reply;
use parking_lot::Mutex;
use peerlink::{Event, Sink, punch::Tunnel};
use stream_proto::courtesy::{Courtesy, Mode};
use tokio::{io::AsyncWriteExt, sync::Notify};
use tokio_util::{sync::CancellationToken, task::{AbortOnDropHandle, TaskTracker}};

#[cfg(test)]
mod tests;
mod traffic;
pub use traffic::{TRAFFIC_CHECK, TrafficLog};

/// 断开后自动重连的间隔，用完就等用户操作。
#[cfg(not(test))]
const RETRY: [Duration; 3] = [Duration::from_secs(1), Duration::from_secs(4), Duration::from_secs(10)];
/// 连上后一直没断这么久，才重新给满自动重连的次数。
#[cfg(not(test))]
const STABLE: Duration = Duration::from_secs(30);
// 测试里把时间调快
#[cfg(test)]
const RETRY: [Duration; 3] = [Duration::from_millis(20), Duration::from_millis(40), Duration::from_millis(60)];
#[cfg(test)]
const STABLE: Duration = Duration::from_millis(500);
const HELLO_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq)]
pub enum LinkState {
    /// 正在连接，附当前进度
    Connecting(String),
    Connected,
    /// 没连上，附原因。`retrying` 为真时稍后会自动再试
    Lost { reason: String, retrying: bool },
}

pub type BoxFuture<T> = std::pin::Pin<Box<dyn Future<Output = T> + Send>>;

/// 会话需要外面提供的东西。
pub struct Env {
    /// 建立直连通道，进度报给 `Sink`
    pub dial: Box<dyn Fn(Sink) -> BoxFuture<Result<Tunnel>> + Send + Sync>,
    /// 本机现在有没有画面在传、是不是在测速
    pub traffic: Box<dyn Fn() -> Mode + Send + Sync>,
    /// 保存未完成任务的文件
    pub state_file: PathBuf,
}

pub struct FileSession {
    rt: tokio::runtime::Handle,
    env: Env,
    queue: Queue,
    state: Mutex<LinkState>,
    remote: Mutex<Option<Remote>>,
    places: Mutex<Option<Places>>,
    version: AtomicU64,
    retry: Notify,
    cancel: CancellationToken,
    /// 正在进行的复制（两边都算），关闭前等它们停下、清掉没复制完的
    copies: TaskTracker,
}

impl FileSession {
    /// 读回上次未完成的任务并开始连接。
    pub fn open(rt: tokio::runtime::Handle, env: Env) -> Arc<Self> {
        let saved = load(&env.state_file);
        let path = env.state_file.clone();
        let queue = Queue::new(rt.clone(), saved, move |saved| {
            if let Err(err) = store(&path, saved) {
                diag::warn!("files: saving unfinished transfers failed: {err:#}");
            }
        });
        let session = Arc::new(Self {
            rt: rt.clone(),
            env,
            queue,
            state: Mutex::new(LinkState::Connecting("正在联系对方…".into())),
            remote: Mutex::default(),
            places: Mutex::default(),
            version: AtomicU64::new(0),
            retry: Notify::new(),
            cancel: CancellationToken::new(),
            copies: TaskTracker::new(),
        });
        let this = session.clone();
        rt.spawn(async move {
            tokio::select! {
                _ = this.cancel.cancelled() => {}
                () = this.run() => {}
            }
        });
        session
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    pub fn state(&self) -> LinkState {
        self.state.lock().clone()
    }

    /// 对方的常用位置，连上过一次以后才有。
    pub fn places(&self) -> Option<Places> {
        self.places.lock().clone()
    }

    /// 连接状态或队列变化时改变。
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed) + self.queue.version()
    }

    /// 没连上时马上再试。
    pub fn reconnect(&self) {
        if matches!(*self.state.lock(), LinkState::Lost { .. }) {
            self.retry.notify_one();
        }
    }

    /// 继续一个任务，需要时先重连。
    pub fn resume(&self, id: u64) {
        self.queue.resume(id);
        self.reconnect();
    }

    pub fn resume_all(&self) {
        self.queue.resume_all();
        self.reconnect();
    }

    pub fn list(self: &Arc<Self>, path: String) -> impl Future<Output = Reply<Tree>> + Send + 'static {
        self.with_remote(move |remote| async move { remote.listing(&path).await })
    }

    /// 返回新目录的路径。
    pub fn mkdir(self: &Arc<Self>, parent: String, name: String) -> impl Future<Output = Reply<String>> + Send + 'static {
        self.with_remote(move |remote| async move { remote.mkdir(&parent, &name).await })
    }

    pub fn rename(&self, dir: String, name: String, to: String) -> impl Future<Output = Reply<()>> + Send + 'static {
        self.with_remote(move |remote| async move { remote.rename(&dir, &name, &to).await })
    }

    pub fn remove(&self, dir: String, names: Vec<String>) -> impl Future<Output = Reply<Outcome>> + Send + 'static {
        self.with_remote(move |remote| async move { remote.remove(&dir, names).await })
    }

    /// 在同一台电脑上复制，`local` 表示本机。丢掉返回的 future 就是取消。
    pub fn copy(
        &self, local: bool, dir: String, names: Vec<String>, to: String,
    ) -> impl Future<Output = Reply<Outcome>> + Send + 'static {
        let (remote, closing, token) = (self.remote.lock().clone(), self.cancel.clone(), self.copies.token());
        run_on(&self.rt, async move {
            let work = async move {
                if local {
                    return file_transfer::fs::copy_until_dropped(dir, names, to, token).await;
                }
                let _token = token;
                remote.ok_or_else(not_connected)?.copy(&dir, names, &to).await
            };
            tokio::select! {
                _ = closing.cancelled() => Err(Failure::new(Code::Other, "已取消")),
                done = work => done,
            }
        })
    }

    pub fn copying(&self) -> bool {
        !self.copies.is_empty()
    }

    /// 在后台运行时上做一个操作，返回的 future 在哪个执行器上等都行，丢掉它就停下。
    fn with_remote<T: Send + 'static, F: Future<Output = Reply<T>> + Send + 'static>(
        &self, f: impl FnOnce(Remote) -> F + Send + 'static,
    ) -> impl Future<Output = Reply<T>> + Send + 'static {
        let remote = self.remote.lock().clone();
        run_on(&self.rt, async move { f(remote.ok_or_else(not_connected)?).await })
    }

    /// 暂停并保存所有任务，停下复制，然后断开。之后这个会话不再可用。
    pub async fn close(&self) {
        self.queue.shutdown().await;
        self.cancel.cancel();
        self.copies.close();
        self.copies.wait().await;
    }

    fn set(&self, state: LinkState) {
        *self.state.lock() = state;
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    async fn run(self: &Arc<Self>) {
        let mut tries = 0;
        loop {
            self.set(LinkState::Connecting("正在联系对方…".into()));
            // 只从连上起算，连接失败得再慢也要用掉次数
            let mut up = None;
            let reason = match self.connect().await {
                Ok((tunnel, remote)) => {
                    diag::log!("files: connected to {}", tunnel.peer_addr());
                    *self.remote.lock() = Some(remote.clone());
                    self.set(LinkState::Connected);
                    self.queue.set_remote(Some(remote));
                    let connected = Instant::now();
                    // 程序退出或关窗时整个 future 被丢弃，连接跟着关
                    let closed = CloseOnDrop(tunnel.conn.clone());
                    let reason = self.keep(&tunnel).await;
                    up = Some(connected.elapsed());
                    drop(closed);
                    *self.remote.lock() = None;
                    self.queue.set_remote(None);
                    tokio::spawn(tunnel.close());
                    reason
                }
                Err(err) => {
                    diag::warn!("files: connecting failed: {err:#}");
                    shown_reason(&err)
                }
            };
            if up.is_some_and(|up| up > STABLE) {
                tries = 0;
            }
            let wait = RETRY.get(tries).copied();
            tries += 1;
            self.set(LinkState::Lost { reason, retrying: wait.is_some() });
            tokio::select! {
                _ = self.retry.notified() => tries = 0,
                _ = async {
                    match wait {
                        Some(wait) => tokio::time::sleep(wait).await,
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
    }

    async fn connect(self: &Arc<Self>) -> Result<(Tunnel, Remote)> {
        let this = Arc::downgrade(self);
        let sink: Sink = Arc::new(move |event| {
            let stage = match event {
                Event::Exchanging => "已联系到对方，正在交换地址…".to_owned(),
                Event::PunchRound { round, max } => format!("正在打通直连（第 {round} 轮，最多 {max} 轮）…"),
                _ => return,
            };
            if let Some(this) = this.upgrade() {
                this.set(LinkState::Connecting(stage));
            }
        });
        let tunnel = (self.env.dial)(sink).await?;
        let conn = tunnel.conn.clone();
        let remote = Remote::new(move || {
            let conn = conn.clone();
            Box::pin(async move {
                let (tx, rx) = conn.open_bi().await?;
                Ok((Box::new(rx) as _, Box::new(tx) as _))
            })
        });
        self.set(LinkState::Connecting("已连上，正在读取文件列表…".into()));
        let hello = tokio::time::timeout(HELLO_TIMEOUT, remote.hello()).await.context("对方的文件服务没有响应")?;
        match hello {
            Ok(places) if places.version != VERSION => anyhow::bail!("两端的 GG远程 版本不一致，请都更新到最新版"),
            Ok(places) => *self.places.lock() = Some(places),
            Err(failure) if failure.code == Code::Link => anyhow::bail!("{}", closed_reason(&tunnel.conn)),
            Err(failure) => return Err(failure.into()),
        }
        Ok((tunnel, remote))
    }

    /// 连接期间调整发送节奏，并告诉对方要不要让路。返回断开的原因。
    async fn keep(&self, tunnel: &Tunnel) -> String {
        let conn = &tunnel.conn;
        let courtesy = Courtesy::of(conn);
        let mut signal = None;
        let mut told = false;
        let mut traffic = TrafficLog::new();
        let mut tick = tokio::time::interval(TRAFFIC_CHECK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = conn.closed() => return closed_reason(conn),
                _ = tick.tick() => {}
            }
            traffic.report(conn);
            let mode = (self.env.traffic)();
            if let Some(courtesy) = &courtesy {
                courtesy.set(mode);
            }
            let yielding = mode != Mode::Free;
            if yielding != told {
                told = yielding;
                diag::log!("files: pacing {mode:?}");
                if signal.is_none() {
                    signal = async {
                        let (mut tx, _) = conn.open_bi().await.ok()?;
                        tx.write_all(&[STREAM_LINK]).await.ok()?;
                        Some(tx)
                    }
                    .await;
                }
                if let Some(tx) = signal.as_mut() {
                    let _ = write_frame(tx, &LinkSignal { yielding }).await;
                    let _ = tx.flush().await;
                }
            }
        }
    }
}

struct CloseOnDrop(quinn::Connection);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"done");
    }
}

/// 错误里给用户看的部分：只留本程序写的中文说明，英文的技术细节在日志里。
fn shown_reason(err: &anyhow::Error) -> String {
    let parts: Vec<_> = err.chain().map(|e| e.to_string()).take_while(|s| !s.is_ascii()).collect();
    if parts.is_empty() { "连接失败".into() } else { parts.join("：") }
}

/// 对方主动断开时用它给的原因（只认本程序写的中文说明，英文标记换成通用说法）。
fn closed_reason(conn: &quinn::Connection) -> String {
    match conn.close_reason() {
        Some(quinn::ConnectionError::ApplicationClosed(close)) => match std::str::from_utf8(&close.reason) {
            Ok(text) if !text.is_ascii() => text.chars().filter(|c| !c.is_control()).take(80).collect(),
            Ok("replaced") => "这台设备在别处打开了文件传输".into(),
            _ => "对方断开了连接".into(),
        },
        Some(quinn::ConnectionError::TimedOut) => "网络中断".into(),
        _ => "连接中断".into(),
    }
}

/// 读不出来时改名留着，不影响使用。
fn load(path: &std::path::Path) -> SavedQueue {
    match std::fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).unwrap_or_else(|err| {
            diag::warn!("files: unfinished transfers unreadable, keeping a copy: {err}");
            let _ = std::fs::rename(path, path.with_extension("bad"));
            SavedQueue::default()
        }),
        Err(_) => SavedQueue::default(),
    }
}

fn store(path: &std::path::Path, saved: &SavedQueue) -> Result<()> {
    if saved.is_empty() {
        return match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        };
    }
    std::fs::create_dir_all(path.parent().context("没有上级目录")?)?;
    peerlink::store::write_atomic(path, &serde_json::to_vec(saved)?)
}

/// 取消配对后清理：停掉任务，删掉本机没下载完的部分和保存的进度。对方电脑上没传完的部分够不着，留着。
pub async fn forget(session: Option<Arc<FileSession>>, state_file: &std::path::Path) {
    let queue = match &session {
        Some(session) => session.queue.clone(),
        None if state_file.exists() => Queue::new(tokio::runtime::Handle::current(), load(state_file), |_| {}),
        None => return,
    };
    queue.stop_saving();
    queue.cancel_all();
    match &session {
        Some(session) => session.close().await,
        None => queue.shutdown().await,
    }
    if let Some(session) = session {
        session.set(LinkState::Lost { reason: "已取消与这台设备的配对".into(), retrying: false });
    }
    let _ = std::fs::remove_file(state_file);
}

fn not_connected() -> Failure {
    Failure::new(Code::Link, "还没有连上对方")
}

fn run_on<T: Send + 'static>(
    rt: &tokio::runtime::Handle, work: impl Future<Output = Reply<T>> + Send + 'static,
) -> impl Future<Output = Reply<T>> + Send + 'static {
    let task = AbortOnDropHandle::new(rt.spawn(work));
    async move { task.await.unwrap_or_else(|e| Err(Failure::new(Code::Other, format!("内部错误：{e}")))) }
}

/// 列出本机的目录。以下几个本机一侧的操作桌面和安卓共用。
pub fn local_list(rt: &tokio::runtime::Handle, path: String) -> impl Future<Output = Reply<Tree>> + Send + use<> {
    local(rt, move || fs::listing(&fs::abs_path(&path)?))
}

/// 在本机新建文件夹，返回它的路径。
pub fn local_mkdir(
    rt: &tokio::runtime::Handle, parent: String, name: String,
) -> impl Future<Output = Reply<String>> + Send + use<> {
    local(rt, move || fs::mkdir(&fs::abs_path(&parent)?, &name).map(|p| p.to_string_lossy().into_owned()))
}

pub fn local_rename(
    rt: &tokio::runtime::Handle, dir: String, name: String, to: String,
) -> impl Future<Output = Reply<()>> + Send + use<> {
    local(rt, move || fs::rename(&fs::abs_path(&dir)?, &name, &to))
}

/// 永久删除本机的文件和文件夹。
pub fn local_remove(
    rt: &tokio::runtime::Handle, dir: String, names: Vec<String>,
) -> impl Future<Output = Reply<Outcome>> + Send + use<> {
    local(rt, move || Ok(fs::remove(&fs::abs_path(&dir)?, &names)))
}

/// 在后台线程读写本机文件。
fn local<T: Send + 'static, F: FnOnce() -> Reply<T> + Send + 'static>(
    rt: &tokio::runtime::Handle, f: F,
) -> impl Future<Output = Reply<T>> + Send + use<T, F> {
    let task = rt.spawn_blocking(f);
    async move { task.await.unwrap_or_else(|e| Err(Failure::new(Code::Other, format!("内部错误：{e}")))) }
}
