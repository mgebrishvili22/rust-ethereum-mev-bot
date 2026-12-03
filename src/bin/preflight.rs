use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use reqwest::Client;
use serde_json::json;

#[tokio::main]
async fn main() -> Result<()> {
    dotenv::dotenv().ok();

    let http_url = std::env::var("NETHERMIND_HTTP")
        .or_else(|_| std::env::var("HTTP_URL"))
        .map_err(|_| anyhow!("NETHERMIND_HTTP/HTTP_URL is not set"))?;
    let fallback_http = std::env::var("FALLBACK_HTTP_URL").ok();
    let ws_url = std::env::var("NETHERMIND_WS")
        .ok()
        .or_else(|| std::env::var("WS_URL").ok());

    println!("=== MEV Bot MEV preflight ===");
    println!("Primary HTTP : {}", http_url);
    println!("Fallback HTTP: {}", fallback_http.clone().unwrap_or_else(|| "<not set>".to_string()));
    println!("WS endpoint  : {}", ws_url.clone().unwrap_or_else(|| "<not set>".to_string()));

    let client = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;

    check_http("primary", &client, &http_url).await?;
    if let Some(ref fb) = fallback_http {
        check_http("fallback", &client, fb).await?;
    }

    if let Some(ws) = ws_url {
        check_ws(&ws).await?;
    } else {
        println!("[WARN] WS endpoint not configured");
    }

    for relay in [
        "https://relay.flashbots.net",
        "https://your-rpc-endpoint.example",
        "https://rpc.beaverbuild.org",
        "https://rpc.buildernet.org",
        "https://rpc.lightspeedbuilder.info",
    ] {
        check_relay(&client, relay).await;
    }

    println!("=== Preflight complete ===");
    Ok(())
}

async fn check_http(label: &str, client: &Client, url: &str) -> Result<()> {
    let started = Instant::now();
    let body = json!({
        "jsonrpc": "2.0",
        "method": "eth_blockNumber",
        "params": [],
        "id": 1
    });

    let resp = client.post(url).json(&body).send().await?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    let elapsed = started.elapsed().as_millis();
    if !status.is_success() {
        return Err(anyhow!("{} HTTP failed: status={} body={}", label, status, text));
    }

    println!("[OK] {} HTTP eth_blockNumber in {}ms", label, elapsed);
    Ok(())
}

async fn check_ws(url: &str) -> Result<()> {
    let started = Instant::now();
    let ws = WsConnect::new(url);
    let provider = ProviderBuilder::new().connect_ws(ws).await?;
    let block = provider.get_block_number().await?;
    println!("[OK] WS connected in {}ms | block={}", started.elapsed().as_millis(), block);
    Ok(())
}

async fn check_relay(client: &Client, url: &str) {
    let started = Instant::now();
    let body = json!({
        "jsonrpc": "2.0",
        "method": "eth_chainId",
        "params": [],
        "id": 1
    });

    match client.post(url).json(&body).send().await {
        Ok(resp) => {
            let status = resp.status();
            println!("[RELAY] {} -> status={} in {}ms", url, status, started.elapsed().as_millis());
        }
        Err(err) => {
            println!("[RELAY] {} -> ERR {}", url, err);
        }
    }
}
