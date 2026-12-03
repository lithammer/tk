use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::fields::{FieldsInput, FieldsInputError};
use super::priority::NativePriority;
use super::{
    ISSUE_FIELDS, Issue, JiraAdapter, Target, bound_body, decode_native_reply, error_detail,
    markdown, unsupported,
};
use crate::domain::backend_operation::{BackendEdit, BackendItemIdentity};
use crate::domain::backend_outcome::{BackendEditOutcome, Failure, FailureClass};
use crate::domain::item_class::ItemClass;
use crate::domain::lifecycle::Lifecycle;
use crate::domain::mutation_payload::ContentEdit;
use crate::domain::priority::Priority;
use crate::proc::{ProcError, RunOutput};
use crate::remote::adapter::{AdapterReadError, ApplyError};

mod close;
mod containment;
mod dependency;

use dependency::DependencyEdit;

impl JiraAdapter<'_> {
    pub(super) fn apply_issue_edit(
        &self,
        edit: &BackendEdit,
    ) -> Result<BackendEditOutcome, ApplyError> {
        let result = match edit {
            BackendEdit::UpdateTicket { ticket, content } => {
                self.update_content(ticket, ItemClass::Ticket, content)
            }
            BackendEdit::UpdateEpic { epic, content } => {
                self.update_content(epic, ItemClass::Epic, content)
            }
            BackendEdit::SetTicketPriority { ticket, change } => {
                self.update_priority(ticket, change.priority)
            }
            BackendEdit::SetItemStatus {
                item,
                class,
                change,
            } if change.status == Lifecycle::Done => self.close_issue(item, *class),
            BackendEdit::AddDependency { blocked, blocking } => {
                self.edit_dependency(blocked, blocking, DependencyEdit::Add)
            }
            BackendEdit::RemoveDependency { blocked, blocking } => {
                self.edit_dependency(blocked, blocking, DependencyEdit::Remove)
            }
            BackendEdit::SetTicketContainer {
                ticket,
                container,
                container_class,
            } => self.edit_containment(ticket, Some((container, *container_class))),
            BackendEdit::ClearTicketContainer { ticket } => self.edit_containment(ticket, None),
            _ => {
                return Err(ApplyError::Unavailable(
                    "this Jira edit is unavailable in this build",
                ));
            }
        };
        match result {
            Ok(()) => Ok(BackendEditOutcome::Acknowledged),
            Err(EditError::Command(error)) => Err(error),
            Err(EditError::Failed(failure)) => Ok(BackendEditOutcome::Failed(failure)),
        }
    }

    fn update_content(
        &self,
        identity: &BackendItemIdentity,
        class: ItemClass,
        content: &ContentEdit,
    ) -> Result<(), EditError> {
        let target = self.bound_target(identity)?;
        let twg_patch = self.check_edit_version()?;
        let mut fields = Map::new();
        if let Some(title) = content.title() {
            fields.insert("summary".to_owned(), json!(title));
        }
        if let Some(markdown) = content.body() {
            let description = markdown::to_adf(markdown).map_err(|detail| {
                invalid_content(target, &format!("cannot send the body to Jira ({detail})"))
            })?;
            fields.insert(
                "description".to_owned(),
                serde_json::to_value(description).expect("ADF nodes serialize as JSON"),
            );
        }
        let payload = serde_json::to_string(&fields).expect("Jira fields serialize as JSON");
        self.check_edit_target(target, class)?;
        let input = FieldsInput::new(payload, twg_patch)
            .map_err(|error| edit_fields_error(target, &error))?;
        let [flag, value] = input.args();
        let output = self.run_workitem(&["update", "--id", target.issue_id, flag, value])?;
        let expected: Vec<_> = fields.keys().map(String::as_str).collect();
        self.confirm_update(target, &output, &expected)
    }

    fn update_priority(
        &self,
        identity: &BackendItemIdentity,
        priority: Option<Priority>,
    ) -> Result<(), EditError> {
        let target = self.bound_target(identity)?;
        self.check_edit_version()?;
        if priority.is_none() {
            let current = self.read_priority_for_clear(target)?;
            if current.as_ref().is_none_or(NativePriority::is_unset) {
                return Ok(());
            }
        }
        let native_id = self.resolve_priority_id(target, priority)?;
        self.check_edit_target(target, ItemClass::Ticket)?;
        let output =
            self.run_workitem(&["update", "--id", target.issue_id, "--priority", &native_id])?;
        self.confirm_update(target, &output, &["priority"])
    }

    fn check_edit_version(&self) -> Result<u32, EditError> {
        self.check_twg_1_4_patch().map_err(|error| match error {
            AdapterReadError::Env(error) => error.into(),
            AdapterReadError::Failed(detail) => EditError::Command(ApplyError::Preparation(detail)),
        })
    }

    fn check_edit_target(
        &self,
        target: Target<'_>,
        class: ItemClass,
    ) -> Result<(), AdapterReadError> {
        self.read_edit_issue(target, class)?.check_edit_body()
    }

    /// Call `Issue::check_edit_body` before writing to Jira.
    fn read_edit_issue(
        &self,
        target: Target<'_>,
        class: ItemClass,
    ) -> Result<Issue, AdapterReadError> {
        self.read_bound_issue(target, class).map(|(issue, _)| issue)
    }

    fn read_priority_for_clear(
        &self,
        target: Target<'_>,
    ) -> Result<Option<NativePriority>, AdapterReadError> {
        let key = target.issue_key();
        let fields = [ISSUE_FIELDS, &["priority"]].concat();
        let PriorityIssue { issue, priority } = self.get_issue(key, target.issue_id, &fields)?;
        let PriorityValue(priority) =
            priority.ok_or_else(|| unsupported(key, "get reply omitted Priority"))?;
        self.check_binding_class(target, ItemClass::Ticket, &issue.content)?;
        issue.check_edit_body()?;
        if priority.as_ref().is_some_and(|value| !value.has_valid_id()) {
            return Err(unsupported(key, "get reply has an invalid Priority ID"));
        }
        Ok(priority)
    }

    fn confirm_update(
        &self,
        target: Target<'_>,
        output: &RunOutput,
        fields: &[&str],
    ) -> Result<(), EditError> {
        let key = target.issue_key();
        self.check_receipt(target, output, fields).map_err(|error| {
            EditError::Failed(Failure::unknown(format!(
                "{key}: could not confirm the whole Jira edit. Check the issue in Jira and retry sync. {error}"
            )))
        })
    }

    fn check_receipt(
        &self,
        target: Target<'_>,
        output: &RunOutput,
        fields: &[&str],
    ) -> Result<(), AdapterReadError> {
        let key = target.issue_key();
        let reply = decode_native_reply::<Value>(key, "jira.workitem.update", output)?;
        if let Some(error) = &reply.error {
            return Err(unsupported(key, error_detail(error)));
        }
        if !self.edit_reply_matches_site(&reply.request)
            || reply.request["issueKey"] != key
            || !same_fields(
                reply.request["fields"].as_array().map(Vec::as_slice),
                fields,
            )
        {
            return Err(unsupported(
                key,
                "update receipt describes a different request",
            ));
        }
        let receipt: UpdateReceipt = serde_json::from_value(reply.into_data(key)?)
            .map_err(|error| unsupported(key, error))?;
        if receipt.issue.key != key || receipt.issue.issue_id != target.issue_id {
            return Err(unsupported(
                key,
                "update receipt identifies a different Jira issue",
            ));
        }
        for field in fields {
            let mut results = receipt
                .results
                .iter()
                .filter(|result| result.field_id == *field);
            let Some(result) = results.next().filter(|_| results.next().is_none()) else {
                return Err(unsupported(
                    key,
                    format!("update receipt lacks one result for {field}"),
                ));
            };
            if !result.success || result.error.is_some() {
                let detail = result
                    .error
                    .as_ref()
                    .map_or_else(|| "TWG did not acknowledge the field".into(), error_detail);
                return Err(AdapterReadError::Failed(format!("{field}: {detail}")));
            }
        }
        if !output.succeeded() || !receipt.success || receipt.results.len() != fields.len() {
            return Err(unsupported(
                key,
                "TWG did not confirm a complete field update",
            ));
        }
        Ok(())
    }

    fn edit_reply_matches_site(&self, request: &Value) -> bool {
        // TWG may omit the site. The bound issue read checks the browse URL.
        request
            .get("site")
            .is_none_or(|site| site == self.config.site())
    }
}

/// TWG can fail after Jira applies the change. The read-back returns
/// `Ok(None)` when Jira already shows the requested relationship.
fn confirm_relationship_write(
    write: Result<RunOutput, ProcError>,
    receipt_error: impl FnOnce(&RunOutput) -> Option<String>,
    read_back: impl FnOnce(&Result<RunOutput, ProcError>) -> Result<Option<String>, AdapterReadError>,
    failure: impl FnOnce(Option<String>, String) -> String,
) -> Result<(), EditError> {
    if let Err(error @ (ProcError::ExecutableNotFound | ProcError::SpawnFailed)) = write {
        return Err(error.into());
    }

    let read = read_back(&write);
    let unobserved = read.is_err()
        && match &write {
            Err(ProcError::OutcomeUnobserved) => true,
            Ok(output) => !output.succeeded() && output.stdout.is_empty(),
            _ => false,
        };
    let read_error = match read {
        Ok(None) => return Ok(()),
        Ok(Some(detail)) => detail,
        Err(error) => error.to_string(),
    };
    let write_error = match write {
        Ok(output) => receipt_error(&output),
        Err(error) => Some(error.to_string()),
    };
    let message = failure(write_error, read_error);
    if unobserved {
        return Err(EditError::Command(ApplyError::Unobserved(message)));
    }
    Err(EditError::Failed(Failure::unknown(message)))
}

impl Issue {
    fn check_edit_body(self) -> Result<(), AdapterReadError> {
        bound_body(&self.content.key, self.content.description, "get reply").map(drop)
    }
}

fn same_fields(actual: Option<&[Value]>, expected: &[&str]) -> bool {
    actual.is_some_and(|actual| {
        actual.len() == expected.len()
            && expected
                .iter()
                .all(|field| actual.iter().any(|value| value == *field))
    })
}

fn invalid_content(target: Target<'_>, detail: &str) -> EditError {
    EditError::validation(format!(
        "{}: {detail}; queue a corrected edit and use 'tk sync --skip' with this Mutation's sequence",
        target.issue_key()
    ))
}

fn edit_fields_error(target: Target<'_>, error: &FieldsInputError) -> EditError {
    match error {
        FieldsInputError::TooLarge => invalid_content(target, &error.to_string()),
        _ => EditError::Command(ApplyError::Preparation(format!(
            "{}: {error}",
            target.issue_key()
        ))),
    }
}

enum EditError {
    Failed(Failure),
    Command(ApplyError),
}

impl EditError {
    fn validation(detail: String) -> Self {
        Self::Failed(Failure {
            detail,
            class: FailureClass::Validation,
            retry_after_s: None,
        })
    }
}

impl From<AdapterReadError> for EditError {
    fn from(error: AdapterReadError) -> Self {
        match error {
            AdapterReadError::Env(error) => error.into(),
            AdapterReadError::Failed(detail) => Self::Failed(Failure::unknown(detail)),
        }
    }
}

impl From<ProcError> for EditError {
    fn from(error: ProcError) -> Self {
        Self::Command(error.into())
    }
}

#[derive(Deserialize)]
struct PriorityIssue {
    #[serde(flatten)]
    issue: Issue,
    #[serde(default, deserialize_with = "super::super::present")]
    priority: Option<PriorityValue>,
}

#[derive(Deserialize)]
#[serde(transparent)]
struct PriorityValue(Option<NativePriority>);

#[derive(Deserialize)]
struct UpdateReceipt {
    issue: UpdatedIssue,
    results: Vec<UpdateResult>,
    success: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdatedIssue {
    key: String,
    issue_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UpdateResult {
    field_id: String,
    success: bool,
    error: Option<Value>,
}
