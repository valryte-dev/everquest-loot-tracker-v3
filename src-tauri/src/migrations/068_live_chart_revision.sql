-- Only the derived live read model uses this marker. Ordinary inserts do not
-- touch it. Corrections invalidate a cached active encounter in the SAME
-- transaction as the changed event; older releases ignore this sparse table.
CREATE TABLE IF NOT EXISTS live_chart_revisions(
    encounter_id INTEGER PRIMARY KEY REFERENCES damage_encounters(id) ON DELETE CASCADE,
    revision INTEGER NOT NULL DEFAULT 0
);

CREATE TRIGGER IF NOT EXISTS trg_live_chart_event_update
AFTER UPDATE OF encounter_id,happened_at,attacker_name,damage,weapon_loadout_id ON damage_events
WHEN OLD.encounter_id IS NOT NEW.encounter_id
  OR OLD.happened_at IS NOT NEW.happened_at
  OR OLD.attacker_name COLLATE BINARY IS NOT NEW.attacker_name COLLATE BINARY
  OR OLD.damage IS NOT NEW.damage
  OR OLD.weapon_loadout_id IS NOT NEW.weapon_loadout_id
BEGIN
    INSERT INTO live_chart_revisions(encounter_id,revision)
    SELECT id,1 FROM damage_encounters
    WHERE id IN (OLD.encounter_id,NEW.encounter_id) AND outcome='active'
    ON CONFLICT(encounter_id) DO UPDATE SET revision=live_chart_revisions.revision+1;
END;

CREATE TRIGGER IF NOT EXISTS trg_live_chart_event_delete
AFTER DELETE ON damage_events
WHEN EXISTS(SELECT 1 FROM damage_encounters WHERE id=OLD.encounter_id AND outcome='active')
BEGIN
    INSERT INTO live_chart_revisions(encounter_id,revision) VALUES(OLD.encounter_id,1)
    ON CONFLICT(encounter_id) DO UPDATE SET revision=live_chart_revisions.revision+1;
END;

CREATE TRIGGER IF NOT EXISTS trg_live_chart_encounter_reopen
AFTER UPDATE OF outcome ON damage_encounters
WHEN OLD.outcome<>'active' AND NEW.outcome='active'
BEGIN
    INSERT INTO live_chart_revisions(encounter_id,revision) VALUES(NEW.id,1)
    ON CONFLICT(encounter_id) DO UPDATE SET revision=live_chart_revisions.revision+1;
END;

INSERT OR IGNORE INTO schema_migrations(version,name) VALUES(68,'transactional live chart revision');
