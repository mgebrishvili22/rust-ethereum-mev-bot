use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct MetricsRegistry {
    pub total_profit: Arc<AtomicU64>,
    pub total_txs: Arc<AtomicU64>,
    pub successful_txs: Arc<AtomicU64>,
    pub failed_txs: Arc<AtomicU64>,
}

impl Default for MetricsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsRegistry {
    pub fn new() -> Self {
        Self {
            total_profit: Arc::new(AtomicU64::new(0)),
            total_txs: Arc::new(AtomicU64::new(0)),
            successful_txs: Arc::new(AtomicU64::new(0)),
            failed_txs: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn increment_txs(&self) {
        self.total_txs.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_success(&self, profit: u64) {
        self.successful_txs.fetch_add(1, Ordering::Relaxed);
        self.total_profit.fetch_add(profit, Ordering::Relaxed);
    }

    pub fn record_failure(&self) {
        self.failed_txs.fetch_add(1, Ordering::Relaxed);
    }
}

pub async fn start_metrics_server(_registry: Arc<MetricsRegistry>) -> anyhow::Result<()> {
    Ok(())
}
