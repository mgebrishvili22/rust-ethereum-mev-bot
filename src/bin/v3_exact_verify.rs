//! Fork-verify the exact V3 swap math (pricing::v3_exact) against on-chain QuoterV2.
//! Fetches a live pool's slot0/liquidity/fee/tickSpacing + initialized ticks (tickBitmap +
//! ticks()), runs swap_exact_input, and compares amountOut to QuoterV2.quoteExactInputSingle.
//! Usage: cargo run --release --bin v3_exact_verify [poolAddr]

use std::sync::Arc;
use alloy::primitives::{Address, U256, address};
use alloy::network::Ethereum;
use alloy::providers::{Provider, ProviderBuilder, RootProvider};
use anyhow::{anyhow, Result};

use rust_ethereum_mev_bot::pricing::v3_exact::{swap_exact_input, TickData};

const QUOTER_V2: Address = address!("61fFE014bA17989E743c5F6cB21bF9697530B21e");

async fn call(p: &RootProvider<Ethereum>, to: Address, data: String) -> Option<String> {
    let c = serde_json::json!({"to": format!("{:#x}", to), "data": data});
    p.client().request("eth_call", (c, "latest")).await.ok()
}
fn word(s: &str, i: usize) -> U256 {
    let h = s.trim_start_matches("0x"); let st = i*64;
    if h.len() < st+64 { return U256::ZERO; }
    U256::from_str_radix(&h[st..st+64], 16).unwrap_or(U256::ZERO)
}
fn i24(x: U256) -> i32 { let v=(x & U256::from(0xFFFFFFu64)).to::<u64>() as i64; (if v>=0x800000 {v-0x1000000} else {v}) as i32 }
fn i128_from(x: U256) -> i128 {
    // low 128 bits, two's complement
    let mask: U256 = (U256::from(1u8) << 128usize) - U256::from(1u8);
    let low = x & mask;
    let u: u128 = low.to::<u128>();
    u as i128
}
fn addr_of(x: U256) -> Address {
    let b = x.to_be_bytes::<32>();
    Address::from_slice(&b[12..32])
}
fn hexsel(sel: &str, arg: i32) -> String {
    // encode a signed int arg as a 32-byte two's-complement word
    let w: U256 = if arg < 0 {
        U256::MAX - U256::from((-(arg as i64)) as u128) + U256::from(1u8)
    } else {
        U256::from(arg as u128)
    };
    format!("0x{}{:064x}", sel, w)
}

#[tokio::main]
async fn main() -> Result<()> {
    let http = std::env::var("NETHERMIND_HTTP").unwrap_or_else(|_| "https://your-rpc-endpoint.example".into());
    let p = Arc::new(
        ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_http(http.parse()?),
    );
    let pool: Address = std::env::args().nth(1).map(|s| s.parse().unwrap())
        .unwrap_or(address!("88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640")); // USDC/WETH 0.05%

    let slot0 = call(&p, pool, "0x3850c7bd".into()).await.ok_or_else(|| anyhow!("slot0"))?;
    let sqrt = word(&slot0, 0);
    let tick = i24(word(&slot0, 1));
    let liquidity: u128 = word(&call(&p, pool, "0x1a686502".into()).await.unwrap(), 0).to::<u128>();
    let fee: u32 = word(&call(&p, pool, "0xddca3f43".into()).await.unwrap(), 0).to::<u64>() as u32;
    let tick_spacing = i24(word(&call(&p, pool, "0xd0c93a7c".into()).await.unwrap(), 0)); // tickSpacing()
    let t0 = addr_of(word(&call(&p, pool, "0x0dfe1681".into()).await.unwrap(), 0));
    let t1 = addr_of(word(&call(&p, pool, "0xd21220a7".into()).await.unwrap(), 0));
    println!("pool {:#x} sqrt={} tick={} liq={} fee={} spacing={}", pool, sqrt, tick, liquidity, fee, tick_spacing);
    println!("token0={:#x} token1={:#x}", t0, t1);

    // fetch initialized ticks via tickBitmap around current word (+-12 words)
    let compressed = if tick < 0 && tick % tick_spacing != 0 { tick/tick_spacing - 1 } else { tick/tick_spacing };
    let cur_word = compressed >> 8;
    let mut ticks: Vec<TickData> = Vec::new();
    for w in (cur_word-12)..=(cur_word+12) {
        // tickBitmap(int16) selector 0x5339c296
        let bm = call(&p, pool, hexsel("5339c296", w)).await;
        let Some(bm) = bm else { continue };
        let bits = word(&bm, 0);
        if bits.is_zero() { continue; }
        for i in 0..256u32 {
            if (bits >> i) & U256::from(1u8) == U256::from(1u8) {
                let t = (((w as i64) * 256 + i as i64) as i32) * tick_spacing;
                // ticks(int24) selector 0xf30dba93 → liquidityGross(u128), liquidityNet(i128), ...
                if let Some(td) = call(&p, pool, hexsel("f30dba93", t)).await {
                    let net = i128_from(word(&td, 1));
                    ticks.push(TickData { tick: t, liquidity_net: net });
                }
            }
        }
    }
    ticks.sort_by_key(|t| t.tick);
    println!("fetched {} initialized ticks in window", ticks.len());

    // swap token0 -> token1 (zeroForOne), sizes that cross ticks
    let dec0: u32 = if t0 == address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48") {6} else {18};
    for mult in [1u128, 50, 1000, 50000] {
        let amount_in = U256::from(mult) * U256::from(10u128).pow(U256::from(dec0));
        let ours = swap_exact_input(sqrt, liquidity, tick, fee, tick_spacing, &ticks, amount_in, true)
            .map(|quote| quote.amount_out)
            .unwrap_or(U256::ZERO);
        // QuoterV2.quoteExactInputSingle((tokenIn,tokenOut,amountIn,fee,sqrtLimit))
        let params = format!("0xc6a5026a{}{}{}{}{}",
            format!("{:064x}", U256::from_be_slice(t0.as_slice())),
            format!("{:064x}", U256::from_be_slice(t1.as_slice())),
            format!("{:064x}", amount_in),
            format!("{:064x}", U256::from(fee)),
            format!("{:064x}", U256::ZERO));
        let q = call(&p, QUOTER_V2, params).await;
        let quoted = q.map(|s| word(&s, 0)).unwrap_or(U256::ZERO);
        let diff_bps = if quoted > U256::ZERO {
            let d = if ours > quoted { ours - quoted } else { quoted - ours };
            (d * U256::from(10000u64) / quoted).to::<u64>()
        } else { 99999 };
        println!("  in={} t0 | OURS={} | QUOTER={} | diff={} bps", mult, ours, quoted, diff_bps);
    }
    Ok(())
}
