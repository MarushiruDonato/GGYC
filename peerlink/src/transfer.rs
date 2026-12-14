//! 文件收发。iroh 连接只做信令，文件数据走 [`crate::punch`] 打通的直连通道，
//! 打洞失败就报错，没有中继兜底。
//!
//! 一条直连通道上可以连续传多个文件，每个文件用一条新的双向流：
//! Offer → Answer → Start → 文件数据 → 1 字节完成确认。
//! 发送方关闭通道表示全部发完。
//!
//! 断点续传：接收方把未完成的数据留在 `<文件名>.part` 里。下次收到同一路径的文件时，
//! 它报告已有的长度和这部分数据的哈希；发送方对自己文件的同一段做哈希，一致就从
//! 断点继续，不一致（不是同一个文件，或文件改过）就从头重传。

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io::{Read, SeekFrom},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use quinn::{RecvStream, SendStream};
use serde::{Deserialize, Serialize};
use tokio::{
    fs::{File, OpenOptions},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
};

use crate::{
    events::{Event, Sink},
    net::{self, ALPN_XFER},
    punch::{self, Tunnel},
    store::{Device, Store},
};

const CHUNK: usize = 256 * 1024;
/// 打洞失败后重新尝试的次数上限（含第一次）。
const PUNCH_ATTEMPTS: usize = 2;

#[derive(Serialize, Deserialize)]
struct Offer {
    /// 相对路径，用 `/` 分隔。
    path: String,
    size: u64,
}

#[derive(Serialize, Deserialize)]
struct Answer {
    /// 接收方已有的字节数，没有可续传的数据时为 0。
    offset: u64,
    /// 已有数据的 BLAKE3 哈希。
    prefix_hash: String,
}

/// 发送方决定的起始位置：接收方报告的 `offset`，或 0（从头重传）。
#[derive(Serialize, Deserialize)]
struct Start {
    offset: u64,
}

/// 待发送的一个文件。
struct Outgoing {
    source: PathBuf,
    /// 对方看到的相对路径。
    path: String,
    size: u64,
}

/// 向已配对的设备发送文件或文件夹（文件夹会保留目录结构）。
pub async fn send(store: &Store, device: &str, paths: &[PathBuf], sink: &Sink) -> Result<()> {
    let endpoint = net::bind(store.secret_key()?, &[]).await?;
    let sent = send_with(&endpoint, store, device, paths, sink).await;
    endpoint.close().await;
    sent
}

/// 同 [`send`]，使用已有的端点。
pub(crate) async fn send_with(
    endpoint: &iroh::Endpoint,
    store: &Store,
    device: &str,
    paths: &[PathBuf],
    sink: &Sink,
) -> Result<()> {
    let target = store.find(device)?;
    let files = collect_files(paths)?;
    if files.is_empty() {
        bail!("没有可发送的文件");
    }
    let local_ips = net::lan_ips(endpoint);
    sink(Event::Connecting { device: target.name.clone() });

    let mut attempt = 1;
    let (conn, tunnel) = loop {
        match connect(endpoint, &target, &local_ips, sink).await {
            Ok(connected) => break connected,
            // 只有打洞这一步值得重试：端口预测有偶然性，换一组新端口可能就成了。
            Err(err) if attempt < PUNCH_ATTEMPTS && format!("{err:#}").contains("打洞失败") => {
                sink(Event::Retrying { error: format!("{err:#}") });
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    };
    sink(Event::Connected { device: target.name.clone(), addr: tunnel.peer_addr() });

    for file in &files {
        send_file(&tunnel, file, sink).await?;
    }
    tunnel.close().await;
    conn.close(0u32.into(), b"done");
    Ok(())
}

/// 经信令联系对方并打通直连通道。
async fn connect(
    endpoint: &iroh::Endpoint,
    target: &Device,
    local_ips: &[Ipv4Addr],
    sink: &Sink,
) -> Result<(iroh::endpoint::Connection, Tunnel)> {
    let conn = endpoint
        .connect(target.id, ALPN_XFER)
        .await
        .context("连接不上对方，确认对方正在运行接收")?;
    sink(Event::Punching);
    let (mut sig_tx, mut sig_rx) = conn.open_bi().await?;
    match punch::establish(&mut sig_tx, &mut sig_rx, true, local_ips).await {
        Ok(tunnel) => Ok((conn, tunnel)),
        Err(err) => {
            // 对方主动断开时，给出它的理由而不是底层的读写错误。
            let closed = tokio::time::timeout(Duration::from_millis(300), conn.closed()).await;
            if let Ok(iroh::endpoint::ConnectionError::ApplicationClosed(close)) = closed {
                let reason = String::from_utf8_lossy(&close.reason);
                if reason.contains("not paired") {
                    bail!("对方的设备列表里没有本机，请重新配对");
                }
                if let Some(theirs) = reason.strip_prefix(FAILED_PREFIX) {
                    bail!("对方报告：{theirs}");
                }
            }
            conn.close(2u32.into(), b"failed");
            Err(err)
        }
    }
}

async fn send_file(tunnel: &Tunnel, file: &Outgoing, sink: &Sink) -> Result<()> {
    let path = file.path.clone();
    let mut source = File::open(&file.source)
        .await
        .with_context(|| format!("打不开文件 {}", file.source.display()))?;

    let (mut tx, mut rx) = tunnel.conn.open_bi().await?;
    net::write_frame(&mut tx, &Offer { path: path.clone(), size: file.size }).await?;
    let answer: Answer = net::read_frame(&mut rx).await?;

    let mut offset = 0;
    if answer.offset > 0 && answer.offset <= file.size {
        sink(Event::ResumeChecking { path: path.clone(), have: answer.offset });
        if hash_prefix(file.source.clone(), answer.offset).await? == answer.prefix_hash {
            offset = answer.offset;
            sink(Event::Resuming { path: path.clone(), offset });
        } else {
            sink(Event::Restarting { path: path.clone() });
        }
    }
    net::write_frame(&mut tx, &Start { offset }).await?;
    source.seek(SeekFrom::Start(offset)).await?;
    // 只发声明的大小：文件在发送过程中变大时，多出来的部分不发，否则对方会拒收。
    let mut source = source.take(file.size - offset);

    let mut progress = Progress::new(&path, file.size, offset, sink);
    let mut buf = vec![0u8; CHUNK];
    let mut sent = offset;
    loop {
        let n = source.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        tx.write_all(&buf[..n]).await.context("发送中断")?;
        sent += n as u64;
        progress.update(sent);
    }
    if sent != file.size {
        // 不能正常结束流，否则对方会当成发完了。
        tx.reset(0u32.into()).ok();
        bail!(
            "{} 在发送过程中变小了（原来 {} 字节，只读到 {sent} 字节），请重新发送",
            file.source.display(),
            file.size
        );
    }
    tx.finish()?;

    // 等对方确认已完整写入磁盘。
    let mut ack = [0u8; 1];
    rx.read_exact(&mut ack).await.context("没有收到对方的完成确认")?;
    progress.finish(sent);
    sink(Event::Sent { path, size: sent });
    Ok(())
}

/// 把命令行给的路径展开成文件列表。文件夹递归展开，相对路径以文件夹名开头。
///
/// 会跟随符号链接，但跳过指回上层文件夹的链接，否则会无限递归。
fn collect_files(paths: &[PathBuf]) -> Result<Vec<Outgoing>> {
    /// `ancestors` 是正在展开的各层文件夹的真实路径。
    fn walk(dir: &Path, prefix: &str, ancestors: &mut HashSet<PathBuf>, out: &mut Vec<Outgoing>) -> Result<()> {
        let real = std::fs::canonicalize(dir).with_context(|| format!("读不了文件夹 {}", dir.display()))?;
        if !ancestors.insert(real.clone()) {
            return Ok(());
        }
        let walked = walk_entries(dir, prefix, ancestors, out);
        ancestors.remove(&real);
        walked
    }

    fn walk_entries(
        dir: &Path,
        prefix: &str,
        ancestors: &mut HashSet<PathBuf>,
        out: &mut Vec<Outgoing>,
    ) -> Result<()> {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .with_context(|| format!("读不了文件夹 {}", dir.display()))?
            .collect::<std::io::Result<_>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = format!("{prefix}/{name}");
            let meta = std::fs::metadata(entry.path())?;
            if meta.is_dir() {
                walk(&entry.path(), &path, ancestors, out)?;
            } else if meta.is_file() {
                out.push(Outgoing { source: entry.path(), path, size: meta.len() });
            }
        }
        Ok(())
    }

    let mut out = Vec::new();
    for given in paths {
        // 规范化后才能取到 `.` 或 `dir\` 这类写法的真实名字。
        let full = std::fs::canonicalize(given).with_context(|| format!("找不到 {}", given.display()))?;
        let name = full
            .file_name()
            .with_context(|| format!("{} 没有可用的名字（不能直接发送整个盘）", given.display()))?
            .to_string_lossy()
            .into_owned();
        let meta = std::fs::metadata(&full)?;
        if meta.is_dir() {
            walk(&full, &name, &mut HashSet::new(), &mut out)?;
        } else {
            out.push(Outgoing { source: full, path: name, size: meta.len() });
        }
    }
    Ok(out)
}

/// 运行接收端，直到 `stop` 完成。收到的文件保存到 `dir`。
pub async fn receive(
    store: &Store,
    dir: &Path,
    sink: &Sink,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    let endpoint = net::bind(store.secret_key()?, &[ALPN_XFER]).await?;
    if !net::wait_online(&endpoint).await {
        sink(Event::SignalingOffline);
    }
    sink(Event::Listening { id: endpoint.id().to_string(), dir: dir.to_path_buf() });
    let slots = Slots::default();
    tokio::pin!(stop);

    loop {
        let incoming = tokio::select! {
            incoming = endpoint.accept() => incoming,
            _ = &mut stop => None,
        };
        let Some(incoming) = incoming else { break };
        let conn = match incoming.await {
            Ok(conn) => conn,
            Err(_) => continue,
        };
        // 每个连接独立处理，一个卡住的传输不会挡住后面的。
        let (store, dir, slots, sink) = (store.clone(), dir.to_path_buf(), slots.clone(), sink.clone());
        let local_ips = net::lan_ips(&endpoint);
        tokio::spawn(async move { serve(conn, &store, &dir, &slots, &local_ips, &sink).await });
    }
    endpoint.close().await;
    Ok(())
}

/// 处理一条发来文件的信令连接：只接受设备列表里的设备，失败通过事件报告。
pub(crate) async fn serve(
    conn: iroh::endpoint::Connection,
    store: &Store,
    dir: &Path,
    slots: &Slots,
    local_ips: &[Ipv4Addr],
    sink: &Sink,
) {
    // 对方身份由 TLS 握手中的公钥保证。
    let peer = match store.find_by_id(conn.remote_id()) {
        Ok(Some(peer)) => peer,
        Ok(None) => {
            conn.close(1u32.into(), b"not paired");
            sink(Event::Unpaired { id: conn.remote_id().fmt_short().to_string() });
            return;
        }
        Err(err) => {
            conn.close(2u32.into(), b"failed");
            sink(Event::ReceiveFailed { device: "?".into(), error: format!("{err:#}") });
            return;
        }
    };
    if let Err(err) = receive_from(&conn, &peer.name, dir, slots, local_ips, sink).await {
        let error = format!("{err:#}");
        // 把原因告诉发送方，否则它只能看到“连接断开”。
        conn.close(2u32.into(), close_reason(&error).as_bytes());
        sink(Event::ReceiveFailed { device: peer.name, error });
    }
}

/// 接收方失败时，关闭信令连接所附理由的前缀，后面跟着错误信息。
const FAILED_PREFIX: &str = "failed: ";

/// 关闭连接时附带的理由。QUIC 的关闭帧放不下太长的内容，截到 300 字节以内。
fn close_reason(error: &str) -> String {
    let mut end = error.len().min(300);
    while !error.is_char_boundary(end) {
        end -= 1;
    }
    format!("{FAILED_PREFIX}{}", &error[..end])
}

/// 一个 `.part` 文件同一时间只允许一个传输写入。新的传输到来时通知旧的让位
/// （典型情况：发送方掉线后重发，而旧连接还没超时）。
#[derive(Default)]
pub(crate) struct Slot {
    lock: tokio::sync::Mutex<()>,
    cancel: tokio::sync::Notify,
}

pub(crate) type Slots = Arc<Mutex<HashMap<PathBuf, Arc<Slot>>>>;

struct SlotLease<'a> {
    slots: &'a Slots,
    path: &'a Path,
    slot: Arc<Slot>,
}

impl<'a> SlotLease<'a> {
    fn claim(slots: &'a Slots, path: &'a Path) -> Self {
        let slot = slots.lock().unwrap_or_else(|e| e.into_inner())
            .entry(path.to_owned()).or_default().clone();
        Self { slots, path, slot }
    }
}

impl Drop for SlotLease<'_> {
    fn drop(&mut self) {
        let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        // Only the map and this lease remain. Check under the same lock as claim.
        if Arc::strong_count(&self.slot) == 2 { map.remove(self.path); }
    }
}

/// 处理一台设备的一次连接：打洞，然后接收它发来的所有文件。
async fn receive_from(
    conn: &iroh::endpoint::Connection,
    device: &str,
    dir: &Path,
    slots: &Slots,
    local_ips: &[Ipv4Addr],
    sink: &Sink,
) -> Result<()> {
    let (mut sig_tx, mut sig_rx) = tokio::time::timeout(Duration::from_secs(15), conn.accept_bi()).await??;
    let tunnel = punch::establish(&mut sig_tx, &mut sig_rx, false, local_ips).await?;
    sink(Event::Connected { device: device.to_string(), addr: tunnel.peer_addr() });

    loop {
        let (tx, rx) = match tunnel.conn.accept_bi().await {
            Ok(streams) => streams,
            // 发送方发完后关闭通道。
            Err(quinn::ConnectionError::ApplicationClosed(_)) => break,
            Err(err) => return Err(err).context("连接中断"),
        };
        receive_file(tx, rx, dir, slots, sink).await?;
    }
    Ok(())
}

async fn receive_file(
    mut tx: SendStream,
    mut rx: RecvStream,
    dir: &Path,
    slots: &Slots,
    sink: &Sink,
) -> Result<()> {
    let offer: Offer = tokio::time::timeout(Duration::from_secs(15), net::read_frame(&mut rx)).await??;
    let relative = safe_relative(&offer.path)?;
    let target = dir.join(&relative);
    let folder = target.parent().context("对方给的路径无效")?.to_path_buf();
    let name = target.file_name().context("对方给的路径无效")?.to_string_lossy().into_owned();
    tokio::fs::create_dir_all(&folder).await?;
    let part = folder.join(format!("{name}.part"));
    let path = offer.path.clone();

    // 让正在写这个 .part 的旧传输让位，等它放手后再读取已有数据。
    let lease = SlotLease::claim(slots, &part);
    let slot = &lease.slot;
    slot.cancel.notify_waiters();
    let guard = slot.lock.lock().await;
    let cancelled = slot.cancel.notified();
    tokio::pin!(cancelled);
    cancelled.as_mut().enable();

    // 上次没传完的数据：报告长度和哈希，由发送方判断能否续传。
    let existing = tokio::fs::metadata(&part).await.map(|m| m.len()).unwrap_or(0);
    let (offset, prefix_hash) = if existing > 0 && existing <= offer.size {
        (existing, hash_prefix(part.clone(), existing).await?)
    } else {
        (0, String::new())
    };
    net::write_frame(&mut tx, &Answer { offset, prefix_hash }).await?;

    let start: Start = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(120), net::read_frame(&mut rx)) => result??,
        _ = &mut cancelled => bail!("发送方重新发起了传输，本次接收让位"),
    };
    let mut file = if start.offset == 0 {
        File::create(&part).await?
    } else if start.offset == offset {
        sink(Event::Resuming { path: path.clone(), offset });
        OpenOptions::new().append(true).open(&part).await?
    } else {
        bail!("对方给出的续传位置无效");
    };

    let mut progress = Progress::new(&path, offer.size, start.offset, sink);
    let mut buf = vec![0u8; CHUNK];
    let mut got = start.offset;
    let result: Result<()> = async {
        loop {
            let n = tokio::select! {
                n = rx.read(&mut buf) => n.context("接收中断")?,
                _ = &mut cancelled => bail!("发送方重新发起了传输，本次接收让位"),
            };
            let Some(n) = n else { break };
            got += n as u64;
            if got > offer.size {
                bail!("对方发送的数据超过了声明的大小");
            }
            file.write_all(&buf[..n]).await?;
            progress.update(got);
        }
        if got != offer.size {
            bail!("文件不完整：收到 {got} 字节，应为 {} 字节", offer.size);
        }
        file.flush().await?;
        file.sync_all().await?;
        Ok(())
    }
    .await;
    if let Err(err) = result {
        // 保留 .part 文件，下次发送同一个文件时续传。
        file.flush().await.ok();
        return Err(err.context(format!(
            "已收到的 {} 字节保留在 {}，重新发送即可续传",
            got.min(offer.size),
            part.display()
        )));
    }
    drop(file);
    let saved_to = publish_file(&part, &folder, &name).await?;
    drop(guard);

    tx.write_all(&[1]).await?;
    tx.finish()?;
    progress.finish(got);
    sink(Event::Saved { path, size: got, saved_to });
    Ok(())
}

/// 把对方给的相对路径变成安全的本地相对路径：不允许跳出接收目录。
fn safe_relative(offered: &str) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in offered.split('/') {
        let bad_char = part.contains(['\\', ':', '\0']);
        if part.is_empty() || part == "." || part == ".." || bad_char {
            bail!("对方给的路径无效：{offered}");
        }
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        bail!("对方给的路径无效：{offered}");
    }
    Ok(out)
}

/// 计算文件前 `len` 字节的 BLAKE3 哈希。
async fn hash_prefix(path: PathBuf, len: u64) -> Result<String> {
    tokio::task::spawn_blocking(move || {
        let mut reader = std::fs::File::open(&path)?.take(len);
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = reader.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        Ok(hasher.finalize().to_hex().to_string())
    })
    .await?
}

/// 最终保存路径，重名时加序号。
async fn publish_file(part: &Path, dir: &Path, name: &str) -> Result<PathBuf> {
    let name = Path::new(name);
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let ext = name.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for n in 0..100_000 {
        let path = if n == 0 { dir.join(name) } else { dir.join(format!("{stem} ({n}){ext}")) };
        match tokio::fs::hard_link(part, &path).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // e.g. exFAT. Reserve the destination atomically, never replace another file.
                let mut src = File::open(part).await?;
                let mut dst = match OpenOptions::new().create_new(true).write(true).open(&path).await {
                    Ok(file) => file,
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e.into()),
                };
                let result = async {
                    tokio::io::copy(&mut src, &mut dst).await?;
                    dst.flush().await?;
                    dst.sync_all().await
                }.await;
                if let Err(e) = result {
                    drop(dst);
                    let _ = tokio::fs::remove_file(&path).await;
                    return Err(e.into());
                }
            }
        }
        tokio::fs::remove_file(part).await?;
        return Ok(path);
    }
    bail!("同名文件过多")
}

struct Progress<'a> {
    path: String,
    total: u64,
    /// 本次传输开始时已有的字节数（续传时不为 0），不计入速度。
    base: u64,
    started: Instant,
    last: Instant,
    sink: &'a Sink,
}

impl<'a> Progress<'a> {
    fn new(path: &str, total: u64, base: u64, sink: &'a Sink) -> Self {
        let now = Instant::now();
        Self { path: path.to_string(), total, base, started: now, last: now, sink }
    }

    fn update(&mut self, done: u64) {
        if self.last.elapsed() >= Duration::from_millis(200) {
            self.last = Instant::now();
            self.report(done);
        }
    }

    fn finish(&self, done: u64) {
        self.report(done);
    }

    fn report(&self, done: u64) {
        let secs = self.started.elapsed().as_secs_f64().max(0.001);
        let rate = (done.saturating_sub(self.base) as f64 / secs) as u64;
        (self.sink)(Event::Progress { path: self.path.clone(), done, total: self.total, rate });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("peerlink-unit-{}-{name}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sent_paths(paths: &[PathBuf]) -> Vec<String> {
        collect_files(paths).unwrap().into_iter().map(|f| f.path).collect()
    }

    #[test]
    fn transfer_slots_go_away_with_the_last_receiver() {
        let slots = Slots::default();
        let a = SlotLease::claim(&slots, Path::new("a"));
        let b = SlotLease::claim(&slots, Path::new("a"));
        drop(a);
        assert_eq!(slots.lock().unwrap().len(), 1);
        drop(b);
        assert!(slots.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn completed_file_never_replaces_an_existing_file() {
        let dir = scratch("publish");
        let part = dir.join("test.part");
        std::fs::write(&part, b"new").unwrap();
        std::fs::write(dir.join("test.txt"), b"old").unwrap();
        let saved = publish_file(&part, &dir, "test.txt").await.unwrap();
        assert_eq!(std::fs::read(saved).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join("test.txt")).unwrap(), b"old");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn folders_keep_structure() {
        let root = scratch("tree");
        std::fs::create_dir_all(root.join("top/sub")).unwrap();
        std::fs::write(root.join("top/a.txt"), "a").unwrap();
        std::fs::write(root.join("top/sub/b.txt"), "b").unwrap();
        std::fs::write(root.join("c.txt"), "c").unwrap();
        assert_eq!(
            sent_paths(&[root.join("top"), root.join("c.txt"), root.join("top/sub")]),
            ["top/a.txt", "top/sub/b.txt", "c.txt", "sub/b.txt"]
        );
    }

    /// 指回上层的链接被跳过，而不是无限递归。
    #[test]
    fn symlink_loop_is_skipped() {
        let root = scratch("loop");
        std::fs::create_dir_all(root.join("top/sub")).unwrap();
        std::fs::write(root.join("top/sub/f.txt"), "f").unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(root.join("top"), root.join("top/sub/back"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(root.join("top"), root.join("top/sub/back"));
        if linked.is_err() {
            // Windows 上没有开发者模式时不能建符号链接。
            eprintln!("跳过：无法创建符号链接");
            return;
        }
        assert_eq!(sent_paths(&[root.join("top")]), ["top/sub/f.txt"]);
    }
}
