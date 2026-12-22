//! On-demand, read-only source resolution. A legacy path alone is not proof
//! that the file still contains the encounter recorded at that byte offset.
use super::{log_batch::read_complete_record, log_source_identity};
use crate::domain::log_events::parse_envelope;
use chrono::NaiveDateTime;
use rusqlite::Connection;
use std::{
    collections::HashMap,
    fs::File,
    io::{BufReader, Seek, SeekFrom},
};

const MAX_CANDIDATES: usize = 128;

pub(super) enum Anchor<'a> {
    Exact {
        offset: i64,
        raw: &'a str,
    },
    TimestampTarget {
        offset: i64,
        happened_at: &'a str,
        target: &'a str,
    },
}

impl Anchor<'_> {
    fn offset(&self) -> i64 {
        match self {
            Self::Exact { offset, .. } | Self::TimestampTarget { offset, .. } => *offset,
        }
    }
    fn matches(&self, file: &mut File) -> bool {
        let Ok(offset) = u64::try_from(self.offset()) else {
            return false;
        };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return false;
        }
        let mut reader = BufReader::new(file);
        let mut bytes = Vec::new();
        let Ok(Some(record)) = read_complete_record(&mut reader, &mut bytes) else {
            return false;
        };
        if record.oversized {
            return false;
        }
        let raw = String::from_utf8_lossy(&bytes);
        let raw = raw.trim_end_matches(['\r', '\n']);
        match self {
            Self::Exact { raw: expected, .. } => raw == expected.trim_end_matches(['\r', '\n']),
            Self::TimestampTarget {
                happened_at,
                target,
                ..
            } => {
                let Ok(expected) = NaiveDateTime::parse_from_str(happened_at, "%Y-%m-%d %H:%M:%S")
                else {
                    return false;
                };
                parse_envelope(raw).is_some_and(|(at, body)| {
                    at == expected
                        && !target.is_empty()
                        && body
                            .to_ascii_lowercase()
                            .contains(&target.to_ascii_lowercase())
                })
            }
        }
    }
}

struct Candidate {
    id: i64,
    path: String,
    physical_key: String,
    verified_offset: u64,
    checkpoint: Vec<u8>,
}

enum Candidates {
    Legacy,
    Registered(Vec<Candidate>),
    TooMany,
}

pub(super) struct Resolver<'a> {
    connection: &'a Connection,
    paths: HashMap<String, Candidates>,
}

impl<'a> Resolver<'a> {
    pub fn new(connection: &'a Connection) -> Self {
        Self {
            connection,
            paths: HashMap::new(),
        }
    }

    /// Cache only the bounded alias metadata for this report. Validate the
    /// actual opened handle and anchors each time; a path can change during
    /// replay capture. Return that handle instead of reopening the path.
    pub fn resolve(
        &mut self,
        source: &str,
        anchors: &[Anchor<'_>],
    ) -> Result<Option<File>, String> {
        if anchors.is_empty() {
            return Ok(None);
        }
        if !self.paths.contains_key(source) {
            let logical_key = source.starts_with(log_source_identity::EVENT_KEY_PREFIX);
            let sql = if logical_key {
                "SELECT g.id,a.path,g.physical_key,
                       MAX(g.live_offset,COALESCE(s.verified_offset,0)),
                       CASE WHEN g.live_offset>=COALESCE(s.verified_offset,0) THEN g.checkpoint ELSE s.checkpoint END
                FROM log_source_event_keys proposed JOIN log_sources g ON g.id=proposed.source_id
                JOIN log_source_aliases a ON a.source_id=g.id
                LEFT JOIN log_source_scan_state s ON s.source_id=g.id
                WHERE proposed.event_key=? LIMIT ?"
            } else {
                "SELECT g.id,a.path,g.physical_key,
                       MAX(g.live_offset,COALESCE(s.verified_offset,0)),
                       CASE WHEN g.live_offset>=COALESCE(s.verified_offset,0) THEN g.checkpoint ELSE s.checkpoint END
                FROM log_source_aliases original JOIN log_sources g ON g.id=original.source_id
                JOIN log_source_aliases a ON a.source_id=g.id
                LEFT JOIN log_source_scan_state s ON s.source_id=g.id
                WHERE original.path=? LIMIT ?"
            };
            let mut statement = self.connection.prepare(sql).map_err(|e| e.to_string())?;
            let rows = statement
                .query_map(rusqlite::params![source, MAX_CANDIDATES + 1], |row| {
                    Ok(Candidate {
                        id: row.get(0)?,
                        path: row.get(1)?,
                        physical_key: row.get(2)?,
                        verified_offset: row.get(3)?,
                        checkpoint: row.get(4)?,
                    })
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            let value = if rows.is_empty() && !logical_key {
                Candidates::Legacy
            } else if rows.len() > MAX_CANDIDATES {
                Candidates::TooMany
            } else {
                Candidates::Registered(rows)
            };
            self.paths.insert(source.to_owned(), value);
        }
        match &self.paths[source] {
            Candidates::Legacy => {
                let Ok(mut file) = File::open(source) else {
                    return Ok(None);
                };
                Ok(anchors
                    .iter()
                    .all(|anchor| anchor.matches(&mut file))
                    .then_some(file))
            }
            Candidates::TooMany => Ok(None),
            Candidates::Registered(candidates) => {
                let mut matched: Option<(i64, File)> = None;
                for candidate in candidates {
                    if matched.as_ref().is_some_and(|(id, _)| *id == candidate.id) {
                        continue;
                    }
                    // An unadvanced generation proves no historical coverage.
                    if candidate.verified_offset == 0 {
                        continue;
                    }
                    let Ok(mut file) = File::open(&candidate.path) else {
                        continue;
                    };
                    if log_source_identity::physical_key(&file).ok().as_deref()
                        != Some(&candidate.physical_key)
                    {
                        continue;
                    }
                    if file
                        .metadata()
                        .map(|m| m.len() < candidate.verified_offset)
                        .unwrap_or(true)
                    {
                        continue;
                    }
                    let Ok((hash, _)) =
                        log_source_identity::checkpoint(&mut file, candidate.verified_offset)
                    else {
                        continue;
                    };
                    if hash != candidate.checkpoint || !anchors.iter().all(|a| a.matches(&mut file))
                    {
                        continue;
                    }
                    if matched.is_some() {
                        return Ok(None);
                    }
                    matched = Some((candidate.id, file));
                }
                Ok(matched.map(|(_, file)| file))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::database::Database;
    use std::fs;

    #[test]
    fn ambiguous_matching_generations_do_not_guess_a_source() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.migrate().unwrap();
        let active = dir.path().join("active.log");
        let rotated = dir.path().join("active.log.1");
        let raw = "[Sat Sep 05 10:00:00 2026] You crush a frost giant for 50 points of damage.";
        let content = format!("{raw}\n");
        fs::write(&active, content.as_bytes()).unwrap();
        let mut connection = db.connect().unwrap();
        let tx = connection.transaction().unwrap();
        let mut file = File::open(&active).unwrap();
        let path = active.display().to_string();
        let first =
            log_source_identity::observe(&tx, &mut file, &path, "Tester", content.len() as u64, 0)
                .unwrap();
        log_source_identity::commit_boundary(
            &tx,
            &first,
            &mut file,
            content.len() as u64,
            content.as_bytes(),
            None,
            None,
        )
        .unwrap();
        tx.commit().unwrap();
        drop(file);
        fs::rename(&active, &rotated).unwrap();
        fs::write(&active, content.as_bytes()).unwrap();
        let tx = connection.transaction().unwrap();
        let mut old = File::open(&rotated).unwrap();
        log_source_identity::observe(
            &tx,
            &mut old,
            &rotated.display().to_string(),
            "Tester",
            content.len() as u64,
            0,
        )
        .unwrap();
        let mut new = File::open(&active).unwrap();
        let second =
            log_source_identity::observe(&tx, &mut new, &path, "Tester", content.len() as u64, 0)
                .unwrap();
        assert_ne!(first.id, second.id);
        log_source_identity::commit_boundary(
            &tx,
            &second,
            &mut new,
            content.len() as u64,
            content.as_bytes(),
            None,
            None,
        )
        .unwrap();
        tx.commit().unwrap();
        assert!(Resolver::new(&connection)
            .resolve(&path, &[Anchor::Exact { offset: 0, raw }])
            .unwrap()
            .is_none());
    }
}
