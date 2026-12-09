use std::{fs, io};

use crate::cli::{CommandError, Deps};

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
