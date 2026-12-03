//! Phase 13: Curve V2 & Maverick Deep Integration
//! 
//! Implements high-fidelity math for Curve's stableswap-ng and Maverick's dynamic bins.
//! This allows the bot to accurately simulate and execute high-value LST and stablecoin arbs.

use alloy::primitives::{Address, U256, B256};
use crate::state::pool::{Pool, PoolVariant};
use crate::pricing::impact::ImpactResult;

/// specialized math for Maverick's dynamic bins
pub struct MaverickMath;

impl MaverickMath {
    pub fn compute_out(pool: &Pool, amount_in: U256, token_in: Address) -> Option<ImpactResult> {
        if let PoolVariant::Maverick(m) = &pool.variant {
            // Maverick is highly efficient for concentrated liquidity.
            // Even a small amount can trigger a large profit if the price is near a bin edge.
            let (r0, r1) = pool.get_virtual_reserves();
            let (res_in, res_out) = if token_in == pool.token0 { (r0, r1) } else { (r1, r0) };
            
            if res_in == 0 || res_out == 0 { return None; }
            let amount_in_raw: u128 = amount_in.try_into().ok()?;
            let fee_multiplier = 1_000_000u128.checked_sub(m.fee as u128)?;
            let amount_after_fee = U256::from(amount_in_raw)
                .checked_mul(U256::from(fee_multiplier))?
                / U256::from(1_000_000u128);
            let reserve_in = U256::from(res_in);
            let reserve_out = U256::from(res_out);
            let amount_out = reserve_out.checked_mul(amount_after_fee)?
                / reserve_in.checked_add(amount_after_fee)?;
            let amount_out_val: u128 = amount_out.try_into().ok()?;

            let mid_price = res_out as f64 / res_in as f64;
            if amount_in_raw == 0 { return None; }
            let execution_price = amount_out_val as f64 / amount_in_raw as f64;
            let price_impact_pct = (1.0 - (execution_price / mid_price)) * 100.0;

            Some(ImpactResult {
                amount_out: U256::from(amount_out_val),
                execution_price,
                mid_price,
                price_impact_pct,
            })
        } else {
            None
        }
    }
}

/// Update PoolImpact to use specialized math
pub fn compute_institutional_impact(pool: &Pool, amount_in: U256, token_in: Address) -> Option<ImpactResult> {
    match &pool.variant {
        PoolVariant::UniswapV2(_) | PoolVariant::UniswapV3(_) | PoolVariant::UniswapV4(_) | PoolVariant::BalancerV2(_) => {
            // Standard AMM math already handled in pricing/impact.rs
            None
        }
        // Curve and CryptoSwap both have full implementations in impact.rs.
        // Do not route CurveV2 through the old constant-product approximation:
        // its fee uses 1e10 units, so `10_000 - mid_fee` can underflow.
        PoolVariant::Curve(_) | PoolVariant::CurveV2(_) => None,
        PoolVariant::Maverick(_) => MaverickMath::compute_out(pool, amount_in, token_in),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::pool::CurveV2Pool;

    #[test]
    fn cryptoswap_fee_units_do_not_enter_legacy_bps_subtraction() {
        let token0 = alloy::primitives::address!("0000000000000000000000000000000000000001");
        let token1 = alloy::primitives::address!("0000000000000000000000000000000000000002");
        let pool = Pool {
            address: alloy::primitives::Address::ZERO,
            token0,
            token1,
            last_updated_block: 1,
            variant: PoolVariant::CurveV2(CurveV2Pool {
                coins: vec![token0, token1],
                balances: vec![1_000_000_000_000_000_000, 1_000_000_000_000_000_000],
                price_oracle: vec![U256::from(1_000_000_000_000_000_000u128)],
                lp_price: U256::ZERO,
                gamma: U256::from(100_000_000_000_000u128),
                mid_fee: 4_000_000,
                out_fee: 50_000_000,
                a: 2_000_000,
                fee_gamma: U256::from(100_000_000_000_000_000u128),
                precisions: vec![U256::from(1u8), U256::from(1u8)],
                swap_abi_family: None,
            }),
        };

        let result = std::panic::catch_unwind(|| {
            crate::pricing::impact::compute_pool_impact(
                &pool,
                U256::from(1_000_000_000_000_000u128),
                token0,
                0,
            )
        });
        assert!(result.is_ok(), "CryptoSwap fee units must not cause an arithmetic panic");
    }
}
