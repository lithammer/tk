//! `tk detach` — remove a concrete Backend Binding while keeping the same
//! Item as local work (ADR-0047).

use clap::Args as ClapArgs;

use crate::cli::{CommandError, Deps, Exit};
use crate::commands::promote::{
    ApplyingGuidance, applying_guidance, cancellation_dependency_guidance,
};
use crate::commands::resolver;
use crate::store::promotion::{
    CancellationDependencies, OrderedRecovery, PromotionRecovery, UnresolvedPromotion,
};
use crate::store::repository::detach;

/// Flags for `tk detach`.
#[derive(Debug, ClapArgs)]
pub struct Args {
    /// Display ID or Alias of the Backend Item to detach.
    #[arg(value_name = "ID")]
    pub id: String,
    /// Use one of this Item's Aliases if its former local Display ID is ambiguous.
    #[arg(long, value_name = "ALIAS")]
    pub local_id: Option<String>,
}

/// Run `tk detach <id>` without opening a Backend Adapter.
pub fn run(deps: &mut Deps<'_>, args: Args) -> Result<Exit, CommandError> {
    let mut store = resolver::open_for_command(deps)?;
    let _workflow = store
        .lock_remote_workflow()
        .map_err(CommandError::failure)?;
    let report = detach::detach(
        &mut store,
        &args.id,
        args.local_id.as_deref(),
        &deps.clock.now_iso(),
    )
    .map_err(|err| detach_error(err, &args.id))?;
    let _ = writeln!(
        deps.stdout,
        "Detached: Backend {} {} → Local {} {}",
        report.item_class.label(),
        report.backend_display_id,
        report.item_class.label(),
        report.local_display_id,
    );
    let _ = writeln!(
        deps.stdout,
        "Backend object left unchanged: {}",
        report.backend_key
    );
    // Lost Backend intent is never a count: the user chose Detach, not the
    // withdrawal of these Mutations (ADR-0047).
    for mutation in &report.withdrawn {
        let _ = writeln!(
            deps.stdout,
            "Withdrew {} for {} (Mutation {})",
            mutation.mutation_type, mutation.target_display_id, mutation.sequence
        );
    }
    Ok(Exit::Ok)
}

fn promotion_remedy(promotion: &UnresolvedPromotion) -> String {
    let target = &promotion.display_id;
    match &promotion.recovery {
        PromotionRecovery::Indeterminate(applying) => match applying_guidance(applying, target) {
            ApplyingGuidance::Message(guidance) => format!(
                "Its Backend creation outcome was never observed.\n{guidance}\nAfter the Promotion resolves, detach again."
            ),
            ApplyingGuidance::Ordered(OrderedRecovery::ReconcileOrRetry) => format!(
                "Its Backend creation outcome was never observed: use 'tk promote reconcile {target} <backend-key>' if the Backend object exists, \
                 'tk promote retry {target}' only when creating it again is safe, or 'tk promote cancel {target}' to withdraw the Promotion Operation, \
                 leaving any object it created untracked. Then detach again."
            ),
            ApplyingGuidance::Ordered(OrderedRecovery::BlockedByEarlier {
                blocker_sequence: earlier,
            }) => format!(
                "Its Backend creation outcome was never observed, and Mutation {earlier} must resolve before this Promotion can be reconciled or retried. \
                 Use 'tk promote cancel {target}' to withdraw the Promotion Operation, leaving any object it created untracked. Then detach again."
            ),
        },
        PromotionRecovery::AwaitingSync {
            sequence,
            sync_blocker,
            cancellation,
        } => {
            let cancellation_guidance = cancellation_dependency_guidance(cancellation).map(|guidance| {
                if matches!(cancellation, CancellationDependencies::Blocked(_)) {
                    format!("{guidance}\nThen run 'tk promote cancel {target}' before detaching again.")
                } else {
                    format!("{guidance}\nAfter the Promotion resolves, detach again.")
                }
            });
            match (sync_blocker, cancellation_guidance) {
                (None, None) => format!(
                    "Run 'tk sync' to let Mutation {sequence} resolve, or 'tk promote cancel {target}' to withdraw the Promotion Operation. Then detach again."
                ),
                (Some(applying), None) => format!(
                    "Mutation {applying} has an indeterminate Backend creation outcome and stops sync. Inspect it with 'tk sync log {applying}'. \
                     To withdraw the Promotion Operation, use 'tk promote cancel {target}', then detach again."
                ),
                (None, Some(guidance)) => {
                    format!("Run 'tk sync' to let Mutation {sequence} resolve.\n{guidance}")
                }
                (Some(applying), Some(guidance)) => format!(
                    "Mutation {applying} has an indeterminate Backend creation outcome and stops sync. Inspect it with 'tk sync log {applying}'.\n{guidance}"
                ),
            }
        }
    }
}

fn detach_error(err: detach::DetachError, id: &str) -> CommandError {
    match err {
        detach::DetachError::NotFound => {
            CommandError::failure(format!("'{id}' is not a known Display ID or Alias"))
        }
        detach::DetachError::Local => CommandError::failure(format!(
            "'{id}' is already a Local Item; only Backend Items can be detached"
        )),
        detach::DetachError::PendingPromotion(cancellation) => {
            CommandError::failure(match cancellation_dependency_guidance(&cancellation) {
                Some(guidance) if matches!(cancellation, CancellationDependencies::Blocked(_)) => {
                    format!(
                        "'{id}' is a Pending Promotion.\n{guidance}\nThen run 'tk promote cancel {id}'."
                    )
                }
                Some(guidance) => format!("'{id}' is a Pending Promotion.\n{guidance}"),
                None => {
                    format!("'{id}' is a Pending Promotion; use 'tk promote cancel {id}' instead")
                }
            })
        }
        detach::DetachError::LegacyAliasChoice { aliases } => CommandError::failure(format!(
            "'{id}' has ambiguous local Display ID provenance. Choose one of its Aliases ({}) with 'tk detach {id} --local-id <alias>'",
            aliases.join(", ")
        )),
        detach::DetachError::UnexpectedLocalId => CommandError::failure(format!(
            "'{id}' does not have ambiguous local Display ID provenance. Run 'tk detach {id}' without --local-id"
        )),
        detach::DetachError::UnresolvedPromotionOperation {
            sequence,
            mutation_type,
            promotion,
        } => CommandError::failure(format!(
            "cannot detach '{id}': Mutation {sequence} ({mutation_type}) belongs to the Promotion Operation of {}, \
             whose Promotion is unresolved.\n{}",
            promotion.display_id,
            promotion_remedy(&promotion)
        )),
        detach::DetachError::BackendBlockedByDetached {
            display_id,
            item_class,
            detached_item_class,
        } => CommandError::failure(format!(
            "cannot detach '{id}': Backend {} '{display_id}' would remain blocked by a Local {}; remove the Dependency first",
            item_class.label(),
            detached_item_class.label()
        )),
        detach::DetachError::DisplayPrefixMissing => CommandError::failure(
            "Repository Store is missing the display_prefix seed (run 'tk init')",
        ),
        detach::DetachError::BackendBinding(err) => resolver::backend_binding_error(&err),
        err @ (detach::DetachError::InvalidDisplayProvenance(_)
        | detach::DetachError::Transition(_)
        | detach::DetachError::Sequence(_)) => {
            CommandError::failure(format!("Repository Store corruption: {err}"))
        }
        detach::DetachError::Storage(err) => resolver::storage_error(&err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::show;
    use crate::commands::testing::{Harness, cwd, expect_git, seed_store};
    use crate::domain::backend_operation::BackendItemIdentity;
    use crate::domain::item_class::ItemClass;
    use crate::domain::mutation_state::MutationState;
    use crate::domain::mutation_type::MutationType;
    use crate::store::testing::{
        FixtureItem, FixtureMutation, FixtureRemote, TmpStore, apply_promotion_receipt,
        commit_promotion, insert_dependency, insert_external_blocker, insert_fixture_item,
        insert_fixture_mutation, insert_fixture_remote, seed_mutation, state_of,
    };

    #[derive(Debug, PartialEq, Eq)]
    struct StoredState {
        id: String,
        display_id: String,
        item_class: String,
        ticket_kind: String,
        title: String,
        body: String,
        lifecycle: String,
        closing_reason: Option<String>,
        priority: Option<String>,
        selection_state: String,
        work_state: String,
        updated_at: String,
        created_seq: i64,
        created_at: String,
        container_id: Option<String>,
    }

    fn run_rendered(h: &mut Harness<'_>, id: &str) -> Exit {
        let mut deps = h.deps();
        match run(
            &mut deps,
            Args {
                id: id.into(),
                local_id: None,
            },
        ) {
            Ok(exit) => exit,
            Err(err) => {
                let exit = err.exit();
                err.render(deps.stderr, "detach", deps.styler.for_stderr());
                exit
            }
        }
    }

    fn run_show_rendered(h: &mut Harness<'_>, id: &str) -> Exit {
        let mut deps = h.deps();
        match show::run(&mut deps, show::Args { id: id.into() }) {
            Ok(exit) => exit,
            Err(err) => {
                let exit = err.exit();
                err.render(deps.stderr, "show", deps.styler.for_stderr());
                exit
            }
        }
    }

    #[test]
    fn detaches_a_clean_adopted_ticket_without_a_remote_or_backend_call() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(&conn, local_epic("parent", "repo-9", "Parent Epic", 1)).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                body: "Details",
                status: "active",
                selection_state: Some("accepted"),
                container_id: Some("parent"),
                created_at: "2026-05-01T00:00:00.000Z",
                updated_at: "2026-05-02T00:00:00.000Z",
                ..backend_ticket(
                    "target",
                    "gh-42",
                    "Keep this work",
                    "https://github.com/o/r/issues/42",
                    2,
                )
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocker",
                display: "repo-8",
                title: "Blocking work",
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&conn, "blocker", "target").unwrap();
        insert_external_blocker(&conn, "external", "target", None).unwrap();

        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        let exit = run_rendered(&mut h, "gh-42");

        assert_eq!(exit, Exit::Ok, "stderr={}", h.err());
        h.runner.assert_all_consumed();
        assert_eq!(
            h.out(),
            "Detached: Backend Ticket gh-42 → Local Ticket tk-1\n\
             Backend object left unchanged: https://github.com/o/r/issues/42\n"
        );
        let row = conn
            .query_row(
                "select id, display_value, item_class, ticket_kind, title, body, status, \
                        closing_reason, priority, selection_state, work_state, updated_at, \
                        created_seq, created_at, container_id \
                   from items where id = 'target'",
                [],
                |row| {
                    Ok(StoredState {
                        id: row.get(0)?,
                        display_id: row.get(1)?,
                        item_class: row.get(2)?,
                        ticket_kind: row.get(3)?,
                        title: row.get(4)?,
                        body: row.get(5)?,
                        lifecycle: row.get(6)?,
                        closing_reason: row.get(7)?,
                        priority: row.get(8)?,
                        selection_state: row.get(9)?,
                        work_state: row.get(10)?,
                        updated_at: row.get(11)?,
                        created_seq: row.get(12)?,
                        created_at: row.get(13)?,
                        container_id: row.get(14)?,
                    })
                },
            )
            .unwrap();
        assert_eq!(
            row,
            StoredState {
                id: "target".into(),
                display_id: "tk-1".into(),
                item_class: "ticket".into(),
                ticket_kind: "task".into(),
                title: "Keep this work".into(),
                body: "Details".into(),
                lifecycle: "open".into(),
                closing_reason: None,
                priority: Some("P2".into()),
                selection_state: "accepted".into(),
                work_state: "active".into(),
                updated_at: "2026-05-09T00:00:00.000Z".into(),
                created_seq: 2,
                created_at: "2026-05-01T00:00:00.000Z".into(),
                container_id: Some("parent".into()),
            }
        );
        let binding: (String, Option<String>, Option<String>) = conn
            .query_row(
                "select origin, backend_kind, backend_key from items where id = 'target'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(binding, ("local".into(), None, None));
        let former: (String, String, String) = conn
            .query_row(
                "select backend_kind, backend_key, backend_display_value \
                   from former_backend_identities where item_id = 'target'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            former,
            (
                "github".into(),
                "https://github.com/o/r/issues/42".into(),
                "gh-42".into(),
            )
        );
        let old_resolves: i64 = conn
            .query_row(
                "select count(*) from item_ids where value = 'gh-42'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let new_resolves: String = conn
            .query_row(
                "select item_id from item_ids where value = 'tk-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_resolves, 0);
        assert_eq!(new_resolves, "target");
        let dependencies: i64 = conn
            .query_row(
                "select count(*) from dependencies where blocked_id = 'target'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let blockers: i64 = conn
            .query_row(
                "select count(*) from external_blockers where item_id = 'target'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!((dependencies, blockers), (1, 1));

        let mut show_h = Harness::new(&cwd_path, &store);
        expect_git(&show_h, &store);
        assert_eq!(run_show_rendered(&mut show_h, "tk-1"), Exit::Ok);
        assert!(
            show_h.out().contains(
                "FORMER BACKEND IDENTITIES\n  • github https://github.com/o/r/issues/42\n"
            ),
            "stdout={}",
            show_h.out()
        );

        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        let mut sync_h = Harness::new(&cwd_path, &store);
        expect_git(&sync_h, &store);
        let sync_exit = crate::cli::run_argv(sync_h.deps(), &["sync".to_owned()]).unwrap();
        assert_eq!(sync_exit, Exit::Ok, "stderr={}", sync_h.err());
        assert_eq!(sync_h.out(), "Sync complete: 0 pulled, 0 applied.\n");
        sync_h.runner.assert_all_consumed();
    }

    #[test]
    fn detaches_a_done_ticket_without_changing_its_closing_state() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            FixtureItem {
                status: "done",
                closing_reason: Some("Already shipped"),
                ..backend_ticket(
                    "target",
                    "gh-7",
                    "Finished work",
                    "https://github.com/o/r/issues/7",
                    1,
                )
            },
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        assert_eq!(run_rendered(&mut h, "gh-7"), Exit::Ok);
        let state: (String, String, String) = conn
            .query_row(
                "select status, work_state, closing_reason from items where id = 'target'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            ("done".into(), "idle".into(), "Already shipped".into())
        );
    }

    #[test]
    fn detaching_a_promoted_ticket_restores_its_exact_local_display_id() {
        let store = TmpStore::new("repo");
        let mut conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "target",
                display: "tk-17",
                title: "Promoted work",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        apply_promotion_receipt(
            &mut conn,
            "target",
            "github",
            &BackendItemIdentity {
                backend_key: "https://github.com/o/r/issues/53".into(),
                display_id: "gh-53".into(),
            },
            "2026-05-08T00:00:00.000Z",
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        assert_eq!(run_rendered(&mut h, "gh-53"), Exit::Ok, "{}", h.err());
        assert_eq!(
            h.out(),
            "Detached: Backend Ticket gh-53 → Local Ticket tk-17\n\
             Backend object left unchanged: https://github.com/o/r/issues/53\n"
        );
        let resolvers = conn
            .prepare("select value, source from item_ids where item_id = 'target' order by value")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(resolvers, vec![("tk-17".into(), "display".into())]);
    }

    #[test]
    fn detaching_a_promoted_epic_preserves_class_state_and_relationships() {
        let store = TmpStore::new("repo");
        let mut conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            FixtureItem {
                body: "Epic details",
                status: "active",
                ..local_epic("target", "tk-4", "Promoted Epic", 1)
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "child",
                display: "tk-5",
                title: "Member Ticket",
                container_id: Some("target"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocker",
                display: "tk-6",
                title: "Blocking Item",
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&conn, "blocker", "target").unwrap();
        insert_external_blocker(&conn, "external", "target", None).unwrap();
        apply_promotion_receipt(
            &mut conn,
            "target",
            "github",
            &BackendItemIdentity {
                backend_key: "https://github.com/o/r/issues/9".into(),
                display_id: "gh-9".into(),
            },
            "2026-05-08T00:00:00.000Z",
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        assert_eq!(run_rendered(&mut h, "gh-9"), Exit::Ok, "{}", h.err());
        assert_eq!(
            h.out(),
            "Detached: Backend Epic gh-9 → Local Epic tk-4\n\
             Backend object left unchanged: https://github.com/o/r/issues/9\n"
        );
        let state: (
            String,
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "select display_value, item_class, title, body, status, work_state, \
                        selection_state, origin \
                   from items where id = 'target'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            state,
            (
                "tk-4".into(),
                "epic".into(),
                "Promoted Epic".into(),
                "Epic details".into(),
                "open".into(),
                "active".into(),
                None,
                "local".into(),
            )
        );
        let relationships: (i64, i64, i64) = conn
            .query_row(
                "select \
                    (select count(*) from items where container_id = 'target'), \
                    (select count(*) from dependencies where blocked_id = 'target'), \
                    (select count(*) from external_blockers where item_id = 'target')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(relationships, (1, 1, 1));
    }

    #[test]
    fn detach_requires_an_owned_alias_to_clear_an_ambiguous_binding() {
        const OTHER: &str = "https://github.com/o/r/issues/43";
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket(
                "target",
                "gh-42",
                "Legacy promoted work",
                "https://github.com/o/r/issues/42",
                1,
            ),
        )
        .unwrap();
        crate::store::testing::insert_alias(&conn, "tk-1", "target").unwrap();
        crate::store::testing::insert_alias(&conn, "old-1", "target").unwrap();
        conn.execute(
            "update items set binding_display_provenance = 'ambiguous', status = 'done',
                 content_refresh_pending = 1 where id = 'target'",
            [],
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, "target")
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                status: "done",
                ..backend_ticket("other", "gh-43", "Other work", OTHER, 2)
            },
        )
        .unwrap();
        crate::store::testing::insert_alias(&conn, "other-1", "other").unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                payload_json: r#"{"title":"Other work"}"#,
                ..FixtureMutation::new(MutationType::UpdateTicket, "other")
            },
        )
        .unwrap();
        let cwd_path = cwd();
        for args in [
            &["detach", "gh-42"][..],
            &["detach", "gh-42", "--local-id", "other-1"],
            &["detach", "gh-42", "--local-id", "gh-42"],
        ] {
            let mut h = Harness::new(&cwd_path, &store);
            expect_git(&h, &store);
            let argv: Vec<_> = args.iter().map(|arg| (*arg).to_owned()).collect();
            assert_eq!(
                crate::cli::run_argv(h.deps(), &argv).unwrap(),
                Exit::Failure
            );
            let diagnostic = h.err();
            assert!(
                diagnostic.contains("ambiguous local Display ID provenance"),
                "{diagnostic}"
            );
            assert!(
                diagnostic.contains("tk detach gh-42 --local-id <alias>"),
                "{diagnostic}"
            );
            assert!(
                diagnostic.contains("old-1") && diagnostic.contains("tk-1"),
                "{diagnostic}"
            );
            assert!(!diagnostic.contains("other-1"), "{diagnostic}");
            h.runner.assert_all_consumed();
        }

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        let argv = ["detach", "gh-42", "--local-id", "OLD-1"].map(str::to_owned);
        assert_eq!(
            crate::cli::run_argv(h.deps(), &argv).unwrap(),
            Exit::Ok,
            "{}",
            h.err()
        );
        assert!(
            h.out()
                .contains("Backend Ticket gh-42 → Local Ticket old-1")
        );
        let restored: (String, bool) = conn
            .query_row(
                "select display_value, content_refresh_pending from items where id = 'target'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(restored, ("old-1".into(), false));
        expect_git(&h, &store);
        assert_eq!(run_show_rendered(&mut h, "tk-1"), Exit::Ok);
        assert!(
            h.out().contains("✓ old-1 · Legacy promoted work"),
            "{}",
            h.out()
        );
        h.runner.assert_all_consumed();

        let mut sync = Harness::new(&cwd_path, &store);
        expect_git(&sync, &store);
        sync.runner.expect_exact(
            &["gh", "issue", "edit", OTHER, "--title", "Other work"],
            crate::proc::RunOutput {
                exit_code: 0,
                stdout: vec![],
                stderr: vec![],
            },
        );
        assert_eq!(
            crate::cli::run_argv(sync.deps(), &["sync".into()]).unwrap(),
            Exit::Ok,
            "{}",
            sync.err()
        );
        assert_eq!(sync.out(), "Sync complete: 0 pulled, 1 applied.\n");
        sync.runner.assert_all_consumed();
    }

    #[test]
    fn local_item_and_pending_promotion_have_distinct_guidance() {
        let store = TmpStore::new("repo");
        let mut conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "local",
                display: "tk-1",
                title: "Local work",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "pending",
                display: "tk-2",
                title: "Pending work",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        commit_promotion(&mut conn, "pending");
        let cwd_path = cwd();

        let mut local_h = Harness::new(&cwd_path, &store);
        expect_git(&local_h, &store);
        assert_eq!(run_rendered(&mut local_h, "tk-1"), Exit::Failure);
        assert_eq!(
            local_h.err(),
            "tk detach: 'tk-1' is already a Local Item; only Backend Items can be detached\n"
        );

        let mut pending_h = Harness::new(&cwd_path, &store);
        expect_git(&pending_h, &store);
        assert_eq!(run_rendered(&mut pending_h, "tk-2"), Exit::Failure);
        assert_eq!(
            pending_h.err(),
            "tk detach: 'tk-2' is a Pending Promotion; use 'tk promote cancel tk-2' instead\n"
        );
    }

    #[test]
    fn detach_takes_the_remote_workflow_lock_before_changing_the_store() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            backend_ticket(
                "target",
                "gh-42",
                "Still backend-bound",
                "https://github.com/o/r/issues/42",
                1,
            ),
        )
        .unwrap();
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(store.tk_dir().join("remote.lock"))
            .unwrap();
        lock_file.lock().unwrap();
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        assert_eq!(run_rendered(&mut h, "gh-42"), Exit::Failure);
        assert_eq!(
            h.err(),
            "tk detach: another remote-changing command is running; retry when it finishes\n"
        );
        let origin: String = conn
            .query_row("select origin from items where id = 'target'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(origin, "backend");
    }

    #[derive(Debug, PartialEq, Eq)]
    struct MutationRow {
        sequence: i64,
        state: String,
        failure_json: Option<String>,
        state_changed_at: String,
    }

    fn states(rows: &[MutationRow]) -> Vec<&str> {
        rows.iter().map(|row| row.state.as_str()).collect()
    }

    fn mutation_rows(conn: &rusqlite::Connection) -> Vec<MutationRow> {
        conn.prepare(
            "select sequence, state, failure_json, state_changed_at \
               from mutations order by sequence",
        )
        .unwrap()
        .query_map([], |row| {
            Ok(MutationRow {
                sequence: row.get(0)?,
                state: row.get(1)?,
                failure_json: row.get(2)?,
                state_changed_at: row.get(3)?,
            })
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    }

    /// A Local Epic fixture, leaving the Ticket-only columns null as the
    /// schema requires.
    fn local_epic<'a>(
        id: &'a str,
        display: &'a str,
        title: &'a str,
        created_seq: i64,
    ) -> FixtureItem<'a> {
        FixtureItem {
            id,
            display,
            item_class: "epic",
            ticket_kind: None,
            priority: None,
            title,
            created_seq,
            ..FixtureItem::default()
        }
    }

    /// A Backend Ticket fixture, keeping `origin` and the identity columns in
    /// the agreement the schema requires.
    fn backend_ticket<'a>(
        id: &'a str,
        display: &'a str,
        title: &'a str,
        backend_key: &'a str,
        created_seq: i64,
    ) -> FixtureItem<'a> {
        FixtureItem {
            id,
            display,
            title,
            origin: "backend",
            backend_kind: Some("github"),
            backend_key: Some(backend_key),
            created_seq,
            ..FixtureItem::default()
        }
    }

    #[test]
    fn detach_withdraws_target_and_counterpart_mutations_and_keeps_terminal_history() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            backend_ticket(
                "target",
                "gh-42",
                "Backend work",
                "https://github.com/o/r/issues/42",
                1,
            ),
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket(
                "blocked",
                "gh-43",
                "Backend work",
                "https://github.com/o/r/issues/43",
                2,
            ),
        )
        .unwrap();
        for mutation in [
            FixtureMutation {
                sequence: 1,
                state: MutationState::Applied,
                ..FixtureMutation::new(MutationType::UpdateTicket, "target")
            },
            FixtureMutation {
                sequence: 2,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, "target")
            },
            FixtureMutation {
                sequence: 3,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"HTTP 422: rejected"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "target")
            },
            // The local edge is already gone, which is why the Mutation exists:
            // the withdrawal loses the intent to remove it upstream.
            FixtureMutation {
                sequence: 4,
                payload_json: r#"{"blocking_id":"target"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::RemoveDependency, "blocked")
            },
            FixtureMutation {
                sequence: 5,
                state: MutationState::Skipped,
                failure_json: Some(r#"{"detail":"backend said no"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "target")
            },
            FixtureMutation {
                sequence: 6,
                state: MutationState::Cancelled,
                ..FixtureMutation::new(MutationType::UpdateTicket, "target")
            },
        ] {
            insert_fixture_mutation(&conn, mutation).unwrap();
        }
        let before = mutation_rows(&conn);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        assert_eq!(run_rendered(&mut h, "gh-42"), Exit::Ok, "{}", h.err());
        assert_eq!(
            h.out(),
            "Detached: Backend Ticket gh-42 → Local Ticket tk-1\n\
             Backend object left unchanged: https://github.com/o/r/issues/42\n\
             Withdrew update_ticket for tk-1 (Mutation 2)\n\
             Withdrew set_item_status for tk-1 (Mutation 3)\n\
             Withdrew remove_dependency for gh-43 (Mutation 4)\n"
        );
        let after = mutation_rows(&conn);
        assert_eq!(
            states(&after),
            [
                "applied",
                "cancelled",
                "cancelled",
                "cancelled",
                "skipped",
                "cancelled"
            ]
        );
        // Withdrawal keeps the Mutation Failure that explains the rejection.
        assert_eq!(
            after[2].failure_json.as_deref(),
            Some(r#"{"detail":"HTTP 422: rejected"}"#)
        );
        for sequence in [1, 5, 6] {
            let index = sequence - 1;
            assert_eq!(
                after[index], before[index],
                "terminal Mutation {sequence} must survive Detach untouched"
            );
        }
    }

    #[test]
    fn detach_withdraws_containment_intent_once_its_promotion_operation_resolved() {
        let store = TmpStore::new("repo");
        let mut conn = seed_store(&store);
        insert_fixture_item(&conn, local_epic("target", "tk-4", "Promoted Epic", 1)).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "member",
                container_id: Some("target"),
                ..backend_ticket(
                    "member",
                    "gh-10",
                    "Backend work",
                    "https://github.com/o/r/issues/10",
                    2,
                )
            },
        )
        .unwrap();
        apply_promotion_receipt(
            &mut conn,
            "target",
            "github",
            &BackendItemIdentity {
                backend_key: "https://github.com/o/r/issues/9".into(),
                display_id: "gh-9".into(),
            },
            "2026-05-08T00:00:00.000Z",
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                item_class: ItemClass::Epic,
                state: MutationState::Applied,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteEpic, "target")
            },
        )
        .unwrap();
        // A withdrawn child Promotion resolves the operation as surely as an
        // applied one: neither leaves a prospective identity to split.
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                state: MutationState::Cancelled,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "member")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 3,
                payload_json: r#"{"container_id":"target"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"sub-issues unavailable"}"#),
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::SetTicketContainer, "member")
            },
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        assert_eq!(run_rendered(&mut h, "gh-9"), Exit::Ok, "{}", h.err());
        assert_eq!(
            h.out(),
            "Detached: Backend Epic gh-9 → Local Epic tk-4\n\
             Backend object left unchanged: https://github.com/o/r/issues/9\n\
             Withdrew set_ticket_container for gh-10 (Mutation 3)\n"
        );
        let rows = mutation_rows(&conn);
        assert_eq!(states(&rows), ["applied", "cancelled", "cancelled"]);
        assert_eq!(
            rows[2].failure_json.as_deref(),
            Some(r#"{"detail":"sub-issues unavailable"}"#)
        );
        // Containment stays local current state (ADR-0035).
        let container: Option<String> = conn
            .query_row(
                "select container_id from items where id = 'member'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(container.as_deref(), Some("target"));
    }

    fn seed_promotion_to_epic(conn: &rusqlite::Connection, sequence: i64, state: MutationState) {
        insert_fixture_item(
            conn,
            FixtureItem {
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/9"),
                ..local_epic("target", "gh-9", "Backend Epic", 1)
            },
        )
        .unwrap();
        insert_fixture_item(
            conn,
            FixtureItem {
                id: "child",
                display: "repo-1",
                title: "Awaiting creation",
                container_id: Some("target"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        seed_mutation(
            conn,
            sequence,
            state,
            FixtureMutation {
                payload_json: r#"{"title":"Awaiting creation","body":"","backend_kind":"github"}"#,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "child")
            },
        );
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence: sequence + 1,
                payload_json: r#"{"container_id":"target"}"#,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::SetTicketContainer, "child")
            },
        )
        .unwrap();
    }

    #[test]
    fn detach_refuses_to_split_an_operation_whose_promotion_is_unresolved() {
        for (state, remedy) in [
            (
                MutationState::Pending,
                "Run 'tk sync' to let Mutation 1 resolve, or 'tk promote cancel repo-1' to withdraw the Promotion Operation. Then detach again.",
            ),
            (
                MutationState::Applying,
                "Its Backend creation outcome was never observed: use 'tk promote reconcile repo-1 <backend-key>' if the Backend object exists, \
                 'tk promote retry repo-1' only when creating it again is safe, or 'tk promote cancel repo-1' to withdraw the Promotion Operation, \
                 leaving any object it created untracked. Then detach again.",
            ),
        ] {
            let store = TmpStore::new("repo");
            let conn = seed_store(&store);
            seed_promotion_to_epic(&conn, 1, state);
            let cwd_path = cwd();
            let mut h = Harness::new(&cwd_path, &store);
            expect_git(&h, &store);

            assert_eq!(run_rendered(&mut h, "gh-9"), Exit::Failure);
            assert_eq!(
                h.err(),
                format!(
                    "tk detach: cannot detach 'gh-9': Mutation 2 (set_ticket_container) belongs to the Promotion Operation of repo-1, \
                     whose Promotion is unresolved.\n{remedy}\n"
                ),
                "Promotion state {state} must name a remedy its state allows"
            );
            let origin: String = conn
                .query_row("select origin from items where id = 'target'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(origin, "backend");
            assert_eq!(states(&mutation_rows(&conn)), [state.text(), "pending"]);
        }
    }

    #[test]
    fn detach_guidance_respects_the_global_mutation_order() {
        let order_blocks_recovery = "Its Backend creation outcome was never observed, and Mutation 1 must resolve before this Promotion can be reconciled or retried. \
             Use 'tk promote cancel repo-1' to withdraw the Promotion Operation, leaving any object it created untracked. Then detach again.";
        let applying_blocks_sync = "Mutation 4 has an indeterminate Backend creation outcome and stops sync. Inspect it with 'tk sync log 4'. \
             To withdraw the Promotion Operation, use 'tk promote cancel repo-1', then detach again.";
        for (state, sequence, blocker_state, remedy) in [
            (
                MutationState::Applying,
                1,
                MutationState::Pending,
                order_blocks_recovery,
            ),
            (
                MutationState::Applying,
                1,
                MutationState::Failed,
                order_blocks_recovery,
            ),
            (
                MutationState::Applying,
                1,
                MutationState::Applying,
                order_blocks_recovery,
            ),
            (
                MutationState::Pending,
                4,
                MutationState::Applying,
                applying_blocks_sync,
            ),
        ] {
            let store = TmpStore::new("repo");
            let conn = seed_store(&store);
            seed_promotion_to_epic(&conn, 2, state);
            if blocker_state == MutationState::Applying {
                insert_fixture_item(
                    &conn,
                    FixtureItem {
                        id: "other",
                        display: "repo-2",
                        title: "Separate Promotion",
                        created_seq: 3,
                        ..FixtureItem::default()
                    },
                )
                .unwrap();
                seed_mutation(
                    &conn,
                    sequence,
                    blocker_state,
                    FixtureMutation {
                        payload_json: r#"{"title":"Separate Promotion","body":"","backend_kind":"github"}"#,
                        promotion_operation_id: Some("op-other"),
                        ..FixtureMutation::new(MutationType::PromoteTicket, "other")
                    },
                );
            } else {
                seed_mutation(
                    &conn,
                    sequence,
                    blocker_state,
                    FixtureMutation {
                        item_class: ItemClass::Epic,
                        payload_json: r#"{"title":"Edited Epic"}"#,
                        ..FixtureMutation::new(MutationType::UpdateEpic, "target")
                    },
                );
            }

            let cwd_path = cwd();
            let mut h = Harness::new(&cwd_path, &store);
            expect_git(&h, &store);
            assert_eq!(run_rendered(&mut h, "gh-9"), Exit::Failure);
            assert_eq!(
                h.err(),
                format!(
                    "tk detach: cannot detach 'gh-9': Mutation 3 (set_ticket_container) belongs to the Promotion Operation of repo-1, \
                     whose Promotion is unresolved.\n{remedy}\n"
                ),
                "Promotion {state} with Mutation {sequence} {blocker_state}"
            );
        }
    }

    #[test]
    fn detach_guides_unblocking_and_cancelling_the_whole_promotion_operation() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        seed_promotion_to_epic(&conn, 1, MutationState::Pending);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "sibling",
                display: "repo-2",
                title: "Other Promotion in the Operation",
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 3,
                payload_json: r#"{"title":"Other Promotion in the Operation","body":"","backend_kind":"github"}"#,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "sibling")
            },
        )
        .unwrap();
        conn.execute(
            "update sequences set value = 3 where name = 'mutation_seq'",
            [],
        )
        .unwrap();
        insert_dependency(&conn, "sibling", "target").unwrap();

        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        assert_eq!(run_rendered(&mut h, "gh-9"), Exit::Failure);
        assert_eq!(
            h.err(),
            "tk detach: cannot detach 'gh-9': Mutation 2 (set_ticket_container) belongs to the Promotion Operation of repo-1, \
             whose Promotion is unresolved.\n\
             Run 'tk sync' to let Mutation 1 resolve.\n\
             Remove these Dependencies before cancelling the Promotion Operation.\n  \
             tk unblock gh-9 repo-2\n\
             Then run 'tk promote cancel repo-1' before detaching again.\n"
        );

        for args in [
            &["unblock", "gh-9", "repo-2"][..],
            &["promote", "cancel", "repo-1"],
            &["detach", "gh-9"],
        ] {
            h.stderr.clear();
            expect_git(&h, &store);
            let argv = args.iter().map(|arg| (*arg).into()).collect::<Vec<_>>();
            assert_eq!(
                crate::cli::run_argv(h.deps(), &argv).unwrap(),
                Exit::Ok,
                "{}",
                h.err()
            );
        }
        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Cancelled);
        assert_eq!(state_of(&conn, 3).unwrap(), MutationState::Cancelled);
        assert!(h.out().contains("Detached: Backend Epic gh-9"));
        h.runner.assert_all_consumed();
    }

    #[test]
    fn an_unrelated_applying_promotion_does_not_block_detach() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            backend_ticket(
                "target",
                "gh-42",
                "Backend work",
                "https://github.com/o/r/issues/42",
                1,
            ),
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "other",
                display: "repo-1",
                title: "Creation outcome unknown",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                state: MutationState::Applying,
                failure_json: Some(r#"{"detail":"timed out"}"#),
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "other")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, "target")
            },
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        assert_eq!(run_rendered(&mut h, "gh-42"), Exit::Ok, "{}", h.err());
        assert_eq!(
            h.out(),
            "Detached: Backend Ticket gh-42 → Local Ticket tk-1\n\
             Backend object left unchanged: https://github.com/o/r/issues/42\n\
             Withdrew update_ticket for tk-1 (Mutation 2)\n"
        );
        assert_eq!(states(&mutation_rows(&conn)), ["applying", "cancelled"]);
    }

    #[test]
    fn detach_refuses_to_leave_a_backend_ticket_blocked_by_a_local_ticket() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        for (id, display, key, created_seq) in [
            ("blocking", "gh-42", "https://github.com/o/r/issues/42", 1),
            ("blocked", "gh-43", "https://github.com/o/r/issues/43", 2),
        ] {
            insert_fixture_item(
                &conn,
                backend_ticket(id, display, "Backend work", key, created_seq),
            )
            .unwrap();
        }
        insert_dependency(&conn, "blocking", "blocked").unwrap();
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        assert_eq!(run_rendered(&mut h, "gh-42"), Exit::Failure);
        assert_eq!(
            h.err(),
            "tk detach: cannot detach 'gh-42': Backend Ticket 'gh-43' would remain blocked by a Local Ticket; remove the Dependency first\n"
        );
    }
}
