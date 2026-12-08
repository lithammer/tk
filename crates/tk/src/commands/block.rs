use clap::Args as ClapArgs;

use crate::cli::{CommandError, Deps, Exit};
use crate::commands::blocker::{self, EXTERNAL_PREFIX};
use crate::commands::resolver;
use crate::store::repository::dependency::{self, AddDependencyError, DependencyEdge};
use crate::store::repository::external_blocker::{self, AddError, Reason};

#[derive(Debug, ClapArgs)]
#[command(
    group(clap::ArgGroup::new("source").required(true).args(["blocking", "external"])),
    override_usage = "tk block <BLOCKED> <BLOCKING>\n       tk block <BLOCKED> --external <REASON>"
)]
pub struct Args {
    /// Display ID or Alias of the Blocked Item.
    #[arg(value_name = "BLOCKED")]
    pub blocked: String,
    /// Display ID or Alias of the Blocking Item.
    #[arg(value_name = "BLOCKING")]
    blocking: Option<String>,
    /// Record an External Blocker in the Repository Store.
    #[arg(long, value_name = "REASON")]
    external: Option<Reason>,
}

pub fn run(deps: &mut Deps<'_>, args: Args) -> Result<Exit, CommandError> {
    let Args {
        blocked: blocked_arg,
        blocking,
        external,
    } = args;
    if let Some(reason) = external {
        return add_external(deps, &blocked_arg, &reason);
    }
    let blocking_arg = blocking.expect("clap requires a source");
    let (mut store, blocked, blocking) =
        blocker::resolve_dependency(deps, &blocked_arg, &blocking_arg)?;

    match dependency::add_dependency(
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
                "Blocked: {blocked_arg} blocked by {blocking_arg}"
            );
            Ok(Exit::Ok)
        }
        Err(AddDependencyError::EndpointMissing) => {
            Err(CommandError::failure("endpoint missing in items table"))
        }
        Err(AddDependencyError::BlockedDone) => Err(CommandError::failure(format!(
            "blocked '{blocked_arg}' is done"
        ))),
        Err(AddDependencyError::BlockingDone) => Err(CommandError::failure(format!(
            "blocking '{blocking_arg}' is done"
        ))),
        Err(err @ AddDependencyError::Cycle { .. }) => Err(CommandError::failure(err.to_string())),
        Err(AddDependencyError::BackendBlockedLocalBlocking) => {
            Err(CommandError::failure(format!(
                "Backend blocked '{blocked_arg}' cannot depend on Local blocking item '{blocking_arg}'"
            )))
        }
        Err(AddDependencyError::BackendKindMismatch) => Err(CommandError::failure(format!(
            "Backend blocked '{blocked_arg}' cannot depend on blocking item '{blocking_arg}' from another Backend kind"
        ))),
        Err(AddDependencyError::Sqlite(err)) => Err(resolver::storage_error(&err)),
        Err(AddDependencyError::BackendBinding(err)) => Err(resolver::backend_binding_error(&err)),
        Err(AddDependencyError::Mutation(err)) => Err(CommandError::failure(format!(
            "failed to append Mutation: {err}"
        ))),
    }
}

fn add_external(
    deps: &mut Deps<'_>,
    blocked_arg: &str,
    reason: &Reason,
) -> Result<Exit, CommandError> {
    let (mut store, blocked) = blocker::resolve_blocked(deps, blocked_arg)?;
    let added =
        external_blocker::add(&mut store, deps.clock, &blocked.id, reason).map_err(|error| {
            match error {
                AddError::Done => CommandError::failure(format!("blocked '{blocked_arg}' is done")),
                AddError::Storage(err) => resolver::storage_error(&err),
            }
        })?;
    drop(store);
    let _ = writeln!(
        deps.stdout,
        "Added External Blocker {EXTERNAL_PREFIX}{} to {}",
        added.slug, added.display_id
    );
    Ok(Exit::Ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testing::{Harness, cwd, expect_git, seed_store};
    use crate::store::testing::{FixtureItem, TmpStore, insert_fixture_item};

    /// Drive `run` and frame any returned error as the dispatch seam does
    /// (`tk block: <body>`), so a test asserts the framed bytes.
    fn run_rendered(h: &mut Harness<'_>, args: Args) -> Exit {
        let mut deps = h.deps();
        match run(&mut deps, args) {
            Ok(exit) => exit,
            Err(err) => {
                let exit = err.exit();
                err.render(deps.stderr, "block", deps.styler.for_stderr());
                exit
            }
        }
    }

    #[test]
    fn block_renders_dependency_confirmation() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocker",
                display: "tk-1",
                title: "B",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocked",
                display: "tk-2",
                title: "C",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        drop(conn);

        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        let code = run_rendered(
            &mut h,
            Args {
                blocked: "tk-2".into(),
                blocking: Some("tk-1".into()),
                external: None,
            },
        );
        assert_eq!(code, Exit::Ok);
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert!(stdout.contains("Blocked: tk-2 blocked by tk-1"));
    }

    #[test]
    fn block_self_dependency_is_refused() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "tk-1",
                title: "T",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        drop(conn);

        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        let code = run_rendered(
            &mut h,
            Args {
                blocked: "tk-1".into(),
                blocking: Some("tk-1".into()),
                external: None,
            },
        );
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(stderr.contains("tk block: an item cannot block itself"));
    }
}
