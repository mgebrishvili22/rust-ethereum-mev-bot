//! Universal Swap Step Encoder
//!
//! Routes swap encoding to the correct DEX-specific calldata based on PoolVariant.
//! V2/V3 hops call their pools directly; helper routing stays disabled until a
//! hardened helper deployment is verified.
//! V3 swaps pay through the executor's validated callback.
//! V4 uses the Universal Router; Curve, Balancer, Fluid, and DODO use venue-specific calls.
//! Unsupported hops reject the whole route instead of producing partial calldata.

use super::v4_flash::V4_POOL_MANAGER;
use crate::executor::encoder::SwapEncoder;
use crate::state::pool::{supported_v3_factory, CurveV2AbiFamily, Pool, PoolVariant};
use alloy::primitives::aliases::U24;
use alloy::primitives::{address, Address, Bytes, U256};
use std::sync::OnceLock;

// V3/V4 sqrt-price limits (uncapped)
pub const MIN_SQRT_RATIO_PLUS_ONE: U256 = U256::from_limbs([4295128740, 0, 0, 0]);
pub const MAX_SQRT_RATIO_MINUS_ONE: U256 = U256::from_limbs([
    0x5D951D5263988D25,
    0xEFD1FC6A50648849,
    0x00000000FFFD8963,
    0x0000000000000000,
]);

/// Default ArbHelper deployment. Override with ARB_HELPER_ADDRESS after redeploying.
pub const ARB_HELPER: Address = address!("F6bC4EAd2C13D6fA08756235Eb886b2658F832e6");

/// Resolve the helper address once at startup so a fee-aware redeployment can
/// be selected from configuration without recompiling the bot.
pub fn arb_helper_address() -> Address {
    static CONFIGURED: OnceLock<Address> = OnceLock::new();
    *CONFIGURED.get_or_init(|| {
        std::env::var("ARB_HELPER_ADDRESS")
            .ok()
            .and_then(|value| value.parse::<Address>().ok())
            .unwrap_or(ARB_HELPER)
    })
}

/// Uniswap Universal Router (V4-capable, mainnet). V4 swap hops are routed through
/// it so the UR owns the PoolManager unlock/settle/take — our contract just calls it.
pub const UNIVERSAL_ROUTER: Address = address!("66a9893cC07D91D95644AEDD05D03f95e1dBA8Af");

#[derive(Debug, Clone)]
pub struct SwapStep {
    pub target: Address,
    pub calldata: Bytes,
    pub value: U256,
}

/// Encode a single swap on any supported pool type.
pub fn encode_swap_steps(
    pool: &Pool,
    token_in: Address,
    amount_in: U256,
    amount_out_min: U256,
    recipient: Address,
) -> Vec<SwapStep> {
    let zero_for_one = pool.token0 == token_in;
    match &pool.variant {
        PoolVariant::UniswapV2(_v2) => {
            let (amount0_out, amount1_out) = if zero_for_one {
                (U256::ZERO, amount_out_min)
            } else {
                (amount_out_min, U256::ZERO)
            };
            vec![
                SwapStep {
                    target: token_in,
                    calldata: SwapEncoder::encode_erc20_transfer(pool.address, amount_in),
                    value: U256::ZERO,
                },
                SwapStep {
                    target: pool.address,
                    calldata: SwapEncoder::encode_uniswap_v2_swap(
                        amount0_out,
                        amount1_out,
                        recipient,
                        Bytes::new(),
                    ),
                    value: U256::ZERO,
                },
            ]
        }
        PoolVariant::UniswapV3(v3) => {
            let sqrt_price_limit = if zero_for_one {
                MIN_SQRT_RATIO_PLUS_ONE
            } else {
                MAX_SQRT_RATIO_MINUS_ONE
            };
            let callback_data =
                SwapEncoder::encode_v3_callback_data(pool.token0, pool.token1, U24::from(v3.fee));
            // Uniswap V3 uses positive amountSpecified for exact input.
            let amount_i128: i128 = amount_in.try_into().unwrap_or(i128::MAX);
            vec![SwapStep {
                target: pool.address,
                calldata: SwapEncoder::encode_uniswap_v3_swap(
                    recipient,
                    zero_for_one,
                    amount_i128,
                    sqrt_price_limit,
                    callback_data,
                ),
                value: U256::ZERO,
            }]
        }
        PoolVariant::UniswapV4(v4) => {
            let hook = v4.hook_address.unwrap_or(Address::ZERO);
            let pool_key = (
                pool.token0,
                pool.token1,
                U24::from(v4.fee),
                v4.tick_spacing,
                hook,
            );
            let sqrt_price_limit = if zero_for_one {
                MIN_SQRT_RATIO_PLUS_ONE
            } else {
                MAX_SQRT_RATIO_MINUS_ONE
            };
            // PoolManager uses the same sign convention: negative is exact input.
            let amount_i128: i128 = amount_in.try_into().unwrap_or(i128::MAX);
            vec![SwapStep {
                target: V4_POOL_MANAGER,
                calldata: SwapEncoder::encode_uniswap_v4_swap(
                    pool_key,
                    zero_for_one,
                    amount_i128.saturating_neg(),
                    sqrt_price_limit,
                    Bytes::new(),
                ),
                value: U256::ZERO,
            }]
        }
        PoolVariant::Curve(curve) => {
            let token_out = if zero_for_one {
                pool.token1
            } else {
                pool.token0
            };
            let i = curve.coins.iter().position(|&c| c == token_in).unwrap_or(0) as i128;
            let j = curve
                .coins
                .iter()
                .position(|&c| c == token_out)
                .unwrap_or(1) as i128;
            vec![SwapStep {
                target: pool.address,
                calldata: SwapEncoder::encode_curve_swap(i, j, amount_in, amount_out_min),
                value: U256::ZERO,
            }]
        }
        PoolVariant::CurveV2(curve) => {
            let token_out = if zero_for_one { pool.token1 } else { pool.token0 };
            let (Some(i), Some(j), Some(abi_family)) = (
                curve.coins.iter().position(|&coin| coin == token_in),
                curve.coins.iter().position(|&coin| coin == token_out),
                curve.swap_abi_family,
            ) else {
                return Vec::new();
            };
            let Some(calldata) = SwapEncoder::encode_curve_v2_swap(
                abi_family,
                curve.coins.len(),
                U256::from(i),
                U256::from(j),
                amount_in,
                amount_out_min,
                recipient,
            ) else {
                return Vec::new();
            };
            vec![SwapStep { target: pool.address, calldata, value: U256::ZERO }]
        }
        PoolVariant::BalancerV2(bal) => {
            let token_out = if zero_for_one {
                pool.token1
            } else {
                pool.token0
            };
            vec![SwapStep {
                target: "0xBA12222222228d8Ba445958a75a0704d566BF2C8"
                    .parse::<Address>()
                    .unwrap(),
                calldata: SwapEncoder::encode_balancer_swap(
                    bal.pool_id,
                    0,
                    token_in,
                    token_out,
                    amount_in,
                    Bytes::new(),
                    recipient,
                    recipient,
                ),
                value: U256::ZERO,
            }]
        }
        PoolVariant::FluidDex(_fluid) => {
            // FluidDex: transfer token_in to pool, then call swap on pool
            // FluidDex pools behave like V2 (transfer-then-swap) with AMM reserves
            let (amount0_out, amount1_out) = if zero_for_one {
                (U256::ZERO, amount_out_min)
            } else {
                (amount_out_min, U256::ZERO)
            };
            vec![
                SwapStep {
                    target: token_in,
                    calldata: SwapEncoder::encode_erc20_transfer(pool.address, amount_in),
                    value: U256::ZERO,
                },
                SwapStep {
                    target: pool.address,
                    calldata: SwapEncoder::encode_uniswap_v2_swap(
                        amount0_out,
                        amount1_out,
                        recipient,
                        Bytes::new(),
                    ),
                    value: U256::ZERO,
                },
            ]
        }
        PoolVariant::Dodo(dodo) => {
            // DODO PMM: transfer token_in to pool, then call sellBase or sellQuote
            use crate::strategies::curve_dodo::DodoEncoder;
            let is_selling_base = token_in == dodo.base_token;
            let calldata = if is_selling_base {
                DodoEncoder::encode_sell_base(recipient)
            } else {
                DodoEncoder::encode_sell_quote(recipient)
            };
            vec![
                SwapStep {
                    target: token_in,
                    calldata: SwapEncoder::encode_erc20_transfer(pool.address, amount_in),
                    value: U256::ZERO,
                },
                SwapStep {
                    target: pool.address,
                    calldata,
                    value: U256::ZERO,
                },
            ]
        }
        PoolVariant::Bancor(bancor) => {
            // Bancor V3/V4: Uses a network router contract for swaps
            // Bancor pools have reserve tokens and use a different swap mechanism
            // For now, use a generic swap call on the pool address
            // Bancor swap: pool.swap(tokenIn, amountIn, minAmountOut, target)
            let token_out = if zero_for_one {
                pool.token1
            } else {
                pool.token0
            };
            vec![SwapStep {
                target: pool.address,
                calldata: SwapEncoder::encode_bancor_swap(
                    token_in,
                    token_out,
                    amount_in,
                    amount_out_min,
                    recipient,
                ),
                value: U256::ZERO,
            }]
        }
        _ => vec![],
    }
}

/// ArbHelper routing is disabled until a hardened deployment is verified.
/// All supported V2 variants have a direct pair-transfer/swap path below.
fn is_helper_hop(_pool: &Pool) -> bool {
    false
}

/// Build multi-hop execution steps for a cyclic/linear route.
/// V2 hops call pairs directly; V3 swaps call the pool and use the executor's
/// validated callback. V4/Curve/Balancer use their native routes.
pub fn build_multihop_steps(
    pools: &[&Pool],
    token_path: &[Address],
    amounts_with_slippage: &[u128],
    input_amount: U256,
    contract_address: Address,
) -> (Vec<Address>, Vec<Bytes>, Vec<U256>) {
    build_multihop_steps_with_amounts(
        pools,
        token_path,
        amounts_with_slippage,
        amounts_with_slippage,
        input_amount,
        contract_address,
    )
}

/// Build route calls with distinct expected outputs and minimum-output guards.
/// The next hop consumes the predicted full output; min-outs remain guards for
/// venues that encode them. Exact bundle simulation rejects state drift that
/// leaves less than the next hop's exact-input amount available.
pub fn build_multihop_steps_with_amounts(
    pools: &[&Pool],
    token_path: &[Address],
    expected_amounts: &[u128],
    minimum_amounts: &[u128],
    input_amount: U256,
    contract_address: Address,
) -> (Vec<Address>, Vec<Bytes>, Vec<U256>) {
    if pools.is_empty()
        || token_path.len() < pools.len()
        || expected_amounts.len() < pools.len()
        || minimum_amounts.len() < pools.len()
    {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    // A direct V3 swap has no output-minimum parameter in the pool's
    // `swap` ABI. The supported exact-input handoffs below still fail closed:
    // V2 checks its invariant, while V3/V4 pull the quoted input amount from
    // the executor/router and revert if the preceding hop under-delivered.
    // Keep other intermediate handoffs disabled until their input invariant is
    // explicit in this encoder.
    if pools.iter().enumerate().any(|(index, pool)| {
        index + 1 < pools.len()
            && matches!(pool.variant, PoolVariant::UniswapV3(_))
            && !matches!(
                pools[index + 1].variant,
                PoolVariant::UniswapV2(_)
                    | PoolVariant::UniswapV3(_)
                    | PoolVariant::UniswapV4(_)
                    | PoolVariant::CurveV2(_)
            )
    }) {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    if let Some((pool, factory)) = pools.iter().find_map(|pool| match &pool.variant {
        PoolVariant::UniswapV3(v3)
            if v3
                .factory
                .map_or(true, |factory| !supported_v3_factory(factory)) =>
        {
            Some((pool, v3.factory))
        }
        _ => None,
    }) {
        tracing::warn!(
            "[ROUTE-ENCODE-SKIP] pool={} kind=v3 factory={:?} reason=unsupported_or_unknown_v3_factory",
            pool.address,
            factory
        );
        return (Vec::new(), Vec::new(), Vec::new());
    }

    let mut targets = Vec::new();
    let mut payloads = Vec::new();
    let mut values = Vec::new();
    let helper_address = arb_helper_address();

    // Track where tokens currently are
    let mut tokens_at_helper = false;
    // When a V2-like hop routes output directly to the next pool address,
    // the next hop must not do an extra ERC20.transfer from contract.
    let mut prefunded_legacy_pool: Option<Address> = None;

    for (i, pool) in pools.iter().enumerate() {
        let targets_before_hop = targets.len();
        let is_last = i == pools.len() - 1;
        let token_in = token_path[i];
        let route_token_out = token_path.get(i + 1).copied().unwrap_or(token_path[0]);
        let amount_in = if i == 0 {
            input_amount
        } else {
            U256::from(expected_amounts[i - 1])
        };
        let amount_out_min = U256::from(minimum_amounts[i]);
        let this_is_helper = is_helper_hop(pool);
        let next_is_helper = if is_last {
            false
        } else {
            is_helper_hop(pools[i + 1])
        };
        let prefunded_here = prefunded_legacy_pool
            .map(|addr| addr == pool.address)
            .unwrap_or(false);

        if this_is_helper {
            // --- HELPER HOP (V2): route through ArbHelper ---

            // If tokens are at contract, transfer to helper
            if !tokens_at_helper {
                targets.push(token_in);
                payloads.push(SwapEncoder::encode_erc20_transfer(helper_address, amount_in));
                values.push(U256::ZERO);
            }

            // Output destination: helper if next hop is also helper, contract otherwise
            let recipient = if is_last || !next_is_helper {
                contract_address
            } else {
                helper_address
            };

            match &pool.variant {
                PoolVariant::UniswapV2(_) => {
                    targets.push(helper_address);
                    payloads.push(SwapEncoder::encode_arb_helper_v2_swap(
                        token_in,
                        pool.address,
                        recipient,
                    ));
                    values.push(U256::ZERO);
                }
                _ => unreachable!(),
            }

            // After a helper hop, tokens are at recipient
            tokens_at_helper = recipient == helper_address;
            prefunded_legacy_pool = None;
        } else {
            // --- DIRECT HOP (V3/V4/Curve/Balancer): pool-specific encoding ---
            // Tokens must be at the executor for direct pool hops unless the
            // preceding pool deliberately prefunded this pool.

            let recipient = if is_last {
                contract_address
            } else {
                // V55: Direct routing optimization
                // Send outputs directly only to pools that accept prefunded input.
                if let Some(next_pool) = pools.get(i + 1) {
                    let accepts_prefunded_input = match &next_pool.variant {
                        // Direct V2 pairs consume input prefunded to the pair.
                        PoolVariant::UniswapV2(_) => !is_helper_hop(next_pool),
                        PoolVariant::FluidDex(_) | PoolVariant::Dodo(_) => true,
                        _ => false,
                    };
                    let current_supports_recipient = match &pool.variant {
                        PoolVariant::UniswapV2(_)
                        | PoolVariant::UniswapV3(_)
                        | PoolVariant::FluidDex(_)
                        | PoolVariant::Dodo(_) => true,
                        PoolVariant::CurveV2(curve) => {
                            curve.swap_abi_family == Some(CurveV2AbiFamily::TricryptoNg)
                        }
                        _ => false,
                    };
                    if accepts_prefunded_input && current_supports_recipient {
                        next_pool.address
                    } else {
                        contract_address
                    }
                } else {
                    contract_address
                }
            };

            // V17d: Approve Curve/BalancerV2 pool to spend token_in (they use transferFrom)
            match &pool.variant {
                PoolVariant::Curve(_) | PoolVariant::CurveV2(_) => {
                    targets.push(token_in);
                    payloads.push(SwapEncoder::encode_erc20_approve(pool.address, U256::MAX));
                    values.push(U256::ZERO);
                }
                PoolVariant::BalancerV2(_) => {
                    let balancer_vault: Address =
                        "BA12222222228d8Ba445958a75a0704d566BF2C8".parse().unwrap();
                    targets.push(token_in);
                    payloads.push(SwapEncoder::encode_erc20_approve(balancer_vault, U256::MAX));
                    values.push(U256::ZERO);
                }
                _ => {}
            }

            match &pool.variant {
                PoolVariant::UniswapV3(v3) => {
                    let zero_for_one = pool.token0 == token_in;
                    let sqrt_limit = if zero_for_one {
                        MIN_SQRT_RATIO_PLUS_ONE
                    } else {
                        MAX_SQRT_RATIO_MINUS_ONE
                    };
                    let amount_specified: i128 = amount_in.try_into().unwrap_or(i128::MAX);
                    let callback_data = SwapEncoder::encode_v3_callback_data(
                        pool.token0,
                        pool.token1,
                        U24::from(v3.fee),
                    );
                    targets.push(pool.address);
                    payloads.push(SwapEncoder::encode_uniswap_v3_swap(
                        recipient,
                        zero_for_one,
                        amount_specified,
                        sqrt_limit,
                        callback_data,
                    ));
                    values.push(U256::ZERO);
                }
                PoolVariant::UniswapV2(_) => {
                    // A V2 pair transfers the exact amount requested. For an
                    // intermediate hop the following exact-input call spends
                    // the quoted output, so requesting only the slippage floor
                    // leaves that call underfunded. The final hop still pays
                    // only its minimum, which is enforced by the executor's
                    // profit guard.
                    let pair_amount_out = if is_last {
                        amount_out_min
                    } else {
                        U256::from(expected_amounts[i])
                    };
                    let (amount0_out, amount1_out) = if pool.token0 == token_in {
                        (U256::ZERO, pair_amount_out)
                    } else {
                        (pair_amount_out, U256::ZERO)
                    };
                    if !prefunded_here {
                        targets.push(token_in);
                        payloads.push(SwapEncoder::encode_erc20_transfer(pool.address, amount_in));
                        values.push(U256::ZERO);
                    }
                    targets.push(pool.address);
                    payloads.push(SwapEncoder::encode_uniswap_v2_swap(
                        amount0_out,
                        amount1_out,
                        recipient,
                        Bytes::new(),
                    ));
                    values.push(U256::ZERO);
                }
                PoolVariant::UniswapV4(v4) => {
                    // Route V4 swaps through the Universal Router: transfer token_in to
                    // the UR, then call UR.execute(V4_SWAP) which internally unlocks the
                    // PoolManager, settles the input from its balance, and takes the
                    // output back to us. This avoids needing delta-aware logic in our
                    // (opaque-packed-call) contract. Output lands in this contract.
                    let hook = v4.hook_address.unwrap_or(Address::ZERO);
                    let zero_for_one = pool.token0 == token_in;
                    let token_out = if zero_for_one { pool.token1 } else { pool.token0 };
                    let amt_in: u128 = amount_in.try_into().unwrap_or(u128::MAX);
                    let amt_out_min: u128 = amount_out_min.try_into().unwrap_or(0u128);

                    // 1. Pre-fund the Universal Router with the input token.
                    targets.push(token_in);
                    payloads.push(SwapEncoder::encode_erc20_transfer(UNIVERSAL_ROUTER, amount_in));
                    values.push(U256::ZERO);

                    // 2. UR.execute(V4_SWAP: SWAP_EXACT_IN_SINGLE + SETTLE_ALL + TAKE_ALL).
                    targets.push(UNIVERSAL_ROUTER);
                    payloads.push(SwapEncoder::encode_ur_v4_exact_in_single(
                        pool.token0,
                        pool.token1,
                        U24::from(v4.fee),
                        v4.tick_spacing,
                        hook,
                        zero_for_one,
                        amt_in,
                        amt_out_min,
                        token_in,
                        token_out,
                        U256::MAX,
                    ));
                    values.push(U256::ZERO);
                }
                PoolVariant::Curve(curve) => {
                    let token_out = if pool.token0 == token_in {
                        pool.token1
                    } else {
                        pool.token0
                    };
                    let ci = curve.coins.iter().position(|&c| c == token_in).unwrap_or(0) as i128;
                    let cj = curve
                        .coins
                        .iter()
                        .position(|&c| c == token_out)
                        .unwrap_or(1) as i128;
                    targets.push(pool.address);
                    payloads.push(SwapEncoder::encode_curve_swap(
                        ci,
                        cj,
                        amount_in,
                        amount_out_min,
                    ));
                    values.push(U256::ZERO);
                }
                PoolVariant::CurveV2(curve) => {
                    let (Some(i), Some(j), Some(abi_family)) = (
                        curve.coins.iter().position(|&coin| coin == token_in),
                        curve.coins.iter().position(|&coin| coin == route_token_out),
                        curve.swap_abi_family,
                    ) else {
                        return (Vec::new(), Vec::new(), Vec::new());
                    };
                    let Some(calldata) = SwapEncoder::encode_curve_v2_swap(
                        abi_family,
                        curve.coins.len(),
                        U256::from(i),
                        U256::from(j),
                        amount_in,
                        amount_out_min,
                        recipient,
                    ) else {
                        return (Vec::new(), Vec::new(), Vec::new());
                    };
                    targets.push(pool.address);
                    payloads.push(calldata);
                    values.push(U256::ZERO);
                }
                PoolVariant::BalancerV2(bal) => {
                    let token_out = if pool.token0 == token_in {
                        pool.token1
                    } else {
                        pool.token0
                    };
                    let vault: Address =
                        "BA12222222228d8Ba445958a75a0704d566BF2C8".parse().unwrap();
                    targets.push(vault); // V17d FIX-6b: Use Vault address, not pool.address
                    payloads.push(SwapEncoder::encode_balancer_swap(
                        bal.pool_id,
                        0,
                        token_in,
                        token_out,
                        amount_in,
                        Bytes::new(),
                        contract_address,
                        contract_address,
                    ));
                    values.push(U256::ZERO);
                }
                PoolVariant::FluidDex(_) => {
                    // FluidDex: transfer-then-swap like V2
                    // An intermediate Fluid hop must deliver the full quote to
                    // the next exact-input hop. Keep the minimum only at route end.
                    let fluid_amount_out = if is_last {
                        amount_out_min
                    } else {
                        U256::from(expected_amounts[i])
                    };
                    let (amount0_out, amount1_out) = if pool.token0 == token_in {
                        (U256::ZERO, fluid_amount_out)
                    } else {
                        (fluid_amount_out, U256::ZERO)
                    };
                    if !prefunded_here {
                        targets.push(token_in);
                        payloads.push(SwapEncoder::encode_erc20_transfer(pool.address, amount_in));
                        values.push(U256::ZERO);
                    }
                    targets.push(pool.address);
                    payloads.push(SwapEncoder::encode_uniswap_v2_swap(
                        amount0_out,
                        amount1_out,
                        recipient,
                        Bytes::new(),
                    ));
                    values.push(U256::ZERO);
                }
                PoolVariant::Dodo(dodo) => {
                    use crate::strategies::curve_dodo::DodoEncoder;
                    let is_selling_base = token_in == dodo.base_token;
                    if !prefunded_here {
                        targets.push(token_in);
                        payloads.push(SwapEncoder::encode_erc20_transfer(pool.address, amount_in));
                        values.push(U256::ZERO);
                    }
                    targets.push(pool.address);
                    payloads.push(if is_selling_base {
                        DodoEncoder::encode_sell_base(recipient)
                    } else {
                        DodoEncoder::encode_sell_quote(recipient)
                    });
                    values.push(U256::ZERO);
                }
                // 30 bps V2 helper hops are handled above; other supported pool
                // variants are encoded directly here.
                _ => {}
            }

            tokens_at_helper = false;
            prefunded_legacy_pool = pools
                .get(i + 1)
                .filter(|next_pool| recipient == next_pool.address)
                .map(|next_pool| next_pool.address);
        }

        if targets.len() == targets_before_hop {
            return (Vec::new(), Vec::new(), Vec::new());
        }
    }

    (targets, payloads, values)
}

/// Returns true if any pool in the route is a Uniswap V4 pool.
/// Generic non-V4 plan builders must reject such a route; V4 execution requires
/// a separately validated V4-aware quote and execution path.
pub fn route_has_v4(pools: &[&Pool]) -> bool {
    pools
        .iter()
        .any(|p| matches!(&p.variant, PoolVariant::UniswapV4(_)))
}

/// Build a route for plan builders that do not implement V4 quote and hook
/// semantics. Reject the entire route before the generic encoder can emit a
/// Universal Router V4_SWAP command.
pub fn build_non_v4_multihop_steps(
    pools: &[&Pool],
    token_path: &[Address],
    amounts_with_slippage: &[u128],
    input_amount: U256,
    contract_address: Address,
) -> Option<(Vec<Address>, Vec<Bytes>, Vec<U256>)> {
    build_non_v4_multihop_steps_with_amounts(
        pools,
        token_path,
        amounts_with_slippage,
        amounts_with_slippage,
        input_amount,
        contract_address,
    )
}

/// Variant for callers that keep expected amounts separate from min-out guards.
pub fn build_non_v4_multihop_steps_with_amounts(
    pools: &[&Pool],
    token_path: &[Address],
    expected_amounts: &[u128],
    minimum_amounts: &[u128],
    input_amount: U256,
    contract_address: Address,
) -> Option<(Vec<Address>, Vec<Bytes>, Vec<U256>)> {
    if route_has_v4(pools) {
        return None;
    }

    let steps = build_multihop_steps_with_amounts(
        pools,
        token_path,
        expected_amounts,
        minimum_amounts,
        input_amount,
        contract_address,
    );
    if steps.0.is_empty()
        || steps.0.len() != steps.1.len()
        || steps.0.len() != steps.2.len()
    {
        return None;
    }
    Some(steps)
}

/// Build the packed `v4CallbackData` for a V4 free-flash arbitrage.
///
/// Uniswap V4's flash accounting lets us borrow tokens from the PoolManager with
/// ZERO fee inside an `unlock()` context, as long as the currency delta is settled
/// before unlock returns. The sequence executed by the contract (inside
/// `unlockCallback` → `_executePackedYul`) is:
///
///   1. `take(borrowToken, contract, amount)`     — borrow free (delta = -amount)
///   2. <inner arb swaps>                          — cycle borrowToken → … → borrowToken
///   3. `sync(borrowToken)`                        — snapshot PM reserve
///   4. `transfer(borrowToken, PM, amount)`        — send repayment to PM
///   5. `settle()`                                 — credits delta by amount → 0
///
/// The realized profit (extra borrowToken beyond `amount`) stays in the contract
/// and is measured by `executeV4` after unlock returns. The inner steps must NOT
/// touch the V4 PoolManager (those hops need their own settle/take — handled
/// separately); this path funds V2/V3/Curve arbs with free V4 capital.
///
/// Returns `[0xA2][tokenCount][tokens…][numCalls][target][value][payloadLen][payload]…`.
pub fn build_v4_freeflash_packed(
    borrow_token: Address,
    amount: U256,
    inner_targets: Vec<Address>,
    inner_payloads: Vec<Bytes>,
    inner_values: Vec<U256>,
    contract_address: Address,
    token_path: &[Address],
) -> Result<Bytes, crate::executor::flashloan_router::PackedUserDataError> {
    let n = inner_targets.len() + 4;
    let mut targets: Vec<Address> = Vec::with_capacity(n);
    let mut payloads: Vec<Bytes> = Vec::with_capacity(n);
    let mut values: Vec<U256> = Vec::with_capacity(n);

    // 1. Borrow `amount` of borrow_token from the PoolManager into the contract (free).
    targets.push(V4_POOL_MANAGER);
    payloads.push(SwapEncoder::encode_v4_take(borrow_token, contract_address, amount));
    values.push(U256::ZERO);

    // 2. Inner arb swaps (already encoded by build_multihop_steps).
    targets.extend(inner_targets);
    payloads.extend(inner_payloads);
    values.extend(inner_values);

    // 3-5. Repay: sync → transfer → settle.
    targets.push(V4_POOL_MANAGER);
    payloads.push(SwapEncoder::encode_v4_sync(borrow_token));
    values.push(U256::ZERO);

    targets.push(borrow_token);
    payloads.push(SwapEncoder::encode_erc20_transfer(V4_POOL_MANAGER, amount));
    values.push(U256::ZERO);

    targets.push(V4_POOL_MANAGER);
    payloads.push(SwapEncoder::encode_v4_settle());
    values.push(U256::ZERO);

    let payloads_raw: Vec<Vec<u8>> = payloads.iter().map(|b| b.to_vec()).collect();
    let packed = crate::executor::flashloan_router::FlashLoanRouter::build_v2_accounted_packed_userdata(
        token_path,
        borrow_token,
        &targets,
        &payloads_raw,
        &values,
    )?;
    Ok(Bytes::from(packed))
}

/// Encode callV4Unlock(bytes data) for self-call during flash loan V4 execution.
/// This wraps packed swap calls inside V4 PoolManager.unlock() context.
pub fn encode_call_v4_unlock(packed_calls: Bytes) -> Bytes {
    use alloy::sol;
    use alloy::sol_types::SolCall;
    sol! {
        function callV4Unlock(bytes calldata data) external;
    }
    let call = callV4UnlockCall { data: packed_calls };
    Bytes::from(call.abi_encode())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::pool::{FluidDexPool, UniswapV2Pool, UniswapV3Pool, UniswapV4Pool};

    #[test]
    fn v4_freeflash_packed_data_uses_the_a2_accounting_header() {
        let borrow_token = address!("0000000000000000000000000000000000000021");
        let other_token = address!("0000000000000000000000000000000000000022");
        let target = address!("0000000000000000000000000000000000000023");
        let executor = address!("0000000000000000000000000000000000000024");
        let packed = build_v4_freeflash_packed(
            borrow_token,
            U256::from(100u64),
            vec![target],
            vec![Bytes::from(vec![0xde, 0xad])],
            vec![U256::ZERO],
            executor,
            &[borrow_token, other_token, borrow_token],
        )
        .expect("valid V4 free-flash route");

        assert_eq!(packed[0], 0xA2);
        assert_eq!(packed[1], 2);
        assert_eq!(&packed[2..22], borrow_token.as_slice());
        assert_eq!(&packed[22..42], other_token.as_slice());
        assert_eq!(packed[42], 5, "take + swap + sync + repay + settle calls");
    }

    fn v3_pool(address: Address, token0: Address, token1: Address) -> Pool {
        Pool {
            address,
            token0,
            token1,
            variant: PoolVariant::UniswapV3(UniswapV3Pool {
                sqrt_price_x96: U256::from(1u64) << 96,
                liquidity: 1_000_000,
                tick: 0,
                fee: 3_000,
                factory: Some(address!("1F98431c8aD98523631AE4a59f267346ea31F984")),
                real_reserve0: None,
                real_reserve1: None,
                ticks: Vec::new(),
            }),
            last_updated_block: 1,
        }
    }

    #[test]
    fn non_v4_plan_builder_rejects_a_v4_route_before_encoding() {
        let token_in = address!("0000000000000000000000000000000000000021");
        let token_out = address!("0000000000000000000000000000000000000022");
        let v4 = Pool {
            address: address!("0000000000000000000000000000000000000023"),
            token0: token_in,
            token1: token_out,
            variant: PoolVariant::UniswapV4(UniswapV4Pool {
                pool_id: [0x42; 32],
                sqrt_price_x96: U256::from(1u64) << 96,
                liquidity: 1_000_000,
                tick: 0,
                fee: 3_000,
                hook_address: None,
                tick_spacing: 60,
            }),
            last_updated_block: 1,
        };

        let plan = build_non_v4_multihop_steps(
            &[&v4],
            &[token_in, token_out],
            &[90_000],
            U256::from(100_000u64),
            address!("0000000000000000000000000000000000000024"),
        );

        assert!(plan.is_none(), "a V4 route must not produce a generic plan");
    }

    #[test]
    fn unknown_v3_factory_is_not_executable() {
        let token_in = address!("0000000000000000000000000000000000000001");
        let token_out = address!("0000000000000000000000000000000000000002");
        let mut pool = v3_pool(
            address!("0000000000000000000000000000000000000003"),
            token_in,
            token_out,
        );
        if let PoolVariant::UniswapV3(v3) = &mut pool.variant {
            v3.factory = Some(address!("0000000000000000000000000000000000000009"));
        }

        let (targets, payloads, values) = build_multihop_steps(
            &[&pool],
            &[token_in, token_out],
            &[90_000],
            U256::from(100_000u64),
            address!("0000000000000000000000000000000000000004"),
        );

        assert!(targets.is_empty());
        assert!(payloads.is_empty());
        assert!(values.is_empty());
    }

    #[test]
    fn v3_multihop_encodes_exact_input_with_executor_callback() {
        let token_in = address!("0000000000000000000000000000000000000001");
        let token_out = address!("0000000000000000000000000000000000000002");
        let pool = v3_pool(
            address!("0000000000000000000000000000000000000003"),
            token_in,
            token_out,
        );
        let executor = address!("0000000000000000000000000000000000000004");
        let input = 100_000u128;

        let (targets, payloads, values) = build_multihop_steps(
            &[&pool],
            &[token_in, token_out],
            &[90_000],
            U256::from(input),
            executor,
        );

        assert_eq!(targets, vec![pool.address]);
        assert_eq!(values, vec![U256::ZERO]);
        assert_eq!(payloads.len(), 1);
        let calldata = &payloads[0];
        assert_eq!(&calldata[16..36], executor.as_slice());

        // swap(address,bool,int256,uint160,bytes): amountSpecified is arg 3.
        let amount_word = &calldata[68..100];
        let mut expected = vec![0; 16];
        expected.extend_from_slice(&(input as i128).to_be_bytes());
        assert_eq!(amount_word, expected.as_slice());
        assert!(calldata.len() > 4 + 5 * 32 + 32);
    }

    #[test]
    fn intermediate_v3_hop_can_hand_off_to_v3_exact_input() {
        let token_a = address!("0000000000000000000000000000000000000021");
        let token_b = address!("0000000000000000000000000000000000000022");
        let token_c = address!("0000000000000000000000000000000000000023");
        let first = v3_pool(
            address!("0000000000000000000000000000000000000024"),
            token_a,
            token_b,
        );
        let second = v3_pool(
            address!("0000000000000000000000000000000000000025"),
            token_b,
            token_c,
        );

        let (targets, payloads, values) = build_multihop_steps(
            &[&first, &second],
            &[token_a, token_b, token_c],
            &[90_000, 80_000],
            U256::from(100_000u64),
            address!("0000000000000000000000000000000000000026"),
        );

        assert_eq!(targets, vec![first.address, second.address]);
        assert_eq!(payloads.len(), targets.len());
        assert_eq!(values, vec![U256::ZERO; targets.len()]);
        let expected_exact_input = U256::from(90_000u64);
        assert_eq!(
            &payloads[1][68..100],
            expected_exact_input.to_be_bytes::<32>().as_slice()
        );
    }

    #[test]
    fn intermediate_v3_hop_can_hand_off_to_direct_v2_pair() {
        let token_a = address!("0000000000000000000000000000000000000031");
        let token_b = address!("0000000000000000000000000000000000000032");
        let token_c = address!("0000000000000000000000000000000000000033");
        let first = v3_pool(
            address!("0000000000000000000000000000000000000034"),
            token_a,
            token_b,
        );
        let second = Pool {
            address: address!("0000000000000000000000000000000000000035"),
            token0: token_b,
            token1: token_c,
            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: 10_000_000,
                reserve1: 10_000_000,
                fee: 0,
            }),
            last_updated_block: 1,
        };
        let executor = address!("0000000000000000000000000000000000000036");

        let (targets, payloads, values) = build_multihop_steps_with_amounts(
            &[&first, &second],
            &[token_a, token_b, token_c],
            &[100_000, 90_000],
            &[95_000, 85_000],
            U256::from(100_000u64),
            executor,
        );

        assert_eq!(targets, vec![first.address, second.address]);
        assert_eq!(values, vec![U256::ZERO; targets.len()]);
        assert_eq!(payloads.len(), targets.len());
        assert_eq!(
            &payloads[0][16..36],
            second.address.as_slice(),
            "V3 output must be sent directly to the next V2 pair"
        );
        let minimum_v2_output = U256::from(85_000u64).to_be_bytes::<32>();
        assert_eq!(&payloads[1][36..68], minimum_v2_output.as_slice());
    }

    #[test]
    fn v2_direct_hop_leaves_tokens_at_executor_before_a_v3_hop() {
        let token_a = address!("0000000000000000000000000000000000000011");
        let token_b = address!("0000000000000000000000000000000000000012");
        let token_c = address!("0000000000000000000000000000000000000013");
        let v2 = Pool {
            address: address!("0000000000000000000000000000000000000014"),
            token0: token_a,
            token1: token_b,
            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: 10_000_000,
                reserve1: 10_000_000,
                fee: 0,
            }),
            last_updated_block: 1,
        };
        let v3 = v3_pool(
            address!("0000000000000000000000000000000000000015"),
            token_b,
            token_c,
        );
        let executor = address!("0000000000000000000000000000000000000016");

        let (targets, payloads, values) = build_multihop_steps_with_amounts(
            &[&v2, &v3],
            &[token_a, token_b, token_c],
            &[100_000, 88_000],
            &[95_000, 88_000],
            U256::from(100_000u64),
            executor,
        );

        assert_eq!(targets, vec![token_a, v2.address, v3.address]);
        assert_eq!(values, vec![U256::ZERO; targets.len()]);
        // The pair's `to` argument returns output to the executor before V3.
        assert_eq!(
            &payloads[1][4 + 2 * 32 + 12..4 + 3 * 32],
            executor.as_slice()
        );
        // V2 swap(uint,uint,address,bytes): amount1Out is the second word.
        // An intermediate pair must provide the full quoted amount consumed by V3.
        let expected_intermediate_out = U256::from(100_000u64).to_be_bytes::<32>();
        assert_eq!(&payloads[1][36..68], expected_intermediate_out.as_slice());
        let amount_word = &payloads[2][68..100];
        assert_eq!(amount_word[0], 0);
    }

    #[test]
    fn final_v2_hop_keeps_the_minimum_output_floor() {
        let token_a = address!("0000000000000000000000000000000000000021");
        let token_b = address!("0000000000000000000000000000000000000022");
        let v2 = Pool {
            address: address!("0000000000000000000000000000000000000023"),
            token0: token_a,
            token1: token_b,
            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: 10_000_000,
                reserve1: 10_000_000,
                fee: 0,
            }),
            last_updated_block: 1,
        };
        let executor = address!("0000000000000000000000000000000000000024");

        let (targets, payloads, _) = build_multihop_steps_with_amounts(
            &[&v2],
            &[token_a, token_b],
            &[100_000],
            &[95_000],
            U256::from(100_000u64),
            executor,
        );

        assert_eq!(targets, vec![token_a, v2.address]);
        let minimum_final_out = U256::from(95_000u64).to_be_bytes::<32>();
        assert_eq!(&payloads[1][36..68], minimum_final_out.as_slice());
    }

    #[test]
    fn intermediate_fluid_hop_delivers_the_full_quote_to_the_next_pool() {
        let token_a = address!("0000000000000000000000000000000000000041");
        let token_b = address!("0000000000000000000000000000000000000042");
        let token_c = address!("0000000000000000000000000000000000000043");
        let fluid = Pool {
            address: address!("0000000000000000000000000000000000000044"),
            token0: token_a,
            token1: token_b,
            variant: PoolVariant::FluidDex(FluidDexPool {
                reserve0: 10_000_000,
                reserve1: 10_000_000,
                fee: 30,
            }),
            last_updated_block: 1,
        };
        let next = Pool {
            address: address!("0000000000000000000000000000000000000045"),
            token0: token_b,
            token1: token_c,
            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: 10_000_000,
                reserve1: 10_000_000,
                fee: 0,
            }),
            last_updated_block: 1,
        };

        let (targets, payloads, values) = build_multihop_steps_with_amounts(
            &[&fluid, &next],
            &[token_a, token_b, token_c],
            &[100_000, 90_000],
            &[95_000, 85_000],
            U256::from(100_000u64),
            address!("0000000000000000000000000000000000000046"),
        );

        assert_eq!(targets, vec![token_a, fluid.address, next.address]);
        assert_eq!(values, vec![U256::ZERO; targets.len()]);
        assert_eq!(payloads.len(), targets.len());

        // Fluid's intermediate swap must provide the amount the next hop spends,
        // and it can send that output directly to the prefunded V2 pair.
        let expected_intermediate_out = U256::from(100_000u64).to_be_bytes::<32>();
        assert_eq!(&payloads[1][36..68], expected_intermediate_out.as_slice());
        assert_eq!(&payloads[1][80..100], next.address.as_slice());

        // The final hop still uses its protected minimum output.
        let minimum_final_out = U256::from(85_000u64).to_be_bytes::<32>();
        assert_eq!(&payloads[2][36..68], minimum_final_out.as_slice());
    }
}
