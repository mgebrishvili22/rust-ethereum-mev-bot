//! Builder Client — Low-latency individual builder communication
//!
//! Handles:
//! - eth_sendBundle (standard Flashbots protocol)
//! - mev_sendBundle (MEV-Share / Matchmaker protocol)
//! - X-Flashbots-Signature header signing (EIP-191)
//! - Persistent connections via ConnectionPool
//! - Per-request latency tracking

use alloy::hex;
use alloy::primitives::keccak256;
use alloy::signers::local::PrivateKeySigner;
use alloy::signers::Signer;
use anyhow::Result;
use reqwest::Client;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use super::connection_pool::ConnectionPool;
use super::latency_tracker::LatencyTracker;
use super::types::*;

/// Single builder client with persistent connection and signing
pub struct BuilderClient {
    /// Connection pool (shared, provides pre-warmed HTTP clients)
    pool: Arc<ConnectionPool>,
    /// Latency tracker (shared across all builders)
    latency: Arc<LatencyTracker>,
    /// Searcher private key signer (for X-Flashbots-Signature)
    signer: PrivateKeySigner,
    /// Raw private key string for cloning signer into parallel tasks
    signer_key: String,
}

impl BuilderClient {
    pub fn new(
        pool: Arc<ConnectionPool>,
        latency: Arc<LatencyTracker>,
        signer: PrivateKeySigner,
    ) -> Self {
        Self {
            pool,
            latency,
            signer_key: String::new(), // Set via from_key
            signer,
        }
    }

    pub fn from_key(
        pool: Arc<ConnectionPool>,
        latency: Arc<LatencyTracker>,
        key: &str,
    ) -> Result<Self> {
        let signer: PrivateKeySigner = key.parse()?;
        Ok(Self {
            pool,
            latency,
            signer,
            signer_key: key.to_string(),
        })
    }

    /// FIX BUG14: Create from a pre-parsed signer — avoids re-parsing the private key string
    /// on every spawned submission task (was up to 36 parses per bundle submission).
    pub fn from_signer(
        pool: Arc<ConnectionPool>,
        latency: Arc<LatencyTracker>,
        signer: PrivateKeySigner,
    ) -> Self {
        Self {
            pool,
            latency,
            signer_key: String::new(),
            signer,
        }
    }

    /// Get a clone of the signer (for parallel submission tasks)
    /// FIX BUG14: Now just clones the already-parsed signer instead of re-parsing from key string
    pub fn get_signer_clone(&self) -> PrivateKeySigner {
        self.signer.clone()
    }

    /// EIP-191 signing for X-Flashbots-Signature header
    async fn sign_payload(&self, body: &str) -> Result<String> {
        let body_hash = keccak256(body.as_bytes());
        let body_hash_hex = format!("0x{:x}", body_hash);
        let signature = self.signer.sign_message(body_hash_hex.as_bytes()).await?;
        Ok(format!(
            "0x{:x}:0x{}",
            self.signer.address(),
            hex::encode(signature.as_bytes())
        ))
    }

    /// Submit a bundle via eth_sendBundle to a single builder
    pub async fn send_bundle(
        &self,
        builder_name: &str,
        bundle: &RelayBundle,
    ) -> BuilderSubmissionResult {
        let start = Instant::now();

        // Get the pre-warmed HTTP client for this builder
        let client = match self.pool.get_client(builder_name).await {
            Some(c) => c,
            None => {
                return BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: String::new(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some("Builder not registered in connection pool".to_string()),
                    latency: start.elapsed(),
                    submitted_at: start,
                };
            }
        };

        let builders_list = self.pool.get_enabled_builders().await;
        let endpoint = match builders_list.iter().find(|(n, _, _)| n == builder_name) {
            Some((_, _, ep)) => ep.clone(),
            None => {
                return BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: String::new(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some("Builder endpoint not found".to_string()),
                    latency: start.elapsed(),
                    submitted_at: start,
                };
            }
        };

        // Build the JSON-RPC request
        let params = EthSendBundleParams {
            txs: bundle.transactions.clone(),
            block_number: format!("0x{:x}", bundle.target_block),
            min_timestamp: bundle.min_timestamp,
            max_timestamp: bundle.max_timestamp,
            reverting_tx_hashes: bundle.reverting_tx_hashes.clone(),
            builders: None, // Direct builder RPC doesn't need builders param
            replacement_uuid: bundle.replacement_uuid.clone(),
        };

        let request = JsonRpcRequest::new("eth_sendBundle", vec![params]);
        let body = match serde_json::to_string(&request) {
            Ok(b) => b,
            Err(e) => {
                return BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: endpoint.url.clone(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some(format!("JSON serialization failed: {}", e)),
                    latency: start.elapsed(),
                    submitted_at: start,
                };
            }
        };

        // Sign the request
        let signature = match self.sign_payload(&body).await {
            Ok(sig) => sig,
            Err(e) => {
                return BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: endpoint.url.clone(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some(format!("Signing failed: {}", e)),
                    latency: start.elapsed(),
                    submitted_at: start,
                };
            }
        };

        // Send the request
        let mut req = client
            .post(&endpoint.url)
            .header("Content-Type", "application/json");

        if endpoint.requires_signature {
            req = req.header("X-Flashbots-Signature", &signature);
        }

        let result = req.body(body).send().await;
        let latency = start.elapsed();

        match result {
            Ok(resp) => {
                let status = resp.status();
                match resp.text().await {
                    Ok(text) => {
                        // Parse response
                        let (accepted, bundle_hash, error) =
                            Self::parse_builder_response(&text, status.as_u16());

                        if accepted {
                            self.latency.record_success(builder_name, latency).await;
                        } else {
                            self.latency
                                .record_failure(
                                    builder_name,
                                    latency,
                                    error.as_deref().unwrap_or("rejected"),
                                )
                                .await;
                        }

                        BuilderSubmissionResult {
                            builder: builder_name.to_string(),
                            url: endpoint.url.clone(),
                            accepted,
                            bundle_hash,
                            error,
                            latency,
                            submitted_at: start,
                        }
                    }
                    Err(e) => {
                        self.latency
                            .record_failure(builder_name, latency, &e.to_string())
                            .await;
                        BuilderSubmissionResult {
                            builder: builder_name.to_string(),
                            url: endpoint.url.clone(),
                            accepted: false,
                            bundle_hash: None,
                            error: Some(format!("Response body read failed: {}", e)),
                            latency,
                            submitted_at: start,
                        }
                    }
                }
            }
            Err(e) => {
                self.latency
                    .record_failure(builder_name, latency, &e.to_string())
                    .await;
                BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: endpoint.url.clone(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some(format!("HTTP request failed: {}", e)),
                    latency,
                    submitted_at: start,
                }
            }
        }
    }

    /// Submit a bundle via mev_sendBundle (MEV-Share protocol)
    pub async fn send_mev_share_bundle(
        &self,
        builder_name: &str,
        bundle: &RelayBundle,
    ) -> BuilderSubmissionResult {
        let start = Instant::now();

        let client = match self.pool.get_client(builder_name).await {
            Some(c) => c,
            None => {
                return BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: String::new(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some("Builder not registered".to_string()),
                    latency: start.elapsed(),
                    submitted_at: start,
                };
            }
        };

        let builders_list = self.pool.get_enabled_builders().await;
        let endpoint = match builders_list.iter().find(|(n, _, _)| n == builder_name) {
            Some((_, _, ep)) => ep.clone(),
            None => {
                return BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: String::new(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some("Builder endpoint not found".to_string()),
                    latency: start.elapsed(),
                    submitted_at: start,
                };
            }
        };

        // Convert transactions to MEV-Share body format
        let body_items: Vec<MevShareBody> = bundle
            .transactions
            .iter()
            .map(|tx| MevShareBody::Tx {
                tx: tx.clone(),
                can_revert: false,
            })
            .collect();

        let params = MevSendBundleParams {
            version: "v0.1".to_string(),
            inclusion: MevShareInclusion {
                block: format!("0x{:x}", bundle.target_block),
                // FIX BUG20: Reduced from +5 to +2 blocks for time-sensitive MEV
                max_block: format!("0x{:x}", bundle.target_block + 2),
            },
            body: body_items,
            privacy: bundle.privacy.as_ref().map(|p| MevSharePrivacyParams {
                builders: Some(p.builders.clone()),
                hints: Some(p.hints.clone()),
            }),
            validity: None,
        };

        let request = JsonRpcRequest::new("mev_sendBundle", vec![params]);
        let body_str = match serde_json::to_string(&request) {
            Ok(b) => b,
            Err(e) => {
                return BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: endpoint.url.clone(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some(format!("JSON serialization failed: {}", e)),
                    latency: start.elapsed(),
                    submitted_at: start,
                };
            }
        };

        let signature = match self.sign_payload(&body_str).await {
            Ok(sig) => sig,
            Err(e) => {
                return BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: endpoint.url.clone(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some(format!("Signing failed: {}", e)),
                    latency: start.elapsed(),
                    submitted_at: start,
                };
            }
        };

        let result = client
            .post(&endpoint.url)
            .header("Content-Type", "application/json")
            .header("X-Flashbots-Signature", &signature)
            .body(body_str)
            .send()
            .await;

        let latency = start.elapsed();

        match result {
            Ok(resp) => {
                let status = resp.status();
                match resp.text().await {
                    Ok(text) => {
                        let (accepted, bundle_hash, error) =
                            Self::parse_builder_response(&text, status.as_u16());

                        if accepted {
                            self.latency.record_success(builder_name, latency).await;
                        } else {
                            self.latency
                                .record_failure(
                                    builder_name,
                                    latency,
                                    error.as_deref().unwrap_or("rejected"),
                                )
                                .await;
                        }

                        BuilderSubmissionResult {
                            builder: builder_name.to_string(),
                            url: endpoint.url.clone(),
                            accepted,
                            bundle_hash,
                            error,
                            latency,
                            submitted_at: start,
                        }
                    }
                    Err(e) => {
                        self.latency
                            .record_failure(builder_name, latency, &e.to_string())
                            .await;
                        BuilderSubmissionResult {
                            builder: builder_name.to_string(),
                            url: endpoint.url.clone(),
                            accepted: false,
                            bundle_hash: None,
                            error: Some(format!("Response read failed: {}", e)),
                            latency,
                            submitted_at: start,
                        }
                    }
                }
            }
            Err(e) => {
                self.latency
                    .record_failure(builder_name, latency, &e.to_string())
                    .await;
                BuilderSubmissionResult {
                    builder: builder_name.to_string(),
                    url: endpoint.url.clone(),
                    accepted: false,
                    bundle_hash: None,
                    error: Some(format!("HTTP request failed: {}", e)),
                    latency,
                    submitted_at: start,
                }
            }
        }
    }

    /// Parse a builder JSON-RPC response
    fn parse_builder_response(
        text: &str,
        status_code: u16,
    ) -> (bool, Option<String>, Option<String>) {
        // Non-2xx = rejected
        if status_code >= 400 {
            return (
                false,
                None,
                Some(format!("HTTP {}: {}", status_code, &text[..text.len().min(200)])),
            );
        }

        // Parse JSON-RPC response
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(text) {
            // Check for error
            if let Some(error) = json.get("error") {
                let msg = error
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("unknown error");
                return (false, None, Some(msg.to_string()));
            }

            // Extract bundle hash from result
            if let Some(result) = json.get("result") {
                let bundle_hash = result
                    .get("bundleHash")
                    .and_then(|h| h.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| result.as_str().map(|s| s.to_string()));

                return (true, bundle_hash, None);
            }

            // Some builders return empty result on success
            return (true, None, None);
        }

        // Fallback: non-JSON response
        if status_code < 300 {
            (true, None, None)
        } else {
            (
                false,
                None,
                Some(format!("Non-JSON response (HTTP {}): {}", status_code, &text[..text.len().min(200)])),
            )
        }
    }
}
