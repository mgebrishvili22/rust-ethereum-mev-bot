use alloy::primitives::keccak256;
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::Signer;
use anyhow::{anyhow, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tracing::{info, warn};
use crate::executor::bundle::Bundle;
use futures::future::join_all;

// --- Alexander blast protocol structs ---

#[derive(Serialize)]
struct BlastTarget {
    url: String,
    needs_flashbots_sig: bool,
    needs_bloxroute_auth: bool,
}

#[derive(Serialize)]
struct BlastRequest {
    targets: Vec<BlastTarget>,
    body: String,
    flashbots_sig: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    bloxroute_auth: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    titan_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    beaver_key: Option<String>,
}

fn url_needs_sig(url: &str) -> bool {
    url.contains("flashbots")
        || url.contains("titan")
        || url.contains("beaver")
        || url.contains("rsync")
        || url.contains("buildernet")
        || url.contains("builder0x69")
}

/// Log only a relay's scheme and host. Configured URLs may contain API keys in
/// their path, query, or user-info components, so the full URL must stay secret.
fn safe_endpoint_label(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return "unparseable-endpoint".to_string();
    };
    let host = parsed.host_str().unwrap_or("unknown-host");
    match parsed.port() {
        Some(port) => format!("{}://{}:{}", parsed.scheme(), host, port),
        None => format!("{}://{}", parsed.scheme(), host),
    }
}

fn rpc_response_accepted(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else { return false; };
    value.get("error").is_none()
        && (value.get("result").map(|result| !result.is_null()).unwrap_or(false)
            || value.get("bundleHash").and_then(|hash| hash.as_str()).is_some())
}

fn blast_response_accepted(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else { return false; };
    if value.get("error").is_some() || value.get("success") == Some(&serde_json::Value::Bool(false)) {
        return false;
    }
    for key in ["accepted", "success", "ok"] {
        match value.get(key) {
            Some(serde_json::Value::Bool(v)) if *v => return true,
            Some(serde_json::Value::Number(v)) if v.as_u64().unwrap_or(0) > 0 => return true,
            Some(serde_json::Value::Array(v)) if !v.is_empty() => return true,
            _ => {}
        }
    }
    value.get("result").map(|v| !v.is_null()).unwrap_or(false)
}

async fn send_bundle_endpoint(
    client: Client,
    url: String,
    tag: &'static str,
    body: String,
    signature: String,
    stats_map: Arc<DashMap<String, RelayStats>>,
) -> bool {
    let start = std::time::Instant::now();
    let mut req = client.post(&url).header("Content-Type", "application/json").body(body);
    if url_needs_sig(&url) {
        req = req.header("X-Flashbots-Signature", &signature);
    }
    if url.contains("bloxroute") {
        if let Some(key) = std::env::var("BLOXROUTE_AUTH_HEADER")
            .ok().or_else(|| std::env::var("BLOXROUTE_AUTH").ok()).filter(|v| !v.is_empty()) {
            req = req.header("Authorization", key);
        }
    } else if url.contains("titan") {
        if let Ok(key) = std::env::var("TITAN_API_KEY") {
            req = req.header("X-API-KEY", key);
        }
    } else if url.contains("beaver") {
        if let Ok(key) = std::env::var("BEAVER_API_KEY") {
            req = req.header("X-API-KEY", key);
        }
    }

    match req.send().await {
        Ok(response) => {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            let accepted = status.is_success() && rpc_response_accepted(&text);
            let latency = start.elapsed().as_millis() as u64;
            let response_bytes = text.len();
            if let Some(mut stats) = stats_map.get_mut(&url) {
                stats.total_sends += 1;
                if accepted { stats.success_sends += 1; }
                stats.last_latency_ms = latency;
                stats.avg_latency_ms = (stats.avg_latency_ms * (stats.total_sends - 1) as f32
                    + latency as f32) / stats.total_sends as f32;
            }
            let endpoint = safe_endpoint_label(&url);
            if accepted {
                info!("[{}] Bundle accepted by {} ({}ms, response_bytes={})", tag, endpoint, latency, response_bytes);
            } else {
                warn!("[{}] Bundle not accepted by {}: HTTP {} ({}ms, response_bytes={})", tag, endpoint, status, latency, response_bytes);
            }
            accepted
        }
        Err(e) => {
            warn!("[{}] Bundle transport failed for {} after {}ms: {}", tag, safe_endpoint_label(&url), start.elapsed().as_millis(), e.without_url());
            false
        }
    }
}

// Compute signature in async context - Flashbots spec
// X-Flashbots-Signature = {address}:0x{signature}
// FIX: Flashbots REQUIRES EIP-191 format: "\x19Ethereum Signed Message:\n" + len(message) + message
async fn compute_flashbots_signature_async(body: &str, signer: &PrivateKeySigner) -> String {
    // Step 1: Hash the body
    let body_hash = keccak256(body.as_bytes());
    // Step 2: Convert hash to 0x-prefixed hex string
    let body_hash_hex = format!("0x{:x}", body_hash);
    // Step 3: Sign the hash string with EIP-191 prefix (sign_message adds it automatically)
    let signature = signer.sign_message(body_hash_hex.as_bytes())
        .await
        .expect("Failed to sign flashbots hash with EIP-191");
    
    // Spec: 0xaddress:0xsignature
    format!("0x{:x}:0x{}", signer.address(), hex::encode(signature.as_bytes()))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct BundleParams {
    pub txs: Vec<String>,
    #[serde(rename = "blockNumber")]
    pub block_number: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "minTimestamp")]
    pub min_timestamp: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(rename = "maxTimestamp")]
    pub max_timestamp: Option<u64>,
    #[serde(rename = "revertingTxHashes")]
    pub reverting_tx_hashes: Vec<String>,
}

use std::sync::Arc;
use dashmap::DashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayStats {
    pub total_sends: u64,
    pub success_sends: u64,
    pub avg_latency_ms: f32,
    pub last_latency_ms: u64,
}

impl Default for RelayStats {
    fn default() -> Self {
        Self {
            total_sends: 0,
            success_sends: 0,
            avg_latency_ms: 0.0,
            last_latency_ms: 0,
        }
    }
}

#[derive(Clone)]
pub struct MultiRelayBroadcaster {
    client_direct: Client,
    /// HTTP client used to POST blast requests to Frankfurt (no TLS — SSH tunnel handles it).
    client_frankfurt: Option<Client>,
    /// e.g. "http://127.0.0.1:9999" — Frankfurt blast endpoint (via SSH tunnel).
    frankfurt_url: Option<String>,
    signer: PrivateKeySigner,
    relays: Vec<String>,
    direct_builders: Vec<String>,
    pub relay_stats: Arc<DashMap<String, RelayStats>>,
}

impl MultiRelayBroadcaster {
    pub fn new(signer: PrivateKeySigner) -> Result<Self> {
        let mut relays = vec![
            "https://your-rpc-endpoint.example".to_string(),
            "https://rpc.beaverbuild.org".to_string(),
            "https://mev.api.blxrbdn.com".to_string(),
            "https://relay.ultrasound.money".to_string(),
            "https://agnostic-relay.net".to_string(),
            "https://rpc.buildernet.org".to_string(),
            "https://api.edennetwork.io/v1/bundle".to_string(),
        ];

        let mut direct_builders = vec![
            "https://rpc.flashbots.net".to_string(),
            "https://rsync-builder.xyz".to_string(),
            "https://builder0x69.io".to_string(),
        ];

        let gateway_base = std::env::var("BRIDGE_GATEWAY_BASE")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty());
        if let Some(base) = &gateway_base {
            info!("[BRIDGE] Gateway enabled: {}", base);
            relays = vec![
                format!("{}/titan", base),
                format!("{}/beaver", base),
                format!("{}/bloxroute", base),
                format!("{}/ultrasound", base),
                format!("{}/agnostic", base),
                format!("{}/buildernet", base),
                format!("{}/eden", base),
            ];
            direct_builders = vec![
                format!("{}/flashbots", base),
                format!("{}/rsync", base),
                format!("{}/builder0x69", base),
            ];
        }

        let relay_stats = Arc::new(DashMap::new());
        for r in &relays { relay_stats.insert(r.clone(), RelayStats::default()); }
        for b in &direct_builders { relay_stats.insert(b.clone(), RelayStats::default()); }

        // Direct client: used for probe, simulate, and direct-mode broadcast.
        let client_direct = Client::builder()
            .tcp_nodelay(true)
            .timeout(Duration::from_millis(3000))
            .build()?;

        let mut client_frankfurt: Option<Client> = None;
        let mut frankfurt_url: Option<String> = None;

        if gateway_base.is_none() {
            if let Ok(proxy_url) = std::env::var("BUNDLE_PROXY_URL") {
                let url = proxy_url.trim().trim_end_matches('/').to_string();
                if !url.is_empty() {
                    // 1000ms was too tight for a Georgia→Frankfurt blast that also waits
                    // on the proxy's builder fan-out — marginal bundles timed out as "Blast
                    // failed" even when the path was fine. Default 4s, env-tunable.
                    let blast_timeout_ms: u64 = std::env::var("BLAST_TIMEOUT_MS")
                        .ok().and_then(|v| v.parse().ok()).unwrap_or(4000);
                    let fc = Client::builder()
                        .tcp_nodelay(true)
                        .tcp_keepalive(Duration::from_secs(30))
                        .pool_idle_timeout(Duration::from_secs(300))
                        .pool_max_idle_per_host(5)
                        .timeout(Duration::from_millis(blast_timeout_ms))
                        .build()?;
                    client_frankfurt = Some(fc);
                    frankfurt_url = Some(url.clone());
                    info!("[ALEXANDER] Frankfurt blast mode active: {}/blast (timeout {}ms)", safe_endpoint_label(&url), blast_timeout_ms);
                }
            }
        }

        Ok(Self { 
            client_direct, 
            client_frankfurt, 
            frankfurt_url, 
            signer, 
            relays, 
            direct_builders,
            relay_stats,
        })
    }

    pub async fn simulate_bundle(&self, bundle: &Bundle, target_block: u64) -> Result<()> {
        let txs: Vec<String> = bundle.transactions.iter()
            .map(|tx| format!("0x{}", hex::encode(tx))).collect();

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_callBundle",
            "params": [
                {
                    "txs": txs,
                    "blockNumber": format!("0x{:x}", target_block),
                    "stateBlockNumber": "latest"
                }
            ],
            "id": 1
        });

        // Use compact JSON string for signing and sending
        let body_str = serde_json::to_string(&request)?;
        let signature = compute_flashbots_signature_async(&body_str, &self.signer).await;

        let simulation_relay = "https://relay.flashbots.net";

        match self.client_direct.clone().post(simulation_relay)
            .header("Content-Type", "application/json")
            .header("X-Flashbots-Signature", &signature)
            .body(body_str)
            .send().await {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.text().await?;
                if !status.is_success() {
                    return Err(anyhow!("Simulation HTTP error {}: {}", status, text.chars().take(300).collect::<String>()));
                }
                evaluate_simulation_response(&text, bundle.transactions.len()).map(|_| ())
            }
            Err(e) => Err(anyhow!("Simulation transport error: {}", e))
        }
    }

    /// Smoke test: signed `eth_blockNumber` request to every endpoint at startup.
    /// Reports HTTP status + latency per (endpoint, tag). Use this to verify connectivity
    /// + signature acceptance BEFORE waiting hours for a real bundle. Costs nothing on-chain.
    pub async fn probe_endpoints(&self) {
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_blockNumber",
            "params": []
        });
        let body_str = match serde_json::to_string(&request) {
            Ok(s) => s,
            Err(e) => { warn!("[STARTUP-PROBE] failed to build probe body: {}", e); return; }
        };
        let signature = compute_flashbots_signature_async(&body_str, &self.signer).await;

        let mut endpoints: Vec<(String, &'static str)> = Vec::new();
        for r in &self.relays { endpoints.push((r.clone(), "RELAY")); }
        for b in &self.direct_builders { endpoints.push((b.clone(), "DIRECT-BUILDER")); }

        info!(
            "[STARTUP-PROBE] Testing {} endpoints ({} relays + {} direct builders)…",
            endpoints.len(), self.relays.len(), self.direct_builders.len()
        );

        let client_direct = self.client_direct.clone();
        let futures = endpoints.into_iter().map(|(url, tag)| {
            let client = client_direct.clone();
            let body = body_str.clone();
            let sig = signature.clone();
            async move {
                let start = std::time::Instant::now();
                let mut req = client
                    .post(&url)
                    .header("Content-Type", "application/json")
                    .body(body);
                if url_needs_sig(&url) {
                    req = req.header("X-Flashbots-Signature", &sig);
                }
                
                // Inject Builder Auth Headers
                if url.contains("bloxroute") {
                    if let Ok(k) = std::env::var("BLOXROUTE_AUTH") {
                        req = req.header("Authorization", k);
                    }
                } else if url.contains("titan") {
                    if let Ok(k) = std::env::var("TITAN_API_KEY") {
                        req = req.header("X-API-KEY", k);
                    }
                } else if url.contains("beaver") {
                    if let Ok(k) = std::env::var("BEAVER_API_KEY") {
                        req = req.header("X-API-KEY", k);
                    }
                }
                match req.send().await {
                    Ok(resp) => {
                        let status = resp.status();
                        let response_bytes = resp.bytes().await.map(|body| body.len()).unwrap_or_default();
                        info!("[STARTUP-PROBE] [{}] {} → HTTP {} in {}ms response_bytes={}", tag, safe_endpoint_label(&url), status, start.elapsed().as_millis(), response_bytes);
                    }
                    Err(e) => warn!("[STARTUP-PROBE] [{}] {} → ERROR in {}ms: {}", tag, safe_endpoint_label(&url), start.elapsed().as_millis(), e.without_url()),
                }
            }
        });
        join_all(futures).await;
        info!("[STARTUP-PROBE] Done.");
    }

    pub async fn broadcast_bundle(&self, bundle: &Bundle, target_block: u64) -> Result<()> {
        let params = bundle.to_params();
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_sendBundle",
            "params": [params]
        });

        let body_str = serde_json::to_string(&request)?;
        let signature = compute_flashbots_signature_async(&body_str, &self.signer).await;
        let (result_tx, mut result_rx) = tokio::sync::mpsc::channel::<bool>(
            self.relays.len() + self.direct_builders.len() + 1,
        );
        let mut scheduled = 0usize;

        let also_direct = std::env::var("BLAST_ALSO_DIRECT")
            .map(|v| v == "true" || v == "1").unwrap_or(true);
        if let (Some(fc), Some(furl)) = (&self.client_frankfurt, &self.frankfurt_url) {
            let mut targets: Vec<BlastTarget> = Vec::with_capacity(self.relays.len() + self.direct_builders.len());
            for url in self.relays.iter().chain(self.direct_builders.iter()) {
                targets.push(BlastTarget {
                    url: url.clone(),
                    needs_flashbots_sig: url_needs_sig(url),
                    needs_bloxroute_auth: url.contains("bloxroute"),
                });
            }
            let blast = BlastRequest {
                targets,
                body: body_str.clone(),
                flashbots_sig: signature.clone(),
                bloxroute_auth: std::env::var("BLOXROUTE_AUTH").ok().filter(|s| !s.is_empty()),
                titan_key: std::env::var("TITAN_API_KEY").ok().filter(|s| !s.is_empty()),
                beaver_key: std::env::var("BEAVER_API_KEY").ok().filter(|s| !s.is_empty()),
            };
            let fc = fc.clone();
            let blast_url = format!("{}/blast", furl);
            let tx = result_tx.clone();
            tokio::spawn(async move {
                let started = std::time::Instant::now();
                let accepted = match fc.post(&blast_url).json(&blast).send().await {
                    Ok(response) => {
                        let status = response.status();
                        let body = response.text().await.unwrap_or_default();
                        let response_bytes = body.len();
                        let accepted = status.is_success() && blast_response_accepted(&body);
                        if accepted {
                            info!("[ALEXANDER] Frankfurt blast accepted for block {} in {}ms", target_block, started.elapsed().as_millis());
                        } else {
                            warn!("[ALEXANDER] Frankfurt blast did not confirm acceptance: HTTP {} response_bytes={}", status, response_bytes);
                        }
                        accepted
                    }
                    Err(e) => {
                        warn!("[ALEXANDER] Frankfurt blast transport failed: {}", e.without_url());
                        false
                    }
                };
                let _ = tx.send(accepted).await;
            });
            scheduled += 1;
            if !also_direct {
                drop(result_tx);
                return await_any_acceptance(&mut result_rx, scheduled).await;
            }
        }

        let client = self.client_direct.clone();
        let stats = self.relay_stats.clone();
        for (url, tag) in self.relays.iter().map(|u| (u.clone(), "RELAY"))
            .chain(self.direct_builders.iter().map(|u| (u.clone(), "DIRECT-BUILDER"))) {
            let tx = result_tx.clone();
            let endpoint_client = client.clone();
            let signature = signature.clone();
            let stats_map = stats.clone();
            let endpoint_body = body_str.clone();
            tokio::spawn(async move {
                let accepted = send_bundle_endpoint(
                    endpoint_client, url, tag, endpoint_body, signature, stats_map,
                ).await;
                let _ = tx.send(accepted).await;
            });
            scheduled += 1;
        }
        drop(result_tx);
        await_any_acceptance(&mut result_rx, scheduled).await
    }
}

async fn await_any_acceptance(
    result_rx: &mut tokio::sync::mpsc::Receiver<bool>,
    mut remaining: usize,
) -> Result<()> {
    if remaining == 0 {
        return Err(anyhow!("no relay or builder endpoints are configured"));
    }
    let timeout = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(timeout);
    while remaining > 0 {
        tokio::select! {
            _ = &mut timeout => break,
            result = result_rx.recv() => match result {
                Some(true) => return Ok(()),
                Some(false) => remaining -= 1,
                None => break,
            }
        }
    }
    Err(anyhow!("no relay confirmed bundle acceptance before timeout"))
}

fn evaluate_simulation_response(text: &str, expected_tx_count: usize) -> Result<serde_json::Value> {
    let resp: serde_json::Value = serde_json::from_str(text)?;
    
    if let Some(error) = resp.get("error") {
        return Err(anyhow!("Relay simulation error: {}", error));
    }
    
    let result = resp.get("result")
        .ok_or_else(|| anyhow!("Empty or invalid simulation response"))?;
    let tx_results = result.get("results")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow!("Simulation response did not contain per-transaction results: {}", result))?;
    if tx_results.len() != expected_tx_count {
        return Err(anyhow!(
            "Simulation returned {} transaction results for a {}-transaction bundle",
            tx_results.len(), expected_tx_count
        ));
    }
    for (index, tx_result) in tx_results.iter().enumerate() {
        for field in ["error", "revert"] {
            if let Some(value) = tx_result.get(field) {
                let failed = match value {
                    serde_json::Value::Null => false,
                    serde_json::Value::Bool(v) => *v,
                    serde_json::Value::String(v) => !v.is_empty(),
                    _ => true,
                };
                if failed {
                    return Err(anyhow!(
                        "Simulation transaction {} has {}: {}",
                        index, field, value
                    ));
                }
            }
        }
    }
    Ok(result.clone())
}
