# High-throughput ingestion progress

Branch: `performance/high-throughput-ingestion`

Rollback: `pre-high-throughput-ingestion-2026-12-20` / `52d9ae6`. The checkpoint includes unreleased changes; no user database changes are part of this project.

| Milestone | Status / next gate |
|---|---|
| 0 — baseline and safety | Checkpoint and static/data-flow audit recorded; real raid sample captured. |
| 1 — instrumentation | Initial opt-in log-batch instrumentation: read, parse, apply, DoT, writer wait/hold, transaction and commit timing; fixed-size histograms, notification/queue-full counters, committed SQLite row changes and periodic summaries. Pending: writer-wide, snapshot, frontend, backlog age and failure-detail metrics. |
| 2 — benchmark | Independent 5,000 lines/sec producer for 42 seconds (210,000 lines) and 2,000 lines/sec for ten minutes (1,200,003 lines) with historical and interactive writes passed persisted oracles. Schema 60 sustained rate with 53.5 ms p95. Real UI integration and 24-hour endurance remain unverified. |
| 6 — transaction safety | Live offset, last-mob and attribution checkpoint/restore implemented; idle tick flush transactional; cursor, first event, mid-batch and commit failure injection pass, as does the historical overlap oracle. Restart attribution, disk/busy and generation recovery remain open. |
| 4 — watcher | Independent pending log/export work, monotonic reconciliation, retry deadlines, and bounded wake coalescing implemented; group switch corrected. Real OS notification smoke with a full queue and export notification passed. Rotation/generation recovery remains open. |
| 3 / 7 — bounded processing | Live cap of 128 KiB / 500 lines / 75 ms target, immediate backlog drainage and partial-record handling; historical caps of 256 KiB / 1,000 lines / 75 ms target, writer released and yielded between chunks. Mixed-writer smoke and ten-minute rate/latency targets passed after migrations 59–60; one 411 ms writer-hold outlier remains. |
| 5 / 8 — DB and parser | Cached prepared statements for repeated combat lookups/inserts/updates; reuse one parsed envelope in ordinary and spell parsing. Runtime services use the same Database handle and acquire the writer gate around persistence only. Migrations 59–60 remove measured DoT proc and target-closure scans. Offline restore now gates a reusable live writer session; opt-out retains fresh connections. |
| 10 — rendering | Live meter uses scoped per-second buckets for six chart fighters and explicit direct-spell totals for all fighters, retaining full detail on demand. Single-flight trailing refresh, bounded activity map and sliding rolling charts. Pending actual WebView CPU and UI-latency comparison. |
| 12 — diagnostics UI | Session-local System page telemetry controls, rate/latency history, actual file backlog bytes, database/WAL size and Discord summary. Backlog age, incoming rate distinct from committed rate, parser CPU and precise loss accounting remain unavailable. |
| 9 / 11 / 13 | [Source generation design](source-identity-design.md) identifies a legacy uniqueness / rollback compatibility gate. Unified coordinator and offline restore implemented; single-parse advancement remains opt-in pending full replay parity. Large-history raid and mixed fixtures pass. Canonical activation, endurance, real UI telemetry and release delivery remain gated. |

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

The competing-writer smoke test processed 31,500 live lines offered at 5,000/sec, a separate 100,000-record production history scan and 34 interactive-style writes in 6.25 seconds. All 1,500 live encounter oracles passed, no duplicate offsets or outstanding bytes. Append marker latency p95/p99: 84.3/102.7 ms; interactive writer wait p95: 42.1 ms; longest writer hold: 49.9 ms. The three measured SQLite query plans use the existing live encounter, spell attribution and active DoT indexes (no full table scans in those plans). This establishes short mixed-writer behavior, not endurance.

The System diagnostics panel exposes measured committed throughput and transaction service rate separately, and samples the active log file size against the committed cursor. Session-only telemetry is disabled by default, can be enabled without restart, and emits no per-line records. The recent rate chart is capped at 30 aggregated samples.

Diagnostics checkpoint validation: 280 Rust tests (three opt-in tests ignored), 228 frontend tests, strict Clippy, formatting, production TypeScript build, and standalone Windows Tauri build passed on December 20 at 12:11 Mountain time. The standalone artifact is `target-background-xp-context/release/everquest-loot-tracker.exe`. It has not been launched against the user's database or published.

### Ten-minute stress: large-database bottleneck

The schema-58 release-profile fixture offered 1,200,003 live lines at 2,000/sec for ten minutes while a production history reader scanned 100,000 records and interactive-style writes competed with live ingestion. Every persisted oracle passed, including 21,428,625 damage, 57,143 encounters, 342,858 outgoing events, and zero duplicates or final backlog. However, elapsed time was 691.86 seconds (1,734.5 lines/sec), append-marker p95/p99 reached 68.5/87.1 seconds, and the largest writer hold was 222.5 ms. The final database was 572.1 MB. This **failed** the latency and sustained-rate acceptance targets despite correct results.

The DoT stage accounted for approximately 298 seconds. Inspection identified a missing lookup index: every inferred tick evaluates whether its DoT application belongs to a proc, scanning the growing `proc_occurrences` table when no match exists. Migration 59 adds a partial index on `proc_occurrences(dot_application_id)` for non-null application IDs. A populated-schema upgrade test verifies the old scan changes to an indexed lookup, preserves the existing occurrence and supports repeated migration. This is an additive index only; no source identity or existing combat data is rewritten.

The identical ten-minute benchmark must be rerun before claiming the index solves the sustained throughput issue. The raw schema-58 result and sampled process memory are retained in the stress JSON.

Schema-59 validation: 282 Rust tests passed (five ignored opt-in tests), 228 frontend tests, strict Clippy, formatting, production TypeScript and the standalone Windows build passed. Latest executable built at 12:34:47 Mountain time. Migration checkpoint: `b3519bb`.

The failure-injection suite now covers failures before the first event, during ingestion, at cursor persistence and at SQLite commit (deferred constraint). It verifies the failed transaction's original cursor, attribution-related state and data counts, then drains all remaining bounded batches and checks exact final damage/proc/loot totals. Slow scheduling can split the fixture across commits; the test no longer assumes the entire log fits in one transaction.

### Schema-59 repeat and second bottleneck

The identical 1,200,003-line fixture retained exact persisted results and reduced append latency p95 from 68,545 ms to 7,533 ms; p99 from 87,122 ms to 13,000 ms; largest writer hold from 222.5 ms to 134.6 ms; and wall throughput from 1,734.5 to 1,953.8 lines/sec. It still required approximately 14 seconds to drain after the ten-minute producer ended, so the sustained latency gate remains open. The indexed proc lookup is confirmed in the benchmark query plan. DoT processing remained the dominant stage (228.4 seconds vs 298 seconds previously).

A second query-plan inspection found the target-death closure `UPDATE dot_applications ... WHERE source_file=? AND target_name=? AND status='active' AND source_offset<=?` selected the full historical source-offset uniqueness index instead of the status index. The cost therefore grows with earlier history. Migration 60 adds the partial active-target index `(source_file, target_name COLLATE NOCASE, source_offset) WHERE status='active'`; the plan now selects the bounded active range. A populated upgrade test verifies the query closes only the intended active application and preserves both older and newer applications and different targets. Repeat stress measurement is required.

### Schema-60 ten-minute rate and latency acceptance

Three same-workload release-profile runs; each independent producer offered 1,200,003 lines over ten minutes at 2,000 lines/sec with 210 lines per append, an overlapping local-cast/proc fixture, a 100,000-record production historical scan and small competing interactive writes. All three matched the persisted oracle. Database grew from bundled reference data to approximately 572–585 MB; numbers include SQLite commit and scheduler costs under instrumentation, not UI or real watcher latency.

| Metric | Schema 58 | Schema 59 | Schema 60 |
|---|---:|---:|---:|
| Wall throughput (lines/sec) | 1,734.5 | 1,953.8 | 2,000.0 |
| Append marker p95 | 68,545 ms | 7,533 ms | 53.5 ms |
| Append marker p99 | 87,122 ms | 13,000 ms | 60.5 ms |
| DoT processing total | ~298 s | 228.4 s | 27.6 s |
| Writer hold maximum | 222.5 ms | 134.6 ms | 411.3 ms |
| Final backlog / duplicate damage offsets | 0 / 0 | 0 / 0 | 0 / 0 |

Schema 60 had a peak sampled backlog of 56,760 bytes, 3,299 interactive writes (p95 wait 45.2 ms), 5,713 live commits, and zero failed transactions. One rare transaction lasted 409 ms, so a strict maximum hold guarantee is **not** established; 5,709 of 5,713 transactions were at or below the 50 ms histogram boundary. Write volume and exact counts match (57,143 encounters, 342,858 outgoing damage rows, 21,428,625 damage, 57,143 procs, DoTs, XP, CH, and loot events). Both new query plans were confirmed in the release run. By the matched 500–530 second samples, process CPU use fell from roughly 311–336 CPU-seconds to 148 seconds near 514 seconds; sampled memory is recorded, not a continuous peak measurement.

The offered-rate and append-marker p95/p99 targets for this ten-minute fixture are met; this is **not** a general 24-hour endurance result or full desktop raid benchmark. The schema-60 standalone Windows build passed at 12:52:35 Mountain time with 283 Rust tests (five opt-in tests ignored), 228 frontend tests, formatting, strict Clippy and production TypeScript. Migration checkpoint: `8b4d43b`. Raw measurements are in [stress results](stress-2026-12-20.json).

### Notification smoke and remaining architecture gate

Real Windows filesystem notification smoke: 21,000 lines at 2,000/sec, 75 notifications, one full test wake queue, independent export notification observed, 55 committed live batches, p95/p99 append-marker 214.8/221.7 ms, maximum hold 49.0 ms. The 150 ms coalescing harness deliberately models watcher timing and the production transaction; it is not a full runtime/UI integration test. All 1,000 encounter and feature oracles passed with zero final backlog and duplicates.

Extreme burst: 600,012 lines offered at 20,000/sec for 30 seconds, plus the historical scan and 308 interactive writes. Ingestion finished at approximately 58.4 seconds wall time (10,280 lines/sec), draining roughly 28 seconds after the producer. Peak sampled backlog was 19.43 MB and final backlog zero. All exact persisted oracles matched 28,572 encounters with 10,714,500 damage, 171,432 outgoing rows, and zero duplicates. Longest writer hold was 62.6 ms, interactive p95 wait 46.3 ms. Append-marker p95/p99 were 27.0/28.3 seconds during overload. This demonstrates bounded writes and loss-free burst recovery; it does **not** establish 20,000 lines/sec sustained real-time ingestion. The ten-minute 5,000/sec extreme stress case and 24-hour endurance remain open.

Both opt-in source-boundary regressions were executed individually: same-path/same-size replacement observed 50 of 125 expected total damage, and restart between proc landing and melee observed zero of one expected proc. See [source generation design](source-identity-design.md). These pre-existing identity limitations require a migration/rollback policy decision before changing legacy unique indexes or the meaning of stored source paths. The next proposed implementation is shadow-first generation tracking and boundary-state recovery, with no production cutover before parity and explicit approval. Remaining verification includes true desktop/UI CPU and responsiveness with a representative raid, a 24-hour endurance run, and cross-platform CI. No changes to the primary database or running app were performed.

### Schema-61 live source-generation shadow

Approved condition: no performance regression. Checkpoint `pre-log-source-identity-2026-12-20` / `0ab206d`. The first additive shadow stage identifies a generation from the already-open OS file handle plus bounded beginning/end fingerprints, stores its aliases and a generation-scoped live cursor, and detects disagreement with legacy path/offset progress. The ordinary path still uses legacy event identities. `ELT_LOG_SOURCE_SHADOW=1` opts into the experiment; it is disabled by default. No per-line extra database write or full-log read is performed.

The verified boundary now persists the small versioned spell attribution state and last mob; the state is restored only for matching generation/offset. State and both cursors commit together. New tests cover append, rename, same-size replacement detection (not new-generation event insertion), truncate/regrow, restart during pending proc, injected cursor rollback and fingerprint equivalence across prefix/tail boundaries. The previous default-legacy failure oracles stay ignored pending actual generation cutover. Existing histories, raw paths and indexes are unchanged. Ordinary tests: 286 Rust, 228 frontend; strict Clippy, formatting, TypeScript production build and standalone Windows build all passed (14:52:35 Mountain time).

The initial shadow paired benchmarks sustained 5,000/sec but p95 ranged 44.4–52.6 ms versus 38.8–40.1 ms control. Rather than assume this overhead was acceptable, commit hashing was changed to reuse actual buffered processed bytes, avoiding a second set of file reads for ordinary batches. The final same-binary pair, each 210,000 lines, 100,000 history messages and 246 competing interactive writes:

| Metric | Shadow disabled | Shadow enabled (buffered) |
|---|---:|---:|
| Wall throughput (lines/sec) | 5,001.64 | 5,001.61 |
| Service throughput (lines/sec) | 7,543.9 | 7,575.8 |
| Append-to-commit p95 | 45.6 ms | 40.4 ms |
| Append-to-commit p99 | 67.2 ms | 66.3 ms |
| Interactive writer wait p95 | 24.8 ms | 23.5 ms |
| Total writer hold | 18.29 s | 18.25 s |
| Largest writer hold | 47.4 ms | 55.9 ms |
| Logical database bytes | 126,590,976 | 126,844,928 |

Both runs had 3,750,000 damage, 60,000 outgoing damage rows, 10,000 encounters/procs/DoTs/XP/CH/loot events, zero duplicates and zero remaining bytes. The enabled registry contained one generation, zero disagreements, and the exact committed legacy cursor (14,190,000 bytes). The shadow-on real OS notification smoke also passed, 21,000 lines, 76 notifications, export observed, 197.2/207.6 ms p95/p99 including coalescing and zero final backlog. Raw initial and optimized comparisons: [source identity benchmark](source-identity-benchmark-2026-12-20.json). These runs establish no measurable sustained throughput degradation for the initial shadow stage, not an absolute zero-overhead guarantee for full rotation or a future cutover. The remaining legacy event-key collision, historical generation cursors, evidence resolver, copied-database rollback and full desktop/endurance verification are still gates. No activation or public release made.

### Schema-62 historical scanner shadows

All four historical consumers now track independent generation-scoped offsets beside the live cursor. The same physical generation is validated against the highest live or historical fingerprint, with no additional live row update. A directory safety check in opt-in mode detects same-size replacements even when all legacy scanner offsets equal the file size. Historical commits hash bounded samples of the complete buffered records, avoid per-line SQL, and roll back the scanner cursor and fingerprint with the legacy cursor. Explicit XP and damage rebuilds rewind only their corresponding derived shadow cursors. Old-build-adopted rows use conservative unverified bootstrap rules; no event identities are replaced.

Tests exercise historical-first/live-first processing in both orders, exact damage/proc/loot/XP/CH parity, same-size replacement detection (all four new scanner offsets remain zero), alias recognition and explicit rewind, and scanner transaction failure/retry preserving the prior fingerprint. Full validation: 289 Rust tests, 228 frontend tests, formatting, strict Clippy, TypeScript and standalone Windows build passed at 15:13:33 Mountain time. Rollback: `pre-log-scanner-shadow-2026-12-20` (`aa63a02`).

Same-binary mixed-writer release benchmark (210,000 live lines at 5,000/sec; 100,000 history records):

| Metric | Shadow off | Live and history shadow on |
|---|---:|---:|
| Wall throughput (lines/sec) | 5,001.75 | 5,001.55 |
| Append p95 | 50.1 ms | 47.4 ms |
| Append p99 | 75.2 ms | 76.7 ms |
| Service throughput (lines/sec) | 7,542.2 | 7,520.4 |
| Interactive writer wait p95 | 21.9 ms | 25.4 ms |
| Max writer hold | 49.0 ms | 52.0 ms |

Both runs matched the persisted oracle and drained all bytes. Enabled mode had two physical generations, one historical scanner cursor at exactly 5,700,000 bytes and a live cursor at 14,190,000 bytes, zero disagreements and zero duplicate damage offsets. No meaningful sustained throughput penalty in this test; small latency variation is measured rather than assumed zero. Raw results: [scanner shadow benchmark](scanner-shadow-benchmark-2026-12-20.json). The mode remains opt-in; actual event identities, protected/purged ranges, and legacy read paths have not been switched.

### Verified source evidence

Proc-evidence and replay capture now resolve the stored pathname with bounded registry alias metadata, validate the physical handle and its generation fingerprint, and verify the requested raw line or timestamp-and-target anchor at the original offset. Matching multiple generations, missing archives, or unverified source windows fall back to retained events. For unchanged legacy sources without registry entries, evidence anchors are verified at the original path. Capture reads complete records using the shared bounded record reader. This on-demand path does not participate in live ingestion, alter event keys, or change the existing saved replay format. Tests cover correct source capture through observed rename and original-path reuse, refusal of a missing archive's unrelated replacement, and identical anchors across two generations. Full validation passed: 291 Rust tests, 228 frontend tests, formatting, strict Clippy, production TypeScript and standalone Windows build at 15:24:59 Mountain time.

### Schema-63 proposed event keys and cutover gate

The additive immutable key registry distinguishes same-generation rename from a genuinely different generation reusing a pathname. Legacy-offset agreement alone no longer advances the shadow; the proposed key must also match what the legacy writer uses. Mismatches are counted without mutating existing event rows. The evidence reader recognizes the proposed opaque namespace without opening it as a physical path. A prospective disposable test applied the existing production event writers under a distinct proposed key after an old generation at the same path: 750 damage, 12 outgoing events, two encounters/procs/DoTs/loot/XP/CH records, one protected old encounter, no old purge/protection range applied to the new generation, and verified proc evidence for the new key. The test does not switch the production watcher. Loot's persisted-mob lookup now uses the storage source passed to the event writer (the legacy physical path today), preserving physical path separately for transient context.

SQLite online backup verification created a copy of a populated schema-62 fixture, migrated only the copy twice, allocated separate opaque proposals for ambiguous aliases and retained a unique existing path proposal, and validated original and copy with `integrity_check` and `foreign_key_check`. The original schema, combat record and cursor are unchanged. This is a copied-fixture migration/rollback-storage test, not a full old/new executable test on the user's database. Final validation: 293 Rust (five opt-in ignored), 228 frontend, strict Clippy, formatting, production TypeScript; standalone production build passed at 15:32:50 Mountain time (the extra copied-fixture test was added afterward; it does not affect application code).

Final same-binary pair (210,000 live lines at 5,000/sec plus 100,000 history records):

| Metric | Shadow off | All shadows on |
|---|---:|---:|
| Wall throughput (lines/sec) | 5,001.78 | 5,001.62 |
| Service throughput (lines/sec) | 7,720.8 | 7,608.0 |
| Append p95 | 40.0 ms | 44.7 ms |
| Append p99 | 66.7 ms | 77.9 ms |
| Max writer hold | 49.3 ms | 52.6 ms |

Both matched every event oracle. The two generation records, one scanner cursor and exact live offset reconciled with zero key, cursor or duplicate-damage disagreements. The 600,012-line extreme burst offered at 20,000/sec with all shadows enabled drained in approximately 58.3 seconds wall time, 10,289 lines/sec over ingest plus drain, with 65.5 ms maximum writer hold, 19.36 MB peak sampled backlog, zero final backlog, zero duplicates and all exact oracles. This is comparable to the previous schema-60 burst (10,280 lines/sec and 62.6 ms maximum hold) and shows no meaningful sustained throughput regression, not mathematically zero cost or sustained 20,000/sec. [Raw measurements](event-key-shadow-benchmark-2026-12-20.json).

The next gate is the explicit compatibility/rollback policy in [source identity design](source-identity-design.md#cutover-and-rollback-decision-required). The schema and path resolver are additive, but pre-compatibility executables do not understand future opaque event keys or generation cursors. Do not activate the production writer until a compatible rollback build, live/historical generation-reader parity and copied-database activation/recovery are verified. The 5,000/sec ten-minute test, 24-hour endurance, cross-platform CI and real desktop UI responsiveness remain open. No production database mutation, new-key ingestion, remote push or public release was performed.

### Canonical live writer (fixture-only)

The user approved the compatibility/rollback policy. Checkpoint `pre-generation-writer-compatibility-2026-12-20` (`88b2f00`). The bounded live transaction now exercises immutable event keys and generation-scoped resume directly in tests, including an EOF replan on same-size replacement, protected/purged range isolation, same-generation alias deduplication and restart during pending proc in the new namespace. The fixture persisted both complete fights (750 damage, 12 outgoing events, two procs, DoTs, loot, XP and CH calls) with zero cursor/key disagreements. Production selection remains disabled at compile time until the historical consumers and rebuild policies support the same namespace. Full validation: 294 Rust, 228 frontend, formatting, strict Clippy, production TypeScript and standalone build at 17:30 Mountain time.

Matched 210,000-line live / 100,000-line history mixed-writer benchmark:

| Metric | Legacy control | Canonical live writer + historical shadow |
|---|---:|---:|
| Wall throughput (lines/sec) | 5,001.08 | 5,001.37 |
| Service throughput (lines/sec) | 7,282.90 | 7,189.20 |
| Append p95 | 53.8 ms | 55.6 ms |
| Append p99 | 81.1 ms | 75.3 ms |
| Interactive writer wait p95 | 25.2 ms | 22.3 ms |
| Max writer hold | 53.5 ms | 69.1 ms |

All exact persisted oracles passed in both modes with zero final backlog or duplicate events. The enabled live generation cursor was 14,190,000 bytes and the shadow history cursor 5,700,000 bytes with no disagreements. No sustained throughput regression at the tested offered rate; service throughput was 1.3% lower and the longest writer hold increased within the 75 ms target. [Raw paired measurements](live-generation-writer-benchmark-2026-12-20.json). This is not a claim of zero overhead, full historical writer readiness, or approval to activate against the primary database.

### Canonical historical scanner and replay boundary checkpoint (schema 64)

Checkpoint `pre-canonical-history-reader-2026-12-20` / `0b89d3c`. The test-only generation writer now routes all four historical cursors and XP group rebuilds to the correct immutable namespace, detects same-size replacements in directory reconciliation, and skips already-processed aliases during group rebuilds. Historical damage state is independent of the live cursor and persists transactionally across restart. The expanded overlap oracle initially uncovered duplicate encounters and damage overcounts when the historical scanner had already closed the fight; the shared encounter allocation now uses a bounded indexed range lookup, and incoming/outgoing updates retain monotonic last damage time and source offset. The regression test verifies two 375-damage fights and exact loot, XP, CH, death and group context counts in both processing orders, including a duplicate hard-link alias. A separate test injects a historical scanner cursor persistence failure during pending-proc recovery and proves retry parity. Full validation: 296 Rust, 228 frontend, formatting, strict Clippy, production TypeScript and standalone build passed at 17:51 Mountain time. A focused Rust mode was added to the existing hidden validation launcher.

Two same-binary pairs (opposite order) measured canonical live **and** historical writers versus legacy, at 5,000 offered lines/sec, 210,000 live lines and 100,000 competing historical rows per run:

| Metric | Legacy 1 | Canonical 1 | Canonical 2 | Legacy 2 |
|---|---:|---:|---:|---:|
| Wall lines/sec | 5,001.49 | 4,998.55 | 4,997.61 | 5,001.37 |
| Service lines/sec | 7,359.74 | 7,159.46 | 7,147.75 | 7,314.37 |
| Append p95 | 42.2 ms | 57.2 ms | 61.3 ms | 46.5 ms |
| Append p99 | 67.3 ms | 82.5 ms | 83.0 ms | 71.8 ms |
| Max writer hold | 53.8 ms | 51.5 ms | 62.2 ms | 48.4 ms |

All four runs matched every persisted oracle, zero losses/duplicates/final backlog, and the canonical generation/scan offsets agreed. The legacy control is comparable to or better than the previous schema-63 control. Although offered throughput is sustained, the repeatable canonical latency increase and roughly 2.6% service throughput loss are a real performance gate; do not activate. [Raw results](canonical-scanner-benchmark-2026-12-20.json). The legacy mode and previous rollback checkpoint remain available. Next optimization: remove the redundant physical live cursor update in canonical mode, since the generation cursor is already transactional and the diagnostic active offset is separate. Persistent activation/restore coordination and endurance remain open.

### Single authoritative live cursor optimization

The canonical fixture mode now persists only `log_sources.live_offset` and the associated boundary; the compatibility reader explicitly resolves the generation at startup. The physical `live_log_cursors` table is unchanged in legacy mode and retained as a bootstrap hint, not updated in canonical mode. Progress still comes from the committed `active_log_offset`/physical path settings. Identical settings are no longer rewritten. An injected failure of the remaining canonical cursor verifies that its event rows and pending proc state roll back together. The regression fixture now uses an actual SQLite online backup taken while the opaque-key fight is incomplete, reopens the copy, completes the exact fight, and verifies that the original remains at the earlier checkpoint. The mode remains fixture-only; this does not test changing the mode of a running installation.

| Metric | Legacy control | Single-cursor canonical |
|---|---:|---:|
| Wall lines/sec | 5,001.31 | 5,001.52 |
| Service lines/sec | 7,259.36 | 7,186.94 |
| Append p95 | 46.4 ms | 51.3 ms |
| Append p99 | 67.5 ms | 78.4 ms |
| Interactive writer wait p95 | 26.4 ms | 27.0 ms |
| Max writer hold | 50.2 ms | 59.4 ms |

The same fixture matched every persisted event count, zero loss or duplicate offsets, no physical live cursor writes in canonical mode, exact generation progress and diagnostic offset. Compared with the previous canonical pair, this reduces p95 from 57–61 ms to 51.3 ms and service overhead versus the same-binary control from roughly 2.6% to 1.0%. A small measured p95/p99 penalty remains; a single improved pair is not proof of equivalent tail latency. [Raw results](single-generation-cursor-benchmark-2026-12-20.json). The production switch stays closed under the user's performance condition. Next steps: persistent database-scoped compatibility mode and coordinated restore, preflight of existing generation ownership, longer repeated mixed-load runs and a representative actual raid/UI test before activation. No remote push, public release, retention changes or primary database writes authorized or performed.

Final full validation including the copied-database recovery test: 296 Rust tests (five opt-in ignored), 228 frontend tests, strict Clippy, formatting, production TypeScript and standalone Windows build all passed at 18:07:22 Mountain time. Both copied and original fixture databases passed `integrity_check` and `foreign_key_check`. Local verified checkpoint: `canonical-generation-cursor-verified-2026-12-20`. The executable retains legacy production ingestion; it is not the final activation-ready compatibility build.

## Raid-sized damage charts and live read-model gate

The user's follow-up requires responsive damage charts as well as parser throughput during bursts. Checkpoint `pre-raid-chart-read-optimization-2026-12-20` / `a0ea971`. The requirement is now permanent in `docs/architecture-rules.md`: run chart/status reads concurrently with a raid-sized production-parser burst, keep exact damage/source calculations, and measure real desktop responsiveness before approving the full performance plan.

- The live six-fighter meter seeks the existing `(encounter_id, attacker_name, happened_at)` index for selected names (including the old NULL-attacker fallback). It returns at most 90 sampled cumulative points with exact endpoints and 150 seconds of unsampled rolling-window input (at most 900 fighter/second rows); individual event history and all participant rows remain available. The group/personal momentum reader aggregates directly to per-second group and observer damage instead of shipping per-fighter buckets. Recent 12-second DPS seeks the encounter/time index and retains the date-conversion predicate for old timestamps.
- Schema 65 adds a narrowly filtered, covering direct-spell candidate index. Only explicit-looking spell records produce index entries; ordinary melee, inferred DoT ticks and synthetic procs do not. The exact proc-occurrence link still excludes reclassified direct damage. No event table, attribution logic, retention policy or chart calculation is replaced.
- The global combat snapshot runs on a blocking worker, uses a shared coalesced cache across windows, and reads a consistent committed transaction. It scans distinct weapon loadouts once and incoming aggregate rows once rather than repeating the same reads. A time-dependent 12s DPS cache expires while the displayed active value can decay, including when no new revision arrives.
- Frontend: the sampled cumulative chart is memoized separately from clock-driven rolling DPS; raid bar fill transitions are disabled at 40 or more fighters while all rows, colors, DPS, damage, source counts and tooltips remain visible. Ultra-compact rows also use browser content visibility. Stable archive rows/callbacks and unchanged CH arrays avoid unnecessary table/chain renders. Old completed history imports no longer create live fight cards simply because they appeared in a fresh page snapshot.
- The opt-in System ingestion telemetry also captures visible combat WebView frame-gap histograms, max gaps and supported long-task observations for the Damage page, full meter and current-fight popout. It has no per-frame React state, keeps fixed-size aggregate metrics, pauses on invisible documents and writes only occasional session diagnostic summaries. The Copy summary action includes the latest samples for real raid follow-up. Backend fixtures cannot prove GPU, actual desktop frame cadence or user-interaction responsiveness.

### Chart read benchmark

Disposable 200-fighter, 300,002-event encounter (1,200 seconds plus a dense 30-second burst). Seven paired old/new reads reconciled exact sampled cumulative values, recent windows, selected fighter identities, direct spell totals and group/personal momentum. Measured median latencies:

| Read | Original | Optimized + spell index |
|---|---:|---:|
| Full meter | 160.6 ms | 21.5 ms |
| Group/personal momentum | 38.0 ms | 12.2 ms |
| Recent fighter DPS | 73.0 ms | 19.7 ms |

Wire payload: previous 7,200 timeline rows; new 90 cumulative + 900 rolling rows. Previous 7,200 momentum rows; new 36 group/personal rows. [Raw read measurements](raid-chart-read-benchmark-2026-12-20.json). The read-only optimization before the index already reduced the meter median to 111.1 ms; the candidate-only index eliminated the remaining full-fight spell scan.

### Concurrent 200-fighter burst

Actual production log formatter/parser/DoT tracker and bounded transactions on disposable databases. 36,000 prefill damage events and five seconds offered at 20,000 lines/sec (100,000 additional hits). Paired runs with and without concurrent meter, momentum and global combat polling. The experimental canonical cursor was exercised in a separate pair. All runs persisted 136,000 hits, 200 fighters, 6,800,000 damage and zero final backlog; the chart's exact per-fighter cumulative oracle also passed.

| Run | Drain without charts | Drain with charts | Meter / momentum / global p95 with charts |
|---|---:|---:|---:|
| Legacy 1 | 7.10 s | 6.75 s | 25.8 / 25.8 / 188.9 ms |
| Legacy 2 | 7.28 s | 6.78 s | 43.0 / 34.8 / 166.6 ms |
| Canonical fixture | 7.08 s | 6.73 s | 24.5 / 22.0 / 173.2 ms |

Concurrent chart reads did not measurably reduce aggregate drain throughput in these short tests. However, occasional longest live batches were roughly 142–144 ms in the later chart-polling runs, and the global snapshot remains the slower query. These are measured outliers and further profiling targets, not proof of steady 20,000/sec with no lag. [Raw burst results](raid-live-burst-benchmark-2026-12-20.json). The canonical production switch remains gated: this is fixture-only source identity and does not resolve the prior mixed-load tail-latency, compatibility-mode or restore gates.

The final canonical run with a coherent global read transaction again passed: without/with chart polling drained in 7.23/6.73 seconds, respectively; meter, momentum and global p95 were 25.4/53.2/166.6 ms with polling, and the maximum measured batch was 95.9 ms with charts. This confirms bounded read payload and exact persisted totals under concurrent load; actual WebView frame measurements are still required. The spell-index rebuild on the disposable 300,002-event fixture indexed 24,000 candidate records, used 600 KiB, and took 31.4 ms. This is a measured small-fixture migration cost, not a startup time guarantee for a multi-gigabyte production database.

### Write overhead of the direct spell index

Two paired schema-65 5,000-lines/sec mixed ingestion checks, each 210,000 live lines, 100,000 historical records and competing interactive writes. The control removes only the new index in a disposable fixture; no production tables are changed.

| Metric | Index off 1 | Index on 1 | Index off 2 | Index on 2 |
|---|---:|---:|---:|---:|
| Wall lines/sec | 5,001.58 | 5,001.09 | 5,001.28 | 5,001.40 |
| Service lines/sec | 7,210.27 | 7,181.01 | 7,210.01 | 7,177.63 |
| Append p95 | 51.7 ms | 51.6 ms | 63.1 ms | 51.0 ms |
| Append p99 | 80.9 ms | 97.8 ms | 84.4 ms | 82.4 ms |
| Max writer hold | 55.3 ms | 51.9 ms | 50.7 ms | 51.5 ms |

Exact event oracles passed in every case; no final backlog or duplicate offsets. The service difference is around 0.4–0.5% and offered throughput is unchanged, with one higher p99 that was not reproduced on the second indexed run. The chart read improvement is large (about 87% median meter query reduction), and the partial index avoids extra index entries for melee and synthesized damage. This supports retaining the read optimization while continuing longer stress and real-desktop validation. [Raw write-side results](raid-meter-index-ingestion-benchmark-2026-12-20.json).

Final verified schema-65 build at 19:09:35 Mountain time: 298 Rust tests (seven opt-in ignored), 232 frontend tests, strict Clippy, formatting, production TypeScript and standalone Windows executable all passed. The migration replay test recreates the partial index on a populated disposable schema-64 fixture without changing the events. Checkpoint `raid-chart-performance-verified-2026-12-20`. Production source ingestion still uses the legacy writer; the new chart read model is available in the normal local build. No main database mutations, retention changes, remote push or public release were performed.

## Cross-page combat scope and source coverage audit

Next pass, starting from `9e319c6`. The global combat summary first selects up to eight active and eight recently damaged candidates from the existing ordered indexes, deduplicates the union and applies the original eight-row limit before loading event aggregates. Summary-backed participant and incoming target reads use a conditional legacy fallback instead of evaluating both branches. Recognized spell activity uses an indexed top-24 selection per encounter, preserving the original limit and order. These are read-only query changes; schema remains 65.

The main app now requests the lightweight shell projection when it is outside the Damage page. The strip retains all fight/weapon, observer and group damage, clocks and incoming totals. It does not request rolling DPS, active DoT, proc/spell or CH detail in that mode. The Damage page and detachable meters keep the full result; a recent request from a full meter keeps the shared cache in full mode so a non-combat page cannot repeatedly displace it. Navigation guards prevent a compact response from merging into a detailed fight. Tests compare the original active-or-recent selection, summary and raw fallback parity, and the compact versus full shared fight fields.

The first subsequent 200-fighter raid test passed all 136,000 event and 6.8 million damage oracles but had longer drain times (8.17 seconds without chart requests, 11.47 seconds with requests). A partial weapon lookup index was explored on disposable databases with an actual fixture weapon loadout. In matched indexed/no-index tests, chart-run drain was 11.41/11.01 seconds, and global p95 was 166.5/169.4 ms. This is not sufficient improvement to justify a new production index. It remains benchmark-only. [Raw experiment data](raid-shell-experiments-2026-12-20.json). These slower runs are retained, not averaged away or represented as an improvement over the earlier 6.7-second runs. Full combat polling under burst load remains a profiling target.

The full crash/support report (Application Logs, Download full diagnostic report) now includes a read-only metadata coverage audit of all five nonzero legacy cursors, matching offsets, unverified bootstraps, ambiguous paths, generation disagreements, incomplete registry metadata and opaque proposed namespaces. It does not touch production source mode, perform a scan, or certify file identity. Regression coverage includes unregistered cursors, matched bootstrap progress and same-path replacement. This is groundwork for the eventual compatibility cutover, which remains disabled.

Validation resource correction: Cargo's job limit caps compilation only; the hidden validator now also caps the Rust test runner itself via `RUST_TEST_THREADS`. A full run under machine load hit the original five-second debug parser smoke-test limit (5.52 seconds) and split a short restart fixture across the 75 ms transaction budget. The unchanged parser threshold passes in an isolated focused run (341 ms). The restart fixture now drains all bounded batches while retaining the exact cursor, event, protection, proc, rollback and backup oracles. Do not loosen the latency limit to make the full run pass.

Final validation with the two-thread test harness: 300 Rust tests (seven opt-in ignored), 232 frontend tests, formatting, strict Clippy, production TypeScript and standalone Windows executable passed at 19:34:53 Mountain time. The final 200-fighter benchmark passed every oracle. Six alternating post-drain shell/full reads of the same 136,000-event fight had median 61.3 / 97.2 ms respectively (37% less read time for the shell, without a new index). Full concurrent chart polling again drained more slowly than the no-chart run (11.34 vs 8.14 seconds; global p95 165.3 ms); this confirms current machine/load-dependent contention and is an open full-combat performance issue, not a measured improvement over the earlier checkpoint. No production mode change or public release. The standalone artifact is `target-background-xp-context/release/everquest-loot-tracker.exe`.

### Extreme ten-minute mixed stress result (schema 65)

The opt-in fixture offered 3,000,018 lines at 5,000/sec for ten minutes, with overlapping proc/DoT attribution, 100,000 competing historical messages and 3,116 interactive-style writes. The first approximately two minutes kept up, then backlog grew with the database. Total wall time was 768.65 seconds (3,903 lines/sec; service 3,909 lines/sec), or roughly 169 seconds of drain after the producer stopped. Append-marker p95/p99 149,469/164,858 ms, interactive wait p95 149.5 ms, longest transaction 240.2 ms and writer hold 246.8 ms. Peak sampled backlog was 36.03 MB, final database 1.46 GB and final backlog zero. Actual persisted counts were exact: 142,858 encounters, 857,148 outgoing events, 53,571,750 damage, 2,428,586 incoming damage, 142,858 procs/DoTs/XP/CH/loot/timer events, zero duplicate offsets and zero failed batches. **Correctness passed; sustained extreme-rate and responsiveness gates failed.** [Raw results](extreme-stress-2026-12-20.json).

The aggregated stages account for 138.0 s event application, 124.9 s DoT, 23.4 s parse and 66.3 s commit out of 580.0 s of transaction time; the remaining approximately 227 s is not assigned to those stages. The protected/purged range lookup is performed before per-line stage timing and requires an indexed-plan investigation. Other candidate overheads include repeated connection setup/cache loss and checkpoint work. No causal claim until the targeted experiment is run. Sampled private memory rose from approximately 23.5 MB at 240 seconds to 50.5 MB at 661 seconds; the system file cache and continuous peak memory are not included. The previous 2,000/sec sustained gate was met and remains independently measured.

### Persistent source identity mode (implementation in progress)

Following the compact shell checkpoint `9f86abe`, schema 66 adds a singleton mode marker with the legacy default. The immutable choice is loaded once per open database, shared across clones and worker threads, with disposable canonical tests now selecting a persisted mode rather than a thread-local switch. A production build refuses canonical mode until activation is approved and a compatible rollback path is proven. Restore checks the selected backup's mode before making any changes; canonical or cross-mode restores require an offline recovery workflow. Legacy-to-legacy restore is unchanged. Tests cover replay, a marked database and separate legacy database in the same process, a marked online backup reopened after a partial proc, and a rejected incompatible backup. Full validation at 19:54:49: 303 Rust tests (eight opt-in ignored), 232 frontend tests, formatting, strict Clippy and production TypeScript passed. Matched-rate comparison and the next standalone build remain pending. The experimental idle-handle and reusable-writer benchmark options are not enabled in production; injected cursor rollback of the reusable fixture connection passes, including its exact damage and committed cursor.

### Schema 67: bounded protected/purged range lookup

Checkpoint `pre-suppression-range-optimization-2026-12-20` / `70cbbf0`. The targeted experiment confirmed that SQLite used the unique `(source_file, first_source_offset)` encounter index and the previous purged range index to satisfy the sort, but searched only by `source_file`. It walked old rows that could not overlap the unread offset, on every batch. On the disposable 142,858-encounter / 100,001-purged-range fixture, 20 lookup samples had a median near 9.77 ms before and 0.0093 ms after two covering indexes ordered by `source_file,last_source_offset,first_source_offset`. Exact remaining ranges were unchanged, including queries into older history. [Raw plan and timings](suppression-range-benchmark-2026-12-20.json). This microbenchmark is not an end-to-end throughput claim.

Migration 67 creates the two indexes additively. Its protected index contains only `is_protected=1` rows; ordinary combat history produces no entries. Its purged index is maintained only when the user purges a fight. Both live and historical suppression reads explicitly seek by source and range end, sort only the matching rows and maintain the original inclusive protection/purge semantics. An upgrade replay test asserts exact intervals, source separation, both query plans, and a subsequent protect/unprotect change. The telemetry now measures the suppression lookup and actual connection close separately, and writer-hold timing includes the close of a fresh connection. No new per-line instrumentation; measurements remain opt-in.

Schema-67 full validation at 20:00:46: 304 Rust tests (eight opt-in ignored), 232 frontend tests, formatting, strict Clippy and TypeScript passed. The identical ten-minute stress repeat with the normal legacy writer, fresh bounded connections and both indexes completed at 20:12:27. Every persisted oracle passed again.

| Metric | Schema 65 | Schema 67 |
|---|---:|---:|
| Wall throughput | 3,903 lines/s | 4,999.5 lines/s |
| Append p95 | 149,469 ms | 199.2 ms |
| Append p99 | 164,858 ms | 338.6 ms |
| Peak sampled backlog | 36,032,870 bytes | 181,718 bytes |
| Interactive writer wait p95 | 149.5 ms | 76.9 ms |
| Longest SQLite transaction | 240.2 ms | 132.9 ms |
| Final backlog / duplicate offsets | 0 / 0 | 0 / 0 |

**The ten-minute 5,000/sec sustained-rate, exact-event and p95/p99 latency gates passed.** Total wall time was approximately 600.06 seconds, compared with 768.65 seconds previously. Both runs stored 53,571,750 outgoing damage across 857,148 events and all 142,858 encounters with the same feature oracles. Logical database size was 1.461 GB, less than 0.31 MB above the prior schema-65 run. At the approximately 571-second sample, process CPU decreased from 532 to 470 CPU-seconds and sampled private memory from 46.6 to 11.3 MB; these are samples, not continuous peaks or physical disk measures. The new suppression timing measured only 0.95 s in aggregate across 8,479 batches. Actual connection close accounted for another 147.7 s, which had not been separately measured previously. Max writer hold was 282.5 ms with close included; the prior 246.8 ms hold measurement excluded close and cannot be compared directly. A strict 75 ms maximum hold is not established. [Raw repeat results](extreme-stress-range-index-2026-12-20.json).

Next: evaluate connection reuse only in isolated fixtures, because the existing restore/restart workflow must be coordinated before a long-lived production writer can be enabled. The expanded raid fixture will also include old history and a compact-only subscriber. A Windows-only overnight harness has a fixed disk-space reserve, user-selected temporary volume and explicit full-duration flag, but the 24-hour run remains pending the storage/time decision. Real visible WebView frame timing, production canonical activation, coordinated offline restore, and cross-platform CI remain open. No production database or retention changes and no publish.

Final unit/contract validation after adding the cached full-to-shell projection and guarded endurance harness: 305 Rust tests (eight opt-in ignored), 232 frontend tests, formatting, strict Clippy and production TypeScript passed at 20:14:09. The projection preserves the exact compact fight fields and leaves the cached full result intact. The endurance storage arithmetic test covers the full 86,400,006-line workload. The new large-history raid fixture is still being measured; the standalone rebuild and further copied-fixture performance comparisons follow.

### Large-history raid chart gate

The new fixture prefilled 100,000 closed encounters and 600,000 outgoing historical events on a separate source, then ingested the same 136,000 live raid hits from 200 fighters, including a 100,000-hit burst offered at 20,000/sec. Each final database was approximately 340 MB. All runs kept the 600,000 historical events and exact 6.8 million active-fight damage, all fighter rows and cumulative chart oracles, with zero backlog on completion.

| Concurrent reader | Drain time | Meter / momentum / global p95 |
|---|---:|---:|
| None | 12.44 s | — |
| Full meter, momentum, global | 12.22 s | 50.0 / 95.8 / 254.0 ms |
| Compact shell only | 12.74 s | — / — / 150.0 ms |

No significant drain-time penalty was observed for chart polling relative to this same-history control. The compact global read p95 was approximately 41% lower than the full global p95 during the burst. Six alternating reads after drain, however, had similar compact/full medians around 140 ms; the 12-second recent window was already aging and shared encounter reads dominate that scenario. This is a backend burst/drain measurement, not sustained 20,000/sec or actual WebView responsiveness. Retain both the prior smaller-fixture slower chart runs and this same-history comparison. [Raw large-history results](raid-large-history-2026-12-20.json).

### Matched connection and persistent-mode experiments

Five same-binary 210,000-line runs at 5,000 offered lines/sec, with 100,000 history messages and competing interactive writes. Fresh connections represent the normal app. The idle handle and reusable writer, and both persistent canonical-mode cases, are fixture-only. All five passed the exact counts (10,000 encounters, 60,000 outgoing events, 3,750,000 damage, all other mixed feature oracles and zero duplicate offsets/backlog). Canonical mode in both runs retained the precise 14,190,000-byte live cursor and 5,700,000-byte historical cursor, two generations and no key/cursor disagreements.

| Mode | Offered wall lines/s | Measured transaction service lines/s | Append p95 / p99 | Connection close total | Longest hold (includes close) |
|---|---:|---:|---:|---:|---:|
| Legacy, fresh | 4,995.2 | 5,222.3 | 114.1 / 135.1 ms | 10.636 s | 109.8 ms |
| Legacy, idle handle | 4,999.7 | 7,234.9 | 44.7 / 48.9 ms | 0.589 s | 104.3 ms |
| Legacy, reused writer | 5,001.9 | 8,599.4 | 39.5 / 42.5 ms | <0.001 s | 47.5 ms |
| Canonical, fresh | 4,996.8 | 5,166.7 | 109.5 / 122.6 ms | 10.619 s | 109.6 ms |
| Canonical, reused writer | 5,001.5 | 8,623.3 | 39.4 / 41.6 ms | <0.001 s | 50.3 ms |

The idle-handle experiment isolates a large last-handle close cost. Reuse further improves measured service capacity by about 65% over fresh legacy connections and cuts p95 by about 65%. The canonical reused fixture is comparable to the legacy reused fixture; a single short pair is not a guarantee of equivalent sustained performance. The existing legacy online restore does not yet quiesce all writer handles or restart in-memory cursors, so **do not enable connection reuse or canonical mode in the installed app** until an offline restore workflow and rollback are verified. [Raw five-run results](connection-mode-benchmark-2026-12-20.json).

The guarded endurance option was smoke-tested on the temporary volume with 2,100 offered lines, 100,000 historical messages and exact mixed oracles. The disk check permitted the unique disposable path at approximately 45.25 GB free, as expected for the small test; the full 86.4-million-line test estimates 63.48 GB free including reserve and is deliberately not launched on C:. This smoke run is a storage/lifecycle check, not a duration acceptance test. The user-selected storage/time and restore behavior decisions are the next required inputs, in addition to the visible raid telemetry from the local build.

Final standalone Windows build passed at 20:26:52 Mountain time (32,057,856 bytes), with the already-verified 305 Rust and 232 frontend tests, strict Clippy, formatting and production TypeScript. Artifact: `target-background-xp-context/release/everquest-loot-tracker.exe`. Schema 67, production legacy writer, new range indexes, compact shell projection and diagnostic coverage audit; canonical mode and persistent/idle writer experiments remain disabled in production. The 24-hour endurance run has not been started. The build was not launched against the user's database, pushed or publicly released. This is a verified local checkpoint, not completion of every production activation gate.

### December 21 — offline restore and ingestion coordinator

Rollback checkpoint: `pre-safe-restore-coordinator-2026-12-21` (schema 67). No schema changes or primary database changes are required.

- Restore from System → Database safety now validates and copies the selected backup on a background worker with page-count progress. It migrates the private copy, publishes a durable pending request, and requests an application restart. Startup obtains an instance lock retained by all database clones, before opening runtime connections. The restore takes an exclusive SQLite lock, creates and validates a recovery snapshot of the latest active database, then applies and validates the staged copy. Interrupted application rolls back from the saved recovery on the next launch. Both the recovery and selected snapshots are retained in an archive separate from ordinary rolling backups.
- The live watcher owns a reusable SQLite connection through the ingestion coordinator, releasing it after a failed batch; the existing per-batch rollback checkpoints and writer gate remain unchanged. Set `ELT_FRESH_WRITER_CONNECTION=1` for the previous connection lifecycle without rolling back the binary.
- The coordinator implements one parse for aligned history, XP, death context and historical combat projections, committing all four cursors atomically. It can also advance those historical cursors from the live parser, including death report context, when they exactly match the live frontier. Divergent cursors, truncation, explicit group-context XP rebuilds, historical DoT replay and shadow/canonical identity reconciliation retain their independent paths.
- Shared historical ingestion is opt-in via `ELT_UNIFIED_HISTORY=1` pending full replay parity and performance validation. In particular, interleaving combat pet evidence with historical XP attribution can differ from the former history-first pass; do not activate it silently for existing databases. Persistent canonical mode remains fixture-only.
- Startup recovery and aligned scanner parity, partial-tail, divergent-frontier and injected transaction-failure tests use disposable databases. Nothing is restored or purged from the user's active database.

**Raid stress gate (reused writer and unified-history opt-in):** 200 fighters, 100,000 previously closed encounters, 600,000 historical damage events, and a 100,000-hit burst offered at 20,000/sec. Every run preserved exact 6,800,000 total active-fight damage, all 200 participants, exact cumulative chart totals, all four historical cursor offsets, and zero final backlog.

| Concurrent reader | Drain time | Meter / momentum / global p95 |
|---|---:|---:|
| None | 5.00 s | — |
| Full charts and global | 4.98 s | 26.3 / 39.7 / 167.5 ms |
| Compact shell only | 5.00 s | — / — / 86.8 ms |

This materially improves the prior fresh-connection large-history runs (12.22–12.74 s drain); it does not establish sustained 20,000/sec under every real-world workload.

**Mixed gate (reused writer, opt-in coordinated history, filesystem notifications and concurrent history/interactive writes):** 210,000 lines offered at 5,000/sec, 4,998.5 lines/sec wall rate, 15,000.9 lines/sec measured transaction service rate, 195.7 / 206.3 ms append p95/p99. Exact counts: 10,000 each for fights, loot records, procs, DoTs, timer triggers, XP and CH calls; 60,000 outgoing events totaling 3,750,000 damage, 170,000 incoming damage, 100,000 concurrent history records, zero duplicate damage offsets and all cursors current. Real notification coalescing and competing writer scheduling differ from the earlier short connection experiment, so latency is not directly comparable to that experiment. The 24-hour endurance and full historical identity/attribution cutover remain separate gates.

Final local validation completed December 21 at 05:58:54 Mountain time: 311 Rust tests passed (eight opt-in ignored), 232 frontend tests passed, formatting, strict Clippy, production TypeScript and standalone Windows build passed. The instance-lock lifetime, active/duplicate restore rejection, interrupted recovery and transactional history failure tests passed. Artifact: `target-background-xp-context/release/everquest-loot-tracker.exe` (32,197,120 bytes). No primary database operation, app launch, public release or push was performed.

### December 21 — coordinator parity and default-writer confirmation

- Historical coordination now stops before inserting previously unseen pet evidence, because the legacy history-first XP pass must not see pet rows that would only be created by the subsequent damage pass. The bounded prefix commits once; all independent scanners resume at its exact offset, including the triggering pet line. Already recorded or suppressed pet evidence does not require fallback. This preserves XP mob attribution without loading a file or pet table into memory; pet-rich backlogs may still need the compatibility scans.
- The disposable comparison exercises both live paths on the same mixed 80-fight split-log fixture, with procs, DoTs, deaths, pet evidence, XP, group changes, loot, timers and CH calls. It compares actual persisted rows and summaries after independent reconciliation, not only counts. Additional historical checks cover the pet-evidence fallback across a transaction boundary, preexisting pet evidence, partial-tail completion and death context. The canonical rotation fixture explicitly requests coordination to confirm that it cannot advance physical historical cursors.
- The production history gate remains opt-in; the previous attempted default activation was blocked pending broader parity and explicit cutover approval. No identity mode, schema or actual database content was changed.

**Default-path raid confirmation:** With the reusable writer enabled and unified historical processing explicitly disabled, the same 200-fighter / 100,000 historical encounter fixture passed with exact damage and chart totals, zero final backlog and 100,000 offered hits at 20,000/sec.

| Concurrent reader | Drain time | Meter / momentum / global p95 |
|---|---:|---:|
| None | 5.00 s | — |
| Full charts and global | 4.99 s | 7.8 / 37.0 / 164.1 ms |
| Compact shell only | 5.48 s | — / — / 89.9 ms |

These results isolate the improvement in the default reusable writer; the 5-second burst improvement does not depend on enabling unified history. Individual chart p95 values vary across short samples, and the compact run had a small additional drain interval. No regression in persisted totals was observed.

Verification: 314 Rust tests passed (eight opt-in ignored) with default settings and again with `ELT_UNIFIED_HISTORY=1`; 232 frontend tests, formatting, TypeScript and strict Clippy passed. The standalone rebuild compiled but could not replace the existing executable because Windows returned access denied while that executable was running. The previous 05:58:54 build remains available; the latest changes are not in that running binary. Close it before rerunning the standalone launcher. No running process was stopped.

The next activation decision is whether to enable the legacy-mode coordinator by default after staging a compatibility rollout; this is separate from canonical generation activation. The full 24-hour endurance fixture still requires approximately 63.5 GiB of free space on one volume including the reserve. The available C: and E: volumes had approximately 37 and 46.5 GiB free respectively; no endurance run or user data deletion was initiated.

### December 21 — prioritize live chart freshness during sustained combat

The previous standalone rebuild succeeded at 12:32:43 after the user closed the running application. The new work below requires its own final build.

- Committed watcher notifications now accumulate all affected feature scopes and publish at most every 250 ms during continuous backlog, with an immediate trailing update when it drains. SQLite transaction size, revision advancement and event persistence are unchanged. Folder reconciliation progress still tracks each committed batch but its UI notification is similarly bounded.
- Visible active-fight chart queries listen directly for committed damage/DoT notifications; they no longer depend exclusively on a slower full-page/global summary refresh. The existing per-encounter single-flight scheduler keeps a trailing update and prevents overlapping requests. Large-fight momentum and meter trend query intervals are 500 and 750 ms, respectively. Historical and collapsed/undocked panels retain their existing behavior. The newest chart sample may extend the visible chart horizon beyond a stale parent summary.
- Session-local opt-in WebView diagnostics now include chart refresh request-to-next-visible-frame timing in addition to frame gaps and long tasks. It measures frontend scheduling, query and render-ready latency, not log parsing or actual display hardware presentation. The System page's Discord diagnostics summary includes these values for real raid feedback.
- The raid benchmark now explicitly records each 1,000-line append's availability and verifies that every append reaches the meter cumulative series, rolling momentum and global fight totals. The 30-second variant uses 600,000 hits at 20,000/sec, 200 fighters and 100,000 historical encounters. The first test exposed a fractional-timestamp fixture error (EQ logs have second precision); the corrected test passed all 600 append markers and all existing persisted-result oracles. No production log or database was used.

| 30-second burst, reusable writer, unified history off | Drain time | Append-to-meter / momentum / global p95 |
|---|---:|---:|
| No chart reader | 30.01 s | — |
| Sequential chart and global queries, 500 ms gap | 30.12 s | 1,313 / 1,432 / 1,878 ms |
| Independent 750 ms meter / 500 ms momentum / 1 s global cadence | 30.43 s | 1,015 / 987 / 2,005 ms |

The sequential reader exposes the exact problem this change targets: global snapshot work delayed the chart requests even while ingestion kept up. The independent-reader fixture passed all 600 append markers for each query, all 200 participants, 31.8 million active-fight damage, 600,000 retained historical events and zero final backlog. Meter and momentum p95 freshness improved by approximately 23% and 31%; measured ingestion wall rate remained 19,717 lines/sec (1.4% additional drain time against the matched no-chart run). The overall global summary remains a slower query (842.5 ms read p95; roughly 2 seconds append-to-snapshot p95), which is deliberately isolated from chart request timing. These are backend snapshot availability measurements using direct fixture polling rather than the live filesystem notification delay or WebView rendering; actual WebView frame timing must still be measured on the user's machine during a raid.

Final validation: 315 Rust tests passed (eight opt-in ignored), 233 frontend tests passed, formatting, strict Clippy, TypeScript and the standalone Windows build succeeded at 12:48:07 Mountain time. Artifact: `target-background-xp-context/release/everquest-loot-tracker.exe` (32,206,336 bytes). The user's database was not modified or opened by the validation fixtures; no public release was made.

### December 21 — cooperative chart-first scheduling

User preference: visible damage charts take precedence over SQLite work, without dropping events or sacrificing the durable cursor. Focused meter and momentum queries now acquire a short-lived chart-reader lease on the shared database handle. Background reconciliation and summary maintenance recognize that demand and defer their work; live ingestion can hand off to an existing chart reader before acquiring the writer gate. Read transactions never hold the writer gate. The lease is released on success or failure.

**Rejected initial policy:** a 25 ms writer handoff during every eligible burst batch, with a 150 ms cooldown. The 600,000-hit benchmark passed all exact persisted and chart oracles, but added 2.45 seconds of deliberate writer wait and increased append-to-chart p95 to 2.76 / 2.79 seconds, compared with roughly 1.02 / 0.99 seconds in the previous no-yield run. Data remained queued in the log but the chart became less current. Merely suspending commits cannot make a chart based on committed SQLite data fresher.

**Adaptive replacement:** at most 8 ms once per 150 ms, only before a short caught-up batch (32 KiB or less with no known unread remainder). When a large batch or backlog exists, live commits keep advancing while focused chart reads execute against WAL snapshots. Background writers still defer to chart demand. This protects freshness while retaining a meaningful priority handoff in light combat. The System diagnostics show writer yields, total intentional waiting and backlog-priority bypasses. `ELT_CHART_READ_PRIORITY=0` disables the policy on a new process launch; no schema or event format changes are involved.

Adaptive stress rerun: all 600,000 hits, 200 participants, 31.8 million active-fight damage, 600,000 older historical hits and all 600 append markers passed. The burst drained in 30.03 seconds with zero final backlog; append-to-meter / momentum p95 were 787 / 683 ms. During this saturated test the guard bypassed 320 potential priority waits and performed zero deliberate writer waits, as intended. This is not proof that the handoff itself speeds up a saturated parser; it proves that priority does not introduce the earlier artificial backlog.

A same-binary disabled control drained in 30.05 seconds with meter / momentum p95 of 799 / 692 ms. After granting the full combat snapshot (DPS/total-damage bars) a reader lease as well, the adaptive run drained in 30.02 seconds, with 786 / 682 / 1,650 ms p95 for meter, momentum and full fight summary. Again, all damage and chart oracles passed, with zero intentional waiting during saturation. Independent historical scanners and the opt-in coordinator share a longer pause between committed history batches when chart demand is active, retaining forward progress rather than competing continuously for the live writer. Background summaries continue to use the existing deferral mechanism.

The first concurrent-history test (100 ms pause only while a chart read was in flight) completed 100,000 history records in 6.42 seconds alongside the 600,000 combat hits. It preserved all oracles and drained in 30.07 seconds, but chart p95 freshness rose to 1,567 / 1,423 ms. This prompted a stronger background-only policy: 500 ms between bounded history transactions while full chart demand has been observed within 1.25 seconds. Recent demand bridges the intervals between periodic chart queries; the existing shorter pauses resume when it goes quiet.

The final competing-history run passed all chart and persisted-result oracles, including every one of the 100,000 historical records.

| Background policy, same offered raid workload | History completion | Combat drain | Append-to-meter / momentum / global p95 |
|---|---:|---:|---:|
| 100 ms while chart read active | 6.42 s | 30.07 s | 1,567 / 1,423 / 2,084 ms |
| 500 ms while recent chart demand | 33.91 s | 30.08 s | 804 / 696 / 1,707 ms |

This is the accepted priority trade-off: the history job completes more slowly, while the live charts stay at essentially the matched no-history freshness. The parser sustained about 19,947 lines/sec, observed 697 large-batch priority bypasses, and retained exact 31.8 million outgoing damage and 200 fighters with no final backlog. These are disposable backend snapshots and not a guarantee of actual WebView paint latency.

If the desired behavior is to display damage **ahead of SQLite commits**, the next architectural step is a bounded in-memory live encounter read model. It must consume the same attributed combat deltas as the durable writer (including inferred procs/DoTs, target corrections and encounter closure), publish explicitly provisional totals before acknowledgment, and reconcile or rewind on failure without advancing the durable log cursor. This requires a separate dual-run parity gate and a bounded persistence queue; simply rendering raw text or publishing uncommitted SQLite aggregates would not preserve the existing damage semantics. The current priority policy deliberately does not introduce speculative totals.

Final local validation: 318 Rust tests passed (eight ignored), 233 frontend tests passed, formatting, strict Clippy, TypeScript and standalone build passed at 13:11:27 Mountain time. Artifact: `target-background-xp-context/release/everquest-loot-tracker.exe` (32,131,072 bytes). No production database modification, schema migration or public release occurred.

### December 21 — bounded, shared live combat read model

Rollback checkpoint: `pre-in-memory-combat-model-2026-12-21` (`ea5cde9`). Schema 68 is additive: an initially empty fight-revision table invalidates cached damage on event changes, deletion or reopening, including corrections that leave damage totals unchanged. Ordinary event inserts do not update this table. Raw damage events, spell/proc attribution, historical encounters, and durable ingestion cursors remain authoritative and unchanged.

- The meter, momentum, and global fight summary share a process-local read-through projection. It seeds at most four active fights (100,000 seed events per fight), holds at most 65,536 fighter/second buckets and 65,536 distinct momentum timestamps per fight, and records at most 256 weapon loadout IDs. Subsequent work scans a bounded 50,000-row-ID span, not the entire fight. A large gap can be caught up incrementally while the UI retains exact SQL results. The projection never writes data or advances the cursor.
- Every cached response is checked against the participant summary count, total damage, encounter identity and correction revision in the same read transaction. A stale reader, missing summary, incompatible timestamp, closed fight, exceeded cap, or failed projection uses the existing SQL path. Cached weapon IDs are resolved against current loadout names; recent rolling DPS uses the same active cutoff as SQL and falls back for legacy/noncanonical timestamps. Direct spell counts still use the indexed authoritative proc-linked SQL query. Application restart discards the cache; historical detail never depends on it.
- A short bounded cache-lock handoff (15 ms budget) avoids racing and duplicating expensive SQL reads. When cache coverage is available, visible active meter and momentum queries can start every 250 ms and the full summary approximately every 500 ms. Non-combat pages, archive queries, closed encounters and unavailable-cache fights retain the previous cadence. Existing single-flight/trailing refresh rules remain in force. `ELT_LIVE_COMBAT_MODEL=0` restores the previous SQL chart mode and cadence. The System diagnostics and Discord summary include served, fallback and seed counts.
- Regression fixtures compare exact meter and momentum JSON after every committed line of a proc/DoT fight, simulated cache restart, appends, late ticks, rolled-back transactions, timestamp changes, target merges and removals. Global summary fixtures verify weapon changes with unchanged hit count and total, exact recent DPS and legacy timestamp fallback. Migration verification uses a disposable schema-67 database.

**Matched 30-second sustained raid gate:** 600,000 hits at 20,000/sec, 200 fighters, 100,000 old encounters / 600,000 historical hits, another 100,000 history records scanned concurrently. The reusable writer remains enabled and coordinated history remains disabled. Every successful run retained 31.8 million active-fight damage, all 200 fighters, exact final charts, all 600 append markers and zero final backlog.

| Reader mode | Drain | Meter / momentum / global query p95 | Append-to-meter / momentum / global p95 |
|---|---:|---:|---:|
| SQL-only control | 30.075 s | 54 / 214 / 747 ms | 810 / 692 / 1,661 ms |
| Cached meter and momentum | 30.062 s | 52 / 169 / 723 ms | 785 / 591 / 1,627 ms |
| Shared summary, immediate lock fallback | 30.344 s | 45 / 168 / 626 ms | 891 / 736 / 1,344 ms |
| Shared model, bounded handoff, 250/250/500 ms cadence | 30.075 s | 25 / 24 / 25 ms | 308 / 309 / 531 ms |

The final variant served 318 cache requests, with two SQL fallbacks and one seed. Warm full-summary queries after the burst were 2.4–2.9 ms (previously 508–570 ms); compact reads were 2.2–2.5 ms. History completion was 33.30 seconds versus 33.83 seconds in the SQL-only control. No deliberate writer wait was introduced under saturation. These are backend fixture results, not measured WebView paint speed. The bounded catch-up addition and adaptive client cadence must also pass the complete verification suite before distribution.

Complete verification passed at 14:21:01 Mountain time: 324 Rust tests (eight opt-in ignored), 233 frontend tests, formatting, strict Clippy and production TypeScript. This includes the schema-67 additive upgrade, bounded catch-up, and cache/SQL regression fixtures. The committed read model is enabled by default in the verified source, with the explicit environment rollback above. The previous executable was still running during final validation; the new standalone executable has not yet been built or launched. Close the existing instance before replacing that build.

After the user closed the running instance, the standalone Windows build passed at 21:52:37 Mountain time. Artifact: `target-background-xp-context/release/everquest-loot-tracker.exe` (32,827,392 bytes). The new executable includes schema 68 and the validated live read model. It has not been launched against the primary database or publicly released.

**Remaining acceptance gates:** capture actual raid chart update/frame-gap telemetry with the new build and evaluate long fights that begin cold or exceed the projection caps. This improvement deliberately does not show uncommitted damage; the measured ingestion remains caught up, and the large remaining gain from the read path removes much of the need for speculation. An independent pre-commit attribution pipeline would require a transactional delta/acknowledgment protocol, explicit provisional presentation and failure/replay parity before activation. The canonical writer identity cutover and 24-hour endurance test remain separate gates (the latter still needs a suitable disposable volume). No primary database changes, public release or pushed commits are part of this phase.
