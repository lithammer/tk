//! `tk grep` content-search scan (ADR-0026).
//!
//! Grep needs individual lines for regex matching and context. Stream Items
//! so the command can stop on a match or a write error without reading the rest.

use std::ops::ControlFlow;

use jiff::Timestamp;

use crate::domain::effort::Effort;
use crate::domain::item_class::ItemClass;
use crate::domain::priority::Priority;
use crate::domain::status::ItemStatus;
use crate::domain::ticket_kind::TicketKind;
use crate::store::read_timestamp;

use super::Store;

/// One Item's current state, carrying the title + body grep matches against
/// and the facets a `tk show`-style block renders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepItem {
    /// Pending Promotion Binding, derived with this Item row (ADR-0041).
    pub has_pending_promotion: bool,
    pub display_id: String,
    pub item_class: ItemClass,
    pub ticket_kind: Option<TicketKind>,
    pub priority: Option<Priority>,
    pub effort: Option<Effort>,
    pub title: String,
    pub body: String,
    pub status: ItemStatus,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// Visit Items of every status in creation order. [`ControlFlow::Break`]
/// stops the scan before it decodes the next Item.
pub fn scan<F>(store: &Store, mut visit: F) -> rusqlite::Result<()>
where
    F: FnMut(GrepItem) -> ControlFlow<()>,
{
    const SCAN_SQL: &str = concat!(
        "\
select display_value, item_class, ticket_kind, priority, title, body, status, \
       created_at, updated_at, work_state, ",
        pending_promotion_sql!("items"),
        ", effort \
  from items \
 order by created_seq asc"
    );

    let mut stmt = store.conn().prepare(SCAN_SQL)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let item = item_from_row(row)?;
        if visit(item).is_break() {
            break;
        }
    }
    Ok(())
}

fn item_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<GrepItem> {
    Ok(GrepItem {
        has_pending_promotion: row.get(10)?,
        display_id: row.get(0)?,
        item_class: row.get(1)?,
        ticket_kind: row.get(2)?,
        priority: row.get(3)?,
        effort: row.get(11)?,
        title: row.get(4)?,
        body: row.get(5)?,
        // Item Status is derived, not stored (ADR-0043): Lifecycle and Work
        // State together.
        status: ItemStatus::of(row.get(6)?, row.get(9)?),
        created_at: read_timestamp(row, 7)?,
        updated_at: read_timestamp(row, 8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::migrations;
    use crate::store::testing::{FixtureItem, insert_fixture_item};
    use rusqlite::Connection;

    fn open_seeded() -> Store {
        let mut conn = Connection::open_in_memory().expect("open :memory:");
        conn.execute_batch("pragma foreign_keys = on").unwrap();
        migrations::apply_all(&mut conn, "2026-05-09T00:00:00.000Z").unwrap();
        Store::for_test(conn)
    }

    fn seed(store: &Store, id: &str, display: &str, seq: i64) {
        insert_fixture_item(
            &store.conn,
            FixtureItem {
                id,
                display,
                title: "Subject",
                created_seq: seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn visits_every_item_in_creation_order() {
        let store = open_seeded();
        seed(&store, "t2", "tk-2", 2);
        seed(&store, "t1", "tk-1", 1);
        seed(&store, "t3", "tk-3", 3);
        let mut seen = Vec::new();
        scan(&store, |item| {
            seen.push(item.display_id);
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(seen, ["tk-1", "tk-2", "tk-3"]);
    }

    #[test]
    fn a_visitor_break_stops_the_scan() {
        // The early-stop channel `tk grep -q` relies on: a Break after the
        // first row ends the scan, so later rows are never read.
        let store = open_seeded();
        seed(&store, "t1", "tk-1", 1);
        seed(&store, "t2", "tk-2", 2);
        seed(&store, "t3", "tk-3", 3);
        let mut seen = Vec::new();
        scan(&store, |item| {
            seen.push(item.display_id);
            ControlFlow::Break(())
        })
        .unwrap();
        assert_eq!(seen, ["tk-1"]);
    }
}
