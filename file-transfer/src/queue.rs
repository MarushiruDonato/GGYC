//! 主控端的传输任务队列。一个任务是用户选的一个文件或文件夹。
//!
//! 任务只在有连接时运行。暂停、断线、关窗后任务留在队列里，继续时重新核对两边的文件：
//! 已经传完的跳过，传了一半的从断点接着传，接不上就从头传并提示。

use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, oneshot},
    task::JoinSet,
};
use tokio_util::sync::CancellationToken;

use crate::{
    body::{Blocking, Progress},
    fs,
    proto::{Code, Entry, Failure, FileInfo, Policy, Reply, Saved, Target, TaskRoot},
    remote::Remote,
    server::blocking,
};

/// 同时运行的任务数。
const MAX_RUNNING: usize = 3;
/// 所有任务合计同时传的文件数。大文件算 [`BIG_COST`] 个。
const MAX_FILES: usize = 8;
const BIG_COST: u32 = 4;
const BIG_FILE: u64 = 8 * 1024 * 1024;
const TICK: Duration = Duration::from_millis(500);
/// 运行中每隔这么多个 [`TICK`] 保存一次，程序被强行结束时也能续传。
const SAVE_EVERY: u32 = 10;
/// 连着有变化时，两次保存至少隔这么久。
const SAVE_GAP: Duration = Duration::from_millis(500);
/// 关窗后还留着这么多条已结束的记录。
const HISTORY: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// 本机 → 远端
    Upload,
    /// 远端 → 本机
    Download,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    Waiting,
    /// 正在展开文件夹、和对方核对
    Preparing,
    /// 正在核对上次已传的部分
    Checking,
    Running,
    Paused,
    /// 连接断了
    Interrupted,
    Failed(String),
    Done,
    Cancelled,
}

impl TaskState {
    pub fn is_active(&self) -> bool {
        matches!(self, Self::Preparing | Self::Checking | Self::Running)
    }

    /// 已完成或已取消，不会再有进展。
    pub fn is_finished(&self) -> bool {
        matches!(self, Self::Done | Self::Cancelled)
    }

    pub fn can_resume(&self) -> bool {
        matches!(self, Self::Paused | Self::Interrupted | Self::Failed(_))
    }

    pub fn can_pause(&self) -> bool {
        self.is_active() || *self == Self::Waiting
    }
}

/// 要传的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// 在来源电脑上的绝对路径
    pub path: String,
    pub name: String,
    pub dir: bool,
    /// 文件夹填 0，开始后再统计
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskView {
    pub id: u64,
    pub direction: Direction,
    pub name: String,
    pub dir: bool,
    /// 来源的绝对路径
    pub source: String,
    /// 目标目录
    pub dest: String,
    pub state: TaskState,
    pub done: u64,
    pub total: u64,
    pub files_done: usize,
    pub files_total: usize,
    /// 字节每秒
    pub speed: u64,
    /// 上次的进度没接上，从头传的
    pub restarted: bool,
    /// 加入队列、或者最近一次停下的时间，Unix 毫秒
    pub at: i64,
    /// 以前的记录，不是这次打开窗口后传的
    pub past: bool,
}

impl TaskView {
    /// 0 到 1。
    pub fn fraction(&self) -> f32 {
        match self.state {
            TaskState::Done => 1.0,
            _ if self.total == 0 => 0.0,
            _ => (self.done as f64 / self.total as f64).clamp(0.0, 1.0) as f32,
        }
    }

    pub fn remaining(&self) -> Option<Duration> {
        (self.speed > 0 && self.state == TaskState::Running)
            .then(|| Duration::from_secs(self.total.saturating_sub(self.done) / self.speed))
    }
}

/// 等用户决定的同名文件。
#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub id: u64,
    pub task: u64,
    pub direction: Direction,
    /// 目标目录内的相对路径
    pub rel: String,
    pub source: FileInfo,
    pub existing: FileInfo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Skip,
    KeepBoth,
    Overwrite,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    /// 按加入的先后排列
    pub tasks: Vec<TaskView>,
    /// 当前要问用户的一个，答复后换下一个
    pub conflict: Option<Conflict>,
    pub upload_speed: u64,
    pub download_speed: u64,
}

impl Snapshot {
    /// 关窗或退出时会被中断的任务数。
    pub fn unfinished(&self) -> usize {
        self.tasks.iter().filter(|t| t.state.can_pause()).count()
    }

    /// 未完成任务的总进度，0 到 1。
    pub fn fraction(&self) -> f32 {
        let open = || self.tasks.iter().filter(|t| !t.state.is_finished());
        let total: u64 = open().map(|t| t.total).sum();
        if total == 0 { 0.0 } else { (open().map(|t| t.done.min(t.total)).sum::<u64>() as f64 / total as f64) as f32 }
    }
}

/// 存盘的未完成任务。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedTask {
    uuid: String,
    direction: Direction,
    source: String,
    dest: String,
    name: String,
    dir: bool,
    #[serde(default)]
    done: u64,
    #[serde(default)]
    total: u64,
    /// 有未完成部分的文件，以及用户对它的同名文件选过的处理方式
    #[serde(default)]
    partial: BTreeMap<String, Policy>,
    /// 其中收的一方已经开始收的。只有这些才可能其实已经传完
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    begun: BTreeSet<String>,
    /// 对方当时登录的用户
    #[serde(default)]
    user: Option<String>,
    /// 加入队列、或者最近一次停下的时间，Unix 毫秒
    #[serde(default)]
    at: i64,
    /// 单个文件实际保存的名字，和 `name` 不同时才有
    #[serde(default, skip_serializing_if = "Option::is_none")]
    saved_as: Option<String>,
}

/// 存盘的已结束记录，只用来显示。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PastTask {
    task: SavedTask,
    files: usize,
    cancelled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SavedQueue {
    #[serde(default)]
    pub tasks: Vec<SavedTask>,
    /// 已取消、对方的未完成部分还没确认清掉的上传任务
    #[serde(default)]
    pub discards: Vec<SavedTask>,
    /// 最近结束的记录
    #[serde(default)]
    pub history: Vec<PastTask>,
}

impl SavedQueue {
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty() && self.discards.is_empty() && self.history.is_empty()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Pause,
    Cancel,
}

struct Task {
    id: u64,
    core: SavedTask,
    state: TaskState,
    /// 从存盘的队列里读出来的：不知道以前传完了哪些文件，对方可能已有完整的
    loaded: bool,
    restarted: bool,
    /// 从存盘的记录里读出来的
    past: bool,
    files_done: usize,
    files_total: usize,
    /// 本次运行里已经处理完的文件（相对路径）
    finished: HashSet<String>,
    /// 同名时用户选择跳过的文件，不再算进这个任务
    skipped: HashSet<String>,
    done: Arc<AtomicU64>,
    /// 这次运行传过的文件内容，算速度用。续传跳过的部分不算
    moved: Arc<AtomicU64>,
    /// 其中实际经过网络的字节，压缩后会少一些
    wire: Arc<AtomicU64>,
    moved_seen: u64,
    speed: f64,
    cancel: Option<(CancellationToken, Arc<Mutex<Stop>>)>,
}

impl Task {
    fn new(id: u64, core: SavedTask, state: TaskState, loaded: bool) -> Self {
        Self {
            id,
            done: Arc::new(core.done.into()),
            core,
            state,
            loaded,
            restarted: false,
            past: false,
            files_done: 0,
            files_total: 0,
            finished: HashSet::new(),
            skipped: HashSet::new(),
            moved: Arc::default(),
            wire: Arc::default(),
            moved_seen: 0,
            speed: 0.0,
            cancel: None,
        }
    }

    fn view(&self) -> TaskView {
        TaskView {
            id: self.id,
            direction: self.core.direction,
            name: self.core.name.clone(),
            dir: self.core.dir,
            source: self.core.source.clone(),
            dest: self.core.dest.clone(),
            state: self.state.clone(),
            done: self.done.load(Ordering::Relaxed),
            total: self.core.total,
            files_done: self.files_done,
            files_total: self.files_total,
            speed: if self.state.is_active() { self.speed as u64 } else { 0 },
            restarted: self.restarted,
            at: self.core.at,
            past: self.past,
        }
    }

    fn saved(&self) -> SavedTask {
        SavedTask { done: self.done.load(Ordering::Relaxed), ..self.core.clone() }
    }

    fn past(&self) -> PastTask {
        PastTask { task: self.saved(), files: self.files_done, cancelled: self.state == TaskState::Cancelled }
    }

    /// 换到一个停下的状态，记下时间。
    fn settle(&mut self, state: TaskState) {
        self.state = state;
        self.core.at = now_ms();
    }

    /// 还没有传过任何内容，取消以后不值得留一条记录。
    fn untouched(&self) -> bool {
        self.files_done == 0 && self.core.done == 0 && self.moved.load(Ordering::Relaxed) == 0
    }
}

#[derive(Default)]
struct State {
    next_id: u64,
    tasks: Vec<Task>,
    remote: Option<Remote>,
    conflicts: VecDeque<(Conflict, oneshot::Sender<Decision>)>,
    /// 用户选了“均按此方式处理”
    decision: Option<Decision>,
    /// 接不上进度、从头传了的文件名，还没提示过
    restarted: Vec<String>,
    discards: Vec<SavedTask>,
    ticking: bool,
}

impl State {
    fn task(&mut self, id: u64) -> Option<&mut Task> {
        self.tasks.iter_mut().find(|t| t.id == id)
    }

    /// 上传任务要清的部分在对方电脑上：清掉之前一直记着，中途退出下次接着清。
    fn remember_discard(&mut self, task: &SavedTask) {
        if task.direction == Direction::Upload && !task.partial.is_empty() && !self.discards.contains(task) {
            self.discards.push(task.clone());
        }
    }
}

type Save = Box<dyn Fn(&SavedQueue) + Send + Sync>;

struct Inner {
    rt: tokio::runtime::Handle,
    state: Mutex<State>,
    files: Arc<Semaphore>,
    version: AtomicU64,
    /// 保存时一直持有，后保存的内容不会被先保存的覆盖。不用再保存时为空
    save: Mutex<Option<Save>>,
    /// 有变化还没保存
    unsaved: AtomicBool,
    /// 后台正在保存，或者刚保存完在等下一次
    saving: AtomicBool,
}

/// 一台设备的任务队列。克隆共享同一个队列。
#[derive(Clone)]
pub struct Queue(Arc<Inner>);

impl Queue {
    /// `save` 在未完成的任务变化后调用，在后台线程上，连着的变化会合并。上次没完成的任务恢复成已暂停。
    pub fn new(rt: tokio::runtime::Handle, saved: SavedQueue, save: impl Fn(&SavedQueue) + Send + Sync + 'static) -> Self {
        let mut state = State { discards: saved.discards, ..Default::default() };
        for PastTask { task, files, cancelled } in saved.history {
            state.next_id += 1;
            let to = if cancelled { TaskState::Cancelled } else { TaskState::Done };
            let task = Task { past: true, files_done: files, files_total: files, ..Task::new(state.next_id, task, to, true) };
            state.tasks.push(task);
        }
        for core in saved.tasks {
            state.next_id += 1;
            state.tasks.push(Task::new(state.next_id, core, TaskState::Paused, true));
        }
        Self(Arc::new(Inner {
            rt,
            state: Mutex::new(state),
            files: Arc::new(Semaphore::new(MAX_FILES)),
            version: AtomicU64::new(1),
            save: Mutex::new(Some(Box::new(save))),
            unsaved: AtomicBool::new(false),
            saving: AtomicBool::new(false),
        }))
    }

    /// 内容变化时递增，界面按它决定要不要重画。
    pub fn version(&self) -> u64 {
        self.0.version.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.0.state.lock();
        let tasks: Vec<_> = state.tasks.iter().map(Task::view).collect();
        let speed = |d| tasks.iter().filter(|t| t.direction == d).map(|t| t.speed).sum();
        Snapshot {
            upload_speed: speed(Direction::Upload),
            download_speed: speed(Direction::Download),
            conflict: state.conflicts.front().map(|(c, _)| c.clone()),
            tasks,
        }
    }

    /// 取走要显示的一次性提示。界面一次只显示一条，同时从头传的几个文件合成一句。
    pub fn take_notices(&self) -> Vec<String> {
        let names = std::mem::take(&mut self.0.state.lock().restarted);
        let what = match names.as_slice() {
            [] => return Vec::new(),
            [one] => format!("“{one}”"),
            [one, ..] => format!("“{one}”等 {} 个文件", names.len()),
        };
        vec![format!("{what}已变化，无法接续上次进度，已重新开始")]
    }

    /// 连上了，或者断开了（`None`）。
    pub fn set_remote(&self, remote: Option<Remote>) {
        let discards = {
            let mut state = self.0.state.lock();
            state.remote = remote.clone();
            if remote.is_some() { state.discards.clone() } else { Vec::new() }
        };
        for task in discards {
            self.discard(task);
        }
        self.pump();
    }

    /// 加入任务。同样的来源和目标还没传完时不重复加。
    pub fn add(&self, direction: Direction, items: Vec<Item>, dest: &str) {
        {
            let mut state = self.0.state.lock();
            let open = |t: &&Task| t.core.direction == direction && t.core.dest == dest && !t.state.is_finished();
            let mut sources: HashSet<_> = state.tasks.iter().filter(open).map(|t| t.core.source.clone()).collect();
            for item in items {
                if !sources.insert(item.path.clone()) {
                    continue;
                }
                state.next_id += 1;
                let core = SavedTask {
                    uuid: random_id(),
                    direction,
                    source: item.path,
                    dest: dest.to_owned(),
                    name: item.name,
                    dir: item.dir,
                    done: 0,
                    total: item.size,
                    partial: BTreeMap::new(),
                    begun: BTreeSet::new(),
                    user: None,
                    at: now_ms(),
                    saved_as: None,
                };
                let id = state.next_id;
                state.tasks.push(Task::new(id, core, TaskState::Waiting, false));
            }
        }
        self.pump();
        self.save();
    }

    pub fn pause(&self, id: u64) {
        self.stop(|t| t.id == id && t.state.can_pause(), Stop::Pause);
    }

    pub fn pause_all(&self) {
        self.stop(|t| t.state.can_pause(), Stop::Pause);
    }

    pub fn cancel(&self, id: u64) {
        self.stop(|t| t.id == id && !t.state.is_finished(), Stop::Cancel);
    }

    pub fn cancel_all(&self) {
        self.stop(|t| !t.state.is_finished(), Stop::Cancel);
    }

    pub fn resume(&self, id: u64) {
        self.resume_where(|t| t.id == id);
    }

    pub fn resume_all(&self) {
        self.resume_where(|_| true);
    }

    fn resume_where(&self, which: impl Fn(&Task) -> bool) {
        for task in self.0.state.lock().tasks.iter_mut().filter(|t| t.state.can_resume() && which(t)) {
            task.state = TaskState::Waiting;
        }
        self.pump();
    }

    /// 去掉一条已结束的记录。
    pub fn remove(&self, id: u64) {
        self.0.state.lock().tasks.retain(|t| t.id != id || !t.state.is_finished());
        self.0.bump();
        self.save();
    }

    /// 任务的文件或文件夹在本机的位置：上传的是来源，下载的是保存到的地方。
    pub fn local_path(&self, id: u64) -> Option<PathBuf> {
        let mut state = self.0.state.lock();
        let core = &state.task(id)?.core;
        Some(match core.direction {
            Direction::Upload => PathBuf::from(&core.source),
            Direction::Download => Path::new(&core.dest).join(core.saved_as.as_ref().unwrap_or(&core.name)),
        })
    }

    pub fn clear_finished(&self) {
        self.0.state.lock().tasks.retain(|t| !t.state.is_finished());
        self.0.bump();
        self.save();
    }

    /// 答复一个同名询问。`always` 为真时，这个窗口之后的同名文件都照此处理。
    pub fn resolve(&self, conflict: u64, decision: Decision, always: bool) {
        {
            let mut state = self.0.state.lock();
            if always {
                state.decision = Some(decision);
                for (_, tx) in state.conflicts.drain(..) {
                    let _ = tx.send(decision);
                }
            } else if let Some(at) = state.conflicts.iter().position(|(c, _)| c.id == conflict)
                && let Some((_, tx)) = state.conflicts.remove(at)
            {
                let _ = tx.send(decision);
            }
        }
        self.0.bump();
    }

    /// 全部暂停，等正在传的停下来并保存。关窗和退出时用。
    pub async fn shutdown(&self) {
        self.pause_all();
        for _ in 0..50 {
            if !self.0.state.lock().tasks.iter().any(|t| t.cancel.is_some()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        self.0.state.lock().remote = None;
        self.0.unsaved.store(true, Ordering::SeqCst);
        let queue = self.clone();
        let _ = self.0.rt.spawn_blocking(move || queue.write_saved()).await;
    }

    /// 之后不再保存，正在保存的先等它写完。删掉存盘文件前调用，免得又被写出来。
    pub fn stop_saving(&self) {
        *self.0.save.lock() = None;
    }

    fn stop(&self, which: impl Fn(&Task) -> bool, how: Stop) {
        let mut discards = Vec::new();
        {
            let mut state = self.0.state.lock();
            for task in state.tasks.iter_mut().filter(|t| which(t)) {
                if let Some((token, stop)) = &task.cancel {
                    // 状态在任务真正停下后更新。停下之前又点了暂停的，仍按取消算
                    if how == Stop::Cancel {
                        *stop.lock() = how;
                    }
                    token.cancel();
                } else if how == Stop::Pause {
                    task.settle(TaskState::Paused);
                } else {
                    task.settle(TaskState::Cancelled);
                    discards.push(task.saved());
                }
            }
            state.tasks.retain(|t| t.state != TaskState::Cancelled || !t.untouched());
            // 和改状态在同一把锁里，关窗时的保存不会漏掉
            for task in &discards {
                state.remember_discard(task);
            }
        }
        for task in discards {
            self.discard(task);
        }
        self.pump();
        self.save();
    }

    /// 清掉取消的任务留下的未完成部分。
    fn discard(&self, task: SavedTask) {
        if task.partial.is_empty() {
            return;
        }
        let queue = self.clone();
        let remote = {
            let mut state = self.0.state.lock();
            state.remember_discard(&task);
            state.remote.clone()
        };
        self.0.rt.spawn(async move {
            let parts: Vec<_> = task.partial.keys().map(|rel| (rel.clone(), part_id(&task.uuid, rel))).collect();
            let result = match (task.direction, remote) {
                (Direction::Download, _) => {
                    let dir = task.dest.clone();
                    blocking(move || fs::discard(Path::new(&dir), &parts)).await
                }
                (Direction::Upload, Some(remote)) => match remote.begin(&task.uuid, root(&task)).await {
                    Ok(_) => remote.discard(&task.uuid, &task.dest, parts).await,
                    Err(e) => Err(e),
                },
                (Direction::Upload, None) => Err(Failure::link("未连接")),
            };
            if let Err(e) = &result {
                diag::warn!("files: leftover parts not removed yet: {:?}", e.code);
                // 连不上的下次再清
                if matches!(e.code, Code::Link | Code::NoUser) {
                    return;
                }
            }
            queue.0.state.lock().discards.retain(|t| *t != task);
            queue.save();
        });
    }

    /// 记下有变化，由后台保存。不在这里写盘：界面线程不能等，连着传完很多文件时也不必每个都写一遍。
    fn save(&self) {
        self.0.unsaved.store(true, Ordering::SeqCst);
        if !self.0.saving.swap(true, Ordering::SeqCst) {
            self.0.rt.spawn(self.clone().keep_saving());
        }
    }

    async fn keep_saving(self) {
        loop {
            let queue = self.clone();
            let _ = tokio::task::spawn_blocking(move || queue.write_saved()).await;
            tokio::time::sleep(SAVE_GAP).await;
            if self.0.unsaved.load(Ordering::SeqCst) {
                continue;
            }
            self.0.saving.store(false, Ordering::SeqCst);
            // 刚停下时又有变化，而且还没有别的后台任务接手
            if !self.0.unsaved.load(Ordering::SeqCst) || self.0.saving.swap(true, Ordering::SeqCst) {
                return;
            }
        }
    }

    fn write_saved(&self) {
        let save = self.0.save.lock();
        let Some(save) = save.as_ref() else { return };
        if !self.0.unsaved.swap(false, Ordering::SeqCst) {
            return;
        }
        let saved = {
            let state = self.0.state.lock();
            let mut history: Vec<_> = state.tasks.iter().filter(|t| t.state.is_finished()).map(Task::past).collect();
            history.sort_by_key(|p| p.task.at);
            history.drain(..history.len().saturating_sub(HISTORY));
            SavedQueue {
                history,
                tasks: state.tasks.iter().filter(|t| !t.state.is_finished()).map(Task::saved).collect(),
                discards: state.discards.clone(),
            }
        };
        save(&saved);
    }

    /// 有连接、有空位时启动等待中的任务。
    fn pump(&self) {
        let mut state = self.0.state.lock();
        if let Some(remote) = state.remote.clone() {
            let mut running = state.tasks.iter().filter(|t| t.cancel.is_some()).count();
            for task in &mut state.tasks {
                if running >= MAX_RUNNING {
                    break;
                }
                if task.state != TaskState::Waiting || task.cancel.is_some() {
                    continue;
                }
                running += 1;
                let (token, stop) = (CancellationToken::new(), Arc::new(Mutex::new(Stop::Pause)));
                task.cancel = Some((token.clone(), stop.clone()));
                task.state = TaskState::Preparing;
                task.speed = 0.0;
                task.moved_seen = task.moved.load(Ordering::Relaxed);
                self.0.rt.spawn(self.clone().run(task.id, remote.clone(), token, stop));
            }
            if running > 0 && !state.ticking {
                state.ticking = true;
                self.0.rt.spawn(self.clone().tick());
            }
        }
        drop(state);
        self.0.bump();
    }

    /// 有任务在运行时定时算速度、存盘。
    async fn tick(self) {
        let mut last = Instant::now();
        for n in 1u32.. {
            tokio::time::sleep(TICK).await;
            let elapsed = last.elapsed().as_secs_f64();
            last = Instant::now();
            {
                let mut state = self.0.state.lock();
                if !state.tasks.iter().any(|t| t.cancel.is_some()) {
                    state.ticking = false;
                    return;
                }
                for task in state.tasks.iter_mut().filter(|t| t.cancel.is_some()) {
                    let moved = task.moved.load(Ordering::Relaxed);
                    let now = (moved - task.moved_seen) as f64 / elapsed;
                    task.moved_seen = moved;
                    task.speed = if task.speed == 0.0 { now } else { task.speed * 0.7 + now * 0.3 };
                }
            }
            self.0.bump();
            if n.is_multiple_of(SAVE_EVERY) {
                self.save();
            }
        }
    }

    async fn run(self, id: u64, remote: Remote, token: CancellationToken, stop: Arc<Mutex<Stop>>) {
        let began = Instant::now();
        let passed = |t: &Task| (t.moved.load(Ordering::Relaxed), t.wire.load(Ordering::Relaxed));
        let before = self.0.state.lock().task(id).map_or((0, 0), |t| passed(t));
        let result = tokio::select! {
            biased;
            _ = token.cancelled() => None,
            result = self.transfer(id, &remote) => Some(result),
        };
        let discard = {
            let mut state = self.0.state.lock();
            state.conflicts.retain(|(c, _)| c.task != id);
            let Some(task) = state.task(id) else { return };
            task.cancel = None;
            // 不写文件名，只留排查速度和失败原因要用的
            let outcome = match &result {
                None if *stop.lock() == Stop::Cancel => "cancelled".to_owned(),
                None => "paused".to_owned(),
                Some(Ok(failed)) if failed.is_empty() => "done".to_owned(),
                Some(Ok(failed)) => format!("{} files failed, first {:?}", failed.len(), failed[0].code),
                Some(Err(e)) => format!("stopped by {:?}", e.code),
            };
            let (now, secs) = (passed(task), began.elapsed().as_secs_f64());
            let (moved, wire) = (now.0 - before.0, now.1 - before.1);
            diag::log!(
                "files: task {id} {:?} {outcome}: files={}/{} moved={moved} wire={wire} secs={secs:.1} avg={:.1}MB/s",
                task.core.direction,
                task.files_done,
                task.files_total,
                moved as f64 / secs.max(0.001) / 1e6
            );
            let to = match result {
                None if *stop.lock() == Stop::Cancel => TaskState::Cancelled,
                None => TaskState::Paused,
                Some(Ok(failed)) if failed.is_empty() => TaskState::Done,
                Some(Ok(failed)) if task.core.dir => {
                    TaskState::Failed(format!("{} 项没有传完：{}", failed.len(), failed[0].message))
                }
                Some(Ok(failed)) => TaskState::Failed(failed[0].message.clone()),
                Some(Err(e)) if e.code == Code::Link => TaskState::Interrupted,
                Some(Err(e)) => TaskState::Failed(e.message),
            };
            task.settle(to);
            let discard = (task.state == TaskState::Cancelled).then(|| task.saved());
            // 同名文件全都跳过了，等于什么也没传
            let nothing = match task.state {
                TaskState::Done => task.files_total == 0 && !task.skipped.is_empty(),
                TaskState::Cancelled => task.untouched(),
                _ => false,
            };
            if nothing {
                state.tasks.retain(|t| t.id != id);
            }
            if let Some(task) = &discard {
                state.remember_discard(task);
            }
            discard
        };
        if let Some(task) = discard {
            self.discard(task);
        }
        self.pump();
        self.save();
    }

    /// 传完一个任务，返回其中单独失败的文件。整个任务没法继续时返回 `Err`。
    async fn transfer(&self, id: u64, remote: &Remote) -> Reply<Vec<Failure>> {
        let Some(core) = self.0.state.lock().task(id).map(|t| t.core.clone()) else { return Ok(Vec::new()) };
        let user = remote.begin(&core.uuid, root(&core)).await?;
        if core.user.as_ref().is_some_and(|before| *before != user) {
            return Err(Failure::new(Code::Denied, format!("对方现在登录的是另一个用户（{user}），请换回原来的用户，或取消后重新传输")));
        }
        let tree = match core.direction {
            Direction::Download => remote.walk(&core.uuid, &core.source).await?,
            Direction::Upload => {
                let source = PathBuf::from(&core.source);
                Blocking::new().run(move |cancel| fs::walk(&source, cancel)).await??
            }
        };
        let mut failed: Vec<Failure> =
            tree.unreadable.iter().map(|rel| Failure::new(Code::Denied, format!("无法读取“{rel}”"))).collect();
        let name = core.name.clone();
        let full = |rel: &str| if rel.is_empty() { name.clone() } else { format!("{name}/{rel}") };
        let (dirs, files): (Vec<Entry>, Vec<Entry>) = tree.entries.into_iter().partition(|e| e.dir);

        let files: Vec<Entry> = {
            let mut state = self.0.state.lock();
            let Some(task) = state.task(id) else { return Ok(Vec::new()) };
            task.core.user = Some(user);
            let files: Vec<Entry> = files.into_iter().filter(|e| !task.skipped.contains(&e.name)).collect();
            task.core.total = files.iter().map(|e| e.size).sum();
            task.files_total = files.len();
            // 边传边改名、删除时，以前传过的不一定还在这次的列表里
            let before = files.iter().filter(|e| task.finished.contains(&e.name));
            task.files_done = before.clone().count();
            task.done.store(before.map(|e| e.size).sum(), Ordering::Relaxed);
            task.state = TaskState::Running;
            files.into_iter().filter(|e| !task.finished.contains(&e.name)).collect()
        };
        self.0.bump();

        if core.dir {
            let rels = std::iter::once(core.name.clone())
                .chain(dirs.iter().map(|e| full(&e.name)))
                // 名字不合法的目录，里面的文件会各自报错
                .filter(|rel| fs::join_rel(Path::new(""), rel).is_ok())
                .collect();
            match core.direction {
                Direction::Upload => remote.make_dirs(&core.uuid, &core.dest, rels).await?,
                Direction::Download => {
                    let dest = PathBuf::from(&core.dest);
                    blocking(move || fs::make_dirs(&dest, &rels)).await?
                }
            }
        }

        let mut copies = JoinSet::new();
        let core = Arc::new(core);
        let mut files = files.into_iter();
        let mut next = files.next();
        loop {
            tokio::select! {
                Some(joined) = copies.join_next(), if !copies.is_empty() => {
                    match joined.unwrap_or_else(|e| Err(Failure::new(Code::Other, format!("内部错误：{e}")))) {
                        Ok(()) => {}
                        Err(e) if matches!(e.code, Code::Link | Code::NoUser | Code::DiskFull) => return Err(e),
                        Err(e) => failed.push(e),
                    }
                }
                permit = self.permit(next.as_ref().map_or(0, |e| e.size)), if next.is_some() => {
                    if let Some(entry) = next.take() {
                        let rel = full(&entry.name);
                        copies.spawn(self.clone().copy(id, remote.clone(), core.clone(), entry, rel, permit));
                    }
                    next = files.next();
                }
                else => return Ok(failed),
            }
        }
    }

    async fn permit(&self, size: u64) -> OwnedSemaphorePermit {
        let cost = if size >= BIG_FILE { BIG_COST } else { 1 };
        self.0.files.clone().acquire_many_owned(cost).await.expect("never closed")
    }

    /// 传一个文件，直到传完、用户选择跳过，或者失败。
    async fn copy(self, id: u64, remote: Remote, core: Arc<SavedTask>, entry: Entry, rel: String, permit: OwnedSemaphorePermit) -> Reply<()> {
        let mut permit = Some(permit);
        let (done, moved, wire, mut policy) = {
            let mut state = self.0.state.lock();
            let Some(task) = state.task(id) else { return Ok(()) };
            if task.loaded && !task.core.partial.contains_key(&rel) {
                // 没留下未完成部分，可能是还没轮到，也可能早就传完了
                task.core.begun.insert(rel.clone());
            }
            let policy = *task.core.partial.entry(rel.clone()).or_default();
            (task.done.clone(), task.moved.clone(), task.wire.clone(), policy)
        };
        let counted = AtomicU64::new(0);
        // 加上差值，偏小时按补码回绕，等于减去
        let count = |to: u64| {
            let before = counted.swap(to, Ordering::Relaxed);
            done.fetch_add(to.wrapping_sub(before), Ordering::Relaxed);
        };
        let report = |p: Progress| match p {
            Progress::Checking => self.phase(id, TaskState::Checking),
            Progress::Started { offset, restarted } => {
                count(offset);
                self.begun(id, &rel, true);
                self.phase(id, TaskState::Running);
                if restarted {
                    self.restarted(id, &rel);
                }
            }
            Progress::Bytes { file, wire: sent } => {
                counted.fetch_add(file, Ordering::Relaxed);
                done.fetch_add(file, Ordering::Relaxed);
                moved.fetch_add(file, Ordering::Relaxed);
                wire.fetch_add(sent, Ordering::Relaxed);
            }
        };
        let mut retried = false;
        let saved = loop {
            let resumed = self.0.state.lock().task(id).is_some_and(|t| t.core.begun.contains(&rel));
            let target = Target { dir: core.dest.clone(), rel: rel.clone(), part: part_id(&core.uuid, &rel), policy, resumed };
            let result: Reply<Saved> = match core.direction {
                Direction::Upload => {
                    let mut path = PathBuf::from(&core.source);
                    path.extend(entry.name.split('/').filter(|p| !p.is_empty()));
                    remote.upload(&core.uuid, &path, target, &report).await
                }
                Direction::Download => {
                    let path = if entry.name.is_empty() { core.source.clone() } else { format!("{}/{}", core.source, entry.name) };
                    remote.download(&core.uuid, &path, &target, &report).await
                }
            };
            let failure = match result {
                Ok(saved) => break saved,
                Err(failure) => failure,
            };
            if failure.code == Code::Corrupt {
                // 收的一方已经把坏掉的部分删了
                self.begun(id, &rel, false);
            }
            match (failure.code, failure.existing) {
                (Code::Exists, Some(existing)) if policy == Policy::Ask => {
                    // 等用户决定时让别的文件先传
                    drop(permit.take());
                    let source = FileInfo { size: entry.size, mtime: entry.mtime, exec: false };
                    match self.ask(id, core.direction, &rel, source, existing).await {
                        Decision::Skip => {
                            // 传输途中才冒出同名文件的话，已经收下的内容也不要了
                            let partial = BTreeMap::from([(rel.clone(), policy)]);
                            self.discard(SavedTask { partial, ..(*core).clone() });
                            count(0);
                            if let Some(task) = self.0.state.lock().task(id) {
                                task.core.partial.remove(&rel);
                                task.core.begun.remove(&rel);
                                task.core.total = task.core.total.saturating_sub(entry.size);
                                task.files_total = task.files_total.saturating_sub(1);
                                task.skipped.insert(entry.name);
                            }
                            return Ok(());
                        }
                        Decision::KeepBoth => policy = Policy::KeepBoth,
                        Decision::Overwrite => policy = Policy::Overwrite,
                    }
                    if let Some(task) = self.0.state.lock().task(id) {
                        task.core.partial.insert(rel.clone(), policy);
                    }
                    permit = Some(self.permit(entry.size).await);
                }
                // 源文件正在被改，或者留下的部分坏了：再试一次
                (Code::SourceChanged | Code::Corrupt, _) if !retried => {
                    retried = true;
                }
                _ => return Err(failure),
            }
        };
        count(entry.size);
        drop(permit);
        if let Some(task) = self.0.state.lock().task(id) {
            task.core.partial.remove(&rel);
            task.core.begun.remove(&rel);
            if !task.core.dir && saved.rel != task.core.name {
                task.core.saved_as = Some(saved.rel);
            }
            task.finished.insert(entry.name);
            task.files_done += 1;
        }
        Ok(())
    }

    fn phase(&self, id: u64, to: TaskState) {
        let mut state = self.0.state.lock();
        // 核对只对单个文件显示，文件夹里同时还有别的文件在传
        if let Some(task) = state.task(id)
            && task.cancel.is_some()
            && !(task.core.dir && to == TaskState::Checking)
            && task.state != to
        {
            task.state = to;
            drop(state);
            self.0.bump();
        }
    }

    fn begun(&self, id: u64, rel: &str, yes: bool) {
        if let Some(task) = self.0.state.lock().task(id) {
            if yes {
                task.core.begun.insert(rel.to_owned());
            } else {
                task.core.begun.remove(rel);
            }
        }
    }

    fn restarted(&self, id: u64, rel: &str) {
        let mut state = self.0.state.lock();
        if let Some(task) = state.task(id) {
            task.restarted = true;
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        state.restarted.push(name.to_owned());
        drop(state);
        self.0.bump();
    }

    async fn ask(&self, task: u64, direction: Direction, rel: &str, source: FileInfo, existing: FileInfo) -> Decision {
        let answer = {
            let mut state = self.0.state.lock();
            if let Some(decision) = state.decision {
                return decision;
            }
            state.next_id += 1;
            let conflict = Conflict { id: state.next_id, task, direction, rel: rel.to_owned(), source, existing };
            let (tx, rx) = oneshot::channel();
            state.conflicts.push_back((conflict, tx));
            rx
        };
        self.0.bump();
        // 任务停下时询问跟着撤掉，这个 future 也会被丢弃
        match answer.await {
            Ok(decision) => decision,
            Err(_) => std::future::pending().await,
        }
    }
}

impl Inner {
    fn bump(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }
}

fn root(task: &SavedTask) -> TaskRoot {
    match task.direction {
        Direction::Upload => TaskRoot::Write { dir: task.dest.clone(), name: task.name.clone() },
        Direction::Download => TaskRoot::Read { path: task.source.clone() },
    }
}

/// 现在的 Unix 毫秒，和 [`TaskView::at`] 同一个钟。
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn random_id() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("the system random source is always available");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn part_id(uuid: &str, rel: &str) -> String {
    blake3::hash(format!("{uuid}/{rel}").as_bytes()).to_hex()[..32].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn files_restarting_together_are_all_counted() {
        let queue = Queue::new(tokio::runtime::Handle::current(), SavedQueue::default(), |_| {});
        queue.restarted(1, "a/first.bin");
        queue.restarted(1, "a/second.bin");
        let notices = queue.take_notices();
        assert_eq!(notices.len(), 1, "界面一次只显示一条");
        assert!(notices[0].contains("first.bin") && notices[0].contains("2 个文件"), "{notices:?}");
        assert!(queue.take_notices().is_empty());
    }
}
