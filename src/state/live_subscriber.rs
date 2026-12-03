//! Live Pool Event Subscriber
//!
//! Real-time subscription to new pool creation events
//! Catches pools BEFORE competitors

use alloy::primitives::{address, Address, FixedBytes, B256, U256};
use alloy::providers::{Provider, RootProvider};
use alloy::rpc::types::Filter;
use alloy::transports::http::{Client, Http};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::state::pool::{Pool, PoolVariant, UniswapV2Pool, UniswapV3Pool};
use crate::state::State;

// Factory addresses
const UNISWAP_V2_FACTORY: Address = address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
const UNISWAP_V3_FACTORY: Address = address!("1F98431c8aD98523631AE4a59f267346ea31F984");
const UNISWAP_V4_POOL_MANAGER: Address = address!("000000000004444c5dc75cb358380d2e3de08a90");
const SUSHISWAP_FACTORY: Address = address!("C0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac");

// Event topics
const V2_PAIR_CREATED: B256 = FixedBytes([
    0x0d, 0x3e, 0x48, 0xca, 0x1a, 0xde, 0x68, 0xf1, 0xe7, 0xb5, 0x42, 0xc8, 0xe3, 0x79, 0x8b, 0xbf,
    0x8f, 0x2f, 0x08, 0x45, 0x4a, 0x8a, 0x35, 0x0d, 0x70, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
]);

const V3_POOL_CREATED: B256 = FixedBytes([
    0x78, 0x3c, 0xca, 0x1c, 0x0b, 0x7d, 0x90, 0x93, 0xbe, 0xda, 0x9c, 0x61, 0x44, 0x98, 0x30, 0xd8,
    0x30, 0x79, 0xc3, 0x0f, 0x66, 0xce, 0xf8, 0x02, 0x90, 0xad, 0x5b, 0x21, 0x04, 0x7f, 0x57, 0x2b,
]);

const V4_POOL_INITIALIZED: B256 = FixedBytes([
    0x98, 0x63, 0xbd, 0x19, 0x04, 0x0a, 0x5d, 0xef, 0x22, 0x50, 0x51, 0x24, 0x9c, 0x06, 0xb2, 0xb5,
    0x61, 0x17, 0x23, 0x1e, 0xe0, 0x82, 0x90, 0xf2, 0x24, 0x48, 0x2c, 0x01, 0x0f, 0x6d, 0x91, 0xa5,
]);

/// New pool notification
#[derive(Debug, Clone)]
pub struct NewPoolEvent {
    pub pool_address: Address,
    pub token0: Address,
    pub token1: Address,
    pub dex: String,
    pub block_number: u64,
}

pub struct LivePoolSubscriber {
    state: Arc<State>,
    provider: Arc<RootProvider>,
}

impl LivePoolSubscriber {
    pub fn new(provider: Arc<RootProvider>, state: Arc<State>) -> Self {
        Self { state, provider }
    }

    /// Start monitoring for new pools - returns channel to receive events
    pub fn start_monitoring(&self) -> mpsc::UnboundedReceiver<NewPoolEvent> {
        let (tx, rx) = mpsc::unbounded_channel();

        let state = self.state.clone();
        let provider = self.provider.clone();

        tokio::spawn(async move {
            let mut last_block = provider.get_block_number().await.unwrap_or(0);

            loop {
                tokio::time::sleep(tokio::time::Duration::from_secs(12)).await;

                let current_block = match provider.get_block_number().await {
                    Ok(b) => b,
                    Err(_) => continue,
                };

                if current_block <= last_block {
                    continue;
                }

                // Check for V2 PairCreated events
                let v2_filter = Filter::new()
                    .address(vec![UNISWAP_V2_FACTORY, SUSHISWAP_FACTORY])
                    .from_block(last_block + 1)
                    .to_block(current_block)
                    .event_signature(V2_PAIR_CREATED);

                if let Ok(logs) = provider.get_logs(&v2_filter).await {
                    for log in logs {
                        if log.topics().len() >= 3 {
                            let token0 = Address::from_slice(&log.topics()[1].as_slice()[12..]);
                            let token1 = Address::from_slice(&log.topics()[2].as_slice()[12..]);

                            if log.data().data.len() >= 32 {
                                let pair_addr = Address::from_slice(&log.data().data[12..32]);

                                let dex = if log.address() == UNISWAP_V2_FACTORY {
                                    "UniswapV2"
                                } else {
                                    "Sushiswap"
                                };

                                let event = NewPoolEvent {
                                    pool_address: pair_addr,
                                    token0,
                                    token1,
                                    dex: dex.to_string(),
                                    block_number: log.block_number.unwrap_or(0),
                                };

                                info!(
                                    " NEW POOL: {} on {} (block {})",
                                    pair_addr, dex, event.block_number
                                );
                                let _ = tx.send(event);
                            }
                        }
                    }
                }

                // Check for V3 PoolCreated events
                let v3_filter = Filter::new()
                    .address(UNISWAP_V3_FACTORY)
                    .from_block(last_block + 1)
                    .to_block(current_block)
                    .event_signature(V3_POOL_CREATED);

                if let Ok(logs) = provider.get_logs(&v3_filter).await {
                    for log in logs {
                        if log.topics().len() >= 4 && log.data().data.len() >= 64 {
                            let token0 = Address::from_slice(&log.topics()[1].as_slice()[12..]);
                            let token1 = Address::from_slice(&log.topics()[2].as_slice()[12..]);
                            let pool_addr = Address::from_slice(&log.data().data[44..64]);

                            let event = NewPoolEvent {
                                pool_address: pool_addr,
                                token0,
                                token1,
                                dex: "UniswapV3".to_string(),
                                block_number: log.block_number.unwrap_or(0),
                            };

                            info!(" NEW V3 POOL: {} (block {})", pool_addr, event.block_number);
                            let _ = tx.send(event);
                        }
                    }
                }

                // Check for V4 InitializePool events
                let v4_filter = Filter::new()
                    .address(UNISWAP_V4_POOL_MANAGER)
                    .from_block(last_block + 1)
                    .to_block(current_block)
                    .event_signature(V4_POOL_INITIALIZED);

                if let Ok(logs) = provider.get_logs(&v4_filter).await {
                    for log in logs {
                        if log.topics().len() >= 2 {
                            let pool_id = log.topics()[1];
                            let event = NewPoolEvent {
                                pool_address: UNISWAP_V4_POOL_MANAGER,
                                token0: Address::ZERO, // Token derivation required from pool_id
                                token1: Address::ZERO,
                                dex: "UniswapV4".to_string(),
                                block_number: log.block_number.unwrap_or(0),
                            };

                            info!(" NEW V4 POOL DETECTED: pool_id={:?} (block {})", pool_id, event.block_number);
                            let _ = tx.send(event);
                        }
                    }
                }

                last_block = current_block;
            }
        });

        rx
    }
}
