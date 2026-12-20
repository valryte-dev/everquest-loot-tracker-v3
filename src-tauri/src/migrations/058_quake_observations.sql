CREATE TABLE IF NOT EXISTS quake_observations (
    server TEXT NOT NULL,
    phase TEXT NOT NULL CHECK (phase IN ('warning', 'start')),
    happened_at INTEGER NOT NULL,
    PRIMARY KEY (server, phase, happened_at)
) WITHOUT ROWID;

INSERT OR IGNORE INTO schema_migrations(version,name) VALUES(58,'quake observations');
