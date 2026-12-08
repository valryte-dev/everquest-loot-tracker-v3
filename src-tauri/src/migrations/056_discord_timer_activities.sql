CREATE TABLE IF NOT EXISTS discord_timer_activities (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    activity_id TEXT NOT NULL UNIQUE,
    happened_at TEXT NOT NULL,
    mob_name TEXT NOT NULL,
    nickname TEXT NOT NULL,
    zone_name TEXT,
    author_name TEXT NOT NULL,
    guild_id TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    action TEXT NOT NULL,
    raw_json TEXT NOT NULL,
    imported_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_discord_timer_activities_mob_time
ON discord_timer_activities(mob_name COLLATE NOCASE, happened_at DESC);

INSERT OR IGNORE INTO schema_migrations(version,name)
VALUES(56,'discord timer activities');
