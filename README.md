# kotone-plugin-heartrate

[Kotone](https://github.com/l1veIn/kotone) 的实时心率感应插件，遵循 **Kotone 插件标准 0.2**（MCP `2025-11-25` + MCP Apps `2026-01-26`）。

- **双通道实时接入**：
  1. **Windows 原生低功耗蓝牙心率带（WinRT BLE GATT `0x180D` / `0x2A37`）**：纯用户态扫描并连接支持标准蓝牙心率服务的心率带与运动手表，解码 8/16 位 BPM、接触检测与 RR 间期，支持自动断线重连；无蓝牙硬件环境安全降级，绝不崩溃或阻塞；
  2. **本机轻量 HTTP 接收器（`127.0.0.1:17830`）**：纯 `tokio::net::TcpListener` 实现 `POST /bpm`、`GET /health`、`GET /status`，支持 JSON（`bpm` / `heartRate` / `heart_rate` + `source`）与纯整数文本，兼容 Apple Watch iOS 快捷指令、Pulsoid 或手表转发器，并支持可选 `Bearer` / `X-Token` / `?token=` 校验；
- **心率信号与事件引擎**：维护最近 120 条样本波形与 10 秒变化窗口（`delta10s`），按静息基线实时划分为 `calm` / `focused` / `adrenaline` / `high` 区间，内置冷却与迟滞回差，触发 `heartrate.spike`、`heartrate.high_sustained`、`heartrate.recovered`；
- **防闪烁控制面板**：`ui://heartrate/home` 支持就地更新超大 BPM 读数、区间徽标、统计卡片与内联 SVG 波形图（零外部资源引用，完整中英双语）。

## 功能概览

### 工具（`[[tools]]`）

| 工具 | 影响分级 | 说明 | 参数 |
| --- | --- | --- | --- |
| `heartrate.status` | `read` | 查看实时心率、区间、10 秒涨跌、基线、近期波形样本与蓝牙扫描列表 | 无 |
| `heartrate.scan` | `read` | 扫描附近提供心率服务（`0x180D`）的低功耗蓝牙设备 | `durationMs?` |
| `heartrate.connect` | `local` | 连接并绑定指定的低功耗蓝牙心率设备 | `deviceId` |
| `heartrate.disconnect` | `local` | 断开当前蓝牙心率设备并暂停后台自动重连 | 无 |
| `heartrate.set_baseline` | `local` | 手动设置静息基线心率或按当前读数自动校准 | `bpm?` |

### 事件（`[[events]]`）与共享状态（`[state]`）

- `heartrate.spike`：10 秒内涨幅达到 `spike_delta_threshold`（默认 `15` BPM）时触发（`bpm`、`delta10s`、`baselineBpm`、`zone`、`source`）
- `heartrate.high_sustained`：心率持续高于 `high_bpm_threshold`（默认 `125` BPM）达到 `high_sustained_seconds`（默认 `15` 秒）时触发
- `heartrate.recovered`：从高心率 / 肾上腺素区间回落到基线 `+12` BPM 以内并稳定后触发（含 `peakBpm`）
- `[state]`：`connected`、`source`、`deviceName`、`bpm`、`baselineBpm`、`delta10s`、`zone`、`highDurationSeconds`、`lastSampleAt`、`httpEndpoint`、`lastError`

### 自带自动化（`automations/`，默认关闭）

- `clutch-calm-whisper.luau`（`default_enabled = false`）：监听 `heartrate.spike`，60 秒冷却，心率达到设定门槛时轻声稳心提示。
- `tilt-high-hr-reminder.luau`（`default_enabled = false`）：监听 `heartrate.high_sustained`，180 秒冷却，提醒深呼吸、放松与喝水。

## 编译与测试

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test -j 4
cargo build --release -j 4
```

---

## English

Dual-source real-time heart rate sensing plugin for [Kotone](https://github.com/l1veIn/kotone), built on **MCP 2025-11-25**, **MCP Apps 2026-01-26**, and **Kotone Plugin Standard 0.2**.

- **Dual Ingestion Sources**:
  1. **Native WinRT BLE GATT (`0x180D` / `0x2A37`)**: Pure user-mode scanning, pairing/advertisement discovery, and GATT notifications with full Bluetooth SIG Heart Rate Measurement decoding (8/16-bit BPM, sensor contact, energy expended, RR intervals) and backoff auto-reconnect. Safe on machines without Bluetooth hardware.
  2. **Lightweight Local HTTP Ingest (`127.0.0.1:17830`)**: Pure `tokio::net::TcpListener` supporting `POST /bpm`, `GET /health`, and `GET /status` with optional token verification (`Authorization: Bearer`, `X-Token`, or `?token=`). Works out of the box with Apple Watch Shortcuts, Pulsoid webhooks, and phone forwarders.
- **Signal Engine & Events**: Tracks rolling 120-sample sparkline history, 10-second `delta10s`, zone classification (`calm`, `focused`, `adrenaline`, `high`), and hysteresis/cooldown-protected `heartrate.spike`, `heartrate.high_sustained`, and `heartrate.recovered` events.
- **Zero-Flicker MCP App Dashboard**: `ui://heartrate/home` updates the large BPM readout, zone badge, stats, and inline SVG sparkline in-place with zero external URLs and full `zh-CN` / `en` localization.
