//! 长期运行的节点：一个端点同时负责接收文件、配对和发送，供图形界面使用。
//!
//! 命令行的每条命令各建一个端点、用完就关；界面程序要一直在线，而同一个设备密钥
//! 同时只能有一个端点在线（否则信令服务器不知道该把消息交给谁），所以所有功能
//! 共用这一个端点。

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::Result;
use iroh::{Endpoint, endpoint::Connection};

use crate::{
    doctor,
    events::{Event, Sink},
    net::{self, ALPN_PAIR, ALPN_XFER},
    pair,
    store::Store,
    transfer,
};

pub struct Node {
    inner: Arc<Inner>,
    accept: tokio::task::JoinHandle<()>,
}

struct Inner {
    store: Store,
    endpoint: Endpoint,
    /// 本机在对方设备列表里显示的名字。
    name: String,
    sink: Sink,
    receive_dir: Mutex<PathBuf>,
    /// 正在等待对方输入配对码时为 `Some`。
    pairing: Mutex<Option<Pairing>>,
    slots: transfer::Slots,
}

struct Pairing {
    secret: String,
    failures: usize,
}

impl Node {
    /// 启动节点并开始接收已配对设备发来的文件，保存到 `receive_dir`。
    /// 接收和配对过程中的事件报告给 `sink`。
    pub async fn start(store: Store, name: &str, receive_dir: &Path, sink: Sink) -> Result<Self> {
        let endpoint = net::bind(store.secret_key()?, &[ALPN_PAIR, ALPN_XFER]).await?;
        let inner = Arc::new(Inner {
            store,
            endpoint,
            name: name.to_string(),
            sink,
            receive_dir: Mutex::new(receive_dir.to_path_buf()),
            pairing: Mutex::new(None),
            slots: Default::default(),
        });

        let accept = tokio::spawn({
            let inner = inner.clone();
            async move {
                while let Some(incoming) = inner.endpoint.accept().await {
                    let inner = inner.clone();
                    tokio::spawn(async move {
                        if let Ok(conn) = incoming.await {
                            inner.handle(conn).await;
                        }
                    });
                }
            }
        });
        // 上线需要几秒，不让调用方等。
        tokio::spawn({
            let inner = inner.clone();
            async move {
                if net::wait_online(&inner.endpoint).await {
                    let dir = inner.receive_dir.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    (inner.sink)(Event::Listening { id: inner.endpoint.id().to_string(), dir });
                } else {
                    (inner.sink)(Event::SignalingOffline);
                }
            }
        });
        Ok(Self { inner, accept })
    }

    pub fn id(&self) -> String {
        self.inner.endpoint.id().to_string()
    }

    /// 修改接收目录，对之后收到的文件生效。
    pub fn set_receive_dir(&self, dir: &Path) {
        *self.inner.receive_dir.lock().unwrap_or_else(|e| e.into_inner()) = dir.to_path_buf();
    }

    /// 开始等待配对，返回要给对方输入的配对码。再次调用会换一个新的配对码。
    /// 对方配对成功时报告 [`Event::Paired`]，之后配对码失效。
    pub fn start_pairing(&self) -> String {
        let secret = pair::new_secret();
        let code = format!("{}:{}", self.inner.endpoint.id(), secret);
        *self.inner.pairing.lock().unwrap_or_else(|e| e.into_inner()) = Some(Pairing { secret, failures: 0 });
        code
    }

    /// 让当前的配对码失效。
    pub fn stop_pairing(&self) {
        *self.inner.pairing.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 用对方显示的配对码发起配对，返回保存到设备列表里的对方名字。
    pub async fn join(&self, code: &str) -> Result<String> {
        pair::join_direct(&self.inner.endpoint, &self.inner.store, code, &self.inner.name).await
    }

    /// 向已配对的设备发送文件或文件夹。这次发送的事件报告给 `sink`。
    pub async fn send(&self, device: &str, paths: &[PathBuf], sink: &Sink) -> Result<()> {
        transfer::send_with(&self.inner.endpoint, &self.inner.store, device, paths, sink).await
    }

    pub async fn doctor(&self) -> doctor::Report {
        doctor::run_with(&self.inner.endpoint).await
    }

    pub async fn shutdown(&self) {
        self.accept.abort();
        self.inner.endpoint.close().await;
    }
}

impl Inner {
    async fn handle(&self, conn: Connection) {
        if conn.alpn() == ALPN_PAIR {
            self.handle_pair(conn).await;
        } else {
            let dir = self.receive_dir.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Err(err) = tokio::fs::create_dir_all(&dir).await {
                (self.sink)(Event::ReceiveFailed {
                    device: "?".into(),
                    error: format!("无法创建接收目录 {}：{err}", dir.display()),
                });
                conn.close(2u32.into(), b"failed");
                return;
            }
            let local_ips = net::lan_ips(&self.endpoint);
            transfer::serve(conn, &self.store, &dir, &self.slots, &local_ips, &self.sink).await;
        }
    }

    async fn handle_pair(&self, conn: Connection) {
        let secret = self.pairing.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|p| p.secret.clone());
        let Some(secret) = secret else {
            conn.close(1u32.into(), b"not pairing");
            return;
        };
        match pair::answer(&self.store, &conn, &secret, &self.name, None).await {
            Ok(Some(device)) => {
                *self.pairing.lock().unwrap_or_else(|e| e.into_inner()) = None;
                (self.sink)(Event::Paired { device });
            }
            Ok(None) => {
                let mut pairing = self.pairing.lock().unwrap_or_else(|e| e.into_inner());
                // 期间配对码可能已经换过或取消了。
                if let Some(current) = pairing.as_mut().filter(|p| p.secret == secret) {
                    current.failures += 1;
                    let failures = current.failures;
                    if failures >= pair::MAX_ATTEMPTS {
                        *pairing = None;
                    }
                    drop(pairing);
                    (self.sink)(Event::PairRejected { failures, max: pair::MAX_ATTEMPTS });
                }
            }
            Err(err) => (self.sink)(Event::PairError { error: format!("{err:#}") }),
        }
        // 等对方读完回复后自己断开。
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), conn.closed()).await;
    }
}
