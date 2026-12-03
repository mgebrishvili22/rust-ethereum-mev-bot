//! Full Persistence Module
//!
//! Comprehensive save/load for ALL bot learning components.
//! Each component saves to its own JSON file in data/ directory.
//! Atomic writes (.tmp + rename) prevent corruption.
//!
//! Files:
//!   data/memory_bank.json        - Token/pool/pattern memories
//!   data/mev_learner.json        - Execution outcomes + calibrated parameters
//!   data/relay_reputation.json   - Per-relay success/fail/latency stats
//!   data/tax_checker.json        - Toxic/verified token lists
//!   data/behavior_learner.json   - Behavior patterns + actor profiles
//!   data/competitor_tracker.json - Competitor bots + patterns + win/loss
//!   data/competitor_intel.json   - Known bots + profitable txs + lessons
//!   data/dry_run_learner.json    - Insights + per-pool learnings
//!   data/mental_map.json         - Ecosystem graph (nodes, edges, routes)
//!   data/profit_strategist.json  - Auto-generated strategies + results
//!   data/toxic_flow.json         - Trader toxicity profiles
//!   data/token_blacklist.json    - Token risk assessments + blacklist
//!   data/super_brain.json        - Brain decisions + market conditions

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::path::Path;
use tracing::{debug, info, warn};
use alloy::primitives::Address;

const DATA_DIR: &str = "./data";

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn ensure_data_dir() -> Result<()> {
    fs::create_dir_all(DATA_DIR).context("Create data dir")?;
    Ok(())
}

fn atomic_write<T: Serialize>(path: &str, data: &T) -> Result<()> {
    ensure_data_dir()?;
    let tmp = format!("{}.tmp", path);
    let file = File::create(&tmp).context("Create tmp")?;
    let writer = BufWriter::new(file);
    serde_json::to_writer(writer, data).context("Serialize")?;
    fs::rename(&tmp, path).context("Atomic rename")?;
    Ok(())
}

fn load_json<T: for<'de> Deserialize<'de>>(path: &str) -> Result<Option<T>> {
    if !Path::new(path).exists() {
        return Ok(None);
    }
    let file = File::open(path).context("Open")?;
    let reader = BufReader::new(file);
    let data = serde_json::from_reader(reader).context("Deserialize")?;
    Ok(Some(data))
}

// ============================================================================
// 1. Memory Bank Persistence
// ============================================================================

use crate::strategies::memory_bank::{MemoryBank, TokenMemory, PoolMemory, PatternMemory};

#[derive(Serialize, Deserialize, Default)]
pub struct MemoryBankSnapshot {
    pub version: u32,
    pub saved_at: u64,
    pub tokens: HashMap<Address, TokenMemory>,
    pub pools: HashMap<Address, PoolMemory>,
    pub patterns: HashMap<String, PatternMemory>,
    pub blacklist: Vec<Address>,
    pub whitelist: Vec<Address>,
    pub good_pairs: Vec<(Address, Address)>,
    pub bad_pairs: Vec<(Address, Address)>,
}

pub async fn save_memory_bank(bank: &MemoryBank) -> Result<()> {
    let tokens = bank.tokens.read().await.clone();
    let pools = bank.pools.read().await.clone();
    let patterns = bank.patterns.read().await.clone();
    let bl: Vec<_> = bank.blacklist.read().await.iter().cloned().collect();
    let wl: Vec<_> = bank.whitelist.read().await.iter().cloned().collect();
    let gp: Vec<_> = bank.good_pairs.read().await.iter().cloned().collect();
    let bp: Vec<_> = bank.bad_pairs.read().await.iter().cloned().collect();

    let snap = MemoryBankSnapshot {
        version: 1, saved_at: now_secs(),
        tokens, pools, patterns,
        blacklist: bl, whitelist: wl, good_pairs: gp, bad_pairs: bp,
    };
    atomic_write(&format!("{}/memory_bank.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Memory bank: {} tokens, {} pools, {} patterns",
          snap.tokens.len(), snap.pools.len(), snap.patterns.len());
    Ok(())
}

pub async fn load_memory_bank(bank: &MemoryBank) -> Result<()> {
    let snap: MemoryBankSnapshot = match load_json(&format!("{}/memory_bank.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No memory_bank.json - starting fresh"); return Ok(()); }
    };
    *bank.tokens.write().await = snap.tokens;
    *bank.pools.write().await = snap.pools;
    *bank.patterns.write().await = snap.patterns;
    *bank.blacklist.write().await = snap.blacklist.into_iter().collect();
    *bank.whitelist.write().await = snap.whitelist.into_iter().collect();
    *bank.good_pairs.write().await = snap.good_pairs.into_iter().collect();
    *bank.bad_pairs.write().await = snap.bad_pairs.into_iter().collect();
    info!("[PERSIST] Restored memory bank (age: {}s)", now_secs().saturating_sub(snap.saved_at));
    Ok(())
}

// ============================================================================
// 2. MEV Learner Persistence
// ============================================================================

use crate::pricing::mev_learning::{MevLearner, ExecutionOutcome, LearnedParameters};

#[derive(Serialize, Deserialize, Default)]
pub struct MevLearnerSnapshot {
    pub version: u32,
    pub saved_at: u64,
    pub outcomes: Vec<ExecutionOutcome>,
    pub parameters: LearnedParameters,
}

pub fn save_mev_learner(learner: &MevLearner) -> Result<()> {
    let outcomes: Vec<_> = learner.outcomes.read().unwrap().iter().cloned().collect();
    let params = learner.parameters.read().unwrap().clone();
    let snap = MevLearnerSnapshot {
        version: 1, saved_at: now_secs(),
        outcomes, parameters: params,
    };
    atomic_write(&format!("{}/mev_learner.json", DATA_DIR), &snap)?;
    info!("[PERSIST] MEV learner: {} outcomes, base_success={:.3}",
          snap.outcomes.len(), snap.parameters.base_success);
    Ok(())
}

pub fn load_mev_learner(learner: &MevLearner) -> Result<()> {
    let snap: MevLearnerSnapshot = match load_json(&format!("{}/mev_learner.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No mev_learner.json - starting fresh"); return Ok(()); }
    };
    {
        let mut outcomes = learner.outcomes.write().unwrap();
        for o in snap.outcomes { outcomes.push_back(o); }
    }
    *learner.parameters.write().unwrap() = snap.parameters;
    info!("[PERSIST] Restored MEV learner (age: {}s)", now_secs().saturating_sub(snap.saved_at));
    Ok(())
}

// ============================================================================
// 3. Relay Reputation Persistence
// ============================================================================

use crate::executor::relay_reputation::{RelayReputationManager, RelayStats};

pub async fn save_relay_reputation(manager: &RelayReputationManager) -> Result<()> {
    let stats = manager.stats.read().clone();
    atomic_write(&format!("{}/relay_reputation.json", DATA_DIR), &stats)?;
    info!("[PERSIST] Relay reputation: {} relays tracked", stats.len());
    Ok(())
}

pub async fn load_relay_reputation(manager: &RelayReputationManager) -> Result<()> {
    let stats: HashMap<String, RelayStats> = match load_json(&format!("{}/relay_reputation.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No relay_reputation.json - starting fresh"); return Ok(()); }
    };
    *manager.stats.write() = stats;
    info!("[PERSIST] Restored relay reputation");
    Ok(())
}

// ============================================================================
// 4. Tax Checker Persistence (toxic/verified token sets)
// ============================================================================

use crate::simulator::tax_checker::TaxChecker;

#[derive(Serialize, Deserialize, Default)]
pub struct TaxCheckerSnapshot {
    pub version: u32,
    pub saved_at: u64,
    pub toxic_tokens: Vec<Address>,
    pub verified_tokens: Vec<Address>,
}

pub fn save_tax_checker(checker: &TaxChecker) -> Result<()> {
    let toxic: Vec<Address> = checker.toxic_tokens.iter().map(|r| *r.key()).collect();
    let verified: Vec<Address> = checker.verified_tokens.iter().map(|r| *r.key()).collect();
    let snap = TaxCheckerSnapshot {
        version: 1, saved_at: now_secs(),
        toxic_tokens: toxic, verified_tokens: verified,
    };
    atomic_write(&format!("{}/tax_checker.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Tax checker: {} toxic, {} verified",
          snap.toxic_tokens.len(), snap.verified_tokens.len());
    Ok(())
}

pub fn load_tax_checker(checker: &TaxChecker) -> Result<()> {
    let snap: TaxCheckerSnapshot = match load_json(&format!("{}/tax_checker.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No tax_checker.json - starting fresh"); return Ok(()); }
    };
    for addr in snap.toxic_tokens { checker.toxic_tokens.insert(addr); }
    for addr in snap.verified_tokens { checker.verified_tokens.insert(addr); }
    info!("[PERSIST] Restored tax checker (age: {}s)", now_secs().saturating_sub(snap.saved_at));
    Ok(())
}

// ============================================================================
// 5. Behavior Learner Persistence
// ============================================================================

use crate::strategies::behavior_learner::{BehaviorLearner, BehaviorType, LearnedBehavior, ActorProfile, ReactionOutcome};

pub async fn save_behavior_learner(bl: &BehaviorLearner) -> Result<()> {
    let learned = bl.learned.read().await.clone();
    let actors = bl.actor_patterns.read().await.clone();
    let reactions: Vec<_> = bl.reaction_outcomes.read().await.clone();

    #[derive(Serialize)]
    struct Snap { version: u32, saved_at: u64, learned: HashMap<BehaviorType, LearnedBehavior>, actors: HashMap<Address, ActorProfile>, reactions: Vec<ReactionOutcome> }

    let snap = Snap { version: 1, saved_at: now_secs(), learned, actors, reactions };
    atomic_write(&format!("{}/behavior_learner.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Behavior learner: {} behaviors, {} actors",
          snap.learned.len(), snap.actors.len());
    Ok(())
}

pub async fn load_behavior_learner(bl: &BehaviorLearner) -> Result<()> {
    #[derive(Deserialize)]
    struct Snap { learned: HashMap<BehaviorType, LearnedBehavior>, actors: HashMap<Address, ActorProfile>, reactions: Vec<ReactionOutcome>, #[serde(default)] saved_at: u64 }

    let snap: Snap = match load_json(&format!("{}/behavior_learner.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No behavior_learner.json - fresh"); return Ok(()); }
    };
    *bl.learned.write().await = snap.learned;
    *bl.actor_patterns.write().await = snap.actors;
    *bl.reaction_outcomes.write().await = snap.reactions;
    info!("[PERSIST] Restored behavior learner");
    Ok(())
}

// ============================================================================
// 6. Competitor Tracker Persistence
// ============================================================================

use crate::strategies::competitor_tracker::{CompetitorTracker, CompetitorBot, CompetitorPattern};

pub async fn save_competitor_tracker(ct: &CompetitorTracker) -> Result<()> {
    let bots = ct.bots.read().await.clone();
    let patterns = ct.patterns.read().await.clone();
    let record = ct.our_record.read().await.clone();

    #[derive(Serialize)]
    struct Snap { version: u32, saved_at: u64, bots: HashMap<Address, CompetitorBot>, patterns: HashMap<Address, Vec<CompetitorPattern>>, our_record: HashMap<Address, (u64, u64)> }

    let snap = Snap { version: 1, saved_at: now_secs(), bots, patterns, our_record: record };
    atomic_write(&format!("{}/competitor_tracker.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Competitor tracker: {} bots, {} patterned",
          snap.bots.len(), snap.patterns.len());
    Ok(())
}

pub async fn load_competitor_tracker(ct: &CompetitorTracker) -> Result<()> {
    #[derive(Deserialize)]
    struct Snap { bots: HashMap<Address, CompetitorBot>, patterns: HashMap<Address, Vec<CompetitorPattern>>, our_record: HashMap<Address, (u64, u64)>, #[serde(default)] saved_at: u64 }

    let snap: Snap = match load_json(&format!("{}/competitor_tracker.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No competitor_tracker.json - fresh"); return Ok(()); }
    };
    *ct.bots.write().await = snap.bots;
    *ct.patterns.write().await = snap.patterns;
    *ct.our_record.write().await = snap.our_record;
    info!("[PERSIST] Restored competitor tracker");
    Ok(())
}

// ============================================================================
// 7. Competitor Intel Persistence
// ============================================================================

use crate::strategies::competitor_intel::CompetitorIntel;

pub async fn save_competitor_intel(ci: &CompetitorIntel) -> Result<()> {
    let lessons = ci.lessons.read().await.clone();
    let profitable = ci.profitable_txs.read().await.clone();

    #[derive(Serialize)]
    struct Snap { version: u32, saved_at: u64, lessons: Vec<String>, profitable_count: usize }

    let snap = Snap { version: 1, saved_at: now_secs(), lessons, profitable_count: profitable.len() };
    atomic_write(&format!("{}/competitor_intel.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Competitor intel: {} lessons", snap.lessons.len());
    Ok(())
}

pub async fn load_competitor_intel(ci: &CompetitorIntel) -> Result<()> {
    #[derive(Deserialize)]
    struct Snap { lessons: Vec<String>, #[serde(default)] saved_at: u64 }

    let snap: Snap = match load_json(&format!("{}/competitor_intel.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No competitor_intel.json - fresh"); return Ok(()); }
    };
    *ci.lessons.write().await = snap.lessons;
    info!("[PERSIST] Restored competitor intel");
    Ok(())
}

// ============================================================================
// 8. Dry Run Learner Persistence
// ============================================================================

use crate::strategies::dry_run_learner::{DryRunLearner, InsightCategory, LearningInsight, PoolLearning};

pub async fn save_dry_run_learner(drl: &DryRunLearner) -> Result<()> {
    let insights = drl.insights.read().await.clone();
    let pool_learnings = drl.pool_learnings.read().await.clone();
    let accuracy = drl.accuracy_history.read().await.clone();

    #[derive(Serialize)]
    struct Snap { version: u32, saved_at: u64, insights: HashMap<InsightCategory, Vec<LearningInsight>>, pool_learnings: HashMap<Address, PoolLearning>, accuracy: Vec<f64> }

    let snap = Snap { version: 1, saved_at: now_secs(), insights, pool_learnings, accuracy };
    atomic_write(&format!("{}/dry_run_learner.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Dry-run learner: {} insight categories, {} pools",
          snap.insights.len(), snap.pool_learnings.len());
    Ok(())
}

pub async fn load_dry_run_learner(drl: &DryRunLearner) -> Result<()> {
    #[derive(Deserialize)]
    struct Snap { insights: HashMap<InsightCategory, Vec<LearningInsight>>, pool_learnings: HashMap<Address, PoolLearning>, accuracy: Vec<f64>, #[serde(default)] saved_at: u64 }

    let snap: Snap = match load_json(&format!("{}/dry_run_learner.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No dry_run_learner.json - fresh"); return Ok(()); }
    };
    *drl.insights.write().await = snap.insights;
    *drl.pool_learnings.write().await = snap.pool_learnings;
    *drl.accuracy_history.write().await = snap.accuracy;
    info!("[PERSIST] Restored dry-run learner");
    Ok(())
}

// ============================================================================
// 9. Mental Map Persistence
// ============================================================================

use crate::strategies::mental_map::{MentalMap, Node, Edge, GraphPath};

pub async fn save_mental_map(mm: &MentalMap) -> Result<()> {
    let nodes = mm.nodes.read().await.clone();
    let edges = mm.edges.read().await.clone();
    let routes = mm.arb_routes.read().await.clone();
    let hot: Vec<_> = mm.hot_zones.read().await.iter().cloned().collect();

    #[derive(Serialize)]
    struct Snap { version: u32, saved_at: u64, nodes: HashMap<Address, Node>, edges: HashMap<(Address, Address), Vec<Edge>>, routes: Vec<GraphPath>, hot_zones: Vec<Address> }

    let snap = Snap { version: 1, saved_at: now_secs(), nodes, edges, routes, hot_zones: hot };
    atomic_write(&format!("{}/mental_map.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Mental map: {} nodes, {} routes", snap.nodes.len(), snap.routes.len());
    Ok(())
}

pub async fn load_mental_map(mm: &MentalMap) -> Result<()> {
    #[derive(Deserialize)]
    struct Snap { nodes: HashMap<Address, Node>, edges: HashMap<(Address, Address), Vec<Edge>>, routes: Vec<GraphPath>, hot_zones: Vec<Address>, #[serde(default)] saved_at: u64 }

    let snap: Snap = match load_json(&format!("{}/mental_map.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No mental_map.json - fresh"); return Ok(()); }
    };
    *mm.nodes.write().await = snap.nodes;
    *mm.edges.write().await = snap.edges;
    *mm.arb_routes.write().await = snap.routes;
    *mm.hot_zones.write().await = snap.hot_zones.into_iter().collect();
    info!("[PERSIST] Restored mental map");
    Ok(())
}

// ============================================================================
// 10. Profit Strategist Persistence
// ============================================================================

use crate::strategies::profit_strategist::{ProfitStrategist, GeneratedStrategy, StrategyResult, StrategyKind};

pub async fn save_profit_strategist(ps: &ProfitStrategist) -> Result<()> {
    let strategies = ps.strategies.read().await.clone();
    let results = ps.results.read().await.clone();
    let best = ps.best_by_kind.read().await.clone();
    let next_id = *ps.next_id.read().await;

    #[derive(Serialize)]
    struct Snap { version: u32, saved_at: u64, strategies: HashMap<u64, GeneratedStrategy>, results: Vec<StrategyResult>, best_by_kind: HashMap<StrategyKind, u64>, next_id: u64 }

    let snap = Snap { version: 1, saved_at: now_secs(), strategies, results, best_by_kind: best, next_id };
    atomic_write(&format!("{}/profit_strategist.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Profit strategist: {} strategies, {} results",
          snap.strategies.len(), snap.results.len());
    Ok(())
}

pub async fn load_profit_strategist(ps: &ProfitStrategist) -> Result<()> {
    #[derive(Deserialize)]
    struct Snap { strategies: HashMap<u64, GeneratedStrategy>, results: Vec<StrategyResult>, best_by_kind: HashMap<StrategyKind, u64>, next_id: u64, #[serde(default)] saved_at: u64 }

    let snap: Snap = match load_json(&format!("{}/profit_strategist.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No profit_strategist.json - fresh"); return Ok(()); }
    };
    *ps.strategies.write().await = snap.strategies;
    *ps.results.write().await = snap.results;
    *ps.best_by_kind.write().await = snap.best_by_kind;
    *ps.next_id.write().await = snap.next_id;
    info!("[PERSIST] Restored profit strategist");
    Ok(())
}

// ============================================================================
// 11. Toxic Flow Detector Persistence
// ============================================================================

use crate::collector::toxic_flow::{ToxicFlowDetector, TraderProfile};

pub async fn save_toxic_flow(tfd: &ToxicFlowDetector) -> Result<()> {
    let profiles = tfd.profiles.read().await.clone();
    let bots: Vec<_> = tfd.known_bots.read().await.clone();

    #[derive(Serialize)]
    struct Snap { version: u32, saved_at: u64, profiles: HashMap<Address, TraderProfile>, known_bots: Vec<Address> }

    let snap = Snap { version: 1, saved_at: now_secs(), profiles, known_bots: bots };
    atomic_write(&format!("{}/toxic_flow.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Toxic flow: {} profiles, {} known bots",
          snap.profiles.len(), snap.known_bots.len());
    Ok(())
}

pub async fn load_toxic_flow(tfd: &ToxicFlowDetector) -> Result<()> {
    #[derive(Deserialize)]
    struct Snap { profiles: HashMap<Address, TraderProfile>, known_bots: Vec<Address>, #[serde(default)] saved_at: u64 }

    let snap: Snap = match load_json(&format!("{}/toxic_flow.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No toxic_flow.json - fresh"); return Ok(()); }
    };
    *tfd.profiles.write().await = snap.profiles;
    *tfd.known_bots.write().await = snap.known_bots;
    info!("[PERSIST] Restored toxic flow detector");
    Ok(())
}

// ============================================================================
// 12. Token Blacklist Persistence
// ============================================================================

use crate::strategies::token_blacklist::{TokenBlacklistManager, TokenRisk, BlacklistStats};

pub async fn save_token_blacklist(tbm: &TokenBlacklistManager) -> Result<()> {
    let bl: Vec<_> = tbm.blacklist.read().await.iter().cloned().collect();
    let wl: Vec<_> = tbm.whitelist.read().await.iter().cloned().collect();
    let risks = tbm.risks.read().await.clone();
    let stats = tbm.stats.read().await.clone();

    #[derive(Serialize)]
    struct Snap { version: u32, saved_at: u64, blacklist: Vec<Address>, whitelist: Vec<Address>, risks: HashMap<Address, TokenRisk>, stats: BlacklistStats }

    let snap = Snap { version: 1, saved_at: now_secs(), blacklist: bl, whitelist: wl, risks, stats };
    atomic_write(&format!("{}/token_blacklist.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Token blacklist: {} banned, {} safe, {} assessed",
          snap.blacklist.len(), snap.whitelist.len(), snap.risks.len());
    Ok(())
}

pub async fn load_token_blacklist(tbm: &TokenBlacklistManager) -> Result<()> {
    #[derive(Deserialize)]
    struct Snap { blacklist: Vec<Address>, whitelist: Vec<Address>, risks: HashMap<Address, TokenRisk>, stats: BlacklistStats, #[serde(default)] saved_at: u64 }

    let snap: Snap = match load_json(&format!("{}/token_blacklist.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No token_blacklist.json - fresh"); return Ok(()); }
    };
    *tbm.blacklist.write().await = snap.blacklist.into_iter().collect();
    *tbm.whitelist.write().await = snap.whitelist.into_iter().collect();
    *tbm.risks.write().await = snap.risks;
    *tbm.stats.write().await = snap.stats;
    info!("[PERSIST] Restored token blacklist");
    Ok(())
}

// ============================================================================
// 13. Super Brain Persistence
// ============================================================================

use crate::strategies::super_brain::{SuperBrain, BrainDecision, MarketConditions};

pub async fn save_super_brain(sb: &SuperBrain) -> Result<()> {
    let decisions = sb.decisions.read().await.clone();
    let market = sb.market.read().await.clone();
    let cycles = *sb.learning_cycles.read().await;
    let profit = *sb.total_profit.read().await;

    #[derive(Serialize)]
    struct Snap { version: u32, saved_at: u64, decisions: Vec<(BrainDecision, bool)>, market: MarketConditions, learning_cycles: u64, total_profit: i128 }

    let snap = Snap { version: 1, saved_at: now_secs(), decisions, market, learning_cycles: cycles, total_profit: profit };
    atomic_write(&format!("{}/super_brain.json", DATA_DIR), &snap)?;
    info!("[PERSIST] Super brain: {} decisions, {} cycles, total_profit={}",
          snap.decisions.len(), snap.learning_cycles, snap.total_profit);
    Ok(())
}

pub async fn load_super_brain(sb: &SuperBrain) -> Result<()> {
    #[derive(Deserialize)]
    struct Snap { decisions: Vec<(BrainDecision, bool)>, market: MarketConditions, learning_cycles: u64, total_profit: i128, #[serde(default)] saved_at: u64 }

    let snap: Snap = match load_json(&format!("{}/super_brain.json", DATA_DIR))? {
        Some(s) => s, None => { info!("[PERSIST] No super_brain.json - fresh"); return Ok(()); }
    };
    *sb.decisions.write().await = snap.decisions;
    *sb.market.write().await = snap.market;
    *sb.learning_cycles.write().await = snap.learning_cycles;
    *sb.total_profit.write().await = snap.total_profit;
    info!("[PERSIST] Restored super brain");
    Ok(())
}

// ============================================================================
// Master Context: Holds references to all components for batch save/load
// ============================================================================

pub struct PersistenceContext {
    pub memory_bank: std::sync::Arc<MemoryBank>,
    pub mev_learner: std::sync::Arc<MevLearner>,
    pub relay_reputation: std::sync::Arc<RelayReputationManager>,
    pub tax_checker: std::sync::Arc<TaxChecker>,
    pub behavior_learner: std::sync::Arc<BehaviorLearner>,
    pub competitor_tracker: std::sync::Arc<CompetitorTracker>,
    pub competitor_intel: std::sync::Arc<CompetitorIntel>,
    pub dry_run_learner: std::sync::Arc<DryRunLearner>,
    pub mental_map: std::sync::Arc<MentalMap>,
    pub profit_strategist: std::sync::Arc<ProfitStrategist>,
    pub toxic_flow: std::sync::Arc<ToxicFlowDetector>,
    pub token_blacklist: std::sync::Arc<TokenBlacklistManager>,
    pub super_brain: std::sync::Arc<SuperBrain>,
}

impl PersistenceContext {
    /// Save ALL components to disk (called periodically + on shutdown)
    pub async fn save_all(&self) -> Result<()> {
        let start = std::time::Instant::now();
        let mut errors = 0u32;

        macro_rules! try_save {
            ($name:expr, $call:expr) => {
                if let Err(e) = $call {
                    warn!("[PERSIST] Failed to save {}: {}", $name, e);
                    errors += 1;
                }
            };
        }

        try_save!("memory_bank", save_memory_bank(&self.memory_bank).await);
        try_save!("mev_learner", save_mev_learner(&self.mev_learner));
        try_save!("relay_reputation", save_relay_reputation(&self.relay_reputation).await);
        try_save!("tax_checker", save_tax_checker(&self.tax_checker));
        try_save!("behavior_learner", save_behavior_learner(&self.behavior_learner).await);
        try_save!("competitor_tracker", save_competitor_tracker(&self.competitor_tracker).await);
        try_save!("competitor_intel", save_competitor_intel(&self.competitor_intel).await);
        try_save!("dry_run_learner", save_dry_run_learner(&self.dry_run_learner).await);
        try_save!("mental_map", save_mental_map(&self.mental_map).await);
        try_save!("profit_strategist", save_profit_strategist(&self.profit_strategist).await);
        try_save!("toxic_flow", save_toxic_flow(&self.toxic_flow).await);
        try_save!("token_blacklist", save_token_blacklist(&self.token_blacklist).await);
        try_save!("super_brain", save_super_brain(&self.super_brain).await);

        let elapsed = start.elapsed();
        if errors == 0 {
            info!("[PERSIST] All 13 components saved successfully ({:?})", elapsed);
        } else {
            warn!("[PERSIST] Saved with {} errors ({:?})", errors, elapsed);
        }
        Ok(())
    }

    /// Load ALL components from disk (called on startup)
    pub async fn load_all(&self) -> Result<()> {
        let start = std::time::Instant::now();
        let mut loaded = 0u32;

        macro_rules! try_load {
            ($name:expr, $call:expr) => {
                match $call {
                    Ok(()) => { loaded += 1; },
                    Err(e) => { warn!("[PERSIST] Failed to load {}: {}", $name, e); }
                }
            };
        }

        try_load!("memory_bank", load_memory_bank(&self.memory_bank).await);
        try_load!("mev_learner", load_mev_learner(&self.mev_learner));
        try_load!("relay_reputation", load_relay_reputation(&self.relay_reputation).await);
        try_load!("tax_checker", load_tax_checker(&self.tax_checker));
        try_load!("behavior_learner", load_behavior_learner(&self.behavior_learner).await);
        try_load!("competitor_tracker", load_competitor_tracker(&self.competitor_tracker).await);
        try_load!("competitor_intel", load_competitor_intel(&self.competitor_intel).await);
        try_load!("dry_run_learner", load_dry_run_learner(&self.dry_run_learner).await);
        try_load!("mental_map", load_mental_map(&self.mental_map).await);
        try_load!("profit_strategist", load_profit_strategist(&self.profit_strategist).await);
        try_load!("toxic_flow", load_toxic_flow(&self.toxic_flow).await);
        try_load!("token_blacklist", load_token_blacklist(&self.token_blacklist).await);
        try_load!("super_brain", load_super_brain(&self.super_brain).await);

        let elapsed = start.elapsed();
        info!("[PERSIST] Loaded {}/13 components ({:?})", loaded, elapsed);
        Ok(())
    }
}

// ============================================================================
// Background Periodic Saver (replaces learned_state's simpler saver)
// ============================================================================

/// Start comprehensive background saver — saves ALL 13 components every N blocks
pub fn start_full_periodic_saver(
    ctx: std::sync::Arc<PersistenceContext>,
    save_interval_blocks: u64,
) -> tokio::sync::mpsc::Sender<u64> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<u64>(16);

    tokio::spawn(async move {
        let mut last_save_block = 0u64;

        while let Some(block_number) = rx.recv().await {
            if block_number >= last_save_block + save_interval_blocks {
                last_save_block = block_number;
                if let Err(e) = ctx.save_all().await {
                    warn!("[PERSIST] Periodic save failed: {}", e);
                }
            }
        }
        // Channel closed = shutdown, final save
        info!("[PERSIST] Shutdown detected: saving all state...");
        if let Err(e) = ctx.save_all().await {
            warn!("[PERSIST] Final save failed: {}", e);
        }
    });

    tx
}
