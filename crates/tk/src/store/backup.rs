//! Store Backups: a compacted copy of the Repository Store taken before a
//! schema migration runs (ADR-0048).
//!
//! The migration runner owns the *decision* — it is the only place that knows
//! a migration is about to run — and this module owns the *mechanism*: where
//! the copy goes, what it is called, how many survive, and what a failure to
//! write one means. Nothing here knows what a migration does.
//!
//! A Store Backup is readable evidence of what the store held before an
//! upgrade, not an undo. Restoring one leaves it to be migrated forward again
//! (ADR-0024), which is why this module writes copies and offers no restore.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use jiff::civil::DateTime;
use rusqlite::Connection;
use tempfile::TempPath;
use thiserror::Error;

use crate::platform;
use crate::store::migrations;

/// A loss can surface several upgrades later.
const BACKUPS_KEPT: usize = 10;
const STAMP_FORMAT: &str = "%Y-%m-%dT%H-%M-%S.%3fZ";

/// A backup failure stops the upgrade before any migration runs (ADR-0048).
#[derive(Debug, Error)]
#[error(transparent)]
pub struct BackupError(#[from] BackupFailure);

#[derive(Debug, Error)]
enum BackupFailure {
    #[error("SQLite did not supply a UTF-8 path for the Repository Store")]
    StorePath,
    #[error("{}: {source}", dir.display())]
    Write {
        dir: PathBuf,
        #[source]
        source: Fault,
    },
}

#[derive(Debug, Error)]
enum Fault {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

/// Return the path of the new Store Backup, or `None` for an in-memory or
/// temporary database. Hold the exclusive association lock for a file-backed
/// Store to keep other backup writers out during cleanup.
pub fn take(conn: &Connection, now_iso: &str) -> Result<Option<PathBuf>, BackupError> {
    let Some(dir) = backup_dir(conn)? else {
        return Ok(None);
    };
    write_into(conn, &dir, now_iso)
        .map(Some)
        .map_err(|source| BackupFailure::Write { dir, source }.into())
}

fn write_into(conn: &Connection, dir: &Path, now_iso: &str) -> Result<PathBuf, Fault> {
    match fs::create_dir(dir) {
        Ok(()) => {
            let _ = platform::set_dir_mode_0700(dir);
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err.into()),
    }

    remove_abandoned_partials(dir);
    let partial = partial_path(dir);
    // VACUUM INTO refuses a nonempty destination.
    if let Err(err) = fs::remove_file(&partial)
        && err.kind() != io::ErrorKind::NotFound
    {
        return Err(err.into());
    }
    let named = vacuum_into_place(conn, TempPath::try_from_path(partial)?, now_iso)?;

    prune(dir, &named);
    Ok(named)
}

/// Only sweep working files in the Store's own backup directory.
fn remove_abandoned_partials(dir: &Path) {
    if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(entries) = dir.read_dir() else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".partial-"))
            .and_then(|name| name.strip_suffix(".db"))
        else {
            continue;
        };
        if pid
            .parse::<u32>()
            .is_ok_and(|n| n > 0 && n.to_string() == pid)
            && entry.file_type().is_ok_and(|kind| kind.is_file())
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn partial_path(dir: &Path) -> PathBuf {
    dir.join(format!(".partial-{}.db", std::process::id()))
}

/// An empty path means an in-memory or temporary database. A file path that
/// rusqlite cannot read as UTF-8 comes back as `None` and fails the backup.
fn backup_dir(conn: &Connection) -> Result<Option<PathBuf>, BackupFailure> {
    let path = conn.path().ok_or(BackupFailure::StorePath)?;
    if path.is_empty() {
        return Ok(None);
    }
    Path::new(path)
        .parent()
        .map(|dir| Some(dir.join("backups")))
        .ok_or(BackupFailure::StorePath)
}

/// VACUUM INTO runs before the first migration transaction because SQLite
/// cannot run it inside a transaction.
fn vacuum_into_place(
    conn: &Connection,
    partial: TempPath,
    now_iso: &str,
) -> Result<PathBuf, Fault> {
    let target = partial
        .to_str()
        .expect("backup path is Connection::path joined with ASCII");
    conn.execute("vacuum into ?1", [target])?;

    // Drop the probe connection at the end of this statement. On Windows,
    // an open backup file blocks the rename.
    let version = migrations::current_version(&Connection::open(&partial)?)?;
    publish(partial, &file_stamp(now_iso), &format!("{version:03}"))
}

fn publish(mut partial: TempPath, stamp: &str, version: &str) -> Result<PathBuf, Fault> {
    // Keep numbering past the newest copy with the same timestamp and schema,
    // even after pruning frees the bare name. Padding preserves sequence order.
    let last_sequence = partial
        .parent()
        .expect("working file is in the backup directory")
        .read_dir()?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let name = entry.file_name();
            let (prior_stamp, prior_version, sequence) = parse_backup_name(name.to_str()?)?;
            (prior_stamp == stamp && prior_version == version).then_some(sequence)
        })
        .max();
    let next_sequence = last_sequence.map_or(0, |sequence| u64::from(sequence) + 1);
    for sequence in next_sequence..=u64::from(u32::MAX) {
        let name = if sequence == 0 {
            format!("{stamp}-v{version}.db")
        } else {
            format!("{stamp}_{sequence:010}-v{version}.db")
        };
        let named = partial.with_file_name(name);
        match partial.persist_noclobber(&named) {
            Ok(()) => return Ok(named),
            Err(err)
                if err.error.kind() == io::ErrorKind::AlreadyExists
                    && named.symlink_metadata().is_ok_and(|m| m.is_file()) =>
            {
                partial = err.path;
            }
            Err(err) => return Err(err.error.into()),
        }
    }
    Err(io::Error::other("ran out of names for this Store Backup").into())
}

/// Keep this upgrade's backup even when a clock rollback makes it sort first.
/// Try the remaining deletions after an error.
fn prune(dir: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut previous: Vec<PathBuf> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let path = entry.path();
            (path != keep && parse_backup_name(path.file_name()?.to_str()?).is_some())
                .then_some(path)
        })
        .collect();
    let excess = previous.len().saturating_sub(BACKUPS_KEPT - 1);
    if excess == 0 {
        return;
    }

    // These paths share a directory, so the leading timestamp orders them.
    previous.sort();
    for path in &previous[..excess] {
        let _ = fs::remove_file(path);
    }
}

/// Match a canonical timestamp and schema version, with a sequence for
/// backups that share both.
fn parse_backup_name(name: &str) -> Option<(&str, &str, u32)> {
    let (stamp, version) = name.strip_suffix(".db")?.rsplit_once("-v")?;
    if version.len() < 3 || !version.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (stamp, sequence) = match stamp.split_once('_') {
        Some((stamp, suffix)) => {
            let sequence = suffix.parse::<u32>().ok()?;
            if sequence == 0 || format!("{sequence:010}") != suffix {
                return None;
            }
            (stamp, sequence)
        }
        None => (stamp, 0),
    };
    let datetime = DateTime::strptime(STAMP_FORMAT, stamp).ok()?;
    (datetime.strftime(STAMP_FORMAT).to_string() == stamp).then_some((stamp, version, sequence))
}

/// Keep millisecond precision in a Windows-safe filename.
fn file_stamp(now_iso: &str) -> String {
    now_iso.replace(':', "-")
}

// ---- Tests --------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations::MAX_KNOWN_VERSION;
    use crate::store::testing::{
        FixtureItem, TmpStore, insert_fixture_item, seed_store_at_version,
    };

    const NOW: &str = "2026-09-03T13:45:00.123Z";

    /// Include working files so cleanup assertions catch any leftovers.
    fn backups(store: &TmpStore) -> Vec<String> {
        let Ok(entries) = fs::read_dir(store.tk_dir().join("backups")) else {
            return Vec::new();
        };
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn seed_item(conn: &Connection, id: &str, seq: i64) {
        insert_fixture_item(
            conn,
            FixtureItem {
                id,
                display: id,
                title: "Seeded before the upgrade",
                body: "body that a lossy rebuild would drop",
                created_seq: seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    /// Seed `count` Store Backups with ascending stamps, oldest first.
    fn seed_backups(store: &TmpStore, count: usize) -> Vec<String> {
        let dir = store.tk_dir().join("backups");
        fs::create_dir_all(&dir).unwrap();
        (0..count)
            .map(|n| {
                let name = format!("2026-08-{:02}T00-00-00.000Z-v004.db", n + 1);
                fs::write(dir.join(&name), b"older backup").unwrap();
                name
            })
            .collect()
    }

    #[test]
    fn a_failure_after_the_vacuum_removes_the_working_file() {
        let store = TmpStore::new("tk");
        let conn = seed_store_at_version(&store, 4);
        let dir = store.tk_dir().join("backups");
        fs::create_dir_all(&dir).unwrap();
        // A directory at the destination makes publication fail after the copy.
        fs::create_dir(dir.join("2026-09-03T13-45-00.123Z-v004.db")).unwrap();

        take(&conn, NOW).expect_err("publication must fail");

        assert_eq!(
            backups(&store),
            vec!["2026-09-03T13-45-00.123Z-v004.db"],
            "a backup that fails after the vacuum must not leave its working \
             file behind"
        );
    }

    /// Retention selects by filename, and the filename carries the clock, so a
    /// clock that jumped backwards sorts this run's own backup oldest. It must
    /// still survive: it is the copy protecting the migration about to run, and
    /// `prune` is infallible, so losing it would be silent.
    #[test]
    fn a_backwards_clock_cannot_prune_this_run_s_own_backup() {
        let store = TmpStore::new("tk");
        let mut conn = seed_store_at_version(&store, 4);
        // Every existing backup stamped a year after `NOW`.
        let dir = store.tk_dir().join("backups");
        fs::create_dir_all(&dir).unwrap();
        for n in 0..BACKUPS_KEPT + 2 {
            let name = format!("2027-08-{:02}T00-00-00.000Z-v004.db", n + 1);
            fs::write(dir.join(&name), b"backup from the future").unwrap();
        }

        migrations::apply_all(&mut conn, NOW).unwrap();

        let kept = backups(&store);
        assert!(
            kept.contains(&"2026-09-03T13-45-00.123Z-v004.db".to_owned()),
            "the fresh backup sorts oldest under a backwards clock and must \
             still survive its own prune: {kept:?}"
        );
        assert_eq!(kept.len(), BACKUPS_KEPT, "retention is still bounded");
    }

    /// The shapes a user actually leaves beside their store by hand.
    const HAND_MADE: [&str; 4] = [
        "tk.db.bak",
        "ticket.db.bak",
        "tk.db.bak-before-prefix-20260521102714",
        "notes.txt",
    ];

    #[test]
    fn creating_a_store_writes_no_backup() {
        let store = TmpStore::new("tk");
        // Not `seed_store_at_version`: at version 0 there is no schema to seed
        // a Display Prefix into, which is exactly the state under test.
        fs::create_dir_all(store.tk_dir()).unwrap();
        let mut conn = Connection::open(store.db_path()).unwrap();
        migrations::apply_all(&mut conn, NOW).unwrap();

        assert!(
            backups(&store).is_empty(),
            "a store being created has no earlier state to protect"
        );
    }

    #[test]
    fn a_current_store_writes_no_backup() {
        let store = TmpStore::new("tk");
        let mut conn = seed_store_at_version(&store, MAX_KNOWN_VERSION);
        migrations::apply_all(&mut conn, NOW).unwrap();

        assert!(
            backups(&store).is_empty(),
            "no migration ran, so there was nothing to back up before"
        );
    }

    #[test]
    fn an_in_memory_store_has_no_backup_directory() {
        let conn = Connection::open_in_memory().unwrap();
        assert!(
            backup_dir(&conn).unwrap().is_none(),
            "an in-memory store has no file to copy, so unit tests write nothing"
        );
    }

    #[test]
    fn upgrading_a_populated_store_writes_one_backup() {
        let store = TmpStore::new("tk");
        let mut conn = seed_store_at_version(&store, 4);
        seed_item(&conn, "t1", 1);
        migrations::apply_all(&mut conn, NOW).unwrap();

        assert_eq!(
            backups(&store),
            vec!["2026-09-03T13-45-00.123Z-v004.db"],
            "one backup per run, named for the version it holds"
        );
    }

    #[test]
    fn a_backup_holds_the_rows_as_they_were_before_the_upgrade() {
        let store = TmpStore::new("tk");
        let mut conn = seed_store_at_version(&store, 4);
        seed_item(&conn, "t1", 1);
        seed_item(&conn, "t2", 2);
        migrations::apply_all(&mut conn, NOW).unwrap();

        let path = store.tk_dir().join("backups").join(&backups(&store)[0]);
        let backup = Connection::open(path).unwrap();

        assert_eq!(
            migrations::current_version(&backup).unwrap(),
            4,
            "the label must match what the file actually holds"
        );
        let rows: i64 = backup
            .query_row("select count(*) from items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 2);
        let body: String = backup
            .query_row("select body from items where id = 't1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(body, "body that a lossy rebuild would drop");
    }

    /// Fail closed: an upgrade that cannot be backed up does not happen. The
    /// store must be left exactly as it was, not half-migrated.
    #[test]
    fn a_backup_that_cannot_be_written_refuses_the_migration() {
        let store = TmpStore::new("tk");
        let mut conn = seed_store_at_version(&store, 4);
        // A plain file where the directory belongs, so `create_dir_all` fails
        // for a reason that does not depend on running as an unprivileged user.
        fs::write(store.tk_dir().join("backups"), b"not a directory").unwrap();

        let err = migrations::apply_all(&mut conn, NOW).expect_err("the migration must be refused");
        assert!(
            matches!(err, migrations::ApplyError::Backup(_)),
            "expected a backup failure, got {err:?}"
        );
        assert_eq!(
            migrations::current_version(&conn).unwrap(),
            4,
            "a refused upgrade leaves the schema untouched"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_non_utf8_store_path_cannot_upgrade_without_a_backup() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let store = TmpStore::new("tk");
        drop(seed_store_at_version(&store, 4));
        let root = store
            .data_root
            .with_file_name(OsStr::from_bytes(b"data-\xff"));
        fs::rename(&store.data_root, &root).unwrap();
        let db_path = root.join(store.db_path().strip_prefix(&store.data_root).unwrap());
        let mut conn = Connection::open(db_path).unwrap();

        let err = migrations::apply_all(&mut conn, NOW)
            .expect_err("an upgrade at a non-UTF-8 path must be refused");
        assert!(matches!(err, migrations::ApplyError::Backup(_)), "{err:?}");
        assert_eq!(
            migrations::current_version(&conn).unwrap(),
            4,
            "a Store without a backup must stay at its original schema"
        );
    }

    #[test]
    fn a_new_upgrade_removes_abandoned_working_files() {
        let store = TmpStore::new("tk");
        let mut conn = seed_store_at_version(&store, 4);

        let dir = store.tk_dir().join("backups");
        fs::create_dir_all(&dir).unwrap();
        fs::write(partial_path(&dir), b"torn image from a killed process").unwrap();
        let other_pid = if std::process::id() == 1 { 2 } else { 1 };
        fs::write(
            dir.join(format!(".partial-{other_pid}.db")),
            b"older working copy",
        )
        .unwrap();
        let manual = dir.join(".partial-0007.db");
        fs::write(&manual, b"hand made").unwrap();

        migrations::apply_all(&mut conn, NOW).unwrap();
        assert_eq!(
            backups(&store),
            [".partial-0007.db", "2026-09-03T13-45-00.123Z-v004.db"],
            "only the abandoned working files should disappear"
        );
        assert_eq!(fs::read(manual).unwrap(), b"hand made");
    }

    #[test]
    fn a_failed_vacuum_leaves_nothing_behind() {
        let store = TmpStore::new("tk");
        let conn = seed_store_at_version(&store, 4);
        // SQLite refuses VACUUM INTO inside a transaction.
        conn.execute_batch("begin").unwrap();

        let err = take(&conn, NOW).expect_err("the vacuum must fail");
        assert!(
            matches!(
                err.0,
                BackupFailure::Write {
                    source: Fault::Sqlite(_),
                    ..
                }
            ),
            "expected the vacuum's own refusal, got {err:?}"
        );
        assert!(
            err.to_string().contains("backups"),
            "the diagnostic must name the directory the user has never seen: {err}"
        );

        let left: Vec<_> = fs::read_dir(store.tk_dir().join("backups"))
            .expect("the directory is created before the vacuum runs")
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(
            left.is_empty(),
            "a failed backup must leave neither a working file nor a named one: {left:?}"
        );
    }

    #[test]
    fn pruning_keeps_only_the_newest_backups() {
        let store = TmpStore::new("tk");
        let mut conn = seed_store_at_version(&store, 4);
        let seeded = seed_backups(&store, 12);

        migrations::apply_all(&mut conn, NOW).unwrap();

        let kept = backups(&store);
        assert_eq!(
            kept.len(),
            BACKUPS_KEPT,
            "retention is bounded at BACKUPS_KEPT"
        );
        assert!(
            kept.contains(&"2026-09-03T13-45-00.123Z-v004.db".to_owned()),
            "the backup this run just wrote must survive its own prune"
        );
        assert!(
            !kept.contains(&seeded[0]) && !kept.contains(&seeded[1]),
            "the two oldest go first: the stamp leads the name, so sorting sorts by age"
        );
        assert!(kept.contains(&seeded[11]), "the newest seeded backup stays");
    }

    #[test]
    fn pruning_leaves_hand_made_copies_alone() {
        let store = TmpStore::new("tk");
        let mut conn = seed_store_at_version(&store, 4);
        seed_backups(&store, 12);

        let dir = store.tk_dir().join("backups");
        let manual = [
            "000-keep-v004.db",
            "2026-02-31T12-00-00.000Z-v004.db",
            "2026-02-01T12-00-00.000Z_01-v004.db",
        ];
        for stray in HAND_MADE.into_iter().chain(manual) {
            fs::write(dir.join(stray), b"hand made").unwrap();
        }

        migrations::apply_all(&mut conn, NOW).unwrap();

        for stray in HAND_MADE.into_iter().chain(manual) {
            assert!(
                dir.join(stray).exists(),
                "pruning deleted the hand-made copy {stray}"
            );
        }
    }

    #[test]
    fn same_timestamp_backups_keep_distinct_paths_and_contents() {
        let store = TmpStore::new("tk");
        let conn = seed_store_at_version(&store, 4);
        seed_item(&conn, "t1", 1);
        let mut copies = Vec::new();

        // Keep retrying past the retention limit, when the first name is free again.
        for attempt in 0..BACKUPS_KEPT + 2 {
            let title = format!("Attempt {attempt}");
            conn.execute("update items set title = ?1", [&title])
                .unwrap();
            let path = take(&conn, NOW).unwrap().unwrap();
            assert!(
                copies.iter().all(|(prior, _)| prior != &path),
                "retry reused a previously reported path: {path:?}"
            );
            copies.push((path, title));
        }

        assert_eq!(backups(&store).len(), BACKUPS_KEPT);
        for (path, expected) in &copies[copies.len() - BACKUPS_KEPT..] {
            let copy =
                Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .expect("retention should keep the latest backups");
            let title: String = copy
                .query_row("select title from items", [], |row| row.get(0))
                .unwrap();
            assert_eq!(&title, expected, "a retry overwrote {path:?}");
        }
    }

    #[test]
    fn a_run_under_the_limit_prunes_nothing() {
        let store = TmpStore::new("tk");
        let mut conn = seed_store_at_version(&store, 4);
        seed_backups(&store, BACKUPS_KEPT - 1);

        migrations::apply_all(&mut conn, NOW).unwrap();

        assert_eq!(
            backups(&store).len(),
            BACKUPS_KEPT,
            "one under the limit, plus this run's own backup, is exactly the limit"
        );
    }

    #[test]
    fn retention_is_the_recorded_ten() {
        assert_eq!(
            BACKUPS_KEPT, 10,
            "keep the backup count in man/commands/init.roff in sync with BACKUPS_KEPT"
        );
    }

    #[test]
    fn only_the_generated_name_counts_as_a_backup() {
        assert!(parse_backup_name("2026-09-03T13-45-00.123Z-v004.db").is_some());
        assert!(parse_backup_name("2026-09-03T13-45-00.123Z-v1024.db").is_some());

        assert!(parse_backup_name("tk.db").is_none());
        assert!(parse_backup_name(".partial-4242.db").is_none());
        assert!(parse_backup_name("2026-09-03T13-45-00.123Z-v04.db").is_none());
        assert!(parse_backup_name("2026-09-03T13-45-00.123Z-vabc.db").is_none());
        assert!(parse_backup_name("-v004.db").is_none());
        for stray in HAND_MADE {
            assert!(
                parse_backup_name(stray).is_none(),
                "{stray} is not ours to delete"
            );
        }
    }

    #[test]
    fn the_file_stamp_drops_only_the_windows_illegal_character() {
        assert_eq!(file_stamp(NOW), "2026-09-03T13-45-00.123Z");
        assert!(
            !file_stamp(NOW).contains(':'),
            "':' is illegal in a Windows filename"
        );
        assert!(
            file_stamp(NOW).contains(".123"),
            "milliseconds stay: the pinned test clock cannot uniquify a name"
        );
    }
}
