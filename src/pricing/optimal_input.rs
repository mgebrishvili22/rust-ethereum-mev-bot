use crate::pricing::math::calculate_profit_with_costs as calculate_profit;
use crate::state::pool::Pool;
/// Optimal Input Calculator
///
/// Ã¡Æ’â€Ã¡Æ’Â¡ Ã¡Æ’â€ºÃ¡Æ’ÂÃ¡Æ’â€œÃ¡Æ’Â£Ã¡Æ’Å¡Ã¡Æ’Ëœ Ã¡Æ’ËœÃ¡Æ’â€”Ã¡Æ’â€¢Ã¡Æ’Å¡Ã¡Æ’ËœÃ¡Æ’Â¡ optimal input amount-Ã¡Æ’Â¡ arbitrage opportunities-Ã¡Æ’Â¡Ã¡Æ’â€”Ã¡Æ’â€¢Ã¡Æ’ËœÃ¡Æ’Â¡
/// Ã¡Æ’â€™Ã¡Æ’ÂÃ¡Æ’ËœÃ¡Æ’â€”Ã¡Æ’â€¢Ã¡Æ’ÂÃ¡Æ’Å¡Ã¡Æ’ËœÃ¡Æ’Â¡Ã¡Æ’Â¬Ã¡Æ’ËœÃ¡Æ’Å“Ã¡Æ’â€Ã¡Æ’â€˜Ã¡Æ’Â¡:
/// - Slippage (price impact from large trades)
/// - DEX fees (0.3% Uniswap V2, 0.05%/0.3%/1% V3, etc)
/// - Gas costs (base fee + priority fee)
/// - Flash loan fees (0.09% Aave)
///
/// Goal: Ã¡Æ’ËœÃ¡Æ’Å¾Ã¡Æ’ÂÃ¡Æ’â€¢Ã¡Æ’ÂÃ¡Æ’Â¡ input amount Ã¡Æ’Â Ã¡Æ’ÂÃ¡Æ’â€ºÃ¡Æ’â€Ã¡Æ’Å¡Ã¡Æ’ËœÃ¡Æ’Âª Ã¡Æ’â€ºÃ¡Æ’ÂÃ¡Æ’Â¥Ã¡Æ’Â¡Ã¡Æ’ËœÃ¡Æ’â€ºÃ¡Æ’ÂÃ¡Æ’Å¡Ã¡Æ’Â£Ã¡Æ’Â Ã¡Æ’â€Ã¡Æ’â€˜Ã¡Æ’Â¡ NET profit = Gross Profit - All Costs
use alloy::primitives::{Address, U256};

/// Gas price estimation (gwei)
pub struct GasEstimate {
    pub base_fee_gwei: f64,
    pub priority_fee_gwei: f64,
    pub eth_price_usd: f64,
}

impl GasEstimate {
    pub fn total_gas_cost_wei(&self, gas_limit: u128) -> u128 {
        let total_gwei = self.base_fee_gwei + self.priority_fee_gwei;
        let wei_per_gas = (total_gwei * 1e9) as u128;
        gas_limit * wei_per_gas
    }

    pub fn total_gas_cost_usd(&self, gas_limit: u128) -> f64 {
        let cost_wei = self.total_gas_cost_wei(gas_limit);
        let cost_eth = cost_wei as f64 / 1e18;
        cost_eth * self.eth_price_usd
    }
}

/// Calculates optimal input for a 3-hop cycle considering ALL costs
///
/// Returns (optimal_input_wei, expected_net_profit_wei)
pub fn calculate_optimal_input_with_costs(
    pool1: &Pool,
    pool2: &Pool,
    pool3: &Pool,
    token_in: Address,
    gas_estimate: &GasEstimate,
    gas_limit: u128,         // Expected gas usage for the arbitrage
    flash_loan_fee_bps: u32, // Flash loan fee in basis points (9 = 0.09%)
) -> (U256, U256) {
    // Estimate reserves to set search bounds
    let reserve1 = estimate_reserve_in(pool1, token_in);

    // 1. Define search range
    // Max input: 40% of first pool reserve (beyond this, slippage kills profit)
    let max_input = reserve1 * 40 / 100; // 2026: 50%->40% more conservative for high gas times
    if max_input < 1000 {
        return (U256::ZERO, U256::ZERO); // Pool too small
    }

    // 2. Calculate fixed costs (in wei)
    let gas_cost_wei = gas_estimate.total_gas_cost_wei(gas_limit) as i128;

    // 3. Golden Section Search for optimal input
    let phi_inv = 0.61803398875f64;
    let mut a = 0u128;
    let mut b = max_input;

    let mut c = (b as f64 - (b - a) as f64 * phi_inv) as u128;
    let mut d = (a as f64 + (b - a) as f64 * phi_inv) as u128;

    let mut profit_c = calculate_net_profit(
        c,
        pool1,
        pool2,
        pool3,
        token_in,
        gas_cost_wei,
        flash_loan_fee_bps,
    );
    let mut profit_d = calculate_net_profit(
        d,
        pool1,
        pool2,
        pool3,
        token_in,
        gas_cost_wei,
        flash_loan_fee_bps,
    );

    // 15 iterations for convergence
    for _ in 0..20 {
        // 2026: 15->20 iterations for better precision
        if profit_c > profit_d {
            b = d;
            d = c;
            profit_d = profit_c;
            c = (b as f64 - (b - a) as f64 * phi_inv) as u128;
            profit_c = calculate_net_profit(
                c,
                pool1,
                pool2,
                pool3,
                token_in,
                gas_cost_wei,
                flash_loan_fee_bps,
            );
        } else {
            a = c;
            c = d;
            profit_c = profit_d;
            d = (a as f64 + (b - a) as f64 * phi_inv) as u128;
            profit_d = calculate_net_profit(
                d,
                pool1,
                pool2,
                pool3,
                token_in,
                gas_cost_wei,
                flash_loan_fee_bps,
            );
        }
    }

    // 4. Return best result
    let (best_input, best_net_profit) = if profit_c > profit_d {
        (c, profit_c)
    } else {
        (d, profit_d)
    };

    // 5. Only return if profitable after all costs
    if best_net_profit > 0 {
        // CRITICAL: Check bounds before casting i128 to u128
        // If profit is unrealistically high (>1000 ETH), something is wrong
        let max_realistic_profit = 1000u128 * 10u128.pow(18); // 1000 ETH in wei

        // FIXED: Safe comparison without overflow
        // FIXED: Proper bounds check - negative profits already handled by outer if
        // FIXED #5: Check negative before casting i128 to u128
        if (best_net_profit as u128) > max_realistic_profit {
            // Bad calculation, return zero
            return (U256::ZERO, U256::ZERO);
        }

        (U256::from(best_input), U256::from(best_net_profit as u128))
    } else {
        (U256::ZERO, U256::ZERO)
    }
}

/// Calculate NET profit = Gross Profit - Gas Cost - Flash Loan Fee
fn calculate_net_profit(
    amount_in: u128,
    pool1: &Pool,
    pool2: &Pool,
    pool3: &Pool,
    token_in: Address,
    gas_cost_wei: i128,
    flash_loan_fee_bps: u32,
) -> i128 {
    if amount_in == 0 {
        return 0;
    }

    // 1. Calculate gross profit (with DEX fees already included in get_amount_out)
    let gross_profit = calculate_profit(amount_in, pool1, pool2, pool3, token_in);

    if gross_profit <= 0 {
        return gross_profit; // Not even profitable before costs
    }

    // 2. Calculate flash loan fee
    // Fee = amount_in * (fee_bps / 10000)
    let flash_fee = (amount_in as f64 * (flash_loan_fee_bps as f64 / 10_000.0)) as i128;

    // 3. Calculate slippage cost (already in price impact, but add safety buffer)
    // For large trades, add 1% buffer
    let reserve1 = estimate_reserve_in(pool1, token_in);
    let slippage_buffer = if reserve1 > 0 && amount_in > reserve1 / 10 {
        (gross_profit as f64 * 0.01) as i128 // 1% safety margin
    } else {
        0
    };

    // 4. Net profit = Gross - Gas - Flash Fee - Slippage Buffer

    gross_profit - gas_cost_wei - flash_fee - slippage_buffer
}

fn estimate_reserve_in(pool: &Pool, token_in: Address) -> u128 {
    match &pool.variant {
        crate::state::pool::PoolVariant::UniswapV2(v2) => {
            if pool.token0 == token_in {
                v2.reserve0
            } else {
                v2.reserve1
            }
        }
        crate::state::pool::PoolVariant::UniswapV3(v3) => {
            // Estimate reserve from liquidity and price
            let l = U256::from(v3.liquidity);
            let p = v3.sqrt_price_x96;
            let q96 = U256::from(1) << 96;

            if pool.token0 == token_in {
                // Token0 is x = L * 2^96 / P
                if p.is_zero() {
                    return 0;
                }
                let res: U256 = (l * q96) / p;
                res.try_into().unwrap_or(u128::MAX)
            } else {
                // Token1 is y = L * P / 2^96
                let res: U256 = (l * p) / q96;
                res.try_into().unwrap_or(u128::MAX)
            }
        }
        _ => 0,
    }
}

/// Sandwich-specific optimal input calculator
///
/// For sandwich attacks, we need to consider:
/// - Frontrun gas + backrun gas (2 transactions)
/// - Victim's trade size and slippage tolerance
/// - Price impact on victim's execution
pub fn calculate_optimal_sandwich_input(
    victim_amount_in: u128,
    pool_reserve_in: u128,
    pool_reserve_out: u128,
    fee_bps: u32,
    gas_estimate: &GasEstimate,
) -> (u128, i128) {
    // Sandwich optimal input is typically 10-30% of victim's size
    // Too small: not enough profit
    // Too large: push price too high, victim reverts

    let min_input = victim_amount_in / 20; // 5% of victim
    let max_input = victim_amount_in / 2; // 50% of victim (aggressive)

    if max_input < 1000 {
        return (0, 0);
    }

    // Gas cost for sandwich (frontrun + backrun = 2 swaps)
    let sandwich_gas_limit = 300_000; // ~150k per swap
    let gas_cost_wei = gas_estimate.total_gas_cost_wei(sandwich_gas_limit) as i128;

    // Binary search for optimal (faster than golden section for sandwich)
    let mut best_input = 0u128;
    let mut best_profit = 0i128;

    let steps = 10;
    for i in 0..steps {
        let test_input = min_input + (max_input - min_input) * i / steps;

        // Simulate profit
        let profit = simulate_sandwich_profit(
            test_input,
            victim_amount_in,
            pool_reserve_in,
            pool_reserve_out,
            fee_bps,
            gas_cost_wei,
        );

        if profit > best_profit {
            best_profit = profit;
            best_input = test_input;
        }
    }

    if best_profit > 0 {
        (best_input, best_profit)
    } else {
        (0, 0)
    }
}

/// Simulate sandwich profit
fn simulate_sandwich_profit(
    frontrun_amount: u128,
    victim_amount: u128,
    reserve_in: u128,
    reserve_out: u128,
    fee_bps: u32,
    gas_cost_wei: i128,
) -> i128 {
    if frontrun_amount == 0 {
        return 0;
    }

    // Uniswap V2 formula with fees: amountOut = (amountIn * 997 * reserveOut) / (reserveIn * 1000 + amountIn * 997)
    let fee_multiplier = 10_000 - fee_bps; // 9970 for 0.3% fee

    // Step 1: Frontrun buy
    let numerator1 = frontrun_amount
        .saturating_mul(fee_multiplier as u128)
        .saturating_mul(reserve_out);
    let denominator1 = reserve_in
        .saturating_mul(10_000)
        .saturating_add(frontrun_amount.saturating_mul(fee_multiplier as u128));

    if denominator1 == 0 {
        return 0;
    }

    let tokens_out_frontrun = numerator1 / denominator1;

    // Update reserves after frontrun
    let reserve_in_after_frontrun = reserve_in + frontrun_amount;
    let reserve_out_after_frontrun = reserve_out.saturating_sub(tokens_out_frontrun);

    // Step 2: Victim buys (pushes price higher)
    let numerator2 = victim_amount
        .saturating_mul(fee_multiplier as u128)
        .saturating_mul(reserve_out_after_frontrun);
    let denominator2 = reserve_in_after_frontrun
        .saturating_mul(10_000)
        .saturating_add(victim_amount.saturating_mul(fee_multiplier as u128));

    if denominator2 == 0 {
        return 0;
    }

    let tokens_out_victim = numerator2 / denominator2;

    // Update reserves after victim
    let reserve_in_after_victim = reserve_in_after_frontrun + victim_amount;
    let reserve_out_after_victim = reserve_out_after_frontrun.saturating_sub(tokens_out_victim);

    // Step 3: Backrun sell (sell tokens at inflated price)
    // We sell tokens_out_frontrun back
    let numerator3 = tokens_out_frontrun
        .saturating_mul(fee_multiplier as u128)
        .saturating_mul(reserve_in_after_victim);
    let denominator3 = reserve_out_after_victim
        .saturating_mul(10_000)
        .saturating_add(tokens_out_frontrun.saturating_mul(fee_multiplier as u128));

    if denominator3 == 0 {
        return 0;
    }

    let tokens_back = numerator3 / denominator3;

    // Gross profit = tokens_back - frontrun_amount
    let gross_profit = (tokens_back as i128) - (frontrun_amount as i128);

    // Net profit = Gross - Gas

    gross_profit - gas_cost_wei
}
