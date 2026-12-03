//! Token Blacklist Manager - Protect against honeypots and scam tokens
//! Essential for avoiding losses from malicious tokens

use alloy::primitives::{Address, U256};
use serde::{Serialize, Deserialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Token safety status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TokenSafety {
    Safe,
    Suspicious,
    Dangerous,
    Honeypot,
    Unknown,
}

/// Token risk factors
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenRisk {
    pub token: Address,
    pub safety: TokenSafety,
    pub risk_score: u8, // 0-100
    pub factors: Vec<RiskFactor>,
    pub last_checked: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RiskFactor {
    NoLiquidity,
    LowLiquidity,
    HighTax,
    TransferPaused,
    OwnerCanMint,
    HiddenMint,
    ProxyCantrade,
    SellDisabled,
    Honeypot,
    ModifiableTax,
    TradingNotOpen,
    Blacklisted,
    ExternalCall,
    AntiWhale,
    CantSellAll,
    Unknown(String),
}

impl RiskFactor {
    pub fn risk_weight(&self) -> u8 {
        match self {
            RiskFactor::SellDisabled => 100,
            RiskFactor::Honeypot => 100,
            RiskFactor::TransferPaused => 90,
            RiskFactor::HighTax => 80,
            RiskFactor::HiddenMint => 70,
            RiskFactor::OwnerCanMint => 60,
            RiskFactor::ModifiableTax => 50,
            RiskFactor::Blacklisted => 50,
            RiskFactor::ExternalCall => 40,
            RiskFactor::CantSellAll => 40,
            RiskFactor::AntiWhale => 30,
            RiskFactor::TradingNotOpen => 20,
            RiskFactor::LowLiquidity => 15,
            RiskFactor::NoLiquidity => 10,
            RiskFactor::ProxyCantrade => 10,
            RiskFactor::Unknown(_) => 5,
        }
    }
}

pub struct TokenBlacklistManager {
    /// Permanent blacklist
    pub(crate) blacklist: RwLock<HashSet<Address>>,
    /// Whitelist (trusted tokens)
    pub(crate) whitelist: RwLock<HashSet<Address>>,
    /// Risk assessments
    pub(crate) risks: RwLock<HashMap<Address, TokenRisk>>,
    /// Stats
    pub(crate) stats: RwLock<BlacklistStats>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BlacklistStats {
    pub tokens_checked: u64,
    pub honeypots_detected: u64,
    pub losses_prevented: U256,
}

impl TokenBlacklistManager {
    pub fn new() -> Self {
        let mut whitelist = HashSet::new();
        let mut blacklist = HashSet::new();
        let mut risks = HashMap::new();

        // Add known safe tokens
        let safe_tokens = [
            "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", // WETH
            "0xdAC17F958D2ee523a2206206994597C13D831ec7", // USDT
            "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48", // USDC
            "0x6B175474E89094C44Da98b954EescdeCB5BDE6Fb", // DAI
            "0x2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599", // WBTC
            "0x514910771AF9Ca656af840dff83E8264EcF986CA", // LINK
            "0x1f9840a85d5aF5bf1D1762F925BDADdC4201F984", // UNI
            "0x7Fc66500c84A76Ad7e9c93437bFc5Ac33E2DDaE9", // AAVE
        ];

        for addr in safe_tokens {
            if let Ok(a) = addr.parse::<Address>() {
                whitelist.insert(a);
            }
        }

        // Add known scam/problematic tokens
        let blacklisted = [
            "0xb2617246d0c6c0087f18703d576831899ca94f01", // ZIG - Phantom profits / probe rejects
        ];

        for addr in blacklisted {
            if let Ok(a) = addr.parse::<Address>() {
                let risk = TokenRisk {
                    token: a,
                    safety: TokenSafety::Honeypot,
                    risk_score: 100,
                    factors: vec![RiskFactor::Blacklisted],
                    last_checked: 0,
                };
                risks.insert(a, risk);
                blacklist.insert(a);
            }
        }

        Self {
            blacklist: RwLock::new(blacklist),
            whitelist: RwLock::new(whitelist),
            risks: RwLock::new(risks),
            stats: RwLock::new(BlacklistStats::default()),
        }
    }

    /// Check if token is safe to trade
    pub async fn is_safe(&self, token: Address) -> bool {
        // Whitelist check
        if self.whitelist.read().await.contains(&token) {
            return true;
        }

        // Blacklist check
        if self.blacklist.read().await.contains(&token) {
            return false;
        }

        // Risk check
        if let Some(risk) = self.risks.read().await.get(&token) {
            return risk.safety == TokenSafety::Safe || risk.risk_score < 30;
        }

        // Unknown - be cautious
        false
    }

    /// Get token safety level
    pub async fn get_safety(&self, token: Address) -> TokenSafety {
        if self.whitelist.read().await.contains(&token) {
            return TokenSafety::Safe;
        }
        if self.blacklist.read().await.contains(&token) {
            return TokenSafety::Honeypot;
        }
        if let Some(risk) = self.risks.read().await.get(&token) {
            return risk.safety;
        }
        TokenSafety::Unknown
    }

    /// Add token to blacklist
    pub async fn blacklist_token(&self, token: Address, reason: &str) {
        self.blacklist.write().await.insert(token);

        let risk = TokenRisk {
            token,
            safety: TokenSafety::Honeypot,
            risk_score: 100,
            factors: vec![RiskFactor::Unknown(reason.to_string())],
            last_checked: 0,
        };
        self.risks.write().await.insert(token, risk);

        let mut stats = self.stats.write().await;
        stats.honeypots_detected += 1;
    }

    /// Add token to whitelist
    pub async fn whitelist_token(&self, token: Address) {
        self.whitelist.write().await.insert(token);
        self.blacklist.write().await.remove(&token);
    }

    /// Record risk assessment
    pub async fn record_risk(&self, risk: TokenRisk) {
        let token = risk.token;

        if risk.safety == TokenSafety::Honeypot {
            self.blacklist.write().await.insert(token);
            let mut stats = self.stats.write().await;
            stats.honeypots_detected += 1;
        }

        self.risks.write().await.insert(token, risk);
        self.stats.write().await.tokens_checked += 1;
    }

    /// Calculate risk score from factors
    pub fn calculate_risk_score(factors: &[RiskFactor]) -> u8 {
        let total: u32 = factors.iter().map(|f| f.risk_weight() as u32).sum();
        (total.min(100)) as u8
    }

    /// Determine safety from score
    pub fn safety_from_score(score: u8) -> TokenSafety {
        match score {
            0..=20 => TokenSafety::Safe,
            21..=50 => TokenSafety::Suspicious,
            51..=80 => TokenSafety::Dangerous,
            _ => TokenSafety::Honeypot,
        }
    }

    /// Record prevented loss
    pub async fn record_prevented_loss(&self, amount: U256) {
        self.stats.write().await.losses_prevented += amount;
    }

    pub async fn stats(&self) -> BlacklistStats {
        self.stats.read().await.clone()
    }

    pub async fn blacklist_count(&self) -> usize {
        self.blacklist.read().await.len()
    }

    pub async fn whitelist_count(&self) -> usize {
        self.whitelist.read().await.len()
    }
}

impl Default for TokenBlacklistManager {
    fn default() -> Self {
        Self::new()
    }
}

pub type SharedTokenBlacklistManager = Arc<TokenBlacklistManager>;

pub fn create_token_blacklist_manager() -> SharedTokenBlacklistManager {
    Arc::new(TokenBlacklistManager::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_whitelist() {
        let manager = TokenBlacklistManager::new();

        // WETH should be safe
        let weth: Address = "0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"
            .parse()
            .unwrap();
        assert!(manager.is_safe(weth).await);
    }

    #[tokio::test]
    async fn test_blacklist() {
        let manager = TokenBlacklistManager::new();
        let scam = Address::repeat_byte(0xDE);

        manager.blacklist_token(scam, "Known scam").await;
        assert!(!manager.is_safe(scam).await);
        assert_eq!(manager.get_safety(scam).await, TokenSafety::Honeypot);
    }

    #[test]
    fn test_risk_calculation() {
        let factors = vec![RiskFactor::HighTax, RiskFactor::OwnerCanMint];
        let score = TokenBlacklistManager::calculate_risk_score(&factors);
        assert!(score > 0 && score <= 100);
    }
}
