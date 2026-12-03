use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicBool, Ordering};
use std::collections::{VecDeque, HashSet, HashMap};
use parking_lot::RwLock;
use serde::{Serialize, Deserialize};
use chrono::{DateTime, Utc};

/// Maximum number of recent items to keep in ring buffers
const MAX_RECENT_OPPORTUNITIES: usize = 100;
const MAX_RECENT_BUNDLES: usize = 100;
/// Maximum number of seen opportunity IDs to track for deduplication
const MAX_SEEN_OPP_IDS: usize = 10_000;
/// File path for persisted dashboard state
const STATE_FILE: &str = "data/dashboard_state.json";

#[derive(Debug, Clone, Serialize)]
pub struct RecentOpportunity {
    pub id: String,
    pub strategy: String,
    pub expected_profit_usd: f64,
    pub gas_cost_usd: f64,
    pub target_block: u64,
    pub success_probability: Option<f64>,
    pub timestamp: DateTime<Utc>,
    pub status: String, // "found", "simulated", "submitted", "included", "failed"
}

#[derive(Debug, Clone, Serialize)]
pub struct RecentBundle {
    pub tx_hash: String,
    pub target_block: u64,
    pub strategy: String,
    pub status: String,
    pub submitted_at: DateTime<Utc>,
    pub profit_usd: Option<f64>,
}

/// Persisted subset of DashboardState — survives restarts
#[derive(Serialize, Deserialize)]
struct PersistedState {
    total_opportunities: u64,
    #[serde(default)]
    opportunities_simulated: u64,
    total_bundles_submitted: u64,
    total_bundles_included: u64,
    total_profit_cents: u64,
    realized_profit_cents: u64,
    strategy_stats: HashMap<String, (u64, u64)>,
    seen_opp_ids: Vec<String>,
}

/// Lock-free reads for atomic counters, parking_lot::RwLock for ring buffers.
/// Ring buffers are only written from the dashboard consumer task (single writer),
/// so contention is minimal.
pub struct DashboardState {
    // Atomic counters (lock-free reads from REST handlers)
    pub current_block: AtomicU64,
    pub base_fee_gwei: AtomicU64,
    pub total_opportunities: AtomicU64,
    pub opportunities_simulated: AtomicU64,
    pub total_bundles_submitted: AtomicU64,
    pub total_bundles_included: AtomicU64,
    pub mempool_txs_per_sec: AtomicU64, // stored as f64 bits
    pub uptime_start_secs: AtomicU64,

    // Profit accumulators (stored as cents to avoid float atomics)
    pub total_profit_cents: AtomicU64,
    pub realized_profit_cents: AtomicU64,

    // Ring buffers (parking_lot RwLock -- fast, no poisoning)
    pub recent_opportunities: RwLock<VecDeque<RecentOpportunity>>,
    pub recent_bundles: RwLock<VecDeque<RecentBundle>>,

    // Per-strategy stats: strategy_name -> (opportunities_found, successes)
    pub strategy_stats: dashmap::DashMap<String, (u64, u64)>,

    // Deduplication: track seen opportunity IDs to avoid counting profit twice
    seen_opp_ids: RwLock<(VecDeque<String>, HashSet<String>)>,

    // Control flags (written by control API, read by main loop)
    pub bot_paused: AtomicBool,
    pub dry_run_mode: AtomicBool,
}

impl DashboardState {
    /// Create a new DashboardState, restoring persisted counters from disk if available
    pub fn new() -> Arc<Self> {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        let state = Arc::new(Self {
            current_block: AtomicU64::new(0),
            base_fee_gwei: AtomicU64::new(0),
            total_opportunities: AtomicU64::new(0),
            opportunities_simulated: AtomicU64::new(0),
            total_bundles_submitted: AtomicU64::new(0),
            total_bundles_included: AtomicU64::new(0),
            mempool_txs_per_sec: AtomicU64::new(0),
            uptime_start_secs: AtomicU64::new(now_secs),
            total_profit_cents: AtomicU64::new(0),
            realized_profit_cents: AtomicU64::new(0),
            recent_opportunities: RwLock::new(VecDeque::with_capacity(MAX_RECENT_OPPORTUNITIES)),
            recent_bundles: RwLock::new(VecDeque::with_capacity(MAX_RECENT_BUNDLES)),
            strategy_stats: dashmap::DashMap::new(),
            seen_opp_ids: RwLock::new((VecDeque::new(), HashSet::new())),
            bot_paused: AtomicBool::new(false),
            dry_run_mode: AtomicBool::new(true),
        });

        // Restore persisted counters from disk
        state.load_from_disk();
        state.reset_runtime_counters();
        state
    }

    /// Reset counters that should reflect only the current process runtime.
    fn reset_runtime_counters(&self) {
        self.total_opportunities.store(0, Ordering::Relaxed);
        self.opportunities_simulated.store(0, Ordering::Relaxed);
        self.total_bundles_submitted.store(0, Ordering::Relaxed);
        self.total_bundles_included.store(0, Ordering::Relaxed);
    }

    /// Push a new opportunity, evicting oldest if at capacity
    pub fn push_opportunity(&self, opp: RecentOpportunity) {
        let mut q = self.recent_opportunities.write();
        if q.len() >= MAX_RECENT_OPPORTUNITIES {
            q.pop_front();
        }
        q.push_back(opp);
        self.total_opportunities.fetch_add(1, Ordering::Relaxed);
    }

    /// Push a new bundle
    pub fn push_bundle(&self, bundle: RecentBundle) {
        let mut q = self.recent_bundles.write();
        if q.len() >= MAX_RECENT_BUNDLES {
            q.pop_front();
        }
        q.push_back(bundle);
    }

    /// Try to record profit for an opportunity. Returns true if this is a new opp_id
    /// (profit was added). Returns false if this opp_id was already counted (no-op).
    pub fn try_record_profit(&self, opp_id: &str, profit_cents: u64) -> bool {
        let mut guard = self.seen_opp_ids.write();
        let (ref mut order, ref mut set) = *guard;

        if set.contains(opp_id) {
            return false; // already counted
        }

        // Evict oldest if at capacity
        if set.len() >= MAX_SEEN_OPP_IDS {
            if let Some(old) = order.pop_front() {
                set.remove(&old);
            }
        }

        set.insert(opp_id.to_string());
        order.push_back(opp_id.to_string());
        self.total_profit_cents.fetch_add(profit_cents, Ordering::Relaxed);
        true
    }

    /// Update strategy stats (increment opportunities count)
    pub fn increment_strategy_opps(&self, strategy: &str) {
        self.strategy_stats
            .entry(strategy.to_string())
            .and_modify(|(opps, _)| *opps += 1)
            .or_insert((1, 0));
    }

    /// Update strategy stats (increment successes)
    pub fn increment_strategy_success(&self, strategy: &str) {
        self.strategy_stats
            .entry(strategy.to_string())
            .and_modify(|(_, success)| *success += 1)
            .or_insert((0, 1));
    }

    /// Get mempool rate as f64
    pub fn get_mempool_rate(&self) -> f64 {
        f64::from_bits(self.mempool_txs_per_sec.load(Ordering::Relaxed))
    }

    /// Set mempool rate from f64
    pub fn set_mempool_rate(&self, rate: f64) {
        self.mempool_txs_per_sec.store(rate.to_bits(), Ordering::Relaxed);
    }

    /// Save persistent counters to disk
    pub fn save_to_disk(&self) {
        let strategy_stats: HashMap<String, (u64, u64)> = self.strategy_stats
            .iter()
            .map(|entry| (entry.key().clone(), *entry.value()))
            .collect();

        let seen_ids: Vec<String> = {
            let guard = self.seen_opp_ids.read();
            guard.0.iter().cloned().collect()
        };

        let persisted = PersistedState {
            total_opportunities: self.total_opportunities.load(Ordering::Relaxed),
            opportunities_simulated: self.opportunities_simulated.load(Ordering::Relaxed),
            total_bundles_submitted: self.total_bundles_submitted.load(Ordering::Relaxed),
            total_bundles_included: self.total_bundles_included.load(Ordering::Relaxed),
            total_profit_cents: self.total_profit_cents.load(Ordering::Relaxed),
            realized_profit_cents: self.realized_profit_cents.load(Ordering::Relaxed),
            strategy_stats,
            seen_opp_ids: seen_ids,
        };

        match serde_json::to_string_pretty(&persisted) {
            Ok(json) => {
                // Ensure data/ directory exists
                let _ = std::fs::create_dir_all("data");
                if let Err(e) = std::fs::write(STATE_FILE, json) {
                    tracing::warn!("[DASHBOARD] Failed to save state: {}", e);
                } else {
                    tracing::debug!("[DASHBOARD] State saved to {}", STATE_FILE);
                }
            }
            Err(e) => tracing::warn!("[DASHBOARD] State serialization failed: {}", e),
        }
    }

    /// Load persistent counters from disk (called once at startup)
    fn load_from_disk(&self) {
        let content = match std::fs::read_to_string(STATE_FILE) {
            Ok(c) => c,
            Err(_) => return, // no saved state, start fresh
        };

        let persisted: PersistedState = match serde_json::from_str(&content) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("[DASHBOARD] Failed to parse {}: {}", STATE_FILE, e);
                return;
            }
        };

        self.total_opportunities.store(persisted.total_opportunities, Ordering::Relaxed);
        self.opportunities_simulated.store(persisted.opportunities_simulated, Ordering::Relaxed);
        self.total_bundles_submitted.store(persisted.total_bundles_submitted, Ordering::Relaxed);
        self.total_bundles_included.store(persisted.total_bundles_included, Ordering::Relaxed);
        self.total_profit_cents.store(persisted.total_profit_cents, Ordering::Relaxed);
        self.realized_profit_cents.store(persisted.realized_profit_cents, Ordering::Relaxed);

        for (name, (opps, success)) in &persisted.strategy_stats {
            self.strategy_stats.insert(name.clone(), (*opps, *success));
        }

        // Restore seen opp IDs for deduplication
        let mut guard = self.seen_opp_ids.write();
        for id in &persisted.seen_opp_ids {
            guard.1.insert(id.clone());
            guard.0.push_back(id.clone());
        }

        tracing::info!(
            "[DASHBOARD] Restored state: {} opps, ${:.2} profit, {} seen IDs",
            persisted.total_opportunities,
            persisted.total_profit_cents as f64 / 100.0,
            persisted.seen_opp_ids.len()
        );
    }
}
