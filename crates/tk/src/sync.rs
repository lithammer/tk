//! Pull and Apply for a configured Remote.
//!
//! [`run_sync`] is the engine entry point shared by `tk sync` and `tk promote`.
//! It uses an [`Adapter`] and the SQL helpers in [`crate::store::sync`].
//!
//! 1. Pull. The engine asks the Adapter for full refreshes of open Backend
//!    Items and content for done Items selected by [`working_set`] (ADR-0034).
//!    It collects every result before the single Store merge transaction.
//!    The merge transaction is skipped when the Pull is empty so an idle sync
//!    takes no write lock.
//! 2. Apply loop. [`load_applicable_mutations`] decodes pending and failed
//!    rows in sequence order; [`resolve_backend_operation`] classifies and
//!    binds each one immediately before delivery. Edits and creation use
//!    distinct Adapter and Store contracts.
//!
//! `tk sync --skip <id>` calls [`crate::store::sync::mark_mutation_skipped`]
//! before opening the Adapter, so the skip persists even if the Adapter
//! is unavailable.

use rusqlite::Connection;
use thiserror::Error;

use crate::domain::backend_operation::{BackendItemIdentity, BackendOperation};
use crate::domain::backend_outcome::{BackendCreateOutcome, BackendEditOutcome};
use crate::remote::adapter::{Adapter, AdapterReadError, ApplyError};
use crate::store::promotion::ApplyingPromotion;
use crate::store::repository::RemoteWorkflowGuard;
use crate::store::sync::{
    BackendCohortError, LoadApplicableError, PersistMutationOutcomeError, RefreshStoreError,
    SkippedRelationships, begin_create, load_applicable_mutations, merge_backend_refreshes,
    persist_create_outcome, persist_edit_outcome, resolve_backend_operation, working_set,
};

/// Summary of one sync run for the calling command to render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReport {
    /// Number of Backend Items fetched during Pull, regardless of which
    /// fields the Store merges.
    pub pulled_count: usize,
    /// Relationships Pull skipped to keep the local graph valid (ADR-0056).
    pub skipped: SkippedRelationships,
    /// Number of Mutations that transitioned to `applied` during this run.
    pub applied_count: usize,
    /// When `Some`, the sync stopped because this Mutation's Apply returned a
    /// certified Backend rejection; `failure_json` records the detail and the
    /// caller renders the sequence. Indeterminate creation surfaces through
    /// [`RunSyncError::ApplyingMutation`].
    pub stopped_at_sequence: Option<i64>,
}

/// A failure that stopped sync. A confirmed Backend rejection of one
/// Mutation goes through [`SyncReport::stopped_at_sequence`].
#[derive(Debug, Error)]
pub enum RunSyncError {
    #[error(transparent)]
    Pull(#[from] AdapterReadError),
    /// Apply stopped and the Mutation keeps its prior state.
    #[error(transparent)]
    Apply(#[from] ApplyError),
    #[error(transparent)]
    Refresh(#[from] RefreshStoreError),
    #[error(transparent)]
    Load(#[from] LoadApplicableError),
    #[error(transparent)]
    Outcome(#[from] PersistMutationOutcomeError),
    #[error(
        "Backend created {identity} for Mutation {sequence}, but tk could not save its identity: {source}"
    )]
    CreatedIdentityNotStored {
        sequence: i64,
        identity: BackendItemIdentity,
        #[source]
        source: PersistMutationOutcomeError,
    },
    #[error(transparent)]
    ApplyingMutation(ApplyingPromotion),
}

/// Command-independent meaning of a [`RunSyncError`].
///
/// The sync engine owns this exhaustive classification under ADR-0009. Command
/// modules retain their own message bodies so categories carry evidence
/// rather than rendered prose.
#[derive(Debug)]
pub(crate) enum RunSyncErrorCategory<'a> {
    BackendDetail(&'a str),
    MutationSchemaDrift(&'a RunSyncError),
    TicketBug(&'a RunSyncError),
    Storage(&'a rusqlite::Error),
    CreatedIdentityNotStored {
        error: &'a RunSyncError,
        sequence: i64,
        cause: CreatedIdentityNotStoredCause<'a>,
    },
    Direct(&'a RunSyncError),
    IndeterminateCreation(&'a ApplyingPromotion),
    RemoteChanged,
    RepositoryInvariant(&'a RunSyncError),
}

/// Cause retained when Backend creation succeeded but its identity could not
/// be committed to the Repository Store.
#[derive(Debug)]
pub(crate) enum CreatedIdentityNotStoredCause<'a> {
    Storage(&'a rusqlite::Error),
    TargetNotLocal,
    Direct,
}

impl RunSyncError {
    /// Classify the error once for every command that renders sync failures.
    pub(crate) fn category(&self) -> RunSyncErrorCategory<'_> {
        match self {
            Self::Pull(AdapterReadError::Failed(detail)) => {
                RunSyncErrorCategory::BackendDetail(detail)
            }
            Self::Load(
                LoadApplicableError::UnknownMutationType(_)
                | LoadApplicableError::PayloadVariantMissing(_),
            ) => RunSyncErrorCategory::MutationSchemaDrift(self),
            Self::Load(
                LoadApplicableError::BackendKind(_)
                | LoadApplicableError::PayloadJson { .. }
                | LoadApplicableError::OperationShapeMismatch { .. }
                | LoadApplicableError::MissingBackendIdentity { .. }
                | LoadApplicableError::MissingTicketKind { .. },
            )
            | Self::Refresh(RefreshStoreError::PayloadJson { .. })
            | Self::Outcome(
                PersistMutationOutcomeError::PayloadJson { .. }
                | PersistMutationOutcomeError::OperationShapeMismatch { .. }
                | PersistMutationOutcomeError::TargetNotLocal { .. }
                | PersistMutationOutcomeError::Transition(_),
            ) => RunSyncErrorCategory::TicketBug(self),
            Self::Refresh(
                RefreshStoreError::Storage(error)
                | RefreshStoreError::BackendCohort(BackendCohortError::Storage(error)),
            )
            | Self::Load(LoadApplicableError::Storage(error))
            | Self::Outcome(PersistMutationOutcomeError::Storage(error)) => {
                RunSyncErrorCategory::Storage(error)
            }
            Self::CreatedIdentityNotStored {
                sequence, source, ..
            } => {
                let cause = match source {
                    PersistMutationOutcomeError::Storage(error) => {
                        CreatedIdentityNotStoredCause::Storage(error)
                    }
                    PersistMutationOutcomeError::TargetNotLocal { .. } => {
                        CreatedIdentityNotStoredCause::TargetNotLocal
                    }
                    PersistMutationOutcomeError::MutationNotFound(_)
                    | PersistMutationOutcomeError::MutationNotApplicable(_)
                    | PersistMutationOutcomeError::ApplyingMutation(_)
                    | PersistMutationOutcomeError::OperationShapeMismatch { .. }
                    | PersistMutationOutcomeError::PayloadJson { .. }
                    | PersistMutationOutcomeError::Transition(_) => {
                        CreatedIdentityNotStoredCause::Direct
                    }
                };
                RunSyncErrorCategory::CreatedIdentityNotStored {
                    error: self,
                    sequence: *sequence,
                    cause,
                }
            }
            Self::Pull(AdapterReadError::Env(_))
            | Self::Apply(_)
            | Self::Refresh(
                RefreshStoreError::LinkedDisplayIdChanged { .. }
                | RefreshStoreError::ItemClassChanged { .. },
            )
            | Self::Outcome(
                PersistMutationOutcomeError::MutationNotFound(_)
                | PersistMutationOutcomeError::MutationNotApplicable(_),
            ) => RunSyncErrorCategory::Direct(self),
            Self::ApplyingMutation(applying)
            | Self::Refresh(RefreshStoreError::ApplyingMutation(applying))
            | Self::Outcome(PersistMutationOutcomeError::ApplyingMutation(applying)) => {
                RunSyncErrorCategory::IndeterminateCreation(applying)
            }
            Self::Refresh(RefreshStoreError::RemoteChanged { .. }) => {
                RunSyncErrorCategory::RemoteChanged
            }
            Self::Refresh(RefreshStoreError::BackendCohort(
                BackendCohortError::MultipleBackendKinds
                | BackendCohortError::UnknownBackendKind(_)
                | BackendCohortError::BackendKindMismatch { .. },
            )) => RunSyncErrorCategory::RepositoryInvariant(self),
        }
    }
}

/// Run one sync against a configured Adapter.
///
/// The workflow guard proves the caller holds the Remote workflow lock across
/// Backend access and Repository Store persistence; the engine never acquires
/// it, and a nested Promotion sync reuses its caller's guard.
///
/// `now` is the injected timestamp written to every row this run touches.
/// `report_skipped` runs after any Pull merge commits and before Apply.
pub fn run_sync(
    conn: &mut Connection,
    adapter: &mut dyn Adapter,
    _workflow: &RemoteWorkflowGuard,
    now: &str,
    report_skipped: impl FnOnce(&SkippedRelationships),
) -> Result<SyncReport, RunSyncError> {
    if let Some(applying) = ApplyingPromotion::blocking_sync(conn)
        .map_err(|error| RunSyncError::Refresh(RefreshStoreError::Storage(error)))?
    {
        return Err(RunSyncError::ApplyingMutation(applying));
    }
    let (pulled_count, skipped) = {
        let kind = adapter.backend_kind();
        let items = working_set(conn, kind)?;
        let full = if items.full_targets.is_empty() {
            Vec::new()
        } else {
            adapter.pull(&items.full_targets)?.into_refreshes()
        };
        let content = items
            .content_targets
            .into_iter()
            .map(|item| {
                let content = adapter.read_bound_content(&item)?;
                Ok::<_, AdapterReadError>((item.backend_key, content))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let skipped = merge_backend_refreshes(conn, kind, &full, &content, now)?;
        (full.len() + content.len(), skipped)
    };
    report_skipped(&skipped);
    let mut report = SyncReport {
        pulled_count,
        skipped,
        applied_count: 0,
        stopped_at_sequence: None,
    };

    // Decode all rows before writing to the Backend. Resolve each Mutation
    // before applying it so a later edit can use an earlier Promotion's
    // receipt (ADR-0036).
    let rows = load_applicable_mutations(conn)?;
    for row in rows {
        let resolved = resolve_backend_operation(conn, row)?;
        let sequence = resolved.sequence;
        match resolved.operation {
            BackendOperation::Edit(edit) => {
                let outcome = adapter.apply_edit(&edit)?;
                persist_edit_outcome(conn, sequence, &outcome, now)?;
                match outcome {
                    BackendEditOutcome::Acknowledged => report.applied_count += 1,
                    BackendEditOutcome::Failed(_) => {
                        report.stopped_at_sequence = Some(sequence);
                        return Ok(report);
                    }
                }
            }
            BackendOperation::Create(create) => {
                begin_create(conn, sequence, now)?;
                let outcome = adapter.create_item(&create);
                if let Err(source) = persist_create_outcome(conn, sequence, &outcome, now) {
                    if let BackendCreateOutcome::Created(identity) = &outcome {
                        return Err(RunSyncError::CreatedIdentityNotStored {
                            sequence,
                            identity: identity.clone(),
                            source,
                        });
                    }
                    return Err(source.into());
                }
                match outcome {
                    BackendCreateOutcome::Created(_) => report.applied_count += 1,
                    BackendCreateOutcome::Rejected(_) => {
                        report.stopped_at_sequence = Some(sequence);
                        return Ok(report);
                    }
                    BackendCreateOutcome::Indeterminate(_) => {
                        let applying = ApplyingPromotion::read_recovery(conn, sequence);
                        return Err(RunSyncError::ApplyingMutation(applying));
                    }
                }
            }
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::backend_kind::BackendKind;
    use crate::domain::backend_operation::{BackendCreate, BackendEdit, BackendItemRefresh};
    use crate::domain::lifecycle::Lifecycle;
    use crate::domain::mutation_state::MutationState;
    use crate::domain::mutation_type::MutationType;
    use crate::proc::{FakeRunner, ProcError};
    use crate::remote::fake::{CreateResponse, EditResponse, FakeAdapter, PullResponse};
    use crate::remote::github::{GithubAdapter, fixtures};
    use crate::store::migrations;
    use crate::store::testing::{
        FixtureItem, FixtureMutation, FixtureRemote, insert_fixture_item, insert_fixture_mutation,
        insert_fixture_remote, state_of,
    };

    const NOW: &str = "2026-05-19T00:00:00Z";

    fn open_seeded() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("pragma foreign_keys = on").unwrap();
        migrations::apply_all(&mut conn, "2026-05-09T00:00:00.000Z").unwrap();
        conn
    }

    fn seed_remote(conn: &Connection) {
        insert_fixture_remote(conn, FixtureRemote::default()).unwrap();
    }

    fn backend_ticket(conn: &Connection, id: &str, display: &str, key: &str, created_seq: i64) {
        insert_fixture_item(
            conn,
            FixtureItem {
                id,
                display,
                title: "Old",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some(key),
                created_seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    fn update_ticket_mutation(conn: &Connection, sequence: i64, item_id: &str, title: &str) {
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence,
                payload_json: &format!(r#"{{"title":"{title}","body":""}}"#),
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, item_id)
            },
        )
        .unwrap();
    }

    fn refresh(title: &str) -> BackendItemRefresh {
        BackendItemRefresh {
            title: title.into(),
            body: String::new(),
            ..BackendItemRefresh::for_test()
        }
    }

    fn fake(refreshes: Vec<BackendItemRefresh>, edits: Vec<EditResponse>) -> FakeAdapter {
        let fake = FakeAdapter::new().with_edits(edits);
        if refreshes.is_empty() {
            fake
        } else {
            fake.with_pulls(vec![PullResponse::Items(refreshes)])
        }
    }

    fn fake_with_create(
        refreshes: Vec<BackendItemRefresh>,
        edits: Vec<EditResponse>,
        creates: Vec<CreateResponse>,
    ) -> FakeAdapter {
        fake(refreshes, edits).with_creates(creates)
    }

    fn run(conn: &mut Connection, fake: &mut FakeAdapter) -> Result<SyncReport, RunSyncError> {
        let workflow = RemoteWorkflowGuard::for_test();
        run_sync(conn, fake, &workflow, NOW, |_| {})
    }

    #[test]
    fn empty_queue_and_empty_pull_is_a_noop() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        let mut fake = fake(vec![], vec![]);

        let report = run(&mut conn, &mut fake).unwrap();
        assert_eq!(report.pulled_count, 0);
        assert_eq!(report.applied_count, 0);
        assert_eq!(report.stopped_at_sequence, None);
    }

    #[test]
    fn applying_creation_blocks_pull_and_apply_before_any_adapter_call() {
        let mut conn = open_seeded();
        seed_remote(&conn);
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
                sequence: 7,
                payload_json: r#"{"title":"Local work","body":"","backend_kind":"github"}"#,
                state: MutationState::Applying,
                failure_json: Some(r#"{"detail":"unknown effect"}"#),
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();
        let mut fake = fake(vec![], vec![]);

        assert!(matches!(
            run(&mut conn, &mut fake),
            Err(RunSyncError::ApplyingMutation(ApplyingPromotion {
                sequence: 7,
                ..
            }))
        ));
        assert_eq!(
            fake.captured_pull_keys,
            [] as [std::vec::Vec<std::string::String>; 0]
        );
        assert_eq!(fake.captured_edits, []);
        assert_eq!(fake.captured_creates, []);
    }

    #[test]
    fn mixed_backend_cohort_is_rejected_before_any_adapter_call() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t2",
                display: "tk-2",
                title: "Local",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        seed_remote(&conn);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"T","body":"","backend_kind":"jira"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::PromoteTicket, "t2")
            },
        )
        .unwrap();
        let mut fake = fake(vec![], vec![]);

        let error = run(&mut conn, &mut fake).unwrap_err();

        assert!(matches!(
            error,
            RunSyncError::Refresh(RefreshStoreError::BackendCohort(
                crate::store::sync::BackendCohortError::MultipleBackendKinds
            ))
        ));
        assert_eq!(
            fake.captured_pull_keys,
            [] as [std::vec::Vec<std::string::String>; 0]
        );
        assert_eq!(fake.captured_edits, []);
    }

    #[test]
    fn retained_promotion_for_another_backend_is_rejected_before_any_adapter_call() {
        let mut conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "tk-1",
                title: "Local",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        seed_remote(&conn);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"T","body":"","backend_kind":"jira"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();
        let mut fake = fake(vec![], vec![]);

        let error = run(&mut conn, &mut fake).unwrap_err();

        assert!(matches!(
            error,
            RunSyncError::Refresh(RefreshStoreError::BackendCohort(
                crate::store::sync::BackendCohortError::BackendKindMismatch {
                    expected: BackendKind::Github,
                    retained: BackendKind::Jira,
                }
            ))
        ));
        assert_eq!(
            fake.captured_pull_keys,
            [] as [std::vec::Vec<std::string::String>; 0]
        );
        assert_eq!(fake.captured_edits, []);
    }

    #[test]
    fn pull_refreshes_an_adopted_backend_item() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-42", "42", 1);
        seed_remote(&conn);
        let mut fake = fake(vec![refresh("Refreshed")], vec![]);

        let report = run(&mut conn, &mut fake).unwrap();
        assert_eq!(report.pulled_count, 1);

        assert_eq!(fake.captured_pull_keys, vec![vec!["42".to_string()]]);

        // The known row was refreshed in place.
        let title: String = conn
            .query_row(
                "select title from items where backend_key = '42'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(title, "Refreshed");
    }

    #[test]
    fn pull_gives_the_adapter_the_complete_working_set_once() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        backend_ticket(&conn, "t2", "gh-2", "2", 2);
        seed_remote(&conn);
        let mut fake = fake(vec![refresh("First"), refresh("Second")], vec![]);

        let report = run(&mut conn, &mut fake).unwrap();

        assert_eq!(report.pulled_count, 2);
        assert_eq!(
            fake.captured_pull_keys,
            vec![vec!["1".to_string(), "2".to_string()]]
        );
    }

    #[test]
    fn pull_requests_the_open_adopted_working_set() {
        let mut conn = open_seeded();
        // Adopted and open -> in the refresh set.
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        // Adopted but done -> terminal, excluded (ADR-0034).
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t2",
                display: "gh-2",
                title: "Closed",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("2"),
                status: "done",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        // Local item -> no backend key, excluded.
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t3",
                display: "tk-3",
                title: "Local",
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        // Pull includes open Backend Tickets regardless of Work State
        // (ADR-0034).
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t4",
                display: "gh-4",
                title: "Started",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("4"),
                status: "open",
                work_state: Some("active"),
                created_seq: 4,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        seed_remote(&conn);

        let mut fake = fake(vec![refresh("Old"), refresh("Started")], vec![]);
        run(&mut conn, &mut fake).unwrap();

        assert_eq!(
            fake.captured_pull_keys,
            vec![vec!["1".to_string(), "4".to_string()]]
        );
    }

    #[test]
    fn apply_success_transitions_and_advances_cursor() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        seed_remote(&conn);
        update_ticket_mutation(&conn, 5, "t1", "New");

        let mut fake = fake(vec![refresh("Old")], vec![EditResponse::Success]);
        let report = run(&mut conn, &mut fake).unwrap();
        assert_eq!(report.applied_count, 1);
        assert_eq!(report.stopped_at_sequence, None);

        let state = state_of(&conn, 5).unwrap();
        assert_eq!(state, MutationState::Applied);
        let failure: Option<String> = conn
            .query_row(
                "select failure_json from mutations where sequence = 5",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(failure, None);

        let cursor: i64 = conn
            .query_row(
                "select last_applied_sequence from sync_cursors where remote_name = 'primary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cursor, 5);

        // Fake saw the decoded payload.
        assert_eq!(fake.captured_edits.len(), 1);
        let BackendEdit::UpdateTicket { content, .. } = &fake.captured_edits[0] else {
            panic!("expected ticket update")
        };
        assert_eq!(content.title(), Some("New"));
    }

    #[test]
    fn apply_recorded_failure_transitions_to_failed_and_stops() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        backend_ticket(&conn, "t2", "gh-2", "2", 2);
        seed_remote(&conn);
        update_ticket_mutation(&conn, 1, "t1", "A");
        update_ticket_mutation(&conn, 2, "t2", "B");

        let mut fake = fake(
            vec![refresh("Old 1"), refresh("Old 2")],
            vec![EditResponse::RecordedFailure(
                "HTTP 422: title required".into(),
            )],
        );
        let report = run(&mut conn, &mut fake).unwrap();
        assert_eq!(report.applied_count, 0);
        assert_eq!(report.stopped_at_sequence, Some(1));

        let (state1, failure1): (String, String) = conn
            .query_row(
                "select state, failure_json from mutations where sequence = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state1, "failed");
        assert!(failure1.contains("title required"));

        let state2 = state_of(&conn, 2).unwrap();
        assert_eq!(
            state2,
            MutationState::Pending,
            "loop stopped before sequence 2"
        );

        // Only one apply consumed.
        assert_eq!(fake.captured_edits.len(), 1);
    }

    #[test]
    fn apply_env_failure_propagates_and_leaves_row_pending() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        seed_remote(&conn);
        update_ticket_mutation(&conn, 1, "t1", "A");

        let mut fake = fake(
            vec![refresh("Old")],
            vec![EditResponse::EnvFailure(ProcError::ExecutableNotFound)],
        );
        let err = run(&mut conn, &mut fake).unwrap_err();
        assert!(matches!(
            err,
            RunSyncError::Apply(ApplyError::Process(ProcError::ExecutableNotFound))
        ));

        let state = state_of(&conn, 1).unwrap();
        assert_eq!(state, MutationState::Pending, "engine wrote no outcome");
    }

    #[test]
    fn post_spawn_create_failure_stays_applying_and_is_not_replayed() {
        let mut conn = open_seeded();
        seed_remote(&conn);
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
                state: MutationState::Pending,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();
        let runner = FakeRunner::new();
        let ok = |stdout: &str| crate::proc::RunOutput {
            exit_code: 0,
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        let graphql = [
            "gh",
            "api",
            "graphql",
            "--hostname",
            "github.com",
            "-H",
            "Content-Type: application/json",
            "--input",
            "-",
        ];
        runner.expect_exact(
            &["gh", "repo", "view", "--json", "id,nameWithOwner,url"],
            ok(r#"{"id":"R_1","nameWithOwner":"o/r","url":"https://github.com/o/r"}"#),
        );
        runner.expect_exact_with_stdin(
            &graphql,
            &crate::remote::github::issue_fields_request_body("o", "r"),
            ok(&fixtures::issue_fields_response()),
        );
        runner.expect_exact_with_stdin_error(
            &graphql,
            &crate::remote::github::create_issue_request_body(
                "R_1",
                "Local work",
                "",
                None,
                &[(
                    fixtures::PRIORITY_FIELD_ID,
                    fixtures::PRIORITY_MEDIUM_OPTION_ID,
                )],
            ),
            ProcError::OutcomeUnobserved,
        );
        let cwd = std::env::current_dir().unwrap();
        let mut adapter = GithubAdapter::new(&runner, &cwd);
        let workflow = RemoteWorkflowGuard::for_test();

        assert!(matches!(
            run_sync(&mut conn, &mut adapter, &workflow, NOW, |_| {}),
            Err(RunSyncError::ApplyingMutation(ApplyingPromotion {
                sequence: 1,
                ..
            }))
        ));
        let (state, failure): (String, String) = conn
            .query_row(
                "select state, failure_json from mutations where sequence = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "applying");
        assert!(failure.contains("outcome is unknown"), "{failure}");
        runner.assert_all_consumed();

        assert!(matches!(
            run_sync(&mut conn, &mut adapter, &workflow, NOW, |_| {}),
            Err(RunSyncError::ApplyingMutation(ApplyingPromotion {
                sequence: 1,
                ..
            }))
        ));
        runner.assert_all_consumed();
    }

    #[test]
    fn pull_failure_prevents_all_refreshes_from_merging_and_skips_apply() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        backend_ticket(&conn, "t2", "gh-2", "2", 2);
        seed_remote(&conn);
        update_ticket_mutation(&conn, 1, "t1", "A");

        let mut fake = FakeAdapter::new()
            .with_pulls(vec![PullResponse::RecordedFailure("gh: HTTP 502".into())]);
        let err = run(&mut conn, &mut fake).unwrap_err();
        match err {
            RunSyncError::Pull(AdapterReadError::Failed(detail)) => {
                assert!(detail.contains("HTTP 502"));
            }
            other => panic!("expected Pull(Failed), got {other:?}"),
        }

        // Apply never invoked; row still pending.
        assert_eq!(fake.captured_edits, []);
        assert_eq!(
            fake.captured_pull_keys,
            [vec!["1".to_string(), "2".to_string()]]
        );
        let title: String = conn
            .query_row("select title from items where id = 't1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            title, "Old",
            "Pull failure must leave stored content unchanged"
        );
        let state = state_of(&conn, 1).unwrap();
        assert_eq!(state, MutationState::Pending);
    }

    #[test]
    fn failed_mutation_retried_successfully_transitions_to_applied() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        seed_remote(&conn);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 3,
                payload_json: r#"{"title":"A","body":""}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"prior"}"#),
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();

        let mut fake = fake(vec![refresh("Old")], vec![EditResponse::Success]);
        let report = run(&mut conn, &mut fake).unwrap();
        assert_eq!(report.applied_count, 1);

        let (state, failure): (String, Option<String>) = conn
            .query_row(
                "select state, failure_json from mutations where sequence = 3",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "applied");
        assert_eq!(failure, None);
    }

    #[test]
    fn pull_refresh_with_pending_content_mutation_merges_authoritative_fields() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        seed_remote(&conn);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"Local title","body":"Local body"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();
        conn.execute(
            "update items set title = 'Local title', body = 'Local body' where id = 't1'",
            [],
        )
        .unwrap();

        // Pull must land the Backend close without exposing stale content
        // before Apply acknowledges the local edit.
        let mut fake = fake(
            vec![BackendItemRefresh {
                title: "Stale Backend title".into(),
                body: "Stale Backend body".into(),
                status: Lifecycle::Done,
                ..BackendItemRefresh::for_test()
            }],
            vec![EditResponse::Success],
        );
        let report = run(&mut conn, &mut fake).unwrap();

        assert_eq!(report.pulled_count, 1);
        assert_eq!(report.applied_count, 1);
        let (title, body, status, work_state, mutation_state): (
            String,
            String,
            String,
            String,
            String,
        ) = conn
            .query_row(
                "select i.title, i.body, i.status, i.work_state, m.state \
                   from items i join mutations m on m.item_id = i.id \
                  where i.id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!((title, body), ("Local title".into(), "Local body".into()));
        assert_eq!(status, "done");
        assert_eq!(work_state, "idle");
        assert_eq!(mutation_state, "applied");
    }

    #[test]
    fn a_receipt_supplies_the_identity_a_later_mutation_in_the_same_run_needs() {
        // The point of resolving identity per Mutation (ADR-0036): the
        // `set_item_status` behind the Promotion targets an Item that was still
        // Local when the run started, and reaches the backend only because the
        // Promotion's receipt landed first.
        let mut conn = open_seeded();
        seed_remote(&conn);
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
                state: MutationState::Pending,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                payload_json: r#"{"status":"done"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();

        let mut fake = fake_with_create(
            vec![],
            vec![EditResponse::Success],
            vec![CreateResponse::Created {
                backend_key: "42".into(),
                display_id: "gh-42".into(),
            }],
        );
        let report = run(&mut conn, &mut fake).unwrap();
        assert_eq!(report.applied_count, 2);

        assert!(matches!(
            fake.captured_creates[0],
            BackendCreate::Ticket { .. }
        ));
        let BackendEdit::SetItemStatus { item, .. } = &fake.captured_edits[0] else {
            panic!("expected status edit")
        };
        assert_eq!(
            item.backend_key, "42",
            "the following Mutation saw the identity the receipt assigned"
        );

        let (display, origin, key): (String, String, String) = conn
            .query_row(
                "select display_value, origin, backend_key from items where id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(display, "gh-42");
        assert_eq!(origin, "backend");
        assert_eq!(key, "42");
    }

    #[test]
    fn a_created_identity_that_cannot_be_stored_stays_applying_with_the_receipt() {
        let mut conn = open_seeded();
        seed_remote(&conn);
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
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t2",
                display: "gh-42",
                title: "Existing display",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"Local work","body":"","backend_kind":"github"}"#,
                state: MutationState::Pending,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();
        let mut fake = fake_with_create(
            vec![],
            vec![],
            vec![CreateResponse::Created {
                backend_key: "https://github.com/o/r/issues/42".into(),
                display_id: "gh-42".into(),
            }],
        );

        let error = run(&mut conn, &mut fake).unwrap_err();

        assert!(matches!(
            error,
            RunSyncError::CreatedIdentityNotStored {
                sequence: 1,
                ref identity,
                ..
            } if identity.display_id == "gh-42"
                && identity.backend_key == "https://github.com/o/r/issues/42"
        ));
        let (state, origin): (String, String) = conn
            .query_row(
                "select m.state, i.origin from mutations m \
                   join items i on i.id = m.item_id where m.sequence = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "applying");
        assert_eq!(origin, "local");
    }

    #[test]
    fn creation_failures_stop_without_inventing_an_identity() {
        for (response, detail, expected_state, indeterminate) in [
            (
                CreateResponse::Rejected("pre-create refusal".into()),
                "pre-create refusal",
                "failed",
                false,
            ),
            (
                CreateResponse::Indeterminate("request outcome unknown".into()),
                "request outcome unknown",
                "applying",
                true,
            ),
        ] {
            let mut conn = open_seeded();
            seed_remote(&conn);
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
                    state: MutationState::Pending,
                    promotion_operation_id: Some("op-1"),
                    ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
                },
            )
            .unwrap();
            backend_ticket(&conn, "t2", "gh-2", "2", 2);
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence: 2,
                    payload_json: r#"{"status":"done"}"#,
                    ..FixtureMutation::new(MutationType::SetItemStatus, "t2")
                },
            )
            .unwrap();
            let mut fake = fake_with_create(vec![refresh("Later work")], vec![], vec![response]);

            let result = run(&mut conn, &mut fake);
            if indeterminate {
                assert!(matches!(
                    result,
                    Err(RunSyncError::ApplyingMutation(ApplyingPromotion {
                        sequence: 1,
                        ..
                    }))
                ));
            } else {
                assert_eq!(result.unwrap().stopped_at_sequence, Some(1));
            }
            let (state, failure, origin, key): (String, String, String, Option<String>) = conn
                .query_row(
                    "select m.state, m.failure_json, i.origin, i.backend_key \
                       from mutations m join items i on i.id = m.item_id \
                      where m.sequence = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(state, expected_state);
            assert!(failure.contains(detail));
            assert_eq!(origin, "local");
            assert_eq!(key, None);
            assert_eq!(fake.captured_creates.len(), 1);
            assert_eq!(fake.captured_edits, []);
            assert_eq!(state_of(&conn, 2).unwrap(), MutationState::Pending);
        }
    }

    #[test]
    fn an_undecodable_applicable_row_fails_the_run_before_any_apply() {
        // Decode stays batched so a Mutation Log row this build cannot project
        // stops the run before any backend write, including the applicable rows
        // ordered ahead of it.
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        seed_remote(&conn);
        update_ticket_mutation(&conn, 1, "t1", "A");
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                payload_json: "{}",
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::AddExternalBlocker, "t1")
            },
        )
        .unwrap();

        let mut fake = fake(vec![refresh("Old")], vec![]);
        let err = run(&mut conn, &mut fake).unwrap_err();
        assert!(
            matches!(
                err,
                RunSyncError::Load(LoadApplicableError::PayloadVariantMissing(
                    crate::domain::mutation_type::MutationType::AddExternalBlocker
                ))
            ),
            "expected the decode to fail the run, got {err:?}"
        );

        assert!(fake.captured_edits.is_empty(), "no backend write happened");
        let pending: i64 = conn
            .query_row(
                "select count(*) from mutations where state = 'pending'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending, 2, "both rows still applicable");
    }

    #[test]
    fn multiple_apply_successes_advance_cursor_to_last() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        backend_ticket(&conn, "t2", "gh-2", "2", 2);
        seed_remote(&conn);
        update_ticket_mutation(&conn, 1, "t1", "A");
        update_ticket_mutation(&conn, 2, "t2", "B");

        let mut fake = fake(
            vec![refresh("Old 1"), refresh("Old 2")],
            vec![EditResponse::Success, EditResponse::Success],
        );
        let report = run(&mut conn, &mut fake).unwrap();
        assert_eq!(report.applied_count, 2);
        assert_eq!(report.stopped_at_sequence, None);

        let applied: i64 = conn
            .query_row(
                "select count(*) from mutations where state = 'applied'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(applied, 2);

        let cursor: i64 = conn
            .query_row(
                "select last_applied_sequence from sync_cursors where remote_name = 'primary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cursor, 2);
        assert_eq!(fake.captured_edits.len(), 2);
    }
}
