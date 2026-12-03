//! Flow-Based Backrun Predictor
//!
//! Detects directional trading pressure in the mempool and anticipates
//! price movements before arbitrage becomes obvious from single transactions.
//!
//! Architecture:
//!   PendingTx → FlowTracker → PressureAggregation → FlowClassification
//!                → PredictiveSimulation → Opportunity
//!
//! Key distinction from MultiBackrunPredictor:
//!   Multi-backrun clusters by *shared pool* (same pool hit by multiple txs).
//!   Flow predictor clusters by *directional pressure* (same token bought/sold
//!   across different pools), detecting macro-level flow patterns.

use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, info};

use crate::pricing::oracle::UsdOracle;
use crate::pricing::gas::GasOracle;
use crate::pricing::simulator::{simulate_swap, simulate_swap_on_state, PostSwapState};
use crate::state::pool::Pool;
use crate::state::State;
use crate::strategies::backrun::impact::{self, VictimImpact, estimate_trade_usd};
use crate::strategies::backrun::upper_bound;
use crate::strategies::backrun::sizing;
use crate::types::{Opportunity, PendingTransaction, StrategyType, ExecutionPlan};
use crate::executor::swap_encoder::build_multihop_steps;

// ============================================================================
// Constants
// ============================================================================

/// Max swaps per directional cluster
const MAX_CLUSTER_SIZE: usize = 6;
/// Max clusters to evaluate per block
const MAX_CLUSTERS_PER_BLOCK: usize = 15;
/// Max simulations per block
const MAX_SIMS_PER_BLOCK: usize = 60;
/// Rolling window for flow accumulation (seconds)
const FLOW_WINDOW_SECS: u64 = 10;
/// Minimum cumulative USD volume to trigger evaluation
const MIN_CLUSTER_VOLUME_USD: f64 = 500.0;
/// Minimum number of swaps in a direction to form a cluster
const MIN_SWAPS_FOR_CLUSTER: usize = 2;
/// Minimum net imbalance ratio to classify as directional
const MIN_IMBALANCE_RATIO: f64 = 0.65;
/// Minimum predicted price move to bother with sizing (%)
const MIN_PREDICTED_MOVE_PCT: f64 = 0.02;

// ============================================================================
// Flow Direction
// ============================================================================

/// Direction of a swap relative to a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlowDirection {
    /// Token is being bought (token_out = target token)
    Buy,
    /// Token is being sold (token_in = target token)
    Sell,
}

impl std::fmt::Display for FlowDirection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlowDirection::Buy => write!(f, "BUY"),
            FlowDirection::Sell => write!(f, "SELL"),
        }
    }
}

// ============================================================================
// Flow Entry — one decoded swap in the buffer
// ============================================================================

/// A single decoded swap tracked in the flow buffer.
#[derive(Debug, Clone)]
struct FlowEntry {
    tx: PendingTransaction,
    token_in: Address,
    token_out: Address,
    amount_in: U256,
    trade_usd: f64,
    pool_address: Address,
    _direction_for_out: FlowDirection, // relative to token_out: this is a Buy
    arrived_at: Instant,
    impact: Option<VictimImpact>,
}

// ============================================================================
// Token Flow Key — aggregation key for directional pressure
// ============================================================================

/// Key for grouping flows: a specific token being pushed in one direction.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TokenFlowKey {
    /// The token experiencing directional pressure
    token: Address,
    /// Buy or Sell pressure
    direction: FlowDirection,
}

// ============================================================================
// Flow Cluster — aggregated directional pressure
// ============================================================================

/// A detected cluster of directional flow pressure.
#[derive(Debug)]
struct FlowCluster {
    /// The token under pressure
    token: Address,
    /// Direction of pressure
    direction: FlowDirection,
    /// Indices into the flow buffer
    entry_indices: Vec<usize>,
    /// Distinct pools involved
    pools: Vec<Address>,
    /// Cumulative USD volume
    cumulative_volume_usd: f64,
    /// Average trade size USD
    _avg_trade_usd: f64,
    /// Net imbalance ratio (0..1, higher = more agreement in direction)
    _imbalance_ratio: f64,
}

// ============================================================================
// Flow Telemetry
// ============================================================================

struct FlowTelemetry {
    entries_buffered: u64,
    clusters_found: u64,
    clusters_evaluated: u64,
    sims_run: u64,
    opportunities_found: u64,
}

impl FlowTelemetry {
    fn new() -> Self {
        Self {
            entries_buffered: 0,
            clusters_found: 0,
            clusters_evaluated: 0,
            sims_run: 0,
            opportunities_found: 0,
        }
    }

    fn log_and_reset(&mut self, block: u64) {
        if self.entries_buffered > 0 || self.clusters_found > 0 {
            info!(
                "[FLOW-PREDICT] block={} entries={} clusters={} evaluated={} sims={} found={}",
                block, self.entries_buffered, self.clusters_found,
                self.clusters_evaluated, self.sims_run, self.opportunities_found,
            );
        }
        *self = Self::new();
    }
}

// ============================================================================
// Flow Predictor
// ============================================================================

pub struct FlowPredictor {
    /// Rolling buffer of decoded swap flows
    buffer: Vec<FlowEntry>,
    /// Token+Direction → buffer indices for fast aggregation
    flow_index: HashMap<TokenFlowKey, Vec<usize>>,
    /// Telemetry counters
    telemetry: FlowTelemetry,
    /// Min profit threshold
    min_profit_usd: f64,
    /// Contract address for execution plan
    contract_address: Address,
}

impl FlowPredictor {
    pub fn new(min_profit_usd: f64, contract_address: Address) -> Self {
        Self {
            buffer: Vec::with_capacity(128),
            flow_index: HashMap::with_capacity(64),
            telemetry: FlowTelemetry::new(),
            min_profit_usd,
            contract_address,
        }
    }

    /// Ingest a decoded pending swap into the flow tracker.
    /// Called from PendingTx handler for every decoded swap.
    pub fn ingest(&mut self, tx: &PendingTransaction, state: &State, eth_price: f64) {
        let intent = match &tx.decoded_intent {
            Some(i) => i,
            None => return,
        };

        // Estimate trade USD
        let trade_usd = estimate_trade_usd(intent.token_in, intent.amount_in, eth_price, state);
        if trade_usd < 1.0 { return; } // Skip dust

        // Find pool address for this swap (first pool in the path)
        let path = if intent.path.len() >= 2 {
            &intent.path[..]
        } else {
            return;
        };

        // Get impact for the primary pool
        let (impacts, _) = impact::find_impactful_pools_diagnostic(
            path, intent.amount_in, eth_price, state,
        );

        let primary_impact = impacts.first().cloned();
        let pool_address = primary_impact.as_ref()
            .map(|i| i.pool_address)
            .unwrap_or_else(|| Address::ZERO);

        if pool_address == Address::ZERO { return; }

        let idx = self.buffer.len();

        // Index by token_out (Buy pressure on token_out)
        let buy_key = TokenFlowKey {
            token: intent.token_out,
            direction: FlowDirection::Buy,
        };
        self.flow_index.entry(buy_key).or_default().push(idx);

        // Index by token_in (Sell pressure on token_in)
        let sell_key = TokenFlowKey {
            token: intent.token_in,
            direction: FlowDirection::Sell,
        };
        self.flow_index.entry(sell_key).or_default().push(idx);

        self.buffer.push(FlowEntry {
            tx: tx.clone(),
            token_in: intent.token_in,
            token_out: intent.token_out,
            amount_in: intent.amount_in,
            trade_usd,
            pool_address,
            _direction_for_out: FlowDirection::Buy,
            arrived_at: Instant::now(),
            impact: primary_impact,
        });

        self.telemetry.entries_buffered += 1;
    }

    /// Called on NewBlock: analyze flow pressure, predict price movements,
    /// find arbitrage opportunities. Clears buffer afterward.
    pub fn on_new_block(
        &mut self,
        block_number: u64,
        state: &Arc<State>,
        usd_oracle: &Arc<UsdOracle>,
        gas_oracle: &Arc<GasOracle>,
    ) -> Vec<Opportunity> {
        let mut opportunities = Vec::new();

        if self.buffer.len() < MIN_SWAPS_FOR_CLUSTER {
            self.telemetry.log_and_reset(block_number);
            self.clear();
            return opportunities;
        }

        let eth_price = usd_oracle.get_eth_price_usd();
        if eth_price < 100.0 {
            self.clear();
            return opportunities;
        }

        // 1. Build directional clusters
        let clusters = self.build_clusters();
        self.telemetry.clusters_found = clusters.len() as u64;

        let mut total_sims: usize = 0;

        // 2. Evaluate clusters (sorted by volume, capped)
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
                total_sims += 1;
                self.telemetry.sims_run += 1;
            }
        }

        self.telemetry.log_and_reset(block_number);
        self.clear();
        opportunities
    }

    fn clear(&mut self) {
        self.buffer.clear();
        self.flow_index.clear();
    }

    /// Build directional flow clusters from the buffer.
    fn build_clusters(&self) -> Vec<FlowCluster> {
        let mut clusters: Vec<FlowCluster> = Vec::new();
        let now = Instant::now();

        // Collect all flow keys with enough entries
        let mut flow_keys: Vec<&TokenFlowKey> = self.flow_index.keys()
            .filter(|k| {
                let indices = &self.flow_index[*k];
                indices.len() >= MIN_SWAPS_FOR_CLUSTER
            })
            .collect();

        // Sort by total volume descending
        flow_keys.sort_by(|a, b| {
            let vol_a: f64 = self.flow_index[*a].iter()
                .map(|&i| self.buffer[i].trade_usd).sum();
            let vol_b: f64 = self.flow_index[*b].iter()
                .map(|&i| self.buffer[i].trade_usd).sum();
            vol_b.partial_cmp(&vol_a).unwrap_or(std::cmp::Ordering::Equal)
        });

        for key in flow_keys {
            let indices = &self.flow_index[key];

            // Filter by time window
            let valid_indices: Vec<usize> = indices.iter()
                .copied()
                .filter(|&i| {
                    let elapsed = now.duration_since(self.buffer[i].arrived_at).as_secs();
                    elapsed <= FLOW_WINDOW_SECS
                })
                .take(MAX_CLUSTER_SIZE)
                .collect();

            if valid_indices.len() < MIN_SWAPS_FOR_CLUSTER { continue; }

            // Collect distinct pools
            let mut pools: Vec<Address> = Vec::new();
            for &idx in &valid_indices {
                let pool = self.buffer[idx].pool_address;
                if !pools.contains(&pool) {
                    pools.push(pool);
                }
            }

            // Calculate cumulative volume
            let cumulative_volume_usd: f64 = valid_indices.iter()
                .map(|&i| self.buffer[i].trade_usd)
                .sum();

            if cumulative_volume_usd < MIN_CLUSTER_VOLUME_USD { continue; }

            let avg_trade_usd = cumulative_volume_usd / valid_indices.len() as f64;

            // Calculate imbalance ratio:
            // For a Buy cluster on token X, count how many of these entries
            // are actually buying X vs selling X
            let agreement_count = valid_indices.iter()
                .filter(|&&i| {
                    let entry = &self.buffer[i];
                    match key.direction {
                        FlowDirection::Buy => entry.token_out == key.token,
                        FlowDirection::Sell => entry.token_in == key.token,
                    }
                })
                .count();
            let imbalance_ratio = agreement_count as f64 / valid_indices.len() as f64;

            if imbalance_ratio < MIN_IMBALANCE_RATIO { continue; }

            clusters.push(FlowCluster {
                token: key.token,
                direction: key.direction,
                entry_indices: valid_indices,
                pools,
                cumulative_volume_usd,
                _avg_trade_usd: avg_trade_usd,
                _imbalance_ratio: imbalance_ratio,
            });

            if clusters.len() >= MAX_CLUSTERS_PER_BLOCK { break; }
        }

        // Sort by cumulative volume
        clusters.sort_by(|a, b| {
            b.cumulative_volume_usd.partial_cmp(&a.cumulative_volume_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        clusters
    }

    /// Evaluate a flow cluster: simulate sequential swaps on each pool,
    /// measure cumulative price displacement, find arb opportunity.
    fn evaluate_cluster(
        &self,
        cluster: &FlowCluster,
        block_number: u64,
        state: &Arc<State>,
        eth_price: f64,
        gas_oracle: &Arc<GasOracle>,
    ) -> Option<(Opportunity, usize)> {
        let mut sims: usize = 0;

        // Group entries by pool — simulate flow through each pool independently
        let mut pool_entries: HashMap<Address, Vec<usize>> = HashMap::new();
        for &idx in &cluster.entry_indices {
            let pool = self.buffer[idx].pool_address;
            pool_entries.entry(pool).or_default().push(idx);
        }

        // Find the pool with maximum flow (most promising for arb)
        let mut best_pool: Option<Address> = None;
        let mut best_cumulative_impact: f64 = 0.0;
        let mut best_post_state: Option<PostSwapState> = None;
        let mut best_victim_txs: Vec<PendingTransaction> = Vec::new();
        let mut best_primary_impact: Option<VictimImpact> = None;
        let mut best_trade_usd: f64 = 0.0;

        for (pool_addr, entry_idxs) in &pool_entries {
            if entry_idxs.len() < 2 { continue; }

            let pool = match state.get_pool(pool_addr) {
                Some(p) => p,
                None => continue,
            };

            // Simulate swaps sequentially on the pool
            let mut cumulative_state: Option<PostSwapState> = None;
            let mut cumulative_impact: f64 = 0.0;
            let mut cumulative_trade_usd: f64 = 0.0;
            let mut victim_txs: Vec<PendingTransaction> = Vec::new();
            let mut first_impact: Option<VictimImpact> = None;
            let mut first_direction: Option<bool> = None;
            let mut direction_consistent = true;

            for &idx in entry_idxs {
                let entry = &self.buffer[idx];
                sims += 1;

                // Determine zero_for_one from pool token ordering
                let zero_for_one = entry.token_in == pool.token0;

                // Check direction consistency
                if let Some(first_dir) = first_direction {
                    if zero_for_one != first_dir {
                        direction_consistent = false;
                        break;
                    }
                } else {
                    first_direction = Some(zero_for_one);
                }

                let sim_result = if let Some(ref prev_state) = cumulative_state {
                    simulate_swap_on_state(prev_state, entry.amount_in, zero_for_one)
                } else {
                    simulate_swap(&pool, entry.amount_in, entry.token_in)
                };

                match sim_result {
                    Some(result) => {
                        cumulative_state = Some(result.new_state);
                        cumulative_impact += result.price_impact_pct;
                        cumulative_trade_usd += entry.trade_usd;
                        victim_txs.push(entry.tx.clone());

                        if first_impact.is_none() {
                            // Build the first VictimImpact for later use
                            if let Some(ref imp) = entry.impact {
                                first_impact = Some(imp.clone());
                            }
                        }
                    }
                    None => {
                        debug!("[FLOW-PREDICT] sim failed at step {} pool={:.8}",
                            victim_txs.len(), pool_addr);
                        break;
                    }
                }

                if victim_txs.len() >= MAX_CLUSTER_SIZE { break; }
            }

            if !direction_consistent { continue; }
            if victim_txs.len() < 2 { continue; }
            if cumulative_impact < MIN_PREDICTED_MOVE_PCT { continue; }

            // Track the best pool
            if cumulative_impact > best_cumulative_impact {
                best_cumulative_impact = cumulative_impact;
                best_pool = Some(*pool_addr);
                best_post_state = cumulative_state;
                best_victim_txs = victim_txs;
                best_primary_impact = first_impact;
                best_trade_usd = cumulative_trade_usd;
            }
        }

        // If no pool had significant combined impact, also check the
        // aggregate flow across ALL pools (the key flow-based insight)
        if best_victim_txs.len() < 2 {
            return self.evaluate_cross_pool_flow(
                cluster, block_number, state, eth_price, gas_oracle, sims,
            );
        }

        let pool_addr = best_pool?;
        let post_swap = best_post_state?;
        let primary_impact = best_primary_impact?;
        let pool = state.get_pool(&pool_addr)?;

        // Build combined VictimImpact for sizing
        let combined_victim = VictimImpact {
            pool_address: pool_addr,
            token_in: primary_impact.token_in,
            token_out: primary_impact.token_out,
            amount_in: U256::ZERO,
            amount_out: U256::ZERO,
            impact_pct: best_cumulative_impact,
            trade_usd: best_trade_usd,
            pool: pool.clone(),
            post_swap,
            zero_for_one: primary_impact.zero_for_one,
        };

        self.try_build_opportunity(
            &combined_victim, &best_victim_txs, cluster, &pool,
            block_number, state, eth_price, gas_oracle, sims,
        )
    }

    /// Cross-pool flow analysis: when the same token is being bought/sold
    /// through DIFFERENT pools, the overall pressure may still create arb.
    fn evaluate_cross_pool_flow(
        &self,
        cluster: &FlowCluster,
        block_number: u64,
        state: &Arc<State>,
        eth_price: f64,
        gas_oracle: &Arc<GasOracle>,
        mut sims: usize,
    ) -> Option<(Opportunity, usize)> {
        if cluster.pools.len() < 2 || cluster.entry_indices.len() < 2 {
            return None;
        }

        // The flow insight: if token X is being bought through pools A, B, C,
        // each pool's token X price will rise. Find the pool with the most
        // impact and look for arb routes from that pool state.

        let mut pool_impacts: Vec<(Address, f64, PostSwapState, VictimImpact)> = Vec::new();

        for &pool_addr in &cluster.pools {
            let pool = match state.get_pool(&pool_addr) {
                Some(p) => p,
                None => continue,
            };

            // Find entries touching this pool
            let entries_for_pool: Vec<usize> = cluster.entry_indices.iter()
                .copied()
                .filter(|&i| self.buffer[i].pool_address == pool_addr)
                .collect();

            if entries_for_pool.is_empty() { continue; }

            let mut pool_post_state: Option<PostSwapState> = None;
            let mut pool_impact: f64 = 0.0;
            let mut pool_trade_usd: f64 = 0.0;
            let mut first_imp: Option<VictimImpact> = None;

            for &idx in &entries_for_pool {
                let entry = &self.buffer[idx];
                let zero_for_one = entry.token_in == pool.token0;
                sims += 1;

                let sim = if let Some(ref ps) = pool_post_state {
                    simulate_swap_on_state(ps, entry.amount_in, zero_for_one)
                } else {
                    simulate_swap(&pool, entry.amount_in, entry.token_in)
                };

                if let Some(result) = sim {
                    pool_post_state = Some(result.new_state);
                    pool_impact += result.price_impact_pct;
                    pool_trade_usd += entry.trade_usd;
                    if first_imp.is_none() {
                        if let Some(ref imp) = entry.impact {
                            first_imp = Some(imp.clone());
                        }
                    }
                }
            }

            if let (Some(ps), Some(fi)) = (pool_post_state, first_imp) {
                let mut combined = fi.clone();
                combined.impact_pct = pool_impact;
                combined.trade_usd = pool_trade_usd;
                combined.post_swap = ps.clone();
                pool_impacts.push((pool_addr, pool_impact, ps, combined));
            }
        }

        if pool_impacts.is_empty() { return None; }

        // Pick the pool with highest impact
        pool_impacts.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

        let (best_addr, _best_impact, _best_ps, combined_victim) = &pool_impacts[0];

        if combined_victim.impact_pct < MIN_PREDICTED_MOVE_PCT { return None; }

        let pool = state.get_pool(best_addr)?;
        let victim_txs: Vec<PendingTransaction> = cluster.entry_indices.iter()
            .map(|&i| self.buffer[i].tx.clone())
            .collect();

        self.try_build_opportunity(
            combined_victim, &victim_txs, cluster, &pool,
            block_number, state, eth_price, gas_oracle, sims,
        )
    }

    /// Shared logic: upper-bound → sizing → gas → sanity → build opportunity
    fn try_build_opportunity(
        &self,
        combined_victim: &VictimImpact,
        victim_txs: &[PendingTransaction],
        cluster: &FlowCluster,
        pool: &Pool,
        block_number: u64,
        state: &Arc<State>,
        eth_price: f64,
        gas_oracle: &Arc<GasOracle>,
        sims: usize,
    ) -> Option<(Opportunity, usize)> {
        // Upper-bound check
        let ub = upper_bound::upper_bound_profit_usd(combined_victim);
        if ub < self.min_profit_usd {
            debug!("[FLOW-PREDICT] UB_SKIP: token={:.8} dir={} impact={:.3}% vol=${:.0} ub=${:.2}",
                cluster.token, cluster.direction, combined_victim.impact_pct,
                cluster.cumulative_volume_usd, ub);
            return None;
        }

        if !upper_bound::qualifies_for_sizing(combined_victim, self.min_profit_usd) {
            return None;
        }

        // Run sizing
        let sizing_result = sizing::find_optimal_backrun_size(
            combined_victim, eth_price, state, self.min_profit_usd, None,
        )?;

        let total_sims = sims + sizing_result.simulations_run;

        // Gas cost
        let (base_fee, priority_fee) = gas_oracle.get_fees();
        let gas_price = base_fee + priority_fee;
        let gas_units: u128 = 120_000 + (victim_txs.len() as u128 * 21_000);
        let gas_cost_wei = gas_units * gas_price;
        let gas_cost_usd = (gas_cost_wei as f64 / 1e18) * eth_price;
        let net_profit = sizing_result.profit_usd - gas_cost_usd;

        if net_profit < self.min_profit_usd { return None; }

        // Sanity checks
        if sizing_result.profit_usd > 50_000.0 { return None; }
        if sizing_result.profit_usd > cluster.cumulative_volume_usd * 0.20 { return None; }

        let profit_eth = net_profit / eth_price;
        let profit_wei = (profit_eth * 1e18) as u128;

        // Telemetry
        info!(
            "[FLOW-PREDICT] pool={:.8} cluster_size={} direction={} volume=${:.0} \
             predicted_price_move={:.3}%",
            combined_victim.pool_address,
            victim_txs.len(),
            cluster.direction,
            cluster.cumulative_volume_usd,
            combined_victim.impact_pct,
        );
        info!(
            "[FLOW-ARB] predicted_profit=${:.2} cluster_size={} pools_impacted={} | \
             match={:.8} sizing=${:.2} gas=${:.2}",
            net_profit,
            victim_txs.len(),
            cluster.pools.len(),
            sizing_result.matching_pool,
            sizing_result.profit_usd,
            gas_cost_usd,
        );

        // Build execution plan
        let plan = {
            let matching_pool_obj = state.get_pool_shadowed(&sizing_result.matching_pool);

            if let Some(match_pool) = matching_pool_obj {
                let primary = combined_victim;
                let token_path = vec![
                    primary.token_out,
                    primary.token_in,
                    primary.token_out,
                ];
                let pools_ref: Vec<&Pool> = vec![pool, &match_pool];

                let step1_out_est: u128 = sizing_result.optimal_amount.try_into().unwrap_or(0);
                let step2_out_est: u128 = (step1_out_est as f64 * 1.01) as u128;
                let amounts_slippage = vec![
                    (step1_out_est * 95 / 100),
                    (step2_out_est * 95 / 100),
                ];

                let (targets, payloads, values) = build_multihop_steps(
                    &pools_ref,
                    &token_path,
                    &amounts_slippage,
                    sizing_result.optimal_amount,
                    self.contract_address,
                );

                Some(ExecutionPlan {
                    created_at: std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default().as_secs(),
                    strategy_name: format!("FlowPredict_{}tx_{:.8}_{:.8}",
                        victim_txs.len(), combined_victim.pool_address,
                        sizing_result.matching_pool),
                    expected_profit: U256::from(profit_wei),
                    targets,
                    payloads,
                    values,
                    flash_loan_amount: Some(sizing_result.optimal_amount),
                    flash_loan_token: Some(primary.token_out),
                })
            } else {
                None
            }
        };

        Some((Opportunity {
            strategy: StrategyType::Backrun,
            expected_profit: U256::from(profit_wei),
            gas_cost: U256::from(gas_cost_wei),
            transactions: victim_txs.to_vec(),
            target_block: block_number + 1,
            execution_plan: plan,
            mev_success_probability: Some(0.20), // Lower than single-tx (flow-predicted)
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        }, total_sims))
    }
}
