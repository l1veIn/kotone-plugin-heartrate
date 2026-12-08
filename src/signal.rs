//! 心率信号处理引擎：区间分级、10 秒涨跌计算、历史环形缓冲及骤升/持续高心率/回落状态机。

use std::collections::VecDeque;

use crate::model::{HeartEvent, HeartSample, HeartZone, PluginConfig};

pub const MAX_HISTORY_SAMPLES: usize = 120;
pub const DELTA_WINDOW_MS: i64 = 10_000;
pub const SPIKE_COOLDOWN_MS: i64 = 20_000;
pub const HIGH_SUSTAINED_COOLDOWN_MS: i64 = 60_000;
pub const DEFAULT_ELEVATED_ENTER_MS: i64 = 3_000;
pub const DEFAULT_RECOVERY_SETTLE_MS: i64 = 3_000;
const HIGH_HYSTERESIS_BPM: u16 = 3;

pub fn classify_zone(bpm: u16, baseline_bpm: u16, high_bpm_threshold: u16) -> HeartZone {
    if bpm >= high_bpm_threshold || bpm > baseline_bpm.saturating_add(45) {
        HeartZone::High
    } else if bpm > baseline_bpm.saturating_add(25) {
        HeartZone::Adrenaline
    } else if bpm > baseline_bpm.saturating_add(10) {
        HeartZone::Focused
    } else {
        HeartZone::Calm
    }
}

#[derive(Debug, Clone)]
pub struct SignalTracker {
    history: VecDeque<HeartSample>,
    current_bpm: Option<u16>,
    current_zone: HeartZone,
    delta10s: i32,
    high_duration_seconds: u64,
    last_sample_at: Option<String>,
    last_sample_ms: Option<i64>,

    last_spike_ms: Option<i64>,
    high_since_ms: Option<i64>,
    last_high_sustained_ms: Option<i64>,

    elevated_since_ms: Option<i64>,
    in_elevated_episode: bool,
    peak_bpm: Option<u16>,
    recovery_since_ms: Option<i64>,

    elevated_enter_ms: i64,
    recovery_settle_ms: i64,
}

impl Default for SignalTracker {
    fn default() -> Self {
        Self::with_windows(DEFAULT_ELEVATED_ENTER_MS, DEFAULT_RECOVERY_SETTLE_MS)
    }
}

impl SignalTracker {
    pub fn with_windows(elevated_enter_ms: i64, recovery_settle_ms: i64) -> Self {
        Self {
            history: VecDeque::with_capacity(MAX_HISTORY_SAMPLES),
            current_bpm: None,
            current_zone: HeartZone::Unknown,
            delta10s: 0,
            high_duration_seconds: 0,
            last_sample_at: None,
            last_sample_ms: None,
            last_spike_ms: None,
            high_since_ms: None,
            last_high_sustained_ms: None,
            elevated_since_ms: None,
            in_elevated_episode: false,
            peak_bpm: None,
            recovery_since_ms: None,
            elevated_enter_ms,
            recovery_settle_ms,
        }
    }

    pub fn current_bpm(&self) -> Option<u16> {
        self.current_bpm
    }

    pub fn current_zone(&self) -> HeartZone {
        self.current_zone
    }

    pub fn delta10s(&self) -> i32 {
        self.delta10s
    }

    pub fn high_duration_seconds(&self) -> u64 {
        self.high_duration_seconds
    }

    pub fn last_sample_at(&self) -> Option<&str> {
        self.last_sample_at.as_deref()
    }

    pub fn last_sample_ms(&self) -> Option<i64> {
        self.last_sample_ms
    }

    pub fn history(&self) -> Vec<HeartSample> {
        self.history.iter().cloned().collect()
    }

    /// 根据当前或近期样本计算建议校准的静息基线。
    pub fn suggested_baseline(&self) -> Option<u16> {
        let current = self.current_bpm?;
        let now_ms = self.last_sample_ms.unwrap_or(0);
        let recent: Vec<u32> = self
            .history
            .iter()
            .rev()
            .take(10)
            .filter(|s| now_ms - s.timestamp_ms <= 30_000)
            .map(|s| u32::from(s.bpm))
            .collect();
        let avg = if recent.is_empty() {
            current
        } else {
            (recent.iter().sum::<u32>() / recent.len() as u32) as u16
        };
        Some(avg.clamp(40, 130))
    }

    /// 基线或阈值变化时立即重算当前区间分类。
    pub fn reclassify(&mut self, cfg: &PluginConfig) {
        if let Some(bpm) = self.current_bpm {
            self.current_zone = classify_zone(bpm, cfg.baseline_bpm, cfg.high_bpm_threshold);
        }
    }

    pub fn record_sample(
        &mut self,
        bpm: u16,
        source: &str,
        now_ms: i64,
        now_iso: &str,
        cfg: &PluginConfig,
    ) -> Vec<HeartEvent> {
        let mut events = Vec::new();

        // 计算 10 秒窗口涨幅（与窗口内此前最低样本比较）
        let prior_min = self
            .history
            .iter()
            .filter(|s| s.timestamp_ms <= now_ms && now_ms - s.timestamp_ms <= DELTA_WINDOW_MS)
            .map(|s| s.bpm)
            .min();
        self.delta10s = match prior_min {
            Some(min_bpm) => i32::from(bpm) - i32::from(min_bpm),
            None => 0,
        };

        if self.history.len() >= MAX_HISTORY_SAMPLES {
            self.history.pop_front();
        }
        self.history.push_back(HeartSample {
            bpm,
            timestamp_ms: now_ms,
            at: now_iso.to_string(),
            source: source.to_string(),
        });

        let zone = classify_zone(bpm, cfg.baseline_bpm, cfg.high_bpm_threshold);
        self.current_bpm = Some(bpm);
        self.current_zone = zone;
        self.last_sample_at = Some(now_iso.to_string());
        self.last_sample_ms = Some(now_ms);

        // 1. heartrate.spike（10 秒骤升 + 20 秒冷却）
        if self.delta10s >= i32::from(cfg.spike_delta_threshold)
            && self
                .last_spike_ms
                .is_none_or(|last| now_ms - last >= SPIKE_COOLDOWN_MS)
        {
            self.last_spike_ms = Some(now_ms);
            events.push(HeartEvent::Spike {
                bpm,
                delta10s: self.delta10s,
                baseline_bpm: cfg.baseline_bpm,
                zone,
                source: source.to_string(),
            });
        }

        // 2. heartrate.high_sustained（持续高于高心率阈值，带 3 BPM 迟滞回差 + 60 秒冷却）
        let exit_high_threshold = cfg.high_bpm_threshold.saturating_sub(HIGH_HYSTERESIS_BPM);
        if bpm >= cfg.high_bpm_threshold
            || (self.high_since_ms.is_some() && bpm >= exit_high_threshold)
        {
            let start = *self.high_since_ms.get_or_insert(now_ms);
            let dur_secs = ((now_ms - start).max(0) / 1000) as u64;
            self.high_duration_seconds = dur_secs;
            if bpm >= cfg.high_bpm_threshold
                && dur_secs >= cfg.high_sustained_seconds
                && self
                    .last_high_sustained_ms
                    .is_none_or(|last| now_ms - last >= HIGH_SUSTAINED_COOLDOWN_MS)
            {
                self.last_high_sustained_ms = Some(now_ms);
                self.in_elevated_episode = true;
                self.peak_bpm = Some(self.peak_bpm.unwrap_or(bpm).max(bpm));
                events.push(HeartEvent::HighSustained {
                    bpm,
                    duration_seconds: dur_secs,
                    baseline_bpm: cfg.baseline_bpm,
                    zone,
                    source: source.to_string(),
                });
            }
        } else {
            self.high_since_ms = None;
            self.high_duration_seconds = 0;
        }

        // 3. heartrate.recovered（进入肾上腺素/高心率阶段后回落至 baseline + 12 并稳定）
        let recover_ceiling = cfg.baseline_bpm.saturating_add(12);
        if matches!(zone, HeartZone::Adrenaline | HeartZone::High) {
            let elev_start = *self.elevated_since_ms.get_or_insert(now_ms);
            self.peak_bpm = Some(self.peak_bpm.unwrap_or(bpm).max(bpm));
            self.recovery_since_ms = None;
            if now_ms - elev_start >= self.elevated_enter_ms {
                self.in_elevated_episode = true;
            }
        } else if bpm <= recover_ceiling {
            if self.in_elevated_episode {
                let rec_start = *self.recovery_since_ms.get_or_insert(now_ms);
                if now_ms - rec_start >= self.recovery_settle_ms {
                    let peak = self.peak_bpm.unwrap_or(bpm).max(bpm);
                    events.push(HeartEvent::Recovered {
                        bpm,
                        peak_bpm: peak,
                        baseline_bpm: cfg.baseline_bpm,
                        source: source.to_string(),
                    });
                    self.in_elevated_episode = false;
                    self.elevated_since_ms = None;
                    self.peak_bpm = None;
                    self.recovery_since_ms = None;
                }
            } else {
                self.elevated_since_ms = None;
                self.peak_bpm = None;
                self.recovery_since_ms = None;
            }
        } else {
            // 介于 baseline + 13 到 baseline + 25 之间：尚未完全平复，重置回落计时器
            self.recovery_since_ms = None;
            if !self.in_elevated_episode {
                self.elevated_since_ms = None;
                self.peak_bpm = None;
            }
        }

        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> PluginConfig {
        PluginConfig {
            baseline_bpm: 72,
            spike_delta_threshold: 15,
            high_bpm_threshold: 125,
            high_sustained_seconds: 15,
            ..PluginConfig::default()
        }
    }

    #[test]
    fn zone_classification_matches_thresholds() {
        let cfg = test_cfg();
        assert_eq!(
            classify_zone(72, cfg.baseline_bpm, cfg.high_bpm_threshold),
            HeartZone::Calm
        );
        assert_eq!(
            classify_zone(82, cfg.baseline_bpm, cfg.high_bpm_threshold),
            HeartZone::Calm
        );
        assert_eq!(
            classify_zone(83, cfg.baseline_bpm, cfg.high_bpm_threshold),
            HeartZone::Focused
        );
        assert_eq!(
            classify_zone(97, cfg.baseline_bpm, cfg.high_bpm_threshold),
            HeartZone::Focused
        );
        assert_eq!(
            classify_zone(98, cfg.baseline_bpm, cfg.high_bpm_threshold),
            HeartZone::Adrenaline
        );
        assert_eq!(
            classify_zone(117, cfg.baseline_bpm, cfg.high_bpm_threshold),
            HeartZone::Adrenaline
        );
        assert_eq!(
            classify_zone(118, cfg.baseline_bpm, cfg.high_bpm_threshold),
            HeartZone::High
        );
        // 高心率阈值优先判定（即使 baseline 较高）
        assert_eq!(classify_zone(120, 95, 120), HeartZone::High);
    }

    #[test]
    fn spike_high_sustained_and_recovered_state_machine() {
        let cfg = test_cfg();
        let mut tracker = SignalTracker::default();

        // 1. 正常基线读数
        let e1 = tracker.record_sample(74, "ble", 1_000, "2026-12-08T08:00:01Z", &cfg);
        assert!(e1.is_empty());
        assert_eq!(tracker.delta10s(), 0);
        assert_eq!(tracker.current_zone(), HeartZone::Calm);

        // 2. 2 秒后心率骤升到 130 (+56 BPM) -> 触发 spike
        let e2 = tracker.record_sample(130, "ble", 3_000, "2026-12-08T08:00:03Z", &cfg);
        assert_eq!(e2.len(), 1);
        assert!(matches!(
            &e2[0],
            HeartEvent::Spike {
                bpm: 130,
                delta10s: 56,
                zone: HeartZone::High,
                ..
            }
        ));

        // 3. 持续处于高心率（5s 后还在冷却且未满 15s）
        let e3 = tracker.record_sample(140, "ble", 8_000, "2026-12-08T08:00:08Z", &cfg);
        assert!(e3.is_empty());
        assert_eq!(tracker.high_duration_seconds(), 5);

        // 4. 连续 15s 后（3_000 + 15_000 = 18_000）触发 high_sustained
        let e4 = tracker.record_sample(142, "ble", 18_000, "2026-12-08T08:00:18Z", &cfg);
        assert_eq!(e4.len(), 1);
        assert!(matches!(
            &e4[0],
            HeartEvent::HighSustained {
                bpm: 142,
                duration_seconds: 15,
                ..
            }
        ));

        // 5. 开始回落至 baseline + 12 (84) 以下，进入平复窗口
        let e5 = tracker.record_sample(80, "ble", 20_000, "2026-12-08T08:00:20Z", &cfg);
        assert!(e5.is_empty());
        assert_eq!(tracker.high_duration_seconds(), 0);

        // 6. 稳定 3 秒后触发 recovered，peakBpm 为 142
        let e6 = tracker.record_sample(76, "ble", 23_500, "2026-12-08T08:00:23Z", &cfg);
        assert_eq!(e6.len(), 1);
        assert!(matches!(
            &e6[0],
            HeartEvent::Recovered {
                bpm: 76,
                peak_bpm: 142,
                baseline_bpm: 72,
                ..
            }
        ));
    }

    #[test]
    fn history_is_capped_at_120_samples() {
        let cfg = test_cfg();
        let mut tracker = SignalTracker::default();
        for i in 0..150u16 {
            let ts = i64::from(i) * 1000;
            tracker.record_sample(70 + (i % 10), "http", ts, "2026-12-08T08:00:00Z", &cfg);
        }
        assert_eq!(tracker.history().len(), MAX_HISTORY_SAMPLES);
    }

    #[test]
    fn spike_respects_20s_cooldown() {
        let cfg = test_cfg();
        let mut tracker = SignalTracker::default();
        tracker.record_sample(70, "http", 1_000, "t1", &cfg);
        let first = tracker.record_sample(95, "http", 2_000, "t2", &cfg);
        assert_eq!(first.len(), 1);

        // 12 秒后先降到 70 再升到 95（在 20s 冷却内不重复触发）
        tracker.record_sample(70, "http", 13_000, "t3", &cfg);
        let second = tracker.record_sample(96, "http", 14_000, "t4", &cfg);
        assert!(second.is_empty());

        // 超过 20 秒（2_000 + 21_000 = 23_000）再次骤升则触发
        tracker.record_sample(72, "http", 22_000, "t5", &cfg);
        let third = tracker.record_sample(98, "http", 23_000, "t6", &cfg);
        assert_eq!(third.len(), 1);
    }
}
