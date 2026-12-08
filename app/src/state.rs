//! 桌面界面的持久化状态：设置、设备预设、最近局域网地址与历史连接记录。
//!
//! 保存在 `peerlink::Store::dir()` 下的 `ui-state.json`，与 `devices.json` 同目录。

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use stream_client::RouteKind;
use stream_proto::{Codec, Quality, VideoProfile};

const MAX_LAN_HISTORY: usize = 12;
const MAX_SESSION_RECORDS: usize = 60;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionPreset {
    #[serde(default = "default_true")]
    pub follow_host_resolution: bool,
    #[serde(default = "default_height")]
    pub height: u16,
    #[serde(default = "default_fps")]
    pub fps: u8,
    #[serde(default = "default_quality")]
    pub quality: Quality,
    #[serde(default)]
    pub codec: Option<Codec>,
    #[serde(default = "default_true")]
    pub audio: bool,
}

fn default_true() -> bool {
    true
}
fn default_height() -> u16 {
    1080
}
fn default_fps() -> u8 {
    60
}
fn default_quality() -> Quality {
    Quality::Standard
}
fn default_host_monitor() -> i32 {
    -1
}
fn default_host_port() -> u16 {
    50680
}
fn default_mac_cmd() -> String {
    "Win".to_string()
}

impl Default for ConnectionPreset {
    fn default() -> Self {
        Self {
            follow_host_resolution: true,
            height: 1080,
            fps: 60,
            quality: Quality::Standard,
            codec: None,
            audio: true,
        }
    }
}

impl ConnectionPreset {
    pub fn resolution_label(&self) -> &'static str {
        if self.follow_host_resolution {
            "跟随对方屏幕"
        } else {
            match self.height {
                720 => "720p",
                1080 => "1080p",
                1440 => "2K",
                2160 => "4K",
                _ => "1080p",
            }
        }
    }

    pub fn codec_label(&self) -> &'static str {
        match self.codec {
            None => "自动",
            Some(c) => c.label(),
        }
    }

    pub fn summary_label(&self) -> String {
        format!(
            "{} · {} fps · {} · {}",
            self.resolution_label(),
            self.fps,
            self.quality.label(),
            self.codec_label()
        )
    }

    pub fn to_video_profile(&self) -> VideoProfile {
        VideoProfile {
            height: match self.height {
                720 | 1080 | 1440 | 2160 => self.height,
                _ => 1080,
            },
            fps: match self.fps {
                30 | 60 | 90 => self.fps,
                _ => 60,
            },
            quality: self.quality,
            codec: self.codec.unwrap_or(Codec::H264),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    // 常规
    #[serde(default)]
    pub auto_start: bool,
    #[serde(default = "default_true")]
    pub prevent_sleep: bool,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,

    // 画面和声音
    #[serde(default)]
    pub default_preset: ConnectionPreset,
    #[serde(default)]
    pub adaptive_bitrate: bool,

    // 键盘
    #[serde(default = "default_mac_cmd")]
    pub mac_command_key: String,

    // 安全
    #[serde(default = "default_true")]
    pub show_controlled_banner: bool,
    /// 无人操作自动断开分钟数；0 表示关闭。
    #[serde(default)]
    pub idle_disconnect_mins: u32,

    // 本机被控配置
    #[serde(default = "default_true")]
    pub allow_host: bool,
    #[serde(default = "default_host_monitor")]
    pub host_monitor: i32,
    #[serde(default = "default_host_port")]
    pub host_port: u16,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            auto_start: false,
            prevent_sleep: true,
            minimize_to_tray: true,
            default_preset: ConnectionPreset::default(),
            adaptive_bitrate: false,
            mac_command_key: default_mac_cmd(),
            show_controlled_banner: true,
            idle_disconnect_mins: 0,
            allow_host: cfg!(target_os = "windows"),
            host_monitor: -1,
            host_port: 50680,
        }
    }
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LanHistoryEntry {
    pub addr: String,
    #[serde(default)]
    pub last_used_at: u64,
    #[serde(default)]
    pub last_rtt_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: u64,
    /// 设备 ID 字符串，或 `lan:<addr>`
    pub target_key: String,
    pub target_name: String,
    pub started_at: u64,
    pub duration_secs: u64,
    pub profile_label: String,
    #[serde(default)]
    pub route_kind: Option<RouteKind>,
    #[serde(default)]
    pub rtt_ms: Option<f64>,
    #[serde(default)]
    pub cap_to_dec_ms: Option<f64>,
    #[serde(default)]
    pub net_loss_pct: Option<f64>,
    #[serde(default)]
    pub punch_rounds: Option<u32>,
    pub ok: bool,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UiState {
    #[serde(default)]
    pub settings: AppSettings,
    #[serde(default)]
    pub device_meta: HashMap<String, DeviceMeta>,
    #[serde(default)]
    pub lan_history: Vec<LanHistoryEntry>,
    #[serde(default)]
    pub records: Vec<SessionRecord>,
    #[serde(default)]
    pub next_record_id: u64,
}

impl UiState {
    pub fn file_path(store_dir: &Path) -> PathBuf {
        store_dir.join("ui-state.json")
    }

    pub fn load(store_dir: &Path) -> Self {
        let path = Self::file_path(store_dir);
        fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, store_dir: &Path) -> Result<()> {
        let path = Self::file_path(store_dir);
        let tmp = store_dir.join("ui-state.json.tmp");
        let data = serde_json::to_vec_pretty(self).context("序列化界面状态失败")?;
        fs::write(&tmp, &data).with_context(|| format!("写入 {} 失败", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("替换 {} 失败", path.display()))?;
        Ok(())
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

    pub fn touch_lan_history(&mut self, addr: &str, rtt_ms: Option<f64>) {
        let trimmed = addr.trim();
        if trimmed.is_empty() {
            return;
        }
        self.lan_history.retain(|e| !e.addr.eq_ignore_ascii_case(trimmed));
        self.lan_history.insert(
            0,
            LanHistoryEntry {
                addr: trimmed.to_string(),
                last_used_at: now_unix_secs(),
                last_rtt_ms: rtt_ms,
            },
        );
        self.lan_history.truncate(MAX_LAN_HISTORY);
    }

    pub fn remove_lan_history(&mut self, addr: &str) {
        self.lan_history.retain(|e| !e.addr.eq_ignore_ascii_case(addr));
    }

    pub fn push_record(&mut self, mut record: SessionRecord) {
        self.next_record_id = self.next_record_id.saturating_add(1);
        record.id = self.next_record_id;
        if let Some(meta) = self.device_meta.get_mut(&record.target_key) {
            if record.ok {
                meta.last_route = record.route_kind;
                meta.last_rtt_ms = record.rtt_ms;
                meta.last_punch_rounds = record.punch_rounds;
                meta.last_connected_at = Some(record.started_at);
            }
        } else if !record.target_key.starts_with("lan:") && record.ok {
            self.device_meta.insert(
                record.target_key.clone(),
                DeviceMeta {
                    preset: None,
                    last_route: record.route_kind,
                    last_rtt_ms: record.rtt_ms,
                    last_punch_rounds: record.punch_rounds,
                    last_connected_at: Some(record.started_at),
                },
            );
        }
        self.records.insert(0, record);
        self.records.truncate(MAX_SESSION_RECORDS);
    }

    pub fn records_for_target(&self, target_key: &str) -> Vec<&SessionRecord> {
        self.records
            .iter()
            .filter(|r| r.target_key == target_key)
            .take(10)
            .collect()
    }
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// 将 Unix 时间戳格式化为简短的本地/相对可读时间。
pub fn format_relative_time(ts: u64) -> String {
    let now = now_unix_secs();
    if ts == 0 || now < ts {
        return "刚刚".to_string();
    }
    let diff = now - ts;
    if diff < 60 {
        "刚刚".to_string()
    } else if diff < 3600 {
        format!("{} 分钟前", diff / 60)
    } else if diff < 86400 {
        format!("{} 小时前", diff / 3600)
    } else {
        format!("{} 天前", diff / 86400)
    }
}

pub fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs} 秒")
    } else if secs < 3600 {
        format!("{} 分 {:02} 秒", secs / 60, secs % 60)
    } else {
        format!("{} 小时 {} 分", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_state_roundtrip_and_history() {
        let dir = std::env::temp_dir().join(format!("ggyc-ui-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut state = UiState::default();
        state.touch_lan_history("192.168.1.10", Some(2.3));
        state.touch_lan_history("192.168.1.20:50680", None);
        state.touch_lan_history("192.168.1.10", Some(1.8));
        assert_eq!(state.lan_history.len(), 2);
        assert_eq!(state.lan_history[0].addr, "192.168.1.10");

        state.push_record(SessionRecord {
            id: 0,
            target_key: "dev-1".into(),
            target_name: "书房电脑".into(),
            started_at: now_unix_secs(),
            duration_secs: 125,
            profile_label: "1080p 60 fps · 标准 · HEVC".into(),
            route_kind: Some(RouteKind::WanDirect),
            rtt_ms: Some(14.5),
            cap_to_dec_ms: Some(18.2),
            net_loss_pct: Some(0.0),
            punch_rounds: Some(2),
            ok: true,
            detail: "ok".into(),
        });
        state.save(&dir).unwrap();

        let loaded = UiState::load(&dir);
        assert_eq!(loaded.lan_history.len(), 2);
        assert_eq!(loaded.records.len(), 1);
        assert_eq!(loaded.device_meta["dev-1"].last_punch_rounds, Some(2));
        let _ = fs::remove_dir_all(&dir);
    }
}
