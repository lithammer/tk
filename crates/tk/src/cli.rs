//! Top-level CLI dispatch and shared dependencies.
//!
//! Commands receive their dependencies through `Deps` so tests can
//! substitute I/O, time, and subprocess results without changing the
//! process environment.
//!
//! Dispatch + help/version/usage rendering are owned by `clap`'s derive API.
//! Adding a new command is a matter of appending a variant to `Command` and
//! a handler in [`commands`]; clap takes care of `--help`, `-h`, `--version`,
//! `-V`, and suggestion-style errors on typos.

use std::io::{self, Read, Write};
use std::path::Path;

use clap::{CommandFactory, Parser, Subcommand};
use rand::Rng;

use crate::clock::Clock;
use crate::commands;
use crate::proc::ProcRunner;
use crate::render::Styler;
use crate::render::palette;
use crate::render::styler::SubStyler;

/// Process exit status returned by every command handler.
///
/// Exit codes are part of the CLI contract. Commands return a semantic
/// variant and the process boundary maps it to [`std::process::ExitCode`].
///
/// - [`Exit::Ok`] (`0`) — success.
/// - [`Exit::Failure`] (`1`) — a command failure.
///   Dispatch frames diagnostics carried by [`CommandError`]. A command
///   can also report a failed workflow through its normal output.
/// - [`Exit::NoMatch`] (`1`) — no result. During an upgrade, `tk grep` can
///   print a Store Backup notice on stderr (ADR-0048).
/// - [`Exit::Usage`] (`2`) — a usage error (bad flags / arguments), including
///   clap's own parse failures.
/// - [`Exit::Internal`] (`3`) — startup failed before dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Ok,
    Failure,
    NoMatch,
    Usage,
    Internal,
}

impl Exit {
    /// The frozen process exit code this status maps to.
    #[must_use]
    pub fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Failure | Self::NoMatch => 1,
            Self::Usage => 2,
            Self::Internal => 3,
        }
    }
}

/// A command diagnostic with its exit disposition.
///
/// [`run_argv`] supplies the `tk <command>:` frame. Keep the message body
/// verbatim in the owning error so a reader can find it by exact-string search.
#[derive(Debug)]
pub enum CommandError {
    /// Operation failed (exit 1). `tail` carries a subprocess's own stderr
    /// forwarded verbatim as a separate line after tk's frame (bytes, because
    /// a subprocess's stderr is not guaranteed UTF-8).
    Failure { body: String, tail: Option<Vec<u8>> },
    /// Command invoked incorrectly (exit 2). Caught during argument validation,
    /// before any subprocess runs — so a usage error never forwards a tail.
    Usage { body: String },
}

impl CommandError {
    /// An operation failure (exit 1) carrying `body` as its message line.
    pub fn failure(body: impl std::fmt::Display) -> Self {
        Self::Failure {
            body: body.to_string(),
            tail: None,
        }
    }

    /// An operation failure (exit 1) whose frame is followed by a subprocess's
    /// own stderr, forwarded verbatim. `tail` is written after tk's frame and
    /// is never styled — it is the subprocess's voice. The caller includes any
    /// trailing newline it wants in `tail`; [`render`](Self::render) writes the
    /// bytes as-is.
    pub fn failure_with_tail(body: impl std::fmt::Display, tail: Vec<u8>) -> Self {
        Self::Failure {
            body: body.to_string(),
            tail: Some(tail),
        }
    }

    /// A usage error (exit 2) carrying `body` as its message line.
    pub fn usage(body: impl std::fmt::Display) -> Self {
        Self::Usage {
            body: body.to_string(),
        }
    }

    /// The exit code this failure maps to.
    #[must_use]
    pub fn exit(&self) -> Exit {
        match self {
            Self::Failure { .. } => Exit::Failure,
            Self::Usage { .. } => Exit::Usage,
        }
    }

    /// Style only the prefix. Pass the body and subprocess tail through unchanged.
    /// Use an empty command for the bare `tk:` prefix on help and version write errors.
    pub fn render<W: Write + ?Sized>(&self, stderr: &mut W, command: &str, styler: SubStyler) {
        let (open, close) = styler.delimiters(palette::ErrorLabel);
        let space = if command.is_empty() { "" } else { " " };
        let (body, tail) = match self {
            Self::Failure { body, tail } => (body, tail.as_deref()),
            Self::Usage { body } => (body, None),
        };
        let _ = writeln!(stderr, "{open}tk{space}{command}:{close} {body}");
        if let Some(tail) = tail {
            let _ = stderr.write_all(tail);
        }
    }
}

/// Dependencies shared by every command. Holds borrowed I/O streams and trait
/// objects for the determinism seams (`runner`, `clock`, `rng`).
///
/// `rng` is `&mut dyn rand::Rng` — the low-level dyn-compatible trait in
/// `rand_core` 0.10 (its `RngCore` alias still exists as a marker `trait
/// RngCore: Rng {}`, but `Rng` is the primary surface). The convenience
/// `RngExt` trait is not object-safe and is auto-derived for any `Rng`
/// implementor, so commands can call `gen_range` etc. on `*deps.rng` once a
/// caller imports the extension trait.
pub struct Deps<'a> {
    /// [`run_argv`] checks for write errors after the command returns.
    pub stdout: &'a mut dyn Write,
    pub stdout_is_terminal: bool,
    pub stderr: &'a mut dyn Write,
    /// Reads content supplied on stdin, for example with `tk add -F -`.
    pub stdin: &'a mut dyn Read,
    /// Check whether `stdin` is a terminal. The editor inherits that stream.
    pub stdin_is_terminal: fn() -> bool,
    pub runner: &'a dyn ProcRunner,
    pub clock: &'a dyn Clock,
    pub rng: &'a mut dyn Rng,
    /// Platform-local data root; tests supply an isolated absolute path.
    pub data_root: Option<&'a Path>,
    pub cwd: &'a Path,
    /// Resolved per-stream colour choice. Commands emitting
    /// styled output reach for `deps.styler.for_stdout()` /
    /// `for_stderr()` and let the returned `SubStyler` gate emission.
    /// The choice is resolved once at process startup from `NO_COLOR`,
    /// `CLICOLOR_FORCE`, and per-stream `IsTerminal`; command handlers
    /// never re-resolve it.
    pub styler: Styler,
}

/// Top-level argument parser.
///
/// `version = env!("TK_VERSION_STRING")` makes `tk --version` emit
/// `v<version> (<triple>)` — the shape `tk self-update`'s smoke
/// verification (ADR-0013) scans for the embedded tag and triple as whole
/// tokens. `build.rs` injects `TK_VERSION_STRING` from the release tag
/// (`TK_VERSION`, per ADR-0030); the dev-build refusal branch in
/// `commands::self_update` keys off the `dev` triple sentinel.
#[derive(Debug, Parser)]
#[command(
    name = "tk",
    version = env!("TK_VERSION_STRING"),
    about = "Repository-local work tracker",
    long_about = "Repository-local work tracker",
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Uses the same clap definitions as argument parsing.
#[must_use]
pub fn command() -> clap::Command {
    Cli::command()
}

/// Subcommand registry. Add a variant here and a module under [`commands`]
/// to land a new command.
#[derive(Debug, Subcommand)]
enum Command {
    /// Create a local Ticket or Epic.
    ///
    /// The first nonblank paragraph becomes the title. Its 256-character limit
    /// includes the spaces tk inserts between lines.
    ///
    /// If stdin and stdout are terminals, omit -m and -F to open an editor.
    Add(commands::add::Args),
    /// Accept a triage Ticket into ranked, selectable work.
    Accept(commands::accept::Args),
    /// Hold an accepted Ticket out of automatic selection, keeping its Priority.
    Park(commands::park::Args),
    /// Return a parked Ticket to accepted, selectable work.
    Unpark(commands::unpark::Args),
    /// Initialize the Repository Store for the current Git repository.
    ///
    /// The Store lives in your user data directory outside the checkout.
    /// If the association breaks, tk init can repair a uniquely identified
    /// Vacant Store or show ranked evidence and recovery commands.
    ///
    /// Attachment requires valid metadata and a readable database.
    /// If another repository still owns the Store, release its pointer first.
    /// Both --attach and --new refuse a healthy association.
    ///
    /// Starting with v0.17.0, tk refuses legacy Stores and unfinished migrations.
    /// To start or resume migration, stop all tk processes and run tk init
    /// with v0.16.0 in the original repository. Use the same data directory
    /// on retry. Keep other tk processes stopped until cleanup finishes.
    /// If init fails or migration.json remains beside tk.db after success,
    /// keep all copies and records for manual recovery.
    Init(commands::init::Args),
    /// Render the Repository Store List Tree.
    List(commands::list::Args),
    /// Select the next ready Ticket.
    Next(commands::next::Args),
    /// Inspect and edit the current local Plan.
    Plan(commands::plan::Args),
    /// Render one Ticket or Epic with current state.
    Show(commands::show::Args),
    /// Find Tickets and Epics by a title substring.
    Search(commands::search::Args),
    /// Search title and body text for a regular expression; show context by default.
    Grep(commands::grep::Args),
    /// Update the title, body, priority, effort, or parent of a Ticket or Epic.
    Update(commands::update::Args),
    /// Mark a Ticket or Epic active.
    Start(commands::start::Args),
    /// Return a Ticket or Epic to open.
    Stop(commands::stop::Args),
    /// Close a Ticket or Epic.
    Done(commands::done::Args),
    /// Add a Dependency or an External Blocker.
    Block(commands::block::Args),
    /// Remove a Dependency or resolve an External Blocker.
    Unblock(commands::unblock::Args),
    /// Print the agent workflow briefing.
    Prime(commands::prime::Args),
    /// Print or install the tk manpage.
    Manpage(commands::manpage::Args),
    /// Replace the running tk binary with the latest release.
    SelfUpdate(commands::self_update::Args),
    /// Configure the Primary Backend.
    Remote(commands::remote::Args),
    /// Pull Backend changes and apply queued Mutations.
    ///
    /// Jira sync closes issues and applies title, body, and Priority edits.
    /// See the update section of tk(1) for the Markdown subset.
    Sync(commands::sync::Args),
    /// Promote a Local Ticket or Epic through the configured Remote.
    Promote(commands::promote::Args),
    /// Adopt an existing Backend issue into the local working set.
    Adopt(commands::adopt::Args),
    /// Keep a Backend Item as local work without changing the Backend object.
    Detach(commands::detach::Args),
}

/// Pass `argv` without the leading `tk`. Report command errors before stdout
/// errors. A broken pipe preserves the command's status. Other write or flush
/// errors turn [`Exit::Ok`] into [`Exit::Failure`].
#[must_use]
pub fn run_argv(deps: Deps<'_>, argv: &[String]) -> Exit {
    let argv = std::iter::once("tk").chain(argv.iter().map(String::as_str));
    let Deps {
        stdout,
        stderr,
        stdin,
        rng,
        ..
    } = deps;
    let mut stdout = CommandOutput {
        inner: stdout,
        state: OutputState::Untouched,
    };
    let mut command_deps = Deps {
        stdout: &mut stdout,
        stderr,
        stdin,
        rng,
        ..deps
    };
    let (command, result) = match Cli::try_parse_from(argv) {
        Ok(cli) => dispatch(&mut command_deps, cli.command),
        Err(err) => ("", Ok(render_clap_error(command_deps, &err))),
    };
    let styler = deps.styler.for_stderr();
    let exit = match result {
        Ok(exit) => exit,
        Err(err) => {
            err.render(stderr, command, styler);
            err.exit()
        }
    };
    if let Err(err) = stdout.finish()
        && err.kind() != io::ErrorKind::BrokenPipe
    {
        CommandError::failure(format!("failed to write output\n{err}"))
            .render(stderr, command, styler);
        if exit == Exit::Ok {
            return Exit::Failure;
        }
    }
    exit
}

fn dispatch(deps: &mut Deps<'_>, command: Command) -> (&'static str, Result<Exit, CommandError>) {
    match command {
        Command::Add(args) => ("add", commands::add::run(deps, args)),
        Command::Accept(args) => ("accept", commands::accept::run(deps, args)),
        Command::Park(args) => ("park", commands::park::run(deps, args)),
        Command::Unpark(args) => ("unpark", commands::unpark::run(deps, args)),
        Command::Init(args) => ("init", commands::init::run(deps, args)),
        Command::List(args) => ("list", commands::list::run(deps, args)),
        Command::Next(args) => ("next", commands::next::run(deps, args)),
        Command::Plan(args) => ("plan", commands::plan::run(deps, args)),
        Command::Show(args) => ("show", commands::show::run(deps, args)),
        Command::Search(args) => ("search", commands::search::run(deps, args)),
        Command::Grep(args) => ("grep", commands::grep::run(deps, args)),
        Command::Update(args) => ("update", commands::update::run(deps, args)),
        Command::Start(args) => ("start", commands::start::run(deps, args)),
        Command::Stop(args) => ("stop", commands::stop::run(deps, args)),
        Command::Done(args) => ("done", commands::done::run(deps, args)),
        Command::Block(args) => ("block", commands::block::run(deps, args)),
        Command::Unblock(args) => ("unblock", commands::unblock::run(deps, args)),
        Command::Prime(args) => ("prime", commands::prime::run(deps, args)),
        Command::Manpage(args) => ("manpage", commands::manpage::run(deps, args)),
        Command::SelfUpdate(args) => ("self-update", commands::self_update::run(deps, args)),
        Command::Remote(args) => ("remote", commands::remote::run(deps, args)),
        Command::Sync(args) => commands::sync::run(deps, args),
        Command::Promote(args) => ("promote", commands::promote::run(deps, args)),
        Command::Adopt(args) => ("adopt", commands::adopt::run(deps, args)),
        Command::Detach(args) => ("detach", commands::detach::run(deps, args)),
    }
}

/// Let callers retry [`io::ErrorKind::Interrupted`]. Keep the first other
/// error for the diagnostic. Later writes return its kind without touching stdout.
struct CommandOutput<'a> {
    inner: &'a mut dyn Write,
    state: OutputState,
}

enum OutputState {
    Untouched,
    Written,
    Failed(io::Error),
}

impl Write for CommandOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let OutputState::Failed(err) = &self.state {
            return Err(err.kind().into());
        }
        let err = match self.inner.write(buf) {
            Ok(0) if !buf.is_empty() => io::ErrorKind::WriteZero.into(),
            Ok(n) if n > 0 => {
                self.state = OutputState::Written;
                return Ok(n);
            }
            Err(err) if err.kind() != io::ErrorKind::Interrupted => err,
            result => return result,
        };
        let kind = err.kind();
        self.state = OutputState::Failed(err);
        Err(kind.into())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl CommandOutput<'_> {
    fn finish(self) -> io::Result<()> {
        match self.state {
            OutputState::Untouched => Ok(()),
            OutputState::Written => self.inner.flush(),
            OutputState::Failed(err) => Err(err),
        }
    }
}

/// Clap reports help and version requests through its error path.
fn render_clap_error(deps: Deps<'_>, err: &clap::Error) -> Exit {
    use clap::error::ErrorKind;
    let Deps { stdout, stderr, .. } = deps;
    let message = err.render().to_string();
    match err.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
            let _ = stdout.write_all(message.as_bytes());
            Exit::Ok
        }
        _ => {
            let _ = stderr.write_all(message.as_bytes());
            Exit::Usage
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::testing::{Harness, cwd, expect_git, seed_store};
    use crate::render::ColorChoice;
    use crate::store::testing::TmpStore;

    #[test]
    fn flush_failure_only_affects_commands_that_wrote_output() {
        struct FlushFails;

        impl Write for FlushFails {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::StorageFull.into())
            }
        }

        let store = TmpStore::new("repo");
        let cwd = cwd();
        for initialized in [false, true] {
            if initialized {
                seed_store(&store);
            }
            let mut h = Harness::new(&cwd, &store);
            expect_git(&h, &store);
            let mut deps = h.deps();
            let mut stdout = FlushFails;
            deps.stdout = &mut stdout;
            let exit = run_argv(deps, &["prime".into()]);
            if initialized {
                assert_eq!(exit, Exit::Failure);
                assert!(h.err().contains("tk prime: failed to write output"));
            } else {
                assert_eq!(exit, Exit::Ok);
                assert_eq!(h.err(), "");
            }
        }
    }

    #[test]
    fn interrupted_write_can_retry_but_the_first_failure_is_preserved() {
        struct ShortWriter(std::array::IntoIter<io::Result<usize>, 3>);

        impl Write for ShortWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.next().unwrap_or(Ok(buf.len()))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        for (last_write, kind) in [
            (Ok(0), io::ErrorKind::WriteZero),
            (
                Err(io::Error::other("quota exceeded")),
                io::ErrorKind::Other,
            ),
        ] {
            let writes = [Err(io::ErrorKind::Interrupted.into()), Ok(1), last_write];
            let mut output = CommandOutput {
                inner: &mut ShortWriter(writes.into_iter()),
                state: OutputState::Untouched,
            };
            assert_eq!(
                output.write(b"ab").unwrap_err().kind(),
                io::ErrorKind::Interrupted
            );
            assert_eq!(output.write(b"ab").unwrap(), 1);
            assert_eq!(output.write(b"b").unwrap_err().kind(), kind);
            assert_eq!(output.write(b"x").unwrap_err().kind(), kind);
            let failure = output.finish().unwrap_err();
            assert_eq!(failure.kind(), kind);
            if kind == io::ErrorKind::Other {
                assert_eq!(failure.to_string(), "quota exceeded");
            }
        }
    }

    #[test]
    fn failure_prefix_uses_stderr_color_choice() {
        for stdout in [ColorChoice::Always, ColorChoice::Never] {
            for stderr in [ColorChoice::Always, ColorChoice::Never] {
                let store = TmpStore::new("repo");
                seed_store(&store);
                let cwd = cwd();
                let mut h = Harness::new(&cwd, &store);
                expect_git(&h, &store);
                let args = ["sync", "log", "7"].map(str::to_owned);

                let exit = run_argv(h.deps_with(Styler { stdout, stderr }), &args);

                assert_eq!(exit, Exit::Failure);
                assert_eq!(h.stdout, [] as [u8; 0]);
                assert_eq!(
                    h.err(),
                    match stderr {
                        ColorChoice::Always => {
                            "\x1b[1m\x1b[31mtk sync log:\x1b[39m\x1b[22m Mutation 7 not found\n"
                        }
                        ColorChoice::Never => "tk sync log: Mutation 7 not found\n",
                    }
                );
            }
        }
    }

    #[test]
    fn usage_error_styles_only_its_prefix() {
        let store = TmpStore::new("repo");
        let cwd = cwd();
        let mut h = Harness::new(&cwd, &store);
        let args = ["grep", ""].map(str::to_owned);

        let exit = run_argv(h.deps_with(Styler::always()), &args);

        assert_eq!(exit, Exit::Usage);
        assert_eq!(h.stdout, [] as [u8; 0]);
        assert_eq!(
            h.err(),
            "\x1b[1m\x1b[31mtk grep:\x1b[39m\x1b[22m pattern must not be empty\n"
        );
    }

    #[test]
    fn styled_error_preserves_multiline_body_and_subprocess_bytes() {
        let error = CommandError::failure_with_tail(
            "smoke check failed\nretry after fixing the binary",
            b"\xff\x1b[32mchild output\x1b[0m\nno trailing newline".to_vec(),
        );
        let mut stderr = Vec::new();

        error.render(&mut stderr, "self-update", Styler::always().for_stderr());

        assert_eq!(
            stderr,
            b"\x1b[1m\x1b[31mtk self-update:\x1b[39m\x1b[22m smoke check failed\nretry after fixing the binary\n\xff\x1b[32mchild output\x1b[0m\nno trailing newline"
        );
    }

    #[test]
    fn no_match_stays_silent_with_color_enabled() {
        let store = TmpStore::new("repo");
        seed_store(&store);
        let cwd = cwd();
        let mut h = Harness::new(&cwd, &store);
        expect_git(&h, &store);
        let args = ["grep", "missing"].map(str::to_owned);

        let exit = run_argv(h.deps_with(Styler::always()), &args);

        assert_eq!(exit, Exit::NoMatch);
        assert_eq!(h.stdout, [] as [u8; 0]);
        assert_eq!(h.stderr, [] as [u8; 0]);
    }

    #[test]
    fn parser_errors_stay_plain_with_color_enabled() {
        let store = TmpStore::new("repo");
        let cwd = cwd();
        let mut h = Harness::new(&cwd, &store);
        let args = ["--unknown".to_owned()];

        let exit = run_argv(h.deps_with(Styler::always()), &args);

        assert_eq!(exit, Exit::Usage);
        assert_eq!(h.stdout, [] as [u8; 0]);
        assert!(h.err().contains("unexpected argument '--unknown'"));
        assert!(!h.stderr.contains(&0x1b));
    }
}
