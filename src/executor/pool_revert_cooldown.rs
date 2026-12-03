//! Short-lived suppression for V2 pools on routes that fail during swap execution.
//!
//! A K revert can be caused by stale reserves, input transfer taxes, or a bad
//! amount estimate. The executor contract can also wrap nested pool errors in
//! `SwapFailed()`. Neither is sufficient evidence to blacklist a token, so only
//! the V2 pools in the failed route are cooled down and retried shortly afterward.

use alloy::primitives::Address;
use dashmap::DashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static COOLDOWNS: OnceLock<DashMap<Address, Instant>> = OnceLock::new();

fn cooldowns() -> &'static DashMap<Address, Instant> {
    COOLDOWNS.get_or_init(DashMap::new)
}

pub(crate) fn revert_cooldown_seconds() -> u64 {
    std::env::var("MEV_V2_REVERT_COOLDOWN_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(20)
        .clamp(5, 120)
}

pub(crate) fn mark_failed_v2_pools(pools: &[Address], cooldown: Duration) -> usize {
    if pools.is_empty() || cooldown.is_zero() {
        return 0;
    }

    let now = Instant::now();
    let expires_at = now + cooldown;
    let cache = cooldowns();
    cache.retain(|_, expiry| *expiry > now);

    let mut marked = 0;
    for pool in pools.iter().copied() {
        if pool != Address::ZERO {
            cache.insert(pool, expires_at);
            marked += 1;
        }
    }
    marked
}

pub(crate) fn is_in_revert_cooldown(pool: Address) -> bool {
    cooldowns()
        .get(&pool)
        .map(|expiry| *expiry > Instant::now())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revert_cooldown_is_temporary_and_pool_scoped() {
        let failed_pool: Address = "0x000000000000000000000000000000000000a101"
            .parse()
            .unwrap();
        let other_pool: Address = "0x000000000000000000000000000000000000a102"
            .parse()
            .unwrap();

        assert_eq!(
            mark_failed_v2_pools(&[failed_pool], Duration::from_secs(2)),
            1
        );
        assert!(is_in_revert_cooldown(failed_pool));
        assert!(!is_in_revert_cooldown(other_pool));

        assert_eq!(mark_failed_v2_pools(&[other_pool], Duration::ZERO), 0);
        assert!(!is_in_revert_cooldown(other_pool));
    }
}
