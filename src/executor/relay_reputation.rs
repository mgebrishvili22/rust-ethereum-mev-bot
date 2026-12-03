use std::collections::HashMap;
use serde::{Serialize, Deserialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use parking_lot::RwLock;
use tracing::{debug, warn};

/// Relay Reputation Manager
///
/// **Problem:**
/// Bot wastes CPU/network spamming dead relays.
/// If Titan Builder returns 403, bot retries 3x every bundle = 300+ wasted requests/hour.
///
/// **Solution:**
/// 1. Track success/fail rate per relay
/// 2. Auto-blacklist failing relays temporarily
/// 3. Gradually retry blacklisted relays
/// 4. Export metrics for monitoring
#[derive(Clone)]
pub struct RelayReputationManager {
    pub(crate) stats: Arc<RwLock<HashMap<String, RelayStats>>>,
    config: ReputationConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayStats {
    url: String,
    success_count: u64,
    fail_count: u64,
    consecutive_failures: u32,
    #[serde(skip)]
    last_success: Option<Instant>,
    #[serde(skip)]
    last_failure: Option<Instant>,
    #[serde(skip)]
    blacklisted_until: Option<Instant>,
    total_latency_ms: u64, // For calculating average
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReputationConfig {
    /// Failures before temporary blacklist
    pub max_consecutive_failures: u32,

    /// How long to blacklist after failures
    pub blacklist_duration_secs: u64,

    /// Extended blacklist for 403 Forbidden
    pub blacklist_403_duration_secs: u64,

    /// Extended blacklist for 429 Rate Limit
    pub blacklist_429_duration_secs: u64,

    /// Minimum success rate before warning (0.0-1.0)
    pub min_success_rate: f64,
}

impl Default for ReputationConfig {
    fn default() -> Self {
        Self {
            max_consecutive_failures: 2,       // FIX #21: was 3 — faster blacklisting of dead endpoints
            blacklist_duration_secs: 60,       // FIX #21: was 300 (5min) — 1 minute allows faster recovery
            blacklist_403_duration_secs: 3600,  // 1 hour (keep — 403 means permanently rejected)
            blacklist_429_duration_secs: 120,   // FIX #21: was 600 (10min) — 2 minutes for rate limits
            min_success_rate: 0.5,             // FIX #21: was 0.7 — more lenient for relay re-entry
        }
    }
}

impl RelayReputationManager {
    pub fn new(config: ReputationConfig) -> Self {
        Self {
            stats: Arc::new(RwLock::new(HashMap::new())),
            config,
        }
    }

    /// Initialize a relay (called on startup)
    /// CYC8-LAT-004: Sync — parking_lot::RwLock (no async overhead)
    pub fn register_relay(&self, url: String) {
        let mut stats = self.stats.write();
        stats.entry(url.clone()).or_insert_with(|| RelayStats {
            url,
            success_count: 0,
            fail_count: 0,
            consecutive_failures: 0,
            last_success: None,
            last_failure: None,
            blacklisted_until: None,
            total_latency_ms: 0,
        });
    }

    /// Check if relay is available (not blacklisted)
    /// CYC8-LAT-004: Sync — ~30ns vs 2-5µs per call (100x faster)
    pub fn is_available(&self, url: &str) -> bool {
        let stats = self.stats.read();

        if let Some(relay) = stats.get(url) {
            if let Some(blacklist_until) = relay.blacklisted_until {
                if Instant::now() < blacklist_until {
                    return false; // Still blacklisted
                }
                // Blacklist expired, relay is available again
            }
            true
        } else {
            true // Unknown relay = available
        }
    }

    /// Record successful bundle submission
    /// CYC8-LAT-004: Sync — called from spawned tasks, no .await needed
    pub fn record_success(&self, url: &str, latency_ms: u64) {
        let mut stats = self.stats.write();

        if let Some(relay) = stats.get_mut(url) {
            relay.success_count += 1;
            relay.consecutive_failures = 0; // Reset failure counter
            relay.last_success = Some(Instant::now());
            relay.total_latency_ms += latency_ms;
            relay.blacklisted_until = None; // Clear blacklist

            debug!(" Relay {} success (latency: {}ms)", url, latency_ms);
        }
    }

    /// Record failed submission with HTTP status code
    /// CYC8-LAT-004: Sync — called from spawned tasks, no .await needed
    pub fn record_failure(&self, url: &str, status_code: Option<u16>) {
        let mut stats = self.stats.write();

        if let Some(relay) = stats.get_mut(url) {
            relay.fail_count += 1;
            relay.consecutive_failures += 1;
            relay.last_failure = Some(Instant::now());

            warn!(
                " Relay {} failure #{} (status: {:?})",
                url, relay.consecutive_failures, status_code
            );

            // Determine blacklist duration based on error type
            let blacklist_duration = match status_code {
                Some(403) => {
                    // 403 Forbidden  long blacklist (1 hour)
                    warn!(
                        " Relay {} returned 403 Forbidden, blacklisting for 1 hour",
                        url
                    );
                    Duration::from_secs(self.config.blacklist_403_duration_secs)
                }
                Some(429) => {
                    // 429 Too Many Requests  medium blacklist (10 minutes)
                    warn!("  Relay {} rate limited, blacklisting for 10 minutes", url);
                    Duration::from_secs(self.config.blacklist_429_duration_secs)
                }
                Some(500..=599) => {
                    // Server error  short blacklist (5 minutes)
                    warn!(" Relay {} server error, blacklisting for 5 minutes", url);
                    Duration::from_secs(self.config.blacklist_duration_secs)
                }
                _ => {
                    // Other errors  standard blacklist after N consecutive failures
                    if relay.consecutive_failures >= self.config.max_consecutive_failures {
                        warn!(
                            " Relay {} hit {} consecutive failures, blacklisting",
                            url, relay.consecutive_failures
                        );
                        Duration::from_secs(self.config.blacklist_duration_secs)
                    } else {
                        return; // Don't blacklist yet
                    }
                }
            };

            relay.blacklisted_until = Some(Instant::now() + blacklist_duration);
        }
    }

    /// Get success rate for a relay (0.0-1.0)
    pub fn get_success_rate(&self, url: &str) -> f64 {
        let stats = self.stats.read();

        if let Some(relay) = stats.get(url) {
            let total = relay.success_count + relay.fail_count;
            if total == 0 {
                return 1.0; // No data = assume good
            }
            relay.success_count as f64 / total as f64
        } else {
            1.0
        }
    }

    /// Get average latency for a relay (ms)
    pub fn get_average_latency(&self, url: &str) -> Option<u64> {
        let stats = self.stats.read();

        stats.get(url).and_then(|relay| {
            if relay.success_count > 0 {
                Some(relay.total_latency_ms / relay.success_count)
            } else {
                None
            }
        })
    }

    /// Get list of healthy relays (not blacklisted, good success rate)
    pub fn get_healthy_relays(&self) -> Vec<String> {
        let stats = self.stats.read();
        let now = Instant::now();

        stats
            .values()
            .filter(|relay| {
                // Not blacklisted
                if let Some(blacklist_until) = relay.blacklisted_until {
                    if now < blacklist_until {
                        return false;
                    }
                }

                // Has good success rate (or no data yet)
                let total = relay.success_count + relay.fail_count;
                if total == 0 {
                    return true;
                }

                let success_rate = relay.success_count as f64 / total as f64;
                success_rate >= self.config.min_success_rate
            })
            .map(|relay| relay.url.clone())
            .collect()
    }

    /// Get full stats for monitoring
    pub fn get_all_stats(&self) -> HashMap<String, RelayStatsSnapshot> {
        let stats = self.stats.read();

        stats
            .iter()
            .map(|(url, relay)| {
                let total = relay.success_count + relay.fail_count;
                let success_rate = if total > 0 {
                    relay.success_count as f64 / total as f64
                } else {
                    0.0
                };

                let avg_latency = if relay.success_count > 0 {
                    relay.total_latency_ms / relay.success_count
                } else {
                    0
                };

                let is_blacklisted = relay
                    .blacklisted_until
                    .map(|until| Instant::now() < until)
                    .unwrap_or(false);

                (
                    url.clone(),
                    RelayStatsSnapshot {
                        success_count: relay.success_count,
                        fail_count: relay.fail_count,
                        success_rate,
                        avg_latency_ms: avg_latency,
                        is_blacklisted,
                    },
                )
            })
            .collect()
    }

    /// Export Prometheus metrics (for monitoring dashboard)
    pub fn export_metrics(&self) -> String {
        let stats = self.get_all_stats();

        let mut metrics = String::new();
        metrics.push_str("# HELP relay_success_total Total successful submissions per relay\n");
        metrics.push_str("# TYPE relay_success_total counter\n");

        for (url, stat) in &stats {
            metrics.push_str(&format!(
                "relay_success_total{{relay=\"{}\"}} {}\n",
                url, stat.success_count
            ));
        }

        metrics.push_str("\n# HELP relay_failure_total Total failed submissions per relay\n");
        metrics.push_str("# TYPE relay_failure_total counter\n");

        for (url, stat) in &stats {
            metrics.push_str(&format!(
                "relay_failure_total{{relay=\"{}\"}} {}\n",
                url, stat.fail_count
            ));
        }

        metrics.push_str("\n# HELP relay_success_rate Success rate per relay (0-1)\n");
        metrics.push_str("# TYPE relay_success_rate gauge\n");

        for (url, stat) in &stats {
            metrics.push_str(&format!(
                "relay_success_rate{{relay=\"{}\"}} {:.3}\n",
                url, stat.success_rate
            ));
        }

        metrics.push_str("\n# HELP relay_latency_ms Average latency in milliseconds\n");
        metrics.push_str("# TYPE relay_latency_ms gauge\n");

        for (url, stat) in &stats {
            metrics.push_str(&format!(
                "relay_latency_ms{{relay=\"{}\"}} {}\n",
                url, stat.avg_latency_ms
            ));
        }

        metrics
    }
}

#[derive(Debug, Clone, Default)]
pub struct RelayStatsSnapshot {
    pub success_count: u64,
    pub fail_count: u64,
    pub success_rate: f64,
    pub avg_latency_ms: u64,
    pub is_blacklisted: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_blacklist_after_failures() {
        let config = ReputationConfig {
            max_consecutive_failures: 3,
            ..Default::default()
        };
        let manager = RelayReputationManager::new(config);

        manager.register_relay("https://test.relay".to_string());

        // Should be available initially
        assert!(manager.is_available("https://test.relay"));

        // Record 2 failures (not enough to blacklist)
        manager.record_failure("https://test.relay", None);
        manager.record_failure("https://test.relay", None);

        assert!(manager.is_available("https://test.relay"));

        // 3rd failure  blacklisted
        manager.record_failure("https://test.relay", None);

        assert!(!manager.is_available("https://test.relay"));
    }

    #[test]
    fn test_success_clears_failures() {
        let manager = RelayReputationManager::new(ReputationConfig::default());

        manager.register_relay("https://test.relay".to_string());

        // Record failures
        manager.record_failure("https://test.relay", None);
        manager.record_failure("https://test.relay", None);

        // Success should clear consecutive failures
        manager.record_success("https://test.relay", 100);

        // Should be available (failures reset)
        assert!(manager.is_available("https://test.relay"));
    }

    #[test]
    fn test_403_long_blacklist() {
        let manager = RelayReputationManager::new(ReputationConfig::default());

        manager.register_relay("https://test.relay".to_string());

        // 403 Forbidden  instant blacklist (long duration)
        manager.record_failure("https://test.relay", Some(403));

        assert!(!manager.is_available("https://test.relay"));
    }

    #[test]
    fn test_success_rate_calculation() {
        let manager = RelayReputationManager::new(ReputationConfig::default());

        manager.register_relay("https://test.relay".to_string());

        manager.record_success("https://test.relay", 100);
        manager.record_success("https://test.relay", 100);
        manager.record_failure("https://test.relay", None);

        let rate = manager.get_success_rate("https://test.relay");
        assert!((rate - 0.666).abs() < 0.01); // 2/3  0.666
    }
}
