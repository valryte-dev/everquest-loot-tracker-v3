-- An immutable proposed storage namespace per generation. No event table is
-- changed here. Ambiguous migrated aliases get a conservative opaque key.
CREATE TABLE IF NOT EXISTS log_source_event_keys (
    source_id INTEGER PRIMARY KEY REFERENCES log_sources(id),
    event_key TEXT NOT NULL UNIQUE,
    key_mismatch_count INTEGER NOT NULL DEFAULT 0 CHECK(key_mismatch_count>=0)
);
WITH sole_alias AS (
    SELECT source_id,MIN(path) AS path FROM log_source_aliases GROUP BY source_id HAVING COUNT(*)=1
), unique_path AS (
    SELECT path FROM log_source_aliases GROUP BY path HAVING COUNT(*)=1
)
INSERT OR IGNORE INTO log_source_event_keys(source_id,event_key)
SELECT g.id,CASE WHEN u.path IS NOT NULL AND u.path NOT LIKE 'log-source://%'
    THEN u.path ELSE 'log-source://' || g.id END
FROM log_sources g LEFT JOIN sole_alias a ON a.source_id=g.id
LEFT JOIN unique_path u ON u.path=a.path;
INSERT OR IGNORE INTO schema_migrations(version,name) VALUES(63,'proposed generation event keys');
