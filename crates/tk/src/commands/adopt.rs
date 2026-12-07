//! Bring one Backend issue into the Repository Store (ADR-0034).
//!
//! The Adapter turns a Backend-native key into a canonical identity. The
//! Store uses that identity to insert an accepted Ticket or restore the Item
//! that holds the exact Former Backend Identity (ADR-0047).

use std::fmt::Write as _;

use clap::Args as ClapArgs;

use crate::cli::{CommandError, Deps, Exit};
use crate::commands::promote::{
    ApplyingGuidance, applying_guidance, cancellation_dependency_guidance,
};
use crate::commands::resolver;
use crate::domain::dependency_rule::DependencyRejection;
use crate::domain::relationship_plan::{RelationshipFinding, RelationshipItem};
use crate::remote::factory;
use crate::store::promotion::OrderedRecovery;
use crate::store::sync::{self as store_sync, AdoptOutcome, AdoptStoreError, BackendCohortError};

/// Flags for `tk adopt`.
#[derive(Debug, ClapArgs)]
pub struct Args {
    /// Backend issue key (a GitHub issue number or Jira key such as PROJ-123).
    #[arg(value_name = "KEY")]
    pub key: String,
}

pub fn run(deps: &mut Deps<'_>, args: Args) -> Result<Exit, CommandError> {
    let mut store = resolver::open_for_command(deps)?;
    let now = deps.clock.now_iso();
    let _workflow = store
        .lock_remote_workflow()
        .map_err(CommandError::failure)?;
    store_sync::ensure_adopt_available(store.conn()).map_err(adopt_store_error)?;

    let Some(expected) = store_sync::configured_remote_kind(store.conn())
        .map_err(|err| resolver::storage_error(&err))?
    else {
        return Err(resolver::no_remote());
    };
    if let Some(row) = store_sync::find_adopted_ticket(store.conn(), expected, &args.key)
        .map_err(adopt_store_error)?
    {
        let _ = writeln!(deps.stdout, "Already adopted: {}", row.display_id);
        return Ok(Exit::Ok);
    }

    let mut adapter = resolver::require_adapter(factory::open_configured(
        store.conn(),
        deps.runner,
        deps.cwd,
    ))?;

    // The Adapter can resolve a Backend-native key to a Binding the
    // Store knows by its canonical key.
    let adopted = adapter
        .read_for_adopt(&args.key)
        .map_err(CommandError::failure)?;
    let capabilities = match store_sync::readopt_requirements(store.conn(), expected, &adopted)
        .map_err(adopt_store_error)?
    {
        Some(requirements) => adapter
            .resolve_promotion_capabilities(requirements)
            .map_err(CommandError::failure)?,
        None => crate::domain::promotion_capability::PromotionCapabilities::none(),
    };

    let outcome = store_sync::adopt_backend_item(
        store.conn_mut(),
        expected,
        &mut *deps.rng,
        &adopted,
        &capabilities,
        &now,
    )
    .map_err(adopt_store_error)?;
    let stored = match outcome {
        AdoptOutcome::Inserted(row) => row,
        AdoptOutcome::AlreadyExists(row) => {
            let _ = writeln!(deps.stdout, "Already adopted: {}", row.display_id);
            return Ok(Exit::Ok);
        }
        AdoptOutcome::Readopted(report) => {
            render_readopt(deps.stdout, &report);
            return Ok(Exit::Ok);
        }
    };

    let _ = writeln!(
        deps.stdout,
        "Adopted Ticket: {} - {}",
        stored.display_id, stored.title
    );
    if let Some(kind) = stored.ticket_kind {
        let _ = writeln!(deps.stdout, "Kind: {kind}");
    }
    if let Some(priority) = stored.priority {
        let _ = writeln!(deps.stdout, "Priority: {priority}");
    } else {
        let _ = writeln!(deps.stdout, "Priority: unset");
    }
    // Report imported Done status because tk next leaves done Items out.
    let _ = writeln!(deps.stdout, "Status: {}", stored.status);
    Ok(Exit::Ok)
}

/// Report the restored identity mapping and the shared fields the Backend
/// snapshot replaced (ADR-0047).
///
/// The Display ID mapping comes first because Re-Adopt moves the Item's
/// user-facing identity, and the imported set is named in full: an Item that
/// stayed local for a while may have a title and body the Backend is about to
/// overwrite.
fn render_readopt(stdout: &mut dyn std::io::Write, report: &store_sync::ReadoptReport) {
    let _ = writeln!(
        stdout,
        "Re-adopted {}: {} - {}",
        report.item_class().label(),
        report.backend_display_id,
        report.title
    );
    let _ = writeln!(stdout, "Backend object: {}", report.backend_key);
    let _ = writeln!(
        stdout,
        "Local Display ID kept as an Alias: {}",
        report.local_display_id
    );
    if let Some(ticket_kind) = report.ticket_kind {
        let _ = writeln!(
            stdout,
            "Imported title, body, Ticket Kind, and Lifecycle from the Backend"
        );
        let _ = writeln!(stdout, "Kind: {ticket_kind}");
    } else {
        let _ = writeln!(
            stdout,
            "Imported title, body, and Lifecycle from the Backend"
        );
    }
    let _ = writeln!(stdout, "Status: {}", report.status);
    for mutation in &report.queued_relationships {
        let _ = writeln!(
            stdout,
            "Queued {} for {} (Mutation {})",
            mutation.mutation_type, mutation.target_display_id, mutation.sequence
        );
    }
    if !report.queued_relationships.is_empty() {
        let _ = writeln!(stdout, "Run 'tk sync' to apply the queued relationships.");
    }
}

/// Map an [`AdoptStoreError`] to a seam-framed failure.
fn adopt_store_error(err: AdoptStoreError) -> CommandError {
    match err {
        AdoptStoreError::DisplayIdCollision(id) => CommandError::failure(format!(
            "Display ID '{id}' already claimed by an existing Item"
        )),
        err @ (AdoptStoreError::BackendItemIsEpic(_)
        | AdoptStoreError::UnknownBackendEpic(_)
        | AdoptStoreError::BackendDisplayIdChanged { .. }
        | AdoptStoreError::BackendClassChanged(_)) => CommandError::failure(err),
        AdoptStoreError::RemoteChanged { .. } => CommandError::failure(
            "the configured Remote changed while contacting the Backend; retry 'tk adopt'",
        ),
        AdoptStoreError::Storage(e)
        | AdoptStoreError::BackendCohort(BackendCohortError::Storage(e))
        | AdoptStoreError::Append(crate::store::mutations::AppendError::Sqlite(e)) => {
            resolver::storage_error(&e)
        }
        AdoptStoreError::Sequence(e)
        | AdoptStoreError::Append(crate::store::mutations::AppendError::Sequence(e)) => {
            CommandError::failure(format!("Repository Store corruption: {e}"))
        }
        AdoptStoreError::BackendCohort(other) => {
            CommandError::failure(format!("Repository Store corruption: {other}"))
        }
        AdoptStoreError::ReadoptBoundElsewhere {
            backend_display_id,
            bound_display_id,
        } => CommandError::failure(format!(
            "{backend_display_id} belongs to the Item now bound as {bound_display_id}; \
             run 'tk detach {bound_display_id}' before re-adopting {backend_display_id}"
        )),
        AdoptStoreError::ReadoptPendingPromotion {
            backend_display_id,
            local_display_id,
            cancellation,
        } => CommandError::failure(match cancellation_dependency_guidance(&cancellation) {
            Some(blocked) => format!(
                "{backend_display_id} belongs to {local_display_id}, which has a Pending Promotion.\n{blocked}"
            ),
            None => format!(
                "{backend_display_id} belongs to {local_display_id}, which has a Pending Promotion; \
                 run 'tk promote cancel {local_display_id}' before re-adopting {backend_display_id}"
            ),
        }),
        AdoptStoreError::ReadoptRelationships {
            item_id,
            backend_display_id,
            backend_kind,
            findings,
        } => readopt_refusal(&item_id, &backend_display_id, backend_kind, &findings),
        AdoptStoreError::BackendBinding(err) => resolver::backend_binding_error(&err),
        AdoptStoreError::ApplyingMutation(applying) => {
            let sequence = applying.sequence;
            CommandError::failure(match applying_guidance(&applying, "<id>") {
                ApplyingGuidance::Message(guidance) => {
                    format!("{applying}; resolve it before adopting another Item\n{guidance}")
                }
                ApplyingGuidance::Ordered(OrderedRecovery::ReconcileOrRetry) => format!(
                    "Mutation {sequence} has an indeterminate Backend creation outcome; resolve it before adopting another Item\nUse 'tk promote reconcile <id> <backend-key>' if the Backend object exists, 'tk promote retry <id>' only when creating it again is safe, or 'tk promote cancel <id>' to withdraw the Promotion Operation, leaving any object it created untracked."
                ),
                ApplyingGuidance::Ordered(OrderedRecovery::BlockedByEarlier {
                    blocker_sequence: earlier,
                }) => format!(
                    "Mutation {sequence} has an indeterminate Backend creation outcome; resolve it before adopting another Item\nMutation {earlier} must resolve before this Promotion can be reconciled or retried. Inspect the Promotion with 'tk sync log {sequence}', and use 'tk promote cancel <id>' to withdraw the Promotion Operation, leaving any object it created untracked."
                ),
            })
        }
    }
}

/// Render every ordered relationship finding from one Re-Adopt preflight.
fn readopt_refusal(
    item_id: &str,
    backend_display_id: &str,
    backend_kind: crate::domain::backend_kind::BackendKind,
    findings: &[RelationshipFinding],
) -> CommandError {
    let mut body = format!("cannot re-adopt {backend_display_id}:");
    for finding in findings {
        body.push_str("\n  ");
        match finding {
            RelationshipFinding::DependencyRejected {
                blocked,
                blocking,
                reason: DependencyRejection::BackendBlockedLocalBlocking,
            } => {
                let _ = write!(
                    body,
                    "{} would be blocked by Local {} '{}'; remove the Dependency first",
                    readopt_display_id(blocked, item_id, backend_display_id),
                    blocking.item_class.label(),
                    readopt_display_id(blocking, item_id, backend_display_id)
                );
            }
            RelationshipFinding::DependencyRejected {
                blocked,
                blocking,
                reason: DependencyRejection::BackendKindMismatch,
            } => {
                let _ = write!(
                    body,
                    "{} and {} would be backed by different Backends; remove the Dependency first",
                    readopt_display_id(blocked, item_id, backend_display_id),
                    readopt_display_id(blocking, item_id, backend_display_id)
                );
            }
            RelationshipFinding::DependencyNotRepresentable { blocked, blocking } => {
                let _ = write!(
                    body,
                    "{} depends on {}, and the {backend_kind} Backend cannot represent a Dependency",
                    readopt_display_id(blocked, item_id, backend_display_id),
                    readopt_display_id(blocking, item_id, backend_display_id)
                );
            }
            RelationshipFinding::ContainmentNotRepresentable {
                ticket, container, ..
            } => {
                let _ = write!(
                    body,
                    "{} is held by {}, and the {backend_kind} Backend cannot represent Containment",
                    readopt_display_id(ticket, item_id, backend_display_id),
                    readopt_display_id(container, item_id, backend_display_id)
                );
            }
        }
    }
    CommandError::failure(body)
}

/// Show the restored Backend Display ID for the Item Re-Adopt binds.
fn readopt_display_id<'a>(
    item: &'a RelationshipItem,
    item_id: &str,
    backend_display_id: &'a str,
) -> &'a str {
    if item.id == item_id {
        backend_display_id
    } else {
        &item.display_id
    }
}

#[cfg(test)]
mod tests {
    use crate::render::Styler;
    use std::path::Path;

    use super::*;
    use crate::commands::testing::{
        Harness, cwd, expect_git, expect_github_create, expect_github_ticket_fields, seed_store,
    };
    use crate::commands::{detach, list, next, promote, remote, search, show};
    use crate::domain::backend_operation::BackendItemIdentity;
    use crate::domain::item_class::ItemClass;
    use crate::domain::lifecycle::Lifecycle;
    use crate::domain::mutation_state::MutationState;
    use crate::domain::mutation_type::MutationType;
    use crate::domain::work_state::WorkState;
    use crate::proc::{ProcError, RunOutput};
    use crate::store::testing::{
        FixtureItem, FixtureMutation, FixtureRemote, TmpStore, apply_promotion_receipt,
        insert_dependency, insert_fixture_item, insert_fixture_mutation, insert_fixture_remote,
        item_axes, item_count, mutation_count,
    };
    use rusqlite::Connection;
    use serde_json::{Value, json};

    fn ok(stdout: &str) -> RunOutput {
        RunOutput {
            exit_code: 0,
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    fn fail(exit_code: i32, stderr: &str) -> RunOutput {
        RunOutput {
            exit_code,
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    /// A `gh issue view --json` object shaped like the adapter's `GhIssue`.
    fn issue_json(number: i64, state: &str, issue_type: &str, url: &str) -> String {
        let it = if issue_type == "null" {
            "null".to_string()
        } else {
            format!(r#"{{"name":"{issue_type}"}}"#)
        };
        format!(
            r#"{{"number":{number},"title":"Fix login","body":"B","state":"{state}","issueType":{it},"updatedAt":"2026-06-20T00:00:00Z","url":"{url}"}}"#
        )
    }

    /// Drive `run` and frame any error exactly as the dispatch seam does
    /// (`tk adopt: <body>`), so a test asserts the framed bytes.
    fn run_rendered(h: &mut Harness<'_>, key: &str) -> Exit {
        let mut deps = h.deps();
        match run(&mut deps, Args { key: key.into() }) {
            Ok(exit) => exit,
            Err(err) => {
                let exit = err.exit();
                err.render(deps.stderr, "adopt", deps.styler.for_stderr());
                exit
            }
        }
    }

    #[test]
    fn adopts_an_open_issue_and_renders_the_created_block() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        h.runner.expect(
            &["gh", "issue", "view", "https://github.com/o/r/issues/42"],
            ok(&issue_json(
                42,
                "OPEN",
                "null",
                "https://github.com/o/r/issues/42",
            )),
        );

        let code = run_rendered(&mut h, "https://github.com/o/r/issues/42");
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert_eq!(code, Exit::Ok, "stderr={:?}", String::from_utf8(h.stderr));
        assert!(
            stdout.contains("Adopted Ticket: gh-42 - Fix login"),
            "{stdout}"
        );
        assert!(stdout.contains("Kind: task"), "{stdout}");
        assert!(stdout.contains("Priority: unset"), "{stdout}");
        assert!(stdout.contains("Status: open"), "{stdout}");

        // The merged row is an accepted, backend-origin Ticket — and Adopt is a
        // current-state insert, so it leaves the Mutation Log empty.
        let mutations: i64 = conn
            .query_row("select count(*) from mutations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mutations, 0, "Adopt records no Mutation");
        let (origin, selection): (String, String) = conn
            .query_row(
                "select origin, selection_state from items \
                  where backend_key = 'https://github.com/o/r/issues/42'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(origin, "backend");
        assert_eq!(selection, "accepted");
    }

    #[test]
    fn applying_creation_blocks_adopt_before_the_backend_read() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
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
                sequence: 9,
                payload_json: r#"{"title":"Local work","body":"","backend_kind":"github"}"#,
                state: MutationState::Applying,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);

        let code = run_rendered(&mut h, "42");

        assert_eq!(code, Exit::Failure);
        assert_eq!(
            String::from_utf8(h.stderr).unwrap(),
            "tk adopt: Mutation 9 has an indeterminate Backend creation outcome; resolve it before adopting another Item\n\
             Use 'tk promote reconcile <id> <backend-key>' if the Backend object exists, 'tk promote retry <id>' only when creating it again is safe, or 'tk promote cancel <id>' to withdraw the Promotion Operation, leaving any object it created untracked.\n"
        );
    }

    #[test]
    fn adopting_a_closed_issue_shows_status_done() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        h.runner.expect(
            &["gh", "issue", "view", "7"],
            ok(&issue_json(
                7,
                "CLOSED",
                "Bug",
                "https://github.com/o/r/issues/7",
            )),
        );

        let code = run_rendered(&mut h, "7");
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert_eq!(code, Exit::Ok, "stderr={:?}", String::from_utf8(h.stderr));
        assert!(
            stdout.contains("Adopted Ticket: gh-7 - Fix login"),
            "{stdout}"
        );
        assert!(stdout.contains("Kind: bug"), "{stdout}");
        // The allow-closed signal: a closed issue is adopted as `done`, not
        // silently inserted as inert work.
        assert!(stdout.contains("Status: done"), "{stdout}");
    }

    #[test]
    fn already_adopted_canonical_url_returns_without_a_backend_call() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "abc",
                display: "gh-42",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/42"),
                title: "Already here",
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        let code = run_rendered(&mut h, "https://github.com/o/r/issues/42");
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert_eq!(code, Exit::Ok, "stderr={:?}", String::from_utf8(h.stderr));
        assert!(stdout.contains("Already adopted: gh-42"), "{stdout}");
        assert!(!stdout.contains("Adopted Ticket:"), "{stdout}");
        let title: String = conn
            .query_row("select title from items where id = 'abc'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(title, "Already here");
        let item_count: i64 = conn
            .query_row("select count(*) from items", [], |row| row.get(0))
            .unwrap();
        let created_sequence: i64 = conn
            .query_row(
                "select value from sequences where name = 'item_created_seq'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((item_count, created_sequence), (1, 0));
    }

    #[test]
    fn adopting_the_issue_backing_an_epic_is_not_ticket_success() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "epic",
                display: "gh-5",
                item_class: "epic",
                ticket_kind: None,
                selection_state: None,
                priority: None,
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/5"),
                title: "Roadmap",
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        h.runner.expect_exact(
            &[
                "gh",
                "issue",
                "view",
                "5",
                "--json",
                "id,number,title,body,state,issueType,url",
            ],
            ok(&issue_json(
                5,
                "OPEN",
                "null",
                "https://github.com/o/r/issues/5",
            )),
        );

        let code = run_rendered(&mut h, "5");

        assert_eq!(code, Exit::Failure);
        assert_eq!(
            String::from_utf8(h.stderr).unwrap(),
            "tk adopt: gh-5 is a Backend Epic, not a Ticket\n"
        );
    }

    #[test]
    fn no_remote_configured_is_a_failure_with_the_sync_guidance() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);

        let code = run_rendered(&mut h, "42");
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains("tk adopt: no Remote configured; run 'tk remote set <kind>' first"),
            "{stderr}"
        );
    }

    #[test]
    fn invalid_jira_remote_config_blocks_adopt() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(
            &conn,
            FixtureRemote {
                backend_kind: "jira",
                config_json: r#"{"site":"example.atlassian.net","project":"PROJ"}"#,
                ..FixtureRemote::default()
            },
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);

        let code = run_rendered(&mut h, "PROJ-42");
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains("tk adopt: invalid stored Jira Remote configuration"),
            "{stderr}"
        );
    }

    #[test]
    fn jira_target_stays_pinned_until_the_last_ticket_is_detached() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        let original = jira_remote_args("example.atlassian.net", "PROJ");
        let other_project = jira_remote_args("example.atlassian.net", "OTHER");
        let other_site = jira_remote_args("other.atlassian.net", "PROJ");

        local_command(&mut h, &store, &original, Exit::Ok);
        let adopted = adopt_jira_issue(&mut h, &store, "PROJ-42", Value::Null, Exit::Ok);
        assert!(adopted.contains("Status: done"), "{adopted}");

        for changed_target in [&other_project, &other_site] {
            let error = local_command(&mut h, &store, changed_target, Exit::Failure);
            assert!(
                error.contains("Jira target is pinned to example.atlassian.net / PROJ"),
                "{error}"
            );
        }

        local_command(&mut h, &store, &["remote", "clear"], Exit::Ok);
        assert_eq!(
            local_command(&mut h, &store, &["remote"], Exit::Ok),
            "No Remote configured.\n"
        );
        let error = local_command(&mut h, &store, &other_project, Exit::Failure);
        assert!(
            error.contains("Jira target is pinned to example.atlassian.net / PROJ"),
            "{error}"
        );

        local_command(&mut h, &store, &original, Exit::Ok);
        let remote = local_command(&mut h, &store, &["remote"], Exit::Ok);
        assert!(remote.contains("example.atlassian.net / PROJ"), "{remote}");
        local_command(&mut h, &store, &["detach", "PROJ-42"], Exit::Ok);
        local_command(&mut h, &store, &["remote", "clear"], Exit::Ok);
        local_command(&mut h, &store, &other_project, Exit::Ok);
        let remote = local_command(&mut h, &store, &["remote"], Exit::Ok);
        assert!(remote.contains("example.atlassian.net / OTHER"), "{remote}");
    }

    #[test]
    fn jira_adopt_refuses_a_reply_for_a_different_issue_key() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        let remote = jira_remote_args("example.atlassian.net", "PROJ");
        local_command(&mut h, &store, &remote, Exit::Ok);

        let error = adopt_jira_issue(&mut h, &store, "PROJ-99", Value::Null, Exit::Failure);
        assert!(
            error.contains("Jira returned a different issue key (PROJ-99)"),
            "{error}"
        );
        for key in ["PROJ-42", "PROJ-99"] {
            let error = local_command(&mut h, &store, &["show", key], Exit::Failure);
            assert!(
                error.contains("is not a known Display ID or Alias"),
                "{error}"
            );
        }
    }

    #[test]
    fn jira_adopt_refuses_duplicate_links_with_different_destinations() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        let remote = jira_remote_args("example.atlassian.net", "PROJ");
        local_command(&mut h, &store, &remote, Exit::Ok);

        let description = json!({
            "type": "doc",
            "version": 1,
            "content": [{
                "type": "paragraph",
                "content": [{
                    "type": "text",
                    "text": "Two links",
                    "marks": [
                        {"type": "link", "attrs": {"href": "https://example.test/first"}},
                        {"type": "link", "attrs": {"href": "https://example.test/second"}}
                    ]
                }]
            }]
        });

        let error = adopt_jira_issue(&mut h, &store, "PROJ-42", description, Exit::Failure);
        assert!(
            error.contains("unsupported Jira description content (duplicate text mark)"),
            "{error}"
        );
    }

    #[test]
    fn jira_readopt_keeps_the_detached_ticket_when_description_is_unsupported() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        let remote = jira_remote_args("example.atlassian.net", "PROJ");
        local_command(&mut h, &store, &remote, Exit::Ok);
        adopt_jira_issue(&mut h, &store, "PROJ-42", Value::Null, Exit::Ok);
        local_command(&mut h, &store, &["detach", "PROJ-42"], Exit::Ok);
        local_command(
            &mut h,
            &store,
            &[
                "update",
                "tk-1",
                "--title",
                "Local title",
                "--body",
                "Local notes",
            ],
            Exit::Ok,
        );
        let before = local_command(&mut h, &store, &["show", "tk-1"], Exit::Ok);
        let description = json!({
            "type": "doc",
            "version": 1,
            "content": [{
                "type": "paragraph",
                "content": [
                    {"type": "text", "text": "Jira notes"},
                    {"type": "inlineCard", "attrs": {"url": "https://example.com"}}
                ]
            }]
        });

        let error = adopt_jira_issue(&mut h, &store, "PROJ-42", description, Exit::Failure);

        assert!(
            error.contains("PROJ-42: unsupported Jira description content"),
            "{error}"
        );
        assert_eq!(
            local_command(&mut h, &store, &["show", "tk-1"], Exit::Ok),
            before
        );
        let restored = adopt_jira_issue(&mut h, &store, "PROJ-42", Value::Null, Exit::Ok);
        assert!(
            restored.contains("Re-adopted Ticket: PROJ-42"),
            "{restored}"
        );
    }

    fn jira_remote_args<'a>(site: &'a str, project: &'a str) -> [&'a str; 9] {
        [
            "remote",
            "set",
            "jira",
            "--site",
            site,
            "--project",
            project,
            "--done-status",
            "Done",
        ]
    }

    fn local_command(
        h: &mut Harness<'_>,
        store: &TmpStore,
        args: &[&str],
        expected: Exit,
    ) -> String {
        expect_git(h, store);
        run_command(h, args, expected)
    }

    fn adopt_jira_issue(
        h: &mut Harness<'_>,
        store: &TmpStore,
        returned_key: &str,
        description: Value,
        expected: Exit,
    ) -> String {
        expect_git(h, store);
        h.runner.expect(&["twg", "--version"], ok("1.5.0\n"));
        let reply = json!({
            "apiVersion": "v2",
            "command": "jira.workitem.get",
            "request": {"site": "example.atlassian.net"},
            "meta": {"sourceMode": "native"},
            "data": [{
                "id": "10042",
                "key": returned_key,
                "url": format!("https://example.atlassian.net/browse/{returned_key}"),
                "summary": "Fix login",
                "description": description,
                "issuetype": {"name": "Bug", "hierarchyLevel": 0, "subtask": false},
                "status": {"statusCategory": {"key": "done"}},
                "project": {"key": "PROJ"}
            }]
        });
        h.runner.expect(
            &["twg", "jira", "workitem", "get", "PROJ-42"],
            ok(&reply.to_string()),
        );
        run_command(h, &["adopt", "PROJ-42"], expected)
    }

    fn run_command(h: &mut Harness<'_>, args: &[&str], expected: Exit) -> String {
        h.stdout.clear();
        h.stderr.clear();
        let argv = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
        let exit = crate::cli::run_argv(h.deps(), &argv).unwrap();
        let output = format!("{}{}", h.out(), h.err());
        assert_eq!(exit, expected, "tk {}\n{output}", args.join(" "));
        h.runner.assert_all_consumed();
        output
    }

    #[test]
    fn a_pull_request_is_rejected_verbatim() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        h.runner.expect(
            &["gh", "issue", "view", "99"],
            ok(&issue_json(
                99,
                "OPEN",
                "null",
                "https://github.com/o/r/pull/99",
            )),
        );

        let code = run_rendered(&mut h, "99");
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains("tk adopt: #99 is a pull request, not an issue"),
            "{stderr}"
        );
    }

    #[test]
    fn backend_lookup_failures_preserve_their_diagnostics() {
        for missing_executable in [false, true] {
            let store = TmpStore::new("repo");
            let conn = seed_store(&store);
            insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
            let cwd_path = cwd();
            let mut h = Harness::with_seed(&cwd_path, &store, 7);
            let stderr_line = "GraphQL: Could not resolve to an issue or pull request \
                               with the number of 5. (repository.issue)";
            expect_git(&h, &store);
            if missing_executable {
                h.runner
                    .expect_error(&["gh", "issue", "view", "5"], ProcError::ExecutableNotFound);
            } else {
                h.runner
                    .expect(&["gh", "issue", "view", "5"], fail(1, stderr_line));
            }
            let stderr_line = if missing_executable {
                "executable not found on PATH"
            } else {
                stderr_line
            };

            let code = run_rendered(&mut h, "5");
            assert_eq!(code, Exit::Failure);
            let stderr = String::from_utf8(h.stderr).unwrap();
            assert_eq!(stderr, format!("tk adopt: {stderr_line}\n"));
        }
    }

    #[test]
    fn display_id_collision_is_reported() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        // A local Item already owns the `gh-42` Display ID the adapter would
        // mint for issue 42. The transactional canonical-identity lookup finds
        // no Backend Item, so the `item_ids` insert is the collision backstop.
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "local1",
                display: "gh-42",
                title: "Collides",
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        h.runner.expect(
            &["gh", "issue", "view", "42"],
            ok(&issue_json(
                42,
                "OPEN",
                "null",
                "https://github.com/o/r/issues/42",
            )),
        );

        let code = run_rendered(&mut h, "42");
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains("tk adopt: Display ID 'gh-42' already claimed by an existing Item"),
            "{stderr}"
        );
    }

    #[test]
    fn relationship_refusal_reports_every_finding() {
        let item = |id: &str, display_id: &str, item_class| RelationshipItem {
            id: id.into(),
            display_id: display_id.into(),
            item_class,
        };
        let error = adopt_store_error(AdoptStoreError::ReadoptRelationships {
            item_id: "stable".into(),
            backend_display_id: "gh-42".into(),
            backend_kind: crate::domain::backend_kind::BackendKind::Github,
            findings: vec![
                RelationshipFinding::DependencyNotRepresentable {
                    blocked: item("stable", "gh-42", ItemClass::Ticket),
                    blocking: item("blocker", "gh-8", ItemClass::Ticket),
                },
                RelationshipFinding::ContainmentNotRepresentable {
                    ticket: item("stable", "gh-42", ItemClass::Ticket),
                    container: item("parent", "gh-9", ItemClass::Epic),
                    reason: crate::domain::relationship_plan::ContainmentRejection::Unsupported,
                },
            ],
        });
        let mut out = Vec::new();
        error.render(&mut out, "adopt", Styler::plain().for_stderr());
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "tk adopt: cannot re-adopt gh-42:\n  \
             gh-42 depends on gh-8, and the github Backend cannot represent a Dependency\n  \
             gh-42 is held by gh-9, and the github Backend cannot represent Containment\n"
        );
    }

    // ---- Re-Adopt (ADR-0047) --------------------------------------------

    /// A Backend Ticket fixture keeping `origin` and the identity columns in
    /// the agreement the schema requires. Its title, body, and Ticket Kind
    /// differ from what [`issue_json`] returns, so a Re-Adopt assertion tells
    /// an imported field from a preserved one.
    fn backend_ticket<'a>(display: &'a str, backend_key: &'a str) -> FixtureItem<'a> {
        FixtureItem {
            id: "stable",
            display,
            title: "Local title",
            body: "Local body",
            origin: "backend",
            backend_kind: Some("github"),
            backend_key: Some(backend_key),
            created_seq: 1,
            ..FixtureItem::default()
        }
    }

    /// Detach a seeded Backend Item through the real command, leaving the
    /// Local Item plus the canonical Former Backend Identity that Re-Adopt
    /// matches. Seeding that history by hand would let the fixture drift from
    /// what Detach actually writes.
    fn detach_item(store: &TmpStore, cwd_path: &Path, id: &str) {
        let mut h = Harness::new(cwd_path, store);
        expect_git(&h, store);
        let mut deps = h.deps();
        detach::run(
            &mut deps,
            detach::Args {
                id: id.to_owned(),
                local_id: None,
            },
        )
        .expect("detach the seeded Backend Item");
        h.runner.assert_all_consumed();
    }

    /// Queue the `gh issue view` call Adopt canonicalizes `<key>` through.
    fn expect_issue_view(h: &Harness<'_>, number: i64, state: &str, issue_type: &str) {
        h.runner.expect(
            &["gh", "issue", "view", &number.to_string()],
            ok(&issue_json(
                number,
                state,
                issue_type,
                &format!("https://github.com/o/r/issues/{number}"),
            )),
        );
    }

    /// The canonical identity the fixture Item is bound to, or `""` when it is
    /// Local.
    fn stored_backend_key(conn: &Connection) -> String {
        conn.query_row(
            "select coalesce(backend_key, '') from items where id = 'stable'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    /// The fixture Item's Origin.
    fn stored_origin(conn: &Connection) -> String {
        conn.query_row("select origin from items where id = 'stable'", [], |row| {
            row.get(0)
        })
        .unwrap()
    }

    /// Inspect an Item through the public `tk show` command seam.
    fn show_item(store: &TmpStore, cwd_path: &Path, id: &str) -> String {
        let mut h = Harness::new(cwd_path, store);
        expect_git(&h, store);
        let mut deps = h.deps();
        show::run(&mut deps, show::Args { id: id.to_owned() }).expect("show the Item");
        h.runner.assert_all_consumed();
        h.out()
    }

    /// Every `item_ids` row for one Item, as `(value, source)` in value order.
    fn resolver_rows(conn: &Connection, item_id: &str) -> Vec<(String, String)> {
        conn.prepare("select value, source from item_ids where item_id = ?1 order by value")
            .unwrap()
            .query_map([item_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    }

    #[test]
    fn readopt_restores_the_item_and_keeps_mixed_origin_relationships_local() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "parent",
                display: "tk-9",
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                title: "Parent Epic",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                priority: Some("P1"),
                selection_state: Some("parked"),
                container_id: Some("parent"),
                ..backend_ticket("gh-42", "https://github.com/o/r/issues/42")
            },
        )
        .unwrap();
        // A Local Blocked Item behind this one: the Dependency shape the
        // resulting graph keeps local whichever way the Binding moves
        // (ADR-0035).
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "waiter",
                display: "tk-8",
                title: "Dependent work",
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&conn, "stable", "waiter").unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "Bug");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Ok, "stderr={}", h.err());
        h.runner.assert_all_consumed();
        assert_eq!(
            h.out(),
            "Re-adopted Ticket: gh-42 - Fix login\n\
             Backend object: https://github.com/o/r/issues/42\n\
             Local Display ID kept as an Alias: tk-1\n\
             Imported title, body, Ticket Kind, and Lifecycle from the Backend\n\
             Kind: bug\n\
             Status: open\n"
        );
        assert!(!h.out().contains("Run 'tk sync'"), "{}", h.out());

        // One Backend object keeps one representation: the same stable Item is
        // rebound, and no fresh created_seq is spent on a duplicate.
        assert_eq!(item_count(&conn).unwrap(), 3);
        let created_seq: i64 = conn
            .query_row(
                "select value from sequences where name = 'item_created_seq'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(created_seq, 0);

        // The Backend snapshot replaces the shared fields; Item Class, Local
        // Fields, and relationships stay as the Item held them locally.
        let shared: (String, String, String, String, String, String) = conn
            .query_row(
                "select display_value, origin, backend_key, title, body, ticket_kind \
                   from items where id = 'stable'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            shared,
            (
                "gh-42".to_owned(),
                "backend".to_owned(),
                "https://github.com/o/r/issues/42".to_owned(),
                "Fix login".to_owned(),
                "B".to_owned(),
                "bug".to_owned(),
            )
        );
        let local: (String, Option<String>, String, Option<String>) = conn
            .query_row(
                "select item_class, priority, selection_state, container_id \
                   from items where id = 'stable'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            local,
            (
                "ticket".to_owned(),
                Some("P1".to_owned()),
                "parked".to_owned(),
                Some("parent".to_owned()),
            )
        );
        let blocked_id: String = conn
            .query_row(
                "select blocked_id from dependencies where blocking_id = 'stable'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blocked_id, "waiter");

        // The Backend Display ID is current and the displaced local one is an
        // Alias whose provenance a later Detach reads back.
        assert_eq!(
            resolver_rows(&conn, "stable"),
            vec![
                ("gh-42".to_owned(), "display".to_owned()),
                ("tk-1".to_owned(), "alias".to_owned()),
            ]
        );
        let provenance: (String, Option<String>) = conn
            .query_row(
                "select binding_display_provenance, binding_local_display_value \
                   from items where id = 'stable'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(provenance, ("known".to_owned(), Some("tk-1".to_owned())));

        // Re-Adopt records no Backend intent of its own, and history keeps the
        // identity it restored.
        assert_eq!(mutation_count(&conn).unwrap(), 0);
        let history: i64 = conn
            .query_row(
                "select count(*) from former_backend_identities where item_id = 'stable'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(history, 1);
    }

    #[test]
    fn a_second_detach_reuses_the_identity_history_already_reserves() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket("gh-42", "https://github.com/o/r/issues/42"),
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");
        assert_eq!(run_rendered(&mut h, "42"), Exit::Ok, "stderr={}", h.err());

        detach_item(&store, &cwd_path, "gh-42");

        // The cycle mints no identity and no Display ID: one canonical Backend
        // object keeps one history row, and the Item returns to the exact
        // local Display ID its Binding displaced (ADR-0047).
        let history: Vec<(String, i64)> = conn
            .prepare("select backend_key, detached_seq from former_backend_identities")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            history,
            vec![("https://github.com/o/r/issues/42".to_owned(), 2)],
            "the second Detach records fresh ordering on the same identity"
        );
        let display_value: String = conn
            .query_row(
                "select display_value from items where id = 'stable'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(display_value, "tk-1");
        assert_eq!(
            resolver_rows(&conn, "stable"),
            vec![("tk-1".to_owned(), "display".to_owned())]
        );
    }

    #[test]
    fn repeated_bindings_keep_ordered_history_without_constraining_the_remote() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket("gh-42", "https://github.com/o/r/issues/42"),
        )
        .unwrap();
        let cwd_path = cwd();

        detach_item(&store, &cwd_path, "gh-42");
        let mut promote_h = Harness::new(&cwd_path, &store);
        expect_git(&promote_h, &store);
        expect_github_ticket_fields(&promote_h, "o", "r");
        expect_github_ticket_fields(&promote_h, "o", "r");
        expect_github_create(
            &promote_h,
            "o",
            "r",
            ("Local title", "Local body"),
            None,
            Some("O_P2"),
            99,
        );
        promote::run(
            &mut promote_h.deps(),
            promote::Args {
                subcommand: None,
                id: Some("tk-1".to_owned()),
                children: false,
            },
        )
        .expect("promote the detached Item to another Backend object");
        promote_h.runner.assert_all_consumed();
        assert_eq!(promote_h.out(), "Promoted Ticket: tk-1 -> gh-99\n");
        assert_eq!(mutation_count(&conn).unwrap(), 1);
        detach_item(&store, &cwd_path, "gh-99");

        // Former Backend Identity is history, not retained Backend state: a
        // detached Item permits clearing and replacing the Remote.
        let mut clear_h = Harness::new(&cwd_path, &store);
        expect_git(&clear_h, &store);
        remote::run(
            &mut clear_h.deps(),
            remote::Args {
                subcommand: Some(remote::Sub::Clear),
            },
        )
        .expect("clear the Remote with only former identity history");
        assert_eq!(clear_h.out(), "Cleared the configured Remote.\n");

        let mut set_h = Harness::new(&cwd_path, &store);
        expect_git(&set_h, &store);
        remote::run(
            &mut set_h.deps(),
            remote::Args {
                subcommand: Some(remote::Sub::Set(remote::SetArgs {
                    kind: "github".to_owned(),
                    ..remote::SetArgs::default()
                })),
            },
        )
        .expect("replace the Remote after Detach");
        assert_eq!(set_h.out(), "Configured Remote: github\n");

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");
        assert_eq!(run_rendered(&mut h, "42"), Exit::Ok, "stderr={}", h.err());

        let rebound = show_item(&store, &cwd_path, "gh-42");
        assert!(
            rebound.contains(
                "FORMER BACKEND IDENTITIES\n  • github https://github.com/o/r/issues/99\n"
            ),
            "show output={rebound:?}"
        );
        assert!(
            !rebound.contains("https://github.com/o/r/issues/42"),
            "the current Binding is omitted: show output={rebound:?}"
        );

        detach_item(&store, &cwd_path, "gh-42");
        let detached = show_item(&store, &cwd_path, "tk-1");
        let current = detached
            .find("https://github.com/o/r/issues/42")
            .expect("latest detached identity");
        let previous = detached
            .find("https://github.com/o/r/issues/99")
            .expect("earlier detached identity");
        assert!(current < previous, "show output={detached:?}");
        assert_eq!(
            conn.query_row(
                "select count(*) from former_backend_identities where item_id = 'stable'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            2
        );
        assert_eq!(stored_origin(&conn), "local");
        assert_eq!(
            mutation_count(&conn).unwrap(),
            1,
            "Former Backend Identity history creates no Mutation"
        );

        let mut sync_h = Harness::new(&cwd_path, &store);
        expect_git(&sync_h, &store);
        let sync_exit = crate::cli::run_argv(sync_h.deps(), &["sync".to_owned()]).unwrap();
        assert_eq!(sync_exit, Exit::Ok, "stderr={}", sync_h.err());
        sync_h.runner.assert_all_consumed();
        assert_eq!(sync_h.out(), "Sync complete: 0 pulled, 0 applied.\n");

        let mut list_h = Harness::new(&cwd_path, &store);
        expect_git(&list_h, &store);
        list::run(
            &mut list_h.deps(),
            list::Args {
                ready: false,
                blocked: false,
                active: false,
                triage: false,
                parked: false,
                local: false,
                remote: false,
                epic: false,
                epic_id: None,
            },
        )
        .expect("list detached Item");
        let list_output = list_h.out();
        assert!(list_output.contains("tk-1"), "stdout={list_output}");
        assert!(
            !list_output.contains("https://github.com/"),
            "Former Backend Identity stays out of list: stdout={list_output}"
        );

        let mut next_h = Harness::new(&cwd_path, &store);
        expect_git(&next_h, &store);
        next::run(
            &mut next_h.deps(),
            next::Args {
                plan: false,
                epic: None,
                quiet: false,
            },
        )
        .expect("select detached Item");
        assert_eq!(next_h.out(), "tk-1: Fix login\n");

        let mut search_h = Harness::new(&cwd_path, &store);
        expect_git(&search_h, &store);
        search::run(
            &mut search_h.deps(),
            search::Args {
                query: "Fix login".to_owned(),
            },
        )
        .expect("search detached Item");
        let search_output = search_h.out();
        assert!(search_output.contains("tk-1"), "stdout={search_output}");
        assert!(
            !search_output.contains("https://github.com/"),
            "Former Backend Identity stays out of search: stdout={search_output}"
        );
    }

    #[test]
    fn readopt_leaves_mutations_detach_withdrew_terminal() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket("gh-42", "https://github.com/o/r/issues/42"),
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocker",
                display: "gh-8",
                title: "Backend blocking work",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/8"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&conn, "blocker", "stable").unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 3,
                payload_json: r#"{"blocking_id":"blocker"}"#,
                state: MutationState::Applied,
                ..FixtureMutation::new(MutationType::AddDependency, "stable")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 4,
                payload_json: r#"{"blocking_id":"blocker"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::AddDependency, "stable")
            },
        )
        .unwrap();
        conn.execute(
            "update sequences set value = 4 where name = 'mutation_seq'",
            [],
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Ok, "stderr={}", h.err());
        assert!(
            h.out()
                .contains("Queued add_dependency for gh-42 (Mutation 5)\n"),
            "{}",
            h.out()
        );
        // Detach made the old intent terminal. Re-Adopt records the current
        // relationship as a fresh later Mutation instead of reviving it.
        let mutations: Vec<(i64, String)> = conn
            .prepare("select sequence, state from mutations order by sequence")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            mutations,
            vec![
                (3, "applied".to_owned()),
                (4, "cancelled".to_owned()),
                (5, "pending".to_owned()),
            ]
        );
    }

    #[test]
    fn importing_a_done_lifecycle_clears_work_state() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                status: "active",
                ..backend_ticket("gh-42", "https://github.com/o/r/issues/42")
            },
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "CLOSED", "null");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Ok, "stderr={}", h.err());
        assert!(h.out().contains("Status: done\n"), "{}", h.out());
        assert_eq!(
            item_axes(&conn, "stable").unwrap(),
            (Lifecycle::Done, WorkState::Idle)
        );
    }

    #[test]
    fn importing_an_open_lifecycle_preserves_work_state() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                status: "active",
                ..backend_ticket("gh-42", "https://github.com/o/r/issues/42")
            },
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Ok, "stderr={}", h.err());
        // Re-Adopt is not a workflow transition: work already under way
        // survives the shared Lifecycle it imports.
        assert!(h.out().contains("Status: active\n"), "{}", h.out());
        assert_eq!(
            item_axes(&conn, "stable").unwrap(),
            (Lifecycle::Open, WorkState::Active)
        );
    }

    #[test]
    fn importing_an_open_lifecycle_clears_an_incompatible_closing_reason() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                status: "done",
                closing_reason: Some("Superseded"),
                ..backend_ticket("gh-42", "https://github.com/o/r/issues/42")
            },
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Ok, "stderr={}", h.err());
        assert!(h.out().contains("Status: open\n"), "{}", h.out());
        // The Closing Reason CHECK confines it to `done`, so importing `open`
        // has to drop it (ADR-0006's Re-Adopt exception, ADR-0023).
        assert_eq!(
            item_axes(&conn, "stable").unwrap(),
            (Lifecycle::Open, WorkState::Idle)
        );
        let closing_reason: Option<String> = conn
            .query_row(
                "select closing_reason from items where id = 'stable'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(closing_reason, None);
    }

    #[test]
    fn readopt_refuses_a_dependency_the_backend_could_not_address() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket("gh-42", "https://github.com/o/r/issues/42"),
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");
        // Blocking the now-Local Item on another Local Ticket is allowed while
        // both are Local, and Re-Adopt is what would make the edge invalid.
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocker",
                display: "tk-8",
                title: "Blocking work",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&conn, "blocker", "stable").unwrap();

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Failure);
        assert_eq!(
            h.err(),
            "tk adopt: cannot re-adopt gh-42:\n  \
             gh-42 would be blocked by Local Ticket 'tk-8'; remove the Dependency first\n"
        );
        // The whole Re-Adopt refuses before any Store state changes, so the
        // Dependency is still local truth and the Item is still Local.
        assert_eq!(stored_origin(&conn), "local");
        assert_eq!(
            resolver_rows(&conn, "stable"),
            vec![("tk-1".to_owned(), "display".to_owned())]
        );
    }

    #[test]
    fn readopt_allows_a_dependency_the_backend_can_address() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket("gh-42", "https://github.com/o/r/issues/42"),
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocker",
                display: "gh-8",
                title: "Backend blocking work",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/8"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&conn, "blocker", "stable").unwrap();

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Ok, "stderr={}", h.err());
        h.runner.assert_all_consumed();
        assert_eq!(
            h.out(),
            "Re-adopted Ticket: gh-42 - Fix login\n\
             Backend object: https://github.com/o/r/issues/42\n\
             Local Display ID kept as an Alias: tk-1\n\
             Imported title, body, Ticket Kind, and Lifecycle from the Backend\n\
             Kind: task\n\
             Status: open\n\
             Queued add_dependency for gh-42 (Mutation 1)\n\
             Run 'tk sync' to apply the queued relationships.\n"
        );
        assert_eq!(stored_origin(&conn), "backend");
        let mutation: (i64, String, String, String, String) = conn
            .query_row(
                "select sequence, mutation_type, item_id, payload_json, state \
                   from mutations",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            mutation,
            (
                1,
                "add_dependency".to_owned(),
                "stable".to_owned(),
                r#"{"blocking_id":"blocker"}"#.to_owned(),
                "pending".to_owned(),
            )
        );
    }

    #[test]
    fn readopt_reports_ordered_containment_and_dependency_mutations() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "parent",
                display: "gh-9",
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                selection_state: None,
                title: "Backend Epic",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/9"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                container_id: Some("parent"),
                created_seq: 2,
                ..backend_ticket("gh-42", "https://github.com/o/r/issues/42")
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocked",
                display: "gh-8",
                title: "Backend blocked work",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/8"),
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");
        insert_dependency(&conn, "stable", "blocked").unwrap();

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Ok, "stderr={}", h.err());
        h.runner.assert_all_consumed();
        assert_eq!(
            h.out(),
            "Re-adopted Ticket: gh-42 - Fix login\n\
             Backend object: https://github.com/o/r/issues/42\n\
             Local Display ID kept as an Alias: tk-1\n\
             Imported title, body, Ticket Kind, and Lifecycle from the Backend\n\
             Kind: task\n\
             Status: open\n\
             Queued set_ticket_container for gh-42 (Mutation 1)\n\
             Queued add_dependency for gh-8 (Mutation 2)\n\
             Run 'tk sync' to apply the queued relationships.\n"
        );
        let mut stmt = conn
            .prepare(
                "select sequence, mutation_type, item_id, payload_json, state \
                   from mutations order by sequence",
            )
            .unwrap();
        let mutations = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            mutations,
            vec![
                (
                    1,
                    "set_ticket_container".to_owned(),
                    "stable".to_owned(),
                    r#"{"container_id":"parent"}"#.to_owned(),
                    "pending".to_owned(),
                ),
                (
                    2,
                    "add_dependency".to_owned(),
                    "blocked".to_owned(),
                    r#"{"blocking_id":"stable"}"#.to_owned(),
                    "pending".to_owned(),
                ),
            ]
        );
    }

    #[test]
    fn relationship_append_failure_rolls_back_the_whole_readopt() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket("gh-42", "https://github.com/o/r/issues/42"),
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocker",
                display: "gh-8",
                title: "Backend blocking work",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/8"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&conn, "blocker", "stable").unwrap();
        conn.execute("delete from sequences where name = 'mutation_seq'", [])
            .unwrap();

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "Bug");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Failure);
        assert_eq!(
            h.err(),
            "tk adopt: Repository Store corruption: sequence counter \
             `mutation_seq` is missing from the store\n"
        );
        assert_eq!(stored_origin(&conn), "local");
        assert_eq!(stored_backend_key(&conn), "");
        assert_eq!(
            resolver_rows(&conn, "stable"),
            vec![("tk-1".to_owned(), "display".to_owned())]
        );
        let fields: (String, String, String) = conn
            .query_row(
                "select title, body, ticket_kind from items where id = 'stable'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            fields,
            (
                "Local title".to_owned(),
                "Local body".to_owned(),
                "task".to_owned(),
            )
        );
        assert_eq!(mutation_count(&conn).unwrap(), 0);
    }

    #[test]
    fn readopt_refuses_while_the_item_is_bound_to_another_backend_object() {
        let store = TmpStore::new("repo");
        let mut conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket("gh-42", "https://github.com/o/r/issues/42"),
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");
        apply_promotion_receipt(
            &mut conn,
            "stable",
            "github",
            &BackendItemIdentity {
                backend_key: "https://github.com/o/r/issues/99".into(),
                display_id: "gh-99".into(),
            },
            "2026-05-10T00:00:00.000Z",
        )
        .unwrap();

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Failure);
        assert_eq!(
            h.err(),
            "tk adopt: gh-42 belongs to the Item now bound as gh-99; \
             run 'tk detach gh-99' before re-adopting gh-42\n"
        );
        // A refusal must neither rebind the Item nor create a second one.
        assert_eq!(item_count(&conn).unwrap(), 1);
        assert_eq!(
            stored_backend_key(&conn),
            "https://github.com/o/r/issues/99"
        );
    }

    #[test]
    fn readopt_refuses_while_the_item_has_a_pending_promotion() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            backend_ticket("gh-42", "https://github.com/o/r/issues/42"),
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 4,
                payload_json: r#"{"title":"Local title","body":"Local body","backend_kind":"github"}"#,
                state: MutationState::Pending,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "stable")
            },
        )
        .unwrap();

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 42, "OPEN", "null");

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Failure);
        // The Promotion is owed a Backend identity of its own; rebinding now
        // would leave its receipt no Local Item to bind (ADR-0036).
        assert_eq!(
            h.err(),
            "tk adopt: gh-42 belongs to tk-1, which has a Pending Promotion; \
             run 'tk promote cancel tk-1' before re-adopting gh-42\n"
        );
        assert_eq!(stored_origin(&conn), "local");
    }

    #[test]
    fn readopt_restores_a_former_backend_epic_as_the_same_epic() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                selection_state: None,
                title: "Roadmap",
                ..backend_ticket("gh-5", "https://github.com/o/r/issues/5")
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "child",
                display: "tk-2",
                title: "Child Ticket",
                container_id: Some("stable"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-5");

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        expect_issue_view(&h, 5, "OPEN", "null");

        let exit = run_rendered(&mut h, "5");

        assert_eq!(exit, Exit::Ok, "stderr={}", h.err());
        assert_eq!(
            h.out(),
            "Re-adopted Epic: gh-5 - Fix login\n\
             Backend object: https://github.com/o/r/issues/5\n\
             Local Display ID kept as an Alias: tk-1\n\
             Imported title, body, and Lifecycle from the Backend\n\
             Status: open\n"
        );
        // Exact Former Backend Identity restores the stable Epic. It does not
        // fall through to ordinary Ticket intake or import Ticket-only fields.
        assert_eq!(item_count(&conn).unwrap(), 2);
        assert_eq!(stored_origin(&conn), "backend");
        let stored: (
            String,
            ItemClass,
            Option<crate::domain::ticket_kind::TicketKind>,
            Option<crate::domain::priority::Priority>,
            Option<crate::domain::selection_state::SelectionState>,
        ) = conn
            .query_row(
                "select display_value, item_class, ticket_kind, priority, selection_state \
                   from items where id = 'stable'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            stored,
            ("gh-5".to_owned(), ItemClass::Epic, None, None, None,)
        );
        let container_id: String = conn
            .query_row(
                "select container_id from items where id = 'child'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(container_id, "stable");

        detach_item(&store, &cwd_path, "gh-5");
        assert_eq!(stored_origin(&conn), "local");
        assert_eq!(
            conn.query_row(
                "select display_value from items where id = 'stable'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap(),
            "tk-1"
        );
    }

    #[test]
    fn readopt_still_needs_a_configured_remote() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            backend_ticket("gh-42", "https://github.com/o/r/issues/42"),
        )
        .unwrap();
        let cwd_path = cwd();
        detach_item(&store, &cwd_path, "gh-42");

        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);

        let exit = run_rendered(&mut h, "42");

        assert_eq!(exit, Exit::Failure);
        // Former Backend Identity is history, not a dormant Binding: it does
        // not stand in for the Remote Re-Adopt reads the snapshot through.
        h.runner.assert_all_consumed();
        assert_eq!(
            h.err(),
            "tk adopt: no Remote configured; run 'tk remote set <kind>' first\n"
        );
    }
}
