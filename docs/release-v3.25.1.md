# EverQuest Loot Tracker v3.25.1

- **Direct spell damage:** First-person casts such as Call of Flame and Calefaction now recognize actual non-melee damage logged immediately before the matching spell landing message. Partial resists use the observed damage, while full resists and interruptions do not generate damage. Already counted damage is attributed without duplicating it or counting the cast as a proc.
- **Top Direct Spells:** The live fight, expanded fight meter, fight details and training replay show direct spell totals, confirmed hit counts and average damage by spell and caster, separate from proc and inferred DoT damage. The ultra-compact meter remains unchanged.
- **Raid performance:** Spell rankings refresh independently of the high-frequency melee chart updates. No new database write or schema migration is required. A synthetic 200-fighter raid with 600,000 hits offered at 20,000 lines/sec and competing historical work retained every hit, ending with zero backlog. Backend damage meter, momentum and global chart query p95 were approximately 24, 23 and 27 ms respectively; actual timing varies by machine and workload.

Existing encounter records are not automatically rebuilt. This release does not enable inferred spell attribution for other players or change the existing database retention policy.
