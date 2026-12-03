//! Parallel Block Building - Non-conflicting transactions execute in parallel
//! Based on Flashbots parallel builder architecture (2024)

use alloy::primitives::{Address, Bytes, U256};
use std::collections::{HashMap, HashSet};
use tokio::sync::RwLock;

#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub enum StateAccess {
    Read(Address, U256),
    Write(Address, U256),
}

#[derive(Debug, Clone)]
pub struct ParallelTx {
    pub id: u64,
    pub target: Address,
    pub calldata: Bytes,
    pub value: U256,
    pub gas_limit: u64,
    pub reads: Vec<StateAccess>,
    pub writes: Vec<StateAccess>,
    pub priority: u32,
}

#[derive(Debug, Clone)]
pub struct ExecutionBatch {
    pub batch_id: u32,
    pub txs: Vec<ParallelTx>,
    pub total_gas: u64,
}

pub struct ParallelBlockBuilder {
    pending_txs: RwLock<Vec<ParallelTx>>,
    conflict_graph: RwLock<HashMap<u64, HashSet<u64>>>,
    next_id: RwLock<u64>,
    max_parallel_batches: usize,
}

impl ParallelBlockBuilder {
    pub fn new(max_parallel: usize) -> Self {
        Self {
            pending_txs: RwLock::new(Vec::new()),
            conflict_graph: RwLock::new(HashMap::new()),
            next_id: RwLock::new(0),
            max_parallel_batches: max_parallel,
        }
    }

    pub async fn add_transaction(
        &self,
        target: Address,
        calldata: Bytes,
        value: U256,
        gas_limit: u64,
        reads: Vec<StateAccess>,
        writes: Vec<StateAccess>,
        priority: u32,
    ) -> u64 {
        let mut id_lock = self.next_id.write().await;
        let id = *id_lock;
        *id_lock += 1;

        let tx = ParallelTx {
            id,
            target,
            calldata,
            value,
            gas_limit,
            reads,
            writes,
            priority,
        };
        let mut pending = self.pending_txs.write().await;
        let mut conflicts = self.conflict_graph.write().await;

        for existing in pending.iter() {
            if self.has_conflict(&tx, existing) {
                conflicts.entry(id).or_default().insert(existing.id);
                conflicts.entry(existing.id).or_default().insert(id);
            }
        }
        pending.push(tx);
        conflicts.entry(id).or_default();
        id
    }

    fn has_conflict(&self, a: &ParallelTx, b: &ParallelTx) -> bool {
        for w1 in &a.writes {
            for w2 in &b.writes {
                if w1 == w2 {
                    return true;
                }
            }
        }
        for r in &a.reads {
            for w in &b.writes {
                if r == w {
                    return true;
                }
            }
        }
        for r in &b.reads {
            for w in &a.writes {
                if r == w {
                    return true;
                }
            }
        }
        false
    }

    pub async fn build_batches(&self, gas_limit: u64) -> Vec<ExecutionBatch> {
        let pending = self.pending_txs.read().await;
        let conflicts = self.conflict_graph.read().await;
        if pending.is_empty() {
            return vec![];
        }

        let mut sorted: Vec<_> = pending.iter().collect();
        sorted.sort_by(|a, b| b.priority.cmp(&a.priority));

        let mut colors: HashMap<u64, u32> = HashMap::new();
        let mut batches: Vec<Vec<ParallelTx>> = vec![Vec::new(); self.max_parallel_batches];
        let mut batch_gas: Vec<u64> = vec![0; self.max_parallel_batches];

        for tx in sorted {
            let used_colors: HashSet<u32> = conflicts
                .get(&tx.id)
                .map(|c| c.iter().filter_map(|id| colors.get(id).copied()).collect())
                .unwrap_or_default();

            let mut color = 0u32;
            while color < self.max_parallel_batches as u32 {
                if !used_colors.contains(&color)
                    && batch_gas[color as usize] + tx.gas_limit <= gas_limit
                {
                    break;
                }
                color += 1;
            }

            if color < self.max_parallel_batches as u32 {
                colors.insert(tx.id, color);
                batch_gas[color as usize] += tx.gas_limit;
                batches[color as usize].push(tx.clone());
            }
        }

        batches
            .into_iter()
            .enumerate()
            .filter(|(_, txs)| !txs.is_empty())
            .map(|(i, txs)| ExecutionBatch {
                batch_id: i as u32,
                txs,
                total_gas: batch_gas[i],
            })
            .collect()
    }

    pub async fn clear(&self) {
        self.pending_txs.write().await.clear();
        self.conflict_graph.write().await.clear();
    }
}
