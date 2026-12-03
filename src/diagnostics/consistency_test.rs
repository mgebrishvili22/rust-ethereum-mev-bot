/// 3-Layer Profit Verification System
/// 
/// LAYER 1: Off-chain pricing (internal pricing engine)
/// LAYER 2: On-chain simulation (eth_call bundle calldata)
/// LAYER 3: Real execution (actual swap logs post-inclusion)
///
/// Helps identify:
/// - Pricing engine mismatches (L1 vs L2 > 5%)
/// - State change/latency issues (L2 vs L3 > 5%)
/// - Stale pool data
/// - Token decimal mismatches
/// - Contract logic bugs

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use alloy::primitives::{Address, U256};
use tracing::{info, warn, error, debug};

#[derive(Clone)]
pub struct ConsistencyStats {
    // === 3-LAYER METRICS ===
    /// Total routes tested across all layers
    pub routes_tested: Arc<AtomicUsize>,
    /// L1-only tests (pre-simulation)
    pub layer1_tested: Arc<AtomicUsize>,
    /// L1+L2 tests (simulation stage)
    pub layer2_tested: Arc<AtomicUsize>,
    /// L1+L2+L3 tests (post-execution, full verification)
    pub layer3_tested: Arc<AtomicUsize>,
    
    // === PRICING MISMATCHES (L1 vs L2) ===
    /// L1→L2 diff > 5%: pricing engine mismatch
    pub pricing_mismatches_5pct: Arc<AtomicUsize>,
    pub pricing_mismatches_10pct: Arc<AtomicUsize>,
    pub pricing_mismatches_total: Arc<AtomicUsize>,
    pub pricing_diff_sum: Arc<AtomicU64>,
    
    // === EXECUTION MISMATCHES (L2 vs L3) ===
    /// L2→L3 diff > 5%: state changed or bundle latency
    pub execution_mismatches_5pct: Arc<AtomicUsize>,
    pub execution_mismatches_10pct: Arc<AtomicUsize>,
    pub execution_mismatches_total: Arc<AtomicUsize>,
    pub execution_diff_sum: Arc<AtomicU64>,
    
    // === LEGACY METRICS (for compatibility) ===
    pub matches: Arc<AtomicUsize>,
    pub mismatches: Arc<AtomicUsize>,
    pub total_diff_percent: Arc<AtomicU64>,
    pub warnings_5pct: Arc<AtomicUsize>,
    pub failures_10pct: Arc<AtomicUsize>,
}


impl ConsistencyStats {
    pub fn new() -> Self {
        Self {
            routes_tested: Arc::new(AtomicUsize::new(0)),
            layer1_tested: Arc::new(AtomicUsize::new(0)),
            layer2_tested: Arc::new(AtomicUsize::new(0)),
            layer3_tested: Arc::new(AtomicUsize::new(0)),
            
            pricing_mismatches_5pct: Arc::new(AtomicUsize::new(0)),
            pricing_mismatches_10pct: Arc::new(AtomicUsize::new(0)),
            pricing_mismatches_total: Arc::new(AtomicUsize::new(0)),
            pricing_diff_sum: Arc::new(AtomicU64::new(0)),
            
            execution_mismatches_5pct: Arc::new(AtomicUsize::new(0)),
            execution_mismatches_10pct: Arc::new(AtomicUsize::new(0)),
            execution_mismatches_total: Arc::new(AtomicUsize::new(0)),
            execution_diff_sum: Arc::new(AtomicU64::new(0)),
            
            matches: Arc::new(AtomicUsize::new(0)),
            mismatches: Arc::new(AtomicUsize::new(0)),
            total_diff_percent: Arc::new(AtomicU64::new(0)),
            warnings_5pct: Arc::new(AtomicUsize::new(0)),
            failures_10pct: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Get average L1 vs L2 difference percentage
    pub fn get_avg_pricing_diff_percent(&self) -> f64 {
        let total = self.pricing_diff_sum.load(Ordering::Relaxed);
        let count = self.pricing_mismatches_total.load(Ordering::Relaxed);
        if count == 0 { 0.0 } else { (total as f64) / (count as f64) / 100.0 }
    }

    /// Get average L2 vs L3 difference percentage
    pub fn get_avg_execution_diff_percent(&self) -> f64 {
        let total = self.execution_diff_sum.load(Ordering::Relaxed);
        let count = self.execution_mismatches_total.load(Ordering::Relaxed);
        if count == 0 { 0.0 } else { (total as f64) / (count as f64) / 100.0 }
    }

    pub fn get_average_diff_percent(&self) -> f64 {
        let total = self.total_diff_percent.load(Ordering::Relaxed);
        let tested = self.routes_tested.load(Ordering::Relaxed);
        if tested == 0 { 0.0 } else { (total as f64) / (tested as f64) / 100.0 }
    }

    pub fn record_test(&self, diff_percent: f64, _offchain_profit: u128, _onchain_profit: u128) {
        const TOLERANCE_PCT: f64 = 2.0;
        const WARNING_THRESHOLD: f64 = 5.0;
        const CRITICAL_THRESHOLD: f64 = 10.0;

        self.routes_tested.fetch_add(1, Ordering::Relaxed);
        
        if diff_percent <= TOLERANCE_PCT {
            self.matches.fetch_add(1, Ordering::Relaxed);
        } else {
            self.mismatches.fetch_add(1, Ordering::Relaxed);
            
            if diff_percent > CRITICAL_THRESHOLD {
                self.failures_10pct.fetch_add(1, Ordering::Relaxed);
            } else if diff_percent > WARNING_THRESHOLD {
                self.warnings_5pct.fetch_add(1, Ordering::Relaxed);
            }
        }

        let diff_as_uint = (diff_percent * 100.0) as u64;
        self.total_diff_percent.fetch_add(diff_as_uint, Ordering::Relaxed);
    }

    /// Record L1 vs L2 (pricing engine) mismatch
    pub fn record_pricing_mismatch(&self, l1_profit: u128, l2_profit: u128) {
        let diff_pct = self.calculate_diff_percent(l1_profit, l2_profit);
        self.pricing_mismatches_total.fetch_add(1, Ordering::Relaxed);
        
        if diff_pct > 5.0 {
            self.pricing_mismatches_5pct.fetch_add(1, Ordering::Relaxed);
        }
        if diff_pct > 10.0 {
            self.pricing_mismatches_10pct.fetch_add(1, Ordering::Relaxed);
        }
        
        let diff_as_uint = (diff_pct * 100.0) as u64;
        self.pricing_diff_sum.fetch_add(diff_as_uint, Ordering::Relaxed);
    }

    /// Record L2 vs L3 (execution) mismatch
    pub fn record_execution_mismatch(&self, l2_profit: u128, l3_profit: u128) {
        let diff_pct = self.calculate_diff_percent(l2_profit, l3_profit);
        self.execution_mismatches_total.fetch_add(1, Ordering::Relaxed);
        
        if diff_pct > 5.0 {
            self.execution_mismatches_5pct.fetch_add(1, Ordering::Relaxed);
        }
        if diff_pct > 10.0 {
            self.execution_mismatches_10pct.fetch_add(1, Ordering::Relaxed);
        }
        
        let diff_as_uint = (diff_pct * 100.0) as u64;
        self.execution_diff_sum.fetch_add(diff_as_uint, Ordering::Relaxed);
    }

    fn calculate_diff_percent(&self, amount1: u128, amount2: u128) -> f64 {
        if amount1 == 0 { 0.0 } else {
            let diff = (amount1 as i128 - amount2 as i128).abs();
            (diff as f64 / amount1 as f64) * 100.0
        }
    }

    pub fn summary(&self) -> String {
        let tested = self.routes_tested.load(Ordering::Relaxed);
        let l1_tests = self.layer1_tested.load(Ordering::Relaxed);
        let l2_tests = self.layer2_tested.load(Ordering::Relaxed);
        let l3_tests = self.layer3_tested.load(Ordering::Relaxed);
        let pricing_mm = self.pricing_mismatches_total.load(Ordering::Relaxed);
        let exec_mm = self.execution_mismatches_total.load(Ordering::Relaxed);
        let avg_price_diff = self.get_avg_pricing_diff_percent();
        let avg_exec_diff = self.get_avg_execution_diff_percent();

        format!(
            "routes_tested={} L1={} L2={} L3={} pricing_mismatches={} execution_mismatches={} avg_pricing_diff={:.2}% avg_execution_diff={:.2}%",
            tested, l1_tests, l2_tests, l3_tests, pricing_mm, exec_mm, avg_price_diff, avg_exec_diff
        )
    }

    pub fn consistency_report(&self) -> String {
        let tested = self.routes_tested.load(Ordering::Relaxed);
        let pricing_mm = self.pricing_mismatches_total.load(Ordering::Relaxed);
        let exec_mm = self.execution_mismatches_total.load(Ordering::Relaxed);
        let avg_profit_diff = (self.pricing_diff_sum.load(Ordering::Relaxed) as f64 
            + self.execution_diff_sum.load(Ordering::Relaxed) as f64) 
            / if tested > 0 { tested as f64 } else { 1.0 } / 100.0;

        format!(
            "[CONSISTENCY_REPORT] routes_tested={} pricing_mismatches={} execution_mismatches={} avg_profit_diff={:.2}%",
            tested, pricing_mm, exec_mm, avg_profit_diff
        )
    }
}


/// Represents a complete 3-layer consistency test
#[derive(Debug, Clone)]
pub struct ConsistencyTestData {
    /// Unique route identifier
    pub route_id: String,
    /// DEX path (e.g., "Uniswap V3 → Curve → Uniswap V2")
    pub dex_path: String,
    /// Token path (addresses)
    pub token_path: Vec<Address>,
    
    // === LAYER 1: Off-chain Pricing (Internal Engine) ===
    /// L1 expected profit (wei) - from pricing engine
    pub l1_expected_profit: u128,
    /// L1 expected output amount
    pub l1_expected_amount_out: U256,
    
    // === LAYER 2: On-chain Simulation (eth_call Bundle) ===
    /// L2 simulated profit (wei) - from eth_call
    pub l2_simulated_profit: u128,
    /// L2 simulated output amount
    pub l2_simulated_amount_out: U256,
    /// Gas estimate from eth_call
    pub l2_gas_estimate: u128,
    
    // === LAYER 3: Real Execution (Post-inclusion) ===
    /// L3 actual profit (wei) - from swap logs
    pub l3_actual_profit: Option<u128>,
    /// L3 actual output amount
    pub l3_actual_amount_out: Option<U256>,
    /// Whether L3 has been populated (post-inclusion)
    pub l3_available: bool,
    
    /// Block number used for simulation
    pub block_number: u64,
    /// Pool reserves used (cached)
    pub pool_reserves_stale: bool,
    /// Token decimals for each token in path
    pub token_decimals: Vec<u8>,
}

impl ConsistencyTestData {
    pub fn new(
        route_id: String,
        dex_path: String,
        token_path: Vec<Address>,
        l1_expected_profit: u128,
        l1_expected_amount_out: U256,
        token_decimals: Vec<u8>,
        block_number: u64,
    ) -> Self {
        Self {
            route_id,
            dex_path,
            token_path,
            l1_expected_profit,
            l1_expected_amount_out,
            l2_simulated_profit: 0,
            l2_simulated_amount_out: U256::ZERO,
            l2_gas_estimate: 0,
            l3_actual_profit: None,
            l3_actual_amount_out: None,
            l3_available: false,
            block_number,
            pool_reserves_stale: false,
            token_decimals,
        }
    }

    /// Populate Layer 2 (eth_call simulation results)
    pub fn set_layer2(&mut self, sim_profit: u128, sim_amount_out: U256, gas_estimate: u128) {
        self.l2_simulated_profit = sim_profit;
        self.l2_simulated_amount_out = sim_amount_out;
        self.l2_gas_estimate = gas_estimate;
    }

    /// Populate Layer 3 (post-execution actual results)
    pub fn set_layer3(&mut self, actual_profit: u128, actual_amount_out: U256) {
        self.l3_actual_profit = Some(actual_profit);
        self.l3_actual_amount_out = Some(actual_amount_out);
        self.l3_available = true;
    }

    /// Calculate L1 vs L2 difference (pricing engine accuracy)
    pub fn calculate_l1_vs_l2_diff_percent(&self) -> f64 {
        if self.l1_expected_profit == 0 { 0.0 } else {
            let diff = (self.l1_expected_profit as i128 - self.l2_simulated_profit as i128).abs();
            (diff as f64 / self.l1_expected_profit as f64) * 100.0
        }
    }

    /// Calculate L2 vs L3 difference (execution faithfulness)
    pub fn calculate_l2_vs_l3_diff_percent(&self) -> Option<f64> {
        if !self.l3_available { return None; }
        let l3_profit = self.l3_actual_profit.unwrap_or(0);
        if self.l2_simulated_profit == 0 { return Some(0.0); }
        
        let diff = (self.l2_simulated_profit as i128 - l3_profit as i128).abs();
        Some((diff as f64 / self.l2_simulated_profit as f64) * 100.0)
    }

    /// Interpret the differences and classify the issue
    pub fn classify_issue(&self) -> Option<String> {
        let l1_vs_l2 = self.calculate_l1_vs_l2_diff_percent();
        
        if l1_vs_l2 > 5.0 && l1_vs_l2 > 10.0 {
            return Some("CRITICAL_PRICING_MISMATCH".to_string());
        }
        if l1_vs_l2 > 5.0 {
            return Some("PRICING_ENGINE_MISMATCH".to_string());
        }
        
        if let Some(l2_vs_l3) = self.calculate_l2_vs_l3_diff_percent() {
            if l2_vs_l3 > 10.0 {
                return Some("CRITICAL_EXECUTION_MISMATCH".to_string());
            }
            if l2_vs_l3 > 5.0 {
                return Some("STATE_CHANGE_OR_LATENCY".to_string());
            }
        }
        
        None
    }
    
    pub fn calculate_output_diff_percent(&self) -> f64 {
        if self.l1_expected_amount_out == U256::ZERO { 0.0 } else {
            let off_u128: u128 = self.l1_expected_amount_out.try_into().unwrap_or(0);
            let on_u128: u128 = self.l2_simulated_amount_out.try_into().unwrap_or(0);
            let diff = (off_u128 as i128 - on_u128 as i128).abs();
            (diff as f64 / off_u128 as f64) * 100.0
        }
    }
}

/// Run consistency test on a candidate route (3-layer system)
pub fn test_route_consistency(
    route_id: &str,
    offchain_profit: u128,
    onchain_profit: u128,
    offchain_amount_out: U256,
    onchain_amount_out: U256,
    gas_estimate: u128,
    block_number: u64,
    dex_path: &str,
    token_path: &[Address],
    token_decimals: &[u8],
    pool_reserves_stale: bool,
    stats: &ConsistencyStats,
) -> Result<(), String> {
    let mut test_data = ConsistencyTestData::new(
        route_id.to_string(),
        dex_path.to_string(),
        token_path.to_vec(),
        offchain_profit,
        offchain_amount_out,
        token_decimals.to_vec(),
        block_number,
    );
    
    test_data.set_layer2(onchain_profit, onchain_amount_out, gas_estimate);
    test_data.pool_reserves_stale = pool_reserves_stale;

    run_3layer_test(&test_data, stats)
}

/// Complete 3-layer consistency test with diagnostics
pub fn run_3layer_test(test_data: &ConsistencyTestData, stats: &ConsistencyStats) -> Result<(), String> {
    stats.layer1_tested.fetch_add(1, Ordering::Relaxed);
    
    // === LAYER 1: Log off-chain pricing ===
    info!(
        "[CONSISTENCY_L1] route_id={} expected_profit={} wei expected_amount_out={}",
        test_data.route_id, test_data.l1_expected_profit, test_data.l1_expected_amount_out
    );
    
    stats.layer2_tested.fetch_add(1, Ordering::Relaxed);
    
    // === LAYER 2: Evaluate eth_call simulation ===
    info!(
        "[CONSISTENCY_L2] route_id={} simulated_profit={} wei gas_estimate={}",
        test_data.route_id, test_data.l2_simulated_profit, test_data.l2_gas_estimate
    );
    
    let l1_vs_l2_diff = test_data.calculate_l1_vs_l2_diff_percent();
    
    // === DIFFERENCE ANALYSIS: L1 vs L2 ===
    info!(
        "[CONSISTENCY_L1_VS_L2] route_id={} l1_profit={} l2_profit={} diff={:.2}%",
        test_data.route_id,
        test_data.l1_expected_profit,
        test_data.l2_simulated_profit,
        l1_vs_l2_diff
    );
    
    // === DECISION: Pricing Mismatch ===
    if l1_vs_l2_diff > 5.0 {
        stats.record_pricing_mismatch(test_data.l1_expected_profit, test_data.l2_simulated_profit);
        
        if l1_vs_l2_diff > 10.0 {
            error!(
                "[CONSISTENCY_L1_CRITICAL] route_id={} L1→L2 diff {:.2}% EXCEEDS 10% - PRICING ENGINE FAILURE",
                test_data.route_id, l1_vs_l2_diff
            );
            log_pricing_diagnostics(test_data, l1_vs_l2_diff);
            return Err(format!(
                "L1_PRICING_CRITICAL: route {} pricing diff {:.2}% (L1={} vs L2={})",
                test_data.route_id, l1_vs_l2_diff, test_data.l1_expected_profit, test_data.l2_simulated_profit
            ));
        } else {
            warn!(
                "[CONSISTENCY_L1_WARNING] route_id={} L1→L2 diff {:.2}% exceeds 5% threshold",
                test_data.route_id, l1_vs_l2_diff
            );
            log_pricing_diagnostics(test_data, l1_vs_l2_diff);
        }
    }
    
    // === LAYER 3: Post-execution verification ===
    if test_data.l3_available {
        stats.layer3_tested.fetch_add(1, Ordering::Relaxed);
        
        let l3_profit = test_data.l3_actual_profit.unwrap_or(0);
        info!(
            "[CONSISTENCY_L3] route_id={} actual_profit={} wei actual_amount_out={}",
            test_data.route_id, l3_profit, test_data.l3_actual_amount_out.unwrap_or(U256::ZERO)
        );
        
        // === DIFFERENCE ANALYSIS: L2 vs L3 ===
        if let Some(l2_vs_l3_diff) = test_data.calculate_l2_vs_l3_diff_percent() {
            info!(
                "[CONSISTENCY_L2_VS_L3] route_id={} l2_profit={} l3_profit={} diff={:.2}%",
                test_data.route_id,
                test_data.l2_simulated_profit,
                l3_profit,
                l2_vs_l3_diff
            );
            
            // === DECISION: Execution Mismatch ===
            if l2_vs_l3_diff > 5.0 {
                stats.record_execution_mismatch(test_data.l2_simulated_profit, l3_profit);
                
                if l2_vs_l3_diff > 10.0 {
                    error!(
                        "[CONSISTENCY_L3_CRITICAL] route_id={} L2→L3 diff {:.2}% EXCEEDS 10% - STATE/LATENCY ISSUE",
                        test_data.route_id, l2_vs_l3_diff
                    );
                    log_execution_diagnostics(test_data, l2_vs_l3_diff);
                    warn!(
                        "[CONSISTENCY_INTERPRETATION] Likely: state changed before execution or significant bundle latency"
                    );
                } else {
                    warn!(
                        "[CONSISTENCY_L3_WARNING] route_id={} L2→L3 diff {:.2}% exceeds 5% threshold",
                        test_data.route_id, l2_vs_l3_diff
                    );
                    log_execution_diagnostics(test_data, l2_vs_l3_diff);
                }
            } else {
                debug!(
                    "[CONSISTENCY_L3_PASS] route_id={} L2→L3 diff {:.2}% within tolerance",
                    test_data.route_id, l2_vs_l3_diff
                );
            }
        }
    }
    
    // === CLASSIFY AND RESPOND ===
    if let Some(issue) = test_data.classify_issue() {
        warn!("[CONSISTENCY_ISSUE_CLASSIFIED] route_id={} issue_type={}", test_data.route_id, issue);
    }
    
    stats.record_test(l1_vs_l2_diff, test_data.l1_expected_profit, test_data.l2_simulated_profit);
    
    Ok(())
}

fn log_pricing_diagnostics(test_data: &ConsistencyTestData, diff_pct: f64) {
    info!(
        "[PRICING_DIAGNOSTICS] route={} path={} tokens={:?}",
        test_data.route_id, test_data.dex_path, test_data.token_path
    );
    
    let output_diff = test_data.calculate_output_diff_percent();
    info!(
        "[PRICING_AMOUNTS] l1_expected_out={} l2_simulated_out={} diff={:.2}%",
        test_data.l1_expected_amount_out, test_data.l2_simulated_amount_out, output_diff
    );
    
    info!(
        "[PRICING_STATE] block={} reserves_stale={} gas_est={} decimals={:?}",
        test_data.block_number,
        test_data.pool_reserves_stale,
        test_data.l2_gas_estimate,
        test_data.token_decimals
    );
    
    // Suggest root causes
    if diff_pct > 5.0 {
        if test_data.pool_reserves_stale {
            warn!("[PRICING_CAUSE_SUSPECT] Stale pool reserves - cached state mismatch");
        }
        
        if output_diff > diff_pct * 0.5 {
            warn!("[PRICING_CAUSE_SUSPECT] Amount mismatch suggests slippage or decimal conversion errors");
        }
        
        let bad_decimals = test_data.token_decimals.iter().any(|&d| d > 30 || d < 2);
        if bad_decimals {
            warn!("[PRICING_CAUSE_SUSPECT] Token decimals out of valid range (2-30)");
        }
    }
}

fn log_execution_diagnostics(test_data: &ConsistencyTestData, diff_pct: f64) {
    info!(
        "[EXECUTION_DIAGNOSTICS] route_id={}", test_data.route_id
    );
    
    if let (Some(l3_actual), Some(l3_amount)) = (test_data.l3_actual_profit, test_data.l3_actual_amount_out) {
        info!(
            "[EXECUTION_AMOUNTS] l2_simulated={} l3_actual={} diff={:.2}%",
            test_data.l2_simulated_amount_out, l3_amount, diff_pct
        );
        
        info!(
            "[EXECUTION_PROFITS] l2_simulated={} l3_actual={} wei diff={} wei",
            test_data.l2_simulated_profit,
            l3_actual,
            (test_data.l2_simulated_profit as i128 - l3_actual as i128).abs()
        );
    }
    
    warn!("[EXECUTION_CAUSE_POSSIBLE] Pool state changed between simulation (L2) and execution (L3)");
    warn!("[EXECUTION_CAUSE_POSSIBLE] Bundle latency - other transactions affected pool prices");
    warn!("[EXECUTION_CAUSE_POSSIBLE] MEV-induced front-running or sandwich attack");
}


/// Collect consistency test metrics across all 3 layers
#[derive(Clone)]
pub struct ConsistencyTestCollector {
    pub stats: ConsistencyStats,
    /// Store test data by route_id for Layer 3 updates
    pub test_data_by_route: Arc<dashmap::DashMap<String, ConsistencyTestData>>,
}

impl ConsistencyTestCollector {
    pub fn new() -> Self {
        Self {
            stats: ConsistencyStats::new(),
            test_data_by_route: Arc::new(dashmap::DashMap::new()),
        }
    }

    /// Test routes with all three layers
    pub fn test_and_record(
        &self,
        route_id: &str,
        offchain_profit: u128,
        onchain_profit: u128,
        offchain_amount_out: U256,
        onchain_amount_out: U256,
        gas_estimate: u128,
        block_number: u64,
        dex_path: &str,
        token_path: &[Address],
        token_decimals: &[u8],
        pool_reserves_stale: bool,
    ) -> Result<(), String> {
        test_route_consistency(
            route_id,
            offchain_profit,
            onchain_profit,
            offchain_amount_out,
            onchain_amount_out,
            gas_estimate,
            block_number,
            dex_path,
            token_path,
            token_decimals,
            pool_reserves_stale,
            &self.stats,
        )
    }

    /// Record Layer 2 (simulation) results for a route
    pub fn record_layer2(
        &self,
        route_id: &str,
        simulated_profit: u128,
        simulated_amount_out: U256,
        gas_estimate: u128,
    ) {
        info!(
            "[CONSISTENCY_L2] route_id={} simulated_profit={} wei gas_estimate={}",
            route_id, simulated_profit, gas_estimate
        );
        
        if let Some(mut data) = self.test_data_by_route.get_mut(route_id) {
            data.set_layer2(simulated_profit, simulated_amount_out, gas_estimate);
        }
    }

    /// Record Layer 3 (post-execution) results for a route after bundle inclusion
    pub fn record_layer3(&self, route_id: &str, actual_profit: u128, actual_amount_out: U256) {
        info!(
            "[CONSISTENCY_L3] route_id={} actual_profit={} wei actual_amount_out={}",
            route_id, actual_profit, actual_amount_out
        );
        
        if let Some(mut data) = self.test_data_by_route.get_mut(route_id) {
            data.set_layer3(actual_profit, actual_amount_out);
            
            // Re-run analysis with L3 data
            let _ = run_3layer_test(&data, &self.stats);
        }
    }

    pub fn print_stats(&self) {
        info!("[CONSISTENCY_STATS] {}", self.stats.summary());
    }

    pub fn print_report(&self) {
        info!("{}", self.stats.consistency_report());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_consistency_stats() {
        let stats = ConsistencyStats::new();
        stats.record_test(1.5, 1000000, 1015000);
        assert_eq!(stats.routes_tested.load(Ordering::Relaxed), 1);
        assert_eq!(stats.matches.load(Ordering::Relaxed), 1);
        assert_eq!(stats.mismatches.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_consistency_mismatch_5pct() {
        let stats = ConsistencyStats::new();
        stats.record_test(5.5, 1000000, 945000);
        assert_eq!(stats.mismatches.load(Ordering::Relaxed), 1);
        assert_eq!(stats.warnings_5pct.load(Ordering::Relaxed), 1);
        assert_eq!(stats.failures_10pct.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_consistency_critical_10pct() {
        let stats = ConsistencyStats::new();
        stats.record_test(12.0, 1000000, 880000);
        assert_eq!(stats.failures_10pct.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_calculate_output_diff_percent() {
        let test_data = ConsistencyTestData {
            route_id: "test_1".to_string(),
            dex_path: "V3->V2".to_string(),
            token_path: vec![],
            l1_expected_profit: 1000000,
            l1_expected_amount_out: U256::from(100),
            l2_simulated_profit: 950000,
            l2_simulated_amount_out: U256::from(95),
            l2_gas_estimate: 100000,
            l3_actual_profit: None,
            l3_actual_amount_out: None,
            l3_available: false,
            block_number: 12345,
            pool_reserves_stale: false,
            token_decimals: vec![18, 18],
        };

        let diff = test_data.calculate_output_diff_percent();
        assert!((diff - 5.0).abs() < 0.1);
    }
}
