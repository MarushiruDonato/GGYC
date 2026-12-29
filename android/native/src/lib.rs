//! Android 主控端。JNI 只负责参数和缓冲区，连接与输入仍走桌面端的协议栈。

mod audio;
mod bridge;
mod files;
mod media;
mod network;
mod report;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use parking_lot::{Condvar, Mutex};
use peerlink::{EndpointId, Store, tunnel::Endpoint};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::runtime::{Builder, Runtime};
use tokio_util::sync::CancellationToken;

use media::{Action, Media};
use network::Task;

type Jobs = Arc<Mutex<HashMap<i64, Arc<Job>>>>;

/// 进程共用主控身份端点。多开同一身份的端点会让信令回复送错地方。
struct Core {
    runtime: Runtime,
    network: Arc<Network>,
    jobs: Jobs,
}

struct Network {
    store: Store,
    endpoint: tokio::sync::OnceCell<ControllerEndpoint>,
    presence: Mutex<peerlink::presence::Presence>,
    lan_hints: Mutex<HashMap<String, stream_proto::discovery::LanHint>>,
    /// 打通的线路，画面和文件共用
    paths: Arc<peerlink::path::Paths>,
    files: files::Files,
}

struct ControllerEndpoint {
    endpoint: Endpoint,
    _responder: tokio_util::task::AbortOnDropHandle<()>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Request {
    Info,
    /// 模拟网络有哪些选项，和电脑端同一份
    NetworkSims,
    NetworkChange,
    Rename { device: String, name: String },
    Forget { device: String },
    Files { device: String, command: files::Command },
    Start { id: i64, task: Task },
    Action { id: i64, action: Action },
    Close { id: i64 },
}

struct Job {
    cancel: CancellationToken,
    events: Arc<Events>,
    exclusive: bool,
    media: Option<Arc<Media>>,
    /// 在线检测占用的名额。关闭任务时同步归还，不等运行时析构旧任务。
    tickets: Mutex<Vec<peerlink::presence::Ticket>>,
}

/// 界面停顿时只保留各类最新快照。媒体流完全不走 JSON。
#[derive(Default)]
struct Events {
    queue: Mutex<EventQueue>,
    ready: Condvar,
}

#[derive(Default)]
struct EventQueue {
    pending: VecDeque<Value>,
    closed: bool,
}

impl Events {
    fn send(&self, event: Value) {
        let mut state = self.queue.lock();
        if state.closed {
            return;
        }
        let queue = &mut state.pending;
        if matches!(
            event["kind"].as_str(),
            Some("hud" | "progress" | "cursor" | "visible" | "probe" | "presence" | "starved")
        ) {
            queue.retain(|e| e["kind"] != event["kind"]);
        }
        if queue.len() == 64 {
            queue.pop_front();
        }
        queue.push_back(event);
        self.ready.notify_one();
    }

    fn next(&self) -> Option<Value> {
        let mut queue = self.queue.lock();
        if queue.pending.is_empty() && !queue.closed {
            self.ready.wait_for(&mut queue, Duration::from_millis(250));
        }
        queue.pending.pop_front()
    }

    fn close(&self) {
        // 先记录关闭状态，覆盖 JNI 已拿到 Job、但尚未进入 wait 的时序。
        let mut queue = self.queue.lock();
        queue.closed = true;
        queue.pending.clear();
        self.ready.notify_all();
    }
}

fn parse_id(raw: &str) -> Result<EndpointId> {
    raw.parse().ok().context("设备 ID 无效，拒绝连接")
}

impl Core {
    fn open(directory: PathBuf) -> Result<Self> {
        let store = Store::at(directory)?;
        store.secret_key()?;
        Ok(Self {
            runtime: Builder::new_multi_thread()
                .worker_threads(3)
                .thread_name("ggyc-net")
                .enable_all()
                .build()?,
            network: Arc::new(Network {
                store,
                endpoint: Default::default(),
                presence: Mutex::default(),
                lan_hints: Mutex::default(),
                paths: Default::default(),
                files: Default::default(),
            }),
            jobs: Default::default(),
        })
    }

    fn media(&self, id: i64) -> Option<Arc<Media>> {
        self.jobs.lock().get(&id)?.media.clone()
    }

    fn request(&self, request: Request) -> Result<Value> {
        let store = &self.network.store;
        match request {
            Request::NetworkSims => return Ok(network::sim_options()),
            Request::Info => {
                let devices: Vec<_> = store
                    .devices()?
                    .into_iter()
                    .map(|d| json!({"name": d.name, "id": d.id.to_string(), "platform": d.platform, "files": d.files}))
                    .collect();
                return Ok(
                    json!({"id":store.secret_key()?.public().to_string(),"devices":devices}),
                );
            }
            Request::NetworkChange => {
                self.network.files.reconnect();
                self.network.presence.lock().clear();
                self.network.lan_hints.lock().clear();
                if let Some(endpoint) = self.network.endpoint.get().map(|client| client.endpoint.clone()) {
                    self.runtime
                        .spawn(async move { endpoint.network_change().await });
                }
            }
            Request::Rename { device, name } => {
                store.rename_device(parse_id(&device)?, &name)?;
            }
            Request::Forget { device } => {
                let id = parse_id(&device)?;
                store.remove_devices(&[id])?;
                self.network.presence.lock().forget(id);
                self.network.lan_hints.lock().remove(&device);
                self.network.paths.forget(id);
                let _runtime = self.runtime.enter();
                self.network.forget_files(&device);
            }
            Request::Files { device, command } => {
                let _runtime = self.runtime.enter();
                return self.network.files(&self.jobs, &device, command);
            }
            Request::Start { id, task } => self.start(id, task)?,
            Request::Action { id, action } => {
                let accepted = self.media(id).context("会话已关闭")?.action(action)?;
                return Ok(json!({"accepted":accepted}));
            }
            Request::Close { id } => {
                let job = self.jobs.lock().remove(&id);
                if let Some(job) = job {
                    job.events.close();
                    if let Some(media) = &job.media {
                        media.stop();
                    }
                    // 先标记取消再归还名额，见 Network::schedule。
                    job.cancel.cancel();
                    self.network.release(&job);
                }
            }
        }
        Ok(json!({}))
    }

    fn start(&self, id: i64, task: Task) -> Result<()> {
        let events = Arc::new(Events::default());
        let job = Arc::new(Job {
            cancel: CancellationToken::new(),
            exclusive: matches!(task, Task::Connect { .. } | Task::Probe { .. }),
            media: if let Task::Connect {
                control, preset, ..
            } = &task
            {
                Some(Arc::new(Media::new(*control, *preset, events.clone())))
            } else {
                None
            },
            events,
            tickets: Mutex::default(),
        });
        {
            let mut jobs = self.jobs.lock();
            ensure!(!jobs.contains_key(&id), "请求已存在");
            ensure!(
                !job.exclusive || !jobs.values().any(|j| j.exclusive),
                "测速和远程会话不能同时进行"
            );
            jobs.insert(id, job.clone());
        }
        let network = self.network.clone();
        let run = job.clone();
        self.runtime.spawn(finish(job, async move { network.run(&run, task).await }));
        Ok(())
    }
}

/// 任务崩溃时走不到 [`finish`] 的末尾，界面靠这里拿到结果。
struct Crashed(Arc<Job>);

impl Drop for Crashed {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        if let Some(media) = &self.0.media {
            media.stop();
        }
        self.0.events.send(json!({"kind":"error","message":"内部错误，任务已中止"}));
    }
}

/// 跑完任务，把结果交给界面。
async fn finish(job: Arc<Job>, result: impl Future<Output = Result<Value>>) {
    let _crashed = Crashed(job.clone());
    tokio::pin!(result);
    let result = tokio::select! {
        // 已取消时不再推进任务。
        biased;
        _ = job.cancel.cancelled() => {
            // 让已开流会话有机会按顺序发 ReleaseAll、StopStream，未连通的任务直接丢弃。
            if job.media.as_ref().is_some_and(|m| m.started()) {
                let _ = tokio::time::timeout(Duration::from_millis(500), &mut result).await;
            }
            return;
        }
        result = &mut result => result,
    };
    if let Some(media) = &job.media {
        media.stop();
    }
    job.events.send(match result {
        Ok(value) => json!({"kind":"done","result":value}),
        Err(error) => json!({"kind":"error","message":format!("{error:#}")}),
    });
}
