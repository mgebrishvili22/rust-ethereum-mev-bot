#![allow(dead_code)]

/// Phase 1 â€” KPI Dashboard
/// End-to-end funnel tracking: signal â†’ sim_pass â†’ broadcast_ok â†’ included â†’ realized_pnl
/// Reports conversion rates every 25 blocks and saves daily JSON to data/kpi_YYYY-MM-DD.json

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;
use tracing::info;
use serde::Serialize;

// â”€â”€â”€ Miss reasons â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

#[derive(Debug, Clone, Copy)]
pub enum MissReason {
    /// eth_call confirmed opportunity is dead (stale reserves)
    StaleReject,
    /// Gas cost >= profit (filtered before broadcast)
    GasUnprofitable,
    /// execute() returned an error (signing, nonce, etc.)
    ExecFail,
    /// All relays/builders rejected the bundle
    BuilderReject,
    /// Bundle was included on-chain but REVERTED
    IncludedReverted,
    /// Bundle expired without inclusion (> target+3 blocks)
    Expired,
    /// Non-competitive fee (priority fee too low)
    NonCompetitiveFee,
}

// â”€â”€â”€ Serializable snapshot â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

#[derive(Debug, Serialize)]
pub struct KpiSnapshot {
    pub block: u64,
    pub timestamp_utc: u64,
    // Funnel counts
    pub signals: u64,
    pub exec_ok: u64,
    pub broadcast_ok: u64,
    pub broadcast_fail: u64,
    pub included: u64,
    pub included_reverted: u64,
    // Conversion rates %
    pub signal_to_exec_pct: f64,
    pub exec_to_broadcast_pct: f64,
    pub broadcast_to_incl_pct: f64,
    pub overall_inclusion_pct: f64,
    // Miss reasons
    pub miss_gas: u64,
    pub miss_stale: u64,
    pub miss_exec: u64,
    pub miss_builder: u64,
    pub miss_reverted: u64,
    pub miss_expired: u64,
    pub miss_fee: u64,
    // PnL
    pub estimated_pnl_usd: f64,
    pub realized_pnl_usd: f64,
    // Runtime
    pub blocks_observed: u64,
}

// â”€â”€â”€ KpiTracker â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

pub struct KpiTracker {
    // â”€â”€ Funnel stages â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
    /// Opportunities that passed gas check and entered execution
    pub signals: AtomicU64,
    /// execute_*() returned Ok(Some(_)) â€” bundle was signed + queued for broadcast
    pub exec_ok: AtomicU64,
    /// Broadcaster confirmed bundle delivered to relay
    pub broadcast_ok: AtomicU64,
    /// Broadcaster reported all relays rejected
    pub broadcast_fail: AtomicU64,
    /// On-chain receipt confirmed â€” bundle landed
    pub included: AtomicU64,
    /// On-chain receipt confirmed BUT tx reverted
    pub included_reverted: AtomicU64,

    // â”€â”€ Miss reasons â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
    pub miss_gas: AtomicU64,
    pub miss_stale: AtomicU64,
    pub miss_exec: AtomicU64,
    pub miss_builder: AtomicU64,
    pub miss_reverted: AtomicU64,
    pub miss_expired: AtomicU64,
    pub miss_fee: AtomicU64,

    // â”€â”€ PnL accumulator â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
    estimated_pnl_usd: Mutex<f64>,
    realized_pnl_usd: Mutex<f64>,

    // â”€â”€ Reporting state â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€
    last_report_block: AtomicU64,
    start_block: AtomicU64,
}

impl KpiTracker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            signals: AtomicU64::new(0),
            exec_ok: AtomicU64::new(0),
            broadcast_ok: AtomicU64::new(0),
            broadcast_fail: AtomicU64::new(0),
            included: AtomicU64::new(0),
            included_reverted: AtomicU64::new(0),
            miss_gas: AtomicU64::new(0),
            miss_stale: AtomicU64::new(0),
            miss_exec: AtomicU64::new(0),
            miss_builder: AtomicU64::new(0),
            miss_reverted: AtomicU64::new(0),
            miss_expired: AtomicU64::new(0),
            miss_fee: AtomicU64::new(0),
            estimated_pnl_usd: Mutex::new(0.0),
            realized_pnl_usd: Mutex::new(0.0),
            last_report_block: AtomicU64::new(0),
            start_block: AtomicU64::new(0),
        })
    }

    // â”€â”€ Record events â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

    /// Called when an opportunity passes gas check and enters execution path
    pub async fn record_signal(&self, estimated_usd: f64) {
        self.signals.fetch_add(1, Ordering::Relaxed);
        let mut est = self.estimated_pnl_usd.lock().await;
        *est += estimated_usd;
    }

    /// Called when execute_*() returns Ok(Some(_)) â€” tx signed + broadcast queued
    pub fn record_exec_ok(&self) {
        self.exec_ok.fetch_add(1, Ordering::Relaxed);
    }

    /// Called when relay/builder accepts the bundle
    pub fn record_broadcast_ok(&self) {
        self.broadcast_ok.fetch_add(1, Ordering::Relaxed);
    }

    /// Called when all relays/builders reject the bundle
    pub fn record_broadcast_fail(&self) {
        self.broadcast_fail.fetch_add(1, Ordering::Relaxed);
        self.miss_builder.fetch_add(1, Ordering::Relaxed);
    }

    /// Called when bundle lands on-chain (receipt confirmed)
    pub async fn record_included(&self, realized_usd: f64) {
        self.included.fetch_add(1, Ordering::Relaxed);
        let mut real = self.realized_pnl_usd.lock().await;
        *real += realized_usd;
    }

    /// Called when bundle is included on-chain but REVERTED
    pub fn record_included_reverted(&self) {
        self.included_reverted.fetch_add(1, Ordering::Relaxed);
        self.miss_reverted.fetch_add(1, Ordering::Relaxed);
    }

    /// Called when bundle expires without inclusion
    pub fn record_expired(&self) {
        self.miss_expired.fetch_add(1, Ordering::Relaxed);
    }

    /// Called for missed opportunities with a specific reason
    pub fn record_miss(&self, reason: MissReason) {
        match reason {
            MissReason::StaleReject => { self.miss_stale.fetch_add(1, Ordering::Relaxed); }
            MissReason::GasUnprofitable => { self.miss_gas.fetch_add(1, Ordering::Relaxed); }
            MissReason::ExecFail => { self.miss_exec.fetch_add(1, Ordering::Relaxed); }
            MissReason::BuilderReject => { self.miss_builder.fetch_add(1, Ordering::Relaxed); }
            MissReason::IncludedReverted => { self.miss_reverted.fetch_add(1, Ordering::Relaxed); }
            MissReason::Expired => { self.miss_expired.fetch_add(1, Ordering::Relaxed); }
            MissReason::NonCompetitiveFee => { self.miss_fee.fetch_add(1, Ordering::Relaxed); }
        }
    }

    // â”€â”€ Reporting â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

    /// Call on every NewBlock â€” prints and saves every 25 blocks
    pub async fn maybe_report(&self, block_number: u64) {
        // Set start_block on first call
        if self.start_block.load(Ordering::Relaxed) == 0 {
            self.start_block.store(block_number, Ordering::Relaxed);
        }

        let last = self.last_report_block.load(Ordering::Relaxed);
        if block_number < last + 25 {
            return;
        }
        self.last_report_block.store(block_number, Ordering::Relaxed);
        self.print_report(block_number).await;
    }

    pub async fn print_report(&self, block_number: u64) {
        let snap = self.snapshot(block_number).await;

        let miss_total = snap.miss_gas + snap.miss_stale + snap.miss_exec
            + snap.miss_builder + snap.miss_reverted + snap.miss_expired + snap.miss_fee;

        info!("â•”â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•—");
        info!("â•‘         KPI REPORT  block {:>10}              â•‘", block_number);
        info!("â• â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•£");
        info!("â•‘  FUNNEL (blocks observed: {:>6})                â•‘", snap.blocks_observed);
        info!("â•‘  â”Œ signal_found  : {:>5}                        â•‘", snap.signals);
        info!("â•‘  â”œ exec_ok       : {:>5}   ({:.0}% of signals)  â•‘",
            snap.exec_ok, snap.signal_to_exec_pct);
        info!("â•‘  â”œ broadcast_ok  : {:>5}   ({:.0}% of exec_ok)  â•‘",
            snap.broadcast_ok, snap.exec_to_broadcast_pct);
        info!("â•‘  â”” included      : {:>5}   ({:.0}% of broadcast)â•‘",
            snap.included, snap.broadcast_to_incl_pct);
        info!("â•‘  OVERALL inclusion rate:    {:.1}%               â•‘", snap.overall_inclusion_pct);
        info!("â•‘  broadcast_fail  : {:>5}                        â•‘", snap.broadcast_fail);
        info!("â•‘  incl+reverted   : {:>5}                        â•‘", snap.included_reverted);
        info!("â• â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•£");
        if miss_total > 0 {
            info!("â•‘  MISS REASONS (total {:>5}):                    â•‘", miss_total);
            if snap.miss_gas > 0 {
                info!("â•‘   gas unprofitable : {:>5}  ({:.0}%)            â•‘",
                    snap.miss_gas, pct(snap.miss_gas, miss_total));
            }
            if snap.miss_stale > 0 {
                info!("â•‘   stale reject     : {:>5}  ({:.0}%)            â•‘",
                    snap.miss_stale, pct(snap.miss_stale, miss_total));
            }
            if snap.miss_exec > 0 {
                info!("â•‘   exec failure     : {:>5}  ({:.0}%)            â•‘",
                    snap.miss_exec, pct(snap.miss_exec, miss_total));
            }
            if snap.miss_builder > 0 {
                info!("â•‘   builder reject   : {:>5}  ({:.0}%)            â•‘",
                    snap.miss_builder, pct(snap.miss_builder, miss_total));
            }
            if snap.miss_reverted > 0 {
                info!("â•‘   on-chain revert  : {:>5}  ({:.0}%)            â•‘",
                    snap.miss_reverted, pct(snap.miss_reverted, miss_total));
            }
            if snap.miss_expired > 0 {
                info!("â•‘   expired          : {:>5}  ({:.0}%)            â•‘",
                    snap.miss_expired, pct(snap.miss_expired, miss_total));
            }
            if snap.miss_fee > 0 {
                info!("â•‘   non-competitive  : {:>5}  ({:.0}%)            â•‘",
                    snap.miss_fee, pct(snap.miss_fee, miss_total));
            }
        } else {
            info!("â•‘  MISS REASONS: (none yet)                      â•‘");
        }
        info!("â• â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•£");
        info!("â•‘  Estimated PnL  : ${:.4}                       â•‘", snap.estimated_pnl_usd);
        info!("â•‘  Realized PnL   : ${:.4}  (on-chain)           â•‘", snap.realized_pnl_usd);
        info!("â•šâ•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•â•");

        self.save_snapshot(&snap).await;
    }

    pub async fn snapshot(&self, block_number: u64) -> KpiSnapshot {
        let signals = self.signals.load(Ordering::Relaxed);
        let exec_ok = self.exec_ok.load(Ordering::Relaxed);
        let broadcast_ok = self.broadcast_ok.load(Ordering::Relaxed);
        let broadcast_fail = self.broadcast_fail.load(Ordering::Relaxed);
        let included = self.included.load(Ordering::Relaxed);
        let included_reverted = self.included_reverted.load(Ordering::Relaxed);
        let start = self.start_block.load(Ordering::Relaxed);

        KpiSnapshot {
            block: block_number,
            timestamp_utc: now_secs(),
            signals,
            exec_ok,
            broadcast_ok,
            broadcast_fail,
            included,
            included_reverted,
            signal_to_exec_pct: pct(exec_ok, signals),
            exec_to_broadcast_pct: pct(broadcast_ok, exec_ok),
            broadcast_to_incl_pct: pct(included, broadcast_ok),
            overall_inclusion_pct: pct(included, signals),
            miss_gas: self.miss_gas.load(Ordering::Relaxed),
            miss_stale: self.miss_stale.load(Ordering::Relaxed),
            miss_exec: self.miss_exec.load(Ordering::Relaxed),
            miss_builder: self.miss_builder.load(Ordering::Relaxed),
            miss_reverted: self.miss_reverted.load(Ordering::Relaxed),
            miss_expired: self.miss_expired.load(Ordering::Relaxed),
            miss_fee: self.miss_fee.load(Ordering::Relaxed),
            estimated_pnl_usd: *self.estimated_pnl_usd.lock().await,
            realized_pnl_usd: *self.realized_pnl_usd.lock().await,
            blocks_observed: block_number.saturating_sub(start),
        }
    }

    async fn save_snapshot(&self, snap: &KpiSnapshot) {
        let date = {
            let now = chrono::Local::now();
            now.format("%Y-%m-%d").to_string()
        };
        let path = format!("data/kpi_{}.json", date);
        match serde_json::to_string_pretty(snap) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&path, json) {
                    tracing::warn!("[KPI] Failed to write {}: {}", path, e);
                } else {
                    tracing::debug!("[KPI] Saved to {}", path);
                }
            }
            Err(e) => tracing::warn!("[KPI] Serialization failed: {}", e),
        }
    }
}

// â”€â”€â”€ Helpers â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

fn pct(n: u64, d: u64) -> f64 {
    if d == 0 { 0.0 } else { n as f64 / d as f64 * 100.0 }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
