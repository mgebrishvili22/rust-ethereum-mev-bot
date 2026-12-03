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
}