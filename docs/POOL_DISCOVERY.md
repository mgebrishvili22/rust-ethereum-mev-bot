# Pool Discovery System — Design Notes

## Overview

This document describes a star-topology discovery design. It does not establish
production readiness, complete venue coverage, or profitability. The active
runtime and measured pool coverage are tracked in
[MEV_BOT_ROADMAP.md](MEV_BOT_ROADMAP.md) and [INVESTOR_READINESS.md](INVESTOR_READINESS.md).

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│                    Pool Discovery                           │
├─────────────────────────────────────────────────────────────┤
│  Startup:                                                   │
│    • Full scan of V2 factories (Uniswap, SushiSwap)        │
│    • Full scan of V3 factories (Uniswap, PancakeSwap)      │
│    • Hub token filtering (WETH, USDC, USDT, DAI, WBTC)     │
│    • Minimum liquidity check (>0.01 ETH or >10 USDC)       │
├─────────────────────────────────────────────────────────────┤
│  Runtime:                                                   │
│    • Incremental update every 10 blocks                     │
│    • Add tokens to graph with ensure_token_node()           │
│    • Store pools in DashMap (concurrent access)             │
└─────────────────────────────────────────────────────────────┘
```

## Star Topology Concept

Instead of monitoring ALL pools (millions), we monitor only pools that touch **hub tokens**:

```
         PEPE
          │
          ↓
        WETH ←─── USDC ←─── DAI
          ↑        ↑         ↑
          │        │         │
        LINK     USDT      WBTC
```

**Design hypothesis:** hub tokens can reduce the discovery set, but the 90%+ opportunity share and 500,000-to-5,000 pool counts are illustrative, not measured coverage. Current route coverage and unsupported venues are tracked in [INVESTOR_READINESS.md](INVESTOR_READINESS.md).

## Hub Tokens

```rust
const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const DAI:  Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
const WBTC: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");
```

## Factory Addresses

### Uniswap V2 / Forks
```rust
const UNI_V2_FACTORY:      Address = address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
const SUSHISWAP_FACTORY:   Address = address!("C0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac");
```

### Uniswap V3 / Forks
```rust
const UNI_V3_FACTORY:      Address = address!("1F98431c8aD98523631AE4a59f267346ea31F984");
const PANCAKESWAP_V3_FACTORY: Address = address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865");
```

### V3 Fee Tiers
```rust
const V3_FEE_TIERS: [u32; 4] = [100, 500, 3000, 10000]; // 0.01%, 0.05%, 0.3%, 1%
```

## Contract ABIs

### V2 Factory
```solidity
interface IUniswapV2Factory {
    function allPairsLength() external view returns (uint256);
    function allPairs(uint256 index) external view returns (address);
}
```

### V2 Pair
```solidity
interface IUniswapV2Pair {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
}
```

### V3 Factory
```solidity
interface IUniswapV3Factory {
    function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
}
```

### V3 Pool
```solidity
interface IUniswapV3Pool {
    function token0() external view returns (address);
    function token1() external view returns (address);
    function fee() external view returns (uint24);
    function liquidity() external view returns (uint128);
    function slot0() external view returns (
        uint160 sqrtPriceX96,
        int24 tick,
        ...
    );
}
```

## Discovery Flow

### 1. Full Discovery on Startup

```rust
let mut discovery = PoolDiscovery::new(http_url, state);
let count = discovery.discover_star_topology().await?;
```

#### V2 Factory Iteration
```rust
// Step 1: Get total pairs count
let pairs_len = factory.allPairsLength().call().await?._0.to::<usize>();

// Step 2: Fetch pairs in batches of 100
for batch_start in (0..pairs_len).step_by(100) {
    for i in batch_start..batch_end {
        let pair_addr = factory.allPairs(U256::from(i)).call().await?._0;
        
        // Step 3: Fetch token0, token1, reserves
        let token0 = pair.token0().call().await?._0;
        let token1 = pair.token1().call().await?._0;
        
        // Step 4: Filter by hub tokens
        if !hubs.contains(&token0) && !hubs.contains(&token1) {
            continue;
        }
        
        // Step 5: Filter by minimum liquidity
        let reserves = pair.getReserves().call().await?;
        if reserves.reserve0 < 10_000_000_000_000_000 {
            continue;
        }
        
        // Step 6: Add to state
        state.update_pool(pool);
    }
}
```

#### V3 Factory Query
```rust
// Query all hub-to-hub combinations with all fee tiers
for hub_a in hubs {
    for hub_b in hubs {
        for fee in [100, 500, 3000, 10000] {
            let pool_addr = factory.getPool(hub_a, hub_b, fee).call().await?;
            
            if pool_addr == Address::ZERO {
                continue; // Pool doesn't exist
            }
            
            // Fetch liquidity
            let liquidity = pool.liquidity().call().await?._0;
            if liquidity < 100_000_000_000_000_000 {
                continue; // < 0.1 ETH
            }
            
            // Add to state
            state.update_pool(pool);
        }
    }
}
```

### 2. Incremental Updates (Every 10 Blocks)

```rust
// On NewBlock event:
if block_number % 10 == 0 {
    discovery.incremental_update(block_number).await?;
}
```

Currently returns `Ok(0)` - future enhancement will:
- Track new pools via factory events
- Refresh liquidity for top pools
- Remove inactive pools

## Filtering Logic

### Hub Token Filter
```rust
// Only keep pairs with at least ONE hub token
if !hubs.contains(&token0) && !hubs.contains(&token1) {
    return Ok(false);
}
```

### Minimum Liquidity Filter

**V2 Pools:**
```rust
// Need at least 0.01 ETH OR 10 USDC
if reserve0 < 10_000_000_000_000_000 && reserve1 < 10_000_000 {
    return Ok(false);
}
```

**V3 Pools:**
```rust
// Need at least 0.1 ETH equivalent
if liquidity < 100_000_000_000_000_000 {
    return Ok(false);
}
```

## Graph Population

After discovering a pool, add tokens to the graph:

```rust
// Add pool to state
state.update_pool(pool);

// Add tokens to graph (creates nodes if they don't exist)
state.ensure_token_node(token0).await;
state.ensure_token_node(token1).await;
```

The graph edges are weighted by reserve size for pathfinding.

## Integration in Main Loop

### Startup
```rust
// Initialize discovery
let discovery = Arc::new(tokio::sync::RwLock::new(
    PoolDiscovery::new(http_url, state.clone())
));

// Full discovery
match discovery.write().await.discover_star_topology().await {
    Ok(count) => info!("✅ Discovered {} pools", count),
    Err(e) => warn!("⚠️ Discovery failed: {}", e),
}
```

### Runtime
```rust
CollectorEvent::NewBlock(header) => {
    // Spawn incremental update task
    let discovery_clone = discovery.clone();
    tokio::spawn(async move {
        discovery_clone.write().await.incremental_update(header.number).await
    });
}
```

## Performance Characteristics

### Startup Discovery
- **Uniswap V2**: ~1M pairs, ~5-10 minutes (filtered to ~3000 hub pairs)
- **SushiSwap**: ~30k pairs, ~1-2 minutes (filtered to ~500 hub pairs)
- **Uniswap V3**: ~200 hub-to-hub pools, ~10 seconds
- **Total**: ~5-12 minutes for full discovery

### Batch Processing
- **Batch size**: 100 pools per iteration
- **RPC calls**: 4 per pool (token0, token1, reserves, decimals)
- **Rate limiting**: Handled by Alloy provider

### Memory Usage
- **Per pool**: ~200 bytes (address + tokens + reserves)
- **5000 pools**: ~1 MB
- **DashMap overhead**: Minimal (concurrent hashmap)

## Example Output

### Startup
```
🌟 Starting Star Topology Discovery...
🔍 Scanning UniswapV2 factory...
   Total pairs in factory: 1048576
   Progress: 0/1048576 pairs scanned
   Progress: 1000/1048576 pairs scanned
   ...
   ✅ UniswapV2: 3247 pools discovered
🔍 Scanning SushiSwap factory...
   Total pairs in factory: 31456
   ✅ SushiSwap: 521 pools discovered
🔍 Scanning UniswapV3 factory...
   ✅ UniswapV3: 187 pools discovered
🔍 Scanning PancakeV3 factory...
   ✅ PancakeV3: 45 pools discovered
✅ Discovery complete: 4000 pools added to state
```

### Runtime (Every 10 Blocks)
```
📦 New Block: 18500010
🔄 Incremental pool discovery at block 18500010
```

## Future Enhancements

### 1. Event-Based Discovery
Instead of polling, listen to `PairCreated` events:
```solidity
event PairCreated(address indexed token0, address indexed token1, address pair, uint);
```

### 2. Persistent Cache
Store discovered pools in SQLite:
```rust
struct PoolCache {
    db: SqliteConnection,
}

impl PoolCache {
    async fn save(&self, pools: Vec<Pool>) -> Result<()>;
    async fn load(&self) -> Result<Vec<Pool>>;
}
```

### 3. Liquidity Refresh
Track top 1000 pools by volume, refresh reserves every block:
```rust
async fn refresh_top_pools(&self, count: usize) -> Result<()> {
    // Sort by 24h volume
    // Batch refresh reserves
}
```

### 4. Multi-DEX Support
Add more DEXes:
- Balancer V2 Vault
- Curve Finance pools
- Bancor v3
- Dodo V2

### 5. Cross-Chain Discovery
Support L2s and sidechains:
- Arbitrum (different factory addresses)
- Optimism
- Base
- Polygon

## Debugging

### Enable Detailed Logging
```bash
RUST_LOG=rust_ethereum_mev_bot::state::discovery=debug cargo run
```

Output:
```
[DEBUG discovery] Fetching batch 0-100/1048576
[DEBUG discovery] Pair 0x123...456: WETH/USDC, reserves: 1500.0 ETH / 3750000.0 USDC
[DEBUG discovery] Pair 0x789...abc: PEPE/WETH, reserves: 1000000000.0 PEPE / 5.0 ETH
```

### Manual Discovery Test
```rust
#[tokio::test]
async fn test_uniswap_v2_discovery() {
    let state = State::new();
    let mut discovery = PoolDiscovery::new("http://localhost:8545".into(), state.clone());
    
    let count = discovery.discover_star_topology().await.unwrap();
    assert!(count > 1000); // Should find at least 1000 hub pairs
}
```

## Configuration

### Environment Variables
```bash
# Discovery Settings
POOL_DISCOVERY_BATCH_SIZE=100
POOL_DISCOVERY_MIN_LIQUIDITY_USD=10000
POOL_DISCOVERY_INCREMENTAL_BLOCKS=10

# Factory Addresses (override defaults)
UNI_V2_FACTORY=0x5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f
UNI_V3_FACTORY=0x1F98431c8aD98523631AE4a59f267346ea31F984

# Hub Tokens (add custom hubs)
CUSTOM_HUB_TOKENS=0x....,0x....
```

### Code Configuration
```rust
impl PoolDiscovery {
    pub fn with_batch_size(mut self, size: usize) -> Self {
        self.batch_size = size;
        self
    }
    
    pub fn with_hubs(mut self, hubs: Vec<Address>) -> Self {
        self.hubs = hubs;
        self
    }
}
```

## Troubleshooting

### Issue: Discovery Takes Too Long
**Solution**: Reduce batch size or use rate limiter:
```rust
for batch in batches {
    tokio::time::sleep(Duration::from_millis(100)).await;
}
```

### Issue: RPC Rate Limiting
**Solution**: Use multiple RPC providers:
```rust
let providers = vec![
    "https://eth.llamarpc.com",
    "https://rpc.ankr.com/eth",
];
```

### Issue: Missing Pools
**Solution**: Check hub token filter - add more hubs:
```rust
const CUSTOM_HUBS: [Address; 2] = [
    address!("..."), // Your token
    address!("..."), // Popular memecoin
];
```

## Metrics to Monitor

1. **Discovery Time**: How long full scan takes
2. **Pool Count**: Number of discovered pools
3. **Hub Coverage**: % of total DEX volume covered by hubs
4. **Refresh Rate**: How often pools are updated
5. **RPC Call Count**: Total calls per discovery cycle

## References

- [Uniswap V2 Whitepaper](https://uniswap.org/whitepaper.pdf)
- [Uniswap V3 Whitepaper](https://uniswap.org/whitepaper-v3.pdf)
- [SushiSwap Docs](https://docs.sushi.com/)
- [Alloy Provider API](https://docs.rs/alloy-provider/)
