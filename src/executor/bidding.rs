//! Phase 8: Bounded Bidding & Sniping Engine
//! 
//! Bounds builder bids and supports optional operator-controlled submission timing.

use alloy::primitives::Address;
use std::sync::Arc;

#[derive(Debug, Clone, Copy)]
pub enum BiddingMode {
    /// Use a bounded margin policy; no competitor price is inferred.
    Adaptive,
    /// Static high-priority bribe
    Aggressive,
    /// Start low, escalate if not included
    Escalating,
}

use crate::analytics::competitor_tracker::CompetitorTracker;

pub struct AdaptiveBiddingManager {
    /// Real-time competitor intelligence
    pub competitor_tracker: Arc<CompetitorTracker>,
}

impl AdaptiveBiddingManager {
    pub fn new(own_address: Address) -> Self {
        Self {
            competitor_tracker: Arc::new(CompetitorTracker::new(own_address)),
        }
    }

    /// Cap the caller's margin-based bid by operator and route limits.
    /// Relay acceptance is not a winning bid, so it is not used as a proxy.
    pub fn bound_margin_bribe_pct(&self, margin_bid_pct: u8, route_max_pct: u8) -> u8 {
        let max_pct = std::env::var("MAX_BUILDER_BRIBE_PCT")
            .ok()
            .and_then(|v| v.parse::<u8>().ok())
            .unwrap_or(50)
            .clamp(5, 90);
        if route_max_pct == 0 {
            return 0;
        }
        margin_bid_pct.min(route_max_pct).clamp(5, max_pct)
    }

    /// Return an optional operator-configured delay. Submit immediately by default.
    pub fn get_sniping_delay(&self, block_time_ms: u64) -> u64 {
        // block_time_ms is elapsed time in the current slot.
        let Some(arrival_target) = std::env::var("SNIPE_ARRIVAL_MS")
            .ok().and_then(|v| v.parse::<u64>().ok()) else { return 0; };
        let our_latency = std::env::var("SNIPE_LATENCY_BUDGET_MS")
            .ok().and_then(|v| v.parse().ok()).unwrap_or(0u64);
        let submit_by = arrival_target.saturating_sub(our_latency);
        if block_time_ms < submit_by {
            submit_by - block_time_ms
        } else {
            0 // already at/past our submit deadline → send NOW (don't miss the cutoff)
        }
    }
}
