//! `tk next` ready-Ticket selection with Effective Priority (ADR-0015).
//!
//! A ready Ticket is one whose Item Status is `open` — an open Lifecycle and
//! an idle Work State (ADR-0043), so work already under way is never offered
//! again — with no unresolved Dependencies, no unresolved External Blockers,
//! and every Ticket it holds `done` (ADR-0055). Each ready candidate's
//! *Effective Priority* is the lowest Priority reachable through unresolved
//! Dependency edges, an Epic's Containment edges, or a Ticket Container it is
//! held by, bounded by Scope and Plan membership (ADR-0050).
//! Selection sorts by `(effective_priority, own_priority, effort, created_seq)` so a ticket inherits
//! urgency from work that transitively waits on it, and smaller work wins among
//! equally important candidates (ADR-0015).
//!
//! The Repository Store owns readiness, scope interpretation, Effective
//! Priority computation, and creation-order tie breaks. The command
//! renderer owns the compact stdout row and the optional stderr
//! rationale, so the typed [`NextTicket`] carries the Display ID, the
//! title, and an optional [`Rationale`].

use rusqlite::{OptionalExtension, params};

use crate::domain::priority::Priority;

use super::Store;

/// One ready Ticket selected by [`next_ready_ticket`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextTicket {
    /// Pending Promotion Binding, derived with this Item row (ADR-0041).
    pub has_pending_promotion: bool,
    pub display_id: String,
    pub title: String,
    /// Populated only when Effective Priority < own Priority — i.e. the
    /// urgency was inherited from a Blocked Item rather than the candidate
    /// itself.
    pub rationale: Option<Rationale>,
}

/// Selection rationale. Rendered on stderr (ADR-0015) so `id="$(tk next)"`
/// scripting stays uncluttered on stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rationale {
    pub effective_priority: Priority,
    pub blocked_display_id: String,
}

/// Scope input for ready-Ticket selection.
#[derive(Debug, Clone)]
pub enum NextScope<'a> {
    /// No Scope; consider every ready Ticket in the store.
    None,
    /// Restrict selection to a resolved Container and every Ticket it holds,
    /// directly or through a Ticket it holds, carrying the stable `items.id`.
    /// The command layer resolves the `<epic-id>` argument / `TK_SCOPE` and
    /// rejects a Ticket that holds none before reaching here, so the store
    /// trusts the value is a Container (ADR-0022, ADR-0055).
    Container(&'a str),
    /// Plan membership, optionally intersected with a resolved Container Scope.
    Plan(Option<&'a str>),
}

/// Read options for ready-Ticket selection.
#[derive(Debug, Clone)]
pub struct NextOptions<'a> {
    pub scope: NextScope<'a>,
}

impl Default for NextOptions<'_> {
    fn default() -> Self {
        Self {
            scope: NextScope::None,
        }
    }
}

/// Why [`next_ready_ticket`] returned no Ticket. A successful query returns
/// `Ok(Some(NextTicket))` when something is ready and `Ok(None)` when nothing
/// is — `tk next` maps the empty case to exit 1, but it is a normal result,
/// not a failure, so it rides the `Ok(None)` channel. Scope resolution lives
/// in the command layer, so the only error the store raises is a SQLite fault.
#[derive(Debug, thiserror::Error)]
pub enum NextError {
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
}

/// Keep only `(start_id, node_id)` in `reachable`. UNION must see the same
/// pair on each visit to stop cycles through Dependencies and Containment.
///
/// SQL ordering already guarantees `eff.ep <= ann.priority`, so a
/// difference between the two Priority columns means Effective
/// Priority came from a Blocked Item and a rationale is owed. The
/// contributor sub-SELECT picks the lowest-`created_seq` Ticket carrying
/// that Priority to ensure a deterministic rationale row.
///
/// Unset Priority ranks as P2 only in this query; stored values stay unset.
/// The Effort rank sorts an unset Effort with `medium`, so setting one moves a
/// Ticket only in the direction it names (ADR-0015).
///
/// `selected` keeps Epics that carry Dependency paths to Plan members, even
/// though Epics cannot be members. Readiness still checks blockers outside
/// this boundary (ADR-0050).
const NEXT_READY_TICKET_SQL: &str = concat!(
    "with recursive ",
    scoped_ids_sql!("?2"),
    ", \
  selected as ( \
      select i.* from items i \
       where (?1 = 'all' or i.id in (select id from scoped)) \
         and (not ?3 \
              or exists (select 1 from plan_members p where p.item_id = i.id) \
              or (i.item_class = 'epic' and exists ( \
                  select 1 from items child \
                  join plan_members p on p.item_id = child.id \
                  where child.container_id = i.id \
                    and (?1 = 'all' or child.container_id = ?2) \
              ))) \
  ), \
  annotated as ( \
      select i.id, i.display_value, i.item_class, coalesce(i.priority, 'P2') as priority, i.status, \
             i.work_state, i.selection_state, i.container_id, i.created_seq, \
             i.title, i.origin, i.effort, \
             exists ( \
                 select 1 \
                   from dependencies d \
                   join items blocking on blocking.id = d.blocking_id \
                  where d.blocked_id = i.id \
                    and blocking.status <> 'done' \
             ) as has_unresolved_dependency, \
             ",
    has_unfinished_held_ticket_sql!("i"),
    " as has_unfinished_held_ticket, \
             exists ( \
                 select 1 \
                   from external_blockers eb \
                  where eb.item_id = i.id \
                    and eb.resolved_at is null \
             ) as has_unresolved_external_blocker \
        from selected i \
  ), \
  prop_edge(src, dst) as ( \
      select d.blocking_id, d.blocked_id \
        from dependencies d \
        join selected b on b.id = d.blocked_id \
       where b.status <> 'done' \
      union all \
      select i.container_id, i.id \
        from selected i \
       where i.container_class = 'epic' \
         and i.item_class = 'ticket' \
         and i.status <> 'done' \
      union all \
      select held.id, c.id \
        from selected c \
        join items held on held.container_id = c.id \
       where held.container_class = 'ticket' \
         and c.status <> 'done' \
  ), \
  reachable(start_id, node_id) as ( \
      select id, id \
        from selected \
       where item_class = 'ticket' \
         and status = 'open' \
         and work_state = 'idle' \
      union \
      select r.start_id, e.dst \
        from reachable r \
        join prop_edge e on e.src = r.node_id \
  ), \
  eff(start_id, ep) as ( \
      select r.start_id, min(coalesce(i.priority, 'P2')) \
        from reachable r \
        join items i on i.id = r.node_id \
       where i.item_class = 'ticket' \
         and i.status <> 'done' \
         and i.selection_state = 'accepted' \
       group by r.start_id \
  ) \
select ann.display_value, ann.priority, eff.ep, \
       ( \
           select contributor.display_value \
             from reachable r2 \
             join items contributor on contributor.id = r2.node_id \
            where r2.start_id = ann.id \
              and contributor.item_class = 'ticket' \
              and contributor.status <> 'done' \
              and contributor.selection_state = 'accepted' \
              and coalesce(contributor.priority, 'P2') = eff.ep \
              and r2.node_id <> ann.id \
            order by contributor.created_seq asc \
            limit 1 \
       ) as contributor_display, \
       ann.title, ",
    pending_promotion_sql!("ann"),
    " \
  from annotated ann \
  join eff on eff.start_id = ann.id \
 where ann.item_class = 'ticket' \
   and ann.status = 'open' \
   and ann.work_state = 'idle' \
   and ann.selection_state = 'accepted' \
   and not ann.has_unresolved_dependency \
   and not ann.has_unfinished_held_ticket \
   and not ann.has_unresolved_external_blocker \
 order by eff.ep asc, ann.priority asc, \
          case ann.effort when 'low' then 0 when 'high' then 2 else 1 end asc, \
          ann.created_seq asc \
 limit 1"
);

/// Select the next ready Ticket from current Repository Store state.
pub fn next_ready_ticket(
    store: &Store,
    options: NextOptions<'_>,
) -> Result<Option<NextTicket>, NextError> {
    let (scope_mode, scope_id, plan) = match options.scope {
        NextScope::None => ("all", "", false),
        NextScope::Container(id) => ("container", id, false),
        NextScope::Plan(None) => ("all", "", true),
        NextScope::Plan(Some(id)) => ("container", id, true),
    };

    store
        .conn
        .query_row(
            NEXT_READY_TICKET_SQL,
            params![scope_mode, scope_id, plan],
            |row| {
                let display_id: String = row.get(0)?;
                let own_priority: Priority = row.get(1)?;
                let effective_priority: Priority = row.get(2)?;
                let contributor: Option<String> = row.get(3)?;
                let title: String = row.get(4)?;
                Ok(NextTicket {
                    has_pending_promotion: row.get(5)?,
                    display_id,
                    title,
                    rationale: build_rationale(own_priority, effective_priority, contributor),
                })
            },
        )
        .optional()
        .map_err(NextError::Storage)
}

fn build_rationale(
    own_priority: Priority,
    effective_priority: Priority,
    contributor: Option<String>,
) -> Option<Rationale> {
    if own_priority == effective_priority {
        return None;
    }
    // SQL ordering proved EP < own Priority, but the contributor SELECT
    // yields SQL NULL when the lowest EP comes from the candidate itself
    // — in which case there's no foreign rationale to render.
    let blocked_display_id = contributor?;
    Some(Rationale {
        effective_priority,
        blocked_display_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;
    use crate::store::testing::{FixtureItem, insert_dependency, insert_fixture_item};
    use rusqlite::Connection;

    fn open_seeded() -> Store {
        let mut conn = Connection::open_in_memory().expect("open :memory:");
        conn.execute_batch("pragma foreign_keys = on").unwrap();
        migrations::apply_all(&mut conn, "2026-05-09T00:00:00.000Z").unwrap();
        Store::for_test(conn)
    }

    fn seed(store: &Store, id: &str, display: &str, priority: &str, created_seq: i64) {
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id,
                display,
                title: id,
                priority: Some(priority),
                created_seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn returns_no_ready_ticket_for_empty_store() {
        let store = open_seeded();
        assert_eq!(
            next_ready_ticket(&store, NextOptions::default()).unwrap(),
            None
        );
    }

    #[test]
    fn picks_highest_priority_first() {
        let store = open_seeded();
        seed(&store, "low", "tk-1", "P3", 1);
        seed(&store, "high", "tk-2", "P0", 2);
        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-2");
    }

    #[test]
    fn selected_ticket_carries_its_title() {
        let store = open_seeded();
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id: "ready",
                display: "tk-1",
                title: "Design comments schema, storage, and CLI boundaries",
                priority: Some("P2"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(
            ticket.title,
            "Design comments schema, storage, and CLI boundaries"
        );
    }

    #[test]
    fn breaks_priority_ties_by_creation_order() {
        let store = open_seeded();
        seed(&store, "second", "tk-1", "P1", 2);
        seed(&store, "first", "tk-2", "P1", 1);
        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-2");
    }

    #[test]
    fn skips_tickets_with_unresolved_dependencies() {
        // The blocked P0 would win if readiness ignored its Dependency.
        let store = open_seeded();
        seed(&store, "blocked", "tk-1", "P0", 1);
        seed(&store, "ready", "tk-2", "P2", 2);
        seed_epic(&store, "blocker", "tk-3", 3);
        insert_dependency(&store.conn, "blocker", "blocked").unwrap();

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-2");
    }

    #[test]
    fn effective_priority_promotes_a_ticket_when_a_blocked_one_outranks_it() {
        let store = open_seeded();
        // blocked has high priority, can't be picked, but its blocker
        // inherits the higher priority via Effective Priority.
        seed(&store, "blocker", "tk-1", "P3", 1);
        seed(&store, "blocked-high", "tk-2", "P0", 2);
        insert_dependency(&store.conn, "blocker", "blocked-high").unwrap();
        seed(&store, "ready", "tk-3", "P1", 3);

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        // Effective Priority of `blocker` is P0 (inherited via `blocked-high`),
        // so it sorts ahead of `ready` (P1, own = effective).
        assert_eq!(ticket.display_id, "tk-1");
        let rationale = ticket.rationale.expect("rationale required");
        assert_eq!(rationale.effective_priority, Priority::P0);
        assert_eq!(rationale.blocked_display_id, "tk-2");
    }

    fn set_effort(store: &Store, id: &str, effort: &str) {
        store
            .conn
            .execute(
                "update items set effort = ?1 where id = ?2",
                params![effort, id],
            )
            .unwrap();
    }

    /// Every pick `tk next` makes, in order, starting each one so the next
    /// call moves on.
    fn selection_order(store: &Store) -> Vec<String> {
        let mut order = Vec::new();
        while let Some(ticket) = next_ready_ticket(store, NextOptions::default()).unwrap() {
            store
                .conn
                .execute(
                    "update items set work_state = 'active' where display_value = ?1",
                    params![ticket.display_id],
                )
                .unwrap();
            order.push(ticket.display_id);
        }
        order
    }

    #[test]
    fn unset_effort_ties_with_medium_between_low_and_high() {
        // If unset sorted first, tk-3 would lead; if last, it would trail
        // tk-1; if between low and medium, it would pass tk-2 (ADR-0015).
        let store = open_seeded();
        for (id, display, seq, effort) in [
            ("big", "tk-1", 1, Some("high")),
            ("mid", "tk-2", 2, Some("medium")),
            ("unset", "tk-3", 3, None),
            ("small", "tk-4", 4, Some("low")),
            ("unset2", "tk-5", 5, None),
        ] {
            seed(&store, id, display, "P2", seq);
            if let Some(effort) = effort {
                set_effort(&store, id, effort);
            }
        }
        assert_eq!(
            selection_order(&store),
            ["tk-4", "tk-2", "tk-3", "tk-5", "tk-1"]
        );
    }

    #[test]
    fn effort_reorders_only_within_a_priority() {
        // Newer small work overtakes older large work of the same Priority,
        // and the large Ticket waits for as long as that continues; raising
        // its Priority is the remedy, which Effort never overrides.
        let store = open_seeded();
        seed(&store, "big", "tk-1", "P2", 1);
        set_effort(&store, "big", "high");
        seed(&store, "small", "tk-2", "P2", 2);
        set_effort(&store, "small", "low");
        seed(&store, "urgent-big", "tk-3", "P1", 3);
        set_effort(&store, "urgent-big", "high");
        assert_eq!(selection_order(&store), ["tk-3", "tk-2", "tk-1"]);
    }

    #[test]
    fn effort_ranks_by_the_candidates_own_value_not_what_it_blocks() {
        // Both blockers inherit P0 from tk-3. Were Effort carried along the
        // chain like Priority, both would read as low and tk-1 would win on
        // creation order; a low-Effort P2 still loses to inherited P0.
        let store = open_seeded();
        seed(&store, "blocker-big", "tk-1", "P3", 1);
        set_effort(&store, "blocker-big", "high");
        seed(&store, "blocker", "tk-2", "P3", 2);
        seed(&store, "blocked", "tk-3", "P0", 3);
        set_effort(&store, "blocked", "low");
        insert_dependency(&store.conn, "blocker-big", "blocked").unwrap();
        insert_dependency(&store.conn, "blocker", "blocked").unwrap();
        seed(&store, "small", "tk-4", "P2", 4);
        set_effort(&store, "small", "low");

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-2");
        assert_eq!(
            ticket.rationale.expect("inherited P0").effective_priority,
            Priority::P0
        );
    }

    fn seed_epic(store: &Store, id: &str, display: &str, created_seq: i64) {
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id,
                display,
                item_class: "epic",
                ticket_kind: None,
                priority: None,
                title: id,
                created_seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    fn seed_child(
        store: &Store,
        id: &str,
        display: &str,
        priority: &str,
        epic: &str,
        created_seq: i64,
    ) {
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id,
                display,
                title: id,
                priority: Some(priority),
                container_id: Some(epic),
                created_seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn epic_scope_only_considers_that_epics_children() {
        let store = open_seeded();
        seed_epic(&store, "epic", "tk-1", 1);
        seed_child(&store, "child", "tk-2", "P3", "epic", 2);
        // A higher-priority Ticket outside the Epic must be ignored.
        seed(&store, "outside", "tk-3", "P0", 3);

        let ticket = next_ready_ticket(
            &store,
            NextOptions {
                scope: NextScope::Container("epic"),
            },
        )
        .unwrap()
        .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-2");
    }

    fn seed_held(
        store: &Store,
        id: &str,
        display: &str,
        priority: &str,
        container: &str,
        seq: i64,
    ) {
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id,
                display,
                title: id,
                priority: Some(priority),
                container_id: Some(container),
                container_class: "ticket",
                created_seq: seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    fn mark_done(store: &Store, id: &str) {
        store
            .conn
            .execute("update items set status = 'done' where id = ?1", [id])
            .unwrap();
    }

    fn pick(store: &Store, scope: NextScope<'_>) -> Option<NextTicket> {
        next_ready_ticket(store, NextOptions { scope }).unwrap()
    }

    #[test]
    fn ticket_container_waits_on_every_held_ticket_whatever_its_selection_state() {
        let store = open_seeded();
        seed(&store, "box", "tk-1", "P0", 1);
        seed_held(&store, "done-held", "tk-2", "P3", "box", 2);
        seed_held(&store, "parked-held", "tk-3", "P3", "box", 3);
        store
            .conn
            .execute(
                "update items set selection_state = 'parked' where id = 'parked-held'",
                [],
            )
            .unwrap();
        mark_done(&store, "done-held");

        // The parked Ticket is not offered, yet it still holds the Container.
        assert_eq!(pick(&store, NextScope::None), None);

        mark_done(&store, "parked-held");
        assert_eq!(pick(&store, NextScope::None).unwrap().display_id, "tk-1");
    }

    #[test]
    fn held_ticket_inherits_the_priority_of_its_ticket_container() {
        let store = open_seeded();
        seed(&store, "box", "tk-1", "P0", 1);
        seed_held(&store, "held", "tk-2", "P3", "box", 2);
        seed(&store, "rival", "tk-3", "P1", 3);

        let ticket = pick(&store, NextScope::None).unwrap();
        assert_eq!(ticket.display_id, "tk-2");
        let rationale = ticket.rationale.expect("inherited urgency");
        assert_eq!(rationale.effective_priority, Priority::P0);
        assert_eq!(rationale.blocked_display_id, "tk-1");
    }

    #[test]
    fn scope_reaches_tickets_held_through_a_ticket_container() {
        let store = open_seeded();
        seed_epic(&store, "epic", "tk-1", 1);
        seed_child(&store, "box", "tk-2", "P2", "epic", 2);
        seed_held(&store, "held", "tk-3", "P3", "box", 3);
        seed(&store, "outside", "tk-4", "P0", 4);

        for scope in ["epic", "box"] {
            let ticket = pick(&store, NextScope::Container(scope)).unwrap();
            assert_eq!(ticket.display_id, "tk-3", "scope {scope}");
        }
    }

    #[test]
    fn plan_member_container_waits_on_a_held_ticket_outside_the_plan() {
        let store = open_seeded();
        seed(&store, "box", "tk-1", "P1", 1);
        seed_held(&store, "held", "tk-2", "P1", "box", 2);
        store
            .conn
            .execute("insert into plan_members(item_id) values ('box')", [])
            .unwrap();
        assert_eq!(pick(&store, NextScope::Plan(None)), None);
    }

    #[test]
    fn epic_scope_returns_no_ready_when_every_child_is_blocked() {
        let store = open_seeded();
        seed_epic(&store, "epic", "tk-1", 1);
        seed_child(&store, "child", "tk-2", "P1", "epic", 2);
        seed(&store, "blocker", "tk-3", "P3", 3);
        insert_dependency(&store.conn, "blocker", "child").unwrap();
        let outcome = next_ready_ticket(
            &store,
            NextOptions {
                scope: NextScope::Container("epic"),
            },
        )
        .unwrap();
        assert_eq!(outcome, None);
    }

    #[test]
    fn rationale_is_absent_when_own_priority_equals_effective_priority() {
        let store = open_seeded();
        seed(&store, "ready", "tk-1", "P1", 1);
        seed(&store, "goal", "tk-2", "P1", 2);
        insert_dependency(&store.conn, "ready", "goal").unwrap();
        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-1");
        assert!(ticket.rationale.is_none());
    }

    #[test]
    fn effective_priority_reaches_beyond_1024_dependencies() {
        let store = open_seeded();
        seed(&store, "gate", "tk-1", "P3", 1);
        seed(&store, "release", "tk-2", "P0", 2);
        seed(&store, "other", "tk-3", "P1", 3);
        let mut previous = String::from("gate");
        for seq in 4..4 + 1024 {
            let epic = format!("epic-{seq}");
            seed_epic(&store, &epic, &format!("tk-{seq}"), seq);
            insert_dependency(&store.conn, &previous, &epic).unwrap();
            previous = epic;
        }
        insert_dependency(&store.conn, &previous, "release").unwrap();

        let ticket = pick(&store, NextScope::None).unwrap();
        assert_eq!(ticket.display_id, "tk-1");
        assert_eq!(ticket.rationale.unwrap().blocked_display_id, "tk-2");
    }

    #[test]
    fn effective_priority_crosses_an_epic_whose_child_blocks_it() {
        let store = open_seeded();
        seed(&store, "gate", "tk-1", "P2", 1);
        seed_epic(&store, "epic", "tk-2", 2);
        seed_child(&store, "child", "tk-3", "P3", "epic", 3);
        seed(&store, "release", "tk-4", "P0", 4);
        insert_dependency(&store.conn, "gate", "epic").unwrap();
        insert_dependency(&store.conn, "child", "epic").unwrap();
        insert_dependency(&store.conn, "child", "release").unwrap();

        // Bound the walk so a cycle fails the test instead of hanging it.
        store.conn.progress_handler(1_000_000, Some(|| true));
        let ticket = pick(&store, NextScope::None).unwrap();
        assert_eq!(ticket.display_id, "tk-1");
        assert_eq!(ticket.rationale.unwrap().blocked_display_id, "tk-4");
    }

    #[test]
    fn effective_priority_propagates_through_a_transitive_blocked_by_chain() {
        // ready P3 -> mid P3 -> tail P0. Through transitive deps, the ready
        // candidate inherits min priority P0.
        let store = open_seeded();
        seed(&store, "ready", "tk-1", "P3", 1);
        seed(&store, "mid", "tk-2", "P3", 2);
        seed(&store, "tail", "tk-3", "P0", 3);
        insert_dependency(&store.conn, "ready", "mid").unwrap();
        insert_dependency(&store.conn, "mid", "tail").unwrap();

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-1");
        let rationale = ticket.rationale.expect("multi-hop rationale required");
        assert_eq!(rationale.effective_priority, Priority::P0);
        assert_eq!(rationale.blocked_display_id, "tk-3");
    }

    fn seed_triage(store: &Store, id: &str, display: &str, created_seq: i64) {
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id,
                display,
                title: id,
                priority: None,
                selection_state: Some("triage"),
                created_seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn triage_ticket_is_never_selected_even_when_it_blocks_accepted_work() {
        // `triage` blocks `high` (P0): without the accepted-only candidate
        // filter, `triage` would inherit P0 via Effective Priority and win. It
        // must be excluded; `high` is blocked, so the ready P2 `ready` wins.
        let store = open_seeded();
        seed_triage(&store, "triage", "tk-1", 1);
        seed(&store, "high", "tk-2", "P0", 2);
        insert_dependency(&store.conn, "triage", "high").unwrap();
        seed(&store, "ready", "tk-3", "P2", 3);

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-3");
    }

    #[test]
    fn an_active_ticket_is_never_selected() {
        // Readiness spans both axes after ADR-0043 split them: an `open`
        // Lifecycle no longer means "not started". Without the
        // `work_state = 'idle'` term the P0 someone is already working would
        // outrank the untouched P2 and `tk next` would keep recommending work
        // in progress.
        let store = open_seeded();
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id: "working",
                display: "tk-1",
                title: "working",
                status: "active",
                priority: Some("P0"),
                created_seq: 1,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        seed(&store, "ready", "tk-2", "P2", 2);

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-2");
    }

    fn seed_parked(store: &Store, id: &str, display: &str, priority: &str, created_seq: i64) {
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id,
                display,
                title: id,
                priority: Some(priority),
                selection_state: Some("parked"),
                created_seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn parked_ticket_is_never_selected_as_a_direct_candidate() {
        // The accepted goal gives the parked blocker Effective Priority P0.
        // Candidate selection must still exclude it in favor of ready work.
        let store = open_seeded();
        seed_parked(&store, "held", "tk-1", "P0", 1);
        seed(&store, "ready", "tk-2", "P2", 2);
        seed(&store, "goal", "tk-3", "P0", 3);
        insert_dependency(&store.conn, "held", "goal").unwrap();

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-2");
    }

    #[test]
    fn parked_ticket_does_not_contribute_effective_priority() {
        // accepted `blocker` (P3) blocks parked `held` (P0): the parked node
        // carries a real Priority, so unlike a triage NULL it would inherit P0
        // to `blocker` unless the `eff` CTE filters to accepted contributors.
        // With the filter `blocker` stays at its own P3, so the ready P2 wins.
        let store = open_seeded();
        seed(&store, "blocker", "tk-1", "P3", 1);
        seed_parked(&store, "held", "tk-2", "P0", 2);
        insert_dependency(&store.conn, "blocker", "held").unwrap();
        seed(&store, "ready", "tk-3", "P2", 3);

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-3");
    }

    #[test]
    fn parked_ticket_is_not_named_as_the_rationale_contributor() {
        // accepted `blocker` (P3) blocks both parked `held` (P0, earlier) and
        // accepted `goal` (P0, later). The P0 Effective Priority must be
        // attributed to the accepted `goal`, not the parked `held`, even though
        // `held` shares the Priority and has the lower created_seq the
        // contributor SELECT would otherwise prefer.
        let store = open_seeded();
        seed(&store, "blocker", "tk-1", "P3", 1);
        seed_parked(&store, "held", "tk-2", "P0", 2);
        seed(&store, "goal", "tk-3", "P0", 3);
        insert_dependency(&store.conn, "blocker", "held").unwrap();
        insert_dependency(&store.conn, "blocker", "goal").unwrap();

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        assert_eq!(ticket.display_id, "tk-1");
        let rationale = ticket.rationale.expect("inherited-priority rationale");
        assert_eq!(rationale.effective_priority, Priority::P0);
        assert_eq!(rationale.blocked_display_id, "tk-3");
    }

    #[test]
    fn effective_priority_passes_through_a_triage_ticket() {
        // accepted `blocker` (P3) -> triage `mid` -> accepted `tail` (P0). The
        // triage `mid` contributes no Priority of its own (NULL), but the real
        // dependency edges still conduct `tail`'s P0 back to `blocker`, which is
        // the ready work whose completion advances toward `tail` (grilled
        // decision: pass-through is kept, not severed).
        let store = open_seeded();
        seed(&store, "blocker", "tk-1", "P3", 1);
        seed_triage(&store, "mid", "tk-2", 2);
        seed(&store, "tail", "tk-3", "P0", 3);
        insert_dependency(&store.conn, "blocker", "mid").unwrap();
        insert_dependency(&store.conn, "mid", "tail").unwrap();
        seed(&store, "other-ready", "tk-4", "P1", 4);

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        // `blocker` inherits P0 through the triage node, outranking the P1
        // `other-ready`.
        assert_eq!(ticket.display_id, "tk-1");
        let rationale = ticket.rationale.expect("inherited-priority rationale");
        assert_eq!(rationale.effective_priority, Priority::P0);
        assert_eq!(rationale.blocked_display_id, "tk-3");
    }

    #[test]
    fn effective_priority_passes_through_a_parked_ticket() {
        // accepted `blocker` (P3) -> parked `mid` (P1) -> accepted `tail` (P0).
        // `mid` contributes no Priority of its own (excluded as parked), yet the
        // real dependency edges still conduct `tail`'s P0 back to `blocker`
        // (grilled decision: exclude the contribution, never sever the edge).
        let store = open_seeded();
        seed(&store, "blocker", "tk-1", "P3", 1);
        seed_parked(&store, "mid", "tk-2", "P1", 2);
        seed(&store, "tail", "tk-3", "P0", 3);
        insert_dependency(&store.conn, "blocker", "mid").unwrap();
        insert_dependency(&store.conn, "mid", "tail").unwrap();
        seed(&store, "other-ready", "tk-4", "P1", 4);

        let ticket = next_ready_ticket(&store, NextOptions::default())
            .unwrap()
            .expect("a ready ticket");
        // `blocker` inherits P0 through the parked node, outranking the P1
        // `other-ready`; the parked `mid`'s own P1 never enters the min.
        assert_eq!(ticket.display_id, "tk-1");
        let rationale = ticket.rationale.expect("inherited-priority rationale");
        assert_eq!(rationale.effective_priority, Priority::P0);
        assert_eq!(rationale.blocked_display_id, "tk-3");
    }
}
