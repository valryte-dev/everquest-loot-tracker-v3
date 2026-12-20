# High-throughput ingestion: baseline audit

Review baseline: `97b47502f793b3d22a48c9bb3ae8ad87cda2585f` (v3.24.0).
Local rollback baseline: `52d9ae62095ab8931430076de7099b1af542ebb6` (`pre-high-throughput-ingestion-2026-12-20`). This additionally preserves the unreleased quest, quake, compound and character crash fixes.

## Current data flow

```text
File notification (capacity 1) -> 150 ms coalescer -> select active log
      -> read from committed byte offset through EOF
      -> acquire shared writer gate -> open SQLite connection -> transaction
      -> parse complete records -> persist typed events -> DoT/proc tracker
      -> update live cursor and shell settings -> commit
      -> scoped notification -> throttled page or detached-window snapshot

Startup and periodic background reconciliation:
  history / XP / death reports / damage scans -> independent cursors
  -> shared writer gate -> feature transactions and notifications

Output file imports -> local write -> durable Planner upload queue
Other writers -> split/compound mutations, timer sync, maintenance
```

### Cursor and state ownership

| Consumer | Cursor / state | Transaction scope |
|---|---|---|
| Live watcher | `live_log_cursors`; in-memory per-path offset, last mob, active path, shared DoT tracker | Entire unread batch; cursor and events commit together |
| History | `log_history_cursors` | Entire unread file range |
| XP backfill | `experience_backfill_cursors`, historical group context | Feature scanner, independent cursor |
| Death report | `death_report_scan_cursors`, preceding-line context | Entire unread range |
| Damage backfill | `damage_scan_cursors`, tracker per source | Entire unread range |
| Damage summary maintenance | Settings cursor; 25 encounters per batch | Incremental summary transaction |
| Output imports | Export signatures and file import state | Local import, queued network work |

Live parser state includes last mob, current active file and character, in-memory offsets, recent cast/glow/non-melee clues, pending proc, last tick flush time, spell profiles and export signatures. Group membership and encounter/application state are stored in SQLite. Existing atomic cursor advancement is essential and must not be weakened.

## Confirmed source findings

| Severity | Finding | Evidence |
|---|---|---|
| Critical | DoT/proc and last-mob memory can be advanced before a failed transaction rolls back. | `runtime.rs:process_log_internal`, `apply_event`, `dot_tracking.rs:DotTracker::process_line` |
| High | Unread log is loaded into a growing vector before acquiring the writer gate. No live byte/line/transaction cap. | `process_log_internal` calls `read_to_end`. |
| High | History, death-report and damage scanners hold a writer guard while consuming their unread range. | `scan_history_file`, `scan_death_report_file`, `scan_damage_file_internal`. |
| High | A full notification channel discards the event path, not only a redundant wake signal. | Notify callback uses `try_send` on capacity-one channel. |
| High | Safety timestamp is updated after ordinary polls; preferred active path bypasses discovery, even on reconciliation. | `watch`, `poll_with_dots`. |
| High | Character-switch processing clears group both before and after reading new events. | `poll_with_dots` clears `current_group` twice. |
| Medium | Summary backfill holds the gate across its progress notification and pause. | Guard lives until iteration ends in `damage_summary_backfill_worker`. |
| Medium | SQL is repeatedly prepared and a connection opened per batch. | Live path and event recorders; no `prepare_cached` adoption. |
| Medium | Separate `Database::open` calls create new writer mutexes. | `Database::open`, upload/local-service code; which writers overlap needs measurement. |
| Medium | The spell tracker reparses the envelope for every complete line. | `parse_log_event` followed by `DotTracker::process_line`. |
| High | Actual UI rendering CPU exceeded parser CPU in observed raids. | Independent process samples below; precise component attribution remains unmeasured. |

The active encounter lookup and large-history spell/DoT indexes already exist (migrations 52 and 55). Parsed-event and scope coalescing, incremental summary triggers, and quiet-period deferral also already exist. No benefit is assumed for replacing them.

### Risks requiring targeted tests

- Failure injection around event writes, cursor update and commit; retry equivalence including pending proc clues.
- Lost cross-file notifications, partial records, file replacement with reused offsets, and rapid character switches.
- Historical/live overlap and duplicate encounter effects before duplicate inserts are rejected.
- Writer fairness during import and maintenance, including independent database handles.
- Rendering and snapshot cost under active raid data. Physical disk pressure and CPU consumed by cached database reads are different metrics.

No changes to attribution rules, retention, cursor storage, or transaction boundaries are included in the baseline.

**New correctness finding from the first benchmark run:** a generic 120-point non-melee line one second after a directly cast Dawncall landing, immediately followed by One Hundred Blows and local melee, produced 495 instead of 375 expected damage per fixture (148,500 vs 112,500 across 300 fights). The current six-second recent local spell association and separate proc occurrence are likely both crediting that line. This is a failing oracle, not a performance result. Reproduce with `ELT_BENCH_OVERLAP=1`; keep the expected damage unchanged. The normal throughput fixture spaces the proc beyond the six-second window pending resolution in the correctness phase.

## Observed real-world baseline

December 19, 2026, approximately 10:09–10:14 Mountain time, Valmonk raid session, schema 58 / local v3.24.0 build. Read-only external samples; the observed database was approximately 1.04 GB. These are not a controlled saturation test.

| Metric | Observation |
|---|---:|
| Active log input in observed busy intervals | 1.1–2.6 KiB/s |
| Outstanding live log bytes | 0–0.6 KiB |
| Backend CPU | 0–18.9% of one logical core |
| Tracker WebView CPU during combat | approximately 124–151% of one logical core |
| Combined private memory | 552–945 MiB |
| Physical disk queue (short separate sample) | 0.010–0.019 |
| Hangs/crashes during sampled interval | none observed |

The application also logged a separate slow batch on December 8: 1,500 lines / 105,236 bytes in 1,000 ms. This is one batch, not a sustained throughput estimate. Real-world UI measurements motivate profiling rendering earlier than the original review's milestone order.

## Controlled benchmark

Use the opt-in fixture benchmark described in [background validation](../background-validation.md). It exercises production parser/envelope, DoT tracker and live transaction; it creates a disposable database and never opens the primary database. Oracle checks must pass before throughput results are accepted. Current measurement describes a synthetic small database, not the review's full mixed-load, large-db, active-UI or 24-hour requirements.

### Initial measured runs (2026-12-20)

Hardware: Intel Core i9-12900K, 16 physical / 24 logical cores, approximately 64 GiB RAM; Windows 10 Pro 10.0.19045. Release-profile Rust test, built and launched through the two-worker background validator. SQLite starts empty (schema 58 plus bundled reference data) and grows through each run; instrumentation is enabled. The mixed fixture contains 21 lines per fight, including local and observed damage, incoming damage, melee attempts, local cast, proc, inferred DoT tick, heal chatter, CH, zone, kill, XP, loot, group changes, timer trigger, ignored and malformed lines. Two deterministic spell profiles are seeded locally.

| Run | Lines | Service rate (lines/s) | Wall rate (lines/s) | Batch commit p95 | Database logical size |
|---|---:|---:|---:|---:|---:|
| Unpaced 210-line batches | 6,300 | 8,570 | 8,519 | 27.6 ms | 4.08 MB |
| Offered 2,000/s, 210-line batches | 21,000 | 7,653 | 2,014 | 33.3 ms | 10.31 MB |
| One 21,000-line burst | 21,000 | 16,613 | 16,467 | 1,264.1 ms (one sample) | 10.30 MB |

Envelope-only throughput ranged from 3.34–5.84 million lines/sec; domain parser throughput ranged from 271,086–469,930 lines/sec. These short runs include initial parser warm-up and repeatedly parse a known fixture; they are not equivalent to arbitrary-log parser capacity.

All three non-overlap runs passed the independent oracle: 375 outgoing damage, 17 incoming damage, six outgoing rows, one proc, one DoT, one encounter, one loot with two members, one timer trigger, one XP gain and one CH call per fight. Committed byte offset matched the file size, no failed transactions or duplicate outgoing source offsets, and polling again did not add outgoing rows.

The 21,000-line burst held the writer gate for **1,260.0 ms**, versus a transaction p95 upper histogram bound of 25 ms in the paced run. The paced run processed approximately 10.4 seconds of offered traffic, not the review's ten-minute target. It exercises append-and-drain on a single thread, **not** the filesystem watcher or a concurrent producer; UI, lock contention, production-size DB behavior and physical disk I/O are separate measurements. Thus the targets are not yet established under actual raid conditions. The higher burst throughput is a warning against optimizing only lines/sec: long commits delay other work.

The overlapping correctness run was independently reproduced for three fights: expected 1,125, observed 1,485. The emitted diagnostic grouped 735 Dawncall damage (375 expected tick damage plus 360 misattributed non-melee), 360 One Hundred Blows damage, and 390 melee damage. This confirms the same 120-point proc was credited twice. Keep this case failing until the attribution rule is repaired; do not use its throughput as a correctness-passing baseline.

**Follow-up:** the original failure is retained here as baseline evidence. The performance branch now reuses a matching credited non-melee event when a proc is confirmed; the unchanged overlapping oracle passes. See [implementation progress](implementation-progress.md) for subsequent benchmarks and checkpoints.
