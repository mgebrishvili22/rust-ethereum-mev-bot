//! Aave V3 Health Factor Monitor

use alloy::primitives::{Address, U256};
use std::collections::HashMap;
use tokio::sync::RwLock;
use tracing::{debug, info};

pub const AAVE_V3_POOL_STR: &str = "0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2";
pub const AAVE_V3_DATA_PROVIDER_STR: &str = "0x7B4EB56E7CD4b454BA8ff71E4518426369a138a3";

#[derive(Debug, Clone)]
pub struct TrackedPosition {
    pub user: Address,
    pub health_factor: f64,
    pub total_collateral_eth: f64,
    pub total_debt_eth: f64,
    pub last_update: u64,
}

pub struct AaveHealthMonitor {
    at_risk: RwLock<HashMap<Address, TrackedPosition>>,
    liquidatable: RwLock<HashMap<Address, TrackedPosition>>,
    min_profit_usd: f64,
    liquidation_bonus_bps: u16,
}

impl AaveHealthMonitor {
    pub fn new(min_profit_usd: f64) -> Self {
        Self {
            at_risk: RwLock::new(HashMap::new()),
            liquidatable: RwLock::new(HashMap::new()),
            min_profit_usd,
            liquidation_bonus_bps: 500,
        }
    }

    pub async fn update_position(
        &self,
        user: Address,
        health_factor: U256,
        total_collateral: U256,
        total_debt: U256,
        block_number: u64,
    ) {
        let hf = health_factor.to::<u128>() as f64 / 1e18;
        let collateral_eth = total_collateral.to::<u128>() as f64 / 1e18;
        let debt_eth = total_debt.to::<u128>() as f64 / 1e18;

        let position = TrackedPosition {
            user,
            health_factor: hf,
            total_collateral_eth: collateral_eth,
            total_debt_eth: debt_eth,
            last_update: block_number,
        };

        if hf < 1.0 {
            self.liquidatable.write().await.insert(user, position);
            info!("Liquidatable: {:?} HF={:.4}", user, hf);
        } else if hf < 1.5 {
            self.at_risk.write().await.insert(user, position);
            debug!("At-risk: {:?} HF={:.4}", user, hf);
        }
    }

    pub async fn get_liquidatable(&self) -> Vec<TrackedPosition> {
        self.liquidatable.read().await.values().cloned().collect()
    }

    pub fn is_profitable(
        &self,
        position: &TrackedPosition,
        gas_cost_eth: f64,
        eth_price_usd: f64,
    ) -> bool {
        if position.health_factor >= 1.0 {
            return false;
        }
        let max_liq = position.total_debt_eth * 0.5;
        let bonus = max_liq * (self.liquidation_bonus_bps as f64 / 10000.0);
        (bonus - gas_cost_eth) * eth_price_usd > self.min_profit_usd
    }
}
