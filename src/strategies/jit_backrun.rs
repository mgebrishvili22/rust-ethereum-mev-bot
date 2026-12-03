//! JIT + Backrun Hybrid Strategy
//!
//! The most profitable MEV composite: earn fees from JIT AND capture
//! the resulting price displacement via backrun arbitrage.
//!
//! 4-TX Flashbots Bundle:
//! TX1: Mint narrow LP (our contract executeRaw)
//! TX2: Victim swap (passes through our liquidity, earns us fees)
//! TX3: Burn + Collect (close JIT position)
//! TX4: Backrun arb on displaced pool (separate executeUltra)
//!
//! Revenue = JIT_fees + Backrun_arb_profit - gas_cost - bribe

use alloy::primitives::{Address, U256};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, info};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::pricing::jit_ticks::calculate_narrow_range;
use crate::pricing::strategy_optimizer::JitOptimalCalculator;
use crate::pricing::oracle::UsdOracle;
use crate::state::State;
use crate::state::pool::PoolVariant;
use crate::strategies::traits::Strategy;
use crate::types::{Opportunity, PendingTransaction, StrategyType, ExecutionPlan, JitBundleData};
use crate::strategies::backrun::impact::find_impactful_pools;
use crate::strategies::backrun::sizing;
use crate::pricing::gas::GasOracle;

/// JIT + Backrun hybrid: maximize extraction from a single victim swap
pub struct JitBackrunHybrid {
    state: Arc<State>,
    usd_oracle: Arc<UsdOracle>,
    gas_oracle: Arc<GasOracle>,
    min_profit_usd: f64,
    contract_address: Address,
}

impl JitBackrunHybrid {
    pub fn new(
        state: Arc<State>,
        usd_oracle: Arc<UsdOracle>,
        gas_oracle: Arc<GasOracle>,
        min_profit_usd: f64,
        contract_address: Address,
    ) -> Self {
        Self {
            state,
            usd_oracle,
            gas_oracle,
            min_profit_usd,
            contract_address,
        }
    }

    /// Analyze a victim tx for BOTH JIT + Backrun opportunity
    fn analyze_hybrid(&self, tx: &PendingTransaction) -> Option<Opportunity> {
        let intent = tx.decoded_intent.as_ref()?;

        // Must be a reasonably large swap for JIT to be worthwhile
        if intent.amount_in > U256::from(u128::MAX) { return None; }
        let eth_price = {
            let p = self.usd_oracle.get_eth_price_usd();
            if p > 100.0 { p } else { return None; }
        };

        let weth = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
        let usdc = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
        let usdt = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");

        let amount_eth = if intent.token_in == weth {
            intent.amount_in.try_into().unwrap_or(u128::MAX) as f64 / 1e18
        } else if intent.token_in == usdc || intent.token_in == usdt {
            (intent.amount_in.try_into().unwrap_or(u128::MAX) as f64 / 1e6) / eth_price
        } else {
            (intent.amount_in.try_into().unwrap_or(u128::MAX) as f64 / 1e18) / eth_price
        };

        // JIT+Backrun only worthwhile for mid-to-large swaps (> 0.5 ETH)
        if amount_eth < 0.5 || amount_eth > 500.0 {
            return None;
        }

        if intent.path.len() < 2 { return None; }

        // === PART 1: JIT Analysis ===
        // Find a V3 concentrated pool to JIT on
        let jit_pool = self.find_jit_pool(&intent.path)?;
        let gas_price_wei = tx.gas_price
            .map(|g| g.to::<u128>())
            .unwrap_or(30_000_000_000u128);
        let fee_tier = jit_pool.fee;

        let tick_spacing = match fee_tier {
            100 => 1, 200 => 4, 500 => 10, 3000 => 60, 10000 => 200, _ => 60,
        };

        let current_tick = match jit_pool.variant_data_tick() {
            Some(t) => t,
            None => return None,
        };

        let (tick_lower, tick_upper) = calculate_narrow_range(current_tick, tick_spacing);

        let jit_calc = JitOptimalCalculator::new(gas_price_wei, eth_price);
        let (optimal_liquidity, jit_profit_wei, jit_profit_usd) =
            jit_calc.calculate_optimal_jit(
                intent.amount_in.try_into().unwrap_or(u128::MAX),
                fee_tier,
                950_000u64,
                false,
            );

        let jit_profit_usd = if jit_profit_usd > 0.0 {
            jit_profit_usd
        } else {
            (jit_profit_wei as f64 / 1e18) * eth_price
        };

        // === PART 2: Backrun Analysis (post-victim price impact) ===
        let path = if intent.path.len() >= 2 {
            intent.path.clone()
        } else {
            vec![intent.token_in, intent.token_out]
        };

        let impacts = find_impactful_pools(&path, intent.amount_in, eth_price, &self.state);

        let backrun_profit_usd = impacts.iter()
            .filter_map(|impact| {
                sizing::find_optimal_backrun_size(
                    impact, eth_price, &self.state, 0.01, None,
                )
            })
            .map(|r| r.profit_usd)
            .max_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
            .unwrap_or(0.0);

        // === COMBINED PROFITABILITY CHECK ===
        let combined_profit_usd = jit_profit_usd + backrun_profit_usd;
        let (base_fee, priority_fee) = self.gas_oracle.get_fees();
        let gas_price = base_fee + priority_fee;
        // 4-TX bundle: mint(~400k) + victim(skip) + burn(~350k) + backrun(~200k)  950k
        let total_gas: u128 = 950_000;
        let gas_cost_usd = (total_gas * gas_price) as f64 / 1e18 * eth_price;
        let net_profit_usd = combined_profit_usd - gas_cost_usd;

        if net_profit_usd < self.min_profit_usd {
            debug!(
                "HYBRID SKIP: jit={:.2} + backrun={:.2} - gas={:.2} = net={:.2} < min={:.2}",
                jit_profit_usd, backrun_profit_usd, gas_cost_usd, net_profit_usd, self.min_profit_usd
            );
            return None;
        }

        // Only execute hybrid if BOTH components are profitable
        if jit_profit_usd < 0.5 || backrun_profit_usd < 0.01 {
            debug!("HYBRID PARTIAL: jit={:.2} backrun={:.2} — using single strategy instead",
                jit_profit_usd, backrun_profit_usd);
            return None; // Let individual JIT or Backrun strategies handle this
        }

        info!(
            "HYBRID FOUND: JIT={:.2} + Backrun={:.2} = {:.2} (net={:.2} after gas={:.2}) | swap={:.1}ETH",
            jit_profit_usd, backrun_profit_usd, combined_profit_usd, net_profit_usd, gas_cost_usd, amount_eth
        );

        // === BUILD CALLDATA ===
        use crate::executor::nft_positions::{NftPositionEncoder, V3_POSITION_MANAGER};
        use crate::executor::ultra_encoder::UltraContractEncoder;

        let deadline_ts = U256::from(
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() + 300
        );

        let liquidity_u256 = U256::from(optimal_liquidity);
        let (a0, a1) = if jit_pool.token0 == weth {
            (liquidity_u256, U256::ZERO)
        } else if jit_pool.token1 == weth {
            (U256::ZERO, liquidity_u256)
        } else {
            (liquidity_u256 / U256::from(2), liquidity_u256 / U256::from(2))
        };

        // Mint calldata
        let mut mint_t = Vec::new();
        let mut mint_p = Vec::new();
        let mut mint_v = Vec::new();

        if !a0.is_zero() {
            mint_t.push(jit_pool.token0);
            mint_p.push(NftPositionEncoder::encode_approve(jit_pool.token0, V3_POSITION_MANAGER, a0));
            mint_v.push(U256::ZERO);
        }
        if !a1.is_zero() {
            mint_t.push(jit_pool.token1);
            mint_p.push(NftPositionEncoder::encode_approve(jit_pool.token1, V3_POSITION_MANAGER, a1));
            mint_v.push(U256::ZERO);
        }
        mint_t.push(V3_POSITION_MANAGER);
        mint_p.push(NftPositionEncoder::encode_mint(
            jit_pool.token0, jit_pool.token1, fee_tier,
            tick_lower, tick_upper, a0, a1,
            U256::ZERO, U256::ZERO, self.contract_address, deadline_ts,
        ));
        mint_v.push(U256::ZERO);

        let mint_packed = UltraContractEncoder::build_packed_calldata_safe(
            mint_t, mint_p, mint_v,
        ).unwrap_or_default();

        // Burn calldata
        let placeholder_id = U256::ZERO;
        let burn_packed = UltraContractEncoder::build_packed_calldata_safe(
            vec![V3_POSITION_MANAGER, V3_POSITION_MANAGER, V3_POSITION_MANAGER],
            vec![
                NftPositionEncoder::encode_decrease_liquidity(
                    placeholder_id, optimal_liquidity as u128, U256::ZERO, U256::ZERO, deadline_ts,
                ),
                NftPositionEncoder::encode_collect(
                    placeholder_id, self.contract_address, u128::MAX, u128::MAX,
                ),
                NftPositionEncoder::encode_burn(placeholder_id),
            ],
            vec![U256::ZERO, U256::ZERO, U256::ZERO],
        ).unwrap_or_default();

        let net_profit_eth = net_profit_usd / eth_price;
        let net_profit_wei = (net_profit_eth * 1e18) as u128;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();

        Some(Opportunity {
            strategy: StrategyType::JitLiquidity, // Route as JIT (uses 3-TX bundle path)
            expected_profit: U256::from(net_profit_wei),
            gas_cost: U256::from(total_gas) * U256::from(gas_price),
            transactions: vec![tx.clone()],
            target_block: if jit_pool.last_updated_block > 0 {
                jit_pool.last_updated_block + 1
            } else { 1 },
            execution_plan: Some(ExecutionPlan {
                created_at: now,
                strategy_name: "JitBackrunHybrid".to_string(),
                expected_profit: U256::from(net_profit_wei),
                targets: vec![jit_pool.address],
                payloads: vec![alloy::primitives::Bytes::new()],
                values: vec![U256::ZERO],
                flash_loan_amount: None,
            flash_loan_token: None,
            flash_loan_provider: None,
            }),
            mev_success_probability: Some(0.35), // Lower prob for complex 4-TX
            jit_bundle_data: Some(JitBundleData {
                mint_packed_calldata: alloy::primitives::Bytes::from(mint_packed),
                burn_packed_calldata: alloy::primitives::Bytes::from(burn_packed),
                pre_jit_balance: U256::ZERO,
                predicted_token_id: U256::ZERO,
                pool_address: jit_pool.address,
                token0: jit_pool.token0,
                token1: jit_pool.token1,
                fee: fee_tier,
                tick_lower,
                tick_upper,
                liquidity_amount: optimal_liquidity as u128,
                estimated_gas: total_gas as u64,
            }),
            sandwich_bundle_data: None,
        })
    }

    /// Find best V3 concentrated pool along the swap path for JIT
    fn find_jit_pool(&self, path: &[Address]) -> Option<JitPoolInfo> {
        let mut best: Option<(JitPoolInfo, u128)> = None;

        for i in 0..path.len().saturating_sub(1) {
            let token_a = path[i];
            let token_b = path[i + 1];

            for entry in self.state.pools.iter() {
                let pool = entry.value();

                let pair_match = (pool.token0 == token_a && pool.token1 == token_b)
                    || (pool.token0 == token_b && pool.token1 == token_a);
                if !pair_match { continue; }
                if self.state.is_pool_blacklisted(&pool.address) { continue; }

                // Only V3 concentrated liquidity pools
                if let PoolVariant::UniswapV3(ref v3) = pool.variant {
                    if v3.liquidity == 0 || v3.sqrt_price_x96.is_zero() { continue; }

                    let info = JitPoolInfo {
                        address: pool.address,
                        token0: pool.token0,
                        token1: pool.token1,
                        fee: v3.fee,
                        last_updated_block: pool.last_updated_block,
                        variant_data_tick: v3.tick,
                    };

                    match &best {
                        None => best = Some((info, v3.liquidity)),
                        Some((_, best_liq)) => {
                            if v3.liquidity > *best_liq {
                                best = Some((info, v3.liquidity));
                            }
                        }
                    }
                }
            }
        }

        best.map(|(info, _)| info)
    }
}

/// Minimal pool info for JIT calculations
struct JitPoolInfo {
    address: Address,
    token0: Address,
    token1: Address,
    fee: u32,
    last_updated_block: u64,
    variant_data_tick: i32,
}

impl JitPoolInfo {
    fn variant_data_tick(&self) -> Option<i32> {
        Some(self.variant_data_tick)
    }
}

#[async_trait]
impl Strategy for JitBackrunHybrid {
    fn name(&self) -> &str { "JitBackrunHybrid" }

    async fn process_event(&self, _event: &crate::collector::CollectorEvent) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(self.analyze_hybrid(tx))
    }

    async fn analyze_pools(&self, _pools: &[crate::types::PoolState]) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    fn min_profit(&self) -> f64 { self.min_profit_usd }

    fn priority(&self) -> u8 { 9 } // Highest priority — most profitable composite

    async fn estimate_gas_cost(&self, _opp: &Opportunity) -> Result<u64> {
        Ok(950_000) // 4-TX bundle: mint + victim + burn + backrun
    }
}
