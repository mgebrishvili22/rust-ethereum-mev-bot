use alloy::primitives::{Address, U256, B256};
use alloy::rpc::types::eth::Block;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, debug, warn};

// Uniswap V2/V3 Swap Topic Signatures
const UNIV2_SWAP_TOPIC: B256 = B256::from_slice(&[0xd7, 0x8a, 0xd9, 0x5a, 0x46, 0x6c, 0x27, 0x5a, 0x2d, 0x1f, 0x5e, 0x14, 0x20, 0x0f, 0x22, 0x05, 0x62, 0x33, 0x04, 0xda, 0xfa, 0x2b, 0x4d, 0x56, 0x16, 0x78, 0xdb, 0x3e, 0x92, 0xbb, 0x2a, 0x5b]);
const UNIV3_SWAP_TOPIC: B256 = B256::from_slice(&[0xc4, 0x20, 0x79, 0xf9, 0x4a, 0x1a, 0x04, 0xd1, 0x41, 0x35, 0x8a, 0xff, 0x91, 0x1d, 0x1b, 0xed, 0x48, 0x4a, 0x1d, 0xec, 0xa9, 0x09, 0x6b, 0x31, 0xc0, 0x27, 0xaf, 0xcd, 0x65, 0x29, 0x21, 0xc3]);

pub struct CompetitionTracker {
    pool_stats: Arc<RwLock<HashMap<Address, u128>>>, // Pool -> Last Winning Priority Fee
}

impl CompetitionTracker {
    pub fn new() -> Self {
        Self { pool_stats: Arc::new(RwLock::new(HashMap::new())) }
    }

    /// scan_block_elite: Now scans receipts for real pool touches
    pub async fn scan_block_elite(&self, block: &Block, receipts: &[alloy::rpc::types::eth::TransactionReceipt]) {
        let base_fee = block.header.base_fee_per_gas.unwrap_or(0);
        let mut stats = self.pool_stats.write().await;

        for receipt in receipts {
            let priority_fee = receipt.effective_gas_price.saturating_sub(base_fee);
            if priority_fee == 0 { continue; }

            for log in &receipt.logs {
                let topic0 = log.topics().first();
                if topic0 == Some(&UNIV2_SWAP_TOPIC) || topic0 == Some(&UNIV3_SWAP_TOPIC) {
                    // This transaction touched a pool! 
                    // Store the winning priority fee for this specific pool
                    stats.insert(log.address(), priority_fee);
                    debug!("[ELITE-CI] Detected winner in pool {:?}: {} gwei", log.address(), priority_fee / 1e9 as u128);
                }
            }
        }
    }

    pub async fn get_pool_target_bribe(&self, pool: &Address) -> u128 {
        let stats = self.pool_stats.read().await;
        stats.get(pool).cloned().unwrap_or(0)
    }
}

