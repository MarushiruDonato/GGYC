//! 主控端看到的对方：每个方法开一条流，做一个操作。

use std::{future::Future, path::Path, pin::Pin, sync::Arc};

use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::{
    body::{self, OnProgress},
    fs::Tree,
    proto::{Batch, Entry, Failure, Outcome, Places, Reply, Request, STREAM_OP, Saved, Target, TaskRoot, VERSION, chunk_strings, read_reply, write_frame},
};

pub type Rx = Box<dyn AsyncRead + Send + Unpin>;
pub type Tx = Box<dyn AsyncWrite + Send + Unpin>;
pub type OpenFuture = Pin<Box<dyn Future<Output = std::io::Result<(Rx, Tx)>> + Send>>;

/// 一条到对方的连接。克隆共享同一条连接。
#[derive(Clone)]
pub struct Remote {
    open: Arc<dyn Fn() -> OpenFuture + Send + Sync>,
}

impl Remote {
    /// `open` 在连接上开一条新的双向流。
    pub fn new(open: impl Fn() -> OpenFuture + Send + Sync + 'static) -> Self {
        Self { open: Arc::new(open) }
    }

    async fn request(&self, request: &Request) -> Reply<(Rx, Tx)> {
        let (rx, mut tx) = (self.open)().await.map_err(Failure::link)?;
        tx.write_all(&[STREAM_OP]).await.map_err(Failure::link)?;
        write_frame(&mut tx, request).await?;
        Ok((rx, tx))
    }

    async fn call<T: DeserializeOwned>(&self, request: &Request) -> Reply<T> {
        // 对方把流的结束当作取消，答复读完之前不能丢掉 tx
        let (mut rx, _tx) = self.request(request).await?;
        read_reply(&mut rx).await
    }

    async fn entries(&self, request: &Request) -> Reply<Tree> {
        let (mut rx, _tx) = self.request(request).await?;
        let mut tree = Tree::default();
        loop {
            let batch: Batch = read_reply(&mut rx).await?;
            tree.entries.extend(batch.entries);
            tree.unreadable.extend(batch.unreadable);
            if batch.last {
                tree.access = batch.access;
                return Ok(tree);
            }
        }
    }

    pub async fn hello(&self) -> Reply<Places> {
        self.call(&Request::Hello { version: VERSION }).await
    }

    pub async fn list(&self, path: &str) -> Reply<Vec<Entry>> {
        self.listing(path).await.map(|t| t.entries)
    }

    pub async fn listing(&self, path: &str) -> Reply<Tree> {
        self.entries(&Request::List { path: path.into() }).await
    }

    /// 返回新目录的路径。
    pub async fn mkdir(&self, parent: &str, name: &str) -> Reply<String> {
        self.call(&Request::Mkdir { parent: parent.into(), name: name.into() }).await
    }

    pub async fn rename(&self, dir: &str, name: &str, to: &str) -> Reply<()> {
        self.call(&Request::Rename { dir: dir.into(), name: name.into(), to: to.into() }).await
    }

    pub async fn remove(&self, dir: &str, names: Vec<String>) -> Reply<Outcome> {
        self.each_batch(names, |names| Request::Remove { dir: dir.into(), names }).await
    }

    /// 在对方电脑上复制。丢掉返回的 future 就是取消。
    pub async fn copy(&self, dir: &str, names: Vec<String>, to: &str) -> Reply<Outcome> {
        self.each_batch(names, |names| Request::Copy { dir: dir.into(), names, to: to.into() }).await
    }

    async fn each_batch(&self, names: Vec<String>, request: impl Fn(Vec<String>) -> Request) -> Reply<Outcome> {
        let mut all = Outcome::default();
        for names in chunk_strings(names) {
            all.merge(self.call(&request(names)).await?);
        }
        Ok(all)
    }

    /// 返回对方登录用户的标识。
    pub async fn begin(&self, task: &str, root: TaskRoot) -> Reply<String> {
        self.call(&Request::Begin { task: task.into(), root }).await
    }

    pub async fn walk(&self, task: &str, path: &str) -> Reply<Tree> {
        self.entries(&Request::Walk { task: task.into(), path: path.into() }).await
    }

    pub async fn make_dirs(&self, task: &str, dir: &str, rels: Vec<String>) -> Reply<()> {
        for rels in chunk_strings(rels) {
            self.call::<()>(&Request::MakeDirs { task: task.into(), dir: dir.into(), rels }).await?;
        }
        Ok(())
    }

    pub async fn discard(&self, task: &str, dir: &str, parts: Vec<(String, String)>) -> Reply<()> {
        for parts in crate::proto::batches(parts, |(rel, part)| (rel.len() + part.len()) * 2 + 16) {
            self.call::<()>(&Request::Discard { task: task.into(), dir: dir.into(), parts }).await?;
        }
        Ok(())
    }

    /// 从对方取 `path`，存到本机的 `target`。
    pub async fn download(&self, task: &str, path: &str, target: &Target, on: OnProgress<'_>) -> Reply<Saved> {
        let (mut rx, mut tx) = self.request(&Request::Get { task: task.into(), path: path.into() }).await?;
        body::recv(&mut tx, &mut rx, target, on).await
    }

    /// 把本机的 `path` 发给对方，存到对方的 `target`。
    pub async fn upload(&self, task: &str, path: &Path, target: Target, on: OnProgress<'_>) -> Reply<Saved> {
        let (mut rx, mut tx) = self.request(&Request::Put { task: task.into(), target }).await?;
        body::send(&mut tx, &mut rx, path, on).await
    }
}
