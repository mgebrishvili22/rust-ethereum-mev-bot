use std::{env, fs, collections::HashMap};
use serde::Deserialize;
use alloy::primitives::Address;

// Import Pool and PoolVariant from main crate
use rust_ethereum_mev_bot::state::pool::{Pool, PoolVariant};

#[derive(Deserialize)]
struct LegacyCache {
    pools: HashMap<String, LegacyPool>,
}

#[derive(Deserialize)]
struct LegacyPool {
    address: Address,
    token0: Address,
    token1: Address,
    variant: PoolVariant,
}

fn main() {
    let input = env::var("LEGACY_CACHE_PATH")
        .unwrap_or_else(|_| "data/pools_cache.json".to_string());
    let output = env::var("OUTPUT_CACHE_PATH")
        .unwrap_or_else(|_| "data/pools_cache_v2.json".to_string());

    println!("Reading legacy cache from: {}", input);
    let raw = fs::read_to_string(&input).expect("Legacy cache not found");
    
    // Try v2 format first (array)
    if let Ok(v2_pools) = serde_json::from_str::<Vec<Pool>>(&raw) {
        println!("Already v2 format ({} pools)", v2_pools.len());
        return;
    }

    // Parse as legacy format (HashMap wrapper)
    let legacy: LegacyCache = serde_json::from_str(&raw)
        .expect("Failed to parse legacy cache format");

    // Convert to v2 format (array of Pool)
    let v2_pools: Vec<Pool> = legacy.pools
        .into_values()
        .map(|lp| Pool {
            address: lp.address,
            token0: lp.token0,
            token1: lp.token1,
            variant: lp.variant,
            last_updated_block: 0,
        })
        .collect();

    // Write v2 cache
    if let Some(parent) = std::path::Path::new(&output).parent() {
        let _ = fs::create_dir_all(parent);
    }

    let json = serde_json::to_string(&v2_pools).expect("Serialize failed");
    fs::write(&output, json).expect("Write failed");

    println!(" Converted {} pools -> {}", v2_pools.len(), output);
}
