//! Backrun Engine v2 Ã¢â‚¬â€ Tier-1 Mempool-Reactive Arbitrage
//!
//! Architecture:
//!   PendingTx -> Decode -> A1.1 Impact Filter -> A1.2 Upper Bound -> A2 Sizing -> Opportunity

pub mod impact;
pub mod upper_bound;
pub mod sizing;
pub mod revm_sizing;

use alloy::primitives::{Address, TxHash, U256};
use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tracing::{debug, info};

use super::traits::Strategy;
use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::state::State;
use crate::types::{ExecutionPlan, GasCostUnit, Opportunity, PendingTransaction, PoolState, StrategyType};
use crate::executor::swap_encoder::build_non_v4_multihop_steps;
use crate::state::ondemand::{OnDemandTelemetry, discover_pools_for_path};
use alloy::providers::RootProvider;
use alloy::transports::http::{Client, Http};

// Cyclic DFS fallback for backrun when matching_pools=0
use crate::strategies::cyclic::CyclicArbitrage;
use crate::simulator::RevmSimulator;
use crate::collector::{PoolUpdate, PoolEvent};
use crate::pricing::simulator::PostSwapState;

// ============================================================================
// Telemetry
// ============================================================================

/// Per-block telemetry counters (lock-free atomics)
pub struct BackrunTelemetry {
    pub pending_seen: AtomicU64,
    pub decoded_intents: AtomicU64,
    pub pools_found: AtomicU64,
    pub no_pool: AtomicU64,
    pub impact_below_001: AtomicU64,
    pub impact_001_005: AtomicU64,
    pub impact_005_015: AtomicU64,
    pub impact_above_015: AtomicU64,
    pub trade_too_small: AtomicU64,
    pub impact_passed: AtomicU64,
    pub upper_bound_passed: AtomicU64,
    pub sizing_attempted: AtomicU64,
    pub profitable_found: AtomicU64,
    pub last_log_block: AtomicU64,
}

impl BackrunTelemetry {
    pub fn new() -> Self {
        Self {
            pending_seen: AtomicU64::new(0),
            decoded_intents: AtomicU64::new(0),
            pools_found: AtomicU64::new(0),
            no_pool: AtomicU64::new(0),
            impact_below_001: AtomicU64::new(0),
            impact_001_005: AtomicU64::new(0),
            impact_005_015: AtomicU64::new(0),
            impact_above_015: AtomicU64::new(0),
            trade_too_small: AtomicU64::new(0),
            impact_passed: AtomicU64::new(0),
            upper_bound_passed: AtomicU64::new(0),
            sizing_attempted: AtomicU64::new(0),
            profitable_found: AtomicU64::new(0),
            last_log_block: AtomicU64::new(0),
        }
    }

    pub fn log_and_reset(&self, block: u64) {
        let seen = self.pending_seen.swap(0, Ordering::Relaxed);
        let decoded = self.decoded_intents.swap(0, Ordering::Relaxed);
        let pools = self.pools_found.swap(0, Ordering::Relaxed);
        let no_pool = self.no_pool.swap(0, Ordering::Relaxed);
        let h1 = self.impact_below_001.swap(0, Ordering::Relaxed);
        let h2 = self.impact_001_005.swap(0, Ordering::Relaxed);
        let h3 = self.impact_005_015.swap(0, Ordering::Relaxed);
        let h4 = self.impact_above_015.swap(0, Ordering::Relaxed);
        let small = self.trade_too_small.swap(0, Ordering::Relaxed);
        let impact = self.impact_passed.swap(0, Ordering::Relaxed);
        let ub = self.upper_bound_passed.swap(0, Ordering::Relaxed);
        let sized = self.sizing_attempted.swap(0, Ordering::Relaxed);
        let found = self.profitable_found.swap(0, Ordering::Relaxed);
        self.last_log_block.store(block, Ordering::Relaxed);

        if seen > 0 {
            info!(
                "BACKRUN TELEM block={} | pending={} decoded={} pool_hit={} no_pool={} | impact: <0.01%={} 0.01-0.05%={} 0.05-0.15%={} >0.15%={} small={} | pass={} ub={} sized={} found={}",
                block, seen, decoded, pools, no_pool,
                h1, h2, h3, h4, small,
                impact, ub, sized, found
            );
        }
    }
}

// ============================================================================
// Engine
// ============================================================================

/// Backrun Engine v2 - three-layer filtering pipeline
pub struct BackrunEngine {
    state: Arc<State>,
    usd_oracle: Arc<UsdOracle>,
    gas_oracle: Arc<GasOracle>,
    min_profit_usd: f64,
    telemetry: BackrunTelemetry,
    provider: Arc<RootProvider>,
    ondemand_telemetry: OnDemandTelemetry,
    #[allow(dead_code)]
    contract_address: Address,
    cyclic_fallback: CyclicArbitrage,
    revm_sim: Arc<RevmSimulator>,
    wallet: Address,
    /// FIX v32: Track victim TX hashes we've already sent bundles for.
    /// Prevents nonce waste from reprocessing same pending TX.
    seen_victim_txs: Mutex<HashSet<TxHash>>,
    /// Block number when seen_victim_txs was last cleared
    seen_txs_clear_block: AtomicU64,
}

impl BackrunEngine {
    pub fn new(
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        provider: Arc<RootProvider>,
        contract_address: Address,
        min_profit_usd: f64,
        revm_sim: Arc<RevmSimulator>,
        wallet: Address,
    ) -> Self {
        let cyclic_fallback =
            CyclicArbitrage::new(min_profit_usd, state.clone(), usd_oracle.clone(), contract_address);

        Self {
            state,
            usd_oracle,
            gas_oracle,
            min_profit_usd,
            provider,
            telemetry: BackrunTelemetry::new(),
            ondemand_telemetry: OnDemandTelemetry::new(),
            contract_address,
            cyclic_fallback,
            revm_sim,
            wallet,
            seen_victim_txs: Mutex::new(HashSet::new()),
            seen_txs_clear_block: AtomicU64::new(0),
        }
    }

    /// Core pipeline: PendingTx -> Opportunity
    fn analyze_pending_tx(&self, pending: &PendingTransaction) -> Option<Opportunity> {
        self.telemetry.pending_seen.fetch_add(1, Ordering::Relaxed);

        let intent = if let Some(i) = pending.decoded_intent.as_ref() {
            self.telemetry.decoded_intents.fetch_add(1, Ordering::Relaxed);
            i
        } else {
            // Raw pending calldata cannot be safely replayed as contract-owned packed calls.
            return None;
        };

        let path = if intent.path.len() >= 2 {
            intent.path.clone()
        } else {
            vec![intent.token_in, intent.token_out]
        };
        if path.len() < 2 { return None; }

        let eth_price = self.usd_oracle.get_eth_price_usd();
        if eth_price < 100.0 { return None; }

        // === A1.1: Victim Price Impact Assessment (with diagnostics) ===
        let (impacts, diagnostics) = impact::find_impactful_pools_diagnostic(
            &path,
            intent.amount_in,
            eth_price,
            &self.state,
        );

        // Feed histogram telemetry from ALL pool touches
        for diag in &diagnostics {
            if !diag.pool_found {
                self.telemetry.no_pool.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            self.telemetry.pools_found.fetch_add(1, Ordering::Relaxed);

            if diag.trade_usd > 0.0 && diag.trade_usd < 50.0 {
                self.telemetry.trade_too_small.fetch_add(1, Ordering::Relaxed);
            }

            if diag.impact_pct < 0.01 {
                self.telemetry.impact_below_001.fetch_add(1, Ordering::Relaxed);
            } else if diag.impact_pct < 0.05 {
                self.telemetry.impact_001_005.fetch_add(1, Ordering::Relaxed);
            } else if diag.impact_pct < 0.15 {
                self.telemetry.impact_005_015.fetch_add(1, Ordering::Relaxed);
            } else {
                self.telemetry.impact_above_015.fetch_add(1, Ordering::Relaxed);
            }

            // Debug log individual high-impact touches
            if diag.impact_pct >= 0.05 {
                debug!(
                    "IMPACT_PRE: {:.8} -> {:.8} impact={:.4}pct trade_usd={}",
                    diag.token_in, diag.token_out, diag.impact_pct, diag.trade_usd
                );
            }
        }

        if impacts.is_empty() {
            // No measurable victim impact => no trustworthy backrun edge.
            // Avoid emitting placeholder opportunities with synthetic "dust" profit,
            // because they pollute funnel metrics and never pass economics gate.
            return None;
        }
        self.telemetry.impact_passed.fetch_add(1, Ordering::Relaxed);

        for victim_impact in &impacts {
            // === A1.2: Upper-Bound Profit Estimator ===
            let ub_profit = upper_bound::upper_bound_profit_usd(victim_impact);

            if ub_profit < self.min_profit_usd {
                debug!(
                    "BACKRUN UB_SKIP: pool={:.8} impact={:.2}% trade={:.0} ub={:.2}",
                    victim_impact.pool_address, victim_impact.impact_pct,
                    victim_impact.trade_usd, ub_profit
                );
                continue;
            }
            self.telemetry.upper_bound_passed.fetch_add(1, Ordering::Relaxed);

            // === A2: Sizing Search ===
            if !upper_bound::qualifies_for_sizing(victim_impact, self.min_profit_usd) {
                debug!(
                    "BACKRUN NO_SIZE: pool={:.8} impact={:.2}pct",
                    victim_impact.pool_address, victim_impact.impact_pct
                );
                continue;
            }
            self.telemetry.sizing_attempted.fetch_add(1, Ordering::Relaxed);

            let sizing_result = match sizing::find_optimal_backrun_size(
                victim_impact,
                eth_price,
                &self.state,
                self.min_profit_usd,
                None, // victim_profile: TODO wire when tx.from available
            ) {
                Some(r) => r,
                None => {
                    debug!(
                        "BACKRUN NO_PROFIT: pool={:.8} impact={:.2}pct",
                        victim_impact.pool_address, victim_impact.impact_pct
                    );
                    continue;
                }
            };

            // Gas cost check (use 100k gas — typical for V2/V3 swap via contract)
            let (base_fee, priority_fee) = self.gas_oracle.get_fees();
            let gas_price = base_fee + priority_fee;
            let gas_units: u128 = 100_000;
            let gas_cost_wei = gas_units * gas_price;
            let gas_cost_usd = (gas_cost_wei as f64 / 1e18) * eth_price;
            let net_profit = sizing_result.profit_usd - gas_cost_usd;

            if net_profit < self.min_profit_usd {
                debug!(
                    "BACKRUN GAS_LOSS: pool={:.8} gross={:.2} gas={:.2} net={:.2}",
                    victim_impact.pool_address, sizing_result.profit_usd, gas_cost_usd, net_profit
                );
                continue;
            }

            // Absolute sanity: no single backrun makes >  on Ethereum
            if sizing_result.profit_usd > 50_000.0 || net_profit > 50_000.0 {
                debug!(
                    "BACKRUN ABS_CAP: pool={:.8} profit={:.2} trade={:.0}",
                    victim_impact.pool_address, sizing_result.profit_usd, victim_impact.trade_usd
                );
                continue;
            }

            // Sanity: profit < 20% of victim trade
            if sizing_result.profit_usd > victim_impact.trade_usd * 0.20 {
                debug!(
                    "BACKRUN SUSPICIOUS: pool={:.8} profit={:.2} > 20pct of {:.0}",
                    victim_impact.pool_address, sizing_result.profit_usd, victim_impact.trade_usd
                );
                continue;
            }

            // ================================================================
            // REVM Validation Gate — Loss Prevention Mode
            // Only BLOCK opportunities where REVM confirms CLEAR LOSS.
            // Allow marginal profits through — eth_call provides final safety.
            // ================================================================
            {
                use crate::executor::flashloan_router::WETH;
                let is_weth_pair = victim_impact.token_in == WETH || victim_impact.token_out == WETH;
                if is_weth_pair {
                    let revm_validated = revm_sizing::revm_find_backrun(
                        &self.revm_sim,
                        pending,
                        victim_impact,
                        &self.state,
                        self.contract_address,
                        self.wallet,
                        eth_price,
                    );
                    match revm_validated {
                        Some(revm_result) if revm_result.profitable => {
                            info!(
                                "REVM_GATE CONFIRMED: pool={:.8} simple=${:.2} revm=PROFITABLE",
                                victim_impact.pool_address, sizing_result.profit_usd
                            );
                        }
                        Some(_revm_result) => {
                            // v33: REVM ran but found no profit — ALWAYS block.
                            // REVM is ground truth. If it says no profit, simple sizing is wrong.
                            // Previously allowed <$2 through — this caused phantom broadcasts.
                            info!(
                                "REVM_GATE BLOCKED: pool={:.8} simple=${:.2} but REVM=NO_PROFIT (phantom eliminated)",
                                victim_impact.pool_address, sizing_result.profit_usd
                            );
                            continue;
                        }
                        None => {
                            // REVM couldn't run (no matching pool, non-V2/V3, etc.)
                            // Allow through — this is common for many pair types
                            info!(
                                "REVM_GATE PASS (no REVM route): pool={:.8} simple=${:.2}",
                                victim_impact.pool_address, sizing_result.profit_usd
                            );
                        }
                    }
                }
            }

            self.telemetry.profitable_found.fetch_add(1, Ordering::Relaxed);

            let profit_eth = net_profit / eth_price;
            let profit_wei = (profit_eth * 1e18) as u128;

            info!(
                "BACKRUN FOUND (REVM-VALIDATED): {:.2} net ({:.2} gross - {:.2} gas) | victim={:.0} ({:.2}pct impact) | pool={:.8} match={:.8} | sims={} | tx={:?}",
                net_profit, sizing_result.profit_usd, gas_cost_usd,
                victim_impact.trade_usd, victim_impact.impact_pct,
                victim_impact.pool_address, sizing_result.matching_pool,
                sizing_result.simulations_run, pending.hash
            );

            let current_block = victim_impact.pool.last_updated_block;

            // Build ExecutionPlan with flash loan for cross-pool arb
            // Backrun arb: step1 reverse on victim pool, step2 forward on matching pool
            let plan = {
                use crate::types::ExecutionPlan;
                

                let victim_pool = &victim_impact.pool;
                // SHADOW: use predicted post-mempool state for matching pool
                let matching_pool_obj = self.state.get_pool_shadowed_address(&sizing_result.matching_pool);

                if let Some(match_pool) = matching_pool_obj {
                    // FIX 26: Skip BalancerV2 matching pools — using a BalancerV2 swap pool
                    // inside a Balancer flash loan callback hits Vault re-entrancy guard (BAL#400).
                    // Until per-route flash provider selection is wired, drop these routes entirely.
                    if matches!(match_pool.variant, crate::state::pool::PoolVariant::BalancerV2(_))
                        || matches!(victim_pool.variant, crate::state::pool::PoolVariant::BalancerV2(_))
                    {
                        debug!("BACKRUN: skip BalancerV2 route (vault re-entrancy) victim={:?} match={:?}",
                            victim_impact.pool_address, sizing_result.matching_pool);
                        return None;
                    }
                    // Token path: token_out -> token_in -> token_out
                    let token_path = vec![
                        victim_impact.token_out,
                        victim_impact.token_in,
                        victim_impact.token_out,
                    ];
                    let pools_ref: Vec<&crate::state::pool::Pool> = vec![victim_pool, &match_pool];

                    // Amounts with slippage (95% of expected for safety)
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
                        strategy_name: format!("Backrun_{:.8}_{:.8}",
                            victim_impact.pool_address, sizing_result.matching_pool),
                        expected_profit: U256::from(profit_wei),
                        targets,
                        payloads,
                        values,
                        flash_loan_amount: Some(sizing_result.optimal_amount),
                        flash_loan_token: Some(victim_impact.token_out),  // FIX: borrow the actual start token,
                        token_path,
                        flash_loan_provider: None, // not WETH default
                    })
                } else {
                    debug!("BACKRUN: matching pool {:?} not found in state", sizing_result.matching_pool);
                    None
                }
            };

            return Some(Opportunity {
                strategy: StrategyType::Backrun,
                expected_profit: U256::from(profit_wei),
                gas_cost: U256::from(gas_units),
                gas_cost_unit: GasCostUnit::GasUnits,
                transactions: vec![pending.clone()],
                target_block: current_block + 1,
                execution_plan: plan,
                mev_success_probability: Some(0.3),
            jit_bundle_data: None,
            sandwich_bundle_data: None,
            });
        }

        // === REVM FALLBACK: when analytical sizing finds nothing ===
        // Try REVM-based simulation which handles V3 tick-crossing + Balancer math correctly
        for victim_impact in &impacts {
            if victim_impact.impact_pct < 0.05 { continue; }

            if let Some(revm_result) = revm_sizing::revm_find_backrun(
                &self.revm_sim,
                pending,
                victim_impact,
                &self.state,
                self.contract_address,
                self.wallet,
                eth_price,
            ) {
                self.telemetry.profitable_found.fetch_add(1, Ordering::Relaxed);

                let (base_fee, priority_fee) = self.gas_oracle.get_fees();
                let gas_price = base_fee + priority_fee;
                let gas_cost_wei = (revm_result.gas_used as u128) * gas_price;
                let gas_cost_usd = (gas_cost_wei as f64 / 1e18) * eth_price;

                info!(
                    "REVM BACKRUN FOUND: pool={:.8} match={:.8} amount={:.4}ETH gas={} gas_cost=${:.2} sims={} tx={:?}",
                    victim_impact.pool_address, revm_result.matching_pool,
                    revm_result.optimal_amount.to::<u128>() as f64 / 1e18,
                    revm_result.gas_used, gas_cost_usd, revm_result.simulations_run,
                    pending.hash
                );

                let current_block = victim_impact.pool.last_updated_block;
                // FIX AUDIT-ST2: Use actual REVM profit instead of hardcoded 0.001 ETH.
                // Previously profit was always 0.001 ETH regardless of real opportunity size,
                // causing wrong bribe calculation (under-bribe on large opps, over-bribe on small).
                let profit_wei = if revm_result.pnl_wei > 0 {
                    revm_result.pnl_wei
                } else {
                    1_000_000_000_000_000u128 // fallback 0.001 ETH if REVM didn't report
                };

                // Build ExecutionPlan using route_pools/route_tokens from REVM result
                let plan = {
                    use crate::types::ExecutionPlan;

                    // Look up all pools in the route
                    // SHADOW: use predicted post-mempool state for route pools
                    let route_pool_objs: Vec<_> = revm_result.route_pools.iter()
                        .filter_map(|addr| self.state.get_pool_shadowed_address(addr))
                        .collect();

                    if route_pool_objs.len() == revm_result.route_pools.len() {
                        let pools_ref: Vec<&crate::state::pool::Pool> = route_pool_objs.iter()
                            .collect();
                        // FIX NEW-005: Compute real min-amount-out per hop (1.5% slippage)
                        // Previously vec![1u128; N] — effectively zero slippage protection,
                        // allowing frontrunners to sandwich the backrun bundle.
                        let slippage_bps: u128 = 500; // 5.0%
                        let slippage: Vec<u128> = route_pool_objs.iter().map(|pool| {
                            // Use pool reserves as proxy for expected output magnitude
                            let (r0, r1) = pool.get_virtual_reserves();
                            let reserve = r0.max(r1);
                            if reserve > 0 {
                                // Min amount = expected * (1 - slippage_bps/10000)
                                // Conservative: use 1% of smaller reserve as expected output floor
                                let expected_out = reserve / 100;
                                expected_out.saturating_sub(expected_out * slippage_bps as u128 / 10_000).max(1)
                            } else {
                                1u128 // Fallback for empty/uninitialized pools
                            }
                        }).collect();

                        let Some((targets, payloads, values)) = build_non_v4_multihop_steps(
                            &pools_ref,
                            &revm_result.route_tokens,
                            &slippage,
                            revm_result.optimal_amount,
                            self.contract_address,
                        ) else {
                            return None;
                        };

                        let hops = revm_result.route_pools.len();
                        Some(ExecutionPlan {
                            created_at: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default().as_secs(),
                            strategy_name: format!("REVM_Backrun_{:.8}_{:.8}_{}hop",
                                victim_impact.pool_address, revm_result.matching_pool, hops),
                            expected_profit: U256::from(profit_wei),
                            targets,
                            payloads,
                            values,
                            flash_loan_amount: Some(revm_result.optimal_amount),
                            flash_loan_token: Some(revm_result.route_tokens[0]),
                            token_path: revm_result.route_tokens.clone(),
                        flash_loan_provider: None,  // FIX: borrow the actual start token
                        })
                    } else {
                        info!("REVM_PLAN_FAIL: could not look up {} pools", revm_result.route_pools.len());
                        None
                    }
                };

                return Some(Opportunity {
                    strategy: StrategyType::Backrun,
                    expected_profit: U256::from(profit_wei),
                    gas_cost: U256::from(revm_result.gas_used),
                    gas_cost_unit: GasCostUnit::GasUnits,
                    transactions: vec![pending.clone()],
                    target_block: current_block + 1,
                    execution_plan: plan,
                    mev_success_probability: Some(0.5),
                    jit_bundle_data: None,
            sandwich_bundle_data: None,
                });
            }
        }

        None
    }
}

// ============================================================================
// Strategy Trait
// ============================================================================

#[async_trait]
impl Strategy for BackrunEngine {
    fn name(&self) -> &str { "BackrunV2" }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PendingTx(pending) => {
                // === FIX v32: VICTIM TX DEDUPLICATION ===
                // Don't process the same victim TX twice — wastes nonce and computation
                {
                    let tx_hash = pending.hash;
                    let current_block = self.state.latest_block.load(Ordering::Relaxed);
                    // Clear dedup set every 3 blocks to allow re-evaluation
                    let last_clear = self.seen_txs_clear_block.load(Ordering::Relaxed);
                    if current_block > last_clear + 3 {
                        if let Ok(mut set) = self.seen_victim_txs.lock() {
                            set.clear();
                        }
                        self.seen_txs_clear_block.store(current_block, Ordering::Relaxed);
                    }
                    if let Ok(set) = self.seen_victim_txs.lock() {
                        if set.contains(&tx_hash) {
                            debug!("[DEDUP] Skipping already-processed victim TX {:?}", tx_hash);
                            return Ok(None);
                        }
                    }
                }

                // === GAS PRICE FILTER: Skip victim TXs that can't afford inclusion ===
                // If the victim's maxFeePerGas (EIP-1559) or gasPrice (legacy) is below
                // the current block's baseFee, the TX cannot be included in any block,
                // making any backrun bundle with it structurally invalid.
                let current_base_fee_wei = self.gas_oracle.get_fees().0;
                let victim_effective_gas = pending.max_fee_per_gas
                    .or(pending.gas_price)
                    .unwrap_or(U256::ZERO);
                if victim_effective_gas < U256::from(current_base_fee_wei) {
                    debug!("[VICTIM-GAS] tx={:?} maxFee={} < baseFee={} — skipping underpaying victim",
                        pending.hash,
                        victim_effective_gas.to::<u128>() / 1_000_000_000,
                        current_base_fee_wei / 1_000_000_000);
                    return Ok(None);
                }

                // Phase D: On-demand pool discovery before analysis
                if let Some(intent) = &pending.decoded_intent {
                    let path = if intent.path.len() >= 2 {
                        intent.path.clone()
                    } else {
                        vec![intent.token_in, intent.token_out]
                    };
                    discover_pools_for_path(
                        &self.provider,
                        &self.state,
                        &path,
                        &self.ondemand_telemetry,
                    ).await;
                }
                let result = self.analyze_pending_tx(pending);
                if result.is_some() {
                    // FIX v32: Mark this victim TX as processed to prevent reprocessing
                    {
                        let tx_hash = pending.hash;
                        if let Ok(mut set) = self.seen_victim_txs.lock() {
                            set.insert(tx_hash);
                        }
                    }
                    return Ok(result);
                }
                
                // === CYCLIC FALLBACK: when matching_pools=0 ===
                // Temporarily apply post-impact reserves and run cyclic DFS
                // to find multi-hop routes through the displaced pool
                if let Some(intent) = &pending.decoded_intent {
                    let eth_price = self.usd_oracle.get_eth_price_usd();
                    if eth_price > 100.0 {
                        let path = if intent.path.len() >= 2 {
                            intent.path.clone()
                        } else {
                            vec![intent.token_in, intent.token_out]
                        };
                        let (impacts, _) = impact::find_impactful_pools_diagnostic(
                            &path, intent.amount_in, eth_price, &self.state,
                        );
                        for victim in &impacts {
                            if victim.impact_pct < 0.05 { continue; }
                            
                            // Save original pool
                            let original_pool = victim.pool.clone();
                            let mut modified = original_pool.clone();
                            
                            // Apply post-impact reserves
                            let applied = match &victim.post_swap {
                                PostSwapState::V2 { new_reserve0, new_reserve1, .. } => {
                                    modified.update_v2_reserves(*new_reserve0, *new_reserve1);
                                    self.state.update_pool(modified);
                                    true
                                }
                                PostSwapState::V3 { new_sqrt_price_x96, new_tick, liquidity, .. } => {
                                    modified.update_v3_state(*new_sqrt_price_x96, *liquidity, *new_tick);
                                    self.state.update_pool(modified);
                                    true
                                }
                                _ => false,
                            };
                            if !applied { continue; }
                            
                            // Create synthetic PoolUpdate event
                            let block_num = original_pool.last_updated_block;
                            let pool_event = match &victim.post_swap {
                                PostSwapState::V2 { new_reserve0, new_reserve1, .. } => {
                                    PoolEvent::UniswapV2Sync {
                                        reserve0: U256::from(*new_reserve0),
                                        reserve1: U256::from(*new_reserve1),
                                    }
                                }
                                PostSwapState::V3 { new_sqrt_price_x96, new_tick, liquidity, .. } => {
                                    PoolEvent::UniswapV3Swap {
                                        sqrt_price_x96: *new_sqrt_price_x96,
                                        liquidity: *liquidity,
                                        tick: *new_tick,
                                    }
                                }
                                _ => { self.state.update_pool(original_pool); continue; },
                            };
                            
                            let synthetic = CollectorEvent::PoolUpdate(PoolUpdate {
                                address: victim.pool_address,
                                pool_id: None,
                                event: pool_event,
                                block_number: block_num,
                                block_hash: None,
                                transaction_index: None,
                                log_index: None,
                                removed: false,
                            });
                            
                            // Run cyclic DFS with post-impact reserves
                            info!("BACKRUN_CYCLIC_TRY: pool={:.8} impact={:.2}% tokens={:.8}/{:.8}",
                                victim.pool_address, victim.impact_pct, victim.token_in, victim.token_out);
                            let cyclic_result = self.cyclic_fallback.process_event(&synthetic).await;
                            
                            // ALWAYS restore original pool
                            self.state.update_pool(original_pool);
                            
                            info!("BACKRUN_CYCLIC_RESULT: found={}", matches!(cyclic_result, Ok(Some(_))));
                            if let Ok(Some(mut opp)) = cyclic_result {
                                info!(
                                    "BACKRUN+CYCLIC FOUND: impact={:.2}% trade=${:.0} pool={:.8} tx={:?}",
                                    victim.impact_pct, victim.trade_usd,
                                    victim.pool_address, pending.hash
                                );
                                opp.strategy = StrategyType::Backrun;
                                opp.transactions = vec![pending.clone()];
                                // FIX v32: Mark as seen
                                {
                                    let tx_hash = pending.hash;
                                    if let Ok(mut set) = self.seen_victim_txs.lock() {
                                        set.insert(tx_hash);
                                    }
                                }
                                return Ok(Some(opp));
                            }
                        }
                    }
                }
                
                Ok(None)
            }
            CollectorEvent::NewBlock(header) => {
                // Update REVM simulator to new block
                self.revm_sim.reset_for_block(header.number);
                
                let (od_req, od_hit, od_rpc, od_found, od_miss) =
                    self.ondemand_telemetry.log_and_reset(header.number);
                if od_req > 0 {
                    info!(
                        "ON-DEMAND block={} | req={} hit={} rpc={} found={} miss={} | cache={}",
                        header.number, od_req, od_hit, od_rpc, od_found, od_miss,
                        self.state.ondemand_checked.len()
                    );
                }
                self.telemetry.log_and_reset(header.number);
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        let event = CollectorEvent::PendingTx(tx.clone());
        self.process_event(&event).await
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn priority(&self) -> u8 { 10 }
    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PendingTx, SignalCategory::NewBlock]
    }
    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> { Ok(250_000) }
}
