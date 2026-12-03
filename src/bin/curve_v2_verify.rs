//! Verify the Curve V2 (CryptoSwap) math against on-chain get_dy.
//!
//! Fetches TriCrypto2 (USDT/WBTC/WETH) live params, computes get_dy with our
//! `compute_curve_v2_get_dy`, and compares to the pool's own get_dy. If they
//! match within a tiny tolerance, the math is verified.
//!
//! Run: cargo run --release --bin curve_v2_verify

use std::sync::Arc;
use alloy::primitives::{address, Address, U256};
use alloy::providers::ProviderBuilder;
use alloy::sol;
use rust_ethereum_mev_bot::pricing::curve_v2::compute_curve_v2_get_dy;

sol! {
    #[sol(rpc)]
    interface ITri {
        function A() external view returns (uint256);
        function gamma() external view returns (uint256);
        function mid_fee() external view returns (uint256);
        function out_fee() external view returns (uint256);
        function fee_gamma() external view returns (uint256);
        function balances(uint256 i) external view returns (uint256);
        function price_scale(uint256 i) external view returns (uint256);
        function get_dy(uint256 i, uint256 j, uint256 dx) external view returns (uint256);
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let rpc = std::env::var("NETHERMIND_HTTP").unwrap_or_else(|_| "https://your-rpc-endpoint.example".into());
    let provider = Arc::new(ProviderBuilder::new().connect_http(rpc.parse()?));
    let pool: Address = address!("D51a44d3FaE010294C616388b506AcdA1bfAAE46"); // TriCrypto2
    let c = ITri::new(pool, provider.clone());

    let a = c.A().call().await?;
    let gamma = c.gamma().call().await?;
    let mid_fee = c.mid_fee().call().await?;
    let out_fee = c.out_fee().call().await?;
    let fee_gamma = c.fee_gamma().call().await?;
    let b0 = c.balances(U256::from(0)).call().await?;
    let b1 = c.balances(U256::from(1)).call().await?;
    let b2 = c.balances(U256::from(2)).call().await?;
    let ps0 = c.price_scale(U256::from(0)).call().await?; // WBTC price in USDT (1e18)
    let ps1 = c.price_scale(U256::from(1)).call().await?; // WETH price in USDT (1e18)

    println!("TriCrypto2: A={} gamma={} mid_fee={}", a, gamma, mid_fee);
    println!("balances: USDT={} WBTC={} WETH={}", b0, b1, b2);
    println!("price_scale: WBTC={} WETH={}", ps0, ps1);

    let balances = [b0.to::<u128>(), b1.to::<u128>(), b2.to::<u128>()];
    // precisions = 10^(18-decimals): USDT 6 -> 1e12, WBTC 8 -> 1e10, WETH 18 -> 1
    let precisions = [
        U256::from(1_000_000_000_000u128),
        U256::from(10_000_000_000u128),
        U256::from(1u128),
    ];
    let price_scale = [ps0, ps1];

    // Test a few swaps: (i, j, dx)
    let tests: [(usize, usize, U256); 4] = [
        (0, 2, U256::from(1_000_000_000u128)),         // 1,000 USDT -> WETH
        (2, 0, U256::from(1_000_000_000_000_000_000u128)), // 1 WETH -> USDT
        (0, 1, U256::from(10_000_000_000u128)),        // 10,000 USDT -> WBTC
        (1, 2, U256::from(100_000_000u128)),           // 1 WBTC -> WETH
    ];

    let mut all_ok = true;
    for (i, j, dx) in tests {
        let onchain = c.get_dy(U256::from(i), U256::from(j), dx).call().await?;
        let ours = compute_curve_v2_get_dy(&balances, &precisions, &price_scale, a, gamma, mid_fee.to::<u64>(), out_fee.to::<u64>(), fee_gamma, i, j, dx);
        match ours {
            Some(o) => {
                let diff = if o > onchain { o - onchain } else { onchain - o };
                let bps = if onchain > U256::ZERO { (diff * U256::from(10_000)) / onchain } else { U256::from(99999) };
                let tag = if bps <= U256::from(5) { "OK ✅" } else { "MISMATCH ❌" };
                if bps > U256::from(5) { all_ok = false; }
                println!("swap {}->{} dx={}: onchain={} ours={} diff={}bps {}", i, j, dx, onchain, o, bps, tag);
            }
            None => { all_ok = false; println!("swap {}->{} dx={}: ours=None (FAILED), onchain={}", i, j, dx, onchain); }
        }
    }
    println!("\n{}", if all_ok { "✅ Curve V2 math VERIFIED (all within 5bps of on-chain get_dy)" } else { "❌ Curve V2 math has discrepancies — needs fixing" });
    Ok(())
}
