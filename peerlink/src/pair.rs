//! 配对：一台设备显示配对码，另一台输入。成功后双方把对方加入设备列表。
//!
//! 配对码是 8 个字符的短码（见 [`crate::code`]）。显示方用短码推出的临时身份上线等待；
//! 输入方推出同一个临时身份去连，出示同样由短码推出的口令，双方在这条连接里交换真正的设备 ID
//! 和名字。输入方用自己的设备端点去连，所以显示方从 TLS 拿到的就是输入方真正的设备 ID；
//! 显示方的设备 ID 由它在回复里告诉输入方（只有知道短码的人才能冒充那个临时身份）。
//!
//! [`crate::Node`]（文件传输）还在用旧的长配对码 `<设备ID>:<口令>`，见 [`join_direct`]。

use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::{Endpoint, EndpointId, SecretKey, endpoint::Connection};
use serde::{Deserialize, Serialize};

use crate::{
    code::{CodeKind, ShortCode},
    events::{Event, Sink},
    net::{self, ALPN_PAIR},
    store::{Store, to_hex},
};

/// 口令输错这么多次后停止配对。
pub(crate) const MAX_ATTEMPTS: usize = 5;

/// 一个配对码的有效期，过期后自动换一个新的。
pub const PAIR_CODE_TTL: Duration = Duration::from_secs(10 * 60);

/// 输入方找对方的时限（含经信令服务器查到临时身份和握手）。
const FIND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
struct PairRequest {
    secret: String,
    name: String,
}

#[derive(Serialize, Deserialize)]
struct PairReply {
    ok: bool,
    name: String,
    /// 显示方真正的设备 ID。用短码配对时必有；旧的长配对码里本来就带着 ID，不需要。
    #[serde(default)]
    id: Option<String>,
}

/// 生成配对码（通过 [`Event::PairCode`] 报告）并等待对方输入，过期就换一个新的继续等。
/// 返回保存到设备列表里的对方名字。
///
/// 用的是由配对码推出的临时身份，不占用本机设备 ID，可以和主机同时运行。
pub async fn listen(store: &Store, my_name: &str, sink: &Sink) -> Result<String> {
    let my_id = store.secret_key()?.public();
    loop {
        let code = ShortCode::generate();
        let endpoint = net::bind(code.secret_key(CodeKind::Pair), &[ALPN_PAIR]).await?;
        if !net::wait_online(&endpoint).await {
            sink(Event::SignalingOffline);
        }
        sink(Event::PairCode { code: code.display(), expires_in_secs: PAIR_CODE_TTL.as_secs() });
        diag::log!("pair: pairing code generated, temp id {}", endpoint.id());

        let outcome = tokio::time::timeout(PAIR_CODE_TTL, serve_code(&endpoint, store, &code, my_id, my_name, sink)).await;
        endpoint.close().await;
        match outcome {
            Ok(result) => return result,
            Err(_) => diag::log!("pair: pairing code expired, generating a new one"),
        }
    }
}

async fn serve_code(
    endpoint: &Endpoint,
    store: &Store,
    code: &ShortCode,
    my_id: EndpointId,
    my_name: &str,
    sink: &Sink,
) -> Result<String> {
    let token = code.token(CodeKind::Pair);
    let mut failures = 0;
    while failures < MAX_ATTEMPTS {
        let Some(incoming) = endpoint.accept().await else {
            bail!("网络端点已关闭");
        };
        let conn = match incoming.await {
            Ok(conn) => conn,
            Err(_) => continue,
        };
        if conn.alpn() != ALPN_PAIR {
            conn.close(1u32.into(), b"pairing only");
            continue;
        }
        match answer(store, &conn, &token, my_name, Some(my_id)).await {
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

/// 生成一次性口令（旧的长配对码用）。借用密钥生成器取 5 字节随机数。
pub(crate) fn new_secret() -> String {
    to_hex(&SecretKey::generate().to_bytes()[..5])
}

/// 处理一次配对请求。口令正确时保存对方并返回保存的名字。
///
/// `my_id` 是要告诉对方的本机设备 ID（短码配对时对方不知道它）。
pub(crate) async fn answer(
    store: &Store,
    conn: &Connection,
    secret: &str,
    my_name: &str,
    my_id: Option<EndpointId>,
) -> Result<Option<String>> {
    let (mut send, mut recv) = conn.accept_bi().await?;
    let req: PairRequest = net::read_frame(&mut recv).await?;
    // 自己输入自己的配对码时不保存，回复里的 ID 让对方认出来
    let ok = req.secret == secret && Some(conn.remote_id()) != my_id;
    let saved = if ok {
        Some(store.add_device(&req.name, conn.remote_id())?)
    } else {
        None
    };
    let reply = PairReply { ok, name: my_name.to_string(), id: my_id.map(|id| id.to_string()) };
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

/// 同 [`join`]，使用已有的端点（必须是本机设备密钥的端点，对方按它记住本机）。
pub async fn join_with(endpoint: &Endpoint, store: &Store, code: &str, my_name: &str) -> Result<String> {
    let code = ShortCode::parse(code)?;
    let target = code.endpoint_id(CodeKind::Pair);
    diag::log!("pair: looking up peer by pairing code (temp id {target})");
    let conn = tokio::time::timeout(FIND_TIMEOUT, endpoint.connect(target, ALPN_PAIR))
        .await
        .ok()
        .context("找不到这个配对码对应的设备：确认码没输错，对方的“添加设备”窗口还开着，并且能上网")?
        .context("找不到这个配对码对应的设备：确认码没输错，对方的“添加设备”窗口还开着")?;
    let (mut send, mut recv) = conn.open_bi().await?;
    let req = PairRequest { secret: code.token(CodeKind::Pair), name: my_name.to_string() };
    net::write_frame(&mut send, &req).await?;
    send.finish()?;
    let reply: PairReply = net::read_frame(&mut recv).await?;
    conn.close(0u32.into(), b"done");

    let id: EndpointId = reply
        .id
        .context("对方的版本太旧，请两台机器都换成新版本")?
        .parse()
        .ok()
        .context("对方回复的设备 ID 无效")?;
    if id == endpoint.id() {
        bail!("这是本机自己的配对码，请在另一台机器上输入");
    }
    if !reply.ok {
        bail!("对方拒绝了配对：口令不对");
    }
    store.add_device(&reply.name, id)
}

/// 用旧的长配对码 `<设备ID>:<口令>` 配对（[`crate::Node`] 用）：直接连对方的设备端点。
pub(crate) async fn join_direct(endpoint: &Endpoint, store: &Store, code: &str, my_name: &str) -> Result<String> {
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
