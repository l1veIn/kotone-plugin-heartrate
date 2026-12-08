//! 轻量本机 HTTP 心率接收器（纯 tokio::net::TcpListener，仅绑定 127.0.0.1）。

use std::net::SocketAddr;
use std::sync::Arc;

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use crate::engine::HeartRateEngine;

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBpmPayload {
    pub bpm: u16,
    pub source: String,
    pub device_name: Option<String>,
}

pub fn parse_bpm_body(body: &[u8]) -> Result<ParsedBpmPayload, String> {
    let text = std::str::from_utf8(body)
        .map_err(|_| "请求体必须是 UTF-8 编码".to_string())?
        .trim();
    if text.is_empty() {
        return Err("请求体为空，需要提供心率值（25-250 BPM）".to_string());
    }

    if let Ok(val) = serde_json::from_str::<Value>(text) {
        if let Some(n) = val.as_f64() {
            return validate_bpm(n, "http".to_string(), None);
        }
        if let Some(obj) = val.as_object() {
            let raw_bpm = obj
                .get("bpm")
                .or_else(|| obj.get("heartRate"))
                .or_else(|| obj.get("heart_rate"))
                .or_else(|| obj.get("hr"))
                .and_then(|v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                })
                .ok_or_else(|| "JSON 缺少有效的 bpm / heartRate 字段".to_string())?;

            let source = obj
                .get("source")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(48).collect::<String>())
                .unwrap_or_else(|| "http".to_string());

            let device_name = obj
                .get("deviceName")
                .or_else(|| obj.get("device"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.chars().take(64).collect::<String>());

            return validate_bpm(raw_bpm, source, device_name);
        }
        return Err("不支持的 JSON 载荷格式".to_string());
    }

    let plain: f64 = text
        .parse()
        .map_err(|_| "无法解析心率数值：请传入 {\"bpm\": 115} 或纯整数".to_string())?;
    validate_bpm(plain, "http".to_string(), None)
}

fn validate_bpm(
    raw: f64,
    source: String,
    device_name: Option<String>,
) -> Result<ParsedBpmPayload, String> {
    if !raw.is_finite() {
        return Err("心率值无效".to_string());
    }
    let rounded = raw.round();
    if !(25.0..=250.0).contains(&rounded) {
        return Err("心率值超出合理范围（允许 25-250 BPM）".to_string());
    }
    Ok(ParsedBpmPayload {
        bpm: rounded as u16,
        source,
        device_name,
    })
}

pub fn check_http_token(
    expected_token: Option<&str>,
    headers: &[(String, String)],
    query: Option<&str>,
) -> bool {
    let Some(expected) = expected_token.map(str::trim).filter(|s| !s.is_empty()) else {
        return true;
    };

    for (name, val) in headers {
        if name.eq_ignore_ascii_case("authorization") {
            let trimmed = val.trim();
            if let Some((scheme, tok)) = trimmed.split_once(' ') {
                if scheme.eq_ignore_ascii_case("bearer") && tok.trim() == expected {
                    return true;
                }
            }
        }
        if name.eq_ignore_ascii_case("x-token") && val.trim() == expected {
            return true;
        }
    }

    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "token" && percent_decode_simple(v) == expected {
                    return true;
                }
            }
        }
    }

    false
}

fn percent_decode_simple(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub struct HttpServerHandle {
    pub local_addr: SocketAddr,
    stop_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl HttpServerHandle {
    pub async fn stop(self) {
        let _ = self.stop_tx.send(true);
        self.task.abort();
        let _ = self.task.await;
    }
}

pub async fn start_http_server(
    port: u16,
    engine: Arc<HeartRateEngine>,
) -> Result<HttpServerHandle, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|e| format!("无法绑定本机 HTTP 端口 127.0.0.1:{port}：{e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("读取监听地址失败：{e}"))?;

    let (stop_tx, mut stop_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if *stop_rx.borrow() {
                        break;
                    }
                }
                accept_res = listener.accept() => {
                    let Ok((stream, _peer)) = accept_res else {
                        break;
                    };
                    let engine_c = engine.clone();
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(
                            std::time::Duration::from_secs(5),
                            handle_connection(stream, engine_c),
                        ).await;
                    });
                }
            }
        }
    });

    Ok(HttpServerHandle {
        local_addr,
        stop_tx,
        task,
    })
}

async fn handle_connection(mut stream: TcpStream, engine: Arc<HeartRateEngine>) {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end;

    loop {
        let Ok(n) = stream.read(&mut tmp).await else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_header_end(&buf) {
            header_end = pos;
            break;
        }
        if buf.len() > MAX_HTTP_HEADER_BYTES {
            let _ = write_json_response(
                &mut stream,
                431,
                "Request Header Fields Too Large",
                &json!({"ok": false, "error": "headers too large"}),
            )
            .await;
            return;
        }
    }

    let head_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head_str.split("\r\n");
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut req_parts = req_line.split_whitespace();
    let Some(method) = req_parts.next().map(str::to_string) else {
        return;
    };
    let Some(target) = req_parts.next().map(str::to_string) else {
        return;
    };

    let mut headers = Vec::new();
    let mut content_length: usize = 0;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_string();
            let val = v.trim().to_string();
            if key.eq_ignore_ascii_case("content-length") {
                content_length = val.parse::<usize>().unwrap_or(0);
            }
            headers.push((key, val));
        }
    }

    if content_length > MAX_HTTP_BODY_BYTES {
        let _ = write_json_response(
            &mut stream,
            413,
            "Payload Too Large",
            &json!({"ok": false, "error": "payload too large"}),
        )
        .await;
        return;
    }

    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let Ok(n) = stream.read(&mut tmp).await else {
            return;
        };
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() - body_start > MAX_HTTP_BODY_BYTES {
            let _ = write_json_response(
                &mut stream,
                413,
                "Payload Too Large",
                &json!({"ok": false, "error": "payload too large"}),
            )
            .await;
            return;
        }
    }
    let body_end = (body_start + content_length).min(buf.len());
    let body = &buf[body_start..body_end];

    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target.as_str(), None),
    };
    let norm_path = path.trim_end_matches('/');
    let norm_path = if norm_path.is_empty() { "/" } else { norm_path };

    let cfg = engine.config();
    match (method.as_str(), norm_path) {
        ("GET", "/health") => {
            let _ = write_json_response(
                &mut stream,
                200,
                "OK",
                &json!({
                    "ok": true,
                    "plugin": "heartrate",
                    "version": env!("CARGO_PKG_VERSION"),
                }),
            )
            .await;
        }
        ("GET", "/status") => {
            if !check_http_token(cfg.http_token.as_deref(), &headers, query) {
                let _ = write_json_response(
                    &mut stream,
                    401,
                    "Unauthorized",
                    &json!({"ok": false, "error": "unauthorized"}),
                )
                .await;
                return;
            }
            let snap = engine.status_snapshot();
            let _ = write_json_response(
                &mut stream,
                200,
                "OK",
                &serde_json::to_value(snap).unwrap_or_else(|_| json!({})),
            )
            .await;
        }
        ("POST", "/bpm") => {
            if !check_http_token(cfg.http_token.as_deref(), &headers, query) {
                let _ = write_json_response(
                    &mut stream,
                    401,
                    "Unauthorized",
                    &json!({"ok": false, "error": "unauthorized"}),
                )
                .await;
                return;
            }
            match parse_bpm_body(body) {
                Ok(parsed) => {
                    let snap = engine.record_http_sample(
                        parsed.bpm,
                        &parsed.source,
                        parsed.device_name.as_deref(),
                    );
                    let _ = write_json_response(
                        &mut stream,
                        200,
                        "OK",
                        &json!({
                            "ok": true,
                            "bpm": snap.bpm,
                            "zone": snap.zone,
                            "delta10s": snap.delta10s,
                            "baselineBpm": snap.baseline_bpm,
                            "source": snap.source,
                        }),
                    )
                    .await;
                }
                Err(msg) => {
                    let _ = write_json_response(
                        &mut stream,
                        400,
                        "Bad Request",
                        &json!({"ok": false, "error": msg}),
                    )
                    .await;
                }
            }
        }
        (_, "/bpm" | "/status" | "/health") => {
            let _ = write_json_response(
                &mut stream,
                405,
                "Method Not Allowed",
                &json!({"ok": false, "error": "method not allowed"}),
            )
            .await;
        }
        _ => {
            let _ = write_json_response(
                &mut stream,
                404,
                "Not Found",
                &json!({"ok": false, "error": "not found"}),
            )
            .await;
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

async fn write_json_response(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    body: &Value,
) -> std::io::Result<()> {
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let head = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        payload.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_and_plain_integer_bpm() {
        assert_eq!(
            parse_bpm_body(br#"{"bpm": 115, "source": "apple-watch"}"#).unwrap(),
            ParsedBpmPayload {
                bpm: 115,
                source: "apple-watch".into(),
                device_name: None,
            }
        );
        assert_eq!(parse_bpm_body(br#"{"heartRate": 98}"#).unwrap().bpm, 98);
        assert_eq!(
            parse_bpm_body(br#"{"heart_rate": 102.4, "deviceName": "Mi Band"}"#).unwrap(),
            ParsedBpmPayload {
                bpm: 102,
                source: "http".into(),
                device_name: Some("Mi Band".into()),
            }
        );
        assert_eq!(parse_bpm_body(b"  88  ").unwrap().bpm, 88);
    }

    #[test]
    fn rejects_out_of_range_or_invalid_bpm() {
        assert!(parse_bpm_body(b"15").is_err());
        assert!(parse_bpm_body(b"280").is_err());
        assert!(parse_bpm_body(b"not-a-number").is_err());
        assert!(parse_bpm_body(br#"{"source":"watch"}"#).is_err());
    }

    #[test]
    fn verifies_bearer_x_token_and_query_token() {
        assert!(check_http_token(None, &[], None));
        assert!(check_http_token(Some(""), &[], None));

        let bearer = vec![("Authorization".into(), "Bearer secret-123".into())];
        assert!(check_http_token(Some("secret-123"), &bearer, None));

        let wrong_bearer = vec![("Authorization".into(), "Bearer nope".into())];
        assert!(!check_http_token(Some("secret-123"), &wrong_bearer, None));

        let x_tok = vec![("X-Token".into(), "secret-123".into())];
        assert!(check_http_token(Some("secret-123"), &x_tok, None));

        assert!(check_http_token(
            Some("secret 123"),
            &[],
            Some("foo=bar&token=secret%20123")
        ));
        assert!(!check_http_token(
            Some("secret-123"),
            &[],
            Some("token=bad")
        ));
    }
}
