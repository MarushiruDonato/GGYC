//! One owner of the shared signaling accept queue, including during a LAN
//! session. Keep binding, handshakes and punching alive across unrelated wakes.
use super::{Accepted, BoxFuture, RETRY_AFTER, Slots, open_control, poll_slot};
use anyhow::Result;
use peerlink::{
    EndpointId, Sink, Store,
    tunnel::{Endpoint, Listener, signaling_online},
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    task::{self, JoinSet},
    time::{Instant, Interval, MissedTickBehavior},
};

pub(crate) struct PairedHost {
    store: Store,
    sink: Sink,
    slots: Arc<Slots>,
    bind: Box<dyn Fn() -> BoxFuture<Result<Endpoint>> + Send + Sync>,
    binding: Option<BoxFuture<Result<Endpoint>>>,
    retry_at: Instant,
    listener: Option<Listener>,
    /// 正在打洞的设备。几台可以同时连，互不等待
    negotiating: JoinSet<Option<Accepted>>,
    /// 每个打洞任务对应的设备
    punching: HashMap<task::Id, EndpointId>,
    relay_check: Interval,
}

impl PairedHost {
    pub fn new(
        store: Store,
        sink: Sink,
        slots: Arc<Slots>,
        bind: impl Fn() -> BoxFuture<Result<Endpoint>> + Send + Sync + 'static,
    ) -> Self {
        let mut relay_check = tokio::time::interval(Duration::from_secs(3));
        relay_check.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self {
            store,
            sink,
            slots,
            bind: Box::new(bind),
            binding: None,
            retry_at: Instant::now(),
            listener: None,
            negotiating: JoinSet::new(),
            punching: HashMap::new(),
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
            self.ensure_bound().await;
            return None;
        };
        loop {
            tokio::select! {
                _ = self.relay_check.tick() => return None,
                Some(result) = self.negotiating.join_next_with_id(), if !self.negotiating.is_empty() => {
                    let id = result.as_ref().map_or_else(|err| err.id(), |(id, _)| *id);
                    self.punching.remove(&id);
                    return result.ok().and_then(|(_, accepted)| accepted);
                }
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
                    let device = request.device_id();
                    let task = self.negotiating.spawn(async move {
                        let (device, tunnel, report) = request.establish(stream_proto::stream_transport_config()).await?;
                        diag::log!("host: {report}");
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
    }
}
