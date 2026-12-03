//! Phase 9: Multi-Node Mempool Fanout
//! 
//! Globally distributed mempool monitoring. Listens to multiple RPC nodes
//! simultaneously and processes the first instance of any pending transaction.

use alloy::primitives::{TxHash, U256};
use alloy::eips::eip2718::Encodable2718;
use anyhow::Result;
use futures::StreamExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::Semaphore;
use tracing::{info, warn, error, debug};
use dashmap::DashSet;
use std::time::{Instant, Duration};

use crate::collector::CollectorEvent;
use crate::types::PendingTransaction;

static DROPPED_FETCHES_AT_CAPACITY: AtomicU64 = AtomicU64::new(0);

pub struct MempoolFanoutService {
    /// List of globally distributed RPC WebSocket URLs
    endpoints: Vec<String>,
    /// Channel to send unified events back to the main loop
    event_tx: crate::collector::EventSender,
    /// Cache of recently seen TX hashes to avoid duplicate processing
    seen_txs: Arc<DashSet<TxHash>>,
    /// Caps concurrent hash-to-transaction RPC requests across all endpoints.
    fetch_slots: Arc<Semaphore>,
}

impl MempoolFanoutService {
    pub fn new(
        endpoints: Vec<String>,
        event_tx: crate::collector::EventSender
    ) -> Self {
        let max_fetches = std::env::var("MEMPOOL_FETCH_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(64)
            .clamp(8, 512);
        Self {
            endpoints,
            event_tx,
            seen_txs: Arc::new(DashSet::new()),
            fetch_slots: Arc::new(Semaphore::new(max_fetches)),
        }
    }

    pub async fn start(&self) -> Result<()> {
        info!("[FANOUT] Initializing Multi-Node Mempool Fanout with {} nodes", self.endpoints.len());

        for url in &self.endpoints {
            let url = url.clone();
            let tx = self.event_tx.clone();
            let seen = self.seen_txs.clone();
            let fetch_slots = self.fetch_slots.clone();

            tokio::spawn(async move {
                info!("[FANOUT] Connecting to node: {}", url);
                
                loop {
                    match Self::listen_to_node(&url, tx.clone(), seen.clone(), fetch_slots.clone()).await {
                        Ok(_) => warn!("[FANOUT] Node {} stream ended gracefully", url),
                        Err(e) => error!("[FANOUT] Node {} stream error: {:?}", url, e),
                    }
                    warn!("[FANOUT] Reconnecting to {} in 5s...", url);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            });
        }

        // Cleanup task for seen_txs
        let seen_cleanup = self.seen_txs.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                interval.tick().await;
                if seen_cleanup.len() > 100000 {
                    debug!("[FANOUT] Clearing seen_txs cache (size: {})", seen_cleanup.len());
                    seen_cleanup.clear();
                }
            }
        });

        Ok(())
    }

    async fn listen_to_node(
        url: &str,
        tx: crate::collector::EventSender,
        seen: Arc<DashSet<TxHash>>,
        fetch_slots: Arc<Semaphore>,
    ) -> Result<()> {
        use alloy::providers::{Provider, ProviderBuilder, WsConnect};
        use alloy::consensus::TxEnvelope;

        let ws = WsConnect::new(url);
        let client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::WebSocket))
            .ws(ws)
            .await?;
        let provider = ProviderBuilder::new()
            .disable_recommended_fillers()
            .connect_client(client);
        
        // Correct subscription method from streams_old.rs
        let sub = provider.subscribe_pending_transactions().await?;
        let mut stream = sub.into_stream();

        info!("[FANOUT] Stream active for {}", url);

        while let Some(tx_hash) = stream.next().await {
            if seen.insert(tx_hash) {
                let fetch_permit = match fetch_slots.clone().try_acquire_owned() {
                    Ok(permit) => permit,
                    Err(_) => {
                        seen.remove(&tx_hash);
                        let dropped = DROPPED_FETCHES_AT_CAPACITY.fetch_add(1, Ordering::Relaxed) + 1;
                        if dropped % 1000 == 0 {
                            warn!("[FANOUT] skipped {} hash fetches at concurrency cap", dropped);
                        }
                        continue;
                    }
                };
                let url_clone = url.to_string();
                let tx_clone = tx.clone();
                let provider_clone = provider.clone();
                let seen_clone = seen.clone();

                tokio::spawn(async move {
                    let _fetch_permit = fetch_permit;
                    let full_tx = match provider_clone.get_transaction_by_hash(tx_hash).await {
                        Ok(Some(full_tx)) => full_tx,
                        Ok(None) => {
                            seen_clone.remove(&tx_hash);
                            return;
                        }
                        Err(error) => {
                            debug!("[FANOUT] failed to fetch tx {} from {}: {}", tx_hash, url_clone, error);
                            seen_clone.remove(&tx_hash);
                            return;
                        }
                    };

                        // Pattern match exactly like streams_old.rs to support all EIP types
                        let (to, value, gas, gas_price, max_fee, max_priority, input, nonce) = match &*full_tx.inner {
                            TxEnvelope::Legacy(t) => {
                                let to_opt = match t.tx().to {
                                    alloy::primitives::TxKind::Call(addr) => Some(addr),
                                    alloy::primitives::TxKind::Create => None,
                                };
                                (to_opt, t.tx().value, t.tx().gas_limit, Some(U256::from(t.tx().gas_price)), None, None, t.tx().input.clone(), t.tx().nonce)
                            }
                            TxEnvelope::Eip2930(t) => {
                                let to_opt = match t.tx().to {
                                    alloy::primitives::TxKind::Call(addr) => Some(addr),
                                    alloy::primitives::TxKind::Create => None,
                                };
                                (to_opt, t.tx().value, t.tx().gas_limit, Some(U256::from(t.tx().gas_price)), None, None, t.tx().input.clone(), t.tx().nonce)
                            }
                            TxEnvelope::Eip1559(t) => {
                                let to_opt = match t.tx().to {
                                    alloy::primitives::TxKind::Call(addr) => Some(addr),
                                    alloy::primitives::TxKind::Create => None,
                                };
                                (to_opt, t.tx().value, t.tx().gas_limit, None, Some(U256::from(t.tx().max_fee_per_gas)), Some(U256::from(t.tx().max_priority_fee_per_gas)), t.tx().input.clone(), t.tx().nonce)
                            }
                            TxEnvelope::Eip4844(t) => (Some(t.tx().tx().to), t.tx().tx().value, t.tx().tx().gas_limit, None, Some(U256::from(t.tx().tx().max_fee_per_gas)), Some(U256::from(t.tx().tx().max_priority_fee_per_gas)), t.tx().tx().input.clone(), t.tx().tx().nonce),
                            _ => {
                                seen_clone.remove(&tx_hash);
                                return;
                            },
                        };

                        let pending = PendingTransaction {
                            detected_at: Instant::now(),
                            hash: tx_hash,
                            from: full_tx.inner.signer(),
                            to,
                            value,
                            gas: gas as u128,
                            gas_price,
                            max_fee_per_gas: max_fee,
                            max_priority_fee_per_gas: max_priority,
                            input,
                            nonce,
                            decoded_intent: None,
                            raw_tx: Some(alloy::primitives::Bytes::from(full_tx.inner.encoded_2718())),
                        };

                        debug!("[FANOUT-HIT] First seen at {}", url_clone);
                        let _ = tx_clone.send(CollectorEvent::PendingTx(pending));
                });
            }
        }

        Ok(())
    }
}
