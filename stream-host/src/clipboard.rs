//! 主机端剪贴板会话桥接：管理独立的 QUIC 双向信令流 (`0x02`) 和按需数据流 (`0x03`)。
//!
//! - 不占用控制流与心跳，大图/慢网络不会影响画面和键鼠。
//! - 每次只允许一个在途拉取任务（新请求覆盖旧请求），支持秒级取消。
//! - 仅在 `allowed_check`（仍配对）、`control_active`（控制态）、`sync_enabled` 与桌面为 `Default` 时工作。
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
use tokio::sync::{Semaphore, mpsc};
use tokio_util::task::AbortOnDropHandle;

const MAX_CONCURRENT_SERVE_FETCHES: usize = 2;
/// 对端的 Offer 可能先于切到控制态的消息到达，等这么久；再晚到的控制态不使用旧 Offer。
const PENDING_OFFER_TTL: Duration = Duration::from_secs(2);
const POLICY_CHECK_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone)]
pub enum HostClipboardEvent {
    LocalChanged {
        seq: u64,
        formats: Vec<ClipboardFormat>,
        content_hash: Option<String>,
    },
    FetchRequested {
        remote_seq: u64,
        format: ClipboardFormat,
    },
    LocalOverride {
        cancelled_remote_seq: u64,
    },
    DesktopAvailable(bool),
}

pub trait HostClipboardSession: Send + Sync {
    fn take_events(&mut self) -> Option<mpsc::Receiver<HostClipboardEvent>>;
    fn is_desktop_available(&self) -> bool;
    fn set_remote_offer(&self, seq: u64, formats: Vec<ClipboardFormat>, content_hash: Option<String>);
    fn complete_remote_fetch(&self, seq: u64, payload: ClipboardPayload, content_hash: String) -> bool;
    fn read_local(&self, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)>;
    fn set_enabled(&self, enabled: bool);
}

#[derive(Debug)]
enum FetchOutcome {
    Ready { seq: u64, format: ClipboardFormat, bytes: usize, elapsed_ms: u64 },
    Skipped { seq: u64 },
    TooLarge { seq: u64, message: String },
    Failed { seq: u64, message: String },
}

pub fn spawn_host_clipboard(
    conn: quinn::Connection,
    mut session: Box<dyn HostClipboardSession>,
    control_active: Arc<AtomicBool>,
    allowed_check: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
) -> AbortOnDropHandle<()> {
    let mut events_rx = session.take_events();
    let session: Arc<dyn HostClipboardSession> = Arc::from(session);
    AbortOnDropHandle::new(tokio::spawn(async move {
        let mut sync_enabled = true;
        let mut desktop_available = session.is_desktop_available();
        let mut revoked = false;
        let mut sig_tx: Option<quinn::SendStream> = None;
        let (sig_in_tx, mut sig_in_rx) = mpsc::channel::<ClipboardSignal>(32);
        let mut sig_reader: Option<AbortOnDropHandle<()>> = None;
        let mut fetch_task: Option<(u64, ClipboardFormat, AbortOnDropHandle<()>)> = None;
        let (fetch_done_tx, mut fetch_done_rx) = mpsc::channel::<FetchOutcome>(4);
        let serve_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_SERVE_FETCHES));
        let mut policy_tick = tokio::time::interval(POLICY_CHECK_INTERVAL);
        policy_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let is_allowed = |allowed_check: &Option<Arc<dyn Fn() -> bool + Send + Sync>>| -> bool {
            allowed_check.as_ref().is_none_or(|check| check())
        };
        let effective = |revoked: bool, sync_enabled: bool, ctrl: bool, desktop: bool| -> bool {
            !revoked && sync_enabled && ctrl && desktop
        };
        let mut last_effective = effective(
            revoked,
            sync_enabled,
            control_active.load(Ordering::Acquire),
            desktop_available,
        );
        session.set_enabled(last_effective);
        let mut pending_offer: Option<(Instant, u64, Vec<ClipboardFormat>, Option<String>)> = None;

        loop {
            tokio::select! {
                _ = conn.closed() => break,

                _ = policy_tick.tick() => {
                    if !revoked && !is_allowed(&allowed_check) {
                        revoked = true;
                        sync_enabled = false;
                        fetch_task = None;
                        session.set_enabled(false);
                        if let Some(tx) = sig_tx.as_mut() {
                            let _ = write_signal(tx, &ClipboardSignal::Toggle { enabled: false }).await;
                        }
                        diag::log!("host-clip: revoked (peer no longer paired)");
                    }
                    let now_eff = effective(
                        revoked,
                        sync_enabled,
                        control_active.load(Ordering::Acquire),
                        desktop_available,
                    );
                    if now_eff != last_effective {
                        last_effective = now_eff;
                        if !now_eff {
                            fetch_task = None;
                        }
                        session.set_enabled(now_eff);
                    }
                }

                accepted = conn.accept_bi() => {
                    let Ok((mut tx, mut rx)) = accepted else { break };
                    let mut tag = [0u8; 1];
                    if tokio::time::timeout(Duration::from_secs(5), rx.read_exact(&mut tag)).await.is_err() {
                        continue;
                    }
                    match tag[0] {
                        STREAM_TAG_CLIPBOARD_SIGNAL => {
                            if sig_tx.is_some() {
                                diag::warn!("host-clip: ignoring duplicate signal stream");
                                let _ = tx.reset(0u32.into());
                                let _ = rx.stop(0u32.into());
                                continue;
                            }
                            sig_tx = Some(tx);
                            let in_tx = sig_in_tx.clone();
                            sig_reader = Some(AbortOnDropHandle::new(tokio::spawn(async move {
                                while let Ok(msg) = read_signal(&mut rx).await {
                                    if in_tx.send(msg).await.is_err() {
                                        break;
                                    }
                                }
                            })));
                            diag::log!("host-clip: signal stream attached");
                        }
                        STREAM_TAG_CLIPBOARD_DATA => {
                            if !is_allowed(&allowed_check) {
                                revoked = true;
                            }
                            let can_serve = effective(
                                revoked,
                                sync_enabled,
                                control_active.load(Ordering::Acquire),
                                session.is_desktop_available(),
                            );
                            let desktop_ok = session.is_desktop_available();
                            let permits = serve_permits.clone();
                            let sess = session.clone();
                            tokio::spawn(async move {
                                let Ok(_permit) = permits.try_acquire_owned() else {
                                    let _ = write_fetch_response(
                                        &mut tx,
                                        &ClipboardFetchResponse::Err {
                                            code: ClipboardErrorCode::Busy,
                                            message: "剪贴板忙，请稍后重试".into(),
                                        },
                                        None,
                                    ).await;
                                    return;
                                };
                                serve_fetch(tx, rx, sess, can_serve, desktop_ok).await;
                            });
                        }
                        _ => {
                            let _ = tx.reset(0u32.into());
                            let _ = rx.stop(0u32.into());
                        }
                    }
                }

                sig = sig_in_rx.recv() => {
                    let Some(sig) = sig else {
                        sig_tx = None;
                        sig_reader = None;
                        continue;
                    };
                    match sig {
                        ClipboardSignal::Toggle { enabled } => {
                            sync_enabled = enabled && !revoked;
                            let now_eff = effective(
                                revoked,
                                sync_enabled,
                                control_active.load(Ordering::Acquire),
                                desktop_available,
                            );
                            last_effective = now_eff;
                            if !now_eff {
                                fetch_task = None;
                            }
                            session.set_enabled(now_eff);
                            diag::log!("host-clip: sync toggled enabled={sync_enabled}");
                        }
                        ClipboardSignal::Offer { seq, formats, content_hash } => {
                            if !is_allowed(&allowed_check) {
                                revoked = true;
                                session.set_enabled(false);
                                continue;
                            }
                            // 控制态走另一条流，可能还没到，先记下，由循环末尾统一应用
                            if effective(revoked, sync_enabled, true, desktop_available) {
                                pending_offer = Some((Instant::now(), seq, formats, content_hash));
                            }
                        }
                        ClipboardSignal::Cancel { seq } => {
                            if fetch_task.as_ref().is_some_and(|(active_seq, ..)| *active_seq == seq) {
                                fetch_task = None;
                                diag::log!("host-clip: cancelled fetch seq={seq}");
                            }
                        }
                        ClipboardSignal::Status { .. } => {}
                    }
                }

                ev = recv_event(&mut events_rx) => {
                    let Some(ev) = ev else {
                        events_rx = None;
                        continue;
                    };
                    match ev {
                        HostClipboardEvent::LocalChanged { seq, formats, content_hash } => {
                            if !is_allowed(&allowed_check) {
                                revoked = true;
                                continue;
                            }
                            if effective(
                                revoked,
                                sync_enabled,
                                control_active.load(Ordering::Acquire),
                                desktop_available,
                            ) && let Some(tx) = sig_tx.as_mut()
                            {
                                let _ = write_signal(
                                    tx,
                                    &ClipboardSignal::Offer { seq, formats, content_hash },
                                ).await;
                            }
                        }
                        HostClipboardEvent::FetchRequested { remote_seq, format } => {
                            if !is_allowed(&allowed_check) {
                                revoked = true;
                                continue;
                            }
                            if !effective(
                                revoked,
                                sync_enabled,
                                control_active.load(Ordering::Acquire),
                                desktop_available,
                            ) {
                                continue;
                            }
                            if fetch_task.as_ref().is_some_and(|(s, f, task)| {
                                *s == remote_seq && *f == format && !task.is_finished()
                            }) {
                                // 粘贴的程序常会连续读几次，让已在途的那次跑完
                                continue;
                            }
                            if let Some(tx) = sig_tx.as_mut() {
                                let _ = write_signal(
                                    tx,
                                    &ClipboardSignal::Status {
                                        kind: ClipboardStatusKind::Fetching,
                                        message: "正在获取远端剪贴板…".into(),
                                    },
                                ).await;
                            }
                            // 新拉取直接取消旧拉取
                            drop(fetch_task.take());
                            let conn = conn.clone();
                            let sess = session.clone();
                            let done_tx = fetch_done_tx.clone();
                            let handle = AbortOnDropHandle::new(tokio::spawn(async move {
                                let out = run_fetch(conn, sess, remote_seq, format).await;
                                let _ = done_tx.send(out).await;
                            }));
                            fetch_task = Some((remote_seq, format, handle));
                        }
                        HostClipboardEvent::LocalOverride { cancelled_remote_seq } => {
                            if fetch_task.as_ref().is_some_and(|(s, ..)| *s == cancelled_remote_seq) {
                                fetch_task = None;
                            }
                        }
                        HostClipboardEvent::DesktopAvailable(avail) => {
                            if avail != desktop_available {
                                desktop_available = avail;
                                let now_eff = effective(
                                    revoked,
                                    sync_enabled,
                                    control_active.load(Ordering::Acquire),
                                    desktop_available,
                                );
                                last_effective = now_eff;
                                if !avail {
                                    fetch_task = None;
                                    session.set_enabled(false);
                                    if let Some(tx) = sig_tx.as_mut() {
                                        let _ = write_signal(
                                            tx,
                                            &ClipboardSignal::Status {
                                                kind: ClipboardStatusKind::DesktopLocked,
                                                message: "远程桌面已锁定或处于安全桌面，剪贴板同步已暂停".into(),
                                            },
                                        ).await;
                                    }
                                } else {
                                    session.set_enabled(now_eff);
                                }
                                diag::log!("host-clip: desktop_available={desktop_available}");
                            }
                        }
                    }
                }

                Some(outcome) = fetch_done_rx.recv() => {
                    match outcome {
                        FetchOutcome::Ready { seq, format, bytes, elapsed_ms } => {
                            diag::log!("host-clip: fetched seq={seq} format={} bytes={bytes} elapsed_ms={elapsed_ms}", format.label());
                            if let Some(tx) = sig_tx.as_mut() {
                                let _ = write_signal(
                                    tx,
                                    &ClipboardSignal::Status {
                                        kind: ClipboardStatusKind::Ready,
                                        message: "剪贴板已就绪，请再次粘贴".into(),
                                    },
                                ).await;
                            }
                        }
                        FetchOutcome::Skipped { seq } => {
                            diag::log!("host-clip: skipped stale fetch seq={seq}");
                        }
                        FetchOutcome::TooLarge { seq, message } => {
                            diag::log!("host-clip: fetch seq={seq} too large");
                            if let Some(tx) = sig_tx.as_mut() {
                                let _ = write_signal(
                                    tx,
                                    &ClipboardSignal::Status { kind: ClipboardStatusKind::TooLarge, message },
                                ).await;
                            }
                        }
                        FetchOutcome::Failed { seq, message } => {
                            diag::log!("host-clip: fetch seq={seq} failed");
                            if let Some(tx) = sig_tx.as_mut() {
                                let _ = write_signal(
                                    tx,
                                    &ClipboardSignal::Status { kind: ClipboardStatusKind::Failed, message },
                                ).await;
                            }
                        }
                    }
                }
            }

            // 刚进入控制态时会话还没启用，会直接丢弃 Offer，所以必须先启用再应用。
            if effective(
                revoked,
                sync_enabled,
                control_active.load(Ordering::Acquire),
                desktop_available,
            ) && let Some((received, seq, formats, content_hash)) = pending_offer.take()
                && received.elapsed() < PENDING_OFFER_TTL
            {
                if !last_effective {
                    last_effective = true;
                    session.set_enabled(true);
                }
                session.set_remote_offer(seq, formats, content_hash);
                diag::log!("host-clip: remote offer seq={seq}");
            }
        }
        drop(sig_reader);
        drop(fetch_task);
        session.set_enabled(false);
    }))
}

async fn recv_event(rx: &mut Option<mpsc::Receiver<HostClipboardEvent>>) -> Option<HostClipboardEvent> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn serve_fetch(
    mut tx: quinn::SendStream,
    mut rx: quinn::RecvStream,
    session: Arc<dyn HostClipboardSession>,
    can_serve: bool,
    desktop_ok: bool,
) {
    let started = Instant::now();
    let req = match tokio::time::timeout(Duration::from_secs(5), read_fetch_request(&mut rx)).await {
        Ok(Ok(req)) => req,
        _ => return,
    };
    if !can_serve {
        let (code, message) = if !desktop_ok {
            (ClipboardErrorCode::DesktopLocked, "远程桌面已锁定或处于安全桌面".into())
        } else {
            (ClipboardErrorCode::Disabled, "剪贴板同步已关闭".into())
        };
        let _ = write_fetch_response(&mut tx, &ClipboardFetchResponse::Err { code, message }, None).await;
        let _ = tx.finish();
        return;
    }
    let res = tokio::task::spawn_blocking(move || session.read_local(req.seq, req.format)).await;
    let encoded = match res {
        Ok(Ok(payload)) => encode_payload(&payload),
        Ok(Err(e)) => Err(e),
        Err(_) => Err((ClipboardErrorCode::Internal, "读取远程剪贴板失败".into())),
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
                "host-clip: served seq={} format={} enc={:?} wire={} raw={} ok={ok} elapsed_ms={}",
                req.seq,
                req.format.label(),
                enc.encoding,
                wire_len,
                enc.raw_len,
                started.elapsed().as_millis()
            );
        }
        Err((code, message)) => {
            diag::log!("host-clip: serve seq={} rejected code={code:?}", req.seq);
            let _ = write_fetch_response(&mut tx, &ClipboardFetchResponse::Err { code, message }, None).await;
        }
    }
    let _ = tx.finish();
}

async fn run_fetch(
    conn: quinn::Connection,
    session: Arc<dyn HostClipboardSession>,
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
        Ok(Err(_)) => return FetchOutcome::Failed { seq, message: "读取对端剪贴板失败".into() },
        Err(_) => return FetchOutcome::Failed { seq, message: "读取对端剪贴板超时".into() },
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
    use tokio::io::AsyncWriteExt;

    struct FakeHostClip {
        rx: Mutex<Option<mpsc::Receiver<HostClipboardEvent>>>,
        desktop_ok: AtomicBool,
        enabled: AtomicBool,
        offers: Mutex<Vec<(u64, Vec<ClipboardFormat>)>>,
        local_text: Mutex<Option<(u64, String)>>,
    }

    struct SharedHostClip(Arc<FakeHostClip>);

    impl HostClipboardSession for SharedHostClip {
        fn take_events(&mut self) -> Option<mpsc::Receiver<HostClipboardEvent>> {
            self.0.rx.lock().unwrap().take()
        }
        fn is_desktop_available(&self) -> bool { self.0.desktop_ok.load(Ordering::Acquire) }
        fn set_remote_offer(&self, seq: u64, formats: Vec<ClipboardFormat>, _h: Option<String>) {
            // 与真实实现一致：未启用时直接丢弃
            if self.0.enabled.load(Ordering::Acquire) {
                self.0.offers.lock().unwrap().push((seq, formats));
            }
        }
        fn complete_remote_fetch(&self, _seq: u64, _payload: ClipboardPayload, _h: String) -> bool { true }
        fn read_local(&self, seq: u64, format: ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> {
            if format != ClipboardFormat::Text {
                return Err((ClipboardErrorCode::UnsupportedFormat, "no".into()));
            }
            match self.0.local_text.lock().unwrap().as_ref() {
                Some((s, t)) if *s == seq => Ok(ClipboardPayload::Text(t.clone())),
                _ => Err((ClipboardErrorCode::Stale, "stale".into())),
            }
        }
        fn set_enabled(&self, enabled: bool) { self.0.enabled.store(enabled, Ordering::Release); }
    }

    async fn fetch_text(conn: &quinn::Connection, seq: u64) -> ClipboardFetchResponse {
        let (mut tx, mut rx) = conn.open_bi().await.unwrap();
        tx.write_all(&[STREAM_TAG_CLIPBOARD_DATA]).await.unwrap();
        write_fetch_request(&mut tx, &ClipboardFetchRequest { seq, format: ClipboardFormat::Text }).await.unwrap();
        let _ = tx.finish();
        read_fetch_response(&mut rx).await.unwrap().0
    }

    #[tokio::test]
    async fn host_clipboard_enforces_desktop_lock_and_unpair_revoke() {
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let allowed = Arc::new(AtomicBool::new(true));
        let control_active = Arc::new(AtomicBool::new(true));
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let state = Arc::new(FakeHostClip {
            rx: Mutex::new(Some(ev_rx)),
            desktop_ok: AtomicBool::new(true),
            enabled: AtomicBool::new(false),
            offers: Mutex::new(Vec::new()),
            local_text: Mutex::new(Some((5, "secret-ok".into()))),
        });
        let st_h = state.clone();
        let allow_h = allowed.clone();
        let ctrl_h = control_active.clone();

        let host_task = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let _clip = spawn_host_clipboard(
                conn.clone(),
                Box::new(SharedHostClip(st_h)),
                ctrl_h,
                Some(Arc::new(move || allow_h.load(Ordering::Acquire))),
            );
            conn.closed().await;
        });

        let (_ep, conn) = connect_lan(addr).await.unwrap();
        let (mut sig_tx, mut sig_rx) = conn.open_bi().await.unwrap();
        sig_tx.write_all(&[STREAM_TAG_CLIPBOARD_SIGNAL]).await.unwrap();
        sig_tx.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 正常时允许读取
        assert!(matches!(fetch_text(&conn, 5).await, ClipboardFetchResponse::Ok { .. }));

        // 锁屏 / 安全桌面时拒绝读取并通知控制端
        state.desktop_ok.store(false, Ordering::Release);
        ev_tx.send(HostClipboardEvent::DesktopAvailable(false)).await.unwrap();
        let locked_sig = read_signal(&mut sig_rx).await.unwrap();
        assert!(matches!(locked_sig, ClipboardSignal::Status { kind: ClipboardStatusKind::DesktopLocked, .. }));
        assert!(matches!(
            fetch_text(&conn, 5).await,
            ClipboardFetchResponse::Err { code: ClipboardErrorCode::DesktopLocked, .. }
        ));

        // 恢复桌面后允许读取
        state.desktop_ok.store(true, Ordering::Release);
        ev_tx.send(HostClipboardEvent::DesktopAvailable(true)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(matches!(fetch_text(&conn, 5).await, ClipboardFetchResponse::Ok { .. }));

        // 一次粘贴触发多次读取时，只向对端取一次
        for _ in 0..3 {
            ev_tx.send(HostClipboardEvent::FetchRequested { remote_seq: 7, format: ClipboardFormat::Text }).await.unwrap();
        }
        let fetching = read_signal(&mut sig_rx).await.unwrap();
        assert!(matches!(fetching, ClipboardSignal::Status { kind: ClipboardStatusKind::Fetching, .. }));
        let _in_flight = conn.accept_bi().await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(200), conn.accept_bi()).await.is_err());

        // 取消配对后立刻吊销并拒绝读取
        allowed.store(false, Ordering::Release);
        let toggled = tokio::time::timeout(Duration::from_secs(2), read_signal(&mut sig_rx)).await.unwrap().unwrap();
        assert_eq!(toggled, ClipboardSignal::Toggle { enabled: false });
        assert!(matches!(
            fetch_text(&conn, 5).await,
            ClipboardFetchResponse::Err { code: ClipboardErrorCode::Disabled, .. }
        ));
        assert!(!state.enabled.load(Ordering::Acquire));

        conn.close(0u32.into(), b"done");
        host_task.await.unwrap();
    }

    #[tokio::test]
    async fn offer_racing_with_control_is_applied_unless_stale() {
        let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let control_active = Arc::new(AtomicBool::new(false));
        let state = Arc::new(FakeHostClip {
            rx: Mutex::new(None),
            desktop_ok: AtomicBool::new(true),
            enabled: AtomicBool::new(false),
            offers: Mutex::new(Vec::new()),
            local_text: Mutex::new(None),
        });
        let (st_h, ctrl_h) = (state.clone(), control_active.clone());
        let host_task = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let _clip = spawn_host_clipboard(conn.clone(), Box::new(SharedHostClip(st_h)), ctrl_h, None);
            conn.closed().await;
        });
        let (_ep, conn) = connect_lan(addr).await.unwrap();
        let (mut sig_tx, _sig_rx) = conn.open_bi().await.unwrap();
        sig_tx.write_all(&[STREAM_TAG_CLIPBOARD_SIGNAL]).await.unwrap();
        let offer = |seq| ClipboardSignal::Offer { seq, formats: vec![ClipboardFormat::Text], content_hash: None };
        let seqs = || state.offers.lock().unwrap().iter().map(|(seq, _)| *seq).collect::<Vec<_>>();
        let settle = || tokio::time::sleep(POLICY_CHECK_INTERVAL * 2);
        tokio::time::sleep(Duration::from_millis(50)).await;

        // 刚切到控制态，策略检查还没轮到，Offer 就到了
        control_active.store(true, Ordering::Release);
        write_signal(&mut sig_tx, &offer(1)).await.unwrap();
        settle().await;
        assert_eq!(seqs(), [1]);

        // Offer 比控制态先到：仅观看期间不应用，进入控制后补上，且只应用一次
        control_active.store(false, Ordering::Release);
        settle().await;
        write_signal(&mut sig_tx, &offer(2)).await.unwrap();
        settle().await;
        assert_eq!(seqs(), [1]);
        control_active.store(true, Ordering::Release);
        settle().await;
        settle().await;
        assert_eq!(seqs(), [1, 2]);

        // 过了很久才进入控制，旧 Offer 不能覆盖被控机的剪贴板
        control_active.store(false, Ordering::Release);
        settle().await;
        write_signal(&mut sig_tx, &offer(3)).await.unwrap();
        tokio::time::sleep(PENDING_OFFER_TTL + Duration::from_millis(200)).await;
        control_active.store(true, Ordering::Release);
        settle().await;
        assert_eq!(seqs(), [1, 2]);

        conn.close(0u32.into(), b"done");
        host_task.await.unwrap();
    }
}
