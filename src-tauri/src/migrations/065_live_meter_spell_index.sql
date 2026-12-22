-- Only direct-spell candidate records need this read index. Ordinary melee,
-- synthetic DoT ticks and synthetic proc damage do not add entries.
CREATE INDEX IF NOT EXISTS idx_damage_events_meter_direct_spell
ON damage_events(encounter_id, attacker_name COLLATE NOCASE, damage)
WHERE damage_type='spell'
    AND lower(substr(source_file,1,6))<>'dot://'
    AND lower(substr(source_file,1,7))<>'proc://';

INSERT OR IGNORE INTO schema_migrations(version,name)
VALUES(65,'live meter direct spell lookup');
