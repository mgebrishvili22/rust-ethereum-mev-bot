//! Curve V2 (CryptoSwap) pricing — faithful port of the on-chain invariant.
//!
//! Curve V2 (TriCrypto / two-coin crypto pools) does NOT use x*y=k. It uses the
//! gamma-amplified invariant solved by Newton iteration (newton_D / newton_y),
//! with balances transformed into a common unit via `price_scale`. Treating it
//! as constant-product (the old stub) produced wildly phantom prices, so these
//! pools were filtered out — exactly where the biggest arbs (e.g. the $39,970
//! whale) actually live. This module computes the real output.
//!
//! Ported from Curve's `CurveCryptoMath` (CryptoSwapMath): newton_D, newton_y,
//! reduce_coefficient / dynamic fee. Verified against on-chain `get_dy` by the
//! `curve_v2_verify` bin.

use alloy::primitives::{Address, U256};
use crate::pricing::impact::ImpactResult;

const A_MULTIPLIER: u128 = 10_000;

#[inline]
fn u(x: u128) -> U256 { U256::from(x) }
#[inline]
fn e18() -> U256 { U256::from(1_000_000_000_000_000_000u128) }

/// Geometric mean of the (already price-scaled) balances, used to seed newton_D.
fn geometric_mean(x: &[U256]) -> Option<U256> {
    let n = x.len() as u64;
    // D = n * prod(x)^(1/n) — solved by Newton on D^n = prod(x) * n^n... but the
    // Curve contract uses a simpler fixed-point geometric mean. We approximate the
    // seed with the Newton mean used on-chain.
    let mut d = x[0];
    for v in &x[1..] { d = d.checked_mul(*v)?; } // prod (may be large; checked)
    // nth root via Newton.
    // seed
    let mut root = {
        // crude seed: average
        let mut s = U256::ZERO;
        for v in x { s += *v; }
        s / U256::from(n)
    };
    if root.is_zero() { return None; }
    for _ in 0..255 {
        // root_new = ((n-1)*root + prod/root^(n-1)) / n
        let mut denom = U256::from(1u64);
        for _ in 0..(n - 1) { denom = denom.checked_mul(root)?; }
        if denom.is_zero() { return None; }
        let term = d / denom;
        let root_new = (U256::from(n - 1) * root + term) / U256::from(n);
        let diff = if root_new > root { root_new - root } else { root - root_new };
        root = root_new;
        if diff <= U256::from(1u64) { break; }
    }
    Some(root)
}

/// newton_D: solve the CryptoSwap invariant for D given balances `x` (price-scaled),
/// ann = A * N^N (A already × A_MULTIPLIER), and gamma.
fn newton_d(ann: U256, gamma: U256, x: &[U256]) -> Option<U256> {
    let n = x.len();
    let nn = U256::from(n as u64);
    // sort descending
    let mut xs: Vec<U256> = x.to_vec();
    xs.sort_by(|a, b| b.cmp(a));
    let mean = geometric_mean(&xs)?;
    let mut d = nn.checked_mul(mean)?;
    let mut s = U256::ZERO;
    for v in &xs { s = s.checked_add(*v)?; }

    for _ in 0..255 {
        let d_prev = d;
        // K0 = prod( x_i * N / D ) scaled to 1e18
        let mut k0 = e18();
        for _x in &xs {
            // k0 = k0 * _x * N / D
            k0 = k0.checked_mul(*x_ref(_x))?.checked_mul(nn)? / d;
        }
        // _g1k0 = |gamma + 1e18 - K0| + 1
        let g1 = gamma.checked_add(e18())?;
        let g1k0 = if g1 > k0 { g1 - k0 + U256::from(1u64) } else { k0 - g1 + U256::from(1u64) };

        // mul1 = 1e18 * D / gamma * g1k0 / gamma * g1k0 * A_MULTIPLIER / ann
        let mut mul1 = e18().checked_mul(d)? / gamma;
        mul1 = mul1.checked_mul(g1k0)? / gamma;
        mul1 = mul1.checked_mul(g1k0)?.checked_mul(u(A_MULTIPLIER))? / ann;

        // mul2 = (2e18) * N * K0 / g1k0
        let mul2 = (e18() * U256::from(2u64)).checked_mul(nn)?.checked_mul(k0)? / g1k0;

        // neg_fprime = (S + S*mul2/1e18) + mul1*N/K0 - mul2*D/1e18
        let neg_fprime = (s + s.checked_mul(mul2)? / e18())
            .checked_add(mul1.checked_mul(nn)? / k0)?
            .checked_sub(mul2.checked_mul(d)? / e18())?;

        // D = (D*(neg_fprime+S))/neg_fprime - (D*D/neg_fprime) ± mul1 term
        let d_plus = d.checked_mul(neg_fprime.checked_add(s)?)? / neg_fprime;
        let mut d_minus = d.checked_mul(d)? / neg_fprime;
        if e18() > k0 {
            d_minus = d_minus.checked_add(d.checked_mul(mul1 / neg_fprime)? / e18() * (e18() - k0) / k0)?;
        } else {
            d_minus = d_minus.checked_sub(d.checked_mul(mul1 / neg_fprime)? / e18() * (k0 - e18()) / k0)?;
        }
        d = if d_plus > d_minus { d_plus - d_minus } else { (d_minus - d_plus) / U256::from(2u64) };

        let diff = if d > d_prev { d - d_prev } else { d_prev - d };
        if diff.checked_mul(u(10_000_000_000_000_000))? < d.max(e18()) {
            return Some(d);
        }
    }
    Some(d)
}

#[inline]
fn x_ref(x: &U256) -> &U256 { x }

/// newton_y: solve for x[i] given D and the other balances. `x` is price-scaled.
fn newton_y(ann: U256, gamma: U256, x: &[U256], d: U256, i: usize) -> Option<U256> {
    let n = x.len();
    let nn = U256::from(n as u64);
    let mut y = d / nn;
    let mut k0_i = e18();
    let mut s_i = U256::ZERO;

    // x_sorted = balances excluding i, sorted descending
    let mut x_sorted: Vec<U256> = Vec::with_capacity(n - 1);
    for (k, v) in x.iter().enumerate() { if k != i { x_sorted.push(*v); } }
    x_sorted.sort_by(|a, b| b.cmp(a));

    for v in &x_sorted { s_i = s_i.checked_add(*v)?; }
    for v in &x_sorted {
        y = y.checked_mul(d)? / (v.checked_mul(nn)?);
        k0_i = k0_i.checked_mul(*v)?.checked_mul(nn)? / d;
    }

    for _ in 0..255 {
        let y_prev = y;
        let k0 = k0_i.checked_mul(y)?.checked_mul(nn)? / d;
        let s = s_i + y;
        let g1 = gamma.checked_add(e18())?;
        let g1k0 = if g1 > k0 { g1 - k0 + U256::from(1u64) } else { k0 - g1 + U256::from(1u64) };

        let mut mul1 = e18().checked_mul(d)? / gamma;
        mul1 = mul1.checked_mul(g1k0)? / gamma;
        mul1 = mul1.checked_mul(g1k0)?.checked_mul(u(A_MULTIPLIER))? / ann;

        let mul2 = e18().checked_add((e18() * U256::from(2u64)).checked_mul(k0)? / g1k0)?;

        let mut yfprime = e18().checked_mul(y)?.checked_add(s.checked_mul(mul2)?)?.checked_add(mul1)?;
        let dyfprime = d.checked_mul(mul2)?;
        if yfprime < dyfprime {
            y = y_prev / U256::from(2u64);
            continue;
        }
        yfprime -= dyfprime;
        let fprime = yfprime / y;

        let mut y_minus = mul1 / fprime;
        let y_plus = (yfprime + e18().checked_mul(d)?) / fprime + y_minus.checked_mul(e18())? / k0;
        y_minus += e18().checked_mul(s)? / fprime;

        y = if y_plus < y_minus { y_prev / U256::from(2u64) } else { y_plus - y_minus };

        let diff = if y > y_prev { y - y_prev } else { y_prev - y };
        if diff.checked_mul(u(10_000_000_000_000_000))? < y.max(e18()) {
            return Some(y);
        }
    }
    Some(y)
}

/// Compute the output of a Curve V2 swap of `dx` of coin `i` → coin `j`,
/// faithfully mirroring the on-chain TriCrypto `get_dy`.
///
/// - `balances`:   raw token balances.
/// - `precisions`: 10^(18-decimals) per coin (normalizes decimals).
/// - `price_scale`: pool `price_scale` for coins 1..n-1 (length n-1), 1e18-based.
/// - `ann`:        the value `A()` returns (already A·N^N·A_MULTIPLIER) — used as-is.
/// - `gamma`:      1e18-based.
/// - `mid_fee`:    raw pool fee (applied as fee/1e10).
/// CryptoSwap reduction_coefficient K used by the dynamic fee: ~1e18 when balanced,
/// → 0 as the pool gets imbalanced.
fn reduction_coefficient(xp: &[U256], fee_gamma: U256) -> Option<U256> {
    let n = xp.len() as u64;
    let nn = U256::from(n);
    let mut s = U256::ZERO;
    for v in xp { s = s.checked_add(*v)?; }
    if s.is_zero() { return None; }
    let mut k = e18();
    for v in xp { k = k.checked_mul(nn)?.checked_mul(*v)? / s; }
    if fee_gamma > U256::ZERO {
        k = fee_gamma.checked_mul(e18())? / (fee_gamma.checked_add(e18())?.checked_sub(k.min(e18().checked_add(fee_gamma)?))?);
    }
    Some(k)
}

/// Dynamic fee = (mid_fee·f + out_fee·(1e18−f)) / 1e18, raw (applied as /1e10).
fn dynamic_fee(xp: &[U256], mid_fee: u64, out_fee: u64, fee_gamma: U256) -> Option<u128> {
    let f = reduction_coefficient(xp, fee_gamma)?;
    let mid = u(mid_fee as u128);
    let out = u(out_fee as u128);
    let fee = (mid.checked_mul(f)?.checked_add(out.checked_mul(e18().checked_sub(f.min(e18()))?)?)?) / e18();
    Some(fee.to::<u128>())
}

pub fn compute_curve_v2_get_dy(
    balances: &[u128],
    precisions: &[U256],
    price_scale: &[U256],
    ann: U256,
    gamma: U256,
    mid_fee: u64,
    out_fee: u64,
    fee_gamma: U256,
    i: usize,
    j: usize,
    dx: U256,
) -> Option<U256> {
    let n = balances.len();
    if n < 2 || i >= n || j >= n || i == j || precisions.len() < n { return None; }
    if balances[i] == 0 || balances[j] == 0 || dx.is_zero() { return None; }

    // xp[k] = balances[k] * precisions[k]                       (k == 0)
    //       = balances[k] * price_scale[k-1] * precisions[k]/1e18 (k >= 1)
    let scale_k = |k: usize, bal: U256| -> Option<U256> {
        if k == 0 {
            bal.checked_mul(precisions[0])
        } else {
            Some(bal.checked_mul(*price_scale.get(k - 1)?)?.checked_mul(precisions[k])? / e18())
        }
    };

    let mut xp0: Vec<U256> = Vec::with_capacity(n);
    for k in 0..n { xp0.push(scale_k(k, u(balances[k]))?); }

    // D of the CURRENT balances (the invariant the pool stores).
    let d = newton_d(ann, gamma, &xp0)?;

    // Apply the input in raw units, then re-scale coin i.
    let mut xp = xp0;
    let bal_i_new = u(balances[i]).checked_add(dx)?;
    xp[i] = scale_k(i, bal_i_new)?;

    let y = newton_y(ann, gamma, &xp, d, j)?;
    if xp[j] <= y { return None; }
    let dy_xp = xp[j] - y - U256::from(1u64);

    // Post-swap balances (price-scaled) for the dynamic-fee calc.
    let mut xp_final = xp.clone();
    xp_final[j] = y;

    // Back to token units of coin j.
    let mut dy = if j == 0 {
        dy_xp / precisions[0]
    } else {
        dy_xp.checked_mul(e18())? / price_scale.get(j - 1)?.checked_mul(precisions[j])?
    };
    // Subtract the dynamic pool fee (raw fee / 1e10).
    let fee = dynamic_fee(&xp_final, mid_fee, out_fee, fee_gamma).unwrap_or(mid_fee as u128);
    dy = dy.checked_sub(dy.checked_mul(u(fee))? / u(10_000_000_000))?;
    Some(dy)
}

/// Adapter used by `impact.rs`. Falls back to None (skip) if params are missing,
/// rather than the old constant-product approximation that produced phantom prices.
pub fn compute_curve_v2_impact(
    balances: &[u128],
    amount_in: U256,
    token_in_idx: usize,
    token_out_idx: usize,
    mid_fee_bps: u32,
) -> Option<ImpactResult> {
    // This thin signature lacks A/gamma/price_scale — the richer caller in impact.rs
    // should use `compute_curve_v2_full`. Kept for compatibility; without the gamma
    // params we cannot price correctly, so return None (skip) instead of phantom x*y=k.
    let _ = (balances, amount_in, token_in_idx, token_out_idx, mid_fee_bps);
    None
}
