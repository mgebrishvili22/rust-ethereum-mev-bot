/// Alexander Forwarder — Frankfurt relay node
///
/// Deploy:  cargo build --release && nohup ./target/release/alexander > alex.log 2>&1 &
/// Tbilisi: BUNDLE_PROXY_URL=http://FRANKFURT_PUBLIC_IP:9999  (NO SSH tunnel needed)
///
/// Protocol: Tbilisi → ONE HTTP POST /blast → Frankfurt fans out to ALL builders in parallel
/// using pre-warmed TLS sessions. Frankfurt responds 200 immediately (fire-and-forget).

use reqwest::header::HeaderValue;
use reqwest::Client;
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// Builders to pre-warm at startup. Pre-warming sends eth_blockNumber to each builder
// so TLS sessions are cached before the first real bundle arrives.
// Verified reachable from Frankfurt (2026-04-30).
// rsync-builder.xyz + builder0x69.io removed — both unreachable from Frankfurt (refused).
const BUILDERS: &[&str] = &[
    "https://mev.api.blxrbdn.com",       // 12ms Frankfurt→builder
    "https://your-rpc-endpoint.example",       // 19ms
    "https://agnostic-relay.net",         // 33ms
    "https://rpc.beaverbuild.org",        // 83ms
    "https://relay.ultrasound.money",     // 96ms
    "https://rpc.flashbots.net",          // 326ms (US/Scandinavia — slower but kept)
];

#[derive(Deserialize)]
struct BlastRequest {
    targets: Vec<BlastTarget>,
    body: String,
    flashbots_sig: String,
    bloxroute_auth: Option<String>,
}

#[derive(Deserialize)]
struct BlastTarget {
    url: String,
    #[serde(default = "yes")]
    needs_flashbots_sig: bool,
    #[serde(default)]
    needs_bloxroute_auth: bool,
}

fn yes() -> bool {
    true
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length(headers: &str) -> usize {
    for line in headers.lines() {
        if line.to_lowercase().starts_with("content-length:") {
            return line
                .splitn(2, ':')
                .nth(1)
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
        }
    }
    0
}

async fn handle(mut sock: TcpStream, client: Arc<Client>) {
    // Disable Nagle — send bytes immediately, don't buffer waiting for more data.
    // Nagle's algorithm would delay small packets 40-200ms. Critical for MEV.
    let _ = sock.set_nodelay(true);

    let mut buf = Vec::with_capacity(65536);
    let mut tmp = [0u8; 16384];

    loop {
        match sock.read(&mut tmp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
        if buf.len() > 2_097_152 {
            return;
        }
        if find_header_end(&buf).is_some() {
            break;
        }
    }

    let hdr_end = match find_header_end(&buf) {
        Some(p) => p,
        None => return,
    };

    let headers_str = std::str::from_utf8(&buf[..hdr_end]).unwrap_or("");
    let clen = parse_content_length(headers_str);

    while buf.len() < hdr_end + 4 + clen {
        match sock.read(&mut tmp).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }

    let body_start = hdr_end + 4;
    let body_end = (body_start + clen).min(buf.len());
    let body_bytes = &buf[body_start..body_end];

    let req: BlastRequest = match serde_json::from_slice(body_bytes) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("[ERR] JSON parse: {}", e);
            let _ = sock
                .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n")
                .await;
            return;
        }
    };

    let n = req.targets.len();

    // ACK immediately — Tbilisi unblocks and continues. Frankfurt blasts in background.
    let _ = sock
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK")
        .await;
    drop(sock);

    let body = Arc::new(req.body);
    let sig = Arc::new(req.flashbots_sig);
    let blox = Arc::new(req.bloxroute_auth);
    let t0 = std::time::Instant::now();

    let mut tasks = Vec::with_capacity(n);
    for target in req.targets {
        let c = Arc::clone(&client);
        let b = Arc::clone(&body);
        let s = Arc::clone(&sig);
        let bl = Arc::clone(&blox);

        tasks.push(tokio::spawn(async move {
            let t = std::time::Instant::now();
            let mut rb = c
                .post(&target.url)
                .header("Content-Type", "application/json")
                .body(b.as_ref().clone());

            if target.needs_flashbots_sig {
                if let Ok(v) = HeaderValue::from_str(s.as_str()) {
                    rb = rb.header("X-Flashbots-Signature", v);
                }
            }
            if target.needs_bloxroute_auth {
                if let Some(auth) = bl.as_deref() {
                    rb = rb.header("Authorization", auth);
                }
            }

            match rb.send().await {
                Ok(r) => println!(
                    "[OK]  {} {} {}ms",
                    r.status(),
                    target.url,
                    t.elapsed().as_millis()
                ),
                Err(e) => eprintln!("[ERR] {} {}", target.url, e),
            }
        }));
    }

    for t in tasks {
        let _ = t.await;
    }
    println!("[BLAST] {} builders done in {}ms", n, t0.elapsed().as_millis());
}

/// Warm up TLS sessions to all builders at startup.
/// Sends eth_blockNumber (cheapest valid call) — builder responds, TLS session is cached.
/// First real bundle reuses the session: zero handshake overhead.
async fn prewarm(client: &Client) {
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}"#;
    println!("[PREWARM] Warming {} builders...", BUILDERS.len());

    let mut tasks = Vec::with_capacity(BUILDERS.len());
    for url in BUILDERS {
        let c = client.clone();
        let u = url.to_string();
        tasks.push(tokio::spawn(async move {
            let t = std::time::Instant::now();
            match c
                .post(&u)
                .header("Content-Type", "application/json")
                .body(body)
                .send()
                .await
            {
                Ok(r) => println!("[PREWARM] {} {} {}ms", u, r.status(), t.elapsed().as_millis()),
                Err(e) => eprintln!("[PREWARM] {} {}", u, e),
            }
        }));
    }
    for t in tasks {
        let _ = t.await;
    }
    println!("[PREWARM] Done — TLS sessions cached.");
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Arc::new(
        Client::builder()
            .tcp_nodelay(true)                          // disable Nagle on outbound connections
            .tcp_keepalive(Duration::from_secs(25))     // keep TCP alive between bundles
            .pool_idle_timeout(Duration::from_secs(300)) // hold TLS sessions 5 min
            .pool_max_idle_per_host(10)
            .timeout(Duration::from_millis(2500))
            .build()?,
    );

    // Pre-warm builder connections before accepting any bundles
    prewarm(&client).await;

    let listener = TcpListener::bind("0.0.0.0:9999").await?;
    println!("[Alexander] Listening on 0.0.0.0:9999 — ready to blast");

    loop {
        match listener.accept().await {
            Ok((sock, addr)) => {
                let c = Arc::clone(&client);
                tokio::spawn(async move {
                    handle(sock, c).await;
                    // addr only for debug — comment out in prod to reduce noise
                    let _ = addr;
                });
            }
            Err(e) => eprintln!("[ERR] Accept: {}", e),
        }
    }
}
