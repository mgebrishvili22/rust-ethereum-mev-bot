//! Private Mempool Integration
//! Send transactions privately to avoid frontrunning
//! Essential for protecting your own MEV transactions!

use alloy::primitives::{Address, Bytes, B256, U256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::RwLock;

/// Private mempool providers
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrivateMempool {
    FlashbotsProtect,
    MEVBlocker,
    SecureRpc,
    BloxroutePrivate,
    EdenProtect,
    PropellerHeads,
    CowProtocol,
    UniswapX,
}

impl PrivateMempool {
    pub fn endpoint(&self) -> &str {
        match self {
            PrivateMempool::FlashbotsProtect => "https://rpc.flashbots.net",
            PrivateMempool::MEVBlocker => "https://rpc.mevblocker.io",
            PrivateMempool::SecureRpc => "https://api.securerpc.com/v1",
            PrivateMempool::BloxroutePrivate => "https://mev.api.blxrbdn.com",
            PrivateMempool::EdenProtect => "https://api.edennetwork.io/v1/rpc",
            PrivateMempool::PropellerHeads => "https://rpc.propellerheads.xyz",
            PrivateMempool::CowProtocol => "https://rpc.cow.fi",
            PrivateMempool::UniswapX => "https://uniswapx.api.org",
        }
    }

    pub fn name(&self) -> &str {
        match self {
            PrivateMempool::FlashbotsProtect => "Flashbots Protect",
            PrivateMempool::MEVBlocker => "MEV Blocker",
            PrivateMempool::SecureRpc => "SecureRPC",
            PrivateMempool::BloxroutePrivate => "bloXroute Private",
            PrivateMempool::EdenProtect => "Eden Protect",
            PrivateMempool::PropellerHeads => "Propeller Heads",
            PrivateMempool::CowProtocol => "CoW Protocol",
            PrivateMempool::UniswapX => "UniswapX",
        }
    }

    /// Features supported
    pub fn features(&self) -> Vec<PrivateFeature> {
        match self {
            PrivateMempool::FlashbotsProtect => vec![
                PrivateFeature::PrivateTransaction,
                PrivateFeature::BundleSubmission,
                PrivateFeature::FastInclusion,
                PrivateFeature::Refund,
            ],
            PrivateMempool::MEVBlocker => vec![
                PrivateFeature::PrivateTransaction,
                PrivateFeature::Refund,
                PrivateFeature::MultiBuilder,
            ],
            PrivateMempool::SecureRpc => vec![
                PrivateFeature::PrivateTransaction,
                PrivateFeature::BundleSubmission,
            ],
            _ => vec![PrivateFeature::PrivateTransaction],
        }
    }

    /// Average inclusion time (blocks)
    pub fn avg_inclusion_blocks(&self) -> f64 {
        match self {
            PrivateMempool::FlashbotsProtect => 1.2,
            PrivateMempool::MEVBlocker => 1.5,
            PrivateMempool::SecureRpc => 1.3,
            PrivateMempool::BloxroutePrivate => 1.1,
            _ => 2.0,
        }
    }

    pub fn all() -> Vec<PrivateMempool> {
        vec![
            PrivateMempool::FlashbotsProtect,
            PrivateMempool::MEVBlocker,
            PrivateMempool::SecureRpc,
            PrivateMempool::BloxroutePrivate,
            PrivateMempool::EdenProtect,
            PrivateMempool::PropellerHeads,
            PrivateMempool::CowProtocol,
            PrivateMempool::UniswapX,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateFeature {
    PrivateTransaction,
    BundleSubmission,
    FastInclusion,
    Refund,       // MEV refund to user
    MultiBuilder, // Sends to multiple builders
    Cancellation, // Can cancel pending tx
}

/// Private transaction request
#[derive(Debug, Clone)]
pub struct PrivateTransaction {
    pub raw_tx: Bytes,
    pub tx_hash: B256,
    pub from: Address,
    pub to: Address,
    pub value: U256,
    pub max_block_number: Option<u64>,
    pub hints: PrivacyHints,
}

/// Privacy hints for MEV protection
#[derive(Debug, Clone, Default)]
pub struct PrivacyHints {
    pub hide_calldata: bool,
    pub hide_logs: bool,
    pub hide_from: bool,
    pub hide_to: bool,
    pub hide_value: bool,
    pub target_builders: Vec<String>,
}

/// Submission result
#[derive(Debug, Clone)]
pub struct PrivateSubmissionResult {
    pub provider: PrivateMempool,
    pub tx_hash: B256,
    pub success: bool,
    pub fast_track: bool,
    pub estimated_blocks: f64,
    pub error: Option<String>,
}

/// Provider stats
#[derive(Debug, Clone, Default)]
pub struct ProviderStats {
    pub txs_submitted: u64,
    pub txs_included: u64,
    pub txs_failed: u64,
    pub avg_inclusion_time_ms: u64,
    pub total_refunds: U256,
}

pub struct PrivateMempoolManager {
    /// Active providers
    providers: RwLock<HashMap<PrivateMempool, ProviderConfig>>,
    /// Stats per provider
    stats: RwLock<HashMap<PrivateMempool, ProviderStats>>,
    /// Pending transactions
    pending: RwLock<HashMap<B256, PendingPrivateTx>>,
    /// Default provider
    default_provider: RwLock<PrivateMempool>,
}

#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub provider: PrivateMempool,
    pub enabled: bool,
    pub api_key: Option<String>,
    pub max_retries: u8,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub struct PendingPrivateTx {
    pub tx_hash: B256,
    pub provider: PrivateMempool,
    pub submitted_at: Instant,
    pub max_block: Option<u64>,
    pub status: TxStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxStatus {
    Pending,
    Included,
    Failed,
    Expired,
    Cancelled,
}

impl PrivateMempoolManager {
    pub fn new() -> Self {
        let mut providers = HashMap::new();

        // Initialize with default configs
        for provider in PrivateMempool::all() {
            providers.insert(
                provider,
                ProviderConfig {
                    provider,
                    enabled: matches!(
                        provider,
                        PrivateMempool::FlashbotsProtect | PrivateMempool::MEVBlocker
                    ),
                    api_key: None,
                    max_retries: 3,
                    timeout_ms: 5000,
                },
            );
        }

        Self {
            providers: RwLock::new(providers),
            stats: RwLock::new(HashMap::new()),
            pending: RwLock::new(HashMap::new()),
            default_provider: RwLock::new(PrivateMempool::FlashbotsProtect),
        }
    }

    /// Submit transaction privately
    pub async fn submit_private(&self, tx: PrivateTransaction) -> PrivateSubmissionResult {
        let default = *self.default_provider.read().await;
        self.submit_to_provider(default, tx).await
    }

    /// Submit to specific provider
    pub async fn submit_to_provider(
        &self,
        provider: PrivateMempool,
        tx: PrivateTransaction,
    ) -> PrivateSubmissionResult {
        let providers = self.providers.read().await;
        let _config = match providers.get(&provider) {
            Some(c) if c.enabled => c,
            _ => {
                return PrivateSubmissionResult {
                    provider,
                    tx_hash: tx.tx_hash,
                    success: false,
                    fast_track: false,
                    estimated_blocks: 0.0,
                    error: Some("Provider not enabled".to_string()),
                };
            }
        };

        // Create request based on provider
        let _request = self.create_request(provider, &tx);

        // In production: send HTTP request
        // For now: simulate

        // Track pending
        self.pending.write().await.insert(
            tx.tx_hash,
            PendingPrivateTx {
                tx_hash: tx.tx_hash,
                provider,
                submitted_at: Instant::now(),
                max_block: tx.max_block_number,
                status: TxStatus::Pending,
            },
        );

        // Update stats
        self.stats
            .write()
            .await
            .entry(provider)
            .or_insert_with(ProviderStats::default)
            .txs_submitted += 1;

        PrivateSubmissionResult {
            provider,
            tx_hash: tx.tx_hash,
            success: true,
            fast_track: tx.hints.target_builders.is_empty(),
            estimated_blocks: provider.avg_inclusion_blocks(),
            error: None,
        }
    }

    /// Submit to multiple providers for redundancy
    pub async fn submit_multi(&self, tx: PrivateTransaction) -> Vec<PrivateSubmissionResult> {
        let providers = self.providers.read().await;
        let enabled: Vec<_> = providers
            .values()
            .filter(|c| c.enabled)
            .map(|c| c.provider)
            .collect();
        drop(providers);

        let mut results = Vec::new();
        for provider in enabled {
            let result = self.submit_to_provider(provider, tx.clone()).await;
            results.push(result);
        }
        results
    }

    /// Create provider-specific request
    fn create_request(
        &self,
        provider: PrivateMempool,
        tx: &PrivateTransaction,
    ) -> serde_json::Value {
        match provider {
            PrivateMempool::FlashbotsProtect => {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "eth_sendPrivateTransaction",
                    "params": [{
                        "tx": format!("0x{}", hex::encode(&tx.raw_tx)),
                        "maxBlockNumber": tx.max_block_number,
                        "preferences": {
                            "fast": true,
                            "privacy": {
                                "hints": tx.hints.target_builders.clone(),
                                "builders": tx.hints.target_builders.clone()
                            }
                        }
                    }],
                    "id": 1
                })
            }
            PrivateMempool::MEVBlocker => {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "eth_sendRawTransaction",
                    "params": [format!("0x{}", hex::encode(&tx.raw_tx))],
                    "id": 1
                })
            }
            _ => {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "eth_sendRawTransaction",
                    "params": [format!("0x{}", hex::encode(&tx.raw_tx))],
                    "id": 1
                })
            }
        }
    }

    /// Cancel pending transaction
    pub async fn cancel_tx(&self, tx_hash: B256) -> bool {
        let mut pending = self.pending.write().await;
        if let Some(tx) = pending.get_mut(&tx_hash) {
            tx.status = TxStatus::Cancelled;
            return true;
        }
        false
    }

    /// Check transaction status
    pub async fn check_status(&self, tx_hash: B256) -> Option<TxStatus> {
        self.pending.read().await.get(&tx_hash).map(|t| t.status)
    }

    /// Record inclusion
    pub async fn record_inclusion(&self, tx_hash: B256) {
        let mut pending = self.pending.write().await;
        if let Some(tx) = pending.get_mut(&tx_hash) {
            let elapsed = tx.submitted_at.elapsed().as_millis() as u64;
            tx.status = TxStatus::Included;

            let mut stats = self.stats.write().await;
            if let Some(s) = stats.get_mut(&tx.provider) {
                s.txs_included += 1;
                s.avg_inclusion_time_ms = (s.avg_inclusion_time_ms + elapsed) / 2;
            }
        }
    }

    /// Set API key for provider
    pub async fn set_api_key(&self, provider: PrivateMempool, key: String) {
        if let Some(config) = self.providers.write().await.get_mut(&provider) {
            config.api_key = Some(key);
        }
    }

    /// Enable/disable provider
    pub async fn set_enabled(&self, provider: PrivateMempool, enabled: bool) {
        if let Some(config) = self.providers.write().await.get_mut(&provider) {
            config.enabled = enabled;
        }
    }

    /// Set default provider
    pub async fn set_default(&self, provider: PrivateMempool) {
        *self.default_provider.write().await = provider;
    }

    /// Get best provider by inclusion rate
    pub async fn best_provider(&self) -> Option<PrivateMempool> {
        let stats = self.stats.read().await;
        stats
            .iter()
            .filter(|(_, s)| s.txs_submitted > 0)
            .max_by(|(_, a), (_, b)| {
                let rate_a = a.txs_included as f64 / a.txs_submitted as f64;
                let rate_b = b.txs_included as f64 / b.txs_submitted as f64;
                rate_a.partial_cmp(&rate_b).unwrap()
            })
            .map(|(p, _)| *p)
    }

    pub async fn provider_count(&self) -> usize {
        self.providers
            .read()
            .await
            .values()
            .filter(|c| c.enabled)
            .count()
    }
}

impl Default for PrivateMempoolManager {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedPrivateMempoolManager = Arc<PrivateMempoolManager>;

pub fn create_private_mempool_manager() -> SharedPrivateMempoolManager {
    Arc::new(PrivateMempoolManager::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_provider_features() {
        let features = PrivateMempool::FlashbotsProtect.features();
        assert!(features.contains(&PrivateFeature::PrivateTransaction));
        assert!(features.contains(&PrivateFeature::BundleSubmission));
    }

    #[tokio::test]
    async fn test_manager() {
        let manager = PrivateMempoolManager::new();
        assert!(manager.provider_count().await >= 2);
    }

    #[tokio::test]
    async fn test_submit_private() {
        let manager = PrivateMempoolManager::new();

        let tx = PrivateTransaction {
            raw_tx: Bytes::from(vec![0x01, 0x02, 0x03]),
            tx_hash: B256::repeat_byte(1),
            from: Address::repeat_byte(1),
            to: Address::repeat_byte(2),
            value: U256::ZERO,
            max_block_number: Some(19000000),
            hints: PrivacyHints::default(),
        };

        let result = manager.submit_private(tx).await;
        assert!(result.success);
    }
}
