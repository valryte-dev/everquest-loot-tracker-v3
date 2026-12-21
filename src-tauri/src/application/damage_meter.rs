//! Compact, encounter-scoped live meter read model. Historical detail continues
//! to expose the original individual events and their evidence.
use crate::infrastructure::database::Database;
use chrono::NaiveDateTime;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};

const CUMULATIVE_POINTS: usize = 90;
// 120 visible seconds plus the preceding 29 seconds of the 30s window.
const ROLLING_LOOKBACK: u64 = 149;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MomentumDamageBucket {
    happened_at: String,
    group_damage: u64,
    personal_damage: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeterSecondDamageBucket {
    second: u64,
    attacker: String,
    damage: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MeterTrendPoint {
    second: u64,
    totals: BTreeMap<String, u64>,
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
    pub(super) timeline: Vec<MeterSecondDamageBucket>,
    pub(super) cumulative: Vec<MeterTrendPoint>,
    pub(super) direct_spells: Vec<MeterDirectSpellTotal>,
}

pub fn load_momentum(database: &Database, id: i64) -> Result<Vec<MomentumDamageBucket>, String> {
    let _chart_read = database.begin_chart_read();
    let connection = database.connect().map_err(|error| error.to_string())?;
    let mut statement = connection.prepare(
        "SELECT e.happened_at,SUM(e.damage),
                SUM(CASE WHEN COALESCE(e.attacker_name,f.character_name,'Unknown')=f.character_name COLLATE NOCASE THEN e.damage ELSE 0 END)
         FROM damage_encounters f CROSS JOIN damage_events e INDEXED BY idx_damage_events_encounter_time
         WHERE f.id=? AND e.encounter_id=f.id AND e.happened_at>=datetime(f.last_damage_at,'-35 seconds')
         GROUP BY e.happened_at ORDER BY e.happened_at"
    ).map_err(|error|error.to_string())?;
    let rows = statement
        .query_map([id], |row| {
            Ok(MomentumDamageBucket {
                happened_at: row.get(0)?,
                group_damage: row.get(1)?,
                personal_damage: row.get(2)?,
            })
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

fn parse_log_time(value: &str) -> Result<NaiveDateTime, String> {
    NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S%.f"))
        .map_err(|error| error.to_string())
}

fn relative_second(value: &str, start: NaiveDateTime) -> Result<u64, String> {
    Ok(parse_log_time(value)?
        .signed_duration_since(start)
        .num_seconds()
        .max(0) as u64)
}

// The existing encounter/attacker/time index can seek to each of at most six
// selected fighters without visiting the other raid participants' rows.
const FIGHTER_BUCKETS_SQL: &str = "SELECT happened_at,SUM(damage)
    FROM damage_events INDEXED BY idx_damage_events_encounter_attacker
    WHERE encounter_id=?1 AND attacker_name=?2 COLLATE NOCASE
    GROUP BY happened_at ORDER BY happened_at";
const LEGACY_BUCKETS_SQL: &str = "SELECT happened_at,SUM(damage)
    FROM damage_events INDEXED BY idx_damage_events_encounter_attacker
    WHERE encounter_id=?1 AND attacker_name IS NULL
    GROUP BY happened_at ORDER BY happened_at";

fn sample_trend(
    buckets: &BTreeMap<u64, [u64; 6]>,
    names: &[String],
    rolling_start: u64,
) -> (Vec<MeterTrendPoint>, Vec<MeterSecondDamageBucket>) {
    if buckets.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let count = buckets.len() + usize::from(!buckets.contains_key(&0));
    // Match the previous equally spaced sampling by occupied second, not by
    // individual damage event or by elapsed time. Preserve both endpoints.
    let sample_count = count.min(CUMULATIVE_POINTS);
    let sample_indices = (0..sample_count)
        .map(|index| {
            if sample_count == 1 {
                0
            } else {
                (index * (count - 1) + (sample_count - 1) / 2) / (sample_count - 1)
            }
        })
        .collect::<Vec<_>>();
    let mut cumulative = Vec::with_capacity(sample_count);
    let mut recent = Vec::new();
    let mut totals = [0_u64; 6];
    let mut next_sample = 0;
    let initial = (0, [0_u64; 6]);
    let include_initial = !buckets.contains_key(&0);
    for (index, (second, damage)) in include_initial
        .then_some((&initial.0, &initial.1))
        .into_iter()
        .chain(buckets.iter())
        .enumerate()
    {
        for (offset, name) in names.iter().enumerate() {
            totals[offset] += damage[offset];
            if *second >= rolling_start && damage[offset] > 0 {
                recent.push(MeterSecondDamageBucket {
                    second: *second,
                    attacker: name.clone(),
                    damage: damage[offset],
                });
            }
        }
        if sample_indices.get(next_sample) == Some(&index) {
            cumulative.push(MeterTrendPoint {
                second: *second,
                totals: names
                    .iter()
                    .enumerate()
                    .map(|(offset, name)| (name.clone(), totals[offset]))
                    .collect(),
            });
            next_sample += 1;
        }
    }
    (cumulative, recent)
}

pub fn load(
    database: &Database,
    id: i64,
    names: Vec<String>,
) -> Result<DamageMeterSnapshot, String> {
    let _chart_read = database.begin_chart_read();
    if names.len() > 6 || names.iter().any(|name| name.is_empty() || name.len() > 256) {
        return Err("Choose at most six valid chart fighters".into());
    }
    let mut seen = HashSet::new();
    let names = names
        .into_iter()
        .filter(|name| seen.insert(name.to_lowercase()))
        .collect::<Vec<_>>();
    let mut connection = database.connect().map_err(|error| error.to_string())?;
    let transaction = connection
        .transaction()
        .map_err(|error| error.to_string())?;
    let encounter = transaction
        .query_row(
            "SELECT character_name,started_at,last_damage_at FROM damage_encounters WHERE id=?",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|error| error.to_string())?;
    let (cumulative, timeline) = if let Some((character, started, last)) = encounter {
        let start = parse_log_time(&started)?;
        let mut buckets = BTreeMap::<u64, [u64; 6]>::new();
        let mut statement = transaction
            .prepare(FIGHTER_BUCKETS_SQL)
            .map_err(|error| error.to_string())?;
        for (index, name) in names.iter().enumerate() {
            let mut rows = statement
                .query(params![id, name])
                .map_err(|error| error.to_string())?;
            while let Some(row) = rows.next().map_err(|error| error.to_string())? {
                let at: String = row.get(0).map_err(|error| error.to_string())?;
                buckets.entry(relative_second(&at, start)?).or_default()[index] +=
                    row.get::<_, u64>(1).map_err(|error| error.to_string())?;
            }
        }
        // Retain the legacy NULL-attacker fallback without scanning all fighters.
        if let Some(index) = names
            .iter()
            .position(|name| name.eq_ignore_ascii_case(&character))
        {
            let mut statement = transaction
                .prepare(LEGACY_BUCKETS_SQL)
                .map_err(|error| error.to_string())?;
            let mut rows = statement.query([id]).map_err(|error| error.to_string())?;
            while let Some(row) = rows.next().map_err(|error| error.to_string())? {
                let at: String = row.get(0).map_err(|error| error.to_string())?;
                buckets.entry(relative_second(&at, start)?).or_default()[index] +=
                    row.get::<_, u64>(1).map_err(|error| error.to_string())?;
            }
        }
        let last_second = relative_second(&last, start)?.max(
            buckets
                .last_key_value()
                .map(|(second, _)| *second)
                .unwrap_or(0),
        );
        sample_trend(
            &buckets,
            &names,
            last_second.saturating_sub(ROLLING_LOOKBACK),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let direct_spells = load_direct_spells(&transaction, id)?;
    transaction.commit().map_err(|error| error.to_string())?;
    Ok(DamageMeterSnapshot {
        timeline,
        cumulative,
        direct_spells,
    })
}

fn load_direct_spells(
    connection: &Connection,
    id: i64,
) -> Result<Vec<MeterDirectSpellTotal>, String> {
    let mut statement = connection.prepare(
            "SELECT COALESCE(e.attacker_name,f.character_name,'Unknown'),COUNT(*),SUM(e.damage)
             FROM damage_events e INDEXED BY idx_damage_events_meter_direct_spell JOIN damage_encounters f ON f.id=e.encounter_id
             WHERE e.encounter_id=?1 AND e.damage_type='spell' AND lower(substr(e.source_file,1,6))<>'dot://' AND lower(substr(e.source_file,1,7))<>'proc://'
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
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    fn seed_raid(database: &Database, seconds: u64, burst_hits: u64) -> i64 {
        let mut db = database.connect().unwrap();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO damage_encounters(character_name,mob_name,started_at,last_damage_at,source_file,first_source_offset,last_source_offset,outcome) VALUES('Fighter000','Raid guardian','2026-09-05 10:00:00',datetime('2026-09-05 10:00:00',?1||' seconds'),'fixture',0,?2,'slain')",params![seconds-1,seconds*200+burst_hits]).unwrap();
        let id = tx.last_insert_rowid();
        tx.execute("WITH RECURSIVE f(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM f WHERE n<199), s(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM s WHERE n+1<?1)
          INSERT INTO damage_events(encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,attacker_name)
          SELECT ?2,datetime('2026-09-05 10:00:00',s.n||' seconds'),CASE WHEN f.n%10=0 THEN 'spell' ELSE 'melee' END,CASE WHEN f.n%10=0 THEN 'Smite' ELSE 'crush' END,10+f.n,'fixture','fixture',s.n*200+f.n,printf('Fighter%03d',f.n) FROM s CROSS JOIN f",params![seconds,id]).unwrap();
        if burst_hits > 0 {
            tx.execute("WITH RECURSIVE b(n) AS (SELECT 0 UNION ALL SELECT n+1 FROM b WHERE n+1<?1)
               INSERT INTO damage_events(encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,attacker_name)
               SELECT ?2,datetime('2026-09-05 10:00:00',(?3-30+n*30/?1)||' seconds'),'melee','crush',15,'fixture','fixture',?3*200+n,printf('Fighter%03d',n%200) FROM b",params![burst_hits,id,seconds]).unwrap();
        }
        // Older imports may have a NULL attacker; the established fallback is
        // the observer. Also test mixed-case identity through the same index.
        tx.execute("INSERT INTO damage_events(encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,attacker_name) VALUES(?1,'2026-09-05 10:00:00','melee','crush',17,'fixture','fixture',?2,NULL),(?1,'2026-09-05 10:00:00','melee','crush',19,'fixture','fixture',?2+1,'fighter000')",params![id,seconds*200+burst_hits+1]).unwrap();
        tx.commit().unwrap();
        id
    }

    type LegacyTimeline = Vec<(String, String, u64)>;
    fn legacy_meter(
        database: &Database,
        id: i64,
        names: &[String],
    ) -> (LegacyTimeline, Vec<MeterDirectSpellTotal>) {
        let db = database.connect().unwrap();
        let names_json = serde_json::to_string(
            &names
                .iter()
                .map(|name| name.to_lowercase())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let mut statement=db.prepare("SELECT e.happened_at,COALESCE(e.attacker_name,f.character_name,'Unknown'),SUM(e.damage)
             FROM damage_events e JOIN damage_encounters f ON f.id=e.encounter_id
             WHERE e.encounter_id=?1 AND LOWER(COALESCE(e.attacker_name,f.character_name,'Unknown')) IN (SELECT value FROM json_each(?2))
             GROUP BY e.happened_at,COALESCE(e.attacker_name,f.character_name,'Unknown') COLLATE NOCASE ORDER BY e.happened_at").unwrap();
        let rows = statement
            .query_map(params![id, names_json], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let mut statement=db.prepare("SELECT COALESCE(e.attacker_name,f.character_name,'Unknown'),COUNT(*),SUM(e.damage)
             FROM damage_events e JOIN damage_encounters f ON f.id=e.encounter_id
             WHERE e.encounter_id=?1 AND e.damage_type='spell' AND e.source_file NOT LIKE 'dot://%' AND e.source_file NOT LIKE 'proc://%'
               AND e.id NOT IN (SELECT damage_event_id FROM proc_occurrences WHERE encounter_id=?1 AND damage_event_id IS NOT NULL)
             GROUP BY TRIM(COALESCE(e.attacker_name,f.character_name,'Unknown')) COLLATE NOCASE").unwrap();
        let spells = statement
            .query_map([id], |row| {
                Ok(MeterDirectSpellTotal {
                    attacker: row.get(0)?,
                    count: row.get(1)?,
                    damage: row.get(2)?,
                })
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        (rows, spells)
    }

    fn legacy_momentum(database: &Database, id: i64) -> (BTreeMap<String, (u64, u64)>, usize) {
        let db = database.connect().unwrap();
        let mut statement=db.prepare("SELECT e.happened_at,COALESCE(e.attacker_name,f.character_name,'Unknown'),SUM(e.damage),f.character_name
             FROM damage_events e JOIN damage_encounters f ON f.id=e.encounter_id WHERE e.encounter_id=? AND e.happened_at>=datetime(f.last_damage_at,'-35 seconds')
             GROUP BY e.happened_at,COALESCE(e.attacker_name,f.character_name,'Unknown') COLLATE NOCASE ORDER BY e.happened_at").unwrap();
        let mut rows = statement.query([id]).unwrap();
        let mut totals = BTreeMap::<String, (u64, u64)>::new();
        let mut count = 0;
        while let Some(row) = rows.next().unwrap() {
            let (at, attacker, amount, character): (String, String, u64, String) = (
                row.get(0).unwrap(),
                row.get(1).unwrap(),
                row.get(2).unwrap(),
                row.get(3).unwrap(),
            );
            let total = totals.entry(at).or_default();
            total.0 += amount;
            if attacker.eq_ignore_ascii_case(&character) {
                total.1 += amount
            }
            count += 1;
        }
        (totals, count)
    }

    fn legacy_recent(database: &Database, id: i64) -> std::collections::HashMap<String, u64> {
        let db = database.connect().unwrap();
        let mut statement=db.prepare("SELECT event.attacker_name,SUM(event.damage) FROM damage_events event JOIN damage_encounters encounter ON encounter.id=event.encounter_id WHERE event.encounter_id=? AND datetime(event.happened_at)>=datetime(encounter.last_damage_at,'-12 seconds') AND event.attacker_name IS NOT NULL GROUP BY event.attacker_name COLLATE NOCASE").unwrap();
        statement
            .query_map([id], |row| {
                Ok((row.get::<_, String>(0)?.to_lowercase(), row.get(1)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn assert_meter_parity(
        old: &LegacyTimeline,
        old_spells: &[MeterDirectSpellTotal],
        new: &DamageMeterSnapshot,
        names: &[String],
        seconds: u64,
    ) {
        let start = parse_log_time("2026-09-05 10:00:00").unwrap();
        let mut by_second = BTreeMap::<u64, BTreeMap<String, u64>>::new();
        for (at, attacker, damage) in old {
            let name = names
                .iter()
                .find(|name| name.eq_ignore_ascii_case(attacker))
                .unwrap();
            *by_second
                .entry(relative_second(at, start).unwrap())
                .or_default()
                .entry(name.clone())
                .or_default() += damage;
        }
        by_second.entry(0).or_default();
        let mut total = names
            .iter()
            .map(|name| (name.clone(), 0_u64))
            .collect::<BTreeMap<_, _>>();
        let mut all = Vec::new();
        let mut recent = BTreeMap::new();
        let cutoff = (seconds - 1).saturating_sub(ROLLING_LOOKBACK);
        for (second, amounts) in by_second {
            for (name, damage) in amounts {
                *total.get_mut(&name).unwrap() += damage;
                if second >= cutoff && damage > 0 {
                    recent.insert((second, name), damage);
                }
            }
            all.push((second, total.clone()));
        }
        let expected = if all.len() > CUMULATIVE_POINTS {
            (0..CUMULATIVE_POINTS)
                .map(|i| {
                    all[(i as f64 * (all.len() - 1) as f64 / (CUMULATIVE_POINTS - 1) as f64).round()
                        as usize]
                        .clone()
                })
                .collect::<Vec<_>>()
        } else {
            all
        };
        assert_eq!(
            new.cumulative
                .iter()
                .map(|point| (point.second, point.totals.clone()))
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            new.timeline
                .iter()
                .map(|row| ((row.second, row.attacker.clone()), row.damage))
                .collect::<BTreeMap<_, _>>(),
            recent
        );
        assert!(new.cumulative.len() <= 90 && new.timeline.len() <= 150 * 6);
        assert_eq!(
            serde_json::to_value(&new.direct_spells).unwrap(),
            serde_json::to_value(old_spells).unwrap()
        );
    }

    #[test]
    fn long_raid_snapshots_keep_exact_totals_and_bounded_chart_points() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::open(dir.path().join("raid.db")).unwrap();
        database.migrate().unwrap();
        let id = seed_raid(&database, 180, 2000);
        let names = (0..6).map(|n| format!("Fighter{n:03}")).collect::<Vec<_>>();
        let (old, old_spells) = legacy_meter(&database, id, &names);
        let new = load(&database, id, names.clone()).unwrap();
        assert_meter_parity(&old, &old_spells, &new, &names, 180);
        let (momentum, _) = legacy_momentum(&database, id);
        assert_eq!(
            load_momentum(&database, id)
                .unwrap()
                .into_iter()
                .map(|row| (row.happened_at, (row.group_damage, row.personal_damage)))
                .collect::<BTreeMap<_, _>>(),
            momentum
        );
        let db = database.connect().unwrap();
        // Emulate schema 64 on the disposable fixture. The new index is
        // additive, and replaying migration 65 must preserve the old rows.
        let before_rows: u64 = db
            .query_row("SELECT COUNT(*) FROM damage_events", [], |row| row.get(0))
            .unwrap();
        db.execute_batch("DROP INDEX idx_damage_events_meter_direct_spell; DELETE FROM schema_migrations WHERE version>=65;").unwrap();
        drop(db);
        assert_eq!(database.migrate().unwrap(), 67);
        let db = database.connect().unwrap();
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM damage_events", [], |row| row
                .get::<_, u64>(0))
                .unwrap(),
            before_rows
        );
        // The NULL row is outside the recent window in this fixture.
        assert_eq!(
            crate::application::combat_metrics::load_recent_damage_for_encounters(&db, &[id])
                .unwrap()
                .remove(&id)
                .unwrap(),
            legacy_recent(&database, id)
        );
        let plan = db
            .query_row(
                &format!("EXPLAIN QUERY PLAN {FIGHTER_BUCKETS_SQL}"),
                params![id, "Fighter000"],
                |row| row.get::<_, String>(3),
            )
            .unwrap();
        assert!(
            plan.contains("idx_damage_events_encounter_attacker")
                && plan.contains("attacker_name=?"),
            "{plan}"
        );
    }

    #[test]
    #[ignore = "opt-in large raid chart read benchmark; disposable database"]
    fn raid_chart_read_benchmark() {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::open(dir.path().join("raid.db")).unwrap();
        database.migrate().unwrap();
        let seconds = 1200;
        let id = seed_raid(&database, seconds, 60000);
        let names = (0..6).map(|n| format!("Fighter{n:03}")).collect::<Vec<_>>();
        let mut old_meter_ms = Vec::new();
        let mut new_meter_ms = Vec::new();
        let mut old_momentum_ms = Vec::new();
        let mut new_momentum_ms = Vec::new();
        let mut old_recent_ms = Vec::new();
        let mut new_recent_ms = Vec::new();
        let mut record = json!({});
        for _ in 0..7 {
            let t = Instant::now();
            let (old, old_spells) = legacy_meter(&database, id, &names);
            old_meter_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            let t = Instant::now();
            let new = load(&database, id, names.clone()).unwrap();
            new_meter_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            assert_meter_parity(&old, &old_spells, &new, &names, seconds);
            let t = Instant::now();
            let (old_momentum, old_momentum_rows) = legacy_momentum(&database, id);
            old_momentum_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            let t = Instant::now();
            let new_momentum = load_momentum(&database, id).unwrap();
            new_momentum_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(
                new_momentum
                    .iter()
                    .map(|row| (
                        row.happened_at.clone(),
                        (row.group_damage, row.personal_damage)
                    ))
                    .collect::<BTreeMap<_, _>>(),
                old_momentum
            );
            let t = Instant::now();
            let old_recent = legacy_recent(&database, id);
            old_recent_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            let t = Instant::now();
            let db = database.connect().unwrap();
            let new_recent =
                crate::application::combat_metrics::load_recent_damage_for_encounters(&db, &[id])
                    .unwrap()
                    .remove(&id)
                    .unwrap();
            new_recent_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(new_recent, old_recent);
            record = json!({"fighters":200,"events":seconds*200+60002,"oldTimelineRows":old.len(),"newRollingRows":new.timeline.len(),"newCumulativePoints":new.cumulative.len(),"oldMomentumRows":old_momentum_rows,"newMomentumRows":new_momentum.len()});
        }
        let db = database.connect().unwrap();
        let index_entries:u64=db.query_row("SELECT COUNT(*) FROM damage_events INDEXED BY idx_damage_events_meter_direct_spell WHERE damage_type='spell' AND lower(substr(source_file,1,6))<>'dot://' AND lower(substr(source_file,1,7))<>'proc://'",[],|row|row.get(0)).unwrap();
        let index_bytes = db
            .query_row(
                "SELECT SUM(pgsize) FROM dbstat WHERE name='idx_damage_events_meter_direct_spell'",
                [],
                |row| row.get::<_, Option<u64>>(0),
            )
            .ok()
            .flatten();
        db.execute_batch("DROP INDEX idx_damage_events_meter_direct_spell;")
            .unwrap();
        let t = Instant::now();
        db.execute_batch(include_str!("../migrations/065_live_meter_spell_index.sql"))
            .unwrap();
        let build_ms = t.elapsed().as_secs_f64() * 1000.0;
        record["spellIndexEntries"] = json!(index_entries);
        record["spellIndexBytes"] = json!(index_bytes);
        record["spellIndexBuildMs"] = json!(build_ms);
        println!(
            "RAID_CHART_BENCHMARK_JSON {}",
            json!({"fixture":record,"oldMeterMs":old_meter_ms,"newMeterMs":new_meter_ms,"oldMomentumMs":old_momentum_ms,"newMomentumMs":new_momentum_ms,"oldRecentMs":old_recent_ms,"newRecentMs":new_recent_ms})
        );
    }
}
