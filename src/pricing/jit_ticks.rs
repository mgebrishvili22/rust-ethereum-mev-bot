use alloy::primitives::{Address, U256};
use alloy::providers::{Network, Provider};
use alloy::sol;

/// Uniswap V3 tick spacing by fee tier
pub const TICK_SPACING_500: i32 = 10;
pub const TICK_SPACING_3000: i32 = 60;
pub const TICK_SPACING_10000: i32 = 200;

/// MIN/MAX ticks for Uniswap V3
pub const MIN_TICK: i32 = -887272;
pub const MAX_TICK: i32 = 887272;

/// Q96 constant for sqrtPriceX96 math
pub const Q96: u128 = 1 << 96;

sol! {
    #[sol(rpc)]
    interface IUniswapV3Pool {
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );
        function liquidity() external view returns (uint128);
        function tickSpacing() external view returns (int24);
        function fee() external view returns (uint24);
        function ticks(int24 tick) external view returns (
            uint128 liquidityGross,
            int128 liquidityNet,
            uint256 feeGrowthOutside0X128,
            uint256 feeGrowthOutside1X128,
            int56 tickCumulativeOutside,
            uint160 secondsPerLiquidityOutsideX128,
            uint32 secondsOutside,
            bool initialized
        );
    }
}

pub struct JitTickCalculator<T, P> {
    provider: P,
    _marker: std::marker::PhantomData<T>,
}

#[derive(Debug, Clone)]
pub struct JitPosition {
    pub tick_lower: i32,
    pub tick_upper: i32,
    pub liquidity: u128,
    pub amount0: U256,
    pub amount1: U256,
    pub expected_fee: U256,
}

#[derive(Debug, Clone)]
pub struct PoolSlot0 {
    pub sqrt_price_x96: U256,
    pub tick: i32,
    pub fee_protocol: u8,
    pub unlocked: bool,
}

impl<T, P> JitTickCalculator<T, P>
where
    T: Network + Clone,
    P: Provider<T> + Clone,
{
    pub fn new(provider: P) -> Self {
        Self {
            provider,
            _marker: std::marker::PhantomData,
        }
    }

    pub async fn get_slot0(&self, pool: Address) -> anyhow::Result<PoolSlot0> {
        let contract = IUniswapV3Pool::new(pool, &self.provider);
        let slot0 = contract.slot0().call().await?;
        let tick_i32: i32 = slot0.tick.try_into().unwrap_or(0);
        Ok(PoolSlot0 {
            sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
            tick: tick_i32,
            fee_protocol: slot0.feeProtocol,
            unlocked: slot0.unlocked,
        })
    }

    pub async fn get_liquidity(&self, pool: Address) -> anyhow::Result<u128> {
        let contract = IUniswapV3Pool::new(pool, &self.provider);
        let liquidity = contract.liquidity().call().await?;
        Ok(liquidity)
    }

    pub fn calculate_target_tick(
        &self,
        current_tick: i32,
        current_liquidity: u128,
        amount_in: u128,
        zero_for_one: bool,
        tick_spacing: i32,
    ) -> i32 {
        if current_liquidity == 0 {
            return current_tick;
        }
        let tick_movement = (amount_in as f64 / current_liquidity as f64 * 10000.0) as i32;
        let target_tick = if zero_for_one {
            current_tick.saturating_sub(tick_movement)
        } else {
            current_tick.saturating_add(tick_movement)
        };
        self.align_tick(target_tick, tick_spacing, zero_for_one)
    }

    fn align_tick(&self, tick: i32, tick_spacing: i32, round_down: bool) -> i32 {
        if round_down {
            let remainder = tick.rem_euclid(tick_spacing);
            tick - remainder
        } else {
            let remainder = tick.rem_euclid(tick_spacing);
            if remainder == 0 {
                tick
            } else {
                tick + (tick_spacing - remainder)
            }
        }
    }

    pub async fn calculate_jit_position(
        &self,
        pool: Address,
        amount_in: u128,
        zero_for_one: bool,
        fee_tier: u32,
    ) -> anyhow::Result<JitPosition> {
        let slot0 = self.get_slot0(pool).await?;
        let liquidity = self.get_liquidity(pool).await?;
        let tick_spacing = match fee_tier {
            500 => TICK_SPACING_500,
            3000 => TICK_SPACING_3000,
            10000 => TICK_SPACING_10000,
            _ => TICK_SPACING_3000,
        };
        let current_tick = slot0.tick;
        let target_tick = self.calculate_target_tick(
            current_tick,
            liquidity,
            amount_in,
            zero_for_one,
            tick_spacing,
        );
        let (tick_lower, tick_upper) = if zero_for_one {
            (
                target_tick,
                self.align_tick(current_tick, tick_spacing, false),
            )
        } else {
            (
                self.align_tick(current_tick, tick_spacing, true),
                target_tick,
            )
        };
        let required_liquidity =
            self.calculate_required_liquidity(amount_in, tick_lower, tick_upper);
        let (amount0, amount1) = self.calculate_amounts_for_liquidity(
            slot0.sqrt_price_x96,
            tick_lower,
            tick_upper,
            required_liquidity,
        );
        let expected_fee = U256::from(amount_in) * U256::from(fee_tier) / U256::from(1_000_000);
        Ok(JitPosition {
            tick_lower,
            tick_upper,
            liquidity: required_liquidity,
            amount0,
            amount1,
            expected_fee,
        })
    }

    fn calculate_required_liquidity(
        &self,
        amount_in: u128,
        tick_lower: i32,
        tick_upper: i32,
    ) -> u128 {
        let tick_range = (tick_upper - tick_lower).unsigned_abs() as u128;
        if tick_range == 0 {
            return amount_in;
        }
        amount_in.saturating_mul(2)
    }

    fn calculate_amounts_for_liquidity(
        &self,
        sqrt_price_x96: U256,
        tick_lower: i32,
        tick_upper: i32,
        liquidity: u128,
    ) -> (U256, U256) {
        let sqrt_lower = self.tick_to_sqrt_price_x96(tick_lower);
        let sqrt_upper = self.tick_to_sqrt_price_x96(tick_upper);
        if sqrt_price_x96 <= sqrt_lower {
            (
                U256::from(self.get_amount0_for_liquidity(sqrt_lower, sqrt_upper, liquidity)),
                U256::ZERO,
            )
        } else if sqrt_price_x96 >= sqrt_upper {
            (
                U256::ZERO,
                U256::from(self.get_amount1_for_liquidity(sqrt_lower, sqrt_upper, liquidity)),
            )
        } else {
            (
                U256::from(self.get_amount0_for_liquidity(sqrt_price_x96, sqrt_upper, liquidity)),
                U256::from(self.get_amount1_for_liquidity(sqrt_lower, sqrt_price_x96, liquidity)),
            )
        }
    }

    fn tick_to_sqrt_price_x96(&self, tick: i32) -> U256 {
        let base: f64 = 1.0001_f64.powf(tick as f64 / 2.0);
        U256::from((base * (Q96 as f64)) as u128)
    }

    fn get_amount0_for_liquidity(
        &self,
        sqrt_lower: U256,
        sqrt_upper: U256,
        liquidity: u128,
    ) -> u128 {
        if sqrt_lower >= sqrt_upper {
            return 0;
        }
        let diff = sqrt_upper - sqrt_lower;
        let product = sqrt_lower.saturating_mul(sqrt_upper) / U256::from(Q96);
        if product.is_zero() {
            return 0;
        }
        (U256::from(liquidity) * diff / product)
            .try_into()
            .unwrap_or(u128::MAX)
    }

    fn get_amount1_for_liquidity(
        &self,
        sqrt_lower: U256,
        sqrt_upper: U256,
        liquidity: u128,
    ) -> u128 {
        if sqrt_lower >= sqrt_upper {
            return 0;
        }
        let diff = sqrt_upper - sqrt_lower;
        (U256::from(liquidity) * diff / U256::from(Q96))
            .try_into()
            .unwrap_or(u128::MAX)
    }
}

pub fn calculate_narrow_range(current_tick: i32, tick_spacing: i32) -> (i32, i32) {
    let tick_lower = (current_tick / tick_spacing) * tick_spacing;
    (tick_lower, tick_lower + tick_spacing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_align_tick() {
        let tick_spacing: i32 = 60;
        let tick: i32 = 200123;
        let remainder = tick.rem_euclid(tick_spacing);
        assert_eq!(tick - remainder, 200100);
        assert_eq!(
            if remainder == 0 {
                tick
            } else {
                tick + (tick_spacing - remainder)
            },
            200160
        );
    }

    #[test]
    fn test_narrow_range() {
        let (lower, upper) = calculate_narrow_range(200123, 60);
        assert_eq!(lower, 200100);
        assert_eq!(upper, 200160);
    }
}
