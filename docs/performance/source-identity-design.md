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
