//! Open or initialize the Repository Store and resolve Display IDs or Aliases.

use std::borrow::Cow;
use std::io::Write;
use std::path::Path;

use thiserror::Error;

use crate::cli::{CommandError, Deps};
use crate::git::discovery;
use crate::remote::adapter::Adapter;
use crate::store::initialize::{self, Initialized, Mode};
use crate::store::mutations;
use crate::store::repository::containment::ContainmentError;
use crate::store::repository::{self, OpenError, ResolvedItemRef, Store};
use crate::store::sync::ReadRemoteError;

pub use crate::store::repository::ResolveContainerError;

/// Failure of [`resolve`].
#[derive(Debug, Error)]
pub enum ResolveError {
    #[error("Display ID or Alias not found")]
    NotFound,
    #[error(transparent)]
    Storage(rusqlite::Error),
}

/// Print the Store Backup notice even if opening the Store fails after
/// writing the backup.
pub fn open_for_command(deps: &mut Deps<'_>) -> Result<Store, CommandError> {
    let mut backup_path = None;
    let result = repository::open_existing_recording_backup(
        deps.runner,
        deps.cwd,
        deps.clock,
        deps.data_root,
        &mut backup_path,
    );
    report_backup(deps.stderr, backup_path.as_deref());
    result.map_err(open_error)
}

pub(super) fn initialize_for_command(
    deps: &mut Deps<'_>,
    mode: Mode<'_>,
) -> Result<Initialized, CommandError> {
    let paths = discovery::discover_paths(deps.runner, deps.cwd)
        .map_err(OpenError::from)
        .map_err(open_error)?;
    let mut backup_path = None;
    let result = initialize::initialize(
        deps.runner,
        deps.cwd,
        deps.clock,
        deps.rng,
        deps.data_root,
        &paths,
        initialize::Options {
            mode,
            observe: deps.migration_boundary,
            backup_path: &mut backup_path,
        },
    );
    report_backup(deps.stderr, backup_path.as_deref());
    result.map_err(open_error)
}

/// Call after releasing the exclusive locks so other commands can open
/// the Store while stderr is blocked.
fn report_backup(stderr: &mut dyn Write, path: Option<&Path>) {
    let Some(path) = path else {
        return;
    };
    let text = path.to_string_lossy();
    let display = if text
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        Cow::Owned(format!("\"{}\"", text.escape_debug()))
    } else {
        text
    };
    // Keep the prefix and path together when processes share a stderr pipe.
    let notice = format!("tk: Store Backup written to {display}\n");
    let _ = stderr.write_all(notice.as_bytes());
}

/// Resolve a Display ID or Alias against an opened store.
pub fn resolve(store: &Store, arg: &str) -> Result<ResolvedItemRef, ResolveError> {
    match repository::resolve_item_ref(store.conn(), arg) {
        Ok(Some(r)) => Ok(r),
        Ok(None) => Err(ResolveError::NotFound),
        Err(err) => Err(ResolveError::Storage(err)),
    }
}

/// Resolve a Display ID or Alias that must refer to a Container.
pub fn resolve_container(
    store: &Store,
    arg: &str,
) -> Result<ResolvedItemRef, ResolveContainerError> {
    repository::resolve_as_container(store.conn(), arg)
}

pub(crate) fn require_adapter(
    opened: Result<Option<Box<dyn Adapter + '_>>, ReadRemoteError>,
) -> Result<Box<dyn Adapter + '_>, CommandError> {
    match opened {
        Ok(Some(adapter)) => Ok(adapter),
        Ok(None) => Err(no_remote()),
        Err(ReadRemoteError::Storage(err)) => Err(storage_error(&err)),
        Err(err) => Err(CommandError::failure(err)),
    }
}

pub(crate) fn no_remote() -> CommandError {
    CommandError::failure("no Remote configured; run 'tk remote set <kind>' first")
}

/// Give Store-open failures the same wording across commands.
#[must_use]
fn open_error(err: OpenError) -> CommandError {
    match &err {
        OpenError::Sqlite(e) => storage_error(e),
        // Keep the cause so users can act on failures such as a full disk.
        OpenError::MigrationFailed(e) => CommandError::failure(format_args!("{err}\n{e}")),
        OpenError::BackupFailed(e) => CommandError::failure(format_args!("{err}\n{e}")),
        // List the variants so a new error cannot silently lose its cause.
        OpenError::Association(_)
        | OpenError::DiscoveryFailed(_)
        | OpenError::StoreMissing
        | OpenError::NotRepositoryStore
        | OpenError::FromFutureVersion { .. }
        | OpenError::UpgradeBusy
        | OpenError::MigrationForeignKeyCheck(_) => CommandError::failure(err),
    }
}

/// Build the [`CommandError`] for a Parent Argument the Containment depth cap
/// refuses (ADR-0055). The refusal's own text is the body.
#[must_use]
pub fn containment_error(err: &ContainmentError) -> CommandError {
    match err {
        ContainmentError::Sqlite(e) => storage_error(e),
        ContainmentError::HoldsItself
        | ContainmentError::ContainerHeldByTicket { .. }
        | ContainmentError::TicketHoldsTickets { .. }
        | ContainmentError::WaitsOnContainer { .. } => CommandError::failure(err.to_string()),
    }
}

/// Build the [`CommandError`] for a Repository Store storage error.
///
/// `SQLITE_BUSY` / `SQLITE_LOCKED` get the "retry the command" line;
/// everything else falls through to `failed to read Repository Store`
/// followed by the underlying error's `Display`.
#[must_use]
pub fn storage_error(err: &rusqlite::Error) -> CommandError {
    if is_busy_error(err) {
        CommandError::failure("Repository Store is busy; retry the command")
    } else {
        CommandError::failure(format!("failed to read Repository Store\n{err}"))
    }
}

/// Build the [`CommandError`] for a failed Backend Binding read (ADR-0036).
///
/// Every write path that gates a Mutation on Backend Binding can hit this. Only
/// the SQLite arm is an ordinary storage fault; a `promote_*` payload that does
/// not decode, or a backend-Origin Item with no Backend, is Repository Store
/// corruption and says so.
#[must_use]
pub fn backend_binding_error(err: &mutations::BackendBindingError) -> CommandError {
    match err {
        mutations::BackendBindingError::Sqlite(e) => storage_error(e),
        corruption => CommandError::failure(format!("Repository Store corruption: {corruption}")),
    }
}

/// Whether a Repository Store error is transient contention the operator can
/// resolve by retrying, rather than a fault to report. The single definition
/// of "retryable" for every command that classifies a storage failure.
#[must_use]
pub fn is_busy_error(err: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode;
    if let rusqlite::Error::SqliteFailure(inner, _) = err {
        return matches!(
            inner.code,
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
        );
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Writes(Vec<Vec<u8>>);

    impl Write for Writes {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.push(bytes.to_vec());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn backup_notice_escapes_paths_and_writes_one_record() {
        for (path, line) in [
            (
                "backup with spaces.db",
                "tk: Store Backup written to backup with spaces.db\n",
            ),
            (
                "backup\n\x1b.db",
                "tk: Store Backup written to \"backup\\n\\u{1b}.db\"\n",
            ),
            (
                "backup\u{2028}\u{2029}.db",
                "tk: Store Backup written to \"backup\\u{2028}\\u{2029}.db\"\n",
            ),
        ] {
            let mut writer = Writes::default();
            report_backup(&mut writer, Some(Path::new(path)));
            assert_eq!(writer.0, [line.as_bytes()], "notice for {path:?}");
        }
    }
}
