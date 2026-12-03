//! Bundle Merger - Combine opportunities for gas savings

use alloy::primitives::{Address, Bytes, U256};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct MergeableOp {
    pub id: u64,
    pub targets: Vec<Address>,
    pub payloads: Vec<Bytes>,
    pub values: Vec<U256>,
    pub expected_profit: U256,
    pub gas_estimate: u64,
}

#[derive(Debug, Clone)]
pub struct MergedBundle {
    pub ops: Vec<u64>,
    pub targets: Vec<Address>,
    pub payloads: Vec<Bytes>,
    pub values: Vec<U256>,
    pub total_profit: U256,
    pub total_gas: u64,
    pub gas_saved: u64,
}

pub struct BundleMerger {
    pending_ops: HashMap<u64, MergeableOp>,
    next_id: u64,
    base_tx_cost: u64,
    per_op_overhead: u64,
}

impl BundleMerger {
    pub fn new() -> Self {
        Self {
            pending_ops: HashMap::new(),
            next_id: 0,
            base_tx_cost: 21_000,
            per_op_overhead: 500,
        }
    }

    pub fn add_opportunity(
        &mut self,
        targets: Vec<Address>,
        payloads: Vec<Bytes>,
        values: Vec<U256>,
        profit: U256,
        gas: u64,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.pending_ops.insert(
            id,
            MergeableOp {
                id,
                targets,
                payloads,
                values,
                expected_profit: profit,
                gas_estimate: gas,
            },
        );
        id
    }

    pub fn try_merge(&self) -> Option<MergedBundle> {
        if self.pending_ops.len() < 2 {
            return None;
        }
        let ops: Vec<_> = self.pending_ops.values().collect();
        if ops.len() < 2 || !self.can_merge(ops[0], ops[1]) {
            return None;
        }

        let mut merged_targets = ops[0].targets.clone();
        let mut merged_payloads = ops[0].payloads.clone();
        let mut merged_values = ops[0].values.clone();
        merged_targets.extend(ops[1].targets.clone());
        merged_payloads.extend(ops[1].payloads.clone());
        merged_values.extend(ops[1].values.clone());

        let gas_saved = self.base_tx_cost + self.per_op_overhead;

        Some(MergedBundle {
            ops: vec![ops[0].id, ops[1].id],
            targets: merged_targets,
            payloads: merged_payloads,
            values: merged_values,
            total_profit: ops[0].expected_profit + ops[1].expected_profit,
            total_gas: ops[0].gas_estimate + ops[1].gas_estimate - gas_saved,
            gas_saved,
        })
    }

    fn can_merge(&self, a: &MergeableOp, b: &MergeableOp) -> bool {
        for addr in &a.targets {
            if b.targets.contains(addr) {
                return false;
            }
        }
        true
    }

    pub fn clear(&mut self) {
        self.pending_ops.clear();
    }
}
