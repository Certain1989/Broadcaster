// SPDX-FileCopyrightText: 2026 Broadcaster contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Opt-in, fabricated XMLTV capacity diagnostics; never downloads provider data.
//! The timings exercise the real parser and SQLite cache implementation.
//! Run only in the dedicated, bounded capacity CI workflow.
use super::{
    cache::{read_guide_window, replace_guide_snapshot},
    ingest::{enable_o01_measurement, import_xmltv, take_o01_observation, ImportChecks},
    model::{EpgError, GuideChannel, GuideSnapshot, Programme},
    staged::import_xmltv_staged,
    xmltv::{decode_xmltv, ParseLimits},
};
use flate2::{write::GzEncoder, Compression};
use rusqlite::Connection;
use std::{
    fs::{self, File},
    io::{BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

fn test_directory(scenario: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "broadcaster-epg-capacity-{scenario}-{}",
        std::process::id()
    ));
    fs::create_dir(&path).expect("create isolated capacity test directory");
    path
}

fn fixture<W: Write>(out: &mut W, channels: usize, programmes: usize) {
    out.write_all(b"<tv>\n").unwrap();
    for channel in 0..channels {
        write!(
            out,
            "                <channel id='c{channel:05}'><display-name>Channel {channel}</display-name></channel>"
        )
        .unwrap();
    }
    for index in 0..programmes {
        let channel = index % channels;
        let slot = index / channels;
        let day = 24 + slot / 24;
        let hour = slot % 24;
        let end_day = 24 + (slot + 1) / 24;
        let end_hour = (slot + 1) % 24;
        assert!(end_day <= 31, "fixture exceeds October calendar range");
        // Reproducible per-programme variation limits unrealistic gzip ratios.
        let mut state = (index as u64)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .wrapping_add(17);
        let mut token = String::with_capacity(32);
        for _ in 0..32 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            token.push(char::from(b"0123456789abcdef"[(state & 15) as usize]));
        }
        write!(
            out,
            "                <programme channel='c{channel:05}' start='202610{day:02}{hour:02}0000 +0000' stop='202610{end_day:02}{end_hour:02}0000 +0000'><title>Show {index:07} {token}</title><desc>Sample {token} {token}</desc></programme>"
        )
        .unwrap();
    }
    out.write_all(b"</tv>").unwrap();
}

fn write_gzip_fixture(path: &Path, channels: usize, programmes: usize) {
    let file = File::create(path).expect("create generated XMLTV fixture");
    let mut writer = GzEncoder::new(BufWriter::new(file), Compression::fast());
    fixture(&mut writer, channels, programmes);
    let mut inner = writer.finish().expect("finish generated gzip fixture");
    inner.flush().expect("flush generated gzip fixture");
}

fn file_bytes(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn peak_rss_kib() -> Option<u64> {
    let content = fs::read_to_string("/proc/self/status").ok()?;
    content.lines().find_map(|line| {
        line.strip_prefix("VmHWM:")?
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    })
}

fn disk_db(dir: &Path) -> Connection {
    let conn = Connection::open(dir.join("cache.sqlite3")).unwrap();
    conn.execute_batch(crate::streams::storage::MIGRATION_001)
        .unwrap();
    conn.execute_batch(crate::streams::storage::MIGRATION_002)
        .unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    conn.execute(
        "INSERT INTO epg_sources (id,name,origin_kind,origin_locator,created_at,updated_at) VALUES ('fixture','Synthetic guide','local_file','/fixture',1,1)",
        [],
    )
    .unwrap();
    // SQLite connection remains private to this deterministic temporary directory.
    conn
}

fn report(scenario: &str, stage: &str, elapsed_ms: u128, dir: &Path) {
    let db = dir.join("cache.sqlite3");
    let wal = dir.join("cache.sqlite3-wal");
    let shm = dir.join("cache.sqlite3-shm");
    println!(
        "EPG_CAPACITY scenario={scenario} stage={stage} elapsed_ms={elapsed_ms} peak_rss_kib={:?} db_bytes={} wal_bytes={} shm_bytes={}",
        peak_rss_kib(),
        file_bytes(&db),
        file_bytes(&wal),
        file_bytes(&shm)
    );
}

#[test]
#[ignore = "opt-in capacity benchmark; CI job only"]
fn epg_capacity_de_synthetic() {
    const CHANNELS: usize = 2_000;
    const PROGRAMMES: usize = 100_000;
    let dir = test_directory("de");
    let path = dir.join("fixture.xml.gz");
    let start = Instant::now();
    write_gzip_fixture(&path, CHANNELS, PROGRAMMES);
    let wire_bytes = file_bytes(&path);
    println!(
        "EPG_CAPACITY scenario=de fixture_channels={CHANNELS} fixture_programmes={PROGRAMMES} gzip_bytes={wire_bytes} generator_ms={}",
        start.elapsed().as_millis()
    );
    let cancelled = AtomicBool::new(false);
    let now = Instant::now();
    let snapshot = decode_xmltv(
        BufReader::new(File::open(&path).unwrap()),
        "fixture",
        0,
        true,
        ParseLimits::default(),
        &cancelled,
    )
    .expect("DE-sized compressed fixture should be supported by the baseline parser");
    assert_eq!(snapshot.channels.len(), CHANNELS);
    assert_eq!(snapshot.programmes.len(), PROGRAMMES);
    report("de", "parsed", now.elapsed().as_millis(), &dir);

    let mut conn = disk_db(&dir);
    let now = Instant::now();
    replace_guide_snapshot(&mut conn, &snapshot, &cancelled).unwrap();
    let actual: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM epg_programmes WHERE source_id='fixture'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(actual, PROGRAMMES as i64);
    report("de", "sqlite_committed", now.elapsed().as_millis(), &dir);
    drop(conn);
    drop(snapshot);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
#[ignore = "opt-in capacity benchmark; CI job only"]
fn epg_capacity_us_baseline_rejection() {
    const CHANNELS: usize = 12_511;
    const PROGRAMMES: usize = 1_158_755;
    let dir = test_directory("us");
    let path = dir.join("fixture.xml.gz");
    let start = Instant::now();
    write_gzip_fixture(&path, CHANNELS, PROGRAMMES);
    println!(
        "EPG_CAPACITY scenario=us fixture_channels={CHANNELS} fixture_programmes={PROGRAMMES} gzip_bytes={} generator_ms={}",
        file_bytes(&path),
        start.elapsed().as_millis()
    );

    let mut conn = disk_db(&dir);
    let cancelled = AtomicBool::new(false);
    let old = GuideSnapshot {
        source_id: "fixture".into(),
        channels: vec![GuideChannel {
            source_id: "fixture".into(),
            channel_id: "old".into(),
            display_name: "Old channel".into(),
        }],
        programmes: vec![Programme {
            source_id: "fixture".into(),
            channel_id: "old".into(),
            start_utc: 0,
            stop_utc: 3600,
            title: "Previous guide".into(),
            subtitle: None,
            description: None,
        }],
        retrieved_utc: 0,
    };
    replace_guide_snapshot(&mut conn, &old, &cancelled).unwrap();
    let now = Instant::now();
    let outcome = decode_xmltv(
        BufReader::new(File::open(&path).unwrap()),
        "fixture",
        1,
        true,
        ParseLimits::default(),
        &cancelled,
    );
    assert_eq!(outcome.unwrap_err(), EpgError::OverLimit);
    report("us", "baseline_rejected", now.elapsed().as_millis(), &dir);
    let (count, title): (i64, String) = conn
        .query_row(
            "SELECT COUNT(*), MIN(title) FROM epg_programmes WHERE source_id='fixture'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((count, title.as_str()), (1, "Previous guide"));
    drop(conn);
    fs::remove_dir_all(dir).unwrap();
}

fn write_plain_fixture(path: &Path, channels: usize, programmes: usize) {
    let mut writer = BufWriter::new(File::create(path).expect("create plain XMLTV fixture"));
    fixture(&mut writer, channels, programmes);
    writer.flush().unwrap();
}

fn streamed_capacity_case(scenario: &str, channels: usize, programmes: usize, gzip: bool) {
    let dir = test_directory(scenario);
    let path = dir.join(if gzip {
        "fixture.xml.gz"
    } else {
        "fixture.xml"
    });
    let start = Instant::now();
    if gzip {
        write_gzip_fixture(&path, channels, programmes);
    } else {
        write_plain_fixture(&path, channels, programmes);
    }
    println!(
        "EPG_CAPACITY scenario={scenario} fixture_channels={channels} \
         fixture_programmes={programmes} gzip={gzip} input_bytes={} generator_ms={}",
        file_bytes(&path),
        start.elapsed().as_millis()
    );
    // Checksum the *actual* serialized test fixture, not a nominal recipe.
    let digest_output = Command::new("sha256sum")
        .arg(&path)
        .output()
        .expect("SHA-256 utility for synthetic capacity fixture");
    assert!(digest_output.status.success());
    let checksum = String::from_utf8(digest_output.stdout).unwrap();
    let checksum = checksum.split_whitespace().next().unwrap();
    println!("EPG_CAPACITY scenario={scenario} fixture_sha256={checksum}");

    let mut conn = disk_db(&dir);
    let cancelled = AtomicBool::new(false);
    let previous_temp_cap: i64 = conn
        .query_row("PRAGMA temp.max_page_count", [], |r| r.get(0))
        .unwrap();
    enable_o01_measurement();
    let start = Instant::now();
    let rows = import_xmltv(
        &mut conn,
        BufReader::new(File::open(&path).unwrap()),
        "fixture",
        0,
        1,
        gzip,
        &cancelled,
    )
    .expect("complete streaming XMLTV import must succeed");
    let importer_ms = start.elapsed().as_millis();
    let observation = take_o01_observation().expect("transactional importer observation");
    assert_eq!(rows.channels, channels);
    assert_eq!(rows.programmes, programmes);
    assert_eq!(observation.retained, programmes);
    assert_eq!(observation.parsed, programmes);
    assert_eq!(rows.omitted_c1_programmes, 0);
    assert_eq!(rows.conflicting_duplicate_rows, 0);
    let persisted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM epg_programmes WHERE source_id='fixture'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(persisted as usize, programmes);
    let actual_channels: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM epg_channels WHERE source_id='fixture'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(actual_channels as usize, channels);
    let restored_cap: i64 = conn
        .query_row("PRAGMA temp.max_page_count", [], |r| r.get(0))
        .unwrap();
    assert_eq!(restored_cap, previous_temp_cap);
    let temp_bytes = observation.temp_pages * observation.temp_page_size;
    assert!(temp_bytes <= super::limits::SQLITE_TEMP_PAGE_BYTES);
    assert!(
        observation.db_bytes.saturating_add(observation.wal_bytes)
            <= super::limits::DATABASE_AND_WAL_BYTES
    );
    println!(
        "EPG_CAPACITY scenario={scenario} attempted={programmes} parsed={} retained={} \
         omitted={} conflicting_duplicates={} temp_logical_bytes={temp_bytes} \
         temp_fd_logical_bytes={:?} db_snapshot_bytes={} wal_snapshot_bytes={} \
         pre_drop_ms={} importer_ms={importer_ms} temp_cap_restored={restored_cap}",
        observation.parsed,
        rows.programmes,
        rows.omitted_c1_programmes,
        rows.conflicting_duplicate_rows,
        observation.temp_fd_bytes,
        observation.db_bytes,
        observation.wal_bytes,
        observation.elapsed_ms,
    );
    let start_utc = super::xmltv::parse_timestamp("20261024000000 +0000").unwrap();
    let end_utc = super::xmltv::parse_timestamp("20261026000000 +0000").unwrap();
    let query_start = Instant::now();
    let page = read_guide_window(
        &conn,
        "fixture",
        &["c00000".to_owned()],
        start_utc,
        end_utc,
        start_utc,
        &cancelled,
    )
    .expect("bounded cached time-window query after full import");
    assert_eq!(page.programmes.len(), 48);
    assert!(!page.truncated);
    println!(
        "EPG_CAPACITY scenario={scenario} window_ms={} window_rows={} window_truncated={}",
        query_start.elapsed().as_millis(),
        page.programmes.len(),
        page.truncated
    );
    report(scenario, "streamed_sqlite_committed", importer_ms, &dir);
    drop(conn);
    let reopened = Connection::open(dir.join("cache.sqlite3")).unwrap();
    let reopened_rows: i64 = reopened
        .query_row(
            "SELECT COUNT(*) FROM epg_programmes WHERE source_id='fixture'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reopened_rows as usize, programmes);
    let integrity: String = reopened
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    drop(reopened);
    fs::remove_dir_all(dir).unwrap();
}

/// The path that the application uses: a private file is prepared first, then the
/// real database is changed. The second import replaces every programme, which
/// is the longest possible change, while other connections keep working with the
/// normal timeout of the application.
fn staged_capacity_case(scenario: &str, channels: usize, programmes: usize) {
    let dir = O01Directory(test_directory(scenario));
    let input = dir.0.join("fixture.xml.gz");
    write_gzip_fixture(&input, channels, programmes);
    let store = crate::streams::storage::Storage::at(dir.0.join("private/db.sqlite3"));
    store.initialize().unwrap();
    let mut conn = store.connect().unwrap();
    conn.execute(
        "INSERT INTO epg_sources
         (id,name,origin_kind,origin_locator,created_at,updated_at)
         VALUES ('fixture','Synthetic guide','local_file','/fixture',1,1)",
        [],
    )
    .unwrap();
    for pass in ["new", "every_programme_changed"] {
        let revision = conn
            .query_row(
                "SELECT updated_at FROM epg_sources WHERE id='fixture'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let prepared = store.epg_spool_path();
        let finished = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let probe = |sql: &'static str| {
                let (store, finished) = (&store, &finished);
                move || {
                    let mut longest = 0;
                    while !finished.load(Ordering::Acquire) {
                        let start = Instant::now();
                        let conn = store.connect().expect("open during an import");
                        conn.execute_batch(sql).expect("use during an import");
                        longest = longest.max(start.elapsed().as_millis());
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    longest
                }
            };
            let reader = scope.spawn(probe("SELECT count(*) FROM iptv_view_preferences"));
            let writer = scope.spawn(probe(
                "UPDATE iptv_view_preferences SET favourites_only=1-favourites_only",
            ));
            let start = Instant::now();
            let rows = import_xmltv_staged(
                &mut conn,
                &prepared,
                BufReader::new(File::open(&input).unwrap()),
                "fixture",
                revision,
                revision,
                true,
                ImportChecks {
                    cancelled: &AtomicBool::new(false),
                    headroom: None,
                },
            );
            let importer_ms = start.elapsed().as_millis();
            finished.store(true, Ordering::Release);
            assert_eq!(rows.expect("staged import").programmes, programmes);
            println!(
                "EPG_CAPACITY scenario={scenario} path=staged pass={pass} importer_ms={importer_ms} \
                 longest_read_ms={} longest_write_ms={} db_bytes={} stage_bytes={}",
                reader.join().unwrap(),
                writer.join().unwrap(),
                file_bytes(store.database_path()),
                file_bytes(&prepared),
            );
        });
        fs::remove_file(prepared).unwrap();
        let unchanged: i64 = conn
            .query_row(
                "SELECT count(*) FROM epg_programmes WHERE description='previous'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(unchanged, 0);
        conn.execute(
            "UPDATE epg_programmes SET title='previous '||title,description='previous'",
            [],
        )
        .unwrap();
    }
}

// These names share the filters of the direct importer cases, so the capacity
// workflow runs both.
#[test]
#[ignore = "bounded opt-in release importer benchmark; fabricated XMLTV only"]
fn epg_capacity_de_plain_streamed_success_staged() {
    staged_capacity_case("de-staged", 2_000, 100_000);
}

#[test]
#[ignore = "IMPORT_CAPACITY SUPPORTED_FLOOR approved 15k / 1.5m production path"]
fn epg_capacity_supported_floor_streamed_staged() {
    staged_capacity_case("floor-staged", 15_000, 1_500_000);
}

#[test]
#[ignore = "bounded opt-in release importer benchmark; fabricated XMLTV only"]
fn epg_capacity_de_plain_streamed_success() {
    streamed_capacity_case("de-plain", 2_000, 100_000, false);
}

#[test]
#[ignore = "IMPORT_CAPACITY SUPPORTED_FLOOR approved 15k / 1.5m exact-floor real-importer gate"]
fn epg_capacity_supported_floor_streamed() {
    streamed_capacity_case("capacity-floor-gzip", 15_000, 1_500_000, true);
}

#[test]
#[ignore = "bounded opt-in release importer benchmark; fabricated XMLTV only"]
fn epg_capacity_us_streamed_success() {
    streamed_capacity_case("us-stream", 12_511, 1_158_755, true);
}

#[test]
#[ignore = "bounded opt-in release importer benchmark; fabricated XMLTV only"]
fn epg_capacity_combined_gzip_streamed_success() {
    streamed_capacity_case("combined-gzip", 16_796, 1_886_110, true);
}

#[test]
#[ignore = "bounded opt-in release importer benchmark; fabricated XMLTV only"]
fn epg_capacity_combined_plain_streamed_success() {
    streamed_capacity_case("combined-plain", 16_796, 1_886_110, false);
}

#[test]
#[ignore = "manual growth scenario only; verify disk/time admission before invoking"]
fn epg_capacity_growth_3m_manual() {
    streamed_capacity_case("growth-3m", 17_000, 3_000_000, true);
}

#[test]
#[ignore = "manual near-ceiling scenario only; never run on an undersized shared runner"]
fn epg_capacity_near_ceiling_5m_manual() {
    streamed_capacity_case("near-5m", 100_000, 5_000_000, true);
}

// O01 exercises the exact migrated importer and a test-only same-transaction
// TEMP snapshot. These are fabricated XMLTV documents, never external guides.
// The sample is NOT a physical TEMP peak or allocated block measurement.
struct O01Directory(PathBuf);
impl Drop for O01Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn o01_case(rows: usize, wide: bool) {
    let shape = if wide { "wide512" } else { "short" };
    let scenario = format!("o01-{shape}-{rows}");
    let dir = O01Directory(test_directory(&scenario));
    let path = dir.0.join("fixture.xml");
    let channel = if wide {
        "C".repeat(512)
    } else {
        "channel".to_string()
    };
    let subtitle = "S".repeat(513);
    {
        let mut writer = BufWriter::new(File::create(&path).unwrap());
        write!(
            writer,
            "<tv><channel id='{channel}'><display-name>Fabricated</display-name></channel>"
        )
        .unwrap();
        for index in 0..rows {
            // BINARY full-key identity: titles are 512 bytes and distinct even
            // when all share 506 leading bytes. Subtitle is clipped to 512.
            let title = if wide {
                format!("{}{:06}", "T".repeat(506), index)
            } else {
                format!("Show {index:06}")
            };
            write!(
                writer,
                "<programme channel='{channel}' start='20300101000000 +0000'                  stop='20300101010000 +0000'><title>{title}</title>                  <sub-title>{subtitle}</sub-title></programme>"
            ).unwrap();
        }
        writer.write_all(b"</tv>").unwrap();
        writer.flush().unwrap();
    }
    let input_bytes = file_bytes(&path);
    let mut conn = disk_db(&dir.0);
    let cancelled = AtomicBool::new(false);
    enable_o01_measurement();
    let start = Instant::now();
    let outcome = import_xmltv(
        &mut conn,
        BufReader::new(File::open(&path).unwrap()),
        "fixture",
        2,
        1,
        false,
        &cancelled,
    );
    let observation = take_o01_observation();
    let stats = outcome.expect("O01 fabricated streamed importer success");
    let observation = observation.expect("same-transaction, pre-DROP TEMP snapshot");
    assert_eq!(stats.programmes, rows);
    assert_eq!(stats.truncated_subtitles, rows);
    assert_eq!(
        (stats.truncated_titles, stats.truncated_descriptions),
        (0, 0)
    );
    assert_eq!(observation.parsed, rows);
    assert_eq!(observation.retained, rows);
    assert_eq!(observation.marked, rows);
    let persisted: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM epg_programmes WHERE source_id='fixture'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(persisted, rows as i64);
    let marker_residue: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_temp_master          WHERE name='epg_import_truncated_rowids'",
        [], |r| r.get(0)
    ).unwrap();
    assert_eq!(marker_residue, 0);
    let temp_bytes = observation.temp_pages * observation.temp_page_size;
    println!(
        "EPG_O01 shape={shape} rows={rows} input_bytes={input_bytes}          parsed={} unique={} persisted={persisted} marked={}          sqlite_version={} compile_temp_store={:?} temp_store={}          temp_pages={} temp_page_size={} temp_logical_bytes={temp_bytes}          importer_pre_drop_ms={} importer_full_ms={} rss_kib={:?} hwm_kib={:?}          temp_fd_logical_bytes={:?} db_snapshot_bytes={} wal_snapshot_bytes={}          marker_residue={marker_residue}",
        observation.parsed, observation.retained, observation.marked,
        observation.sqlite_version, observation.compile_temp_store, observation.temp_store,
        observation.temp_pages, observation.temp_page_size,
        observation.elapsed_ms, start.elapsed().as_millis(), observation.rss_kib,
        observation.hwm_kib, observation.temp_fd_bytes,
        observation.db_bytes, observation.wal_bytes
    );
    assert!(temp_bytes > 0);
    // 10k x 512-byte key identity previously took tens of MiB. A bounded
    // integer rowid marker table should be well below 1 MiB at this scale.
    if rows == 10_000 {
        assert!(
            temp_bytes < 1024 * 1024,
            "rowid TEMP footprint unexpectedly large"
        );
    }
    drop(conn);
}

#[test]
#[ignore = "opt-in O01 actual importer / bundled SQLite; six bounded synthetic cases only"]
fn epg_capacity_o01_rowid_markers() {
    for count in [100, 1_000, 10_000] {
        o01_case(count, false);
        o01_case(count, true);
    }
}
