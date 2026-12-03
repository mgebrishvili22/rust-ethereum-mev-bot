pub mod loader;
pub mod pool;
pub mod discovery;

use alloy::primitives::{Address, U256};
use dashmap::DashMap;
use petgraph::graph::{DiGraph, NodeIndex};
use revm::{
    db::DatabaseRef,
    primitives::{AccountInfo, Bytecode, B256},
};
use std::sync::Arc;
use std::time::Instant;
use tracing::info;
use anyhow::Result;

use self::pool::Pool;

// Hub tokens for hot token discovery
#[allow(dead_code)]
const WETH: Address = alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
#[allow(dead_code)]
const USDC: Address = alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
#[allow(dead_code)]
const USDT: Address = alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7");
#[allow(dead_code)]
const DAI: Address = alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F");
#[allow(dead_code)]
const WBTC: Address = alloy::primitives::address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

/// Hot token metadata
#[derive(Clone, Debug)]
pub struct HotTokenData {
    pub count: u64,
    pub first_seen: Instant,
    pub last_seen: Instant,
    pub discovered: bool, // Have we discovered pools for this token?
}

/// Learned swap path with frequency tracking
#[derive(Clone, Debug)]
pub struct SwapPath {
    #[allow(dead_code)]
    pub path: Vec<Address>,   // [token_in, intermediate1, ..., token_out]
    pub frequency: u64,       // How many times we've seen this path
    pub last_seen: Instant,
    pub avg_profit_usd: f64,  // Average profit when this path was used
}

/// The Global State Manager
/// 
/// Holds the synchronized view of the blockchain state.
/// Implements `DatabaseRef` to allow REVM to read directly from memory.
#[derive(Clone)]
pub struct State {
    /// Fast concurrent map for pool states
    pub pools: Arc<DashMap<Address, Pool>>,
    
    /// Graph for arbitrage path finding
    /// Nodes are tokens, Edges are pools
    pub graph: Arc<DashMap<Address, NodeIndex>>, // Token Address -> Node Index
    pub arb_graph: Arc<tokio::sync::RwLock<DiGraph<Address, Address>>>, // Token -> Token (Edge = Pool Address)

    /// Cache for account info (balances, nonces)
    /// This is populated lazily or via the loader
    pub accounts: Arc<DashMap<Address, AccountInfo>>,
    
    /// Cache for contract bytecode
    _contracts: Arc<DashMap<Address, Bytecode>>,

    /// Hot token tracker with enhanced metadata
    pub hot_tokens: Arc<DashMap<Address, HotTokenData>>,
    
    /// Learned swap paths: (token_in, token_out) -> SwapPath
    pub learned_paths: Arc<DashMap<(Address, Address), SwapPath>>,
    
    /// Active trading set - tokens we're actively monitoring
    pub active_tokens: Arc<DashMap<Address, Instant>>,
}

impl State {
    pub fn new() -> Self {
        Self {
            pools: Arc::new(DashMap::new()),
            graph: Arc::new(DashMap::new()),
            arb_graph: Arc::new(tokio::sync::RwLock::new(DiGraph::new())),
            accounts: Arc::new(DashMap::new()),
            _contracts: Arc::new(DashMap::new()),
            hot_tokens: Arc::new(DashMap::new()),
            learned_paths: Arc::new(DashMap::new()),
            active_tokens: Arc::new(DashMap::new()),
        }
    }

    /// Update a pool's state
    pub fn update_pool(&self, pool: Pool) {
        self.pools.insert(pool.address, pool);
        // TODO: Trigger graph update if necessary (e.g. if price changed significantly)
    }

    /// Get a pool by address
    pub fn get_pool(&self, address: &Address) -> Option<Pool> {
        self.pools.get(address).map(|p| p.clone())
    }

    /// Track hot tokens from mempool observations; returns true when threshold crossed within 60s
    pub fn note_hot_token(&self, token: Address, threshold: u64) -> bool {
        let now = Instant::now();
        let mut entry = self.hot_tokens.entry(token).or_insert(HotTokenData {
            count: 0,
            first_seen: now,
            last_seen: now,
            discovered: false,
        });
        
        // Reset counter if 60s have passed
        if now.duration_since(entry.first_seen).as_secs() >= 60 {
            entry.count = 0;
            entry.first_seen = now;
        }
        
        entry.count += 1;
        entry.last_seen = now;
        entry.count >= threshold
    }

    /// Ensure a token node exists in the arbitrage graph
    pub async fn ensure_token_node(&self, token: Address) {
        if self.graph.contains_key(&token) {
            return;
        }

        let mut graph_write = self.arb_graph.write().await;
        let node = graph_write.add_node(token);
        self.graph.insert(token, node);
    }

    // ========================================================================
    // Mempool Learning System
    // ========================================================================

    /// Learn a swap path from mempool observation
    /// Called when we see a swap transaction
    pub fn learn_swap_path(&self, path: Vec<Address>, profit_usd: f64) {
        if path.len() < 2 {
            return;
        }

        let token_in = path[0];
        let token_out = *path.last().unwrap();
        let key = (token_in, token_out);

        let now = Instant::now();
        
        self.learned_paths
            .entry(key)
            .and_modify(|p| {
                // Update existing path
                p.frequency += 1;
                p.last_seen = now;
                // Rolling average profit
                p.avg_profit_usd = (p.avg_profit_usd * (p.frequency - 1) as f64 + profit_usd) 
                    / p.frequency as f64;
            })
            .or_insert(SwapPath {
                path: path.clone(),
                frequency: 1,
                last_seen: now,
                avg_profit_usd: profit_usd,
            });
    }

    /// Get the most frequent path between two tokens
    #[allow(dead_code)]
    pub fn get_best_path(&self, token_in: Address, token_out: Address) -> Option<Vec<Address>> {
        self.learned_paths
            .get(&(token_in, token_out))
            .map(|p| p.path.clone())
    }

    /// Mark a hot token as discovered (pools have been fetched)
    pub fn mark_token_discovered(&self, token: Address) {
        if let Some(mut entry) = self.hot_tokens.get_mut(&token) {
            entry.discovered = true;
        }
    }

    /// Add token to active trading set
    pub fn activate_token(&self, token: Address) {
        self.active_tokens.insert(token, Instant::now());
        info!("🔥 Hot token activated: {:?}", token);
    }

    /// Check if token is hot and not yet discovered
    pub fn needs_discovery(&self, token: Address) -> bool {
        self.hot_tokens
            .get(&token)
            .map(|data| !data.discovered && data.count >= 5)
            .unwrap_or(false)
    }

    /// Decay hot token counters - call this periodically
    /// Removes tokens with count < 2
    pub fn decay_hot_tokens(&self) {
        let now = Instant::now();
        let mut to_remove = Vec::new();

        for mut entry in self.hot_tokens.iter_mut() {
            // Decay: subtract 1 every 60 seconds
            let elapsed = now.duration_since(entry.last_seen).as_secs();
            if elapsed >= 60 {
                if entry.count > 0 {
                    entry.count = entry.count.saturating_sub(1);
                }
                entry.last_seen = now;
            }

            // Remove if count fell below 2
            if entry.count < 2 {
                to_remove.push(*entry.key());
            }
        }

        for token in to_remove {
            self.hot_tokens.remove(&token);
            self.active_tokens.remove(&token);
        }
    }

    /// Update pool reserves from swap observation
    /// This keeps our state synchronized with actual on-chain state
    pub fn update_pool_reserves(&self, pool_addr: Address, reserve0: u128, reserve1: u128) {
        if let Some(mut pool) = self.pools.get_mut(&pool_addr) {
            match &mut pool.variant {
                pool::PoolVariant::UniswapV2(ref mut v2) => {
                    v2.reserve0 = reserve0;
                    v2.reserve1 = reserve1;
                }
                pool::PoolVariant::UniswapV3(ref mut v3) => {
                    // V3 reserves are represented by liquidity
                    v3.liquidity = reserve0; // Simplified
                }
                pool::PoolVariant::UniswapV4(ref mut v4) => {
                    // V4 reserves are represented by liquidity (same as V3)
                    v4.liquidity = reserve0;
                }
                pool::PoolVariant::BalancerV2(_) | 
                pool::PoolVariant::Bancor(_) | 
                pool::PoolVariant::Curve(_) => {
                    // These protocols have different state management
                    // Will be updated via their specific interfaces
                }
            }
        }
    }

    /// Get hub tokens for discovery
    #[allow(dead_code)]
    pub fn hub_tokens() -> Vec<Address> {
        vec![WETH, USDC, USDT, DAI, WBTC]
    }
}

// === REVM Integration ===
// This allows REVM to read directly from our State struct
// avoiding RPC calls during simulation.

impl DatabaseRef for State {
    type Error = anyhow::Error;

    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        // 1. Check local cache
        if let Some(info) = self.accounts.get(&address) {
            return Ok(Some(info.clone()));
        }

        // 2. If not in cache, we return None (or fetch if we allowed network calls here)
        // For "MEV Bot" speed, we assume all relevant state is pre-loaded.
        // Returning None here might cause issues if we hit an unknown contract.
        // In a real bot, we might fallback to RPC here (slow path) or panic.
        
        // For now, return default empty account to prevent crash, but log warning
        // debug!("State miss for account: {:?}", address);
        Ok(None)
    }

    fn code_by_hash_ref(&self, _code_hash: B256) -> Result<Bytecode, Self::Error> {
        // We don't index by hash in this simple implementation, 
        // but we could iterate or maintain a secondary index.
        Ok(Bytecode::new())
    }

    fn storage_ref(&self, _address: Address, _index: U256) -> Result<U256, Self::Error> {
        // This is where we would map Pool struct fields to storage slots
        // if we wanted to simulate raw storage reads.
        // However, for high-level simulation, we often interact with the Pool struct directly
        // or use a specialized contract wrapper.
        
        // For generic contracts, we'd check a storage cache.
        Ok(U256::ZERO)
    }

    fn block_hash_ref(&self, _number: u64) -> Result<B256, Self::Error> {
        Ok(B256::ZERO)
    }
}
