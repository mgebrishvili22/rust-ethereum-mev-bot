# MEV Bot Mission

## Mission

Build a competitive Ethereum L1 scanner that finds and executes repeatable opportunities through precise pool state, strong protocol coverage, sound pricing, and measured delivery. When common mempool races are dominated by better-connected searchers, prioritize opportunities whose edge comes from specialized state coverage, protocol mechanics, or slower cross-venue dislocations. Treat each such idea as a hypothesis until replay and execution evidence support it.

## Research principles

- Trace every strategy from the active runtime before treating compiled code as a working scanner.
- Prefer a small number of differentiated opportunity families with measured recall and false-positive rates over a large strategy count.
- Preserve canonical pool state, event ordering, reorg invalidation, token units, and parity between quoted routes and encoded execution.
- Measure event observation, queueing, search, sizing, simulation, and submission stages separately. A sub-100 ms target and 38,000-pool coverage are engineering targets, not performance or profit claims.
- Replay opportunities against a pinned canonical pre-state and full block context. Include actual route calldata, caller, gas and fee fields, repayment, and builder payment in the economics.
- Keep math estimates, local REVM results, node calls, relay simulation, relay acceptance, inclusion receipts, and realized net PnL as separate evidence stages.
- Claim realized profit only from an inclusion receipt reconciled against token balances, gas, flash-loan fees, builder payments, and other execution costs.

## Delivery gate

Correctness and state freshness come before strategy breadth. The current first execution gate is reproducible same-transaction, same-block REVM/node comparison with zero unexplained mismatches over a repeatable candidate set. The diagnostics-only comparison path exists in source; runtime parity has not yet been demonstrated. Submission gates remain closed until the evidence supports advancing.

See [the roadmap](MEV_BOT_ROADMAP.md) for current evidence and milestone order, and [the opportunity research skill](../.agents/skills/mev-opportunity-research/SKILL.md) for the repeatable hypothesis-to-replay workflow.
