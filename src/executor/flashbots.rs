#![allow(unused)]
use std::time::Duration;
use alloy::primitives::{Address, Bytes, TxHash, U256};
use anyhow::Result;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::types::Opportunity;
use super::bundle::Bundle;

/// Flashbots executor for submitting bundles
/// 
/// Flashbots allows submitting transaction bundles that are either
/// executed atomically or not at all. This prevents:
/// - Frontrunning by other bots
/// - Failed transactions wasting gas
/// - MEV value leakage to miners
pub struct FlashbotsExecutor {
    relay_url: String,
    signer_address: Address,
    client: Client,
}

impl FlashbotsExecutor {
    pub fn new(relay_url: String, signer_address: Address) -> Self {
        let client = Client::builder()
            .timeout(Duration::from_secs(3))
            .connect_timeout(Duration::from_secs(5))
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            relay_url,
            signer_address,
            client,
        }
    }

    /// Submit a bundle to Flashbots relay
    /// 
    /// Returns the bundle hash if successful
    pub async fn submit_bundle(&self, bundle: &Bundle) -> Result<String> {
        info!("📦 Submitting bundle with {} transactions to Flashbots", bundle.transactions.len());

        // Construct the Flashbots bundle request
        let request = FlashbotsRequest {
            jsonrpc: "2.0".to_string(),
            method: "eth_sendBundle".to_string(),
            params: vec![BundleParams {
                txs: bundle.transactions
                    .iter()
                    .map(|tx| format!("0x{}", alloy::hex::encode(tx)))
                    .collect(),
                block_number: format!("0x{:x}", bundle.target_block),
            }],
            id: 1,
        };

        debug!("Bundle request: {:?}", request);

        // Send to Flashbots relay
        let response = self.client
            .post(&self.relay_url)
            .json(&request)
            .send()
            .await?;

        if !response.status().is_success() {
            warn!("Flashbots relay returned error: {:?}", response.status());
            return Err(anyhow::anyhow!("Flashbots submission failed"));
        }

        let result: FlashbotsResponse = response.json().await?;
        
        if let Some(error) = result.error {
            warn!("Flashbots error: {:?}", error);
            return Err(anyhow::anyhow!("Flashbots error: {}", error.message));
        }

        info!("✅ Bundle submitted successfully: {:?}", result.result);
        
        Ok(result.result.unwrap_or_else(|| "unknown".to_string()))
    }

    /// Submit an opportunity as a Flashbots bundle
    pub async fn execute_opportunity(&self, opportunity: &Opportunity) -> Result<String> {
        info!("🎯 Executing {:?} opportunity", opportunity.strategy);
        
        // Convert opportunity to bundle
        let bundle = self.opportunity_to_bundle(opportunity)?;
        
        // Submit to Flashbots
        self.submit_bundle(&bundle).await
    }

    /// Convert an opportunity into a Flashbots bundle
    fn opportunity_to_bundle(&self, opportunity: &Opportunity) -> Result<Bundle> {
        let mut bundle = Bundle::new(opportunity.target_block);

        for tx in &opportunity.transactions {
            // TODO: Sign transaction with bot's private key
            // For now, just add raw transaction data
            bundle.add_transaction(tx.input.clone(), 500_000); // estimate
        }

        Ok(bundle)
    }

    /// Check bundle status (was it included?)
    pub async fn check_bundle_status(&self, bundle_hash: &str) -> Result<BundleStatus> {
        // Query Flashbots for bundle inclusion status
        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "flashbots_getBundleStats",
            "params": [{"bundleHash": bundle_hash}],
            "id": 1
        });

        debug!("Checking bundle status: {}", bundle_hash);

        let response = self.client
            .post(&self.relay_url)
            .json(&request)
            .send()
            .await?;

        if !response.status().is_success() {
            return Ok(BundleStatus::Failed);
        }

        let result: serde_json::Value = response.json().await?;
        
        // Parse the response
        if let Some(result_data) = result.get("result") {
            if let Some(is_included) = result_data.get("isSimulated").and_then(|v| v.as_bool()) {
                if is_included {
                    return Ok(BundleStatus::Included);
                }
            }
        }
        
        Ok(BundleStatus::Pending)
    }
}

#[derive(Debug, Serialize)]
struct FlashbotsRequest {
    jsonrpc: String,
    method: String,
    params: Vec<BundleParams>,
    id: u64,
}

#[derive(Debug, Serialize)]
struct BundleParams {
    txs: Vec<String>,
    #[serde(rename = "blockNumber")]
    block_number: String,
}

#[derive(Debug, Deserialize)]
struct FlashbotsResponse {
    result: Option<String>,
    error: Option<FlashbotsError>,
}

#[derive(Debug, Deserialize)]
struct FlashbotsError {
    code: i32,
    message: String,
}

#[derive(Debug, Clone, Copy)]
pub enum BundleStatus {
    Pending,
    Included,
    Failed,
}
