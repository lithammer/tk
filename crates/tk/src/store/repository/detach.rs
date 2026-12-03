//! Atomic Repository Store transition for `tk detach` (ADR-0047).

use rusqlite::{OptionalExtension, params};
use thiserror::Error;

use crate::domain::backend_binding::BackendBinding;
use crate::domain::backend_kind::BackendKind;
use crate::domain::binding_display_provenance::{
    BindingDisplayProvenance, InvalidBindingDisplayProvenance,
};
use crate::domain::dependency_rule::{self, DependencyClassification, DependencyRejection};
use crate::domain::item_class::ItemClass;
use crate::domain::mutation_state::MutationState;
use crate::domain::mutation_type::MutationType;
use crate::store::mutations::{self, BackendBindingError};
use crate::store::sequences::SequenceError;
use crate::store::sync::MutationSummary;

use super::{
    Store, current_display_id, insert_display_resolver, next_display_id, resolve_item_ref,
};

/// Successful Backend-to-Local identity transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachReport {
    /// Backend Display ID removed from the resolver.
    pub backend_display_id: String,
    /// Local Display ID made current by Detach.
    pub local_display_id: String,
    /// Canonical identity of the Backend object left unchanged.
    pub backend_key: String,
    /// Item Class preserved across the transition.
    pub item_class: ItemClass,
    /// Every Mutation Detach withdrew, in Mutation Sequence order.
    pub withdrawn: Vec<WithdrawnMutation>,
}

/// One pending or failed Mutation withdrawn because it needed the removed
/// Backend identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WithdrawnMutation {
    pub sequence: i64,
    pub mutation_type: MutationType,
    /// Display ID of the Mutation's target Item as Detach leaves it, so a
    /// withdrawal on the detached Item names its restored local identity.
    pub target_display_id: String,
}

/// Expected refusal or Repository Store failure from Detach.
#[derive(Debug, Error)]
pub enum DetachError {
    #[error("Display ID or Alias not found")]
    NotFound,
    #[error("the Item is already local")]
    Local,
    #[error("the Item is a Pending Promotion")]
    PendingPromotion,
    #[error("choose a legacy Alias for the local Display ID")]
    LegacyAliasChoice { aliases: Vec<String> },
    #[error("--local-id requires an ambiguous legacy Binding")]
    UnexpectedLocalId,
    #[error(transparent)]
    InvalidDisplayProvenance(#[from] InvalidBindingDisplayProvenance),
    #[error("mutation {sequence} belongs to a Promotion Operation with an unresolved Promotion")]
    UnresolvedPromotionOperation {
        sequence: i64,
        mutation_type: MutationType,
        promotion: MutationSummary,
    },
    #[error("a Backend-bound Blocked Item would wait on the detached Local Item")]
    BackendBlockedByDetached {
        display_id: String,
        item_class: ItemClass,
        detached_item_class: ItemClass,
    },
    #[error("repository store is missing the display_prefix seed")]
    DisplayPrefixMissing,
    #[error(transparent)]
    BackendBinding(#[from] BackendBindingError),
    #[error(transparent)]
    Transition(#[from] mutations::IllegalTransition),
    #[error(transparent)]
    Sequence(#[from] SequenceError),
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
}

impl From<mutations::TransitionError> for DetachError {
    fn from(error: mutations::TransitionError) -> Self {
        match error {
            mutations::TransitionError::Storage(error) => Self::Storage(error),
            mutations::TransitionError::Illegal(error) => Self::Transition(error),
        }
    }
}

/// Apply Detach's atomic Backend-to-Local Repository Store transition
/// (ADR-0047).
pub fn detach(
    store: &mut Store,
    display_arg: &str,
    local_id: Option<&str>,
    now: &str,
) -> Result<DetachReport, DetachError> {
    let tx = crate::store::write_transaction(&mut store.conn)?;
    let Some(reference) = resolve_item_ref(&tx, display_arg)? else {
        return Err(DetachError::NotFound);
    };
    let (backend_kind, backend_key, stored_provenance, displaced_display_id): (
        Option<BackendKind>,
        Option<String>,
        String,
        Option<String>,
    ) = tx.query_row(
        "select backend_kind, backend_key, binding_display_provenance, \
                binding_local_display_value \
           from items where id = ?1",
        params![&reference.id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;

    let (Some(backend_kind), Some(backend_key)) = (backend_kind, backend_key) else {
        match mutations::resolve_backend_binding(&tx, &reference.id)? {
            BackendBinding::Local => return Err(DetachError::Local),
            BackendBinding::PendingPromotion { .. } => {
                return Err(DetachError::PendingPromotion);
            }
            BackendBinding::Backend { .. } => {
                unreachable!("Backend Origin rows carry identity by schema contract")
            }
        }
    };
    let provenance =
        BindingDisplayProvenance::from_stored(&stored_provenance, displaced_display_id)?;
    let restore_id = match (provenance, local_id) {
        (BindingDisplayProvenance::None, None) => None,
        (BindingDisplayProvenance::Known(display_id), None) => Some(display_id),
        (BindingDisplayProvenance::Ambiguous, choice) => {
            let mut stmt = tx.prepare(
                "select value from item_ids where item_id = ?1 and source = 'alias' order by value",
            )?;
            let aliases = stmt
                .query_map([&reference.id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let selected = choice.and_then(|choice| {
                aliases
                    .iter()
                    .find(|alias| alias.eq_ignore_ascii_case(choice))
                    .cloned()
            });
            Some(selected.ok_or(DetachError::LegacyAliasChoice { aliases })?)
        }
        (_, Some(_)) => return Err(DetachError::UnexpectedLocalId),
    };

    if let Some((display_id, item_class)) = backend_item_blocked_by_local(&tx, &reference.id)? {
        return Err(DetachError::BackendBlockedByDetached {
            display_id,
            item_class,
            detached_item_class: reference.item_class,
        });
    }
    let affected = affected_mutations(&tx, &reference.id)?;
    for mutation in &affected {
        if let Some(operation_id) = mutation.promotion_operation_id.as_deref()
            && let Some(promotion) = unresolved_promotion(&tx, operation_id)?
        {
            return Err(DetachError::UnresolvedPromotionOperation {
                sequence: mutation.sequence,
                mutation_type: mutation.mutation_type,
                promotion,
            });
        }
    }

    let restores_alias = restore_id.is_some();
    let local_display_id = match restore_id {
        Some(display_id) => display_id,
        None => next_display_id(&tx)?.ok_or(DetachError::DisplayPrefixMissing)?,
    };
    let detached_seq: i64 = tx.query_row(
        "select coalesce(max(detached_seq), 0) + 1 from former_backend_identities",
        [],
        |row| row.get(0),
    )?;
    // A repeated Detach of the same canonical identity records fresh ordering
    // on the row history already holds rather than a second one: an Item
    // retains every *distinct* former identity, and Re-Adopt leaves this one in
    // place while it is the current Binding (ADR-0047). `item_id` stays out of
    // the update — the identity is already reserved to this Item, and its
    // ownership is immutable.
    tx.execute(
        "insert into former_backend_identities(backend_kind, backend_key, item_id, \
                                                backend_display_value, detached_seq, detached_at) \
         values (?1, ?2, ?3, ?4, ?5, ?6) \
         on conflict(backend_kind, backend_key) do update \
            set backend_display_value = excluded.backend_display_value, \
                detached_seq = excluded.detached_seq, \
                detached_at = excluded.detached_at",
        params![
            backend_kind,
            backend_key,
            &reference.id,
            &reference.display_id,
            detached_seq,
            now
        ],
    )?;
    tx.execute(
        "delete from item_ids where item_id = ?1 and source = 'display'",
        params![&reference.id],
    )?;
    if restores_alias {
        tx.execute(
            "update item_ids set source = 'display' \
              where item_id = ?1 and value = ?2 and source = 'alias'",
            params![&reference.id, &local_display_id],
        )?;
    } else {
        insert_display_resolver(&tx, &local_display_id, &reference.id, now)?;
    }
    tx.execute(
        "update items \
            set display_value = ?2, origin = 'local', backend_kind = null, backend_key = null, \
                updated_at = ?3, binding_display_provenance = 'none', \
                binding_local_display_value = null, content_refresh_pending = 0 \
          where id = ?1",
        params![&reference.id, &local_display_id, now],
    )?;
    // Withdrawn after the identity change, so each report line names the Item
    // Display ID Detach leaves behind rather than the one it removed.
    let mut withdrawn = Vec::with_capacity(affected.len());
    for mutation in affected {
        mutations::transition(
            &tx,
            mutations::TransitionRequest {
                sequence: mutation.sequence,
                from: mutation.state,
                to: MutationState::Cancelled,
                failure: None,
                now,
            },
        )?;
        withdrawn.push(WithdrawnMutation {
            sequence: mutation.sequence,
            mutation_type: mutation.mutation_type,
            target_display_id: current_display_id(&tx, &mutation.item_id)?,
        });
    }
    tx.commit()?;

    Ok(DetachReport {
        backend_display_id: reference.display_id,
        local_display_id,
        backend_key,
        item_class: reference.item_class,
        withdrawn,
    })
}

/// Detach must not split an operation still owed a Backend identity (ADR-0047).
/// Once all its Promotions are terminal, its remaining Mutations may be
/// withdrawn. The earliest unresolved Promotion names the next recovery step;
/// its state decides which exits are safe (ADR-0037).
fn unresolved_promotion(
    conn: &rusqlite::Connection,
    operation_id: &str,
) -> rusqlite::Result<Option<MutationSummary>> {
    conn.query_row(
        "select m.sequence, m.state, i.display_value, i.item_class \
           from mutations m join items i on i.id = m.item_id \
          where m.promotion_operation_id = ?1 \
            and m.mutation_type in ('promote_ticket', 'promote_epic') \
            and m.state in ('pending', 'failed', 'applying') \
          order by m.sequence asc limit 1",
        params![operation_id],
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

fn backend_item_blocked_by_local(
    conn: &rusqlite::Connection,
    blocking_id: &str,
) -> Result<Option<(String, ItemClass)>, DetachError> {
    let mut stmt = conn.prepare(
        "select blocked.id, blocked.display_value, blocked.item_class \
           from dependencies d \
           join items blocked on blocked.id = d.blocked_id \
          where d.blocking_id = ?1 \
          order by blocked.created_seq",
    )?;
    let rows = stmt.query_map(params![blocking_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, ItemClass>(2)?,
        ))
    })?;
    for row in rows {
        let (id, display_id, item_class) = row?;
        let blocked = mutations::resolve_backend_binding(conn, &id)?;
        if matches!(
            dependency_rule::classify(&blocked, &BackendBinding::Local),
            DependencyClassification::Rejected(DependencyRejection::BackendBlockedLocalBlocking)
        ) {
            return Ok(Some((display_id, item_class)));
        }
    }
    Ok(None)
}

/// Every candidate Mutation that needs `item_id`'s Backend address to be
/// delivered: the Mutation's own target, or the counterpart its Mutation Type
/// addresses (ADR-0039).
///
/// A payload that does not decode cannot prove that it addresses this Item, and
/// Sync cannot deliver it either — it decodes the same payload to find the
/// counterpart's Backend address. Leaving it for Sync to diagnose keeps Detach
/// available as local recovery (ADR-0047).
fn affected_mutations(
    conn: &rusqlite::Connection,
    item_id: &str,
) -> Result<Vec<mutations::WithdrawalCandidate>, DetachError> {
    Ok(mutations::withdrawal_candidates(conn)?
        .into_iter()
        .filter(|candidate| {
            candidate.item_id == item_id
                || candidate
                    .addressed_counterpart_id()
                    .is_ok_and(|counterpart| counterpart.as_deref() == Some(item_id))
        })
        .collect())
}
