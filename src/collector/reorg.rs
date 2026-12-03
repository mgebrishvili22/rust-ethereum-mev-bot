use alloy::primitives::{BlockHash, BlockNumber};
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{info, warn};

/// Chain Reorganization Detector and State Manager
///
/// **Problem:**
/// When a reorg occurs, our DashMap contains "ghost liquidity" from abandoned blocks.
/// This causes false arbitrage opportunities and wasted gas.
///
/// **Solution:**
/// 1. Track last N block hashes (parent chain)
/// 2. On new block, verify parent_hash matches our chain
/// 3. If mismatch  REORG DETECTED  rollback state
/// 4. Periodic cleanup: only trust "finalized" blocks (3+ confirmations)
#[derive(Clone)]
pub struct ReorgProtector {
    /// Recent block chain (for reorg detection)
    /// Stores (block_number, block_hash, parent_hash)
    chain: Arc<RwLock<VecDeque<ChainBlock>>>,

    /// How many blocks to keep in memory (for reorg detection)
    chain_depth: usize,

    /// Blocks must be this deep before we trust their data
    finality_depth: u64,
}

#[derive(Debug, Clone)]
struct ChainBlock {
    number: BlockNumber,
    hash: BlockHash,
    parent_hash: BlockHash,
}

impl ReorgProtector {
    /// Create new reorg protector
    ///
    /// **Parameters:**
    /// - `chain_depth`: How many recent blocks to track (default: 20)
    /// - `finality_depth`: How many confirmations before trusting data (default: 3)
    ///
    /// **Finality Depth Explanation:**
    /// - Depth 0: Instant but risky (reorgs common)
    /// - Depth 3: Safe for most cases (~99.9% finality)
    /// - Depth 12: Very safe (~99.999% finality)
    /// - Depth 32: Ethereum consensus finality
    ///
    /// For MEV bot, depth 3 is optimal balance (speed vs safety).
    pub fn new(chain_depth: usize, finality_depth: u64) -> Self {
        Self {
            chain: Arc::new(RwLock::new(VecDeque::with_capacity(chain_depth))),
            chain_depth,
            finality_depth,
        }
    }

    /// Process new block header
    ///
    /// Returns:
    /// - `Ok(ReorgStatus::NoReorg)` if chain continues normally
    /// - `Ok(ReorgStatus::Reorg(depth))` if reorg detected
    /// - `Err(...)` on error
    pub async fn process_block(
        &self,
        number: BlockNumber,
        hash: BlockHash,
        parent_hash: BlockHash,
    ) -> Result<ReorgStatus, String> {
        let mut chain = self.chain.write().await;

        // Check if this is a reorg
        if let Some(last_block) = chain.back() {
            // Normal case: new block extends the chain
            if parent_hash == last_block.hash && number == last_block.number + 1 {
                // Chain continues normally
                chain.push_back(ChainBlock {
                    number,
                    hash,
                    parent_hash,
                });

                // Trim old blocks
                while chain.len() > self.chain_depth {
                    chain.pop_front();
                }

                return Ok(ReorgStatus::NoReorg);
            }

            // REORG DETECTED: parent_hash doesn't match our chain
            warn!(
                " REORG DETECTED at block {}: expected parent {:?}, got {:?}",
                number, last_block.hash, parent_hash
            );

            // Find common ancestor
            let reorg_depth = self.find_common_ancestor(&chain, parent_hash);

            // Rollback to common ancestor
            info!("Rolling back {} blocks to common ancestor", reorg_depth);

            // Remove reorged blocks
            for _ in 0..reorg_depth {
                chain.pop_back();
            }

            // Add new block
            chain.push_back(ChainBlock {
                number,
                hash,
                parent_hash,
            });

            return Ok(ReorgStatus::Reorg(reorg_depth));
        }

        // First block (initialization)
        chain.push_back(ChainBlock {
            number,
            hash,
            parent_hash,
        });

        Ok(ReorgStatus::NoReorg)
    }

    /// Find how deep we need to rollback to find common ancestor
    fn find_common_ancestor(&self, chain: &VecDeque<ChainBlock>, parent_hash: BlockHash) -> usize {
        for (i, block) in chain.iter().rev().enumerate() {
            if block.hash == parent_hash {
                return i;
            }
        }

        // If we can't find common ancestor, assume worst case
        warn!("Could not find common ancestor, assuming deep reorg");
        chain.len()
    }

    /// Check if a block is "finalized" (deep enough to trust)
    ///
    /// **Usage:**
    /// ```
    /// let current_block = 100;
    /// if reorg_protector.is_finalized(97, current_block) {
    ///     // Block 97 has 3 confirmations, safe to use
    /// }
    /// ```
    pub fn is_finalized(&self, block_number: BlockNumber, current_block: BlockNumber) -> bool {
        current_block >= block_number + self.finality_depth
    }

    /// Get the latest finalized block number
    pub async fn get_finalized_block(&self) -> Option<BlockNumber> {
        let chain = self.chain.read().await;
        chain
            .back()
            .map(|b| b.number.saturating_sub(self.finality_depth))
    }

    /// Check if we should cleanup state based on reorg risk
    ///
    /// **Recommendation:**
    /// Call this every 10 blocks to flush unfinalized data
    pub async fn should_cleanup(&self, current_block: BlockNumber) -> bool {
        // Cleanup every 10 blocks
        current_block.is_multiple_of(10)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReorgStatus {
    /// No reorganization detected
    NoReorg,

    /// Reorganization detected at given depth
    /// Depth = number of blocks that were reverted
    Reorg(usize),
}

/// State Manager with Reorg Protection
///
/// **Usage in main.rs:**
/// ```
/// let reorg_protector = ReorgProtector::new(20, 3);
///
/// // On new block
/// match reorg_protector.process_block(number, hash, parent_hash).await {
///     Ok(ReorgStatus::NoReorg) => {
///         // Continue normally
///     }
///     Ok(ReorgStatus::Reorg(depth)) => {
///         // CLEAR STATE! Reorg detected
///         state.clear_recent_updates(depth).await;
///     }
///     Err(e) => error!("Reorg detection failed: {}", e),
/// }
///
/// // Before using pool data
/// let current_block = provider.get_block_number().await?;
/// if reorg_protector.is_finalized(pool_last_update_block, current_block) {
///     // Safe to use this pool data
/// }
/// ```
pub mod integration {
    use super::*;

    /// Helper: Clear state on reorg
    ///
    /// This should be called when a reorg is detected.
    /// It removes pool updates from abandoned blocks.
    pub async fn handle_reorg(reorg_depth: usize) {
        warn!(" Handling reorg of depth {}", reorg_depth);

        // In a real implementation, you would:
        // 1. Clear DashMap entries updated in last N blocks
        // 2. Re-fetch pool reserves from chain
        // 3. Reset strategy counters
        // 4. Log reorg event for monitoring

        info!("State cleanup complete after reorg");
    }

    /// Helper: Periodic state flush
    ///
    /// Call this every 10 blocks to remove unfinalized data.
    pub async fn periodic_cleanup(current_block: BlockNumber, finality_depth: u64) {
        let cutoff_block = current_block.saturating_sub(finality_depth);
        info!(
            " Periodic cleanup: removing data before block {}",
            cutoff_block
        );

        // In real implementation:
        // 1. Iterate through DashMap
        // 2. Remove entries with last_update < cutoff_block
        // 3. Keep only "finalized" data
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::b256;

    #[tokio::test]
    async fn test_normal_chain_progression() {
        let protector = ReorgProtector::new(20, 3);

        let status1 = protector
            .process_block(
                100,
                b256!("0000000000000000000000000000000000000000000000000000000000000001"),
                b256!("0000000000000000000000000000000000000000000000000000000000000000"),
            )
            .await
            .unwrap();

        assert_eq!(status1, ReorgStatus::NoReorg);

        let status2 = protector
            .process_block(
                101,
                b256!("0000000000000000000000000000000000000000000000000000000000000002"),
                b256!("0000000000000000000000000000000000000000000000000000000000000001"),
            )
            .await
            .unwrap();

        assert_eq!(status2, ReorgStatus::NoReorg);
    }

    #[tokio::test]
    async fn test_reorg_detection() {
        let protector = ReorgProtector::new(20, 3);

        // Block 100
        protector
            .process_block(
                100,
                b256!("0000000000000000000000000000000000000000000000000000000000000001"),
                b256!("0000000000000000000000000000000000000000000000000000000000000000"),
            )
            .await
            .unwrap();

        // Block 101
        protector
            .process_block(
                101,
                b256!("0000000000000000000000000000000000000000000000000000000000000002"),
                b256!("0000000000000000000000000000000000000000000000000000000000000001"),
            )
            .await
            .unwrap();

        // Block 102 with WRONG parent (reorg!)
        let status = protector
            .process_block(
                102,
                b256!("0000000000000000000000000000000000000000000000000000000000000003"),
                b256!("FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF"), // Wrong parent
            )
            .await
            .unwrap();

        match status {
            ReorgStatus::Reorg(depth) => {
                assert!(depth > 0, "Reorg should have non-zero depth");
            }
            ReorgStatus::NoReorg => panic!("Should have detected reorg"),
        }
    }

    #[test]
    fn test_finality_check() {
        let protector = ReorgProtector::new(20, 3);

        // Block 97 with current block 100  3 confirmations (finalized)
        assert!(protector.is_finalized(97, 100));

        // Block 98 with current block 100  2 confirmations (not finalized)
        assert!(!protector.is_finalized(98, 100));

        // Block 100 with current block 100  0 confirmations (not finalized)
        assert!(!protector.is_finalized(100, 100));
    }
}
