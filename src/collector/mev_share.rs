//! MEV-Share Private Mempool Integration (2026)
//!
//! Access private order flow from Flashbots Protect users.
//! Simplified version without tokio_tungstenite dependency.

use alloy::primitives::{Address, B256, Bytes, TxHash, U256};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use crate::collector::CollectorEvent;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static NEXT_MEVSHARE_RPC_ID: AtomicU64 = AtomicU64::new(1);

fn instant_now() -> Instant {
    Instant::now()
}

// MEV-Share endpoints
pub const MEV_SHARE_SSE: &str = "https://mev-share.flashbots.net";
pub const MEV_SHARE_BUNDLE_API: &str = "https://relay.flashbots.net";

/// Hints provided by MEV-Share about a pending transaction
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MevShareHint {
    pub hash: Option<TxHash>,
    pub hints: Vec<Hint>,
    /// Per-transaction fields from the source MEV-Share event. Keep these
    /// separate from the event-level hash: that hash can identify a bundle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_txs: Vec<MevShareTxHint>,
    #[serde(default)]
    pub valid_from: u64,
    #[serde(default)]
    pub valid_until: u64,
    pub id: String,
    #[serde(skip, default = "instant_now")]
    pub observed_at: Instant,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct MevShareTxHint {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hash: Option<TxHash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<Address>,
    #[serde(rename = "functionSelector", default, skip_serializing_if = "Option::is_none")]
    pub function_selector: Option<String>,
    #[serde(rename = "callData", default, skip_serializing_if = "Option::is_none")]
    pub call_data: Option<Bytes>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum Hint {
    #[serde(rename = "contract_address")]
    ContractAddress { address: Address },
    #[serde(rename = "function_selector")]
    FunctionSelector { selector: [u8; 4] },
    #[serde(rename = "logs")]
    Logs { logs: Vec<LogHint> },
    #[serde(rename = "hash")]
    TxHash { hash: TxHash },
    #[serde(rename = "calldata")]
    CalldataHash { hash: [u8; 32] },
    #[serde(rename = "gas_limit")]
    GasLimit { limit: u64 },
    #[serde(rename = "value")]
    Value { amount: U256 },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LogHint {
    pub address: Address,
    pub topics: Vec<[u8; 32]>,
    pub data: Option<Bytes>,
}

/// MEV-Share bundle — Flashbots `mev_sendBundle` v0.1 schema. The body is the hinted tx
/// (by hash) followed by our signed backrun, so our tx executes RIGHT AFTER the victim's
/// swap against its real post-swap state (no staleness) — the latency-immune channel.
#[derive(Debug, Clone, Serialize)]
pub struct MevShareBundle {
    pub version: String, // "v0.1"
    pub inclusion: Inclusion,
    pub body: Vec<BundleItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privacy: Option<MevSharePrivacy>,
}

/// Optional builder routing for the MEV-Share node. An unset list preserves
/// the relay's default routing configuration.
#[derive(Debug, Clone, Serialize)]
pub struct MevSharePrivacy {
    pub builders: Vec<String>,
}

impl MevSharePrivacy {
    pub fn from_env() -> Result<Option<Self>> {
        let Ok(raw) = std::env::var("MEVSHARE_BUILDERS") else {
            return Ok(None);
        };
        let mut builders = Vec::new();
        for builder in raw.split(',').map(str::trim).filter(|name| !name.is_empty()) {
            if builder.len() > 64
                || !builder
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
            {
                anyhow::bail!("MEVSHARE_BUILDERS must be a comma-separated list of builder names");
            }
            if !builders.iter().any(|existing| existing == builder) {
                builders.push(builder.to_string());
            }
        }
        Ok((!builders.is_empty()).then_some(Self { builders }))
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Inclusion {
    pub block: String, // "0x<hex>"
    #[serde(rename = "maxBlock", skip_serializing_if = "Option::is_none")]
    pub max_block: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum BundleItem {
    MevShareTx { hash: String },
    SignedTx {
        tx: String,
        #[serde(rename = "canRevert")]
        can_revert: bool,
    },
}

#[derive(Debug, Clone)]
pub struct MevShareSimulationReceipt {
    pub request_id: u64,
    pub response_id: Option<String>,
    pub result: serde_json::Value,
    pub result_hash: B256,
}

#[derive(Debug, Clone)]
pub struct MevShareSubmissionReceipt {
    pub request_id: u64,
    pub response_id: Option<String>,
    pub bundle_hash: TxHash,
}

/// Simulate the exact MEV-Share body and transaction order before submission.
/// `mev_simBundle` uses its simulation schema (`beta-1`) and carries simOptions
/// inside the bundle object; `mev_sendBundle` continues to use `v0.1`.
pub async fn simulate_mev_share_bundle(
    bundle: MevShareBundle,
    signer: &alloy::signers::local::PrivateKeySigner,
    parent_block: u64,
    target_block: u64,
) -> Result<MevShareSimulationReceipt> {
    use alloy::primitives::keccak256;
    use alloy::signers::Signer;

    let privacy = bundle.privacy.clone();
    let mut simulation_bundle = serde_json::json!({
        "version": "beta-1",
        "inclusion": bundle.inclusion,
        "body": bundle.body,
        "validity": {
            "refund": [],
            "refundConfig": []
        },
        "simOptions": {
            "parentBlock": format!("0x{:x}", parent_block),
            "blockNumber": target_block
        }
    });
    if let Some(privacy) = privacy {
        simulation_bundle["privacy"] = serde_json::to_value(privacy)?;
    }
    let request_id = NEXT_MEVSHARE_RPC_ID.fetch_add(1, Ordering::Relaxed);
    let rpc = serde_json::json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "mev_simBundle",
        "params": [simulation_bundle]
    });
    let body = serde_json::to_string(&rpc)?;
    let body_hash = keccak256(body.as_bytes());
    let signature = signer.sign_message(format!("0x{:x}", body_hash).as_bytes()).await?;
    let header = format!("0x{:x}:0x{}", signer.address(), hex::encode(signature.as_bytes()));

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(
            std::env::var("MEVSHARE_SIM_TIMEOUT_MS")
                .ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(2_000).clamp(250, 5_000),
        ))
        .build()?;
    let response = client
        .post(MEV_SHARE_BUNDLE_API)
        .header("Content-Type", "application/json")
        .header("X-Flashbots-Signature", header)
        .body(body)
        .send()
        .await?;
    let status = response.status();
    let value: serde_json::Value = response.json().await.unwrap_or_default();
    if !status.is_success() || value.get("error").is_some() {
        return Err(anyhow::anyhow!(
            "MEV-Share simulation rejected: request_id={} response_id={} status={} response={}",
            request_id,
            value.get("id").map(ToString::to_string).unwrap_or_else(|| "missing".to_string()),
            status,
            value
        ));
    }
    let result = value.get("result").cloned().unwrap_or_else(|| value.clone());
    if result.get("success").and_then(|v| v.as_bool()) != Some(true) {
        return Err(anyhow::anyhow!(
            "MEV-Share bundle simulation failed: request_id={} response_id={} result={}",
            request_id,
            value.get("id").map(ToString::to_string).unwrap_or_else(|| "missing".to_string()),
            result
        ));
    }
    let result_hash = alloy::primitives::keccak256(serde_json::to_vec(&result)?);
    Ok(MevShareSimulationReceipt {
        request_id,
        response_id: value.get("id").map(ToString::to_string),
        result,
        result_hash,
    })
}

/// MEV-Share listener (simplified polling version)
pub struct MevShareListener {
    event_tx: crate::collector::EventSender,
}

impl MevShareListener {
    pub fn new(event_tx: crate::collector::EventSender) -> Self {
        Self { event_tx }
    }

    pub async fn start(&self) -> Result<()> {
        info!(" MEV-Share listener initialized (polling mode)");

        let client = reqwest::Client::new();

        loop {
            match client
                .get(MEV_SHARE_SSE)
                .header("Accept", "application/json")
                .send()
                .await
            {
                Ok(resp) => {
                    if let Ok(text) = resp.text().await {
                        for line in text.lines() {
                            if line.starts_with("data: ") {
                                if let Ok(hint) = serde_json::from_str::<MevShareHint>(&line[6..]) {
                                    debug!(" MEV-Share hint: {:?}", hint.id);
                                    let _ = self.event_tx.send(CollectorEvent::MevShareHint(hint));
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!("MEV-Share request failed: {:?}", e);
                }
            }

            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
    }
}

/// Submit a bundle to the Flashbots MEV-Share relay (`mev_sendBundle`). Auth uses the
/// Flashbots EIP-191 scheme: `X-Flashbots-Signature: 0x{address}:0x{sig}` where sig signs
/// the keccak256 of the JSON body (same scheme as eth_sendBundle). The previous version
/// sent a literal `:placeholder` signature — the relay would always 401-reject it.
pub async fn submit_mev_share_bundle(
    bundle: MevShareBundle,
    signer: &alloy::signers::local::PrivateKeySigner,
) -> Result<MevShareSubmissionReceipt> {
    use alloy::primitives::keccak256;
    use alloy::signers::Signer;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()?;
    let request_id = NEXT_MEVSHARE_RPC_ID.fetch_add(1, Ordering::Relaxed);
    let rpc = serde_json::json!({
        "jsonrpc": "2.0", "id": request_id, "method": "mev_sendBundle", "params": [bundle]
    });
    let body_str = serde_json::to_string(&rpc)?;

    let body_hash = keccak256(body_str.as_bytes());
    let body_hash_hex = format!("0x{:x}", body_hash);
    let sig = signer.sign_message(body_hash_hex.as_bytes()).await?;
    let sig_header = format!("0x{:x}:0x{}", signer.address(), hex::encode(sig.as_bytes()));

    let response = client
        .post(MEV_SHARE_BUNDLE_API)
        .header("Content-Type", "application/json")
        .header("X-Flashbots-Signature", sig_header)
        .body(body_str)
        .send()
        .await?;

    let status = response.status();
    let val: serde_json::Value = response.json().await.unwrap_or_default();
    if status.is_success() && val.get("error").is_none() {
        if let Some(h) = val.get("result").and_then(|r| r.get("bundleHash")).or_else(|| val.get("bundleHash")).and_then(|h| h.as_str()) {
            let bundle_hash = h.parse::<TxHash>().map_err(|e| anyhow::anyhow!("invalid MEV-Share bundleHash: {}", e))?;
            return Ok(MevShareSubmissionReceipt {
                request_id,
                response_id: val.get("id").map(ToString::to_string),
                bundle_hash,
            });
        }
        if let Some(h) = val.get("result").and_then(|r| r.as_str()) {
            let bundle_hash = h.parse::<TxHash>().map_err(|e| anyhow::anyhow!("invalid MEV-Share bundleHash: {}", e))?;
            return Ok(MevShareSubmissionReceipt {
                request_id,
                response_id: val.get("id").map(ToString::to_string),
                bundle_hash,
            });
        }
    }
    Err(anyhow::anyhow!(
        "MEV-Share relay rejected bundle: request_id={} response_id={} status={} resp={}",
        request_id,
        val.get("id").map(ToString::to_string).unwrap_or_else(|| "missing".to_string()),
        status,
        val
    ))
}

/// Analyze hints to determine opportunity type
pub fn analyze_hints(hint: &MevShareHint) -> Option<OpportunityType> {
    let mut selector: Option<[u8; 4]> = None;

    for h in &hint.hints {
        match h {
            Hint::ContractAddress { .. } => {}
            Hint::FunctionSelector { selector: sel } => selector = Some(*sel),
            _ => {}
        }
    }

    // Known swap selectors
    const SWAP_EXACT_TOKENS: [u8; 4] = [0x38, 0xed, 0x17, 0x39];
    const SWAP_EXACT_ETH: [u8; 4] = [0x7f, 0xf3, 0x6a, 0xb5];
    const EXACT_INPUT_SINGLE: [u8; 4] = [0x41, 0x4b, 0xf3, 0x89];

    if let Some(sel) = selector {
        if sel == SWAP_EXACT_TOKENS || sel == SWAP_EXACT_ETH || sel == EXACT_INPUT_SINGLE {
            return Some(OpportunityType::Swap);
        }
    }

    None
}

#[derive(Debug, Clone, Copy)]
pub enum OpportunityType {
    Swap,
    LiquidityAdd,
    LiquidityRemove,
    Unknown,
}
