CREATE TABLE IF NOT EXISTS timer_sync_outbox (
    event_id TEXT PRIMARY KEY,
    event_kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    sent_at TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT
);

CREATE INDEX IF NOT EXISTS idx_timer_sync_outbox_pending
ON timer_sync_outbox(sent_at, created_at);

INSERT OR IGNORE INTO schema_migrations(version, name)
VALUES(57, 'timer sync outbox');
