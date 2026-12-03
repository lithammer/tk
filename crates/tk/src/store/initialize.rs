//! Repository Store creation and recovery (ADR-0053).
use super::display_prefix;
use crate::git::discovery::DiscoveredPaths;
use rusqlite::Connection;
use std::path::PathBuf;

/// Init either establishes a Store Association or returns recovery evidence.
pub enum Initialized {
    /// A new Store was published and its Git pointer installed.
    Created {
        path: PathBuf,
        missing: Vec<String>,
    },
    /// The current Store Association and database validated successfully.
    Existing(PathBuf),
    /// The manifest and repository-local pointer now name this association.
    Attached(PathBuf),
    Recovery(super::recovery::Report),
    Migrated {
        from: PathBuf,
        path: PathBuf,
    },
}

#[derive(Clone, Copy)]
pub enum Mode<'a> {
    Plain,
    Attach(&'a str),
    New,
}

pub struct Options<'a> {
    pub mode: Mode<'a>,
    pub observe: super::relocation::Observer,
    /// Path of the Store Backup, if init writes one before returning.
    pub backup_path: &'a mut Option<PathBuf>,
}

/// Hold the lifecycle lock through inspection, publication, and pointer writes.
pub fn initialize(
    runner: &dyn crate::proc::ProcRunner,
    cwd: &std::path::Path,
    clock: &dyn crate::clock::Clock,
    rng: &mut dyn rand::Rng,
    data_root: Option<&std::path::Path>,
    paths: &DiscoveredPaths,
    options: Options<'_>,
) -> Result<Initialized, super::repository::OpenError> {
    use super::{association, repository};
    use crate::git::association as git;
    let root = association::stores_root(data_root)?;
    let common = association::canonical_common(paths)?;
    let Options {
        mode,
        observe,
        backup_path,
    } = options;
    let _guard = association::lock_init(&root)?;
    if super::relocation::pending(&common)? {
        if !matches!(mode, Mode::Plain) {
            return Err(association::Error::Legacy.into());
        }
        let path = super::relocation::migrate(runner, cwd, &root, &common, rng, observe)?;
        return Ok(Initialized::Migrated {
            from: common.join("tk"),
            path,
        });
    }
    let pointers = git::pointers(runner, cwd).map_err(association::Error::from)?;
    let pointer = association::parse_pointer(&pointers);
    if let Ok(Some(id)) = &pointer {
        if association::validate(&root, id, &common).is_ok() {
            let dir = root.join(id.text());
            let guard = association::lock_store(&dir, false)?;
            let path = association::validate(&root, id, &common)?;
            if super::recovery::inspect_database(&path).is_ok() {
                if !matches!(mode, Mode::Plain) {
                    return Err(association::Error::Healthy.into());
                }
                let store = repository::open_associated(&dir, guard, clock, backup_path, || {
                    Ok(association::validate(&root, id, &common)?)
                })?;
                configure_repository_store(store.conn())?;
                return Ok(Initialized::Existing(path));
            }
        }
    }
    let urls = git::remote_urls(runner, cwd).map_err(association::Error::from)?;
    let report = if matches!(mode, Mode::Plain) {
        super::recovery::Report {
            candidates: super::recovery::discover(runner, &root, &pointers, &common, &urls)?,
            pointer_error: pointer.err(),
        }
    } else {
        super::recovery::Report {
            candidates: Vec::new(),
            pointer_error: None,
        }
    };
    let automatic = if report.pointer_error.is_none() {
        let mut identified = report.candidates.iter().filter(|candidate| {
            candidate.facts.iter().any(|fact| {
                matches!(
                    fact,
                    super::recovery::Fact::Referenced | super::recovery::Fact::CurrentPath(_)
                )
            })
        });
        match (identified.next(), identified.next()) {
            (Some(candidate), None) if candidate.available.is_ok() => Some(candidate.id.as_str()),
            _ => None,
        }
    } else {
        None
    };
    let attach = match mode {
        Mode::Attach(id) => Some(id),
        Mode::Plain => automatic,
        Mode::New => None,
    };
    if let Some(id) = attach {
        let id = association::StoreId::try_from(id.to_owned())?;
        let dir = root.join(id.text());
        let _store_guard = association::lock_store(&dir, true)?;
        super::relocation::refuse_pending(&dir)?;
        let mut manifest = association::read_manifest(&dir)?;
        let released = super::recovery::released(runner, &manifest, &common);
        if matches!(mode, Mode::Plain)
            && (released.is_err() || !super::recovery::vacant(&dir).unwrap_or(false))
        {
            return Ok(Initialized::Recovery(report));
        }
        released?;
        if matches!(mode, Mode::Attach(_)) {
            super::recovery::inspect_database(&dir.join("tk.db"))?;
        }
        if manifest.association.git_common_dir != common {
            manifest
                .evidence
                .previous_git_common_dirs
                .push(manifest.association.git_common_dir.clone());
        }
        manifest.association.git_common_dir = common;
        manifest.evidence.previous_git_common_dirs.sort();
        manifest.evidence.previous_git_common_dirs.dedup();
        manifest.evidence.git_remote_urls.extend(urls);
        manifest.evidence.git_remote_urls.sort();
        manifest.evidence.git_remote_urls.dedup();
        association::replace(&dir, &manifest, rng)?;
        git::replace(runner, cwd, id.text()).map_err(association::Error::from)?;
        association::validate(&root, &id, &manifest.association.git_common_dir)?;
        return Ok(Initialized::Attached(dir.join("tk.db")));
    }
    if matches!(mode, Mode::Plain) && (!pointers.is_empty() || !report.candidates.is_empty()) {
        return Ok(Initialized::Recovery(report));
    }
    let missing: Vec<_> = pointers
        .iter()
        .filter(|id| {
            association::StoreId::try_from((*id).clone()).is_ok()
                && std::fs::symlink_metadata(root.join(id))
                    .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        })
        .cloned()
        .collect();
    let id = association::StoreId::generate(rng);
    if pointers.iter().any(|previous| previous == id.text()) {
        return Err(association::Error::Collision.into());
    }
    let dir = association::reserve(&root, &id)?;
    let path = dir.join("tk.db");
    let mut conn = Connection::open(&path)?;
    configure_repository_store(&conn)?;
    super::migrations::apply_all(&mut conn, &clock.now_iso())?;
    seed_display_prefix(&conn, paths)?;
    conn.close().map_err(|(_, e)| e)?;
    let manifest = association::Manifest {
        version: 1,
        store_id: id,
        association: association::Association {
            git_common_dir: common,
        },
        evidence: association::Evidence {
            previous_git_common_dirs: Vec::new(),
            git_remote_urls: urls,
        },
    };
    association::publish(&dir, &manifest)?;
    if matches!(mode, Mode::New) {
        git::replace(runner, cwd, manifest.store_id.text()).map_err(association::Error::from)?;
    } else {
        git::install(runner, cwd, manifest.store_id.text()).map_err(association::Error::from)?;
    }
    Ok(Initialized::Created { path, missing })
}

/// Require WAL for an on-disk Repository Store (ADR-0053).
///
/// Read the journal mode back before reporting success. WAL is file state;
/// foreign keys and the busy timeout must be set on each connection.
/// An in-memory database cannot satisfy the WAL contract.
fn configure_repository_store(conn: &Connection) -> Result<(), rusqlite::Error> {
    conn.pragma_update(None, "journal_mode", "wal")?;
    let mode: String = conn.query_row("pragma journal_mode", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some(format!(
                "journal_mode could not be set to wal (current: {mode})"
            )),
        ));
    }
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("pragma foreign_keys = on")?;
    Ok(())
}

/// A fresh Store derives its Display ID prefix from the repository basename.
fn seed_display_prefix(conn: &Connection, paths: &DiscoveredPaths) -> Result<(), rusqlite::Error> {
    let basename = paths
        .toplevel
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let prefix = display_prefix::derive(basename);
    conn.execute(
        "insert into store_config(key, value) values ('display_prefix', ?1)",
        rusqlite::params![prefix],
    )?;
    Ok(())
}
