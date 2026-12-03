use alloy::primitives::Address;
use std::collections::HashMap;
use std::sync::Arc;
use parking_lot::RwLock;
use tracing::{info, warn};
use crate::strategies::token_blacklist::SharedTokenBlacklistManager;

/// Intelligent Failure Analyzer - tracks WHY preflight simulations fail
/// and provides actionable recommendations
#[derive(Clone)]
pub struct FailureAnalyzer {
    failures: Arc<RwLock<Vec<FailureRecord>>>,
    pool_stats: Arc<RwLock<HashMap<Address, PoolFailureStats>>>,
    blacklist_manager: Arc<RwLock<Option<SharedTokenBlacklistManager>>>,
}

#[derive(Debug, Clone)]
pub struct FailureRecord {
    pub block: u64,
    pub route: String,
    pub expected_profit_usd: f64,
    pub error_type: FailureType,
    pub pool_address: Address,
    pub pool_last_updated: u64,
    pub blocks_since_update: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureType {
    KError,                // uniswapV2: K invariant violation
    InsufficientOutput,    // swap_insufficient_output
    SwapRevert,            // generic swap_or_revert
    ExecutionReverted,     // execution reverted (generic)
    Unknown,
}

#[derive(Debug, Clone, Default)]
pub struct PoolFailureStats {
    pub total_failures: u64,
    pub k_errors: u64,
    pub insufficient_output: u64,
    pub avg_blocks_stale: f64,
    pub last_failure_block: u64,
}

impl FailureAnalyzer {
    pub fn new() -> Self {
        Self {
            failures: Arc::new(RwLock::new(Vec::new())),
            pool_stats: Arc::new(RwLock::new(HashMap::new())),
            blacklist_manager: Arc::new(RwLock::new(None)),
        }
    }

    pub fn set_blacklist_manager(&self, manager: SharedTokenBlacklistManager) {
        *self.blacklist_manager.write() = Some(manager);
    }

    /// Record a preflight failure with detailed context
    pub fn record_failure(
        &self,
        block: u64,
        route: &str,
        expected_profit_usd: f64,
        error_msg: &str,
        pool_address: Address,
        pool_last_updated: u64,
    ) {
        let error_type = Self::classify_error(error_msg);

        // V55: Proactive Blacklisting
        if let Some(tbm) = self.blacklist_manager.read().as_ref() {
            if error_type == FailureType::SwapRevert || error_type == FailureType::InsufficientOutput {
                let tbm_clone: SharedTokenBlacklistManager = Arc::clone(tbm);
                tokio::spawn(async move {
                    tbm_clone.blacklist_token(pool_address, "Simulation failure (Auto-Blacklist V55)").await;
                });
            }
        }

        let blocks_since_update = block.saturating_sub(pool_last_updated);

        let record = FailureRecord {
            block,
            route: route.to_string(),
            expected_profit_usd,
            error_type: error_type.clone(),
            pool_address,
            pool_last_updated,
            blocks_since_update,
        };

        // Store individual failure
        self.failures.write().push(record);

        // Update pool statistics
        let mut stats = self.pool_stats.write();
        let pool_stat = stats.entry(pool_address).or_default();
        pool_stat.total_failures += 1;
        pool_stat.last_failure_block = block;

        match error_type {
            FailureType::KError => pool_stat.k_errors += 1,
            FailureType::InsufficientOutput => pool_stat.insufficient_output += 1,
            _ => {}
        }

        // Update average staleness
        let total = pool_stat.total_failures as f64;
        pool_stat.avg_blocks_stale = 
            (pool_stat.avg_blocks_stale * (total - 1.0) + blocks_since_update as f64) / total;

        // Keep only last 500 failures to avoid memory bloat
        let mut failures = self.failures.write();
        if failures.len() > 500 {
            failures.drain(0..100);
        }
    }

    fn classify_error(error_msg: &str) -> FailureType {
        let lower = error_msg.to_lowercase();
        if lower.contains("uniswapv2: k") || lower.contains("k-error") {
            FailureType::KError
        } else if lower.contains("insufficient_output") || lower.contains("0x81ceff30") {
            FailureType::InsufficientOutput
        } else if lower.contains("swap_or_revert") || lower.contains("0x08c379a0") {
            FailureType::SwapRevert
        } else if lower.contains("execution_reverted") {
            FailureType::ExecutionReverted
        } else {
            FailureType::Unknown
        }
    }

    /// Analyze recent failures and generate actionable report
    pub fn analyze_and_report(&self, current_block: u64) {
        let failures = self.failures.read();
        let pool_stats = self.pool_stats.read();

        if failures.len() < 10 {
            return; // Not enough data
        }

        // Analyze last 100 failures
        let recent: Vec<_> = failures.iter().rev().take(100).cloned().collect();
        let total = recent.len() as f64;

        let k_error_pct = (recent.iter().filter(|f| f.error_type == FailureType::KError).count() as f64 / total) * 100.0;
        let insufficient_pct = (recent.iter().filter(|f| f.error_type == FailureType::InsufficientOutput).count() as f64 / total) * 100.0;
        let revert_pct = (recent.iter().filter(|f| f.error_type == FailureType::SwapRevert).count() as f64 / total) * 100.0;

        let avg_staleness: f64 = recent.iter().map(|f| f.blocks_since_update as f64).sum::<f64>() / total;

        info!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        info!("[🧠 AI-ANALYZER] Failure Pattern Analysis (last {} failures)", recent.len());
        info!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        info!("  K-error (reserve mismatch):    {:.1}%", k_error_pct);
        info!("  Insufficient output:           {:.1}%", insufficient_pct);
        info!("  Generic swap revert:           {:.1}%", revert_pct);
        info!("  Avg pool staleness:            {:.1} blocks", avg_staleness);

        // Find top failing pools
        let mut pool_vec: Vec<_> = pool_stats.iter().collect();
        pool_vec.sort_by(|a, b| b.1.total_failures.cmp(&a.1.total_failures));

        if !pool_vec.is_empty() {
            info!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
            info!("[🎯 TOP FAILING POOLS]");
            for (addr, stats) in pool_vec.iter().take(5) {
                let k_rate = (stats.k_errors as f64 / stats.total_failures as f64) * 100.0;
                info!("  {:?}: {} failures ({:.0}% K-error, avg {:.1} blocks stale)", 
                    addr, stats.total_failures, k_rate, stats.avg_blocks_stale);
            }
        }

        // Generate recommendations
        info!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
        info!("[💡 AI RECOMMENDATIONS]");

        if k_error_pct > 60.0 {
            warn!("  🔴 PRIMARY: {}% failures are K-errors", k_error_pct as u32);
            if avg_staleness > 2.0 {
                warn!("     → Pool state is {:.1} blocks stale on average", avg_staleness);
                warn!("     → RECOMMENDATION: Increase refresh frequency or use on-demand fetch");
            } else {
                warn!("     → Pools are fresh ({:.1} blocks) but still K-error", avg_staleness);
                warn!("     → RECOMMENDATION: Check simulation logic or enable K-bypass for soft failures");
            }
        }

        if insufficient_pct > 30.0 {
            warn!("  🟡 SECONDARY: {}% failures are insufficient_output", insufficient_pct as u32);
            warn!("     → RECOMMENDATION: Increase FLASH_ARB_SLIPPAGE_BPS (current: likely too low)");
        }

        if revert_pct > 20.0 && k_error_pct < 40.0 {
            warn!("  🟠 NOTABLE: {}% generic swap reverts", revert_pct as u32);
            warn!("     → RECOMMENDATION: Enable detailed revert decoding or check for MEV competition");
        }

        // Pool-specific blacklist recommendations
        let chronic_failures: Vec<_> = pool_vec.iter()
            .filter(|(_, stats)| stats.total_failures > 20 && stats.k_errors as f64 / stats.total_failures as f64 > 0.8)
            .take(3)
            .collect();

        if !chronic_failures.is_empty() {
            warn!("  ⛔ BLACKLIST CANDIDATES:");
            for (addr, stats) in chronic_failures {
                warn!("     → {:?} ({} failures, {:.0}% K-error)", 
                    addr, stats.total_failures, (stats.k_errors as f64 / stats.total_failures as f64) * 100.0);
            }
        }

        info!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    }

    /// Get statistics for a specific pool
    pub fn get_pool_stats(&self, pool: &Address) -> Option<PoolFailureStats> {
        self.pool_stats.read().get(pool).cloned()
    }

    /// Check if a pool should be temporarily blacklisted
    pub fn should_blacklist(&self, pool: &Address, current_block: u64) -> bool {
        if let Some(stats) = self.get_pool_stats(pool) {
            // Blacklist if: >10 failures in last 10 blocks AND >80% K-error rate
            let recent_failures = stats.last_failure_block > 0 && 
                                 current_block.saturating_sub(stats.last_failure_block) < 10;
            let k_error_rate = stats.k_errors as f64 / stats.total_failures as u64 as f64;
            
            recent_failures && stats.total_failures > 10 && k_error_rate > 0.8
        } else {
            false
        }
    }
}
