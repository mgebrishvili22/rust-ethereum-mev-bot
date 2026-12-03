//! Risk management module for capital protection

pub mod manager;
pub mod inclusion_monitor;

pub use manager::{
    RiskManager, 
    SharedRiskManager, 
    RiskLimits, 
    CircuitBreakerState,
    create_risk_manager,
    create_default_risk_manager,
};

pub use inclusion_monitor::{
    InclusionMonitor,
    InclusionRecommendation,
    UrgencyLevel,
};
