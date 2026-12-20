//! Disposable, deterministic replay through the production live transaction.
use super::process_log_internal;
use crate::{
    application::{dot_tracking::DotTracker, ingestion_metrics},
    domain::log_events::{parse_envelope, parse_log_event},
    infrastructure::{database::Database, spell_catalog::SpellCatalog},
};
use chrono::{Duration as ChronoDuration, NaiveDateTime};
use rusqlite::Connection;
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, OpenOptions},
    hint::black_box,
    io::Write,
    sync::mpsc,
    time::{Duration, Instant},
};

// An anonymized, mixed log fixture; times relative to each independent encounter.
const FIGHT: &[(i64, &str)] = &[
    (0, "You have entered Old Sebilis."),
    (0, "Friend has joined the group."),
    (0, "You crush a frost giant for 50 points of damage."),
    (0, "Friend crushes a frost giant for 30 points of damage."),
    (0, "A frost giant hits YOU for 17 points of damage."),
    (0, "You begin casting Dawncall."),
    (
        3,
        "A frost giant staggers as the light of dawn washes over it.",
    ),
    (9, "You crush a frost giant for 10 points of damage."),
    (
        10,
        "a frost giant was hit by non-melee for 120 points of damage.",
    ),
    (10, "A frost giant begins to spin from one hundred blows."),
    (10, "You crush a frost giant for 40 points of damage."),
    (11, "You try to crush a frost giant, but miss!"),
    (11, "Friend has healed you for 60 points of damage."),
    (11, "Cleric tells the guild, 'LoF 001 CH - Tester'"),
    (12, "You have slain a frost giant!"),
    (12, "You gain party experience!!"),
    (13, "--You have looted a A Blue Throne.--"),
    (13, "an angry goblin howls in triumph!"),
    (13, "Friend has left the group."),
    (13, "This is an ordinary unrecognized message."),
];
const LINES_PER_FIGHT: usize = FIGHT.len() + 1;

fn fixture(first: usize, rounds: usize, overlap: bool) -> String {
    let base = NaiveDateTime::parse_from_str("2026-09-05 10:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
    // Keep the original overlapping scenario reproducible with the same oracle.
    let mut schedule = FIGHT.to_vec();
    if overlap {
        let tick_trigger = schedule.remove(7);
        for (offset, _) in &mut schedule {
            *offset = match *offset {
                10 => 4,
                11 => 5,
                12 => 10,
                13 => 11,
                other => other,
            };
        }
        schedule.insert(13, tick_trigger);
    }
    let mut output = String::new();
    for round in first..first + rounds {
        let started = base + ChronoDuration::seconds(round as i64 * 20);
        for (offset, body) in &schedule {
            let time = started + ChronoDuration::seconds(*offset);
            output.push_str(&format!(
                "[{}] {}\r\n",
                time.format("%a %b %e %H:%M:%S %Y"),
                body
            ));
        }
        output.push_str("malformed input\n");
    }
    output
}

fn setting(name: &str, default: usize, minimum: usize, maximum: usize) -> usize {
    let value = std::env::var(name)
        .ok()
        .map(|value| value.parse::<usize>().expect("invalid benchmark setting"))
        .unwrap_or(default);
    assert!(
        (minimum..=maximum).contains(&value),
        "{name} outside supported range"
    );
    value
}

fn scalar(connection: &Connection, sql: &str) -> i64 {
    connection.query_row(sql, [], |row| row.get(0)).unwrap()
}

fn fixture_tracker(directory: &std::path::Path) -> DotTracker {
    let spell_path = directory.join("spells.db");
    let catalog = SpellCatalog::open(&spell_path).unwrap();
    Connection::open(&spell_path).unwrap().execute_batch(
        "INSERT INTO spell_info(spell_name,wiki_url,cast_on_other,damage_kind,damage_per_tick,tick_count,casting_time,fetched_at)
           VALUES('Dawncall','fixture','Someone staggers as the light of dawn washes over it.','dot',125,6,'3 seconds','fixture');
         INSERT INTO spell_info(spell_name,wiki_url,cast_on_other,damage_kind,direct_damage,fetched_at)
           VALUES('One Hundred Blows','fixture','Someone begins to spin from one hundred blows.','direct',120,'fixture');"
    ).unwrap();
    DotTracker::new(catalog)
}

#[test]
fn failed_live_transaction_retries_pending_proc_and_ticks_exactly_once() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(directory.path().join("loot.db")).unwrap();
    database.migrate().unwrap();
    let db = database.connect().unwrap();
    let mut tracker = fixture_tracker(directory.path());
    let log = directory.path().join("eqlog_Tester_P1999Green.txt");
    let content = fixture(0, 1, true);
    let split = content.find("You crush a frost giant for 40").unwrap();
    let split = content[..split].rfind('\n').unwrap() + 1;
    fs::write(&log, &content.as_bytes()[..split]).unwrap();
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut mobs = HashMap::from([(log.clone(), "Previous mob".to_owned())]);
    process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
    assert_eq!(offsets[&log], split as u64);
    let before = scalar(&db, "SELECT SUM(damage) FROM damage_events");
    fs::write(&log, content.as_bytes()).unwrap();
    // Fail at the last cursor write, after all event and tracker mutations.
    db.execute_batch("CREATE TRIGGER fail_live_cursor BEFORE UPDATE ON live_log_cursors BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
    assert!(
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).is_err()
    );
    assert_eq!(offsets[&log], split as u64);
    assert_eq!(
        scalar(&db, "SELECT byte_offset FROM live_log_cursors"),
        split as i64
    );
    assert_eq!(mobs[&log], "Previous mob");
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), before);
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM proc_occurrences"), 0);
    db.execute_batch("DROP TRIGGER fail_live_cursor;").unwrap();
    process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
    assert_eq!(offsets[&log], content.len() as u64);
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
    assert_eq!(
        scalar(&db, "SELECT SUM(total_damage) FROM damage_encounters"),
        375
    );
    assert_eq!(
        scalar(
            &db,
            "SELECT SUM(total_damage) FROM damage_participant_summaries"
        ),
        375
    );
    assert_eq!(scalar(&db, "SELECT SUM(total_damage) FROM damage_attack_type_summaries WHERE attack_kind='One Hundred Blows'"), 120);
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*) FROM proc_occurrences WHERE damage_event_id IS NOT NULL"
        ),
        1
    );
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM damage_events"), 6);
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM loot_drops"), 1);
    let id = scalar(&db, "SELECT id FROM damage_encounters");
    let details = crate::application::data::damage_encounter_details(&database, id).unwrap();
    let events = details["events"].as_array().unwrap();
    assert!(events
        .iter()
        .any(|event| event["attack"] == "One Hundred Blows"
            && event["source"] == "proc"
            && event["damage"] == 120));
    let meter = serde_json::to_value(
        crate::application::damage_meter::load(
            &database,
            id,
            vec!["Tester".into(), "Friend".into()],
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        meter["timeline"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["damage"].as_u64().unwrap())
            .sum::<u64>(),
        375
    );
    assert!(meter["directSpells"].as_array().unwrap().is_empty());
    writer_append_direct_spell(&log);
    process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
    let newest = scalar(&db, "SELECT MAX(id) FROM damage_encounters");
    let explicit = serde_json::to_value(
        crate::application::damage_meter::load(&database, newest, vec!["Tester".into()]).unwrap(),
    )
    .unwrap();
    assert_eq!(explicit["directSpells"][0]["count"], 1);
    assert_eq!(explicit["directSpells"][0]["damage"], 50);
}

#[cfg(test)]
fn writer_append_direct_spell(log: &std::path::Path) {
    OpenOptions::new()
        .append(true)
        .open(log)
        .unwrap()
        .write_all(
            b"[Sat Sep 05 10:01:00 2026] a frost giant has taken 50 damage from your Smite.\n",
        )
        .unwrap();
}

#[test]
#[ignore = "opt-in performance benchmark; disposable database"]
fn mixed_live_ingestion_baseline() {
    let rounds = setting("ELT_BENCH_ROUNDS", 300, 1, 100_000);
    let batch_rounds = setting("ELT_BENCH_BATCH_ROUNDS", 10, 1, 1000);
    let offered_rate = setting("ELT_BENCH_RATE", 0, 0, 20_000);
    let overlap = std::env::var("ELT_BENCH_OVERLAP").as_deref() == Ok("1");
    let concurrent = std::env::var("ELT_BENCH_ASYNC").as_deref() == Ok("1");
    let lines = rounds * LINES_PER_FIGHT;
    let sample = fixture(0, 1, overlap);
    let envelope_start = Instant::now();
    for _ in 0..rounds {
        for line in sample.lines() {
            black_box(parse_envelope(black_box(line)));
        }
    }
    let envelope_seconds = envelope_start.elapsed().as_secs_f64();
    let parser_start = Instant::now();
    let mut recognized = 0;
    for _ in 0..rounds {
        for line in sample.lines() {
            recognized +=
                usize::from(black_box(parse_log_event(black_box(line), "Tester")).is_some());
        }
    }
    let parser_seconds = parser_start.elapsed().as_secs_f64();
    assert!(recognized > lines / 2);

    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(directory.path().join("loot.db")).unwrap();
    database.migrate().unwrap();
    let mut tracker = fixture_tracker(directory.path());
    let log = directory.path().join("eqlog_Tester_P1999Green.txt");
    fs::write(&log, []).unwrap();
    let mut writer = OpenOptions::new().append(true).open(&log).unwrap();
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut last_mob = HashMap::new();
    let initial_metrics = ingestion_metrics::snapshot();
    let start = Instant::now();
    let mut service = Duration::ZERO;
    let mut waits = Vec::new();
    if concurrent {
        // An independent producer keeps appending even when the consumer is
        // busy. Markers record the instant each append was fully available.
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            scope.spawn(move || {
                let mut end = 0_u64;
                for first in (0..rounds).step_by(batch_rounds) {
                    let count = batch_rounds.min(rounds - first);
                    if offered_rate != 0 {
                        let deadline = Duration::from_secs_f64(
                            (first * LINES_PER_FIGHT) as f64 / offered_rate as f64,
                        );
                        if let Some(remaining) = deadline.checked_sub(start.elapsed()) {
                            std::thread::sleep(remaining);
                        }
                    }
                    let content = fixture(first, count, overlap);
                    writer.write_all(content.as_bytes()).unwrap();
                    writer.flush().unwrap();
                    end += content.len() as u64;
                    if tx.send((end, Instant::now())).is_err() {
                        return;
                    }
                }
            });
            let mut markers = VecDeque::new();
            let mut disconnected = false;
            loop {
                if markers.is_empty() && !disconnected {
                    match rx.recv() {
                        Ok(marker) => markers.push_back(marker),
                        Err(_) => disconnected = true,
                    }
                }
                while let Ok(marker) = rx.try_recv() {
                    markers.push_back(marker);
                }
                if markers.is_empty() && disconnected {
                    break;
                }
                let processing = Instant::now();
                process_log_internal(
                    &database,
                    &log,
                    &mut offsets,
                    &mut last_mob,
                    Some(&mut tracker),
                )
                .unwrap();
                let committed = Instant::now();
                service += committed.duration_since(processing);
                while markers
                    .front()
                    .is_some_and(|(end, _)| *end <= offsets[&log])
                {
                    let (_, available) = markers.pop_front().unwrap();
                    waits.push(committed.saturating_duration_since(available));
                }
            }
        });
    } else {
        for first in (0..rounds).step_by(batch_rounds) {
            let count = batch_rounds.min(rounds - first);
            if offered_rate != 0 {
                let deadline =
                    Duration::from_secs_f64((first * LINES_PER_FIGHT) as f64 / offered_rate as f64);
                if let Some(remaining) = deadline.checked_sub(start.elapsed()) {
                    std::thread::sleep(remaining);
                }
            }
            let content = fixture(first, count, overlap);
            writer.write_all(content.as_bytes()).unwrap();
            writer.flush().unwrap();
            let available = Instant::now();
            let mut changed = false;
            loop {
                let changes = process_log_internal(
                    &database,
                    &log,
                    &mut offsets,
                    &mut last_mob,
                    Some(&mut tracker),
                )
                .unwrap();
                changed |= changes.any;
                if !changes.backlog {
                    break;
                }
            }
            assert!(changed);
            let elapsed = available.elapsed();
            service += elapsed;
            waits.push(elapsed);
        }
    }
    let wall_seconds = start.elapsed().as_secs_f64();
    let file_size = fs::metadata(&log).unwrap().len();
    let final_metrics = ingestion_metrics::snapshot();
    let db = database.connect().unwrap();
    let damage = scalar(&db, "SELECT COALESCE(SUM(damage),0) FROM damage_events");
    let outgoing_rows = scalar(&db, "SELECT COUNT(*) FROM damage_events");
    let incoming = scalar(
        &db,
        "SELECT COALESCE(SUM(damage),0) FROM damage_received_events",
    );
    let loot = scalar(&db, "SELECT COUNT(*) FROM loot_drops");
    let encounters = scalar(&db, "SELECT COUNT(*) FROM damage_encounters");
    let membership_rows = scalar(&db, "SELECT COUNT(*) FROM loot_drop_members");
    let proc_count = scalar(&db, "SELECT COUNT(*) FROM proc_occurrences");
    let dot_count = scalar(&db, "SELECT COUNT(*) FROM dot_applications");
    let timers = scalar(&db, "SELECT COUNT(*) FROM spawn_timer_trigger_history");
    let xp = scalar(&db, "SELECT COUNT(*) FROM experience_gain_events");
    let heals = scalar(&db, "SELECT COUNT(*) FROM cleric_heal_calls");
    let persisted_offset = scalar(&db, "SELECT byte_offset FROM live_log_cursors");
    let duplicate_offsets = scalar(&db, "SELECT COUNT(*) FROM (SELECT source_file,source_offset FROM damage_events GROUP BY source_file,source_offset HAVING COUNT(*)>1)");
    let database_bytes = scalar(&db, "PRAGMA page_count") * scalar(&db, "PRAGMA page_size");
    if damage != 375 * rounds as i64 {
        let mut statement = db.prepare("SELECT attack_kind,damage_type,COUNT(*),SUM(damage) FROM damage_events GROUP BY attack_kind,damage_type ORDER BY 1").unwrap();
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .unwrap();
        for row in rows {
            eprintln!("Damage oracle mismatch: {:?}", row.unwrap());
        }
    }
    assert_eq!(persisted_offset as u64, file_size);
    assert_eq!(offsets[&log], file_size);
    let rounds = rounds as i64;
    assert_eq!(loot, rounds);
    assert_eq!(membership_rows, 2 * rounds);
    assert_eq!(encounters, rounds);
    assert_eq!(incoming, 17 * rounds);
    assert_eq!(damage, 375 * rounds);
    assert_eq!(outgoing_rows, 6 * rounds);
    assert_eq!(proc_count, rounds);
    assert_eq!(dot_count, rounds);
    assert_eq!(timers, rounds);
    assert_eq!(xp, rounds);
    assert_eq!(heals, rounds);
    assert_eq!(duplicate_offsets, 0);
    // A second poll with a current cursor cannot duplicate anything.
    assert!(
        !process_log_internal(
            &database,
            &log,
            &mut offsets,
            &mut last_mob,
            Some(&mut tracker)
        )
        .unwrap()
        .any
    );
    assert_eq!(
        scalar(&db, "SELECT COUNT(*) FROM damage_events"),
        outgoing_rows
    );
    waits.sort_unstable();
    let percentile = |p: usize| waits[(waits.len() * p).div_ceil(100) - 1].as_secs_f64() * 1000.0;
    println!(
        "INGESTION_BENCHMARK_JSON {}",
        json!({
            "profile": if cfg!(debug_assertions) {"debug"} else {"release"},
        "rounds":rounds,"lines":lines,"recognized":recognized,"fileBytes":file_size,"databaseBytes":database_bytes,
            "batchRounds":batch_rounds,"offeredLinesPerSecond":offered_rate,"independentProducer":concurrent,
            "envelopeLinesPerSecond":lines as f64/envelope_seconds,
            "parserLinesPerSecond":lines as f64/parser_seconds,
            "serviceLinesPerSecond":lines as f64/service.as_secs_f64(),
            "wallLinesPerSecond":lines as f64/wall_seconds,
            "batchAvailableToCommitP95Ms":percentile(95),
            "batchAvailableToCommitP99Ms":percentile(99),
            "damage":damage,"outgoingRows":outgoing_rows,"incoming":incoming,"loot":loot,
            "encounters":encounters,"lootMembershipRows":membership_rows,"procs":proc_count,
            "dots":dot_count,"timerTriggers":timers,"xp":xp,"healCalls":heals,
            "committedOffset":persisted_offset,"duplicateDamageOffsets":duplicate_offsets,
            "metricsBefore":initial_metrics,"metricsAfter":final_metrics
        })
    );
}
