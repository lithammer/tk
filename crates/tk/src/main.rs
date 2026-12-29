//! `tk` binary entrypoint.

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use rand::SeedableRng;
use rand::rngs::{StdRng, SysRng};

use tk::cli;
use tk::render::{ColorChoice, resolve_styler_from_env};

fn main() -> ExitCode {
    // A previous Windows updater may have left its running executable aside.
    if tk::platform::IS_WINDOWS {
        tk::commands::self_update::cleanup_stale_exe();
    }

    let argv: Vec<String> = std::env::args().skip(1).collect();
    let cwd = match std::env::current_dir() {
        Ok(p) => p,
        Err(err) => {
            let _ = io::Write::write_all(
                &mut io::stderr().lock(),
                format!("tk: failed to read current directory: {err}\n").as_bytes(),
            );
            return ExitCode::from(cli::Exit::Internal.code());
        }
    };
    let stdout = io::stdout();
    let stdout_is_terminal = stdout.is_terminal();
    let styler = resolve_styler_from_env(stdout_is_terminal);

    let mut stdout = anstream::AutoStream::new(stdout.lock(), to_anstream(styler.stdout));
    let mut stderr = anstream::AutoStream::new(io::stderr().lock(), to_anstream(styler.stderr));
    let stdin_handle = io::stdin();
    let mut stdin = stdin_handle.lock();

    let runner = tk::proc::RealRunner::new();
    let clock = tk::clock::RealClock::new();
    // Seed the RNG from OS entropy (rand's SysRng). `try_from_rng` only fails
    // when the OS RNG is unavailable (e.g. exhausted /dev/random on Linux);
    // treat that as fatal at startup rather than surfacing a confusing
    // partial-entropy state to commands.
    let mut rng: StdRng = StdRng::try_from_rng(&mut SysRng).unwrap_or_else(|err| {
        let _ = io::Write::write_all(
            &mut io::stderr().lock(),
            format!("tk: failed to seed RNG from OS entropy: {err}\n").as_bytes(),
        );
        std::process::exit(cli::Exit::Internal.code().into());
    });

    let data_root = dirs::data_local_dir();
    let deps = cli::Deps {
        data_root: data_root.as_deref(),
        migration_boundary: |_| Ok(()),
        stdout: &mut stdout,
        stdout_is_terminal,
        stderr: &mut stderr,
        stdin: &mut stdin,
        stdin_is_terminal: || io::stdin().is_terminal(),
        runner: &runner,
        clock: &clock,
        rng: &mut rng,
        cwd: cwd.as_path(),
        styler,
    };

    ExitCode::from(cli::run_argv(deps, &argv).code())
}

/// Translate tk's resolved [`ColorChoice`] into the `anstream`
/// equivalent. tk uses SGR escape codes, so [`Always`]
/// maps to [`anstream::ColorChoice::AlwaysAnsi`] (which guarantees raw
/// SGR passthrough on every platform) rather than
/// [`anstream::ColorChoice::Always`] (which on Windows enables the
/// legacy console-API translation path tk does not target).
///
/// [`Always`]: ColorChoice::Always
fn to_anstream(choice: ColorChoice) -> anstream::ColorChoice {
    match choice {
        ColorChoice::Always => anstream::ColorChoice::AlwaysAnsi,
        ColorChoice::Never => anstream::ColorChoice::Never,
    }
}
