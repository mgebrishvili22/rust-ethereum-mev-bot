//! FluidDex Integration - New DeFi lending DEX
//! Competitors use this for efficient swaps!

use alloy::primitives::{Address, Bytes, U256};
use std::sync::Arc;
use tokio::sync::RwLock;

pub const FLUID_DEX_LITE: &str = "0x352423e2fA5D5c99343d371C06b775c21C867292";
pub const FLUID_VAULT: &str = "0x264786EF916af64a1DB19F513F24a3681734ce92";

#[derive(Debug, Clone)]
pub struct FluidPool {
    pub address: Address,
    pub token0: Address,
    pub token1: Address,
    pub reserve0: U256,
    pub reserve1: U256,
    pub borrow_rate: U256,
    pub supply_rate: U256,
}

pub struct FluidDexIntegration {
    pools: RwLock<Vec<FluidPool>>,
    lite_router: Address,
    vault: Address,
}

impl FluidDexIntegration {
    pub fn new() -> Self {
        Self {
            pools: RwLock::new(Vec::new()),
            lite_router: FLUID_DEX_LITE.parse().unwrap_or(Address::ZERO),
            vault: FLUID_VAULT.parse().unwrap_or(Address::ZERO),
        }
    }

    pub async fn add_pool(&self, pool: FluidPool) {
        self.pools.write().await.push(pool);
    }

    pub fn encode_swap(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        min_out: U256,
        recipient: Address,
    ) -> Bytes {
        let mut data = Vec::with_capacity(256);
        data.extend_from_slice(&[0x12, 0xaa, 0x3c, 0xaf]); // swap selector
        data.extend_from_slice(token_in.as_slice());
        data.extend_from_slice(token_out.as_slice());
        data.extend_from_slice(&amount_in.to_be_bytes::<32>());
        data.extend_from_slice(&min_out.to_be_bytes::<32>());
        data.extend_from_slice(recipient.as_slice());
        Bytes::from(data)
    }

    pub fn encode_flash_loan(&self, token: Address, amount: U256, callback_data: Bytes) -> Bytes {
        let mut data = Vec::with_capacity(256);
        data.extend_from_slice(&[0x5c, 0x38, 0x44, 0x9e]); // flashLoan
        data.extend_from_slice(token.as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        data.extend_from_slice(&callback_data);
        Bytes::from(data)
    }

    pub async fn get_quote(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<U256> {
        let pools = self.pools.read().await;
        for pool in pools.iter() {
            if (pool.token0 == token_in && pool.token1 == token_out)
                || (pool.token1 == token_in && pool.token0 == token_out)
            {
                let (r_in, r_out) = if pool.token0 == token_in {
                    (pool.reserve0, pool.reserve1)
                } else {
                    (pool.reserve1, pool.reserve0)
                };
                if r_in > U256::ZERO {
                    let out = amount_in * r_out * U256::from(997u64)
                        / (r_in * U256::from(1000u64) + amount_in * U256::from(997u64));
                    return Some(out);
                }
            }
        }
        None
    }

    pub fn lite_router(&self) -> Address {
        self.lite_router
    }
    pub fn vault_address(&self) -> Address {
        self.vault
    }
}

impl Default for FluidDexIntegration {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedFluidDex = Arc<FluidDexIntegration>;
pub fn create_fluid_dex() -> SharedFluidDex {
    Arc::new(FluidDexIntegration::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_fluid() {
        let fluid = FluidDexIntegration::new();
        assert_ne!(fluid.lite_router(), Address::ZERO);
    }
}
