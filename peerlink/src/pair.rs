//! 配对：一台设备显示配对码，另一台输入。成功后双方把对方加入设备列表。
//!
//! 配对码是 8 个字符的短码（见 [`crate::code`]）。显示方用短码推出的临时身份上线等待；
//! 输入方推出同一个临时身份去连，出示同样由短码推出的口令，双方在这条连接里交换真正的设备 ID
//! 和名字。输入方用自己的设备端点去连，所以显示方从 TLS 拿到的就是输入方真正的设备 ID；
//! 显示方的设备 ID 由它在回复里告诉输入方（只有知道短码的人才能冒充那个临时身份）。
//!
//! 装了系统服务的 Windows 机器有两个身份（见 [`crate::Device`]）：配对时双方都用主控身份
//! （用户数据目录里的密钥）出面，另外把被控身份（`host_id`）告诉对方。没装服务时被控身份
//! 就是主控身份，传 `None`。旧版本不认识新字段，对它来说两个身份就是同一个。

use std::time::Duration;

use anyhow::{Context, Result, bail};
use iroh::{Endpoint, EndpointId, endpoint::Connection};
use serde::{Deserialize, Serialize};

use crate::{
    Platform,
    code::{CodeKind, ShortCode},
    events::{Event, Sink},
    net::{self, ALPN_PAIR},
    store::Store,
};

/// 口令输错这么多次后停止配对。
const MAX_ATTEMPTS: usize = 5;

/// 一个配对码的有效期，过期后自动换一个新的。
pub const PAIR_CODE_TTL: Duration = Duration::from_secs(10 * 60);

/// 输入方找对方的时限（含经信令服务器查到临时身份和握手）。
const FIND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
struct PairRequest {
    secret: String,
    name: String,
    /// 输入方的被控身份；和它连过来用的身份（主控身份）相同时不填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    host_id: Option<String>,
    /// 输入方的系统；旧版本不带
    #[serde(default, deserialize_with = "Platform::lenient", skip_serializing_if = "Option::is_none")]
    platform: Option<Platform>,
}

#[derive(Serialize, Deserialize)]
struct PairReply {
    ok: bool,
    name: String,
    /// 显示方的被控身份（输入方以后连它）。
    #[serde(default)]
    id: Option<String>,
    /// 显示方的主控身份（它以后连输入方时用的）；和 `id` 相同时不填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    controller_id: Option<String>,
    /// 显示方的系统；旧版本不带
    #[serde(default, deserialize_with = "Platform::lenient", skip_serializing_if = "Option::is_none")]
    platform: Option<Platform>,
}

/// 保存配对结果。系统类型只用于显示，记不下来不影响配对。
fn save_peer(
    store: &Store, name: &str, id: EndpointId, controller: Option<EndpointId>, my_host: Option<EndpointId>,
    platform: Option<Platform>,
) -> Result<String> {
    let saved = store.add_paired(name, id, controller, my_host)?;
    if let Some(platform) = platform
        && let Err(err) = store.set_platform(id, platform)
    {
        diag::warn!("pair: saving peer platform failed: {err:#}");
    }
    Ok(saved)
}

/// 本机在配对里出示的身份。
#[derive(Clone, Copy)]
struct Me {
    /// 主控身份：用户数据目录里的密钥
    controller: EndpointId,
    /// 被控身份：对方以后连这个
    host: EndpointId,
}

fn parse_id(s: Option<&str>) -> Option<EndpointId> {
    s.and_then(|s| s.parse().ok())
}

/// 生成配对码（通过 [`Event::PairCode`] 报告）并等待对方输入，过期就换一个新的继续等。
/// 返回保存到设备列表里的对方名字。
///
/// 用的是由配对码推出的临时身份，不占用本机设备 ID，可以和主机同时运行。
/// `host_id` 是本机的被控身份，和 `store` 里的密钥相同时传 `None`。
pub async fn listen(store: &Store, host_id: Option<EndpointId>, my_name: &str, sink: &Sink) -> Result<String> {
    let controller = store.secret_key()?.public();
    let me = Me { controller, host: host_id.unwrap_or(controller) };
    loop {
        let code = ShortCode::generate();
        let endpoint = net::bind(code.secret_key(CodeKind::Pair), &[ALPN_PAIR]).await?;
        let online = net::wait_online(&endpoint).await;
        // 先报配对码再报信令离线：界面收到配对码才进入“等待”状态，之前来的提示没地方显示
        sink(Event::PairCode { code: code.display(), expires_in_secs: PAIR_CODE_TTL.as_secs() });
        if !online {
            sink(Event::SignalingOffline);
        }
        diag::log!("pair: pairing code generated, temp id {}", endpoint.id());

        let outcome = tokio::time::timeout(PAIR_CODE_TTL, serve_code(&endpoint, store, &code, me, my_name, sink)).await;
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
    me: Me,
    my_name: &str,
    sink: &Sink,
) -> Result<String> {
    let token = code.token(CodeKind::Pair);
    let mut failures = 0;
    while failures < MAX_ATTEMPTS {
        let Some(incoming) = endpoint.accept().await else {
            bail!("网络端点已关闭");
        };
        let conn = match tokio::time::timeout(FIND_TIMEOUT, incoming).await {
            Ok(Ok(conn)) => conn,
            _ => continue,
        };
        if conn.alpn() != ALPN_PAIR {
            conn.close(1u32.into(), b"pairing only");
            continue;
        }
        match answer(store, &conn, &token, my_name, me).await {
            Ok(Some(saved)) => {
                let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
                return Ok(saved);
            }
            Ok(None) => {
                failures += 1;
                sink(Event::PairRejected { failures, max: MAX_ATTEMPTS });
                let _ = tokio::time::timeout(Duration::from_secs(3), conn.closed()).await;
            }
            Err(err) => sink(Event::PairError { error: format!("{err:#}") }),
        }
    }
    bail!("口令错误次数过多，已停止配对，请重新生成配对码")
}

/// 处理一次配对请求。口令正确时保存对方并返回保存的名字。
///
/// `me` 是要告诉对方的本机身份（对方不知道它）。
async fn answer(
    store: &Store,
    conn: &Connection,
    secret: &str,
    my_name: &str,
    me: Me,
) -> Result<Option<String>> {
    let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await.context("配对握手超时")??;
    let req: PairRequest = tokio::time::timeout(Duration::from_secs(10), net::read_frame(&mut recv)).await.context("配对握手超时")??;
    let remote = conn.remote_id();
    // 自己输入自己的配对码时不保存，回复里的 ID 让对方认出来
    let ok = req.secret == secret && remote != me.controller;
    let saved = if ok {
        let peer_host = parse_id(req.host_id.as_deref()).unwrap_or(remote);
        Some(save_peer(store, &req.name, peer_host, Some(remote), Some(me.host), req.platform)?)
    } else {
        None
    };
    let reply = PairReply {
        ok,
        name: crate::store::clean_label(my_name, 72),
        id: Some(me.host.to_string()),
        controller_id: (me.controller != me.host).then(|| me.controller.to_string()),
        platform: Platform::current(),
    };
    tokio::time::timeout(Duration::from_secs(10), net::write_frame(&mut send, &reply)).await.context("配对握手超时")??;
    send.finish()?;
    Ok(saved)
}

/// 用对方显示的配对码发起配对。返回保存到设备列表里的对方名字。
/// `host_id` 是本机的被控身份，和 `store` 里的密钥相同时传 `None`。
pub async fn join(store: &Store, host_id: Option<EndpointId>, code: &str, my_name: &str) -> Result<String> {
    let endpoint = net::bind(store.secret_key()?, &[]).await?;
    let saved = join_with(&endpoint, store, host_id, code, my_name).await;
    endpoint.close().await;
    saved
}

/// 同 [`join`]，使用已有的端点（必须是本机主控身份的端点，对方按它认出本机连过去的连接）。
pub async fn join_with(
    endpoint: &Endpoint,
    store: &Store,
    host_id: Option<EndpointId>,
    code: &str,
    my_name: &str,
) -> Result<String> {
    let code = ShortCode::parse(code)?;
    let target = code.endpoint_id(CodeKind::Pair);
    diag::log!("pair: looking up peer by pairing code (temp id {target})");
    let conn = tokio::time::timeout(FIND_TIMEOUT, endpoint.connect(target, ALPN_PAIR))
        .await
        .ok()
        .context("找不到这个配对码对应的设备：确认码没输错，对方的“添加设备”窗口还开着，并且能上网")?
        .context("找不到这个配对码对应的设备：确认码没输错，对方的“添加设备”窗口还开着")?;
    let (mut send, mut recv) = tokio::time::timeout(Duration::from_secs(10), conn.open_bi()).await.context("配对握手超时")??;
    let req = PairRequest {
        secret: code.token(CodeKind::Pair),
        name: crate::store::clean_label(my_name, 72),
        host_id: host_id.filter(|h| *h != endpoint.id()).map(|h| h.to_string()),
        platform: Platform::current(),
    };
    tokio::time::timeout(Duration::from_secs(10), net::write_frame(&mut send, &req)).await.context("配对握手超时")??;
    send.finish()?;
    let reply: PairReply = tokio::time::timeout(Duration::from_secs(10), net::read_frame(&mut recv)).await.context("配对握手超时")??;
    conn.close(0u32.into(), b"done");

    let id: EndpointId = reply
        .id
        .context("对方的版本太旧，请两台机器都换成新版本")?
        .parse()
        .ok()
        .context("对方回复的设备 ID 无效")?;
    if id == endpoint.id() || Some(id) == host_id {
        bail!("这是本机自己的配对码，请在另一台机器上输入");
    }
    if !reply.ok {
        bail!("对方拒绝了配对：口令不对");
    }
    let my_host = host_id.unwrap_or(endpoint.id());
    save_peer(store, &reply.name, id, parse_id(reply.controller_id.as_deref()), Some(my_host), reply.platform)
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{EndpointAddr, SecretKey, address_lookup::memory::MemoryLookup, endpoint::presets};

    /// 只走回环的端点，不经信令服务器。
    async fn local(lookup: &MemoryLookup, alpns: &[&[u8]]) -> Endpoint {
        let ep = Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")
            .unwrap()
            .address_lookup(lookup.clone())
            .alpns(alpns.iter().map(|a| a.to_vec()).collect())
            .bind()
            .await
            .unwrap();
        lookup.add_endpoint_info(EndpointAddr::new(ep.id()).with_ip_addr(ep.bound_sockets()[0]));
        ep
    }

    /// 带着错误口令请求一次配对，返回对方是否接受。
    async fn ask(client: &Endpoint, host: EndpointId) -> bool {
        let conn = client.connect(host, ALPN_PAIR).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let req = PairRequest { secret: "wrong".into(), name: "stranger".into(), host_id: None, platform: None };
        net::write_frame(&mut send, &req).await.unwrap();
        send.finish().unwrap();
        let reply: PairReply = net::read_frame(&mut recv).await.unwrap();
        conn.close(0u32.into(), b"done");
        reply.ok
    }

    #[tokio::test]
    async fn wrong_tokens_are_refused_and_stop_the_code() {
        let dir = std::env::temp_dir().join(format!("peerlink-pair-{}-wrong", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::at(dir.clone()).unwrap();
        let lookup = MemoryLookup::new();
        let host = local(&lookup, &[ALPN_PAIR]).await;
        let client = local(&lookup, &[]).await;
        let code = ShortCode::generate();
        let me_id = SecretKey::generate().public();
        let me = Me { controller: me_id, host: me_id };
        let sink: Sink = std::sync::Arc::new(|_| {});
        let guesses = async {
            for _ in 0..MAX_ATTEMPTS {
                assert!(!ask(&client, host.id()).await);
            }
        };
        let serving = serve_code(&host, &store, &code, me, "host", &sink);
        let (served, ()) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(serving, guesses) })
            .await
            .unwrap();
        assert!(served.unwrap_err().to_string().contains("次数过多"));
        assert!(store.devices().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
