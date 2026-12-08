//! 原生蓝牙低功耗心率服务（GATT 0x180D / 0x2A37）协议解析与 WinRT 安全采集器。

use crate::model::BleDeviceInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorContact {
    NotSupported,
    NotDetected,
    Detected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHeartRate {
    pub bpm: u16,
    pub contact: SensorContact,
    pub energy_expended: Option<u16>,
    /// 原始 RR 间期（单位：1/1024 秒）。
    pub rr_intervals_raw: Vec<u16>,
}

impl ParsedHeartRate {
    /// 将原始 1/1024 秒 RR 间期换算为毫秒。
    pub fn rr_intervals_ms(&self) -> Vec<u32> {
        self.rr_intervals_raw
            .iter()
            .map(|&raw| (u32::from(raw) * 1000 + 512) / 1024)
            .collect()
    }
}

/// 解析标准 Bluetooth SIG Heart Rate Measurement (`0x2A37`) 特征报文。
///
/// 格式：
/// - `flags` (u8):
///   - bit 0: 0=UINT8 BPM, 1=UINT16 LE BPM
///   - bits 1..=2: Sensor Contact Status (0/1=不支持, 2=未佩戴接触, 3=已佩戴接触)
///   - bit 3: Energy Expended Present (UINT16 LE)
///   - bit 4: RR-Interval Present (若干 UINT16 LE，单位 1/1024s)
pub fn decode_heart_rate_measurement(bytes: &[u8]) -> Option<ParsedHeartRate> {
    let &flags = bytes.first()?;
    let is_u16 = (flags & 0x01) != 0;
    let contact = match (flags >> 1) & 0x03 {
        2 => SensorContact::NotDetected,
        3 => SensorContact::Detected,
        _ => SensorContact::NotSupported,
    };
    let has_energy = (flags & 0x08) != 0;
    let has_rr = (flags & 0x10) != 0;

    let mut idx = 1usize;
    let bpm = if is_u16 {
        if bytes.len() < idx + 2 {
            return None;
        }
        let val = u16::from_le_bytes([bytes[idx], bytes[idx + 1]]);
        idx += 2;
        val
    } else {
        if bytes.len() < idx + 1 {
            return None;
        }
        let val = u16::from(bytes[idx]);
        idx += 1;
        val
    };

    // 心率带刚摘下时常见 0 BPM，或异常报文超出生理范围，拒绝写入无效零值
    if !(20..=255).contains(&bpm) {
        return None;
    }

    let energy_expended = if has_energy {
        if bytes.len() < idx + 2 {
            return None;
        }
        let val = u16::from_le_bytes([bytes[idx], bytes[idx + 1]]);
        idx += 2;
        Some(val)
    } else {
        None
    };

    let mut rr_intervals_raw = Vec::new();
    if has_rr {
        while idx + 2 <= bytes.len() {
            let rr = u16::from_le_bytes([bytes[idx], bytes[idx + 1]]);
            rr_intervals_raw.push(rr);
            idx += 2;
        }
    }

    Some(ParsedHeartRate {
        bpm,
        contact,
        energy_expended,
        rr_intervals_raw,
    })
}

pub fn format_bluetooth_address(addr: u64) -> String {
    let b = addr.to_be_bytes();
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        b[2], b[3], b[4], b[5], b[6], b[7]
    )
}

pub fn parse_ble_addr_id(device_id: &str) -> Option<u64> {
    let hex_part = device_id.strip_prefix("ble-addr:")?;
    u64::from_str_radix(hex_part.trim(), 16).ok()
}

#[derive(Debug, Clone)]
pub enum BleStreamMsg {
    Connected {
        device_id: String,
        device_name: String,
    },
    Sample {
        bpm: u16,
        device_name: String,
    },
    Disconnected {
        reason: Option<String>,
    },
}

#[cfg(windows)]
mod winrt_ble {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::{mpsc, watch};
    use windows::core::{GUID, HSTRING};
    use windows::Devices::Bluetooth::Advertisement::{
        BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
        BluetoothLEScanningMode,
    };
    use windows::Devices::Bluetooth::GenericAttributeProfile::{
        GattCharacteristic, GattCharacteristicUuids,
        GattClientCharacteristicConfigurationDescriptorValue, GattCommunicationStatus,
        GattDeviceService, GattServiceUuids, GattValueChangedEventArgs,
    };
    use windows::Devices::Bluetooth::{
        BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice,
    };
    use windows::Devices::Enumeration::DeviceInformation;
    use windows::Foundation::TypedEventHandler;
    use windows::Storage::Streams::DataReader;

    use super::{
        decode_heart_rate_measurement, format_bluetooth_address, parse_ble_addr_id, BleStreamMsg,
    };
    use crate::model::BleDeviceInfo;

    const HR_SERVICE_UUID_U128: u128 = 0x0000180D_0000_1000_8000_00805F9B34FB;
    const HR_CHAR_UUID_U128: u128 = 0x00002A37_0000_1000_8000_00805F9B34FB;

    fn hr_service_uuid() -> GUID {
        GattServiceUuids::HeartRate().unwrap_or_else(|_| GUID::from_u128(HR_SERVICE_UUID_U128))
    }

    fn hr_char_uuid() -> GUID {
        GattCharacteristicUuids::HeartRateMeasurement()
            .unwrap_or_else(|_| GUID::from_u128(HR_CHAR_UUID_U128))
    }

    pub async fn scan_devices(duration_ms: u64) -> Vec<BleDeviceInfo> {
        let clamped_ms = duration_ms.clamp(500, 15_000);
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let list = scan_devices_blocking(clamped_ms);
            let _ = tx.send(list);
        });
        match tokio::time::timeout(Duration::from_millis(clamped_ms + 2500), rx).await {
            Ok(Ok(list)) => list,
            _ => Vec::new(),
        }
    }

    fn scan_devices_blocking(duration_ms: u64) -> Vec<BleDeviceInfo> {
        let mut by_key: HashMap<String, BleDeviceInfo> = HashMap::new();
        let hr_uuid = hr_service_uuid();

        // 1. 查询已配对且提供 0x180D 心率服务的低功耗蓝牙设备
        if let Ok(selector) = BluetoothLEDevice::GetDeviceSelectorFromPairingState(true) {
            if let Ok(op) = DeviceInformation::FindAllAsyncAqsFilter(&selector) {
                if let Ok(devs) = op.get() {
                    let count = devs.Size().unwrap_or(0).min(24);
                    for i in 0..count {
                        let Ok(info) = devs.GetAt(i) else { continue };
                        let Ok(id) = info.Id() else { continue };
                        let id_str = id.to_string_lossy();
                        let mut address = String::new();
                        let mut has_hr_service = false;
                        if let Ok(le_op) = BluetoothLEDevice::FromIdAsync(&id) {
                            if let Ok(le) = le_op.get() {
                                if let Ok(addr) = le.BluetoothAddress() {
                                    address = format_bluetooth_address(addr);
                                }
                                if let Ok(svc_op) = le.GetGattServicesForUuidAsync(hr_uuid) {
                                    if let Ok(svc_res) = svc_op.get() {
                                        has_hr_service = svc_res.Status().ok()
                                            == Some(GattCommunicationStatus::Success)
                                            && svc_res
                                                .Services()
                                                .ok()
                                                .is_some_and(|s| s.Size().unwrap_or(0) > 0);
                                    }
                                }
                                let _ = le.Close();
                            }
                        }
                        if !has_hr_service {
                            continue;
                        }
                        let name = info
                            .Name()
                            .map(|s| s.to_string_lossy())
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "蓝牙心率设备".to_string());

                        let key = if address.is_empty() {
                            id_str.to_ascii_lowercase()
                        } else {
                            address.clone()
                        };
                        by_key.insert(
                            key,
                            BleDeviceInfo {
                                device_id: id_str,
                                name,
                                address,
                                rssi: None,
                                paired: true,
                            },
                        );
                    }
                }
            }
        }

        // 2. 短时低功耗蓝牙广播扫描（捕获广播 0x180D 的未配对心率带）
        let adv_hits: Arc<Mutex<HashMap<u64, (String, i16)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        if let Ok(watcher) = BluetoothLEAdvertisementWatcher::new() {
            let _ = watcher.SetScanningMode(BluetoothLEScanningMode::Active);
            let hits_c = adv_hits.clone();
            let handler = TypedEventHandler::<
                BluetoothLEAdvertisementWatcher,
                BluetoothLEAdvertisementReceivedEventArgs,
            >::new(move |_, args| {
                let Some(args) = args.as_ref() else {
                    return Ok(());
                };
                let Ok(adv) = args.Advertisement() else {
                    return Ok(());
                };
                let Ok(uuids) = adv.ServiceUuids() else {
                    return Ok(());
                };
                let mut has_hr = false;
                let n = uuids.Size().unwrap_or(0);
                for i in 0..n {
                    if let Ok(u) = uuids.GetAt(i) {
                        if u == hr_uuid {
                            has_hr = true;
                            break;
                        }
                    }
                }
                if !has_hr {
                    return Ok(());
                }
                let Ok(addr) = args.BluetoothAddress() else {
                    return Ok(());
                };
                let rssi = args.RawSignalStrengthInDBm().unwrap_or(-70);
                let name = adv
                    .LocalName()
                    .map(|s| s.to_string_lossy())
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("BLE HR ({})", format_bluetooth_address(addr)));
                if let Ok(mut map) = hits_c.lock() {
                    map.entry(addr)
                        .and_modify(|e| {
                            e.1 = rssi;
                            if e.0.starts_with("BLE HR (") && !name.starts_with("BLE HR (") {
                                e.0 = name.clone();
                            }
                        })
                        .or_insert((name, rssi));
                }
                Ok(())
            });

            if let Ok(token) = watcher.Received(&handler) {
                if watcher.Start().is_ok() {
                    std::thread::sleep(Duration::from_millis(duration_ms.min(6000)));
                    let _ = watcher.Stop();
                }
                let _ = watcher.RemoveReceived(token);
            }
        }

        if let Ok(map) = adv_hits.lock() {
            for (&addr, (name, rssi)) in map.iter() {
                let mac = format_bluetooth_address(addr);
                by_key
                    .entry(mac.clone())
                    .and_modify(|existing| {
                        existing.rssi = Some(*rssi);
                        if existing.name == "蓝牙心率设备" && !name.is_empty() {
                            existing.name = name.clone();
                        }
                    })
                    .or_insert_with(|| BleDeviceInfo {
                        device_id: format!("ble-addr:{addr:012x}"),
                        name: name.clone(),
                        address: mac,
                        rssi: Some(*rssi),
                        paired: false,
                    });
            }
        }

        let mut list: Vec<BleDeviceInfo> = by_key.into_values().collect();
        list.sort_by(|a, b| {
            b.paired
                .cmp(&a.paired)
                .then_with(|| b.rssi.unwrap_or(-127).cmp(&a.rssi.unwrap_or(-127)))
                .then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    pub async fn run_ble_session(
        device_id: String,
        mut stop_rx: watch::Receiver<bool>,
        msg_tx: mpsc::UnboundedSender<BleStreamMsg>,
    ) {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag_c = stop_flag.clone();

        std::thread::spawn(move || {
            run_ble_session_blocking(&device_id, &stop_flag_c, &msg_tx);
            let _ = done_tx.send(());
        });

        tokio::select! {
            _ = done_rx => {}
            _ = stop_rx.changed() => {
                stop_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    fn open_le_device(device_id: &str) -> Result<BluetoothLEDevice, String> {
        if let Some(addr) = parse_ble_addr_id(device_id) {
            let op = BluetoothLEDevice::FromBluetoothAddressAsync(addr)
                .map_err(|e| format!("无法按蓝牙地址打开设备：{e}"))?;
            op.get().map_err(|e| format!("等待蓝牙设备打开失败：{e}"))
        } else {
            let h = HSTRING::from(device_id);
            let op = BluetoothLEDevice::FromIdAsync(&h)
                .map_err(|e| format!("无法按设备 ID 打开蓝牙设备：{e}"))?;
            op.get().map_err(|e| format!("等待蓝牙设备打开失败：{e}"))
        }
    }

    fn run_ble_session_blocking(
        device_id: &str,
        stop_flag: &std::sync::atomic::AtomicBool,
        msg_tx: &mpsc::UnboundedSender<BleStreamMsg>,
    ) {
        let le_dev = match open_le_device(device_id) {
            Ok(d) => d,
            Err(err) => {
                let _ = msg_tx.send(BleStreamMsg::Disconnected { reason: Some(err) });
                return;
            }
        };

        let resolved_id = le_dev
            .DeviceId()
            .map(|s| s.to_string_lossy())
            .unwrap_or_else(|_| device_id.to_string());
        let dev_name = le_dev
            .Name()
            .map(|s| s.to_string_lossy())
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "蓝牙心率设备".to_string());

        let hr_svc_uuid = hr_service_uuid();
        let hr_char_uuid = hr_char_uuid();

        let svc_res = match le_dev
            .GetGattServicesForUuidWithCacheModeAsync(hr_svc_uuid, BluetoothCacheMode::Uncached)
            .and_then(|op| op.get())
        {
            Ok(r) => r,
            Err(e) => {
                let _ = le_dev.Close();
                let _ = msg_tx.send(BleStreamMsg::Disconnected {
                    reason: Some(format!("读取 GATT 心率服务失败：{e}")),
                });
                return;
            }
        };

        if svc_res.Status().ok() != Some(GattCommunicationStatus::Success) {
            let _ = le_dev.Close();
            let _ = msg_tx.send(BleStreamMsg::Disconnected {
                reason: Some(
                    "设备未返回心率服务 (0x180D)，请确认心率带已佩戴并处于开机状态".to_string(),
                ),
            });
            return;
        }

        let Some(svc): Option<GattDeviceService> =
            svc_res.Services().ok().and_then(|s| s.GetAt(0).ok())
        else {
            let _ = le_dev.Close();
            let _ = msg_tx.send(BleStreamMsg::Disconnected {
                reason: Some("未找到标准心率服务 (0x180D)".to_string()),
            });
            return;
        };

        let ch_res = match svc
            .GetCharacteristicsForUuidWithCacheModeAsync(hr_char_uuid, BluetoothCacheMode::Uncached)
            .and_then(|op| op.get())
        {
            Ok(r) => r,
            Err(e) => {
                let _ = svc.Close();
                let _ = le_dev.Close();
                let _ = msg_tx.send(BleStreamMsg::Disconnected {
                    reason: Some(format!("读取心率特征 (0x2A37) 失败：{e}")),
                });
                return;
            }
        };

        if ch_res.Status().ok() != Some(GattCommunicationStatus::Success) {
            let _ = svc.Close();
            let _ = le_dev.Close();
            let _ = msg_tx.send(BleStreamMsg::Disconnected {
                reason: Some("心率特征 (0x2A37) 通信失败".to_string()),
            });
            return;
        }

        let Some(ch): Option<GattCharacteristic> =
            ch_res.Characteristics().ok().and_then(|c| c.GetAt(0).ok())
        else {
            let _ = svc.Close();
            let _ = le_dev.Close();
            let _ = msg_tx.send(BleStreamMsg::Disconnected {
                reason: Some("设备缺少心率测量特征 (0x2A37)".to_string()),
            });
            return;
        };

        let disconnected_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let disc_c = disconnected_flag.clone();
        let conn_handler = TypedEventHandler::<BluetoothLEDevice, windows::core::IInspectable>::new(
            move |dev, _| {
                if let Some(d) = dev.as_ref() {
                    if d.ConnectionStatus().ok() == Some(BluetoothConnectionStatus::Disconnected) {
                        disc_c.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
                Ok(())
            },
        );
        let conn_token = le_dev.ConnectionStatusChanged(&conn_handler).ok();

        let tx_val = msg_tx.clone();
        let name_c = dev_name.clone();
        let val_handler = TypedEventHandler::<GattCharacteristic, GattValueChangedEventArgs>::new(
            move |_, args| {
                let Some(args) = args.as_ref() else {
                    return Ok(());
                };
                let Ok(buf) = args.CharacteristicValue() else {
                    return Ok(());
                };
                let Ok(len) = buf.Length() else {
                    return Ok(());
                };
                if len == 0 || len > 128 {
                    return Ok(());
                }
                let Ok(reader) = DataReader::FromBuffer(&buf) else {
                    return Ok(());
                };
                let mut raw = vec![0u8; len as usize];
                if reader.ReadBytes(&mut raw).is_err() {
                    return Ok(());
                }
                if let Some(parsed) = decode_heart_rate_measurement(&raw) {
                    let _ = tx_val.send(BleStreamMsg::Sample {
                        bpm: parsed.bpm,
                        device_name: name_c.clone(),
                    });
                }
                Ok(())
            },
        );

        let val_token = match ch.ValueChanged(&val_handler) {
            Ok(tok) => tok,
            Err(e) => {
                if let Some(t) = conn_token {
                    let _ = le_dev.RemoveConnectionStatusChanged(t);
                }
                let _ = svc.Close();
                let _ = le_dev.Close();
                let _ = msg_tx.send(BleStreamMsg::Disconnected {
                    reason: Some(format!("注册心率通知监听失败：{e}")),
                });
                return;
            }
        };

        let cccd_status = ch
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::Notify,
            )
            .and_then(|op| op.get())
            .ok();

        if cccd_status != Some(GattCommunicationStatus::Success) {
            let _ = ch.RemoveValueChanged(val_token);
            if let Some(t) = conn_token {
                let _ = le_dev.RemoveConnectionStatusChanged(t);
            }
            let _ = svc.Close();
            let _ = le_dev.Close();
            let _ = msg_tx.send(BleStreamMsg::Disconnected {
                reason: Some("启用 GATT Notify 订阅失败".to_string()),
            });
            return;
        }

        let _ = msg_tx.send(BleStreamMsg::Connected {
            device_id: resolved_id,
            device_name: dev_name,
        });

        while !stop_flag.load(std::sync::atomic::Ordering::SeqCst)
            && !disconnected_flag.load(std::sync::atomic::Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(250));
        }

        let _ = ch
            .WriteClientCharacteristicConfigurationDescriptorAsync(
                GattClientCharacteristicConfigurationDescriptorValue::None,
            )
            .and_then(|op| op.get());
        let _ = ch.RemoveValueChanged(val_token);
        if let Some(t) = conn_token {
            let _ = le_dev.RemoveConnectionStatusChanged(t);
        }
        let _ = svc.Close();
        let _ = le_dev.Close();

        let reason = if disconnected_flag.load(std::sync::atomic::Ordering::SeqCst)
            && !stop_flag.load(std::sync::atomic::Ordering::SeqCst)
        {
            Some("蓝牙心率设备连接已断开".to_string())
        } else {
            None
        };
        let _ = msg_tx.send(BleStreamMsg::Disconnected { reason });
    }
}

#[cfg(windows)]
pub async fn scan_ble_hr_devices(duration_ms: u64) -> Vec<BleDeviceInfo> {
    winrt_ble::scan_devices(duration_ms).await
}

#[cfg(windows)]
pub async fn run_ble_session(
    device_id: String,
    stop_rx: tokio::sync::watch::Receiver<bool>,
    msg_tx: tokio::sync::mpsc::UnboundedSender<BleStreamMsg>,
) {
    winrt_ble::run_ble_session(device_id, stop_rx, msg_tx).await;
}

#[cfg(not(windows))]
pub async fn scan_ble_hr_devices(_duration_ms: u64) -> Vec<BleDeviceInfo> {
    Vec::new()
}

#[cfg(not(windows))]
pub async fn run_ble_session(
    _device_id: String,
    _stop_rx: tokio::sync::watch::Receiver<bool>,
    msg_tx: tokio::sync::mpsc::UnboundedSender<BleStreamMsg>,
) {
    let _ = msg_tx.send(BleStreamMsg::Disconnected {
        reason: Some("当前平台不支持 Windows WinRT 蓝牙 GATT".to_string()),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_8bit_heart_rate_packet() {
        // flags = 0x06 (u8 format, contact supported & detected), bpm = 78
        let parsed = decode_heart_rate_measurement(&[0x06, 78]).unwrap();
        assert_eq!(parsed.bpm, 78);
        assert_eq!(parsed.contact, SensorContact::Detected);
        assert_eq!(parsed.energy_expended, None);
        assert!(parsed.rr_intervals_raw.is_empty());
    }

    #[test]
    fn decodes_16bit_heart_rate_with_energy_and_rr_intervals() {
        // flags = 0x1D: bit0=1 (u16), bits1..2=2 (not detected), bit3=1 (energy), bit4=1 (RR)
        // bpm = 165 (0x00A5), energy = 420 (0x01A4), rr = [820 (0x0334), 810 (0x032A)]
        let raw = [0x1D, 0xA5, 0x00, 0xA4, 0x01, 0x34, 0x03, 0x2A, 0x03];
        let parsed = decode_heart_rate_measurement(&raw).unwrap();
        assert_eq!(parsed.bpm, 165);
        assert_eq!(parsed.contact, SensorContact::NotDetected);
        assert_eq!(parsed.energy_expended, Some(420));
        assert_eq!(parsed.rr_intervals_raw, vec![820, 810]);
        assert_eq!(parsed.rr_intervals_ms(), vec![801, 791]);
    }

    #[test]
    fn rejects_truncated_or_zero_bpm_packets() {
        assert_eq!(decode_heart_rate_measurement(&[]), None);
        assert_eq!(decode_heart_rate_measurement(&[0x00]), None);
        assert_eq!(decode_heart_rate_measurement(&[0x01, 75]), None);
        assert_eq!(decode_heart_rate_measurement(&[0x08, 75, 0x01]), None);
        assert_eq!(decode_heart_rate_measurement(&[0x06, 0]), None);
    }
}
