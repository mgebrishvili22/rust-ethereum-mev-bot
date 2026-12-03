//! Long-Tail Arbitrage Strategy — Exploits price dislocations in low-liquidity pools.
//!
//! Monitors pools with thin liquidity where trades create outsized price impacts.
//! When a low-liquidity pool's price deviates significantly from the same pair's
//! price on a high-liquidity pool, executes a cross-pool arbitrage.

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

/// Maximum liquidity (in USD) for a pool to be "low liquidity"
const LOW_LIQ_THRESHOLD_USD: f64 = 100_000.0;
/// Minimum price deviation to trigger (basis points)
const MIN_DEVIATION_BPS: f64 = 50.0;
/// Maximum deviation (stale/fake data)
const MAX_DEVIATION_BPS: f64 = 2000.0;
/// Gas estimate
const GAS_ESTIMATE: u64 = 320_000;
/// Maximum trade as fraction of pool liquidity
const MAX_TRADE_FRACTION: f64 = 0.03; // 3% of pool liquidity

/// Long-Tail Arbitrage Strategy
pub struct LongTailStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    min_profit_usd: f64,
    /// Cache: (token0, token1) → (reference pool address, block_when_cached)
    reference_pools: Arc<DashMap<(Address, Address), (Address, u64)>>,
    hub_tokens: Vec<Address>,
}

/// Reference pool cache TTL in blocks (~10 minutes)
const CACHE_TTL_BLOCKS: u64 = 50;

impl LongTailStrategy {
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

        info!("   LongTail strategy initialized (min_profit: ${:.2})", min_profit_usd);

        Self {
            state,
            gas_oracle,
            usd_oracle,
            contract_address,
            min_profit_usd,
            reference_pools: Arc::new(DashMap::new()),
            hub_tokens,
        }
    }

    /// Get canonical pair key
    fn pair_key(t0: Address, t1: Address) -> (Address, Address) {
        if t0 < t1 { (t0, t1) } else { (t1, t0) }
    }

    /// Estimate pool liquidity in USD
    fn estimate_liquidity_usd(&self, pool: &Pool, eth_price: f64) -> f64 {
        let weth: Address = WETH.parse().unwrap_or(Address::ZERO);
        let (r0, r1) = pool.get_virtual_reserves();

        if pool.token0 == weth {
            r0 as f64 / 1e18 * eth_price * 2.0
        } else if pool.token1 == weth {
            r1 as f64 / 1e18 * eth_price * 2.0
        } else {
            // For non-WETH pools, use reserve magnitude heuristic
            let usdc: Address = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48".parse().unwrap_or(Address::ZERO);
            let usdt: Address = "0xdAC17F958D2ee523a2206206994597C13D831ec7".parse().unwrap_or(Address::ZERO);
            if pool.token0 == usdc || pool.token0 == usdt {
                r0 as f64 / 1e6 * 2.0
            } else if pool.token1 == usdc || pool.token1 == usdt {
                r1 as f64 / 1e6 * 2.0
            } else {
                0.0 // Unknown
            }
        }
    }

    /// Find or update the reference (highest liquidity) pool for a pair
    fn get_reference_pool(&self, pair: (Address, Address), eth_price: f64) -> Option<(Address, f64)> {
        let current_block = self.state.latest_block.load(Ordering::Relaxed);

        // Check cache first (with TTL)
        if let Some(cached) = self.reference_pools.get(&pair) {
            let (addr, cached_block) = *cached.value();
            // Invalidate if older than CACHE_TTL_BLOCKS
            if current_block.saturating_sub(cached_block) < CACHE_TTL_BLOCKS {
                if let Some(pool) = self.state.pools.get(&addr) {
                    let (r0, r1) = pool.get_virtual_reserves();
                    if r0 > 1000 && r1 > 1000 {
                        let price = if pool.token0 < pool.token1 {
                            r1 as f64 / r0 as f64
                        } else {
                            r0 as f64 / r1 as f64
                        };
                        return Some((addr, price));
                    }
                }
            }
        }

        // Rebuild: find highest liquidity pool for this pair
        // Phase 2: Use shared pool_graph for O(k) lookup instead of O(n) DashMap scan
        let candidate_pools = {
            let graph = self.state.pool_graph.read();
            graph.pools_for_pair(&pair.0, &pair.1)
        };

        let mut best_addr = Address::ZERO;
        let mut best_liq = 0.0f64;
        let mut best_price = 0.0f64;

        for pool_addr in candidate_pools {
            let p = match self.state.pools.get(&pool_addr) {
                Some(p) => p,
                None => continue,
            };

            let (r0, r1) = p.get_virtual_reserves();
            if r0 < 1000 || r1 < 1000 { continue; }

            let liq = self.estimate_liquidity_usd(&p, eth_price);
            if liq > best_liq {
                best_liq = liq;
                best_addr = pool_addr;
                best_price = if p.token0 < p.token1 {
                    r1 as f64 / r0 as f64
                } else {
                    r0 as f64 / r1 as f64
                };
            }
        }

        if best_addr == Address::ZERO { return None; }

        self.reference_pools.insert(pair, (best_addr, current_block));
        Some((best_addr, best_price))
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[async_trait]
impl Strategy for LongTailStrategy {
    fn name(&self) -> &str { "LongTailArb" }
    fn priority(&self) -> u8 { 4 }
    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PoolUpdate]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PoolUpdate(update) => {
                info!("LONGTAIL: process_event(PoolUpdate) pool={:?}", update.address);
                let pool = match self.state.pools.get(&update.address) {
                    Some(p) => p.clone(),
                    None => return Ok(None),
                };

                // Must involve a hub token
                let has_hub = self.hub_tokens.contains(&pool.token0)
                    || self.hub_tokens.contains(&pool.token1);
                if !has_hub { return Ok(None); }

                let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
                let pool_liq = self.estimate_liquidity_usd(&pool, eth_price);

                // Only interested in LOW liquidity pools
                if pool_liq > LOW_LIQ_THRESHOLD_USD || pool_liq < 1_000.0 { return Ok(None); }

                let (r0, r1) = pool.get_virtual_reserves();
                if r0 < 1000 || r1 < 1000 { return Ok(None); }

                // Get this pool's price
                let pool_price = if pool.token0 < pool.token1 {
                    r1 as f64 / r0 as f64
                } else {
                    r0 as f64 / r1 as f64
                };

                let pair = Self::pair_key(pool.token0, pool.token1);

                // Get reference pool price
                let (ref_addr, ref_price) = match self.get_reference_pool(pair, eth_price) {
                    Some(r) => r,
                    None => return Ok(None),
                };

                // Don't compare with self
                if ref_addr == update.address { return Ok(None); }

                // Calculate deviation
                let deviation_bps = ((pool_price - ref_price) / ref_price).abs() * 10_000.0;
                if deviation_bps < MIN_DEVIATION_BPS || deviation_bps > MAX_DEVIATION_BPS {
                    return Ok(None);
                }

                debug!("LONGTAIL: deviation={:.1}bps liq=${:.0} pool_price={:.8} ref_price={:.8}",
                    deviation_bps, pool_liq, pool_price, ref_price);

                // Determine trade direction: buy cheap, sell expensive
                let weth: Address = WETH.parse().unwrap_or(Address::ZERO);
                let (buy_addr, sell_addr) = if pool_price < ref_price {
                    (update.address, ref_addr) // Pool is cheaper, buy there
                } else {
                    (ref_addr, update.address) // Pool is more expensive, buy on ref
                };

                let buy_pool = match self.state.pools.get(&buy_addr) {
                    Some(p) => p.clone(),
                    None => return Ok(None),
                };
                let sell_pool = match self.state.pools.get(&sell_addr) {
                    Some(p) => p.clone(),
                    None => return Ok(None),
                };

                // Calculate optimal trade size (capped at pool fraction)
                let max_trade_usd = pool_liq * MAX_TRADE_FRACTION;
                let max_trade_eth = max_trade_usd / eth_price;
                let trade_amount = U256::from((max_trade_eth * 1e18) as u128);

                if trade_amount.is_zero() { return Ok(None); }

                // Simulate: WETH → token on buy_pool, token → WETH on sell_pool
                let (token_path, pools_order) = if buy_pool.token0 == weth {
                    (vec![weth, buy_pool.token1, weth], vec![buy_pool.clone(), sell_pool.clone()])
                } else if buy_pool.token1 == weth {
                    (vec![weth, buy_pool.token0, weth], vec![buy_pool.clone(), sell_pool.clone()])
                } else {
                    return Ok(None);
                };

                // Simulate step 1: buy token
                let fee1 = detect_dex_fee(&pools_order[0]).basis_points();
                let step1 = match compute_pool_impact(&pools_order[0], trade_amount, weth, fee1) {
                    Some(r) => r,
                    None => return Ok(None),
                };
                if step1.amount_out.is_zero() { return Ok(None); }

                // Simulate step 2: sell token
                let mid_token = token_path[1];
                let fee2 = detect_dex_fee(&pools_order[1]).basis_points();
                let step2 = match compute_pool_impact(&pools_order[1], step1.amount_out, mid_token, fee2) {
                    Some(r) => r,
                    None => return Ok(None),
                };

                if step2.amount_out <= trade_amount { return Ok(None); }

                let profit = step2.amount_out - trade_amount;
                let profit_eth = profit.to::<u128>() as f64 / 1e18;
                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_price = base_fee + prio;
                let gas_cost_eth = (GAS_ESTIMATE as u128 * gas_price) as f64 / 1e18;
                let net_profit_usd = (profit_eth - gas_cost_eth) * eth_price;

                if net_profit_usd < self.min_profit_usd { return Ok(None); }
                if net_profit_usd > 50_000.0 { return Ok(None); }

                info!("LONGTAIL-HIT: dev={:.0}bps liq=${:.0} profit=${:.2} trade={:.4}ETH buy={:?} sell={:?}",
                    deviation_bps, pool_liq, net_profit_usd, max_trade_eth, buy_addr, sell_addr);

                let pool_refs: Vec<&Pool> = pools_order.iter().collect();
                let amts = vec![
                    step1.amount_out.to::<u128>().saturating_mul(99) / 100,
                    step2.amount_out.to::<u128>().saturating_mul(99) / 100,
                ];
                let (targets, payloads, values) = build_multihop_steps(
                    &pool_refs, &token_path, &amts, trade_amount, self.contract_address,
                );

                // Dynamic success probability: higher deviation = more confident
                let (base_fee_gas, prio_gas) = self.gas_oracle.get_fees();
                let gas_gwei = (base_fee_gas + prio_gas) as f64 / 1e9;
                let dev_factor = (deviation_bps / 200.0).min(1.5); // Scale by deviation strength
                let base_prob = 0.40 + 0.10 * dev_factor; // 0.40-0.55
                let competition_factor = if gas_gwei > 100.0 { 0.4 }
                    else if gas_gwei > 50.0 { 0.6 }
                    else if gas_gwei > 20.0 { 0.8 }
                    else { 1.0 };
                let success_prob = (base_prob * competition_factor).clamp(0.10, 0.70);

                let block = self.state.latest_block.load(Ordering::Relaxed);

                Ok(Some(Opportunity {
                    strategy: StrategyType::LongTailArb,
                    expected_profit: U256::from(((profit_eth - gas_cost_eth).max(0.0) * 1e18) as u128),
                    gas_cost: U256::from(GAS_ESTIMATE as u128 * gas_price),
                    transactions: vec![],
                    target_block: block + 1,
                    execution_plan: Some(ExecutionPlan {
                        created_at: current_timestamp(),
                        strategy_name: "LongTail".to_string(),
                        expected_profit: U256::from(((profit_eth - gas_cost_eth).max(0.0) * 1e18) as u128),
                        targets,
                        payloads,
                        values,
                        flash_loan_amount: Some(trade_amount),
                        flash_loan_token: None,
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
        Ok(None) // Long-tail arb is pool-state driven
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None) // Handled in process_event
    }

    async fn estimate_gas_cost(&self, _: &Opportunity) -> Result<u64> {
        Ok(GAS_ESTIMATE)
    }
}
