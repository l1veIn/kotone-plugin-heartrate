//! 心率协调引擎：统一管理蓝牙 GATT 会话、本机 HTTP 接收、信号状态机与 Kotone 桥接推送。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, watch};

use crate::ble::{self, BleStreamMsg};
use crate::http::{self, HttpServerHandle};
use crate::model::{
    BleDeviceInfo, HeartEvent, HeartStatusSnapshot, HeartZone, PluginConfig, SharedHeartState,
};
use crate::signal::SignalTracker;

const HTTP_STALE_MS: i64 = 20_000;

pub trait BridgeSink: Send + Sync {
    fn patch_state(&self, patch: Value);
    fn emit_event(&self, event: &str, data: Value);
}

#[derive(Debug)]
struct EngineInner {
    config: PluginConfig,
    tracker: SignalTracker,
    bound_device_id: String,
    manual_disconnected: bool,
    ble_connected: bool,
    active_source: Option<String>,
    active_device_name: Option<String>,
    http_endpoint: Option<String>,
    last_error: Option<String>,
    scanned_devices: Vec<BleDeviceInfo>,
    last_patched_state: Option<SharedHeartState>,
}

pub struct HeartRateEngine {
    inner: Mutex<EngineInner>,
    sink: Mutex<Option<Arc<dyn BridgeSink>>>,
    http_handle: tokio::sync::Mutex<Option<HttpServerHandle>>,
    ble_stop_tx: Mutex<Option<watch::Sender<bool>>>,
    ble_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    stale_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl HeartRateEngine {
    pub fn new(config: PluginConfig) -> Arc<Self> {
        Self::with_tracker(config, SignalTracker::default())
    }

    pub fn with_tracker(config: PluginConfig, tracker: SignalTracker) -> Arc<Self> {
        let bound_device_id = config.ble_device_id.clone();
        Arc::new(Self {
            inner: Mutex::new(EngineInner {
                config,
                tracker,
                bound_device_id,
                manual_disconnected: false,
                ble_connected: false,
                active_source: None,
                active_device_name: None,
                http_endpoint: None,
                last_error: None,
                scanned_devices: Vec::new(),
                last_patched_state: None,
            }),
            sink: Mutex::new(None),
            http_handle: tokio::sync::Mutex::new(None),
            ble_stop_tx: Mutex::new(None),
            ble_task: tokio::sync::Mutex::new(None),
            stale_task: Mutex::new(None),
        })
    }

    pub fn set_sink(&self, sink: Arc<dyn BridgeSink>) {
        *self.sink.lock().unwrap_or_else(|p| p.into_inner()) = Some(sink);
    }

    pub fn clear_sink(&self) {
        *self.sink.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    pub fn config(&self) -> PluginConfig {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .config
            .clone()
    }

    pub fn status_snapshot(&self) -> HeartStatusSnapshot {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::snapshot_from_inner(&guard)
    }

    fn snapshot_from_inner(guard: &EngineInner) -> HeartStatusSnapshot {
        let now_ms = Utc::now().timestamp_millis();
        let connected = Self::compute_connected(guard, now_ms);
        HeartStatusSnapshot {
            connected,
            source: if connected {
                guard.active_source.clone()
            } else {
                None
            },
            device_name: if connected {
                guard.active_device_name.clone()
            } else {
                None
            },
            bpm: guard.tracker.current_bpm(),
            baseline_bpm: guard.config.baseline_bpm,
            delta10s: guard.tracker.delta10s(),
            zone: guard.tracker.current_zone(),
            high_duration_seconds: guard.tracker.high_duration_seconds(),
            last_sample_at: guard.tracker.last_sample_at().map(str::to_string),
            http_endpoint: guard.http_endpoint.clone(),
            last_error: guard.last_error.clone(),
            bound_device_id: guard.bound_device_id.clone(),
            auto_connect: guard.config.auto_connect,
            http_enabled: guard.config.http_enabled,
            http_port: guard.config.http_port,
            http_token_configured: guard
                .config
                .http_token
                .as_deref()
                .is_some_and(|s| !s.is_empty()),
            spike_delta_threshold: guard.config.spike_delta_threshold,
            high_bpm_threshold: guard.config.high_bpm_threshold,
            high_sustained_seconds: guard.config.high_sustained_seconds,
            history: guard.tracker.history(),
            scanned_devices: guard.scanned_devices.clone(),
        }
    }

    fn compute_connected(guard: &EngineInner, now_ms: i64) -> bool {
        if guard.ble_connected {
            return true;
        }
        if let Some(last_ms) = guard.tracker.last_sample_ms() {
            if guard.active_source.as_deref().is_some_and(|s| s != "ble")
                && now_ms - last_ms <= HTTP_STALE_MS
            {
                return true;
            }
        }
        false
    }

    fn shared_state_from_inner(guard: &EngineInner, now_ms: i64) -> SharedHeartState {
        let connected = Self::compute_connected(guard, now_ms);
        SharedHeartState {
            connected,
            source: if connected {
                guard.active_source.clone()
            } else {
                None
            },
            device_name: if connected {
                guard.active_device_name.clone()
            } else {
                None
            },
            bpm: guard.tracker.current_bpm(),
            baseline_bpm: guard.config.baseline_bpm,
            delta10s: guard.tracker.delta10s(),
            zone: guard.tracker.current_zone(),
            high_duration_seconds: guard.tracker.high_duration_seconds(),
            last_sample_at: guard.tracker.last_sample_at().map(str::to_string),
            http_endpoint: guard.http_endpoint.clone(),
            last_error: guard.last_error.clone(),
        }
    }

    fn push_state_if_changed(&self, now_ms: i64) {
        let patch = {
            let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let next = Self::shared_state_from_inner(&guard, now_ms);
            if guard.last_patched_state.as_ref() == Some(&next) {
                None
            } else {
                guard.last_patched_state = Some(next.clone());
                serde_json::to_value(next).ok()
            }
        };
        if let Some(patch_val) = patch {
            if let Some(sink) = self.sink.lock().unwrap_or_else(|p| p.into_inner()).clone() {
                sink.patch_state(patch_val);
            }
        }
    }

    fn emit_events(&self, events: Vec<HeartEvent>) {
        if events.is_empty() {
            return;
        }
        let Some(sink) = self.sink.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
            return;
        };
        for ev in events {
            sink.emit_event(ev.event_name(), ev.to_json());
        }
    }

    pub async fn start_services(self: &Arc<Self>) {
        let http_enabled = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .config
            .http_enabled;
        let has_http = self.http_handle.lock().await.is_some();
        if (http_enabled && !has_http) || (!http_enabled && has_http) {
            self.reconcile_http().await;
        }
        self.ensure_stale_watcher();
        let (bound_id, auto_conn) = {
            let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            (
                g.bound_device_id.clone(),
                g.config.auto_connect && !g.manual_disconnected,
            )
        };
        if auto_conn && !bound_id.is_empty() {
            self.start_ble_loop(bound_id).await;
        }
        self.push_state_if_changed(Utc::now().timestamp_millis());
    }

    pub async fn apply_settings(
        self: &Arc<Self>,
        values: Option<&Map<String, Value>>,
        token_update: Option<Option<String>>,
    ) {
        let (prev_http_enabled, prev_http_port, prev_setting_ble) = {
            let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            (
                g.config.http_enabled,
                g.config.http_port,
                g.config.ble_device_id.clone(),
            )
        };

        let (new_http_enabled, new_http_port, new_setting_ble, auto_conn, need_reconcile_http) = {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            g.config.apply_kotone_settings(values, token_update);
            let cfg_clone = g.config.clone();
            g.tracker.reclassify(&cfg_clone);

            let setting_ble = g.config.ble_device_id.clone();
            if setting_ble != prev_setting_ble {
                g.bound_device_id = setting_ble.clone();
                g.manual_disconnected = false;
            }

            let http_changed =
                g.config.http_enabled != prev_http_enabled || g.config.http_port != prev_http_port;
            (
                g.config.http_enabled,
                g.config.http_port,
                setting_ble,
                g.config.auto_connect,
                http_changed,
            )
        };

        if need_reconcile_http || (new_http_enabled && self.http_handle.lock().await.is_none()) {
            let _ = (new_http_enabled, new_http_port);
            self.reconcile_http().await;
        }

        if new_setting_ble != prev_setting_ble {
            if new_setting_ble.is_empty() {
                self.stop_ble_loop().await;
            } else if auto_conn {
                self.start_ble_loop(new_setting_ble).await;
            }
        }

        self.push_state_if_changed(Utc::now().timestamp_millis());
    }

    async fn reconcile_http(self: &Arc<Self>) {
        let mut handle_guard = self.http_handle.lock().await;
        if let Some(old) = handle_guard.take() {
            old.stop().await;
        }

        let (enabled, port) = {
            let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            (g.config.http_enabled, g.config.http_port)
        };

        if !enabled {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            g.http_endpoint = None;
            return;
        }

        match http::start_http_server(port, self.clone()).await {
            Ok(handle) => {
                let endpoint = format!("http://{}/bpm", handle.local_addr);
                {
                    let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    g.http_endpoint = Some(endpoint);
                    if g.last_error.as_deref().is_some_and(|e| e.contains("HTTP")) {
                        g.last_error = None;
                    }
                }
                *handle_guard = Some(handle);
            }
            Err(err) => {
                let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                g.http_endpoint = None;
                g.last_error = Some(err);
            }
        }
    }

    fn ensure_stale_watcher(self: &Arc<Self>) {
        let mut stale_guard = self.stale_task.lock().unwrap_or_else(|p| p.into_inner());
        if stale_guard.is_some() {
            return;
        }
        let weak = Arc::downgrade(self);
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            loop {
                interval.tick().await;
                let Some(engine) = weak.upgrade() else {
                    break;
                };
                engine.push_state_if_changed(Utc::now().timestamp_millis());
            }
        });
        *stale_guard = Some(handle);
    }

    pub fn record_http_sample(
        &self,
        bpm: u16,
        source: &str,
        device_name: Option<&str>,
    ) -> HeartStatusSnapshot {
        let now = Utc::now();
        let now_ms = now.timestamp_millis();
        let now_iso = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let source_clean = if source.trim().is_empty() {
            "http"
        } else {
            source.trim()
        };

        let (events, snap) = {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let cfg = g.config.clone();
            let events = g
                .tracker
                .record_sample(bpm, source_clean, now_ms, &now_iso, &cfg);
            if !g.ble_connected {
                g.active_source = Some(source_clean.to_string());
                g.active_device_name = Some(
                    device_name
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("HTTP ({source_clean})")),
                );
            }
            let snap = Self::snapshot_from_inner(&g);
            (events, snap)
        };

        self.emit_events(events);
        self.push_state_if_changed(now_ms);
        snap
    }

    pub fn record_ble_sample(&self, bpm: u16, device_name: &str) {
        let now = Utc::now();
        let now_ms = now.timestamp_millis();
        let now_iso = now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);

        let events = {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let cfg = g.config.clone();
            g.ble_connected = true;
            g.active_source = Some("ble".to_string());
            g.active_device_name = Some(device_name.to_string());
            g.last_error = None;
            g.tracker.record_sample(bpm, "ble", now_ms, &now_iso, &cfg)
        };

        self.emit_events(events);
        self.push_state_if_changed(now_ms);
    }

    pub async fn scan_ble(&self, duration_ms: u64) -> HeartStatusSnapshot {
        let devices = ble::scan_ble_hr_devices(duration_ms).await;
        {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            g.scanned_devices = devices;
        }
        self.status_snapshot()
    }

    pub async fn connect_ble(
        self: &Arc<Self>,
        device_id: String,
    ) -> Result<HeartStatusSnapshot, String> {
        let trimmed = device_id.trim().to_string();
        if trimmed.is_empty() {
            return Err("deviceId 不能为空".to_string());
        }

        {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            g.bound_device_id = trimmed.clone();
            g.manual_disconnected = false;
            g.last_error = None;
        }

        self.start_ble_loop(trimmed).await;
        // 给 WinRT 短暂协商时间以便状态及时反映
        tokio::time::sleep(Duration::from_millis(600)).await;
        self.push_state_if_changed(Utc::now().timestamp_millis());
        Ok(self.status_snapshot())
    }

    pub async fn disconnect_ble(&self) -> HeartStatusSnapshot {
        {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            g.manual_disconnected = true;
            g.ble_connected = false;
            if g.active_source.as_deref() == Some("ble") {
                g.active_source = None;
                g.active_device_name = None;
            }
        }
        self.stop_ble_loop().await;
        self.push_state_if_changed(Utc::now().timestamp_millis());
        self.status_snapshot()
    }

    pub fn set_baseline(
        &self,
        explicit_bpm: Option<u16>,
    ) -> Result<(u16, HeartStatusSnapshot), String> {
        let target_bpm = {
            let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            let bpm = match explicit_bpm {
                Some(v) => v.clamp(40, 130),
                None => g.tracker.suggested_baseline().ok_or_else(|| {
                    "当前还没有收到心率样本，无法自动校准静息基线；请先连接心率源或手动指定 bpm（40-130）。".to_string()
                })?,
            };
            g.config.baseline_bpm = bpm;
            let cfg = g.config.clone();
            g.tracker.reclassify(&cfg);
            bpm
        };
        self.push_state_if_changed(Utc::now().timestamp_millis());
        Ok((target_bpm, self.status_snapshot()))
    }

    async fn stop_ble_loop(&self) {
        let stop_tx = self
            .ble_stop_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(tx) = stop_tx {
            let _ = tx.send(true);
        }
        let task = self.ble_task.lock().await.take();
        if let Some(handle) = task {
            handle.abort();
            let _ = handle.await;
        }
    }

    async fn start_ble_loop(self: &Arc<Self>, device_id: String) {
        self.stop_ble_loop().await;

        let (stop_tx, stop_rx) = watch::channel(false);
        *self.ble_stop_tx.lock().unwrap_or_else(|p| p.into_inner()) = Some(stop_tx);

        let engine = self.clone();
        let handle = tokio::spawn(async move {
            let mut backoff_secs = 2u64;
            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let (msg_tx, mut msg_rx) = mpsc::unbounded_channel::<BleStreamMsg>();
                let dev_c = device_id.clone();
                let stop_rx_c = stop_rx.clone();
                let session_handle = tokio::spawn(async move {
                    ble::run_ble_session(dev_c, stop_rx_c, msg_tx).await;
                });

                let mut connected_once = false;
                while let Some(msg) = msg_rx.recv().await {
                    match msg {
                        BleStreamMsg::Connected {
                            device_id: resolved,
                            device_name,
                        } => {
                            connected_once = true;
                            backoff_secs = 2;
                            {
                                let mut g = engine.inner.lock().unwrap_or_else(|p| p.into_inner());
                                g.ble_connected = true;
                                g.bound_device_id = resolved;
                                g.active_source = Some("ble".to_string());
                                g.active_device_name = Some(device_name);
                                g.last_error = None;
                            }
                            engine.push_state_if_changed(Utc::now().timestamp_millis());
                        }
                        BleStreamMsg::Sample { bpm, device_name } => {
                            engine.record_ble_sample(bpm, &device_name);
                        }
                        BleStreamMsg::Disconnected { reason } => {
                            {
                                let mut g = engine.inner.lock().unwrap_or_else(|p| p.into_inner());
                                g.ble_connected = false;
                                if g.active_source.as_deref() == Some("ble") {
                                    g.active_source = None;
                                    g.active_device_name = None;
                                }
                                if let Some(r) = reason {
                                    g.last_error = Some(r);
                                }
                            }
                            engine.push_state_if_changed(Utc::now().timestamp_millis());
                            break;
                        }
                    }
                }
                let _ = session_handle.await;

                let should_retry = {
                    let g = engine.inner.lock().unwrap_or_else(|p| p.into_inner());
                    !*stop_rx.borrow()
                        && g.config.auto_connect
                        && !g.manual_disconnected
                        && !g.bound_device_id.is_empty()
                };
                if !should_retry {
                    break;
                }
                if connected_once {
                    backoff_secs = 2;
                }
                let mut stop_wait = stop_rx.clone();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                    _ = stop_wait.changed() => { break; }
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        });
        *self.ble_task.lock().await = Some(handle);
    }

    pub async fn shutdown(&self) {
        self.stop_ble_loop().await;
        if let Some(handle) = self.http_handle.lock().await.take() {
            handle.stop().await;
        }
        let stale_opt = self
            .stale_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(stale) = stale_opt {
            stale.abort();
            let _ = stale.await;
        }
        self.clear_sink();
    }

    pub fn zone_label(zone: HeartZone) -> &'static str {
        match zone {
            HeartZone::Unknown => "等待信号",
            HeartZone::Calm => "平静",
            HeartZone::Focused => "专注",
            HeartZone::Adrenaline => "肾上腺素",
            HeartZone::High => "高心率",
        }
    }

    pub fn state_json(&self) -> Value {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        serde_json::to_value(Self::shared_state_from_inner(
            &g,
            Utc::now().timestamp_millis(),
        ))
        .unwrap_or_else(|_| json!({}))
    }
}
