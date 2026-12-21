-- The bounded log reader only needs protected/purged intervals whose end
-- can overlap the unread bytes. Index the end, not the start; the old ordered
-- source lookup could walk every earlier encounter in a long-running log.
-- Ordinary unprotected encounters create no entries in the partial index.
CREATE INDEX IF NOT EXISTS idx_protected_damage_ranges_source_end
ON damage_encounters(source_file,last_source_offset,first_source_offset)
WHERE is_protected=1;

CREATE INDEX IF NOT EXISTS idx_purged_damage_ranges_source_end
ON purged_damage_encounter_ranges(source_file,last_source_offset,first_source_offset);

INSERT OR IGNORE INTO schema_migrations(version,name) VALUES(67,'bounded combat suppression range lookup');
