//! JIT (Just-In-Time) Liquidity Strategy
//! Add liquidity right before a large swap, earn fees, remove after
//! This is how top MEV bots make millions!

use alloy::primitives::{Address, Bytes, U256, address, Uint, Signed};
use alloy::sol;
use alloy::sol_types::SolCall;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use async_trait::async_trait;
use anyhow::Result;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{debug, info};
use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::pricing::jit_ticks::calculate_narrow_range;
use crate::state::State;
use crate::state::pool::PoolVariant;
use crate::strategies::traits::Strategy;
use crate::opportunity_engine::SignalCategory;
use crate::types::{Opportunity, PendingTransaction, PoolState, StrategyType, ExecutionPlan, JitBundleData, GasCostUnit};
use crate::collector::CollectorEvent;
use crate::executor::ultra_encoder::UltraContractEncoder;

const V3_POSITION_MANAGER: Address = address!("C36442b4a4522E871399CD717aBDD847Ab11FE88");

struct V3PoolInfo {
    address: Address,
    token0: Address,
    token1: Address,
    fee: u32,
    current_tick: i32,
    liquidity: u128,
    sqrt_price_x96: U256,
    last_updated_block: u64,
}

alloy::sol! {
    #[derive(Debug, Serialize, Deserialize)]
    struct MintParams {
        address token0;
        address token1;
        uint24 fee;
        int24 tickLower;
        int24 tickUpper;
        uint256 amount0Desired;
        uint256 amount1Desired;
        uint256 amount0Min;
        uint256 amount1Min;
        address recipient;
        uint256 deadline;
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct DecreaseLiquidityParams {
        uint256 tokenId;
        uint128 liquidity;
        uint256 amount0Min;
        uint256 amount1Min;
        uint256 deadline;
    }

    #[derive(Debug, Serialize, Deserialize)]
    struct CollectParams {
        uint256 tokenId;
        address recipient;
        uint128 amount0Max;
        uint128 amount1Max;
    }

    function mint(MintParams calldata params) external returns (uint256 tokenId, uint128 liquidity, uint256 amount0, uint256 amount1);
    function multicall(bytes[] calldata data) external returns (bytes[] memory results);
}

pub struct RealJitLiquidityStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    min_profit_usd: f64,
    contract_address: Address,
    min_swap_eth: f64,
    max_swap_eth: f64,
    dry_run: bool, // V37 AUDIT: Dry-run by default until fully proven
}

impl RealJitLiquidityStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        Self {
            state,
            gas_oracle,
            usd_oracle,
            min_profit_usd,
            contract_address,
            min_swap_eth: 0.1,
            max_swap_eth: 500.0,
            dry_run: true,
        }
    }

    fn analyze_for_jit(&self, tx: &PendingTransaction) -> Option<Opportunity> {
        let intent = tx.decoded_intent.as_ref()?;
        if intent.path.len() < 2 { return None; }

        let eth_price = self.usd_oracle.get_eth_price_usd();
        if eth_price < 100.0 { return None; }

        let amount_in_u128 = if intent.amount_in > U256::from(u128::MAX) { u128::MAX } else { intent.amount_in.to::<u128>() };
        let amount_eth = if intent.token_in == WETH {
            amount_in_u128 as f64 / 1e18
        } else if intent.token_in == USDC || intent.token_in == USDT {
            (amount_in_u128 as f64 / 1e6) / eth_price
        } else {
            (amount_in_u128 as f64 / 1e18) / eth_price
        };

        if amount_eth < self.min_swap_eth || amount_eth > self.max_swap_eth {
            return None;
        }

        let pool_info = self.find_best_v3_pool(&intent.path)?;
        let tick_spacing = fee_to_tick_spacing(pool_info.fee);
        let (tick_lower, tick_upper) = calculate_narrow_range(pool_info.current_tick, tick_spacing);

        let jit_gas: u64 = 600_000;
        let (base_fee, priority_fee) = self.gas_oracle.get_fees();
        let gas_price = base_fee
            .saturating_add(base_fee / 8)
            .saturating_add(1)
            .saturating_add(priority_fee);
        let gas_cost_wei = jit_gas as u128 * gas_price;
        let gas_cost_usd = (gas_cost_wei as f64 / 1e18) * eth_price;

        let fee_earned_eth = amount_eth * (pool_info.fee as f64 / 1_000_000.0);
        let our_share_pct = self.estimate_fee_share(pool_info.liquidity, amount_eth);
        let our_fee_eth = fee_earned_eth * our_share_pct;
        let our_fee_usd = our_fee_eth * eth_price;

        let net_profit_usd = our_fee_usd - gas_cost_usd;
        let minimum_net_profit_usd = crate::pricing::profit::effective_min_net_profit_usd(self.min_profit_usd);
        if net_profit_usd < minimum_net_profit_usd {
            return None;
        }

        let gross_profit_wei = ((our_fee_usd / eth_price) * 1e18) as u128;
        let deadline_ts = U256::from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() + 300);
        let liquidity_eth = amount_eth * 5.0;
        let liquidity_wei = (liquidity_eth * 1e18) as u128;

        let (amount0, amount1) = if pool_info.token0 == WETH {
            (U256::from(liquidity_wei), U256::ZERO)
        } else if pool_info.token1 == WETH {
            (U256::ZERO, U256::from(liquidity_wei))
        } else {
            let half = U256::from(liquidity_wei / 2);
            (half, half)
        };

        let mut mint_targets = Vec::new();
        let mut mint_payloads = Vec::new();
        let mut mint_values = Vec::new();

        if !amount0.is_zero() {
            mint_targets.push(pool_info.token0);
            mint_payloads.push(UltraContractEncoder::encode_erc20_approve(pool_info.token0, V3_POSITION_MANAGER, amount0));
            mint_values.push(U256::ZERO);
        }
        if !amount1.is_zero() {
            mint_targets.push(pool_info.token1);
            mint_payloads.push(UltraContractEncoder::encode_erc20_approve(pool_info.token1, V3_POSITION_MANAGER, amount1));
            mint_values.push(U256::ZERO);
        }

        let mint_params = MintParams {
            token0: pool_info.token0,
            token1: pool_info.token1,
            fee: Uint::<24, 1>::from(pool_info.fee),
            tickLower: Signed::<24, 1>::from_raw(Uint::<24, 1>::from(tick_lower as u32)),
            tickUpper: Signed::<24, 1>::from_raw(Uint::<24, 1>::from(tick_upper as u32)),
            amount0Desired: amount0,
            amount1Desired: amount1,
            amount0Min: U256::ZERO,
            amount1Min: U256::ZERO,
            recipient: self.contract_address,
            deadline: deadline_ts,
        };
        
        let mint_call = mintCall { params: mint_params };
        
        mint_targets.push(V3_POSITION_MANAGER);
        mint_payloads.push(Bytes::from(mint_call.abi_encode()));
        mint_values.push(U256::ZERO);

        let mint_packed = UltraContractEncoder::build_packed_calldata_safe(mint_targets, mint_payloads, mint_values).unwrap_or_default();
        let burn_packed = Vec::new(); 

        if self.dry_run {
            info!("[JIT-DRY-RUN] Found opportunity: profit=${:.2} pool={:?}", net_profit_usd, pool_info.address);
            return None; 
        }

        Some(Opportunity {
            strategy: StrategyType::JitLiquidity,
            expected_profit: U256::from(gross_profit_wei),
            gas_cost: U256::from(jit_gas),
            gas_cost_unit: GasCostUnit::GasUnits,
            transactions: vec![tx.clone()],
            target_block: pool_info.last_updated_block.saturating_add(1),
            execution_plan: Some(ExecutionPlan {
                created_at: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
                strategy_name: "RealJitLiquidityV3".to_string(),
                expected_profit: U256::from(gross_profit_wei),
                targets: vec![pool_info.address],
                payloads: vec![alloy::primitives::Bytes::new()],
                values: vec![U256::ZERO],
                flash_loan_amount: Some(U256::from(liquidity_wei)),
                flash_loan_token: Some(if pool_info.token0 == WETH { pool_info.token0 } else { pool_info.token1 }),
                flash_loan_provider: Some("Balancer".to_string()),
                token_path: vec![pool_info.token0, pool_info.token1],
            }),
            mev_success_probability: Some(0.45),
            jit_bundle_data: Some(JitBundleData {
                victim_tx: tx.raw_tx.clone().unwrap_or_default(),
                mint_payload: Bytes::from(mint_packed),
                burn_payload: Bytes::from(burn_packed),
            }),
            sandwich_bundle_data: None,
        })
    }

    fn find_best_v3_pool(&self, path: &[Address]) -> Option<V3PoolInfo> {
        let mut best: Option<(V3PoolInfo, u128)> = None;
        for i in 0..path.len().saturating_sub(1) {
            let token_a = path[i];
            let token_b = path[i + 1];
            for entry in self.state.pools.iter() {
                let pool: &crate::state::pool::Pool = entry.value();
                let pair_match = (pool.token0 == token_a && pool.token1 == token_b) || (pool.token0 == token_b && pool.token1 == token_a);
                if !pair_match { continue; }
                if let PoolVariant::UniswapV3(ref v3) = pool.variant {
                    let info = V3PoolInfo {
                        address: pool.address,
                        token0: pool.token0,
                        token1: pool.token1,
                        fee: v3.fee,
                        current_tick: v3.tick,
                        liquidity: v3.liquidity,
                        sqrt_price_x96: v3.sqrt_price_x96,
                        last_updated_block: pool.last_updated_block,
                    };
                    if let Some((_, best_liq)) = &best {
                        if v3.liquidity > *best_liq { best = Some((info, v3.liquidity)); }
                    } else {
                        best = Some((info, v3.liquidity));
                    }
                }
            }
        }
        best.map(|(info, _)| info)
    }

    fn estimate_fee_share(&self, existing_liquidity: u128, swap_eth: f64) -> f64 {
        let our_liq = swap_eth * 5.0 * 1e18;
        let existing = existing_liquidity as f64;
        if existing < 1.0 { return 0.95; }
        let share = our_liq / (existing + our_liq);
        share.max(0.05).min(0.95)
    }
}

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");

fn fee_to_tick_spacing(fee: u32) -> i32 {
    match fee {
        100 => 1,
        200 => 4,
        500 => 10,
        3000 => 60,
        10000 => 200,
        _ => 60,
    }
}

#[async_trait]
impl Strategy for RealJitLiquidityStrategy {
    fn name(&self) -> &str {
        "RealJitLiquidityV3"
    }

    fn priority(&self) -> u8 {
        8
    }

    fn min_profit(&self) -> f64 {
        self.min_profit_usd
    }

    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PendingTx]
    }

    async fn process_event(&self, _event: &CollectorEvent) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(self.analyze_for_jit(tx))
    }

    async fn analyze_pools(&self, pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn estimate_gas_cost(&self, _opp: &Opportunity) -> Result<u64> {
        Ok(600_000)
    }
}
