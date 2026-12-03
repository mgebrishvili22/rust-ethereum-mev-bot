//! Mega Router - 40+ Hop Transaction Builder
//! Like competitor tx with FluidDex, Curve, PancakeV3, Cava

use alloy::primitives::{Address, Bytes, U256};
use std::sync::Arc;
use tokio::sync::RwLock;

pub const MAX_HOPS: usize = 50;

#[derive(Debug, Clone)]
pub enum DexType {
    UniswapV2,
    UniswapV3,
    UniswapV4,
    Curve,
    PancakeV3,
    FluidDexLite,
    Cava,
    Balancer,
    Dodo,
    SushiSwap,
    Custom(Address),
}

#[derive(Debug, Clone)]
pub struct MegaHop {
    pub dex_type: DexType,
    pub pool: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub min_out: U256,
}

#[derive(Debug, Clone)]
pub struct MegaRoute {
    pub hops: Vec<MegaHop>,
    pub total_gas: u64,
    pub expected_profit: U256,
}

pub struct MegaRouter {
    routes: RwLock<Vec<MegaRoute>>,
    stats: RwLock<MegaStats>,
}

#[derive(Debug, Clone, Default)]
pub struct MegaStats {
    pub routes_built: u64,
    pub max_hops_used: usize,
    pub total_volume: U256,
}

impl MegaRouter {
    pub fn new() -> Self {
        Self {
            routes: RwLock::new(Vec::new()),
            stats: RwLock::new(MegaStats::default()),
        }
    }

    /// Build mega route from discovered hops
    pub fn build_route(&self, hops: Vec<MegaHop>) -> MegaRoute {
        let total_gas = hops.len() as u64 * 50_000; // ~50k gas per hop
        let expected_profit = if let (Some(first), Some(last)) = (hops.first(), hops.last()) {
            if last.min_out > first.amount_in {
                last.min_out - first.amount_in
            } else {
                U256::ZERO
            }
        } else {
            U256::ZERO
        };

        MegaRoute {
            hops,
            total_gas,
            expected_profit,
        }
    }

    /// Encode hop based on DEX type
    pub fn encode_hop(&self, hop: &MegaHop) -> Bytes {
        match hop.dex_type {
            DexType::UniswapV2 | DexType::SushiSwap => {
                self.encode_v2_swap(hop.pool, hop.token_out, hop.min_out)
            }
            DexType::UniswapV3 | DexType::PancakeV3 => {
                self.encode_v3_swap(hop.pool, hop.token_in, hop.token_out, hop.amount_in)
            }
            DexType::Curve => self.encode_curve_swap(hop.pool, hop.amount_in),
            DexType::FluidDexLite => self.encode_fluid_swap(hop.pool, hop.amount_in),
            _ => {
                // Generic swap
                let mut data = Vec::with_capacity(128);
                data.extend_from_slice(&[0x02, 0x2c, 0x0d, 0x9f]); // swap
                data.extend_from_slice(&hop.amount_in.to_be_bytes::<32>());
                data.extend_from_slice(&hop.min_out.to_be_bytes::<32>());
                Bytes::from(data)
            }
        }
    }

    fn encode_v2_swap(&self, _pool: Address, _token_out: Address, amount_out: U256) -> Bytes {
        let mut data = Vec::with_capacity(132);
        data.extend_from_slice(&[0x02, 0x2c, 0x0d, 0x9f]); // swap
        data.extend_from_slice(&amount_out.to_be_bytes::<32>());
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>());
        Bytes::from(data)
    }

    fn encode_v3_swap(&self, _pool: Address, _tin: Address, _tout: Address, amount: U256) -> Bytes {
        let mut data = Vec::with_capacity(68);
        data.extend_from_slice(&[0x12, 0x8a, 0xcb, 0x08]); // exactInputSingle
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        Bytes::from(data)
    }

    fn encode_curve_swap(&self, _pool: Address, amount: U256) -> Bytes {
        let mut data = Vec::with_capacity(100);
        data.extend_from_slice(&[0x3d, 0xf0, 0x21, 0x24]); // exchange
        data.extend_from_slice(&U256::ZERO.to_be_bytes::<32>()); // i
        data.extend_from_slice(&U256::from(1u64).to_be_bytes::<32>()); // j
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        Bytes::from(data)
    }

    fn encode_fluid_swap(&self, _pool: Address, amount: U256) -> Bytes {
        let mut data = Vec::with_capacity(68);
        data.extend_from_slice(&[0x55, 0x44, 0x33, 0x22]); // FluidDex swap
        data.extend_from_slice(&amount.to_be_bytes::<32>());
        Bytes::from(data)
    }

    /// Build full calldata for all hops
    pub fn build_mega_calldata(&self, route: &MegaRoute) -> Vec<Bytes> {
        route.hops.iter().map(|h| self.encode_hop(h)).collect()
    }

    pub async fn record_route(&self, route: MegaRoute) {
        let mut stats = self.stats.write().await;
        stats.routes_built += 1;
        if route.hops.len() > stats.max_hops_used {
            stats.max_hops_used = route.hops.len();
        }
        stats.total_volume += route.expected_profit;
        self.routes.write().await.push(route);
    }

    pub async fn stats(&self) -> MegaStats {
        self.stats.read().await.clone()
    }
}

impl Default for MegaRouter {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedMegaRouter = Arc<MegaRouter>;
pub fn create_mega_router() -> SharedMegaRouter {
    Arc::new(MegaRouter::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_mega_router() {
        let router = MegaRouter::new();
        let hop = MegaHop {
            dex_type: DexType::UniswapV3,
            pool: Address::ZERO,
            token_in: Address::ZERO,
            token_out: Address::ZERO,
            amount_in: U256::from(1000000u64),
            min_out: U256::from(990000u64),
        };
        let route = router.build_route(vec![hop]);
        assert_eq!(route.hops.len(), 1);
    }
}
