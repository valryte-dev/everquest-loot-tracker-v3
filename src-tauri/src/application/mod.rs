mod ch_replay_library;
mod ch_training;
mod combat_metrics;
mod damage_analytics;
mod damage_meter;
mod data;
mod database_management;
mod database_restore;
mod diagnostics;
mod dot_tracking;
mod dot_training;
mod eq_time;
mod experience_tracking;
mod friends_sync;
mod ingestion_metrics;
mod live_combat_model;
mod log_batch;
mod log_source_evidence;
mod log_source_identity;
mod map_tracking;
mod model_pack;
mod portrait_studio;
mod proc_coach;
mod proc_evidence;
mod quakes;
mod quest_catalog;
mod replay_library;
mod runtime;
mod services;
mod spawn_timers;
mod spell_research;
mod split_reconciliation;
mod system_tasks;
mod timer_sync;
mod wardrobe_catalog;

pub use portrait_studio::{
    portrait_ai_clear_key, portrait_ai_generate, portrait_ai_refine_prompt, portrait_ai_save_key,
    portrait_ai_status, portrait_project_delete, portrait_project_list, portrait_project_save,
};
pub use wardrobe_catalog::{
    wardrobe_catalog_item, wardrobe_catalog_items, wardrobe_catalog_set_items,
    wardrobe_catalog_sets,
};

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::Emitter;

use crate::domain::{
    inventory::{parse_inventory, InventoryItem},
    log_events::{parse_log_event, LogEvent},
};
use crate::infrastructure::{
    database::Database,
    paths,
    spell_catalog::{SpellCatalog, SpellCatalogStatus, SpellInfo},
};

#[derive(Default)]
struct GlobalCombatCacheState {
    entry: Option<(u64, Instant, bool, Value)>,
    last_full_request: Option<Instant>,
}
type GlobalCombatCache = Arc<Mutex<GlobalCombatCacheState>>;

pub struct AppState {
    database: Database,
    database_path: PathBuf,
    schema_version: i64,
    legacy_database: bool,
    spell_catalog: SpellCatalog,
    revision: Arc<AtomicU64>,
    tasks: system_tasks::TaskRegistry,
    restore_in_progress: AtomicBool,
    global_combat_cache: GlobalCombatCache,
    live_combat_model: Arc<live_combat_model::LiveCombatModel>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BootstrapStatus {
    app_version: &'static str,
    platform: &'static str,
    database_path: String,
    database_ready: bool,
    schema_version: i64,
    legacy_database: bool,
}

impl AppState {
    pub fn initialize() -> Result<Self, String> {
        let database_path = paths::database_path().map_err(|error| error.to_string())?;
        let instance_lock = database_restore::acquire_instance(&database_path)?;
        let restore_notice = database_restore::apply_pending(&database_path)?;
        let legacy_database = database_path.exists();
        let database = Database::open(&database_path)
            .map_err(|error| error.to_string())?
            .with_instance_lock(instance_lock);
        let schema_version = database.migrate().map_err(|error| error.to_string())?;
        data::sync_normalized_models(&database)?;
        let spell_catalog =
            SpellCatalog::open(paths::spell_database_path().map_err(|error| error.to_string())?)?;
        clear_current_group(&database)?;
        let tasks = system_tasks::TaskRegistry::default();
        if let Some(detail) = restore_notice {
            tracing::info!(%detail, "Offline database restore");
            tasks.start("database-restore", "Database restore", &detail, None);
            tasks.finish("database-restore", &Ok(serde_json::json!({})), &detail);
        }
        Ok(Self {
            database,
            database_path,
            schema_version,
            legacy_database,
            spell_catalog,
            revision: Arc::new(AtomicU64::new(1)),
            tasks,
            restore_in_progress: AtomicBool::new(false),
            global_combat_cache: Arc::new(Mutex::new(GlobalCombatCacheState::default())),
            live_combat_model: Arc::new(live_combat_model::LiveCombatModel::from_environment()),
        })
    }

    pub fn start_runtime(&self, app_handle: tauri::AppHandle) {
        self.spell_catalog.start_if_needed();
        runtime::start(
            self.database.clone(),
            app_handle.clone(),
            self.revision.clone(),
            self.tasks.clone(),
            self.spell_catalog.clone(),
        );
        services::start_update_check(
            self.database.clone(),
            app_handle.clone(),
            self.revision.clone(),
        );
        services::start_market_refresh(
            self.database.clone(),
            app_handle.clone(),
            self.revision.clone(),
        );
        experience_tracking::start(
            self.database.clone(),
            app_handle.clone(),
            self.revision.clone(),
        );
        timer_sync::start(self.database.clone());
        services::start_web(self.database.clone());
    }
}

fn clear_current_group(database: &Database) -> Result<(), String> {
    database
        .connect()
        .map_err(|error| error.to_string())?
        .execute_batch("DELETE FROM current_group; DELETE FROM app_settings WHERE key IN ('damage_target_character','damage_target_encounter_id');")
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MutationRequest {
    action: String,
    #[serde(default)]
    payload: Value,
}

#[tauri::command]
pub fn app_snapshot(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    data::snapshot(&state.database)
}

#[tauri::command]
pub fn diagnostics_report(
    state: tauri::State<'_, AppState>,
) -> Result<diagnostics::DiagnosticsReport, String> {
    diagnostics::report(&state.database)
}

#[tauri::command]
pub async fn ingestion_diagnostics(
    state: tauri::State<'_, AppState>,
) -> Result<ingestion_metrics::DiagnosticsSnapshot, String> {
    let database = state.database.clone();
    let path = state.database_path.clone();
    let model = state.live_combat_model.clone();
    tauri::async_runtime::spawn_blocking(move || {
        ingestion_metrics::diagnostics(&database, &path).map(|value| value.with_live_model(&model))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub fn ingestion_diagnostics_set_enabled(enabled: bool) {
    ingestion_metrics::set_enabled(enabled);
}

#[tauri::command]
pub fn record_client_diagnostic(kind: String, message: String, stack: Option<String>) {
    diagnostics::record_client(&kind, &message, stack.as_deref());
}

#[tauri::command]
pub fn app_page_snapshot(state: tauri::State<'_, AppState>, page: String) -> Result<Value, String> {
    data::page_snapshot(&state.database, &page)
}

#[tauri::command]
pub fn activity_history_snapshot(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    data::activity_history_snapshot(&state.database)
}

#[tauri::command]
pub fn spawn_timer_snapshot(
    state: tauri::State<'_, AppState>,
) -> Result<spawn_timers::SpawnTimerSnapshot, String> {
    spawn_timers::snapshot(&state.database)
}

#[tauri::command]
pub fn map_snapshot(
    state: tauri::State<'_, AppState>,
) -> Result<map_tracking::MapSnapshot, String> {
    map_tracking::snapshot(&state.database)
}

#[tauri::command]
pub fn spawn_timer_correct_mob(
    state: tauri::State<'_, AppState>,
    experience_event_id: i64,
    encounter_id: Option<i64>,
    mob_name: String,
) -> Result<(), String> {
    spawn_timers::correct_mob(
        &state.database,
        experience_event_id,
        encounter_id,
        &mob_name,
    )
}

#[tauri::command]
pub fn spawn_timer_linger_set(
    state: tauri::State<'_, AppState>,
    linger_seconds: i64,
) -> Result<(), String> {
    spawn_timers::set_linger_seconds(&state.database, linger_seconds)
}

#[tauri::command]
pub fn timer_sync_status(
    state: tauri::State<'_, AppState>,
) -> Result<timer_sync::TimerSyncStatus, String> {
    timer_sync::status(&state.database)
}

#[tauri::command]
pub fn timer_sync_configure(
    state: tauri::State<'_, AppState>,
    webhook_url: String,
    enabled: bool,
) -> Result<timer_sync::TimerSyncStatus, String> {
    timer_sync::configure(&state.database, &webhook_url, enabled)
}

#[tauri::command]
pub fn timer_sync_set_enabled(
    state: tauri::State<'_, AppState>,
    enabled: bool,
) -> Result<timer_sync::TimerSyncStatus, String> {
    timer_sync::set_enabled(&state.database, enabled)?;
    timer_sync::status(&state.database)
}

#[tauri::command]
pub fn timer_sync_set_identity(
    state: tauri::State<'_, AppState>,
    discord_handle: String,
) -> Result<timer_sync::TimerSyncStatus, String> {
    timer_sync::set_identity(&state.database, &discord_handle)
}

#[tauri::command]
pub fn timer_sync_oauth_begin(state: tauri::State<'_, AppState>) -> Result<String, String> {
    timer_sync::oauth_begin(&state.database)
}

#[tauri::command]
pub fn timer_sync_oauth_disconnect(
    state: tauri::State<'_, AppState>,
) -> Result<timer_sync::TimerSyncStatus, String> {
    timer_sync::oauth_disconnect(&state.database)
}

#[tauri::command]
pub fn timer_sync_clear(
    state: tauri::State<'_, AppState>,
) -> Result<timer_sync::TimerSyncStatus, String> {
    timer_sync::clear(&state.database)
}

#[tauri::command]
pub fn timer_sync_now(
    state: tauri::State<'_, AppState>,
) -> Result<timer_sync::TimerSyncStatus, String> {
    timer_sync::sync_now(&state.database)
}

#[tauri::command]
pub fn spawn_timer_lookup(
    state: tauri::State<'_, AppState>,
    mob_name: String,
    zone_name: Option<String>,
) -> Result<Vec<spawn_timers::SpawnTimerLookupResult>, String> {
    spawn_timers::lookup(&state.database, &mob_name, zone_name.as_deref())
}

#[tauri::command]
pub fn spawn_timer_catalog_snapshot(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<spawn_timers::SpawnTimerOverride>, String> {
    spawn_timers::catalog_snapshot(&state.database)
}

#[tauri::command]
pub fn spawn_timer_kill_scan_options(
    state: tauri::State<'_, AppState>,
) -> Result<spawn_timers::SpawnKillScanOptions, String> {
    spawn_timers::kill_scan_options(&state.database)
}

#[tauri::command]
pub fn spawn_timer_anchor_from_last_kill(
    state: tauri::State<'_, AppState>,
    app_handle: tauri::AppHandle,
    nickname: String,
    character: String,
) -> Result<spawn_timers::SpawnKillScanResult, String> {
    let result = spawn_timers::anchor_from_last_kill(&state.database, &nickname, &character)?;
    state.revision.fetch_add(1, Ordering::Relaxed);
    let _ = app_handle.emit("data-changed", "spawn-timer.anchor");
    Ok(result)
}

#[tauri::command]
pub fn spawn_timer_catalog_save(
    state: tauri::State<'_, AppState>,
    row: spawn_timers::SpawnTimerOverride,
) -> Result<(), String> {
    spawn_timers::catalog_save(&state.database, row)
}

#[tauri::command]
pub fn spawn_timer_catalog_delete(
    state: tauri::State<'_, AppState>,
    nickname: String,
) -> Result<(), String> {
    spawn_timers::catalog_delete(&state.database, &nickname)
}

#[tauri::command]
pub fn spawn_timer_catalog_import(
    state: tauri::State<'_, AppState>,
    json: String,
    replace: bool,
) -> Result<spawn_timers::SpawnTimerCatalogImportResult, String> {
    spawn_timers::catalog_import(&state.database, &json, replace)
}

#[tauri::command]
pub async fn experience_capture_preview(
    state: tauri::State<'_, AppState>,
    delay_ms: u64,
) -> Result<experience_tracking::CapturePreview, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        experience_tracking::capture_preview(&database, delay_ms)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn experience_calibrate(
    state: tauri::State<'_, AppState>,
    region: experience_tracking::GaugeRegion,
    displayed_percent: Option<f64>,
    delay_ms: u64,
) -> Result<experience_tracking::GaugeReading, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        experience_tracking::calibrate(&database, region, displayed_percent, delay_ms)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn experience_read_now(
    state: tauri::State<'_, AppState>,
    delay_ms: u64,
) -> Result<experience_tracking::GaugeReading, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || experience_tracking::read_now(&database, delay_ms))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn experience_rebuild_history(
    state: tauri::State<'_, AppState>,
    app_handle: tauri::AppHandle,
) -> Result<Value, String> {
    let database = state.database.clone();
    let progress_handle = app_handle.clone();
    let progress_tasks = state.tasks.clone();
    state.tasks.start(
        "experience-history-rebuild",
        "Rebuilding XP message history",
        "Scanning every configured character log",
        None,
    );
    let _ = app_handle.emit("system-task-changed", "experience-history-rebuild");
    let result = tauri::async_runtime::spawn_blocking(move || {
        runtime::rebuild_experience_history(&database, |progress| {
            let detail = if progress.current_file.is_empty() {
                "Discovering character logs"
            } else {
                progress.current_file.as_str()
            };
            progress_tasks.progress(
                "experience-history-rebuild",
                detail,
                Some(progress.completed_bytes),
                Some(progress.total_bytes),
            );
            let _ = progress_handle.emit("experience-history-rebuild-progress", &progress);
            let _ = progress_handle.emit("system-task-changed", "experience-history-rebuild");
        })
    })
    .await
    .map_err(|error| error.to_string())?;
    state.tasks.finish(
        "experience-history-rebuild",
        &result,
        "XP message history rebuild complete",
    );
    state.revision.fetch_add(1, Ordering::Relaxed);
    let _ = app_handle.emit("system-task-changed", "experience-history-rebuild");
    let _ = app_handle.emit("experience-changed", ());
    result
}

#[tauri::command]
pub fn experience_tracking_set_enabled(
    state: tauri::State<'_, AppState>,
    enabled: bool,
) -> Result<(), String> {
    experience_tracking::set_enabled(&state.database, enabled)
}

#[tauri::command]
pub fn experience_capture_window_set(
    state: tauri::State<'_, AppState>,
    window_id: Option<String>,
) -> Result<(), String> {
    experience_tracking::set_capture_window(&state.database, window_id.as_deref())
}

#[tauri::command]
pub fn experience_tracking_set_zone(
    state: tauri::State<'_, AppState>,
    zone_name: String,
) -> Result<(), String> {
    experience_tracking::set_zone(&state.database, &zone_name)
}

#[tauri::command]
pub fn experience_tracking_snapshot(state: tauri::State<'_, AppState>) -> Result<Value, String> {
    experience_tracking::snapshot(&state.database)
}

#[tauri::command]
pub fn death_report_details(state: tauri::State<'_, AppState>, id: i64) -> Result<Value, String> {
    data::death_report_details(&state.database, id)
}

#[tauri::command]
pub async fn ch_training_preview(
    text: String,
    active_character: String,
) -> Result<ch_training::ChTrainingReport, String> {
    tauri::async_runtime::spawn_blocking(move || ch_training::analyze(&text, &active_character))
        .await
        .map_err(|error| error.to_string())
}
#[tauri::command]
pub async fn ch_replay_library_list(
) -> Result<Vec<ch_replay_library::ClericHealReplayEntry>, String> {
    tauri::async_runtime::spawn_blocking(ch_replay_library::list)
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn ch_replay_library_load(
    path: String,
) -> Result<ch_replay_library::ClericHealReplayFile, String> {
    tauri::async_runtime::spawn_blocking(move || ch_replay_library::load(&path))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn save_ch_replay(
    request: ch_replay_library::SaveClericHealReplayRequest,
) -> Result<ch_replay_library::ClericHealReplayEntry, String> {
    tauri::async_runtime::spawn_blocking(move || ch_replay_library::save(request))
        .await
        .map_err(|error| error.to_string())?
}
#[tauri::command]
pub async fn replay_library_list() -> Result<Vec<replay_library::ReplayFileEntry>, String> {
    tauri::async_runtime::spawn_blocking(replay_library::list)
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn replay_library_load(path: String) -> Result<replay_library::ReplayFile, String> {
    tauri::async_runtime::spawn_blocking(move || replay_library::load(&path))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn replay_library_import(
    path: String,
) -> Result<replay_library::ReplayFileEntry, String> {
    tauri::async_runtime::spawn_blocking(move || replay_library::import(&path))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn proc_coach_status() -> Result<proc_coach::ProcCoachStatus, String> {
    tauri::async_runtime::spawn_blocking(proc_coach::credential_status)
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn proc_coach_save_key(api_key: String) -> Result<proc_coach::ProcCoachStatus, String> {
    tauri::async_runtime::spawn_blocking(move || proc_coach::save_api_key(&api_key))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn proc_coach_delete_key() -> Result<proc_coach::ProcCoachStatus, String> {
    tauri::async_runtime::spawn_blocking(proc_coach::delete_api_key)
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn proc_coach_analyze(
    state: tauri::State<'_, AppState>,
    text: String,
    active_character: String,
    project_all_ticks: bool,
) -> Result<proc_coach::ProcCoachReview, String> {
    let spell_catalog = state.spell_catalog.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let report =
            dot_training::analyze(&spell_catalog, &text, &active_character, project_all_ticks)?;
        let parser_report = serde_json::to_string(&report).map_err(|error| error.to_string())?;
        proc_coach::analyze(&text, &active_character, &parser_report)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn replay_library_save_coach_review(
    path: String,
    review: proc_coach::ProcCoachSavedReview,
) -> Result<replay_library::ReplayFile, String> {
    tauri::async_runtime::spawn_blocking(move || replay_library::append_coach_review(&path, review))
        .await
        .map_err(|error| error.to_string())?
}
#[tauri::command]
pub async fn save_damage_replay(
    state: tauri::State<'_, AppState>,
    encounter_id: i64,
) -> Result<replay_library::ReplayFileEntry, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        replay_library::save_encounter(&database, encounter_id)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub fn damage_encounter_details(
    state: tauri::State<'_, AppState>,
    id: i64,
) -> Result<Value, String> {
    data::damage_encounter_details(&state.database, id)
}
#[tauri::command]
pub fn damage_encounter_telemetry(
    state: tauri::State<'_, AppState>,
    id: i64,
) -> Result<Value, String> {
    data::damage_encounter_telemetry(&state.database, id)
}
#[tauri::command]
pub async fn damage_meter_snapshot(
    state: tauri::State<'_, AppState>,
    id: i64,
    names: Vec<String>,
    include_direct_spells: Option<bool>,
) -> Result<damage_meter::DamageMeterSnapshot, String> {
    let database = state.database.clone();
    let model = state.live_combat_model.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if include_direct_spells == Some(false) {
            return damage_meter::load_charts(
                &database,
                id,
                names,
                model.enabled().then_some(model.as_ref()),
            );
        }
        if model.enabled() {
            damage_meter::load_with_model(&database, id, names, &model)
        } else {
            damage_meter::load(&database, id, names)
        }
    })
    .await
    .map_err(|error| error.to_string())?
}
#[tauri::command]
pub async fn damage_direct_spell_snapshot(
    state: tauri::State<'_, AppState>,
    id: i64,
) -> Result<damage_meter::DirectSpellSnapshot, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        damage_meter::load_direct_spell_snapshot(&database, id)
    })
    .await
    .map_err(|error| error.to_string())?
}
#[tauri::command]
pub async fn damage_momentum_snapshot(
    state: tauri::State<'_, AppState>,
    id: i64,
) -> Result<Vec<damage_meter::MomentumDamageBucket>, String> {
    let database = state.database.clone();
    let model = state.live_combat_model.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if model.enabled() {
            damage_meter::load_momentum_with_model(&database, id, &model)
        } else {
            damage_meter::load_momentum(&database, id)
        }
    })
    .await
    .map_err(|error| error.to_string())?
}
#[tauri::command]
pub async fn damage_proc_evidence(
    state: tauri::State<'_, AppState>,
    encounter_id: i64,
    player_name: String,
) -> Result<proc_evidence::ProcEvidenceReport, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        proc_evidence::load(&database, encounter_id, &player_name)
    })
    .await
    .map_err(|error| error.to_string())?
}
#[tauri::command]
pub async fn dot_training_preview(
    state: tauri::State<'_, AppState>,
    text: String,
    active_character: String,
    project_all_ticks: bool,
) -> Result<dot_training::DotTrainingReport, String> {
    let spell_catalog = state.spell_catalog.clone();
    tauri::async_runtime::spawn_blocking(move || {
        dot_training::analyze(&spell_catalog, &text, &active_character, project_all_ticks)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn database_stats(
    state: tauri::State<'_, AppState>,
) -> Result<database_management::DatabaseStats, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || database_management::stats(&database))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn database_cleanup_preview(
    state: tauri::State<'_, AppState>,
    keep_days: u32,
) -> Result<database_management::CleanupPreview, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        database_management::preview_combat_retention(&database, keep_days)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn database_fight_purge_preview(
    state: tauri::State<'_, AppState>,
    keep_days: u32,
) -> Result<database_management::FightPurgePreview, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || {
        database_management::preview_fight_purge(&database, keep_days)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn database_protected_fights(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<database_management::ProtectedFight>, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || database_management::protected_fights(&database))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub fn app_revision(state: tauri::State<'_, AppState>) -> u64 {
    state.revision.load(Ordering::Relaxed)
}

#[tauri::command]
pub async fn global_status_snapshot(
    state: tauri::State<'_, AppState>,
    full_combat: Option<bool>,
) -> Result<Value, String> {
    let database = state.database.clone();
    let revision = Arc::clone(&state.revision);
    let cache = Arc::clone(&state.global_combat_cache);
    let model = Arc::clone(&state.live_combat_model);
    let tasks = state.tasks.clone();
    let full_combat = full_combat.unwrap_or(true);
    // Multiple windows share this cache, but neither SQLite reads nor the
    // cache lock should block the Tauri UI/IPC thread during combat bursts.
    tauri::async_runtime::spawn_blocking(move || {
        let revision = revision.load(Ordering::Acquire);
        let mut cache = cache
            .lock()
            .map_err(|_| "Global combat status cache is unavailable".to_owned())?;
        if full_combat {
            cache.last_full_request = Some(Instant::now());
        }
        // A visible popout and a non-combat main page must share one refresh,
        // rather than replacing each other's cache with alternating payloads.
        let load_full = full_combat
            || cache
                .last_full_request
                .is_some_and(|last| last.elapsed() < Duration::from_secs(2));
        let mut status = match cache.entry.as_ref() {
            Some((cached_revision, captured_at, cached_full, cached))
                if (!load_full || *cached_full)
                    && (captured_at.elapsed()
                        < Duration::from_millis(
                            if load_full
                                && cached["damageEncounters"].as_array().is_some_and(|rows| {
                                    rows.iter().any(|row| {
                                        row["liveChartCached"] == true && row["outcome"] == "active"
                                    })
                                })
                            {
                                400
                            } else {
                                750
                            },
                        )
                        || (*cached_revision == revision
                            && (captured_at.elapsed() < Duration::from_secs(1)
                                || !live_dps_needs_decay(cached)))) =>
            {
                if !full_combat && *cached_full {
                    data::compact_combat_projection(cached)
                } else {
                    cached.clone()
                }
            }
            _ => {
                let fresh = if model.enabled() {
                    data::global_combat_snapshot_with_model(&database, load_full, Some(&model))?
                } else {
                    data::global_combat_snapshot_mode(&database, load_full)?
                };
                let response = if !full_combat && load_full {
                    data::compact_combat_projection(&fresh)
                } else {
                    fresh.clone()
                };
                cache.entry = Some((revision, Instant::now(), load_full, fresh));
                response
            }
        };
        drop(cache);
        status["tasks"] =
            serde_json::to_value(tasks.snapshot()).map_err(|error| error.to_string())?;
        Ok(status)
    })
    .await
    .map_err(|error| error.to_string())?
}

fn live_dps_needs_decay(snapshot: &Value) -> bool {
    snapshot["damageEncounters"].as_array().is_some_and(|rows| {
        rows.iter().any(|row| {
            row["outcome"] == "active"
                && row["players"].as_array().is_some_and(|players| {
                    players
                        .iter()
                        .any(|player| player["recentDamage12"].as_u64().unwrap_or_default() > 0)
                })
        })
    })
}

#[tauri::command]
pub async fn friends_sync_snapshot(
    state: tauri::State<'_, AppState>,
) -> Result<friends_sync::FriendsSyncSnapshot, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || friends_sync::snapshot(&database))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn friends_sync_update(
    state: tauri::State<'_, AppState>,
    request: friends_sync::FriendsEditRequest,
) -> Result<friends_sync::FriendsEditResult, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || friends_sync::update(&database, request))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn friends_sync_apply(
    state: tauri::State<'_, AppState>,
    request: friends_sync::FriendsSyncRequest,
) -> Result<friends_sync::FriendsSyncResult, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || friends_sync::apply(&database, request))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn model_pack_status(
    state: tauri::State<'_, AppState>,
) -> Result<model_pack::ModelPackStatus, String> {
    let database = state.database.clone();
    tauri::async_runtime::spawn_blocking(move || model_pack::status(&database))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
pub async fn mutate_app(
    state: tauri::State<'_, AppState>,
    app_handle: tauri::AppHandle,
    request: MutationRequest,
) -> Result<Value, String> {
    let result = match request.action.as_str() {
        "update.check" => {
            let database = state.database.clone();
            tauri::async_runtime::spawn_blocking(move || services::check_for_update(&database))
                .await
                .map_err(|error| error.to_string())?
        }
        "market.refresh" => {
            let database = state.database.clone();
            tauri::async_runtime::spawn_blocking(move || services::refresh_market(&database))
                .await
                .map_err(|error| error.to_string())?
        }
        "modelPack.download" => {
            let database = state.database.clone();
            let tasks = state.tasks.clone();
            let handle = app_handle.clone();
            tasks.start(
                "model-pack-download",
                "Downloading character models",
                "Preparing model pack storage",
                None,
            );
            let _ = handle.emit("system-task-changed", "model-pack-download");
            let work_tasks = tasks.clone();
            let work_handle = handle.clone();
            let operation = tauri::async_runtime::spawn_blocking(move || {
                model_pack::download_base_pack(&database, |completed, total, detail| {
                    work_tasks.progress(
                        "model-pack-download",
                        detail,
                        Some(completed),
                        Some(total),
                    );
                    let _ = work_handle.emit("system-task-changed", "model-pack-download");
                })
            })
            .await
            .map_err(|error| error.to_string())?;
            let result = operation
                .and_then(|value| serde_json::to_value(value).map_err(|error| error.to_string()));
            tasks.finish("model-pack-download", &result, "Character model pack ready");
            let _ = handle.emit("system-task-changed", "model-pack-download");
            result
        }
        "modelPack.activate" => {
            let path = request
                .payload
                .get("path")
                .and_then(Value::as_str)
                .ok_or("path is required")?
                .to_owned();
            let database = state.database.clone();
            tauri::async_runtime::spawn_blocking(move || {
                model_pack::activate_directory(&database, &path)
            })
            .await
            .map_err(|error| error.to_string())?
            .and_then(|value| serde_json::to_value(value).map_err(|error| error.to_string()))
        }
        "modelPack.verify" => {
            let database = state.database.clone();
            tauri::async_runtime::spawn_blocking(move || model_pack::verify(&database))
                .await
                .map_err(|error| error.to_string())?
                .and_then(|value| serde_json::to_value(value).map_err(|error| error.to_string()))
        }
        "modelPack.disconnect" => model_pack::disconnect(&state.database)
            .and_then(|value| serde_json::to_value(value).map_err(|error| error.to_string())),
        "activityHistory.scan" => {
            let database = state.database.clone();
            state.tasks.start(
                "history-scan",
                "Scanning log history",
                "Reading configured log files",
                None,
            );
            let _ = app_handle.emit("system-task-changed", "history-scan");
            let result =
                tauri::async_runtime::spawn_blocking(move || runtime::scan_history(&database))
                    .await
                    .map_err(|error| error.to_string())?;
            state
                .tasks
                .finish("history-scan", &result, "Log history scan complete");
            let _ = app_handle.emit("system-task-changed", "history-scan");
            result
        }
        "damageTracker.rescan" => {
            let database = state.database.clone();
            let spell_catalog = state.spell_catalog.clone();
            let progress_handle = app_handle.clone();
            let progress_tasks = state.tasks.clone();
            progress_tasks.start(
                "damage-rescan",
                "Rebuilding damage history",
                "Discovering log files",
                None,
            );
            let _ = app_handle.emit("system-task-changed", "damage-rescan");
            let result = tauri::async_runtime::spawn_blocking(move || {
                runtime::rescan_damage(&database, spell_catalog, |progress| {
                    let detail = if progress.current_file.is_empty() {
                        "Discovering log files"
                    } else {
                        progress.current_file.as_str()
                    };
                    progress_tasks.progress(
                        "damage-rescan",
                        detail,
                        Some(progress.completed as u64),
                        Some(progress.total as u64),
                    );
                    let _ = progress_handle.emit("damage-rescan-progress", &progress);
                    let _ = progress_handle.emit("system-task-changed", "damage-rescan");
                })
            })
            .await
            .map_err(|error| error.to_string())?;
            state
                .tasks
                .finish("damage-rescan", &result, "Damage history rebuilt");
            let _ = app_handle.emit("system-task-changed", "damage-rescan");
            result
        }
        "planner.upload" => services::upload_exports(&state.database),
        "planner.uploadFiles" => services::upload_file_payloads(&state.database, &request.payload),
        "wts.export" => services::export_wts(
            &state.database,
            request
                .payload
                .get("id")
                .and_then(Value::as_i64)
                .ok_or("id is required")?,
        ),
        "database.backup" => services::backup(&state.database),
        "database.fightProtection" => database_management::set_fight_protection(
            &state.database,
            request
                .payload
                .get("id")
                .and_then(Value::as_i64)
                .ok_or("id is required")?,
            request
                .payload
                .get("protected")
                .and_then(Value::as_bool)
                .ok_or("protected is required")?,
        ),
        "database.combatPurge" => {
            let keep_days = request
                .payload
                .get("keepDays")
                .and_then(Value::as_u64)
                .ok_or("keepDays is required")? as u32;
            let database = state.database.clone();
            let purge_tasks = state.tasks.clone();
            let purge_handle = app_handle.clone();
            state.tasks.start(
                "combat-purge",
                "Backing up database",
                "Creating a safety backup before combat purge",
                None,
            );
            let _ = app_handle.emit("system-task-changed", "combat-purge");
            let operation = tauri::async_runtime::spawn_blocking(move || {
                let backup = services::backup_with_progress(&database, |completed, total| {
                    purge_tasks.progress(
                        "combat-purge",
                        "Creating a safety backup",
                        Some(completed),
                        Some(total),
                    );
                    let _ = purge_handle.emit("system-task-changed", "combat-purge");
                })?;
                purge_tasks.transition(
                    "combat-purge",
                    "Purging old combat fights",
                    "Deleting eligible fights in safe batches",
                    Some(0),
                    None,
                );
                let _ = purge_handle.emit("system-task-changed", "combat-purge");
                let result = database_management::purge_fights_with_progress(
                    &database,
                    keep_days,
                    |completed, total| {
                        purge_tasks.progress(
                            "combat-purge",
                            "Deleting eligible fights in safe batches",
                            Some(completed as u64),
                            Some(total as u64),
                        );
                        let _ = purge_handle.emit("system-task-changed", "combat-purge");
                    },
                )?;
                Ok::<_, String>((backup, result))
            })
            .await
            .map_err(|error| error.to_string())?;
            let (backup, result) = match operation {
                Ok(value) => {
                    state.tasks.finish(
                        "combat-purge",
                        &Ok(serde_json::json!({"completed":true})),
                        "Combat purge complete",
                    );
                    value
                }
                Err(error) => {
                    state.tasks.finish(
                        "combat-purge",
                        &Err::<Value, _>(error.clone()),
                        "Combat purge failed",
                    );
                    let _ = app_handle.emit("system-task-changed", "combat-purge");
                    return Err(error);
                }
            };
            let _ = app_handle.emit("system-task-changed", "combat-purge");
            let backup_path = backup.get("path").cloned().unwrap_or(Value::Null);
            let mut value = serde_json::to_value(&result).map_err(|error| error.to_string())?;
            value["backupPath"] = backup_path;
            Ok(value)
        }
        "database.deleteProtectedFights" => {
            let ids = request
                .payload
                .get("ids")
                .and_then(Value::as_array)
                .ok_or("ids are required")?
                .iter()
                .map(|value| value.as_i64().ok_or("Every fight id must be a number"))
                .collect::<Result<Vec<_>, _>>()?;
            let database = state.database.clone();
            let result = tauri::async_runtime::spawn_blocking(move || {
                database_management::delete_protected_fights(&database, &ids)
            })
            .await
            .map_err(|error| error.to_string())??;
            serde_json::to_value(result).map_err(|error| error.to_string())
        }
        "database.restore" => {
            let selected = PathBuf::from(
                request
                    .payload
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("path is required")?,
            );
            let target = state.database_path.clone();
            if state.restore_in_progress.swap(true, Ordering::AcqRel) {
                return Err("A database restore is already being prepared".into());
            }
            let tasks = state.tasks.clone();
            let handle = app_handle.clone();
            tasks.start(
                "database-restore",
                "Preparing database restore",
                "Validating and copying selected backup",
                None,
            );
            let _ = handle.emit("system-task-changed", "database-restore");
            let result = tauri::async_runtime::spawn_blocking(move || {
                let mut last_emit = Instant::now();
                let result = database_restore::stage(&target, &selected, |done, total| {
                    tasks.progress(
                        "database-restore",
                        "Copying backup pages",
                        Some(done),
                        Some(total),
                    );
                    if last_emit.elapsed() >= Duration::from_millis(250) || done == total {
                        let _ = handle.emit("system-task-changed", "database-restore");
                        last_emit = Instant::now();
                    }
                })
                .map(|_| serde_json::json!({"restartRequired":true}));
                tasks.finish(
                    "database-restore",
                    &result,
                    "Backup staged; restarting safely",
                );
                let _ = handle.emit("system-task-changed", "database-restore");
                result
            })
            .await
            .unwrap_or_else(|error| Err(error.to_string()));
            if result.is_ok() {
                app_handle.request_restart();
            } else {
                state.restore_in_progress.store(false, Ordering::Release);
            }
            result
        }
        _ => data::mutate(&state.database, &request.action, &request.payload),
    };
    if result.is_ok() {
        state.revision.fetch_add(1, Ordering::Relaxed);
        let _ = app_handle.emit("data-changed", request.action);
    }
    result
}

#[tauri::command]
pub fn bootstrap_status(state: tauri::State<'_, AppState>) -> BootstrapStatus {
    BootstrapStatus {
        app_version: env!("CARGO_PKG_VERSION"),
        platform: std::env::consts::OS,
        database_path: state.database_path.display().to_string(),
        database_ready: true,
        schema_version: state.schema_version,
        legacy_database: state.legacy_database,
    }
}

#[tauri::command]
pub fn parse_log_preview(line: String, active_character: String) -> Option<LogEvent> {
    parse_log_event(&line, &active_character)
}

#[tauri::command]
pub fn parse_inventory_preview(text: String) -> Vec<InventoryItem> {
    parse_inventory(&text)
}

#[tauri::command]
pub fn spell_info(
    state: tauri::State<'_, AppState>,
    spell_name: String,
) -> Result<SpellInfo, String> {
    state.spell_catalog.get(&spell_name)
}

#[tauri::command]
pub fn spell_catalog_entries(state: tauri::State<'_, AppState>) -> Result<Vec<SpellInfo>, String> {
    state.spell_catalog.list()
}

#[tauri::command]
pub fn spell_catalog_status(
    state: tauri::State<'_, AppState>,
) -> Result<SpellCatalogStatus, String> {
    state.spell_catalog.status()
}

#[tauri::command]
pub fn reload_spell_catalog(state: tauri::State<'_, AppState>) -> SpellCatalogStatus {
    state.spell_catalog.start_refresh()
}

#[cfg(test)]
mod tests {
    use super::clear_current_group;
    use crate::infrastructure::database::Database;

    #[test]
    fn combat_cache_expires_when_active_recent_dps_can_decay() {
        assert!(super::live_dps_needs_decay(
            &serde_json::json!({"damageEncounters":[{"outcome":"active","players":[{"recentDamage12":120}]}]})
        ));
        assert!(!super::live_dps_needs_decay(
            &serde_json::json!({"damageEncounters":[{"outcome":"active","players":[{"recentDamage12":0}]},{"outcome":"slain","players":[{"recentDamage12":120}]}]})
        ));
    }

    #[test]
    fn startup_clear_preserves_remembered_characters() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO known_members(name) VALUES('Youngman'),('Posed')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO current_group(member_id) SELECT id FROM known_members",
                [],
            )
            .unwrap();
        connection.execute_batch("INSERT INTO app_settings(key,value) VALUES('damage_target_character','Youngman'); INSERT INTO app_settings(key,value) VALUES('damage_target_encounter_id','99');").unwrap();
        drop(connection);

        clear_current_group(&database).unwrap();

        let connection = database.connect().unwrap();
        let active: i64 = connection
            .query_row("SELECT COUNT(*) FROM current_group", [], |row| row.get(0))
            .unwrap();
        let remembered: i64 = connection
            .query_row("SELECT COUNT(*) FROM known_members", [], |row| row.get(0))
            .unwrap();
        let target_preferences: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM app_settings WHERE key LIKE 'damage_target_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((active, remembered), (0, 2));
        assert_eq!(target_preferences, 0);
    }
}
