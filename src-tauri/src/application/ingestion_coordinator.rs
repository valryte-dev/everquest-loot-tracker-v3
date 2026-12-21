//! Shared log ingestion routing. The live watcher owns its connection; history
//! can share a single parse when all four durable cursors agree.
use super::*;

pub(super) fn unified_history_enabled() -> bool {
    // Explicit compatibility gate until historical attribution and large-database
    // replay have passed the same parity checks as the legacy writer.
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| std::env::var_os("ELT_UNIFIED_HISTORY").is_some_and(|value| value == "1"))
}

pub(super) struct LiveSession {
    connection: Option<rusqlite::Connection>,
    reuse: bool,
}

impl Default for LiveSession {
    fn default() -> Self {
        Self {
            connection: None,
            reuse: !std::env::var_os("ELT_FRESH_WRITER_CONNECTION")
                .is_some_and(|value| value == "1"),
        }
    }
}

impl LiveSession {
    #[cfg(test)]
    pub(super) fn for_benchmark(reuse: bool) -> Self {
        Self {
            connection: None,
            reuse,
        }
    }

    pub(super) fn process(
        &mut self,
        database: &Database,
        path: &Path,
        offsets: &mut HashMap<PathBuf, u64>,
        last_mob: &mut HashMap<PathBuf, String>,
        tracker: &mut DotTracker,
    ) -> Result<LiveChangeSet, String> {
        if self.reuse && self.connection.is_none() {
            self.connection = Some(database.connect().map_err(|error| error.to_string())?);
        }
        let result = process_log_internal_session(
            database,
            path,
            offsets,
            last_mob,
            Some(tracker),
            super::super::log_source_identity::enabled(),
            self.connection.as_mut(),
        );
        // Failed batches restore their attribution and cursor checkpoints.
        // Discard the session handle so the next attempt starts clean.
        if result.is_err() {
            self.connection = None;
        }
        result
    }
}

pub(super) struct HistoryFrontier {
    pub(super) offset: u64,
    context: VecDeque<String>,
}

impl HistoryFrontier {
    /// A divergent frontier is not safe to advance as a unit. Keep the old
    /// independent scanner route, including explicit XP rebuild and DoT replay.
    pub(super) fn aligned(
        connection: &rusqlite::Connection,
        source: &str,
    ) -> Result<Option<Self>, String> {
        let (history, xp, deaths, damage, context): (u64,u64,u64,u64,String) = connection.prepare_cached(
            "SELECT
             COALESCE((SELECT byte_offset FROM log_history_cursors WHERE source_file=?1),0),
             COALESCE((SELECT byte_offset FROM experience_backfill_cursors WHERE source_file=?1),0),
             COALESCE((SELECT byte_offset FROM death_report_scan_cursors WHERE source_file=?1),0),
             COALESCE((SELECT byte_offset FROM damage_scan_cursors WHERE source_file=?1),0),
             COALESCE((SELECT context_json FROM death_report_scan_cursors WHERE source_file=?1),'[]')"
        ).map_err(err)?.query_row([source], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?))).map_err(err)?;
        if history != xp || history != deaths || history != damage {
            return Ok(None);
        }
        let mut context: VecDeque<String> = serde_json::from_str(&context).unwrap_or_default();
        while context.len() > 30 {
            context.pop_front();
        }
        Ok(Some(Self {
            offset: history,
            context,
        }))
    }

    pub(super) fn record_death(
        &mut self,
        connection: &rusqlite::Connection,
        source: &str,
        offset: u64,
        line: &str,
        character: &str,
        event: Option<&LogEvent>,
    ) -> Result<usize, String> {
        let inserted = if matches!(event, Some(LogEvent::PlayerDeath { .. })) {
            record_historical_death_event(
                connection,
                source,
                offset as i64,
                line,
                character,
                event.cloned(),
                &self.context,
            )?
        } else {
            0
        };
        if self.context.len() >= 30 {
            self.context.pop_front();
        }
        self.context.push_back(line.to_owned());
        Ok(inserted)
    }

    /// All projections and all cursors commit in the SAME SQLite transaction.
    pub(super) fn persist(
        &self,
        connection: &rusqlite::Connection,
        source: &str,
        character: &str,
        offset: u64,
        size: u64,
    ) -> Result<(), String> {
        for sql in [
            "INSERT INTO log_history_cursors(source_file,character_name,byte_offset,file_size,scanned_at) VALUES(?1,?2,?3,?4,CURRENT_TIMESTAMP) ON CONFLICT(source_file) DO UPDATE SET character_name=excluded.character_name,byte_offset=excluded.byte_offset,file_size=excluded.file_size,scanned_at=excluded.scanned_at",
            "INSERT INTO experience_backfill_cursors(source_file,character_name,byte_offset,file_size,scanned_at) VALUES(?1,?2,?3,?4,CURRENT_TIMESTAMP) ON CONFLICT(source_file) DO UPDATE SET character_name=excluded.character_name,byte_offset=excluded.byte_offset,file_size=excluded.file_size,scanned_at=excluded.scanned_at",
            "INSERT INTO damage_scan_cursors(source_file,character_name,byte_offset,file_size,scanned_at) VALUES(?1,?2,?3,?4,CURRENT_TIMESTAMP) ON CONFLICT(source_file) DO UPDATE SET character_name=excluded.character_name,byte_offset=excluded.byte_offset,file_size=excluded.file_size,scanned_at=excluded.scanned_at",
        ] {
            connection.prepare_cached(sql).map_err(err)?.execute(params![source,character,offset,size]).map_err(err)?;
        }
        let context = serde_json::to_string(&self.context).map_err(err)?;
        connection.prepare_cached(
            "INSERT INTO death_report_scan_cursors(source_file,character_name,byte_offset,file_size,context_json,scanned_at) VALUES(?1,?2,?3,?4,?5,CURRENT_TIMESTAMP) ON CONFLICT(source_file) DO UPDATE SET character_name=excluded.character_name,byte_offset=excluded.byte_offset,file_size=excluded.file_size,context_json=excluded.context_json,scanned_at=excluded.scanned_at"
        ).map_err(err)?.execute(params![source,character,offset,size,context]).map_err(err)?;
        Ok(())
    }
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// If another scanner changes the frontier between transactions, resume via
/// legacy scanners. Already committed work is still counted and not repeated.
pub(super) fn scan_aligned(database: &Database, path: &Path) -> Result<(usize, bool), String> {
    let end = fs::metadata(path).map_err(err)?.len();
    let mut total = 0;
    loop {
        let Some(batch) = scan_batch(database, path, end)? else {
            return Ok((total, false));
        };
        total += batch.inserted;
        if batch.requires_legacy {
            return Ok((total, false));
        }
        if !batch.more {
            return Ok((total, true));
        }
        thread::sleep(history_batch_pause(database));
    }
}

struct AlignedBatch {
    inserted: usize,
    more: bool,
    requires_legacy: bool,
}

fn scan_batch(database: &Database, path: &Path, end: u64) -> Result<Option<AlignedBatch>, String> {
    let source = path.display().to_string();
    let character = character_from_log(path).unwrap_or_else(|| "Unknown".into());
    let mut file = File::open(path).map_err(err)?;
    let size = file.metadata().map_err(err)?.len();
    let end = end.min(size);
    let _guard = database.writer_guard();
    let mut connection = database.connect().map_err(err)?;
    let transaction = connection.transaction().map_err(err)?;
    let Some(mut frontier) = HistoryFrontier::aligned(&transaction, &source)? else {
        return Ok(None);
    };
    if frontier.offset > size {
        return Ok(None);
    } // Legacy truncation handling.
    let mut offset = frontier.offset;
    if offset >= end {
        return Ok(Some(AlignedBatch {
            inserted: 0,
            more: false,
            requires_legacy: false,
        }));
    }
    file.seek(SeekFrom::Start(offset)).map_err(err)?;
    let mut reader = BufReader::new(file.take(end - offset));
    let suppressed = load_suppressed_combat_ranges(&transaction, &source, offset as i64)?;
    let mut bytes = Vec::new();
    let mut budget = HistoryBudget::new(offset);
    let mut inserted = 0;
    let mut more = false;
    let mut requires_legacy = false;
    while let Some(record) = read_complete_record(&mut reader, &mut bytes).map_err(err)? {
        let text = String::from_utf8_lossy(&bytes);
        let line = text.trim_end_matches(['\r', '\n']);
        let event = parse_log_event(line, &character);
        let combat_suppressed = offset_in_ranges(&suppressed, offset as i64);
        // The independent history pass records XP before the damage scan
        // creates pet evidence. Publishing NEW pet evidence early would
        // silently change the inferred mob on later XP records (including
        // across batch boundaries). Stop before that record and let the
        // independent scanners consume the remainder in their existing order.
        // Already persisted evidence is harmless; the damage write is a no-op.
        if !combat_suppressed && matches!(event, Some(LogEvent::PetAttack { .. })) {
            let exists: bool = transaction.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM combat_pet_evidence WHERE source_file=?1 AND source_offset=?2)"
            ).map_err(err)?.query_row(params![source, offset], |row| row.get(0)).map_err(err)?;
            if !exists {
                requires_legacy = true;
                break;
            }
        }
        if let Some(event) = &event {
            inserted += record_activity_event(
                &transaction,
                &source,
                offset as i64,
                line,
                &character,
                event,
            )?;
        }
        let death_line = if record.oversized {
            format!("[Oversized log record: {} bytes]", record.bytes)
        } else {
            line.to_owned()
        };
        inserted += frontier.record_death(
            &transaction,
            &source,
            offset,
            &death_line,
            &character,
            event.as_ref(),
        )?;
        if let Some(event) = event.filter(|event| !combat_suppressed || !is_combat_event(event)) {
            inserted += record_historical_combat_event(
                &transaction,
                &source,
                offset as i64,
                line,
                &character,
                event,
            )?;
        }
        offset += record.bytes;
        if budget.record(offset) {
            more = offset < end;
            break;
        }
    }
    frontier.persist(&transaction, &source, &character, offset, size)?;
    transaction.commit().map_err(err)?;
    Ok(Some(AlignedBatch {
        inserted,
        more,
        requires_legacy,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_scan(database: &Database, path: &Path) -> usize {
        scan_history_file(database, path).unwrap()
            + scan_experience_backfill_file(database, path).unwrap()
            + scan_death_report_file(database, path).unwrap()
            + scan_damage_file(database, path).unwrap()
    }

    fn compare_rows(left: &rusqlite::Connection, right: &rusqlite::Connection, sql: &str) {
        fn rows(connection: &rusqlite::Connection, sql: &str) -> Vec<Vec<rusqlite::types::Value>> {
            let mut statement = connection.prepare(sql).unwrap();
            let columns = statement.column_count();
            statement
                .query_map([], |row| (0..columns).map(|index| row.get(index)).collect())
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        }
        assert_eq!(rows(left, sql), rows(right, sql), "{sql}");
    }

    #[test]
    fn aligned_history_matches_legacy_and_preserves_partial_tail() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("eqlog_Tester_P1999Green.txt");
        let legacy = Database::open(directory.path().join("legacy.db")).unwrap();
        let unified = Database::open(directory.path().join("unified.db")).unwrap();
        legacy.migrate().unwrap();
        unified.migrate().unwrap();
        let log = concat!(
            "[Sat Sep  5 10:00:00 2026] You crush a frost giant for 50 points of damage!\n",
            "[Sat Sep  5 10:00:01 2026] a frost giant hits YOU for 30 points of damage!\n",
            "[Sat Sep  5 10:00:02 2026] You have slain a frost giant!\n",
            "[Sat Sep  5 10:00:03 2026] You gain experience!!\n",
            "[Sat Sep  5 10:00:04 2026] --You have looted a Blue Throne.--\n",
            "[Sat Sep  5 10:00:05 2026] You have been slain by a frost giant!\n"
        );
        fs::write(&path, format!("{log}partial tail")).unwrap();
        let old = legacy_scan(&legacy, &path);
        let (new, complete) = scan_aligned(&unified, &path).unwrap();
        assert!(complete);
        assert_eq!(old, new);
        let left = legacy.connect().unwrap();
        let right = unified.connect().unwrap();
        for sql in [
            "SELECT COUNT(*) FROM activity_loot_history",
            "SELECT COUNT(*) FROM activity_mob_history",
            "SELECT COUNT(*) FROM experience_gain_events",
            "SELECT COUNT(*) FROM death_reports",
            "SELECT COUNT(*) FROM death_report_entries",
            "SELECT COUNT(*) FROM damage_encounters",
            "SELECT COUNT(*) FROM damage_events",
            "SELECT COUNT(*) FROM damage_received_events",
        ] {
            let a: i64 = left.query_row(sql, [], |row| row.get(0)).unwrap();
            let b: i64 = right.query_row(sql, [], |row| row.get(0)).unwrap();
            assert_eq!(a, b, "{sql}");
        }
        for sql in [
            "SELECT source_offset,mob_name,mob_evidence,zone_name,zone_evidence FROM experience_gain_events JOIN experience_gain_contexts ON experience_gain_event_id=experience_gain_events.id ORDER BY source_offset",
            "SELECT source_offset,raw_line FROM death_reports ORDER BY source_offset",
            "SELECT death_report_id,sequence_number,raw_line FROM death_report_entries ORDER BY death_report_id,sequence_number",
            "SELECT source_offset,attacker_name,damage,attack_kind,raw_line FROM damage_events ORDER BY source_offset",
            "SELECT source_offset,attacker_name,target_name,damage,attack_kind,raw_line FROM damage_received_events ORDER BY source_offset",
            "SELECT first_source_offset,last_source_offset,mob_name,outcome,total_damage FROM damage_encounters ORDER BY first_source_offset",
        ] {
            compare_rows(&left, &right, sql);
        }
        let source = path.display().to_string();
        let frontier = HistoryFrontier::aligned(&right, &source).unwrap().unwrap();
        assert_eq!(frontier.offset, log.len() as u64);
        assert_eq!(scan_aligned(&unified, &path).unwrap(), (0, true));
        // Complete the previously unterminated record, then add a death.
        // Death context must include the completed tail exactly once.
        use std::io::Write;
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(
            b" finished\r\n[Sat Sep  5 10:00:06 2026] You have been slain by a frost giant!\r\n"
        ).unwrap();
        assert_eq!(
            scan_aligned(&unified, &path).unwrap(),
            (legacy_scan(&legacy, &path), true)
        );
        compare_rows(&left, &right, "SELECT death_report_id,sequence_number,raw_line FROM death_report_entries ORDER BY death_report_id,sequence_number");
        assert_eq!(
            HistoryFrontier::aligned(&right, &source)
                .unwrap()
                .unwrap()
                .offset,
            fs::metadata(&path).unwrap().len()
        );
        right
            .execute("UPDATE experience_backfill_cursors SET byte_offset=0", [])
            .unwrap();
        assert_eq!(scan_aligned(&unified, &path).unwrap(), (0, false));
    }

    #[test]
    fn new_pet_evidence_defers_to_legacy_before_changing_xp_attribution() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("eqlog_Tester_P1999Green.txt");
        let legacy = Database::open(directory.path().join("legacy.db")).unwrap();
        let unified = Database::open(directory.path().join("unified.db")).unwrap();
        legacy.migrate().unwrap();
        unified.migrate().unwrap();
        // Cross a bounded transaction boundary before the pet line. The
        // prefix must be committed once, but no new pet evidence may become
        // visible to the history-first XP pass.
        let prefix = format!(
            "{}{}",
            "[Sat Sep  5 10:00:00 2026] You crush a frost giant for 50 points of damage.\r\n",
            "ignored record\r\n".repeat(1100)
        );
        let pet =
            "[Sat Sep  5 10:00:01 2026] Treasure Chest tells you, 'Attacking Grink Master.'\r\n";
        let suffix = "[Sat Sep  5 10:00:02 2026] You gain experience!!\r\n[Sat Sep  5 10:00:03 2026] Treasure Chest hits Grink for 30 points of damage.\r\n";
        fs::write(&path, format!("{prefix}{pet}{suffix}")).unwrap();
        let expected = legacy_scan(&legacy, &path);
        let (prefix_count, complete) = scan_aligned(&unified, &path).unwrap();
        assert!(!complete);
        assert_eq!(prefix_count, 1);
        let connection = unified.connect().unwrap();
        let source = path.display().to_string();
        assert_eq!(
            HistoryFrontier::aligned(&connection, &source)
                .unwrap()
                .unwrap()
                .offset,
            prefix.len() as u64
        );
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM combat_pet_evidence", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        assert_eq!(expected, prefix_count + legacy_scan(&unified, &path));
        compare_rows(&legacy.connect().unwrap(), &connection, "SELECT source_offset,mob_name,mob_evidence FROM experience_gain_events JOIN experience_gain_contexts ON experience_gain_event_id=experience_gain_events.id ORDER BY source_offset");
        compare_rows(&legacy.connect().unwrap(), &connection, "SELECT source_offset,pet_name,target_name FROM combat_pet_evidence ORDER BY source_offset");
        assert_eq!(scan_aligned(&unified, &path).unwrap(), (0, true));
    }

    #[test]
    fn existing_pet_evidence_retains_attribution_without_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("eqlog_Tester_P1999Green.txt");
        let legacy = Database::open(directory.path().join("legacy.db")).unwrap();
        let unified = Database::open(directory.path().join("unified.db")).unwrap();
        let source = path.display().to_string();
        let log = concat!(
            "[Sat Sep  5 10:00:01 2026] Treasure Chest tells you, 'Attacking Grink Master.'\r\n",
            "[Sat Sep  5 10:00:02 2026] You gain experience!!\r\n"
        );
        fs::write(&path, log).unwrap();
        for database in [&legacy, &unified] {
            database.migrate().unwrap();
            database.connect().unwrap().execute(
                "INSERT INTO combat_pet_evidence(character_name,pet_name,target_name,last_seen_at,source_file,source_offset) VALUES('Tester','Treasure Chest','Grink','2026-09-05 10:00:01',?1,0)", [&source]
            ).unwrap();
        }
        assert_eq!(
            scan_aligned(&unified, &path).unwrap(),
            (legacy_scan(&legacy, &path), true)
        );
        let connection = unified.connect().unwrap();
        compare_rows(
            &legacy.connect().unwrap(),
            &connection,
            "SELECT mob_name,mob_evidence FROM experience_gain_contexts",
        );
        assert_eq!(
            connection
                .query_row("SELECT mob_name FROM experience_gain_contexts", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            "Grink"
        );
    }

    #[test]
    fn aligned_transaction_failure_does_not_advance_any_projection() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("eqlog_Tester_P1999Green.txt");
        let database = Database::open(directory.path().join("fixture.db")).unwrap();
        database.migrate().unwrap();
        fs::write(&path, "[Sat Sep  5 10:00:00 2026] You crush a frost giant for 50 points of damage.\n[Sat Sep  5 10:00:01 2026] --You have looted a Blue Throne.--\n").unwrap();
        let connection = database.connect().unwrap();
        connection.execute_batch("CREATE TRIGGER fault BEFORE INSERT ON death_report_scan_cursors BEGIN SELECT RAISE(ABORT,'injected failure'); END;").unwrap();
        assert!(scan_aligned(&database, &path).is_err());
        for sql in [
            "SELECT COUNT(*) FROM damage_events",
            "SELECT COUNT(*) FROM activity_loot_history",
            "SELECT COUNT(*) FROM damage_scan_cursors",
            "SELECT COUNT(*) FROM log_history_cursors",
            "SELECT COUNT(*) FROM experience_backfill_cursors",
        ] {
            assert_eq!(
                connection
                    .query_row(sql, [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                0,
                "{sql}"
            );
        }
        connection.execute_batch("DROP TRIGGER fault;").unwrap();
        assert_eq!(scan_aligned(&database, &path).unwrap(), (2, true));
        assert_eq!(scan_aligned(&database, &path).unwrap(), (0, true));
    }
}
