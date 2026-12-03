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
    contract IUniswapV3Pool {
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );
    }
}

#[derive(Debug, Clone)]
pub struct UniswapV3PriceReader {
    cache: Arc<RwLock<HashMap<Address, (U256, i32, u64)>>>, // (sqrtPriceX96, tick, block_number)
}

impl UniswapV3PriceReader {
    pub fn new() -> Self {
        Self {
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn get_slot0(
        &self,
        provider: &RootProvider,
        pool_address: Address,
        current_block: u64,
    ) -> Result<(U256, i32)> {
        // Check cache
        {
            let cache = self.cache.read().await;
            if let Some((price, tick, block)) = cache.get(&pool_address) {
                if *block >= current_block {
                    return Ok((*price, *tick));
                }
            }
        }

        // Fetch from chain
        let call = IUniswapV3Pool::slot0Call {};
        let call_data = call.abi_encode();
        
        let tx = TransactionRequest::default()
            .to(pool_address)
            .input(call_data.into());

        let result = provider.call(tx).await?;
        
        // Decode result manually or use alloy decoding if possible, but manual is safer with raw bytes sometimes
        // slot0 returns multiple values. 
        // sqrtPriceX96 is uint160 (first 32 bytes, padded)
        // tick is int24 (second 32 bytes, padded)
        
        if result.len() < 64 {
             return Err(anyhow::anyhow!("Invalid slot0 response length"));
        }

        let sqrt_price_x96 = U256::from_be_slice(&result[0..32]);
        // tick is int24 in ABI word #2 (32 bytes, sign-extended two's complement).
        // Decode from the last 3 bytes to avoid U256->i32 overflow on negative ticks.
        let tick = Self::decode_int24(&result[32..64])?;

        // Update cache
        {
            let mut cache = self.cache.write().await;
            cache.insert(pool_address, (sqrt_price_x96, tick, current_block));
        }

        Ok((sqrt_price_x96, tick))
    }

    #[allow(dead_code)]
    pub fn sqrt_price_to_human(&self, sqrt_price_x96: U256, decimals_token0: u8, decimals_token1: u8) -> f64 {
        let price_x96 = sqrt_price_x96.to::<u128>() as f64;
        let price = (price_x96 / 2f64.powi(96)).powi(2);
        
        let decimal_diff = decimals_token0 as i32 - decimals_token1 as i32;
        price / 10f64.powi(decimal_diff)
    }

    fn decode_int24(word: &[u8]) -> Result<i32> {
        if word.len() < 32 {
            return Err(anyhow::anyhow!("Invalid int24 word length"));
        }
        let b0 = word[29] as i32;
        let b1 = word[30] as i32;
        let b2 = word[31] as i32;
        let mut v = (b0 << 16) | (b1 << 8) | b2;
        if (v & 0x80_0000) != 0 {
            v |= !0xFF_FFFF;
        }
        Ok(v)
    }
}
