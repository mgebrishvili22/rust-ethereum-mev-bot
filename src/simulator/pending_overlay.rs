//! Pending State Overlay for REVM
//!
//! Applies pending mempool transactions to a cloned REVM state before simulating
//! our arbitrage transaction. This gives us a more accurate picture of what the
//! chain state will look like when our tx executes in the next block.
//!
//! Architecture:
//! - PendingTxPool: collects and indexes mempool txs by touched pool addresses
//! - PendingStateOverlay: clones CacheDB, applies relevant pending txs, simulates our tx
//! - Integration: ExecutorService calls overlay before go/no-go decision

use alloy::primitives::{Address, Bytes, TxHash, U256};
use dashmap::DashMap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;
use tracing::{debug, info};

use revm::{
    context::TxEnv,
    context_interface::result::{ExecutionResult, Output},
    database::CacheDB,
    primitives::{hardfork::SpecId, TxKind, U256 as RevmU256},
    state::AccountInfo,
    Context, ExecuteCommitEvm, ExecuteEvm, MainBuilder, MainContext,
};

use super::fork_db::ForkDB;
use crate::state::State;
use crate::types::PendingTransaction;

// ============================================================================
// PENDING TX POOL - Tracks mempool txs indexed by touched pools
// ============================================================================

/// A pool-aware index of pending mempool transactions.
/// Allows fast lookup: "which pending txs touch pool X?"
pub struct PendingTxPool {
    /// All pending txs indexed by hash (dedup)
    txs: DashMap<TxHash, PendingTxEntry>,
    /// Pool address -> set of tx hashes that touch this pool
    pool_index: DashMap<Address, HashSet<TxHash>>,
    /// Current block - used to flush stale txs
    current_block: AtomicU64,
    /// Max pending txs to track (memory bound)
    max_size: usize,
}

#[derive(Clone, Debug)]
struct PendingTxEntry {
    tx: PendingTransaction,
    touched_pools: Vec<Address>,
    added_at: Instant,
    block: u64,
}

impl PendingTxPool {
    pub fn new(max_size: usize) -> Self {
        Self {
            txs: DashMap::new(),
            pool_index: DashMap::new(),
            current_block: AtomicU64::new(0),
            max_size,
        }
    }

    /// Called on NewBlock - flushes txs from previous blocks
    pub fn on_new_block(&self, block_number: u64) {
        let prev = self.current_block.swap(block_number, Ordering::SeqCst);
        if block_number > prev {
            let cutoff = block_number.saturating_sub(1);
            let stale_hashes: Vec<TxHash> = self.txs.iter()
                .filter(|e| e.value().block < cutoff)
                .map(|e| *e.key())
                .collect();

            for hash in &stale_hashes {
                if let Some((_, entry)) = self.txs.remove(hash) {
                    for pool in &entry.touched_pools {
                        if let Some(mut set) = self.pool_index.get_mut(pool) {
                            set.remove(hash);
                        }
                    }
                }
            }

            if !stale_hashes.is_empty() {
                debug!("[OVERLAY] Flushed {} stale pending txs on block {}", stale_hashes.len(), block_number);
            }
        }
    }

    /// Add a pending tx with its touched pool addresses
    pub fn add_tx(&self, tx: PendingTransaction, touched_pools: Vec<Address>) {
        if touched_pools.is_empty() {
            return; // No pools touched = not relevant for overlay
        }

        if self.txs.len() >= self.max_size {
            // Evict oldest entry
            if let Some(oldest) = self.txs.iter().min_by_key(|e| e.value().added_at) {
                let hash = *oldest.key();
                drop(oldest);
                if let Some((_, entry)) = self.txs.remove(&hash) {
                    for pool in &entry.touched_pools {
                        if let Some(mut set) = self.pool_index.get_mut(pool) {
                            set.remove(&hash);
                        }
                    }
                }
            }
        }

        let hash = tx.hash;
        let block = self.current_block.load(Ordering::Relaxed);

        // Index by pool address
        for pool in &touched_pools {
            self.pool_index.entry(*pool).or_insert_with(HashSet::new).insert(hash);
        }

        self.txs.insert(hash, PendingTxEntry {
            tx,
            touched_pools,
            added_at: Instant::now(),
            block,
        });
    }

    /// Get all pending txs that touch any pool in the given route.
    /// Returns them in nonce/insertion order (oldest first = correct execution order).
    pub fn get_relevant_txs(&self, route_pools: &[Address]) -> Vec<PendingTransaction> {
        let mut seen = HashSet::new();
        let mut entries: Vec<(Instant, PendingTransaction)> = Vec::new();

        for pool_addr in route_pools {
            if let Some(tx_hashes) = self.pool_index.get(pool_addr) {
                for hash in tx_hashes.iter() {
                    if seen.insert(*hash) {
                        if let Some(entry) = self.txs.get(hash) {
                            entries.push((entry.added_at, entry.tx.clone()));
                        }
                    }
                }
            }
        }

        // Sort by insertion time (oldest first = execution order)
        entries.sort_by_key(|(t, _)| *t);
        entries.into_iter().map(|(_, tx)| tx).collect()
    }

    /// Number of tracked pending txs
    pub fn len(&self) -> usize {
        self.txs.len()
    }

    /// Extract pool addresses touched by a decoded swap intent.
    /// Walks the token path through the maintained fresh-pool token graph.
    pub fn extract_touched_pools(tx: &PendingTransaction, state: &State) -> Vec<Address> {
        let mut touched = Vec::new();

        // Method 1: Walk decoded intent path
        if let Some(intent) = &tx.decoded_intent {
            for window in intent.path.windows(2) {
                let (token_a, token_b) = (window[0], window[1]);
                // The graph indexes pools by token and contains the fresh pool
                // set used by route search. Intersecting its token lists avoids
                // scanning every discovered pool for each pending transaction.
                let pool_id = state
                    .pool_graph
                    .read()
                    .pools_for_pair(&token_a, &token_b)
                    .into_iter()
                    .next();
                if let Some(pool_id) = pool_id {
                    if let Some(pool) = state.pools.get(&pool_id) {
                        touched.push(pool.address);
                    }
                }
            }
        }

        // Method 2: Check if tx.to is a known pool (direct pool interaction)
        if let Some(to) = tx.to {
            let mut id_bytes = [0u8; 32];
            id_bytes[12..32].copy_from_slice(to.as_slice());
            let id = alloy::primitives::B256::from(id_bytes);

            if state.pools.contains_key(&id) && !touched.contains(&to) {
                touched.push(to);
            }
        }

        touched
    }
}

#[cfg(test)]
mod touched_pool_lookup_tests {
    use super::PendingTxPool;
    use crate::decoder::types::TradeIntent;
    use crate::state::{
        pool::{Pool, PoolVariant, UniswapV2Pool},
        State,
    };
    use crate::types::PendingTransaction;
    use alloy::primitives::{address, Address, Bytes, TxHash, U256};
    use std::time::Instant;

    fn test_pool() -> Pool {
        Pool {
            address: address!("0000000000000000000000000000000000000011"),
            token0: address!("0000000000000000000000000000000000000022"),
            token1: address!("0000000000000000000000000000000000000033"),
            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: 100,
                reserve1: 200,
                fee: 30,
            }),
            last_updated_block: 100,
        }
    }

    fn pending_tx(path: Option<Vec<Address>>, to: Option<Address>) -> PendingTransaction {
        let decoded_intent = path.map(|path| TradeIntent {
            token_in: path[0],
            token_out: *path.last().expect("test path is non-empty"),
            amount_in: U256::from(1),
            min_amount_out: U256::ZERO,
            path,
            recipient: Address::ZERO,
            deadline: None,
        });
        PendingTransaction {
            detected_at: Instant::now(),
            hash: TxHash::from([7u8; 32]),
            from: Address::ZERO,
            to,
            value: U256::ZERO,
            gas: 21_000,
            gas_price: None,
            max_fee_per_gas: None,
            max_priority_fee_per_gas: None,
            input: Bytes::new(),
            nonce: 0,
            decoded_intent,
            raw_tx: None,
        }
    }

    #[test]
    fn decoded_path_uses_the_fresh_pool_graph_index() {
        let state = State::new();
        let pool = test_pool();
        let pool_id = pool.get_id();
        state.pools.insert(pool_id, pool.clone());
        let tx = pending_tx(Some(vec![pool.token0, pool.token1]), None);

        // A cached but unindexed pool is not scanned as a fallback.
        assert!(PendingTxPool::extract_touched_pools(&tx, &state).is_empty());

        state
            .pool_graph
            .write()
            .upsert_pool(pool_id, pool.token0, pool.token1);
        assert_eq!(
            PendingTxPool::extract_touched_pools(&tx, &state),
            vec![pool.address]
        );
    }

    #[test]
    fn direct_pool_destination_lookup_does_not_require_graph_membership() {
        let state = State::new();
        let pool = test_pool();
        let pool_id = pool.get_id();
        state.pools.insert(pool_id, pool.clone());
        let tx = pending_tx(None, Some(pool.address));

        assert_eq!(
            PendingTxPool::extract_touched_pools(&tx, &state),
            vec![pool.address]
        );
    }
}

// ============================================================================
// PENDING STATE OVERLAY - Applies pending txs to REVM before our simulation
// ============================================================================

/// Result of overlay simulation
#[derive(Debug)]
pub struct OverlaySimResult {
    pub success: bool,
    pub gas_used: u64,
    pub output: Bytes,
    pub pending_applied: usize,
    pub pending_failed: usize,
}

/// Overlay that applies pending mempool txs to a cloned REVM CacheDB
/// before simulating our arbitrage transaction.
///
/// Flow:
/// 1. Caller clones CacheDB from RevmSimulator
/// 2. For each pending tx touching our route: transact_commit()
/// 3. Simulate our arb tx on the dirty state: transact() (no commit)
/// 4. Return OverlaySimResult with accurate post-pending metrics
pub struct PendingStateOverlay;

impl PendingStateOverlay {
    /// Apply relevant pending txs to a CacheDB clone, then simulate our tx.
    pub fn simulate_with_overlay(
        cache_db: &mut CacheDB<ForkDB>,
        pending_txs: &[PendingTransaction],
        our_tx: &PendingTransaction,
    ) -> Result<OverlaySimResult, String> {
        let mut applied = 0usize;
        let mut failed = 0usize;
        let start = Instant::now();

        // Step 1: Apply each pending tx via transact_commit()
        // This mutates the CacheDB with each pending tx's state changes
        for ptx in pending_txs {
            match Self::apply_single_tx(cache_db, ptx) {
                Ok(true) => applied += 1,
                Ok(false) => {
                    debug!("[OVERLAY] Pending tx {:?} reverted (skipped)", ptx.hash);
                    failed += 1;
                }
                Err(e) => {
                    debug!("[OVERLAY] Pending tx {:?} error: {}", ptx.hash, e);
                    failed += 1;
                }
            }
        }

        // Step 2: Fund our account on the dirty state
        let our_addr = revm::primitives::Address::from_slice(our_tx.from.as_slice());
        let funding = RevmU256::from(100_000_000_000_000_000_000u128); // 100 ETH
        cache_db.insert_account_info(our_addr, AccountInfo {
            balance: funding,
            nonce: 0,
            code_hash: Default::default(),
            code: None,
        });

        // Step 3: Simulate our tx on the dirty state (no commit)
        let sim_result = Self::simulate_our_tx(cache_db, our_tx)?;

        let elapsed = start.elapsed();

        if applied > 0 || !pending_txs.is_empty() {
            info!(
                "[OVERLAY] Applied {}/{} pending txs ({} failed) before simulation ({:.1}ms)",
                applied,
                pending_txs.len(),
                failed,
                elapsed.as_secs_f64() * 1000.0
            );
        }

        Ok(OverlaySimResult {
            success: sim_result.0,
            gas_used: sim_result.1,
            output: sim_result.2,
            pending_applied: applied,
            pending_failed: failed,
        })
    }

    /// Apply a single pending tx to the CacheDB (commits state changes).
    /// The pending tx sender's balance is fetched from ForkDB (on-chain state).
    fn apply_single_tx(
        cache_db: &mut CacheDB<ForkDB>,
        tx: &PendingTransaction,
    ) -> Result<bool, String> {
        // Fund the pending tx sender so the EVM doesn't reject for insufficient gas
        // In reality they have balance on-chain, but our CacheDB may not have it cached
        let sender_addr = revm::primitives::Address::from_slice(tx.from.as_slice());
        let funding = RevmU256::from(10_000_000_000_000_000_000u128); // 10 ETH
        cache_db.insert_account_info(sender_addr, AccountInfo {
            balance: funding,
            nonce: tx.nonce,
            code_hash: Default::default(),
            code: None,
        });

        let mut tx_env = TxEnv::default();
        tx_env.caller = sender_addr;
        tx_env.kind = tx.to
            .map(|addr| TxKind::Call(revm::primitives::Address::from_slice(addr.as_slice())))
            .unwrap_or(TxKind::Create);
        tx_env.value = tx.value;
        tx_env.data = revm::primitives::Bytes::copy_from_slice(tx.input.as_ref());
        tx_env.gas_limit = tx.gas as u64;
        tx_env.nonce = tx.nonce;

        tx_env.gas_price = tx.max_fee_per_gas.or(tx.gas_price)
            .map(|price| price.try_into().unwrap_or(u128::MAX))
            .unwrap_or_default();
        tx_env.gas_priority_fee = tx.max_priority_fee_per_gas
            .map(|price| price.try_into().unwrap_or(u128::MAX));

        let mut evm = Context::mainnet()
            .modify_cfg_chained(|cfg| cfg.spec = SpecId::OSAKA)
            .with_db(cache_db)
            .build_mainnet();

        match evm.transact_commit(tx_env) {
            Ok(ExecutionResult::Success { .. }) => Ok(true),
            Ok(ExecutionResult::Revert { .. }) => Ok(false),
            Ok(ExecutionResult::Halt { reason, .. }) => Err(format!("Halt: {:?}", reason)),
            Err(e) => Err(format!("EVM error: {:?}", e)),
        }
    }

    /// Simulate our arb tx on the (now dirty) CacheDB.
    /// Uses transact() (NOT commit) — read-only simulation.
    fn simulate_our_tx(
        cache_db: &mut CacheDB<ForkDB>,
        tx: &PendingTransaction,
    ) -> Result<(bool, u64, Bytes), String> {
        let mut tx_env = TxEnv::default();
        tx_env.caller = revm::primitives::Address::from_slice(tx.from.as_slice());
        tx_env.kind = tx.to
            .map(|addr| TxKind::Call(revm::primitives::Address::from_slice(addr.as_slice())))
            .unwrap_or(TxKind::Create);
        tx_env.value = tx.value;
        tx_env.data = revm::primitives::Bytes::copy_from_slice(tx.input.as_ref());
        tx_env.gas_limit = tx.gas as u64;
        tx_env.nonce = tx.nonce;

        tx_env.gas_price = tx.max_fee_per_gas.or(tx.gas_price)
            .map(|price| price.try_into().unwrap_or(u128::MAX))
            .unwrap_or_default();
        tx_env.gas_priority_fee = tx.max_priority_fee_per_gas
            .map(|price| price.try_into().unwrap_or(u128::MAX));

        let mut evm = Context::mainnet()
            .modify_cfg_chained(|cfg| cfg.spec = SpecId::OSAKA)
            .with_db(cache_db)
            .build_mainnet();

        match evm.transact(tx_env) {
            Ok(result) => {
                match result.result {
                    ExecutionResult::Success { gas_used, output, .. } => {
                        let out = match output {
                            Output::Call(b) => Bytes::from(b.to_vec()),
                            Output::Create(b, _) => Bytes::from(b.to_vec()),
                        };
                        Ok((true, gas_used, out))
                    }
                    ExecutionResult::Revert { gas_used, output } => {
                        Ok((false, gas_used, Bytes::from(output.to_vec())))
                    }
                    ExecutionResult::Halt { gas_used, .. } => {
                        Ok((false, gas_used, Bytes::new()))
                    }
                }
            }
            Err(e) => Err(format!("EVM error: {:?}", e)),
        }
    }
}
