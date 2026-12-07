//! 串流隧道：按设备身份找到已配对的对方，打洞建立一条直连的 QUIC 通道。
//!
//! 和文件传输一样，iroh 连接只做信令（按设备 ID 找人、用设备密钥互相认证、交换打洞用的
//! 候选地址，可能经过中继）；串流数据全部走 [`crate::punch`] 打通的直连通道，绝不经过中继。
//! 打洞失败就报错并给出诊断信息，不降级到中继转发。
//!
//! 认证链：iroh 连接由双方的设备密钥端到端认证 → 主机只接受设备列表里的设备 →
//! 直连通道的证书指纹和一次性口令都是经这条已认证的信令交换的。

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result, bail};
pub use iroh::Endpoint;

use crate::{
    events::{Event, Sink},
    net,
    punch::{self, PunchReport, Tunnel},
    store::{Device, Store},
};

pub const ALPN_STREAM: &[u8] = b"ggyc/stream/1";

/// 经信令联系对方的时限（含找到对方和握手）。
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(20);
const CLOSE_NOT_PAIRED: &[u8] = b"not paired";
const CLOSE_FAILED_PREFIX: &str = "failed: ";

/// 主机端的信令端点：在线等待已配对设备来建立串流隧道。
///
/// 同一个设备密钥同时只能有一个端点在线，所以主机运行期间不能同时执行配对命令。
pub async fn bind_host(store: &Store) -> Result<Endpoint> {
    net::bind(store.secret_key()?, &[ALPN_STREAM]).await
}

/// 控制端的信令端点：只发起连接，不接受连接。
pub async fn bind_client(store: &Store) -> Result<Endpoint> {
    net::bind(store.secret_key()?, &[]).await
}

/// 等下一台已配对的设备连进来并打通直连通道。
///
/// 未配对的设备被拒绝（报告 [`Event::Unpaired`]），单次打洞失败报告 [`Event::TunnelFailed`]，
/// 两种情况都继续等下一次。只有端点关闭时才返回错误。
pub async fn accept(
    endpoint: &Endpoint,
    store: &Store,
    transport: Arc<quinn::TransportConfig>,
    sink: &Sink,
) -> Result<(Device, Tunnel, PunchReport)> {
    loop {
        let incoming = endpoint.accept().await.context("信令端点已关闭")?;
        let Ok(conn) = incoming.await else { continue };
        let device = match store.find_by_id(conn.remote_id()) {
            Ok(Some(device)) => device,
            _ => {
                sink(Event::Unpaired { id: conn.remote_id().to_string() });
                conn.close(1u32.into(), CLOSE_NOT_PAIRED);
                continue;
            }
        };
        sink(Event::Punching);

        let local_ips = net::lan_ips(endpoint);
        let established = async {
            let (mut tx, mut rx) = conn.accept_bi().await.context("对方没有发起打洞协商")?;
            punch::establish_with(&mut tx, &mut rx, false, &local_ips, transport.clone()).await
        }
        .await;
        match established {
            Ok((tunnel, report)) => {
                sink(Event::Connected { device: device.name.clone(), addr: tunnel.peer_addr() });
                return Ok((device, tunnel, report));
            }
            Err(err) => {
                // 把本端看到的失败原因告诉对方，再继续等下一次
                let brief = format!("{CLOSE_FAILED_PREFIX}{:#}", err.root_cause());
                let reason: String = brief.chars().take(200).collect();
                conn.close(2u32.into(), reason.as_bytes());
                sink(Event::TunnelFailed { device: device.name, error: format!("{err:#}") });
            }
        }
    }
}

/// 连接一台已配对的设备（按名字或设备 ID 前缀查找），打通直连通道。
///
/// 失败时错误里带打洞诊断信息，可以用 `err.downcast_ref::<PunchReport>()` 取出。
pub async fn connect(
    endpoint: &Endpoint,
    store: &Store,
    device: &str,
    transport: Arc<quinn::TransportConfig>,
    sink: &Sink,
) -> Result<(Device, Tunnel, PunchReport)> {
    let device = store.find(device)?;
    sink(Event::Connecting { device: device.name.clone() });

    let conn = tokio::time::timeout(SIGNAL_TIMEOUT, endpoint.connect(device.id, ALPN_STREAM))
        .await
        .ok()
        .context("联系不上对方：信令超时，确认对方的主机程序正在运行并且能上网")?
        .context("联系不上对方，确认对方的主机程序正在运行")?;
    sink(Event::Punching);

    let local_ips = net::lan_ips(endpoint);
    let established = async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        punch::establish_with(&mut tx, &mut rx, true, &local_ips, transport).await
    }
    .await;
    match established {
        Ok((tunnel, report)) => {
            sink(Event::Connected { device: device.name.clone(), addr: tunnel.peer_addr() });
            conn.close(0u32.into(), b"done");
            Ok((device, tunnel, report))
        }
        Err(err) => {
            // 对方主动断开时，优先给出它的理由，而不是本端看到的读写错误
            let closed = tokio::time::timeout(Duration::from_millis(300), conn.closed()).await;
            if let Ok(iroh::endpoint::ConnectionError::ApplicationClosed(close)) = closed {
                let reason = String::from_utf8_lossy(&close.reason).to_string();
                if reason.as_bytes() == CLOSE_NOT_PAIRED {
                    bail!("对方的设备列表里没有本机，请重新配对");
                }
                if let Some(theirs) = reason.strip_prefix(CLOSE_FAILED_PREFIX) {
                    return Err(err.context(format!("对方报告：{theirs}")));
                }
            }
            Err(err)
        }
    }
}
