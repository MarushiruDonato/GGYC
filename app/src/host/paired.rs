//! One owner of the shared signaling accept queue, including during a LAN
//! session. Keep binding, handshakes and punching alive across unrelated wakes.
use super::{Accepted, BoxFuture, RETRY_AFTER, SessionLease, open_control, poll_slot};
use anyhow::Result;
use peerlink::{
    Sink, Store,
    tunnel::{Availability, Endpoint, Listener, signaling_online},
};
use std::time::Duration;
use tokio::time::{Instant, Interval, MissedTickBehavior};

pub(crate) struct PairedHost {
    store: Store,
    sink: Sink,
    lease_name: String,
    bind: Box<dyn Fn() -> BoxFuture<Result<Endpoint>> + Send + Sync>,
    binding: Option<BoxFuture<Result<Endpoint>>>,
    retry_at: Instant,
    listener: Option<Listener>,
    negotiating: Option<BoxFuture<Option<Accepted>>>,
    relay_check: Interval,
}

impl PairedHost {
    pub fn new(
        store: Store,
        sink: Sink,
        lease_name: &str,
        bind: impl Fn() -> BoxFuture<Result<Endpoint>> + Send + Sync + 'static,
    ) -> Self {
        let mut relay_check = tokio::time::interval(Duration::from_secs(3));
        relay_check.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self {
            store,
            sink,
            lease_name: lease_name.to_owned(),
            bind: Box::new(bind),
            binding: None,
            retry_at: Instant::now(),
            listener: None,
            negotiating: None,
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
        self.step(None).await
    }

    /// Another path won admission. Never resume a stale punch after it leaves.
    pub fn cancel_negotiation(&mut self) {
        self.negotiating = None;
    }

    pub async fn while_busy(&mut self, testing: bool, mut changed: impl FnMut(bool)) {
        let state = if testing {
            Availability::Testing
        } else {
            Availability::Busy
        };
        let mut online = self.online();
        loop {
            self.step(Some(state)).await;
            let current = self.online();
            if online != current {
                online = current;
                changed(online);
            }
        }
    }

    async fn step(&mut self, occupied: Option<Availability>) -> Option<Accepted> {
        let Some(listener) = &mut self.listener else {
            self.ensure_bound().await;
            return None;
        };
        loop {
            let negotiating = self.negotiating.is_some();
            tokio::select! {
                _ = self.relay_check.tick() => return None,
                result = poll_slot(&mut self.negotiating) => {
                    self.negotiating = None;
                    return result;
                }
                result = listener.next(|| occupied.unwrap_or_else(|| {
                    #[cfg(target_os = "windows")]
                    let busy = || SessionLease::exists(&self.lease_name);
                    #[cfg(target_os = "macos")]
                    let busy = || SessionLease::busy(&self.store.dir().join(&self.lease_name));
                    if negotiating || busy() { Availability::Busy } else { Availability::Available }
                })) => {
                    let request = match result {
                        Ok(request) => request,
                        Err(err) => {
                            diag::warn!("host: paired endpoint closed, retrying: {err:#}");
                            self.listener = None;
                            self.negotiating = None;
                            self.retry_at = Instant::now() + RETRY_AFTER;
                            return None;
                        }
                    };
                    self.negotiating = Some(Box::pin(async move {
                        let (device, tunnel, report) = request.establish(stream_proto::stream_transport_config()).await?;
                        diag::log!("host: {report}");
                        let peer = format!("{}（{}）", device.name, tunnel.peer_addr());
                        open_control(tunnel.conn.clone(), peer, Some(tunnel), false, true, Some(device.id)).await
                    }));
                }
            }
        }
    }
}
