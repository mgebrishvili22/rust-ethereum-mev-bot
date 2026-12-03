use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use crate::executor::Bundle;

/// Bundle with retry metadata
#[derive(Clone)]
pub struct RetryableBundle {
    pub bundle: Bundle,
    pub target_block: u64,
    pub attempts: u8,
    pub first_attempt: Instant,
    pub last_attempt: Instant,
    pub max_retries: u8,
}

impl RetryableBundle {
    pub fn new(bundle: Bundle, target_block: u64) -> Self {
        let now = Instant::now();
        Self {
            bundle,
            target_block,
            attempts: 0,
            first_attempt: now,
            last_attempt: now,
            max_retries: 5,
        }
    }

    /// Calculate exponential backoff delay (100ms * 2^attempts, max 5s)
    pub fn next_delay(&self) -> Duration {
        let base_ms = 100u64;
        let delay_ms = base_ms * 2u64.pow(self.attempts as u32);
        Duration::from_millis(delay_ms.min(5000))
    }

    pub fn should_retry(&self) -> bool {
        self.attempts < self.max_retries
    }

    pub fn age(&self) -> Duration {
        Instant::now() - self.first_attempt
    }
}

/// Retry queue with exponential backoff
pub struct BundleRetryQueue {
    queue: Arc<Mutex<VecDeque<RetryableBundle>>>,
    max_age: Duration,
}

impl BundleRetryQueue {
    pub fn new() -> Self {
        Self {
            queue: Arc::new(Mutex::new(VecDeque::new())),
            max_age: Duration::from_secs(60), // 5 blocks at 12s each
        }
    }

    /// Add bundle to retry queue
    pub async fn enqueue(&self, bundle: Bundle, target_block: u64) {
        let retryable = RetryableBundle::new(bundle, target_block);
        let mut queue = self.queue.lock().await;
        queue.push_back(retryable);
        info!(" Added bundle to retry queue (queue size: {})", queue.len());
    }

    /// Get next bundle ready for retry
    pub async fn dequeue_ready(&self) -> Option<RetryableBundle> {
        let mut queue = self.queue.lock().await;
        
        // Remove expired bundles
        queue.retain(|b| b.age() < self.max_age);

        // Find first bundle ready for retry
        for (i, bundle) in queue.iter().enumerate() {
            let elapsed = Instant::now() - bundle.last_attempt;
            if elapsed >= bundle.next_delay() {
                let mut bundle = queue.remove(i).unwrap();
                bundle.attempts += 1;
                bundle.last_attempt = Instant::now();
                return Some(bundle);
            }
        }
        None
    }

    /// Re-enqueue failed bundle if retries remain
    pub async fn requeue(&self, bundle: RetryableBundle) {
        if bundle.should_retry() {
            let delay = bundle.next_delay();
            warn!(" Requeuing bundle (attempt {}/{}, next retry in {:?})", 
                bundle.attempts, bundle.max_retries, delay);
            
            let mut queue = self.queue.lock().await;
            queue.push_back(bundle);
        } else {
            warn!(" Bundle exhausted retries ({} attempts), dropping", bundle.attempts);
        }
    }

    /// Get queue statistics
    pub async fn stats(&self) -> (usize, usize) {
        let queue = self.queue.lock().await;
        let total = queue.len();
        let ready = queue.iter().filter(|b| {
            let elapsed = Instant::now() - b.last_attempt;
            elapsed >= b.next_delay()
        }).count();
        (total, ready)
    }
}
