use std::{fs, io};

use crate::cli::{CommandError, Deps};

pub(super) fn check_title_length(title: &str) -> Result<(), CommandError> {
    const LIMIT: usize = 256;
    let length = title.chars().count();
    if length > LIMIT {
        return Err(CommandError::failure(format!(
            "title is too long ({length} characters, maximum {LIMIT})"
        )));
    }
    Ok(())
}

/// Read UTF-8 text. Resolve relative paths from the command's working directory.
/// A path of `-` reads stdin.
pub(super) fn read_file_or_stdin(
    deps: &mut Deps<'_>,
    path: &str,
    stdin_label: &str,
) -> Result<String, CommandError> {
    if path == "-" {
        return io::read_to_string(&mut *deps.stdin).map_err(|err| {
            CommandError::failure(format!("failed to read {stdin_label} from stdin: {err}"))
        });
    }
    fs::read_to_string(deps.cwd.join(path))
        .map_err(|err| CommandError::failure(format!("failed to read '{path}': {err}")))
}
