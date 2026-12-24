//! 打通一次，多处使用：在已经打通的直连线路上再开新的 QUIC 连接，不用重新联系对方和打洞。
//!
//! 看画面和传文件仍是两条独立的连接，各自断开、各自控制速度，只是共用同一对套接字。
//! 新连接的身份用第一条连接导出的密钥核对：那把密钥只有当时经信令互相认证过的两端才算得出来，
//! 所以不需要再交换证书指纹和口令，也不改动打洞协商的格式。对方是旧版本时不会应答，改走原来的流程。

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail};
use iroh::EndpointId;
use tokio::{sync::watch, task::JoinSet, time::{Instant, timeout}};

use crate::punch::{self, Tunnel};

/// 新连接的用途。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Use {
    Stream,
    Files,
}

impl Use {
    const ALL: [Self; 2] = [Self::Stream, Self::Files];

    fn alpn(self) -> &'static [u8] {
        match self {
            Self::Stream => b"ggyc-path-stream/1",
            Self::Files => b"ggyc-path-files/1",
        }
    }
}

const SECRET_LABEL: &[u8] = b"ggyc path secret 1";
const BIND_LABEL: &[u8] = b"ggyc path bind 1";
/// 线路是通的话一两个往返就能连上。超过这个时间就当它断了，或者对方是旧版本。
const OPEN_TIMEOUT: Duration = Duration::from_secs(2);
/// 刚打通时对方可能还没准备好接新连接，会直接拒绝，隔一会儿再试。
const RETRY_NOT_READY: [Duration; 3] = [Duration::from_millis(200), Duration::from_millis(500), Duration::from_secs(1)];
const PROVE_TIMEOUT: Duration = Duration::from_secs(5);
/// 一条线路上同时处理的、还没核对身份的连接数。
const MAX_PENDING: usize = 4;
/// 多久看一次线路上还有没有连接。
const IDLE_CHECK: Duration = Duration::from_secs(1);

type Secret = [u8; 32];

fn export(conn: &quinn::Connection, label: &[u8]) -> Result<Secret> {
    let mut out = Secret::default();
    conn.export_keying_material(&mut out, label, b"").map_err(|_| anyhow::anyhow!("导出连接密钥失败"))?;
    Ok(out)
}

/// 证明自己知道线路的密钥。绑定到这条新连接，录下来也不能用在别的连接上。
fn proof(secret: &Secret, conn: &quinn::Connection, who: &[u8]) -> Result<blake3::Hash> {
    let mut hasher = blake3::Hasher::new_keyed(secret);
    hasher.update(&export(conn, BIND_LABEL)?);
    hasher.update(who);
    Ok(hasher.finalize())
}

async fn check(rx: &mut quinn::RecvStream, expected: blake3::Hash) -> Result<()> {
    let mut given = [0u8; 32];
    rx.read_exact(&mut given).await?;
    // blake3::Hash 的比较不随内容改变耗时
    if blake3::Hash::from(given) != expected {
        bail!("线路密钥不对");
    }
    Ok(())
}

/// 一条打通的线路。只要上面还有连接就能再开新的。
struct Path {
    id: u64,
    endpoint: quinn::Endpoint,
    peer: SocketAddr,
    secret: Secret,
}

impl Path {
    /// 不是打洞打通的（比如局域网直连）返回 `None`：那种连接本来就能直接连，用不着。
    fn new(tunnel: &Tunnel) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        if !punch::is_punched(&tunnel.conn) {
            return None;
        }
        Some(Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            endpoint: tunnel.endpoint.clone(),
            peer: tunnel.peer_addr(),
            secret: export(&tunnel.conn, SECRET_LABEL).ok()?,
        })
    }

    fn alive(&self) -> bool {
        self.endpoint.open_connections() > 0
    }

    async fn open(&self, purpose: Use, transport: Arc<quinn::TransportConfig>) -> Result<Tunnel> {
        let config = punch::quic_client_config(None, purpose.alpn(), transport)?;
        let conn = self.endpoint.connect_with(config, self.peer, "ggyc")?.await?;
        let proven = async {
            let (mut tx, mut rx) = conn.open_bi().await?;
            tx.write_all(proof(&self.secret, &conn, b"client")?.as_bytes()).await?;
            tx.finish()?;
            check(&mut rx, proof(&self.secret, &conn, b"host")?).await
        };
        if let Err(err) = proven.await {
            conn.close(1u32.into(), b"bad proof");
            return Err(err);
        }
        Ok(Tunnel { conn, endpoint: self.endpoint.clone() })
    }
}

/// 对方不认识这种用途：线路刚打通、还没换上 [`serve`] 的配置，或者对方是旧版本。
fn not_ready(err: &anyhow::Error) -> bool {
    const NO_APPLICATION_PROTOCOL: u8 = 120;
    matches!(err.downcast_ref(), Some(quinn::ConnectionError::ConnectionClosed(close))
        if close.error_code == quinn::TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL))
}

/// 主控端：按设备记着已经打通的线路。
pub struct Paths {
    open: Mutex<HashMap<EndpointId, Arc<Path>>>,
    changed: watch::Sender<()>,
}

impl Default for Paths {
    fn default() -> Self {
        Self { open: Mutex::default(), changed: watch::Sender::new(()) }
    }
}

impl Paths {
    fn lock(&self) -> MutexGuard<'_, HashMap<EndpointId, Arc<Path>>> {
        self.open.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, id: EndpointId) -> Option<Arc<Path>> {
        self.lock().get(&id).filter(|p| p.alive()).cloned()
    }

    /// 取消配对后不再用原来的线路开新连接。
    pub fn forget(&self, id: EndpointId) {
        self.lock().remove(&id);
    }

    fn register(self: &Arc<Self>, id: EndpointId, tunnel: &Tunnel) {
        let Some(path) = Path::new(tunnel).map(Arc::new) else { return };
        self.lock().insert(id, path.clone());
        self.changed.send_replace(());
        // 端点要等最后一个引用放掉才释放套接字，所以线路空下来就不能再留着
        let this = Arc::downgrade(self);
        tokio::spawn(async move {
            while path.alive() {
                tokio::time::sleep(IDLE_CHECK).await;
            }
            if let Some(this) = this.upgrade() {
                let mut open = this.lock();
                if open.get(&id).is_some_and(|p| p.id == path.id) {
                    open.remove(&id);
                }
            }
        });
    }

    /// 连接 `id`：有打通的线路就直接用，没有就走 `dial`。`dial` 还没连上时，
    /// 别处先打通了也马上用它的。`dial` 打通的线路会登记下来给别处用。
    pub async fn connect(
        self: &Arc<Self>, id: EndpointId, purpose: Use, transport: Arc<quinn::TransportConfig>,
        dial: impl Future<Output = Result<Tunnel>>,
    ) -> Result<Tunnel> {
        tokio::pin!(dial);
        let mut changed = self.changed.subscribe();
        let mut tried = None;
        let mut delays = RETRY_NOT_READY.iter();
        let mut retry_at: Option<Instant> = None;
        loop {
            changed.borrow_and_update();
            let retry = retry_at.take_if(|at| *at <= Instant::now()).is_some();
            if let Some(path) = self.get(id).filter(|p| retry || tried != Some(p.id)) {
                if tried.replace(path.id) != Some(path.id) {
                    delays = RETRY_NOT_READY.iter();
                }
                retry_at = None;
                let error = match timeout(OPEN_TIMEOUT, path.open(purpose, transport.clone())).await {
                    Ok(Ok(tunnel)) => {
                        diag::log!("path: {purpose:?} reuses the open path to {}", path.peer);
                        return Ok(tunnel);
                    }
                    Ok(Err(err)) => {
                        if not_ready(&err) {
                            retry_at = delays.next().map(|delay| Instant::now() + *delay);
                        }
                        format!("{err:#}")
                    }
                    Err(_) => "timed out".into(),
                };
                diag::log!("path: cannot reuse {} for {purpose:?}: {error}", path.peer);
            }
            tokio::select! {
                result = &mut dial => {
                    let tunnel = result?;
                    self.register(id, &tunnel);
                    return Ok(tunnel);
                }
                _ = changed.changed() => {}
                _ = async {
                    match retry_at {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
    }
}

/// 被控端：在刚打通的线路上等对方再开连接，直到线路上一条连接都没有了。
///
/// `allowed` 每次都问，返回假时不应答，对方会改走信令，从那里得到拒绝的原因。
/// 核对过身份的连接交给 `on`。
pub async fn serve(
    tunnel_conn: quinn::Connection, endpoint: quinn::Endpoint, transport: Arc<quinn::TransportConfig>,
    allowed: impl Fn(Use) -> bool + Send + Sync + 'static, on: impl Fn(Use, Tunnel),
) -> Result<()> {
    let allowed = Arc::new(allowed);
    let secret = export(&tunnel_conn, SECRET_LABEL)?;
    drop(tunnel_conn);
    let (cert, key) = punch::self_signed()?;
    let alpns = Use::ALL.map(|u| u.alpn().to_vec()).to_vec();
    endpoint.set_server_config(Some(punch::quic_server_config(cert, key, alpns, transport)?));
    let mut pending = JoinSet::new();
    let mut idle = tokio::time::interval(IDLE_CHECK);
    while endpoint.open_connections() > 0 {
        tokio::select! {
            _ = idle.tick() => {}
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                if pending.len() >= MAX_PENDING {
                    incoming.refuse();
                } else {
                    pending.spawn(timeout(PROVE_TIMEOUT, admit(incoming, secret, allowed.clone())));
                }
            }
            Some(done) = pending.join_next(), if !pending.is_empty() => {
                let Ok(Ok(result)) = done else { continue };
                match result {
                    Ok((purpose, conn)) => {
                        diag::log!("path: {purpose:?} reuses the open path from {}", conn.remote_address());
                        on(purpose, Tunnel { conn, endpoint: endpoint.clone() });
                    }
                    Err(err) => diag::log!("path: connection rejected: {err:#}"),
                }
            }
        }
    }
    Ok(())
}

async fn admit(
    incoming: quinn::Incoming, secret: Secret, allowed: Arc<impl Fn(Use) -> bool>,
) -> Result<(Use, quinn::Connection)> {
    let conn = incoming.await?;
    let proven = async {
        let alpn = punch::negotiated(&conn);
        let purpose = Use::ALL.into_iter().find(|u| alpn.as_deref() == Some(u.alpn())).context("用途不明")?;
        let (mut tx, mut rx) = conn.accept_bi().await?;
        check(&mut rx, proof(&secret, &conn, b"client")?).await?;
        if !allowed(purpose) {
            bail!("现在不接受");
        }
        tx.write_all(proof(&secret, &conn, b"host")?.as_bytes()).await?;
        tx.finish()?;
        Ok(purpose)
    };
    match proven.await {
        Ok(purpose) => Ok((purpose, conn)),
        Err(err) => {
            conn.close(1u32.into(), b"bad proof");
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transport() -> Arc<quinn::TransportConfig> {
        Arc::new(quinn::TransportConfig::default())
    }

    fn socket() -> std::net::UdpSocket {
        std::net::UdpSocket::bind("127.0.0.1:0").unwrap()
    }

    /// 打通一条线路，返回（开门方，拨号方）。
    async fn punched() -> (Tunnel, Tunnel) {
        let (cert, key) = punch::self_signed().unwrap();
        let fp = blake3::hash(&cert).to_hex().to_string();
        let alpn = b"ggyc-data/1";
        let server = punch::quic_server_config(cert, key, vec![alpn.to_vec()], transport()).unwrap();
        let runtime = || Arc::new(quinn::TokioRuntime);
        let opener = quinn::Endpoint::new(Default::default(), Some(server), socket(), runtime()).unwrap();
        let dialer = quinn::Endpoint::new(Default::default(), None, socket(), runtime()).unwrap();
        let config = punch::quic_client_config(Some(&fp), alpn, transport()).unwrap();
        let connecting = dialer.connect_with(config, opener.local_addr().unwrap(), "ggyc").unwrap();
        let (near, far) = tokio::join!(async { opener.accept().await.unwrap().await.unwrap() }, connecting);
        (Tunnel { conn: near, endpoint: opener }, Tunnel { conn: far.unwrap(), endpoint: dialer })
    }

    fn id() -> EndpointId {
        iroh::SecretKey::generate().public()
    }

    /// 被控端开始接新连接，收到的从通道里取。
    fn host(tunnel: &Tunnel, allowed: bool) -> tokio::sync::mpsc::UnboundedReceiver<(Use, Tunnel)> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::spawn(serve(tunnel.conn.clone(), tunnel.endpoint.clone(), transport(), move |_| allowed, move |purpose, tunnel| {
            let _ = tx.send((purpose, tunnel));
        }));
        rx
    }

    async fn no_dial() -> Result<Tunnel> {
        panic!("线路通着，不应该重新打洞")
    }

    async fn works(a: &Tunnel, b: &Tunnel) {
        let (mut tx, mut rx) = a.conn.open_bi().await.unwrap();
        tx.write_all(b"hi").await.unwrap();
        tx.finish().unwrap();
        let (mut back, mut got) = b.conn.accept_bi().await.unwrap();
        back.write_all(&got.read_to_end(8).await.unwrap()).await.unwrap();
        back.finish().unwrap();
        assert_eq!(rx.read_to_end(8).await.unwrap(), b"hi");
    }

    /// 不管打洞时谁是开门方都能复用；先开的那条断了，后开的不受影响，还能再开。
    #[tokio::test]
    async fn either_side_of_a_punch_can_be_reused_and_connections_are_independent() {
        for host_opened in [true, false] {
            let (opener, dialer) = punched().await;
            let (there, here) = if host_opened { (opener, dialer) } else { (dialer, opener) };
            let mut incoming = host(&there, true);
            let (paths, id) = (Arc::new(Paths::default()), id());
            let stream = paths.connect(id, Use::Stream, transport(), async { Ok(here) }).await.unwrap();

            let files = paths.connect(id, Use::Files, transport(), no_dial()).await.unwrap();
            let (purpose, files_there) = incoming.recv().await.unwrap();
            assert_eq!(purpose, Use::Files);
            works(&files, &files_there).await;

            stream.close().await;
            drop(there);
            works(&files, &files_there).await;
            let stream = paths.connect(id, Use::Stream, transport(), no_dial()).await.unwrap();
            let (purpose, stream_there) = incoming.recv().await.unwrap();
            assert_eq!(purpose, Use::Stream);
            works(&stream, &stream_there).await;
            works(&files, &files_there).await;
        }
    }

    #[tokio::test]
    async fn a_waiting_dial_switches_to_a_path_opened_elsewhere() {
        let (there, here) = punched().await;
        let mut incoming = host(&there, true);
        let (paths, id) = (Arc::new(Paths::default()), id());
        let waiting = tokio::spawn({
            let paths = paths.clone();
            async move { paths.connect(id, Use::Files, transport(), std::future::pending()).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        let _stream = paths.connect(id, Use::Stream, transport(), async { Ok(here) }).await.unwrap();
        let files = timeout(Duration::from_secs(5), waiting).await.unwrap().unwrap().unwrap();
        works(&files, &incoming.recv().await.unwrap().1).await;
    }

    /// 主控端握手一完成就来借线路，这时对方往往还没开始接新连接。
    #[tokio::test]
    async fn a_waiting_dial_retries_until_the_host_is_ready() {
        for host_opened in [true, false] {
            let (opener, dialer) = punched().await;
            let (there, here) = if host_opened { (opener, dialer) } else { (dialer, opener) };
            let (paths, id) = (Arc::new(Paths::default()), id());
            let waiting = tokio::spawn({
                let paths = paths.clone();
                async move { paths.connect(id, Use::Files, transport(), std::future::pending()).await }
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _stream = paths.connect(id, Use::Stream, transport(), async { Ok(here) }).await.unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!waiting.is_finished());
            let mut incoming = host(&there, true);
            let files = timeout(Duration::from_secs(5), waiting).await.expect("没有再试").unwrap().unwrap();
            works(&files, &incoming.recv().await.unwrap().1).await;
        }
    }

    /// 对方一直不接（旧版本）：试几次就停，不耽误自己打洞。
    #[tokio::test]
    async fn retries_stop_and_dialing_goes_on_when_the_host_never_gets_ready() {
        let (there, here) = punched().await;
        let (paths, id) = (Arc::new(Paths::default()), id());
        let _stream = paths.connect(id, Use::Stream, transport(), async { Ok(here) }).await.unwrap();
        let (_other, fresh) = punched().await;
        let addr = fresh.peer_addr();
        let dial = async {
            tokio::time::sleep(Duration::from_millis(2500)).await;
            Ok(fresh)
        };
        let files = timeout(Duration::from_secs(5), paths.connect(id, Use::Files, transport(), dial)).await.unwrap().unwrap();
        assert_eq!(files.peer_addr(), addr);
        drop(there);
    }

    #[tokio::test]
    async fn a_refused_reuse_falls_back_to_dialing_for_the_reason() {
        let (there, here) = punched().await;
        let mut incoming = host(&there, false);
        let (paths, id) = (Arc::new(Paths::default()), id());
        let _stream = paths.connect(id, Use::Stream, transport(), async { Ok(here) }).await.unwrap();
        let refused = paths.connect(id, Use::Files, transport(), async { bail!("正在测速") }).await;
        assert_eq!(refused.err().unwrap().to_string(), "正在测速");
        assert!(incoming.try_recv().is_err());
    }

    /// 对方是旧版本（没人应答）、线路已经断了、或已取消配对时走原来的流程。
    #[tokio::test]
    async fn falls_back_to_dialing() {
        let (there, here) = punched().await;
        let (paths, id) = (Arc::new(Paths::default()), id());
        let stream = paths.connect(id, Use::Stream, transport(), async { Ok(here) }).await.unwrap();
        let (_other, fresh) = punched().await;
        let addr = fresh.peer_addr();
        let files = paths.connect(id, Use::Files, transport(), async { Ok(fresh) }).await.unwrap();
        assert_eq!(files.peer_addr(), addr);

        paths.forget(id);
        assert!(paths.get(id).is_none());
        stream.close().await;
        files.close().await;
        drop(there);
    }

    #[tokio::test]
    async fn a_connection_without_the_path_secret_is_turned_away() {
        let (there, here) = punched().await;
        let mut incoming = host(&there, true);
        let path = Path { secret: [7; 32], ..Path::new(&here).unwrap() };
        assert!(path.open(Use::Files, transport()).await.is_err());
        assert!(incoming.try_recv().is_err());
        assert!(here.conn.close_reason().is_none());
    }

    #[tokio::test]
    async fn an_unused_path_is_released() {
        let (there, here) = punched().await;
        let (paths, id) = (Arc::new(Paths::default()), id());
        let stream = paths.connect(id, Use::Stream, transport(), async { Ok(here) }).await.unwrap();
        let addr = stream.endpoint.local_addr().unwrap();
        stream.close().await;
        drop(there);
        let freed = async {
            while !paths.lock().is_empty() || std::net::UdpSocket::bind(addr).is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        timeout(Duration::from_secs(5), freed).await.expect("套接字没有释放");
    }
}
