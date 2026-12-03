//! Victim Classifier - Whale vs Retail Transaction Analysis
//!
//! Classifies pending mempool transactions to optimize MEV strategy:
//! - Whale: Large trades (>$10k), known MEV bots, smart contracts
//! - Retail: Small trades (<$1k), simple EOAs, common routers
//! - Mid-tier: $1k-$10k range
//!
//! Impact on strategy:
//! - Whale victims: Higher slippage tolerance, bigger positions, more aggressive bribe
//! - Retail victims: Lower impact, need tighter execution, lower bribe sufficient

use alloy::primitives::{Address, U256};
use tracing::debug;

/// Classification of a mempool transaction sender
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum VictimClass {
    /// Whale: >$10k trade, smart contract, known bot
    Whale,
    /// MidTier: $1k-$10k trade
    MidTier,
    /// Retail: <$1k trade, simple EOA
    Retail,
    /// Bot: Known MEV bot or arbitrage contract
    Bot,
}

/// Classification result with metadata
#[derive(Debug, Clone)]
pub struct VictimProfile {
    pub class: VictimClass,
    pub trade_size_usd: f64,
    pub is_contract: bool,
    pub gas_price_ratio: f64,   // vs current base fee (>2x = aggressive)
    pub slippage_tolerance: f64, // estimated from swap params
    pub confidence: f64,         // 0.0-1.0
}

/// Known MEV bot / aggregator addresses (top searchers on Ethereum)
const KNOWN_BOTS: &[&str] = &[
    "d8dA6BF26964aF9D7eEd9e03E53415D37aA96045", // vitalik.eth (just for testing)
    "3328F7f4A1D1C57c35df56bBf0c9dCAFCA309C49", // Banana Gun router
    "6b75d8AF000000e20B7a7DDf000Ba900b4009A80", // jaredfromsubway.eth
    "A69babEF1cA67A37Ffaf7a485DfFF3382056e78C", // Maestro router
    "80a64c6D7f12C47B7c66c5B4E20E72bc0dB9bdA7", // Unibot router
];

/// Known DEX aggregator routers (high slippage tolerance, large orders)
const AGGREGATOR_ROUTERS: &[&str] = &[
    "1111111254EEB25477B68fb85Ed929f73A960582", // 1inch v5
    "DEF171Fe48CF0115B1d80b88dc8eAB59176FEe57", // Paraswap
    "6131B5fae19EA4f9D964eAc0408E4408b66337b5", // KyberSwap
    "E592427A0AEce92De3Edee1F18E0157C05861564", // Uniswap V3 Router
    "3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD", // Uniswap Universal Router
    "Ef1c6E67703c7BD7107eed8303Fbe6EC2554BF6B", // 0x Exchange Proxy
];

impl VictimProfile {
    /// Classify a pending transaction
    pub fn classify(
        from: Address,
        to: Option<Address>,
        _value: U256,
        gas_price: u128,
        current_base_fee: u128,
        trade_size_usd: f64,
        input_len: usize,
    ) -> Self {
        let is_contract_call = input_len > 4; // has calldata beyond selector
        let gas_price_ratio = if current_base_fee > 0 {
            gas_price as f64 / current_base_fee as f64
        } else {
            1.0
        };

        // Check if sender is known bot
        let from_hex = format!("{:?}", from);
        let is_known_bot = KNOWN_BOTS.iter().any(|bot| {
            from_hex.to_lowercase().contains(&bot.to_lowercase())
        });

        // Check if destination is aggregator
        let is_aggregator = if let Some(to_addr) = to {
            let to_hex = format!("{:?}", to_addr);
            AGGREGATOR_ROUTERS.iter().any(|agg| {
                to_hex.to_lowercase().contains(&agg.to_lowercase())
            })
        } else {
            false
        };

        // Estimate slippage tolerance from gas price behavior
        // Aggressive gas = higher slippage tolerance
        let slippage_tolerance = if gas_price_ratio > 3.0 {
            0.05 // 5% - very aggressive, likely bot
        } else if gas_price_ratio > 2.0 {
            0.03 // 3% - whale or experienced trader
        } else if gas_price_ratio > 1.5 {
            0.01 // 1% - normal user
        } else {
            0.005 // 0.5% - default/retail
        };

        // Classification logic
        let (class, confidence) = if is_known_bot {
            (VictimClass::Bot, 0.95)
        } else if trade_size_usd > 50_000.0 {
            (VictimClass::Whale, 0.90)
        } else if trade_size_usd > 10_000.0 {
            if gas_price_ratio > 2.0 || is_aggregator {
                (VictimClass::Whale, 0.80)
            } else {
                (VictimClass::MidTier, 0.75)
            }
        } else if trade_size_usd > 1_000.0 {
            (VictimClass::MidTier, 0.70)
        } else {
            (VictimClass::Retail, 0.85)
        };

        debug!(
            "VICTIM_CLASS: {} | ${:.0} | gas_ratio={:.1}x | class={:?} | conf={:.0}%",
            from, trade_size_usd, gas_price_ratio, class, confidence * 100.0
        );

        Self {
            class,
            trade_size_usd,
            is_contract: is_contract_call,
            gas_price_ratio,
            slippage_tolerance,
            confidence,
        }
    }

    /// Get JIT position sizing multiplier based on victim class
    /// Whale = can provide more liquidity (higher fees captured)
    /// Retail = smaller position (lower risk)
    pub fn jit_sizing_multiplier(&self) -> f64 {
        match self.class {
            VictimClass::Whale => 2.5,    // Aggressive: capture max fees
            VictimClass::MidTier => 1.5,  // Standard
            VictimClass::Retail => 0.8,   // Conservative: lower risk
            VictimClass::Bot => 0.3,      // Very conservative: bots may be adversarial
        }
    }

    /// Get bribe adjustment for this victim type
    /// Higher for whales (more competition), lower for retail
    pub fn bribe_adjustment_pct(&self) -> i8 {
        match self.class {
            VictimClass::Whale => 15,    // +15% bribe for whale competition
            VictimClass::MidTier => 5,   // +5%
            VictimClass::Retail => -5,   // -5% (less competition)
            VictimClass::Bot => 20,      // +20% (fierce competition against other bots)
        }
    }

    /// Should we even attempt MEV against this victim?
    pub fn should_attempt(&self) -> bool {
        match self.class {
            VictimClass::Bot => false,     // Don't MEV bots (they'll counter)
            VictimClass::Whale => true,    // Best target
            VictimClass::MidTier => true,  // Good target
            VictimClass::Retail => true,   // Small but steady
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::address;

    #[test]
    fn test_whale_classification() {
        let profile = VictimProfile::classify(
            address!("0000000000000000000000000000000000000001"),
            None,
            U256::ZERO,
            60_000_000_000, // 60 gwei
            30_000_000_000, // 30 gwei base
            25_000.0,       // $25k trade
            100,
        );
        assert_eq!(profile.class, VictimClass::Whale);
        assert!(profile.jit_sizing_multiplier() > 2.0);
    }

    #[test]
    fn test_retail_classification() {
        let profile = VictimProfile::classify(
            address!("0000000000000000000000000000000000000002"),
            None,
            U256::ZERO,
            32_000_000_000, // 32 gwei
            30_000_000_000, // 30 gwei base
            500.0,          // $500 trade
            68,
        );
        assert_eq!(profile.class, VictimClass::Retail);
        assert!(profile.jit_sizing_multiplier() < 1.0);
    }
}
