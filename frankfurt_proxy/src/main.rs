//! Frankfurt Blast Proxy — the SERVER side of the bot's `[ALEXANDER]` blast protocol.
//!
//! Run this ON the Frankfurt VPS. The bot (in Tbilisi) sends ONE request:
//!     POST http://<vps-ip>:9999/blast   body = BlastRequest JSON
//! and this proxy fans the bundle out to ALL builder targets over WARM keep-alive
//! connections. That is the whole point: Frankfurt→builders is fast with warm TLS,
//! whereas cold TLS from Tbilisi to each builder is slow/unreliable.
//!
//! WHY THE OLD ONE WAS BROKEN: `alexander_forwarder.rs` was a RAW-TCP server that
//! expected a single `RelayRequest {url,method,body,signature}` and tried to JSON-parse
//! the raw socket bytes. The bot was upgraded to send a proper HTTP `POST /blast` with a
//! multi-target `BlastRequest`, so the old proxy couldn't parse it, dropped the
//! connection, and the bot timed out ("Blast failed (Frankfurt down?)"). This version
//! speaks HTTP/1.1 and the current `BlastRequest` shape.

use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use reqwest::{Client, header};
use serde::Deserialize;

// MUST match src/executor/relays.rs BlastTarget / BlastRequest exactly.
#[derive(Deserialize)]
struct BlastTarget {
    url: String,
    #[serde(default)] needs_flashbots_sig: bool,
    #[serde(default)] needs_bloxroute_auth: bool,
}

#[derive(Deserialize)]
struct BlastRequest {
    targets: Vec<BlastTarget>,
    body: String,
    flashbots_sig: String,
    #[serde(default)] bloxroute_auth: Option<String>,
    #[serde(default)] titan_key: Option<String>,
    #[serde(default)] beaver_key: Option<String>,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let addr = std::env::var("PROXY_LISTEN").unwrap_or_else(|_| "0.0.0.0:9999".to_string());
    let listener = TcpListener::bind(&addr).await?;

    // ONE warm client, shared. Keep-alive holds TLS sessions to builders open so each
    // blast skips the handshake — the latency win Tbilisi can't get directly.
    let client = Arc::new(
        Client::builder()
            .tcp_nodelay(true)
            .tcp_keepalive(Duration::from_secs(60))
            .pool_idle_timeout(Duration::from_secs(300))
            .pool_max_idle_per_host(10)
            .timeout(Duration::from_millis(2500))
            .build()?,
    );

    println!("🚀 Frankfurt Blast Proxy live on {addr}  (HTTP POST /blast)");

    loop {
        let (mut socket, _) = match listener.accept().await { Ok(x) => x, Err(_) => continue };
        let client = client.clone();
        tokio::spawn(async move {
            // ---- read the full HTTP request (headers, then body by Content-Length) ----
            let mut buf: Vec<u8> = Vec::with_capacity(65536);
            let mut tmp = [0u8; 16384];
            let header_end = loop {
                let n = match socket.read(&mut tmp).await { Ok(0) => return, Ok(n) => n, Err(_) => return };
                buf.extend_from_slice(&tmp[..n]);
                if let Some(p) = find_subseq(&buf, b"\r\n\r\n") { break p; }
                if buf.len() > 16_384 { return; } // headers far too large → bail
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
            let content_len = headers
                .split("content-length:").nth(1)
                .and_then(|s| s.split('\r').next())
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let body_start = header_end + 4;
            while buf.len() < body_start + content_len {
                match socket.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    Err(_) => break,
                }
                if buf.len() > 8_000_000 { break; } // safety cap
            }
            let end = (body_start + content_len).min(buf.len());
            let req: BlastRequest = match serde_json::from_slice(&buf[body_start..end]) {
                Ok(r) => r,
                Err(e) => {
                    let _ = socket.write_all(http_resp(400, &format!("bad BlastRequest: {e}")).as_bytes()).await;
                    return;
                }
            };

            let n_targets = req.targets.len();
            let body = req.body;
            let sig = req.flashbots_sig;
            let bloxroute = req.bloxroute_auth;
            let titan = req.titan_key;
            let beaver = req.beaver_key;
            let (result_tx, mut result_rx) = tokio::sync::mpsc::channel::<bool>(n_targets.max(1));

            for t in req.targets {
                let client = client.clone();
                let body = body.clone();
                let sig = sig.clone();
                let bloxroute = bloxroute.clone();
                let titan = titan.clone();
                let beaver = beaver.clone();
                let result_tx = result_tx.clone();
                tokio::spawn(async move {
                    let mut h = header::HeaderMap::new();
                    h.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
                    if t.needs_flashbots_sig {
                        if let Ok(v) = header::HeaderValue::from_str(&sig) { h.insert("X-Flashbots-Signature", v); }
                    }
                    if t.needs_bloxroute_auth {
                        if let Some(b) = bloxroute.as_deref() {
                            if let Ok(v) = header::HeaderValue::from_str(b) { h.insert(header::AUTHORIZATION, v); }
                        }
                    }
                    // Optional builder keys (only sent if present + URL matches).
                    if t.url.contains("titan") {
                        if let Some(k) = titan.as_deref() {
                            if let Ok(v) = header::HeaderValue::from_str(k) { h.insert("X-API-KEY", v); }
                        }
                    }
                    if t.url.contains("beaver") {
                        if let Some(k) = beaver.as_deref() {
                            if let Ok(v) = header::HeaderValue::from_str(k) { h.insert("X-API-KEY", v); }
                        }
                    }
                    let start = std::time::Instant::now();
                    let accepted = match client.post(&t.url).headers(h).body(body).send().await {
                        Ok(response) => {
                            let status = response.status();
                            let response_body = response.text().await.unwrap_or_default();
                            let accepted = status.is_success() && rpc_response_accepted(&response_body);
                            if accepted {
                                println!("⚡ {} accepted ({}ms)", t.url, start.elapsed().as_millis());
                            } else {
                                println!("❌ {} not accepted: HTTP {} ({}ms)", t.url, status, start.elapsed().as_millis());
                            }
                            accepted
                        }
                        Err(e) => {
                            println!("❌ {} failed: {}", t.url, e);
                            false
                        }
                    };
                    let _ = result_tx.send(accepted).await;
                });
            }
            drop(result_tx);

            let mut remaining = n_targets;
            let mut accepted = 0usize;
            let timeout = tokio::time::sleep(Duration::from_millis(2400));
            tokio::pin!(timeout);
            while remaining > 0 && accepted == 0 {
                tokio::select! {
                    _ = &mut timeout => break,
                    result = result_rx.recv() => match result {
                        Some(true) => accepted += 1,
                        Some(false) => remaining -= 1,
                        None => break,
                    }
                }
            }
            let status = if accepted > 0 { 200 } else { 502 };
            let response = serde_json::json!({"accepted": accepted, "total": n_targets});
            let _ = socket.write_all(http_json_resp(status, &response.to_string()).as_bytes()).await;
            let _ = socket.flush().await;
        });
    }
}

fn find_subseq(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() { return None; }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn http_resp(code: u16, msg: &str) -> String {
    let status = match code { 200 => "OK", 400 => "Bad Request", 502 => "Bad Gateway", _ => "OK" };
    format!(
        "HTTP/1.1 {code} {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
        msg.len()
    )
}

fn http_json_resp(code: u16, body: &str) -> String {
    let status = match code { 200 => "OK", 502 => "Bad Gateway", _ => "OK" };
    format!(
        "HTTP/1.1 {code} {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn rpc_response_accepted(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else { return false; };
    value.get("error").is_none()
        && (value.get("result").map(|result| !result.is_null()).unwrap_or(false)
            || value.get("bundleHash").and_then(|hash| hash.as_str()).is_some())
}
