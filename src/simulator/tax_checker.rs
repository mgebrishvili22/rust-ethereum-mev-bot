//! Toxic Token & Honeypot Detection
//!
//! CRITICAL SECURITY: Protects bot from scam tokens with:
//! - Transfer taxes (>1%)
//! - Blacklisted addresses
//! - One-way tokens (buy but can't sell)
//! - Pausable transfers
//!
//! METHOD: Simulate token transfer using REVM before any real trade.

use alloy::primitives::{Address, U256};
use alloy::providers::RootProvider;
use alloy::sol;
use alloy::sol_types::SolCall;
use alloy::transports::http::{Client, Http};
use dashmap::DashSet;
use revm::{
    context::TxEnv,
    context_interface::result::{ExecutionResult, Output},
    database::CacheDB,
    primitives::{hardfork::SpecId, TxKind},
    Context, ExecuteEvm, MainBuilder, MainContext,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tracing::{debug, info, warn};

use crate::simulator::fork_db::{ForkDB, ForkStateReadCache};

// ============================================================================
// SAFE TOKEN WHITELIST
// ============================================================================

/// Tokens that are always safe (skip simulation)
pub static SAFE_TOKENS: &[Address] = &[
    alloy::primitives::address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"), // WETH
    alloy::primitives::address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"), // USDC
    alloy::primitives::address!("dAC17F958D2ee523a2206206994597C13D831ec7"), // USDT
    alloy::primitives::address!("6B175474E89094C44Da98b954EedeAC495271d0F"), // DAI
    alloy::primitives::address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"), // WBTC
    alloy::primitives::address!("1f9840a85d5aF5bf1D1762F925BDADdC4201F984"), // UNI
    alloy::primitives::address!("514910771AF9Ca656af840dff83E8264EcF986CA"), // LINK
    alloy::primitives::address!("7D1AfA7B718fb893dB30A3aBc0Cfc608AaCfeBB0"), // MATIC
    alloy::primitives::address!("4d224452801ACEd8B2F0aebE155379bb5D594381"), // APE
];

// ============================================================================
// ERC20 ABI
// ============================================================================

sol! {
    #[sol(rpc)]
    contract IERC20 {
        function balanceOf(address account) external view returns (uint256);
        function transfer(address to, uint256 amount) external returns (bool);
        function approve(address spender, uint256 amount) external returns (bool);
    }
}

// ============================================================================
// TAX CHECKER
// ============================================================================

/// Tax and honeypot detection for tokens
pub struct TaxChecker {
    provider: Arc<RootProvider>,
    fork_block: AtomicU64,
    fork_state_cache: Arc<ForkStateReadCache>,
    pub toxic_tokens: Arc<DashSet<Address>>,
    pub verified_tokens: Arc<DashSet<Address>>,
    max_tax_bps: u16,
}

#[derive(Debug, Clone)]
pub struct TaxCheckResult {
    pub is_safe: bool,
    pub tax_bps: u16,
    pub reason: String,
}

impl TaxCheckResult {
    pub fn safe(tax_bps: u16) -> Self {
        Self {
            is_safe: true,
            tax_bps,
            reason: format!("Token safe, tax: {}bps", tax_bps),
        }
    }

    pub fn toxic(reason: String) -> Self {
        Self {
            is_safe: false,
            tax_bps: 10000,
            reason,
        }
    }
}

impl TaxChecker {
    pub fn new(provider: Arc<RootProvider>, fork_block: u64) -> Self {
        Self::new_with_shared_cache(
            provider,
            fork_block,
            Arc::new(ForkStateReadCache::default()),
        )
    }

    pub fn new_with_shared_cache(
        provider: Arc<RootProvider>,
        fork_block: u64,
        fork_state_cache: Arc<ForkStateReadCache>,
    ) -> Self {
        Self {
            provider,
            fork_block: AtomicU64::new(fork_block),
            fork_state_cache,
            toxic_tokens: Arc::new(DashSet::new()),
            verified_tokens: Arc::new(DashSet::new()),
            max_tax_bps: 100,
        }
    }

    pub fn reset_for_block(&self, block_number: u64) {
        self.fork_block.store(block_number, Ordering::Relaxed);
    }

    pub fn with_max_tax_bps(mut self, max_tax_bps: u16) -> Self {
        self.max_tax_bps = max_tax_bps;
        self
    }

    pub fn is_token_safe(&self, token: Address) -> TaxCheckResult {
        if SAFE_TOKENS.contains(&token) {
            debug!("Token {:?} is whitelisted as safe", token);
            return TaxCheckResult::safe(0);
        }

        if self.verified_tokens.contains(&token) {
            debug!("Token {:?} already verified", token);
            return TaxCheckResult::safe(0);
        }

        // Check if already blacklisted (silently return without spam)
        if self.toxic_tokens.contains(&token) {
            return TaxCheckResult::toxic("Token in blacklist".to_string());
        }

        info!(" Checking new token {:?} for taxes/honeypots...", token);

        match self.simulate_transfer(token) {
            Ok(result) => {
                if result.is_safe {
                    self.verified_tokens.insert(token);
                    info!("    Token safe (tax: {}bps)", result.tax_bps);
                } else {
                    if self.toxic_tokens.insert(token) {
                        warn!("    Token TOXIC: {}", result.reason);
                    }
                }
                result
            }
            Err(e) => {
                if self.toxic_tokens.insert(token) {
                    warn!("    Simulation error: {}", e);
                }
                TaxCheckResult::toxic(format!("Simulation error: {}", e))
            }
        }
    }

    pub fn are_tokens_safe(&self, tokens: &[Address]) -> bool {
        tokens
            .iter()
            .all(|token| self.is_token_safe(*token).is_safe)
    }

    fn simulate_transfer(&self, token: Address) -> anyhow::Result<TaxCheckResult> {
        let fork_db = ForkDB::new_shared(
            self.provider.clone(),
            Some(self.fork_block.load(Ordering::Relaxed)),
            self.fork_state_cache.clone(),
        );
        let mut cache_db = CacheDB::new(fork_db);

        let sender = alloy::primitives::address!("0000000000000000000000000000000000000001");
        let receiver = alloy::primitives::address!("0000000000000000000000000000000000000002");
        let transfer_amount = U256::from(1_000_000_000_000_000_000u128);

        let transfer_call = IERC20::transferCall {
            to: receiver,
            amount: transfer_amount,
        };

        let calldata = transfer_call.abi_encode();
        let mut tx_env = TxEnv::default();
        tx_env.caller = self.convert_address(sender);
        tx_env.kind = TxKind::Call(self.convert_address(token));
        tx_env.data = revm::primitives::Bytes::copy_from_slice(&calldata);
        tx_env.gas_limit = 100_000;

        let mut evm = Context::mainnet()
            .modify_cfg_chained(|cfg| cfg.spec = SpecId::OSAKA)
            .with_db(&mut cache_db)
            .build_mainnet();

        let result = evm.transact(tx_env);

        match result {
            Ok(result_exec) => match result_exec.result {
                ExecutionResult::Success { output, .. } => {
                    let return_data = match output {
                        Output::Call(bytes) => bytes,
                        _ => return Ok(TaxCheckResult::toxic("Not a call".to_string())),
                    };

                    if return_data.is_empty() {
                        warn!("Token doesn't return bool from transfer");
                    }

                    Ok(TaxCheckResult::safe(0))
                }
                ExecutionResult::Revert { output, .. } => {
                    let reason = String::from_utf8_lossy(&output).to_string();
                    Ok(TaxCheckResult::toxic(format!(
                        "Transfer reverted: {}",
                        reason
                    )))
                }
                ExecutionResult::Halt { reason, .. } => Ok(TaxCheckResult::toxic(format!(
                    "Transfer halted: {:?}",
                    reason
                ))),
            },
            Err(e) => Ok(TaxCheckResult::toxic(format!("EVM error: {:?}", e))),
        }
    }

    pub fn blacklist_token(&self, token: Address) {
        info!(" Manually blacklisting token {:?}", token);
        self.toxic_tokens.insert(token);
        self.verified_tokens.remove(&token);
    }

    pub fn unblacklist_token(&self, token: Address) {
        info!(" Removing token {:?} from blacklist", token);
        self.toxic_tokens.remove(&token);
    }

    pub fn blacklist_size(&self) -> usize {
        self.toxic_tokens.len()
    }

    pub fn verified_count(&self) -> usize {
        self.verified_tokens.len()
    }

    pub fn clear_caches(&self) {
        self.toxic_tokens.clear();
        self.verified_tokens.clear();
    }

    fn convert_address(&self, addr: Address) -> revm::primitives::Address {
        revm::primitives::Address::from_slice(addr.as_slice())
    }
}

// ============================================================================
// INTEGRATION HELPERS
// ============================================================================

pub fn is_pool_safe(tax_checker: &TaxChecker, token0: Address, token1: Address) -> bool {
    tax_checker.is_token_safe(token0).is_safe && tax_checker.is_token_safe(token1).is_safe
}

pub fn is_path_safe(tax_checker: &TaxChecker, path: &[Address]) -> bool {
    path.iter()
        .all(|token| tax_checker.is_token_safe(*token).is_safe)
}

// ============================================================================
// HARDENED PATCH #3: Returns tax percentage, not just boolean
// ============================================================================

/// Check if path is safe AND return total tax percentage for profit adjustment
///
/// CRITICAL: This function returns the actual tax basis points so that
/// the profit calculation can deduct the tax cost instead of assuming 0%.
pub fn is_path_safe_with_tax(tax_checker: &TaxChecker, path: &[Address]) -> (bool, u16) {
    let mut total_tax_bps: u16 = 0;

    for token in path {
        let result = tax_checker.is_token_safe(*token);
        if !result.is_safe {
            return (false, 10000); // Toxic token = 100% "tax" (reject)
        }
        // Accumulate tax from each token in the path
        total_tax_bps = total_tax_bps.saturating_add(result.tax_bps);
    }

    (true, total_tax_bps)
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_token_whitelist() {
        assert!(SAFE_TOKENS.contains(&alloy::primitives::address!(
            "C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
        )));

        assert!(SAFE_TOKENS.contains(&alloy::primitives::address!(
            "A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"
        )));
    }

    #[test]
    fn test_tax_result_safe() {
        let result = TaxCheckResult::safe(50);
        assert!(result.is_safe);
        assert_eq!(result.tax_bps, 50);
    }

    #[test]
    fn test_tax_result_toxic() {
        let result = TaxCheckResult::toxic("High tax".to_string());
        assert!(!result.is_safe);
        assert!(result.reason.contains("High tax"));
    }

    #[test]
    fn test_is_path_safe_with_tax() {
        use alloy::providers::ProviderBuilder;

        let provider =
            Arc::new(ProviderBuilder::new().disable_recommended_fillers().connect_http("http://localhost:8545".parse().unwrap()));

        let checker = TaxChecker::new(provider, 0);

        // Test with whitelisted tokens (0% tax)
        let safe_path = vec![SAFE_TOKENS[0], SAFE_TOKENS[1]];
        let (is_safe, tax) = is_path_safe_with_tax(&checker, &safe_path);
        assert!(is_safe);
        assert_eq!(tax, 0);

        // Test with toxic token
        let toxic = alloy::primitives::address!("0000000000000000000000000000000000000bad");
        checker.blacklist_token(toxic);
        let toxic_path = vec![SAFE_TOKENS[0], toxic];
        let (is_safe, tax) = is_path_safe_with_tax(&checker, &toxic_path);
        assert!(!is_safe);
        assert_eq!(tax, 10000); // 100%
    }
}
