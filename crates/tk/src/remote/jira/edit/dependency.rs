use serde::Deserialize;

use super::EditError;
use crate::domain::backend_operation::BackendItemIdentity;
use crate::domain::backend_outcome::Failure;
use crate::proc::ProcError;
use crate::remote::adapter::{AdapterReadError, ApplyError};
use crate::remote::jira::links::{BlocksType, IssueLink};
use crate::remote::jira::{ISSUE_FIELDS, Issue, JiraAdapter, Target, twg_failure};

#[derive(Clone, Copy)]
pub(super) enum DependencyEdit {
    Add,
    Remove,
}

impl JiraAdapter<'_> {
    /// One matching link satisfies an add. A removal succeeds when Jira shows no match.
    pub(super) fn edit_dependency(
        &self,
        blocked: &BackendItemIdentity,
        blocking: &BackendItemIdentity,
        edit: DependencyEdit,
    ) -> Result<(), EditError> {
        let blocked = self.bound_target(blocked)?;
        let blocking = self.bound_target(blocking)?;
        self.check_edit_version()?;
        let blocks = self.resolve_blocks_type()?;
        let blocking_issue =
            self.get_issue::<Issue>(blocking.issue_key(), blocking.issue_id, ISSUE_FIELDS)?;
        self.check_binding(blocking, &blocking_issue)?;
        let (blocked_issue, link_id) = self.read_dependency(blocked, blocking, &blocks)?;

        let should_be_linked = matches!(edit, DependencyEdit::Add);
        if link_id.is_some() == should_be_linked {
            return Ok(());
        }
        // An unsupported description blocks a write. Jira's link state can
        // still satisfy the Mutation.
        blocking_issue.check_edit_body()?;
        blocked_issue.check_edit_body()?;

        let write = match link_id {
            None => self.run_workitem(&[
                "link",
                "workitem",
                "--id",
                blocking.issue_id,
                "--target-id",
                blocked.issue_id,
                "--link-type-id",
                blocks.id(),
            ]),
            Some(link_id) => self.run_workitem(&["unlink", "workitem", "--link-id", &link_id]),
        };
        // TWG can fail after Jira changes the link.
        let lost_reply = matches!(write, Err(ProcError::OutcomeUnobserved));
        let write_error = match write {
            Ok(output) if output.succeeded() => None,
            Ok(output) => Some(twg_failure("Jira issue link", &output).to_string()),
            Err(error @ ProcError::OutcomeUnobserved) => Some(error.to_string()),
            Err(error) => return Err(error.into()),
        };
        let read_back = self.read_dependency(blocked, blocking, &blocks);
        let outcome_unobserved = lost_reply && read_back.is_err();
        let read_error = match read_back {
            Ok((_, link)) if link.is_some() == should_be_linked => {
                return Ok(());
            }
            Ok((_, Some(_))) => {
                "Jira still reports the link. Check it in Jira, then retry 'tk sync'".into()
            }
            Ok((_, None)) => {
                "Jira does not report the link in the intended direction. Check it in Jira, then retry 'tk sync'".into()
            }
            Err(error) => error.to_string(),
        };
        let detail = match write_error {
            Some(error) => format!("{error}. {read_error}"),
            None => read_error,
        };
        let message = format!(
            "{} blocks {}: could not confirm the Jira Dependency change. {detail}",
            blocking.issue_key(),
            blocked.issue_key()
        );
        if outcome_unobserved {
            return Err(EditError::Command(ApplyError::Unobserved(message)));
        }
        Err(EditError::Failed(Failure::unknown(message)))
    }

    fn read_dependency(
        &self,
        blocked: Target<'_>,
        blocking: Target<'_>,
        blocks: &BlocksType,
    ) -> Result<(Issue, Option<String>), AdapterReadError> {
        let key = blocked.issue_key();
        let fields = [ISSUE_FIELDS, &["issuelinks"]].concat();
        let LinkedIssue { issue, issuelinks } = self.get_issue(key, blocked.issue_id, &fields)?;
        self.check_binding(blocked, &issue)?;
        let link_id = blocks
            .find_blocking_link_id(&issuelinks, blocked, blocking, self.config.project())?
            .map(str::to_owned);
        Ok((issue, link_id))
    }
}

#[derive(Deserialize)]
struct LinkedIssue {
    #[serde(flatten)]
    issue: Issue,
    issuelinks: Vec<IssueLink>,
}
