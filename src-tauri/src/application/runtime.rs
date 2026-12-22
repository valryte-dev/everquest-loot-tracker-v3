use crate::{
    application::{
        combat_metrics::{insert_or_get_damage_encounter, record_combat_attempt_start},
        data,
        dot_tracking::DotTracker,
        eq_time, ingestion_metrics,
        log_batch::{read_complete_record, HistoryBudget},
        quakes, services,
        system_tasks::TaskRegistry,
    },
    domain::log_events::{
        parse_envelope, parse_event_body, parse_log_event, ChatChannel, GroupChangeKind, LogEvent,
    },
    domain::merchant::{parse_listing_items, CatalogItem},
    infrastructure::{database::Database, spell_catalog::SpellCatalog},
};
use chrono::{Duration as ChronoDuration, NaiveDateTime};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File},
    io::{BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};
use tauri::Emitter;

#[path = "ingestion_coordinator.rs"]
mod ingestion_coordinator;

const BACKGROUND_BACKLOG_SCAN_INTERVAL: Duration = Duration::from_secs(5 * 60);
const DAMAGE_SUMMARY_BACKFILL_BATCH_SIZE: i64 = 25;
const DAMAGE_SUMMARY_BACKFILL_PAUSE: Duration = Duration::from_millis(100);
const LIVE_INGESTION_QUIET_SECONDS: i64 = 10;
const LIVE_INGESTION_DEFER_PAUSE: Duration = Duration::from_secs(1);
const WATCH_EVENT_QUEUE_CAPACITY: usize = 1;
const LIVE_BATCH_BYTES: u64 = 128 * 1024;
const LIVE_BATCH_LINES: u64 = 500;
const LIVE_BATCH_TIME: Duration = Duration::from_millis(75);
const LIVE_NOTIFY_INTERVAL: Duration = Duration::from_millis(250);

fn coalescing_watch_channel<T>() -> (mpsc::SyncSender<T>, mpsc::Receiver<T>) {
    mpsc::sync_channel(WATCH_EVENT_QUEUE_CAPACITY)
}

#[derive(Default)]
struct PendingWatchWork {
    log: Option<PathBuf>,
    exports: bool,
    reconcile: bool,
    error: Option<String>,
}

impl PendingWatchWork {
    fn observe(&mut self, event: notify::Result<notify::Event>) {
        match event {
            Ok(event) => {
                for path in event.paths {
                    if is_active_log(&path) {
                        self.log = Some(path);
                    } else if path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| {
                            let lower = name.to_ascii_lowercase();
                            lower.ends_with("-inventory.txt") || lower.ends_with("-spellbook.txt")
                        })
                    {
                        self.exports = true;
                    } else if event.kind.is_create() || event.kind.is_remove() {
                        self.reconcile = true;
                    }
                }
            }
            Err(error) => {
                self.reconcile = true;
                self.error = Some(error.to_string());
            }
        }
    }
}

fn live_ingestion_is_recent(
    connection: &rusqlite::Connection,
    quiet_seconds: i64,
) -> Result<bool, String> {
    let modifier = format!("-{} seconds", quiet_seconds.max(0));
    connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM app_settings
                WHERE key='last_log_read_at'
                  AND datetime(value)>=datetime('now',?)
            )",
            [modifier],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|error| error.to_string())
}

fn should_defer_maintenance(database: &Database) -> bool {
    if database.chart_demand_recent() {
        return true;
    }
    database
        .connect()
        .ok()
        .and_then(|connection| {
            live_ingestion_is_recent(&connection, LIVE_INGESTION_QUIET_SECONDS).ok()
        })
        .unwrap_or(false)
}

fn history_batch_pause(database: &Database) -> Duration {
    // Explicit/history catch-up jobs still make bounded progress, but give
    // visible combat reads a larger gap between their transactions.
    if database.chart_demand_recent() {
        Duration::from_millis(500)
    } else if should_defer_maintenance(database) {
        Duration::from_millis(25)
    } else {
        Duration::from_millis(5)
    }
}

pub fn start(
    database: Database,
    app_handle: tauri::AppHandle,
    revision: Arc<AtomicU64>,
    tasks: TaskRegistry,
    spell_catalog: SpellCatalog,
) {
    let backlog_database = database.clone();
    let backlog_app_handle = app_handle.clone();
    let backlog_revision = revision.clone();
    let upload_database = database.clone();
    let upload_app_handle = app_handle.clone();
    let upload_revision = revision.clone();
    let upload_tasks = tasks.clone();
    let summary_database = database.clone();
    let summary_app_handle = app_handle.clone();
    let summary_revision = revision.clone();
    let summary_tasks = tasks.clone();
    let watcher_tasks = tasks.clone();
    let (watcher_ready_tx, watcher_ready_rx) = mpsc::sync_channel(1);
    let (backlog_ready_tx, backlog_ready_rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("eq-runtime-watcher".into())
        .spawn(move || {
            watch(
                database,
                app_handle,
                revision,
                watcher_tasks,
                spell_catalog,
                Some(watcher_ready_tx),
            )
        })
        .expect("runtime watcher thread must start");
    thread::Builder::new()
        .name("eq-log-backlog-scanner".into())
        .spawn(move || {
            scan_log_backlog(
                backlog_database,
                backlog_app_handle,
                backlog_revision,
                tasks,
                watcher_ready_rx,
                backlog_ready_tx,
            )
        })
        .expect("log backlog scanner thread must start");
    thread::Builder::new()
        .name("planner-upload-worker".into())
        .spawn(move || {
            planner_upload_worker(
                upload_database,
                upload_app_handle,
                upload_revision,
                upload_tasks,
            )
        })
        .expect("planner upload worker thread must start");
    thread::Builder::new()
        .name("damage-summary-backfill".into())
        .spawn(move || {
            damage_summary_backfill_worker(
                summary_database,
                summary_app_handle,
                summary_revision,
                summary_tasks,
                backlog_ready_rx,
            )
        })
        .expect("damage summary backfill thread must start");
}

fn damage_summary_backfill_worker(
    database: Database,
    app_handle: tauri::AppHandle,
    revision: Arc<AtomicU64>,
    tasks: TaskRegistry,
    startup_ready: mpsc::Receiver<()>,
) {
    let _ = startup_ready.recv();
    let writer_guard = database.writer_guard();
    let Ok(connection) = database.connect() else {
        return;
    };
    let _ = connection.execute(
        "UPDATE damage_encounters SET outcome='disengaged',ended_at=last_damage_at
         WHERE outcome='active' AND datetime(last_damage_at)<datetime('now','-120 seconds')",
        [],
    );
    let total = connection
        .query_row(
            "SELECT COALESCE(MAX(id),0) FROM damage_encounters",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0);
    let mut cursor = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='damage_summary_backfill_cursor'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .ok()
        .flatten()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0);
    drop(connection);
    drop(writer_guard);
    if cursor >= total {
        return;
    }
    tasks.start(
        "damage-summary-backfill",
        "Optimizing damage history",
        "Preparing encounter summaries",
        Some(total as u64),
    );
    let _ = app_handle.emit("system-task-changed", "damage-summary-backfill");
    let result = (|| -> Result<serde_json::Value, String> {
        while cursor < total {
            if should_defer_maintenance(&database) {
                thread::sleep(LIVE_INGESTION_DEFER_PAUSE);
                continue;
            }
            let Some(_writer_guard) = database.try_writer_guard() else {
                thread::sleep(DAMAGE_SUMMARY_BACKFILL_PAUSE);
                continue;
            };
            let mut connection = database.connect().map_err(|error| error.to_string())?;
            let next = connection
                .query_row(
                    "SELECT COALESCE(MAX(id),?) FROM (
                    SELECT id FROM damage_encounters WHERE id>? ORDER BY id LIMIT ?
                 )",
                    params![cursor, cursor, DAMAGE_SUMMARY_BACKFILL_BATCH_SIZE],
                    |row| row.get::<_, i64>(0),
                )
                .map_err(|error| error.to_string())?;
            if next <= cursor {
                break;
            }
            let transaction = connection
                .transaction()
                .map_err(|error| error.to_string())?;
            transaction.execute(
                "INSERT OR REPLACE INTO damage_participant_summaries(encounter_id,attacker_name,total_damage,hit_count,first_damage_at,last_damage_at)
                 SELECT encounter_id,COALESCE(NULLIF(attacker_name,''),'Unknown'),SUM(damage),COUNT(*),MIN(happened_at),MAX(happened_at)
                 FROM damage_events WHERE encounter_id>? AND encounter_id<=?
                 GROUP BY encounter_id,COALESCE(NULLIF(attacker_name,''),'Unknown') COLLATE NOCASE",
                params![cursor,next],
            ).map_err(|error|error.to_string())?;
            transaction.execute(
                "INSERT OR REPLACE INTO damage_target_summaries(encounter_id,target_name,total_damage,hit_count,max_hit,first_damage_at,last_damage_at)
                 SELECT encounter_id,target_name,SUM(damage),COUNT(*),MAX(damage),MIN(happened_at),MAX(happened_at)
                 FROM damage_received_events WHERE encounter_id>? AND encounter_id<=?
                 GROUP BY encounter_id,target_name COLLATE NOCASE",
                params![cursor,next],
            ).map_err(|error|error.to_string())?;
            transaction
                .execute(
                    "INSERT INTO app_settings(key,value) VALUES('damage_summary_backfill_cursor',?)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    [next.to_string()],
                )
                .map_err(|error| error.to_string())?;
            transaction.commit().map_err(|error| error.to_string())?;
            drop(connection);
            drop(_writer_guard);
            cursor = next;
            tasks.progress(
                "damage-summary-backfill",
                &format!("Optimized through encounter {cursor}"),
                Some(cursor as u64),
                Some(total as u64),
            );
            let _ = app_handle.emit("system-task-changed", "damage-summary-backfill");
            thread::sleep(DAMAGE_SUMMARY_BACKFILL_PAUSE);
        }
        Ok(json!({"completed":cursor,"total":total}))
    })();
    tasks.finish(
        "damage-summary-backfill",
        &result,
        "Damage history optimized",
    );
    revision.fetch_add(1, Ordering::Relaxed);
    let _ = app_handle.emit("system-task-changed", "damage-summary-backfill");
    let _ = app_handle.emit("data-changed", "damage.summary");
}
fn planner_upload_worker(
    database: Database,
    app_handle: tauri::AppHandle,
    revision: Arc<AtomicU64>,
    tasks: TaskRegistry,
) {
    {
        let _writer_guard = database.writer_guard();
        if let Ok(connection) = database.connect() {
            let _ = connection.execute(
            "UPDATE planner_upload_jobs SET status='pending', updated_at=CURRENT_TIMESTAMP WHERE status='running'",
            [],
        );
        }
    }
    loop {
        let job = database.connect().ok().and_then(|connection| {
            connection
                .query_row(
                    "SELECT id,file_name,payload_text,attempts FROM planner_upload_jobs
                 WHERE status='pending' AND datetime(next_attempt_at)<=datetime('now')
                 ORDER BY id LIMIT 1",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                        ))
                    },
                )
                .optional()
                .ok()
                .flatten()
        });
        let Some((id, file_name, text, attempts)) = job else {
            thread::sleep(Duration::from_secs(2));
            continue;
        };
        let claimed = {
            let _writer_guard = database.writer_guard();
            database.connect().ok().and_then(|connection| {
            connection.execute(
                "UPDATE planner_upload_jobs SET status='running',updated_at=CURRENT_TIMESTAMP WHERE id=? AND status='pending'",
                [id],
            ).ok()
            }).unwrap_or(0) == 1
        };
        if !claimed {
            continue;
        }

        tasks.start(
            "planner-upload",
            "Uploading to P99 Planner",
            &file_name,
            Some(1),
        );
        let _ = app_handle.emit("system-task-changed", "planner-upload");
        let result = services::upload_file_payloads(
            &database,
            &json!({"files":[{"name":file_name,"text":text}]}),
        );
        {
            let _writer_guard = database.writer_guard();
            if let Ok(connection) = database.connect() {
                match &result {
                    Ok(value) => {
                        let url = value
                            .get("url")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let _=connection.execute(
                        "UPDATE planner_upload_jobs
                         SET status='completed',payload_text='',attempts=attempts+1,last_error='',review_url=?,updated_at=CURRENT_TIMESTAMP
                         WHERE id=?",
                        params![url,id],
                    );
                        let _=connection.execute(
                        "DELETE FROM planner_upload_jobs WHERE status='completed' AND datetime(updated_at)<datetime('now','-30 days')",
                        [],
                    );
                        log(&database,"info","planner","Uploaded export; the private review link is available on Import and System");
                    }
                    Err(error) => {
                        let delay =
                            (5_i64.saturating_mul(1_i64 << attempts.min(6) as u32)).min(300);
                        let modifier = format!("+{delay} seconds");
                        let _=connection.execute(
                        "UPDATE planner_upload_jobs
                         SET status='pending',attempts=attempts+1,last_error=?,next_attempt_at=datetime('now',?),updated_at=CURRENT_TIMESTAMP
                         WHERE id=?",
                        params![error,modifier,id],
                    );
                        log(
                            &database,
                            "error",
                            "planner",
                            &format!("Inventory upload failed; retrying automatically: {error}"),
                        );
                    }
                }
            }
        }
        tasks.finish("planner-upload", &result, "Planner upload complete");
        revision.fetch_add(1, Ordering::Relaxed);
        let _ = app_handle.emit("system-task-changed", "planner-upload");
        let _ = app_handle.emit("data-changed", "planner.upload");
    }
}
fn scan_log_backlog(
    database: Database,
    app_handle: tauri::AppHandle,
    revision: Arc<AtomicU64>,
    tasks: TaskRegistry,
    startup_ready: mpsc::Receiver<()>,
    startup_complete: mpsc::SyncSender<()>,
) {
    let _ = startup_ready.recv();
    let mut startup_complete = Some(startup_complete);
    let mut configured_root: Option<PathBuf> = None;
    let mut last_scan = SystemTime::UNIX_EPOCH;
    loop {
        let configured = configured_log_directory(&database);
        let directory_changed = configured != configured_root;
        let scan_due = last_scan
            .elapsed()
            .map_or(true, |elapsed| elapsed >= BACKGROUND_BACKLOG_SCAN_INTERVAL);
        if configured.as_ref().is_some_and(|path| path.is_dir())
            && (directory_changed || scan_due)
            && !should_defer_maintenance(&database)
        {
            tasks.start(
                "log-backlog",
                "Checking log backlog",
                "Scanning history and backfilling XP messages",
                None,
            );
            let _ = app_handle.emit("system-task-changed", "log-backlog");
            let result = scan_history(&database);
            match &result {
                Ok(summary) => {
                    let inserted = summary
                        .get("inserted")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    if inserted > 0 {
                        revision.fetch_add(1, Ordering::Relaxed);
                        let _ = app_handle.emit("data-changed", "log-backlog");
                    }
                }
                Err(error) => log(&database, "error", "history", error),
            }
            let inserted = result
                .as_ref()
                .ok()
                .and_then(|value| value.get("inserted"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            tasks.finish(
                "log-backlog",
                &result,
                &format!("Backlog current - {inserted} new events"),
            );
            let _ = app_handle.emit("system-task-changed", "log-backlog");
            last_scan = SystemTime::now();
        }
        if let Some(sender) = startup_complete.take() {
            let _ = sender.send(());
        }
        configured_root = configured;
        thread::sleep(Duration::from_secs(2));
    }
}

fn watch(
    database: Database,
    app_handle: tauri::AppHandle,
    revision: Arc<AtomicU64>,
    tasks: TaskRegistry,
    spell_catalog: SpellCatalog,
    mut startup_complete: Option<mpsc::SyncSender<()>>,
) {
    // A file append is only a wake-up signal: processing always reads the log from its
    // durable cursor through the latest complete line. Keeping every filesystem event adds
    // no information and can grow memory without bound when raid spam outpaces SQLite.
    let (event_tx, event_rx) = coalescing_watch_channel();
    let pending = Arc::new(Mutex::new(PendingWatchWork::default()));
    let callback_pending = Arc::clone(&pending);
    let mut watcher: RecommendedWatcher = match notify::recommended_watcher(move |event| {
        // Store work before sending the wake. A full channel is harmless, even
        // when the new notification belongs to a different file or feature.
        callback_pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .observe(event);
        let result = event_tx.try_send(());
        if ingestion_metrics::enabled() {
            ingestion_metrics::notification(matches!(result, Err(mpsc::TrySendError::Full(_))));
        }
    }) {
        Ok(watcher) => watcher,
        Err(error) => {
            log(&database, "error", "watcher", &error.to_string());
            return;
        }
    };
    let mut active_log: Option<PathBuf> = None;
    let mut offsets: HashMap<PathBuf, u64> = HashMap::new();
    let mut last_mob: HashMap<PathBuf, String> = HashMap::new();
    let mut export_signatures: HashMap<PathBuf, (u64, SystemTime)> = HashMap::new();
    let mut export_directory: Option<PathBuf> = None;
    let mut configured_root: Option<PathBuf> = None;
    let mut watched_logs: Option<PathBuf> = None;
    let mut watched_exports: Option<PathBuf> = None;
    let mut last_safety_poll: Option<Instant> = None;
    let mut last_config_check: Option<Instant> = None;
    let mut retry_at: Option<Instant> = None;
    let mut backlog = false;
    let mut folder_task_active = false;
    let mut last_folder_progress_emit: Option<Instant> = None;
    let mut dot_tracker = DotTracker::new(spell_catalog);
    let mut ingestion_session = ingestion_coordinator::LiveSession::default();
    let mut notifications = CommittedNotifications::default();
    loop {
        // Filesystem notifications can arrive hundreds of times per second during a raid.
        // The configured directory almost never changes, so do not reopen SQLite for every
        // notification just to reread the same app setting.
        let config_due =
            last_config_check.is_none_or(|last| last.elapsed() >= Duration::from_secs(2));
        let configured = if config_due {
            last_config_check = Some(Instant::now());
            configured_log_directory(&database)
        } else {
            configured_root.clone()
        };
        let mut force_poll = false;
        let needs_reconfigure = configured != configured_root
            || configured
                .as_ref()
                .is_some_and(|path| path.is_dir() && watched_logs.is_none())
            || configured.as_ref().is_some_and(|path| {
                services::output_directory(path).is_dir() && watched_exports.is_none()
            });
        if needs_reconfigure {
            configured_root = configured.clone();
            if let Some(path) = watched_logs.take() {
                let _ = watcher.unwatch(&path);
            }
            if let Some(path) = watched_exports.take() {
                let _ = watcher.unwatch(&path);
            }
            if let Some(path) = configured.filter(|path| path.is_dir()) {
                if watcher.watch(&path, RecursiveMode::NonRecursive).is_ok() {
                    watched_logs = Some(path.clone());
                }
                let output = services::output_directory(&path);
                if output.is_dir() && watcher.watch(&output, RecursiveMode::NonRecursive).is_ok() {
                    watched_exports = Some(output);
                }
            }
            force_poll = true;
        }
        let safety_due =
            last_safety_poll.is_none_or(|last| last.elapsed() >= Duration::from_secs(30));
        let retry_due = retry_at.is_some_and(|deadline| Instant::now() >= deadline);
        let event_received = if force_poll || safety_due || retry_due || backlog {
            false
        } else {
            let wait = retry_at.map_or(Duration::from_secs(2), |deadline| {
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(2))
            });
            match event_rx.recv_timeout(wait) {
                Ok(()) => true,
                Err(mpsc::RecvTimeoutError::Timeout) => false,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        };
        let safety_due =
            last_safety_poll.is_none_or(|last| last.elapsed() >= Duration::from_secs(30));
        let retry_due = retry_at.is_some_and(|deadline| Instant::now() >= deadline);
        if !(force_poll || event_received || safety_due || retry_due || backlog) {
            let tick_changed = {
                let _writer_guard = database.writer_guard();
                match flush_live_ticks(&database, &mut dot_tracker) {
                    Ok(changed) => changed > 0,
                    Err(error) => {
                        tracing::warn!(%error, "live DoT tick transaction failed; will retry");
                        false
                    }
                }
            };
            if tick_changed {
                revision.fetch_add(1, Ordering::Relaxed);
                let _ = app_handle.emit("data-changed", "damage.dot-tick");
            }
            continue;
        }
        if event_received {
            // Coalesce bursty filesystem notifications into one transaction. Live UI
            // snapshots update once per second, so 150 ms retains responsive meters while
            // sharply reducing WAL commits during raid-scale log spam.
            thread::sleep(Duration::from_millis(150));
        }
        // At most one redundant wake is drained; a continuous producer cannot
        // keep the consumer stuck in a receive loop. Pending work is separate.
        let _ = event_rx.try_recv();
        let mut work =
            std::mem::take(&mut *pending.lock().unwrap_or_else(|error| error.into_inner()));
        if let Some(error) = work.error {
            log(&database, "error", "watcher", &error);
        }
        let reconcile = force_poll || safety_due || retry_due || work.reconcile;
        // Finish the already selected source before switching its group context.
        // Preserve a newer log notification while draining the old file.
        let draining_previous =
            backlog && !force_poll && active_log.as_ref().is_some_and(|path| path.is_file());
        if draining_previous {
            if let Some(path) = work
                .log
                .take()
                .filter(|path| Some(path) != active_log.as_ref())
            {
                let mut pending = pending.lock().unwrap_or_else(|error| error.into_inner());
                if pending.log.is_none() {
                    pending.log = Some(path);
                }
            }
            work.log = active_log.clone();
        } else if safety_due && !force_poll {
            // A periodic reconciliation must actually rediscover the active log,
            // even if ordinary append notifications have never stopped arriving.
            work.log = None;
        }
        if force_poll {
            folder_task_active = true;
            last_folder_progress_emit = None;
            tasks.start(
                "folder-reconcile",
                "Reconciling configured folders",
                "Checking logs, inventory, and spellbook outputs",
                None,
            );
            let _ = app_handle.emit("system-task-changed", "folder-reconcile");
        }
        let poll_result = poll_with_dots(
            &database,
            &mut active_log,
            &mut offsets,
            &mut last_mob,
            &mut export_signatures,
            &mut export_directory,
            work.log.as_deref(),
            configured_root.as_deref(),
            reconcile || work.exports,
            reconcile,
            &mut dot_tracker,
            &mut ingestion_session,
        );
        let (poll_changed, live_changes) = match &poll_result {
            Ok(changes) => {
                retry_at = None;
                backlog = changes.live.backlog;
                // A deferred switch may have no wake left after backlog draining.
                if !backlog
                    && pending
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .log
                        .is_some()
                {
                    retry_at = Some(Instant::now());
                }
                (changes.changed, changes.live)
            }
            Err(error) => {
                log(&database, "error", "watcher", error);
                retry_at = Some(Instant::now() + Duration::from_millis(500));
                backlog = false;
                (false, LiveChangeSet::default())
            }
        };
        if folder_task_active && backlog {
            if let Some(path) = &active_log {
                let total = fs::metadata(path).ok().map(|metadata| metadata.len());
                let processed = offsets.get(path).copied();
                tasks.progress(
                    "folder-reconcile",
                    "Reading queued log bytes",
                    processed,
                    total,
                );
                if last_folder_progress_emit
                    .is_none_or(|last| last.elapsed() >= LIVE_NOTIFY_INTERVAL)
                {
                    last_folder_progress_emit = Some(Instant::now());
                    let _ = app_handle.emit("system-task-changed", "folder-reconcile");
                }
            }
        } else if folder_task_active {
            folder_task_active = false;
            let task_result = poll_result
                .map(|changes| json!({"changed":changes.changed}))
                .map_err(|error| error.to_string());
            tasks.finish(
                "folder-reconcile",
                &task_result,
                "Logs and output files are current",
            );
            let _ = app_handle.emit("system-task-changed", "folder-reconcile");
        }
        if !backlog {
            if let Some(sender) = startup_complete.take() {
                let _ = sender.send(());
            }
        }
        if reconcile && !draining_previous {
            last_safety_poll = Some(Instant::now());
        }
        if poll_changed {
            revision.fetch_add(1, Ordering::Relaxed);
            notifications.record(live_changes);
        }
        // Database batches are bounded for writer fairness, not for the UI.
        // During continuous backlog, group their committed scopes into a
        // bounded event rate; immediately publish the trailing idle update.
        if let Some(live_changes) = notifications.take_due(Instant::now(), backlog) {
            let _ = app_handle.emit("data-changed", "watcher");
            if live_changes.any {
                let _ = app_handle.emit("live-log-changed", live_changes.scopes());
            }
        }
    }
}

#[derive(Default)]
struct CommittedNotifications {
    pending: Option<LiveChangeSet>,
    last_sent: Option<Instant>,
}

impl CommittedNotifications {
    fn record(&mut self, changes: LiveChangeSet) {
        self.pending
            .get_or_insert_with(LiveChangeSet::default)
            .merge(changes);
    }

    fn take_due(&mut self, now: Instant, backlog: bool) -> Option<LiveChangeSet> {
        if backlog
            && self
                .last_sent
                .is_some_and(|last| now.saturating_duration_since(last) < LIVE_NOTIFY_INTERVAL)
        {
            return None;
        }
        let changes = self.pending.take()?;
        self.last_sent = Some(now);
        Some(changes)
    }
}

fn configured_log_directory(database: &Database) -> Option<PathBuf> {
    database
        .connect()
        .ok()?
        .query_row(
            "SELECT value FROM app_settings WHERE key='logs_directory'",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok()
        .map(PathBuf::from)
}

#[derive(Debug, Default, Clone, Copy)]
struct LiveChangeSet {
    any: bool,
    backlog: bool,
    activity: bool,
    damage: bool,
    experience: bool,
    linked: bool,
    loot: bool,
    map: bool,
    merchant: bool,
    shell: bool,
    spawn_timers: bool,
}

impl LiveChangeSet {
    fn observe(&mut self, event: &LogEvent) {
        self.any = true;
        match event {
            LogEvent::Loot { .. } => {
                self.loot = true;
                self.activity = true;
            }
            LogEvent::LevelChanged { .. } => {
                self.activity = true;
                self.experience = true;
            }
            LogEvent::ExperienceGained { .. } => {
                self.experience = true;
                self.spawn_timers = true;
            }
            LogEvent::ZoneChanged { .. } => {
                self.experience = true;
                self.map = true;
                self.spawn_timers = true;
            }
            LogEvent::PlayerLocation { .. } => self.map = true,
            LogEvent::MobSlain { .. } => {
                self.activity = true;
                self.damage = true;
                self.experience = true;
                self.spawn_timers = true;
            }
            LogEvent::SpawnTimerTrigger { .. } | LogEvent::Quake { .. } => self.spawn_timers = true,
            LogEvent::GroupChange { .. } | LogEvent::GroupCleared { .. } => {
                self.experience = true;
                self.shell = true;
            }
            LogEvent::LinkedItems { .. } => {
                self.linked = true;
                self.shell = true;
            }
            LogEvent::MerchantListing { .. } | LogEvent::DirectTell { .. } => {
                self.merchant = true;
            }
            LogEvent::TradeOffer { .. } => self.activity = true,
            LogEvent::GameTime { .. } => self.shell = true,
            LogEvent::PlayerDeath { .. }
            | LogEvent::Damage { .. }
            | LogEvent::ObservedMelee { .. }
            | LogEvent::IncomingDamage { .. }
            | LogEvent::ItemGlow { .. }
            | LogEvent::SpellCastStarted { .. }
            | LogEvent::SpellInterrupted { .. }
            | LogEvent::SpellResisted { .. }
            | LogEvent::CombatAttempt { .. }
            | LogEvent::PetAttack { .. }
            | LogEvent::ClericHealCall { .. }
            | LogEvent::GuildSlowCall { .. } => self.damage = true,
        }
    }

    fn merge(&mut self, other: Self) {
        self.any |= other.any;
        self.backlog |= other.backlog;
        self.activity |= other.activity;
        self.damage |= other.damage;
        self.experience |= other.experience;
        self.linked |= other.linked;
        self.loot |= other.loot;
        self.map |= other.map;
        self.merchant |= other.merchant;
        self.shell |= other.shell;
        self.spawn_timers |= other.spawn_timers;
    }

    fn scopes(self) -> Vec<&'static str> {
        [
            (self.activity, "activity"),
            (self.damage, "damage"),
            (self.experience, "experience"),
            (self.linked, "linked"),
            (self.loot, "loot"),
            (self.map, "map"),
            (self.merchant, "merchant"),
            (self.shell, "shell"),
            (self.spawn_timers, "spawnTimers"),
        ]
        .into_iter()
        .filter_map(|(changed, scope)| changed.then_some(scope))
        .collect()
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct PollChanges {
    changed: bool,
    live: LiveChangeSet,
}

#[cfg(test)]
fn poll(
    database: &Database,
    active_log: &mut Option<PathBuf>,
    offsets: &mut HashMap<PathBuf, u64>,
    last_mob: &mut HashMap<PathBuf, String>,
    exports: &mut HashMap<PathBuf, (u64, SystemTime)>,
    watched_export_directory: &mut Option<PathBuf>,
    preferred_log: Option<&Path>,
) -> Result<bool, String> {
    poll_internal(
        database,
        active_log,
        offsets,
        last_mob,
        exports,
        watched_export_directory,
        preferred_log,
        None,
        true,
        false,
        None,
        None,
    )
    .map(|changes| changes.changed)
}

#[allow(clippy::too_many_arguments)]
fn poll_with_dots(
    database: &Database,
    active_log: &mut Option<PathBuf>,
    offsets: &mut HashMap<PathBuf, u64>,
    last_mob: &mut HashMap<PathBuf, String>,
    exports: &mut HashMap<PathBuf, (u64, SystemTime)>,
    watched_export_directory: &mut Option<PathBuf>,
    preferred_log: Option<&Path>,
    configured_directory: Option<&Path>,
    scan_exports: bool,
    discover: bool,
    dot_tracker: &mut DotTracker,
    ingestion_session: &mut ingestion_coordinator::LiveSession,
) -> Result<PollChanges, String> {
    poll_internal(
        database,
        active_log,
        offsets,
        last_mob,
        exports,
        watched_export_directory,
        preferred_log,
        configured_directory,
        scan_exports,
        discover,
        Some(dot_tracker),
        Some(ingestion_session),
    )
}

#[allow(clippy::too_many_arguments)]
fn poll_internal(
    database: &Database,
    active_log: &mut Option<PathBuf>,
    offsets: &mut HashMap<PathBuf, u64>,
    last_mob: &mut HashMap<PathBuf, String>,
    exports: &mut HashMap<PathBuf, (u64, SystemTime)>,
    watched_export_directory: &mut Option<PathBuf>,
    preferred_log: Option<&Path>,
    configured_directory: Option<&Path>,
    scan_exports: bool,
    discover: bool,
    mut dot_tracker: Option<&mut DotTracker>,
    ingestion_session: Option<&mut ingestion_coordinator::LiveSession>,
) -> Result<PollChanges, String> {
    let mut changes = PollChanges::default();
    let directory = if let Some(directory) = configured_directory {
        directory.to_path_buf()
    } else {
        let connection = database.connect().map_err(|error| error.to_string())?;
        let directory: Option<String> = connection
            .query_row(
                "SELECT value FROM app_settings WHERE key='logs_directory'",
                [],
                |row| row.get(0),
            )
            .ok();
        let Some(directory) = directory else {
            return Ok(changes);
        };
        PathBuf::from(directory)
    };
    if !directory.is_dir() {
        return Ok(changes);
    }

    let preferred = preferred_log
        .or({
            if discover {
                None
            } else {
                active_log.as_deref()
            }
        })
        .filter(|path| {
            path.parent() == Some(directory.as_path()) && is_active_log(path) && path.is_file()
        })
        .map(Path::to_path_buf);
    let newest = if preferred.is_some() {
        preferred
    } else {
        let mut logs = fs::read_dir(&directory)
            .map_err(|error| error.to_string())?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| is_active_log(path))
            .collect::<Vec<_>>();
        logs.sort_by_key(|path| {
            fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH)
        });
        logs.pop()
    };
    if let Some(newest) = newest {
        if active_log.as_ref() != Some(&newest) {
            let _writer_guard = database.writer_guard();
            let character = character_from_log(&newest).unwrap_or_else(|| "Unknown".into());
            let connection = database.connect().map_err(|error| error.to_string())?;
            let previous: Option<String> = connection
                .query_row(
                    "SELECT value FROM app_settings WHERE key='active_character'",
                    [],
                    |r| r.get(0),
                )
                .ok();
            let character_changed = previous
                .as_deref()
                .is_some_and(|value| !value.eq_ignore_ascii_case(&character));
            if character_changed {
                connection
                    .execute_batch(
                        "DELETE FROM current_group;
                         DELETE FROM app_settings
                         WHERE key IN ('damage_target_character','damage_target_encounter_id');",
                    )
                    .map_err(|e| e.to_string())?;
            }
            connection
                .execute(
                    "INSERT INTO known_members(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                    [&character],
                )
                .map_err(|e| e.to_string())?;
            connection.execute("INSERT INTO app_settings(key,value) VALUES('active_character',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[&character]).map_err(|e|e.to_string())?;
            log_with(
                &connection,
                "info",
                "watcher",
                &format!("Active log: {} ({character})", newest.display()),
            );
            if !offsets.contains_key(&newest) {
                let size = fs::metadata(&newest).map(|m| m.len()).unwrap_or(0);
                let offset = initial_live_offset(database, &newest, size)?;
                offsets.insert(newest.clone(), offset);
            }
            *active_log = Some(newest.clone());
            if let Some(tracker) = dot_tracker.as_deref_mut() {
                tracker.clear_attribution();
            }
            changes.changed = true;
            changes.live.shell = true;
            changes.live.any = true;
        }
        let log_changes = if let Some(tracker) = dot_tracker {
            let live = if let Some(session) = ingestion_session {
                session.process(database, &newest, offsets, last_mob, tracker)?
            } else {
                process_log_internal(database, &newest, offsets, last_mob, Some(tracker))?
            };
            PollChanges {
                changed: live.any,
                live,
            }
        } else {
            let changed = process_log_internal(database, &newest, offsets, last_mob, None)?;
            PollChanges {
                changed: changed.any,
                live: changed,
            }
        };
        changes.changed |= log_changes.changed;
        changes.live.merge(log_changes.live);
    }
    let output = services::output_directory(&directory);
    if watched_export_directory.as_ref() != Some(&output) {
        exports.clear();
        reconcile_exports(database, &output, exports)?;
        *watched_export_directory = Some(output.clone());
        let _writer_guard = database.writer_guard();
        let connection = database.connect().map_err(|error| error.to_string())?;
        connection.execute("INSERT INTO app_settings(key,value) VALUES('export_directory',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[output.display().to_string()]).map_err(|error|error.to_string())?;
        log_with(
            &connection,
            "info",
            "watcher",
            &format!("Watching exports in {}", output.display()),
        );
        changes.changed = true;
    } else if scan_exports {
        changes.changed |= process_exports(database, &output, exports)?;
    }
    Ok(changes)
}

#[derive(Debug, Default, Clone, Copy)]
struct HistoryScanSummary {
    files: usize,
    pub inserted: usize,
}

#[derive(Debug, Default, Clone, Copy)]
struct HistoryScanNeeds {
    history: bool,
    experience: bool,
    deaths: bool,
    damage: bool,
}

impl HistoryScanNeeds {
    fn any(self) -> bool {
        self.history || self.experience || self.deaths || self.damage
    }
}

pub fn scan_history(database: &Database) -> Result<serde_json::Value, String> {
    let directory = configured_log_directory(database)
        .ok_or("Choose a Logs folder on the System page first")?;
    if !directory.is_dir() {
        return Err(format!(
            "Logs folder does not exist: {}",
            directory.display()
        ));
    }
    let summary = scan_history_directory(database, &directory)?;
    Ok(json!({"files":summary.files,"inserted":summary.inserted}))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExperienceHistoryProgress {
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub completed_files: usize,
    pub total_files: usize,
    pub current_file: String,
    pub inserted: usize,
    pub done: bool,
}

pub fn rebuild_experience_history(
    database: &Database,
    mut report: impl FnMut(ExperienceHistoryProgress),
) -> Result<serde_json::Value, String> {
    let directory = configured_log_directory(database)
        .ok_or("Choose a Logs folder on the System page first")?;
    if !directory.is_dir() {
        return Err(format!(
            "Logs folder does not exist: {}",
            directory.display()
        ));
    }
    {
        let _writer_guard = database.writer_guard();
        let mut connection = database.connect().map_err(|error| error.to_string())?;
        let transaction = connection.transaction().map_err(|e| e.to_string())?;
        transaction
            .execute("DELETE FROM experience_backfill_cursors", [])
            .map_err(|error| error.to_string())?;
        super::log_source_identity::rewind_scanner(
            &transaction,
            super::log_source_identity::Scanner::Experience,
        )?;
        transaction.commit().map_err(|e| e.to_string())?;
    }

    let mut paths = fs::read_dir(&directory)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| is_log(path))
        .collect::<Vec<_>>();
    paths.sort();

    let total_files = paths.len();
    let total_bytes = paths.iter().try_fold(0u64, |total, path| {
        fs::metadata(path)
            .map(|metadata| total.saturating_add(metadata.len()))
            .map_err(|error| error.to_string())
    })?;
    let mut inserted = 0usize;
    let mut completed_bytes = 0u64;
    report(ExperienceHistoryProgress {
        completed_bytes,
        total_bytes,
        completed_files: 0,
        total_files,
        current_file: String::new(),
        inserted,
        done: false,
    });
    let generation_writer = super::log_source_identity::generation_writer_enabled(database);
    let mut rebuilt_sources = HashSet::new();
    for (index, path) in paths.iter().enumerate() {
        let mut source = path.display().to_string();
        let size = fs::metadata(path).map_err(|error| error.to_string())?.len();
        let mut previous_offset = u64::MAX;
        let mut historical_group = HashSet::new();
        let mut skip_alias = false;
        {
            let _writer_guard = database.writer_guard();
            let mut connection = database.connect().map_err(|error| error.to_string())?;
            let transaction = connection.transaction().map_err(|e| e.to_string())?;
            if generation_writer {
                let mut file = File::open(path).map_err(|e| e.to_string())?;
                let actual_size = file.metadata().map_err(|e| e.to_string())?.len();
                let observation = super::log_source_identity::observe_scan_with_mode(
                    &transaction,
                    &mut file,
                    &source,
                    &character_from_log(path).unwrap_or_else(|| "Unknown".into()),
                    actual_size,
                    super::log_source_identity::Scanner::Experience,
                    0,
                    generation_writer,
                )?;
                source = observation.event_key;
                skip_alias = !rebuilt_sources.insert(source.clone());
            }
            if !skip_alias {
                transaction
                    .execute(
                        "DELETE FROM experience_gain_group_members
                     WHERE experience_gain_event_id IN (
                        SELECT id FROM experience_gain_events WHERE source_file=?
                     )",
                        [&source],
                    )
                    .map_err(|error| error.to_string())?;
            }
            transaction.commit().map_err(|e| e.to_string())?;
        }
        loop {
            if !skip_alias {
                inserted += scan_experience_backfill_file_with_group(
                    database,
                    path,
                    &mut historical_group,
                    generation_writer.then_some(source.as_str()),
                )?;
            }
            let connection = database.connect().map_err(|error| error.to_string())?;
            let offset = connection
                .query_row(
                    "SELECT byte_offset FROM experience_backfill_cursors WHERE source_file=?",
                    [&source],
                    |row| row.get::<_, u64>(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
                .unwrap_or(0);
            let file_done = skip_alias || offset >= size || offset == previous_offset;
            report(ExperienceHistoryProgress {
                completed_bytes: completed_bytes.saturating_add(offset.min(size)),
                total_bytes,
                completed_files: index + usize::from(file_done),
                total_files,
                current_file: path
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or_default()
                    .to_owned(),
                inserted,
                done: false,
            });
            if file_done {
                break;
            }
            previous_offset = offset;
        }
        completed_bytes = completed_bytes.saturating_add(size);
    }

    report(ExperienceHistoryProgress {
        completed_bytes: total_bytes,
        total_bytes,
        completed_files: total_files,
        total_files,
        current_file: String::new(),
        inserted,
        done: true,
    });
    Ok(json!({"files":paths.len(),"inserted":inserted}))
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DamageScanProgress {
    pub completed: usize,
    pub total: usize,
    pub current_file: String,
    inserted: usize,
    pub done: bool,
}

pub fn rescan_damage(
    database: &Database,
    spell_catalog: SpellCatalog,
    mut report: impl FnMut(DamageScanProgress),
) -> Result<serde_json::Value, String> {
    let directory = configured_log_directory(database)
        .ok_or("Choose a Logs folder on the System page first")?;
    if !directory.is_dir() {
        return Err(format!(
            "Logs folder does not exist: {}",
            directory.display()
        ));
    }
    let mut paths = fs::read_dir(&directory)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| is_log(path))
        .collect::<Vec<_>>();
    paths.sort();
    let total = paths.len();
    report(DamageScanProgress {
        completed: 0,
        total,
        current_file: String::new(),
        inserted: 0,
        done: false,
    });

    {
        let _writer_guard = database.writer_guard();
        let mut connection = database.connect().map_err(|error| error.to_string())?;
        let transaction = connection.transaction().map_err(|e| e.to_string())?;
        transaction
            .execute_batch(
                "DELETE FROM cleric_heal_calls;
                 DELETE FROM damage_encounters WHERE is_protected=0;
                 DELETE FROM damage_scan_cursors;",
            )
            .map_err(|error| error.to_string())?;
        super::log_source_identity::rewind_scanner(
            &transaction,
            super::log_source_identity::Scanner::Damage,
        )?;
        transaction.commit().map_err(|e| e.to_string())?;
    }

    let mut inserted = 0;
    for (index, path) in paths.iter().enumerate() {
        let mut dot_tracker = DotTracker::new(spell_catalog.clone());
        inserted += scan_damage_file_with_dots(database, path, &mut dot_tracker)?;
        report(DamageScanProgress {
            completed: index + 1,
            total,
            current_file: path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or_default()
                .to_owned(),
            inserted,
            done: false,
        });
    }
    let connection = database.connect().map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('damage_tracker_last_scan_at',CURRENT_TIMESTAMP)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('damage_tracker_files_scanned',?)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [paths.len().to_string()],
        )
        .map_err(|error| error.to_string())?;
    log_with(
        &connection,
        "info",
        "damage",
        &format!(
            "Rebuilt {inserted} combat and CH-chain events from {} character logs",
            paths.len()
        ),
    );
    report(DamageScanProgress {
        completed: total,
        total,
        current_file: String::new(),
        inserted,
        done: true,
    });
    Ok(json!({"files":paths.len(),"inserted":inserted}))
}

fn scan_history_directory(
    database: &Database,
    directory: &Path,
) -> Result<HistoryScanSummary, String> {
    let mut paths = fs::read_dir(directory)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| is_log(path))
        .collect::<Vec<_>>();
    paths.sort();

    let connection = database.connect().map_err(|error| error.to_string())?;
    let generation_writer = super::log_source_identity::generation_writer_enabled(database);
    let shadow = super::log_source_identity::enabled() || generation_writer;
    let mut planned = Vec::with_capacity(paths.len());
    for path in paths {
        let size = fs::metadata(&path)
            .map_err(|error| error.to_string())?
            .len();
        let source = path.display().to_string();
        let cursors = connection
            .query_row(
                "SELECT
                    COALESCE((SELECT byte_offset FROM log_history_cursors WHERE source_file=?1),0),
                    COALESCE((SELECT byte_offset FROM experience_backfill_cursors WHERE source_file=?1),0),
                    COALESCE((SELECT byte_offset FROM death_report_scan_cursors WHERE source_file=?1),0),
                    COALESCE((SELECT byte_offset FROM damage_scan_cursors WHERE source_file=?1),0)",
                [&source],
                |row| {
                    Ok((
                        row.get::<_, u64>(0)?,
                        row.get::<_, u64>(1)?,
                        row.get::<_, u64>(2)?,
                        row.get::<_, u64>(3)?,
                    ))
                },
            )
            .map_err(|error| error.to_string())?;
        let needs = HistoryScanNeeds {
            history: cursors.0 != size,
            experience: cursors.1 != size,
            deaths: cursors.2 != size,
            damage: cursors.3 != size,
        };
        planned.push((path, needs, shadow.then_some((size, cursors))));
    }
    drop(connection);

    let mut summary = HistoryScanSummary {
        files: planned.len(),
        inserted: 0,
    };
    for (path, mut needs, shadow_current) in planned {
        if let Some((size, cursors)) = shadow_current {
            use super::log_source_identity::Scanner;
            let scanners = [
                (Scanner::History, cursors.0),
                (Scanner::Experience, cursors.1),
                (Scanner::Deaths, cursors.2),
                (Scanner::Damage, cursors.3),
            ];
            let idle: Vec<_> = scanners
                .into_iter()
                .filter(|(_, offset)| generation_writer || *offset == size)
                .collect();
            if !idle.is_empty() {
                let mut file = File::open(&path).map_err(|e| e.to_string())?;
                let actual_size = file.metadata().map_err(|e| e.to_string())?.len();
                let _guard = database.writer_guard();
                let mut connection = database.connect().map_err(|e| e.to_string())?;
                let transaction = connection.transaction().map_err(|e| e.to_string())?;
                let observed = super::log_source_identity::observe_idle_scans(
                    &transaction,
                    &mut file,
                    &path.display().to_string(),
                    &character_from_log(&path).unwrap_or_else(|| "Unknown".into()),
                    actual_size,
                    &idle,
                    generation_writer,
                )?;
                transaction.commit().map_err(|e| e.to_string())?;
                if generation_writer {
                    for (scanner, offset) in observed {
                        let needed = offset < actual_size;
                        match scanner {
                            Scanner::History => needs.history = needed,
                            Scanner::Experience => needs.experience = needed,
                            Scanner::Deaths => needs.deaths = needed,
                            Scanner::Damage => needs.damage = needed,
                        }
                    }
                }
            }
        }
        if !needs.any() {
            continue;
        }
        if !shadow && ingestion_coordinator::unified_history_enabled() {
            let (inserted, complete) = ingestion_coordinator::scan_aligned(database, &path)?;
            summary.inserted += inserted;
            if complete {
                continue;
            }
            // Recheck all independent cursors after partially coordinated work.
            needs = HistoryScanNeeds {
                history: true,
                experience: true,
                deaths: true,
                damage: true,
            };
        }
        if needs.history {
            summary.inserted += scan_history_file(database, &path)?;
        }
        if needs.experience {
            summary.inserted += scan_experience_backfill_file(database, &path)?;
        }
        if needs.deaths {
            summary.inserted += scan_death_report_file(database, &path)?;
        }
        if needs.damage {
            summary.inserted += scan_damage_file(database, &path)?;
        }
    }

    let connection = database.connect().map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('activity_history_last_scan_at',CURRENT_TIMESTAMP)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('activity_history_files_scanned',?)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [summary.files.to_string()],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('death_reports_last_scan_at',CURRENT_TIMESTAMP)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('death_report_files_scanned',?)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [summary.files.to_string()],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('damage_tracker_last_scan_at',CURRENT_TIMESTAMP)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('damage_tracker_files_scanned',?)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [summary.files.to_string()],
        )
        .map_err(|error| error.to_string())?;
    if summary.inserted > 0 {
        log_with(
            &connection,
            "info",
            "history",
            &format!(
                "Archived {} event{} from {} character log{}",
                summary.inserted,
                if summary.inserted == 1 { "" } else { "s" },
                summary.files,
                if summary.files == 1 { "" } else { "s" }
            ),
        );
    }
    Ok(summary)
}

fn scan_history_file(database: &Database, path: &Path) -> Result<usize, String> {
    drain_history_batches(database, path, |end| {
        scan_history_batch(database, path, end)
    })
}

fn drain_history_batches(
    database: &Database,
    path: &Path,
    mut batch: impl FnMut(u64) -> Result<(usize, bool), String>,
) -> Result<usize, String> {
    let end = fs::metadata(path).map_err(|error| error.to_string())?.len();
    let mut total = 0;
    loop {
        let (inserted, more) = batch(end)?;
        total += inserted;
        if !more {
            return Ok(total);
        }
        // The batch returned after committing and dropping the writer guard.
        // Yield for live and interactive writes, without starving history forever.
        thread::sleep(history_batch_pause(database));
    }
}

#[allow(clippy::too_many_arguments)]
fn begin_scan_shadow(
    database: &Database,
    connection: &rusqlite::Connection,
    file: &mut File,
    source: &str,
    character: &str,
    size: u64,
    offset: u64,
    scanner: super::log_source_identity::Scanner,
) -> Result<Option<super::log_source_identity::ScanObservation>, String> {
    let generation_writer = super::log_source_identity::generation_writer_enabled(database);
    if !super::log_source_identity::enabled() && !generation_writer {
        return Ok(None);
    }
    let observation = super::log_source_identity::observe_scan_with_mode(
        connection,
        file,
        source,
        character,
        size,
        scanner,
        offset,
        generation_writer,
    )?;
    Ok((generation_writer || observation.agrees(offset)).then_some(observation))
}

fn scan_identity(
    database: &Database,
    source: &mut String,
    offset: &mut u64,
    observation: Option<&super::log_source_identity::ScanObservation>,
) -> bool {
    if !super::log_source_identity::generation_writer_enabled(database) {
        return false;
    }
    if let Some(observation) = observation {
        let changed = *offset != observation.offset || *source != observation.event_key;
        *offset = observation.offset;
        source.clone_from(&observation.event_key);
        changed
    } else {
        false
    }
}

fn finish_scan_shadow(
    connection: &rusqlite::Connection,
    observation: Option<super::log_source_identity::ScanObservation>,
    file: &mut File,
    end: u64,
) -> Result<(), String> {
    if let Some(observation) = observation {
        super::log_source_identity::commit_scan(connection, &observation, file, end)?;
    }
    Ok(())
}

fn scan_history_batch(database: &Database, path: &Path, end: u64) -> Result<(usize, bool), String> {
    let character = character_from_log(path).unwrap_or_else(|| "Unknown".into());
    let mut source = path.display().to_string();
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let size = file.metadata().map_err(|error| error.to_string())?.len();
    let _writer_guard = database.writer_guard();
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let saved_offset = connection
        .query_row(
            "SELECT byte_offset FROM log_history_cursors WHERE source_file=?",
            [&source],
            |row| row.get::<_, u64>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .unwrap_or(0);
    let mut line_offset = if size < saved_offset { 0 } else { saved_offset };
    let end = end.min(size);
    if line_offset >= end
        && !super::log_source_identity::enabled()
        && !super::log_source_identity::generation_writer_enabled(database)
    {
        return Ok((0, false));
    }
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let mut shadow = begin_scan_shadow(
        database,
        &transaction,
        &mut file,
        &source,
        &character,
        size,
        line_offset,
        super::log_source_identity::Scanner::History,
    )?;
    scan_identity(database, &mut source, &mut line_offset, shadow.as_ref());
    if line_offset >= end {
        transaction.commit().map_err(|e| e.to_string())?;
        return Ok((0, false));
    }
    file.seek(SeekFrom::Start(line_offset))
        .map_err(|error| error.to_string())?;
    let mut reader = BufReader::new(file.take(end - line_offset));
    let mut inserted = 0;
    let mut line_bytes = Vec::new();
    let mut budget = HistoryBudget::new(line_offset);
    let mut more = false;
    while let Some(record) =
        read_complete_record(&mut reader, &mut line_bytes).map_err(|error| error.to_string())?
    {
        if record.oversized {
            tracing::warn!(source_file=%source, line_offset, bytes=record.bytes, "oversized history record skipped");
        }
        let text = String::from_utf8_lossy(&line_bytes);
        let line = text.trim_end_matches(['\r', '\n']);
        if let Some(event) = parse_log_event(line, &character) {
            inserted += record_activity_event(
                &transaction,
                &source,
                line_offset as i64,
                line,
                &character,
                &event,
            )?;
        }
        if let Some(observation) = shadow.as_mut() {
            observation.record(&line_bytes, record.bytes);
        }
        line_offset += record.bytes;
        if budget.record(line_offset) {
            more = line_offset < end;
            break;
        }
    }
    finish_scan_shadow(
        &transaction,
        shadow,
        reader.get_mut().get_mut(),
        line_offset,
    )?;
    transaction
        .execute(
            "INSERT INTO log_history_cursors(source_file,character_name,byte_offset,file_size,scanned_at)
             VALUES(?,?,?,?,CURRENT_TIMESTAMP)
             ON CONFLICT(source_file) DO UPDATE SET
                character_name=excluded.character_name,
                byte_offset=excluded.byte_offset,
                file_size=excluded.file_size,
                scanned_at=excluded.scanned_at",
            params![source, character, line_offset, size],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok((inserted, more))
}

fn scan_experience_backfill_file(database: &Database, path: &Path) -> Result<usize, String> {
    let mut unused_group = HashSet::new();
    drain_history_batches(database, path, |end| {
        scan_experience_backfill_batch(database, path, &mut unused_group, false, end, None)
    })
}

fn scan_experience_backfill_file_with_group(
    database: &Database,
    path: &Path,
    group: &mut HashSet<String>,
    expected_source: Option<&str>,
) -> Result<usize, String> {
    let end = fs::metadata(path).map_err(|error| error.to_string())?.len();
    let before = group.clone();
    let result = scan_experience_backfill_batch(database, path, group, true, end, expected_source);
    if result.is_err() {
        *group = before;
    }
    result.map(|(inserted, _)| inserted)
}

fn scan_experience_backfill_batch(
    database: &Database,
    path: &Path,
    historical_group: &mut HashSet<String>,
    track_group: bool,
    end: u64,
    expected_source: Option<&str>,
) -> Result<(usize, bool), String> {
    let character = character_from_log(path).unwrap_or_else(|| "Unknown".into());
    let mut source = path.display().to_string();
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let size = file.metadata().map_err(|error| error.to_string())?.len();
    let _writer_guard = database.writer_guard();
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let saved_offset = connection
        .query_row(
            "SELECT byte_offset FROM experience_backfill_cursors WHERE source_file=?",
            [&source],
            |row| row.get::<_, u64>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .unwrap_or(0);
    let mut line_offset = if size < saved_offset { 0 } else { saved_offset };
    let end = end.min(size);
    if line_offset >= end
        && !super::log_source_identity::enabled()
        && !super::log_source_identity::generation_writer_enabled(database)
    {
        return Ok((0, false));
    }
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let mut shadow = begin_scan_shadow(
        database,
        &transaction,
        &mut file,
        &source,
        &character,
        size,
        line_offset,
        super::log_source_identity::Scanner::Experience,
    )?;
    scan_identity(database, &mut source, &mut line_offset, shadow.as_ref());
    if expected_source.is_some_and(|expected| expected != source) {
        return Err("Log generation changed during experience rebuild; retry the rebuild".into());
    }
    if line_offset >= end {
        transaction.commit().map_err(|e| e.to_string())?;
        return Ok((0, false));
    }
    file.seek(SeekFrom::Start(line_offset))
        .map_err(|error| error.to_string())?;
    let mut reader = BufReader::new(file.take(end - line_offset));
    let mut inserted = 0;
    let mut line_bytes = Vec::new();
    let mut budget = HistoryBudget::new(line_offset);
    let mut more = false;
    while let Some(record) =
        read_complete_record(&mut reader, &mut line_bytes).map_err(|error| error.to_string())?
    {
        if record.oversized {
            tracing::warn!(source_file=%source,line_offset,bytes=record.bytes,"oversized experience record skipped");
        }
        let text = String::from_utf8_lossy(&line_bytes);
        let line = text.trim_end_matches(['\r', '\n']);
        if let Some(event) = parse_log_event(line, &character) {
            match event {
                LogEvent::GroupChange {
                    character: member,
                    change,
                    ..
                } if track_group => match change {
                    GroupChangeKind::Left => {
                        historical_group.retain(|name| !name.eq_ignore_ascii_case(&member));
                    }
                    GroupChangeKind::Joined | GroupChangeKind::Spoke => {
                        historical_group.insert(member);
                        historical_group.insert(character.clone());
                    }
                },
                LogEvent::GroupCleared { .. } if track_group => historical_group.clear(),
                LogEvent::ExperienceGained { happened_at } => {
                    inserted += record_experience_gain_event(
                        &transaction,
                        &source,
                        line_offset as i64,
                        line,
                        &character,
                        happened_at,
                        false,
                    )?;
                    if track_group {
                        let event_id: i64 = transaction
                            .query_row(
                                "SELECT id FROM experience_gain_events
                                 WHERE source_file=? AND source_offset=?",
                                params![source, line_offset as i64],
                                |row| row.get(0),
                            )
                            .map_err(|error| error.to_string())?;
                        transaction
                            .execute(
                                "INSERT OR IGNORE INTO experience_gain_group_members(
                                    experience_gain_event_id,member_name
                                 ) VALUES(?,?)",
                                params![event_id, character],
                            )
                            .map_err(|error| error.to_string())?;
                        for member in historical_group.iter() {
                            transaction
                                .execute(
                                    "INSERT OR IGNORE INTO experience_gain_group_members(
                                        experience_gain_event_id,member_name
                                     ) VALUES(?,?)",
                                    params![event_id, member],
                                )
                                .map_err(|error| error.to_string())?;
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(observation) = shadow.as_mut() {
            observation.record(&line_bytes, record.bytes);
        }
        line_offset += record.bytes;
        if budget.record(line_offset) {
            more = line_offset < end;
            break;
        }
    }
    finish_scan_shadow(
        &transaction,
        shadow,
        reader.get_mut().get_mut(),
        line_offset,
    )?;
    transaction
        .execute(
            "INSERT INTO experience_backfill_cursors(
                source_file,character_name,byte_offset,file_size,scanned_at
             ) VALUES(?,?,?,?,CURRENT_TIMESTAMP)
             ON CONFLICT(source_file) DO UPDATE SET
                character_name=excluded.character_name,
                byte_offset=excluded.byte_offset,
                file_size=excluded.file_size,
                scanned_at=excluded.scanned_at",
            params![source, character, line_offset, size],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok((inserted, more))
}

fn scan_death_report_file(database: &Database, path: &Path) -> Result<usize, String> {
    drain_history_batches(database, path, |end| {
        scan_death_report_batch(database, path, end)
    })
}

fn scan_death_report_batch(
    database: &Database,
    path: &Path,
    end: u64,
) -> Result<(usize, bool), String> {
    const CONTEXT_LINES: usize = 30;

    let character = character_from_log(path).unwrap_or_else(|| "Unknown".into());
    let mut source = path.display().to_string();
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let size = file.metadata().map_err(|error| error.to_string())?.len();
    let _writer_guard = database.writer_guard();
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let saved = connection
        .query_row(
            "SELECT byte_offset,context_json FROM death_report_scan_cursors WHERE source_file=?",
            [&source],
            |row| Ok((row.get::<_, u64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let (mut line_offset, mut context) = match saved {
        Some((offset, raw_context)) if offset <= size => {
            let lines = serde_json::from_str::<Vec<String>>(&raw_context).unwrap_or_default();
            (offset, VecDeque::from(lines))
        }
        _ => (0, VecDeque::new()),
    };
    while context.len() > CONTEXT_LINES {
        context.pop_front();
    }
    let end = end.min(size);
    if line_offset >= end
        && !super::log_source_identity::enabled()
        && !super::log_source_identity::generation_writer_enabled(database)
    {
        return Ok((0, false));
    }
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let mut shadow = begin_scan_shadow(
        database,
        &transaction,
        &mut file,
        &source,
        &character,
        size,
        line_offset,
        super::log_source_identity::Scanner::Deaths,
    )?;
    if scan_identity(database, &mut source, &mut line_offset, shadow.as_ref()) {
        // Context is valid only at the canonical generation's committed offset.
        let raw_context = transaction.query_row(
            "SELECT context_json FROM death_report_scan_cursors WHERE source_file=? AND byte_offset=?",
            params![source,line_offset],
            |row| row.get::<_, String>(0),
        ).optional().map_err(|error| error.to_string())?;
        context = VecDeque::from(
            raw_context
                .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                .unwrap_or_default(),
        );
        while context.len() > CONTEXT_LINES {
            context.pop_front();
        }
    }
    if line_offset >= end {
        transaction.commit().map_err(|e| e.to_string())?;
        return Ok((0, false));
    }
    file.seek(SeekFrom::Start(line_offset))
        .map_err(|error| error.to_string())?;
    let mut reader = BufReader::new(file.take(end - line_offset));
    let mut inserted = 0;
    let mut line_bytes = Vec::new();
    let mut budget = HistoryBudget::new(line_offset);
    let mut more = false;
    while let Some(record) =
        read_complete_record(&mut reader, &mut line_bytes).map_err(|error| error.to_string())?
    {
        let text = String::from_utf8_lossy(&line_bytes);
        let line = if record.oversized {
            format!("[Oversized log record: {} bytes]", record.bytes)
        } else {
            text.trim_end_matches(['\r', '\n']).to_owned()
        };
        inserted += record_historical_death_event(
            &transaction,
            &source,
            line_offset as i64,
            &line,
            &character,
            parse_log_event(&line, &character),
            &context,
        )?;
        context.push_back(line);
        while context.len() > CONTEXT_LINES {
            context.pop_front();
        }
        if let Some(observation) = shadow.as_mut() {
            observation.record(&line_bytes, record.bytes);
        }
        line_offset += record.bytes;
        if budget.record(line_offset) {
            more = line_offset < end;
            break;
        }
    }

    let context_json = serde_json::to_string(&context.iter().cloned().collect::<Vec<_>>())
        .map_err(|error| error.to_string())?;
    finish_scan_shadow(
        &transaction,
        shadow,
        reader.get_mut().get_mut(),
        line_offset,
    )?;
    transaction
        .execute(
            "INSERT INTO death_report_scan_cursors(
                source_file,character_name,byte_offset,file_size,context_json,scanned_at
             ) VALUES(?,?,?,?,?,CURRENT_TIMESTAMP)
             ON CONFLICT(source_file) DO UPDATE SET
                character_name=excluded.character_name,
                byte_offset=excluded.byte_offset,
                file_size=excluded.file_size,
                context_json=excluded.context_json,
                scanned_at=excluded.scanned_at",
            params![source, character, line_offset, size, context_json],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok((inserted, more))
}

fn record_historical_death_event(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    line: &str,
    character: &str,
    event: Option<LogEvent>,
    context: &VecDeque<String>,
) -> Result<usize, String> {
    let mut inserted = 0;
    if let Some(LogEvent::PlayerDeath {
        happened_at,
        killer_name,
    }) = event
    {
        let created = connection
            .execute(
                "INSERT OR IGNORE INTO death_reports(
                        happened_at,character_name,killer_name,raw_line,source_file,source_offset
                     ) VALUES(?,?,?,?,?,?)",
                params![
                    happened_at.to_string(),
                    character,
                    killer_name,
                    line,
                    source,
                    source_offset
                ],
            )
            .map_err(|error| error.to_string())?;
        if created > 0 {
            let report_id = connection.last_insert_rowid();
            for (index, context_line) in context.iter().enumerate() {
                connection
                    .execute(
                        "INSERT INTO death_report_entries(
                                death_report_id,sequence_number,raw_line
                             ) VALUES(?,?,?)",
                        params![report_id, index as i64 + 1, context_line],
                    )
                    .map_err(|error| error.to_string())?;
            }
            inserted += 1;
        }
    }
    Ok(inserted)
}

fn scan_damage_file(database: &Database, path: &Path) -> Result<usize, String> {
    scan_damage_file_internal(database, path, None)
}

pub(super) fn scan_damage_file_with_dots(
    database: &Database,
    path: &Path,
    dot_tracker: &mut DotTracker,
) -> Result<usize, String> {
    scan_damage_file_internal(database, path, Some(dot_tracker))
}

fn scan_damage_file_internal(
    database: &Database,
    path: &Path,
    mut dot_tracker: Option<&mut DotTracker>,
) -> Result<usize, String> {
    drain_history_batches(database, path, |end| {
        let checkpoint = dot_tracker.as_ref().map(|tracker| tracker.checkpoint());
        let result = scan_damage_batch(database, path, end, dot_tracker.as_deref_mut());
        if result.is_err() {
            if let (Some(tracker), Some(checkpoint)) = (dot_tracker.as_deref_mut(), checkpoint) {
                tracker.restore(checkpoint);
            }
        }
        result
    })
}

fn scan_damage_batch(
    database: &Database,
    path: &Path,
    end: u64,
    mut dot_tracker: Option<&mut DotTracker>,
) -> Result<(usize, bool), String> {
    let character = character_from_log(path).unwrap_or_else(|| "Unknown".into());
    let mut source = path.display().to_string();
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let size = file.metadata().map_err(|error| error.to_string())?.len();
    let _writer_guard = database.writer_guard();
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let saved_offset = connection
        .query_row(
            "SELECT byte_offset FROM damage_scan_cursors WHERE source_file=?",
            [&source],
            |row| row.get::<_, u64>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?
        .unwrap_or(0);
    let mut line_offset = if size < saved_offset { 0 } else { saved_offset };
    let end = end.min(size);
    if line_offset >= end
        && !super::log_source_identity::enabled()
        && !super::log_source_identity::generation_writer_enabled(database)
    {
        return Ok((0, false));
    }
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let mut shadow = begin_scan_shadow(
        database,
        &transaction,
        &mut file,
        &source,
        &character,
        size,
        line_offset,
        super::log_source_identity::Scanner::Damage,
    )?;
    scan_identity(database, &mut source, &mut line_offset, shadow.as_ref());
    if line_offset >= end {
        transaction.commit().map_err(|e| e.to_string())?;
        return Ok((0, false));
    }
    if super::log_source_identity::generation_writer_enabled(database) {
        if let (Some(observation), Some(tracker)) = (&shadow, dot_tracker.as_deref_mut()) {
            let state =
                super::log_source_identity::load_damage_boundary(&transaction, observation)?;
            tracker.restore_shadow_boundary(observation.id, line_offset, state.as_deref())?;
        }
    }
    file.seek(SeekFrom::Start(line_offset))
        .map_err(|error| error.to_string())?;
    let mut reader = BufReader::new(file.take(end - line_offset));
    let suppressed_ranges =
        load_suppressed_combat_ranges(&transaction, &source, line_offset as i64)?;
    let mut inserted = 0;
    let mut line_bytes = Vec::new();
    let mut budget = HistoryBudget::new(line_offset);
    let mut more = false;
    while let Some(record) =
        read_complete_record(&mut reader, &mut line_bytes).map_err(|error| error.to_string())?
    {
        if record.oversized {
            tracing::warn!(source_file=%source,line_offset,bytes=record.bytes,"oversized combat record skipped");
            if let Some(tracker) = dot_tracker.as_deref_mut() {
                tracker.clear_attribution();
            }
        }
        let text = String::from_utf8_lossy(&line_bytes);
        let line = text.trim_end_matches(['\r', '\n']);
        let envelope = parse_envelope(line);
        let event = envelope.and_then(|(at, body)| parse_event_body(at, body, &character));
        let suppressed = offset_in_ranges(&suppressed_ranges, line_offset as i64);
        if let Some(event) = event
            .clone()
            .filter(|event| !suppressed || !is_combat_event(event))
        {
            inserted += record_historical_combat_event(
                &transaction,
                &source,
                line_offset as i64,
                line,
                &character,
                event,
            )?;
        }
        if !suppressed {
            if let (Some(tracker), Some(envelope)) = (dot_tracker.as_deref_mut(), envelope) {
                inserted += tracker.process_envelope(
                    &transaction,
                    &source,
                    line_offset as i64,
                    envelope,
                    line,
                    &character,
                    event.as_ref(),
                )?;
            }
        }
        if let Some(observation) = shadow.as_mut() {
            observation.record(&line_bytes, record.bytes);
        }
        line_offset += record.bytes;
        if budget.record(line_offset) {
            more = line_offset < end;
            break;
        }
    }

    if super::log_source_identity::generation_writer_enabled(database) {
        if let (Some(observation), Some(tracker)) = (&shadow, dot_tracker) {
            let state = tracker.save_shadow_boundary(observation.id, line_offset)?;
            super::log_source_identity::save_damage_boundary(
                &transaction,
                observation,
                line_offset,
                state.as_deref(),
            )?;
        }
    }
    finish_scan_shadow(
        &transaction,
        shadow,
        reader.get_mut().get_mut(),
        line_offset,
    )?;
    transaction
        .execute(
            "INSERT INTO damage_scan_cursors(
                source_file,character_name,byte_offset,file_size,scanned_at
             ) VALUES(?,?,?,?,CURRENT_TIMESTAMP)
             ON CONFLICT(source_file) DO UPDATE SET
                character_name=excluded.character_name,
                byte_offset=excluded.byte_offset,
                file_size=excluded.file_size,
                scanned_at=excluded.scanned_at",
            params![source, character, line_offset, size],
        )
        .map_err(|error| error.to_string())?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok((inserted, more))
}

#[allow(clippy::too_many_arguments)]
fn record_historical_combat_event(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    line: &str,
    character: &str,
    event: LogEvent,
) -> Result<usize, String> {
    let mut inserted = 0;
    match event {
        LogEvent::Damage {
            happened_at,
            attacker_name,
            mob_name,
            attack,
            amount,
            damage_type,
        } => {
            inserted += record_damage_event(
                connection,
                source,
                source_offset,
                line,
                character,
                &attacker_name,
                happened_at,
                &mob_name,
                &attack,
                amount,
                damage_type.as_str(),
            )?;
        }
        LogEvent::CombatAttempt {
            happened_at,
            attacker_name,
            mob_name,
            ..
        } => {
            inserted += record_combat_attempt_start(
                connection,
                source,
                source_offset,
                character,
                &attacker_name,
                happened_at,
                &mob_name,
            )?;
        }
        LogEvent::PetAttack {
            happened_at,
            pet_name,
            target_name,
        } => {
            inserted += record_pet_evidence(
                connection,
                source,
                source_offset,
                character,
                happened_at,
                &pet_name,
                &target_name,
            )?;
        }
        LogEvent::ObservedMelee {
            happened_at,
            subject_name,
            target_name,
            attack,
            amount,
        } => {
            inserted += record_observed_melee_event(
                connection,
                source,
                source_offset,
                line,
                character,
                happened_at,
                &subject_name,
                &target_name,
                &attack,
                amount,
            )?;
        }
        LogEvent::IncomingDamage {
            happened_at,
            attacker_name,
            target_name,
            attack,
            amount,
        } => {
            inserted += record_incoming_damage_event(
                connection,
                source,
                source_offset,
                line,
                character,
                happened_at,
                &attacker_name,
                &target_name,
                &attack,
                amount,
            )?;
        }
        LogEvent::ClericHealCall {
            happened_at,
            cleric_name,
            call_number,
            target_name,
            channel,
            message,
        } => {
            inserted += record_cleric_heal_call(
                connection,
                source,
                source_offset,
                line,
                character,
                happened_at,
                &cleric_name,
                call_number,
                target_name.as_deref(),
                channel.as_str(),
                &message,
            )?;
        }
        LogEvent::GuildSlowCall {
            happened_at,
            speaker_name,
            mob_name,
            message,
        } => {
            inserted += record_guild_slow_call(
                connection,
                source,
                source_offset,
                line,
                character,
                happened_at,
                &speaker_name,
                &mob_name,
                &message,
            )?;
        }
        LogEvent::MobSlain {
            happened_at,
            mob_name,
            ..
        } => {
            connection
                        .execute(
                            "UPDATE damage_encounters
                             SET outcome='slain',ended_at=?,last_source_offset=MAX(last_source_offset,?)
                             WHERE id=(
                                SELECT id FROM damage_encounters
                                WHERE source_file=? AND character_name=? COLLATE NOCASE
                                  AND mob_name=? COLLATE NOCASE AND outcome='active' AND last_source_offset<=?2
                                ORDER BY last_source_offset DESC LIMIT 1
                             )",
                            params![
                                happened_at.to_string(),
                                source_offset,
                                source,
                                character,
                                mob_name
                            ],
                        )
                        .map_err(|error| error.to_string())?;
        }
        LogEvent::PlayerDeath { happened_at, .. } => {
            connection
                        .execute(
                            "UPDATE damage_encounters
                             SET outcome='playerDeath',ended_at=?,last_source_offset=MAX(last_source_offset,?)
                             WHERE source_file=? AND character_name=? COLLATE NOCASE AND outcome='active' AND last_source_offset<=?2",
                            params![
                                happened_at.to_string(),
                                source_offset,
                                source,
                                character
                            ],
                        )
                        .map_err(|error| error.to_string())?;
        }
        _ => {}
    }
    Ok(inserted)
}

#[allow(clippy::too_many_arguments)]
fn record_cleric_heal_call(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    happened_at: NaiveDateTime,
    cleric_name: &str,
    call_number: u32,
    target_name: Option<&str>,
    channel: &str,
    message: &str,
) -> Result<usize, String> {
    connection
        .execute(
            "INSERT OR IGNORE INTO cleric_heal_calls(
                happened_at,character_name,cleric_name,call_number,target_name,channel,
                message,raw_line,source_file,source_offset
             ) VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![
                happened_at.to_string(),
                character,
                cleric_name,
                call_number as i64,
                target_name,
                channel,
                message,
                raw,
                source,
                source_offset
            ],
        )
        .map_err(|error| error.to_string())
}

#[allow(clippy::too_many_arguments)]
fn record_guild_slow_call(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    happened_at: NaiveDateTime,
    speaker_name: &str,
    mob_name: &str,
    message: &str,
) -> Result<usize, String> {
    connection
        .execute(
            "INSERT OR IGNORE INTO guild_slow_calls(
                happened_at,character_name,speaker_name,mob_name,message,raw_line,source_file,source_offset
             ) VALUES(?,?,?,?,?,?,?,?)",
            params![
                happened_at.to_string(),
                character,
                speaker_name,
                mob_name,
                message,
                raw,
                source,
                source_offset
            ],
        )
        .map_err(|error| error.to_string())
}

fn record_pet_evidence(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    character: &str,
    happened_at: NaiveDateTime,
    pet_name: &str,
    target_name: &str,
) -> Result<usize, String> {
    connection
        .execute(
            "INSERT OR IGNORE INTO combat_pet_evidence(
                character_name,pet_name,target_name,last_seen_at,source_file,source_offset
             ) VALUES(?,?,?,?,?,?)",
            params![
                character,
                pet_name,
                target_name,
                happened_at.to_string(),
                source,
                source_offset
            ],
        )
        .map_err(|error| error.to_string())
}

#[allow(clippy::too_many_arguments)]
fn record_observed_melee_event(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    happened_at: NaiveDateTime,
    subject_name: &str,
    target_name: &str,
    attack: &str,
    amount: u64,
) -> Result<usize, String> {
    record_observed_melee_event_impl(
        connection,
        source,
        source_offset,
        raw,
        character,
        happened_at,
        subject_name,
        target_name,
        attack,
        amount,
        true,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn record_observed_melee_event_live(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    happened_at: NaiveDateTime,
    subject_name: &str,
    target_name: &str,
    attack: &str,
    amount: u64,
    weapon_loadout_id: Option<i64>,
) -> Result<usize, String> {
    record_observed_melee_event_impl(
        connection,
        source,
        source_offset,
        raw,
        character,
        happened_at,
        subject_name,
        target_name,
        attack,
        amount,
        true,
        Some(weapon_loadout_id),
    )
}

#[allow(clippy::too_many_arguments)]
fn record_observed_melee_event_impl(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    happened_at: NaiveDateTime,
    subject_name: &str,
    target_name: &str,
    attack: &str,
    amount: u64,
    check_duplicate: bool,
    weapon_loadout_override: Option<Option<i64>>,
) -> Result<usize, String> {
    if check_duplicate {
        let recorded: bool = connection.prepare_cached("SELECT EXISTS(SELECT 1 FROM damage_events WHERE source_file=?1 AND source_offset=?2) OR EXISTS(SELECT 1 FROM damage_received_events WHERE source_file=?1 AND source_offset=?2)").map_err(|error|error.to_string())?.query_row(
            params![source,source_offset], |row| row.get(0),
        ).map_err(|error|error.to_string())?;
        if recorded {
            return Ok(0);
        }
    }
    // Both possible destinations have already been checked above.
    let check_duplicate = false;
    let happened_at_text = happened_at.to_string();
    let (target_is_known, subject_is_known, attacks_active_target, subject_is_active_mob) =
        connection
            .prepare_cached(
                "SELECT
                    EXISTS(SELECT 1 FROM known_members WHERE name=?1 COLLATE NOCASE)
                    OR EXISTS(SELECT 1 FROM combat_pet_evidence
                        WHERE source_file=?3 AND character_name=?4 COLLATE NOCASE
                          AND pet_name=?1 COLLATE NOCASE
                          AND last_seen_at>=datetime(?5,'-10 minutes')),
                    EXISTS(SELECT 1 FROM known_members WHERE name=?2 COLLATE NOCASE)
                    OR EXISTS(SELECT 1 FROM combat_pet_evidence
                        WHERE source_file=?3 AND character_name=?4 COLLATE NOCASE
                          AND pet_name=?2 COLLATE NOCASE
                          AND last_seen_at>=datetime(?5,'-10 minutes')),
                    EXISTS(SELECT 1 FROM damage_encounters
                        WHERE source_file=?3 AND character_name=?4 COLLATE NOCASE
                          AND mob_name=?1 COLLATE NOCASE AND outcome='active'),
                    EXISTS(SELECT 1 FROM damage_encounters
                        WHERE source_file=?3 AND character_name=?4 COLLATE NOCASE
                          AND mob_name=?2 COLLATE NOCASE AND outcome='active')",
            )
            .map_err(|error| error.to_string())?
            .query_row(
                params![
                    target_name,
                    subject_name,
                    source,
                    character,
                    happened_at_text
                ],
                |row| {
                    Ok((
                        row.get::<_, bool>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .map_err(|error| error.to_string())?;
    let known_target = target_name.eq_ignore_ascii_case(character) || target_is_known;
    let known_subject = subject_name.eq_ignore_ascii_case(character) || subject_is_known;
    let subject_lower = subject_name.to_ascii_lowercase();
    let looks_like_mob = subject_name.contains(' ')
        || subject_lower.starts_with("a ")
        || subject_lower.starts_with("an ")
        || subject_lower.starts_with("the ");
    let target_looks_like_player =
        !target_name.contains(' ') && target_name.chars().next().is_some_and(char::is_uppercase);
    // Target identity wins over stale or simultaneous attacker encounters. Once X is an
    // active target, every observed hit against X belongs on X's outgoing DPS meter.
    if attacks_active_target {
        record_damage_event_impl(
            connection,
            source,
            source_offset,
            raw,
            character,
            subject_name,
            happened_at,
            target_name,
            attack,
            amount,
            "melee",
            check_duplicate,
            weapon_loadout_override,
        )
    } else if known_target || subject_is_active_mob {
        record_incoming_damage_event_impl(
            connection,
            source,
            source_offset,
            raw,
            character,
            happened_at,
            subject_name,
            target_name,
            attack,
            amount,
            check_duplicate,
        )
    } else if known_subject {
        record_damage_event_impl(
            connection,
            source,
            source_offset,
            raw,
            character,
            subject_name,
            happened_at,
            target_name,
            attack,
            amount,
            "melee",
            check_duplicate,
            weapon_loadout_override,
        )
    } else if looks_like_mob && target_looks_like_player {
        record_incoming_damage_event_impl(
            connection,
            source,
            source_offset,
            raw,
            character,
            happened_at,
            subject_name,
            target_name,
            attack,
            amount,
            check_duplicate,
        )
    } else {
        record_damage_event_impl(
            connection,
            source,
            source_offset,
            raw,
            character,
            subject_name,
            happened_at,
            target_name,
            attack,
            amount,
            "melee",
            check_duplicate,
            weapon_loadout_override,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn record_incoming_damage_event(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    happened_at: NaiveDateTime,
    attacker_name: &str,
    target_name: &str,
    attack: &str,
    amount: u64,
) -> Result<usize, String> {
    record_incoming_damage_event_impl(
        connection,
        source,
        source_offset,
        raw,
        character,
        happened_at,
        attacker_name,
        target_name,
        attack,
        amount,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn record_incoming_damage_event_live(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    happened_at: NaiveDateTime,
    attacker_name: &str,
    target_name: &str,
    attack: &str,
    amount: u64,
) -> Result<usize, String> {
    record_incoming_damage_event_impl(
        connection,
        source,
        source_offset,
        raw,
        character,
        happened_at,
        attacker_name,
        target_name,
        attack,
        amount,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn record_incoming_damage_event_impl(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    happened_at: NaiveDateTime,
    attacker_name: &str,
    target_name: &str,
    attack: &str,
    amount: u64,
    check_duplicate: bool,
) -> Result<usize, String> {
    const ENCOUNTER_GAP_SECONDS: i64 = 120;
    if check_duplicate {
        let already_recorded = connection
            .prepare_cached("SELECT 1 FROM damage_received_events WHERE source_file=? AND source_offset=? LIMIT 1").map_err(|error|error.to_string())?.query_row(
                params![source, source_offset],
                |_| Ok(()),
            )
            .optional()
            .map_err(|error| error.to_string())?
            .is_some();
        if already_recorded {
            return Ok(0);
        }
    }
    let active = connection
        .prepare_cached(
            "SELECT id,last_damage_at FROM damage_encounters
             WHERE source_file=? AND character_name=? COLLATE NOCASE
               AND mob_name=? COLLATE NOCASE AND outcome='active'
             ORDER BY last_source_offset DESC LIMIT 1",
        )
        .map_err(|error| error.to_string())?
        .query_row(params![source, character, attacker_name], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(|error| error.to_string())?;
    let mut encounter_id = active.as_ref().map(|value| value.0);
    if let Some((id, last_damage_at)) = active {
        let last = NaiveDateTime::parse_from_str(&last_damage_at, "%Y-%m-%d %H:%M:%S")
            .map_err(|error| error.to_string())?;
        let gap = happened_at.signed_duration_since(last).num_seconds();
        if !(0..=ENCOUNTER_GAP_SECONDS).contains(&gap) {
            connection
                .execute(
                    "UPDATE damage_encounters
                     SET outcome='disengaged',ended_at=last_damage_at WHERE id=?",
                    [id],
                )
                .map_err(|error| error.to_string())?;
            encounter_id = None;
        }
    }
    let encounter_id = match encounter_id {
        Some(id) => id,
        None => insert_or_get_damage_encounter(
            connection,
            source,
            source_offset,
            character,
            happened_at,
            attacker_name,
        )?,
    };
    let created = connection
        .prepare_cached(
            "INSERT OR IGNORE INTO damage_received_events(
                encounter_id,happened_at,attacker_name,target_name,attack_kind,damage,
                raw_line,source_file,source_offset
             ) VALUES(?,?,?,?,?,?,?,?,?)",
        )
        .map_err(|error| error.to_string())?
        .execute(params![
            encounter_id,
            happened_at.to_string(),
            attacker_name,
            target_name,
            attack,
            amount as i64,
            raw,
            source,
            source_offset
        ])
        .map_err(|error| error.to_string())?;
    if created > 0 {
        let happened_at_text = happened_at.to_string();
        connection
            .prepare_cached(
                "UPDATE damage_encounters
                 SET last_damage_at=MAX(last_damage_at,?),last_source_offset=MAX(last_source_offset,?)
                 WHERE id=?",
            )
            .map_err(|error| error.to_string())?
            .execute(params![happened_at_text, source_offset, encounter_id])
            .map_err(|error| error.to_string())?;
    }
    Ok(created)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_damage_event(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    attacker_name: &str,
    happened_at: NaiveDateTime,
    mob_name: &str,
    attack: &str,
    amount: u64,
    damage_type: &str,
) -> Result<usize, String> {
    record_damage_event_impl(
        connection,
        source,
        source_offset,
        raw,
        character,
        attacker_name,
        happened_at,
        mob_name,
        attack,
        amount,
        damage_type,
        true,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn record_damage_event_live(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    attacker_name: &str,
    happened_at: NaiveDateTime,
    mob_name: &str,
    attack: &str,
    amount: u64,
    damage_type: &str,
    weapon_loadout_id: Option<i64>,
) -> Result<usize, String> {
    record_damage_event_impl(
        connection,
        source,
        source_offset,
        raw,
        character,
        attacker_name,
        happened_at,
        mob_name,
        attack,
        amount,
        damage_type,
        true,
        Some(weapon_loadout_id),
    )
}

#[allow(clippy::too_many_arguments)]
fn record_damage_event_impl(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    attacker_name: &str,
    happened_at: NaiveDateTime,
    mob_name: &str,
    attack: &str,
    amount: u64,
    damage_type: &str,
    check_duplicate: bool,
    weapon_loadout_override: Option<Option<i64>>,
) -> Result<usize, String> {
    const ENCOUNTER_GAP_SECONDS: i64 = 120;
    // Idempotency must be checked before encounter selection. Both the live
    // watcher and damage-history scanner can visit the same source offset; if
    // encounter allocation runs first, replaying an old line can close a newer
    // fight and create an empty overlapping encounter even though the event's
    // eventual INSERT OR IGNORE is rejected.
    if check_duplicate {
        let already_recorded = connection
            .prepare_cached(
                "SELECT 1 FROM damage_events WHERE source_file=? AND source_offset=? LIMIT 1",
            )
            .map_err(|error| error.to_string())?
            .query_row(params![source, source_offset], |_| Ok(()))
            .optional()
            .map_err(|error| error.to_string())?
            .is_some();
        if already_recorded {
            return Ok(0);
        }
    }
    // Generic non-melee lines do not identify their caster. Keep them only when a
    // recent landing was explicitly attributed to this log's active character.
    // Confirmed procs already write their catalog damage through proc:// events.
    let resolved_attack = if damage_type == "spell" && attack.eq_ignore_ascii_case("non-melee") {
        let window_start = happened_at - ChronoDuration::seconds(6);
        let confirmed = connection
            .query_row(
                "SELECT spell_name,source_kind FROM combat_spell_activity
                 WHERE source_file=? AND target_name=? COLLATE NOCASE
                   AND caster_name=? COLLATE NOCASE AND happened_at BETWEEN ? AND ?
                   AND landing_source_offset < ?
                   AND source_kind IN ('direct','item_click','proc')
                 ORDER BY happened_at DESC,id DESC LIMIT 1",
                params![
                    source,
                    mob_name,
                    character,
                    window_start.to_string(),
                    happened_at.to_string(),
                    source_offset
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?;
        match confirmed {
            Some((_, source_kind)) if source_kind == "proc" => return Ok(0),
            Some((spell_name, _)) => Some(spell_name),
            None => return Ok(0),
        }
    } else {
        None
    };
    let attack = resolved_attack.as_deref().unwrap_or(attack);

    let active = connection
        .prepare_cached(
            "SELECT id,last_damage_at FROM damage_encounters
             WHERE source_file=? AND character_name=? COLLATE NOCASE
               AND mob_name=? COLLATE NOCASE AND outcome='active'
             ORDER BY last_source_offset DESC LIMIT 1",
        )
        .map_err(|error| error.to_string())?
        .query_row(params![source, character, mob_name], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(|error| error.to_string())?;
    let mut encounter_id = active.as_ref().map(|value| value.0);
    if let Some((id, last_damage_at)) = active {
        let last = NaiveDateTime::parse_from_str(&last_damage_at, "%Y-%m-%d %H:%M:%S")
            .map_err(|error| error.to_string())?;
        let gap = happened_at.signed_duration_since(last).num_seconds();
        if !(0..=ENCOUNTER_GAP_SECONDS).contains(&gap) {
            connection
                .execute(
                    "UPDATE damage_encounters
                     SET outcome='disengaged',ended_at=last_damage_at WHERE id=?",
                    [id],
                )
                .map_err(|error| error.to_string())?;
            encounter_id = None;
        }
    }
    let encounter_id = match encounter_id {
        Some(id) => id,
        None => insert_or_get_damage_encounter(
            connection,
            source,
            source_offset,
            character,
            happened_at,
            mob_name,
        )?,
    };
    let happened_at_text = happened_at.to_string();
    let weapon_loadout_id = if attacker_name.eq_ignore_ascii_case(character) {
        if let Some(known) = weapon_loadout_override {
            known
        } else {
            connection
                .query_row(
                    "SELECT id FROM character_weapon_loadouts
                     WHERE character_name=? COLLATE NOCASE AND captured_at<=?
                     ORDER BY captured_at DESC,id DESC LIMIT 1",
                    params![character, happened_at_text],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
        }
    } else {
        None
    };
    let created = connection
        .prepare_cached(
            "INSERT OR IGNORE INTO damage_events(
                encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,
                source_offset,weapon_loadout_id,attacker_name
             ) VALUES(?,?,?,?,?,?,?,?,?,?)",
        )
        .map_err(|error| error.to_string())?
        .execute(params![
            encounter_id,
            happened_at_text,
            damage_type,
            attack,
            amount as i64,
            raw,
            source,
            source_offset,
            weapon_loadout_id,
            attacker_name
        ])
        .map_err(|error| error.to_string())?;
    if created > 0 {
        let melee = if damage_type == "melee" {
            amount as i64
        } else {
            0
        };
        let spell = if damage_type == "spell" {
            amount as i64
        } else {
            0
        };
        connection
            .prepare_cached(
                "UPDATE damage_encounters SET
                    last_damage_at=MAX(last_damage_at,?),last_source_offset=MAX(last_source_offset,?),
                    total_damage=total_damage+?,melee_damage=melee_damage+?,
                    spell_damage=spell_damage+?,hit_count=hit_count+1,max_hit=MAX(max_hit,?)
                 WHERE id=?",
            )
            .map_err(|error| error.to_string())?
            .execute(params![
                happened_at.to_string(),
                source_offset,
                amount as i64,
                melee,
                spell,
                amount as i64,
                encounter_id
            ])
            .map_err(|error| error.to_string())?;
    }
    Ok(created)
}

fn record_experience_gain_event(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    happened_at: NaiveDateTime,
    include_current_group: bool,
) -> Result<usize, String> {
    let inserted = connection
        .execute(
            "INSERT OR IGNORE INTO experience_gain_events(
                happened_at,character_name,raw_line,source_file,source_offset
             ) VALUES(?,?,?,?,?)",
            params![
                happened_at.to_string(),
                character,
                raw,
                source,
                source_offset
            ],
        )
        .map_err(|error| error.to_string())?;
    if inserted == 0 {
        return Ok(0);
    }
    let event_id = connection.last_insert_rowid();
    let slain_mob: Option<String> = connection
        .query_row(
            "SELECT mob_name FROM activity_mob_history
             WHERE character_name=? COLLATE NOCASE
               AND happened_at<=? AND happened_at>=datetime(?,'-15 seconds')
             ORDER BY happened_at DESC,id DESC LIMIT 1",
            params![character, happened_at.to_string(), happened_at.to_string()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let mob = if let Some(mob_name) = slain_mob {
        Some((mob_name, "slain-within-15s".to_owned()))
    } else {
        connection
            .query_row(
                "SELECT target_name,'pet-target-before-xp'
                 FROM combat_pet_evidence
                 WHERE source_file=? AND character_name=? COLLATE NOCASE
                   AND datetime(last_seen_at)<=datetime(?)
                   AND datetime(last_seen_at)>=datetime(?,'-5 minutes')
                   AND target_name<>pet_name COLLATE NOCASE
                 ORDER BY datetime(last_seen_at) DESC,source_offset DESC LIMIT 1",
                params![
                    source,
                    character,
                    happened_at.to_string(),
                    happened_at.to_string()
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|error| error.to_string())?
    };
    let zone: Option<(String, String)> = connection
        .query_row(
            "SELECT zone_name,evidence FROM character_zone_history
             WHERE character_name=? COLLATE NOCASE AND happened_at<=?
               AND zone_name<>'EverQuest' COLLATE NOCASE
             ORDER BY happened_at DESC,id DESC LIMIT 1",
            params![character, happened_at.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "INSERT INTO experience_gain_contexts(
                experience_gain_event_id,mob_name,mob_evidence,zone_name,zone_evidence
             ) VALUES(?,?,?,?,?)",
            params![
                event_id,
                mob.as_ref().map(|value| &value.0),
                mob.as_ref().map(|value| &value.1),
                zone.as_ref().map(|value| &value.0),
                zone.as_ref().map(|value| &value.1),
            ],
        )
        .map_err(|error| error.to_string())?;
    if include_current_group {
        connection
            .execute(
                "INSERT OR IGNORE INTO experience_gain_group_members(
                    experience_gain_event_id,member_name
                 )
                 SELECT ?,name FROM (
                    SELECT m.name AS name FROM current_group g JOIN known_members m ON m.id=g.member_id
                    UNION SELECT ?
                 )",
                params![event_id, character],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(inserted)
}

fn record_activity_event(
    connection: &rusqlite::Connection,
    source: &str,
    source_offset: i64,
    raw: &str,
    character: &str,
    event: &LogEvent,
) -> Result<usize, String> {
    match event {
        LogEvent::Loot {
            happened_at,
            looter,
            item_name,
        } => connection
            .execute(
                "INSERT OR IGNORE INTO activity_loot_history(
                    happened_at,character_name,item_name,looter_name,raw_line,source_file,source_offset
                 ) VALUES(?,?,?,?,?,?,?)",
                params![
                    happened_at.to_string(),
                    character,
                    item_name,
                    looter,
                    raw,
                    source,
                    source_offset
                ],
            )
            .map_err(|error| error.to_string()),
        LogEvent::MobSlain {
            happened_at,
            mob_name,
            killer,
        } => connection
            .execute(
                "INSERT OR IGNORE INTO activity_mob_history(
                    happened_at,character_name,mob_name,killer_name,raw_line,source_file,source_offset
                 ) VALUES(?,?,?,?,?,?,?)",
                params![
                    happened_at.to_string(),
                    character,
                    mob_name,
                    killer,
                    raw,
                    source,
                    source_offset
                ],
            )
            .map_err(|error| error.to_string()),
        LogEvent::Quake { happened_at, phase } => {
            quakes::record(connection, source, *phase, *happened_at)
        }
        LogEvent::SpawnTimerTrigger {
            happened_at,
            mob_name,
            trigger_kind,
        } => connection
            .execute(
                "INSERT OR IGNORE INTO spawn_timer_trigger_history(
                    happened_at,character_name,mob_name,trigger_kind,raw_line,source_file,source_offset
                 ) VALUES(?,?,?,?,?,?,?)",
                params![
                    happened_at.to_string(),
                    character,
                    mob_name,
                    trigger_kind,
                    raw,
                    source,
                    source_offset
                ],
            )
            .map_err(|error| error.to_string()),
        LogEvent::LevelChanged {
            happened_at,
            level,
            direction,
        } => connection
            .execute(
                "INSERT OR IGNORE INTO activity_level_history(
                    happened_at,character_name,level,direction,raw_line,source_file,source_offset
                 ) VALUES(?,?,?,?,?,?,?)",
                params![
                    happened_at.to_string(),
                    character,
                    level,
                    direction.as_str(),
                    raw,
                    source,
                    source_offset
                ],
            )
            .map_err(|error| error.to_string()),
        LogEvent::ExperienceGained { happened_at } => record_experience_gain_event(
            connection,
            source,
            source_offset,
            raw,
            character,
            *happened_at,
            true,
        ),
        LogEvent::ZoneChanged { happened_at, zone_name, evidence } => connection
            .execute(
                "INSERT OR IGNORE INTO character_zone_history(
                    happened_at,character_name,zone_name,evidence,source_file,source_offset
                 ) VALUES(?,?,?,?,?,?)",
                params![happened_at.to_string(),character,zone_name,evidence,source,source_offset],
            )
            .map_err(|error| error.to_string()),
        LogEvent::TradeOffer {
            happened_at,
            offerer,
            message,
            item_names,
        } => {
            let items = if item_names.is_empty() {
                resolve_linked_items(connection, message, item_names)?
            } else {
                item_names.clone()
            };
            let mut inserted = 0;
            for (item_index, item_name) in items.iter().enumerate() {
                inserted += connection
                    .execute(
                        "INSERT OR IGNORE INTO activity_offer_history(
                            happened_at,character_name,offerer_name,item_name,item_index,raw_line,source_file,source_offset
                         ) VALUES(?,?,?,?,?,?,?,?)",
                        params![
                            happened_at.to_string(),
                            character,
                            offerer,
                            item_name,
                            item_index as i64,
                            raw,
                            source,
                            source_offset
                        ],
                    )
                    .map_err(|error| error.to_string())?;
            }
            Ok(inserted)
        }
        _ => Ok(0),
    }
}

#[cfg(test)]
fn process_log(
    database: &Database,
    path: &Path,
    offsets: &mut HashMap<PathBuf, u64>,
    last_mob: &mut HashMap<PathBuf, String>,
) -> Result<bool, String> {
    process_log_internal(database, path, offsets, last_mob, None).map(|changes| changes.any)
}

fn flush_live_ticks(database: &Database, tracker: &mut DotTracker) -> Result<usize, String> {
    let checkpoint = tracker.checkpoint();
    let result = (|| {
        let mut connection = database.connect().map_err(|error| error.to_string())?;
        let transaction = connection
            .transaction()
            .map_err(|error| error.to_string())?;
        let changed = tracker.flush_live(&transaction)?;
        transaction.commit().map_err(|error| error.to_string())?;
        Ok(changed)
    })();
    if result.is_err() {
        tracker.restore(checkpoint);
    }
    result
}

fn process_log_internal(
    database: &Database,
    path: &Path,
    offsets: &mut HashMap<PathBuf, u64>,
    last_mob: &mut HashMap<PathBuf, String>,
    dot_tracker: Option<&mut DotTracker>,
) -> Result<LiveChangeSet, String> {
    process_log_internal_mode(
        database,
        path,
        offsets,
        last_mob,
        dot_tracker,
        super::log_source_identity::enabled(),
    )
}

fn process_log_internal_mode(
    database: &Database,
    path: &Path,
    offsets: &mut HashMap<PathBuf, u64>,
    last_mob: &mut HashMap<PathBuf, String>,
    dot_tracker: Option<&mut DotTracker>,
    shadow: bool,
) -> Result<LiveChangeSet, String> {
    process_log_internal_session(database, path, offsets, last_mob, dot_tracker, shadow, None)
}

// The watcher owns one reusable writer connection. Restores are now staged
// and applied on restart before any runtime handles exist.
fn process_log_internal_session(
    database: &Database,
    path: &Path,
    offsets: &mut HashMap<PathBuf, u64>,
    last_mob: &mut HashMap<PathBuf, String>,
    dot_tracker: Option<&mut DotTracker>,
    shadow: bool,
    reusable_connection: Option<&mut rusqlite::Connection>,
) -> Result<LiveChangeSet, String> {
    process_log_internal_session_with_history(
        database,
        path,
        offsets,
        last_mob,
        dot_tracker,
        shadow,
        reusable_connection,
        ingestion_coordinator::unified_history_enabled(),
    )
}

// The explicit argument lets disposable parity fixtures run the two modes
// side by side without changing global process settings. Production still
// uses the existing opt-in environment gate above.
#[allow(clippy::too_many_arguments)]
fn process_log_internal_session_with_history(
    database: &Database,
    path: &Path,
    offsets: &mut HashMap<PathBuf, u64>,
    last_mob: &mut HashMap<PathBuf, String>,
    mut dot_tracker: Option<&mut DotTracker>,
    shadow: bool,
    reusable_connection: Option<&mut rusqlite::Connection>,
    coordinate_history: bool,
) -> Result<LiveChangeSet, String> {
    let offset_before = offsets.get(path).copied();
    let mob_before = last_mob.get(path).cloned();
    let dot_before = dot_tracker.as_ref().map(|tracker| tracker.checkpoint());
    let result = process_log_batch(
        database,
        path,
        offsets,
        last_mob,
        dot_tracker.as_deref_mut(),
        shadow,
        reusable_connection,
        coordinate_history,
    );
    if result.is_err() {
        match offset_before {
            Some(offset) => {
                offsets.insert(path.to_owned(), offset);
            }
            None => {
                offsets.remove(path);
            }
        }
        match mob_before {
            Some(mob) => {
                last_mob.insert(path.to_owned(), mob);
            }
            None => {
                last_mob.remove(path);
            }
        }
        if let (Some(tracker), Some(checkpoint)) = (dot_tracker, dot_before) {
            tracker.restore(checkpoint);
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn process_log_batch(
    database: &Database,
    path: &Path,
    offsets: &mut HashMap<PathBuf, u64>,
    last_mob: &mut HashMap<PathBuf, String>,
    mut dot_tracker: Option<&mut DotTracker>,
    shadow: bool,
    reusable_connection: Option<&mut rusqlite::Connection>,
    coordinate_history: bool,
) -> Result<LiveChangeSet, String> {
    let batch_started = Instant::now();
    let generation_writer = super::log_source_identity::generation_writer_enabled(database);
    let shadow = shadow || generation_writer;
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let size = file.metadata().map_err(|error| error.to_string())?.len();
    let offset = offsets.entry(path.to_owned()).or_insert(size);
    if size < *offset {
        *offset = 0
    }
    if size == *offset {
        if shadow {
            let canonical = observe_idle_shadow(database, path, &mut file, size, *offset)?;
            if generation_writer && canonical != *offset {
                *offset = canonical;
                return Ok(LiveChangeSet {
                    backlog: canonical < size,
                    ..Default::default()
                });
            }
        }
        return Ok(LiveChangeSet::default());
    }
    let mut line_offset = *offset;
    let read_started = ingestion_metrics::enabled().then(Instant::now);
    file.seek(SeekFrom::Start(line_offset))
        .map_err(|error| error.to_string())?;
    let mut reader = BufReader::with_capacity(16 * 1024, file.take(size - line_offset));
    let mut bytes = Vec::with_capacity((size - line_offset).min(LIVE_BATCH_BYTES) as usize);
    let mut record_bytes = Vec::new();
    let mut read_bytes = 0_u64;
    let mut read_lines = 0_u64;
    let mut read_limited = false;
    let mut oversized = 0_u64;
    for _ in 0..LIVE_BATCH_LINES {
        let Some(record) = read_complete_record(&mut reader, &mut record_bytes)
            .map_err(|error| error.to_string())?
        else {
            break;
        };
        read_bytes += record.bytes;
        if record.oversized {
            if bytes.is_empty() {
                oversized = record.bytes;
            }
            read_limited = line_offset + bytes.len() as u64 + oversized < size;
            break;
        }
        if !bytes.is_empty() && bytes.len() as u64 + record.bytes > LIVE_BATCH_BYTES {
            read_limited = true;
            break;
        }
        bytes.extend_from_slice(&record_bytes);
        read_lines += 1;
        if bytes.len() as u64 >= LIVE_BATCH_BYTES {
            read_limited = line_offset + (bytes.len() as u64) < size;
            break;
        }
    }
    if bytes.is_empty() && oversized == 0 {
        if shadow {
            let canonical = observe_idle_shadow(
                database,
                path,
                reader.get_mut().get_mut(),
                size,
                line_offset,
            )?;
            if generation_writer && canonical != line_offset {
                *offset = canonical;
                return Ok(LiveChangeSet {
                    backlog: canonical < size,
                    ..Default::default()
                });
            }
        }
        return Ok(LiveChangeSet::default());
    }
    if read_bytes == bytes.len() as u64 && line_offset + read_bytes < size {
        // If we stopped at the line cap, there could be more complete records.
        // A partial EOF tail falls through without forcing a retry loop.
        read_limited |= read_lines >= LIVE_BATCH_LINES;
    }
    let mut metrics = ingestion_metrics::Batch::begin(size, line_offset);
    if let (Some(batch), Some(start)) = (metrics.as_mut(), read_started) {
        batch.read = start.elapsed();
        batch.bytes_read = read_bytes;
    }
    let character = character_from_log(path).unwrap_or_else(|| "Unknown".into());
    // Give visible charts a bounded head start before taking the writer gate,
    // but only at a short caught-up batch. A saturated parser must drain
    // promptly because every chart depends on the committed event frontier.
    // Never hold an SQLite transaction or its writer guard during this wait.
    let caught_up =
        !read_limited && line_offset.saturating_add(read_bytes) >= size && read_bytes <= 32 * 1024;
    database.yield_to_chart_reads(caught_up);
    let wait_started = metrics.as_ref().map(|_| Instant::now());
    let _writer_guard = database.writer_guard();
    let hold_started = metrics.as_ref().map(|_| Instant::now());
    if let (Some(batch), Some(start)) = (metrics.as_mut(), wait_started) {
        batch.writer_wait = start.elapsed();
        batch.connections += u64::from(reusable_connection.is_none());
    }
    let mut fresh_connection = None;
    let connection = if let Some(connection) = reusable_connection {
        connection
    } else {
        fresh_connection.insert(database.connect().map_err(|error| error.to_string())?)
    };
    let changes_before = metrics
        .as_ref()
        .map(|_| connection.total_changes())
        .unwrap_or(0);
    let transaction_started = metrics.as_ref().map(|_| Instant::now());
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let physical_path = path.display().to_string();
    let shadow_observation = if shadow {
        let observation = super::log_source_identity::observe_with_mode(
            &transaction,
            reader.get_mut().get_mut(),
            &physical_path,
            &character,
            size,
            line_offset,
            generation_writer,
        )?;
        if generation_writer && observation.offset != line_offset {
            // The buffered bytes belong to a different offset space. Persist
            // only the generation observation and retry from its own cursor.
            // No event, attribution state or durable cursor was advanced.
            let canonical = observation.offset;
            transaction.commit().map_err(|e| e.to_string())?;
            *offset = canonical;
            return Ok(LiveChangeSet {
                backlog: canonical < size,
                ..Default::default()
            });
        }
        if generation_writer || observation.agrees(line_offset) {
            if generation_writer {
                last_mob.remove(path);
            }
            if let Some(tracker) = dot_tracker.as_deref_mut() {
                tracker.restore_shadow_boundary(
                    observation.id,
                    line_offset,
                    observation.boundary_state.as_deref(),
                )?;
            }
            if let Some(mob) = &observation.last_mob {
                last_mob
                    .entry(path.to_owned())
                    .or_insert_with(|| mob.clone());
            }
            Some(observation)
        } else {
            None
        }
    } else {
        None
    };
    let source_file = shadow_observation
        .as_ref()
        .filter(|_| generation_writer)
        .map(|observation| observation.event_key.as_str())
        .unwrap_or(&physical_path);
    let mut aligned_history = if !shadow && dot_tracker.is_some() && coordinate_history {
        ingestion_coordinator::HistoryFrontier::aligned(&transaction, source_file)?
            .filter(|frontier| frontier.offset == line_offset)
    } else {
        None
    };
    let suppression_started = metrics.as_ref().map(|_| Instant::now());
    let purged_ranges =
        load_suppressed_combat_ranges(&transaction, source_file, line_offset as i64)?;
    if let (Some(batch), Some(start)) = (metrics.as_mut(), suppression_started) {
        batch.suppression_lookup = start.elapsed();
    }
    let live_weapon_loadout_id = transaction
        .query_row(
            "SELECT id FROM character_weapon_loadouts
             WHERE character_name=? COLLATE NOCASE
             ORDER BY captured_at DESC,id DESC LIMIT 1",
            [&character],
            |row| row.get::<_, i64>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let mut changes = LiveChangeSet::default();
    let mut complete_lines = 0_u64;
    if oversized > 0 {
        tracing::warn!(source_file = %source_file, line_offset, bytes = oversized, "skipped oversized complete log record");
        if let Some(tracker) = dot_tracker.as_deref_mut() {
            tracker.clear_attribution();
        }
        if let Some(frontier) = aligned_history.as_mut() {
            frontier.record_death(
                &transaction,
                source_file,
                line_offset,
                &format!("[Oversized log record: {oversized} bytes]"),
                &character,
                None,
            )?;
        }
        line_offset += oversized;
        complete_lines += 1;
        if let Some(batch) = metrics.as_mut() {
            batch.lines += 1;
            batch.malformed += 1;
        }
        changes.backlog = line_offset < size;
    }
    let apply_deadline = Instant::now() + LIVE_BATCH_TIME;
    for line_bytes in bytes.split_inclusive(|byte| *byte == b'\n') {
        if !line_bytes.ends_with(b"\n") {
            break;
        }
        if complete_lines >= LIVE_BATCH_LINES
            || (complete_lines > 0 && Instant::now() >= apply_deadline)
        {
            changes.backlog = true;
            break;
        }
        complete_lines += 1;
        let text = String::from_utf8_lossy(line_bytes);
        let line = text.trim_end_matches(['\r', '\n']);
        let parse_started = metrics.as_ref().map(|_| Instant::now());
        let envelope = parse_envelope(line);
        let event = envelope.and_then(|(at, body)| parse_event_body(at, body, &character));
        if let Some(frontier) = aligned_history.as_mut() {
            frontier.record_death(
                &transaction,
                source_file,
                line_offset,
                line,
                &character,
                event.as_ref(),
            )?;
        }
        if let (Some(batch), Some(start)) = (metrics.as_mut(), parse_started) {
            batch.parse += start.elapsed();
            batch.lines += 1;
            if event.is_some() {
                batch.recognized += 1;
            } else if envelope.is_some() {
                batch.ignored += 1;
            } else {
                batch.malformed += 1;
            }
        }
        let apply_started = metrics.as_ref().map(|_| Instant::now());
        let purged = offset_in_ranges(&purged_ranges, line_offset as i64);
        if let Some(event) = event
            .as_ref()
            .filter(|event| !purged || !is_combat_event(event))
        {
            changes.observe(event);
            apply_event(
                &transaction,
                path,
                source_file,
                &character,
                line_offset as i64,
                line,
                event,
                live_weapon_loadout_id,
                last_mob,
            )?;
        } else if line.to_ascii_lowercase().contains(" looted ") {
            log_with(
                &transaction,
                "warning",
                "parser",
                &format!("Unrecognized loot line in {}: {line}", path.display()),
            );
            changes.any = true;
            changes.loot = true;
        }
        if let (Some(batch), Some(start)) = (metrics.as_mut(), apply_started) {
            batch.apply += start.elapsed();
        }
        if !purged {
            if let (Some(tracker), Some(envelope)) = (dot_tracker.as_deref_mut(), envelope) {
                let dot_started = metrics.as_ref().map(|_| Instant::now());
                let dot_changed = tracker.process_envelope(
                    &transaction,
                    source_file,
                    line_offset as i64,
                    envelope,
                    line,
                    &character,
                    event.as_ref(),
                )? > 0;
                if let (Some(batch), Some(start)) = (metrics.as_mut(), dot_started) {
                    batch.dot += start.elapsed();
                }
                if dot_changed {
                    changes.any = true;
                    changes.damage = true;
                }
            }
        }
        line_offset += line_bytes.len() as u64;
    }
    if read_limited {
        changes.backlog = true;
    }
    if let Some(frontier) = aligned_history {
        frontier.persist(&transaction, source_file, &character, line_offset, size)?;
    }
    if let Some(observation) = &shadow_observation {
        let state = dot_tracker
            .map(|tracker| tracker.save_shadow_boundary(observation.id, line_offset))
            .transpose()?
            .flatten();
        super::log_source_identity::commit_boundary(
            &transaction,
            observation,
            reader.get_mut().get_mut(),
            line_offset,
            bytes
                .get(..(line_offset - observation.offset) as usize)
                .unwrap_or_default(),
            state.as_deref(),
            last_mob
                .get(path)
                .filter(|mob| mob.len() <= 4096)
                .map(String::as_str),
        )?;
    }
    // The compatibility reader resumes from the generation cursor. Keeping
    // a second physical-path cursor in this mode is redundant and adds a
    // write to every live transaction. Leave legacy cursor rows intact for
    // pre-cutover bootstrap and keep the active-path progress projection below.
    if !generation_writer {
        transaction.execute(
        "INSERT INTO live_log_cursors(source_file,byte_offset,file_size,updated_at)
         VALUES(?,?,?,CURRENT_TIMESTAMP)
         ON CONFLICT(source_file) DO UPDATE SET
             byte_offset=excluded.byte_offset,file_size=excluded.file_size,updated_at=CURRENT_TIMESTAMP",
        params![physical_path,line_offset as i64,size as i64],
        ).map_err(|error|error.to_string())?;
    }
    transaction
        .execute(
            "INSERT INTO app_settings(key,value) VALUES
                ('active_log_path',?1),
                ('active_log_offset',?2),
                ('last_log_read_at',CURRENT_TIMESTAMP)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value
             WHERE app_settings.value<>excluded.value",
            params![physical_path, line_offset.to_string()],
        )
        .map_err(|error| error.to_string())?;
    let commit_started = metrics.as_ref().map(|_| Instant::now());
    transaction.commit().map_err(|error| error.to_string())?;
    *offset = line_offset;
    if let (Some(batch), Some(transaction_start), Some(commit_start)) =
        (metrics.as_mut(), transaction_started, commit_started)
    {
        batch.transaction = transaction_start.elapsed();
        batch.commit = commit_start.elapsed();
        batch.row_changes = connection.total_changes().saturating_sub(changes_before);
        batch.committed(line_offset);
    }
    // Last-handle WAL checkpoint/close can be expensive. Measure it before
    // the writer guard is released; the transaction timer excludes it.
    let close_started = metrics.as_ref().map(|_| Instant::now());
    drop(fresh_connection);
    if let (Some(batch), Some(close_start), Some(hold_start)) =
        (metrics.as_mut(), close_started, hold_started)
    {
        batch.connection_close = close_start.elapsed();
        batch.writer_hold = hold_start.elapsed();
    }
    let elapsed = batch_started.elapsed();
    if elapsed >= Duration::from_secs(1) {
        tracing::warn!(
            source_file = %source_file,
            bytes = bytes.len(),
            lines = complete_lines,
            elapsed_ms = elapsed.as_millis(),
            "live log batch processed slowly"
        );
    }
    Ok(changes)
}

fn observe_idle_shadow(
    database: &Database,
    path: &Path,
    file: &mut File,
    size: u64,
    legacy_offset: u64,
) -> Result<u64, String> {
    let _guard = database.writer_guard();
    let mut connection = database.connect().map_err(|e| e.to_string())?;
    let transaction = connection.transaction().map_err(|e| e.to_string())?;
    let observation = super::log_source_identity::observe_with_mode(
        &transaction,
        file,
        &path.display().to_string(),
        &character_from_log(path).unwrap_or_else(|| "Unknown".into()),
        size,
        legacy_offset,
        super::log_source_identity::generation_writer_enabled(database),
    )?;
    transaction.commit().map_err(|e| e.to_string())?;
    Ok(observation.offset)
}

fn offset_in_ranges(ranges: &[(i64, i64)], offset: i64) -> bool {
    let index = ranges.partition_point(|(_, last)| *last < offset);
    ranges
        .get(index)
        .is_some_and(|(first, last)| *first <= offset && offset <= *last)
}

const SUPPRESSED_COMBAT_RANGES_SQL: &str =
    "SELECT first_source_offset,last_source_offset FROM purged_damage_encounter_ranges INDEXED BY idx_purged_damage_ranges_source_end
             WHERE source_file=? AND last_source_offset>=?
             UNION ALL
             SELECT first_source_offset,last_source_offset FROM damage_encounters INDEXED BY idx_protected_damage_ranges_source_end
             WHERE source_file=? AND is_protected=1 AND last_source_offset>=?
             ORDER BY first_source_offset";

fn load_suppressed_combat_ranges(
    connection: &rusqlite::Connection,
    source_file: &str,
    from_offset: i64,
) -> Result<Vec<(i64, i64)>, String> {
    let mut statement = connection
        .prepare(SUPPRESSED_COMBAT_RANGES_SQL)
        .map_err(|error| error.to_string())?;
    let ranges = statement
        .query_map(
            params![source_file, from_offset, source_file, from_offset],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .map_err(|error| error.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())?;
    Ok(ranges)
}

fn is_combat_event(event: &LogEvent) -> bool {
    matches!(
        event,
        LogEvent::Damage { .. }
            | LogEvent::ObservedMelee { .. }
            | LogEvent::IncomingDamage { .. }
            | LogEvent::ItemGlow { .. }
            | LogEvent::SpellCastStarted { .. }
            | LogEvent::SpellInterrupted { .. }
            | LogEvent::SpellResisted { .. }
            | LogEvent::CombatAttempt { .. }
            | LogEvent::PetAttack { .. }
    )
}
fn initial_live_offset(database: &Database, path: &Path, size: u64) -> Result<u64, String> {
    let source_file = path.display().to_string();
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let saved = connection
        .query_row(
            "SELECT byte_offset FROM live_log_cursors WHERE source_file=?",
            [&source_file],
            |row| row.get::<_, u64>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;

    let offset = match saved {
        Some(saved) if saved <= size => saved,
        Some(_) => 0,
        None => connection
            .query_row(
                "SELECT MAX(source_offset) FROM loot_drops WHERE source_file=?",
                [&source_file],
                |row| row.get::<_, Option<u64>>(0),
            )
            .map_err(|error| error.to_string())?
            .unwrap_or(size),
    };

    if super::log_source_identity::generation_writer_enabled(database) {
        let mut file = File::open(path).map_err(|e| e.to_string())?;
        let actual_size = file.metadata().map_err(|e| e.to_string())?.len();
        let transaction = connection.transaction().map_err(|e| e.to_string())?;
        let observed = super::log_source_identity::observe_with_mode(
            &transaction,
            &mut file,
            &source_file,
            &character_from_log(path).unwrap_or_else(|| "Unknown".into()),
            actual_size,
            offset,
            true,
        )?;
        transaction.commit().map_err(|e| e.to_string())?;
        return Ok(observed.offset);
    }

    connection
        .execute(
            "INSERT INTO live_log_cursors(source_file,byte_offset,file_size,updated_at)
             VALUES(?,?,?,CURRENT_TIMESTAMP)
             ON CONFLICT(source_file) DO UPDATE SET
                 byte_offset=excluded.byte_offset,
                 file_size=excluded.file_size,
                 updated_at=CURRENT_TIMESTAMP",
            params![source_file, offset as i64, size as i64],
        )
        .map_err(|error| error.to_string())?;
    Ok(offset)
}

fn resolve_loot_mob(
    connection: &rusqlite::Connection,
    path: &Path,
    source: &str,
    source_offset: i64,
    happened_at: NaiveDateTime,
    character: &str,
    last_mob: &mut HashMap<PathBuf, String>,
) -> Result<Option<String>, String> {
    let same_file = connection
        .query_row(
            "SELECT mob_name FROM activity_mob_history
             WHERE source_file=? AND source_offset<?
             ORDER BY source_offset DESC,id DESC LIMIT 1",
            params![source, source_offset],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let persisted = if same_file.is_some() {
        same_file
    } else {
        connection
            .query_row(
                "SELECT mob_name FROM activity_mob_history
                 WHERE character_name=? COLLATE NOCASE
                   AND datetime(happened_at)<=datetime(?)
                   AND datetime(happened_at)>=datetime(?,'-10 minutes')
                 ORDER BY datetime(happened_at) DESC,id DESC LIMIT 1",
                params![character, happened_at.to_string(), happened_at.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|error| error.to_string())?
    };
    if let Some(mob_name) = persisted {
        last_mob.insert(path.to_owned(), mob_name.clone());
        Ok(Some(mob_name))
    } else {
        Ok(last_mob.get(path).cloned())
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_event(
    connection: &rusqlite::Connection,
    path: &Path,
    source_file: &str,
    active_character: &str,
    source_offset: i64,
    raw: &str,
    event: &LogEvent,
    live_weapon_loadout_id: Option<i64>,
    last_mob: &mut HashMap<PathBuf, String>,
) -> Result<(), String> {
    let c = connection;
    record_activity_event(c, source_file, source_offset, raw, active_character, event)?;
    super::map_tracking::record_event(c, active_character, source_file, source_offset, event)?;
    match event {
        LogEvent::GameTime {
            happened_at,
            game_date,
            minutes_since_midnight,
        } => eq_time::record(
            c,
            *happened_at,
            game_date,
            *minutes_since_midnight,
            active_character,
        )?,
        LogEvent::MobSlain {
            happened_at,
            mob_name,
            ..
        } => {
            c.execute(
                "INSERT INTO mobs(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                [mob_name],
            )
            .map_err(|e| e.to_string())?;
            last_mob.insert(path.to_owned(), mob_name.clone());
            c.execute(
                "UPDATE damage_encounters
                 SET outcome='slain',ended_at=?,last_source_offset=MAX(last_source_offset,?)
                 WHERE id=(
                    SELECT id FROM damage_encounters
                    WHERE source_file=? AND character_name=? COLLATE NOCASE
                      AND mob_name=? COLLATE NOCASE AND outcome='active' AND last_source_offset<=?2
                    ORDER BY last_source_offset DESC LIMIT 1
                 )",
                params![
                    happened_at.to_string(),
                    source_offset,
                    source_file,
                    active_character,
                    mob_name
                ],
            )
            .map_err(|error| error.to_string())?;
        }
        LogEvent::GroupChange {
            character, change, ..
        } => {
            if *change == GroupChangeKind::Joined
                && active_character.eq_ignore_ascii_case(character)
            {
                c.execute("DELETE FROM current_group", [])
                    .map_err(|e| e.to_string())?;
            }
            c.execute(
                "INSERT INTO known_members(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                [character],
            )
            .map_err(|e| e.to_string())?;
            match change {
                GroupChangeKind::Left => {
                    c.execute("DELETE FROM current_group WHERE member_id=(SELECT id FROM known_members WHERE name=? COLLATE NOCASE)",[character]).map_err(|e|e.to_string())?;
                }
                _ => {
                    c.execute("INSERT OR IGNORE INTO current_group(member_id) SELECT id FROM known_members WHERE name=? COLLATE NOCASE",[character]).map_err(|e|e.to_string())?;
                    c.execute(
                        "INSERT INTO known_members(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                        [active_character],
                    )
                    .map_err(|e| e.to_string())?;
                    c.execute("INSERT OR IGNORE INTO current_group(member_id) SELECT id FROM known_members WHERE name=? COLLATE NOCASE",[active_character]).map_err(|e|e.to_string())?;
                }
            }
        }
        LogEvent::GroupCleared { .. } => {
            c.execute("DELETE FROM current_group", [])
                .map_err(|e| e.to_string())?;
            log_with(
                c,
                "info",
                "group",
                "Local player was removed; current group cleared",
            );
        }
        LogEvent::Loot {
            happened_at,
            looter,
            item_name,
        } => {
            let mob_name = resolve_loot_mob(
                c,
                path,
                source_file,
                source_offset,
                *happened_at,
                active_character,
                last_mob,
            )?;
            let inserted = c.execute("INSERT OR IGNORE INTO loot_drops(happened_at,item_name,mob_name,looter_name,raw_line,source_file,source_offset) VALUES(?,?,?,?,?,?,?)",params![happened_at.to_string(),item_name,mob_name,looter,raw,source_file,source_offset]).map_err(|e|e.to_string())?;
            if inserted > 0 {
                let id = c.last_insert_rowid();
                c.execute("INSERT OR IGNORE INTO loot_drop_members(loot_drop_id,member_name) SELECT ?,m.name FROM current_group g JOIN known_members m ON m.id=g.member_id",[id]).map_err(|e|e.to_string())?;
                log_with(c, "info", "loot", &format!("{looter} looted {item_name}"));
            }
        }
        LogEvent::MerchantListing {
            happened_at,
            speaker,
            action,
            message,
        } => {
            if !merchant_mode_enabled(c) {
                return Ok(());
            }
            let inserted = c
                .execute(
                    "INSERT OR IGNORE INTO merchant_messages(happened_at,kind,speaker_name,message,raw_line,source_file,source_offset) VALUES(?,?,?,?,?,?,?)",
                    params![happened_at.to_string(), action.as_str(), speaker, message, raw, source_file, source_offset],
                )
                .map_err(|error| error.to_string())?;
            if inserted > 0 {
                let message_id = c.last_insert_rowid();
                let catalog = merchant_catalog(c)?;
                for (order, item) in parse_listing_items(message, &catalog).iter().enumerate() {
                    c.execute(
                        "INSERT INTO merchant_message_items(merchant_message_id,item_name,item_id,asking_price_pp,sort_order) VALUES(?,?,?,?,?)",
                        params![message_id, item.item_name, item.item_id, item.asking_price_pp, order as i64],
                    )
                    .map_err(|error| error.to_string())?;
                }
                finish_merchant_capture(c)?;
            }
        }
        LogEvent::PetAttack {
            happened_at,
            pet_name,
            target_name,
        } => {
            record_pet_evidence(
                c,
                source_file,
                source_offset,
                active_character,
                *happened_at,
                pet_name,
                target_name,
            )?;
        }
        LogEvent::DirectTell {
            happened_at,
            speaker,
            message,
        } => {
            if !merchant_mode_enabled(c) {
                return Ok(());
            }
            let inserted = c
                .execute(
                    "INSERT OR IGNORE INTO merchant_messages(happened_at,kind,speaker_name,message,raw_line,source_file,source_offset) VALUES(?,'tell',?,?,?,?,?)",
                    params![happened_at.to_string(), speaker, message, raw, source_file, source_offset],
                )
                .map_err(|error| error.to_string())?;
            if inserted > 0 {
                finish_merchant_capture(c)?;
            }
        }
        LogEvent::Damage {
            happened_at,
            attacker_name,
            mob_name,
            attack,
            amount,
            damage_type,
        } => {
            record_damage_event_live(
                c,
                source_file,
                source_offset,
                raw,
                active_character,
                attacker_name,
                *happened_at,
                mob_name,
                attack,
                *amount,
                damage_type.as_str(),
                live_weapon_loadout_id,
            )?;
        }
        LogEvent::CombatAttempt {
            happened_at,
            attacker_name,
            mob_name,
            ..
        } => {
            record_combat_attempt_start(
                c,
                source_file,
                source_offset,
                active_character,
                attacker_name,
                *happened_at,
                mob_name,
            )?;
        }
        LogEvent::ObservedMelee {
            happened_at,
            subject_name,
            target_name,
            attack,
            amount,
        } => {
            record_observed_melee_event_live(
                c,
                source_file,
                source_offset,
                raw,
                active_character,
                *happened_at,
                subject_name,
                target_name,
                attack,
                *amount,
                live_weapon_loadout_id,
            )?;
        }
        LogEvent::IncomingDamage {
            happened_at,
            attacker_name,
            target_name,
            attack,
            amount,
        } => {
            record_incoming_damage_event_live(
                c,
                source_file,
                source_offset,
                raw,
                active_character,
                *happened_at,
                attacker_name,
                target_name,
                attack,
                *amount,
            )?;
        }
        LogEvent::ClericHealCall {
            happened_at,
            cleric_name,
            call_number,
            target_name,
            channel,
            message,
        } => {
            record_cleric_heal_call(
                c,
                source_file,
                source_offset,
                raw,
                active_character,
                *happened_at,
                cleric_name,
                *call_number,
                target_name.as_deref(),
                channel.as_str(),
                message,
            )?;
            if *channel == ChatChannel::Group {
                c.execute(
                    "INSERT INTO known_members(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                    [cleric_name],
                )
                .map_err(|error| error.to_string())?;
                c.execute(
                    "INSERT OR IGNORE INTO current_group(member_id)
                     SELECT id FROM known_members WHERE name=? COLLATE NOCASE",
                    [cleric_name],
                )
                .map_err(|error| error.to_string())?;
            }
        }
        LogEvent::GuildSlowCall {
            happened_at,
            speaker_name,
            mob_name,
            message,
        } => {
            record_guild_slow_call(
                c,
                source_file,
                source_offset,
                raw,
                active_character,
                *happened_at,
                speaker_name,
                mob_name,
                message,
            )?;
        }
        LogEvent::PlayerDeath { happened_at, .. } => {
            c.execute(
                "UPDATE damage_encounters
                 SET outcome='playerDeath',ended_at=?,last_source_offset=MAX(last_source_offset,?)
                 WHERE source_file=? AND character_name=? COLLATE NOCASE AND outcome='active' AND last_source_offset<=?2",
                params![
                    happened_at.to_string(),
                    source_offset,
                    source_file,
                    active_character
                ],
            )
            .map_err(|error| error.to_string())?;
        }
        LogEvent::TradeOffer { .. }
        | LogEvent::LevelChanged { .. }
        | LogEvent::ExperienceGained { .. }
        | LogEvent::ZoneChanged { .. }
        | LogEvent::PlayerLocation { .. } => {}
        LogEvent::LinkedItems {
            happened_at,
            speaker,
            channel,
            message,
            item_names,
        } => {
            if *channel == ChatChannel::Group {
                c.execute(
                    "INSERT INTO known_members(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                    [speaker],
                )
                .map_err(|error| error.to_string())?;
                c.execute(
                    "INSERT OR IGNORE INTO current_group(member_id) SELECT id FROM known_members WHERE name=? COLLATE NOCASE",
                    [speaker],
                )
                .map_err(|error| error.to_string())?;
                {
                    let local_character = active_character;
                    c.execute(
                        "INSERT INTO known_members(name) VALUES(?) ON CONFLICT(name) DO NOTHING",
                        [local_character],
                    )
                    .map_err(|error| error.to_string())?;
                    c.execute(
                        "INSERT OR IGNORE INTO current_group(member_id) SELECT id FROM known_members WHERE name=? COLLATE NOCASE",
                        [local_character],
                    )
                    .map_err(|error| error.to_string())?;
                }
            }
            let resolved_items = resolve_linked_items(c, message, item_names)?;
            let mut inserted = 0;
            for (link_index, item_name) in resolved_items.iter().enumerate() {
                inserted += c
                    .execute(
                        "INSERT OR IGNORE INTO linked_loot_items(happened_at,channel,speaker_name,item_name,raw_line,source_file,source_offset,link_index)
                         VALUES(?,?,?,?,?,?,?,?)",
                        params![
                            happened_at.to_string(),
                            channel.as_str(),
                            speaker,
                            item_name,
                            raw,
                            source_file,
                            source_offset,
                            link_index as i64
                        ],
                    )
                    .map_err(|error| error.to_string())?;
            }
            if inserted > 0 {
                log_with(
                    c,
                    "info",
                    "linked-loot",
                    &format!(
                        "{speaker} linked {} item{} in {} chat",
                        inserted,
                        if inserted == 1 { "" } else { "s" },
                        channel.as_str()
                    ),
                );
            }
        }
        LogEvent::ItemGlow { .. }
        | LogEvent::SpawnTimerTrigger { .. }
        | LogEvent::Quake { .. }
        | LogEvent::SpellCastStarted { .. }
        | LogEvent::SpellInterrupted { .. }
        | LogEvent::SpellResisted { .. } => {}
    }
    Ok(())
}

pub(crate) fn unquote_chat_message(message: &str) -> &str {
    let message = message.trim();
    let bytes = message.as_bytes();
    if bytes.len() >= 2 && (bytes[0] == 39 || bytes[0] == 34) && bytes[bytes.len() - 1] == bytes[0]
    {
        message[1..message.len() - 1].trim()
    } else {
        message
    }
}

fn strip_linked_item_apostrophes(value: &str) -> String {
    value
        .chars()
        .filter(|character| !matches!(*character as u32, 0x27 | 0x60 | 0x2018 | 0x2019 | 0x00b4))
        .collect()
}

fn normalize_linked_item_text(value: &str) -> String {
    strip_linked_item_apostrophes(value)
        .chars()
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn exact_linked_item_list(message: &str) -> Option<Vec<String>> {
    if !message.contains(',') {
        return None;
    }
    message
        .split(',')
        .map(|part| {
            let name = part.trim();
            let known =
                |name| crate::infrastructure::item_icon_catalog::icon_id(None, name).is_some();
            if known(name) {
                return Some(name.to_owned());
            }
            let (name, roll) = name.rsplit_once(char::is_whitespace)?;
            let name = name.trim_end();
            (!roll.is_empty()
                && roll.len() <= 3
                && roll.bytes().all(|c| c.is_ascii_digit())
                && known(name))
            .then(|| name.to_owned())
        })
        .collect()
}

pub(crate) fn resolve_linked_items(
    connection: &rusqlite::Connection,
    message: &str,
    encoded_items: &[String],
) -> Result<Vec<String>, String> {
    if !encoded_items.is_empty() {
        return Ok(encoded_items.to_vec());
    }
    let message = unquote_chat_message(message);
    // The client sometimes strips link markers from comma-separated loot calls.
    // Only take this fast path when every segment is a verified item name.
    if let Some(items) = exact_linked_item_list(message) {
        return Ok(items);
    }
    let display_message = strip_linked_item_apostrophes(message);
    let normalized_message = normalize_linked_item_text(message);
    let mut statement = connection
        .prepare(
            "SELECT item_name FROM master_items
             WHERE item_name<>'' AND instr(
               replace(replace(replace(replace(replace(lower(?),char(39),''),'`',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¾ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â¹ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â¦ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã¢â‚¬Å“',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â´',''),
               replace(replace(replace(replace(replace(lower(item_name),char(39),''),'`',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¾ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â¹ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â¦ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã¢â‚¬Å“',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â´','')
             )>0
             UNION
             SELECT item_name FROM item_market_values
             WHERE item_name<>'' AND instr(
               replace(replace(replace(replace(replace(lower(?),char(39),''),'`',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¾ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â¹ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â¦ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã¢â‚¬Å“',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â´',''),
               replace(replace(replace(replace(replace(lower(item_name),char(39),''),'`',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¾ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â¹ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â¦ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã¢â‚¬Å“',''),'ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã¢â‚¬Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Â¦Ãƒâ€šÃ‚Â¡ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã‚Â¡ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â´','')
             )>0",
        )
        .map_err(|error| error.to_string())?;
    let names = statement
        .query_map(params![message, message], |row| row.get::<_, String>(0))
        .map_err(|error| error.to_string())?
        .map(|row| row.map_err(|error| error.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut raw_matches = Vec::new();
    for name in names {
        let normalized_name = normalize_linked_item_text(&name);
        if normalized_name.is_empty() {
            continue;
        }
        for (start, _) in normalized_message.match_indices(&normalized_name) {
            let end = start + normalized_name.len();
            raw_matches.push((start, end, name.clone()));
        }
    }
    let mut matches = raw_matches
        .iter()
        .filter(|candidate| {
            let before = normalized_message[..candidate.0].chars().next_back();
            let after = normalized_message[candidate.1..].chars().next();
            let joins_previous = raw_matches.iter().any(|other| other.1 == candidate.0);
            let joins_next = raw_matches.iter().any(|other| other.0 == candidate.1);
            let follows_known_item = raw_matches.iter().any(|other| {
                other.1 <= candidate.0
                    && normalized_message[other.1..candidate.0]
                        .chars()
                        .all(|value| value.is_whitespace() || ",;/|:-".contains(value))
            });
            let suspicious_title_prefix = display_message[..candidate.0]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
                && !display_message[..candidate.0]
                    .trim_end()
                    .ends_with([',', ';', '|'])
                && display_message[..candidate.0]
                    .split_whitespace()
                    .next_back()
                    .map(|word| word.trim_matches(|value: char| !value.is_ascii_alphanumeric()))
                    .is_some_and(|word| {
                        let lower = word.to_ascii_lowercase();
                        word.chars()
                            .next()
                            .is_some_and(|value| value.is_ascii_uppercase())
                            && word.chars().skip(1).any(|value| value.is_ascii_lowercase())
                            && !matches!(
                                lower.as_str(),
                                "anyone"
                                    | "buying"
                                    | "check"
                                    | "found"
                                    | "getting"
                                    | "got"
                                    | "have"
                                    | "here"
                                    | "link"
                                    | "look"
                                    | "need"
                                    | "price"
                                    | "selling"
                                    | "someone"
                                    | "that"
                                    | "this"
                                    | "want"
                            )
                    });
            (before.is_none_or(|value| !value.is_ascii_alphanumeric()) || joins_previous)
                && (after.is_none_or(|value| !value.is_ascii_alphanumeric()) || joins_next)
                && (!suspicious_title_prefix || follows_known_item)
        })
        .cloned()
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| (right.1 - right.0).cmp(&(left.1 - left.0)))
    });
    let mut selected: Vec<(usize, usize, String)> = Vec::new();
    for candidate in matches {
        if selected
            .iter()
            .all(|existing| candidate.1 <= existing.0 || candidate.0 >= existing.1)
        {
            selected.push(candidate);
        }
    }
    selected.sort_by_key(|value| value.0);
    Ok(selected.into_iter().map(|value| value.2).collect())
}

fn merchant_mode_enabled(connection: &rusqlite::Connection) -> bool {
    connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='merchant_mode_enabled'",
            [],
            |row| row.get::<_, String>(0),
        )
        .is_ok_and(|value| value.eq_ignore_ascii_case("true") || value == "1")
}

fn merchant_catalog(connection: &rusqlite::Connection) -> Result<Vec<CatalogItem>, String> {
    let mut statement = connection
        .prepare("SELECT item_id,item_name FROM master_items ORDER BY LENGTH(item_name) DESC")
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok(CatalogItem {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.map(|row| row.map_err(|error| error.to_string()))
        .collect()
}

fn finish_merchant_capture(connection: &rusqlite::Connection) -> Result<(), String> {
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('merchant_last_capture_at',CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [],
        )
        .map_err(|error| error.to_string())?;
    connection
        .execute(
            "DELETE FROM merchant_messages WHERE id NOT IN (SELECT id FROM merchant_messages ORDER BY id DESC LIMIT 2000)",
            [],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn enqueue_planner_upload(database: &Database, path: &Path) -> Result<(), String> {
    let text = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("export.txt");
    database
        .connect()
        .map_err(|error| error.to_string())?
        .execute(
            "INSERT INTO planner_upload_jobs(file_name,payload_text) VALUES(?,?)",
            params![file_name, text],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}
fn process_exports(
    database: &Database,
    directory: &Path,
    seen: &mut HashMap<PathBuf, (u64, SystemTime)>,
) -> Result<bool, String> {
    let mut changed = false;
    for entry in fs::read_dir(directory)
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
    {
        let path = entry.path();
        let lower = path
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !(lower.ends_with("-inventory.txt") || lower.ends_with("-spellbook.txt")) {
            continue;
        }
        let metadata = entry.metadata().map_err(|e| e.to_string())?;
        let signature = (
            metadata.len(),
            metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        );
        match seen.get(&path) {
            None | Some(_) if seen.get(&path) != Some(&signature) => {
                changed = true;
                let _writer_guard = database.writer_guard();
                match data::mutate(
                    database,
                    "inventory.import",
                    &json!({"path":path.display().to_string()}),
                ) {
                    Ok(_) => {
                        record_export_import(database, &path, signature)?;
                        seen.insert(path.clone(), signature);
                        if let Ok(connection) = database.connect() {
                            let _=connection.execute("INSERT INTO app_settings(key,value) VALUES('last_export_file',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[path.display().to_string()]);
                            let _=connection.execute("INSERT INTO app_settings(key,value) VALUES('last_export_import_at',CURRENT_TIMESTAMP) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[]);
                        }
                        log(
                            database,
                            "info",
                            "inventory",
                            &format!("Imported {}", path.display()),
                        );
                        if let Err(error) = enqueue_planner_upload(database, &path) {
                            log(
                                database,
                                "error",
                                "planner",
                                &format!("Could not queue inventory upload: {error}"),
                            );
                        }
                    }
                    Err(e) => log(database, "error", "inventory", &e),
                }
            }
            _ => {}
        }
    }
    Ok(changed)
}

fn baseline_exports(
    directory: &Path,
    seen: &mut HashMap<PathBuf, (u64, SystemTime)>,
) -> Result<(), String> {
    if !directory.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(directory)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
    {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !(name.ends_with("-inventory.txt") || name.ends_with("-spellbook.txt")) {
            continue;
        }
        let metadata = entry.metadata().map_err(|error| error.to_string())?;
        seen.insert(
            path,
            (
                metadata.len(),
                metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            ),
        );
    }
    Ok(())
}

fn reconcile_exports(
    database: &Database,
    directory: &Path,
    seen: &mut HashMap<PathBuf, (u64, SystemTime)>,
) -> Result<bool, String> {
    if !directory.is_dir() {
        return Ok(false);
    }
    baseline_exports(directory, seen)?;
    let connection = database.connect().map_err(|error| error.to_string())?;
    seen.retain(|path, signature| {
        let stored = connection
            .query_row(
                "SELECT file_size,modified_unix_ns FROM export_import_state WHERE source_file=?",
                [path.display().to_string()],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        stored == Some((signature.0 as i64, system_time_unix_ns(signature.1)))
    });
    drop(connection);
    process_exports(database, directory, seen)
}

fn record_export_import(
    database: &Database,
    path: &Path,
    signature: (u64, SystemTime),
) -> Result<(), String> {
    database
        .connect()
        .map_err(|error| error.to_string())?
        .execute(
            "INSERT INTO export_import_state(source_file,file_size,modified_unix_ns,imported_at)              VALUES(?,?,?,CURRENT_TIMESTAMP) ON CONFLICT(source_file) DO UPDATE SET              file_size=excluded.file_size,modified_unix_ns=excluded.modified_unix_ns,imported_at=CURRENT_TIMESTAMP",
            params![
                path.display().to_string(),
                signature.0 as i64,
                system_time_unix_ns(signature.1)
            ],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn system_time_unix_ns(value: SystemTime) -> i64 {
    value
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn is_log(path: &Path) -> bool {
    log_file_identity(path).is_some()
}

fn is_active_log(path: &Path) -> bool {
    log_file_identity(path).is_some_and(|(_, active)| active)
}

fn log_file_identity(path: &Path) -> Option<(String, bool)> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    let rest = lower.strip_prefix("eqlog_")?;
    let marker = rest.rfind("_p1999green")?;
    let character = &name[6..6 + marker];
    if character.is_empty() {
        return None;
    }
    let suffix = &rest[marker + "_p1999green".len()..];
    let active = suffix == ".txt";
    let rotated_after = suffix
        .strip_prefix(".txt.")
        .is_some_and(valid_rotation_token);
    let rotated_before = suffix.strip_suffix(".txt").is_some_and(|value| {
        let mut characters = value.chars();
        matches!(characters.next(), Some('.' | '_' | '-'))
            && valid_rotation_token(characters.as_str())
    });
    (active || rotated_after || rotated_before).then(|| (character.to_owned(), active))
}

fn valid_rotation_token(value: &str) -> bool {
    !value.is_empty()
        && value.chars().any(|character| character.is_ascii_digit())
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(character, '.' | '_' | '-' | '(' | ')' | '[' | ']')
        })
}

fn character_from_log(path: &Path) -> Option<String> {
    log_file_identity(path).map(|(character, _)| character)
}
fn log(database: &Database, level: &str, area: &str, message: &str) {
    if let Ok(c) = database.connect() {
        log_with(&c, level, area, message)
    }
}
fn log_with(c: &rusqlite::Connection, level: &str, area: &str, message: &str) {
    let _ = c.execute(
        "INSERT INTO application_logs(level,area,message) VALUES(?,?,?)",
        params![level, area, message],
    );
}

#[cfg(test)]
#[path = "ingestion_benchmark.rs"]
mod ingestion_benchmark;

#[cfg(test)]
mod tests {
    use super::{
        character_from_log, coalescing_watch_channel, is_active_log, is_log,
        live_ingestion_is_recent, poll, process_log, rebuild_experience_history, reconcile_exports,
        record_damage_event, record_experience_gain_event, record_incoming_damage_event,
        record_observed_melee_event, record_pet_evidence, resolve_linked_items, scan_damage_file,
        scan_death_report_file, scan_history_directory, LiveChangeSet,
    };
    use crate::application::database_management::{delete_protected_fights, set_fight_protection};
    use crate::domain::log_events::{DamageType, LogEvent};
    use crate::infrastructure::database::Database;
    use chrono::NaiveDateTime;
    use std::{collections::HashMap, fs, io::Write};

    #[test]
    fn committed_notifications_bound_raid_event_rate_and_flush_trailing_scopes() {
        use super::{CommittedNotifications, LiveChangeSet};
        use std::time::{Duration, Instant};
        let mut notifications = CommittedNotifications::default();
        let start = Instant::now();
        let mut sent = 0;
        for millisecond in 0..1000 {
            notifications.record(LiveChangeSet {
                any: true,
                damage: true,
                loot: millisecond == 42,
                ..Default::default()
            });
            if let Some(changes) =
                notifications.take_due(start + Duration::from_millis(millisecond), true)
            {
                assert!(changes.damage);
                if millisecond == 250 {
                    assert!(changes.loot);
                }
                sent += 1;
            }
        }
        assert_eq!(sent, 4);
        assert!(
            notifications
                .take_due(start + Duration::from_millis(999), false)
                .unwrap()
                .damage
        );
        assert!(notifications
            .take_due(start + Duration::from_millis(1000), false)
            .is_none());
        notifications.record(LiveChangeSet {
            any: true,
            shell: true,
            ..Default::default()
        });
        assert!(
            notifications
                .take_due(start + Duration::from_millis(1001), false)
                .unwrap()
                .shell
        );
    }

    #[test]
    fn watcher_notifications_are_bounded_and_coalesced() {
        let (sender, receiver) = coalescing_watch_channel();
        assert!(sender.try_send("first append").is_ok());
        assert!(sender.try_send("redundant append").is_err());
        assert_eq!(receiver.recv().unwrap(), "first append");
        assert!(sender.try_send("next append").is_ok());
    }

    #[test]
    fn pending_watcher_work_preserves_export_and_new_log_when_wake_is_full() {
        use notify::{Event, EventKind};
        let (sender, receiver) = coalescing_watch_channel();
        let mut pending = super::PendingWatchWork::default();
        pending.observe(Ok(
            Event::new(EventKind::Any).add_path("eqlog_First_P1999Green.txt".into())
        ));
        assert!(sender.try_send(()).is_ok());
        pending.observe(Ok(
            Event::new(EventKind::Any).add_path("First-Inventory.txt".into())
        ));
        assert!(sender.try_send(()).is_err());
        pending.observe(Ok(
            Event::new(EventKind::Any).add_path("eqlog_Second_P1999Green.txt".into())
        ));
        assert!(sender.try_send(()).is_err());
        receiver.recv().unwrap();
        assert!(pending.exports);
        assert_eq!(
            pending.log.unwrap(),
            std::path::PathBuf::from("eqlog_Second_P1999Green.txt")
        );
    }

    #[test]
    fn bounded_live_batches_drain_without_losing_partial_record() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Tester_P1999Green.txt");
        let line = "[Sat Sep 05 10:00:00 2026] You crush a frost giant for 1 points of damage.\r\n";
        let complete = line.repeat((super::LIVE_BATCH_LINES + 117) as usize);
        let partial = line.trim_end_matches('\n');
        fs::write(&log, format!("{complete}{partial}")).unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        let mut mobs = HashMap::new();
        let first =
            super::process_log_internal(&database, &log, &mut offsets, &mut mobs, None).unwrap();
        assert!(first.backlog);
        assert!(offsets[&log] <= super::LIVE_BATCH_LINES * line.len() as u64);
        while super::process_log_internal(&database, &log, &mut offsets, &mut mobs, None)
            .unwrap()
            .backlog
        {}
        assert_eq!(offsets[&log], complete.len() as u64);
        fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert!(
            !super::process_log_internal(&database, &log, &mut offsets, &mut mobs, None)
                .unwrap()
                .backlog
        );
        assert_eq!(offsets[&log], fs::metadata(&log).unwrap().len());
        let count: u64 = database
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM damage_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, super::LIVE_BATCH_LINES + 118);
    }

    #[test]
    fn chart_priority_yields_on_short_append_but_does_not_delay_backlog() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        // The opt-out is also used by the matched benchmark control.
        if !database.chart_priority_stats().enabled {
            return;
        }
        let log = directory.path().join("eqlog_Tester_P1999Green.txt");
        let line = "[Sat Sep 05 10:00:00 2026] You crush a frost giant for 1 points of damage.\r\n";
        fs::write(&log, line).unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        let mut mobs = HashMap::new();
        let lease = database.begin_chart_read().unwrap();
        assert_eq!(
            super::history_batch_pause(&database),
            std::time::Duration::from_millis(500)
        );
        super::process_log_internal(&database, &log, &mut offsets, &mut mobs, None).unwrap();
        assert_eq!(database.chart_priority_stats().writer_yields, 1);
        fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(line.repeat(1000).as_bytes())
            .unwrap();
        let first =
            super::process_log_internal(&database, &log, &mut offsets, &mut mobs, None).unwrap();
        assert!(first.backlog);
        assert_eq!(database.chart_priority_stats().writer_yields, 1);
        assert!(database.chart_priority_stats().backlog_preemptions > 0);
        drop(lease);
        assert!(!database.chart_read_active());
        assert!(database.chart_demand_recent());
        while super::process_log_internal(&database, &log, &mut offsets, &mut mobs, None)
            .unwrap()
            .backlog
        {}
        let connection = database.connect().unwrap();
        assert_eq!(offsets[&log], fs::metadata(&log).unwrap().len());
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM damage_events", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1001
        );
    }

    #[test]
    fn live_change_scopes_only_refresh_affected_features() {
        let happened_at =
            NaiveDateTime::parse_from_str("2026-11-05 21:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        let mut changes = LiveChangeSet::default();
        changes.observe(&LogEvent::Damage {
            happened_at,
            attacker_name: "You".into(),
            mob_name: "a test target".into(),
            attack: "slash".into(),
            amount: 10,
            damage_type: DamageType::Melee,
        });
        assert_eq!(changes.scopes(), vec!["damage"]);

        changes.observe(&LogEvent::ExperienceGained { happened_at });
        assert_eq!(
            changes.scopes(),
            vec!["damage", "experience", "spawnTimers"]
        );
    }

    #[test]
    fn maintenance_waits_until_live_ingestion_has_been_quiet() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('last_log_read_at',CURRENT_TIMESTAMP)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                [],
            )
            .unwrap();
        assert!(live_ingestion_is_recent(&connection, 10).unwrap());

        connection
            .execute(
                "UPDATE app_settings SET value=datetime('now','-30 seconds')
                 WHERE key='last_log_read_at'",
                [],
            )
            .unwrap();
        assert!(!live_ingestion_is_recent(&connection, 10).unwrap());
    }

    #[test]
    fn experience_context_uses_recent_non_self_pet_target() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        let target_at =
            NaiveDateTime::parse_from_str("2026-11-03 07:06:34", "%Y-%m-%d %H:%M:%S").unwrap();
        let self_spam_at =
            NaiveDateTime::parse_from_str("2026-11-03 07:09:03", "%Y-%m-%d %H:%M:%S").unwrap();
        let xp_at =
            NaiveDateTime::parse_from_str("2026-11-03 07:09:04", "%Y-%m-%d %H:%M:%S").unwrap();
        record_pet_evidence(
            &connection,
            "test.log",
            10,
            "Valmezz",
            target_at,
            "Treasure Chest",
            "TwentyTwo",
        )
        .unwrap();
        record_pet_evidence(
            &connection,
            "test.log",
            20,
            "Valmezz",
            self_spam_at,
            "Treasure Chest",
            "Treasure Chest",
        )
        .unwrap();
        record_experience_gain_event(
            &connection,
            "test.log",
            30,
            "You gain experience!!",
            "Valmezz",
            xp_at,
            false,
        )
        .unwrap();

        let context = connection
            .query_row(
                "SELECT mob_name,mob_evidence FROM experience_gain_contexts",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .unwrap();
        assert_eq!(context.0, "TwentyTwo");
        assert_eq!(context.1, "pet-target-before-xp");
    }

    #[test]
    fn replaying_a_stored_damage_offset_does_not_allocate_another_encounter() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        let happened_at =
            NaiveDateTime::parse_from_str("2026-09-08 10:00:00", "%Y-%m-%d %H:%M:%S").unwrap();

        assert_eq!(
            record_damage_event(
                &connection,
                "test.log",
                10,
                "Tester hits Target for 50 points of damage.",
                "Tester",
                "Tester",
                happened_at,
                "Target",
                "hit",
                50,
                "melee",
            )
            .unwrap(),
            1
        );
        connection
            .execute(
                "UPDATE damage_encounters SET outcome='slain',ended_at=last_damage_at",
                [],
            )
            .unwrap();
        assert_eq!(
            record_damage_event(
                &connection,
                "test.log",
                10,
                "Tester hits Target for 50 points of damage.",
                "Tester",
                "Tester",
                happened_at,
                "Target",
                "hit",
                50,
                "melee",
            )
            .unwrap(),
            0
        );
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM damage_encounters", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn recognizes_common_split_log_names_without_treating_them_as_live() {
        for name in [
            "eqlog_Youngman_P1999Green.txt.1",
            "eqlog_Youngman_P1999Green_2.txt",
            "eqlog_Youngman_P1999Green-2026-09-06.txt",
            "eqlog_Youngman_P1999Green.20260906.140000.txt",
        ] {
            let path = std::path::Path::new(name);
            assert!(is_log(path), "{name} should be a recognized segment");
            assert!(!is_active_log(path), "{name} must never become live");
            assert_eq!(character_from_log(path).as_deref(), Some("Youngman"));
        }
        assert!(is_active_log(std::path::Path::new(
            "eqlog_Youngman_P1999Green.txt"
        )));
        assert!(!is_log(std::path::Path::new(
            "eqlog_Youngman_P1999Green.txt.bak"
        )));
    }

    #[test]
    fn protected_and_purged_fights_are_not_duplicated_or_recreated_by_rescan() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Tester_P1999Green.txt");
        fs::write(&log, b"[Sat Sep 05 10:00:00 2026] You crush a frost giant for 50 points of damage.\r\n[Sat Sep 05 10:00:01 2026] You have slain a frost giant!\r\n").unwrap();
        assert_eq!(scan_damage_file(&database, &log).unwrap(), 1);
        let id = database
            .connect()
            .unwrap()
            .query_row("SELECT id FROM damage_encounters", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        set_fight_protection(&database, id, true).unwrap();
        database
            .connect()
            .unwrap()
            .execute("DELETE FROM damage_scan_cursors", [])
            .unwrap();
        assert_eq!(scan_damage_file(&database, &log).unwrap(), 0);
        assert_eq!(
            database
                .connect()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM damage_encounters", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        delete_protected_fights(&database, &[id]).unwrap();
        database
            .connect()
            .unwrap()
            .execute("DELETE FROM damage_scan_cursors", [])
            .unwrap();
        assert_eq!(scan_damage_file(&database, &log).unwrap(), 0);
        assert_eq!(
            database
                .connect()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM damage_encounters", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn history_reconciliation_reads_every_split_segment_once() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let first = directory.path().join("eqlog_Youngman_P1999Green.txt.1");
        let second = directory.path().join("eqlog_Youngman_P1999Green_2.txt");
        fs::write(
            first,
            b"[Mon Aug 03 07:09:18 2026] --You have looted A Blue Throne.--\r\n",
        )
        .unwrap();
        fs::write(
            second,
            b"[Mon Aug 03 07:10:18 2026] --You have looted A White Throne.--\r\n",
        )
        .unwrap();
        let first_scan = scan_history_directory(&database, directory.path()).unwrap();
        let second_scan = scan_history_directory(&database, directory.path()).unwrap();
        assert_eq!(first_scan.files, 2);
        assert_eq!(first_scan.inserted, 2);
        assert_eq!(second_scan.inserted, 0);
        let count: i64 = database
            .connect()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM activity_loot_history", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn history_reconciliation_backfills_xp_after_the_general_cursor_is_current() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Tester_P1999Green.txt");
        fs::write(
            &log,
            b"[Mon Aug 03 07:09:18 2026] You gain experience!!\r\n[Mon Aug 03 07:09:28 2026] You gain experience!\r\n",
        )
        .unwrap();
        let size = fs::metadata(&log).unwrap().len();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO log_history_cursors(
                    source_file,character_name,byte_offset,file_size
                 ) VALUES(?,?,?,?)",
                rusqlite::params![log.display().to_string(), "Tester", size, size],
            )
            .unwrap();

        let first = scan_history_directory(&database, directory.path()).unwrap();
        let second = scan_history_directory(&database, directory.path()).unwrap();
        assert_eq!(first.inserted, 2);
        assert_eq!(second.inserted, 0);

        let connection = database.connect().unwrap();
        let events: Vec<String> = connection
            .prepare(
                "SELECT happened_at FROM experience_gain_events
                 ORDER BY happened_at",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            events,
            vec![
                "2026-08-03 07:09:18".to_owned(),
                "2026-08-03 07:09:28".to_owned()
            ]
        );
    }

    #[test]
    fn experience_rebuild_rewinds_only_xp_cursors_for_every_character() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('logs_directory',?)",
                [directory.path().display().to_string()],
            )
            .unwrap();
        let first = directory.path().join("eqlog_First_P1999Green.txt");
        let second = directory.path().join("eqlog_Second_P1999Green.txt");
        fs::write(
            &first,
            b"[Mon Aug 03 07:09:17 2026] Gnorbysiete has joined the group.\r\n[Mon Aug 03 07:09:18 2026] You gain party experience!!\r\n",
        )
        .unwrap();
        fs::write(
            &second,
            b"[Mon Aug 03 07:10:18 2026] You gain experience!!\r\n",
        )
        .unwrap();
        for path in [&first, &second] {
            let size = fs::metadata(path).unwrap().len();
            database
                .connect()
                .unwrap()
                .execute(
                    "INSERT INTO experience_backfill_cursors(
                        source_file,character_name,byte_offset,file_size
                     ) VALUES(?,?,?,?)",
                    rusqlite::params![
                        path.display().to_string(),
                        character_from_log(path).unwrap(),
                        size,
                        size
                    ],
                )
                .unwrap();
        }

        let mut progress = Vec::new();
        let result = rebuild_experience_history(&database, |value| progress.push(value)).unwrap();

        assert_eq!(result["files"], 2);
        assert_eq!(result["inserted"], 2);
        assert_eq!(progress.first().unwrap().completed_bytes, 0);
        assert_eq!(progress.last().unwrap().completed_files, 2);
        assert_eq!(
            progress.last().unwrap().completed_bytes,
            progress.last().unwrap().total_bytes
        );
        assert!(progress.last().unwrap().done);
        let connection = database.connect().unwrap();
        let first_group: Vec<String> = connection
            .prepare(
                "SELECT g.member_name
                 FROM experience_gain_group_members g
                 JOIN experience_gain_events e ON e.id=g.experience_gain_event_id
                 WHERE e.character_name='First'
                 ORDER BY g.member_name COLLATE NOCASE",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            first_group,
            vec!["First".to_owned(), "Gnorbysiete".to_owned()]
        );
        let characters: Vec<String> = connection
            .prepare(
                "SELECT DISTINCT character_name
                 FROM experience_gain_events
                 ORDER BY character_name",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(characters, vec!["First".to_owned(), "Second".to_owned()]);
    }

    #[test]
    fn rotated_segment_cannot_override_the_live_character() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('logs_directory',?)",
                [directory.path().display().to_string()],
            )
            .unwrap();
        let live = directory.path().join("eqlog_Youngman_P1999Green.txt");
        let rotated = directory.path().join("eqlog_Other_P1999Green.txt.1");
        fs::write(&live, b"").unwrap();
        fs::write(&rotated, b"").unwrap();
        let mut active = None;
        poll(
            &database,
            &mut active,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut None,
            Some(&rotated),
        )
        .unwrap();
        assert_eq!(active.as_deref(), Some(live.as_path()));
    }

    #[test]
    fn initial_folder_poll_imports_existing_exports() {
        let directory = tempfile::tempdir().unwrap();
        let logs = directory.path().join("Logs");
        fs::create_dir(&logs).unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('logs_directory',?)",
                [logs.display().to_string()],
            )
            .unwrap();
        let export = directory.path().join("Youngman-Inventory.txt");
        fs::write(&export, b"Primary\tA Blue Crown\t12345\t1\r\n").unwrap();
        let changed = poll(
            &database,
            &mut None,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut None,
            None,
        )
        .unwrap();
        let connection = database.connect().unwrap();
        let imported: i64 = connection
            .query_row("SELECT COUNT(*) FROM inventory_items", [], |row| row.get(0))
            .unwrap();
        let states: i64 = connection
            .query_row("SELECT COUNT(*) FROM export_import_state", [], |row| {
                row.get(0)
            })
            .unwrap();
        let queued: i64 = connection
            .query_row("SELECT COUNT(*) FROM planner_upload_jobs WHERE status='pending' AND payload_text<>''", [], |row| row.get(0))
            .unwrap();
        assert!(changed);
        assert_eq!(imported, 1);
        assert_eq!(states, 1);
        assert_eq!(queued, 1);
    }

    #[test]
    fn startup_reconciliation_skips_unchanged_exports_and_imports_offline_changes() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let export = directory.path().join("Youngman-Inventory.txt");
        fs::write(&export, b"Primary\tFirst Weapon\t1001\t1\r\n").unwrap();
        assert!(reconcile_exports(&database, directory.path(), &mut HashMap::new()).unwrap());
        assert!(!reconcile_exports(&database, directory.path(), &mut HashMap::new()).unwrap());
        fs::write(
            &export,
            b"Primary\tReplacement Weapon With Longer Name\t1002\t1\r\n",
        )
        .unwrap();
        assert!(reconcile_exports(&database, directory.path(), &mut HashMap::new()).unwrap());
        let connection = database.connect().unwrap();
        let imports: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM import_uploads WHERE status='auto import'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let item: String = connection
            .query_row("SELECT item_name FROM inventory_items", [], |row| {
                row.get(0)
            })
            .unwrap();
        let queued: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM planner_upload_jobs WHERE status='pending'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(imports, 2);
        assert_eq!(queued, 2);
        assert_eq!(item, "Replacement Weapon With Longer Name");
    }

    #[test]
    fn damage_scan_aggregates_encounters_and_closes_on_kill() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Sat Sep 05 10:00:00 2026] You slash a frost giant for 100 points of damage.\r\n\
[Sat Sep 05 10:00:00 2026] You have healed Legiteral for 999 points.\r\n\
[Sat Sep 05 10:00:01 2026] a frost giant was hit by non-melee for 250 points of damage.\r\n\
[Sat Sep 05 10:00:02 2026] a frost giant has taken 50 damage from your Engulfing Darkness.\r\n\
[Sat Sep 05 10:00:02 2026] Legiteral crushes a frost giant for 81 points of damage.\r\n\
[Sat Sep 05 10:00:02 2026] a frost giant hits YOU for 90 points of damage.\r\n\
[Sat Sep 05 10:00:02 2026] a frost giant bashes Legiteral for 60 points of damage.\r\n\
[Sat Sep 05 10:00:02 2026] Bakamore tells the guild, 'LoF 001 CH - Forsure'\r\n\
[Sat Sep 05 10:00:12 2026] Clerica tells the guild, 'lof 002 ch - Forsure'\r\n\
[Sat Sep 05 10:00:13 2026] You have slain a frost giant!\r\n",
        )
        .unwrap();

        assert_eq!(scan_damage_file(&database, &log).unwrap(), 7);
        assert_eq!(scan_damage_file(&database, &log).unwrap(), 0);
        let connection = database.connect().unwrap();
        let encounter: (i64, i64, i64, i64, i64, String) = connection
            .query_row(
                "SELECT total_damage,melee_damage,spell_damage,hit_count,max_hit,outcome
                 FROM damage_encounters",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(encounter, (231, 181, 50, 3, 100, "slain".into()));
        let player_damage = {
            let mut statement = connection
                .prepare(
                    "SELECT attacker_name,SUM(damage) FROM damage_events
                     GROUP BY attacker_name ORDER BY SUM(damage) DESC",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            player_damage,
            vec![("Youngman".into(), 150), ("Legiteral".into(), 81)]
        );
        let received = {
            let mut statement = connection
                .prepare(
                    "SELECT target_name,SUM(damage) FROM damage_received_events
                     GROUP BY target_name ORDER BY SUM(damage) DESC",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            received,
            vec![("Youngman".into(), 90), ("Legiteral".into(), 60)]
        );
        let participant_summary: i64 = connection
            .query_row(
                "SELECT SUM(total_damage) FROM damage_participant_summaries",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let target_summary: i64 = connection
            .query_row(
                "SELECT SUM(total_damage) FROM damage_target_summaries",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(participant_summary, 231);
        assert_eq!(target_summary, 150);
        let calls = {
            let mut statement = connection
                .prepare(
                    "SELECT cleric_name,call_number,target_name,happened_at
                     FROM cleric_heal_calls ORDER BY happened_at",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "Bakamore");
        assert_eq!(calls[0].1, 1);
        assert_eq!(calls[0].2.as_deref(), Some("Forsure"));
        assert_eq!(calls[1].0, "Clerica");
        assert_eq!(calls[1].1, 2);
    }

    #[test]
    fn backlog_replay_reuses_closed_encounters_when_detail_rows_are_missing() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        let source = "eqlog_Replay_P1999Green.txt";
        connection
            .execute(
                "INSERT INTO damage_encounters(
                    character_name,mob_name,started_at,last_damage_at,ended_at,outcome,
                    source_file,first_source_offset,last_source_offset
                 ) VALUES
                    ('Replay','Target One','2026-09-07 10:00:00','2026-09-07 10:00:00',
                     '2026-09-07 10:00:00','slain',?,10,10),
                    ('Replay','Target Two','2026-09-07 10:01:00','2026-09-07 10:01:00',
                     '2026-09-07 10:01:00','slain',?,20,20)",
                rusqlite::params![source, source],
            )
            .unwrap();
        let outgoing_at =
            NaiveDateTime::parse_from_str("2026-09-07 10:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        let incoming_at =
            NaiveDateTime::parse_from_str("2026-09-07 10:01:00", "%Y-%m-%d %H:%M:%S").unwrap();

        assert_eq!(
            record_damage_event(
                &connection,
                source,
                10,
                "Replay crushes Target One for 50 points of damage.",
                "Replay",
                "Replay",
                outgoing_at,
                "Target One",
                "crush",
                50,
                "melee",
            )
            .unwrap(),
            1
        );
        assert_eq!(
            record_incoming_damage_event(
                &connection,
                source,
                20,
                "Target Two hits Replay for 25 points of damage.",
                "Replay",
                incoming_at,
                "Target Two",
                "Replay",
                "hit",
                25,
            )
            .unwrap(),
            1
        );

        let encounter_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM damage_encounters", [], |row| {
                row.get(0)
            })
            .unwrap();
        let outgoing_encounter: i64 = connection
            .query_row("SELECT encounter_id FROM damage_events", [], |row| {
                row.get(0)
            })
            .unwrap();
        let incoming_encounter: i64 = connection
            .query_row(
                "SELECT encounter_id FROM damage_received_events",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(encounter_count, 2);
        assert_eq!((outgoing_encounter, incoming_encounter), (1, 2));
    }
    #[test]
    fn generic_non_melee_requires_recent_confirmed_local_spell_activity() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        let source = "eqlog_Asquatii_P1999Green.txt";
        let started =
            chrono::NaiveDateTime::parse_from_str("2026-09-06 10:53:00", "%Y-%m-%d %H:%M:%S")
                .unwrap();
        record_damage_event(
            &connection,
            source,
            1,
            "melee",
            "Asquatii",
            "Asquatii",
            started,
            "Hexbone skeleton",
            "crush",
            37,
            "melee",
        )
        .unwrap();
        let encounter_id: i64 = connection
            .query_row("SELECT id FROM damage_encounters", [], |row| row.get(0))
            .unwrap();
        connection
            .execute(
                "INSERT INTO combat_spell_activity(
                    encounter_id,spell_name,target_name,caster_name,source_kind,happened_at,
                    source_file,landing_source_offset
                 ) VALUES(?,?,?,?,?,?,?,?)",
                rusqlite::params![
                    encounter_id,
                    "Dawncall",
                    "Hexbone skeleton",
                    "Asquatii",
                    "direct",
                    "2026-09-06 10:53:01",
                    source,
                    2
                ],
            )
            .unwrap();
        let recorded = record_damage_event(
            &connection,
            source,
            3,
            "generic direct damage",
            "Asquatii",
            "Asquatii",
            started + chrono::Duration::seconds(2),
            "Hexbone skeleton",
            "non-melee",
            125,
            "spell",
        )
        .unwrap();
        assert_eq!(recorded, 1);
        let resolved: (String, i64) = connection
            .query_row(
                "SELECT attack_kind,damage FROM damage_events WHERE source_offset=3",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(resolved, ("Dawncall".into(), 125));

        connection
            .execute(
                "INSERT INTO combat_spell_activity(
                    encounter_id,spell_name,target_name,caster_name,source_kind,happened_at,
                    source_file,landing_source_offset
                 ) VALUES(?,?,?,?,?,?,?,?)",
                rusqlite::params![
                    encounter_id,
                    "Essence Tap",
                    "Hexbone skeleton",
                    "Asquatii",
                    "proc",
                    "2026-09-06 10:53:03",
                    source,
                    4
                ],
            )
            .unwrap();
        let duplicate_proc_damage = record_damage_event(
            &connection,
            source,
            5,
            "generic proc damage",
            "Asquatii",
            "Asquatii",
            started + chrono::Duration::seconds(4),
            "Hexbone skeleton",
            "non-melee",
            20,
            "spell",
        )
        .unwrap();
        assert_eq!(duplicate_proc_damage, 0);
    }
    #[test]
    fn damage_scan_tracks_pet_outgoing_and_incoming_damage() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Valmezz_P1999Green.txt");
        fs::write(
            &log,
            b"[Mon Sep 07 06:18:16 2026] Treasure Chest tells you, 'Attacking Grink Master.'\r\n\
[Mon Sep 07 06:18:16 2026] Treasure Chest hits Grink for 149 points of damage.\r\n\
[Mon Sep 07 06:18:17 2026] You crush Grink for 50 points of damage.\r\n\
[Mon Sep 07 06:18:18 2026] Guard McStinkles bites Grink for 122 points of damage.\r\n\
[Mon Sep 07 06:18:18 2026] Grink bites Treasure Chest for 86 points of damage.\r\n\
[Mon Sep 07 06:18:18 2026] Grink hits Guard McStinkles for 65 points of damage.\r\n\
[Mon Sep 07 06:18:19 2026] You have slain Grink!\r\n",
        )
        .unwrap();

        assert_eq!(scan_damage_file(&database, &log).unwrap(), 6);
        assert_eq!(scan_damage_file(&database, &log).unwrap(), 0);
        let connection = database.connect().unwrap();
        let fighters = {
            let mut statement = connection
                .prepare(
                    "SELECT attacker_name,SUM(damage) FROM damage_events
                     GROUP BY attacker_name ORDER BY SUM(damage) DESC",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            fighters,
            vec![
                ("Treasure Chest".into(), 149),
                ("Guard McStinkles".into(), 122),
                ("Valmezz".into(), 50),
            ]
        );
        let incoming = {
            let mut statement = connection
                .prepare(
                    "SELECT target_name,SUM(damage) FROM damage_received_events
                     GROUP BY target_name ORDER BY SUM(damage) DESC",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            incoming,
            vec![
                ("Treasure Chest".into(), 86),
                ("Guard McStinkles".into(), 65)
            ]
        );
        let target_summary: i64 = connection
            .query_row(
                "SELECT SUM(total_damage) FROM damage_target_summaries",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(target_summary, 151);
    }
    #[test]
    fn active_target_wins_over_stale_attacker_encounter() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        let source = "eqlog_Valmezz_P1999Green.txt";
        connection
            .execute(
                "INSERT INTO damage_encounters(
                    character_name,mob_name,started_at,last_damage_at,source_file,
                    first_source_offset,last_source_offset
                 ) VALUES
                    ('Valmezz','Treasure Chest','2026-09-08 10:32:30','2026-09-08 10:32:30',?,10,10),
                    ('Valmezz','Tunare Puppet','2026-09-08 10:32:36','2026-09-08 10:32:36',?,20,20)",
                rusqlite::params![source, source],
            )
            .unwrap();
        let happened_at =
            NaiveDateTime::parse_from_str("2026-09-08 10:32:43", "%Y-%m-%d %H:%M:%S").unwrap();

        assert_eq!(
            record_observed_melee_event(
                &connection,
                source,
                30,
                "Treasure Chest hits Tunare Puppet for 239 points of damage.",
                "Valmezz",
                happened_at,
                "Treasure Chest",
                "Tunare Puppet",
                "hit",
                239,
            )
            .unwrap(),
            1
        );
        let routed: (i64, String, i64) = connection
            .query_row(
                "SELECT encounter_id,attacker_name,damage FROM damage_events WHERE source_offset=30",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(routed, (2, "Treasure Chest".into(), 239));
        let incoming: i64 = connection
            .query_row("SELECT COUNT(*) FROM damage_received_events", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(incoming, 0);
    }
    #[test]
    fn damage_events_use_the_latest_known_character_weapon_loadout() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO character_weapon_loadouts(
                character_name,captured_at,primary_weapon_name,secondary_weapon_name,source_file
             ) VALUES('Youngman','2026-09-05 09:59:00','Wurmslayer','Sarnak Warhammer','first'),
                     ('Youngman','2026-09-05 10:00:01','Epic Blade',NULL,'second')",
                [],
            )
            .unwrap();
        drop(connection);
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Sat Sep 05 10:00:00 2026] You slash a frost giant for 100 points of damage.\r\n\
[Sat Sep 05 10:00:02 2026] You slash a frost giant for 110 points of damage.\r\n",
        )
        .unwrap();

        assert_eq!(scan_damage_file(&database, &log).unwrap(), 2);
        let connection = database.connect().unwrap();
        let weapons = {
            let mut statement = connection
                .prepare(
                    "SELECT w.primary_weapon_name,w.secondary_weapon_name
                 FROM damage_events e JOIN character_weapon_loadouts w ON w.id=e.weapon_loadout_id
                 ORDER BY e.happened_at",
                )
                .unwrap();
            statement
                .query_map([], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            weapons[0],
            (Some("Wurmslayer".into()), Some("Sarnak Warhammer".into()))
        );
        assert_eq!(weapons[1], (Some("Epic Blade".into()), None));
    }

    #[test]
    fn damage_scan_splits_same_mob_after_two_minute_gap() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Sat Sep 05 10:00:00 2026] You hit a skeleton for 10 points of damage.\r\n\
[Sat Sep 05 10:02:01 2026] You hit a skeleton for 20 points of damage.\r\n",
        )
        .unwrap();

        assert_eq!(scan_damage_file(&database, &log).unwrap(), 2);
        let connection = database.connect().unwrap();
        let encounters: i64 = connection
            .query_row("SELECT COUNT(*) FROM damage_encounters", [], |row| {
                row.get(0)
            })
            .unwrap();
        let disengaged: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM damage_encounters WHERE outcome='disengaged'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(encounters, 2);
        assert_eq!(disengaged, 1);
    }

    #[test]
    fn opening_miss_does_not_start_the_fighter_or_encounter_clock() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Sat Sep 05 10:00:00 2026] You try to slash a frost giant, but miss!\r\n\
[Sat Sep 05 10:00:05 2026] You slash a frost giant for 100 points of damage.\r\n",
        )
        .unwrap();

        assert_eq!(scan_damage_file(&database, &log).unwrap(), 1);
        let connection = database.connect().unwrap();
        let encounter_start: String = connection
            .query_row("SELECT started_at FROM damage_encounters", [], |row| {
                row.get(0)
            })
            .unwrap();
        let participant: (i64, i64, String, String) = connection
            .query_row(
                "SELECT total_damage,hit_count,first_damage_at,last_damage_at
                 FROM damage_participant_summaries WHERE attacker_name='Youngman'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(encounter_start, "2026-09-05 10:00:05");
        assert_eq!(
            participant,
            (
                100,
                1,
                "2026-09-05 10:00:05".into(),
                "2026-09-05 10:00:05".into()
            )
        );
    }

    #[test]
    fn notified_log_path_wins_over_directory_timestamp_order() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let first = directory.path().join("eqlog_Youngman_P1999Green.txt");
        let second = directory.path().join("eqlog_Other_P1999Green.txt");
        fs::write(&first, b"").unwrap();
        fs::write(&second, b"").unwrap();
        database.connect().unwrap().execute(
            "INSERT INTO app_settings(key,value) VALUES('logs_directory',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [directory.path().display().to_string()],
        ).unwrap();
        let mut active = None;
        poll(
            &database,
            &mut active,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut None,
            Some(&first),
        )
        .unwrap();
        let character: String = database
            .connect()
            .unwrap()
            .query_row(
                "SELECT value FROM app_settings WHERE key='active_character'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(active.as_deref(), Some(first.as_path()));
        assert_eq!(character, "Youngman");
    }
    #[test]
    fn character_switch_preserves_new_group_evidence_from_backlog() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('logs_directory',?)",
                [directory.path().display().to_string()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('active_character','Youngman')",
                [],
            )
            .unwrap();
        connection.execute_batch("INSERT INTO app_settings(key,value) VALUES('damage_target_character','Youngman'); INSERT INTO app_settings(key,value) VALUES('damage_target_encounter_id','99');").unwrap();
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
        drop(connection);

        let previous_log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        let next_log = directory.path().join("eqlog_Valmezz_P1999Green.txt");
        fs::write(&previous_log, b"").unwrap();
        fs::write(
            &next_log,
            b"[Fri Sep 04 12:27:20 2026] Posed tells the group, 'ready'\r\n",
        )
        .unwrap();

        let mut active = Some(previous_log);
        let mut offsets = HashMap::from([(next_log.clone(), 0)]);
        poll(
            &database,
            &mut active,
            &mut offsets,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut None,
            Some(&next_log),
        )
        .unwrap();

        let connection = database.connect().unwrap();
        let group_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM current_group", [], |row| row.get(0))
            .unwrap();
        let active_character: String = connection
            .query_row(
                "SELECT value FROM app_settings WHERE key='active_character'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let target_preferences: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM app_settings WHERE key LIKE 'damage_target_%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(group_count, 2);
        assert_eq!(active_character, "Valmezz");
        assert_eq!(target_preferences, 0);
    }

    #[test]
    fn unknown_longer_item_phrase_does_not_collapse_to_known_suffix() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute("DELETE FROM master_items WHERE item_id=4294", [])
            .unwrap();
        connection
            .execute(
                "INSERT INTO master_items(item_id,item_name,source) VALUES(17789,'Shackles','test')",
                [],
            )
            .unwrap();

        assert!(resolve_linked_items(
            &connection,
            "'Dusty Rusted Shackles where did that other lizard go'",
            &[],
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn comma_separated_item_list_requires_exact_catalog_matches() {
        assert_eq!(
            super::exact_linked_item_list(
                "Bracelet of Exertion, Honeyed Nectar 333, Virulent Poison 222"
            )
            .unwrap(),
            ["Bracelet of Exertion", "Honeyed Nectar", "Virulent Poison"]
        );
        assert!(super::exact_linked_item_list("Ask about Bracelet, Honeyed Nectar 333").is_none());
    }

    #[test]
    fn resolves_case_and_apostrophe_variants_to_the_master_item() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO master_items(item_id,item_name,source)
                 VALUES(20819,'Elders Earring','test')
                 ON CONFLICT(item_id) DO UPDATE SET item_name=excluded.item_name",
                [],
            )
            .unwrap();

        assert_eq!(
            resolve_linked_items(&connection, "'Elder's Earring'", &[]).unwrap(),
            vec!["Elders Earring"]
        );
        assert_eq!(
            resolve_linked_items(&connection, "'still 7500 for elders earring'", &[]).unwrap(),
            vec!["Elders Earring"]
        );
    }

    #[test]
    fn live_damage_uses_notified_character_without_running_directory_backfill() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('logs_directory',?)",
                [directory.path().display().to_string()],
            )
            .unwrap();
        let current = directory.path().join("eqlog_Valmonk_P1999Green.txt");
        let archived = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &current,
            b"[Sat Sep 05 09:15:00 2026] You crush a snow cougar for 79 points of damage.\r\n",
        )
        .unwrap();
        fs::write(
            &archived,
            b"[Sat Sep 05 08:00:00 2026] You hit a skeleton for 10 points of damage.\r\n",
        )
        .unwrap();

        let mut active = None;
        let mut offsets = HashMap::from([(current.clone(), 0)]);
        let changed = poll(
            &database,
            &mut active,
            &mut offsets,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut None,
            Some(&current),
        )
        .unwrap();

        let connection = database.connect().unwrap();
        let active_character: String = connection
            .query_row(
                "SELECT value FROM app_settings WHERE key='active_character'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let damage: i64 = connection
            .query_row("SELECT total_damage FROM damage_encounters", [], |row| {
                row.get(0)
            })
            .unwrap();
        let backfill_cursors: i64 = connection
            .query_row("SELECT COUNT(*) FROM damage_scan_cursors", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert!(changed, "live damage must request a UI refresh");
        assert_eq!(active_character, "Valmonk");
        assert_eq!(damage, 79);
        assert_eq!(
            backfill_cursors, 0,
            "live polling must not start a full history scan"
        );
    }

    #[test]
    fn isolated_cleric_call_requests_an_immediate_ui_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Sat Sep 05 16:40:29 2026] Bakamore tells the guild, 'LoF 001 CH - Forsure'\r\n",
        )
        .unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        let changed = process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();
        assert!(changed, "a CH call must request an immediate UI refresh");
        let connection = database.connect().unwrap();
        let call: (String, i64, Option<String>) = connection
            .query_row(
                "SELECT cleric_name,call_number,target_name FROM cleric_heal_calls",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(call, ("Bakamore".into(), 1, Some("Forsure".into())));
    }

    #[test]
    fn guild_slow_call_is_persisted_and_requests_an_immediate_ui_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Sat Sep 05 16:40:29 2026] Shaman tells the guild, 'slow a frost giant'\r\n",
        )
        .unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        let changed = process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();
        assert!(
            changed,
            "a guild slow call must immediately refresh CH state"
        );
        let connection = database.connect().unwrap();
        let evidence: (String, String, String) = connection
            .query_row(
                "SELECT character_name,speaker_name,mob_name FROM guild_slow_calls",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            evidence,
            ("Youngman".into(), "Shaman".into(), "a frost giant".into())
        );
    }

    #[test]
    fn isolated_mob_death_requests_ui_refresh_for_chain_shutdown() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Sat Sep 05 16:40:20 2026] You hit a frost giant for 10 points of damage.\r\n",
        )
        .unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&log).unwrap();
        file.write_all(b"[Sat Sep 05 16:40:30 2026] You have slain a frost giant!\r\n")
            .unwrap();
        let changed = process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();
        assert!(changed, "a mob death must immediately refresh CH state");
        let connection = database.connect().unwrap();
        let outcome: String = connection
            .query_row("SELECT outcome FROM damage_encounters", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(outcome, "slain");
    }

    #[test]
    fn processes_multiple_new_loot_lines_with_distinct_offsets() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(&log, b"[Mon Aug 03 07:09:18 2026] --You have looted a Tears of Prexus.--\r\n[Mon Aug 03 07:09:19 2026] --Vinkledoo has looted Blue Throne.--\r\n").unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        let changed = process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();
        assert!(changed, "inserted loot must request a UI refresh");
        let connection = database.connect().unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM loot_drops", [], |row| row.get(0))
            .unwrap();
        let distinct: i64 = connection
            .query_row(
                "SELECT COUNT(DISTINCT source_offset) FROM loot_drops",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((count, distinct), (2, 2));
    }

    #[test]
    fn loot_restores_the_latest_mob_from_persisted_history_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        let kill = "[Mon Aug 03 07:09:17 2026] You have slain a frost giant!\r\n";
        let loot = "[Mon Aug 03 07:09:18 2026] --You have looted a Giant Warrior Helmet.--\r\n";
        fs::write(&log, format!("{kill}{loot}")).unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO activity_mob_history(
                happened_at,character_name,mob_name,killer_name,raw_line,source_file,source_offset
             ) VALUES('2026-08-03 07:09:17','Youngman','a frost giant','Youngman',?,?,0)",
                rusqlite::params![kill.trim_end(), log.display().to_string()],
            )
            .unwrap();
        let mut offsets = HashMap::from([(log.clone(), kill.len() as u64)]);
        let mut last_mob = HashMap::from([(log.clone(), "an old corpse".to_owned())]);

        process_log(&database, &log, &mut offsets, &mut last_mob).unwrap();

        let mob_name: String = database
            .connect()
            .unwrap()
            .query_row(
                "SELECT mob_name FROM loot_drops WHERE item_name='Giant Warrior Helmet'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mob_name, "a frost giant");
        assert_eq!(
            last_mob.get(&log).map(String::as_str),
            Some("a frost giant")
        );
    }

    #[test]
    fn loot_can_restore_a_recent_mob_from_the_previous_split_log() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        let previous = directory.path().join("eqlog_Youngman_P1999Green.txt.1");
        fs::write(
            &log,
            b"[Mon Aug 03 07:09:18 2026] --You have looted a Giant Warrior Helmet.--\r\n",
        )
        .unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO activity_mob_history(
                happened_at,character_name,mob_name,killer_name,raw_line,source_file,source_offset
             ) VALUES('2026-08-03 07:05:00','Youngman','a frost giant','Youngman','kill',?,100)",
                [previous.display().to_string()],
            )
            .unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);

        process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();

        let mob_name: String = database
            .connect()
            .unwrap()
            .query_row(
                "SELECT mob_name FROM loot_drops WHERE item_name='Giant Warrior Helmet'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(mob_name, "a frost giant");
    }

    #[test]
    fn persisted_live_cursor_recovers_loot_written_while_stopped() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('logs_directory',?)",
                [directory.path().display().to_string()],
            )
            .unwrap();

        let log = directory.path().join("eqlog_Valmezz_P1999Green.txt");
        fs::write(
            &log,
            b"[Fri Sep 04 12:20:00 2026] --You have looted A Blue Throne.--\r\n",
        )
        .unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();

        fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(b"[Fri Sep 04 12:27:20 2026] --Hansz has looted a A White Throne.--\r\n")
            .unwrap();

        let mut active = None;
        poll(
            &database,
            &mut active,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut None,
            Some(&log),
        )
        .unwrap();

        let connection = database.connect().unwrap();
        let recovered: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM loot_drops
                 WHERE looter_name='Hansz' AND item_name='A White Throne'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(recovered, 1);
    }

    #[test]
    fn upgrade_without_cursor_replays_from_last_live_loot() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('logs_directory',?)",
                [directory.path().display().to_string()],
            )
            .unwrap();

        let log = directory.path().join("eqlog_Valmezz_P1999Green.txt");
        let first = "[Fri Sep 04 12:20:00 2026] --You have looted A Blue Throne.--";
        fs::write(
            &log,
            format!(
                "{first}\r\n[Fri Sep 04 12:27:20 2026] --Hansz has looted a A White Throne.--\r\n"
            ),
        )
        .unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO loot_drops(
                    happened_at,item_name,looter_name,raw_line,source_file,source_offset
                 ) VALUES('2026-09-04 12:20:00','A Blue Throne','Valmezz',?,?,0)",
                rusqlite::params![first, log.display().to_string()],
            )
            .unwrap();

        let mut active = None;
        poll(
            &database,
            &mut active,
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut None,
            Some(&log),
        )
        .unwrap();

        let connection = database.connect().unwrap();
        let total: i64 = connection
            .query_row("SELECT COUNT(*) FROM loot_drops", [], |row| row.get(0))
            .unwrap();
        let recovered: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM loot_drops
                 WHERE looter_name='Hansz' AND item_name='A White Throne'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((total, recovered), (2, 1));
    }

    #[test]
    fn death_report_backfill_captures_exactly_the_previous_thirty_complete_lines() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Derpscleric_P1999Green.txt");
        let mut contents = String::new();
        for index in 1..=1005 {
            contents.push_str(&format!(
                "[Tue Sep 01 12:31:20 2026] context line {index}\r\n"
            ));
        }
        contents
            .push_str("[Tue Sep 01 12:31:21 2026] You have been slain by Overking Bathezid!\r\n");
        fs::write(&log, contents).unwrap();

        assert_eq!(scan_death_report_file(&database, &log).unwrap(), 1);
        assert_eq!(scan_death_report_file(&database, &log).unwrap(), 0);

        let connection = database.connect().unwrap();
        let report: (String, String, i64) = connection
            .query_row(
                "SELECT character_name,killer_name,source_offset FROM death_reports",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let context: Vec<String> = connection
            .prepare(
                "SELECT raw_line FROM death_report_entries
                 ORDER BY sequence_number",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(report.0, "Derpscleric");
        assert_eq!(report.1, "Overking Bathezid");
        assert!(report.2 > 0);
        assert_eq!(context.len(), 30);
        assert!(context.first().unwrap().ends_with("context line 976"));
        assert!(context.last().unwrap().ends_with("context line 1005"));
    }

    #[test]
    fn history_then_live_replay_does_not_close_the_newer_encounter() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = directory.path().join("eqlog_Tester_P1999Green.txt");
        fs::write(&log, b"[Sat Sep 05 10:00:00 2026] You crush a frost giant for 50 points of damage.\n[Sat Sep 05 10:00:01 2026] You have slain a frost giant!\n[Sat Sep 05 10:01:00 2026] You crush a frost giant for 30 points of damage.\n").unwrap();
        scan_damage_file(&database, &log).unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();
        let db = database.connect().unwrap();
        let summary: (i64, i64, i64) = db
            .query_row(
                "SELECT COUNT(*),SUM(total_damage),SUM(outcome='active') FROM damage_encounters",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(summary, (2, 80, 1));
    }

    #[test]
    fn history_scan_backfills_all_characters_and_resumes_without_duplicates() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let youngman = directory.path().join("eqlog_Youngman_P1999Green.txt");
        let posed = directory.path().join("eqlog_Posed_P1999Green.txt");
        fs::write(
            &youngman,
            b"[Mon Aug 03 07:09:18 2026] --You have looted a Tears of Prexus.--\r\n[Mon Aug 03 07:09:19 2026] You have slain a mortiferous golem!\r\n",
        )
        .unwrap();
        fs::write(
            &posed,
            b"[Mon Aug 03 07:09:20 2026] [Youngman] has offered you a Blue Diamond.\r\n[Mon Aug 03 07:09:22 2026] You have gained a level! Welcome to level 54!\r\n",
        )
        .unwrap();

        let first = scan_history_directory(&database, directory.path()).unwrap();
        let second = scan_history_directory(&database, directory.path()).unwrap();
        assert_eq!((first.files, first.inserted), (2, 4));
        assert_eq!(second.inserted, 0);

        fs::OpenOptions::new()
            .append(true)
            .open(&youngman)
            .unwrap()
            .write_all(b"[Mon Aug 03 07:09:21 2026] a fire giant has been slain by Posed!\r\n")
            .unwrap();
        let third = scan_history_directory(&database, directory.path()).unwrap();
        assert_eq!(third.inserted, 1);

        let connection = database.connect().unwrap();
        let loot: (String, String) = connection
            .query_row(
                "SELECT character_name,item_name FROM activity_loot_history",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        let offered: (String, String, String) = connection
            .query_row(
                "SELECT character_name,offerer_name,item_name FROM activity_offer_history",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let mobs: i64 = connection
            .query_row("SELECT COUNT(*) FROM activity_mob_history", [], |row| {
                row.get(0)
            })
            .unwrap();
        let level: (String, i64, String) = connection
            .query_row(
                "SELECT character_name,level,direction FROM activity_level_history",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(loot, ("Youngman".into(), "Tears of Prexus".into()));
        assert_eq!(
            offered,
            ("Posed".into(), "Youngman".into(), "Blue Diamond".into())
        );
        assert_eq!(mobs, 2);
        assert_eq!(level, ("Posed".into(), 54, "gained".into()));
    }

    #[test]
    fn clears_the_entire_group_when_the_local_player_is_removed() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO known_members(name) VALUES('Youngman'),('Posed'),('Nukeman')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO current_group(member_id) SELECT id FROM known_members",
                [],
            )
            .unwrap();
        drop(connection);

        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Mon Aug 03 07:35:16 2026] You have been removed from the group.\r\n",
        )
        .unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();

        let connection = database.connect().unwrap();
        let active_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM current_group", [], |row| row.get(0))
            .unwrap();
        let remembered_count: i64 = connection
            .query_row("SELECT COUNT(*) FROM known_members", [], |row| row.get(0))
            .unwrap();
        assert_eq!(active_count, 0);
        assert_eq!(remembered_count, 3);
    }

    #[test]
    fn local_player_join_starts_a_fresh_group_roster() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO known_members(name) VALUES('Youngman'),('StaleMember')",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO current_group(member_id) SELECT id FROM known_members WHERE name='StaleMember'",
                [],
            )
            .unwrap();
        drop(connection);

        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Wed Nov 04 05:58:51 2026] You have joined the group.\r\n",
        )
        .unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();

        let connection = database.connect().unwrap();
        let active: Vec<String> = connection
            .prepare(
                "SELECT m.name FROM current_group g JOIN known_members m ON m.id=g.member_id ORDER BY m.name",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(active, vec!["Youngman"]);
    }

    #[test]
    fn captures_merchant_activity_only_while_enabled() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection.execute("INSERT INTO master_items(item_id,item_name,source) VALUES(1,'This Item','test'),(2,'That Item','test')",[]).unwrap();
        drop(connection);

        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        fs::write(
            &log,
            b"[Mon Aug 03 07:09:18 2026] Trader auctions, 'WTS This Item 1300, That Item'\r\n",
        )
        .unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();
        let connection = database.connect().unwrap();
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM merchant_messages", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        connection
            .execute(
                "UPDATE app_settings SET value='true' WHERE key='merchant_mode_enabled'",
                [],
            )
            .unwrap();
        drop(connection);

        fs::write(&log, b"[Mon Aug 03 07:09:19 2026] Buyer auctions, 'WTB This Item 1.5k / That Item'\r\n[Mon Aug 03 07:09:20 2026] Buyer tells you, 'Still available?'\r\n").unwrap();
        offsets.insert(log.clone(), 0);
        process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();
        let connection = database.connect().unwrap();
        let messages = connection
            .query_row("SELECT COUNT(*) FROM merchant_messages", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        let items = connection
            .query_row("SELECT COUNT(*) FROM merchant_message_items", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap();
        let price = connection
            .query_row(
                "SELECT asking_price_pp FROM merchant_message_items ORDER BY id LIMIT 1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        assert_eq!((messages, items, price), (2, 2, 1500));
    }

    #[test]
    fn captures_group_and_guild_item_links_with_group_presence() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO master_items(item_id,item_name,source)
                 VALUES(1,'Water Sprinkler of Nem Ankh','test')",
                [],
            )
            .unwrap();
        drop(connection);
        let log = directory.path().join("eqlog_Youngman_P1999Green.txt");
        let group_link = format!("\u{12}{}A Blue Crown\u{12}", "0".repeat(45));
        let guild_link = format!("\u{12}{}      White Dragon Scale \u{12}", "A".repeat(45));
        fs::write(
            &log,
            format!(
                "[Mon Aug 03 07:16:30 2026] Posed tells the group, '{group_link}'\r\n[Mon Aug 03 07:16:31 2026] Skriz tells the guild, '{guild_link}'\r\n[Thu Aug 27 12:41:43 2026] Dubbyl tells the group, 'Water Sprinkler of Nem Ankh'\r\n[Tue Sep 08 08:48:06 2026] Tranquellious tells the guild, 'Gleaming Serrated Blade rotting in CoM. 5m25s'\r\n[Thu Aug 27 12:41:44 2026] Dubbyl tells the group, 'ordinary conversation'\r\n"
            ),
        )
        .unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        process_log(&database, &log, &mut offsets, &mut HashMap::new()).unwrap();

        let connection = database.connect().unwrap();
        let linked: i64 = connection
            .query_row("SELECT COUNT(*) FROM linked_loot_items", [], |row| {
                row.get(0)
            })
            .unwrap();
        let grouped: i64 = connection
            .query_row("SELECT COUNT(*) FROM current_group", [], |row| row.get(0))
            .unwrap();
        let guild_member_active: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM current_group g JOIN known_members m ON m.id=g.member_id WHERE m.name='Skriz'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let plain_item: String = connection
            .query_row(
                "SELECT item_name FROM linked_loot_items WHERE speaker_name='Dubbyl'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let contextual_item: String = connection
            .query_row(
                "SELECT item_name FROM linked_loot_items WHERE speaker_name='Tranquellious'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((linked, grouped, guild_member_active), (4, 3, 0));
        assert_eq!(plain_item, "Water Sprinkler of Nem Ankh");
        assert_eq!(contextual_item, "Gleaming Serrated Blade");
    }
}
