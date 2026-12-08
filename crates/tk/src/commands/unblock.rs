use std::str::FromStr;

use clap::Args as ClapArgs;

use crate::cli::{CommandError, Deps, Exit};
use crate::commands::blocker::{self, EXTERNAL_PREFIX};
use crate::commands::resolver;
use crate::store::repository::dependency::{self, DependencyEdge, RemoveDependencyError};
use crate::store::repository::external_blocker::{self, Resolution};

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// Display ID or Alias of the Blocked Item.
    #[arg(value_name = "BLOCKED")]
    pub blocked: String,
    /// Blocking Item's Display ID or Alias, or "@slug" from tk show.
    #[arg(value_name = "BLOCKER")]
    blocker: BlockerRef,
}

#[derive(Debug, Clone)]
enum BlockerRef {
    Item(String),
    ExternalId(String),
}

pub fn run(deps: &mut Deps<'_>, args: Args) -> Result<Exit, CommandError> {
    match args.blocker {
        BlockerRef::Item(blocking_arg) => remove_dependency(deps, &args.blocked, &blocking_arg),
        BlockerRef::ExternalId(blocker_id) => resolve_external(deps, &args.blocked, &blocker_id),
    }
}

fn remove_dependency(
    deps: &mut Deps<'_>,
    blocked_arg: &str,
    blocking_arg: &str,
) -> Result<Exit, CommandError> {
    let (mut store, blocked, blocking) =
        blocker::resolve_dependency(deps, blocked_arg, blocking_arg)?;

    match dependency::remove_dependency(
        &mut store,
        deps.clock,
        DependencyEdge {
            blocked_id: &blocked.id,
            blocking_id: &blocking.id,
        },
    ) {
        Ok(()) => {
            let _ = writeln!(
                deps.stdout,
                "Unblocked: {blocked_arg} no longer blocked by {blocking_arg}"
            );
            Ok(Exit::Ok)
        }
        Err(RemoveDependencyError::EndpointMissing) => {
            Err(CommandError::failure("endpoint missing in items table"))
        }
        Err(RemoveDependencyError::Sqlite(err)) => Err(resolver::storage_error(&err)),
        Err(RemoveDependencyError::BackendBinding(err)) => {
            Err(resolver::backend_binding_error(&err))
        }
        Err(RemoveDependencyError::Mutation(err)) => Err(CommandError::failure(format!(
            "failed to append Mutation: {err}"
        ))),
    }
}

fn resolve_external(
    deps: &mut Deps<'_>,
    blocked_arg: &str,
    blocker_id: &str,
) -> Result<Exit, CommandError> {
    let (mut store, blocked) = blocker::resolve_blocked(deps, blocked_arg)?;
    let (resolution, display_id) =
        external_blocker::resolve(&mut store, deps.clock, &blocked.id, blocker_id)
            .map_err(|err| resolver::storage_error(&err))?;
    drop(store);

    let escaped_id = blocker_id.escape_debug();
    match resolution {
        Resolution::Resolved => {
            let _ = writeln!(
                deps.stdout,
                "Resolved External Blocker {EXTERNAL_PREFIX}{escaped_id} on {display_id}"
            );
        }
        Resolution::AlreadyResolved => {
            let _ = writeln!(
                deps.stdout,
                "External Blocker {EXTERNAL_PREFIX}{escaped_id} on {display_id} is already resolved"
            );
        }
        Resolution::NotFound => {
            return Err(CommandError::failure(format!(
                "no External Blocker '{EXTERNAL_PREFIX}{escaped_id}' on {display_id}; see 'tk show {display_id}'"
            )));
        }
    }
    Ok(Exit::Ok)
}

impl FromStr for BlockerRef {
    type Err = String;

    fn from_str(arg: &str) -> Result<Self, Self::Err> {
        match arg.strip_prefix(EXTERNAL_PREFIX) {
            Some("") => Err(format!(
                "expected an External Blocker ID after '{EXTERNAL_PREFIX}'; see 'tk show <BLOCKED>'"
            )),
            Some(id) => Ok(Self::ExternalId(id.to_owned())),
            None => Ok(Self::Item(arg.to_owned())),
        }
    }
}
