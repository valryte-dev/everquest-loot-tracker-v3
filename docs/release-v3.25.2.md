# EverQuest Loot Tracker v3.25.2

- **Stronger proc attribution:** A nearby melee attack alone no longer proves ownership of a spell effect. Direct proc damage requires corroborating logged damage and a known proc profile; inferred catalog direct damage is no longer added when the log lacks a damage line.
- **Weapon and spell evidence:** Unlogged pure DoT procs require a unique matching weapon snapshot captured within the previous 15 minutes and an instant item-effect spell profile. Stale or later equipment exports and globally unique item-to-proc mappings do not establish ownership.
- **Unattributed spells:** Insufficiently supported effects remain visible as unattributed when a local attack follows, without inflating proc counts or DPS. The training lab explains rejected attribution. Explicit first-person spell casts and item clicks retain their existing tracking.
- **Raid performance:** The 200-fighter, 600,000-hit raid fixture with competing historical work retained exact damage and ended with zero backlog. Meter query p95 was approximately 25 ms. All 562 local tests passed; actual timing varies by machine and workload.

No database migration or automatic history rewrite is required. The stricter rules apply to subsequent ingestion and replays. The previous release remains available as a rollback point.
