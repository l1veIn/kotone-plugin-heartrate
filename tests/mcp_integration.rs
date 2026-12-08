//! 端到端 MCP + 实时本机 HTTP 心率接收集成测试。

use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use kotone_plugin_heartrate::bridge;
use kotone_plugin_heartrate::engine::HeartRateEngine;
use kotone_plugin_heartrate::manifest;
use kotone_plugin_heartrate::model::PluginConfig;
use kotone_plugin_heartrate::signal::SignalTracker;

async fn recv_rpc(rx: &mut mpsc::UnboundedReceiver<Value>, expected_id: i64) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!rem.is_zero(), "timed out waiting for rpc id {expected_id}");
        let msg = tokio::time::timeout(rem, rx.recv()).await.unwrap().unwrap();
        if msg["id"] == expected_id {
            return msg;
        }
    }
}

async fn send_http_request(addr: &str, raw_req: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(raw_req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    let text = String::from_utf8_lossy(&resp);
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status_line = head.lines().next().unwrap();
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let json_body: Value = serde_json::from_str(body).unwrap();
    (code, json_body)
}

#[tokio::test]
async fn end_to_end_mcp_and_live_http_ingest_flow() {
    let (client_to_srv_read, mut client_to_srv_write) = tokio::io::duplex(64 * 1024);
    let (srv_to_client_read, srv_to_client_write) = tokio::io::duplex(64 * 1024);

    // 使用短回落窗口（1500ms）与动态端口（0 -> 宿主 settings 下发 0 或默认）测试真实 HTTP 链路
    let cfg = PluginConfig {
        http_port: 0,
        high_sustained_seconds: 3,
        ..PluginConfig::default()
    };
    let tracker = SignalTracker::with_windows(1_000, 1_500);
    let engine = HeartRateEngine::with_tracker(cfg, tracker);

    let server_handle = tokio::spawn(bridge::serve_streams(
        client_to_srv_read,
        srv_to_client_write,
        engine,
    ));

    let (bridge_tx, mut bridge_rx) = mpsc::unbounded_channel::<(String, Value)>();
    let (rpc_tx, mut rpc_rx) = mpsc::unbounded_channel::<Value>();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();

    tokio::spawn(async move {
        while let Some(v) = out_rx.recv().await {
            let mut s = serde_json::to_string(&v).unwrap();
            s.push('\n');
            if client_to_srv_write.write_all(s.as_bytes()).await.is_err() {
                break;
            }
            let _ = client_to_srv_write.flush().await;
        }
    });

    let out_tx_c = out_tx.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(srv_to_client_read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                let id = msg["id"].clone();
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let _ = bridge_tx.send((method.to_string(), params));
                let result = match method {
                    "kotone/settings.get" => json!({
                        "version": 1,
                        "values": {
                            "ble_device_id": "",
                            "auto_connect": true,
                            "http_enabled": true,
                            "baseline_bpm": 72,
                            "spike_delta_threshold": 15,
                            "high_bpm_threshold": 125,
                            "high_sustained_seconds": 3
                        }
                    }),
                    "kotone/secret.get" => json!({ "value": "test-tok-99" }),
                    "kotone/state.patch" => json!({}),
                    "kotone/event.emit" => json!({ "id": "evt_1", "seq": 1 }),
                    _ => json!({}),
                };
                let _ = out_tx_c.send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                }));
            } else {
                let _ = rpc_tx.send(msg);
            }
        }
    });

    // 1. initialize
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {
                    "experimental": {
                        "kotone": {
                            "bridgeApi": 1,
                            "kotone": "0.2.0",
                            "plugin": "heartrate",
                            "dirs": { "data": "d", "cache": "c", "logs": "l" }
                        }
                    }
                },
                "clientInfo": { "name": "Kotone", "version": "0.2.0" }
            }
        }))
        .unwrap();

    let init_resp = recv_rpc(&mut rpc_rx, 1).await;
    assert_eq!(init_resp["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(
        init_resp["result"]["serverInfo"]["name"],
        "kotone-plugin-heartrate"
    );

    // 2. notifications/initialized -> 等待 settings.get + secret.get + 初始 state.patch (含 httpEndpoint)
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        }))
        .unwrap();

    let mut saw_settings = false;
    let mut saw_secret = false;
    let mut http_endpoint = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline
        && !(saw_settings && saw_secret && !http_endpoint.is_empty())
    {
        if let Ok(Some((method, params))) =
            tokio::time::timeout(Duration::from_millis(500), bridge_rx.recv()).await
        {
            match method.as_str() {
                "kotone/settings.get" => saw_settings = true,
                "kotone/secret.get" => saw_secret = true,
                "kotone/state.patch" => {
                    if let Some(ep) = params
                        .pointer("/patch/httpEndpoint")
                        .and_then(Value::as_str)
                    {
                        http_endpoint = ep.to_string();
                    }
                }
                _ => {}
            }
        }
    }
    assert!(
        saw_settings && saw_secret && !http_endpoint.is_empty(),
        "settings={saw_settings} secret={saw_secret} ep={http_endpoint}"
    );

    let host_port = http_endpoint
        .strip_prefix("http://")
        .unwrap()
        .strip_suffix("/bpm")
        .unwrap()
        .to_string();

    // 3. 验证 tools/list 与 ui://heartrate/home
    out_tx
        .send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {} }))
        .unwrap();
    let tools_resp = recv_rpc(&mut rpc_rx, 2).await;
    assert_eq!(tools_resp["result"]["tools"].as_array().unwrap().len(), 5);

    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "resources/read",
            "params": { "uri": manifest::HOME_URI }
        }))
        .unwrap();
    let ui_resp = recv_rpc(&mut rpc_rx, 3).await;
    let html = ui_resp["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(html.contains("ui://kotone/heartrate/settings"));
    assert!(html.contains("heartrate.status"));
    assert!(html.contains("Heart Rate Sense"));

    // 4. 验证 HTTP token 鉴权与 /health
    let (hc, _) = send_http_request(
        &host_port,
        "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
    )
    .await;
    assert_eq!(hc, 200);

    let (unauth_code, _) = send_http_request(
        &host_port,
        "POST /bpm HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 10\r\n\r\n{\"bpm\":75}",
    )
    .await;
    assert_eq!(unauth_code, 401);

    // 5. 发送正常样本 74 -> 骤升样本 132 (触发 spike)
    let body1 = r#"{"bpm": 74, "source": "apple-watch"}"#;
    let req1 = format!(
        "POST /bpm HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-tok-99\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body1}",
        body1.len()
    );
    let (c1, r1) = send_http_request(&host_port, &req1).await;
    assert_eq!(c1, 200);
    assert_eq!(r1["bpm"], 74);
    assert_eq!(r1["zone"], "calm");

    let body2 = r#"{"bpm": 132, "source": "apple-watch"}"#;
    let req2 = format!(
        "POST /bpm HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Token: test-tok-99\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body2}",
        body2.len()
    );
    let (c2, r2) = send_http_request(&host_port, &req2).await;
    assert_eq!(c2, 200);
    assert_eq!(r2["bpm"], 132);
    assert_eq!(r2["zone"], "high");

    // 等待 3.1s 后再次发送高心率样本 136 -> 触发 heartrate.high_sustained
    tokio::time::sleep(Duration::from_millis(3100)).await;
    let body3 = "136";
    let req3 = format!(
        "POST /bpm?token=test-tok-99 HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n{body3}",
        body3.len()
    );
    let (c3, r3) = send_http_request(&host_port, &req3).await;
    assert_eq!(c3, 200);
    assert_eq!(r3["bpm"], 136);

    // 回落到 78，等待 1.6s 再发送 76 -> 触发 heartrate.recovered
    let body4 = r#"{"bpm": 78, "source": "apple-watch"}"#;
    let req4 = format!(
        "POST /bpm HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-tok-99\r\nContent-Length: {}\r\n\r\n{body4}",
        body4.len()
    );
    let (c4, _) = send_http_request(&host_port, &req4).await;
    assert_eq!(c4, 200);

    tokio::time::sleep(Duration::from_millis(1650)).await;
    let body5 = r#"{"bpm": 76, "source": "apple-watch"}"#;
    let req5 = format!(
        "POST /bpm HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-tok-99\r\nContent-Length: {}\r\n\r\n{body5}",
        body5.len()
    );
    let (c5, _) = send_http_request(&host_port, &req5).await;
    assert_eq!(c5, 200);

    // 检查 bridge_rx 收到 spike, high_sustained, recovered 与 state.patch
    let mut saw_spike = false;
    let mut saw_high = false;
    let mut saw_recovered = false;
    let mut saw_bpm_patch = false;
    let dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < dl
        && !(saw_spike && saw_high && saw_recovered && saw_bpm_patch)
    {
        if let Ok(Some((m, p))) =
            tokio::time::timeout(Duration::from_millis(250), bridge_rx.recv()).await
        {
            if m == "kotone/event.emit" {
                match p["event"].as_str() {
                    Some("heartrate.spike") => {
                        assert_eq!(p["data"]["bpm"], 132);
                        saw_spike = true;
                    }
                    Some("heartrate.high_sustained") => {
                        assert_eq!(p["data"]["bpm"], 136);
                        saw_high = true;
                    }
                    Some("heartrate.recovered") => {
                        assert_eq!(p["data"]["bpm"], 76);
                        assert_eq!(p["data"]["peakBpm"], 136);
                        saw_recovered = true;
                    }
                    _ => {}
                }
            } else if m == "kotone/state.patch"
                && p.pointer("/patch/bpm").and_then(Value::as_u64).is_some()
            {
                saw_bpm_patch = true;
            }
        }
    }
    assert!(
        saw_spike && saw_high && saw_recovered && saw_bpm_patch,
        "spike={saw_spike} high={saw_high} recovered={saw_recovered} patch={saw_bpm_patch}"
    );

    // 6. 验证 heartrate.status 与 heartrate.set_baseline
    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "heartrate.status", "arguments": {} }
        }))
        .unwrap();
    let status_resp = recv_rpc(&mut rpc_rx, 4).await;
    assert_eq!(status_resp["result"]["isError"], false);
    assert_eq!(
        status_resp["result"]["structuredContent"]["history"]
            .as_array()
            .unwrap()
            .len(),
        5
    );

    out_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": { "name": "heartrate.set_baseline", "arguments": { "bpm": 68 } }
        }))
        .unwrap();
    let base_resp = recv_rpc(&mut rpc_rx, 5).await;
    assert_eq!(base_resp["result"]["isError"], false);
    assert_eq!(
        base_resp["result"]["structuredContent"]["baselineBpm"],
        json!(68)
    );

    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(3), server_handle).await;
}
