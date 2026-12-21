-- Seek directly to the previous fight for one target in one immutable log
-- namespace; do not scan every historical encounter when replaying a spell.
CREATE INDEX IF NOT EXISTS idx_damage_encounters_source_target_start
ON damage_encounters(source_file, character_name COLLATE NOCASE,
    mob_name COLLATE NOCASE, first_source_offset DESC);

-- Keep historical spell attribution independent of the live reader's state.
CREATE TABLE IF NOT EXISTS log_source_damage_boundaries (
    source_id INTEGER PRIMARY KEY REFERENCES log_sources(id),
    byte_offset INTEGER NOT NULL CHECK(byte_offset>=0),
    boundary_state TEXT NOT NULL
);
INSERT OR IGNORE INTO schema_migrations(version,name)
VALUES(64,'generation replay boundaries');
