//! Private Orderflow Integration
//!
//! Connects to MEV-Share SSE stream to receive private transactions
//! that other bots cannot see in the public mempool.
//!
//! Architecture:
//! 1. SSE listener: connects to https://mev-share.flashbots.net stream
//! 2. Hint decoder: parses partial tx data (logs, function selectors, calldata)
//! 3. Opportunity matcher: matches hints against known profitable patterns
//! 4. Backrun builder: constructs backrun bundles referencing the private tx hash
//! 5. mev_sendBundle: submits via Flashbots matchmaker protocol
//!
//! Why this matters:
//! - ~30% of Ethereum transactions now go through private orderflow
//! - These txs are invisible to public mempool scanners
//! - MEV-Share gives HINTS about private txs (logs, selectors, partial calldata)
//! - We can build backrun bundles against these hints
//! - Revenue is shared with the original tx sender (refund mechanism)

use alloy::primitives::{Address, B256, keccak256};
use anyhow::Result;
use reqwest::Client;
use serde::Deserialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

//  Constants 
const MEV_SHARE_SSE_URL: &str = "https://mev-share.flashbots.net/api/v1/events";
const MEV_SHARE_BUNDLE_URL: &str = "https://relay.flashbots.net";

/// Known DEX router addresses for swap detection
const KNOWN_ROUTERS: &[&str] = &[
    "3fc91a3afd70395cd496c647d5a6cc9d4b2b7fad", // Universal Router
    "68b3465833fb72a70ecdf485e0e4c7bd8665fc45", // SwapRouter02
    "e592427a0aece92de3edee1f18e0157c05861564", // SwapRouter V3
    "7a250d5630b4cf539739df2c5dacb4c659f2488d", // Uniswap V2 Router
    "1111111254eeb25477b68fb85ed929f73a960582", // 1inch V5
    "6131b5fae19ea4f9d964eac0408e4408b66337b5", // Kyber
];

/// Swap event topic (V2 and V3)
const SWAP_V3_TOPIC: &str = "c42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";
const SWAP_V2_TOPIC: &str = "d78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822";

//  Types 

/// MEV-Share SSE event (partial tx hint)
#[derive(Debug, Clone, Deserialize)]
pub struct MevShareHint {
    pub hash: B256,
    #[serde(default)]
    pub logs: Vec<HintLog>,
    #[serde(default)]
    pub txs: Vec<TxHint>,
    #[serde(default)]
    pub version: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HintLog {
    pub address: Address,
    #[serde(default)]
    pub topics: Vec<B256>,
    #[serde(default)]
    pub data: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TxHint {
    #[serde(default)]
    pub to: Option<Address>,
    #[serde(rename = "functionSelector")]
    #[serde(default)]
    pub function_selector: Option<String>,
    #[serde(default)]
    pub calldata: Option<String>,
    #[serde(rename = "gasUsed")]
    #[serde(default)]
    pub gas_used: Option<u64>,
}

/// Classified private orderflow opportunity
#[derive(Debug, Clone)]
pub struct PrivateOpportunity {
    pub target_hash: B256,
    pub opportunity_type: PrivateOppType,
    pub pools_touched: Vec<Address>,
    pub estimated_value_eth: f64,
    pub confidence: f64,
    pub received_at: Instant,
}

#[derive(Debug, Clone)]
pub enum PrivateOppType {
    SwapBackrun { router: Address, is_v3: bool },
    LargeTransfer { token: Address },
    LiquidityEvent { pool: Address },
    Unknown,
}

/// Stats for monitoring
#[derive(Debug, Default)]
pub struct PrivateOrderflowStats {
    pub events_received: AtomicU64,
    pub swaps_detected: AtomicU64,
    pub backruns_submitted: AtomicU64,
    pub backruns_included: AtomicU64,
    pub errors: AtomicU64,
}

//  Private Orderflow Listener 

/// Listens to MEV-Share SSE stream, decodes hints, emits opportunities
pub struct PrivateOrderflowListener {
    client: Client,
    pub stats: Arc<PrivateOrderflowStats>,
    known_routers: Vec<Address>,
}

impl PrivateOrderflowListener {
    pub fn new() -> Self {
        let known_routers: Vec<Address> = KNOWN_ROUTERS.iter()
            .filter_map(|hex| hex.parse().ok())
            .collect();

        Self {
            client: Client::builder()
                .timeout(Duration::from_secs(0)) // No timeout for SSE long-lived streams
                .connect_timeout(Duration::from_secs(10))
                .tcp_keepalive(Duration::from_secs(15))
                .tcp_nodelay(true)
                .pool_max_idle_per_host(2)
                .user_agent("mev-bot/2.0")
                .build()
                .unwrap_or_default(),
            stats: Arc::new(PrivateOrderflowStats::default()),
            known_routers,
        }
    }

    /// Start listening to MEV-Share SSE stream.
    /// Auto-reconnects with exponential backoff (1s → 2s → 4s → ... → 30s cap).
    /// Sends decoded opportunities through the channel.
    pub async fn start_stream(
        &self,
        tx: mpsc::UnboundedSender<PrivateOpportunity>,
    ) -> Result<()> {
        info!("[POF] Connecting to MEV-Share private orderflow stream: {}", MEV_SHARE_SSE_URL);

        let mut reconnect_delay = Duration::from_secs(1);
        let max_delay = Duration::from_secs(30);

        loop {
            let session_start = Instant::now();

            match self.connect_and_process(&tx).await {
                Ok(()) => {
                    let session_secs = session_start.elapsed().as_secs();
                    if session_secs > 10 {
                        // Healthy session — reset backoff
                        warn!("[POF] MEV-Share stream ended after {}s — reconnecting (reset backoff)", session_secs);
                        reconnect_delay = Duration::from_secs(1);
                    } else {
                        warn!("[POF] MEV-Share stream ended after only {}s — reconnecting in {}ms", session_secs, reconnect_delay.as_millis());
                    }
                }
                Err(e) => {
                    self.stats.errors.fetch_add(1, Ordering::Relaxed);
                    warn!("[POF] MEV-Share stream error: {} — reconnecting in {}ms", e, reconnect_delay.as_millis());
                }
            }

            tokio::time::sleep(reconnect_delay).await;

            // Exponential backoff (capped at 30s)
            reconnect_delay = (reconnect_delay * 2).min(max_delay);
        }
    }

    /// Maximum buffer size for SSE parsing (64 KB)
    const MAX_BUFFER_BYTES: usize = 65_536;
    /// Inactivity timeout: force reconnect if no data for 45s
    const INACTIVITY_TIMEOUT_SECS: u64 = 45;

    async fn connect_and_process(
        &self,
        tx: &mpsc::UnboundedSender<PrivateOpportunity>,
    ) -> Result<()> {
        let response = self.client
            .get(MEV_SHARE_SSE_URL)
            .header("Accept", "text/event-stream")
            .header("Cache-Control", "no-cache")
            .send()
            .await?;

        if !response.status().is_success() {
            return Err(anyhow::anyhow!("[POF] SSE connect failed: HTTP {}", response.status()));
        }

        info!("[POF] Connected to MEV-Share stream (HTTP {})", response.status());

        let mut buffer = String::new();
        let mut bytes_stream = response.bytes_stream();
        let inactivity_timeout = Duration::from_secs(Self::INACTIVITY_TIMEOUT_SECS);
        use futures::StreamExt;

        loop {
            let chunk_result = tokio::time::timeout(inactivity_timeout, bytes_stream.next()).await;

            match chunk_result {
                Err(_elapsed) => {
                    return Err(anyhow::anyhow!("[POF] Inactivity timeout: no data for {}s", Self::INACTIVITY_TIMEOUT_SECS));
                }
                Ok(None) => {
                    // Stream ended
                    return Ok(());
                }
                Ok(Some(Err(e))) => {
                    return Err(anyhow::anyhow!("[POF] SSE read error: {}", e));
                }
                Ok(Some(Ok(chunk))) => {
                    let text = String::from_utf8_lossy(&chunk);
                    buffer.push_str(&text);

                    // Buffer overflow protection
                    if buffer.len() > Self::MAX_BUFFER_BYTES {
                        return Err(anyhow::anyhow!("[POF] SSE buffer overflow: {}B", buffer.len()));
                    }

                    // Process complete SSE events (separated by double newline)
                    while let Some(pos) = buffer.find("\n\n") {
                        let event_text = buffer[..pos].to_string();
                        buffer = buffer[pos + 2..].to_string();

                        // Extract data field (handles both "data:" and "data: ")
                        if let Some(json_str) = Self::extract_data(&event_text) {
                            if json_str.is_empty() {
                                continue;
                            }
                            self.stats.events_received.fetch_add(1, Ordering::Relaxed);

                            match serde_json::from_str::<MevShareHint>(&json_str) {
                                Ok(hint) => {
                                    if let Some(opp) = self.classify_hint(&hint) {
                                        let _ = tx.send(opp);
                                    }
                                }
                                Err(e) => {
                                    debug!("[POF] Failed to parse MEV-Share hint: {}", e);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Extract data field from SSE event text.
    /// Handles both `data:payload` and `data: payload` formats.
    fn extract_data(event_text: &str) -> Option<String> {
        for line in event_text.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                let value = rest.strip_prefix(' ').unwrap_or(rest);
                return Some(value.to_string());
            }
        }
        None
    }

    /// Classify a MEV-Share hint into an actionable opportunity
    fn classify_hint(&self, hint: &MevShareHint) -> Option<PrivateOpportunity> {
        let mut pools_touched = Vec::new();
        let mut is_swap = false;
        let mut is_v3 = false;
        let mut router = Address::ZERO;
        let mut confidence = 0.0;

        // Check tx hints for known router targets
        for tx_hint in &hint.txs {
            if let Some(to) = tx_hint.to {
                if self.known_routers.contains(&to) {
                    router = to;
                    is_swap = true;
                    confidence += 0.3;
                }
            }

            // Check function selector for swap signatures
            if let Some(ref sel) = tx_hint.function_selector {
                match sel.as_str() {
                    "0x3593564c" => { is_swap = true; confidence += 0.2; } // execute() Universal Router
                    "0x04e45aaf" => { is_swap = true; is_v3 = true; confidence += 0.3; } // exactInputSingle V3
                    "0xb858183f" => { is_swap = true; is_v3 = true; confidence += 0.3; } // exactInput V3
                    "0x5ae401dc" => { is_swap = true; confidence += 0.2; } // multicall
                    "0x7ff36ab5" => { is_swap = true; confidence += 0.3; } // swapExactETHForTokens V2
                    "0x38ed1739" => { is_swap = true; confidence += 0.3; } // swapExactTokensForTokens V2
                    "0x18cbafe5" => { is_swap = true; confidence += 0.3; } // swapExactTokensForETH V2
                    _ => {}
                }
            }
        }

        // Check logs for swap events
        for log in &hint.logs {
            pools_touched.push(log.address);

            for topic in &log.topics {
                let topic_hex = format!("{:x}", topic);
                if topic_hex.contains(SWAP_V3_TOPIC) {
                    is_swap = true;
                    is_v3 = true;
                    confidence += 0.4;
                } else if topic_hex.contains(SWAP_V2_TOPIC) {
                    is_swap = true;
                    confidence += 0.3;
                }
            }
        }

        if !is_swap || confidence < 0.3 {
            return None; // Not enough signal
        }

        self.stats.swaps_detected.fetch_add(1, Ordering::Relaxed);

        // Estimate value from gas usage hint
        // Continuous gas-to-value estimate (log-scale, not discrete buckets)
        // Combined with 1x-200x impact multiples in POF handler, covers
        // trades from 0.01 ETH to 400 ETH
        let estimated_value = hint.txs.first()
            .and_then(|t| t.gas_used)
            .map(|gas| {
                let g = gas as f64;
                if g > 800_000.0 {
                    1.0 + (g - 800_000.0) / 500_000.0  // 1.0-2.0+ for complex txs
                } else if g > 400_000.0 {
                    0.3 + (g - 400_000.0) / 400_000.0 * 0.7  // 0.3-1.0
                } else if g > 200_000.0 {
                    0.05 + (g - 200_000.0) / 200_000.0 * 0.25  // 0.05-0.3
                } else if g > 100_000.0 {
                    0.01 + (g - 100_000.0) / 100_000.0 * 0.04  // 0.01-0.05
                } else {
                    0.01  // Minimum
                }
            })
            .unwrap_or(0.05)
            .min(3.0); // Cap at 3 ETH base (200x mult covers up to 600 ETH)

        Some(PrivateOpportunity {
            target_hash: hint.hash,
            opportunity_type: if is_swap {
                PrivateOppType::SwapBackrun { router, is_v3 }
            } else {
                PrivateOppType::Unknown
            },
            pools_touched,
            estimated_value_eth: estimated_value,
            confidence: (confidence as f64).min(1.0_f64),
            received_at: Instant::now(),
        })
    }
}

//  Private Bundle Submitter 

/// Submits mev_sendBundle for private orderflow backruns
pub struct PrivateBundleSubmitter {
    client: Client,
    signer: alloy::signers::local::PrivateKeySigner,
    pub stats: Arc<PrivateOrderflowStats>,
}

impl PrivateBundleSubmitter {
    pub fn new(private_key: &str, stats: Arc<PrivateOrderflowStats>) -> Result<Self> {
        let signer: alloy::signers::local::PrivateKeySigner = private_key.parse()?;
        Ok(Self {
            client: Client::builder()
                .timeout(Duration::from_secs(12))
                .pool_max_idle_per_host(5)
                .tcp_keepalive(Duration::from_secs(30))
                .build()?,
            signer,
            stats,
        })
    }

    /// Submit a backrun bundle against a private tx via mev_sendBundle
    pub async fn submit_private_backrun(
        &self,
        target_hash: B256,
        backrun_signed_tx: Vec<u8>,
        target_block: u64,
        max_block: u64,
        refund_pct: u8, // % of profit refunded to original sender
    ) -> Result<B256> {
        use alloy::hex;
        use alloy::signers::Signer;

        let bundle_body = serde_json::json!([{
            "version": "v0.1",
            "inclusion": {
                "block": format!("0x{:x}", target_block),
                "maxBlock": format!("0x{:x}", max_block),
            },
            "body": [
                { "hash": format!("{:?}", target_hash) },
                { "tx": format!("0x{}", hex::encode(&backrun_signed_tx)), "canRevert": false }
            ]
        }]);


        let request_body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "mev_sendBundle",
            "params": bundle_body,
            "id": 1
        });

        let body_str = serde_json::to_string(&request_body)?;
        // DEBUG: Log first bundle body for debugging
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            warn!("[JIT-POF-DEBUG] Bundle request body (first): {}", &body_str[..body_str.len().min(4000)]);
        }

        // Sign the request body
        let body_hash = keccak256(body_str.as_bytes());
        let body_hash_hex = format!("0x{:x}", body_hash);
        let signature = self.signer.sign_message(body_hash_hex.as_bytes()).await
            .map_err(|e| anyhow::anyhow!("Signing failed: {}", e))?;
        let sig_header = format!(
            "0x{:x}:0x{}",
            self.signer.address(),
            hex::encode(signature.as_bytes())
        );


        // V27: 5s timeout with 1 retry - relay.flashbots.net can be slow
        let mut last_err = String::new();
        let mut resp_text = String::new();
        for attempt in 0..2u32 {
            match self.client
                .post(MEV_SHARE_BUNDLE_URL)
                .header("X-Flashbots-Signature", &sig_header)
                .header("Content-Type", "application/json")
                .timeout(Duration::from_secs(5))
                .body(body_str.clone())
                .send()
                .await
            {
                Ok(resp) => {
                    match resp.text().await {
                        Ok(t) => { resp_text = t; break; }
                        Err(e) => { last_err = format!("response read: {}", e); }
                    }
                }
                Err(e) => {
                    last_err = format!("{}", e);
                    if attempt == 0 {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
            }
        }
        if resp_text.is_empty() {
            return Err(anyhow::anyhow!("Relay unreachable after 2 attempts: {}", last_err));
        }
        let text = resp_text;

        if text.contains("error") {
            warn!("mev_sendBundle rejected: {}", &text[..text.len().min(200)]);
            return Err(anyhow::anyhow!("Bundle rejected: {}", text));
        }

        self.stats.backruns_submitted.fetch_add(1, Ordering::Relaxed);

        // Extract bundle hash from response
        let bundle_hash = if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(hash_str) = json.get("result")
                .and_then(|r| r.get("bundleHash"))
                .and_then(|h| h.as_str())
            {
                hash_str.parse::<B256>().unwrap_or(B256::ZERO)
            } else { B256::ZERO }
        } else { B256::ZERO };

        info!(
            "Private backrun submitted: target={:?} bundle={:?} refund={}%",
            target_hash, bundle_hash, refund_pct
        );

        Ok(bundle_hash)
    }

    /// Submit a 3-TX JIT liquidity bundle via MEV-Share
    /// Bundle order: [TX1: mint] -> [victim tx by hash] -> [TX3: burn+collect]
    pub async fn submit_jit_pof_bundle(
        &self,
        target_hash: B256,
        mint_signed_tx: Vec<u8>,
        burn_signed_tx: Vec<u8>,
        target_block: u64,
        max_block: u64,
        refund_pct: u8,
    ) -> Result<B256> {
        use alloy::hex;
        use alloy::signers::Signer;

        let bundle_body = serde_json::json!([{
            "version": "v0.1",
            "inclusion": {
                "block": format!("0x{:x}", target_block),
                "maxBlock": format!("0x{:x}", max_block),
            },
            "body": [
                { "tx": format!("0x{}", hex::encode(&mint_signed_tx)), "canRevert": false },
                { "hash": format!("{:?}", target_hash) },
                { "tx": format!("0x{}", hex::encode(&burn_signed_tx)), "canRevert": false }
            ],
            "validity": {
                "refund": [{
                    "bodyIdx": 2,
                    "percent": refund_pct
                }]
            }
        }]);

        let request_body = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "mev_sendBundle",
            "params": bundle_body,
            "id": 1
        });

        let body_str = serde_json::to_string(&request_body)?;
        // DEBUG: Log first bundle body for debugging
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            warn!("[JIT-POF-DEBUG] Bundle request body (first): {}", &body_str[..body_str.len().min(4000)]);
        }
        let body_hash = alloy::primitives::keccak256(body_str.as_bytes());
        let body_hash_hex = format!("0x{:x}", body_hash);
        let signature = self.signer.sign_message(body_hash_hex.as_bytes()).await
            .map_err(|e| anyhow::anyhow!("JIT POF signing failed: {}", e))?;
        let sig_header = format!(
            "0x{:x}:0x{}",
            self.signer.address(),
            hex::encode(signature.as_bytes())
        );

        let resp = self.client
            .post(MEV_SHARE_BUNDLE_URL)
            .header("X-Flashbots-Signature", &sig_header)
            .header("Content-Type", "application/json")
            .body(body_str)
            .send()
            .await?;

        let text = resp.text().await?;

        if text.contains("error") {
            warn!("JIT POF bundle rejected: {}", &text[..text.len().min(500)]);
            return Err(anyhow::anyhow!("JIT bundle rejected: {}", text));
        }

        self.stats.backruns_submitted.fetch_add(1, Ordering::Relaxed);

        let bundle_hash = if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(hash_str) = json.get("result")
                .and_then(|r| r.get("bundleHash"))
                .and_then(|h| h.as_str())
            {
                hash_str.parse::<B256>().unwrap_or(B256::ZERO)
            } else { B256::ZERO }
        } else { B256::ZERO };

        info!(
            "[JIT-POF] Bundle submitted: target={:?} bundle={:?} refund={}%",
            target_hash, bundle_hash, refund_pct
        );

        Ok(bundle_hash)
    }
}
