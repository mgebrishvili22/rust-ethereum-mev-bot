use alloy::providers::{ProviderBuilder, RootProvider, Provider};
use alloy::transports::http::{Client, Http};
use alloy::primitives::{Address, U256, B256, address, Uint};
use alloy::rpc::types::Filter;
use alloy::sol;
use alloy::sol_types::SolEvent;
use anyhow::Result;
use futures::{stream, StreamExt};
use tracing::{info, warn, debug};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::path::{Path, PathBuf};

use crate::state::{State, Pool};
use crate::state::pool::{
    supported_v2_factory_fee, CurveV2AbiFamily, CurveV2Pool, PoolVariant, UniswapV2Pool, UniswapV3Pool, UniswapV4Pool,
    supported_v3_factory,
    MaverickPool,
};

const UNI_V2_FACTORY: Address    = address!("5C69bEe701ef814a2B6a3EDD4B1652CB9cc5aA6f");
const UNI_V3_FACTORY: Address    = address!("1F98431c8aD98523631AE4a59f267346ea31F984");
const SUSHISWAP_V2_FACTORY: Address = address!("C0AEe478e3658e2610c5F7A4A2E1777cE9e4f2Ac");
const SUSHISWAP_V3_FACTORY: Address = address!("bACEB8eC6b9355Dfc0269C18bac9d6E2Bdc29C4F");
const PANCAKESWAP_V3_FACTORY: Address = address!("0BFbCF9fa4f9C56B0F40a671Ad40E0805A091865");
const MAV_FACTORY: Address = address!("702206771e89F8d626359B2b3dD49581A0515663");

const WETH: Address = address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2");
const USDC: Address = address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48");
const USDT: Address = address!("dAC17F958D2ee523a2206206994597C13D831ec7");
const DAI: Address = address!("6B175474E89094C44Da98b954EedeAC495271d0F");
const WBTC: Address = address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599");

const V3_FEE_TIERS: [u32; 4] = [100, 500, 3000, 10000];

fn pool_discovery_workers() -> usize {
    std::env::var("POOL_DISCOVERY_WORKERS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .map(|value| value.clamp(1, 32))
        .unwrap_or(8)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ArchiveDiscoveryCursor {
    version: u8,
    chain_id: u64,
    scope: String,
    initial_start_block: u64,
    last_scanned_block: u64,
}

static ARCHIVE_CURSOR_FILE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn archive_cursor_overlap_blocks() -> u64 {
    std::env::var("ARCHIVE_DISCOVERY_REORG_OVERLAP_BLOCKS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(|value| value.min(2_048))
        .unwrap_or(128)
}

fn archive_cursor_path(chain_id: u64, scope: &str) -> PathBuf {
    PathBuf::from(format!("data/archive_discovery_cursor_{scope}_chain_{chain_id}.jsonl"))
}

fn load_archive_cursor(path: &Path, chain_id: u64, scope: &str) -> Option<ArchiveDiscoveryCursor> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warn!("[ARCHIVE-CURSOR] cannot read {}: {}; replaying configured lookback", path.display(), error);
            return None;
        }
    };

    let mut latest = None;
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { break };
        let Ok(cursor) = serde_json::from_str::<ArchiveDiscoveryCursor>(&line) else {
            continue;
        };
        if cursor.version == 1 && cursor.chain_id == chain_id && cursor.scope == scope {
            latest = Some(cursor);
        }
    }
    latest
}

fn archive_scan_start(
    requested_start: u64,
    head: u64,
    previous: Option<&ArchiveDiscoveryCursor>,
    overlap_blocks: u64,
) -> (u64, u64) {
    let Some(previous) = previous else {
        return (requested_start, requested_start);
    };

    if previous.last_scanned_block > head || requested_start < previous.initial_start_block {
        return (requested_start, requested_start.min(previous.initial_start_block));
    }

    let overlap_start = previous
        .last_scanned_block
        .saturating_add(1)
        .saturating_sub(overlap_blocks);
    (
        requested_start.max(overlap_start),
        requested_start.min(previous.initial_start_block),
    )
}

fn persist_archive_cursor(path: &Path, cursor: &ArchiveDiscoveryCursor) -> Result<()> {
    let _guard = ARCHIVE_CURSOR_FILE_LOCK
        .lock()
        .map_err(|_| anyhow::anyhow!("archive cursor lock poisoned"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    let length = file.metadata()?.len();
    if length > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last)?;
        if last[0] != b'\n' {
            file.write_all(b"\n")?;
        }
    }
    file.seek(SeekFrom::End(0))?;
    let mut line = serde_json::to_vec(cursor)?;
    line.push(b'\n');
    file.write_all(&line)?;
    file.sync_data()?;
    Ok(())
}

sol! {
    #[sol(rpc)] interface IUniswapV2Factory { function allPairsLength() external view returns (uint256); function allPairs(uint256 index) external view returns (address); }
    #[sol(rpc)] interface IUniswapV2Pair { function factory() external view returns (address); function token0() external view returns (address); function token1() external view returns (address); function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast); }
    #[sol(rpc)] interface IUniswapV3Factory {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
        event PoolCreated(address indexed token0, address indexed token1, uint24 indexed fee, int24 tickSpacing, address pool);
    }
    #[sol(rpc)] interface IUniswapV3Pool { function factory() external view returns (address); function token0() external view returns (address); function token1() external view returns (address); function fee() external view returns (uint24); function liquidity() external view returns (uint128); function slot0() external view returns (uint160 sqrtPriceX96, int24 tick, uint16 observationIndex, uint16 observationCardinality, uint16 observationCardinalityNext, uint32 feeProtocol, bool unlocked); }
    #[sol(rpc)] interface IPoolManager { 
        // Deployed Uniswap V4 PoolManager emits the 8-param Initialize (adds
        // sqrtPriceX96 + tick). The old 6-param draft hashes to a different topic0
        // and silently matches 0 logs — which is why V4 discovery seeded nothing.
        event Initialize(bytes32 indexed poolId, address indexed currency0, address indexed currency1, uint24 fee, int24 tickSpacing, address hooks, uint160 sqrtPriceX96, int24 tick);
        function getSlot0(bytes32 poolId) external view returns (uint160 sqrtPriceX96, int24 tick, uint24 protocolFee, uint24 lpFee); 
        function getLiquidity(bytes32 poolId) external view returns (uint128); 
    }
}

pub struct PoolDiscovery {
    http_url: String,
    state: State,
}

impl PoolDiscovery {
    pub fn new(http_url: String, state: State) -> Self {
        Self { http_url, state }
    }

    pub async fn discover_star_topology(&mut self) -> Result<usize> {
        info!("🌟 Starting Star Topology Discovery...");
        let url = self.http_url.parse()?;
        let client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::Http))
            .http(url);
        let provider = Arc::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .connect_client(client),
        );
        let hubs = vec![WETH, USDC, USDT, DAI, WBTC];
        let mut total_discovered = 0;

        info!("🔍 Scanning Uniswap V4 pools...");
        match self.discover_v4_pools(&provider).await {
            Ok(count) => { total_discovered += count; info!("   ✅ V4: {} pools discovered", count); }
            Err(e) => warn!("   ⚠️  V4 scan failed: {}", e),
        }

        let v2_factories = vec![("UniswapV2", UNI_V2_FACTORY, 30), ("SushiSwapV2", SUSHISWAP_V2_FACTORY, 30)];
        for (name, factory_addr, fee) in v2_factories {
            match self.discover_v2_factory(&provider, factory_addr, &hubs, fee).await {
                Ok(count) => { total_discovered += count; info!("   ✅ {}: {} pools discovered", name, count); }
                Err(e) => warn!("   ⚠️  {} scan failed: {}", name, e),
            }
        }

        let v3_factories = vec![("UniswapV3", UNI_V3_FACTORY), ("SushiSwapV3", SUSHISWAP_V3_FACTORY)];
        for (name, factory_addr) in v3_factories {
            match self.discover_v3_factory(&provider, factory_addr, &hubs).await {
                Ok(count) => { total_discovered += count; info!("   ✅ {}: {} pools discovered", name, count); }
                Err(e) => warn!("   ⚠️  {} scan failed: {}", name, e),
            }
        }

        Ok(total_discovered)
    }

    async fn discover_v4_pools(&self, provider: &Arc<RootProvider>) -> Result<usize> {
        use std::collections::HashSet;

        // Initialize supplies the pool identity/configuration. Its sqrt price and
        // tick are only the creation snapshot; current state is fetched from StateView.
        struct V4Init { pool_id: [u8; 32], c0: Address, c1: Address, fee: u32, tick_spacing: i32, hooks: Address }

        let pool_manager_addr = address!("000000000004444c5dc75cb358380d2e3de08a90");
        let current_block = provider.get_block_number().await?;
        let chain_id = provider.get_chain_id().await?;
        // Keep the all-Initialize metadata index on its own cursor. The active
        // pool-discovery cursor below may be complete and filters inactive pools,
        // so it cannot serve as the metadata index.
        let initialize_index = crate::state::v4_init_index::V4InitializeIndex::shared(chain_id);
        match initialize_index.backfill(provider.clone(), current_block).await {
            Ok(report) => info!(
                "[V4-INIT-INDEX] discovery handoff covered={}..={} logs={} headers={} metadata={}",
                report.from_block,
                report.through_block,
                report.log_requests,
                report.header_requests,
                report.metadata_entries
            ),
            Err(error) => warn!("[V4-INIT-INDEX] discovery handoff failed: {}", error),
        }
        // V4 Initialize fires ONCE at pool creation, so a short lookback misses older
        // pools that are still actively/deeply traded today. Env-tunable: raise toward V4
        // genesis (~21.69M, Jan 2025; ~3.6M blocks back) to capture all V4 pools — slower
        // one-time startup scan (windowed below), but the liq>0 filter keeps only active ones.
        let lookback: u64 = std::env::var("V4_DISCOVERY_LOOKBACK")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v.clamp(50_000, 10_000_000))
            // V4 launched at roughly block 21.69M. A 10M-block default covers
            // its full creation history on mainnet, not just recent activity.
            .unwrap_or(10_000_000);
        let start = current_block.saturating_sub(lookback);
        let scope = "v4_pool_manager";
        let cursor_path = archive_cursor_path(chain_id, scope);
        let previous_cursor = load_archive_cursor(&cursor_path, chain_id, scope);
        let (scan_start, initial_start) = archive_scan_start(
            start,
            current_block,
            previous_cursor.as_ref(),
            archive_cursor_overlap_blocks(),
        );
        info!(
            "[V4-DISCOVERY] archive cursor configured_start={} resume_from={} last_scanned={} head={}",
            start,
            scan_start,
            previous_cursor.as_ref().map(|cursor| cursor.last_scanned_block).unwrap_or(0),
            current_block
        );
        // A single 50k-range getLogs takes >10s and times out under node load.
        // Scan in small windows so each query stays well under the node timeout.
        let chunk = 2_000u64;

        let mut seen: HashSet<[u8; 32]> = HashSet::new();
        let mut discovered = 0usize;
        let state_view: Address = address!("7ffe42c4a5deea5b0fec41c94c136cf115597227");
        let state = self.state.clone();
        let workers = pool_discovery_workers();
        let mut from = scan_start;
        while from <= current_block {
            let to = (from + chunk - 1).min(current_block);
            let filter = Filter::new()
                .address(pool_manager_addr)
                .event_signature(IPoolManager::Initialize::SIGNATURE_HASH)
                .from_block(from)
                .to_block(to);
            let logs = provider.get_logs(&filter).await.map_err(|error| {
                anyhow::anyhow!("V4 discovery getLogs failed for blocks {from}-{to}: {error}")
            })?;
            let mut chunk_candidates = Vec::new();
            for log in logs {
                let prim_log = alloy::primitives::Log {
                    address: log.address(),
                    data: alloy::primitives::LogData::new_unchecked(log.topics().to_vec(), log.data().data.clone()),
                };
                let event = IPoolManager::Initialize::decode_log(&prim_log)
                    .map_err(|error| anyhow::anyhow!("V4 Initialize decode failed in blocks {from}-{to}: {error}"))?;
                if seen.insert(event.poolId.0) {
                    chunk_candidates.push(V4Init {
                        pool_id: event.poolId.0,
                        c0: event.currency0,
                        c1: event.currency1,
                        fee: event.fee.to::<u32>(),
                        tick_spacing: event.tickSpacing.as_i32(),
                        hooks: event.hooks,
                    });
                }
            }

            // Do not advance the durable log cursor until every candidate from
            // this range has been checked. A failed state read therefore retries
            // this range on the next run instead of losing the pool metadata.
            let outcomes: Vec<std::result::Result<usize, String>> = stream::iter(chunk_candidates)
                .map(|candidate| {
                    let state = state.clone();
                    let provider = provider.clone();
                    async move {
                        let pool_id = B256::from(candidate.pool_id);
                        if state.get_pool_by_id(&pool_id).is_some() {
                            return Ok(0usize);
                        }
                        let state_view = IPoolManager::new(state_view, provider);
                        let slot0_call = state_view.getSlot0(pool_id);
                        let liquidity_call = state_view.getLiquidity(pool_id);
                        let (slot0, liquidity) = tokio::join!(
                            slot0_call.call(),
                            liquidity_call.call(),
                        );
                        let (slot0, liquidity) = match (slot0, liquidity) {
                            (Ok(slot0), Ok(liquidity)) => (slot0, liquidity),
                            (Err(error), _) => return Err(format!("StateView.getSlot0 failed: {error}")),
                            (_, Err(error)) => return Err(format!("StateView.getLiquidity failed: {error}")),
                        };
                        let sqrt_price_x96 = U256::from(slot0.sqrtPriceX96);
                        let liq = liquidity;
                        if sqrt_price_x96.is_zero() || liq == 0 {
                            return Ok(0);
                        }
                        state.register_discovered_pool(Pool {
                            address: pool_manager_addr,
                            token0: candidate.c0,
                            token1: candidate.c1,
                            variant: PoolVariant::UniswapV4(UniswapV4Pool {
                                pool_id: candidate.pool_id,
                                sqrt_price_x96,
                                liquidity: liq,
                                tick: slot0.tick.as_i32(),
                                fee: candidate.fee,
                                hook_address: Some(candidate.hooks),
                                tick_spacing: candidate.tick_spacing,
                            }),
                            last_updated_block: state
                                .latest_block
                                .load(std::sync::atomic::Ordering::Relaxed)
                                .max(current_block),
                        });
                        state.mark_priority_pool(pool_id);
                        Ok(1)
                    }
                })
                .buffer_unordered(workers)
                .collect()
                .await;
            let mut chunk_seeded = 0usize;
            let mut failed_candidates = 0usize;
            for outcome in outcomes {
                match outcome {
                    Ok(seeded) => chunk_seeded += seeded,
                    Err(error) => {
                        failed_candidates += 1;
                        warn!("[V4-DISCOVERY] candidate state check failed; cursor will retry chunk {}-{}: {}", from, to, error);
                    }
                }
            }
            if failed_candidates > 0 {
                return Err(anyhow::anyhow!(
                    "V4 candidate state checks failed for {failed_candidates} pools in blocks {from}-{to}; archive cursor was not advanced"
                ));
            }
            discovered += chunk_seeded;
            persist_archive_cursor(
                &cursor_path,
                &ArchiveDiscoveryCursor {
                    version: 1,
                    chain_id,
                    scope: scope.to_string(),
                    initial_start_block: initial_start,
                    last_scanned_block: to,
                },
            )?;
            from = to + 1;
        }

        info!("[V4-DISCOVERY] seeded {} active pools in scanned range {}-{} (configured lookback {} blocks)", discovered, scan_start, current_block, lookback);
        info!("[V4-DISCOVERY] liquidity checks used bounded concurrency={}", workers);
        Ok(discovered)
    }

    /// V4-only discovery (Initialize events on the PoolManager singleton).
    /// Used at startup to seed the otherwise-empty V4 pool set without re-scanning
    /// the full V2/V3 universe (which is already warm-loaded from cache).
    pub async fn discover_v4_only(&mut self) -> Result<usize> {
        let url = self.http_url.parse()?;
        let client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::Http))
            .http(url);
        let provider = Arc::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .connect_client(client),
        );
        self.discover_v4_pools(&provider).await
    }

    /// Seed major Curve V2 (CryptoSwap / TriCrypto) pools with the full gamma
    /// params so the verified `compute_curve_v2_get_dy` can price them. These deep
    /// pools are where the largest arbs flow (the $39,970 whale was 5 Curve hops).
    pub async fn discover_curve_v2_pools(&self) -> Result<usize> {
        let url = self.http_url.parse()?;
        let client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::Http))
            .http(url);
        let provider = Arc::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .connect_client(client),
        );

        // Hand-picked deep CORE pools — always seeded, no liquidity gate (we know these
        // are deep). The factory sweep below adds the long tail. 2-coin CryptoSwap and
        // 3-coin TriCryptos coexist (the seeder is coin-count-agnostic).
        let core: [Address; 8] = [
            address!("D51a44d3FaE010294C616388b506AcdA1bfAAE46"), // TriCrypto2 USDT/WBTC/WETH
            address!("7F86Bf177Dd4F3494b841a37e810A34dD56c829B"), // TriCryptoUSDC
            address!("f5f5B97624542D72A9E06f04804Bf81baA15e2B4"), // TriCryptoUSDT
            address!("4eBdF703948ddCEA3B11f675B4D1Fba9d2414A14"), // TriCRV crvUSD/WETH/CRV
            address!("8301AE4fc9c624d1D396cbDAa1ed877821D7C511"), // CRV/ETH
            address!("B576491F1E6e5E62f1d8F26062Ee822B40B0E0d4"), // CVX/ETH
            address!("9409280DC1e6D33AB7A8C6EC03e5763FB61772B5"), // LDO/ETH
            address!("752eBeb79963cf0732E9c0fec72a49FD1DEfAEAC"), // T/ETH
        ];
        let mut added = 0usize;
        for paddr in core {
            if self.seed_cryptoswap_pool(&provider, paddr, false, CurveV2AbiFamily::Legacy).await { added += 1; }
        }
        info!("[CURVE-V2] Seeded {} core Curve V2 (CryptoSwap) pools", added);
        Ok(added)
    }

    /// Enumerate ALL CryptoSwap pools from the Curve factories and seed the LIQUID,
    /// hub-paired ones — grows the cycle graph from a handful of hand-picked pools to
    /// dozens of deep venues with no hardcoded addresses. Dust pools are filtered out
    /// (the XSP lesson: uncontested ≠ profitable when liquidity is $12). Bounded by
    /// CURVE_FACTORY_MAX_POOLS so RPC + graph size stay sane.
    pub async fn discover_curve_factories(&self) -> Result<usize> {
        alloy::sol! {
            #[sol(rpc)] interface ICurveFactory {
                function pool_count() external view returns (uint256);
                function pool_list(uint256 i) external view returns (address);
            }
        }
        let url = self.http_url.parse()?;
        let client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::Http))
            .http(url);
        let provider = Arc::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .connect_client(client),
        );
        // Verified on-chain (pool_count/pool_list present).
        let factories = [
            (address!("F18056Bbd320E96A48e3Fbf8bC061322531aac99"), CurveV2AbiFamily::Legacy), // CryptoSwap factory (2-coin)
            (address!("0c0e5f2fF0ff18a3be9b835635039256dC4B4963"), CurveV2AbiFamily::TricryptoNg), // Tricrypto-NG factory (3-coin)
            (address!("98EE851a00abeE0d95D08cF4CA2BdCE32aeaAF7F"), CurveV2AbiFamily::Legacy), // Crypto factory v1 (2-coin)
        ];
        let max_pools: usize = std::env::var("CURVE_FACTORY_MAX_POOLS")
            .ok().and_then(|v| v.parse().ok()).unwrap_or(120);
        // Seeding is expensive: every candidate requires several direct calls.
        // Bound addresses inspected separately from successful pools so sparse
        // factories cannot turn startup into an unbounded RPC scan.
        let scan_limit: usize = std::env::var("CURVE_FACTORY_SCAN_LIMIT")
            .ok().and_then(|v| v.parse().ok()).unwrap_or(500);
        let mut added = 0usize;
        let mut scanned = 0usize;
        'outer: for (factory, abi_family) in factories {
            let f = ICurveFactory::new(factory, provider.clone());
            let count = match f.pool_count().call().await { Ok(c) => c.to::<u64>(), Err(_) => continue };
            for i in 0..count {
                if added >= max_pools || scanned >= scan_limit { break 'outer; }
                scanned += 1;
                let paddr = match f.pool_list(U256::from(i)).call().await { Ok(p) => p, Err(_) => continue };
                if paddr == Address::ZERO { continue; }
                // liquidity gate ON: skips dust / non-hub pools.
                if self.seed_cryptoswap_pool(&provider, paddr, true, abi_family).await { added += 1; }
            }
        }
        info!("[CURVE-FACTORY] scanned {} factory addresses, seeded {} liquid CryptoSwap pools (seed_cap={} scan_cap={})", scanned, added, max_pools, scan_limit);
        Ok(added)
    }

    /// Read CryptoSwap params for ONE pool and seed it into state. Coin-count-agnostic
    /// (handles 2-coin price_scale() and 3-coin price_scale(uint256 i)). When
    /// `liquidity_gate` is true, only pools that hold a HUB token (WETH/USDC/USDT/DAI/
    /// WBTC) above a ~$25-30k depth threshold are kept — the dust filter. Non-CryptoSwap
    /// pools (no gamma) fail the param reads and are skipped. Returns true if seeded.
    async fn seed_cryptoswap_pool(
        &self,
        provider: &Arc<RootProvider>,
        paddr: Address,
        liquidity_gate: bool,
        abi_family: CurveV2AbiFamily,
    ) -> bool {
        alloy::sol! {
            #[sol(rpc)] interface ICryptoSwap {
                function coins(uint256 i) external view returns (address);
                function A() external view returns (uint256);
                function gamma() external view returns (uint256);
                function mid_fee() external view returns (uint256);
                function out_fee() external view returns (uint256);
                function fee_gamma() external view returns (uint256);
                function balances(uint256 i) external view returns (uint256);
                function price_scale(uint256 i) external view returns (uint256);
            }
            #[sol(rpc)] interface IERC20Dec { function decimals() external view returns (uint8); }
            #[sol(rpc)] interface ICryptoSwap2 { function price_scale() external view returns (uint256); }
        }
        // Hub tokens + min native-unit depth (~$25-30k) for the dust filter.
        const HUBS: [(Address, u128); 5] = [
            (address!("C02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2"), 8_000_000_000_000_000_000),         // WETH >= 8
            (address!("A0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48"), 25_000_000_000),                     // USDC >= 25k (6dec)
            (address!("dAC17F958D2ee523a2206206994597C13D831ec7"), 25_000_000_000),                     // USDT >= 25k (6dec)
            (address!("6B175474E89094C44Da98b954EedeAC495271d0F"), 25_000_000_000_000_000_000_000),     // DAI >= 25k (18dec)
            (address!("2260FAC5E5542a773Aa44fBCfeDf7C193bc2C599"), 30_000_000),                         // WBTC >= 0.3 (8dec)
        ];

        let c = ICryptoSwap::new(paddr, provider.clone());
        // Coin count (read until coins(i) reverts).
        let mut coins: Vec<Address> = Vec::new();
        for k in 0u64..3 {
            match c.coins(U256::from(k)).call().await { Ok(a) => coins.push(a), Err(_) => break }
        }
        if coins.len() < 2 { return false; }
        let n = coins.len();
        if n > 3 || (abi_family == CurveV2AbiFamily::TricryptoNg && n != 3) { return false; }

        // Balances + precisions first (cheap), so the dust gate can bail before the
        // heavier gamma/A/fee/price_scale reads.
        let mut balances: Vec<u128> = Vec::with_capacity(n);
        let mut precisions: Vec<U256> = Vec::with_capacity(n);
        for k in 0..n {
            match c.balances(U256::from(k as u64)).call().await {
                Ok(b) => balances.push(b.to::<u128>()),
                Err(_) => return false,
            }
            let dec = IERC20Dec::new(coins[k], provider.clone()).decimals().call().await.map(|d| d).unwrap_or(18);
            precisions.push(U256::from(10u128).pow(U256::from(18u32.saturating_sub(dec as u32))));
        }

        if liquidity_gate {
            let deep_enough = coins.iter().zip(balances.iter()).any(|(coin, bal)| {
                HUBS.iter().any(|(hub, min)| hub == coin && *bal >= *min)
            });
            if !deep_enough { return false; }
        }

        let (a, gamma, mid_fee, out_fee, fee_gamma) = match (
            c.A().call().await, c.gamma().call().await, c.mid_fee().call().await,
            c.out_fee().call().await, c.fee_gamma().call().await,
        ) {
            (Ok(a), Ok(g), Ok(mf), Ok(of), Ok(fg)) => (a, g, mf, of, fg),
            _ => return false,
        };

        let mut price_scale: Vec<U256> = Vec::with_capacity(n - 1);
        if n == 2 {
            let c2 = ICryptoSwap2::new(paddr, provider.clone());
            match c2.price_scale().call().await { Ok(p) => price_scale.push(p), Err(_) => return false }
        } else {
            for k in 0..(n - 1) {
                match c.price_scale(U256::from(k as u64)).call().await {
                    Ok(p) => price_scale.push(p),
                    Err(_) => return false,
                }
            }
        }

        let pool = Pool {
            address: paddr,
            token0: coins[0],
            token1: coins[1],
            variant: PoolVariant::CurveV2(CurveV2Pool {
                coins,
                balances,
                price_oracle: price_scale,
                lp_price: U256::ZERO,
                gamma,
                mid_fee: mid_fee.to::<u128>() as u32,
                out_fee: out_fee.to::<u128>() as u32,
                a: a.to::<u128>(),
                fee_gamma,
                precisions,
                swap_abi_family: Some(abi_family),
            }),
            last_updated_block: 0,
        };
        let pool_id = pool.get_id();
        self.state.register_discovered_pool(pool);
        // Keep the eight known deep pools in the bounded per-head refresh even
        // when competitor discovery has populated many other priority pools.
        if !liquidity_gate {
            self.state.mark_priority_pool(pool_id);
        }
        true
    }

    /// Harvest the V2/V3 pools that known competitor bots actually trade through.
    ///
    /// Instead of guessing which long-tail tokens matter, we read it off-chain: a
    /// competitor's transactions emit Sync (V2) / Swap (V3) events whose `address`
    /// IS the pool. We collect those pool addresses from the competitors' recent
    /// txs and add any we don't already track. This directly closes the coverage
    /// gap measured on-chain (≈half of competitor tokens were absent from our cache).
    pub async fn harvest_competitor_pools(&self, competitors: &[Address], lookback: u64) -> Result<usize> {
        use std::collections::HashSet;
        use alloy::rpc::types::Log;

        const TRANSFER_SIG: B256 = B256::new([0xdd,0xf2,0x52,0xad,0x1b,0xe2,0xc8,0x9b,0x69,0xc2,0xb0,0x68,0xfc,0x37,0x8d,0xaa,0x95,0x2b,0xa7,0xf1,0x63,0xc4,0xa1,0x16,0x28,0xf5,0x5a,0x4d,0xf5,0x23,0xb3,0xef]);
        // Sync(uint112,uint112) — V2 pools.
        const SYNC_SIG: B256 = B256::new([0x1c,0x41,0x1e,0x9a,0x96,0xe0,0x71,0x24,0x1c,0x2f,0x21,0xf7,0x72,0x6b,0x17,0xae,0x89,0xe3,0xca,0xb4,0xc7,0x8b,0xe5,0x0e,0x06,0x2b,0x03,0xa9,0xff,0xfb,0xba,0xd1]);
        // Swap(address,address,int256,int256,uint160,uint128,int24) — V3 pools.
        const V3SWAP_SIG: B256 = B256::new([0xc4,0x20,0x79,0xf9,0x4a,0x63,0x50,0xd7,0xe6,0x23,0x5f,0x29,0x17,0x49,0x24,0xf9,0x28,0xcc,0x2a,0xc8,0x18,0xeb,0x64,0xfe,0xd8,0x00,0x4e,0x11,0x5f,0xbc,0xca,0x67]);

        let url = self.http_url.parse()?;
        let client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::Http))
            .http(url);
        let provider = Arc::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .connect_client(client),
        );
        let head = provider.get_block_number().await.unwrap_or(0);
        if head == 0 { return Ok(0); }
        let from = head.saturating_sub(lookback);

        let addr_topic = |a: Address| -> B256 {
            let mut b = [0u8; 32];
            b[12..32].copy_from_slice(a.as_slice());
            B256::from(b)
        };

        // 1. Collect competitor tx hashes via Transfer events (bot as sender or recipient).
        let mut tx_hashes: HashSet<B256> = HashSet::new();
        for comp in competitors {
            let ct = addr_topic(*comp);
            for (pos_from, pos_to) in [(Some(ct), None), (None, Some(ct))] {
                let mut f = Filter::new().from_block(from).to_block(head).event_signature(TRANSFER_SIG);
                if let Some(t) = pos_from { f = f.topic1(t); }
                if let Some(t) = pos_to { f = f.topic2(t); }
                if let Ok(logs) = provider.get_logs(&f).await {
                    for l in logs { if let Some(h) = l.transaction_hash { tx_hashes.insert(h); } }
                }
            }
        }
        info!("[HARVEST] {} competitor tx(s) in last {} blocks", tx_hashes.len(), lookback);

        // 2. Extract pool addresses from Sync/Swap logs in those txs.
        let mut v2_pools: HashSet<Address> = HashSet::new();
        let mut v3_pools: HashSet<Address> = HashSet::new();
        for h in tx_hashes {
            if let Ok(Some(rec)) = provider.get_transaction_receipt(h).await {
                for log in rec.inner.logs() {
                    if let Some(t0) = log.topics().first() {
                        let a = log.address();
                        if *t0 == SYNC_SIG { v2_pools.insert(a); }
                        else if *t0 == V3SWAP_SIG { v3_pools.insert(a); }
                    }
                }
            }
        }

        // 3. Add pools we don't already track.
        let mut added = 0usize;
        for addr in v2_pools {
            if self.state.contains_pool(&addr) { continue; }
            let pair = IUniswapV2Pair::new(addr, provider.clone());
            let factory = pair.factory().call().await.map(|value| value).unwrap_or(Address::ZERO);
            let Some(fee) = supported_v2_factory_fee(factory) else {
                warn!(
                    "[HARVEST] skipping V2-like pool {} with unsupported factory {}",
                    addr, factory
                );
                continue;
            };
            if let (Ok(t0), Ok(t1), Ok(res)) = (
                pair.token0().call().await,
                pair.token1().call().await,
                pair.getReserves().call().await,
            ) {
                self.state.register_discovered_pool(Pool {
                    address: addr, token0: t0, token1: t1,
                    variant: PoolVariant::UniswapV2(UniswapV2Pool {
                        reserve0: res.reserve0.to::<u128>(),
                        reserve1: res.reserve1.to::<u128>(),
                        fee,
                    }),
                    last_updated_block: head,
                });
                let mut idb = [0u8; 32]; idb[12..32].copy_from_slice(addr.as_slice());
                self.state.mark_priority_pool(alloy::primitives::B256::from(idb));
                added += 1;
            }
        }
        for addr in v3_pools {
            if self.state.contains_pool(&addr) { continue; }
            let pool_c = IUniswapV3Pool::new(addr, provider.clone());
            if let (Ok(factory), Ok(t0), Ok(t1), Ok(fee), Ok(slot0), Ok(liq)) = (
                pool_c.factory().call().await,
                pool_c.token0().call().await,
                pool_c.token1().call().await,
                pool_c.fee().call().await,
                pool_c.slot0().call().await,
                pool_c.liquidity().call().await,
            ) {
                if !supported_v3_factory(factory) {
                    warn!(
                        "[HARVEST] skipping V3-like pool {} with unsupported factory {}",
                        addr, factory
                    );
                    continue;
                }
                self.state.register_discovered_pool(Pool {
                    address: addr, token0: t0, token1: t1,
                    variant: PoolVariant::UniswapV3(UniswapV3Pool {
                        sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
                        liquidity: liq, tick: slot0.tick.as_i32(), fee: fee.to::<u32>(),
                        factory: Some(factory),
                        real_reserve0: None, real_reserve1: None, ticks: Vec::new(),
                    }),
                    last_updated_block: head,
                });
                let mut idb = [0u8; 32]; idb[12..32].copy_from_slice(addr.as_slice());
                self.state.mark_priority_pool(alloy::primitives::B256::from(idb));
                added += 1;
            }
        }
        info!("[HARVEST] added {} new competitor pools (v2 + v3); {} priority pools tracked", added, self.state.priority_pools.len());
        Ok(added)
    }

    async fn discover_v2_factory(&self, provider: &Arc<RootProvider>, factory_addr: Address, hubs: &[Address], fee: u32) -> Result<usize> {
        let factory = IUniswapV2Factory::new(factory_addr, provider.clone());
        let len = factory.allPairsLength().call().await?.to::<usize>();
        let mut count = 0;
        for i in 0..len.min(100) {
            let pair_addr = factory.allPairs(U256::from(i)).call().await?;
            let pair = IUniswapV2Pair::new(pair_addr, provider.clone());
            let t0 = pair.token0().call().await?;
            let t1 = pair.token1().call().await?;
            if hubs.contains(&t0) || hubs.contains(&t1) {
                let res = pair.getReserves().call().await?;
                self.state.register_discovered_pool(Pool {
                    address: pair_addr, token0: t0, token1: t1,
                    // `fee` is already expressed in basis points (30 = 0.30%).
                    variant: PoolVariant::UniswapV2(UniswapV2Pool { reserve0: res.reserve0.to::<u128>(), reserve1: res.reserve1.to::<u128>(), fee }),
                    last_updated_block: 0,
                });
                count += 1;
            }
        }
        Ok(count)
    }

    async fn discover_v3_factory(&self, provider: &Arc<RootProvider>, factory_addr: Address, hubs: &[Address]) -> Result<usize> {
        let factory = IUniswapV3Factory::new(factory_addr, provider.clone());
        let mut count = 0;
        for i in 0..hubs.len() {
            for j in i+1..hubs.len() {
                for &fee in &V3_FEE_TIERS {
                    if let Ok(pool_res) = factory.getPool(hubs[i], hubs[j], Uint::<24, 1>::from(fee)).call().await {
                        let pool_addr = pool_res;
                        if pool_addr != Address::ZERO {
                            let pool_c = IUniswapV3Pool::new(pool_addr, provider.clone());
                            if let Ok(slot0) = pool_c.slot0().call().await {
                                let liq = pool_c.liquidity().call().await?;
                                if liq > 0 {
                                    self.state.register_discovered_pool(Pool {
                                        address: pool_addr, token0: hubs[i], token1: hubs[j],
                                        variant: PoolVariant::UniswapV3(UniswapV3Pool {
                                            sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
                                            liquidity: liq, tick: slot0.tick.as_i32(), fee,
                                            factory: Some(factory_addr),
                                            real_reserve0: None, real_reserve1: None, ticks: Vec::new(),
                                        }),
                                        last_updated_block: 0,
                                    });
                                    count += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(count)
    }

    /// FULL V3 discovery via PoolCreated events — vs discover_v3_factory which only probes
    /// hub×hub pairs (~337 pools). Scans Uniswap/Sushi/Pancake V3 factories over
    /// V3_DISCOVERY_LOOKBACK blocks (windowed), seeds every pool with live liquidity, and
    /// marks it priority so the per-block refresher keeps it fresh. V3 is in ~72% of top
    /// arbs and we had almost none — this is the biggest coverage lever.
    pub async fn discover_v3_all(&self) -> Result<usize> {
        use std::collections::HashSet;
        let url = self.http_url.parse()?;
        let client = alloy::rpc::client::RpcClient::builder()
            .layer(crate::rpc_audit::layer(crate::rpc_audit::RpcTransport::Http))
            .http(url);
        let provider = Arc::new(
            ProviderBuilder::new()
                .disable_recommended_fillers()
                .connect_client(client),
        );
        let current_block = provider.get_block_number().await?;
        let chain_id = provider.get_chain_id().await?;
        let lookback: u64 = std::env::var("V3_DISCOVERY_LOOKBACK")
            .ok().and_then(|v| v.parse::<u64>().ok())
            .map(|v| v.clamp(50_000, 20_000_000))
            // Full V3 coverage needs to reach back to the 2021 factory launch.
            // This scan is opt-in and should run against a local/archive-capable RPC.
            .unwrap_or(20_000_000);
        let start = current_block.saturating_sub(lookback);
        let overlap_blocks = archive_cursor_overlap_blocks();
        let chunk = 2_000u64;
        let factories = [UNI_V3_FACTORY, SUSHISWAP_V3_FACTORY, PANCAKESWAP_V3_FACTORY];

        let mut seen: HashSet<Address> = HashSet::new();
        let state = self.state.clone();
        let workers = pool_discovery_workers();
        let mut seeded = 0usize;
        for factory in factories {
            let scope = format!("v3_{factory}");
            let cursor_path = archive_cursor_path(chain_id, &scope);
            let previous_cursor = load_archive_cursor(&cursor_path, chain_id, &scope);
            let (scan_start, initial_start) = archive_scan_start(
                start,
                current_block,
                previous_cursor.as_ref(),
                overlap_blocks,
            );
            info!(
                "[V3-DISCOVERY] factory={:?} archive cursor configured_start={} resume_from={} last_scanned={} head={}",
                factory,
                start,
                scan_start,
                previous_cursor.as_ref().map(|cursor| cursor.last_scanned_block).unwrap_or(0),
                current_block
            );
            let mut from = scan_start;
            while from <= current_block {
                let to = (from + chunk - 1).min(current_block);
                let filter = Filter::new()
                    .address(factory)
                    .event_signature(IUniswapV3Factory::PoolCreated::SIGNATURE_HASH)
                    .from_block(from)
                    .to_block(to);
                let logs = provider.get_logs(&filter).await.map_err(|error| {
                    anyhow::anyhow!(
                        "V3 discovery getLogs failed for factory {factory:?}, blocks {from}-{to}: {error}"
                    )
                })?;
                let mut chunk_candidates = Vec::new();
                for log in logs {
                    let prim = alloy::primitives::Log {
                        address: log.address(),
                        data: alloy::primitives::LogData::new_unchecked(log.topics().to_vec(), log.data().data.clone()),
                    };
                    let ev = IUniswapV3Factory::PoolCreated::decode_log(&prim)
                        .map_err(|error| anyhow::anyhow!("V3 PoolCreated decode failed for factory {factory:?}, blocks {from}-{to}: {error}"))?;
                    if seen.insert(ev.pool) {
                        chunk_candidates.push((ev.pool, ev.token0, ev.token1, ev.fee.to::<u32>()));
                    }
                }

                // Commit this log range only after all its candidate state reads
                // have completed. Transient pool-call failures remain retryable.
                let outcomes: Vec<std::result::Result<usize, String>> = stream::iter(chunk_candidates)
                    .map(|(pool_addr, token0, token1, fee)| {
                        let state = state.clone();
                        let provider = provider.clone();
                        async move {
                            let mut id_bytes = [0u8; 32];
                            id_bytes[12..32].copy_from_slice(pool_addr.as_slice());
                            let pool_id = B256::from(id_bytes);
                            if state.get_pool_by_id(&pool_id).is_some() {
                                return Ok(0usize);
                            }
                            let pool = IUniswapV3Pool::new(pool_addr, provider);
                            let slot0_call = pool.slot0();
                            let liquidity_call = pool.liquidity();
                            let (slot0, liquidity) = tokio::join!(slot0_call.call(), liquidity_call.call());
                            let (slot0, liquidity) = match (slot0, liquidity) {
                                (Ok(slot0), Ok(liquidity)) => (slot0, liquidity),
                                (Err(error), _) => return Err(format!("V3 slot0 failed for {pool_addr}: {error}")),
                                (_, Err(error)) => return Err(format!("V3 liquidity failed for {pool_addr}: {error}")),
                            };
                            let liquidity = liquidity;
                            if liquidity == 0 {
                                return Ok(0);
                            }
                            state.register_discovered_pool(Pool {
                                address: pool_addr,
                                token0,
                                token1,
                                variant: PoolVariant::UniswapV3(UniswapV3Pool {
                                    sqrt_price_x96: U256::from(slot0.sqrtPriceX96),
                                    liquidity,
                                    tick: slot0.tick.as_i32(),
                                    fee,
                                    factory: Some(factory),
                                    real_reserve0: None,
                                    real_reserve1: None,
                                    ticks: Vec::new(),
                                }),
                                last_updated_block: state
                                    .latest_block
                                    .load(std::sync::atomic::Ordering::Relaxed)
                                    .max(current_block),
                            });
                            state.mark_priority_pool(pool_id);
                            Ok(1)
                        }
                    })
                    .buffer_unordered(workers)
                    .collect()
                    .await;
                let mut failed_candidates = 0usize;
                for outcome in outcomes {
                    match outcome {
                        Ok(count) => seeded += count,
                        Err(error) => {
                            failed_candidates += 1;
                            warn!("[V3-DISCOVERY] candidate state check failed; cursor will retry factory={factory:?} blocks={from}-{to}: {}", error);
                        }
                    }
                }
                if failed_candidates > 0 {
                    return Err(anyhow::anyhow!(
                        "V3 candidate state checks failed for {failed_candidates} pools at factory {factory:?}, blocks {from}-{to}; archive cursor was not advanced"
                    ));
                }
                persist_archive_cursor(
                    &cursor_path,
                    &ArchiveDiscoveryCursor {
                        version: 1,
                        chain_id,
                        scope: scope.clone(),
                        initial_start_block: initial_start,
                        last_scanned_block: to,
                    },
                )?;
                from = to + 1;
            }
        }
        info!("[V3-DISCOVERY] liquidity checks used bounded concurrency={}", workers);
        info!("[V3-DISCOVERY] Seeded {} live V3 pools across configured archive history", seeded);
        Ok(seeded)
    }
}
