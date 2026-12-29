//! One owner of the shared signaling accept queue, including during a LAN
//! session. Keep binding, handshakes and punching alive across unrelated wakes.
use super::{Accepted, BoxFuture, FileHost, RETRY_AFTER, Slots, open_control, poll_slot};
use anyhow::Result;
use peerlink::{
    Device, EndpointId, Sink, Store,
    path::{self, Use},
    punch::Tunnel,
    tunnel::{Endpoint, Listener, signaling_online},
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    task::{self, JoinSet},
    time::{Instant, Interval, MissedTickBehavior},
};
use tokio_util::sync::{CancellationToken, DropGuard};

const MAX_FILE_PUNCHES: usize = 4;

/// 在打通的线路上接对方再开的连接：看画面的交回主循环走同样的准入，传文件的直接服务。
struct Reuse {
    store: Store,
    slots: Arc<Slots>,
    files: Arc<FileHost>,
    streams: mpsc::UnboundedSender<Accepted>,
    cancel: CancellationToken,
}

impl Reuse {
    fn watch(self: &Arc<Self>, device: &Device, tunnel: &Tunnel) {
        let (this, id, name, paired_at) = (self.clone(), device.id, device.name.clone(), device.paired_at_ns);
        let allowed = {
            let this = self.clone();
            move |purpose| {
                let paired = matches!(this.store.find_by_id(id), Ok(Some(d)) if d.paired_at_ns == paired_at);
                paired && match purpose {
                    Use::Stream => this.slots.check(Some(id)).is_ok(),
                    Use::Files => !this.slots.testing(),
                }
            }
        };
        let on = move |purpose, tunnel: Tunnel| match purpose {
            Use::Files => this.files.serve(tunnel.conn.clone(), id, Some(tunnel)),
            Use::Stream => {
                let (this, peer) = (this.clone(), format!("{}（{}）", name, tunnel.peer_addr()));
                tokio::spawn(async move {
                    if let Some(accepted) = open_control(tunnel.conn.clone(), peer, Some(tunnel), false, true, Some(id)).await {
                        let _ = this.streams.send(accepted);
                    }
                });
            }
        };
        let serving = path::serve(tunnel.conn.clone(), tunnel.endpoint.clone(), stream_proto::host_transport_config(), allowed, on);
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            if let Some(Err(err)) = cancel.run_until_cancelled(serving).await {
                diag::warn!("host: cannot share the path to {}: {err:#}", id.fmt_short());
            }
        });
    }
}

pub(crate) struct PairedHost {
    store: Store,
    sink: Sink,
    slots: Arc<Slots>,
    files: Arc<FileHost>,
    reuse: Arc<Reuse>,
    /// 在已有线路上连进来看画面的
    reused: mpsc::UnboundedReceiver<Accepted>,
    _stop_reuse: DropGuard,
    bind: Box<dyn Fn() -> BoxFuture<Result<Endpoint>> + Send + Sync>,
    binding: Option<BoxFuture<Result<Endpoint>>>,
    retry_at: Instant,
    listener: Option<Listener>,
    /// 正在打洞的设备。几台可以同时连，互不等待
    negotiating: JoinSet<Option<Accepted>>,
    /// 每个打洞任务对应的设备
    punching: HashMap<task::Id, EndpointId>,
    /// 正在为传文件打洞的设备，不占控制名额
    file_punching: JoinSet<()>,
    relay_check: Interval,
}

impl PairedHost {
    pub fn new(
        store: Store,
        sink: Sink,
        slots: Arc<Slots>,
        files: Arc<FileHost>,
        bind: impl Fn() -> BoxFuture<Result<Endpoint>> + Send + Sync + 'static,
    ) -> Self {
        let mut relay_check = tokio::time::interval(Duration::from_secs(3));
        relay_check.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let (streams, reused) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let reuse = Reuse { store: store.clone(), slots: slots.clone(), files: files.clone(), streams, cancel: cancel.clone() };
        Self {
            store,
            sink,
            slots,
            files,
            reuse: Arc::new(reuse),
            reused,
            _stop_reuse: cancel.drop_guard(),
            bind: Box::new(bind),
            binding: None,
            retry_at: Instant::now(),
            listener: None,
            negotiating: JoinSet::new(),
            punching: HashMap::new(),
            file_punching: JoinSet::new(),
            relay_check,
        }
    }

    pub fn endpoint(&self) -> Option<&Endpoint> {
        self.listener.as_ref().map(Listener::endpoint)
    }

    pub fn online(&self) -> bool {
        self.endpoint().is_some_and(signaling_online)
    }

    pub async fn ensure_bound(&mut self) {
        if self.listener.is_some() {
            return;
        }
        if self.binding.is_none() {
            tokio::time::sleep_until(self.retry_at).await;
            self.binding = Some((self.bind)());
        }
        let result = poll_slot(&mut self.binding).await;
        self.binding = None;
        match result {
            Ok(ep) => self.listener = Some(Listener::new(ep, self.store.clone(), self.sink.clone())),
            Err(err) => {
                diag::warn!("host: signaling unavailable, retrying: {err:#}");
                self.retry_at = Instant::now() + RETRY_AFTER;
            }
        }
    }

    /// Return on a candidate or a change in local signaling state.
    pub async fn accept(&mut self) -> Option<Accepted> {
        let Some(listener) = &mut self.listener else {
            // 信令断了不影响已经打通的线路，隔一会儿看一次有没有从那里连进来的
            let _ = tokio::time::timeout(Duration::from_millis(500), self.ensure_bound()).await;
            return self.reused.try_recv().ok();
        };
        loop {
            tokio::select! {
                _ = self.relay_check.tick() => return None,
                Some(accepted) = self.reused.recv() => return Some(accepted),
                Some(result) = self.negotiating.join_next_with_id(), if !self.negotiating.is_empty() => {
                    let id = result.as_ref().map_or_else(|err| err.id(), |(id, _)| *id);
                    self.punching.remove(&id);
                    return result.ok().and_then(|(_, accepted)| accepted);
                }
                Some(_) = self.file_punching.join_next(), if !self.file_punching.is_empty() => {}
                result = listener.next(|device| self.slots.availability(device, self.punching.values().copied())) => {
                    let request = match result {
                        Ok(request) => request,
                        Err(err) => {
                            diag::warn!("host: paired endpoint closed, retrying: {err:#}");
                            self.listener = None;
                            self.cancel_negotiation();
                            self.retry_at = Instant::now() + RETRY_AFTER;
                            return None;
                        }
                    };
                    if request.is_files() {
                        if self.file_punching.len() >= MAX_FILE_PUNCHES {
                            request.refuse("busy");
                        } else {
                            let (files, reuse) = (self.files.clone(), self.reuse.clone());
                            self.file_punching.spawn(async move {
                                if let Some((device, tunnel, _)) = request.establish(stream_proto::file_transport_config()).await {
                                    reuse.watch(&device, &tunnel);
                                    files.serve(tunnel.conn.clone(), device.id, Some(tunnel));
                                }
                            });
                        }
                        continue;
                    }
                    let (device, reuse) = (request.device_id(), self.reuse.clone());
                    let task = self.negotiating.spawn(async move {
                        let (device, tunnel, report) = request.establish(stream_proto::host_transport_config()).await?;
                        diag::log!("host: {report}");
                        reuse.watch(&device, &tunnel);
                        let peer = format!("{}（{}）", device.name, tunnel.peer_addr());
                        open_control(tunnel.conn.clone(), peer, Some(tunnel), false, true, Some(device.id)).await
                    });
                    self.punching.insert(task.id(), device);
                }
            }
        }
    }

    /// A link test needs the machine alone. Never resume a stale punch after it.
    pub fn cancel_negotiation(&mut self) {
        self.negotiating = JoinSet::new();
        self.punching.clear();
        self.file_punching = JoinSet::new();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_link_test_also_drops_file_punches() {
        let dir = std::env::temp_dir().join(format!("ggyc-paired-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::at(dir.clone()).unwrap();
        let slots = Arc::new(Slots::new(String::new()));
        let files = FileHost::new(store.clone(), Default::default(), CancellationToken::new(), || stream_proto::courtesy::Mode::Free);
        let sink: Sink = Arc::new(|_| {});
        let mut p2p = PairedHost::new(store, sink, slots, files, || Box::pin(std::future::pending()));
        let (mut tx, rx) = tokio::sync::oneshot::channel::<()>();
        p2p.file_punching.spawn(async move {
            let _ = rx.await;
        });
        p2p.cancel_negotiation();
        assert!(tokio::time::timeout(Duration::from_secs(2), tx.closed()).await.is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }
}
