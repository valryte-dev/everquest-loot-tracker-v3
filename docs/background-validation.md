# Background validation

Local verification must not interfere with normal use of the workstation. Launch it with:

```powershell
.\scripts\start-background-validation.cmd -Mode Full
```

The command returns immediately with a process ID plus temporary stdout, stderr, and result-file paths. Check the result JSON or tail the logs to monitor progress.

## Modes

- `Frontend`: frontend tests followed by the TypeScript/Vite production build.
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
- Cargo, Rayon, Go/esbuild, and Vitest limited to two workers or threads;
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

`ELT_BENCH_OVERLAP=1` selects the previously failing spell/proc overlap scenario. Its unchanged damage oracle now passes. `ELT_BENCH_ASYNC=1` runs an independent paced producer with append-completion markers and a consumer using the production bounded transaction. Marker latency is measured until the corresponding byte offset commits; it is not a per-line or filesystem-notification latency measurement. See [initial audit](performance/ingestion-audit.md) for the original baseline and [implementation progress](performance/implementation-progress.md) for subsequent results.
