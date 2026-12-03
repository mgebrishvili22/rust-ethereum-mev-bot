//! GHO Stablecoin Arbitrage - Aave Collector Strategy
//! Like we saw: AAVE Collector V2 -> GnosisSafeProxy -> profit

use alloy::primitives::{Address, Bytes, U256, address};
use std::sync::Arc;
use tokio::sync::RwLock;
use async_trait::async_trait;
use anyhow::Result;
use tracing::{debug, info};

use crate::collector::CollectorEvent;
use crate::pricing::gas::GasOracle;
use crate::pricing::oracle::UsdOracle;
use crate::state::State;
use crate::strategies::traits::Strategy;
use crate::opportunity_engine::SignalCategory;
use crate::types::{ExecutionPlan, Opportunity, PendingTransaction, PoolState, StrategyType, GasCostUnit};

pub const AAVE_COLLECTOR_V2: &str = "0x464C71f6c2F760DdA6093dCB91C24c39e5d6e18c";
pub const GHO_TOKEN: &str = "0x40D16FC0246aD3160Ccc09B8D0D3A2cD28aE6C2f";
pub const AAVE_POOL_V3: &str = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";

#[derive(Debug, Clone)]
pub struct GhoOpportunity {
    pub gho_amount: U256,
    pub collateral_token: Address,
    pub profit_eth: U256,
    pub steps: Vec<GhoStep>,
}

#[derive(Debug, Clone)]
pub enum GhoStep {
    MintGho { amount: U256 },
    BurnGho { amount: U256 },
    SwapGho { to_token: Address, amount: U256 },
    RepayDebt { amount: U256 },
    WithdrawCollateral { token: Address, amount: U256 },
}

pub struct GhoArbitrage {
    aave_collector: Address,
    gho_token: Address,
    aave_pool: Address,
    stats: RwLock<GhoStats>,
}

#[derive(Debug, Clone, Default)]
pub struct GhoStats {
    pub opportunities_found: u64,
    pub executed: u64,
    pub total_profit: U256,
}

impl GhoArbitrage {
    pub fn new() -> Self {
        Self {
            aave_collector: AAVE_COLLECTOR_V2.parse().unwrap_or(Address::ZERO),
            gho_token: GHO_TOKEN.parse().unwrap_or(Address::ZERO),
            aave_pool: AAVE_POOL_V3.parse().unwrap_or(Address::ZERO),
            stats: RwLock::new(GhoStats::default()),
        }
    }

    /// Check for GHO arbitrage opportunity
    pub async fn find_opportunity(
        &self,
        gho_price_usd: f64,
        target_price: f64,
    ) -> Option<GhoOpportunity> {
        // GHO should be $1. If it depegs, arbitrage exists
        let deviation = (gho_price_usd - target_price).abs();

        if deviation > 0.005 {
            // >0.5% deviation
            self.stats.write().await.opportunities_found += 1;

            let amount = U256::from(10_000_000_000_000_000_000_000u128); // 10k GHO
            let profit = U256::from((deviation * 10000.0 * 1e18) as u128); 

            let steps = if gho_price_usd < target_price {
                // GHO is cheap - buy GHO, repay debt
                vec![
                    GhoStep::SwapGho {
                        to_token: self.gho_token,
                        amount,
                    },
                    GhoStep::RepayDebt { amount },
                ]
            } else {
                // GHO is expensive - mint GHO, sell it
                vec![
                    GhoStep::MintGho { amount },
                    GhoStep::SwapGho {
                        to_token: Address::ZERO,
                        amount,
                    }, // to USDC
                ]
            };

            return Some(GhoOpportunity {
                gho_amount: amount,
                collateral_token: Address::ZERO,
                profit_eth: profit,
                steps,
            });
        }
        None
    }

    pub fn encode_mint_gho(&self, amount: U256) -> Bytes {
        let mut data = Vec::with_capacity(164);
        data.extend_from_slice(&[0xa4, 0x15, 0xbc, 0xad]); 
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(self.gho_token.as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(2u64).to_be_bytes::<32>()); 
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); 
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(self.aave_collector.as_slice()); 
        Bytes::from(data)
    }

    pub fn encode_repay_gho(&self, amount: U256) -> Bytes {
        let mut data = Vec::with_capacity(164);
        data.extend_from_slice(&[0x57, 0x3e, 0xad, 0x4c]); 
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(self.gho_token.as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(2u64).to_be_bytes::<32>()); 
        data.extend_from_slice(&[0u8; 12]);
        data.extend_from_slice(self.aave_collector.as_slice());
        Bytes::from(data)
    }

    pub async fn record_execution(&self, profit: U256) {
        let mut stats = self.stats.write().await;
        stats.executed += 1;
        stats.total_profit += profit;
    }

    pub fn gho_token(&self) -> Address {
        self.gho_token
    }
    pub fn aave_pool(&self) -> Address {
        self.aave_pool
    }
    pub async fn stats(&self) -> GhoStats {
        self.stats.read().await.clone()
    }
}


/// Strategy wrapper for GhoArbitrage that implements the Strategy trait
pub struct GhoArbStrategy {
    inner: GhoArbitrage,
    state: Arc<State>,
    #[allow(dead_code)]
    gas_oracle: Arc<GasOracle>,
    usd_oracle: Arc<UsdOracle>,
    min_profit_usd: f64,
    contract_address: Address,
}

impl GhoArbStrategy {
    pub fn new(
        min_profit_usd: f64,
        state: Arc<State>,
        gas_oracle: Arc<GasOracle>,
        usd_oracle: Arc<UsdOracle>,
        contract_address: Address,
    ) -> Self {
        info!("   GHO Arbitrage strategy initialized (min_profit: ${:.2})", min_profit_usd);
        Self {
            inner: GhoArbitrage::new(),
            state,
            gas_oracle,
            usd_oracle,
            min_profit_usd,
            contract_address,
        }
    }
}

/// GHO/USDC UniswapV3 pool for price discovery
const GHO_USDC_POOL: Address = address!("153E23F05e13b51688CFb1507a0EACbA0BF1B5A1");

fn current_timestamp_gho() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[async_trait]
impl Strategy for GhoArbStrategy {
    fn name(&self) -> &str {
        "GhoArbitrage"
    }

    fn priority(&self) -> u8 {
        6 
    }

    fn min_profit(&self) -> f64 {
        self.min_profit_usd
    }

    fn signal_categories(&self) -> Vec<SignalCategory> {
        vec![SignalCategory::PoolUpdate]
    }

    async fn process_event(&self, event: &CollectorEvent) -> Result<Option<Opportunity>> {
        match event {
            CollectorEvent::PoolUpdate(update) => {
                if update.address == GHO_USDC_POOL {
                    if let Some(pool) = self.state.get_pool(&update.address) {
                        let (r0, r1) = pool.get_virtual_reserves();
                        if r0 > 0 && r1 > 0 {
                            let gho_price = (r1 as f64 / 1e6) / (r0 as f64 / 1e18);
                            return self.check_gho_opportunity(gho_price).await;
                        }
                    }
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    async fn analyze_transaction(&self, _tx: &PendingTransaction) -> Result<Option<Opportunity>> {
        Ok(None)
    }

    async fn analyze_pools(&self, pools: &[PoolState]) -> Result<Option<Opportunity>> {
        let gho_token: Address = GHO_TOKEN.parse().unwrap_or(Address::ZERO);

        for pool in pools {
            if pool.token0 == gho_token || pool.token1 == gho_token {
                let r0 = pool.reserve0;
                let r1 = pool.reserve1;
                if r0 == 0 || r1 == 0 { continue; }

                let gho_price = if pool.token0 == gho_token {
                    r1 as f64 / r0 as f64
                } else {
                    r0 as f64 / r1 as f64
                };

                if let Ok(Some(opp)) = self.check_gho_opportunity(gho_price).await {
                    return Ok(Some(opp));
                }
            }
        }
        Ok(None)
    }

    async fn estimate_gas_cost(&self, _opportunity: &Opportunity) -> Result<u64> {
        Ok(350_000) 
    }
}

impl GhoArbStrategy {
    async fn check_gho_opportunity(&self, gho_price_usd: f64) -> Result<Option<Opportunity>> {
        if let Some(opp) = self.inner.find_opportunity(gho_price_usd, 1.0).await {
            let eth_price = self.usd_oracle.get_eth_price_usd().max(500.0);
            let profit_usd = opp.profit_eth.to::<u128>() as f64 / 1e18;
            let profit_eth_val = profit_usd / eth_price;

            if profit_usd >= self.min_profit_usd {
                let deviation_pct = (gho_price_usd - 1.0).abs() * 100.0;
                debug!(
                    "GHO depeg detected: ${:.4} ({:.2}% off peg), profit=${:.2}",
                    gho_price_usd, deviation_pct, profit_usd
                );

                let mut targets = Vec::new();
                let mut payloads = Vec::new();
                let mut values = Vec::new();
                let aave_pool = self.inner.aave_pool();

                for step in &opp.steps {
                    match step {
                        GhoStep::MintGho { amount } => {
                            targets.push(aave_pool);
                            payloads.push(self.inner.encode_mint_gho(*amount));
                            values.push(U256::ZERO);
                        }
                        GhoStep::RepayDebt { amount } => {
                            targets.push(aave_pool);
                            payloads.push(self.inner.encode_repay_gho(*amount));
                            values.push(U256::ZERO);
                        }
                        GhoStep::SwapGho { to_token: _, amount: _ } => {
                            targets.push(self.contract_address);
                            payloads.push(Bytes::new());
                            values.push(U256::ZERO);
                        }
                        _ => {}
                    }
                }

                let plan = ExecutionPlan {
                    created_at: current_timestamp_gho(),
                    strategy_name: "GhoArbitrage".to_string(),
                    expected_profit: U256::from((profit_eth_val * 1e18) as u128),
                    targets,
                    payloads,
                    values,
                    flash_loan_amount: Some(opp.gho_amount),
                    flash_loan_token: Some(self.inner.gho_token()),
                    flash_loan_provider: None,
                    token_path: vec![],
                };

                let (base_fee, prio) = self.gas_oracle.get_fees();
                let gas_cost_wei = U256::from(350_000u128 * (base_fee + prio));
                let block = self.state.latest_block.load(std::sync::atomic::Ordering::Relaxed);
                return Ok(Some(Opportunity {
                    strategy: StrategyType::GhoArbitrage,
                    expected_profit: U256::from((profit_eth_val * 1e18) as u128),
                    gas_cost: gas_cost_wei,
                    gas_cost_unit: GasCostUnit::Wei,
                    transactions: vec![],
                    target_block: block + 1,
                    execution_plan: Some(plan),
                    mev_success_probability: None,
                    jit_bundle_data: None,
                    sandwich_bundle_data: None,
                }));
            }
        }
        Ok(None)
    }
}

impl Default for GhoArbitrage {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedGhoArbitrage = Arc<GhoArbitrage>;
pub fn create_gho_arbitrage() -> SharedGhoArbitrage {
    Arc::new(GhoArbitrage::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn test_gho_opportunity() {
        let gho = GhoArbitrage::new();
        let opp = gho.find_opportunity(0.98, 1.0).await;
        assert!(opp.is_some());
    }
}
