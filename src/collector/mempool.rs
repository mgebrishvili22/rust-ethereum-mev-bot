use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use anyhow::Result;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};
use futures::StreamExt;
use std::time::Instant;

use crate::types::PendingTransaction;
use crate::decoder::DeepDecoder;

pub struct MempoolCollector {
    tx_sender: mpsc::UnboundedSender<PendingTransaction>,
}

impl MempoolCollector {
    pub fn new(tx_sender: mpsc::UnboundedSender<PendingTransaction>) -> Self {
        Self { tx_sender }
    }

    pub async fn start_ws(&self, ws_url: &str) -> Result<()> {
        let ws = WsConnect::new(ws_url);
        let provider = ProviderBuilder::new().connect_ws(ws).await?;
        let subscription = provider.subscribe_full_pending_transactions().await?;
        let mut stream = subscription.into_stream();

        while let Some(full_tx) = stream.next().await {
            let start = Instant::now();
            
            // [F1] Detected
            info!("[FUNNEL-1] Detected: {:?}", full_tx.hash);

            // [F2] Decoding
            if let Some(decoded) = DeepDecoder::decode_with_context(&full_tx.input, full_tx.to, full_tx.value) {
                let decode_ms = start.elapsed().as_micros() as f64 / 1000.0;
                info!("[FUNNEL-2] Decoded in {}ms: {:?}", decode_ms, full_tx.hash);

                let pending_tx = PendingTransaction {
                    detected_at: start,
                    hash: full_tx.hash,
                    from: full_tx.from,
                    to: full_tx.to,
                    value: full_tx.value,
                    gas: full_tx.gas,
                    gas_price: full_tx.gas_price,
                    max_fee_per_gas: full_tx.max_fee_per_gas,
                    max_priority_fee_per_gas: full_tx.max_priority_fee_per_gas,
                    input: full_tx.input,
                    nonce: full_tx.nonce,
                    decoded_intent: Some(decoded),
                };

                let _ = self.tx_sender.send(pending_tx);
            }
        }
        Ok(())
    }
}

