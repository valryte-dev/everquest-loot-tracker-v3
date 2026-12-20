# Log source generation and rotation: next architecture gate

The bounded reader and transaction changes preserve the existing source-file/byte-offset identities. They do not solve replacement of a log at the same path. This is a correctness issue, not merely a throughput optimization.

## Confirmed limitation

- Live and historical cursors identify the physical filename. A shorter file resets the cursor to zero.
- The existing persisted event uniqueness constraints identify rows by the same source filename and byte offset. If a new file reuses those offsets, legitimate new rows can be rejected as duplicates. Conversely, a rotated file under a newly discovered name can duplicate rows originally recorded under the active name.
- Replay and proc evidence expect a real filesystem path in `source_file`. Appending an opaque generation suffix to that column would break those consumers and rollback builds unless all readers understand a new resolver.
- In-memory spell attribution is rollback-safe within a process, but a process restart between a landing and its confirming attack also needs a persisted/reconstructible boundary state.

Two opt-in release regression tests now reproduce these failures using disposable databases on the schema-60 checkpoint:

- `replaced_log_at_same_path_and_size_is_not_the_same_source`: ingest a 50-point hit, rename the file, and create a new same-length file at the original path with a 75-point hit. Expected 125 damage, observed 50 (the new source never advances).
- `restart_between_landing_and_melee_preserves_pending_proc`: commit a spell landing, recreate the tracker from the persisted cursor and append the confirming attack. Expected one proc occurrence, observed zero.

Both remain ignored in ordinary regression runs until their underlying behavior is fixed. They are not throughput failures or regressions introduced by index migrations. Run them individually using the ingestion benchmark launcher and `-TestPath` as documented in [background validation](../background-validation.md).

## Recommended design

1. Introduce an additive `log_sources` registry with an immutable generation identifier, observed physical file identity, character/server, current path, and prior path aliases. Use platform file identity where available; validate it with a bounded content checkpoint and distinguish rename, append, truncation and replacement.
2. Track durable cursor progress by generation. A rename of the same generation does not restart a scan. A genuinely new generation gets its own offset space.
3. Introduce generation-aware event identity in a shadow model first. Compare old/new cursor and event results, including duplicate boundaries and historical/live overlap. Preserve the original path and raw line for evidence and replay, and route evidence access through the registry.
4. Persist or reconstruct the small pending spell/loot-context state at a committed boundary. Avoid copying the compiled spell catalog or retaining arbitrary lines in memory.
5. Only after exact parity, decide how to reconcile legacy uniqueness constraints with new-generation events. This needs an explicit migration and rollback compatibility decision: older builds cannot read a new generation correctly if a synthetic key has replaced a physical path, and retaining the old unique indexes prevents two generations using the same offset.

## Required verification before activation

- Rename while actively ingesting; same-generation aliases; split files discovered in either order.
- File truncation and same-size replacement, restart between proc landing and attack, and partial CRLF/UTF-8 records.
- Historical/live overlap with reused offsets; no lost or duplicated loot, damage, timers, XP, map or CH activity.
- Existing replay/proc evidence and protected/purged encounter behavior.
- Old/new application builds against a **copied** database, including a verified ability to recover to the pre-migration checkpoint.

Do not rebuild legacy tables or reinterpret source paths in the primary database until the migration/rollback policy is approved. A unified ingestion coordinator should be considered after generation identity and replay parity are established; it is not a prerequisite for the bounded throughput improvements already implemented.

## Approved shadow-first implementation (2026-12-20)

The user approved this direction on the condition that performance is not impacted. The rollback checkpoint is `pre-log-source-identity-2026-12-20` (`0ab206d`). Migration 61 creates only the live-generation shadow registry and path aliases; all legacy paths, event identities, unique indexes and scanner cursors remain authoritative. Enable the experimental mode with `ELT_LOG_SOURCE_SHADOW=1` **before process launch**. Default operation does not perform the shadow reads/writes and remains on the measured legacy ingestion path.

The first implementation uses volume/file index/creation time on Windows and device/inode on Unix, queried from the same open file handle as ingestion. A SHA-256 checkpoint covers up to 256 bytes at the beginning and 256 bytes immediately preceding the committed offset. The next checkpoint normally hashes the actual bytes already in the bounded parsed buffer, avoiding another disk read and representing exactly the committed data. This detects observed replacement, truncation and ordinary truncate/regrow without hashing the whole file. It cannot guarantee detection of arbitrary in-place modifications outside those windows or a complete truncate/regrow with identical sampled bytes. Existing cursor progress is explicitly marked as an unverified bootstrap when a physical file is first encountered. One generation row and its aliases are reused across batches; the shadow cursor advances atomically with existing event writes only when the legacy start agrees. A mismatch records evidence without advancing the shadow cursor or rewriting the legacy path.

The same transaction stores a versioned, typed live attribution checkpoint and last-mob context. Rehydration occurs only upon matching generation and committed offset, not from arbitrary old history; the compiled spell catalog is not serialized. This repairs the proc-boundary restart in shadow mode but is not an event-key cutover. Historical and XP/death/damage scanner generation cursors, normalized event identity/coverage comparison, evidence resolution for rotated records, and rollback-copy validation are subsequent gates. The registry does not generate shadow copies of every event; range progress is compared first, to keep storage/write amplification low. A full new-generation event cannot yet be persisted under a reused legacy offset.

The optimized paired release-profile tests sustained the same 5,001.6 lines/sec with and without shadow observation, and p95/p99 were 40.4/66.3 ms enabled versus 45.6/67.2 ms disabled. Every event oracle passed; the generation cursor agreed exactly and no mismatches occurred in ordinary append traffic. The [full measurements](source-identity-benchmark-2026-12-20.json) include the initial slower implementation which prompted the buffered hashing optimization. The registry remains off by default while full compatibility work is unfinished; longer and actual UI loads still need verification. A sustained throughput or latency regression, failed persisted oracle, or unexplained mismatch blocks activation.

## Historical generation cursors (schema 62)

The four independent legacy scanners now compare progress with normalized `log_source_scanner_cursors` keyed by `(source_id, scanner)`. Physical identity is resolved once per bounded transaction and validated at the greater of the live and historical verified offsets. The historical high water is held separately in `log_source_scan_state`, so live commits do not add a second row write. A history-first observation does not initialize the live cursor until the live reader actually observes that generation. Legacy bootstrap is allowed solely for a first, non-reused path; previous schema-61 rows are adopted conservatively without historical bootstrap permission. Reused paths and renamed aliases with a differing legacy cursor record a disagreement without advancing shadow progress. Explicit user-requested scanner rewinds reset the selected derived cursor, leaving file generation verification and other consumers intact.

The metadata-only directory plan also observes current-size historical cursors in shadow mode, using one generation check for all current consumers on a path. Ordinary mode preserves the existing size gate. During scans, fingerprints normally use a bounded prefix and trailing sample from complete records already read by the parser, with a bounded handle read for short or oversized records. Existing transactions include the scanner shadow cursor and fingerprint. This is coverage comparison, not a replacement for the persisted event uniqueness keys; a detected mismatch is not a repair of the underlying legacy event records.

## Read-only evidence resolution

Proc evidence and saved encounter captures share an on-demand resolver. It uses exact retained raw lines where available or the recorded timestamp and target at the original byte offset. Known aliases are bounded to 128 candidates per source; the actual opened handle must match the registered physical identity and verified fingerprint. The resolver returns that same handle for capture, so a path cannot change between validation and reopening. Multiple matching generations are treated as ambiguous. Unregistered legacy sources are checked at their original path against the available anchor. When a source cannot be verified or required proc offsets are missing, retained-event evidence is used instead. There is no ingestion-path query, new data rewrite, or change to saved replay format. Evidence capture uses the shared bounded complete-record reader, including for malformed oversized lines. This does not establish generation ownership for every preexisting event row: identical matching anchors, unobserved aliases, or changes outside bounded fingerprint windows may still preclude a conclusive association.
