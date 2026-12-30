//! Local Plan membership and current-state reads (ADR-0050).
//!
//! Membership edits resolve the entire batch under the write lock and never
//! update Tickets or append Mutations. Stable Item identity survives Binding
//! changes, so Promotion, Detach and Re-Adopt need no Plan-specific path.

use std::collections::{HashMap, HashSet};

use crate::domain::effort::Effort;
use crate::domain::item_class::ItemClass;
use crate::domain::priority::Priority;
use crate::domain::selection_state::SelectionState;
use crate::domain::status::ItemStatus;
use crate::domain::ticket_kind::TicketKind;
use crate::store::sync::{UnresolvedMutationCounts, plan_unresolved_mutation_counts};

use super::{MutationFlags, Store, resolve_item_ref};

/// The requested change to the current Plan's membership.
#[derive(Debug, Clone, Copy)]
pub enum MembershipEdit {
    Add,
    Remove,
}

/// One unique Ticket's result, reported only after the batch commits.
#[derive(Debug)]
pub struct MembershipResult {
    pub display_id: String,
    pub changed: bool,
}

/// A batch validation failure leaves all membership unchanged.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error("'{0}' is not a known Display ID or Alias")]
    NotFound(String),
    #[error("'{0}' is an Epic; only Tickets can belong to the Plan")]
    NotATicket(String),
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
}

/// Resolve and apply one atomic membership edit, deduplicating Aliases.
pub fn edit_membership(
    store: &mut Store,
    ids: &[String],
    edit: MembershipEdit,
) -> Result<Vec<MembershipResult>, PlanError> {
    let tx = crate::store::write_transaction(&mut store.conn)?;
    let mut seen = HashSet::new();
    let mut tickets = Vec::new();
    for id in ids {
        let item = resolve_item_ref(&tx, id)?.ok_or_else(|| PlanError::NotFound(id.clone()))?;
        if item.item_class != ItemClass::Ticket {
            return Err(PlanError::NotATicket(item.display_id));
        }
        if seen.insert(item.id.clone()) {
            tickets.push(item);
        }
    }
    let sql = match edit {
        MembershipEdit::Add => {
            "insert into plan_members(item_id) values (?1) on conflict do nothing"
        }
        MembershipEdit::Remove => "delete from plan_members where item_id = ?1",
    };
    let mut results = Vec::new();
    let mut stmt = tx.prepare(sql)?;
    for item in tickets {
        results.push(MembershipResult {
            changed: stmt.execute([&item.id])? != 0,
            display_id: item.display_id,
        });
    }
    drop(stmt);
    tx.commit()?;
    Ok(results)
}

/// Clear membership, including unfinished Tickets, without changing Items.
pub fn clear(store: &mut Store) -> Result<usize, PlanError> {
    let tx = crate::store::write_transaction(&mut store.conn)?;
    let count = tx.execute("delete from plan_members", [])?;
    tx.commit()?;
    Ok(count)
}

/// A Plan member's current Ticket state.
#[derive(Debug)]
pub struct PlanTicket {
    /// Pending Promotion Binding, derived with this Item row (ADR-0041).
    pub has_pending_promotion: bool,
    pub mutations: MutationFlags,
    pub ticket_kind: TicketKind,
    pub display_id: String,
    pub title: String,
    pub priority: Option<Priority>,
    pub effort: Option<Effort>,
    pub status: ItemStatus,
    pub selection: SelectionState,
    pub blockers: PlanBlockers,
}

/// Unresolved blockers for a Plan member.
#[derive(Debug, Default)]
pub struct PlanBlockers {
    pub blocking_items: Vec<PlanBlockerItem>,
    /// A Ticket Container waits for its held Tickets to finish (ADR-0055).
    pub held_tickets: Vec<PlanBlockerItem>,
    pub external_reasons: Vec<String>,
}

impl PlanBlockers {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.blocking_items.is_empty()
            && self.held_tickets.is_empty()
            && self.external_reasons.is_empty()
    }
}

/// An Item that blocks a Plan member, even if it is outside the Plan.
#[derive(Debug)]
pub struct PlanBlockerItem {
    pub display_id: String,
    pub outside_plan: bool,
}

/// Mutually exclusive progress sections derived from current Ticket state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanSection {
    Ready,
    InProgress,
    Waiting,
    Done,
}

impl PlanTicket {
    /// Done and active Items keep their section even if blockers remain.
    #[must_use]
    pub fn section(&self) -> PlanSection {
        match self.status {
            ItemStatus::Done => PlanSection::Done,
            ItemStatus::Active => PlanSection::InProgress,
            ItemStatus::Open
                if self.selection == SelectionState::Accepted && self.blockers.is_empty() =>
            {
                PlanSection::Ready
            }
            ItemStatus::Open => PlanSection::Waiting,
        }
    }
}

/// Membership, blockers and Mutation counts share one Store snapshot.
pub struct Plan {
    pub tickets: Vec<PlanTicket>,
    pub unresolved: UnresolvedMutationCounts,
}

/// Read every member in creation order, regardless of Scope, Origin or Ticket state.
pub fn read(store: &Store) -> Result<Plan, PlanError> {
    let tx = store.conn.unchecked_transaction()?;
    let tickets = read_tickets(&tx)?;
    let unresolved = if tickets.is_empty() {
        UnresolvedMutationCounts::default()
    } else {
        plan_unresolved_mutation_counts(&tx)?
    };
    Ok(Plan {
        tickets,
        unresolved,
    })
}

pub(crate) fn read_tickets(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<Vec<PlanTicket>> {
    let mut stmt = tx.prepare(concat!(
        "select i.display_value, i.title, i.priority, i.status, i.work_state, \
                i.selection_state, i.id, i.ticket_kind, ",
        pending_promotion_sql!("i"),
        ", i.effort, ",
        // Edits outside the Plan can force SQLite to create temp files
        // that a sandbox may forbid.
        non_promotion_mutation_flags_sql!("i", "mutations join plan_members using (item_id)"),
        " from plan_members p join items i on i.id = p.item_id order by i.created_seq",
    ))?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(6)?,
            PlanTicket {
                has_pending_promotion: row.get(8)?,
                mutations: MutationFlags {
                    pending: row.get(10)?,
                    failed: row.get(11)?,
                },
                ticket_kind: row.get(7)?,
                display_id: row.get(0)?,
                title: row.get(1)?,
                priority: row.get(2)?,
                effort: row.get(9)?,
                status: ItemStatus::of(row.get(3)?, row.get(4)?),
                selection: row.get(5)?,
                blockers: PlanBlockers::default(),
            },
        ))
    })?;
    let mut indices = HashMap::new();
    let mut tickets = Vec::new();
    for row in rows {
        let (id, ticket) = row?;
        indices.insert(id, tickets.len());
        tickets.push(ticket);
    }
    let mut dependencies = tx.prepare(
        "select d.blocked_id, b.display_value, \
                not exists (select 1 from plan_members where item_id = b.id) \
         from dependencies d join plan_members p on p.item_id = d.blocked_id \
         join items b on b.id = d.blocking_id where b.status <> 'done' \
         order by b.created_seq",
    )?;
    for row in dependencies.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            PlanBlockerItem {
                display_id: row.get(1)?,
                outside_plan: row.get(2)?,
            },
        ))
    })? {
        let (id, blocking_item) = row?;
        tickets[indices[&id]]
            .blockers
            .blocking_items
            .push(blocking_item);
    }
    let mut held = tx.prepare(
        "select h.container_id, h.display_value, \
                not exists (select 1 from plan_members where item_id = h.id) \
         from items h join plan_members p on p.item_id = h.container_id \
         where h.container_class = 'ticket' and h.status <> 'done' \
         order by h.created_seq",
    )?;
    for row in held.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            PlanBlockerItem {
                display_id: row.get(1)?,
                outside_plan: row.get(2)?,
            },
        ))
    })? {
        let (id, held_ticket) = row?;
        tickets[indices[&id]]
            .blockers
            .held_tickets
            .push(held_ticket);
    }
    let mut external = tx.prepare(
        "select eb.item_id, eb.reason from external_blockers eb \
         join plan_members p on p.item_id = eb.item_id \
         where eb.resolved_at is null order by eb.created_at, eb.id",
    )?;
    for row in external.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        let (id, reason) = row?;
        tickets[indices[&id]].blockers.external_reasons.push(reason);
    }
    Ok(tickets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::backend_kind::BackendKind;
    use crate::domain::backend_operation::{
        AdoptedItem, BackendItemClassification, BackendItemIdentity,
    };
    use crate::domain::lifecycle::Lifecycle;
    use crate::domain::promotion_capability::PromotionCapabilities;
    use crate::domain::ticket_kind::TicketKind;
    use crate::store::repository::{
        detach,
        next::{self, NextOptions, NextScope},
    };
    use crate::store::testing::{
        FixtureItem, FixtureRemote, TmpStore, apply_promotion_receipt, insert_alias,
        insert_dependency, insert_external_blocker, insert_fixture_item, insert_fixture_remote,
        seed_store,
    };
    use rand::SeedableRng;

    #[test]
    fn membership_follows_identity_through_promotion_detach_and_readopt() {
        let tmp = TmpStore::new("tk");
        let conn = seed_store(&tmp);
        insert_fixture_remote(&conn, FixtureRemote::default()).unwrap();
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
        insert_alias(&conn, "old-1", "stable").unwrap();
        let mut store = Store::for_test(conn);
        let results = edit_membership(
            &mut store,
            &["old-1".into(), "TK-1".into()],
            MembershipEdit::Add,
        )
        .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].display_id, "tk-1");
        let identity = BackendItemIdentity {
            backend_key: "https://github.com/o/r/issues/42".into(),
            display_id: "gh-42".into(),
        };
        apply_promotion_receipt(
            &mut store.conn,
            "stable",
            "github",
            &identity,
            "2026-05-10T00:00:00.000Z",
        )
        .unwrap();
        assert_eq!(read(&store).unwrap().tickets[0].display_id, "gh-42");
        detach::detach(&mut store, "gh-42", None, "2026-05-11T00:00:00.000Z").unwrap();
        assert_eq!(read(&store).unwrap().tickets[0].display_id, "tk-1");
        let mut rng = rand::rngs::StdRng::seed_from_u64(0);
        crate::store::sync::adopt_backend_item(
            &mut store.conn,
            BackendKind::Github,
            &mut rng,
            &AdoptedItem {
                identity,
                classification: BackendItemClassification::TicketKindOnly(TicketKind::Task),
                title: "Updated remotely".into(),
                body: String::new(),
                status: Lifecycle::Done,
            },
            &PromotionCapabilities::all(),
            "2026-05-12T00:00:00.000Z",
        )
        .unwrap();
        let members = read(&store).unwrap().tickets;
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].display_id, "gh-42");
        assert_eq!(members[0].status, ItemStatus::Done);
        assert_eq!(members[0].title, "Updated remotely");
        assert!(crate::store::sync::mutation_log_is_empty(&store.conn).unwrap());
    }

    #[test]
    fn plan_names_each_unfinished_held_ticket_and_whether_it_is_outside() {
        let tmp = TmpStore::new("tk");
        let conn = seed_store(&tmp);
        for mut item in [
            FixtureItem {
                id: "box",
                display: "tk-1",
                created_seq: 1,
                ..FixtureItem::default()
            },
            FixtureItem {
                id: "inside",
                display: "tk-2",
                container_id: Some("box"),
                container_class: ItemClass::Ticket,
                created_seq: 2,
                ..FixtureItem::default()
            },
            FixtureItem {
                id: "outside",
                display: "tk-3",
                container_id: Some("box"),
                container_class: ItemClass::Ticket,
                created_seq: 3,
                ..FixtureItem::default()
            },
            FixtureItem {
                id: "finished",
                display: "tk-4",
                status: ItemStatus::Done,
                container_id: Some("box"),
                container_class: ItemClass::Ticket,
                created_seq: 4,
                ..FixtureItem::default()
            },
        ] {
            item.title = item.id;
            insert_fixture_item(&conn, item).unwrap();
        }
        let mut store = Store::for_test(conn);
        edit_membership(
            &mut store,
            &["tk-1".into(), "tk-2".into()],
            MembershipEdit::Add,
        )
        .unwrap();

        let members = read(&store).unwrap().tickets;
        let blockers = &members[0].blockers;
        let held: Vec<_> = blockers
            .held_tickets
            .iter()
            .map(|ticket| (ticket.display_id.as_str(), ticket.outside_plan))
            .collect();
        assert_eq!(held, [("tk-2", false), ("tk-3", true)]);
        assert!(blockers.blocking_items.is_empty());
        assert_eq!(blockers.external_reasons, Vec::<String>::new());
        assert_eq!(members[0].section(), PlanSection::Waiting);
    }

    #[test]
    fn plan_priority_crosses_an_epic_only_to_included_children() {
        let tmp = TmpStore::new("tk");
        let conn = seed_store(&tmp);
        for mut item in [
            FixtureItem {
                id: "epic",
                display: "tk-1",
                created_seq: 1,
                ..FixtureItem::for_class(ItemClass::Epic)
            },
            FixtureItem {
                id: "helper",
                display: "tk-2",
                priority: Some(Priority::P3),
                created_seq: 2,
                ..FixtureItem::default()
            },
            FixtureItem {
                id: "other",
                display: "tk-3",
                priority: Some(Priority::P2),
                created_seq: 3,
                ..FixtureItem::default()
            },
            FixtureItem {
                id: "inside",
                display: "tk-4",
                priority: Some(Priority::P1),
                container_id: Some("epic"),
                created_seq: 4,
                ..FixtureItem::default()
            },
            FixtureItem {
                id: "outside",
                display: "tk-5",
                priority: Some(Priority::P0),
                container_id: Some("epic"),
                created_seq: 5,
                ..FixtureItem::default()
            },
        ] {
            item.title = item.id;
            insert_fixture_item(&conn, item).unwrap();
        }
        insert_dependency(&conn, "helper", "epic").unwrap();
        insert_external_blocker(&conn, "external", "inside", None).unwrap();
        let mut store = Store::for_test(conn);
        edit_membership(
            &mut store,
            &["tk-2".into(), "tk-3".into(), "tk-4".into()],
            MembershipEdit::Add,
        )
        .unwrap();
        let selected = next::next_ready_ticket(
            &store,
            NextOptions {
                scope: NextScope::Plan(None),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.display_id, "tk-2");
        assert_eq!(selected.rationale.unwrap().contributor_display_id, "tk-4");
        edit_membership(&mut store, &["tk-4".into()], MembershipEdit::Remove).unwrap();
        let selected = next::next_ready_ticket(
            &store,
            NextOptions {
                scope: NextScope::Plan(None),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.display_id, "tk-3");
    }
}
