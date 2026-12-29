//! 桌面界面的持久化状态：设置、设备预设、最近局域网地址与历史连接记录。
//!
//! 保存在 `peerlink::Store::dir()` 下的 `ui-state.json`，与 `devices.json` 同目录。

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use stream_client::{RouteKind, window::ShortcutPrefix};
use stream_proto::{Codec, LatencyMode, Quality, VideoProfile};


#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionPreset {
    pub follow_host_resolution: bool,
    /// 线路太差、画面出不来时，临时降低分辨率
    pub auto_resolution: bool,
    pub height: u16,
    pub fps: u8,
    pub quality: Quality,
    pub codec: Option<Codec>,
    pub audio: bool,
    /// 延迟模式：低延迟、均衡、流畅（用延迟换画面匀）
    pub latency_mode: LatencyMode,
    /// 声音相对画面的偏移（毫秒，正数声音更晚、负数声音更早），5 ms 一档
    pub audio_offset_ms: i32,
    /// 会话窗口右下角信息角标的样子（hidden / compact / detailed）；None 为跟上次一样
    pub stats_mode: Option<String>,
}

impl Default for ConnectionPreset {
    fn default() -> Self {
        Self {
            follow_host_resolution: true,
            auto_resolution: true,
            height: 1080,
            fps: 60,
            quality: Quality::Standard,
            codec: None,
            audio: true,
            latency_mode: LatencyMode::LowLatency,
            audio_offset_ms: 0,
            stats_mode: None,
        }
    }
}

impl ConnectionPreset {
    pub fn to_video_profile(&self) -> VideoProfile {
        VideoProfile {
            height: match self.height {
                720 | 1080 | 1440 | 2160 => self.height,
                _ => 1080,
            },
            fps: match self.fps {
                30 | 60 | 90 | 120 | 144 => self.fps,
                _ => 60,
            },
            quality: self.quality,
            codec: self.codec.unwrap_or(Codec::H264),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    // 常规
    pub auto_start: bool,
    pub prevent_sleep: bool,
    pub minimize_to_tray: bool,

    // 画面和声音
    pub default_preset: ConnectionPreset,
    /// 会话窗口顶部工具条平时只显示一个小把手（顶边的半圆加向下箭头），点了才出来；
    /// 关着时是鼠标移到顶边中间自动滑出来。
    pub toolbar_handle: bool,

    // 键盘
    pub shortcut_prefix: ShortcutPrefix,

    // 安全（被控桌面浮条 2026-12-08 按用户要求去掉，旧的 show_controlled_banner 读入时忽略）
    /// 无人操作自动断开分钟数；0 表示关闭。
    pub idle_disconnect_mins: u32,
    /// 临时连接码什么时候自动换。
    pub temp_code_rotation: TempCodeRotation,
    /// 有人用临时连接码连进来时，是否要本机用户点“允许”。
    pub temp_require_confirm: bool,

    // 本机被控配置
    // 旧版 Mac 没有启用入口，不能把旧配置或从 Windows 复制来的开关当作授权。
    #[cfg_attr(target_os = "macos", serde(rename = "mac_allow_host"))]
    pub allow_host: bool,
    #[cfg(target_os = "macos")]
    pub mac_allow_input: bool,
    /// 不能把主控端是否播放对方声音的预设当作共享本机声音的授权。
    #[cfg(target_os = "macos")]
    pub mac_share_audio: bool,
    #[cfg(target_os = "macos")]
    pub mac_keep_awake: bool,
    pub host_monitor: i32,
    pub host_port: u16,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_start: false,
            prevent_sleep: true,
            minimize_to_tray: true,
            default_preset: ConnectionPreset::default(),
            toolbar_handle: false,
            shortcut_prefix: ShortcutPrefix::default(),
            idle_disconnect_mins: 0,
            temp_code_rotation: TempCodeRotation::default(),
            temp_require_confirm: true,
            // 旧版 Mac 升上来要用户自己打开
            allow_host: cfg!(target_os = "windows"),
            #[cfg(target_os = "macos")]
            mac_allow_input: false,
            #[cfg(target_os = "macos")]
            mac_share_audio: false,
            #[cfg(target_os = "macos")]
            mac_keep_awake: false,
            host_monitor: -1,
            host_port: crate::DEFAULT_HOST_PORT,
        }
    }
}

impl AppSettings {
    /// 被控端要用的那部分设置（装了系统服务时由界面发给服务）。
    pub fn host_config(&self) -> HostConfig {
        HostConfig {
            enabled: self.allow_host,
            #[cfg(target_os = "macos")]
            mac_allow_input: self.mac_allow_input,
            #[cfg(target_os = "macos")]
            mac_keep_awake: self.mac_keep_awake,
            monitor: self.host_monitor,
            port: self.host_port,
            default_preset: self.default_preset.clone(),
            idle_disconnect_mins: self.idle_disconnect_mins,
            temp_code_rotation: self.temp_code_rotation,
            temp_require_confirm: self.temp_require_confirm,
        }
    }
}

/// 被控端的设置。没装系统服务时来自界面的 [`AppSettings`]；装了服务时界面把它发给服务，
/// 服务存在自己的数据目录里，开机还没人登录时也照着用。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostConfig {
    pub enabled: bool,
    #[cfg(target_os = "macos")]
    pub mac_allow_input: bool,
    #[cfg(target_os = "macos")]
    pub mac_keep_awake: bool,
    pub monitor: i32,
    pub port: u16,
    pub default_preset: ConnectionPreset,
    pub idle_disconnect_mins: u32,
    pub temp_code_rotation: TempCodeRotation,
    pub temp_require_confirm: bool,
}

impl Default for HostConfig {
    fn default() -> Self {
        AppSettings::default().host_config()
    }
}

impl HostConfig {
    /// 这次用过临时连接码的连接接进来后，这个码是不是要马上作废。
    pub fn retires_temp_code_after_use(&self) -> bool {
        self.temp_code_rotation == TempCodeRotation::EachSession || !self.temp_require_confirm
    }
}

/// 临时连接码自动更换的时机。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TempCodeRotation {
    /// 每次有人用它连过之后换。
    #[default]
    EachSession,
    /// 每 24 小时换一次。
    Daily,
    /// 只在手动点“换一个”时换。
    Manual,
}

impl TempCodeRotation {
    pub fn label(self) -> &'static str {
        match self {
            TempCodeRotation::EachSession => "每次连接后",
            TempCodeRotation::Daily => "每天",
            TempCodeRotation::Manual => "手动",
        }
    }
}

/// 当前的临时连接码（不带短横线）和生成时间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TempCodeState {
    pub code: String,
    pub created_at: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceMeta {
    #[serde(default)]
    pub preset: Option<ConnectionPreset>,
    #[serde(default)]
    pub last_route: Option<RouteKind>,
    #[serde(default)]
    pub last_rtt_ms: Option<f64>,
    #[serde(default)]
    pub last_punch_rounds: Option<u32>,
    #[serde(default)]
    pub last_connected_at: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UiState {
    #[serde(default)]
    pub settings: AppSettings,
    #[serde(default)]
    pub device_meta: HashMap<String, DeviceMeta>,
    // 旧版本还存了连接记录（records / next_record_id）和最近用过的局域网地址（lan_history）。
    // 界面不再显示这些，读入时忽略，下次保存时就从文件里去掉了。
    /// 本机的临时连接码；还没生成过时为空。
    #[serde(default)]
    pub temp_code: Option<TempCodeState>,
    /// 上次会话窗口关闭时的大小（宽、高，按 96 DPI 折算的逻辑像素）。下次连接时按这个大小居中打开。
    #[serde(default)]
    pub session_window_size: Option<(u32, u32)>,
    /// 小把手（和工具条）拖到的水平位置：中心在会话窗口宽度的哪个比例上（0..1），没拖过为正中。
    #[serde(default)]
    pub toolbar_handle_center: Option<f32>,
    /// 在界面里取消配对过的设备身份（被控身份和主控身份）。装了系统服务时，设备列表只往服务那边合并、
    /// 不整份覆盖，取消配对要单独告诉服务；服务当时没连上的话，下次连上时按这里补发。重新配对后去掉。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpaired_ids: Vec<String>,
    /// [`Self::unpaired_ids`] 里各身份取消配对的时间（[`peerlink::store::timestamp_ns`]）。补发时一起告诉服务，
    /// 服务据此保留之后（比如另一个账户）重新配对的记录。旧版本记下的没有时间，按服务收到时撤销。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unpaired_at: BTreeMap<String, u64>,
    /// 文件传输窗口记住的东西。
    #[serde(default)]
    pub files: FilesUi,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilesUi {
    #[serde(default)]
    pub local_favorites: Vec<String>,
    /// 远端收藏的文件夹按设备分开
    #[serde(default)]
    pub remote_favorites: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub local_columns: FileColumns,
    #[serde(default)]
    pub remote_columns: FileColumns,
    /// 上次文件传输窗口的大小（逻辑像素）
    #[serde(default)]
    pub window_size: Option<(u32, u32)>,
}

/// 用户拖过的列宽；没拖过为空，用默认值。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct FileColumns {
    #[serde(default)]
    pub name: Option<f32>,
    #[serde(default)]
    pub mtime: Option<f32>,
}

impl UiState {
    pub fn file_path(store_dir: &Path) -> PathBuf {
        store_dir.join("ui-state.json")
    }

    pub fn load(store_dir: &Path) -> Result<Self> {
        let path = Self::file_path(store_dir);
        match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data)
                .with_context(|| format!("界面配置已损坏，原件已保留在 {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("无法读取界面配置 {}", path.display())),
        }
    }

    pub fn save(&self, store_dir: &Path) -> Result<()> {
        fs::create_dir_all(store_dir)?;
        let data = serde_json::to_vec_pretty(self).context("序列化界面状态失败")?;
        peerlink::store::write_atomic(&Self::file_path(store_dir), &data)
    }

    pub fn preset_for_device(&self, device_id: &str) -> ConnectionPreset {
        self.device_meta
            .get(device_id)
            .and_then(|m| m.preset.clone())
            .unwrap_or_else(|| self.settings.default_preset.clone())
    }

    pub fn set_device_preset(&mut self, device_id: &str, preset: ConnectionPreset) {
        self.device_meta.entry(device_id.to_string()).or_default().preset = Some(preset);
    }

    /// 记下连上过的设备这次走的线路和延迟，设备页上显示。
    pub fn remember_link(&mut self, device_id: &str, route: RouteKind, rtt_ms: Option<f64>, punch_rounds: u32, at: u64) {
        let meta = self.device_meta.entry(device_id.to_string()).or_default();
        meta.last_route = Some(route);
        meta.last_rtt_ms = rtt_ms;
        meta.last_punch_rounds = (punch_rounds > 0).then_some(punch_rounds);
        meta.last_connected_at = Some(at);
    }

    /// 当前的临时连接码；没有、或者过期了（见 [`ensure_temp_code`]），就换一个新的。
    /// 返回码，以及是否换了新码（换了就要保存）。
    pub fn ensure_temp_code(&mut self) -> (peerlink::code::ShortCode, bool) {
        ensure_temp_code(&mut self.temp_code, self.settings.temp_code_rotation, self.settings.temp_require_confirm)
    }

    /// 换一个新的临时连接码。
    pub fn rotate_temp_code(&mut self) -> peerlink::code::ShortCode {
        rotate_temp_code(&mut self.temp_code)
    }

    /// 记下取消配对的设备（见 [`Self::unpaired_ids`]），`at` 是用户取消配对的时间。
    pub fn remember_unpaired(&mut self, device: &peerlink::Device, at: u64) {
        for id in std::iter::once(device.id).chain(device.controller_id) {
            let id = id.to_string();
            let stamp = self.unpaired_at.entry(id.clone()).or_default();
            *stamp = (*stamp).max(at);
            if !self.unpaired_ids.contains(&id) {
                self.unpaired_ids.push(id);
            }
        }
    }

    /// 服务已确认撤销的身份，不用再补发。
    pub fn clear_unpaired(&mut self, sent: &[String]) {
        self.unpaired_ids.retain(|id| !sent.contains(id));
        self.unpaired_at.retain(|id, _| !sent.contains(id));
    }

    /// 待补发的撤销，带上取消配对的时间（旧记录没有时间）。
    pub fn pending_revocations(&self) -> Vec<(String, Option<u64>)> {
        self.unpaired_ids.iter().map(|id| (id.clone(), self.unpaired_at.get(id).copied())).collect()
    }

    /// 又配对上的设备不再算取消配对过的。
    pub fn forget_unpaired(&mut self, devices: &[peerlink::Device]) {
        let paired = |id: &String| devices.iter().any(|d| d.id.to_string() == *id || d.controller_id.is_some_and(|c| c.to_string() == *id));
        self.unpaired_ids.retain(|id| !paired(id));
        self.unpaired_at.retain(|id, _| !paired(id));
    }
}

/// 关掉“临时连接需要确认”时临时连接码的有效期：这时拿到码就能直接控制本机，不能长期有效。
const UNCONFIRMED_CODE_SECS: u64 = 3600;

/// 见 [`UiState::ensure_temp_code`]；系统服务那边存在自己的文件里，也用这个。
pub fn ensure_temp_code(
    slot: &mut Option<TempCodeState>,
    rotation: TempCodeRotation,
    require_confirm: bool,
) -> (peerlink::code::ShortCode, bool) {
    let expired = |st: &TempCodeState| {
        let age = now_unix_secs().saturating_sub(st.created_at);
        (rotation == TempCodeRotation::Daily && age >= 24 * 3600) || (!require_confirm && age >= UNCONFIRMED_CODE_SECS)
    };
    if let Some(st) = slot.as_ref()
        && !expired(st)
        && let Ok(code) = peerlink::code::ShortCode::parse(&st.code)
    {
        return (code, false);
    }
    (rotate_temp_code(slot), true)
}

pub fn rotate_temp_code(slot: &mut Option<TempCodeState>) -> peerlink::code::ShortCode {
    let code = peerlink::code::ShortCode::generate();
    *slot = Some(TempCodeState { code: code.as_str().to_string(), created_at: now_unix_secs() });
    code
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn mac_host_and_input_require_an_explicit_opt_in() {
        let old: AppSettings = serde_json::from_str("{}").unwrap();
        assert!(!old.allow_host && !old.mac_allow_input && !old.mac_share_audio && old.temp_require_confirm);
        assert!(!AppSettings::default().host_config().enabled);
        let legacy: AppSettings = serde_json::from_str(r#"{"allow_host":true,"prevent_sleep":true}"#).unwrap();
        assert!(!legacy.allow_host && !legacy.mac_allow_input && !legacy.mac_keep_awake);
        let view: AppSettings = serde_json::from_str(r#"{"mac_allow_host":true}"#).unwrap();
        assert!(view.host_config().enabled && !view.host_config().mac_allow_input);
        assert!(!view.mac_share_audio);
        let audio: AppSettings = serde_json::from_str(r#"{"mac_share_audio":true}"#).unwrap();
        assert!(audio.mac_share_audio && !audio.mac_allow_input && !audio.allow_host);
    }

    #[test]
    fn ui_state_roundtrip_and_history() {
        let dir = std::env::temp_dir().join(format!("ggyc-ui-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut state = UiState::default();

        state.remember_link("dev-1", RouteKind::WanDirect, Some(14.5), 2, now_unix_secs());
        state.save(&dir).unwrap();

        let loaded = UiState::load(&dir).unwrap();
        // 连接记录不保存，只留下设备页用的“上次线路和延迟”
        assert!(!fs::read_to_string(UiState::file_path(&dir)).unwrap().contains("records"));
        assert_eq!(loaded.device_meta["dev-1"].last_punch_rounds, Some(2));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_code_rotates_by_setting() {
        let mut state = UiState::default();
        let (first, fresh) = state.ensure_temp_code();
        assert!(fresh);
        assert_eq!(state.ensure_temp_code(), (first.clone(), false));

        // 按“每天换”：过了 24 小时就换
        state.settings.temp_code_rotation = TempCodeRotation::Daily;
        state.temp_code.as_mut().unwrap().created_at -= 25 * 3600;
        let (second, fresh) = state.ensure_temp_code();
        assert!(fresh);
        assert_ne!(second, first);

        // 手动：再旧也不换
        state.settings.temp_code_rotation = TempCodeRotation::Manual;
        state.temp_code.as_mut().unwrap().created_at = 0;
        assert_eq!(state.ensure_temp_code(), (second, false));
    }

    /// 关掉确认时，拿到码就能直接控制本机：码 1 小时过期，连过一次就换，和换码设置无关。
    #[test]
    fn without_confirmation_a_temp_code_expires_and_is_retired_after_use() {
        for rotation in [TempCodeRotation::EachSession, TempCodeRotation::Daily, TempCodeRotation::Manual] {
            let mut state = UiState::default();
            state.settings.temp_code_rotation = rotation;
            let (first, _) = state.ensure_temp_code();
            // 开着确认时照旧
            state.temp_code.as_mut().unwrap().created_at -= 3601;
            assert_eq!(state.ensure_temp_code(), (first.clone(), false), "{rotation:?}");

            state.settings.temp_require_confirm = false;
            let (second, fresh) = state.ensure_temp_code();
            assert!(fresh && second != first, "{rotation:?}");
            state.temp_code.as_mut().unwrap().created_at -= 3500;
            assert_eq!(state.ensure_temp_code(), (second, false), "{rotation:?}");

            let mut config = state.settings.host_config();
            assert!(config.retires_temp_code_after_use(), "{rotation:?}");
            config.temp_require_confirm = true;
            assert_eq!(config.retires_temp_code_after_use(), rotation == TempCodeRotation::EachSession);
        }
    }

    #[test]
    fn unpaired_ids_are_remembered_and_forgotten() {
        let key = || peerlink::code::ShortCode::generate().endpoint_id(peerlink::code::CodeKind::Pair);
        let (host, ctrl, other) = (key(), key(), key());
        let dev = peerlink::Device { name: "pc".into(), id: host, controller_id: Some(ctrl), known_host_id: None, paired_at_ns: 0, platform: None, files: false };
        let mut state = UiState::default();
        state.remember_unpaired(&dev, 7);
        state.remember_unpaired(&dev, 5);
        assert_eq!(state.unpaired_ids, vec![host.to_string(), ctrl.to_string()]);
        assert_eq!(state.pending_revocations(), vec![(host.to_string(), Some(7)), (ctrl.to_string(), Some(7))]);
        // 别的设备不影响；重新配对（按任一身份）后去掉
        let other_dev = peerlink::Device { name: "x".into(), id: other, controller_id: None, known_host_id: None, paired_at_ns: 0, platform: None, files: false };
        state.forget_unpaired(std::slice::from_ref(&other_dev));
        assert_eq!(state.unpaired_ids.len(), 2);
        let again = peerlink::Device { name: "pc".into(), id: key(), controller_id: Some(ctrl), known_host_id: None, paired_at_ns: 0, platform: None, files: false };
        state.forget_unpaired(&[again]);
        assert_eq!(state.unpaired_ids, vec![host.to_string()]);
        assert!(!state.unpaired_at.contains_key(&ctrl.to_string()));
        // 旧版本记下的没有时间
        state.unpaired_ids.push(other.to_string());
        assert_eq!(state.pending_revocations()[1], (other.to_string(), None));
        state.clear_unpaired(&[other.to_string()]);
        // 超过旧版本的 64 条上限也不丢
        for _ in 0..100 {
            state.remember_unpaired(&peerlink::Device { name: "y".into(), id: key(), controller_id: None, known_host_id: None, paired_at_ns: 0, platform: None, files: false }, 1);
        }
        assert_eq!(state.unpaired_ids.len(), 101);
        assert_eq!(state.unpaired_ids[0], host.to_string(), "未确认的撤销不能因超过 64 条被丢弃");
    }

    /// 旧版本存下的文件：缺的字段按默认值，已经删掉的字段忽略。
    #[test]
    fn files_written_by_older_versions_still_load() {
        let json = |v: &AppSettings| serde_json::to_value(v).unwrap();
        assert_eq!(json(&serde_json::from_str("{}").unwrap()), json(&AppSettings::default()));
        assert_eq!(serde_json::from_str::<ConnectionPreset>("{}").unwrap(), ConnectionPreset::default());
        assert_eq!(serde_json::from_str::<HostConfig>("{}").unwrap(), HostConfig::default());
        let old = r#"{
            "settings": {"auto_start": true, "adaptive_bitrate": true, "mac_command_key": "Win",
                         "show_controlled_banner": true, "default_preset": {"fps": 120}},
            "records": [{"id": 1, "target_key": "dev", "target_name": "pc", "started_at": 1,
                         "duration_secs": 2, "profile_label": "p", "ok": false}],
            "next_record_id": 2,
            "lan_history": ["192.168.1.2"],
            "device_meta": {"dev": {"last_rtt_ms": 3.5}}
        }"#;
        let state: UiState = serde_json::from_str(old).unwrap();
        let s = &state.settings;
        assert!(s.auto_start && s.prevent_sleep && s.minimize_to_tray && s.temp_require_confirm);
        assert_eq!((s.host_monitor, s.host_port), (-1, crate::DEFAULT_HOST_PORT));
        assert_eq!(s.default_preset, ConnectionPreset { fps: 120, ..Default::default() });
        assert_eq!(state.device_meta["dev"].last_rtt_ms, Some(3.5));
    }

    #[test]
    fn automatic_resolution_is_on_for_settings_saved_before_it_existed() {
        let old: ConnectionPreset = serde_json::from_str(r#"{"follow_host_resolution":false,"height":2160}"#).unwrap();
        assert!(old.auto_resolution);
        let off = ConnectionPreset { auto_resolution: false, ..old };
        assert_eq!(serde_json::from_str::<ConnectionPreset>(&serde_json::to_string(&off).unwrap()).unwrap(), off);
    }

    #[test]
    fn shortcut_prefix_defaults_for_legacy_state_and_roundtrips() {
        let legacy: AppSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(legacy.shortcut_prefix, ShortcutPrefix::CtrlLeftAlt);

        let mut settings = AppSettings::default();
        settings.shortcut_prefix = ShortcutPrefix::CtrlAltShift;
        let json = serde_json::to_string(&settings).unwrap();
        let restored: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.shortcut_prefix, ShortcutPrefix::CtrlAltShift);
    }
}
