//! 窗口跨连接存活。每次直连成功后挂一个新的解码器，结束时只拆媒体源。
//! AppKit 只在主线程消费不可变的状态快照，网络线程不等待窗口重绘。
use super::*;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, OnceLock};
use stream_client::{
    ProfileChange,
    window::{
        BANDWIDTH_LIMITS, ConnectStep, SessionStage, SessionWindowEvent, ShortcutPrefix, StatsMode,
        lower_profile,
    },
};
use stream_proto::{
    LatencyMode,
    netsim::{self, NetworkSim},
};

pub(super) struct Presenter {
    pub(super) raw: *mut c_void,
    /// 剪贴板用来区分设备，见 [`MacSessionHandle::set_peer`]
    pub(super) peer: Mutex<String>,
    stage: Mutex<SessionStage>,
    stats: OnceLock<Box<dyn Fn(StatsMode) + Send + Sync>>,
    moved: OnceLock<Box<dyn Fn(f32) + Send + Sync>>,
    file_transfer: Mutex<Option<Box<dyn Fn() + Send + Sync>>>,
    extra_actions: Mutex<VecDeque<UiAction>>,
}

// 原生引用由 Arc 保管。FFI 入口通过锁、原子变量或主队列访问展示器。
unsafe impl Send for Presenter {}
unsafe impl Sync for Presenter {}

impl Drop for Presenter {
    fn drop(&mut self) {
        unsafe { pwp_destroy(self.raw) };
    }
}

impl Presenter {
    pub(super) fn update(&self, value: Value) {
        if let Ok(bytes) = serde_json::to_vec(&value) {
            unsafe { pwp_update_ui(self.raw, bytes.as_ptr(), bytes.len()) };
        }
    }

    /// 第一帧解码完成：移除进度页。
    pub(super) fn show_video(&self) {
        *self.stage.lock().unwrap() = SessionStage::Streaming;
        self.update(json!({"streaming":true}));
    }
}

pub struct MacSessionHandle(Arc<Presenter>);

impl MacSessionHandle {
    pub fn open(
        title: &str,
        control: bool,
        audio: bool,
        stage: SessionStage,
        size: Option<(u32, u32)>,
    ) -> Result<Self> {
        Self::create(title, true, control, audio, stage, size)
    }

    pub(super) fn create(
        title: &str,
        sync: bool,
        control: bool,
        audio: bool,
        stage: SessionStage,
        size: Option<(u32, u32)>,
    ) -> Result<Self> {
        if unsafe { pwp_stat_size() } as usize != std::mem::size_of::<PwpStat>() {
            bail!("Metal 展示器 FFI 结构不匹配");
        }
        gst::init().context("GStreamer 初始化失败")?;
        let c_title = CString::new(title).unwrap_or_else(|_| CString::new("GG远程").unwrap());
        let (w, h) = size.unwrap_or_default();
        let raw = unsafe { pwp_create(sync.into(), 2, c_title.as_ptr(), w, h, control.into()) };
        if raw.is_null() {
            bail!("创建 Metal 渲染窗口失败: {}", last_pwp_error());
        }
        let handle = Self(Arc::new(Presenter {
            raw,
            peer: Mutex::new(title.to_owned()),
            stage: Mutex::new(stage.clone()),
            stats: OnceLock::new(),
            moved: OnceLock::new(),
            file_transfer: Mutex::new(None),
            extra_actions: Mutex::new(VecDeque::new()),
        }));
        handle.0.update(json!({"audio": audio}));
        handle.set_stage(stage);
        Ok(handle)
    }

    /// 握手核实过的设备 ID，在 `attach_sink` 之前设置。不设时用窗口标题。
    pub fn set_peer(&self, id: &str) {
        *self.0.peer.lock().unwrap() = id.to_owned();
    }

    pub fn attach_sink(&self) -> Result<MacVideoSink> {
        MacVideoSink::attach(self.0.clone())
    }

    pub fn activate(&self) {
        self.0.update(json!({"activate":true}));
    }

    /// 失败和断开后窗口仍然开着。只有解码出画面后才是 Streaming。
    pub fn stage(&self) -> SessionStage {
        self.0.stage.lock().unwrap().clone()
    }

    fn set_stage(&self, stage: SessionStage) {
        *self.0.stage.lock().unwrap() = stage.clone();
        let data = match stage {
            SessionStage::Connecting {
                step,
                round,
                detail,
            } => json!({
                "kind":"connecting", "step":step as u8, "detail": detail, "round":round,
                "steps":ConnectStep::ALL.map(|(_,name)| name)
            }),
            SessionStage::Recovering { detail } => json!({"kind":"recovering","detail":detail}),
            SessionStage::Reconnecting { round, max, detail } => {
                json!({"kind":"reconnecting","detail":detail,"round":[round,max]})
            }
            SessionStage::Ended { reason } => json!({"kind":"ended","detail":reason}),
            SessionStage::Failed {
                reason,
                diagnostics,
            } => json!({"kind":"failed","reason":reason,"detail":diagnostics}),
            SessionStage::Streaming => return, // 第一帧解码完成后移除进度页
        };
        self.0.update(json!({"stage": data}));
    }
    pub fn set_connecting(
        &self,
        step: ConnectStep,
        round: Option<(u32, u32)>,
        detail: impl Into<String>,
    ) {
        self.set_stage(SessionStage::Connecting {
            step,
            round,
            detail: detail.into(),
        });
    }
    pub fn set_reconnecting(&self, round: u32, max: u32, detail: impl Into<String>) {
        self.set_stage(SessionStage::Reconnecting {
            round,
            max,
            detail: detail.into(),
        });
    }
    pub fn set_failed(&self, reason: impl Into<String>, diagnostics: impl Into<String>) {
        self.set_stage(SessionStage::Failed {
            reason: reason.into(),
            diagnostics: diagnostics.into(),
        });
    }
    pub fn set_ended(&self, reason: &str) {
        self.set_stage(SessionStage::Ended {
            reason: reason.into(),
        });
    }
    pub fn poll_event(&self) -> Option<SessionWindowEvent> {
        match unsafe { pwp_poll_event(self.0.raw) } {
            PWP_EVENT_QUIT => Some(SessionWindowEvent::CancelOrClose),
            3 => Some(SessionWindowEvent::Retry),
            4 => Some(SessionWindowEvent::OpenDiagnostics),
            _ => None,
        }
    }
    pub fn set_toolbar_handle(&self, enabled: bool, center: Option<f32>) {
        self.0
            .update(json!({"handle":enabled,"center":center.unwrap_or(0.5).clamp(0.0,1.0)}));
    }
    pub fn set_shortcut_prefix(&self, prefix: ShortcutPrefix) {
        self.0.update(json!({"shortcutPrefix": prefix.to_u8()}));
    }
    pub fn set_initial_stats_mode(&self, mode: StatsMode) {
        self.0.update(json!({"stats":mode.to_u8()}));
    }
    pub fn on_stats_mode_changed(&self, f: impl Fn(StatsMode) + Send + Sync + 'static) {
        let _ = self.0.stats.set(Box::new(f));
    }
    pub fn on_toolbar_handle_moved(&self, f: impl Fn(f32) + Send + Sync + 'static) {
        let _ = self.0.moved.set(Box::new(f));
    }
    pub fn on_file_transfer(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.0.file_transfer.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
        self.0.update(json!({"fileTransfer": true}));
    }
    pub fn clear_file_transfer(&self) {
        *self.0.file_transfer.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.0.update(json!({"fileTransfer": false}));
    }
    pub fn revoke_clipboard(&self) {
        self.0.extra_actions.lock().unwrap_or_else(|e| e.into_inner()).push_back(UiAction::RevokeClipboard);
    }
    pub fn closed_size(&self) -> Option<(u32, u32)> {
        let (mut w, mut h) = (0, 0);
        unsafe { pwp_window_size(self.0.raw, &mut w, &mut h) };
        (w > 0 && h > 0).then_some((w, h))
    }
    pub fn close(&self) {
        self.0.update(json!({"close":true}));
    }
}

/// 按键菜单：(名称, 依次按下的 USB HID 键码)，空组合是释放全部。被控端是 Mac 时换成 Mac 的快捷键。
fn shortcut_menu(mac_host: bool) -> &'static [(&'static str, &'static [u16])] {
    if mac_host {
        return &[
            ("Command 键", &[0xe3]),
            ("⌘ Tab（切换应用）", &[0xe3, 0x2b]),
            ("F11（显示桌面）", &[0x44]),
            ("⌃ ⌘ Q（锁定屏幕）", &[0xe0, 0xe3, 0x14]),
            ("⌥ ⌘ Esc（强制退出）", &[0xe2, 0xe3, 0x29]),
            ("⌘ Q（退出当前应用）", &[0xe3, 0x14]),
            ("释放全部按键", &[]),
        ];
    }
    &[
        ("Win 键", &[0xe3]),
        ("Alt + Tab（切换窗口）", &[0xe2, 0x2b]),
        ("Win + D（显示桌面）", &[0xe3, 0x07]),
        ("Win + L（锁定屏幕）", &[0xe3, 0x0f]),
        ("Ctrl + Shift + Esc（任务管理器）", &[0xe0, 0xe1, 0x29]),
        ("Alt + F4（关闭当前窗口）", &[0xe2, 0x3d]),
        ("释放全部按键", &[]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_menu_matches_the_host_system() {
        let windows = shortcut_menu(false);
        assert!(windows.iter().any(|(label, keys)| label.starts_with("Win + L") && *keys == [0xe3, 0x0f]));
        let mac = shortcut_menu(true);
        assert!(mac.iter().all(|(label, _)| !label.contains("Win") && !label.contains("Alt")));
        // Mac 被控端要认得菜单里的每个键
        for (label, keys) in mac {
            for &hid in *keys {
                assert!((0..=0x7f).any(|code| mac_keycode_to_hid(code) == Some(hid)), "{label}: {hid:#x}");
            }
        }
        assert_eq!(mac.last(), windows.last());
    }
}

impl MacVideoSink {
    pub(super) fn show_recovery(&mut self) {
        self.waiting_for_frame = true;
        MacSessionHandle(self.window.clone()).set_stage(SessionStage::Recovering {
            detail: "远程设备正在重新初始化画面采集和编码…",
        });
    }

    pub(super) fn update_controls(&mut self, h: &HudSnapshot) {
        self.encoders = h.host_encoders.iter().map(|e| e.id.clone()).collect();
        self.last_sim = h.network_sim;
        let p = h.active_profile;
        let ms = |v: Option<f64>| v.map_or("—".to_string(), |n| format!("{n:.1}"));
        let res = p.resolution_label();
        let route = match h.route_kind {
            stream_client::RouteKind::Lan => "LAN",
            stream_client::RouteKind::Ipv6 => "IPv6",
            stream_client::RouteKind::WanDirect => "P2P",
        };
        let loss = h.net_loss_pct.unwrap_or(0.);
        let latency = ms(h.capture_to_decode_ms);
        let enc = ms(h.encoder_kbps.map(|k| k as f64 / 1000.));
        let rows = [
            (
                "Time".into(),
                format!("{:02}:{:02}", h.elapsed_secs / 60, h.elapsed_secs % 60),
            ),
            (
                h.playout_ms
                    .map_or("Latency".into(), |b| format!("Latency (buffer {b:.0})")),
                format!("{latency} ms"),
            ),
            ("RTT".into(), format!("{} ms", ms(h.rtt_ms))),
            (
                "Cap/Enc/Dec".into(),
                format!(
                    "{}/{}/{}",
                    ms(h.capture_ms),
                    ms(h.encode_ms),
                    ms(h.decode_ms)
                ),
            ),
            (
                h.network_sim.limit_kbps.map_or("Bitrate".into(), |k| {
                    format!("Bitrate (limit {})", k / 1000)
                }),
                format!("{:.1} / {enc} Mbps", h.rx_mbps),
            ),
            (
                "Loss".into(),
                format!("{loss:.1}% / {:.1}%", h.final_loss_pct.unwrap_or(0.)),
            ),
        ];
        let suggestion =
            lower_profile(p).map(|(next, label)| json!([next.height, next.fps, label, next.height != p.height]));
        let sim_presets: Vec<&str> = NetworkSim::PRESETS.iter().map(|(label, _)| *label).collect();
        let sim_delays: Vec<_> = NetworkSim::DELAYS_MS.iter().map(|ms| json!([ms, format!("{ms} ms")])).collect();
        let sim_losses: Vec<_> = NetworkSim::LOSSES_PERMILLE.iter().map(|p| json!([p, netsim::loss_label(*p)])).collect();
        let header = format!("{res} {:.0}fps {}", h.fps, p.codec);
        // 只有 Mac 被控端用 VideoToolbox 编码
        let mac_host = h.host_encoders.iter().any(|e| e.id == crate::host::ENCODER_ID);
        let data = json!({
            "route":route, "heading":format!("{route} · {header}"), "rows":rows, "history":h.rtt_history,
            "compact":format!("{header}   {latency} ms   {loss:.1}%"),
            "summary":format!("{}  ·  {latency} ms  ·  {:.1} Mbps",h.profile_label,h.rx_mbps),
            "height":p.height, "fps":p.fps, "quality":p.quality as u8, "codec":p.codec as u8,
            "maxFps":h.host_max_fps, "codecs":h.available_codecs.iter().map(|c| *c as u8).collect::<Vec<_>>(),
            "follow":h.follow_host_resolution, "autoRes":h.auto_resolution, "monitor":h.active_monitor, "monitors":h.monitors,
            "audio":h.audio_enabled, "offset":h.audio_offset_ms, "latency":h.latency_mode.key(),
            "limit":h.network_sim.limit_kbps.unwrap_or(0), "limits":BANDWIDTH_LIMITS,
            "simQueue":h.network_sim.limit_queues, "simPreset":h.network_sim.preset(),
            "simLinkLabel":h.network_sim.link_label(), "simDelay":h.network_sim.delay_ms,
            "simLoss":h.network_sim.loss_permille, "simPresets":sim_presets,
            "simDelays":sim_delays, "simLosses":sim_losses,
            "encoders":h.host_encoders, "encoder":h.chosen_encoder, "actualEncoder":h.host_encoder,
            "limited":h.bandwidth_limited, "suggestion":suggestion,
            "keys":shortcut_menu(mac_host)
        });
        self.window.update(json!({"hud":data}));
    }

    pub(super) fn next_action(&mut self) -> Option<UiAction> {
        // 系统窗口关闭事件必须优先于还没处理完的菜单点击。
        loop {
            match unsafe { pwp_poll_event(self.presenter) } {
                0 => break,
                PWP_EVENT_QUIT => return Some(UiAction::Quit),
                _ => {}
            }
        }
        if let Some(action) = self.window.extra_actions.lock().unwrap_or_else(|e| e.into_inner()).pop_front() {
            return Some(action);
        }
        loop {
            let mut a = GgycMenuAction::default();
            if unsafe { pwp_poll_menu_action(self.presenter, &mut a) } == 0 {
                return None;
            }
            // 与 GgycMenuAction 的枚举同步。只在当前会话协商的编码器列表内解析索引。
            let n = a.arg1;
            let action = match a.kind {
                2 => UiAction::SetMonitor(n),
                3 => UiAction::Quit,
                4 => UiAction::SetControl(n != 0),
                5 => UiAction::SetAudio(n != 0),
                6 => UiAction::SetFollowHostResolution(true),
                7 => UiAction::SetCodec(Codec::from_u8(n as u8)?),
                8 => UiAction::SetLatencyMode(*LatencyMode::ALL.get(n as usize)?),
                9 => UiAction::SetAudioOffset(stream_client::clamp_audio_offset(n)),
                10 => UiAction::SetNetworkSim(NetworkSim {
                    limit_kbps: (n > 0).then_some(n as u32),
                    ..self.last_sim
                }),
                11 => UiAction::SetEncoder(if n < 0 {
                    None
                } else {
                    Some(self.encoders.get(n as usize)?.clone())
                }),
                12 => {
                    if let Some(save) = self.window.stats.get() {
                        save(StatsMode::from_u8(n as u8));
                    }
                    continue;
                }
                13 => {
                    if let Some(save) = self.window.moved.get() {
                        save((n as f32 / 10000.).clamp(0., 1.));
                    }
                    continue;
                }
                15 => {
                    if let Some(cb) = self.window.file_transfer.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                        cb();
                    }
                    continue;
                }
                16 => UiAction::ChangeProfile(ProfileChange::height(n as u16)),
                17 => UiAction::ChangeProfile(ProfileChange::fps(n as u8)),
                18 => UiAction::ChangeProfile(ProfileChange::quality(Quality::from_u8(n as u8)?)),
                19 => UiAction::SetAutoResolution(n != 0),
                20 => UiAction::SetNetworkSim(NetworkSim {
                    limit_queues: n != 0,
                    ..self.last_sim
                }),
                21 => UiAction::SetNetworkSim(self.last_sim.with_preset(n as usize)),
                22 => UiAction::SetNetworkSim(self.last_sim.with_delay(*NetworkSim::DELAYS_MS.get(n as usize)?)),
                23 => UiAction::SetNetworkSim(self.last_sim.with_loss(*NetworkSim::LOSSES_PERMILLE.get(n as usize)?)),
                _ => continue,
            };
            return Some(action);
        }
    }
}
