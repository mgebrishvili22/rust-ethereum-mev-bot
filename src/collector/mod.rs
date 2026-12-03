pub mod streams;
pub mod streams_old;
pub mod mev_share;
pub mod mev_share_elite;
pub mod mev_share_capture;
pub mod mempool_fanout;

use alloy::primitives::{Address, B256, U256};
use alloy::rpc::types::Header;
use crate::types::PendingTransaction;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc::{self, error::TrySendError, Receiver, Sender};

/// Events emitted by the collector to the strategy engine
#[derive(Debug, Clone)]
pub enum CollectorEvent {
    /// New block mined (signal to update state/reserves)
    NewBlock(Header),
    
    /// Pool state update (from Sync/Swap logs)
    PoolUpdate(PoolUpdate),
    
    /// New pending transaction from mempool
    PendingTx(PendingTransaction),
    
    /// MEV-Share streaming hint
    MevShareHint(mev_share::MevShareHint),
}

/// Collector event with the monotonic time it was observed by the collector.
/// Active WebSocket paths supply notification-receive time; other callers use
/// their send-call time. The value then includes channel backpressure and wait.
#[derive(Debug, Clone)]
pub struct QueuedCollectorEvent {
    event: CollectorEvent,
    observed_at: Instant,
}

impl QueuedCollectorEvent {
    pub fn into_parts(self) -> (CollectorEvent, Instant) {
        (self.event, self.observed_at)
    }
}

/// Bounded, priority-aware event ingress. Pending transactions use a separate
/// queue so a mempool burst cannot grow memory without limit or delay block and
/// pool updates behind low-signal transactions.
#[derive(Clone)]
pub struct EventSender {
    priority: Sender<QueuedCollectorEvent>,
    pending: Sender<QueuedCollectorEvent>,
    telemetry: EventQueueTelemetry,
}

static DROPPED_PENDING_EVENTS: AtomicU64 = AtomicU64::new(0);
static DROPPED_PRIORITY_EVENTS: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct EventClassCounters {
    enqueued: AtomicU64,
    dequeued: AtomicU64,
    full_drops: AtomicU64,
    closed_rejections: AtomicU64,
    depth: AtomicUsize,
    depth_at_last_window: AtomicUsize,
    queue_age_count: AtomicU64,
    queue_age_total_us: AtomicU64,
    queue_age_max_us: AtomicU64,
    handler_count: AtomicU64,
    handler_total_us: AtomicU64,
    handler_max_us: AtomicU64,
}

#[derive(Default)]
struct EventQueueCounters {
    priority: EventClassCounters,
    pending: EventClassCounters,
    by_kind: [EventKindCounters; 4],
    active_handler_kind: AtomicUsize,
    active_handler_started_unix_ms: AtomicU64,
}

#[derive(Default)]
struct EventKindCounters {
    dequeued: AtomicU64,
    handler_count: AtomicU64,
    handler_total_us: AtomicU64,
    handler_max_us: AtomicU64,
}

/// Bounded counters for diagnosing ingress pressure without retaining event
/// payloads. Queue depths are live; the remaining fields are interval totals.
#[derive(Clone, Default)]
pub struct EventQueueTelemetry(Arc<EventQueueCounters>);

#[derive(Clone, Copy)]
enum EventQueueClass {
    Priority,
    Pending,
}

struct EventQueueWindow {
    enqueued: u64,
    dequeued: u64,
    full_drops: u64,
    closed_rejections: u64,
    depth_start: usize,
    depth: usize,
    queue_age_count: u64,
    queue_age_total_us: u64,
    queue_age_max_us: u64,
    handler_count: u64,
    handler_total_us: u64,
    handler_max_us: u64,
}

impl EventQueueTelemetry {
    fn event_kind_index(event: &CollectorEvent) -> usize {
        match event {
            CollectorEvent::NewBlock(_) => 0,
            CollectorEvent::PoolUpdate(_) => 1,
            CollectorEvent::PendingTx(_) => 2,
            CollectorEvent::MevShareHint(_) => 3,
        }
    }

    fn counters(&self, class: EventQueueClass) -> &EventClassCounters {
        match class {
            EventQueueClass::Priority => &self.0.priority,
            EventQueueClass::Pending => &self.0.pending,
        }
    }

    fn class_for_event(event: &CollectorEvent) -> EventQueueClass {
        if matches!(event, CollectorEvent::PendingTx(_)) {
            EventQueueClass::Pending
        } else {
            EventQueueClass::Priority
        }
    }

    fn reserve_enqueue(&self, class: EventQueueClass) {
        self.counters(class).depth.fetch_add(1, Ordering::Relaxed);
    }

    fn rollback_enqueue(&self, class: EventQueueClass) {
        let counters = self.counters(class);
        let _ = counters.depth.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |depth| Some(depth.saturating_sub(1)),
        );
    }

    fn record_enqueued(&self, class: EventQueueClass) {
        self.counters(class).enqueued.fetch_add(1, Ordering::Relaxed);
    }

    fn record_full_drop(&self, class: EventQueueClass) {
        self.counters(class).full_drops.fetch_add(1, Ordering::Relaxed);
    }

    fn record_closed_rejection(&self, class: EventQueueClass) {
        self.counters(class)
            .closed_rejections
            .fetch_add(1, Ordering::Relaxed);
    }

    fn record_event_dequeued(&self, class: EventQueueClass, kind: usize, queue_age_us: u64) {
        let counters = self.counters(class);
        let _ = counters.depth.fetch_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |depth| Some(depth.saturating_sub(1)),
        );
        counters.dequeued.fetch_add(1, Ordering::Relaxed);
        counters.queue_age_count.fetch_add(1, Ordering::Relaxed);
        counters
            .queue_age_total_us
            .fetch_add(queue_age_us, Ordering::Relaxed);
        update_atomic_max(&counters.queue_age_max_us, queue_age_us);
        self.0.by_kind[kind]
            .dequeued
            .fetch_add(1, Ordering::Relaxed);
    }

    fn record_handler(&self, class: EventQueueClass, kind: usize, duration_us: u64) {
        let counters = self.counters(class);
        counters.handler_count.fetch_add(1, Ordering::Relaxed);
        counters
            .handler_total_us
            .fetch_add(duration_us, Ordering::Relaxed);
        update_atomic_max(&counters.handler_max_us, duration_us);
        let kind_counters = &self.0.by_kind[kind];
        kind_counters
            .handler_count
            .fetch_add(1, Ordering::Relaxed);
        kind_counters
            .handler_total_us
            .fetch_add(duration_us, Ordering::Relaxed);
        update_atomic_max(&kind_counters.handler_max_us, duration_us);
        self.0
            .active_handler_kind
            .store(0, Ordering::SeqCst);
        self.0
            .active_handler_started_unix_ms
            .store(0, Ordering::SeqCst);
    }

    pub fn record_dequeued(&self, event: &CollectorEvent, queue_age: std::time::Duration) {
        let queue_age_us = queue_age.as_micros().min(u64::MAX as u128) as u64;
        self.record_event_dequeued(
            Self::class_for_event(event),
            Self::event_kind_index(event),
            queue_age_us,
        );
    }

    pub fn start_handler(&self, event: &CollectorEvent) -> EventHandlerGuard {
        let kind = Self::event_kind_index(event);
        let started_unix_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u64::MAX as u128) as u64;
        self.0
            .active_handler_started_unix_ms
            .store(started_unix_ms, Ordering::SeqCst);
        self.0
            .active_handler_kind
            .store(kind + 1, Ordering::SeqCst);
        EventHandlerGuard {
            telemetry: self.clone(),
            class: Self::class_for_event(event),
            kind,
            started_at: Instant::now(),
        }
    }

    fn take_window(&self, class: EventQueueClass) -> EventQueueWindow {
        let counters = self.counters(class);
        let depth = counters.depth.load(Ordering::Relaxed);
        let depth_start = counters.depth_at_last_window.swap(depth, Ordering::Relaxed);
        EventQueueWindow {
            enqueued: counters.enqueued.swap(0, Ordering::Relaxed),
            dequeued: counters.dequeued.swap(0, Ordering::Relaxed),
            full_drops: counters.full_drops.swap(0, Ordering::Relaxed),
            closed_rejections: counters.closed_rejections.swap(0, Ordering::Relaxed),
            depth_start,
            depth,
            queue_age_count: counters.queue_age_count.swap(0, Ordering::Relaxed),
            queue_age_total_us: counters.queue_age_total_us.swap(0, Ordering::Relaxed),
            queue_age_max_us: counters.queue_age_max_us.swap(0, Ordering::Relaxed),
            handler_count: counters.handler_count.swap(0, Ordering::Relaxed),
            handler_total_us: counters.handler_total_us.swap(0, Ordering::Relaxed),
            handler_max_us: counters.handler_max_us.swap(0, Ordering::Relaxed),
        }
    }

    /// Emit fixed-cardinality, one-minute queue counters. Payloads and event
    /// identities are deliberately excluded from this telemetry.
    pub fn log_window(&self) {
        for (class, name) in [
            (EventQueueClass::Priority, "priority"),
            (EventQueueClass::Pending, "pending"),
        ] {
            let window = self.take_window(class);
            let queue_age_avg_us = if window.queue_age_count == 0 {
                0
            } else {
                window.queue_age_total_us / window.queue_age_count
            };
            let handler_avg_us = if window.handler_count == 0 {
                0
            } else {
                window.handler_total_us / window.handler_count
            };
            tracing::info!(
                "[EVENT-QUEUE-METRICS] window_secs=60 class={} enqueued={} dequeued={} full_drops={} closed_rejections={} depth_start={} depth_end={} queue_age_count={} queue_age_avg_us={} queue_age_max_us={} handler_count={} handler_avg_us={} handler_max_us={}",
                name,
                window.enqueued,
                window.dequeued,
                window.full_drops,
                window.closed_rejections,
                window.depth_start,
                window.depth,
                window.queue_age_count,
                queue_age_avg_us,
                window.queue_age_max_us,
                window.handler_count,
                handler_avg_us,
                window.handler_max_us,
            );
        }

        for (kind, name) in ["new_block", "pool_update", "pending_tx", "mevshare_hint"]
            .into_iter()
            .enumerate()
        {
            let counters = &self.0.by_kind[kind];
            let dequeued = counters.dequeued.swap(0, Ordering::Relaxed);
            let handler_count = counters.handler_count.swap(0, Ordering::Relaxed);
            let handler_total_us = counters.handler_total_us.swap(0, Ordering::Relaxed);
            let handler_max_us = counters.handler_max_us.swap(0, Ordering::Relaxed);
            if dequeued > 0 || handler_count > 0 {
                let handler_avg_us = if handler_count == 0 {
                    0
                } else {
                    handler_total_us / handler_count
                };
                tracing::info!(
                    "[EVENT-QUEUE-KIND] window_secs=60 kind={} dequeued={} handler_count={} handler_avg_us={} handler_max_us={}",
                    name,
                    dequeued,
                    handler_count,
                    handler_avg_us,
                    handler_max_us,
                );
            }
        }

        let active_kind = self.0.active_handler_kind.load(Ordering::SeqCst);
        let active_started_unix_ms = self
            .0
            .active_handler_started_unix_ms
            .load(Ordering::SeqCst);
        let active_age_ms = if active_kind == 0 || active_started_unix_ms == 0 {
            0
        } else {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .saturating_sub(active_started_unix_ms as u128)
                .min(u64::MAX as u128) as u64
        };
        let active_name = match active_kind {
            1 => "new_block",
            2 => "pool_update",
            3 => "pending_tx",
            4 => "mevshare_hint",
            _ => "none",
        };
        tracing::info!(
            "[EVENT-QUEUE-ACTIVE] kind={} age_ms={} priority_depth={} pending_depth={}",
            active_name,
            active_age_ms,
            self.0.priority.depth.load(Ordering::Relaxed),
            self.0.pending.depth.load(Ordering::Relaxed),
        );
    }
}

/// Records event-handler duration even when the main loop exits the branch via
/// `continue`, so rejected and duplicate events are represented as well.
pub struct EventHandlerGuard {
    telemetry: EventQueueTelemetry,
    class: EventQueueClass,
    kind: usize,
    started_at: Instant,
}

impl Drop for EventHandlerGuard {
    fn drop(&mut self) {
        let duration_us = self.started_at.elapsed().as_micros().min(u64::MAX as u128) as u64;
        self.telemetry.record_handler(self.class, self.kind, duration_us);
    }
}

fn update_atomic_max(target: &AtomicU64, value: u64) {
    let mut current = target.load(Ordering::Relaxed);
    while value > current {
        match target.compare_exchange_weak(current, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => current = actual,
        }
    }
}

impl EventSender {
    pub fn telemetry_handle(&self) -> EventQueueTelemetry {
        self.telemetry.clone()
    }

    pub fn send(&self, event: CollectorEvent) -> Result<(), TrySendError<CollectorEvent>> {
        self.send_with_observation(event, Instant::now())
    }

    pub fn send_with_observation(
        &self,
        event: CollectorEvent,
        observed_at: Instant,
    ) -> Result<(), TrySendError<CollectorEvent>> {
        let is_pending = matches!(&event, CollectorEvent::PendingTx(_));
        let queued = QueuedCollectorEvent {
            event,
            observed_at,
        };
        let class = if is_pending {
            EventQueueClass::Pending
        } else {
            EventQueueClass::Priority
        };
        self.telemetry.reserve_enqueue(class);
        let result = if is_pending {
            self.pending.try_send(queued)
        } else {
            self.priority.try_send(queued)
        };
        match &result {
            Ok(()) => self.telemetry.record_enqueued(class),
            Err(TrySendError::Full(_)) => {
                self.telemetry.rollback_enqueue(class);
                self.telemetry.record_full_drop(class);
                if is_pending {
                    let dropped = DROPPED_PENDING_EVENTS.fetch_add(1, Ordering::Relaxed) + 1;
                    if dropped % 1000 == 0 {
                        tracing::warn!("[EVENT-QUEUE] dropped {} pending transactions because the bounded queue was full", dropped);
                    }
                } else {
                    let dropped = DROPPED_PRIORITY_EVENTS.fetch_add(1, Ordering::Relaxed) + 1;
                    if dropped % 100 == 0 {
                        tracing::error!("[EVENT-QUEUE] dropped {} priority block/pool/hint events; state may be stale", dropped);
                    }
                }
            }
            Err(TrySendError::Closed(_)) => {
                self.telemetry.rollback_enqueue(class);
                self.telemetry.record_closed_rejection(class);
            }
        }
        result.map_err(|error| match error {
            TrySendError::Full(queued) => TrySendError::Full(queued.event),
            TrySendError::Closed(queued) => TrySendError::Closed(queued.event),
        })
    }

    /// Lossless path for state-changing logs. If the priority queue is full,
    /// apply backpressure to the log stream instead of dropping a pool delta.
    pub async fn send_priority_async(
        &self,
        event: CollectorEvent,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<CollectorEvent>> {
        self.send_priority_async_with_observation(event, Instant::now())
            .await
    }

    pub async fn send_priority_async_with_observation(
        &self,
        event: CollectorEvent,
        observed_at: Instant,
    ) -> Result<(), tokio::sync::mpsc::error::SendError<CollectorEvent>> {
        let queued = QueuedCollectorEvent {
            event,
            observed_at,
        };
        let permit = match self.priority.reserve().await {
            Ok(permit) => permit,
            Err(_) => {
                self.telemetry
                    .record_closed_rejection(EventQueueClass::Priority);
                return Err(tokio::sync::mpsc::error::SendError(queued.event));
            }
        };
        self.telemetry.reserve_enqueue(EventQueueClass::Priority);
        self.telemetry.record_enqueued(EventQueueClass::Priority);
        permit.send(queued);
        Ok(())
    }
}

pub fn event_channel(
    priority_capacity: usize,
    pending_capacity: usize,
) -> (
    EventSender,
    Receiver<QueuedCollectorEvent>,
    Receiver<QueuedCollectorEvent>,
) {
    let (priority, priority_rx) = mpsc::channel(priority_capacity.max(1));
    let (pending, pending_rx) = mpsc::channel(pending_capacity.max(1));
    (
        EventSender {
            priority,
            pending,
            telemetry: EventQueueTelemetry::default(),
        },
        priority_rx,
        pending_rx,
    )
}

pub fn dropped_pending_events() -> u64 {
    DROPPED_PENDING_EVENTS.load(Ordering::Relaxed)
}

pub fn dropped_priority_events() -> u64 {
    DROPPED_PRIORITY_EVENTS.load(Ordering::Relaxed)
}

/// Represents a decoded pool update
#[derive(Debug, Clone)]
pub struct PoolUpdate {
    pub address: Address,
    pub pool_id: Option<alloy::primitives::B256>,
    pub event: PoolEvent,
    pub block_number: u64,
    /// Canonical block identity and log position let state reject duplicate,
    /// reordered, and stale notifications after a reconnect or snapshot race.
    pub block_hash: Option<B256>,
    pub transaction_index: Option<u64>,
    pub log_index: Option<u64>,
    /// A removed log is a reorg notification. Its delta must never be applied.
    pub removed: bool,
}

/// Specific pool event types
#[derive(Debug, Clone)]
pub enum PoolEvent {
    /// Uniswap V2 Sync event
    UniswapV2Sync {
        reserve0: U256,
        reserve1: U256,
    },
    /// Uniswap V3 Swap event
    UniswapV3Swap {
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
    },
    /// Uniswap V3 Mint/Burn changed liquidity over a tick range.
    UniswapV3LiquidityChange {
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i128,
    },
    /// Maverick Swap event
    MaverickSwap {
        sqrt_price_64x64: U256,
        liquidity: u128,
    },
    /// Uniswap V4 Swap event
    UniswapV4Swap {
        sqrt_price_x96: U256,
        liquidity: u128,
        tick: i32,
    },
    /// Uniswap V4 ModifyLiquidity changed liquidity over a tick range.
    UniswapV4LiquidityChange {
        tick_lower: i32,
        tick_upper: i32,
        liquidity_delta: i128,
    },
    /// Uniswap V4 pool creation metadata from the singleton PoolManager.
    UniswapV4Initialize {
        metadata: crate::state::v4_init_index::V4InitializeMetadata,
    },
    /// Balancer Swap event
    BalancerSwap {
        token_in: Address,
        token_out: Address,
        amount_in: U256,
        amount_out: U256,
    },
    /// Curve Exchange event
    CurveExchange {
        sold_id: i32,
        sold_amount: U256,
        bought_id: i32,
        bought_amount: U256,
    },
    /// CowSwap Trade event
    CowSwapTrade {
        sell_token: Address,
        buy_token: Address,
        sell_amount: U256,
        buy_amount: U256,
    },
}

pub use streams_old::Collector;

#[cfg(test)]
mod event_queue_telemetry_tests {
    use super::{EventQueueClass, EventQueueTelemetry};

    #[test]
    fn interval_counters_reset_without_losing_live_depth() {
        let telemetry = EventQueueTelemetry::default();

        telemetry.reserve_enqueue(EventQueueClass::Priority);
        telemetry.record_enqueued(EventQueueClass::Priority);
        telemetry.record_event_dequeued(EventQueueClass::Priority, 0, 125);
        telemetry.record_handler(EventQueueClass::Priority, 0, 40);

        telemetry.reserve_enqueue(EventQueueClass::Pending);
        telemetry.rollback_enqueue(EventQueueClass::Pending);
        telemetry.record_full_drop(EventQueueClass::Pending);

        let priority = telemetry.take_window(EventQueueClass::Priority);
        assert_eq!(priority.enqueued, 1);
        assert_eq!(priority.dequeued, 1);
        assert_eq!(priority.depth_start, 0);
        assert_eq!(priority.depth, 0);
        assert_eq!(priority.queue_age_count, 1);
        assert_eq!(priority.queue_age_total_us, 125);
        assert_eq!(priority.queue_age_max_us, 125);
        assert_eq!(priority.handler_count, 1);
        assert_eq!(priority.handler_total_us, 40);
        assert_eq!(priority.handler_max_us, 40);

        let pending = telemetry.take_window(EventQueueClass::Pending);
        assert_eq!(pending.enqueued, 0);
        assert_eq!(pending.dequeued, 0);
        assert_eq!(pending.full_drops, 1);
        assert_eq!(pending.depth_start, 0);
        assert_eq!(pending.depth, 0);

        let next_priority = telemetry.take_window(EventQueueClass::Priority);
        assert_eq!(next_priority.enqueued, 0);
        assert_eq!(next_priority.dequeued, 0);
        assert_eq!(next_priority.handler_count, 0);
        assert_eq!(next_priority.depth, 0);
    }

    #[test]
    fn interval_enqueue_dequeue_matches_depth_change() {
        let telemetry = EventQueueTelemetry::default();
        telemetry.reserve_enqueue(EventQueueClass::Pending);
        telemetry.record_enqueued(EventQueueClass::Pending);

        let queued = telemetry.take_window(EventQueueClass::Pending);
        assert_eq!(queued.enqueued, 1);
        assert_eq!(queued.dequeued, 0);
        assert_eq!(queued.depth_start, 0);
        assert_eq!(queued.depth, 1);
        assert_eq!(
            queued.enqueued as i128 - queued.dequeued as i128,
            queued.depth as i128 - queued.depth_start as i128
        );

        telemetry.record_event_dequeued(EventQueueClass::Pending, 2, 25);
        let drained = telemetry.take_window(EventQueueClass::Pending);
        assert_eq!(drained.enqueued, 0);
        assert_eq!(drained.dequeued, 1);
        assert_eq!(drained.depth_start, 1);
        assert_eq!(drained.depth, 0);
        assert_eq!(
            drained.enqueued as i128 - drained.dequeued as i128,
            drained.depth as i128 - drained.depth_start as i128
        );
    }
}
