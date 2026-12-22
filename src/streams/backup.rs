// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Complete SQLite online snapshots and fail-closed restart-only restore.
//! All methods are blocking and MUST run off the GTK main context, except the
//! startup-only handoff, which is executed by the first SQLite worker.
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags,
};

use super::storage::{
    self, optional_state, sidecar, FileState, Storage, StorageError, StorageResult, APPLICATION_ID,
    SCHEMA_VERSION,
};

const MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const REQUEST: &str = ".broadcaster-d1-restore-request";
const CANDIDATE_PREFIX: &str = ".broadcaster-d1-import-";
const RECOVERY_PREFIX: &str = ".broadcaster-d1-recovery-";
/// The unchanged bytes of a database that could not be opened any more.
const DAMAGED_PREFIX: &str = "broadcaster-damaged-";
/// First line of a request that replaces a usable database.
const REPLACE_USABLE: &str = "D1";
/// First line of a request that replaces a database that cannot be opened.
/// Earlier versions do not know it and refuse the request without any change.
const REPLACE_DAMAGED: &str = "D1-DAMAGED";
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];
static STARTUP_ARMED: AtomicBool = AtomicBool::new(false);
static STARTUP_RESTORE_LOCK: Mutex<()> = Mutex::new(());
// Once pre-open recovery fails, every initializer must refuse the database
// for the remainder of this process, even when the primary startup flag was
// consumed by the first attempt. Restart is required before retrying recovery.
static STARTUP_RESTORE_FAILED: AtomicBool = AtomicBool::new(false);
static RESTORE_PROCESSED: AtomicBool = AtomicBool::new(false);

/// Set only on the primary GtkApplication's startup signal (not a second
/// command-line process registering with an already-running application).
pub(crate) fn arm_primary_startup() {
    STARTUP_ARMED.store(true, Ordering::SeqCst);
}

pub(crate) fn suppress_automatic_refresh_this_startup() -> bool {
    RESTORE_PROCESSED.load(Ordering::SeqCst)
}

pub(super) fn check_startup_restore(storage: &Storage) -> StorageResult<()> {
    check_startup_restore_with(
        storage,
        &STARTUP_RESTORE_LOCK,
        &STARTUP_ARMED,
        &STARTUP_RESTORE_FAILED,
        &RESTORE_PROCESSED,
        apply_pending,
    )
}

// The injected pre-open action lets tests prove the real serialized gate
// remains closed after a failure without poisoning process-global test state.
fn check_startup_restore_with(
    storage: &Storage,
    lock: &Mutex<()>,
    armed: &AtomicBool,
    failed: &AtomicBool,
    processed: &AtomicBool,
    restore: impl FnOnce(&Path) -> StorageResult<()>,
) -> StorageResult<()> {
    // Serialize the *decision* and the entire restore: no racing initializer
    // may open old or partially restored SQLite bytes while this runs.
    let _guard = lock.lock().map_err(|_| StorageError::StorageFailure)?;
    if failed.load(Ordering::SeqCst) {
        return Err(StorageError::StorageFailure);
    }
    if armed.swap(false, Ordering::SeqCst) {
        // Consuming the one-time flag must NOT grant the next initializer
        // success when the attempted recovery returned an error.
        if let Err(error) = restore(storage.database_path()) {
            failed.store(true, Ordering::SeqCst);
            processed.store(true, Ordering::SeqCst);
            return Err(error);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SnapshotCounts {
    pub playlists: i64,
    pub channels: i64,
    pub guides: i64,
    pub programmes: i64,
}

struct Temporary {
    path: PathBuf,
    cleanup: bool,
}
impl Temporary {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            cleanup: true,
        }
    }
    fn keep(mut self) -> PathBuf {
        self.cleanup = false;
        std::mem::take(&mut self.path)
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        if self.cleanup {
            let _ = fs::remove_file(&self.path);
            for suffix in ["-wal", "-shm", "-journal"] {
                let _ = fs::remove_file(format!("{}{}", self.path.display(), suffix));
            }
        }
    }
}

pub(crate) struct PreparedImport {
    candidate: Temporary,
    pub counts: SnapshotCounts,
}

fn random_file(parent: &Path, prefix: &str) -> PathBuf {
    parent.join(format!("{prefix}{}.sqlite3", uuid::Uuid::new_v4()))
}

fn create_private(path: &Path) -> StorageResult<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|_| StorageError::PermissionDenied)
}

fn sync_dir(path: &Path) -> StorageResult<()> {
    File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|_| StorageError::StorageFailure)
}

fn stand_alone(path: &Path) -> StorageResult<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        if fs::symlink_metadata(format!("{}{}", path.display(), suffix)).is_ok() {
            return Err(StorageError::IncompatibleDatabase);
        }
    }
    Ok(())
}

fn verify_snapshot(path: &Path, allow_older: bool) -> StorageResult<(Connection, i64)> {
    storage::require_private_file(path)?;
    let metadata = fs::metadata(path).map_err(|_| StorageError::PermissionDenied)?;
    if metadata.len() < 100 || metadata.len() > MAX_SNAPSHOT_BYTES {
        return Err(StorageError::IncompatibleDatabase);
    }
    stand_alone(path)?;
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    let journal: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    if journal != "delete" {
        return Err(StorageError::IncompatibleDatabase);
    }
    let id: i64 = conn
        .query_row("PRAGMA application_id", [], |r| r.get(0))
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    if id != APPLICATION_ID || !(if allow_older { 3..=5 } else { 5..=5 }).contains(&version) {
        return Err(StorageError::IncompatibleDatabase);
    }
    storage::validate_snapshot_schema(&conn, version)?;
    validate_snapshot_inputs(&conn)?;
    Ok((conn, version))
}

/// Schema and integrity checks alone do not establish that externally
/// supplied rows passed the application's normal ingestion rules. Recheck
/// those trust-relevant values in the private, read-only candidate before a
/// restore can be confirmed or published at startup. No rows are rewritten.
fn validate_snapshot_inputs(conn: &Connection) -> StorageResult<()> {
    let mut stmt = conn
        .prepare("SELECT stream_url FROM iptv_channels")
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    for row in rows {
        let url = row.map_err(|_| StorageError::IncompatibleDatabase)?;
        if !super::model::valid_imported_http_url(&url) {
            return Err(StorageError::IncompatibleDatabase);
        }
    }
    let mut stmt = conn
        .prepare("SELECT origin_locator FROM iptv_sources WHERE origin_kind='remote_url'")
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    for row in rows {
        let url = row.map_err(|_| StorageError::IncompatibleDatabase)?;
        if !super::model::valid_imported_http_url(&url) {
            return Err(StorageError::IncompatibleDatabase);
        }
    }
    // Reject local origins that could never have come from the GTK file
    // selector. Keep previously selected file:/// and portal URIs valid.
    for table in ["iptv_sources", "epg_sources"] {
        let query = format!("SELECT origin_locator FROM {table} WHERE origin_kind='local_file'");
        let mut stmt = conn
            .prepare(&query)
            .map_err(|_| StorageError::IncompatibleDatabase)?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|_| StorageError::IncompatibleDatabase)?;
        for row in rows {
            let uri = row.map_err(|_| StorageError::IncompatibleDatabase)?;
            if !super::model::valid_local_file_locator(&uri) {
                return Err(StorageError::IncompatibleDatabase);
            }
        }
    }
    let mut stmt = conn
        .prepare("SELECT origin_locator FROM epg_sources WHERE origin_kind='remote_url'")
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| StorageError::IncompatibleDatabase)?;
    for row in rows {
        let url = row.map_err(|_| StorageError::IncompatibleDatabase)?;
        // This is the same syntax guard used by the EPG fetch path, not a
        // new decision about whether restored explicit_lan consent persists.
        if crate::epg::network::validate_remote_url(&url).is_err() {
            return Err(StorageError::IncompatibleDatabase);
        }
    }
    Ok(())
}

fn counts(conn: &Connection) -> StorageResult<SnapshotCounts> {
    let count = |table: &str| -> StorageResult<i64> {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .map_err(|_| StorageError::CorruptDatabase)
    };
    Ok(SnapshotCounts {
        playlists: count("iptv_sources")?,
        channels: count("iptv_channels")?,
        guides: count("epg_sources")?,
        programmes: count("epg_programmes")?,
    })
}

fn snapshot_bytes(conn: &Connection) -> StorageResult<u64> {
    let pages: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .map_err(storage::map_sql)?;
    let size: i64 = conn
        .query_row("PRAGMA page_size", [], |r| r.get(0))
        .map_err(storage::map_sql)?;
    let pages = u64::try_from(pages).map_err(|_| StorageError::CorruptDatabase)?;
    let size = u64::try_from(size).map_err(|_| StorageError::CorruptDatabase)?;
    pages.checked_mul(size).ok_or(StorageError::CorruptDatabase)
}

fn online_backup(source: &Connection, target: &Path) -> StorageResult<()> {
    online_backup_cancellable(source, target, &AtomicBool::new(false))
}

fn online_backup_cancellable(
    source: &Connection,
    target: &Path,
    cancelled: &AtomicBool,
) -> StorageResult<()> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(StorageError::Declined);
    }
    let file = create_private(target)?;
    drop(file);
    let mut dest = Connection::open_with_flags(target, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|_| StorageError::StorageFailure)?;
    {
        let backup = Backup::new(source, &mut dest).map_err(storage::map_sql)?;
        // SQLite BUSY/LOCKED can otherwise spin indefinitely when another
        // process keeps a read/write lock. A finite deadline prevents export
        // from retaining a worker forever under a hostile or broken source.
        // 512 pages per step keeps WAL writers responsive for large guides.
        let deadline = Instant::now() + Duration::from_secs(900);
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err(StorageError::Declined);
            }
            if Instant::now() >= deadline {
                return Err(StorageError::StorageFailure);
            }
            let status = backup.step(512).map_err(storage::map_sql)?;
            match status {
                StepResult::Done => break,
                StepResult::More | StepResult::Busy | StepResult::Locked => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                // The upstream enum is explicitly non-exhaustive. Never
                // guess whether a future result means a completed snapshot.
                _ => return Err(StorageError::StorageFailure),
            }
        }
    }
    // Online backup of a WAL source can preserve the source journal-mode
    // header. Convert the independent destination to a standalone DELETE
    // snapshot before publication; never publish an orphaned WAL dependency.
    let mode: String = dest
        .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
        .map_err(storage::map_sql)?;
    if mode != "delete" {
        return Err(StorageError::StorageFailure);
    }
    dest.close().map_err(|_| StorageError::StorageFailure)?;
    File::open(target)
        .and_then(|file| file.sync_all())
        .map_err(|_| StorageError::StorageFailure)?;
    Ok(())
}

/// Export as a new, private 0600 file in the user-chosen folder. The hard-link
/// is an atomic no-clobber publish even under a destination symlink race.
// Test convenience only; production export remains cancellable.
#[cfg(test)]
pub(crate) fn export(storage: &Storage, destination: &Path) -> StorageResult<SnapshotCounts> {
    export_cancellable(storage, destination, &AtomicBool::new(false))
}

pub(crate) fn export_cancellable(
    storage: &Storage,
    destination: &Path,
    cancelled: &AtomicBool,
) -> StorageResult<SnapshotCounts> {
    export_with_sync(storage, destination, cancelled, sync_dir)
}

fn export_with_sync(
    storage: &Storage,
    destination: &Path,
    cancelled: &AtomicBool,
    mut sync: impl FnMut(&Path) -> StorageResult<()>,
) -> StorageResult<SnapshotCounts> {
    let parent = destination.parent().ok_or(StorageError::InvalidInput)?;
    if !parent.is_dir() || destination.file_name().is_none() {
        return Err(StorageError::InvalidInput);
    }
    if fs::symlink_metadata(destination).is_ok() {
        return Err(StorageError::AlreadyExists);
    }
    let source = storage.connect()?;
    // Preflight file-system space before copying potentially gigabytes of EPG
    // cache. Free-space queries can be unavailable on portal mounts: the
    // underlying SQLite/file-copy I/O failures are still authoritative.
    let estimated_bytes = snapshot_bytes(&source)?;
    check_space(parent, estimated_bytes)?;
    let candidate_path = random_file(parent, ".broadcaster-export-");
    let stage = Temporary::new(candidate_path.clone());
    online_backup_cancellable(&source, &candidate_path, cancelled)?;
    let (check, _) = verify_snapshot(&candidate_path, false)?;
    let result = counts(&check)?;
    drop(check);
    if cancelled.load(Ordering::Relaxed) {
        return Err(StorageError::Declined);
    }
    sync(parent)?;
    fs::hard_link(&candidate_path, destination).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            StorageError::AlreadyExists
        } else {
            StorageError::StorageFailure
        }
    })?;
    // After publish, cancellation cannot revoke an already committed backup.
    // A failed durability sync attempts a guarded rollback of exactly the
    // inode that was published, never an unrelated user-created replacement.
    if let Err(err) = sync(parent) {
        discard_export_link(destination, &candidate_path, parent);
        return Err(err);
    }
    drop(stage);
    // Destination has already been durably published by the preceding sync.
    // Final cleanup sync is best effort; failure cannot turn a complete,
    // verified backup into an ambiguous reported failure.
    let _ = sync(parent);
    Ok(result)
}

#[cfg(unix)]
fn discard_export_link(destination: &Path, stage: &Path, parent: &Path) {
    use std::os::unix::fs::MetadataExt;
    if let (Ok(dest), Ok(copy)) = (
        fs::symlink_metadata(destination),
        fs::symlink_metadata(stage),
    ) {
        if dest.file_type().is_file()
            && copy.file_type().is_file()
            && dest.dev() == copy.dev()
            && dest.ino() == copy.ino()
        {
            let _ = fs::remove_file(destination);
            let _ = sync_dir(parent);
        }
    }
}

#[cfg(not(unix))]
fn discard_export_link(_destination: &Path, _stage: &Path, _parent: &Path) {}

fn check_space(dir: &Path, required: u64) -> StorageResult<()> {
    // GIO is already used by the GTK FileDialog; query only public filesystem
    // free-space metadata, never provider names, paths or hidden portal data.
    use adw::{gio, prelude::*};
    let file = gio::File::for_path(dir);
    if let Ok(info) = file.query_filesystem_info("filesystem::free", gio::Cancellable::NONE) {
        let free = info.attribute_uint64("filesystem::free");
        if free != 0 && free < required.saturating_add(required / 10) {
            return Err(StorageError::StorageFailure);
        }
    }
    Ok(())
}

/// Untrusted picker input: bound a no-follow single-file copy in the private
/// application directory; NEVER open the user-selected original read/write.
// Test convenience only; production import uses the cancellable preflight.
#[cfg(test)]
pub(crate) fn prepare_import(storage: &Storage, input: &Path) -> StorageResult<PreparedImport> {
    prepare_import_cancellable(storage, input, &AtomicBool::new(false))
}

pub(crate) fn prepare_import_cancellable(
    storage: &Storage,
    input: &Path,
    cancelled: &AtomicBool,
) -> StorageResult<PreparedImport> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(StorageError::Declined);
    }
    storage::ensure_private_parent(storage.database_path())?;
    let parent = storage
        .database_path()
        .parent()
        .ok_or(StorageError::InvalidInput)?;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // Linux uses different O_NOFOLLOW values on the two supported Flatpak
    // architectures.  Do not hard-code the x86_64 value for all Unix targets:
    // on AArch64 it instead sets O_LARGEFILE, permitting a symlink import.
    // Fail compilation for other Unix targets until their ABI is audited.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    const O_NOFOLLOW: i32 = 0o400000;
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    const O_NOFOLLOW: i32 = 0o100000;
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NOFOLLOW);
    let mut reader = opts
        .open(input)
        .map_err(|_| StorageError::PermissionDenied)?;
    let source_meta = reader
        .metadata()
        .map_err(|_| StorageError::PermissionDenied)?;
    if !source_meta.is_file() || source_meta.len() < 100 || source_meta.len() > MAX_SNAPSHOT_BYTES {
        return Err(StorageError::IncompatibleDatabase);
    }
    #[cfg(unix)]
    {
        let live =
            fs::metadata(storage.database_path()).map_err(|_| StorageError::PermissionDenied)?;
        if live.dev() == source_meta.dev() && live.ino() == source_meta.ino() {
            return Err(StorageError::InvalidInput);
        }
    }
    check_space(parent, source_meta.len().saturating_mul(2))?;
    let candidate = Temporary::new(random_file(parent, CANDIDATE_PREFIX));
    let mut writer = create_private(&candidate.path)?;
    copy_import_bytes(
        &mut reader,
        &mut writer,
        source_meta.len(),
        cancelled,
        |_| Ok(()),
    )?;
    writer
        .sync_all()
        .map_err(|_| StorageError::StorageFailure)?;
    drop(writer);
    if cancelled.load(Ordering::Relaxed) {
        return Err(StorageError::Declined);
    }
    let (probe, version) = verify_snapshot(&candidate.path, true)?;
    drop(probe);
    if version < SCHEMA_VERSION {
        storage::upgrade_import_stage(&candidate.path, version)?;
    }
    let (probe, _) = verify_snapshot(&candidate.path, false)?;
    let summary = counts(&probe)?;
    drop(probe);
    sync_dir(parent)?;
    Ok(PreparedImport {
        candidate,
        counts: summary,
    })
}

/// The same bounded copy path is exercised by production imports and test
/// failures. The callback is an inert no-op in production, but lets tests
/// deterministically cancel *after* data was copied, without timing races.
fn copy_import_bytes(
    reader: &mut impl Read,
    writer: &mut impl Write,
    expected_len: u64,
    cancelled: &AtomicBool,
    mut after_chunk: impl FnMut(u64) -> StorageResult<()>,
) -> StorageResult<()> {
    let mut copied = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err(StorageError::Declined);
        }
        let read = reader
            .read(&mut buffer)
            .map_err(|_| StorageError::StorageFailure)?;
        if read == 0 {
            break;
        }
        copied = copied
            .checked_add(read as u64)
            .ok_or(StorageError::IncompatibleDatabase)?;
        if copied > MAX_SNAPSHOT_BYTES || copied > expected_len {
            return Err(StorageError::IncompatibleDatabase);
        }
        writer
            .write_all(&buffer[..read])
            .map_err(|_| StorageError::StorageFailure)?;
        after_chunk(copied)?;
    }
    if copied != expected_len {
        return Err(StorageError::IncompatibleDatabase);
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(StorageError::Declined);
    }
    Ok(())
}

/// Confirmation does not touch the currently open database. A fixed private
/// marker is published durably; the next primary application startup performs
/// the replacement before the first SQLite connection and scheduler.
pub(crate) fn confirm_import(storage: &Storage, prepared: PreparedImport) -> StorageResult<()> {
    confirm_import_with_sync(storage, prepared, sync_dir)
}

/// The journal's hard-link publication transfers ownership of the import
/// candidate to the next startup. Never let Temporary::drop unlink it once
/// a marker can survive a crash, even if the following fsync reports failure.
/// The injected sync function is used to reproduce each durability boundary.
fn confirm_import_with_sync(
    storage: &Storage,
    prepared: PreparedImport,
    mut sync: impl FnMut(&Path) -> StorageResult<()>,
) -> StorageResult<()> {
    let parent = storage
        .database_path()
        .parent()
        .ok_or(StorageError::InvalidInput)?;
    let marker = parent.join(REQUEST);
    if fs::symlink_metadata(&marker).is_ok() {
        return Err(StorageError::AlreadyExists);
    }
    // SQLite cannot take a snapshot of a database that it cannot read. Its
    // files are then set aside unchanged instead.
    let damaged = storage::is_unusable(storage.database_path())?;
    let (kind, prefix) = if damaged {
        (REPLACE_DAMAGED, DAMAGED_PREFIX)
    } else {
        // A restart needs space for a full consistent recovery snapshot before
        // any byte of the previous database is replaced.
        let old = storage.connect()?;
        check_space(parent, snapshot_bytes(&old)?)?;
        (REPLACE_USABLE, RECOVERY_PREFIX)
    };
    let recovery = random_file(parent, prefix);
    let candidate_name = prepared
        .candidate
        .path
        .file_name()
        .ok_or(StorageError::InvalidInput)?;
    let recovery_name = recovery.file_name().ok_or(StorageError::InvalidInput)?;
    let staged =
        Temporary::new(parent.join(format!(".broadcaster-d1-marker-{}", uuid::Uuid::new_v4())));
    let mut file = create_private(&staged.path)?;
    write!(
        file,
        "{kind}\n{}\n{}\n",
        candidate_name.to_string_lossy(),
        recovery_name.to_string_lossy()
    )
    .map_err(|_| StorageError::StorageFailure)?;
    file.sync_all().map_err(|_| StorageError::StorageFailure)?;
    drop(file);
    sync(parent)?;
    fs::hard_link(&staged.path, &marker).map_err(|error| {
        if error.kind() == std::io::ErrorKind::AlreadyExists {
            StorageError::AlreadyExists
        } else {
            StorageError::StorageFailure
        }
    })?;
    // COMMIT POINT: marker is visible, and a restart may now perform the
    // restore. Preserve the candidate unconditionally, including if fsync,
    // unlink of the temporary marker, or cleanup subsequently fails.
    let _persisted_candidate = prepared.candidate.keep();
    sync(parent)?;
    drop(staged);
    sync(parent)
}

fn marker_name(parent: &Path, value: &str, prefix: &str) -> StorageResult<PathBuf> {
    let Some(uuid) = value
        .strip_prefix(prefix)
        .and_then(|v| v.strip_suffix(".sqlite3"))
    else {
        return Err(StorageError::IncompatibleDatabase);
    };
    if !is_generated_id(uuid) {
        return Err(StorageError::IncompatibleDatabase);
    }
    Ok(parent.join(value))
}

/// Only the exact spelling that Broadcaster writes itself.
fn is_generated_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id)
        .is_ok_and(|uuid| uuid.get_version_num() == 4 && uuid.to_string() == id)
}

/// A restore that the next start completes.
struct Request {
    damaged: bool,
    candidate: PathBuf,
    recovery: PathBuf,
}

/// Fails for a request that Broadcaster did not write, without following links.
fn read_request(parent: &Path) -> StorageResult<Option<Request>> {
    let marker = parent.join(REQUEST);
    let Some(state) = optional_state(&marker)? else {
        return Ok(None);
    };
    if state.bytes > 256 {
        return Err(StorageError::IncompatibleDatabase);
    }
    let text = fs::read_to_string(&marker).map_err(|_| StorageError::IncompatibleDatabase)?;
    let lines: Vec<&str> = text.lines().collect();
    let [kind, candidate, recovery] = lines[..] else {
        return Err(StorageError::IncompatibleDatabase);
    };
    let (damaged, prefix) = match kind {
        REPLACE_USABLE => (false, RECOVERY_PREFIX),
        REPLACE_DAMAGED => (true, DAMAGED_PREFIX),
        _ => return Err(StorageError::IncompatibleDatabase),
    };
    Ok(Some(Request {
        damaged,
        candidate: marker_name(parent, candidate, CANDIDATE_PREFIX)?,
        recovery: marker_name(parent, recovery, prefix)?,
    }))
}

fn checkpoint_old(path: &Path) -> StorageResult<()> {
    storage::require_private_file(path)?;
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|_| StorageError::StorageFailure)?;
    conn.busy_timeout(Duration::from_secs(5))
        .map_err(storage::map_sql)?;
    let checkpoint: (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .map_err(storage::map_sql)?;
    if checkpoint.0 != 0 {
        return Err(StorageError::StorageFailure);
    }
    let journal: String = conn
        .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
        .map_err(storage::map_sql)?;
    if journal != "delete" {
        return Err(StorageError::StorageFailure);
    }
    conn.close().map_err(|_| StorageError::StorageFailure)?;
    stand_alone(path)
}

/// Replaces the database in one step. The other file keeps its name as well.
fn replace_with(file: &Path, database: &Path) -> StorageResult<()> {
    let parent = database.parent().ok_or(StorageError::InvalidInput)?;
    let link = Temporary::new(random_file(parent, ".broadcaster-d1-rollback-"));
    fs::hard_link(file, &link.path).map_err(|_| StorageError::StorageFailure)?;
    fs::rename(&link.path, database).map_err(|_| StorageError::StorageFailure)?;
    sync_dir(parent)
}

/// Checks everything before the first change and never replaces a file.
fn move_sidecars(from: &Path, to: &Path) -> StorageResult<()> {
    let mut present = Vec::new();
    for suffix in SIDECARS {
        let paths = (sidecar(from, suffix), sidecar(to, suffix));
        match (optional_state(&paths.0)?, optional_state(&paths.1)?) {
            (Some(_), None) => present.push(paths),
            (Some(_), Some(_)) => return Err(StorageError::AlreadyExists),
            (None, _) => {}
        }
    }
    for (from, to) in present {
        fs::rename(from, to).map_err(|_| StorageError::StorageFailure)?;
    }
    Ok(())
}

/// Why Broadcaster kept a copy of the database.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryReason {
    Restore,
    Damaged,
    Update,
}

/// A former database next to the current one. Only the user removes it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RecoveryCopy {
    name: String,
    pub reason: RecoveryReason,
    pub modified_at: i64,
    pub bytes: u64,
    /// The database file and its sidecars at the time of listing.
    files: (FileState, [Option<FileState>; 3]),
}

fn recovery_reason(name: &str, database: &str) -> Option<RecoveryReason> {
    let name = name.strip_suffix(".sqlite3")?;
    if let Some(id) = name.strip_prefix(RECOVERY_PREFIX) {
        return is_generated_id(id).then_some(RecoveryReason::Restore);
    }
    if let Some(id) = name.strip_prefix(DAMAGED_PREFIX) {
        return is_generated_id(id).then_some(RecoveryReason::Damaged);
    }
    let (version, id) = name
        .strip_prefix('.')?
        .strip_prefix(database)?
        .strip_prefix("-v")?
        .split_once("-recovery-")?;
    (!version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()) && is_generated_id(id))
        .then_some(RecoveryReason::Update)
}

fn recovery_files(path: &Path) -> StorageResult<(FileState, [Option<FileState>; 3])> {
    let [journal, wal, shm] = SIDECARS.map(|suffix| optional_state(&sidecar(path, suffix)));
    Ok((FileState::of(path)?, [journal?, wal?, shm?]))
}

/// Newest first. A copy that a prepared restore still needs is left out.
pub(crate) fn recovery_copies(storage: &Storage) -> StorageResult<Vec<RecoveryCopy>> {
    let database = storage.database_path();
    storage::ensure_private_parent(database)?;
    let parent = database.parent().ok_or(StorageError::InvalidInput)?;
    let database = database
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(StorageError::InvalidInput)?;
    let pending = read_request(parent)?;
    let mut copies = Vec::new();
    for entry in fs::read_dir(parent).map_err(|_| StorageError::PermissionDenied)? {
        let entry = entry.map_err(|_| StorageError::StorageFailure)?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Some(reason) = recovery_reason(&name, database) else {
            continue;
        };
        let path = parent.join(&name);
        if pending
            .as_ref()
            .is_some_and(|request| request.recovery == path)
        {
            continue;
        }
        // Links and files that Broadcaster did not create are left out.
        let Ok(files) = recovery_files(&path) else {
            continue;
        };
        let sidecars: u64 = files.1.iter().flatten().map(|state| state.bytes).sum();
        copies.push(RecoveryCopy {
            name,
            reason,
            modified_at: files.0.modified_at,
            bytes: files.0.bytes.saturating_add(sidecars),
            files,
        });
    }
    copies.sort_by(|a, b| {
        b.modified_at
            .cmp(&a.modified_at)
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(copies)
}

/// Deletes one copy that the user selected and confirmed. If one of its files
/// was changed or replaced since the list was shown, nothing is deleted.
pub(crate) fn delete_recovery_copy(storage: &Storage, copy: &RecoveryCopy) -> StorageResult<()> {
    match recovery_copies(storage)?
        .iter()
        .find(|current| current.name == copy.name)
    {
        None => return Err(StorageError::NotFound),
        Some(current) if current != copy => return Err(StorageError::SnapshotMismatch),
        Some(_) => {}
    }
    let parent = storage
        .database_path()
        .parent()
        .ok_or(StorageError::InvalidInput)?;
    let path = parent.join(&copy.name);
    // The main file goes last, so an interrupted deletion stays in the list.
    for suffix in SIDECARS {
        match fs::remove_file(sidecar(&path, suffix)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(StorageError::PermissionDenied),
        }
    }
    fs::remove_file(&path).map_err(|_| StorageError::PermissionDenied)?;
    sync_dir(parent)
}

/// Replace a database that cannot be opened. Every step can be repeated after an
/// interruption, and the original files are only ever renamed, never written.
/// An unexpected file fails before the first change and keeps the request.
fn replace_damaged(
    database: &Path,
    candidate: &Path,
    kept: &Path,
    mut sync: impl FnMut(&Path) -> StorageResult<()>,
) -> StorageResult<()> {
    let parent = database.parent().ok_or(StorageError::InvalidInput)?;
    // Also checks the sidecars. The user may have removed the damaged file.
    let current = match optional_state(database)? {
        Some(_) => Some(recovery_files(database)?.0),
        None => None,
    };
    let original = optional_state(kept)?;
    if optional_state(candidate)?.is_some() && verify_snapshot(candidate, false).is_ok() {
        match (&original, &current) {
            // Until the candidate is in place, both names are the same file.
            (Some(original), Some(current)) if !original.is_same_file(current) => {
                return Err(StorageError::SnapshotMismatch)
            }
            (Some(_), _) | (None, None) => {}
            (None, Some(_)) => {
                // Check the sidecars before anything is linked.
                for suffix in SIDECARS {
                    if optional_state(&sidecar(kept, suffix))?.is_some() {
                        return Err(StorageError::AlreadyExists);
                    }
                }
                fs::hard_link(database, kept).map_err(|_| StorageError::StorageFailure)?;
                sync(parent)?;
            }
        }
        // SQLite would apply a leftover journal to the restored database.
        move_sidecars(database, kept)?;
        sync(parent)?;
        fs::rename(candidate, database).map_err(|_| StorageError::StorageFailure)?;
        sync(parent)?;
    }
    // Also checks its sidecars before the first change below.
    let original = match optional_state(kept)? {
        Some(_) => recovery_files(kept)?.0,
        None => return Ok(()),
    };
    match optional_state(database)? {
        // The original file is still in place.
        Some(current) if original.is_same_file(&current) => {}
        // The restored backup, or a working database that the user put there.
        // A temporary failure is an error, and the next start tries again.
        Some(_) if !storage::is_unusable(database)? => return Ok(()),
        // Nothing proves where this file comes from. Being of no use for
        // Broadcaster does not make it worthless, so every file stays.
        Some(_) => return Err(StorageError::SnapshotMismatch),
        None => {
            for suffix in SIDECARS {
                if optional_state(&sidecar(database, suffix))?.is_some() {
                    return Err(StorageError::SnapshotMismatch);
                }
            }
            // Unlike a rename, this can never replace a file.
            fs::hard_link(kept, database).map_err(|_| StorageError::StorageFailure)?;
            sync(parent)?;
        }
    }
    // Nothing was restored. Return to the original files.
    move_sidecars(kept, database)?;
    fs::remove_file(kept).map_err(|_| StorageError::StorageFailure)?;
    sync(parent)
}

fn apply_pending(database: &Path) -> StorageResult<()> {
    apply_pending_with_sync(database, sync_dir)
}

// The journal fsync boundaries are injectable only to exercise actual
// restart/rollback control flow, not a mock SQLite replacement.
fn apply_pending_with_sync(
    database: &Path,
    mut sync: impl FnMut(&Path) -> StorageResult<()>,
) -> StorageResult<()> {
    let parent = database.parent().ok_or(StorageError::InvalidInput)?;
    storage::ensure_private_parent(database)?;
    let marker = parent.join(REQUEST);
    if optional_state(&marker)?.is_none() {
        return Ok(());
    }
    RESTORE_PROCESSED.store(true, Ordering::SeqCst);
    let Some(Request {
        damaged,
        candidate,
        recovery,
    }) = read_request(parent)?
    else {
        return Err(StorageError::IncompatibleDatabase);
    };
    if damaged {
        replace_damaged(database, &candidate, &recovery, &mut sync)?;
        fs::remove_file(&marker).map_err(|_| StorageError::StorageFailure)?;
        return sync(parent);
    }
    // Until the restore is finished, the candidate keeps its own name. If the
    // database is the same file, it is the imported backup and nothing else.
    let current = optional_state(database)?;
    let installed = match (&current, optional_state(&candidate)) {
        (Some(current), Ok(Some(candidate))) => current.is_same_file(&candidate),
        _ => false,
    };
    // Only a return to the previous database makes these two the same file. If
    // it was interrupted, it is completed and the restore does not start again.
    let returned = match (&current, optional_state(&recovery)?) {
        (Some(current), Some(recovery)) => current.is_same_file(&recovery),
        _ => false,
    };
    // The candidate can also be missing or damaged: it was removed, or an older
    // version was interrupted after it had moved the candidate into place.
    let intact = verify_snapshot(&candidate, false).is_ok();
    if installed || returned || !intact {
        return_to_previous(database, &recovery, current.filter(|_| installed))?;
        if installed || intact {
            sync(parent)?;
            fs::remove_file(&candidate).map_err(|_| StorageError::StorageFailure)?;
            sync(parent)?;
        }
        fs::remove_file(&marker).map_err(|_| StorageError::StorageFailure)?;
        return sync(parent);
    }
    let previous = if optional_state(&recovery)?.is_some() {
        drop(verify_snapshot(&recovery, false)?);
        let previous = optional_state(database)?;
        // The recovery copy only covers the database that it was made from.
        if stand_alone(database).is_err()
            || (previous.is_some() && !same_content(database, &recovery)?)
        {
            return Err(StorageError::SnapshotMismatch);
        }
        previous
    } else {
        // Checked first, because the checkpoint writes to the file.
        if storage::is_unusable(database)? {
            return Err(StorageError::SnapshotMismatch);
        }
        checkpoint_old(database)?;
        let previous = optional_state(database)?;
        let old = Storage::at(database).connect()?;
        // Publish a fully verified recovery snapshot, never a partially
        // written one. If the application stops halfway through an online
        // backup, restart can safely retry from the still-intact old DB.
        let recovery_stage = Temporary::new(random_file(parent, ".broadcaster-d1-recovery-stage-"));
        online_backup(&old, &recovery_stage.path)?;
        drop(old);
        let (check, _) = verify_snapshot(&recovery_stage.path, false)?;
        drop(check);
        sync(parent)?;
        fs::hard_link(&recovery_stage.path, &recovery).map_err(|_| StorageError::StorageFailure)?;
        sync(parent)?;
        drop(recovery_stage);
        sync(parent)?;
        previous
    };
    // Nothing may have changed since the recovery copy was made or compared.
    if optional_state(database)? != previous || stand_alone(database).is_err() {
        return Err(StorageError::SnapshotMismatch);
    }
    if previous.is_some() {
        replace_with(&candidate, database)?;
    } else {
        fs::hard_link(&candidate, database).map_err(|_| StorageError::StorageFailure)?;
    }
    let installed = FileState::of(database)?;
    sync(parent)?;
    let valid = Storage::at(database)
        .connect()
        .and_then(|connection| storage::validate_snapshot_schema(&connection, SCHEMA_VERSION))
        .is_ok();
    if !valid {
        return_to_previous(database, &recovery, Some(installed))?;
    }
    // From here on, the next start accepts the database as it is.
    fs::remove_file(&candidate).map_err(|_| StorageError::StorageFailure)?;
    sync(parent)?;
    if !valid {
        return Err(StorageError::CorruptDatabase);
    }
    fs::remove_file(&marker).map_err(|_| StorageError::StorageFailure)?;
    sync(parent)
}

/// Ends an interrupted restore of a usable database without its backup.
/// `installed` is the state of the database if it is the imported backup, which
/// may be replaced. Any other file stays, because nothing proves where it comes
/// from.
fn return_to_previous(
    database: &Path,
    recovery: &Path,
    installed: Option<FileState>,
) -> StorageResult<()> {
    let Some(previous) = optional_state(recovery)? else {
        // No recovery means replacement has never begun. Refuse to discard a
        // marker unless the original SQLite DB is sound. Opening it for writing
        // could apply a journal that belongs to another file, so check first.
        if storage::is_unusable(database)? {
            return Err(StorageError::SnapshotMismatch);
        }
        let original = Storage::at(database).connect()?;
        return storage::validate_snapshot_schema(&original, SCHEMA_VERSION);
    };
    let Some(current) = optional_state(database)? else {
        drop(verify_snapshot(recovery, false)?);
        if stand_alone(database).is_err() {
            return Err(StorageError::SnapshotMismatch);
        }
        // Unlike a rename, this can never replace a file.
        fs::hard_link(recovery, database).map_err(|_| StorageError::StorageFailure)?;
        return sync_dir(database.parent().ok_or(StorageError::InvalidInput)?);
    };
    if current.is_same_file(&previous) {
        drop(verify_snapshot(recovery, false)?);
        return stand_alone(database).map_err(|_| StorageError::SnapshotMismatch);
    }
    if installed.is_some() {
        drop(verify_snapshot(recovery, false)?);
        // The verification takes a while, so look at the database again. SQLite
        // would also apply a leftover journal to the previous database.
        if optional_state(database)? != installed || stand_alone(database).is_err() {
            return Err(StorageError::SnapshotMismatch);
        }
        return replace_with(recovery, database);
    }
    // The previous database, the restored backup, or a working database that the
    // user put there. The recovery copy stays available in every case.
    if storage::is_unusable(database)? {
        return Err(StorageError::SnapshotMismatch);
    }
    Ok(())
}

/// Whether a recovery copy still has the content of the database. SQLite counts
/// changes and schema versions of each file separately in the header.
fn same_content(database: &Path, recovery: &Path) -> StorageResult<bool> {
    const OWN_HEADER_FIELDS: [std::ops::Range<usize>; 4] = [18..20, 24..28, 40..44, 92..100];
    let open = |path: &Path| File::open(path).map_err(|_| StorageError::PermissionDenied);
    let (mut database, mut recovery) = (open(database)?, open(recovery)?);
    let mut first = true;
    loop {
        let mut blocks = [Vec::new(), Vec::new()];
        for (file, block) in [&mut database, &mut recovery].into_iter().zip(&mut blocks) {
            file.take(1024 * 1024)
                .read_to_end(block)
                .map_err(|_| StorageError::StorageFailure)?;
            if first && block.len() >= 100 {
                for field in OWN_HEADER_FIELDS {
                    block[field].fill(0);
                }
            }
        }
        if blocks[0] != blocks[1] {
            return Ok(false);
        }
        if blocks[0].is_empty() {
            return Ok(true);
        }
        first = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{params, OptionalExtension};

    struct Sandbox(PathBuf);
    impl Sandbox {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("broadcaster-backup-test-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self(path)
        }
        fn storage(&self) -> Storage {
            Storage::at(self.0.join("live.sqlite3"))
        }
    }
    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn seed(storage: &Storage, label: &str) {
        let db = storage.connect().unwrap();
        db.execute("INSERT INTO iptv_sources
            (id,name,origin_kind,origin_locator,enabled,auto_refresh,refresh_interval_seconds,created_at,updated_at)
            VALUES ('playlist-1',?1,'remote_url','https://invalid.example/private?token=secret',1,1,43200,100,100)", params![label]).unwrap();
        db.execute("INSERT INTO iptv_channels
            (id,source_id,playlist_order,imported_name,stream_url,created_at,updated_at)
            VALUES ('channel-1','playlist-1',0,'Fictional channel','https://invalid.example/live',100,100)", []).unwrap();
        db.execute(
            "INSERT INTO epg_sources (id,name,origin_kind,origin_locator,created_at,updated_at)
            VALUES ('guide-1','Fake guide','local_file','file:///nonexistent/guide.xml',100,100)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO epg_playlist_links
            (playlist_source_id,guide_source_id,updated_at) VALUES ('playlist-1','guide-1',100)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO iptv_channel_favourites (channel_id) VALUES ('channel-1')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn failed_startup_recovery_never_allows_later_initializer_to_open_database() {
        use std::sync::{atomic::AtomicUsize, mpsc};

        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        let lock = Mutex::new(());
        let armed = AtomicBool::new(true);
        let failed = AtomicBool::new(false);
        let processed = AtomicBool::new(false);
        let restore_attempts = AtomicUsize::new(0);
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        // The first initializer is paused inside the actual pre-open gate.
        // A second initializer starts while the first owns the mutex and must
        // then observe the durable error instead of opening SQLite.
        std::thread::scope(|scope| {
            // The receiver is Send but not Sync. Move the rendezvous handles
            // into the first thread, retaining shared references to gate state.
            let first_storage = &storage;
            let first_lock = &lock;
            let first_armed = &armed;
            let first_failed = &failed;
            let first_processed = &processed;
            let first_attempts = &restore_attempts;
            let first = scope.spawn(move || {
                check_startup_restore_with(
                    first_storage,
                    first_lock,
                    first_armed,
                    first_failed,
                    first_processed,
                    |_| {
                        first_attempts.fetch_add(1, Ordering::SeqCst);
                        entered_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                        Err(StorageError::StorageFailure)
                    },
                )
            });
            entered_rx.recv().unwrap();
            let second = scope.spawn(|| {
                let result = check_startup_restore_with(
                    &storage,
                    &lock,
                    &armed,
                    &failed,
                    &processed,
                    |_| panic!("second initializer must not retry failed recovery"),
                );
                // Storage::initialize cannot reach its database-opening code
                // unless this exact pre-open gate succeeds.
                if result.is_ok() {
                    storage.initialize().unwrap();
                }
                result
            });
            release_tx.send(()).unwrap();
            assert!(first.join().unwrap().is_err());
            assert!(second.join().unwrap().is_err());
        });
        assert!(failed.load(Ordering::SeqCst));
        assert!(processed.load(Ordering::SeqCst));
        assert_eq!(restore_attempts.load(Ordering::SeqCst), 1);
        assert!(!storage.database_path().exists(), "no live DB may open");

        // Even a repeated primary-startup arm in the same process cannot
        // bypass the sticky failure. A fresh process starts with fresh state.
        armed.store(true, Ordering::SeqCst);
        assert!(check_startup_restore_with(
            &storage,
            &lock,
            &armed,
            &failed,
            &processed,
            |_| panic!("rearming must not trigger recovery after failure"),
        )
        .is_err());
        assert!(!storage.database_path().exists());

        let fresh_lock = Mutex::new(());
        let fresh_armed = AtomicBool::new(true);
        let fresh_failed = AtomicBool::new(false);
        let fresh_processed = AtomicBool::new(false);
        let fresh_attempts = AtomicUsize::new(0);
        for _ in 0..2 {
            check_startup_restore_with(
                &storage,
                &fresh_lock,
                &fresh_armed,
                &fresh_failed,
                &fresh_processed,
                |_| {
                    fresh_attempts.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .unwrap();
        }
        assert_eq!(fresh_attempts.load(Ordering::SeqCst), 1);
        assert!(!fresh_failed.load(Ordering::SeqCst));
        assert!(!fresh_processed.load(Ordering::SeqCst));
    }

    #[test]
    fn committed_wal_snapshot_preserves_guide_and_refresh_state() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        let source = storage.connect().unwrap();
        source.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        seed(&storage, "original");
        let exported = sandbox.0.join("export.sqlite3");
        assert_eq!(export(&storage, &exported).unwrap().playlists, 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&exported).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let snapshot = Storage::at(exported).connect().unwrap();
        let state: (i64, i64, i64) = snapshot
            .query_row(
                "SELECT auto_refresh,refresh_interval_seconds,
             (SELECT COUNT(*) FROM epg_playlist_links WHERE playlist_source_id='playlist-1')
             FROM iptv_sources WHERE id='playlist-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, (1, 43200, 1));
        let favourites: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM iptv_channel_favourites", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(favourites, 1);
    }

    #[test]
    fn full_replacement_is_deferred_until_restart_and_recoverable() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "first");
        let backup = sandbox.0.join("old.sqlite3");
        export(&storage, &backup).unwrap();
        storage
            .connect()
            .unwrap()
            .execute(
                "UPDATE iptv_sources SET name='second' WHERE id='playlist-1'",
                [],
            )
            .unwrap();
        let prepared = prepare_import(&storage, &backup).unwrap();
        assert_eq!(prepared.counts.channels, 1);
        assert_eq!(prepared.counts.guides, 1);
        confirm_import(&storage, prepared).unwrap();
        let before: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            before, "second",
            "confirmation must never mutate the live database"
        );
        apply_pending(storage.database_path()).unwrap();
        let after: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after, "first");
        let recovery = fs::read_dir(&sandbox.0)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with(RECOVERY_PREFIX)
            })
            .unwrap();
        let previous: String = Storage::at(recovery)
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(previous, "second");
    }

    #[test]
    fn only_finished_recovery_copies_can_be_listed_and_deleted() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        let id = || uuid::Uuid::new_v4();
        let write =
            |name: &str, bytes: usize| write_private(&sandbox.0.join(name), &vec![0; bytes]);
        let restored = format!("{RECOVERY_PREFIX}{}.sqlite3", id());
        let damaged = format!("{DAMAGED_PREFIX}{}.sqlite3", id());
        let updated = format!(".live.sqlite3-v1-recovery-{}.sqlite3", id());
        let needed = format!("{RECOVERY_PREFIX}{}.sqlite3", id());
        for name in [&restored, &damaged, &updated, &needed] {
            write(name, 100);
        }
        write(&format!("{damaged}-wal"), 50);
        write_private(
            &sandbox.0.join(REQUEST),
            format!(
                "{REPLACE_USABLE}\n{CANDIDATE_PREFIX}{}.sqlite3\n{needed}\n",
                id()
            )
            .as_bytes(),
        );
        // None of these is a finished copy of this database.
        let unrelated = [
            format!("{RECOVERY_PREFIX}stage-{}.sqlite3", id()),
            format!("{CANDIDATE_PREFIX}{}.sqlite3", id()),
            format!(".other.sqlite3-v1-recovery-{}.sqlite3", id()),
            format!("{RECOVERY_PREFIX}notes.sqlite3"),
            // Broadcaster writes neither this spelling nor this kind of ID.
            format!("{RECOVERY_PREFIX}{}.sqlite3", id().simple()),
            format!("{RECOVERY_PREFIX}{}.sqlite3", uuid::Uuid::nil()),
            "personal.sqlite3".to_owned(),
        ];
        for name in &unrelated {
            write(name, 1);
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            sandbox.0.join("personal.sqlite3"),
            sandbox.0.join(format!("{RECOVERY_PREFIX}{}.sqlite3", id())),
        )
        .unwrap();

        let copies = recovery_copies(&storage).unwrap();
        let find = |name: &str| copies.iter().find(|copy| copy.name == name).unwrap();
        assert_eq!(copies.len(), 3);
        assert_eq!(find(&restored).reason, RecoveryReason::Restore);
        assert_eq!(find(&updated).reason, RecoveryReason::Update);
        let damaged_copy = find(&damaged);
        assert_eq!(
            (damaged_copy.reason, damaged_copy.bytes),
            (RecoveryReason::Damaged, 150)
        );

        delete_recovery_copy(&storage, damaged_copy).unwrap();
        assert!(!sandbox.0.join(&damaged).exists());
        assert!(!sandbox.0.join(format!("{damaged}-wal")).exists());
        assert_eq!(
            delete_recovery_copy(&storage, damaged_copy),
            Err(StorageError::NotFound)
        );
        let forged = RecoveryCopy {
            name: needed.clone(),
            ..damaged_copy.clone()
        };
        assert!(delete_recovery_copy(&storage, &forged).is_err());
        let forged = RecoveryCopy {
            name: "live.sqlite3".into(),
            ..damaged_copy.clone()
        };
        assert!(delete_recovery_copy(&storage, &forged).is_err());
        for name in [&restored, &updated, &needed].into_iter().chain(&unrelated) {
            assert!(sandbox.0.join(name).exists(), "{name}");
        }
        storage.connect().unwrap();
    }

    fn write_private(path: &Path, bytes: &[u8]) {
        let _ = fs::remove_file(path);
        create_private(path).unwrap().write_all(bytes).unwrap();
    }

    /// Name and content of every file.
    fn files(sandbox: &Sandbox) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        fs::read_dir(&sandbox.0)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .map(|path| (path.clone(), fs::read(path).unwrap_or_default()))
            .collect()
    }

    #[test]
    fn a_recovery_copy_that_changed_after_it_was_listed_is_not_deleted() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        let path = random_file(&sandbox.0, RECOVERY_PREFIX);
        let wal = sidecar(&path, "-wal");
        let other = sandbox.0.join("other");
        let changes: [&dyn Fn(); 5] = [
            // another file with the same name, size and date
            &|| {
                let modified = fs::metadata(&path).unwrap().modified().unwrap();
                write_private(&other, &[1; 100]);
                File::options()
                    .write(true)
                    .open(&other)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
                fs::rename(&other, &path).unwrap();
            },
            &|| {
                write_private(&other, &[0; 50]);
                fs::rename(&other, &wal).unwrap();
            },
            &|| fs::remove_file(&wal).unwrap(),
            &|| write_private(&sidecar(&path, "-journal"), b"new"),
            &|| fs::write(&path, [2; 100]).unwrap(),
        ];
        for change in changes {
            write_private(&path, &[0; 100]);
            write_private(&wal, &[0; 50]);
            let _ = fs::remove_file(sidecar(&path, "-journal"));
            let listed = recovery_copies(&storage).unwrap().remove(0);
            change();
            let before = files(&sandbox);
            assert_eq!(
                delete_recovery_copy(&storage, &listed),
                Err(StorageError::SnapshotMismatch)
            );
            assert_eq!(files(&sandbox), before);
        }
        // The refreshed list works again.
        let listed = recovery_copies(&storage).unwrap().remove(0);
        delete_recovery_copy(&storage, &listed).unwrap();
        assert!(!path.exists() && !wal.exists());
    }

    #[cfg(unix)]
    #[test]
    fn links_and_unknown_restore_requests_never_lead_to_a_deletion() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        let personal = sandbox.0.join("personal");
        write_private(&personal, b"personal");
        let path = random_file(&sandbox.0, RECOVERY_PREFIX);
        write_private(&path, &[0; 100]);
        let listed = recovery_copies(&storage).unwrap().remove(0);
        std::os::unix::fs::symlink(&personal, sidecar(&path, "-wal")).unwrap();
        assert!(recovery_copies(&storage).unwrap().is_empty());
        assert!(delete_recovery_copy(&storage, &listed).is_err());
        fs::remove_file(sidecar(&path, "-wal")).unwrap();

        let marker = sandbox.0.join(REQUEST);
        std::os::unix::fs::symlink(&personal, &marker).unwrap();
        assert!(recovery_copies(&storage).is_err());
        fs::remove_file(&marker).unwrap();
        for text in ["D1\n", "unknown\na\nb\n", &"D1\n".repeat(200)] {
            write_private(&marker, text.as_bytes());
            assert!(recovery_copies(&storage).is_err());
            assert!(delete_recovery_copy(&storage, &listed).is_err());
        }
        assert!(path.exists() && personal.exists());
    }

    fn file_with_prefix(directory: &Path, prefix: &str) -> Option<PathBuf> {
        fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with(prefix) && name.ends_with(".sqlite3")
            })
    }

    fn source_name(storage: &Storage) -> String {
        storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |row| row.get(0))
            .unwrap()
    }

    /// Returns the bytes of the damaged database and a backup made before.
    fn damaged(sandbox: &Sandbox, damage: impl FnOnce(&mut Vec<u8>)) -> (Vec<u8>, PathBuf) {
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "from backup");
        let backup = sandbox.0.join("backup.sqlite3");
        export(&storage, &backup).unwrap();
        let mut bytes = fs::read(storage.database_path()).unwrap();
        damage(&mut bytes);
        fs::write(storage.database_path(), &bytes).unwrap();
        (bytes, backup)
    }

    #[test]
    fn a_backup_replaces_a_damaged_database_and_keeps_its_files() {
        let damages: [fn(&mut Vec<u8>); 3] = [
            // not a database any more
            |bytes| bytes[..100].fill(0x55),
            // opens, but its content is broken
            |bytes| {
                let end = bytes.len();
                bytes[4096..end].fill(0xff);
            },
            // written by a newer version
            |bytes| bytes[60..64].copy_from_slice(&99_u32.to_be_bytes()),
        ];
        for damage in damages {
            let sandbox = Sandbox::new();
            let storage = sandbox.storage();
            let (original, backup) = damaged(&sandbox, damage);
            assert!(storage.initialize().is_err());

            let prepared = prepare_import(&storage, &backup).unwrap();
            confirm_import(&storage, prepared).unwrap();
            assert_eq!(fs::read(storage.database_path()).unwrap(), original);
            // A leftover journal belongs to the damaged file only.
            let journal = sidecar(storage.database_path(), "-journal");
            write_private(&journal, b"leftover");

            apply_pending(storage.database_path()).unwrap();
            storage.initialize().unwrap();
            assert_eq!(source_name(&storage), "from backup");
            assert!(!journal.exists());
            assert!(!sandbox.0.join(REQUEST).exists());
            let kept = file_with_prefix(&sandbox.0, DAMAGED_PREFIX).unwrap();
            assert_eq!(fs::read(&kept).unwrap(), original);
            assert_eq!(fs::read(sidecar(&kept, "-journal")).unwrap(), b"leftover");
        }
    }

    #[test]
    fn replacing_a_damaged_database_survives_an_interruption_at_every_step() {
        for failing_sync in 0..4 {
            let sandbox = Sandbox::new();
            let storage = sandbox.storage();
            let (_, backup) = damaged(&sandbox, |bytes| bytes[..100].fill(0x55));
            let prepared = prepare_import(&storage, &backup).unwrap();
            confirm_import(&storage, prepared).unwrap();
            let mut calls = 0;
            let interrupted = apply_pending_with_sync(storage.database_path(), |_| {
                calls += 1;
                if calls > failing_sync {
                    Err(StorageError::StorageFailure)
                } else {
                    Ok(())
                }
            });
            assert!(interrupted.is_err());
            apply_pending(storage.database_path()).unwrap();
            assert_eq!(source_name(&storage), "from backup");
            assert!(file_with_prefix(&sandbox.0, DAMAGED_PREFIX).is_some());
        }
    }

    #[test]
    fn a_lost_backup_leaves_the_damaged_database_untouched() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        let (original, backup) = damaged(&sandbox, |bytes| bytes[..100].fill(0x55));
        let prepared = prepare_import(&storage, &backup).unwrap();
        let candidate = prepared.candidate.path.clone();
        confirm_import(&storage, prepared).unwrap();
        fs::write(&candidate, b"broken as well").unwrap();
        apply_pending(storage.database_path()).unwrap();
        assert_eq!(fs::read(storage.database_path()).unwrap(), original);
        assert!(!sandbox.0.join(REQUEST).exists());
        // The user can stage another backup.
        let prepared = prepare_import(&storage, &backup).unwrap();
        confirm_import(&storage, prepared).unwrap();
        apply_pending(storage.database_path()).unwrap();
        assert_eq!(source_name(&storage), "from backup");
    }

    #[test]
    fn an_unexpected_file_stops_the_replacement_without_any_change() {
        type Change = fn(&Path, &Path);
        let changes: [Change; 4] = [
            // another file already has the name of the kept database
            |_, kept| write_private(kept, b"unrelated"),
            |_, kept| write_private(&sidecar(kept, "-wal"), b"unrelated"),
            #[cfg(unix)]
            |database, _| {
                std::os::unix::fs::symlink("/dev/null", sidecar(database, "-journal")).unwrap();
            },
            #[cfg(unix)]
            |database, _| {
                let moved = database.with_extension("moved");
                fs::rename(database, &moved).unwrap();
                std::os::unix::fs::symlink(moved, database).unwrap();
            },
        ];
        for change in changes {
            let sandbox = Sandbox::new();
            let storage = sandbox.storage();
            let (_, backup) = damaged(&sandbox, |bytes| bytes[..100].fill(0x55));
            confirm_import(&storage, prepare_import(&storage, &backup).unwrap()).unwrap();
            let request = read_request(&sandbox.0).unwrap().unwrap();
            change(storage.database_path(), &request.recovery);
            let before = files(&sandbox);
            assert!(apply_pending(storage.database_path()).is_err());
            assert_eq!(files(&sandbox), before);
        }
    }

    #[test]
    fn a_failed_replacement_returns_the_original_database_with_its_journal() {
        // The backup disappears before the start, and then after each step.
        for step in 0..=2 {
            let sandbox = Sandbox::new();
            let storage = sandbox.storage();
            let (original, backup) = damaged(&sandbox, |bytes| bytes[..100].fill(0x55));
            confirm_import(&storage, prepare_import(&storage, &backup).unwrap()).unwrap();
            let request = read_request(&sandbox.0).unwrap().unwrap();
            let journal = sidecar(storage.database_path(), "-journal");
            write_private(&journal, b"original");
            if step > 0 {
                let mut calls = 0;
                let _ = apply_pending_with_sync(storage.database_path(), |_| {
                    calls += 1;
                    if calls == step {
                        Err(StorageError::StorageFailure)
                    } else {
                        Ok(())
                    }
                });
            }
            fs::remove_file(&request.candidate).unwrap();
            apply_pending(storage.database_path()).unwrap();
            assert_eq!(fs::read(storage.database_path()).unwrap(), original);
            assert_eq!(fs::read(&journal).unwrap(), b"original");
            assert!(!request.recovery.exists() && !sandbox.0.join(REQUEST).exists());
        }

        // The original file is only left under the name of the recovery copy.
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        let (original, backup) = damaged(&sandbox, |bytes| bytes[..100].fill(0x55));
        confirm_import(&storage, prepare_import(&storage, &backup).unwrap()).unwrap();
        let request = read_request(&sandbox.0).unwrap().unwrap();
        fs::rename(storage.database_path(), &request.recovery).unwrap();
        fs::remove_file(&request.candidate).unwrap();
        let wal = sidecar(storage.database_path(), "-wal");
        write_private(&wal, b"unknown");
        let before = files(&sandbox);
        assert!(apply_pending(storage.database_path()).is_err());
        assert_eq!(files(&sandbox), before);
        fs::remove_file(wal).unwrap();
        apply_pending(storage.database_path()).unwrap();
        assert_eq!(fs::read(storage.database_path()).unwrap(), original);
        assert!(!request.recovery.exists() && !sandbox.0.join(REQUEST).exists());
    }

    /// The replacement was interrupted, its backup is gone, and another file has
    /// taken the place of the database while Broadcaster was not running.
    #[test]
    fn another_file_in_place_of_the_database_is_never_overwritten() {
        let contents: [(&str, bool); 4] = [
            ("PRAGMA application_id=1234", false),
            ("PRAGMA user_version=99", false),
            ("DROP TABLE iptv_view_preferences", false),
            // A working database is accepted, and the damaged one is kept.
            ("", true),
        ];
        for (change, accepted) in contents {
            for candidate_is_broken in [false, true] {
                for step in 1..=2 {
                    let sandbox = Sandbox::new();
                    let storage = sandbox.storage();
                    let (original, backup) = damaged(&sandbox, |bytes| bytes[..100].fill(0x55));
                    confirm_import(&storage, prepare_import(&storage, &backup).unwrap()).unwrap();
                    let request = read_request(&sandbox.0).unwrap().unwrap();
                    let mut calls = 0;
                    let _ = apply_pending_with_sync(storage.database_path(), |_| {
                        calls += 1;
                        if calls == step {
                            Err(StorageError::StorageFailure)
                        } else {
                            Ok(())
                        }
                    });
                    assert!(request.recovery.exists());
                    if candidate_is_broken {
                        fs::write(&request.candidate, b"broken").unwrap();
                    } else {
                        fs::remove_file(&request.candidate).unwrap();
                    }
                    let other = Storage::at(sandbox.0.join("other.sqlite3"));
                    other.initialize().unwrap();
                    seed(&other, "personal");
                    other.connect().unwrap().execute_batch(change).unwrap();
                    fs::rename(other.database_path(), storage.database_path()).unwrap();
                    if !accepted {
                        write_private(&sidecar(storage.database_path(), "-shm"), b"theirs");
                    }

                    let before = files(&sandbox);
                    let result = apply_pending(storage.database_path());
                    assert_eq!(result.is_ok(), accepted, "{change}");
                    if accepted {
                        assert_eq!(source_name(&storage), "personal");
                        assert_eq!(fs::read(&request.recovery).unwrap(), original);
                    } else {
                        assert_eq!(files(&sandbox), before, "{change}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_database_that_works_again_is_still_kept() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        let (_, backup) = damaged(&sandbox, |bytes| bytes[..100].fill(0x55));
        confirm_import(&storage, prepare_import(&storage, &backup).unwrap()).unwrap();
        let repaired = fs::read(&backup).unwrap();
        fs::write(storage.database_path(), &repaired).unwrap();
        apply_pending(storage.database_path()).unwrap();
        let kept = file_with_prefix(&sandbox.0, DAMAGED_PREFIX).unwrap();
        assert_eq!(fs::read(kept).unwrap(), repaired);
        assert_eq!(source_name(&storage), "from backup");
    }

    #[test]
    fn a_locked_database_is_not_treated_as_damaged() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        assert_eq!(storage::is_unusable(storage.database_path()), Ok(false));
        let writer = storage.connect().unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert_eq!(
            storage::is_unusable(storage.database_path()),
            Err(StorageError::StorageFailure)
        );
    }

    /// The files as they are on disk in the middle of a transaction.
    fn interrupted_write(sandbox: &Sandbox, preparation: &str) -> Storage {
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "before");
        let writer = storage.connect().unwrap();
        writer.execute_batch(preparation).unwrap();
        writer
            .execute_batch(
                "PRAGMA cache_size=1; PRAGMA cache_spill=ON; BEGIN IMMEDIATE;
                 UPDATE iptv_sources SET name='unfinished';
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
                 INSERT INTO epg_channels(source_id,channel_id,display_name)
                 SELECT 'guide-1','channel-'||i,'Name' FROM n;",
            )
            .unwrap();
        let crashed = Storage::at(sandbox.0.join("crashed.sqlite3"));
        for suffix in ["", "-journal"] {
            fs::copy(
                sidecar(storage.database_path(), suffix),
                sidecar(crashed.database_path(), suffix),
            )
            .unwrap();
        }
        drop(writer);
        crashed
    }

    #[test]
    fn an_interrupted_write_is_rolled_back_at_the_next_start() {
        let sandbox = Sandbox::new();
        let crashed = interrupted_write(&sandbox, "");
        crashed.initialize().unwrap();
        assert_eq!(source_name(&crashed), "before");
        let rows: i64 = crashed
            .connect()
            .unwrap()
            .query_row("SELECT count(*) FROM epg_channels", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 0);
        assert!(!sidecar(crashed.database_path(), "-journal").exists());
        let left: Vec<_> = files(&sandbox)
            .into_keys()
            .filter(|path| path.to_string_lossy().contains(".epg-"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn an_interrupted_write_of_another_database_is_left_untouched() {
        for preparation in [
            "PRAGMA application_id=1234",
            "PRAGMA user_version=99",
            "DROP TABLE iptv_view_preferences",
        ] {
            let sandbox = Sandbox::new();
            let crashed = interrupted_write(&sandbox, preparation);
            let before = files(&sandbox);
            assert!(crashed.initialize().is_err());
            assert_eq!(storage::is_unusable(crashed.database_path()), Ok(true));
            assert_eq!(files(&sandbox), before, "{preparation}");
        }
    }

    #[test]
    fn an_unsafe_journal_or_an_active_writer_changes_nothing() {
        let sandbox = Sandbox::new();
        let crashed = interrupted_write(&sandbox, "");
        let journal = sidecar(crashed.database_path(), "-journal");
        #[cfg(unix)]
        {
            let moved = sandbox.0.join("moved");
            fs::rename(&journal, &moved).unwrap();
            std::os::unix::fs::symlink(&moved, &journal).unwrap();
            let before = files(&sandbox);
            assert!(crashed.initialize().is_err());
            assert!(storage::is_unusable(crashed.database_path()).is_err());
            assert_eq!(files(&sandbox), before);
            fs::remove_file(&journal).unwrap();
            fs::rename(&moved, &journal).unwrap();
        }

        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "before");
        let writer = storage.connect().unwrap();
        writer
            .execute_batch("BEGIN IMMEDIATE; UPDATE iptv_sources SET name='current';")
            .unwrap();
        assert!(sidecar(storage.database_path(), "-journal").exists());
        storage.initialize().unwrap();
        writer.execute_batch("COMMIT").unwrap();
        assert_eq!(source_name(&storage), "current");
    }

    #[test]
    fn interrupted_after_publish_rolls_back_to_last_good_database() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "before");
        let export_path = sandbox.0.join("backup.sqlite3");
        export(&storage, &export_path).unwrap();
        storage
            .connect()
            .unwrap()
            .execute("UPDATE iptv_sources SET name='last-good'", [])
            .unwrap();
        let prepared = prepare_import(&storage, &export_path).unwrap();
        let candidate = prepared.candidate.path.clone();
        confirm_import(&storage, prepared).unwrap();
        let marker = fs::read_to_string(sandbox.0.join(REQUEST)).unwrap();
        let recovery_name = marker.lines().nth(2).unwrap();
        let recovery = marker_name(&sandbox.0, recovery_name, RECOVERY_PREFIX).unwrap();
        checkpoint_old(storage.database_path()).unwrap();
        let old = storage.connect().unwrap();
        online_backup(&old, &recovery).unwrap();
        drop(old);
        // Simulate a crash immediately after atomic replacement, before the
        // journal marker can be durably retired. No services hold DB handles.
        replace_with(&candidate, storage.database_path()).unwrap();
        apply_pending(storage.database_path()).unwrap();
        let name: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |row| row.get(0))
            .unwrap();
        assert_eq!(name, "last-good");
        assert!(!sandbox.0.join(REQUEST).exists() && !candidate.exists());
        assert!(recovery.exists());
    }

    /// A confirmed restore over a working database, stopped at one of its steps.
    fn interrupted_restore(sandbox: &Sandbox, step: usize) -> (Storage, Request) {
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "imported");
        let backup = sandbox.0.join("backup.sqlite3");
        export(&storage, &backup).unwrap();
        storage
            .connect()
            .unwrap()
            .execute("UPDATE iptv_sources SET name='old'", [])
            .unwrap();
        confirm_import(&storage, prepare_import(&storage, &backup).unwrap()).unwrap();
        let request = read_request(&sandbox.0).unwrap().unwrap();
        let mut calls = 0;
        let _ = apply_pending_with_sync(storage.database_path(), |_| {
            calls += 1;
            if calls == step {
                Err(StorageError::StorageFailure)
            } else {
                Ok(())
            }
        });
        assert_eq!(calls, step);
        (storage, request)
    }

    /// Restoring over a working database was interrupted, and another file has
    /// taken its place while Broadcaster was not running.
    #[test]
    fn another_file_in_place_of_a_working_database_is_never_overwritten() {
        let contents: [(&str, bool); 4] = [
            ("PRAGMA application_id=1234", false),
            ("PRAGMA user_version=99", false),
            ("DROP TABLE iptv_view_preferences", false),
            ("", true),
        ];
        #[derive(Clone, Copy, PartialEq)]
        enum Backup {
            Intact,
            Broken,
            Missing,
        }
        for (change, usable) in contents {
            for backup in [Backup::Intact, Backup::Broken, Backup::Missing] {
                // Before and after the recovery copy, after the replacement, and
                // after the check of the restored database.
                for step in 1..=5 {
                    let sandbox = Sandbox::new();
                    let (storage, request) = interrupted_restore(&sandbox, step);
                    if step < 5 {
                        match backup {
                            Backup::Intact => {}
                            Backup::Broken => {
                                // A new file, as the old one may be the database.
                                fs::remove_file(&request.candidate).unwrap();
                                write_private(&request.candidate, b"broken");
                            }
                            Backup::Missing => fs::remove_file(&request.candidate).unwrap(),
                        }
                    }
                    let recovery = fs::read(&request.recovery).ok();
                    assert_eq!(recovery.is_some(), step > 1);
                    let other = Storage::at(sandbox.0.join("other.sqlite3"));
                    other.initialize().unwrap();
                    seed(&other, "personal");
                    other.connect().unwrap().execute_batch(change).unwrap();
                    fs::rename(other.database_path(), storage.database_path()).unwrap();
                    if !usable {
                        write_private(&sidecar(storage.database_path(), "-shm"), b"theirs");
                    }

                    let case = format!("{change} {} {step}", backup as u8);
                    let before = files(&sandbox);
                    let result = apply_pending(storage.database_path());
                    // The next start gives the same answer.
                    if result.is_err() {
                        assert_eq!(files(&sandbox), before, "{case}");
                        assert!(apply_pending(storage.database_path()).is_err());
                        assert_eq!(files(&sandbox), before, "{case}");
                    }
                    let intact = backup == Backup::Intact && step < 5;
                    if !usable || (intact && step > 1) {
                        assert!(result.is_err(), "{case}");
                    } else if intact {
                        // Nothing was replaced yet, so this is an ordinary
                        // restore that first keeps a copy of this database.
                        result.unwrap();
                        assert_eq!(source_name(&storage), "imported");
                        assert_eq!(source_name(&Storage::at(&request.recovery)), "personal");
                    } else {
                        result.unwrap();
                        assert_eq!(source_name(&storage), "personal", "{case}");
                        assert_eq!(fs::read(&request.recovery).ok(), recovery);
                    }
                }
            }
        }
    }

    /// Not even the journal mode of another application's database changes.
    #[test]
    fn a_database_of_another_application_is_checked_without_writing_to_it() {
        let sandbox = Sandbox::new();
        let (storage, _) = interrupted_restore(&sandbox, 1);
        fs::remove_file(storage.database_path()).unwrap();
        write_private(storage.database_path(), b"");
        Connection::open(storage.database_path())
            .unwrap()
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA application_id=1234;
                 CREATE TABLE theirs (value); INSERT INTO theirs VALUES ('personal');",
            )
            .unwrap();
        let before = fs::read(storage.database_path()).unwrap();
        assert!(apply_pending(storage.database_path()).is_err());
        assert_eq!(fs::read(storage.database_path()).unwrap(), before);
        for suffix in ["-wal", "-journal"] {
            let left = fs::metadata(sidecar(storage.database_path(), suffix));
            assert!(left.map_or(0, |file| file.len()) == 0);
        }
        assert!(sandbox.0.join(REQUEST).exists());
    }

    #[test]
    fn a_restore_continues_when_the_working_database_was_removed() {
        for (backup, expected) in [(true, "imported"), (false, "old")] {
            for step in 2..=3 {
                let sandbox = Sandbox::new();
                let (storage, request) = interrupted_restore(&sandbox, step);
                if !backup {
                    fs::remove_file(&request.candidate).unwrap();
                }
                fs::remove_file(storage.database_path()).unwrap();
                // A journal without its database is not from Broadcaster.
                let journal = sidecar(storage.database_path(), "-journal");
                write_private(&journal, b"unknown");
                let before = files(&sandbox);
                assert!(apply_pending(storage.database_path()).is_err());
                assert_eq!(files(&sandbox), before);
                fs::remove_file(journal).unwrap();
                apply_pending(storage.database_path()).unwrap();
                assert_eq!(source_name(&storage), expected);
                assert_eq!(source_name(&Storage::at(&request.recovery)), "old");
                assert!(!request.candidate.exists() && !sandbox.0.join(REQUEST).exists());
            }
        }
    }

    #[test]
    fn an_interrupted_return_to_the_previous_database_is_completed() {
        // After the return, after removing the import, after removing the request.
        for step in 1..=3 {
            let sandbox = Sandbox::new();
            let (storage, request) = interrupted_restore(&sandbox, 4);
            let mut calls = 0;
            let interrupted = apply_pending_with_sync(storage.database_path(), |_| {
                calls += 1;
                if calls == step {
                    Err(StorageError::StorageFailure)
                } else {
                    Ok(())
                }
            });
            assert!(interrupted.is_err() && calls == step);
            assert_eq!(request.candidate.exists(), step == 1);
            for _ in 0..2 {
                apply_pending(storage.database_path()).unwrap();
                assert_eq!(source_name(&storage), "old", "{step}");
                assert_eq!(source_name(&Storage::at(&request.recovery)), "old");
                assert!(!request.candidate.exists() && !sandbox.0.join(REQUEST).exists());
            }
        }
    }

    /// Another process replaces the restored database while it is checked.
    #[test]
    fn a_file_that_appears_during_the_return_is_not_overwritten() {
        // While the recovery copy is verified.
        let sandbox = Sandbox::new();
        let (storage, request) = interrupted_restore(&sandbox, 4);
        let installed = optional_state(storage.database_path()).unwrap();
        fs::remove_file(storage.database_path()).unwrap();
        write_private(storage.database_path(), b"unknown");
        let before = files(&sandbox);
        assert_eq!(
            return_to_previous(storage.database_path(), &request.recovery, installed),
            Err(StorageError::SnapshotMismatch)
        );
        assert_eq!(files(&sandbox), before);

        // Directly after the replacement. The first start stops before it.
        let sandbox = Sandbox::new();
        let (storage, request) = interrupted_restore(&sandbox, 3);
        let mut before = None;
        let result = apply_pending_with_sync(storage.database_path(), |_| {
            if before.is_none() {
                fs::remove_file(storage.database_path()).unwrap();
                write_private(storage.database_path(), b"unknown");
                before = Some(files(&sandbox));
            }
            Ok(())
        });
        assert_eq!(result, Err(StorageError::SnapshotMismatch));
        assert_eq!(Some(files(&sandbox)), before);
        assert!(request.candidate.exists() && sandbox.0.join(REQUEST).exists());
    }

    /// The backup is gone and no recovery copy exists yet. SQLite would apply a
    /// journal next to the database as soon as it is opened for writing.
    #[test]
    fn a_journal_next_to_an_unknown_database_is_never_applied() {
        let request = |sandbox: &Sandbox, broken: bool| {
            let candidate = random_file(&sandbox.0, CANDIDATE_PREFIX);
            if broken {
                write_private(&candidate, b"broken");
            }
            let name = |path: &Path| path.file_name().unwrap().to_str().unwrap().to_owned();
            let recovery = random_file(&sandbox.0, RECOVERY_PREFIX);
            let text = format!(
                "{REPLACE_USABLE}\n{}\n{}\n",
                name(&candidate),
                name(&recovery)
            );
            write_private(&sandbox.0.join(REQUEST), text.as_bytes());
        };
        for broken in [false, true] {
            // The other application itself was interrupted.
            for preparation in ["PRAGMA application_id=1234", "PRAGMA user_version=99"] {
                let sandbox = Sandbox::new();
                let crashed = interrupted_write(&sandbox, preparation);
                request(&sandbox, broken);
                let before = files(&sandbox);
                assert!(apply_pending(crashed.database_path()).is_err());
                assert_eq!(files(&sandbox), before, "{preparation}");
            }

            // Broadcaster was interrupted, and only then the file was replaced.
            for id in [5678, APPLICATION_ID] {
                let sandbox = Sandbox::new();
                let fill = |storage: &Storage, label: &str| {
                    storage.initialize().unwrap();
                    let sql = format!(
                        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<600)
                         INSERT INTO epg_sources
                         (id,name,origin_kind,origin_locator,created_at,updated_at)
                         SELECT 's'||i,'{label}'||i,'local_file','/{label}/'||i,1,1 FROM n"
                    );
                    storage.connect().unwrap().execute_batch(&sql).unwrap();
                };
                let storage = sandbox.storage();
                fill(&storage, "original");
                let writer = storage.connect().unwrap();
                writer
                    .execute_batch(
                        "PRAGMA cache_size=1; PRAGMA cache_spill=ON; BEGIN IMMEDIATE;
                         UPDATE epg_sources SET name='u'||name, origin_locator='/other/'||id;",
                    )
                    .unwrap();
                let live = sandbox.0.join("crashed.sqlite3");
                let journal = sidecar(&live, "-journal");
                fs::copy(sidecar(storage.database_path(), "-journal"), &journal).unwrap();
                drop(writer);
                assert!(fs::metadata(journal).unwrap().len() > 10_000);
                let other = Storage::at(sandbox.0.join("other.sqlite3"));
                fill(&other, "personal");
                other
                    .connect()
                    .unwrap()
                    .execute_batch(&format!("PRAGMA application_id={id}"))
                    .unwrap();
                fs::rename(other.database_path(), &live).unwrap();
                request(&sandbox, broken);
                let before = files(&sandbox);
                assert!(apply_pending(&live).is_err());
                assert_eq!(files(&sandbox), before, "{id}");
            }

            // Broadcaster's own interrupted write is still rolled back.
            let sandbox = Sandbox::new();
            let crashed = interrupted_write(&sandbox, "");
            request(&sandbox, broken);
            apply_pending(crashed.database_path()).unwrap();
            assert_eq!(source_name(&crashed), "before");
            assert!(!sandbox.0.join(REQUEST).exists());
        }
    }

    /// Older versions moved the backup into place, so its name was gone.
    #[test]
    fn a_restore_that_an_older_version_did_not_finish_loses_nothing() {
        let sandbox = Sandbox::new();
        let (storage, request) = interrupted_restore(&sandbox, 3);
        fs::rename(&request.candidate, storage.database_path()).unwrap();
        apply_pending(storage.database_path()).unwrap();
        assert_eq!(source_name(&storage), "imported");
        assert_eq!(source_name(&Storage::at(&request.recovery)), "old");
        assert!(!sandbox.0.join(REQUEST).exists());
    }

    #[test]
    fn no_clobber_foreign_future_corrupt_and_schema_trigger_fail_closed() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        let exported = sandbox.0.join("export.sqlite3");
        export(&storage, &exported).unwrap();
        assert_eq!(
            export(&storage, &exported).unwrap_err(),
            StorageError::AlreadyExists
        );
        let bad = sandbox.0.join("invalid.sqlite3");
        fs::write(&bad, b"garbage").unwrap();
        assert!(prepare_import(&storage, &bad).is_err());
        for modification in [
            "PRAGMA application_id=1;",
            "PRAGMA user_version=999;",
            "CREATE TRIGGER injected AFTER INSERT ON iptv_sources BEGIN SELECT 1; END;",
        ] {
            let case = sandbox
                .0
                .join(format!("case-{}.sqlite3", uuid::Uuid::new_v4()));
            fs::copy(&exported, &case).unwrap();
            let conn = Connection::open(&case).unwrap();
            conn.execute_batch(modification).unwrap();
            drop(conn);
            assert!(
                prepare_import(&storage, &case).is_err(),
                "accepted untrusted schema"
            );
        }
        assert_eq!(
            storage
                .connect()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM iptv_sources", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }

    #[test]
    fn older_v3_v4_imports_migrate_only_in_private_staging() {
        let sandbox = Sandbox::new();
        let live = sandbox.storage();
        live.initialize().unwrap();
        for old_version in [3, 4] {
            let path = sandbox.0.join(format!("source-v{old_version}.sqlite3"));
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(storage::MIGRATION_001).unwrap();
            connection.execute_batch(storage::MIGRATION_002).unwrap();
            connection.execute_batch(storage::MIGRATION_003).unwrap();
            if old_version == 4 {
                connection.execute_batch(storage::MIGRATION_004).unwrap();
            }
            connection.execute_batch(
                "INSERT INTO iptv_sources(id,name,origin_kind,origin_locator,created_at,updated_at)
                 VALUES ('legacy-local','Legacy playlist','local_file','file:///run/user/1000/doc/legacy.m3u',1,1);
                 INSERT INTO iptv_channels(id,source_id,playlist_order,imported_name,stream_url,created_at,updated_at)
                 VALUES ('legacy-channel','legacy-local',0,'Legacy','https://example.invalid/legacy/master.m3u8',1,1);
                 INSERT INTO epg_sources(id,name,origin_kind,origin_locator,created_at,updated_at)
                 VALUES ('legacy-guide','Legacy guide','local_file','file:///run/user/1000/doc/legacy.xml',1,1);
                 INSERT INTO epg_sources(id,name,origin_kind,origin_locator,trust_scope,created_at,updated_at)
                 VALUES ('legacy-public-guide','Legacy public guide','remote_url','https://example.invalid/legacy.xml','public',1,1);
                 INSERT INTO epg_playlist_links(playlist_source_id,guide_source_id,updated_at)
                 VALUES ('legacy-local','legacy-guide',1);"
            ).unwrap();
            connection.close().unwrap();
            let original = fs::read(&path).unwrap();
            let prepared = prepare_import(&live, &path).unwrap();
            assert_eq!(prepared.counts.channels, 1);
            assert_eq!(prepared.counts.playlists, 1);
            assert_eq!(prepared.counts.guides, 2);
            let (upgraded, actual_version) =
                verify_snapshot(&prepared.candidate.path, false).unwrap();
            let restored_url: String = upgraded
                .query_row(
                    "SELECT stream_url FROM iptv_channels WHERE id='legacy-channel'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(restored_url, "https://example.invalid/legacy/master.m3u8");
            assert_eq!(
                upgraded
                    .query_row("SELECT COUNT(*) FROM epg_playlist_links", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            assert_eq!(actual_version, 5);
            let public_guide: (String, String) = upgraded
                .query_row(
                    "SELECT origin_locator, trust_scope FROM epg_sources WHERE id='legacy-public-guide'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                public_guide,
                ("https://example.invalid/legacy.xml".into(), "public".into())
            );
            let source_version: i64 =
                Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .unwrap()
                    .query_row("PRAGMA user_version", [], |row| row.get(0))
                    .unwrap();
            assert_eq!(
                source_version, old_version,
                "original backup must stay unchanged"
            );
            assert_eq!(
                fs::read(&path).unwrap(),
                original,
                "legacy input must not change"
            );
            drop(upgraded);
            drop(prepared);
            // Schema-valid legacy rows bypassing M3U admission must fail
            // before live replacement, too.
            let adversarial = sandbox.0.join(format!("bad-v{old_version}.sqlite3"));
            fs::copy(&path, &adversarial).unwrap();
            let changed = Connection::open(&adversarial).unwrap();
            changed
                .execute(
                    "UPDATE iptv_channels SET stream_url='http:////example.invalid/legacy'",
                    [],
                )
                .unwrap();
            drop(changed);
            let malicious_bytes = fs::read(&adversarial).unwrap();
            assert_eq!(
                prepare_import(&live, &adversarial).err(),
                Some(StorageError::IncompatibleDatabase)
            );
            assert_eq!(fs::read(&adversarial).unwrap(), malicious_bytes);
            assert!(!sandbox.0.join(REQUEST).exists());
            assert_eq!(
                live.connect()
                    .unwrap()
                    .query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                5
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_import_and_missing_candidate_does_not_replace_live_database() {
        use std::os::unix::fs::symlink;
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "safe");
        let exported = sandbox.0.join("export.sqlite3");
        export(&storage, &exported).unwrap();
        let link = sandbox.0.join("link.sqlite3");
        symlink(&exported, &link).unwrap();
        assert!(prepare_import(&storage, &link).is_err());
        let prepared = prepare_import(&storage, &exported).unwrap();
        let candidate = prepared.candidate.path.clone();
        confirm_import(&storage, prepared).unwrap();
        fs::remove_file(candidate).unwrap();
        // An abandoned pre-recovery marker must not strand a healthy live DB.
        apply_pending(storage.database_path()).unwrap();
        assert!(!sandbox.0.join(REQUEST).exists());
        let name: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "safe");
    }

    #[test]
    fn marker_sync_failure_keeps_import_and_recovers_on_next_startup() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "original");
        let exported = sandbox.0.join("backup.sqlite3");
        export(&storage, &exported).unwrap();
        storage
            .connect()
            .unwrap()
            .execute("UPDATE iptv_sources SET name='last-good'", [])
            .unwrap();
        let staged = prepare_import(&storage, &exported).unwrap();
        let candidate = staged.candidate.path.clone();
        let mut sync_calls = 0;
        // Fail immediately after the marker was hard-linked (the second
        // directory fsync), the original F1 failure point.
        assert_eq!(
            confirm_import_with_sync(&storage, staged, |parent| {
                sync_calls += 1;
                if sync_calls == 2 {
                    return Err(StorageError::StorageFailure);
                }
                sync_dir(parent)
            }),
            Err(StorageError::StorageFailure)
        );
        assert!(candidate.exists(), "marker owns candidate on sync failure");
        assert!(sandbox.0.join(REQUEST).exists());
        let before: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, "last-good");
        // A subsequent primary startup must be able to finish the staging.
        apply_pending(storage.database_path()).unwrap();
        let after: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(after, "original");
    }

    #[test]
    fn missing_candidate_without_recovery_keeps_original_and_clears_marker() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "safe");
        let exported = sandbox.0.join("backup.sqlite3");
        export(&storage, &exported).unwrap();
        let prepared = prepare_import(&storage, &exported).unwrap();
        let candidate = prepared.candidate.path.clone();
        confirm_import(&storage, prepared).unwrap();
        fs::remove_file(&candidate).unwrap();
        assert!(sandbox.0.join(REQUEST).exists());
        apply_pending(storage.database_path()).unwrap();
        assert!(!sandbox.0.join(REQUEST).exists());
        apply_pending(storage.database_path()).unwrap(); // repeat restart
        let name: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "safe");
    }

    #[test]
    fn invalid_candidate_before_recovery_keeps_previous_live_database() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "safe");
        let exported = sandbox.0.join("backup.sqlite3");
        export(&storage, &exported).unwrap();
        let prepared = prepare_import(&storage, &exported).unwrap();
        let candidate = prepared.candidate.path.clone();
        confirm_import(&storage, prepared).unwrap();
        fs::write(&candidate, b"corrupt and truncated").unwrap();
        apply_pending(storage.database_path()).unwrap();
        assert!(!sandbox.0.join(REQUEST).exists());
        let name: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "safe");
    }

    #[test]
    fn post_export_publish_sync_error_removes_only_our_link() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "safe");
        let target = sandbox.0.join("exported.sqlite3");
        let mut sync_calls = 0;
        assert_eq!(
            export_with_sync(&storage, &target, &AtomicBool::new(false), |dir| {
                sync_calls += 1;
                if sync_calls == 2 {
                    return Err(StorageError::StorageFailure);
                }
                sync_dir(dir)
            }),
            Err(StorageError::StorageFailure)
        );
        assert!(!target.exists(), "failed export left published output");
        let name: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "safe");
    }

    #[test]
    fn cancellation_prevents_export_and_import_and_preserves_original() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "untouched");
        let cancel = AtomicBool::new(true);
        let output = sandbox.0.join("cancel.sqlite3");
        assert_eq!(
            export_cancellable(&storage, &output, &cancel),
            Err(StorageError::Declined)
        );
        assert!(!output.exists());
        let input = sandbox.0.join("backup.sqlite3");
        export(&storage, &input).unwrap();
        assert!(matches!(
            prepare_import_cancellable(&storage, &input, &cancel),
            Err(StorageError::Declined)
        ));
        assert!(!sandbox.0.join(REQUEST).exists());
        let name: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "untouched");
    }

    #[test]
    fn concurrent_wal_updates_leave_a_consistent_snapshot() {
        use std::sync::atomic::AtomicUsize;
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "stable");
        storage
            .connect()
            .unwrap()
            .execute_batch("PRAGMA journal_mode=WAL;")
            .unwrap();
        let writes = std::sync::Arc::new(AtomicUsize::new(0));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let storage_worker = storage.clone();
        let counter = writes.clone();
        let stop_writer = stop.clone();
        let worker = std::thread::spawn(move || {
            let conn = storage_worker.connect().unwrap();
            while !stop_writer.load(Ordering::Relaxed) {
                conn.execute(
                    "UPDATE iptv_sources SET updated_at=updated_at+1 WHERE id='playlist-1'",
                    [],
                )
                .unwrap();
                counter.fetch_add(1, Ordering::Relaxed);
                std::thread::yield_now();
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while writes.load(Ordering::Relaxed) < 5 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(writes.load(Ordering::Relaxed) >= 5);
        let exported = sandbox.0.join("concurrent.sqlite3");
        let result = export(&storage, &exported);
        stop.store(true, Ordering::Relaxed);
        worker.join().unwrap();
        assert_eq!(result.unwrap().channels, 1);
        let (conn, _) = verify_snapshot(&exported, false).unwrap();
        assert_eq!(counts(&conn).unwrap().playlists, 1);
        let name: String = conn
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "stable");
    }

    #[test]
    fn untrusted_foreign_key_and_unknown_shadow_table_rejected() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "safe");
        let source = sandbox.0.join("clean.sqlite3");
        export(&storage, &source).unwrap();
        for modification in [
            "PRAGMA foreign_keys=OFF; INSERT INTO iptv_channels (id,source_id,playlist_order,imported_name,stream_url,created_at,updated_at) VALUES ('orphan','missing',0,'fake','https://invalid.example/none',100,100);",
            "CREATE TABLE fts_data (id INTEGER PRIMARY KEY, body TEXT);",
        ] {
            let path = random_file(&sandbox.0, "invalid-");
            fs::copy(&source, &path).unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(modification).unwrap();
            drop(conn);
            assert!(prepare_import(&storage, &path).is_err());
        }
        let name: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "safe");
    }

    #[test]
    fn structurally_valid_backup_with_disallowed_source_urls_fails_before_replace() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "untouched");
        let exported = sandbox.0.join("valid.sqlite3");
        export(&storage, &exported).unwrap();
        assert_eq!(
            prepare_import(&storage, &exported).unwrap().counts.channels,
            1
        );

        // These updates leave the SQLite schema, application marker, foreign
        // keys and integrity intact. They bypass the actual M3U/EPG intake
        // checks, just as a deliberately constructed external backup could.
        for (name, change) in [
            ("local-media", "UPDATE iptv_channels SET stream_url='file:///etc/passwd'"),
            ("indirect-media", "UPDATE iptv_channels SET stream_url='concat:https://invalid.example/live'"),
            ("edl-media", "UPDATE iptv_channels SET stream_url='edl://https://invalid.example/live'"),
            ("remote-playlist", "UPDATE iptv_sources SET origin_locator='file:///private/list.m3u'"),
            ("remote-guide", "UPDATE epg_sources SET origin_kind='remote_url', origin_locator='file:///private/guide.xml'"),
            ("local-playlist-remote-uri", "UPDATE iptv_sources SET origin_kind='local_file', origin_locator='https://example.invalid/unexpected'"),
            ("local-guide-remote-uri", "UPDATE epg_sources SET origin_kind='local_file', origin_locator='https://example.invalid/unexpected'"),
            ("normalized-media-space", "UPDATE iptv_channels SET stream_url='https://example.invalid/live master.m3u8'"),
            ("normalized-media-slashes", "UPDATE iptv_channels SET stream_url='http:////example.invalid/live'"),
            ("embedded-shell-text", "UPDATE iptv_channels SET stream_url='https://example.invalid/$(fake)'"),
            ("backslash-media", "UPDATE iptv_channels SET stream_url='https://example.invalid\\evil.example/live'"),
            ("guide-authority", "UPDATE epg_sources SET origin_kind='remote_url', origin_locator='http://%31%32%37.0.0.1/guide.xml'"),
        ] {
            let path = sandbox.0.join(format!("{name}.sqlite3"));
            fs::copy(&exported, &path).unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(change).unwrap();
            assert_eq!(
                conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0)).unwrap(),
                "ok"
            );
            storage::validate_snapshot_schema(&conn, SCHEMA_VERSION).unwrap();
            drop(conn);
            let original_bytes = fs::read(&path).unwrap();
            assert_eq!(
                prepare_import(&storage, &path).err(),
                Some(StorageError::IncompatibleDatabase),
                "accepted semantically invalid {name}"
            );
            assert_eq!(fs::read(&path).unwrap(), original_bytes);
            assert!(!sandbox.0.join(REQUEST).exists());
            let live_name: String = storage.connect().unwrap().query_row(
                "SELECT name FROM iptv_sources WHERE id='playlist-1'", [], |row| row.get(0)
            ).unwrap();
            assert_eq!(live_name, "untouched");
        }
    }

    #[test]
    fn changed_staged_restore_is_rejected_at_startup_without_live_db_replacement() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "live-original");
        let exported = sandbox.0.join("verified.sqlite3");
        export(&storage, &exported).unwrap();
        let prepared = prepare_import(&storage, &exported).unwrap();
        let candidate = prepared.candidate.path.clone();
        confirm_import(&storage, prepared).unwrap();
        assert!(sandbox.0.join(REQUEST).exists());

        // Model a staged file modified after import confirmation. The same
        // read-only input verification must reject it on the next startup.
        let conn = Connection::open(&candidate).unwrap();
        conn.execute(
            "UPDATE iptv_channels SET stream_url='file:///outside/app'",
            [],
        )
        .unwrap();
        drop(conn);
        apply_pending(storage.database_path()).unwrap();
        let name: String = storage
            .connect()
            .unwrap()
            .query_row(
                "SELECT name FROM iptv_sources WHERE id='playlist-1'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(name, "live-original");
        assert!(!sandbox.0.join(REQUEST).exists());
    }

    #[test]
    fn prepublication_marker_sync_failure_does_not_schedule_restore() {
        let sandbox = Sandbox::new();
        let storage = sandbox.storage();
        storage.initialize().unwrap();
        seed(&storage, "safe");
        let backup = sandbox.0.join("backup.sqlite3");
        export(&storage, &backup).unwrap();
        let candidate = prepare_import(&storage, &backup).unwrap();
        assert_eq!(
            confirm_import_with_sync(&storage, candidate, |_| Err(StorageError::StorageFailure)),
            Err(StorageError::StorageFailure)
        );
        assert!(!sandbox.0.join(REQUEST).exists());
        apply_pending(storage.database_path()).unwrap();
        let name: String = storage
            .connect()
            .unwrap()
            .query_row("SELECT name FROM iptv_sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "safe");
    }

    #[test]
    fn copy_import_cancels_after_first_chunk_and_rejects_partial_write() {
        use std::io::{self, Cursor};
        let content = vec![0x57u8; 180 * 1024];
        let cancelled = AtomicBool::new(false);
        let mut reader = Cursor::new(content.as_slice());
        let mut output = Vec::new();
        let result = copy_import_bytes(
            &mut reader,
            &mut output,
            content.len() as u64,
            &cancelled,
            |written| {
                assert_eq!(written, 64 * 1024);
                cancelled.store(true, Ordering::Relaxed);
                Ok(())
            },
        );
        assert_eq!(result, Err(StorageError::Declined));
        assert_eq!(output.len(), 64 * 1024, "the copy actually started");

        // Simulate a short write followed by ENOSPC within write_all. The
        // importer must not treat partial success as a valid snapshot.
        struct SpaceLimitedWriter {
            remaining: usize,
            written: usize,
        }
        impl Write for SpaceLimitedWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.remaining == 0 {
                    return Err(io::Error::from_raw_os_error(28)); // Linux ENOSPC
                }
                let count = self.remaining.min(buf.len());
                self.remaining -= count;
                self.written += count;
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut short_writer = SpaceLimitedWriter {
            remaining: 32 * 1024,
            written: 0,
        };
        let mut reader = Cursor::new(content.as_slice());
        let no_cancel = AtomicBool::new(false);
        assert_eq!(
            copy_import_bytes(
                &mut reader,
                &mut short_writer,
                content.len() as u64,
                &no_cancel,
                |_| Ok(())
            ),
            Err(StorageError::StorageFailure)
        );
        assert_eq!(short_writer.written, 32 * 1024);
    }

    #[test]
    fn restart_faults_at_each_recovery_sync_preserve_valid_old_or_new_rows() {
        // Six phases: before recovery publication, after hard-link of
        // recovery, after stage cleanup, after the replacement, after removing
        // the name of the import, and after removing the marker. Every induced failure must be detected, and
        // a subsequent startup must open either the intact original data or
        // a validated complete imported snapshot, never an incomplete DB.
        for fail_at in 1..=6usize {
            let sandbox = Sandbox::new();
            let storage = sandbox.storage();
            storage.initialize().unwrap();
            seed(&storage, "imported");
            let backup = sandbox.0.join("backup.sqlite3");
            export(&storage, &backup).unwrap();
            storage
                .connect()
                .unwrap()
                .execute("UPDATE iptv_sources SET name='old'", [])
                .unwrap();
            let prepared = prepare_import(&storage, &backup).unwrap();
            confirm_import(&storage, prepared).unwrap();
            let mut sync_calls = 0usize;
            let fail_result = apply_pending_with_sync(storage.database_path(), |dir| {
                sync_calls += 1;
                if sync_calls == fail_at {
                    return Err(StorageError::StorageFailure);
                }
                sync_dir(dir)
            });
            assert_eq!(
                fail_result,
                Err(StorageError::StorageFailure),
                "phase {fail_at}"
            );
            assert_eq!(sync_calls, fail_at, "injection hit phase {fail_at}");
            // A restart after any phase must safely reconcile the journal.
            apply_pending(storage.database_path()).unwrap();
            apply_pending(storage.database_path()).unwrap();
            let name: String = storage
                .connect()
                .unwrap()
                .query_row(
                    "SELECT name FROM iptv_sources WHERE id='playlist-1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            let expected = if fail_at == 4 { "old" } else { "imported" };
            assert_eq!(name, expected, "phase {fail_at}");
            assert!(
                !sandbox.0.join(REQUEST).exists(),
                "stale journal phase {fail_at}"
            );
        }
    }

    include!("legacy_sqlite_v031_tests.rs");
}
