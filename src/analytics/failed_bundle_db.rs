use serde::{Deserialize, Serialize};
use alloy::primitives::{B256};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedBundleEnvironment {
    pub timestamp: u64,
    pub block_number: u64,
    pub tx_hash: B256,
    pub strategy_name: String,
    
    // Environment Metrics
    pub mempool_density: usize,
    pub competitor_count: usize,
    pub gas_price_gwei: f64,
    pub base_fee_gwei: f64,
    
    // Outcome
    pub failure_reason: String,
    pub relay_responses: Vec<RelayResponse>,
    
    // State context
    pub state_hash: B256,
    pub reorg_probability: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayResponse {
    pub relay_name: String,
    pub latency_ms: u64,
    pub status: String,
}

pub struct FailedBundleDB {
    base_dir: std::path::PathBuf,
}

impl FailedBundleDB {
    pub fn new() -> Self {
        let base_dir = std::path::PathBuf::from("data/analytics/failed_bundles");
        if !base_dir.exists() {
            let _ = std::fs::create_dir_all(&base_dir);
        }
        Self { base_dir }
    }

    pub fn record_failure(&self, env: FailedBundleEnvironment) {
        let filename = format!("{}_{}.json", env.block_number, env.tx_hash);
        let path = self.base_dir.join(filename);
        if let Ok(json) = serde_json::to_string_pretty(&env) {
            let _ = std::fs::write(path, json);
        }
    }

    pub fn current_timestamp() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
    }
}
