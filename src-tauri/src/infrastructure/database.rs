use super::chart_read_priority::{ChartPriorityStats, ChartReadLease, ChartReadPriority};
use rusqlite::{Connection, OpenFlags};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, TryLockError},
};
use thiserror::Error;

const COMPATIBILITY_SCHEMA: &str = include_str!("../migrations/000_v2_compatibility.sql");
const V3_MIGRATION: &str = include_str!("../migrations/001_v3_foundation.sql");
const FEATURE_PARITY_MIGRATION: &str = include_str!("../migrations/002_feature_parity.sql");
const MASTER_ITEMS_MIGRATION: &str = include_str!("../migrations/003_master_items.sql");
const MERCHANT_MODE_MIGRATION: &str = include_str!("../migrations/004_merchant_mode.sql");
const TRACKED_LOOT_MIGRATION: &str = include_str!("../migrations/005_tracked_loot.sql");
const LINKED_LOOT_MIGRATION: &str = include_str!("../migrations/006_linked_loot.sql");
const LINKED_LOOT_CATALOG_MIGRATION: &str =
    include_str!("../migrations/007_linked_loot_catalog.sql");
const SPLIT_PAYOUT_PHASES_MIGRATION: &str =
    include_str!("../migrations/008_split_payout_phases.sql");
const INDIVIDUAL_SPLIT_PAYOUTS_MIGRATION: &str =
    include_str!("../migrations/009_individual_split_payouts.sql");
const UNIFIED_ITEM_VALUES_MIGRATION: &str =
    include_str!("../migrations/010_unified_item_values.sql");
const ACTIVITY_HISTORY_MIGRATION: &str = include_str!("../migrations/011_activity_history.sql");
const LEVEL_HISTORY_MIGRATION: &str = include_str!("../migrations/012_level_history.sql");
const LIVE_LOG_CURSORS_MIGRATION: &str = include_str!("../migrations/013_live_log_cursors.sql");
const DEATH_REPORTS_MIGRATION: &str = include_str!("../migrations/014_death_reports.sql");
const DAMAGE_TRACKER_MIGRATION: &str = include_str!("../migrations/015_damage_tracker.sql");
const WEAPON_LOADOUTS_MIGRATION: &str = include_str!("../migrations/016_weapon_loadouts.sql");
const DAMAGE_ATTACKERS_MIGRATION: &str = include_str!("../migrations/017_damage_attackers.sql");
const INCOMING_DAMAGE_MIGRATION: &str = include_str!("../migrations/018_incoming_damage.sql");
const CLERIC_HEAL_CALLS_MIGRATION: &str = include_str!("../migrations/019_cleric_heal_calls.sql");
const GUILD_ONLY_CLERIC_HEAL_CALLS_MIGRATION: &str =
    include_str!("../migrations/020_guild_only_cleric_heal_calls.sql");
const EXPORT_IMPORT_STATE_MIGRATION: &str =
    include_str!("../migrations/021_export_import_state.sql");
const PLANNER_UPLOAD_JOBS_MIGRATION: &str =
    include_str!("../migrations/022_planner_upload_jobs.sql");
const DAMAGE_SUMMARIES_MIGRATION: &str = include_str!("../migrations/023_damage_summaries.sql");
const CANONICAL_ITEM_IDS_MIGRATION: &str = include_str!("../migrations/024_canonical_item_ids.sql");
const NORMALIZED_COMPOUNDS_MIGRATION: &str =
    include_str!("../migrations/025_normalized_compounds.sql");
const SPLIT_LIFECYCLE_MIGRATION: &str = include_str!("../migrations/026_split_lifecycle.sql");
const DOT_DAMAGE_TRACKING_MIGRATION: &str =
    include_str!("../migrations/027_dot_damage_tracking.sql");
const REPAIR_DOT_EVENT_TIMESTAMPS_MIGRATION: &str =
    include_str!("../migrations/028_repair_dot_event_timestamps.sql");
const PROC_DAMAGE_METRICS_MIGRATION: &str =
    include_str!("../migrations/029_proc_damage_metrics.sql");
const COMBAT_SPELL_ACTIVITY_MIGRATION: &str =
    include_str!("../migrations/030_combat_spell_activity.sql");
const COMBAT_PET_EVIDENCE_MIGRATION: &str =
    include_str!("../migrations/031_combat_pet_evidence.sql");
const ITEM_PROC_CATALOG_MIGRATION: &str = include_str!("../migrations/032_item_proc_catalog.sql");
const QUEST_ITEM_CATALOG_MIGRATION: &str = include_str!("../migrations/033_quest_item_catalog.sql");
const PROTECTED_COMBAT_FIGHTS_MIGRATION: &str =
    include_str!("../migrations/034_protected_combat_fights.sql");
const DAMAGE_ATTACK_TYPE_SUMMARIES_MIGRATION: &str =
    include_str!("../migrations/035_damage_attack_type_summaries.sql");
const GUILD_SLOW_CALLS_MIGRATION: &str = include_str!("../migrations/036_guild_slow_calls.sql");
const CHARACTER_PROFILES_MIGRATION: &str = include_str!("../migrations/037_character_profiles.sql");
const SPELL_RESEARCH_CATALOG_MIGRATION: &str =
    include_str!("../migrations/038_spell_research_catalog.sql");
const EXPERIENCE_TRACKING_MIGRATION: &str =
    include_str!("../migrations/039_experience_tracking.sql");
const EXPERIENCE_CONTEXT_MIGRATION: &str = include_str!("../migrations/040_experience_context.sql");
const EXPERIENCE_NUMERIC_CALIBRATION_MIGRATION: &str =
    include_str!("../migrations/041_experience_numeric_calibration.sql");
const EXPERIENCE_MESSAGE_BACKFILL_MIGRATION: &str =
    include_str!("../migrations/042_experience_message_backfill.sql");
const SPAWN_TIMER_OVERRIDES_MIGRATION: &str =
    include_str!("../migrations/043_spawn_timer_overrides.sql");
const SPAWN_TIMER_WINDOWS_MIGRATION: &str =
    include_str!("../migrations/044_spawn_timer_windows.sql");
const SPAWN_TIMER_MANUAL_ANCHORS_MIGRATION: &str =
    include_str!("../migrations/045_spawn_timer_manual_anchors.sql");
const SPAWN_TIMER_ZONES_MIGRATION: &str = include_str!("../migrations/046_spawn_timer_zones.sql");
const SPAWN_TIMER_WINDOW_SHAPES_MIGRATION: &str =
    include_str!("../migrations/047_spawn_timer_window_shapes.sql");
const KING_TORMAX_SPAWN_TIMER_MIGRATION: &str =
    include_str!("../migrations/048_king_tormax_spawn_timer.sql");
const SPAWN_TIMER_TRIGGER_HISTORY_MIGRATION: &str =
    include_str!("../migrations/049_spawn_timer_trigger_history.sql");
const TWENTY_TWO_ALIAS_MIGRATION: &str = include_str!("../migrations/050_twenty_two_alias.sql");
const LOOT_MOB_HISTORY_INDEXES_MIGRATION: &str =
    include_str!("../migrations/051_loot_mob_history_indexes.sql");
const LIVE_COMBAT_LOOKUP_INDEX_MIGRATION: &str =
    include_str!("../migrations/052_live_combat_lookup_index.sql");
const REPAIR_DAMAGE_DPS_SUMMARIES_MIGRATION: &str =
    include_str!("../migrations/053_repair_damage_dps_summaries.sql");
const MAP_TRACKING_MIGRATION: &str = include_str!("../migrations/054_map_tracking.sql");
const LARGE_DATABASE_LIVE_INDEXES_MIGRATION: &str =
    include_str!("../migrations/055_large_database_live_indexes.sql");
const DISCORD_TIMER_ACTIVITIES_MIGRATION: &str =
    include_str!("../migrations/056_discord_timer_activities.sql");
const TIMER_SYNC_OUTBOX_MIGRATION: &str = include_str!("../migrations/057_timer_sync_outbox.sql");
const QUAKE_OBSERVATIONS_MIGRATION: &str = include_str!("../migrations/058_quake_observations.sql");
const PROC_DOT_LOOKUP_INDEX_MIGRATION: &str =
    include_str!("../migrations/059_proc_dot_lookup_index.sql");
const ACTIVE_DOT_TARGET_INDEX_MIGRATION: &str =
    include_str!("../migrations/060_active_dot_target_index.sql");
const LOG_SOURCE_SHADOW_MIGRATION: &str = include_str!("../migrations/061_log_source_shadow.sql");
const LOG_SCANNER_SHADOW_MIGRATION: &str = include_str!("../migrations/062_log_scanner_shadow.sql");
const LOG_EVENT_KEY_SHADOW_MIGRATION: &str =
    include_str!("../migrations/063_log_event_key_shadow.sql");
const GENERATION_REPLAY_BOUNDARIES_MIGRATION: &str =
    include_str!("../migrations/064_generation_replay_boundaries.sql");
const LIVE_METER_SPELL_INDEX_MIGRATION: &str =
    include_str!("../migrations/065_live_meter_spell_index.sql");
const LOG_SOURCE_IDENTITY_MODE_MIGRATION: &str =
    include_str!("../migrations/066_log_source_identity_mode.sql");
const COMBAT_SUPPRESSION_RANGE_LOOKUP_MIGRATION: &str =
    include_str!("../migrations/067_combat_suppression_range_lookup.sql");
const LIVE_CHART_REVISION_MIGRATION: &str =
    include_str!("../migrations/068_live_chart_revision.sql");

#[derive(Debug, Error)]
pub enum DatabaseError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Unsupported log source identity mode: {0}")]
    InvalidSourceMode(String),
    #[error("This database uses canonical log source IDs. This build has not passed the production cutover gate; do not open it with a legacy writer.")]
    CanonicalModeNotEnabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogSourceMode {
    Legacy,
    Canonical,
}

#[derive(Clone)]
pub struct Database {
    path: PathBuf,
    writer_gate: Arc<Mutex<()>>,
    chart_priority: Arc<ChartReadPriority>,
    source_mode: LogSourceMode,
    // Keep the process lock alive as long as any runtime worker owns a handle.
    _instance_lock: Option<Arc<std::fs::File>>,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, DatabaseError> {
        let path = path.as_ref().to_owned();
        let connection = Self::connection_at(&path)?;
        let source_mode = Self::read_source_mode(&connection)?;
        // Fail closed rather than silently resume opaque source keys under
        // the physical-path writer. Activation remains confined to fixtures.
        if source_mode == LogSourceMode::Canonical && !cfg!(test) {
            return Err(DatabaseError::CanonicalModeNotEnabled);
        }
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.busy_timeout(std::time::Duration::from_secs(10))?;
        drop(connection);
        Ok(Self {
            path,
            writer_gate: Arc::new(Mutex::new(())),
            chart_priority: Arc::new(ChartReadPriority::default()),
            source_mode,
            _instance_lock: None,
        })
    }

    pub(crate) fn with_instance_lock(mut self, lock: std::fs::File) -> Self {
        self._instance_lock = Some(Arc::new(lock));
        self
    }

    pub(crate) fn read_source_mode(
        connection: &Connection,
    ) -> Result<LogSourceMode, DatabaseError> {
        let exists: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='log_source_identity_mode')",
            [], |row| row.get(0),
        )?;
        if !exists {
            return Ok(LogSourceMode::Legacy);
        }
        let mode: String = connection.query_row(
            "SELECT mode FROM log_source_identity_mode WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        match mode.as_str() {
            "legacy" => Ok(LogSourceMode::Legacy),
            "canonical" => Ok(LogSourceMode::Canonical),
            _ => Err(DatabaseError::InvalidSourceMode(mode)),
        }
    }

    /// Immutable for an open database handle. Restoring or changing identity
    /// mode requires a new handle; no SQL or process-global state per batch.
    pub(crate) fn source_mode(&self) -> LogSourceMode {
        self.source_mode
    }

    fn connection_at(path: &Path) -> Result<Connection, rusqlite::Error> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
        )?;
        // The combat database is read-heavy and can grow beyond a gigabyte. SQLite's
        // default 2 MB cache causes avoidable page churn during live summaries and history
        // reads, while mmap lets the operating system share clean pages between connections.
        connection.pragma_update(None, "cache_size", -32_768)?;
        connection.pragma_update(None, "mmap_size", 268_435_456_i64)?;
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        Ok(connection)
    }

    pub fn connect(&self) -> Result<Connection, DatabaseError> {
        let connection = Self::connection_at(&self.path)?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        connection.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(connection)
    }

    pub fn writer_guard(&self) -> MutexGuard<'_, ()> {
        self.writer_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn begin_chart_read(&self) -> Option<ChartReadLease<'_>> {
        self.chart_priority.begin()
    }

    #[cfg(test)]
    pub(crate) fn chart_read_active(&self) -> bool {
        self.chart_priority.active()
    }
    pub(crate) fn chart_demand_recent(&self) -> bool {
        self.chart_priority.demand_recent()
    }

    pub(crate) fn yield_to_chart_reads(&self, caught_up: bool) {
        self.chart_priority.yield_writer(caught_up);
    }

    pub(crate) fn chart_priority_stats(&self) -> ChartPriorityStats {
        self.chart_priority.stats()
    }

    pub fn try_writer_guard(&self) -> Option<MutexGuard<'_, ()>> {
        match self.writer_gate.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    pub fn refresh_item_values(connection: &Connection) -> Result<(), DatabaseError> {
        connection.execute_batch(UNIFIED_ITEM_VALUES_MIGRATION)?;
        for table in [
            "loot_drops",
            "tracked_loot_items",
            "manual_split_list_items",
            "split_loot_items",
            "completed_split_items",
            "activity_loot_history",
            "activity_offer_history",
            "linked_loot_items",
            "item_proc_spells",
            "quest_catalog_components",
            "spell_research_components",
        ] {
            connection.execute(
                &format!("UPDATE {table} SET item_id=(SELECT item_id FROM item_name_resolutions WHERE item_name={table}.item_name COLLATE NOCASE) WHERE item_id IS NULL"),
                [],
            )?;
        }
        connection.execute(
            "UPDATE quest_catalog_entries SET reward_item_id=(
                SELECT item_id FROM item_name_resolutions
                WHERE item_name=quest_catalog_entries.reward_name COLLATE NOCASE
             ) WHERE reward_item_id IS NULL",
            [],
        )?;
        connection.execute(
            "UPDATE spell_research_recipes SET spell_item_id=(
                SELECT item_id FROM item_name_resolutions
                WHERE item_name=('Spell: '||spell_research_recipes.spell_name) COLLATE NOCASE
             ) WHERE spell_item_id IS NULL",
            [],
        )?;
        Ok(())
    }
    pub fn migrate(&self) -> Result<i64, DatabaseError> {
        let mut connection = Self::connection_at(&self.path)?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        let transaction = connection.transaction()?;
        transaction.execute_batch(COMPATIBILITY_SCHEMA)?;
        transaction.execute_batch(V3_MIGRATION)?;
        transaction.execute_batch(FEATURE_PARITY_MIGRATION)?;
        transaction.execute_batch(MASTER_ITEMS_MIGRATION)?;
        transaction.execute_batch(MERCHANT_MODE_MIGRATION)?;
        transaction.execute_batch(TRACKED_LOOT_MIGRATION)?;
        transaction.execute_batch(LINKED_LOOT_MIGRATION)?;
        transaction.execute_batch(LINKED_LOOT_CATALOG_MIGRATION)?;
        let schema_version: i64 = transaction.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?;
        if schema_version < 8 {
            transaction.execute_batch(SPLIT_PAYOUT_PHASES_MIGRATION)?;
        }
        if schema_version < 9 {
            transaction.execute_batch(INDIVIDUAL_SPLIT_PAYOUTS_MIGRATION)?;
        }
        transaction.execute_batch(UNIFIED_ITEM_VALUES_MIGRATION)?;
        transaction.execute_batch(ACTIVITY_HISTORY_MIGRATION)?;
        if schema_version < 12 {
            transaction.execute_batch(LEVEL_HISTORY_MIGRATION)?;
        }
        if schema_version < 13 {
            transaction.execute_batch(LIVE_LOG_CURSORS_MIGRATION)?;
        }
        if schema_version < 14 {
            transaction.execute_batch(DEATH_REPORTS_MIGRATION)?;
        }
        if schema_version < 15 {
            transaction.execute_batch(DAMAGE_TRACKER_MIGRATION)?;
        }
        if schema_version < 16 {
            transaction.execute_batch(WEAPON_LOADOUTS_MIGRATION)?;
        }
        if schema_version < 17 {
            transaction.execute_batch(DAMAGE_ATTACKERS_MIGRATION)?;
        }
        if schema_version < 18 {
            transaction.execute_batch(INCOMING_DAMAGE_MIGRATION)?;
        }
        if schema_version < 19 {
            transaction.execute_batch(CLERIC_HEAL_CALLS_MIGRATION)?;
        }
        if schema_version < 20 {
            transaction.execute_batch(GUILD_ONLY_CLERIC_HEAL_CALLS_MIGRATION)?;
        }
        if schema_version < 21 {
            transaction.execute_batch(EXPORT_IMPORT_STATE_MIGRATION)?;
        }
        if schema_version < 22 {
            transaction.execute_batch(PLANNER_UPLOAD_JOBS_MIGRATION)?;
        }
        if schema_version < 23 {
            transaction.execute_batch(DAMAGE_SUMMARIES_MIGRATION)?;
        }
        if schema_version < 24 {
            for table in [
                "loot_drops",
                "tracked_loot_items",
                "manual_split_list_items",
                "split_loot_items",
                "completed_split_items",
                "activity_loot_history",
                "activity_offer_history",
                "linked_loot_items",
            ] {
                let exists: i64 = transaction.query_row(
                    "SELECT COUNT(*) FROM pragma_table_info(?) WHERE name='item_id'",
                    [table],
                    |row| row.get(0),
                )?;
                if exists == 0 {
                    transaction.execute(
                        &format!("ALTER TABLE {table} ADD COLUMN item_id INTEGER REFERENCES master_items(item_id) ON DELETE SET NULL"),
                        [],
                    )?;
                }
            }
            transaction.execute_batch(CANONICAL_ITEM_IDS_MIGRATION)?;
        }
        if schema_version < 25 {
            transaction.execute_batch(NORMALIZED_COMPOUNDS_MIGRATION)?;
        }
        if schema_version < 26 {
            transaction.execute_batch(SPLIT_LIFECYCLE_MIGRATION)?;
        }
        if schema_version < 27 {
            transaction.execute_batch(DOT_DAMAGE_TRACKING_MIGRATION)?;
        }
        if schema_version < 28 {
            transaction.execute_batch(REPAIR_DOT_EVENT_TIMESTAMPS_MIGRATION)?;
        }
        if schema_version < 29 {
            transaction.execute_batch(PROC_DAMAGE_METRICS_MIGRATION)?;
        }
        if schema_version < 30 {
            transaction.execute_batch(COMBAT_SPELL_ACTIVITY_MIGRATION)?;
        }
        if schema_version < 31 {
            transaction.execute_batch(COMBAT_PET_EVIDENCE_MIGRATION)?;
        }
        if schema_version < 32 {
            transaction.execute_batch(ITEM_PROC_CATALOG_MIGRATION)?;
        }
        if schema_version < 33 {
            transaction.execute_batch(QUEST_ITEM_CATALOG_MIGRATION)?;
        }
        if schema_version < 34 {
            let protected_exists: i64 = transaction.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('damage_encounters') WHERE name='is_protected'",
                [], |row| row.get(0),
            )?;
            if protected_exists == 0 {
                transaction.execute_batch("ALTER TABLE damage_encounters ADD COLUMN is_protected INTEGER NOT NULL DEFAULT 0 CHECK(is_protected IN (0,1));")?;
            }
            let protected_at_exists: i64 = transaction.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('damage_encounters') WHERE name='protected_at'",
                [], |row| row.get(0),
            )?;
            if protected_at_exists == 0 {
                transaction
                    .execute_batch("ALTER TABLE damage_encounters ADD COLUMN protected_at TEXT;")?;
            }
            transaction.execute_batch(PROTECTED_COMBAT_FIGHTS_MIGRATION)?;
        }
        if schema_version < 35 {
            transaction.execute_batch(DAMAGE_ATTACK_TYPE_SUMMARIES_MIGRATION)?;
        }
        if schema_version < 36 {
            transaction.execute_batch(GUILD_SLOW_CALLS_MIGRATION)?;
        }
        if schema_version < 37 {
            transaction.execute_batch(CHARACTER_PROFILES_MIGRATION)?;
        }
        if schema_version < 38 {
            transaction.execute_batch(SPELL_RESEARCH_CATALOG_MIGRATION)?;
        }
        if schema_version < 39 {
            transaction.execute_batch(EXPERIENCE_TRACKING_MIGRATION)?;
        }
        if schema_version < 40 {
            transaction.execute_batch(EXPERIENCE_CONTEXT_MIGRATION)?;
        }
        if schema_version < 41 {
            let scale_exists: i64 = transaction.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('experience_calibrations') WHERE name='scale'",
                [],
                |row| row.get(0),
            )?;
            if scale_exists == 0 {
                transaction.execute_batch(EXPERIENCE_NUMERIC_CALIBRATION_MIGRATION)?;
            } else {
                transaction.execute(
                    "INSERT OR IGNORE INTO schema_migrations(version,name)
                     VALUES(41,'experience numeric calibration')",
                    [],
                )?;
            }
        }
        if schema_version < 42 {
            transaction.execute_batch(EXPERIENCE_MESSAGE_BACKFILL_MIGRATION)?;
        }
        if schema_version < 43 {
            transaction.execute_batch(SPAWN_TIMER_OVERRIDES_MIGRATION)?;
        }
        if schema_version < 44 {
            transaction.execute_batch(SPAWN_TIMER_WINDOWS_MIGRATION)?;
        }
        if schema_version < 45 {
            let anchor_exists: i64 = transaction.query_row(
                "SELECT COUNT(*) FROM pragma_table_info('spawn_timer_overrides') WHERE name='last_known_spawn_at'",
                [],
                |row| row.get(0),
            )?;
            if anchor_exists == 0 {
                transaction.execute_batch(SPAWN_TIMER_MANUAL_ANCHORS_MIGRATION)?;
            } else {
                transaction.execute(
                    "INSERT OR IGNORE INTO schema_migrations(version,name)
                     VALUES(45,'spawn timer manual anchors')",
                    [],
                )?;
            }
        }
        if schema_version < 46 {
            transaction.execute_batch(SPAWN_TIMER_ZONES_MIGRATION)?;
        }
        if schema_version < 47 {
            transaction.execute_batch(SPAWN_TIMER_WINDOW_SHAPES_MIGRATION)?;
        }
        if schema_version < 48 {
            transaction.execute_batch(KING_TORMAX_SPAWN_TIMER_MIGRATION)?;
        }
        if schema_version < 49 {
            transaction.execute_batch(SPAWN_TIMER_TRIGGER_HISTORY_MIGRATION)?;
        }
        if schema_version < 50 {
            transaction.execute_batch(TWENTY_TWO_ALIAS_MIGRATION)?;
        }
        if schema_version < 51 {
            transaction.execute_batch(LOOT_MOB_HISTORY_INDEXES_MIGRATION)?;
        }
        if schema_version < 52 {
            transaction.execute_batch(LIVE_COMBAT_LOOKUP_INDEX_MIGRATION)?;
        }
        if schema_version < 53 {
            transaction.execute_batch(REPAIR_DAMAGE_DPS_SUMMARIES_MIGRATION)?;
        }
        if schema_version < 54 {
            transaction.execute_batch(MAP_TRACKING_MIGRATION)?;
        }
        if schema_version < 55 {
            transaction.execute_batch(LARGE_DATABASE_LIVE_INDEXES_MIGRATION)?;
        }
        if schema_version < 56 {
            transaction.execute_batch(DISCORD_TIMER_ACTIVITIES_MIGRATION)?;
        }
        if schema_version < 57 {
            transaction.execute_batch(TIMER_SYNC_OUTBOX_MIGRATION)?;
        }
        if schema_version < 58 {
            transaction.execute_batch(QUAKE_OBSERVATIONS_MIGRATION)?;
        }
        if schema_version < 59 {
            transaction.execute_batch(PROC_DOT_LOOKUP_INDEX_MIGRATION)?;
        }
        if schema_version < 60 {
            transaction.execute_batch(ACTIVE_DOT_TARGET_INDEX_MIGRATION)?;
        }
        if schema_version < 61 {
            transaction.execute_batch(LOG_SOURCE_SHADOW_MIGRATION)?;
        }
        if schema_version < 62 {
            transaction.execute_batch(LOG_SCANNER_SHADOW_MIGRATION)?;
        }
        if schema_version < 63 {
            transaction.execute_batch(LOG_EVENT_KEY_SHADOW_MIGRATION)?;
        }
        if schema_version < 64 {
            transaction.execute_batch(GENERATION_REPLAY_BOUNDARIES_MIGRATION)?;
        }
        if schema_version < 65 {
            transaction.execute_batch(LIVE_METER_SPELL_INDEX_MIGRATION)?;
        }
        if schema_version < 66 {
            transaction.execute_batch(LOG_SOURCE_IDENTITY_MODE_MIGRATION)?;
        }
        if schema_version < 67 {
            transaction.execute_batch(COMBAT_SUPPRESSION_RANGE_LOOKUP_MIGRATION)?;
        }
        if schema_version < 68 {
            transaction.execute_batch(LIVE_CHART_REVISION_MIGRATION)?;
        }
        super::proc_catalog::reconcile(&transaction)?;
        super::quest_catalog::reconcile(&transaction)?;
        super::spell_research_catalog::reconcile(&transaction)?;
        transaction.commit()?;
        Ok(connection.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
            [],
            |row| row.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_identity_mode_is_additive_and_does_not_change_on_migration_replay() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("loot.db");
        let database = Database::open(&path).unwrap();
        assert_eq!(database.source_mode(), LogSourceMode::Legacy);
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        assert_eq!(
            Database::read_source_mode(&connection).unwrap(),
            LogSourceMode::Legacy
        );
        // Simulate the previous schema on a disposable copy, then verify the
        // additive migration creates the default without altering history.
        connection.execute_batch("DROP TABLE log_source_identity_mode; DELETE FROM schema_migrations WHERE version>=66;").unwrap();
        drop(connection);
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        assert_eq!(
            Database::read_source_mode(&connection).unwrap(),
            LogSourceMode::Legacy
        );
        connection
            .execute(
                "UPDATE log_source_identity_mode SET mode='canonical' WHERE singleton=1",
                [],
            )
            .unwrap();
        // An already-open handle cannot silently change writer mode, even
        // if a fixture modifies the persisted metadata underneath it.
        assert_eq!(database.source_mode(), LogSourceMode::Legacy);
        drop(connection);
        drop(database);
        let reopened = Database::open(&path).unwrap();
        assert_eq!(reopened.source_mode(), LogSourceMode::Canonical);
        assert_eq!(reopened.migrate().unwrap(), 68);
        assert_eq!(
            Database::read_source_mode(&reopened.connect().unwrap()).unwrap(),
            LogSourceMode::Canonical
        );
    }

    #[test]
    fn database_clones_serialize_coordinated_writers() {
        use std::{sync::mpsc, thread, time::Duration};

        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        let first_writer = database.writer_guard();
        let second_database = database.clone();
        let (acquired_tx, acquired_rx) = mpsc::sync_channel(1);
        let waiting_writer = thread::spawn(move || {
            let _second_writer = second_database.writer_guard();
            acquired_tx.send(()).unwrap();
        });

        assert!(acquired_rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(first_writer);
        acquired_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        waiting_writer.join().unwrap();
    }

    #[test]
    fn background_writer_can_yield_without_blocking() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        let live_writer = database.writer_guard();

        assert!(database.try_writer_guard().is_none());
        drop(live_writer);
        assert!(database.try_writer_guard().is_some());
    }

    #[test]
    fn live_combat_lookup_uses_the_partial_active_encounter_index() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        let plan = connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id,last_damage_at FROM damage_encounters
                 WHERE source_file=? AND character_name=? COLLATE NOCASE
                   AND mob_name=? COLLATE NOCASE AND outcome='active'
                 ORDER BY last_source_offset DESC LIMIT 1",
            )
            .unwrap()
            .query_map(["test.log", "Tester", "a raid target"], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" ");
        assert!(
            plan.contains("idx_damage_encounters_live_lookup"),
            "unexpected query plan: {plan}"
        );
    }

    #[test]
    fn live_spell_attribution_uses_the_large_database_index() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        let plan = connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT spell_name,source_kind FROM combat_spell_activity
                 WHERE source_file=? AND target_name=? COLLATE NOCASE
                   AND caster_name=? COLLATE NOCASE AND happened_at BETWEEN ? AND ?
                   AND source_kind IN ('direct','item_click','proc')
                 ORDER BY happened_at DESC,id DESC LIMIT 1",
            )
            .unwrap()
            .query_map(
                [
                    "test.log",
                    "a raid target",
                    "Tester",
                    "2026-11-09 10:00:00",
                    "2026-11-09 10:00:06",
                ],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join(" ");
        assert!(
            plan.contains("idx_combat_spell_activity_live_attribution"),
            "unexpected query plan: {plan}"
        );
    }

    #[test]
    fn proc_dot_index_upgrade_preserves_occurrences_and_eliminates_scan() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        // Model a populated schema-58 database in this disposable fixture.
        connection.execute_batch("DROP INDEX idx_damage_events_meter_direct_spell; DROP TABLE log_source_damage_boundaries; DROP INDEX idx_damage_encounters_source_target_start; DROP TABLE log_source_event_keys; DROP TABLE log_source_scanner_cursors; DROP TABLE log_source_scan_state; DROP TABLE log_source_aliases; DROP TABLE log_sources; DROP INDEX idx_proc_occurrences_dot_application; DROP INDEX idx_dot_applications_live_target; DELETE FROM schema_migrations WHERE version>=59;
            INSERT INTO damage_encounters(id,character_name,mob_name,started_at,last_damage_at,source_file,first_source_offset,last_source_offset) VALUES(1,'Tester','Target','2026-09-05 10:00:00','2026-09-05 10:00:00','fixture',0,1);
            INSERT INTO dot_applications(id,encounter_id,spell_name,target_name,landed_at,expires_at,damage_per_tick,total_ticks,source_file,source_offset) VALUES(1,1,'Dawncall','Target','2026-09-05 10:00:00','2026-09-05 10:00:36',125,6,'fixture',1);
            INSERT INTO proc_occurrences(encounter_id,dot_application_id,spell_name,target_name,caster_name,happened_at,source_file,landing_source_offset,attribution_source_offset) VALUES(1,1,'Dawncall','Target','Tester','2026-09-05 10:00:00','fixture',1,2);").unwrap();
        let plan = |connection: &Connection| {
            let mut statement=connection.prepare("EXPLAIN QUERY PLAN SELECT CASE WHEN EXISTS(SELECT 1 FROM proc_occurrences WHERE dot_application_id=?) THEN ? ELSE 0 END").unwrap();
            let rows = statement
                .query_map(rusqlite::params![1, 125], |row| row.get::<_, String>(3))
                .unwrap();
            rows.collect::<Result<Vec<_>, _>>().unwrap().join(" ")
        };
        assert!(plan(&connection).contains("SCAN proc_occurrences"));
        drop(connection);
        assert_eq!(database.migrate().unwrap(), 68);
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        assert!(plan(&connection).contains("idx_proc_occurrences_dot_application"));
        assert_eq!(
            connection
                .query_row(
                    "SELECT COUNT(*) FROM proc_occurrences WHERE dot_application_id=1",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
    }

    #[test]
    fn active_dot_target_index_upgrade_avoids_historical_offset_scan() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute_batch("DROP INDEX idx_damage_events_meter_direct_spell; DROP TABLE log_source_damage_boundaries; DROP INDEX idx_damage_encounters_source_target_start; DROP TABLE log_source_event_keys; DROP TABLE log_source_scanner_cursors; DROP TABLE log_source_scan_state; DROP TABLE log_source_aliases; DROP TABLE log_sources; DROP INDEX idx_dot_applications_live_target; DELETE FROM schema_migrations WHERE version>=60;
            INSERT INTO damage_encounters(id,character_name,mob_name,started_at,last_damage_at,source_file,first_source_offset,last_source_offset) VALUES(1,'Tester','Target','2026-09-05 10:00:00','2026-09-05 10:00:00','fixture',0,10);
            INSERT INTO dot_applications(id,encounter_id,spell_name,target_name,landed_at,expires_at,damage_per_tick,total_ticks,source_file,source_offset,status) VALUES
            (1,1,'Dawncall','Target','2026-09-05 10:00:00','2026-09-05 10:00:36',125,6,'fixture',1,'slain'),
            (2,1,'Dawncall','Target','2026-09-05 10:00:00','2026-09-05 10:00:36',125,6,'fixture',2,'active'),
            (3,1,'Dawncall','Target','2026-09-05 10:00:00','2026-09-05 10:00:36',125,6,'fixture',10,'active'),
            (4,1,'Dawncall','Other','2026-09-05 10:00:00','2026-09-05 10:00:36',125,6,'fixture',3,'active');").unwrap();
        const UPDATE: &str = "UPDATE dot_applications SET status=?,ended_at=? WHERE source_file=? AND target_name=? COLLATE NOCASE AND status='active' AND source_offset<=?";
        let plan = |connection: &Connection| {
            let mut statement = connection
                .prepare(&format!("EXPLAIN QUERY PLAN {UPDATE}"))
                .unwrap();
            let rows = statement
                .query_map(
                    rusqlite::params!["slain", "2026-09-05 10:00:05", "fixture", "target", 5],
                    |row| row.get::<_, String>(3),
                )
                .unwrap();
            rows.collect::<Result<Vec<_>, _>>().unwrap().join(" ")
        };
        assert!(plan(&connection).contains("sqlite_autoindex_dot_applications_1"));
        drop(connection);
        assert_eq!(database.migrate().unwrap(), 68);
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        assert!(plan(&connection).contains("idx_dot_applications_live_target"));
        assert_eq!(
            connection
                .execute(
                    UPDATE,
                    rusqlite::params!["slain", "2026-09-05 10:00:05", "fixture", "target", 5]
                )
                .unwrap(),
            1
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT COUNT(*) FROM dot_applications WHERE status='active' AND id IN (3,4)",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .unwrap(),
            2
        );
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM dot_applications", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            4
        );
    }

    #[test]
    fn copied_schema_62_database_keeps_legacy_data_and_seeds_unambiguous_event_keys() {
        let directory = tempfile::tempdir().unwrap();
        let original = Database::open(directory.path().join("original.db")).unwrap();
        original.migrate().unwrap();
        let original_connection = original.connect().unwrap();
        // Build a populated schema-62 fixture. Only disposable data is modified.
        original_connection.execute_batch("DROP INDEX idx_damage_events_meter_direct_spell; DROP TABLE log_source_damage_boundaries; DROP INDEX idx_damage_encounters_source_target_start; DROP TABLE log_source_event_keys; DELETE FROM schema_migrations WHERE version>=63;
            INSERT INTO log_sources(id,physical_key,character_name,server_name,bootstrap_offset,live_offset,checkpoint) VALUES
              (1,'old','Tester','Green',0,50,X'00'),(2,'new','Tester','Green',0,60,X'11'),(3,'unique','Tester','Green',0,70,X'22');
            INSERT INTO log_source_aliases(source_id,path) VALUES(1,'shared.log'),(1,'shared.log.1'),(2,'shared.log'),(3,'unique.log');
            INSERT INTO log_source_scan_state(source_id,checkpoint) VALUES(1,X'00'),(2,X'11'),(3,X'22');
            INSERT INTO live_log_cursors(source_file,byte_offset,file_size) VALUES('shared.log',50,50);
            INSERT INTO damage_encounters(id,character_name,mob_name,started_at,last_damage_at,source_file,first_source_offset,last_source_offset,total_damage) VALUES(1,'Tester','Target','2026-09-05 10:00:00','2026-09-05 10:00:00','shared.log',0,50,75);").unwrap();
        let copy_path = directory.path().join("copy.db");
        let mut copy_connection = Connection::open(&copy_path).unwrap();
        {
            let backup =
                rusqlite::backup::Backup::new(&original_connection, &mut copy_connection).unwrap();
            backup
                .run_to_completion(256, std::time::Duration::from_millis(1), None)
                .unwrap();
        }
        drop(copy_connection);
        let copy = Database::open(&copy_path).unwrap();
        assert_eq!(copy.migrate().unwrap(), 68);
        assert_eq!(copy.migrate().unwrap(), 68);
        let connection = copy.connect().unwrap();
        assert_eq!(
            connection
                .query_row(
                    "SELECT event_key FROM log_source_event_keys WHERE source_id=1",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "log-source://1"
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT event_key FROM log_source_event_keys WHERE source_id=2",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "log-source://2"
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT event_key FROM log_source_event_keys WHERE source_id=3",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "unique.log"
        );
        for db in [&original_connection, &connection] {
            assert_eq!(
                db.query_row(
                    "SELECT source_file,total_damage FROM damage_encounters WHERE id=1",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                )
                .unwrap(),
                ("shared.log".into(), 75)
            );
            assert_eq!(
                db.query_row(
                    "SELECT byte_offset FROM live_log_cursors WHERE source_file='shared.log'",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
                50
            );
            assert_eq!(
                db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                "ok"
            );
            assert_eq!(
                db.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| r
                    .get::<_, i64>(
                    0
                ))
                .unwrap(),
                0
            );
        }
        assert_eq!(
            original_connection
                .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            62
        );
    }

    #[test]
    fn migration_is_additive_and_repeatable() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        assert_eq!(database.migrate().unwrap(), 68);
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        for table in [
            "proc_occurrences",
            "damage_spell_summaries",
            "combat_spell_activity",
            "combat_pet_evidence",
            "quest_catalog_entries",
            "quest_catalog_components",
            "spell_research_components",
            "damage_attack_type_summaries",
            "live_chart_revisions",
            "experience_gain_events",
            "experience_observations",
            "experience_calibrations",
            "character_zone_history",
            "experience_gain_contexts",
            "experience_gain_group_members",
            "experience_backfill_cursors",
            "spawn_timer_overrides",
            "spawn_timer_trigger_history",
        ] {
            let found: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(found, 1, "missing {table}");
        }
    }

    #[test]
    fn live_chart_revision_migration_is_sparse_and_preserves_existing_damage() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        database.migrate().unwrap();
        {
            let connection = database.connect().unwrap();
            // Recreate the exact schema-67 absence in a disposable database.
            connection.execute_batch("DROP TRIGGER trg_live_chart_event_update;
                DROP TRIGGER trg_live_chart_event_delete;
                DROP TRIGGER trg_live_chart_encounter_reopen;
                DROP TABLE live_chart_revisions;
                DELETE FROM schema_migrations WHERE version=68;
                INSERT INTO damage_encounters(id,character_name,mob_name,started_at,last_damage_at,source_file,first_source_offset,last_source_offset,outcome) VALUES(1,'Test','Target','2026-01-01 00:00:00','2026-01-01 00:00:01','fixture',1,1,'active');
                INSERT INTO damage_events(encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,attacker_name) VALUES(1,'2026-01-01 00:00:01','melee','hit',25,'fixture','fixture',1,'Test');").unwrap();
        }
        assert_eq!(database.migrate().unwrap(), 68);
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        let scalar = |sql| {
            connection
                .query_row(sql, [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(scalar("SELECT SUM(damage) FROM damage_events"), 25);
        assert_eq!(scalar("SELECT COUNT(*) FROM live_chart_revisions"), 0);
        connection
            .execute(
                "UPDATE damage_events SET happened_at='2026-01-01 00:00:02'",
                [],
            )
            .unwrap();
        assert_eq!(
            scalar("SELECT revision FROM live_chart_revisions WHERE encounter_id=1"),
            1
        );
        connection
            .execute(
                "UPDATE damage_encounters SET outcome='slain' WHERE id=1",
                [],
            )
            .unwrap();
        connection
            .execute("UPDATE damage_events SET damage=30", [])
            .unwrap();
        assert_eq!(
            scalar("SELECT revision FROM live_chart_revisions WHERE encounter_id=1"),
            1
        );
        connection
            .execute(
                "UPDATE damage_encounters SET outcome='active' WHERE id=1",
                [],
            )
            .unwrap();
        assert_eq!(
            scalar("SELECT revision FROM live_chart_revisions WHERE encounter_id=1"),
            2
        );
    }

    #[test]
    fn migrates_an_existing_schema_28_database_to_proc_metrics() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        assert_eq!(database.migrate().unwrap(), 68);
        {
            let connection = database.connect().unwrap();
            connection.execute(
                "INSERT INTO damage_encounters(character_name,mob_name,started_at,last_damage_at,source_file,first_source_offset,last_source_offset,total_damage,spell_damage,hit_count) VALUES('Tester','Target','2026-09-06 10:00:00','2026-09-06 10:00:06','test.log',10,20,125,125,1)",
                [],
            ).unwrap();
            let encounter_id = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO dot_applications(encounter_id,spell_name,target_name,caster_name,attribution_method,landed_at,expires_at,damage_per_tick,tick_interval_seconds,total_ticks,ticks_applied,source_file,source_offset) VALUES(?,'Dawncall','Target','Tester','proc','2026-09-06 10:00:00','2026-09-06 10:00:36',125,6,6,1,'test.log',10)",
                [encounter_id],
            ).unwrap();
            let application_id = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO damage_events(encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,attacker_name) VALUES(?,'2026-09-06 10:00:06','spell','Dawncall',125,'old inferred tick',?,1,'Tester')",
                rusqlite::params![encounter_id,format!("dot://{application_id}")],
            ).unwrap();
            connection
                .execute_batch(
                    "DROP TABLE combat_spell_activity;
                     DROP TABLE damage_spell_summaries;
                     DROP TABLE proc_occurrences;
                     DELETE FROM schema_migrations WHERE version>=29;",
                )
                .unwrap();
            let previous: i64 = connection
                .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(previous, 28);
        }
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        let tables: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='table' AND name IN ('proc_occurrences','damage_spell_summaries','combat_spell_activity')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 3);
        let summary: (i64, i64, i64) = connection
            .query_row(
                "SELECT proc_count,dot_damage,proc_dot_damage FROM damage_spell_summaries",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(summary, (1, 125, 125));
        let proc_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM proc_occurrences", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(proc_count, 1);
    }
    #[test]
    fn repairs_misordered_inferred_dot_event_timestamps() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        assert_eq!(database.migrate().unwrap(), 68);
        {
            let connection = database.connect().unwrap();
            connection.execute(
                "INSERT INTO damage_encounters(character_name,mob_name,started_at,last_damage_at,source_file,first_source_offset,last_source_offset) VALUES('Utrido','Ran Walker','2026-09-06 10:53:04','2026-09-06 10:53:10','test.log',10,20)",
                [],
            ).unwrap();
            let encounter_id = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO dot_applications(encounter_id,spell_name,target_name,caster_name,attribution_method,landed_at,expires_at,damage_per_tick,tick_interval_seconds,total_ticks,ticks_applied,source_file,source_offset) VALUES(?,'Dawncall','Ran Walker','Utrido','next_attack','2026-09-06 10:53:04','2026-09-06 10:53:40',125,6,6,1,'test.log',10)",
                [encounter_id],
            ).unwrap();
            let application_id = connection.last_insert_rowid();
            connection.execute(
                "INSERT INTO damage_events(encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,attacker_name) VALUES(?,'spell','2026-09-06 10:53:10','Dawncall',125,'bad',?,1,'Utrido')",
                rusqlite::params![encounter_id,format!("dot://{application_id}")],
            ).unwrap();
            connection
                .execute("DELETE FROM schema_migrations WHERE version>=28", [])
                .unwrap();
        }
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        let repaired: (String, String) = connection.query_row(
            "SELECT happened_at,damage_type FROM damage_events WHERE source_file LIKE 'dot://%'",
            [], |row| Ok((row.get(0)?,row.get(1)?)),
        ).unwrap();
        let summary_time: String = connection.query_row(
            "SELECT last_damage_at FROM damage_participant_summaries WHERE attacker_name='Utrido'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(repaired, ("2026-09-06 10:53:10".into(), "spell".into()));
        assert_eq!(summary_time, "2026-09-06 10:53:10");
    }

    #[test]
    fn guild_only_cleric_calls_migration_removes_non_guild_rows() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        assert_eq!(database.migrate().unwrap(), 68);
        {
            let connection = database.connect().unwrap();
            connection
                .execute_batch(
                    "DELETE FROM schema_migrations WHERE version>=20;
                     INSERT INTO cleric_heal_calls(
                         happened_at,character_name,cleric_name,call_number,target_name,
                         channel,message,raw_line,source_file,source_offset
                     ) VALUES
                         ('2026-09-05 16:40:29','Youngman','Bakamore',1,'Forsure',
                          'group','LoF 001 CH - Forsure','group raw','test.log',1),
                         ('2026-09-05 16:40:39','Youngman','Clerica',2,'Forsure',
                          'guild','LoF 002 CH - Forsure','guild raw','test.log',2);",
                )
                .unwrap();
        }

        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        let channels: Vec<String> = connection
            .prepare("SELECT channel FROM cleric_heal_calls ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(channels, vec!["guild"]);
    }

    #[test]
    fn payout_phase_migration_preserves_legacy_sales_as_pending() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        {
            let connection = database.connect().unwrap();
            connection.execute_batch(COMPATIBILITY_SCHEMA).unwrap();
            connection.execute_batch(V3_MIGRATION).unwrap();
            connection.execute_batch(FEATURE_PARITY_MIGRATION).unwrap();
            connection.execute_batch(MASTER_ITEMS_MIGRATION).unwrap();
            connection.execute_batch(MERCHANT_MODE_MIGRATION).unwrap();
            connection.execute_batch(TRACKED_LOOT_MIGRATION).unwrap();
            connection.execute_batch(LINKED_LOOT_MIGRATION).unwrap();
            connection
                .execute_batch(LINKED_LOOT_CATALOG_MIGRATION)
                .unwrap();
            connection.execute("INSERT INTO completed_split_items(item_name,value_pp,disposition) VALUES('Legacy sale',100,'sold')", []).unwrap();
            connection.execute("INSERT INTO completed_split_items(item_name,value_pp,disposition) VALUES('Legacy consumed',50,'consumed')", []).unwrap();
        }
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        let sold: (String, Option<String>) = connection.query_row("SELECT payout_status,paid_at FROM completed_split_items WHERE item_name='Legacy sale'", [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
        let consumed: (String, Option<String>) = connection.query_row("SELECT payout_status,paid_at FROM completed_split_items WHERE item_name='Legacy consumed'", [], |row| Ok((row.get(0)?,row.get(1)?))).unwrap();
        assert_eq!(sold, ("pending".to_owned(), None));
        assert_eq!(consumed.0, "completed");
        assert!(consumed.1.is_some());
    }

    #[test]
    fn individual_payout_migration_seeds_previously_completed_sales() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        {
            let connection = database.connect().unwrap();
            connection.execute_batch(COMPATIBILITY_SCHEMA).unwrap();
            connection.execute_batch(V3_MIGRATION).unwrap();
            connection.execute_batch(FEATURE_PARITY_MIGRATION).unwrap();
            connection.execute_batch(MASTER_ITEMS_MIGRATION).unwrap();
            connection.execute_batch(MERCHANT_MODE_MIGRATION).unwrap();
            connection.execute_batch(TRACKED_LOOT_MIGRATION).unwrap();
            connection.execute_batch(LINKED_LOOT_MIGRATION).unwrap();
            connection
                .execute_batch(LINKED_LOOT_CATALOG_MIGRATION)
                .unwrap();
            connection
                .execute_batch(SPLIT_PAYOUT_PHASES_MIGRATION)
                .unwrap();
            connection.execute("INSERT INTO completed_split_items(item_name,value_pp,disposition,payout_status,paid_at) VALUES('Already paid',200,'sold','completed','2026-08-30')", []).unwrap();
            let item_id = connection.last_insert_rowid();
            connection.execute("INSERT INTO completed_split_members(completed_split_item_id,member_name) VALUES(?,'One'),(?,'Two')", [item_id,item_id]).unwrap();
        }
        assert_eq!(database.migrate().unwrap(), 68);
        let connection = database.connect().unwrap();
        let seeded: i64 = connection
            .query_row("SELECT COUNT(*) FROM completed_split_payouts", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(seeded, 2);
    }

    #[test]
    fn unified_item_resolver_uses_master_ids_and_market_fallbacks() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot-tracker.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute(
            "INSERT INTO master_items(item_id,item_name,source) VALUES(20819,'Elders Earring','inventory')",
            [],
        ).unwrap();
        connection.execute(
            "INSERT INTO item_market_values(server,source_item_id,transaction_type,item_name,last_seen,average_60d_pp,count_60d,fetched_at)
             VALUES('Green',20819,0,'Elder''s Earring','Today',7400,11,CURRENT_TIMESTAMP)",
            [],
        ).unwrap();
        Database::refresh_item_values(&connection).unwrap();

        let resolved: (i64, String, i64) = connection.query_row(
            "SELECT value_pp,value_basis,sample_count FROM resolved_item_values WHERE item_id=20819",
            [],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
        ).unwrap();
        assert_eq!(resolved, (7400, "60-day WTS".to_owned(), 11));

        let alias_id: i64 = connection.query_row(
            "SELECT item_id FROM item_name_resolutions WHERE item_name='Elder''s Earring' COLLATE NOCASE",
            [],
            |row| row.get(0),
        ).unwrap();
        assert_eq!(alias_id, 20819);
    }
}
