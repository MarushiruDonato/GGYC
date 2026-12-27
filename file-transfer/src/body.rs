//! 一个文件的收发。[`send`] 和 [`recv`] 是同一条流的两端，上传和下载只是角色互换。
//!
//! 发送方说明大小和修改时间 → 接收方报告已有的部分和它的哈希 → 发送方对自己的同一段做哈希，
//! 一致就从断点继续，否则从头 → 内容分块（能压缩的压缩），空块表示结束 → 发送方给出整个文件的哈希（或失败原因）→
//! 接收方校验、落盘，答复保存的名字。
//!
//! 接收方随时可以提前答复失败（磁盘满等），发送方边发边等这条答复，不会把剩下的内容白发一遍。

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    fs::{self, Partial, Ready},
    pack::{Packer, Unpacker},
    proto::{Answer, CHUNK, Code, Failure, Offer, Reply, Saved, Start, Target, Trailer, read_frame, read_reply, write_block, write_frame},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// 正在核对上次已传的部分
    Checking,
    /// 从这个位置开始传；`restarted` 表示有上次的部分但接不上
    Started { offset: u64, restarted: bool },
    /// 又传了文件里的 `file` 字节；压缩后实际经过网络的是 `wire` 字节
    Bytes { file: u64, wire: u64 },
}

/// 写出错后等对方失败原因的时间。
const REASON_WAIT: Duration = Duration::from_secs(1);

pub type OnProgress<'a> = &'a (dyn Fn(Progress) + Send + Sync);

/// 丢弃时通知阻塞线程停下，取消传输后不会继续读几十 GB 做哈希。
struct Blocking(Arc<AtomicBool>);

impl Blocking {
    fn new() -> Self {
        Self(Arc::default())
    }

    async fn run<T: Send + 'static>(&self, f: impl FnOnce(&AtomicBool) -> T + Send + 'static) -> Reply<T> {
        let flag = self.0.clone();
        tokio::task::spawn_blocking(move || f(&flag)).await.map_err(|e| Failure::new(Code::Other, format!("内部错误：{e}")))
    }
}

impl Drop for Blocking {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// 发送 `path`。打不开时把原因告诉对方，也返回给调用方。
pub async fn send<W, R>(tx: &mut W, rx: &mut R, path: &Path, on: OnProgress<'_>) -> Reply<Saved>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let blocking = Blocking::new();
    let owned = path.to_path_buf();
    let opened = blocking
        .run(move |_| {
            let file = fs::open_source(&owned).map_err(|e| fs::failure(&e, &owned))?;
            let meta = file.metadata().map_err(|e| fs::failure(&e, &owned))?;
            if meta.is_dir() {
                return Err(Failure::new(Code::Other, format!("{} 是文件夹", owned.display())));
            }
            Ok((file, fs::info(&meta)))
        })
        .await?;
    let (file, offer) = match opened {
        Ok(opened) => opened,
        Err(failure) => {
            write_frame::<_, Reply<Offer>>(tx, &Err(failure.clone())).await?;
            return Err(failure);
        }
    };
    write_frame::<_, Reply<Offer>>(tx, &Ok(offer)).await?;
    let answer: Answer = read_reply(rx).await?;
    if let Some(rel) = answer.done {
        on(Progress::Started { offset: offer.size, restarted: false });
        return Ok(Saved { rel });
    }

    // 核对上次的部分。一致时哈希状态直接接着用，整文件校验不用再读一遍
    let have = answer.offset.min(offer.size);
    if have > 0 {
        on(Progress::Checking);
    }
    let (mut file, mut hasher, offset) = blocking
        .run(move |cancel| {
            let mut file = file;
            if have > 0 {
                match fs::hash_prefix(&mut file, have, cancel) {
                    Ok(hasher) if hasher.finalize().to_hex().as_str() == answer.hash => return Ok((file, hasher, have)),
                    Ok(_) => {}
                    Err(e) => return Err(e),
                }
            }
            fs::hash_prefix(&mut file, 0, cancel).map(|hasher| (file, hasher, 0))
        })
        .await?
        .map(|(file, hasher, offset)| (tokio::fs::File::from_std(file), hasher, offset))
        .map_err(|e| fs::failure(&e, path))?;
    write_frame(tx, &Start { offset }).await?;
    on(Progress::Started { offset, restarted: !answer.whole && answer.offset > 0 && offset == 0 });

    let verdict = read_reply::<_, Saved>(rx);
    tokio::pin!(verdict);
    let mut buf = vec![0u8; CHUNK];
    let mut packer = Packer::default();
    let mut left = offer.size - offset;
    let outcome: Reply<Trailer> = loop {
        if left == 0 {
            break Ok(Trailer { hash: hasher.finalize().to_hex().to_string() });
        }
        let want = left.min(CHUNK as u64) as usize;
        let n = match file.read(&mut buf[..want]).await {
            Ok(0) => break Err(changed(path)),
            Ok(n) => n,
            Err(e) => break Err(fs::failure(&e, path)),
        };
        hasher.update(&buf[..n]);
        left -= n as u64;
        let wire = tokio::select! {
            biased;
            early = &mut verdict => return Err(early.err().unwrap_or_else(|| Failure::new(Code::Other, "对方提前结束了接收"))),
            sent = packer.write(tx, &buf[..n]) => match sent {
                Ok(wire) => wire,
                // 对方先答复失败、再停止接收，写出错时原因往往已经在路上
                Err(e) => return Err(match tokio::time::timeout(REASON_WAIT, &mut verdict).await {
                    Ok(Err(reason)) if reason.code != Code::Link => reason,
                    _ => Failure::link(e),
                }),
            },
        };
        on(Progress::Bytes { file: n as u64, wire });
    };
    // 读的过程中被改过的话，前后内容可能不是同一个版本
    let outcome = match (outcome, file.metadata().await) {
        (Ok(_), Ok(meta)) if fs::info(&meta) != offer => Err(changed(path)),
        (outcome, _) => outcome,
    };
    write_block(tx, &[]).await.map_err(Failure::link)?;
    write_frame(tx, &outcome).await?;
    outcome?;
    verdict.await
}

fn changed(path: &Path) -> Failure {
    Failure::new(Code::SourceChanged, format!("{} 在传输过程中被修改了", fs::shown(path)))
}

/// 收一个文件到 `target`。失败时把原因告诉对方，也返回给调用方；已收到的部分留着续传。
pub async fn recv<W, R>(tx: &mut W, rx: &mut R, target: &Target, on: OnProgress<'_>) -> Reply<Saved>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let result = recv_inner(tx, rx, target, on).await;
    match &result {
        // 连接本身坏了，告诉不了
        Err(f) if f.code == Code::Link => {}
        // 送不到也不改变结果：对方重试时会发现已经传完
        _ => drop(write_frame(tx, &result).await),
    }
    result
}

async fn recv_inner<W, R>(tx: &mut W, rx: &mut R, target: &Target, on: OnProgress<'_>) -> Reply<Saved>
where
    W: AsyncWrite + Unpin,
    R: AsyncRead + Unpin,
{
    let blocking = Blocking::new();
    let offer: Offer = read_reply(rx).await?;
    if target.resumed {
        on(Progress::Checking);
    }
    let ready = {
        let target = target.clone();
        blocking.run(move |cancel| fs::prepare(&target, offer, cancel)).await??
    };
    let saved = |name: String| Saved {
        rel: match target.rel.rsplit_once('/') {
            Some((folder, _)) => format!("{folder}/{name}"),
            None => name,
        },
    };
    let (mut partial, start): (_, Start) = match ready {
        Ready::Complete { name, hash } => {
            let answer = Answer { offset: offer.size, hash: hash.clone(), done: None, whole: true };
            write_frame::<_, Reply<Answer>>(tx, &Ok(answer)).await?;
            let start: Start = read_frame(rx).await?;
            if start.offset == offer.size {
                on(Progress::Started { offset: offer.size, restarted: false });
                // 没有内容要收，只剩结束标记和校验值
                let mut rest = Vec::new();
                Unpacker::default().read(rx, &mut rest).await.map_err(Failure::link)?;
                let trailer = read_reply::<_, Trailer>(rx).await?;
                if !rest.is_empty() || trailer.hash != hash {
                    return Err(Failure::new(Code::Corrupt, format!("“{}”校验不一致，需要重新传输", target.rel)));
                }
                return Ok(saved(name));
            }
            // 大小和时间碰巧相同，内容不一样：这个文件还没传过
            let target = Target { resumed: false, ..target.clone() };
            match blocking.run(move |cancel| fs::prepare(&target, offer, cancel)).await?? {
                Ready::Receive(mut partial) => {
                    partial.restart()?;
                    (partial, start)
                }
                Ready::Complete { .. } => unreachable!("只有续传才核对完整文件"),
            }
        }
        Ready::Receive(partial) => {
            let hash = partial.hasher.finalize().to_hex().to_string();
            write_frame::<_, Reply<Answer>>(tx, &Ok(Answer { offset: partial.have, hash, done: None, whole: false })).await?;
            (partial, read_frame(rx).await?)
        }
    };
    let restarted = partial.have > 0 && start.offset == 0;
    if restarted {
        partial.restart()?;
    } else if start.offset != partial.have {
        return Err(Failure::new(Code::Other, "对方给出的续传位置无效"));
    }
    on(Progress::Started { offset: start.offset, restarted });

    let Partial { file, .. } = &partial;
    // prepare 以普通用户身份打开，克隆保留同一份句柄权限。异步线程不再按路径打开文件。
    let mut file = tokio::fs::File::from_std(file.try_clone().map_err(|e| fs::write_failure(&e, partial.path()))?);
    let mut got = start.offset;
    let mut buf = Vec::with_capacity(CHUNK);
    let mut unpacker = Unpacker::default();
    let written: Reply<()> = async {
        loop {
            let wire = unpacker.read(rx, &mut buf).await.map_err(Failure::link)?;
            if buf.is_empty() {
                return Ok(());
            }
            let n = buf.len() as u64;
            got += n;
            if got > offer.size {
                return Err(Failure::new(Code::Other, "对方发来的内容超过了声明的大小"));
            }
            partial.hasher.update(&buf);
            file.write_all(&buf).await.map_err(|e| fs::write_failure(&e, partial.path()))?;
            on(Progress::Bytes { file: n, wire });
        }
    }
    .await;
    // tokio 的写入在后台线程完成，出错要到 flush 才知道。断开时也要写完，才能续传
    let flushed = file.flush().await.map_err(|e| fs::write_failure(&e, partial.path()));
    drop(file);
    written?;
    flushed?;

    let trailer = read_reply::<_, Trailer>(rx).await?;
    if got != offer.size || partial.hasher.finalize().to_hex().as_str() != trailer.hash {
        blocking.run(move |_| partial.remove()).await?;
        return Err(Failure::new(Code::Corrupt, format!("“{}”校验不一致，需要重新传输", target.rel)));
    }
    let policy = target.policy;
    blocking.run(move |_| partial.publish(offer, policy)).await?.map(saved)
}
