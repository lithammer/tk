//! `tk add` — create a local Ticket or Epic from git-commit-style input.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use clap::Args as ClapArgs;
use tempfile::TempDir;

use crate::cli::{CommandError, Deps, Exit};
use crate::commands::{input, message, resolver};
use crate::domain::effort::Effort;
use crate::domain::priority::Priority;
use crate::domain::ticket_kind::TicketKind;
use crate::store::repository::create::{
    self, CreateError, CreateLocalEpicInput, CreateLocalTicketInput, NewTicketSelection,
};

const DRAFT_FILE: &str = "message.md";

/// Flags for `tk add`.
#[derive(Debug, ClapArgs)]
pub struct Args {
    /// Message paragraph; repeatable (-m title -m body ...). Conflicts with -F.
    #[arg(
        short = 'm',
        long = "message",
        value_name = "MESSAGE",
        conflicts_with = "file"
    )]
    pub message: Vec<String>,
    /// Read the message from a file, or '-' for stdin.
    #[arg(short = 'F', long = "file", value_name = "PATH")]
    pub file: Option<String>,
    /// Create a bug Ticket (conflicts with --epic).
    #[arg(long, conflicts_with = "epic")]
    pub bug: bool,
    /// Create an Epic (conflicts with --bug, --priority, --effort, --parent).
    #[arg(long, conflicts_with_all = ["bug", "priority", "effort", "parent"])]
    pub epic: bool,
    /// Place the new Ticket under an Epic or Ticket by Display ID or Alias.
    #[arg(short = 'P', long, value_name = "CONTAINER")]
    pub parent: Option<String>,
    /// Set Priority (P0..P3). Tickets only.
    #[arg(short = 'p', long, value_name = "PRIORITY")]
    pub priority: Option<Priority>,
    /// Set Effort (low, medium, high). Tickets only.
    #[arg(long, value_name = "EFFORT")]
    pub effort: Option<Effort>,
    /// Capture the Ticket for evaluation before it is suitable to take on.
    #[arg(long, conflicts_with = "epic")]
    pub triage: bool,
}

pub fn run(deps: &mut Deps<'_>, args: Args) -> Result<Exit, CommandError> {
    // Keep the Store unlocked while the editor is open.
    let (message, draft_dir) = read_message(deps, &args)?;
    let mut result = create_item(deps, &args, &message);
    if let (Err(error), Some(dir)) = (&mut result, draft_dir) {
        let path = dir.keep().join(DRAFT_FILE);
        let body = match error {
            CommandError::Failure { body, .. } | CommandError::Usage { body } => body,
        };
        let _ = write!(
            body,
            "\nEditor draft kept at {}\nFix the error and retry with -F using that path and your other options.",
            path.display()
        );
    }
    result
}

/// Create the Item and release the Store lock before the confirmation can block on stdout.
fn create_item(
    deps: &mut Deps<'_>,
    args: &Args,
    message: &message::ParsedMessage,
) -> Result<Exit, CommandError> {
    // Check here so a long title leaves the editor draft intact.
    input::check_title_length(&message.title)?;
    let mut store = resolver::open_for_command(deps)?;

    let parent_id = match args.parent.as_deref() {
        Some(arg) => match resolver::resolve(&store, arg) {
            Ok(parent) => Some(parent.id),
            Err(resolver::ResolveError::NotFound) => {
                return Err(CommandError::failure(format!(
                    "parent '{arg}' is not a known Display ID or Alias"
                )));
            }
            Err(resolver::ResolveError::Storage(err)) => {
                return Err(resolver::storage_error(&err));
            }
        },
        None => None,
    };

    if args.epic {
        let epic = create::create_local_epic(
            &mut store,
            deps.clock,
            deps.rng,
            CreateLocalEpicInput {
                title: &message.title,
                body: &message.body,
            },
        )
        .map_err(|err| create_error(&err))?;
        drop(store);
        let _ = writeln!(
            deps.stdout,
            "Created Epic: {} - {}",
            epic.display_id, epic.title
        );
        let _ = writeln!(deps.stdout, "Status: {}", epic.status);
        return Ok(Exit::Ok);
    }

    let kind = if args.bug {
        TicketKind::Bug
    } else {
        TicketKind::Task
    };
    let selection = if args.triage {
        NewTicketSelection::Triage
    } else {
        NewTicketSelection::Accepted
    };
    let ticket = create::create_local_ticket(
        &mut store,
        deps.clock,
        deps.rng,
        CreateLocalTicketInput {
            kind,
            selection,
            priority: args.priority,
            effort: args.effort,
            parent_id: parent_id.as_deref(),
            title: &message.title,
            body: &message.body,
        },
    )
    .map_err(|err| create_error(&err))?;
    drop(store);

    let _ = writeln!(
        deps.stdout,
        "Created Ticket: {} - {}",
        ticket.display_id, ticket.title
    );
    let _ = writeln!(deps.stdout, "Kind: {}", ticket.kind);
    let _ = writeln!(
        deps.stdout,
        "Priority: {}",
        ticket.priority.map_or("unset", Priority::text)
    );
    if args.triage {
        let _ = writeln!(deps.stdout, "Selection: {}", ticket.selection_state);
    }
    if let Some(effort) = ticket.effort {
        let _ = writeln!(deps.stdout, "Effort: {effort}");
    }
    let _ = writeln!(deps.stdout, "Status: {}", ticket.status);
    if let Some(display_id) = ticket.parent_display_id {
        let _ = writeln!(deps.stdout, "Parent: {display_id}");
    }
    Ok(Exit::Ok)
}

fn read_message(
    deps: &mut Deps<'_>,
    args: &Args,
) -> Result<(message::ParsedMessage, Option<TempDir>), CommandError> {
    let (text, draft_dir) = match (args.message.as_slice(), args.file.as_deref()) {
        ([], Some(path)) => (input::read_file_or_stdin(deps, path, "message")?, None),
        ([], None) if deps.stdout_is_terminal && (deps.stdin_is_terminal)() => {
            let (text, dir) = read_editor_draft(deps.cwd)?;
            (text, Some(dir))
        }
        ([], None) => {
            return Err(CommandError::usage(
                "a message is required without terminal input and output (use -m, -F <path>, or -F -)",
            ));
        }
        (paragraphs, _) => (paragraphs.join("\n\n"), None),
    };
    let message = message::parse(&text).map_err(CommandError::failure)?;
    Ok((message, draft_dir))
}

/// The returned directory owns the draft and any backups the editor leaves beside it.
fn read_editor_draft(cwd: &Path) -> Result<(String, TempDir), CommandError> {
    let mut command = editor_command()?;
    let mut builder = tempfile::Builder::new();
    builder.prefix("tk-add-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = builder
        .tempdir()
        .map_err(|err| CommandError::failure(format!("failed to create editor draft: {err}")))?;
    let draft_path = dir.path().join(DRAFT_FILE);
    fs::write(&draft_path, [])
        .map_err(|err| CommandError::failure(format!("failed to create editor draft: {err}")))?;
    let status = command
        .arg(draft_path.as_os_str())
        .current_dir(cwd)
        .status()
        .map_err(|err| {
            let editor = command.get_program().to_string_lossy();
            CommandError::failure(format!("failed to start editor '{editor}': {err}"))
        })?;
    if !status.success() {
        let editor = command.get_program().to_string_lossy();
        return Err(CommandError::failure(format!(
            "editor '{editor}' failed ({status})"
        )));
    }
    let text = fs::read_to_string(&draft_path)
        .map_err(|err| CommandError::failure(format!("failed to read editor draft: {err}")))?;
    Ok((text, dir))
}

fn editor_command() -> Result<Command, CommandError> {
    for name in ["VISUAL", "EDITOR"] {
        let value = match env::var(name) {
            Ok(value) if !value.trim().is_empty() => value,
            Ok(_) | Err(env::VarError::NotPresent) => continue,
            Err(env::VarError::NotUnicode(_)) => {
                return Err(CommandError::failure(format!("{name} must be UTF-8")));
            }
        };
        let words = shlex::split(&value)
            .ok_or_else(|| CommandError::failure(format!("invalid quoting in {name}")))?;
        let Some((program, args)) = words
            .split_first()
            .filter(|(program, _)| !program.is_empty())
        else {
            return Err(CommandError::failure(format!("{name} must name an editor")));
        };
        let mut command = Command::new(program);
        command.args(args);
        return Ok(command);
    }
    Ok(Command::new(if cfg!(windows) {
        "notepad.exe"
    } else {
        "vi"
    }))
}

fn create_error(err: &CreateError) -> CommandError {
    match err {
        CreateError::Sqlite(err) => resolver::storage_error(err),
        CreateError::Sequence(err) => {
            CommandError::failure(format!("Repository Store corruption: {err}"))
        }
        CreateError::Containment(err) => resolver::containment_error(err),
        CreateError::DisplayPrefixMissing => CommandError::failure(
            "Repository Store is missing the display_prefix seed (run 'tk init')",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testing::{Harness, cwd, expect_git, seed_store};
    use crate::domain::origin::Origin;
    use crate::store::testing::TmpStore;

    /// Drive `run` and frame any returned error as the dispatch seam does
    /// (`tk add: <body>`), so a test asserts the framed bytes.
    fn run_rendered(h: &mut Harness<'_>, args: Args) -> Exit {
        let mut deps = h.deps();
        match run(&mut deps, args) {
            Ok(exit) => exit,
            Err(err) => {
                let exit = err.exit();
                err.render(deps.stderr, "add", deps.styler.for_stderr());
                exit
            }
        }
    }

    fn args_with(message: Vec<String>) -> Args {
        Args {
            message,
            file: None,
            bug: false,
            epic: false,
            parent: None,
            priority: None,
            effort: None,
            triage: false,
        }
    }

    #[test]
    fn creates_a_local_ticket_with_minimal_message() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        let code = run_rendered(&mut h, args_with(vec!["Ship it".into()]));
        assert_eq!(code, Exit::Ok);
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert!(stdout.contains("Created Ticket: tk-1 - Ship it"));
        assert!(stdout.contains("Kind: task"));
        assert!(stdout.contains("Priority: unset"));
        assert!(stdout.contains("Status: open"));
    }

    #[test]
    fn bug_flag_creates_a_bug_ticket() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        let mut a = args_with(vec!["Crash on click".into()]);
        a.bug = true;
        let code = run_rendered(&mut h, a);
        assert_eq!(code, Exit::Ok);
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert!(stdout.contains("Kind: bug"));
    }

    #[test]
    fn triage_flag_creates_an_unranked_triage_ticket() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        let mut a = args_with(vec!["Investigate flaky test".into()]);
        a.triage = true;
        a.bug = true; // a triage bug is valid (ADR-0027)
        let code = run_rendered(&mut h, a);
        assert_eq!(code, Exit::Ok, "stderr={:?}", String::from_utf8(h.stderr));
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert!(stdout.contains("Kind: bug"));
        assert!(stdout.contains("Selection: triage"), "stdout={stdout:?}");
        assert!(stdout.contains("Priority: unset"), "stdout={stdout:?}");
    }

    #[test]
    fn epic_flag_creates_an_epic_without_priority_or_kind() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        let mut a = args_with(vec!["Big work".into()]);
        a.epic = true;
        let code = run_rendered(&mut h, a);
        assert_eq!(code, Exit::Ok);
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert!(stdout.contains("Created Epic: tk-1 - Big work"));
        assert!(!stdout.contains("Priority:"));
        assert!(!stdout.contains("Kind:"));
    }

    #[test]
    fn parent_flag_renders_the_epic_confirmation() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();

        // First create an epic.
        {
            let mut h = Harness::with_seed(&cwd_path, &store, 7);
            expect_git(&h, &store);
            let mut a = args_with(vec!["Epic".into()]);
            a.epic = true;
            assert_eq!(run_rendered(&mut h, a), Exit::Ok);
        }

        // Then a child ticket referencing it. Distinct seed so the internal
        // 128-bit id doesn't collide with the epic's.
        let mut h = Harness::with_seed(&cwd_path, &store, 11);
        expect_git(&h, &store);
        let mut a = args_with(vec!["Child ticket".into()]);
        a.parent = Some("tk-1".into());
        let code = run_rendered(&mut h, a);
        let stderr = String::from_utf8(h.stderr.clone()).unwrap();
        let stdout = String::from_utf8(h.stdout.clone()).unwrap();
        assert_eq!(code, Exit::Ok, "stderr={stderr:?} stdout={stdout:?}");
        assert!(stdout.contains("Created Ticket: tk-2"));
        assert!(stdout.contains("Parent: tk-1"));
    }

    #[test]
    fn parent_confirmation_uses_the_display_id_after_detach() {
        use std::cell::Cell;

        use crate::clock::{Clock, format_iso};
        use crate::commands::testing::CLOCK_MS;
        use crate::store::repository::{Store, detach};
        use crate::store::testing::{FixtureItem, insert_fixture_item};

        struct DetachBeforeWrite(Cell<Option<Store>>);

        impl Clock for DetachBeforeWrite {
            fn now_ms(&self) -> i64 {
                // Detach between lookup and creation to catch a stale Display ID
                // in the confirmation.
                if let Some(mut store) = self.0.take() {
                    detach::detach(&mut store, "gh-42", None, &format_iso(CLOCK_MS)).unwrap();
                }
                CLOCK_MS
            }
        }

        let store = TmpStore::new("repo");
        let conn = seed_store(&store);
        insert_fixture_item(
            &conn,
            FixtureItem {
                id: "parent",
                display: "gh-42",
                title: "Parent",
                origin: Origin::Backend,
                backend_kind: Some("github"),
                backend_key: Some("https://github.com/o/r/issues/42"),
                created_seq: 10,
                ..FixtureItem::default()
            },
        )
        .unwrap();
        let clock = DetachBeforeWrite(Cell::new(Some(Store::for_test(conn))));
        let cwd_path = cwd();
        let mut h = Harness::new(&cwd_path, &store);
        expect_git(&h, &store);
        let mut deps = h.deps();
        deps.clock = &clock;
        let args = ["add", "--parent", "gh-42", "-m", "Child"].map(str::to_owned);
        assert_eq!(crate::cli::run_argv(deps, &args).unwrap(), Exit::Ok);
        let receipt = h.out();
        assert!(
            receipt.lines().any(|line| line == "Parent: tk-1"),
            "{receipt}"
        );
        let db = rusqlite::Connection::open(store.db_path()).unwrap();
        let parent: String = db
            .query_row(
                "select container_id from items where display_value = 'tk-2'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(parent, "parent");
    }

    #[test]
    fn unknown_parent_reports_typed_error() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        let mut a = args_with(vec!["Title".into()]);
        a.parent = Some("nope".into());
        let code = run_rendered(&mut h, a);
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(stderr.contains("tk add: parent 'nope' is not a known Display ID or Alias"));
    }

    #[test]
    fn a_ticket_holds_a_ticket_but_not_a_third_level() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();

        for (seed, title, parent) in [(7, "Container", None), (11, "Held", Some("tk-1"))] {
            let mut h = Harness::with_seed(&cwd_path, &store, seed);
            expect_git(&h, &store);
            let mut a = args_with(vec![title.into()]);
            a.parent = parent.map(Into::into);
            assert_eq!(run_rendered(&mut h, a), Exit::Ok);
        }

        // tk-2 is held by tk-1, so a Ticket held by a Ticket holds nothing.
        let mut h = Harness::with_seed(&cwd_path, &store, 13);
        expect_git(&h, &store);
        let mut a = args_with(vec!["Third level".into()]);
        a.parent = Some("tk-2".into());
        assert_eq!(run_rendered(&mut h, a), Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(stderr.contains(
            "tk add: tk-2 is held by Ticket tk-1, and a Ticket held by a Ticket holds nothing"
        ));
    }

    #[test]
    fn empty_message_reports_failure() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        expect_git(&h, &store);
        let code = run_rendered(&mut h, args_with(vec!["   ".into()]));
        assert_eq!(code, Exit::Failure);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(stderr.contains("tk add: message is empty"));
    }

    #[test]
    fn missing_message_returns_usage_error() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        let code = run_rendered(&mut h, args_with(vec![]));
        assert_eq!(code, Exit::Usage);
        let stderr = String::from_utf8(h.stderr).unwrap();
        assert!(stderr.contains("tk add: a message is required"));
    }

    #[test]
    fn repeated_message_flags_preserve_body_paragraphs() {
        let cwd_path = cwd();
        let mut h = Harness::without_store(&cwd_path);
        let args = args_with(vec!["Title".into(), "Body p1".into(), "Body p2".into()]);
        let (message, _) = read_message(&mut h.deps(), &args).unwrap();
        assert_eq!(message.title, "Title");
        assert_eq!(message.body, "Body p1\n\nBody p2");
    }

    #[test]
    fn parses_stdin_for_dash_path() {
        let cwd_path = cwd();
        let mut h = Harness::without_store(&cwd_path);
        h.stdin = std::io::Cursor::new(b"From stdin\n\nBody".to_vec());
        let mut args = args_with(vec![]);
        args.file = Some("-".into());
        let (message, _) = read_message(&mut h.deps(), &args).unwrap();
        assert_eq!(message.title, "From stdin");
        assert_eq!(message.body, "Body");
    }

    #[test]
    fn stdin_message_via_dash_path() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd_path = cwd();
        let mut h = Harness::with_seed(&cwd_path, &store, 7);
        h.stdin = std::io::Cursor::new(b"From stdin\n\nBody p".to_vec());
        expect_git(&h, &store);
        let mut a = args_with(vec![]);
        a.file = Some("-".into());
        let code = run_rendered(&mut h, a);
        assert_eq!(code, Exit::Ok);
        let stdout = String::from_utf8(h.stdout).unwrap();
        assert!(stdout.contains("Created Ticket: tk-1 - From stdin"));
    }
}
