use alloy::primitives::{Address, U256, Bytes};
use alloy::providers::RootProvider;
use alloy::transports::http::{Client, Http};
use alloy::sol;
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

// 1inch V5 Aggregation Router Interface
sol! {
    #[sol(rpc)]
    contract IAggregationRouterV5 {
        function swap(
            address executor,
            bytes calldata desc,
            bytes calldata permit,
            bytes calldata data
        ) external payable returns (uint256 returnAmount, uint256 spentAmount);
        
        function unoswap(
            address srcToken,
            uint256 amount,
            uint256 minReturn,
            bytes32[] calldata pools
        ) external payable returns (uint256 returnAmount);
        
        function uniswapV3Swap(
            uint256 amount,
            uint256 minReturn,
            uint256[] calldata pools
        ) external payable returns (uint256 returnAmount);
    }
}

// 1inch V5 Router (Ethereum mainnet)
#[allow(dead_code)]
pub const ONEINCH_V5_ROUTER: Address = alloy::primitives::address!("1111111254EEB25477B68fb85Ed929f73A960582");

/// 1inch API Quote Response
#[derive(Debug, Deserialize, Serialize)]
#[allow(dead_code)]
pub struct OneInchQuote {
    #[serde(rename = "toTokenAmount")]
    pub to_token_amount: String,
    #[serde(rename = "fromTokenAmount")]
    pub from_token_amount: String,
    pub protocols: Vec<Vec<Vec<Protocol>>>,
    #[serde(rename = "estimatedGas")]
    pub estimated_gas: u64,
}

#[derive(Debug, Deserialize, Serialize)]
#[allow(dead_code)]
pub struct Protocol {
    pub name: String,
    pub part: f64,
    #[serde(rename = "fromTokenAddress")]
    pub from_token_address: String,
    #[serde(rename = "toTokenAddress")]
    pub to_token_address: String,
}

/// 1inch API Swap Response
#[derive(Debug, Deserialize, Serialize)]
#[allow(dead_code)]
pub struct OneInchSwap {
    pub tx: SwapTransaction,
}

#[derive(Debug, Deserialize, Serialize)]
#[allow(dead_code)]
pub struct SwapTransaction {
    pub from: String,
    pub to: String,
    pub data: String,
    pub value: String,
    pub gas: u64,
    #[serde(rename = "gasPrice")]
    pub gas_price: String,
}

#[allow(dead_code)]
pub struct OneInchReader {
    provider: Arc<RootProvider>,
    api_key: Option<String>,
    http_client: reqwest::Client,
}

#[allow(dead_code)]
impl OneInchReader {
    pub fn new(provider: Arc<RootProvider>, api_key: Option<String>) -> Self {
        Self {
            provider,
            api_key,
            http_client: reqwest::Client::new(),
        }
    }

    /// Get quote from 1inch API
    /// https://api.1inch.dev/swap/v5.2/1/quote
    pub async fn get_quote(
        &self,
        from_token: Address,
        to_token: Address,
        amount: U256,
    ) -> Result<OneInchQuote> {
        let url = format!(
            "https://api.1inch.dev/swap/v5.2/1/quote?fromTokenAddress={}&toTokenAddress={}&amount={}",
            from_token,
            to_token,
            amount
        );

        let mut request = self.http_client.get(&url);
        
        // Add API key if available
        if let Some(ref key) = self.api_key {
            request = request.header("Authorization", format!("Bearer {}", key));
        }

        let response = request.send().await?;
        
        if !response.status().is_success() {
            return Err(anyhow!("1inch API error: {}", response.status()));
        }

        let quote: OneInchQuote = response.json().await?;
        Ok(quote)
    }

    /// Get swap data from 1inch API
    pub async fn get_swap(
        &self,
        from_token: Address,
        to_token: Address,
        amount: U256,
        from_address: Address,
        slippage: f64, // in percent (e.g., 1.0 for 1%)
    ) -> Result<OneInchSwap> {
        let url = format!(
            "https://api.1inch.dev/swap/v5.2/1/swap?fromTokenAddress={}&toTokenAddress={}&amount={}&fromAddress={}&slippage={}",
            from_token,
            to_token,
            amount,
            from_address,
            slippage
        );

        let mut request = self.http_client.get(&url);
        
        if let Some(ref key) = self.api_key {
            request = request.header("Authorization", format!("Bearer {}", key));
        }

        let response = request.send().await?;
        
        if !response.status().is_success() {
            return Err(anyhow!("1inch API error: {}", response.status()));
        }

        let swap: OneInchSwap = response.json().await?;
        Ok(swap)
    }

    /// Compare 1inch price with our internal pools
    /// Returns true if 1inch offers better price
    pub fn is_1inch_better(
        &self,
        our_output: u128,
        oneinch_output: u128,
        threshold_bps: u32, // minimum improvement in basis points
    ) -> bool {
        let improvement = ((oneinch_output as f64 - our_output as f64) / our_output as f64) * 10000.0;
        improvement >= threshold_bps as f64
    }

    /// Decode 1inch swap calldata to extract route info
    pub fn decode_swap_data(&self, data: &Bytes) -> Result<Vec<Address>> {
        // 1inch uses complex encoding - this is simplified
        // Real implementation would need to parse the specific executor contract
        
        if data.len() < 4 {
            return Err(anyhow!("Invalid swap data"));
        }

        // Extract function selector
        let selector = &data[0..4];
        
        // Different selectors for different swap types
        match selector {
            [0x12, 0xaa, 0x3c, 0xaf] => {
                // swap() selector
                Ok(vec![]) // Would need full decoding
            }
            [0x2e, 0x95, 0xb6, 0xc8] => {
                // unoswap() selector
                Ok(vec![]) // Would need full decoding
            }
            _ => Err(anyhow!("Unknown 1inch function selector")),
        }
    }

    /// Get best price across multiple aggregators (including 1inch)
    pub async fn get_best_aggregated_price(
        &self,
        from_token: Address,
        to_token: Address,
        amount: U256,
    ) -> Result<(u128, String)> {
        // Get 1inch quote
        let quote = self.get_quote(from_token, to_token, amount).await?;
        
        let output = quote.to_token_amount.parse::<u128>()
            .map_err(|_| anyhow!("Failed to parse output amount"))?;
        
        // Extract primary protocol used
        let protocol_name = quote.protocols
            .get(0)
            .and_then(|outer| outer.get(0))
            .and_then(|inner| inner.get(0))
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Unknown".to_string());
        
        Ok((output, protocol_name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_1inch_better() {
        let reader = OneInchReader {
            provider: Arc::new(
                alloy::providers::ProviderBuilder::new()
                    .disable_recommended_fillers()
                    .connect_http("http://localhost:8545".parse().unwrap())
            ),
            api_key: None,
            http_client: reqwest::Client::new(),
        };
        
        // 1inch gives 101, our pool gives 100 = 1% improvement = 100 bps
        assert!(reader.is_1inch_better(
            100_000_000_000_000_000, // our: 100
            101_000_000_000_000_000, // 1inch: 101
            50  // threshold: 0.5%
        ));
        
        // 1inch gives 100.2, our pool gives 100 = 0.2% improvement = 20 bps
        assert!(!reader.is_1inch_better(
            100_000_000_000_000_000, // our: 100
            100_200_000_000_000_000, // 1inch: 100.2
            50  // threshold: 0.5% (not met)
        ));
    }
}
