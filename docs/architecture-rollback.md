# Architecture refactor checkpoints and rollback

The architecture work was delivered as additive, independently tagged checkpoints. No legacy loot, split, compound, history, inventory, combat, or market tables were removed. Schema 30 only adds `combat_spell_activity`; older builds ignore this table, so code rollback remains non-destructive.

## Checkpoints

| Tag | Purpose |
| --- | --- |
| `pre-proc-metrics-2026-09-06` | Verified v3.16.0 DoT-training baseline before proc persistence, direct-damage catalog enrichment, and combat-meter changes |
| `pre-dot-damage-tracking-2026-09-06` | Clean v3.16.0 baseline before spell classification and inferred DoT combat tracking |
| `dot-damage-tracking-2026-09-06` | Verified implementation checkpoint after additive schema, parser, runtime, UI, and tests |
| `pre-dot-training-page-2026-09-06` | Verified DoT implementation immediately before the isolated parser training workspace |
| `dot-training-page-2026-09-06` | Verified isolated DoT Training Lab implementation and production-parser simulation tests |
| `pre-architecture-refactor-2026-09-06` | Known-good baseline before the refactor |
| `architecture-phase-1-scoped-refresh` | True page-scoped database reads and coalesced frontend refreshes |
| `architecture-phase-2-ingestion` | Durable Planner upload queue and transactional log batches |
| `architecture-phase-3-damage` | Incremental damage summaries, resumable backfill, and stale encounter repair |
| `architecture-phase-4-items` | Canonical item IDs and shared market-value resolution |
| `architecture-phase-5-6-models` | Additive compound snapshots and unified split lifecycle snapshots |
| `architecture-phase-7-contracts` | Typed frontend contracts and safe online database backup/restore |
| database-management-preview | Read-only database statistics and cleanup previews |
| pre-folder-reconcile-lock-fix-2026-09-06 | Rollback point before startup writer sequencing and runtime transaction coordination |
| `pre-normalized-proc-catalog-2026-09-11` | Verified baseline immediately before the canonical 340-row item-to-proc catalog and broader direct-damage classification |
| `pre-spam-ingestion-2026-11-01` | Baseline before metadata-gated backlog reconciliation, slower safety sweeps, detached-meter refresh coalescing, and pausing observed-player proc inference |
| `pre-high-throughput-ingestion-2026-12-20` | Baseline including unreleased features, before high-throughput ingestion telemetry and benchmarking (52d9ae6). |
| `pre-log-source-identity-2026-12-20` | Verified schema-60 throughput baseline before shadow source identity and restart state (`0ab206d`). |
| `pre-log-scanner-shadow-2026-12-20` | Verified schema-61 live-generation shadow and restart-state baseline (`aa63a02`). |
| `pre-generation-writer-compatibility-2026-12-20` | Schema-63 proposed immutable keys and evidence resolver; no generation-aware production writes (`88b2f00`). |
| `pre-canonical-history-reader-2026-12-20` | Verified fixture-only canonical live transaction before historical reader changes (`0b89d3c`). |
| `pre-raid-chart-read-optimization-2026-12-20` | Schema-64 single-generation-cursor and copied fixture recovery checkpoint before live raid read-model work (`a0ea971`). |
| `raid-chart-performance-verified-2026-12-20` | Verified schema-65 baseline before the compact shell combat request and metadata-only source coverage report (`9e319c6`). |
| `pre-persistent-source-mode-2026-12-20` | Verified compact combat shell and source coverage baseline before the persistent database-scoped writer mode (`9f86abe`). |
| `pre-suppression-range-optimization-2026-12-20` | Schema-66 persistent fixture mode and restore guard; extreme mixed-stress baseline before indexed suppression ranges (`70cbbf0`). |

## High-throughput ingestion branch checkpoints (2026-12-20)

Schema 66 adds only the singleton source identity mode with the default `legacy`. A normal database migrated by this build therefore retains the existing event identity and remains readable by the schema-65 checkpoint. Canonical mode is still fixture-only. Do not launch any pre-compatibility executable against a database that has been marked canonical and ingested opaque keys; use the verified legacy backup or a future compatible offline recovery build.

Schema 67 adds only two range-end indexes, one limited to protected encounters and one on purged ranges. The protected and purged rows, original uniqueness constraints, and retention behavior remain unchanged. The schema-66 code can continue to read the database in legacy mode, ignoring the added indexes. Do not drop the indexes while running the schema-67 query path.

The December 21 chart-priority scheduling policy requires no database schema change. Set `ELT_CHART_READ_PRIORITY=0` before restarting the current executable to restore the prior writer scheduling policy. It does not change the committed cursor, combat event identity, or retention. Full combat chart and bar reads are prioritized over background history/summary work; a saturated live writer is not deliberately paused because chart freshness depends on its committed frontier.

The initial changes preserve schema 58; subsequent migrations 59 and 60 only add indexes. No data rewrites or retention changes are required. Reverting application code does not revert or delete user records. A confirmed proc can now link its `proc_occurrences.damage_event_id` to an existing original damage event instead of a synthetic `proc://` row. The old build can still read the damage amount and proc summary, but the old detailed source label does not recognize that linked original event as a proc.

| Commit | Purpose |
| --- | --- |
| `af65b7e` | Opt-in telemetry and baseline replay harness |
| `ae3dc74` | Rollback-safe live attribution and proc damage reconciliation |
| `e14e1cf` | Bounded live commits and independent watcher pending work |
| `c8414ca` | Bounded historical transactions and duplicate replay protection |
| `8f9875d` | Compact live meter snapshots and coalesced chart requests |
| `b831502` | Shared parsed envelopes, prepared statements, coordinated service writes |
| `a4424bd` | Session-local diagnostics UI and measured stress results; standalone Windows build verified |
| `b3519bb` | Schema 59 partial index for inferred DoT proc membership |

See [performance progress](performance/implementation-progress.md) for validation and [source identity design](performance/source-identity-design.md) for the remaining generation/rotation compatibility gate.

Schema 59 adds only a partial index on `proc_occurrences(dot_application_id)` for the per-DoT-tick proc membership query. It does not rewrite or remove any record. Older builds can read the same database and safely ignore the new index; keep it in place on code rollback.

Schema 60 adds only a partial index on active DoT applications, keyed by source file, case-insensitive target name and source offset. This bounds target closure to the active subset without rewriting records. Older builds can safely ignore the index and it may remain on code rollback.

Schema 61 adds only `log_sources` and `log_source_aliases` for opt-in live generation comparison and committed attribution context. Existing source paths, offsets and event keys remain the authoritative storage. Leave the tables in place when rolling application code back; older builds ignore them. Unset `ELT_LOG_SOURCE_SHADOW` (or set it to `0`) before starting the current executable to disable experimental runtime observation. This is not a migration of existing combat/loot records or a generation-aware event cutover.

Schema 62 adds `log_source_scan_state` and `log_source_scanner_cursors`; it seeds the first only from previously observed shadow generations. All four existing historical cursors and their event tables are unchanged. Historical and live fingerprints share the physical generation, but only the historical high water is stored in the new state table so live commits retain one shadow row update. Older code ignores the new tables; a later upgrade can conservatively adopt a generation created by schema-61 code during rollback. The explicit XP and damage rebuild operations rewind their derived shadow cursors with the corresponding legacy cursor reset. Leave both new tables in place for code rollback. The opt-in flag is unchanged.

Schema 63 adds only `log_source_event_keys`, an immutable proposed namespace per generation. Existing single, unambiguous aliases can retain their pathname as the proposed key; ambiguous or reused paths obtain a `log-source://<id>` proposal. This table changes neither the existing event rows nor their unique indexes. The watcher and historical scanners still write the legacy pathname, and observation records disagreement if either the proposed key or the offset differs. Older builds ignore the new table. No user database cutover or rollback compatibility exception has been implemented.

Schema 64 adds a bounded replay-range lookup index and a separate historical spell boundary table. The canonical generation-aware writer is still fixture-only. Schema 65 adds a covering partial index on direct-spell candidate rows for the live meter; ordinary melee and synthetic proc/DoT records are excluded. No records are rewritten or deleted. Leave the new index and derived boundaries in place when reverting to the prior legacy-mode executable. The new bounded chart IPC contract is bundled with its matching frontend, and raw historical detail remains unchanged. See [performance progress](performance/implementation-progress.md) for the measured 200-fighter raid query and burst checks. A pre-compatibility executable is still not safe against a database that has actually accepted opaque event keys; no production activation has been performed.

## Combat schema compatibility

Schema 31 adds the derived `combat_pet_evidence` table used to classify multi-word and otherwise-unowned pets as separate outgoing fighters. It contains no user-authored data and is rebuilt by a Damage Tracker rescan. Builds before schema 31 ignore this additive table.

Schema 32 adds `item_proc_spells`. It is reference data bundled from the Project 1999 Weapon Procs table and reconciled to nullable `master_items.item_id` values. It does not replace or mutate loot, inventory, split, encounter, or damage records. Builds before schema 32 ignore it. The separate `spell-info.db` cache advances its derived combat classifier to version 3 and can be safely rebuilt from the wiki catalog if needed.

Schema 33 adds `quest_catalog_entries` and `quest_catalog_components`. Both are rebuildable reference tables sourced from the reviewed, bundled Project 1999 quest snapshot. Loot, inventories, splits, combat records, and the master item catalog are not replaced or deleted. Components and rewards retain captured names and use nullable canonical `master_items.item_id` references. To roll back the feature code, use tag `pre-quest-item-catalog-2026-09-11`; older builds safely ignore the two new tables.

Schema 37 adds `character_profiles` for durable per-character race, class, gender, and optional manual level overrides. Existing character-model settings are copied forward when available. Parsed level history remains unchanged and is preferred whenever no manual override exists. Older builds ignore this additive table and continue to read their existing settings.

Schema 42 adds `experience_backfill_cursors`, an additive cursor table used only by the XP-message backfill. The backfill scans bounded log ranges and inserts `experience_gain_events` idempotently by source file and byte offset; it does not reset or replay the general history, combat, loot, or group cursors. Older builds ignore the cursor table and existing XP records remain readable.

Schema 44 enriches only bundled spawn-timer catalog rows with reviewed wiki variance and cumulative-skip metadata. It does not alter kill history. Rows that users saved or imported are excluded by provenance, and older builds continue to read the same table while ignoring the new JSON semantics.

Schema 45 adds the nullable `last_known_spawn_at` column to the spawn-timer catalog. It is a manual schedule anchor only: no kill-history rows are synthesized or changed. Older builds ignore the column; rolling application code back leaves the saved timestamp available for a newer build.

Schema 46 only fills missing `zone_name` values on the original bundled/wiki spawn-timer rows. It does not touch manually saved or JSON-imported overrides, kill history, or active timer state. Rolling back the application leaves the improved reference metadata intact and readable by older builds.

Schema 52 adds only a partial index over active damage encounters for the live parser's highest-frequency lookup. It does not alter combat rows or parser output. Older builds safely ignore the index, and it may be dropped without losing data if rollback profiling requires it.

Schema 55 adds only supporting indexes for live spell attribution, recent encounter reads, and active DoT reads on large databases. It does not rewrite combat history or change parser output. Older builds safely ignore these indexes; rolling back the code leaves them as harmless query accelerators.

Schema 58 adds server-scoped quake observations without modifying kill, zone, or combat records. The bot's shared document adds an optional last-quake dictionary. Older versions ignore this data; leave the new table and shared document in place when rolling back.
## CH replay compatibility

CH encounter replay is additive and does not change the SQLite schema. Portable `.eqch.json` files live in the `ch-chain-replays` application-data directory. Rolling back the application leaves those files untouched; older builds ignore them. Copy that directory before removing or editing replay files manually.

## Character model pack compatibility

Character model packs are additive filesystem assets and do not change the SQLite schema. The active path and display metadata use ordinary `app_settings` keys. Rolling back to a build without the viewer leaves downloaded packs untouched and older builds ignore those settings. To disable the feature without changing versions, use **Disconnect** on the System page; it preserves the pack and restores the online viewer fallback.

## Safest rollback workflow

Do not rewrite the current branch or delete the current database. Create a recovery branch at the desired checkpoint:

```powershell
git switch -c recovery/architecture-phase-3 architecture-phase-3-damage
```

Build and test that branch against a copy of the database first. The migrations are additive, so older checkpoints ignore the newer shadow tables. Compound and split legacy storage remains intact for this purpose.

To return to current work:

```powershell
git switch main
```

## Data recovery

The System page database backup now uses SQLite's online backup API. Restore validates the selected database, creates a timestamped `loot-tracker-pre-restore-*.db` recovery backup of the current database, and only then restores the selected file.

Keep the recovery backup until the restored app has been verified. Application logs are not automatically deleted; retention remains opt-in so diagnostic history is never removed unexpectedly.

## Verification before changing checkpoints

1. Close the running app.
2. Back up the database from the System page.
3. Create a recovery branch from the desired tag.
4. Build the branch and launch it against a copied database.
5. Verify live loot, character switching, imports, splits, compounds, and live damage before using it with the primary database.
# Schema 54: map tracking

Migration 54 only adds `character_map_state`. Rolling the feature back is safe after removing the Map route, `map_snapshot` command, and location persistence hook. The table may remain unused without affecting older behavior; if a full data rollback is required, back up the database and drop only `character_map_state`, then remove migration version 54.

## Portrait Studio compatibility

Checkpoint `pre-portrait-studio-2026-11-09` captures the complete pre-feature worktree. Portrait Studio is additive and does not change the SQLite schema. Versioned project JSON files live in the `portrait-projects` application-data directory; provider credentials live separately in the operating-system credential vault. Older builds ignore both. Rolling back does not change character profiles, inventory snapshots, model packs, combat data, or downloaded portrait images.

## Schema 68: bounded live combat projection

Checkpoint `pre-in-memory-combat-model-2026-12-21` captures the chart-first scheduler and previous SQL-only chart paths. Migration 68 adds an initially empty `live_chart_revisions` table with three invalidation triggers; it does not rewrite existing combat rows, rebuild an index, or change cursor formats. Normal event inserts do not write this table. Corrections and reopening of fights invalidate cached data in the same transaction. The cache is process-local and contains only committed data.

Set `ELT_LIVE_COMBAT_MODEL=0` before starting the application to use the SQL-only projections without rolling back the executable or database. In a binary rollback, older code can ignore the additive table; preserve the database and its backup. Do not drop the derived revision table while a cache-enabled app is running. The normal restart and copied-database verification procedure above still applies.
