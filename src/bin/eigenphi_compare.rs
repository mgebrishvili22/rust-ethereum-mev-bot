//! EigenPhi competitor comparison harness.
//!
//! Pulls recent on-chain MEV transactions (what competitors actually landed) and
//! summarises them so we can answer two questions:
//!   1. What protocols / DEXes are competitors exploiting that our bot may ignore?
//!   2. How fresh are these opportunities (informs our Tbilisi→Frankfurt latency gap)?
//!
//! It is deliberately schema-tolerant: EigenPhi's response shape changes between
//! endpoints, so we walk the JSON defensively and pull common field names.
//!
//! Usage:
//!   # Live (needs an API key):
//!   set EIGENPHI_API_KEY=...   (and optionally EIGENPHI_API_URL=full endpoint)
//!   cargo run --release --bin eigenphi_compare
//!
//!   # Offline (paste a sample API response into a file and point at it):
//!   set EIGENPHI_SAMPLE_FILE=eigenphi_sample.json
//!   cargo run --release --bin eigenphi_compare
//!
//! Env:
//!   EIGENPHI_API_KEY      API key (sent as X-API-KEY and Bearer).
//!   EIGENPHI_API_URL      Override full endpoint. Default targets the public
//!                         summary endpoint; adjust to your subscription tier.
//!   EIGENPHI_SAMPLE_FILE  Read JSON from this file instead of the network.
//!   EIGENPHI_LIMIT        Max txs to request (default 50).

use std::collections::BTreeMap;
use std::env;

use anyhow::{anyhow, Result};
use serde_json::Value;

/// One normalised competitor trade extracted from the raw EigenPhi payload.
#[derive(Debug, Default, Clone)]
struct CompetitorTx {
    hash: String,
    kind: String,
    revenue_usd: f64,
    cost_usd: f64,
    block: u64,
    timestamp: i64,
    protocols: Vec<String>,
}

impl CompetitorTx {
    fn profit_usd(&self) -> f64 {
        self.revenue_usd - self.cost_usd
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenv::dotenv();

    let limit: usize = env::var("EIGENPHI_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(50);

    let raw = match env::var("EIGENPHI_SAMPLE_FILE") {
        Ok(path) if !path.trim().is_empty() => {
            println!("[EIGENPHI] Reading sample payload from file: {}", path);
            std::fs::read_to_string(&path)
                .map_err(|e| anyhow!("failed to read EIGENPHI_SAMPLE_FILE {}: {}", path, e))?
        }
        _ => fetch_live(limit).await?,
    };

    let json: Value = serde_json::from_str(&raw)
        .map_err(|e| anyhow!("response was not valid JSON: {} (first 200 chars: {})", e, &raw.chars().take(200).collect::<String>()))?;

    let txs = extract_txs(&json);
    if txs.is_empty() {
        println!("[EIGENPHI] No transactions parsed. Check the endpoint/schema or paste a sample into EIGENPHI_SAMPLE_FILE.");
        println!("[EIGENPHI] Top-level JSON keys seen: {:?}", top_keys(&json));
        return Ok(());
    }

    report(&txs);
    Ok(())
}

/// Fetch from the live API. Sends the key as both common header styles.
async fn fetch_live(limit: usize) -> Result<String> {
    let key = env::var("EIGENPHI_API_KEY")
        .map_err(|_| anyhow!("EIGENPHI_API_KEY not set and no EIGENPHI_SAMPLE_FILE provided"))?;
    if key.trim().is_empty() {
        return Err(anyhow!("EIGENPHI_API_KEY is empty"));
    }

    // Default endpoint; override with EIGENPHI_API_URL for your subscription tier.
    let url = env::var("EIGENPHI_API_URL").unwrap_or_else(|_| {
        format!("https://api.eigenphi.io/v1/ethereum/mev/transactions?limit={}", limit)
    });

    println!("[EIGENPHI] GET {}", url);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;

    let resp = client
        .get(&url)
        .header("X-API-KEY", &key)
        .header("Authorization", format!("Bearer {}", key))
        .header("Accept", "application/json")
        .send()
        .await?;

    let status = resp.status();
    let body = resp.text().await?;
    if !status.is_success() {
        return Err(anyhow!("EigenPhi API returned HTTP {}: {}", status, &body.chars().take(300).collect::<String>()));
    }
    Ok(body)
}

/// Walk the JSON for an array of trade-like objects, wherever it lives.
fn extract_txs(json: &Value) -> Vec<CompetitorTx> {
    // Common container keys, else fall back to the first array of objects found.
    let array = json
        .get("data")
        .or_else(|| json.get("transactions"))
        .or_else(|| json.get("result"))
        .or_else(|| json.get("items"))
        .and_then(|v| v.as_array().cloned())
        .or_else(|| json.as_array().cloned())
        .or_else(|| first_object_array(json));

    let Some(array) = array else { return Vec::new() };
    array.iter().filter_map(parse_tx).collect()
}

/// Depth-first search for the first array whose elements are objects.
fn first_object_array(json: &Value) -> Option<Vec<Value>> {
    match json {
        Value::Array(a) => {
            if a.iter().any(|v| v.is_object()) {
                return Some(a.clone());
            }
            a.iter().find_map(first_object_array)
        }
        Value::Object(map) => map.values().find_map(first_object_array),
        _ => None,
    }
}

fn parse_tx(v: &Value) -> Option<CompetitorTx> {
    let mut tx = CompetitorTx::default();
    tx.hash = pick_str(v, &["txHash", "transactionHash", "hash", "tx_hash"]).unwrap_or_default();
    if tx.hash.is_empty() {
        return None;
    }
    tx.kind = pick_str(v, &["type", "mevType", "category", "label"]).unwrap_or_else(|| "unknown".into());
    tx.revenue_usd = pick_f64(v, &["revenue", "revenueUsd", "grossProfit", "income"]).unwrap_or(0.0);
    tx.cost_usd = pick_f64(v, &["cost", "costUsd", "gasCost", "expense"]).unwrap_or(0.0);
    // Some payloads give net profit directly; use it as revenue if revenue/cost absent.
    if tx.revenue_usd == 0.0 && tx.cost_usd == 0.0 {
        tx.revenue_usd = pick_f64(v, &["profit", "profitUsd", "netProfit", "net"]).unwrap_or(0.0);
    }
    tx.block = pick_f64(v, &["blockNumber", "block", "block_number"]).unwrap_or(0.0) as u64;
    tx.timestamp = pick_f64(v, &["timestamp", "blockTimestamp", "time"]).unwrap_or(0.0) as i64;
    tx.protocols = pick_protocols(v);
    Some(tx)
}

fn pick_str(v: &Value, keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn pick_f64(v: &Value, keys: &[&str]) -> Option<f64> {
    for k in keys {
        match v.get(*k) {
            Some(Value::Number(n)) => return n.as_f64(),
            Some(Value::String(s)) => {
                if let Ok(f) = s.replace(['$', ','], "").trim().parse::<f64>() {
                    return Some(f);
                }
            }
            _ => {}
        }
    }
    None
}

/// Pull protocol/DEX names from whatever shape the payload uses.
fn pick_protocols(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["protocols", "protocol", "dexes", "pools", "platforms", "venues"] {
        match v.get(key) {
            Some(Value::Array(a)) => {
                for item in a {
                    if let Some(s) = item.as_str() {
                        out.push(s.to_string());
                    } else if let Some(name) = item.get("name").and_then(|x| x.as_str()) {
                        out.push(name.to_string());
                    } else if let Some(proto) = item.get("protocol").and_then(|x| x.as_str()) {
                        out.push(proto.to_string());
                    }
                }
            }
            Some(Value::String(s)) => out.push(s.to_string()),
            _ => {}
        }
    }
    out.sort();
    out.dedup();
    out
}

fn top_keys(json: &Value) -> Vec<String> {
    match json {
        Value::Object(m) => m.keys().cloned().collect(),
        Value::Array(_) => vec!["<top-level array>".into()],
        _ => vec![],
    }
}

/// Print the comparison summary: profit distribution + protocol coverage gap.
fn report(txs: &[CompetitorTx]) {
    println!("\n========== EIGENPHI COMPETITOR SNAPSHOT ==========");
    println!("Parsed {} competitor transactions\n", txs.len());

    // Per-type aggregation.
    let mut by_kind: BTreeMap<String, (usize, f64)> = BTreeMap::new();
    let mut by_proto: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_profit = 0.0;
    let (mut min_block, mut max_block) = (u64::MAX, 0u64);

    for t in txs {
        let e = by_kind.entry(t.kind.clone()).or_default();
        e.0 += 1;
        e.1 += t.profit_usd();
        total_profit += t.profit_usd();
        for p in &t.protocols {
            *by_proto.entry(p.clone()).or_default() += 1;
        }
        if t.block > 0 {
            min_block = min_block.min(t.block);
            max_block = max_block.max(t.block);
        }
    }

    println!("--- By MEV type ---");
    for (kind, (count, profit)) in &by_kind {
        println!("  {:<14} count={:<4} total_profit=${:.2}", kind, count, profit);
    }
    println!("  TOTAL profit across sample: ${:.2}\n", total_profit);

    println!("--- Protocols/DEXes competitors touched (count) ---");
    let mut protos: Vec<_> = by_proto.iter().collect();
    protos.sort_by(|a, b| b.1.cmp(a.1));
    for (p, c) in &protos {
        println!("  {:<28} {}", p, c);
    }

    // Coverage gap: flag protocols our bot does NOT actively price.
    // Our active pricing variants: UniswapV2/V3/V4, BalancerV2, Curve, Maker PSM.
    let ours = ["uniswap", "sushi", "pancake", "balancer", "curve", "maker"];
    let gap: Vec<&String> = by_proto
        .keys()
        .filter(|p| {
            let lc = p.to_lowercase();
            !ours.iter().any(|o| lc.contains(o))
        })
        .collect();
    println!("\n--- COVERAGE GAP (competitors use, we likely do NOT price) ---");
    if gap.is_empty() {
        println!("  none — every venue maps to a variant we already support");
    } else {
        for p in gap {
            println!("  ⚠ {}", p);
        }
    }

    // V4 presence — the advantage we just wired.
    let v4_hits = by_proto.iter().filter(|(p, _)| p.to_lowercase().contains("v4")).map(|(_, c)| *c).sum::<usize>();
    println!("\n--- Uniswap V4 in competitor flow ---");
    println!("  V4-tagged trades: {} (our V4 path must be live to contest these)", v4_hits);

    // Freshness / latency context.
    if max_block > 0 {
        println!("\n--- Freshness ---");
        println!("  block range in sample: {} .. {} (span {} blocks)", min_block, max_block, max_block.saturating_sub(min_block));
        if let Some(latest) = txs.iter().map(|t| t.timestamp).filter(|t| *t > 0).max() {
            let now = chrono::Utc::now().timestamp();
            let age = now - latest;
            println!("  newest sampled tx age: {}s ago (Tbilisi→Frankfurt adds ~2s; opps younger than that are hard to contest)", age);
        }
    }
    println!("==================================================\n");
}
