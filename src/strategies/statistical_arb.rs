//! Statistical Arbitrage Strategy — Mean-reversion on DEX pool prices.
//!
//! Maintains EWMA (Exponentially Weighted Moving Average) of token prices
//! across pools. When a pool price deviates beyond a threshold from EWMA,
//! signals a mean-reversion opportunity: buy cheap on deviated pool,
//! sell at EWMA-price on another pool.

use alloy::primitives::{Address, U256};
use async_trait::async_trait;
use anyhow::Result;
use dashmap::DashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tracing::{debug, info};

use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::executor::swap_encoder::build_multihop_steps;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::pricing::gas::GasOracle;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::oracle::UsdOracle;
use crate::state::pool::Pool;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, Opportunity, PendingTransaction, PoolState, StrategyType};

const WETH: &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";

/// EWMA decay factor (alpha). Higher = more weight on recent observations.
const EWMA_ALPHA: f64 = 0.15;
/// Minimum deviation from EWMA to trigger (basis points)
const MIN_DEVIATION_BPS: f64 = 25.0;
/// Maximum deviation (beyond this = likely stale data)
const MAX_DEVIATION_BPS: f64 = 500.0;
/// Minimum observations before EWMA is valid
const MIN_OBSERVATIONS: u32 = 10;
/// Gas estimate for stat arb execution
const GAS_ESTIMATE: u64 = 300_000;

/// EWMA state for a token pair
#[derive(Debug, Clone)]
struct EwmaState {
    ewma_price: f64,
    variance: f64,       // EWMA of squared deviations (for Z-score)
    observations: u32,
    last_update: u64,    // block number
}

impl EwmaState {
    fn new(initial_price: f64, block: u64) -> Self {
        Self {
            ewma_price: initial_price,
            variance: 0.0,
            observations: 1,
            last_update: block,
        }
    }

    fn update(&mut self, price: f64, block: u64) {
        let deviation = price - self.ewma_price;
        self.ewma_price = EWMA_ALPHA * price + (1.0 - EWMA_ALPHA) * self.ewma_price;
        self.variance = EWMA_ALPHA * deviation * deviation + (1.0 - EWMA_ALPHA) * self.variance;
        self.observations += 1;
        self.last_update = block;
    }

    fn z_score(&self, price: f64) -> f64 {
        let std_dev = self.variance.sqrt();
        if std_dev < 1e-12 { return 0.0; }
        (price - self.ewma_price) / std_dev
    }

    fn deviation_bps(&self, price: f64) -> f64 {
        if self.ewma_price < 1e-12 { return 0.0; }
        ((price - self.ewma_price) / self.ewma_price).abs() * 10_000.0
    }

    fn is_valid(&self) -> bool {
        self.observations >= MIN_OBSERVATIONS
    }
}

/// Statistical Arbitrage Strategy
pub struct StatisticalArbStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    min_profit_usd: f64,
    /// EWMA price state per (token0, token1) sorted pair
    ewma_cache: Arc<DashMap<(Address, Address), EwmaState>>,
    /// Pool → last observed price
    pool_prices: Arc<DashMap<Address, f64>>,
    hub_tokens: Vec<Address>,
}

impl StatisticalArbStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        let hub_tokens: Vec<Address> = [
            WETH,
            "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48",
            "0xdAC17F958D2ee523a2206206994597C13D831ec7",
            "0x6B175474E89094C44Da98b954EedeAC495271d0F",
            "0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599",
        ].iter().filter_map(|s| s.parse().ok()).collect();

        info!("   StatisticalArb strategy initialized (min_profit: ${:.2}, alpha: {})", min_profit_usd, EWMA_ALPHA);

        Self {
            state,
            gas_oracle,
            usd_oracle,
            contract_address,
            min_profit_usd,
            ewma_cache: Arc::new(DashMap::new()),
            pool_prices: Arc::new(DashMap::new()),
            hub_tokens,
        }
    }

    /// Get canonical pair key (sorted by address)
    fn pair_key(t0: Address, t1: Address) -> (Address, Address) {
        if t0 < t1 { (t0, t1) } else { (t1, t0) }
    }

    /// Calculate pool price (token1/token0 in canonical order)
    fn get_pool_price(pool: &Pool) -> Option<f64> {
        let (r0, r1) = pool.get_virtual_reserves();
        if r0 < 1000 || r1 < 1000 { return None; }
        let (cr0, cr1) = if pool.token0 < pool.token1 {
            (r0, r1)
        } else {
            (r1, r0)
        };
        Some(cr1 as f64 / cr0 as f64)
    }

    /// Find the cheapest pool for a pair (price below EWMA).
    /// Uses centralized pool_graph for O(k) lookup instead of O(n) full DashMap scan.
    fn find_deviated_pool(
        &self,
        pair: (Address, Address),
        _ewma: &EwmaState,
    ) -> Option<(Address, f64, Address, f64)> {
        // Phase 2: Use shared pool_graph for O(k) pair lookup
        let candidate_pools = {
            let graph = self.state.pool_graph.read();
            graph.pools_for_pair(&pair.0, &pair.1)
        };

        let mut cheapest_addr = Address::ZERO;
        let mut cheapest_price = f64::MAX;
        let mut expensive_addr = Address::ZERO;
        let mut expensive_price = f64::MIN;

        for pool_addr in candidate_pools {
            let p = match self.state.pools.get(&pool_addr) {
                Some(p) => p,
                None => continue,
            };

            let price = match Self::get_pool_price(&p) {
                Some(p) => p,
                None => continue,
            };

            if price < cheapest_price {
                cheapest_price = price;
                cheapest_addr = pool_addr;
            }
            if price > expensive_price {
                expensive_price = price;
                expensive_addr = pool_addr;
            }
        }

        if cheapest_addr == Address::ZERO || expensive_addr == Address::ZERO { return None; }
        if cheapest_addr == expensive_addr { return None; }

        // Only profitable if there's a significant spread
        let spread_bps = (expensive_price - cheapest_price) / cheapest_price * 10_000.0;
        if spread_bps < MIN_DEVIATION_BPS { return None; }

        Some((cheapest_addr, cheapest_price, expensive_addr, expensive_price))
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[async_trait]
impl Strategy for StatisticalArbStrategy {
    fn name(&self) -> &str { "StatisticalArb" }
    fn priority(&self) -> u8 { 5 }
    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PoolUpdate]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PoolUpdate(update) => {
                info!("STAT-ARB: process_event(PoolUpdate) pool={:?}", update.address);
                let pool = match self.state.pools.get(&update.address) {
                    Some(p) => p.clone(),
                    None => return Ok(None),
                };

                // Must contain a hub token
                let has_hub = self.hub_tokens.contains(&pool.token0)
                    || self.hub_tokens.contains(&pool.token1);
                if !has_hub { return Ok(None); }

                let price = match Self::get_pool_price(&pool) {
                    Some(p) => p,
                    None => return Ok(None),
                };

                let pair = Self::pair_key(pool.token0, pool.token1);
                let block = self.state.latest_block.load(Ordering::Relaxed);

                // Update pool price cache
                self.pool_prices.insert(update.address, price);

                // Update or initialize EWMA
                let deviation_bps;
                let z_score;
                {
                    let mut entry = self.ewma_cache.entry(pair).or_insert_with(|| {
                        EwmaState::new(price, block)
                    });
                    let ewma = entry.value_mut();
                    deviation_bps = ewma.deviation_bps(price);
                    z_score = ewma.z_score(price);
                    ewma.update(price, block);
                }

                // Check if EWMA has enough data
                let ewma_ref = match self.ewma_cache.get(&pair) {
                    Some(e) => e.clone(),
                    None => return Ok(None),
                };
                if !ewma_ref.is_valid() { return Ok(None); }

                // Check deviation threshold
                if deviation_bps < MIN_DEVIATION_BPS || deviation_bps > MAX_DEVIATION_BPS {
                    return Ok(None);
                }

                // Z-score filter: only act on meaningful deviations (>1.5 sigma)
                if z_score.abs() < 1.5 { return Ok(None); }

                debug!("STAT-ARB: deviation={:.1}bps z={:.2} price={:.8} ewma={:.8} pair=({:?},{:?})",
                    deviation_bps, z_score, price, ewma_ref.ewma_price, pair.0, pair.1);

                // Find the cheapest and most expensive pools for this pair
                let (buy_addr, _buy_price, sell_addr, _sell_price) =
                    match self.find_deviated_pool(pair, &ewma_ref) {
                        Some(r) => r,
                        None => return Ok(None),
                    };

                // Determine trade direction and route
                let weth: Address = WETH.parse().unwrap_or(Address::ZERO);
                let usdc: Address = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48".parse().unwrap_or(Address::ZERO);
                let buy_pool = match self.state.pools.get(&buy_addr) {
                    Some(p) => p.clone(),
                    None => return Ok(None),
                };
                let sell_pool = match self.state.pools.get(&sell_addr) {
                    Some(p) => p.clone(),
                    None => return Ok(None),
                };

                // Support both WETH and stablecoin base tokens
                let (base_token, decimals_factor) = if buy_pool.token0 == weth || buy_pool.token1 == weth {
                    (weth, 1e18)
                } else if buy_pool.token0 == usdc || buy_pool.token1 == usdc {
                    (usdc, 1e6)
                } else {
                    return Ok(None); // Skip unsupported base pairs
                };

                let (token_path, pool_order) = {
                    let other = if buy_pool.token0 == base_token { buy_pool.token1 } else { buy_pool.token0 };
                    // Verify sell pool also has base_token
                    if sell_pool.token0 != base_token && sell_pool.token1 != base_token {
                        return Ok(None);
                    }
                    (vec![base_token, other, base_token], vec![buy_pool.clone(), sell_pool.clone()])
                };

                // Dynamic flash amount: 2% of smaller pool's base reserve
                let buy_base_reserve = if pool_order[0].token0 == base_token {
                    pool_order[0].get_virtual_reserves().0
                } else {
                    pool_order[0].get_virtual_reserves().1
                };
                let sell_base_reserve = if pool_order[1].token0 == base_token {
                    pool_order[1].get_virtual_reserves().0
                } else {
                    pool_order[1].get_virtual_reserves().1
                };
                let max_trade = (buy_base_reserve.min(sell_base_reserve) as f64 * 0.02) as u128;
                let min_trade = (0.05 * decimals_factor) as u128; // 0.05 ETH or 0.05 USDC
                let flash_amount = U256::from(max_trade.max(min_trade).min((5.0 * decimals_factor) as u128));

                // Simulate
                let fee1 = detect_dex_fee(&pool_order[0]).basis_points();
                let step1 = match compute_pool_impact(&pool_order[0], flash_amount, base_token, fee1) {
                    Some(r) => r,
                    None => return Ok(None),
                };
                let fee2 = detect_dex_fee(&pool_order[1]).basis_points();
                let mid_token = token_path[1];
                let step2 = match compute_pool_impact(&pool_order[1], step1.amount_out, mid_token, fee2) {
                    Some(r) => r,
                    None => return Ok(None),
                };

                if step2.amount_out <= flash_amount { return Ok(None); }

                let profit_wei = step2.amount_out - flash_amount;
                let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_price = base_fee + prio;
                let gas_cost_eth = (GAS_ESTIMATE as u128 * gas_price) as f64 / 1e18;

                // Calculate profit in USD based on base token type
                let net_usd = if base_token == weth {
                    let profit_eth = profit_wei.to::<u128>() as f64 / 1e18;
                    (profit_eth - gas_cost_eth) * eth_price
                } else {
                    // Stablecoin base: profit is ~USD directly
                    let profit_stable = profit_wei.to::<u128>() as f64 / decimals_factor;
                    profit_stable - (gas_cost_eth * eth_price)
                };

                if net_usd < self.min_profit_usd { return Ok(None); }
                if net_usd > 50_000.0 { return Ok(None); } // Sanity

                info!("STAT-ARB-HIT: z={:.2} dev={:.0}bps profit=${:.2} buy={:?} sell={:?}",
                    z_score, deviation_bps, net_usd, buy_addr, sell_addr);

                let pool_refs: Vec<&Pool> = pool_order.iter().collect();
                let amts = vec![
                    step1.amount_out.to::<u128>().saturating_mul(99) / 100,
                    step2.amount_out.to::<u128>().saturating_mul(99) / 100,
                ];
                let (targets, payloads, values) = build_multihop_steps(
                    &pool_refs, &token_path, &amts, flash_amount, self.contract_address,
                );

                // Dynamic success probability: higher z-score = stronger signal
                let gas_gwei = gas_price as f64 / 1e9;
                let z_abs = z_score.abs().min(5.0);
                let base_prob = 0.25 + 0.06 * z_abs; // 0.31 - 0.55 range
                let competition_factor = if gas_gwei > 100.0 { 0.4 }
                    else if gas_gwei > 50.0 { 0.6 }
                    else if gas_gwei > 20.0 { 0.8 }
                    else { 1.0 };
                let success_prob = (base_prob * competition_factor).clamp(0.05, 0.65);

                let profit_eth_for_plan = if base_token == weth {
                    profit_wei.to::<u128>() as f64 / 1e18 - gas_cost_eth
                } else {
                    net_usd / eth_price
                };

                Ok(Some(Opportunity {
                    strategy: StrategyType::StatisticalArb,
                    expected_profit: U256::from((profit_eth_for_plan.max(0.0) * 1e18) as u128),
                    gas_cost: U256::from(GAS_ESTIMATE as u128 * gas_price),
                    transactions: vec![],
                    target_block: block + 1,
                    execution_plan: Some(ExecutionPlan {
                        created_at: current_timestamp(),
                        strategy_name: format!("StatArb_z{:.1}", z_score),
                        expected_profit: U256::from((profit_eth_for_plan.max(0.0) * 1e18) as u128),
                        targets,
                        payloads,
                        values,
                        flash_loan_amount: Some(flash_amount),
                        flash_loan_token: Some(base_token),
            flash_loan_provider: None,
                    }),
                    mev_success_probability: Some(success_prob),
                    jit_bundle_data: None,
            sandwich_bundle_data: None,
                }))
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(None) // Statistical arb is pool-price driven
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None) // EWMA updates happen in process_event
    }

    async fn estimate_gas_cost(&self, _: &Opportunity) -> Result<u64> {
        Ok(GAS_ESTIMATE)
    }
}
