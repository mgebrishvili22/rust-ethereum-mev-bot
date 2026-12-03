use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct AttemptRecord {
    opportunity_id: String,
    event: String,
    strategy: String,
    net_profit_usd: f64,
    gas_estimated_cost_usd: f64,
    note: Option<String>,
    error: Option<String>,
}

fn main() -> Result<()> {
    dotenv::dotenv().ok();

    let path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(default_attempts_path);

    if !path.exists() {
        println!("=== Telemetry analysis ===");
        println!("File                : {}", path.display());
        println!("Status              : telemetry file not found yet");
        println!("Next step           : run the bot once, then rerun this analyzer");
        return Ok(());
    }

    let file = File::open(&path)
        .with_context(|| format!("failed to open telemetry file: {}", path.display()))?;
    let reader = BufReader::new(file);

    let mut total = 0usize;
    let mut parse_errors = 0usize;
    let mut by_event: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_strategy: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_error: BTreeMap<String, usize> = BTreeMap::new();
    let mut latest_event_for_opp: BTreeMap<String, String> = BTreeMap::new();
    let mut total_net_usd = 0.0f64;
    let mut total_gas_usd = 0.0f64;
    let mut dispatch_count = 0usize;
    let mut exec_ok_count = 0usize;

    for line in reader.lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        total += 1;
        match serde_json::from_str::<AttemptRecord>(&line) {
            Ok(rec) => {
                *by_event.entry(rec.event.clone()).or_default() += 1;
                *by_strategy.entry(rec.strategy.clone()).or_default() += 1;
                latest_event_for_opp.insert(rec.opportunity_id, rec.event.clone());
                total_net_usd += rec.net_profit_usd;
                total_gas_usd += rec.gas_estimated_cost_usd;

                if rec.event == "dispatch" {
                    dispatch_count += 1;
                }
                if rec.event == "exec_ok" {
                    exec_ok_count += 1;
                }

                if let Some(err) = rec.error.filter(|e| !e.trim().is_empty()) {
                    *by_error.entry(shorten(&err)).or_default() += 1;
                } else if let Some(note) = rec.note.filter(|n| n.contains("stale") || n.contains("Kill switch")) {
                    *by_error.entry(shorten(&note)).or_default() += 1;
                }
            }
            Err(_) => {
                parse_errors += 1;
            }
        }
    }

    let mut terminal_states: BTreeMap<String, usize> = BTreeMap::new();
    for event in latest_event_for_opp.values() {
        *terminal_states.entry(event.clone()).or_default() += 1;
    }

    println!("=== Telemetry analysis ===");
    println!("File                : {}", path.display());
    println!("Total records       : {}", total);
    println!("JSON parse errors   : {}", parse_errors);
    println!("Unique opportunities: {}", latest_event_for_opp.len());
    println!("Avg net profit USD  : {:.4}", if total > 0 { total_net_usd / total as f64 } else { 0.0 });
    println!("Avg gas cost USD    : {:.4}", if total > 0 { total_gas_usd / total as f64 } else { 0.0 });
    println!("Dispatch -> exec_ok : {} -> {} ({:.1}%)", dispatch_count, exec_ok_count, pct(exec_ok_count, dispatch_count));

    println!("\n-- By event --");
    for (event, count) in &by_event {
        println!("{:24} {}", event, count);
    }

    println!("\n-- Final state per opportunity --");
    for (event, count) in &terminal_states {
        println!("{:24} {}", event, count);
    }

    println!("\n-- By strategy --");
    for (strategy, count) in &by_strategy {
        println!("{:24} {}", strategy, count);
    }

    println!("\n-- Top errors/notes --");
    let mut top_errors: Vec<_> = by_error.into_iter().collect();
    top_errors.sort_by(|a, b| b.1.cmp(&a.1));
    for (err, count) in top_errors.into_iter().take(10) {
        println!("{:3} {}", count, err);
    }

    Ok(())
}

fn default_attempts_path() -> PathBuf {
    let base = std::env::var("TELEMETRY_DIR").unwrap_or_else(|_| "data/telemetry".to_string());
    PathBuf::from(base).join("attempts.jsonl")
}

fn pct(part: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        part as f64 * 100.0 / total as f64
    }
}

fn shorten(input: &str) -> String {
    let s = input.trim().replace('\n', " ");
    if s.len() > 120 {
        format!("{}...", &s[..120])
    } else {
        s
    }
}