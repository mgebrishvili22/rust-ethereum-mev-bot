use alloy::primitives::Address;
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
    contract IUniswapV2Pair {
        function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct UniswapV2PriceReader {
    cache: Arc<RwLock<HashMap<Address, (u128, u128, u32, u64)>>>, // (r0, r1, ts, block_number)
}

#[allow(dead_code)]
impl UniswapV2PriceReader {
    pub fn new() -> Self {
        Self {
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn get_reserves(
        &self,
        provider: &RootProvider,
        pair_address: Address,
        current_block: u64,
    ) -> Result<(u128, u128, u32)> {
        // Check cache first
        {
            let cache = self.cache.read().await;
            if let Some((r0, r1, ts, block)) = cache.get(&pair_address) {
                if *block >= current_block {
                    return Ok((*r0, *r1, *ts));
                }
            }
        }

        // Fetch from chain
        let call = IUniswapV2Pair::getReservesCall {};
        let call_data = call.abi_encode();
        
        let tx = TransactionRequest::default()
            .to(pair_address)
            .input(call_data.into());

        let result = provider.call(tx).await?;
        
        // Parse reserves (reserve0: u112, reserve1: u112, timestamp: u32)
        // Result is 32 bytes * 3 = 96 bytes
        if result.len() < 96 {
            return Err(anyhow::anyhow!("Invalid reserves response length"));
        }

        let reserve0 = u128::from_be_bytes(result[16..32].try_into()?);
        let reserve1 = u128::from_be_bytes(result[48..64].try_into()?);
        let timestamp = u32::from_be_bytes(result[92..96].try_into()?);

        // Update cache
        {
            let mut cache = self.cache.write().await;
            cache.insert(pair_address, (reserve0, reserve1, timestamp, current_block));
        }

        Ok((reserve0, reserve1, timestamp))
    }
}
