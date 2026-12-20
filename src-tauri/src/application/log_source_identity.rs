//! Opt-in generation-aware shadow cursor, independent of legacy event keys.
//! One indexed lookup and bounded checkpoint per batch, never per log line.
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::OnceLock,
};

const CHECKPOINT_BYTES: usize = 256;

pub(super) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("ELT_LOG_SOURCE_SHADOW").as_deref() == Ok("1"))
}

#[cfg(windows)]
fn physical_key(file: &File) -> io::Result<String> {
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
fn physical_key(file: &File) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let info = file.metadata()?;
    Ok(format!("unix:{}:{}", info.dev(), info.ino()))
}

#[cfg(not(any(windows, unix)))]
fn physical_key(_file: &File) -> io::Result<String> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "file identity unavailable",
    ))
}

fn checkpoint(file: &mut File, offset: u64) -> io::Result<(Vec<u8>, Vec<u8>)> {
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
    pub boundary_state: Option<String>,
    pub last_mob: Option<String>,
    prefix: Vec<u8>,
}

impl Observation {
    pub fn agrees(&self, legacy_offset: u64) -> bool {
        self.offset == legacy_offset
    }
}

/// Inspect the *already opened* handle, not the path (which can be renamed
/// while that handle is being read). An initial legacy cursor is an explicit
/// bootstrap, not proof that its earlier bytes belong to this generation.
/// All callers run inside the same transaction as legacy cursor writes.
pub(super) fn observe(
    connection: &Connection,
    file: &mut File,
    path: &str,
    character: &str,
    size: u64,
    legacy_offset: u64,
) -> Result<Observation, String> {
    let key = physical_key(file).map_err(|e| e.to_string())?;
    let prior = connection
        .query_row(
            "SELECT id,live_offset,checkpoint,boundary_state,last_mob FROM log_sources
         WHERE physical_key=? ORDER BY id DESC LIMIT 1",
            [&key],
            |row| {
                Ok((
                    Observation {
                        id: row.get(0)?,
                        offset: row.get(1)?,
                        boundary_state: row.get(3)?,
                        last_mob: row.get(4)?,
                        prefix: Vec::new(),
                    },
                    row.get::<_, Vec<u8>>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let verified_prefix = match &prior {
        Some((state, hash)) if state.offset <= size => {
            let (actual, prefix) = checkpoint(file, state.offset).map_err(|e| e.to_string())?;
            (actual == *hash).then_some(prefix)
        }
        _ => None,
    };
    let observation = if let Some(prefix) = verified_prefix {
        let mut observation = prior.expect("validated existing generation").0;
        observation.prefix = prefix;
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
        let bootstrap = if prior.is_none() && !known_path {
            legacy_offset.min(size)
        } else {
            0
        };
        let (hash, prefix) = checkpoint(file, bootstrap).map_err(|e| e.to_string())?;
        connection.execute("INSERT INTO log_sources(physical_key,character_name,server_name,bootstrap_offset,live_offset,checkpoint) VALUES(?,?,'Green',?,?,?)",params![key,character,bootstrap,bootstrap,hash]).map_err(|e|e.to_string())?;
        Observation {
            id: connection.last_insert_rowid(),
            offset: bootstrap,
            boundary_state: None,
            last_mob: None,
            prefix,
        }
    };
    connection
        .execute(
            "INSERT OR IGNORE INTO log_source_aliases(source_id,path) VALUES(?,?)",
            params![observation.id, path],
        )
        .map_err(|e| e.to_string())?;
    if !observation.agrees(legacy_offset) {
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
