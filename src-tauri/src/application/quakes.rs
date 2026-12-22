use chrono::{Local, NaiveDateTime, TimeZone};
use rusqlite::{params, Connection};
use serde::Serialize;

use crate::domain::log_events::QuakePhase;

pub(super) const SERVERS: [&str; 3] = ["Green", "Blue", "Red"];

pub(super) fn log_server(source: &str) -> &'static str {
    let file = source.rsplit(['/', '\\']).next().unwrap_or(source);
    let name = file.to_ascii_lowercase();
    if name.contains("_p1999pvp") || name.contains("_project1999pvp") {
        "Red"
    } else if name.contains("_project1999") || name.contains("_p1999blue") {
        "Blue"
    } else {
        "Green"
    }
}

pub(super) fn record(
    connection: &Connection,
    source: &str,
    phase: QuakePhase,
    happened_at: NaiveDateTime,
) -> Result<usize, String> {
    let Some(time) = Local.from_local_datetime(&happened_at).earliest() else {
        return Ok(0);
    };
    connection
        .execute(
            "INSERT OR IGNORE INTO quake_observations(server,phase,happened_at) VALUES(?,?,?)",
            params![log_server(source), phase.as_str(), time.timestamp()],
        )
        .map_err(|error| error.to_string())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct QuakeObservation {
    pub(super) server: String,
    pub(super) phase: QuakePhase,
    pub(super) happened_at: i64,
}

pub(super) fn recent(
    connection: &Connection,
    server: &str,
) -> Result<Vec<QuakeObservation>, String> {
    let mut entries = Vec::new();
    let mut statement = connection
        .prepare(
            "SELECT happened_at FROM quake_observations WHERE server=? AND phase=?
             ORDER BY happened_at DESC LIMIT 12",
        )
        .map_err(|error| error.to_string())?;
    for phase in [QuakePhase::Warning, QuakePhase::Start] {
        let rows = statement
            .query_map(params![server, phase.as_str()], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        for row in rows {
            entries.push(QuakeObservation {
                server: server.to_owned(),
                phase,
                happened_at: row.map_err(|error| error.to_string())?,
            });
        }
    }
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.happened_at));
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deduplicates_multiple_observers_and_keeps_phases_and_servers_separate() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY,name TEXT);")
            .unwrap();
        let migration = include_str!("../migrations/058_quake_observations.sql");
        db.execute_batch(migration).unwrap();
        db.execute_batch(migration).unwrap();
        let time =
            NaiveDateTime::parse_from_str("2026-12-16 15:00:00", "%Y-%m-%d %H:%M:%S").unwrap();
        assert_eq!(
            record(&db, "eqlog_A_P1999Green.txt", QuakePhase::Start, time),
            Ok(1)
        );
        assert_eq!(
            record(&db, "eqlog_B_P1999Green.txt", QuakePhase::Start, time),
            Ok(0)
        );
        assert_eq!(
            record(&db, "eqlog_A_P1999Green.txt", QuakePhase::Warning, time),
            Ok(1)
        );
        assert_eq!(
            record(&db, "eqlog_A_project1999.txt", QuakePhase::Start, time),
            Ok(1)
        );
        assert_eq!(recent(&db, "Green").unwrap().len(), 2);
        assert_eq!(recent(&db, "Blue").unwrap().len(), 1);
        assert!(recent(&db, "Red").unwrap().is_empty());
    }
}
