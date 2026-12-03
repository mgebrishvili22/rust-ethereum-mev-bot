//! Optimal Input Calculator for All Strategies
//! 
//! This module provides mathematical optimization for finding the best trade size
//! that maximizes net profit after all costs (gas, fees, slippage).


/// Strategy-agnostic optimal input calculator using Golden Section Search
/// 
/// # Arguments
/// * `profit_fn` - Function that calculates net profit for a given input amount
/// * `min_input` - Minimum trade amount (usually min profitable threshold)
/// * `max_input` - Maximum trade amount (liquidity limit or capital constraint)
/// * `iterations` - Number of search iterations (20 recommended)
/// 
/// # Returns
/// (optimal_input, max_net_profit)
pub fn find_optimal_input<F>(
    profit_fn: F,
    min_input: u128,
    max_input: u128,
    iterations: usize,
) -> (u128, i128)
where
    F: Fn(u128) -> i128,
{
    if max_input <= min_input {
        return (0, 0);
    }

    // Golden ratio for efficient search
    let phi_inv = 0.61803398875f64;
    
    let mut a = min_input;
    let mut b = max_input;
    
    let mut c = (b as f64 - (b - a) as f64 * phi_inv) as u128;
    let mut d = (a as f64 + (b - a) as f64 * phi_inv) as u128;
    
    let mut profit_c = profit_fn(c);
    let mut profit_d = profit_fn(d);
    
    for _ in 0..iterations {
        if profit_c > profit_d {
            b = d;
            d = c;
            profit_d = profit_c;
            c = (b as f64 - (b - a) as f64 * phi_inv) as u128;
            profit_c = profit_fn(c);
        } else {
            a = c;
            c = d;
            profit_c = profit_d;
            d = (a as f64 + (b - a) as f64 * phi_inv) as u128;
            profit_d = profit_fn(d);
        }
    }
    
    // Return best result
    if profit_c > profit_d {
        (c, profit_c)
    } else {
        (d, profit_d)
    }
}

/// JIT Liquidity Optimal Calculator
/// 
/// Finds the optimal liquidity amount to provide for JIT based on:
/// - Victim swap size
/// - Pool fee tier
/// - Gas costs
/// - Flash loan fees
pub struct JitOptimalCalculator {
    pub gas_price_wei: u128,
    pub eth_price_usd: f64,
}

impl JitOptimalCalculator {
    pub fn new(gas_price_wei: u128, eth_price_usd: f64) -> Self {
        Self {
            gas_price_wei,
            eth_price_usd,
        }
    }
    
    /// Calculate optimal liquidity to provide for a JIT opportunity
    /// 
    /// # Arguments
    /// * `victim_swap_amount` - Size of the victim's swap in wei
    /// * `fee_tier` - Pool fee tier (500, 3000, or 10000)
    /// * `gas_limit` - Estimated gas for mint+burn (~400k-500k)
    /// * `use_balancer` - If true, assumes 0% flash loan fee (Balancer)
    /// 
    /// # Returns
    /// (optimal_liquidity, expected_net_profit, profit_usd)
    pub fn calculate_optimal_jit(
        &self,
        victim_swap_amount: u128,
        fee_tier: u32,
        gas_limit: u64,
        use_balancer: bool,
    ) -> (u128, i128, f64) {
        // CONCENTRATED LIQUIDITY JIT MODEL:
        // In a narrow 1-2 tick range, our JIT position captures ~85% of swap fees
        // because existing liquidity is spread across many ticks.
        
        // Total fee the pool charges on the victim swap
        let fee_revenue = victim_swap_amount
            .checked_mul(fee_tier as u128)
            .unwrap_or(0)
            / 1_000_000;
        
        // Our concentrated position captures ~85% of the swap fee
        let captured_fee = fee_revenue * 85 / 100;
        
        // Gas cost
        let gas_cost = (gas_limit as u128) * self.gas_price_wei;
        
        // Flash loan fee (Balancer = 0, Aave = 0.09%)
        let optimal_liquidity = victim_swap_amount.saturating_mul(2);
        let flash_fee = if use_balancer { 0u128 } else { (optimal_liquidity * 9) / 10_000 };
        
        // Net profit = captured fees - gas - flash loan fee
        let net_profit = captured_fee as i128 - gas_cost as i128 - flash_fee as i128;
        
        // Convert to USD
        let profit_eth = net_profit as f64 / 1e18;
        let profit_usd = if self.eth_price_usd > 0.0 && !self.eth_price_usd.is_nan() {
            profit_eth * self.eth_price_usd
        } else {
            0.0
        };
        
        (optimal_liquidity, net_profit, profit_usd)
    }
    
    /// Quick check if JIT is viable before detailed calculation
    pub fn is_jit_viable(
        &self,
        victim_swap_amount: u128,
        fee_tier: u32,
        gas_limit: u64,
    ) -> bool {
        // Concentrated JIT captures ~85% of swap fees in narrow tick range
        let fee_revenue = victim_swap_amount
            .checked_mul(fee_tier as u128)
            .unwrap_or(0)
            / 1_000_000;
        let captured = fee_revenue * 85 / 100;
        let gas_cost = (gas_limit as u128) * self.gas_price_wei;
        captured > gas_cost
    }
}

/// Sandwich Attack Optimal Calculator
pub struct SandwichOptimalCalculator {
    pub gas_price_wei: u128,
    pub eth_price_usd: f64,
}

impl SandwichOptimalCalculator {
    pub fn new(gas_price_wei: u128, eth_price_usd: f64) -> Self {
        Self {
            gas_price_wei,
            eth_price_usd,
        }
    }
    
    /// Calculate optimal frontrun amount for sandwich attack
    pub fn calculate_optimal_sandwich(
        &self,
        victim_amount: u128,
        pool_reserve_in: u128,
        pool_reserve_out: u128,
        fee_bps: u32,
        gas_limit_total: u64,
    ) -> (u128, i128, f64) {
        let max_frontrun = pool_reserve_in / 2;
        let min_frontrun = (victim_amount / 100).max(1_000_000_000_000_000); // At least 0.001 ETH
        
        if max_frontrun <= min_frontrun {
            return (0, 0, 0.0);
        }
        
        let gas_cost = (gas_limit_total as u128) * self.gas_price_wei;
        let fee_factor = 10_000u128 - fee_bps as u128;
        
        let profit_fn = |frontrun_amount: u128| -> i128 {
            // 1. Our frontrun output
            let amount_in_with_fee = frontrun_amount * fee_factor;
            let numerator = amount_in_with_fee * pool_reserve_out;
            let denominator = pool_reserve_in * 10_000 + amount_in_with_fee;
            let our_output = numerator / denominator;
            
            // 2. New reserves after frontrun
            let new_reserve_in = pool_reserve_in + frontrun_amount;
            let new_reserve_out = pool_reserve_out - our_output;
            
            // 3. Victim's swap
            let victim_in_with_fee = victim_amount * fee_factor;
            let victim_numerator = victim_in_with_fee * new_reserve_out;
            let victim_denominator = new_reserve_in * 10_000 + victim_in_with_fee;
            let victim_output = victim_numerator / victim_denominator;
            
            // 4. Reserves after victim
            let final_reserve_in = new_reserve_in + victim_amount;
            let final_reserve_out = new_reserve_out - victim_output;
            
            // 5. Our backrun
            let backrun_in_with_fee = our_output * fee_factor;
            let backrun_numerator = backrun_in_with_fee * final_reserve_in;
            let backrun_denominator = final_reserve_out * 10_000 + backrun_in_with_fee;
            let backrun_output = backrun_numerator / backrun_denominator;
            
            // 6. Net profit
            let gross_profit = backrun_output as i128 - frontrun_amount as i128;
            gross_profit - gas_cost as i128
        };
        
        let (optimal_frontrun, max_profit) = find_optimal_input(
            profit_fn,
            min_frontrun,
            max_frontrun,
            20,
        );
        
        let profit_eth = max_profit as f64 / 1e18;
        let profit_usd = profit_eth * self.eth_price_usd;
        
        (optimal_frontrun, max_profit, profit_usd)
    }
}

/// Cyclic Arbitrage Optimal Calculator
pub fn calculate_cyclic_optimal_input(
    reserve1_in: u128,
    profit_fn: impl Fn(u128) -> i128,
) -> (u128, i128) {
    let max_input = reserve1_in * 40 / 100;
    let min_input = 10u128.pow(15); // 0.001 ETH minimum
    
    find_optimal_input(profit_fn, min_input, max_input, 20)
}

/// Validate that calculated profit is realistic (guards against overflow)
pub fn validate_profit(profit_wei: i128, max_reasonable_eth: f64) -> bool {
    // Guard against overflow - if profit is larger than 1000 ETH, something is wrong
    const MAX_SANE_PROFIT: i128 = 1_000_000_000_000_000_000_000i128; // 1000 ETH
    
    if profit_wei <= 0 || profit_wei > MAX_SANE_PROFIT {
        return false;
    }
    
    let profit_eth = profit_wei as f64 / 1e18;
    profit_eth > 0.0 && profit_eth < max_reasonable_eth
}

/// Convert wei profit to USD
pub fn profit_to_usd(profit_wei: i128, eth_price_usd: f64) -> f64 {
    let profit_eth = profit_wei as f64 / 1e18;
    profit_eth * eth_price_usd
}

