//! Restore is a startup operation, never a mutation of a running database.
use crate::infrastructure::database::{Database, LogSourceMode};
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn sibling(target: &Path, suffix: &str) -> PathBuf {
    let mut name = target.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Held for the lifetime of AppState, including every runtime worker.
pub(super) fn acquire_instance(target: &Path) -> Result<File, String> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sibling(target, ".instance-lock"))
        .map_err(err)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if lock.try_lock().is_ok() {
            return Ok(lock);
        }
        if Instant::now() >= deadline {
            return Err(
                "Another Loot Tracker instance is using this database. Close it and try again."
                    .into(),
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn read_only(path: &Path) -> Result<Connection, String> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(err)
}

fn validate(connection: &Connection) -> Result<(), String> {
    super::services::validate_database(connection)?;
    let recognized: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='app_settings')",
            [],
            |row| row.get(0),
        )
        .map_err(err)?;
    if !recognized {
        return Err("Not a Loot Tracker database".into());
    }
    if Database::read_source_mode(connection).map_err(err)? != LogSourceMode::Legacy {
        return Err("This backup uses an unsupported canonical log-source mode".into());
    }
    Ok(())
}

fn copy(
    source: &Connection,
    destination: &mut Connection,
    mut progress: impl FnMut(u64, u64),
) -> Result<(), String> {
    let backup = Backup::new(source, destination).map_err(err)?;
    let mut last_progress = Instant::now();
    let mut last_remaining = i32::MAX;
    loop {
        let result = backup.step(1024).map_err(err)?;
        let pages = backup.progress();
        progress(
            (pages.pagecount - pages.remaining).max(0) as u64,
            pages.pagecount.max(0) as u64,
        );
        if result == StepResult::Done {
            return Ok(());
        }
        if pages.remaining < last_remaining {
            last_progress = Instant::now();
            last_remaining = pages.remaining;
        }
        if last_progress.elapsed() > Duration::from_secs(30) {
            return Err("SQLite backup made no progress for 30 seconds".into());
        }
        if result != StepResult::More {
            thread::sleep(Duration::from_millis(25));
        }
    }
}

fn marker(path: &Path) -> Result<(), String> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(err)?
        .sync_all()
        .map_err(err)
}

fn unique_folder(target: &Path, kind: &str) -> PathBuf {
    sibling(
        target,
        &format!(".restore-{kind}-{:016x}", rand::random::<u64>()),
    )
}

struct StagingDirectory(PathBuf);
impl Drop for StagingDirectory {
    fn drop(&mut self) {
        // Only remove files created by this staging request, never a selected
        // backup or a prior recovery. On successful rename these no longer exist.
        for name in [
            "selected.db",
            "selected.db-wal",
            "selected.db-shm",
            "selected.db-journal",
            "ready",
        ] {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

/// Snapshot and migrate a private copy. No active database connection is changed.
pub(super) fn stage(
    target: &Path,
    selected: &Path,
    mut progress: impl FnMut(u64, u64),
) -> Result<(), String> {
    if fs::canonicalize(selected).map_err(err)? == fs::canonicalize(target).map_err(err)? {
        return Err("Choose a backup, not the active database".into());
    }
    let pending = sibling(target, ".restore-pending");
    if pending.exists() {
        return Err("A restore is already staged; restart the app to apply it".into());
    }
    let source = read_only(selected)?;
    validate(&source)?;
    let staging = unique_folder(target, "staging");
    fs::create_dir(&staging).map_err(err)?;
    let staging = StagingDirectory(staging);
    let snapshot = staging.0.join("selected.db");
    {
        let mut destination = Connection::open(&snapshot).map_err(err)?;
        copy(&source, &mut destination, &mut progress)?;
    }
    drop(source);
    let staged = Database::open(&snapshot).map_err(err)?;
    staged.migrate().map_err(err)?;
    {
        let connection = staged.connect().map_err(err)?;
        validate(&connection)?;
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(err)?;
    }
    drop(staged);
    marker(&staging.0.join("ready"))?;
    fs::rename(&staging.0, &pending).map_err(err)?;
    Ok(())
}

/// Run only under the lifetime instance lock, before Database::open or workers.
/// Recovery is retained in an archive, and a crash during apply rolls back on next launch.
pub(super) fn apply_pending(target: &Path) -> Result<Option<String>, String> {
    let pending = sibling(target, ".restore-pending");
    if !pending.exists() {
        return Ok(None);
    }
    if !pending.join("ready").is_file() {
        return Err(format!("Incomplete staged restore: {}", pending.display()));
    }
    let recovery = pending.join("recovery.db");
    let applying = pending.join("applying");
    let completed = pending.join("completed");
    let rollback_marker = pending.join("rolled-back");
    let mut rolled_back = rollback_marker.exists();
    if !completed.exists() {
        // Exclusive locking additionally protects against older app builds that
        // do not know about the instance lock. Never create a missing target.
        let mut current =
            Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(err)?;
        current.busy_timeout(Duration::from_secs(5)).map_err(err)?;
        current
            .execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE; COMMIT;")
            .map_err(err)?;
        if applying.exists() {
            let original = read_only(&recovery)?;
            validate(&original)?;
            copy(&original, &mut current, |_, _| {})?;
            validate(&current)?;
            rolled_back = true;
        } else {
            let selected = read_only(&pending.join("selected.db"))?;
            validate(&selected)?;
            validate(&current)?;
            // Recovery may exist from a crash before the applying marker:
            // overwrite only this uncommitted recovery, never an archived one.
            {
                let mut original = Connection::open(&recovery).map_err(err)?;
                copy(&current, &mut original, |_, _| {})?;
                validate(&original)?;
            }
            marker(&applying)?;
            if let Err(error) =
                copy(&selected, &mut current, |_, _| {}).and_then(|_| validate(&current))
            {
                tracing::error!(%error, "Restore failed; reverting to pre-restore snapshot");
                let original = read_only(&recovery)?;
                validate(&original)?;
                copy(&original, &mut current, |_, _| {})?;
                validate(&current)?;
                rolled_back = true;
            }
        }
        drop(current);
        // Persist the outcome before archiving. If interrupted earlier, retry
        // recovery instead of exposing a potentially partial restore.
        if rolled_back && !rollback_marker.exists() {
            marker(&rollback_marker)?;
        }
        marker(&completed)?;
    }
    let archive = unique_folder(target, "archive");
    fs::rename(&pending, &archive).map_err(err)?;
    let outcome = if rolled_back {
        "Restore rolled back"
    } else {
        "Restore completed"
    };
    Ok(Some(format!(
        "{outcome}. Recovery backup: {}",
        archive.join("recovery.db").display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(path: &Path, value: &str) {
        let db = Database::open(path).unwrap();
        db.migrate().unwrap();
        db.connect()
            .unwrap()
            .execute(
                "INSERT INTO app_settings(key,value) VALUES('restore_test',?1)",
                [value],
            )
            .unwrap();
    }
    fn value(path: &Path) -> String {
        read_only(path)
            .unwrap()
            .query_row(
                "SELECT value FROM app_settings WHERE key='restore_test'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }
    #[test]
    fn restores_only_on_restart_and_keeps_latest_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("active.db");
        let selected = dir.path().join("backup.db");
        fixture(&target, "current");
        fixture(&selected, "backup");
        let _instance = acquire_instance(&target).unwrap();
        stage(&target, &selected, |_, _| {}).unwrap();
        assert_eq!(value(&target), "current");
        Connection::open(&target)
            .unwrap()
            .execute(
                "UPDATE app_settings SET value='latest' WHERE key='restore_test'",
                [],
            )
            .unwrap();
        assert!(apply_pending(&target).unwrap().is_some());
        assert_eq!(value(&target), "backup");
        let archive = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".restore-archive-")
            })
            .unwrap()
            .path();
        assert_eq!(value(&archive.join("recovery.db")), "latest");
        assert!(apply_pending(&target).unwrap().is_none());
    }
    #[test]
    fn interrupted_apply_recovers_original() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("active.db");
        let selected = dir.path().join("backup.db");
        fixture(&target, "current");
        fixture(&selected, "backup");
        let _instance = acquire_instance(&target).unwrap();
        stage(&target, &selected, |_, _| {}).unwrap();
        let pending = sibling(&target, ".restore-pending");
        copy(
            &read_only(&target).unwrap(),
            &mut Connection::open(pending.join("recovery.db")).unwrap(),
            |_, _| {},
        )
        .unwrap();
        marker(&pending.join("applying")).unwrap();
        Connection::open(&target)
            .unwrap()
            .execute(
                "UPDATE app_settings SET value='partial' WHERE key='restore_test'",
                [],
            )
            .unwrap();
        assert!(apply_pending(&target)
            .unwrap()
            .unwrap()
            .contains("rolled back"));
        assert_eq!(value(&target), "current");
    }

    #[test]
    fn runtime_database_clones_keep_the_instance_lock() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("active.db");
        fixture(&target, "current");
        let db = Database::open(&target)
            .unwrap()
            .with_instance_lock(acquire_instance(&target).unwrap());
        let worker = db.clone();
        drop(db);
        let other = OpenOptions::new()
            .read(true)
            .write(true)
            .open(sibling(&target, ".instance-lock"))
            .unwrap();
        assert!(other.try_lock().is_err());
        drop(worker);
        assert!(other.try_lock().is_ok());
    }

    #[test]
    fn active_database_and_second_restore_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("active.db");
        let selected = dir.path().join("backup.db");
        fixture(&target, "current");
        fixture(&selected, "backup");
        assert!(stage(&target, &target, |_, _| {}).is_err());
        stage(&target, &selected, |_, _| {}).unwrap();
        assert!(stage(&target, &selected, |_, _| {}).is_err());
        assert_eq!(value(&target), "current");
    }
}
