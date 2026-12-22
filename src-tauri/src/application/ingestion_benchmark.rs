//! Disposable, deterministic replay through the production live transaction.
use super::process_log_internal;
use crate::{
    application::{dot_tracking::DotTracker, ingestion_metrics},
    domain::log_events::{parse_envelope, parse_log_event},
    infrastructure::{database::Database, spell_catalog::SpellCatalog},
};
use chrono::{Duration as ChronoDuration, NaiveDateTime};
use notify::Watcher;
use rusqlite::Connection;
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, OpenOptions},
    hint::black_box,
    io::Write,
    sync::{mpsc, Arc, Mutex},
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
const ENDURANCE_ROUNDS: usize = 4_114_286;
const ENDURANCE_DISK_RESERVE: u64 = 10 * 1024 * 1024 * 1024;

fn endurance_required_bytes(lines: usize) -> u64 {
    // Measured schema-65 database + raw input was about 554 bytes/line.
    // Budget 10% growth plus a fixed free-space reserve for the host.
    (lines as u64).saturating_mul(555).saturating_mul(11) / 10 + ENDURANCE_DISK_RESERVE
}

#[cfg(windows)]
fn fixture_available_disk_bytes(path: &std::path::Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0_u64;
    // SAFETY: the directory is a NUL-terminated UTF-16 string; the output
    // points to initialized caller-owned storage. The other outputs are optional.
    if unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    } == 0
    {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(available)
    }
}

#[cfg(not(windows))]
fn fixture_available_disk_bytes(_path: &std::path::Path) -> std::io::Result<u64> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the guarded overnight fixture currently requires Windows",
    ))
}

fn mixed_fixture_directory(endurance: bool, lines: usize) -> tempfile::TempDir {
    if !endurance {
        return tempfile::tempdir().unwrap();
    }
    let requested = std::env::var_os("ELT_BENCH_TEMP_DIR")
        .expect("choose ELT_BENCH_TEMP_DIR for the overnight fixture");
    let path = fs::canonicalize(requested).expect("endurance fixture folder must already exist");
    assert!(path.is_dir());
    let available =
        fixture_available_disk_bytes(&path).expect("cannot verify endurance disk capacity");
    let required = endurance_required_bytes(lines);
    assert!(
        available >= required,
        "endurance fixture requires {required} free bytes including reserve; available {available}"
    );
    let directory = tempfile::Builder::new()
        .prefix("elt-endurance-")
        .tempdir_in(path)
        .unwrap();
    println!(
        "ENDURANCE_FIXTURE_DIRECTORY {} required_bytes={required} free_bytes={available}",
        directory.path().display()
    );
    directory
}

#[test]
fn endurance_disk_budget_includes_observed_storage_growth_and_host_reserve() {
    assert_eq!(ENDURANCE_ROUNDS * LINES_PER_FIGHT, 86_400_006);
    let required = endurance_required_bytes(ENDURANCE_ROUNDS * LINES_PER_FIGHT);
    assert!(required > 63_000_000_000 && required < 65_000_000_000);
}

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

// Only a newly-created disposable fixture may opt in. Persist the mode, then
// reopen before any writer starts so restart, copy and thread tests exercise
// the same database-scoped choice rather than a process flag.
fn open_fixture_database(path: &std::path::Path, canonical: bool) -> Database {
    assert!(!path.exists());
    let database = Database::open(path).unwrap();
    database.migrate().unwrap();
    if !canonical {
        return database;
    }
    database
        .connect()
        .unwrap()
        .execute(
            "UPDATE log_source_identity_mode SET mode='canonical' WHERE singleton=1",
            [],
        )
        .unwrap();
    drop(database);
    Database::open(path).unwrap()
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
fn ranger_direct_casts_match_logged_damage_before_landing_and_resist() {
    let directory = tempfile::tempdir().unwrap();
    let database = open_fixture_database(&directory.path().join("loot.db"), false);
    let spell_path = directory.path().join("spells.db");
    let catalog = SpellCatalog::open(&spell_path).unwrap();
    Connection::open(&spell_path).unwrap().execute_batch(
        "INSERT INTO spell_info(spell_name,wiki_url,cast_on_other,damage_kind,direct_damage,casting_time,fetched_at) VALUES
         ('Call of Flame','fixture','Someone ''s skin ignites.','direct',206,'2.00','fixture'),
         ('Calefaction','fixture','Someone blisters and burns.','direct',450,'2.50','fixture');"
    ).unwrap();
    let log = directory.path().join("eqlog_Keldros_P1999Green.txt");
    fs::write(&log, []).unwrap();
    let mut tracker = DotTracker::new(catalog);
    let model = crate::application::live_combat_model::LiveCombatModel::new(true);
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut mobs = HashMap::new();
    let mut writer = OpenOptions::new().append(true).open(&log).unwrap();
    let observer = database.connect().unwrap();
    // Actual consecutive log messages supplied by the ranger. Feed one line
    // per live transaction so damage and landing can cross a commit boundary.
    let fixture = "[Tue Dec 22 00:16:31 2026] You begin casting Call of Flame.\n\
[Tue Dec 22 00:16:33 2026] Guard Wisnyw says, 'Time to die, Keldros.'\n\
[Tue Dec 22 00:16:33 2026] Guard Wisnyw says, 'Half Elfs have no place in our realm.'\n\
[Tue Dec 22 00:16:33 2026] Guard Meadom says, 'Time to die, Keldros.'\n\
[Tue Dec 22 00:16:33 2026] Guard Meadom says, 'Half Elfs like you are better left dead than alive.'\n\
[Tue Dec 22 00:16:33 2026] Guard Wisnyw was hit by non-melee for 206 points of damage.\n\
[Tue Dec 22 00:16:33 2026] Guard Wisnyw's skin ignites.\n\
[Tue Dec 22 00:16:36 2026] You begin casting Calefaction.\n\
[Tue Dec 22 00:16:36 2026] You haven't recovered yet...\n\
[Tue Dec 22 00:16:37 2026] You haven't recovered yet...\n\
[Tue Dec 22 00:16:37 2026] You haven't recovered yet...\n\
[Tue Dec 22 00:16:37 2026] You haven't recovered yet...\n\
[Tue Dec 22 00:16:38 2026] Guard Wisnyw tries to slash YOU, but YOU parry!\n\
[Tue Dec 22 00:16:38 2026] Guard Meadom was tormented.\n\
[Tue Dec 22 00:16:38 2026] Guard Meadom was hit by non-melee for 8 points of damage.\n\
[Tue Dec 22 00:16:38 2026] Guard Meadom slashes YOU for 17 points of damage.\n\
[Tue Dec 22 00:16:38 2026] Guard Meadom tries to slash YOU, but misses!\n\
[Tue Dec 22 00:16:39 2026] You regain your concentration and continue your casting.\n\
[Tue Dec 22 00:16:39 2026] Guard Wisnyw was hit by non-melee for 450 points of damage.\n\
[Tue Dec 22 00:16:39 2026] Guard Wisnyw blisters and burns.";
    let mut append = |line: &str| {
        writeln!(writer, "{line}").unwrap();
        writer.flush().unwrap();
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
    };
    for (index, line) in fixture.lines().enumerate() {
        append(line);
        if index == 5 {
            assert_eq!(scalar(&observer, "SELECT COUNT(*) FROM damage_events"), 0);
        }
        if index == 6 {
            assert_eq!(
                scalar(&observer, "SELECT SUM(damage) FROM damage_events"),
                206
            );
        }
    }
    let rows = |sql: &str| {
        observer
            .prepare(sql)
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(
        rows("SELECT attack_kind,damage FROM damage_events ORDER BY source_offset"),
        vec![("Call of Flame".into(), 206), ("Calefaction".into(), 450)]
    );
    let id = scalar(
        &observer,
        "SELECT id FROM damage_encounters WHERE mob_name='Guard Wisnyw'",
    );
    assert_eq!(
        scalar(&observer, "SELECT SUM(spell_damage) FROM damage_encounters"),
        656
    );
    assert_eq!(
        scalar(&observer, "SELECT COUNT(*) FROM proc_occurrences"),
        0
    );
    assert_eq!(
        scalar(
            &observer,
            "SELECT SUM(damage) FROM damage_events WHERE attack_kind='Call of Flame'"
        ),
        206
    );
    assert_eq!(
        scalar(
            &observer,
            "SELECT max_hit FROM damage_attack_type_summaries WHERE attack_kind='Call of Flame'"
        ),
        206
    );
    use crate::application::damage_meter;
    let meter = serde_json::to_value(
        damage_meter::load_with_model(&database, id, vec!["Keldros".into()], &model).unwrap(),
    )
    .unwrap();
    assert_eq!(meter["directSpells"][0]["damage"], 656);
    assert_eq!(meter["directSpells"][0]["count"], 2);
    assert_eq!(
        meter["directSpellBreakdown"],
        json!([
            {"attacker":"Keldros","spellName":"Calefaction","count":1,"damage":450},
            {"attacker":"Keldros","spellName":"Call of Flame","count":1,"damage":206}
        ])
    );
    assert_eq!(
        meter["cumulative"].as_array().unwrap().last().unwrap()["totals"]["Keldros"],
        656
    );
    // Partial resist: use actual logged amount, not the catalog's 450.
    for line in [
        "[Tue Dec 22 00:16:52 2026] You begin casting Calefaction.",
        "[Tue Dec 22 00:16:55 2026] Guard Wisnyw was hit by non-melee for 113 points of damage.",
        "[Tue Dec 22 00:16:55 2026] Guard Wisnyw blisters and burns.",
        // Full resist and interruption must not infer damage.
        "[Tue Dec 22 00:17:12 2026] You begin casting Call of Flame.",
        "[Tue Dec 22 00:17:14 2026] Guard Wisnyw resisted your Call of Flame spell.",
        // An unrelated landing following a resist is not a local cast.
        "[Tue Dec 22 00:17:14 2026] Guard Wisnyw was hit by non-melee for 206 points of damage.",
        "[Tue Dec 22 00:17:14 2026] Guard Wisnyw's skin ignites.",
        "[Tue Dec 22 00:17:15 2026] Guard Wisnyw says, 'Time to die!'",
        "[Tue Dec 22 00:17:20 2026] You begin casting Calefaction.",
        "[Tue Dec 22 00:17:21 2026] Your spell is interrupted.",
        // A recognized landing without a damage line also gives zero DD.
        "[Tue Dec 22 00:17:28 2026] You begin casting Call of Flame.",
        "[Tue Dec 22 00:17:30 2026] Guard Wisnyw's skin ignites.",
        // Preserve the previously supported landing-then-damage ordering.
        "[Tue Dec 22 00:17:40 2026] You begin casting Call of Flame.",
        "[Tue Dec 22 00:17:42 2026] Guard Wisnyw's skin ignites.",
        "[Tue Dec 22 00:17:42 2026] Guard Wisnyw was hit by non-melee for 206 points of damage.",
        // A skipped malformed record is not consecutive source evidence.
        "[Tue Dec 22 00:18:00 2026] You begin casting Call of Flame.",
        "[Tue Dec 22 00:18:02 2026] Guard Wisnyw was hit by non-melee for 206 points of damage.",
        "malformed interleaving",
        "[Tue Dec 22 00:18:02 2026] Guard Wisnyw's skin ignites.",
    ] {
        append(line);
    }
    assert_eq!(
        rows("SELECT attack_kind,damage FROM damage_events ORDER BY source_offset"),
        vec![
            ("Call of Flame".into(), 206),
            ("Calefaction".into(), 450),
            ("Calefaction".into(), 113),
            ("Call of Flame".into(), 206)
        ]
    );
    assert_eq!(
        scalar(&observer, "SELECT SUM(spell_damage) FROM damage_encounters"),
        975
    );
    assert_eq!(
        scalar(&observer, "SELECT COUNT(*) FROM proc_occurrences"),
        0
    );
    assert_eq!(scalar(&observer,"SELECT COUNT(*) FROM damage_events WHERE source_file LIKE 'proc://%' OR source_file LIKE 'dot://%'"),0);
    let cached = serde_json::to_value(
        damage_meter::load_with_model(&database, id, vec!["Keldros".into()], &model).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cached,
        serde_json::to_value(damage_meter::load(&database, id, vec!["Keldros".into()]).unwrap())
            .unwrap()
    );
    assert_eq!(cached["directSpells"][0]["damage"], 975);
    assert_eq!(cached["directSpells"][0]["count"], 4);
    assert_eq!(
        cached["directSpellBreakdown"],
        json!([
            {"attacker":"Keldros","spellName":"Calefaction","count":2,"damage":563},
            {"attacker":"Keldros","spellName":"Call of Flame","count":2,"damage":412}
        ])
    );
    let dedicated =
        serde_json::to_value(damage_meter::load_direct_spell_snapshot(&database, id).unwrap())
            .unwrap();
    assert_eq!(dedicated["directSpells"], cached["directSpells"]);
    assert_eq!(
        dedicated["directSpellBreakdown"],
        cached["directSpellBreakdown"]
    );
    let charts_only = serde_json::to_value(
        damage_meter::load_charts(&database, id, vec!["Keldros".into()], Some(&model)).unwrap(),
    )
    .unwrap();
    assert_eq!(charts_only["cumulative"], cached["cumulative"]);
    assert_eq!(charts_only["timeline"], cached["timeline"]);
    assert!(charts_only["directSpellBreakdown"]
        .as_array()
        .unwrap()
        .is_empty());
    // The original byte offset and log text, not a synthetic proc entry,
    // must remain available for inspecting or replaying the fight.
    let raw: String = observer
        .query_row(
            "SELECT raw_line FROM damage_events WHERE damage=206 ORDER BY source_offset LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(raw, fixture.lines().nth(5).unwrap());
}

#[test]
fn live_model_matches_each_committed_proc_and_dot_step_and_restart() {
    let directory = tempfile::tempdir().unwrap();
    let database = open_fixture_database(&directory.path().join("loot.db"), false);
    let log = directory.path().join("eqlog_Tester_P1999Green.txt");
    fs::write(&log, []).unwrap();
    let mut tracker = fixture_tracker(directory.path());
    let mut model = crate::application::live_combat_model::LiveCombatModel::new(true);
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut mobs = HashMap::new();
    let names = vec!["Tester".into(), "Friend".into()];
    let mut writer = OpenOptions::new().append(true).open(&log).unwrap();
    let observer = database.connect().unwrap();
    let mut compared = 0;
    for (index, line) in fixture(0, 1, true).lines().enumerate() {
        writeln!(writer, "{line}").unwrap();
        writer.flush().unwrap();
        if index == 10 {
            model = crate::application::live_combat_model::LiveCombatModel::new(true);
        }
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
        let encounters = observer
            .prepare("SELECT id FROM damage_encounters ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, i64>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        for id in encounters {
            use crate::application::damage_meter;
            assert_eq!(
                serde_json::to_value(damage_meter::load(&database, id, names.clone()).unwrap())
                    .unwrap(),
                serde_json::to_value(
                    damage_meter::load_with_model(&database, id, names.clone(), &model).unwrap()
                )
                .unwrap(),
                "line {index}"
            );
            assert_eq!(
                serde_json::to_value(damage_meter::load_momentum(&database, id).unwrap()).unwrap(),
                serde_json::to_value(
                    damage_meter::load_momentum_with_model(&database, id, &model).unwrap()
                )
                .unwrap(),
                "line {index}"
            );
            compared += 1;
        }
    }
    assert!(compared > 10);
    assert!(model.stats().served > 0);
    assert_eq!(
        scalar(&observer, "SELECT SUM(damage) FROM damage_events"),
        375
    );
    assert_eq!(
        scalar(&observer, "SELECT COUNT(*) FROM proc_occurrences"),
        1
    );
}
#[test]
fn coordinated_live_history_matches_independent_reconciliation_across_split_logs() {
    let directory = tempfile::tempdir().unwrap();
    let legacy_dir = directory.path().join("legacy");
    let coordinated_dir = directory.path().join("coordinated");
    fs::create_dir(&legacy_dir).unwrap();
    fs::create_dir(&coordinated_dir).unwrap();
    let legacy = open_fixture_database(&legacy_dir.join("loot.db"), false);
    let coordinated = open_fixture_database(&coordinated_dir.join("loot.db"), false);
    let paths = [
        directory.path().join("eqlog_Tester_P1999Green.txt.1"),
        directory.path().join("eqlog_Tester_P1999Green.txt"),
    ];
    let mut first = fixture(0, 40, true);
    first.push_str("[Sat Sep  5 11:00:00 2026] You have been slain by a frost giant!\r\n");
    let mut second = fixture(40, 40, true);
    second.push_str(
        "[Sat Sep  5 11:01:00 2026] Treasure Chest tells you, 'Attacking Grink Master.'\r\n",
    );
    second.push_str("[Sat Sep  5 11:01:01 2026] You gain experience!!\r\n");
    second.push_str("[Sat Sep  5 11:01:02 2026] You have been slain by a frost giant!\r\n");
    fs::write(&paths[0], first).unwrap();
    fs::write(&paths[1], &second).unwrap();
    for (database, tracker_dir, coordinate_history) in [
        (&legacy, &legacy_dir, false),
        (&coordinated, &coordinated_dir, true),
    ] {
        let mut tracker = fixture_tracker(tracker_dir);
        let mut offsets = HashMap::new();
        let mut mobs = HashMap::new();
        let mut writer = database.connect().unwrap();
        for path in &paths {
            offsets.insert(path.clone(), 0);
            let size = fs::metadata(path).unwrap().len();
            while offsets[path] < size {
                let before = offsets[path];
                super::process_log_internal_session_with_history(
                    database,
                    path,
                    &mut offsets,
                    &mut mobs,
                    Some(&mut tracker),
                    false,
                    Some(&mut writer),
                    coordinate_history,
                )
                .unwrap();
                assert!(offsets[path] > before);
            }
            if coordinate_history {
                let frontier = super::ingestion_coordinator::HistoryFrontier::aligned(
                    &writer,
                    &path.display().to_string(),
                )
                .unwrap()
                .unwrap();
                assert_eq!(frontier.offset, size);
                assert_eq!(
                    super::ingestion_coordinator::scan_aligned(database, path).unwrap(),
                    (0, true)
                );
            } else {
                super::scan_history_file(database, path).unwrap();
                super::scan_experience_backfill_file(database, path).unwrap();
                super::scan_death_report_file(database, path).unwrap();
                super::scan_damage_file(database, path).unwrap();
            }
        }
    }
    fn rows(connection: &Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
        let mut statement = connection.prepare(sql).unwrap();
        let columns = statement.column_count();
        statement
            .query_map([], |row| (0..columns).map(|index| row.get(index)).collect())
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }
    let legacy = legacy.connect().unwrap();
    let coordinated = coordinated.connect().unwrap();
    for sql in [
        "SELECT source_file,first_source_offset,last_source_offset,mob_name,outcome,total_damage,melee_damage,spell_damage,hit_count,max_hit FROM damage_encounters ORDER BY source_file,first_source_offset",
        "SELECT source_file,source_offset,attacker_name,damage_type,attack_kind,damage,raw_line FROM damage_events ORDER BY source_file,source_offset",
        "SELECT source_file,source_offset,attacker_name,target_name,damage,raw_line FROM damage_received_events ORDER BY source_file,source_offset",
        "SELECT * FROM damage_participant_summaries ORDER BY encounter_id,attacker_name",
        "SELECT * FROM damage_target_summaries ORDER BY encounter_id,target_name",
        "SELECT source_file,landing_source_offset,attribution_source_offset,spell_name,caster_name,direct_damage FROM proc_occurrences ORDER BY source_file,landing_source_offset",
        "SELECT source_file,landing_source_offset,spell_name,caster_name,source_kind FROM combat_spell_activity ORDER BY source_file,landing_source_offset",
        "SELECT source_file,source_offset,mob_name,mob_evidence,zone_name,zone_evidence FROM experience_gain_events JOIN experience_gain_contexts ON experience_gain_event_id=experience_gain_events.id ORDER BY source_file,source_offset",
        "SELECT source_file,source_offset,member_name FROM experience_gain_events JOIN experience_gain_group_members ON experience_gain_event_id=experience_gain_events.id ORDER BY source_file,source_offset,member_name",
        "SELECT source_file,source_offset,raw_line FROM activity_loot_history ORDER BY source_file,source_offset",
        "SELECT source_file,source_offset,raw_line FROM spawn_timer_trigger_history ORDER BY source_file,source_offset",
        "SELECT source_file,source_offset,raw_line FROM cleric_heal_calls ORDER BY source_file,source_offset",
        "SELECT source_file,source_offset,sequence_number,death_report_entries.raw_line FROM death_reports JOIN death_report_entries ON death_report_id=death_reports.id ORDER BY source_file,source_offset,sequence_number",
        "SELECT source_file,byte_offset,context_json FROM death_report_scan_cursors ORDER BY source_file",
    ] {
        assert_eq!(rows(&legacy,sql),rows(&coordinated,sql),"{sql}");
    }
}

#[test]
#[ignore = "opt-in suppression range lookup benchmark; disposable database"]
fn suppression_range_lookup_benchmark() {
    let directory = tempfile::tempdir().unwrap();
    let database = open_fixture_database(&directory.path().join("loot.db"), false);
    let db = database.connect().unwrap();
    db.execute_batch("WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM nums WHERE n<142858)
        INSERT INTO damage_encounters(character_name,mob_name,started_at,last_damage_at,outcome,source_file,first_source_offset,last_source_offset,is_protected)
        SELECT 'Tester','Target','2026-09-05 10:00:00','2026-09-05 10:00:05','slain','fixture',n*10,n*10+5,n%1000=0 FROM nums;
        WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM nums WHERE n<100000)
        INSERT INTO purged_damage_encounter_ranges(source_file,first_source_offset,last_source_offset,character_name,mob_name,started_at)
        SELECT 'fixture',n*10,n*10+5,'Tester','Target','2026-09-05 10:00:00' FROM nums;
        INSERT INTO purged_damage_encounter_ranges(source_file,first_source_offset,last_source_offset,character_name,mob_name,started_at)
        VALUES('fixture',1420011,1420019,'Tester','Target','2026-09-05 10:00:00');").unwrap();
    let query = |sql: &str, offset: i64| {
        db.prepare(sql)
            .unwrap()
            .query_map(
                rusqlite::params!["fixture", offset, "fixture", offset],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    let plan = |sql: &str| {
        db.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap()
            .query_map(
                rusqlite::params!["fixture", 1420000, "fixture", 1420000],
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    // Reconstruct the schema-66 plan on this disposable fixture.
    db.execute_batch("DROP INDEX idx_protected_damage_ranges_source_end; DROP INDEX idx_purged_damage_ranges_source_end;").unwrap();
    let new = super::SUPPRESSED_COMBAT_RANGES_SQL;
    let old = new
        .replace(" INDEXED BY idx_purged_damage_ranges_source_end", "")
        .replace(" INDEXED BY idx_protected_damage_ranges_source_end", "");
    let old_plan = plan(&old);
    let expected = query(&old, 1420000);
    let retained_history = query(&old, 999950);
    assert_eq!(expected, vec![(1420000, 1420005), (1420011, 1420019)]);
    let samples = |sql: &str| {
        (0..20)
            .map(|_| {
                let t = Instant::now();
                assert_eq!(query(sql, 1420000), expected);
                t.elapsed().as_secs_f64() * 1000.0
            })
            .collect::<Vec<_>>()
    };
    let old_ms = samples(&old);
    // Reapply exactly the production migration, preserving all ranges.
    db.execute_batch(include_str!(
        "../migrations/067_combat_suppression_range_lookup.sql"
    ))
    .unwrap();
    let new_plan = plan(new);
    let new_ms = samples(new);
    assert_eq!(query(new, 999950), retained_history);
    println!(
        "SUPPRESSION_RANGE_BENCHMARK_JSON {}",
        json!({"encounters":142858,"purgedRanges":100001,"matchedRanges":expected,"oldPlan":old_plan,"newPlan":new_plan,"oldMs":old_ms,"newMs":new_ms})
    );
}

#[test]
fn suppression_range_migration_preserves_protection_and_uses_bounded_indexes() {
    let directory = tempfile::tempdir().unwrap();
    let database = open_fixture_database(&directory.path().join("loot.db"), false);
    let db = database.connect().unwrap();
    db.execute_batch("INSERT INTO damage_encounters(character_name,mob_name,started_at,last_damage_at,outcome,source_file,first_source_offset,last_source_offset,is_protected)
        VALUES('Tester','Old','2026-09-05 10:00:00','2026-09-05 10:00:00','slain','fixture',1,9,1),
        ('Tester','Boundary','2026-09-05 10:00:00','2026-09-05 10:00:00','slain','fixture',10,20,1),
        ('Tester','Ordinary','2026-09-05 10:00:00','2026-09-05 10:00:00','slain','fixture',30,40,0),
        ('Tester','Other source','2026-09-05 10:00:00','2026-09-05 10:00:00','slain','other',50,60,1);
        INSERT INTO purged_damage_encounter_ranges(source_file,first_source_offset,last_source_offset,character_name,mob_name,started_at)
        VALUES('fixture',2,8,'Tester','Old purge','2026-09-05 10:00:00'),('fixture',21,25,'Tester','Later purge','2026-09-05 10:00:00');
        DROP INDEX idx_protected_damage_ranges_source_end; DROP INDEX idx_purged_damage_ranges_source_end;
        DELETE FROM schema_migrations WHERE version>=67;").unwrap();
    drop(db);
    assert_eq!(database.migrate().unwrap(), 68);
    assert_eq!(database.migrate().unwrap(), 68);
    let db = database.connect().unwrap();
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM damage_encounters"), 4);
    assert_eq!(
        scalar(&db, "SELECT COUNT(*) FROM purged_damage_encounter_ranges"),
        2
    );
    assert_eq!(
        super::load_suppressed_combat_ranges(&db, "fixture", 20).unwrap(),
        vec![(10, 20), (21, 25)]
    );
    let plan = db
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            super::SUPPRESSED_COMBAT_RANGES_SQL
        ))
        .unwrap()
        .query_map(rusqlite::params!["fixture", 20, "fixture", 20], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join("\n");
    assert!(
        plan.contains("idx_protected_damage_ranges_source_end")
            && plan.contains("idx_purged_damage_ranges_source_end")
            && plan.matches("last_source_offset>?").count() == 2,
        "{plan}"
    );
    db.execute_batch("UPDATE damage_encounters SET is_protected=1 WHERE mob_name='Ordinary'; UPDATE damage_encounters SET is_protected=0 WHERE mob_name='Boundary';").unwrap();
    assert_eq!(
        super::load_suppressed_combat_ranges(&db, "fixture", 20).unwrap(),
        vec![(21, 25), (30, 40)]
    );
}

#[test]
fn reused_fixture_connection_releases_failed_transaction_and_retries_exactly() {
    let directory = tempfile::tempdir().unwrap();
    let database = open_fixture_database(&directory.path().join("loot.db"), false);
    let log = directory.path().join("eqlog_Tester_P1999Green.txt");
    let content = fixture(0, 1, true);
    fs::write(&log, content.as_bytes()).unwrap();
    let mut tracker = fixture_tracker(directory.path());
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut mobs = HashMap::new();
    let mut writer = database.connect().unwrap();
    writer.execute_batch("CREATE TRIGGER fixture_cursor_failure BEFORE INSERT ON live_log_cursors BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
    assert!(super::process_log_internal_session(
        &database,
        &log,
        &mut offsets,
        &mut mobs,
        Some(&mut tracker),
        false,
        Some(&mut writer)
    )
    .is_err());
    assert!(writer.is_autocommit());
    assert_eq!(offsets[&log], 0);
    assert_eq!(scalar(&writer, "SELECT COUNT(*) FROM damage_events"), 0);
    writer
        .execute_batch("DROP TRIGGER fixture_cursor_failure;")
        .unwrap();
    while offsets[&log] < content.len() as u64 {
        let before = offsets[&log];
        super::process_log_internal_session(
            &database,
            &log,
            &mut offsets,
            &mut mobs,
            Some(&mut tracker),
            false,
            Some(&mut writer),
        )
        .unwrap();
        assert!(writer.is_autocommit());
        assert!(offsets[&log] > before);
    }
    assert_eq!(
        scalar(&writer, "SELECT SUM(damage) FROM damage_events"),
        375
    );
    assert_eq!(scalar(&writer, "SELECT COUNT(*) FROM damage_events"), 6);
    assert_eq!(scalar(&writer, "SELECT COUNT(*) FROM proc_occurrences"), 1);
    assert_eq!(scalar(&writer, "SELECT COUNT(*) FROM loot_drops"), 1);
    assert_eq!(
        scalar(&writer, "SELECT byte_offset FROM live_log_cursors"),
        content.len() as i64
    );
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
    while offsets[&log] < split as u64 {
        let before = offsets[&log];
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
        assert!(offsets[&log] > before);
    }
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
    while offsets[&log] < content.len() as u64 {
        let before = offsets[&log];
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
        assert!(offsets[&log] > before);
    }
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
    assert!(meter["directSpellBreakdown"].as_array().unwrap().is_empty());
    writer_append_direct_spell(&log);
    process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
    let newest = scalar(&db, "SELECT MAX(id) FROM damage_encounters");
    let explicit = serde_json::to_value(
        crate::application::damage_meter::load(&database, newest, vec!["Tester".into()]).unwrap(),
    )
    .unwrap();
    assert_eq!(explicit["directSpells"][0]["count"], 1);
    assert_eq!(explicit["directSpells"][0]["damage"], 50);
    assert_eq!(explicit["directSpellBreakdown"][0]["damage"], 50);
    assert_eq!(explicit["directSpellBreakdown"][0]["count"], 1);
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

fn raid_combat_text(start: NaiveDateTime, first: usize, count: usize, rate: usize) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(count * 95);
    let mut stamp = String::new();
    let mut previous = usize::MAX;
    for index in first..first + count {
        let second = index / rate;
        if second != previous {
            stamp = (start + ChronoDuration::seconds(second as i64))
                .format("%a %b %e %H:%M:%S %Y")
                .to_string();
            previous = second;
        }
        let fighter = index % 200;
        if fighter == 0 {
            writeln!(
                output,
                "[{stamp}] You crush a raid guardian for 50 points of damage."
            )
            .unwrap()
        } else {
            writeln!(
                output,
                "[{stamp}] Fighter{fighter:03} crushes a raid guardian for 50 points of damage."
            )
            .unwrap()
        }
    }
    output
}

#[test]
#[ignore = "opt-in 200-fighter concurrent chart/ingestion burst; disposable database"]
fn raid_live_burst_with_chart_reads() {
    run_raid_live_burst(std::env::var("ELT_BENCH_GENERATION_WRITER").as_deref() == Ok("1"));
}

fn run_raid_live_burst(canonical: bool) {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct SignalOnDrop<'a>(&'a AtomicBool);
    impl Drop for SignalOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    const FIGHTERS: usize = 200;
    const PREFILL: usize = 180 * FIGHTERS;
    const RATE: usize = 20_000;
    const APPEND: usize = 1000;
    // A 30-second sustained option exercises the full rolling graph window
    // while still keeping every burst hit inside the 35-second momentum read.
    let burst = setting("ELT_BENCH_RAID_BURST_EVENTS", 100_000, 100_000, 600_000);
    assert_eq!(burst % APPEND, 0, "raid burst must be whole append batches");
    let weapon_lookup_index = std::env::var("ELT_BENCH_WEAPON_LOOKUP_INDEX").as_deref() == Ok("1");
    let history_rows = setting("ELT_BENCH_RAID_HISTORY_ROWS", 0, 0, 200_000) as i64;
    let reuse_writer = std::env::var("ELT_BENCH_REUSE_WRITER_CONNECTION").as_deref() == Ok("1");
    let independent_charts =
        std::env::var("ELT_BENCH_RAID_INDEPENDENT_CHARTS").as_deref() == Ok("1");
    let fast_charts = std::env::var("ELT_BENCH_RAID_FAST_CHARTS").as_deref() == Ok("1");
    // The visible meter now keeps direct spell reads on their own evidence
    // cadence. This all-melee fixture should not request that projection.
    let chart_only_meter = std::env::var("ELT_BENCH_METER_INCLUDE_SPELLS").as_deref() != Ok("1");
    let competing_history = std::env::var("ELT_BENCH_RAID_BACKFILL").as_deref() == Ok("1");
    let mut read_modes = if std::env::var("ELT_BENCH_RAID_CHART_ONLY").as_deref() == Ok("1") {
        vec![(true, false)]
    } else {
        vec![(false, false), (true, false)]
    };
    if std::env::var("ELT_BENCH_RAID_SHELL").as_deref() == Ok("1") {
        read_modes.push((false, true));
    }
    let mut runs = Vec::new();
    for (chart_reads, shell_only) in read_modes {
        let dir = tempfile::tempdir().unwrap();
        let database = open_fixture_database(&dir.path().join("loot.db"), canonical);
        let mut db = database.connect().unwrap();
        if history_rows > 0 {
            // A separate source avoids inventing reused offsets in the
            // active test log. Normal triggers maintain the read summaries.
            let tx = db.transaction().unwrap();
            tx.execute("WITH RECURSIVE nums(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM nums WHERE n<?)
                INSERT INTO damage_encounters(id,character_name,mob_name,started_at,last_damage_at,ended_at,total_damage,melee_damage,hit_count,max_hit,outcome,source_file,first_source_offset,last_source_offset)
                SELECT n,'Tester','An old raid target','2020-01-01 00:00:00','2020-01-01 00:00:05','2020-01-01 00:00:05',300,300,6,50,'slain','raid-history-fixture',n*100,n*100+6 FROM nums", [history_rows]).unwrap();
            tx.execute_batch("WITH offsets(n) AS (SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6)
                INSERT INTO damage_events(encounter_id,happened_at,damage_type,attack_kind,damage,raw_line,source_file,source_offset,attacker_name)
                SELECT e.id,'2020-01-01 00:00:01','melee','crush',50,'[Wed Jan 01 00:00:01 2020] Previous fighter crushes an old raid target for 50 points of damage.','raid-history-fixture',e.first_source_offset+o.n,'Previous fighter' FROM damage_encounters e CROSS JOIN offsets o WHERE e.source_file='raid-history-fixture';").unwrap();
            tx.commit().unwrap();
        }
        db.execute(
            "INSERT INTO app_settings(key,value) VALUES('active_character','Tester')",
            [],
        )
        .unwrap();
        if weapon_lookup_index {
            // Experimental read index on the newly-created disposable DB only.
            db.execute_batch("CREATE INDEX idx_raid_weapon_lookup ON damage_events(encounter_id,weapon_loadout_id) WHERE weapon_loadout_id IS NOT NULL;").unwrap();
        }
        db.execute_batch("INSERT INTO character_weapon_loadouts(character_name,captured_at,primary_weapon_name,secondary_weapon_name,source_file) VALUES('Tester','2026-09-06 10:00:00','Fixture sword','Fixture shield','fixture');").unwrap();
        drop(db);
        let log = dir.path().join("eqlog_Tester_P1999Green.txt");
        let mut tracker = fixture_tracker(dir.path());
        let mut session = super::ingestion_coordinator::LiveSession::for_benchmark(reuse_writer);
        let start = chrono::Local::now().naive_local() - ChronoDuration::seconds(180);
        fs::write(&log, raid_combat_text(start, 0, PREFILL, FIGHTERS)).unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        let mut mobs = HashMap::new();
        while offsets[&log] < fs::metadata(&log).unwrap().len() {
            let before = offsets[&log];
            session
                .process(&database, &log, &mut offsets, &mut mobs, &mut tracker)
                .unwrap();
            assert!(offsets[&log] > before);
        }
        let db = database.connect().unwrap();
        let id = scalar(
            &db,
            "SELECT id FROM damage_encounters WHERE outcome='active'",
        );
        assert_eq!(
            scalar(&db, "SELECT COUNT(*) FROM damage_encounters"),
            1 + history_rows
        );
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM damage_participant_summaries WHERE encounter_id=?",
                [id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            FIGHTERS as i64
        );
        drop(db);
        let writer_done = AtomicBool::new(false);
        let consumer_done = AtomicBool::new(false);
        let names = std::iter::once("Tester".to_owned())
            .chain((1..6).map(|n| format!("Fighter{n:03}")))
            .collect::<Vec<_>>();
        let mut peak_backlog = 0;
        let mut max_batch_ms = 0_f64;
        let mut chart_times = [Vec::<f64>::new(), Vec::new(), Vec::new()];
        let mut chart_freshness = [Vec::<f64>::new(), Vec::new(), Vec::new()];
        let live_model = crate::application::live_combat_model::LiveCombatModel::from_environment();
        let mut history_records = 0;
        let mut history_seconds = 0.0;
        let history_log = dir.path().join("eqlog_HistoryFixture_P1999Green.txt");
        if competing_history {
            fs::write(
                &history_log,
                "[Sat Sep 05 10:00:00 2026] You have entered Old Sebilis.\n".repeat(100_000),
            )
            .unwrap();
        }
        let markers = Mutex::new(Vec::<(usize, Instant)>::new());
        let burst_start = start + ChronoDuration::seconds(180);
        // EverQuest timestamps have second precision; the fixture's local
        // clock has a fractional component that the log lines do not retain.
        let burst_at = burst_start.format("%Y-%m-%d %H:%M:%S").to_string();
        let elapsed = std::thread::scope(|scope| {
            let _consumer_guard = SignalOnDrop(&consumer_done);
            let wall = Instant::now();
            let history_worker = competing_history.then(|| {
                scope.spawn(|| {
                    let started = Instant::now();
                    let inserted = super::scan_history_file(&database, &history_log).unwrap();
                    (inserted, started.elapsed().as_secs_f64())
                })
            });
            let read_groups: Vec<Vec<usize>> = if chart_reads {
                if independent_charts {
                    vec![vec![0], vec![1], vec![2]]
                } else {
                    vec![vec![0, 1, 2]]
                }
            } else if shell_only {
                vec![vec![2]]
            } else {
                vec![]
            };
            let chart_workers = read_groups
                .into_iter()
                .map(|kinds| {
                    let database = &database;
                    let names = &names;
                    let burst_at = &burst_at;
                    let consumer_done = &consumer_done;
                    let markers = &markers;
                    let model=&live_model;
                    scope.spawn(move || {
                        let mut samples = [Vec::new(), Vec::new(), Vec::new()];
                        let mut freshness = [Vec::new(), Vec::new(), Vec::new()];
                        let mut observed = [0usize; 3];
                        let mut final_sample = false;
                        let record =
                            |index: usize,
                             hits: usize,
                             at: Instant,
                             observed: &mut [usize; 3],
                             freshness: &mut [Vec<f64>; 3]| {
                                let markers = markers.lock().unwrap();
                                for (_, available) in markers
                                    .iter()
                                    .skip(observed[index])
                                    .take_while(|(end, _)| *end <= hits)
                                {
                                    freshness[index].push(
                                        at.saturating_duration_since(*available).as_secs_f64()
                                            * 1000.0,
                                    );
                                    observed[index] += 1;
                                }
                            };
                        loop {
                            if consumer_done.load(Ordering::Acquire) {
                                final_sample = true;
                            }
                            let cycle_started = Instant::now();
                            for &kind in &kinds {
                                if kind == 0 {
                                    let t = Instant::now();
                                    let meter_snapshot = serde_json::to_value(
                                        if chart_only_meter{crate::application::damage_meter::load_charts(database,id,names.clone(),model.enabled().then_some(model))}
                                        else if model.enabled(){crate::application::damage_meter::load_with_model(database,id,names.clone(),model)}
                                        else{crate::application::damage_meter::load(database,id,names.clone())}.unwrap()
                                    )
                                    .unwrap();
                                    samples[0].push(t.elapsed().as_secs_f64() * 1000.0);
                                    let hits = meter_snapshot["cumulative"]
                                        .as_array()
                                        .unwrap()
                                        .last()
                                        .and_then(|point| point["totals"]["Tester"].as_u64())
                                        .unwrap_or(0)
                                        as usize
                                        / 50
                                        * FIGHTERS;
                                    record(
                                        0,
                                        hits.saturating_sub(PREFILL),
                                        Instant::now(),
                                        &mut observed,
                                        &mut freshness,
                                    );
                                } else if kind == 1 {
                                    let t = Instant::now();
                                    let momentum_snapshot = serde_json::to_value(
                                        if model.enabled(){crate::application::damage_meter::load_momentum_with_model(database,id,model)}
                                        else{crate::application::damage_meter::load_momentum(database,id)}.unwrap()
                                    )
                                    .unwrap();
                                    samples[1].push(t.elapsed().as_secs_f64() * 1000.0);
                                    let hits = momentum_snapshot
                                        .as_array()
                                        .unwrap()
                                        .iter()
                                        .filter(|point| {
                                            point["happenedAt"]
                                                .as_str()
                                                .is_some_and(|at| at >= burst_at.as_str())
                                        })
                                        .map(|point| point["groupDamage"].as_u64().unwrap_or(0))
                                        .sum::<u64>()
                                        as usize
                                        / 50;
                                    record(1, hits, Instant::now(), &mut observed, &mut freshness);
                                } else {
                                    let t = Instant::now();
                                    let snapshot =
                                        crate::application::data::global_combat_snapshot_with_model(
                                            database,
                                            !shell_only,
                                            Some(model),
                                        )
                                        .unwrap();
                                    samples[2].push(t.elapsed().as_secs_f64() * 1000.0);
                                    let hits = snapshot["damageEncounters"][0]["totalDamage"]
                                        .as_u64()
                                        .unwrap_or(0)
                                        as usize
                                        / 50;
                                    record(
                                        2,
                                        hits.saturating_sub(PREFILL),
                                        Instant::now(),
                                        &mut observed,
                                        &mut freshness,
                                    );
                                }
                            }
                            if final_sample {
                                break;
                            }
                            let wait = if independent_charts {
                                // Match independent single-flight query start cadence
                                // in the chart hooks and the global summary poll.
                                Duration::from_millis(match (fast_charts, kinds[0]) {
                                    (true, 0 | 1) => 250,
                                    (true, _) => 500,
                                    (false, 0) => 750,
                                    (false, 1) => 500,
                                    (false, _) => 1000,
                                })
                                .saturating_sub(cycle_started.elapsed())
                            } else {
                                Duration::from_millis(500)
                            };
                            std::thread::sleep(wait);
                        }
                        (samples, freshness)
                    })
                })
                .collect::<Vec<_>>();
            let producer_log = &log;
            let producer_done = &writer_done;
            let producer_markers = &markers;
            let producer = scope.spawn(move || {
                let _producer_guard = SignalOnDrop(producer_done);
                let mut writer = OpenOptions::new().append(true).open(producer_log).unwrap();
                for first in (0..burst).step_by(APPEND) {
                    let deadline = Duration::from_secs_f64(first as f64 / RATE as f64);
                    if let Some(wait) = deadline.checked_sub(wall.elapsed()) {
                        std::thread::sleep(wait)
                    }
                    writer
                        .write_all(
                            raid_combat_text(burst_start, first, APPEND.min(burst - first), RATE)
                                .as_bytes(),
                        )
                        .unwrap();
                    writer.flush().unwrap();
                    producer_markers
                        .lock()
                        .unwrap()
                        .push(((first + APPEND).min(burst), Instant::now()));
                }
                producer_done.store(true, Ordering::Release);
            });
            loop {
                let size = fs::metadata(&log).unwrap().len();
                let before = offsets[&log];
                if writer_done.load(Ordering::Acquire)
                    && before >= fs::metadata(&log).unwrap().len()
                {
                    break;
                }
                peak_backlog = peak_backlog.max(size.saturating_sub(before));
                let t = Instant::now();
                session
                    .process(&database, &log, &mut offsets, &mut mobs, &mut tracker)
                    .unwrap();
                max_batch_ms = max_batch_ms.max(t.elapsed().as_secs_f64() * 1000.0);
                if offsets[&log] == before {
                    std::thread::sleep(Duration::from_millis(2))
                }
            }
            let elapsed = wall.elapsed();
            consumer_done.store(true, Ordering::Release);
            producer.join().unwrap();
            for worker in chart_workers {
                let (samples, freshness) = worker.join().unwrap();
                for (index, values) in samples.into_iter().enumerate() {
                    chart_times[index].extend(values);
                }
                for (index, values) in freshness.into_iter().enumerate() {
                    chart_freshness[index].extend(values);
                }
            }
            if let Some(worker) = history_worker {
                (history_records, history_seconds) = worker.join().unwrap();
                assert_eq!(history_records, 100_000);
            }
            elapsed
        });
        let db = database.connect().unwrap();
        let expected = (PREFILL + burst) as i64;
        assert_eq!(
            scalar(&db, "SELECT COUNT(*) FROM damage_encounters"),
            1 + history_rows
        );
        assert_eq!(
            scalar(&db, "SELECT COUNT(*) FROM damage_events"),
            expected + history_rows * 6
        );
        assert_eq!(
            db.query_row(
                "SELECT SUM(damage) FROM damage_events WHERE encounter_id=?",
                [id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            expected * 50
        );
        assert_eq!(
            db.query_row(
                "SELECT COUNT(*) FROM damage_participant_summaries WHERE encounter_id=?",
                [id],
                |row| row.get::<_, i64>(0)
            )
            .unwrap(),
            FIGHTERS as i64
        );
        assert_eq!(scalar(&db,"SELECT COALESCE(SUM(damage),0) FROM damage_events WHERE source_file='raid-history-fixture'"),history_rows*300);
        assert_eq!(offsets[&log], fs::metadata(&log).unwrap().len());
        if super::ingestion_coordinator::unified_history_enabled() && !canonical {
            let frontier = super::ingestion_coordinator::HistoryFrontier::aligned(
                &db,
                &log.display().to_string(),
            )
            .unwrap()
            .unwrap();
            assert_eq!(frontier.offset, offsets[&log]);
        }
        assert!(!(chart_reads || shell_only) || !chart_times[2].is_empty());
        let meter = serde_json::to_value(
            crate::application::damage_meter::load(&database, id, names.clone()).unwrap(),
        )
        .unwrap();
        if live_model.enabled() && chart_reads {
            assert!(
                live_model.stats().served > 0,
                "the in-memory projection was not exercised"
            );
            assert_eq!(
                meter,
                serde_json::to_value(
                    crate::application::damage_meter::load_with_model(
                        &database,
                        id,
                        names.clone(),
                        &live_model
                    )
                    .unwrap()
                )
                .unwrap()
            );
            assert_eq!(
                serde_json::to_value(
                    crate::application::damage_meter::load_momentum(&database, id).unwrap()
                )
                .unwrap(),
                serde_json::to_value(
                    crate::application::damage_meter::load_momentum_with_model(
                        &database,
                        id,
                        &live_model
                    )
                    .unwrap()
                )
                .unwrap()
            );
        }
        let latest = meter["cumulative"].as_array().unwrap().last().unwrap();
        for name in &names {
            assert_eq!(
                latest["totals"][name],
                json!(expected / FIGHTERS as i64 * 50)
            );
        }
        let p95 = |index: usize| {
            if shell_only && index < 2 {
                return None;
            }
            let mut values = chart_times[index].clone();
            values.sort_by(f64::total_cmp);
            values
                .get((values.len() * 95 / 100).min(values.len().saturating_sub(1)))
                .copied()
        };
        let freshness_p95 = |index: usize| {
            let mut values = chart_freshness[index].clone();
            values.sort_by(f64::total_cmp);
            values
                .get((values.len() * 95 / 100).min(values.len().saturating_sub(1)))
                .copied()
        };
        if chart_reads || shell_only {
            assert_eq!(chart_freshness[2].len(), burst.div_ceil(APPEND));
            if chart_reads {
                assert_eq!(chart_freshness[0].len(), burst.div_ceil(APPEND));
                assert_eq!(chart_freshness[1].len(), burst.div_ceil(APPEND));
            }
        }
        let mut shell_read_ms = Vec::new();
        let mut full_read_ms = Vec::new();
        if chart_reads {
            for index in 0..6 {
                // Alternate order on the same committed database, separate
                // from the ingestion drain measurement above.
                for full in if index % 2 == 0 {
                    [true, false]
                } else {
                    [false, true]
                } {
                    let t = Instant::now();
                    let snapshot = crate::application::data::global_combat_snapshot_with_model(
                        &database,
                        full,
                        Some(&live_model),
                    )
                    .unwrap();
                    let duration_ms = t.elapsed().as_secs_f64() * 1000.0;
                    if full {
                        full_read_ms.push(duration_ms);
                    } else {
                        shell_read_ms.push(duration_ms);
                    }
                    let row = &snapshot["damageEncounters"][0];
                    assert_eq!(row["totalDamage"], json!(expected * 50));
                    assert_eq!(row["players"].as_array().unwrap().len(), FIGHTERS);
                    assert_eq!(row["weapons"], json!(["Fixture shield", "Fixture sword"]));
                }
            }
        }
        let run = json!({"chartReads":chart_reads,"shellOnly":shell_only,"independentCharts":independent_charts,"reuseWriterConnection":reuse_writer,"unifiedHistory":super::ingestion_coordinator::unified_history_enabled(),"weaponLookupIndex":weapon_lookup_index,"generationWriter":crate::application::log_source_identity::generation_writer_enabled(&database),"fighters":FIGHTERS,"historyEncounters":history_rows,"historyDamageEvents":history_rows*6,"databaseBytes":scalar(&db,"PRAGMA page_count")*scalar(&db,"PRAGMA page_size"),"prefillEvents":PREFILL,"burstEvents":burst,"offeredLinesPerSecond":RATE,"drainSeconds":elapsed.as_secs_f64(),"wallLinesPerSecond":burst as f64/elapsed.as_secs_f64(),"peakBacklogBytes":peak_backlog,"maxBatchMs":max_batch_ms,"chartSamples":chart_times.iter().map(Vec::len).collect::<Vec<_>>(),"meterP95Ms":p95(0),"momentumP95Ms":p95(1),"globalP95Ms":p95(2),"appendToMeterP95Ms":freshness_p95(0),"appendToMomentumP95Ms":freshness_p95(1),"appendToGlobalP95Ms":freshness_p95(2),"shellReadMs":shell_read_ms,"fullReadMs":full_read_ms,"finalBacklogBytes":0,"totalDamage":expected*50});
        let priority = database.chart_priority_stats();
        let mut run = run;
        run["chartReadPriority"] = json!(priority.enabled);
        run["chartWriterYields"] = json!(priority.writer_yields);
        run["chartWriterYieldMs"] = json!(priority.writer_yield_ms);
        run["chartBacklogPreemptions"] = json!(priority.backlog_preemptions);
        run["competingHistoryRecords"] = json!(history_records);
        run["competingHistorySeconds"] = json!(history_seconds);
        run["liveCombatModel"] = json!(live_model.enabled());
        run["fastCharts"] = json!(fast_charts);
        run["chartOnlyMeter"] = json!(chart_only_meter);
        run["liveCombatModelStats"] = json!(live_model.stats());
        println!("RAID_LIVE_BURST_PROGRESS {run}");
        runs.push(run);
    }
    println!("RAID_LIVE_BURST_JSON {}", json!(runs));
}

#[test]
fn live_batch_failures_before_first_event_midway_and_at_commit_are_atomic() {
    // A deferred foreign key fails specifically at COMMIT, not during the
    // cursor write. The other triggers fail before and midway through parsing.
    let failures=[
        "CREATE TRIGGER injected_failure BEFORE INSERT ON character_zone_history BEGIN SELECT RAISE(ABORT,'first event'); END;",
        "CREATE TRIGGER injected_failure BEFORE INSERT ON loot_drops BEGIN SELECT RAISE(ABORT,'mid-batch event'); END;",
        "CREATE TABLE test_commit_parent(id INTEGER PRIMARY KEY); CREATE TABLE test_commit_child(parent_id INTEGER REFERENCES test_commit_parent(id) DEFERRABLE INITIALLY DEFERRED); CREATE TRIGGER injected_failure AFTER INSERT ON live_log_cursors BEGIN INSERT INTO test_commit_child VALUES(1); END;",
    ];
    for failure in failures {
        let directory = tempfile::tempdir().unwrap();
        let database = Database::open(directory.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let mut tracker = fixture_tracker(directory.path());
        let log = directory.path().join("eqlog_Tester_P1999Green.txt");
        let content = fixture(0, 1, true);
        fs::write(&log, content.as_bytes()).unwrap();
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        let mut mobs = HashMap::from([(log.clone(), "Prior mob".to_owned())]);
        let db = database.connect().unwrap();
        db.execute_batch(failure).unwrap();
        let tables = [
            "damage_events",
            "damage_encounters",
            "dot_applications",
            "proc_occurrences",
            "loot_drops",
            "live_log_cursors",
        ];
        // A slow debug worker may hit the time budget before the injected
        // statement. Verify the actual failed transaction, including any
        // earlier successful chunks, rather than assuming one giant batch.
        loop {
            let before_offset = offsets[&log];
            let before_mob = mobs[&log].clone();
            let count = |table| scalar(&db, &format!("SELECT COUNT(*) FROM {table}"));
            let before_counts = tables.map(count);
            let before_damage = scalar(&db, "SELECT COALESCE(SUM(damage),0) FROM damage_events");
            if process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker))
                .is_err()
            {
                assert_eq!(offsets[&log], before_offset);
                assert_eq!(mobs[&log], before_mob);
                assert_eq!(tables.map(count), before_counts, "{failure}");
                assert_eq!(
                    scalar(&db, "SELECT COALESCE(SUM(damage),0) FROM damage_events"),
                    before_damage
                );
                break;
            }
            assert!(
                offsets[&log] > before_offset && offsets[&log] < content.len() as u64,
                "injection not reached: {failure}"
            );
        }
        db.execute_batch("DROP TRIGGER injected_failure;").unwrap();
        while offsets[&log] < content.len() as u64 {
            let before_offset = offsets[&log];
            process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker))
                .unwrap();
            assert!(offsets[&log] > before_offset);
        }
        assert_eq!(offsets[&log], content.len() as u64);
        assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM proc_occurrences"), 1);
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM loot_drops"), 1);
    }
}

#[test]
#[ignore = "generation-aware source identity is required before this oracle can pass"]
fn replaced_log_at_same_path_and_size_is_not_the_same_source() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(directory.path().join("loot.db")).unwrap();
    database.migrate().unwrap();
    let log = directory.path().join("eqlog_Tester_P1999Green.txt");
    let rotated = directory.path().join("eqlog_Tester_P1999Green.txt.1");
    let first = b"[Sat Sep 05 10:00:00 2026] You crush a frost giant for 50 points of damage.\n";
    let second = b"[Sat Sep 05 10:00:01 2026] You crush a frost giant for 75 points of damage.\n";
    assert_eq!(first.len(), second.len());
    fs::write(&log, first).unwrap();
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut mobs = HashMap::new();
    process_log_internal(&database, &log, &mut offsets, &mut mobs, None).unwrap();
    fs::rename(&log, &rotated).unwrap();
    fs::write(&log, second).unwrap();
    process_log_internal(&database, &log, &mut offsets, &mut mobs, None).unwrap();
    assert_eq!(
        scalar(
            &database.connect().unwrap(),
            "SELECT SUM(damage) FROM damage_events"
        ),
        125
    );
}

#[test]
#[ignore = "persisted or reconstructed attribution boundary state is required before this oracle can pass"]
fn restart_between_landing_and_melee_preserves_pending_proc() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(directory.path().join("loot.db")).unwrap();
    database.migrate().unwrap();
    let log = directory.path().join("eqlog_Tester_P1999Green.txt");
    let content = fixture(0, 1, true);
    let split = content[..content.find("You crush a frost giant for 40").unwrap()]
        .rfind('\n')
        .unwrap()
        + 1;
    fs::write(&log, &content.as_bytes()[..split]).unwrap();
    let mut tracker = fixture_tracker(directory.path());
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut mobs = HashMap::new();
    process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
    drop(tracker);
    let mut tracker =
        DotTracker::new(SpellCatalog::open(directory.path().join("spells.db")).unwrap());
    fs::write(&log, content.as_bytes()).unwrap();
    let offset = super::initial_live_offset(&database, &log, content.len() as u64).unwrap();
    let mut offsets = HashMap::from([(log.clone(), offset)]);
    let mut mobs = HashMap::new();
    process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
    let db = database.connect().unwrap();
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM proc_occurrences"), 1);
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
}

#[test]
fn shadow_restores_pending_proc_after_restart_and_detects_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let database = Database::open(directory.path().join("loot.db")).unwrap();
    database.migrate().unwrap();
    let log = directory.path().join("eqlog_Tester_P1999Green.txt");
    let content = fixture(0, 1, true);
    let split = content[..content.find("You crush a frost giant for 40").unwrap()]
        .rfind('\n')
        .unwrap()
        + 1;
    fs::write(&log, &content.as_bytes()[..split]).unwrap();
    let mut tracker = fixture_tracker(directory.path());
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut mobs = HashMap::new();
    while offsets[&log] < split as u64 {
        let before = offsets[&log];
        super::process_log_internal_mode(
            &database,
            &log,
            &mut offsets,
            &mut mobs,
            Some(&mut tracker),
            true,
        )
        .unwrap();
        assert!(offsets[&log] > before);
    }
    // Start with a completely new tracker and recover only from the durable cursor.
    drop(tracker);
    let mut tracker =
        DotTracker::new(SpellCatalog::open(directory.path().join("spells.db")).unwrap());
    fs::write(&log, content.as_bytes()).unwrap();
    let offset = super::initial_live_offset(&database, &log, content.len() as u64).unwrap();
    assert_eq!(offset, split as u64);
    let mut offsets = HashMap::from([(log.clone(), offset)]);
    let mut mobs = HashMap::new();
    let db = database.connect().unwrap();
    let before_damage = scalar(&db, "SELECT COALESCE(SUM(damage),0) FROM damage_events");
    db.execute_batch("CREATE TRIGGER shadow_failure BEFORE UPDATE ON live_log_cursors BEGIN SELECT RAISE(ABORT,'shadow cursor failure'); END;").unwrap();
    assert!(super::process_log_internal_mode(
        &database,
        &log,
        &mut offsets,
        &mut mobs,
        Some(&mut tracker),
        true
    )
    .is_err());
    assert_eq!(offsets[&log], offset);
    assert_eq!(
        scalar(&db, "SELECT live_offset FROM log_sources"),
        offset as i64
    );
    assert_eq!(
        scalar(&db, "SELECT COALESCE(SUM(damage),0) FROM damage_events"),
        before_damage
    );
    db.execute_batch("DROP TRIGGER shadow_failure;").unwrap();
    while offsets[&log] < content.len() as u64 {
        let before = offsets[&log];
        super::process_log_internal_mode(
            &database,
            &log,
            &mut offsets,
            &mut mobs,
            Some(&mut tracker),
            true,
        )
        .unwrap();
        assert!(offsets[&log] > before);
    }
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM proc_occurrences"), 1);
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM log_sources"), 1);
    assert_eq!(
        scalar(&db, "SELECT MAX(live_offset) FROM log_sources"),
        content.len() as i64
    );
    assert_eq!(
        scalar(&db, "SELECT SUM(mismatch_count) FROM log_sources"),
        0
    );
    fs::rename(&log, directory.path().join("eqlog_Tester_P1999Green.txt.1")).unwrap();
    fs::write(&log, vec![b'x'; content.len()]).unwrap();
    super::process_log_internal_mode(
        &database,
        &log,
        &mut offsets,
        &mut mobs,
        Some(&mut tracker),
        true,
    )
    .unwrap();
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM log_sources"), 2);
    assert_eq!(
        scalar(
            &db,
            "SELECT live_offset FROM log_sources ORDER BY id DESC LIMIT 1"
        ),
        0
    );
    assert_eq!(
        scalar(&db, "SELECT SUM(mismatch_count) FROM log_sources"),
        1
    );
    // Shadow mode detects but never rewrites or reallocates existing event keys.
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
}

#[test]
fn scanner_shadow_shares_generation_and_checks_same_size_replacement_in_directory() {
    crate::application::log_source_identity::with_shadow_for_test(|| {
        for history_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let database = Database::open(dir.path().join("loot.db")).unwrap();
            database.migrate().unwrap();
            let log = dir.path().join("eqlog_Tester_P1999Green.txt");
            let content = fixture(0, 1, true);
            fs::write(&log, content.as_bytes()).unwrap();
            let db = database.connect().unwrap();
            let mut live_tracker = fixture_tracker(dir.path());
            let mut history_tracker =
                DotTracker::new(SpellCatalog::open(dir.path().join("spells.db")).unwrap());
            let mut offsets = HashMap::from([(log.clone(), 0)]);
            let mut mobs = HashMap::new();
            let mut live = || {
                while offsets[&log] < content.len() as u64 {
                    let before = offsets[&log];
                    process_log_internal(
                        &database,
                        &log,
                        &mut offsets,
                        &mut mobs,
                        Some(&mut live_tracker),
                    )
                    .unwrap();
                    assert!(offsets[&log] > before);
                }
            };
            let mut history = || {
                super::scan_history_file(&database, &log).unwrap();
                super::scan_experience_backfill_file(&database, &log).unwrap();
                super::scan_death_report_file(&database, &log).unwrap();
                super::scan_damage_file_with_dots(&database, &log, &mut history_tracker).unwrap();
            };
            if history_first {
                history();
                live();
            } else {
                live();
                history();
            }
            assert_eq!(scalar(&db, "SELECT COUNT(*) FROM log_sources"), 1);
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM log_source_scanner_cursors"),
                4
            );
            assert_eq!(
                scalar(
                    &db,
                    "SELECT MIN(byte_offset) FROM log_source_scanner_cursors"
                ),
                content.len() as i64
            );
            assert_eq!(
                scalar(&db, "SELECT live_offset FROM log_sources"),
                content.len() as i64
            );
            assert_eq!(
                scalar(&db, "SELECT verified_offset FROM log_source_scan_state"),
                content.len() as i64
            );
            assert_eq!(
                scalar(
                    &db,
                    "SELECT SUM(mismatch_count) FROM log_source_scanner_cursors"
                ),
                0
            );
            assert_eq!(
                scalar(&db, "SELECT SUM(mismatch_count) FROM log_sources"),
                0
            );
            assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
            assert_eq!(scalar(&db, "SELECT COUNT(*) FROM damage_events"), 6);
            assert_eq!(scalar(&db, "SELECT COUNT(*) FROM loot_drops"), 1);
            assert_eq!(
                scalar(&db, "SELECT COUNT(*) FROM experience_gain_events"),
                1
            );
            assert_eq!(scalar(&db, "SELECT COUNT(*) FROM cleric_heal_calls"), 1);
            // No legacy scanner needs work by size. The directory safety
            // observation must still recognize this same-size replacement.
            fs::write(&log, vec![b'x'; content.len()]).unwrap();
            super::scan_history_directory(&database, dir.path()).unwrap();
            assert_eq!(scalar(&db, "SELECT COUNT(*) FROM log_sources"), 2);
            assert_eq!(scalar(&db,"SELECT COUNT(*) FROM log_source_scanner_cursors WHERE source_id=(SELECT MAX(id) FROM log_sources) AND byte_offset=0 AND mismatch_count=1"),4);
            assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
        }
    });
}

#[test]
fn scanner_cursor_and_fingerprint_rollback_with_legacy_transaction() {
    crate::application::log_source_identity::with_shadow_for_test(|| {
        let dir = tempfile::tempdir().unwrap();
        let database = Database::open(dir.path().join("loot.db")).unwrap();
        database.migrate().unwrap();
        let log = dir.path().join("eqlog_Tester_P1999Green.txt");
        let first = "[Sat Sep 05 10:00:00 2026] You have entered Old Sebilis.\n";
        fs::write(&log, first.repeat(20)).unwrap();
        super::scan_history_file(&database, &log).unwrap();
        let db = database.connect().unwrap();
        let initial = scalar(&db, "SELECT byte_offset FROM log_source_scanner_cursors");
        let initial_rows = scalar(&db, "SELECT COUNT(*) FROM character_zone_history");
        let original_hash: Vec<u8> = db
            .query_row("SELECT checkpoint FROM log_source_scan_state", [], |row| {
                row.get(0)
            })
            .unwrap();
        OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(
                "[Sat Sep 05 10:00:01 2026] You have entered Kael Drakkel.\n"
                    .repeat(20)
                    .as_bytes(),
            )
            .unwrap();
        db.execute_batch("CREATE TRIGGER scanner_failure BEFORE UPDATE ON log_history_cursors BEGIN SELECT RAISE(ABORT,'injected scanner failure'); END;").unwrap();
        assert!(super::scan_history_file(&database, &log).is_err());
        assert_eq!(
            scalar(&db, "SELECT byte_offset FROM log_source_scanner_cursors"),
            initial
        );
        assert_eq!(
            scalar(&db, "SELECT verified_offset FROM log_source_scan_state"),
            initial
        );
        assert_eq!(
            scalar(&db, "SELECT byte_offset FROM log_history_cursors"),
            initial
        );
        assert_eq!(
            scalar(&db, "SELECT COUNT(*) FROM character_zone_history"),
            initial_rows
        );
        assert_eq!(
            db.query_row("SELECT checkpoint FROM log_source_scan_state", [], |row| {
                row.get::<_, Vec<u8>>(0)
            })
            .unwrap(),
            original_hash
        );
        db.execute_batch("DROP TRIGGER scanner_failure;").unwrap();
        super::scan_history_file(&database, &log).unwrap();
        let end = fs::metadata(&log).unwrap().len() as i64;
        assert_eq!(
            scalar(&db, "SELECT byte_offset FROM log_source_scanner_cursors"),
            end
        );
        assert_eq!(
            scalar(&db, "SELECT verified_offset FROM log_source_scan_state"),
            end
        );
        assert_eq!(
            scalar(&db, "SELECT COUNT(*) FROM character_zone_history"),
            initial_rows + 20
        );
    });
}

#[test]
fn canonical_live_writer_recovers_replacement_alias_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("loot.db");
    let database = open_fixture_database(&db_path, true);
    let legacy = open_fixture_database(&dir.path().join("legacy.db"), false);
    assert!(crate::application::log_source_identity::generation_writer_enabled(&database));
    assert!(!crate::application::log_source_identity::generation_writer_enabled(&legacy));
    std::thread::scope(|scope| {
        let canonical = database.clone();
        let legacy = legacy.clone();
        scope
            .spawn(move || {
                assert!(
                    crate::application::log_source_identity::generation_writer_enabled(&canonical)
                );
                assert!(
                    !crate::application::log_source_identity::generation_writer_enabled(&legacy)
                );
            })
            .join()
            .unwrap();
    });
    let log = dir.path().join("eqlog_Tester_P1999Green.txt");
    let rotated = dir.path().join("eqlog_Tester_P1999Green.txt.1");
    let first = fixture(0, 1, true);
    let second = fixture(1, 1, true);
    assert_eq!(first.len(), second.len());
    fs::write(&log, first.as_bytes()).unwrap();
    let mut tracker = fixture_tracker(dir.path());
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut mobs = HashMap::new();
    // A busy workstation can exhaust the transaction time budget even
    // for one short fight. Drain bounded batches, but keep the exact
    // cursor and event oracles below.
    while offsets[&log] < first.len() as u64 {
        let before = offsets[&log];
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
        assert!(offsets[&log] > before);
    }
    assert_eq!(offsets[&log], first.len() as u64);
    let db = database.connect().unwrap();
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
    db.execute("UPDATE damage_encounters SET is_protected=1", [])
        .unwrap();
    db.execute("INSERT INTO purged_damage_encounter_ranges(source_file,first_source_offset,last_source_offset,character_name,mob_name,started_at) VALUES(?,0,?,'Tester','a frost giant','2026-09-05 10:00:00')",rusqlite::params![log.display().to_string(),first.len()]).unwrap();
    fs::rename(&log, &rotated).unwrap();
    fs::write(&log, second.as_bytes()).unwrap();
    let change =
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
    assert!(change.backlog);
    assert_eq!(offsets[&log], 0);
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
    // Restart mid-proc in the new opaque namespace.
    let split = second[..second.find("You crush a frost giant for 40").unwrap()]
        .rfind('\n')
        .unwrap()
        + 1;
    fs::write(&log, &second.as_bytes()[..split]).unwrap();
    while offsets[&log] < split as u64 {
        let before = offsets[&log];
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
        assert!(offsets[&log] > before);
    }
    assert_eq!(offsets[&log], split as u64);
    // Resume the new namespace from an actual SQLite online backup, not
    // merely from the same open file. Keep the original fixture untouched.
    let recovery_path = dir.path().join("recovery.db");
    let original_damage = scalar(&db, "SELECT SUM(damage) FROM damage_events");
    let mut recovered = Connection::open(&recovery_path).unwrap();
    rusqlite::backup::Backup::new(&db, &mut recovered)
        .unwrap()
        .run_to_completion(64, Duration::from_millis(1), None)
        .unwrap();
    drop(recovered);
    drop(tracker);
    drop(db);
    drop(database);
    fs::write(&log, second.as_bytes()).unwrap();
    let database = Database::open(&recovery_path).unwrap();
    database.migrate().unwrap();
    assert!(crate::application::log_source_identity::generation_writer_enabled(&database));
    let mut tracker = DotTracker::new(SpellCatalog::open(dir.path().join("spells.db")).unwrap());
    let cursor = super::initial_live_offset(&database, &log, second.len() as u64).unwrap();
    let mut offsets = HashMap::from([(log.clone(), cursor), (rotated.clone(), 0)]);
    let mut mobs = HashMap::new();
    assert_eq!(cursor, split as u64);
    let db = database.connect().unwrap();
    let before = scalar(&db, "SELECT SUM(damage) FROM damage_events");
    db.execute_batch("CREATE TRIGGER canonical_cursor_failure BEFORE UPDATE OF live_offset ON log_sources BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
    assert!(
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).is_err()
    );
    assert_eq!(offsets[&log], cursor);
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), before);
    assert_eq!(
        scalar(
            &db,
            "SELECT live_offset FROM log_sources ORDER BY id DESC LIMIT 1"
        ),
        cursor as i64
    );
    db.execute_batch("DROP TRIGGER canonical_cursor_failure;")
        .unwrap();
    while offsets[&log] < second.len() as u64 {
        let before = offsets[&log];
        process_log_internal(&database, &log, &mut offsets, &mut mobs, Some(&mut tracker)).unwrap();
        assert!(offsets[&log] > before);
    }
    assert_eq!(offsets[&log], second.len() as u64);
    // Reading the original generation at its rotated alias must not
    // reinsert events or inherit the current file's attribution state.
    process_log_internal(
        &database,
        &rotated,
        &mut offsets,
        &mut mobs,
        Some(&mut tracker),
    )
    .unwrap();
    assert_eq!(offsets[&rotated], first.len() as u64);
    let db = database.connect().unwrap();
    for (sql, expected) in [
        ("SELECT COUNT(*) FROM log_sources", 2),
        ("SELECT COUNT(*) FROM live_log_cursors", 0),
        ("SELECT COUNT(*) FROM damage_encounters", 2),
        ("SELECT SUM(damage) FROM damage_events", 750),
        ("SELECT COUNT(*) FROM damage_events", 12),
        ("SELECT COUNT(*) FROM proc_occurrences", 2),
        ("SELECT COUNT(*) FROM dot_applications", 2),
        ("SELECT COUNT(*) FROM loot_drops", 2),
        ("SELECT COUNT(*) FROM experience_gain_events", 2),
        ("SELECT COUNT(*) FROM cleric_heal_calls", 2),
        (
            "SELECT SUM(key_mismatch_count) FROM log_source_event_keys",
            0,
        ),
        ("SELECT SUM(mismatch_count) FROM log_sources", 0),
    ] {
        assert_eq!(scalar(&db, sql), expected, "{sql}");
    }
    let original = Connection::open(&db_path).unwrap();
    assert_eq!(
        scalar(&original, "SELECT SUM(damage) FROM damage_events"),
        original_damage
    );
    assert_eq!(
        scalar(
            &original,
            "SELECT live_offset FROM log_sources ORDER BY id DESC LIMIT 1"
        ),
        split as i64
    );
    for connection in [&original, &db] {
        assert_eq!(
            connection
                .query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        assert_eq!(
            scalar(connection, "SELECT COUNT(*) FROM pragma_foreign_key_check"),
            0
        );
    }
}

#[test]
fn canonical_scanners_reconcile_rotated_history_and_rebuild_group_context() {
    for history_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let database = open_fixture_database(&dir.path().join("loot.db"), true);
        let log = dir.path().join("eqlog_Tester_P1999Green.txt");
        let rotated = dir.path().join("eqlog_Tester_P1999Green.txt.1");
        let alias = dir.path().join("eqlog_Tester_P1999Green.txt.2");
        let mut first = fixture(0, 1, true);
        first.push_str("[Sat Sep  5 10:00:14 2026] You have been slain by a frost giant!\n");
        let mut second = fixture(1, 1, true);
        second.push_str("[Sat Sep  5 10:00:34 2026] You have been slain by a frost giant!\n");
        assert_eq!(first.len(), second.len());
        fs::write(&log, first.as_bytes()).unwrap();
        let mut live_tracker = fixture_tracker(dir.path());
        let mut offsets = HashMap::from([(log.clone(), 0)]);
        let mut mobs = HashMap::new();
        let scan_full = || {
            let mut history_tracker =
                DotTracker::new(SpellCatalog::open(dir.path().join("spells.db")).unwrap());
            super::scan_history_file(&database, &log).unwrap();
            super::scan_experience_backfill_file(&database, &log).unwrap();
            super::scan_death_report_file(&database, &log).unwrap();
            super::scan_damage_file_with_dots(&database, &log, &mut history_tracker).unwrap();
        };
        if history_first {
            scan_full();
        }
        while offsets[&log] < first.len() as u64 {
            let before = offsets[&log];
            // Even an explicit coordinator opt-in must not write physical
            // historical frontiers in canonical fixture mode.
            super::process_log_internal_session_with_history(
                &database,
                &log,
                &mut offsets,
                &mut mobs,
                Some(&mut live_tracker),
                false,
                None,
                true,
            )
            .unwrap();
            assert!(offsets[&log] > before);
        }
        if !history_first {
            assert_eq!(
                scalar(
                    &database.connect().unwrap(),
                    "SELECT COUNT(*) FROM log_history_cursors"
                ),
                0
            );
            scan_full();
        }
        fs::rename(&log, &rotated).unwrap();
        fs::hard_link(&rotated, &alias).unwrap();
        fs::write(&log, second.as_bytes()).unwrap();
        // All physical-path legacy cursors are already at this size.
        // The directory pass must still find and scan the new generation.
        super::scan_history_directory(&database, dir.path()).unwrap();
        let db = database.connect().unwrap();
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM log_sources"), 2);
        assert_eq!(
            scalar(&db, "SELECT COUNT(*) FROM log_source_scanner_cursors"),
            8
        );
        assert_eq!(
            scalar(
                &db,
                "SELECT MIN(byte_offset) FROM log_source_scanner_cursors"
            ),
            second.len() as i64
        );
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM death_reports"), 2);
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM activity_loot_history"), 2);
        assert_eq!(
            scalar(&db, "SELECT COUNT(*) FROM experience_gain_events"),
            2
        );
        let change = process_log_internal(
            &database,
            &log,
            &mut offsets,
            &mut mobs,
            Some(&mut live_tracker),
        )
        .unwrap();
        assert!(change.backlog);
        while offsets[&log] < second.len() as u64 {
            let before = offsets[&log];
            process_log_internal(
                &database,
                &log,
                &mut offsets,
                &mut mobs,
                Some(&mut live_tracker),
            )
            .unwrap();
            assert!(offsets[&log] > before);
        }
        let rows = db.prepare("SELECT encounter_id,source_file,source_offset,attack_kind,damage,attacker_name,happened_at FROM damage_events ORDER BY id").unwrap().query_map([],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?,row.get::<_,i64>(2)?,row.get::<_,String>(3)?,row.get::<_,i64>(4)?,row.get::<_,String>(5)?,row.get::<_,String>(6)?))).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
        assert_eq!(
            scalar(&db, "SELECT SUM(damage) FROM damage_events"),
            750,
            "{rows:?}"
        );
        let encounters = db.prepare("SELECT id,source_file,mob_name,first_source_offset,last_source_offset,outcome,total_damage FROM damage_encounters ORDER BY id").unwrap().query_map([],|row|Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?,row.get::<_,String>(2)?,row.get::<_,i64>(3)?,row.get::<_,i64>(4)?,row.get::<_,String>(5)?,row.get::<_,i64>(6)?))).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
        assert_eq!(encounters.len(), 2, "{encounters:?}");
        assert!(
            encounters
                .iter()
                .all(|entry| entry.5 == "slain" && entry.6 == 375),
            "{encounters:?}"
        );
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM proc_occurrences"), 2);
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM cleric_heal_calls"), 2);
        // Explicit group rebuild must clear the current generation, not
        // the unrelated old path, and not clear an alias twice.
        db.execute("INSERT INTO app_settings(key,value) VALUES('logs_directory',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",[dir.path().display().to_string()]).unwrap();
        db.execute("DELETE FROM experience_gain_group_members", [])
            .unwrap();
        super::rebuild_experience_history(&database, |_| {}).unwrap();
        assert_eq!(
            scalar(&db, "SELECT COUNT(*) FROM experience_gain_events"),
            2
        );
        assert_eq!(
            scalar(&db, "SELECT COUNT(*) FROM experience_gain_group_members"),
            4
        );
        super::scan_history_directory(&database, dir.path()).unwrap();
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM death_reports"), 2);
        assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 750);
        assert_eq!(
            scalar(
                &db,
                "SELECT SUM(mismatch_count) FROM log_source_scanner_cursors"
            ),
            0
        );
        assert_eq!(
            scalar(
                &db,
                "SELECT SUM(key_mismatch_count) FROM log_source_event_keys"
            ),
            0
        );
    }
}

#[test]
fn canonical_damage_scanner_resumes_persisted_attribution_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("loot.db");
    let database = open_fixture_database(&db_path, true);
    let log = dir.path().join("eqlog_Tester_P1999Green.txt");
    let content = fixture(0, 1, true);
    let split = content[..content.find("You crush a frost giant for 40").unwrap()]
        .rfind('\n')
        .unwrap()
        + 1;
    fs::write(&log, &content.as_bytes()[..split]).unwrap();
    let mut tracker = fixture_tracker(dir.path());
    super::scan_damage_file_with_dots(&database, &log, &mut tracker).unwrap();
    let db = database.connect().unwrap();
    assert_eq!(
        scalar(&db, "SELECT byte_offset FROM log_source_damage_boundaries"),
        split as i64
    );
    drop(tracker);
    drop(db);
    drop(database);
    let database = Database::open(&db_path).unwrap();
    assert!(crate::application::log_source_identity::generation_writer_enabled(&database));
    let db = database.connect().unwrap();
    fs::write(&log, content.as_bytes()).unwrap();
    let mut tracker = DotTracker::new(SpellCatalog::open(dir.path().join("spells.db")).unwrap());
    db.execute_batch("CREATE TRIGGER historical_boundary_failure BEFORE UPDATE ON damage_scan_cursors BEGIN SELECT RAISE(ABORT,'fixture failure'); END;").unwrap();
    assert!(super::scan_damage_file_with_dots(&database, &log, &mut tracker).is_err());
    assert_eq!(
        scalar(&db, "SELECT byte_offset FROM log_source_damage_boundaries"),
        split as i64
    );
    db.execute_batch("DROP TRIGGER historical_boundary_failure;")
        .unwrap();
    super::scan_damage_file_with_dots(&database, &log, &mut tracker).unwrap();
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM proc_occurrences"), 1);
    assert_eq!(
        scalar(&db, "SELECT byte_offset FROM log_source_damage_boundaries"),
        content.len() as i64
    );
    let query_plan: String=db.query_row("EXPLAIN QUERY PLAN SELECT id,last_source_offset FROM damage_encounters WHERE source_file=?1 AND character_name=?2 COLLATE NOCASE AND mob_name=?3 COLLATE NOCASE AND first_source_offset<=?4 ORDER BY first_source_offset DESC LIMIT 1",rusqlite::params![log.display().to_string(),"Tester","a frost giant",0],|row|row.get(3)).unwrap();
    assert!(
        query_plan.contains("idx_damage_encounters_source_target_start"),
        "{query_plan}"
    );
}

#[test]
fn proposed_generation_key_separates_reused_offsets_and_preserved_ranges() {
    use crate::application::log_source_identity as identity;
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(dir.path().join("loot.db")).unwrap();
    database.migrate().unwrap();
    let log = dir.path().join("eqlog_Tester_P1999Green.txt");
    let mut first = fixture(0, 1, true);
    first.push_str("extra trailing old log line\n");
    fs::write(&log, first.as_bytes()).unwrap();
    let mut tracker = fixture_tracker(dir.path());
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut mobs = HashMap::new();
    while offsets[&log] < first.len() as u64 {
        let before = offsets[&log];
        super::process_log_internal_mode(
            &database,
            &log,
            &mut offsets,
            &mut mobs,
            Some(&mut tracker),
            true,
        )
        .unwrap();
        assert!(offsets[&log] > before);
    }
    let source = log.display().to_string();
    let mut db = database.connect().unwrap();
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 375);
    db.execute("UPDATE damage_encounters SET is_protected=1", [])
        .unwrap();
    db.execute("INSERT INTO purged_damage_encounter_ranges(source_file,first_source_offset,last_source_offset,character_name,mob_name,started_at) VALUES(?,0,?,'Tester','a frost giant','2026-09-05 10:00:00')",rusqlite::params![source,first.len()]).unwrap();
    let second = fixture(1, 1, true);
    assert!(second.len() < first.len());
    fs::write(&log, second.as_bytes()).unwrap();
    let mut file = fs::File::open(&log).unwrap();
    let tx = db.transaction().unwrap();
    let generation =
        identity::observe(&tx, &mut file, &source, "Tester", second.len() as u64, 0).unwrap();
    assert_eq!(generation.offset, 0);
    assert!(!generation.agrees(0)); // offset alone is not parity
    let proposed: String = tx
        .query_row(
            "SELECT event_key FROM log_source_event_keys WHERE source_id=?",
            [generation.id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(proposed.starts_with(identity::EVENT_KEY_PREFIX));
    assert_eq!(
        scalar(
            &tx,
            "SELECT SUM(key_mismatch_count) FROM log_source_event_keys"
        ),
        1
    );
    assert!(!super::load_suppressed_combat_ranges(&tx, &source, 0)
        .unwrap()
        .is_empty());
    assert!(super::load_suppressed_combat_ranges(&tx, &proposed, 0)
        .unwrap()
        .is_empty());
    // Prospective namespace parity only: exercise the ordinary production
    // event writer under the immutable proposed key in the disposable fixture.
    // The actual watcher does not select this key yet.
    let mut tracker = DotTracker::new(SpellCatalog::open(dir.path().join("spells.db")).unwrap());
    let mut mobs = HashMap::new();
    let mut offset = 0i64;
    for raw in second.split_inclusive('\n') {
        let line = raw.trim_end_matches(['\r', '\n']);
        let envelope = parse_envelope(line);
        let event = envelope.and_then(|(at, body)| super::parse_event_body(at, body, "Tester"));
        if let Some(event) = event.as_ref() {
            super::apply_event(
                &tx, &log, &proposed, "Tester", offset, line, event, None, &mut mobs,
            )
            .unwrap();
        }
        if let Some(envelope) = envelope {
            tracker
                .process_envelope(
                    &tx,
                    &proposed,
                    offset,
                    envelope,
                    line,
                    "Tester",
                    event.as_ref(),
                )
                .unwrap();
        }
        offset += raw.len() as i64;
    }
    identity::commit_boundary(
        &tx,
        &generation,
        &mut file,
        offset as u64,
        second.as_bytes(),
        None,
        None,
    )
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM damage_encounters"), 2);
    assert_eq!(scalar(&db, "SELECT SUM(damage) FROM damage_events"), 750);
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM damage_events"), 12);
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM proc_occurrences"), 2);
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM dot_applications"), 2);
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM loot_drops"), 2);
    assert_eq!(
        scalar(&db, "SELECT COUNT(*) FROM experience_gain_events"),
        2
    );
    assert_eq!(scalar(&db, "SELECT COUNT(*) FROM cleric_heal_calls"), 2);
    assert_eq!(
        scalar(
            &db,
            "SELECT COUNT(*) FROM damage_encounters WHERE is_protected=1"
        ),
        1
    );
    let second_id: i64 = db
        .query_row(
            "SELECT id FROM damage_encounters WHERE source_file=?",
            [&proposed],
            |r| r.get(0),
        )
        .unwrap();
    let evidence = serde_json::to_value(
        crate::application::proc_evidence::load(&database, second_id, "Tester").unwrap(),
    )
    .unwrap();
    assert_eq!(evidence["occurrences"][0]["evidenceSource"], "source-log");
}

#[test]
#[ignore = "opt-in performance benchmark; disposable database"]
fn mixed_live_ingestion_baseline() {
    let canonical = std::env::var("ELT_BENCH_GENERATION_WRITER").as_deref() == Ok("1");
    if canonical {
        assert!(
            crate::application::log_source_identity::enabled(),
            "Enable historical shadow checks for this mixed benchmark"
        );
    }
    run_mixed_live_ingestion_baseline(canonical);
}

fn run_mixed_live_ingestion_baseline(canonical: bool) {
    // 142,858 rounds are required for the ten-minute 5,000-lines/sec gate.
    // Keep the opt-in fixture bounded even when environment input is invalid.
    let endurance = std::env::var("ELT_BENCH_ENDURANCE").as_deref() == Ok("1");
    let rounds = if endurance {
        setting("ELT_BENCH_ROUNDS", ENDURANCE_ROUNDS, 1, ENDURANCE_ROUNDS)
    } else {
        setting("ELT_BENCH_ROUNDS", 300, 1, 150_000)
    };
    let batch_rounds = setting("ELT_BENCH_BATCH_ROUNDS", 10, 1, 1000);
    let offered_rate = setting(
        "ELT_BENCH_RATE",
        if endurance { 1000 } else { 0 },
        0,
        20_000,
    );
    let overlap = std::env::var("ELT_BENCH_OVERLAP").as_deref() == Ok("1");
    let concurrent = std::env::var("ELT_BENCH_ASYNC").as_deref() == Ok("1");
    let contention = concurrent && std::env::var("ELT_BENCH_CONTENTION").as_deref() == Ok("1");
    let real_notifications = concurrent && std::env::var("ELT_BENCH_NOTIFY").as_deref() == Ok("1");
    let source_shadow = crate::application::log_source_identity::enabled();
    let lines = rounds * LINES_PER_FIGHT;
    if endurance {
        assert!(offered_rate == 1000 && concurrent && contention && overlap, "endurance requires 1,000 lines/sec, independent production, competing writers and overlapping spell fixture");
    }
    let directory = mixed_fixture_directory(endurance, lines);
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

    let database = open_fixture_database(&directory.path().join("loot.db"), canonical);
    // Isolate the cost of closing the last SQLite handle between batches
    // without changing the parser or reusing prepared statements. This is
    // benchmark-only until the restore/restart lifecycle is coordinated.
    let keep_connection_open =
        std::env::var("ELT_BENCH_KEEP_CONNECTION_OPEN").as_deref() == Ok("1");
    let reuse_writer_connection =
        std::env::var("ELT_BENCH_REUSE_WRITER_CONNECTION").as_deref() == Ok("1");
    assert!(
        !(keep_connection_open && reuse_writer_connection),
        "choose either idle handle or writer reuse for an isolated comparison"
    );
    let _idle_connection = keep_connection_open.then(|| {
        let connection = database.connect().unwrap();
        assert_eq!(
            scalar(&connection, "SELECT 1 FROM schema_migrations LIMIT 1"),
            1
        );
        assert!(connection.is_autocommit());
        connection
    });
    let mut reusable_connection = reuse_writer_connection.then(|| database.connect().unwrap());
    let direct_spell_index =
        std::env::var("ELT_BENCH_DISABLE_METER_SPELL_INDEX").as_deref() != Ok("1");
    if !direct_spell_index {
        // Control only: this test created a new disposable database and does
        // not invoke chart reads. Never alter the user's index or schema.
        database
            .connect()
            .unwrap()
            .execute_batch("DROP INDEX idx_damage_events_meter_direct_spell;")
            .unwrap();
    }
    let mut tracker = fixture_tracker(directory.path());
    let log_folder = directory.path().join("logs");
    fs::create_dir(&log_folder).unwrap();
    let log = log_folder.join("eqlog_Tester_P1999Green.txt");
    fs::write(&log, []).unwrap();
    let mut writer = OpenOptions::new().append(true).open(&log).unwrap();
    let mut offsets = HashMap::from([(log.clone(), 0)]);
    let mut last_mob = HashMap::new();
    let history_log = directory.path().join("eqlog_HistoryFixture_P1999Green.txt");
    const HISTORY_LINES: usize = 100_000;
    if contention {
        fs::write(
            &history_log,
            "[Sat Sep 05 10:00:00 2026] You have entered Old Sebilis.\n".repeat(HISTORY_LINES),
        )
        .unwrap();
    }
    let (wake_tx, wake_rx) = super::coalescing_watch_channel();
    let pending = Arc::new(Mutex::new(super::PendingWatchWork::default()));
    let _watcher = if real_notifications {
        let callback_pending = Arc::clone(&pending);
        let mut watcher =
            notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
                callback_pending.lock().unwrap().observe(event);
                let wake = wake_tx.try_send(());
                ingestion_metrics::notification(matches!(wake, Err(mpsc::TrySendError::Full(_))));
            })
            .unwrap();
        watcher
            .watch(&log_folder, notify::RecursiveMode::NonRecursive)
            .unwrap();
        Some(watcher)
    } else {
        None
    };
    let initial_metrics = ingestion_metrics::snapshot();
    let start = Instant::now();
    let mut service = Duration::ZERO;
    let mut waits = Vec::new();
    let mut interactive_waits = Vec::new();
    let mut historical_records = 0;
    let mut peak_observed_backlog_bytes = 0_u64;
    let mut export_notification_seen = false;
    if concurrent {
        // An independent producer keeps appending even when the consumer is
        // busy. Markers record the instant each append was fully available.
        std::thread::scope(|scope| {
            let (stop_tx, stop_rx) = mpsc::channel::<()>();
            let interactive_database = &database;
            let interactive = contention.then(||scope.spawn(move || {
                let mut waits=Vec::new();
                while matches!(stop_rx.recv_timeout(Duration::from_millis(150)),Err(mpsc::RecvTimeoutError::Timeout)) {
                    let waiting=Instant::now();
                    let _guard=interactive_database.writer_guard();
                    waits.push(waiting.elapsed());
                    interactive_database.connect().unwrap().execute("INSERT INTO app_settings(key,value) VALUES('benchmark_interactive','1') ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1",[]).unwrap();
                }
                waits
            }));
            let historical = contention.then(|| {
                let database = &database;
                let history_log = &history_log;
                scope.spawn(move || {
                    if super::ingestion_coordinator::unified_history_enabled()
                        && !source_shadow
                        && !canonical
                    {
                        let (inserted, complete) =
                            super::ingestion_coordinator::scan_aligned(database, history_log)
                                .unwrap();
                        assert!(complete);
                        inserted
                    } else {
                        super::scan_history_file(database, history_log).unwrap()
                    }
                })
            });
            let (tx, rx) = mpsc::channel();
            let export_fixture = log_folder.join("Tester-Inventory.txt");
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
                    if real_notifications && first == 0 {
                        fs::write(&export_fixture, b"benchmark notification only\n").unwrap();
                    }
                    end += content.len() as u64;
                    if tx.send((end, Instant::now())).is_err() {
                        return;
                    }
                }
            });
            let mut markers = VecDeque::new();
            let mut disconnected = false;
            let mut last_progress = Instant::now();
            let mut backlog = false;
            loop {
                if !real_notifications && markers.is_empty() && !disconnected {
                    match rx.recv() {
                        Ok(marker) => markers.push_back(marker),
                        Err(_) => disconnected = true,
                    }
                }
                loop {
                    match rx.try_recv() {
                        Ok(marker) => markers.push_back(marker),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
                if markers.is_empty() && disconnected {
                    break;
                }
                if real_notifications && !backlog {
                    if wake_rx.recv_timeout(Duration::from_secs(2)).is_ok() {
                        std::thread::sleep(Duration::from_millis(150));
                    }
                    let _ = wake_rx.try_recv();
                    let work = std::mem::take(&mut *pending.lock().unwrap());
                    export_notification_seen |= work.exports;
                    // Markers are for timing only, not wakeup. A write may have
                    // completed during the notification's coalescing delay.
                    while let Ok(marker) = rx.try_recv() {
                        markers.push_back(marker);
                    }
                }
                peak_observed_backlog_bytes = peak_observed_backlog_bytes.max(
                    fs::metadata(&log)
                        .unwrap()
                        .len()
                        .saturating_sub(offsets[&log]),
                );
                let processing = Instant::now();
                let changes = super::process_log_internal_session(
                    &database,
                    &log,
                    &mut offsets,
                    &mut last_mob,
                    Some(&mut tracker),
                    source_shadow,
                    reusable_connection.as_mut(),
                )
                .unwrap();
                backlog = changes.backlog;
                let committed = Instant::now();
                service += committed.duration_since(processing);
                while markers
                    .front()
                    .is_some_and(|(end, _)| *end <= offsets[&log])
                {
                    let (_, available) = markers.pop_front().unwrap();
                    waits.push(committed.saturating_duration_since(available));
                }
                if last_progress.elapsed() >= Duration::from_secs(30) {
                    if endurance {
                        let free = fixture_available_disk_bytes(directory.path())
                            .expect("could not verify remaining endurance disk capacity");
                        assert!(
                            free >= ENDURANCE_DISK_RESERVE,
                            "stopping disposable endurance fixture to preserve 10 GiB free space"
                        );
                    }
                    println!("INGESTION_BENCHMARK_PROGRESS committed_append_batches={} total_append_batches={} committed_bytes={} elapsed_seconds={:.1}",waits.len(),rounds.div_ceil(batch_rounds),offsets[&log],start.elapsed().as_secs_f64());
                    last_progress = Instant::now();
                }
            }
            let _ = stop_tx.send(());
            if let Some(worker) = interactive {
                interactive_waits = worker.join().unwrap();
            }
            if let Some(worker) = historical {
                historical_records = worker.join().unwrap();
                assert_eq!(historical_records, HISTORY_LINES);
            }
            if real_notifications {
                export_notification_seen |= pending.lock().unwrap().exports;
                assert!(
                    export_notification_seen,
                    "real export notification was not observed"
                );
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
            peak_observed_backlog_bytes = peak_observed_backlog_bytes.max(
                fs::metadata(&log)
                    .unwrap()
                    .len()
                    .saturating_sub(offsets[&log]),
            );
            let available = Instant::now();
            let mut changed = false;
            loop {
                let changes = super::process_log_internal_session(
                    &database,
                    &log,
                    &mut offsets,
                    &mut last_mob,
                    Some(&mut tracker),
                    source_shadow,
                    reusable_connection.as_mut(),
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
    let generation_writer =
        crate::application::log_source_identity::generation_writer_enabled(&database);
    let persisted_offset = if generation_writer {
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM live_log_cursors"), 0);
        scalar(&db, "SELECT MAX(live_offset) FROM log_sources")
    } else {
        scalar(&db, "SELECT byte_offset FROM live_log_cursors")
    };
    assert_eq!(
        scalar(
            &db,
            "SELECT CAST(value AS INTEGER) FROM app_settings WHERE key='active_log_offset'"
        ),
        persisted_offset
    );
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
    if super::ingestion_coordinator::unified_history_enabled() && !source_shadow && !canonical {
        let frontier =
            super::ingestion_coordinator::HistoryFrontier::aligned(&db, &log.display().to_string())
                .unwrap()
                .unwrap();
        assert_eq!(frontier.offset, file_size);
        assert_eq!(
            super::ingestion_coordinator::scan_aligned(&database, &log).unwrap(),
            (0, true)
        );
    }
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
    let shadow_generations = scalar(&db, "SELECT COUNT(*) FROM log_sources");
    let shadow_mismatches = scalar(
        &db,
        "SELECT COALESCE(SUM(mismatch_count),0) FROM log_sources",
    );
    let key_mismatches = scalar(
        &db,
        "SELECT COALESCE(SUM(key_mismatch_count),0) FROM log_source_event_keys",
    );
    let shadow_offset = scalar(&db, "SELECT COALESCE(MAX(live_offset),0) FROM log_sources");
    let shadow_scanners = scalar(&db, "SELECT COUNT(*) FROM log_source_scanner_cursors");
    let scanner_mismatches = scalar(
        &db,
        "SELECT COALESCE(SUM(mismatch_count),0) FROM log_source_scanner_cursors",
    );
    let scanner_offset = scalar(
        &db,
        "SELECT COALESCE(MAX(byte_offset),0) FROM log_source_scanner_cursors",
    );
    assert_eq!(
        shadow_generations,
        i64::from(source_shadow) + i64::from(source_shadow && contention)
    );
    assert_eq!(shadow_mismatches, 0);
    assert_eq!(shadow_scanners, i64::from(source_shadow && contention));
    assert_eq!(scanner_mismatches, 0);
    assert_eq!(key_mismatches, 0);
    if source_shadow {
        assert_eq!(shadow_offset, persisted_offset);
        if contention {
            assert_eq!(
                scanner_offset,
                fs::metadata(&history_log).unwrap().len() as i64
            );
        }
    }
    waits.sort_unstable();
    let percentile = |p: usize| waits[(waits.len() * p).div_ceil(100) - 1].as_secs_f64() * 1000.0;
    interactive_waits.sort_unstable();
    let interactive_p95 = (!interactive_waits.is_empty()).then(|| {
        interactive_waits[(interactive_waits.len() * 95).div_ceil(100) - 1].as_secs_f64() * 1000.0
    });
    let query_plans = [
        ("activeEncounter","EXPLAIN QUERY PLAN SELECT id,last_damage_at FROM damage_encounters WHERE source_file='fixture' AND character_name='Tester' COLLATE NOCASE AND mob_name='a frost giant' COLLATE NOCASE AND outcome='active' ORDER BY last_source_offset DESC LIMIT 1"),
        ("localSpellAttribution","EXPLAIN QUERY PLAN SELECT spell_name,source_kind FROM combat_spell_activity WHERE source_file='fixture' AND target_name='a frost giant' COLLATE NOCASE AND caster_name='Tester' COLLATE NOCASE AND happened_at BETWEEN '2026-09-05 10:00:00' AND '2026-09-05 10:00:06' AND source_kind IN ('direct','item_click','proc') ORDER BY happened_at DESC,id DESC LIMIT 1"),
        ("dueDots","EXPLAIN QUERY PLAN SELECT id FROM dot_applications WHERE status='active' AND inference_enabled=1 AND landed_at<='2026-09-05 10:00:06'"),
        ("procDotLookup","EXPLAIN QUERY PLAN SELECT CASE WHEN EXISTS(SELECT 1 FROM proc_occurrences WHERE dot_application_id=123) THEN 125 ELSE 0 END"),
        ("finishTarget","EXPLAIN QUERY PLAN UPDATE dot_applications SET status='slain',ended_at='2026-09-05 10:00:06' WHERE source_file='fixture' AND target_name='Target' COLLATE NOCASE AND status='active' AND source_offset<=123"),
    ].into_iter().map(|(name,sql)| {
        let mut statement=db.prepare(sql).unwrap();
        let rows=statement.query_map([],|row|row.get::<_,String>(3)).unwrap().collect::<Result<Vec<_>,_>>().unwrap();
        (name,rows)
    }).collect::<std::collections::BTreeMap<_,_>>();
    let shadow_result = json!({"enabled":source_shadow,"generationWriter":crate::application::log_source_identity::generation_writer_enabled(&database),"generations":shadow_generations,"mismatches":shadow_mismatches,"keyMismatches":key_mismatches,"offset":shadow_offset,"scannerCursors":shadow_scanners,"scannerMismatches":scanner_mismatches,"scannerOffset":scanner_offset});
    let mut result = json!({
        "profile": if cfg!(debug_assertions) {"debug"} else {"release"},
    "rounds":rounds,"lines":lines,"recognized":recognized,"fileBytes":file_size,"databaseBytes":database_bytes,
        "sourceShadow":shadow_result,"directSpellIndex":direct_spell_index,
        "batchRounds":batch_rounds,"offeredLinesPerSecond":offered_rate,"independentProducer":concurrent,
        "competingWriters":contention,"realNotifications":real_notifications,"exportNotificationSeen":export_notification_seen,"peakObservedBacklogBytes":peak_observed_backlog_bytes,"historicalRecords":historical_records,"interactiveWrites":interactive_waits.len(),"interactiveWriterWaitP95Ms":interactive_p95,"queryPlans":query_plans,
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
    });
    result["keepConnectionOpen"] = json!(keep_connection_open);
    result["reuseWriterConnection"] = json!(reuse_writer_connection);
    result["unifiedHistory"] = json!(super::ingestion_coordinator::unified_history_enabled());
    result["endurance"] = json!(endurance);
    println!("INGESTION_BENCHMARK_JSON {result}");
}
