//! Shared Item lookup and External Blocker syntax for the CLI.

use crate::cli::{CommandError, Deps};
use crate::commands::resolver;
use crate::store::repository::{ResolvedItemRef, Store};

// Item Display IDs and Aliases cannot contain this prefix.
pub(super) const EXTERNAL_PREFIX: char = '@';

pub(super) fn resolve_dependency(
    deps: &mut Deps<'_>,
    blocked_arg: &str,
    blocking_arg: &str,
) -> Result<(Store, ResolvedItemRef, ResolvedItemRef), CommandError> {
    let (store, blocked) = resolve_blocked(deps, blocked_arg)?;
    let blocking = resolve_item(&store, blocking_arg, "blocking")?;

    if blocked.id == blocking.id {
        return Err(CommandError::failure("an item cannot block itself"));
    }

    Ok((store, blocked, blocking))
}

pub(super) fn resolve_blocked(
    deps: &mut Deps<'_>,
    arg: &str,
) -> Result<(Store, ResolvedItemRef), CommandError> {
    let store = resolver::open_for_command(deps)?;
    let blocked = resolve_item(&store, arg, "blocked")?;
    Ok((store, blocked))
}

fn resolve_item(store: &Store, arg: &str, role: &str) -> Result<ResolvedItemRef, CommandError> {
    resolver::resolve(store, arg).map_err(|err| match err {
        resolver::ResolveError::NotFound => {
            let escaped = arg.escape_debug();
            CommandError::failure(format!(
                "{role} '{escaped}' is not a known Display ID or Alias"
            ))
        }
        resolver::ResolveError::Storage(err) => resolver::storage_error(&err),
    })
}
