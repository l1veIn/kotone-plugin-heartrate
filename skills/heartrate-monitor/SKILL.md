---
name: heartrate-monitor
description: 玩家询问当前心率、心跳有多快、是不是紧张了、怎么连接心率带/Apple Watch，或需要调整静息基线心率时先读这个技能。
---

# 心率感应（heartrate）

通过 `heartrate.*` 工具与共享状态表读取实时心率、心率区间（平静 / 专注 / 肾上腺素 / 高心率）、10 秒波动幅度和持续高心率时长。

## 工具清单

- `heartrate.status`（只读）：查看当前心率 `bpm`、区间 `zone`、10 秒变化 `delta10s`、静息基线 `baselineBpm`、持续高心率秒数 `highDurationSeconds`、本机 HTTP 接收地址 `httpEndpoint`、最近样本历史 `history` 及已扫描到的蓝牙设备。
- `heartrate.scan`（只读）：扫描附近支持标准蓝牙心率服务（UUID `0x180D`）的低功耗蓝牙心率带或运动手表，可选参数 `{ durationMs }`。
- `heartrate.connect`（动本机）：连接并绑定指定低功耗蓝牙心率设备 `{ deviceId }`，订阅 GATT `0x2A37` 实时心率通知。
- `heartrate.disconnect`（动本机）：断开当前蓝牙心率设备并暂停自动重连循环。
- `heartrate.set_baseline`（动本机）：设置静息基线心率 `{ bpm }`（40–130）；不传 `bpm` 时按当前心率或近期读数自动校准。

## 共享状态字段（`state("heartrate.*")`）

- `connected`：当前是否正在接收实时心率；
- `source` / `deviceName`：活跃数据源（如 `ble`、`apple-watch`、`http`）与设备名称；
- `bpm` / `baselineBpm` / `delta10s`：当前心率、静息基线与 10 秒变化；
- `zone`：心率区间（`unknown` / `calm` / `focused` / `adrenaline` / `high`）；
- `highDurationSeconds`：连续处于高心率阈值以上的累计秒数；
- `httpEndpoint`：本机 HTTP 接收地址（默认 `127.0.0.1:17830/bpm`）。

## 事件（`[[events]]`）

- `heartrate.spike`：10 秒内涨幅达到阈值（默认 +15 BPM）时触发；
- `heartrate.high_sustained`：心率持续高于高心率阈值（默认 125 BPM）达设定秒数时触发；
- `heartrate.recovered`：经历高心率阶段后回落至基线附近并稳定时触发。

## 接入指导

1. **低功耗蓝牙心率带 / 手表**：先调用 `heartrate.scan` 列出设备，再帮玩家调用 `heartrate.connect`。
2. **Apple Watch / 手机转发**：提示玩家在快捷指令或 Pulsoid / 手表转发工具中向 `httpEndpoint` 发送 `POST /bpm`（JSON `{"bpm": 115, "source": "apple-watch"}` 或纯整数）；若设置中填写了访问令牌，则需附带 `Authorization: Bearer <令牌>`、`X-Token` 或 `?token=`。
3. **如实回答**：若 `connected == false` 或 `bpm == null`，如实告知尚未收到心率样本，不要编造读数。
