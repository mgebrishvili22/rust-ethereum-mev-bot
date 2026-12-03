# Pricing System — Design Notes and Validation Gaps

## Overview

The repository contains pricing and oracle implementations. Their presence does
not establish production-grade accuracy or runtime parity; known freshness,
fallback-pinning, deviation, and unit limitations are listed in
[INVESTOR_READINESS.md](INVESTOR_READINESS.md). The current implementation includes:

### 1. **USD Oracle** (`src/pricing/oracle.rs`)
- **Multi-source**: Uniswap V3 (WETH/USDT + WETH/USDC) + Chainlink fallback
- **Block-based seeding**: Queries on-chain state every block
- **Staleness detection**: Returns `None` if price >12s old
- **Redundancy**: Falls back through 3 sources if primary fails

### 2. **Gas Oracle** (`src/pricing/gas.rs`)
- **EIP-1559 fee history**: Samples last 10 blocks for median calculation
- **Dynamic adjustment**: Boosts priority fee for high-profit opportunities
- **Strategy-specific limits**: Different gas limits per strategy type
- **USD cost estimation**: Returns comprehensive `GasEstimate` struct

## Architecture

```
┌─────────────────────────────────────────────────────────┐
│                    Main Event Loop                      │
└─────────────────────────────────────────────────────────┘
                           │
        ┌──────────────────┼──────────────────┐
        │                  │                  │
        ▼                  ▼                  ▼
┌────────────┐      ┌────────────┐    ┌────────────┐
│ NewBlock   │      │ PoolUpdate │    │ PendingTx  │
│ Event      │      │ Event      │    │ Event      │
└────────────┘      └────────────┘    └────────────┘
        │                  │                  │
        ├─────────────────►│                  │
        │  Update Oracles  │                  │
        │                  │                  │
        ▼                  ▼                  ▼
┌────────────────────────────────────────────────────┐
│  USD Oracle                                        │
│  • seed_from_onchain() every block                 │
│  • Query 3 sources: WETH/USDT V3, WETH/USDC V3,   │
│    Chainlink                                       │
│  • Return Option<f64> (None if stale)              │
└────────────────────────────────────────────────────┘
        │
        ▼
┌────────────────────────────────────────────────────┐
│  Gas Oracle                                        │
│  • update_from_fee_history() every block           │
│  • eth_feeHistory(10, latest, [25,50,75])         │
│  • Calculate median base + 50th percentile priority│
└────────────────────────────────────────────────────┘
        │
        ▼
┌────────────────────────────────────────────────────┐
│  Opportunity Evaluation                            │
│  • Get fresh USD price (skip if None)              │
│  • Estimate gas with dynamic adjustment            │
│  • Calculate net profit after gas + fees           │
│  • Filter unprofitable (<$10 net)                  │
└────────────────────────────────────────────────────┘
```

## USD Oracle Flow

### On Every Block
```rust
CollectorEvent::NewBlock(header) => {
    tokio::spawn(async move {
        oracle.seed_from_onchain(block_number).await?;
    });
}
```

### Multi-Source Fallback
```rust
// Try WETH/USDT V3 (0x4e68Ccd3E89f51C3074ca5072bbAC773960dFa36)
if let Ok(price) = try_uniswap_v3_pool(WETH_USDT_POOL).await {
    return Ok(price);
}

// Fall back to WETH/USDC V3 (0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640)
if let Ok(price) = try_uniswap_v3_pool(WETH_USDC_POOL).await {
    return Ok(price);
}

// Last resort: Chainlink (0x5f4eC3Df9cbd43714FE2740f5E3616155c5b8419)
chainlink_oracle.latestRoundData().await
```

### Staleness Detection
```rust
pub async fn weth_usd(&self) -> Option<f64> {
    let data = self.weth_price.read().await;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    
    if now - data.last_update > 12 {
        return None;  // Price too stale
    }
    
    Some(data.price_usd)
}
```

## Gas Oracle Flow

### On Every Block
```rust
CollectorEvent::NewBlock(header) => {
    tokio::spawn(async move {
        gas_oracle.update_from_fee_history().await?;
    });
}
```

### Fee History Sampling
```rust
// Fetch last 10 blocks with [25th, 50th, 75th] percentile rewards
let fee_history = provider
    .get_fee_history(10, BlockNumberOrTag::Latest, &[25.0, 50.0, 75.0])
    .await?;

// Calculate median base fee
let mut base_fees: Vec<u128> = fee_history.base_fee_per_gas.iter().copied().collect();
base_fees.sort_unstable();
let median_base = base_fees[base_fees.len() / 2];

// Calculate 50th percentile priority fee
let priority_fees: Vec<u128> = fee_history
    .reward
    .iter()
    .flatten()
    .filter_map(|rewards| rewards.get(1))  // Index 1 = 50th percentile
    .copied()
    .collect();
let median_priority = sorted_priorities[len / 2];
```

### Dynamic Fee Adjustment
```rust
pub async fn estimate_gas(&self, gas_limit: u64, profit_eth: f64, weth_usd: f64) -> GasEstimate {
    let base = self.median_base_fee.read().await;
    let mut priority = self.priority_fee_wei.read().await;
    
    // High-profit opportunities get aggressive priority fees
    if profit_eth > 1.0 {
        priority = priority * 15 / 10;  // 1.5x boost
    }
    
    let max_fee = base + priority * 15 / 10;
    let cost_wei = gas_limit * max_fee;
    let cost_usd = (cost_wei as f64 / 1e18) * weth_usd;
    
    GasEstimate { base_fee: base, priority_fee: priority, max_fee, estimated_cost_wei: cost_wei, estimated_cost_usd: cost_usd }
}
```

## Integration in Main Loop

### Before (Simple)
```rust
// Old: Static gas estimation
let gas_cost_wei = gas_oracle.estimate_cost_wei(gas_limit, None).await;
let gas_cost_usd = (gas_cost_wei as f64 / 1e18) * weth_usd;
```

### After (Production)
```rust
// New: Dynamic gas estimation with staleness check
let weth_usd = match usd_oracle.weth_usd().await {
    Some(price) => price,
    None => {
        warn!("⚠️  USD oracle stale - skipping opportunity");
        continue;
    }
};

let gas_estimate = gas_oracle.estimate_gas(
    gas_limit,
    profit_eth,
    weth_usd
).await;

info!(
    "✅ Opportunity: {:?} | Gross: ${:.2} | Gas: ${:.2} (base={:.2} gwei, priority={:.2} gwei) | Net: ${:.2}",
    strategy,
    profit_usd,
    gas_estimate.estimated_cost_usd,
    gas_estimate.base_fee as f64 / 1e9,
    gas_estimate.priority_fee as f64 / 1e9,
    net_usd
);
```

## Key Improvements

### Accuracy
- **Before**: Single block base fee, static priority
- **After**: 10-block median base fee, dynamic priority from fee history

### Reliability
- **Before**: Single price source (Uniswap V3)
- **After**: 3 sources with automatic fallback

### Safety
- **Before**: No staleness detection
- **After**: Returns `None` if price >12s old, skips opportunity

### Performance
- **Before**: Synchronous RPC calls
- **After**: Async spawned tasks, non-blocking

## Example Output

### Startup
```
Ξ  Starting MEV Bot MEV Bot - Phase 6: Grand Integration
✅ Configuration loaded
💰 Seeding USD oracle from on-chain sources...
   ✅ WETH/USD: $2,453.67
```

### On New Block
```
📦 New Block: 18500000 | BaseFee: Some(25000000000)
⛽ Gas updated: Base=24.50 gwei | Priority=1.80 gwei | MaxFee=27.20 gwei
```

### On Opportunity
```
✅ Opportunity: CyclicArb | Gross: 0.150000 ETH ($375.00) | Gas: $8.16 (base=24.50 gwei, priority=1.80 gwei) | Net: $366.84
```

### On Stale Price
```
⚠️  USD oracle returned None (stale price). Skipping opportunity.
```

## Testing

### USD Oracle
```rust
#[tokio::test]
async fn test_usd_oracle_staleness() {
    let oracle = UsdOracle::new().with_provider(provider);
    
    // Seed on block 18500000
    oracle.seed_from_onchain(18500000).await.unwrap();
    assert!(oracle.weth_usd().await.is_some());
    
    // Wait 15 seconds
    tokio::time::sleep(Duration::from_secs(15)).await;
    assert!(oracle.weth_usd().await.is_none());  // Now stale
}
```

### Gas Oracle
```rust
#[tokio::test]
async fn test_gas_oracle_dynamic_adjustment() {
    let oracle = GasOracle::new(2)
        .with_provider(provider)
        .with_max_gas_price(300);
    
    oracle.update_from_fee_history().await.unwrap();
    
    // Low profit: normal priority
    let low = oracle.estimate_gas(150_000, 0.5, 2500.0).await;
    
    // High profit: 1.5x priority
    let high = oracle.estimate_gas(150_000, 1.5, 2500.0).await;
    
    assert!(high.priority_fee > low.priority_fee);
}
```

## Configuration

### Environment Variables
```bash
# USD Oracle
USD_ORACLE_STALENESS_SECONDS=12

# Gas Oracle
GAS_ORACLE_MAX_GWEI=300
GAS_ORACLE_DEFAULT_PRIORITY_GWEI=2
GAS_ORACLE_FEE_HISTORY_BLOCKS=10
```

### Strategy Gas Limits
```rust
match strategy {
    "Sandwich" => 500_000,      // Frontrun + Backrun
    "Flash Loan Arb" => 400_000,
    "Cyclic Arb" => 300_000,
    "Simple Swap" => 150_000,
    _ => 200_000,
}
```

## Monitoring

### Key Metrics
1. **USD Oracle Freshness**: Time since last successful seed
2. **Gas Oracle Accuracy**: Actual vs predicted gas costs
3. **Fallback Rate**: How often each source fails
4. **Profit Filter Rate**: Opportunities filtered due to gas costs

### Alerts
- USD oracle stale for >30 seconds
- Gas estimate >200 gwei (potential congestion attack)
- Fallback to Chainlink for >5 consecutive blocks

## References

- [USD Oracle Documentation](./USD_ORACLE.md)
- [Gas Oracle Documentation](./GAS_ORACLE.md)
- [EIP-1559 Specification](https://eips.ethereum.org/EIPS/eip-1559)
- [Uniswap V3 Price Oracles](https://docs.uniswap.org/contracts/v3/reference/core/interfaces/pool/IUniswapV3PoolState)
