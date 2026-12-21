//! Opt-in generation-aware shadow cursor, independent of legacy event keys.
//! One indexed lookup and bounded checkpoint per batch, never per log line.
use crate::infrastructure::database::{Database, LogSourceMode};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::OnceLock,
};

const CHECKPOINT_BYTES: usize = 256;
const EMPTY_CHECKPOINT: &[u8] = &[
    0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9, 0x24,
    0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55,
];

pub(super) fn enabled() -> bool {
    #[cfg(test)]
    if let Some(value) = TEST_ENABLED.with(std::cell::Cell::get) {
        return value;
    }
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("ELT_LOG_SOURCE_SHADOW").as_deref() == Ok("1"))
}

// Database::open rejects canonical mode in a production build until all
// compatibility and performance gates are met. Fixtures select their mode
// before opening their handle; clones and worker threads inherit it.
pub(super) fn generation_writer_enabled(database: &Database) -> bool {
    database.source_mode() == LogSourceMode::Canonical
}

#[cfg(test)]
thread_local! { static TEST_ENABLED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) }; }

#[cfg(test)]
pub(super) fn with_shadow_for_test<T>(action: impl FnOnce() -> T) -> T {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_ENABLED.with(|cell| cell.set(self.0));
        }
    }
    let _restore = Restore(TEST_ENABLED.with(|cell| cell.replace(Some(true))));
    action()
}

#[cfg(windows)]
pub(super) fn physical_key(file: &File) -> io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: live borrowed file handle and writable storage for the documented structure.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful call initialized the structure.
    let info = unsafe { info.assume_init() };
    Ok(format!(
        "win:{:08x}:{:08x}{:08x}:{:08x}{:08x}",
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
        info.ftCreationTime.dwHighDateTime,
        info.ftCreationTime.dwLowDateTime
    ))
}

#[cfg(unix)]
pub(super) fn physical_key(file: &File) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    Ok(format!("unix:{}:{}", info.dev(), info.ino()))
}

#[cfg(not(any(windows, unix)))]
pub(super) fn physical_key(_file: &File) -> io::Result<String> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity unavailable",
    ))
}

pub(super) fn checkpoint(file: &mut File, offset: u64) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let length = offset.min(CHECKPOINT_BYTES as u64) as usize;
    let mut sample = [0; CHECKPOINT_BYTES];
    let mut hash = Sha256::new();
    if length != 0 {
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut sample[..length])?;
        hash.update(&sample[..length]);
    }
    let prefix = sample[..length].to_vec();
    if offset > CHECKPOINT_BYTES as u64 {
        file.seek(SeekFrom::Start(offset - length as u64))?;
        file.read_exact(&mut sample[..length])?;
        hash.update(&sample[..length]);
    }
    Ok((hash.finalize().to_vec(), prefix))
}

#[derive(Debug)]
pub(super) struct Observation {
    pub id: i64,
    pub offset: u64,
    pub event_key: String,
    pub boundary_state: Option<String>,
    pub last_mob: Option<String>,
    prefix: Vec<u8>,
    key_agrees: bool,
}

impl Observation {
    pub fn agrees(&self, legacy_offset: u64) -> bool {
        self.offset == legacy_offset && self.key_agrees
    }
}

struct Generation {
    id: i64,
    live_offset: u64,
    boundary_state: Option<String>,
    last_mob: Option<String>,
    verified_offset: u64,
    prefix: Vec<u8>,
    bootstrap_allowed: bool,
    live_initialized: bool,
    scan_state_present: bool,
    event_key: Option<String>,
}

pub(super) const EVENT_KEY_PREFIX: &str = "log-source://";

/// Metadata-only pre-cutover audit. This intentionally does not declare a
/// database ready for activation: equal offsets do not prove ownership of
/// legacy bytes, and a file may have changed since its last observation.
/// It is called on demand, not during log ingestion or startup.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct CoverageAudit {
    pub legacy_cursors: u64,
    pub matching_cursors: u64,
    pub unverified_bootstraps: u64,
    pub ambiguous_paths: u64,
    pub mismatched_generations: u64,
    pub incomplete_generations: u64,
    pub opaque_namespaces: u64,
}

pub(super) fn audit_coverage(connection: &Connection) -> Result<CoverageAudit, String> {
    connection.query_row(
        "WITH legacy(source_file,scanner,byte_offset) AS (
            SELECT source_file,'live',byte_offset FROM live_log_cursors WHERE byte_offset>0
            UNION ALL SELECT source_file,'history',byte_offset FROM log_history_cursors WHERE byte_offset>0
            UNION ALL SELECT source_file,'experience',byte_offset FROM experience_backfill_cursors WHERE byte_offset>0
            UNION ALL SELECT source_file,'deaths',byte_offset FROM death_report_scan_cursors WHERE byte_offset>0
            UNION ALL SELECT source_file,'damage',byte_offset FROM damage_scan_cursors WHERE byte_offset>0
         ), shadow(source_id,scanner,byte_offset,bootstrap_offset) AS (
            SELECT g.id,'live',g.live_offset,g.bootstrap_offset FROM log_sources g
            JOIN log_source_scan_state s ON s.source_id=g.id WHERE s.live_initialized=1
            UNION ALL SELECT source_id,scanner,byte_offset,bootstrap_offset FROM log_source_scanner_cursors
         ), coverage AS (
            SELECT l.source_file,l.scanner,s.byte_offset=l.byte_offset AS matches,s.bootstrap_offset
            FROM legacy l LEFT JOIN log_source_event_keys k ON k.event_key=l.source_file
            LEFT JOIN shadow s ON s.source_id=k.source_id AND s.scanner=l.scanner
            AND EXISTS(SELECT 1 FROM log_source_aliases a WHERE a.source_id=k.source_id AND a.path=l.source_file)
         ) SELECT COUNT(*),COALESCE(SUM(matches),0),COALESCE(SUM(matches AND bootstrap_offset>0),0),
            (SELECT COUNT(*) FROM (SELECT path FROM log_source_aliases GROUP BY path HAVING COUNT(*)>1)),
            (SELECT COUNT(*) FROM log_sources g WHERE g.mismatch_count>0
                  OR EXISTS(SELECT 1 FROM log_source_event_keys k WHERE k.source_id=g.id AND k.key_mismatch_count>0)
                  OR EXISTS(SELECT 1 FROM log_source_scanner_cursors c WHERE c.source_id=g.id AND c.mismatch_count>0)),
            (SELECT COUNT(*) FROM log_sources g LEFT JOIN log_source_event_keys k ON k.source_id=g.id
                  LEFT JOIN log_source_scan_state s ON s.source_id=g.id
                  WHERE k.source_id IS NULL OR s.source_id IS NULL
                  OR NOT EXISTS(SELECT 1 FROM log_source_aliases a WHERE a.source_id=g.id)),
            (SELECT COUNT(*) FROM log_source_event_keys WHERE event_key LIKE 'log-source://%')
         FROM coverage",
        [],
        |row| Ok(CoverageAudit {
            legacy_cursors: row.get(0)?,
            matching_cursors: row.get(1)?,
            unverified_bootstraps: row.get(2)?,
            ambiguous_paths: row.get(3)?,
            mismatched_generations: row.get(4)?,
            incomplete_generations: row.get(5)?,
            opaque_namespaces: row.get(6)?,
        }),
    ).map_err(|error| error.to_string())
}

fn allocate_event_key(
    connection: &Connection,
    id: i64,
    path: Option<&str>,
) -> Result<String, String> {
    let key = path
        .filter(|path| !path.starts_with(EVENT_KEY_PREFIX))
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{EVENT_KEY_PREFIX}{id}"));
    connection
        .execute(
            "INSERT INTO log_source_event_keys(source_id,event_key) VALUES(?,?)",
            params![id, key],
        )
        .map_err(|e| e.to_string())?;
    Ok(key)
}

fn record_key_mismatch(connection: &Connection, id: i64) -> Result<(), String> {
    connection.execute("UPDATE log_source_event_keys SET key_mismatch_count=key_mismatch_count+1 WHERE source_id=?",[id]).map_err(|e|e.to_string())?;
    Ok(())
}

/// Validate the most advanced fingerprint from either the live consumer or
/// the historical scanners. The historical high water is independent so live
/// commits still update only one shadow row.
fn resolve_generation(
    connection: &Connection,
    file: &mut File,
    path: &str,
    character: &str,
    size: u64,
) -> Result<Generation, String> {
    let key = physical_key(file).map_err(|e| e.to_string())?;
    let prior = connection
        .query_row(
            "SELECT g.id,g.live_offset,g.boundary_state,g.last_mob,
                MAX(g.live_offset,COALESCE(s.verified_offset,0)),
                CASE WHEN g.live_offset>=COALESCE(s.verified_offset,0) THEN g.checkpoint ELSE s.checkpoint END,
                COALESCE(s.bootstrap_allowed,0),COALESCE(s.live_initialized,1),s.source_id IS NOT NULL,k.event_key
             FROM log_sources g LEFT JOIN log_source_scan_state s ON s.source_id=g.id
             LEFT JOIN log_source_event_keys k ON k.source_id=g.id
             WHERE g.physical_key=? ORDER BY g.id DESC LIMIT 1",
            [&key],
            |row| {
                Ok((
                    Generation {
                        id: row.get(0)?,
                        live_offset: row.get(1)?,
                        boundary_state: row.get(2)?,
                        last_mob: row.get(3)?,
                        verified_offset: row.get(4)?,
                        bootstrap_allowed: row.get(6)?,
                        live_initialized: row.get(7)?,
                        scan_state_present: row.get(8)?,
                        event_key:row.get(9)?,
                        prefix: Vec::new(),
                    },
                    row.get::<_, Vec<u8>>(5)?,
                ))
            },
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let verified_prefix = match &prior {
        Some((state, hash)) if state.verified_offset <= size => {
            let (actual, prefix) =
                checkpoint(file, state.verified_offset).map_err(|e| e.to_string())?;
            (actual == *hash).then_some(prefix)
        }
        _ => None,
    };
    let generation = if let Some(prefix) = verified_prefix {
        let mut observation = prior.expect("validated existing generation").0;
        observation.prefix = prefix;
        if !observation.scan_state_present {
            // A schema-61 rollback build may have added a generation after
            // migration 62. Adopt its live cursor conservatively on re-upgrade.
            connection
                .execute(
                    "INSERT OR IGNORE INTO log_source_scan_state(source_id,checkpoint) VALUES(?,?)",
                    params![observation.id, EMPTY_CHECKPOINT],
                )
                .map_err(|e| e.to_string())?;
        }
        if observation.event_key.is_none() {
            // A rollback build may create a new generation without a key.
            // Its original path ownership is not proven, so do not claim it.
            observation.event_key = Some(allocate_event_key(connection, observation.id, None)?);
        }
        observation
    } else {
        let known_path = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM log_source_aliases WHERE path=?)",
                [path],
                |row| row.get::<_, bool>(0),
            )
            .map_err(|e| e.to_string())?;
        // A changed identity or changed checkpoint starts a fresh offset space.
        let bootstrap_allowed = prior.is_none() && !known_path;
        connection.execute("INSERT INTO log_sources(physical_key,character_name,server_name,bootstrap_offset,live_offset,checkpoint) VALUES(?,?,'Green',0,0,?)",params![key,character,EMPTY_CHECKPOINT]).map_err(|e|e.to_string())?;
        let id = connection.last_insert_rowid();
        connection.execute("INSERT INTO log_source_scan_state(source_id,checkpoint,bootstrap_allowed,live_initialized) VALUES(?,?,?,0)",params![id,EMPTY_CHECKPOINT,bootstrap_allowed]).map_err(|e|e.to_string())?;
        Generation {
            id,
            live_offset: 0,
            verified_offset: 0,
            boundary_state: None,
            last_mob: None,
            prefix: Vec::new(),
            bootstrap_allowed,
            live_initialized: false,
            scan_state_present: true,
            event_key: Some(allocate_event_key(
                connection,
                id,
                bootstrap_allowed.then_some(path),
            )?),
        }
    };
    connection
        .execute(
            "INSERT OR IGNORE INTO log_source_aliases(source_id,path) VALUES(?,?)",
            params![generation.id, path],
        )
        .map_err(|e| e.to_string())?;
    Ok(generation)
}

fn bootstrap_offset(
    connection: &Connection,
    generation: &Generation,
    path: &str,
    legacy_offset: u64,
    size: u64,
) -> Result<u64, String> {
    if !generation.bootstrap_allowed
        || legacy_offset > size
        || generation.event_key.as_deref() != Some(path)
    {
        return Ok(0);
    }
    let reused = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM log_source_aliases WHERE path=? AND source_id<>?)",
            params![path, generation.id],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| e.to_string())?;
    Ok(if reused { 0 } else { legacy_offset })
}

/// Inspect the already opened handle. A first legacy cursor is an explicitly
/// unverified bootstrap; subsequent observations must match the generation.
#[cfg(test)]
pub(super) fn observe(
    connection: &Connection,
    file: &mut File,
    path: &str,
    character: &str,
    size: u64,
    legacy_offset: u64,
) -> Result<Observation, String> {
    observe_with_mode(
        connection,
        file,
        path,
        character,
        size,
        legacy_offset,
        false,
    )
}

pub(super) fn observe_with_mode(
    connection: &Connection,
    file: &mut File,
    path: &str,
    character: &str,
    size: u64,
    legacy_offset: u64,
    generation_writer: bool,
) -> Result<Observation, String> {
    let generation = resolve_generation(connection, file, path, character, size)?;
    let (offset, prefix) = if generation.live_initialized {
        let mut prefix = generation.prefix.clone();
        prefix.truncate(generation.live_offset.min(CHECKPOINT_BYTES as u64) as usize);
        (generation.live_offset, prefix)
    } else {
        let initial = bootstrap_offset(connection, &generation, path, legacy_offset, size)?;
        let (hash, prefix) = checkpoint(file, initial).map_err(|e| e.to_string())?;
        connection
            .execute(
                "UPDATE log_sources SET bootstrap_offset=?,live_offset=?,checkpoint=? WHERE id=?",
                params![initial, initial, hash, generation.id],
            )
            .map_err(|e| e.to_string())?;
        connection
            .execute(
                "UPDATE log_source_scan_state SET live_initialized=1 WHERE source_id=?",
                [generation.id],
            )
            .map_err(|e| e.to_string())?;
        (initial, prefix)
    };
    let key_agrees = generation.event_key.as_deref() == Some(path);
    let observation = Observation {
        id: generation.id,
        offset,
        event_key: generation.event_key.ok_or("missing generation event key")?,
        boundary_state: generation.boundary_state,
        last_mob: generation.last_mob,
        prefix,
        key_agrees,
    };
    if !generation_writer && !observation.key_agrees {
        record_key_mismatch(connection, observation.id)?;
    }
    if !generation_writer && !observation.agrees(legacy_offset) {
        // Record disagreement without attempting to advance the new offset
        // using data written under the old source identity.
        connection
            .execute(
                "UPDATE log_sources SET mismatch_count=mismatch_count+1 WHERE id=?",
                [observation.id],
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(observation)
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Scanner {
    History,
    Experience,
    Deaths,
    Damage,
}
impl Scanner {
    fn key(self) -> &'static str {
        match self {
            Self::History => "history",
            Self::Experience => "experience",
            Self::Deaths => "deaths",
            Self::Damage => "damage",
        }
    }
}

#[derive(Debug)]
pub(super) struct ScanObservation {
    pub id: i64,
    pub offset: u64,
    pub event_key: String,
    scanner: Scanner,
    prefix: Vec<u8>,
    tail: VecDeque<u8>,
    sampled: u64,
    sampleable: bool,
    key_agrees: bool,
}

impl ScanObservation {
    pub fn agrees(&self, legacy_offset: u64) -> bool {
        self.offset == legacy_offset && self.key_agrees
    }

    /// Keep only the prefix and final 256 bytes from complete records already
    /// read by the parser. No per-line database access or heap growth.
    pub fn record(&mut self, bytes: &[u8], length: u64) {
        if !self.sampleable {
            return;
        }
        if bytes.len() as u64 != length {
            self.sampleable = false;
            return;
        }
        self.sampled += length;
        let missing = CHECKPOINT_BYTES - self.prefix.len();
        self.prefix
            .extend_from_slice(&bytes[..missing.min(bytes.len())]);
        if bytes.len() >= CHECKPOINT_BYTES {
            self.tail.clear();
            self.tail.extend(&bytes[bytes.len() - CHECKPOINT_BYTES..]);
        } else {
            let excess = (self.tail.len() + bytes.len()).saturating_sub(CHECKPOINT_BYTES);
            self.tail.drain(..excess);
            self.tail.extend(bytes);
        }
    }

    fn fingerprint(&self, end: u64) -> Option<Vec<u8>> {
        if !self.sampleable
            || end.checked_sub(self.offset) != Some(self.sampled)
            || self.prefix.len() != end.min(CHECKPOINT_BYTES as u64) as usize
        {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(&self.prefix);
        if end > CHECKPOINT_BYTES as u64 {
            if self.tail.len() != CHECKPOINT_BYTES {
                return None;
            }
            let (first, second) = self.tail.as_slices();
            hash.update(first);
            hash.update(second);
        }
        Some(hash.finalize().to_vec())
    }
}

#[allow(clippy::too_many_arguments)]
fn observe_scanner_cursor(
    connection: &Connection,
    file: &mut File,
    generation: &Generation,
    path: &str,
    size: u64,
    scanner: Scanner,
    legacy_offset: u64,
    generation_writer: bool,
) -> Result<ScanObservation, String> {
    let previous = connection
        .query_row(
            "SELECT byte_offset FROM log_source_scanner_cursors WHERE source_id=? AND scanner=?",
            params![generation.id, scanner.key()],
            |row| row.get::<_, u64>(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let offset = if let Some(offset) = previous {
        offset
    } else {
        let start = bootstrap_offset(connection, generation, path, legacy_offset, size)?;
        connection.execute("INSERT INTO log_source_scanner_cursors(source_id,scanner,bootstrap_offset,byte_offset) VALUES(?,?,?,?)",params![generation.id,scanner.key(),start,start]).map_err(|e|e.to_string())?;
        if start > generation.verified_offset {
            let (hash, _) = checkpoint(file, start).map_err(|e| e.to_string())?;
            advance_scan_fingerprint(connection, generation.id, start, &hash)?;
        }
        start
    };
    let key_agrees = generation.event_key.as_deref() == Some(path);
    if !generation_writer && !key_agrees {
        record_key_mismatch(connection, generation.id)?;
    }
    if !generation_writer && (offset != legacy_offset || !key_agrees) {
        connection.execute("UPDATE log_source_scanner_cursors SET mismatch_count=mismatch_count+1 WHERE source_id=? AND scanner=?",params![generation.id,scanner.key()]).map_err(|e|e.to_string())?;
    }
    let mut prefix = if offset <= generation.verified_offset {
        generation.prefix.clone()
    } else {
        checkpoint(file, offset).map_err(|e| e.to_string())?.1
    };
    prefix.truncate(offset.min(CHECKPOINT_BYTES as u64) as usize);
    Ok(ScanObservation {
        id: generation.id,
        offset,
        event_key: generation
            .event_key
            .clone()
            .ok_or("missing generation event key")?,
        scanner,
        prefix,
        tail: VecDeque::with_capacity(CHECKPOINT_BYTES),
        sampled: 0,
        sampleable: true,
        key_agrees,
    })
}

#[cfg(test)]
pub(super) fn observe_scan(
    connection: &Connection,
    file: &mut File,
    path: &str,
    character: &str,
    size: u64,
    scanner: Scanner,
    legacy_offset: u64,
) -> Result<ScanObservation, String> {
    observe_scan_with_mode(
        connection,
        file,
        path,
        character,
        size,
        scanner,
        legacy_offset,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn observe_scan_with_mode(
    connection: &Connection,
    file: &mut File,
    path: &str,
    character: &str,
    size: u64,
    scanner: Scanner,
    legacy_offset: u64,
    generation_writer: bool,
) -> Result<ScanObservation, String> {
    let generation = resolve_generation(connection, file, path, character, size)?;
    observe_scanner_cursor(
        connection,
        file,
        &generation,
        path,
        size,
        scanner,
        legacy_offset,
        generation_writer,
    )
}

pub(super) fn observe_idle_scans(
    connection: &Connection,
    file: &mut File,
    path: &str,
    character: &str,
    size: u64,
    scanners: &[(Scanner, u64)],
    generation_writer: bool,
) -> Result<Vec<(Scanner, u64)>, String> {
    let generation = resolve_generation(connection, file, path, character, size)?;
    let mut offsets = Vec::with_capacity(scanners.len());
    for (scanner, offset) in scanners {
        let observation = observe_scanner_cursor(
            connection,
            file,
            &generation,
            path,
            size,
            *scanner,
            *offset,
            generation_writer,
        )?;
        offsets.push((*scanner, observation.offset));
    }
    Ok(offsets)
}

fn advance_scan_fingerprint(
    connection: &Connection,
    id: i64,
    end: u64,
    hash: &[u8],
) -> Result<(), String> {
    connection.execute("UPDATE log_source_scan_state SET verified_offset=?,checkpoint=? WHERE source_id=? AND verified_offset<?",params![end,hash,id,end]).map_err(|e|e.to_string())?;
    Ok(())
}

pub(super) fn commit_scan(
    connection: &Connection,
    observation: &ScanObservation,
    file: &mut File,
    end: u64,
) -> Result<(), String> {
    if end == observation.offset {
        return Ok(());
    }
    let hash = match observation.fingerprint(end) {
        Some(hash) => hash,
        None => checkpoint(file, end).map_err(|e| e.to_string())?.0,
    };
    let changed=connection.execute("UPDATE log_source_scanner_cursors SET byte_offset=? WHERE source_id=? AND scanner=? AND byte_offset=?",params![end,observation.id,observation.scanner.key(),observation.offset]).map_err(|e|e.to_string())?;
    if changed != 1 {
        return Err("generation scanner cursor changed during transaction".into());
    }
    advance_scan_fingerprint(connection, observation.id, end, &hash)
}

/// An explicit user-requested rescan resets only its derived scanner cursor;
/// the historical fingerprint still represents observed physical bytes.
pub(super) fn rewind_scanner(connection: &Connection, scanner: Scanner) -> Result<(), String> {
    connection.execute("UPDATE log_source_scanner_cursors SET byte_offset=0,bootstrap_offset=0 WHERE scanner=?",[scanner.key()]).map_err(|e|e.to_string())?;
    if matches!(scanner, Scanner::Damage) {
        connection
            .execute("DELETE FROM log_source_damage_boundaries", [])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(super) fn load_damage_boundary(
    connection: &Connection,
    observation: &ScanObservation,
) -> Result<Option<String>, String> {
    connection.query_row("SELECT boundary_state FROM log_source_damage_boundaries WHERE source_id=? AND byte_offset=?",params![observation.id,observation.offset],|row|row.get(0)).optional().map_err(|e|e.to_string())
}

pub(super) fn save_damage_boundary(
    connection: &Connection,
    observation: &ScanObservation,
    end: u64,
    state: Option<&str>,
) -> Result<(), String> {
    if let Some(state) = state {
        connection.execute("INSERT INTO log_source_damage_boundaries(source_id,byte_offset,boundary_state) VALUES(?,?,?) ON CONFLICT(source_id) DO UPDATE SET byte_offset=excluded.byte_offset,boundary_state=excluded.boundary_state",params![observation.id,end,state]).map_err(|e|e.to_string())?;
    } else {
        connection
            .execute(
                "DELETE FROM log_source_damage_boundaries WHERE source_id=?",
                [observation.id],
            )
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub(super) fn commit_boundary(
    connection: &Connection,
    observation: &Observation,
    file: &mut File,
    end: u64,
    processed: &[u8],
    boundary_state: Option<&str>,
    last_mob: Option<&str>,
) -> Result<(), String> {
    // A normal batch already has the exact complete bytes it committed in
    // memory. Hash those, not another disk read that might see a changed file.
    // Very short/oversized records fall back to a bounded handle read.
    let hash = if processed.len() >= CHECKPOINT_BYTES
        && end.checked_sub(observation.offset) == Some(processed.len() as u64)
    {
        let mut hasher = Sha256::new();
        hasher.update(&observation.prefix);
        hasher.update(&processed[..CHECKPOINT_BYTES - observation.prefix.len()]);
        if end > CHECKPOINT_BYTES as u64 {
            hasher.update(&processed[processed.len() - CHECKPOINT_BYTES..]);
        }
        hasher.finalize().to_vec()
    } else {
        checkpoint(file, end).map_err(|e| e.to_string())?.0
    };
    let changed = connection.execute("UPDATE log_sources SET live_offset=?,checkpoint=?,boundary_state=?,last_mob=? WHERE id=? AND live_offset=?",params![end,hash,boundary_state,last_mob,observation.id,observation.offset]).map_err(|e|e.to_string())?;
    if changed != 1 {
        return Err("generation shadow cursor changed during transaction".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::database::Database;
    use std::{fs, io::Write};

    #[test]
    fn coverage_audit_distinguishes_missing_bootstrapped_and_ambiguous_sources() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(directory.path().join("test.db")).unwrap();
        db.migrate().unwrap();
        let mut connection = db.connect().unwrap();
        assert_eq!(audit_coverage(&connection).unwrap().legacy_cursors, 0);
        let path = directory.path().join("active.log");
        let archived = directory.path().join("archived.log");
        fs::write(&path, b"original\n").unwrap();
        let key = path.display().to_string();
        connection
            .execute(
                "INSERT INTO live_log_cursors(source_file,byte_offset,file_size) VALUES(?,9,9)",
                [&key],
            )
            .unwrap();
        connection.execute("INSERT INTO log_history_cursors(source_file,character_name,byte_offset,file_size) VALUES(?,'Tester',9,9)", [&key]).unwrap();
        let missing = audit_coverage(&connection).unwrap();
        assert_eq!(missing.legacy_cursors, 2);
        assert_eq!(missing.matching_cursors, 0);
        let mut file = File::open(&path).unwrap();
        let tx = connection.transaction().unwrap();
        let live = observe(&tx, &mut file, &key, "Tester", 9, 9).unwrap();
        let scan = observe_scan(&tx, &mut file, &key, "Tester", 9, Scanner::History, 9).unwrap();
        assert_eq!(live.id, scan.id);
        tx.commit().unwrap();
        let bootstrapped = audit_coverage(&connection).unwrap();
        assert_eq!(bootstrapped.matching_cursors, 2);
        assert_eq!(bootstrapped.unverified_bootstraps, 2);
        assert_eq!(bootstrapped.ambiguous_paths, 0);
        drop(file);
        fs::rename(&path, &archived).unwrap();
        fs::write(&path, b"new log!\n").unwrap();
        let mut file = File::open(&path).unwrap();
        let tx = connection.transaction().unwrap();
        let replacement = observe(&tx, &mut file, &key, "Tester", 9, 9).unwrap();
        assert_ne!(replacement.id, live.id);
        tx.commit().unwrap();
        let ambiguous = audit_coverage(&connection).unwrap();
        assert_eq!(ambiguous.ambiguous_paths, 1);
        assert_eq!(ambiguous.mismatched_generations, 1);
        assert_eq!(ambiguous.opaque_namespaces, 1);
        assert_eq!(ambiguous.incomplete_generations, 0);
        // The audit must not mutate any counters or advance either cursor.
        assert_eq!(audit_coverage(&connection).unwrap(), ambiguous);
    }

    #[test]
    fn history_first_fingerprint_recognizes_alias_and_rewind_does_not_change_generation() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("test.db")).unwrap();
        db.migrate().unwrap();
        let mut connection = db.connect().unwrap();
        let path = dir.path().join("fixture.log");
        let alias = dir.path().join("fixture.log.1");
        let content: Vec<u8> = (0..1600).map(|i| ((i * 29) % 253) as u8).collect();
        fs::write(&path, &content).unwrap();
        let mut file = File::open(&path).unwrap();
        let tx = connection.transaction().unwrap();
        let mut scan = observe_scan(
            &tx,
            &mut file,
            "fixture",
            "Tester",
            1600,
            Scanner::History,
            0,
        )
        .unwrap();
        for record in content.chunks(51) {
            scan.record(record, record.len() as u64);
        }
        assert_eq!(
            scan.fingerprint(1600).unwrap(),
            checkpoint(&mut file, 1600).unwrap().0
        );
        commit_scan(&tx, &scan, &mut file, 1600).unwrap();
        let id = scan.id;
        let live = observe(&tx, &mut file, "fixture", "Tester", 1600, 0).unwrap();
        assert_eq!(live.id, id);
        assert_eq!(live.offset, 0);
        commit_boundary(&tx, &live, &mut file, 400, &content[..400], None, None).unwrap();
        assert_eq!(
            tx.query_row(
                "SELECT verified_offset FROM log_source_scan_state WHERE source_id=?",
                [id],
                |r| r.get::<_, u64>(0)
            )
            .unwrap(),
            1600
        );
        tx.commit().unwrap();
        drop(file);
        fs::rename(&path, &alias).unwrap();
        let mut file = File::open(&alias).unwrap();
        let tx = connection.transaction().unwrap();
        let renamed =
            observe_scan(&tx, &mut file, "alias", "Tester", 1600, Scanner::History, 0).unwrap();
        assert_eq!(renamed.id, id);
        assert_eq!(renamed.offset, 1600);
        assert!(!renamed.agrees(0));
        rewind_scanner(&tx, Scanner::History).unwrap();
        let rewound =
            observe_scan(&tx, &mut file, "alias", "Tester", 1600, Scanner::History, 0).unwrap();
        assert_eq!(rewound.id, id);
        assert_eq!(rewound.offset, 0);
        let live = observe(&tx, &mut file, "alias", "Tester", 1600, 400).unwrap();
        assert_eq!(live.offset, 400);
        tx.commit().unwrap();
    }

    #[test]
    fn shadow_recognizes_append_rename_replacement_and_truncate_regrow() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(directory.path().join("test.db")).unwrap();
        db.migrate().unwrap();
        let mut connection = db.connect().unwrap();
        let active = directory.path().join("eqlog_Tester_P1999Green.txt");
        let rotated = directory.path().join("eqlog_Tester_P1999Green.txt.1");
        fs::write(&active, b"original\n").unwrap();
        let mut file = File::open(&active).unwrap();
        let transaction = connection.transaction().unwrap();
        let first = observe(&transaction, &mut file, "active", "Tester", 9, 0).unwrap();
        commit_boundary(
            &transaction,
            &first,
            &mut file,
            9,
            b"original\n",
            None,
            None,
        )
        .unwrap();
        transaction.commit().unwrap();
        drop(file);
        fs::OpenOptions::new()
            .append(true)
            .open(&active)
            .unwrap()
            .write_all(b"append\n")
            .unwrap();
        let mut file = File::open(&active).unwrap();
        let transaction = connection.transaction().unwrap();
        let append = observe(&transaction, &mut file, "active", "Tester", 16, 9).unwrap();
        assert_eq!(append.id, first.id);
        commit_boundary(
            &transaction,
            &append,
            &mut file,
            16,
            b"append\n",
            None,
            None,
        )
        .unwrap();
        transaction.commit().unwrap();
        drop(file);
        fs::rename(&active, &rotated).unwrap();
        let mut file = File::open(&rotated).unwrap();
        let transaction = connection.transaction().unwrap();
        let alias = observe(&transaction, &mut file, "rotated", "Tester", 16, 0).unwrap();
        assert_eq!(alias.id, first.id);
        assert_eq!(alias.offset, 16);
        assert!(!alias.agrees(0));
        transaction.commit().unwrap();
        fs::write(&active, b"replacement!!!!\n").unwrap();
        let mut file = File::open(&active).unwrap();
        let transaction = connection.transaction().unwrap();
        let replacement = observe(&transaction, &mut file, "active", "Tester", 16, 16).unwrap();
        assert_ne!(replacement.id, first.id);
        assert_eq!(replacement.offset, 0);
        commit_boundary(
            &transaction,
            &replacement,
            &mut file,
            16,
            b"replacement!!!!\n",
            None,
            None,
        )
        .unwrap();
        transaction.commit().unwrap();
        drop(file);
        fs::write(&active, b"regrown content\n").unwrap();
        let mut file = File::open(&active).unwrap();
        let transaction = connection.transaction().unwrap();
        let regrown = observe(&transaction, &mut file, "active", "Tester", 16, 16).unwrap();
        assert_ne!(regrown.id, replacement.id);
        assert_eq!(regrown.offset, 0);
        transaction.commit().unwrap();
    }

    #[test]
    fn buffered_checkpoint_matches_disk_at_prefix_and_tail_boundaries() {
        let directory = tempfile::tempdir().unwrap();
        let db = Database::open(directory.path().join("test.db")).unwrap();
        db.migrate().unwrap();
        let mut connection = db.connect().unwrap();
        let path = directory.path().join("fixture.log");
        let content: Vec<u8> = (0..1600).map(|i| ((i * 29) % 253) as u8).collect();
        fs::write(&path, &content).unwrap();
        let mut file = File::open(path).unwrap();
        let mut start = 0;
        for end in [100, 400, 656, 1000, 1600] {
            let transaction = connection.transaction().unwrap();
            let observed = observe(
                &transaction,
                &mut file,
                "fixture",
                "Tester",
                content.len() as u64,
                start as u64,
            )
            .unwrap();
            assert_eq!(observed.id, 1);
            assert_eq!(observed.offset, start as u64);
            commit_boundary(
                &transaction,
                &observed,
                &mut file,
                end as u64,
                &content[start..end],
                None,
                None,
            )
            .unwrap();
            let actual: Vec<u8> = transaction
                .query_row("SELECT checkpoint FROM log_sources WHERE id=1", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(actual, checkpoint(&mut file, end as u64).unwrap().0);
            transaction.commit().unwrap();
            start = end;
        }
    }
}
