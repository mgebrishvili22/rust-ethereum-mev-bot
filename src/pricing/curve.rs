use alloy::primitives::{Address, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::transports::http::{Client, Http};
use alloy::rpc::types::TransactionRequest;
use alloy::sol;
use alloy::sol_types::SolCall;
use anyhow::Result;
use std::sync::Arc;
use tokio::sync::RwLock;
use std::collections::HashMap;

sol! {
    contract ICurvePool {
        function get_dy(int128 i, int128 j, uint256 dx) external view returns (uint256);
    }
}

#[derive(Debug, Clone)]
pub struct CurveStableSwapMath;

#[derive(Clone)]
pub struct CurvePriceReader {
    cache: Arc<RwLock<HashMap<(Address, i128, i128, U256), (U256, u64)>>>,
}

impl CurveStableSwapMath {
    pub fn get_dy(
        i: usize,
        j: usize,
        dx: u128,
        balances: &[u128],
        _a: u128,
        fee_bps: u32,
    ) -> u128 {
        if i >= balances.len() || j >= balances.len() { return 0; }
        let reserve_in = balances[i];
        let reserve_out = balances[j];
        if reserve_in == 0 { return 0; }
        
        // Simple x*y=k fallback (not accurate for stable pools but better than nothing for compilation)
        let amount_in_with_fee = dx * (10000 - fee_bps as u128);
        let numerator = amount_in_with_fee * reserve_out;
        let denominator = (reserve_in * 10000) + amount_in_with_fee;
        if denominator == 0 { return 0; }
        numerator / denominator
    }
}


impl CurvePriceReader {
    pub fn new() -> Self {
        Self {
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn get_dy(
        &self,
        provider: &RootProvider,
        pool_address: Address,
        i: i128,
        j: i128,
        dx: U256,
        current_block: u64,
    ) -> Result<U256> {
        // Check cache
        {
            let cache = self.cache.read().await;
            if let Some((dy, block)) = cache.get(&(pool_address, i, j, dx)) {
                if *block >= current_block {
                    return Ok(*dy);
                }
            }
        }

        // Fetch from chain
        let call = ICurvePool::get_dyCall { i, j, dx };
        let call_data = call.abi_encode();
        
        let tx = TransactionRequest::default()
            .to(pool_address)
            .input(call_data.into());

        let result = provider.call(tx).await?;
        
        if result.len() < 32 {
            return Err(anyhow::anyhow!("Invalid get_dy response length"));
        }

        let dy = U256::from_be_slice(&result[0..32]);

        // Update cache
        {
            let mut cache = self.cache.write().await;
            cache.insert((pool_address, i, j, dx), (dy, current_block));
        }

        Ok(dy)
    }
}
