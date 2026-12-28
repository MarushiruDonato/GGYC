//! 被控端：接受已配对设备的文件连接，把每条流转给以登录用户身份运行的进程。
//!
//! 不占控制名额，也不显示在“正在控制”的名单里。取消配对、停止被控时断开。

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use file_transfer::{
    Failure,
    proto::{LinkSignal, Reply, STREAM_LINK, STREAM_OP, read_frame, write_frame},
};
use parking_lot::Mutex;
use peerlink::{EndpointId, Store, punch::Tunnel};
use stream_proto::courtesy::{Courtesy, Mode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// 同时传文件的设备数。
const MAX_PEERS: usize = 8;
/// 每条连接同时进行的操作数。
const MAX_STREAMS: u32 = 32;
const REPLACED: &[u8] = b"replaced";

/// 谁来读写文件。
pub(crate) enum Files {
    #[cfg(target_os = "windows")]
    Worker(super::worker::Worker),
    /// 在本进程里直接处理（macOS 与测试用）
    #[cfg(any(test, target_os = "macos"))]
    Local(Arc<file_transfer::FileServer>),
    /// 这个系统暂不支持
    #[allow(dead_code)]
    Unsupported,
}

impl Default for Files {
    fn default() -> Self {
        #[cfg(target_os = "windows")]
        return Self::Worker(Default::default());
        #[cfg(target_os = "macos")]
        return Self::Local(Arc::new(file_transfer::FileServer::default()));
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        Self::Unsupported
    }
}

struct Peer {
    id: u64,
    device: EndpointId,
    conn: quinn::Connection,
}

pub(crate) struct FileHost {
    store: Store,
    files: Files,
    peers: Mutex<(u64, Vec<Peer>)>,
    cancel: CancellationToken,
    /// 本机有没有画面在传、是不是在测速
    traffic: Box<dyn Fn() -> Mode + Send + Sync>,
}

impl FileHost {
    pub fn new(store: Store, files: Files, cancel: CancellationToken, traffic: impl Fn() -> Mode + Send + Sync + 'static) -> Arc<Self> {
        let host = Arc::new(Self { store, files, peers: Mutex::default(), cancel, traffic: Box::new(traffic) });
        #[cfg(target_os = "windows")]
        if matches!(host.files, Files::Worker(_)) {
            let weak = Arc::downgrade(&host);
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    let Some(host) = weak.upgrade() else { return };
                    if let Files::Worker(worker) = &host.files {
                        worker.idle_check(!host.is_idle()).await;
                    }
                }
            });
        }
        host
    }

    pub fn supported(&self) -> bool {
        !matches!(self.files, Files::Unsupported)
    }

    pub fn is_idle(&self) -> bool {
        self.peers.lock().1.is_empty()
    }

    /// 开始服务一条已经核对过身份的连接。同一台设备重新连上来时断开它原来的连接。
    pub fn serve(self: &Arc<Self>, conn: quinn::Connection, device: EndpointId, tunnel: Option<Tunnel>) {
        let id = {
            let mut peers = self.peers.lock();
            peers.1.retain(|p| {
                if p.device == device {
                    p.conn.close(0u32.into(), REPLACED);
                }
                p.device != device
            });
            if peers.1.len() >= MAX_PEERS {
                conn.close(1u32.into(), "同时传文件的设备太多，请稍后再试".as_bytes());
                return;
            }
            peers.0 += 1;
            let id = peers.0;
            peers.1.push(Peer { id, device, conn: conn.clone() });
            id
        };
        diag::log!("files: {} connected from {}", device.fmt_short(), conn.remote_address());
        let host = self.clone();
        tokio::spawn(async move {
            host.run(&conn, device).await;
            // 要在自己关闭之前取，关闭之后读到的就总是本机关的了
            let reason = match conn.close_reason() {
                None => "sharing stopped".into(),
                Some(quinn::ConnectionError::LocallyClosed) => "closed here, replaced or no longer paired".into(),
                Some(err) => err.to_string(),
            };
            conn.close(0u32.into(), b"done");
            host.peers.lock().1.retain(|p| p.id != id);
            diag::log!("files: {} disconnected: {reason}", device.fmt_short());
            if let Some(tunnel) = tunnel {
                tunnel.close().await;
            }
        });
    }

    async fn run(self: &Arc<Self>, conn: &quinn::Connection, device: EndpointId) {
        conn.set_max_concurrent_bi_streams(MAX_STREAMS.into());
        let courtesy = Courtesy::of(conn);
        let asked = Arc::new(AtomicBool::new(false));
        let mut streams = tokio::task::JoinSet::new();
        let mut tick = tokio::time::interval(file_session::TRAFFIC_CHECK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut paired_check = tokio::time::interval(Duration::from_secs(2));
        let mut pacing = Mode::Free;
        let mut traffic = file_session::TrafficLog::new();
        loop {
            tokio::select! {
                _ = self.cancel.cancelled() => return,
                stream = conn.accept_bi() => {
                    let Ok((tx, rx)) = stream else { return };
                    streams.spawn(self.clone().stream(tx, rx, asked.clone()));
                }
                Some(_) = streams.join_next(), if !streams.is_empty() => {}
                _ = tick.tick() => {
                    traffic.report(conn);
                    let mode = match (self.traffic)() {
                        Mode::Free if asked.load(Ordering::Relaxed) => Mode::Yield,
                        mode => mode,
                    };
                    if mode != pacing {
                        pacing = mode;
                        diag::log!("files: {} pacing {mode:?}", device.fmt_short());
                        if let Some(courtesy) = &courtesy {
                            courtesy.set(mode);
                        }
                    }
                }
                _ = paired_check.tick() => {
                    if !matches!(self.store.find_by_id(device), Ok(Some(_))) {
                        diag::log!("files: {} is no longer paired", device.fmt_short());
                        conn.close(5u32.into(), "对方已取消与本机的配对".as_bytes());
                        return;
                    }
                }
            }
        }
    }

    async fn stream(self: Arc<Self>, mut tx: quinn::SendStream, mut rx: quinn::RecvStream, asked: Arc<AtomicBool>) {
        match rx.read_u8().await {
            Ok(STREAM_LINK) => {
                while let Ok(signal) = read_frame::<_, LinkSignal>(&mut rx).await {
                    asked.store(signal.yielding, Ordering::Relaxed);
                }
                asked.store(false, Ordering::Relaxed);
            }
            Ok(STREAM_OP) => {
                let failure = match &self.files {
                    #[cfg(target_os = "windows")]
                    Files::Worker(worker) => match worker.open().await {
                        Ok(pipe) => return bridge(tx, rx, pipe).await,
                        Err(failure) => failure,
                    },
                    #[cfg(any(test, target_os = "macos"))]
                    Files::Local(server) => {
                        let (near, far) = tokio::io::duplex(256 * 1024);
                        let server = server.clone();
                        tokio::spawn(async move {
                            let (rx, tx) = tokio::io::split(far);
                            let _ = server.serve_stream(rx, tx).await;
                        });
                        return bridge(tx, rx, near).await;
                    }
                    Files::Unsupported => Failure::new(file_transfer::Code::Other, "这台电脑暂不支持传文件"),
                };
                if write_frame::<_, Reply<()>>(&mut tx, &Err(failure)).await.is_ok() {
                    let _ = tx.finish();
                    // 对方可能还在发请求的后半段，等它读到原因再收掉这条流
                    let _ = tokio::time::timeout(Duration::from_secs(3), rx.read_to_end(1 << 20)).await;
                }
            }
            _ => {}
        }
    }
}

/// 在网络流和文件进程之间转发。对方结束它那一侧表示取消，直接丢掉管道，文件进程随之停下。
/// 文件进程先结束时（例如收到一半报错），它留下的答复要转发完，否则对方只知道断了，不知道原因。
async fn bridge(
    mut tx: quinn::SendStream, mut rx: quinn::RecvStream,
    io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite,
) {
    let (mut from, mut to) = tokio::io::split(io);
    let inbound = async {
        let mut buf = vec![0u8; 128 * 1024];
        while let Ok(Some(n)) = rx.read(&mut buf).await {
            if to.write_all(&buf[..n]).await.is_err() {
                // 文件进程已经结束，由 outbound 收尾
                std::future::pending::<()>().await;
            }
        }
    };
    let outbound = async {
        let mut buf = vec![0u8; 128 * 1024];
        while let Ok(n @ 1..) = from.read(&mut buf).await {
            if tx.write_all(&buf[..n]).await.is_err() {
                return;
            }
        }
        let _ = tx.shutdown().await;
    };
    tokio::pin!(inbound, outbound);
    tokio::select! {
        _ = &mut inbound => {}
        _ = &mut outbound => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 文件进程答复后立刻结束，这时对方还在发内容：答复要完整送到。
    #[tokio::test]
    async fn a_reply_sent_before_quitting_reaches_a_peer_still_sending() {
        let server = stream_proto::LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let (accepted, connected) = tokio::join!(
            async { server.accept().await.unwrap().accept().unwrap().await.unwrap() },
            stream_proto::connect_lan(addr),
        );
        let (_endpoint, conn) = connected.unwrap();
        for round in 0..20 {
            let (mut tx, mut rx) = conn.open_bi().await.unwrap();
            tx.write_all(b"go").await.unwrap();
            let (host_tx, host_rx) = accepted.accept_bi().await.unwrap();
            let (near, mut far) = tokio::io::duplex(256 * 1024);
            let relay = tokio::spawn(bridge(host_tx, host_rx, near));
            tokio::spawn(async move {
                far.read_u8().await.unwrap();
                // 等对方发来的内容塞满管道
                tokio::time::sleep(Duration::from_millis(30)).await;
                far.write_all(&[7; 200_000]).await.unwrap();
            });
            let sending = tokio::spawn(async move { while tx.write_all(&[0; 65_536]).await.is_ok() {} });
            let reply = tokio::time::timeout(Duration::from_secs(10), rx.read_to_end(1 << 20)).await.expect("reply never ended");
            assert_eq!(reply.map(|r| r.len()).ok(), Some(200_000), "round {round}");
            relay.await.unwrap();
            sending.await.unwrap();
        }
    }
}
