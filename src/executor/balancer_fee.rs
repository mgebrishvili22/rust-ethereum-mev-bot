use alloy::primitives::{address, Address, B256, U256};
use alloy::providers::RootProvider;
use alloy::rpc::types::BlockId;
use alloy::sol;
use parking_lot::RwLock;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::state::State;

sol! {
    #[sol(rpc)]
    contract IBalancerVaultFeeReader {
        function getProtocolFeesCollector() external view returns (address);
    }

    #[sol(rpc)]
    contract IBalancerProtocolFeesCollectorFeeReader {
        function getFlashLoanFeePercentage() external view returns (uint256);
    }
}

const BALANCER_VAULT: Address = address!("BA12222222228d8Ba445958a75a0704d566BF2C8");
const FEE_SCALE: U256 = U256::from_limbs([1_000_000_000_000_000_000, 0, 0, 0]);
const MAX_FEE: U256 = U256::from_limbs([10_000_000_000_000_000, 0, 0, 0]);
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const MAX_AGE: Duration = Duration::from_secs(18);

#[derive(Clone, Copy)]
pub struct BalancerFlashFeeSnapshot {
    pub fee_percentage: U256,
    pub block_number: u64,
    pub observed_at: Instant,
}

#[derive(Clone, Copy)]
pub struct BalancerFlashFeeHeadSnapshot {
    pub fee_percentage: U256,
    pub block_number: u64,
    pub block_hash: B256,
    pub observed_at: Instant,
}

#[derive(Clone, Default)]
pub struct BalancerFlashFeeCache {
    snapshot: Arc<RwLock<Option<BalancerFlashFeeHeadSnapshot>>>,
    state_source: Arc<RwLock<Option<Arc<State>>>>,
}

impl BalancerFlashFeeCache {
    /// Compatibility view for existing strategies, guarded by the live canonical head.
    pub fn snapshot_for_block(&self, current_block: u64) -> Option<BalancerFlashFeeSnapshot> {
        let state = self.state_source.read().clone()?;
        let head = state.canonical_head()?;
        if head.number != current_block {
            return None;
        }
        let snapshot = (*self.snapshot.read())?;
        if snapshot.block_number != head.number || snapshot.block_hash != head.hash {
            return None;
        }
        (snapshot.observed_at.elapsed() <= MAX_AGE
            && snapshot.fee_percentage <= MAX_FEE)
            .then_some(BalancerFlashFeeSnapshot {
                fee_percentage: snapshot.fee_percentage,
                block_number: snapshot.block_number,
                observed_at: snapshot.observed_at,
            })
    }

    pub fn snapshot_for_head(
        &self,
        current_block: u64,
        current_hash: B256,
    ) -> Option<BalancerFlashFeeHeadSnapshot> {
        let snapshot = (*self.snapshot.read())?;
        if snapshot.block_number != current_block || snapshot.block_hash != current_hash {
            return None;
        }
        (snapshot.observed_at.elapsed() <= MAX_AGE
            && snapshot.fee_percentage <= MAX_FEE)
            .then_some(snapshot)
    }

    pub fn fee_amount(input: U256, fee_percentage: U256) -> U256 {
        if input.is_zero() || fee_percentage.is_zero() {
            return U256::ZERO;
        }
        input
            .saturating_mul(fee_percentage)
            .saturating_add(FEE_SCALE - U256::from(1u8))
            / FEE_SCALE
    }

    pub fn start_refresh(&self, state: Arc<State>, provider: Arc<RootProvider>) {
        if state.chain_id != 1 {
            info!(
                "[BALANCER-FLASH-FEE] disabled chain_id={} reason=mainnet_reader_only",
                state.chain_id
            );
            return;
        }
        *self.state_source.write() = Some(state.clone());

        let cache = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(REFRESH_INTERVAL);
            let mut collector_address = None;
            let mut last_attempted_head: Option<(u64, B256)> = None;
            let mut last_attempted_at = Instant::now() - REFRESH_INTERVAL;

            loop {
                interval.tick().await;
                let Some(head) = state.canonical_head() else {
                    continue;
                };
                let block_number = head.number;
                let block_hash = head.hash;
                let cached_head_mismatch = cache
                    .snapshot
                    .read()
                    .as_ref()
                    .is_some_and(|snapshot| {
                        snapshot.block_number != block_number || snapshot.block_hash != block_hash
                    });
                if cached_head_mismatch {
                    *cache.snapshot.write() = None;
                }
                let cache_matches_block = cache
                    .snapshot
                    .read()
                    .as_ref()
                    .is_some_and(|snapshot| {
                        snapshot.block_number == block_number
                            && snapshot.block_hash == block_hash
                            && snapshot.observed_at.elapsed() <= MAX_AGE
                    });
                if block_number == 0
                    || cache_matches_block
                    || (last_attempted_head == Some((block_number, block_hash))
                        && last_attempted_at.elapsed() < REFRESH_INTERVAL)
                {
                    continue;
                }
                last_attempted_head = Some((block_number, block_hash));
                last_attempted_at = Instant::now();

                let block_id: BlockId = BlockId::hash_canonical(block_hash);
                let collector = match collector_address {
                    Some(address) => address,
                    None => match IBalancerVaultFeeReader::new(BALANCER_VAULT, provider.clone())
                        .getProtocolFeesCollector()
                        .block(block_id.clone())
                        .call()
                        .await
                    {
                        Ok(address) if address != Address::ZERO => {
                            collector_address = Some(address);
                            address
                        }
                        Ok(_) => {
                            warn!(
                                "[BALANCER-FLASH-FEE] status=invalid_collector block={}",
                                block_number
                            );
                            continue;
                        }
                        Err(_) => {
                            warn!(
                                "[BALANCER-FLASH-FEE] status=collector_read_failed block={}",
                                block_number
                            );
                            continue;
                        }
                    },
                };

                match IBalancerProtocolFeesCollectorFeeReader::new(collector, provider.clone())
                    .getFlashLoanFeePercentage()
                    .block(block_id)
                    .call()
                    .await
                {
                    Ok(fee_percentage) if fee_percentage <= MAX_FEE => {
                        if state.canonical_head().is_none_or(|current| {
                            current.number != block_number || current.hash != block_hash
                        }) {
                            *cache.snapshot.write() = None;
                            warn!(
                                "[BALANCER-FLASH-FEE] status=head_changed_during_refresh source_block={} source_hash={:#x}",
                                block_number, block_hash
                            );
                            continue;
                        }
                        let changed = cache
                            .snapshot
                            .read()
                            .as_ref()
                            .map(|snapshot| snapshot.fee_percentage != fee_percentage
                                || snapshot.block_hash != block_hash)
                            .unwrap_or(true);
                        *cache.snapshot.write() = Some(BalancerFlashFeeHeadSnapshot {
                            fee_percentage,
                            block_number,
                            block_hash,
                            observed_at: Instant::now(),
                        });
                        if changed {
                            info!(
                                "[BALANCER-FLASH-FEE] source=BalancerV2_ProtocolFeesCollector fee_percentage_raw={} scale=1e18 source_block={} source_hash={:#x}",
                                fee_percentage,
                                block_number,
                                block_hash
                            );
                        }
                    }
                    Ok(fee_percentage) => {
                        *cache.snapshot.write() = None;
                        warn!(
                            "[BALANCER-FLASH-FEE] status=fee_above_protocol_max fee_percentage_raw={} source_block={}",
                            fee_percentage,
                            block_number
                        );
                    }
                    Err(_) => {
                        warn!(
                            "[BALANCER-FLASH-FEE] status=fee_read_failed source_block={}",
                            block_number
                        );
                    }
                }
            }
        });
    }
}
