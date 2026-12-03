//! Multi-Block MEV Strategy — Strategy trait wrapper for MultiBlockPlanner.
//!
//! Detects multi-block MEV opportunities (JIT liquidity across blocks,
//! lending rate arbitrage, oracle-update → liquidation chains) and
//! produces per-block execution plans using the underlying planner.

use alloy::primitives::{Address, U256};
use async_trait::async_trait;
use anyhow::Result;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::{debug, info};

use crate::collector::CollectorEvent;
use crate::opportunity_engine::SignalCategory;
use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::state::State;
use crate::strategies::multi_block::{MultiBlockPlanner, MAX_BLOCK_HORIZON};
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, Opportunity, PendingTransaction, PoolState, StrategyType};

const GAS_ESTIMATE: u64 = 500_000;
const WETH: &str = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2";

/// Min liquidity threshold below which JIT multi-block is viable
const MIN_SWAP_VALUE_USD: f64 = 10_000.0;
/// Min tick range for concentrated liquidity position
const JIT_TICK_RANGE: i32 = 60;

/// Multi-Block MEV Strategy (wraps MultiBlockPlanner)
pub struct MultiBlockStrategy {
    state: Arc<State>,
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    contract_address: Address,
    min_profit_usd: f64,
    planner: Arc<Mutex<MultiBlockPlanner>>,
}

impl MultiBlockStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        // 5 concurrent plans, 10 ETH max capital
        let capital = U256::from(10u64) * U256::from(10u64).pow(U256::from(18u64));
        let planner = MultiBlockPlanner::new(5, capital);

        info!("   MultiBlock strategy initialized (min_profit: ${:.2})", min_profit_usd);

        Self {
            state,
            gas_oracle,
            usd_oracle,
            contract_address,
            min_profit_usd,
            planner: Arc::new(Mutex::new(planner)),
        }
    }

    /// Detect pending large swaps that could be exploited with multi-block JIT
    async fn detect_jit_opportunity(&self, tx: &PendingTransaction) -> Option<Opportunity> {
        let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
        let weth: Address = WETH.parse().ok()?;

        // Decode swap intent from the pending tx
        let intent = tx.decoded_intent.as_ref()?;

        let swap_value_usd = if intent.token_in == weth {
            intent.amount_in.to::<u128>() as f64 / 1e18 * eth_price
        } else if intent.token_out == weth {
            intent.min_amount_out.to::<u128>() as f64 / 1e18 * eth_price
        } else {
            return None;
        };

        if swap_value_usd < MIN_SWAP_VALUE_USD { return None; }

        // Find the target pool for this swap
        // Phase 2: Use pool_graph for O(k) pair lookup instead of O(n) scan
        let pool_addr = {
            let graph = self.state.pool_graph.read();
            let candidates = graph.pools_for_pair(&intent.token_in, &intent.token_out);
            candidates.into_iter().next().unwrap_or(Address::ZERO)
        };
        if pool_addr == Address::ZERO { return None; }

        // Estimate profit from JIT liquidity provision
        // The swap fee earned ≈ swap_value * fee_tier
        // For concentrated range, this is amplified by liquidity concentration
        let fee_earned_usd = swap_value_usd * 0.003 * 10.0; // 30bps fee * ~10x concentration
        let (base_fee, prio) = self.gas_oracle.get_fees();
        let gas_price = base_fee + prio;
        let gas_cost_eth = (GAS_ESTIMATE as u128 * 2 * gas_price) as f64 / 1e18; // 2 txs (mint + burn)
        let gas_cost_usd = gas_cost_eth * eth_price;
        let net_profit_usd = fee_earned_usd - gas_cost_usd;

        if net_profit_usd < self.min_profit_usd { return None; }
        if net_profit_usd > 100_000.0 { return None; }

        // Plan via planner
        let current_block = self.state.latest_block.load(Ordering::Relaxed);
        let liquidity_amount = U256::from((swap_value_usd / eth_price * 2.0 * 1e18) as u128);
        let expected_profit = U256::from((net_profit_usd / eth_price * 1e18) as u128);

        let plan = {
            let planner = self.planner.lock().await;
            planner.plan_jit_multi_block(
                pool_addr,
                -JIT_TICK_RANGE,
                JIT_TICK_RANGE,
                liquidity_amount,
                current_block + 1,
                expected_profit,
            )?
        };

        // Register the plan
        {
            let mut planner = self.planner.lock().await;
            planner.add_plan(plan.clone()).ok()?;
        }

        info!("MULTIBLOCK-JIT: swap=${:.0} fee_earned=${:.2} profit=${:.2} blocks={}",
            swap_value_usd, fee_earned_usd, net_profit_usd, MAX_BLOCK_HORIZON);

        // Return the first block's action as opportunity
        let first_actions = plan.actions.iter()
            .filter(|a| a.block_offset == 0)
            .collect::<Vec<_>>();

        if first_actions.is_empty() { return None; }

        let targets: Vec<Address> = first_actions.iter().map(|a| a.target).collect();
        let payloads = first_actions.iter().map(|a| a.calldata.clone()).collect();
        let values: Vec<U256> = first_actions.iter().map(|a| a.value).collect();

        Some(Opportunity {
            strategy: StrategyType::MultiBlockMev,
            expected_profit: plan.expected_profit,
            gas_cost: U256::from(GAS_ESTIMATE as u128 * gas_price),
            transactions: vec![],
            target_block: current_block + 1,
            execution_plan: Some(ExecutionPlan {
                created_at: current_timestamp(),
                strategy_name: "MultiBlock-JIT".to_string(),
                expected_profit: plan.expected_profit,
                targets,
                payloads,
                values,
                flash_loan_amount: Some(liquidity_amount),
                flash_loan_token: Some("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap_or(Address::ZERO)),
            flash_loan_provider: None,
            }),
            // V45: Dynamic success probability based on gas competition
            mev_success_probability: {
                let (base_fee, _) = self.gas_oracle.get_fees();
                let gas_gwei = base_fee as f64 / 1e9;
                let base_prob: f64 = 0.35;
                let competition_factor: f64 = if gas_gwei > 100.0 { 0.3 }
                    else if gas_gwei > 50.0 { 0.5 }
                    else if gas_gwei > 20.0 { 0.7 }
                    else { 1.0 };
                Some((base_prob * competition_factor).clamp(0.05, 0.50))
            },
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        })
    }
}

fn current_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[async_trait]
impl Strategy for MultiBlockStrategy {
    fn name(&self) -> &str { "MultiBlock" }
    fn priority(&self) -> u8 { 3 } // Lower priority — more speculative
    fn min_profit(&self) -> f64 { self.min_profit_usd }
    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::NewBlock, SignalCategory::PendingTx]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::NewBlock(header) => {
                info!("MULTIBLOCK: process_event(NewBlock)");
                let block_number = header.number;
                // Finalize expired plans
                let mut planner = self.planner.lock().await;
                planner.on_block_finalized(block_number);

                // Check if any pending plan has actions for this block
                let actions = planner.get_current_block_actions(block_number);
                if actions.is_empty() {
                    return Ok(None);
                }

                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_price = base_fee + prio;

                let targets: Vec<Address> = actions.iter().map(|a| a.target).collect();
                let payloads = actions.iter().map(|a| a.calldata.clone()).collect();
                let values: Vec<U256> = actions.iter().map(|a| a.value).collect();

                debug!("MULTIBLOCK: executing {} actions at block {}", targets.len(), block_number);

                Ok(Some(Opportunity {
                    strategy: StrategyType::MultiBlockMev,
                    expected_profit: U256::ZERO, // Profit realized at final block
                    gas_cost: U256::from(GAS_ESTIMATE as u128 * gas_price),
                    transactions: vec![],
                    target_block: block_number,
                    execution_plan: Some(ExecutionPlan {
                        created_at: current_timestamp(),
                        strategy_name: "MultiBlock-Execute".to_string(),
                        expected_profit: U256::ZERO,
                        targets,
                        payloads,
                        values,
                        flash_loan_amount: None,
                        flash_loan_token: Some("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap_or(Address::ZERO)),
            flash_loan_provider: None,
                    }),
                    // V45: Dynamic success probability based on gas competition
                    mev_success_probability: {
                        let gas_gwei = gas_price as f64 / 1e9;
                        let base_prob: f64 = 0.40;
                        let competition_factor: f64 = if gas_gwei > 100.0 { 0.3 }
                            else if gas_gwei > 50.0 { 0.5 }
                            else if gas_gwei > 20.0 { 0.7 }
                            else { 1.0 };
                        Some((base_prob * competition_factor).clamp(0.05, 0.55))
                    },
                    jit_bundle_data: None,
            sandwich_bundle_data: None,
                }))
            }
            // V45: Forward PendingTx to JIT detection (main loop only calls process_event)
            CollectorEvent::PendingTx(tx) => {
                Ok(self.detect_jit_opportunity(tx).await)
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(self.detect_jit_opportunity(tx).await)
    }

    async fn analyze_pools(&self, _pools: &[PoolState]) -> Result<Option<Opportunity>> {
        Ok(None) // Multi-block is tx-driven
    }

    async fn estimate_gas_cost(&self, _: &Opportunity) -> Result<u64> {
        Ok(GAS_ESTIMATE)
    }
}
