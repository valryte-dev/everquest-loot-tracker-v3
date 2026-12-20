# High-throughput ingestion progress

Branch: `performance/high-throughput-ingestion`

Rollback: `pre-high-throughput-ingestion-2026-12-20` / `52d9ae6`. The checkpoint includes unreleased changes; no user database changes are part of this project.

| Milestone | Status / next gate |
|---|---|
| 0 — baseline and safety | Checkpoint and static/data-flow audit recorded; real raid sample captured. |
| 1 — instrumentation | Initial opt-in log-batch instrumentation: read, parse, apply, DoT, writer wait/hold, transaction and commit timing; fixed-size histograms, notification/queue-full counters, committed SQLite row changes and periodic summaries. Pending: writer-wide, snapshot, frontend, backlog age and failure-detail metrics. |
| 2 — benchmark | Initial baseline plus independent 5,000 lines/sec producer for 42 seconds (210,000 lines), no oracle mismatches; 2,000 lines/sec long mixed-writer run pending. Real watcher/UI integration and 24-hour endurance remain unverified. |
| 6 — transaction safety | Live offset, last-mob and attribution checkpoint/restore implemented; idle tick flush transactional; cursor-write failure injection and overlapping damage oracle pass. Pending restart, earlier failure points, disk/busy and historical overlap tests. |
| 4 — watcher | Independent pending log/export work, monotonic reconciliation, retry deadlines, and bounded wake coalescing implemented; group switch corrected. Pending real notifier/rotation and multi-file recovery stress tests. |
| 3 / 7 — bounded processing | Live cap of 128 KiB / 500 lines / 75 ms target, immediate backlog drainage and partial-record handling; historical caps of 256 KiB / 1,000 lines / 75 ms target, writer released and yielded between chunks. Pending mixed-writer fairness measurements and shared coordination for remaining service writes. |
| 5 / 8 — DB and parser | Cached prepared statements for repeated combat lookups/inserts/updates; reuse one parsed envelope in ordinary and spell parsing. Runtime services use the same Database handle and acquire the writer gate around persistence only. Pending connection lifetime/caching, query-plan profiling and further measured hot paths. |
| 10 — rendering | Live meter uses scoped per-second buckets for six chart fighters and explicit direct-spell totals for all fighters, retaining full detail on demand. Single-flight trailing refresh, bounded activity map and sliding rolling charts. Pending actual WebView CPU and UI-latency comparison. |
| 12 — diagnostics UI | Session-local System page telemetry controls, rate/latency history, actual file backlog bytes, database/WAL size and Discord summary. Backlog age, incoming rate distinct from committed rate, parser CPU and precise loss accounting remain unavailable. |
| 9 / 11 / 13 | [Source generation design](source-identity-design.md) identifies a legacy uniqueness / rollback compatibility gate. Unified coordinator remains deferred until identity/parity work proves a need. Longer stress/endurance and release delivery pending. |

## Acceptance policy

No performance target is deemed met until the appropriate rate, duration, workload, database size, and persisted-result oracle are measured. Immediate append-and-drain fixture service time is not the same as real notification-to-commit latency.

All validation uses the background launcher. Stress databases are disposable, network-dependent inputs remain out of the benchmark, and no primary database or log files are mutated.

### First baseline findings

- Full measurement output: [baseline-2026-12-20.json](baseline-2026-12-20.json). Data-flow and risk audit: [ingestion-audit.md](ingestion-audit.md).
- Measured 33.3 ms batch p95 on the short 2,000 lines/sec offered test, with no remaining bytes.
- One approximately 1.4 MB burst held the writer gate for 1.26 s, confirming the bounded-transaction work.
- Initial overlapping local direct cast + weapon proc failed the oracle (495 vs 375 per fight). Resolved in the correctness slice; the unchanged oracle now passes with `ELT_BENCH_OVERLAP=1`.

### Validation

- Frontend tests and production TypeScript build passed.
- Rust formatting, 274 library tests (three ignored), and strict Clippy passed.
- Standalone executable replacement failed because the active tracker held the executable open. The running app and existing executable were left untouched; rebuild before distributing this branch.

### Correctness checkpoint

- Confirmed local proc attribution now reuses the exact preceding generic damage event if already credited to the same encounter/caster. It reclassifies the attack kind without adding damage again, and maintains the attack-type summary maximum. Existing historical fights are not rewritten wholesale.
- Failed live cursor writes restore the original offset, last mob, pending proc, cast/glow clues and tick watermark. A regular test splits the overlapping fixture at the pending proc, injects a SQLite trigger failure just before updating the cursor, retries and verifies 375 damage, six events, one proc, loot and summary parity.
- New-character group evidence collected during the first poll survives the switch. The earlier group's membership is cleared before reading the new log.
- Validation: 275 Rust tests, 225 frontend tests, formatting, strict Clippy and production TypeScript build passed. Standalone and full release benchmark to follow later in the performance branch.

### Bounded live ingestion checkpoint

- At 21,000 lines in one append, the overlapping fixture completed in 1.773 seconds (11,844 service lines/sec) across 42 commits of up to 500 lines each. All 42 transaction durations were in the 25–50 ms histogram bucket, compared with a single 1.26-second writer hold previously. End-to-end burst drain is intentionally slower than one unbounded commit; responsiveness between commits is the benefit. This run is not a mixed-writer or real watcher test.
- The unchanged oracle passed: 375,000 damage, 6,000 damage rows, 1,000 procs and DoTs, 1,000 encounters, no duplicate offsets and zero remaining bytes. The same fixture had previously overcounted damage by 120 per fight.
- Independent pending log/export state survives a full wake channel; 30-second reconciliation no longer moves forward on ordinary polls. Unread complete batches request another poll without waiting for a notification. Partial tail records do not advance the cursor or spin. Overlong complete records beyond the read cap are discarded with a diagnostic rather than allocated without bound; real EQ message-size limits and rotation remain final validation items.
- 277 Rust tests, 225 frontend tests, formatting, strict Clippy and production TypeScript build passed after the proc-source read-model correction. Replay and detailed combat views now recognize direct proc damage by its persisted event link as well as legacy synthetic identities.

### Historical batching and overlap checkpoint

- Activity, experience, death-report and damage scanners use bounded record reading and transaction budgets. Each file drain targets the size observed at its start and yields outside the writer guard between commits (25 ms during recent live ingestion, otherwise 5 ms). Death context is persisted between chunks; pending DoT state rolls back if a historical batch fails. Explicit XP rebuild retains group state and existing progress reporting.
- The common record reader limits a single record to 1 MiB; complete longer records are skipped with diagnostics or a death-report context marker, and incomplete records never advance a cursor. The live reader stops at complete-record boundaries and avoids reading an entire 128 KiB buffer repeatedly for each 500-line chunk.
- Duplicate damage checks precede encounter selection in live and historical paths, including cross-direction observed melee duplicates. Replay kills/deaths cannot close a newer encounter whose source offset is later. Duplicate spell landings are detected before refreshing DoT applications. This mitigates known overlap cases, not all possible source-rotation/restart ambiguities.
- 279 Rust tests, formatting, strict Clippy and frontend validation passed. Added tests for oversized/partial records, historical-to-live replay of an older kill with a newer active fight, and death context crossing a historical transaction boundary. Benchmark comparison after this checkpoint is pending.

### Live meter data and rendering checkpoint

- Confirmed full meter refresh previously read the complete encounter, both raw outgoing and incoming records, weapon joins and enriched detail even though the meter only used outgoing events. The replacement reads a typed, encounter-scoped timeline aggregated by timestamp and selected fighter (maximum six) plus per-player direct spell totals. The full recorded fight report remains unchanged and on demand.
- The direct-spell totals exclude both synthetic and reclassified proc events. The production replay oracle verifies that meter buckets sum to the same 375 outgoing damage and separate a subsequent explicit 50-point direct cast from proc/DoT damage.
- Shared trailing-throttle scheduler for visible encounter data guarantees one in-flight request per mounted fight and a follow-up when changes arrive during a slow request. Detached damage status scheduling no longer restarts its timer on every message. Cumulative chart aggregation no longer sorts raw events unnecessarily, and rolling DPS uses a sliding sum with exactly the existing window and divisors.
- Full Rust, frontend, TypeScript, formatting and strict Clippy validation passed. Added coalescing and rolling-horizon parity tests. No actual WebView CPU reduction is claimed until measured in a live raid.

### Hot-path and producer checkpoint

- Combat parser and DoT inference now share a single timestamp/body envelope; ordinary parser callers remain compatible. Repeated active encounter, observed-melee classification, identity lookup, insert and summary update statements are cached on their existing connection. Cross-direction observed melee duplicate checks are not repeated inside the selected write.
- Planner upload, update check, market refresh and local dashboard reuse the coordinated Database handle. Network calls run outside the writer guard; local writes participate in coordination. Manual update/market requests run on blocking workers, and Planner result settings/import records commit atomically. Market dataset replacement remains a potentially long transaction and needs measured staging work before model changes.
- Live momentum and burst charts now consume encounter-scoped per-second aggregates instead of raw hit payloads, with a sliding DPS calculation. Proc-only changes and target corrections refresh the active page even when ordinary damage totals are unchanged.
- Independent producer mode and maximum writer/transaction duration metrics added to the release harness. Full tests (279 Rust, 228 frontend), formatting, strict Clippy and production TypeScript passed.

### Independent producer stress result

Full machine-readable output: [stress-2026-12-20.json](stress-2026-12-20.json).

The release-profile production transaction sustained 5,000 offered lines/sec for 42 seconds, processing 210,000 lines across 800 commits, with a final disposable database of 94.2 MB. Append-completion marker latency p95/p99 was 92.7/99.9 ms; longest writer hold 86.7 ms, longest transaction 82.2 ms. The oracle matched all 10,000 encounters (3,750,000 damage, 60,000 damage events, 10,000 procs and DoTs, loot, XP, CH and timer records), zero duplicate offsets and zero final backlog. This is an independent producer, not an actual filesystem watcher/UI or concurrent-reader test. Larger mixed-writer runs and true UI measurements remain outstanding.

The System diagnostics panel exposes measured committed throughput and transaction service rate separately, and samples the active log file size against the committed cursor. Session-only telemetry is disabled by default, can be enabled without restart, and emits no per-line records. The recent rate chart is capped at 30 aggregated samples.

Diagnostics checkpoint validation: 280 Rust tests (three opt-in tests ignored), 228 frontend tests, strict Clippy, formatting, production TypeScript build, and standalone Windows Tauri build passed on December 20 at 12:11 Mountain time. The standalone artifact is `target-background-xp-context/release/everquest-loot-tracker.exe`. It has not been launched against the user's database or published.
