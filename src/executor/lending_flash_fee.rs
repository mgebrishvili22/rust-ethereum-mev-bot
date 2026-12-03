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
    contract ILendingFlashPremiumReader {
        function FLASHLOAN_PREMIUM_TOTAL() external view returns (uint128);
    }
}

/// Mainnet Pool addresses used by the active Solidity executor source.
///
/// Aave's executor-side pool is an immutable constructor argument, so this
/// source address does not prove that a deployed executor uses the same pool.
/// Runtime executor identity remains a separate readiness gate.
const AAVE_V3_POOL: Address = address!("87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2");
const SPARK_POOL: Address = address!("C13e21B648A5Ee794902342038FF3aDAB66BE987");

/// Both Pool implementations expose this value in basis points, with 10,000
/// bps representing 100%. Values above that are treated as malformed and fail
/// closed instead of being narrowed or saturated into a misleading fee.
pub const MAX_FLASH_PREMIUM_BPS: u32 = 10_000;
const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const MAX_AGE: Duration = Duration::from_secs(18);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LendingFlashFeeSource {
    AaveV3,
    Spark,
}

impl LendingFlashFeeSource {
    fn pool_address(self) -> Address {
        match self {
            Self::AaveV3 => AAVE_V3_POOL,
            Self::Spark => SPARK_POOL,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::AaveV3 => "AaveV3",
            Self::Spark => "Spark",
        }
    }
}

#[derive(Clone, Copy)]
struct FlashPremiumSnapshot {
    premium_bps: u32,
    block_number: u64,
    block_hash: B256,
    observed_at: Instant,
}

#[derive(Clone, Default)]
pub struct LendingFlashPremiumCache {
    aave_v3: Arc<RwLock<Option<FlashPremiumSnapshot>>>,
    spark: Arc<RwLock<Option<FlashPremiumSnapshot>>>,
}

impl LendingFlashPremiumCache {
    fn snapshot_slot(&self, source: LendingFlashFeeSource) -> &RwLock<Option<FlashPremiumSnapshot>> {
        match source {
            LendingFlashFeeSource::AaveV3 => &self.aave_v3,
            LendingFlashFeeSource::Spark => &self.spark,
        }
    }

    /// Return a premium only when it was fetched for the exact current head
    /// hash and remains fresh. No route evaluation performs an RPC read.
    pub fn premium_bps_for_head(
        &self,
        source: LendingFlashFeeSource,
        current_block: u64,
        current_hash: B256,
    ) -> Option<u32> {
        let snapshot = (*self.snapshot_slot(source).read())?;
        (snapshot.block_number == current_block
            && snapshot.block_hash == current_hash
            && snapshot.observed_at.elapsed() <= MAX_AGE
            && snapshot.premium_bps <= MAX_FLASH_PREMIUM_BPS)
            .then_some(snapshot.premium_bps)
    }

    /// Convert a basis-point premium to raw token units, rounding up so sizing
    /// never underestimates the repayment due to integer division.
    pub fn fee_amount_ceil(principal: U256, premium_bps: u32) -> Option<U256> {
        if premium_bps > MAX_FLASH_PREMIUM_BPS {
            return None;
        }
        if principal.is_zero() || premium_bps == 0 {
            return Some(U256::ZERO);
        }
        Some(
            principal
                .checked_mul(U256::from(premium_bps))?
                .checked_add(U256::from(9_999u64))?
                / U256::from(10_000u64),
        )
    }

    fn store_snapshot(
        &self,
        source: LendingFlashFeeSource,
        premium_bps: u32,
        block_number: u64,
        block_hash: B256,
    ) {
        *self.snapshot_slot(source).write() = Some(FlashPremiumSnapshot {
            premium_bps,
            block_number,
            block_hash,
            observed_at: Instant::now(),
        });
    }

    fn clear_snapshot(&self, source: LendingFlashFeeSource) {
        *self.snapshot_slot(source).write() = None;
    }

    pub fn start_refresh(&self, state: Arc<State>, provider: Arc<RootProvider>) {
        if state.chain_id != 1 {
            info!(
                "[LENDING-FLASH-PREMIUM] disabled chain_id={} reason=mainnet_readers_only",
                state.chain_id
            );
            return;
        }

        let cache = self.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(REFRESH_INTERVAL);
            loop {
                interval.tick().await;
                let Some(head) = state.canonical_head() else {
                    continue;
                };
                let block_number = head.number;
                let block_hash = head.hash;
                if block_number == 0 {
                    continue;
                }

                for source in [LendingFlashFeeSource::AaveV3, LendingFlashFeeSource::Spark] {
                    let cached_head_mismatch = cache
                        .snapshot_slot(source)
                        .read()
                        .as_ref()
                        .is_some_and(|snapshot| {
                            snapshot.block_number != block_number
                                || snapshot.block_hash != block_hash
                        });
                    if cached_head_mismatch {
                        cache.clear_snapshot(source);
                    }
                    let is_current = cache
                        .snapshot_slot(source)
                        .read()
                        .as_ref()
                        .is_some_and(|snapshot| {
                            snapshot.block_number == block_number
                                && snapshot.block_hash == block_hash
                                && snapshot.observed_at.elapsed() <= MAX_AGE
                        });
                    if is_current {
                        continue;
                    }

                    let block_id: BlockId = BlockId::hash_canonical(block_hash);
                    match ILendingFlashPremiumReader::new(source.pool_address(), provider.clone())
                        .FLASHLOAN_PREMIUM_TOTAL()
                        .block(block_id)
                        .call()
                        .await
                    {
                        Ok(raw_premium) => match u32::try_from(raw_premium) {
                            Ok(premium_bps) if premium_bps <= MAX_FLASH_PREMIUM_BPS => {
                                if state.canonical_head().is_none_or(|current| {
                                    current.number != block_number || current.hash != block_hash
                                }) {
                                    cache.clear_snapshot(source);
                                    warn!(
                                        "[LENDING-FLASH-PREMIUM] status=head_changed_during_refresh source={} source_block={} source_hash={:#x}",
                                        source.label(),
                                        block_number,
                                        block_hash
                                    );
                                    continue;
                                }
                                let changed = cache
                                    .snapshot_slot(source)
                                    .read()
                                    .as_ref()
                                    .is_none_or(|snapshot| {
                                        snapshot.premium_bps != premium_bps
                                            || snapshot.block_hash != block_hash
                                    });
                                cache.store_snapshot(
                                    source,
                                    premium_bps,
                                    block_number,
                                    block_hash,
                                );
                                if changed {
                                    info!(
                                        "[LENDING-FLASH-PREMIUM] source={} address={:#x} premium_bps={} source_block={} source_hash={:#x}",
                                        source.label(),
                                        source.pool_address(),
                                        premium_bps,
                                        block_number,
                                        block_hash
                                    );
                                }
                            }
                            _ => {
                                cache.clear_snapshot(source);
                                warn!(
                                    "[LENDING-FLASH-PREMIUM] status=invalid_premium source={} source_block={} source_hash={:#x}",
                                    source.label(),
                                    block_number,
                                    block_hash
                                );
                            }
                        },
                        Err(_) => {
                            // Keep a prior snapshot only while its exact-head
                            // check still matches; never substitute a rate.
                            warn!(
                                "[LENDING-FLASH-PREMIUM] status=read_failed source={} source_block={} source_hash={:#x}",
                                source.label(),
                                block_number,
                                block_hash
                            );
                        }
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FlashPremiumSnapshot, LendingFlashFeeSource, LendingFlashPremiumCache,
        MAX_FLASH_PREMIUM_BPS,
    };
    use alloy::primitives::{B256, U256};
    use std::time::{Duration, Instant};

    #[test]
    fn premium_snapshot_requires_exact_fresh_head_and_valid_range() {
        let cache = LendingFlashPremiumCache::default();
        let canonical_hash = B256::from([0x11; 32]);
        assert_eq!(
            cache.premium_bps_for_head(LendingFlashFeeSource::AaveV3, 100, canonical_hash),
            None
        );

        *cache.aave_v3.write() = Some(FlashPremiumSnapshot {
            premium_bps: 9,
            block_number: 100,
            block_hash: canonical_hash,
            observed_at: Instant::now(),
        });
        assert_eq!(
            cache.premium_bps_for_head(LendingFlashFeeSource::AaveV3, 100, canonical_hash),
            Some(9)
        );
        assert_eq!(
            cache.premium_bps_for_head(LendingFlashFeeSource::AaveV3, 101, canonical_hash),
            None
        );
        assert_eq!(
            cache.premium_bps_for_head(
                LendingFlashFeeSource::AaveV3,
                100,
                B256::from([0x22; 32]),
            ),
            None
        );

        *cache.spark.write() = Some(FlashPremiumSnapshot {
            premium_bps: MAX_FLASH_PREMIUM_BPS + 1,
            block_number: 100,
            block_hash: canonical_hash,
            observed_at: Instant::now(),
        });
        assert_eq!(
            cache.premium_bps_for_head(LendingFlashFeeSource::Spark, 100, canonical_hash),
            None
        );
    }

    #[test]
    fn stale_snapshot_is_rejected() {
        let cache = LendingFlashPremiumCache::default();
        *cache.spark.write() = Some(FlashPremiumSnapshot {
            premium_bps: 5,
            block_number: 100,
            block_hash: B256::from([0x11; 32]),
            observed_at: Instant::now() - Duration::from_secs(19),
        });
        assert_eq!(
            cache.premium_bps_for_head(
                LendingFlashFeeSource::Spark,
                100,
                B256::from([0x11; 32]),
            ),
            None
        );
    }

    #[test]
    fn premium_conversion_rounds_up_and_checks_range() {
        assert_eq!(
            LendingFlashPremiumCache::fee_amount_ceil(U256::from(10_000u64), 1),
            Some(U256::from(1u8))
        );
        assert_eq!(
            LendingFlashPremiumCache::fee_amount_ceil(U256::from(10_001u64), 1),
            Some(U256::from(2u8))
        );
        assert_eq!(
            LendingFlashPremiumCache::fee_amount_ceil(U256::from(1_000_000u64), 50),
            Some(U256::from(5_000u64))
        );
        assert_eq!(
            LendingFlashPremiumCache::fee_amount_ceil(U256::from(1u8), MAX_FLASH_PREMIUM_BPS + 1),
            None
        );
        assert_eq!(
            LendingFlashPremiumCache::fee_amount_ceil(U256::ZERO, MAX_FLASH_PREMIUM_BPS),
            Some(U256::ZERO)
        );
    }
}
