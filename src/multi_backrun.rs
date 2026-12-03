//! Multi-Transaction Backrun Prediction Engine
//!
//! Detects arbitrage opportunities created by the **combined price impact**
//! of multiple mempool swaps, not just single-transaction backruns.
//!
//! Architecture:
//!   PendingTx(decoded) -> Accumulate -> NewBlock -> Cluster -> Simulate -> Opportunity
//!
//! Key insight: Two $5k swaps through the same pool create 2x the price
//! displacement of either alone, but the existing backrun engine evaluates
//! each independently and may find neither profitable on its own.

use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use std::time::Instant;
use tracing::{debug, info};

use crate::pricing::simulator::{simulate_swap, PostSwapState};
use crate::state::pool::Pool;
use crate::state::State;
use crate::strategies::backrun::impact::{self, VictimImpact};
use crate::strategies::backrun::upper_bound;
use crate::strategies::backrun::sizing;
use crate::types::{Opportunity, PendingTransaction, StrategyType, ExecutionPlan};
use crate::pricing::oracle::UsdOracle;
use crate::pricing::gas::GasOracle;
use std::sync::Arc;

// ============================================================================
// Configuration
// ============================================================================

/// Maximum transactions in a single cluster
const MAX_CLUSTER_SIZE: usize = 5;
/// Maximum clusters to evaluate per block (performance cap)
const MAX_CLUSTERS_PER_BLOCK: usize = 10;
/// Maximum total simulations per block across all clusters
const MAX_SIMS_PER_BLOCK: usize = 50;
/// Time window for clustering (seconds) — txs arriving > this apart are unlikely co-included
const CLUSTER_TIME_WINDOW_SECS: u64 = 15;
/// Minimum combined impact to bother evaluating (lower than single-tx threshold)
const MIN_COMBINED_IMPACT_PCT: f64 = 0.03;

// ============================================================================
// Buffered Swap Entry
// ============================================================================

/// A decoded pending swap stored in the accumulation buffer.
#[derive(Debug, Clone)]
struct BufferedSwap {
    tx: PendingTransaction,
    /// Pool addresses touched by this swap path
    pools_touched: Vec<Address>,
    /// All tokens in the swap path
    _tokens: Vec<Address>,
    /// Arrival time (for time-window clustering)
    arrived_at: Instant,
    /// Per-pool impacts already computed (cached from decode)
    impacts: Vec<VictimImpact>,
}

// ============================================================================
// Cluster — a group of related pending swaps
// ============================================================================

/// A cluster of mempool transactions touching shared pools/tokens.
#[derive(Debug)]
struct SwapCluster {
    /// Indices into the swap buffer
    swap_indices: Vec<usize>,
    /// The shared pool(s) that link these swaps
    shared_pools: Vec<Address>,
    /// Combined estimated trade USD
    combined_trade_usd: f64,
}

// ============================================================================
// Telemetry
// ============================================================================

/// Per-block telemetry for multi-backrun analysis.
pub struct MultiBackrunTelemetry {
    pub swaps_buffered: u64,
    pub clusters_found: u64,
    pub clusters_evaluated: u64,
    pub sims_run: u64,
    pub opportunities_found: u64,
}

impl MultiBackrunTelemetry {
    fn new() -> Self {
        Self {
            swaps_buffered: 0,
            clusters_found: 0,
            clusters_evaluated: 0,
            sims_run: 0,
            opportunities_found: 0,
        }
    }

    fn log_and_reset(&mut self, block: u64) {
        if self.swaps_buffered > 0 || self.clusters_found > 0 {
            info!(
                "[MULTI-BACKRUN] block={} buffered={} clusters={} evaluated={} sims={} found={}",
                block, self.swaps_buffered, self.clusters_found,
                self.clusters_evaluated, self.sims_run, self.opportunities_found,
            );
        }
        *self = Self::new();
    }
}

// ============================================================================
// Multi-Backrun Predictor
// ============================================================================

pub struct MultiBackrunPredictor {
    /// Accumulated decoded swaps for the current block
    buffer: Vec<BufferedSwap>,
    /// Pool -> list of buffer indices touching that pool
    pool_index: HashMap<Address, Vec<usize>>,
    /// Telemetry counters
    telemetry: MultiBackrunTelemetry,
    /// Min profit in USD
    min_profit_usd: f64,
    /// MevBot contract address for execution plan building
    contract_address: Address,
}

impl MultiBackrunPredictor {
    pub fn new(min_profit_usd: f64, contract_address: Address) -> Self {
        Self {
            buffer: Vec::with_capacity(64),
            pool_index: HashMap::with_capacity(32),
            telemetry: MultiBackrunTelemetry::new(),
            min_profit_usd,
            contract_address,
        }
    }

    /// Ingest a decoded pending transaction into the cluster buffer.
    /// Called from the main event loop's PendingTx handler.
    pub fn ingest(&mut self, tx: &PendingTransaction, state: &State, eth_price: f64) {
        let intent = match &tx.decoded_intent {
            Some(i) => i,
            None => return,
        };

        let path = if intent.path.len() >= 2 {
            intent.path.clone()
        } else {
            vec![intent.token_in, intent.token_out]
        };
        if path.len() < 2 { return; }

        // Quick impact assessment for clustering (reuse existing impact code)
        let (impacts, _) = impact::find_impactful_pools_diagnostic(
            &path, intent.amount_in, eth_price, state,
        );

        // Only buffer if at least one pool was touched
        if impacts.is_empty() { return; }

        let pools_touched: Vec<Address> = impacts.iter().map(|i| i.pool_address).collect();
        let _tokens: Vec<Address> = path;

        let idx = self.buffer.len();
        // Index by pool for fast clustering
        for pool in &pools_touched {
            self.pool_index.entry(*pool).or_default().push(idx);
        }

        self.buffer.push(BufferedSwap {
            tx: tx.clone(),
            pools_touched,
            _tokens,
            arrived_at: Instant::now(),
            impacts,
        });

        self.telemetry.swaps_buffered += 1;
    }

    /// Called on NewBlock: find clusters, evaluate combined impact, return opportunities.
    /// Clears the buffer afterward.
    pub fn on_new_block(
        &mut self,
        block_number: u64,
        state: &Arc<State>,
        usd_oracle: &Arc<UsdOracle>,
        gas_oracle: &Arc<GasOracle>,
    ) -> Vec<Opportunity> {
        let mut opportunities = Vec::new();

        if self.buffer.len() < 2 {
            // Need at least 2 pending swaps to form a multi-tx cluster
            self.telemetry.log_and_reset(block_number);
            self.clear();
            return opportunities;
        }

        let eth_price = usd_oracle.get_eth_price_usd();
        if eth_price < 100.0 {
            self.clear();
            return opportunities;
        }

        // 1. Find clusters of related swaps
        let clusters = self.find_clusters();
        self.telemetry.clusters_found = clusters.len() as u64;

        let mut total_sims: usize = 0;

        // 2. Evaluate each cluster (up to cap)
        for cluster in clusters.iter().take(MAX_CLUSTERS_PER_BLOCK) {
            if total_sims >= MAX_SIMS_PER_BLOCK { break; }
            self.telemetry.clusters_evaluated += 1;

            if let Some((opp, sims)) = self.evaluate_cluster(
                &cluster, block_number, state, eth_price, gas_oracle,
            ) {
                total_sims += sims;
                self.telemetry.sims_run += sims as u64;
                self.telemetry.opportunities_found += 1;
                opportunities.push(opp);
            } else {
                total_sims += 1; // at least 1 sim attempted
                self.telemetry.sims_run += 1;
            }
        }

        self.telemetry.log_and_reset(block_number);
        self.clear();
        opportunities
    }

    /// Clear the buffer for the next block.
    fn clear(&mut self) {
        self.buffer.clear();
        self.pool_index.clear();
    }

    /// Find clusters of related swaps using the pool index.
    fn find_clusters(&self) -> Vec<SwapCluster> {
        let mut clusters: Vec<SwapCluster> = Vec::new();
        let mut used: Vec<bool> = vec![false; self.buffer.len()];

        // For each pool that has 2+ pending swaps, form a cluster
        let mut pool_addrs: Vec<&Address> = self.pool_index.keys().collect();
        // Sort by number of swaps touching each pool (descending) — prioritize busy pools
        pool_addrs.sort_by(|a, b| {
            self.pool_index[*b].len().cmp(&self.pool_index[*a].len())
        });

        for pool_addr in pool_addrs {
            let indices = &self.pool_index[pool_addr];
            if indices.len() < 2 { continue; }

            // Collect un-used indices within the time window
            let mut cluster_indices: Vec<usize> = Vec::new();
            let mut reference_time: Option<Instant> = None;

            for &idx in indices {
                if used[idx] { continue; }
                let swap = &self.buffer[idx];

                // Check time window relative to first swap in cluster
                if let Some(ref_t) = reference_time {
                    let elapsed = swap.arrived_at.duration_since(ref_t).as_secs();
                    if elapsed > CLUSTER_TIME_WINDOW_SECS { continue; }
                } else {
                    reference_time = Some(swap.arrived_at);
                }

                cluster_indices.push(idx);
                if cluster_indices.len() >= MAX_CLUSTER_SIZE { break; }
            }

            if cluster_indices.len() < 2 { continue; }

            // Mark as used
            for &idx in &cluster_indices {
                used[idx] = true;
            }

            // Find ALL shared pools across this cluster
            let mut shared_pools = vec![*pool_addr];
            // Check for additional shared pools between cluster members
            for &idx in &cluster_indices {
                for pool in &self.buffer[idx].pools_touched {
                    if *pool != *pool_addr && !shared_pools.contains(pool) {
                        // Check if another cluster member also touches this pool
                        let other_touches = cluster_indices.iter().any(|&other_idx| {
                            other_idx != idx && self.buffer[other_idx].pools_touched.contains(pool)
                        });
                        if other_touches {
                            shared_pools.push(*pool);
                        }
                    }
                }
            }

            let combined_trade_usd: f64 = cluster_indices.iter()
                .flat_map(|&idx| self.buffer[idx].impacts.iter())
                .filter(|imp| shared_pools.contains(&imp.pool_address))
                .map(|imp| imp.trade_usd)
                .sum();

            clusters.push(SwapCluster {
                swap_indices: cluster_indices,
                shared_pools,
                combined_trade_usd,
            });

            if clusters.len() >= MAX_CLUSTERS_PER_BLOCK { break; }
        }

        // Sort clusters by combined trade USD (biggest first)
        clusters.sort_by(|a, b| b.combined_trade_usd.partial_cmp(&a.combined_trade_usd).unwrap_or(std::cmp::Ordering::Equal));
        clusters
    }

    /// Evaluate a cluster: simulate sequential swaps, measure combined impact,
    /// check if the resulting price displacement creates an arb opportunity.
    fn evaluate_cluster(
        &self,
        cluster: &SwapCluster,
        block_number: u64,
        state: &Arc<State>,
        eth_price: f64,
        gas_oracle: &Arc<GasOracle>,
    ) -> Option<(Opportunity, usize)> {
        let mut sims: usize = 0;

        // For each shared pool, simulate all victim swaps sequentially
        // and measure cumulative impact
        for &shared_pool_addr in &cluster.shared_pools {
            let pool = state.get_pool(&shared_pool_addr)?;

            // Collect all impacts on this specific pool, ordered by buffer index
            let mut pool_impacts: Vec<(usize, &VictimImpact)> = Vec::new();
            for &idx in &cluster.swap_indices {
                for imp in &self.buffer[idx].impacts {
                    if imp.pool_address == shared_pool_addr {
                        pool_impacts.push((idx, imp));
                    }
                }
            }
            if pool_impacts.len() < 2 { continue; }

            // Simulate swaps sequentially, building up cumulative post-swap state
            let mut cumulative_state: Option<PostSwapState> = None;
            let mut cumulative_impact_pct: f64 = 0.0;
            let mut cumulative_trade_usd: f64 = 0.0;
            let mut victim_txs: Vec<PendingTransaction> = Vec::new();
            let mut _victim_hashes_raw: Vec<Option<alloy::primitives::Bytes>> = Vec::new();
            let mut _all_zero_for_one = true;
            let mut direction_mixed = false;

            for (buf_idx, impact) in &pool_impacts {
                sims += 1;

                let sim_result = if let Some(ref prev_state) = cumulative_state {
                    // Chain: simulate on the post-swap state from previous victim
                    crate::pricing::simulator::simulate_swap_on_state(
                        prev_state,
                        impact.amount_in,
                        impact.zero_for_one,
                    )
                } else {
                    // First swap: simulate on the actual pool
                    simulate_swap(&pool, impact.amount_in, impact.token_in)
                };

                match sim_result {
                    Some(result) => {
                        cumulative_state = Some(result.new_state);
                        cumulative_impact_pct += result.price_impact_pct;
                        cumulative_trade_usd += impact.trade_usd;

                        if !impact.zero_for_one { _all_zero_for_one = false; }
                        // Detect mixed-direction swaps (one buys, one sells)
                        if !victim_txs.is_empty() && impact.zero_for_one != pool_impacts[0].1.zero_for_one {
                            direction_mixed = true;
                        }

                        victim_txs.push(self.buffer[*buf_idx].tx.clone());
                        _victim_hashes_raw.push(self.buffer[*buf_idx].tx.raw_tx.clone());
                    }
                    None => {
                        debug!("[MULTI-BACKRUN] Simulation failed at step {} for pool {:.8}",
                            victim_txs.len(), shared_pool_addr);
                        break;
                    }
                }
            }

            // Safety: reject if directions are mixed (opposing swaps cancel out)
            if direction_mixed {
                debug!("[MULTI-BACKRUN] Skipping cluster: mixed swap directions on pool {:.8}",
                    shared_pool_addr);
                continue;
            }

            if victim_txs.len() < 2 { continue; }
            if cumulative_impact_pct < MIN_COMBINED_IMPACT_PCT { continue; }

            let cumulative_post_swap = match cumulative_state {
                Some(ref s) => s.clone(),
                None => continue,
            };

            // Build a synthetic VictimImpact representing the COMBINED effect
            let primary_impact = pool_impacts[0].1;
            let combined_victim = VictimImpact {
                pool_address: shared_pool_addr,
                token_in: primary_impact.token_in,
                token_out: primary_impact.token_out,
                amount_in: U256::ZERO, // Not meaningful for combined
                amount_out: U256::ZERO,
                impact_pct: cumulative_impact_pct,
                trade_usd: cumulative_trade_usd,
                pool: pool.clone(),
                post_swap: cumulative_post_swap,
                zero_for_one: primary_impact.zero_for_one,
            };

            // Upper-bound check on combined impact
            let ub = upper_bound::upper_bound_profit_usd(&combined_victim);
            if ub < self.min_profit_usd {
                debug!("[MULTI-BACKRUN] UB_SKIP: pool={:.8} combined_impact={:.2}% trade=${:.0} ub=${:.2}",
                    shared_pool_addr, cumulative_impact_pct, cumulative_trade_usd, ub);
                continue;
            }

            if !upper_bound::qualifies_for_sizing(&combined_victim, self.min_profit_usd) {
                continue;
            }

            // Run sizing on the combined impact
            sims += 8; // coarse grid
            let sizing_result = match sizing::find_optimal_backrun_size(
                &combined_victim, eth_price, state, self.min_profit_usd, None,
            ) {
                Some(r) => r,
                None => continue,
            };
            sims += sizing_result.simulations_run;

            // Gas cost check (multi-tx bundles cost more gas)
            let (base_fee, priority_fee) = gas_oracle.get_fees();
            let gas_price = base_fee + priority_fee;
            let gas_units: u128 = 100_000 + (victim_txs.len() as u128 * 21_000); // base + per-victim overhead
            let gas_cost_wei = gas_units * gas_price;
            let gas_cost_usd = (gas_cost_wei as f64 / 1e18) * eth_price;
            let net_profit = sizing_result.profit_usd - gas_cost_usd;

            if net_profit < self.min_profit_usd { continue; }

            // Sanity checks (same as single-tx backrun)
            if sizing_result.profit_usd > 50_000.0 { continue; }
            if sizing_result.profit_usd > cumulative_trade_usd * 0.20 { continue; }

            let profit_eth = net_profit / eth_price;
            let profit_wei = (profit_eth * 1e18) as u128;

            // Log the multi-backrun telemetry
            let predicted_shift = cumulative_impact_pct;
            info!(
                "[MULTI-BACKRUN] FOUND: cluster_size={} pools_affected={} predicted_price_shift={:.3}% \
                 opportunity_profit=${:.2} | trade=${:.0} pool={:.8} match={:.8} | victims={:?}",
                victim_txs.len(),
                cluster.shared_pools.len(),
                predicted_shift,
                net_profit,
                cumulative_trade_usd,
                shared_pool_addr,
                sizing_result.matching_pool,
                victim_txs.iter().map(|t| t.hash).collect::<Vec<_>>(),
            );

            // Build execution plan
            let plan = {
                use crate::executor::swap_encoder::build_non_v4_multihop_steps;

                let victim_pool = &pool;
                let matching_pool_obj = state.get_pool_shadowed(&sizing_result.matching_pool);

                if let Some(match_pool) = matching_pool_obj {
                    let token_path = vec![
                        primary_impact.token_out,
                        primary_impact.token_in,
                        primary_impact.token_out,
                    ];
                    let pools_ref: Vec<&Pool> = vec![victim_pool, &match_pool];

                    let step1_out_est: u128 = sizing_result.optimal_amount.try_into().unwrap_or(0);
                    let step2_out_est: u128 = (step1_out_est as f64 * 1.01) as u128;
                    let amounts_slippage = vec![
                        (step1_out_est * 95 / 100),
                        (step2_out_est * 95 / 100),
                    ];

                    let contract_addr = self.contract_address;

                    let Some((targets, payloads, values)) = build_non_v4_multihop_steps(
                        &pools_ref,
                        &token_path,
                        &amounts_slippage,
                        sizing_result.optimal_amount,
                        contract_addr,
                    ) else {
                        return None;
                    };

                    Some(ExecutionPlan {
                        created_at: std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default().as_secs(),
                        strategy_name: format!("MultiBackrun_{}tx_{:.8}_{:.8}",
                            victim_txs.len(), shared_pool_addr, sizing_result.matching_pool),
                        expected_profit: U256::from(profit_wei),
                        targets,
                        payloads,
                        values,
                        flash_loan_amount: Some(sizing_result.optimal_amount),
                        flash_loan_token: Some(primary_impact.token_out),
                    })
                } else {
                    None
                }
            };

            return Some((Opportunity {
                strategy: StrategyType::Backrun,
                expected_profit: U256::from(profit_wei),
                gas_cost: U256::from(gas_cost_wei),
                transactions: victim_txs,
                target_block: block_number + 1,
                execution_plan: plan,
                mev_success_probability: Some(0.25), // Lower confidence for multi-tx
                jit_bundle_data: None,
            sandwich_bundle_data: None,
            }, sims));
        }

        None
    }
}
