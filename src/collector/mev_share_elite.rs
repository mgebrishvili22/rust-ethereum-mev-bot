//! Phase 5 & 6: MEV-Share Elite Integration (Multi-Provider & Header Optimization)
//!
//! High-performance real-time private order flow monitoring using SSE
//! and advanced hint reconstruction using REVM.

use alloy::primitives::{address, Address, Bytes, TxHash, B256, U256};
use anyhow::Result;
use eventsource_client::{Client, SSE, ClientBuilder};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn, error};
use crate::collector::CollectorEvent;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

fn instant_now() -> Instant {
    Instant::now()
}

pub const MEV_SHARE_FLASHBOTS: &str = "https://mev-share.flashbots.net";
pub const MEV_SHARE_TITAN: &str = "https://your-rpc-endpoint.example";
pub const MEV_SHARE_BLOXROUTE: &str = "https://mev.api.blxrbdn.com";
pub const MEV_SHARE_BUILDERNET: &str = "https://rpc.buildernet.org";
pub const MEV_SHARE_BEAVER: &str = "https://rpc.beaverbuild.org";

/// Matches the ACTUAL Flashbots MEV-Share SSE event JSON: top-level `hash`, `logs`, `txs`
/// (all optional per the originator's share level). The old struct expected a `hints`
/// array that the stream never sends — so EVERY hint failed serde and was silently
/// dropped (0 hints reached the bot despite the stream working). Verified live via curl:
///   data: {"hash":"0x..","logs":[{"address":"0x..","topics":["0x.."],"data":"0x.."}], ...}
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MevShareHint {
    #[serde(default)]
    pub hash: Option<TxHash>,
    #[serde(default)]
    pub logs: Vec<LogHint>,
    #[serde(default)]
    pub txs: Vec<TxHint>,
    #[serde(skip, default = "instant_now")]
    pub observed_at: Instant,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TxHint {
    #[serde(default)]
    pub hash: Option<TxHash>,
    #[serde(default)]
    pub to: Option<Address>,
    #[serde(rename = "functionSelector", default)]
    pub function_selector: Option<String>,
    #[serde(rename = "callData", default)]
    pub call_data: Option<Bytes>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LogHint {
    pub address: Address,
    pub topics: Vec<B256>,
    pub data: Option<Bytes>,
}

pub struct MevShareEliteListener {
    event_tx: crate::collector::EventSender,
}

impl MevShareEliteListener {
    pub fn new(event_tx: crate::collector::EventSender) -> Self {
        Self { event_tx }
    }

    pub async fn start(&self) -> Result<()> {
        info!("[MEV-SHARE] Initializing Elite Multi-Provider SSE listener (360-degree coverage)");

        // Only start a provider when we can actually authenticate to it.
        // Flashbots MEV-Share is public (keyless); the rest need a key/auth, and
        // starting them without one just produces a 403/404 reconnect storm.
        let key_present = |var: &str| std::env::var(var).map(|v| !v.trim().is_empty()).unwrap_or(false);
        let all_providers = vec![
            ("Flashbots", MEV_SHARE_FLASHBOTS, true),
            ("Titan", MEV_SHARE_TITAN, key_present("TITAN_API_KEY")),
            ("Bloxroute", MEV_SHARE_BLOXROUTE, key_present("BLOXROUTE_AUTH")),
            ("BuilderNet", MEV_SHARE_BUILDERNET, key_present("BUILDERNET_API_KEY")),
            ("Beaver", MEV_SHARE_BEAVER, key_present("BEAVER_API_KEY")),
        ];
        let providers: Vec<(&str, &str)> = all_providers
            .into_iter()
            .filter_map(|(name, url, enabled)| {
                if enabled {
                    Some((name, url))
                } else {
                    info!("[MEV-SHARE] Skipping {} (no API key/auth configured)", name);
                    None
                }
            })
            .collect();

        for (name, url) in providers {
            let tx = self.event_tx.clone();
            let url = url.to_string();
            let name = name.to_string();

                    tokio::spawn(async move {
                        info!("[MEV-SHARE] Starting stream for provider: {}", name);

                        let paths = vec!["/mev-share", "/", "/events", "/sse"];
                        let mut path_idx = 0;

                        loop {
                            let current_path = paths[path_idx % paths.len()];
                            let full_url = if url.ends_with('/') {
                                format!("{}{}", url, &current_path[1..])
                            } else {
                                format!("{}{}", url, current_path)
                            };

                            let res = Self::build_client(&name, &full_url);
                            let client = match res {
                                Ok(c) => c,
                                Err(e) => {
                                    error!("[MEV-SHARE-{}] Client Build Error: {:?}", name, e);
                                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                                    continue;
                                }
                            };

                            let mut stream = client.stream();
                            while let Some(event) = stream.next().await {
                                match event {
                                    Ok(SSE::Event(ev)) => {
                                        if ev.event_type == "message" || ev.event_type == "data" || ev.event_type == "" {
                                            if let Ok(hint) = serde_json::from_str::<MevShareHint>(&ev.data) {
                                                let _ = tx.send(CollectorEvent::MevShareHint(Self::map_to_legacy(hint)));
                                            }
                                        }
                                    }
                                    Ok(SSE::Comment(c)) => debug!("[MEV-SHARE-{}] SSE Comment: {}", name, c),
                                    Err(e) => {
                                        let err_str = format!("{:?}", e);
                                        if err_str.contains("405") || err_str.contains("404") {
                                            warn!("[MEV-SHARE-{}] Path {} failed ({}). Rotating path...", name, current_path, err_str);
                                            path_idx += 1;
                                        } else if err_str.contains("403") {
                                            warn!("[MEV-SHARE-{}] Forbidden (403). Requires API Key or Auth.", name);
                                            tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                                        } else {
                                            warn!("[MEV-SHARE-{}] Stream Error: {:?}", name, e);
                                        }
                                        break;
                                    }
                                }
                            }
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                        }
                    });
        }
        Ok(())
    }

    fn build_client(name: &str, url: &str) -> Result<Box<dyn Client>> {
        let mut builder = ClientBuilder::for_url(url)?;

        // Standardizing User-Agent to match standard browser requests to avoid WAF blocking
        builder = builder.header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")?;
        builder = builder.header("Accept", "text/event-stream")?;
        builder = builder.header("Cache-Control", "no-cache")?;
        builder = builder.header("Connection", "keep-alive")?;

        match name {
            "Bloxroute" => {
                if let Ok(auth) = std::env::var("BLOXROUTE_AUTH") {
                    // Bloxroute expects raw auth token or 'Bearer <token>' depending on endpoint
                    builder = builder.header("Authorization", &auth)?;
                    info!("[MEV-SHARE-Bloxroute] Auth header injected.");
                } else {
                    warn!("[MEV-SHARE-Bloxroute] BLOXROUTE_AUTH missing in .env");
                }
            }
            "Titan" => {
                if let Ok(key) = std::env::var("TITAN_API_KEY") {
                    builder = builder.header("X-API-KEY", &key)?;
                    info!("[MEV-SHARE-Titan] API Key injected.");
                } else {
                    warn!("[MEV-SHARE-Titan] TITAN_API_KEY missing in .env");
                }
            }
            "Beaver" => {
                if let Ok(key) = std::env::var("BEAVER_API_KEY") {
                    builder = builder.header("X-API-KEY", &key)?;
                    info!("[MEV-SHARE-Beaver] API Key injected.");
                }
            }
            _ => {}
        }

        Ok(Box::new(builder.build()))
    }
    /// Bridging SSE types to existing CollectorEvent structures
    fn map_to_legacy(hint: MevShareHint) -> crate::collector::mev_share::MevShareHint {
        let mut mapped_hints = Vec::new();

        // logs[] → a single Logs hint (pool address + topics → predictive backrun target).
        if !hint.logs.is_empty() {
            let mapped_logs = hint.logs.iter().map(|l| crate::collector::mev_share::LogHint {
                address: l.address,
                topics: l.topics.iter().map(|t| t.0).collect(),
                data: l.data.clone(),
            }).collect();
            mapped_hints.push(crate::collector::mev_share::Hint::Logs { logs: mapped_logs });
        }

        // txs[] → the touched contract (ContractAddress) + function selector, when shared.
        for tx in &hint.txs {
            if let Some(to) = tx.to {
                mapped_hints.push(crate::collector::mev_share::Hint::ContractAddress { address: to });
            }
            if let Some(sel) = &tx.function_selector {
                let mut s = [0u8; 4];
                if let Ok(bytes) = hex::decode(sel.trim_start_matches("0x")) {
                    if bytes.len() >= 4 { s.copy_from_slice(&bytes[0..4]); }
                }
                mapped_hints.push(crate::collector::mev_share::Hint::FunctionSelector { selector: s });
            }
        }

        crate::collector::mev_share::MevShareHint {
            hash: hint.hash,
            hints: mapped_hints,
            source_txs: hint
                .txs
                .iter()
                .map(|tx| crate::collector::mev_share::MevShareTxHint {
                    hash: tx.hash,
                    to: tx.to,
                    function_selector: tx.function_selector.clone(),
                    call_data: tx.call_data.clone(),
                })
                .collect(),
            valid_from: 0,
            valid_until: 0,
            id: hint.hash.map(|h| format!("{:?}", h)).unwrap_or_default(),
            observed_at: hint.observed_at,
        }
    }
}

/// Advanced Intent Solver: Reconstructs hidden trades from partial hints
pub struct IntentSolver {
    state: Arc<crate::state::State>,
}

impl IntentSolver {
    pub fn new(state: Arc<crate::state::State>) -> Self {
        Self { state }
    }

    /// Decode changed pools into an isolated overlay. Canonical pool state is
    /// never mutated by a pending/private transaction hint.
    pub fn solve_hint(&self, hint: &crate::collector::mev_share::MevShareHint) -> Vec<(B256, crate::state::pool::Pool)> {
        let mut target_contract = None;
        let mut updated: HashMap<B256, crate::state::pool::Pool> = HashMap::new();
        let mut hinted_logs = Vec::new();

        for h in &hint.hints {
            match h {
                crate::collector::mev_share::Hint::ContractAddress { address } => target_contract = Some(*address),
                crate::collector::mev_share::Hint::FunctionSelector { selector: s } => {
                    debug!("[INTENT-SOLVER] Function selector identified: {:?}", hex::encode(s));
                }
                crate::collector::mev_share::Hint::Logs { logs } => {
                    hinted_logs.extend(logs.iter().cloned());
                }
                _ => {}
            }
        }
        updated.extend(self.process_logs(&hinted_logs));

        // BUGFIX: many MEV-Share hints reveal ONLY the contract address (no logs). We were
        // dropping every one of those — the hint→backrun channel produced 0 opps. If the
        // hinted contract is a POOL we track, it's a direct backrun target; add it.
        if let Some(addr) = target_contract {
            let mut id = [0u8; 32];
            id[12..32].copy_from_slice(addr.as_slice());
            let pool_id = B256::from(id);
            if !updated.contains_key(&pool_id) {
                if let Some(pool) = self.state.get_pool_by_id(&pool_id) {
                    info!("[INTENT-SOLVER] hinted pool {:?} → backrun target", addr);
                    updated.insert(pool_id, pool);
                }
            } else if self.is_known_router(addr) {
                debug!("[INTENT-SOLVER] hint for known router (no direct pool map): {:?}", addr);
            }
        }
        updated.into_iter().collect()
    }

    fn process_logs(&self, logs: &[crate::collector::mev_share::LogHint]) -> Vec<(B256, crate::state::pool::Pool)> {
        let sync_topic = alloy::primitives::keccak256("Sync(uint112,uint112)");
        let swap_v2_topic = alloy::primitives::keccak256(
            "Swap(address,uint256,uint256,uint256,uint256,address)",
        );
        let swap_v3_topic = B256::from_slice(&hex::decode("c42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67").unwrap());
        let swap_v4_topic = alloy::primitives::keccak256("Swap(bytes32,address,int128,int128,uint160,uint128,int24,uint24)");

        let mut updated = HashMap::new();
        // LogHint does not retain transaction indexes. Keep the state
        // transition represented by each Sync so a later Swap is treated as
        // its paired event only when its amounts reproduce that exact state.
        let mut v2_sync_transitions: HashMap<B256, (crate::state::pool::Pool, crate::state::pool::Pool)> =
            HashMap::new();
        for log in logs {
            if log.topics.is_empty() { continue; }
            let topic0 = B256::from(log.topics[0]);

            if topic0 == sync_topic {
                let id = address_pool_id(log.address);
                let previous = updated
                    .get(&id)
                    .cloned()
                    .or_else(|| self.state.get_pool_by_id(&id));
                if let Some((id, pool)) = self.handle_sync_log(log, previous.as_ref()) {
                    if let Some(previous) = previous {
                        v2_sync_transitions.insert(id, (previous, pool.clone()));
                    }
                    updated.insert(id, pool);
                }
            } else if topic0 == swap_v2_topic {
                // Validate the full event shape before using its amounts.
                if let Err(reason) = decode_v2_swap_amounts(log) {
                    warn!(
                        "[MEVSHARE-HINT-DECODE] stage=pool_reconstruction outcome=rejected reason={} pool={}",
                        reason, log.address
                    );
                    return Vec::new();
                }
                let id = address_pool_id(log.address);
                if let Some((before_sync, sync_post)) = v2_sync_transitions.remove(&id) {
                    match self.handle_swap_v2_log(log, Some(&before_sync)) {
                        Ok(Some((_, swap_post))) => {
                            if v2_pool_reserves(&swap_post) == v2_pool_reserves(&sync_post) {
                                // The disclosed amounts exactly explain the
                                // Sync state from its preceding pool state.
                                continue;
                            }
                        }
                        Ok(None) => {}
                        Err(reason) => {
                            warn!(
                                "[MEVSHARE-HINT-DECODE] stage=pool_reconstruction outcome=rejected reason={} pool={}",
                                reason, log.address
                            );
                            return Vec::new();
                        }
                    }
                }
                match self.handle_swap_v2_log(log, updated.get(&id)) {
                    Ok(Some((id, pool))) => {
                        updated.insert(id, pool);
                    }
                    Ok(None) => {
                        // Unknown emitters are handled by the bounded pool
                        // hydrator; they cannot enter this execution overlay.
                    }
                    Err(reason) => {
                        warn!(
                            "[MEVSHARE-HINT-DECODE] stage=pool_reconstruction outcome=rejected reason={} pool={}",
                            reason, log.address
                        );
                        // Do not return a partial transaction state if one of
                        // its disclosed swaps cannot be reconstructed.
                        return Vec::new();
                    }
                }
            } else if topic0 == swap_v3_topic {
                if let Some((id, pool)) = self.handle_swap_v3_log(log) { updated.insert(id, pool); }
            } else if topic0 == swap_v4_topic && log.topics.len() >= 2 {
                if let Some((id, pool)) = self.handle_swap_v4_log(log) { updated.insert(id, pool); }
            }
        }
        updated.into_iter().collect()
    }

    fn handle_swap_v2_log(
        &self,
        log: &crate::collector::mev_share::LogHint,
        previous_overlay: Option<&crate::state::pool::Pool>,
    ) -> Result<Option<(B256, crate::state::pool::Pool)>, &'static str> {
        let amounts = decode_v2_swap_amounts(log)?;
        let pool_id = address_pool_id(log.address);
        let Some(mut pool) = previous_overlay
            .cloned()
            .or_else(|| self.state.get_pool_by_id(&pool_id))
        else {
            return Ok(None);
        };

        let crate::state::pool::PoolVariant::UniswapV2(v2) = &pool.variant else {
            return Err("unsupported_pool_variant");
        };

        let amount0_in = u128::try_from(amounts[0]).map_err(|_| "amount0_in_out_of_range")?;
        let amount1_in = u128::try_from(amounts[1]).map_err(|_| "amount1_in_out_of_range")?;
        let amount0_out = u128::try_from(amounts[2]).map_err(|_| "amount0_out_out_of_range")?;
        let amount1_out = u128::try_from(amounts[3]).map_err(|_| "amount1_out_out_of_range")?;

        let reserve0_after_in = v2
            .reserve0
            .checked_add(amount0_in)
            .ok_or("reserve0_overflow")?;
        let reserve1_after_in = v2
            .reserve1
            .checked_add(amount1_in)
            .ok_or("reserve1_overflow")?;
        let reserve0 = reserve0_after_in
            .checked_sub(amount0_out)
            .ok_or("reserve0_underflow")?;
        let reserve1 = reserve1_after_in
            .checked_sub(amount1_out)
            .ok_or("reserve1_underflow")?;

        pool.update_v2_reserves(reserve0, reserve1);
        Ok(Some((pool_id, pool)))
    }

    fn handle_sync_log(
        &self,
        log: &crate::collector::mev_share::LogHint,
        previous_overlay: Option<&crate::state::pool::Pool>,
    ) -> Option<(B256, crate::state::pool::Pool)> {
        let data = log.data.as_ref()?;
        if data.len() < 64 { return None; }
        let r0 = U256::from_be_slice(&data[0..32]);
        let r1 = U256::from_be_slice(&data[32..64]);

        let mut id = [0u8; 32];
        id[12..32].copy_from_slice(log.address.as_slice());
        let pool_id = B256::from(id);

        let mut pool = previous_overlay
            .cloned()
            .or_else(|| self.state.get_pool_by_id(&pool_id))?;
        info!("[PREDICTIVE-SYNC] MEV-Share Hint: Pool {:?} r0={} r1={}", log.address, r0, r1);
        pool.update_v2_reserves(r0.to::<u128>(), r1.to::<u128>());
        Some((pool_id, pool))
    }

    fn handle_swap_v3_log(&self, log: &crate::collector::mev_share::LogHint) -> Option<(B256, crate::state::pool::Pool)> {
        let mut id = [0u8; 32];
        id[12..32].copy_from_slice(log.address.as_slice());
        let pool_id = B256::from(id);
        let data = log.data.as_ref()?;
        if data.len() < 160 { return None; }
        let mut pool = self.state.get_pool_by_id(&pool_id)?;
        let sqrt_price_x96 = U256::from_be_slice(&data[64..96]);
        let liquidity = u128::from_be_bytes(<[u8; 16]>::try_from(&data[112..128]).ok()?);
        let tick = decode_signed_i24(&data[157..160])?;
        pool.update_v3_state(sqrt_price_x96, liquidity, tick);
        info!("[PREDICTIVE-SWAP] MEV-Share V3 pool {:?} sqrt={} tick={}", log.address, sqrt_price_x96, tick);
        Some((pool_id, pool))
    }

    fn handle_swap_v4_log(&self, log: &crate::collector::mev_share::LogHint) -> Option<(B256, crate::state::pool::Pool)> {
        let pool_id = B256::from(log.topics[1]);
        let data = log.data.as_ref()?;
        if data.len() < 192 { return None; }
        let mut pool = self.state.get_pool_by_id(&pool_id)?;
        let sqrt_price_x96 = U256::from_be_slice(&data[64..96]);
        let liquidity = u128::from_be_bytes(<[u8; 16]>::try_from(&data[112..128]).ok()?);
        let tick = decode_signed_i24(&data[157..160])?;
        pool.update_v4_state(sqrt_price_x96, liquidity, tick);
        info!("[PREDICTIVE-SWAP] MEV-Share V4 pool {:?} sqrt={} tick={}", pool_id, sqrt_price_x96, tick);
        Some((pool_id, pool))
    }

    fn is_known_router(&self, addr: Address) -> bool {
        // Simplified check, could use a full router whitelist
        let routers = vec![
            address!("E592427A0AEce92De3Edee1F18E0157C05861564"), // Uni V3
            address!("3fC91A3afd70395Cd496C647d5a6CC9D4B2b7FAD"), // Universal Router
            address!("Def1C0ded9bec7F1a1670819833240f027b25EfF"), // 0x
        ];
        routers.contains(&addr)
    }
}

/// Bridge ReconEngine to use IntentSolver
pub struct HintReconEngine {
    solver: IntentSolver,
}

impl HintReconEngine {
    pub fn new(state: Arc<crate::state::State>) -> Self {
        Self { solver: IntentSolver::new(state) }
    }

    pub fn process_hint(&self, hint: &crate::collector::mev_share::MevShareHint) -> Vec<(B256, crate::state::pool::Pool)> {
        self.solver.solve_hint(hint)
    }

    /// Return untracked emitters for supported V2/V3 swap-state logs. Pool
    /// hydration validates factory, fee, and state before registration, so a
    /// hinted arbitrary contract cannot enter the executable pool graph.
    pub fn untracked_swap_pool_addresses(
        &self,
        hint: &crate::collector::mev_share::MevShareHint,
    ) -> Vec<Address> {
        let sync_v2 = alloy::primitives::keccak256("Sync(uint112,uint112)");
        let swap_v2 = alloy::primitives::keccak256(
            "Swap(address,uint256,uint256,uint256,uint256,address)",
        );
        let swap_v3 = alloy::primitives::keccak256(
            "Swap(address,address,int256,int256,uint160,uint128,int24)",
        );
        let mut addresses = HashSet::new();
        for item in &hint.hints {
            let crate::collector::mev_share::Hint::Logs { logs } = item else {
                continue;
            };
            for log in logs {
                let Some(topic0) = log.topics.first().copied().map(B256::from) else {
                    continue;
                };
                if topic0 != sync_v2 && topic0 != swap_v2 && topic0 != swap_v3 {
                    continue;
                }
                if !self.solver.state.contains_pool(&log.address) {
                    addresses.insert(log.address);
                }
            }
        }
        let mut addresses: Vec<_> = addresses.into_iter().collect();
        addresses.sort_unstable();
        addresses
    }
}

fn address_pool_id(address: Address) -> B256 {
    let mut id = [0u8; 32];
    id[12..32].copy_from_slice(address.as_slice());
    B256::from(id)
}

fn v2_pool_reserves(pool: &crate::state::pool::Pool) -> Option<(u128, u128)> {
    match &pool.variant {
        crate::state::pool::PoolVariant::UniswapV2(v2) => Some((v2.reserve0, v2.reserve1)),
        _ => None,
    }
}

fn decode_v2_swap_amounts(
    log: &crate::collector::mev_share::LogHint,
) -> Result<[U256; 4], &'static str> {
    if log.topics.len() != 3 {
        return Err("invalid_v2_swap_topics");
    }
    let data = log.data.as_ref().ok_or("missing_v2_swap_data")?;
    if data.len() != 128 {
        return Err("invalid_v2_swap_data_len");
    }
    Ok([
        U256::from_be_slice(&data[0..32]),
        U256::from_be_slice(&data[32..64]),
        U256::from_be_slice(&data[64..96]),
        U256::from_be_slice(&data[96..128]),
    ])
}

fn decode_signed_i24(bytes: &[u8]) -> Option<i32> {
    if bytes.len() != 3 { return None; }
    let value = ((bytes[0] as i32) << 16) | ((bytes[1] as i32) << 8) | bytes[2] as i32;
    Some(if value & 0x80_0000 != 0 { value | !0xFF_FFFF } else { value })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::pool::{Pool, PoolVariant, UniswapV2Pool};

    fn test_pool() -> Pool {
        Pool {
            address: address!("0000000000000000000000000000000000000011"),
            token0: address!("0000000000000000000000000000000000000022"),
            token1: address!("0000000000000000000000000000000000000033"),
            variant: PoolVariant::UniswapV2(UniswapV2Pool {
                reserve0: 100,
                reserve1: 200,
                fee: 30,
            }),
            last_updated_block: 100,
        }
    }

    fn word(value: u128) -> [u8; 32] {
        let mut word = [0u8; 32];
        word[16..].copy_from_slice(&value.to_be_bytes());
        word
    }

    fn v2_swap_log(pool: Address, amounts: [u128; 4]) -> crate::collector::mev_share::LogHint {
        let topic0: [u8; 32] = alloy::primitives::keccak256(
            "Swap(address,uint256,uint256,uint256,uint256,address)",
        )
        .into();
        let mut data = Vec::with_capacity(128);
        for amount in amounts {
            data.extend_from_slice(&word(amount));
        }
        crate::collector::mev_share::LogHint {
            address: pool,
            topics: vec![topic0, [0u8; 32], [0u8; 32]],
            data: Some(Bytes::from(data)),
        }
    }

    fn v2_reserves(pool: &Pool) -> (u128, u128) {
        let PoolVariant::UniswapV2(v2) = &pool.variant else {
            panic!("expected V2 pool");
        };
        (v2.reserve0, v2.reserve1)
    }

    #[test]
    fn v2_swap_only_hint_updates_overlay_without_mutating_canonical_pool() {
        let state = Arc::new(crate::state::State::new());
        let canonical = test_pool();
        let pool_id = canonical.get_id();
        state.update_pool(canonical.clone());
        let solver = IntentSolver::new(state.clone());

        let overlay = solver.process_logs(&[v2_swap_log(
            canonical.address,
            [10, 0, 0, 20],
        )]);

        assert_eq!(overlay.len(), 1);
        assert_eq!(overlay[0].0, pool_id);
        assert_eq!(v2_reserves(&overlay[0].1), (110, 180));
        assert_eq!(v2_reserves(&state.get_pool_by_id(&pool_id).unwrap()), (100, 200));
    }

    #[test]
    fn sequential_v2_swap_only_hints_apply_in_log_order() {
        let state = Arc::new(crate::state::State::new());
        let canonical = test_pool();
        let pool_id = canonical.get_id();
        state.update_pool(canonical.clone());
        let solver = IntentSolver::new(state.clone());

        let overlay = solver.process_logs(&[
            v2_swap_log(canonical.address, [10, 0, 0, 20]),
            v2_swap_log(canonical.address, [0, 5, 5, 0]),
        ]);

        assert_eq!(overlay.len(), 1);
        assert_eq!(overlay[0].0, pool_id);
        assert_eq!(v2_reserves(&overlay[0].1), (105, 185));
    }

    #[test]
    fn sync_then_swap_with_matching_delta_is_not_applied_twice() {
        let state = Arc::new(crate::state::State::new());
        let canonical = test_pool();
        let pool_id = canonical.get_id();
        state.update_pool(canonical.clone());
        let solver = IntentSolver::new(state.clone());
        let sync_topic: [u8; 32] =
            alloy::primitives::keccak256("Sync(uint112,uint112)").into();
        let mut sync_data = Vec::with_capacity(64);
        sync_data.extend_from_slice(&word(110));
        sync_data.extend_from_slice(&word(180));
        let sync = crate::collector::mev_share::LogHint {
            address: canonical.address,
            topics: vec![sync_topic],
            data: Some(Bytes::from(sync_data)),
        };
        assert_eq!(
            v2_reserves(&solver.process_logs(&[sync.clone()])[0].1),
            (110, 180)
        );

        let overlay = solver.process_logs(&[
            sync,
            v2_swap_log(canonical.address, [10, 0, 0, 20]),
        ]);

        assert_eq!(overlay.len(), 1);
        assert_eq!(overlay[0].0, pool_id);
        assert_eq!(v2_reserves(&overlay[0].1), (110, 180));
        assert_eq!(v2_reserves(&state.get_pool_by_id(&pool_id).unwrap()), (100, 200));
    }

    #[test]
    fn later_swap_after_sync_applies_to_sync_post_state_when_delta_differs() {
        let state = Arc::new(crate::state::State::new());
        let canonical = test_pool();
        let pool_id = canonical.get_id();
        state.update_pool(canonical.clone());
        let solver = IntentSolver::new(state.clone());
        let sync_topic: [u8; 32] =
            alloy::primitives::keccak256("Sync(uint112,uint112)").into();
        let mut sync_data = Vec::with_capacity(64);
        sync_data.extend_from_slice(&word(110));
        sync_data.extend_from_slice(&word(180));
        let sync = crate::collector::mev_share::LogHint {
            address: canonical.address,
            topics: vec![sync_topic],
            data: Some(Bytes::from(sync_data)),
        };

        // The V2 Swap does not reconstruct the preceding Sync state from the
        // pre-Sync reserves, so treat it as a later transaction's delta.
        let hint = crate::collector::mev_share::MevShareHint {
            hash: None,
            hints: vec![
                crate::collector::mev_share::Hint::Logs { logs: vec![sync] },
                crate::collector::mev_share::Hint::Logs {
                    logs: vec![v2_swap_log(canonical.address, [5, 0, 0, 8])],
                },
            ],
            source_txs: Vec::new(),
            valid_from: 0,
            valid_until: 0,
            id: "multi-transaction-hint".to_string(),
            observed_at: Instant::now(),
        };
        let overlay = solver.solve_hint(&hint);

        assert_eq!(overlay.len(), 1);
        assert_eq!(overlay[0].0, pool_id);
        assert_eq!(v2_reserves(&overlay[0].1), (115, 172));
        assert_eq!(v2_reserves(&state.get_pool_by_id(&pool_id).unwrap()), (100, 200));
    }

    #[test]
    fn malformed_v2_swap_hint_fails_closed() {
        let state = Arc::new(crate::state::State::new());
        let canonical = test_pool();
        let pool_id = canonical.get_id();
        state.update_pool(canonical.clone());
        let solver = IntentSolver::new(state.clone());
        let mut malformed = v2_swap_log(canonical.address, [10, 0, 0, 20]);
        malformed.data = Some(Bytes::from(vec![0u8; 96]));

        assert!(solver.process_logs(&[malformed]).is_empty());
        assert_eq!(v2_reserves(&state.get_pool_by_id(&pool_id).unwrap()), (100, 200));
    }
}
