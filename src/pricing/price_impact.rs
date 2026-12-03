//! Cross-DEX Price Impact Predictor
//!
//! Predicts price impact across multiple DEXes to:
//! - Find optimal routing
//! - Detect arbitrage before execution
//! - Avoid slippage losses
//!
//! 2026: Multi-DEX awareness is critical

use alloy::primitives::{Address, U256};
use std::collections::HashMap;

/// DEX pool info for price impact calculation
#[derive(Debug, Clone)]
pub struct DexPool {
    pub address: Address,
    pub dex: DexType,
    pub token0: Address,
    pub token1: Address,
    pub reserve0: U256,
    pub reserve1: U256,
    pub fee_bps: u16,
    pub liquidity: U256, // For V3
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DexType {
    UniswapV2,
    UniswapV3,
    SushiSwap,
    Curve,
    Balancer,
    PancakeSwap,
}

/// Price impact result
#[derive(Debug, Clone)]
pub struct PriceImpact {
    pub input_amount: U256,
    pub output_amount: U256,
    pub impact_bps: i32, // Negative = loss, positive = gain
    pub effective_price: f64,
    pub spot_price: f64,
}

/// Cross-DEX price predictor
pub struct PriceImpactPredictor {
    /// Cached pool data by token pair
    pools: HashMap<(Address, Address), Vec<DexPool>>,
}

impl PriceImpactPredictor {
    pub fn new() -> Self {
        Self {
            pools: HashMap::new(),
        }
    }

    /// Register a pool
    pub fn register_pool(&mut self, pool: DexPool) {
        let pair = if pool.token0 < pool.token1 {
            (pool.token0, pool.token1)
        } else {
            (pool.token1, pool.token0)
        };

        self.pools.entry(pair).or_default().push(pool);
    }

    /// Calculate price impact for V2-style AMM
    pub fn calculate_v2_impact(
        &self,
        pool: &DexPool,
        amount_in: U256,
        token_in: Address,
    ) -> PriceImpact {
        let (reserve_in, reserve_out) = if token_in == pool.token0 {
            (pool.reserve0, pool.reserve1)
        } else {
            (pool.reserve1, pool.reserve0)
        };

        // Spot price
        let spot = reserve_out.to::<u128>() as f64 / reserve_in.to::<u128>() as f64;

        // Amount out with fee
        let fee_multiplier = 10000u128 - pool.fee_bps as u128;
        let amount_in_with_fee = amount_in * U256::from(fee_multiplier);
        let numerator = amount_in_with_fee * reserve_out;
        let denominator = reserve_in * U256::from(10000u128) + amount_in_with_fee;
        let amount_out = numerator / denominator;

        // Effective price
        let effective = amount_out.to::<u128>() as f64 / amount_in.to::<u128>() as f64;

        // Impact in basis points
        let impact_bps = ((effective / spot - 1.0) * 10000.0) as i32;

        PriceImpact {
            input_amount: amount_in,
            output_amount: amount_out,
            impact_bps,
            effective_price: effective,
            spot_price: spot,
        }
    }

    /// Find best execution across all DEXes
    pub fn find_best_execution(
        &self,
        token_in: Address,
        token_out: Address,
        amount_in: U256,
    ) -> Option<(DexPool, PriceImpact)> {
        let pair = if token_in < token_out {
            (token_in, token_out)
        } else {
            (token_out, token_in)
        };

        let pools = self.pools.get(&pair)?;

        let mut best: Option<(DexPool, PriceImpact)> = None;

        for pool in pools {
            let impact = match pool.dex {
                DexType::UniswapV2 | DexType::SushiSwap | DexType::PancakeSwap => {
                    self.calculate_v2_impact(pool, amount_in, token_in)
                }
                DexType::UniswapV3 => {
                    // Simplified V3 (would need tick data for accuracy)
                    self.calculate_v2_impact(pool, amount_in, token_in)
                }
                DexType::Curve | DexType::Balancer => {
                    // Use V2 approximation
                    self.calculate_v2_impact(pool, amount_in, token_in)
                }
            };

            if best.is_none() || impact.output_amount > best.as_ref().unwrap().1.output_amount {
                best = Some((pool.clone(), impact));
            }
        }

        best
    }

    /// Detect arbitrage opportunity across DEXes
    pub fn detect_arbitrage(
        &self,
        token_a: Address,
        token_b: Address,
        amount: U256,
    ) -> Option<ArbitrageOpportunity> {
        let pair = if token_a < token_b {
            (token_a, token_b)
        } else {
            (token_b, token_a)
        };

        let pools = self.pools.get(&pair)?;

        if pools.len() < 2 {
            return None;
        }

        // Find best buy and best sell prices
        let mut best_buy: Option<(DexPool, PriceImpact)> = None;
        let mut best_sell: Option<(DexPool, PriceImpact)> = None;

        for pool in pools {
            let buy_impact = self.calculate_v2_impact(pool, amount, token_a);
            let sell_impact = self.calculate_v2_impact(pool, amount, token_b);

            if best_buy.is_none()
                || buy_impact.output_amount > best_buy.as_ref().unwrap().1.output_amount
            {
                best_buy = Some((pool.clone(), buy_impact));
            }

            if best_sell.is_none()
                || sell_impact.output_amount > best_sell.as_ref().unwrap().1.output_amount
            {
                best_sell = Some((pool.clone(), sell_impact));
            }
        }

        let (buy_pool, buy_impact) = best_buy?;
        let (sell_pool, _sell_impact) = best_sell?;

        // Check if same pool (no arb)
        if buy_pool.address == sell_pool.address {
            return None;
        }

        // Calculate profit: buy on one, sell on other
        // Amount A -> Amount B (buy pool) -> Amount A' (sell pool)
        let final_amount = self
            .calculate_v2_impact(&sell_pool, buy_impact.output_amount, token_b)
            .output_amount;

        if final_amount > amount {
            let profit = final_amount - amount;
            return Some(ArbitrageOpportunity {
                token: token_a,
                buy_pool: buy_pool.address,
                sell_pool: sell_pool.address,
                input_amount: amount,
                expected_profit: profit,
                buy_dex: buy_pool.dex,
                sell_dex: sell_pool.dex,
            });
        }

        None
    }
}

impl Default for PriceImpactPredictor {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct ArbitrageOpportunity {
    pub token: Address,
    pub buy_pool: Address,
    pub sell_pool: Address,
    pub input_amount: U256,
    pub expected_profit: U256,
    pub buy_dex: DexType,
    pub sell_dex: DexType,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_pool(
        addr: &str,
        reserve0: u128,
        reserve1: u128,
        fee: u16,
        dex: DexType,
    ) -> DexPool {
        DexPool {
            address: addr.parse().unwrap(),
            dex,
            token0: "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
                .parse()
                .unwrap(), // WETH
            token1: "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
                .parse()
                .unwrap(), // USDC
            reserve0: U256::from(reserve0),
            reserve1: U256::from(reserve1),
            fee_bps: fee,
            liquidity: U256::ZERO,
        }
    }

    #[test]
    fn test_v2_price_impact() {
        let predictor = PriceImpactPredictor::new();

        // 1000 WETH, 3M USDC, 0.3% fee
        let pool = create_test_pool(
            "0x1111111111111111111111111111111111111111",
            1000_000000000000000000u128, // 1000 WETH
            3_000_000_000000u128,        // 3M USDC
            30,
            DexType::UniswapV2,
        );

        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
            .parse()
            .unwrap();

        // Swap 1 WETH
        let impact =
            predictor.calculate_v2_impact(&pool, U256::from(1_000000000000000000u128), weth);

        // Should get ~2997 USDC (spot = 3000, minus fee and impact)
        assert!(impact.output_amount > U256::from(2970_000000u128));
        assert!(impact.output_amount < U256::from(3000_000000u128));
        assert!(impact.impact_bps < 0); // Negative impact
    }

    #[test]
    fn test_arbitrage_detection() {
        let mut predictor = PriceImpactPredictor::new();

        // Pool 1: WETH/USDC at 3000
        predictor.register_pool(create_test_pool(
            "0x1111111111111111111111111111111111111111",
            1000_000000000000000000u128,
            3_000_000_000000u128,
            30,
            DexType::UniswapV2,
        ));

        // Pool 2: WETH/USDC at 3100 (price discrepancy!)
        predictor.register_pool(create_test_pool(
            "0x2222222222222222222222222222222222222222",
            1000_000000000000000000u128,
            3_100_000_000000u128,
            30,
            DexType::SushiSwap,
        ));

        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
            .parse()
            .unwrap();
        let usdc: Address = "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
            .parse()
            .unwrap();

        let arb = predictor.detect_arbitrage(
            weth,
            usdc,
            U256::from(10_000000000000000000u128), // 10 WETH
        );

        // Should detect arbitrage due to price difference
        assert!(arb.is_some());
        let arb = arb.unwrap();
        assert!(arb.expected_profit > U256::ZERO);
    }
}
