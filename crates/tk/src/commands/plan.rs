//! Dedicated Plan editing and progress view (ADR-0050).
//!
//! The view ignores Scope and always counts the whole Plan. Its sections
//! are independent of List Tree filters; titles and blocker reasons are sanitized here.

use std::io::Write;

use clap::{Args as ClapArgs, Subcommand};

use crate::cli::{CommandError, Deps, Exit};
use crate::commands::{item_row, resolver};
use crate::domain::status::ItemStatus;
use crate::render::{palette, sanitize, styler::SubStyler};
use crate::store::repository::MutationFlags;
use crate::store::repository::plan::{
    self, MembershipEdit, PlanBlockerItem, PlanBlockers, PlanError, PlanSection, PlanTicket,
};

/// Without a subcommand, show the whole Plan, including done members.
#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Plan commands change membership only, never Ticket state.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Include Tickets in the Plan; validate the whole batch before editing.
    Add {
        /// Ticket Display IDs or Aliases.
        #[arg(required = true, num_args = 1.., value_name = "ID")]
        ids: Vec<String>,
    },
    /// Remove Tickets from the Plan without changing their state.
    Remove {
        /// Ticket Display IDs or Aliases.
        #[arg(required = true, num_args = 1.., value_name = "ID")]
        ids: Vec<String>,
    },
    /// Remove all membership, including unfinished Tickets; keep the Tickets.
    Clear,
}

/// Execute a local Plan operation without opening a Backend Adapter.
pub fn run(deps: &mut Deps<'_>, args: Args) -> Result<Exit, CommandError> {
    let mut store = resolver::open_for_command(deps)?;
    match args.command {
        Some(Command::Add { ids }) => {
            edit(deps.stdout, &mut store, &ids, MembershipEdit::Add)?;
        }
        Some(Command::Remove { ids }) => {
            edit(deps.stdout, &mut store, &ids, MembershipEdit::Remove)?;
        }
        Some(Command::Clear) => {
            let count = plan::clear(&mut store).map_err(plan_error)?;
            let _ = writeln!(deps.stdout, "Cleared Plan ({count} removed)");
        }
        None => {
            let plan = plan::read(&store).map_err(plan_error)?;
            let styler = deps.styler.for_stdout();
            let _ = render(deps.stdout, &plan.tickets, styler).and_then(|()| {
                item_row::render_unresolved_counts(
                    deps.stdout,
                    "Plan mutations",
                    plan.unresolved,
                    styler,
                )
            });
        }
    }
    Ok(Exit::Ok)
}

fn edit(
    out: &mut dyn Write,
    store: &mut crate::store::repository::Store,
    ids: &[String],
    edit: MembershipEdit,
) -> Result<(), CommandError> {
    let results = plan::edit_membership(store, ids, edit).map_err(plan_error)?;
    for result in results {
        let label = match (edit, result.changed) {
            (MembershipEdit::Add, true) => "Added to Plan",
            (MembershipEdit::Add, false) => "Already in Plan",
            (MembershipEdit::Remove, true) => "Removed from Plan",
            (MembershipEdit::Remove, false) => "Not in Plan",
        };
        if writeln!(out, "{label}: {}", result.display_id).is_err() {
            break;
        }
    }
    Ok(())
}

/// Preserve the Repository Store busy diagnostic for every Plan operation.
fn plan_error(err: PlanError) -> CommandError {
    match err {
        PlanError::Storage(err) => resolver::storage_error(&err),
        err => CommandError::failure(err),
    }
}

/// Whole-Plan progress, shared with Prime; the caller owns surrounding sections.
pub(crate) fn render(
    out: &mut dyn Write,
    tickets: &[PlanTicket],
    styler: SubStyler,
) -> std::io::Result<()> {
    if tickets.is_empty() {
        writeln!(out, "No Tickets in Plan.\n")?;
    }
    let mut mutations = MutationFlags::default();
    for (section, heading) in [
        (PlanSection::Ready, "Ready"),
        (PlanSection::InProgress, "In progress"),
        (PlanSection::Waiting, "Waiting"),
        (PlanSection::Done, "Done"),
    ] {
        let mut members = tickets.iter().filter(|t| t.section() == section).peekable();
        if members.peek().is_none() {
            continue;
        }
        writeln!(out, "{heading}")?;
        for ticket in members {
            write!(out, "  ")?;
            let blocked = ticket.status != ItemStatus::Done && !ticket.blockers.is_empty();
            let dim = blocked.then(|| styler.delimiters(palette::BlockedRow));
            if let Some((open, _)) = dim {
                write!(out, "{open}")?;
            }
            write!(
                out,
                "{} {}",
                styler.wrap(palette::status_entry(ticket.status), ticket.status.glyph()),
                styler.wrap(palette::IdTicket, &ticket.display_id)
            )?;
            item_row::render_ticket_badges(
                out,
                ticket.priority,
                ticket.effort,
                Some(ticket.ticket_kind),
                styler,
            )?;
            item_row::render_title(
                out,
                &ticket.title,
                ticket.has_pending_promotion,
                ticket.mutations,
                false,
                styler,
            )?;
            mutations.include(ticket.mutations);
            if ticket.status != ItemStatus::Done {
                if let Some(badge) = item_row::selection_badge(Some(ticket.selection)) {
                    write!(out, " {}", styler.wrap(palette::SelectionBadge, badge))?;
                }
                render_blockers(out, &ticket.blockers)?;
            }
            if let Some((_, close)) = dim {
                write!(out, "{close}")?;
            }
            writeln!(out)?;
        }
        writeln!(out)?;
    }
    let done = tickets
        .iter()
        .filter(|t| t.status == ItemStatus::Done)
        .count();
    writeln!(
        out,
        "{} remaining · {done}/{} done",
        tickets.len() - done,
        tickets.len()
    )?;
    item_row::render_mutation_legend(out, mutations, styler)
}

fn render_blockers(out: &mut dyn Write, blockers: &PlanBlockers) -> std::io::Result<()> {
    if let Some((first, rest)) = blockers.blocking_items.split_first() {
        write!(out, " [blocked by ")?;
        render_blocker_item(out, first)?;
        for item in rest {
            write!(out, ", ")?;
            render_blocker_item(out, item)?;
        }
        write!(out, "]")?;
    }
    for ticket in &blockers.held_tickets {
        write!(out, " [holds ")?;
        render_blocker_item(out, ticket)?;
        write!(out, "]")?;
    }
    for reason in &blockers.external_reasons {
        write!(out, " [external blocker: ")?;
        sanitize::write_sanitized_line(out, reason.as_bytes())?;
        write!(out, "]")?;
    }
    Ok(())
}

fn render_blocker_item(out: &mut dyn Write, item: &PlanBlockerItem) -> std::io::Result<()> {
    write!(out, "{}", item.display_id)?;
    if item.outside_plan {
        write!(out, " (outside Plan)")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testing::{Harness, cwd, expect_git, seed_store};
    use crate::domain::priority::Priority;
    use crate::domain::selection_state::SelectionState;
    use crate::domain::ticket_kind::TicketKind;
    use crate::store::testing::{
        FixtureItem, TmpStore, insert_external_blocker, insert_fixture_item,
    };

    #[test]
    fn plan_storage_contention_keeps_the_retry_diagnostic() {
        for code in [rusqlite::ffi::SQLITE_BUSY, rusqlite::ffi::SQLITE_LOCKED] {
            let err = plan_error(PlanError::Storage(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            )));
            let CommandError::Failure { body, tail } = err else {
                panic!("Store contention must be an operation failure");
            };
            assert_eq!(body, "Repository Store is busy; retry the command");
            assert!(tail.is_none());
        }
    }

    #[test]
    fn plan_sanitizes_titles_and_external_reasons_without_backend_reads() {
        let tmp = TmpStore::new("tk");
        let conn = seed_store(&tmp);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "ticket",
                display: "tk-1",
                title: "Title\x1b[31m\nnext",
                ticket_kind: Some(TicketKind::Bug),
                priority: Some(Priority::P1),
                created_seq: 1,
                selection_state: Some(SelectionState::Parked),
                ..FixtureItem::default()
            },
        )
        .unwrap();
        insert_external_blocker(&conn, "external", "ticket", None).unwrap();
        conn.execute(
            "update external_blockers set reason = ?1",
            ["Await\x07\nreview"],
        )
        .unwrap();
        let mut store = crate::store::repository::Store::for_test(conn);
        plan::edit_membership(&mut store, &["tk-1".into()], MembershipEdit::Add).unwrap();
        let path = cwd();
        let mut h = Harness::new(&path, &tmp);
        expect_git(&h, &tmp);
        run(&mut h.deps(), Args { command: None }).unwrap();
        insta::assert_snapshot!(h.out(), @r"
        Waiting
          ○ tk-1 [P1] [bug] ● Title\x1b[31m next [parked] [external blocker: Await\x07 review]

        1 remaining · 0/1 done
        ");
        assert_eq!(h.err(), "");
    }

    #[test]
    fn plan_marks_edits_but_counts_every_unresolved_mutation_on_members() {
        use crate::domain::mutation_state::MutationState::{Failed, Pending};
        use crate::domain::mutation_type::MutationType::{
            PromoteTicket, SetItemStatus, UpdateTicket,
        };
        use crate::store::testing::{FixtureMutation, seed_mutation};

        let tmp = TmpStore::new("tk");
        let conn = seed_store(&tmp);
        for (created_seq, id, display, status) in [
            (1, "edits", "tk-1", ItemStatus::Open),
            (2, "promotion", "tk-2", ItemStatus::Open),
            (3, "closed", "tk-3", ItemStatus::Done),
            (4, "outside", "tk-4", ItemStatus::Open),
        ] {
            insert_fixture_item(
                &conn,
                FixtureItem {
                    id,
                    display,
                    title: id,
                    status,
                    created_seq,
                    priority: None,
                    ..FixtureItem::default()
                },
            )
            .unwrap();
        }
        for (seq, state, kind, id) in [
            (1, Failed, UpdateTicket, "outside"),
            (2, Pending, UpdateTicket, "edits"),
            (3, Pending, UpdateTicket, "edits"),
            (4, Pending, PromoteTicket, "promotion"),
            (5, Failed, SetItemStatus, "closed"),
        ] {
            seed_mutation(&conn, seq, state, FixtureMutation::new(kind, id));
        }
        let mut store = crate::store::repository::Store::for_test(conn);
        plan::edit_membership(
            &mut store,
            &["tk-1".into(), "tk-2".into(), "tk-3".into()],
            MembershipEdit::Add,
        )
        .unwrap();

        let path = cwd();
        let mut h = Harness::new(&path, &tmp);
        expect_git(&h, &tmp);
        run(&mut h.deps(), Args { command: None }).unwrap();
        let output = h.out();
        assert!(output.contains("tk-1 ~ edits"), "{output}");
        assert!(
            output.contains("tk-2 [pending promotion] ● promotion"),
            "{output}"
        );
        assert!(output.contains("tk-3 ⚑ closed"), "{output}");
        assert!(
            output.contains("Mutations: ⚑ failed  ~ pending"),
            "{output}"
        );
        assert!(
            output.contains("Plan mutations: 3 pending, 1 failed"),
            "{output}"
        );
    }

    #[test]
    fn plan_uses_ticket_colors_and_keeps_done_rows_undimmed() {
        use crate::render::styler::{ColorChoice, Styler};

        for status in [ItemStatus::Open, ItemStatus::Active, ItemStatus::Done] {
            for priority in [Some(Priority::P1), None] {
                let ticket = PlanTicket {
                    has_pending_promotion: false,
                    mutations: MutationFlags::default(),
                    display_id: "tk-1".into(),
                    title: "Fix crash".into(),
                    ticket_kind: TicketKind::Bug,
                    priority,
                    effort: None,
                    status,
                    selection: if priority.is_some() {
                        SelectionState::Parked
                    } else {
                        SelectionState::Triage
                    },
                    blockers: PlanBlockers {
                        external_reasons: vec!["Review".into()],
                        ..PlanBlockers::default()
                    },
                };
                let mut colored = Vec::new();
                let styler = Styler {
                    stdout: ColorChoice::Always,
                    stderr: ColorChoice::Never,
                };
                render(&mut colored, &[ticket], styler.for_stdout()).unwrap();
                let output = String::from_utf8(colored).unwrap();
                assert!(output.contains("\x1b[36mtk-1\x1b[39m"), "{output:?}");
                assert!(output.contains("\x1b[31m[bug]\x1b[39m"), "{output:?}");
                assert_eq!(output.contains("\x1b[33m[P1]\x1b[39m"), priority.is_some());
                assert_eq!(output.contains("\x1b[2m"), status != ItemStatus::Done);
                let row = output
                    .lines()
                    .find(|line| line.contains("tk-1"))
                    .expect("Ticket row");
                assert!(!row.contains("\x1b[0m"), "{row:?}");
                assert_eq!(
                    row.matches("\x1b[22m").count(),
                    usize::from(status != ItemStatus::Done),
                    "{row:?}"
                );
                assert_eq!(
                    row.ends_with("\x1b[22m"),
                    status != ItemStatus::Done,
                    "{row:?}"
                );
            }
        }
    }
}
