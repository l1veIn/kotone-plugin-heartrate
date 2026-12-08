//! 心率插件的数据模型、配置与状态快照定义。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HeartZone {
    Unknown,
    Calm,
    Focused,
    Adrenaline,
    High,
}

impl HeartZone {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Calm => "calm",
            Self::Focused => "focused",
            Self::Adrenaline => "adrenaline",
            Self::High => "high",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HeartSample {
    pub bpm: u16,
    pub timestamp_ms: i64,
    pub at: String,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BleDeviceInfo {
    pub device_id: String,
    pub name: String,
    pub address: String,
    pub rssi: Option<i16>,
    pub paired: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginConfig {
    pub ble_device_id: String,
    pub auto_connect: bool,
    pub http_enabled: bool,
    pub http_port: u16,
    pub http_token: Option<String>,
    pub baseline_bpm: u16,
    pub spike_delta_threshold: u16,
    pub high_bpm_threshold: u16,
    pub high_sustained_seconds: u64,
}

impl Default for PluginConfig {
    fn default() -> Self {
        Self {
            ble_device_id: String::new(),
            auto_connect: true,
            http_enabled: true,
            http_port: 17830,
            http_token: None,
            baseline_bpm: 72,
            spike_delta_threshold: 15,
            high_bpm_threshold: 125,
            high_sustained_seconds: 15,
        }
    }
}

impl PluginConfig {
    pub fn apply_kotone_settings(
        &mut self,
        values: Option<&Map<String, Value>>,
        token_update: Option<Option<String>>,
    ) {
        if let Some(map) = values {
            if let Some(id) = map.get("ble_device_id").and_then(Value::as_str) {
                self.ble_device_id = id.trim().to_string();
            }
            if let Some(b) = map.get("auto_connect").and_then(Value::as_bool) {
                self.auto_connect = b;
            }
            if let Some(b) = map.get("http_enabled").and_then(Value::as_bool) {
                self.http_enabled = b;
            }
            if let Some(n) = map.get("http_port").and_then(Value::as_u64) {
                self.http_port = n.clamp(1024, 65535) as u16;
            }
            if let Some(n) = map.get("baseline_bpm").and_then(Value::as_u64) {
                self.baseline_bpm = n.clamp(40, 130) as u16;
            }
            if let Some(n) = map.get("spike_delta_threshold").and_then(Value::as_u64) {
                self.spike_delta_threshold = n.clamp(5, 60) as u16;
            }
            if let Some(n) = map.get("high_bpm_threshold").and_then(Value::as_u64) {
                self.high_bpm_threshold = n.clamp(80, 210) as u16;
            }
            if let Some(n) = map.get("high_sustained_seconds").and_then(Value::as_u64) {
                self.high_sustained_seconds = n.clamp(3, 300);
            }
        }
        if let Some(tok) = token_update {
            self.http_token = tok.and_then(|s| {
                let t = s.trim().to_string();
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            });
        }
    }
}

/// Kotone 共享状态表 `[state]` 字段集合（严格对齐 `plugin.toml`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SharedHeartState {
    pub connected: bool,
    pub source: Option<String>,
    pub device_name: Option<String>,
    pub bpm: Option<u16>,
    pub baseline_bpm: u16,
    pub delta10s: i32,
    pub zone: HeartZone,
    pub high_duration_seconds: u64,
    pub last_sample_at: Option<String>,
    pub http_endpoint: Option<String>,
    pub last_error: Option<String>,
}

/// 供 MCP 工具与前端仪表盘使用的完整快照。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct HeartStatusSnapshot {
    pub connected: bool,
    pub source: Option<String>,
    pub device_name: Option<String>,
    pub bpm: Option<u16>,
    pub baseline_bpm: u16,
    pub delta10s: i32,
    pub zone: HeartZone,
    pub high_duration_seconds: u64,
    pub last_sample_at: Option<String>,
    pub http_endpoint: Option<String>,
    pub last_error: Option<String>,
    pub bound_device_id: String,
    pub auto_connect: bool,
    pub http_enabled: bool,
    pub http_port: u16,
    pub http_token_configured: bool,
    pub spike_delta_threshold: u16,
    pub high_bpm_threshold: u16,
    pub high_sustained_seconds: u64,
    pub history: Vec<HeartSample>,
    pub scanned_devices: Vec<BleDeviceInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeartEvent {
    Spike {
        bpm: u16,
        delta10s: i32,
        baseline_bpm: u16,
        zone: HeartZone,
        source: String,
    },
    HighSustained {
        bpm: u16,
        duration_seconds: u64,
        baseline_bpm: u16,
        zone: HeartZone,
        source: String,
    },
    Recovered {
        bpm: u16,
        peak_bpm: u16,
        baseline_bpm: u16,
        source: String,
    },
}

impl HeartEvent {
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::Spike { .. } => "heartrate.spike",
            Self::HighSustained { .. } => "heartrate.high_sustained",
            Self::Recovered { .. } => "heartrate.recovered",
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Spike {
                bpm,
                delta10s,
                baseline_bpm,
                zone,
                source,
            } => serde_json::json!({
                "bpm": bpm,
                "delta10s": delta10s,
                "baselineBpm": baseline_bpm,
                "zone": zone.as_str(),
                "source": source,
            }),
            Self::HighSustained {
                bpm,
                duration_seconds,
                baseline_bpm,
                zone,
                source,
            } => serde_json::json!({
                "bpm": bpm,
                "durationSeconds": duration_seconds,
                "baselineBpm": baseline_bpm,
                "zone": zone.as_str(),
                "source": source,
            }),
            Self::Recovered {
                bpm,
                peak_bpm,
                baseline_bpm,
                source,
            } => serde_json::json!({
                "bpm": bpm,
                "peakBpm": peak_bpm,
                "baselineBpm": baseline_bpm,
                "source": source,
            }),
        }
    }
}
