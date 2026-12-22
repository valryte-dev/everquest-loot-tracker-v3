use chrono::{DateTime, Duration, Utc};
use regex::Regex;
use reqwest::blocking::Client;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration as StdDuration,
};

const WIKI_API: &str = "https://wiki.project1999.com/api.php";
const CLASS_ROSTER_VERSION: &str = "1";
const CLASS_SPELL_PAGES: &[&str] = &[
    "Bard",
    "Cleric",
    "Druid",
    "Enchanter",
    "Magician",
    "Necromancer",
    "Paladin",
    "Ranger",
    "Shadow Knight",
    "Shaman",
    "Wizard",
];
const SPELL_SELECT: &str = "SELECT spell_name,wiki_url,description,classes_json,effects_json,mana,skill,casting_time,recast_time,fizzle_time,resist,range_value,target_type,spell_type,duration,reagent,focus,where_to_obtain,cast_on_you,cast_on_other,wears_off,damage_kind,damage_per_tick,tick_count,tick_interval_seconds,total_dot_damage,direct_damage,fetched_at,icon_letter FROM spell_info";
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS spell_info (
 spell_name TEXT PRIMARY KEY COLLATE NOCASE, wiki_url TEXT NOT NULL,
 description TEXT NOT NULL DEFAULT '', icon_letter TEXT NOT NULL DEFAULT '',
 classes_json TEXT NOT NULL DEFAULT '[]',
 effects_json TEXT NOT NULL DEFAULT '[]', mana TEXT NOT NULL DEFAULT '',
 skill TEXT NOT NULL DEFAULT '', casting_time TEXT NOT NULL DEFAULT '',
 recast_time TEXT NOT NULL DEFAULT '', fizzle_time TEXT NOT NULL DEFAULT '',
 resist TEXT NOT NULL DEFAULT '', range_value TEXT NOT NULL DEFAULT '',
 target_type TEXT NOT NULL DEFAULT '', spell_type TEXT NOT NULL DEFAULT '',
 duration TEXT NOT NULL DEFAULT '', reagent TEXT NOT NULL DEFAULT '',
 focus TEXT NOT NULL DEFAULT '', where_to_obtain TEXT NOT NULL DEFAULT '',
 cast_on_you TEXT NOT NULL DEFAULT '', cast_on_other TEXT NOT NULL DEFAULT '',
 wears_off TEXT NOT NULL DEFAULT '', damage_kind TEXT NOT NULL DEFAULT 'unknown',
 damage_per_tick INTEGER, tick_count INTEGER, tick_interval_seconds INTEGER NOT NULL DEFAULT 6,
 total_dot_damage INTEGER, direct_damage INTEGER, fetched_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_spell_info_fetched_at ON spell_info(fetched_at);
CREATE TABLE IF NOT EXISTS spell_catalog_meta (
 key TEXT PRIMARY KEY,
 value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS spell_source_rules (
 spell_name TEXT PRIMARY KEY COLLATE NOCASE,
 observed_source_kind TEXT NOT NULL,
 source_name TEXT
);
INSERT OR IGNORE INTO spell_source_rules(spell_name,observed_source_kind,source_name)
VALUES('Curse of the Spirits','item_click_only','Spear of Fate');
INSERT OR IGNORE INTO spell_source_rules(spell_name,observed_source_kind,source_name)
VALUES('One Hundred Blows','proc_only','Tranquil Staff');
INSERT OR IGNORE INTO spell_source_rules(spell_name,observed_source_kind,source_name)
VALUES('Divine Might Effect','proc_only','Divine Might');
"#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SpellClass {
    pub name: String,
    pub level: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SpellEffect {
    pub slot: u32,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpellInfo {
    pub spell_name: String,
    pub wiki_url: String,
    pub description: String,
    pub icon_letter: String,
    pub classes: Vec<SpellClass>,
    pub effects: Vec<SpellEffect>,
    pub mana: String,
    pub skill: String,
    pub casting_time: String,
    pub recast_time: String,
    pub fizzle_time: String,
    pub resist: String,
    pub range: String,
    pub target_type: String,
    pub spell_type: String,
    pub duration: String,
    pub reagent: String,
    pub focus: String,
    pub where_to_obtain: String,
    pub cast_on_you: String,
    pub cast_on_other: String,
    pub wears_off: String,
    pub damage_kind: String,
    pub direct_damage: Option<u64>,
    pub damage_per_tick: Option<u64>,
    pub tick_count: Option<u32>,
    pub tick_interval_seconds: u32,
    pub total_dot_damage: Option<u64>,
    pub fetched_at: String,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DotSpellProfile {
    pub spell_name: String,
    pub cast_on_other: String,
    pub damage_per_tick: u64,
    pub tick_count: u32,
    pub tick_interval_seconds: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CombatSpellProfile {
    pub spell_name: String,
    pub cast_on_other: String,
    pub damage_kind: String,
    pub direct_damage: Option<u64>,
    pub damage_per_tick: Option<u64>,
    pub tick_count: Option<u32>,
    pub tick_interval_seconds: u32,
    pub casting_time_seconds: Option<f64>,
    /// Metadata hint, not proof of ownership: an instant, zero-mana spell with
    /// no listed castable class or acquisition method may be an item effect.
    pub instant_item_effect: bool,
    pub observed_source_kind: Option<String>,
    pub observed_source_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpellCatalogStatus {
    pub cached_count: i64,
    pub processed: i64,
    pub saved: i64,
    pub failed: i64,
    pub refreshing: bool,
    pub started_at: Option<String>,
    pub last_refresh_at: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Clone)]
pub struct SpellCatalog {
    path: PathBuf,
    client: Client,
    certificate_fallback_client: Client,
    refreshing: Arc<AtomicBool>,
}

impl SpellCatalog {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let path = path.as_ref().to_owned();
        let connection = connect(&path)?;
        connection
            .execute_batch(SCHEMA)
            .map_err(|e| e.to_string())?;
        migrate_catalog(&connection)?;
        let client = Client::builder()
            .timeout(StdDuration::from_secs(15))
            .user_agent("EverQuestLootTracker/3.4 (spell metadata cache)")
            .build()
            .map_err(|e| e.to_string())?;
        // Project1999 occasionally serves an incomplete certificate chain. This client is
        // used only after an UnknownIssuer failure and only against the hard-coded wiki API.
        let certificate_fallback_client = Client::builder()
            .timeout(StdDuration::from_secs(15))
            .user_agent("EverQuestLootTracker/3.4 (P99 certificate-chain fallback)")
            .danger_accept_invalid_certs(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self {
            path,
            client,
            certificate_fallback_client,
            refreshing: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn start_if_needed(&self) {
        let status = self.status().ok();
        let stale = status
            .as_ref()
            .and_then(|value| value.last_refresh_at.as_deref())
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .is_none_or(|date| date.with_timezone(&Utc) < Utc::now() - Duration::days(30));
        if status.is_none_or(|value| value.cached_count == 0) || stale {
            self.start_refresh();
        }
    }

    pub fn start_refresh(&self) -> SpellCatalogStatus {
        if self
            .refreshing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let catalog = self.clone();
            thread::spawn(move || {
                if let Err(error) = catalog.refresh_all() {
                    let _ = catalog.set_meta("last_error", &error);
                }
                catalog.refreshing.store(false, Ordering::SeqCst);
            });
        }
        self.status().unwrap_or_else(|error| SpellCatalogStatus {
            cached_count: 0,
            processed: 0,
            saved: 0,
            failed: 0,
            refreshing: self.refreshing.load(Ordering::SeqCst),
            started_at: None,
            last_refresh_at: None,
            last_error: Some(error),
        })
    }

    pub fn status(&self) -> Result<SpellCatalogStatus, String> {
        let connection = connect(&self.path)?;
        let cached_count = connection
            .query_row("SELECT COUNT(*) FROM spell_info", [], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        Ok(SpellCatalogStatus {
            cached_count,
            processed: meta_i64(&connection, "refresh_processed")?,
            saved: meta_i64(&connection, "refresh_saved")?,
            failed: meta_i64(&connection, "refresh_failed")?,
            refreshing: self.refreshing.load(Ordering::SeqCst),
            started_at: meta(&connection, "refresh_started_at")?,
            last_refresh_at: meta(&connection, "last_refresh_at")?,
            last_error: meta(&connection, "last_error")?.filter(|value| !value.is_empty()),
        })
    }

    pub fn get(&self, value: &str) -> Result<SpellInfo, String> {
        let name = normalize_spell_name(value).ok_or("A spell name is required")?;
        let cached = self.read_cached(&name)?;
        if cached.as_ref().is_some_and(fresh) {
            return Ok(cached.unwrap());
        }
        match self.fetch(&name) {
            Ok(info) => {
                self.save(&info)?;
                Ok(info)
            }
            Err(error) => cached
                .map(|mut info| {
                    info.stale = true;
                    info
                })
                .ok_or(error),
        }
    }

    pub fn list(&self) -> Result<Vec<SpellInfo>, String> {
        let connection = connect(&self.path)?;
        let mut statement = connection
            .prepare(&format!(
                "{SPELL_SELECT} ORDER BY spell_name COLLATE NOCASE"
            ))
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], row_to_info)
            .map_err(|error| error.to_string())?
            .map(|row| row.map_err(|error| error.to_string()))
            .collect();
        rows
    }

    pub fn dot_profiles(&self) -> Result<Vec<DotSpellProfile>, String> {
        let connection = connect(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT spell_name,cast_on_other,damage_per_tick,tick_count,tick_interval_seconds
             FROM spell_info WHERE damage_kind IN ('dot','hybrid') AND cast_on_other<>''
               AND damage_per_tick IS NOT NULL AND tick_count IS NOT NULL",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(DotSpellProfile {
                    spell_name: row.get(0)?,
                    cast_on_other: row.get(1)?,
                    damage_per_tick: row.get(2)?,
                    tick_count: row.get(3)?,
                    tick_interval_seconds: row.get(4)?,
                })
            })
            .map_err(|error| error.to_string())?
            .map(|row| row.map_err(|error| error.to_string()))
            .collect();
        rows
    }

    pub fn combat_profiles(&self) -> Result<Vec<CombatSpellProfile>, String> {
        let connection = connect(&self.path)?;
        let mut statement = connection
            .prepare(
                "SELECT i.spell_name,i.cast_on_other,i.damage_kind,i.direct_damage,i.damage_per_tick,
                        i.tick_count,i.tick_interval_seconds,i.casting_time,
                        r.observed_source_kind,r.source_name,i.classes_json,i.mana,i.where_to_obtain
                 FROM spell_info i
                 LEFT JOIN spell_source_rules r ON r.spell_name=i.spell_name COLLATE NOCASE
                 WHERE i.cast_on_other<>''
                   AND ((i.damage_kind IN ('direct','dot','hybrid') AND
                         (i.direct_damage IS NOT NULL OR
                          (i.damage_per_tick IS NOT NULL AND i.tick_count IS NOT NULL)))
                        OR r.observed_source_kind='proc_only')",
            )
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(CombatSpellProfile {
                    spell_name: row.get(0)?,
                    cast_on_other: row.get(1)?,
                    damage_kind: row.get(2)?,
                    direct_damage: row.get(3)?,
                    damage_per_tick: row.get(4)?,
                    tick_count: row.get(5)?,
                    tick_interval_seconds: row.get(6)?,
                    casting_time_seconds: parse_seconds(&row.get::<_, String>(7)?),
                    instant_item_effect: parse_seconds(&row.get::<_, String>(7)?) == Some(0.0)
                        && row.get::<_, String>(11)?.trim() == "0"
                        && row.get::<_, String>(12)?.trim().is_empty()
                        && serde_json::from_str::<Vec<SpellClass>>(&row.get::<_, String>(10)?)
                            .is_ok_and(|classes| classes.is_empty()),
                    observed_source_kind: row.get(8)?,
                    observed_source_name: row.get(9)?,
                })
            })
            .map_err(|error| error.to_string())?
            .map(|row| row.map_err(|error| error.to_string()))
            .collect();
        rows
    }

    fn fetch(&self, name: &str) -> Result<SpellInfo, String> {
        let body = self.get_wiki_json(&[
            ("action", "parse"),
            ("page", name),
            ("prop", "wikitext"),
            ("format", "json"),
        ])?;
        if let Some(message) = body.pointer("/error/info").and_then(Value::as_str) {
            return Err(format!("Project 1999 wiki: {message}"));
        }
        let title = body
            .pointer("/parse/title")
            .and_then(Value::as_str)
            .unwrap_or(name);
        let text = body
            .pointer("/parse/wikitext/*")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("No spell template was found for {name}"))?;
        parse_spell_template(title, text)
    }

    fn read_cached(&self, name: &str) -> Result<Option<SpellInfo>, String> {
        connect(&self.path)?
            .query_row(
                &format!("{SPELL_SELECT} WHERE spell_name=?1 COLLATE NOCASE"),
                [name],
                row_to_info,
            )
            .optional()
            .map_err(|e| e.to_string())
    }

    #[cfg(test)]
    pub(crate) fn save_for_test(&self, info: &SpellInfo) -> Result<(), String> {
        self.save(info)
    }

    fn save(&self, i: &SpellInfo) -> Result<(), String> {
        save_on(&connect(&self.path)?, i)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<(), String> {
        set_meta_on(&connect(&self.path)?, key, value)
    }

    fn refresh_all(&self) -> Result<(), String> {
        let started_at = Utc::now().to_rfc3339();
        self.set_meta("refresh_started_at", &started_at)?;
        self.set_meta("refresh_processed", "0")?;
        self.set_meta("refresh_saved", "0")?;
        self.set_meta("refresh_failed", "0")?;
        self.set_meta("last_error", "")?;
        let mut continuation: Option<String> = None;
        let mut processed = 0_i64;
        let mut saved = 0_i64;
        let mut failed = 0_i64;

        loop {
            let mut query = vec![
                ("action", "query"),
                ("generator", "categorymembers"),
                ("gcmtitle", "Category:Spells"),
                ("gcmnamespace", "0"),
                ("gcmlimit", "50"),
                ("prop", "revisions"),
                ("rvprop", "content"),
                ("format", "json"),
            ];
            if let Some(value) = continuation.as_deref() {
                query.push(("gcmcontinue", value));
            }
            let body = self.get_wiki_json(&query)?;
            if let Some(message) = body.pointer("/error/info").and_then(Value::as_str) {
                return Err(format!("Project 1999 wiki: {message}"));
            }
            let connection = connect(&self.path)?;
            if let Some(pages) = body.pointer("/query/pages").and_then(Value::as_object) {
                for page in pages.values() {
                    processed += 1;
                    let title = page.get("title").and_then(Value::as_str).unwrap_or("");
                    let text = page.pointer("/revisions/0/*").and_then(Value::as_str);
                    match text.and_then(|value| parse_spell_template(title, value).ok()) {
                        Some(info) => match save_on(&connection, &info) {
                            Ok(()) => saved += 1,
                            Err(_) => failed += 1,
                        },
                        None => failed += 1,
                    }
                }
            }
            set_meta_on(&connection, "refresh_processed", &processed.to_string())?;
            set_meta_on(&connection, "refresh_saved", &saved.to_string())?;
            set_meta_on(&connection, "refresh_failed", &failed.to_string())?;
            continuation = body
                .pointer("/query-continue/categorymembers/gcmcontinue")
                .and_then(Value::as_str)
                .map(str::to_string);
            if continuation.is_none() {
                break;
            }
            thread::sleep(StdDuration::from_millis(100));
        }
        self.refresh_class_assignments()?;
        self.set_meta("class_roster_version", CLASS_ROSTER_VERSION)?;
        self.set_meta("last_refresh_at", &Utc::now().to_rfc3339())?;
        Ok(())
    }

    fn refresh_class_assignments(&self) -> Result<(), String> {
        let mut assignments: HashMap<String, Vec<SpellClass>> = HashMap::new();
        for class_name in CLASS_SPELL_PAGES {
            let body = self.get_wiki_json(&[
                ("action", "parse"),
                ("page", class_name),
                ("prop", "wikitext"),
                ("format", "json"),
            ])?;
            if let Some(message) = body.pointer("/error/info").and_then(Value::as_str) {
                return Err(format!(
                    "Project 1999 wiki class page {class_name}: {message}"
                ));
            }
            let text = body
                .pointer("/parse/wikitext/*")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("No spell list was found on the {class_name} class page"))?;
            let rows = parse_class_spell_rows(text);
            if rows.is_empty() {
                return Err(format!(
                    "No spell rows were recognized on the {class_name} class page"
                ));
            }
            for (spell_name, level) in rows {
                let classes = assignments
                    .entry(spell_lookup_key(&spell_name))
                    .or_default();
                if !classes
                    .iter()
                    .any(|entry| entry.name == *class_name && entry.level == level)
                {
                    classes.push(SpellClass {
                        name: (*class_name).to_string(),
                        level,
                    });
                }
            }
        }

        let mut connection = connect(&self.path)?;
        replace_class_assignments(&mut connection, &assignments)
    }

    fn get_wiki_json(&self, query: &[(&str, &str)]) -> Result<Value, String> {
        match request_json(&self.client, query) {
            Ok(value) => Ok(value),
            Err(error) if certificate_chain_error(&error) => {
                request_json(&self.certificate_fallback_client, query).map_err(|fallback| {
                    format!("Project 1999 wiki connection failed after its certificate-chain fallback: {fallback}")
                })
            }
            Err(error) => Err(format!("Project 1999 wiki request failed: {error}")),
        }
    }
}

fn migrate_catalog(connection: &Connection) -> Result<(), String> {
    let columns = [
        ("cast_on_you", "TEXT NOT NULL DEFAULT ''"),
        ("cast_on_other", "TEXT NOT NULL DEFAULT ''"),
        ("wears_off", "TEXT NOT NULL DEFAULT ''"),
        ("damage_kind", "TEXT NOT NULL DEFAULT 'unknown'"),
        ("damage_per_tick", "INTEGER"),
        ("tick_count", "INTEGER"),
        ("tick_interval_seconds", "INTEGER NOT NULL DEFAULT 6"),
        ("total_dot_damage", "INTEGER"),
        ("direct_damage", "INTEGER"),
        ("icon_letter", "TEXT NOT NULL DEFAULT ''"),
    ];
    let mut upgraded = false;
    for (name, definition) in columns {
        let exists: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('spell_info') WHERE name=?1",
                [name],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())?;
        if exists == 0 {
            connection
                .execute(
                    &format!("ALTER TABLE spell_info ADD COLUMN {name} {definition}"),
                    [],
                )
                .map_err(|error| error.to_string())?;
            upgraded = true;
        }
    }
    if upgraded {
        connection
            .execute(
                "DELETE FROM spell_catalog_meta WHERE key='last_refresh_at'",
                [],
            )
            .map_err(|error| error.to_string())?;
    }
    let combat_version = meta(connection, "combat_schema_version")?
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(0);
    if combat_version < 3 {
        let mut statement = connection
            .prepare("SELECT spell_name,description,effects_json,duration FROM spell_info")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        drop(statement);
        for (name, description, effects_json, duration) in rows {
            let effects =
                serde_json::from_str::<Vec<SpellEffect>>(&effects_json).unwrap_or_default();
            let (kind, direct, per_tick, ticks, total) =
                classify_damage(&effects, &duration, &description);
            connection
                .execute(
                    "UPDATE spell_info SET damage_kind=?,direct_damage=?,damage_per_tick=?,
                     tick_count=?,total_dot_damage=? WHERE spell_name=? COLLATE NOCASE",
                    params![kind, direct, per_tick, ticks, total, name],
                )
                .map_err(|error| error.to_string())?;
        }
    }
    set_meta_on(connection, "combat_schema_version", "3")?;
    if meta(connection, "class_roster_version")?.as_deref() != Some(CLASS_ROSTER_VERSION) {
        connection
            .execute(
                "DELETE FROM spell_catalog_meta WHERE key='last_refresh_at'",
                [],
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn request_json(client: &Client, query: &[(&str, &str)]) -> Result<Value, reqwest::Error> {
    client
        .get(WIKI_API)
        .query(query)
        .send()?
        .error_for_status()?
        .json()
}

fn certificate_chain_error(error: &reqwest::Error) -> bool {
    let detail = format!("{error:?}");
    certificate_chain_detail(&detail)
}

fn certificate_chain_detail(detail: &str) -> bool {
    detail.contains("UnknownIssuer") || detail.contains("InvalidCertificate")
}

fn save_on(connection: &Connection, i: &SpellInfo) -> Result<(), String> {
    let classes_json =
        if meta(connection, "class_roster_version")?.as_deref() == Some(CLASS_ROSTER_VERSION) {
            connection
                .query_row(
                    "SELECT classes_json FROM spell_info WHERE spell_name=?1 COLLATE NOCASE",
                    [&i.spell_name],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|error| error.to_string())?
                .unwrap_or_else(|| "[]".to_string())
        } else {
            serde_json::to_string(&i.classes).map_err(|error| error.to_string())?
        };
    connection.execute(
        "INSERT INTO spell_info(
            spell_name,wiki_url,description,classes_json,effects_json,mana,skill,casting_time,
            recast_time,fizzle_time,resist,range_value,target_type,spell_type,duration,reagent,
            focus,where_to_obtain,cast_on_you,cast_on_other,wears_off,damage_kind,damage_per_tick,
            tick_count,tick_interval_seconds,total_dot_damage,direct_damage,fetched_at,icon_letter
         ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29)
         ON CONFLICT(spell_name) DO UPDATE SET
            wiki_url=excluded.wiki_url,description=excluded.description,classes_json=excluded.classes_json,
            effects_json=excluded.effects_json,mana=excluded.mana,skill=excluded.skill,
            casting_time=excluded.casting_time,recast_time=excluded.recast_time,
            fizzle_time=excluded.fizzle_time,resist=excluded.resist,range_value=excluded.range_value,
            target_type=excluded.target_type,spell_type=excluded.spell_type,duration=excluded.duration,
            reagent=excluded.reagent,focus=excluded.focus,where_to_obtain=excluded.where_to_obtain,
            cast_on_you=excluded.cast_on_you,cast_on_other=excluded.cast_on_other,
            wears_off=excluded.wears_off,damage_kind=excluded.damage_kind,
            damage_per_tick=excluded.damage_per_tick,tick_count=excluded.tick_count,
            tick_interval_seconds=excluded.tick_interval_seconds,total_dot_damage=excluded.total_dot_damage,
            direct_damage=excluded.direct_damage,fetched_at=excluded.fetched_at,
            icon_letter=excluded.icon_letter",
        params![
            i.spell_name,i.wiki_url,i.description,classes_json,
            serde_json::to_string(&i.effects).map_err(|e|e.to_string())?,i.mana,i.skill,i.casting_time,
            i.recast_time,i.fizzle_time,i.resist,i.range,i.target_type,i.spell_type,i.duration,
            i.reagent,i.focus,i.where_to_obtain,i.cast_on_you,i.cast_on_other,i.wears_off,
            i.damage_kind,i.damage_per_tick,i.tick_count,i.tick_interval_seconds,i.total_dot_damage,
            i.direct_damage,i.fetched_at,i.icon_letter
        ],
    ).map_err(|error| error.to_string())?;
    Ok(())
}
fn set_meta_on(connection: &Connection, key: &str, value: &str) -> Result<(), String> {
    connection.execute(
        "INSERT INTO spell_catalog_meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, value],
    ).map_err(|error| error.to_string())?;
    Ok(())
}

fn meta(connection: &Connection, key: &str) -> Result<Option<String>, String> {
    connection
        .query_row(
            "SELECT value FROM spell_catalog_meta WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| error.to_string())
}

fn meta_i64(connection: &Connection, key: &str) -> Result<i64, String> {
    Ok(meta(connection, key)?
        .and_then(|value| value.parse().ok())
        .unwrap_or(0))
}

fn connect(path: &Path) -> Result<Connection, String> {
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_FULL_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    c.busy_timeout(StdDuration::from_secs(10))
        .map_err(|e| e.to_string())?;
    Ok(c)
}

fn row_to_info(row: &rusqlite::Row<'_>) -> rusqlite::Result<SpellInfo> {
    let classes: String = row.get(3)?;
    let effects: String = row.get(4)?;
    Ok(SpellInfo {
        spell_name: row.get(0)?,
        wiki_url: row.get(1)?,
        description: row.get(2)?,
        icon_letter: row.get(28)?,
        classes: serde_json::from_str(&classes).unwrap_or_default(),
        effects: serde_json::from_str(&effects).unwrap_or_default(),
        mana: row.get(5)?,
        skill: row.get(6)?,
        casting_time: row.get(7)?,
        recast_time: row.get(8)?,
        fizzle_time: row.get(9)?,
        resist: row.get(10)?,
        range: row.get(11)?,
        target_type: row.get(12)?,
        spell_type: row.get(13)?,
        duration: row.get(14)?,
        reagent: row.get(15)?,
        focus: row.get(16)?,
        where_to_obtain: row.get(17)?,
        cast_on_you: row.get(18)?,
        cast_on_other: row.get(19)?,
        wears_off: row.get(20)?,
        damage_kind: row.get(21)?,
        direct_damage: row.get(26)?,
        damage_per_tick: row.get(22)?,
        tick_count: row.get(23)?,
        tick_interval_seconds: row.get(24)?,
        total_dot_damage: row.get(25)?,
        fetched_at: row.get(27)?,
        stale: false,
    })
}
fn fresh(info: &SpellInfo) -> bool {
    DateTime::parse_from_rfc3339(&info.fetched_at)
        .map(|d| d.with_timezone(&Utc) >= Utc::now() - Duration::days(30))
        .unwrap_or(false)
}

pub fn normalize_spell_name(value: &str) -> Option<String> {
    let prefix = Regex::new(r"(?i)^spell:\s*").unwrap();
    let name = prefix
        .replace(value.trim(), "")
        .replace(['`', '‘', '’', '´'], "'")
        .trim()
        .trim_end_matches('.')
        .trim()
        .to_string();
    (!name.is_empty()).then_some(name)
}

fn field<'a>(fields: &'a HashMap<String, String>, name: &str) -> &'a str {
    fields.get(name).map(String::as_str).unwrap_or("")
}

fn parse_seconds(value: &str) -> Option<f64> {
    let token = value.split_whitespace().next()?;
    token
        .trim_end_matches('s')
        .parse::<f64>()
        .ok()
        .filter(|seconds| *seconds >= 0.0)
}

fn clean(value: &str) -> String {
    let links = Regex::new(r"\[\[([^\]|]+)(?:\|\s*([^\]]+))?\]\]").unwrap();
    let markup = Regex::new(r"'{2,5}|<[^>]+>").unwrap();
    let whitespace = Regex::new(r"\s+").unwrap();
    let value = links.replace_all(value, |c: &regex::Captures<'_>| {
        c.get(2)
            .or_else(|| c.get(1))
            .map(|m| m.as_str().trim())
            .unwrap_or("")
            .to_string()
    });
    whitespace
        .replace_all(
            markup
                .replace_all(&value, "")
                .trim()
                .trim_start_matches('*')
                .trim(),
            " ",
        )
        .to_string()
}

fn replace_class_assignments(
    connection: &mut Connection,
    assignments: &HashMap<String, Vec<SpellClass>>,
) -> Result<(), String> {
    let spell_names = {
        let mut statement = connection
            .prepare("SELECT spell_name FROM spell_info")
            .map_err(|error| error.to_string())?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|error| error.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        rows
    };
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    for spell_name in spell_names {
        let mut classes = assignments
            .get(&spell_lookup_key(&spell_name))
            .cloned()
            .unwrap_or_default();
        classes.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then(left.level.cmp(&right.level))
        });
        transaction
            .execute(
                "UPDATE spell_info SET classes_json=?1 WHERE spell_name=?2 COLLATE NOCASE",
                params![
                    serde_json::to_string(&classes).map_err(|error| error.to_string())?,
                    spell_name
                ],
            )
            .map_err(|error| error.to_string())?;
    }
    transaction.commit().map_err(|error| error.to_string())
}
fn spell_lookup_key(value: &str) -> String {
    normalize_spell_name(value)
        .unwrap_or_else(|| value.trim().to_string())
        .to_lowercase()
}

fn parse_class_spell_rows(text: &str) -> Vec<(String, u32)> {
    let heading = Regex::new(r"(?i)^={2,3}\s*level\s+(\d+)\s*={2,3}\s*$").unwrap();
    let row_start =
        Regex::new(r"(?i)^\s*\{\{\s*(?:template\s*:\s*)?(?:spellrow|radspellrow2?|songrow)\b")
            .unwrap();
    let name_field = Regex::new(r"(?i)^\s*\|\s*name\s*=\s*(.*?)\s*$").unwrap();
    let level_field = Regex::new(r"(?i)^\s*\|\s*level\s*=\s*(\d+)\s*$").unwrap();
    let inline_name = Regex::new(r"(?i)\|\s*name\s*=\s*([^|}\r\n]+)").unwrap();
    let inline_level = Regex::new(r"(?i)\|\s*level\s*=\s*(\d+)").unwrap();
    let mut current_level = None;
    let mut in_row = false;
    let mut row_name: Option<String> = None;
    let mut row_level = None;
    let mut rows = Vec::new();

    let finish_row = |rows: &mut Vec<(String, u32)>,
                      name: &mut Option<String>,
                      level: &mut Option<u32>,
                      fallback: Option<u32>| {
        if let (Some(name), Some(level)) = (name.take(), level.take().or(fallback)) {
            let cleaned = clean(&name);
            if !cleaned.is_empty() {
                rows.push((cleaned, level));
            }
        } else {
            *name = None;
            *level = None;
        }
    };

    for line in text.lines() {
        if let Some(capture) = heading.captures(line.trim()) {
            current_level = capture[1].parse().ok();
        }
        if row_start.is_match(line) {
            if in_row {
                finish_row(&mut rows, &mut row_name, &mut row_level, current_level);
            }
            in_row = true;
            if let Some(capture) = inline_name.captures(line) {
                row_name = Some(capture[1].trim().to_string());
            }
            if let Some(capture) = inline_level.captures(line) {
                row_level = capture[1].parse().ok();
            }
        }
        if !in_row {
            continue;
        }
        if let Some(capture) = name_field.captures(line) {
            row_name = Some(capture[1].trim().to_string());
        }
        if let Some(capture) = level_field.captures(line) {
            row_level = capture[1].parse().ok();
        }
        if line.trim_end().ends_with("}}") {
            finish_row(&mut rows, &mut row_name, &mut row_level, current_level);
            in_row = false;
        }
    }
    if in_row {
        finish_row(&mut rows, &mut row_name, &mut row_level, current_level);
    }
    rows
}
fn parse_spell_template(title: &str, text: &str) -> Result<SpellInfo, String> {
    let fields = parse_fields(text);
    if fields.is_empty() {
        return Err(format!(
            "{title} is not a recognized Project 1999 spell page"
        ));
    }
    let class_re = Regex::new(r"(?m)\[\[([^\]|]+)(?:\|[^\]]+)?\]\]\s*-\s*Level\s*(\d+)").unwrap();
    let classes = class_re
        .captures_iter(field(&fields, "classes"))
        .filter_map(|c| {
            Some(SpellClass {
                name: c[1].trim().into(),
                level: c[2].parse().ok()?,
            })
        })
        .collect();
    let effect_re =
        Regex::new(r"(?i)\{\{\s*SpellSlotRow\s*\|\s*(\d+)\s*\|\s*(.*?)\s*\}\}").unwrap();
    let effects: Vec<SpellEffect> = effect_re
        .captures_iter(field(&fields, "slots"))
        .filter_map(|c| {
            Some(SpellEffect {
                slot: c[1].parse().ok()?,
                description: clean(&c[2]),
            })
        })
        .collect();
    let other = field(&fields, "other");
    let extra = |label: &str| {
        Regex::new(&format!(r"(?im)^\s*\*?\s*'{{0,5}}{label}:'{{0,5}}\s*(.+)$"))
            .unwrap()
            .captures(other)
            .map(|c| clean(&c[1]))
            .unwrap_or_default()
    };
    let cast_on_you = clean(field(&fields, "msg_cast_on_you"));
    let cast_on_other = clean(field(&fields, "msg_cast_on_other"));
    let wears_off = clean(field(&fields, "msg_wears_off"));
    let duration = clean(field(&fields, "duration"));
    let description = clean(field(&fields, "description"));
    let (damage_kind, direct_damage, damage_per_tick, tick_count, total_dot_damage) =
        classify_damage(&effects, &duration, &description);
    let canonical = clean(field(&fields, "spellname"));
    let name = if canonical.is_empty() {
        title.into()
    } else {
        canonical
    };
    Ok(SpellInfo {
        wiki_url: format!("https://wiki.project1999.com/{}", name.replace(' ', "_")),
        spell_name: name,
        description,
        icon_letter: clean(field(&fields, "spellicon")).to_ascii_uppercase(),
        classes,
        effects,
        mana: clean(field(&fields, "mana")),
        skill: clean(field(&fields, "skill")),
        casting_time: clean(field(&fields, "casting_time")),
        recast_time: clean(field(&fields, "recast_time")),
        fizzle_time: clean(field(&fields, "fizzle_time")),
        resist: clean(field(&fields, "resist")),
        range: clean(field(&fields, "range")),
        target_type: clean(field(&fields, "target_type")),
        spell_type: clean(field(&fields, "spell_type")),
        duration,
        reagent: extra("Reagent"),
        focus: extra("Focus"),
        where_to_obtain: clean(field(&fields, "where_to_obtain")),
        cast_on_you,
        cast_on_other,
        wears_off,
        damage_kind,
        direct_damage,
        damage_per_tick,
        tick_count,
        tick_interval_seconds: 6,
        total_dot_damage,
        fetched_at: Utc::now().to_rfc3339(),
        stale: false,
    })
}

fn classify_damage(
    effects: &[SpellEffect],
    duration: &str,
    description: &str,
) -> (String, Option<u64>, Option<u64>, Option<u32>, Option<u64>) {
    let dot_pattern = Regex::new(
        r"(?i)decrease hitpoints.*?by\s+(?:\d+\s*\([^)]*\)\s+to\s+)?(?<damage>\d+).*?per tick",
    )
    .expect("valid dot effect regex");
    let direct_pattern = Regex::new(
        r"(?i)(?:decrease hitpoints.*?by\s+(?:\d+\s*\([^)]*\)\s+to\s+)?|decrease hp when cast by\s+)(?<damage>\d+)",
    )
    .expect("valid direct effect regex");
    let mut direct_damage = effects.iter().find_map(|effect| {
        let lower = effect.description.to_ascii_lowercase();
        if (!lower.contains("decrease hitpoints") && !lower.contains("decrease hp when cast by"))
            || lower.contains("per tick")
        {
            return None;
        }
        direct_pattern.captures(&effect.description)?["damage"]
            .parse::<u64>()
            .ok()
    });
    // Some older wiki pages have no structured slots. Use a deliberately narrow fallback:
    // a numeric damage statement with no tick cadence or reactive-damage language.
    if direct_damage.is_none() && effects.is_empty() {
        let lower = description.to_ascii_lowercase();
        if ![
            "every",
            "per tick",
            " ticks",
            "anything that strikes",
            "absorb damage",
        ]
        .iter()
        .any(|phrase| lower.contains(phrase))
        {
            let description_damage = Regex::new(
                r"(?i)(?:caus(?:e|es|ing)|do(?:es|ing)|inflicts?|burns).*?(?:between\s+)?(?:\d+\s+(?:and|to|-)\s+)?(?<damage>\d+)\s+damage",
            )
            .expect("valid legacy damage description regex");
            direct_damage = description_damage
                .captures(description)
                .and_then(|capture| capture["damage"].parse::<u64>().ok());
        }
    }
    let has_direct = direct_damage.is_some();
    let damage_per_tick = effects.iter().find_map(|effect| {
        dot_pattern.captures(&effect.description)?["damage"]
            .parse::<u64>()
            .ok()
    });
    let tick_count = Regex::new(r"(?i)(?<ticks>\d+)\s*ticks?")
        .expect("valid duration regex")
        .captures(duration)
        .and_then(|capture| capture["ticks"].parse::<u32>().ok());
    let damage_kind = match (damage_per_tick.is_some(), has_direct) {
        (true, true) => "hybrid",
        (true, false) => "dot",
        (false, true) => "direct",
        (false, false) => "non_damage",
    }
    .to_owned();
    let total = damage_per_tick
        .zip(tick_count)
        .map(|(damage, ticks)| damage * u64::from(ticks));
    (
        damage_kind,
        direct_damage,
        damage_per_tick,
        tick_count,
        total,
    )
}

fn parse_fields(text: &str) -> HashMap<String, String> {
    let start = Regex::new(r"^\|\s*([a-z_]+)\s*=\s*(.*)$").unwrap();
    let mut fields = HashMap::new();
    let mut current: Option<(String, String)> = None;
    for line in text.lines() {
        if let Some(capture) = start.captures(line) {
            if let Some((name, value)) = current.take() {
                fields.insert(name, value.trim().to_string());
            }
            current = Some((capture[1].to_string(), capture[2].to_string()));
        } else if let Some((_, value)) = current.as_mut() {
            if line.trim() != "}}" {
                value.push('\n');
                value.push_str(line);
            }
        }
    }
    if let Some((name, value)) = current {
        fields.insert(name, value.trim().to_string());
    }
    fields
}

#[cfg(test)]
mod tests {
    use super::*;
    const SERVANT: &str = r#"{{Spellpage|
| spellname = Servant of Bones
| spellicon = G
| description = Animates an undead servant. Consumes bone chips when cast.
| classes = * [[Necromancer]] - Level 56
| slots = {{SpellSlotRow | 1 | Summon Skeleton Pet: skel_pet_44_ }}
| skill = [[Skill Conjuration | Conjuration]]
| mana = 525
| range =
| casting_time = 15.00
| fizzle_time = 2.25
| recast_time = 2.25
| duration = Instant
| target_type = Self
| spell_type = Beneficial
| resist = Unresistable
| other =
* '''Reagent:''' [[Bone Chips]] x2
* '''Focus:''' [[Encyclopedia Necrotheurgia]]
| where_to_obtain = * Kunark Level 50+ Mob Drop
}}"#;
    #[test]
    fn parses_spell_template() {
        let s = parse_spell_template("Servant of Bones", SERVANT).unwrap();
        assert_eq!(
            s.classes,
            vec![SpellClass {
                name: "Necromancer".into(),
                level: 56
            }]
        );
        assert_eq!(
            s.effects[0].description,
            "Summon Skeleton Pet: skel_pet_44_"
        );
        assert_eq!(s.skill, "Conjuration");
        assert_eq!(s.icon_letter, "G");
        assert_eq!(s.reagent, "Bone Chips x2");
    }
    #[test]
    fn parses_all_supported_class_page_row_formats() {
        let page = r#"
==Level 9==
{{SpellRow
|name=Siphon Strength
|description=Transfer strength.
}}
{{RadSpellRow
|name=Disease Cloud
|description=Damage over time.
}}
{{RadSpellRow2
|name=[[Burst of Flame]]
|description=Direct damage.
}}
{{SpellRow|name=Courage|description=HP and AC buff.|mana=12}}
{{Template:SongRow
|name=Chant of Battle
|level=1
|description=Party buff.
}}"#;
        assert_eq!(
            parse_class_spell_rows(page),
            vec![
                ("Siphon Strength".to_string(), 9),
                ("Disease Cloud".to_string(), 9),
                ("Burst of Flame".to_string(), 9),
                ("Courage".to_string(), 9),
                ("Chant of Battle".to_string(), 1),
            ]
        );
    }

    #[test]
    fn authoritative_class_roster_removes_recourses_and_survives_spell_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = SpellCatalog::open(directory.path().join("spell-info.db")).unwrap();
        let recourse = r#"{{Spellpage|
| spellname = Siphon Strength Recourse
| classes = * [[Shadow Knight]] - Level 39
| description = Internal buff component.
}}"#;
        let castable = r#"{{Spellpage|
| spellname = Siphon Strength
| classes = * [[Shadow Knight]] - Level 9
| description = Player-cast strength siphon.
}}"#;
        catalog
            .save(&parse_spell_template("Siphon Strength Recourse", recourse).unwrap())
            .unwrap();
        catalog
            .save(&parse_spell_template("Siphon Strength", castable).unwrap())
            .unwrap();

        let mut assignments = HashMap::new();
        assignments.insert(
            spell_lookup_key("Siphon Strength"),
            vec![SpellClass {
                name: "Shadow Knight".to_string(),
                level: 9,
            }],
        );
        let mut connection = connect(&catalog.path).unwrap();
        replace_class_assignments(&mut connection, &assignments).unwrap();
        set_meta_on(&connection, "class_roster_version", CLASS_ROSTER_VERSION).unwrap();
        drop(connection);

        assert!(catalog
            .read_cached("Siphon Strength Recourse")
            .unwrap()
            .unwrap()
            .classes
            .is_empty());
        assert_eq!(
            catalog
                .read_cached("Siphon Strength")
                .unwrap()
                .unwrap()
                .classes,
            assignments[&spell_lookup_key("Siphon Strength")]
        );

        catalog
            .save(&parse_spell_template("Siphon Strength Recourse", recourse).unwrap())
            .unwrap();
        assert!(catalog
            .read_cached("Siphon Strength Recourse")
            .unwrap()
            .unwrap()
            .classes
            .is_empty());
    }
    #[test]
    fn normalizes_scroll_name() {
        assert_eq!(
            normalize_spell_name(" Spell: Servant of Bones. ").as_deref(),
            Some("Servant of Bones")
        );
        assert_eq!(
            normalize_spell_name("Spell: Atol`s Spectral Shackles").as_deref(),
            Some("Atol's Spectral Shackles")
        );
        assert_eq!(
            normalize_spell_name("Spell: Atol’s Spectral Shackles").as_deref(),
            Some("Atol's Spectral Shackles")
        );
    }
    #[test]
    fn recognizes_the_p99_unknown_issuer_failure_for_scoped_retry() {
        let error = Client::builder()
            .timeout(StdDuration::from_millis(1))
            .build()
            .unwrap()
            .get("https://127.0.0.1:1")
            .send()
            .unwrap_err();
        assert!(!certificate_chain_error(&error));
        assert!(certificate_chain_detail(
            "InvalidCertificate(UnknownIssuer)"
        ));
    }
    #[test]
    fn separate_catalog_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let c = SpellCatalog::open(d.path().join("spell-info.db")).unwrap();
        let s = parse_spell_template("Servant of Bones", SERVANT).unwrap();
        c.save(&s).unwrap();
        let cached = c.read_cached("servant of bones").unwrap().unwrap();
        assert_eq!(cached.classes[0].level, 56);
        assert_eq!(cached.icon_letter, "G");
    }

    #[test]
    fn existing_catalog_adds_icon_letter_and_requests_a_refresh() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("spell-info.db");
        let legacy_schema = SCHEMA.replace(", icon_letter TEXT NOT NULL DEFAULT ''", "");
        let connection = connect(&path).unwrap();
        connection.execute_batch(&legacy_schema).unwrap();
        connection
            .execute(
                "INSERT INTO spell_catalog_meta(key,value) VALUES('last_refresh_at','2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        drop(connection);

        SpellCatalog::open(&path).unwrap();
        let connection = connect(&path).unwrap();
        let icon_columns: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('spell_info') WHERE name='icon_letter'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(icon_columns, 1);
        assert_eq!(meta(&connection, "last_refresh_at").unwrap(), None);
    }
    #[test]
    fn classifies_dawncall_and_preserves_cast_message() {
        let dawncall = r#"{{Spellpage|
| spellname = Dawncall
| description = Calls down the light of dawn.
| slots = {{SpellSlotRow | 1 | Decrease Hitpoints by 125 per tick }}
| duration = 6 ticks
| msg_cast_on_you = You stagger as the light of dawn washes over you.
| msg_cast_on_other = Someone staggers as the light of dawn washes over it.
| msg_wears_off = The light of dawn fades.
}}"#;
        let spell = parse_spell_template("Dawncall", dawncall).unwrap();
        assert_eq!(spell.damage_kind, "dot");
        assert_eq!(spell.damage_per_tick, Some(125));
        assert_eq!(spell.tick_count, Some(6));
        assert_eq!(spell.total_dot_damage, Some(750));
        assert_eq!(
            spell.cast_on_other,
            "Someone staggers as the light of dawn washes over it."
        );
    }

    #[test]
    fn classifies_legacy_direct_damage_without_mistaking_reactive_buffs() {
        let bone_melt = r#"{{Spellpage|
| spellname = Bone Melt
| description = Your target transforms into a skeleton, causing 75 damage.
| slots = {{SpellSlotRow | 1 | Decrease HP when cast by 75 }}
| duration = Instant
}}"#;
        let legacy_nuke = r#"{{Spellpage|
| spellname = Firestrike
| description = Ignites your target's skin, doing between 282 and 302 damage.
| duration = Instant
}}"#;
        let reactive_buff = r#"{{Spellpage|
| spellname = Shield of Thistles
| description = Surrounds your target in a shield of thistles that cause damage to anything that strikes them.
| duration = 5 ticks
}}"#;
        let bone_melt = parse_spell_template("Bone Melt", bone_melt).unwrap();
        let legacy_nuke = parse_spell_template("Firestrike", legacy_nuke).unwrap();
        let reactive_buff = parse_spell_template("Shield of Thistles", reactive_buff).unwrap();
        assert_eq!(
            (bone_melt.damage_kind.as_str(), bone_melt.direct_damage),
            ("direct", Some(75))
        );
        assert_eq!(
            (legacy_nuke.damage_kind.as_str(), legacy_nuke.direct_damage),
            ("direct", Some(302))
        );
        assert_eq!(
            (
                reactive_buff.damage_kind.as_str(),
                reactive_buff.direct_damage
            ),
            ("non_damage", None)
        );
    }
    #[test]
    fn combat_profiles_include_seeded_item_click_source_rules() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = SpellCatalog::open(directory.path().join("spell-info.db")).unwrap();
        let curse = r#"{{Spellpage|
| slots = {{SpellSlotRow | 6 | Decrease Hitpoints by 11 to 179 per tick }}
| duration = 15 ticks
| casting_time = 0.00
| msg_cast_on_other = Someone is consumed by the raging spirits of the land.
}}"#;
        catalog
            .save(&parse_spell_template("Curse of the Spirits", curse).unwrap())
            .unwrap();

        let profile = catalog
            .combat_profiles()
            .unwrap()
            .into_iter()
            .find(|profile| profile.spell_name == "Curse of the Spirits")
            .unwrap();
        assert_eq!(
            profile.observed_source_kind.as_deref(),
            Some("item_click_only")
        );
        assert_eq!(
            profile.observed_source_name.as_deref(),
            Some("Spear of Fate")
        );
    }

    #[test]
    fn combat_profiles_include_tranquil_staff_proc_despite_non_damage_wiki_data() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = SpellCatalog::open(directory.path().join("spell-info.db")).unwrap();
        let one_hundred_blows = r#"{{Spellpage|
| slots = {{SpellSlotRow | 1 | Stun (1.00 sec) }}
| duration = Instant
| msg_cast_on_other = Someone begins to spin from one hundred blows.
}}"#;
        catalog
            .save(&parse_spell_template("One Hundred Blows", one_hundred_blows).unwrap())
            .unwrap();

        let profile = catalog
            .combat_profiles()
            .unwrap()
            .into_iter()
            .find(|profile| profile.spell_name == "One Hundred Blows")
            .unwrap();
        assert_eq!(profile.damage_kind, "non_damage");
        assert_eq!(profile.direct_damage, None);
        assert_eq!(profile.observed_source_kind.as_deref(), Some("proc_only"));
        assert_eq!(
            profile.observed_source_name.as_deref(),
            Some("Tranquil Staff")
        );
    }

    #[test]
    fn dot_profiles_exclude_direct_damage_and_buff_spells() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = SpellCatalog::open(directory.path().join("spell-info.db")).unwrap();
        for (name, template) in [
            (
                "Catalog Dot",
                r#"{{Spellpage|
| slots = {{SpellSlotRow | 1 | Decrease Hitpoints by 25 per tick }}
| duration = 4 ticks
| casting_time = 3.00
| msg_cast_on_other = Someone begins to smolder.
}}"#,
            ),
            (
                "Catalog Direct",
                r#"{{Spellpage|
| slots = {{SpellSlotRow | 1 | Decrease Hitpoints by 300 }}
| duration = Instant
| casting_time = 2.50
| msg_cast_on_other = Someone is struck by force.
}}"#,
            ),
            (
                "Catalog Buff",
                r#"{{Spellpage|
| slots = {{SpellSlotRow | 1 | Increase Strength by 20 }}
| duration = 10 minutes
| msg_cast_on_other = Someone looks stronger.
}}"#,
            ),
        ] {
            catalog
                .save(&parse_spell_template(name, template).unwrap())
                .unwrap();
        }

        let profiles = catalog.dot_profiles().unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].spell_name, "Catalog Dot");
        assert_eq!(profiles[0].damage_per_tick, 25);
        assert_eq!(profiles[0].tick_count, 4);
        let combat = catalog.combat_profiles().unwrap();
        assert_eq!(combat.len(), 2);
        let direct = combat
            .iter()
            .find(|profile| profile.spell_name == "Catalog Direct")
            .unwrap();
        assert_eq!(direct.damage_kind, "direct");
        assert_eq!(direct.direct_damage, Some(300));
        assert_eq!(direct.damage_per_tick, None);
        assert_eq!(direct.casting_time_seconds, Some(2.5));
        let dot = combat
            .iter()
            .find(|profile| profile.spell_name == "Catalog Dot")
            .unwrap();
        assert_eq!(dot.direct_damage, None);
        assert_eq!(dot.damage_per_tick, Some(25));
    }

    #[test]
    #[ignore = "requires public Project 1999 wiki access"]
    fn downloads_the_complete_spell_category_in_batches() {
        let directory = tempfile::tempdir().unwrap();
        let catalog = SpellCatalog::open(directory.path().join("spell-info.db")).unwrap();
        catalog.refresh_all().unwrap();
        let status = catalog.status().unwrap();
        assert!(status.processed > 1_400, "processed {}", status.processed);
        assert!(
            status.cached_count > 1_300,
            "cached {}",
            status.cached_count
        );
        assert!(status.last_refresh_at.is_some());
        let recourse = catalog.get("Siphon Strength Recourse").unwrap();
        assert!(recourse.classes.is_empty());
        let siphon = catalog.get("Siphon Strength").unwrap();
        assert!(siphon
            .classes
            .iter()
            .any(|entry| entry.name == "Shadow Knight" && entry.level == 9));
        assert!(
            meta(&connect(&catalog.path).unwrap(), "class_roster_version")
                .unwrap()
                .is_some_and(|version| version == CLASS_ROSTER_VERSION)
        );
    }
}
