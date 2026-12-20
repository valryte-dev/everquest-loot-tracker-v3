-- Each inferred DoT tick checks whether the application belongs to a proc.
-- Without this index a non-proc tick scans the full growing occurrence table.
CREATE INDEX IF NOT EXISTS idx_proc_occurrences_dot_application
ON proc_occurrences(dot_application_id)
WHERE dot_application_id IS NOT NULL;

INSERT OR IGNORE INTO schema_migrations(version,name)
VALUES(59,'indexed proc application lookup');
