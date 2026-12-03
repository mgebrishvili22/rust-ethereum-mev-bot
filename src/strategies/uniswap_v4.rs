//! Uniswap V4 Integration - Pool Manager with Hooks
//! This is what top bots use in 2025/2026!

use alloy::primitives::{keccak256, Address, Bytes, B256, I256, U256};
use alloy::providers::Provider;
use alloy::sol_types::{SolCall, SolValue};
use alloy::transports::Transport;
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

pub const V4_POOL_MANAGER: &str = "0x000000000004444c5dc75cB358380D2e3dE08A90";

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct PoolKey {
    pub currency0: Address,
    pub currency1: Address,
    pub fee: u32,
    pub tick_spacing: i32,
    pub hooks: Address,
}

#[derive(Debug, Clone)]
pub struct V4PoolState {
    pub key: PoolKey,
    pub sqrt_price_x96: U256,
    pub tick: i32,
    pub liquidity: u128,
}

#[derive(Debug, Clone)]
pub struct V4SwapParams {
    pub zero_for_one: bool,
    pub amount_specified: I256,
    pub sqrt_price_limit_x96: U256,
}

pub struct UniswapV4Integration {
    pool_manager: Address,
    pools: RwLock<HashMap<PoolKey, V4PoolState>>,
    stats: RwLock<V4Stats>,
}

#[derive(Debug, Clone, Default)]
pub struct V4Stats {
    pub swaps_executed: u64,
    pub pools_tracked: u64,
}

impl UniswapV4Integration {
    pub fn new() -> Self {
        Self {
            pool_manager: V4_POOL_MANAGER.parse().unwrap_or(Address::ZERO),
            pools: RwLock::new(HashMap::new()),
            stats: RwLock::new(V4Stats::default()),
        }
    }

    pub async fn register_pool(&self, state: V4PoolState) {
        self.pools.write().await.insert(state.key.clone(), state);
        self.stats.write().await.pools_tracked += 1;
    }

    /// Calculate Pool ID (keccak256(abi.encode(key)))
    pub fn calculate_pool_id(&self, key: &PoolKey) -> B256 {
        let tuple = (
            key.currency0,
            key.currency1,
            key.fee,
            key.tick_spacing,
            key.hooks,
        );
        keccak256(tuple.abi_encode())
    }

    /// Fetch real state from PoolManager
    pub async fn fetch_pool_state<P, T>(&self, provider: P, key: PoolKey) -> Result<V4PoolState>
    where
        T: Transport + Clone,
        P: Provider<T> + Clone,
    {
        let pool_id = self.calculate_pool_id(&key);

        alloy::sol! {
            function getSlot0(bytes32 id) external view returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee);
            function getLiquidity(bytes32 id) external view returns (uint128 liquidity);
        }

        // 1. Get Slot0
        let slot0_call = getSlot0Call { id: pool_id };
        let slot0_res = provider
            .call(
                &alloy::rpc::types::eth::TransactionRequest::default()
                    .to(self.pool_manager)
                    .input(slot0_call.abi_encode().into()),
            )
            .await?;

        let slot0 = getSlot0Call::abi_decode_returns(&slot0_res, true)?;

        // 2. Get Liquidity
        let liquidity_call = getLiquidityCall { id: pool_id };
        let liquidity_res = provider
            .call(
                &alloy::rpc::types::eth::TransactionRequest::default()
                    .to(self.pool_manager)
                    .input(liquidity_call.abi_encode().into()),
            )
            .await?;

        let liquidity = getLiquidityCall::abi_decode_returns(&liquidity_res, true)?;

        let state = V4PoolState {
            key: key.clone(),
            sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
            tick: i32::try_from(slot0.tick).unwrap_or(0),
            liquidity: liquidity.liquidity,
        };

        // Update cache
        self.register_pool(state.clone()).await;

        Ok(state)
    }

    pub fn encode_swap(&self, key: &PoolKey, params: &V4SwapParams, hook_data: Bytes) -> Bytes {
        let mut data = Vec::with_capacity(512);
        data.extend_from_slice(&[0xf3, 0xcd, 0x91, 0x4c]);
        data.extend_from_slice(key.currency0.as_slice());
        data.extend_from_slice(key.currency1.as_slice());
        data.extend_from_slice(&key.fee.to_be_bytes());
        data.extend_from_slice(&key.tick_spacing.to_be_bytes());
        data.extend_from_slice(key.hooks.as_slice());
        data.push(if params.zero_for_one { 1 } else { 0 });
        data.extend_from_slice(&params.amount_specified.to_be_bytes::<32>());
        data.extend_from_slice(&params.sqrt_price_limit_x96.to_be_bytes::<32>());
        data.extend_from_slice(&hook_data);
        Bytes::from(data)
    }

    pub fn encode_modify_liquidity(
        &self,
        key: &PoolKey,
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: I256,
    ) -> Bytes {
        let mut data = Vec::with_capacity(512);
        data.extend_from_slice(&[0x0c, 0x49, 0xcc, 0xbe]);
        data.extend_from_slice(key.currency0.as_slice());
        data.extend_from_slice(key.currency1.as_slice());
        data.extend_from_slice(&key.fee.to_be_bytes());
        data.extend_from_slice(&key.tick_spacing.to_be_bytes());
        data.extend_from_slice(key.hooks.as_slice());
        data.extend_from_slice(&tick_lower.to_be_bytes());
        data.extend_from_slice(&tick_upper.to_be_bytes());
        data.extend_from_slice(&liquidity_delta.to_be_bytes::<32>());
        Bytes::from(data)
    }

    pub fn encode_unlock(&self, calls: Vec<Bytes>) -> Bytes {
        let mut data = Vec::with_capacity(1024);
        data.extend_from_slice(&[0x48, 0xc8, 0x94, 0x91]);
        for call in calls {
            data.extend_from_slice(&(call.len() as u32).to_be_bytes());
            data.extend_from_slice(&call);
        }
        Bytes::from(data)
    }

    pub async fn get_pool(&self, key: &PoolKey) -> Option<V4PoolState> {
        self.pools.read().await.get(key).cloned()
    }

    pub fn pool_manager(&self) -> Address {
        self.pool_manager
    }
    pub async fn stats(&self) -> V4Stats {
        self.stats.read().await.clone()
    }
}

impl Default for UniswapV4Integration {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedV4Integration = Arc<UniswapV4Integration>;
pub fn create_v4_integration() -> SharedV4Integration {
    Arc::new(UniswapV4Integration::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_v4() {
        let v4 = UniswapV4Integration::new();
        assert_ne!(v4.pool_manager(), Address::ZERO);
    }
}
