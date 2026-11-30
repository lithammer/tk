//! Command-side Repository Store access seam.
//!
//! Every item command runs the same prologue: open the Repository Store,
//! then resolve a Display ID or Alias into an internal stable item ID.
//! This module owns the typed errors that prologue can raise plus the
//! shared [`CommandError`] builders ([`open_error`], [`storage_error`],
//! [`backend_binding_error`]); the
//! per-command not-found phrasing is owned by the command itself, inlined into
//! its own typed error variant.

use std::path::Path;

use thiserror::Error;

use crate::cli::CommandError;
use crate::clock::Clock;
use crate::proc::ProcRunner;
use crate::remote::adapter::Adapter;
use crate::remote::factory::OpenError as AdapterOpenError;
use crate::store::mutations;
use crate::store::repository::containment::ContainmentError;
use crate::store::repository::{self, ResolvedItemRef, Store};
use crate::store::sync::ReadRemoteError;

/// Errors re-exported from the store layer, where the operations that produce
/// them live. [`OpenError`] is turned into a [`CommandError`] by [`open_error`];
/// the resolve errors are matched and rendered by each command.
pub use crate::store::repository::{OpenError, ResolveContainerError};

/// Failure of [`resolve`].
#[derive(Debug, Error)]
pub enum ResolveError {
    #[error("Display ID or Alias not found")]
    NotFound,
    #[error(transparent)]
    Storage(rusqlite::Error),
}

/// Open the Repository Store for a command.
///
/// A thin command-facing alias for [`repository::open_existing`]; the rich
/// [`OpenError`] now flows straight through (commands hand it to
/// [`open_error`] without inspecting variants).
pub fn open_for_command<R: ProcRunner + ?Sized>(
    runner: &R,
    cwd: &Path,
    clock: &dyn Clock,
    data_root: Option<&Path>,
) -> Result<Store, OpenError> {
    repository::open_existing(runner, cwd, clock, data_root)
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
    opened: Result<Option<Box<dyn Adapter + '_>>, AdapterOpenError>,
) -> Result<Box<dyn Adapter + '_>, CommandError> {
    match opened {
        Ok(Some(adapter)) => Ok(adapter),
        Ok(None) => Err(no_remote()),
        Err(AdapterOpenError::Remote(ReadRemoteError::Storage(err))) => Err(storage_error(&err)),
        Err(err) => Err(CommandError::failure(err)),
    }
}

pub(crate) fn no_remote() -> CommandError {
    CommandError::failure("no Remote configured; run 'tk remote set <kind>' first")
}

/// Build the [`CommandError`] for an [`OpenError`]. The body is the
/// stable user-facing line minus the `tk <command>:` frame, which the seam
/// supplies. The phrasing is identical across commands.
#[must_use]
pub fn open_error(err: &OpenError) -> CommandError {
    match err {
        // SQLite faults route through the busy-aware storage classifier; every
        // other variant's `Display` is already the stable user-facing body
        // (including DiscoveryFailed, which forwards git's own message).
        OpenError::Sqlite(e) => storage_error(e),
        // An open-time migration failure surfaces its static line plus the
        // underlying SQLite cause (matching the storage-error shape), so the
        // upgrade fault is not reduced to a bare headline.
        OpenError::MigrationFailed(e) => CommandError::failure(format!("{err}\n{e}")),
        // Same shape: the refusal headline plus the underlying cause, so the
        // user can tell a full disk from an unwritable directory (ADR-0048).
        OpenError::BackupFailed(e) => CommandError::failure(format!("{err}\n{e}")),
        // Exhaustive on purpose: every variant left here renders as its own
        // `Display` and carries no inner cause to lose. A catch-all would let
        // the next variant that *does* carry one fall through and drop it.
        OpenError::Association(_)
        | OpenError::DiscoveryFailed(_)
        | OpenError::StoreMissing
        | OpenError::NotRepositoryStore
        | OpenError::FromFutureVersion
        | OpenError::UpgradeBusy
        | OpenError::MigrationForeignKeyCheck(_) => CommandError::failure(format!("{err}")),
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
