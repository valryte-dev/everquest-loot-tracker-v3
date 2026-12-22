use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{DateTime, Local};
use keyring::{Entry, Error as KeyringError};
use rand::RngCore;
use reqwest::blocking::Client;
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    thread,
    time::{Duration, Instant},
};

use super::{quakes, spawn_timers};
use crate::{domain::log_events::QuakePhase, infrastructure::database::Database};

const SERVICE: &str = "EverQuestLootTracker";
const WEBHOOK_ACCOUNT: &str = "timer-sync-discord-webhook";
const MESSAGE_MARKER: &str = "ELT_TIMER_V1";
const MAX_PENDING_PER_CYCLE: usize = 12;
const DISCORD_CLIENT_ID: &str = "1385000214699704481";
const DISCORD_REDIRECT_URI: &str = "http://127.0.0.1:19119/callback";
const DISCORD_OAUTH_ADDRESS: &str = "127.0.0.1:19119";
const DISCORD_AUTHORIZE_URL: &str = "https://discord.com/oauth2/authorize";
const DISCORD_TOKEN_URL: &str = "https://discord.com/api/v10/oauth2/token";
const DISCORD_USER_URL: &str = "https://discord.com/api/v10/users/@me";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimerSyncStatus {
    configured: bool,
    enabled: bool,
    discord_handle: Option<String>,
    discord_user_id: Option<String>,
    discord_avatar_url: Option<String>,
    discord_paired: bool,
    oauth_pending: bool,
    oauth_error: Option<String>,
    pending: i64,
    delivered: i64,
    last_delivered_at: Option<String>,
    last_error: Option<String>,
}

pub fn start(database: Database) {
    thread::spawn(move || loop {
        if let Err(error) = run_cycle(&database) {
            tracing::warn!(%error, "timer sync cycle failed");
        }
        thread::sleep(Duration::from_secs(10));
    });
}

pub fn status(database: &Database) -> Result<TimerSyncStatus, String> {
    let connection = database.connect().map_err(|error| error.to_string())?;
    let enabled = setting_bool(&connection, "timer_sync_enabled");
    let discord_handle = setting_string(&connection, "timer_sync_discord_handle");
    let discord_user_id = setting_string(&connection, "timer_sync_discord_user_id");
    let discord_avatar_url = setting_string(&connection, "timer_sync_discord_avatar_url");
    let oauth_pending = setting_bool(&connection, "timer_sync_oauth_pending");
    let oauth_error = setting_string(&connection, "timer_sync_oauth_error");
    let configured = read_webhook()
        .map(|value| !value.is_empty())
        .unwrap_or(false);
    let pending = connection
        .query_row(
            "SELECT COUNT(*) FROM timer_sync_outbox WHERE sent_at IS NULL",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let delivered = connection
        .query_row(
            "SELECT COUNT(*) FROM timer_sync_outbox WHERE sent_at IS NOT NULL AND last_error IS NULL",
            [],
            |row| row.get(0),
        )
        .map_err(|error| error.to_string())?;
    let last_delivered_at = connection
        .query_row(
            "SELECT MAX(sent_at) FROM timer_sync_outbox WHERE last_error IS NULL",
            [],
            |row| row.get::<_, Option<String>>(0),
        )
        .map_err(|error| error.to_string())?;
    let last_error = connection
        .query_row(
            "SELECT last_error FROM timer_sync_outbox WHERE last_error IS NOT NULL ORDER BY created_at DESC LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok();
    Ok(TimerSyncStatus {
        configured,
        enabled,
        discord_handle,
        discord_paired: discord_user_id.is_some(),
        discord_user_id,
        discord_avatar_url,
        oauth_pending,
        oauth_error,
        pending,
        delivered,
        last_delivered_at,
        last_error,
    })
}

pub fn configure(
    database: &Database,
    webhook_url: &str,
    enabled: bool,
) -> Result<TimerSyncStatus, String> {
    let webhook = webhook_url.trim();
    validate_webhook(webhook)?;
    credential_entry()?
        .set_password(webhook)
        .map_err(|error| credential_error("save", error))?;
    set_enabled(database, enabled)?;
    status(database)
}

pub fn set_enabled(database: &Database, enabled: bool) -> Result<(), String> {
    let _guard = database.writer_guard();
    database
        .connect()
        .map_err(|error| error.to_string())?
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('timer_sync_enabled',?)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [if enabled { "true" } else { "false" }],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn set_identity(database: &Database, discord_handle: &str) -> Result<TimerSyncStatus, String> {
    let handle = discord_handle.trim().trim_start_matches('@').trim();
    if handle.is_empty() || handle.chars().count() > 80 || handle.contains(['\r', '\n']) {
        return Err("Enter a Discord handle between 1 and 80 characters".into());
    }
    let _guard = database.writer_guard();
    database
        .connect()
        .map_err(|error| error.to_string())?
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('timer_sync_discord_handle',?)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [handle],
        )
        .map_err(|error| error.to_string())?;
    drop(_guard);
    status(database)
}

pub fn oauth_begin(database: &Database) -> Result<String, String> {
    let listener = TcpListener::bind(DISCORD_OAUTH_ADDRESS)
        .map_err(|error| format!("Could not start the Discord pairing callback: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| format!("Could not configure the Discord pairing callback: {error}"))?;
    let verifier = random_url_token(48);
    let state = random_url_token(32);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut authorize = reqwest::Url::parse(DISCORD_AUTHORIZE_URL)
        .map_err(|error| format!("Could not prepare Discord authorization: {error}"))?;
    authorize.query_pairs_mut().extend_pairs([
        ("client_id", DISCORD_CLIENT_ID),
        ("response_type", "code"),
        ("redirect_uri", DISCORD_REDIRECT_URI),
        ("scope", "identify"),
        ("state", state.as_str()),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("prompt", "consent"),
    ]);
    set_settings(
        database,
        &[
            ("timer_sync_oauth_pending", "true"),
            ("timer_sync_oauth_error", ""),
        ],
    )?;
    let database = database.clone();
    thread::spawn(move || {
        let result = complete_oauth(&database, listener, &state, &verifier);
        let updates = match &result {
            Ok(()) => vec![
                ("timer_sync_oauth_pending", "false".to_string()),
                ("timer_sync_oauth_error", String::new()),
            ],
            Err(error) => vec![
                ("timer_sync_oauth_pending", "false".to_string()),
                ("timer_sync_oauth_error", error.clone()),
            ],
        };
        let borrowed = updates
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        if let Err(error) = set_settings(&database, &borrowed) {
            tracing::warn!(%error, "could not save Discord OAuth completion state");
        }
        if let Err(error) = result {
            tracing::warn!(%error, "Discord OAuth pairing failed");
        }
    });
    Ok(authorize.to_string())
}

pub fn oauth_disconnect(database: &Database) -> Result<TimerSyncStatus, String> {
    let _guard = database.writer_guard();
    let connection = database.connect().map_err(|error| error.to_string())?;
    connection
        .execute(
            "DELETE FROM app_settings WHERE key IN (
                'timer_sync_discord_handle','timer_sync_discord_user_id',
                'timer_sync_discord_avatar_url','timer_sync_oauth_pending','timer_sync_oauth_error'
             )",
            [],
        )
        .map_err(|error| error.to_string())?;
    drop(connection);
    drop(_guard);
    status(database)
}

fn complete_oauth(
    database: &Database,
    listener: TcpListener,
    expected_state: &str,
    verifier: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let (mut stream, target) = loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .map_err(|error| error.to_string())?;
                let mut buffer = [0_u8; 8192];
                let read = stream
                    .read(&mut buffer)
                    .map_err(|error| format!("Could not read the Discord callback: {error}"))?;
                let request = String::from_utf8_lossy(&buffer[..read]);
                let target = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or_default()
                    .to_string();
                break (stream, target);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                return Err("Discord pairing timed out after two minutes".into())
            }
            Err(error) => return Err(format!("Discord pairing callback failed: {error}")),
        }
    };
    let callback = reqwest::Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|_| "Discord returned an invalid pairing callback".to_string())?;
    let parameters = callback
        .query_pairs()
        .collect::<std::collections::HashMap<_, _>>();
    if let Some(error) = parameters.get("error") {
        let message = parameters
            .get("error_description")
            .map(|value| value.as_ref())
            .unwrap_or(error.as_ref());
        respond_oauth(&mut stream, false, message);
        return Err(format!(
            "Discord authorization was not completed: {message}"
        ));
    }
    if parameters.get("state").map(|value| value.as_ref()) != Some(expected_state) {
        respond_oauth(&mut stream, false, "The authorization state did not match.");
        return Err("Discord pairing state validation failed".into());
    }
    let code = parameters
        .get("code")
        .map(|value| value.to_string())
        .ok_or_else(|| "Discord did not return an authorization code".to_string())?;
    let client = Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|error| error.to_string())?;
    let token_response = client
        .post(DISCORD_TOKEN_URL)
        .form(&[
            ("client_id", DISCORD_CLIENT_ID),
            ("grant_type", "authorization_code"),
            ("code", code.as_str()),
            ("redirect_uri", DISCORD_REDIRECT_URI),
            ("code_verifier", verifier),
        ])
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| format!("Discord token exchange failed: {error}"))?
        .json::<DiscordToken>()
        .map_err(|error| format!("Discord token response was invalid: {error}"))?;
    let user = client
        .get(DISCORD_USER_URL)
        .bearer_auth(&token_response.access_token)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| format!("Could not read the paired Discord account: {error}"))?
        .json::<DiscordUser>()
        .map_err(|error| format!("Discord user response was invalid: {error}"))?;
    let handle = if user
        .discriminator
        .as_deref()
        .is_some_and(|value| value != "0")
    {
        format!(
            "{}#{}",
            user.username,
            user.discriminator.unwrap_or_default()
        )
    } else {
        user.username.clone()
    };
    let avatar_url = user.avatar.as_ref().map(|avatar| {
        let extension = if avatar.starts_with("a_") {
            "gif"
        } else {
            "png"
        };
        format!(
            "https://cdn.discordapp.com/avatars/{}/{avatar}.{extension}?size=128",
            user.id
        )
    });
    set_settings(
        database,
        &[
            ("timer_sync_discord_handle", handle.as_str()),
            ("timer_sync_discord_user_id", user.id.as_str()),
            (
                "timer_sync_discord_avatar_url",
                avatar_url.as_deref().unwrap_or_default(),
            ),
        ],
    )?;
    respond_oauth(
        &mut stream,
        true,
        "Discord is paired. You can close this tab and return to Loot Tracker.",
    );
    Ok(())
}

fn random_url_token(bytes: usize) -> String {
    let mut value = vec![0_u8; bytes];
    rand::rng().fill_bytes(&mut value);
    URL_SAFE_NO_PAD.encode(value)
}

fn respond_oauth(stream: &mut TcpStream, success: bool, message: &str) {
    let color = if success { "#78d69c" } else { "#ef7d7d" };
    let safe = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let body = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Loot Tracker Discord pairing</title><body style=\"margin:0;background:#101512;color:#e7eee9;font:16px system-ui;display:grid;place-items:center;min-height:100vh\"><main style=\"max-width:560px;padding:32px;border:1px solid #35433a;border-radius:16px;background:#18201b\"><h1 style=\"color:{color}\">{}</h1><p>{safe}</p></main></body>",
        if success { "Pairing complete" } else { "Pairing failed" }
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn set_settings(database: &Database, values: &[(&str, &str)]) -> Result<(), String> {
    let _guard = database.writer_guard();
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for (key, value) in values {
        transaction
            .execute(
                "INSERT INTO app_settings(key,value) VALUES(?,?)
                 ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![key, value],
            )
            .map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(())
}

#[derive(Deserialize)]
struct DiscordToken {
    access_token: String,
}

#[derive(Deserialize)]
struct DiscordUser {
    id: String,
    username: String,
    discriminator: Option<String>,
    avatar: Option<String>,
}

pub fn clear(database: &Database) -> Result<TimerSyncStatus, String> {
    match credential_entry()?.delete_credential() {
        Ok(()) | Err(KeyringError::NoEntry) => {}
        Err(error) => return Err(credential_error("delete", error)),
    }
    set_enabled(database, false)?;
    status(database)
}

pub fn sync_now(database: &Database) -> Result<TimerSyncStatus, String> {
    run_cycle(database)?;
    status(database)
}

fn run_cycle(database: &Database) -> Result<(), String> {
    let connection = database.connect().map_err(|error| error.to_string())?;
    if !setting_bool(&connection, "timer_sync_enabled") {
        return Ok(());
    }
    drop(connection);
    let webhook = read_webhook()?;
    if webhook.is_empty() {
        return Ok(());
    }
    enqueue_snapshot(database)?;
    deliver_pending(database, &webhook)
}

fn enqueue_snapshot(database: &Database) -> Result<(), String> {
    let snapshot = serde_json::to_value(spawn_timers::snapshot(database)?)
        .map_err(|error| error.to_string())?;
    let client_id = client_id(database)?;
    let now = Local::now().to_rfc3339();
    let mut events = Vec::new();
    let connection = database.connect().map_err(|error| error.to_string())?;
    for server in quakes::SERVERS {
        if let Some(quake) = quakes::recent(&connection, server)?
            .into_iter()
            .find(|entry| entry.phase == QuakePhase::Start)
        {
            // The first formatter skipped these reports but marked their IDs complete.
            // A new ID allows the latest confirmed start to be sent after upgrade.
            let id = event_id(&format!("quake-v2|{server}|{}", quake.happened_at));
            let payload = serde_json::to_value(quake).map_err(|error| error.to_string())?;
            events.push((id, "quake", payload));
        }
    }
    drop(connection);
    if let Some(timers) = snapshot.get("timers").and_then(Value::as_array) {
        for timer in timers {
            if timer.get("originKind").and_then(Value::as_str) == Some("botActivity") {
                continue;
            }
            let identity = format!(
                "table-v3|timer|{}|{}|{}|{}",
                string(timer, "mobName"),
                string(timer, "zoneName"),
                string(timer, "killedAt"),
                string(timer, "respawnAt")
            );
            events.push((event_id(&identity), "timer", timer.clone()));
        }
    }
    if let Some(globals) = snapshot.get("globalTimers").and_then(Value::as_array) {
        for timer in globals {
            if is_local_only_global(timer)
                || timer
                    .get("dueAt")
                    .and_then(Value::as_str)
                    .is_none_or(|value| value.trim().is_empty())
            {
                continue;
            }
            let identity = format!(
                "table-v3|global|{}|{}|{}|{}",
                string(timer, "id"),
                string(timer, "server"),
                string(timer, "originAt"),
                string(timer, "dueAt")
            );
            events.push((event_id(&identity), "global", timer.clone()));
        }
    }
    let _guard = database.writer_guard();
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for (id, kind, payload) in events {
        let envelope = json!({
            "version": 1,
            "eventId": id,
            "kind": kind,
            "clientId": client_id,
            "observedAt": now,
            "payload": payload
        });
        let content = serde_json::to_string(&envelope).map_err(|error| error.to_string())?;
        transaction.execute(
            "INSERT OR IGNORE INTO timer_sync_outbox(event_id,event_kind,payload_json) VALUES(?,?,?)",
            params![id, kind, content],
        ).map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(())
}

fn is_local_only_global(timer: &Value) -> bool {
    string(timer, "id").ends_with("-geb-daily")
}

fn deliver_pending(database: &Database, webhook: &str) -> Result<(), String> {
    let client = Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|error| error.to_string())?;
    let connection = database.connect().map_err(|error| error.to_string())?;
    let discord_handle = setting_string(&connection, "timer_sync_discord_handle");
    let discord_avatar_url = setting_string(&connection, "timer_sync_discord_avatar_url");
    let mut statement = connection.prepare(
        "SELECT event_id,payload_json FROM timer_sync_outbox WHERE sent_at IS NULL ORDER BY created_at LIMIT ?",
    ).map_err(|error| error.to_string())?;
    let pending = statement
        .query_map([MAX_PENDING_PER_CYCLE as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    drop(statement);
    drop(connection);
    for (id, payload_json) in pending {
        let envelope: Value = match serde_json::from_str(
            payload_json
                .strip_prefix("ELT_TIMER_V1 ")
                .unwrap_or(&payload_json),
        ) {
            Ok(value) => value,
            Err(error) => {
                complete_invalid(database, &id, &format!("invalid queued JSON: {error}"))?;
                continue;
            }
        };
        // Older builds may already have queued this recurring local timer.
        if envelope.get("kind").and_then(Value::as_str) == Some("global")
            && envelope.get("payload").is_some_and(is_local_only_global)
        {
            let _guard = database.writer_guard();
            database
                .connect()
                .map_err(|error| error.to_string())?
                .execute(
                    "DELETE FROM timer_sync_outbox WHERE event_id=? AND sent_at IS NULL",
                    [&id],
                )
                .map_err(|error| error.to_string())?;
            continue;
        }
        let content = match discord_markdown(&envelope) {
            Ok(value) => value,
            Err(error) => {
                complete_invalid(database, &id, &error)?;
                continue;
            }
        };
        let mut body = json!({
            "content": content,
            "allowed_mentions": { "parse": [] }
        });
        if let Some(handle) = discord_handle.as_ref() {
            body["username"] = json!(handle);
        }
        if let Some(avatar_url) = discord_avatar_url.as_ref() {
            body["avatar_url"] = json!(avatar_url);
        }
        let result = client.post(webhook).json(&body).send();
        let _guard = database.writer_guard();
        let connection = database.connect().map_err(|error| error.to_string())?;
        match result {
            Ok(response) if response.status().is_success() => {
                connection.execute(
                    "UPDATE timer_sync_outbox SET sent_at=CURRENT_TIMESTAMP,attempts=attempts+1,last_error=NULL WHERE event_id=?",
                    [&id],
                ).map_err(|error| error.to_string())?;
            }
            Ok(response) => {
                let error = format!("Discord webhook returned {}", response.status());
                connection.execute(
                    "UPDATE timer_sync_outbox SET attempts=attempts+1,last_error=? WHERE event_id=?",
                    params![error, id],
                ).map_err(|value| value.to_string())?;
                break;
            }
            Err(error) => {
                connection.execute(
                    "UPDATE timer_sync_outbox SET attempts=attempts+1,last_error=? WHERE event_id=?",
                    params![error.to_string(), id],
                ).map_err(|value| value.to_string())?;
                break;
            }
        }
    }
    Ok(())
}

fn complete_invalid(database: &Database, id: &str, reason: &str) -> Result<(), String> {
    tracing::warn!(event_id = id, %reason, "skipping invalid timer sync event");
    let _guard = database.writer_guard();
    database
        .connect()
        .map_err(|error| error.to_string())?
        .execute(
            "UPDATE timer_sync_outbox SET sent_at=CURRENT_TIMESTAMP,attempts=attempts+1,last_error=? WHERE event_id=?",
            params![reason, id],
        )
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn discord_markdown(envelope: &Value) -> Result<String, String> {
    let kind = envelope
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let event_id = envelope
        .get("eventId")
        .and_then(Value::as_str)
        .ok_or_else(|| "Timer sync event is missing its event ID".to_string())?;
    let payload = envelope
        .get("payload")
        .ok_or_else(|| "Timer sync event is missing its payload".to_string())?;
    let content = match kind {
        "timer" => timer_markdown(payload, event_id)?,
        "global" => global_markdown(payload, event_id)?,
        "quake" => quake_markdown(payload, event_id)?,
        _ => return Err(format!("Unsupported timer sync event kind: {kind}")),
    };
    if content.chars().count() > 1900 {
        return Err("The formatted Discord timer message is too long".into());
    }
    Ok(content)
}

fn quake_markdown(quake: &Value, event_id: &str) -> Result<String, String> {
    let server = quake
        .get("server")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !quakes::SERVERS.contains(&server)
        || quake.get("phase").and_then(Value::as_str) != Some("start")
    {
        return Err("Invalid quake observation".into());
    }
    let time = quake
        .get("happenedAt")
        .and_then(Value::as_i64)
        .ok_or_else(|| "Quake observation is missing its timestamp".to_owned())?;
    Ok(format!(
        "### Quake started\n> `Server` {server}\n> `Started` <t:{time}:F> (<t:{time}:R>)\n-# {MESSAGE_MARKER}:{event_id}"
    ))
}

fn timer_markdown(timer: &Value, event_id: &str) -> Result<String, String> {
    let mob = markdown_text(timer, "mobName", "Unknown mob");
    let zone = markdown_text(timer, "zoneName", "Unknown zone");
    let killed = unix_timestamp(timer, "killedAt")?;
    let respawn = unix_timestamp(timer, "respawnAt")?;
    let duration = timer
        .get("respawnSeconds")
        .and_then(Value::as_i64)
        .unwrap_or_else(|| (respawn - killed).max(0));
    let evidence = origin_label(
        timer
            .get("originKind")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let mut lines = vec![
        format!("### ⏱️ Spawn timer · **{mob}**"),
        format!("> `Zone    ` {zone}"),
        format!("> `Killed  ` <t:{killed}:F>"),
        format!("> `Respawn ` <t:{respawn}:F> · <t:{respawn}:R>"),
        format!("> `Cycle   ` {}", duration_label(duration)),
        format!("> `Evidence` {evidence}"),
    ];
    if let (Ok(start), Ok(end)) = (
        optional_unix_timestamp(timer, "windowStartAt"),
        optional_unix_timestamp(timer, "windowEndAt"),
    ) {
        if let (Some(start), Some(end)) = (start, end) {
            lines.push(format!(
                "> `Window  ` <t:{start}:F> → <t:{end}:F> · <t:{end}:R>"
            ));
        }
    }
    let window_number = timer
        .get("windowNumber")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let total_windows = timer
        .get("totalWindows")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    if total_windows > 1 {
        lines.push(format!("> `Pass    ` {window_number} of {total_windows}"));
    }
    lines.push(format!("-# {MESSAGE_MARKER}:{event_id}"));
    Ok(lines.join("\n"))
}

fn global_markdown(timer: &Value, event_id: &str) -> Result<String, String> {
    let name = markdown_text(timer, "name", "Global timer");
    let origin = markdown_text(timer, "origin", "Synchronized timer");
    let due = optional_unix_timestamp(timer, "dueAt")?
        .ok_or_else(|| "Global timer is missing its due time".to_string())?;
    let duration = timer
        .get("durationSeconds")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let description = markdown_text(timer, "description", "");
    let mut lines = vec![
        format!("### 🌐 Global timer · **{name}**"),
        format!("> `Due    ` <t:{due}:F> · <t:{due}:R>"),
        format!("> `Cycle  ` {}", duration_label(duration)),
        format!("> `Origin ` {origin}"),
    ];
    if !description.is_empty() {
        lines.push(format!("> `Details` {description}"));
    }
    if let Some(origin_at) = optional_unix_timestamp(timer, "originAt")? {
        lines.push(format!("> `Based on` <t:{origin_at}:F>"));
    }
    if timer
        .get("uncertain")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        lines.push("> `Status ` Approximate".into());
    }
    lines.push(format!("-# {MESSAGE_MARKER}:{event_id}"));
    Ok(lines.join("\n"))
}

fn unix_timestamp(value: &Value, key: &str) -> Result<i64, String> {
    optional_unix_timestamp(value, key)?
        .ok_or_else(|| format!("Timer sync payload is missing {key}"))
}

fn optional_unix_timestamp(value: &Value, key: &str) -> Result<Option<i64>, String> {
    let Some(raw) = value.get(key).and_then(Value::as_str) else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }
    DateTime::parse_from_rfc3339(raw)
        .map(|value| Some(value.timestamp()))
        .map_err(|error| format!("Timer sync payload has invalid {key}: {error}"))
}

fn markdown_text(value: &Value, key: &str, fallback: &str) -> String {
    let raw = value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(fallback);
    raw.replace(['\r', '\n'], " ")
        .replace('\\', "\\\\")
        .replace('*', "\\*")
        .replace('_', "\\_")
        .replace('`', "\\`")
}

fn duration_label(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let remaining = seconds % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if parts.is_empty() || remaining > 0 {
        parts.push(format!("{remaining}s"));
    }
    parts.join(" ")
}

fn origin_label(value: &str) -> &'static str {
    match value {
        "confirmedKill" => "Confirmed kill",
        "timerTrigger" => "Timer trigger",
        "correctedMob" => "Corrected target",
        "combatRecord" => "Combat record",
        "petTarget" => "Pet target",
        "manualSpawn" => "Manual spawn",
        "experienceFallback" => "Experience fallback",
        _ => "Observed timer",
    }
}

fn client_id(database: &Database) -> Result<String, String> {
    let _guard = database.writer_guard();
    let connection = database.connect().map_err(|error| error.to_string())?;
    if let Ok(value) = connection.query_row(
        "SELECT value FROM app_settings WHERE key='timer_sync_client_id'",
        [],
        |row| row.get::<_, String>(0),
    ) {
        return Ok(value);
    }
    let seed = format!(
        "{}:{}",
        std::process::id(),
        Local::now().timestamp_nanos_opt().unwrap_or_default()
    );
    let value = event_id(&seed);
    connection
        .execute(
            "INSERT INTO app_settings(key,value) VALUES('timer_sync_client_id',?)",
            [&value],
        )
        .map_err(|error| error.to_string())?;
    Ok(value)
}

fn event_id(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn string(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn setting_bool(connection: &rusqlite::Connection, key: &str) -> bool {
    connection
        .query_row("SELECT value FROM app_settings WHERE key=?", [key], |row| {
            row.get::<_, String>(0)
        })
        .ok()
        .is_some_and(|value| value.eq_ignore_ascii_case("true"))
}

fn setting_string(connection: &rusqlite::Connection, key: &str) -> Option<String> {
    connection
        .query_row("SELECT value FROM app_settings WHERE key=?", [key], |row| {
            row.get::<_, String>(0)
        })
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn validate_webhook(value: &str) -> Result<(), String> {
    let url =
        reqwest::Url::parse(value).map_err(|_| "Enter a valid Discord webhook URL".to_string())?;
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if url.scheme() != "https"
        || !matches!(
            host.as_str(),
            "discord.com" | "discordapp.com" | "canary.discord.com" | "ptb.discord.com"
        )
        || !url.path().starts_with("/api/webhooks/")
    {
        return Err("Only HTTPS Discord webhook URLs are accepted".into());
    }
    Ok(())
}

fn credential_entry() -> Result<Entry, String> {
    Entry::new(SERVICE, WEBHOOK_ACCOUNT).map_err(|error| credential_error("open", error))
}

fn read_webhook() -> Result<String, String> {
    match credential_entry()?.get_password() {
        Ok(value) => Ok(value),
        Err(KeyringError::NoEntry) => Ok(String::new()),
        Err(error) => Err(credential_error("read", error)),
    }
}

fn credential_error(action: &str, error: KeyringError) -> String {
    format!("Could not {action} the Discord timer webhook in the secure credential store: {error}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_geb_daily_is_local_only() {
        assert!(super::is_local_only_global(
            &serde_json::json!({"id": "Green-geb-daily"})
        ));
        assert!(super::is_local_only_global(
            &serde_json::json!({"id": "Blue-geb-daily"})
        ));
        assert!(!super::is_local_only_global(
            &serde_json::json!({"id": "Green-scout-roll"})
        ));
        assert!(!super::is_local_only_global(
            &serde_json::json!({"id": "Green-ring-8-roll"})
        ));
    }
    use super::*;

    #[test]
    fn accepts_only_discord_webhook_urls() {
        assert!(validate_webhook("https://discord.com/api/webhooks/123/token").is_ok());
        assert!(validate_webhook("https://canary.discord.com/api/webhooks/123/token").is_ok());
        assert!(validate_webhook("http://discord.com/api/webhooks/123/token").is_err());
        assert!(validate_webhook("https://example.com/api/webhooks/123/token").is_err());
    }

    #[test]
    fn event_ids_are_stable_and_content_sensitive() {
        let first = event_id("timer|lodizal|iceclad|2026-11-18T10:00:00Z");
        assert_eq!(
            first,
            event_id("timer|lodizal|iceclad|2026-11-18T10:00:00Z")
        );
        assert_ne!(
            first,
            event_id("timer|lodizal|iceclad|2026-11-18T11:00:00Z")
        );
        assert_eq!(first.len(), 64);
    }

    #[test]
    fn serialized_quake_start_becomes_a_bot_compatible_discord_report() {
        let id = event_id("quake-v2|Green|1796927046");
        let payload = quakes::QuakeObservation {
            server: "Green".into(),
            phase: QuakePhase::Start,
            happened_at: 1796927046,
        };
        let mut envelope = json!({ "eventId": id, "kind": "quake", "payload": payload });
        assert_eq!(
            discord_markdown(&envelope).unwrap(),
            format!(
                "### Quake started\n> `Server` Green\n> `Started` <t:1796927046:F> (<t:1796927046:R>)\n-# ELT_TIMER_V1:{id}"
            )
        );
        envelope["payload"]["phase"] = json!("warning");
        assert!(discord_markdown(&envelope).is_err());
    }

    #[test]
    fn discord_timer_message_is_human_readable_markdown() {
        let envelope = json!({
            "version": 1,
            "eventId": "e7372f4e0627ac4654b608ec012395ea62fc1a765def2cc581912365770c5ef8",
            "kind": "timer",
            "payload": {
                "character": "Winnee",
                "mobName": "Tolapumj",
                "zoneName": "Old Sebilis",
                "killedAt": "2026-11-18T14:41:51-07:00",
                "respawnAt": "2026-11-18T17:26:51-07:00",
                "respawnSeconds": 9900,
                "windowNumber": 1,
                "totalWindows": 1,
                "originKind": "confirmedKill"
            }
        });
        let message = discord_markdown(&envelope).unwrap();
        assert!(message.contains("**Tolapumj**"));
        assert!(message.contains("`Zone    ` Old Sebilis"));
        assert!(message.contains("`Cycle   ` 2h 45m"));
        assert!(message.contains("`Evidence` Confirmed kill"));
        assert!(!message.contains("Observed by"));
        assert!(message.contains("ELT_TIMER_V1:e7372f4e"));
        assert!(!message.contains("clientId"));
        assert!(!message.contains("{\""));
    }
}
