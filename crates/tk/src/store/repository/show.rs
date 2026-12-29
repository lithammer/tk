//! `tk show` full-item read with parent / children / blocker sub-sections.
//!
//! Composed from one item row plus narrow sub-queries for parent, children
//! (the Tickets it holds), `BLOCKED BY`, `BLOCKING`, unresolved External
//! Blockers, Former Backend Identities, and every Mutation Log entry targeting
//! the item. The Repository Store owns the SQL; the command-side renderer owns
//! the tree-block layout and styled output.

use jiff::Timestamp;
use rusqlite::{OptionalExtension, params};

use crate::domain::backend_kind::BackendKind;
use crate::domain::effort::Effort;
use crate::domain::item_class::ItemClass;
use crate::domain::mutation_state::MutationState;
use crate::domain::mutation_type::MutationType;
use crate::domain::priority::Priority;
use crate::domain::selection_state::SelectionState;
use crate::domain::status::ItemStatus;
use crate::domain::ticket_kind::TicketKind;
use crate::store::read_timestamp;

use super::{Store, resolve_item_ref};

/// Compact summary of a related item shown in the `tk show` sub-sections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSummary {
    /// Pending Promotion Binding of this related Item (ADR-0041).
    pub has_pending_promotion: bool,
    pub display_id: String,
    pub title: String,
    pub item_class: ItemClass,
    pub status: ItemStatus,
    pub priority: Option<Priority>,
    pub effort: Option<Effort>,
}

/// One unresolved External Blocker rendered in `tk show`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalBlockerSummary {
    pub id: String,
    pub reason: String,
}

/// One Mutation Log entry targeting the Item rendered in `tk show`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ItemMutation {
    pub sequence: i64,
    pub state: MutationState,
    pub mutation_type: MutationType,
}

/// One inactive Former Backend Identity kept after Detach (ADR-0047).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormerBackendIdentity {
    pub backend_kind: BackendKind,
    pub backend_key: String,
}

/// Everything `tk show` renders for one Ticket or Epic: its current state,
/// its relationships, and the Mutation Log entries targeting it. The store
/// keeps current state and the Mutation Log as separate concerns; this view
/// model is where one command joins them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemDetail {
    /// Pending Promotion Binding, derived with this Item row (ADR-0041).
    pub has_pending_promotion: bool,
    pub display_id: String,
    pub item_class: ItemClass,
    pub ticket_kind: Option<TicketKind>,
    pub priority: Option<Priority>,
    pub effort: Option<Effort>,
    /// Selection State (ADR-0027). `Some` for Tickets, `None` for Epics — the
    /// column CHECK keeps Selection State Ticket-only.
    pub selection_state: Option<SelectionState>,
    pub title: String,
    pub body: String,
    /// Optional Closing Reason (ADR-0023). Present only on `done` items; the
    /// column CHECK keeps it non-null unless `status = 'done'`.
    pub closing_reason: Option<String>,
    pub status: ItemStatus,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    pub parent: Option<ItemSummary>,
    pub children: Vec<ItemSummary>,
    pub blocked_by: Vec<ItemSummary>,
    pub blocking: Vec<ItemSummary>,
    pub external_blockers: Vec<ExternalBlockerSummary>,
    /// Inactive canonical Backend identities, most recently detached first.
    pub former_backend_identities: Vec<FormerBackendIdentity>,
    /// Every Mutation Log entry targeting this Item, in `sequence` order.
    ///
    /// Unlike the other sub-reads this one filters by nothing: no Origin
    /// restriction, no Mutation Type restriction, `applied` rows included.
    /// The store answers truthfully and rendering decides what to show, so
    /// filtering `applied` here would make the renderer's `Applied` arm dead
    /// code. And where the list-row markers exclude Promotions to keep one
    /// glyph from carrying two meanings, `tk show` is a deliberate
    /// single-Item read: a Pending Promotion's own Promotion Mutation is what
    /// the reader came for, and `state` plus `mutation_type` tell it apart
    /// from an ordinary Mutation.
    pub mutations: Vec<ItemMutation>,
}

/// Read an item's detail from one Store snapshot. Returns `Ok(None)` when
/// the supplied Display ID or Alias does not resolve.
pub fn show_item(store: &Store, display_arg: &str) -> Result<Option<ItemDetail>, rusqlite::Error> {
    let tx = store.conn.unchecked_transaction()?;
    let Some(reference) = resolve_item_ref(&tx, display_arg)? else {
        return Ok(None);
    };

    let row = tx
        .query_row(
            concat!(
                "select display_value, item_class, ticket_kind, priority, selection_state, title, \
                    body, closing_reason, status, created_at, updated_at, container_id, \
                    work_state, ",
                pending_promotion_sql!("items"),
                ", effort \
               from items where id = ?1"
            ),
            params![&reference.id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, ItemClass>(1)?,
                    r.get::<_, Option<TicketKind>>(2)?,
                    r.get::<_, Option<Priority>>(3)?,
                    r.get::<_, Option<SelectionState>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    // Item Status is derived, not stored (ADR-0043).
                    ItemStatus::of(r.get(8)?, r.get(12)?),
                    read_timestamp(r, 9)?,
                    read_timestamp(r, 10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, bool>(13)?,
                    r.get::<_, Option<Effort>>(14)?,
                ))
            },
        )
        .optional()?;
    let Some((
        display_id,
        item_class,
        ticket_kind,
        priority,
        selection_state,
        title,
        body,
        closing_reason,
        status,
        created_at,
        updated_at,
        container_id,
        has_pending_promotion,
        effort,
    )) = row
    else {
        return Ok(None);
    };

    let parent = container_id
        .as_deref()
        .map(|cid| read_item_summary_by_id(&tx, cid))
        .transpose()?
        .flatten();

    let children = read_children(&tx, &reference.id)?;
    let blocked_by = read_blocked_by(&tx, &reference.id)?;
    let blocking = read_blocking(&tx, &reference.id)?;
    let external_blockers = read_external_blockers(&tx, &reference.id)?;
    let former_backend_identities = read_former_backend_identities(&tx, &reference.id)?;
    let mutations = read_mutations(&tx, &reference.id)?;

    Ok(Some(ItemDetail {
        has_pending_promotion,
        display_id,
        item_class,
        ticket_kind,
        priority,
        effort,
        selection_state,
        title,
        body,
        closing_reason,
        status,
        created_at,
        updated_at,
        parent,
        children,
        blocked_by,
        blocking,
        external_blockers,
        former_backend_identities,
        mutations,
    }))
}

fn read_former_backend_identities(
    conn: &rusqlite::Connection,
    item_id: &str,
) -> Result<Vec<FormerBackendIdentity>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "select f.backend_kind, f.backend_key \
           from former_backend_identities f \
          where f.item_id = ?1 \
            and not exists ( \
                select 1 from items i \
                 where i.id = f.item_id \
                   and i.backend_kind = f.backend_kind \
                   and i.backend_key = f.backend_key \
            ) \
          order by f.detached_seq desc",
    )?;
    stmt.query_map(params![item_id], |row| {
        Ok(FormerBackendIdentity {
            backend_kind: row.get(0)?,
            backend_key: row.get(1)?,
        })
    })?
    .collect()
}

fn read_item_summary_by_id(
    conn: &rusqlite::Connection,
    id: &str,
) -> Result<Option<ItemSummary>, rusqlite::Error> {
    conn.query_row(
        concat!(
            "select display_value, title, item_class, status, priority, work_state, ",
            pending_promotion_sql!("items"),
            ", effort \
           from items where id = ?1"
        ),
        params![id],
        item_summary_from_row,
    )
    .optional()
}

fn read_children(
    conn: &rusqlite::Connection,
    parent_id: &str,
) -> Result<Vec<ItemSummary>, rusqlite::Error> {
    let mut stmt = conn.prepare(concat!(
        "select display_value, title, item_class, status, priority, work_state, ",
        pending_promotion_sql!("items"),
        ", effort \
           from items \
          where container_id = ?1 \
          order by created_seq asc"
    ))?;
    stmt.query_map(params![parent_id], item_summary_from_row)?
        .collect()
}

fn read_blocked_by(
    conn: &rusqlite::Connection,
    item_id: &str,
) -> Result<Vec<ItemSummary>, rusqlite::Error> {
    let mut stmt = conn.prepare(concat!(
        "select i.display_value, i.title, i.item_class, i.status, i.priority, i.work_state, ",
        pending_promotion_sql!("i"),
        ", i.effort \
           from dependencies d \
           join items i on i.id = d.blocking_id \
          where d.blocked_id = ?1 \
            and i.status <> 'done' \
          order by i.created_seq asc"
    ))?;
    stmt.query_map(params![item_id], item_summary_from_row)?
        .collect()
}

fn read_blocking(
    conn: &rusqlite::Connection,
    item_id: &str,
) -> Result<Vec<ItemSummary>, rusqlite::Error> {
    let mut stmt = conn.prepare(concat!(
        "select i.display_value, i.title, i.item_class, i.status, i.priority, i.work_state, ",
        pending_promotion_sql!("i"),
        ", i.effort \
           from dependencies d \
           join items i on i.id = d.blocked_id \
          where d.blocking_id = ?1 \
            and i.status <> 'done' \
          order by i.created_seq asc"
    ))?;
    stmt.query_map(params![item_id], item_summary_from_row)?
        .collect()
}

fn read_external_blockers(
    conn: &rusqlite::Connection,
    item_id: &str,
) -> Result<Vec<ExternalBlockerSummary>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "select id, reason \
           from external_blockers \
          where item_id = ?1 \
            and resolved_at is null \
          order by created_at, id",
    )?;
    stmt.query_map(params![item_id], |row| {
        Ok(ExternalBlockerSummary {
            id: row.get(0)?,
            reason: row.get(1)?,
        })
    })?
    .collect()
}

fn read_mutations(
    conn: &rusqlite::Connection,
    item_id: &str,
) -> Result<Vec<ItemMutation>, rusqlite::Error> {
    let mut stmt = conn.prepare(
        "select sequence, state, mutation_type \
           from mutations \
          where item_id = ?1 \
          order by sequence asc",
    )?;
    stmt.query_map(params![item_id], |row| {
        Ok(ItemMutation {
            sequence: row.get(0)?,
            state: row.get(1)?,
            mutation_type: row.get(2)?,
        })
    })?
    .collect()
}

/// Shared by the parent, children, `BLOCKED BY`, and `BLOCKING` sub-reads, so
/// all four select the same column list — Item Status is derived from the
/// Lifecycle at column 3 and the Work State at column 5 (ADR-0043), and
/// Effort follows the Pending Promotion flag at column 7.
fn item_summary_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ItemSummary> {
    Ok(ItemSummary {
        has_pending_promotion: row.get(6)?,
        display_id: row.get(0)?,
        title: row.get(1)?,
        item_class: row.get(2)?,
        status: ItemStatus::of(row.get(3)?, row.get(5)?),
        priority: row.get(4)?,
        effort: row.get(7)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FakeClock;
    use crate::store::migrations;
    use crate::store::repository::update::{FieldEdit, UpdateRequest, update_item};
    use crate::store::testing::{
        FixtureItem, FixtureMutation, insert_dependency, insert_external_blocker,
        insert_fixture_item, insert_fixture_mutation, seed_mutation,
    };
    use rusqlite::Connection;
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    fn open_seeded() -> Store {
        let mut conn = Connection::open_in_memory().expect("open :memory:");
        conn.execute_batch("pragma foreign_keys = on").unwrap();
        migrations::apply_all(&mut conn, "2026-05-09T00:00:00.000Z").unwrap();
        Store::for_test(conn)
    }

    fn seed_ticket(store: &Store, id: &str, display: &str, title: &str, created_seq: i64) {
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id,
                display,
                title,
                created_seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    fn seed_epic(store: &Store, id: &str, display: &str, created_seq: i64) {
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id,
                display,
                title: "Epic",
                created_seq,
                ..FixtureItem::for_class(ItemClass::Epic)
            },
        )
        .unwrap();
    }

    #[test]
    fn missing_display_id_returns_none() {
        let store = open_seeded();
        assert!(show_item(&store, "nope").unwrap().is_none());
    }

    #[test]
    fn ticket_detail_includes_kind_and_priority() {
        let store = open_seeded();
        seed_ticket(&store, "t1", "tk-1", "Ship it", 1);
        let item = show_item(&store, "tk-1").unwrap().unwrap();
        assert_eq!(item.display_id, "tk-1");
        assert_eq!(item.item_class, ItemClass::Ticket);
        assert_eq!(item.ticket_kind, Some(TicketKind::Task));
        assert_eq!(item.priority, Some(Priority::P2));
        assert_eq!(item.selection_state, Some(SelectionState::Accepted));
        assert_eq!(item.status, ItemStatus::Open);
        assert!(item.parent.is_none());
        assert_eq!(item.children, []);
        assert_eq!(item.blocked_by, []);
        assert_eq!(item.blocking, []);
        assert_eq!(item.external_blockers, []);
    }

    #[test]
    fn epic_detail_lists_children_in_creation_order() {
        let store = open_seeded();
        seed_epic(&store, "epic", "tk-1", 1);
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id: "child-a",
                display: "tk-2",
                title: "A",
                container_id: Some("epic"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id: "child-b",
                display: "tk-3",
                title: "B",
                container_id: Some("epic"),
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();

        let epic = show_item(&store, "tk-1").unwrap().unwrap();
        assert_eq!(epic.item_class, ItemClass::Epic);
        // Epics stay outside Selection State (ADR-0027).
        assert!(epic.selection_state.is_none());
        assert_eq!(
            epic.children
                .iter()
                .map(|c| c.display_id.as_str())
                .collect::<Vec<_>>(),
            vec!["tk-2", "tk-3"]
        );
    }

    #[test]
    fn child_priority_agrees_across_sections_during_an_update() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tk.db");
        let mut conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "wal").unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        migrations::apply_all(&mut conn, "2026-05-09T00:00:00.000Z").unwrap();
        let store = Store::for_test(conn);
        seed_epic(&store, "epic", "tk-1", 1);
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id: "child",
                display: "tk-2",
                title: "Child",
                priority: Some(Priority::P3),
                container_id: Some("epic"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&store.conn, "child", "epic").unwrap();

        let mut writer = Some(Store::for_test(Connection::open(&path).unwrap()));
        // SQLite prepares the Dependency query after Show reads the children.
        store.conn.authorizer(Some(move |context: AuthContext<'_>| {
            if matches!(
                context.action,
                AuthAction::Read {
                    table_name: "dependencies",
                    ..
                }
            ) && let Some(mut writer) = writer.take()
            {
                update_item(
                    &mut writer,
                    &FakeClock::new(1_900_000_000_000),
                    UpdateRequest {
                        id: "child",
                        priority: FieldEdit::Set(Priority::P1),
                        ..UpdateRequest::default()
                    },
                )
                .expect("commit the Priority change during Show");
            }
            Authorization::Allow
        }));

        let detail = show_item(&store, "tk-1").unwrap().unwrap();
        assert_eq!(
            detail.children[0].priority, detail.blocked_by[0].priority,
            "Show must report the same Priority for the child and blocker"
        );
        let next = show_item(&store, "tk-1").unwrap().unwrap();
        assert_eq!(
            next.children[0].priority,
            Some(Priority::P1),
            "the Priority change must be visible in the next Show"
        );
    }

    #[test]
    fn child_detail_carries_parent_summary() {
        let store = open_seeded();
        seed_epic(&store, "epic", "tk-1", 1);
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id: "child",
                display: "tk-2",
                title: "Child",
                container_id: Some("epic"),
                created_seq: 2,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let child = show_item(&store, "tk-2").unwrap().unwrap();
        let parent = child.parent.expect("parent expected");
        assert_eq!(parent.display_id, "tk-1");
        assert_eq!(parent.item_class, ItemClass::Epic);
    }

    #[test]
    fn blocked_by_and_blocking_exclude_done_dependencies() {
        let store = open_seeded();
        seed_ticket(&store, "t", "tk-1", "Subject", 1);
        seed_ticket(&store, "blocker-open", "tk-2", "Open blocker", 2);
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id: "blocker-done",
                display: "tk-3",
                title: "Done blocker",
                status: ItemStatus::Done,
                created_seq: 3,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&store.conn, "blocker-open", "t").unwrap();
        insert_dependency(&store.conn, "blocker-done", "t").unwrap();

        seed_ticket(&store, "blocked-open", "tk-4", "Open blocked", 4);
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id: "blocked-done",
                display: "tk-5",
                title: "Done blocked",
                status: ItemStatus::Done,
                created_seq: 5,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_dependency(&store.conn, "t", "blocked-open").unwrap();
        insert_dependency(&store.conn, "t", "blocked-done").unwrap();

        let detail = show_item(&store, "tk-1").unwrap().unwrap();
        let blocked_by_ids: Vec<&str> = detail
            .blocked_by
            .iter()
            .map(|s| s.display_id.as_str())
            .collect();
        assert_eq!(blocked_by_ids, vec!["tk-2"]);
        let blocking_ids: Vec<&str> = detail
            .blocking
            .iter()
            .map(|s| s.display_id.as_str())
            .collect();
        assert_eq!(blocking_ids, vec!["tk-4"]);
    }

    #[test]
    fn resolves_via_alias_to_the_canonical_display_id() {
        let store = open_seeded();
        seed_ticket(&store, "t", "tk-1", "Subject", 1);
        crate::store::testing::insert_alias(&store.conn, "subject", "t").unwrap();
        let detail = show_item(&store, "subject").unwrap().unwrap();
        assert_eq!(detail.display_id, "tk-1");
        assert_eq!(detail.title, "Subject");
    }

    #[test]
    fn external_blockers_show_only_unresolved() {
        let store = open_seeded();
        seed_ticket(&store, "t", "tk-1", "Subject", 1);
        insert_external_blocker(&store.conn, "eb-unresolved", "t", None).unwrap();
        insert_external_blocker(
            &store.conn,
            "eb-resolved",
            "t",
            Some("2026-05-10T00:00:00.000Z"),
        )
        .unwrap();
        let detail = show_item(&store, "tk-1").unwrap().unwrap();
        let reasons: Vec<&str> = detail
            .external_blockers
            .iter()
            .map(|eb| eb.reason.as_str())
            .collect();
        assert_eq!(reasons, vec!["fixture blocker"]);
    }

    #[test]
    fn item_history_skips_other_items_mutations() {
        let store = open_seeded();
        seed_ticket(&store, "other", "tk-1", "Other", 1);
        seed_ticket(&store, "target", "tk-2", "Target", 2);
        for sequence in 1..=513 {
            let item = if sequence == 513 { "target" } else { "other" };
            seed_mutation(
                &store.conn,
                sequence,
                MutationState::Applied,
                FixtureMutation::new(MutationType::UpdateTicket, item),
            );
        }

        // A scan would exhaust the budget on the other Item's 512 rows.
        store.conn.progress_handler(512, Some(|| true));
        let history = read_mutations(&store.conn, "target")
            .expect("if SQLite interrupted the read, check the index on mutations(item_id)");
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].sequence, 513);
    }

    #[test]
    fn mutations_are_ordered_by_sequence_not_insertion_order() {
        // Inserted 5, 1, 3 — a failure means the read dropped its `order by`
        // and is handing the renderer rows in physical order.
        let store = open_seeded();
        seed_ticket(&store, "t", "tk-1", "Subject", 1);
        for sequence in [5, 1, 3] {
            insert_fixture_mutation(
                &store.conn,
                FixtureMutation {
                    sequence,
                    ..FixtureMutation::new(MutationType::UpdateTicket, "t")
                },
            )
            .unwrap();
        }

        let detail = show_item(&store, "tk-1").unwrap().unwrap();
        let sequences: Vec<i64> = detail.mutations.iter().map(|m| m.sequence).collect();
        assert_eq!(sequences, vec![1, 3, 5]);
    }

    #[test]
    fn applied_mutations_come_back_from_the_read() {
        // The read filters by nothing (see ItemDetail::mutations' doc
        // comment): rendering, not the store, drops `applied` rows. A
        // filtered store here would make the renderer's `Applied` match arm
        // unreachable dead code instead of a reachable no-op.
        let store = open_seeded();
        seed_ticket(&store, "t", "tk-1", "Subject", 1);
        insert_fixture_mutation(
            &store.conn,
            FixtureMutation {
                sequence: 1,
                state: MutationState::Applied,
                ..FixtureMutation::new(MutationType::UpdateTicket, "t")
            },
        )
        .unwrap();

        let detail = show_item(&store, "tk-1").unwrap().unwrap();
        assert_eq!(detail.mutations.len(), 1);
        assert_eq!(detail.mutations[0].state, MutationState::Applied);
    }

    #[test]
    fn a_pending_promotions_own_mutation_is_returned() {
        // Unlike the list-row markers, this read is not restricted by
        // Mutation Type: a Local Item under a Pending Promotion should see
        // its own promote_ticket Mutation in `tk show`.
        let store = open_seeded();
        seed_ticket(&store, "t", "tk-1", "Subject", 1);
        insert_fixture_mutation(
            &store.conn,
            FixtureMutation {
                sequence: 1,
                state: MutationState::Pending,
                ..FixtureMutation::new(MutationType::PromoteTicket, "t")
            },
        )
        .unwrap();

        let detail = show_item(&store, "tk-1").unwrap().unwrap();
        assert_eq!(detail.mutations.len(), 1);
        assert_eq!(
            detail.mutations[0].mutation_type,
            MutationType::PromoteTicket
        );
    }
}
