//! REVM Simulator - Local EVM simulation for MEV profit verification
//!
//! This module provides microsecond-scale transaction simulation using REVM
//! to verify expected profits BEFORE broadcasting bundles.

use alloy::primitives::{Address, Bytes, U256, B256};
use revm::{
    context::TxEnv,
    context_interface::result::{ExecutionResult, Output},
    database::{CacheDB, EmptyDB},
    primitives::{hardfork::SpecId, TxKind},
    state::AccountInfo,
    Context, ExecuteCommitEvm, ExecuteEvm, MainBuilder, MainContext,
};
use std::collections::HashMap;

/// Result of a simulation
#[derive(Debug, Clone)]
pub struct SimulationResult {
    pub success: bool,
    pub gas_used: u64,
    pub profit_wei: U256,
    pub revert_reason: Option<String>,
    pub logs: Vec<SimulatedLog>,
}

/// Simulated event log
#[derive(Debug, Clone)]
pub struct SimulatedLog {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Bytes,
}

/// REVM-based transaction simulator
pub struct RevmSimulator {
    /// Base fee for gas calculations
    base_fee: u128,
    /// Chain ID
    chain_id: u64,
    /// Block number for simulation
    block_number: u64,
}

impl RevmSimulator {
    /// Create a new simulator
    pub fn new(chain_id: u64, block_number: u64, base_fee: u128) -> Self {
        Self {
            base_fee,
            chain_id,
            block_number,
        }
    }

    /// Update block context for new block
    pub fn update_block(&mut self, block_number: u64, base_fee: u128) {
        self.block_number = block_number;
        self.base_fee = base_fee;
    }

    /// Simulate a transaction and return the result
    pub fn simulate_tx(
        &self,
        from: Address,
        to: Address,
        calldata: Bytes,
        value: U256,
        gas_limit: u64,
        account_state: &HashMap<Address, (U256, u64)>,
    ) -> SimulationResult {
        let mut db = CacheDB::new(EmptyDB::default());

        for (addr, (balance, nonce)) in account_state {
            let info = AccountInfo {
                balance: *balance,
                nonce: *nonce,
                code_hash: B256::ZERO,
                code: None,
            };
            db.insert_account_info(*addr, info);
        }

        if !account_state.contains_key(&from) {
            let info = AccountInfo {
                balance: U256::from(100_000_000_000_000_000_000u128),
                nonce: 0,
                code_hash: B256::ZERO,
                code: None,
            };
            db.insert_account_info(from, info);
        }

        let mut tx = TxEnv::default();
        tx.caller = from;
        tx.kind = TxKind::Call(to);
        tx.data = calldata.clone();
        tx.value = value;
        tx.gas_limit = gas_limit;
        tx.gas_price = self.base_fee.saturating_add(2_000_000_000);

        let mut evm = Context::mainnet()
            .modify_cfg_chained(|cfg| {
                cfg.chain_id = self.chain_id;
                cfg.spec = SpecId::OSAKA;
            })
            .modify_block_chained(|block| {
                block.number = U256::from(self.block_number);
                block.basefee = u64::try_from(self.base_fee).unwrap_or(u64::MAX);
            })
            .with_db(db)
            .build_mainnet();

        let result = evm.transact(tx);

        match result {
            Ok(result_and_state) => {
                let exec_result = result_and_state.result;
                
                match exec_result {
                    ExecutionResult::Success { gas_used, output, logs, .. } => {
                        let profit = match output {
                            Output::Call(bytes) => {
                                if bytes.len() >= 32 {
                                    U256::from_be_slice(&bytes[..32])
                                } else {
                                    U256::ZERO
                                }
                            }
                            Output::Create(_, _) => U256::ZERO,
                        };

                        let sim_logs: Vec<SimulatedLog> = logs
                            .into_iter()
                            .map(|log| SimulatedLog {
                                address: log.address,
                                topics: log.topics().to_vec(),
                                data: Bytes::copy_from_slice(log.data.data.as_ref()),
                            })
                            .collect();

                        SimulationResult {
                            success: true,
                            gas_used,
                            profit_wei: profit,
                            revert_reason: None,
                            logs: sim_logs,
                        }
                    }
                    ExecutionResult::Revert { gas_used, output } => {
                        let reason = decode_revert_reason(&output);
                        SimulationResult {
                            success: false,
                            gas_used,
                            profit_wei: U256::ZERO,
                            revert_reason: Some(reason),
                            logs: vec![],
                        }
                    }
                    ExecutionResult::Halt { reason, gas_used } => {
                        SimulationResult {
                            success: false,
                            gas_used,
                            profit_wei: U256::ZERO,
                            revert_reason: Some(format!("Halt: {:?}", reason)),
                            logs: vec![],
                        }
                    }
                }
            }
            Err(e) => {
                SimulationResult {
                    success: false,
                    gas_used: 0,
                    profit_wei: U256::ZERO,
                    revert_reason: Some(format!("EVM error: {:?}", e)),
                    logs: vec![],
                }
            }
        }
    }

    /// Simulate an MEV bundle (multiple transactions)  
    pub fn simulate_bundle(
        &self,
        transactions: Vec<(Address, Address, Bytes, U256)>,
        executor_address: Address,
        initial_balance: U256,
    ) -> SimulationResult {
        let mut db = CacheDB::new(EmptyDB::default());
        
        let executor_info = AccountInfo {
            balance: initial_balance,
            nonce: 0,
            code_hash: B256::ZERO,
            code: None,
        };
        db.insert_account_info(executor_address, executor_info);

        let mut total_gas_used = 0u64;
        let mut all_logs = Vec::new();

        for (from, to, calldata, value) in transactions {
            let mut tx = TxEnv::default();
            tx.caller = from;
            tx.kind = TxKind::Call(to);
            tx.data = calldata;
            tx.value = value;
            tx.gas_limit = 1_500_000;
            tx.gas_price = self.base_fee.saturating_add(2_000_000_000);

            let mut evm = Context::mainnet()
                .modify_cfg_chained(|cfg| {
                    cfg.chain_id = self.chain_id;
                    cfg.spec = SpecId::OSAKA;
                })
                .modify_block_chained(|block| {
                    block.number = U256::from(self.block_number);
                    block.basefee = u64::try_from(self.base_fee).unwrap_or(u64::MAX);
                })
                .with_db(&mut db)
                .build_mainnet();

            match evm.transact_commit(tx) {
                Ok(exec_result) => {
                    match exec_result {
                        ExecutionResult::Success { gas_used, logs, .. } => {
                            total_gas_used += gas_used;
                            for log in logs {
                                all_logs.push(SimulatedLog {
                                    address: log.address,
                                    topics: log.topics().to_vec(),
                                    data: Bytes::copy_from_slice(log.data.data.as_ref()),
                                });
                            }
                        }
                        ExecutionResult::Revert { output, .. } => {
                            return SimulationResult {
                                success: false,
                                gas_used: total_gas_used,
                                profit_wei: U256::ZERO,
                                revert_reason: Some(decode_revert_reason(&output)),
                                logs: all_logs,
                            };
                        }
                        ExecutionResult::Halt { reason, .. } => {
                            return SimulationResult {
                                success: false,
                                gas_used: total_gas_used,
                                profit_wei: U256::ZERO,
                                revert_reason: Some(format!("Halt: {:?}", reason)),
                                logs: all_logs,
                            };
                        }
                    }
                }
                Err(e) => {
                    return SimulationResult {
                        success: false,
                        gas_used: total_gas_used,
                        profit_wei: U256::ZERO,
                        revert_reason: Some(format!("EVM error: {:?}", e)),
                        logs: all_logs,
                    };
                }
            }
        }

        let final_balance = db.cache.accounts.get(&executor_address)
            .map(|acc| acc.info.balance)
            .unwrap_or(U256::ZERO);
        
        let profit = final_balance.saturating_sub(initial_balance);

        SimulationResult {
            success: true,
            gas_used: total_gas_used,
            profit_wei: profit,
            revert_reason: None,
            logs: all_logs,
        }
    }
}

fn decode_revert_reason(output: &Bytes) -> String {
    if output.len() < 4 {
        return "Unknown revert".to_string();
    }

    if output[0..4] == [0x08, 0xc3, 0x79, 0xa0] && output.len() >= 68 {
        let len_offset = 36;
        if output.len() >= len_offset + 32 {
            let len = U256::from_be_slice(&output[len_offset..len_offset + 32]).to::<usize>();
            let str_start = len_offset + 32;
            if output.len() >= str_start + len {
                if let Ok(s) = String::from_utf8(output[str_start..str_start + len].to_vec()) {
                    return s;
                }
            }
        }
    }

    if output[0..4] == [0x4e, 0x48, 0x7b, 0x71] && output.len() >= 36 {
        let code = U256::from_be_slice(&output[4..36]);
        return match code.to::<u64>() {
            0x01 => "Panic: assert failed".to_string(),
            0x11 => "Panic: arithmetic overflow".to_string(),
            0x12 => "Panic: division by zero".to_string(),
            0x32 => "Panic: array index out of bounds".to_string(),
            _ => format!("Panic code: {}", code),
        };
    }

    format!("Revert: 0x{}", hex::encode(&output[..output.len().min(64)]))
}
