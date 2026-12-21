# Background validation

Local verification must not interfere with normal use of the workstation. Launch it with:

```powershell
.\scripts\start-background-validation.cmd -Mode Full
```

The command returns immediately with a process ID plus temporary stdout, stderr, and result-file paths. Check the result JSON or tail the logs to monitor progress.

## Modes

- `Frontend`: frontend tests followed by the TypeScript/Vite production build.
- `Rust`: focused Rust library tests; use `-TestPath` with a test-name substring, or omit it for the library suite.
- `Full`: frontend validation, Rust formatting, Rust tests, and strict Clippy.
- `Standalone`: the Tauri standalone executable build only.
- `All`: the full validation suite followed by the standalone build.
- `Smoke`: verifies the background worker limits without compiling or testing.
- `IngestionBenchmark`: opt-in release-profile disposable fixture replay through the production live parser, spell tracker and transaction, including persisted-result checks. Emits an `INGESTION_BENCHMARK_JSON` line.

A focused frontend test can be passed with `-TestPath`, for example:

```powershell
.\scripts\start-background-validation.cmd -Mode Frontend -TestPath src/app/characters/spellCollectionModel.test.ts
```

## Resource controls

The worker applies all controls before it creates compiler or test children:

- hidden, non-interactive child process;
- normal Windows priority inherited by child processes;
- no processor-affinity restriction;
- Cargo compilation, the Rust test harness, Rayon, Go/esbuild, and Vitest limited to two workers or threads;
- steps run sequentially rather than competing with each other;
- a reusable, ignored `target-background-validation` directory prevents repeated full Rust dependency builds;
- output and completion state are written beneath the system temporary directory.

The default is intentionally conservative. Do not raise `-Jobs` above `2` during normal agent work. A higher limit requires explicit user authorization.

For the opt-in network audit that downloads the live P99 spell category and verifies class-page eligibility:

```powershell
.\scripts\start-background-validation.cmd -Mode SpellCatalogLive
```

To run the initial ingestion benchmark:

```powershell
.\scripts\start-background-validation.cmd -Mode IngestionBenchmark -TargetDir target-background-xp-context
```

Optional inherited environment variables: `ELT_BENCH_ROUNDS` (default 300 encounters), `ELT_BENCH_BATCH_ROUNDS` (default 10 encounters per append), and `ELT_BENCH_RATE` (default 0, maximum-speed append/drain; positive values limit the offered lines/sec). The test uses a synthetic fixture and a temporary database. For the desktop process, set `ELT_INGESTION_METRICS=1` before launching to enable structured aggregate diagnostics; it is disabled by default and does not write per-line records. Reported p95 timing values are upper histogram bounds, not exact percentiles.

`ELT_BENCH_OVERLAP=1` selects the previously failing spell/proc overlap scenario. Its unchanged damage oracle now passes. `ELT_BENCH_ASYNC=1` runs an independent paced producer with append-completion markers and a consumer using the production bounded transaction. Marker latency is measured until the corresponding byte offset commits; it is not a per-line or filesystem-notification latency measurement. With asynchronous production, `ELT_BENCH_CONTENTION=1` adds a production historical scan over 100,000 separate zone-history messages and an interactive-style writer every 150 ms. All databases and input logs are newly created temporary fixtures. The benchmark reports maximum writer/transaction durations, interactive writer wait p95, query plans and progress every 30 seconds during long runs. See [initial audit](performance/ingestion-audit.md) for the original baseline and [implementation progress](performance/implementation-progress.md) for subsequent results.

`ELT_BENCH_NOTIFY=1` additionally uses real OS file notifications and the production pending-work structure with a simulated 150 ms coalescing loop; it checks that an export notification survives adjacent log traffic. It is still a disposable backend test, not an end-to-end desktop/UI test.

For a specific opt-in ingestion regression, pass its complete Rust test name with `-TestPath` in `IngestionBenchmark` mode. The two source-generation and restart oracles are intentionally ignored in regular runs until the [source identity change](performance/source-identity-design.md) is implemented; their expected results must not be weakened to match current failure behavior.

Set `ELT_LOG_SOURCE_SHADOW=1` to exercise the additive live source-generation cursor and attribution checkpoint in the same production ingestion benchmark. Leave it unset or `0` for the legacy control run. The experimental path keeps legacy event keys and does not fix their reused-offset collision; normal append and restart parity are tested separately. Compare paired runs before any default activation.

Raid chart checks (run sequentially, not concurrently):

```powershell
.\scripts\start-background-validation.cmd -Mode IngestionBenchmark -TestPath application::damage_meter::tests::raid_chart_read_benchmark -TargetDir target-background-xp-context
.\scripts\start-background-validation.cmd -Mode IngestionBenchmark -TestPath application::runtime::ingestion_benchmark::raid_live_burst_with_chart_reads -TargetDir target-background-xp-context
```

The first compares exact chart and recent-DPS results and read timing on a disposable 300,002-event, 200-fighter encounter (`RAID_CHART_BENCHMARK_JSON`). The second compares an offered 20,000-lines/sec real-log burst from an independent producer with and without concurrent production meter, momentum and global-combat requests (`RAID_LIVE_BURST_JSON`). It verifies the same persisted fighter and damage totals with zero remaining bytes. These tests are backend/read-model measurements, not WebView frame-time or GPU benchmarks; real desktop UI measurements remain an acceptance gate.

Set `ELT_BENCH_GENERATION_WRITER=1` for the raid burst test to exercise the isolated canonical cursor path. The test marks its newly created disposable database canonical, closes and reopens the handle; the installed application still refuses canonical databases. The ordinary mixed ingestion benchmark accepts `ELT_BENCH_DISABLE_METER_SPELL_INDEX=1` to remove only the schema-65 index from its newly created disposable control database; never use this flag to change a production database. Compare with the same fixture and index enabled to isolate the write cost. The optional raid experiment `ELT_BENCH_WEAPON_LOOKUP_INDEX=1` creates a candidate index only in the test fixture; it did not justify a production migration.

The extreme ten-minute workload uses `ELT_BENCH_ROUNDS=142858`, `ELT_BENCH_RATE=5000`, `ELT_BENCH_BATCH_ROUNDS=10`, `ELT_BENCH_ASYNC=1`, `ELT_BENCH_CONTENTION=1`, and `ELT_BENCH_OVERLAP=1`. It writes 3,000,018 lines to a disposable database and reports progress every 30 seconds. Run it alone, not concurrently with compilation or another benchmark. A full 24-hour endurance fixture is substantially larger; estimate free disk capacity before starting it.

For a real desktop raid, enable telemetry on the System page and leave the live Damage page or meter visible. The diagnostic copy includes the last visible combat frame-gap histogram summary for each view (p95 upper bound, max, gaps over 50 ms, supported browser long-task count), plus backend ingest rate, backlog and writer latency. The frame sampler is disabled when telemetry is off; it measures browser scheduling/rendering, not GPU utilization. Copy the summary after the fight, before beginning a different telemetry session.
