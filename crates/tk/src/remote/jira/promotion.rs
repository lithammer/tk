use serde::Deserialize;
use serde_json::{Value, json};

use super::fields::FieldsInput;
use super::{
    IssueClass, IssueRef, IssueType, JiraAdapter, Project, bound_body, decode_native_reply,
    error_detail, is_positive_integer, markdown, twg_failure, unsupported,
};
use crate::domain::backend_operation::{BackendCreate, BackendItemIdentity, BackendItemInspection};
use crate::domain::backend_outcome::BackendCreateOutcome;
use crate::domain::item_class::ItemClass;
use crate::domain::promotion_capability::{
    ContainmentEndpoint, PromotionCapabilities, PromotionRequirements,
};
use crate::domain::ticket_kind::TicketKind;
use crate::proc::{ProcError, RunOutput};
use crate::remote::adapter::AdapterReadError;

impl JiraAdapter<'_> {
    pub(super) fn promotion_capabilities(
        &self,
        mut requirements: PromotionRequirements,
    ) -> Result<PromotionCapabilities, AdapterReadError> {
        let mut capabilities = PromotionCapabilities::none();
        let needs_dependencies = requirements.requires_dependencies();
        let needs_ticket = requirements.requires_item_class(ItemClass::Ticket);
        let needs_epic = requirements.requires_item_class(ItemClass::Epic);
        let creates_items = needs_ticket || needs_epic;
        if !creates_items && !needs_dependencies && !requirements.requires_containment() {
            return Ok(capabilities);
        }

        self.check_read_version()?;
        if let Some(checks) = requirements.containment.take() {
            for check in &checks {
                if check.promotes_under_ticket() {
                    // Jira would need to create a Sub-task. The planner reports
                    // that refusal.
                    continue;
                }
                let ticket = self.containment_endpoint_class(&check.ticket)?;
                let container = self.containment_endpoint_class(&check.container)?;
                if let Some(rule) =
                    IssueClass::parent_refusal(ticket == IssueClass::Subtask, Some(container))
                {
                    return Err(AdapterReadError::Failed(format!(
                        "cannot attach {} to {} in Jira: {rule}. Change the Ticket's Container and retry",
                        check.ticket.display_id, check.container.display_id,
                    )));
                }
            }
            capabilities = capabilities.with_checked_containment(checks);
        }
        if needs_dependencies {
            self.resolve_blocks_type()?;
            capabilities = capabilities.with_dependencies();
        }
        if !creates_items {
            return Ok(capabilities);
        }
        let types = self.project_issue_types()?;
        if needs_ticket {
            capabilities = capabilities.with_item_class(ItemClass::Ticket);
            for kind in [TicketKind::Task, TicketKind::Bug] {
                if requirements.requires_ticket_kind(kind) {
                    types.require(CreateType::Ticket(kind))?;
                    capabilities = capabilities.with_ticket_kind(kind);
                }
            }
        }
        if needs_epic {
            types.require(CreateType::Epic)?;
            capabilities = capabilities.with_item_class(ItemClass::Epic);
        }
        Ok(capabilities)
    }

    pub(super) fn create_issue(&self, create: &BackendCreate) -> BackendCreateOutcome {
        let request = match self.prepare_create(create) {
            Ok(prepared) => prepared,
            Err(error) => return BackendCreateOutcome::rejected(error.to_string()),
        };
        let project = self.config.project();
        let [flag, value] = request.input.args();
        let summary = format!("--summary={}", request.summary);
        let mut args = vec![
            "create",
            "--space",
            project,
            "--type",
            &request.issue_type.id,
            &summary,
            flag,
            value,
            "--yes",
        ];
        if let Some(priority_id) = &request.priority_id {
            args.extend(["--priority", priority_id]);
        }
        let output = match self.run_workitem(&args) {
            Ok(output) => output,
            Err(error @ (ProcError::ExecutableNotFound | ProcError::SpawnFailed)) => {
                return BackendCreateOutcome::rejected(format!(
                    "Jira create did not start: {error}"
                ));
            }
            Err(error @ ProcError::OutcomeUnobserved) => {
                return BackendCreateOutcome::indeterminate(format!("Jira create: {error}"));
            }
        };
        match self.created_identity(&request, &output) {
            Ok(identity) => BackendCreateOutcome::Created(identity),
            Err(error) => {
                // TWG can report an error outside its normal reply envelope.
                let detail = serde_json::from_slice::<Value>(&output.stdout)
                    .ok()
                    .filter(|reply| reply.get("command").is_none() && reply["error"].is_object())
                    .map_or_else(
                        || error.to_string(),
                        |reply| {
                            format!("{project}: Jira create: {}", error_detail(&reply["error"]))
                        },
                    );
                BackendCreateOutcome::indeterminate(detail)
            }
        }
    }

    pub(super) fn inspect_promotion_candidate(
        &self,
        input: &str,
    ) -> Result<BackendItemInspection, AdapterReadError> {
        let prefix = self.browse_url("");
        let key = input.strip_prefix(&prefix).unwrap_or(input);
        let issue = self.read_issue(key)?;
        let class = issue.class()?;
        if class == IssueClass::Subtask {
            return Err(AdapterReadError::Failed(format!(
                "{}: a Jira subtask cannot reconcile a standalone Promotion",
                issue.key
            )));
        }
        if issue.summary.is_empty() {
            return Err(unsupported(&issue.key, "Jira returned an empty summary"));
        }
        let body = bound_body(&issue.key, issue.description, "get reply")?;
        Ok(BackendItemInspection {
            identity: self.identity(&issue.id, issue.key),
            title: issue.summary,
            body,
            classification: class.backend_classification(),
        })
    }

    fn containment_endpoint_class(
        &self,
        endpoint: &ContainmentEndpoint,
    ) -> Result<IssueClass, AdapterReadError> {
        let Some(backend_key) = &endpoint.backend_key else {
            return Ok(match endpoint.class {
                ItemClass::Ticket => IssueClass::Standard(TicketKind::Task),
                ItemClass::Epic => IssueClass::Epic,
            });
        };
        let identity = BackendItemIdentity {
            backend_key: backend_key.clone(),
            display_id: endpoint.display_id.clone(),
        };
        let target = self.bound_target(&identity)?;
        self.read_bound_issue(target, endpoint.class)
            .map(|(_, class)| class)
    }

    fn prepare_create<'a>(
        &self,
        create: &'a BackendCreate,
    ) -> Result<CreateRequest<'a>, AdapterReadError> {
        let (snapshot, required_type, priority) = match create {
            BackendCreate::Ticket {
                snapshot,
                ticket_kind,
                fields,
            } => (snapshot, CreateType::Ticket(*ticket_kind), fields.priority),
            BackendCreate::Epic { snapshot } => (snapshot, CreateType::Epic, None),
        };
        let patch = self.check_twg_1_4_patch()?;
        let description = markdown::to_adf(&snapshot.body).map_err(|detail| {
            AdapterReadError::Failed(format!(
                "cannot send the body to Jira ({detail}). Use 'tk promote cancel <id>', edit the body, and promote again."
            ))
        })?;
        let fields = json!({"description": description});
        let types = self.project_issue_types()?;
        let issue_type = types.require(required_type)?.clone();
        let priority_id = priority
            .map(|rank| self.priority_id_for_create(rank))
            .transpose()?;
        // Write the file after the metadata reads to limit its lifetime.
        let input = FieldsInput::new(fields.to_string(), patch)
            .map_err(|error| AdapterReadError::Failed(error.to_string()))?;
        Ok(CreateRequest {
            issue_type,
            summary: &snapshot.title,
            priority_id,
            fields,
            input,
        })
    }

    fn project_issue_types(&self) -> Result<ProjectIssueTypes, AdapterReadError> {
        let project = self.config.project();
        let output = self.run_jira("space", &["issue-types", "--id-or-key", project])?;
        if !output.succeeded() {
            return Err(twg_failure(project, &output));
        }
        let reply =
            decode_native_reply::<ProjectIssueTypes>(project, "jira.space.issue-types", &output)?;
        if reply.request["site"] != self.config.site() || reply.request["idOrKey"] != project {
            return Err(unsupported(
                project,
                "issue types describe a different request",
            ));
        }
        let types = reply.into_data(project)?;
        if types.space.key != project {
            return Err(unsupported(
                project,
                "issue types belong to a different project",
            ));
        }
        Ok(types)
    }

    fn created_identity(
        &self,
        request: &CreateRequest<'_>,
        output: &RunOutput,
    ) -> Result<BackendItemIdentity, AdapterReadError> {
        let project = self.config.project();
        let reply = decode_native_reply::<CreateReceipt>(project, "jira.workitem.create", output)?;
        let input = &reply.request["input"];
        if input["site"] != self.config.site()
            || input["projectRef"] != project
            || input["issueTypeRef"] != request.issue_type.id
            || input["summary"] != request.summary
            || input["priority"] != json!(request.priority_id)
            || input["extraFields"] != request.fields
        {
            return Err(unsupported(
                project,
                "create receipt describes a different request",
            ));
        }

        // A matching receipt proves creation even if TWG exits nonzero (ADR-0036).
        let receipt = reply.into_data(project)?;
        let issue = receipt.issue;
        if !receipt.success || !issue.reference.in_project(project) {
            return Err(unsupported(
                project,
                "create receipt lacks a confirmed Jira identity",
            ));
        }
        let identity = self.identity(&issue.reference.id, issue.reference.key);
        if issue.rest_url != identity.backend_key
            && !request
                .issue_type
                .matches_proxy_issue_url(&issue.rest_url, &issue.reference.id)
        {
            return Err(unsupported(
                project,
                "create receipt has an inconsistent Jira issue URL",
            ));
        }
        Ok(identity)
    }
}

#[derive(Clone, Copy)]
enum CreateType {
    Ticket(TicketKind),
    Epic,
}

impl CreateType {
    fn name(self) -> &'static str {
        match self {
            Self::Ticket(TicketKind::Task) => "Task",
            Self::Ticket(TicketKind::Bug) => "Bug",
            Self::Epic => "Epic",
        }
    }

    fn class(self) -> IssueClass {
        match self {
            Self::Ticket(kind) => IssueClass::Standard(kind),
            Self::Epic => IssueClass::Epic,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectIssueTypes {
    space: Project,
    issue_types: Vec<ProjectIssueType>,
}

impl ProjectIssueTypes {
    fn require(&self, required: CreateType) -> Result<&ProjectIssueType, AdapterReadError> {
        let name = required.name();
        let mut matching = self.issue_types.iter().filter(|entry| {
            entry.issue_type.name == name && entry.issue_type.class() == Some(required.class())
        });
        if let Some(entry) = matching
            .next()
            .filter(|entry| is_positive_integer(&entry.id) && matching.next().is_none())
        {
            return Ok(entry);
        }
        Err(AdapterReadError::Failed(format!(
            "{}: Jira project needs one usable {name} issue type for Promotion. Check the project's issue type scheme and retry.",
            self.space.key
        )))
    }
}

#[derive(Clone, Deserialize)]
struct ProjectIssueType {
    id: String,
    #[serde(rename = "self")]
    rest_url: String,
    #[serde(flatten)]
    issue_type: IssueType,
}

impl ProjectIssueType {
    fn matches_proxy_issue_url(&self, url: &str, id: &str) -> bool {
        // The project type reply ties the OAuth proxy's cloud ID to this site.
        self.rest_url
            .strip_suffix(&format!("/issuetype/{}", self.id))
            .filter(|root| {
                root.strip_prefix("https://api.atlassian.com/ex/jira/")
                    .and_then(|path| path.strip_suffix("/rest/api/3"))
                    .is_some_and(|cloud| {
                        !cloud.is_empty()
                            && cloud
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    })
            })
            .is_some_and(|root| url == format!("{root}/issue/{id}"))
    }
}

struct CreateRequest<'a> {
    issue_type: ProjectIssueType,
    summary: &'a str,
    priority_id: Option<String>,
    fields: Value,
    input: FieldsInput,
}

#[derive(Deserialize)]
struct CreateReceipt {
    success: bool,
    issue: CreatedIssue,
}

#[derive(Deserialize)]
struct CreatedIssue {
    #[serde(flatten)]
    reference: IssueRef,
    #[serde(rename = "self")]
    rest_url: String,
}
