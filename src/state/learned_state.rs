//! Persistent Learned State
//!
//! Saves hot tokens, blacklisted pools, learned paths, and competitor patterns
//! to disk so the bot retains knowledge across restarts.
//!
//! File layout (all in data/ directory):
//!   learned_state.json    - Hot tokens, blacklisted pools, learned paths (~50KB)
//!   competitor_pools.json - Pools seen in competitor txs (~100KB)
//!   pool_scores.json      - Pool profitability scores (~200KB)

use alloy::primitives::Address;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::path::Path;
use tracing::{info, warn};

const DATA_DIR: &str = "./data";

// ============================================================================
// Serializable State Snapshots
// ============================================================================

/// Main learned state file
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct LearnedStateSnapshot {
    pub version: u32,
    pub saved_at: u64,
    pub blacklisted_pools: HashMap<String, u32>,       // pool_addr -> failure_count
    pub hot_tokens: HashMap<String, HotTokenRecord>,    // token_addr -> record
    pub learned_paths: Vec<LearnedPathRecord>,           // frequent swap paths
    pub pool_scores: HashMap<String, PoolScoreRecord>,   // pool_addr -> score
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotTokenRecord {
    pub count: u64,
    pub discovered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearnedPathRecord {
    pub token_in: String,
    pub token_out: String,
    pub path: Vec<String>,
    pub frequency: u64,
    pub avg_profit_usd: f64,
}

/// Per-pool profitability tracking
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoolScoreRecord {
    pub times_evaluated: u64,
    pub times_profitable: u64,
    pub total_profit_usd: f64,
    pub avg_profit_usd: f64,
    pub last_profitable_block: u64,
    pub competitor_interest: f64,  // 0.0 - 1.0
}

/// Competitor mempool intelligence
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CompetitorSnapshot {
    pub version: u32,
    pub saved_at: u64,
    /// Router address -> (tx_count, pools_targeted)
    pub competitor_routers: HashMap<String, CompetitorRouterRecord>,
    /// Pool address -> times seen in competitor txs
    pub targeted_pools: HashMap<String, u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompetitorRouterRecord {
    pub tx_count: u64,
    pub first_seen_block: u64,
    pub last_seen_block: u64,
    pub pools_targeted: Vec<String>,
}

// ============================================================================
// Save / Load Functions
// ============================================================================

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn ensure_data_dir() -> Result<()> {
    fs::create_dir_all(DATA_DIR).context("Failed to create data directory")?;
    Ok(())
}

/// Atomic write: write to .tmp then rename
fn atomic_write<T: Serialize>(path: &str, data: &T) -> Result<()> {
    ensure_data_dir()?;
    let tmp = format!("{}.tmp", path);
    let file = File::create(&tmp).context("Create tmp file")?;
    let writer = BufWriter::new(file);
    serde_json::to_writer(writer, data).context("Serialize")?;
    fs::rename(&tmp, path).context("Atomic rename")?;
    Ok(())
}

fn load_json<T: for<'de> Deserialize<'de>>(path: &str) -> Result<Option<T>> {
    if !Path::new(path).exists() {
        return Ok(None);
    }
    let file = File::open(path).context("Open file")?;
    let reader = BufReader::new(file);
    let data = serde_json::from_reader(reader).context("Deserialize")?;
    Ok(Some(data))
}

// ============================================================================
// State Integration
// ============================================================================

impl crate::state::State {
    /// Save learned state to disk (call every N blocks)
    pub fn save_learned_state(&self) -> Result<()> {
        let start = std::time::Instant::now();

        // 1. Blacklisted pools
        let mut blacklisted = HashMap::new();
        for entry in self.blacklisted_pools.iter() {
            blacklisted.insert(format!("{:?}", entry.key()), *entry.value());
        }

        // 2. Hot tokens (only ones with count >= 3)
        let mut hot = HashMap::new();
        for entry in self.hot_tokens.iter() {
            if entry.count >= 3 {
                hot.insert(
                    format!("{:?}", entry.key()),
                    HotTokenRecord {
                        count: entry.count,
                        discovered: entry.discovered,
                    },
                );
            }
        }

        // 3. Learned paths (only frequent ones: >= 3)
        let mut paths = Vec::new();
        for entry in self.learned_paths.iter() {
            let sp = entry.value();
            if sp.frequency >= 3 {
                paths.push(LearnedPathRecord {
                    token_in: format!("{:?}", entry.key().0),
                    token_out: format!("{:?}", entry.key().1),
                    path: sp.path.iter().map(|a| format!("{:?}", a)).collect(),
                    frequency: sp.frequency,
                    avg_profit_usd: sp.avg_profit_usd,
                });
            }
        }

        let snapshot = LearnedStateSnapshot {
            version: 1,
            saved_at: now_secs(),
            blacklisted_pools: blacklisted,
            hot_tokens: hot,
            learned_paths: paths,
            pool_scores: HashMap::new(), // Filled by caller if needed
        };

        atomic_write(&format!("{}/learned_state.json", DATA_DIR), &snapshot)?;

        let elapsed = start.elapsed();
        info!(
            "[PERSIST] Saved learned state: {} blacklisted, {} hot tokens, {} paths ({:?})",
            snapshot.blacklisted_pools.len(),
            snapshot.hot_tokens.len(),
            snapshot.learned_paths.len(),
            elapsed
        );
        Ok(())
    }

    /// Load learned state from disk on startup
    pub fn load_learned_state(&self) -> Result<()> {
        let path = format!("{}/learned_state.json", DATA_DIR);

        let snapshot: LearnedStateSnapshot = match load_json(&path)? {
            Some(s) => s,
            None => {
                info!("[PERSIST] No learned state file found - starting fresh");
                return Ok(());
            }
        };

        let age_secs = now_secs().saturating_sub(snapshot.saved_at);
        let age_str = if age_secs < 3600 {
            format!("{}m", age_secs / 60)
        } else {
            format!("{}h", age_secs / 3600)
        };

        // Restore blacklisted pools
        let mut bl_count = 0u32;
        for (addr_str, count) in &snapshot.blacklisted_pools {
            if let Ok(addr) = addr_str.parse::<Address>() {
                self.blacklisted_pools.insert(addr, *count);
                bl_count += 1;
            }
        }

        // Restore hot tokens
        let mut ht_count = 0u32;
        for (addr_str, record) in &snapshot.hot_tokens {
            if let Ok(addr) = addr_str.parse::<Address>() {
                self.hot_tokens.insert(addr, crate::state::HotTokenData {
                    count: record.count,
                    first_seen: std::time::Instant::now(),
                    last_seen: std::time::Instant::now(),
                    discovered: record.discovered,
                });
                ht_count += 1;
            }
        }

        // Restore learned paths
        let mut lp_count = 0u32;
        for rec in &snapshot.learned_paths {
            let token_in: Result<Address, _> = rec.token_in.parse();
            let token_out: Result<Address, _> = rec.token_out.parse();
            if let (Ok(tin), Ok(tout)) = (token_in, token_out) {
                let path_addrs: Vec<Address> = rec.path.iter()
                    .filter_map(|s| s.parse::<Address>().ok())
                    .collect();
                if path_addrs.len() >= 2 {
                    self.learned_paths.insert(
                        (tin, tout),
                        crate::state::SwapPath {
                            path: path_addrs,
                            frequency: rec.frequency,
                            last_seen: std::time::Instant::now(),
                            avg_profit_usd: rec.avg_profit_usd,
                        },
                    );
                    lp_count += 1;
                }
            }
        }

        info!(
            "[PERSIST] Restored learned state (age: {}): {} blacklisted, {} hot tokens, {} paths",
            age_str, bl_count, ht_count, lp_count
        );
        Ok(())
    }

    /// Save competitor intelligence to disk
    pub fn save_competitor_intel(&self, intel: &CompetitorSnapshot) -> Result<()> {
        atomic_write(&format!("{}/competitor_pools.json", DATA_DIR), intel)?;
        info!(
            "[PERSIST] Saved competitor intel: {} routers, {} targeted pools",
            intel.competitor_routers.len(),
            intel.targeted_pools.len()
        );
        Ok(())
    }

    /// Load competitor intelligence from disk
    pub fn load_competitor_intel(&self) -> Result<Option<CompetitorSnapshot>> {
        load_json(&format!("{}/competitor_pools.json", DATA_DIR))
    }
}

// ============================================================================
// Periodic Auto-Saver (runs in background)
// ============================================================================

/// Start background task that saves learned state every N blocks
pub fn start_periodic_saver(
    state: std::sync::Arc<crate::state::State>,
    save_interval_blocks: u64,
) -> tokio::sync::mpsc::Sender<u64> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(16);

    tokio::spawn(async move {
        let mut last_save_block = 0u64;

        while let Some(block_number) = rx.recv().await {
            if block_number >= last_save_block + save_interval_blocks {
                last_save_block = block_number;
                if let Err(e) = state.save_learned_state() {
                    warn!("[PERSIST] Failed to save learned state: {}", e);
                }
            }
        }
        // Channel closed = bot shutting down, final save
        info!("[PERSIST] Shutdown: final save...");
        if let Err(e) = state.save_learned_state() {
            warn!("[PERSIST] Final save failed: {}", e);
        }
    });

    tx
}
