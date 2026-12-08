//! MCP 工具实现：`heartrate.status`、`heartrate.scan`、`heartrate.connect`、`heartrate.disconnect`、`heartrate.set_baseline`。

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::engine::HeartRateEngine;
use crate::model::HeartStatusSnapshot;

#[derive(Debug, Clone, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub structured: Value,
}

pub type ToolOutcome = Result<ToolOutput, String>;

pub fn result_to_mcp_json(outcome: ToolOutcome) -> Value {
    match outcome {
        Ok(out) => json!({
            "content": [{"type": "text", "text": out.text}],
            "structuredContent": out.structured,
            "isError": false,
        }),
        Err(msg) => json!({
            "content": [{"type": "text", "text": msg}],
            "isError": true,
        }),
    }
}

pub async fn call(
    engine: &Arc<HeartRateEngine>,
    name: &str,
    args: &Map<String, Value>,
) -> Option<ToolOutcome> {
    Some(match name {
        "heartrate.status" => Ok(format_snapshot(engine.status_snapshot(), None)),
        "heartrate.scan" => {
            let duration_ms = args
                .get("durationMs")
                .and_then(Value::as_u64)
                .unwrap_or(3000)
                .clamp(500, 15_000);
            let snap = engine.scan_ble(duration_ms).await;
            let note = if snap.scanned_devices.is_empty() {
                "扫描完成：暂未发现广播心率服务（0x180D）的低功耗蓝牙设备。若使用 Apple Watch 或手机转发，可直接向本机 HTTP 端口上报。".to_string()
            } else {
                let names: Vec<String> = snap
                    .scanned_devices
                    .iter()
                    .take(5)
                    .map(|d| d.name.clone())
                    .collect();
                format!(
                    "扫描完成：共发现 {} 台低功耗蓝牙心率设备（{}）。",
                    snap.scanned_devices.len(),
                    names.join("、")
                )
            };
            Ok(format_snapshot(snap, Some(note)))
        }
        "heartrate.connect" => {
            let Some(device_id) = args
                .get("deviceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return Some(Err("缺少必填参数 deviceId".to_string()));
            };
            match engine.connect_ble(device_id.to_string()).await {
                Ok(snap) => {
                    let note = if snap.connected && snap.source.as_deref() == Some("ble") {
                        format!(
                            "已连接蓝牙心率设备：{}。",
                            snap.device_name.as_deref().unwrap_or(device_id)
                        )
                    } else if let Some(err) = &snap.last_error {
                        format!("已发起蓝牙连接（当前状态：{err}），后台将按设定继续重连。")
                    } else {
                        format!("正在连接蓝牙心率设备（{device_id}）…")
                    };
                    Ok(format_snapshot(snap, Some(note)))
                }
                Err(err) => Err(err),
            }
        }
        "heartrate.disconnect" => {
            let snap = engine.disconnect_ble().await;
            Ok(format_snapshot(
                snap,
                Some("已断开蓝牙心率设备并暂停后台自动重连。".to_string()),
            ))
        }
        "heartrate.set_baseline" => {
            let explicit = match args.get("bpm") {
                None | Some(Value::Null) => None,
                Some(v) => {
                    let Some(num) = v.as_u64() else {
                        return Some(Err("参数 bpm 必须是 40-130 之间的整数".to_string()));
                    };
                    if !(40..=130).contains(&num) {
                        return Some(Err("参数 bpm 超出允许范围（40-130）".to_string()));
                    }
                    Some(num as u16)
                }
            };
            match engine.set_baseline(explicit) {
                Ok((bpm, snap)) => Ok(format_snapshot(
                    snap,
                    Some(format!("静息基线心率已更新为 {bpm} BPM。")),
                )),
                Err(err) => Err(err),
            }
        }
        _ => return None,
    })
}

fn format_snapshot(snap: HeartStatusSnapshot, prefix_note: Option<String>) -> ToolOutput {
    let summary = if let Some(note) = prefix_note {
        note
    } else if let Some(bpm) = snap.bpm {
        let zone_cn = HeartRateEngine::zone_label(snap.zone);
        let src = snap.source.as_deref().unwrap_or("已缓存");
        let delta_str = if snap.delta10s >= 0 {
            format!("+{}", snap.delta10s)
        } else {
            snap.delta10s.to_string()
        };
        format!(
            "当前心率 {bpm} BPM（区间：{zone_cn}，10秒变化 {delta_str}，基线 {} BPM，来源：{src}）。",
            snap.baseline_bpm
        )
    } else if let Some(ep) = &snap.http_endpoint {
        format!("暂未收到心率样本。可通过蓝牙扫描连接心率带，或向本机 {ep} 上报 BPM。")
    } else {
        "暂未收到心率样本，当前蓝牙与本机 HTTP 均未收到读数。".to_string()
    };

    let structured = serde_json::to_value(&snap).unwrap_or_else(|_| json!({}));
    ToolOutput {
        text: summary,
        structured,
    }
}
