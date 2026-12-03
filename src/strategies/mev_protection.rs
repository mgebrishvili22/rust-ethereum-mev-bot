//! MEV Protection Detector - Identify protected transactions
//! Skip transactions with MEV protection to avoid wasting gas

use alloy::primitives::{Address, Bytes, U256};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Known MEV protection mechanisms
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MevProtection {
    Flashbots,         // Private mempool
    MevBlocker,        // MEV Blocker RPC
    CowSwap,           // CoW Protocol
    UniswapX,          // UniswapX
    OneInchFusion,     // 1inch Fusion
    Matcha,            // 0x RFQ
    ParaSwap,          // ParaSwap private orders
    PrivateMempool,    // Generic private tx
    DeadlineProtected, // Very tight deadline
    SlippageProtected, // Very tight slippage
}

/// Protection detection result
#[derive(Debug, Clone)]
pub struct ProtectionResult {
    pub is_protected: bool,
    pub protections: Vec<MevProtection>,
    pub confidence: f64,
    pub reason: String,
}

/// Known addresses
pub struct KnownAddresses {
    // MEV Blocker
    pub mev_blocker: HashSet<Address>,
    // Flashbots
    pub flashbots_builder: HashSet<Address>,
    // DEX aggregators with MEV protection
    pub aggregators: HashSet<Address>,
    // Private pools
    pub private_pools: HashSet<Address>,
}

impl KnownAddresses {
    pub fn new() -> Self {
        let mut mev_blocker = HashSet::new();
        mev_blocker.insert(
            "0x98C3d3183C4b8A650614ad179A1a98be0a8d6B8E"
                .parse()
                .unwrap_or(Address::ZERO),
        );

        let mut flashbots = HashSet::new();
        flashbots.insert(
            "0xDAFEA492D9c6733ae3d56b7Ed1ADB60692c98Bc5"
                .parse()
                .unwrap_or(Address::ZERO),
        );

        let mut aggregators = HashSet::new();
        // CoW Protocol
        aggregators.insert(
            "0x9008D19f58AAbD9eD0D60971565AA8510560ab41"
                .parse()
                .unwrap_or(Address::ZERO),
        );
        // 1inch v5
        aggregators.insert(
            "0x1111111254EEB25477B68fb85Ed929f73A960582"
                .parse()
                .unwrap_or(Address::ZERO),
        );
        // UniswapX
        aggregators.insert(
            "0x6000da47483062A0D734Ba3dc7576Ce6A0B645C4"
                .parse()
                .unwrap_or(Address::ZERO),
        );

        Self {
            mev_blocker,
            flashbots_builder: flashbots,
            aggregators,
            private_pools: HashSet::new(),
        }
    }
}

impl Default for KnownAddresses {
    fn default() -> Self {
        Self::new()
    }
}

pub struct MevProtectionDetector {
    known_addresses: KnownAddresses,
    detected_private: RwLock<HashSet<Address>>,
    stats: RwLock<DetectorStats>,
}

#[derive(Debug, Clone, Default)]
pub struct DetectorStats {
    pub transactions_checked: u64,
    pub protected_found: u64,
    pub gas_saved: U256,
}

impl MevProtectionDetector {
    pub fn new() -> Self {
        Self {
            known_addresses: KnownAddresses::new(),
            detected_private: RwLock::new(HashSet::new()),
            stats: RwLock::new(DetectorStats::default()),
        }
    }

    /// Check if transaction has MEV protection
    pub async fn check_protection(
        &self,
        from: Address,
        to: Address,
        input: &Bytes,
        deadline: Option<u64>,
        current_block_timestamp: u64,
    ) -> ProtectionResult {
        let mut stats = self.stats.write().await;
        stats.transactions_checked += 1;
        drop(stats);

        let mut protections = Vec::new();
        let mut reasons = Vec::new();

        // 1. Check known aggregator addresses
        if self.known_addresses.aggregators.contains(&to) {
            if Self::is_cowswap_order(input) {
                protections.push(MevProtection::CowSwap);
                reasons.push("CoW Protocol batch auction".to_string());
            } else if Self::is_uniswapx_order(input) {
                protections.push(MevProtection::UniswapX);
                reasons.push("UniswapX Dutch auction".to_string());
            } else if Self::is_1inch_fusion(input) {
                protections.push(MevProtection::OneInchFusion);
                reasons.push("1inch Fusion resolver".to_string());
            }
        }

        // 2. Check deadline protection
        if let Some(dl) = deadline {
            if dl > 0 && dl <= current_block_timestamp + 12 {
                protections.push(MevProtection::DeadlineProtected);
                reasons.push(format!("Tight deadline: {}s", dl - current_block_timestamp));
            }
        }

        // 3. Check from address (known private tx users)
        let detected = self.detected_private.read().await;
        if detected.contains(&from) {
            protections.push(MevProtection::PrivateMempool);
            reasons.push("Previously seen private tx from this address".to_string());
        }
        drop(detected);

        // 4. Check MEV Blocker
        if self.known_addresses.mev_blocker.contains(&from) {
            protections.push(MevProtection::MevBlocker);
            reasons.push("MEV Blocker protected".to_string());
        }

        // 5. Analyze calldata for slippage
        if let Some(slippage) = Self::extract_slippage(input) {
            if slippage < 50 {
                // < 0.5%
                protections.push(MevProtection::SlippageProtected);
                reasons.push(format!("Tight slippage: {}bps", slippage));
            }
        }

        let is_protected = !protections.is_empty();
        let confidence = if is_protected {
            protections.len() as f64 * 0.3 + 0.4
        } else {
            0.0
        };

        if is_protected {
            let mut stats = self.stats.write().await;
            stats.protected_found += 1;
        }

        ProtectionResult {
            is_protected,
            protections,
            confidence: confidence.min(0.95),
            reason: reasons.join("; "),
        }
    }

    /// Mark address as using private mempool
    pub async fn mark_private(&self, address: Address) {
        self.detected_private.write().await.insert(address);
    }

    fn is_cowswap_order(input: &Bytes) -> bool {
        // CoW settle selector: 0x13d79a0b
        input.len() >= 4 && input[0..4] == [0x13, 0xd7, 0x9a, 0x0b]
    }

    fn is_uniswapx_order(input: &Bytes) -> bool {
        // Execute selector: various UniswapX methods
        input.len() >= 4
            && (
                input[0..4] == [0x3f, 0x62, 0x19, 0x2e] ||  // execute
            input[0..4] == [0x13, 0xfb, 0x72, 0xc7]
                // executeBatch
            )
    }

    fn is_1inch_fusion(input: &Bytes) -> bool {
        // Fusion resolver methods
        input.len() >= 4 && input[0..4] == [0x12, 0xaa, 0x3c, 0xaf]
    }

    fn extract_slippage(input: &Bytes) -> Option<u32> {
        // Try to extract amountOutMin from swap calldata
        // UniswapV2: swapExactTokensForTokens(uint,uint,address[],address,uint)
        if input.len() >= 68 && input[0..4] == [0x38, 0xed, 0x17, 0x39] {
            // amountOutMin at offset 36-68
            let min_out = U256::from_be_slice(&input[36..68]);
            let amount_in = U256::from_be_slice(&input[4..36]);
            if amount_in > U256::ZERO {
                let ratio = (min_out * U256::from(10000u64)) / amount_in;
                // If ratio > 9950 (99.5%), slippage < 50bps
                return Some(10000u32.saturating_sub(ratio.try_into().unwrap_or(0)));
            }
        }
        None
    }

    pub async fn stats(&self) -> DetectorStats {
        self.stats.read().await.clone()
    }
}

impl Default for MevProtectionDetector {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedMevProtectionDetector = Arc<MevProtectionDetector>;

pub fn create_mev_protection_detector() -> SharedMevProtectionDetector {
    Arc::new(MevProtectionDetector::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_cowswap_detection() {
        let detector = MevProtectionDetector::new();

        // CoW settle selector
        let input = Bytes::from(vec![0x13, 0xd7, 0x9a, 0x0b, 0x00, 0x00]);
        let cow_address: Address = "0x9008D19f58AAbD9eD0D60971565AA8510560ab41"
            .parse()
            .unwrap();

        let result = detector
            .check_protection(Address::ZERO, cow_address, &input, None, 1700000000)
            .await;

        assert!(result.is_protected);
        assert!(result.protections.contains(&MevProtection::CowSwap));
    }

    #[tokio::test]
    async fn test_deadline_protection() {
        let detector = MevProtectionDetector::new();
        let input = Bytes::new();
        let current_time = 1700000000u64;

        let result = detector
            .check_protection(
                Address::ZERO,
                Address::repeat_byte(1),
                &input,
                Some(current_time + 10),
                current_time,
            )
            .await;

        assert!(result.is_protected);
        assert!(result
            .protections
            .contains(&MevProtection::DeadlineProtected));
    }
}
