//! Report the Item's Display ID from the write transaction. Detach can change
//! it between the command's Item lookup and the write.

use std::str::FromStr;

use rusqlite::params;
use thiserror::Error;

use super::{Store, current_display_id};
use crate::clock::Clock;
use crate::domain::lifecycle::Lifecycle;
use crate::store::write_transaction;

#[derive(Debug, Clone)]
pub(crate) struct Reason(String);

#[derive(Debug, Error)]
pub(crate) enum AddError {
    #[error("the blocked Item is done")]
    Done,
    #[error(transparent)]
    Storage(#[from] rusqlite::Error),
}

pub(crate) struct AddedBlocker {
    pub slug: String,
    pub display_id: String,
}

pub(crate) fn add(
    store: &mut Store,
    clock: &dyn Clock,
    item_id: &str,
    reason: &Reason,
) -> Result<AddedBlocker, AddError> {
    let base = slug_base(&reason.0);
    let tx = write_transaction(&mut store.conn)?;
    let (lifecycle, display_id): (Lifecycle, String) = tx.query_row(
        "select status, display_value from items where id = ?1",
        [item_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if lifecycle == Lifecycle::Done {
        return Err(AddError::Done);
    }

    let now = clock.now_iso();
    let mut slug = base.clone();
    let mut suffix = 2;
    while tx
        .prepare_cached(
            "insert into external_blockers (item_id, id, reason, created_at) \
             values (?1, ?2, ?3, ?4) on conflict (item_id, id) do nothing",
        )?
        .execute(params![item_id, slug, reason.0, now])?
        == 0
    {
        slug = format!("{base}-{suffix}");
        suffix += 1;
    }
    tx.commit()?;
    Ok(AddedBlocker { slug, display_id })
}

pub(crate) enum Resolution {
    Resolved,
    AlreadyResolved,
    NotFound,
}

/// Keep resolved rows so their IDs stay reserved.
pub(crate) fn resolve(
    store: &mut Store,
    clock: &dyn Clock,
    item_id: &str,
    blocker_id: &str,
) -> rusqlite::Result<(Resolution, String)> {
    let tx = write_transaction(&mut store.conn)?;
    let display_id = current_display_id(&tx, item_id)?;
    let updated = tx.execute(
        "update external_blockers set resolved_at = ?3 \
         where item_id = ?1 and id = ?2 and resolved_at is null",
        params![item_id, blocker_id, clock.now_iso()],
    )?;
    if updated != 0 {
        tx.commit()?;
        return Ok((Resolution::Resolved, display_id));
    }

    let exists: bool = tx.query_row(
        "select exists (select 1 from external_blockers where item_id = ?1 and id = ?2)",
        params![item_id, blocker_id],
        |row| row.get(0),
    )?;
    let resolution = if exists {
        Resolution::AlreadyResolved
    } else {
        Resolution::NotFound
    };
    Ok((resolution, display_id))
}

impl FromStr for Reason {
    type Err = &'static str;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("External Blocker reason is blank");
        }
        Ok(Self(trimmed.to_owned()))
    }
}

fn slug_base(reason: &str) -> String {
    const MAX_CHARS: usize = 40;
    let reason = reason.to_lowercase();
    let mut words = reason
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty());
    let mut rest = words.clone();
    if matches!(
        (rest.next(), rest.next()),
        (Some("waiting"), Some("for" | "on")) | (Some("blocked"), Some("by"))
    ) {
        words = rest;
    }
    let Some(first) = words.next() else {
        return "blocker".into();
    };
    let mut slug: String = first.chars().take(MAX_CHARS).collect();
    let mut length = slug.chars().count();
    for word in words {
        let next_length = length + 1 + word.chars().count();
        if next_length > MAX_CHARS {
            break;
        }
        slug.push('-');
        slug.push_str(word);
        length = next_length;
    }
    slug
}
