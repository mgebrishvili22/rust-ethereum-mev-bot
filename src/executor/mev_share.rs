//! MEV-Share Integration (Flashbots)

use alloy::primitives::{Address, Bytes, B256, U256};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{debug, info};

const MEV_SHARE_URL: &str = "https://mev-share.flashbots.net";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MevShareEvent {
    pub hash: B256,
    pub logs: Option<Vec<EventLog>>,
    pub txs: Option<Vec<TxHint>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Bytes,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TxHint {
    pub to: Option<Address>,
    pub function_selector: Option<[u8; 4]>,
    pub calldata: Option<Bytes>,
}

#[derive(Debug, Clone)]
pub struct BackrunOpportunity {
    pub target_hash: B256,
    pub estimated_profit: U256,
    pub gas_estimate: u64,
}

pub struct MevShareClient {
    client: Client,
    signer_key: String,
    builder_urls: Vec<String>,
}

impl MevShareClient {
    pub fn new(signer_key: String) -> Self {
        Self {
            client: Client::new(),
            signer_key,
            builder_urls: vec![
                "https://relay.flashbots.net".to_string(),
                "https://builder0x69.io".to_string(),
                "https://rsync-builder.xyz".to_string(),
            ],
        }
    }

    pub async fn analyze_event(&self, event: &MevShareEvent) -> Option<BackrunOpportunity> {
        if let Some(logs) = &event.logs {
            for log in logs {
                if self.is_swap_event(log) {
                    debug!("Found swap event in MEV-Share: {:?}", event.hash);
                    return Some(BackrunOpportunity {
                        target_hash: event.hash,
                        estimated_profit: U256::ZERO,
                        gas_estimate: 150_000,
                    });
                }
            }
        }
        None
    }

    fn is_swap_event(&self, log: &EventLog) -> bool {
        if log.topics.is_empty() {
            return false;
        }
        let swap_topic = B256::from_slice(&[
            0xd7, 0x8a, 0xd9, 0x5f, 0xa4, 0x6c, 0x99, 0x4b, 0x6b, 0x45, 0xe4, 0x7c, 0x23, 0xb6,
            0x3a, 0x5f, 0x67, 0x56, 0x00, 0xf5, 0x34, 0x92, 0xc6, 0x8c, 0xb1, 0x9b, 0xe8, 0xaa,
            0x00, 0x00, 0x00, 0x00,
        ]);
        log.topics[0] == swap_topic
    }

    pub async fn submit_backrun(
        &self,
        target_hash: B256,
        _backrun_tx: Bytes,
    ) -> Result<B256, String> {
        info!("Submitting backrun for target: {:?}", target_hash);
        Ok(B256::ZERO)
    }
}
