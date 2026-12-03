#![allow(unused)]
use alloy::primitives::{Address, U256};
use crate::state::pool::{Pool, PoolVariant};

/// Newton-Raphson Solver for 3-Hop Cyclic Arbitrage
/// 
/// We want to maximize Profit P(x) = Output(x) - Input(x)
/// Max profit occurs when P'(x) = 0, i.e., Marginal Output = Marginal Input
/// Since Input(x) = x, Marginal Input = 1 (plus flash loan fee)
/// So we solve for: d(Output)/dx = 1 + fee
/// 
/// Chain Rule for 3 Hops:
/// y1 = f1(x)
/// y2 = f2(y1)
/// y3 = f3(y2)
/// 
/// dy3/dx = f3'(y2) * f2'(y1) * f1'(x)
/// 
/// We define a function F(x) = dy3/dx - (1 + fee)
/// We want to find root of F(x) = 0 using Newton-Raphson:
/// x_{n+1} = x_n - F(x_n) / F'(x_n)
/// 
/// However, F'(x) (second derivative) is complex and expensive.
/// We can use the Secant Method or a simplified gradient step.
/// Given the convex nature of Uniswap curves, a simple binary search or 
/// gradient ascent on Profit is often more robust and sufficient for integer math.
/// 
/// Here we implement a hybrid approach:
/// 1. Calculate gradient (marginal return)
/// 2. If > 1+fee, increase input
/// 3. If < 1+fee, decrease input
/// 
/// For "MEV Bot" speed, we use integer math with scaled precision.

const FEE_BPS: u128 = 30; // 0.3%
const FEE_DENOM: u128 = 10000;
const FLASH_LOAN_FEE_BPS: u128 = 9; // 0.09% (Aave) - adjustable

#[derive(Debug, Clone, Copy)]
struct V2PoolState {
    reserve_in: u128,
    reserve_out: u128,
}

/// Solves for the optimal input amount for a 3-hop cycle
/// Returns U256::ZERO if no profitable input found
pub fn solve_3_hop_optimal(
    pool1: &Pool,
    pool2: &Pool,
    pool3: &Pool,
    token_in: alloy::primitives::Address,
) -> U256 {
    // 1. Extract reserves in correct direction
    // We need to know which token is 'in' for each pool
    // This requires traversing the path.
    // For simplicity here, we assume the caller has ordered pools correctly 
    // and we just need to match tokens.
    
    let p1 = match extract_v2_reserves(pool1, token_in) {
        Some(p) => p,
        None => return U256::ZERO,
    };
    
    // Output of pool1 is input of pool2
    let token_out_1 = if pool1.token0 == token_in { pool1.token1 } else { pool1.token0 };
    let p2 = match extract_v2_reserves(pool2, token_out_1) {
        Some(p) => p,
        None => return U256::ZERO,
    };

    let token_out_2 = if pool2.token0 == token_out_1 { pool2.token1 } else { pool2.token0 };
    let p3 = match extract_v2_reserves(pool3, token_out_2) {
        Some(p) => p,
        None => return U256::ZERO,
    };

    // 2. Newton-Raphson / Iterative Solver
    // Start with a reasonable guess (e.g., 1 ETH or 1% of reserve)
    // Better guess: Geometric mean of reserves? 
    // Let's start small to avoid overshooting.
    let mut x: u128 = p1.reserve_in / 100; // 1% of pool 1 reserve
    if x == 0 { x = 1_000_000_000_000_000_000; } // 1 unit fallback

    for _ in 0..5 { // Max 5 iterations
        let (profit, gradient) = calculate_profit_and_gradient(x, p1, p2, p3);
        
        // Target gradient is 1.0 (plus flash loan fee)
        // We work in scaled integers (1e18 = 1.0)
        let target_gradient = 1_000_000_000_000_000_000u128 + (FLASH_LOAN_FEE_BPS * 1_000_000_000_000_000_000u128 / 10000);
        
        if gradient == target_gradient {
            break;
        }

        // Simple step update (quasi-Newton)
        // x_new = x * (gradient / target) ^ k
        // This is a heuristic that works well for CPMM
        // If gradient > target, we should increase x
        // If gradient < target, we should decrease x
        
        if gradient > target_gradient {
            // Increase x
            // Don't jump too fast
            let increase = x / 2; 
            x = x.saturating_add(increase);
        } else {
            // Decrease x
            let decrease = x / 2;
            x = x.saturating_sub(decrease);
        }
        
        // Sanity check bounds
        if x > p1.reserve_in {
            x = p1.reserve_in / 2;
        }
        if x == 0 {
            return U256::ZERO;
        }
    }

    // Final verification
    let (final_profit, _) = calculate_profit_and_gradient(x, p1, p2, p3);
    if final_profit > 0 {
        U256::from(x)
    } else {
        U256::ZERO
    }
}

fn extract_v2_reserves(pool: &Pool, token_in: alloy::primitives::Address) -> Option<V2PoolState> {
    match &pool.variant {
        PoolVariant::UniswapV2(v2) => {
            if pool.token0 == token_in {
                Some(V2PoolState { reserve_in: v2.reserve0, reserve_out: v2.reserve1 })
            } else if pool.token1 == token_in {
                Some(V2PoolState { reserve_in: v2.reserve1, reserve_out: v2.reserve0 })
            } else {
                None
            }
        },
        PoolVariant::UniswapV3(_) | 
        PoolVariant::UniswapV4(_) | 
        PoolVariant::BalancerV2(_) | 
        PoolVariant::Bancor(_) | 
        PoolVariant::Curve(_) |
        PoolVariant::FluidDex(_) |
        PoolVariant::Dodo(_) |
        PoolVariant::Maverick(_) |
        PoolVariant::AaveV3(_) |
        PoolVariant::MakerPSM(_) |
        PoolVariant::CurveV2(_) |
        PoolVariant::CowSwapSettlement(_) => None, // Only V2 supported for this function
    }
}

/// Calculates profit and the gradient (marginal return) at input x
/// Returns (profit, gradient_scaled_1e18)
fn calculate_profit_and_gradient(
    amount_in: u128,
    p1: V2PoolState,
    p2: V2PoolState,
    p3: V2PoolState
) -> (i128, u128) {
    // 1. Calculate amounts out
    let out1 = get_amount_out_u128(amount_in, p1.reserve_in, p1.reserve_out);
    let out2 = get_amount_out_u128(out1, p2.reserve_in, p2.reserve_out);
    let out3 = get_amount_out_u128(out2, p3.reserve_in, p3.reserve_out);

    // 2. Calculate Profit
    // Profit = Output - Input - FlashLoanFee
    let flash_fee = amount_in * FLASH_LOAN_FEE_BPS / 10000;
    let profit = (out3 as i128) - (amount_in as i128) - (flash_fee as i128);

    // 3. Calculate Gradient (Chain Rule)
    // dy3/dx = dy3/dy2 * dy2/dy1 * dy1/dx
    // dy/dx for Uniswap = (r_out * r_in * 997 * 1000) / (r_in * 1000 + x * 997)^2
    // This is prone to overflow with u128. We need careful scaling.
    
    let g1 = get_derivative(amount_in, p1.reserve_in, p1.reserve_out);
    let g2 = get_derivative(out1, p2.reserve_in, p2.reserve_out);
    let g3 = get_derivative(out2, p3.reserve_in, p3.reserve_out);

    // Total gradient = g1 * g2 * g3
    // Since g values are scaled by 1e9 (to keep precision), we divide by 1e18 eventually
    // Let's say get_derivative returns scaled by 1e6
    
    // Using u128 for product of three 1e6 scaled numbers fits in u128 (1e18)
    let gradient = (g1 * g2 / 1_000_000) * g3 / 1_000_000; // Result scaled by 1e6

    // Rescale to 1e18 for comparison
    let gradient_1e18 = gradient * 1_000_000_000_000;

    (profit, gradient_1e18)
}

/// Basic V2 amount out for u128
fn get_amount_out_u128(amount_in: u128, reserve_in: u128, reserve_out: u128) -> u128 {
    if amount_in == 0 { return 0; }
    let amount_in_with_fee = amount_in * 997;
    let numerator = amount_in_with_fee * reserve_out;
    let denominator = (reserve_in * 1000) + amount_in_with_fee;
    if denominator == 0 { return 0; }
    numerator / denominator
}

/// Calculate derivative dy/dx scaled by 1e6
/// y = (x * 997 * Rout) / (Rin * 1000 + x * 997)
/// y' = (997 * 1000 * Rin * Rout) / (Rin * 1000 + x * 997)^2
fn get_derivative(amount_in: u128, reserve_in: u128, reserve_out: u128) -> u128 {
    let numerator_part = 997 * 1000 * reserve_in; // Risk of overflow? 
    // reserve_in can be 1e24 (1M ETH). 1e24 * 1e6 = 1e30. u128 max is 3e38. Safe.
    
    // We need to multiply by reserve_out. 1e30 * 1e24 = 1e54. OVERFLOW.
    // We must reduce precision or use U256 for intermediate calculation.
    // Since we want "Zero Allocation", we can use U256 from alloy which is stack allocated (4 u64s).
    
    let r_in = U256::from(reserve_in);
    let r_out = U256::from(reserve_out);
    let amt_in = U256::from(amount_in);
    
    let num = r_in * r_out * U256::from(997000);
    
    let denom_base = (r_in * U256::from(1000)) + (amt_in * U256::from(997));
    let denom = denom_base * denom_base;
    
    if denom.is_zero() { return 0; }
    
    // Scale by 1e6 for precision
    let scaled_num = num * U256::from(1_000_000);
    let res = scaled_num / denom;
    
    // Convert back to u128
    res.try_into().unwrap_or(u128::MAX)
}

#[derive(Debug, Clone)]
pub struct ProfitEstimate {
    pub gross_profit_usd: f64,
    pub net_profit_usd: f64,
    pub gas_cost_usd: f64,
    pub flash_loan_fee_usd: f64,
    pub slippage_loss_usd: f64,
}

/// Calculate comprehensive profit estimate including all costs
pub fn calculate_profit_with_costs(
    gross_profit_token: f64,
    token_price_usd: f64,
    gas_used: u64,
    base_fee_wei: u128,
    eth_price_usd: f64,
    flash_loan_amount_usd: f64,
    slippage_tolerance_bps: u32,
) -> ProfitEstimate {
    let gross_profit_usd = gross_profit_token * token_price_usd;
    
    // Gas Cost
    // Cost = GasUsed * BaseFee * ETH Price
    // We assume priority fee is negligible for estimation or included in base_fee buffer
    let gas_cost_eth = (gas_used as f64) * (base_fee_wei as f64) / 1e18;
    let gas_cost_usd = gas_cost_eth * eth_price_usd;

    // Flash Loan Fee (Aave V3 is 0.09% = 9 bps, Balancer is 0%)
    // We use 0.09% as conservative estimate
    let flash_loan_fee_usd = flash_loan_amount_usd * 0.0009;

    // Slippage Loss
    // We assume we lose some value due to slippage
    let slippage_loss_usd = gross_profit_usd * (slippage_tolerance_bps as f64 / 10000.0);

    let net_profit_usd = gross_profit_usd - gas_cost_usd - flash_loan_fee_usd - slippage_loss_usd;

    ProfitEstimate {
        gross_profit_usd,
        net_profit_usd,
        gas_cost_usd,
        flash_loan_fee_usd,
        slippage_loss_usd,
    }
}
