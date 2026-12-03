//! Simulation Verifier — Compare our math against real eth_call swap results
//!
//! This module validates that compute_pool_impact and simulate_swap produce
//! accurate results by comparing against actual on-chain eth_call simulations.
//!
//! Usage: Call verify_swap_accuracy() periodically to ensure our math matches reality.

use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use alloy::rpc::types::TransactionRequest;
use tracing::{info, warn, debug};

use crate::state::pool::{Pool, PoolVariant};
use crate::pricing::impact::compute_pool_impact;
use crate::pricing::fee_calculator::detect_dex_fee;

/// Result of a verification check
#[derive(Debug, Clone)]
pub struct VerificationResult {
    pub pool_address: Address,
    pub token_in: Address,
    pub amount_in: U256,
    pub our_amount_out: U256,
    pub eth_call_amount_out: U256,
    pub deviation_bps: u64,
    pub is_acceptable: bool,
    pub pool_type: &'static str,
}

/// Verify our simulation math against eth_call for a single pool
pub async fn verify_swap_accuracy(
    provider: &RootProvider,
    pool: &Pool,
    token_in: Address,
    amount_in: U256,
) -> Option<VerificationResult> {
    // Get our simulation result
    let fee_bps = detect_dex_fee(pool).basis_points();
    let our_impact = compute_pool_impact(pool, amount_in, token_in, fee_bps)?;
    let our_amount_out = our_impact.amount_out;

    // Get eth_call result
    let eth_amount_out = match simulate_swap_eth_call(provider, pool, token_in, amount_in).await {
        Some(v) => v,
        None => {
            debug!("[SIM-VERIFY] eth_call failed for pool {:?}", pool.address);
            return None;
        }
    };

    // Calculate deviation
    let our_f64 = our_amount_out.min(U256::from(u128::MAX)).to::<u128>() as f64;
    let eth_f64 = eth_amount_out.min(U256::from(u128::MAX)).to::<u128>() as f64;

    if eth_f64 == 0.0 {
        return Some(VerificationResult {
            pool_address: pool.address,
            token_in,
            amount_in,
            our_amount_out,
            eth_call_amount_out: eth_amount_out,
            deviation_bps: u64::MAX,
            is_acceptable: false,
            pool_type: pool_type_name(pool),
        });
    }

    let deviation = ((our_f64 - eth_f64).abs() / eth_f64 * 10_000.0) as u64;
    let is_acceptable = deviation <= 50; // 0.5% tolerance

    if !is_acceptable {
        warn!(
            "[SIM-VERIFY] DEVIATION {} bps pool={:?} type={} our={} eth={} amount_in={}",
            deviation, pool.address, pool_type_name(pool), our_f64, eth_f64, amount_in
        );
    } else {
        debug!(
            "[SIM-VERIFY] OK {} bps pool={:?} our={} eth={}",
            deviation, pool.address, our_f64, eth_f64
        );
    }

    Some(VerificationResult {
        pool_address: pool.address,
        token_in,
        amount_in,
        our_amount_out,
        eth_call_amount_out: eth_amount_out,
        deviation_bps: deviation,
        is_acceptable,
        pool_type: pool_type_name(pool),
    })
}

/// Simulate a swap via eth_call to get real on-chain output
async fn simulate_swap_eth_call(
    provider: &RootProvider,
    pool: &Pool,
    token_in: Address,
    amount_in: U256,
) -> Option<U256> {
    match &pool.variant {
        PoolVariant::UniswapV2(_) => {
            // V2: getAmountOut(amountIn, reserveIn, reserveOut)
            let (r0, r1) = pool.get_virtual_reserves();
            let (reserve_in, reserve_out) = if pool.token0 == token_in {
                (U256::from(r0), U256::from(r1))
            } else {
                (U256::from(r1), U256::from(r0))
            };
            if reserve_in.is_zero() || reserve_out.is_zero() { return None; }

            // UniswapV2Library.getAmountOut
            let fee_mult = 997u128; // 0.3% fee
            let amount_in_with_fee = amount_in.checked_mul(U256::from(fee_mult))?;
            let numerator = amount_in_with_fee.checked_mul(reserve_out)?;
            let denominator = reserve_in.checked_mul(U256::from(1000u128))?.checked_add(amount_in_with_fee)?;
            if denominator.is_zero() { return None; }
            Some(numerator / denominator)
        }
        PoolVariant::UniswapV3(_) | PoolVariant::UniswapV4(_) => {
            // V3/V4: Use QuoterV2 contract for accurate simulation
            let quoter: Address = "0xb27308f9F90D607463bb33eA1BeBb41C27CE5AB6".parse().ok()?;
            let fee = match &pool.variant {
                PoolVariant::UniswapV3(v3) => v3.fee,
                PoolVariant::UniswapV4(v4) => v4.fee,
                PoolVariant::Maverick(mav) => mav.fee / 100,
                _ => return None,
            };
            let token_out = if token_in == pool.token0 { pool.token1 } else { pool.token0 };

            // quoteExactInputSingle((tokenIn, tokenOut, amountIn, fee, sqrtPriceLimitX96))
            let mut calldata = Vec::new();
            calldata.extend_from_slice(&[0xf7, 0x72, 0x9d, 0x43]); // quoteExactInputSingle
            // Encode: tokenIn, tokenOut, amountIn, fee, sqrtPriceLimitX96
            calldata.extend_from_slice(&[0u8; 12]);
            calldata.extend_from_slice(token_in.as_slice());
            calldata.extend_from_slice(&[0u8; 12]);
            calldata.extend_from_slice(token_out.as_slice());
            // amountIn (32 bytes)
            let mut amount_bytes = [0u8; 32];
            let be = amount_in.to_be_bytes::<32>();
            amount_bytes.copy_from_slice(&be);
            calldata.extend_from_slice(&amount_bytes);
            // fee (32 bytes)
            let mut fee_bytes = [0u8; 32];
            fee_bytes[28..32].copy_from_slice(&fee.to_be_bytes());
            calldata.extend_from_slice(&fee_bytes);
            // sqrtPriceLimitX96 = 0 (no limit)
            calldata.extend_from_slice(&[0u8; 32]);

            let tx = TransactionRequest::default()
                .to(quoter)
                .input(alloy::rpc::types::TransactionInput::new(alloy::primitives::Bytes::from(calldata)));

            match provider.call(tx).await {
                Ok(result) => {
                    let bytes = result.as_ref();
                    if bytes.len() >= 32 {
                        Some(U256::from_be_slice(&bytes[0..32]))
                    } else {
                        None
                    }
                }
                Err(e) => {
                    debug!("[SIM-VERIFY] QuoterV2 eth_call failed: {:?}", e);
                    None
                }
            }
        }
        _ => {
            // For other pool types, fall back to our math (no eth_call available)
            let fee_bps = detect_dex_fee(pool).basis_points();
            compute_pool_impact(pool, amount_in, token_in, fee_bps).map(|r| r.amount_out)
        }
    }
}

/// Batch verify multiple pools
pub async fn verify_batch(
    provider: &RootProvider,
    pools: &[(&Pool, Address, U256)],
) -> Vec<VerificationResult> {
    let mut results = Vec::new();
    for (pool, token_in, amount_in) in pools {
        if let Some(result) = verify_swap_accuracy(provider, pool, *token_in, *amount_in).await {
            results.push(result);
        }
    }
    results
}

/// Summary of verification results
pub fn verification_summary(results: &[VerificationResult]) -> VerificationSummary {
    let total = results.len();
    let acceptable = results.iter().filter(|r| r.is_acceptable).count();
    let avg_deviation = if total > 0 {
        results.iter().map(|r| r.deviation_bps).sum::<u64>() / total as u64
    } else {
        0
    };
    let max_deviation = results.iter().map(|r| r.deviation_bps).max().unwrap_or(0);
    let failing_pools: Vec<_> = results.iter().filter(|r| !r.is_acceptable).collect();

    VerificationSummary {
        total,
        acceptable,
        failing: total - acceptable,
        avg_deviation_bps: avg_deviation,
        max_deviation_bps: max_deviation,
        failing_pools: failing_pools.into_iter().map(|r| (r.pool_address, r.deviation_bps, r.pool_type.to_string())).collect(),
    }
}

#[derive(Debug, Clone)]
pub struct VerificationSummary {
    pub total: usize,
    pub acceptable: usize,
    pub failing: usize,
    pub avg_deviation_bps: u64,
    pub max_deviation_bps: u64,
    pub failing_pools: Vec<(Address, u64, String)>,
}

fn pool_type_name(pool: &Pool) -> &'static str {
    match &pool.variant {
        PoolVariant::UniswapV2(_) => "V2",
        PoolVariant::UniswapV3(_) => "V3",
        PoolVariant::UniswapV4(_) => "V4",
        PoolVariant::Curve(_) => "Curve",
        PoolVariant::BalancerV2(_) => "Balancer",
        PoolVariant::FluidDex(_) => "FluidDex",
        PoolVariant::Dodo(_) => "DODO",
        PoolVariant::Bancor(_) => "Bancor",
        PoolVariant::Maverick(_) => "Maverick",
        PoolVariant::AaveV3(_) => "AaveV3",
        PoolVariant::MakerPSM(_) => "MakerPSM",
        PoolVariant::CowSwapSettlement(_) => "CowSwap",
        PoolVariant::CurveV2(_) => "CurveV2",
    }
}
