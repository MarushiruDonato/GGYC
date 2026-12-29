use super::*;
use crate::state::now_unix_secs;
use std::sync::{Mutex, atomic::{AtomicBool, AtomicUsize, Ordering}};
use stream_proto::{ChainHop, ControlMessage, LanServer, connect_lan, control::PROTOCOL_VERSION, write_control};

struct Hooks {
    store: Store,
    prompts: AtomicUsize,
    status: Mutex<HostStatus>,
    locked: bool,
    /// 现在不接受看屏幕，见 [`HostHooks::may_accept`]
    closed: AtomicBool,
    signal: std::sync::OnceLock<iroh::Endpoint>,
    /// 弹窗一直没人点；弹窗被撤掉时发出通知
    prompt_waits: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// 点“允许”时本机已经不能接入了
    closes_on_prompt: AtomicBool,
}

impl Hooks {
    fn new(locked: bool) -> Arc<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ggyc-accept-{}-{}-{}", std::process::id(), now_unix_secs(), NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir).unwrap();
        Arc::new(Self { store: Store::at(dir).unwrap(), prompts: AtomicUsize::new(0), status: Mutex::new(HostStatus::Off), locked, closed: AtomicBool::new(false), signal: Default::default(), prompt_waits: Default::default(), closes_on_prompt: Default::default() })
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.store.dir());
    }
}

impl HostHooks for Hooks {
    fn store(&self) -> &Store { &self.store }
    fn local_name(&self) -> String { "host".into() }
    fn config(&self) -> HostConfig {
        HostConfig { temp_require_confirm: false, ..Default::default() }
    }
    fn set_status(&self, status: HostStatus) { *self.status.lock().unwrap() = status; }
    fn temp_code(&self) -> ShortCode { ShortCode::generate() }
    fn rotate_temp_code(&self) {}
    fn temp_code_changed(&self) -> Arc<Notify> { Arc::default() }
    fn may_accept(&self) -> Result<(), String> {
        if self.closed.load(Ordering::Relaxed) { Err("closed".into()) } else { Ok(()) }
    }
    fn unattended_check(&self) -> Result<(), String> {
        if self.locked { Err("locked".into()) } else { Ok(()) }
    }
    fn unpaired_may_stay(&self) -> bool { !self.locked }
    fn ask_allow(&self, _: String) -> BoxFuture<bool> {
        self.prompts.fetch_add(1, Ordering::Relaxed);
        if self.closes_on_prompt.load(Ordering::Relaxed) {
            self.closed.store(true, Ordering::Relaxed);
        }
        match self.prompt_waits.lock().unwrap().take() {
            // 发送端随这个 future 一起丢掉，接收端据此知道弹窗撤了
            Some(dismissed) => Box::pin(async move {
                let _dismissed = dismissed;
                std::future::pending().await
            }),
            None => Box::pin(async { true }),
        }
    }
    fn temp_enabled(&self) -> bool { false }
    fn discovery_enabled(&self) -> bool { false }
    fn signal_endpoint(&self) -> BoxFuture<Result<peerlink::tunnel::Endpoint>> {
        match self.signal.get().cloned() {
            Some(ep) => Box::pin(async move { Ok(ep) }),
            None => Box::pin(std::future::pending()),
        }
    }
}

fn test_lease(host: &Hooks, name: &str) -> String {
    if cfg!(target_os = "windows") {
        format!(r"Local\GGYC.{name}.{}", std::process::id())
    } else {
        SessionLease::default_name(&host.store)
    }
}

fn local_files() -> Files {
    Files::Local(Arc::new(file_transfer::FileServer::default()))
}

fn file_host(hooks: &Hooks) -> Arc<FileHost> {
    FileHost::new(hooks.store.clone(), local_files(), CancellationToken::new(), || stream_proto::courtesy::Mode::Free)
}

fn hello(version: u16, role: &str, chain: Vec<ChainHop>, allow_loop: bool) -> ControlMessage {
    ControlMessage::Hello {
        protocol_version: version, role: role.into(), capabilities: Default::default(), chain, allow_loop,
    }
}

#[test]
fn loop_requires_an_explicit_confirmation_for_the_current_host() {
    let hooks = Hooks::new(false);
    let hop = ChainHop {
        name: "local".into(),
        ids: vec![hooks.store.secret_key().unwrap().public().to_string()],
    };
    let check = |chain, allow| loop_to_refuse(&hello(PROTOCOL_VERSION, "client", chain, allow), &*hooks);
    assert!(check(vec![hop.clone()], false).unwrap().is_self());
    assert!(check(vec![hop], true).is_none());
    assert!(check(vec![], false).is_none());
}

async fn admission(locked: bool, slots: usize, paired: bool, cli: Option<bool>, version: u16) -> (bool, bool, usize) {
    admission_with(Hooks::new(locked), "Admission", slots, paired, cli, version).await
}

async fn admission_with(
    hooks: Arc<Hooks>, lease: &str, slots: usize, paired: bool, cli: Option<bool>, version: u16,
) -> (bool, bool, usize) {
    let client = Hooks::new(false);
    let key = client.store.secret_key().unwrap();
    if paired {
        hooks.store.add_device("paired", key.public()).unwrap();
    }
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let gate = Arc::new(Semaphore::new(slots));
    let host = async {
        let incoming = server.accept().await.unwrap();
        if let Some(allow) = cli {
            crate::cli_admit_lan(incoming, allow, hooks.store.clone(), file_host(&hooks)).await
        } else {
            admit_lan(hooks.clone(), Arc::new(Slots::new(test_lease(&hooks, lease))), file_host(&hooks), gate, incoming).await
        }
    };
    let controller = async {
        let (endpoint, conn) = connect_lan(addr).await.unwrap();
        let auth = peerlink::lan_auth::prove(&conn, &key, "client").await;
        let mut streams = None;
        if auth.is_ok() {
            let (mut tx, rx) = conn.open_bi().await.unwrap();
            write_control(&mut tx, &hello(version, stream_proto::probe::PROBE_ROLE, vec![], false)).await.unwrap();
            streams = Some((tx, rx));
        }
        (auth.is_ok(), endpoint, conn, streams)
    };
    let (result, (ok, _ep, conn, _streams)) = tokio::time::timeout(
        Duration::from_secs(8), async { tokio::join!(host, controller) }
    ).await.unwrap();
    conn.close(0u32.into(), b"done");
    if let Some(accepted) = &result { assert!(accepted.opened.is_probe()); }
    (ok, result.is_some(), hooks.prompts.load(Ordering::Relaxed))
}

#[tokio::test]
async fn direct_lan_prompts_even_with_temp_confirmation_disabled() {
    assert_eq!(admission(false, 1, false, None, PROTOCOL_VERSION).await, (true, true, 1));
    assert_eq!(admission(true, 1, false, None, PROTOCOL_VERSION).await, (false, false, 0));
    assert_eq!(admission(false, 0, false, None, PROTOCOL_VERSION).await, (false, false, 0));
    assert_eq!(admission(true, 0, true, None, PROTOCOL_VERSION).await, (true, true, 0));
}

#[tokio::test]
async fn a_session_waits_for_the_woken_display_but_not_forever() {
    let start = Instant::now();
    until_display_ready(|| start.elapsed() >= Duration::from_millis(120), Duration::from_secs(30)).await;
    assert!((Duration::from_millis(120)..Duration::from_secs(10)).contains(&start.elapsed()));
    let start = Instant::now();
    until_display_ready(|| false, Duration::from_millis(120)).await;
    assert!(start.elapsed() >= Duration::from_millis(120));
}

#[tokio::test]
async fn locking_only_ends_unpaired_sessions() {
    let ends = async |locked, paired| {
        let hooks = Hooks::new(locked);
        let wait = until_unpaired_must_leave(&*hooks, paired);
        tokio::time::timeout(LOCK_CHECK * 3, wait).await.is_ok()
    };
    assert!(ends(true, false).await);
    assert!(!ends(true, true).await);
    assert!(!ends(false, false).await);
}

#[tokio::test]
async fn no_prompt_while_this_machine_runs_a_network_test() {
    let hooks = Hooks::new(false);
    let admit = || admission_with(hooks.clone(), "Outgoing", 1, false, None, PROTOCOL_VERSION);
    let test = SessionLease::test(&test_lease(&hooks, "Outgoing")).unwrap();
    assert_eq!(admit().await, (false, false, 0));
    drop(test);
    assert_eq!(admit().await, (true, true, 1));
}

#[tokio::test]
async fn cli_unpaired_requires_opt_in_and_probe_checks_protocol() {
    assert_eq!(admission(false, 1, false, Some(false), PROTOCOL_VERSION).await, (false, false, 0));
    assert_eq!(admission(false, 1, false, Some(true), PROTOCOL_VERSION).await, (true, true, 0));
    assert_eq!(admission(false, 1, true, Some(false), PROTOCOL_VERSION + 1).await, (true, false, 0));
}

/// 没配对的控制端连局域网：返回被控端任务和控制端这边的连接。
async fn unpaired_lan(hooks: &Arc<Hooks>, lease: &str) -> (tokio::task::JoinHandle<bool>, quinn::Endpoint, quinn::Connection) {
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let (hooks, slots) = (hooks.clone(), Arc::new(Slots::new(test_lease(hooks, lease))));
    let host = tokio::spawn(async move {
        let incoming = server.accept().await.unwrap();
        let admitted = admit_lan(hooks.clone(), slots, file_host(&hooks), Arc::new(Semaphore::new(1)), incoming).await;
        admitted.is_some()
    });
    let (endpoint, conn) = connect_lan(addr).await.unwrap();
    (host, endpoint, conn)
}

#[tokio::test]
async fn a_controller_that_hangs_up_takes_the_prompt_with_it() {
    let (hooks, client) = (Hooks::new(false), Hooks::new(false));
    let (dismissed, gone) = tokio::sync::oneshot::channel();
    *hooks.prompt_waits.lock().unwrap() = Some(dismissed);
    let (host, _endpoint, conn) = unpaired_lan(&hooks, "Hangup").await;
    let key = client.store.secret_key().unwrap();
    let proving = tokio::spawn({
        let conn = conn.clone();
        async move { peerlink::lan_auth::prove(&conn, &key, "client").await.map(|_| ()) }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while hooks.prompts.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    conn.close(0u32.into(), b"cancelled");
    assert!(tokio::time::timeout(Duration::from_secs(5), gone).await.is_ok(), "弹窗还留着");
    assert!(!tokio::time::timeout(Duration::from_secs(5), host).await.unwrap().unwrap());
    assert!(proving.await.unwrap().is_err());
}

#[tokio::test]
async fn a_refusal_after_allow_still_tells_the_controller_why() {
    for round in 0..5 {
        let (hooks, client) = (Hooks::new(false), Hooks::new(false));
        hooks.closes_on_prompt.store(true, Ordering::Relaxed);
        let (host, _endpoint, conn) = unpaired_lan(&hooks, "Refusal").await;
        let proved = peerlink::lan_auth::prove(&conn, &client.store.secret_key().unwrap(), "client").await;
        let err = proved.expect_err("must be refused");
        assert_eq!(format!("{err:#}"), "closed", "round {round}");
        assert!(!host.await.unwrap());
    }
}

#[tokio::test]
async fn cli_tells_an_unpaired_controller_to_pair_before_sending_files() {
    let (hooks, client) = (Hooks::new(false), Hooks::new(false));
    let server = LanServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr();
    let id = hooks.store.secret_key().unwrap().public().to_string();
    let host = async {
        let incoming = server.accept().await.unwrap();
        crate::cli_admit_lan(incoming, true, hooks.store.clone(), file_host(&hooks)).await
    };
    let controller = async {
        let found = [stream_proto::discovery::FoundHost {
            name: "host".into(), device_id: id.clone(), addrs: vec![addr], platform: String::new(),
        }];
        let hint = stream_proto::discovery::LanHint::find(&found, &id, Instant::now());
        let (_endpoint, conn) = stream_proto::discovery::connect_files_candidate(&id, hint).await.unwrap();
        peerlink::lan_auth::prove(&conn, &client.store.secret_key().unwrap(), "client").await.map(|_| ())
    };
    let (admitted, proved) = tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(host, controller) }).await.unwrap();
    assert!(admitted.is_none());
    let err = format!("{:#}", proved.expect_err("must be refused"));
    assert!(err.contains("配对"), "{err}");
}

#[tokio::test]
async fn interleaved_events_preserve_a_partly_polled_accept() {
    let (tx, rx) = tokio::sync::oneshot::channel::<i32>();
    let mut slot: Option<BoxFuture<i32>> = Some(Box::pin(async { rx.await.unwrap() }));
    for _ in 0..12 {
        tokio::select! {
            biased;
            _ = poll_slot(&mut slot) => panic!("completed before signal"),
            _ = std::future::ready(()) => {}
        }
    }
    tx.send(42).unwrap();
    assert_eq!(poll_slot(&mut slot).await, 42);
}

#[tokio::test]
async fn link_test_cancels_pending_handshakes() {
    let mut pending = JoinSet::new();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    pending.spawn(async move {
        let _ = rx.await;
        None
    });
    refuse_pending_lan(&mut pending);
    assert!(pending.is_empty());
    let mut tx = tx;
    tokio::time::timeout(Duration::from_secs(1), tx.closed()).await.unwrap();
}
#[tokio::test]
async fn stopping_a_waiting_restart_preserves_the_first_exit_barrier() {
    let hooks = Hooks::new(false);
    let (tx, rx) = watch::channel(false);
    let slot = crate::backend::HostSlot::with_previous_exit(HostExit(rx));
    for _ in 0..5 {
        slot.start(&tokio::runtime::Handle::current(), hooks.clone());
        assert_eq!(*hooks.status.lock().unwrap(), HostStatus::Starting);
        assert!(slot.is_running());
        slot.stop_with(|| hooks.set_status(HostStatus::Off));
        assert!(!slot.is_running());
        assert!(tokio::time::timeout(Duration::from_millis(5), slot.wait_stopped()).await.is_err());
    }
    tx.send(true).unwrap();
    slot.wait_stopped().await;
    tokio::task::yield_now().await;
    assert_eq!(*hooks.status.lock().unwrap(), HostStatus::Off);
    assert!(!slot.is_running());
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
mod files;
mod recovery;
