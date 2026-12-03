use tokio::net::TcpListener;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use reqwest::{Client, header};
use std::time::Duration;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Serialize, Deserialize, Debug)]
struct RelayRequest {
    url: String,
    method: String,
    body: String,
    signature: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let listen_addr = "0.0.0.0:9999";
    let listener = TcpListener::bind(listen_addr).await?;
    
    // Pro-level Connection Pool
    // This client keeps TLS sessions WARM to all builders 24/7
    let client = Arc::new(Client::builder()
        .tcp_keepalive(Duration::from_secs(300))
        .pool_idle_timeout(Duration::from_secs(300))
        .pool_max_idle_per_host(10)
        .timeout(Duration::from_millis(1500))
        .build()?);

    println!("🚀 Alexander GT3 RS Relay Node live on {}", listen_addr);

    loop {
        let (mut socket, _) = listener.accept().await?;
        let client_ptr = Arc::clone(&client);

        tokio::spawn(async move {
            let mut buf = vec![0; 65536]; // 64KB buffer for bundle
            match socket.read(&mut buf).await {
                Ok(n) if n > 0 => {
                    let req_data: RelayRequest = match serde_json::from_slice(&buf[..n]) {
                        Ok(r) => r,
                        Err(_) => return,
                    };

                    // BLAST to builder using already WARM connection
                    let _ = tokio::spawn(async move {
                        let start = std::time::Instant::now();
                        let mut headers = header::HeaderMap::new();
                        headers.insert("Content-Type", header::HeaderValue::from_static("application/json"));
                        headers.insert("X-Flashbots-Signature", header::HeaderValue::from_str(&req_data.signature).unwrap());

                        let res = client_ptr.post(&req_data.url)
                            .headers(headers)
                            .body(req_data.body)
                            .send()
                            .await;

                        match res {
                            Ok(resp) => println!("⚡ Blast OK to {} in {}ms | Status: {}", req_data.url, start.elapsed().as_millis(), resp.status()),
                            Err(e) => println!("❌ Blast Failed to {}: {}", req_data.url, e),
                        }
                    });
                }
                _ => {}
            }
        });
    }
}
