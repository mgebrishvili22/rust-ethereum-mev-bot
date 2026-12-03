//! Gas-aware ranking for opportunities produced by the strategy layer.
//!
//! Candidates are ranked by gas-adjusted profit. A strategy probability only
//! affects ranking after the MEV learner has at least 20 reconciled outcomes;
//! until then, candidates retain the conservative gas-only ordering.

use alloy::primitives::U256;
use tracing::info;

use crate::types::{GasCostUnit, Opportunity};

/// Conservative next-block gas price, capped by the configured max-fee ceiling.
/// Returns `None` if the next-block base fee alone exceeds the ceiling.
pub fn next_block_gas_price_wei(
    current_base_fee_wei: u128,
    priority_fee_wei: u128,
    max_fee_per_gas_wei: u128,
) -> Option<u128> {
    let next_base_fee = current_base_fee_wei
        .saturating_add(current_base_fee_wei / 8)
        .saturating_add(1);
    if next_base_fee > max_fee_per_gas_wei {
        return None;
    }
    Some(next_base_fee.saturating_add(priority_fee_wei).min(max_fee_per_gas_wei))
}

/// Conservative estimated net profit in wei, before any direct builder payment.
pub fn net_profit_wei(opportunity: &Opportunity, gas_price_wei: u128) -> U256 {
    let gas_cost_wei = match opportunity.gas_cost_unit {
        GasCostUnit::GasUnits => opportunity.gas_cost
            .saturating_mul(U256::from(gas_price_wei)),
        GasCostUnit::Wei => opportunity.gas_cost,
    };
    opportunity.expected_profit.saturating_sub(gas_cost_wei)
}

/// Risk-adjusted expected net profit. Missing or invalid calibration falls back
/// to gas-only ranking so an untrained probability cannot suppress a route.
pub fn risk_adjusted_net_profit_wei(
    opportunity: &Opportunity,
    gas_price_wei: u128,
    calibrated_probability: Option<f64>,
) -> U256 {
    let net_profit = net_profit_wei(opportunity, gas_price_wei);
    let Some(probability) = calibrated_probability
        .filter(|probability| probability.is_finite() && (0.0..=1.0).contains(probability))
    else {
        return net_profit;
    };
    let probability_bps = (probability * 10_000.0).round() as u64;
    net_profit.saturating_mul(U256::from(probability_bps)) / U256::from(10_000u64)
}

/// Put the highest estimated net-profit candidate first without allocating or
/// trusting uncalibrated per-strategy probabilities.
pub fn sort_by_net_profit(opportunities: &mut [Opportunity], gas_price_wei: u128) {
    if opportunities.len() <= 1 {
        return;
    }

    opportunities.sort_unstable_by(|a, b| {
        net_profit_wei(b, gas_price_wei)
            .cmp(&net_profit_wei(a, gas_price_wei))
            .then_with(|| a.target_block.cmp(&b.target_block))
            .then_with(|| a.gas_cost.cmp(&b.gas_cost))
    });

    let best_net = net_profit_wei(&opportunities[0], gas_price_wei);
    let worst_net = net_profit_wei(opportunities.last().expect("non-empty"), gas_price_wei);
    info!(
        "[OPP-RANK] candidates={} gas_price_bound={}wei best={:?}/{}wei worst={:?}/{}wei",
        opportunities.len(), gas_price_wei,
        opportunities[0].strategy, best_net,
        opportunities.last().expect("non-empty").strategy, worst_net,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::StrategyType;

    fn opportunity(profit: u128, gas_cost: u128, gas_cost_unit: GasCostUnit) -> Opportunity {
        Opportunity {
            strategy: StrategyType::CrossDexArb,
            expected_profit: U256::from(profit),
            gas_cost: U256::from(gas_cost),
            gas_cost_unit,
            transactions: Vec::new(),
            target_block: 10,
            execution_plan: None,
            mev_success_probability: None,
            jit_bundle_data: None,
            sandwich_bundle_data: None,
        }
    }

    #[test]
    fn gas_units_are_priced_at_conservative_next_block_bound() {
        let price = next_block_gas_price_wei(1_000_000_000, 1_000_000_000, 5_000_000_000)
            .unwrap();
        assert_eq!(price, 2_125_000_001);

        let candidate = opportunity(1_000_000_000_000_000_000, 100_000, GasCostUnit::GasUnits);
        let expected_cost = U256::from(100_000u64) * U256::from(price);
        assert_eq!(
            net_profit_wei(&candidate, price),
            U256::from(1_000_000_000_000_000_000u128) - expected_cost,
        );
    }

    #[test]
    fn gas_already_denominated_in_wei_is_not_multiplied_twice() {
        let candidate = opportunity(1_000_000, 400_000, GasCostUnit::Wei);
        assert_eq!(net_profit_wei(&candidate, 50_000_000_000), U256::from(600_000u64));
    }

    #[test]
    fn rank_uses_net_profit_instead_of_gross_profit() {
        let mut candidates = vec![
            opportunity(20_000_000_000_000_000, 1_000_000, GasCostUnit::GasUnits),
            opportunity(18_000_000_000_000_000, 100_000, GasCostUnit::GasUnits),
        ];
        sort_by_net_profit(&mut candidates, 5_000_000_000);
        assert_eq!(candidates[0].expected_profit, U256::from(18_000_000_000_000_000u128));
    }

    #[test]
    fn refuses_fee_cap_below_projected_base_fee() {
        assert_eq!(next_block_gas_price_wei(8, 1, 9), None);
    }
}
