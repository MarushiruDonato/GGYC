//! 控制端剪贴板会话桥接：管理独立的 QUIC 双向信令流 (`0x02`) 和按需数据流 (`0x03`)。
//!
//! - 连接建立后（已配对 + 控制态 + 开关开启），单向由主控端 → 被控端发送一次当前最新剪贴板的 `Offer`
//!   （0 正文流量，绝不覆盖主控机本机剪贴板）。
//! - 后续通过焦点边界事件双向同步最新一条，按需拉取正文，绝不阻塞控制流、心跳或键鼠。
//! - 日志严禁记录剪贴板正文。

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use stream_proto::clipboard::{
    ClipboardErrorCode, ClipboardFetchRequest, ClipboardFetchResponse, ClipboardFormat,
    ClipboardPayload, ClipboardSignal, ClipboardStatusKind, STREAM_TAG_CLIPBOARD_DATA,
    STREAM_TAG_CLIPBOARD_SIGNAL, decode_payload, encode_payload, read_fetch_request,
    read_fetch_response, read_signal, write_fetch_request, write_fetch_response, write_signal,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{Semaphore, mpsc},
};
use tokio_util::task::AbortOnDropHandle;

const MAX_CONCURRENT_SERVE_FETCHES: usize = 2;

#[derive(Debug, Clone)]
pub enum ClientClipboardEvent {
    /// 焦点切入远端窗口时由主控剪贴板中枢发出最新本地用户条目。
    LocalOffer {
        seq: u64,
        formats: Vec<ClipboardFormat>,
        content_hash: Option<String>,
    },
    /// 用户在本机首次粘贴触发 `WM_RENDERFORMAT` 未命中缓存时发起后台拉取。
    FetchRequested {
        remote_seq: u64,
        format: ClipboardFormat,
    },
    /// 本机用户新复制或清空，立即取消在途远端拉取。
    LocalOverride {
        cancelled_remote_seq: u64,
    },
}

pub trait ClientClipboardSession: Send + Sync {
    fn take_events(&mut self) -> Option<mpsc::Receiver<ClientClipboardEvent>>;
    /// 仅连接建立且满足权限时调用一次，返回主控机当前最新用户条目（用于初始单向同步）。
    fn initial_offer(&self) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)>;
    fn on_remote_offer(&self, seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String>);
    fn on_remote_cancel(&self, seq: u64);
    fn complete_remote_fetch(&self, seq: u64, payload: ClipboardPayload, content_hash: String) -> bool;
    fn read_local(&self, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)>;
    fn set_sync_active(&self, active: bool);
    fn notify_status(&self, kind: ClipboardStatusKind, message: String);
}

#[derive(Debug, Clone, Copy)]
enum ControlCmd {
    SetEnabled(bool),
    SetControl(bool),
    Revoke,
}

#[derive(Clone)]
pub struct ClientClipboardControl {
    tx: mpsc::UnboundedSender<ControlCmd>,
}

impl ClientClipboardControl {
    pub fn set_enabled(&self, enabled: bool) {
        let _ = self.tx.send(ControlCmd::SetEnabled(enabled));
    }

    pub fn set_control(&self, control: bool) {
        let _ = self.tx.send(ControlCmd::SetControl(control));
    }

    pub fn revoke(&self) {
        let _ = self.tx.send(ControlCmd::Revoke);
    }
}

#[derive(Debug)]
enum FetchOutcome {
    Ready { seq: u64, format: ClipboardFormat, bytes: usize, elapsed_ms: u64 },
    Skipped { seq: u64 },
    TooLarge { seq: u64, message: String },
    Failed { seq: u64, message: String },
}

pub fn spawn_client_clipboard(
    conn: quinn::Connection,
    mut session: Box<dyn ClientClipboardSession>,
    initial_enabled: bool,
    initial_control: bool,
) -> (ClientClipboardControl, AbortOnDropHandle<()>) {
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel();
    let mut events_rx = session.take_events();
    let session: Arc<dyn ClientClipboardSession> = Arc::from(session);
    let task = AbortOnDropHandle::new(tokio::spawn(async move {
        let mut enabled = initial_enabled;
        let mut control = initial_control;
        let mut revoked = false;
        let active_flag = Arc::new(AtomicBool::new(enabled && control && !revoked));
        session.set_sync_active(active_flag.load(Ordering::Acquire));

        let opened_sig = tokio::time::timeout(Duration::from_secs(5), async {
            let (mut tx, rx) = conn.open_bi().await?;
            tx.write_all(&[STREAM_TAG_CLIPBOARD_SIGNAL]).await?;
            tx.flush().await?;
            Ok::<_, anyhow::Error>((tx, rx))
        })
        .await;

        let (mut sig_tx, mut sig_rx) = match opened_sig {
            Ok(Ok(pair)) => pair,
            _ => {
                diag::warn!("client-clip: failed to open clipboard signal stream");
                session.set_sync_active(false);
                return;
            }
        };

        let (sig_in_tx, mut sig_in_rx) = mpsc::channel::<ClipboardSignal>(32);
        let _sig_reader = AbortOnDropHandle::new(tokio::spawn(async move {
            while let Ok(msg) = read_signal(&mut sig_rx).await {
                if sig_in_tx.send(msg).await.is_err() {
                    break;
                }
            }
        }));

        // 独立 accept_bi 循环处理主机按需拉取请求（STREAM_TAG_CLIPBOARD_DATA）
        let serve_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_SERVE_FETCHES));
        let serve_conn = conn.clone();
        let serve_sess = session.clone();
        let serve_active = active_flag.clone();
        let _server = AbortOnDropHandle::new(tokio::spawn(async move {
            while let Ok((mut tx, mut rx)) = serve_conn.accept_bi().await {
                let mut tag = [0u8; 1];
                if tokio::time::timeout(Duration::from_secs(5), rx.read_exact(&mut tag))
                    .await
                    .is_err()
                    || tag[0] != STREAM_TAG_CLIPBOARD_DATA
                {
                    let _ = tx.reset(0u32.into());
                    let _ = rx.stop(0u32.into());
                    continue;
                }
                let permits = serve_permits.clone();
                let sess = serve_sess.clone();
                let is_active = serve_active.load(Ordering::Acquire);
                tokio::spawn(async move {
                    let Ok(_permit) = permits.try_acquire_owned() else {
                        let _ = write_fetch_response(
                            &mut tx,
                            &ClipboardFetchResponse::Err {
                                code: ClipboardErrorCode::Busy,
                                message: "主控端剪贴板忙，请稍后重试".into(),
                            },
                            None,
                        ).await;
                        return;
                    };
                    serve_fetch(tx, rx, sess, is_active).await;
                });
            }
        }));

        // 初始单向同步：仅已配对 + 控制态 + 开关开启时，主控 → 被控发 1 条 Offer（0 正文）
        if active_flag.load(Ordering::Acquire) {
            let sess = session.clone();
            if let Ok(Some((seq, formats, content_hash))) =
                tokio::task::spawn_blocking(move || sess.initial_offer()).await
                && !formats.is_empty()
            {
                let _ = write_signal(
                    &mut sig_tx,
                    &ClipboardSignal::Offer { seq, formats, content_hash },
                ).await;
                diag::log!("client-clip: sent initial offer seq={seq}");
            }
        }

        let mut fetch_task: Option<(u64, AbortOnDropHandle<()>)> = None;
        let (fetch_done_tx, mut fetch_done_rx) = mpsc::channel::<FetchOutcome>(4);

        loop {
            tokio::select! {
                _ = conn.closed() => break,

                cmd = ctrl_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    match cmd {
                        ControlCmd::SetEnabled(on) => {
                            enabled = on && !revoked;
                            let _ = write_signal(&mut sig_tx, &ClipboardSignal::Toggle { enabled }).await;
                        }
                        ControlCmd::SetControl(on) => {
                            control = on;
                        }
                        ControlCmd::Revoke => {
                            revoked = true;
                            enabled = false;
                            let _ = write_signal(&mut sig_tx, &ClipboardSignal::Toggle { enabled: false }).await;
                            diag::log!("client-clip: revoked");
                        }
                    }
                    let now_active = enabled && control && !revoked;
                    active_flag.store(now_active, Ordering::Release);
                    if !now_active {
                        fetch_task = None;
                    }
                    session.set_sync_active(now_active);
                }

                sig = sig_in_rx.recv() => {
                    let Some(sig) = sig else { break };
                    match sig {
                        ClipboardSignal::Offer { seq, formats, content_hash } => {
                            if active_flag.load(Ordering::Acquire) {
                                session.on_remote_offer(seq, formats, content_hash);
                            }
                        }
                        ClipboardSignal::Cancel { seq } => {
                            if fetch_task.as_ref().is_some_and(|(s, _)| *s == seq) {
                                fetch_task = None;
                            }
                            session.on_remote_cancel(seq);
                        }
                        ClipboardSignal::Toggle { enabled: peer_enabled } => {
                            if !peer_enabled {
                                fetch_task = None;
                            }
                        }
                        ClipboardSignal::Status { kind, message } => {
                            session.notify_status(kind, message);
                        }
                    }
                }

                ev = recv_event(&mut events_rx) => {
                    let Some(ev) = ev else {
                        events_rx = None;
                        continue;
                    };
                    match ev {
                        ClientClipboardEvent::LocalOffer { seq, formats, content_hash } => {
                            if active_flag.load(Ordering::Acquire) && !formats.is_empty() {
                                let _ = write_signal(
                                    &mut sig_tx,
                                    &ClipboardSignal::Offer { seq, formats, content_hash },
                                ).await;
                            }
                        }
                        ClientClipboardEvent::FetchRequested { remote_seq, format } => {
                            if !active_flag.load(Ordering::Acquire) {
                                continue;
                            }
                            session.notify_status(
                                ClipboardStatusKind::Fetching,
                                "正在获取远端剪贴板…".into(),
                            );
                            // 新拉取取消旧拉取
                            drop(fetch_task.take());
                            let conn = conn.clone();
                            let sess = session.clone();
                            let done_tx = fetch_done_tx.clone();
                            let handle = AbortOnDropHandle::new(tokio::spawn(async move {
                                let out = run_fetch(conn, sess, remote_seq, format).await;
                                let _ = done_tx.send(out).await;
                            }));
                            fetch_task = Some((remote_seq, handle));
                        }
                        ClientClipboardEvent::LocalOverride { cancelled_remote_seq } => {
                            if fetch_task.as_ref().is_some_and(|(s, _)| *s == cancelled_remote_seq) {
                                fetch_task = None;
                                let _ = write_signal(
                                    &mut sig_tx,
                                    &ClipboardSignal::Cancel { seq: cancelled_remote_seq },
                                ).await;
                            }
                        }
                    }
                }

                Some(outcome) = fetch_done_rx.recv() => {
                    match outcome {
                        FetchOutcome::Ready { seq, format, bytes, elapsed_ms } => {
                            diag::log!("client-clip: fetched seq={seq} format={} bytes={bytes} elapsed_ms={elapsed_ms}", format.label());
                            session.notify_status(
                                ClipboardStatusKind::Ready,
                                "远端剪贴板已就绪，请再次粘贴".into(),
                            );
                        }
                        FetchOutcome::Skipped { seq } => {
                            diag::log!("client-clip: skipped stale fetch seq={seq}");
                        }
                        FetchOutcome::TooLarge { seq, message } => {
                            diag::log!("client-clip: fetch seq={seq} too large");
                            session.notify_status(ClipboardStatusKind::TooLarge, message);
                        }
                        FetchOutcome::Failed { seq, message } => {
                            diag::log!("client-clip: fetch seq={seq} failed");
                            session.notify_status(ClipboardStatusKind::Failed, message);
                        }
                    }
                }
            }
        }
        drop(fetch_task);
        active_flag.store(false, Ordering::Release);
        session.set_sync_active(false);
    }));
    (ClientClipboardControl { tx: ctrl_tx }, task)
}

async fn recv_event(rx: &mut Option<mpsc::Receiver<ClientClipboardEvent>>) -> Option<ClientClipboardEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn serve_fetch(
    mut tx: quinn::SendStream,
    mut rx: quinn::RecvStream,
    session: Arc<dyn ClientClipboardSession>,
    is_active: bool,
) {
    let started = Instant::now();
    let req = match tokio::time::timeout(Duration::from_secs(5), read_fetch_request(&mut rx)).await {
        Ok(Ok(req)) => req,
        _ => return,
    };
    if !is_active {
        let _ = write_fetch_response(
            &mut tx,
            &ClipboardFetchResponse::Err {
                code: ClipboardErrorCode::Disabled,
                message: "剪贴板同步已关闭".into(),
            },
            None,
        ).await;
        let _ = tx.finish();
        return;
    }
    let res = tokio::task::spawn_blocking(move || session.read_local(req.seq, req.format)).await;
    let encoded = match res {
        Ok(Ok(payload)) => encode_payload(&payload),
        Ok(Err(e)) => Err(e),
        Err(_) => Err((ClipboardErrorCode::Internal, "读取本机剪贴板失败".into())),
    };
    match encoded {
        Ok(enc) => {
            let wire_len = enc.wire.len();
            let ok = tokio::time::timeout(
                req.format.fetch_timeout(),
                write_fetch_response(&mut tx, &enc.response_header(), Some(&enc.wire)),
            )
            .await
            .is_ok_and(|r| r.is_ok());
            diag::log!(
                "client-clip: served seq={} format={} enc={:?} wire={} raw={} ok={ok} elapsed_ms={}",
                req.seq,
                req.format.label(),
                enc.encoding,
                wire_len,
                enc.raw_len,
                started.elapsed().as_millis()
            );
        }
        Err((code, message)) => {
            diag::log!("client-clip: serve seq={} rejected code={code:?}", req.seq);
            let _ = write_fetch_response(&mut tx, &ClipboardFetchResponse::Err { code, message }, None).await;
        }
    }
    let _ = tx.finish();
}

async fn run_fetch(
    conn: quinn::Connection,
    session: Arc<dyn ClientClipboardSession>,
    seq: u64,
    format: ClipboardFormat,
) -> FetchOutcome {
    let started = Instant::now();
    let res = tokio::time::timeout(format.fetch_timeout(), async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        tx.write_all(&[STREAM_TAG_CLIPBOARD_DATA]).await?;
        write_fetch_request(&mut tx, &ClipboardFetchRequest { seq, format }).await?;
        let _ = tx.finish();
        let (header, wire) = read_fetch_response(&mut rx).await?;
        Ok::<_, anyhow::Error>((header, wire))
    })
    .await;

    let (header, wire) = match res {
        Ok(Ok(v)) => v,
        Ok(Err(_)) => return FetchOutcome::Failed { seq, message: "读取远端剪贴板失败".into() },
        Err(_) => return FetchOutcome::Failed { seq, message: "读取远端剪贴板超时".into() },
    };

    match header {
        ClipboardFetchResponse::Err { code: ClipboardErrorCode::TooLarge, message } => {
            FetchOutcome::TooLarge { seq, message }
        }
        ClipboardFetchResponse::Err { code: ClipboardErrorCode::Stale, .. } => {
            FetchOutcome::Skipped { seq }
        }
        ClipboardFetchResponse::Err { message, .. } => FetchOutcome::Failed { seq, message },
        ClipboardFetchResponse::Ok { format: resp_fmt, encoding, raw_len, content_hash, .. } => {
            let Some(wire) = wire else {
                return FetchOutcome::Failed { seq, message: "剪贴板响应体缺失".into() };
            };
            if resp_fmt != format {
                return FetchOutcome::Failed { seq, message: "剪贴板格式不匹配".into() };
            }
            let wire_len = wire.len();
            let decoded = tokio::task::spawn_blocking(move || {
                decode_payload(resp_fmt, encoding, &wire, raw_len, &content_hash)
                    .map(|p| (p, content_hash))
            })
            .await;
            match decoded {
                Ok(Ok((payload, hash))) => {
                    let applied = tokio::task::spawn_blocking(move || {
                        session.complete_remote_fetch(seq, payload, hash)
                    })
                    .await
                    .unwrap_or(false);
                    if applied {
                        FetchOutcome::Ready {
                            seq,
                            format,
                            bytes: wire_len,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        }
                    } else {
                        FetchOutcome::Skipped { seq }
                    }
                }
                _ => FetchOutcome::Failed { seq, message: "剪贴板数据校验失败".into() },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use stream_proto::{LanServer, connect_lan};

    struct FakeClientClip {
        events_rx: Mutex<Option<mpsc::Receiver<ClientClipboardEvent>>>,
        local_text: Mutex<Option<(u64, String)>>,
        remote_offers: Mutex<Vec<(u64, Vec<ClipboardFormat>)>>,
        fetched: Mutex<Vec<(u64, ClipboardPayload)>>,
        statuses: Mutex<Vec<(ClipboardStatusKind, String)>>,
        active: AtomicBool,
    }

    impl ClientClipboardSession for FakeClientClip {
        fn take_events(&mut self) -> Option<mpsc::Receiver<ClientClipboardEvent>> {
            self.events_rx.lock().unwrap().take()
        }
        fn initial_offer(&self) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)> {
            self.local_text.lock().unwrap().as_ref().map(|(seq, _)| (*seq, vec![ClipboardFormat::Text], None))
        }
        fn on_remote_offer(&self, seq: u64, formats: Vec<ClipboardFormat>, _hash: Option<String>) {
            self.remote_offers.lock().unwrap().push((seq, formats));
        }
        fn on_remote_cancel(&self, _seq: u64) {}
        fn complete_remote_fetch(&self, seq: u64, payload: ClipboardPayload, _hash: String) -> bool {
            self.fetched.lock().unwrap().push((seq, payload));
            true
        }
        fn read_local(&self, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
            if format != ClipboardFormat::Text {
                return Err((ClipboardErrorCode::UnsupportedFormat, "no".into()));
            }
            let guard = self.local_text.lock().unwrap();
            match guard.as_ref() {
                Some((cur, text)) if *cur == seq => Ok(ClipboardPayload::Text(text.clone())),
                _ => Err((ClipboardErrorCode::Stale, "stale".into())),
            }
        }
        fn set_sync_active(&self, active: bool) {
            self.active.store(active, Ordering::Release);
        }
        fn notify_status(&self, kind: ClipboardStatusKind, message: String) {
            self.statuses.lock().unwrap().push((kind, message));
        }
    }

    struct SharedClientClip(Arc<FakeClientClip>);

    impl ClientClipboardSession for SharedClientClip {
        fn take_events(&mut self) -> Option<mpsc::Receiver<ClientClipboardEvent>> {
            self.0.events_rx.lock().unwrap().take()
        }
        fn initial_offer(&self) -> Option<(u64, Vec<ClipboardFormat>, Option<String>)> { self.0.initial_offer() }
        fn on_remote_offer(&self, seq: u64, formats: Vec<ClipboardFormat>, hash: Option<String>) {
            self.0.on_remote_offer(seq, formats, hash);
        }
        fn on_remote_cancel(&self, seq: u64) { self.0.on_remote_cancel(seq); }
        fn complete_remote_fetch(&self, seq: u64, payload: ClipboardPayload, hash: String) -> bool {
            self.0.complete_remote_fetch(seq, payload, hash)
        }
        fn read_local(&self, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
            self.0.read_local(seq, format)
        }
        fn set_sync_active(&self, active: bool) { self.0.set_sync_active(active); }
        fn notify_status(&self, kind: ClipboardStatusKind, message: String) { self.0.notify_status(kind, message); }
    }

    #[tokio::test]
    async fn loopback_initial_offer_deflate_text_and_on_demand_png() {
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let long_text = "初始剪贴板内容 - GGYC clipboard sync!\n".repeat(300);
        let mut png_bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        png_bytes.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let png_for_host = png_bytes.clone();
        let expected_text = long_text.clone();

        let host_task = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut sig_tx, mut sig_rx) = conn.accept_bi().await.unwrap();
            let mut tag = [0u8; 1];
            sig_rx.read_exact(&mut tag).await.unwrap();
            assert_eq!(tag[0], STREAM_TAG_CLIPBOARD_SIGNAL);

            // 1. 收到主控端初始单向 Offer，此时无正文流；随后按需拉取长文本（验证 DEFLATE）
            let offer = read_signal(&mut sig_rx).await.unwrap();
            assert!(matches!(offer, ClipboardSignal::Offer { seq: 1, .. }));

            let (mut dtx, mut drx) = conn.open_bi().await.unwrap();
            dtx.write_all(&[STREAM_TAG_CLIPBOARD_DATA]).await.unwrap();
            write_fetch_request(&mut dtx, &ClipboardFetchRequest { seq: 1, format: ClipboardFormat::Text }).await.unwrap();
            let _ = dtx.finish();
            let (hdr, body) = read_fetch_response(&mut drx).await.unwrap();
            let ClipboardFetchResponse::Ok { encoding, raw_len, content_hash, .. } = hdr else { panic!("expected ok") };
            assert_eq!(encoding, stream_proto::clipboard::PayloadEncoding::Deflate);
            let decoded = decode_payload(ClipboardFormat::Text, encoding, body.as_deref().unwrap(), raw_len, &content_hash).unwrap();
            assert_eq!(decoded, ClipboardPayload::Text(expected_text));

            // 2. 主机发 PNG Offer，并等待主控端按需拉取
            write_signal(&mut sig_tx, &ClipboardSignal::Offer {
                seq: 42,
                formats: vec![ClipboardFormat::Image],
                content_hash: None,
            }).await.unwrap();

            let (mut rtx, mut rrx) = conn.accept_bi().await.unwrap();
            rrx.read_exact(&mut tag).await.unwrap();
            assert_eq!(tag[0], STREAM_TAG_CLIPBOARD_DATA);
            let req = read_fetch_request(&mut rrx).await.unwrap();
            assert_eq!(req, ClipboardFetchRequest { seq: 42, format: ClipboardFormat::Image });
            let enc = encode_payload(&ClipboardPayload::ImagePng(png_for_host)).unwrap();
            write_fetch_response(&mut rtx, &enc.response_header(), Some(&enc.wire)).await.unwrap();
            let _ = rtx.finish();

            // 3. 收到主控端关闭开关后的 Toggle(false)
            let toggle = read_signal(&mut sig_rx).await.unwrap();
            assert_eq!(toggle, ClipboardSignal::Toggle { enabled: false });
        });

        let (_ep, conn) = connect_lan(addr).await.unwrap();
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let state = Arc::new(FakeClientClip {
            events_rx: Mutex::new(Some(ev_rx)),
            local_text: Mutex::new(Some((1, long_text))),
            remote_offers: Mutex::new(Vec::new()),
            fetched: Mutex::new(Vec::new()),
            statuses: Mutex::new(Vec::new()),
            active: AtomicBool::new(false),
        });
        let (ctrl, _task) = spawn_client_clipboard(conn, Box::new(SharedClientClip(state.clone())), true, true);

        // 等待主机 PNG Offer 到达
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.remote_offers.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(*state.remote_offers.lock().unwrap(), vec![(42, vec![ClipboardFormat::Image])]);
        assert!(state.fetched.lock().unwrap().is_empty(), "Offer 不应提前拉取正文");

        // 触发按需拉取 PNG
        ev_tx.send(ClientClipboardEvent::FetchRequested { remote_seq: 42, format: ClipboardFormat::Image }).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.fetched.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(*state.fetched.lock().unwrap(), vec![(42, ClipboardPayload::ImagePng(png_bytes))]);

        ctrl.set_enabled(false);
        host_task.await.unwrap();
        assert!(!state.active.load(Ordering::Acquire));
    }
}
