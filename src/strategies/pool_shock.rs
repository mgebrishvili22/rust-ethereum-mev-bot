//! Pool-shock discovery using robust cross-venue price consensus.
//!
//! This is an event-driven detector, not a shallow cycle sweep: a pool update is
//! considered only when that pool diverges from the median of several canonical,
//! independently deployed pools for the same pair. Candidate trades are then
//! sized and simulated in both directions with the exact pool pricer, gas, a
//! conservative flash-fee reserve, and the shared net-profit floor.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use alloy::primitives::{Address, B256, U256};
use anyhow::Result;
use async_trait::async_trait;
use parking_lot::Mutex;
use tracing::{debug, info};

use crate::collector::{CollectorEvent, PoolUpdate};
use crate::executor::balancer_fee::{BalancerFlashFeeCache, BalancerFlashFeeSnapshot};
use crate::executor::swap_encoder::build_multihop_steps;
use crate::opportunity_engine::SignalCategory;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::pricing::gas::GasOracle;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::oracle::UsdOracle;
use crate::state::pool::{Pool, PoolVariant};
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, GasCostUnit, Opportunity, PendingTransaction, PoolState, StrategyType};

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const DAI: Address = alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F");

// Includes the flash callback, two swaps, token transfers, and executor overhead.
// The executor replaces this estimate with fork-simulation gas before sending.
const GAS_ESTIMATE: u64 = 650_000;
const MAX_PRICE_IMPACT_PCT: f64 = 5.0;
const INTERMEDIATE_SLIPPAGE_BPS: u128 = 5;
const FINAL_SLIPPAGE_BPS: u128 = 25;
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum VenueClass {
    V2,
    V3,
    Fluid,
}

pub struct PoolShockStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    min_profit_usd: f64,
    attempted_pairs: Mutex<HashSet<(Address, Address, u64)>>,
    balancer_flash_fee: BalancerFlashFeeCache,
}

impl PoolShockStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        info!("[POOL-SHOCK] consensus outlier detector initialized; min net profit=${:.2} size caps={} WETH / ${} stable", min_profit_usd, Self::env_f64("POOL_SHOCK_MAX_WETH_INPUT_ETH", 1.0, 0.2, 5.0), Self::env_f64("POOL_SHOCK_MAX_STABLE_INPUT_USD", 2_500.0, 500.0, 100_000.0));
        Self {
            state,
            gas_oracle,
            usd_oracle,
            contract_address,
            min_profit_usd,
            attempted_pairs: Mutex::new(HashSet::new()),
            balancer_flash_fee: BalancerFlashFeeCache::default(),
        }
    }

    pub fn with_balancer_fee_cache(mut self, cache: BalancerFlashFeeCache) -> Self {
        self.balancer_flash_fee = cache;
        self
    }

    fn current_balancer_flash_fee(&self, current_block: u64) -> Option<BalancerFlashFeeSnapshot> {
        self.balancer_flash_fee.snapshot_for_block(current_block)
    }

    fn env_f64(name: &str, default: f64, min: f64, max: f64) -> f64 {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(min, max))
            .unwrap_or(default)
    }

    fn venue_and_price(pool: &Pool) -> Option<(VenueClass, f64)> {
        let (venue, raw_price) = match &pool.variant {
            PoolVariant::UniswapV2(v2) => {
                if v2.reserve0 == 0 || v2.reserve1 == 0 { return None; }
                (VenueClass::V2, v2.reserve1 as f64 / v2.reserve0 as f64)
            }
            PoolVariant::UniswapV3(v3) => {
                if v3.liquidity == 0 || v3.sqrt_price_x96.is_zero() { return None; }
                (VenueClass::V3, Self::sqrt_price_ratio(v3.sqrt_price_x96)?)
            }
            // V4 hooks can alter fees and swap behavior. The current quote path
            // does not model those hook effects, so V4 is not a consensus or
            // execution venue for this strategy yet.
            PoolVariant::UniswapV4(_) => return None,
            PoolVariant::FluidDex(fluid) => {
                if fluid.reserve0 == 0 || fluid.reserve1 == 0 { return None; }
                (VenueClass::Fluid, fluid.reserve1 as f64 / fluid.reserve0 as f64)
            }
            // Weighted/stable pools and PMMs require venue-specific marginal-price
            // formulas. Excluding them from the consensus avoids false outliers.
            _ => return None,
        };
        if !raw_price.is_finite() || raw_price <= 0.0 { return None; }
        let canonical = if pool.token0 < pool.token1 { raw_price } else { 1.0 / raw_price };
        (canonical.is_finite() && canonical > 0.0).then_some((venue, canonical))
    }

    fn sqrt_price_ratio(sqrt_price_x96: U256) -> Option<f64> {
        let shifted = sqrt_price_x96 >> 48usize;
        if shifted > U256::from(u128::MAX) { return None; }
        let sqrt = shifted.to::<u128>() as f64 / 281_474_976_710_656.0;
        let ratio = sqrt * sqrt;
        (ratio.is_finite() && ratio > 0.0).then_some(ratio)
    }

    fn median(mut values: Vec<f64>) -> Option<f64> {
        values.retain(|v| v.is_finite() && *v > 0.0);
        if values.is_empty() { return None; }
        values.sort_by(f64::total_cmp);
        let m = values.len() / 2;
        Some(if values.len() % 2 == 0 {
            (values[m - 1] + values[m]) * 0.5
        } else {
            values[m]
        })
    }

    fn pool_depth_weight(pool: &Pool) -> Option<f64> {
        let (reserve0, reserve1) = pool.get_virtual_reserves();
        if reserve0 == 0 || reserve1 == 0 {
            return None;
        }
        // The geometric mean is a scale-stable depth proxy for one token pair:
        // both reserves share the same token units across peer pools, while a
        // tiny reserve on either side keeps a pool from receiving undue weight.
        let weight = (reserve0 as f64).sqrt() * (reserve1 as f64).sqrt();
        (weight.is_finite() && weight > 0.0).then_some(weight)
    }

    fn liquidity_weighted_median(peers: &[(Pool, VenueClass, f64)]) -> Option<f64> {
        let mut observations: Vec<(f64, f64)> = peers
            .iter()
            .filter_map(|(pool, _, price)| {
                Self::pool_depth_weight(pool).map(|weight| (*price, weight))
            })
            .filter(|(price, weight)| {
                price.is_finite() && *price > 0.0 && weight.is_finite() && *weight > 0.0
            })
            .collect();
        if observations.len() < 2 {
            return None;
        }

        let typical_weight = Self::median(observations.iter().map(|(_, w)| *w).collect())?;
        // Bound the influence of one enormous pool while still letting deeper
        // venues count more than dust pools. The cap is relative to this pair's
        // own peer set, so token decimals and absolute liquidity units cancel.
        let min_weight = typical_weight * 0.25;
        let max_weight = typical_weight * 4.0;
        for (_, weight) in &mut observations {
            *weight = weight.clamp(min_weight, max_weight);
        }
        observations.sort_by(|a, b| a.0.total_cmp(&b.0));

        let total_weight: f64 = observations.iter().map(|(_, weight)| *weight).sum();
        if !total_weight.is_finite() || total_weight <= 0.0 {
            return None;
        }
        let halfway = total_weight * 0.5;
        let tolerance = f64::EPSILON * total_weight.max(1.0) * 8.0;
        let mut accumulated = 0.0;
        for (index, (price, weight)) in observations.iter().enumerate() {
            accumulated += weight;
            if accumulated + tolerance >= halfway {
                if (accumulated - halfway).abs() <= tolerance {
                    if let Some((next_price, _)) = observations.get(index + 1) {
                        return Some((price + next_price) * 0.5);
                    }
                }
                return Some(*price);
            }
        }
        observations.last().map(|(price, _)| *price)
    }

    fn deviation_bps(price: f64, reference: f64) -> Option<f64> {
        if !price.is_finite() || !reference.is_finite() || price <= 0.0 || reference <= 0.0 {
            return None;
        }
        let bps = (price / reference).ln().abs() * 10_000.0;
        bps.is_finite().then_some(bps)
    }

    fn input_sizes_with_caps(
        base_token: Address,
        max_weth_input_eth: f64,
        max_stable_input_usd: f64,
    ) -> Option<[U256; 7]> {
        let (units, is_weth) = if base_token == WETH {
            ((max_weth_input_eth * 1e18) as u128, true)
        } else if base_token == USDC || base_token == USDT {
            ((max_stable_input_usd * 1e6) as u128, false)
        } else if base_token == DAI {
            ((max_stable_input_usd * 1e18) as u128, false)
        } else {
            return None;
        };
        let amounts = if is_weth {
            [units / 100, units / 40, units / 20, units / 10, units / 5, units / 2, units]
        } else {
            [units / 100, units / 50, units / 25, units / 10, units / 5, units / 2, units]
        };
        Some(amounts.map(U256::from))
    }

    fn input_sizes(base_token: Address) -> Option<[U256; 7]> {
        Self::input_sizes_with_caps(
            base_token,
            Self::env_f64("POOL_SHOCK_MAX_WETH_INPUT_ETH", 1.0, 0.2, 5.0),
            Self::env_f64("POOL_SHOCK_MAX_STABLE_INPUT_USD", 2_500.0, 500.0, 100_000.0),
        )
    }

    fn token_usd_price(token: Address, eth_price_usd: f64) -> Option<(u32, f64)> {
        if token == WETH { Some((18, eth_price_usd)) }
        else if token == USDC || token == USDT { Some((6, 1.0)) }
        else if token == DAI { Some((18, 1.0)) }
        else { None }
    }

    fn amount_to_eth_wei(amount_usd: f64, eth_price_usd: f64) -> Option<U256> {
        if !amount_usd.is_finite() || amount_usd <= 0.0 || !eth_price_usd.is_finite() || eth_price_usd <= 0.0 {
            return None;
        }
        let wei = amount_usd / eth_price_usd * 1e18;
        if !wei.is_finite() || wei <= 0.0 || wei > u128::MAX as f64 { return None; }
        Some(U256::from(wei as u128))
    }

    fn candidate_pools(state: &State, trigger_id: B256, trigger: &Pool) -> Vec<Pool> {
        let mut ids = state.pool_graph.read().pools_for_pair(&trigger.token0, &trigger.token1);
        if !ids.contains(&trigger_id) { ids.push(trigger_id); }
        ids.sort_unstable();
        ids.dedup();

        ids.into_iter()
            .filter_map(|id| {
                if state.invalid_pool_states.contains_key(&id) {
                    return None;
                }
                state.get_pool_by_id(&id)
            })
            .filter(|p| p.token0 == trigger.token0 && p.token1 == trigger.token1 || p.token0 == trigger.token1 && p.token1 == trigger.token0)
            // last_updated_block records the last state change, not the last
            // confirmation. An unchanged pool remains canonical until the state
            // tracker explicitly invalidates it during a reorg or gap recovery.
            .filter(|p| p.address != Address::ZERO && p.last_updated_block > 0)
            .filter(|p| Self::venue_and_price(p).is_some())
            .collect()
    }

    fn detect_and_simulate(&self, update: &PoolUpdate) -> Option<Opportunity> {
        let trigger_id = update.pool_id.unwrap_or_else(|| {
            let mut bytes = [0u8; 32];
            bytes[12..].copy_from_slice(update.address.as_slice());
            B256::from(bytes)
        });
        let trigger = self.state.get_pool_by_id(&trigger_id)
            .or_else(|| self.state.get_pool(&update.address))?;
        if trigger.last_updated_block == 0
            || self.state.invalid_pool_states.contains_key(&trigger.get_id())
        {
            return None;
        }
        let current_block = update.block_number.max(
            self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed),
        );
        let pair = if trigger.token0 < trigger.token1 {
            (trigger.token0, trigger.token1)
        } else {
            (trigger.token1, trigger.token0)
        };
        let dedupe_key = (pair.0, pair.1, current_block.saturating_add(1));
        {
            let mut attempted = self.attempted_pairs.lock();
            attempted.retain(|(_, _, target)| target.saturating_add(2) >= dedupe_key.2);
            if !attempted.insert(dedupe_key) {
                debug!("[POOL-SHOCK] duplicate pair signal skipped pair=({:?},{:?}) target={}", pair.0, pair.1, dedupe_key.2);
                return None;
            }
        }
        let Some((trigger_venue, trigger_price)) = Self::venue_and_price(&trigger) else {
            self.attempted_pairs.lock().remove(&dedupe_key);
            return None;
        };
        let pools = Self::candidate_pools(&self.state, trigger_id, &trigger);
        if pools.len() < 3 {
            self.attempted_pairs.lock().remove(&dedupe_key);
            return None;
        }

        let peers: Vec<(Pool, VenueClass, f64)> = pools.into_iter()
            .filter(|p| p.address != trigger.address)
            .filter_map(|p| Self::venue_and_price(&p).map(|(venue, price)| (p, venue, price)))
            .collect();
        if peers.len() < 2 {
            self.attempted_pairs.lock().remove(&dedupe_key);
            return None;
        }
        let Some(peer_median) = Self::liquidity_weighted_median(&peers) else {
            self.attempted_pairs.lock().remove(&dedupe_key);
            return None;
        };
        let peer_limit = Self::env_f64("POOL_SHOCK_PEER_MAX_DEVIATION_BPS", 100.0, 10.0, 500.0);
        if peers.iter().any(|(_, _, price)| Self::deviation_bps(*price, peer_median).unwrap_or(f64::INFINITY) > peer_limit) {
            self.attempted_pairs.lock().remove(&dedupe_key);
            return None;
        }
        let mut venues: std::collections::HashSet<VenueClass> = peers.iter().map(|(_, venue, _)| *venue).collect();
        venues.insert(trigger_venue);
        if venues.len() < 2 {
            self.attempted_pairs.lock().remove(&dedupe_key);
            return None;
        }

        let Some(deviation_bps) = Self::deviation_bps(trigger_price, peer_median) else {
            self.attempted_pairs.lock().remove(&dedupe_key);
            return None;
        };
        let min_outlier_bps = Self::env_f64("POOL_SHOCK_MIN_OUTLIER_BPS", 40.0, 20.0, 1_000.0);
        let max_outlier_bps = Self::env_f64("POOL_SHOCK_MAX_OUTLIER_BPS", 2_000.0, 100.0, 10_000.0);
        if deviation_bps < min_outlier_bps || deviation_bps > max_outlier_bps {
            self.attempted_pairs.lock().remove(&dedupe_key);
            return None;
        }

        info!("[PRICE-DIVERGENCE] stage=consensus consensus=liquidity_weighted_clamped_median pair=({:?},{:?}) trigger={:?} venue={:?} canonical_price={:.10} peer_median={:.10} deviation_bps={:.1} peer_pools={} status=checking_executable_route",
            trigger.token0, trigger.token1, trigger.address, trigger_venue, trigger_price, peer_median, deviation_bps, peers.len());
        let opportunity = self.simulate_routes(update, trigger, peers, deviation_bps);
        if opportunity.is_none() {
            self.attempted_pairs.lock().remove(&dedupe_key);
        }
        opportunity
    }

    fn simulate_routes(
        &self,
        update: &PoolUpdate,
        trigger: Pool,
        mut peers: Vec<(Pool, VenueClass, f64)>,
        deviation_bps: f64,
    ) -> Option<Opportunity> {
        let (base_fee, priority_fee) = self.gas_oracle.get_fees();
        let eth_price = self.usd_oracle.get_eth_price_usd();
        let (decimals, token_price_usd) = [WETH, USDC, USDT, DAI]
            .into_iter()
            .find_map(|token| Self::token_usd_price(token, eth_price).filter(|_| trigger.token0 == token || trigger.token1 == token))?;
        let base_token = [WETH, USDC, USDT, DAI]
            .into_iter().find(|token| trigger.token0 == *token || trigger.token1 == *token)?;
        let other_token = if trigger.token0 == base_token { trigger.token1 } else { trigger.token0 };
        if trigger.token0 == trigger.token1 { return None; }
        let latest_block = update.block_number.max(self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed));
        let Some(flash_fee_snapshot) = self.current_balancer_flash_fee(latest_block) else {
            info!("[POOL-SHOCK-FLASH-FEE] status=unavailable_or_stale candidate=skipped current_block={}", latest_block);
            return None;
        };

        // Try deeper peer pools first, but keep work bounded on the event path.
        peers.sort_by_key(|(pool, _, _)| {
            let (r0, r1) = pool.get_virtual_reserves();
            std::cmp::Reverse(r0.min(r1))
        });
        peers.truncate(4);
        let amounts = Self::input_sizes(base_token)?;
        let projected_base_fee = base_fee.saturating_add(base_fee / 8).saturating_add(priority_fee);
        let gas_price = projected_base_fee;
        let gas_cost_usd = GAS_ESTIMATE as f64 * gas_price as f64 / 1e18 * eth_price;
        if !gas_cost_usd.is_finite() || gas_cost_usd <= 0.0 { return None; }
        let min_net_profit_usd = crate::pricing::profit::effective_min_net_profit_usd(self.min_profit_usd);

        let mut best: Option<(f64, Pool, Pool, U256, U256, U256, f64, Vec<u128>, Vec<Address>)> = None;
        let mut executable_quotes = 0usize;
        let mut impact_rejections = 0usize;
        let mut best_net_seen: Option<f64> = None;
        for (peer, _, _) in peers {
            for (first, second) in [(&trigger, &peer), (&peer, &trigger)] {
                let path = [base_token, other_token, base_token];
                let first_fee = detect_dex_fee(first).basis_points();
                let second_fee = detect_dex_fee(second).basis_points();
                for input in amounts {
                    if input.is_zero() { continue; }
                    let Some(first_quote) = compute_pool_impact(first, input, base_token, first_fee) else { continue; };
                    if !first_quote.price_impact_pct.is_finite() || first_quote.price_impact_pct > MAX_PRICE_IMPACT_PCT { impact_rejections += 1; continue; }
                    let intermediate_min = first_quote.amount_out
                        .saturating_mul(U256::from(10_000 - INTERMEDIATE_SLIPPAGE_BPS)) / U256::from(10_000u64);
                    let Some(second_quote) = compute_pool_impact(second, intermediate_min, other_token, second_fee) else { continue; };
                    if !second_quote.price_impact_pct.is_finite() || second_quote.price_impact_pct > MAX_PRICE_IMPACT_PCT { impact_rejections += 1; continue; }
                    executable_quotes += 1;
                    let flash_fee = BalancerFlashFeeCache::fee_amount(input, flash_fee_snapshot.fee_percentage);
                    let gross_profit = second_quote.amount_out.saturating_sub(input).saturating_sub(flash_fee);
                    let profit_raw: u128 = gross_profit.try_into().ok()?;
                    let profit_usd = profit_raw as f64 / 10f64.powi(decimals as i32) * token_price_usd;
                    let net_usd = profit_usd - gas_cost_usd;
                    if net_usd.is_finite() {
                        best_net_seen = Some(best_net_seen.map(|best| best.max(net_usd)).unwrap_or(net_usd));
                    }
                    if !net_usd.is_finite() || net_usd < min_net_profit_usd || net_usd > 50_000.0 { continue; }

                    let final_min = second_quote.amount_out
                        .saturating_mul(U256::from(10_000 - FINAL_SLIPPAGE_BPS)) / U256::from(10_000u64);
                    let amounts_with_slippage = vec![
                        intermediate_min.try_into().ok()?,
                        final_min.try_into().ok()?,
                    ];
                    let profit_eth_wei = Self::amount_to_eth_wei(profit_usd, eth_price)?;
                    let score = net_usd;
                    if best.as_ref().map(|v| score > v.0).unwrap_or(true) {
                        let token_path = path.to_vec();
                        best = Some((score, first.clone(), second.clone(), input, gross_profit, profit_eth_wei, profit_usd, amounts_with_slippage, token_path));
                    }
                }
            }
        }

        let Some((net_usd, first, second, input, gross_profit, expected_profit, gross_usd, amounts_with_slippage, token_path)) = best else {
            info!("[PRICE-DIVERGENCE-RESULT] status=no_candidate_passed_strategy_gates deviation_bps={:.1} route_quotes_with_impact_ok={} impact_rejections={} best_estimated_net_usd={:?} required_net_usd={:.2} flash_fee_percentage_raw={} fee_source_block={}",
                deviation_bps, executable_quotes, impact_rejections, best_net_seen, min_net_profit_usd, flash_fee_snapshot.fee_percentage, flash_fee_snapshot.block_number);
            return None;
        };
        let fee_age_ms = flash_fee_snapshot.observed_at.elapsed().as_millis();
        let pool_refs = vec![&first, &second];
        let (targets, payloads, values) = build_multihop_steps(
            &pool_refs, &token_path, &amounts_with_slippage, input, self.contract_address,
        );
        if targets.is_empty() || targets.len() != payloads.len() || targets.len() != values.len() { return None; }

        let target_block = latest_block.saturating_add(1);
        let plan = ExecutionPlan {
            created_at: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs(),
            strategy_name: format!("PoolShock_{:.0}bps", deviation_bps),
            expected_profit,
            targets,
            payloads,
            values,
            flash_loan_amount: Some(input),
            flash_loan_token: Some(base_token),
            flash_loan_provider: Some("Balancer".to_string()),
            token_path,
        };
        info!("[POOL-SHOCK-HIT] deviation={:.1}bps gross=${:.2} net=${:.2} input={} pair=({:?},{:?}) first={:?} second={:?} flash_fee_percentage_raw={} fee_source_block={} fee_age_ms={} target={}",
            deviation_bps, gross_usd, net_usd, input, trigger.token0, trigger.token1, first.address, second.address, flash_fee_snapshot.fee_percentage, flash_fee_snapshot.block_number, fee_age_ms, target_block);

        Some(Opportunity {
            strategy: StrategyType::CrossDexArb,
            expected_profit,
            gas_cost: U256::from(GAS_ESTIMATE),
            gas_cost_unit: GasCostUnit::GasUnits,
            transactions: vec![],
            target_block,
            execution_plan: Some(plan),
            mev_success_probability: None,
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        })
    }
}

#[async_trait]
impl Strategy for PoolShockStrategy {
    fn name(&self) -> &str { "PoolShockConsensus" }
    fn signal_categories(&self) -> Vec<SignalCategory> { vec![SignalCategory::PoolUpdate] }
    fn min_profit(&self) -> f64 { self.min_profit_usd }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PoolUpdate(update) => Ok(self.detect_and_simulate(update)),
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> { Ok(None) }
    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> { Ok(None) }
    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> { Ok(GAS_ESTIMATE) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v2_pool(address: Address, token0: Address, token1: Address, last_updated_block: u64) -> Pool {
        Pool {
            address,
            token0,
            token1,
            variant: PoolVariant::UniswapV2(crate::state::pool::UniswapV2Pool {
                reserve0: 10_000_000,
                reserve1: 20_000_000,
                fee: 30,
            }),
            last_updated_block,
        }
    }

    #[test]
    fn median_is_robust_to_one_extreme_pool() {
        assert_eq!(PoolShockStrategy::median(vec![1.0, 1.01, 0.99, 9.0, 0.98]), Some(1.0));
    }

    #[test]
    fn deviation_uses_log_ratio_and_is_symmetric() {
        let up = PoolShockStrategy::deviation_bps(1.01, 1.0).unwrap();
        let down = PoolShockStrategy::deviation_bps(1.0, 1.01).unwrap();
        assert!((up - down).abs() < 1e-9);
    }

    #[test]
    fn canonical_unchanged_pools_remain_peers_and_invalidated_state_is_excluded() {
        let state = State::new();
        let token0 = WETH;
        let token1 = USDC;
        let pools = [
            v2_pool(Address::from([1u8; 20]), token0, token1, 1),
            v2_pool(Address::from([2u8; 20]), token0, token1, 1),
            v2_pool(Address::from([3u8; 20]), token0, token1, 1),
        ];
        state.latest_block.store(1_000, std::sync::atomic::Ordering::Relaxed);
        for pool in &pools {
            state.update_pool(pool.clone());
            state.pool_graph.write().upsert_pool(pool.get_id(), token0, token1);
        }

        let selected = PoolShockStrategy::candidate_pools(&state, pools[0].get_id(), &pools[0]);
        assert_eq!(selected.len(), 3, "unchanged canonical pools must not age out");

        state.invalid_pool_states.insert(pools[2].get_id(), ());
        let selected = PoolShockStrategy::candidate_pools(&state, pools[0].get_id(), &pools[0]);
        assert_eq!(selected.len(), 2, "reorg-invalidated pools must not enter consensus");
    }

    #[test]
    fn dai_uses_stable_usd_cap_and_18_decimal_raw_units() {
        let dai = PoolShockStrategy::input_sizes_with_caps(DAI, 1.0, 2_500.0).unwrap();
        let weth = PoolShockStrategy::input_sizes_with_caps(WETH, 1.0, 2_500.0).unwrap();
        let usdc = PoolShockStrategy::input_sizes_with_caps(USDC, 1.0, 2_500.0).unwrap();

        assert_eq!(dai[6], U256::from(2_500_000_000_000_000_000_000u128));
        assert_eq!(dai[0], U256::from(25_000_000_000_000_000_000u128));
        assert_eq!(weth[6], U256::from(1_000_000_000_000_000_000u128));
        assert_eq!(usdc[6], U256::from(2_500_000_000u64));
    }

    #[test]
    fn v4_is_excluded_until_hook_aware_quotes_are_supported() {
        let pool = Pool {
            address: Address::from([4u8; 20]),
            token0: WETH,
            token1: USDC,
            variant: PoolVariant::UniswapV4(crate::state::pool::UniswapV4Pool {
                pool_id: [5u8; 32],
                sqrt_price_x96: U256::from(1u8) << 96usize,
                liquidity: 1,
                tick: 0,
                fee: 3_000,
                hook_address: None,
                tick_spacing: 60,
            }),
            last_updated_block: 1,
        };

        assert!(PoolShockStrategy::venue_and_price(&pool).is_none());
    }
}
