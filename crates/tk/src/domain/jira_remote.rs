use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Serialize, Deserialize)]
#[serde(try_from = "Input")]
pub(crate) struct JiraRemote {
    site: String,
    project: String,
    done_status: String,
}

#[derive(Debug, Error)]
pub(crate) enum InvalidJiraRemote {
    #[error("Jira --site must be a hostname, such as example.atlassian.net")]
    Site,
    #[error("Jira --project must be a project key, such as PROJ")]
    Project,
    #[error("Jira --done-status must be a non-empty status name")]
    DoneStatus,
}

impl JiraRemote {
    pub(crate) fn new(
        site: &str,
        project: &str,
        done_status: &str,
    ) -> Result<Self, InvalidJiraRemote> {
        if site.len() > 253
            || !site.contains('.')
            || !site.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            })
        {
            return Err(InvalidJiraRemote::Site);
        }
        if !project.starts_with(|ch: char| ch.is_ascii_alphabetic())
            || !project
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(InvalidJiraRemote::Project);
        }
        let done_status = done_status.trim();
        if done_status.is_empty() || done_status.chars().any(char::is_control) {
            return Err(InvalidJiraRemote::DoneStatus);
        }
        Ok(Self {
            site: site.to_ascii_lowercase(),
            project: project.to_ascii_uppercase(),
            done_status: done_status.to_owned(),
        })
    }

    pub(crate) fn site(&self) -> &str {
        &self.site
    }

    pub(crate) fn project(&self) -> &str {
        &self.project
    }

    pub(crate) fn done_status(&self) -> &str {
        &self.done_status
    }

    pub(crate) fn same_target(&self, other: &Self) -> bool {
        self.site == other.site && self.project == other.project
    }
}

#[derive(Deserialize)]
struct Input {
    site: String,
    project: String,
    done_status: String,
}

impl TryFrom<Input> for JiraRemote {
    type Error = InvalidJiraRemote;

    fn try_from(stored: Input) -> Result<Self, Self::Error> {
        Self::new(&stored.site, &stored.project, &stored.done_status)
    }
}
