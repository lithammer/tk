//! Shared Item rows, title markers and summaries.

use std::io::Write;

use crate::domain::effort::Effort;
use crate::domain::item_class::ItemClass;
use crate::domain::mutation_state::MutationState;
use crate::domain::priority::Priority;
use crate::domain::selection_state::SelectionState;
use crate::domain::status::ItemStatus;
use crate::domain::ticket_kind::TicketKind;
use crate::render::palette;
use crate::render::sanitize;
use crate::render::styler::{Styled, SubStyler};
use crate::store::repository::MutationFlags;
use crate::store::repository::list::ListRow;
use crate::store::sync::UnresolvedMutationCounts;

const DEFAULT_TITLE_SEPARATOR: &str = "●";
const FAILED_MARKER: &str = "⚑";
const PENDING_MARKER: &str = "~";
const BLOCKED_MARKER: &str = "⊘";

/// The shared badge for a non-default Selection State, or `None` for a row
/// that carries none. Rendering owns the badge token (ADR-0027); the domain
/// enum owns only the storage spelling. `accepted` is the default and stays
/// unbadged; `triage` and `parked` each get a cue.
pub(crate) fn selection_badge(selection_state: Option<SelectionState>) -> Option<&'static str> {
    match selection_state {
        Some(SelectionState::Triage) => Some("[triage]"),
        Some(SelectionState::Parked) => Some("[parked]"),
        Some(SelectionState::Accepted) | None => None,
    }
}

pub(crate) fn render_ticket_badges<W: Write + ?Sized>(
    out: &mut W,
    priority: Option<Priority>,
    effort: Option<Effort>,
    kind: Option<TicketKind>,
    styler: SubStyler,
) -> std::io::Result<()> {
    if let Some(badge) = priority_effort_badge(priority, effort) {
        let badge = match priority {
            Some(priority) => styler.wrap(palette::priority_entry(priority), &badge),
            None => Styled::plain(&badge),
        };
        write!(out, " {badge}")?;
    }

    if kind == Some(TicketKind::Bug) {
        write!(out, " {}", styler.wrap(palette::KindBug, "[bug]"))?;
    }
    Ok(())
}

fn priority_effort_badge(priority: Option<Priority>, effort: Option<Effort>) -> Option<String> {
    let letter = effort.map(|effort| match effort {
        Effort::Low => "L",
        Effort::Medium => "M",
        Effort::High => "H",
    });
    match (priority.map(Priority::text), letter) {
        (Some(priority), Some(letter)) => Some(format!("[{priority}/{letter}]")),
        (Some(value), None) | (None, Some(value)) => Some(format!("[{value}]")),
        (None, None) => None,
    }
}

/// Write the Pending Promotion label with a trailing space.
pub(crate) fn render_pending_promotion<W: Write + ?Sized>(
    out: &mut W,
    has_pending_promotion: bool,
) -> std::io::Result<()> {
    if has_pending_promotion {
        out.write_all(b"[pending promotion] ")?;
    }
    Ok(())
}

pub(crate) fn render_title<W: Write + ?Sized>(
    out: &mut W,
    title: &str,
    has_pending_promotion: bool,
    mutations: MutationFlags,
    show_blocked: bool,
    styler: SubStyler,
) -> std::io::Result<()> {
    out.write_all(b" ")?;
    render_pending_promotion(out, has_pending_promotion)?;
    if mutations.failed {
        write!(
            out,
            "{}",
            styler.wrap(palette::MutationFailed, FAILED_MARKER)
        )?;
    }
    if mutations.pending {
        write!(
            out,
            "{}",
            styler.wrap(palette::MutationPending, PENDING_MARKER)
        )?;
    }
    if show_blocked {
        out.write_all(BLOCKED_MARKER.as_bytes())?;
    } else if !mutations.failed && !mutations.pending {
        out.write_all(DEFAULT_TITLE_SEPARATOR.as_bytes())?;
    }
    out.write_all(b" ")?;
    sanitize::write_sanitized_line(out, title.as_bytes())
}

/// Closing an Item leaves its blockers unresolved. Show the blocked marker
/// and dimming only on open and active rows.
pub(crate) fn render_row<W: Write + ?Sized>(
    stdout: &mut W,
    row: &ListRow,
    prefix: &str,
    styler: SubStyler,
) -> std::io::Result<()> {
    stdout.write_all(prefix.as_bytes())?;

    let show_blocked = row.has_unresolved_blocker && row.status != ItemStatus::Done;

    let dim = show_blocked.then(|| styler.delimiters(palette::BlockedRow));
    if let Some((open, _)) = dim {
        write!(stdout, "{open}")?;
    }

    write!(
        stdout,
        "{} ",
        styler.wrap(palette::status_entry(row.status), row.status.glyph())
    )?;
    write!(
        stdout,
        "{}",
        styler.wrap(palette::id_entry(row.item_class), &row.display_id)
    )?;

    match row.item_class {
        ItemClass::Ticket => {
            render_ticket_badges(stdout, row.priority, row.effort, row.ticket_kind, styler)?;
            if let Some(badge) = selection_badge(row.selection_state) {
                write!(stdout, " {}", styler.wrap(palette::SelectionBadge, badge))?;
            }
        }
        ItemClass::Epic => {
            write!(stdout, " {}", styler.wrap(palette::KindEpic, "[epic]"))?;
        }
    }

    render_title(
        stdout,
        &row.title,
        row.has_pending_promotion,
        row.mutations,
        show_blocked,
        styler,
    )?;

    if let Some((_, close)) = dim {
        write!(stdout, "{close}")?;
    }
    stdout.write_all(b"\n")
}

pub(crate) fn render_summary<W: Write + ?Sized>(
    stdout: &mut W,
    rows: &[ListRow],
    styler: SubStyler,
) -> std::io::Result<()> {
    let summary = RowSummary::tally(rows);

    writeln!(
        stdout,
        "{}",
        styler.wrap(
            palette::Separator,
            "--------------------------------------------------------------------------------"
        )
    )?;

    render_total(stdout, &summary)?;
    stdout.write_all(b"\n")?;

    write!(stdout, "Status: ")?;
    write!(
        stdout,
        "{} open  ",
        styler.wrap(palette::StatusOpen, ItemStatus::Open.glyph())
    )?;
    write!(
        stdout,
        "{} active  ",
        styler.wrap(palette::StatusActive, ItemStatus::Active.glyph())
    )?;
    writeln!(
        stdout,
        "{} done",
        styler.wrap(palette::StatusDone, ItemStatus::Done.glyph())
    )?;
    writeln!(stdout, "Blocked: {BLOCKED_MARKER} blocked")?;

    render_mutation_legend(stdout, summary.mutations, styler)
}

/// Pass the flags from visible rows. Counts also include Promotions.
pub(crate) fn render_mutation_legend<W: Write + ?Sized>(
    stdout: &mut W,
    mutations: MutationFlags,
    styler: SubStyler,
) -> std::io::Result<()> {
    let mut entries = Vec::new();
    if mutations.failed {
        entries.push(format!(
            "{} failed",
            styler.wrap(palette::MutationFailed, FAILED_MARKER)
        ));
    }
    if mutations.pending {
        entries.push(format!(
            "{} pending",
            styler.wrap(palette::MutationPending, PENDING_MARKER)
        ));
    }
    if entries.is_empty() {
        return Ok(());
    }
    writeln!(stdout, "Mutations: {}", entries.join("  "))
}

pub(crate) fn render_unresolved_counts<W: Write + ?Sized>(
    stdout: &mut W,
    label: &str,
    unresolved: UnresolvedMutationCounts,
    styler: SubStyler,
) -> std::io::Result<()> {
    if unresolved.total() == 0 {
        return Ok(());
    }

    // Counts follow `MutationState::ALL`. Row markers put failures first.
    let by_state = [
        (unresolved.pending, MutationState::Pending),
        (unresolved.failed, MutationState::Failed),
        (unresolved.applying, MutationState::Applying),
    ];
    let parts: Vec<String> = by_state
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, state)| {
            format!(
                "{count} {}",
                styler.wrap(palette::mutation_state_entry(state), state.text())
            )
        })
        .collect();

    writeln!(stdout, "\n{label}: {}", parts.join(", "))
}

fn render_total<W: Write + ?Sized>(stdout: &mut W, summary: &RowSummary) -> std::io::Result<()> {
    let total = summary.open + summary.active + summary.done;
    let noun = if total == 1 { "item" } else { "items" };
    write!(stdout, "Total: {total} {noun} (")?;
    let mut wrote = false;
    write_count(stdout, &mut wrote, summary.open, "open")?;
    write_count(stdout, &mut wrote, summary.active, "active")?;
    write_count(stdout, &mut wrote, summary.done, "done")?;
    writeln!(stdout, ")")
}

fn write_count<W: Write + ?Sized>(
    stdout: &mut W,
    wrote: &mut bool,
    count: usize,
    label: &str,
) -> std::io::Result<()> {
    if count == 0 {
        return Ok(());
    }
    if *wrote {
        write!(stdout, ", ")?;
    }
    write!(stdout, "{count} {label}")?;
    *wrote = true;
    Ok(())
}

#[derive(Default)]
struct RowSummary {
    open: usize,
    active: usize,
    done: usize,
    mutations: MutationFlags,
}

impl RowSummary {
    fn tally(rows: &[ListRow]) -> Self {
        let mut summary = Self::default();
        for row in rows {
            match row.status {
                ItemStatus::Open => summary.open += 1,
                ItemStatus::Active => summary.active += 1,
                ItemStatus::Done => summary.done += 1,
            }
            summary.mutations.include(row.mutations);
        }
        summary
    }
}
