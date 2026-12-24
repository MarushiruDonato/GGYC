//! 被主控端访问的一方：处理一条流上的一个操作。以登录用户的身份运行，能访问什么由系统决定。
//!
//! 锁屏以后不能浏览，也不能开始新任务；锁屏前登记过的任务可以继续，但不能超出登记的范围。

use std::{collections::HashMap, path::Path, sync::atomic::AtomicBool};

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{
    body, fs,
    proto::{Batch, Code, Failure, Reply, Request, TaskRoot, batches, entry_cost, read_frame, write_frame},
};

/// 最多记住这么多个任务，超出时忘掉最早的。
const MAX_TASKS: usize = 4096;

pub struct FileServer {
    tasks: Mutex<(u64, HashMap<String, (u64, TaskRoot)>)>,
    locked: Box<dyn Fn() -> bool + Send + Sync>,
}

impl FileServer {
    /// `locked` 返回现在是否锁屏，每个操作都会问一次。
    pub fn new(locked: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self { tasks: Mutex::default(), locked: Box::new(locked) }
    }

    fn unlocked(&self) -> Reply<()> {
        if (self.locked)() {
            Err(Failure::new(Code::Locked, "对方电脑已锁屏，解锁后才能浏览文件或开始新任务"))
        } else {
            Ok(())
        }
    }

    fn begin(&self, task: String, root: TaskRoot) -> Reply<()> {
        match &root {
            TaskRoot::Read { path } => drop(fs::abs_path(path)?),
            TaskRoot::Write { dir, name } => {
                fs::abs_path(dir)?;
                fs::check_name(name)?;
            }
        }
        let mut tasks = self.tasks.lock();
        if tasks.1.get(&task).is_some_and(|(_, known)| *known == root) {
            return Ok(());
        }
        self.unlocked()?;
        if tasks.1.len() >= MAX_TASKS
            && let Some(oldest) = tasks.1.iter().min_by_key(|(_, (at, _))| *at).map(|(id, _)| id.clone())
        {
            tasks.1.remove(&oldest);
        }
        tasks.0 += 1;
        let at = tasks.0;
        tasks.1.insert(task, (at, root));
        Ok(())
    }

    fn root(&self, task: &str) -> Reply<TaskRoot> {
        let tasks = self.tasks.lock();
        tasks.1.get(task).map(|(_, root)| root.clone()).ok_or_else(|| Failure::new(Code::Other, "任务没有登记"))
    }

    fn may_read(&self, task: &str, path: &str) -> Reply<()> {
        match self.root(task)? {
            TaskRoot::Read { path: root } if fs::abs_path(path)?.starts_with(fs::abs_path(&root)?) => Ok(()),
            _ => Err(Failure::new(Code::Denied, "超出了任务的范围")),
        }
    }

    fn may_write(&self, task: &str, dir: &str, rel: &str) -> Reply<()> {
        match self.root(task)? {
            TaskRoot::Write { dir: root, name } if dir == root && rel.split('/').next() == Some(&name) => Ok(()),
            _ => Err(Failure::new(Code::Denied, "超出了任务的范围")),
        }
    }

    /// 处理一条流，对方关掉流时马上停下。
    ///
    /// 核对几十 GB 的已传部分时不读流，单靠读写出错发现不了对方已经取消，会一直占着未完成的文件，
    /// 所以另外盯着读方向。主控端在读完最后的答复之前不会结束它那一侧。
    pub async fn serve_stream<R, W>(&self, mut rx: R, tx: W) -> Reply<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let (mut feed, piped) = {
            let (piped, feed) = tokio::io::simplex(crate::proto::CHUNK * 2);
            (feed, piped)
        };
        tokio::select! {
            done = self.serve(piped, tx) => done,
            _ = async {
                let _ = tokio::io::copy(&mut rx, &mut feed).await;
            } => Err(Failure::link("对方取消了")),
        }
    }

    /// 处理一条流：读一个请求，做完就返回。
    async fn serve<R, W>(&self, mut rx: R, mut tx: W) -> Reply<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let request: Request = read_frame(&mut rx).await?;
        let quiet = |_| {};
        match request {
            Request::Hello { .. } => answer(&mut tx, blocking(|| Ok(fs::places())).await).await,
            Request::List { path } => {
                let listed = match self.unlocked() {
                    Ok(()) => blocking(move || fs::listing(&fs::abs_path(&path)?)).await,
                    Err(e) => Err(e),
                };
                send_entries(&mut tx, listed).await
            }
            Request::Mkdir { parent, name } => {
                let made = match self.unlocked() {
                    Ok(()) => blocking(move || fs::mkdir(&fs::abs_path(&parent)?, &name)).await,
                    Err(e) => Err(e),
                };
                answer(&mut tx, made.map(|p| p.to_string_lossy().into_owned())).await
            }
            Request::Rename { dir, name, to } => {
                let renamed = match self.unlocked() {
                    Ok(()) => blocking(move || fs::rename(&fs::abs_path(&dir)?, &name, &to)).await,
                    Err(e) => Err(e),
                };
                answer(&mut tx, renamed).await
            }
            Request::Remove { dir, names } => {
                let removed = match self.unlocked() {
                    Ok(()) => blocking(move || Ok(fs::remove(&fs::abs_path(&dir)?, &names))).await,
                    Err(e) => Err(e),
                };
                answer(&mut tx, removed).await
            }
            Request::Copy { dir, names, to } => {
                let copied = match self.unlocked() {
                    Ok(()) => fs::copy_until_dropped(dir, names, to, ()).await,
                    Err(e) => Err(e),
                };
                answer(&mut tx, copied).await
            }
            Request::Begin { task, root } => answer(&mut tx, self.begin(task, root).map(|()| fs::user())).await,
            Request::Walk { task, path } => {
                let walked = match self.may_read(&task, &path) {
                    Ok(()) => {
                        let cancel = std::sync::Arc::new(AtomicBool::new(false));
                        let _stop = StopOnDrop(cancel.clone());
                        blocking(move || fs::walk(&fs::abs_path(&path)?, &cancel)).await
                    }
                    Err(e) => Err(e),
                };
                send_entries(&mut tx, walked).await
            }
            Request::MakeDirs { task, dir, rels } => {
                let allowed = rels.iter().try_for_each(|rel| self.may_write(&task, &dir, rel));
                let made = match allowed {
                    Ok(()) => blocking(move || fs::make_dirs(&fs::abs_path(&dir)?, &rels)).await,
                    Err(e) => Err(e),
                };
                answer(&mut tx, made).await
            }
            Request::Get { task, path } => {
                let path = match self.may_read(&task, &path).and_then(|()| fs::abs_path(&path)) {
                    Ok(path) => path,
                    Err(e) => return answer::<_, crate::proto::Offer>(&mut tx, Err(e)).await,
                };
                body::send(&mut tx, &mut rx, Path::new(&path), &quiet).await.map(drop)
            }
            Request::Put { task, target } => match self.may_write(&task, &target.dir, &target.rel) {
                Ok(()) => body::recv(&mut tx, &mut rx, &target, &quiet).await.map(drop),
                Err(e) => answer::<_, crate::proto::Answer>(&mut tx, Err(e)).await,
            },
            Request::Discard { task, dir, parts } => {
                let allowed = parts.iter().try_for_each(|(rel, _)| self.may_write(&task, &dir, rel));
                let done = match allowed {
                    Ok(()) => blocking(move || fs::discard(&fs::abs_path(&dir)?, &parts)).await,
                    Err(e) => Err(e),
                };
                answer(&mut tx, done).await
            }
        }
    }
}

struct StopOnDrop(std::sync::Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Reply<T> + Send + 'static) -> Reply<T> {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| Err(Failure::new(Code::Other, format!("内部错误：{e}"))))
}

async fn answer<W: AsyncWrite + Unpin, T: serde::Serialize>(tx: &mut W, reply: Reply<T>) -> Reply<()> {
    write_frame(tx, &reply).await
}

async fn send_entries<W: AsyncWrite + Unpin>(tx: &mut W, listed: Reply<fs::Tree>) -> Reply<()> {
    let fs::Tree { entries, unreadable, access } = match listed {
        Ok(listed) => listed,
        Err(e) => return answer::<_, Batch>(tx, Err(e)).await,
    };
    for entries in batches(entries, entry_cost) {
        answer(tx, Ok(Batch { entries, last: false, unreadable: Vec::new(), access: None })).await?;
    }
    for unreadable in crate::proto::chunk_strings(unreadable) {
        answer(tx, Ok(Batch { entries: Vec::new(), last: false, unreadable, access: None })).await?;
    }
    answer(tx, Ok(Batch { entries: Vec::new(), last: true, unreadable: Vec::new(), access })).await
}
