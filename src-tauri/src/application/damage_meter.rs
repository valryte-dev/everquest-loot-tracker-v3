//! Compact, encounter-scoped live meter read model. Historical detail continues
//! to expose the original individual events and their evidence.
use crate::infrastructure::database::Database;
use rusqlite::params;
use serde::Serialize;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeterDamageBucket {
    happened_at: String,
    attacker: String,
    damage: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeterDirectSpellTotal {
    attacker: String,
    count: u64,
    damage: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DamageMeterSnapshot {
    pub(super) timeline: Vec<MeterDamageBucket>,
    pub(super) direct_spells: Vec<MeterDirectSpellTotal>,
}

pub fn load_momentum(database: &Database, id: i64) -> Result<Vec<MeterDamageBucket>, String> {
    let connection = database.connect().map_err(|error| error.to_string())?;
    let mut statement = connection.prepare(
        "SELECT e.happened_at,COALESCE(e.attacker_name,f.character_name,'Unknown'),SUM(e.damage)
         FROM damage_events e JOIN damage_encounters f ON f.id=e.encounter_id
         WHERE e.encounter_id=? AND e.happened_at>=datetime(f.last_damage_at,'-35 seconds')
         GROUP BY e.happened_at,COALESCE(e.attacker_name,f.character_name,'Unknown') COLLATE NOCASE
         ORDER BY e.happened_at"
    ).map_err(|error|error.to_string())?;
    let rows = statement
        .query_map([id], |row| {
            Ok(MeterDamageBucket {
                happened_at: row.get(0)?,
                attacker: row.get(1)?,
                damage: row.get(2)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

pub fn load(
    database: &Database,
    id: i64,
    names: Vec<String>,
) -> Result<DamageMeterSnapshot, String> {
    if names.len() > 6 || names.iter().any(|name| name.is_empty() || name.len() > 256) {
        return Err("Choose at most six valid chart fighters".into());
    }
    let names = names
        .into_iter()
        .map(|name| name.to_lowercase())
        .collect::<Vec<_>>();
    let names_json = serde_json::to_string(&names).map_err(|error| error.to_string())?;
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let timeline = {
        let mut statement = transaction.prepare(
            "SELECT e.happened_at,COALESCE(e.attacker_name,f.character_name,'Unknown'),SUM(e.damage)
             FROM damage_events e JOIN damage_encounters f ON f.id=e.encounter_id
             WHERE e.encounter_id=?1 AND LOWER(COALESCE(e.attacker_name,f.character_name,'Unknown')) IN (SELECT value FROM json_each(?2))
             GROUP BY e.happened_at,COALESCE(e.attacker_name,f.character_name,'Unknown') COLLATE NOCASE
             ORDER BY e.happened_at"
        ).map_err(|error| error.to_string())?;
        let rows = statement
            .query_map(params![id, names_json], |row| {
                Ok(MeterDamageBucket {
                    happened_at: row.get(0)?,
                    attacker: row.get(1)?,
                    damage: row.get(2)?,
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    let direct_spells = {
        let mut statement = transaction.prepare(
            "SELECT COALESCE(e.attacker_name,f.character_name,'Unknown'),COUNT(*),SUM(e.damage)
             FROM damage_events e JOIN damage_encounters f ON f.id=e.encounter_id
             WHERE e.encounter_id=?1 AND e.damage_type='spell' AND e.source_file NOT LIKE 'dot://%' AND e.source_file NOT LIKE 'proc://%'
               AND e.id NOT IN (SELECT damage_event_id FROM proc_occurrences WHERE encounter_id=?1 AND damage_event_id IS NOT NULL)
             GROUP BY TRIM(COALESCE(e.attacker_name,f.character_name,'Unknown')) COLLATE NOCASE"
        ).map_err(|error|error.to_string())?;
        let rows = statement
            .query_map([id], |row| {
                Ok(MeterDirectSpellTotal {
                    attacker: row.get(0)?,
                    count: row.get(1)?,
                    damage: row.get(2)?,
                })
            })
            .map_err(|error| error.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?
    };
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(DamageMeterSnapshot {
        timeline,
        direct_spells,
    })
}
