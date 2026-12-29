//! Repository Store module: SQLite-backed current-state store + Mutation Log.
//!
//! The store layer owns: schema migrations, the pre-migration [`backup`]
//! (ADR-0048), the `display_prefix` seed, the monotonic [`sequences`]
//! counters, the [`mutations`] outbox, the [`repository`] facade exposing
//! typed item operations
//! (open / resolve / list / next / show / create / update / status / dependency),
//! the [`sync`] helpers (Pull merge, Mutation Log decode + state transitions,
//! inspection, and Remote read), the [`promotion`] store side of `tk promote`
//! (the preflight graph read, the one-transaction outbox commit, receipt
//! application turning a Local Item into a Backend Item in place, and the
//! post-sync Mutation Log read that says whether the operation resolved), and
//! the `sql_value` SQLite value mapping for the domain enums.
//!
//! [`association`] blocks Store access and initialization if the Git Common
//! Directory contains `tk/` or `tk-migration.json`. A leftover `tk-migration.lock`
//! alone does not block access. If a Store contains `migration.json`, tk
//! refuses to open it or attach it even if Git lost its pointer.

pub mod association;
pub mod backup;
pub mod display_prefix;
pub mod initialize;
pub mod migrations;
pub mod mutations;
pub mod promotion;
pub(crate) mod recovery;
pub mod repository;
pub mod sequences;
mod sql_value;
pub mod sync;

#[cfg(test)]
pub(crate) mod testing;

/// Begin a Repository Store write transaction (`BEGIN IMMEDIATE`).
///
/// Every store write path must start its transaction here. `BEGIN IMMEDIATE`
/// takes the write lock up front, so a concurrent writer queues on the
/// connection's `busy_timeout`. A deferred transaction that reads before
/// writing instead pins a snapshot and gets `SQLITE_BUSY` *immediately* on
/// the write-lock upgrade once any other writer has committed — the busy
/// timeout never applies to that upgrade, because retrying a stale snapshot
/// cannot succeed. Under parallel agents (tk-10) that turned the intended
/// 5-second queue into instant "Repository Store is busy" failures.
///
/// Read-only paths keep using plain statements or deferred transactions;
/// taking the write lock for a read would serialize readers for nothing.
pub fn write_transaction(
    conn: &mut rusqlite::Connection,
) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
}

fn read_timestamp(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<jiff::Timestamp> {
    row.get::<_, String>(index)?.parse().map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(err))
    })
}
