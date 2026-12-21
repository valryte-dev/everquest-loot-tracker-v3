-- A source writer's identity model belongs to the database, not the process.
-- Migration never changes an existing mode and never activates canonical writes.
CREATE TABLE IF NOT EXISTS log_source_identity_mode (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    mode TEXT NOT NULL CHECK(mode IN ('legacy','canonical'))
);
INSERT OR IGNORE INTO log_source_identity_mode(singleton,mode) VALUES(1,'legacy');
INSERT OR IGNORE INTO schema_migrations(version,name) VALUES(66,'persistent log source identity mode');
