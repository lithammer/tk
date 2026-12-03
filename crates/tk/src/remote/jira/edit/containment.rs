use serde::Deserialize;
use serde_json::json;

use super::{EditError, confirm_relationship_write};
use crate::domain::backend_operation::BackendItemIdentity;
use crate::domain::item_class::ItemClass;
use crate::remote::adapter::AdapterReadError;
use crate::remote::jira::{
    ISSUE_FIELDS, Issue, IssueClass, IssueRef, IssueRefMatch, JiraAdapter, Parent, Target,
    unsupported,
};

impl JiraAdapter<'_> {
    pub(super) fn edit_containment(
        &self,
        ticket: &BackendItemIdentity,
        container: Option<(&BackendItemIdentity, ItemClass)>,
    ) -> Result<(), EditError> {
        let ticket = self.bound_target(ticket)?;
        let parent = container
            .map(|(item, class)| self.bound_target(item).map(|target| (target, class)))
            .transpose()?;
        if parent.is_some_and(|(parent, _)| parent.issue_id == ticket.issue_id) {
            return Err(EditError::validation(format!(
                "{}: a Jira issue cannot be its own parent",
                ticket.issue_key()
            )));
        }
        self.check_edit_version()?;

        let (issue, current_parent) = self.read_ticket_parent(ticket)?;
        let parent_class = parent
            .map(|(parent, class)| self.read_bound_issue(parent, class).map(|(_, class)| class))
            .transpose()?;
        let subtask = matches!(current_parent, TicketParent::Subtask(_));
        if let Some(rule) = IssueClass::parent_refusal(subtask, parent_class) {
            return Err(invalid_parent(ticket, rule));
        }
        let requested_parent = parent.map(|(parent, _)| parent);
        if self.confirm_parent_matches(ticket, &current_parent, requested_parent)? {
            return Ok(());
        }
        let issue_type = issue.content.issuetype.clone();
        issue.check_edit_body()?;

        let fields =
            json!({"parent": requested_parent.map(|parent| json!({"id": parent.issue_id}))});
        let write = self.run_workitem(&[
            "update",
            "--id",
            ticket.issue_id,
            "--fields-json",
            &fields.to_string(),
        ]);
        confirm_relationship_write(
            write,
            |output| {
                self.check_receipt(ticket, output, &["parent"])
                    .err()
                    .map(|error| error.to_string())
            },
            |write| {
                let (current, parent) = self.read_ticket_parent(ticket)?;
                if current.content.issuetype != issue_type {
                    return Err(unsupported(
                        ticket.issue_key(),
                        "the Jira issue type changed",
                    ));
                }
                // Jira search can lag after a clear. A matching write receipt
                // and an omitted parent on a direct read confirm the clear.
                if requested_parent.is_none()
                    && matches!(parent, TicketParent::Standard(Parent::Omitted))
                    && write
                        .as_ref()
                        .is_ok_and(|output| self.check_receipt(ticket, output, &["parent"]).is_ok())
                {
                    return Ok(None);
                }
                let confirmed = self.confirm_parent_matches(ticket, &parent, requested_parent)?;
                Ok((!confirmed).then(|| {
                    let expected =
                        requested_parent.map_or("no parent", |parent| parent.issue_key());
                    format!("Jira does not report {expected} as requested")
                }))
            },
            |write_error, read_error| {
                let mut detail = format!(
                    "{}: could not confirm the Jira Containment change. {read_error}. Check the issue in Jira and retry sync.",
                    ticket.issue_key()
                );
                if let Some(error) = write_error {
                    detail.push(' ');
                    detail.push_str(&error);
                }
                detail
            },
        )
    }

    fn read_ticket_parent(
        &self,
        ticket: Target<'_>,
    ) -> Result<(Issue, TicketParent), AdapterReadError> {
        let key = ticket.issue_key();
        let fields = [ISSUE_FIELDS, &["parent"]].concat();
        let IssueParentReply { issue, parent } = self.get_issue(key, ticket.issue_id, &fields)?;
        let class = self.check_binding_class(ticket, ItemClass::Ticket, &issue.content)?;
        if matches!(&parent, Parent::Issue(parent) if !parent.has_valid_identity()) {
            return Err(unsupported(key, "parent has an invalid Jira identity"));
        }
        let parent = match (class, parent) {
            (IssueClass::Standard(_), parent) => TicketParent::Standard(parent),
            (IssueClass::Subtask, Parent::Issue(parent)) => TicketParent::Subtask(parent),
            (IssueClass::Subtask, Parent::Empty | Parent::Omitted) => {
                return Err(unsupported(key, "Sub-task is missing its Jira parent"));
            }
            (IssueClass::Epic, _) => unreachable!("check_binding_class requires a Ticket"),
        };
        Ok((issue, parent))
    }

    fn confirm_parent_matches(
        &self,
        ticket: Target<'_>,
        parent: &TicketParent,
        container: Option<Target<'_>>,
    ) -> Result<bool, AdapterReadError> {
        match (parent, container) {
            (
                TicketParent::Standard(Parent::Issue(parent)) | TicketParent::Subtask(parent),
                Some(container),
            ) => match parent.match_target(container) {
                IssueRefMatch::Same => Ok(true),
                IssueRefMatch::Other => Ok(false),
                IssueRefMatch::KeyChanged | IssueRefMatch::IdChanged => Err(unsupported(
                    ticket.issue_key(),
                    "Jira returned an inconsistent parent identity",
                )),
            },
            (TicketParent::Standard(Parent::Omitted), None) => {
                self.confirm_empty_parents(&[ticket]).map(|()| true)
            }
            (TicketParent::Standard(Parent::Empty), None) => Ok(true),
            _ => Ok(false),
        }
    }
}

fn invalid_parent(ticket: Target<'_>, rule: &str) -> EditError {
    EditError::validation(format!(
        "{}: {rule}. Queue a supported change and use 'tk sync --skip' with this Mutation's sequence",
        ticket.issue_key()
    ))
}

#[derive(Deserialize)]
struct IssueParentReply {
    #[serde(flatten)]
    issue: Issue,
    #[serde(default)]
    parent: Parent,
}

enum TicketParent {
    Standard(Parent),
    Subtask(IssueRef),
}
