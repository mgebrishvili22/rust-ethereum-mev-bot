//! # Bundle Lifecycle Management (Priority #4 Optimization)
//!
//! ## Problem
//! When a bundle misses its target block, the opportunity is **discarded**.
//! But MEV opportunities often remain valid for 2-3 blocks if state hasn't changed.
//!
//! ## Solution
//! Track pending bundles and automatically retry them with:
//! - Re-simulation on new block state
//! - Increased bribe (competition adjustment)
//! - Max retry limit (avoid spam)
//!
//! ## Lifecycle Flow
//! ```text
//! Submit Bundle  Block N
//!       
//!   [Missed]  Block N+1
//!       
//!   Re-simulate on new state
//!       > Still Profitable?  Retry with +10% bribe
//!       > Not Profitable?  Drop
//! ```

use alloy::primitives::{Address, TxHash, U256};
use anyhow::Result;
use dashmap::DashMap;
use std::sync::Arc;
use tracing::{debug, info, warn};

use crate::simulator::RevmSimulator;
use crate::types::Opportunity;

/// Maximum number of blocks to retry a bundle
const MAX_RETRY_BLOCKS: u8 = 4; // 2026: More aggressive retrying

/// Bribe increase per retry (10% = 1.1x)
const BRIBE_MULTIPLIER: f64 = 1.25; // 2026: 25% increase per retry for competition

/// Represents a pending bundle awaiting inclusion
#[derive(Debug, Clone)]
pub struct PendingBundle {
    /// Unique identifier for this bundle
    pub bundle_hash: TxHash,

    /// Original opportunity that created this bundle
    pub opportunity: Opportunity,

    /// Target block number
    pub target_block: u64,

    /// Original bribe amount (in wei)
    pub original_bribe: U256,

    /// Current bribe amount (increases on retry)
    pub current_bribe: U256,

    /// Number of times this bundle has been retried
    pub retry_count: u8,

    /// Block at which this bundle was first submitted
    pub submitted_at_block: u64,

    /// Bundle payload (targets, payloads, amounts)
    pub targets: Vec<Address>,
    pub payloads: Vec<Vec<u8>>,
    pub amounts: Vec<U256>,
}

impl PendingBundle {
    pub fn new(
        bundle_hash: TxHash,
        opportunity: Opportunity,
        target_block: u64,
        bribe: U256,
        targets: Vec<Address>,
        payloads: Vec<Vec<u8>>,
        amounts: Vec<U256>,
    ) -> Self {
        Self {
            bundle_hash,
            opportunity,
            target_block,
            original_bribe: bribe,
            current_bribe: bribe,
            retry_count: 0,
            submitted_at_block: target_block,
            targets,
            payloads,
            amounts,
        }
    }

    /// Check if this bundle should be retried
    pub fn should_retry(&self, current_block: u64) -> bool {
        // Don't retry if already exceeded max retries
        if self.retry_count >= MAX_RETRY_BLOCKS {
            return false;
        }

        // Only retry if target block has passed
        if current_block <= self.target_block {
            return false;
        }

        // Don't retry if too old (>3 blocks stale)
        if current_block > self.submitted_at_block + 3 {
            return false;
        }

        true
    }

    /// Prepare bundle for retry with increased bribe
    pub fn prepare_retry(&mut self, new_target_block: u64) {
        self.retry_count += 1;
        self.target_block = new_target_block;

        // Increase bribe by 10% per retry
        let multiplier = (BRIBE_MULTIPLIER.powi(self.retry_count as i32) * 1e18) as u128;
        self.current_bribe =
            self.original_bribe * U256::from(multiplier) / U256::from(1e18 as u128);

        debug!(
            " Bundle retry #{}: target_block={}, bribe={} ({}x original)",
            self.retry_count,
            self.target_block,
            self.current_bribe,
            BRIBE_MULTIPLIER.powi(self.retry_count as i32)
        );
    }
}

/// Manages the lifecycle of pending bundles
pub struct BundleLifecycleManager {
    /// Pending bundles indexed by bundle hash
    pending: Arc<DashMap<TxHash, PendingBundle>>,

    /// REVM simulator for re-checking profitability
    simulator: Arc<RevmSimulator>,
}

impl BundleLifecycleManager {
    pub fn new(simulator: Arc<RevmSimulator>) -> Self {
        Self {
            pending: Arc::new(DashMap::new()),
            simulator,
        }
    }

    /// Register a new bundle for tracking
    pub fn track_bundle(&self, bundle: PendingBundle) {
        let hash = bundle.bundle_hash;
        self.pending.insert(hash, bundle);
        debug!(
            " Tracking bundle {:?} (target block: {})",
            hash,
            self.pending.get(&hash).unwrap().target_block
        );
    }

    /// Process new block: check for missed bundles and retry if profitable
    pub async fn on_new_block(&self, current_block: u64) -> Result<Vec<PendingBundle>> {
        let mut retries = Vec::new();
        let mut to_remove = Vec::new();

        // Check all pending bundles
        for entry in self.pending.iter() {
            let hash = *entry.key();
            let mut bundle = entry.value().clone();

            // Skip if target block hasn't passed yet
            if current_block <= bundle.target_block {
                continue;
            }

            // Check if should retry
            if !bundle.should_retry(current_block) {
                debug!(
                    " Dropping stale bundle {:?} (retries: {}/{})",
                    hash, bundle.retry_count, MAX_RETRY_BLOCKS
                );
                to_remove.push(hash);
                continue;
            }

            // Re-simulate to check if still profitable
            match self.re_simulate_bundle(&bundle, current_block).await {
                Ok(still_profitable) => {
                    if still_profitable {
                        // Prepare for retry
                        bundle.prepare_retry(current_block + 1);

                        // Log before moving bundle
                        info!(
                            "🔄 Bundle {:?} RETRYING in block {} (attempt {}/{})",
                            hash,
                            current_block + 1,
                            bundle.retry_count,
                            MAX_RETRY_BLOCKS
                        );

                        // Update in map
                        drop(entry); // Release read lock
                        self.pending.insert(hash, bundle.clone());

                        // Add to retries
                        retries.push(bundle);
                    } else {
                        debug!(" Bundle {:?} no longer profitable, dropping", hash);
                        to_remove.push(hash);
                    }
                }
                Err(e) => {
                    warn!(" Re-simulation failed for bundle {:?}: {}", hash, e);
                    to_remove.push(hash);
                }
            }
        }

        // Clean up finished bundles
        for hash in to_remove {
            self.pending.remove(&hash);
        }

        if !retries.is_empty() {
            info!(
                " Retrying {} bundles in block {}",
                retries.len(),
                current_block + 1
            );
        }

        Ok(retries)
    }

    /// Re-simulate a bundle on current state to check profitability
    async fn re_simulate_bundle(&self, bundle: &PendingBundle, current_block: u64) -> Result<bool> {
        // In a real implementation, we would:
        // 1. Use REVM to simulate the bundle transactions on current state
        // 2. Calculate actual profit after gas
        // 3. Compare to minimum threshold

        // For now, use a simplified heuristic:
        // - Check if opportunity is still in valid block range
        // - Assume state hasn't changed dramatically (conservative)

        let block_age = current_block.saturating_sub(bundle.submitted_at_block);

        // If bundle is >2 blocks old, likely state has changed too much
        if block_age > 2 {
            return Ok(false);
        }

        // TODO: Add actual REVM simulation here
        // For now, assume 70% of bundles remain valid after 1 block
        let still_valid = block_age <= 1;

        Ok(still_valid)
    }

    /// Mark bundle as included (success)
    pub fn mark_included(&self, bundle_hash: TxHash) {
        if let Some(_) = self.pending.remove(&bundle_hash) {
            info!(" Bundle {:?} INCLUDED in block!", bundle_hash);
        }
    }

    /// Cancel a bundle (stop tracking)
    pub fn cancel_bundle(&self, bundle_hash: TxHash) {
        if let Some(_) = self.pending.remove(&bundle_hash) {
            debug!(" Bundle {:?} cancelled", bundle_hash);
        }
    }

    /// Get statistics about pending bundles
    pub fn stats(&self) -> BundleStats {
        let total = self.pending.len();
        let mut by_retry_count = vec![0u32; MAX_RETRY_BLOCKS as usize + 1];

        for entry in self.pending.iter() {
            let retry = entry.value().retry_count as usize;
            if retry < by_retry_count.len() {
                by_retry_count[retry] += 1;
            }
        }

        BundleStats {
            total_pending: total,
            by_retry_count,
        }
    }
}

#[derive(Debug, Clone)]
pub struct BundleStats {
    pub total_pending: usize,
    pub by_retry_count: Vec<u32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_retry() {
        let bundle = PendingBundle::new(
            TxHash::default(),
            Opportunity {
                strategy: crate::types::StrategyType::CyclicArbitrage,
                expected_profit: U256::from(1000),
                gas_cost: U256::ZERO,
                gas_cost_unit: crate::types::GasCostUnit::GasUnits,
                transactions: vec![],
                target_block: 100,
                execution_plan: None,
                mev_success_probability: None,
                jit_bundle_data: None,
                sandwich_bundle_data: None,
            },
            100,
            U256::from(1000),
            vec![],
            vec![],
            vec![],
        );

        // Should not retry if target hasn't passed
        assert!(!bundle.should_retry(100));
        assert!(!bundle.should_retry(99));

        // Should retry if target passed and within limits
        assert!(bundle.should_retry(101));
        assert!(bundle.should_retry(102));

        // Should not retry if too old
        assert!(!bundle.should_retry(104));
    }

    #[test]
    fn test_bribe_increase() {
        let mut bundle = PendingBundle::new(
            TxHash::default(),
            Opportunity {
                strategy: crate::types::StrategyType::CyclicArbitrage,
                expected_profit: U256::from(1000),
                gas_cost: U256::ZERO,
                gas_cost_unit: crate::types::GasCostUnit::GasUnits,
                transactions: vec![],
                target_block: 100,
                execution_plan: None,
                mev_success_probability: None,
                jit_bundle_data: None,
                sandwich_bundle_data: None,
            },
            100,
            U256::from(1000),
            vec![],
            vec![],
            vec![],
        );

        let original = bundle.current_bribe;

        // First retry: +10%
        bundle.prepare_retry(101);
        assert!(bundle.current_bribe > original);
        assert_eq!(bundle.retry_count, 1);

        // Second retry: +10% more (1.21x original)
        bundle.prepare_retry(102);
        assert_eq!(bundle.retry_count, 2);
    }
}
