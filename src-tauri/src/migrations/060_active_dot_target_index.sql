-- Close the current target's active effects without visiting its historical offsets.
CREATE INDEX IF NOT EXISTS idx_dot_applications_live_target
ON dot_applications(source_file, target_name COLLATE NOCASE, source_offset)
WHERE status='active';

INSERT OR IGNORE INTO schema_migrations(version,name)
VALUES(60,'active dot target lookup');
