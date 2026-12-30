//! Repository Store facade: open, Display ID / Alias resolution, and the
//! per-operation submodules declared below.
//!
//! Each command surface lives in its own submodule and operates against the
//! shared [`Store`] handle. The split mirrors the operation taxonomy used
//! by GLOSSARY.md (Repository Store §2) and keeps each per-operation SQL
//! batch grep-able in a small file rather than buried in a monolithic
//! module.
//!
//! Expected domain outcomes (item not found, scope misses, etc.) ride on
//! enum *return values* — `Result::Err` is reserved for genuine SQLite or
//! discovery faults that should surface as exit-code 3. This
//! split lets command handlers render the user-facing diagnostic for an
//! expected miss without having to discriminate against a generic `Err`.

// Each operation takes its request/input/options struct (`UpdateRequest`,
// `CreateLocalTicketInput`, `NextOptions`, …) by value: a single-use parameter
// object the caller builds inline and hands over, not a value it keeps.
// `needless_pass_by_value` (pedantic) can't model that sink ownership, so it is
// allowed for this module; it stays active crate-wide to catch genuine
// owned-by-value (`String`/`Vec`) params elsewhere.
#![allow(clippy::needless_pass_by_value)]

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use thiserror::Error;

use crate::clock::Clock;
use crate::domain::item_class::ItemClass;
use crate::git::discovery;
use crate::proc::ProcRunner;
use crate::store::{backup, migrations, sequences};

/// Pending Promotion membership for an Item table alias (ADR-0041).
/// The uncorrelated IN read builds one set per query, without a Mutation
/// lookup for each Item. Origin and membership share the Item row's snapshot.
macro_rules! pending_promotion_sql {
    ($item:literal) => {
        concat!(
            $item,
            ".origin = 'local' and ",
            $item,
            ".id in (select item_id from mutations \
             where mutation_type in ('promote_ticket', 'promote_epic') \
               and state in ('pending', 'failed', 'applying'))"
        )
    };
}

/// Non-Promotion Mutations, including edits queued behind a Pending Promotion.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MutationFlags {
    pub pending: bool,
    pub failed: bool,
}

impl MutationFlags {
    pub(crate) fn include(&mut self, other: Self) {
        self.pending |= other.pending;
        self.failed |= other.failed;
    }
}

/// Keep the subqueries uncorrelated so SQLite builds each target set once.
macro_rules! non_promotion_mutation_flags_sql {
    ($item:literal) => {
        non_promotion_mutation_flags_sql!($item, "mutations")
    };
    ($item:literal, $source:literal) => {
        concat!(
            non_promotion_mutation_flags_sql!(@state $item, $source, "pending"),
            ", ",
            non_promotion_mutation_flags_sql!(@state $item, $source, "failed"),
        )
    };
    (@state $item:literal, $source:literal, $state:literal) => {
        concat!(
            $item,
            ".id in (select item_id from ",
            $source,
            " where state = '",
            $state,
            "' and mutation_type not in ('promote_ticket', 'promote_epic'))"
        )
    };
}

/// The Scope CTE: `scoped(id)` lists the Container that bind parameter `$root`
/// names and every Ticket it holds, directly or through a Ticket it holds
/// (ADR-0055). The query must say `with recursive`.
macro_rules! scoped_ids_sql {
    ($root:literal) => {
        concat!(
            "scoped(id) as ( select ",
            $root,
            " union \
             select held.id from items held join scoped s on held.container_id = s.id )"
        )
    };
}

/// True when the Item table alias `$item` holds a Ticket that is not `done`,
/// whatever that Ticket's Selection State: the Item is not ready (ADR-0055).
macro_rules! has_unfinished_held_ticket_sql {
    ($item:literal) => {
        concat!(
            "exists ( select 1 from items held where held.container_id = ",
            $item,
            ".id and held.container_class = 'ticket' and held.status <> 'done' )"
        )
    };
}

pub mod containment;
pub mod create;
pub mod dependency;
pub mod detach;
pub(crate) mod external_blocker;
pub mod grep;
pub mod list;
pub mod next;
pub mod plan;
pub mod search;
pub mod selection;
pub mod show;
pub mod status;
pub mod update;
pub mod work_state;

/// Handle to an opened Repository Store.
///
/// Owns the underlying SQLite [`Connection`]; dropping the `Store` closes the
/// connection. Operations take `&Store` (the read path) or `&mut Store` (the
/// write path) so callers can keep the handle while threading it through
/// borrow-checked operation calls.
pub struct Store {
    pub(crate) conn: Connection,
    tk_dir: PathBuf,
    // Fields drop in order: close SQLite before releasing Store ownership.
    _association_guard: Option<File>,
}

/// Exclusive ownership of one repository's remote-changing workflow.
///
/// The lock is held by the open file description and therefore releases on
/// drop, including process termination. The lock file itself is stable state:
/// tk opens it in place and never deletes, truncates, or replaces it.
#[must_use]
pub struct RemoteWorkflowGuard {
    _lock: RemoteWorkflowLock,
}

enum RemoteWorkflowLock {
    Held {
        _file: File,
    },
    #[cfg(test)]
    InMemory,
}

#[cfg(test)]
impl RemoteWorkflowGuard {
    pub(crate) fn for_test() -> Self {
        Self {
            _lock: RemoteWorkflowLock::InMemory,
        }
    }
}

/// Failure to open or exclusively lock a repository's remote workflow file.
#[derive(Debug, Error)]
pub enum RemoteWorkflowLockError {
    #[error("failed to open Remote workflow lock at '{}': {source}", path.display())]
    Open {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to acquire Remote workflow lock at '{}': {source}", path.display())]
    Lock {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("another remote-changing command is running; retry when it finishes")]
    Busy,
}

impl Store {
    /// Borrow the underlying SQLite connection.
    ///
    /// Commands borrow it to reach the `store::sync`, `store::promotion`, and
    /// `remote::factory` functions that take a `&Connection`; `#[cfg(test)]`
    /// fixture inserts use it too. Production command handlers should
    /// reach for the typed operation functions in this module's children
    /// rather than running ad-hoc SQL against the connection.
    #[must_use]
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Mutable borrow of the underlying connection. Required for
    /// `Connection::transaction` and for migrations.
    pub fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Serialize this repository's remote-changing workflows.
    ///
    /// The guard must span Backend access and the corresponding Repository
    /// Store mutation. Durable `applying` checks remain the crash-recovery
    /// barrier; this process lock prevents two live tk processes from both
    /// passing the check before either records its transition.
    pub fn lock_remote_workflow(&self) -> Result<RemoteWorkflowGuard, RemoteWorkflowLockError> {
        let path = self.tk_dir.join("remote.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| RemoteWorkflowLockError::Open {
                path: path.clone(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(RemoteWorkflowLockError::Busy);
            }
            Err(std::fs::TryLockError::Error(source)) => {
                return Err(RemoteWorkflowLockError::Lock { path, source });
            }
        }
        Ok(RemoteWorkflowGuard {
            _lock: RemoteWorkflowLock::Held { _file: file },
        })
    }
}

#[cfg(test)]
impl Store {
    pub(crate) fn for_test(conn: Connection) -> Self {
        Self {
            conn,
            tk_dir: PathBuf::new(),
            _association_guard: None,
        }
    }
}

/// Why [`open_existing`] could not return an opened [`Store`].
///
/// One enum for every non-success path: the expected refusals (no store yet,
/// foreign file, future schema) that render at exit 1, the forwarded
/// discovery failure, and the genuine SQLite faults. The command layer picks
/// the exit code and phrasing per variant (see `resolver::open_error`);
/// each `#[error]` string is the stable user-facing line, so an
/// arg-free renderer can print it directly.
#[derive(Debug, Error)]
pub enum OpenError {
    /// Store identity and association were refused before SQLite access.
    #[error(transparent)]
    Association(#[from] super::association::Error),
    /// `git rev-parse` failed; the inner error's `Display` is the message.
    #[error(transparent)]
    DiscoveryFailed(#[from] discovery::DiscoveryError),
    /// No local Store pointer or no database exists at its validated location.
    #[error("Repository Store not initialized; run 'tk init'")]
    StoreMissing,
    /// A SQLite file exists at the Repository Store path but its
    /// `application_id` is not tk's; refuse to touch a foreign database.
    #[error("Repository Store is not a tk Repository Store")]
    NotRepositoryStore,
    /// The store records a higher schema version than this binary knows.
    #[error(
        "Repository Store was created by a newer tk version (schema {recorded}, this build supports up to {supported})",
        supported = migrations::MAX_KNOWN_VERSION,
    )]
    FromFutureVersion { recorded: i64 },
    #[error("Repository Store is in use; let other tk commands finish, then retry the upgrade")]
    UpgradeBusy,
    /// A forward migration applied at open failed; the inner SQLite error is
    /// rendered after this line (see `resolver::open_error`) so the
    /// underlying cause is not lost. Kept distinct from [`OpenError::Sqlite`]
    /// because the fault is an upgrade failure, not a plain read.
    #[error("failed to apply pending migrations to the Repository Store")]
    MigrationFailed(rusqlite::Error),
    /// A forward migration that rebuilds a table left a dangling
    /// foreign key and rolled back. A backstop for a migration-SQL bug, not a
    /// state a healthy store reaches.
    #[error("a forward migration left a dangling foreign key in table `{0}`")]
    MigrationForeignKeyCheck(String),
    /// The Store Backup that must precede a migration could not be written
    /// (ADR-0048), so the upgrade was refused. The inner cause is rendered
    /// after this line, as for [`OpenError::MigrationFailed`]. The store is
    /// intact and still at its old schema version.
    #[error("failed to back up the Repository Store before migrating; the store is unchanged")]
    BackupFailed(backup::BackupError),
    /// Genuine SQLite fault opening or inspecting the store.
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
}

/// Open the Repository Store for the Git repository containing `cwd`.
///
/// The local Store pointer and canonical association select the Store shared
/// by linked Workspaces (ADR-0053). `application_id` and
/// `schema_migrations.version` are inspected before any pragma mutation so
/// foreign files are refused without rewriting their headers.
///
/// Return a Store at this binary's version (ADR-0024). Upgrades take the
/// exclusive association lock to keep older processes out.
pub fn open_existing<R: ProcRunner + ?Sized>(
    runner: &R,
    cwd: &Path,
    clock: &dyn Clock,
    data_root: Option<&Path>,
) -> Result<Store, OpenError> {
    open_existing_recording_backup(runner, cwd, clock, data_root, &mut None)
}

/// Record the backup path even if a later step in opening the Store fails.
pub fn open_existing_recording_backup<R: ProcRunner + ?Sized>(
    runner: &R,
    cwd: &Path,
    clock: &dyn Clock,
    data_root: Option<&Path>,
    backup_path: &mut Option<PathBuf>,
) -> Result<Store, OpenError> {
    let paths = discovery::discover_paths(runner, cwd)?;
    let root = super::association::stores_root(data_root)?;
    let common = super::association::canonical_common(&paths)?;
    super::association::refuse_legacy(&common)?;
    let id = super::association::pointer(runner, cwd)?.ok_or(OpenError::StoreMissing)?;
    let dir = root.join(id.text());
    let guard = super::association::lock_store(&dir, false)?;
    open_associated(&dir, guard, clock, backup_path, || {
        if super::association::pointer(runner, cwd)?.as_ref() != Some(&id) {
            return Err(super::association::Error::Recovery.into());
        }
        Ok(super::association::validate(&root, &id, &common)?)
    })
}

/// Start with a shared guard and take an exclusive guard only to upgrade.
/// Before switching guards, close SQLite. Once locked again, recheck the
/// association and Store version before using the database.
pub(super) fn open_associated(
    dir: &Path,
    mut guard: File,
    clock: &dyn Clock,
    backup_path: &mut Option<PathBuf>,
    validate: impl Fn() -> Result<PathBuf, OpenError>,
) -> Result<Store, OpenError> {
    let supported = i64::from(migrations::MAX_KNOWN_VERSION);
    let mut exclusive = false;
    loop {
        let mut conn = connect_database(&validate()?)?;
        let current = migrations::current_version(&conn)?;
        if current > supported {
            return Err(OpenError::FromFutureVersion { recorded: current });
        }
        if !exclusive && current == supported {
            return Ok(Store {
                conn,
                tk_dir: dir.to_path_buf(),
                _association_guard: Some(guard),
            });
        }
        if exclusive && current < supported {
            migrations::apply_all_recording_backup(&mut conn, &clock.now_iso(), backup_path)?;
        }
        drop(conn);
        drop(guard);
        exclusive = !exclusive;
        guard = super::association::lock_store(dir, exclusive).map_err(|error| {
            if exclusive && matches!(error, super::association::Error::Busy) {
                OpenError::UpgradeBusy
            } else {
                error.into()
            }
        })?;
    }
}

fn connect_database(db_path: &Path) -> Result<Connection, OpenError> {
    if !db_path.exists() {
        return Err(OpenError::StoreMissing);
    }

    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.execute_batch("pragma foreign_keys = on")?;

    let app_id: i64 = conn
        .query_row("pragma application_id", [], |r| r.get(0))
        .optional()?
        .unwrap_or(0);
    if app_id != i64::from(migrations::APPLICATION_ID) {
        return Err(OpenError::NotRepositoryStore);
    }

    Ok(conn)
}

impl From<migrations::ApplyError> for OpenError {
    fn from(err: migrations::ApplyError) -> Self {
        match err {
            migrations::ApplyError::StoreFromFutureVersion { recorded } => {
                OpenError::FromFutureVersion { recorded }
            }
            migrations::ApplyError::ForeignKeyCheck(table) => {
                OpenError::MigrationForeignKeyCheck(table)
            }
            migrations::ApplyError::Backup(e) => OpenError::BackupFailed(e),
            migrations::ApplyError::Sqlite(e) => OpenError::MigrationFailed(e),
        }
    }
}

/// A Display ID or Alias resolved to a stable internal item ID and class.
///
/// `display_id` is the Item's *current* Display ID, not the resolver value the
/// command was invoked with — a command echoing an Alias back must show the
/// canonical Display ID. It rides on the `items` row the resolve already
/// joins, so carrying it costs no extra query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedItemRef {
    pub id: String,
    pub display_id: String,
    pub item_class: ItemClass,
}

/// Why resolving a Display ID or Alias that must be a Container failed. Shared
/// by [`resolve_as_container`] and re-exported as
/// `resolver::ResolveContainerError`; the command picks the exit-1 phrasing per
/// variant. A Ticket that holds no Ticket is not a Container.
#[derive(Debug, Error)]
pub enum ResolveContainerError {
    #[error("Display ID or Alias not found")]
    NotFound,
    #[error("resolved Item is neither an Epic nor a Ticket that holds Tickets")]
    NotAContainer,
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
}

/// Resolve a Display ID or Alias to its stable internal `items.id`.
///
/// `item_ids.value` uses a case-insensitive collation so `TK-1` and `tk-1`
/// resolve to the same row. Returns `None` when no row matches.
pub fn resolve_item_ref(
    conn: &Connection,
    display_arg: &str,
) -> Result<Option<ResolvedItemRef>, rusqlite::Error> {
    conn.query_row(
        "select i.id, i.display_value, i.item_class \
           from item_ids ids \
           join items i on i.id = ids.item_id \
          where ids.value = ?1",
        params![display_arg],
        |row| {
            Ok(ResolvedItemRef {
                id: row.get(0)?,
                display_id: row.get(1)?,
                item_class: row.get(2)?,
            })
        },
    )
    .optional()
}

/// Allocate the next normal Local Display ID inside the caller's write
/// transaction. `None` means the Store is missing its `display_prefix` seed.
pub(crate) fn next_display_id(
    conn: &Connection,
) -> Result<Option<String>, sequences::SequenceError> {
    let display_seq = sequences::next(conn, sequences::Counter::Display)?;
    Ok(display_prefix(conn)?.map(|prefix| format!("{prefix}-{display_seq}")))
}

pub(crate) fn display_prefix(conn: &Connection) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "select value from store_config where key = 'display_prefix'",
        [],
        |row| row.get(0),
    )
    .optional()
}

/// Resolve a Display ID or Alias to a Container reference, classifying the
/// outcome so callers can render `not_found` vs `not_a_container` differently.
///
/// Scope validation uses this: ADR-0055 limits a Scope to an Epic or a Ticket
/// that holds Tickets.
pub fn resolve_as_container(
    conn: &Connection,
    display_arg: &str,
) -> Result<ResolvedItemRef, ResolveContainerError> {
    let Some(resolved) = resolve_item_ref(conn, display_arg)? else {
        return Err(ResolveContainerError::NotFound);
    };
    if resolved.item_class == ItemClass::Epic {
        return Ok(resolved);
    }
    let holds_tickets = conn.query_row(
        "select exists (select 1 from items where container_id = ?1 and container_class = 'ticket')",
        params![resolved.id],
        |row| row.get::<_, bool>(0),
    )?;
    if holds_tickets {
        Ok(resolved)
    } else {
        Err(ResolveContainerError::NotAContainer)
    }
}

/// The Item's current Display ID.
///
/// Reports name Items by the identity the Repository Store holds now, so a
/// caller that has just rewritten one reads it back through this rather than
/// carrying the outgoing value forward.
pub(crate) fn current_display_id(conn: &Connection, item_id: &str) -> rusqlite::Result<String> {
    conn.query_row(
        "select display_value from items where id = ?1",
        params![item_id],
        |row| row.get(0),
    )
}

/// Insert the current Display ID resolver row paired with an Item write.
///
/// The unique/primary-key violation a claimed value raises is left to the
/// caller: Adopt intake classifies it as a Display ID collision, while the
/// Promotion and Detach transitions let it roll their transaction back.
pub(crate) fn insert_display_resolver(
    conn: &Connection,
    display_id: &str,
    item_id: &str,
    now: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "insert into item_ids(value, source, item_id, created_at) \
         values (?1, 'display', ?2, ?3)",
        params![display_id, item_id, now],
    )?;
    Ok(())
}

/// Make the old Display ID an Alias before inserting its replacement.
/// The partial unique index allows one current Display ID per Item. Update
/// `items.display_value` in the same transaction to satisfy the deferred
/// foreign key at commit.
pub(crate) fn replace_display_resolver(
    conn: &Connection,
    display_id: &str,
    item_id: &str,
    now: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "update item_ids set source = 'alias' where item_id = ?1 and source = 'display'",
        params![item_id],
    )?;
    insert_display_resolver(conn, display_id, item_id, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc::{FakeRunner, RunOutput};
    use crate::store::testing::{FixtureItem, TmpStore, insert_alias, insert_fixture_item};

    fn open_seeded() -> Connection {
        let mut conn = Connection::open_in_memory().expect("open :memory:");
        conn.execute_batch("pragma foreign_keys = on").unwrap();
        migrations::apply_all(&mut conn, "2026-05-09T00:00:00.000Z").unwrap();
        conn
    }

    #[test]
    fn resolve_item_ref_returns_none_for_unknown_value() {
        let conn = open_seeded();
        assert!(resolve_item_ref(&conn, "nothing-here").unwrap().is_none());
    }

    #[test]
    fn resolve_item_ref_finds_by_display_id() {
        let conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "tk-1",
                title: "Ticket",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let r = resolve_item_ref(&conn, "tk-1").unwrap().unwrap();
        assert_eq!(r.id, "t1");
        assert_eq!(r.item_class, ItemClass::Ticket);
    }

    #[test]
    fn resolve_item_ref_is_case_insensitive() {
        let conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "tk-1",
                title: "Ticket",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let r = resolve_item_ref(&conn, "TK-1").unwrap().unwrap();
        assert_eq!(r.id, "t1");
    }

    #[test]
    fn resolve_item_ref_returns_canonical_display() {
        let conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "tk-42",
                title: "Ticket",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_alias(&conn, "alias", "t1").unwrap();
        let r = resolve_item_ref(&conn, "alias").unwrap().unwrap();
        assert_eq!(r.id, "t1");
        assert_eq!(r.display_id, "tk-42");
    }

    #[test]
    fn resolve_as_container_returns_an_epic() {
        let conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "e1",
                display: "tk-1",
                title: "Epic",
                created_seq: 1,
                ..FixtureItem::for_class(ItemClass::Epic)
            },
        )
        .unwrap();
        assert_eq!(resolve_as_container(&conn, "tk-1").unwrap().id, "e1");
    }

    #[test]
    fn resolve_as_container_flags_a_ticket_that_holds_none() {
        let conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "tk-1",
                title: "Ticket",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        assert!(matches!(
            resolve_as_container(&conn, "tk-1"),
            Err(ResolveContainerError::NotAContainer)
        ));
    }

    #[test]
    fn resolve_as_container_returns_not_found_for_unknown_value() {
        let conn = open_seeded();
        assert!(matches!(
            resolve_as_container(&conn, "missing"),
            Err(ResolveContainerError::NotFound)
        ));
    }

    // ---- open_existing ---------------------------------------------------
    //
    // Exercises the full discover → open → classify → version-check pipeline
    // against a tempfile database driven by a FakeRunner-replayed git
    // rev-parse. Each variant of `OpenError` plus the success path is
    // exercised here.

    fn cwd() -> std::path::PathBuf {
        std::env::current_dir().unwrap()
    }

    fn fake_runner_for(store: &TmpStore) -> FakeRunner {
        let runner = FakeRunner::new();
        runner.expect(
            &["git", "rev-parse"],
            RunOutput {
                exit_code: 0,
                stdout: store.git_rev_parse_stdout(),
                stderr: Vec::new(),
            },
        );
        crate::store::testing::expect_pointer(&runner);
        runner
    }

    fn seed_tk_db(store: &TmpStore) {
        seed_tk_db_at_version(store, migrations::MAX_KNOWN_VERSION);
    }

    /// Seed a store frozen at `version`, omitting later migrations — the
    /// behind-version on-disk state an upgraded binary must heal on open.
    /// `version == MAX_KNOWN_VERSION` yields a fully-migrated current store.
    fn seed_tk_db_at_version(store: &TmpStore, version: u32) {
        std::fs::create_dir_all(store.tk_dir()).unwrap();
        let mut conn = Connection::open(store.db_path()).unwrap();
        conn.execute_batch("pragma foreign_keys = on").unwrap();
        migrations::apply_through(&mut conn, version, "2026-05-09T00:00:00.000Z").unwrap();
    }

    fn fixed_clock() -> crate::clock::FakeClock {
        crate::clock::FakeClock::new(1_778_284_800_000)
    }

    #[test]
    fn open_existing_reports_store_missing_when_db_file_does_not_exist() {
        let store = TmpStore::new("repo");
        let runner = fake_runner_for(&store);
        assert!(matches!(
            open_existing(&runner, &cwd(), &fixed_clock(), Some(&store.data_root)),
            Err(OpenError::StoreMissing)
        ));
    }

    #[test]
    fn open_existing_reports_not_repository_store_when_application_id_mismatches() {
        let store = TmpStore::new("repo");
        std::fs::create_dir_all(store.tk_dir()).unwrap();
        // Plant a foreign SQLite file with no application_id at the
        // Repository Store path.
        let foreign = Connection::open(store.db_path()).unwrap();
        foreign
            .execute_batch("create table other_app(x integer)")
            .unwrap();
        drop(foreign);

        let runner = fake_runner_for(&store);
        assert!(matches!(
            open_existing(&runner, &cwd(), &fixed_clock(), Some(&store.data_root)),
            Err(OpenError::NotRepositoryStore)
        ));
    }

    #[test]
    fn open_existing_reports_from_future_version_when_schema_is_newer() {
        let store = TmpStore::new("repo");
        seed_tk_db(&store);
        // Stamp a synthetic schema_migrations row past MAX_KNOWN_VERSION.
        let conn = Connection::open(store.db_path()).unwrap();
        conn.execute(
            "insert into schema_migrations(version, applied_at) values (?1, ?2)",
            params![999_i64, "2099-01-01T00:00:00.000Z"],
        )
        .unwrap();
        drop(conn);

        let runner = fake_runner_for(&store);
        assert!(matches!(
            open_existing(&runner, &cwd(), &fixed_clock(), Some(&store.data_root)),
            Err(OpenError::FromFutureVersion { recorded: 999 })
        ));
    }

    #[test]
    fn open_existing_returns_ok_for_a_well_formed_repository_store() {
        let store = TmpStore::new("repo");
        seed_tk_db(&store);
        let runner = fake_runner_for(&store);
        let opened = match open_existing(&runner, &cwd(), &fixed_clock(), Some(&store.data_root)) {
            Ok(s) => s,
            Err(e) => panic!("expected Ok, got {e:?}"),
        };
        // Foreign keys pragma is connection-scoped; verify it survived the open.
        let fk: i64 = opened
            .conn()
            .query_row("pragma foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
    }

    #[test]
    fn remote_workflow_lock_reports_contention_and_succeeds_after_drop() {
        let store = TmpStore::new("repo");
        seed_tk_db(&store);
        let first = open_existing(
            &fake_runner_for(&store),
            &cwd(),
            &fixed_clock(),
            Some(&store.data_root),
        )
        .unwrap();
        let second = open_existing(
            &fake_runner_for(&store),
            &cwd(),
            &fixed_clock(),
            Some(&store.data_root),
        )
        .unwrap();
        let first_guard = first.lock_remote_workflow().unwrap();
        assert!(matches!(
            second.lock_remote_workflow(),
            Err(RemoteWorkflowLockError::Busy)
        ));
        drop(first_guard);
        let second_guard = second.lock_remote_workflow().unwrap();
        drop(second_guard);
        assert!(store.tk_dir().join("remote.lock").exists());
    }

    #[test]
    fn remote_workflow_lock_open_failure_is_typed_and_fail_closed() {
        let store = TmpStore::new("repo");
        seed_tk_db(&store);
        std::fs::create_dir(store.tk_dir().join("remote.lock")).unwrap();
        let opened = open_existing(
            &fake_runner_for(&store),
            &cwd(),
            &fixed_clock(),
            Some(&store.data_root),
        )
        .unwrap();

        assert!(matches!(
            opened.lock_remote_workflow(),
            Err(RemoteWorkflowLockError::Open { .. })
        ));
    }

    #[test]
    fn open_existing_upgrades_only_after_the_old_store_closes() {
        let store = TmpStore::new("repo");
        let old_version = migrations::MIGRATION_22.version;
        seed_tk_db_at_version(&store, old_version);
        let cwd = cwd();
        let clock = fixed_clock();

        // An older opener holds this lock even while it waits on the Backend.
        {
            let _guard = super::super::association::lock_store(&store.tk_dir(), false).unwrap();
            let conn = Connection::open(store.db_path()).unwrap();
            let runner = fake_runner_for(&store);
            assert!(matches!(
                open_existing(&runner, &cwd, &clock, Some(&store.data_root)),
                Err(OpenError::UpgradeBusy)
            ));
            assert_eq!(
                migrations::current_version(&conn).unwrap(),
                i64::from(old_version)
            );
        }

        let runner = fake_runner_for(&store);
        crate::store::testing::expect_pointer_reads(&runner, 2);
        let opened = open_existing(&runner, &cwd, &clock, Some(&store.data_root)).unwrap();
        assert_eq!(
            migrations::current_version(opened.conn()).unwrap(),
            i64::from(migrations::MAX_KNOWN_VERSION)
        );
    }

    #[test]
    fn open_existing_maps_a_failed_open_migration_to_migration_failed() {
        // Plant the column migration 3 adds so the upgrade fails rather
        // than the open itself.
        let store = TmpStore::new("repo");
        seed_tk_db_at_version(&store, 2);
        let conn = Connection::open(store.db_path()).unwrap();
        conn.execute_batch("alter table items add column closing_reason text")
            .unwrap();
        drop(conn);

        let runner = fake_runner_for(&store);
        crate::store::testing::expect_pointer_reads(&runner, 1);
        assert!(matches!(
            open_existing(&runner, &cwd(), &fixed_clock(), Some(&store.data_root)),
            Err(OpenError::MigrationFailed(_))
        ));
    }

    #[test]
    fn open_existing_propagates_discovery_failure() {
        // Empty argv prefix matches any git invocation; return a non-zero
        // exit with the canonical "not a git repository" stderr.
        let runner = FakeRunner::new();
        runner.expect(
            &["git", "rev-parse"],
            RunOutput {
                exit_code: 128,
                stdout: Vec::new(),
                stderr: b"fatal: not a git repository\n".to_vec(),
            },
        );
        assert!(matches!(
            open_existing(&runner, &cwd(), &fixed_clock(), None),
            Err(OpenError::DiscoveryFailed(_))
        ));
    }
}
