use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use peerlink::{Device, Event, Sink, code::ShortCode, doctor, lan_auth, pair, punch::Tunnel, tunnel};
use peerlink::presence::{Activity, Ticket};
use serde::Deserialize;
use serde_json::{Value, json};
use stream_client::{ClientOptions, RouteKind, run_client_session};
use stream_proto::{
    Capabilities, ChainHop, Codec, LatencyMode, Quality, VideoProfile, discovery, netsim::NetworkSim, probe,
    stream_transport_config,
};
use tokio::task::JoinSet;

use crate::{ControllerEndpoint, Events, Job, Network, media::AndroidSink, parse_id, report};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Task {
    Listen {
        name: String,
    },
    Join {
        name: String,
        code: String,
    },
    Discover,
    Online {
        active: Option<String>,
        selected: Option<String>,
        #[serde(default)]
        force: bool,
    },
    Doctor,
    /// 浏览文件夹，`device` 为空时是本机
    Files {
        device: Option<String>,
        browse: crate::files::Browse,
    },
    Probe {
        name: String,
        device: String,
    },
    Connect {
        name: String,
        target: Target,
        control: bool,
        preset: Preset,
        codecs: Vec<Codec>,
        #[serde(default)]
        sim: Sim,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Target {
    Device {
        device: String,
    },
    Lan {
        addr: String,
        expected: Option<String>,
    },
    Temp {
        code: String,
    },
}

#[derive(Deserialize, Clone, Copy)]
pub(crate) struct Preset {
    pub height: u16,
    pub fps: u8,
    pub quality: Quality,
    pub codec: Option<Codec>,
    pub follow: bool,
    pub auto_resolution: bool,
    pub latency: LatencyMode,
    pub audio: bool,
    pub offset: i32,
}

/// 测试用的模拟网络，见 [`NetworkSim`]。
#[derive(Deserialize, Clone, Copy, Default)]
pub(crate) struct Sim {
    /// 线路的脾气取自第几种现成网络，0 是自己选的延迟和丢包
    kind: usize,
    delay: u32,
    loss: u32,
    limit: Option<u32>,
    queues: bool,
}

impl From<Sim> for NetworkSim {
    fn from(s: Sim) -> Self {
        Self {
            delay_ms: s.delay,
            loss_permille: s.loss,
            limit_kbps: s.limit,
            limit_queues: s.queues,
            ..Self::default().with_preset(s.kind)
        }
    }
}

pub(crate) fn sim_options() -> Value {
    json!({
        "presets": NetworkSim::PRESETS.map(|(label, p)| json!({"label":label,"delay":p.delay_ms,"loss":p.loss_permille})),
        "delays": NetworkSim::DELAYS_MS,
        "losses": NetworkSim::LOSSES_PERMILLE,
        "limits": stream_client::window::BANDWIDTH_LIMITS.map(|(kbps, _)| kbps),
    })
}

impl Preset {
    pub fn profile(self) -> Result<VideoProfile> {
        let profile = VideoProfile {
            height: self.height,
            fps: self.fps,
            quality: self.quality,
            codec: self.codec.unwrap_or(Codec::H264),
        };
        ensure!(
            profile.is_valid() && matches!(profile.codec, Codec::H264 | Codec::Hevc),
            "画面档位不受支持"
        );
        Ok(profile)
    }
}

fn address(raw: &str) -> Result<SocketAddr> {
    let raw = raw.trim();
    let addr = raw
        .parse::<IpAddr>()
        .map(|ip| SocketAddr::new(ip, 50680))
        .or_else(|_| raw.parse::<SocketAddr>())
        .context("请输入有效的 IP 地址，可附加端口")?;
    ensure!(
        addr.port() != 0 && !addr.ip().is_multicast() && !addr.ip().is_unspecified(),
        "无效的主机地址"
    );
    Ok(addr)
}

impl Events {
    fn progress(&self, step: u8, text: impl AsRef<str>) {
        self.send(json!({"kind":"progress","step":step,"text":text.as_ref()}));
    }

    fn sink(self: &Arc<Self>, rounds: Arc<AtomicU32>) -> Sink {
        let events = self.clone();
        Arc::new(move |e| match e {
            Event::PairCode {
                code,
                expires_in_secs,
            } => events.send(json!({"kind":"code","code":code,"seconds":expires_in_secs})),
            Event::PairRejected { failures, max } => {
                events.progress(0, format!("口令错误 {failures}/{max} 次"))
            }
            Event::PairError { error } => events.progress(0, error),
            Event::SignalingOffline => events.progress(0, "信令还未上线，对方可能找不到此设备"),
            Event::Connecting { device } => events.progress(0, format!("正在联系 {device}…")),
            Event::AwaitingApproval => events.progress(0, "等待对方允许，最多 30 秒…"),
            Event::Exchanging => events.progress(1, "正在交换候选地址…"),
            Event::PunchRound { round, max } => {
                rounds.store(round, Ordering::Relaxed);
                events.progress(2, format!("第 {round} / {max} 轮 UDP 打洞直连"))
            }
            Event::Retrying { error } => events.progress(2, error),
            Event::Connected { .. } => events.progress(3, "直连已建立"),
            _ => {}
        })
    }
}

pub(crate) struct OnlineChecks<'a> {
    network: &'a Network,
    pub(crate) tickets: Vec<Ticket>,
}

impl Drop for OnlineChecks<'_> {
    fn drop(&mut self) {
        self.network.presence.lock().cancel(&self.tickets);
    }
}

impl Network {
    /// 领取检测名额并登记到任务上。取消检查、领取和登记在同一把锁内完成：
    /// 关闭任务要么能归还这些名额，要么让后到的旧任务领不到。
    pub(crate) fn schedule(
        &self, job: &Job, devices: &[Device], active: Option<&str>, selected: Option<&str>, force: bool,
    ) -> OnlineChecks<'_> {
        let mut presence = self.presence.lock();
        let tickets = if job.cancel.is_cancelled() {
            Vec::new()
        } else {
            presence.schedule(
                devices,
                |id| (Some(id) == active).then_some(Activity::Connecting),
                selected, force, Instant::now(),
            )
        };
        job.tickets.lock().clone_from(&tickets);
        OnlineChecks { network: self, tickets }
    }

    /// 归还已取消任务的名额。序号对不上的名额属于后来的任务，不受影响。
    pub(crate) fn release(&self, job: &Job) {
        self.presence.lock().cancel(&job.tickets.lock());
    }

    pub(crate) async fn endpoint(&self) -> Result<&tunnel::Endpoint> {
        let client = self.endpoint.get_or_try_init(|| async {
            // 只允许新版在线查询，复用主控身份。既不协商串流，也不开局域网被控端。
            let endpoint = peerlink::net::bind(self.store.secret_key()?, &[tunnel::ALPN_PRESENCE_INFO, tunnel::ALPN_PRESENCE]).await?;
            let mut listener = tunnel::Listener::new(endpoint.clone(), self.store.clone(), Arc::new(|_| {}));
            let task = tokio::spawn(async move {
                let _ = listener.next(|_| tunnel::Availability::ControllerOnly).await;
            });
            anyhow::Ok(ControllerEndpoint {
                endpoint,
                _responder: tokio_util::task::AbortOnDropHandle::new(task),
            })
        }).await?;
        Ok(&client.endpoint)
    }

    fn chain(&self, name: &str) -> Result<Vec<ChainHop>> {
        Ok(vec![ChainHop {
            name: stream_proto::chain::display_name(name),
            ids: vec![self.store.secret_key()?.public().to_string()],
        }])
    }

    /// 界面已经不提供入口，这里再拦一次，避免去尝试连接另一台手机。
    pub(crate) fn controllable(&self, id: peerlink::EndpointId) -> Result<()> {
        let device = self.store.devices()?.into_iter().find(|d| d.id == id);
        ensure!(
            !device.is_some_and(|d| d.controller_only()),
            "对方是手机，只能用来控制电脑，不能被连接"
        );
        Ok(())
    }

    async fn paired(
        &self,
        device: &str,
        sink: &Sink,
        name: &str,
    ) -> Result<(Tunnel, Option<peerlink::punch::PunchReport>)> {
        let id = parse_id(device)?;
        self.controllable(id)?;
        let hint = self.lan_hints.lock().get(device).copied();
        tunnel::connect_prefer_lan_report(
            &self.store,
            id,
            name,
            discovery::connect_candidate(device, hint),
            async { Ok(self.endpoint().await?.clone()) },
            stream_transport_config(),
            sink,
        )
        .await
    }

    /// 告诉会话界面能不能传文件。看画面期间不做在线检测，对方可能刚更新过，所以连上后再问一次。
    async fn offer_files(&self, peer: Option<peerlink::EndpointId>, events: &Events) -> std::convert::Infallible {
        if let Some(device) = peer.and_then(|id| self.store.paired_host(id).ok()) {
            events.send(json!({"kind":"files","supported":device.files}));
            if let Ok(endpoint) = self.endpoint().await
                && let Some(files) = tunnel::probe_device(endpoint, device.id).await.1.files
                && files != device.files
            {
                let _ = self.store.set_files(device.id, files);
                events.send(json!({"kind":"files","supported":files}));
            }
        }
        std::future::pending().await
    }

    async fn connect(
        &self,
        target: Target,
        name: &str,
        job: &Job,
        rounds: Arc<AtomicU32>,
    ) -> Result<Tunnel> {
        let sink = job.events.sink(rounds.clone());
        let (tunnel, verified, warning) = match target {
            Target::Lan { addr, expected } => {
                let addr = address(&addr)?;
                // 发现报文带有 ID 时绝不回退为手填 IP。
                let expected = expected.as_deref().map(parse_id).transpose()?;
                job.events.progress(1, format!("与 {addr} 建立 QUIC 连接…"));
                let (endpoint, conn) = stream_proto::connect_lan(addr).await?;
                job.events
                    .progress(2, "正在核对身份，未配对时需要对方允许…");
                let host = lan_auth::prove_expect(&conn, &self.store.secret_key()?, name, expected)
                    .await?;
                let paired = host.paired(&self.store)?.is_some();
                let warning = (!paired && expected.is_none()).then(|| {
                    format!(
                        "手动地址 {addr} 未配对，请核对电脑 ID {}…",
                        &host.id.to_string()[..8]
                    )
                });
                (
                    Tunnel { conn, endpoint },
                    paired && expected.is_some(),
                    warning,
                )
            }
            Target::Device { device } => {
                let id = parse_id(&device)?;
                self.controllable(id)?;
                self.presence.lock().forget(id);
                job.events.progress(1, "正在检查局域网直连…");
                let hint = self.lan_hints.lock().get(&device).copied();
                let dial = tunnel::connect_prefer_lan(
                    &self.store,
                    id,
                    name,
                    discovery::connect_candidate(&device, hint),
                    async { Ok(self.endpoint().await?.clone()) },
                    stream_transport_config(),
                    &sink,
                );
                // 正在传文件的话线路已经通了，直接用
                let tunnel = self.paths.connect(id, peerlink::path::Use::Stream, stream_transport_config(), dial).await?;
                (tunnel, true, None)
            }
            Target::Temp { code } => {
                let code = ShortCode::parse(&code)?;
                (
                    tunnel::connect_temp(
                        self.endpoint().await?,
                        code.as_str(),
                        name,
                        stream_transport_config(),
                        &sink,
                    )
                    .await?
                    .0,
                    false,
                    None,
                )
            }
        };
        job.events.send(json!({"kind":"linked","verified":verified,"warning":warning,"rounds":rounds.load(Ordering::Relaxed),"route":RouteKind::from_ip(tunnel.peer_addr().ip()).label()}));
        job.events.progress(3, "正在等待第一帧画面…");
        Ok(tunnel)
    }

    pub(super) async fn run(&self, job: &Job, task: Task) -> Result<Value> {
        let rounds = Arc::new(AtomicU32::new(0));
        let events = &job.events;
        match task {
            Task::Discover => {
                let ids = [self.store.secret_key()?.public().to_string()];
                let hosts = discovery::discover_others(Duration::from_millis(850), &ids).await?;
                let now = Instant::now();
                *self.lan_hints.lock() = hosts.iter().filter_map(|host| {
                    let hint = discovery::LanHint::find(std::slice::from_ref(host), &host.device_id, now)?;
                    Some((host.device_id.clone(), hint))
                }).collect();
                let hosts: Vec<_> = hosts
                    .into_iter()
                    .filter_map(|h| {
                        let addr = h.addrs.first()?;
                        Some(json!({"name":h.name,"id":h.device_id,"addr":addr.to_string(),"platform":h.platform}))
                    })
                    .collect();
                Ok(json!({"hosts":hosts}))
            }
            Task::Online { active, selected, force } => {
                let devices = self.store.devices()?;
                let checks = self.schedule(job, &devices, active.as_deref(), selected.as_deref(), force);
                let mut platforms: std::collections::HashMap<_, _> = devices.iter()
                    .filter_map(|d| Some((d.id.to_string(), d.platform?))).collect();
                let mut files: std::collections::HashMap<_, _> = devices.iter().map(|d| (d.id.to_string(), d.files)).collect();
                let snapshot = |platforms: &std::collections::HashMap<String, peerlink::Platform>, files: &std::collections::HashMap<String, bool>| {
                    let presence = self.presence.lock();
                    let mut states = presence.statuses(Instant::now());
                    let first: Vec<_> = presence.online_first().iter().map(|id| id.to_string()).collect();
                    // The UI owns the session phase and first-frame signal.
                    if let Some(id) = &active { states.remove(id); }
                    json!({"kind":"presence","states":states,"online_first":first,"platforms":platforms,"files":files})
                };
                // 删除最后一台电脑后，重新打开设备页仍能向它确认配对已被取消。
                if force && devices.is_empty() && self.endpoint.get().is_none() && self.store.has_revocations()? {
                    let _ = tokio::time::timeout(Duration::from_secs(8), self.endpoint()).await;
                }
                if !checks.tickets.is_empty() {
                    events.send(snapshot(&platforms, &files));
                    let ep = tokio::time::timeout(Duration::from_secs(8), self.endpoint())
                        .await.ok().and_then(Result::ok);
                    let mut jobs = JoinSet::new();
                    for &ticket in &checks.tickets {
                        let ep = ep.cloned();
                        jobs.spawn(async move {
                            let (result, info) = match ep {
                                Some(ep) => tunnel::probe_device(&ep, ticket.id).await,
                                None => (tunnel::ProbeResult::LocalUnavailable, tunnel::PeerInfo::default()),
                            };
                            (ticket, result, info)
                        });
                    }
                    while let Some(check) = jobs.join_next().await {
                        let (ticket, result, info) = check?;
                        if let Some(supported) = info.files
                            && files.insert(ticket.id.to_string(), supported) != Some(supported)
                        {
                            let _ = self.store.set_files(ticket.id, supported);
                        }
                        if let Some(platform) = info.platform
                            && platforms.insert(ticket.id.to_string(), platform) != Some(platform)
                        {
                            // 存不下只影响下次启动时的显示
                            let _ = self.store.set_platform(ticket.id, platform);
                        }
                        if self.presence.lock().finish(ticket, result, Instant::now()) && !jobs.is_empty() {
                            events.send(snapshot(&platforms, &files));
                        }
                    }
                }
                Ok(snapshot(&platforms, &files))
            }
            Task::Listen { name } => {
                let saved = pair::listen(&self.store, None, &name, &events.sink(rounds)).await?;
                Ok(json!({"name":saved}))
            }
            Task::Join { name, code } => {
                let code = ShortCode::parse(&code)?;
                let saved = pair::join_with(
                    self.endpoint().await?,
                    &self.store,
                    None,
                    code.as_str(),
                    &name,
                )
                .await?;
                Ok(json!({"name":saved}))
            }
            Task::Files { device, browse } => self.browse(device.as_deref(), browse).await,
            Task::Doctor => Ok(report::doctor(
                doctor::run_with(self.endpoint().await?).await,
            )),
            Task::Probe { name, device } => {
                self.presence.lock().forget(parse_id(&device)?);
                let (tunnel, punch) = self.paired(&device, &events.sink(rounds.clone()), &name).await?;
                events.send(report::route(
                    tunnel.peer_addr(),
                    punch.as_ref(),
                    rounds.load(Ordering::Relaxed),
                ));
                let results = probe::run_client(&tunnel.conn, &self.chain(&name)?, false, &|p| {
                    events.send(report::probe(&p.results, p.phase, &p.detail));
                })
                .await;
                tunnel.close().await;
                Ok(report::probe(
                    &results?,
                    probe::ProbePhase::Up,
                    "网络测试完成",
                ))
            }
            Task::Connect {
                name,
                target,
                preset,
                codecs,
                sim,
                ..
            } => {
                ensure!(
                    !codecs.is_empty()
                        && codecs
                            .iter()
                            .all(|c| matches!(c, Codec::H264 | Codec::Hevc)),
                    "本机没有可用的视频解码器"
                );
                let options = ClientOptions {
                    desired_profile: preset.profile()?,
                    preferred_codec: preset.codec,
                    follow_host_resolution: preset.follow,
                    auto_resolution: preset.auto_resolution,
                    latency_mode: preset.latency,
                    audio: preset.audio,
                    network_sim: sim.into(),
                    audio_offset_ms: stream_client::clamp_audio_offset(preset.offset),
                    chain: self.chain(&name)?,
                    // 手机不能被控制：让电脑把它正在播放的远程声音也传过来（手机 → A → B）。
                    capabilities: Capabilities { controller_only: true, ..Default::default() },
                    ..Default::default()
                };
                // 只有核对过身份的已配对电脑才提供文件传输
                let peer = match &target {
                    Target::Device { device } | Target::Lan { expected: Some(device), .. } => parse_id(device).ok(),
                    _ => None,
                };
                let tunnel = self.connect(target, &name, job, rounds.clone()).await?;
                let media = job.media.as_ref().context("会话未就绪")?;
                let sink = AndroidSink::new(media.clone(), events.clone(), codecs, preset);
                let session = run_client_session(&tunnel.endpoint, tunnel.conn.clone(), Box::new(sink), options);
                let result = tokio::select! {
                    result = session => result,
                    never = self.offer_files(peer, events) => match never {},
                };
                let ended = matches!(tunnel.conn.close_reason(),Some(quinn::ConnectionError::ApplicationClosed(ref close)) if stream_proto::host_ended_on_purpose(&close.reason));
                tunnel.close().await;
                if ended || result.as_ref().is_ok_and(|s| s.host_ended) {
                    return Ok(json!({"ended":true,"message":result.err().map(|e|e.to_string())}));
                }
                let summary = result?;
                Ok(json!({"ended":false,"closed":summary.user_closed}))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn numeric_addresses_only() {
        assert_eq!(address(" 192.168.1.1 ").unwrap().port(), 50680);
        assert_eq!(address("::1").unwrap().port(), 50680);
        assert_eq!(address("[::1]:54321").unwrap().port(), 54321);
        for bad in ["host", "0.0.0.0", "192.168.1.2:0", "224.0.0.1", ""] {
            assert!(address(bad).is_err())
        }
    }
}
