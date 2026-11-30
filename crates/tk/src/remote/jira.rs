use std::path::Path;

use serde::Deserialize;

use super::adapter::{Adapter, AdapterReadError, ApplyError};
use crate::domain::backend_kind::BackendKind;
use crate::domain::backend_operation::{
    AdoptedItem, AdoptionClass, BackendCreate, BackendEdit, BackendItemAddress,
    BackendItemIdentity, BackendItemInspection, BackendPull,
};
use crate::domain::backend_outcome::{BackendCreateOutcome, BackendEditOutcome};
use crate::domain::jira_remote::JiraRemote;
use crate::domain::lifecycle::Lifecycle;
use crate::domain::promotion_capability::{PromotionCapabilities, PromotionRequirements};
use crate::domain::ticket_kind::TicketKind;
use crate::proc::{ProcError, ProcRunner, RunOutput};

mod adf;

const ISSUE_FIELDS: &str = "summary,description,issuetype,status,project";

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
        let class = issue.adoption_class()?;
        let status = match issue.status.status_category.key.as_str() {
            "new" | "indeterminate" => Lifecycle::Open,
            "done" => Lifecycle::Done,
            other => {
                return Err(AdapterReadError::Failed(format!(
                    "{}: unsupported Jira status category '{other}'",
                    issue.key
                )));
            }
        };
        let body = adf::to_markdown(issue.description).map_err(|detail| {
            AdapterReadError::Failed(format!(
                "{}: unsupported Jira description content ({detail}); edit the description in Jira and retry",
                issue.key
            ))
        })?;
        Ok(AdoptedItem {
            identity: BackendItemIdentity {
                backend_key: format!(
                    "https://{}/rest/api/3/issue/{}",
                    self.config.site(),
                    issue.id
                ),
                display_id: issue.key,
            },
            class,
            title: issue.summary,
            body,
            status,
        })
    }

    fn pull(&mut self, _: &[BackendItemAddress]) -> Result<BackendPull, AdapterReadError> {
        Err(AdapterReadError::Failed(
            "Jira sync is unavailable in this build".into(),
        ))
    }

    fn inspect_item(&mut self, _: &str) -> Result<BackendItemInspection, AdapterReadError> {
        Err(AdapterReadError::Failed(
            "Jira Promotion recovery is unavailable in this build".into(),
        ))
    }

    fn apply_edit(&mut self, _: &BackendEdit) -> Result<BackendEditOutcome, ApplyError> {
        Ok(BackendEditOutcome::rejected(
            "Jira edits are unavailable in this build",
        ))
    }

    fn create_item(&mut self, _: &BackendCreate) -> BackendCreateOutcome {
        BackendCreateOutcome::rejected("Jira Promotion is unavailable in this build")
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
        let output = self.runner.run(
            &[
                "twg",
                "jira",
                "workitem",
                "get",
                &key,
                "--site",
                site,
                "-o",
                "json",
                "--output-summary",
                "none",
                "--api-version",
                "v2",
                "--fields",
                ISSUE_FIELDS,
            ],
            self.cwd,
        )?;
        if !output.succeeded() {
            return Err(twg_failure(input, &output));
        }

        let unsupported = |detail: &str| fail(&format!("unsupported twg Jira response: {detail}"));
        let response: Response =
            serde_json::from_slice(&output.stdout).map_err(|err| unsupported(&err.to_string()))?;
        if response.api_version != "v2"
            || response.command != "jira.workitem.get"
            || response.request.site != site
            || response.meta.source_mode != "native"
            || response.error.is_some()
        {
            return Err(unsupported(
                "expected a successful native v2 response for the configured site",
            ));
        }
        let [issue]: [Issue; 1] = response
            .data
            .try_into()
            .map_err(|_| unsupported("expected exactly one issue"))?;
        if issue.project.key != self.config.project()
            || project_from_key(&issue.key) != Some(self.config.project())
            || issue.url != format!("https://{site}/browse/{}", issue.key)
        {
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
            return Err(unsupported("expected a numeric Jira issue ID"));
        }
        Ok(issue)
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
            "unsupported twg version {version:?}; Jira adoption requires 1.4.4 through 1.4.x"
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    api_version: String,
    command: String,
    request: Request,
    meta: Meta,
    data: Vec<Issue>,
    error: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Request {
    site: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Meta {
    source_mode: String,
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
    fn adoption_class(&self) -> Result<AdoptionClass, AdapterReadError> {
        let issue_type = &self.issuetype;
        match (
            issue_type.hierarchy_level,
            issue_type.subtask,
            issue_type.name.as_str(),
        ) {
            (-1, true, _) | (0, false, "Story" | "Task") => {
                Ok(AdoptionClass::Ticket(TicketKind::Task))
            }
            (0, false, "Bug") => Ok(AdoptionClass::Ticket(TicketKind::Bug)),
            (1, false, "Epic") => Ok(AdoptionClass::Epic),
            _ => Err(AdapterReadError::Failed(format!(
                "{}: unsupported Jira issue type '{}'",
                self.key, issue_type.name
            ))),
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
#[serde(rename_all = "camelCase")]
struct Status {
    status_category: StatusCategory,
}

#[derive(Deserialize)]
struct StatusCategory {
    key: String,
}
