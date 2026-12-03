//! Repository Store operations for Remote configuration, retained Backend
//! cohort validation, canonical Adopt insertion, Re-Adopt, Pull refresh, and
//! Mutation Log replay and inspection.
//!
//! Every operation here is SQL on the `items` / `mutations` / `item_ids` /
//! `remotes` / `sync_cursors` tables, so it lives under [`crate::store`]. The
//! Adopt, Promote, Remote, and Sync flows compose these transactions with
//! the backend-blind [`crate::remote::adapter::Adapter`] boundary.
//!
//! Write helpers open their own transaction and take `&mut Connection`; read
//! helpers take `&Connection`.

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    str::FromStr,
};
use thiserror::Error;

use crate::domain::backend_binding::BackendBinding;
use crate::domain::backend_kind::BackendKind;
use crate::domain::backend_operation::{
    AdoptedItem, BackendCreate, BackendEdit, BackendItemClassification, BackendItemIdentity,
    BackendItemRefresh, BackendOperation, BackendTicketFields, BoundItemContent,
    PullBindingObservation,
};
use crate::domain::backend_outcome::{
    BackendCreateOutcome, BackendEditOutcome, Failure, FailureClass,
};
use crate::domain::binding_display_provenance::BindingDisplayProvenance;
use crate::domain::effort::{BackendEffort, Effort};
use crate::domain::item_class::ItemClass;
use crate::domain::jira_remote::JiraRemote;
use crate::domain::lifecycle::Lifecycle;
use crate::domain::mutation_payload::{MutationPayload, Promotion, TitleBody};
use crate::domain::mutation_state::MutationState;
use crate::domain::mutation_type::MutationType;
use crate::domain::origin::Origin;
use crate::domain::priority::Priority;
use crate::domain::promotion_capability::{PromotionCapabilities, PromotionRequirements};
use crate::domain::relationship_plan::{self, BindingChange, RelationshipFinding};
use crate::domain::selection_state::SelectionState;
use crate::domain::status::ItemStatus;
use crate::domain::ticket_kind::TicketKind;
use crate::domain::work_state::WorkState;
use crate::store::promotion::ReadGraphError;
use crate::store::repository::containment::{self, ContainmentError};
use crate::store::repository::create::generate_internal_id;
use crate::store::repository::dependency::{self, DependencyEdge};
use crate::store::repository::{self, RemoteWorkflowGuard};
use crate::store::sequences::{self, Counter, SequenceError};
use crate::store::{mutations, read_timestamp};

// ──────────────────────────────────────────────────────────────────────────
// Canonical Adopt insertion and Backend cohort errors
// ──────────────────────────────────────────────────────────────────────────

/// Error returned while validating the retained Backend-kind cohort.
#[derive(Debug, Error)]
pub enum BackendCohortError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    #[error("Repository Store contains backend-bound state for multiple Backend kinds")]
    MultipleBackendKinds,
    #[error("Repository Store contains unknown Backend kind '{0}'")]
    UnknownBackendKind(String),
    #[error("Repository Store retains {retained} state, but the operation targets {expected}")]
    BackendKindMismatch {
        expected: BackendKind,
        retained: BackendKind,
    },
}

/// Error returned by canonical Adopt insertion.
#[derive(Debug, Error)]
pub enum AdoptStoreError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    #[error(transparent)]
    Sequence(#[from] SequenceError),
    #[error(transparent)]
    Append(#[from] mutations::AppendError),
    /// An adopted Ticket's `display_id` collided with an existing `item_ids.value`
    /// (a Display ID or Alias already claimed by another Item). Carries the
    /// colliding Display ID for the command's verbatim diagnostic.
    #[error("Display ID '{0}' already claimed by an existing Item")]
    DisplayIdCollision(String),
    /// The Remote changed after an Adapter read and before its Store write.
    #[error("Remote changed while contacting the Backend; retry the command")]
    RemoteChanged {
        expected: BackendKind,
        actual: Option<BackendKind>,
    },
    #[error(transparent)]
    BackendCohort(#[from] BackendCohortError),
    #[error("Mutation {0} has an indeterminate Backend creation outcome")]
    ApplyingMutation(i64),
    #[error("{0} is a Backend Epic, not a Ticket")]
    BackendItemIsEpic(String),
    #[error("{0} is a Backend Epic; only an exact Former Backend Identity can be re-adopted")]
    UnknownBackendEpic(String),
    #[error(
        "Backend Display ID changed from {stored} to {received}; detach {stored} before adopting the new Display ID"
    )]
    BackendDisplayIdChanged { stored: String, received: String },
    #[error("Backend Item {0} changed its Item Class since it was detached")]
    BackendClassChanged(String),
    /// The Item owning the Former Backend Identity already holds a different
    /// active Binding. An Item has at most one (ADR-0047).
    #[error("{backend_display_id} belongs to the Item now bound as {bound_display_id}")]
    ReadoptBoundElsewhere {
        backend_display_id: String,
        bound_display_id: String,
    },
    /// The Item owning the Former Backend Identity carries durable Promotion
    /// intent. Rebinding it would leave that Promotion's receipt with no Local
    /// Item to bind (ADR-0036).
    #[error("{backend_display_id} belongs to {local_display_id}, which has a Pending Promotion")]
    ReadoptPendingPromotion {
        backend_display_id: String,
        local_display_id: String,
    },
    /// Every ordered relationship finding that stops Re-Adopt before it writes
    /// the restored Binding (ADR-0035, ADR-0047).
    #[error("relationship preflight refused Re-Adopt of {backend_display_id}")]
    ReadoptRelationships {
        item_id: String,
        backend_display_id: String,
        backend_kind: BackendKind,
        findings: Vec<RelationshipFinding>,
    },
    #[error(transparent)]
    BackendBinding(#[from] mutations::BackendBindingError),
}

/// Error returned by Backend Pull derivation and refresh merge.
#[derive(Debug, Error)]
pub enum RefreshStoreError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    #[error(
        "{item}: linked issue {expected} is now {actual}. Check Jira or use 'tk detach {expected}' to keep it locally"
    )]
    LinkedDisplayIdChanged {
        item: String,
        expected: String,
        actual: String,
    },
    #[error(
        "{item}: Jira now reports {actual} for a bound {expected}. Check the issue type in Jira or use 'tk detach {item}' to keep it locally"
    )]
    ItemClassChanged {
        item: String,
        expected: &'static str,
        actual: &'static str,
    },
    /// The Remote changed after refresh and before the Store write.
    #[error("Remote changed while contacting the Backend; retry the command")]
    RemoteChanged {
        expected: BackendKind,
        actual: Option<BackendKind>,
    },
    #[error(transparent)]
    BackendCohort(#[from] BackendCohortError),
    #[error("Mutation {0} has an indeterminate Backend creation outcome")]
    ApplyingMutation(i64),
    /// Pull cannot tell which fields or edges an unresolved Mutation shields.
    #[error("mutation {sequence} ({mutation_type}) has malformed payload_json: {source}")]
    PayloadJson {
        sequence: i64,
        mutation_type: MutationType,
        #[source]
        source: serde_json::Error,
    },
}

/// A Dependency the Backend lists that Pull did not import, because the
/// Blocking Item already waits on the Blocked Item (ADR-0056).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedDependency {
    pub blocked_display_id: String,
    pub blocking_display_id: String,
    /// The Items between them on the Blocking Item's wait path, in order.
    pub through_display_ids: Vec<String>,
}

/// A Containment the Backend lists that Pull did not import, because tk
/// refuses it (ADR-0056).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedContainment {
    pub ticket_display_id: String,
    pub container_display_id: String,
    /// The [`ContainmentError`] that refused it, as the user reads it.
    pub reason: String,
}

/// What a Pull left out of the local graph and warns about.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkippedRelationships {
    pub dependencies: Vec<SkippedDependency>,
    pub containments: Vec<SkippedContainment>,
}

/// Result of canonical Backend Ticket intake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdoptOutcome {
    Inserted(BackendItemRow),
    AlreadyExists(BackendItemRow),
    /// The canonical identity was a Former Backend Identity, so intake
    /// restored its original Item instead of creating a second one
    /// (ADR-0047).
    Readopted(ReadoptReport),
}

/// One Item restored to the canonical Backend identity its Former Backend
/// Identity history already reserved to it (ADR-0047).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadoptReport {
    /// Backend Display ID made current by Re-Adopt.
    pub backend_display_id: String,
    /// Local Display ID demoted to an Alias, which a later Detach restores.
    pub local_display_id: String,
    /// Canonical identity restored, spelled as Former Backend Identity
    /// history holds it.
    pub backend_key: String,
    /// Title imported from the Backend snapshot.
    pub title: String,
    /// Ticket Kind imported for a Ticket; Epics retain no Ticket-only Kind.
    pub ticket_kind: Option<TicketKind>,
    /// Item Status derived from the imported Lifecycle and the Work State
    /// that survived it (ADR-0043).
    pub status: ItemStatus,
    /// Fresh relationship intent appended by the Re-Adopt transaction, in
    /// Mutation Sequence order (ADR-0047).
    pub queued_relationships: Vec<QueuedRelationshipMutation>,
}

impl ReadoptReport {
    /// Derive the preserved Item Class from the Ticket-only Kind enforced by
    /// the Repository Store schema.
    #[must_use]
    pub fn item_class(&self) -> ItemClass {
        match self.ticket_kind {
            Some(_) => ItemClass::Ticket,
            None => ItemClass::Epic,
        }
    }
}

/// One relationship Mutation queued while restoring a Former Backend
/// Identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedRelationshipMutation {
    /// Fresh Mutation Sequence allocated by the Re-Adopt transaction.
    pub sequence: i64,
    /// Relationship operation the Mutation Log will apply.
    pub mutation_type: MutationType,
    /// Current Display ID of the Item the Mutation targets.
    pub target_display_id: String,
}

/// Adopt a Ticket or restore a Former Backend Identity in one transaction
/// (ADR-0047). Return an already bound Ticket when its canonical identity and
/// Display ID match. Hold the Remote workflow lock from the Adapter read
/// through this write. The transaction rechecks the Backend kind.
pub fn adopt_backend_item(
    conn: &mut Connection,
    expected_kind: BackendKind,
    rng: &mut dyn rand::Rng,
    adopted: &AdoptedItem,
    capabilities: &PromotionCapabilities,
    now: &str,
) -> Result<AdoptOutcome, AdoptStoreError> {
    let tx = crate::store::write_transaction(conn)?;
    ensure_adopt_available(&tx)?;
    ensure_adopt_remote(&tx, expected_kind)?;
    ensure_backend_cohort(&tx, expected_kind)?;
    if let Some(row) = find_adopted_ticket(&tx, expected_kind, &adopted.identity.backend_key)? {
        if row.display_id != adopted.identity.display_id {
            return Err(AdoptStoreError::BackendDisplayIdChanged {
                stored: row.display_id,
                received: adopted.identity.display_id.clone(),
            });
        }
        return Ok(AdoptOutcome::AlreadyExists(row));
    }
    // Active identity first: an Item restored by an earlier Re-Adopt keeps the
    // matching row in history, so only a miss above makes this a former one.
    if let Some(former_item_id) =
        find_former_item_id(&tx, expected_kind, &adopted.identity.backend_key)?
    {
        let report = readopt_backend_item(
            &tx,
            expected_kind,
            &former_item_id,
            adopted,
            capabilities,
            now,
        )?;
        tx.commit()?;
        return Ok(AdoptOutcome::Readopted(report));
    }
    let ticket_kind = match adopted.classification {
        BackendItemClassification::TicketKindOnly(kind)
        | BackendItemClassification::Ticket(kind) => kind,
        BackendItemClassification::Epic => {
            return Err(AdoptStoreError::UnknownBackendEpic(
                adopted.identity.display_id.clone(),
            ));
        }
    };
    let id = generate_internal_id(rng);
    let created_seq = sequences::next(&tx, Counter::ItemCreated)?;
    // Adopt inserts Backend Tickets as accepted; Epics stay outside Selection
    // State (ADR-0027). This is its own intake decision, not an inheritance of
    // the `tk add` default, so it names `Accepted` explicitly. Selection State
    // remains a Local Field and Backend Pull never refreshes it.
    tx.execute(
        "insert into items(\
                id, display_value, item_class, ticket_kind, priority, title, body, \
                origin, backend_kind, backend_key, status, selection_state, \
                created_seq, created_at, updated_at\
             ) values (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'backend', ?8, ?9, ?10, ?11, ?12, ?13, ?13)",
        params![
            id,
            adopted.identity.display_id,
            ItemClass::Ticket,
            ticket_kind,
            None::<Priority>,
            adopted.title,
            adopted.body,
            expected_kind,
            adopted.identity.backend_key,
            adopted.status,
            SelectionState::Accepted,
            created_seq,
            now,
        ],
    )?;

    // Dropping `tx` on an early return rolls back the orphaned `items` insert.
    repository::insert_display_resolver(&tx, &adopted.identity.display_id, &id, now)
        .map_err(|err| display_claim_error(err, &adopted.identity.display_id))?;
    tx.commit()?;
    Ok(AdoptOutcome::Inserted(
        find_adopted_ticket(conn, expected_kind, &adopted.identity.backend_key)?
            .expect("the adopted Backend Ticket was committed"),
    ))
}

/// Derive the Backend facets an exact Re-Adopt needs after Adapter
/// canonicalization. Ordinary Adopt returns `None` because it restores no
/// relationship intent.
pub fn readopt_requirements(
    conn: &Connection,
    backend_kind: BackendKind,
    adopted: &AdoptedItem,
) -> Result<Option<PromotionRequirements>, AdoptStoreError> {
    if find_adopted_ticket(conn, backend_kind, &adopted.identity.backend_key)?.is_some() {
        return Ok(None);
    }
    let Some(former_item_id) =
        find_former_item_id(conn, backend_kind, &adopted.identity.backend_key)?
    else {
        return Ok(None);
    };
    ensure_backend_cohort(conn, backend_kind)?;
    let graph = readopt_graph(conn, &former_item_id)?;
    Ok(Some(relationship_plan::requirements(
        &graph.items,
        &graph.dependencies,
        BindingChange::Readopt(&former_item_id, &adopted.identity),
        backend_kind,
    )))
}

/// Restore the Item's Former Backend Identity inside the caller's Adopt
/// transaction (ADR-0047).
///
/// The Backend snapshot replaces title, body, and Lifecycle. It also replaces
/// Ticket Kind for a Ticket, while Item Class, the stable internal Item ID,
/// Local Fields, and relationships stay as the Item held them locally.
///
/// Detach's withdrawals remain terminal. Dependencies and Containment
/// that become Backend intent append fresh ordered Mutations; an invalid
/// Dependency refuses before any Store write, and mixed-Origin Containment
/// stays local. The caller commits the rebind and outbox together.
fn readopt_backend_item(
    conn: &Connection,
    backend_kind: BackendKind,
    item_id: &str,
    adopted: &AdoptedItem,
    capabilities: &PromotionCapabilities,
    now: &str,
) -> Result<ReadoptReport, AdoptStoreError> {
    let (item_class, display_id, work_state, closing_reason): (
        ItemClass,
        String,
        WorkState,
        Option<String>,
    ) = conn.query_row(
        "select item_class, display_value, work_state, closing_reason \
           from items where id = ?1",
        params![item_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let ticket_kind = adopted
        .classification
        .ticket_kind_for(item_class)
        .map_err(|_| AdoptStoreError::BackendClassChanged(adopted.identity.display_id.clone()))?;
    let backend_display_id = &adopted.identity.display_id;

    // Re-Adopt would leave a Pending Promotion without a Local Item to bind
    // (ADR-0036).
    match mutations::resolve_backend_binding(conn, item_id)? {
        BackendBinding::Backend { .. } => {
            return Err(AdoptStoreError::ReadoptBoundElsewhere {
                backend_display_id: backend_display_id.clone(),
                bound_display_id: display_id,
            });
        }
        BackendBinding::PendingPromotion { .. } => {
            return Err(AdoptStoreError::ReadoptPendingPromotion {
                backend_display_id: backend_display_id.clone(),
                local_display_id: display_id,
            });
        }
        BackendBinding::Local => {}
    }
    let graph = readopt_graph(conn, item_id)?;
    let relationship_drafts = relationship_plan::plan(
        &graph.items,
        &graph.dependencies,
        BindingChange::Readopt(item_id, &adopted.identity),
        capabilities,
        backend_kind,
    )
    .map_err(|findings| AdoptStoreError::ReadoptRelationships {
        item_id: item_id.to_owned(),
        backend_display_id: backend_display_id.clone(),
        backend_kind,
        findings,
    })?;

    // The imported Lifecycle decides the two local fields it can invalidate:
    // `done` retires Work State, and `open` cannot carry a Closing Reason the
    // column CHECK confines to `done` (ADR-0043, ADR-0047).
    let (work_state, closing_reason) = match adopted.status {
        Lifecycle::Open => (work_state, None),
        Lifecycle::Done => (WorkState::Idle, closing_reason),
    };

    // The Binding records the local Display ID it displaced, which is what a
    // later Detach restores. The two CHECK-constrained columns come from one
    // domain value so they cannot be written out of agreement.
    let provenance = BindingDisplayProvenance::Known(display_id.clone());
    let (stored_provenance, displaced_display_id) = provenance.stored_values();

    repository::replace_display_resolver(conn, backend_display_id, item_id, now)
        .map_err(|err| display_claim_error(err, backend_display_id))?;
    // One statement, because it is also what authorizes the reopen: migration
    // 015 admits `done` -> `open` only while a single update moves a Local
    // Item onto a canonical identity its own history reserves (ADR-0006).
    conn.execute(
        "update items \
            set origin = 'backend', backend_kind = ?2, backend_key = ?3, display_value = ?4, \
                title = ?5, body = ?6, ticket_kind = ?7, status = ?8, work_state = ?9, \
                closing_reason = ?10, updated_at = ?11, \
                binding_display_provenance = ?12, binding_local_display_value = ?13 \
          where id = ?1",
        params![
            item_id,
            backend_kind,
            adopted.identity.backend_key,
            backend_display_id,
            adopted.title,
            adopted.body,
            ticket_kind,
            adopted.status,
            work_state,
            closing_reason,
            now,
            stored_provenance,
            displaced_display_id,
        ],
    )?;

    let display_ids: HashMap<&str, &str> = graph
        .items
        .iter()
        .map(|item| (item.id.as_str(), item.display_id.as_str()))
        .collect();
    let mut queued_relationships = Vec::with_capacity(relationship_drafts.len());
    for draft in relationship_drafts {
        let sequence = mutations::append(
            conn,
            mutations::AppendRequest {
                mutation_type: draft.mutation_type,
                item_id: &draft.item_id,
                item_class: draft.item_class,
                payload: &draft.payload,
                promotion_operation_id: None,
                now_iso: now,
            },
        )?;
        let target_display_id = if draft.item_id == item_id {
            backend_display_id.clone()
        } else {
            display_ids
                .get(draft.item_id.as_str())
                .expect("relationship target belongs to the closed graph")
                .to_string()
        };
        queued_relationships.push(QueuedRelationshipMutation {
            sequence,
            mutation_type: draft.mutation_type,
            target_display_id,
        });
    }

    Ok(ReadoptReport {
        backend_display_id: backend_display_id.clone(),
        local_display_id: display_id,
        backend_key: adopted.identity.backend_key.clone(),
        title: adopted.title.clone(),
        ticket_kind,
        status: ItemStatus::of(adopted.status, work_state),
        queued_relationships,
    })
}

/// Read only the relationship graph that Re-Adopt can change.
fn readopt_graph(
    conn: &Connection,
    item_id: &str,
) -> Result<crate::domain::promotion_graph::PromotionGraph, AdoptStoreError> {
    match crate::store::promotion::read_graph(conn, item_id, false) {
        Ok(mut graph) => {
            // Promotion's read also gathers edges that touch the target's
            // parent or children. Re-Adopt changes only its target, so those
            // wider edges are outside Re-Adopt's relationship check.
            graph
                .dependencies
                .retain(|edge| edge.blocked_id == item_id || edge.blocking_id == item_id);
            Ok(graph)
        }
        Err(ReadGraphError::Storage(error)) => Err(error.into()),
        Err(ReadGraphError::BackendBinding(error)) => Err(error.into()),
    }
}

fn find_former_item_id(
    conn: &Connection,
    backend_kind: BackendKind,
    backend_key: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "select item_id from former_backend_identities where backend_kind = ?1 and backend_key = ?2",
        params![backend_kind, backend_key],
        |row| row.get(0),
    )
    .optional()
}

fn display_claim_error(err: rusqlite::Error, display_id: &str) -> AdoptStoreError {
    match err {
        rusqlite::Error::SqliteFailure(e, _)
            if e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                || e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY =>
        {
            AdoptStoreError::DisplayIdCollision(display_id.to_owned())
        }
        other => other.into(),
    }
}

/// Refuse Adopt before any Backend read while creation certainty is unresolved.
pub fn ensure_adopt_available(conn: &Connection) -> Result<(), AdoptStoreError> {
    if let Some(sequence) = applying_mutation_sequence(conn)? {
        return Err(AdoptStoreError::ApplyingMutation(sequence));
    }
    Ok(())
}

// ──────────────────────────────────────────────────────────────────────────
// Mutation Log decode (the engine's applicable-set load)
// ──────────────────────────────────────────────────────────────────────────

/// Error returned by the applicable-set load — [`load_applicable_mutations`]
/// and the per-Mutation [`resolve_backend_operation`].
#[derive(Debug, Error)]
pub enum LoadApplicableError {
    #[error(transparent)]
    BackendKind(#[from] crate::domain::backend_kind::ParseBackendKindError),
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    /// SQL CHECK accepted a `mutation_type` text value the [`MutationType`]
    /// enum does not decode — fires when schema and enum drift.
    #[error("unrecognised mutation_type: {0}")]
    UnknownMutationType(String),
    /// `mutation_type` decoded, but [`MutationPayload`] has no matching variant
    /// (today: `*_external_blocker`). A forward-compatibility guard so a
    /// future Mutation kind cannot be silently skipped.
    #[error("no payload projection for mutation kind: {0}")]
    PayloadVariantMissing(MutationType),
    /// `payload_json` parsed as JSON (the column's CHECK guarantees that) but
    /// did not match the variant's shape — Repository Store corruption.
    ///
    /// Names the row, because the decode is batched: one undecodable payload
    /// fails the whole run, and the operator's next move is `tk sync log
    /// <sequence>` on the row that caused it.
    #[error("mutation {sequence} ({mutation_type}) has malformed payload_json: {source}")]
    PayloadJson {
        sequence: i64,
        mutation_type: MutationType,
        #[source]
        source: serde_json::Error,
    },
    #[error("mutation {mutation_type} cannot target Item Class {item_class}")]
    OperationShapeMismatch {
        mutation_type: MutationType,
        item_class: ItemClass,
    },
    #[error("mutation {mutation_type} requires Backend identity for Item {item_id}")]
    MissingBackendIdentity {
        mutation_type: MutationType,
        item_id: String,
    },
    #[error("mutation {mutation_type} requires Ticket Kind for Item {item_id}")]
    MissingTicketKind {
        mutation_type: MutationType,
        item_id: String,
    },
}

/// One applicable Mutation Log entry, decoded but not yet bound to a backend
/// identity.
///
/// The engine materialises these once per run; the backend identities that
/// complete a [`BackendOperation`] are resolved per Mutation instead
/// ([`resolve_backend_operation`]), because a Promotion identity applied earlier in
/// the same run changes them (ADR-0036).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicableMutationRow {
    pub sequence: i64,
    pub mutation_type: MutationType,
    /// Internal stable `items.id` (NOT the Display ID — promote-safe).
    pub item_id: String,
    pub item_class: ItemClass,
    pub payload: MutationPayload,
}

/// Store-owned Mutation metadata paired with one Adapter-facing operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationDelivery {
    pub sequence: i64,
    pub operation: BackendOperation,
}

/// Decode the typed Mutation Log entries the engine should (re)apply.
///
/// Returns `state in ('pending','failed')` rows in `sequence` order. Decode
/// stays batched so one undecodable row fails the run before any backend write;
/// a single query is a consistent snapshot, and `sequences::next` allocates
/// inside `begin immediate`, so sequence order and commit order agree and rows
/// committed after this query are absent.
pub fn load_applicable_mutations(
    conn: &Connection,
) -> Result<Vec<ApplicableMutationRow>, LoadApplicableError> {
    let mut stmt = conn.prepare(
        "select sequence, mutation_type, item_id, item_class, payload_json \
           from mutations \
          where state in ('pending','failed') \
          order by sequence asc",
    )?;
    let mut rows = stmt.query([])?;

    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let sequence: i64 = row.get(0)?;
        let type_text: String = row.get(1)?;
        let item_id: String = row.get(2)?;
        let item_class: ItemClass = row.get(3)?;
        let payload_text: String = row.get(4)?;

        let mutation_type = MutationType::from_str(&type_text)
            .map_err(|_| LoadApplicableError::UnknownMutationType(type_text))?;
        let payload =
            mutations::decode_payload(mutation_type, &payload_text).map_err(
                |error| match error {
                    mutations::DecodePayloadError::Json(source) => {
                        LoadApplicableError::PayloadJson {
                            sequence,
                            mutation_type,
                            source,
                        }
                    }
                    mutations::DecodePayloadError::Unsupported => {
                        LoadApplicableError::PayloadVariantMissing(mutation_type)
                    }
                },
            )?;

        out.push(ApplicableMutationRow {
            sequence,
            mutation_type,
            item_id,
            item_class,
            payload,
        });
    }

    Ok(out)
}

/// Resolve one decoded row into a typed edit or creation operation.
///
/// Called immediately before each Apply rather than at load time: a Promotion
/// receipt committed earlier in the same run gives its Item a backend identity
/// that the Mutations ordered behind it need (ADR-0036 "Resolve backend
/// identity when the applicable Mutations are loaded" — rejected).
///
/// Dependency and Containment payloads carry a counterpart's internal
/// `items.id` (promote-safe). Its Backend identity is resolved immediately
/// before delivery; a missing identity rejects resolution before the Adapter
/// is invoked.
pub fn resolve_backend_operation(
    conn: &Connection,
    row: ApplicableMutationRow,
) -> Result<MutationDelivery, LoadApplicableError> {
    let ApplicableMutationRow {
        sequence,
        mutation_type,
        item_id,
        item_class,
        payload,
    } = row;
    let target = || backend_identity(conn, &item_id, mutation_type);
    let shape_error = || LoadApplicableError::OperationShapeMismatch {
        mutation_type,
        item_class,
    };

    let operation = match (mutation_type, payload) {
        (MutationType::UpdateTicket, MutationPayload::ContentEdit(content)) => {
            if item_class != ItemClass::Ticket {
                return Err(shape_error());
            }
            BackendOperation::Edit(BackendEdit::UpdateTicket {
                ticket: target()?,
                content,
            })
        }
        (MutationType::UpdateEpic, MutationPayload::ContentEdit(content)) => {
            if item_class != ItemClass::Epic {
                return Err(shape_error());
            }
            BackendOperation::Edit(BackendEdit::UpdateEpic {
                epic: target()?,
                content,
            })
        }
        (MutationType::SetItemStatus, MutationPayload::Lifecycle(change)) => {
            BackendOperation::Edit(BackendEdit::SetItemStatus {
                item: target()?,
                class: item_class,
                change,
            })
        }
        (MutationType::SetTicketPriority, MutationPayload::Priority(change)) => {
            if item_class != ItemClass::Ticket {
                return Err(shape_error());
            }
            BackendOperation::Edit(BackendEdit::SetTicketPriority {
                ticket: target()?,
                change,
            })
        }
        (MutationType::SetTicketEffort, MutationPayload::Effort(change)) => {
            if item_class != ItemClass::Ticket {
                return Err(shape_error());
            }
            BackendOperation::Edit(BackendEdit::SetTicketEffort {
                ticket: target()?,
                change,
            })
        }
        (MutationType::AddDependency, MutationPayload::DependencyRef(dependency)) => {
            BackendOperation::Edit(BackendEdit::AddDependency {
                blocked: target()?,
                blocking: backend_identity(conn, &dependency.blocking_id, mutation_type)?,
            })
        }
        (MutationType::RemoveDependency, MutationPayload::DependencyRef(dependency)) => {
            BackendOperation::Edit(BackendEdit::RemoveDependency {
                blocked: target()?,
                blocking: backend_identity(conn, &dependency.blocking_id, mutation_type)?,
            })
        }
        (MutationType::SetTicketContainer, MutationPayload::ContainerRef(reference)) => {
            if item_class != ItemClass::Ticket {
                return Err(shape_error());
            }
            BackendOperation::Edit(BackendEdit::SetTicketContainer {
                ticket: target()?,
                container: backend_identity(conn, &reference.container_id, mutation_type)?,
                container_class: conn.query_row(
                    "select item_class from items where id = ?1",
                    [&reference.container_id],
                    |row| row.get(0),
                )?,
            })
        }
        (MutationType::ClearTicketContainer, MutationPayload::ContainerRef(_)) => {
            if item_class != ItemClass::Ticket {
                return Err(shape_error());
            }
            // The payload keeps the Container it left for the Sync Log and the
            // emission-time same-Backend gate, but delivery does not resolve
            // it: clearing a 0..1 slot needs no counterpart address.
            BackendOperation::Edit(BackendEdit::ClearTicketContainer { ticket: target()? })
        }
        (MutationType::PromoteTicket, MutationPayload::Promotion(promotion)) => {
            if item_class != ItemClass::Ticket {
                return Err(shape_error());
            }
            let Promotion { title, body, .. } = promotion;
            let (ticket_kind, priority, effort) = conn.query_row(
                "select ticket_kind, priority, effort from items where id = ?1",
                params![item_id],
                |row| {
                    Ok((
                        row.get::<_, Option<TicketKind>>(0)?,
                        row.get::<_, Option<Priority>>(1)?,
                        row.get::<_, Option<Effort>>(2)?,
                    ))
                },
            )?;
            let ticket_kind =
                ticket_kind.ok_or_else(|| LoadApplicableError::MissingTicketKind {
                    mutation_type,
                    item_id: item_id.clone(),
                })?;
            BackendOperation::Create(BackendCreate::Ticket {
                snapshot: TitleBody { title, body },
                ticket_kind,
                fields: BackendTicketFields {
                    priority,
                    effort: BackendEffort::for_backend(promotion.backend_kind.parse()?, effort),
                },
            })
        }
        (MutationType::PromoteEpic, MutationPayload::Promotion(promotion)) => {
            if item_class != ItemClass::Epic {
                return Err(shape_error());
            }
            let Promotion { title, body, .. } = promotion;
            BackendOperation::Create(BackendCreate::Epic {
                snapshot: TitleBody { title, body },
            })
        }
        (MutationType::AddExternalBlocker | MutationType::ResolveExternalBlocker, _) => {
            return Err(LoadApplicableError::PayloadVariantMissing(mutation_type));
        }
        _ => return Err(shape_error()),
    };

    Ok(MutationDelivery {
        sequence,
        operation,
    })
}

fn backend_identity(
    conn: &Connection,
    item_id: &str,
    mutation_type: MutationType,
) -> Result<BackendItemIdentity, LoadApplicableError> {
    conn.query_row(
        "select backend_key, display_value from items where id = ?1 and backend_key is not null",
        [item_id],
        |row| {
            Ok(BackendItemIdentity {
                backend_key: row.get(0)?,
                display_id: row.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| LoadApplicableError::MissingBackendIdentity {
        mutation_type,
        item_id: item_id.to_owned(),
    })
}

// ──────────────────────────────────────────────────────────────────────────
// Backend outcomes / mark skipped / cursor
// ──────────────────────────────────────────────────────────────────────────

/// Error returned while persisting a Backend write outcome.
#[derive(Debug, Error)]
pub enum PersistMutationOutcomeError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    /// No `mutations` row matches `sequence`.
    #[error("mutation {0} not found")]
    MutationNotFound(i64),
    /// The matched row's prior state is `applied` or `skipped` — the engine
    /// must never request a transition out of a terminal state.
    #[error("mutation {0} is not in an applicable state")]
    MutationNotApplicable(i64),
    /// A Promotion receipt or creation attempt targeted an Item that is no
    /// longer Local. This contradicts the retained Promotion intent.
    #[error("Promotion Mutation {sequence} targets non-Local Item {item_id}")]
    TargetNotLocal { sequence: i64, item_id: String },
    #[error("Mutation {0} has an indeterminate Backend creation outcome")]
    ApplyingMutation(i64),
    /// The Store API does not match the row's Mutation Type.
    #[error("mutation {sequence} of type {mutation_type} cannot carry this receipt")]
    OperationShapeMismatch {
        sequence: i64,
        mutation_type: MutationType,
    },
    /// A `promote_*` row's `payload_json` did not decode as a [`Promotion`]
    /// payload — Repository Store corruption, the same fault
    /// [`LoadApplicableError::PayloadJson`] names on the load side, and named
    /// the same way: every sibling variant here carries its sequence, and the
    /// operator's next move is `tk sync log <sequence>`.
    #[error("mutation {sequence} has malformed payload_json: {source}")]
    PayloadJson {
        sequence: i64,
        #[source]
        source: serde_json::Error,
    },
    /// The Mutation state edge this outcome implies is not in the transition
    /// table. Every outcome path narrows the row to an applicable state before
    /// transitioning, so this names a Store-layer contract break.
    #[error(transparent)]
    Transition(#[from] mutations::IllegalTransition),
}

impl From<mutations::TransitionError> for PersistMutationOutcomeError {
    fn from(error: mutations::TransitionError) -> Self {
        match error {
            mutations::TransitionError::Storage(error) => Self::Storage(error),
            mutations::TransitionError::Illegal(error) => Self::Transition(error),
        }
    }
}

/// Record the outcome of an unresolved edit. Only pending or failed edit
/// Mutations qualify.
pub fn persist_edit_outcome(
    conn: &mut Connection,
    sequence: i64,
    outcome: &BackendEditOutcome,
    now: &str,
) -> Result<(), PersistMutationOutcomeError> {
    let tx = crate::store::write_transaction(conn)?;
    if let Some(applying) = applying_mutation_sequence(&tx)? {
        return Err(PersistMutationOutcomeError::ApplyingMutation(applying));
    }
    let (prior, mutation_type) = applicable_outcome_row(&tx, sequence)?;
    if mutation_type.is_promotion() {
        return Err(PersistMutationOutcomeError::OperationShapeMismatch {
            sequence,
            mutation_type,
        });
    }

    match outcome {
        BackendEditOutcome::Acknowledged => mutations::mark_applied(&tx, sequence, prior, now)?,
        BackendEditOutcome::Failed(failure) => {
            persist_failed(&tx, sequence, prior, failure, now)?;
        }
    }

    tx.commit()?;
    Ok(())
}

/// Persist one Backend creation outcome and apply a confirmed identity in the
/// same transaction as the Mutation state transition.
pub fn persist_create_outcome(
    conn: &mut Connection,
    sequence: i64,
    outcome: &BackendCreateOutcome,
    now: &str,
) -> Result<(), PersistMutationOutcomeError> {
    let tx = crate::store::write_transaction(conn)?;
    let row: Option<(MutationState, MutationType, String, String)> = tx
        .query_row(
            "select state, mutation_type, item_id, payload_json \
               from mutations where sequence = ?1",
            params![sequence],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (prior, mutation_type, item_id, payload_json) =
        row.ok_or(PersistMutationOutcomeError::MutationNotFound(sequence))?;
    if prior != MutationState::Applying {
        return Err(PersistMutationOutcomeError::MutationNotApplicable(sequence));
    }
    if !mutation_type.is_promotion() {
        return Err(PersistMutationOutcomeError::OperationShapeMismatch {
            sequence,
            mutation_type,
        });
    }
    // The non-Local precondition belongs to receipt application, which owns
    // it typed. Checking it here as well would refuse a Rejected or
    // Indeterminate outcome before its failure evidence is durable, leaving
    // the Mutation `applying` with nothing recorded against it.
    match outcome {
        BackendCreateOutcome::Created(identity) => {
            let payload: Promotion = serde_json::from_str(&payload_json)
                .map_err(|source| PersistMutationOutcomeError::PayloadJson { sequence, source })?;
            crate::store::promotion::apply_receipt(
                &tx,
                &item_id,
                &payload.backend_kind,
                identity,
                now,
            )
            .map_err(|error| match error {
                crate::store::promotion::ApplyReceiptError::Storage(error) => {
                    PersistMutationOutcomeError::Storage(error)
                }
                crate::store::promotion::ApplyReceiptError::ItemNotFound(_) => {
                    PersistMutationOutcomeError::MutationNotFound(sequence)
                }
                crate::store::promotion::ApplyReceiptError::TargetNotLocal(_) => {
                    PersistMutationOutcomeError::TargetNotLocal {
                        sequence,
                        item_id: item_id.clone(),
                    }
                }
            })?;
            mutations::mark_applied(&tx, sequence, prior, now)?;
        }
        BackendCreateOutcome::Rejected(failure) => {
            persist_failed(&tx, sequence, prior, failure, now)?;
        }
        BackendCreateOutcome::Indeterminate(failure) => {
            persist_applying_failure(&tx, sequence, failure, now)?;
        }
    }

    tx.commit()?;
    Ok(())
}

/// Durably mark a Promotion as in flight before invoking non-idempotent
/// Backend creation.
pub fn begin_create(
    conn: &mut Connection,
    sequence: i64,
    now: &str,
) -> Result<(), PersistMutationOutcomeError> {
    let tx = crate::store::write_transaction(conn)?;
    if let Some(applying) = applying_mutation_sequence(&tx)? {
        return Err(PersistMutationOutcomeError::ApplyingMutation(applying));
    }
    let row: Option<(MutationState, MutationType, Origin, String)> = tx
        .query_row(
            "select m.state, m.mutation_type, i.origin, m.item_id \
               from mutations m join items i on i.id = m.item_id \
              where m.sequence = ?1",
            params![sequence],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (state, mutation_type, origin, item_id) =
        row.ok_or(PersistMutationOutcomeError::MutationNotFound(sequence))?;
    if !matches!(state, MutationState::Pending | MutationState::Failed) {
        return Err(PersistMutationOutcomeError::MutationNotApplicable(sequence));
    }
    if !mutation_type.is_promotion() {
        return Err(PersistMutationOutcomeError::OperationShapeMismatch {
            sequence,
            mutation_type,
        });
    }
    if origin != Origin::Local {
        return Err(PersistMutationOutcomeError::TargetNotLocal { sequence, item_id });
    }
    mutations::transition(
        &tx,
        mutations::TransitionRequest {
            sequence,
            from: state,
            to: MutationState::Applying,
            failure: None,
            now,
        },
    )?;
    tx.commit()?;
    Ok(())
}

fn applicable_outcome_row(
    conn: &Connection,
    sequence: i64,
) -> Result<(MutationState, MutationType), PersistMutationOutcomeError> {
    let row = conn
        .query_row(
            "select state, mutation_type \
               from mutations where sequence = ?1",
            params![sequence],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let row = row.ok_or(PersistMutationOutcomeError::MutationNotFound(sequence))?;
    if !matches!(row.0, MutationState::Pending | MutationState::Failed) {
        return Err(PersistMutationOutcomeError::MutationNotApplicable(sequence));
    }
    Ok(row)
}

fn persist_failed(
    conn: &Connection,
    sequence: i64,
    prior: MutationState,
    failure: &Failure,
    now: &str,
) -> Result<(), mutations::TransitionError> {
    mutations::transition(
        conn,
        mutations::TransitionRequest {
            sequence,
            from: prior,
            to: MutationState::Failed,
            failure: Some(failure),
            now,
        },
    )
}

/// Record why a creation's effect stayed unknown without resolving the doubt:
/// the row keeps the `applying` barrier that only reconcile or retry lifts.
fn persist_applying_failure(
    conn: &Connection,
    sequence: i64,
    failure: &Failure,
    now: &str,
) -> Result<(), mutations::TransitionError> {
    mutations::transition(
        conn,
        mutations::TransitionRequest {
            sequence,
            from: MutationState::Applying,
            to: MutationState::Applying,
            failure: Some(failure),
            now,
        },
    )
}

/// Return the sequence of the globally blocking `applying` Mutation, if any.
pub fn applying_mutation_sequence(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "select sequence from mutations where state = 'applying' order by sequence limit 1",
        [],
        |r| r.get(0),
    )
    .optional()
}

/// The Mutation Log fields a diagnostic names: which Mutation, what state, and
/// the Item it targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationSummary {
    pub sequence: i64,
    pub state: MutationState,
    pub target_display_id: String,
    pub item_class: ItemClass,
}

/// The earliest nonterminal Mutation: the lowest Mutation Sequence in
/// `pending`, `failed`, or `applying` state, across the whole Mutation Log.
///
/// Deliberately not scoped to a Promotion Operation. A Promotion is appended
/// behind whatever the outbox already held, so the Mutation that stops the sync
/// may predate the operation and carry no Promotion Operation at all — an
/// operation-scoped query could never name it. It is also the only place the
/// answer exists when Apply hits an environment failure, which leaves the
/// in-flight row `pending` and writes no outcome.
pub fn earliest_applicable_mutation(
    conn: &Connection,
) -> rusqlite::Result<Option<MutationSummary>> {
    conn.query_row(
        "select m.sequence, m.state, i.display_value, i.item_class \
           from mutations m join items i on i.id = m.item_id \
          where m.state in ('pending','failed','applying') \
          order by m.sequence asc limit 1",
        [],
        |r| {
            Ok(MutationSummary {
                sequence: r.get(0)?,
                state: r.get(1)?,
                target_display_id: r.get(2)?,
                item_class: r.get(3)?,
            })
        },
    )
    .optional()
}

/// Local consequence of skipping one failed Mutation, returned by
/// [`mark_mutation_skipped`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipOutcome {
    Bypassed,
    RelinquishedClose { display_id: String },
}

/// Error returned by [`mark_mutation_skipped`].
#[derive(Debug, Error)]
pub enum MarkSkippedError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    /// No `mutations` row matches `sequence`.
    #[error("mutation {0} not found")]
    MutationNotFound(i64),
    /// The matched row's prior state is not `failed`. Skipping is only a
    /// curation tool for Mutations the backend has already rejected.
    #[error("mutation {0} is not in the failed state")]
    MutationNotFailed(i64),
    /// The matched row's Mutation Type is `promote_ticket` / `promote_epic`.
    /// Every Mutation the same Promotion Operation queued behind it targets,
    /// or names as a counterpart, an Item whose backend identity only this
    /// Promotion's receipt would assign (ADR-0036 Pending Promotion);
    /// skipping it would leave those Mutations with no key to apply against.
    ///
    /// Withdrawing a Promotion is operation-wide and spans those Mutations, so
    /// it is Promotion Cancellation's job, not Sync Skip's (ADR-0039). The
    /// refusal names the command that does it.
    #[error("mutation {0} is a Promotion and cannot be skipped")]
    CannotSkipPromotion(i64),
    /// The ADR-0046 reopen matched no row. `close_item` never appends a
    /// closing Mutation until its own transaction has already landed `done`,
    /// so a `failed` `set_item_status` row targeting `done` implies its Item
    /// is `done` too; this gate does not re-read the Item to confirm it. The
    /// `and status = 'done'` guard turns a broken instance of that invariant
    /// into a silent zero-row update rather than an impossible state, so it
    /// needs its own Repository Store invariant break instead of committing a
    /// Mutation the Store never actually relinquished.
    #[error("mutation {0}'s reopen matched no done Item")]
    ReopenMatchedNothing(i64),
    /// `items_no_escape_from_done` (migration 016) refused the reopen despite
    /// the failed closing Mutation this same transaction's gate confirmed
    /// exists — the one case its second exception (ADR-0046) exists to admit.
    #[error("mutation {0}'s reopen was refused by the done-terminal trigger")]
    ReopenRefusedByTrigger(i64),
    /// Sync Skip refuses any row that is not `failed`, which is the one legal
    /// `skipped` edge, so this names a Store-layer contract break.
    #[error(transparent)]
    Transition(#[from] mutations::IllegalTransition),
}

impl From<mutations::TransitionError> for MarkSkippedError {
    fn from(error: mutations::TransitionError) -> Self {
        match error {
            mutations::TransitionError::Storage(error) => Self::Storage(error),
            mutations::TransitionError::Illegal(error) => Self::Transition(error),
        }
    }
}

/// Skip one failed Mutation and commit before contacting the Backend.
/// Keep its failure for `tk sync log`. Promotions use `tk promote cancel`.
///
/// In the same transaction, schedule a refresh for a skipped content edit
/// or restore open Lifecycle for a skipped close. Pull imports Lifecycle
/// only for open Items (ADR-0046).
pub fn mark_mutation_skipped(
    conn: &mut Connection,
    _workflow: &RemoteWorkflowGuard,
    sequence: i64,
    now: &str,
) -> Result<SkipOutcome, MarkSkippedError> {
    let tx = crate::store::write_transaction(conn)?;

    // The gate reads the payload's target through SQL, not a Rust decode, so
    // it resolves a `set_item_status` payload that does not decode as
    // `Lifecycle` (ADR-0043's amendment). That keeps Skip available for such a
    // row once it is `failed`. A `pending` one never reaches `failed`, because
    // `load_applicable_mutations` decodes every applicable row before Apply
    // can fail any of them, and the state gate below admits only `failed`; its
    // recovery is Promotion Cancellation or Detach, which withdraw a
    // `set_item_status` row without decoding its payload.
    let row: Option<(MutationState, MutationType, Option<String>, String)> = tx
        .query_row(
            "select state, mutation_type, json_extract(payload_json, '$.status'), item_id \
               from mutations where sequence = ?1",
            params![sequence],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (prior, mutation_type, target_status, item_id) =
        row.ok_or(MarkSkippedError::MutationNotFound(sequence))?;
    // Ahead of the state gate on purpose: migration 010's CHECK makes
    // `applying` and `abandoned` Promotion-only, so asking the Mutation Type
    // first is what gets such a row the refusal that names `tk promote
    // cancel`, not the blunter "not failed" one.
    if mutation_type.is_promotion() {
        return Err(MarkSkippedError::CannotSkipPromotion(sequence));
    }
    // Exhaustive by name, like the Mutation Type match below: a Mutation state
    // added later has to answer whether Sync Skip may curate it, instead of
    // landing in a blanket "not failed" refusal nobody decided on.
    //
    // `failed`-only is ADR-0039's rule. `mutations::transition` refuses every
    // other edge into `skipped` on its own, so this gate is not what holds the
    // edge; it is what names the refusal. A row that reached `transition`
    // instead comes back as `MarkSkippedError::Transition`, which the operator
    // sees through the Ticket-bug frame (ADR-0043) rather than as a refusal
    // they can act on.
    match prior {
        MutationState::Failed => {}
        MutationState::Pending
        | MutationState::Skipped
        | MutationState::Cancelled
        | MutationState::Applied
        // Unreachable past the Promotion refusal above; named for the same
        // reason the Mutation Type match names its own Promotion arms.
        | MutationState::Applying
        | MutationState::Abandoned => {
            return Err(MarkSkippedError::MutationNotFailed(sequence));
        }
    }

    // Exhaustive by name, following `MutationType::is_promotion`: a Mutation
    // kind added later has to answer what abandoning it does to local state
    // instead of silently reading as `Bypassed`.
    //
    // The target comes from the row named by `sequence`, not from an `exists`
    // over the Item the way migration 016's trigger reads it. An Item can hold
    // both a spared non-closing `set_item_status` failure (migration 011) and
    // a real failed close, so an `exists` here would reopen the Item on the
    // strength of the wrong row and report a relinquishment that never
    // happened.
    let outcome = match mutation_type {
        MutationType::SetItemStatus
            if target_status.as_deref() == Some(Lifecycle::Done.text()) =>
        {
            SkipOutcome::RelinquishedClose {
                display_id: relinquish_close(&tx, &item_id, sequence, now)?,
            }
        }
        MutationType::UpdateTicket | MutationType::UpdateEpic => {
            tx.execute(
                "update items set content_refresh_pending = 1 where id = ?1 and origin = 'backend'",
                [&item_id],
            )?;
            SkipOutcome::Bypassed
        }
        MutationType::SetItemStatus
        | MutationType::SetTicketPriority
        | MutationType::SetTicketEffort
        | MutationType::SetTicketContainer
        | MutationType::ClearTicketContainer
        | MutationType::AddDependency
        | MutationType::RemoveDependency
        | MutationType::AddExternalBlocker
        | MutationType::ResolveExternalBlocker
        // Unreachable past the Promotion refusal above; named so the match
        // stays exhaustive rather than resting on that early return.
        | MutationType::PromoteTicket
        | MutationType::PromoteEpic => SkipOutcome::Bypassed,
    };

    mutations::transition(
        &tx,
        mutations::TransitionRequest {
            sequence,
            from: prior,
            to: MutationState::Skipped,
            failure: None,
            now,
        },
    )?;

    tx.commit()?;
    Ok(outcome)
}

/// Restore open Lifecycle and idle Work State before skipping the close.
/// The Store's done guard needs the closing Mutation to still be failed
/// (ADR-0046).
fn relinquish_close(
    tx: &Connection,
    item_id: &str,
    sequence: i64,
    now: &str,
) -> Result<String, MarkSkippedError> {
    let reopened = tx
        .execute(
            "update items \
                set status = ?2, work_state = ?3, closing_reason = null, updated_at = ?4 \
              where id = ?1 and status = ?5",
            params![
                item_id,
                Lifecycle::Open,
                WorkState::Idle,
                now,
                Lifecycle::Done,
            ],
        )
        .map_err(|err| match err {
            rusqlite::Error::SqliteFailure(e, _)
                if e.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER =>
            {
                MarkSkippedError::ReopenRefusedByTrigger(sequence)
            }
            other => other.into(),
        })?;
    // A failed close should still have a done Item. Abort the skip if
    // the reopen changed no rows so the Store keeps the outstanding intent.
    if reopened == 0 {
        return Err(MarkSkippedError::ReopenMatchedNothing(sequence));
    }
    Ok(repository::current_display_id(tx, item_id)?)
}

// ──────────────────────────────────────────────────────────────────────────
// Pending/failed count
// ──────────────────────────────────────────────────────────────────────────

/// The rendered fields of one Backend item, addressed by its backend identity.
/// `tk adopt` renders its outcome from this stored row, keeping the displayed
/// Priority tied to the Repository Store rather than Adapter input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendItemRow {
    pub display_id: String,
    pub ticket_kind: Option<TicketKind>,
    pub priority: Option<Priority>,
    pub status: ItemStatus,
    pub title: String,
}

/// Look up a Backend Ticket for an idempotent Adopt.
///
/// Exact canonical keys make a repeated Adopt Store-only without equating
/// same-numbered issues from different repositories; a Backend read
/// canonicalizes user input before the transactional idempotence check.
pub fn find_adopted_ticket(
    conn: &Connection,
    backend_kind: BackendKind,
    backend_key: &str,
) -> Result<Option<BackendItemRow>, AdoptStoreError> {
    let row = conn
        .query_row(
            "select item_class, display_value, ticket_kind, priority, status, title, \
                  work_state \
           from items \
          where backend_kind = ?1 and backend_key = ?2",
            params![backend_kind, backend_key],
            |row| {
                Ok((
                    row.get::<_, ItemClass>(0)?,
                    BackendItemRow {
                        display_id: row.get(1)?,
                        ticket_kind: row.get(2)?,
                        priority: row.get(3)?,
                        // Item Status is derived, not stored (ADR-0043).
                        status: ItemStatus::of(row.get(4)?, row.get(6)?),
                        title: row.get(5)?,
                    },
                ))
            },
        )
        .optional()?;
    match row {
        Some((ItemClass::Ticket, row)) => Ok(Some(row)),
        Some((ItemClass::Epic, row)) => Err(AdoptStoreError::BackendItemIsEpic(row.display_id)),
        None => Ok(None),
    }
}

/// How many **Unresolved Mutations** the Mutation Log holds, one count per
/// state.
///
/// Unresolved is `pending`, `failed`, or `applying` (GLOSSARY.md) — every
/// Mutation still waiting on a Backend. The three fields are that definition,
/// compile-checked: widening the set means adding a field here.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnresolvedMutationCounts {
    pub pending: i64,
    pub failed: i64,
    pub applying: i64,
}

impl UnresolvedMutationCounts {
    /// Every Unresolved Mutation, whatever its state.
    #[must_use]
    pub fn total(self) -> i64 {
        self.pending + self.failed + self.applying
    }
}

/// Read the Unresolved Mutation counts.
///
/// One query rather than one per state, so a concurrent transition cannot land
/// between two reads and produce a total the Mutation Log never held. The
/// `where` clause narrows the walk to `mutations_state_idx`; the aggregate
/// still returns one row, of zeros, when nothing matches.
pub fn unresolved_mutation_counts(conn: &Connection) -> rusqlite::Result<UnresolvedMutationCounts> {
    conn.query_row(
        "select count(case when state = ?1 then 1 end), \
                count(case when state = ?2 then 1 end), \
                count(case when state = ?3 then 1 end) \
           from mutations \
          where state in (?1, ?2, ?3)",
        (
            MutationState::Pending,
            MutationState::Failed,
            MutationState::Applying,
        ),
        |row| {
            Ok(UnresolvedMutationCounts {
                pending: row.get(0)?,
                failed: row.get(1)?,
                applying: row.get(2)?,
            })
        },
    )
}

/// Count every non-applied Mutation state, including withdrawn intent.
/// Absent states have no row; an empty result means the Mutation Log is clean.
pub(crate) fn mutation_state_counts(
    conn: &Connection,
) -> rusqlite::Result<Vec<(MutationState, i64)>> {
    let mut stmt = conn
        .prepare("select state, count(*) from mutations where state <> 'applied' group by state")?;
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

/// Open Items for full refresh and done Items awaiting a content refresh.
pub struct WorkingSet {
    pub full_targets: Vec<BackendItemIdentity>,
    pub content_targets: Vec<BackendItemIdentity>,
}

/// Return each set in creation order. The retained Backend kind must match
/// the Adapter, and no Promotion can be applying.
pub fn working_set(
    conn: &Connection,
    expected_kind: BackendKind,
) -> Result<WorkingSet, RefreshStoreError> {
    if let Some(sequence) = applying_mutation_sequence(conn)? {
        return Err(RefreshStoreError::ApplyingMutation(sequence));
    }
    ensure_backend_cohort(conn, expected_kind)?;
    let mut stmt = conn.prepare(
        "select backend_key, display_value, status from items \
          where backend_kind = ?1 and backend_key is not null \
            and (status = 'open' or content_refresh_pending = 1) \
          order by created_seq asc",
    )?;
    let mut rows = stmt.query([expected_kind.text()])?;
    let mut full_targets = Vec::new();
    let mut content_targets = Vec::new();
    while let Some(row) = rows.next()? {
        let item = BackendItemIdentity {
            backend_key: row.get(0)?,
            display_id: row.get(1)?,
        };
        match row.get::<_, Lifecycle>(2)? {
            Lifecycle::Open => full_targets.push(item),
            Lifecycle::Done => content_targets.push(item),
        }
    }
    Ok(WorkingSet {
        full_targets,
        content_targets,
    })
}

enum Refresh<'a> {
    Full(&'a BackendItemRefresh),
    Content(&'a BoundItemContent),
}

/// Merge collected refresh results atomically. Refreshes address already-known
/// keys and therefore cannot insert or alter identity, Origin, Display ID, or
/// Item Class.
///
/// Returns the relationships the Backend lists that the merge skipped
/// because tk refuses them (ADR-0056).
pub fn merge_backend_refreshes(
    conn: &mut Connection,
    expected_kind: BackendKind,
    full: &[(String, BackendItemRefresh)],
    content: &[(String, BoundItemContent)],
    now: &str,
) -> Result<SkippedRelationships, RefreshStoreError> {
    if full.is_empty() && content.is_empty() {
        return Ok(SkippedRelationships::default());
    }
    let tx = crate::store::write_transaction(conn)?;
    if let Some(sequence) = applying_mutation_sequence(&tx)? {
        return Err(RefreshStoreError::ApplyingMutation(sequence));
    }
    ensure_refresh_remote(&tx, expected_kind)?;
    ensure_backend_cohort(&tx, expected_kind)?;
    let shields = local_shields(&tx)?;
    let mut additions = Vec::new();
    let mut containments = Vec::new();
    let full_reads = full
        .iter()
        .map(|(key, refresh)| (key.as_str(), Refresh::Full(refresh)));
    let content_reads = content
        .iter()
        .map(|(key, refresh)| (key.as_str(), Refresh::Content(refresh)));
    for (key, refresh) in full_reads.chain(content_reads) {
        let existing = tx
            .query_row(
                "select id, item_class, display_value, status, content_refresh_pending from items \
                  where backend_kind = ?1 and backend_key = ?2",
                params![expected_kind, key],
                |row| {
                    let target = (row.get::<_, String>(0)?, row.get::<_, ItemClass>(1)?);
                    Ok((
                        target,
                        row.get::<_, String>(2)?,
                        row.get::<_, Lifecycle>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((target, display_id, lifecycle, content_refresh_pending)) = existing else {
            continue;
        };
        let (item_id, item_class) = &target;
        let (title, body, full_refresh) = match refresh {
            Refresh::Full(refresh) => {
                if let Some(binding) = &refresh.binding {
                    check_pull_binding(&tx, expected_kind, &display_id, *item_class, binding)?;
                }
                // A local close can land while a full read is in flight.
                let full = (lifecycle == Lifecycle::Open).then_some(refresh);
                (refresh.title.as_str(), refresh.body.as_str(), full)
            }
            Refresh::Content(content) => {
                if let Some(actual) = content.item_class {
                    check_pull_class(&display_id, *item_class, actual)?;
                }
                (content.title.as_str(), content.body.as_str(), None)
            }
        };
        if full_refresh.is_none() && !content_refresh_pending {
            continue;
        }
        let content_shield = shields.content.get(&target).copied().unwrap_or_default();
        let title_write = (!content_shield.title).then_some(title);
        let body_write = (!content_shield.body).then_some(body);
        let Some(refresh) = full_refresh else {
            tx.execute(
                "update items set title = coalesce(?2, title), body = coalesce(?3, body), \
                    updated_at = max(updated_at, ?4), content_refresh_pending = 0 where id = ?1",
                params![item_id, title_write, body_write, now],
            )?;
            continue;
        };
        let BackendItemRefresh {
            status,
            ticket_kind,
            ticket_fields,
            blocked_by,
            container,
            ..
        } = refresh;
        follow_backend_edges(
            &tx,
            expected_kind,
            &shields,
            item_id,
            blocked_by,
            &mut additions,
        )?;
        if *item_class == ItemClass::Ticket {
            follow_backend_container(
                &tx,
                expected_kind,
                &shields,
                item_id,
                container.as_deref(),
                &mut containments,
            )?;
        }
        // None leaves the field unchanged; Some(None) clears it. Keep the
        // write flag separate from the value so a shield also protects clears.
        let priority_write = ticket_fields
            .map(|fields| fields.priority)
            .filter(|_| !shields.priority.contains(item_id.as_str()));
        let effort_write = ticket_fields
            .and_then(|fields| fields.effort.shared())
            .filter(|_| !shields.effort.contains(item_id.as_str()));
        let work_state_write: Option<WorkState> = match status {
            Lifecycle::Open => None,
            Lifecycle::Done => Some(WorkState::Idle),
        };
        // Pull never imports Work State. A Backend close still clears it as a
        // local consequence, while an open refresh must not undo `tk start`
        // (ADR-0043). Title/body shielding does not affect Lifecycle
        // or Ticket Kind (ADR-0058). Only Tickets carry Priority and Effort;
        // Selection State does not constrain either field.
        tx.execute(
            "update items set title = coalesce(?2, title), body = coalesce(?3, body), updated_at = max(updated_at, ?5), \
              ticket_kind = case when item_class = 'ticket' then coalesce(?6, ticket_kind) else ticket_kind end, \
              priority = case when item_class = 'ticket' and ?11 then ?8 else priority end, \
              effort = case when item_class = 'ticket' and ?9 then ?10 else effort end, \
              status = ?4, \
              work_state = coalesce(?7, work_state), content_refresh_pending = 0 \
              where id = ?1",
            params![item_id, title_write, body_write, status, now,
                ticket_kind, work_state_write, priority_write.flatten(),
                effort_write.is_some(), effort_write.flatten(), priority_write.is_some()],
        )?;
    }
    // Every removal and clear above lands before any addition. Dependencies
    // go before Containment, so when both arrive in this Pull and together
    // would close a cycle, Pull drops the Containment, which costs only
    // grouping (ADR-0056).
    let skipped = SkippedRelationships {
        dependencies: add_backend_edges(&tx, &additions, now)?,
        containments: set_backend_containers(&tx, &containments)?,
    };
    tx.commit()?;
    Ok(skipped)
}

fn check_pull_binding(
    conn: &Connection,
    kind: BackendKind,
    display_id: &str,
    item_class: ItemClass,
    observed: &PullBindingObservation,
) -> Result<(), RefreshStoreError> {
    check_pull_class(display_id, item_class, observed.item_class)?;
    let mut display = conn.prepare_cached(
        "select display_value from items where backend_kind = ?1 and backend_key = ?2",
    )?;
    for identity in &observed.linked_items {
        let expected: Option<String> = display
            .query_row(params![kind, identity.backend_key], |row| row.get(0))
            .optional()?;
        if let Some(expected) = expected
            && expected != identity.display_id
        {
            return Err(RefreshStoreError::LinkedDisplayIdChanged {
                item: display_id.into(),
                expected,
                actual: identity.display_id.clone(),
            });
        }
    }
    Ok(())
}

fn check_pull_class(
    display_id: &str,
    expected: ItemClass,
    actual: ItemClass,
) -> Result<(), RefreshStoreError> {
    if actual != expected {
        return Err(RefreshStoreError::ItemClassChanged {
            item: display_id.into(),
            expected: expected.label(),
            actual: actual.label(),
        });
    }
    Ok(())
}

/// A Container Pull sets after Dependencies land, with the Local Container
/// [`follow_backend_container`] cleared from the Ticket.
struct QueuedContainer {
    ticket_id: String,
    container_id: String,
    /// Put back if tk refuses `container_id`, so a refused parent leaves a
    /// Local Container as it was (ADR-0056).
    local: Option<String>,
}

/// Bring one refreshed Ticket's Containment in line with the Backend
/// (ADR-0056): clear a bound Container the Backend no longer lists, and queue
/// in `containments` a bound Container it lists that tk lacks. A Local
/// Container stays until the Backend lists a bound one, which replaces it.
///
/// Clears happen here, before Dependencies land, so their cycle check never
/// counts a Container the Ticket is leaving.
///
/// A bound Container counts whatever its Lifecycle; a key tk has no bound
/// Item for counts as none. A Ticket an unresolved Containment Mutation
/// shields is left as it is.
fn follow_backend_container(
    conn: &Connection,
    kind: BackendKind,
    shields: &LocalShields,
    ticket_id: &str,
    container: Option<&str>,
    containments: &mut Vec<QueuedContainer>,
) -> rusqlite::Result<()> {
    if shields.containers.contains(ticket_id) {
        return Ok(());
    }
    let listed = match container {
        Some(key) => bound_item_id(conn, kind, key)?,
        None => None,
    };
    let (stored, stored_is_bound): (Option<String>, bool) = conn
        .prepare_cached(
            "select t.container_id, \
                    coalesce(c.backend_kind = ?2 and c.backend_key is not null, 0) \
               from items t left join items c on c.id = t.container_id \
              where t.id = ?1",
        )?
        .query_row(params![ticket_id, kind], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    if listed == stored || (listed.is_none() && !stored_is_bound) {
        return Ok(());
    }
    if stored.is_some() {
        containment::clear(conn, ticket_id)?;
    }
    if let Some(container_id) = listed {
        containments.push(QueuedContainer {
            ticket_id: ticket_id.to_owned(),
            container_id,
            local: stored.filter(|_| !stored_is_bound),
        });
    }
    Ok(())
}

/// Set each queued Backend Container, skipping one [`containment::check`]
/// refuses and putting back the Local Container it would have replaced.
///
/// The Local Container goes back through the same check, so a Dependency
/// this Pull added wins over it: if putting it back would close a cycle, the
/// Ticket keeps no Container.
fn set_backend_containers(
    conn: &Connection,
    containments: &[QueuedContainer],
) -> rusqlite::Result<Vec<SkippedContainment>> {
    let mut skipped = Vec::new();
    for QueuedContainer {
        ticket_id,
        container_id,
        local,
    } in containments
    {
        let refusal = match containment::set(conn, ticket_id, container_id) {
            Ok(()) => continue,
            Err(ContainmentError::Sqlite(err)) => return Err(err),
            Err(refusal) => refusal,
        };
        skipped.push(SkippedContainment {
            ticket_display_id: repository::current_display_id(conn, ticket_id)?,
            container_display_id: repository::current_display_id(conn, container_id)?,
            reason: refusal.to_string(),
        });
        if let Some(local) = local
            && let Err(ContainmentError::Sqlite(err)) = containment::set(conn, ticket_id, local)
        {
            return Err(err);
        }
    }
    Ok(skipped)
}

/// Bring one refreshed Blocked Item's edges in line with the Backend's list
/// (ADR-0056): delete the edges it no longer lists, and queue in `additions`
/// the ones it lists that tk lacks. Additions wait for every refresh's
/// removals, so a removal that breaks a cycle cannot leave an addition skipped.
///
/// Only a Blocking Item bound to this Backend can round-trip, whatever its
/// Lifecycle; a key tk has no bound Item for is ignored. A pair an unresolved
/// Dependency Mutation shields is left as it is.
///
/// Additions come out sorted, so skip warnings print in a stable order.
fn follow_backend_edges(
    conn: &Connection,
    kind: BackendKind,
    shields: &LocalShields,
    blocked_id: &str,
    blocked_by: &[String],
    additions: &mut Vec<(String, String)>,
) -> rusqlite::Result<()> {
    let mut backend = BTreeSet::new();
    for key in blocked_by {
        if let Some(id) = bound_item_id(conn, kind, key)? {
            backend.insert(id);
        }
    }
    let local = conn
        .prepare_cached(
            "select d.blocking_id from dependencies d \
               join items blocking on blocking.id = d.blocking_id \
              where d.blocked_id = ?1 \
                and blocking.backend_kind = ?2 and blocking.backend_key is not null",
        )?
        .query_map(params![blocked_id, kind], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<BTreeSet<_>>>()?;
    let shielded = |blocking_id: &String| {
        shields
            .dependencies
            .contains(&(blocked_id.to_owned(), blocking_id.clone()))
    };
    for blocking_id in local.difference(&backend).filter(|id| !shielded(id)) {
        dependency::delete_edge(
            conn,
            DependencyEdge {
                blocked_id,
                blocking_id,
            },
        )?;
    }
    additions.extend(
        backend
            .difference(&local)
            .filter(|id| !shielded(id))
            .map(|blocking_id| (blocked_id.to_owned(), blocking_id.clone())),
    );
    Ok(())
}

/// The Item bound to `key` on this Backend, whatever its Lifecycle, or `None`
/// when tk has none.
fn bound_item_id(
    conn: &Connection,
    kind: BackendKind,
    key: &str,
) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached("select id from items where backend_kind = ?1 and backend_key = ?2")?
        .query_row(params![kind, key], |row| row.get(0))
        .optional()
}

/// Add each queued Backend edge, skipping one whose Blocking Item already
/// waits on its Blocked Item.
fn add_backend_edges(
    conn: &Connection,
    additions: &[(String, String)],
    now: &str,
) -> rusqlite::Result<Vec<SkippedDependency>> {
    let mut skipped = Vec::new();
    for (blocked_id, blocking_id) in additions {
        match dependency::wait_path_display_ids(conn, blocking_id, blocked_id)? {
            None => {
                dependency::insert_edge(
                    conn,
                    DependencyEdge {
                        blocked_id,
                        blocking_id,
                    },
                    now,
                )?;
            }
            Some(through_display_ids) => skipped.push(SkippedDependency {
                blocked_display_id: repository::current_display_id(conn, blocked_id)?,
                blocking_display_id: repository::current_display_id(conn, blocking_id)?,
                through_display_ids,
            }),
        }
    }
    Ok(skipped)
}

#[derive(Clone, Copy, Default)]
struct ContentShield {
    title: bool,
    body: bool,
}

/// What unresolved local intent shields from a Backend Pull (ADR-0058).
struct LocalShields {
    content: HashMap<(String, ItemClass), ContentShield>,
    /// Tickets whose unresolved Priority Mutation shields Priority.
    priority: HashSet<String>,
    /// Tickets whose unresolved Effort Mutation shields Effort.
    effort: HashSet<String>,
    /// (Blocked Item, Blocking Item) pairs an unresolved Dependency Mutation
    /// shields (ADR-0056).
    dependencies: HashSet<(String, String)>,
    /// Tickets whose unresolved Containment Mutation shields their Container
    /// (ADR-0056).
    containers: HashSet<String>,
}

/// Pool shields from all pending and failed Mutations: a later row cannot
/// remove an earlier shield. Only content and Dependency shields depend on
/// payloads; an unreadable one stops Pull before it can overwrite a field or
/// edge the Mutation meant to keep.
fn local_shields(conn: &Connection) -> Result<LocalShields, RefreshStoreError> {
    let mut stmt = conn.prepare(
        "select item_id, item_class, mutation_type, sequence, payload_json from mutations \
          where state in ('pending', 'failed')",
    )?;
    let mut rows = stmt.query([])?;
    let mut shields = LocalShields {
        content: HashMap::new(),
        priority: HashSet::new(),
        effort: HashSet::new(),
        dependencies: HashSet::new(),
        containers: HashSet::new(),
    };
    while let Some(row) = rows.next()? {
        let item_id: String = row.get(0)?;
        let item_class: ItemClass = row.get(1)?;
        let mutation_type: MutationType = row.get(2)?;
        let sequence = row.get(3)?;
        let malformed = |source| RefreshStoreError::PayloadJson {
            sequence,
            mutation_type,
            source,
        };
        match mutation_type {
            MutationType::UpdateTicket | MutationType::UpdateEpic => {
                let payload: String = row.get(4)?;
                let content = mutations::decode_content_edit(&payload).map_err(malformed)?;
                let shield = shields.content.entry((item_id, item_class)).or_default();
                shield.title |= content.title().is_some();
                shield.body |= content.body().is_some();
            }
            MutationType::SetTicketPriority => {
                shields.priority.insert(item_id);
            }
            MutationType::SetTicketEffort => {
                shields.effort.insert(item_id);
            }
            MutationType::AddDependency | MutationType::RemoveDependency => {
                let payload: String = row.get(4)?;
                let blocking_id = mutations::addressed_counterpart_id(mutation_type, &payload)
                    .map_err(malformed)?;
                if let Some(blocking_id) = blocking_id {
                    shields.dependencies.insert((item_id, blocking_id));
                }
            }
            MutationType::SetTicketContainer | MutationType::ClearTicketContainer => {
                shields.containers.insert(item_id);
            }
            MutationType::SetItemStatus
            | MutationType::AddExternalBlocker
            | MutationType::ResolveExternalBlocker
            | MutationType::PromoteTicket
            | MutationType::PromoteEpic => {}
        }
    }
    Ok(shields)
}

/// The single Backend kind retained backend-bound state belongs to, or `None`
/// when no such state exists. Errors when that state spans more than one kind.
fn retained_backend_kind(conn: &Connection) -> Result<Option<BackendKind>, BackendCohortError> {
    let kinds = retained_backend_kinds(conn)?;
    if kinds.len() > 1 {
        return Err(BackendCohortError::MultipleBackendKinds);
    }
    Ok(kinds.first().copied())
}

/// Validate that retained Backend-bound state belongs to the operation's Adapter.
pub(crate) fn ensure_backend_cohort(
    conn: &Connection,
    expected: BackendKind,
) -> Result<(), BackendCohortError> {
    if let Some(retained) = retained_backend_kind(conn)?
        && retained != expected
    {
        return Err(BackendCohortError::BackendKindMismatch { expected, retained });
    }
    Ok(())
}

fn retained_backend_kinds(conn: &Connection) -> Result<Vec<BackendKind>, BackendCohortError> {
    let mut stmt = conn.prepare(
        "select distinct backend_kind from ( \
           select backend_kind from items where backend_kind is not null \
           union all \
           select json_extract(payload_json, '$.backend_kind') from mutations \
             where mutation_type in ('promote_ticket', 'promote_epic') \
               and state in ('pending', 'failed', 'applying') \
         ) where backend_kind is not null",
    )?;
    let texts = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut kinds = Vec::with_capacity(texts.len());
    for text in texts {
        let kind = text
            .parse()
            .map_err(|_| BackendCohortError::UnknownBackendKind(text))?;
        kinds.push(kind);
    }
    Ok(kinds)
}

/// The kind of the Remote that owns the Sync Cursor.
pub(crate) fn configured_remote_kind(conn: &Connection) -> rusqlite::Result<Option<BackendKind>> {
    conn.query_row(
        "select r.backend_kind from remotes r join sync_cursors c on c.remote_name = r.name \
          where r.name = 'primary'",
        [],
        |row| row.get(0),
    )
    .optional()
}

fn ensure_adopt_remote(conn: &Connection, expected: BackendKind) -> Result<(), AdoptStoreError> {
    let actual = configured_remote_kind(conn)?;
    if actual != Some(expected) {
        return Err(AdoptStoreError::RemoteChanged { expected, actual });
    }
    Ok(())
}

fn ensure_refresh_remote(
    conn: &Connection,
    expected: BackendKind,
) -> Result<(), RefreshStoreError> {
    let actual = configured_remote_kind(conn)?;
    if actual != Some(expected) {
        return Err(RefreshStoreError::RemoteChanged { expected, actual });
    }
    Ok(())
}

// ──────────────────────────────────────────────────────────────────────────
// Remote set / clear (tk remote set / tk remote clear)
// ──────────────────────────────────────────────────────────────────────────

#[derive(Debug)]
pub(crate) enum RemoteConfig {
    Github,
    Jira(JiraRemote),
}

impl RemoteConfig {
    fn kind(&self) -> BackendKind {
        match self {
            Self::Github => BackendKind::Github,
            Self::Jira(_) => BackendKind::Jira,
        }
    }

    fn from_stored(kind: BackendKind, json: &str) -> Result<Self, serde_json::Error> {
        match kind {
            BackendKind::Github => Ok(Self::Github),
            BackendKind::Jira => serde_json::from_str(json).map(Self::Jira),
        }
    }
}

impl std::fmt::Display for RemoteConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Github => f.write_str("github"),
            Self::Jira(config) => write!(
                f,
                "jira ({} / {}, Done status '{}')",
                config.site(),
                config.project(),
                config.done_status()
            ),
        }
    }
}

#[derive(Debug, Error)]
pub enum ReadRemoteError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    #[error("invalid stored Jira Remote configuration: {0}")]
    InvalidConfig(#[from] serde_json::Error),
}

pub(crate) fn configured_remote(
    conn: &Connection,
) -> Result<Option<RemoteConfig>, ReadRemoteError> {
    remote_row(conn)?
        .filter(|row| row.has_cursor)
        .map(|row| RemoteConfig::from_stored(row.kind, &row.json).map_err(ReadRemoteError::from))
        .transpose()
}

struct RemoteRow {
    kind: BackendKind,
    json: String,
    has_cursor: bool,
}

fn remote_row(conn: &Connection) -> rusqlite::Result<Option<RemoteRow>> {
    conn.query_row(
        "select r.backend_kind, r.config_json, c.remote_name is not null \
           from remotes r left join sync_cursors c on c.remote_name = r.name \
          where r.name = 'primary'",
        [],
        |row| {
            Ok(RemoteRow {
                kind: row.get(0)?,
                json: row.get(1)?,
                has_cursor: row.get(2)?,
            })
        },
    )
    .optional()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetRemoteOutcome {
    Configured,
    Updated,
    Unchanged,
}

/// A failure to configure or restore the Remote.
#[derive(Debug, Error)]
pub enum SetRemoteError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    #[error(transparent)]
    BackendCohort(#[from] BackendCohortError),
    #[error(transparent)]
    ReadRemote(#[from] ReadRemoteError),
    #[error("Jira project '{0}' conflicts with the local Display ID prefix")]
    JiraPrefixCollision(String),
    #[error("Repository Store is missing the display_prefix seed")]
    MissingDisplayPrefix,
    #[error("Jira-bound Items or unresolved Promotions have no retained Remote target")]
    MissingJiraTarget,
    #[error(
        "Jira target is pinned to {site} / {project}; detach bound Items and resolve or cancel Promotions before changing it"
    )]
    JiraTargetConflict { site: String, project: String },
    #[error(
        "cannot configure {requested} Remote while retained backend-bound state uses {retained}"
    )]
    BackendKindConflict {
        requested: BackendKind,
        retained: BackendKind,
    },
    #[error("Remote is already configured for {existing}; clear it before configuring {requested}")]
    RemoteKindConflict {
        requested: BackendKind,
        existing: BackendKind,
    },
}

/// Set or restore the Remote and its cursor in one transaction. Updating a
/// configured Remote keeps its cursor.
pub(crate) fn set_remote(
    conn: &mut Connection,
    config: &RemoteConfig,
    now: &str,
) -> Result<SetRemoteOutcome, SetRemoteError> {
    let tx = crate::store::write_transaction(conn)?;
    let kind = config.kind();
    let retained = retained_backend_kind(&tx)?;
    let existing = remote_row(&tx)?;
    let configured = existing.as_ref().filter(|row| row.has_cursor);

    if let Some(retained) = retained
        && retained != kind
    {
        return Err(SetRemoteError::BackendKindConflict {
            requested: kind,
            retained,
        });
    }

    if let Some(row) = configured
        && row.kind != kind
    {
        return Err(SetRemoteError::RemoteKindConflict {
            requested: kind,
            existing: row.kind,
        });
    }

    let config_json = match config {
        RemoteConfig::Github if configured.is_some() => return Ok(SetRemoteOutcome::Unchanged),
        RemoteConfig::Github => "{}".into(),
        RemoteConfig::Jira(jira) => {
            let prefix =
                repository::display_prefix(&tx)?.ok_or(SetRemoteError::MissingDisplayPrefix)?;
            if prefix.eq_ignore_ascii_case(jira.project()) {
                return Err(SetRemoteError::JiraPrefixCollision(
                    jira.project().to_owned(),
                ));
            }
            if retained == Some(BackendKind::Jira) {
                let row = existing
                    .as_ref()
                    .filter(|row| row.kind == kind)
                    .ok_or(SetRemoteError::MissingJiraTarget)?;
                let previous: JiraRemote =
                    serde_json::from_str(&row.json).map_err(ReadRemoteError::from)?;
                if !jira.same_target(&previous) {
                    return Err(SetRemoteError::JiraTargetConflict {
                        site: previous.site().to_owned(),
                        project: previous.project().to_owned(),
                    });
                }
            }
            serde_json::to_string(jira).expect("Jira Remote contains only strings")
        }
    };

    if let Some(row) = configured {
        if row.json == config_json {
            return Ok(SetRemoteOutcome::Unchanged);
        }
        tx.execute(
            "update remotes set config_json = ?1, updated_at = ?2 where name = 'primary'",
            params![config_json, now],
        )?;
        tx.commit()?;
        return Ok(SetRemoteOutcome::Updated);
    }

    tx.execute(
        "insert into remotes(name, backend_kind, config_json, created_at, updated_at) \
         values ('primary', ?1, ?2, ?3, ?3) \
         on conflict(name) do update set backend_kind = excluded.backend_kind, \
             config_json = excluded.config_json, created_at = excluded.created_at, \
             updated_at = excluded.updated_at",
        params![kind, config_json, now],
    )?;
    tx.execute(
        "insert into sync_cursors(remote_name, backend_kind, last_applied_sequence, updated_at) \
         values ('primary', ?1, 0, ?2)",
        params![kind, now],
    )?;

    tx.commit()?;
    Ok(SetRemoteOutcome::Configured)
}

/// Error returned by [`clear_remote`].
#[derive(Debug, Error)]
pub enum ClearRemoteError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    #[error("no Remote configured")]
    NotConfigured,
    /// Pending or failed Mutations still target the Backend; removing the
    /// Remote would orphan them (GLOSSARY.md). Carries the count for the
    /// verbatim diagnostic.
    #[error(
        "{0} pending or failed Mutation(s) would be orphaned; resolve them before clearing the Remote. Run 'tk sync' to apply them, or 'tk sync --skip <mutation-id>' to bypass a failed one"
    )]
    WouldOrphan(i64),
    /// The same refusal with a Promotion among the in-flight rows. Sync Skip
    /// refuses a Promotion, so the guidance names the operation that can
    /// actually clear it (ADR-0039).
    #[error(
        "{count} pending or failed Mutation(s) would be orphaned, including Promotion Mutation {promotion}; resolve them before clearing the Remote. Run 'tk promote cancel <id>' to withdraw a Promotion Operation the Backend will never accept"
    )]
    WouldOrphanPromotion { count: i64, promotion: i64 },
    /// A creation whose outcome tk never observed is unresolved intent against
    /// this Remote, so tk refuses to clear it (GLOSSARY.md). Carries the Mutation
    /// Sequence for the verbatim diagnostic.
    #[error(
        "Mutation {0} has an indeterminate Backend creation outcome; resolve it before clearing the Remote. Run 'tk promote reconcile <id> <backend-key>' if the Backend object exists, 'tk promote retry <id>' only when creating it again is safe, or 'tk promote cancel <id>' to withdraw the Promotion Operation, leaving any object it created untracked"
    )]
    ApplyingMutation(i64),
}

/// Clear the Remote unless unresolved Mutations need it. Keep the Jira
/// target pinned while any Item is still bound (ADR-0060).
pub fn clear_remote(conn: &mut Connection) -> Result<(), ClearRemoteError> {
    let tx = crate::store::write_transaction(conn)?;

    let Some(kind) = configured_remote_kind(&tx)? else {
        return Err(ClearRemoteError::NotConfigured);
    };

    if let Some(sequence) = applying_mutation_sequence(&tx)? {
        return Err(ClearRemoteError::ApplyingMutation(sequence));
    }

    let in_flight = unresolved_mutation_counts(&tx)?.total();
    if in_flight > 0 {
        return Err(match earliest_in_flight_promotion(&tx)? {
            Some(promotion) => ClearRemoteError::WouldOrphanPromotion {
                count: in_flight,
                promotion,
            },
            None => ClearRemoteError::WouldOrphan(in_flight),
        });
    }

    tx.execute("delete from sync_cursors where remote_name = 'primary'", [])?;
    let keep_target = kind == BackendKind::Jira
        && tx.query_row(
            "select exists(select 1 from items where backend_kind = 'jira')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
    if !keep_target {
        tx.execute("delete from remotes where name = 'primary'", [])?;
    }

    tx.commit()?;
    Ok(())
}

/// The lowest Mutation Sequence of an in-flight Promotion, if the outbox holds
/// one. Names the Promotion whose Promotion Operation the clear refusal points
/// the operator at.
fn earliest_in_flight_promotion(conn: &Connection) -> rusqlite::Result<Option<i64>> {
    conn.query_row(
        "select sequence from mutations \
          where state in ('pending','failed') \
            and mutation_type in ('promote_ticket','promote_epic') \
          order by sequence limit 1",
        [],
        |r| r.get(0),
    )
    .optional()
}

// ──────────────────────────────────────────────────────────────────────────
// Mutation Log read (tk sync log)
// ──────────────────────────────────────────────────────────────────────────

/// Filter for the `tk sync log` list view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogListFilter {
    /// Every state but `applied` — a withdrawal is visible without a flag.
    Default,
    Pending,
    Failed,
    Skipped,
    Cancelled,
    /// Only Promotions withdrawn while their outcome was unobserved — the only
    /// rows that mean tk may have left a Backend object behind (ADR-0039).
    Abandoned,
}

/// One row of the `tk sync log` list view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogListRow {
    pub sequence: i64,
    pub state: MutationState,
    pub mutation_type: MutationType,
    pub target_display_id: String,
    /// Class of the target Item, mirroring [`LogDetailRow::item_class`] so
    /// both log views describe their target the same way.
    pub item_class: ItemClass,
    pub created_at: Timestamp,
    /// Decoded `Failure.detail`; set for failed and indeterminate applying rows.
    pub failure_detail: Option<String>,
    /// Decoded `Failure.class`; set for rows carrying failure evidence. `Some(Unknown)` is
    /// a failure tk could not classify — rendering suppresses it.
    pub failure_class: Option<FailureClass>,
}

/// One row of the `tk sync log <sequence>` detail view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogDetailRow {
    pub sequence: i64,
    pub state: MutationState,
    pub mutation_type: MutationType,
    pub target_display_id: String,
    pub item_class: ItemClass,
    pub payload_json: String,
    pub failure_detail: Option<String>,
    pub failure_class: Option<FailureClass>,
    pub created_at: Timestamp,
    pub state_changed_at: Timestamp,
}

/// Error returned by [`list_mutation_log`] and [`show_mutation_log`].
#[derive(Debug, Error)]
pub enum LogError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
    /// No `mutations` row matches the supplied sequence.
    #[error("mutation {0} not found")]
    MutationNotFound(i64),
    /// Persisted `failure_json` did not decode as a [`Failure`] record.
    #[error("malformed failure_json: {0}")]
    FailureJson(#[from] serde_json::Error),
}

/// Whether the Mutation Log holds no rows at all.
///
/// [`LogListFilter::Default`] omits `applied` Mutations, so an empty list from
/// it does not mean an empty log. `tk sync log` asks this to tell a store that
/// never recorded a Mutation from one whose Mutations have all applied.
pub fn mutation_log_is_empty(conn: &Connection) -> Result<bool, LogError> {
    let any: Option<i64> = conn
        .query_row("select 1 from mutations limit 1", [], |row| row.get(0))
        .optional()?;
    Ok(any.is_none())
}

/// Return Mutation Log rows matching `filter` in ascending sequence order.
pub fn list_mutation_log(
    conn: &Connection,
    filter: LogListFilter,
) -> Result<Vec<LogListRow>, LogError> {
    let where_clause = match filter {
        LogListFilter::Default => {
            "where m.state in ('pending', 'failed', 'applying', 'skipped', 'cancelled', 'abandoned')"
        }
        LogListFilter::Pending => "where m.state = 'pending'",
        LogListFilter::Failed => "where m.state = 'failed'",
        LogListFilter::Skipped => "where m.state = 'skipped'",
        LogListFilter::Cancelled => "where m.state = 'cancelled'",
        LogListFilter::Abandoned => "where m.state = 'abandoned'",
    };
    let sql = format!(
        "select m.sequence, m.state, m.mutation_type, i.display_value, \
                m.item_class, m.created_at, m.failure_json \
           from mutations m \
           join items i on i.id = m.item_id and i.item_class = m.item_class \
          {where_clause} \
          order by m.sequence asc"
    );

    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query([])?;

    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let raw_failure: Option<String> = row.get(6)?;
        let failure = raw_failure.map(|raw| decode_failure(&raw)).transpose()?;
        let (failure_detail, failure_class) = match failure {
            Some(f) => (Some(f.detail), Some(f.class)),
            None => (None, None),
        };
        out.push(LogListRow {
            sequence: row.get(0)?,
            state: row.get(1)?,
            mutation_type: row.get(2)?,
            target_display_id: row.get(3)?,
            item_class: row.get(4)?,
            created_at: read_timestamp(row, 5)?,
            failure_detail,
            failure_class,
        });
    }
    Ok(out)
}

/// Look up one Mutation Log entry by sequence and return its full detail.
pub fn show_mutation_log(conn: &Connection, sequence: i64) -> Result<LogDetailRow, LogError> {
    // Decoding happens after the query: a rusqlite row closure can only
    // surface `rusqlite::Error`, not `LogError`.
    let (mut detail, raw_failure) = conn
        .query_row(
            "select m.sequence, m.state, m.mutation_type, i.display_value, \
                    m.item_class, m.payload_json, m.failure_json, \
                    m.created_at, m.state_changed_at \
               from mutations m \
               join items i on i.id = m.item_id and i.item_class = m.item_class \
              where m.sequence = ?1",
            params![sequence],
            |r| {
                let raw_failure: Option<String> = r.get(6)?;
                Ok((
                    LogDetailRow {
                        sequence: r.get(0)?,
                        state: r.get(1)?,
                        mutation_type: r.get(2)?,
                        target_display_id: r.get(3)?,
                        item_class: r.get(4)?,
                        payload_json: r.get(5)?,
                        failure_detail: None,
                        failure_class: None,
                        created_at: read_timestamp(r, 7)?,
                        state_changed_at: read_timestamp(r, 8)?,
                    },
                    raw_failure,
                ))
            },
        )
        .optional()?
        .ok_or(LogError::MutationNotFound(sequence))?;

    if let Some(raw) = raw_failure {
        let failure = decode_failure(&raw)?;
        detail.failure_detail = Some(failure.detail);
        detail.failure_class = Some(failure.class);
    }
    Ok(detail)
}

/// Decode the `failure_json` text column into the typed [`Failure`] — the
/// inverse of the encoder in the outcome-persistence helpers. A legacy
/// `{"detail":"…"}` row decodes with class `unknown` and no retry hint.
fn decode_failure(raw: &str) -> Result<Failure, LogError> {
    Ok(serde_json::from_str(raw)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::backend_operation::BackendItemIdentity;
    use crate::domain::lifecycle::Lifecycle;
    use crate::domain::mutation_payload::ContentEdit;
    use crate::domain::ticket_kind::TicketKind;
    use crate::domain::work_state::WorkState;
    use crate::store::migrations;
    use crate::store::testing::{
        FixtureFormerIdentity, FixtureItem, FixtureMutation, FixtureRemote, insert_dependency,
        insert_fixture_former_identity, insert_fixture_item, insert_fixture_mutation,
        insert_fixture_remote, item_axes, item_count, state_of,
    };
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    const NOW: &str = "2026-08-09T00:00:00Z";
    /// Canonical GitHub key for issue 42.
    const URL_42: &str = "https://github.com/o/r/issues/42";

    fn open_seeded() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("pragma foreign_keys = on").unwrap();
        migrations::apply_all(&mut conn, "2026-05-09T00:00:00.000Z").unwrap();
        conn
    }

    fn merge_full_pull(
        conn: &mut Connection,
        kind: BackendKind,
        refreshes: &[(String, BackendItemRefresh)],
        now: &str,
    ) -> Result<SkippedRelationships, RefreshStoreError> {
        merge_backend_refreshes(conn, kind, refreshes, &[], now)
    }

    #[test]
    fn no_applicable_mutation_when_the_log_is_drained() {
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
        for (sequence, state) in [(1, MutationState::Applied), (2, MutationState::Skipped)] {
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence,
                    payload_json: r#"{"title":"T","body":""}"#,
                    state,
                    ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
                },
            )
            .unwrap();
        }

        assert_eq!(earliest_applicable_mutation(&conn).unwrap(), None);
    }

    #[test]
    fn the_earliest_applicable_mutation_may_predate_the_promotion_operation() {
        let conn = open_seeded();
        for (id, display, created_seq) in [("older", "tk-1", 1), ("t2", "tk-2", 2)] {
            insert_fixture_item(
                &conn,
                FixtureItem {
                    id,
                    display,
                    title: "Ticket",
                    created_seq,
                    ..FixtureItem::default()
                },
            )
            .unwrap();
        }
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"T","body":""}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"boom"}"#),
                ..FixtureMutation::new(MutationType::UpdateTicket, "older")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                payload_json: r#"{"title":"T","body":""}"#,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::UpdateTicket, "t2")
            },
        )
        .unwrap();

        assert_eq!(
            earliest_applicable_mutation(&conn).unwrap(),
            Some(MutationSummary {
                sequence: 1,
                state: MutationState::Failed,
                target_display_id: "tk-1".to_owned(),
                item_class: ItemClass::Ticket,
            })
        );
    }

    #[test]
    fn an_applying_mutation_is_the_earliest_applicable_blocker() {
        let conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "tk-1",
                title: "Current title",
                body: "Current body",
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 3,
                payload_json: r#"{"title":"Original title","body":"Original body","backend_kind":"github"}"#,
                state: MutationState::Applying,
                failure_json: Some(r#"{"detail":"prior"}"#),
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();

        assert_eq!(
            earliest_applicable_mutation(&conn).unwrap(),
            Some(MutationSummary {
                sequence: 3,
                state: MutationState::Applying,
                target_display_id: "tk-1".into(),
                item_class: ItemClass::Ticket,
            })
        );
    }

    #[test]
    fn an_applied_row_ahead_of_a_pending_one_is_not_the_blocker() {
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
        for (sequence, state) in [(1, MutationState::Applied), (2, MutationState::Pending)] {
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence,
                    payload_json: r#"{"title":"T","body":""}"#,
                    state,
                    promotion_operation_id: Some("op-1"),
                    ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
                },
            )
            .unwrap();
        }

        assert_eq!(
            earliest_applicable_mutation(&conn)
                .unwrap()
                .unwrap()
                .sequence,
            2
        );
    }

    fn adopted(backend_key: &str, display_id: &str, title: &str, status: Lifecycle) -> AdoptedItem {
        AdoptedItem {
            identity: crate::domain::backend_operation::BackendItemIdentity {
                backend_key: backend_key.into(),
                display_id: display_id.into(),
            },
            classification: BackendItemClassification::TicketKindOnly(TicketKind::Task),
            title: title.into(),
            body: "Body".into(),
            status,
        }
    }

    fn adopt_with_all_capabilities(
        conn: &mut Connection,
        backend_kind: BackendKind,
        rng: &mut dyn rand::Rng,
        item: &AdoptedItem,
        now: &str,
    ) -> Result<AdoptOutcome, AdoptStoreError> {
        adopt_backend_item(
            conn,
            backend_kind,
            rng,
            item,
            &PromotionCapabilities::all(),
            now,
        )
    }

    fn refresh(title: &str, status: Lifecycle) -> BackendItemRefresh {
        BackendItemRefresh {
            title: title.into(),
            status,
            ..BackendItemRefresh::for_test()
        }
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

    fn blocking_ids(conn: &Connection, blocked_id: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "select blocking_id from dependencies where blocked_id = ?1 order by blocking_id",
            )
            .unwrap();
        stmt.query_map([blocked_id], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn refresh_blocked_by(keys: &[&str]) -> BackendItemRefresh {
        BackendItemRefresh {
            blocked_by: keys.iter().map(|key| (*key).to_owned()).collect(),
            ..refresh("Backend title", Lifecycle::Open)
        }
    }

    #[test]
    fn pull_adds_and_removes_dependencies_between_bound_items() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "https://github.com/o/r/issues/1", 1);
        backend_ticket(&conn, "t2", "gh-2", "https://github.com/o/r/issues/2", 2);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t3",
                display: "gh-3",
                title: "Done blocker",
                status: "done",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/3"),
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&conn, "t2", "t1").unwrap();

        let skipped = merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[(
                "https://github.com/o/r/issues/1".into(),
                refresh_blocked_by(&[
                    "https://github.com/o/r/issues/3",
                    "https://github.com/o/r/issues/99",
                ]),
            )],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        assert_eq!(skipped, SkippedRelationships::default());
        assert_eq!(
            blocking_ids(&conn, "t1"),
            ["t3"],
            "the dropped edge to gh-2 goes; the done gh-3 comes in; unknown key 99 is ignored"
        );
    }

    #[test]
    fn pull_dependency_shield_covers_only_its_own_pair() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        for (id, display, key, seq) in [
            ("t1", "gh-1", "https://github.com/o/r/issues/1", 1),
            ("t2", "gh-2", "https://github.com/o/r/issues/2", 2),
            ("t3", "gh-3", "https://github.com/o/r/issues/3", 3),
            ("t4", "gh-4", "https://github.com/o/r/issues/4", 4),
        ] {
            backend_ticket(&conn, id, display, key, seq);
        }
        insert_dependency(&conn, "t2", "t1").unwrap();
        insert_dependency(&conn, "t3", "t1").unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"blocking_id":"t2"}"#,
                ..FixtureMutation::new(MutationType::AddDependency, "t1")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                payload_json: r#"{"blocking_id":"t4"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"prior"}"#),
                ..FixtureMutation::new(MutationType::RemoveDependency, "t1")
            },
        )
        .unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[(
                "https://github.com/o/r/issues/1".into(),
                refresh_blocked_by(&["https://github.com/o/r/issues/4"]),
            )],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        assert_eq!(
            blocking_ids(&conn, "t1"),
            ["t2"],
            "a pending add keeps gh-2 and a failed remove keeps gh-4 out, \
             while the unshielded gh-3 still goes"
        );
    }

    #[test]
    fn pull_skips_a_dependency_that_closes_a_cycle_and_commits_the_rest() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "https://github.com/o/r/issues/1", 1);
        backend_ticket(&conn, "t2", "gh-2", "https://github.com/o/r/issues/2", 2);
        // gh-1 holds the Local tk-3, which waits on gh-2, so gh-1 already
        // waits on gh-2 through tk-3. Only Containment closes this cycle: if
        // the edge comes in, the walk stopped counting held Tickets.
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "l3",
                display: "tk-3",
                title: "Held",
                container_id: Some("t1"),
                container_class: "ticket",
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&conn, "t2", "l3").unwrap();

        let skipped = merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[(
                "https://github.com/o/r/issues/2".into(),
                refresh_blocked_by(&["https://github.com/o/r/issues/1"]),
            )],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        assert_eq!(
            skipped.dependencies,
            [SkippedDependency {
                blocked_display_id: "gh-2".into(),
                blocking_display_id: "gh-1".into(),
                through_display_ids: vec!["tk-3".into()],
            }]
        );
        assert_eq!(blocking_ids(&conn, "t2"), [] as [std::string::String; 0]);
        let title: String = conn
            .query_row("select title from items where id = 't2'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(title, "Backend title", "the rest of the Pull commits");
    }

    fn container_id(conn: &Connection, id: &str) -> Option<String> {
        conn.query_row(
            "select container_id from items where id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn refresh_container(key: Option<&str>) -> BackendItemRefresh {
        BackendItemRefresh {
            container: key.map(str::to_owned),
            ..BackendItemRefresh::for_test()
        }
    }

    /// GitHub cannot hold a Local Container, so a Pull that lists no parent
    /// must keep it. If this fails, every sync drops the Local Container of
    /// a Backend Ticket (ADR-0056).
    #[test]
    fn pull_keeps_a_local_container_when_the_backend_lists_no_parent() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "https://github.com/o/r/issues/1", 1);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "l2",
                display: "tk-2",
                title: "Local grouping",
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        containment::set(&conn, "t1", "l2").unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[(
                "https://github.com/o/r/issues/1".into(),
                refresh_container(None),
            )],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        assert_eq!(container_id(&conn, "t1").as_deref(), Some("l2"));
    }

    /// An unresolved Containment Mutation shields the Ticket's whole
    /// Containment. If this fails, Pull moves the Ticket while its own move
    /// waits to apply, and the next Apply moves it back (ADR-0056).
    #[test]
    fn pull_containment_shield_covers_the_whole_ticket() {
        for mutation_type in [
            MutationType::SetTicketContainer,
            MutationType::ClearTicketContainer,
        ] {
            let mut conn = open_seeded();
            seed_remote(&conn);
            backend_ticket(&conn, "t1", "gh-1", "https://github.com/o/r/issues/1", 1);
            backend_ticket(&conn, "t2", "gh-2", "https://github.com/o/r/issues/2", 2);
            backend_ticket(&conn, "t3", "gh-3", "https://github.com/o/r/issues/3", 3);
            containment::set(&conn, "t1", "t2").unwrap();
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence: 1,
                    payload_json: r#"{"container_id":"t2"}"#,
                    ..FixtureMutation::new(mutation_type, "t1")
                },
            )
            .unwrap();

            for listed in [Some("https://github.com/o/r/issues/3"), None] {
                merge_full_pull(
                    &mut conn,
                    BackendKind::Github,
                    &[(
                        "https://github.com/o/r/issues/1".into(),
                        refresh_container(listed),
                    )],
                    "2026-05-20T00:00:00Z",
                )
                .unwrap();

                assert_eq!(
                    container_id(&conn, "t1").as_deref(),
                    Some("t2"),
                    "{mutation_type:?} shields gh-1 from a listed {listed:?}"
                );
            }
        }
    }

    /// Seed one Mutation per `(sequence, state)`.
    ///
    /// The `mutations` CHECK pairs `applying` and `abandoned` with
    /// `promote_ticket` / `promote_epic` and a matching `item_class`, so those
    /// rows are seeded as Promotions; they target a Local Ticket awaiting
    /// Promotion because that is what a Promotion addresses, not because the
    /// CHECK inspects Origin. The rest are edits to a backend-bound Ticket.
    fn seed_states(conn: &Connection, states: &[(i64, MutationState)]) {
        backend_ticket(conn, "t1", "gh-1", "1", 1);
        insert_fixture_item(
            conn,
            FixtureItem {
                id: "t2",
                display: "tk-2",
                title: "Local work",
                origin: "local",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();

        for (sequence, state) in states {
            // Exhaustive so a state added later has to say which shape holds
            // it, rather than defaulting into the edit branch.
            let (mutation_type, item_id, payload_json) = match state {
                MutationState::Applying | MutationState::Abandoned => (
                    MutationType::PromoteTicket,
                    "t2",
                    r#"{"title":"Local work","body":"","backend_kind":"github"}"#,
                ),
                MutationState::Pending
                | MutationState::Failed
                | MutationState::Skipped
                | MutationState::Cancelled
                | MutationState::Applied => (
                    MutationType::UpdateTicket,
                    "t1",
                    r#"{"title":"X","body":""}"#,
                ),
            };
            insert_fixture_mutation(
                conn,
                FixtureMutation {
                    sequence: *sequence,
                    payload_json,
                    state: *state,
                    failure_json: if *state == MutationState::Failed {
                        Some(r#"{"detail":"x"}"#)
                    } else {
                        None
                    },
                    ..FixtureMutation::new(mutation_type, item_id)
                },
            )
            .unwrap();
        }
    }

    // ---- merge ----------------------------------------------------------

    #[test]
    fn canonical_adopt_inserts_new_backend_ticket() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        let mut rng = StdRng::seed_from_u64(0);
        let outcome = adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Github,
            &mut rng,
            &adopted("1", "gh-1", "First", Lifecycle::Open),
            "2026-05-19T00:00:00Z",
        )
        .unwrap();
        assert!(matches!(outcome, AdoptOutcome::Inserted(_)));

        let (title, origin, kind, source, selection, priority): (
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "select i.title, i.origin, i.backend_kind, \
                        (select source from item_ids where value = i.display_value), \
                        i.selection_state, i.priority \
                   from items i where i.display_value = 'gh-1'",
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
        assert_eq!(title, "First");
        assert_eq!(origin, "backend");
        assert_eq!(kind, "github");
        assert_eq!(source, "display");
        assert_eq!(selection.as_deref(), Some("accepted"));
        assert_eq!(priority, None);
    }

    #[test]
    fn refresh_preserves_content_for_pending_and_failed_content_mutations() {
        for state in [MutationState::Pending, MutationState::Failed] {
            let mut conn = open_seeded();
            seed_remote(&conn);
            backend_ticket(&conn, "t1", "gh-1", "1", 1);
            conn.execute(
                "update items set ticket_kind = 'bug', status = 'open', work_state = 'active' \
                 where id = 't1'",
                [],
            )
            .unwrap();
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence: 1,
                    payload_json: r#"{"title":"Local title","body":"Local body"}"#,
                    state,
                    failure_json: (state == MutationState::Failed)
                        .then_some(r#"{"detail":"prior"}"#),
                    ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
                },
            )
            .unwrap();
            conn.execute(
                "update items set title = 'Local title', body = 'Local body' where id = 't1'",
                [],
            )
            .unwrap();

            merge_full_pull(
                &mut conn,
                BackendKind::Github,
                &[(
                    "1".into(),
                    BackendItemRefresh {
                        title: "Stale Backend title".into(),
                        body: "Stale Backend body".into(),
                        status: Lifecycle::Done,
                        ..BackendItemRefresh::for_test()
                    },
                )],
                "2026-05-20T00:00:00Z",
            )
            .unwrap();

            let (title, body, kind, updated): (String, String, Option<String>, String) = conn
                .query_row(
                    "select title, body, ticket_kind, updated_at from items where id = 't1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!((title, body), ("Local title".into(), "Local body".into()));
            assert_eq!(kind.as_deref(), Some("task"));
            assert_eq!(updated, "2026-05-20T00:00:00Z");
            assert_eq!(
                item_axes(&conn, "t1").unwrap(),
                (Lifecycle::Done, WorkState::Idle)
            );
        }
    }

    #[test]
    fn content_refresh_after_skip_preserves_a_later_pending_body_edit() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        conn.execute(
            "update items set title = 'Draft', status = 'done' where id = 't1'",
            [],
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                payload_json: r#"{"title":"Draft"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"rejected"}"#),
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();
        mark_mutation_skipped(&mut conn, &RemoteWorkflowGuard::for_test(), 1, NOW).unwrap();
        conn.execute(
            "update items set body = 'Later body edit' where id = 't1'",
            [],
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                payload_json: r#"{"body":"Later body edit"}"#,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();

        merge_backend_refreshes(
            &mut conn,
            BackendKind::Github,
            &[],
            &[(
                "1".into(),
                BoundItemContent {
                    title: "Backend title".into(),
                    body: "Backend body".into(),
                    item_class: None,
                },
            )],
            NOW,
        )
        .unwrap();

        let (title, body): (String, String) = conn
            .query_row("select title, body from items where id = 't1'", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(title, "Backend title", "Pull can replace the skipped title");
        assert_eq!(
            body, "Later body edit",
            "the pending body edit still shields the body"
        );
        assert_eq!(state_of(&conn, 2).unwrap(), MutationState::Pending);
    }

    #[test]
    fn refresh_priority_shield_follows_unresolved_set_ticket_priority_only() {
        // A pending or failed `set_ticket_priority` keeps the local Priority
        // against a Backend value (ADR-0054, ADR-0058). Once it is applied or
        // skipped the Backend value lands. Moving the type out of the shield
        // in `local_shields` compiles and breaks the first two rows.
        for (state, failure, imported) in [
            (MutationState::Pending, None, false),
            (
                MutationState::Failed,
                Some(r#"{"detail":"rejected"}"#),
                false,
            ),
            (MutationState::Applied, None, true),
            (MutationState::Skipped, None, true),
        ] {
            let mut conn = open_seeded();
            seed_remote(&conn);
            backend_ticket(&conn, "t1", "gh-1", "1", 1);
            backend_ticket(&conn, "t2", "gh-2", "2", 2);
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence: 1,
                    payload_json: r#"{"priority":"P3"}"#,
                    state,
                    failure_json: failure,
                    ..FixtureMutation::new(MutationType::SetTicketPriority, "t1")
                },
            )
            .unwrap();
            let backend = BackendItemRefresh {
                ticket_fields: Some(BackendTicketFields {
                    priority: Some(Priority::P0),
                    effort: BackendEffort::Supported(None),
                }),
                ..refresh("Backend title", Lifecycle::Open)
            };

            merge_full_pull(
                &mut conn,
                BackendKind::Github,
                &[("1".into(), backend.clone()), ("2".into(), backend)],
                "2026-05-20T00:00:00Z",
            )
            .unwrap();

            let read = |id: &str| -> (String, String) {
                conn.query_row(
                    "select priority, title from items where id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
            };
            // The seeded Priority is P2: the shield keeps it, import writes P0.
            let expected = if imported { "P0" } else { "P2" };
            assert_eq!(
                read("t1"),
                (expected.into(), "Backend title".into()),
                "{state:?}"
            );
            // The shield is per Ticket and per field: t2 imports, and t1's
            // title imports even while its Priority is held.
            assert_eq!(
                read("t2"),
                ("P0".into(), "Backend title".into()),
                "{state:?}"
            );
        }
    }

    #[test]
    fn refresh_effort_shield_follows_unresolved_set_ticket_effort_only() {
        // If a pending or failed edit loses its value, restore its Pull shield.
        // If an unshielded value survives, make the merge treat Backend absence
        // as a clear (ADR-0054).
        for (state, failure, imported) in [
            (MutationState::Pending, None, false),
            (
                MutationState::Failed,
                Some(r#"{"detail":"rejected"}"#),
                false,
            ),
            (MutationState::Applied, None, true),
            (MutationState::Skipped, None, true),
        ] {
            let mut conn = open_seeded();
            seed_remote(&conn);
            backend_ticket(&conn, "t1", "gh-1", "1", 1);
            backend_ticket(&conn, "t2", "gh-2", "2", 2);
            conn.execute("update items set effort = 'low'", []).unwrap();
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence: 1,
                    payload_json: r#"{"effort":"low"}"#,
                    state,
                    failure_json: failure,
                    ..FixtureMutation::new(MutationType::SetTicketEffort, "t1")
                },
            )
            .unwrap();
            let backend = BackendItemRefresh {
                ticket_fields: Some(BackendTicketFields {
                    priority: Some(Priority::P0),
                    effort: BackendEffort::Supported(None),
                }),
                ..refresh("Backend title", Lifecycle::Open)
            };

            merge_full_pull(
                &mut conn,
                BackendKind::Github,
                &[("1".into(), backend.clone()), ("2".into(), backend)],
                "2026-05-20T00:00:00Z",
            )
            .unwrap();

            let read = |id: &str| -> (Option<String>, String) {
                conn.query_row(
                    "select effort, priority from items where id = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap()
            };
            let expected = if imported { None } else { Some("low".into()) };
            // The Effort shield leaves t1's Priority free to import.
            assert_eq!(read("t1"), (expected, "P0".into()), "{state:?}");
            assert_eq!(read("t2"), (None, "P0".into()), "{state:?}");
        }
    }

    #[test]
    fn refresh_content_shield_is_monotone_across_all_unresolved_mutations() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"blocking_id":"other"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::AddDependency, "t1")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                payload_json: r#"{"title":"Local title","body":"Local body"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 3,
                payload_json: r#"{"blocking_id":"later"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::AddDependency, "t1")
            },
        )
        .unwrap();
        conn.execute(
            "update items set title = 'Local title', body = 'Local body' where id = 't1'",
            [],
        )
        .unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[("1".into(), refresh("Backend title", Lifecycle::Done))],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let (title, body): (String, String) = conn
            .query_row("select title, body from items where id = 't1'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((title, body), ("Local title".into(), "Local body".into()));
        assert_eq!(
            item_axes(&conn, "t1").unwrap(),
            (Lifecycle::Done, WorkState::Idle)
        );
    }

    #[test]
    fn refresh_keeps_newer_timestamp_from_concurrent_content_edit() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        assert_eq!(
            working_set(&conn, BackendKind::Github)
                .unwrap()
                .full_targets
                .into_iter()
                .map(|item| item.backend_key)
                .collect::<Vec<_>>(),
            vec!["1".to_owned()]
        );

        // A local edit can commit while sync waits for the Backend. Pull must
        // preserve both its content and its newer Repository Store timestamp.
        conn.execute(
            "update items set title = 'Local title', body = 'Local body', \
             updated_at = '2026-05-21T00:00:00.000Z' where id = 't1'",
            [],
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"Local title","body":"Local body"}"#,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[("1".into(), refresh("Stale title", Lifecycle::Done))],
            "2026-05-20T00:00:00.000Z",
        )
        .unwrap();

        let (title, body, updated): (String, String, String) = conn
            .query_row(
                "select title, body, updated_at from items where id = 't1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!((title, body), ("Local title".into(), "Local body".into()));
        assert_eq!(updated, "2026-05-21T00:00:00.000Z");
        assert_eq!(
            item_axes(&conn, "t1").unwrap(),
            (Lifecycle::Done, WorkState::Idle)
        );
    }

    #[test]
    fn refresh_content_shield_is_scoped_to_its_exact_item() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        backend_ticket(&conn, "t2", "gh-2", "2", 2);
        conn.execute(
            "update items set title = 'Local title', body = 'Local body', ticket_kind = 'bug' \
             where id = 't1'",
            [],
        )
        .unwrap();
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

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[
                (
                    "1".into(),
                    BackendItemRefresh {
                        title: "Stale title".into(),
                        body: "Stale body".into(),
                        status: Lifecycle::Done,
                        ..BackendItemRefresh::for_test()
                    },
                ),
                (
                    "2".into(),
                    BackendItemRefresh {
                        title: "Backend title".into(),
                        body: "Backend body".into(),
                        status: Lifecycle::Done,
                        ticket_kind: Some(TicketKind::Bug),
                        ..BackendItemRefresh::for_test()
                    },
                ),
            ],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let rows = conn
            .prepare("select title, body, ticket_kind, status from items order by created_seq")
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "Local title".into(),
                    "Local body".into(),
                    "task".into(),
                    "done".into()
                ),
                (
                    "Backend title".into(),
                    "Backend body".into(),
                    "bug".into(),
                    "done".into()
                )
            ]
        );
    }

    #[test]
    fn refresh_admits_content_for_non_content_mutations_only() {
        for (mutation_type, item_class, payload_json) in [
            (
                MutationType::SetItemStatus,
                ItemClass::Ticket,
                r#"{"status":"done"}"#,
            ),
            (
                MutationType::SetTicketContainer,
                ItemClass::Ticket,
                r#"{"container_id":"other"}"#,
            ),
            (
                MutationType::ClearTicketContainer,
                ItemClass::Ticket,
                r#"{"container_id":"other"}"#,
            ),
            (
                MutationType::AddDependency,
                ItemClass::Ticket,
                r#"{"blocking_id":"other"}"#,
            ),
            (
                MutationType::RemoveDependency,
                ItemClass::Ticket,
                r#"{"blocking_id":"other"}"#,
            ),
            (MutationType::AddExternalBlocker, ItemClass::Ticket, "{}"),
            (
                MutationType::ResolveExternalBlocker,
                ItemClass::Ticket,
                "{}",
            ),
            (
                MutationType::PromoteTicket,
                ItemClass::Ticket,
                r#"{"title":"Old","body":"Old body","backend_kind":"github"}"#,
            ),
            (
                MutationType::PromoteEpic,
                ItemClass::Epic,
                r#"{"title":"Old","body":"Old body","backend_kind":"github"}"#,
            ),
        ] {
            let mut conn = open_seeded();
            seed_remote(&conn);
            insert_fixture_item(
                &conn,
                FixtureItem {
                    id: "t1",
                    display: "gh-1",
                    item_class: item_class.text(),
                    ticket_kind: (item_class == ItemClass::Ticket).then_some("task"),
                    priority: (item_class == ItemClass::Ticket).then_some("P2"),
                    title: "Old",
                    body: "Old body",
                    origin: "backend",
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
                    item_class,
                    payload_json,
                    state: MutationState::Failed,
                    failure_json: Some(r#"{"detail":"prior"}"#),
                    ..FixtureMutation::new(mutation_type, "t1")
                },
            )
            .unwrap();

            merge_full_pull(
                &mut conn,
                BackendKind::Github,
                &[("1".into(), refresh("Backend title", Lifecycle::Open))],
                "2026-05-20T00:00:00Z",
            )
            .unwrap();

            let (title, body): (String, String) = conn
                .query_row("select title, body from items where id = 't1'", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .unwrap();
            assert_eq!(title, "Backend title", "{mutation_type}");
            assert_eq!(body, "Body", "{mutation_type}");
        }
    }

    #[test]
    fn refresh_admits_content_after_content_mutation_is_terminal() {
        for state in [MutationState::Applied, MutationState::Skipped] {
            let mut conn = open_seeded();
            seed_remote(&conn);
            backend_ticket(&conn, "t1", "gh-1", "1", 1);
            conn.execute(
                "update items set title = 'Local title', body = 'Local body' where id = 't1'",
                [],
            )
            .unwrap();
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence: 1,
                    payload_json: r#"{"title":"Local title","body":"Local body"}"#,
                    state,
                    ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
                },
            )
            .unwrap();

            merge_full_pull(
                &mut conn,
                BackendKind::Github,
                &[("1".into(), refresh("Backend title", Lifecycle::Open))],
                "2026-05-20T00:00:00Z",
            )
            .unwrap();

            let (title, body): (String, String) = conn
                .query_row("select title, body from items where id = 't1'", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!((title, body), ("Backend title".into(), "Body".into()));
        }
    }

    #[test]
    fn refresh_preserves_ticket_kind_when_backend_omits_it() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        conn.execute(
            "update items set ticket_kind = 'bug', title = 'Local title' where id = 't1'",
            [],
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"Local title","body":""}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[(
                "1".into(),
                BackendItemRefresh {
                    title: "Backend title".into(),
                    status: Lifecycle::Done,
                    ticket_kind: None,
                    ..BackendItemRefresh::for_test()
                },
            )],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let (title, kind, updated): (String, String, String) = conn
            .query_row(
                "select title, ticket_kind, updated_at from items where id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title, "Local title");
        assert_eq!(kind, "bug");
        assert_eq!(updated, "2026-05-20T00:00:00Z");
        assert_eq!(
            item_axes(&conn, "t1").unwrap(),
            (Lifecycle::Done, WorkState::Idle)
        );
    }

    #[test]
    fn refresh_preserves_epic_content_and_ticket_kind_null_with_content_mutation() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "e1",
                display: "gh-9",
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                title: "Local epic title",
                body: "Local epic body",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("9"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                item_class: ItemClass::Epic,
                payload_json: r#"{"title":"Local epic title","body":"Local epic body"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateEpic, "e1")
            },
        )
        .unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[(
                "9".into(),
                BackendItemRefresh {
                    title: "Backend epic title".into(),
                    body: "Backend epic body".into(),
                    status: Lifecycle::Done,
                    ..BackendItemRefresh::for_test()
                },
            )],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let (title, body, kind, updated): (String, String, Option<String>, String) = conn
            .query_row(
                "select title, body, ticket_kind, updated_at from items where id = 'e1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(
            (title, body),
            ("Local epic title".into(), "Local epic body".into())
        );
        assert_eq!(kind, None);
        assert_eq!(updated, "2026-05-20T00:00:00Z");
        assert_eq!(
            item_axes(&conn, "e1").unwrap(),
            (Lifecycle::Done, WorkState::Idle)
        );
    }

    #[test]
    fn refresh_after_a_local_close_merges_only_content_awaiting_refresh() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        backend_ticket(&conn, "t2", "gh-2", "2", 2);
        backend_ticket(&conn, "t3", "gh-3", "3", 3);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                payload_json: r#"{"title":"Old"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"rejected"}"#),
                ..FixtureMutation::new(MutationType::UpdateTicket, "t3")
            },
        )
        .unwrap();
        mark_mutation_skipped(&mut conn, &RemoteWorkflowGuard::for_test(), 1, NOW).unwrap();
        assert_eq!(
            working_set(&conn, BackendKind::Github)
                .unwrap()
                .full_targets
                .into_iter()
                .map(|item| item.backend_key)
                .collect::<Vec<_>>(),
            vec!["1".to_owned(), "2".to_owned(), "3".to_owned()]
        );

        // Close both Items after Pull selects them. Only t3 awaits a content refresh.
        conn.execute(
            "update items set status = 'done', work_state = 'idle' where id in ('t1', 't3')",
            [],
        )
        .unwrap();
        for (sequence, id) in [(2, "t1"), (3, "t3")] {
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence,
                    payload_json: r#"{"status":"done"}"#,
                    ..FixtureMutation::new(MutationType::SetItemStatus, id)
                },
            )
            .unwrap();
        }

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[
                ("1".into(), refresh("Stale open", Lifecycle::Open)),
                ("2".into(), refresh("Closed upstream", Lifecycle::Done)),
                (
                    "3".into(),
                    refresh("Backend title after Skip", Lifecycle::Open),
                ),
            ],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let rows = conn
            .prepare("select title, status from items order by created_seq")
            .unwrap()
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("Old".into(), "done".into()),
                ("Closed upstream".into(), "done".into()),
                ("Backend title after Skip".into(), "done".into()),
            ]
        );
    }

    #[test]
    fn refresh_updates_item_without_in_flight_mutation() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[("1".into(), refresh("Backend Wins", Lifecycle::Done))],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let (title, updated): (String, String) = conn
            .query_row(
                "select title, updated_at from items where id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(title, "Backend Wins");
        assert_eq!(
            item_axes(&conn, "t1").unwrap(),
            (Lifecycle::Done, WorkState::Idle)
        );
        assert_eq!(updated, "2026-05-20T00:00:00Z");
    }

    #[test]
    fn refresh_merge_refuses_when_the_remote_was_cleared_after_pull() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        backend_ticket(&conn, "t2", "gh-2", "2", 2);
        clear_remote(&mut conn).unwrap();

        let error = merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[
                ("1".into(), refresh("New one", Lifecycle::Done)),
                ("2".into(), refresh("New two", Lifecycle::Open)),
            ],
            "2026-05-20T00:00:00Z",
        )
        .unwrap_err();

        assert!(matches!(
            error,
            RefreshStoreError::RemoteChanged {
                expected: BackendKind::Github,
                actual: None,
            }
        ));
        let rows = conn
            .prepare("select title, status, updated_at from items order by created_seq")
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (
                    "Old".into(),
                    "open".into(),
                    "2026-05-09T00:00:00.000Z".into()
                ),
                (
                    "Old".into(),
                    "open".into(),
                    "2026-05-09T00:00:00.000Z".into()
                ),
            ]
        );
    }

    #[test]
    fn refresh_merge_refuses_when_the_remote_kind_changed_after_pull() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        backend_ticket(&conn, "t2", "gh-2", "2", 2);
        conn.execute(
            "update remotes set backend_kind = 'jira' where name = 'primary'",
            [],
        )
        .unwrap();

        let error = merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[
                ("1".into(), refresh("New one", Lifecycle::Done)),
                ("2".into(), refresh("New two", Lifecycle::Open)),
            ],
            "2026-05-20T00:00:00Z",
        )
        .unwrap_err();

        assert!(matches!(
            error,
            RefreshStoreError::RemoteChanged {
                expected: BackendKind::Github,
                actual: Some(BackendKind::Jira),
            }
        ));
        let changed: i64 = conn
            .query_row(
                "select count(*) from items where title <> 'Old' or status <> 'open' \
                 or updated_at <> '2026-05-09T00:00:00.000Z'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(changed, 0);
    }

    #[test]
    fn refresh_missing_identity_does_not_insert_an_item() {
        let mut conn = open_seeded();
        seed_remote(&conn);

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[("404".into(), refresh("Unknown", Lifecycle::Open))],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let count: i64 = conn
            .query_row("select count(*) from items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn refresh_preserves_a_locally_authoritative_epic_class() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "e1",
                display: "gh-9",
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                title: "Epic",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("9"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[("9".into(), refresh("Fresh Epic", Lifecycle::Open))],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let (class, ticket_kind, title): (String, Option<String>, String) = conn
            .query_row(
                "select item_class, ticket_kind, title from items where id = 'e1'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(class, "epic");
        assert_eq!(ticket_kind, None);
        assert_eq!(title, "Fresh Epic");
    }

    #[test]
    fn canonical_adopt_display_id_collision_is_surfaced_and_rolls_back() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        // A local item already owns Display ID "gh-1".
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "local1",
                display: "gh-1",
                title: "Local",
                ..FixtureItem::default()
            },
        )
        .unwrap();

        let mut rng = StdRng::seed_from_u64(0);
        // A *different* backend item claims the same Display ID.
        let err = adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Github,
            &mut rng,
            &adopted("99", "gh-1", "Backend", Lifecycle::Open),
            "2026-05-19T00:00:00Z",
        )
        .unwrap_err();
        match err {
            AdoptStoreError::DisplayIdCollision(id) => assert_eq!(id, "gh-1"),
            other => panic!("expected DisplayIdCollision, got {other:?}"),
        }
        // Rollback: no orphaned backend item landed.
        let count: i64 = conn
            .query_row(
                "select count(*) from items where backend_key = '99'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn refresh_preserves_local_selection_state_and_priority() {
        // Selection State is a Local Field (ADR-0027); Backend Pull never reads
        // it back, so a Pull merging title/status must leave a local `parked`
        // state untouched. Priority is Shared (ADR-0054) but a refresh without
        // one, as an Epic issue gives, must not clear it. Regression lock
        // against a future edit adding Selection State to the refresh write.
        // Its sibling below draws the other side of the same boundary: Work
        // State is equally local, and Pull writes it only as the consequence
        // of a Lifecycle transition Pull is authoritative for (ADR-0043).
        let mut conn = open_seeded();
        seed_remote(&conn);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "gh-1",
                title: "Old",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("1"),
                selection_state: Some("parked"),
                priority: Some("P0"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[("1".into(), refresh("Backend Title", Lifecycle::Open))],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let (title, selection, priority): (String, String, String) = conn
            .query_row(
                "select title, selection_state, priority from items where id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title, "Backend Title", "synced field still merges");
        assert_eq!(selection, "parked", "local Selection State preserved");
        assert_eq!(priority, "P0", "local Priority preserved");
    }

    #[test]
    fn refresh_clears_work_state_on_close() {
        // The one Work State write Backend Pull is allowed (ADR-0043): not an
        // imported value — the Adapter reads no in-progress state — but the
        // local consequence of landing a closed Lifecycle, since a closed issue
        // means the work is over. `tk done` clears it the same way. Without
        // this the merge would leave a `(done, active)` row, which nothing else
        // in the store can produce.
        let mut conn = open_seeded();
        seed_remote(&conn);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "gh-1",
                title: "Old",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("1"),
                status: "active",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[("1".into(), refresh("Closed Upstream", Lifecycle::Done))],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        assert_eq!(
            item_axes(&conn, "t1").unwrap(),
            (Lifecycle::Done, WorkState::Idle)
        );
    }

    #[test]
    fn refresh_keeps_active_when_the_backend_reports_open() {
        // Work State is a Local Field Backend Pull never reads (ADR-0043), so
        // an imported OPEN must not reset a start. A failure here loses
        // `tk start` on a Backend Ticket at the next sync (tk-108). The test
        // pins the merge rather than a whole sync because in the field the
        // reset lands on the *second* one: the first skips this item while its
        // own status Mutation is still queued.
        let mut conn = open_seeded();
        seed_remote(&conn);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "gh-1",
                title: "Old",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("1"),
                status: "active",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();

        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[("1".into(), refresh("Backend Title", Lifecycle::Open))],
            "2026-05-20T00:00:00Z",
        )
        .unwrap();

        let title: String = conn
            .query_row("select title from items where id = 't1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(title, "Backend Title", "non-status fields still merge");
        assert_eq!(
            item_axes(&conn, "t1").unwrap(),
            (Lifecycle::Open, WorkState::Active),
            "an incoming open must not stop the work"
        );
    }

    // ---- load_applicable_mutations --------------------------------------

    #[test]
    fn load_applicable_returns_pending_and_failed_in_sequence_order() {
        let conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        for (seq, state) in [
            (3, MutationState::Pending),
            (1, MutationState::Failed),
            (2, MutationState::Applied),
            (4, MutationState::Skipped),
        ] {
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence: seq,
                    payload_json: r#"{"title":"X","body":""}"#,
                    state,
                    failure_json: if state == MutationState::Failed {
                        Some(r#"{"detail":"prior"}"#)
                    } else {
                        None
                    },
                    ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
                },
            )
            .unwrap();
        }

        let views = load_applicable_mutations(&conn).unwrap();
        let seqs: Vec<i64> = views.iter().map(|v| v.sequence).collect();
        assert_eq!(seqs, vec![1, 3], "only pending+failed, sequence order");
    }

    // ---- resolve_backend_operation --------------------------------------

    #[test]
    fn resolve_operation_binds_the_target_items_backend_identity() {
        let conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"status":"done"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();

        let rows = load_applicable_mutations(&conn).unwrap();
        assert_eq!(rows.len(), 1);
        let resolved = resolve_backend_operation(&conn, rows.into_iter().next().unwrap()).unwrap();
        assert_eq!(resolved.sequence, 1);
        let BackendOperation::Edit(edit) = resolved.operation else {
            panic!("ordinary Mutation must resolve as an edit")
        };
        let BackendEdit::SetItemStatus {
            item,
            class,
            change,
        } = edit
        else {
            panic!("expected status edit")
        };
        assert_eq!(item.backend_key, "1");
        assert_eq!(class, ItemClass::Ticket);
        assert_eq!(change.status, Lifecycle::Done);
    }

    #[test]
    fn resolve_operation_turns_a_pending_promotion_into_a_backend_creation() {
        // A Promotion Mutation targets a Local Item (ADR-0036), so there is no
        // backend identity to bind until its own receipt lands.
        let conn = open_seeded();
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
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"T","body":"B","backend_kind":"github"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();

        let rows = load_applicable_mutations(&conn).unwrap();
        let resolved = resolve_backend_operation(&conn, rows.into_iter().next().unwrap()).unwrap();
        assert_eq!(resolved.sequence, 1);
        let BackendOperation::Create(create) = resolved.operation else {
            panic!("Promotion must resolve as creation")
        };
        let BackendCreate::Ticket {
            snapshot,
            ticket_kind,
            fields,
        } = create
        else {
            panic!("expected Ticket creation")
        };
        assert_eq!(snapshot.title, "T");
        assert_eq!(ticket_kind, TicketKind::Task);
        assert_eq!(fields.priority, Some(Priority::P2));
    }

    #[test]
    fn resolve_operation_reads_the_current_bug_kind_for_creation() {
        let conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "tk-1",
                title: "Local",
                ticket_kind: Some("bug"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"T","body":"B","backend_kind":"github"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();

        let row = load_applicable_mutations(&conn).unwrap().remove(0);
        let BackendOperation::Create(BackendCreate::Ticket { ticket_kind, .. }) =
            resolve_backend_operation(&conn, row).unwrap().operation
        else {
            panic!("Promotion must resolve as Ticket creation")
        };
        assert_eq!(ticket_kind, TicketKind::Bug);
    }

    #[test]
    fn resolve_dependency_addresses_both_backend_items() {
        // A dependency Mutation's payload stores the Blocking Item's internal
        // id; delivery needs both backend keys.
        let conn = open_seeded();
        backend_ticket(&conn, "blocked", "gh-5", "5", 1);
        backend_ticket(&conn, "blocking", "gh-9", "9", 2);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"blocking_id":"blocking"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::AddDependency, "blocked")
            },
        )
        .unwrap();

        let rows = load_applicable_mutations(&conn).unwrap();
        let resolved = resolve_backend_operation(&conn, rows.into_iter().next().unwrap()).unwrap();
        let BackendOperation::Edit(edit) = resolved.operation else {
            panic!("Dependency must resolve as an edit")
        };
        let BackendEdit::AddDependency {
            blocked, blocking, ..
        } = edit
        else {
            panic!("expected dependency edit")
        };
        assert_eq!(blocked.backend_key, "5", "blocked item");
        assert_eq!(blocking.backend_key, "9", "blocking item");
    }

    #[test]
    fn resolve_operation_resolves_containment_identities() {
        let conn = open_seeded();
        backend_ticket(&conn, "ticket", "gh-5", "5", 1);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "epic",
                display: "gh-9",
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                title: "Epic",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("9"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"container_id":"epic"}"#,
                ..FixtureMutation::new(MutationType::SetTicketContainer, "ticket")
            },
        )
        .unwrap();

        let rows = load_applicable_mutations(&conn).unwrap();
        let BackendOperation::Edit(BackendEdit::SetTicketContainer {
            ticket, container, ..
        }) = resolve_backend_operation(&conn, rows.into_iter().next().unwrap())
            .unwrap()
            .operation
        else {
            panic!("expected Containment set")
        };
        assert_eq!(ticket.backend_key, "5");
        assert_eq!(container.backend_key, "9");
    }

    /// A clear empties a 0..1 slot, so it must stay deliverable even when the
    /// Container it left has no Backend identity to address — the case a
    /// Promotion that has not yet received its receipt would otherwise stop.
    #[test]
    fn resolve_operation_clears_containment_without_addressing_the_container() {
        let conn = open_seeded();
        backend_ticket(&conn, "ticket", "gh-5", "5", 1);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "epic",
                display: "tk-9",
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                title: "Epic",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"container_id":"epic"}"#,
                ..FixtureMutation::new(MutationType::ClearTicketContainer, "ticket")
            },
        )
        .unwrap();

        let rows = load_applicable_mutations(&conn).unwrap();
        let BackendOperation::Edit(BackendEdit::ClearTicketContainer { ticket }) =
            resolve_backend_operation(&conn, rows.into_iter().next().unwrap())
                .unwrap()
                .operation
        else {
            panic!("expected Containment clear")
        };
        assert_eq!(ticket.backend_key, "5");
    }

    #[test]
    fn resolve_operation_addresses_a_ticket_as_the_container() {
        let conn = open_seeded();
        backend_ticket(&conn, "ticket", "gh-5", "5", 1);
        backend_ticket(&conn, "holder", "gh-9", "9", 2);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"container_id":"holder"}"#,
                ..FixtureMutation::new(MutationType::SetTicketContainer, "ticket")
            },
        )
        .unwrap();

        let rows = load_applicable_mutations(&conn).unwrap();
        let BackendOperation::Edit(BackendEdit::SetTicketContainer { container, .. }) =
            resolve_backend_operation(&conn, rows.into_iter().next().unwrap())
                .unwrap()
                .operation
        else {
            panic!("expected Containment set")
        };
        assert_eq!(container.backend_key, "9");
    }

    #[test]
    fn resolve_operation_rejects_a_ticket_update_for_an_epic() {
        let conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "epic",
                display: "gh-9",
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                title: "Epic",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("9"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let row = ApplicableMutationRow {
            sequence: 1,
            mutation_type: MutationType::UpdateTicket,
            item_id: "epic".into(),
            item_class: ItemClass::Epic,
            payload: MutationPayload::ContentEdit(ContentEdit::Both {
                title: "Renamed".into(),
                body: String::new(),
            }),
        };

        assert!(matches!(
            resolve_backend_operation(&conn, row),
            Err(LoadApplicableError::OperationShapeMismatch {
                mutation_type: MutationType::UpdateTicket,
                item_class: ItemClass::Epic,
            })
        ));
    }

    #[test]
    fn resolve_operation_rejects_a_local_blocking_item() {
        let conn = open_seeded();
        backend_ticket(&conn, "blocked", "gh-5", "5", 1);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "blocking",
                display: "tk-9",
                title: "Local blocker",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"blocking_id":"blocking"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::AddDependency, "blocked")
            },
        )
        .unwrap();

        let rows = load_applicable_mutations(&conn).unwrap();
        assert!(matches!(
            resolve_backend_operation(&conn, rows.into_iter().next().unwrap()),
            Err(LoadApplicableError::MissingBackendIdentity {
                mutation_type: MutationType::AddDependency,
                ref item_id,
            }) if item_id == "blocking"
        ));
    }

    #[test]
    fn load_applicable_rejects_payload_variant_missing() {
        let conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: "{}",
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::AddExternalBlocker, "t1")
            },
        )
        .unwrap();

        match load_applicable_mutations(&conn).unwrap_err() {
            LoadApplicableError::PayloadVariantMissing(MutationType::AddExternalBlocker) => {}
            other => panic!("expected PayloadVariantMissing, got {other:?}"),
        }
    }

    #[test]
    fn load_applicable_rejects_a_pre_split_active_status_target() {
        // Lifecycle has no `active` variant — Work State split out of Item
        // Status in ADR-0043, and the amendment recorded there documents
        // this: a `set_item_status` row predating the split, still naming
        // `active`, fails to decode here — before any Backend Adapter call,
        // rather than at Apply.
        let conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"status":"active"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();

        match load_applicable_mutations(&conn).unwrap_err() {
            err @ LoadApplicableError::PayloadJson { sequence: 1, .. } => {
                assert_eq!(
                    err.to_string(),
                    "mutation 1 (set_item_status) has malformed payload_json: \
                     unknown variant `active`, expected `open` or `done` at line 1 column 18"
                );
            }
            other => panic!("expected PayloadJson, got {other:?}"),
        }
    }

    #[test]
    fn load_applicable_decodes_promotion_payload() {
        let conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        for (seq, mutation_type) in [
            (1, MutationType::PromoteTicket),
            (2, MutationType::PromoteEpic),
        ] {
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence: seq,
                    payload_json: r#"{"title":"T","body":"B","backend_kind":"github"}"#,
                    state: MutationState::Pending,
                    ..FixtureMutation::new(mutation_type, "t1")
                },
            )
            .unwrap();
        }

        let views = load_applicable_mutations(&conn).unwrap();
        assert_eq!(views.len(), 2);
        for view in &views {
            match &view.payload {
                MutationPayload::Promotion(p) => {
                    assert_eq!(p.title, "T");
                    assert_eq!(p.body, "B");
                    assert_eq!(p.backend_kind, "github");
                }
                other => panic!("expected Promotion, got {other:?}"),
            }
        }
    }

    // ---- outcome persistence -------------------------------------------

    fn seed_remote(conn: &Connection) {
        insert_fixture_remote(conn, FixtureRemote::default()).unwrap();
    }

    fn seed_pending(conn: &Connection, sequence: i64) {
        backend_ticket(conn, "t1", "gh-1", "1", 1);
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence,
                payload_json: r#"{"title":"New","body":""}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();
    }

    #[test]
    fn edit_outcome_failed_failure_keeps_state_refreshes_detail() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                payload_json: r#"{"title":"A","body":""}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"old reason"}"#),
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();

        persist_edit_outcome(
            &mut conn,
            2,
            &BackendEditOutcome::failed("new reason"),
            "2026-05-19T00:00:00Z",
        )
        .unwrap();

        let (state, failure): (String, String) = conn
            .query_row(
                "select state, failure_json from mutations where sequence = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "failed");
        assert!(failure.contains("new reason"));
        assert!(!failure.contains("old reason"));
    }

    #[test]
    fn edit_outcome_missing_row_returns_not_found() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        match persist_edit_outcome(
            &mut conn,
            999,
            &BackendEditOutcome::Acknowledged,
            "2026-05-19T00:00:00Z",
        )
        .unwrap_err()
        {
            PersistMutationOutcomeError::MutationNotFound(999) => {}
            other => panic!("expected MutationNotFound, got {other:?}"),
        }
    }

    #[test]
    fn edit_outcome_terminal_state_returns_not_applicable() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 7,
                payload_json: r#"{"title":"A","body":""}"#,
                state: MutationState::Applied,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();

        match persist_edit_outcome(
            &mut conn,
            7,
            &BackendEditOutcome::Acknowledged,
            "2026-05-19T00:00:00Z",
        )
        .unwrap_err()
        {
            PersistMutationOutcomeError::MutationNotApplicable(7) => {}
            other => panic!("expected MutationNotApplicable, got {other:?}"),
        }
    }

    /// Seed a Local Ticket with a pending `promote_ticket` Mutation — the
    /// Pending Promotion shape a receipt resolves (ADR-0036).
    fn seed_pending_promotion(conn: &Connection, sequence: i64) {
        insert_fixture_item(
            conn,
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
            conn,
            FixtureMutation {
                sequence,
                payload_json: r#"{"title":"Local work","body":"","backend_kind":"github"}"#,
                state: MutationState::Pending,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();
    }

    #[test]
    fn create_outcome_identity_lands_with_the_state_transition() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        seed_pending_promotion(&conn, 4);
        begin_create(&mut conn, 4, "2026-05-19T00:00:00Z").unwrap();

        persist_create_outcome(
            &mut conn,
            4,
            &BackendCreateOutcome::Created(BackendItemIdentity {
                backend_key: "42".into(),
                display_id: "gh-42".into(),
            }),
            "2026-05-19T00:00:00Z",
        )
        .unwrap();

        let state = state_of(&conn, 4).unwrap();
        assert_eq!(state, MutationState::Applied);

        let (display, origin, kind, key): (String, String, String, String) = conn
            .query_row(
                "select display_value, origin, backend_kind, backend_key from items where id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(display, "gh-42");
        assert_eq!(origin, "backend", "applied Promotion leaves no Local Item");
        assert_eq!(kind, "github", "backend kind comes from the payload");
        assert_eq!(key, "42");

        let cursor: i64 = conn
            .query_row(
                "select last_applied_sequence from sync_cursors where remote_name = 'primary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cursor, 4);
    }

    #[test]
    fn failed_creation_retried_as_created_clears_failure_and_applies_identity() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        seed_pending_promotion(&conn, 4);
        conn.execute(
            "update mutations set state = 'failed', failure_json = \
             '{\"detail\":\"prior failure\"}' where sequence = 4",
            [],
        )
        .unwrap();
        begin_create(&mut conn, 4, "2026-05-19T00:00:00Z").unwrap();

        persist_create_outcome(
            &mut conn,
            4,
            &BackendCreateOutcome::Created(BackendItemIdentity {
                backend_key: "42".into(),
                display_id: "gh-42".into(),
            }),
            "2026-05-19T00:00:00Z",
        )
        .unwrap();

        let (state, failure, display, origin, kind, key): (
            String,
            Option<String>,
            String,
            String,
            String,
            String,
        ) = conn
            .query_row(
                "select m.state, m.failure_json, i.display_value, i.origin, \
                        i.backend_kind, i.backend_key \
                   from mutations m join items i on i.id = m.item_id \
                  where m.sequence = 4",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!((state.as_str(), failure), ("applied", None));
        assert_eq!(
            (
                display.as_str(),
                origin.as_str(),
                kind.as_str(),
                key.as_str()
            ),
            ("gh-42", "backend", "github", "42")
        );
        let cursor: i64 = conn
            .query_row(
                "select last_applied_sequence from sync_cursors where remote_name = 'primary'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(cursor, 4);
    }

    #[test]
    fn create_outcome_rolls_back_when_the_identity_cannot_be_persisted() {
        // A Display ID another Item already claims rolls back the receipt while
        // preserving `applying`; automatic replay must not risk a second object.
        let mut conn = open_seeded();
        seed_remote(&conn);
        seed_pending_promotion(&conn, 4);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "squatter",
                display: "gh-42",
                title: "Already claimed",
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        begin_create(&mut conn, 4, "2026-05-19T00:00:00Z").unwrap();

        let err = persist_create_outcome(
            &mut conn,
            4,
            &BackendCreateOutcome::Created(BackendItemIdentity {
                backend_key: "42".into(),
                display_id: "gh-42".into(),
            }),
            "2026-05-19T00:00:00Z",
        )
        .unwrap_err();
        assert!(
            matches!(err, PersistMutationOutcomeError::Storage(_)),
            "the collision must surface, not be swallowed; got {err:?}"
        );

        let state = state_of(&conn, 4).unwrap();
        assert_ne!(
            state,
            MutationState::Applied,
            "a Mutation with no receipt is not applied"
        );
        assert_eq!(state, MutationState::Applying);

        let (display, origin): (String, String) = conn
            .query_row(
                "select display_value, origin from items where id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(display, "tk-1");
        assert_eq!(origin, "local");

        let cursor: i64 = conn
            .query_row(
                "select last_applied_sequence from sync_cursors where remote_name = 'primary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cursor, 0, "the cursor rolled back with the receipt");
    }

    #[test]
    fn create_receipt_refuses_a_promotion_whose_item_became_backend_bound() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        seed_pending_promotion(&conn, 4);
        begin_create(&mut conn, 4, "2026-05-19T00:00:00Z").unwrap();
        conn.execute(
            "update items set origin = 'backend', backend_kind = 'github', \
                    backend_key = 'existing' where id = 't1'",
            [],
        )
        .unwrap();

        assert!(matches!(
            persist_create_outcome(
                &mut conn,
                4,
                &BackendCreateOutcome::Created(BackendItemIdentity {
                    backend_key: "42".into(),
                    display_id: "gh-42".into(),
                }),
                "2026-05-19T00:00:00Z",
            ),
            Err(PersistMutationOutcomeError::TargetNotLocal {
                sequence: 4,
                ref item_id,
            }) if item_id == "t1"
        ));
        let state = state_of(&conn, 4).unwrap();
        assert_eq!(state, MutationState::Applying);
    }

    #[test]
    fn edit_outcome_refuses_a_promotion_mutation() {
        // Writing `applied` here would strand a Local Item behind an applied
        // Promotion — the state the typed Receipt exists to prevent.
        let mut conn = open_seeded();
        seed_remote(&conn);
        seed_pending_promotion(&conn, 4);

        match persist_edit_outcome(
            &mut conn,
            4,
            &BackendEditOutcome::Acknowledged,
            "2026-05-19T00:00:00Z",
        )
        .unwrap_err()
        {
            PersistMutationOutcomeError::OperationShapeMismatch {
                sequence: 4,
                mutation_type: MutationType::PromoteTicket,
            } => {}
            other => panic!("expected OperationShapeMismatch, got {other:?}"),
        }

        let (state, origin): (String, String) = conn
            .query_row(
                "select m.state, i.origin from mutations m join items i on i.id = m.item_id \
                  where m.sequence = 4",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "pending");
        assert_eq!(origin, "local");
    }

    #[test]
    fn begin_create_refuses_a_plain_mutation() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        seed_pending(&conn, 5);

        match begin_create(&mut conn, 5, "2026-05-19T00:00:00Z").unwrap_err() {
            PersistMutationOutcomeError::OperationShapeMismatch {
                sequence: 5,
                mutation_type: MutationType::UpdateTicket,
            } => {}
            other => panic!("expected OperationShapeMismatch, got {other:?}"),
        }

        let state = state_of(&conn, 5).unwrap();
        assert_eq!(state, MutationState::Pending);
    }

    // ---- mark_mutation_skipped ------------------------------------------

    #[test]
    fn mark_skipped_transitions_failed_to_skipped() {
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"A","body":""}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"rejected"}"#),
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();

        let workflow = RemoteWorkflowGuard::for_test();
        let outcome =
            mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z").unwrap();
        assert_eq!(outcome, SkipOutcome::Bypassed);

        let (state, failure): (String, String) = conn
            .query_row(
                "select state, failure_json from mutations where sequence = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "skipped");
        assert!(failure.contains("rejected"), "audit trail preserved");

        let status: String = conn
            .query_row("select status from items where id = 't1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "open", "Bypassed leaves the Item untouched");
    }

    /// What `mark_mutation_skipped` does with one seeded Mutation state.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SkipVerdict {
        /// Moved to `skipped`, touching no Item.
        Bypassed,
        /// Refused by the state gate.
        NotFailed,
        /// Refused by the Mutation Type gate, which runs first.
        Promotion,
    }

    #[test]
    fn mark_skipped_declares_a_verdict_for_every_mutation_state() {
        // The wildcard-free `match` is the guard, not the loop: it is over
        // `MutationState`, so a state added later stops this file compiling
        // until someone declares what Sync Skip does with it. Running that
        // verdict still depends on the variant joining `MutationState::ALL`,
        // whose doc carries that obligation.
        for state in MutationState::ALL {
            let (verdict, why) = match state {
                MutationState::Failed => (
                    SkipVerdict::Bypassed,
                    "a certified rejection is the one state Sync Skip curates (ADR-0039)",
                ),
                MutationState::Pending => (
                    SkipVerdict::NotFailed,
                    "a queued Mutation has not been rejected, so there is no failure to bypass",
                ),
                MutationState::Skipped | MutationState::Cancelled | MutationState::Applied => (
                    SkipVerdict::NotFailed,
                    "a terminal Mutation has settled and cannot take the `failed -> skipped` edge",
                ),
                MutationState::Applying | MutationState::Abandoned => (
                    SkipVerdict::Promotion,
                    "withdrawing a Promotion is Promotion Cancellation's job (ADR-0039)",
                ),
            };

            let mut conn = open_seeded();
            seed_states(&conn, &[(1, state)]);

            let workflow = RemoteWorkflowGuard::for_test();
            let observed =
                match mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z") {
                    Ok(SkipOutcome::Bypassed) => SkipVerdict::Bypassed,
                    Err(MarkSkippedError::MutationNotFailed(1)) => SkipVerdict::NotFailed,
                    Err(MarkSkippedError::CannotSkipPromotion(1)) => SkipVerdict::Promotion,
                    other => panic!("state {state}: unexpected outcome {other:?}"),
                };
            assert_eq!(observed, verdict, "state {state}: {why}");

            // A refusal must also leave the row as it found it: an error
            // return that still committed the transition would skip the
            // Mutation while telling the operator it had not.
            let after = state_of(&conn, 1).unwrap();
            let expected = match verdict {
                SkipVerdict::Bypassed => MutationState::Skipped,
                SkipVerdict::NotFailed | SkipVerdict::Promotion => state,
            };
            assert_eq!(after, expected, "state {state}: {why}");
        }
    }

    #[test]
    fn mark_skipped_missing_row_returns_not_found() {
        let mut conn = open_seeded();
        let workflow = RemoteWorkflowGuard::for_test();
        match mark_mutation_skipped(&mut conn, &workflow, 42, "2026-05-19T00:00:00Z").unwrap_err() {
            MarkSkippedError::MutationNotFound(42) => {}
            other => panic!("expected MutationNotFound, got {other:?}"),
        }
    }

    #[test]
    fn mark_skipped_reports_promotion_before_state() {
        // Both Promotion Mutation Types gate the same way: skipping either
        // would strand whatever the invocation queued behind it with no
        // backend identity to resolve against (ADR-0036 Pending Promotion).
        for (mutation_type, item_class) in [
            (MutationType::PromoteTicket, ItemClass::Ticket),
            (MutationType::PromoteEpic, ItemClass::Epic),
        ] {
            for prior_state in [MutationState::Failed, MutationState::Applying] {
                let mut conn = open_seeded();
                insert_fixture_item(
                    &conn,
                    FixtureItem {
                        id: "t1",
                        display: "tk-1",
                        item_class: item_class.text(),
                        ticket_kind: (item_class == ItemClass::Ticket).then_some("task"),
                        selection_state: (item_class == ItemClass::Ticket).then_some("accepted"),
                        priority: (item_class == ItemClass::Ticket).then_some("P2"),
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
                        item_class,
                        payload_json: r#"{"title":"Local work","body":"","backend_kind":"github"}"#,
                        state: prior_state,
                        failure_json: Some(r#"{"detail":"boom"}"#),
                        ..FixtureMutation::new(mutation_type, "t1")
                    },
                )
                .unwrap();

                let workflow = RemoteWorkflowGuard::for_test();
                match mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z")
                    .unwrap_err()
                {
                    MarkSkippedError::CannotSkipPromotion(1) => {}
                    other => panic!(
                        "expected CannotSkipPromotion for {prior_state} {mutation_type}, got {other:?}"
                    ),
                }

                let stored_state = state_of(&conn, 1).unwrap();
                assert_eq!(stored_state, prior_state);
            }
        }
    }

    /// Seed a `done`, backend-bound Item at id `t1` with a failed closing
    /// `set_item_status` Mutation at sequence 1 targeting `done` — the one
    /// shape ADR-0046's reopen exception covers.
    fn seed_closed_with_failed_close(conn: &Connection, item_class: ItemClass, display: &str) {
        insert_fixture_item(
            conn,
            FixtureItem {
                id: "t1",
                display,
                item_class: item_class.text(),
                ticket_kind: (item_class == ItemClass::Ticket).then_some("task"),
                priority: (item_class == ItemClass::Ticket).then_some("P2"),
                title: "Needs its close relinquished",
                status: "done",
                closing_reason: Some("Not planned"),
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("53"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence: 1,
                item_class,
                payload_json: r#"{"status":"done"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"rejected"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();
    }

    #[test]
    fn mark_skipped_relinquishes_a_failed_close_on_a_ticket() {
        let mut conn = open_seeded();
        seed_closed_with_failed_close(&conn, ItemClass::Ticket, "gh-53");

        let workflow = RemoteWorkflowGuard::for_test();
        let outcome =
            mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z").unwrap();
        assert_eq!(
            outcome,
            SkipOutcome::RelinquishedClose {
                display_id: "gh-53".to_string()
            }
        );

        let (status, work_state, closing_reason, updated_at): (
            String,
            String,
            Option<String>,
            String,
        ) = conn
            .query_row(
                "select status, work_state, closing_reason, updated_at from items where id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(status, "open");
        assert_eq!(work_state, "idle");
        assert_eq!(closing_reason, None, "Closing Reason cleared");
        assert_eq!(updated_at, "2026-05-19T00:00:00Z");

        let mutation_state = state_of(&conn, 1).unwrap();
        assert_eq!(mutation_state, MutationState::Skipped);
    }

    #[test]
    fn mark_skipped_relinquishes_a_failed_close_on_an_epic() {
        // ADR-0046: "The rule is identical for Tickets and Epics."
        let mut conn = open_seeded();
        seed_closed_with_failed_close(&conn, ItemClass::Epic, "gh-53");

        let workflow = RemoteWorkflowGuard::for_test();
        let outcome =
            mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z").unwrap();
        assert_eq!(
            outcome,
            SkipOutcome::RelinquishedClose {
                display_id: "gh-53".to_string()
            }
        );

        let (status, work_state, closing_reason): (String, String, Option<String>) = conn
            .query_row(
                "select status, work_state, closing_reason from items where id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "open");
        assert_eq!(work_state, "idle");
        assert_eq!(closing_reason, None);
    }

    #[test]
    fn mark_skipped_relinquish_preserves_selection_state_and_priority() {
        let mut conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "gh-53",
                item_class: "ticket",
                status: "done",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("53"),
                title: "Parked with a Priority",
                selection_state: Some("parked"),
                priority: Some("P1"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"status":"done"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"rejected"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();

        let workflow = RemoteWorkflowGuard::for_test();
        let outcome =
            mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z").unwrap();
        assert_eq!(
            outcome,
            SkipOutcome::RelinquishedClose {
                display_id: "gh-53".to_string()
            }
        );

        let (selection_state, priority): (String, String) = conn
            .query_row(
                "select selection_state, priority from items where id = 't1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(selection_state, "parked");
        assert_eq!(priority, "P1");

        // ADR-0046's first Consequence, asserted rather than composed: the
        // reopen restores Lifecycle, so a parked Ticket must still be held out
        // of selection. Reading it through `next_ready_ticket` means a column
        // added to that predicate later cannot quietly falsify the claim.
        let store = crate::store::repository::Store::for_test(conn);
        assert!(
            repository::next::next_ready_ticket(&store, repository::next::NextOptions::default())
                .unwrap()
                .is_none(),
            "a parked Ticket stays out of tk next after its close is relinquished"
        );
    }

    #[test]
    fn mark_skipped_relinquish_returns_an_accepted_ticket_to_tk_next() {
        // The other half of the same Consequence: an accepted, idle Ticket
        // becomes eligible again. `tk next` reads exactly the three columns
        // the reopen writes or preserves (status, work_state,
        // selection_state), so this is the claim's only direct assertion.
        let mut conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "gh-53",
                item_class: "ticket",
                status: "done",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("53"),
                title: "Accepted, closed, close failed",
                selection_state: Some("accepted"),
                priority: Some("P1"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"status":"done"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"rejected"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();

        let workflow = RemoteWorkflowGuard::for_test();
        mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z").unwrap();

        let store = crate::store::repository::Store::for_test(conn);
        let next =
            repository::next::next_ready_ticket(&store, repository::next::NextOptions::default())
                .unwrap()
                .expect("the reopened accepted Ticket is selectable again (ADR-0046)");
        assert_eq!(next.display_id, "gh-53");
    }

    #[test]
    fn mark_skipped_gate_reads_the_named_row_not_any_row_on_the_item() {
        // The regression an `exists`-shaped gate would cause: an Item holding
        // both a spared non-closing `set_item_status` failure (migration 011)
        // and a real failed close. Skipping the non-closing row must not
        // reopen the Item or report a relinquishment that never happened —
        // the real close stays `failed`, free to retry (ADR-0046).
        let mut conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "gh-53",
                item_class: "ticket",
                status: "done",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("53"),
                title: "Closed with a stale non-closing failure",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"status":"active"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"stale, non-closing"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 2,
                payload_json: r#"{"status":"done"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"the real close"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();

        let workflow = RemoteWorkflowGuard::for_test();
        let outcome =
            mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z").unwrap();
        assert_eq!(outcome, SkipOutcome::Bypassed);

        let status: String = conn
            .query_row("select status from items where id = 't1'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "done", "the real close still authorizes a retry");

        assert_eq!(state_of(&conn, 1).unwrap(), MutationState::Skipped);
        assert_eq!(state_of(&conn, 2).unwrap(), MutationState::Failed);
    }

    #[test]
    fn mark_skipped_aborts_when_the_reopen_matches_no_row() {
        // `close_item` never appends a closing Mutation until its own
        // transaction has already landed `done`, so a `failed`
        // `set_item_status` row targeting `done` should imply its Item is
        // `done` too. Seed a broken instance of that invariant — the Item is
        // still `open` — and confirm the zero-row guard aborts rather than
        // silently committing the Mutation to `skipped` regardless.
        let mut conn = open_seeded();
        backend_ticket(&conn, "t1", "gh-53", "53", 1);
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"status":"done"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"rejected"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();

        let workflow = RemoteWorkflowGuard::for_test();
        match mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z").unwrap_err() {
            MarkSkippedError::ReopenMatchedNothing(1) => {}
            other => panic!("expected ReopenMatchedNothing, got {other:?}"),
        }

        // The Mutation stayed `failed`, proving the transaction rolled back
        // rather than committing the transition without its reopen.
        let mutation_state = state_of(&conn, 1).unwrap();
        assert_eq!(mutation_state, MutationState::Failed);
    }

    #[test]
    fn mark_skipped_reports_a_trigger_refusal_as_its_own_invariant_break() {
        // Migrations 015 and 016 have each recreated `items_no_escape_from_done`
        // from scratch, and the object inventory a rebuild is checked
        // against names triggers without comparing their bodies. A future
        // rebuild that copies an older body therefore drops the ADR-0046
        // conjunct silently. Stand in for that with the bare done-terminal
        // trigger migration 002 first wrote, carrying neither later exception,
        // and confirm Sync Skip names the Store invariant rather than
        // reporting a storage fault.
        let mut conn = open_seeded();
        conn.execute_batch(
            "drop trigger items_no_escape_from_done; \
             create trigger items_no_escape_from_done before update of status on items \
             for each row when old.status = 'done' and new.status != 'done' \
             begin select raise(abort, 'cannot leave done state'); end;",
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "t1",
                display: "gh-53",
                title: "Closed locally",
                status: "done",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("53"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"status":"done"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"rejected"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "t1")
            },
        )
        .unwrap();

        let workflow = RemoteWorkflowGuard::for_test();
        match mark_mutation_skipped(&mut conn, &workflow, 1, "2026-05-19T00:00:00Z").unwrap_err() {
            MarkSkippedError::ReopenRefusedByTrigger(1) => {}
            other => panic!("expected ReopenRefusedByTrigger, got {other:?}"),
        }

        let mutation_state = state_of(&conn, 1).unwrap();
        assert_eq!(mutation_state, MutationState::Failed);
    }

    // ---- unresolved counts ----------------------------------------------

    #[test]
    fn unresolved_counts_split_by_state_and_ignore_terminal_rows() {
        // Pins the Containment of Unresolved Mutation (GLOSSARY.md): pending,
        // failed and applying count; every terminal state does not. A failure
        // here means `tk list`'s footer count has silently changed which
        // Mutations it reports to the reader.
        let conn = open_seeded();
        seed_states(
            &conn,
            &[
                (1, MutationState::Pending),
                (2, MutationState::Pending),
                (3, MutationState::Failed),
                (4, MutationState::Applying),
                (5, MutationState::Applied),
                (6, MutationState::Skipped),
                (7, MutationState::Cancelled),
                (8, MutationState::Abandoned),
            ],
        );

        let counts = unresolved_mutation_counts(&conn).unwrap();
        assert_eq!(
            counts,
            UnresolvedMutationCounts {
                pending: 2,
                failed: 1,
                applying: 1,
            }
        );
        assert_eq!(counts.total(), 4);
    }

    #[test]
    fn unresolved_counts_are_zero_on_a_quiet_log() {
        // The `where` clause matches nothing here, and the aggregate still has
        // to yield one row of zeros rather than no row at all: a `group by`
        // form returns nothing, and `query_row` then fails.
        let conn = open_seeded();
        let counts = unresolved_mutation_counts(&conn).unwrap();
        assert_eq!(counts, UnresolvedMutationCounts::default());
        assert_eq!(counts.total(), 0);
    }

    fn jira_config() -> RemoteConfig {
        RemoteConfig::Jira(JiraRemote::new("example.atlassian.net", "PROJ", "Done").unwrap())
    }

    // ---- set_remote / clear_remote --------------------------------------

    #[test]
    fn set_remote_creates_row_then_no_ops() {
        let mut conn = open_seeded();
        let outcome = set_remote(&mut conn, &RemoteConfig::Github, "2026-06-17T00:00:00Z").unwrap();
        assert_eq!(outcome, SetRemoteOutcome::Configured);

        assert_eq!(
            configured_remote_kind(&conn).unwrap(),
            Some(BackendKind::Github)
        );
        let config_json: String = conn
            .query_row(
                "select config_json from remotes where name = 'primary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(config_json, "{}");
        // `set_remote` seeds the Sync Cursor at 0 (ADR-0033); losing this
        // would let a new Remote start mid-log and skip Mutations.
        let last_applied: i64 = conn
            .query_row(
                "select last_applied_sequence from sync_cursors where remote_name = 'primary'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(last_applied, 0);

        conn.execute(
            "update sync_cursors set last_applied_sequence = 7 where remote_name = 'primary'",
            [],
        )
        .unwrap();

        // Repeating configuration must not reset an existing cursor.
        let again = set_remote(&mut conn, &RemoteConfig::Github, "2026-06-18T00:00:00Z").unwrap();
        assert_eq!(again, SetRemoteOutcome::Unchanged);
        let count: i64 = conn
            .query_row("select count(*) from remotes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        let (created_at, updated_at, cursor): (String, String, i64) = conn
            .query_row(
                "select r.created_at, r.updated_at, c.last_applied_sequence \
                 from remotes r join sync_cursors c on c.remote_name = r.name",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(created_at, "2026-06-17T00:00:00Z");
        assert_eq!(updated_at, "2026-06-17T00:00:00Z");
        assert_eq!(cursor, 7);
    }

    #[test]
    fn set_remote_restores_the_kind_retained_by_backend_items() {
        let mut conn = open_seeded();
        set_remote(&mut conn, &RemoteConfig::Github, "2026-06-17T00:00:00Z").unwrap();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        clear_remote(&mut conn).unwrap();

        let outcome = set_remote(&mut conn, &RemoteConfig::Github, "2026-06-18T00:00:00Z").unwrap();

        assert_eq!(outcome, SetRemoteOutcome::Configured);
        assert_eq!(
            configured_remote_kind(&conn).unwrap(),
            Some(BackendKind::Github)
        );
    }

    #[test]
    fn set_remote_rejects_a_kind_incompatible_with_retained_items() {
        let mut conn = open_seeded();
        set_remote(&mut conn, &RemoteConfig::Github, "2026-06-17T00:00:00Z").unwrap();
        backend_ticket(&conn, "t1", "gh-1", "1", 1);
        clear_remote(&mut conn).unwrap();

        match set_remote(&mut conn, &jira_config(), "2026-06-18T00:00:00Z").unwrap_err() {
            SetRemoteError::BackendKindConflict {
                requested: BackendKind::Jira,
                retained: BackendKind::Github,
            } => {}
            other => panic!("expected BackendKindConflict, got {other:?}"),
        }
        assert_eq!(configured_remote_kind(&conn).unwrap(), None);
    }

    #[test]
    fn set_remote_rejects_mixed_retained_backend_kinds() {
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
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"Local","body":"","backend_kind":"jira"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::PromoteTicket, "t2")
            },
        )
        .unwrap();

        match set_remote(&mut conn, &RemoteConfig::Github, "2026-06-18T00:00:00Z").unwrap_err() {
            SetRemoteError::BackendCohort(BackendCohortError::MultipleBackendKinds) => {}
            other => panic!("expected mixed Backend cohort, got {other:?}"),
        }
        assert_eq!(configured_remote_kind(&conn).unwrap(), None);
    }

    #[test]
    fn set_remote_reports_unknown_retained_backend_kind() {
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
        insert_fixture_mutation(
            &conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"Local","body":"","backend_kind":"gitlab"}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();

        match set_remote(&mut conn, &RemoteConfig::Github, "2026-06-18T00:00:00Z").unwrap_err() {
            SetRemoteError::BackendCohort(BackendCohortError::UnknownBackendKind(kind)) => {
                assert_eq!(kind, "gitlab");
            }
            other => panic!("expected unknown Backend kind, got {other:?}"),
        }
        assert_eq!(configured_remote_kind(&conn).unwrap(), None);
    }

    #[test]
    fn set_remote_rejects_replacing_an_existing_remote_kind() {
        let mut conn = open_seeded();
        set_remote(&mut conn, &RemoteConfig::Github, "2026-06-17T00:00:00Z").unwrap();

        match set_remote(&mut conn, &jira_config(), "2026-06-18T00:00:00Z").unwrap_err() {
            SetRemoteError::RemoteKindConflict {
                requested: BackendKind::Jira,
                existing: BackendKind::Github,
            } => {}
            other => panic!("expected RemoteKindConflict, got {other:?}"),
        }
        assert_eq!(
            configured_remote_kind(&conn).unwrap(),
            Some(BackendKind::Github)
        );
    }

    #[test]
    fn clear_remote_removes_remote_and_cursor_when_clean() {
        let mut conn = open_seeded();
        set_remote(&mut conn, &RemoteConfig::Github, "2026-06-17T00:00:00Z").unwrap();

        clear_remote(&mut conn).unwrap();

        assert_eq!(configured_remote_kind(&conn).unwrap(), None);
        let cursors: i64 = conn
            .query_row("select count(*) from sync_cursors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            cursors, 0,
            "the child sync_cursors row is deleted before the restrict FK"
        );
    }

    #[test]
    fn clear_remote_refuses_when_no_remote() {
        let mut conn = open_seeded();
        match clear_remote(&mut conn).unwrap_err() {
            ClearRemoteError::NotConfigured => {}
            other => panic!("expected NotConfigured, got {other:?}"),
        }
    }

    #[test]
    fn clear_remote_refuses_when_pending_or_failed_would_orphan() {
        for state in [MutationState::Pending, MutationState::Failed] {
            let mut conn = open_seeded();
            set_remote(&mut conn, &RemoteConfig::Github, "2026-06-17T00:00:00Z").unwrap();
            backend_ticket(&conn, "t1", "gh-1", "1", 1);
            insert_fixture_mutation(
                &conn,
                FixtureMutation {
                    sequence: 1,
                    payload_json: r#"{"title":"A","body":""}"#,
                    state,
                    failure_json: (state == MutationState::Failed).then_some(r#"{"detail":"x"}"#),
                    ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
                },
            )
            .unwrap();

            match clear_remote(&mut conn).unwrap_err() {
                ClearRemoteError::WouldOrphan(1) => {}
                other => panic!("expected WouldOrphan(1), got {other:?}"),
            }
            // The Remote survives a refused clear.
            assert!(configured_remote_kind(&conn).unwrap().is_some());
        }
    }

    #[test]
    fn clear_remote_refuses_an_applying_creation() {
        let mut conn = open_seeded();
        set_remote(&mut conn, &RemoteConfig::Github, "2026-06-17T00:00:00Z").unwrap();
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
                sequence: 3,
                payload_json: r#"{"title":"Local work","body":"","backend_kind":"github"}"#,
                state: MutationState::Applying,
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t1")
            },
        )
        .unwrap();

        assert!(matches!(
            clear_remote(&mut conn),
            Err(ClearRemoteError::ApplyingMutation(3))
        ));
        assert!(configured_remote_kind(&conn).unwrap().is_some());
    }

    // ---- log read -------------------------------------------------------

    fn seed_log_fixture(conn: &Connection) {
        backend_ticket(conn, "t1", "gh-1", "1", 1);
        backend_ticket(conn, "t2", "gh-2", "2", 2);
        backend_ticket(conn, "t3", "gh-3", "3", 3);
        insert_fixture_item(
            conn,
            FixtureItem {
                id: "t4",
                display: "tk-4",
                title: "Local work",
                created_seq: 4,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            conn,
            FixtureItem {
                id: "t5",
                display: "tk-5",
                title: "Withdrawn work",
                created_seq: 5,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence: 1,
                payload_json: r#"{"title":"A","body":""}"#,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t1")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence: 4,
                payload_json: r#"{"title":"Local work","body":"","backend_kind":"github"}"#,
                state: MutationState::Applying,
                failure_json: Some(r#"{"detail":"unknown effect"}"#),
                promotion_operation_id: Some("op-1"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t4")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence: 2,
                payload_json: r#"{"status":"done"}"#,
                state: MutationState::Failed,
                failure_json: Some(r#"{"detail":"HTTP 422: rejected"}"#),
                ..FixtureMutation::new(MutationType::SetItemStatus, "t2")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence: 3,
                payload_json: r#"{"title":"C","body":""}"#,
                state: MutationState::Skipped,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t3")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence: 5,
                payload_json: r#"{"title":"D","body":""}"#,
                state: MutationState::Cancelled,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t3")
            },
        )
        .unwrap();
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence: 6,
                payload_json: r#"{"title":"Withdrawn work","body":"","backend_kind":"github"}"#,
                state: MutationState::Abandoned,
                failure_json: Some(r#"{"detail":"unknown effect"}"#),
                promotion_operation_id: Some("op-2"),
                ..FixtureMutation::new(MutationType::PromoteTicket, "t5")
            },
        )
        .unwrap();
        // The one state the default list leaves out. Without a row in it, a
        // filter that started returning `applied` would still pass every
        // assertion below, and `tk sync log`'s drained-log line rests on that
        // exclusion.
        insert_fixture_mutation(
            conn,
            FixtureMutation {
                sequence: 7,
                payload_json: r#"{"title":"Landed","body":""}"#,
                state: MutationState::Applied,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t3")
            },
        )
        .unwrap();
    }

    #[test]
    fn list_default_returns_every_state_but_applied_with_failure_detail() {
        // A withdrawal is visible without a flag (ADR-0039).
        let conn = open_seeded();
        seed_log_fixture(&conn);

        let rows = list_mutation_log(&conn, LogListFilter::Default).unwrap();
        let seqs: Vec<i64> = rows.iter().map(|r| r.sequence).collect();
        assert_eq!(
            seqs,
            vec![1, 2, 3, 4, 5, 6],
            "Mutation 7 is applied, the one state this list leaves out"
        );
        assert_eq!(rows[0].failure_detail, None);
        assert_eq!(
            rows[1].failure_detail.as_deref(),
            Some("HTTP 422: rejected")
        );
        assert_eq!(rows[1].target_display_id, "gh-2");
        assert_eq!(rows[3].state, MutationState::Applying);
        assert_eq!(rows[3].failure_detail.as_deref(), Some("unknown effect"));
        assert_eq!(rows[4].state, MutationState::Cancelled);
        assert_eq!(rows[5].state, MutationState::Abandoned);
        assert_eq!(
            rows[5].failure_detail.as_deref(),
            Some("unknown effect"),
            "the indeterminate diagnostic survives the withdrawal"
        );
    }

    #[test]
    fn list_filters_by_state() {
        let conn = open_seeded();
        seed_log_fixture(&conn);

        for (filter, sequence) in [
            (LogListFilter::Pending, 1),
            (LogListFilter::Failed, 2),
            (LogListFilter::Skipped, 3),
            (LogListFilter::Cancelled, 5),
            (LogListFilter::Abandoned, 6),
        ] {
            let rows = list_mutation_log(&conn, filter).unwrap();
            assert_eq!(
                rows.iter().map(|row| row.sequence).collect::<Vec<_>>(),
                vec![sequence],
                "{filter:?}"
            );
        }
    }

    #[test]
    fn show_returns_detail_with_decoded_failure() {
        let conn = open_seeded();
        seed_log_fixture(&conn);

        let detail = show_mutation_log(&conn, 2).unwrap();
        assert_eq!(detail.sequence, 2);
        assert_eq!(detail.state, MutationState::Failed);
        assert_eq!(detail.mutation_type, MutationType::SetItemStatus);
        assert_eq!(detail.target_display_id, "gh-2");
        assert_eq!(detail.item_class, ItemClass::Ticket);
        assert_eq!(detail.payload_json, r#"{"status":"done"}"#);
        assert_eq!(detail.failure_detail.as_deref(), Some("HTTP 422: rejected"));
    }

    #[test]
    fn show_missing_returns_not_found() {
        let conn = open_seeded();
        match show_mutation_log(&conn, 999).unwrap_err() {
            LogError::MutationNotFound(999) => {}
            other => panic!("expected MutationNotFound, got {other:?}"),
        }
    }

    #[test]
    fn begin_create_refuses_a_promotion_whose_item_is_already_backend_bound() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        seed_pending_promotion(&conn, 4);
        conn.execute(
            "update items set origin = 'backend', backend_kind = 'github', backend_key = '42' where id = 't1'",
            [],
        )
        .unwrap();
        assert!(matches!(
            begin_create(&mut conn, 4, "2026-05-19T00:00:00Z"),
            Err(PersistMutationOutcomeError::TargetNotLocal {
                sequence: 4,
                ref item_id,
            }) if item_id == "t1"
        ));
    }

    // ---- adopt ----------------------------------------------------------

    #[test]
    fn readopt_refuses_relationship_intent_the_backend_cannot_represent() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "stable",
                display: "tk-1",
                title: "Local work",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        backend_ticket(&conn, "blocker", "gh-8", "8", 2);
        insert_dependency(&conn, "blocker", "stable").unwrap();
        insert_fixture_former_identity(
            &conn,
            FixtureFormerIdentity {
                item_id: "stable",
                backend_key: URL_42,
                backend_display_value: "gh-42",
                ..FixtureFormerIdentity::default()
            },
        )
        .unwrap();
        let snapshot = adopted(URL_42, "gh-42", "Backend work", Lifecycle::Open);

        let requirements = readopt_requirements(&conn, BackendKind::Github, &snapshot)
            .unwrap()
            .unwrap();
        assert!(requirements.requires_dependencies());
        let error = adopt_backend_item(
            &mut conn,
            BackendKind::Github,
            &mut StdRng::seed_from_u64(7),
            &snapshot,
            &PromotionCapabilities::none(),
            NOW,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            AdoptStoreError::ReadoptRelationships { ref findings, .. }
                if matches!(
                    findings.as_slice(),
                    [RelationshipFinding::DependencyNotRepresentable { blocked, blocking }]
                        if blocked.display_id == "tk-1" && blocking.display_id == "gh-8"
                )
        ));
        let origin: String = conn
            .query_row("select origin from items where id = 'stable'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(origin, "local");
        assert_eq!(unresolved_mutation_counts(&conn).unwrap().total(), 0);
    }

    #[test]
    fn readopt_refuses_containment_the_backend_cannot_represent() {
        let mut conn = open_seeded();
        seed_remote(&conn);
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
                backend_key: Some("9"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "stable",
                display: "tk-1",
                title: "Local work",
                container_id: Some("parent"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_former_identity(
            &conn,
            FixtureFormerIdentity {
                item_id: "stable",
                backend_key: URL_42,
                backend_display_value: "gh-42",
                ..FixtureFormerIdentity::default()
            },
        )
        .unwrap();
        let snapshot = adopted(URL_42, "gh-42", "Backend work", Lifecycle::Open);

        let error = adopt_backend_item(
            &mut conn,
            BackendKind::Github,
            &mut StdRng::seed_from_u64(7),
            &snapshot,
            &PromotionCapabilities::none(),
            NOW,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            AdoptStoreError::ReadoptRelationships { ref findings, .. }
                if matches!(
                    findings.as_slice(),
                    [RelationshipFinding::ContainmentNotRepresentable { ticket, container, .. }]
                        if ticket.display_id == "tk-1" && container.display_id == "gh-9"
                )
        ));
        let origin: String = conn
            .query_row("select origin from items where id = 'stable'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(origin, "local");
        assert_eq!(unresolved_mutation_counts(&conn).unwrap().total(), 0);
    }

    #[test]
    fn former_epic_requirements_include_containment_from_its_backend_ticket() {
        let conn = open_seeded();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "stable",
                display: "tk-1",
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                selection_state: None,
                title: "Local Epic",
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_former_identity(
            &conn,
            FixtureFormerIdentity {
                item_id: "stable",
                backend_key: URL_42,
                backend_display_value: "gh-42",
                ..FixtureFormerIdentity::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "child",
                display: "gh-8",
                title: "Backend child",
                origin: "backend",
                backend_kind: Some("github"),
                backend_key: Some("8"),
                container_id: Some("stable"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();

        let requirements = readopt_requirements(
            &conn,
            BackendKind::Github,
            &adopted(URL_42, "gh-42", "Backend Epic", Lifecycle::Open),
        )
        .unwrap()
        .unwrap();

        assert!(requirements.requires_containment());
    }

    #[test]
    fn canonical_adopt_is_idempotent_without_overwriting_stored_fields() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        let first = adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Github,
            &mut rng,
            &adopted("42", "gh-42", "Original", Lifecycle::Open),
            NOW,
        )
        .unwrap();
        assert!(matches!(first, AdoptOutcome::Inserted(_)));

        let mut canonical = adopted("42", "gh-42", "Original", Lifecycle::Open);
        canonical.title = "Changed remotely".into();
        let second =
            adopt_with_all_capabilities(&mut conn, BackendKind::Github, &mut rng, &canonical, NOW)
                .unwrap();
        assert!(matches!(second, AdoptOutcome::AlreadyExists(_)));
        assert_eq!(
            find_adopted_ticket(&conn, BackendKind::Github, "42")
                .unwrap()
                .unwrap()
                .title,
            "Original"
        );
    }

    #[test]
    fn adopt_does_not_alias_same_numbered_issues_across_repositories() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Github,
            &mut rng,
            &adopted(
                "https://github.com/one/repo/issues/42",
                "gh-42",
                "Original",
                Lifecycle::Open,
            ),
            NOW,
        )
        .unwrap();

        assert!(
            find_adopted_ticket(
                &conn,
                BackendKind::Github,
                "https://github.com/other/repo/issues/42",
            )
            .unwrap()
            .is_none()
        );
        assert!(matches!(
            adopt_with_all_capabilities(
                &mut conn,
                BackendKind::Github,
                &mut rng,
                &adopted("https://github.com/other/repo/issues/42", "gh-42", "Original", Lifecycle::Open),
                NOW,
            ),
            Err(AdoptStoreError::DisplayIdCollision(id)) if id == "gh-42"
        ));
    }

    #[test]
    fn a_former_identity_of_another_backend_does_not_capture_adopt() {
        let mut conn = open_seeded();
        insert_fixture_remote(
            &conn,
            FixtureRemote {
                backend_kind: "jira",
                config_json: r#"{"site":"x","project":"P"}"#,
                ..FixtureRemote::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "detached",
                display: "tk-1",
                title: "Former GitHub work",
                created_seq: 9,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_former_identity(
            &conn,
            FixtureFormerIdentity {
                backend_key: "42",
                item_id: "detached",
                backend_display_value: "gh-42",
                detached_at: NOW,
                ..FixtureFormerIdentity::default()
            },
        )
        .unwrap();

        // Canonical identity is the (Backend kind, key) pair: a key spelled
        // the same on another Backend names a different object, so Jira intake
        // inserts rather than rebinding the GitHub history.
        let outcome = adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Jira,
            &mut rand::rngs::StdRng::seed_from_u64(7),
            &adopted("42", "jira-42", "Jira work", Lifecycle::Open),
            NOW,
        )
        .unwrap();

        assert!(matches!(outcome, AdoptOutcome::Inserted(_)));
        assert_eq!(item_count(&conn).unwrap(), 2);
        let origin: String = conn
            .query_row(
                "select origin from items where id = 'detached'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(origin, "local");
    }

    #[test]
    fn concurrent_canonical_adopt_inserts_once_without_consuming_a_second_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tk.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            conn.execute_batch("pragma foreign_keys = on").unwrap();
            migrations::apply_all(&mut conn, NOW).unwrap();
            set_remote(&mut conn, &RemoteConfig::Github, NOW).unwrap();
        }

        let barrier = Arc::new(Barrier::new(2));
        let mut handles = Vec::new();
        for seed in [7, 11] {
            let path = path.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let mut conn = Connection::open(path).unwrap();
                conn.busy_timeout(Duration::from_secs(5)).unwrap();
                conn.execute_batch("pragma foreign_keys = on").unwrap();
                let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
                barrier.wait();
                adopt_with_all_capabilities(
                    &mut conn,
                    BackendKind::Github,
                    &mut rng,
                    &adopted("42", "gh-42", "Original", Lifecycle::Open),
                    NOW,
                )
                .map(|outcome| matches!(outcome, AdoptOutcome::Inserted(_)))
                .map_err(|error| error.to_string())
            }));
        }

        let mut inserted = handles
            .into_iter()
            .map(|handle| handle.join().unwrap().unwrap())
            .collect::<Vec<_>>();
        inserted.sort_unstable();
        assert_eq!(inserted, [false, true]);

        let conn = Connection::open(path).unwrap();
        let item_count: i64 = conn
            .query_row("select count(*) from items", [], |row| row.get(0))
            .unwrap();
        let resolver_count: i64 = conn
            .query_row("select count(*) from item_ids", [], |row| row.get(0))
            .unwrap();
        let created_sequence: i64 = conn
            .query_row(
                "select value from sequences where name = 'item_created_seq'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!((item_count, resolver_count, created_sequence), (1, 1, 1));
    }

    #[test]
    fn canonical_adopt_refuses_when_the_remote_was_cleared_after_the_read() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        clear_remote(&mut conn).unwrap();
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);

        let error = adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Github,
            &mut rng,
            &adopted("42", "gh-42", "Original", Lifecycle::Open),
            NOW,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            AdoptStoreError::RemoteChanged {
                expected: BackendKind::Github,
                actual: None,
            }
        ));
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
        assert_eq!((item_count, created_sequence), (0, 0));
    }

    #[test]
    fn canonical_adopt_refuses_when_the_remote_kind_changed_after_the_read() {
        let mut conn = open_seeded();
        conn.execute(
            "insert into store_config(key, value) values ('display_prefix', 'tk')",
            [],
        )
        .unwrap();
        seed_remote(&conn);
        clear_remote(&mut conn).unwrap();
        set_remote(&mut conn, &jira_config(), NOW).unwrap();
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);

        let error = adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Github,
            &mut rng,
            &adopted("42", "gh-42", "Original", Lifecycle::Open),
            NOW,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            AdoptStoreError::RemoteChanged {
                expected: BackendKind::Github,
                actual: Some(BackendKind::Jira),
            }
        ));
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
        assert_eq!((item_count, created_sequence), (0, 0));
    }

    #[test]
    fn canonical_adopt_refuses_a_remote_kind_incompatible_with_retained_items() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Github,
            &mut rng,
            &adopted("1", "gh-1", "Original", Lifecycle::Open),
            NOW,
        )
        .unwrap();
        conn.execute(
            "update remotes set backend_kind = 'jira' where name = 'primary'",
            [],
        )
        .unwrap();

        let error = adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Jira,
            &mut rng,
            &adopted("2", "jira-2", "Original", Lifecycle::Open),
            NOW,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            AdoptStoreError::BackendCohort(BackendCohortError::BackendKindMismatch {
                expected: BackendKind::Jira,
                retained: BackendKind::Github,
            })
        ));
        let item_count: i64 = conn
            .query_row("select count(*) from items", [], |row| row.get(0))
            .unwrap();
        assert_eq!(item_count, 1);
    }

    #[test]
    fn refresh_preserves_ticket_identity_and_only_updates_owned_fields() {
        let mut conn = open_seeded();
        seed_remote(&conn);
        let mut rng = rand::rngs::StdRng::seed_from_u64(7);
        adopt_with_all_capabilities(
            &mut conn,
            BackendKind::Github,
            &mut rng,
            &adopted("42", "gh-42", "Original", Lifecycle::Open),
            NOW,
        )
        .unwrap();
        merge_full_pull(
            &mut conn,
            BackendKind::Github,
            &[(
                "42".into(),
                BackendItemRefresh {
                    title: "Fresh".into(),
                    body: "Fresh body".into(),
                    ticket_kind: Some(TicketKind::Bug),
                    ..BackendItemRefresh::for_test()
                },
            )],
            NOW,
        )
        .unwrap();
        let row = find_adopted_ticket(&conn, BackendKind::Github, "42")
            .unwrap()
            .unwrap();
        assert_eq!(row.display_id, "gh-42");
        assert_eq!(row.title, "Fresh");
        assert_eq!(row.ticket_kind, Some(TicketKind::Bug));
    }
}
