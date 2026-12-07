use std::io::Write;

use tempfile::NamedTempFile;
use thiserror::Error;

// Leave room for Windows command-line quoting, the executable path, and flags.
const MAX_INLINE_BYTES: usize = 12 * 1024;

const MAX_FILE_BYTES: usize = 256 * 1024;

/// Keeps the temporary file alive through the TWG call.
pub(super) struct FieldsInput {
    argument: String,
    file: Option<NamedTempFile>,
}

#[derive(Debug, Error)]
pub(super) enum FieldsInputError {
    #[error("the Jira field payload exceeds TWG's 256 KiB limit")]
    TooLarge,
    #[error("could not prepare the Jira field payload ({0})")]
    File(#[from] std::io::Error),
    #[error("could not prepare the Jira field payload (the temporary path is not UTF-8)")]
    NonUtf8Path,
}

impl FieldsInput {
    pub(super) fn new(payload: String) -> Result<Self, FieldsInputError> {
        if payload.len() <= MAX_INLINE_BYTES {
            return Ok(Self {
                argument: payload,
                file: None,
            });
        }
        if payload.len() > MAX_FILE_BYTES {
            return Err(FieldsInputError::TooLarge);
        }
        let mut file = NamedTempFile::new()?;
        file.write_all(payload.as_bytes())?;
        let argument = file
            .path()
            .to_str()
            .ok_or(FieldsInputError::NonUtf8Path)?
            .to_owned();
        Ok(Self {
            argument,
            file: Some(file),
        })
    }

    pub(super) fn args(&self) -> [&str; 2] {
        let flag = if self.file.is_some() {
            "--fields-json-input"
        } else {
            "--fields-json"
        };
        [flag, &self.argument]
    }
}
