-- Additive generation registry. Legacy source paths, offsets and event uniqueness remain authoritative.
CREATE TABLE IF NOT EXISTS log_sources (
    id INTEGER PRIMARY KEY,
    physical_key TEXT NOT NULL,
    character_name TEXT NOT NULL COLLATE NOCASE,
    server_name TEXT NOT NULL,
    bootstrap_offset INTEGER NOT NULL CHECK(bootstrap_offset>=0),
    live_offset INTEGER NOT NULL CHECK(live_offset>=bootstrap_offset),
    checkpoint BLOB NOT NULL,
    boundary_state TEXT,
    last_mob TEXT,
    mismatch_count INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_log_sources_physical ON log_sources(physical_key,id DESC);
CREATE TABLE IF NOT EXISTS log_source_aliases (
    source_id INTEGER NOT NULL REFERENCES log_sources(id),
    path TEXT NOT NULL,
    PRIMARY KEY(source_id,path)
);
CREATE INDEX IF NOT EXISTS idx_log_source_aliases_path ON log_source_aliases(path);
INSERT OR IGNORE INTO schema_migrations(version,name) VALUES(61,'shadow log source generations');
