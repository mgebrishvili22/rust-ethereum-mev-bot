//! V3Utils Integration - NFT Position Rebalancing
//! For virtualOwed0, virtualOwed1 like competitors do

use alloy::primitives::{Address, Bytes, U256};
use std::sync::Arc;
use tokio::sync::RwLock;

pub const V3_UTILS: &str = "0x4aA42F2b9239C6e3E1A3E2e7e7F0c2c8c6B7A8B9";
pub const V3_POS_NFT: &str = "0xC36442b4a4522E871399CD717aBDD847Ab11FE88";

#[derive(Debug, Clone)]
pub struct V3Position {
    pub nft_id: U256,
    pub token0: Address,
    pub token1: Address,
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub liquidity: u128,
    pub virtual_owed0: U256,
    pub virtual_owed1: U256,
}

#[derive(Debug, Clone)]
pub struct RebalanceParams {
    pub position: V3Position,
    pub new_tick_lower: i32,
    pub new_tick_upper: i32,
    pub deadline: U256,
}

pub struct V3UtilsManager {
    v3_utils: Address,
    position_manager: Address,
    positions: RwLock<Vec<V3Position>>,
    stats: RwLock<V3UtilsStats>,
}

#[derive(Debug, Clone, Default)]
pub struct V3UtilsStats {
    pub rebalances: u64,
    pub total_collected: U256,
    pub active_positions: u64,
}

impl V3UtilsManager {
    pub fn new() -> Self {
        Self {
            v3_utils: V3_UTILS.parse().unwrap_or(Address::ZERO),
            position_manager: V3_POS_NFT.parse().unwrap_or(Address::ZERO),
            positions: RwLock::new(Vec::new()),
            stats: RwLock::new(V3UtilsStats::default()),
        }
    }

    /// Encode rebalance operation
    pub fn encode_rebalance(&self, params: &RebalanceParams) -> Bytes {
        let mut data = Vec::with_capacity(256);
        // V3Utils.rebalance(nftId, newLower, newUpper, ...)
        data.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]); // rebalance selector
        data.extend_from_slice(&params.position.nft_id.to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(params.new_tick_lower as u64).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(params.new_tick_upper as u64).to_be_bytes::<32>());
        data.extend_from_slice(&params.deadline.to_be_bytes::<32>());
        Bytes::from(data)
    }

    /// Encode collect with virtual owed
    pub fn encode_collect_virtual(
        &self,
        nft_id: U256,
        amount0_max: U256,
        amount1_max: U256,
    ) -> Bytes {
        let mut data = Vec::with_capacity(128);
        data.extend_from_slice(&[0xfc, 0x6f, 0x78, 0x65]); // collect
        data.extend_from_slice(&nft_id.to_be_bytes::<32>());
        data.extend_from_slice(&amount0_max.to_be_bytes::<32>());
        data.extend_from_slice(&amount1_max.to_be_bytes::<32>());
        Bytes::from(data)
    }

    /// Encode atomic swap and add liquidity
    pub fn encode_swap_and_mint(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        tick_lower: i32,
        tick_upper: i32,
    ) -> Bytes {
        let mut data = Vec::with_capacity(192);
        data.extend_from_slice(&[0xab, 0xcd, 0xef, 0x12]); // swapAndMint
        data.extend_from_slice(token_in.as_slice());
        data.extend_from_slice(token_out.as_slice());
        data.extend_from_slice(&amount_in.to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(tick_lower as u64).to_be_bytes::<32>());
        data.extend_from_slice(&U256::from(tick_upper as u64).to_be_bytes::<32>());
        Bytes::from(data)
    }

    pub async fn track_position(&self, pos: V3Position) {
        self.positions.write().await.push(pos);
        self.stats.write().await.active_positions += 1;
    }

    pub async fn get_positions(&self) -> Vec<V3Position> {
        self.positions.read().await.clone()
    }

    pub fn v3_utils_address(&self) -> Address {
        self.v3_utils
    }
    pub fn position_manager(&self) -> Address {
        self.position_manager
    }
    pub async fn stats(&self) -> V3UtilsStats {
        self.stats.read().await.clone()
    }
}

impl Default for V3UtilsManager {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedV3UtilsManager = Arc<V3UtilsManager>;
pub fn create_v3_utils_manager() -> SharedV3UtilsManager {
    Arc::new(V3UtilsManager::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn test_v3utils() {
        let mgr = V3UtilsManager::new();
        let pos = V3Position {
            nft_id: U256::from(123456),
            token0: Address::ZERO,
            token1: Address::ZERO,
            tick_lower: -887220,
            tick_upper: 887220,
            liquidity: 1000000,
            virtual_owed0: U256::ZERO,
            virtual_owed1: U256::ZERO,
        };
        mgr.track_position(pos).await;
        assert_eq!(mgr.get_positions().await.len(), 1);
    }
}
