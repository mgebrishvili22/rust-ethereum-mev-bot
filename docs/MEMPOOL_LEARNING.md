# Mempool Learning System — Design Notes

## Overview

This document describes a proposed learning pipeline. It does not establish that
the pipeline is active, production-ready, or profitable. The active runtime and
measured evidence are tracked in [MEV_BOT_ROADMAP.md](MEV_BOT_ROADMAP.md) and
[INVESTOR_READINESS.md](INVESTOR_READINESS.md).

## Architecture

```
┌────────────────────────────────────────────────────────────┐
│                  Mempool Learning Pipeline                 │
├────────────────────────────────────────────────────────────┤
│  1. PendingTx Event                                        │
│     ↓                                                      │
│  2. Decode Swap Intent (token path)                        │
│     ↓                                                      │
│  3. Learn Swap Path (frequency tracking)                   │
│     ↓                                                      │
│  4. Track Hot Tokens (count mempool appearances)           │
│     ↓                                                      │
│  5. Threshold Detection (≥5 txs/min)                       │
│     ↓                                                      │
│  6. Trigger Pool Discovery (token × hub tokens)            │
│     ↓                                                      │
│  7. Add to Active Trading Set                              │
│     ↓                                                      │
│  8. Background Decay (remove stale tokens every 60s)       │
└────────────────────────────────────────────────────────────┘
```

## Components

### 1. Hot Token Detection

**Data Structure:**
```rust
pub struct HotTokenData {
    pub count: u64,           // Number of mempool appearances
    pub first_seen: Instant,  // When we first saw this token
    pub last_seen: Instant,   // Most recent appearance
    pub discovered: bool,     // Have we fetched pools for this token?
}
```

**Tracking Logic:**
```rust
pub fn note_hot_token(&self, token: Address, threshold: u64) -> bool {
    let now = Instant::now();
    let mut entry = self.hot_tokens.entry(token).or_insert(HotTokenData {
        count: 0,
        first_seen: now,
        last_seen: now,
        discovered: false,
    });
    
    // Reset counter if 60s have passed
    if now.duration_since(entry.first_seen).as_secs() >= 60 {
        entry.count = 0;
        entry.first_seen = now;
    }
    
    entry.count += 1;
    entry.last_seen = now;
    entry.count >= threshold  // Returns true when threshold crossed
}
```

**Threshold Detection:**
- Tracks token appearances in pending transactions
- Triggers discovery at **≥5 txs/min**
- Resets counter every 60 seconds

### 2. Path Learning System

**Data Structure:**
```rust
pub struct SwapPath {
    pub path: Vec<Address>,   // [token_in, intermediate1, ..., token_out]
    pub frequency: u64,       // How many times we've seen this path
    pub last_seen: Instant,   // Most recent observation
    pub avg_profit_usd: f64,  // Rolling average profit
}
```

**Learning Logic:**
```rust
pub fn learn_swap_path(&self, path: Vec<Address>, profit_usd: f64) {
    if path.len() < 2 {
        return;
    }

    let token_in = path[0];
    let token_out = *path.last().unwrap();
    let key = (token_in, token_out);

    self.learned_paths
        .entry(key)
        .and_modify(|p| {
            // Update existing path
            p.frequency += 1;
            p.last_seen = now;
            // Rolling average profit
            p.avg_profit_usd = (p.avg_profit_usd * (p.frequency - 1) as f64 + profit_usd) 
                / p.frequency as f64;
        })
        .or_insert(SwapPath {
            path: path.clone(),
            frequency: 1,
            last_seen: now,
            avg_profit_usd: profit_usd,
        });
}
```

**Path Retrieval:**
```rust
pub fn get_best_path(&self, token_in: Address, token_out: Address) -> Option<Vec<Address>> {
    self.learned_paths
        .get(&(token_in, token_out))
        .map(|p| p.path.clone())
}
```

**Use Cases:**
- Pre-compute profitable routes
- Avoid expensive pathfinding in hot path
- Learn from successful arbitrageurs

### 3. Token Decay Mechanism

**Background Task:**
```rust
// In main.rs startup:
let state_decay = state.clone();
tokio::spawn(async move {
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    loop {
        interval.tick().await;
        state_decay.decay_hot_tokens();
    }
});
```

**Decay Logic:**
```rust
pub fn decay_hot_tokens(&self) {
    let now = Instant::now();
    let mut to_remove = Vec::new();

    for mut entry in self.hot_tokens.iter_mut() {
        // Decay: subtract 1 every 60 seconds
        let elapsed = now.duration_since(entry.last_seen).as_secs();
        if elapsed >= 60 {
            if entry.count > 0 {
                entry.count = entry.count.saturating_sub(1);
            }
            entry.last_seen = now;
        }

        // Remove if count fell below 2
        if entry.count < 2 {
            to_remove.push(*entry.key());
        }
    }

    for token in to_remove {
        self.hot_tokens.remove(&token);
        self.active_tokens.remove(&token);
    }
}
```

**Why Decay?**
- Prevents stale "hot" tokens from consuming resources
- Removes tokens that are no longer actively traded
- Frees memory for new opportunities

### 4. Reserve Updates

**On Pool Swap Events:**
```rust
CollectorEvent::PoolUpdate(update) => {
    match update.event {
        PoolEvent::UniswapV2Sync { reserve0, reserve1 } => {
            let r0 = reserve0.to::<u128>();
            let r1 = reserve1.to::<u128>();
            
            // Update pool struct
            pool.update_v2_reserves(r0, r1);
            
            // Update state for learning system
            state.update_pool_reserves(update.address, r0, r1);
        }
        PoolEvent::UniswapV3Swap { liquidity, ... } => {
            // Update V3 liquidity
            state.update_pool_reserves(update.address, liquidity, 0);
        }
    }
}
```

**Update Logic:**
```rust
pub fn update_pool_reserves(&self, pool_addr: Address, reserve0: u128, reserve1: u128) {
    if let Some(mut pool) = self.pools.get_mut(&pool_addr) {
        match &mut pool.variant {
            PoolVariant::UniswapV2(ref mut v2) => {
                v2.reserve0 = reserve0;
                v2.reserve1 = reserve1;
            }
            PoolVariant::UniswapV3(ref mut v3) => {
                v3.liquidity = reserve0; // Simplified
            }
        }
    }
}
```

### 5. Hot Token Pool Discovery

**Trigger Flow:**
```rust
CollectorEvent::PendingTx(pending) => {
    if let Some(intent) = &pending.decoded_intent {
        // 1. Learn swap path
        state.learn_swap_path(intent.path.clone(), 0.0);
        
        // 2. Track hot tokens
        for token in &intent.path {
            if state.note_hot_token(*token, 5) {
                // Token crossed threshold!
                if state.needs_discovery(*token) {
                    info!("🔥 Hot token detected: {:?}", token);
                    
                    // 3. Ensure graph node
                    state.ensure_token_node(*token).await;
                    
                    // 4. Mark as discovered
                    state.mark_token_discovered(*token);
                    
                    // 5. Add to active set
                    state.activate_token(*token);
                    
                    // 6. Spawn discovery task
                    tokio::spawn(discover_token_pools(token));
                }
            }
        }
    }
}
```

**Discovery Check:**
```rust
pub fn needs_discovery(&self, token: Address) -> bool {
    self.hot_tokens
        .get(&token)
        .map(|data| !data.discovered && data.count >= 5)
        .unwrap_or(false)
}
```

**Activation:**
```rust
pub fn activate_token(&self, token: Address) {
    self.active_tokens.insert(token, Instant::now());
    info!("🔥 Hot token activated: {:?}", token);
}
```

## Integration in Main Loop

### Startup
```rust
// Initialize state with learning structures
let state = Arc::new(State::new());

// Start decay background task
let state_decay = state.clone();
tokio::spawn(async move {
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    loop {
        interval.tick().await;
        state_decay.decay_hot_tokens();
        debug!("🧹 Hot token decay cycle complete");
    }
});
```

### Runtime - PendingTx Handler
```rust
CollectorEvent::PendingTx(pending) => {
    if let Some(intent) = &pending.decoded_intent {
        // Learn path
        state.learn_swap_path(intent.path.clone(), 0.0);
        
        // Track hot tokens
        for token in &intent.path {
            if state.note_hot_token(*token, 5) && state.needs_discovery(*token) {
                // Trigger discovery
                state.ensure_token_node(*token).await;
                state.mark_token_discovered(*token);
                state.activate_token(*token);
            }
        }
    }
}
```

### Runtime - PoolUpdate Handler
```rust
CollectorEvent::PoolUpdate(update) => {
    match update.event {
        PoolEvent::UniswapV2Sync { reserve0, reserve1 } => {
            let r0 = reserve0.to::<u128>();
            let r1 = reserve1.to::<u128>();
            state.update_pool_reserves(update.address, r0, r1);
        }
        PoolEvent::UniswapV3Swap { liquidity, ... } => {
            state.update_pool_reserves(update.address, liquidity, 0);
        }
    }
}
```

## Performance Characteristics

### Memory Usage
- **Per hot token**: ~48 bytes (HotTokenData)
- **Per learned path**: ~80 bytes + path length
- **100 hot tokens**: ~5 KB
- **1000 learned paths**: ~100 KB

### CPU Usage
- **Hot token tracking**: O(1) hashmap lookup + insert
- **Path learning**: O(1) hashmap update
- **Decay cycle**: O(n) where n = hot token count (runs every 60s)

### Concurrency
- All structures use `DashMap` for lock-free concurrent access
- Decay task runs independently without blocking main loop
- Discovery tasks spawned asynchronously

## Example Output

### Hot Token Detection
```
CollectorEvent::PendingTx: Decoded swap WETH → PEPE → USDC
🔥 Hot token detected: 0x6982508145454ce325ddbe47a25d4ec3d2311933 - triggering pool discovery
   Discovering pools for hot token 0x6982508145454ce325ddbe47a25d4ec3d2311933
🔥 Hot token activated: 0x6982508145454ce325ddbe47a25d4ec3d2311933
```

### Path Learning
```
Learned path: WETH → PEPE → USDC (frequency: 1)
Learned path: WETH → PEPE → USDC (frequency: 2, avg_profit: $12.50)
Learned path: WETH → PEPE → USDC (frequency: 3, avg_profit: $15.20)
```

### Decay Cycle
```
🧹 Hot token decay cycle complete
   Removed 3 stale tokens
   Active tokens: 47
```

## Future Enhancements

### 1. ML-Based Path Ranking
```rust
pub struct PathScore {
    pub frequency: u64,
    pub avg_profit: f64,
    pub success_rate: f64,
    pub avg_slippage: f64,
}

impl PathScore {
    pub fn score(&self) -> f64 {
        self.frequency as f64 * self.avg_profit * self.success_rate 
            / (1.0 + self.avg_slippage)
    }
}
```

### 2. Token Similarity Clustering
```rust
// Group similar tokens (e.g., all memecoins)
pub struct TokenCluster {
    pub tokens: Vec<Address>,
    pub avg_volatility: f64,
    pub shared_pools: Vec<Address>,
}
```

### 3. Predictive Discovery
```rust
// Predict which tokens will become hot
pub fn predict_hot_token(&self, token: Address) -> f64 {
    let volume_growth = self.calculate_volume_trend(token);
    let social_score = self.get_social_sentiment(token);
    let liquidity_growth = self.calculate_liquidity_trend(token);
    
    volume_growth * 0.5 + social_score * 0.3 + liquidity_growth * 0.2
}
```

### 4. Adaptive Thresholds
```rust
// Adjust threshold based on market conditions
pub fn adaptive_threshold(&self) -> u64 {
    let market_activity = self.get_market_activity();
    if market_activity > 0.8 {
        10  // Higher threshold in busy markets
    } else {
        5   // Lower threshold in quiet markets
    }
}
```

## Configuration

### Environment Variables
```bash
# Hot Token Settings
HOT_TOKEN_THRESHOLD=5           # Minimum txs/min to trigger discovery
HOT_TOKEN_DECAY_INTERVAL=60     # Decay cycle interval (seconds)
HOT_TOKEN_REMOVAL_THRESHOLD=2   # Remove tokens below this count

# Path Learning Settings
MAX_LEARNED_PATHS=10000         # Maximum paths to store
PATH_FREQUENCY_DECAY=0.95       # Decay factor for old paths
```

### Code Configuration
```rust
impl State {
    pub fn with_hot_token_threshold(mut self, threshold: u64) -> Self {
        self.hot_token_threshold = threshold;
        self
    }
    
    pub fn with_decay_interval(mut self, seconds: u64) -> Self {
        self.decay_interval = Duration::from_secs(seconds);
        self
    }
}
```

## Debugging

### Enable Detailed Logging
```bash
RUST_LOG=rust_ethereum_mev_bot::state=debug cargo run
```

Output:
```
[DEBUG state] Hot token 0x123...456: count=3, elapsed=15s
[DEBUG state] Hot token 0x123...456: count=5, THRESHOLD CROSSED
[DEBUG state] Learned path WETH→PEPE→USDC: freq=10, profit=$15.50
[DEBUG state] Decay cycle: removed 2 tokens, 45 active
```

### Manual Testing
```rust
#[tokio::test]
async fn test_hot_token_detection() {
    let state = State::new();
    
    // Simulate 5 appearances within 60s
    for _ in 0..5 {
        let crossed = state.note_hot_token(token, 5);
        assert_eq!(crossed, i == 4); // Crosses on 5th appearance
    }
    
    assert!(state.needs_discovery(token));
}
```

## Metrics to Monitor

1. **Hot Token Count**: Number of active hot tokens
2. **Discovery Rate**: Tokens discovered per minute
3. **Path Learning Rate**: New paths learned per minute
4. **Decay Effectiveness**: Percentage of stale tokens removed
5. **Memory Usage**: Size of learned_paths + hot_tokens maps

## References

- [DashMap Documentation](https://docs.rs/dashmap/)
- [Tokio Interval](https://docs.rs/tokio/latest/tokio/time/struct.Interval.html)
- [Hot Token Detection Strategies](https://www.paradigm.xyz/2021/07/ethereum-mev)
