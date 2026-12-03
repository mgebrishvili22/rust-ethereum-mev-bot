//! # Profit Validation Engine
//!
//! High-fidelity profit simulation using local state snapshots.
//! Validates opportunities before submission to prevent reverts.

use alloy::primitives::{Address, Bytes, U256};
use parking_lot::RwLock;
use std::collections::HashMap;
use tracing::info;
use once_cell::sync::Lazy;

use crate::pricing::impact::{ImpactResult};
use crate::state::pool::{Pool, PoolVariant};
use crate::types::{Opportunity, ExecutionPlan};

static DEPTH_CACHE: Lazy<RwLock<HashMap<Address, DepthCacheEntry>>> = Lazy::new(|| {
    RwLock::new(HashMap::new())
});

struct DepthCacheEntry {
    snapshot: PoolDepthSnapshot,
    block: u64,
}

#[derive(Debug, Clone)]
enum PoolDepthSnapshot {
    V2 {
        reserve0: u128,
        reserve1: u128,
        fee_bps: u32,
    },
    V3 {
        reserve0: u128,
        reserve1: u128,
        liquidity: u128,
        sqrt_price_x96: U256,
        tick: i32,
        fee: u32,
    },
    V4 {
        reserve0: u128,
        reserve1: u128,
        liquidity: u128,
        sqrt_price_x96: U256,
        tick: i32,
        fee: u32,
    },
    Curve {
        reserve0: u128,
        reserve1: u128,
        a: u128,
        fee: u32,
    },
    Balancer {
        reserve0: u128,
        reserve1: u128,
        fee_bps: u32,
    },
    Maverick {
        sqrt_price_64x64: U256,
        liquidity: u128,
        fee: u32,
    },
    AaveV3 {
        available_liquidity: u128,
        borrow_rate_bps: u32,
    },
    FluidDex {
        reserve0: u128,
        reserve1: u128,
        fee_bps: u32,
    },
    Dodo {
        reserve0: u128,
        reserve1: u128,
        fee_bps: u32,
    },
    Bancor {
        liquidity: u128,
        fee_ppm: u32,
    },
}

pub fn validate_opportunity(
    opp: &Opportunity,
    pool_map: &HashMap<Address, Pool>,
    block: u64,
    eth_price_usd: f64,
) -> bool {
    let plan = match &opp.execution_plan {
        Some(p) => p,
        None => return false,
    };

    let mut current_amount = plan.flash_loan_amount.unwrap_or(U256::ZERO);
    if current_amount.is_zero() {
        return false;
    }

    let mut path_pools = Vec::new();
    for addr in &plan.targets {
        let pool = match pool_map.get(addr) {
            Some(p) => p,
            None => return false,
        };
        path_pools.push(pool);
    }

    // Chained simulation
    let mut token_in = plan.flash_loan_token.unwrap_or(Address::ZERO);
    for pool in path_pools {
        let snapshot = get_pool_depth_snapshot(pool, block);
        let impact = simulate_impact(&snapshot, current_amount, token_in, pool);
        
        match impact {
            Some(res) => {
                current_amount = res.amount_out;
                token_in = if token_in == pool.token0 { pool.token1 } else { pool.token0 };
            }
            None => return false,
        }
    }

    // Final profit check
    let initial = plan.flash_loan_amount.unwrap_or(U256::ZERO);
    if current_amount <= initial {
        return false;
    }

    let profit = current_amount - initial;
    let profit_usd = match token_amount_to_usd(token_in, profit, eth_price_usd) {
        Some(val) => val,
        None => 0.0,
    };

    profit_usd > 1.0 // Minimum $1 profit after simulation
}

fn get_pool_depth_snapshot(pool: &Pool, block: u64) -> PoolDepthSnapshot {
    {
        let cache = DEPTH_CACHE.read();
        if let Some(entry) = cache.get(&pool.address) {
            if entry.block == block {
                return entry.snapshot.clone();
            }
        }
    }

    let snapshot = match &pool.variant {
        PoolVariant::UniswapV2(v2) => PoolDepthSnapshot::V2 {
            reserve0: v2.reserve0,
            reserve1: v2.reserve1,
            fee_bps: v2.fee,
        },
        PoolVariant::UniswapV3(v3) => {
            let (r0, r1) = pool.get_virtual_reserves();
            PoolDepthSnapshot::V3 {
                reserve0: r0,
                reserve1: r1,
                liquidity: v3.liquidity,
                sqrt_price_x96: v3.sqrt_price_x96,
                tick: v3.tick,
                fee: v3.fee,
            }
        }
        PoolVariant::UniswapV4(v4) => {
            let (r0, r1) = pool.get_virtual_reserves();
            PoolDepthSnapshot::V4 {
                reserve0: r0,
                reserve1: r1,
                liquidity: v4.liquidity,
                sqrt_price_x96: v4.sqrt_price_x96,
                tick: v4.tick,
                fee: v4.fee,
            }
        }
        PoolVariant::Curve(curve) => PoolDepthSnapshot::Curve {
            reserve0: curve.balances.first().copied().unwrap_or(0),
            reserve1: curve.balances.get(1).copied().unwrap_or(0),
            a: curve.a,
            fee: curve.fee,
        },
        PoolVariant::BalancerV2(bal) => PoolDepthSnapshot::Balancer {
            reserve0: bal.balances.first().copied().unwrap_or(0),
            reserve1: bal.balances.get(1).copied().unwrap_or(0),
            fee_bps: bal.swap_fee,
        },
        PoolVariant::FluidDex(fluid) => PoolDepthSnapshot::FluidDex {
            reserve0: fluid.reserve0,
            reserve1: fluid.reserve1,
            fee_bps: fluid.fee,
        },
        PoolVariant::Dodo(dodo) => PoolDepthSnapshot::Dodo {
            reserve0: dodo.base_reserve,
            reserve1: dodo.quote_reserve,
            fee_bps: dodo.fee_bps,
        },
        PoolVariant::Bancor(bancor) => PoolDepthSnapshot::Bancor {
            liquidity: bancor.liquidity,
            fee_ppm: bancor.trading_fee_ppm,
        },
        PoolVariant::Maverick(mav) => PoolDepthSnapshot::Maverick {
            sqrt_price_64x64: mav.sqrt_price_64x64,
            liquidity: mav.liquidity,
            fee: mav.fee,
        },
        PoolVariant::AaveV3(aave) => PoolDepthSnapshot::AaveV3 {
            available_liquidity: aave.available_liquidity,
            borrow_rate_bps: aave.borrow_rate_bps,
        },
        PoolVariant::CowSwapSettlement(_) => PoolDepthSnapshot::V2 { reserve0: 0, reserve1: 0, fee_bps: 0 },
        PoolVariant::CurveV2(curve) => PoolDepthSnapshot::Curve {
            reserve0: curve.balances.first().copied().unwrap_or(0),
            reserve1: curve.balances.get(1).copied().unwrap_or(0),
            a: curve.a,
            fee: curve.mid_fee,
        },
        PoolVariant::MakerPSM(psm) => PoolDepthSnapshot::V2 {
            reserve0: psm.limit.try_into().unwrap_or(u128::MAX),
            reserve1: psm.limit.try_into().unwrap_or(u128::MAX),
            fee_bps: psm.fee_in_bps,
        },
    };

    DEPTH_CACHE.write().insert(pool.address, DepthCacheEntry { snapshot: snapshot.clone(), block });
    snapshot
}

fn simulate_impact(
    snapshot: &PoolDepthSnapshot,
    amount_in: U256,
    token_in: Address,
    pool: &Pool,
) -> Option<ImpactResult> {
    match snapshot {
        PoolDepthSnapshot::V2 { reserve0, reserve1, fee_bps } => {
            let (rin, rout) = if token_in == pool.token0 { (*reserve0, *reserve1) } else { (*reserve1, *reserve0) };
            crate::pricing::impact::compute_v2_impact(U256::from(rin), U256::from(rout), amount_in, *fee_bps)
        }
        PoolDepthSnapshot::V3 { fee, .. } => {
            crate::pricing::impact::compute_pool_impact(pool, amount_in, token_in, *fee)
        }
        PoolDepthSnapshot::V4 { fee, .. } => {
            crate::pricing::impact::compute_pool_impact(pool, amount_in, token_in, *fee)
        }
        PoolDepthSnapshot::Curve { fee, .. } => {
            crate::pricing::impact::compute_pool_impact(pool, amount_in, token_in, *fee)
        }
        PoolDepthSnapshot::Balancer { fee_bps, .. } => {
            crate::pricing::impact::compute_pool_impact(pool, amount_in, token_in, *fee_bps)
        }
        PoolDepthSnapshot::Maverick { sqrt_price_64x64, liquidity, fee } => {
            let z4o = token_in == pool.token0;
            crate::pricing::maverick::compute_maverick_impact(*sqrt_price_64x64, *liquidity, amount_in, z4o, *fee)
        }
        PoolDepthSnapshot::AaveV3 { available_liquidity, borrow_rate_bps } => {
            if amount_in > U256::from(*available_liquidity) { return None; }
            let out = amount_in.saturating_mul(U256::from(10000 - *borrow_rate_bps)) / U256::from(10000);
            Some(ImpactResult {
                amount_out: out,
                execution_price: 1.0,
                mid_price: 1.0,
                price_impact_pct: 0.0,
            })
        }
        _ => None,
    }
}

const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const DAI: Address  = alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F");

fn token_amount_to_usd(token: Address, amount: U256, eth_price: f64) -> Option<f64> {
    let amt_f64 = amount.to::<u128>() as f64;
    if token == WETH {
        Some(amt_f64 / 1e18 * eth_price)
    } else if token == USDC || token == USDT {
        Some(amt_f64 / 1e6)
    } else if token == DAI {
        Some(amt_f64 / 1e18)
    } else {
        Some(amt_f64 / 1e18 * eth_price * 0.5) // Conservative estimate for others
    }
}
