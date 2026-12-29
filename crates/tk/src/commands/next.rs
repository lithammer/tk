//! `tk next` — select the next ready Ticket.
//!
//! Quiet mode limits stdout to the unstyled Display ID. In both modes,
//! tk writes the contributor's Display ID and title to stderr when the
//! selected Ticket inherits a higher Priority.

use std::io::Write;

use clap::Args as ClapArgs;

use crate::cli::{self, CommandError, Deps, Exit};
use crate::commands::{item_row, resolver, scope};
use crate::domain::item_class::ItemClass;
use crate::render::palette;
use crate::render::sanitize;
use crate::render::styler::SubStyler;
use crate::store::repository::next::{
    self, NextError, NextOptions, NextScope, NextTicket, Rationale,
};

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// Limit selection to this Epic or Ticket Container and the Tickets it
    /// holds. Omit it to use TK_SCOPE, or the whole Store if TK_SCOPE is unset.
    #[arg(value_name = "EPIC_ID")]
    pub epic: Option<String>,
    /// Print only the unstyled Display ID on stdout.
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,
    /// Select only Plan members within the Scope.
    #[arg(long)]
    pub plan: bool,
}

/// Write the rationale to stderr even if stdout fails. A closed pipe
/// still counts as a successful selection.
pub fn run(deps: &mut Deps<'_>, args: Args) -> Result<Exit, CommandError> {
    let store = resolver::open_for_command(deps)?;

    let scope = scope::resolve(&store, args.epic.as_deref())?;

    let next_scope = match (&scope, args.plan) {
        (None, false) => NextScope::None,
        (Some(container), false) => NextScope::Container(container.id.as_str()),
        (container, true) => {
            NextScope::Plan(container.as_ref().map(|container| container.id.as_str()))
        }
    };

    match next::next_ready_ticket(&store, NextOptions { scope: next_scope }) {
        Ok(Some(ticket)) => {
            let written = if args.quiet {
                writeln!(deps.stdout, "{}", ticket.display_id)
            } else {
                render_selection(deps.stdout, &ticket, deps.styler.for_stdout())
            };
            // The rationale is written before the selection's write error is
            // raised, for both failure kinds. On a broken pipe — which
            // `write_error` reports as success — returning first would cost
            // the explanation of a run that succeeded. On any other write
            // error the cost is inverted but far smaller: one rationale line
            // above a diagnostic on the same stream, naming a pick stdout
            // never delivered. Losing an explanation on success is worse than
            // a redundant line on a failure that already announces itself.
            if let Some(rationale) = ticket.rationale.as_ref() {
                let _ = render_rationale(deps.stderr, &ticket.display_id, rationale);
            }
            if let Err(err) = written {
                return cli::write_error(&err);
            }
            Ok(Exit::Ok)
        }
        Ok(None) if args.plan => Err(CommandError::failure(match &scope {
            None => "no ready Tickets in Plan".to_owned(),
            Some(container) => format!(
                "no ready Tickets in Plan and {} {}",
                container.item_class.label(),
                container.display_id
            ),
        })),
        Ok(None) => match &scope {
            Some(container) => Err(CommandError::failure(format!(
                "no ready Tickets in {} {}",
                container.item_class.label(),
                container.display_id
            ))),
            None => Err(CommandError::failure("no ready Tickets")),
        },
        Err(NextError::Storage(err)) => Err(resolver::storage_error(&err)),
    }
}

/// Next and Prime share this row. Only Next prints the rationale.
pub(crate) fn render_selection<W: Write + ?Sized>(
    stdout: &mut W,
    ticket: &NextTicket,
    styler: SubStyler,
) -> std::io::Result<()> {
    write!(
        stdout,
        "{}: ",
        styler.wrap(palette::id_entry(ItemClass::Ticket), &ticket.display_id)
    )?;
    item_row::render_pending_promotion(stdout, ticket.has_pending_promotion)?;
    sanitize::write_sanitized_line(stdout, ticket.title.as_bytes())?;
    stdout.write_all(b"\n")
}

fn render_rationale<W: Write + ?Sized>(
    stderr: &mut W,
    selected_id: &str,
    rationale: &Rationale,
) -> std::io::Result<()> {
    write!(
        stderr,
        "{selected_id}: Effective Priority {} via {}: ",
        rationale.effective_priority, rationale.contributor_display_id,
    )?;
    sanitize::write_sanitized_line(stderr, rationale.contributor_title.as_bytes())?;
    stderr.write_all(b"\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::FakeClock;
    use crate::commands::testing::{Harness, cwd, seed_store};
    use crate::domain::priority::Priority;
    use crate::proc::{FakeRunner, RunOutput};
    use crate::render::Styler;
    use crate::store::testing::{FixtureItem, TmpStore, insert_dependency, insert_fixture_item};
    use rand::SeedableRng;
    use rand::rngs::StdRng;
    use rusqlite::Connection;
    use std::path::Path;

    fn seed_ticket(
        conn: &Connection,
        id: &str,
        display: &str,
        priority: Priority,
        created_seq: i64,
    ) {
        seed_ticket_titled(conn, id, display, id, priority, created_seq);
    }

    fn seed_ticket_titled(
        conn: &Connection,
        id: &str,
        display: &str,
        title: &str,
        priority: Priority,
        created_seq: i64,
    ) {
        insert_fixture_item(
            conn,
            FixtureItem {
                id,
                display,
                title,
                priority: Some(priority),
                created_seq,
                ..FixtureItem::default()
            },
        )
        .unwrap();
    }

    fn expect_open(h: &Harness<'_>, store: &TmpStore) {
        crate::commands::testing::expect_git(h, store);
    }

    fn run_rendered(h: &mut Harness<'_>, args: Args) -> Exit {
        run_rendered_with(h, Styler::plain(), args)
    }

    /// Render errors with the same `tk next` prefix as the CLI.
    fn run_rendered_with(h: &mut Harness<'_>, styler: Styler, args: Args) -> Exit {
        let mut deps = h.deps_with(styler);
        match run(&mut deps, args) {
            Ok(exit) => exit,
            Err(err) => {
                let exit = err.exit();
                err.render(deps.stderr, "next", deps.styler.for_stderr());
                exit
            }
        }
    }

    fn seed_epic(conn: &Connection, id: &str, display: &str, created_seq: i64) {
        insert_fixture_item(
            conn,
            FixtureItem {
                id,
                display,
                title: id,
                created_seq,
                ..FixtureItem::for_class(ItemClass::Epic)
            },
        )
        .unwrap();
    }

    fn seed_child(
        conn: &Connection,
        id: &str,
        display: &str,
        priority: Priority,
        epic: &str,
        created_seq: i64,
    ) {
        insert_fixture_item(
            conn,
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

    fn args(epic: Option<&str>) -> Args {
        Args {
            epic: epic.map(str::to_owned),
            quiet: false,
            plan: false,
        }
    }

    #[test]
    fn empty_store_reports_no_ready_ticket() {
        for quiet in [false, true] {
            let store = TmpStore::new("repo");
            seed_store(&store);
            let cwd_path = cwd();
            let mut h = Harness::new(&cwd_path, &store);
            expect_open(&h, &store);
            let code = run_rendered(
                &mut h,
                Args {
                    quiet,
                    ..args(None)
                },
            );
            assert_eq!(code, Exit::Failure);
            assert_eq!(h.stdout, [] as [u8; 0]);
            let stderr = String::from_utf8(h.stderr).unwrap();
            assert!(stderr.contains("tk next: no ready Tickets"));
            assert!(!stderr.contains("Epic"));
        }
    }

    #[test]
    fn prints_highest_priority_ready_ticket_to_stdout() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        seed_ticket(&conn, "low", "tk-1", Priority::P3, 1);
        seed_ticket(&conn, "high", "tk-2", Priority::P0, 2);
        drop(conn);

        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_open(&h, &store);
        let code = run_rendered(&mut h, args(None));
        assert_eq!(code, Exit::Ok);
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert_eq!(stdout.trim(), "tk-2: high");
    }

    #[test]
    fn rationale_lands_on_stderr_when_effective_priority_promotes() {
        for (quiet, expected) in [(false, "tk-1: blocker"), (true, "tk-1")] {
            let store = TmpStore::new("repo");
            let conn = seed_store(&store);
            seed_ticket(&conn, "blocker", "tk-1", Priority::P3, 1);
            seed_ticket_titled(
                &conn,
                "blocked-high",
                "tk-2",
                "Ship\nnow\x1b[31m",
                Priority::P0,
                2,
            );
            insert_dependency(&conn, "blocker", "blocked-high").unwrap();
            seed_ticket(&conn, "ready", "tk-3", Priority::P1, 3);
            drop(conn);

            let cwd_path = cwd();
            let mut h = Harness::new(&cwd_path, &store);
            expect_open(&h, &store);
            let code = run_rendered(
                &mut h,
                Args {
                    quiet,
                    ..args(None)
                },
            );
            assert_eq!(code, Exit::Ok);
            let stdout = String::from_utf8(h.stdout).unwrap();
            let stderr = String::from_utf8(h.stderr).unwrap();
            assert_eq!(stdout, format!("{expected}\n"));
            assert_eq!(
                stderr,
                "tk-1: Effective Priority P0 via tk-2: Ship now\\x1b[31m\n"
            );
        }
    }

    #[test]
    fn default_prints_display_id_and_title() {
        for (styler, expected) in [
            (Styler::plain(), "tk-2: Design comments schema\n"),
            (
                Styler::always(),
                "\x1b[36mtk-2\x1b[39m: Design comments schema\n",
            ),
        ] {
            let store = TmpStore::new("repo");
            let conn = seed_store(&store);
            seed_ticket_titled(
                &conn,
                "ready",
                "tk-2",
                "Design comments schema",
                Priority::P2,
                1,
            );
            drop(conn);

            let cwd_path = cwd();
            let mut h = Harness::new(&cwd_path, &store);
            expect_open(&h, &store);
            let code = run_rendered_with(&mut h, styler, args(None));
            assert_eq!(code, Exit::Ok);
            let stdout = String::from_utf8(h.stdout).unwrap();
            assert_eq!(stdout, expected);
        }
    }

    #[test]
    fn quiet_bypasses_the_styler_even_when_colour_is_forced() {
        for styler in [Styler::plain(), Styler::always()] {
            let store = TmpStore::new("repo");
            let conn = seed_store(&store);
            seed_ticket_titled(
                &conn,
                "ready",
                "tk-2",
                "Design comments schema",
                Priority::P2,
                1,
            );
            drop(conn);

            let cwd_path = cwd();
            let mut h = Harness::new(&cwd_path, &store);
            expect_open(&h, &store);
            let code = run_rendered_with(
                &mut h,
                styler,
                Args {
                    quiet: true,
                    ..args(None)
                },
            );
            assert_eq!(code, Exit::Ok);
            let stdout = String::from_utf8(h.stdout).unwrap();
            assert_eq!(stdout, "tk-2\n");
            assert!(
                !stdout.contains('\u{1b}'),
                "-q must never carry an SGR escape: stdout={stdout:?}"
            );
        }
    }

    #[test]
    fn default_sanitizes_a_title_control_byte() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        seed_ticket_titled(&conn, "ready", "tk-2", "bell\x07ring", Priority::P2, 1);
        drop(conn);

        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_open(&h, &store);
        let code = run_rendered(&mut h, args(None));
        assert_eq!(code, Exit::Ok);
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert_eq!(stdout, "tk-2: bell\\x07ring\n");
    }

    /// A stdout writer that always fails with a chosen [`std::io::ErrorKind`],
    /// standing in for a pipe closed by `| head` (`BrokenPipe`) or a full disk
    /// on a redirect (`StorageFull`).
    struct FailingWriter(std::io::ErrorKind);
    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(self.0, "write failed"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Drive `run` against a stdout that fails with `kind`, returning the
    /// framed exit and whatever reached stderr.
    fn run_with_failing_stdout(
        store: &TmpStore,
        cwd_path: &Path,
        kind: std::io::ErrorKind,
        quiet: bool,
    ) -> (Exit, String) {
        let runner = FakeRunner::new();
        runner.expect(
            &["git", "rev-parse"],
            RunOutput {
                exit_code: 0,
                stdout: store.git_rev_parse_stdout(),
                stderr: Vec::new(),
            },
        );
        crate::store::testing::expect_pointer(&runner);
        let clock = FakeClock::new(1_778_284_800_000);
        let mut rng = StdRng::seed_from_u64(0);
        let mut stdout = FailingWriter(kind);
        let mut stderr: Vec<u8> = Vec::new();
        let mut stdin = std::io::Cursor::new(Vec::new());
        let mut deps = Deps {
            data_root: Some(&store.data_root),
            migration_boundary: |_| Ok(()),
            stdout: &mut stdout,
            stdout_is_terminal: false,
            stdin_is_terminal: || false,
            stderr: &mut stderr,
            stdin: &mut stdin,
            runner: &runner,
            clock: &clock,
            rng: &mut rng,
            cwd: cwd_path,
            styler: Styler::plain(),
        };
        let exit = match run(
            &mut deps,
            Args {
                epic: None,
                quiet,
                plan: false,
            },
        ) {
            Ok(exit) => exit,
            Err(err) => {
                let exit = err.exit();
                err.render(deps.stderr, "next", deps.styler.for_stderr());
                exit
            }
        };
        (exit, String::from_utf8(stderr).unwrap())
    }

    /// A full disk on `tk next > file` must not report success having written
    /// nothing — the shared `cli::write_error` policy turns it into
    /// `Exit::Failure` with a diagnostic, as the sibling read commands do.
    #[test]
    fn non_broken_pipe_write_error_fails_with_a_stderr_diagnostic() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        // An inherited Priority makes `tk next` print the rationale before the
        // write error on stderr.
        seed_ticket_titled(&conn, "blocker", "tk-1", "Unblock the P0", Priority::P3, 1);
        seed_ticket_titled(&conn, "blocked-high", "tk-2", "The P0", Priority::P0, 2);
        insert_dependency(&conn, "blocker", "blocked-high").unwrap();
        drop(conn);

        let cwd_path = cwd();
        for quiet in [false, true] {
            let (exit, stderr) =
                run_with_failing_stdout(&store, &cwd_path, std::io::ErrorKind::StorageFull, quiet);
            assert_eq!(exit, Exit::Failure, "quiet={quiet}");
            let rationale = "tk-1: Effective Priority P0 via tk-2: The P0";
            let diagnostic = "tk next: failed to write output";
            let rationale_offset = stderr
                .find(rationale)
                .expect("write failure must retain the rationale");
            let diagnostic_offset = stderr
                .find(diagnostic)
                .expect("write failure must emit a diagnostic");
            assert!(
                rationale_offset < diagnostic_offset,
                "the rationale precedes the diagnostic: quiet={quiet}, stderr={stderr:?}"
            );
        }
    }

    /// `tk next | head` closes stdout early. That is success (ADR: a consumer
    /// that stopped reading is not a `tk next` failure), and the Effective
    /// Priority rationale must still reach stderr — it is written before the
    /// selection's write error is raised, so a broken pipe cannot cost the
    /// explanation of a non-obvious pick.
    #[test]
    fn broken_pipe_is_success_and_still_writes_the_rationale() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        seed_ticket_titled(&conn, "blocker", "tk-1", "Unblock the P0", Priority::P3, 1);
        seed_ticket_titled(&conn, "blocked-high", "tk-2", "The P0", Priority::P0, 2);
        insert_dependency(&conn, "blocker", "blocked-high").unwrap();
        drop(conn);

        let cwd_path = cwd();
        for quiet in [false, true] {
            let (exit, stderr) =
                run_with_failing_stdout(&store, &cwd_path, std::io::ErrorKind::BrokenPipe, quiet);
            assert_eq!(exit, Exit::Ok, "quiet={quiet}");
            assert!(
                stderr.contains("tk-1: Effective Priority P0 via tk-2: The P0"),
                "quiet={quiet}, stderr={stderr:?}"
            );
        }
    }

    #[test]
    fn epic_scope_selects_a_child_over_a_higher_priority_outsider() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        seed_epic(&conn, "epic", "tk-1", 1);
        seed_child(&conn, "child", "tk-2", Priority::P2, "epic", 2);
        seed_ticket(&conn, "outside", "tk-3", Priority::P0, 3);
        drop(conn);

        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_open(&h, &store);
        let code = run_rendered(&mut h, args(Some("tk-1")));
        assert_eq!(code, Exit::Ok);
        // tk-3 outranks tk-2 globally, but the Epic Scope confines selection.
        assert_eq!(String::from_utf8(h.stdout).unwrap().trim(), "tk-2: child");
    }

    #[test]
    fn epic_scope_with_no_ready_child_names_the_epic_in_the_empty_message() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        seed_epic(&conn, "epic", "tk-1", 1);
        seed_child(&conn, "blocked-child", "tk-2", Priority::P0, "epic", 2);
        seed_ticket(&conn, "blocker", "tk-3", Priority::P0, 3);
        insert_dependency(&conn, "blocker", "blocked-child").unwrap();
        // A ready Ticket outside the Epic must not rescue the empty result.
        seed_ticket(&conn, "outside", "tk-4", Priority::P0, 4);
        drop(conn);

        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_open(&h, &store);
        let code = run_rendered(&mut h, args(Some("tk-1")));
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains("tk next: no ready Tickets in Epic tk-1"),
            "stderr={stderr:?}"
        );
    }

    #[test]
    fn unknown_scope_value_renders_typed_error() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_open(&h, &store);
        let code = run_rendered(&mut h, args(Some("vanished")));
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains("tk next: scope 'vanished' is not a known Display ID or Alias"),
            "stderr={stderr:?}"
        );
    }

    #[test]
    fn ticket_scope_is_rejected_as_not_an_epic() {
        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        seed_ticket(&conn, "t1", "tk-1", Priority::P2, 1);
        drop(conn);

        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_open(&h, &store);
        let code = run_rendered(&mut h, args(Some("tk-1")));
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(
            stderr.contains(
                "tk next: scope 'tk-1' is neither an Epic nor a Ticket that holds Tickets"
            ),
            "stderr={stderr:?}"
        );
    }
}
