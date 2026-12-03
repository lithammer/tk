//! `tk self-update` — replace the running tk binary with the latest release.
//!
//! Forward-only in v1: downgrades and Linux ABI variant switching go through
//! the install script (`TK_VERSION=…` / `TK_LINUX_ABI=…`). Refuses to run on
//! development builds (embedded triple == [`DEV_TRIPLE`]). See ADR-0062 for
//! the installation lock and ADR-0013 for the release trust boundary.
//!
//! Networking shells out to `curl` through [`Deps::runner`] (ADR-0019: every
//! subprocess flows through the same seam). No embedded HTTP client, no
//! async; `tk` keeps zero in-tree networking. Curl writes the asset body to
//! the stage file directly via `-o`, so the stage-and-rename pipeline never
//! buffers a multi-MB payload in memory.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use serde_json::Value;
use thiserror::Error;

use crate::cli::{CommandError, Deps, Exit};
use crate::commands::{manpage, staging};
use crate::platform;
use crate::proc::{ProcError, ProcRunner};
use crate::render::{Styler, sanitize};

/// Sentinel for non-release builds. The dev refusal in `run_with`
/// compares against this constant; `build.rs` injects the real release
/// triple via `TK_EMBEDDED_TRIPLE` when the release pipeline sets
/// `TK_TRIPLE` at build time.
pub const DEV_TRIPLE: &str = "dev";

/// GitHub Releases API endpoint for the latest published release of `tk`.
const API_URL: &str = "https://api.github.com/repos/lithammer/tk/releases/latest";

const RELEASES_BASE_URL: &str = "https://github.com/lithammer/tk/releases";

const INSTALL_COMMAND: &str = if cfg!(windows) {
    "irm https://github.com/lithammer/tk/releases/latest/download/install.ps1 | iex"
} else {
    "curl -fsSL https://github.com/lithammer/tk/releases/latest/download/install.sh | sh"
};
const MANPAGE_RETRY: &str = "manpage update failed; run `tk manpage --install` to retry";

const LOCK_NAME: &str = ".tk-update.lock";
const STAGE_NAME_PREFIX: &str = ".tk-update.stage.";
const STAGED_BINARY_NAME: &str = if platform::IS_WINDOWS { "tk.exe" } else { "tk" };

/// Curl's `User-Agent` header is keyed to the running tk version so log
/// readers can correlate self-update fetches with a specific build.
const USER_AGENT_PREFIX: &str = "tk/";

/// Embedded version string consumed by the comparison branch in [`run_with`].
/// Resolved from `TK_VERSION_STRING` injected by `build.rs`, stripped down to
/// just the `vX.Y.Z` head — the trailing ` (<triple>)` lives in the clap
/// `--version` output (where the smoke check expects it) but is not part of
/// the tag the API returns.
fn embedded_version() -> &'static str {
    extract_version_head(env!("TK_VERSION_STRING"))
}

/// `vX.Y.Z (triple)` → `vX.Y.Z`. Anchored on the first space so a missing
/// trailing triple (shouldn't happen, but defensive) returns the whole
/// string unchanged.
fn extract_version_head(s: &'static str) -> &'static str {
    match s.find(' ') {
        Some(i) => &s[..i],
        None => s,
    }
}

/// Embedded release triple. The `DEV_TRIPLE` sentinel routes [`run_with`]
/// through the development-build refusal arm.
fn embedded_triple() -> &'static str {
    env!("TK_EMBEDDED_TRIPLE")
}

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// Check whether an update is available; do not download.
    #[arg(long)]
    pub check: bool,
}

enum Authentication {
    Anonymous,
    Authenticated(String),
}

/// Leave failure framing to the dispatch seam.
pub fn run(deps: &mut Deps<'_>, args: Args) -> Result<Exit, CommandError> {
    let authentication = ["GH_TOKEN", "GITHUB_TOKEN"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .map_or(Authentication::Anonymous, Authentication::Authenticated);

    run_with(
        deps,
        args,
        embedded_version(),
        embedded_triple(),
        authentication,
    )
}

/// Development builds have no release target, so even `--check` refuses them.
fn run_with(
    deps: &mut Deps<'_>,
    args: Args,
    embedded_version: &str,
    embedded_triple: &str,
    authentication: Authentication,
) -> Result<Exit, CommandError> {
    if embedded_triple == DEV_TRIPLE {
        return Err(CommandError::failure(
            "development builds cannot self-update; install a release via the curl|sh script in README.md",
        ));
    }

    if let Authentication::Authenticated(token) = &authentication {
        if token.bytes().any(|byte| byte.is_ascii_control()) {
            return Err(CommandError::failure(
                "GH_TOKEN or GITHUB_TOKEN contains an invalid token",
            ));
        }
    }

    // Capture the path before another updater can unlink this binary.
    let exe_path = (!args.check).then(running_binary_path);
    let release = fetch_latest_release(deps.runner, deps.cwd, embedded_version, authentication).map_err(|err| {
        if matches!(err, QueryError::HttpStatus(403)) {
            CommandError::failure(format!(
                "{err}\nSet GH_TOKEN or GITHUB_TOKEN to authenticate, or install manually:\n  {INSTALL_COMMAND}"
            ))
        } else {
            CommandError::failure(err)
        }
    })?;

    let cmp = compare_versions(embedded_version, &release.tag).map_err(CommandError::failure)?;

    if let Some(exe_path) = exe_path
        && matches!(cmp, Comparison::NewerAvailable)
    {
        return update_installation(deps, &exe_path?, embedded_triple, &release);
    }
    Ok(report_version(
        deps.stdout,
        cmp,
        embedded_version,
        &release.tag,
    ))
}

// Bodies only — the `tk self-update:` frame is supplied by the dispatch seam so no variant carries the prefix.
#[derive(Debug, Error)]
enum QueryError {
    #[error("failed to query GitHub Releases API: network error")]
    Network,
    #[error("failed to query GitHub Releases API: TLS handshake failed")]
    Tls,
    #[error("GitHub Releases API returned HTTP {0}")]
    HttpStatus(u16),
    #[error("GitHub Releases API returned an unparseable response")]
    Malformed,
    #[error("GitHub Releases API response did not include a tag_name")]
    MissingTag,
}

struct Release {
    tag: String,
    notes: Option<String>,
}

impl Release {
    fn url(&self) -> String {
        format!("{RELEASES_BASE_URL}/tag/{}", self.tag)
    }

    fn write_notes(&self, stdout: &mut dyn Write, stdout_is_terminal: bool) -> std::io::Result<()> {
        let notes = self.notes.as_deref().filter(|_| stdout_is_terminal);
        let Some(notes) = notes else {
            return writeln!(stdout, "Release notes: {}", self.url());
        };
        writeln!(stdout, "\nRelease notes\n")?;
        sanitize::write_sanitized_body(stdout, notes.trim_end_matches(['\r', '\n']).as_bytes())?;
        writeln!(stdout)
    }
}

fn fetch_latest_release(
    runner: &dyn ProcRunner,
    cwd: &Path,
    embedded_version: &str,
    authentication: Authentication,
) -> Result<Release, QueryError> {
    let user_agent = format!("{USER_AGENT_PREFIX}{embedded_version}");
    let mut argv = curl_get_argv(&user_agent, API_URL, None);
    let header = match authentication {
        Authentication::Anonymous => None,
        Authentication::Authenticated(token) => {
            argv.extend(["--header".to_string(), "@-".to_string()]);
            Some(format!("Authorization: Bearer {token}\n"))
        }
    };

    let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    // Pass the API token through stdin so process arguments cannot reveal it.
    let output = match header {
        Some(header) => runner.run_with_stdin(&argv_refs, cwd, header.as_bytes()),
        None => runner.run(&argv_refs, cwd),
    }
    .map_err(|_| QueryError::Network)?;
    let (response_body, status) = split_body_and_status(&output.stdout)?;
    classify_curl_outcome(output.exit_code, status)?;
    parse_release(response_body)
}

fn parse_release(response_body: &[u8]) -> Result<Release, QueryError> {
    let Value::Object(mut fields) =
        serde_json::from_slice(response_body).map_err(|_| QueryError::Malformed)?
    else {
        return Err(QueryError::MissingTag);
    };
    let tag = match fields.remove("tag_name") {
        Some(Value::String(tag)) if !tag.is_empty() => tag,
        _ => return Err(QueryError::MissingTag),
    };
    let notes = match fields.remove("body") {
        Some(Value::String(notes)) if !notes.trim().is_empty() => Some(notes),
        _ => None,
    };
    Ok(Release { tag, notes })
}

/// Curl writes the response body, then `%{http_code}` on a trailing line.
/// Split on the final newline; absent split (empty body, no newline)
/// surfaces as [`QueryError::Malformed`].
fn split_body_and_status(stdout: &[u8]) -> Result<(&[u8], u16), QueryError> {
    let bytes = trim_trailing_newline(stdout);
    let last_nl = bytes
        .iter()
        .rposition(|b| *b == b'\n')
        .ok_or(QueryError::Malformed)?;
    let (body, rest) = bytes.split_at(last_nl);
    let status_str = std::str::from_utf8(&rest[1..]).map_err(|_| QueryError::Malformed)?;
    let status: u16 = status_str
        .trim()
        .parse()
        .map_err(|_| QueryError::Malformed)?;
    Ok((body, status))
}

fn trim_trailing_newline(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && (bytes[end - 1] == b'\n' || bytes[end - 1] == b'\r') {
        end -= 1;
    }
    &bytes[..end]
}

/// Map curl's exit code and observed HTTP status into the canonical
/// outcome. Curl exit codes from `man curl(1)`:
/// - 0: transfer completed (inspect `%{http_code}`)
/// - 6 / 7 / 28 / 56: DNS, connect, timeout, recv — transport-layer
/// - 35 / 51 / 60: TLS handshake / cert verify failures
/// - else: lump under network so the user retries before reporting
fn classify_curl_outcome(exit_code: i32, status: u16) -> Result<(), QueryError> {
    if exit_code != 0 {
        return Err(match exit_code {
            35 | 51 | 60 => QueryError::Tls,
            _ => QueryError::Network,
        });
    }
    if !(200..300).contains(&status) {
        return Err(QueryError::HttpStatus(status));
    }
    Ok(())
}

fn curl_get_argv(user_agent: &str, url: &str, output_path: Option<&str>) -> Vec<String> {
    let mut argv = vec![
        "curl".to_string(),
        "-sSL".to_string(),
        "--max-redirs".to_string(),
        "10".to_string(),
        "-A".to_string(),
        user_agent.to_string(),
        "-w".to_string(),
        "\n%{http_code}".to_string(),
    ];
    if let Some(path) = output_path {
        // Curl must not recreate a stage after the updater has removed it.
        argv.push("--no-create-dirs".to_string());
        argv.push("-o".to_string());
        argv.push(path.to_string());
    }
    argv.push(url.to_string());
    argv
}

#[derive(Debug, Clone, Copy)]
enum Comparison {
    UpToDate,
    NewerAvailable,
    Ahead,
}

// Bodies only; the seam supplies the `tk self-update:` frame.
#[derive(Debug, Error)]
enum VersionParseError {
    #[error("embedded version is not valid semver: {0}")]
    Embedded(String),
    #[error("latest release tag is not valid semver: {0}")]
    Latest(String),
}

fn compare_versions(embedded: &str, latest: &str) -> Result<Comparison, VersionParseError> {
    let lhs =
        parse_semver(embedded).map_err(|()| VersionParseError::Embedded(embedded.to_string()))?;
    let rhs = parse_semver(latest).map_err(|()| VersionParseError::Latest(latest.to_string()))?;
    Ok(match lhs.cmp(&rhs) {
        std::cmp::Ordering::Equal => Comparison::UpToDate,
        std::cmp::Ordering::Less => Comparison::NewerAvailable,
        std::cmp::Ordering::Greater => Comparison::Ahead,
    })
}

/// Strip a leading `v` (universal release-tag convention, though strictly
/// outside semver.org's grammar) and split `MAJOR.MINOR.PATCH` into a
/// comparable tuple. Pre-release and build metadata are intentionally
/// rejected — every shipped tag is a plain three-component semver.
fn parse_semver(s: &str) -> Result<(u64, u64, u64), ()> {
    let stripped = s.strip_prefix('v').unwrap_or(s);
    let mut parts = stripped.split('.');
    let major: u64 = parts.next().ok_or(())?.parse().map_err(|_| ())?;
    let minor: u64 = parts.next().ok_or(())?.parse().map_err(|_| ())?;
    let patch: u64 = parts.next().ok_or(())?.parse().map_err(|_| ())?;
    if parts.next().is_some() {
        return Err(());
    }
    Ok((major, minor, patch))
}

fn report_version(
    stdout: &mut dyn Write,
    cmp: Comparison,
    current_version: &str,
    latest_tag: &str,
) -> Exit {
    match cmp {
        Comparison::UpToDate => {
            let _ = writeln!(
                stdout,
                "tk self-update: already on latest release {latest_tag}"
            );
            Exit::Ok
        }
        Comparison::NewerAvailable => {
            let _ = writeln!(
                stdout,
                "tk self-update: newer release available: {latest_tag} (current: {current_version})"
            );
            Exit::Failure
        }
        Comparison::Ahead => {
            let _ = writeln!(
                stdout,
                "tk self-update: local build {current_version} is ahead of latest published release {latest_tag}; nothing to do"
            );
            Exit::Ok
        }
    }
}

fn running_binary_path() -> Result<PathBuf, CommandError> {
    let exe_path = std::env::current_exe().map_err(|err| {
        CommandError::failure(format!("cannot resolve current binary path: {err}"))
    })?;
    #[cfg(target_os = "linux")]
    if exe_path
        .as_os_str()
        .as_encoded_bytes()
        .ends_with(b" (deleted)")
    {
        use std::os::unix::fs::MetadataExt;

        // procfs can append this suffix to an unlinked path. A file with the
        // literal suffix is a valid target only if it is the running binary.
        let same_file = fs::metadata(&exe_path)
            .ok()
            .zip(fs::metadata("/proc/self/exe").ok())
            .is_some_and(|(path, running)| {
                path.dev() == running.dev() && path.ino() == running.ino()
            });
        if !same_file {
            return Err(CommandError::failure(
                "the running binary was replaced; rerun tk self-update",
            ));
        }
    }
    Ok(exe_path)
}

fn update_installation(
    deps: &mut Deps<'_>,
    exe_path: &Path,
    embedded_triple: &str,
    release: &Release,
) -> Result<Exit, CommandError> {
    let Some(exe_dir) = exe_path.parent() else {
        return Err(CommandError::failure(
            "cannot resolve current binary path: no parent directory",
        ));
    };
    let Some(target_name) = exe_path.file_name().and_then(|n| n.to_str()) else {
        return Err(CommandError::failure(
            "cannot resolve current binary path: non-utf8 basename",
        ));
    };
    let lock = try_install_lock(exe_dir).map_err(|err| match err {
        fs::TryLockError::WouldBlock => {
            CommandError::failure("another self-update is running; retry when it finishes")
        }
        fs::TryLockError::Error(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            CommandError::failure(format!(
                "cannot write to {}: permission denied",
                exe_path.display()
            ))
        }
        fs::TryLockError::Error(err) => CommandError::failure(format!(
            "cannot lock installation at {}: {err}",
            exe_dir.display()
        )),
    })?;

    let version = installed_version(deps, exe_path, embedded_triple)?;
    let cmp = compare_versions(&version, &release.tag).map_err(CommandError::failure)?;
    if !matches!(cmp, Comparison::NewerAvailable) {
        drop(lock);
        return Ok(report_version(deps.stdout, cmp, &version, &release.tag));
    }
    DownloadStage::remove_abandoned(exe_dir);
    let installed = install_release(deps, exe_dir, target_name, embedded_triple, release)?;
    // Writing notes to a slow terminal can block.
    drop(lock);
    installed.report(deps, release)
}

fn installed_version(
    deps: &Deps<'_>,
    exe_path: &Path,
    embedded_triple: &str,
) -> Result<String, CommandError> {
    let exe = exe_path.to_str().ok_or_else(|| {
        CommandError::failure("cannot read installed binary version: non-utf8 path")
    })?;
    let output = deps
        .runner
        .run(&[exe, "--version"], deps.cwd)
        .map_err(|err| {
            CommandError::failure(format!("cannot read installed binary version: {err}"))
        })?;
    if !output.succeeded() {
        return Err(forwarding(
            format!(
                "cannot read installed binary version: exit {}",
                output.exit_code
            ),
            &output.stderr,
        ));
    }
    if !smoke_output_contains_token(&output.stdout, embedded_triple) {
        return Err(CommandError::failure(format!(
            "installed binary did not report expected triple: {embedded_triple}; rerun tk self-update"
        )));
    }
    std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|line| line.strip_prefix("tk "))
        .and_then(|line| line.split_ascii_whitespace().next())
        .map(str::to_owned)
        .ok_or_else(|| {
            CommandError::failure("cannot read installed binary version: unrecognized output")
        })
}

fn try_install_lock(exe_dir: &Path) -> Result<fs::File, fs::TryLockError> {
    // Keep the lock file in place so every updater locks the same file.
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(exe_dir.join(LOCK_NAME))
        .map_err(fs::TryLockError::Error)?;
    file.try_lock()?;
    Ok(file)
}

struct InstalledRelease {
    manpage: Result<(), CommandError>,
}

impl InstalledRelease {
    fn report(self, deps: &mut Deps<'_>, release: &Release) -> Result<Exit, CommandError> {
        let _ = writeln!(deps.stdout, "tk self-update: updated to {}", release.tag);
        let _ = release.write_notes(deps.stdout, deps.stdout_is_terminal);
        self.manpage?;
        Ok(Exit::Ok)
    }
}

/// The caller holds the lock through both replacements. A manpage failure
/// leaves the new binary in place.
fn install_release(
    deps: &mut Deps<'_>,
    target_dir: &Path,
    target_name: &str,
    embedded_triple: &str,
    release: &Release,
) -> Result<InstalledRelease, CommandError> {
    let stage_dir = target_dir.join(staging::staged_file_name(STAGE_NAME_PREFIX, deps.rng));
    let target_path = target_dir.join(target_name);

    if let Err(err) = fs::create_dir(&stage_dir) {
        return Err(if err.kind() == std::io::ErrorKind::PermissionDenied {
            CommandError::failure(format!(
                "cannot write to {}: permission denied",
                target_path.display()
            ))
        } else {
            CommandError::failure(format!(
                "failed to stage download at {}: {err}",
                stage_dir.display()
            ))
        });
    }
    let stage = DownloadStage { dir: stage_dir };
    let stage_path = stage.binary();

    let Some(stage_path_str) = stage_path.to_str() else {
        return Err(CommandError::failure(format!(
            "failed to stage download at {}: non-utf8 path",
            stage_path.display()
        )));
    };
    download_asset(deps, stage_path_str, embedded_triple, release)?;
    check_staged_binary(deps, stage_path_str, embedded_triple, &release.tag)?;

    // The child can outlive this process, so only the parent writes the manpage.
    let manpage = read_manpage(deps, stage_path_str);

    commit_install(target_dir, &stage_path, target_name, platform::IS_WINDOWS)
        .map_err(|err| err.diagnostic(&target_path))?;

    let manpage = manpage.and_then(|bytes| install_manpage(deps, target_dir, &bytes));
    Ok(InstalledRelease { manpage })
}

fn download_asset(
    deps: &Deps<'_>,
    staged_binary: &str,
    triple: &str,
    release: &Release,
) -> Result<(), CommandError> {
    let asset_name = build_asset_name(triple);
    let latest_tag = &release.tag;
    let asset_url = format!("{RELEASES_BASE_URL}/download/{latest_tag}/{asset_name}");
    let user_agent = format!("{USER_AGENT_PREFIX}{}", embedded_version());
    let argv = curl_get_argv(&user_agent, &asset_url, Some(staged_binary));
    let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();

    let Ok(dl_output) = deps.runner.run(&argv_refs, deps.cwd) else {
        return Err(CommandError::failure(
            "failed to download release asset: network error",
        ));
    };
    let Some(status) = parse_status_only(&dl_output.stdout) else {
        return Err(CommandError::failure(
            "failed to download release asset: server returned an unparseable response (redirect loop or invalid headers)",
        ));
    };
    if let Err(err) = classify_curl_outcome(dl_output.exit_code, status) {
        return Err(match err {
            QueryError::Tls => {
                CommandError::failure("failed to download release asset: TLS handshake failed")
            }
            QueryError::Network => {
                CommandError::failure("failed to download release asset: network error")
            }
            QueryError::HttpStatus(404) => CommandError::failure(format!(
                "{asset_name} is not in release {latest_tag}. Install manually from {}",
                release.url()
            )),
            QueryError::HttpStatus(code) => {
                CommandError::failure(format!("asset download returned HTTP {code}"))
            }
            QueryError::Malformed | QueryError::MissingTag => unreachable!(),
        });
    }
    Ok(())
}

fn check_staged_binary(
    deps: &Deps<'_>,
    staged_binary: &str,
    triple: &str,
    tag: &str,
) -> Result<(), CommandError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(staged_binary, fs::Permissions::from_mode(0o755)) {
            return Err(CommandError::failure(format!(
                "failed to write staged binary: {err}"
            )));
        }
    }

    let smoke = deps
        .runner
        .run(&[staged_binary, "--version"], deps.cwd)
        .map_err(|err| CommandError::failure(smoke_process_error(err)))?;
    if smoke.exit_code != 0 {
        // Forward the staged binary's own stderr as a tail after tk's frame:
        // it is the subprocess's voice, never styled.
        let body = format!("staged binary smoke check failed: exit {}", smoke.exit_code);
        return Err(forwarding(body, &smoke.stderr));
    }
    if !smoke_output_contains_token(&smoke.stdout, tag) {
        return Err(CommandError::failure(format!(
            "staged binary did not report expected version: {tag}"
        )));
    }
    if !smoke_output_contains_token(&smoke.stdout, triple) {
        return Err(CommandError::failure(format!(
            "staged binary did not report expected triple: {triple}"
        )));
    }
    Ok(())
}

fn read_manpage(deps: &Deps<'_>, staged_binary: &str) -> Result<Vec<u8>, CommandError> {
    let output = deps
        .runner
        .run(&[staged_binary, "manpage"], deps.cwd)
        .map_err(|err| CommandError::failure(manpage_process_error(err)))?;
    if !output.succeeded() {
        let body = format!("{MANPAGE_RETRY}: exit {}", output.exit_code);
        return Err(forwarding(body, &output.stderr));
    }
    if output.stdout.is_empty() {
        return Err(CommandError::failure(format!(
            "{MANPAGE_RETRY}: empty manpage"
        )));
    }
    Ok(output.stdout)
}

fn install_manpage(deps: &mut Deps<'_>, exe_dir: &Path, bytes: &[u8]) -> Result<(), CommandError> {
    if platform::IS_WINDOWS {
        return Ok(());
    }
    manpage::install_at(exe_dir, bytes, deps.rng).map_err(|err| {
        let mut tail = Vec::new();
        err.render(&mut tail, "manpage", Styler::plain().for_stderr());
        CommandError::failure_with_tail(format!("{MANPAGE_RETRY}: exit 1"), tail)
    })?;
    Ok(())
}

fn smoke_process_error(err: ProcError) -> String {
    match err {
        ProcError::ExecutableNotFound | ProcError::SpawnFailed => {
            format!("staged binary smoke check failed: spawn failed ({err})")
        }
        ProcError::OutcomeUnobserved => format!("staged binary smoke check failed: {err}"),
    }
}

fn manpage_process_error(err: ProcError) -> String {
    match err {
        ProcError::ExecutableNotFound | ProcError::SpawnFailed => {
            format!("{MANPAGE_RETRY}: spawn failed: {err}")
        }
        ProcError::OutcomeUnobserved => format!("{MANPAGE_RETRY}: {err}"),
    }
}

/// Build a [`CommandError::Failure`] whose frame is `body` and whose forwarded
/// tail is a subprocess's own stderr (`raw`), trimmed of surrounding
/// whitespace. An empty trimmed tail forwards nothing; a non-empty one
/// carries its own trailing
/// newline so the seam writes it verbatim after tk's frame.
fn forwarding(body: String, raw: &[u8]) -> CommandError {
    let trimmed = trim_whitespace(raw);
    if trimmed.is_empty() {
        CommandError::failure(body)
    } else {
        let mut tail = trimmed.to_vec();
        tail.push(b'\n');
        CommandError::failure_with_tail(body, tail)
    }
}

struct DownloadStage {
    dir: PathBuf,
}

impl DownloadStage {
    fn binary(&self) -> PathBuf {
        self.dir.join(STAGED_BINARY_NAME)
    }

    fn remove_abandoned(exe_dir: &Path) {
        // Only this namespace shares the lock. Older updaters may still be
        // writing legacy stage files in the executable directory.
        let Ok(entries) = fs::read_dir(exe_dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let suffix = name
                .to_str()
                .and_then(|name| name.strip_prefix(STAGE_NAME_PREFIX));
            if suffix.is_some_and(|suffix| {
                suffix.len() == 16
                    && suffix
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            }) && entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                Self::remove(&entry.path());
            }
        }
    }

    fn remove(dir: &Path) {
        let _ = fs::remove_file(dir.join(STAGED_BINARY_NAME));
        let _ = fs::remove_dir(dir);
    }
}

impl Drop for DownloadStage {
    fn drop(&mut self) {
        Self::remove(&self.dir);
    }
}

/// Extract `%{http_code}` written by curl with `-w '\n%{http_code}'`
/// when `-o` consumes the body to disk (asset download path; the body
/// never reaches stdout).
fn parse_status_only(stdout: &[u8]) -> Option<u16> {
    split_body_and_status(stdout).ok().map(|(_, status)| status)
}

fn trim_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !matches!(*b, b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !matches!(*b, b' ' | b'\t' | b'\r' | b'\n'))
        .map_or(start, |i| i + 1);
    &bytes[start..end]
}

/// Why [`commit_install`] failed to put the staged binary in place. Success
/// is `Ok(())`. POSIX only reaches `PrimaryFailed`. Windows can also reach
/// `PrimaryRecovered` (step 2 failed but the rollback restored the original)
/// and `RollbackFailed` (step 2 failed AND the rollback also failed — the
/// canonical path is empty and the original survives at `<target>.old`).
#[derive(Debug)]
enum CommitError {
    PrimaryFailed(std::io::Error),
    PrimaryRecovered(std::io::Error),
    RollbackFailed {
        primary: std::io::Error,
        rollback: std::io::Error,
        old_path: PathBuf,
    },
}

impl CommitError {
    fn diagnostic(self, target: &Path) -> CommandError {
        match self {
            Self::PrimaryFailed(err) => {
                CommandError::failure(format!("failed to install new binary: {err}"))
            }
            Self::PrimaryRecovered(err) => CommandError::failure(format!(
                "failed to install new binary: {err}; rolled back to previous binary"
            )),
            Self::RollbackFailed {
                primary,
                rollback,
                old_path,
            } => CommandError::failure(format!(
                "cannot recover from rename failure: primary={primary}, rollback={rollback}. Original preserved at {}. Move it to {} to restore tk.",
                old_path.display(),
                target.display(),
            )),
        }
    }
}

/// Commit a staged binary into place.
///
/// On POSIX, one atomic rename does the job; the running process's inode
/// stays alive across the swap. On Windows (`use_windows_pattern == true`),
/// the running `.exe` cannot be overwritten directly, so a rename-self
/// pattern is used: the current target is moved aside to `<target>.old`
/// first, then the stage is renamed into place. A second-rename failure
/// attempts to roll back by renaming `.old` back to the target name; if
/// both fail, the catastrophic state surfaces and the original is
/// preserved at `<target>.old` for manual recovery.
///
/// The Windows branch is exercised on POSIX by setting
/// `use_windows_pattern == true` explicitly in tests. POSIX rename
/// semantics happen to support the rename-self steps too, so the rename
/// mechanics are testable without a Windows host. Actual Windows open-
/// handle semantics still need a Windows runner.
fn commit_install(
    target_dir: &Path,
    stage_path: &Path,
    target_name: &str,
    use_windows_pattern: bool,
) -> Result<(), CommitError> {
    let target_path = target_dir.join(target_name);

    if !use_windows_pattern {
        return fs::rename(stage_path, &target_path).map_err(CommitError::PrimaryFailed);
    }

    let old_path = target_dir.join(format!("{target_name}.old"));

    // Step 1: move current target aside. A missing target file is OK —
    // first-time installs land in directories without a prior binary.
    if let Err(err) = fs::rename(&target_path, &old_path) {
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(CommitError::PrimaryFailed(err));
        }
    }

    // Step 2: place new bytes at the target name. On failure, undo
    // step 1 so the user is left with a working binary at the original
    // path rather than a missing one. If rollback also fails, surface the
    // catastrophic state — the original survives at `<target>.old`.
    if let Err(primary) = fs::rename(stage_path, &target_path) {
        if let Err(rollback) = fs::rename(&old_path, &target_path) {
            return Err(CommitError::RollbackFailed {
                primary,
                rollback,
                old_path,
            });
        }
        return Err(CommitError::PrimaryRecovered(primary));
    }

    Ok(())
}

/// Best-effort cleanup of a stale `<exe>.old` left behind by a
/// previous Windows self-update. Called early from `main` under
/// [`platform::IS_WINDOWS`]. Failure is silent: the file may not exist,
/// may be held open, or the user may lack permission — none of those
/// should block a normal `tk` invocation.
///
/// Safety: only delete the `.old` sidecar when the canonical binary
/// exists at the exe path. Otherwise we may be removing the user's only
/// recoverable copy after a `CommitError::RollbackFailed` outcome.
pub fn cleanup_stale_exe() {
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    cleanup_stale_exe_at(&exe_path);
}

fn cleanup_stale_exe_at(exe_path: &Path) {
    let (Some(exe_dir), Some(name)) = (
        exe_path.parent(),
        exe_path.file_name().and_then(|name| name.to_str()),
    ) else {
        return;
    };
    if !exe_path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return;
    }
    let old_path = exe_dir.join(format!("{name}.old"));
    if !old_path.exists() {
        return;
    }
    // The updater may launch this binary while holding the lock.
    let Ok(_lock) = try_install_lock(exe_dir) else {
        return;
    };
    if exe_path.is_file() {
        let _ = fs::remove_file(old_path);
    }
}

/// GitHub serves Windows assets with an `.exe` suffix.
fn build_asset_name(triple: &str) -> String {
    let ext = if is_windows_triple(triple) {
        ".exe"
    } else {
        ""
    };
    format!("tk-{triple}{ext}")
}

/// Match any Windows ABI suffix — `-windows-gnu`, `-windows-msvc`, etc. —
/// so future Windows triples pick up `.exe` without silently 404ing.
fn is_windows_triple(triple: &str) -> bool {
    triple.contains("-windows-")
}

/// Token-anchored substring check for smoke verification: returns true
/// only if `token` appears as a whole word in `text`, with whitespace or
/// `()` as separators. Empty `token` returns false. Defends against
/// prefix collisions like `v0.6.0` matching `v0.6.0-rc1`.
fn smoke_output_contains_token(text: &[u8], token: &str) -> bool {
    if token.is_empty() {
        return false;
    }
    let bytes = token.as_bytes();
    let separators = *b" \t\r\n()";
    let mut start = 0;
    let len = text.len();
    while start < len {
        while start < len && separators.contains(&text[start]) {
            start += 1;
        }
        let mut end = start;
        while end < len && !separators.contains(&text[end]) {
            end += 1;
        }
        if &text[start..end] == bytes {
            return true;
        }
        start = end;
    }
    false
}

#[cfg(test)]
mod tests {
    mod regressions;

    use super::Authentication::Anonymous;
    use super::*;
    use crate::commands::testing::{Harness, cwd};
    use crate::proc::RunOutput;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    const TEST_TRIPLE: &str = "x86_64-linux-musl";

    fn test_release() -> Release {
        Release {
            tag: "v0.6.0".to_owned(),
            notes: None,
        }
    }

    fn run_check(h: &mut Harness<'_>, embedded_version: &str) -> Exit {
        rendered(
            run_with(
                &mut h.deps(),
                Args { check: true },
                embedded_version,
                TEST_TRIPLE,
                Anonymous,
            ),
            &mut h.stderr,
        )
    }

    /// Frame a returned [`CommandError`] into `stderr` exactly as the dispatch
    /// seam does (`tk self-update: <body>` plus any forwarded tail),
    /// returning the exit code.
    fn rendered(result: Result<Exit, CommandError>, stderr: &mut Vec<u8>) -> Exit {
        match result {
            Ok(exit) => exit,
            Err(err) => {
                let exit = err.exit();
                err.render(stderr, "self-update", Styler::plain().for_stderr());
                exit
            }
        }
    }

    fn ok_body(body: &str, status: u16) -> RunOutput {
        let mut bytes = body.as_bytes().to_vec();
        bytes.push(b'\n');
        bytes.extend_from_slice(status.to_string().as_bytes());
        RunOutput {
            exit_code: 0,
            stdout: bytes,
            stderr: Vec::new(),
        }
    }

    fn ok_status_only(status: u16) -> RunOutput {
        ok_body("", status)
    }

    #[test]
    fn dev_build_refuses_update_and_check() {
        for check in [false, true] {
            let cwd = cwd();
            let mut h = Harness::without_store(&cwd);
            let code = rendered(
                run_with(
                    &mut h.deps(),
                    Args { check },
                    "v0.0.1",
                    DEV_TRIPLE,
                    Anonymous,
                ),
                &mut h.stderr,
            );
            assert_eq!(code, Exit::Failure);
            assert_eq!(h.stdout, [] as [u8; 0]);
            let s = String::from_utf8(h.stderr).unwrap();
            assert!(s.contains("development builds cannot self-update"));
        }
    }

    #[test]
    fn check_up_to_date_exits_0() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner.expect(
            &["curl"],
            ok_body(
                r#"{"tag_name":"v0.5.0","name":"Release v0.5.0","prerelease":false}"#,
                200,
            ),
        );
        let code = run_check(&mut h, "v0.5.0");
        assert_eq!(code, Exit::Ok);
        let s = String::from_utf8(h.stdout).unwrap();
        assert!(s.contains("already on latest release v0.5.0"));
        assert_eq!(h.stderr, [] as [u8; 0]);
    }

    #[test]
    fn check_newer_available_exits_1() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner
            .expect(&["curl"], ok_body(r#"{"tag_name":"v0.6.0"}"#, 200));
        let code = run_check(&mut h, "v0.5.0");
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stdout).unwrap();
        assert!(s.contains("newer release available: v0.6.0"));
        assert!(s.contains("current: v0.5.0"));
    }

    #[test]
    fn check_ahead_exits_0() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner
            .expect(&["curl"], ok_body(r#"{"tag_name":"v0.4.0"}"#, 200));
        let code = run_check(&mut h, "v0.5.0");
        assert_eq!(code, Exit::Ok);
        let s = String::from_utf8(h.stdout).unwrap();
        assert!(s.contains("local build v0.5.0"));
        assert!(s.contains("latest published release v0.4.0"));
    }

    #[test]
    fn check_http_5xx_surfaces_status_code() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner.expect(&["curl"], ok_body("", 503));
        let code = run_check(&mut h, "v0.5.0");
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("GitHub Releases API returned HTTP 503"));
    }

    #[test]
    fn check_network_error_surfaces_transport_diagnostic() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        // curl exit 6 = "couldn't resolve host"
        h.runner.expect(
            &["curl"],
            RunOutput {
                exit_code: 6,
                stdout: b"\n000".to_vec(),
                stderr: Vec::new(),
            },
        );
        let code = run_check(&mut h, "v0.5.0");
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("failed to query GitHub Releases API: network error"));
    }

    #[test]
    fn check_tls_error_surfaces_handshake_diagnostic() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        // curl exit 60 = "Peer certificate cannot be authenticated"
        h.runner.expect(
            &["curl"],
            RunOutput {
                exit_code: 60,
                stdout: b"\n000".to_vec(),
                stderr: Vec::new(),
            },
        );
        let code = run_check(&mut h, "v0.5.0");
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("TLS handshake failed"));
    }

    #[test]
    fn check_malformed_json_surfaces_parse_failure() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner.expect(&["curl"], ok_body("{not valid json", 200));
        let code = run_check(&mut h, "v0.5.0");
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("unparseable response"));
    }

    #[test]
    fn check_empty_tag_is_rejected() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner
            .expect(&["curl"], ok_body(r#"{"tag_name":""}"#, 200));
        let code = run_check(&mut h, "v0.5.0");
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("did not include a tag_name"));
    }

    #[test]
    fn check_unparseable_latest_surfaces_tag() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner
            .expect(&["curl"], ok_body(r#"{"tag_name":"not-semver"}"#, 200));
        let code = run_check(&mut h, "v0.5.0");
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("latest release tag is not valid semver: not-semver"));
    }

    #[test]
    fn check_unparseable_embedded_surfaces_version() {
        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner
            .expect(&["curl"], ok_body(r#"{"tag_name":"v0.5.0"}"#, 200));
        let code = run_check(&mut h, "not-semver");
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("embedded version is not valid semver: not-semver"));
    }

    fn staged_test_binary(target_dir: &Path) -> PathBuf {
        let mut rng = StdRng::seed_from_u64(0);
        target_dir
            .join(staging::staged_file_name(STAGE_NAME_PREFIX, &mut rng))
            .join(STAGED_BINARY_NAME)
    }

    fn run_update(h: &mut Harness<'_>, target_dir: &Path, triple: &str) -> Exit {
        let release = test_release();
        let mut deps = h.deps();
        let result = install_release(&mut deps, target_dir, "tk", triple, &release)
            .and_then(|installed| installed.report(&mut deps, &release));
        rendered(result, &mut h.stderr)
    }

    #[test]
    fn perform_update_installs_staged_binary_and_removes_stage() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path().join("bin");
        fs::create_dir(&target_dir).unwrap();
        let target_dir = target_dir.as_path();
        fs::write(target_dir.join("tk"), b"old-bytes").unwrap();
        let stage_path = staged_test_binary(target_dir);
        let target_path = target_dir.join("tk");

        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner.expect_writing(
            &["curl"],
            ok_status_only(200),
            stage_path.clone(),
            b"new-bytes".to_vec(),
        );
        h.runner.expect(
            &[stage_path.to_str().unwrap(), "--version"],
            RunOutput {
                exit_code: 0,
                stdout: b"tk v0.6.0 (x86_64-linux-musl)\n".to_vec(),
                stderr: Vec::new(),
            },
        );
        h.runner.expect(
            &[stage_path.to_str().unwrap(), "manpage"],
            RunOutput {
                exit_code: 0,
                stdout: b"ok\n".to_vec(),
                stderr: Vec::new(),
            },
        );

        let code = run_update(&mut h, target_dir, TEST_TRIPLE);
        assert_eq!(
            code,
            Exit::Ok,
            "stderr: {}",
            String::from_utf8_lossy(&h.stderr)
        );
        assert_eq!(fs::read(&target_path).unwrap(), b"new-bytes");
        assert!(!stage_path.parent().unwrap().exists());
        if platform::IS_WINDOWS {
            assert_eq!(fs::read(target_dir.join("tk.old")).unwrap(), b"old-bytes");
        } else {
            assert!(!target_dir.join("tk.old").exists());
            assert_eq!(
                fs::read(tmp.path().join("share/man/man1/tk.1")).unwrap(),
                b"ok\n"
            );
        }
    }

    #[test]
    fn perform_update_asset_404_renders_unified_missing_diagnostic() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path();
        let stage_path = staged_test_binary(target_dir);

        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner.expect_writing(
            &["curl"],
            ok_status_only(404),
            stage_path.clone(),
            Vec::new(),
        );

        let code = run_update(&mut h, target_dir, "aarch64-windows-gnu");
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("tk-aarch64-windows-gnu.exe is not in release v0.6.0"));
        assert!(s.contains("releases/tag/v0.6.0"));
        assert!(!stage_path.parent().unwrap().exists());
        assert!(!target_dir.join("tk").exists());
    }

    #[test]
    fn perform_update_asset_5xx_surfaces_status_code() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path();
        let stage_path = staged_test_binary(target_dir);

        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner.expect_writing(
            &["curl"],
            ok_status_only(503),
            stage_path.clone(),
            Vec::new(),
        );

        let code = run_update(&mut h, target_dir, TEST_TRIPLE);
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("asset download returned HTTP 503"));
    }

    #[test]
    fn perform_update_smoke_exit_nonzero_leaves_target_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path();
        fs::write(target_dir.join("tk"), b"old-bytes").unwrap();
        let stage_path = staged_test_binary(target_dir);

        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner.expect_writing(
            &["curl"],
            ok_status_only(200),
            stage_path.clone(),
            b"junk".to_vec(),
        );
        h.runner.expect(
            &[stage_path.to_str().unwrap(), "--version"],
            RunOutput {
                exit_code: 7,
                stdout: Vec::new(),
                stderr: b"tk: corrupt embedded payload\n".to_vec(),
            },
        );

        let code = run_update(&mut h, target_dir, TEST_TRIPLE);
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("staged binary smoke check failed: exit 7"));
        assert!(s.contains("tk: corrupt embedded payload"));
        assert!(!stage_path.parent().unwrap().exists());
        assert_eq!(fs::read(target_dir.join("tk")).unwrap(), b"old-bytes");
    }

    #[test]
    fn perform_update_smoke_process_errors_preserve_outcome_certainty() {
        for (error, expected) in [
            (
                ProcError::ExecutableNotFound,
                "tk self-update: staged binary smoke check failed: spawn failed (executable not found on PATH)\n",
            ),
            (
                ProcError::SpawnFailed,
                "tk self-update: staged binary smoke check failed: spawn failed (failed to spawn child process)\n",
            ),
            (
                ProcError::OutcomeUnobserved,
                "tk self-update: staged binary smoke check failed: child process started but its outcome could not be observed\n",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let target_dir = tmp.path();
            let stage_path = staged_test_binary(target_dir);

            let cwd = cwd();
            let mut h = Harness::without_store(&cwd);
            h.runner.expect_writing(
                &["curl"],
                ok_status_only(200),
                stage_path.clone(),
                b"new-bytes".to_vec(),
            );
            h.runner
                .expect_error(&[stage_path.to_str().unwrap(), "--version"], error);

            let code = run_update(&mut h, target_dir, TEST_TRIPLE);

            assert_eq!(code, Exit::Failure);
            assert_eq!(String::from_utf8(h.stderr).unwrap(), expected);
            assert_eq!(h.stdout, [] as [u8; 0]);
            assert!(!stage_path.parent().unwrap().exists());
            assert!(!target_dir.join("tk").exists());
            h.runner.assert_all_consumed();
        }
    }

    #[test]
    fn perform_update_smoke_version_mismatch_leaves_target_untouched() {
        for reported_version in ["v9.9.9", "v0.6.0-rc1"] {
            let tmp = tempfile::tempdir().unwrap();
            let target_dir = tmp.path();
            fs::write(target_dir.join("tk"), b"old-bytes").unwrap();
            let stage_path = staged_test_binary(target_dir);

            let cwd = cwd();
            let mut h = Harness::without_store(&cwd);
            h.runner.expect_writing(
                &["curl"],
                ok_status_only(200),
                stage_path.clone(),
                b"bytes".to_vec(),
            );
            h.runner.expect(
                &[stage_path.to_str().unwrap(), "--version"],
                RunOutput {
                    exit_code: 0,
                    stdout: format!("tk {reported_version} (x86_64-linux-musl)\n").into_bytes(),
                    stderr: Vec::new(),
                },
            );

            let code = run_update(&mut h, target_dir, TEST_TRIPLE);
            assert_eq!(code, Exit::Failure);
            let s = String::from_utf8(h.stderr).unwrap();
            assert!(s.contains("did not report expected version: v0.6.0"));
            assert_eq!(fs::read(target_dir.join("tk")).unwrap(), b"old-bytes");
        }
    }

    #[test]
    fn perform_update_smoke_triple_mismatch_leaves_target_untouched() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path();
        fs::write(target_dir.join("tk"), b"old-bytes").unwrap();
        let stage_path = staged_test_binary(target_dir);

        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner.expect_writing(
            &["curl"],
            ok_status_only(200),
            stage_path.clone(),
            b"bytes".to_vec(),
        );
        h.runner.expect(
            &[stage_path.to_str().unwrap(), "--version"],
            RunOutput {
                exit_code: 0,
                stdout: b"tk v0.6.0 (aarch64-macos)\n".to_vec(),
                stderr: Vec::new(),
            },
        );

        let code = run_update(&mut h, target_dir, TEST_TRIPLE);
        assert_eq!(code, Exit::Failure);
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("did not report expected triple: x86_64-linux-musl"));
        assert_eq!(fs::read(target_dir.join("tk")).unwrap(), b"old-bytes");
    }

    #[test]
    fn perform_update_manpage_failure_keeps_new_binary() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path();
        let stage_path = staged_test_binary(target_dir);
        let target_path = target_dir.join("tk");

        let cwd = cwd();
        let mut h = Harness::without_store(&cwd);
        h.runner.expect_writing(
            &["curl"],
            ok_status_only(200),
            stage_path.clone(),
            b"new-bytes".to_vec(),
        );
        h.runner.expect(
            &[stage_path.to_str().unwrap(), "--version"],
            RunOutput {
                exit_code: 0,
                stdout: b"tk v0.6.0 (x86_64-linux-musl)\n".to_vec(),
                stderr: Vec::new(),
            },
        );
        h.runner.expect(
            &[stage_path.to_str().unwrap(), "manpage"],
            RunOutput {
                exit_code: 1,
                stdout: Vec::new(),
                stderr: b"tk manpage: install failed at /some/path\n".to_vec(),
            },
        );

        let code = run_update(&mut h, target_dir, TEST_TRIPLE);
        assert_eq!(code, Exit::Failure);
        let out = String::from_utf8(h.stdout).unwrap();
        assert!(out.contains("updated to v0.6.0"));
        assert_eq!(fs::read(&target_path).unwrap(), b"new-bytes");
        let s = String::from_utf8(h.stderr).unwrap();
        assert!(s.contains("manpage update failed"));
        assert!(s.contains("exit 1"));
        assert!(s.contains("tk manpage: install failed at /some/path"));
    }

    #[test]
    fn perform_update_manpage_process_errors_preserve_outcome_certainty() {
        for (error, expected) in [
            (
                ProcError::ExecutableNotFound,
                "tk self-update: manpage update failed; run `tk manpage --install` to retry: spawn failed: executable not found on PATH\n",
            ),
            (
                ProcError::SpawnFailed,
                "tk self-update: manpage update failed; run `tk manpage --install` to retry: spawn failed: failed to spawn child process\n",
            ),
            (
                ProcError::OutcomeUnobserved,
                "tk self-update: manpage update failed; run `tk manpage --install` to retry: child process started but its outcome could not be observed\n",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let target_dir = tmp.path();
            let stage_path = staged_test_binary(target_dir);
            let target_path = target_dir.join("tk");

            let cwd = cwd();
            let mut h = Harness::without_store(&cwd);
            h.runner.expect_writing(
                &["curl"],
                ok_status_only(200),
                stage_path.clone(),
                b"new-bytes".to_vec(),
            );
            h.runner.expect(
                &[stage_path.to_str().unwrap(), "--version"],
                RunOutput {
                    exit_code: 0,
                    stdout: b"tk v0.6.0 (x86_64-linux-musl)\n".to_vec(),
                    stderr: Vec::new(),
                },
            );
            h.runner
                .expect_error(&[stage_path.to_str().unwrap(), "manpage"], error);

            let code = run_update(&mut h, target_dir, TEST_TRIPLE);

            assert_eq!(code, Exit::Failure);
            assert_eq!(String::from_utf8(h.stderr).unwrap(), expected);
            assert_eq!(
                String::from_utf8(h.stdout).unwrap(),
                "tk self-update: updated to v0.6.0\nRelease notes: https://github.com/lithammer/tk/releases/tag/v0.6.0\n"
            );
            assert_eq!(fs::read(&target_path).unwrap(), b"new-bytes");
            h.runner.assert_all_consumed();
        }
    }

    #[test]
    fn build_asset_name_appends_exe_for_any_windows_abi() {
        let cases = [
            ("x86_64-linux-musl", "tk-x86_64-linux-musl"),
            ("aarch64-linux-musl", "tk-aarch64-linux-musl"),
            ("aarch64-apple-darwin", "tk-aarch64-apple-darwin"),
            ("x86_64-pc-windows-gnu", "tk-x86_64-pc-windows-gnu.exe"),
            ("aarch64-windows-msvc", "tk-aarch64-windows-msvc.exe"),
        ];
        for (triple, expected) in cases {
            assert_eq!(build_asset_name(triple), expected, "for {triple}");
        }
    }

    #[test]
    fn commit_install_windows_moves_current_to_old_then_places_stage() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path();
        fs::write(target_dir.join(".tk.tmp.bbbb"), "new-bytes").unwrap();
        fs::write(target_dir.join("tk.exe"), "old-bytes").unwrap();

        let outcome = commit_install(target_dir, &target_dir.join(".tk.tmp.bbbb"), "tk.exe", true);
        outcome.expect("commit succeeds");
        assert_eq!(fs::read(target_dir.join("tk.exe")).unwrap(), b"new-bytes");
        assert_eq!(
            fs::read(target_dir.join("tk.exe.old")).unwrap(),
            b"old-bytes"
        );
        assert!(!target_dir.join(".tk.tmp.bbbb").exists());
    }

    #[test]
    fn commit_install_windows_tolerates_absent_target_first_install() {
        let tmp = tempfile::tempdir().unwrap();
        let target_dir = tmp.path();
        fs::write(target_dir.join(".tk.tmp.cccc"), "first-bytes").unwrap();

        let outcome = commit_install(target_dir, &target_dir.join(".tk.tmp.cccc"), "tk.exe", true);
        outcome.expect("commit succeeds");
        assert_eq!(fs::read(target_dir.join("tk.exe")).unwrap(), b"first-bytes");
        assert!(!target_dir.join("tk.exe.old").exists());
    }

    #[test]
    fn cleanup_stale_exe_deletes_old_sidecar_when_canonical_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let exe_path = tmp.path().join("tk.exe");
        let old_path = tmp.path().join("tk.exe.old");
        fs::write(&exe_path, "current").unwrap();
        fs::write(&old_path, "stale").unwrap();

        cleanup_stale_exe_at(&exe_path);
        assert!(!old_path.exists());
    }

    #[test]
    fn cleanup_stale_exe_preserves_old_when_canonical_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let exe_path = tmp.path().join("tk.exe");
        let old_path = tmp.path().join("tk.exe.old");
        fs::write(&old_path, "the-only-copy").unwrap();
        // No tk.exe at all.

        cleanup_stale_exe_at(&exe_path);
        assert_eq!(fs::read(&old_path).unwrap(), b"the-only-copy");
    }

    #[test]
    fn cleanup_stale_exe_noop_when_old_file_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let exe_path = tmp.path().join("tk.exe");
        fs::write(&exe_path, "current").unwrap();
        // No tk.exe.old.

        cleanup_stale_exe_at(&exe_path);
        assert_eq!(fs::read(&exe_path).unwrap(), b"current");
    }

    #[test]
    fn parse_semver_strips_leading_v() {
        assert_eq!(parse_semver("v0.5.0"), Ok((0, 5, 0)));
        assert_eq!(parse_semver("0.5.0"), Ok((0, 5, 0)));
        assert!(parse_semver("not-semver").is_err());
        assert!(parse_semver("0.5").is_err());
        assert!(parse_semver("0.5.0.1").is_err());
    }

    #[test]
    fn extract_version_head_keeps_prefix_before_space() {
        assert_eq!(extract_version_head("v0.6.0 (x86_64-linux-musl)"), "v0.6.0");
        assert_eq!(extract_version_head("v0.6.0"), "v0.6.0");
    }
}
