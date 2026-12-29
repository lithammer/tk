//! Configure or show the Remote.

use clap::{Args as ClapArgs, Subcommand};

use crate::cli::{CommandError, Deps, Exit};
use crate::commands::promote::{
    ApplyingGuidance, applying_guidance, cancellation_dependency_guidance,
};
use crate::commands::resolver;
use crate::domain::backend_kind::BackendKind;
use crate::domain::jira_remote::JiraRemote;
use crate::store::promotion::OrderedRecovery;
use crate::store::sync::{
    self as store_sync, BackendCohortError, ClearRemoteError, ReadRemoteError, RemoteConfig,
    SetRemoteError, SetRemoteOutcome,
};

/// Flags for `tk remote`; absent a subcommand, the command shows the Remote.
#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub subcommand: Option<Sub>,
}

#[derive(Debug, Subcommand)]
pub enum Sub {
    /// Configure GitHub or one Jira site and project.
    Set(SetArgs),
    /// Remove the configured Remote.
    Clear,
}

/// Flags for `tk remote set`.
#[derive(Debug, Default, ClapArgs)]
pub struct SetArgs {
    /// Backend kind (github or jira).
    #[arg(value_name = "KIND")]
    pub kind: String,
    /// Jira site hostname, such as example.atlassian.net.
    #[arg(long, value_name = "HOST")]
    pub site: Option<String>,
    /// Jira project key, such as PROJ.
    #[arg(long, value_name = "KEY")]
    pub project: Option<String>,
    /// Exact name of a Jira status in the Done category.
    #[arg(long, value_name = "NAME")]
    pub done_status: Option<String>,
}

pub fn run(deps: &mut Deps<'_>, args: Args) -> Result<Exit, CommandError> {
    match args.subcommand {
        Some(Sub::Set(set)) => run_set(deps, set),
        Some(Sub::Clear) => run_clear(deps),
        None => run_show(deps),
    }
}

fn run_set(deps: &mut Deps<'_>, args: SetArgs) -> Result<Exit, CommandError> {
    let config = parse_config(args)?;
    let mut store = resolver::open_for_command(deps)?;
    let now = deps.clock.now_iso();
    let _workflow = store
        .lock_remote_workflow()
        .map_err(CommandError::failure)?;
    let action = match store_sync::set_remote(store.conn_mut(), &config, &now) {
        Ok(SetRemoteOutcome::Configured) => "Configured Remote",
        Ok(SetRemoteOutcome::Updated) => "Updated Remote",
        Ok(SetRemoteOutcome::Unchanged) => "Remote already configured",
        Err(
            SetRemoteError::Storage(err)
            | SetRemoteError::BackendCohort(BackendCohortError::Storage(err)),
        ) => return Err(resolver::storage_error(&err)),
        Err(other) => return Err(CommandError::failure(other)),
    };
    let _ = writeln!(deps.stdout, "{action}: {config}");
    Ok(Exit::Ok)
}

fn parse_config(args: SetArgs) -> Result<RemoteConfig, CommandError> {
    let SetArgs {
        kind,
        site,
        project,
        done_status,
    } = args;
    match kind.parse::<BackendKind>() {
        Ok(BackendKind::Github) => {
            if site.is_some() || project.is_some() || done_status.is_some() {
                return Err(CommandError::usage(
                    "--site, --project and --done-status apply to Jira Remotes",
                ));
            }
            Ok(RemoteConfig::Github)
        }
        Ok(BackendKind::Jira) => {
            let (Some(site), Some(project), Some(done_status)) = (site, project, done_status)
            else {
                return Err(CommandError::usage(
                    "Jira Remote requires --site, --project and --done-status",
                ));
            };
            JiraRemote::new(&site, &project, &done_status)
                .map(RemoteConfig::Jira)
                .map_err(CommandError::usage)
        }
        Err(_) => Err(CommandError::usage(format!(
            "unknown backend kind '{kind}'; expected 'github' or 'jira'"
        ))),
    }
}

fn run_clear(deps: &mut Deps<'_>) -> Result<Exit, CommandError> {
    let mut store = resolver::open_for_command(deps)?;
    let _workflow = store
        .lock_remote_workflow()
        .map_err(CommandError::failure)?;
    match store_sync::clear_remote(store.conn_mut()) {
        Ok(()) => {
            let _ = writeln!(deps.stdout, "Cleared the configured Remote.");
            Ok(Exit::Ok)
        }
        Err(ClearRemoteError::Storage(err)) => Err(resolver::storage_error(&err)),
        Err(ClearRemoteError::ApplyingMutation(applying)) => {
            let sequence = applying.sequence;
            Err(CommandError::failure(
                match applying_guidance(&applying, "<id>") {
                    ApplyingGuidance::Message(guidance) => {
                        format!("{applying}; resolve it before clearing the Remote\n{guidance}")
                    }
                    ApplyingGuidance::Ordered(OrderedRecovery::ReconcileOrRetry) => format!(
                        "Mutation {sequence} has an indeterminate Backend creation outcome; resolve it before clearing the Remote. Run 'tk promote reconcile <id> <backend-key>' if the Backend object exists, 'tk promote retry <id>' only when creating it again is safe, or 'tk promote cancel <id>' to withdraw the Promotion Operation, leaving any object it created untracked"
                    ),
                    ApplyingGuidance::Ordered(OrderedRecovery::BlockedByEarlier {
                        blocker_sequence: earlier,
                    }) => format!(
                        "Mutation {sequence} has an indeterminate Backend creation outcome; resolve it before clearing the Remote. Mutation {earlier} must resolve before this Promotion can be reconciled or retried. Inspect the Promotion with 'tk sync log {sequence}', and use 'tk promote cancel <id>' to withdraw the Promotion Operation, leaving any object it created untracked"
                    ),
                },
            ))
        }
        Err(
            ref error @ ClearRemoteError::WouldOrphanPromotion {
                count,
                promotion,
                ref cancellation,
            },
        ) => {
            let message = cancellation_dependency_guidance(cancellation).map_or_else(
                || error.to_string(),
                |blocked| format!(
                    "{count} pending or failed Mutation(s) would be orphaned, including Promotion Mutation {promotion}; resolve them before clearing the Remote.\n{blocked}"
                ),
            );
            Err(CommandError::failure(message))
        }
        Err(other) => Err(CommandError::failure(other)),
    }
}

fn run_show(deps: &mut Deps<'_>) -> Result<Exit, CommandError> {
    let store = resolver::open_for_command(deps)?;
    match store_sync::configured_remote(store.conn()) {
        Ok(Some(config)) => {
            let _ = writeln!(deps.stdout, "Remote: {config}");
            Ok(Exit::Ok)
        }
        // An absent Remote is a query result, not a failure.
        Ok(None) => {
            let _ = writeln!(deps.stdout, "No Remote configured.");
            Ok(Exit::Ok)
        }
        Err(ReadRemoteError::Storage(err)) => Err(resolver::storage_error(&err)),
        Err(other) => Err(CommandError::failure(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testing::{Harness, cwd, expect_git, seed_store};
    use crate::domain::mutation_state::MutationState;
    use crate::domain::mutation_type::MutationType;
    use crate::domain::origin::Origin;
    use crate::store::testing::{
        FixtureItem, FixtureMutation, TmpStore, insert_fixture_item, insert_fixture_mutation,
    };
    use rusqlite::Connection;

    /// Drive `run` and frame any returned error exactly as the dispatch seam
    /// does (`tk remote: <body>`), so a test asserts the framed bytes.
    fn run_rendered(h: &mut Harness<'_>, args: Args) -> Exit {
        let mut deps = h.deps();
        match run(&mut deps, args) {
            Ok(exit) => exit,
            Err(err) => {
                let exit = err.exit();
                err.render(deps.stderr, "remote", deps.styler.for_stderr());
                exit
            }
        }
    }

    fn set_args(kind: &str) -> Args {
        Args {
            subcommand: Some(Sub::Set(SetArgs {
                kind: kind.into(),
                ..SetArgs::default()
            })),
        }
    }

    fn show_args() -> Args {
        Args { subcommand: None }
    }

    fn clear_args() -> Args {
        Args {
            subcommand: Some(Sub::Clear),
        }
    }

    #[test]
    fn set_github_configures_empty_remote_and_zero_cursor() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        let code = run_rendered(&mut h, set_args("github"));
        assert_eq!(code, Exit::Ok);
        assert!(
            String::from_utf8(h.stdout)
                .unwrap()
                .contains("Configured Remote: github")
        );

        let conn = Connection::open(store.db_path()).unwrap();
        let (kind, config): (String, String) = conn
            .query_row(
                "select backend_kind, config_json from remotes where name = 'primary'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "github");
        assert_eq!(config, "{}", "v1 GitHub Remote stores no repo (ADR-0033)");
        let cursor: i64 = conn
            .query_row(
                "select last_applied_sequence from sync_cursors where remote_name = 'primary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cursor, 0);
    }

    #[test]
    fn set_github_twice_is_idempotent() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();

        {
            let mut h = Harness::new(&cwd_path, &store);
            expect_git(&h, &store);
            assert_eq!(run_rendered(&mut h, set_args("github")), Exit::Ok);
        }
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        let code = run_rendered(&mut h, set_args("github"));
        assert_eq!(code, Exit::Ok);
        assert!(
            String::from_utf8(h.stdout)
                .unwrap()
                .contains("Remote already configured: github")
        );

        let conn = Connection::open(store.db_path()).unwrap();
        let count: i64 = conn
            .query_row("select count(*) from remotes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "idempotent set keeps one Remote row");
    }

    #[test]
    fn set_jira_without_configuration_is_refused_as_usage() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        // Opening the Store here would hide missing arguments behind a Store error.

        let code = run_rendered(&mut h, set_args("jira"));
        assert_eq!(code, Exit::Usage);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains("tk remote: Jira Remote requires --site, --project and --done-status"),
            "stderr={stderr:?}"
        );
    }

    #[test]
    fn set_unknown_kind_is_refused_as_usage() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);

        let code = run_rendered(&mut h, set_args("gitlab"));
        assert_eq!(code, Exit::Usage);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr
                .contains("tk remote: unknown backend kind 'gitlab'; expected 'github' or 'jira'"),
            "stderr={stderr:?}"
        );
    }

    #[test]
    fn show_unconfigured_prints_none_at_exit_zero() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        let code = run_rendered(&mut h, show_args());
        assert_eq!(code, Exit::Ok);
        assert!(
            String::from_utf8(h.stdout)
                .unwrap()
                .contains("No Remote configured.")
        );
    }

    #[test]
    fn show_configured_prints_kind_only() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        {
            let mut h = Harness::new(&cwd_path, &store);
            expect_git(&h, &store);
            run_rendered(&mut h, set_args("github"));
        }

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        let code = run_rendered(&mut h, show_args());
        assert_eq!(code, Exit::Ok);
        assert_eq!(
            String::from_utf8(h.stdout).unwrap(),
            "Remote: github\n",
            "show is kind-only"
        );
    }

    #[test]
    fn clear_unconfigured_refuses() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        let code = run_rendered(&mut h, clear_args());
        assert_eq!(code, Exit::Failure);
        assert!(
            String::from_utf8(h.stderr)
                .unwrap()
                .contains("tk remote: no Remote configured")
        );
    }

    #[test]
    fn clear_removes_configured_remote() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        {
            let mut h = Harness::new(&cwd_path, &store);
            expect_git(&h, &store);
            run_rendered(&mut h, set_args("github"));
        }

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        let code = run_rendered(&mut h, clear_args());
        assert_eq!(code, Exit::Ok);
        assert!(
            String::from_utf8(h.stdout)
                .unwrap()
                .contains("Cleared the configured Remote.")
        );

        let conn = Connection::open(store.db_path()).unwrap();
        let remotes: i64 = conn
            .query_row("select count(*) from remotes", [], |r| r.get(0))
            .unwrap();
        let cursors: i64 = conn
            .query_row("select count(*) from sync_cursors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remotes, 0);
        assert_eq!(cursors, 0, "the Sync Cursor is removed with the Remote");
    }

    #[test]
    fn clear_refuses_when_pending_mutation_would_be_orphaned() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        // A backend Ticket with a pending Mutation: clearing would orphan it.
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "gh-1",
                title: "T",
                origin: Origin::Backend,
                backend_kind: Some("github"),
                backend_key: Some("1"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"A","body":""}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();
        drop(conn);

        let cwd_path = cwd();
        {
            let mut h = Harness::new(&cwd_path, &store);
            expect_git(&h, &store);
            run_rendered(&mut h, set_args("github"));
        }

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        let code = run_rendered(&mut h, clear_args());
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains("pending or failed Mutation"),
            "stderr={stderr:?}"
        );
        assert!(
            stderr.contains("tk sync --skip <mutation-id>"),
            "an ordinary Mutation really is Sync Skip's to curate, stderr={stderr:?}"
        );

        // The Remote survives a refused clear.
        let conn = Connection::open(store.db_path()).unwrap();
        let remotes: i64 = conn
            .query_row("select count(*) from remotes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remotes, 1);
    }

    #[test]
    fn clear_refused_by_a_promotion_recommends_cancellation_not_skip() {
        // Sync Skip refuses a Promotion, so naming it here would send the
        // operator to the operation that just refused (ADR-0039).
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "tk-1",
                title: "Local work",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"Local work","body":"","backend_kind":"github"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"rejected"}"#),
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();
        drop(conn);

        let cwd_path = cwd();
        {
            let mut h = Harness::new(&cwd_path, &store);
            expect_git(&h, &store);
            run_rendered(&mut h, set_args("github"));
        }

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        let code = run_rendered(&mut h, clear_args());
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains("tk promote cancel <id>"),
            "stderr={stderr:?}"
        );
        assert!(!stderr.contains("--skip"), "stderr={stderr:?}");
    }
}
