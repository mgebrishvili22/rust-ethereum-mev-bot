//! Read-only watcher for one public MEV executor address.
//!
//! Captures included transactions, receipts, and (when the node retains the
//! required state) callTracer output. It does not submit transactions or read
//! dotenv files. Usage:
//!   cargo run --locked --offline --bin competitor_watch -- [ADDRESS] [SECONDS] [OUTPUT.jsonl] [trace|no-trace]

use alloy::primitives::Address;
use alloy::providers::{Provider, ProviderBuilder, WsConnect};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{json, Value};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::time::Duration;

const DEFAULT_TARGET: &str = "0xaf6d057f77284e4c2d84b903a8ec06db49e2c15e";

async fn rpc(client: &Client, url: &str, method: &str, params: Value) -> Result<Value> {
    let response: Value = client
        .post(url)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }))
        .send()
        .await
        .with_context(|| format!("RPC transport failed for {method}"))?
        .error_for_status()
        .with_context(|| format!("RPC HTTP error for {method}"))?
        .json()
        .await
        .with_context(|| format!("RPC response decode failed for {method}"))?;

    if let Some(error) = response.get("error") {
        bail!("RPC {method} returned {error}");
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| anyhow!("RPC {method} response had no result"))
}

fn default_output_path(target: Address) -> PathBuf {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
    PathBuf::from("logs")
        .join("competitor-watch")
        .join(format!("{target:#x}-{stamp}.jsonl"))
}

fn parse_args() -> Result<(Address, u64, PathBuf, bool)> {
    let mut args = env::args().skip(1);
    let target = args
        .next()
        .unwrap_or_else(|| DEFAULT_TARGET.to_owned())
        .parse::<Address>()
        .context("invalid target address")?;
    let duration_secs = args
        .next()
        .map(|value| value.parse::<u64>().context("invalid duration seconds"))
        .transpose()?
        .unwrap_or(300)
        .clamp(1, 3_600);
    let output = args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_output_path(target));
    let trace = match args.next().as_deref() {
        None | Some("trace") => true,
        Some("no-trace") => false,
        Some(_) => bail!("trace mode must be `trace` or `no-trace`"),
    };
    if args.next().is_some() {
        bail!("too many arguments");
    }
    Ok((target, duration_secs, output, trace))
}

#[tokio::main]
async fn main() -> Result<()> {
    let (target, duration_secs, output_path, capture_trace) = parse_args()?;
    let ws_url = env::var("NETHERMIND_WS")
        .unwrap_or_else(|_| "ws://127.0.0.1:8546".to_owned());
    let http_url = env::var("NETHERMIND_HTTP")
        .unwrap_or_else(|_| "https://your-rpc-endpoint.example".to_owned());

    let parent = output_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("could not create output directory {}", parent.display()))?;
    let output = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&output_path)
        .with_context(|| format!("could not open output file {}", output_path.display()))?;
    let mut output = BufWriter::new(output);

    let provider = ProviderBuilder::new()
        .disable_recommended_fillers()
        .connect_ws(WsConnect::new(&ws_url))
        .await
        .context("could not connect to Nethermind WebSocket")?;
    let subscription = provider
        .subscribe_blocks()
        .await
        .context("could not subscribe to new block headers")?;
    let mut heads = subscription.into_stream();
    let client = Client::builder()
        .timeout(Duration::from_secs(12))
        .build()?;
    let start_head = rpc(&client, &http_url, "eth_blockNumber", json!([]))
        .await?
        .as_str()
        .unwrap_or("unknown")
        .to_owned();

    eprintln!(
        "watching included transactions to {target:#x} for {duration_secs}s; trace={capture_trace}; output={}",
        output_path.display()
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(duration_secs);
    let target_text = format!("{target:#x}");
    let mut seen_blocks = std::collections::HashSet::new();
    let mut captured = 0usize;

    loop {
        let header = match tokio::time::timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            heads.next(),
        )
        .await
        {
            Err(_) | Ok(None) => break,
            Ok(Some(header)) => header,
        };
        let block_hash = format!("{:#x}", header.hash);
        if !seen_blocks.insert(block_hash.clone()) {
            continue;
        }

        let block = match rpc(
            &client,
            &http_url,
            "eth_getBlockByHash",
            json!([block_hash.clone(), true]),
        )
        .await
        {
            Ok(block) => block,
            Err(error) => {
                eprintln!("block {} read failed: {error:#}", header.number);
                continue;
            }
        };
        let Some(transactions) = block.get("transactions").and_then(Value::as_array) else {
            continue;
        };

        for transaction in transactions {
            let Some(to) = transaction.get("to").and_then(Value::as_str) else {
                continue;
            };
            if !to.eq_ignore_ascii_case(&target_text) {
                continue;
            }
            let Some(tx_hash) = transaction.get("hash").and_then(Value::as_str) else {
                continue;
            };

            let receipt = match rpc(
                &client,
                &http_url,
                "eth_getTransactionReceipt",
                json!([tx_hash]),
            )
            .await
            {
                Ok(receipt) => receipt,
                Err(error) => json!({"capture_error": format!("receipt: {error:#}")}),
            };

            let trace = if capture_trace {
                match rpc(
                    &client,
                    &http_url,
                    "debug_traceTransaction",
                    json!([tx_hash, {"tracer": "callTracer", "timeout": "5s"}]),
                )
                .await
                {
                    Ok(trace) => trace,
                    Err(error) => json!({"capture_error": format!("trace: {error:#}")}),
                }
            } else {
                Value::Null
            };

            let record = json!({
                "record_type": "transaction",
                "schema_version": 1,
                "observed_at_utc": chrono::Utc::now().to_rfc3339(),
                "target": &target_text,
                "block_number": header.number,
                "block_hash": &block_hash,
                "transaction": transaction,
                "receipt": receipt,
                "call_trace": trace,
                "trace_requested": capture_trace,
            });
            serde_json::to_writer(&mut output, &record)?;
            output.write_all(b"\n")?;
            output.flush()?;
            captured += 1;

            let selector = transaction
                .get("input")
                .and_then(Value::as_str)
                .filter(|input| input.len() >= 10)
                .map(|input| &input[..10])
                .unwrap_or("0x");
            eprintln!(
                "captured block={} tx={} status={} selector={} records={captured}",
                header.number,
                tx_hash,
                receipt.get("status").and_then(Value::as_str).unwrap_or("unknown"),
                selector
            );
        }
    }

    let end_head = rpc(&client, &http_url, "eth_blockNumber", json!([]))
        .await
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unavailable".to_owned());
    let summary = json!({
        "record_type": "watch_summary",
        "schema_version": 1,
        "observed_at_utc": chrono::Utc::now().to_rfc3339(),
        "target": target_text,
        "requested_duration_seconds": duration_secs,
        "start_head": start_head,
        "end_head": end_head,
        "distinct_blocks_seen": seen_blocks.len(),
        "captured_transactions": captured,
        "trace_requested": capture_trace,
    });
    serde_json::to_writer(&mut output, &summary)?;
    output.write_all(b"\n")?;
    output.flush()?;
    eprintln!(
        "watch finished: captured={captured} target={target:#x} output={}",
        output_path.display()
    );
    Ok(())
}
