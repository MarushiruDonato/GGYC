//! One accept loop per device identity. Authentication can proceed concurrently,
//! while only the caller may allocate a punch or a media session.
use super::{ALPN_FILES, ALPN_PING, ALPN_STREAM, CLOSE_NOT_PAIRED, SIGNAL_TIMEOUT};
use crate::{Platform, Device, Event, Sink, Store, store::PeerAccess};
use anyhow::{Context, Result};
use iroh::{
    Endpoint, EndpointId, Watcher,
    endpoint::{ConnectOptions, ConnectingError, Connection, ConnectionError},
};
use std::time::Duration;
use tokio::{task::JoinSet, time::timeout};

pub const ALPN_PRESENCE: &[u8] = b"ggyc/ping/2";
/// 同 ping/2，给已配对设备的答复后面多带 `;系统类型`。两端按各自支持的协商，旧版照常用 ping/2。
pub const ALPN_PRESENCE_INFO: &[u8] = b"ggyc/ping/3";
/// 同 ping/3，系统类型后面还可以跟 `;功能` 若干个，目前只有 [`FEATURE_FILES`]。旧版要求系统类型
/// 后面没有别的内容，所以另开一版。
pub const ALPN_PRESENCE_FEATURES: &[u8] = b"ggyc/ping/4";
/// 能让已配对设备读写本机的文件。
const FEATURE_FILES: &str = "files";
const FILES_SUPPORTED: bool = cfg!(any(target_os = "windows", target_os = "macos"));
pub(super) const CLOSE_BUSY: &[u8] = b"busy";
pub(super) const CLOSE_TESTING: &[u8] = b"testing";
pub(super) const CLOSE_REVOKED: &[u8] = b"revoked";
const CLOSE_CONTROLLER: &[u8] = b"controller only";
const MAX_HANDSHAKES: usize = 8;
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Available,
    Busy,
    Testing,
    /// Can confirm a pairing but can never accept a stream.
    ControllerOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeResult {
    Responded(Availability),
    NotPaired,
    Revoked,
    Unsupported,
    NoReply,
    LocalUnavailable,
    Unknown,
}

/// 已配对设备在线检测时报告的情况。没联系上时都是空的。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PeerInfo {
    /// 对方的系统（旧版被控端不报告）
    pub platform: Option<Platform>,
    /// 支不支持传文件。旧版不会报告，联系上了就算不支持
    pub files: Option<bool>,
}

/// A live home relay is evidence about our own network only. A direct peer
/// may be reachable even when no relay is connected.
pub fn signaling_online(ep: &Endpoint) -> bool {
    !ep.is_closed() && ep.home_relay_status().get().iter().any(|s| s.is_connected())
}

/// The authenticated QUIC application close is the complete response. This
/// also understands old ping/1 hosts, which already sent "pong" after pairing.
pub async fn probe_presence(endpoint: &Endpoint, id: EndpointId) -> ProbeResult {
    probe_device(endpoint, id).await.0
}

/// 同 [`probe_presence`]，另外返回对方报告的情况。
pub async fn probe_device(endpoint: &Endpoint, id: EndpointId) -> (ProbeResult, PeerInfo) {
    let mut info = PeerInfo::default();
    let probe = async {
        let opts = ConnectOptions::new().with_additional_alpns(
            [ALPN_PRESENCE_INFO, ALPN_PRESENCE, ALPN_PING].map(<[u8]>::to_vec).to_vec(),
        );
        let Ok(connecting) = endpoint.connect_with_opts(id, ALPN_PRESENCE_FEATURES, opts).await else {
            return ProbeResult::NoReply;
        };
        let conn = match connecting.await {
            Ok(conn) => conn,
            // QUIC CRYPTO_ERROR + TLS alert no_application_protocol. Older
            // stream-only hosts cannot attest pairing or availability.
            Err(ConnectingError::ConnectionError {
                source: ConnectionError::ConnectionClosed(close),
                ..
            }) if u64::from(close.error_code) == NO_ALPN => return ProbeResult::Unsupported,
            Err(_) => return ProbeResult::NoReply,
        };
        let detailed = conn.alpn() != ALPN_PING;
        let has_info = matches!(conn.alpn(), ALPN_PRESENCE_INFO | ALPN_PRESENCE_FEATURES);
        let ConnectionError::ApplicationClosed(close) = conn.closed().await else {
            return ProbeResult::NoReply;
        };
        let mut reason = close.reason.as_ref();
        if has_info && let Some(at) = reason.iter().position(|b| *b == b';') {
            let mut parts = std::str::from_utf8(&reason[at + 1..]).unwrap_or_default().split(';');
            info.platform = parts.next().and_then(Platform::parse);
            info.files = Some(parts.any(|f| f == FEATURE_FILES));
            reason = &reason[..at];
        }
        match (close.error_code.into_inner(), reason) {
            (0, b"pong") => ProbeResult::Responded(Availability::Available),
            (1, CLOSE_NOT_PAIRED) => ProbeResult::NotPaired,
            (2, CLOSE_BUSY) => ProbeResult::Responded(Availability::Busy),
            (3, CLOSE_TESTING) => ProbeResult::Responded(Availability::Testing),
            (5, CLOSE_REVOKED) if detailed => ProbeResult::Revoked,
            (6, CLOSE_CONTROLLER) if detailed => ProbeResult::Responded(Availability::ControllerOnly),
            _ => ProbeResult::Unknown,
        }
    };
    let result = match timeout(PROBE_TIMEOUT, probe).await.unwrap_or(ProbeResult::NoReply) {
        ProbeResult::NoReply if !signaling_online(endpoint) => ProbeResult::LocalUnavailable,
        result => result,
    };
    // 旧版安卓不报告系统，但会这样答复的只有它。
    if result == ProbeResult::Responded(Availability::ControllerOnly) {
        info.platform = info.platform.or(Some(Platform::Android));
    }
    if matches!(result, ProbeResult::Responded(_)) {
        info.files.get_or_insert(false);
    }
    (result, info)
}

/// QUIC CRYPTO_ERROR 加 TLS 的 no_application_protocol：对方在线，但不认识这个协议。
const NO_ALPN: u64 = 0x100 + 120;

pub(super) async fn connect_signaling(endpoint: &Endpoint, id: EndpointId, alpn: &[u8]) -> Result<Connection> {
    const UNREACHABLE: &str = "联系不上对方，确认对方的主机程序正在运行";
    let connecting = endpoint.connect_with_opts(id, alpn, ConnectOptions::new()).await.context(UNREACHABLE)?;
    match connecting.await {
        Err(ConnectingError::ConnectionError { source: ConnectionError::ConnectionClosed(close), .. })
            if alpn == ALPN_FILES && u64::from(close.error_code) == NO_ALPN =>
        {
            anyhow::bail!("对方的 GG远程 版本太旧，不支持传文件，请更新后再试")
        }
        conn => conn.context(UNREACHABLE),
    }
}

/// 答复已配对设备。新协议带上本机系统和功能，旧协议的答复必须一字不差。
fn answer(conn: &Connection, code: u32, status: &[u8]) {
    let mut reason = status.to_vec();
    let features = conn.alpn() == ALPN_PRESENCE_FEATURES;
    if (features || conn.alpn() == ALPN_PRESENCE_INFO) && let Some(platform) = Platform::current() {
        reason.push(b';');
        reason.extend(platform.wire().as_bytes());
        if features && FILES_SUPPORTED {
            reason.push(b';');
            reason.extend(FEATURE_FILES.as_bytes());
        }
    }
    conn.close(code.into(), &reason);
}

pub struct Listener {
    pub(super) endpoint: Endpoint,
    store: Store,
    sink: Sink,
    handshakes: JoinSet<Option<Connection>>,
}

/// Authenticated, but has not started exchanging candidates yet.
pub struct StreamRequest {
    pub(super) conn: Connection,
    pub(super) device: Device,
    pub(super) store: Store,
    pub(super) sink: Sink,
    pub(super) endpoint: Endpoint,
}

impl StreamRequest {
    pub fn device_id(&self) -> EndpointId {
        self.device.id
    }

    /// 对方要传文件，不是看画面。
    pub fn is_files(&self) -> bool {
        self.conn.alpn() == ALPN_FILES
    }

    pub fn refuse(self, reason: &str) {
        self.conn.close(4u32.into(), reason.as_bytes());
    }
}

impl Listener {
    pub fn new(endpoint: Endpoint, store: Store, sink: Sink) -> Self {
        Self {
            endpoint,
            store,
            sink,
            handshakes: JoinSet::new(),
        }
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Cancellation safe: keep unfinished handshakes across select! iterations
    /// and between the idle, negotiating and streaming states.
    /// `availability` is asked per authenticated paired device.
    pub async fn next(&mut self, availability: impl Fn(EndpointId) -> Availability) -> Result<StreamRequest> {
        loop {
            let conn = tokio::select! {
                incoming = self.endpoint.accept() => {
                    let incoming = incoming.context("信令端点已关闭")?;
                    if self.handshakes.len() >= MAX_HANDSHAKES {
                        incoming.refuse();
                    } else {
                        self.handshakes.spawn(async move {
                            timeout(SIGNAL_TIMEOUT, incoming).await.ok()?.ok()
                        });
                    }
                    continue;
                }
                joined = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                    let Some(Ok(Some(conn))) = joined else { continue };
                    conn
                }
            };
            let device = match self.store.peer_access(conn.remote_id()) {
                Ok(PeerAccess::Paired(device)) => device,
                Ok(PeerAccess::Revoked) if matches!(conn.alpn(), ALPN_PRESENCE_FEATURES | ALPN_PRESENCE_INFO | ALPN_PRESENCE | ALPN_STREAM | ALPN_FILES) => {
                    // Report only the authenticated caller's own revocation.
                    // Legacy ping/1 keeps the previous generic rejection.
                    conn.close(5u32.into(), CLOSE_REVOKED);
                    continue;
                }
                Ok(PeerAccess::Unknown | PeerAccess::Revoked) => {
                    (self.sink)(Event::Unpaired {
                        id: conn.remote_id().to_string(),
                    });
                    conn.close(1u32.into(), CLOSE_NOT_PAIRED);
                    continue;
                }
                Err(err) => {
                    diag::warn!("tunnel: cannot check paired devices: {err:#}");
                    conn.close(4u32.into(), b"unavailable");
                    continue;
                }
            };
            match (conn.alpn(), availability(device.id)) {
                (_, Availability::ControllerOnly) => answer(&conn, 6, CLOSE_CONTROLLER),
                (ALPN_PING | ALPN_PRESENCE | ALPN_PRESENCE_INFO | ALPN_PRESENCE_FEATURES | ALPN_STREAM, Availability::Busy) => {
                    answer(&conn, 2, CLOSE_BUSY);
                }
                (
                    ALPN_PING | ALPN_PRESENCE | ALPN_PRESENCE_INFO | ALPN_PRESENCE_FEATURES | ALPN_STREAM | ALPN_FILES,
                    Availability::Testing,
                ) => {
                    answer(&conn, 3, CLOSE_TESTING);
                }
                (ALPN_PING | ALPN_PRESENCE | ALPN_PRESENCE_INFO | ALPN_PRESENCE_FEATURES, _) => answer(&conn, 0, b"pong"),
                // 传文件不占控制名额，忙的时候也接
                (ALPN_STREAM | ALPN_FILES, _) => {
                    return Ok(StreamRequest {
                        conn,
                        device,
                        store: self.store.clone(),
                        sink: self.sink.clone(),
                        endpoint: self.endpoint.clone(),
                    });
                }
                _ => conn.close(4u32.into(), b"not streaming"),
            }
        }
    }
}
