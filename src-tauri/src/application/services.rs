use chrono::{DateTime, Local, Utc};
use encoding_rs::WINDOWS_1252;
use reqwest::blocking::Client;
use rusqlite::{
    backup::{Backup, StepResult},
    params, Connection, OpenFlags, OptionalExtension,
};
use semver::Version;
use serde_json::{json, Value};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};
use tauri::Emitter;
use tiny_http::{Header, Method, Response, Server};

use super::{data, model_pack, spawn_timers};
use crate::infrastructure::database::{Database, LogSourceMode};

const LATEST_RELEASE_API: &str =
    "https://api.github.com/repos/valryte-dev/everquest-loot-tracker-v3/releases/latest";
const RELEASES_URL: &str =
    "https://github.com/valryte-dev/everquest-loot-tracker-v3/releases/latest";
const RELEASES_PREFIX: &str = "https://github.com/valryte-dev/everquest-loot-tracker-v3/releases/";
const RELEASE_DOWNLOAD_PREFIX: &str =
    "https://github.com/valryte-dev/everquest-loot-tracker-v3/releases/download/";

fn preferred_release_asset(release: &Value, platform: &str) -> Option<(String, String, String)> {
    let suffixes: &[&str] = match platform {
        "windows" => &["_x64-setup.exe", ".msi"],
        "macos" => &["_universal.dmg", ".dmg"],
        "linux" => &["_amd64.appimage", ".flatpak", "_amd64.deb", ".rpm"],
        _ => return None,
    };
    let assets = release.get("assets")?.as_array()?;
    for suffix in suffixes {
        if let Some(asset) = assets.iter().find(|asset| {
            asset
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.to_ascii_lowercase().ends_with(suffix))
        }) {
            let name = asset.get("name")?.as_str()?;
            let url = asset.get("browser_download_url")?.as_str()?;
            if !url.starts_with(RELEASE_DOWNLOAD_PREFIX) {
                continue;
            }
            let digest = asset
                .get("digest")
                .and_then(Value::as_str)
                .filter(|value| value.starts_with("sha256:"))
                .unwrap_or("");
            return Some((url.to_owned(), name.to_owned(), digest.to_owned()));
        }
    }
    None
}

pub fn start_update_check(
    database: Database,
    app_handle: tauri::AppHandle,
    revision: Arc<AtomicU64>,
) {
    thread::spawn(move || {
        if update_check_is_recent(&database) {
            return;
        }
        if check_for_update(&database).is_ok() {
            revision.fetch_add(1, Ordering::Relaxed);
            let _ = app_handle.emit("data-changed", "update.check");
        }
    });
}

pub fn start_market_refresh(
    database: Database,
    app_handle: tauri::AppHandle,
    revision: Arc<AtomicU64>,
) {
    thread::spawn(move || {
        let recent = database.connect().ok().and_then(|connection| {
            connection.query_row(
                "SELECT MAX(fetched_at) FROM item_market_values WHERE server='Green' COLLATE NOCASE AND is_manual=0",
                [],
                |row| row.get::<_, Option<String>>(0),
            ).ok().flatten()
        }).and_then(|value| DateTime::parse_from_rfc3339(&value).ok())
          .is_some_and(|value| Utc::now().signed_duration_since(value.with_timezone(&Utc)).num_hours() < 24);
        if recent {
            return;
        }
        let result = refresh_market(&database);
        {
            let _writer_guard = database.writer_guard();
            if let Ok(connection) = database.connect() {
                let (level, message) = match &result {
                    Ok(value) => (
                        "info",
                        format!("PigParse market refresh loaded {} records", value["count"]),
                    ),
                    Err(error) => ("error", format!("PigParse market refresh failed: {error}")),
                };
                let _ = connection.execute(
                    "INSERT INTO application_logs(level,area,message) VALUES(?, 'market', ?)",
                    params![level, message],
                );
            }
        }
        if result.is_ok() {
            revision.fetch_add(1, Ordering::Relaxed);
            let _ = app_handle.emit("data-changed", "market.refresh");
        }
    });
}

pub fn check_for_update(database: &Database) -> Result<Value, String> {
    let checked_at = Utc::now().to_rfc3339();
    let response = Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(err)
        .and_then(|client| {
            client
                .get(LATEST_RELEASE_API)
                .header("Accept", "application/vnd.github+json")
                .header("User-Agent", "EverQuestLootTracker/3")
                .send()
                .map_err(err)?
                .error_for_status()
                .map_err(err)?
                .json::<Value>()
                .map_err(err)
        });

    let _writer_guard = database.writer_guard();
    let mut db_connection = database.connect().map_err(|error| error.to_string())?;
    let connection = db_connection.transaction().map_err(sql)?;
    let result = match response {
        Ok(release) => {
            let tag = release
                .get("tag_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let latest = tag.trim_start_matches(['v', 'V']);
            let available = version_is_newer(latest, env!("CARGO_PKG_VERSION"))?;
            let release_url = release
                .get("html_url")
                .and_then(Value::as_str)
                .filter(|value| value.starts_with(RELEASES_PREFIX))
                .unwrap_or(RELEASES_URL);
            let release_name = release.get("name").and_then(Value::as_str).unwrap_or(tag);
            let (download_url, download_name, download_digest) =
                preferred_release_asset(&release, std::env::consts::OS).unwrap_or_default();
            for (key, value) in [
                ("update_latest_version", latest.to_owned()),
                ("update_release_url", release_url.to_owned()),
                ("update_release_name", release_name.to_owned()),
                ("update_download_url", download_url.clone()),
                ("update_download_name", download_name.clone()),
                ("update_download_digest", download_digest),
                ("update_checked_at", checked_at),
                ("update_available", available.to_string()),
            ] {
                connection
                    .execute(
                        "INSERT INTO app_settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                        params![key, value],
                    )
                    .map_err(sql)?;
            }
            connection
                .execute(
                    "DELETE FROM app_settings WHERE key='update_check_error'",
                    [],
                )
                .map_err(sql)?;
            Ok(json!({
                "available": available,
                "currentVersion": env!("CARGO_PKG_VERSION"),
                "latestVersion": latest,
                "releaseUrl": release_url,
                "downloadUrl": download_url,
                "downloadName": download_name
            }))
        }
        Err(message) => {
            for (key, value) in [
                ("update_checked_at", checked_at),
                ("update_check_error", message.clone()),
            ] {
                connection
                    .execute(
                        "INSERT INTO app_settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                        params![key, value],
                    )
                    .map_err(sql)?;
            }
            connection
                .execute(
                    "INSERT INTO application_logs(level,area,message) VALUES('WARN','updates',?)",
                    [&message],
                )
                .map_err(sql)?;
            Ok(json!({"available": false, "error": message}))
        }
    };
    connection.commit().map_err(sql)?;
    result
}

fn update_check_is_recent(database: &Database) -> bool {
    let Ok(connection) = database.connect() else {
        return false;
    };
    let checked: Option<String> = connection
        .query_row(
            "SELECT value FROM app_settings WHERE key='update_checked_at'",
            [],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    checked
        .and_then(|value| DateTime::parse_from_rfc3339(&value).ok())
        .is_some_and(|value| {
            Utc::now()
                .signed_duration_since(value.with_timezone(&Utc))
                .num_hours()
                < 12
        })
}

fn version_is_newer(candidate: &str, current: &str) -> Result<bool, String> {
    let candidate = Version::parse(candidate)
        .map_err(|error| format!("GitHub returned an invalid release version: {error}"))?;
    let current = Version::parse(current)
        .map_err(|error| format!("The installed application version is invalid: {error}"))?;
    Ok(candidate > current)
}
pub fn refresh_market(database: &Database) -> Result<Value, String> {
    let payload: Value = Client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(err)?
        .get("https://www.pigparse.org/api/item/getall/Green")
        .header("User-Agent", "EverQuestLootTracker/3")
        .send()
        .map_err(err)?
        .error_for_status()
        .map_err(err)?
        .json()
        .map_err(err)?;
    let rows = payload
        .as_array()
        .ok_or("PigParse returned an unexpected response")?;
    if rows.is_empty() {
        return Err("PigParse returned no market values".into());
    }
    let now = Local::now().to_rfc3339();
    let _writer_guard = database.writer_guard();
    let mut c = database.connect().map_err(|e| e.to_string())?;
    let tx = c.transaction().map_err(sql)?;
    tx.execute(
        "DELETE FROM item_market_values WHERE server='Green' COLLATE NOCASE AND is_manual=0",
        [],
    )
    .map_err(sql)?;
    let mut count = 0;
    for row in rows {
        let name = row.get("n").and_then(Value::as_str).unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        tx.execute("INSERT OR IGNORE INTO item_market_values(server,source_item_id,transaction_type,item_name,last_seen,current_count,current_average_pp,count_30d,average_30d_pp,count_60d,average_60d_pp,count_90d,average_90d_pp,count_6m,average_6m_pp,count_all,average_all_pp,fetched_at,is_manual) VALUES('Green',?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,0)",params![num(row,"i"),num(row,"t"),name,text(row,"l"),num(row,"tc"),num(row,"ta"),num(row,"t30"),num(row,"a30"),num(row,"t60"),num(row,"a60"),num(row,"t90"),num(row,"a90"),num(row,"t6m"),num(row,"a6m"),num(row,"ty"),num(row,"ay"),now]).map_err(sql)?;
        if num(row, "i") > 0 {
            tx.execute("INSERT OR IGNORE INTO master_items(item_id,item_name,source,updated_at) VALUES(?,?,'market',?)",params![num(row,"i"),name,now]).map_err(sql)?;
        }
        count += 1;
    }
    tx.commit().map_err(sql)?;
    Database::refresh_item_values(&c).map_err(|error| error.to_string())?;
    Ok(json!({"count":count}))
}

pub fn upload_exports(database: &Database) -> Result<Value, String> {
    let c = database.connect().map_err(|e| e.to_string())?;
    let directory: String = c
        .query_row(
            "SELECT value FROM app_settings WHERE key='logs_directory'",
            [],
            |r| r.get(0),
        )
        .map_err(|_| "Choose the EverQuest Logs folder first".to_string())?;
    let directory = output_directory(Path::new(&directory));
    let mut files = Vec::new();
    for entry in fs::read_dir(&directory)
        .map_err(err)?
        .filter_map(Result::ok)
    {
        let path = entry.path();
        let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
        let lower = name.to_ascii_lowercase();
        if lower.ends_with("-inventory.txt") || lower.ends_with("-spellbook.txt") {
            let bytes = fs::read(&path).map_err(err)?;
            if bytes.len() > 128 * 1024 {
                continue;
            }
            files.push(json!({"name":name,"text":String::from_utf8_lossy(&bytes)}));
        }
    }
    if files.is_empty() {
        return Err("No inventory or spellbook exports found".into());
    }
    upload_files(database, files)
}

pub fn upload_file_payloads(database: &Database, payload: &Value) -> Result<Value, String> {
    let input = payload
        .get("files")
        .and_then(Value::as_array)
        .ok_or("files are required")?;
    if input.is_empty() {
        return Err("Import at least one file before pushing to Planner".into());
    }
    let mut files = Vec::new();
    let mut total = 0usize;
    for file in input {
        let name = file
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let text = file
            .get("text")
            .and_then(Value::as_str)
            .ok_or("file text is required")?;
        let lower = name.to_ascii_lowercase();
        if !(lower.ends_with("-inventory.txt") || lower.ends_with("-spellbook.txt")) {
            return Err(format!("Unsupported export filename: {name}"));
        }
        if text.len() > 128 * 1024 {
            return Err(format!("{name} exceeds the 128 KB Planner limit"));
        }
        total += text.len();
        if total > 256 * 1024 {
            return Err("The selected files exceed the 256 KB Planner limit".into());
        }
        files.push(json!({"name":name,"text":text}));
    }
    upload_files(database, files)
}

fn upload_files(database: &Database, files: Vec<Value>) -> Result<Value, String> {
    let c = database.connect().map_err(|e| e.to_string())?;
    let claim: Option<String> = c
        .query_row(
            "SELECT value FROM app_settings WHERE key='planner_import_claim'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;
    let token = claim
        .as_deref()
        .and_then(|v| serde_json::from_str::<Value>(v).ok())
        .and_then(|v| v.get("token").and_then(Value::as_str).map(str::to_owned));
    drop(c);
    let client = Client::builder()
        .timeout(Duration::from_secs(45))
        .build()
        .map_err(err)?;
    let request = |token: Option<&str>| {
        let url = token
            .map(|t| format!("https://p99planner.com/api/import/{t}"))
            .unwrap_or_else(|| "https://p99planner.com/api/import".into());
        let builder = if token.is_some() {
            client.put(url)
        } else {
            client.post(url)
        };
        builder
            .header("User-Agent", "EverQuestLootTracker/3")
            .json(&json!({"files":files}))
            .send()
    };
    let mut response = request(token.as_deref()).map_err(err)?;
    if response.status().as_u16() == 410 {
        response = request(None).map_err(err)?;
    }
    let response = response.error_for_status().map_err(err)?;
    let value: Value = response.json().map_err(err)?;
    let url = text(&value, "url");
    let stored = json!({"token":text(&value,"token"),"url":url,"expires":text(&value,"expires")})
        .to_string();
    let _writer_guard = database.writer_guard();
    let mut db_connection = database.connect().map_err(|e| e.to_string())?;
    let c = db_connection.transaction().map_err(sql)?;
    c.execute("INSERT INTO app_settings(key,value) VALUES('planner_import_claim',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[stored]).map_err(sql)?;
    c.execute("INSERT INTO app_settings(key,value) VALUES('planner_import_url',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[&url]).map_err(sql)?;
    for file in &files {
        c.execute(
            "INSERT INTO import_uploads(file_name,status,review_url) VALUES(?,'uploaded',?)",
            params![text(file, "name"), url],
        )
        .map_err(sql)?;
    }
    c.commit().map_err(sql)?;
    Ok(json!({"url":url,"files":files.len()}))
}

pub fn output_directory(logs_directory: &Path) -> PathBuf {
    if logs_directory
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("logs"))
    {
        logs_directory
            .parent()
            .unwrap_or(logs_directory)
            .to_path_buf()
    } else {
        logs_directory.to_path_buf()
    }
}

pub fn export_wts(database: &Database, group_id: i64) -> Result<Value, String> {
    let c = database.connect().map_err(|e| e.to_string())?;
    let character: String = c
        .query_row(
            "SELECT character_name FROM wts_groups WHERE id=?",
            [group_id],
            |r| r.get(0),
        )
        .map_err(sql)?;
    let directory: String = c
        .query_row(
            "SELECT value FROM app_settings WHERE key='logs_directory'",
            [],
            |r| r.get(0),
        )
        .map_err(|_| "Choose the Logs folder first".to_string())?;
    let ini = find_ini(Path::new(&directory), &character)?;
    let groups = {
        let mut st=c.prepare("SELECT id,name FROM wts_groups WHERE character_name=? COLLATE NOCASE ORDER BY created_at,id").map_err(sql)?;
        let values = st
            .query_map([&character], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(sql)?
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        values
    };
    if groups.len() > 12 {
        return Err("Page 10 supports at most 12 WTS groups per character".into());
    }
    for (index, (id, name)) in groups.iter().enumerate() {
        let items = {
            let mut st=c.prepare("SELECT w.item_name,COALESCE((SELECT m.item_id FROM master_items m WHERE m.item_name=w.item_name COLLATE NOCASE LIMIT 1),w.item_id) FROM wts_group_items w WHERE w.wts_group_id=? ORDER BY w.sort_order").map_err(sql)?;
            let values = st
                .query_map([id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))
                })
                .map_err(sql)?
                .filter_map(Result::ok)
                .collect::<Vec<_>>();
            values
        };
        write_social(&ini, index + 1, name, &items)?;
    }
    let button = groups
        .iter()
        .position(|(id, _)| *id == group_id)
        .unwrap_or(0)
        + 1;
    Ok(
        json!({"iniPath":ini.display().to_string(),"buttonNumber":button,"buttonsWritten":groups.len()}),
    )
}

fn online_backup(source: &Connection, destination_path: &Path) -> Result<(), String> {
    let mut destination = Connection::open(destination_path).map_err(sql)?;
    let backup = Backup::new(source, &mut destination).map_err(sql)?;
    backup
        .run_to_completion(256, Duration::from_millis(5), None)
        .map_err(sql)
}

fn validate_database(connection: &Connection) -> Result<(), String> {
    let result: String = connection
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(sql)?;
    if result.eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        Err(format!("SQLite integrity check failed: {result}"))
    }
}

pub fn backup(database: &Database) -> Result<Value, String> {
    backup_with_progress(database, |_, _| {})
}

pub fn backup_with_progress(
    database: &Database,
    mut progress: impl FnMut(u64, u64),
) -> Result<Value, String> {
    let source_path = database_path(database)?;
    let backup_path = source_path.with_file_name(format!(
        "loot-tracker-backup-{}.db",
        Local::now().format("%Y%m%d-%H%M%S")
    ));
    let source = database.connect().map_err(|error| error.to_string())?;
    let mut destination = Connection::open(&backup_path).map_err(sql)?;
    let backup = Backup::new(&source, &mut destination).map_err(sql)?;
    loop {
        let state = backup.step(256).map_err(sql)?;
        let pages = backup.progress();
        progress(
            (pages.pagecount - pages.remaining).max(0) as u64,
            pages.pagecount.max(0) as u64,
        );
        match state {
            StepResult::Done => break,
            StepResult::More | StepResult::Busy | StepResult::Locked => {
                thread::sleep(Duration::from_millis(5))
            }
            _ => thread::sleep(Duration::from_millis(5)),
        }
    }
    drop(backup);
    drop(destination);
    let completed = Connection::open(&backup_path).map_err(sql)?;
    validate_database(&completed)?;
    drop(completed);
    prune_older_database_backups(&backup_path)?;
    Ok(json!({"path":backup_path.display().to_string()}))
}

fn prune_older_database_backups(current: &Path) -> Result<(), String> {
    let directory = current
        .parent()
        .ok_or("The database backup folder could not be determined")?;
    for entry in fs::read_dir(directory).map_err(err)? {
        let entry = entry.map_err(err)?;
        let path = entry.path();
        if path == current || !path.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("loot-tracker-backup-") && name.ends_with(".db") {
            fs::remove_file(&path).map_err(err)?;
        }
    }
    Ok(())
}

pub fn restore(database: &Database, backup_path: &str) -> Result<Value, String> {
    let backup_path = PathBuf::from(backup_path);
    if !backup_path.is_file() {
        return Err("The selected backup file does not exist".into());
    }
    let target_path = database_path(database)?;
    if fs::canonicalize(&backup_path).map_err(err)?
        == fs::canonicalize(&target_path).map_err(err)?
    {
        return Err("Choose a backup file, not the active database".into());
    }

    let backup_source =
        Connection::open_with_flags(&backup_path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(sql)?;
    let backup_mode =
        Database::read_source_mode(&backup_source).map_err(|error| error.to_string())?;
    if backup_mode != database.source_mode() || backup_mode == LogSourceMode::Canonical {
        // Open handles and in-memory cursors belong to the current database.
        // Do not replace them with a different identity model or roll back a
        // canonical generation while its writer is running. A coordinated
        // offline restore/restart is a separate cutover gate.
        return Err("This backup requires an offline log-source-compatible restore. The active database was not changed.".into());
    }
    validate_database(&backup_source)?;

    let recovery_path = target_path.with_file_name(format!(
        "loot-tracker-pre-restore-{}.db",
        Local::now().format("%Y%m%d-%H%M%S")
    ));
    let current = database.connect().map_err(|error| error.to_string())?;
    online_backup(&current, &recovery_path)?;
    drop(current);

    let mut target = database.connect().map_err(|error| error.to_string())?;
    let restore = Backup::new(&backup_source, &mut target).map_err(sql)?;
    restore
        .run_to_completion(256, Duration::from_millis(5), None)
        .map_err(sql)?;
    drop(restore);
    validate_database(&target)?;
    drop(target);
    database.migrate().map_err(|error| error.to_string())?;
    Ok(json!({
        "path":target_path.display().to_string(),
        "restoredFrom":backup_path.display().to_string(),
        "recoveryBackup":recovery_path.display().to_string()
    }))
}
fn database_path(database: &Database) -> Result<PathBuf, String> {
    let c = database.connect().map_err(|e| e.to_string())?;
    let path: String = c
        .query_row("PRAGMA database_list", [], |r| r.get(2))
        .map_err(sql)?;
    Ok(PathBuf::from(path))
}

pub fn start_web(db: Database) {
    thread::spawn(move || {
        let Some((server, base_url)) = (8765..=8795).find_map(|port| {
            Server::http(("127.0.0.1", port))
                .ok()
                .map(|server| (server, format!("http://127.0.0.1:{port}/")))
        }) else {
            return;
        };
        {
            {
                let _writer_guard = db.writer_guard();
                if let Ok(c) = db.connect() {
                    let _ = c.execute(
                        "INSERT INTO app_settings(key,value) VALUES('web_url',?1)
                     ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                        [&base_url],
                    );
                }
            }
            for request in server.incoming_requests() {
                match web_route(request.url()) {
                    WebRoute::ModelAsset => {
                        let asset_database = db.clone();
                        thread::spawn(move || respond_model_asset(&asset_database, request));
                        continue;
                    }
                    WebRoute::SpawnTimers => {
                        respond_spawn_timers(&db, request);
                        continue;
                    }
                    WebRoute::BotActivities => {
                        respond_bot_activity(&db, request);
                        continue;
                    }
                    WebRoute::Dashboard => {}
                }
                let body = data::snapshot(&db)
                    .map(render_dashboard)
                    .unwrap_or_else(|e| format!("<h1>Loot Tracker</h1><pre>{}</pre>", escape(&e)));
                let mut response = Response::from_string(body);
                if let Ok(header) = Header::from_bytes("Content-Type", "text/html; charset=utf-8") {
                    response = response.with_header(header)
                }
                let _ = request.respond(response);
            }
        }
    });
}

#[derive(Debug, PartialEq, Eq)]
enum WebRoute {
    Dashboard,
    BotActivities,
    ModelAsset,
    SpawnTimers,
}

fn web_route(url: &str) -> WebRoute {
    match url.split('?').next().unwrap_or("/") {
        path if path.starts_with("/model-assets/") => WebRoute::ModelAsset,
        "/api/v1/bot-activities" => WebRoute::BotActivities,
        "/api/v1/spawn-timers" => WebRoute::SpawnTimers,
        _ => WebRoute::Dashboard,
    }
}

fn respond_bot_activity(database: &Database, mut request: tiny_http::Request) {
    if request.method() != &Method::Post {
        let _ = request.respond(Response::empty(405));
        return;
    }
    let mut bytes = Vec::new();
    let read_result = request
        .as_reader()
        .take(16 * 1024 + 1)
        .read_to_end(&mut bytes);
    let result = read_result
        .map_err(|error| error.to_string())
        .and_then(|_| {
            if bytes.len() > 16 * 1024 {
                return Err("The request is too large.".into());
            }
            serde_json::from_slice::<spawn_timers::BotTimerActivity>(&bytes)
                .map_err(|error| error.to_string())
        })
        .and_then(|activity| {
            let raw_json = serde_json::to_string(&activity).map_err(|error| error.to_string())?;
            spawn_timers::record_bot_activity(database, &activity, &raw_json)
        });
    let (status, body) = match result {
        Ok(value) => (200, serde_json::to_string(&value).unwrap_or_default()),
        Err(error) => (
            400,
            serde_json::to_string(&json!({ "error": error })).unwrap_or_default(),
        ),
    };
    let mut response = Response::from_string(body).with_status_code(status);
    if let Ok(header) = Header::from_bytes("Content-Type", "application/json; charset=utf-8") {
        response = response.with_header(header);
    }
    let _ = request.respond(response);
}

fn respond_spawn_timers(database: &Database, request: tiny_http::Request) {
    if request.method() != &Method::Get && request.method() != &Method::Head {
        let _ = request.respond(Response::empty(405));
        return;
    }

    let (status, body) = match spawn_timers::snapshot(database) {
        Ok(snapshot) => (
            200,
            serde_json::to_string(&snapshot).unwrap_or_else(|error| {
                serde_json::to_string(&json!({ "error": error.to_string() })).unwrap_or_default()
            }),
        ),
        Err(error) => (
            500,
            serde_json::to_string(&json!({ "error": error })).unwrap_or_default(),
        ),
    };
    let bytes = if request.method() == &Method::Head {
        Vec::new()
    } else {
        body.into_bytes()
    };
    let mut response = Response::from_data(bytes).with_status_code(status);
    if let Ok(header) = Header::from_bytes("Content-Type", "application/json; charset=utf-8") {
        response = response.with_header(header);
    }
    if let Ok(header) = Header::from_bytes("Cache-Control", "no-store") {
        response = response.with_header(header);
    }
    let _ = request.respond(response);
}

fn respond_model_asset(database: &Database, request: tiny_http::Request) {
    let include_body = request.method() != &Method::Head;
    let Some(asset) = model_pack::read_asset(database, request.url(), include_body) else {
        return;
    };
    let mut response = match asset {
        Ok((bytes, content_type)) => {
            let body = asset_response_body(request.method(), bytes);
            let mut response = Response::from_data(body);
            if let Ok(header) = Header::from_bytes("Content-Type", content_type.as_bytes()) {
                response = response.with_header(header);
            }
            if let Ok(header) =
                Header::from_bytes("Cache-Control", "public, max-age=31536000, immutable")
            {
                response = response.with_header(header);
            }
            response
        }
        Err(error) => Response::from_string(error).with_status_code(404),
    };
    if let Ok(header) = Header::from_bytes("Access-Control-Allow-Origin", "*") {
        response = response.with_header(header);
    }
    let _ = request.respond(response);
}

fn asset_response_body(method: &Method, bytes: Vec<u8>) -> Vec<u8> {
    if method == &Method::Head {
        Vec::new()
    } else {
        bytes
    }
}
fn render_dashboard(v: Value) -> String {
    let rows = |key: &str, cols: &[(&str, &str)]| {
        v.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|r| {
                format!(
                    "<tr>{}</tr>",
                    cols.iter()
                        .map(|(k, _)| format!(
                            "<td>{}</td>",
                            escape(&r.get(*k).map(display).unwrap_or_default())
                        ))
                        .collect::<String>()
                )
            })
            .collect::<String>()
    };
    let table = |title: &str, key: &str, cols: &[(&str, &str)]| {
        format!("<section><h2>{title}</h2><input placeholder='Filter…' oninput=\"let q=this.value.toLowerCase();this.nextElementSibling.querySelectorAll('tbody tr').forEach(r=>r.hidden=!r.innerText.toLowerCase().includes(q))\"><table><thead><tr>{}</tr></thead><tbody>{}</tbody></table></section>",cols.iter().map(|(_,l)|format!("<th>{l}</th>")).collect::<String>(),rows(key,cols))
    };
    format!("<!doctype html><html><head><meta charset=utf-8><title>EverQuest Loot Tracker</title><style>body{{font:14px system-ui;background:#0b1017;color:#e7edf4;margin:0;padding:30px}}h1{{margin-top:0}}nav a{{color:#62b6ff;margin-right:16px}}section{{background:#111923;border:1px solid #263443;border-radius:14px;padding:18px;margin:18px 0}}input{{background:#0b1017;color:white;border:1px solid #263443;border-radius:8px;padding:9px;width:320px}}table{{width:100%;border-collapse:collapse;margin-top:10px}}th,td{{text-align:left;border-top:1px solid #263443;padding:9px}}</style></head><body><h1>EverQuest Loot Tracker</h1><p>Read-only local dashboard · refresh for current data</p>{}{}{}<section><h2>Compound workspace</h2><pre>{}</pre></section></body></html>",table("Recent loot","loot",&[("itemName","Item"),("mobName","Dropped by"),("looterName","Looted by"),("valuePp","Value"),("happenedAt","When")]),table("Phase 1 - Looted and held","splits",&[("itemName","Item"),("looterName","Held by"),("payoutValuePp","Est. value"),("attendees","Split between")]),table("Phase 2 / 3 - Sale and payout history","history",&[("itemName","Item"),("disposition","Result"),("payoutStatus","Payout status"),("valuePp","Sale value"),("completedAt","Sold / consumed"),("paidAt","Paid"),("note","Note")]),escape(&serde_json::to_string_pretty(v.get("compound").unwrap_or(&Value::Null)).unwrap_or_default()))
}

fn find_ini(logs: &Path, character: &str) -> Result<PathBuf, String> {
    let filename = format!("{character}_P1999Green.ini");
    for dir in [logs.parent().unwrap_or(logs), logs] {
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.filter_map(Result::ok) {
                if e.file_name()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&filename)
                {
                    return Ok(e.path());
                }
            }
        }
    }
    Err(format!("Could not find {filename} beside the Logs folder"))
}
fn write_social(
    path: &Path,
    button: usize,
    name: &str,
    items: &[(String, Option<i64>)],
) -> Result<(), String> {
    let original = fs::read(path).map_err(err)?;
    let newline = if original.windows(2).any(|v| v == b"\r\n") {
        b"\r\n".as_slice()
    } else {
        b"\n".as_slice()
    };
    let mut lines = original
        .split_inclusive(|b| *b == b'\n')
        .map(|v| v.to_vec())
        .collect::<Vec<_>>();
    let mut start = None;
    let mut end = lines.len();
    for (i, line) in lines.iter().enumerate() {
        let text = String::from_utf8_lossy(line).trim().to_ascii_lowercase();
        if text == "[socials]" {
            start = Some(i)
        } else if start.is_some() && text.starts_with('[') {
            end = i;
            break;
        }
    }
    if start.is_none() {
        if !original.ends_with(b"\n") {
            lines.push(newline.to_vec())
        }
        lines.push([b"[Socials]".as_slice(), newline].concat());
        start = Some(lines.len() - 1);
        end = lines.len();
    }
    let prefix = format!("Page10Button{button}");
    let auction = auction_bytes(items);
    let entries = [
        (format!("{prefix}Name"), format!("WTS{button}").into_bytes()),
        (format!("{prefix}Color"), b"0".to_vec()),
        (format!("{prefix}Line1"), auction),
    ];
    for (key, value) in entries {
        let mut found = false;
        for line in lines.iter_mut().take(end).skip(start.unwrap() + 1) {
            let raw = String::from_utf8_lossy(line);
            if raw
                .to_ascii_lowercase()
                .starts_with(&format!("{}=", key.to_ascii_lowercase()))
            {
                *line = [key.as_bytes(), b"=", &value, newline].concat();
                found = true;
                break;
            }
        }
        if !found {
            lines.insert(end, [key.as_bytes(), b"=", &value, newline].concat());
            end += 1;
        }
    }
    fs::write(path, lines.concat()).map_err(err)?;
    let _ = name;
    Ok(())
}
fn auction_bytes(items: &[(String, Option<i64>)]) -> Vec<u8> {
    let mut out = b"/auction WTS ".to_vec();
    for (index, (name, id)) in items.iter().enumerate() {
        if index > 0 {
            out.extend_from_slice(b" / ")
        }
        let (encoded, _, _) = WINDOWS_1252.encode(name);
        if let Some(id) = id.filter(|v| *v > 0) {
            let mut metadata = format!("00{:X}", id).into_bytes();
            metadata.resize(45, b'0');
            metadata.truncate(45);
            out.push(0x12);
            out.extend(metadata);
            out.extend_from_slice(b"      ");
            out.extend_from_slice(&encoded);
            out.extend_from_slice(b" \x12");
        } else {
            out.extend_from_slice(&encoded)
        }
    }
    out
}
fn num(v: &Value, k: &str) -> i64 {
    v.get(k)
        .and_then(|x| x.as_i64().or_else(|| x.as_str()?.parse().ok()))
        .unwrap_or(0)
}
fn text(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_owned()
}
fn display(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(display).collect::<Vec<_>>().join(", "),
        _ => v.to_string(),
    }
}
fn escape(v: &str) -> String {
    v.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}
fn sql(e: rusqlite::Error) -> String {
    e.to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        asset_response_body, auction_bytes, backup, output_directory, preferred_release_asset,
        prune_older_database_backups, restore, version_is_newer, web_route, write_social, WebRoute,
    };
    use crate::infrastructure::database::Database;
    use serde_json::json;
    use std::path::Path;
    use tiny_http::Method;

    #[test]
    fn model_asset_head_probe_has_no_response_body() {
        assert!(asset_response_body(&Method::Head, vec![1, 2, 3]).is_empty());
        assert_eq!(
            asset_response_body(&Method::Get, vec![1, 2, 3]),
            vec![1, 2, 3]
        );
    }

    #[test]
    fn local_web_routes_expose_versioned_timer_json_without_changing_dashboard_routes() {
        assert_eq!(web_route("/api/v1/spawn-timers"), WebRoute::SpawnTimers);
        assert_eq!(web_route("/api/v1/bot-activities"), WebRoute::BotActivities);
        assert_eq!(
            web_route("/api/v1/spawn-timers?cache=off"),
            WebRoute::SpawnTimers
        );
        assert_eq!(web_route("/model-assets/hum.glb"), WebRoute::ModelAsset);
        assert_eq!(web_route("/"), WebRoute::Dashboard);
    }

    #[test]
    fn online_backup_and_restore_preserve_a_recovery_copy() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('backup_test','before')",
                [],
            )
            .unwrap();
        drop(connection);

        let backup_result = backup(&database).unwrap();
        let backup_path = backup_result["path"].as_str().unwrap();
        let connection = database.connect().unwrap();
        connection
            .execute(
                "UPDATE app_settings SET value='after' WHERE key='backup_test'",
                [],
            )
            .unwrap();
        drop(connection);

        let restore_result = restore(&database, backup_path).unwrap();
        let recovery_path = restore_result["recoveryBackup"].as_str().unwrap();
        assert!(Path::new(recovery_path).is_file());
        let connection = database.connect().unwrap();
        let restored: String = connection
            .query_row(
                "SELECT value FROM app_settings WHERE key='backup_test'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(restored, "before");
    }

    #[test]
    fn online_restore_refuses_a_canonical_backup_before_modifying_the_active_database() {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        database
            .connect()
            .unwrap()
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('backup_test','current')",
                [],
            )
            .unwrap();
        let source_path = directory.path().join("canonical-copy.db");
        let source = Database::open(&source_path).unwrap();
        source.migrate().unwrap();
        source
            .connect()
            .unwrap()
            .execute(
                "UPDATE log_source_identity_mode SET mode='canonical' WHERE singleton=1",
                [],
            )
            .unwrap();
        drop(source);
        let error = restore(&database, source_path.to_str().unwrap()).unwrap_err();
        assert!(error.contains("offline log-source-compatible restore"));
        let unchanged: String = database
            .connect()
            .unwrap()
            .query_row(
                "SELECT value FROM app_settings WHERE key='backup_test'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unchanged, "current");
        assert!(!std::fs::read_dir(directory.path())
            .unwrap()
            .flatten()
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("loot-tracker-pre-restore-")));
    }

    #[test]
    fn automatic_database_backups_keep_only_the_current_validated_copy() {
        let directory = tempfile::tempdir().unwrap();
        let old_one = directory
            .path()
            .join("loot-tracker-backup-20260101-010101.db");
        let old_two = directory
            .path()
            .join("loot-tracker-backup-20260202-020202.db");
        let current = directory
            .path()
            .join("loot-tracker-backup-20260303-030303.db");
        let recovery = directory
            .path()
            .join("loot-tracker-pre-restore-20260404-040404.db");
        for path in [&old_one, &old_two, &current, &recovery] {
            std::fs::write(path, b"test").unwrap();
        }

        prune_older_database_backups(&current).unwrap();

        assert!(!old_one.exists());
        assert!(!old_two.exists());
        assert!(current.exists());
        assert!(recovery.exists());
    }
    #[test]
    fn release_assets_choose_the_native_install_package() {
        let release = json!({"assets":[
            {"name":"EverQuest.Loot.Tracker_3.21.0_amd64.AppImage","browser_download_url":"https://github.com/valryte-dev/everquest-loot-tracker-v3/releases/download/v3.21.0/app.AppImage","digest":"sha256:linux"},
            {"name":"EverQuest.Loot.Tracker_3.21.0_x64_en-US.msi","browser_download_url":"https://github.com/valryte-dev/everquest-loot-tracker-v3/releases/download/v3.21.0/app.msi","digest":"sha256:msi"},
            {"name":"EverQuest.Loot.Tracker_3.21.0_x64-setup.exe","browser_download_url":"https://github.com/valryte-dev/everquest-loot-tracker-v3/releases/download/v3.21.0/app.exe","digest":"sha256:exe"},
            {"name":"EverQuest.Loot.Tracker_3.21.0_universal.dmg","browser_download_url":"https://github.com/valryte-dev/everquest-loot-tracker-v3/releases/download/v3.21.0/app.dmg","digest":"sha256:mac"}
        ]});
        let windows = preferred_release_asset(&release, "windows").unwrap();
        assert!(windows.1.ends_with("x64-setup.exe"));
        assert_eq!(windows.2, "sha256:exe");
        assert!(preferred_release_asset(&release, "macos")
            .unwrap()
            .1
            .ends_with(".dmg"));
        assert!(preferred_release_asset(&release, "linux")
            .unwrap()
            .1
            .ends_with(".AppImage"));
    }

    #[test]
    fn release_assets_reject_untrusted_download_hosts() {
        let release = json!({"assets":[{"name":"EverQuest.Loot.Tracker_3.21.0_x64-setup.exe","browser_download_url":"https://example.com/setup.exe"}]});
        assert!(preferred_release_asset(&release, "windows").is_none());
    }

    #[test]
    fn release_versions_are_compared_semantically() {
        assert!(version_is_newer("3.8.0", "3.7.0").unwrap());
        assert!(version_is_newer("4.0.0-beta.1", "3.7.0").unwrap());
        assert!(!version_is_newer("3.7.0", "3.7.0").unwrap());
        assert!(!version_is_newer("3.6.9", "3.7.0").unwrap());
    }

    #[test]
    fn exports_are_watched_beside_the_logs_folder() {
        let everquest = Path::new("EverQuest");
        assert_eq!(output_directory(&everquest.join("Logs")), everquest);

        let exports = Path::new("Exports");
        assert_eq!(output_directory(exports), exports);
    }

    #[test]
    fn auction_uses_clickable_titanium_item_link_without_angle_brackets() {
        let value = auction_bytes(&[("Tears of Prexus".into(), Some(13047))]);
        assert_eq!(
            value,
            b"/auction WTS \x120032F7000000000000000000000000000000000000000      Tears of Prexus \x12"
        );
        assert!(!value.contains(&b'<') && !value.contains(&b'>'));
    }

    #[test]
    fn social_writer_only_changes_allowed_page_ten_keys() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("Khards_P1999Green.ini");
        let original = b"[Friends]\r\nBinary=\xff\r\n[Socials]\r\nPage2Button1Name=Map\r\nPage10Button1Name=Old\r\nPage10Button1Color=17\r\nPage10Button1Line1=/say old\r\n[Next]\r\nValue=1\r\n";
        std::fs::write(&path, original).unwrap();
        write_social(
            &path,
            1,
            "Tunnel sale",
            &[("Tears of Prexus".into(), Some(13047))],
        )
        .unwrap();
        let actual = std::fs::read(path).unwrap();
        let mut expected = original.to_vec();
        replace(
            &mut expected,
            b"Page10Button1Name=Old",
            b"Page10Button1Name=WTS1",
        );
        replace(
            &mut expected,
            b"Page10Button1Color=17",
            b"Page10Button1Color=0",
        );
        replace(&mut expected,b"Page10Button1Line1=/say old",b"Page10Button1Line1=/auction WTS \x120032F7000000000000000000000000000000000000000      Tears of Prexus \x12");
        assert_eq!(actual, expected);
    }

    fn replace(value: &mut Vec<u8>, old: &[u8], new: &[u8]) {
        let start = value
            .windows(old.len())
            .position(|window| window == old)
            .unwrap();
        value.splice(start..start + old.len(), new.iter().copied());
    }
}
