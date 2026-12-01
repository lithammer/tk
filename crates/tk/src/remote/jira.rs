use std::borrow::Cow;
use std::path::Path;

use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::adapter::{Adapter, AdapterReadError, ApplyError};
use crate::domain::backend_kind::BackendKind;
use crate::domain::backend_operation::{
    AdoptedItem, AdoptionClass, BackendCreate, BackendEdit, BackendItemIdentity,
    BackendItemInspection, BackendPull,
};
use crate::domain::backend_outcome::{BackendCreateOutcome, BackendEditOutcome};
use crate::domain::jira_remote::JiraRemote;
use crate::domain::lifecycle::Lifecycle;
use crate::domain::promotion_capability::{PromotionCapabilities, PromotionRequirements};
use crate::domain::ticket_kind::TicketKind;
use crate::proc::{ProcError, ProcRunner, RunOutput};

mod adf;
mod priority;
mod pull;

const ISSUE_FIELDS: &[&str] = &["summary", "description", "issuetype", "status", "project"];
const PROMOTION_UNAVAILABLE: &str = "Jira Promotion is unavailable in this build";

pub(super) struct JiraAdapter<'a> {
    config: JiraRemote,
    runner: &'a dyn ProcRunner,
    cwd: &'a Path,
}

impl<'a> JiraAdapter<'a> {
    pub(super) fn new(config: JiraRemote, runner: &'a dyn ProcRunner, cwd: &'a Path) -> Self {
        Self {
            config,
            runner,
            cwd,
        }
    }
}

impl Adapter for JiraAdapter<'_> {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::Jira
    }

    fn read_for_adopt(&mut self, input: &str) -> Result<AdoptedItem, AdapterReadError> {
        let issue = self.read_issue(input)?;
        let class = issue
            .class()?
            .ticket_kind()
            .map_or(AdoptionClass::Epic, AdoptionClass::Ticket);
        let status = issue.lifecycle()?;
        let body = body(&issue.key, issue.description)?;
        Ok(AdoptedItem {
            identity: BackendItemIdentity {
                backend_key: self.backend_key(&issue.id),
                display_id: issue.key,
            },
            class,
            title: issue.summary,
            body,
            status,
        })
    }

    fn pull(&mut self, items: &[BackendItemIdentity]) -> Result<BackendPull, AdapterReadError> {
        self.pull_items(items)
    }

    fn inspect_item(&mut self, _: &str) -> Result<BackendItemInspection, AdapterReadError> {
        Err(AdapterReadError::Failed(
            "Jira Promotion recovery is unavailable in this build".into(),
        ))
    }

    fn apply_edit(&mut self, _: &BackendEdit) -> Result<BackendEditOutcome, ApplyError> {
        Err(ApplyError::Unavailable(
            "Jira edits are unavailable in this build",
        ))
    }

    fn check_promotion_support(&self) -> Result<(), AdapterReadError> {
        Err(AdapterReadError::Failed(PROMOTION_UNAVAILABLE.into()))
    }

    fn create_item(&mut self, _: &BackendCreate) -> BackendCreateOutcome {
        BackendCreateOutcome::rejected(PROMOTION_UNAVAILABLE)
    }

    fn resolve_promotion_capabilities(
        &mut self,
        requirements: PromotionRequirements,
    ) -> Result<PromotionCapabilities, AdapterReadError> {
        if requirements == PromotionRequirements::none() {
            return Ok(PromotionCapabilities::none());
        }
        Err(AdapterReadError::Failed(
            "Jira Promotion and relationship delivery are unavailable in this build".into(),
        ))
    }
}

impl JiraAdapter<'_> {
    fn read_issue(&self, input: &str) -> Result<Issue, AdapterReadError> {
        let fail = |detail: &str| AdapterReadError::Failed(format!("{input}: {detail}"));
        let key = input.to_ascii_uppercase();
        let Some(project) = project_from_key(&key) else {
            return Err(fail("expected a Jira issue key such as PROJ-123"));
        };
        if project != self.config.project() {
            return Err(fail(&format!(
                "issue is outside Jira project {}",
                self.config.project()
            )));
        }

        self.check_version()?;
        let site = self.config.site();
        let output = self.run_read(&["get", &key, "--fields", &ISSUE_FIELDS.join(",")])?;
        let response = self
            .decode_success_reply::<Vec<Issue>>(input, "get", &output)?
            .into_data(input)?;
        let [issue]: [Issue; 1] = response
            .try_into()
            .map_err(|_| unsupported(input, "expected exactly one issue"))?;
        if !self.matches_remote(&issue) {
            return Err(fail(&format!(
                "Jira returned {} outside the configured site or project ({site} / {})",
                issue.key,
                self.config.project()
            )));
        }
        if issue.key != key {
            return Err(fail(&format!(
                "Jira returned a different issue key ({}); adopt it by its current key",
                issue.key
            )));
        }
        if !is_positive_integer(&issue.id) {
            return Err(unsupported(input, "expected a numeric Jira issue ID"));
        }
        Ok(issue)
    }

    fn matches_remote(&self, issue: &Issue) -> bool {
        issue.project.key == self.config.project()
            && project_from_key(&issue.key) == Some(self.config.project())
            && issue.url == self.browse_url(&issue.key)
    }

    fn browse_url(&self, key: &str) -> String {
        format!("https://{}/browse/{key}", self.config.site())
    }

    fn backend_key(&self, id: &str) -> String {
        format!("https://{}/rest/api/3/issue/{id}", self.config.site())
    }

    fn run_read(&self, args: &[&str]) -> Result<RunOutput, AdapterReadError> {
        let mut argv = vec!["twg", "jira", "workitem"];
        argv.extend_from_slice(args);
        argv.extend([
            "--site",
            self.config.site(),
            "-o",
            "json",
            "--output-summary",
            "none",
            "--api-version",
            "v2",
        ]);
        Ok(self.runner.run(&argv, self.cwd)?)
    }

    fn decode_reply<T: DeserializeOwned>(
        &self,
        context: &str,
        command: &str,
        output: &RunOutput,
    ) -> Result<Response<T>, AdapterReadError> {
        let response: Response<T> = serde_json::from_slice(&output.stdout).map_err(|err| {
            if output.succeeded() {
                unsupported(context, err)
            } else {
                twg_failure(context, output)
            }
        })?;
        if response.api_version != "v2"
            || response.command != format!("jira.workitem.{command}")
            || response.request["site"] != self.config.site()
            || response.meta.source_mode != "native"
        {
            return Err(unsupported(
                context,
                "expected a native v2 reply for the configured site",
            ));
        }
        Ok(response)
    }

    fn decode_success_reply<T: DeserializeOwned>(
        &self,
        context: &str,
        command: &str,
        output: &RunOutput,
    ) -> Result<Response<T>, AdapterReadError> {
        if !output.succeeded() {
            return Err(twg_failure(context, output));
        }
        self.decode_reply(context, command, output)
    }

    fn query<T: DeserializeOwned>(
        &self,
        context: &str,
        jql: &str,
        limit: usize,
        fields: &str,
    ) -> Result<Vec<T>, AdapterReadError> {
        let output = self.run_read(&[
            "query",
            "--jql",
            jql,
            "--limit",
            &limit.to_string(),
            "--fields",
            fields,
        ])?;
        let reply = self.decode_reply::<Search<T>>(context, "query", &output)?;
        if !output.succeeded() {
            return Err(twg_failure(context, &output));
        }
        if reply.request["jql"] != jql
            || reply.request["maxResults"] != json!(limit)
            || reply.request["fields"] != json!([fields])
        {
            return Err(unsupported(
                context,
                "query reply describes a different request",
            ));
        }
        Ok(reply.into_data(context)?.issues)
    }

    fn check_version(&self) -> Result<(), AdapterReadError> {
        let output = self
            .runner
            .run(&["twg", "--version"], self.cwd)
            .map_err(|err| {
                if matches!(err, ProcError::ExecutableNotFound) {
                    AdapterReadError::Failed(
                        "twg is required for Jira; install Atlassian's Teamwork Graph CLI".into(),
                    )
                } else {
                    AdapterReadError::Env(err)
                }
            })?;
        if !output.succeeded() {
            return Err(twg_failure("twg --version", &output));
        }
        let version = String::from_utf8_lossy(&output.stdout);
        let version = version.trim();
        let patch = version
            .strip_prefix("1.4.")
            .filter(|patch| patch.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|patch| patch.parse::<u32>().ok());
        if patch.is_some_and(|patch| patch >= 4) {
            return Ok(());
        }
        Err(AdapterReadError::Failed(format!(
            "unsupported twg version {version:?}; Jira requires 1.4.4 through 1.4.x"
        )))
    }
}

fn twg_failure(operation: &str, output: &RunOutput) -> AdapterReadError {
    let code = output.exit_code;
    let detail = output.stderr_text();
    let message = if detail.is_empty() {
        format!("{operation}: twg exited {code}")
    } else {
        format!("{operation}: twg exited {code}: {detail}")
    };
    AdapterReadError::Failed(message)
}

fn project_from_key(key: &str) -> Option<&str> {
    let (project, number) = key.rsplit_once('-')?;
    is_positive_integer(number).then_some(project)
}

fn is_positive_integer(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('0') && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn unsupported(context: &str, detail: impl std::fmt::Display) -> AdapterReadError {
    AdapterReadError::Failed(format!(
        "{context}: unsupported twg Jira response ({detail}); check the Jira issue and TWG version, then retry"
    ))
}

fn body(key: &str, description: Value) -> Result<String, AdapterReadError> {
    adf::to_markdown(description).map_err(|detail| {
        AdapterReadError::Failed(format!(
            "{key}: unsupported Jira description content ({detail}); edit the description in Jira and retry"
        ))
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response<T> {
    api_version: String,
    command: String,
    request: Value,
    meta: Meta,
    data: Option<T>,
    error: Option<Value>,
}

impl<T> Response<T> {
    fn into_data(self, context: &str) -> Result<T, AdapterReadError> {
        if let Some(error) = &self.error {
            return Err(unsupported(context, error_detail(error)));
        }
        if self.meta.partial || self.meta.truncated() {
            return Err(unsupported(context, "partial or truncated result"));
        }
        self.data
            .ok_or_else(|| unsupported(context, "missing response data"))
    }
}

fn error_detail(error: &Value) -> Cow<'_, str> {
    let message = error["message"].as_str().unwrap_or("TWG reported an error");
    if message.chars().any(char::is_control) {
        return Cow::Owned(format!("{message:?}"));
    }
    Cow::Borrowed(message)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    source_mode: String,
    #[serde(default)]
    partial: bool,
    #[serde(default)]
    evidence: Value,
    #[serde(default)]
    acquisition: Value,
}

impl Meta {
    fn truncated(&self) -> bool {
        self.evidence["truncation"]["truncated"] == true
            || self.acquisition["truncated"].as_u64().unwrap_or_default() > 0
    }
}

#[derive(Deserialize)]
struct Search<T> {
    issues: Vec<T>,
}

#[derive(Deserialize)]
struct Issue {
    id: String,
    key: String,
    url: String,
    summary: String,
    #[serde(default)]
    description: serde_json::Value,
    issuetype: IssueType,
    status: Status,
    project: Project,
}

impl Issue {
    fn lifecycle(&self) -> Result<Lifecycle, AdapterReadError> {
        match self.status.status_category.key.as_str() {
            "new" | "indeterminate" => Ok(Lifecycle::Open),
            "done" => Ok(Lifecycle::Done),
            other => Err(AdapterReadError::Failed(format!(
                "{}: unsupported Jira status category '{other}'",
                self.key
            ))),
        }
    }

    fn class(&self) -> Result<IssueClass, AdapterReadError> {
        let issue_type = &self.issuetype;
        match (
            issue_type.hierarchy_level,
            issue_type.subtask,
            issue_type.name.as_str(),
        ) {
            (-1, true, _) => Ok(IssueClass::Subtask),
            (0, false, "Story" | "Task") => Ok(IssueClass::Standard(TicketKind::Task)),
            (0, false, "Bug") => Ok(IssueClass::Standard(TicketKind::Bug)),
            (1, false, "Epic") => Ok(IssueClass::Epic),
            _ => Err(AdapterReadError::Failed(format!(
                "{}: unsupported Jira issue type '{}'",
                self.key, issue_type.name
            ))),
        }
    }
}

#[derive(Clone, Copy)]
enum IssueClass {
    Epic,
    Standard(TicketKind),
    Subtask,
}

impl IssueClass {
    fn ticket_kind(self) -> Option<TicketKind> {
        match self {
            Self::Epic => None,
            Self::Standard(kind) => Some(kind),
            Self::Subtask => Some(TicketKind::Task),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueType {
    name: String,
    hierarchy_level: i32,
    subtask: bool,
}

#[derive(Deserialize)]
struct Project {
    key: String,
}

#[derive(Deserialize)]
struct IssueRef {
    id: String,
    key: String,
}

impl IssueRef {
    fn in_project(&self, project: &str) -> bool {
        is_positive_integer(&self.id) && project_from_key(&self.key) == Some(project)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    status_category: StatusCategory,
}

#[derive(Deserialize)]
struct StatusCategory {
    key: String,
}
