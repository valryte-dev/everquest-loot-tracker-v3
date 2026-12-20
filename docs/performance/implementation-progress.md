# High-throughput ingestion progress

Branch: `performance/high-throughput-ingestion`

Rollback: `pre-high-throughput-ingestion-2026-12-20` / `52d9ae6`. The checkpoint includes unreleased changes; no user database changes are part of this project.

| Milestone | Status / next gate |
|---|---|
| 0 — baseline and safety | Checkpoint and static/data-flow audit recorded; real raid sample captured. |
| 1 — instrumentation | Initial opt-in log-batch instrumentation: read, parse, apply, DoT, writer wait/hold, transaction and commit timing; fixed-size histograms, notification/queue-full counters, committed SQLite row changes and periodic summaries. Pending: writer-wide, snapshot, frontend, backlog age and failure-detail metrics. |
| 2 — benchmark | Initial disposable release replay passed at 6,300 lines unpaced, 21,000 lines offered at 2,000/s, and a 21,000-line burst. Pending: larger database scales, more rates and fixtures, asynchronous producer with real scheduler/UI, endurance and historical overlap. |
| 6 — transaction safety | Next priority after initial baseline: failure injection and rollback-safe in-memory state. |
| 4 — watcher | Next: independent pending flags, deadline-based reconciliation, group switch correctness and retry tests. |
| 3 / 7 — bounded processing | After recovery tests: cap live and historical transactions, drain backlog, enforce writer fairness. |
| 5 / 8 — DB and parser | Profile measured hot paths; preserve event parity and maintenance coordination. |
| 10 — rendering | Bring forward after measurements; identify chart/render/snapshot costs during raids. |
| 9 / 11 / 12 / 13 | Deferred until evidence/earlier parity gates: coordinator if justified, edge cases, diagnostics UI, stress/endurance and delivery. |

## Acceptance policy

No performance target is deemed met until the appropriate rate, duration, workload, database size, and persisted-result oracle are measured. Immediate append-and-drain fixture service time is not the same as real notification-to-commit latency.

All validation uses the background launcher. Stress databases are disposable, network-dependent inputs remain out of the benchmark, and no primary database or log files are mutated.

### First baseline findings

- Full measurement output: [baseline-2026-12-20.json](baseline-2026-12-20.json). Data-flow and risk audit: [ingestion-audit.md](ingestion-audit.md).
- Measured 33.3 ms batch p95 on the short 2,000 lines/sec offered test, with no remaining bytes.
- One approximately 1.4 MB burst held the writer gate for 1.26 s, confirming the bounded-transaction work.
- Overlapping local direct cast + weapon proc fails the known-damage oracle (495 vs 375 per fight). Reproducible on demand using `ELT_BENCH_OVERLAP=1`. Do not weaken the oracle; prioritize reconciliation of explicit non-melee and proc damage before changing ingestion boundaries.

### Validation

- Frontend tests and production TypeScript build passed.
- Rust formatting, 274 library tests (three ignored), and strict Clippy passed.
- Standalone executable replacement failed because the active tracker held the executable open. The running app and existing executable were left untouched; rebuild before distributing this branch.
