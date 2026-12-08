//! 配对：一台设备显示配对码，另一台输入。成功后双方把对方加入设备列表。
//!
//! 配对码是 `<设备ID>:<一次性口令>`。输入方按设备 ID 连接（TLS 保证连到的确实是
//! 这台设备），再出示口令证明自己拿到了配对码。

use anyhow::{Context, Result, bail};
use iroh::{Endpoint, EndpointId, SecretKey, endpoint::Connection};
use serde::{Deserialize, Serialize};

use crate::{
    events::{Event, Sink},
    net::{self, ALPN_PAIR},
    store::{Store, to_hex},
};

/// 口令输错这么多次后停止配对。
pub(crate) const MAX_ATTEMPTS: usize = 5;

#[derive(Serialize, Deserialize)]
struct PairRequest {
    secret: String,
    name: String,
}

#[derive(Serialize, Deserialize)]
struct PairReply {
    ok: bool,
    name: String,
}

/// 生成配对码（通过 [`Event::PairCode`] 报告）并等待对方连接。
/// 返回保存到设备列表里的对方名字。
pub async fn listen(store: &Store, my_name: &str, sink: &Sink) -> Result<String> {
    let endpoint = net::bind(store.secret_key()?, &[ALPN_PAIR]).await?;
    let saved = listen_with(&endpoint, store, my_name, sink).await;
    endpoint.close().await;
    saved
}

/// 同 [`listen`]，使用已有的端点（端点必须注册了 [`ALPN_PAIR`]）。
///
/// 同一个设备密钥同时只能有一个端点在线，所以常驻程序应当让配对、主机、连接共用一个端点；
/// 这期间不能有别的地方也在 `accept` 这个端点。
pub async fn listen_with(endpoint: &Endpoint, store: &Store, my_name: &str, sink: &Sink) -> Result<String> {
    if !net::wait_online(endpoint).await {
        sink(Event::SignalingOffline);
    }

    let secret = new_secret();
    sink(Event::PairCode { code: format!("{}:{}", endpoint.id(), secret) });

    let mut failures = 0;
    while failures < MAX_ATTEMPTS {
        let Some(incoming) = endpoint.accept().await else {
            bail!("网络端点已关闭");
        };
        let conn = match incoming.await {
            Ok(conn) => conn,
            Err(_) => continue,
        };
        // 共用端点时可能收到串流或在线探测的连接，这时不在配对，直接拒掉
        if conn.alpn() != ALPN_PAIR {
            conn.close(1u32.into(), b"pairing");
            continue;
        }
        match answer(store, &conn, &secret, my_name).await {
            Ok(Some(saved)) => {
                conn.closed().await;
                return Ok(saved);
            }
            Ok(None) => {
                failures += 1;
                sink(Event::PairRejected { failures, max: MAX_ATTEMPTS });
                conn.closed().await;
            }
            Err(err) => sink(Event::PairError { error: format!("{err:#}") }),
        }
    }
    bail!("口令错误次数过多，已停止配对，请重新生成配对码")
}

/// 生成一次性口令。借用密钥生成器取 5 字节随机数。
pub(crate) fn new_secret() -> String {
    to_hex(&SecretKey::generate().to_bytes()[..5])
}

/// 处理一次配对请求。口令正确时保存对方并返回保存的名字。
pub(crate) async fn answer(
    store: &Store,
    conn: &Connection,
    secret: &str,
    my_name: &str,
) -> Result<Option<String>> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let req: PairRequest = net::read_frame(&mut recv).await?;
    let ok = req.secret == secret;
    let saved = if ok {
        Some(store.add_device(&req.name, conn.remote_id())?)
    } else {
        None
    };
    let reply = PairReply { ok, name: my_name.to_string() };
    net::write_frame(&mut send, &reply).await?;
    send.finish()?;
    Ok(saved)
}

/// 用对方显示的配对码发起配对。返回保存到设备列表里的对方名字。
pub async fn join(store: &Store, code: &str, my_name: &str) -> Result<String> {
    let endpoint = net::bind(store.secret_key()?, &[]).await?;
    let saved = join_with(&endpoint, store, code, my_name).await;
    endpoint.close().await;
    saved
}

/// 同 [`join`]，使用已有的端点。
pub async fn join_with(
    endpoint: &Endpoint,
    store: &Store,
    code: &str,
    my_name: &str,
) -> Result<String> {
    let (id, secret) = code.trim().split_once(':').context("配对码格式不对")?;
    let id: EndpointId = id.parse().ok().context("配对码里的设备 ID 无效")?;

    if id == endpoint.id() {
        bail!("这是本机自己的配对码");
    }
    let conn = endpoint
        .connect(id, ALPN_PAIR)
        .await
        .context("连接不上对方，确认对方正在等待配对")?;
    let (mut send, mut recv) = conn.open_bi().await?;
    let req = PairRequest { secret: secret.to_string(), name: my_name.to_string() };
    net::write_frame(&mut send, &req).await?;
    send.finish()?;
    let reply: PairReply = net::read_frame(&mut recv).await?;
    conn.close(0u32.into(), b"done");

    if !reply.ok {
        bail!("对方拒绝了配对：口令不对");
    }
    store.add_device(&reply.name, id)
}
