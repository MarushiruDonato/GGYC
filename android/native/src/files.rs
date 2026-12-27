//! 文件传输：每台电脑一个会话，和远程画面互不影响。会话和队列与桌面端共用。

use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use file_session::{Env, FileSession, LinkState};
use file_transfer::{
    Direction, Outcome, TaskState,
    fs::{self, Tree},
    queue::{Conflict, Decision, Item, TaskView},
};
use parking_lot::Mutex;
use peerlink::path::Use;
use serde::Deserialize;
use serde_json::{Value, json};
use stream_proto::{courtesy::Mode, discovery};

use crate::{Jobs, Network, parse_id};

/// 离开页面时最多等这么久，把进度存好。
const CLOSE_WAIT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(crate) struct Files {
    open: Mutex<HashMap<String, Arc<FileSession>>>,
}

#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub(crate) enum Command {
    Open { name: String },
    /// 离开页面：暂停并保存，断开连接
    Close,
    Reconnect,
    /// 有变化时返回全部状态，没有变化时返回空对象
    State { version: u64 },
    Add { upload: bool, items: Vec<Picked>, dest: String },
    /// `id` 为空时对全部任务
    Pause { id: Option<u64> },
    Resume { id: Option<u64> },
    Cancel { id: Option<u64> },
    /// 去掉已结束的记录
    Remove { id: Option<u64> },
    Resolve { conflict: u64, decision: Answer, always: bool },
}

#[derive(Deserialize)]
pub(crate) struct Picked {
    path: String,
    name: String,
    #[serde(default)]
    dir: bool,
    #[serde(default)]
    size: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Answer {
    Skip,
    KeepBoth,
    Overwrite,
}

/// 浏览和管理文件。`device` 为空时是本机。
#[derive(Deserialize)]
#[serde(tag = "do", rename_all = "snake_case")]
pub(crate) enum Browse {
    List { path: String },
    Mkdir { parent: String, name: String },
    Rename { dir: String, name: String, to: String },
    /// 永久删除
    Remove { dir: String, names: Vec<String> },
    /// 在同一台设备上复制。取消任务就停下，已经复制好的留着
    Copy { dir: String, names: Vec<String>, to: String },
}

impl Files {
    pub fn get(&self, device: &str) -> Result<Arc<FileSession>> {
        self.open.lock().get(device).cloned().context("文件传输已关闭")
    }

    /// 网络恢复了，没连上的马上再试。
    pub fn reconnect(&self) {
        for session in self.open.lock().values() {
            session.reconnect();
        }
    }
}

impl Network {
    fn files_state(&self, device: &str) -> PathBuf {
        self.store.dir().join("files").join(format!("{device}.json"))
    }

    /// 打开和一台电脑的文件传输，已经开着时继续用原来的。
    fn open_files(self: &Arc<Self>, jobs: &Jobs, device: &str, name: String) -> Result<()> {
        let id = parse_id(device)?;
        self.controllable(id)?;
        self.store.paired_host(id)?;
        let mut open = self.files.open.lock();
        if open.contains_key(device) {
            return Ok(());
        }
        let (network, jobs, key) = (self.clone(), jobs.clone(), device.to_owned());
        let env = Env {
            dial: Box::new(move |sink| {
                let (network, key, name) = (network.clone(), key.clone(), name.clone());
                Box::pin(async move {
                    let transport = stream_proto::file_transport_config();
                    let hint = network.lan_hints.lock().get(&key).copied();
                    let dial = peerlink::tunnel::connect_files(
                        &network.store, id, &name, discovery::connect_files_candidate(&key, hint),
                        async { Ok(network.endpoint().await?.clone()) }, transport.clone(), &sink,
                    );
                    // 正在看这台电脑的画面时线路已经通了，直接用
                    network.paths.connect(id, Use::Files, transport, dial).await
                })
            }),
            traffic: Box::new(move || {
                let jobs = jobs.lock();
                if jobs.values().any(|job| job.media.as_ref().is_some_and(|m| m.started())) {
                    Mode::Yield
                } else if jobs.values().any(|job| job.exclusive && job.media.is_none()) {
                    // 正在测速
                    Mode::Hold
                } else {
                    Mode::Free
                }
            }),
            state_file: self.files_state(device),
        };
        open.insert(device.to_owned(), FileSession::open(tokio::runtime::Handle::current(), env));
        Ok(())
    }

    /// 在运行时上下文里调用，但不能在运行时的线程上：关闭时会等进度存好。
    pub fn files(self: &Arc<Self>, jobs: &Jobs, device: &str, command: Command) -> Result<Value> {
        match command {
            Command::Open { name } => self.open_files(jobs, device, name)?,
            Command::Close => {
                let session = self.files.open.lock().remove(device);
                if let Some(session) = session {
                    let closing = tokio::spawn(async move { session.close().await });
                    let _ = tokio::runtime::Handle::current().block_on(async { tokio::time::timeout(CLOSE_WAIT, closing).await });
                }
            }
            Command::Reconnect => self.files.get(device)?.reconnect(),
            Command::State { version } => return Ok(state(&*self.files.get(device)?, version)),
            Command::Add { upload, items, dest } => {
                let direction = if upload { Direction::Upload } else { Direction::Download };
                let items = items.into_iter().map(|i| Item { path: i.path, name: i.name, dir: i.dir, size: i.size }).collect();
                self.files.get(device)?.queue().add(direction, items, &dest);
            }
            Command::Pause { id: Some(id) } => self.files.get(device)?.queue().pause(id),
            Command::Pause { id: None } => self.files.get(device)?.queue().pause_all(),
            Command::Resume { id: Some(id) } => self.files.get(device)?.resume(id),
            Command::Resume { id: None } => self.files.get(device)?.resume_all(),
            Command::Cancel { id: Some(id) } => self.files.get(device)?.queue().cancel(id),
            Command::Cancel { id: None } => self.files.get(device)?.queue().cancel_all(),
            Command::Remove { id: Some(id) } => self.files.get(device)?.queue().remove(id),
            Command::Remove { id: None } => self.files.get(device)?.queue().clear_finished(),
            Command::Resolve { conflict, decision, always } => {
                let decision = match decision {
                    Answer::Skip => Decision::Skip,
                    Answer::KeepBoth => Decision::KeepBoth,
                    Answer::Overwrite => Decision::Overwrite,
                };
                self.files.get(device)?.queue().resolve(conflict, decision, always);
            }
        }
        Ok(json!({}))
    }

    /// 取消配对后：停掉任务，清掉本机没下载完的部分和保存的进度。
    pub fn forget_files(&self, device: &str) {
        let session = self.files.open.lock().remove(device);
        let file = self.files_state(device);
        tokio::spawn(async move { file_session::forget(session, &file).await });
    }

    pub async fn browse(&self, device: Option<&str>, what: Browse) -> Result<Value> {
        let session = device.map(|d| self.files.get(d)).transpose()?;
        let rt = tokio::runtime::Handle::current();
        Ok(match (what, session) {
            (Browse::List { path }, Some(session)) => listing(session.list(path).await?),
            (Browse::List { path }, None) => {
                listing(file_session::local(&rt, move || fs::listing(&fs::abs_path(&path)?)).await?)
            }
            (Browse::Mkdir { parent, name }, Some(session)) => json!({"path": session.mkdir(parent, name).await?}),
            (Browse::Mkdir { parent, name }, None) => {
                let made = file_session::local(&rt, move || fs::mkdir(&fs::abs_path(&parent)?, &name));
                json!({"path": made.await?.to_string_lossy()})
            }
            (Browse::Rename { dir, name, to }, Some(session)) => {
                session.rename(dir, name, to).await?;
                json!({})
            }
            (Browse::Rename { dir, name, to }, None) => {
                file_session::local(&rt, move || fs::rename(&fs::abs_path(&dir)?, &name, &to)).await?;
                json!({})
            }
            (Browse::Remove { dir, names }, Some(session)) => outcome(session.remove(dir, names).await?),
            (Browse::Remove { dir, names }, None) => {
                outcome(file_session::local(&rt, move || Ok(fs::remove(&fs::abs_path(&dir)?, &names))).await?)
            }
            (Browse::Copy { dir, names, to }, Some(session)) => outcome(session.copy(false, dir, names, to).await?),
            (Browse::Copy { dir, names, to }, None) => outcome(fs::copy_until_dropped(dir, names, to, ()).await?),
        })
    }
}

fn listing(tree: Tree) -> Value {
    let entries: Vec<_> = tree
        .entries
        .iter()
        .filter(|e| !e.hidden)
        .map(|e| {
            json!({
                "name": e.name, "dir": e.dir, "size": e.size, "mtime": e.mtime, "dim": e.dimmed,
                "locked": e.access.is_some_and(|a| a.read_only()),
            })
        })
        .collect();
    // 旧版本不报告权限，当作可写，由对方在操作时检查
    let access = tree.access.unwrap_or(file_transfer::DirAccess::WRITABLE);
    json!({"entries": entries, "files": access.files, "folders": access.folders})
}

fn outcome(out: Outcome) -> Value {
    json!({"done": out.done, "failed": out.failed, "reason": out.reason.map(|f| f.message)})
}

fn state(session: &FileSession, seen: u64) -> Value {
    // 先取版本再取内容：中间又变了的话，下次还会再取一遍
    let version = session.version();
    if version == seen {
        return json!({});
    }
    let queue = session.queue();
    let snapshot = queue.snapshot();
    let tasks: Vec<_> = snapshot
        .tasks
        .iter()
        .map(|t| task(t, queue.local_path(t.id).map(|p| p.to_string_lossy().into_owned())))
        .collect();
    json!({
        "version": version, "link": link(session.state()), "places": session.places(), "tasks": tasks,
        "conflict": snapshot.conflict.as_ref().map(conflict), "notices": queue.take_notices(),
        "up": snapshot.upload_speed, "down": snapshot.download_speed, "fraction": snapshot.fraction(),
    })
}

fn link(state: LinkState) -> Value {
    match state {
        LinkState::Connecting(text) => json!({"state": "connecting", "text": text}),
        LinkState::Connected => json!({"state": "connected"}),
        LinkState::Lost { reason, retrying } => json!({"state": "lost", "text": reason, "retrying": retrying}),
    }
}

fn task(t: &TaskView, local: Option<String>) -> Value {
    let (state, reason) = match &t.state {
        TaskState::Waiting => ("waiting", None),
        TaskState::Preparing => ("preparing", None),
        TaskState::Checking => ("checking", None),
        TaskState::Running => ("running", None),
        TaskState::Paused => ("paused", None),
        TaskState::Interrupted => ("interrupted", None),
        TaskState::Failed(reason) => ("failed", Some(reason)),
        TaskState::Done => ("done", None),
        TaskState::Cancelled => ("cancelled", None),
    };
    json!({
        "id": t.id, "upload": t.direction == Direction::Upload, "name": t.name, "dir": t.dir, "dest": t.dest, "local": local,
        "state": state, "reason": reason, "done": t.done, "total": t.total, "fraction": t.fraction(),
        "files_done": t.files_done, "files_total": t.files_total, "speed": t.speed,
        "remaining": t.remaining().map(|d| d.as_secs()), "restarted": t.restarted, "at": t.at, "past": t.past,
    })
}

fn conflict(c: &Conflict) -> Value {
    json!({
        "id": c.id, "upload": c.direction == Direction::Upload, "rel": c.rel,
        "source": {"size": c.source.size, "mtime": c.source.mtime},
        "existing": {"size": c.existing.size, "mtime": c.existing.mtime},
    })
}

/// 选择器给的 `content://` 地址打不开时，说清楚是授权没了还是文件没了。
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn opened(fd: i32) -> std::io::Result<i32> {
    match fd {
        -2 => Err(std::io::ErrorKind::PermissionDenied.into()),
        ..0 => Err(std::io::ErrorKind::NotFound.into()),
        fd => Ok(fd),
    }
}
