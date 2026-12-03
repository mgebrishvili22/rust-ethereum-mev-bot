use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrategyProfile {
    MultiHopFocus,
    Configured,
}

impl StrategyProfile {
    pub fn from_env() -> Result<Self, String> {
        let value = std::env::var("MEV_STRATEGY_PROFILE")
            .unwrap_or_else(|_| "multihop_focus".to_string());
        match value.trim().to_ascii_lowercase().as_str() {
            "multihop_focus" | "multihop" | "multi_hop" => Ok(Self::MultiHopFocus),
            "configured" => Ok(Self::Configured),
            _ => Err(format!(
                "invalid MEV_STRATEGY_PROFILE={value:?}; expected multihop_focus or configured"
            )),
        }
    }

    pub const fn is_multi_hop_focus(self) -> bool {
        matches!(self, Self::MultiHopFocus)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MultiHopFocus => "multihop_focus",
            Self::Configured => "configured",
        }
    }

    /// Fail closed for auxiliary input sources if profile parsing ever fails.
    pub fn multi_hop_focus_enabled_from_env() -> bool {
        Self::from_env().map(Self::is_multi_hop_focus).unwrap_or(true)
    }
}

/// Global configuration for the MEV bot
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Node connection settings
    pub node: NodeConfig,

    /// Strategy configurations
    pub strategies: StrategyConfig,

    /// Execution settings
    pub executor: ExecutorConfig,

    /// Simulation settings
    pub simulator: SimulatorConfig,

    /// Dry run mode - only simulate, don't broadcast
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    /// IPC path for ultra-low latency (preferred)
    pub ipc_path: Option<String>,

    /// WebSocket URL as fallback
    pub ws_url: Option<String>,

    /// HTTP RPC URL for non-critical operations
    pub http_url: String,

    /// Chain ID (1 = Mainnet)
    pub chain_id: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyConfig {
    /// Enable cyclic arbitrage (DEX triangular arb)
    pub enable_cyclic: bool,

    /// Enable atomic arbitrage
    pub enable_atomic_arb: bool,

    /// Enable flash loan arbitrage
    pub enable_flash_loan_arb: bool,

    /// Enable peg arbitrage
    pub enable_peg_arb: bool,

    /// Enable sandwich attacks
    pub enable_sandwich: bool,

    /// Enable backrun
    pub enable_backrun: bool,

    /// Enable JIT liquidity
    pub enable_jit: bool,

    /// Enable multi-hop route finder strategy
    pub enable_multi_hop: bool,

    /// Minimum profit threshold in USD
    pub min_profit_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutorConfig {
    /// Flashbots relay URL
    pub flashbots_relay_url: String,

    /// Private key for signing bundles (load from env)
    pub bundle_signer_key: String,

    /// Private key for signing transactions (the executor account)
    pub private_key: String,

    /// Executor Address (derived from private key, but good to have explicit)
    pub executor_address: String,

    /// Arbitrage Contract Address
    pub contract_address: String,

    /// Maximum gas price willing to pay (gwei)
    pub max_gas_price: u64,

    /// Priority fee (gwei)
    pub priority_fee: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulatorConfig {
    /// Number of blocks to cache for state
    pub cache_size: usize,

    /// Enable aggressive state prefetching
    pub prefetch_state: bool,

    /// Fork block to simulate from (None = latest)
    pub fork_block: Option<u64>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        dotenv::dotenv().ok();

        let http_url = std::env::var("NETHERMIND_HTTP")
            .or_else(|_| std::env::var("MAINNET_RPC_URL"))
            .unwrap_or_else(|_| "http://localhost:8545".to_string());

        Ok(Config {
            node: NodeConfig {
                ipc_path: std::env::var("NETHERMIND_IPC").ok(),
                ws_url: std::env::var("NETHERMIND_WS")
                    .or_else(|_| std::env::var("WS_URL"))
                    .ok(),
                http_url,
                chain_id: std::env::var("CHAIN_ID")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(1),
            },
            strategies: StrategyConfig {
                enable_cyclic: std::env::var("ENABLE_CYCLIC")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(true),
                enable_atomic_arb: std::env::var("ENABLE_ATOMIC_ARB")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(false),
                enable_flash_loan_arb: std::env::var("ENABLE_FLASH_LOAN_ARB")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(true),
                enable_peg_arb: std::env::var("ENABLE_PEG_ARB")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(false),
                enable_sandwich: std::env::var("ENABLE_SANDWICH")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(false),
                enable_backrun: std::env::var("ENABLE_BACKRUN")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(false),
                enable_jit: std::env::var("ENABLE_JIT")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(false),
                enable_multi_hop: std::env::var("ENABLE_MULTI_HOP")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(false),
                min_profit_usd: std::env::var("MIN_PROFIT_USD")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0.20),
            },
            executor: ExecutorConfig {
                flashbots_relay_url: std::env::var("FLASHBOTS_RELAY_URL")
                    .unwrap_or_else(|_| "https://relay.flashbots.net".to_string()),
                bundle_signer_key: std::env::var("BUNDLE_SIGNER_KEY")
                    .expect("BUNDLE_SIGNER_KEY must be set"),
                private_key: std::env::var("PRIVATE_KEY").expect("PRIVATE_KEY must be set"),
                executor_address: std::env::var("EXECUTOR_ADDRESS")
                    .expect("EXECUTOR_ADDRESS must be set"),
                contract_address: std::env::var("CONTRACT_ADDRESS")
                    .expect("CONTRACT_ADDRESS must be set"),
                max_gas_price: std::env::var("MAX_GAS_PRICE")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(300),
                priority_fee: std::env::var("PRIORITY_FEE")
                    .ok()
                    .and_then(|s| s.parse::<f64>().ok())
                    .map(|v| {
                        if v > 1_000_000.0 {
                            // User likely provided priority fee in WEI (e.g. 200000000 = 0.2 Gwei)
                            // Convert to GWEI for the config field
                            (v / 1_000_000_000.0).round().max(1.0) as u64
                        } else if v > 0.0 && v < 1.0 {
                            // User provided priority fee in GWEI but as float < 1 (e.g. 0.2)
                            // Round up to minimum 1 Gwei
                            1
                        } else {
                            // User provided priority fee in GWEI (e.g. 2)
                            v as u64
                        }
                    })
                    .unwrap_or(2),
            },
            simulator: SimulatorConfig {
                cache_size: 100,
                prefetch_state: true,
                fork_block: None,
            },
            dry_run: std::env::var("DRY_RUN")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(true),
        })
    }
}
