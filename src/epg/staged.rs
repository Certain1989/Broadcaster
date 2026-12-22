// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Guide import that leaves the application database usable meanwhile.
//!
//! Reading and validating a large guide takes many seconds. It happens in a
//! separate private SQLite file. The application database is then changed in one
//! short transaction, which writes only the entries that differ. A failure at
//! any point keeps the previous guide.
use super::{
    ingest::{database_and_wal_bytes, import_xmltv_guarded, storage_error, ImportChecks},
    limits,
    model::{EpgError, LimitKind},
    xmltv::StreamedRows,
};
use crate::streams::storage::{MIGRATION_001, MIGRATION_002};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::{fs, io::BufRead, path::Path, sync::atomic::Ordering, time::Instant};

/// SQLite locks out readers as soon as changed pages no longer fit in its
/// cache. This is an upper bound: the cache only grows with the changes.
const PUBLISH_CACHE_KIB: i64 = 256 * 1024;

/// The limits of the whole import. They also apply while the application
/// database is changed, not only while the guide is read.
struct Budget {
    deadline: Instant,
    database_bytes: u64,
}
impl Budget {
    fn starting_now() -> Self {
        Self {
            deadline: Instant::now() + limits::IMPORT_DEADLINE,
            database_bytes: limits::DATABASE_AND_WAL_BYTES,
        }
    }

    /// `growth` is what a commit can still add to the files.
    fn check(
        &self,
        database: &str,
        growth: u64,
        checks: &ImportChecks<'_>,
    ) -> Result<(), EpgError> {
        if checks.cancelled.load(Ordering::Acquire) {
            return Err(EpgError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(EpgError::Capacity(LimitKind::Duration));
        }
        if database_and_wal_bytes(database).saturating_add(growth) > self.database_bytes {
            return Err(EpgError::Capacity(LimitKind::Database));
        }
        if checks.headroom.is_some_and(|guard| !guard.active()) {
            return Err(EpgError::DiskFull);
        }
        Ok(())
    }
}

/// `prepared` must name a new file in the private database directory. The caller
/// removes it, also after a crash.
#[expect(
    clippy::too_many_arguments,
    reason = "same validated import context as the direct importer"
)]
pub(super) fn import_xmltv_staged<R: BufRead>(
    conn: &mut Connection,
    prepared: &Path,
    input: R,
    source_id: &str,
    retrieved_utc: i64,
    expected_revision: i64,
    gzip: bool,
    checks: ImportChecks<'_>,
) -> Result<StreamedRows, EpgError> {
    let budget = Budget::starting_now();
    let last_success = authorize(conn, source_id, retrieved_utc, expected_revision)?;
    let mut stage = create_stage(prepared, source_id, expected_revision, last_success)?;
    let rows = import_xmltv_guarded(
        &mut stage,
        input,
        source_id,
        retrieved_utc,
        expected_revision,
        gzip,
        ImportChecks {
            cancelled: checks.cancelled,
            headroom: checks.headroom,
        },
    )?;
    stage.close().map_err(|(_, error)| storage_error(error))?;
    publish(
        conn,
        prepared,
        source_id,
        retrieved_utc,
        expected_revision,
        &checks,
        &budget,
    )?;
    Ok(rows)
}

/// The source must still be the one whose guide was requested.
fn authorize(
    conn: &Connection,
    source_id: &str,
    retrieved_utc: i64,
    expected_revision: i64,
) -> Result<Option<i64>, EpgError> {
    let (enabled, last_success, revision): (bool, Option<i64>, i64) = conn
        .query_row(
            "SELECT enabled,last_success_at,updated_at FROM epg_sources WHERE id=?1",
            [source_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(storage_error)?
        .ok_or(EpgError::Unavailable)?;
    if !enabled {
        return Err(EpgError::Unavailable);
    }
    if revision != expected_revision || last_success.is_some_and(|last| retrieved_utc < last) {
        return Err(EpgError::InvalidInput);
    }
    Ok(last_success)
}

fn create_stage(
    path: &Path,
    source_id: &str,
    revision: i64,
    last_success: Option<i64>,
) -> Result<Connection, EpgError> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::StorageFull => EpgError::DiskFull,
        std::io::ErrorKind::PermissionDenied => EpgError::StoragePermission,
        _ => EpgError::Storage,
    })?;
    let stage = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(storage_error)?;
    // The file is worthless after a crash, so it needs neither syncs nor a
    // journal on disk. The import still runs in one transaction.
    stage
        .execute_batch("PRAGMA journal_mode=MEMORY; PRAGMA synchronous=OFF;")
        .map_err(storage_error)?;
    for migration in [MIGRATION_001, MIGRATION_002] {
        stage.execute_batch(migration).map_err(storage_error)?;
    }
    // No private address is copied.
    stage
        .execute(
            "INSERT INTO epg_sources
             (id,name,origin_kind,origin_locator,created_at,updated_at,last_success_at)
             VALUES (?1,'stage','local_file','/stage',?2,?2,?3)",
            params![source_id, revision, last_success],
        )
        .map_err(storage_error)?;
    Ok(stage)
}

fn publish(
    conn: &mut Connection,
    prepared: &Path,
    source_id: &str,
    retrieved_utc: i64,
    expected_revision: i64,
    checks: &ImportChecks<'_>,
    budget: &Budget,
) -> Result<(), EpgError> {
    let path = prepared.to_str().ok_or(EpgError::Storage)?;
    let previous_cache: i64 = conn
        .query_row("PRAGMA main.cache_size", [], |r| r.get(0))
        .map_err(storage_error)?;
    conn.execute("ATTACH DATABASE ?1 AS stage", [path])
        .map_err(storage_error)?;
    let result = publish_attached(
        conn,
        source_id,
        retrieved_utc,
        expected_revision,
        checks,
        budget,
    );
    // The change is already committed or rolled back. Neither statement can
    // turn a saved guide into a failure.
    let _ = conn.execute_batch(&format!(
        "PRAGMA main.cache_size={previous_cache}; DETACH DATABASE stage;"
    ));
    result
}

fn publish_attached(
    conn: &mut Connection,
    source_id: &str,
    retrieved_utc: i64,
    expected_revision: i64,
    checks: &ImportChecks<'_>,
    budget: &Budget,
) -> Result<(), EpgError> {
    let database: String = conn
        .query_row(
            "SELECT file FROM pragma_database_list WHERE name='main'",
            [],
            |r| r.get(0),
        )
        .map_err(storage_error)?;
    let within_budget = || budget.check(&database, 0, checks);
    within_budget()?;
    conn.execute_batch(&format!(
        "PRAGMA stage.synchronous=OFF; PRAGMA main.cache_size=-{PUBLISH_CACHE_KIB};
         CREATE TABLE stage.removed (id INTEGER PRIMARY KEY);
         CREATE TABLE stage.added (id INTEGER PRIMARY KEY);"
    ))
    .map_err(storage_error)?;
    // Compare before taking the write lock. Only one import runs at a time and
    // every other change of a guide also changes the source revision, which the
    // transaction below checks again.
    conn.execute(
        "INSERT INTO stage.removed SELECT p.rowid
         FROM main.epg_programmes p LEFT JOIN stage.epg_programmes n
           ON n.source_id=p.source_id AND n.channel_id=p.channel_id
          AND n.start_utc=p.start_utc AND n.stop_utc=p.stop_utc AND n.title=p.title
         WHERE p.source_id=?1 AND (n.title IS NULL
           OR n.subtitle IS NOT p.subtitle OR n.description IS NOT p.description)",
        [source_id],
    )
    .map_err(storage_error)?;
    conn.execute(
        "INSERT INTO stage.added SELECT n.rowid
         FROM stage.epg_programmes n LEFT JOIN main.epg_programmes p
           ON p.source_id=n.source_id AND p.channel_id=n.channel_id
          AND p.start_utc=n.start_utc AND p.stop_utc=n.stop_utc AND p.title=n.title
         WHERE n.source_id=?1 AND (p.title IS NULL
           OR n.subtitle IS NOT p.subtitle OR n.description IS NOT p.description)",
        [source_id],
    )
    .map_err(storage_error)?;
    within_budget()?;

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(storage_error)?;
    authorize(&tx, source_id, retrieved_utc, expected_revision)?;
    // Inserting in the order of the indexes halves the time under the lock.
    for statement in [
        "DELETE FROM main.epg_programmes
         WHERE source_id=?1 AND rowid IN (SELECT id FROM stage.removed)",
        "DELETE FROM main.epg_channels WHERE source_id=?1 AND channel_id NOT IN
         (SELECT channel_id FROM stage.epg_channels WHERE source_id=?1)",
        "INSERT INTO main.epg_channels(source_id,channel_id,display_name)
         SELECT source_id,channel_id,display_name FROM stage.epg_channels WHERE source_id=?1
         ON CONFLICT(source_id,channel_id) DO UPDATE SET display_name=excluded.display_name
         WHERE display_name IS NOT excluded.display_name",
        "INSERT INTO main.epg_programmes
         (source_id,channel_id,start_utc,stop_utc,title,subtitle,description)
         SELECT source_id,channel_id,start_utc,stop_utc,title,subtitle,description
         FROM stage.epg_programmes
         WHERE source_id=?1 AND rowid IN (SELECT id FROM stage.added)
         ORDER BY source_id,channel_id,start_utc,stop_utc,title",
    ] {
        tx.execute(statement, [source_id]).map_err(storage_error)?;
        within_budget()?;
    }
    tx.execute(
        "UPDATE main.epg_sources SET last_success_at=?1,last_attempt_at=?1,
         last_error_code=NULL,updated_at=MAX(updated_at+1,?1) WHERE id=?2",
        params![retrieved_utc, source_id],
    )
    .map_err(storage_error)?;
    move_free_pages(&tx, &within_budget)?;
    // Write the changes to the database or to its WAL now. Then the final check
    // knows what the commit will leave behind, and can still undo all of it. The
    // deadline ends here as well: a commit that has started is not interrupted.
    tx.cache_flush().map_err(storage_error)?;
    budget.check(&database, commit_growth(&tx, &database)?, checks)?;
    tx.commit().map_err(storage_error)
}

/// With full auto-vacuum, the commit moves pages from the end of the database into
/// the free ones and writes all of them to the WAL. Doing the same work here lets
/// the final check see it. The commit then has nothing left to move, and the
/// setting of the database stays as it is.
fn move_free_pages(
    conn: &Connection,
    within_budget: &impl Fn() -> Result<(), EpgError>,
) -> Result<(), EpgError> {
    const FULL: i64 = 1;
    let auto_vacuum: i64 = conn
        .query_row("PRAGMA main.auto_vacuum", [], |r| r.get(0))
        .map_err(storage_error)?;
    if auto_vacuum != FULL {
        return Ok(());
    }
    let mut statement = conn
        .prepare("PRAGMA main.incremental_vacuum")
        .map_err(storage_error)?;
    let mut moved = statement.query([]).map_err(storage_error)?;
    let mut pages = 0_u32;
    while moved.next().map_err(storage_error)?.is_some() {
        pages = pages.wrapping_add(1);
        if pages.is_multiple_of(4096) {
            within_budget()?;
        }
    }
    drop(moved);
    drop(statement);
    let free: i64 = conn
        .query_row("PRAGMA main.freelist_count", [], |r| r.get(0))
        .map_err(storage_error)?;
    if free != 0 {
        return Err(EpgError::Storage);
    }
    within_budget()
}

/// The most that the commit can add to the database and its WAL after all other
/// changed pages have been written.
fn commit_growth(conn: &Connection, database: &str) -> Result<u64, EpgError> {
    let (pages, page_size): (i64, i64) = conn
        .query_row(
            "SELECT page_count,page_size FROM pragma_page_count('main'),pragma_page_size('main')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(storage_error)?;
    let journal: String = conn
        .query_row("PRAGMA main.journal_mode", [], |r| r.get(0))
        .map_err(storage_error)?;
    let page_size = u64::try_from(page_size).map_err(|_| EpgError::Storage)?;
    let content = u64::try_from(pages)
        .map_err(|_| EpgError::Storage)?
        .saturating_mul(page_size);
    // The database file grows to its full content, in WAL mode through the
    // checkpoint after the commit, which does not shorten the WAL.
    let file = fs::metadata(database).map_or(0, |file| file.len());
    let mut growth = content.saturating_sub(file);
    if journal == "wal" {
        // The first page is in use during the whole transaction, so the flush
        // leaves it out. The commit adds it, and repeats it until the end of the
        // disk sector, which SQLite limits to 64 KiB. Each frame has a header.
        growth = growth.saturating_add(2 * (page_size + 24) + 64 * 1024);
    }
    Ok(growth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{epg::ingest::import_xmltv, streams::storage::Storage};
    use std::{
        fmt::Write as _,
        io::{BufReader, Cursor, Read},
        path::PathBuf,
        sync::atomic::AtomicBool,
        time::{Duration, Instant},
    };

    struct Fixture {
        dir: PathBuf,
        store: Storage,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("epg-staged-{}", uuid::Uuid::new_v4()));
            let store = Storage::at(dir.join("db.sqlite3"));
            store.initialize().unwrap();
            store
                .connect()
                .unwrap()
                .execute_batch(
                    "INSERT INTO epg_sources
                     (id,name,origin_kind,origin_locator,created_at,updated_at) VALUES
                     ('source','Fabricated','local_file','/synthetic',1,1),
                     ('other','Other','local_file','/other',1,1);
                     INSERT INTO epg_channels VALUES ('other','x','X');
                     INSERT INTO epg_programmes VALUES ('other','x',10,20,'Kept',NULL,NULL);",
                )
                .unwrap();
            Self { dir, store }
        }

        fn import(&self, input: impl Read, time: i64) -> Result<StreamedRows, EpgError> {
            let prepared = self.dir.join(format!("{}.part", uuid::Uuid::new_v4()));
            let revision = if time == 1 { 1 } else { time };
            let result = import_xmltv_staged(
                &mut self.store.connect().unwrap(),
                &prepared,
                BufReader::new(input),
                "source",
                time,
                revision,
                false,
                ImportChecks {
                    cancelled: &AtomicBool::new(false),
                    headroom: None,
                },
            );
            let _ = fs::remove_file(prepared);
            result
        }

        fn rows(&self) -> Vec<(String, String, i64, String, Option<String>, String)> {
            contents(&self.store.connect().unwrap())
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn contents(conn: &Connection) -> Vec<(String, String, i64, String, Option<String>, String)> {
        conn.prepare(
            "SELECT p.source_id,p.channel_id,p.start_utc,p.title,p.description,c.display_name
             FROM epg_programmes p JOIN epg_channels c USING(source_id,channel_id)
             ORDER BY 1,2,3,4",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    /// `entries` are channel, day of January 2030, title and description.
    fn guide(channels: &[(&str, &str)], entries: &[(&str, u32, &str, &str)]) -> String {
        let mut xml = String::from("<tv>");
        for (id, name) in channels {
            write!(
                xml,
                "<channel id='{id}'><display-name>{name}</display-name></channel>"
            )
            .unwrap();
        }
        for (channel, day, title, description) in entries {
            write!(
                xml,
                "<programme channel='{channel}' start='203001{day:02}000000 +0000' \
                 stop='203001{day:02}010000 +0000'><title>{title}</title>\
                 <desc>{description}</desc></programme>"
            )
            .unwrap();
        }
        xml.push_str("</tv>");
        xml
    }

    /// Runs a check while the import has consumed half of the guide.
    struct Halfway<F: FnMut()> {
        bytes: Cursor<Vec<u8>>,
        check: Option<F>,
    }
    impl<F: FnMut()> Read for Halfway<F> {
        fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
            if self.bytes.position() * 2 > self.bytes.get_ref().len() as u64 {
                if let Some(mut check) = self.check.take() {
                    check();
                }
            }
            self.bytes.read(output)
        }
    }

    #[test]
    fn the_database_stays_usable_while_a_guide_is_read() {
        let fixture = Fixture::new();
        let entries: Vec<_> = (0..20_000)
            .map(|i| ("c", 1 + i % 28, format!("Title {i}"), "D".repeat(200)))
            .collect();
        let entries: Vec<_> = entries
            .iter()
            .map(|(channel, day, title, text)| (*channel, *day, title.as_str(), text.as_str()))
            .collect();
        let other = fixture.store.connect().unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        let mut checked = false;
        fixture
            .import(
                Halfway {
                    bytes: Cursor::new(guide(&[("c", "C")], &entries).into_bytes()),
                    check: Some(|| {
                        other
                            .execute("UPDATE iptv_view_preferences SET favourites_only=1", [])
                            .expect("a write during the import");
                        let _: i64 = other
                            .query_row("SELECT count(*) FROM iptv_channels", [], |r| r.get(0))
                            .expect("a read during the import");
                        checked = true;
                    }),
                },
                1,
            )
            .unwrap();
        assert!(checked);
        assert_eq!(fixture.rows().len(), 20_001);
        assert!(fixture.store.favourites_only().unwrap());
    }

    #[test]
    fn a_refresh_gives_the_same_guide_as_a_complete_replacement() {
        let fixture = Fixture::new();
        let first = guide(
            &[("a", "A"), ("b", "B"), ("gone", "Gone")],
            &[
                ("a", 1, "Same", "text"),
                ("a", 2, "New text", "old"),
                ("a", 3, "Removed", "text"),
                ("b", 1, "Same", "text"),
                ("gone", 1, "Gone", "text"),
            ],
        );
        let second = guide(
            &[("a", "A renamed"), ("b", "B"), ("new", "New")],
            &[
                ("a", 1, "Same", "text"),
                ("a", 2, "New text", "new"),
                ("a", 4, "Added", "text"),
                ("b", 1, "Same", "text"),
                ("new", 1, "New", "text"),
            ],
        );
        let direct = Fixture::new();
        for (time, xml) in [(1, &first), (2, &second)] {
            let staged_rows = fixture.import(xml.as_bytes(), time).unwrap();
            let direct_rows = import_xmltv(
                &mut direct.store.connect().unwrap(),
                xml.as_bytes(),
                "source",
                time,
                time,
                false,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(staged_rows, direct_rows);
            assert_eq!(fixture.rows(), direct.rows());
        }
        let conn = fixture.store.connect().unwrap();
        let channels: i64 = conn
            .query_row("SELECT count(*) FROM epg_channels", [], |r| r.get(0))
            .unwrap();
        assert_eq!(channels, 4);
        let state: (i64, i64, i64) = conn
            .query_row(
                "SELECT last_success_at,last_attempt_at,updated_at FROM epg_sources
                 WHERE id='source'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(state, (2, 2, 3));
        let broken: Option<String> = conn
            .query_row("PRAGMA foreign_key_check", [], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(broken, None);
    }

    #[test]
    fn a_failed_import_or_a_changed_source_keeps_the_previous_guide() {
        let fixture = Fixture::new();
        let first = guide(&[("a", "A")], &[("a", 1, "First", "text")]);
        fixture.import(first.as_bytes(), 1).unwrap();
        let before = fixture.rows();

        let next = guide(&[("a", "A")], &[("a", 2, "Second", "text")]);
        let broken = next.replace("</tv>", "<broken></tv>");
        assert_eq!(
            fixture.import(broken.as_bytes(), 2),
            Err(EpgError::InvalidInput)
        );
        assert_eq!(fixture.rows(), before);

        // The user disables or edits the source while its guide is being read.
        for (change, error) in [
            ("updated_at=99", EpgError::InvalidInput),
            ("updated_at=2,enabled=0", EpgError::Unavailable),
        ] {
            let other = fixture.store.connect().unwrap();
            let result = fixture.import(
                Halfway {
                    bytes: Cursor::new(next.clone().into_bytes()),
                    check: Some(|| {
                        other
                            .execute(
                                &format!("UPDATE epg_sources SET {change} WHERE id='source'"),
                                [],
                            )
                            .unwrap();
                    }),
                },
                2,
            );
            assert_eq!(result, Err(error));
            assert_eq!(fixture.rows(), before);
            other
                .execute(
                    "UPDATE epg_sources SET updated_at=2,enabled=1 WHERE id='source'",
                    [],
                )
                .unwrap();
        }
        fixture.import(next.as_bytes(), 2).unwrap();
        assert_eq!(fixture.rows()[1].3, "Second");
    }

    #[test]
    fn a_cancelled_import_keeps_the_previous_guide() {
        let fixture = Fixture::new();
        let first = guide(&[("a", "A")], &[("a", 1, "First", "text")]);
        fixture.import(first.as_bytes(), 1).unwrap();
        let before = fixture.rows();
        let cancelled = AtomicBool::new(false);
        let next = guide(&[("a", "A")], &[("a", 2, "Second", "text")]);
        let result = import_xmltv_staged(
            &mut fixture.store.connect().unwrap(),
            &fixture.dir.join("cancelled.part"),
            BufReader::new(Halfway {
                bytes: Cursor::new(next.into_bytes()),
                check: Some(|| cancelled.store(true, Ordering::Release)),
            }),
            "source",
            2,
            2,
            false,
            ImportChecks {
                cancelled: &cancelled,
                headroom: None,
            },
        );
        assert_eq!(result, Err(EpgError::Cancelled));
        assert_eq!(fixture.rows(), before);
    }

    /// Publishes a prepared guide with 2,000 programmes under other limits.
    fn publish_with(
        fixture: &Fixture,
        conn: &mut Connection,
        budget: &Budget,
    ) -> Result<(), EpgError> {
        let titles: Vec<_> = (0..2000).map(|i| format!("Title {i}")).collect();
        let entries: Vec<_> = titles
            .iter()
            .map(|title| ("a", 2, title.as_str(), "text"))
            .collect();
        let prepared = fixture.dir.join(format!("{}.part", uuid::Uuid::new_v4()));
        let mut stage = create_stage(&prepared, "source", 2, Some(1)).unwrap();
        import_xmltv(
            &mut stage,
            guide(&[("a", "A")], &entries).as_bytes(),
            "source",
            2,
            2,
            false,
            &AtomicBool::new(false),
        )
        .unwrap();
        drop(stage);
        let checks = ImportChecks {
            cancelled: &AtomicBool::new(false),
            headroom: None,
        };
        let result = publish(conn, &prepared, "source", 2, 2, &checks, budget);
        let _ = fs::remove_file(prepared);
        result
    }

    #[test]
    fn saving_a_guide_respects_the_limits_of_the_import() {
        for journal_mode in ["delete", "wal"] {
            let fixture = Fixture::new();
            let first = guide(&[("a", "A")], &[("a", 1, "First", "text")]);
            fixture.import(first.as_bytes(), 1).unwrap();
            let before = fixture.rows();
            let mut conn = fixture.store.connect().unwrap();
            let mode: String = conn
                .query_row(&format!("PRAGMA journal_mode={journal_mode}"), [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(mode, journal_mode);
            conn.query_row("PRAGMA wal_autocheckpoint=0", [], |_| Ok(()))
                .unwrap();
            let database = fixture.store.database_path().to_str().unwrap().to_owned();
            let used = database_and_wal_bytes(&database);

            let late = Budget {
                deadline: Instant::now(),
                ..Budget::starting_now()
            };
            assert_eq!(
                publish_with(&fixture, &mut conn, &late),
                Err(EpgError::Capacity(LimitKind::Duration))
            );
            // Too large before the change, and only because of the change.
            for database_bytes in [used - 1, used + 50_000] {
                let small = Budget {
                    database_bytes,
                    ..Budget::starting_now()
                };
                assert_eq!(
                    publish_with(&fixture, &mut conn, &small),
                    Err(EpgError::Capacity(LimitKind::Database)),
                    "{journal_mode}"
                );
                assert_eq!(fixture.rows(), before);
            }
            // Bytes that only the WAL holds count as well.
            if journal_mode == "wal" {
                conn.execute_batch(
                    "CREATE TABLE filler(x); INSERT INTO filler VALUES (zeroblob(1000000));
                     DROP TABLE filler;",
                )
                .unwrap();
                let main = fs::metadata(&database).unwrap().len();
                let small = Budget {
                    database_bytes: main + 500_000,
                    ..Budget::starting_now()
                };
                assert_eq!(
                    publish_with(&fixture, &mut conn, &small),
                    Err(EpgError::Capacity(LimitKind::Database))
                );
                assert_eq!(fixture.rows(), before);
            }
            let intact: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(intact, "ok");
        }
    }

    /// The files must respect the limit after the commit, not only before it.
    #[test]
    fn a_saved_guide_never_exceeds_the_size_limit() {
        for (journal_mode, checkpoint) in [("delete", 0), ("wal", 0), ("wal", 1), ("wal", 1000)] {
            let publish_within = |limit: Option<u64>| {
                let fixture = Fixture::new();
                let first = guide(&[("a", "A")], &[("a", 1, "First", "text")]);
                fixture.import(first.as_bytes(), 1).unwrap();
                let before = fixture.rows();
                let mut conn = fixture.store.connect().unwrap();
                for pragma in [
                    format!("PRAGMA journal_mode={journal_mode}"),
                    format!("PRAGMA wal_autocheckpoint={checkpoint}"),
                ] {
                    conn.query_row(&pragma, [], |_| Ok(())).unwrap();
                }
                let mut budget = Budget::starting_now();
                if let Some(limit) = limit {
                    budget.database_bytes = limit;
                }
                let result = publish_with(&fixture, &mut conn, &budget);
                let size = database_and_wal_bytes(fixture.store.database_path().to_str().unwrap());
                if result.is_err() {
                    assert_eq!(result, Err(EpgError::Capacity(LimitKind::Database)));
                    assert_eq!(fixture.rows(), before);
                }
                (result.is_ok(), size)
            };
            let (saved, size) = publish_within(None);
            assert!(saved);
            // The last bytes before the needed size are where the flushed files
            // still fit and the committed ones do not.
            for missing in [1, 32, 4096, 4120, 4121, 8240] {
                assert!(
                    !publish_within(Some(size - missing)).0,
                    "{journal_mode} {checkpoint} {missing}"
                );
            }
            // Room for the reserve, and for a WAL that is copied into the
            // database only later.
            let limit = 2 * size + 80_000;
            let (saved, size) = publish_within(Some(limit));
            assert!(saved && size <= limit, "{journal_mode} {checkpoint}");
        }
    }

    /// With full auto-vacuum, a guide that becomes smaller moves many pages.
    #[test]
    fn a_saved_guide_respects_the_size_limit_with_auto_vacuum() {
        let check = |auto_vacuum: i64, journal_mode: &str| {
            let publish_within = |limit: Option<u64>| {
                let fixture = Fixture::new();
                let first = guide(&[("a", "A")], &[("a", 1, "First", "text")]);
                fixture.import(first.as_bytes(), 1).unwrap();
                let mut conn = fixture.store.connect().unwrap();
                conn.execute_batch(&format!(
                    "PRAGMA auto_vacuum={auto_vacuum}; VACUUM;
                     PRAGMA secure_delete=OFF; PRAGMA wal_autocheckpoint=0;"
                ))
                .unwrap();
                // The pages of the other source come last.
                for (source, channel) in [("source", "a"), ("other", "x")] {
                    conn.execute(
                        "WITH RECURSIVE n(i) AS (SELECT 100 UNION ALL SELECT i+1 FROM n WHERE i<700)
                         INSERT INTO epg_programmes
                         SELECT ?1,?2,i*10,i*10+5,'Long '||i,NULL,printf('%.2048c','x') FROM n",
                        [source, channel],
                    )
                    .unwrap();
                }
                conn.query_row(&format!("PRAGMA journal_mode={journal_mode}"), [], |_| {
                    Ok(())
                })
                .unwrap();
                let before = fixture.rows();
                let database = fixture.store.database_path().to_str().unwrap().to_owned();
                let size_before = database_and_wal_bytes(&database);
                let mut budget = Budget::starting_now();
                if let Some(limit) = limit {
                    budget.database_bytes = limit;
                }
                let result = publish_with(&fixture, &mut conn, &budget);
                let size = database_and_wal_bytes(&database);
                if result.is_err() {
                    assert_eq!(result, Err(EpgError::Capacity(LimitKind::Database)));
                    assert_eq!(fixture.rows(), before);
                }
                let state: (i64, String) = conn
                    .query_row(
                        "SELECT (SELECT auto_vacuum FROM pragma_auto_vacuum('main')),
                         (SELECT integrity_check FROM pragma_integrity_check)",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .unwrap();
                assert_eq!(state, (auto_vacuum, "ok".to_owned()));
                (result.is_ok(), size_before, size)
            };
            // A database without a WAL may be smaller afterwards, but the limit
            // also applies to the size before.
            let (saved, before, after) = publish_within(None);
            assert!(saved);
            let needed = before.max(after);
            let mut outcomes = [0, 0];
            for eighth in 0..=10 {
                let limit = needed / 8 * eighth + 80_000;
                let (saved, _, size) = publish_within(Some(limit));
                assert!(
                    !saved || size <= limit,
                    "{auto_vacuum} {journal_mode}: {size} of {limit}"
                );
                outcomes[usize::from(saved)] += 1;
            }
            assert!(outcomes[0] > 0 && outcomes[1] > 0, "{outcomes:?}");
        };
        std::thread::scope(|scope| {
            for (auto_vacuum, journal_mode) in [
                (1, "wal"),
                (1, "delete"),
                (2, "wal"),
                (2, "delete"),
                (0, "wal"),
            ] {
                scope.spawn(move || check(auto_vacuum, journal_mode));
            }
        });
    }

    #[test]
    fn a_full_disk_while_saving_keeps_the_previous_guide() {
        let fixture = Fixture::new();
        let first = guide(&[("a", "A")], &[("a", 1, "First", "text")]);
        fixture.import(first.as_bytes(), 1).unwrap();
        let before = fixture.rows();
        let titles: Vec<_> = (0..2000).map(|i| format!("Title {i}")).collect();
        let entries: Vec<_> = titles
            .iter()
            .map(|t| ("a", 2, t.as_str(), "text"))
            .collect();
        let mut conn = fixture.store.connect().unwrap();
        let pages: i64 = conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        conn.query_row(&format!("PRAGMA max_page_count={}", pages + 8), [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap();
        let result = import_xmltv_staged(
            &mut conn,
            &fixture.dir.join("full.part"),
            guide(&[("a", "A")], &entries).as_bytes(),
            "source",
            2,
            2,
            false,
            ImportChecks {
                cancelled: &AtomicBool::new(false),
                headroom: None,
            },
        );
        assert_eq!(result, Err(EpgError::DiskFull));
        assert_eq!(fixture.rows(), before);
    }

    /// Measures how long other connections are locked out by a large guide.
    #[test]
    #[ignore = "opt-in timing measurement"]
    fn lock_time_of_a_large_guide() {
        let fixture = Fixture::new();
        let count = 300_000;
        let make = |offset: usize| {
            let mut xml = String::from("<tv>");
            for c in 0..500 {
                write!(
                    xml,
                    "<channel id='c{c}'><display-name>C{c}</display-name></channel>"
                )
                .unwrap();
            }
            for i in 0..count {
                let hour = i / 500;
                write!(
                    xml,
                    "<programme channel='c{}' start='2030{:02}{:02}{:02}0000 +0000' \
                     stop='2030{:02}{:02}{:02}5900 +0000'><title>Title {}</title>\
                     <desc>{}</desc></programme>",
                    i % 500,
                    1 + hour / 672,
                    1 + hour / 24 % 28,
                    hour % 24,
                    1 + hour / 672,
                    1 + hour / 24 % 28,
                    hour % 24,
                    i + if i % 5 == 0 { offset } else { 0 },
                    "description text ".repeat(12)
                )
                .unwrap();
            }
            xml.push_str("</tv>");
            xml
        };
        for time in 1..=3 {
            let xml = make(if time == 3 { count } else { 0 });
            let finished = AtomicBool::new(false);
            std::thread::scope(|scope| {
                let probe = |sql: &'static str| {
                    let store = &fixture.store;
                    let finished = &finished;
                    move || {
                        let conn = store.connect().unwrap();
                        conn.busy_timeout(Duration::from_secs(60)).unwrap();
                        let mut longest = Duration::ZERO;
                        while !finished.load(Ordering::Acquire) {
                            let start = Instant::now();
                            conn.execute_batch(sql).unwrap();
                            longest = longest.max(start.elapsed());
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        longest
                    }
                };
                let reader = scope.spawn(probe("SELECT * FROM iptv_view_preferences"));
                let writer = scope.spawn(probe(
                    "UPDATE iptv_view_preferences SET favourites_only=1-favourites_only",
                ));
                let start = Instant::now();
                fixture.import(xml.as_bytes(), time).unwrap();
                let total = start.elapsed();
                finished.store(true, Ordering::Release);
                println!(
                    "import {time}: total {total:?}, longest read {:?}, longest write {:?}",
                    reader.join().unwrap(),
                    writer.join().unwrap()
                );
            });
        }
    }
}
