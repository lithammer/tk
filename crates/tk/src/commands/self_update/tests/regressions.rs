use crate::proc::FakeRunner;

use super::{
    CommitError, Exit, Harness, InstalledRelease, Path, PathBuf, ProcError, ProcRunner, RunOutput,
    STAGED_BINARY_NAME, TEST_TRIPLE, Write, download_asset, fs, ok_status_only, parse_release,
    platform, rendered, staged_test_binary, test_release, try_install_lock, update_installation,
};

const RELEASE: &[u8] =
    br###"{"tag_name":"v0.6.0","body":"## BREAKING\r\n\r\n- Update scripts.\u001b[31m\r\n"}"###;
const LINK: &str = "Release notes: https://github.com/lithammer/tk/releases/tag/v0.6.0\n";

struct WatchDownload<'a> {
    runner: &'a FakeRunner,
    check: &'a dyn Fn(&[&str]),
}

impl ProcRunner for WatchDownload<'_> {
    fn run(&self, argv: &[&str], cwd: &Path) -> Result<RunOutput, ProcError> {
        if argv.first() == Some(&"curl") {
            (self.check)(argv);
        }
        self.runner.run(argv, cwd)
    }

    fn run_with_stdin(
        &self,
        argv: &[&str],
        cwd: &Path,
        stdin: &[u8],
    ) -> Result<RunOutput, ProcError> {
        self.runner.run_with_stdin(argv, cwd, stdin)
    }
}

#[test]
fn selected_release_supplies_the_asset_and_notes() {
    let tmp = tempfile::tempdir().unwrap();
    let release = parse_release(RELEASE).unwrap();
    let asset = tmp.path().join("asset");
    let mut h = Harness::without_store(tmp.path());
    let download = FakeRunner::new();
    download.expect(&["curl"], ok_status_only(200));
    let check = |argv: &[&str]| {
        assert!(
            argv.contains(
                &"https://github.com/lithammer/tk/releases/download/v0.6.0/tk-x86_64-linux-musl"
            ),
            "download must use the tag from the selected release: {argv:?}"
        );
    };
    let runner = WatchDownload {
        runner: &download,
        check: &check,
    };
    let mut deps = h.deps();
    deps.runner = &runner;
    download_asset(&deps, asset.to_str().unwrap(), TEST_TRIPLE, &release).unwrap();
    download.assert_all_consumed();

    for (response, terminal, notes) in [
        (
            RELEASE,
            true,
            "\nRelease notes\n\n## BREAKING\n\n- Update scripts.\\x1b[31m\n",
        ),
        (RELEASE, false, LINK),
        (br#"{"tag_name":"v0.6.0"}"#, true, LINK),
        (br#"{"tag_name":"v0.6.0","body":null}"#, true, LINK),
        (br#"{"tag_name":"v0.6.0","body":" \t\r\n "}"#, true, LINK),
    ] {
        let release = parse_release(response).unwrap();
        h.stdout.clear();
        let mut deps = h.deps();
        deps.stdout_is_terminal = terminal;
        let result = InstalledRelease { manpage: Ok(()) }.report(&mut deps, &release);
        assert_eq!(result.unwrap(), Exit::Ok);
        assert_eq!(
            h.out(),
            format!("tk self-update: updated to v0.6.0\n{notes}")
        );
    }
}

#[test]
fn update_checks_the_live_install_and_finishes_before_reporting() {
    let tmp = tempfile::tempdir().unwrap();
    let binary = installed_binary(tmp.path());
    let bin = binary.parent().unwrap();
    let release = parse_release(RELEASE).unwrap();
    let mut h = Harness::without_store(tmp.path());

    let held = try_install_lock(bin).unwrap();
    let result = update_installation(&mut h.deps(), &binary, TEST_TRIPLE, &release);
    assert_eq!(rendered(result, &mut h.stderr), Exit::Failure);
    assert!(h.err().contains("another self-update is running"));
    h.runner.assert_all_consumed();
    drop(held);

    h.runner.expect_exact(
        &[binary.to_str().unwrap(), "--version"],
        version("v0.7.0", TEST_TRIPLE),
    );
    let result = update_installation(&mut h.deps(), &binary, TEST_TRIPLE, &release);
    assert_eq!(result.unwrap(), Exit::Ok);
    assert!(h.out().contains("local build v0.7.0 is ahead"));
    h.runner.assert_all_consumed();
    assert_eq!(fs::read(&binary).unwrap(), b"old binary");

    h.stderr.clear();
    h.runner.expect_exact(
        &[binary.to_str().unwrap(), "--version"],
        version("v0.6.0", "x86_64-linux-gnu"),
    );
    let result = update_installation(&mut h.deps(), &binary, TEST_TRIPLE, &release);
    assert_eq!(rendered(result, &mut h.stderr), Exit::Failure);
    assert!(
        h.err()
            .contains("installed binary did not report expected triple")
    );
    h.runner.assert_all_consumed();
    assert_eq!(fs::read(&binary).unwrap(), b"old binary");

    let download = FakeRunner::new();
    expect_upgrade(&download, &binary);
    let check = |_: &[&str]| {
        assert!(
            matches!(try_install_lock(bin), Err(fs::TryLockError::WouldBlock)),
            "the updater must hold the installation lock during download"
        );
    };
    let runner = WatchDownload {
        runner: &download,
        check: &check,
    };
    let manual = tmp.path().join("share/man/man1/tk.1");
    let mut output = InstallOutput {
        binary: &binary,
        manual: &manual,
        bytes: Vec::new(),
    };
    let mut deps = h.deps();
    deps.stdout = &mut output;
    deps.stdout_is_terminal = true;
    deps.runner = &runner;
    let result = update_installation(&mut deps, &binary, TEST_TRIPLE, &release);
    assert_eq!(result.unwrap(), Exit::Ok);
    download.assert_all_consumed();
    assert!(
        !output.bytes.is_empty(),
        "the update must report its result"
    );
}

struct InstallOutput<'a> {
    binary: &'a Path,
    manual: &'a Path,
    bytes: Vec<u8>,
}

impl Write for InstallOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.bytes.is_empty() {
            assert_eq!(fs::read(self.binary).unwrap(), b"new binary");
            if !platform::IS_WINDOWS {
                assert_eq!(
                    fs::read(self.manual).as_deref().ok(),
                    Some(b"new manual\n".as_slice()),
                    "the manual must be in place before stdout can block"
                );
            }
            assert!(
                try_install_lock(self.binary.parent().unwrap()).is_ok(),
                "release the installation lock before stdout can block"
            );
        }
        self.bytes.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn retry_recovers_only_managed_download_stages() {
    let tmp = tempfile::tempdir().unwrap();
    let binary = installed_binary(tmp.path());
    let bin = binary.parent().unwrap();
    let abandoned = bin.join(".tk-update.stage.0011223344556677");
    let legacy = bin.join(".tk.tmp.0011223344556677");
    let unrelated = [
        bin.join(".tk-update.stage.0123"),
        bin.join(".tk-update.stage.0123456789abcdeg"),
    ];
    fs::create_dir(&abandoned).unwrap();
    fs::write(abandoned.join(STAGED_BINARY_NAME), b"partial download").unwrap();
    fs::write(&legacy, b"legacy download").unwrap();
    for dir in &unrelated {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join(STAGED_BINARY_NAME), b"unrelated file").unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&unrelated[0], bin.join(".tk-update.stage.0123456789abcdef"))
        .unwrap();

    let mut h = Harness::without_store(tmp.path());
    let download = FakeRunner::new();
    expect_upgrade(&download, &binary);
    let check = |argv: &[&str]| {
        assert!(
            !abandoned.exists(),
            "retry must clear an abandoned stage before downloading"
        );
        let output = argv
            .windows(2)
            .find(|pair| matches!(pair[0], "-o" | "--output"))
            .map(|pair| Path::new(pair[1]));
        assert_eq!(
            output,
            Some(staged_test_binary(bin).as_path()),
            "curl must write to the new managed stage"
        );
        let create_dirs = argv
            .iter()
            .copied()
            .rfind(|arg| matches!(*arg, "--create-dirs" | "--no-create-dirs"));
        assert_eq!(
            create_dirs,
            Some("--no-create-dirs"),
            "curl must not recreate its stage after a retry removed it"
        );
    };
    let runner = WatchDownload {
        runner: &download,
        check: &check,
    };
    let mut deps = h.deps();
    deps.runner = &runner;
    let result = update_installation(&mut deps, &binary, TEST_TRIPLE, &test_release());
    assert_eq!(result.unwrap(), Exit::Ok);
    download.assert_all_consumed();
    assert_eq!(fs::read(&binary).unwrap(), b"new binary");
    assert_eq!(fs::read(&legacy).unwrap(), b"legacy download");
    for dir in unrelated {
        assert_eq!(
            fs::read(dir.join(STAGED_BINARY_NAME)).as_deref().ok(),
            Some(b"unrelated file".as_slice()),
            "stage cleanup touched an unrelated file in {}",
            dir.display()
        );
    }
}

#[test]
fn rollback_guidance_points_to_both_absolute_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let target = installed_binary(&tmp.path().join("install dir"));
    let backup = target.with_file_name("tk.old");
    fs::rename(&target, &backup).unwrap();
    let result = CommitError::RollbackFailed {
        primary: std::io::ErrorKind::PermissionDenied.into(),
        rollback: std::io::ErrorKind::PermissionDenied.into(),
        old_path: backup.clone(),
    }
    .diagnostic(&target);

    let mut stderr = Vec::new();
    assert_eq!(rendered(Err(result), &mut stderr), Exit::Failure);
    let stderr = String::from_utf8(stderr).unwrap();
    let backup = backup.to_str().unwrap();
    let target = target.to_str().unwrap();
    let (_, after) = stderr
        .split_once(backup)
        .expect("rollback guidance must name the absolute path of the saved binary");
    let destination = after
        .find(target)
        .expect("rollback guidance must name the absolute destination after the backup");
    fs::rename(backup, &after[destination..][..target.len()]).unwrap();
    assert_eq!(fs::read(target).unwrap(), b"old binary");
}

fn installed_binary(prefix: &Path) -> PathBuf {
    let bin = prefix.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let binary = bin.join("tk");
    fs::write(&binary, b"old binary").unwrap();
    binary
}

fn expect_upgrade(runner: &FakeRunner, binary: &Path) {
    let staged = staged_test_binary(binary.parent().unwrap());
    runner.expect_exact(
        &[binary.to_str().unwrap(), "--version"],
        version("v0.5.0", TEST_TRIPLE),
    );
    runner.expect_writing(
        &["curl"],
        ok_status_only(200),
        staged.clone(),
        b"new binary".to_vec(),
    );
    runner.expect_exact(
        &[staged.to_str().unwrap(), "--version"],
        version("v0.6.0", TEST_TRIPLE),
    );
    runner.expect_exact(
        &[staged.to_str().unwrap(), "manpage"],
        RunOutput {
            exit_code: 0,
            stdout: b"new manual\n".to_vec(),
            stderr: Vec::new(),
        },
    );
}

fn version(tag: &str, triple: &str) -> RunOutput {
    RunOutput {
        exit_code: 0,
        stdout: format!("tk {tag} ({triple})\n").into_bytes(),
        stderr: Vec::new(),
    }
}
