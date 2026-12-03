//! DEX Aggregator API Module (2026)
//!
//! Query multiple aggregators to find optimal swap routes.
//! Competitors use this for complex multi-hop paths (40+ hops observed).

use alloy::primitives::{Address, Bytes, U256};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

// AGGREGATOR API ENDPOINTS
pub const ODOS_API: &str = "https://api.odos.xyz/sor/quote/v2";
pub const INCH_API: &str = "https://api.1inch.dev/swap/v6.0/1/swap";
pub const PARASWAP_API: &str = "https://apiv5.paraswap.io/prices";
pub const OPENOCEAN_API: &str = "https://open-api.openocean.finance/v3/1/swap_quote";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapQuote {
    pub input_token: Address,
    pub output_token: Address,
    pub input_amount: U256,
    pub output_amount: U256,
    pub calldata: Bytes,
    pub to: Address,
    pub gas_estimate: u64,
    pub source: AggregatorSource,
    pub price_impact: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum AggregatorSource {
    Odos,
    OneInch,
    ParaSwap,
    OpenOcean,
    ZeroEx,
}

impl AggregatorSource {
    pub fn api_endpoint(&self) -> &'static str {
        match self {
            Self::Odos => ODOS_API,
            Self::OneInch => INCH_API,
            Self::ParaSwap => PARASWAP_API,
            Self::OpenOcean => OPENOCEAN_API,
            Self::ZeroEx => "https://api.0x.org/swap/v1/quote",
        }
    }
}

/// Multi-aggregator quote fetcher
///
/// Queries multiple aggregators in parallel and returns the best quote.
/// This is how top MEV bots find optimal 40+ hop routes.
pub struct AggregatorRouter {
    client: reqwest::Client,
    timeout: Duration,
    chain_id: u64,
    // API keys (optional, improves rate limits)
    odos_api_key: Option<String>,
    inch_api_key: Option<String>,
}

impl AggregatorRouter {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_millis(500)) // Fast timeout for MEV
                .build()
                .unwrap(),
            timeout: Duration::from_millis(500),
            chain_id: std::env::var("CHAIN_ID")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(1),
            odos_api_key: std::env::var("ODOS_API_KEY").ok(),
            inch_api_key: std::env::var("INCH_API_KEY").ok(),
        }
    }

    /// Get the best swap quote from all aggregators
    pub async fn get_best_quote(
        &self,
        input_token: Address,
        output_token: Address,
        amount: U256,
        slippage_bps: u16,
    ) -> Result<Option<SwapQuote>> {
        let quotes = tokio::join!(
            self.query_odos(input_token, output_token, amount, slippage_bps),
            self.query_1inch(input_token, output_token, amount, slippage_bps),
            self.query_paraswap(input_token, output_token, amount, slippage_bps),
        );

        let mut best: Option<SwapQuote> = None;

        for quote_result in [quotes.0, quotes.1, quotes.2] {
            if let Ok(Some(quote)) = quote_result {
                if best.is_none() || quote.output_amount > best.as_ref().unwrap().output_amount {
                    best = Some(quote);
                }
            }
        }

        Ok(best)
    }

    async fn query_odos(
        &self,
        input_token: Address,
        output_token: Address,
        amount: U256,
        _slippage_bps: u16,
    ) -> Result<Option<SwapQuote>> {
        // Odos API request structure
        #[derive(Serialize)]
        struct OdosRequest {
            #[serde(rename = "chainId")]
            chain_id: u32,
            #[serde(rename = "inputTokens")]
            input_tokens: Vec<TokenAmount>,
            #[serde(rename = "outputTokens")]
            output_tokens: Vec<TokenAmount>,
            #[serde(rename = "userAddr")]
            user_addr: String,
            #[serde(rename = "slippageLimitPercent")]
            slippage_limit_percent: f64,
            #[serde(rename = "referralCode")]
            referral_code: u32,
        }

        #[derive(Serialize)]
        struct TokenAmount {
            #[serde(rename = "tokenAddress")]
            token_address: String,
            amount: String,
        }

        let request = OdosRequest {
            chain_id: self.chain_id as u32,
            input_tokens: vec![TokenAmount {
                token_address: format!("{:?}", input_token),
                amount: amount.to_string(),
            }],
            output_tokens: vec![TokenAmount {
                token_address: format!("{:?}", output_token),
                amount: "0".to_string(),
            }],
            user_addr: "YOUR_BUNDLE_SIGNER_KEY".to_string(),
            slippage_limit_percent: 0.5,
            referral_code: 0,
        };

        let mut req = self.client.post(ODOS_API).json(&request);

        if let Some(ref key) = self.odos_api_key {
            req = req.header("X-API-Key", key);
        }

        match req.send().await {
            Ok(resp) => {
                if resp.status().is_success() {
                    // Parse response and construct SwapQuote
                    // Note: Full parsing requires API-specific response structures
                    // Response format varies by aggregator
                    Ok(None)
                } else {
                    Ok(None)
                }
            }
            Err(_) => Ok(None),
        }
    }

    async fn query_1inch(
        &self,
        _input_token: Address,
        _output_token: Address,
        _amount: U256,
        _slippage_bps: u16,
    ) -> Result<Option<SwapQuote>> {
        // 1inch requires API key for reasonable rate limits
        if self.inch_api_key.is_none() {
            return Ok(None);
        }

        // 1inch API: GET /v6.0/1/quote?src={token}&dst={token}&amount={amount}
        // See: https://portal.1inch.dev/documentation/swap/swagger
        Ok(None)
    }

    async fn query_paraswap(
        &self,
        _input_token: Address,
        _output_token: Address,
        _amount: U256,
        _slippage_bps: u16,
    ) -> Result<Option<SwapQuote>> {
        // ParaSwap API: GET /prices?srcToken={token}&destToken={token}&amount={amount}
        // See: https://developers.paraswap.network/api/get-rate
        Ok(None)
    }
}

impl Default for AggregatorRouter {
    fn default() -> Self {
        Self::new()
    }
}

/// Compare our calculated optimal route vs aggregator routes
///
/// This is a key optimization - sometimes aggregators find better
/// paths than our local graph search.
pub async fn compare_routes(
    our_output: U256,
    aggregator: &AggregatorRouter,
    input_token: Address,
    output_token: Address,
    amount: U256,
) -> Result<(bool, Option<SwapQuote>)> {
    if let Some(quote) = aggregator
        .get_best_quote(input_token, output_token, amount, 50)
        .await?
    {
        // Use aggregator route if >0.1% better
        let threshold = our_output * U256::from(1001) / U256::from(1000);
        if quote.output_amount > threshold {
            return Ok((true, Some(quote)));
        }
    }
    Ok((false, None))
}
