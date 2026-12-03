//! A1.1 — Victim Price Impact Assessment
//!
//! Cheap pre-filter: computes victim's price impact on each pool
//! in their swap path. No REVM, just deterministic pool math.

use alloy::primitives::{Address, U256};
use crate::pricing::simulator::{simulate_swap, PostSwapState};
use crate::state::pool::Pool;
use crate::state::State;
use crate::executor::flashloan_router::{WETH, USDC, USDT, DAI, WBTC};

/// Minimum price impact to consider (0.05%)
pub const MIN_IMPACT_PCT: f64 = 0.05;

/// Minimum victim trade size in USD.
/// Lowered to 0.5 — estimate_trade_usd can under-estimate unknown token prices.
/// Upper-bound and sizing modules will reject unprofitable opportunities anyway.
pub const MIN_TRADE_USD: f64 = 0.5;

/// Assessed victim impact on a single pool
#[derive(Debug, Clone)]
pub struct VictimImpact {
    pub pool_address: Address,
    pub token_in: Address,
    pub token_out: Address,
    pub amount_in: U256,
    pub amount_out: U256,
    pub impact_pct: f64,
    pub trade_usd: f64,
    pub pool: Pool,
    pub post_swap: PostSwapState,
    pub zero_for_one: bool,
}

/// Pre-filter diagnostic result (ALL pool touches, even failing ones)
#[derive(Debug, Clone)]
pub struct DiagnosticImpact {
    pub pool_found: bool,
    pub impact_pct: f64,
    pub trade_usd: f64,
    pub token_in: Address,
    pub token_out: Address,
}

/// Walk victim's swap path and diagnose ALL pool touches (no filtering)
/// Returns: (passing_impacts, all_diagnostics)
pub fn find_impactful_pools_diagnostic(
    path: &[Address],
    amount_in: U256,
    eth_price: f64,
    state: &State,
) -> (Vec<VictimImpact>, Vec<DiagnosticImpact>) {
    let mut impacts = Vec::new();
    let mut diagnostics = Vec::new();
    let mut current_amount = amount_in;

    for window in path.windows(2) {
        let (tok_a, tok_b) = (window[0], window[1]);

        let pool = match find_best_pool_for_pair(tok_a, tok_b, state) {
            Some(p) => p,
            None => {
                diagnostics.push(DiagnosticImpact {
                    pool_found: false,
                    impact_pct: 0.0,
                    trade_usd: 0.0,
                    token_in: tok_a,
                    token_out: tok_b,
                });
                continue;
            }
        };

        if let Some(result) = simulate_swap(&pool, current_amount, tok_a) {
            let trade_usd = estimate_trade_usd(tok_a, current_amount, eth_price, state);

            diagnostics.push(DiagnosticImpact {
                pool_found: true,
                impact_pct: result.price_impact_pct,
                trade_usd,
                token_in: tok_a,
                token_out: tok_b,
            });

            // Check if it passes filters
            if result.price_impact_pct >= MIN_IMPACT_PCT && trade_usd >= MIN_TRADE_USD {
                let zero_for_one = pool.token0 == tok_a;
                let token_out = if zero_for_one { pool.token1 } else { pool.token0 };
                impacts.push(VictimImpact {
                    pool_address: pool.address,
                    token_in: tok_a,
                    token_out,
                    amount_in: current_amount,
                    amount_out: result.amount_out,
                    impact_pct: result.price_impact_pct,
                    trade_usd,
                    pool: pool.clone(),
                    post_swap: result.new_state,
                    zero_for_one,
                });
            }

            current_amount = result.amount_out;
        } else {
            diagnostics.push(DiagnosticImpact {
                pool_found: true,
                impact_pct: 0.0,
                trade_usd: 0.0,
                token_in: tok_a,
                token_out: tok_b,
            });
            break;
        }
    }

    (impacts, diagnostics)
}

/// Estimate trade size in USD from input token
pub fn estimate_trade_usd(
    token_in: Address,
    amount_in: U256,
    eth_price: f64,
    state: &State,
) -> f64 {
    // Cap: anything > 1e24 wei (1M tokens with 18 decimals) is likely garbage
    let max_sane = alloy::primitives::U256::from(1_000_000_000_000_000_000_000_000u128); // 1e24
    let capped_in = if amount_in > max_sane { max_sane } else { amount_in };
    let amount_u128: u128 = capped_in.try_into().unwrap_or(0);
    if amount_u128 == 0 { return 0.0; }

    if token_in == WETH {
        return (amount_u128 as f64 / 1e18) * eth_price;
    }
    if token_in == USDC || token_in == USDT {
        return amount_u128 as f64 / 1e6;
    }
    if token_in == DAI {
        return amount_u128 as f64 / 1e18;
    }
    if token_in == WBTC {
        return (amount_u128 as f64 / 1e8) * eth_price * 15.0;
    }

    // Try WETH pair estimation via pool_graph O(k) lookup
    {
        let weth_pools = state.pool_graph.read().pools_for_pair(&token_in, &WETH);
        for addr in &weth_pools {
            // SHADOW: use predicted reserves for more accurate trade USD estimation
            if let Some(pool) = state.get_pool_shadowed(addr) {
                if let Some(result) = simulate_swap(&pool, capped_in, token_in) {
                    let weth_out: u128 = result.amount_out.try_into().unwrap_or(0);
                    return (weth_out as f64 / 1e18) * eth_price;
                }
            }
        }
    }

    // Try USDC pair via pool_graph O(k) lookup
    {
        let usdc_pools = state.pool_graph.read().pools_for_pair(&token_in, &USDC);
        for addr in &usdc_pools {
            // SHADOW: use predicted reserves for more accurate trade USD estimation
            if let Some(pool) = state.get_pool_shadowed(addr) {
                if let Some(result) = simulate_swap(&pool, capped_in, token_in) {
                    let usdc_out: u128 = result.amount_out.try_into().unwrap_or(0);
                    return usdc_out as f64 / 1e6;
                }
            }
        }
    }

    // Conservative fallback via pool_graph: if token has any pool, assume $5
    {
        let graph = state.pool_graph.read();
        let token_pools = graph.pools_for_token(&token_in);
        if !token_pools.is_empty() {
            return 5.0; // assume $5 so it passes MIN_TRADE_USD but won't fool sizing
        }
    }

    0.0
}

/// Assess victim's price impact on a specific pool
pub fn assess_victim_impact(
    pool: &Pool,
    amount_in: U256,
    token_in: Address,
    eth_price: f64,
    state: &State,
) -> Option<VictimImpact> {
    let zero_for_one = pool.token0 == token_in;
    let token_out = if zero_for_one { pool.token1 } else { pool.token0 };

    let result = simulate_swap(pool, amount_in, token_in)?;

    if result.price_impact_pct < MIN_IMPACT_PCT {
        return None;
    }

    let trade_usd = estimate_trade_usd(token_in, amount_in, eth_price, state);
    if trade_usd < MIN_TRADE_USD {
        return None;
    }

    Some(VictimImpact {
        pool_address: pool.address,
        token_in,
        token_out,
        amount_in,
        amount_out: result.amount_out,
        impact_pct: result.price_impact_pct,
        trade_usd,
        pool: pool.clone(),
        post_swap: result.new_state,
        zero_for_one,
    })
}

/// Walk victim's swap path and find ALL impactful pool touches
pub fn find_impactful_pools(
    path: &[Address],
    amount_in: U256,
    eth_price: f64,
    state: &State,
) -> Vec<VictimImpact> {
    let mut impacts = Vec::new();
    let mut current_amount = amount_in;

    for window in path.windows(2) {
        let (tok_a, tok_b) = (window[0], window[1]);

        let pool = match find_best_pool_for_pair(tok_a, tok_b, state) {
            Some(p) => p,
            None => continue,
        };

        if let Some(impact) = assess_victim_impact(&pool, current_amount, tok_a, eth_price, state) {
            current_amount = impact.amount_out;
            impacts.push(impact);
        } else {
            if let Some(result) = simulate_swap(&pool, current_amount, tok_a) {
                current_amount = result.amount_out;
            } else {
                break;
            }
        }
    }

    impacts
}

/// Find highest-liquidity pool for a token pair
/// Uses pool_graph O(k) lookup instead of O(n) full scan.
/// If shadow state exists for a pool, returns predicted post-mempool reserves.
pub fn find_best_pool_for_pair(token_a: Address, token_b: Address, state: &State) -> Option<Pool> {
    let mut best: Option<Pool> = None;
    let mut best_liq: u128 = 0;

    // Fast path: use pool_graph index for O(k) lookup
    let candidate_addrs = state.pool_graph.read().pools_for_pair(&token_a, &token_b);
    for addr in &candidate_addrs {
        if state.is_pool_blacklisted(addr) { continue; }
        // SHADOW: prefer predicted post-mempool state over canonical
        let pool = match state.get_pool_shadowed(addr) {
            Some(p) => p,
            None => continue,
        };
        let (r0, r1) = pool.get_virtual_reserves();
        let liq = r0.min(r1);
        if liq > best_liq {
            best_liq = liq;
            best = Some(pool);
        }
    }

    // Fallback: check Curve / BalancerV2 multi-token pools that pool_graph
    // may not index (they have >2 tokens, graph stores token0/token1 only)
    if best.is_none() {
        for entry in state.pools.iter() {
            let pool_canonical = entry.value();
            let matches = match &pool_canonical.variant {
                crate::state::pool::PoolVariant::Curve(curve) => {
                    curve.coins.contains(&token_a) && curve.coins.contains(&token_b)
                }
                crate::state::pool::PoolVariant::BalancerV2(bal) => {
                    bal.tokens.contains(&token_a) && bal.tokens.contains(&token_b)
                }
                _ => false,
            };
            if !matches { continue; }
            if state.is_pool_blacklisted(&pool_canonical.get_id()) { continue; }

            // Use shadow state if available
            let pool = state.get_pool_shadowed(&pool_canonical.get_id())
                .unwrap_or_else(|| pool_canonical.clone());
            let (r0, r1) = pool.get_virtual_reserves();
            let liq = r0.min(r1);
            if liq > best_liq {
                best_liq = liq;
                best = Some(pool);
            }
        }
    }

    best
}
