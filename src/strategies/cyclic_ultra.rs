//! ULTRA Cyclic Arbitrage Strategy
//!
//! High-performance implementation targeting sub-300ms pipeline latency.
//!
//! Architecture:
//! - Precomputed cycle templates (no DFS per block)
//! - Incremental dirty marking (evaluate only affected cycles)
//! - Parallel simulation with early termination
//! - Builder-first execution (submit as soon as profitable)
//! - Zero blocking in hot path (atomics only)
//!
//! Performance targets:
//! - Route discovery: <40ms
//! - Simulation: <120ms (parallel)
//! - Total pipeline: <300ms

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;
use async_trait::async_trait;
use anyhow::Result;
use tokio::task::JoinSet;
use alloy::primitives::{Address, U256, Bytes};
use tracing::{debug, info, warn};

use crate::types::{Opportunity, PendingTransaction, PoolState, ExecutionPlan};
use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::state::State;
use crate::state::pool::Pool;
use crate::pricing::oracle::UsdOracle;
use crate::pricing::gas::GasOracle;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::executor::flashloan_router::{WETH, USDC, USDT, DAI, WBTC};
use crate::executor::balancer_fee::{BalancerFlashFeeCache, BalancerFlashFeeSnapshot};

use super::traits::Strategy;
use super::pool_graph::PoolGraph;
use super::cycle_cache::{CycleTemplateCache, CycleTemplate};

/// Hub tokens for cycle search
// WBTC is intentionally not an anchor until this strategy has a trusted USD
// quote for it. It can still be an intermediate token in priced routes.
const HUB_TOKENS: [Address; 4] = [WETH, USDC, USDT, DAI];

fn token_usd_quote(token: Address, eth_price_usd: f64) -> Option<(u8, f64)> {
    if token == WETH {
        Some((18, eth_price_usd))
    } else if token == USDC || token == USDT {
        Some((6, 1.0))
    } else if token == DAI {
        Some((18, 1.0))
    } else {
        // Do not value unpriced assets as $1 or as ETH. They can still appear
        // inside a route, but cannot safely be the route's borrow denomination.
        None
    }
}

/// Convert a USD notional into the route's start-token units using the token's
/// known decimals and conservative price quote.
fn token_amount_for_usd(
    token: Address,
    eth_price_usd: f64,
    notional_usd: f64,
) -> Option<(U256, u8, f64)> {
    if !eth_price_usd.is_finite() || eth_price_usd <= 0.0 {
        return None;
    }
    if !notional_usd.is_finite() || notional_usd <= 0.0 {
        return None;
    }
    let (decimals, token_price_usd) = token_usd_quote(token, eth_price_usd)?;
    if !token_price_usd.is_finite() || token_price_usd <= 0.0 {
        return None;
    }

    let token_units = notional_usd / token_price_usd;
    let raw_amount = token_units * 10_f64.powi(decimals as i32);
    if !raw_amount.is_finite() || raw_amount <= 0.0 || raw_amount > u128::MAX as f64 {
        return None;
    }

    Some((U256::from(raw_amount as u128), decimals, token_price_usd))
}

/// Keep the original $300 probe available for tests and diagnostics.
fn quick_probe_amount(token: Address, eth_price_usd: f64) -> Option<(U256, u8, f64)> {
    token_amount_for_usd(token, eth_price_usd, 300.0)
}

fn estimate_cycle_profit_usd(pools: &[Pool], tokens: &[Address], eth_price_usd: f64) -> f64 {
    if pools.is_empty() || tokens.len() < pools.len() || !eth_price_usd.is_finite() {
        return 0.0;
    }

    // A single fixed-size probe misses real edges whose profitable size is
    // materially smaller or larger. Use a coarse logarithmic sweep over the
    // same $3..$3m range as the final input optimizer. This score only orders
    // candidates; the exact route simulator and net-profit gate decide whether
    // anything may be submitted.
    const PROBE_NOTIONALS_USD: [f64; 13] = [
        3.0, 10.0, 30.0, 100.0, 300.0, 1_000.0, 3_000.0, 10_000.0,
        30_000.0, 100_000.0, 300_000.0, 1_000_000.0, 3_000_000.0,
    ];
    let mut best_profit_usd: f64 = 0.0;

    for notional_usd in PROBE_NOTIONALS_USD {
        let Some((input, decimals, token_price_usd)) =
            token_amount_for_usd(tokens[0], eth_price_usd, notional_usd)
        else {
            return 0.0;
        };
        let mut current_amount = input;
        let mut valid = true;

        for (i, pool) in pools.iter().enumerate() {
            let token_in = tokens[i];
            let fee_bps = detect_dex_fee(pool).basis_points();

            match compute_pool_impact(pool, current_amount, token_in, fee_bps) {
                Some(impact) if impact.price_impact_pct <= 50.0 => {
                    current_amount = impact.amount_out;
                }
                _ => {
                    valid = false;
                    break;
                }
            }
        }

        if !valid || current_amount <= input {
            continue;
        }
        let Ok(profit_raw) = u128::try_from(current_amount.saturating_sub(input)) else {
            continue;
        };
        let profit_usd = (profit_raw as f64 / 10_f64.powi(decimals as i32)) * token_price_usd;
        if profit_usd.is_finite() {
            best_profit_usd = best_profit_usd.max(profit_usd);
        }
    }

    best_profit_usd
}

/// Maximum parallel simulations
const MAX_PARALLEL_SIMS: usize = 32;

/// Simulation timeout per route

/// Maximum routes to evaluate per event
const MAX_ROUTES_PER_EVENT: usize = 10;

/// Minimum net profit threshold (USD). Keep the fast simulator aligned with the
/// configured strategy floor, and do not spend route-search time on dust.
fn min_profit_usd() -> f64 {
    let strategy_floor = std::env::var("MIN_PROFIT_USD")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(50.0)
        .min(1_000_000.0);
    crate::pricing::profit::effective_min_net_profit_usd(strategy_floor)
}

/// Per-hop price-impact ceiling (percent) for cycle sizing.
///
/// `compute_pool_impact` is a single-step model: exact for V2 (constant product) at
/// any size, but it DIVERGES for V3/Curve once a swap crosses ticks / leaves the local
/// curve. `calculate_optimal_input` below MAXIMIZES profit under that model, so without
/// a ceiling it sizes the input straight into the high-impact regime where the model
/// most overstates output — producing "profitable" routes that then revert in REVM
/// (this was the empty_revert phantom flood: ~80 of 83 sims were CyclicUltra). Capping
/// per-hop impact keeps the optimizer in the regime where the model matches reality, so
/// what prices profitable actually executes. Env-tunable.
#[inline]
fn max_hop_impact_pct() -> f64 {
    // DEFAULT OFF (100% = no ceiling). An impact ceiling is a heuristic and could
    // drop a genuine opportunity; REVM and the final relay bundle simulation remain
    // authoritative execution checks. Keep this knob for measured load tuning.
    std::env::var("CYCLIC_MAX_HOP_IMPACT_PCT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100.0)
}

/// Ultra-fast pipeline timing
pub struct PipelineTimings {
    pub route_discovery_us: AtomicU64,
    pub simulation_us: AtomicU64,
    pub bundle_build_us: AtomicU64,
    pub total_us: AtomicU64,
    pub events_processed: AtomicU64,
}

impl Default for PipelineTimings {
    fn default() -> Self {
        Self {
            route_discovery_us: AtomicU64::new(0),
            simulation_us: AtomicU64::new(0),
            bundle_build_us: AtomicU64::new(0),
            total_us: AtomicU64::new(0),
            events_processed: AtomicU64::new(0),
        }
    }
}

impl PipelineTimings {
    pub fn record(&self, discovery: u64, sim: u64, bundle: u64, total: u64) {
        // Exponential moving average
        let alpha = 10; // weight = 1/10

        let old_disc = self.route_discovery_us.load(Ordering::Relaxed);
        let new_disc = if old_disc == 0 { discovery } else { (old_disc * (alpha - 1) + discovery) / alpha };
        self.route_discovery_us.store(new_disc, Ordering::Relaxed);

        let old_sim = self.simulation_us.load(Ordering::Relaxed);
        let new_sim = if old_sim == 0 { sim } else { (old_sim * (alpha - 1) + sim) / alpha };
        self.simulation_us.store(new_sim, Ordering::Relaxed);

        let old_bundle = self.bundle_build_us.load(Ordering::Relaxed);
        let new_bundle = if old_bundle == 0 { bundle } else { (old_bundle * (alpha - 1) + bundle) / alpha };
        self.bundle_build_us.store(new_bundle, Ordering::Relaxed);

        let old_total = self.total_us.load(Ordering::Relaxed);
        let new_total = if old_total == 0 { total } else { (old_total * (alpha - 1) + total) / alpha };
        self.total_us.store(new_total, Ordering::Relaxed);

        self.events_processed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn avg_discovery_ms(&self) -> f64 {
        self.route_discovery_us.load(Ordering::Relaxed) as f64 / 1000.0
    }

    pub fn avg_sim_ms(&self) -> f64 {
        self.simulation_us.load(Ordering::Relaxed) as f64 / 1000.0
    }

    pub fn avg_bundle_ms(&self) -> f64 {
        self.bundle_build_us.load(Ordering::Relaxed) as f64 / 1000.0
    }

    pub fn avg_total_ms(&self) -> f64 {
        self.total_us.load(Ordering::Relaxed) as f64 / 1000.0
    }
}

/// Route candidate after quick scoring
#[derive(Debug, Clone)]
struct RouteCandidate {
    template: Arc<CycleTemplate>,
    estimated_profit: f64,
    pools: Vec<Pool>,
    quick_score: u64,
}

/// Simulation result for a route
#[derive(Debug)]
struct SimResult {
    template_id: u64,
    optimal_input: U256,
    profit: U256,
    profit_eth_wei: U256,
    profit_usd: f64,
    gas_cost: u64,
    execution_plan: Option<ExecutionPlan>,
}

pub struct CyclicUltra {
    state: Arc<State>,
    graph: Arc<PoolGraph>,
    cycle_cache: Arc<CycleTemplateCache>,
    usd_oracle: Arc<UsdOracle>,
    gas_oracle: Option<Arc<GasOracle>>,
    contract_address: Address,
    min_profit_usd: f64,
    balancer_flash_fee: BalancerFlashFeeCache,
    graph_rebuild_in_flight: Arc<AtomicBool>,

    // Statistics (lock-free)
    pub timings: PipelineTimings,
    pub routes_evaluated: AtomicU64,
    pub routes_profitable: AtomicU64,
    pub opportunities_found: AtomicU64,
}

impl CyclicUltra {
    pub fn new(
        state: Arc<State>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        let graph = Arc::new(PoolGraph::new());
        let cycle_cache = Arc::new(CycleTemplateCache::new());

        // Build graph and cache from state
        graph.build_from_state_with_eth_price(&state, usd_oracle.get_eth_price_usd());
        cycle_cache.build_from_graph(&graph, &HUB_TOKENS);

        Self {
            state,
            graph,
            cycle_cache,
            usd_oracle,
            gas_oracle: None,
            contract_address,
            min_profit_usd: min_profit_usd(),
            balancer_flash_fee: BalancerFlashFeeCache::default(),
            graph_rebuild_in_flight: Arc::new(AtomicBool::new(false)),
            timings: PipelineTimings::default(),
            routes_evaluated: AtomicU64::new(0),
            routes_profitable: AtomicU64::new(0),
            opportunities_found: AtomicU64::new(0),
        }
    }

    pub fn with_gas_oracle(mut self, gas_oracle: Arc<GasOracle>) -> Self {
        self.gas_oracle = Some(gas_oracle);
        self
    }

    pub fn with_balancer_fee_cache(mut self, cache: BalancerFlashFeeCache) -> Self {
        self.balancer_flash_fee = cache;
        self
    }

    fn valid_balancer_fee(snapshot: Option<BalancerFlashFeeSnapshot>, block: u64) -> Option<U256> {
        let snapshot = snapshot?;
        let max_fee = U256::from(10_000_000_000_000_000u128); // 1% at 1e18 scale
        (snapshot.block_number <= block
            && block.saturating_sub(snapshot.block_number) <= 2
            && snapshot.observed_at.elapsed() <= std::time::Duration::from_secs(18)
            && snapshot.fee_percentage <= max_fee)
            .then_some(snapshot.fee_percentage)
    }

    fn schedule_graph_rebuild(&self) {
        if self
            .graph_rebuild_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let graph = self.graph.clone();
        let cache = self.cycle_cache.clone();
        let state = self.state.clone();
        let usd_oracle = self.usd_oracle.clone();
        let in_flight = self.graph_rebuild_in_flight.clone();
        tokio::spawn(async move {
            let eth_price_usd = usd_oracle.get_eth_price_usd();
            if let Err(error) = tokio::task::spawn_blocking(move || {
                graph.build_from_state_with_eth_price(&state, eth_price_usd);
                cache.build_from_graph(&graph, &HUB_TOKENS);
            })
            .await
            {
                warn!("[CYCLE-CACHE] asynchronous graph rebuild failed: {}", error);
            }
            in_flight.store(false, Ordering::Release);
        });
    }

    /// PHASE 4: Quick route ranking using lightweight heuristics
    fn rank_routes(&self, templates: &[Arc<CycleTemplate>]) -> Vec<RouteCandidate> {
        let mut candidates = Vec::with_capacity(templates.len());
        let mut missing_pool_routes = 0usize;
        let mut stale_routes = 0usize;
        let mut excluded_routes = 0usize;
        let mut unpriced_anchor_routes = 0usize;

        // Never use cache entries that have not been hydrated. For pools with a
        // nonzero observed block, allow an idle pool's unchanged state to remain
        // searchable for a bounded horizon; active pools are refreshed by their
        // Swap/Sync logs. The final exact-state REVM gate rejects missed updates.
        let cur_blk = self.state.latest_block.load(Ordering::Relaxed);
        let configured_max_pool_age = std::env::var("CYCLIC_ULTRA_MAX_POOL_AGE_BLOCKS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok());

        for template in templates {
            // Fetch pools for this template
            let pools: Vec<Pool> = template.pools.iter()
                .filter_map(|addr| self.state.get_pool(addr))
                .collect();

            // Skip if we couldn't find all pools
            if pools.len() != template.pools.len() {
                missing_pool_routes += 1;
                continue;
            }

            // FRESHNESS GATE: drop cycles built on stale reserves (the phantom source).
            if pools.iter().any(|p| {
                let max_pool_age = configured_max_pool_age.unwrap_or_else(|| match &p.variant {
                    crate::state::pool::PoolVariant::UniswapV3(_)
                    | crate::state::pool::PoolVariant::UniswapV4(_) => 50,
                    _ => 10,
                });
                p.last_updated_block == 0
                    || cur_blk.checked_sub(p.last_updated_block)
                        .map(|age| age > max_pool_age)
                        .unwrap_or(true)
            }) {
                stale_routes += 1;
                continue;
            }

            // Skip only explicitly reviewed retired/non-tradable tokens. A failed
            // route does not identify the faulty token and must not poison global search.
            let excluded = crate::strategies::flash_loan_arb::route_excluded_tokens_global();
            if template.tokens.iter().any(|t| excluded.contains_key(t)) {
                excluded_routes += 1;
                continue;
            }

            // A multi-size reserve-ratio estimate ranks routes only. Do not
            // compare it with the net-profit floor here: the detailed optimizer
            // may find a profitable size that the coarse probes did not hit.
            let eth_price_usd = self.usd_oracle.get_eth_price_usd();
            if token_usd_quote(template.tokens[0], eth_price_usd).is_none() {
                unpriced_anchor_routes += 1;
                continue;
            }
            let estimated_profit = self.quick_profit_estimate(&pools, &template.tokens);

            candidates.push(RouteCandidate {
                template: template.clone(),
                estimated_profit,
                pools,
                quick_score: template.quick_score(),
            });
        }

        // Sort by estimated profit (descending)
        candidates.sort_by(|a, b| {
            b.estimated_profit.partial_cmp(&a.estimated_profit)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        if candidates.is_empty() {
            debug!(
                "[CYCLIC-PRUNE] input={} missing_pools={} stale_state={} excluded_tokens={} unpriced_anchor={}",
                templates.len(),
                missing_pool_routes,
                stale_routes,
                excluded_routes,
                unpriced_anchor_routes,
            );
        }

        candidates
    }

    /// PHASE 6: Fast profit estimation in the start token's USD denomination.
    fn quick_profit_estimate(&self, pools: &[Pool], tokens: &[Address]) -> f64 {
        estimate_cycle_profit_usd(pools, tokens, self.usd_oracle.get_eth_price_usd())
    }

    /// PHASE 5: Parallel simulation with timeout
    async fn simulate_routes_parallel(
        &self,
        candidates: Vec<RouteCandidate>,
        block: u64,
    ) -> Vec<SimResult> {
        let mut join_set = JoinSet::new();

        for candidate in candidates {
            let state = self.state.clone();
            let usd_oracle = self.usd_oracle.clone();
            let gas_oracle = self.gas_oracle.clone();
            let contract_address = self.contract_address;
            let fee_cache = self.balancer_flash_fee.clone();

            join_set.spawn_blocking(move || {
                Self::simulate_single_route(
                    state,
                    usd_oracle,
                    gas_oracle,
                    contract_address,
                    candidate,
                    block,
                    fee_cache,
                )
            });
        }

        let mut results = Vec::new();

        // PHASE 7: Builder-first - collect results as they complete
        while let Some(result) = join_set.join_next().await {
            if let Ok(Some(sim_result)) = result {
                results.push(sim_result);
            }
        }

        results
    }

    /// Simulate a single route (runs in parallel)
    fn simulate_single_route(
        _state: Arc<State>,
        usd_oracle: Arc<UsdOracle>,
        gas_oracle: Option<Arc<GasOracle>>,
        contract_address: Address,
        candidate: RouteCandidate,
        block: u64,
        fee_cache: BalancerFlashFeeCache,
    ) -> Option<SimResult> {
        let pools = &candidate.pools;
        let tokens = &candidate.template.tokens;
        let start_token = tokens[0];

        let eth_price = usd_oracle.get_eth_price_usd();
        if !eth_price.is_finite() || eth_price <= 0.0 { return None; }

        // Optimize in a common USD notional range for WETH and stable anchors.
        let (optimal_input, gross_profit) =
            Self::calculate_optimal_input_global(pools, tokens, eth_price);

        if optimal_input.is_zero() || gross_profit.is_zero() {
            return None;
        }

        let fee_percentage = Self::valid_balancer_fee(fee_cache.snapshot_for_block(block), block)?;
        let fee_raw = BalancerFlashFeeCache::fee_amount(optimal_input, fee_percentage);
        let profit = gross_profit.saturating_sub(fee_raw);
        if profit.is_zero() { return None; }

        // Calculate profit in USD
        let (decimals, token_price_usd) = token_usd_quote(start_token, eth_price)?;
        let profit_usd = (profit.to::<u128>() as f64 / 10_f64.powi(decimals as i32)) * token_price_usd;
        if !profit_usd.is_finite() || profit_usd <= 0.0 { return None; }
        let profit_eth_wei = U256::from((profit_usd / eth_price * 1e18) as u128);

        // Calculate gas cost
        let gas_units = 150_000u64 + (pools.len() as u64 * 50_000);
        let gas_price_wei = gas_oracle
            .as_ref()
            .map(|oracle| {
                let (base_fee, priority_fee) = oracle.get_fees();
                base_fee
                    .saturating_add(base_fee / 8)
                    .saturating_add(1)
                    .saturating_add(priority_fee)
            })
            .unwrap_or(500_000_000u128);
        let gas_cost_eth = gas_units as f64 * gas_price_wei as f64 / 1e18;
        let gas_cost_usd = gas_cost_eth * eth_price;

        let net_profit_usd = profit_usd - gas_cost_usd;

        if net_profit_usd < min_profit_usd() {
            return None;
        }

        // Build execution plan (real calldata). If encoding fails, skip — an
        // unencodable cycle is not submittable.
        let execution_plan = Self::build_execution_plan(
            pools,
            tokens,
            optimal_input,
            profit_eth_wei,
            contract_address,
        )?;

        Some(SimResult {
            template_id: candidate.template.id,
            optimal_input,
            profit,
            profit_eth_wei,
            profit_usd: net_profit_usd,
            gas_cost: gas_units,
            execution_plan: Some(execution_plan),
        })
    }

    /// Search the same economic size range for every priced anchor token. A
    /// coarse logarithmic sweep finds a profitable region before local golden
    /// refinement, avoiding a zero-profit plateau at the optimizer's starting
    /// points from hiding a larger profitable input.
    fn calculate_optimal_input_global(
        pools: &[Pool],
        tokens: &[Address],
        eth_price_usd: f64,
    ) -> (U256, U256) {
        const COARSE_SAMPLES: usize = 49;
        let Some((decimals, token_price_usd)) = token_usd_quote(tokens[0], eth_price_usd) else {
            return (U256::ZERO, U256::ZERO);
        };
        if !eth_price_usd.is_finite()
            || eth_price_usd <= 0.0
            || !token_price_usd.is_finite()
            || token_price_usd <= 0.0
        {
            return (U256::ZERO, U256::ZERO);
        }

        // Preserve the old 0.001..1000 WETH-equivalent search range while
        // scaling it into the start token's raw units. Stable anchors therefore
        // search up to the same USD notional instead of only 1000 tokens.
        let scale = 10_f64.powi(decimals as i32);
        let min_raw_f = (eth_price_usd * 0.001 / token_price_usd) * scale;
        let max_raw_f = (eth_price_usd * 1_000.0 / token_price_usd) * scale;
        if !min_raw_f.is_finite()
            || !max_raw_f.is_finite()
            || min_raw_f <= 0.0
            || max_raw_f <= min_raw_f
            || max_raw_f > u128::MAX as f64
        {
            return (U256::ZERO, U256::ZERO);
        }
        let min_raw = (min_raw_f as u128).max(1);
        let max_raw = (max_raw_f as u128).max(min_raw.saturating_add(1));
        let log_min = (min_raw as f64).ln();
        let log_max = (max_raw as f64).ln();
        let mut samples: Vec<(U256, U256)> = Vec::with_capacity(COARSE_SAMPLES);

        for index in 0..COARSE_SAMPLES {
            let fraction = index as f64 / (COARSE_SAMPLES - 1) as f64;
            let raw = (log_min + (log_max - log_min) * fraction).exp();
            if !raw.is_finite() || raw <= 0.0 || raw > u128::MAX as f64 {
                continue;
            }
            let input = U256::from((raw as u128).clamp(min_raw, max_raw));
            if samples.last().is_some_and(|(previous, _)| *previous == input) {
                continue;
            }
            samples.push((input, Self::simulate_cycle(pools, tokens, input)));
        }

        let Some((best_index, &(mut best_input, mut best_profit))) = samples
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.1.cmp(&b.1))
        else {
            return (U256::ZERO, U256::ZERO);
        };
        if best_profit.is_zero() || samples.len() < 2 {
            return (best_input, best_profit);
        }

        let mut a = samples[best_index.saturating_sub(1)].0;
        let mut b = samples[(best_index + 1).min(samples.len() - 1)].0;
        let unit = U256::from(10u128).pow(U256::from(decimals as u64));
        let min_span = (unit / U256::from(10_000u64)).max(U256::from(1u64));
        let frac = |lo: U256, hi: U256, numerator: u64| {
            lo + (hi - lo) * U256::from(numerator) / U256::from(1000u64)
        };
        let mut c = frac(a, b, 382);
        let mut d = frac(a, b, 618);
        let mut fc = Self::simulate_cycle(pools, tokens, c);
        let mut fd = Self::simulate_cycle(pools, tokens, d);

        for _ in 0..40 {
            if b <= a || (b - a) < min_span {
                break;
            }
            if fc > best_profit {
                best_input = c;
                best_profit = fc;
            }
            if fd > best_profit {
                best_input = d;
                best_profit = fd;
            }
            if fc >= fd {
                b = d;
                d = c;
                fd = fc;
                c = frac(a, b, 382);
                fc = Self::simulate_cycle(pools, tokens, c);
            } else {
                a = c;
                c = d;
                fc = fd;
                d = frac(a, b, 618);
                fd = Self::simulate_cycle(pools, tokens, d);
            }
        }
        if fc > best_profit {
            best_input = c;
            best_profit = fc;
        }
        if fd > best_profit {
            best_input = d;
            best_profit = fd;
        }
        (best_input, best_profit)
    }

    /// Simulate a cycle with given input
    fn simulate_cycle(pools: &[Pool], tokens: &[Address], input: U256) -> U256 {
        let mut current = input;
        let impact_ceiling = max_hop_impact_pct();

        for (i, pool) in pools.iter().enumerate() {
            let token_in = tokens[i];
            let fee_bps = detect_dex_fee(pool).basis_points();

            match compute_pool_impact(pool, current, token_in, fee_bps) {
                Some(impact) => {
                    // Reject sizes where the single-step model can't be trusted. The model
                    // is EXACT for V2 (constant product) and ACCURATE for CurveV2 (verified
                    // get_dy port) at any size, so those are NEVER filtered by impact — a
                    // blanket ceiling wrongly killed real V2/Curve arbs. The ceiling exists
                    // for V3 (and the Balancer-weighted 50/50 approximation): there the
                    // single-step price diverges once a swap crosses ticks / leaves the local
                    // curve, which is what generates the big oversizing phantoms (light sim
                    // says +$3k, real execution underdelivers → "transfer exceeds balance").
                    let exact_math = matches!(
                        pool.variant,
                        crate::state::pool::PoolVariant::UniswapV2(_)
                            | crate::state::pool::PoolVariant::CurveV2(_)
                    );
                    if !exact_math && impact.price_impact_pct > impact_ceiling {
                        return U256::ZERO;
                    }
                    current = impact.amount_out;
                }
                None => return U256::ZERO,
            }
        }

        current.saturating_sub(input)
    }

    /// Build execution plan for a cycle.
    ///
    /// Encodes REAL swap calldata via the shared `build_multihop_steps` encoder
    /// (same path FlashLoanArb uses: ArbHelper v2/v3 + V4). The previous version
    /// pushed empty payloads, so every cyclic opportunity reverted with
    /// `empty_revert` on-chain regardless of the computed profit.
    fn build_execution_plan(
        pools: &[Pool],
        tokens: &[Address],
        input: U256,
        expected_profit: U256,
        contract: Address,
    ) -> Option<ExecutionPlan> {
        if tokens.len() != pools.len() + 1 || tokens.first() != tokens.last() {
            return None;
        }

        // Per-hop min-out amounts with slippage, chained on the real expected output.
        let slippage_bps: u128 = std::env::var("FLASH_ARB_SLIPPAGE_BPS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|bps: &u128| *bps < 10_000)
            .unwrap_or(500);
        let mut amounts_with_slippage: Vec<u128> = Vec::with_capacity(pools.len());
        let mut expected_amounts: Vec<u128> = Vec::with_capacity(pools.len());
        let mut current = input;
        for (i, pool) in pools.iter().enumerate() {
            let token_in = tokens[i];
            let token_out = tokens[i + 1];
            if !((pool.token0 == token_in && pool.token1 == token_out)
                || (pool.token1 == token_in && pool.token0 == token_out))
            {
                return None;
            }
            let fee_bps = detect_dex_fee(pool).basis_points();
            let impact = compute_pool_impact(pool, current, token_in, fee_bps)?;
            let min_out = impact.amount_out * U256::from(10_000u128 - slippage_bps) / U256::from(10_000u128);
            if min_out.is_zero() {
                return None;
            }
            let Ok(expected_out_u128) = u128::try_from(impact.amount_out) else {
                return None;
            };
            let Ok(min_out_u128) = u128::try_from(min_out) else {
                return None;
            };
            expected_amounts.push(expected_out_u128);
            amounts_with_slippage.push(min_out_u128);
            current = impact.amount_out;
        }

        let token_path: Vec<Address> = tokens[..pools.len()].to_vec();
        let pool_refs: Vec<&Pool> = pools.iter().collect();
        let Some((targets, payloads, values)) = crate::executor::swap_encoder::build_non_v4_multihop_steps_with_amounts(
            &pool_refs,
            &token_path,
            &expected_amounts,
            &amounts_with_slippage,
            input,
            contract,
        ) else {
            return None;
        };

        Some(ExecutionPlan {
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            strategy_name: "CyclicUltra".to_string(),
            expected_profit,
            targets,
            payloads,
            values,
            flash_loan_amount: Some(input),
            flash_loan_token: Some(tokens[0]),
            token_path,
            // This strategy subtracts gas but not a lender premium; bind it to
            // the zero-fee Balancer path rather than auto-selecting Aave.
            flash_loan_provider: Some("Balancer".to_string()),
        })
    }

    /// Handle NewBlock event
    async fn process_new_block(&self, block: u64) -> Result<Option<Opportunity>> {
        let start = Instant::now();

        // The constructor builds the graph + cycle templates ONCE, so pools discovered
        // AFTER startup (Curve V2, V4, competitor-harvested) never enter CyclicUltra's
        // cycle universe — only flash_loan_arb sees them (it reads the live global graph).
        // Periodically rebuild from live state, off the hot path, so CyclicUltra catches
        // up too. ~50ms every 50 blocks (~10 min), spawned so NewBlock isn't stalled.
        if block % 50 == 0 {
            self.schedule_graph_rebuild();
        }

        // Scan a rotating template window. The cache can rebuild every 50
        // blocks as new pools are discovered, so always taking the top-scored
        // dirty routes would restart at the same prefix and starve the rest.
        let dirty_cycles = self.cycle_cache.get_dirty_cycles_window(100);

        let route_discovery_end = Instant::now();
        let discovery_us = route_discovery_end.duration_since(start).as_micros() as u64;

        if dirty_cycles.is_empty() {
            return Ok(None);
        }

        // PHASE 4: Rank routes
        let mut candidates = self.rank_routes(&dirty_cycles);
        info!("[AUDIT-GEN] Candidates generated: {}", candidates.len());

        if candidates.is_empty() {
            for template in &dirty_cycles {
                template.clear_dirty(block);
            }
            return Ok(None);
        }

        // The block-wide window can contain more viable routes than we can
        // simulate in one slot. Keep unselected viable templates dirty so the
        // rotating scan can reach them later instead of silently discarding them.
        let ranked_template_ids: HashSet<u64> =
            candidates.iter().map(|candidate| candidate.template.id).collect();
        candidates.truncate(MAX_ROUTES_PER_EVENT);
        let selected_template_ids: HashSet<u64> =
            candidates.iter().map(|candidate| candidate.template.id).collect();
        self.routes_evaluated
            .fetch_add(candidates.len() as u64, Ordering::Relaxed);

        // PHASE 5: Parallel simulation
        let sim_start = Instant::now();
        let results = self.simulate_routes_parallel(candidates, block).await;
        let sim_us = sim_start.elapsed().as_micros() as u64;
        let simulated_count = results.len();
        let best = results.into_iter()
            .max_by(|a, b| a.profit_usd.partial_cmp(&b.profit_usd).unwrap_or(std::cmp::Ordering::Equal));

        // A dirty template represents state that changed and needs one evaluation.
        // Clear every evaluated template so stale/unprofitable routes do not consume
        // the same route-search budget on every later event. Keep the success score
        // on the actual winning template, not whichever template happens to sort first.
        for template in &dirty_cycles {
            if best.as_ref().is_some_and(|result| result.template_id == template.id) {
                template.record_success();
            }
            if !ranked_template_ids.contains(&template.id)
                || selected_template_ids.contains(&template.id)
            {
                template.clear_dirty(block);
            }
        }
        info!("[MATH-SIM] Candidates passed pool-impact scoring: {}", simulated_count);

        let bundle_start = Instant::now();

        let opportunity = if let Some(result) = best {
            self.routes_profitable.fetch_add(1, Ordering::Relaxed);
            self.opportunities_found.fetch_add(1, Ordering::Relaxed);

            info!(
                "[CYCLIC_ULTRA] FOUND: profit=${:.2} input={} gas={}",
                result.profit_usd,
                result.optimal_input,
                result.gas_cost
            );

            Some(Opportunity {
                strategy: crate::types::StrategyType::CyclicArbitrage,
                expected_profit: result.profit_eth_wei,
                gas_cost: U256::from(result.gas_cost),
                gas_cost_unit: crate::types::GasCostUnit::GasUnits,
                transactions: vec![],
                target_block: block + 1,
                execution_plan: result.execution_plan,
                mev_success_probability: None,
                jit_bundle_data: None,
                sandwich_bundle_data: None,
            })
        } else {
            None
        };

        let bundle_us = bundle_start.elapsed().as_micros() as u64;
        let total_us = start.elapsed().as_micros() as u64;

        // Record timings
        self.timings.record(discovery_us, sim_us, bundle_us, total_us);

        // Log periodically
        let events = self.timings.events_processed.load(Ordering::Relaxed);
        if events % 50 == 0 {
            info!(
                "[CYCLIC_ULTRA] Timing avg: discovery={:.1}ms sim={:.1}ms total={:.1}ms | routes={} profitable={}",
                self.timings.avg_discovery_ms(),
                self.timings.avg_sim_ms(),
                self.timings.avg_total_ms(),
                self.routes_evaluated.load(Ordering::Relaxed),
                self.routes_profitable.load(Ordering::Relaxed)
            );
        }

        Ok(opportunity)
    }

    /// Handle PoolUpdate event (PHASE 3)
    async fn process_pool_update(&self, pool_address: Address, block: u64) -> Result<Option<Opportunity>> {
        let start = Instant::now();

        // A newly discovered, executable pool is not represented by the cached
        // cycle templates. Rebuild off the evaluation task so the pool joins the
        // searchable graph immediately instead of waiting for the 50-block sweep.
        if let Some(pool) = self.state.get_pool(&pool_address) {
            if !self.graph.has_pool(&pool_address) && PoolGraph::can_route_pool(&pool) {
                self.schedule_graph_rebuild();
                return Ok(None);
            }
        }

        // Incremental update: mark only affected cycles
        let liquidity_delta = self.state.get_pool(&pool_address).and_then(|pool| {
            self.graph.update_pool(
                &pool,
                block,
                self.usd_oracle.get_eth_price_usd(),
            )
        });
        self.cycle_cache
            .mark_pool_dirty(pool_address, liquidity_delta);

        // Get dirty cycles for this pool
        let dirty_cycles = self.cycle_cache.get_dirty_cycles(MAX_ROUTES_PER_EVENT);

        let discovery_us = start.elapsed().as_micros() as u64;

        if dirty_cycles.is_empty() {
            return Ok(None);
        }

        // Rank and simulate
        let candidates = self.rank_routes(&dirty_cycles);

        if candidates.is_empty() {
            for template in &dirty_cycles {
                template.clear_dirty(block);
            }
            return Ok(None);
        }

        let sim_start = Instant::now();
        let results = self.simulate_routes_parallel(candidates, block).await;
        let sim_us = sim_start.elapsed().as_micros() as u64;

        // Find best
        let best = results.into_iter()
            .max_by(|a, b| a.profit_usd.partial_cmp(&b.profit_usd).unwrap_or(std::cmp::Ordering::Equal));
        for template in &dirty_cycles {
            if best.as_ref().is_some_and(|result| result.template_id == template.id) {
                template.record_success();
            }
            template.clear_dirty(block);
        }

        let bundle_start = Instant::now();

        let opportunity = if let Some(result) = best {
            self.routes_profitable.fetch_add(1, Ordering::Relaxed);

            Some(Opportunity {
                strategy: crate::types::StrategyType::CyclicArbitrage,
                expected_profit: result.profit_eth_wei,
                gas_cost: U256::from(result.gas_cost),
                gas_cost_unit: crate::types::GasCostUnit::GasUnits,
                transactions: vec![],
                target_block: block + 1,
                execution_plan: result.execution_plan,
                mev_success_probability: None,
                jit_bundle_data: None,
            sandwich_bundle_data: None,
            })
        } else {
            None
        };

        let bundle_us = bundle_start.elapsed().as_micros() as u64;
        let total_us = start.elapsed().as_micros() as u64;

        self.timings.record(discovery_us, sim_us, bundle_us, total_us);

        Ok(opportunity)
    }
}

#[async_trait]
impl Strategy for CyclicUltra {
    fn name(&self) -> &str {
        "Cyclic Ultra (Sub-300ms)"
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::NewBlock(header) => {
                self.process_new_block(header.number).await
            }
            CollectorEvent::PoolUpdate(update) => {
                let pool_address = update
                    .pool_id
                    .and_then(|pool_id| self.state.get_pool_by_id(&pool_id))
                    .map(|pool| pool.address)
                    .unwrap_or(update.address);
                self.process_pool_update(pool_address, update.block_number).await
            }
            CollectorEvent::PendingTx(_) => Ok(None),
            CollectorEvent::MevShareHint(_) => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    fn min_profit(&self) -> f64 {
        self.min_profit_usd
    }

    fn priority(&self) -> u8 {
        10 // High priority
    }

    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::NewBlock, SignalCategory::PoolUpdate]
    }

    async fn estimate_gas_cost(&self, opportunity: &Opportunity) -> Result<u64> {
        // Estimate gas based on number of swaps in the execution plan
        let swap_count = opportunity.execution_plan
            .as_ref()
            .map(|plan| plan.targets.len())
            .unwrap_or(3);
        // Base gas: 21000 + ~80k per swap + flash loan overhead
        let gas = 21_000u64 + (swap_count as u64 * 80_000) + 50_000;
        Ok(gas)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::pool::UniswapV2Pool;

    fn stable_pair_pool(address: Address, weth_reserve: u128, usdc_reserve: u128) -> Pool {
        Pool {
            address,
            token0: WETH,
            token1: USDC,
            last_updated_block: 100,
            variant: crate::state::pool::PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: weth_reserve,
                reserve1: usdc_reserve,
                fee: 30,
            }),
        }
    }

    #[test]
    fn quick_probe_uses_start_token_decimals_and_comparable_usd_size() {
        let eth_price_usd = 3_000.0;
        let (weth_amount, weth_decimals, weth_price) =
            quick_probe_amount(WETH, eth_price_usd).unwrap();
        let (usdc_amount, usdc_decimals, usdc_price) =
            quick_probe_amount(USDC, eth_price_usd).unwrap();
        let (dai_amount, dai_decimals, dai_price) =
            quick_probe_amount(DAI, eth_price_usd).unwrap();

        assert_eq!(weth_amount, U256::from(100_000_000_000_000_000u128));
        assert_eq!(usdc_amount, U256::from(300_000_000u64));
        assert_eq!(dai_amount, U256::from(300_000_000_000_000_000_000u128));

        for (amount, decimals, price) in [
            (weth_amount, weth_decimals, weth_price),
            (usdc_amount, usdc_decimals, usdc_price),
            (dai_amount, dai_decimals, dai_price),
        ] {
            let raw: u128 = amount.try_into().unwrap();
            let usd = raw as f64 / 10_f64.powi(decimals as i32) * price;
            assert!((usd - 300.0).abs() < 0.0001);
        }

        // WBTC has no trusted USD quote in this strategy, so it must not be
        // estimated as though its raw amount were denominated in ETH or USD.
        assert!(quick_probe_amount(WBTC, eth_price_usd).is_none());
    }

    #[test]
    fn quick_score_finds_same_stable_pair_arb_from_weth_and_usdc_anchors() {
        let lower_price = stable_pair_pool(
            Address::repeat_byte(0x11),
            10_000_000_000_000_000_000,
            30_000_000_000,
        );
        let higher_price = stable_pair_pool(
            Address::repeat_byte(0x12),
            10_000_000_000_000_000_000,
            34_000_000_000,
        );

        let weth_score = estimate_cycle_profit_usd(
            &[higher_price.clone(), lower_price.clone()],
            &[WETH, USDC, WETH],
            3_000.0,
        );
        let usdc_score = estimate_cycle_profit_usd(
            &[lower_price, higher_price],
            &[USDC, WETH, USDC],
            3_000.0,
        );

        assert!(weth_score > 25.0, "WETH route scored only ${weth_score:.2}");
        assert!(usdc_score > 25.0, "USDC route scored only ${usdc_score:.2}");
        assert!((weth_score - usdc_score).abs() < 0.5);
    }
}
