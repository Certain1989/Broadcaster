// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Transactional row-streamed XMLTV import on the existing SQLite-v2 schema.
//! Runs only on a blocking worker. A failed parse or cancelled import rolls
//! back all changes, retaining the prior complete guide for offline readers.
use super::{
    headroom::ImportHeadroom,
    limits,
    model::{EpgError, LimitKind},
    xmltv::{decode_xmltv_rows_omitting_c1, StreamedRows, StreamingLimits},
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::{
    cell::Cell,
    io::BufRead,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};

// Cap only the main database plus WAL. Staging and SQLite TEMP may use
// separate filesystems; this does not impose a total disk-footprint bound.

#[cfg(test)]
std::thread_local! {
    // Test-only observation made immediately after SQLite accepts a row.
    static TEST_STAGED_INSERTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_STAGED_MARKERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_STAGED_OMISSIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
#[derive(Debug)]
pub(super) struct O01Observation {
    pub sqlite_version: String,
    pub compile_temp_store: Option<String>,
    pub temp_store: i64,
    pub temp_pages: i64,
    pub temp_page_size: i64,
    pub parsed: usize,
    pub retained: usize,
    pub marked: usize,
    pub elapsed_ms: u128,
    pub db_bytes: u64,
    pub wal_bytes: u64,
    pub rss_kib: Option<u64>,
    pub hwm_kib: Option<u64>,
    pub temp_fd_bytes: Option<u64>,
}

#[cfg(test)]
std::thread_local! {
    // Opt-in only. No SQLite PRAGMAs, /proc reads, or per-row probes in normal tests.
    static TEST_O01_ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TEST_O01_OBSERVATION: std::cell::RefCell<Option<O01Observation>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn enable_o01_measurement() {
    TEST_O01_ENABLED.with(|enabled| enabled.set(true));
    TEST_O01_OBSERVATION.with(|slot| *slot.borrow_mut() = None);
}

#[cfg(test)]
pub(super) fn take_o01_observation() -> Option<O01Observation> {
    TEST_O01_ENABLED.with(|enabled| enabled.set(false));
    TEST_O01_OBSERVATION.with(|slot| slot.borrow_mut().take())
}

#[cfg(test)]
fn observe_o01(
    tx: &rusqlite::Transaction<'_>,
    database: &str,
    parsed: usize,
    retained: usize,
    marked: usize,
    started: Instant,
) -> O01Observation {
    let scalar = |sql| tx.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let status_kib = |key: &str| {
        status.lines().find_map(|line| {
            line.strip_prefix(key)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    // SQLite's deleted-open FILE-mode TEMP descriptor: st_size is a sampled
    // logical file length, not allocated disk blocks or an observed peak.
    #[cfg(target_os = "linux")]
    let temp_fd_bytes = std::fs::read_dir("/proc/self/fd").ok().map(|entries| {
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let link = std::fs::read_link(entry.path()).ok()?;
                let name = link.to_string_lossy();
                (name.contains("etilqs_") || name.contains("sqlite-temp"))
                    .then(|| std::fs::metadata(entry.path()).ok().map(|m| m.len()))
                    .flatten()
            })
            .sum()
    });
    #[cfg(not(target_os = "linux"))]
    let temp_fd_bytes = None;
    let disk_bytes = |suffix: &str| -> u64 {
        if database.is_empty() {
            0
        } else {
            std::fs::metadata(format!("{database}{suffix}"))
                .map(|m| m.len())
                .unwrap_or(0)
        }
    };
    O01Observation {
        sqlite_version: tx
            .query_row("SELECT sqlite_version()", [], |r| r.get(0))
            .unwrap(),
        compile_temp_store: tx
            .query_row(
                "SELECT compile_options FROM pragma_compile_options
                 WHERE compile_options LIKE 'TEMP_STORE=%' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap(),
        temp_store: scalar("PRAGMA temp_store"),
        temp_pages: scalar("PRAGMA temp.page_count"),
        temp_page_size: scalar("PRAGMA temp.page_size"),
        parsed,
        retained,
        marked,
        elapsed_ms: started.elapsed().as_millis(),
        db_bytes: disk_bytes(""),
        wal_bytes: disk_bytes("-wal"),
        rss_kib: status_kib("VmRSS:"),
        hwm_kib: status_kib("VmHWM:"),
        temp_fd_bytes,
    }
}

pub(super) fn storage_error(error: rusqlite::Error) -> EpgError {
    match error {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::DiskFull =>
        {
            EpgError::DiskFull
        }
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(
                failure.code,
                rusqlite::ErrorCode::PermissionDenied | rusqlite::ErrorCode::ReadOnly
            ) =>
        {
            EpgError::StoragePermission
        }
        _ => EpgError::Storage,
    }
}

pub(crate) struct ImportChecks<'a> {
    pub cancelled: &'a AtomicBool,
    pub headroom: Option<&'a ImportHeadroom>,
}

/// Import a fully source-authorized stream. The source adapter must separately
/// enforce the network/portal consent, transfer and staging-file quotas.
pub fn import_xmltv<R: BufRead>(
    conn: &mut Connection,
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    expected_revision: i64,
    gzip: bool,
    cancelled: &AtomicBool,
) -> Result<StreamedRows, EpgError> {
    import_xmltv_inner(
        conn,
        input,
        source_id,
        retrieved_utc,
        expected_revision,
        gzip,
        ImportChecks {
            cancelled,
            headroom: None,
        },
    )
}

/// Import with best-effort filesystem observations. All SQLite changes still
/// take place in one atomic transaction with the existing hard quotas.
pub(crate) fn import_xmltv_guarded<R: BufRead>(
    conn: &mut Connection,
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    expected_revision: i64,
    gzip: bool,
    checks: ImportChecks<'_>,
) -> Result<StreamedRows, EpgError> {
    import_xmltv_inner(
        conn,
        input,
        source_id,
        retrieved_utc,
        expected_revision,
        gzip,
        checks,
    )
}

// Page-count quota applies to the entire TEMP schema on this connection,
// including the existing rowid marker and the validation-only omission ledger.
// SQLite may roll back implicitly on SQLITE_FULL. Restore/read back the previous
// cap BEFORE COMMIT on success; errors require explicit outer cleanup.

fn temp_pragma(conn: &Connection, sql: &str) -> Result<i64, EpgError> {
    conn.query_row(sql, [], |row| row.get(0))
        .map_err(storage_error)
}

fn restore_temp_page_limit(conn: &Connection, previous: i64) -> Result<(), EpgError> {
    let written = temp_pragma(conn, &format!("PRAGMA temp.max_page_count={previous}"))?;
    let read = temp_pragma(conn, "PRAGMA temp.max_page_count")?;
    if written != previous || read != previous {
        return Err(EpgError::Storage);
    }
    Ok(())
}

#[cfg(test)]
std::thread_local! {
    // One-shot faults are confined to their current test thread.
    static TEST_PRECOMMIT_RESTORE_FAILURE: Cell<bool> = const { Cell::new(false) };
    // Simulates an unrecoverable outer restoration so the caller must
    // discard the connection rather than claiming it is clean.
    static TEST_OUTER_RESTORE_FAILURE: Cell<bool> = const { Cell::new(false) };
}

fn restore_after_error(conn: &Connection, previous: i64) -> Result<(), EpgError> {
    #[cfg(test)]
    if TEST_OUTER_RESTORE_FAILURE.with(|fault| fault.replace(false)) {
        return Err(EpgError::Storage);
    }
    restore_temp_page_limit(conn, previous)
}

fn restore_before_commit(tx: &rusqlite::Transaction<'_>, previous: i64) -> Result<(), EpgError> {
    #[cfg(test)]
    if TEST_PRECOMMIT_RESTORE_FAILURE.with(|fault| fault.replace(false)) {
        return Err(EpgError::Storage);
    }
    restore_temp_page_limit(tx, previous)
}

fn import_xmltv_inner<R: BufRead>(
    conn: &mut Connection,
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    expected_revision: i64,
    gzip: bool,
    checks: ImportChecks<'_>,
) -> Result<StreamedRows, EpgError> {
    let previous = temp_pragma(conn, "PRAGMA temp.max_page_count")?;
    let page_size = temp_pragma(conn, "PRAGMA temp.page_size")?;
    let allocated = temp_pragma(conn, "PRAGMA temp.page_count")?;
    if previous <= 0 || page_size <= 0 || allocated < 0 {
        return Err(EpgError::Storage);
    }
    let ceiling = limits::SQLITE_TEMP_PAGE_BYTES / page_size;
    if ceiling <= 0 {
        return Err(EpgError::Storage);
    }
    if allocated > ceiling {
        return Err(EpgError::DiskFull);
    }
    // Never raise a pre-existing, stricter per-connection TEMP cap.
    let target = previous.min(ceiling);
    let applied = temp_pragma(conn, &format!("PRAGMA temp.max_page_count={target}"));
    if !matches!(applied, Ok(value) if value == target)
        || temp_pragma(conn, "PRAGMA temp.max_page_count") != Ok(target)
    {
        restore_after_error(conn, previous)?;
        return Err(EpgError::Storage);
    }

    let result = import_xmltv_scoped(
        conn,
        input,
        source_id,
        retrieved_utc,
        expected_revision,
        gzip,
        checks,
        previous,
    );
    // An unsuccessful statement (including SQLITE_FULL) can implicitly undo
    // the transaction. The scoped transaction has been dropped on every error,
    // so recover the connection's limit explicitly before returning failure.
    // A failed readback is a storage error, never a claim of clean reuse.
    // The successful path already restored the limit before COMMIT: do not
    // turn durable success into a failed refresh via another fallible PRAGMA.
    if result.is_err() {
        restore_after_error(conn, previous)?;
    }
    result
}

/// The size on disk that the import limit applies to. An in-memory database has
/// no path and no size.
pub(super) fn database_and_wal_bytes(database: &str) -> u64 {
    if database.is_empty() {
        return 0;
    }
    let bytes = |path: &str| std::fs::metadata(path).map_or(0, |file| file.len());
    bytes(database).saturating_add(bytes(&format!("{database}-wal")))
}

#[expect(
    clippy::too_many_arguments,
    reason = "transactional importer carries a separately verified prior TEMP limit"
)]
fn import_xmltv_scoped<R: BufRead>(
    conn: &mut Connection,
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    expected_revision: i64,
    gzip: bool,
    checks: ImportChecks<'_>,
    previous_temp_pages: i64,
) -> Result<StreamedRows, EpgError> {
    let cancelled = checks.cancelled;
    let headroom = checks.headroom;
    let started = Instant::now();
    if cancelled.load(Ordering::Acquire) {
        return Err(EpgError::Cancelled);
    }
    let database: String = conn
        .query_row("PRAGMA database_list", [], |r| r.get(2))
        .map_err(storage_error)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage_error)?;
    let meta: Option<(i64, Option<i64>, i64)> = tx
        .query_row(
            "SELECT enabled,last_success_at,updated_at FROM epg_sources WHERE id=?1",
            [source_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(storage_error)?;
    let (enabled, last_success, revision) = meta.ok_or(EpgError::Unavailable)?;
    if enabled != 1 {
        return Err(EpgError::Unavailable);
    }
    if revision != expected_revision || last_success.is_some_and(|last| retrieved_utc < last) {
        return Err(EpgError::InvalidInput);
    }

    // XMLTV programmes may appear before their channel declarations. In this
    // transaction only, defer FKs until all channels have been verified.
    tx.execute_batch("PRAGMA defer_foreign_keys=ON;")
        .map_err(storage_error)?;
    tx.execute("DELETE FROM epg_channels WHERE source_id=?1", [source_id])
        .map_err(storage_error)?;

    // The migrated epg_programmes table MUST remain an ordinary rowid table.
    // Its complete BINARY composite primary key stays in main SQLite, while
    // TEMP stores only rowids of freshly inserted rows with shortened metadata.
    // RETURNING rowid makes successful insertion unambiguous even after IGNORE.
    // TEMP is created in this transaction, dropped before commit or rolled back.
    tx.execute_batch(
        "CREATE TEMP TABLE epg_import_truncated_rowids (
            programme_rowid INTEGER PRIMARY KEY,
            title INTEGER NOT NULL,
            subtitle INTEGER NOT NULL,
            description INTEGER NOT NULL
         );
         CREATE TEMP TABLE epg_import_omissions (
            source_id TEXT COLLATE BINARY NOT NULL,
            channel_id TEXT COLLATE BINARY NOT NULL,
            start_utc INTEGER NOT NULL,
            stop_utc INTEGER NOT NULL,
            title TEXT COLLATE BINARY NOT NULL,
            shortened INTEGER NOT NULL CHECK(shortened IN (0,1)),
            PRIMARY KEY(source_id,channel_id,start_utc,stop_utc,title)
         ) WITHOUT ROWID;",
    )
    .map_err(storage_error)?;
    #[cfg(test)]
    let mut marked = 0_usize;
    let parsed = Cell::new(0_usize);
    let mut retained = 0_usize;
    let mut retained_title_shortened = 0_usize;
    let mut retained_subtitle_shortened = 0_usize;
    let mut retained_description_shortened = 0_usize;
    let mut conflicting_duplicate_rows = 0_usize;
    let check_budget = || -> Result<(), EpgError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(EpgError::Cancelled);
        }
        if started.elapsed() >= limits::IMPORT_DEADLINE {
            return Err(EpgError::Capacity(LimitKind::Duration));
        }
        if database_and_wal_bytes(&database) > limits::DATABASE_AND_WAL_BYTES {
            return Err(EpgError::Capacity(LimitKind::Database));
        }
        Ok(())
    };
    let note_candidate = || -> Result<(), EpgError> {
        let n = parsed.get().saturating_add(1);
        parsed.set(n);
        if n.is_multiple_of(1024) {
            check_budget()?;
        }
        if n.is_multiple_of(4096) && headroom.is_some_and(|guard| !guard.active()) {
            return Err(EpgError::DiskFull);
        }
        Ok(())
    };
    let mut rows = decode_xmltv_rows_omitting_c1(
        input,
        source_id,
        retrieved_utc,
        gzip,
        StreamingLimits::candidate(),
        cancelled,
        |c| {
            check_budget()?;
            tx.execute(
                "INSERT INTO epg_channels(source_id,channel_id,display_name) VALUES (?1,?2,?3)",
                params![c.source_id, c.channel_id, c.display_name],
            )
            .map_err(storage_error)?;
            Ok(())
        },
        |p, shortened| {
            note_candidate()?;
            // An earlier omitted candidate may still have a key that would
            // fatally collide with this now-retained programme.
            let omitted_shortened: Option<i64> = tx
                .query_row(
                    "SELECT shortened FROM temp.epg_import_omissions
                     WHERE source_id=?1 AND channel_id=?2 AND start_utc=?3
                       AND stop_utc=?4 AND title=?5",
                    params![p.source_id, p.channel_id, p.start_utc, p.stop_utc, p.title],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if omitted_shortened.is_some_and(|prior| shortened.any() || prior != 0) {
                return Err(EpgError::InvalidSchedule);
            }
            let inserted_rowid: Option<i64> = tx
                .query_row(
                    "INSERT OR IGNORE INTO epg_programmes
                     (source_id,channel_id,start_utc,stop_utc,title,subtitle,description)
                     VALUES (?1,?2,?3,?4,?5,?6,?7)
                     RETURNING rowid",
                    params![
                        p.source_id,
                        p.channel_id,
                        p.start_utc,
                        p.stop_utc,
                        p.title,
                        p.subtitle,
                        p.description
                    ],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if let Some(programme_rowid) = inserted_rowid {
                retained += 1;
                #[cfg(test)]
                TEST_STAGED_INSERTS.with(|count| count.set(count.get() + 1));
                retained_title_shortened += usize::from(shortened.title);
                retained_subtitle_shortened += usize::from(shortened.subtitle);
                retained_description_shortened += usize::from(shortened.description);
                if shortened.any() {
                    tx.execute(
                        "INSERT INTO temp.epg_import_truncated_rowids
                         (programme_rowid,title,subtitle,description)
                         VALUES (?1,?2,?3,?4)",
                        params![
                            programme_rowid,
                            shortened.title,
                            shortened.subtitle,
                            shortened.description
                        ],
                    )
                    .map_err(storage_error)?;
                    #[cfg(test)]
                    {
                        marked += 1;
                    }
                    #[cfg(test)]
                    TEST_STAGED_MARKERS.with(|count| count.set(count.get() + 1));
                }
            } else {
                // Only a genuinely ignored insertion follows this path; never
                // use last_insert_rowid(), which could belong to another row.
                // Resolve the full composite PK with SQLite's BINARY identity,
                // including source_id, before checking the TEMP marker.
                if shortened.any() {
                    return Err(EpgError::InvalidSchedule);
                }
                let prior: (i64, Option<String>, Option<String>) = tx
                    .query_row(
                        "SELECT rowid,subtitle,description FROM epg_programmes
                         WHERE source_id=?1 AND channel_id=?2 AND start_utc=?3
                           AND stop_utc=?4 AND title=?5",
                        params![p.source_id, p.channel_id, p.start_utc, p.stop_utc, p.title],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(storage_error)?;
                let prior_shortened: i64 = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM temp.epg_import_truncated_rowids
                         WHERE programme_rowid=?1)",
                        [prior.0],
                        |r| r.get(0),
                    )
                    .map_err(storage_error)?;
                // Shortened metadata can hide a distinct complete title or
                // differences beyond the retained prefix: reject it as before.
                if prior_shortened != 0 {
                    return Err(EpgError::InvalidSchedule);
                }
                let subtitle_conflict = prior.1 != p.subtitle;
                let description_conflict = prior.2 != p.description;
                if subtitle_conflict || description_conflict {
                    // NULL is absorbing; a later duplicate cannot restore a
                    // field omitted because earlier metadata disagreed.
                    tx.execute(
                        "UPDATE epg_programmes
                         SET subtitle=CASE WHEN ?1 THEN NULL ELSE subtitle END,
                             description=CASE WHEN ?2 THEN NULL ELSE description END
                         WHERE rowid=?3",
                        params![subtitle_conflict, description_conflict, prior.0],
                    )
                    .map_err(storage_error)?;
                    conflicting_duplicate_rows = conflicting_duplicate_rows.saturating_add(1);
                }
            }
            Ok(())
        },
        |omitted, shortened| {
            note_candidate()?;
            let prior_omitted: Option<i64> = tx
                .query_row(
                    "SELECT shortened FROM temp.epg_import_omissions
                     WHERE source_id=?1 AND channel_id=?2 AND start_utc=?3
                       AND stop_utc=?4 AND title=?5",
                    params![
                        omitted.source_id,
                        omitted.channel_id,
                        omitted.start_utc,
                        omitted.stop_utc,
                        omitted.title
                    ],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if prior_omitted.is_some_and(|prior| shortened.any() || prior != 0) {
                return Err(EpgError::InvalidSchedule);
            }
            // Retained rows can also have arrived before the omitted candidate.
            // Never allow either side's shortened key/optional provenance to
            // make an otherwise fatal duplicate appear harmless.
            let retained_rowid: Option<i64> = tx
                .query_row(
                    "SELECT rowid FROM epg_programmes
                     WHERE source_id=?1 AND channel_id=?2 AND start_utc=?3
                       AND stop_utc=?4 AND title=?5",
                    params![
                        omitted.source_id,
                        omitted.channel_id,
                        omitted.start_utc,
                        omitted.stop_utc,
                        omitted.title
                    ],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            if let Some(rowid) = retained_rowid {
                if shortened.any() {
                    return Err(EpgError::InvalidSchedule);
                }
                let prior_shortened: i64 = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM temp.epg_import_truncated_rowids
                         WHERE programme_rowid=?1)",
                        [rowid],
                        |r| r.get(0),
                    )
                    .map_err(storage_error)?;
                if prior_shortened != 0 {
                    return Err(EpgError::InvalidSchedule);
                }
            }
            // Only one indexed identity per distinct key; harmless fully
            // unshortened repeated omissions still count as separate elements.
            if prior_omitted.is_none() {
                tx.execute(
                    "INSERT INTO temp.epg_import_omissions
                     (source_id,channel_id,start_utc,stop_utc,title,shortened)
                     VALUES (?1,?2,?3,?4,?5,?6)",
                    params![
                        omitted.source_id,
                        omitted.channel_id,
                        omitted.start_utc,
                        omitted.stop_utc,
                        omitted.title,
                        i64::from(shortened.any())
                    ],
                )
                .map_err(storage_error)?;
                #[cfg(test)]
                TEST_STAGED_OMISSIONS.with(|count| count.set(count.get() + 1));
            }
            Ok(())
        },
    )?;
    // The parser saw candidates, but only committed, unique programme rows
    // contribute to the displayed retained-row counts.
    rows.programmes = retained;
    rows.truncated_titles = retained_title_shortened;
    rows.truncated_subtitles = retained_subtitle_shortened;
    rows.truncated_descriptions = retained_description_shortened;
    rows.conflicting_duplicate_rows = conflicting_duplicate_rows;
    check_budget()?;

    // Guides often list programmes of channels that they do not declare. Such a
    // programme can never be shown, so it is skipped instead of refusing the
    // rest of the guide. A guide without any usable programme stays refused.
    const UNKNOWN_CHANNEL: &str = "source_id=?1 AND NOT EXISTS (
            SELECT 1 FROM epg_channels c
            WHERE c.source_id=epg_programmes.source_id
              AND c.channel_id=epg_programmes.channel_id)";
    let (titles, subtitles, descriptions): (u32, u32, u32) = tx
        .query_row(
            &format!(
                "SELECT COALESCE(SUM(title),0),COALESCE(SUM(subtitle),0),
                        COALESCE(SUM(description),0)
                 FROM temp.epg_import_truncated_rowids WHERE programme_rowid IN
                 (SELECT rowid FROM epg_programmes WHERE {UNKNOWN_CHANNEL})"
            ),
            [source_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(storage_error)?;
    let skipped = tx
        .execute(
            &format!("DELETE FROM epg_programmes WHERE {UNKNOWN_CHANNEL}"),
            [source_id],
        )
        .map_err(storage_error)?;
    let retained = retained - skipped;
    rows.skipped_unknown_channel = skipped;
    rows.programmes = retained;
    rows.truncated_titles -= titles as usize;
    rows.truncated_subtitles -= subtitles as usize;
    rows.truncated_descriptions -= descriptions as usize;
    if retained == 0 {
        let omitted_unknown: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM temp.epg_import_omissions o
                    LEFT JOIN epg_channels c
                        ON c.source_id=o.source_id AND c.channel_id=o.channel_id
                    WHERE c.channel_id IS NULL LIMIT 1
                )",
                [],
                |r| r.get(0),
            )
            .map_err(storage_error)?;
        if skipped != 0 || omitted_unknown {
            return Err(EpgError::MissingChannel);
        }
    }
    // Retained future rows alone may satisfy minimum schedule admission.
    // Check only after omitted identities and channels have been validated.
    let future_retained: i64 = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM epg_programmes
             WHERE source_id=?1 AND stop_utc>?2 LIMIT 1)",
            params![source_id, retrieved_utc],
            |r| r.get(0),
        )
        .map_err(storage_error)?;
    if retained == 0 || future_retained == 0 {
        return Err(EpgError::InvalidSchedule);
    }
    tx.execute(
        "UPDATE epg_sources SET last_success_at=?1,last_attempt_at=?1,
         last_error_code=NULL,updated_at=MAX(updated_at+1,?1) WHERE id=?2",
        params![retrieved_utc, source_id],
    )
    .map_err(storage_error)?;
    check_budget()?;
    #[cfg(test)]
    if TEST_O01_ENABLED.with(|enabled| enabled.get()) {
        let observation = observe_o01(&tx, &database, parsed.get(), retained, marked, started);
        TEST_O01_OBSERVATION.with(|slot| *slot.borrow_mut() = Some(observation));
    }
    tx.execute_batch(
        "DROP TABLE temp.epg_import_omissions;
         DROP TABLE temp.epg_import_truncated_rowids;",
    )
    .map_err(storage_error)?;
    // Final check after all SQL writes and TEMP cleanup, before COMMIT.
    // SQLite's typed FULL/IOERR results remain the final defence.
    if headroom.is_some_and(|guard| !guard.active()) {
        return Err(EpgError::DiskFull);
    }
    // No TEMP ledger writes remain. A failed restoration still rolls back
    // guide and source-success metadata. Verify while COMMIT is abortable.
    restore_before_commit(&tx, previous_temp_pages)?;
    tx.commit().map_err(storage_error)?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::streams::storage::{MIGRATION_001, MIGRATION_002};
    use std::{
        cell::Cell,
        io::{self, BufReader, Cursor, Read},
        rc::Rc,
    };

    fn db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(MIGRATION_001).unwrap();
        conn.execute_batch(MIGRATION_002).unwrap();
        conn.execute(
            "INSERT INTO epg_sources
            (id,name,origin_kind,origin_locator,created_at,updated_at)
            VALUES ('source','Fabricated','local_file','/synthetic',1,1)",
            [],
        )
        .unwrap();
        conn
    }
    #[test]
    fn sqlite_temp_capacity_actual_bundled_sqlite_temp_page_limit_probe() {
        // Run against Cargo.lock's bundled SQLite, not host sqlite3.
        let mut conn = db();
        let other = db();
        let scalar = |connection: &Connection, sql: &str| -> i64 {
            connection.query_row(sql, [], |row| row.get(0)).unwrap()
        };
        let initial = scalar(&conn, "PRAGMA temp.max_page_count");
        let other_initial = scalar(&other, "PRAGMA temp.max_page_count");
        let page_size = scalar(&conn, "PRAGMA temp.page_size");
        assert!(page_size > 0);
        let pages = (128_i64 * 1024 * 1024) / page_size;
        assert!(pages > 4);
        assert!(pages * page_size <= 128_i64 * 1024 * 1024);
        assert!((pages + 1) * page_size > 128_i64 * 1024 * 1024);

        {
            let tx = conn.transaction().unwrap();
            let set = scalar(&tx, "PRAGMA temp.max_page_count = 4");
            assert_eq!(set, 4, "bundled SQLite must support the TEMP page limit");
            assert_eq!(scalar(&tx, "PRAGMA temp.max_page_count"), 4);
            tx.execute_batch("CREATE TEMP TABLE import_temp_page_probe (payload BLOB);")
                .unwrap();
            let result = tx.execute(
                "INSERT INTO temp.import_temp_page_probe(payload) VALUES (zeroblob(?1))",
                [page_size * 16],
            );
            assert!(
                matches!(
                    result,
                    Err(rusqlite::Error::SqliteFailure(failure, _))
                        if failure.code == rusqlite::ErrorCode::DiskFull
                ),
                "TEMP page cap must generate SQLITE_FULL"
            );
            // SQLITE_FULL is permitted to roll back the entire transaction
            // implicitly. Only perform an explicit rollback if one remains open.
            if !tx.is_autocommit() {
                tx.rollback().unwrap();
            }
        }
        let stale: i64 = scalar(
            &conn,
            "SELECT count(*) FROM sqlite_temp_master WHERE name='import_temp_page_probe'",
        );
        assert_eq!(
            stale, 0,
            "rollback must remove transaction-created TEMP tables"
        );
        let restored = scalar(&conn, &format!("PRAGMA temp.max_page_count = {initial}"));
        assert_eq!(restored, initial);
        assert_eq!(scalar(&conn, "PRAGMA temp.max_page_count"), initial);
        assert_eq!(scalar(&other, "PRAGMA temp.max_page_count"), other_initial);

        {
            let tx = conn.transaction().unwrap();
            tx.execute_batch("CREATE TEMP TABLE import_temp_page_probe (payload BLOB);")
                .unwrap();
            tx.execute(
                "INSERT INTO temp.import_temp_page_probe(payload) VALUES (zeroblob(?1))",
                [page_size * 16],
            )
            .unwrap();
            tx.execute_batch("DROP TABLE temp.import_temp_page_probe;")
                .unwrap();
            // Locked bundled SQLite must accept restoration and readback while
            // the transaction is still active, not only after COMMIT.
            assert!(!tx.is_autocommit());
            assert_eq!(
                scalar(&tx, &format!("PRAGMA temp.max_page_count = {initial}")),
                initial
            );
            assert_eq!(scalar(&tx, "PRAGMA temp.max_page_count"), initial);
            assert!(!tx.is_autocommit());
            tx.commit().unwrap();
        }
        assert_eq!(scalar(&conn, "PRAGMA temp.max_page_count"), initial);
    }

    fn xml(title: &str) -> Vec<u8> {
        format!(
            "<tv><channel id='c'><display-name>Example</display-name></channel>
            <programme channel='c' start='20300101000000 +0000'
             stop='20300101010000 +0000'><title>{title}</title></programme></tv>"
        )
        .into_bytes()
    }

    #[test]
    fn precommit_temp_restore_failure_preserves_last_good_and_retry() {
        let mut conn = db();
        let cancelled = AtomicBool::new(false);
        let initial_limit = temp_pragma(&conn, "PRAGMA temp.max_page_count").unwrap();
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Cached")),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        let before: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row(
                "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                 FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let old_channel: String = conn
            .query_row("SELECT display_name FROM epg_channels", [], |r| r.get(0))
            .unwrap();
        TEST_STAGED_INSERTS.with(|counter| counter.set(0));
        TEST_STAGED_MARKERS.with(|counter| counter.set(0));
        TEST_PRECOMMIT_RESTORE_FAILURE.with(|fault| fault.set(true));
        assert_eq!(
            import_xmltv(
                &mut conn,
                Cursor::new(xml(&"Replaced".repeat(74))),
                "source",
                2,
                2,
                false,
                &cancelled,
            ),
            Err(EpgError::Storage),
        );
        assert!(!TEST_PRECOMMIT_RESTORE_FAILURE.with(|fault| fault.get()));
        assert_eq!(TEST_STAGED_INSERTS.with(|counter| counter.get()), 1);
        assert_eq!(TEST_STAGED_MARKERS.with(|counter| counter.get()), 1);
        assert_eq!(
            conn.query_row(
                "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                 FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((
                    r.get::<_, Option<i64>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?
                )),
            )
            .unwrap(),
            before,
        );
        assert_eq!(
            conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "Cached",
        );
        assert_eq!(
            conn.query_row("SELECT display_name FROM epg_channels", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            old_channel,
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM sqlite_temp_master
                 WHERE name IN ('epg_import_omissions','epg_import_truncated_rowids')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
            0,
        );
        assert_eq!(
            temp_pragma(&conn, "PRAGMA temp.max_page_count").unwrap(),
            initial_limit
        );
        assert!(conn.is_autocommit());
        // A failed pre-COMMIT restoration does not publish success-only
        // warning counters; a subsequent import on this connection can commit.
        assert_eq!(
            import_xmltv(
                &mut conn,
                Cursor::new(xml("Retried")),
                "source",
                3,
                2,
                false,
                &cancelled,
            )
            .unwrap()
            .programmes,
            1,
        );
        assert_eq!(
            temp_pragma(&conn, "PRAGMA temp.max_page_count").unwrap(),
            initial_limit
        );
    }

    #[test]
    fn unrecoverable_temp_restore_reports_error_and_discarded_file_connection() {
        let dir =
            std::env::temp_dir().join(format!("broadcaster-epg-restore-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("fixture.sqlite3");
        let mut conn = Connection::open(&path).unwrap();
        conn.execute_batch(MIGRATION_001).unwrap();
        conn.execute_batch(MIGRATION_002).unwrap();
        conn.execute(
            "INSERT INTO epg_sources
             (id,name,origin_kind,origin_locator,created_at,updated_at)
             VALUES ('source','Fabricated','local_file','/synthetic',1,1)",
            [],
        )
        .unwrap();
        let cancelled = AtomicBool::new(false);
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Cached")),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        let prior_cap = temp_pragma(&conn, "PRAGMA temp.max_page_count").unwrap();
        TEST_PRECOMMIT_RESTORE_FAILURE.with(|fault| fault.set(true));
        TEST_OUTER_RESTORE_FAILURE.with(|fault| fault.set(true));
        assert_eq!(
            import_xmltv(
                &mut conn,
                Cursor::new(xml(&"Changed".repeat(74))),
                "source",
                2,
                2,
                false,
                &cancelled,
            ),
            Err(EpgError::Storage),
        );
        assert!(!TEST_PRECOMMIT_RESTORE_FAILURE.with(|fault| fault.get()));
        assert!(!TEST_OUTER_RESTORE_FAILURE.with(|fault| fault.get()));
        // The simulated un-restorable connection is NOT proven reusable.
        assert_ne!(
            temp_pragma(&conn, "PRAGMA temp.max_page_count").unwrap(),
            prior_cap,
        );
        assert!(conn.is_autocommit());
        // Production service creates and discards a dedicated importer
        // connection per refresh. Do likewise after this terminal error.
        drop(conn);
        let reopened = Connection::open(&path).unwrap();
        assert_eq!(
            reopened
                .query_row("SELECT title FROM epg_programmes", [], |r| r
                    .get::<_, String>(0))
                .unwrap(),
            "Cached",
        );
        let success: (Option<i64>, i64) = reopened
            .query_row(
                "SELECT last_success_at,updated_at FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(success, (Some(1), 2));
        drop(reopened);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sqlite_full_after_staged_insert_preserves_last_good_and_same_connection_retry() {
        // A bounded, isolated real SQLite SQLITE_FULL probe. Never exhaust the
        // runner's filesystem: SQLite's logical max_page_count is the limiter.
        let dir =
            std::env::temp_dir().join(format!("broadcaster-epg-full-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let mut conn = Connection::open(dir.join("fixture.sqlite3")).unwrap();
        conn.execute_batch(MIGRATION_001).unwrap();
        conn.execute_batch(MIGRATION_002).unwrap();
        conn.execute(
            "INSERT INTO epg_sources
             (id,name,origin_kind,origin_locator,created_at,updated_at)
             VALUES ('source','Fabricated','local_file','/synthetic',1,1)",
            [],
        )
        .unwrap();
        let cancelled = AtomicBool::new(false);
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Cached")),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        let original_metadata: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row(
                "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                 FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let original_channel: String = conn
            .query_row("SELECT display_name FROM epg_channels", [], |r| r.get(0))
            .unwrap();
        let original_programme: (String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT title,subtitle,description FROM epg_programmes",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();

        // 384 unique programmes with genuinely shortened title metadata and
        // substantial descriptions. This needs more database pages than the
        // bounded per-attempt limits below, without using large host files.
        let mut replacement =
            String::from("<tv><channel id='c'><display-name>Replacement</display-name></channel>");
        for index in 0..384 {
            let start_day = 1 + index / 24;
            let start_hour = index % 24;
            let stop_day = 1 + (index + 1) / 24;
            let stop_hour = (index + 1) % 24;
            let title = format!("{index:04}{}", "T".repeat(513));
            replacement.push_str(&format!(
                "<programme channel='c' start='203001{start_day:02}{start_hour:02}0000 +0000' \
                 stop='203001{stop_day:02}{stop_hour:02}0000 +0000'>\
                 <title>{title}</title><desc>{}</desc></programme>",
                "D".repeat(2300),
            ));
        }
        replacement.push_str("</tv>");
        let base_pages: i64 = conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        let mut exercised = false;
        // Search for a cap that permits an actual SQL INSERT and TEMP marker
        // before SQLite runs out of logical pages. Bounded at 96 small probes.
        for spare_pages in 1..=96 {
            let limit = base_pages + spare_pages;
            let set_limit: i64 = conn
                .query_row(&format!("PRAGMA max_page_count={limit}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(set_limit, limit);
            TEST_STAGED_INSERTS.with(|counter| counter.set(0));
            TEST_STAGED_MARKERS.with(|counter| counter.set(0));
            let failed = import_xmltv(
                &mut conn,
                Cursor::new(replacement.as_bytes()),
                "source",
                2,
                2,
                false,
                &cancelled,
            );
            let staged = TEST_STAGED_INSERTS.with(|counter| counter.get());
            let marked = TEST_STAGED_MARKERS.with(|counter| counter.get());
            assert_eq!(
                failed,
                Err(EpgError::DiskFull),
                "a bounded synthetic guide must hit the real SQLite page limit"
            );
            let persisted: (i64, String, Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT COUNT(*),MIN(title),MIN(subtitle),MIN(description)
                     FROM epg_programmes WHERE source_id='source'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(
                persisted,
                (
                    1,
                    original_programme.0.clone(),
                    original_programme.1.clone(),
                    original_programme.2.clone()
                )
            );
            let channel: String = conn
                .query_row("SELECT display_name FROM epg_channels", [], |r| r.get(0))
                .unwrap();
            assert_eq!(channel, original_channel);
            let metadata: (Option<i64>, Option<i64>, i64, Option<String>) = conn
                .query_row(
                    "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                     FROM epg_sources WHERE id='source'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(metadata, original_metadata);
            let leaked: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_temp_master
                     WHERE name='epg_import_truncated_rowids'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                leaked, 0,
                "failed import must drop transaction-local TEMP marker"
            );
            if staged > 0 && marked > 0 {
                exercised = true;
                break;
            }
        }
        assert!(
            exercised,
            "SQLITE_FULL must occur after a staged INSERT and TEMP marker"
        );
        // Lift the imposed page limit, then retry on this very same connection.
        conn.execute_batch("PRAGMA max_page_count=1073741823;")
            .unwrap();
        let retried = import_xmltv(
            &mut conn,
            Cursor::new(xml("Retried")),
            "source",
            3,
            2,
            false,
            &cancelled,
        )
        .unwrap();
        assert_eq!(retried.programmes, 1);
        let (count, title): (i64, String) = conn
            .query_row("SELECT COUNT(*),MIN(title) FROM epg_programmes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((count, title.as_str()), (1, "Retried"));
        drop(conn);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn headroom_final_check_rolls_back_and_same_connection_retry_succeeds() {
        let mut conn = db();
        let cancelled = AtomicBool::new(false);
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Cached")),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        let original: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row(
                "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                 FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let db_path = std::path::PathBuf::from("synthetic-headroom-db");
        let guard = ImportHeadroom::new(
            db_path.clone(),
            "absent-epg-staging-directory/stage.xml".into(),
            4096,
            false,
        );
        TEST_STAGED_INSERTS.with(|cell| cell.set(0));
        TEST_STAGED_MARKERS.with(|cell| cell.set(0));
        let observation = crate::epg::headroom::override_space(
            db_path,
            vec![Some(crate::epg::headroom::IMPORT_FLOOR - 1)],
        );
        assert_eq!(
            import_xmltv_guarded(
                &mut conn,
                Cursor::new(xml(&"T".repeat(513))),
                "source",
                2,
                2,
                false,
                ImportChecks {
                    cancelled: &cancelled,
                    headroom: Some(&guard),
                },
            ),
            Err(EpgError::DiskFull),
        );
        drop(observation);
        assert_eq!(TEST_STAGED_INSERTS.with(|c| c.get()), 1);
        assert_eq!(TEST_STAGED_MARKERS.with(|c| c.get()), 1);
        let previous_title: String = conn
            .query_row("SELECT title FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(previous_title, "Cached");
        let current: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row(
                "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                 FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(current, original);
        let leaked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_temp_master
                 WHERE name='epg_import_truncated_rowids'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0);
        let retried = import_xmltv(
            &mut conn,
            Cursor::new(xml("Retried")),
            "source",
            3,
            2,
            false,
            &cancelled,
        )
        .unwrap();
        assert_eq!(retried.programmes, 1);
    }

    #[test]
    fn headroom_4096_programme_check_rejects_without_partial_publication() {
        let mut conn = db();
        let cancelled = AtomicBool::new(false);
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Cached")),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        let mut replacement =
            String::from("<tv><channel id='c'><display-name>Updated</display-name></channel>");
        for n in 0..4096 {
            let month = 1 + n / (28 * 24);
            let day = 1 + (n / 24) % 28;
            let hour = n % 24;
            let stop_day = day + usize::from(hour == 23);
            let stop_hour = (hour + 1) % 24;
            let title = if n == 0 {
                "T".repeat(513)
            } else {
                format!("T{n}")
            };
            replacement.push_str(&format!(
                "<programme channel='c' start='2032{month:02}{day:02}{hour:02}0000 +0000'
                 stop='2032{month:02}{stop_day:02}{stop_hour:02}0000 +0000'>
                 <title>{title}</title></programme>"
            ));
        }
        replacement.push_str("</tv>");
        let db_path = std::path::PathBuf::from("synthetic-headroom-db");
        let guard = ImportHeadroom::new(
            db_path.clone(),
            "absent-epg-staging-directory/stage.xml".into(),
            4096,
            false,
        );
        TEST_STAGED_INSERTS.with(|cell| cell.set(0));
        TEST_STAGED_MARKERS.with(|cell| cell.set(0));
        let observation = crate::epg::headroom::override_space(
            db_path,
            vec![Some(crate::epg::headroom::IMPORT_FLOOR - 1)],
        );
        let result = import_xmltv_guarded(
            &mut conn,
            Cursor::new(replacement),
            "source",
            2,
            2,
            false,
            ImportChecks {
                cancelled: &cancelled,
                headroom: Some(&guard),
            },
        );
        drop(observation);
        assert_eq!(result, Err(EpgError::DiskFull));
        assert_eq!(TEST_STAGED_INSERTS.with(|c| c.get()), 4095);
        assert_eq!(TEST_STAGED_MARKERS.with(|c| c.get()), 1);
        let retained: (i64, String) = conn
            .query_row("SELECT COUNT(*),MIN(title) FROM epg_programmes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(retained, (1, "Cached".to_owned()));
        let last_success: Option<i64> = conn
            .query_row(
                "SELECT last_success_at FROM epg_sources WHERE id='source'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(last_success, Some(1));
        let leaked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_temp_master
                 WHERE name='epg_import_truncated_rowids'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0);
    }

    #[test]
    fn headroom_unavailable_probe_does_not_reject_import() {
        let mut conn = db();
        let cancelled = AtomicBool::new(false);
        let db_path = std::path::PathBuf::from("synthetic-headroom-db");
        let guard = ImportHeadroom::new(
            db_path.clone(),
            "absent-epg-staging-directory/stage.xml".into(),
            4096,
            true,
        );
        let observation = crate::epg::headroom::override_space(db_path, vec![None]);
        let result = import_xmltv_guarded(
            &mut conn,
            Cursor::new(xml("Valid")),
            "source",
            1,
            1,
            false,
            ImportChecks {
                cancelled: &cancelled,
                headroom: Some(&guard),
            },
        )
        .unwrap();
        drop(observation);
        assert_eq!(result.programmes, 1);
    }

    #[test]
    fn decoded_attribute_control_after_unicode_control_omission_rolls_back_last_good() {
        let mut conn = db();
        let cancelled = AtomicBool::new(false);
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Cached")),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        let metadata: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row(
                "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                 FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        let prior_cap = temp_pragma(&conn, "PRAGMA temp.max_page_count").unwrap();
        let invalid = "<tv><channel id='c'><display-name>Changed</display-name></channel>
            <programme channel='c' start='20300101000000 +0000'
             stop='20300101010000 +0000'><title>Omitted</title>
             <desc>bad&#x85;text</desc></programme>
            <programme channel='c' start='20300101010000 +0000'
             stop='20300101020000 +0000'><title data-ignored='&#x85;'>Invalid</title>
             </programme></tv>";
        assert_eq!(
            import_xmltv(
                &mut conn,
                Cursor::new(invalid),
                "source",
                2,
                2,
                false,
                &cancelled,
            ),
            Err(EpgError::InvalidInput),
        );
        let persisted: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row(
                "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                 FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(persisted, metadata);
        assert_eq!(
            conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "Cached",
        );
        assert_eq!(
            conn.query_row("SELECT display_name FROM epg_channels", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "Example",
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM sqlite_temp_master
                 WHERE name IN ('epg_import_omissions','epg_import_truncated_rowids')",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap(),
            0,
        );
        assert_eq!(
            temp_pragma(&conn, "PRAGMA temp.max_page_count").unwrap(),
            prior_cap
        );
    }

    #[test]
    fn streamed_plain_import_commits_complete_guide_and_rolls_back_invalid_refresh() {
        let mut conn = db();
        let cancel = AtomicBool::new(false);
        let stats = import_xmltv(
            &mut conn,
            Cursor::new(xml("Old")),
            "source",
            1,
            1,
            false,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            stats,
            StreamedRows {
                channels: 1,
                programmes: 1,
                truncated_descriptions: 0,
                truncated_titles: 0,
                truncated_subtitles: 0,
                truncated_channel_names: 0,
                conflicting_duplicate_rows: 0,
                omitted_c1_programmes: 0,
                skipped_unknown_channel: 0,
            }
        );
        let failed = import_xmltv(
            &mut conn,
            Cursor::new(
                b"<tv><channel id='c'><display-name>X</display-name></channel><programme".to_vec(),
            ),
            "source",
            2,
            2,
            false,
            &cancel,
        );
        assert_eq!(failed.unwrap_err(), EpgError::InvalidInput);
        let title: String = conn
            .query_row("SELECT title FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Old");
    }

    #[test]
    fn validates_forward_references_and_reconciles_programme_duplicates() {
        let mut conn = db();
        let cancel = AtomicBool::new(false);
        let before = b"<tv><programme channel='c' start='20300101000000 +0000' stop='20300101010000 +0000'><title>A</title></programme><channel id='c'><display-name>Example</display-name></channel></tv>";
        let outcome = import_xmltv(
            &mut conn,
            Cursor::new(before),
            "source",
            1,
            1,
            false,
            &cancel,
        );
        assert!(outcome.is_ok(), "{outcome:?}");
        let conflicting = b"<tv><channel id='c'><display-name>Example</display-name></channel><programme channel='c' start='20300101000000 +0000' stop='20300101010000 +0000'><title>A</title><desc>One</desc></programme><programme channel='c' start='20300101000000 +0000' stop='20300101010000 +0000'><title>A</title><desc>Two</desc></programme></tv>";
        let stats = import_xmltv(
            &mut conn,
            Cursor::new(conflicting),
            "source",
            2,
            2,
            false,
            &cancel,
        )
        .unwrap();
        assert_eq!(stats.programmes, 1);
        assert_eq!(stats.conflicting_duplicate_rows, 1);
        let original: (i64, Option<String>) = conn
            .query_row(
                "SELECT COUNT(*), MIN(description) FROM epg_programmes",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(original, (1, None));
    }
    #[test]
    fn truncation_commits_all_rows_and_rolls_back_on_later_invalid_xml() {
        let mut conn = db();
        let cancelled = AtomicBool::new(false);
        let good = format!(
            "<tv><channel id='c'><display-name>Example</display-name></channel>\
             <programme channel='c' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>One</title><desc>{}</desc></programme>\
             <programme channel='c' start='20300101010000 +0000'\
             stop='20300101020000 +0000'><title>Two</title></programme></tv>",
            "é".repeat(1400),
        );
        let rows = import_xmltv(
            &mut conn,
            Cursor::new(good.as_bytes()),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        assert_eq!(rows.programmes, 2);
        assert_eq!(rows.truncated_descriptions, 1);
        let synopsis: String = conn
            .query_row(
                "SELECT description FROM epg_programmes WHERE title='One'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(synopsis.len(), 2048);
        assert!(synopsis.ends_with('é'));
        let broken = format!(
            "<tv><channel id='c'><display-name>Example</display-name></channel>\
             <programme channel='c' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>One</title><desc>{}</desc></programme>\
             <!DOCTYPE foo>",
            "x".repeat(4000),
        );
        assert_eq!(
            import_xmltv(
                &mut conn,
                Cursor::new(broken.as_bytes()),
                "source",
                2,
                2,
                false,
                &cancelled
            )
            .unwrap_err(),
            EpgError::InvalidInput,
        );
        let persisted: i64 = conn
            .query_row("SELECT COUNT(*) FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(persisted, 2);
        let still: String = conn
            .query_row(
                "SELECT description FROM epg_programmes WHERE title='One'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still, synopsis);
    }
    #[test]
    fn display_field_truncation_commits_preserved_ids_and_schedule() {
        let mut conn = db();
        let cancelled = AtomicBool::new(false);
        let name = format!("{}é", "N".repeat(511));
        let title = format!("{}é", "T".repeat(511));
        let subtitle = format!("{}é", "S".repeat(511));
        let xml = format!(
            "<tv><channel id='unchanged.id'><display-name>{name}</display-name></channel>\
             <programme channel='unchanged.id' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>{title}</title>\
             <sub-title>{subtitle}</sub-title></programme></tv>"
        );
        let stats = import_xmltv(
            &mut conn,
            Cursor::new(xml.as_bytes()),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        assert_eq!(stats.programmes, 1);
        assert_eq!(stats.truncated_titles, 1);
        assert_eq!(stats.truncated_subtitles, 1);
        assert_eq!(stats.truncated_channel_names, 1);
        let (id, stored_name): (String, String) = conn
            .query_row(
                "SELECT channel_id,display_name FROM epg_channels",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(id, "unchanged.id");
        assert_eq!(stored_name.len(), 511);
        let (id, begin, end, stored_title, sub): (String, i64, i64, String, String) = conn
            .query_row(
                "SELECT channel_id,start_utc,stop_utc,title,subtitle FROM epg_programmes",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(id, "unchanged.id");
        assert_eq!(end - begin, 3600);
        assert_eq!(stored_title.len(), 511);
        assert_eq!(sub.len(), 511);
    }

    #[test]
    fn colliding_truncated_title_rolls_back_and_keeps_previous_guide() {
        let mut conn = db();
        let cancelled = AtomicBool::new(false);
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Last-good")),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        let prefix = "X".repeat(512);
        let bad = format!(
            "<tv><channel id='c'><display-name>C</display-name></channel>\
             <programme channel='c' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>{prefix}a</title></programme>\
             <programme channel='c' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>{prefix}b</title></programme></tv>"
        );
        assert_eq!(
            import_xmltv(
                &mut conn,
                Cursor::new(bad.as_bytes()),
                "source",
                2,
                2,
                false,
                &cancelled,
            )
            .unwrap_err(),
            EpgError::InvalidSchedule,
        );
        let stored: String = conn
            .query_row("SELECT title FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, "Last-good");
    }

    #[test]
    fn strict_oversized_channel_id_still_fails_and_preserves_last_good() {
        let mut conn = db();
        let cancelled = AtomicBool::new(false);
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Last-good")),
            "source",
            1,
            1,
            false,
            &cancelled,
        )
        .unwrap();
        let id = "c".repeat(513);
        let malformed = format!(
            "<tv><channel id='{id}'><display-name>Long ID</display-name></channel>\
             <programme channel='{id}' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>Show</title></programme></tv>"
        );
        assert!(import_xmltv(
            &mut conn,
            Cursor::new(malformed.as_bytes()),
            "source",
            2,
            2,
            false,
            &cancelled,
        )
        .is_err());
        let stored: String = conn
            .query_row("SELECT title FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, "Last-good");
    }

    #[test]
    fn shortened_optional_metadata_collisions_fail_atomically_in_both_orders() {
        for (field, cap) in [("sub-title", 512), ("desc", 2048)] {
            for reverse in [false, true] {
                let mut conn = db();
                let cancelled = AtomicBool::new(false);
                import_xmltv(
                    &mut conn,
                    Cursor::new(xml("Last-good")),
                    "source",
                    1,
                    1,
                    false,
                    &cancelled,
                )
                .unwrap();
                let prefix = "A".repeat(cap);
                let record = |suffix: &str| {
                    format!(
                        "<programme channel='c' start='20300101000000 +0000'\
                     stop='20300101010000 +0000'><title>Show</title>\
                     <{field}>{prefix}{suffix}</{field}></programme>"
                    )
                };
                let a = record("one");
                let b = record("two");
                let (first, second) = if reverse { (&b, &a) } else { (&a, &b) };
                let bad = format!(
                    "<tv><channel id='c'><display-name>C</display-name></channel>\
                     {first}{second}</tv>"
                );
                assert_eq!(
                    import_xmltv(
                        &mut conn,
                        Cursor::new(bad.as_bytes()),
                        "source",
                        2,
                        2,
                        false,
                        &cancelled,
                    )
                    .unwrap_err(),
                    EpgError::InvalidSchedule,
                );
                let title: String = conn
                    .query_row("SELECT title FROM epg_programmes", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(title, "Last-good");
            }
        }
    }

    #[test]
    fn shortened_vs_unshortened_duplicate_key_is_rejected_in_both_orders() {
        for field in ["title", "sub-title", "desc"] {
            for reverse in [false, true] {
                let mut conn = db();
                let cancelled = AtomicBool::new(false);
                let cap = if field == "desc" { 2048 } else { 512 };
                let prefix = "K".repeat(cap);
                let programme = |extra: &str| {
                    format!(
                        "<programme channel='c' start='20300101000000 +0000'\
                     stop='20300101010000 +0000'><title>{}</title>{}</programme>",
                        if field == "title" {
                            format!("{prefix}{extra}")
                        } else {
                            "Show".to_string()
                        },
                        if field == "title" {
                            String::new()
                        } else {
                            format!("<{field}>{prefix}{extra}</{field}>")
                        }
                    )
                };
                let a = programme("");
                let b = programme("extra");
                let (first, second) = if reverse { (&b, &a) } else { (&a, &b) };
                let bad = format!(
                    "<tv><channel id='c'><display-name>C</display-name></channel>\
                     {first}{second}</tv>"
                );
                assert_eq!(
                    import_xmltv(
                        &mut conn,
                        Cursor::new(bad.as_bytes()),
                        "source",
                        1,
                        1,
                        false,
                        &cancelled,
                    )
                    .unwrap_err(),
                    EpgError::InvalidSchedule,
                );
                let count: i64 = conn
                    .query_row("SELECT COUNT(*) FROM epg_programmes", [], |r| r.get(0))
                    .unwrap();
                assert_eq!(count, 0);
            }
        }
    }

    #[test]
    fn retained_rows_not_duplicate_candidates_drive_warning_counts() {
        let mut conn = db();
        let cancel = AtomicBool::new(false);
        let duplicate = "<programme channel='c' start='20300101000000 +0000'\
            stop='20300101010000 +0000'><title>Repeated</title></programme>";
        let long = "D".repeat(2049);
        let guide = format!(
            "<tv><channel id='c'><display-name>C</display-name></channel>\
             {duplicate}{duplicate}<programme channel='c' start='20300101010000 +0000'\
             stop='20300101020000 +0000'><title>Unique</title><desc>{long}</desc></programme></tv>"
        );
        let stats = import_xmltv(
            &mut conn,
            Cursor::new(guide.as_bytes()),
            "source",
            1,
            1,
            false,
            &cancel,
        )
        .unwrap();
        assert_eq!(stats.programmes, 2);
        assert_eq!(stats.truncated_descriptions, 1);
        assert_eq!(stats.truncated_titles, 0);
        assert_eq!(stats.truncated_subtitles, 0);
        let stored: i64 = conn
            .query_row("SELECT COUNT(*) FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, 2);
    }

    #[test]
    fn programmes_of_undeclared_channels_are_skipped_and_counted() {
        let mut conn = db();
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        let long = "T".repeat(600);
        let programmes = [
            programme("missing", &long, Some(&long), Some(&"D".repeat(3000))),
            programme("c", "Known", None, None),
            programme("missing", "Other", None, None),
        ]
        .concat();
        // The programmes may come before or after the channel list.
        for (time, input) in [
            (1, guide(channels, &programmes)),
            (2, guide("", &format!("{programmes}{channels}"))),
        ] {
            let rows = import_fixture(&mut conn, &input, "source", time, time).unwrap();
            assert_eq!((rows.programmes, rows.skipped_unknown_channel), (1, 2));
            assert_eq!(
                (
                    rows.truncated_titles,
                    rows.truncated_subtitles,
                    rows.truncated_descriptions
                ),
                (0, 0, 0)
            );
            let stored: (i64, String) = conn
                .query_row("SELECT count(*),min(title) FROM epg_programmes", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(stored, (1, "Known".into()));
            assert_no_temp_marker(&conn);
        }
        let none = guide(channels, &programme("missing", "Other", None, None));
        assert_eq!(
            import_fixture(&mut conn, &none, "source", 3, 3),
            Err(EpgError::MissingChannel)
        );
    }

    #[test]
    fn the_standard_header_is_accepted_but_never_an_internal_subset() {
        let body = String::from_utf8(xml("Show")).unwrap();
        for header in [
            "<!DOCTYPE tv SYSTEM \"xmltv.dtd\">",
            "<?xml version='1.0' encoding='UTF-8'?>\n<!DOCTYPE tv SYSTEM 'http://example.invalid/xmltv.dtd'>",
            "<!DOCTYPE tv PUBLIC \"-//XMLTV//DTD\" \"xmltv.dtd\">",
            "<!DOCTYPE tv>",
        ] {
            let mut conn = db();
            import_fixture(&mut conn, &format!("{header}{body}"), "source", 1, 1)
                .unwrap_or_else(|error| panic!("{header}: {error}"));
        }
        let entity = body.replace("Show", "&x;");
        for refused in [
            format!("<!DOCTYPE tv [<!ENTITY x 'y'>]>{body}"),
            format!("<!DOCTYPE tv SYSTEM 'xmltv.dtd' [<!ENTITY x SYSTEM 'file:///etc/passwd'>]>{entity}"),
            format!("<!DOCTYPE tv SYSTEM 'xmltv.dtd'>{entity}"),
            format!("<!DOCTYPE html>{body}"),
            format!("<!DOCTYPE tv><!DOCTYPE tv>{body}"),
            body.replace("</tv>", "<!DOCTYPE tv></tv>"),
        ] {
            let mut conn = db();
            assert_eq!(
                import_fixture(&mut conn, &refused, "source", 1, 1),
                Err(EpgError::InvalidInput),
                "{refused}"
            );
        }
    }

    #[test]
    fn cancelled_refresh_keeps_last_good_guide() {
        let mut conn = db();
        let cancel = AtomicBool::new(false);
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Cached")),
            "source",
            1,
            1,
            false,
            &cancel,
        )
        .unwrap();
        cancel.store(true, Ordering::Release);
        assert_eq!(
            import_xmltv(
                &mut conn,
                Cursor::new(xml("Replacement")),
                "source",
                2,
                2,
                false,
                &cancel,
            )
            .unwrap_err(),
            EpgError::Cancelled
        );
        let title: String = conn
            .query_row("SELECT title FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Cached");
    }

    /// The reader exposes the closing programme tag before its trailing XML.
    /// Its next read only cancels after the importer's SQLite INSERT returned.
    struct CancelAfterSqlInsert<'a> {
        bytes: Vec<u8>,
        split: usize,
        position: usize,
        cancelled: &'a AtomicBool,
        fired: Rc<Cell<bool>>,
    }

    impl Read for CancelAfterSqlInsert<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if output.is_empty() {
                return Ok(0);
            }
            if self.position == self.split && !self.fired.get() {
                let inserted = TEST_STAGED_INSERTS.with(|count| count.get());
                assert_eq!(
                    inserted, 1,
                    "the cancellation gate must follow one completed SQLite INSERT"
                );
                assert_eq!(
                    TEST_STAGED_MARKERS.with(|count| count.get()),
                    1,
                    "the cancellation gate must follow the shortened-row TEMP marker"
                );
                self.cancelled.store(true, Ordering::Release);
                self.fired.set(true);
            }
            let boundary = if self.position < self.split {
                self.split
            } else {
                self.bytes.len()
            };
            let n = output.len().min(boundary - self.position);
            output[..n].copy_from_slice(&self.bytes[self.position..self.position + n]);
            self.position += n;
            Ok(n)
        }
    }

    #[test]
    fn cancellation_after_sql_insert_rolls_back_temp_and_allows_same_connection_retry() {
        let mut conn = db();
        let cancel = AtomicBool::new(false);
        import_xmltv(
            &mut conn,
            Cursor::new(xml("Cached")),
            "source",
            1,
            1,
            false,
            &cancel,
        )
        .unwrap();

        let original_channel: (String, String) = conn
            .query_row(
                "SELECT channel_id, display_name FROM epg_channels WHERE source_id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let original_programme: (String, i64, i64, String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT channel_id, start_utc, stop_utc, title, subtitle, description
                 FROM epg_programmes WHERE source_id='source'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        let original_metadata: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row(
                "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                 FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();

        // An overlong title also inserts a key into the transaction's TEMP
        // table; rollback must discard that table along with the new rows.
        let replacement = format!(
            "<tv><channel id='c'><display-name>Replacement</display-name></channel>\
             <programme channel='c' start='20300101000000 +0000'\
             stop='20300101010000 +0000'><title>{}</title></programme></tv>",
            "T".repeat(513)
        );
        let split = replacement.find("</programme>").unwrap() + "</programme>".len();
        TEST_STAGED_INSERTS.with(|count| count.set(0));
        TEST_STAGED_MARKERS.with(|count| count.set(0));
        let fired = Rc::new(Cell::new(false));
        let gate = CancelAfterSqlInsert {
            bytes: replacement.into_bytes(),
            split,
            position: 0,
            cancelled: &cancel,
            fired: Rc::clone(&fired),
        };
        let failed = import_xmltv(
            &mut conn,
            BufReader::new(gate),
            "source",
            2,
            2,
            false,
            &cancel,
        );
        assert_eq!(failed.unwrap_err(), EpgError::Cancelled);
        assert!(
            fired.get(),
            "cancellation must occur after an actual staged INSERT"
        );
        assert_eq!(TEST_STAGED_INSERTS.with(|count| count.get()), 1);
        assert_eq!(TEST_STAGED_MARKERS.with(|count| count.get()), 1);
        let retained_channel: (String, String) = conn
            .query_row(
                "SELECT channel_id,display_name FROM epg_channels WHERE source_id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let retained_programme: (String, i64, i64, String, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT channel_id,start_utc,stop_utc,title,subtitle,description
                 FROM epg_programmes WHERE source_id='source'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        let retained_metadata: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row(
                "SELECT last_success_at,last_attempt_at,updated_at,last_error_code
                 FROM epg_sources WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(retained_channel, original_channel);
        assert_eq!(retained_programme, original_programme);
        assert_eq!(retained_metadata, original_metadata);
        let (channels, programmes): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM epg_channels WHERE source_id='source'),
                        (SELECT COUNT(*) FROM epg_programmes WHERE source_id='source')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((channels, programmes), (1, 1));
        assert_eq!(original_programme.3, "Cached");
        let leaked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_temp_master
                 WHERE name='epg_import_truncated_rowids'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0);

        // The cancelled transaction must not leave connection-local SQL state
        // that blocks a subsequent valid import.
        cancel.store(false, Ordering::Release);
        let retried = import_xmltv(
            &mut conn,
            Cursor::new(xml("Retried")),
            "source",
            3,
            2,
            false,
            &cancel,
        )
        .unwrap();
        assert_eq!(retried.programmes, 1);
        assert_eq!(retried.truncated_titles, 0);
        let title: String = conn
            .query_row("SELECT title FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Retried");
        let success_at: Option<i64> = conn
            .query_row(
                "SELECT last_success_at FROM epg_sources WHERE id='source'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(success_at, Some(3));
        let leaked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_temp_master
                 WHERE name='epg_import_truncated_rowids'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leaked, 0);
    }

    fn import_fixture(
        conn: &mut Connection,
        xml: &str,
        source: &str,
        stamp: i64,
        revision: i64,
    ) -> Result<StreamedRows, EpgError> {
        import_xmltv(
            conn,
            Cursor::new(xml.as_bytes()),
            source,
            stamp,
            revision,
            false,
            &AtomicBool::new(false),
        )
    }

    fn programme(channel: &str, title: &str, subtitle: Option<&str>, desc: Option<&str>) -> String {
        let subtitle = subtitle
            .map(|value| format!("<sub-title>{value}</sub-title>"))
            .unwrap_or_default();
        let desc = desc
            .map(|value| format!("<desc>{value}</desc>"))
            .unwrap_or_default();
        format!(
            "<programme channel='{channel}' start='20300101000000 +0000'              stop='20300101010000 +0000'><title>{title}</title>{subtitle}{desc}</programme>"
        )
    }

    fn guide(channels: &str, programmes: &str) -> String {
        format!("<tv>{channels}{programmes}</tv>")
    }

    #[test]
    fn unicode_control_direct_title_omission_commits_only_clean_rows() {
        let mut conn = db();
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        let xml = guide(
            channels,
            &format!(
                "{}{}{}",
                programme("c", "Before", None, Some("original")),
                programme("c", "Broken&#x85;<![CDATA[\u{0093}]]>Title", None, None),
                programme("c", "After", Some("untouched"), None),
            ),
        );
        let rows = import_fixture(&mut conn, &xml, "source", 1, 1).unwrap();
        assert_eq!((rows.programmes, rows.omitted_c1_programmes), (2, 1));
        let titles: Vec<String> = {
            let mut q = conn
                .prepare("SELECT title FROM epg_programmes ORDER BY title")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(titles, ["After", "Before"]);
        assert_no_temp_marker(&conn);
    }

    #[test]
    fn unicode_control_title_fatal_errors_and_all_omitted_restore_previous_guide() {
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        let bad_title = programme("c", "Bad&#x85;", None, None);
        let invalid_cases = [
            guide(channels, &bad_title),
            guide(
                channels,
                &format!(
                    "{}{}",
                    programme("missing", "Bad&#x85;", None, None),
                    programme("missing", "OK", None, None)
                ),
            ),
            guide(
                channels,
                &format!("{}{}", bad_title, programme("c", "CLEAN", None, None)),
            )
            .replace(
                "<title>Bad&#x85;</title>",
                "<title>Bad&#x85;\u{007f}</title>",
            ),
            guide(
                channels,
                &format!("{}{}", bad_title, programme("c", "CLEAN", None, None)),
            )
            .replace(
                "<title>Bad&#x85;</title>",
                "<title ignored='&#x85;'>Bad&#x85;</title>",
            ),
        ];
        for (index, candidate) in invalid_cases.iter().enumerate() {
            let mut conn = db();
            let previous = guide(channels, &programme("c", "Previous", None, None));
            import_fixture(&mut conn, &previous, "source", 1, 1).unwrap();
            let err = import_fixture(&mut conn, candidate, "source", 2, 2).unwrap_err();
            assert_eq!(
                err,
                match index {
                    0 => EpgError::InvalidSchedule,
                    1 => EpgError::MissingChannel,
                    _ => EpgError::InvalidInput,
                }
            );
            let title: String = conn
                .query_row("SELECT title FROM epg_programmes", [], |r| r.get(0))
                .unwrap();
            assert_eq!(title, "Previous");
            assert_no_temp_marker(&conn);
        }
    }

    #[test]
    fn unicode_control_malformed_identity_rolls_back_and_keeps_last_good() {
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        let valid = programme("c", "StillGood", None, None);
        let bad = programme("ghost", "Bad&#x85;", None, None);
        let malformed = [
            bad.replace("20300101000000 +0000", "INVALID"),
            bad.replace("stop='20300101010000 +0000'", ""),
            bad.replace("Bad&#x85;", "&#x85;"),
            bad.replace("Bad&#x85;", "Bad<ignored>&#x85;</ignored>"),
            bad.replace(
                "<title>Bad&#x85;</title>",
                "<title/> <desc>bad&#x85;</desc>",
            ),
            bad.replace(
                "<title>Bad&#x85;</title>",
                "<title> </title><title>Bad&#x85;</title>",
            ),
        ];
        for bad in malformed {
            for records in [format!("{bad}{valid}"), format!("{valid}{bad}")] {
                let mut conn = db();
                let stable = guide(channels, &programme("c", "LastGood", None, None));
                import_fixture(&mut conn, &stable, "source", 1, 1).unwrap();
                let previous: (Option<i64>, Option<i64>, i64, Option<String>) = conn
                    .query_row("SELECT last_success_at,last_attempt_at,updated_at,last_error_code FROM epg_sources WHERE id='source'", [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .unwrap();
                let attempted = guide(channels, &records);
                assert_eq!(
                    import_fixture(&mut conn, &attempted, "source", 2, 2),
                    Err(EpgError::InvalidInput)
                );
                assert_eq!(
                    conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                        .get::<_, String>(0))
                        .unwrap(),
                    "LastGood"
                );
                let after: (Option<i64>, Option<i64>, i64, Option<String>) = conn
                    .query_row("SELECT last_success_at,last_attempt_at,updated_at,last_error_code FROM epg_sources WHERE id='source'", [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                    .unwrap();
                assert_eq!(after, previous);
                assert_no_temp_marker(&conn);
            }
        }
    }

    #[test]
    fn unicode_control_title_shortened_key_collision_still_fails_closed() {
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        let prefix = "P".repeat(512);
        let omitted = programme("c", &format!("{prefix}&#x85;"), None, None);
        let retained = programme("c", &format!("{prefix}ordinary"), None, None);
        for (left, right) in [(&omitted, &retained), (&retained, &omitted)] {
            let mut conn = db();
            let previous = guide(channels, &programme("c", "Previous", None, None));
            import_fixture(&mut conn, &previous, "source", 1, 1).unwrap();
            let xml = guide(channels, &format!("{left}{right}"));
            assert_eq!(
                import_fixture(&mut conn, &xml, "source", 2, 2),
                Err(EpgError::InvalidSchedule)
            );
            assert_eq!(
                conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                    .get::<_, String>(0))
                    .unwrap(),
                "Previous"
            );
            assert_no_temp_marker(&conn);
        }
    }

    #[test]
    fn unicode_control_direct_description_omits_elements_but_preserves_clean_future_rows() {
        for bad in ["\u{0080}", "\u{0093}", "\u{0094}", "\u{0096}", "\u{009f}"] {
            let mut conn = db();
            let xml = guide(
                "<channel id='c'><display-name>Stable</display-name></channel>",
                &format!(
                    "{}{}{}",
                    programme("c", "Before", None, Some("Unchanged")),
                    programme("c", "Omitted", None, Some(bad)),
                    programme("c", "After", Some("Unicode é😀"), Some("Safe")),
                ),
            );
            let rows = import_fixture(&mut conn, &xml, "source", 1, 1).unwrap();
            assert_eq!(rows.programmes, 2);
            assert_eq!(rows.omitted_c1_programmes, 1);
            assert_eq!(rows.truncated_descriptions, 0);
            let persisted: Vec<(String, Option<String>)> = {
                let mut query = conn
                    .prepare("SELECT title,description FROM epg_programmes ORDER BY title")
                    .unwrap();
                query
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect()
            };
            assert_eq!(
                persisted,
                vec![
                    ("After".to_owned(), Some("Safe".to_owned())),
                    ("Before".to_owned(), Some("Unchanged".to_owned())),
                ]
            );
            assert_no_temp_marker(&conn);
        }
    }

    #[test]
    fn unicode_control_multiple_elements_fragments_and_second_direct_description() {
        let mut conn = db();
        let head = "<channel id='c'><display-name>C</display-name></channel>";
        let bad1 = programme("c", "Ignored", None, Some("\u{0093}\u{0094}"));
        let bad2 = "<programme channel='c' start='20300101000000 +0000' stop='20300101010000 +0000'>\
                    <title>Ignored</title><desc>okay</desc><desc><![CDATA[\u{0096}]]>&#x80;</desc></programme>";
        let xml = guide(
            head,
            &format!("{}{}{}", bad1, bad2, programme("c", "Clean", None, None)),
        );
        let rows = import_fixture(&mut conn, &xml, "source", 1, 1).unwrap();
        assert_eq!((rows.programmes, rows.omitted_c1_programmes), (1, 2));
        assert_eq!(
            conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "Clean"
        );
        assert_no_temp_marker(&conn);
    }

    #[test]
    fn unicode_control_skipped_unknown_channel_and_fatal_independent_text_rollback() {
        for invalid_programme in [
            programme("missing", "Omitted", None, Some("\u{0093}")),
            programme("missing", "Omitted", None, Some("\u{0096}")),
        ] {
            for before_channels in [false, true] {
                let mut conn = db();
                let input = guide(
                    "<channel id='c'><display-name>C</display-name></channel>",
                    &programme("c", "LastGood", None, None),
                );
                import_fixture(&mut conn, &input, "source", 1, 1).unwrap();
                let valid = programme("c", "Present", None, None);
                let channels = "<channel id='c'><display-name>C</display-name></channel>";
                let attempted = if before_channels {
                    guide("", &format!("{invalid_programme}{valid}{channels}"))
                } else {
                    guide(channels, &format!("{valid}{invalid_programme}"))
                };
                // The omitted element names an unknown channel and changes nothing.
                let rows = import_fixture(&mut conn, &attempted, "source", 2, 2).unwrap();
                assert_eq!((rows.programmes, rows.omitted_c1_programmes), (1, 1));
                assert_eq!(
                    conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                        .get::<_, String>(0))
                        .unwrap(),
                    "Present"
                );
                assert_no_temp_marker(&conn);
            }
        }
        for bad in [
            "<desc>\u{0093}\u{0001}</desc>",
            "<desc>\u{0093}\u{007f}</desc>",
            "<desc>\u{0093}<nested>\u{0094}</nested></desc>",
            "<desc>\u{0093}</desc><sub-title>\u{0096}</sub-title>",
        ] {
            let mut conn = db();
            let candidate = format!(
                "<programme channel='c' start='20300101000000 +0000' stop='20300101010000 +0000'>\
                 <title>Bad</title>{bad}</programme>"
            );
            let xml = guide(
                "<channel id='c'><display-name>C</display-name></channel>",
                &format!("{}{}", programme("c", "Clean", None, None), candidate),
            );
            assert_eq!(
                import_fixture(&mut conn, &xml, "source", 1, 1).unwrap_err(),
                EpgError::InvalidInput
            );
            assert_no_temp_marker(&conn);
        }
    }

    #[test]
    fn unicode_control_shortened_key_and_metadata_collisions_fail_both_orders() {
        let prefix = "Q".repeat(512);
        let omitted = programme("c", &format!("{prefix}A"), None, Some("\u{0093}"));
        let retained = programme("c", &format!("{prefix}B"), None, Some("safe"));
        let optional = programme("c", "Same", Some(&"s".repeat(513)), Some("\u{0093}"));
        let equal = programme("c", "Same", Some("s"), None);
        for pair in [
            (omitted.as_str(), retained.as_str()),
            (retained.as_str(), omitted.as_str()),
            (optional.as_str(), equal.as_str()),
            (equal.as_str(), optional.as_str()),
        ] {
            let mut conn = db();
            let stable = guide(
                "<channel id='c'><display-name>C</display-name></channel>",
                &programme("c", "Previous", None, None),
            );
            import_fixture(&mut conn, &stable, "source", 1, 1).unwrap();
            let attempt = guide(
                "<channel id='c'><display-name>C</display-name></channel>",
                &format!(
                    "{}{}{}",
                    pair.0,
                    pair.1,
                    programme("c", "Future", None, None)
                ),
            );
            assert_eq!(
                import_fixture(&mut conn, &attempt, "source", 2, 2).unwrap_err(),
                EpgError::InvalidSchedule
            );
            assert_eq!(
                conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                    .get::<_, String>(0))
                    .unwrap(),
                "Previous"
            );
            assert_no_temp_marker(&conn);
        }
    }

    #[test]
    fn unicode_control_all_omitted_does_not_satisfy_minimum_schedule_or_change_last_good() {
        let mut conn = db();
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        import_fixture(
            &mut conn,
            &guide(channels, &programme("c", "Good", None, None)),
            "source",
            1,
            1,
        )
        .unwrap();
        let all_omitted = guide(channels, &programme("c", "Bad", None, Some("\u{0093}")));
        assert_eq!(
            import_fixture(&mut conn, &all_omitted, "source", 2, 2).unwrap_err(),
            EpgError::InvalidSchedule
        );
        assert_eq!(
            conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "Good"
        );
        assert_no_temp_marker(&conn);
    }

    #[test]
    fn unicode_control_all_omitted_unknown_channel_still_fails_as_missing_channel() {
        let mut conn = db();
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        let good = guide(channels, &programme("c", "Good", None, None));
        import_fixture(&mut conn, &good, "source", 1, 1).unwrap();
        let missing = programme("undeclared", "Invalid", None, Some("\u{0093}"));
        let attempted = guide(channels, &missing);
        assert_eq!(
            import_fixture(&mut conn, &attempted, "source", 2, 2).unwrap_err(),
            EpgError::MissingChannel
        );
        let previous: String = conn
            .query_row("SELECT title FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(previous, "Good");
        assert_no_temp_marker(&conn);
    }

    /// Stop after the SQLite TEMP omission insert has returned, not before.
    struct CancelAfterOmission<'a> {
        bytes: Vec<u8>,
        split: usize,
        position: usize,
        cancelled: &'a AtomicBool,
        fired: bool,
    }

    impl Read for CancelAfterOmission<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if output.is_empty() {
                return Ok(0);
            }
            if self.position == self.split && !self.fired {
                assert_eq!(TEST_STAGED_OMISSIONS.with(|n| n.get()), 1);
                assert_eq!(TEST_STAGED_INSERTS.with(|n| n.get()), 0);
                self.cancelled.store(true, Ordering::Release);
                self.fired = true;
            }
            let boundary = if self.position < self.split {
                self.split
            } else {
                self.bytes.len()
            };
            let n = output.len().min(boundary - self.position);
            output[..n].copy_from_slice(&self.bytes[self.position..self.position + n]);
            self.position += n;
            Ok(n)
        }
    }

    #[test]
    fn cancellation_after_unicode_control_omission_rolls_back_and_retries_on_same_connection() {
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        let previous = guide(channels, &programme("c", "LastGood", None, None));
        let mut conn = db();
        import_fixture(&mut conn, &previous, "source", 1, 1).unwrap();
        let before: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row("SELECT last_success_at,last_attempt_at,updated_at,last_error_code FROM epg_sources WHERE id='source'", [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap();
        let aborted = guide(
            channels,
            &format!(
                "{}{}",
                programme("c", "Bad&#x85;", None, None),
                programme("c", "WouldReplace", None, None)
            ),
        );
        let split = aborted.find("</programme>").unwrap() + "</programme>".len();
        let cancelled = AtomicBool::new(false);
        TEST_STAGED_OMISSIONS.with(|n| n.set(0));
        TEST_STAGED_INSERTS.with(|n| n.set(0));
        let reader = CancelAfterOmission {
            bytes: aborted.into_bytes(),
            split,
            position: 0,
            cancelled: &cancelled,
            fired: false,
        };
        assert_eq!(
            import_xmltv(
                &mut conn,
                BufReader::new(reader),
                "source",
                2,
                2,
                false,
                &cancelled
            ),
            Err(EpgError::Cancelled)
        );
        assert_eq!(TEST_STAGED_OMISSIONS.with(|n| n.get()), 1);
        assert_eq!(
            conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "LastGood"
        );
        let after: (Option<i64>, Option<i64>, i64, Option<String>) = conn
            .query_row("SELECT last_success_at,last_attempt_at,updated_at,last_error_code FROM epg_sources WHERE id='source'", [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap();
        assert_eq!(after, before);
        assert_no_temp_marker(&conn);
        let fixed = guide(
            channels,
            &format!(
                "{}{}",
                programme("c", "Bad&#x85;", None, None),
                programme("c", "Retained", None, None)
            ),
        );
        // The cancelled transaction never advanced the persisted revision.
        let stats = import_fixture(&mut conn, &fixed, "source", 3, 2).unwrap();
        assert_eq!((stats.programmes, stats.omitted_c1_programmes), (1, 1));
        assert_eq!(
            conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "Retained"
        );
        assert_no_temp_marker(&conn);
    }

    #[test]
    fn unicode_control_temp_quota_full_restores_stricter_connection_limit_and_allows_retry() {
        let mut conn = db();
        let original: i64 = conn
            .query_row("PRAGMA temp.max_page_count=12", [], |r| r.get(0))
            .unwrap();
        assert_eq!(original, 12);
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        let previous = guide(channels, &programme("c", "Good", None, None));
        import_fixture(&mut conn, &previous, "source", 1, 1).unwrap();
        let many = (0..500)
            .map(|n| {
                programme(
                    "c",
                    &format!("{}-{n:04}", "M".repeat(500)),
                    None,
                    Some("\u{0093}"),
                )
            })
            .collect::<Vec<_>>()
            .join("");
        let failure =
            import_fixture(&mut conn, &guide(channels, &many), "source", 2, 2).unwrap_err();
        assert_eq!(failure, EpgError::DiskFull);
        assert_eq!(
            conn.query_row("PRAGMA temp.max_page_count", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            12
        );
        assert_eq!(
            conn.query_row("SELECT title FROM epg_programmes", [], |r| r
                .get::<_, String>(0))
                .unwrap(),
            "Good"
        );
        assert_no_temp_marker(&conn);
        let recovered = import_fixture(&mut conn, &previous, "source", 3, 2).unwrap();
        assert_eq!(recovered.programmes, 1);
        assert_eq!(recovered.omitted_c1_programmes, 0);
        assert_eq!(
            conn.query_row("PRAGMA temp.max_page_count", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            12
        );
    }

    fn assert_no_temp_marker(conn: &Connection) {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_temp_master
                 WHERE name IN ('epg_import_truncated_rowids','epg_import_omissions')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0, "TEMP state must be absent after import");
    }

    // Small fabricated guides. This count represents later duplicate entries
    // that disagree with retained metadata, not distinct programme identities.
    fn assert_optional_duplicate_case(
        values: &[(Option<&str>, Option<&str>)],
        expected_subtitle: Option<&str>,
        expected_description: Option<&str>,
        conflicts: usize,
    ) {
        let mut conn = db();
        let records = values
            .iter()
            .map(|(subtitle, desc)| programme("c", "Show", *subtitle, *desc))
            .collect::<Vec<_>>()
            .join("");
        let input = guide(
            "<channel id='c'><display-name>C</display-name></channel>",
            &records,
        );
        let stats = import_fixture(&mut conn, &input, "source", 1, 1).unwrap();
        assert_eq!(stats.programmes, 1);
        assert_eq!(stats.conflicting_duplicate_rows, conflicts);
        assert_eq!(stats.truncated_subtitles, 0);
        assert_eq!(stats.truncated_descriptions, 0);
        let saved: (Option<String>, Option<String>) = conn
            .query_row("SELECT subtitle,description FROM epg_programmes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(
            saved,
            (
                expected_subtitle.map(str::to_owned),
                expected_description.map(str::to_owned)
            )
        );
        assert_no_temp_marker(&conn);

        // Reimporting the same feed is idempotent and publishes one final count.
        let repeated = import_fixture(&mut conn, &input, "source", 2, 2).unwrap();
        assert_eq!(repeated.programmes, 1);
        assert_eq!(repeated.conflicting_duplicate_rows, conflicts);
        let again: (Option<String>, Option<String>) = conn
            .query_row("SELECT subtitle,description FROM epg_programmes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(again, saved);
        assert_no_temp_marker(&conn);
    }

    #[test]
    fn optional_metadata_conflicts_are_fieldwise_and_order_invariant() {
        assert_optional_duplicate_case(
            &[
                (Some("Equal"), Some("Equal")),
                (Some("Equal"), Some("Equal")),
            ],
            Some("Equal"),
            Some("Equal"),
            0,
        );
        for reverse in [false, true] {
            let a = (Some("A"), Some("Equal"));
            let b = (Some("B"), Some("Equal"));
            let values = if reverse { [b, a] } else { [a, b] };
            assert_optional_duplicate_case(&values, None, Some("Equal"), 1);

            let a = (Some("Equal"), Some("A"));
            let b = (Some("Equal"), Some("B"));
            let values = if reverse { [b, a] } else { [a, b] };
            assert_optional_duplicate_case(&values, Some("Equal"), None, 1);

            let a = (Some("A"), Some("C"));
            let b = (Some("B"), Some("D"));
            let values = if reverse { [b, a] } else { [a, b] };
            assert_optional_duplicate_case(&values, None, None, 1);

            let a = (None, Some("Equal"));
            let b = (Some("B"), Some("Equal"));
            let values = if reverse { [b, a] } else { [a, b] };
            assert_optional_duplicate_case(&values, None, Some("Equal"), 1);

            let a = (Some("Equal"), None);
            let b = (Some("Equal"), Some("B"));
            let values = if reverse { [b, a] } else { [a, b] };
            assert_optional_duplicate_case(&values, Some("Equal"), None, 1);
        }
    }

    #[test]
    fn conflicting_optional_fields_remain_cleared_after_three_and_four_entries() {
        assert_optional_duplicate_case(
            &[
                (Some("A"), Some("Equal")),
                (Some("B"), Some("Equal")),
                (Some("A"), Some("Equal")),
            ],
            None,
            Some("Equal"),
            2,
        );
        assert_optional_duplicate_case(
            &[
                (Some("C"), Some("Equal")),
                (Some("B"), Some("Equal")),
                (Some("A"), Some("Equal")),
            ],
            None,
            Some("Equal"),
            2,
        );
        assert_optional_duplicate_case(
            &[
                (Some("A"), Some("Equal")),
                (Some("B"), Some("Equal")),
                (Some("C"), Some("Equal")),
                (Some("B"), Some("Equal")),
            ],
            None,
            Some("Equal"),
            3,
        );
        assert_optional_duplicate_case(
            &[
                (None, Some("Equal")),
                (Some("A"), Some("Equal")),
                (None, Some("Equal")),
            ],
            None,
            Some("Equal"),
            1,
        );
        assert_optional_duplicate_case(
            &[
                (Some("A"), Some("Equal")),
                (None, Some("Equal")),
                (Some("A"), Some("Equal")),
            ],
            None,
            Some("Equal"),
            2,
        );
        assert_optional_duplicate_case(
            &[
                (None, None),
                (Some("A"), Some("B")),
                (None, None),
                (Some("A"), Some("B")),
            ],
            None,
            None,
            2,
        );
    }

    #[test]
    fn duplicate_optional_metadata_does_not_collapse_other_programmes() {
        let mut conn = db();
        let original = programme("c", "Show", Some("A"), Some("One"));
        let duplicate = programme("c", "Show", Some("A"), Some("Two"));
        let case_distinct = programme("c", "show", Some("A"), Some("Unrelated"));
        let another_channel = programme("other", "Show", None, None);
        let time_distinct = "<programme channel='c' start='20300101003000 +0000'
            stop='20300101013000 +0000'><title>Show</title></programme>";
        let input = guide(
            "<channel id='c'><display-name>C</display-name></channel>
             <channel id='other'><display-name>Other</display-name></channel>",
            &format!("{original}{duplicate}{case_distinct}{another_channel}{time_distinct}"),
        );
        let stats = import_fixture(&mut conn, &input, "source", 1, 1).unwrap();
        assert_eq!(stats.programmes, 4);
        assert_eq!(stats.conflicting_duplicate_rows, 1);
        assert_no_temp_marker(&conn);
    }

    #[test]
    fn migrated_programme_table_is_a_rowid_table_and_temp_markers_do_not_leak() {
        let mut conn = db();
        // WITHOUT ROWID schema migration would invalidate INSERT ... RETURNING rowid.
        let without_rowid: i64 = conn
            .query_row(
                "SELECT wr FROM pragma_table_list                  WHERE schema='main' AND name='epg_programmes'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(without_rowid, 0);
        let g = guide(
            "<channel id='c'><display-name>C</display-name></channel>",
            &programme("c", &"T".repeat(513), None, None),
        );
        let stats = import_fixture(&mut conn, &g, "source", 1, 1).unwrap();
        assert_eq!((stats.programmes, stats.truncated_titles), (1, 1));
        let rowid: i64 = conn
            .query_row("SELECT rowid FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert!(rowid > 0);
        assert_no_temp_marker(&conn);
    }

    #[test]
    fn ignored_identical_rows_must_not_inherit_other_rowid_markers() {
        let mut conn = db();
        let c = "<channel id='c'><display-name>C</display-name></channel>";
        let short = programme("c", &"T".repeat(513), None, None);
        let plain = programme("c", "Plain", Some("Same"), Some("Same"));
        let input = guide(c, &format!("{short}{plain}{plain}"));
        let stats = import_fixture(&mut conn, &input, "source", 1, 1).unwrap();
        assert_eq!((stats.programmes, stats.truncated_titles), (2, 1));
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM epg_programmes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2);
        assert_no_temp_marker(&conn);

        // Identical full key: retain the agreed description, suppress only
        // the conflicting subtitle, and report one reconciled occurrence.
        let plain_changed = programme("c", "Plain", Some("Different"), Some("Same"));
        let reconciled = guide(c, &format!("{plain}{plain_changed}"));
        let stats = import_fixture(&mut conn, &reconciled, "source", 2, 2).unwrap();
        assert_eq!(stats.programmes, 1);
        assert_eq!(stats.conflicting_duplicate_rows, 1);
        assert_no_temp_marker(&conn);
        let saved: (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT subtitle,description FROM epg_programmes WHERE title='Plain'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(saved, (None, Some("Same".to_owned())));
    }

    #[test]
    fn wide_binary_identities_with_common_prefixes_are_not_conflated() {
        let mut conn = db();
        let channel_a = format!("{}a", "C".repeat(511));
        let channel_b = format!("{}b", "C".repeat(511));
        let title_a = format!("{}a", "T".repeat(511));
        let title_b = format!("{}b", "T".repeat(511));
        let channels = format!(
            "<channel id='{channel_a}'><display-name>One</display-name></channel>             <channel id='{channel_b}'><display-name>Two</display-name></channel>"
        );
        let mut programmes = String::new();
        for channel in [&channel_a, &channel_b] {
            for title in [&title_a, &title_b] {
                programmes.push_str(&programme(channel, title, Some(&"S".repeat(513)), None));
            }
        }
        let stats =
            import_fixture(&mut conn, &guide(&channels, &programmes), "source", 1, 1).unwrap();
        assert_eq!((stats.programmes, stats.truncated_subtitles), (4, 4));
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(DISTINCT rowid) FROM epg_programmes",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 4);
        assert_no_temp_marker(&conn);

        // Exact BINARY identity distinguishes case, not just long shared prefixes.
        let input = guide(
            "<channel id='c'><display-name>C</display-name></channel>",
            &format!(
                "{}{}",
                programme("c", "Show", None, None),
                programme("c", "show", None, None)
            ),
        );
        assert_eq!(
            import_fixture(&mut conn, &input, "source", 2, 2)
                .unwrap()
                .programmes,
            2
        );
    }

    #[test]
    fn all_shortening_combinations_and_utf8_byte_boundaries_roundtrip() {
        let channels = "<channel id='c'><display-name>C</display-name></channel>";
        for len in [511, 512, 513] {
            for field in ["title", "sub-title", "desc"] {
                let mut conn = db();
                let value = if field == "desc" {
                    "D".repeat(2048 - 512 + len)
                } else {
                    "T".repeat(len)
                };
                let title = if field == "title" {
                    value.as_str()
                } else {
                    "Normal"
                };
                let sub = (field == "sub-title").then_some(value.as_str());
                let desc = (field == "desc").then_some(value.as_str());
                let stats = import_fixture(
                    &mut conn,
                    &guide(channels, &programme("c", title, sub, desc)),
                    "source",
                    1,
                    1,
                )
                .unwrap();
                assert_eq!(stats.programmes, 1);
                let expected_short = usize::from(len == 513);
                assert_eq!(
                    stats.truncated_titles,
                    if field == "title" { expected_short } else { 0 }
                );
                assert_eq!(
                    stats.truncated_subtitles,
                    if field == "sub-title" {
                        expected_short
                    } else {
                        0
                    }
                );
                assert_eq!(
                    stats.truncated_descriptions,
                    if field == "desc" { expected_short } else { 0 }
                );
                assert_no_temp_marker(&conn);
            }
        }
        let mut conn = db();
        let t = format!("{}é", "X".repeat(511));
        let s = format!("{}é", "Y".repeat(511));
        let d = format!("{}é", "Z".repeat(2047));
        let stats = import_fixture(
            &mut conn,
            &guide(channels, &programme("c", &t, Some(&s), Some(&d))),
            "source",
            1,
            1,
        )
        .unwrap();
        assert_eq!(
            (
                stats.truncated_titles,
                stats.truncated_subtitles,
                stats.truncated_descriptions
            ),
            (1, 1, 1)
        );
        let (stored_title, stored_sub, stored_desc, start, stop): (
            String,
            String,
            String,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT title,subtitle,description,start_utc,stop_utc FROM epg_programmes",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(stored_title, "X".repeat(511));
        assert_eq!(stored_sub, "Y".repeat(511));
        assert_eq!(stored_desc, "Z".repeat(2047));
        assert_eq!((start, stop), (1_893_456_000, 1_893_459_600));
        assert_no_temp_marker(&conn);
    }

    #[test]
    fn source_isolation_and_complete_combined_collision_rollback() {
        let mut conn = db();
        conn.execute(
            "INSERT INTO epg_sources(id,name,origin_kind,origin_locator,created_at,updated_at)              VALUES ('second','Other','local_file','/synthetic2',1,1)", [],
        ).unwrap();
        let c = "<channel id='c'><display-name>C</display-name></channel>";
        let combined = programme(
            "c",
            &"T".repeat(513),
            Some(&"S".repeat(513)),
            Some(&"D".repeat(2049)),
        );
        assert_eq!(
            import_fixture(&mut conn, &guide(c, &combined), "source", 1, 1)
                .unwrap()
                .programmes,
            1
        );
        // Another source with the same channel/UTC/title identity is independent.
        let same = programme("c", &"T".repeat(512), None, None);
        assert_eq!(
            import_fixture(&mut conn, &guide(c, &same), "second", 1, 1)
                .unwrap()
                .programmes,
            1
        );
        assert_no_temp_marker(&conn);
        for reverse in [false, true] {
            let (a, b) = if reverse {
                (&same, &combined)
            } else {
                (&combined, &same)
            };
            let failed = import_fixture(&mut conn, &guide(c, &format!("{a}{b}")), "source", 2, 2);
            assert_eq!(failed.unwrap_err(), EpgError::InvalidSchedule);
            assert_no_temp_marker(&conn);
        }
        let per_source: (i64,i64) = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM epg_programmes WHERE source_id='source'),                     (SELECT COUNT(*) FROM epg_programmes WHERE source_id='second')",
            [], |r| Ok((r.get(0)?, r.get(1)?))
        ).unwrap();
        assert_eq!(per_source, (1, 1));
    }
}
