use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tracing::info;

/// High-resolution pipeline latency tracker for block propagation.
///
/// Records timestamps at each pipeline stage (block receive → strategy eval → bundle submit)
/// and logs per-block summaries with sub-millisecond precision.
///
/// Uses `Instant` for monotonic timing (immune to clock skew) and
/// `AtomicU64` for the block-timestamp delta (requires system clock).
pub struct BlockPipelineTimer {
    /// Monotonic instant when the NewBlock event was dequeued from the channel.
    block_dequeued_at: Instant,
    /// Wall-clock delta: `system_now - header.timestamp` in milliseconds.
    /// Measures node→bot propagation (includes P2P gossip + WS delivery).
    propagation_ms: u64,
    /// Block number being timed.
    block_number: u64,
    // Rolling stats
    sum_propagation_ms: AtomicU64,
    sum_eval_us: AtomicU64,
    sum_handler_us: AtomicU64,
    blocks_counted: AtomicU64,
    min_propagation_ms: AtomicU64,
    max_propagation_ms: AtomicU64,
}

impl BlockPipelineTimer {
    pub fn new() -> Self {
        Self {
            block_dequeued_at: Instant::now(),
            propagation_ms: 0,
            block_number: 0,
            sum_propagation_ms: AtomicU64::new(0),
            sum_eval_us: AtomicU64::new(0),
            sum_handler_us: AtomicU64::new(0),
            blocks_counted: AtomicU64::new(0),
            min_propagation_ms: AtomicU64::new(u64::MAX),
            max_propagation_ms: AtomicU64::new(0),
        }
    }

    /// Call at the VERY FIRST line of NewBlock handler.
    /// Returns the propagation latency in ms (wall-clock: now − block timestamp).
    pub fn on_block_received(&mut self, block_number: u64, block_timestamp_secs: u64) -> u64 {
        self.block_dequeued_at = Instant::now();
        self.block_number = block_number;

        // Wall-clock propagation: system time − block miner timestamp
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let block_ms = block_timestamp_secs * 1000;
        self.propagation_ms = now_ms.saturating_sub(block_ms);

        // Update rolling stats
        self.sum_propagation_ms.fetch_add(self.propagation_ms, Ordering::Relaxed);
        fetch_min(&self.min_propagation_ms, self.propagation_ms);
        fetch_max(&self.max_propagation_ms, self.propagation_ms);

        self.propagation_ms
    }

    /// Call immediately after NewBlock handler finishes (before strategy eval).
    /// Returns handler duration in microseconds.
    pub fn handler_done(&self) -> u64 {
        let handler_us = self.block_dequeued_at.elapsed().as_micros() as u64;
        self.sum_handler_us.fetch_add(handler_us, Ordering::Relaxed);
        handler_us
    }

    /// Call after strategy evaluation completes for a NewBlock event.
    /// Logs the full pipeline summary.
    pub fn eval_done(&self, eval_us: u64) {
        self.sum_eval_us.fetch_add(eval_us, Ordering::Relaxed);
        let total_us = self.block_dequeued_at.elapsed().as_micros() as u64;
        let handler_us = total_us.saturating_sub(eval_us);

        info!(
            "[BLOCK-TIMING] blk={} propagation={}ms handler={}us eval={}us total={}us ({}ms)",
            self.block_number,
            self.propagation_ms,
            handler_us,
            eval_us,
            total_us,
            total_us / 1000,
        );
    }

    /// Get the monotonic instant when the current block was dequeued.
    /// Used by competition simulator for slot timing.
    pub fn block_dequeued_at(&self) -> Instant {
        self.block_dequeued_at
    }

    /// Log rolling averages every N blocks. Call from NewBlock handler.
    pub fn maybe_log_summary(&self, every_n_blocks: u64) {
        let count = self.blocks_counted.fetch_add(1, Ordering::Relaxed) + 1;
        if count % every_n_blocks != 0 || count == 0 {
            return;
        }

        let avg_prop = self.sum_propagation_ms.swap(0, Ordering::Relaxed) / every_n_blocks;
        let avg_handler = self.sum_handler_us.swap(0, Ordering::Relaxed) / every_n_blocks;
        let avg_eval = self.sum_eval_us.swap(0, Ordering::Relaxed) / every_n_blocks;
        let min_prop = self.min_propagation_ms.swap(u64::MAX, Ordering::Relaxed);
        let max_prop = self.max_propagation_ms.swap(0, Ordering::Relaxed);

        info!(
            "[BLOCK-TIMING-AVG] last {} blocks: propagation avg={}ms min={}ms max={}ms | handler avg={}us | eval avg={}us | total avg={}ms",
            every_n_blocks,
            avg_prop, min_prop, max_prop,
            avg_handler,
            avg_eval,
            avg_prop + (avg_handler + avg_eval) / 1000,
        );
    }
}

/// Atomic fetch-min (no built-in in std for AtomicU64)
fn fetch_min(atom: &AtomicU64, val: u64) {
    let mut current = atom.load(Ordering::Relaxed);
    while val < current {
        match atom.compare_exchange_weak(current, val, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}

/// Atomic fetch-max (no built-in in std for AtomicU64)
fn fetch_max(atom: &AtomicU64, val: u64) {
    let mut current = atom.load(Ordering::Relaxed);
    while val > current {
        match atom.compare_exchange_weak(current, val, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}
