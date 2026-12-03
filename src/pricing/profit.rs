//! NetProfitEngine — The Final Gate Before Execution
//!
//! Every MEV opportunity must pass through this module before execution.
//! It computes the EXACT net profit after ALL costs:
//!
//!   net_profit = gross_profit
//!              - gas_cost          (base_fee + priority_fee) * gas_used
//!              - bribe             (builder tip for bundle inclusion)
//!              - flash_loan_fee    (Aave 0.09%, Balancer 0%)
//!              - slippage_reserve  (safety margin for execution)
//!
//! Only opportunities with positive net_profit get executed.

use tracing::{debug, info};
use std::time::Duration;
use super::dynamic_bribe::DynamicBribeEngine;
use super::victim_classifier::VictimProfile;

const DEFAULT_MIN_NET_PROFIT_USD: f64 = 0.20;

/// Shared floor used by both opportunity filters and the executor's on-chain
/// `minProfit` calculation. A strategy or operator configuration may require more,
/// but the common floor never drops below $0.20.
pub fn effective_min_net_profit_usd(strategy_floor_usd: f64) -> f64 {
    let strategy_floor = if strategy_floor_usd.is_finite() && strategy_floor_usd > 0.0 {
        strategy_floor_usd
    } else {
        DEFAULT_MIN_NET_PROFIT_USD
    };
    let configured_floor = std::env::var("MIN_NET_PROFIT_USD")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_MIN_NET_PROFIT_USD);
    effective_min_net_profit_usd_from_floors(strategy_floor, configured_floor)
}

fn effective_min_net_profit_usd_from_floors(strategy_floor_usd: f64, configured_floor_usd: f64) -> f64 {
    let strategy_floor = if strategy_floor_usd.is_finite() && strategy_floor_usd > 0.0 {
        strategy_floor_usd
    } else {
        DEFAULT_MIN_NET_PROFIT_USD
    };
    let configured_floor = if configured_floor_usd.is_finite() && configured_floor_usd > 0.0 {
        configured_floor_usd
    } else {
        DEFAULT_MIN_NET_PROFIT_USD
    };
    strategy_floor.max(configured_floor).max(DEFAULT_MIN_NET_PROFIT_USD)
}

// ============================================================================
// CORE TYPES
// ============================================================================

/// Complete profit breakdown for an MEV opportunity
#[derive(Debug, Clone)]
pub struct ProfitBreakdown {
    // --- Revenue ---
    /// Raw profit from swap simulation (amount_out - amount_in) in wei
    pub gross_profit_wei: u128,
    /// Gross profit in ETH
    pub gross_profit_eth: f64,
    /// Gross profit in USD
    pub gross_profit_usd: f64,

    // --- Costs ---
    /// Gas cost: (base_fee + priority_fee) * gas_used, in wei
    pub gas_cost_wei: u128,
    /// Gas cost in USD
    pub gas_cost_usd: f64,
    /// Builder bribe for bundle inclusion, in wei
    pub bribe_wei: u128,
    /// Bribe in USD
    pub bribe_usd: f64,
    /// Flash loan fee (e.g., Aave 0.09%), in wei
    pub flash_loan_fee_wei: u128,
    /// Slippage reserve deducted for safety, in wei
    pub slippage_deduction_wei: u128,

    // --- Net Result ---
    /// net = gross - gas - bribe - flash_fee - slippage
    pub net_profit_wei: i128,
    /// Net profit in ETH (can be negative)
    pub net_profit_eth: f64,
    /// Net profit in USD (can be negative)
    pub net_profit_usd: f64,

    // --- Metadata ---
    /// Gas parameters used
    pub gas_params: GasParams,
    /// Bribe percentage applied
    pub bribe_pct: u8,
    /// Whether this opportunity should be executed
    pub should_execute: bool,
    /// Reason if not executing
    pub reject_reason: Option<RejectReason>,
}

/// Gas parameters snapshot
#[derive(Debug, Clone, Copy)]
pub struct GasParams {
    pub base_fee_wei: u128,
    pub priority_fee_wei: u128,
    pub max_fee_wei: u128,
    pub gas_used: u64,
    pub source: GasSource,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GasSource {
    /// From REVM simulation (most accurate)
    Simulation,
    /// From per-pool heuristic constants
    Heuristic,
    /// Strategy-level fallback
    Fallback,
}

impl std::fmt::Display for GasSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GasSource::Simulation => write!(f, "SIM"),
            GasSource::Heuristic => write!(f, "HEUR"),
            GasSource::Fallback => write!(f, "FALLBACK"),
        }
    }
}

/// Why an opportunity was rejected
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RejectReason {
    /// Net profit is negative
    NegativeProfit,
    /// Net profit below minimum threshold
    BelowMinimum,
    /// Gas price too high (above max cap)
    GasTooExpensive,
    /// Gross profit suspiciously high (likely stale data)
    SuspiciouslyHigh,
    /// Flash loan makes it unprofitable
    FlashLoanKillsProfit,
}

/// Strategy type for gas estimation
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MevStrategy {
    CyclicArbitrage { num_hops: u8 },
    Sandwich,
    Backrun,
    JitLiquidity,
    PegArbitrage,
}

/// Pool type for gas cost lookup
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PoolType {
    UniswapV2,
    UniswapV3,
    UniswapV4,
    Curve,
    Balancer,
    FluidDex,
}

/// Flash loan provider selection
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FlashLoanType {
    /// No flash loan needed (have capital)
    None,
    /// Balancer: 0% fee (best!)
    Balancer,
    /// Aave V3 premium: 0.05%
    AaveV3Premium,
    /// Aave V3 standard: 0.09%
    AaveV3,
    /// Uniswap V3 flash: pool fee rate
    UniswapV3Flash { fee_bps: u32 },
}

impl FlashLoanType {
    /// Get fee in basis points (1 bp = 0.01%)
    pub fn fee_bps(&self) -> u32 {
        match self {
            FlashLoanType::None => 0,
            FlashLoanType::Balancer => 0,
            FlashLoanType::AaveV3Premium => 5,
            FlashLoanType::AaveV3 => 9,
            FlashLoanType::UniswapV3Flash { fee_bps } => *fee_bps,
        }
    }

    /// Calculate fee amount
    pub fn calculate_fee(&self, loan_amount: u128) -> u128 {
        let bps = self.fee_bps();
        if bps == 0 { return 0; }
        // fee = amount * bps / 10000
        (loan_amount as u128)
            .checked_mul(bps as u128)
            .map(|v| v / 10_000)
            .unwrap_or(0)
    }

    /// Gas overhead for the flash loan itself
    pub fn gas_overhead(&self) -> u64 {
        match self {
            FlashLoanType::None => 0,
            FlashLoanType::Balancer => 100_000,
            FlashLoanType::AaveV3Premium => 150_000,
            FlashLoanType::AaveV3 => 150_000,
            FlashLoanType::UniswapV3Flash { .. } => 80_000,
        }
    }
}

// ============================================================================
// GAS ESTIMATION PER POOL TYPE
// ============================================================================

/// Gas cost for a single swap on a specific DEX
pub fn swap_gas(pool_type: PoolType) -> u64 {
    match pool_type {
        PoolType::UniswapV2 => 150_000,
        PoolType::UniswapV3 => 200_000,
        PoolType::UniswapV4 => 250_000,
        PoolType::Curve => 300_000,
        PoolType::Balancer => 200_000,
        PoolType::FluidDex => 180_000,
    }
}

/// Calculate total gas for a multi-hop route
pub fn estimate_route_gas(
    strategy: MevStrategy,
    pool_types: &[PoolType],
    flash_loan: FlashLoanType,
) -> u64 {
    let base_overhead = 50_000u64; // Contract call overhead (SLOAD, SSTORE, etc.)
    let per_hop_overhead = 10_000u64; // Per-call dispatch in executeUltra
    let transfer_gas = 65_000u64; // ERC20 transfer between hops

    let mut total = base_overhead;

    // Flash loan overhead
    total += flash_loan.gas_overhead();

    // Strategy-specific overhead
    match strategy {
        MevStrategy::Backrun => {
            // Backrun bundles: victim_tx + our arb tx
            // build_multihop_steps targets include transfers (not just swaps),
            // so pool_types.len() overestimates actual swap count.
            // Use compact gas model: flash_loan + 2 real swaps + transfers
            let flash_gas = flash_loan.gas_overhead();
            let actual_swaps = pool_types.len().min(3); // cap real swaps
            let mut backrun_gas = base_overhead + flash_gas;
            for i in 0..actual_swaps {
                backrun_gas += swap_gas(pool_types[i.min(pool_types.len()-1)]);
                if i < actual_swaps - 1 {
                    backrun_gas += 30_000; // inter-hop transfer (lighter)
                }
            }
            backrun_gas += 25_000; // bundle ordering overhead
            return (backrun_gas as u128 * 115 / 100) as u64; // 15% buffer
        }
        MevStrategy::Sandwich => {
            // Sandwich = frontrun swap + backrun swap (2 swaps total from our side)
            // But we also need the victim's tx to land between them
            total += 30_000; // Extra bundling / ordering overhead
        }
        MevStrategy::JitLiquidity => {
            // JIT = add liquidity + remove liquidity (2 ops)
            total += 200_000; // Concentrated liquidity position management
        }
        _ => {}
    }

    // Sum gas for each pool in the route
    for (i, pool) in pool_types.iter().enumerate() {
        total += per_hop_overhead;
        total += swap_gas(*pool);
        // Transfer between hops (except after last hop)
        if i < pool_types.len() - 1 {
            total += transfer_gas;
        }
    }

    // 15% safety buffer (tighter than 20% — we want competitive gas bids)
    total = (total as u128 * 115 / 100) as u64;

    total
}

// ============================================================================
// BRIBE CALCULATION
// ============================================================================

/// Calculate optimal bribe for block builder inclusion
///
/// Bribe strategy:
/// - Low competition (base_fee < 20 gwei): 30-50% of net
/// - Medium competition (20-50 gwei): 50-70% of net
/// - High competition (>50 gwei): 70-90% of net
/// - Never bribe more than net profit (would be a loss)
///
/// Returns bribe in wei
pub fn calculate_bribe(
    net_after_gas: i128,  // gross - gas - flash_fee - slippage
    base_fee_gwei: f64,
    competition_level: u8,  // 0-10, from mempool analysis
    strategy: MevStrategy,
    eth_price_usd: f64,
) -> (u128, u8) {
    if net_after_gas <= 0 {
        return (0, 0);
    }

    let net = net_after_gas as u128;

    // Convert net to USD for tiered bribe calculation
    let net_usd = (net as f64 / 1e18) * eth_price_usd;

    // DYNAMIC BRIBE: Base percentage driven by profit size
    // Competitive MEV requires 85-99% bribe to win block builder auctions
    let profit_pct: u8 = if net_usd < 30.0 {
        70  // Tiny profit: still must be competitive
    } else if net_usd < 80.0 {
        80  // Small profit
    } else if net_usd < 200.0 {
        85  // Medium profit
    } else if net_usd < 500.0 {
        90  // Good profit
    } else {
        92  // Large profit: maximize builder incentive
    };

    // Gas environment adjustment (higher gas = more competition)
    let gas_adj: u8 = if base_fee_gwei < 15.0 {
        0
    } else if base_fee_gwei < 30.0 {
        3
    } else if base_fee_gwei < 60.0 {
        7
    } else {
        12
    };

    // Competition adjustment: +2% per level (lighter than before)
    let comp_adj = (competition_level as u16 * 2).min(16) as u8;

    // Strategy adjustment: sandwich needs higher bribe (more scrutiny)
    let strat_adj: u8 = match strategy {
        MevStrategy::Sandwich => 8,
        MevStrategy::JitLiquidity => 4,
        _ => 0,
    };

    // Final percentage: 5% min, 99% max — must be competitive in MEV auctions
    let final_pct = (profit_pct as u16 + gas_adj as u16 + comp_adj as u16 + strat_adj as u16)
        .clamp(5, 99) as u8;

    let bribe = net * final_pct as u128 / 100;

    (bribe, final_pct)
}

// ============================================================================
// THE MAIN ENGINE
// ============================================================================

/// Compute complete net profit breakdown for an MEV opportunity.
///
/// This is the SINGLE FUNCTION that decides go/no-go.
///
/// # Arguments
/// * gross_profit_wei — Raw profit from swap simulation (amount_out - amount_in)
/// * strategy — Type of MEV strategy
/// * pool_types — Pool types in the route (for gas estimation)
/// * lash_loan — Flash loan type used (if any)
/// * lash_loan_amount — Amount borrowed (for fee calculation)
/// * ase_fee_wei — Current base fee from block header
/// * priority_fee_wei — Priority fee from fee history
/// * eth_price_usd — Current ETH/USD price
/// * min_profit_usd — Minimum net profit threshold
/// * competition_level — Mempool competition (0-10)
/// * simulated_gas — If Some, use exact gas from REVM simulation
pub fn compute_net_profit(
    gross_profit_wei: u128,
    strategy: MevStrategy,
    pool_types: &[PoolType],
    flash_loan: FlashLoanType,
    flash_loan_amount: u128,
    base_fee_wei: u128,
    priority_fee_wei: u128,
    eth_price_usd: f64,
    min_profit_usd: f64,
    competition_level: u8,
    simulated_gas: Option<u64>,
    bribe_engine: Option<&DynamicBribeEngine>,
    victim_profile: Option<&VictimProfile>,
) -> ProfitBreakdown {
    // 1. GAS COST
    let (gas_used, gas_source) = match simulated_gas {
        Some(sim_gas) => {
            // REVM simulation: apply 15% buffer
            let buffered = (sim_gas as u128 * 115 / 100) as u64;
            (buffered, GasSource::Simulation)
        }
        None => {
            // Heuristic: calculate from pool types
            let estimated = estimate_route_gas(strategy, pool_types, flash_loan);
            (estimated, GasSource::Heuristic)
        }
    };

    // V46 FIX: Gas cost for MEV bundles = base_fee only (builder paid via coinbase transfer)
    // Priority fee is NOT part of gas cost - it's a bribe to the builder separately
    let effective_gas_price = base_fee_wei; // Only base_fee, not base + priority
    let max_gas_price = 50_000_000_000u128; // 50 gwei cap for safety
    let capped_gas_price = effective_gas_price.min(max_gas_price);
    let gas_cost_wei = gas_used as u128 * capped_gas_price;

    // 2. FLASH LOAN FEE
    let flash_loan_fee_wei = flash_loan.calculate_fee(flash_loan_amount);

    // 3. SLIPPAGE RESERVE
    // V37: Calculate slippage against trade amount (flash_loan_amount), not gross profit.
    // Slippage is the price impact of the trade itself, not the profit.
    // 0.5% for V3/V4 (concentrated liquidity), 1.0% for V2 (constant product)
    let has_v3 = pool_types.iter().any(|p| matches!(p, PoolType::UniswapV3 | PoolType::UniswapV4));
    let slippage_bps: u128 = if has_v3 { 50 } else { 100 }; // 0.5% or 1.0%
    let slippage_deduction_wei = flash_loan_amount * slippage_bps / 10_000;

    // 4. NET BEFORE BRIBE
    let net_before_bribe = gross_profit_wei as i128
        - gas_cost_wei as i128
        - flash_loan_fee_wei as i128
        - slippage_deduction_wei as i128;

    // 5. BRIBE
    let base_fee_gwei = base_fee_wei as f64 / 1e9;
    let (bribe_wei, bribe_pct) = if let Some(engine) = bribe_engine {
        // DYNAMIC BRIBE: 6-factor adaptive calculation
        let strategy_name = match strategy {
            MevStrategy::CyclicArbitrage { .. } => "CyclicArbitrage",
            MevStrategy::Sandwich => "Sandwich",
            MevStrategy::JitLiquidity => "JitLiquidity",
            MevStrategy::Backrun => "Backrun",
            MevStrategy::PegArbitrage => "PegArbitrage",
        };
        let profit_usd = (net_before_bribe as f64 / 1e18) * eth_price_usd;
        let decision = engine.calculate_bribe(
            profit_usd,
            (base_fee_gwei * 1.0) as u64,
            strategy_name,
            victim_profile,
            Duration::from_millis(500), // assume mid-slot
            competition_level,
        );
        let net = net_before_bribe.max(0) as u128;
        let bribe = net * decision.bribe_percentage as u128 / 100;
        (bribe, decision.bribe_percentage)
    } else {
        // Fallback: static bribe calculation
        calculate_bribe(
            net_before_bribe,
            base_fee_gwei,
            competition_level,
            strategy,
            eth_price_usd,
        )
    };

    // 6. FINAL NET PROFIT
    let net_profit_wei = net_before_bribe - bribe_wei as i128;

    // 7. CONVERT TO ETH/USD
    let gross_profit_eth = gross_profit_wei as f64 / 1e18;
    let gross_profit_usd = gross_profit_eth * eth_price_usd;
    let gas_cost_usd = (gas_cost_wei as f64 / 1e18) * eth_price_usd;
    let bribe_usd = (bribe_wei as f64 / 1e18) * eth_price_usd;
    let net_profit_eth = net_profit_wei as f64 / 1e18;
    let net_profit_usd = net_profit_eth * eth_price_usd;

    // 8. GO / NO-GO DECISION
    let (should_execute, reject_reason) = evaluate_decision(
        gross_profit_wei,
        net_profit_wei,
        net_profit_usd,
        gas_cost_wei,
        flash_loan_fee_wei,
        capped_gas_price,
        min_profit_usd,
    );

    let gas_params = GasParams {
        base_fee_wei,
        priority_fee_wei,
        max_fee_wei: capped_gas_price,
        gas_used,
        source: gas_source,
    };

    let breakdown = ProfitBreakdown {
        gross_profit_wei,
        gross_profit_eth,
        gross_profit_usd,
        gas_cost_wei,
        gas_cost_usd,
        bribe_wei,
        bribe_usd,
        flash_loan_fee_wei,
        slippage_deduction_wei,
        net_profit_wei,
        net_profit_eth,
        net_profit_usd,
        gas_params,
        bribe_pct,
        should_execute,
        reject_reason,
    };

    // Enhanced diagnostic logging for economic analysis
    let net_before_bribe_usd = (net_before_bribe as f64 / 1e18) * eth_price_usd;
    let gas_pct = if gross_profit_wei > 0 { (gas_cost_wei as f64 / gross_profit_wei as f64) * 100.0 } else { 0.0 };
    let bribe_pct_of_gross = if gross_profit_wei > 0 { (bribe_wei as f64 / gross_profit_wei as f64) * 100.0 } else { 0.0 };
    let flash_fee_usd = (flash_loan_fee_wei as f64 / 1e18) * eth_price_usd;
    let slip_usd = (slippage_deduction_wei as f64 / 1e18) * eth_price_usd;
    
    let rejection_class = match reject_reason {
        None => "ACCEPTED",
        Some(RejectReason::NegativeProfit) => "profit_negative",
        Some(RejectReason::BelowMinimum) => "profit_below_minimum",
        Some(RejectReason::GasTooExpensive) => "gas_too_high",
        Some(RejectReason::SuspiciouslyHigh) => "route_not_competitive",
        Some(RejectReason::FlashLoanKillsProfit) => "bribe_too_high",
    };

    // Detailed breakdown of all costs and profit calculations
    info!(
        "[ECON_BREAKDOWN] {} | GROSS=${:>9.2} GAS=${:>7.2}({:>5.1}%) BRIBE=${:>7.2}({:>2}%) FLASH=${:>7.2} SLIP=${:>7.2} | after_gas=${:>9.2} after_bribe=${:>9.2} final=${:>9.2} [{} {}%]",
        rejection_class,
        gross_profit_usd,
        gas_cost_usd,
        gas_pct,
        bribe_usd,
        bribe_pct_of_gross as u8,
        flash_fee_usd,
        slip_usd,
        net_before_bribe_usd,
        net_profit_usd,
        net_profit_usd,
        gas_params.source,
        bribe_pct
    );

    debug!(
        "ProfitEngine: gross={:.2} gas={:.2} bribe={:.2}({}%) flash={:.6} slip={:.6} => net={:.2} [{}]",
        gross_profit_usd,
        gas_cost_usd,
        bribe_usd,
        bribe_pct,
        flash_loan_fee_wei as f64 / 1e18,
        slippage_deduction_wei as f64 / 1e18,
        net_profit_usd,
        if should_execute { "GO" } else { "NO-GO" },
    );

    breakdown
}

/// Evaluate whether to execute based on multiple criteria
fn evaluate_decision(
    gross_profit_wei: u128,
    net_profit_wei: i128,
    net_profit_usd: f64,
    gas_cost_wei: u128,
    flash_loan_fee_wei: u128,
    gas_price_wei: u128,
    min_profit_usd: f64,
) -> (bool, Option<RejectReason>) {
    // Rule 1: Must be positive
    if net_profit_wei <= 0 {
        debug!("[FILTER] Rejecting: net_profit_wei={} <= 0", net_profit_wei);
        return (false, Some(RejectReason::NegativeProfit));
    }

    // Rule 2: Must exceed minimum threshold
    if net_profit_usd < min_profit_usd {
        debug!("[FILTER] Rejecting: net_profit_usd=${:.6} < min ${:.6}", net_profit_usd, min_profit_usd);
        return (false, Some(RejectReason::BelowMinimum));
    }

    // Rule 3: Gas price sanity (> 200 gwei = extremely expensive)
    if gas_price_wei > 200_000_000_000 {
        debug!("[FILTER] Rejecting: gas_price_wei={} > 200 gwei", gas_price_wei / 1_000_000_000);
        return (false, Some(RejectReason::GasTooExpensive));
    }

    // Rule 4: Gross profit sanity - cap at 50 ETH (legitimate large arbs exist)
    // FIX NEW-008: Was 5 ETH (~$10K) — blocked legitimate large cross-DEX arbs
    let max_sane_gross = 50_000_000_000_000_000_000u128; // 50 ETH
    if gross_profit_wei > max_sane_gross {
        debug!("[FILTER] Rejecting: gross_profit_wei={} > 50 ETH (stale data flag)", gross_profit_wei as f64 / 1e18);
        return (false, Some(RejectReason::SuspiciouslyHigh));
    }

    // Rule 5: Flash loan fee shouldn't eat > 30% of gross
    if flash_loan_fee_wei > 0 {
        let fee_ratio = flash_loan_fee_wei as f64 / gross_profit_wei as f64;
        if fee_ratio > 0.30 {
            debug!("[FILTER] Rejecting: flash_fee ratio={:.3} > 30%", fee_ratio);
            return (false, Some(RejectReason::FlashLoanKillsProfit));
        }
    }

    // Rule 6: Gas cost shouldn't exceed 92% of gross
    // Relaxed from 80%: Flashbots bundles have zero downside if they revert,
    // so even slim margins are worth attempting (bribe handles profitability)
    if gas_cost_wei as f64 > gross_profit_wei as f64 * 0.92 {
        debug!("[FILTER] Rejecting: gas ${:.4} > 92% of gross ${:.4}", gas_cost_wei as f64 / 1e18, gross_profit_wei as f64 / 1e18);
        return (false, Some(RejectReason::GasTooExpensive));
    }

    (true, None)
}

// ============================================================================
// QUICK PROFITABILITY CHECK (for strategy-level pre-filtering)
// ============================================================================

/// Quick check: Is this opportunity worth analyzing further?
///
/// Use BEFORE building execution plans or running REVM simulation.
/// Much faster than compute_net_profit — uses worst-case estimates.
pub fn quick_profit_check(
    gross_profit_wei: u128,
    strategy: MevStrategy,
    num_pools: usize,
    base_fee_wei: u128,
    priority_fee_wei: u128,
    eth_price_usd: f64,
    min_profit_usd: f64,
) -> bool {
    // Worst-case gas: assume all pools are V4 (most expensive)
    let worst_case_pool = PoolType::UniswapV4;
    let pool_types: Vec<PoolType> = vec![worst_case_pool; num_pools];

    // Worst-case flash loan: Aave V3 standard (0.09%)
    let worst_flash = FlashLoanType::AaveV3;
    let gas_used = estimate_route_gas(strategy, &pool_types, worst_flash);

    let gas_price = base_fee_wei.saturating_add(priority_fee_wei);
    let gas_cost = gas_used as u128 * gas_price;

    // Flash loan fee on the gross profit (conservative)
    let flash_fee = gross_profit_wei * 9 / 10_000;

    // Slippage: assume 1.5% (worst case)
    let slippage = gross_profit_wei * 150 / 10_000;

    // Bribe: assume 90% of remainder (competitive MEV requires 85-99% bribe)
    let remainder = gross_profit_wei.saturating_sub(gas_cost).saturating_sub(flash_fee).saturating_sub(slippage);
    let bribe = remainder * 90 / 100;

    let net_wei = gross_profit_wei as i128
        - gas_cost as i128
        - flash_fee as i128
        - slippage as i128
        - bribe as i128;

    let net_eth = net_wei as f64 / 1e18;
    let net_usd = net_eth * eth_price_usd;

    net_usd >= min_profit_usd
}

// ============================================================================
// CONVENIENCE: Integrate with existing GasOracle
// ============================================================================

/// Build a ProfitBreakdown using the GasOracle's current fees
///
/// This bridges the existing GasOracle infrastructure with the new engine.
pub async fn compute_net_profit_with_oracle(
    gross_profit_wei: u128,
    strategy: MevStrategy,
    pool_types: &[PoolType],
    flash_loan: FlashLoanType,
    flash_loan_amount: u128,
    gas_oracle: &crate::pricing::gas::GasOracle,
    eth_price_usd: f64,
    min_profit_usd: f64,
    competition_level: u8,
    simulated_gas: Option<u64>,
    bribe_engine: Option<&DynamicBribeEngine>,
    victim_profile: Option<&VictimProfile>,
) -> ProfitBreakdown {
    let (base_fee, priority_fee) = gas_oracle.get_fees();

    compute_net_profit(
        gross_profit_wei,
        strategy,
        pool_types,
        flash_loan,
        flash_loan_amount,
        base_fee,
        priority_fee,
        eth_price_usd,
        min_profit_usd,
        competition_level,
        simulated_gas,
        bribe_engine,
        victim_profile,
    )
}

// ============================================================================
// LOGGING HELPERS
// ============================================================================

impl ProfitBreakdown {
    /// One-line summary for logging
    pub fn summary(&self) -> String {
        format!(
            "Gross: ${:.2} | Gas: ${:.2} | Bribe: ${:.2} ({}%) | Flash: ${:.4} | Slip: ${:.4} | Net: ${:.2} [{}]",
            self.gross_profit_usd,
            self.gas_cost_usd,
            self.bribe_usd,
            self.bribe_pct,
            self.flash_loan_fee_wei as f64 / 1e18 * self.gross_profit_usd / self.gross_profit_eth.max(1e-18),
            self.slippage_deduction_wei as f64 / 1e18 * self.gross_profit_usd / self.gross_profit_eth.max(1e-18),
            self.net_profit_usd,
            if self.should_execute { "EXECUTE" } else {
                match self.reject_reason {
                    Some(RejectReason::NegativeProfit) => "NEGATIVE",
                    Some(RejectReason::BelowMinimum) => "TOO_SMALL",
                    Some(RejectReason::GasTooExpensive) => "GAS_HIGH",
                    Some(RejectReason::SuspiciouslyHigh) => "SUSPICIOUS",
                    Some(RejectReason::FlashLoanKillsProfit) => "FLASH_KILL",
                    None => "UNKNOWN",
                }
            },
        )
    }

    /// Detailed multi-line report
    pub fn detailed_report(&self) -> String {
        format!(
            "\n  === Net Profit Engine Report ===\n  Gross Profit:   {:.6} ETH  (${:.2})\n  Gas Cost:       {:.6} ETH  (${:.2})  [{} gas @ {:.1} gwei, {}]\n  Bribe:          {:.6} ETH  (${:.2})  [{}% of pre-bribe net]\n  Flash Loan Fee: {:.6} ETH\n  Slippage Rsv:   {:.6} ETH\n  ---\n  Net Profit:     {:.6} ETH  (${:.2})\n  Decision:       {}\n  ================================",
            self.gross_profit_eth, self.gross_profit_usd,
            self.gas_cost_wei as f64 / 1e18, self.gas_cost_usd,
            self.gas_params.gas_used,
            (self.gas_params.base_fee_wei + self.gas_params.priority_fee_wei) as f64 / 1e9,
            self.gas_params.source,
            self.bribe_wei as f64 / 1e18, self.bribe_usd, self.bribe_pct,
            self.flash_loan_fee_wei as f64 / 1e18,
            self.slippage_deduction_wei as f64 / 1e18,
            self.net_profit_eth, self.net_profit_usd,
            if self.should_execute { "GO ".to_string() } else {
                format!("NO-GO  ({:?})", self.reject_reason)
            },
        )
    }
}

impl std::fmt::Display for ProfitBreakdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.summary())
    }
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_net_profit_floor_defaults_to_twenty_cents_and_keeps_higher_guards() {
        assert_eq!(
            effective_min_net_profit_usd_from_floors(0.20, 0.20),
            0.20
        );
        assert_eq!(
            effective_min_net_profit_usd_from_floors(0.0, f64::NAN),
            0.20
        );
        assert_eq!(
            effective_min_net_profit_usd_from_floors(0.75, 0.20),
            0.75
        );
        assert_eq!(
            effective_min_net_profit_usd_from_floors(0.20, 1.0),
            1.0
        );
    }

    #[test]
    fn test_profitable_cyclic_arb() {
        // 3-hop V2 arb: 0.05 ETH gross profit
        let result = compute_net_profit(
            50_000_000_000_000_000,   // 0.05 ETH gross
            MevStrategy::CyclicArbitrage { num_hops: 3 },
            &[PoolType::UniswapV2, PoolType::UniswapV2, PoolType::UniswapV2],
            FlashLoanType::Balancer,
            1_000_000_000_000_000_000, // 1 ETH flash loan
            15_000_000_000,           // 15 gwei base
            1_500_000_000,            // 1.5 gwei priority
            2000.0,                   // ETH = 
            5.0,                      //  min profit
            3,                        // medium competition
            None,                     // heuristic gas
            None,                     // no adaptive bribe engine in unit tests
            None,                     // no victim profile in unit tests
        );

        assert!(result.gross_profit_usd > 0.0);
        assert!(result.gas_cost_wei > 0);
        assert!(result.bribe_wei > 0);
        assert_eq!(result.flash_loan_fee_wei, 0); // Balancer = free
        println!("{}", result.detailed_report());
    }

    #[test]
    fn test_unprofitable_high_gas() {
        // Same arb but with 100 gwei gas
        let result = compute_net_profit(
            10_000_000_000_000_000,   // 0.01 ETH gross (small)
            MevStrategy::CyclicArbitrage { num_hops: 3 },
            &[PoolType::UniswapV3, PoolType::UniswapV3, PoolType::UniswapV3],
            FlashLoanType::AaveV3,
            5_000_000_000_000_000_000, // 5 ETH flash loan
            100_000_000_000,          // 100 gwei base
            5_000_000_000,            // 5 gwei priority
            2000.0,
            5.0,
            7,                        // high competition
            None,
            None,
            None,
        );

        // With 100 gwei gas on V3 pools, 0.01 ETH should be unprofitable
        assert!(!result.should_execute);
        println!("{}", result.detailed_report());
    }

    #[test]
    fn test_sandwich_bribe_higher() {
        let cyclic = compute_net_profit(
            100_000_000_000_000_000,
            MevStrategy::CyclicArbitrage { num_hops: 3 },
            &[PoolType::UniswapV2, PoolType::UniswapV2, PoolType::UniswapV2],
            FlashLoanType::Balancer,
            0,
            20_000_000_000,
            2_000_000_000,
            2000.0, 5.0, 5, None, None, None,
        );

        let sandwich = compute_net_profit(
            100_000_000_000_000_000,
            MevStrategy::Sandwich,
            &[PoolType::UniswapV2, PoolType::UniswapV2],
            FlashLoanType::None,
            0,
            20_000_000_000,
            2_000_000_000,
            2000.0, 5.0, 5, None, None, None,
        );

        // Sandwich should have higher bribe percentage
        assert!(sandwich.bribe_pct >= cyclic.bribe_pct,
            "Sandwich bribe {}% should be >= cyclic {}%", sandwich.bribe_pct, cyclic.bribe_pct);
    }

    #[test]
    fn test_quick_check_filters_small() {
        // 0.001 ETH =  at /ETH — should fail  minimum
        let pass = quick_profit_check(
            1_000_000_000_000_000,    // 0.001 ETH
            MevStrategy::CyclicArbitrage { num_hops: 3 },
            3,
            30_000_000_000,           // 30 gwei
            2_000_000_000,            // 2 gwei
            2000.0,
            5.0,
        );
        assert!(!pass, "0.001 ETH gross should not pass  quick check");
    }

    #[test]
    fn test_flash_loan_balancer_free() {
        let result = compute_net_profit(
            50_000_000_000_000_000,
            MevStrategy::CyclicArbitrage { num_hops: 3 },
            &[PoolType::UniswapV2; 3],
            FlashLoanType::Balancer,
            10_000_000_000_000_000_000, // 10 ETH loan
            15_000_000_000,
            1_500_000_000,
            2000.0, 5.0, 3, None, None, None,
        );
        assert_eq!(result.flash_loan_fee_wei, 0, "Balancer flash should be free");
    }

    #[test]
    fn test_simulation_gas_more_accurate() {
        let heuristic = compute_net_profit(
            50_000_000_000_000_000,
            MevStrategy::CyclicArbitrage { num_hops: 3 },
            &[PoolType::UniswapV2; 3],
            FlashLoanType::Balancer, 0,
            15_000_000_000, 1_500_000_000,
            2000.0, 5.0, 3,
            None, // heuristic
            None,
            None,
        );

        let simulated = compute_net_profit(
            50_000_000_000_000_000,
            MevStrategy::CyclicArbitrage { num_hops: 3 },
            &[PoolType::UniswapV2; 3],
            FlashLoanType::Balancer, 0,
            15_000_000_000, 1_500_000_000,
            2000.0, 5.0, 3,
            Some(350_000), // REVM says 350k gas
            None,
            None,
        );

        assert_eq!(heuristic.gas_params.source, GasSource::Heuristic);
        assert_eq!(simulated.gas_params.source, GasSource::Simulation);
        // Simulated gas should be different from heuristic
        assert_ne!(heuristic.gas_params.gas_used, simulated.gas_params.gas_used);
    }
}
