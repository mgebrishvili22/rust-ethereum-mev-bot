use async_trait::async_trait;
use anyhow::Result;
use tracing::debug;
use std::sync::Arc;
use alloy::primitives::{Address, U256};

use crate::collector::CollectorEvent;
use crate::executor::balancer_fee::{BalancerFlashFeeCache, BalancerFlashFeeSnapshot};
use crate::executor::swap_encoder::build_non_v4_multihop_steps;
use crate::opportunity_engine::SignalCategory;
use crate::pricing::fee_calculator::detect_dex_fee;
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::oracle::UsdOracle;
use crate::pricing::gas_estimator::{GLOBAL_GAS_ESTIMATOR, DexKind, GasRoute, GasHop, FlashProvider as GasFlashProvider};
use crate::state::pool::Pool;
use crate::state::State;
use crate::types::{ExecutionPlan, GasCostUnit, Opportunity, PendingTransaction, PoolState, StrategyType};
use super::traits::Strategy;

pub struct CyclicArbitrage {
    min_profit_usd: f64,
    state: Arc<State>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    balancer_flash_fee: BalancerFlashFeeCache,
}

impl CyclicArbitrage {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        Self {
            min_profit_usd: crate::pricing::profit::effective_min_net_profit_usd(min_profit_usd),
            state,
            usd_oracle,
            contract_address,
            balancer_flash_fee: BalancerFlashFeeCache::default(),
        }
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

    fn is_pool_fresh(pool: &Pool, current_block: u64) -> bool {
        current_block.saturating_sub(pool.last_updated_block) <= 2
    }

    fn token_decimals(token: Address) -> u32 {
        const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
        const DAI: Address = alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F");
        const WBTC: Address = alloy::primitives::address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

        if token == USDC || token == USDT {
            6
        } else if token == WBTC {
            8
        } else if token == WETH || token == DAI {
            18
        } else {
            18
        }
    }

    fn reserve_for_token(pool: &Pool, token: Address) -> Option<u128> {
        if pool.token0 == token {
            Some(pool.get_virtual_reserves().0)
        } else if pool.token1 == token {
            Some(pool.get_virtual_reserves().1)
        } else {
            None
        }
    }

    fn dynamic_slippage_bps(depth_ratio: f64, impact_pct: f64) -> u32 {
        let depth_component = (depth_ratio * 4000.0).clamp(0.0, 250.0);
        let impact_component = (impact_pct * 15.0).clamp(0.0, 250.0);
        let total = 20.0 + depth_component + impact_component;
        total.round().clamp(20.0, 500.0) as u32
    }

    fn apply_slippage(amount_out: U256, bps: u32) -> Option<u128> {
        let amount = Self::u256_to_u128(amount_out)?;
        let kept = amount
            .checked_mul((10_000u32.saturating_sub(bps)) as u128)?
            .checked_div(10_000)?;
        Some(kept.max(1))
    }

    fn u256_to_u128(value: U256) -> Option<u128> {
        if value > U256::from(u128::MAX) {
            None
        } else {
            Some(value.to::<u128>())
        }
    }

    fn usd_to_eth_wei(usd: f64, eth_price: f64) -> U256 {
        if usd <= 0.0 || eth_price <= 0.0 {
            return U256::ZERO;
        }
        let wei = ((usd / eth_price) * 1e18).max(0.0);
        U256::from(wei as u128)
    }

    fn token_amount_to_usd(&self, token: Address, amount: U256, eth_price: f64) -> Option<f64> {
        const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
        const DAI: Address = alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F");

        let amount_u128 = Self::u256_to_u128(amount)?;
        let units = amount_u128 as f64 / 10f64.powi(Self::token_decimals(token) as i32);
        if token == WETH {
            Some(units * eth_price)
        } else if token == USDC || token == USDT || token == DAI {
            Some(units)
        } else {
            // WBTC/USD needs a WBTC-specific quote; don't approximate it as a
            // fixed multiple of ETH.
            None
        }
    }

    fn simulate_round_trip(
        &self,
        pools: &[Pool],
        token_path: &[Address],
        amount_in: U256,
    ) -> Option<(U256, Vec<u128>)> {
        if pools.len() != 2 || token_path.len() != 3 {
            return None;
        }
        let token_in = *token_path.first()?;
        let token_out = *token_path.last()?;
        if token_in != token_out {
            return None;
        }

        let mut current = amount_in;
        let mut min_out_steps = Vec::with_capacity(2);
        let max_impact_pct = std::env::var("CYCLIC_MAX_STEP_IMPACT_PCT")
            .ok()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(6.0);

        for (idx, pool) in pools.iter().enumerate() {
            let hop_token_in = *token_path.get(idx)?;
            let fee_bps = detect_dex_fee(pool).basis_points();
            let impact = compute_pool_impact(pool, current, hop_token_in, fee_bps)?;
            if !impact.price_impact_pct.is_finite() || impact.price_impact_pct > max_impact_pct {
                return None;
            }

            let reserve_in = Self::reserve_for_token(pool, hop_token_in)? as f64;
            let current_u128 = Self::u256_to_u128(current)? as f64;
            let depth_ratio = (current_u128 / reserve_in.max(1.0)).clamp(0.0, 1.0);
            let slip_bps = Self::dynamic_slippage_bps(depth_ratio, impact.price_impact_pct);
            let out_min = Self::apply_slippage(impact.amount_out, slip_bps)?;
            min_out_steps.push(out_min);
            current = impact.amount_out;
        }

        if current <= amount_in {
            return None;
        }
        Some((current, min_out_steps))
    }

    fn build_strict_round_trip(
        &self,
        buy_pool: Pool,
        sell_pool: Pool,
        start_token: Address,
        mid_token: Address,
        target_block: u64,
    ) -> Option<Opportunity> {
        // A recent executor revert temporarily cools the affected V2 pool.
        // Filter it here so the same route does not keep entering arbitration
        // and being rejected only after calldata construction.
        if crate::executor::pool_revert_cooldown::is_in_revert_cooldown(buy_pool.address)
            || crate::executor::pool_revert_cooldown::is_in_revert_cooldown(sell_pool.address)
        {
            debug!(
                "[CYCLIC-COOLDOWN-SKIP] buy_pool={} sell_pool={}",
                buy_pool.address, sell_pool.address
            );
            return None;
        }

        let token_path = vec![start_token, mid_token, start_token];
        let flash_token = start_token;
        if !Self::is_supported_flash_token(flash_token) {
            return None;
        }
        if token_path.first().copied()? != token_path.last().copied()? {
            return None;
        }

        let amount_in = Self::default_flash_amount(flash_token);
        let current_block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
        let fee_percentage = Self::valid_balancer_fee(
            self.balancer_flash_fee.snapshot_for_block(current_block), current_block,
        )?;
        let pools = vec![buy_pool, sell_pool];
        let (amount_out, min_out_steps) = self.simulate_round_trip(&pools, &token_path, amount_in)?;
        let gross_profit = amount_out.saturating_sub(amount_in);
        let loan_fee = BalancerFlashFeeCache::fee_amount(amount_in, fee_percentage);
        let expected_profit = gross_profit.saturating_sub(loan_fee);
        if expected_profit.is_zero() {
            return None;
        }

        let eth_price = self.usd_oracle.get_eth_price_usd();
        if !eth_price.is_finite() || eth_price <= 0.0 { return None; }
        let profit_usd = self.token_amount_to_usd(start_token, expected_profit, eth_price).unwrap_or(0.0);
        let expected_profit_wei = Self::usd_to_eth_wei(profit_usd, eth_price);
        if let Some(profit_usd) = self.token_amount_to_usd(start_token, expected_profit, eth_price) {
            if profit_usd < self.min_profit_usd {
                return None;
            }
        }

        // Normalized sanity: profit must remain positive in token units too.
        let profit_units = Self::u256_to_u128(expected_profit)? as f64
            / 10f64.powi(Self::token_decimals(start_token) as i32);
        if !profit_units.is_finite() || profit_units <= 0.0 {
            return None;
        }

        let pools_ref: Vec<&Pool> = pools.iter().collect();

        let (targets, payloads, values) = build_non_v4_multihop_steps(
            &pools_ref,
            &token_path,
            &min_out_steps,
            amount_in,
            self.contract_address,
        )?;

        let plan = ExecutionPlan {
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            strategy_name: "CyclicRoundTrip2Hop".to_string(),
            expected_profit: expected_profit_wei,
            targets,
            payloads,
            values,
            flash_loan_amount: Some(amount_in),
            flash_loan_token: Some(flash_token),
            token_path: token_path.clone(),
            // The profitability model assumes Balancer's zero-fee loan. Keep
            // provider selection explicit instead of allowing an Aave probe
            // to add an unmodeled premium after scoring.
            flash_loan_provider: Some("Balancer".to_string()),
        };

        // V37: Use GLOBAL_GAS_ESTIMATOR instead of hardcoded 300k
        let dex_kinds: Vec<DexKind> = pools.iter().map(|p| {
            match &p.variant {
                crate::state::pool::PoolVariant::UniswapV2(_) => DexKind::UniswapV2,
                crate::state::pool::PoolVariant::UniswapV3(_) => DexKind::UniswapV3,
                crate::state::pool::PoolVariant::UniswapV4(_) => DexKind::UniswapV4,
                crate::state::pool::PoolVariant::Curve(_) => DexKind::Curve,
                crate::state::pool::PoolVariant::BalancerV2(_) => DexKind::Balancer,
                crate::state::pool::PoolVariant::FluidDex(_) => DexKind::FluidDex,
                crate::state::pool::PoolVariant::Dodo(_) => DexKind::DODO,
                crate::state::pool::PoolVariant::Bancor(_) => DexKind::Bancor,
                crate::state::pool::PoolVariant::Maverick(_) => DexKind::Maverick,
                crate::state::pool::PoolVariant::AaveV3(_) => DexKind::Maverick, // Use Maverick as proxy for Aave gas
                crate::state::pool::PoolVariant::MakerPSM(_) => DexKind::UniswapV2, // PSM is very cheap gas-wise
                crate::state::pool::PoolVariant::CurveV2(_) => DexKind::Curve,
                crate::state::pool::PoolVariant::CowSwapSettlement(_) => DexKind::UniswapV3,
                }        }).collect();
        let route = GasRoute {
            hops: dex_kinds.into_iter().map(|dex| GasHop { dex }).collect(),
            flash_provider: GasFlashProvider::Balancer,
            is_bundle: false,
            is_sandwich: false,
        };
        let estimated_gas = GLOBAL_GAS_ESTIMATOR.estimate(&route).total_gas;

        Some(Opportunity {
            strategy: StrategyType::CyclicArbitrage,
            expected_profit: expected_profit_wei,
            gas_cost: U256::from(estimated_gas),
            gas_cost_unit: GasCostUnit::GasUnits,
            transactions: Vec::new(),
            target_block,
            execution_plan: Some(plan),
            mev_success_probability: None,
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        })
    }

    fn default_flash_amount(token: Address) -> U256 {
        const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
        const WBTC: Address = alloy::primitives::address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

        if token == USDC || token == USDT {
            // 50 USDC/USDT
            U256::from(50_000_000u128)
        } else if token == WBTC {
            // 0.001 WBTC
            U256::from(100_000u128)
        } else if token == WETH {
            // 0.01 WETH
            U256::from(10_000_000_000_000_000u128)
        } else {
            // 10 units for generic 18-decimal assets
            U256::from(10_000_000_000_000_000_000u128)
        }
    }

    fn is_supported_flash_token(token: Address) -> bool {
        const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
        const DAI: Address = alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F");
        token == WETH || token == USDC || token == USDT || token == DAI
    }
}

#[async_trait]
impl Strategy for CyclicArbitrage {
    fn name(&self) -> &str { "Cyclic Arbitrage" }

    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PoolUpdate]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        let CollectorEvent::PoolUpdate(update) = event else { return Ok(None); };
        
        let trigger_id = if let Some(id) = update.pool_id {
            id
        } else {
            let mut id_bytes = [0u8; 32];
            id_bytes[12..32].copy_from_slice(update.address.as_slice());
            alloy::primitives::B256::from(id_bytes)
        };

        let trigger_pool = match self.state.get_pool_by_id(&trigger_id) {
            Some(p) => p,
            None => return Ok(None),
        };
        let current_block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
        if !Self::is_pool_fresh(&trigger_pool, current_block) {
            return Ok(None);
        }

        let same_pair_ids = self
            .state
            .find_all_pool_ids_for_pair(&trigger_pool.token0, &trigger_pool.token1);
        for alt_id in same_pair_ids.into_iter().filter(|id| *id != trigger_id) {
            let Some(alt_pool) = self.state.get_pool_by_id(&alt_id) else { continue; };
            if !Self::is_pool_fresh(&alt_pool, current_block) {
                continue;
            }

            for (start, mid) in [
                (trigger_pool.token0, trigger_pool.token1),
                (trigger_pool.token1, trigger_pool.token0),
            ] {
                if !Self::is_supported_flash_token(start) {
                    continue;
                }

                if let Some(opp) = self.build_strict_round_trip(
                    trigger_pool.clone(),
                    alt_pool.clone(),
                    start,
                    mid,
                    update.block_number.saturating_add(1),
                ) {
                    debug!("CYCLIC ROUND-TRIP accepted pool_a={:?} pool_b={:?}", trigger_pool.address, alt_pool.address);
                    return Ok(Some(opp));
                }
                if let Some(opp) = self.build_strict_round_trip(
                    alt_pool.clone(),
                    trigger_pool.clone(),
                    start,
                    mid,
                    update.block_number.saturating_add(1),
                ) {
                    debug!("CYCLIC ROUND-TRIP accepted pool_a={:?} pool_b={:?}", alt_pool.address, trigger_pool.address);
                    return Ok(Some(opp));
                }
            }
        }

        Ok(None)
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        debug!("Cyclic arbitrage ignores direct tx analysis: {:?}", tx.hash);
        Ok(None)
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn priority(&self) -> u8 { 7 }
    async fn estimate_gas_cost(&self, opp: &Opportunity) -> Result<u64> {
        // V37: Use GLOBAL_GAS_ESTIMATOR
        let gas = opp.execution_plan.as_ref().map(|plan| {
            let hop_count = plan.targets.len() as u64;
            let has_flash = plan.flash_loan_amount.is_some() && !plan.flash_loan_amount.unwrap().is_zero();
            let route = GasRoute {
                hops: (0..hop_count).map(|_| GasHop { dex: DexKind::UniswapV2 }).collect(),
                flash_provider: if has_flash { GasFlashProvider::Balancer } else { GasFlashProvider::None },
                is_bundle: false,
                is_sandwich: false,
            };
            GLOBAL_GAS_ESTIMATOR.estimate(&route).total_gas
        }).unwrap_or(300_000);
        Ok(gas)
    }
}
