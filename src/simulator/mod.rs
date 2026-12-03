/// REVM Simulator Module
/// 
/// Core simulation components for MEV opportunity validation.

pub mod evm;
pub mod state_cache;
pub mod fork_db;
pub mod sim_cache;
pub mod pending_overlay;
pub mod prefetch;
pub mod prefilter;
pub mod tax_checker;
pub mod integrity;

pub use evm::{RevmSimulator, PoolDelta};
pub use sim_cache::SimulationCache;
pub use pending_overlay::PendingTxPool;
pub use integrity::{DriftKind, DriftReport, PostMortemValidator};
