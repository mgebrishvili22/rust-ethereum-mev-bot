use alloy::primitives::{Address, Bytes, U256};
use alloy::sol_types::SolCall;
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, info};

use crate::collector::CollectorEvent;
use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::types::{ExecutionPlan, Opportunity, PendingTransaction, PoolState, StrategyType};

pub struct PoolSkimmingStrategy {
    state: Arc<State>,
    usd_oracle: Arc<UsdOracle>,
    gas_oracle: Arc<GasOracle>,
    min_profit_usd: f64,
    contract_address: Address,
}

impl PoolSkimmingStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        info!(
            " Pool Skimming strategy initialized with min_profit: ${:.2}",
            min_profit_usd
        );
        Self {
            state,
            usd_oracle,
            gas_oracle,
            min_profit_usd,
            contract_address,
        }
    }

    /// Check if pool has significant reserve imbalance
    fn has_reserve_imbalance(&self, pool: &PoolState) -> bool {
        let reserve0: f64 = pool.reserve0.to::<u128>() as f64;
        let reserve1: f64 = pool.reserve1.to::<u128>() as f64;

        if reserve0 == 0.0 || reserve1 == 0.0 {
            return false;
        }

        let ratio = (reserve0 / reserve1).max(reserve1 / reserve0);
        // If ratio > 100:1, there might be excess tokens to skim
        ratio > 100.0
    }

    /// Estimate profit from skimming (simplified)
    async fn estimate_skim_profit(&self, pool: &PoolState) -> Result<f64> {
        let smaller_reserve = pool.reserve0.min(pool.reserve1);

        // If smaller reserve is < 0.5 ETH equivalent, check for skim profit
        let dust_amount = if smaller_reserve < U256::from(500_000_000_000_000_000u64) {
            smaller_reserve.to::<u128>() as f64 / 1e18
        } else {
            return Ok(0.0);
        };

        // Convert to USD
        let eth_price = self.usd_oracle.get_eth_price_usd();
        Ok(dust_amount * eth_price)
    }
}

#[async_trait]
impl Strategy for PoolSkimmingStrategy {
    fn name(&self) -> &str {
        "PoolSkimming"
    }

    fn priority(&self) -> u8 {
        5
    }

    fn min_profit(&self) -> f64 {
        self.min_profit_usd
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PoolUpdate(update) => {
                let pool = match self.state.pools.get(&update.address) {
                    Some(p) => p,
                    None => return Ok(None),
                };
                let (r0, r1) = pool.get_virtual_reserves();
                let pool_addr = pool.address;
                let token0 = pool.token0;
                let token1 = pool.token1;
                drop(pool);
                if r0 == 0 || r1 == 0 { return Ok(None); }
                // V18: Only skim WETH pairs (profit extracted in WETH)
                let weth_addr: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2".parse().unwrap();
                if token0 != weth_addr && token1 != weth_addr { return Ok(None); }
                let (r0f, r1f) = (r0 as f64, r1 as f64);
                let ratio = (r0f / r1f).max(r1f / r0f);
                if ratio < 1000.0 { return Ok(None); }
                let smaller = r0.min(r1) as f64 / 1e18;
                if smaller > 0.1 || smaller < 0.0001 { return Ok(None); }
                let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
                let profit_usd = smaller * eth_price;
                if profit_usd < self.min_profit_usd { return Ok(None); }
                if profit_usd > 5000.0 { return Ok(None); } // sanity cap
                info!("SKIM: pool={:?} ratio={:.0} dust={:.4}ETH profit=${:.2} t0={:?} t1={:?}", pool_addr, ratio, smaller, profit_usd, token0, token1);
                let profit_eth_wei = U256::from(((profit_usd / eth_price) * 1e18) as u128);
                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_cost_wei = U256::from(150_000u128 * (base_fee + prio));
                // V18: skim(contract) + sync() with minimal flash loan
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                Ok(Some(Opportunity {
                    strategy: StrategyType::PoolSkimming,
                    expected_profit: profit_eth_wei,
                    gas_cost: gas_cost_wei,
                    transactions: vec![],
                    target_block: 0, // V21: fixed by main.rs centralized fallback
                    execution_plan: Some(ExecutionPlan {
                        created_at: now,
                        strategy_name: "PoolSkimming".to_string(),
                        expected_profit: profit_eth_wei,
                        targets: vec![pool_addr, pool_addr],
                        payloads: vec![
                            encode_skim_call(self.contract_address),
                            encode_sync_call(),
                        ],
                        values: vec![U256::ZERO, U256::ZERO],
                        flash_loan_amount: Some(U256::from(1u64)),
                        flash_loan_token: Some(weth_addr),
            flash_loan_provider: None,
                    }),
                    mev_success_probability: Some(0.3),
                    jit_bundle_data: None,
            sandwich_bundle_data: None,
                }))
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn analyze_pools(&self, pools: &[PoolState]) -> Result<Option<Opportunity>> {
        // Scan for pools with reserve imbalances
        for pool in pools {
            if !self.has_reserve_imbalance(pool) {
                continue;
            }

            let profit_usd = self.estimate_skim_profit(pool).await?;

            if profit_usd > self.min_profit_usd {
                debug!(
                    " Found skimmable pool: {} with ${:.2} profit",
                    pool.address, profit_usd
                );

                let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
                let profit_eth_wei = U256::from(((profit_usd / eth_price) * 1e18) as u128);
                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_cost_wei = U256::from(150_000u128 * (base_fee + prio));

                // Create execution plan with skim() calldata
                let execution_plan = ExecutionPlan {
                    created_at: 0,
                    strategy_name: "PoolSkimming".to_string(),
                    expected_profit: profit_eth_wei,
                    targets: vec![pool.address],
                    payloads: vec![encode_skim_call(self.contract_address)],
                    values: vec![U256::ZERO],
                    flash_loan_amount: None,
                    flash_loan_token: None,
            flash_loan_provider: None,
                };

                return Ok(Some(Opportunity {
                    strategy: StrategyType::PoolSkimming,
                    expected_profit: profit_eth_wei,
                    gas_cost: gas_cost_wei,
                    transactions: vec![],
                    target_block: 0, // V21: fixed by main.rs centralized fallback
                    execution_plan: Some(execution_plan),
                    mev_success_probability: None,
                    jit_bundle_data: None,
            sandwich_bundle_data: None,
                }));
            }
        }

        Ok(None)
    }

    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> {
        Ok(150_000)
    }
}

/// Helper to encode skim() call
fn encode_skim_call(to: Address) -> Bytes {
    alloy::sol! {
        function skim(address to) external;
    }
    let call = skimCall { to };
    Bytes::from(call.abi_encode())
}

/// Helper to encode sync() call - updates pair reserves to match balances
fn encode_sync_call() -> Bytes {
    alloy::sol! {
        function sync() external;
    }
    let call = syncCall {};
    Bytes::from(call.abi_encode())
}


