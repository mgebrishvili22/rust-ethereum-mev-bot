# Rust Ethereum MEV Bot

A Rust-based Ethereum MEV bot prototype for on-chain event processing, DEX route analysis, local EVM simulation, bundle construction, relay delivery, and execution telemetry, with Solidity execution contracts.

**Rust · Ethereum · Alloy · REVM · Tokio · Solidity · Foundry · Uniswap**

The collectors, strategies, simulation, and relay pipeline are Rust. TypeScript is used only by the optional React monitoring dashboard; it is not the bot runtime. The architecture is designed for low-latency processing, but this repository does not claim a measured speed advantage.

## Engineering skills demonstrated

- **Rust systems development** — asynchronous services, typed RPC integration, structured concurrency, state handling, and telemetry.
- **Ethereum infrastructure** — JSON-RPC, WebSocket/IPC providers, block and mempool ingestion, DEX pool data, and relay interfaces.
- **MEV strategy research** — cyclic and multi-hop route discovery, backrun/JIT modules, opportunity scoring, and candidate filtering.
- **EVM simulation** — REVM-based execution checks, gas and state evaluation, and transaction-context handling.
- **Solidity and Foundry** — execution-contract prototypes, DEX interfaces, unit and fork-test scenarios, and gas-oriented test code.
- **Performance engineering** — release-profile tuning, bounded work, latency telemetry, and explicit risk gates. Benchmarks are not presented as proof of a speed advantage.
- **Supporting tools** — a React/TypeScript monitoring dashboard and small Rust forwarding services.

## System flow

```mermaid
flowchart LR
  A[Node RPC / WebSocket / IPC] --> B[Block and mempool collectors]
  B --> C[Pool state and route graph]
  C --> D[Strategy modules]
  D --> E[REVM simulation and risk checks]
  E --> F[Bundle construction and relay delivery]
  F --> G[Inclusion and latency telemetry]
  G --> H[React monitoring dashboard]
  E -. execution interfaces .-> I[Solidity contracts and Foundry tests]
```

The modules represent an evolving research prototype; the diagram does not imply that every strategy is enabled or profitable.

## Technology

| Area | Tools |
| --- | --- |
| Runtime | Rust, Tokio, tracing |
| Ethereum connectivity | Alloy, JSON-RPC, WebSocket/IPC |
| Route search and simulation | REVM, graph-based route discovery, pool-state models |
| Smart contracts | Solidity, Foundry, Uniswap v3/v4 interfaces |
| Monitoring | React, TypeScript |

## Repository layout

- `src/` — Rust bot runtime, collectors, strategies, simulation, execution, and telemetry.
- `contracts/`, `script/`, `test/`, `tests/` — Solidity prototypes, Foundry scripts, and Rust/Solidity tests.
- `dashboard/` — optional monitoring interface; TypeScript is not used for the bot runtime.
- `forwarder/`, `frankfurt_proxy/` — Rust relay-forwarding services.
- `docs/` — technical notes on pricing, pool discovery, gas, and mempool processing.

## Getting started

Requirements: Rust stable, Foundry for Solidity workflows, and Node.js only if you want the dashboard.

```bash
git clone --recurse-submodules https://github.com/mgebrishvili22/rust-ethereum-mev-bot.git
cd rust-ethereum-mev-bot
cargo build --release
```

Provide required RPC endpoints and relay configuration through local environment variables or a secret manager. No `.env` files, API keys, wallet keys, or personal deployment details are included in this public copy.

For the dashboard:

```bash
cd dashboard
npm ci
npm run dev
```

Run the contract tests with Foundry after configuring an appropriate local or fork-test RPC endpoint.

## Scope and safety

This is an experimental engineering prototype, not an audited or production-ready trading system. Do not use funded wallets or treat strategy output as financial advice. Performance and profitability depend on runtime configuration, network conditions, hardware, and strategy correctness; no benchmark or profit claim is made here.