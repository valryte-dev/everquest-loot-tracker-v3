-- Historical scanners share the physical generation, but retain independent progress.
-- A separate historical high-water fingerprint keeps live commits at one row update.
CREATE TABLE IF NOT EXISTS log_source_scan_state (
    source_id INTEGER PRIMARY KEY REFERENCES log_sources(id),
    verified_offset INTEGER NOT NULL DEFAULT 0 CHECK(verified_offset>=0),
    checkpoint BLOB NOT NULL,
    bootstrap_allowed INTEGER NOT NULL DEFAULT 0 CHECK(bootstrap_allowed IN (0,1)),
    live_initialized INTEGER NOT NULL DEFAULT 1 CHECK(live_initialized IN (0,1))
);
INSERT OR IGNORE INTO log_source_scan_state(source_id,checkpoint)
SELECT id,X'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855' FROM log_sources;
CREATE TABLE IF NOT EXISTS log_source_scanner_cursors (
    source_id INTEGER NOT NULL REFERENCES log_sources(id),
    scanner TEXT NOT NULL CHECK(scanner IN ('history','experience','deaths','damage')),
    bootstrap_offset INTEGER NOT NULL CHECK(bootstrap_offset>=0),
    byte_offset INTEGER NOT NULL CHECK(byte_offset>=bootstrap_offset),
    mismatch_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(source_id,scanner)
);
INSERT OR IGNORE INTO schema_migrations(version,name) VALUES(62,'historical log source shadows');
