//! Timing Analytics - tracks opportunity lifecycle timing to diagnose "too slow" issues
//!
//! Tracks:
//! - Detection → Gas Check → Execution → eth_call → Bundle Submit
//! - Why opportunities fail (stale? too slow? competition?)
//! - How long opportunities "stay alive" before becoming stale

use std::sync::Arc;
use std::collections::HashMap;
use parking_lot::RwLock;
use chrono::{DateTime, Utc};

#[derive(Debug, Clone)]
pub struct OpportunityTiming {
    pub opp_id: String,
    pub strategy: String,
    pub profit_usd: f64,
    pub detected_at: DateTime<Utc>,
    pub gas_check_at: Option<DateTime<Utc>>,
    pub executor_called_at: Option<DateTime<Utc>>,
    pub eth_call_at: Option<DateTime<Utc>>,
    pub eth_call_result_at: Option<DateTime<Utc>>,
    pub bundle_submitted_at: Option<DateTime<Utc>>,
    pub final_outcome: Option<String>, // "success", "stale", "min_profit", "reverted", "competition"
}

impl OpportunityTiming {
    pub fn new(opp_id: String, strategy: String, profit_usd: f64) -> Self {
        Self {
            opp_id,
            strategy,
            profit_usd,
            detected_at: Utc::now(),
            gas_check_at: None,
            executor_called_at: None,
            eth_call_at: None,
            eth_call_result_at: None,
            bundle_submitted_at: None,
            final_outcome: None,
        }
    }

    pub fn detection_to_executor_ms(&self) -> Option<i64> {
        self.executor_called_at.map(|t| (t - self.detected_at).num_milliseconds())
    }

    pub fn executor_to_eth_call_ms(&self) -> Option<i64> {
        if let (Some(exec), Some(eth)) = (self.executor_called_at, self.eth_call_at) {
            Some((eth - exec).num_milliseconds())
        } else {
            None
        }
    }

    pub fn eth_call_duration_ms(&self) -> Option<i64> {
        if let (Some(start), Some(end)) = (self.eth_call_at, self.eth_call_result_at) {
            Some((end - start).num_milliseconds())
        } else {
            None
        }
    }

    pub fn total_latency_ms(&self) -> i64 {
        let end = self.bundle_submitted_at
            .or(self.eth_call_result_at)
            .or(self.executor_called_at)
            .unwrap_or_else(Utc::now);
        (end - self.detected_at).num_milliseconds()
    }
}

pub struct TimingAnalytics {
    timings: Arc<RwLock<HashMap<String, OpportunityTiming>>>,
}

impl TimingAnalytics {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            timings: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    pub fn record_detection(&self, opp_id: &str, strategy: &str, profit_usd: f64) {
        let mut timings = self.timings.write();
        timings.insert(
            opp_id.to_string(),
            OpportunityTiming::new(opp_id.to_string(), strategy.to_string(), profit_usd),
        );
        // Keep only last 500 opportunities
        if timings.len() > 500 {
            let oldest_key = timings.keys().next().cloned();
            if let Some(key) = oldest_key {
                timings.remove(&key);
            }
        }
    }

    pub fn record_gas_check(&self, opp_id: &str) {
        let mut timings = self.timings.write();
        if let Some(t) = timings.get_mut(opp_id) {
            t.gas_check_at = Some(Utc::now());
        }
    }

    pub fn record_executor_called(&self, opp_id: &str) {
        let mut timings = self.timings.write();
        if let Some(t) = timings.get_mut(opp_id) {
            t.executor_called_at = Some(Utc::now());
        }
    }

    pub fn record_eth_call_start(&self, opp_id: &str) {
        let mut timings = self.timings.write();
        if let Some(t) = timings.get_mut(opp_id) {
            t.eth_call_at = Some(Utc::now());
        }
    }

    pub fn record_eth_call_end(&self, opp_id: &str, success: bool, reason: Option<&str>) {
        let mut timings = self.timings.write();
        if let Some(t) = timings.get_mut(opp_id) {
            t.eth_call_result_at = Some(Utc::now());
            if !success {
                t.final_outcome = Some(reason.unwrap_or("reverted").to_string());
            }
        }
    }

    pub fn record_bundle_submitted(&self, opp_id: &str) {
        let mut timings = self.timings.write();
        if let Some(t) = timings.get_mut(opp_id) {
            t.bundle_submitted_at = Some(Utc::now());
            if t.final_outcome.is_none() {
                t.final_outcome = Some("success".to_string());
            }
        }
    }

    pub fn record_outcome(&self, opp_id: &str, outcome: &str) {
        let mut timings = self.timings.write();
        if let Some(t) = timings.get_mut(opp_id) {
            t.final_outcome = Some(outcome.to_string());
        }
    }

    /// Generate timing report for the last N opportunities
    pub fn report(&self, last_n: usize) -> String {
        let timings = self.timings.read();
        let mut entries: Vec<_> = timings.values().collect();
        entries.sort_by_key(|e| e.detected_at);
        let recent: Vec<_> = entries.iter().rev().take(last_n).cloned().collect();

        let mut report = String::new();
        report.push_str(&format!("╔══════════════════════════════════════════════════════════════════╗\n"));
        report.push_str(&format!("║         TIMING ANALYTICS - Last {} Opportunities              ║\n", recent.len()));
        report.push_str(&format!("╠══════════════════════════════════════════════════════════════════╣\n"));

        let mut total_latency = 0i64;
        let mut total_eth_call = 0i64;
        let mut count = 0usize;
        let mut outcomes: HashMap<String, usize> = HashMap::new();

        for t in &recent {
            let latency = t.total_latency_ms();
            let eth_call = t.eth_call_duration_ms().unwrap_or(0);
            let outcome = t.final_outcome.as_deref().unwrap_or("pending");

            report.push_str(&format!(
                "║ {:25} ${:>6.2} | {:>4}ms latency (eth_call={:>3}ms) → {} ║\n",
                format!("{}..{}", &t.opp_id[..8], &t.strategy[..6]),
                t.profit_usd,
                latency,
                eth_call,
                outcome
            ));

            total_latency += latency;
            if eth_call > 0 {
                total_eth_call += eth_call;
            }
            count += 1;
            *outcomes.entry(outcome.to_string()).or_insert(0) += 1;
        }

        if count > 0 {
            report.push_str(&format!("╠══════════════════════════════════════════════════════════════════╣\n"));
            report.push_str(&format!("║  Avg latency: {}ms  |  Avg eth_call: {}ms                    ║\n",
                total_latency / count as i64,
                if total_eth_call > 0 { total_eth_call / count as i64 } else { 0 }
            ));
            report.push_str(&format!("║  Outcomes: {:?}                                                 ║\n", outcomes));
        }

        report.push_str(&format!("╚══════════════════════════════════════════════════════════════════╝\n"));
        report
    }
}
