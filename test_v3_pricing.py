#!/usr/bin/env python3
"""
Simple diagnostic: Calculate expected swap output for known V3 pool
"""

# Uniswap V3 WETH/USDC (0.05% fee)
# Real on-chain state (approximate from 2026-03-15):

WETH_18DECIMALS = 1 * 10**18  # 1 ETH
sqrtPriceX96 = 5602277097456146597754918589  # WETH/USDC price as sqrtPrice
liquidity = 7000000000000000  # Pool liquidity (rough estimate)

Q96 = 2**96

def simulate_v3_swap_zero_for_one(amount_in, sqrtPrice, liquidity):
    """Simulate V3 swap: token0 (WETH) for token1 (USDC)"""
    
    # Apply 0.05% fee (500 = 0.05%)
    fee_millionths = 500
    amount_after_fee = amount_in * (1_000_000 - fee_millionths) // 1_000_000
    
    # V3 math: new_sqrt = L * sqrt_price / (L + amount * sqrt_price / Q96)
    amount_times_sqrt = amount_after_fee * sqrtPrice
    amount_scaled = amount_times_sqrt // Q96
    denom = liquidity + amount_scaled
    
    numerator = liquidity * sqrtPrice
    new_sqrt = numerator // denom
    
    # amount_out = L * (sqrt_price - new_sqrt) / Q96
    diff = sqrtPrice - new_sqrt
    amount_out = (liquidity * diff) // Q96
    
    # Convert to USDC (6 decimals)
    # V3 price = (sqrtPrice / Q96)^2
    mid_price = (sqrtPrice / Q96) ** 2
    exec_price = amount_out / amount_in
    
    payback = (amount_out / amount_in) * 100
    
    print(f"=== V3 SWAP SIMULATION ===")
    print(f"Pool: WETH/USDC (0.05% fee)")
    print(f"Input: {amount_in / 10**18:.4f} WETH")
    print(f"Amount after fee: {amount_after_fee / 10**18:.6f} WETH")
    print(f"sqrt_price_before: {sqrtPrice}")
    print(f"sqrt_price_after: {new_sqrt}")
    print(f"")
    print(f"Amount out: {amount_out / 10**6:.2f} USDC")
    print(f"Mid price: {mid_price:.2f} USDC/WETH")
    print(f"Exec price: {exec_price:.2f}")
    print(f"Payback: {payback:.2f}%")
    print(f"")
    print(f"Expected: ~99.95% (fee only)")
    print(f"If result ~65%: V3 haircut bug confirmed")
    print(f"If result ~95%: Partial fix applied")
    
    return amount_out, payback

# Test with 1 ETH
output, payback = simulate_v3_swap_zero_for_one(WETH_18DECIMALS, sqrtPriceX96, liquidity)
