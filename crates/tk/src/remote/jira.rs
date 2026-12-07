use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};

use super::adapter::{Adapter, AdapterReadError, ApplyError};
use crate::domain::backend_kind::BackendKind;
use crate::domain::backend_operation::{
    AdoptedItem, BackendCreate, BackendEdit, BackendItemClassification, BackendItemIdentity,
    BackendItemInspection, BackendPull, BoundItemContent,
};
use crate::domain::backend_outcome::{BackendCreateOutcome, BackendEditOutcome};
use crate::domain::item_class::ItemClass;
use crate::domain::jira_remote::JiraRemote;
use crate::domain::lifecycle::Lifecycle;
use crate::domain::mutation_payload::TitleBody;
use crate::domain::promotion_capability::{PromotionCapabilities, PromotionRequirements};
use crate::domain::ticket_kind::TicketKind;
use crate::proc::{ProcError, ProcRunner, RunOutput};

mod adf;
mod edit;
mod fields;
mod links;
mod markdown;
mod priority;
mod promotion;
mod pull;

const ISSUE_FIELDS: &[&str] = &["summary", "description", "issuetype", "status", "project"];

pub(super) struct JiraAdapter<'a> {
    config: JiraRemote,
    runner: &'a dyn ProcRunner,
    cwd: &'a Path,
    validated_twg: Cell<bool>,
}

impl<'a> JiraAdapter<'a> {
    pub(super) fn new(config: JiraRemote, runner: &'a dyn ProcRunner, cwd: &'a Path) -> Self {
        Self {
            config,
            runner,
            cwd,
            validated_twg: Cell::new(false),
        }
    }
}

impl Adapter for JiraAdapter<'_> {
    fn backend_kind(&self) -> BackendKind {
        BackendKind::Jira
    }

    fn read_for_adopt(&mut self, input: &str) -> Result<AdoptedItem, AdapterReadError> {
        let issue = self.read_issue(input)?;
        let classification = issue.content.class()?.backend_classification();
        let status = issue.lifecycle()?;
        let issue = issue.content;
        let body = body(&issue.key, issue.description.unwrap_or_default())?;
        Ok(AdoptedItem {
            identity: self.identity(&issue.id, issue.key),
            classification,
            title: issue.summary,
            body,
            status,
        })
    }

    fn pull(&mut self, items: &[BackendItemIdentity]) -> Result<BackendPull, AdapterReadError> {
        self.pull_items(items)
    }

    fn read_bound_content(
        &mut self,
        item: &BackendItemIdentity,
    ) -> Result<BoundItemContent, AdapterReadError> {
        let target = self.bound_target(item)?;
        self.check_read_version()?;
        let issue: IssueContent = self.get_issue(
            target.issue_key(),
            target.issue_id,
            &["summary", "description", "issuetype", "project"],
        )?;
        self.check_binding(target, &issue)?;
        let item_class = issue.class()?.item_class();
        let TitleBody { title, body } = issue.into_title_body()?;
        Ok(BoundItemContent {
            title,
            body,
            item_class: Some(item_class),
        })
    }

    fn inspect_item(&mut self, key: &str) -> Result<BackendItemInspection, AdapterReadError> {
        self.inspect_promotion_candidate(key)
    }

    fn apply_edit(&mut self, edit: &BackendEdit) -> Result<BackendEditOutcome, ApplyError> {
        self.apply_issue_edit(edit)
    }

    fn create_item(&mut self, create: &BackendCreate) -> BackendCreateOutcome {
        self.create_issue(create)
    }

    fn resolve_promotion_capabilities(
        &mut self,
        requirements: PromotionRequirements,
    ) -> Result<PromotionCapabilities, AdapterReadError> {
        self.promotion_capabilities(requirements)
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

        self.check_read_version()?;
        let site = self.config.site();
        let issue: Issue = self.get_issue(input, &key, ISSUE_FIELDS)?;
        let content = &issue.content;
        if !self.matches_remote(content) {
            return Err(fail(&format!(
                "Jira returned {} outside the configured site or project ({site} / {})",
                content.key,
                self.config.project()
            )));
        }
        if content.key != key {
            return Err(fail(&format!(
                "Jira returned a different issue key ({}); use its current key",
                content.key
            )));
        }
        if !is_positive_integer(&content.id) {
            return Err(unsupported(input, "expected a numeric Jira issue ID"));
        }
        Ok(issue)
    }

    fn get_issue<T: DeserializeOwned>(
        &self,
        context: &str,
        issue_id: &str,
        fields: &[&str],
    ) -> Result<T, AdapterReadError> {
        let output = self.run_workitem(&["get", issue_id, "--fields", &fields.join(",")])?;
        let reply = self
            .decode_success_reply::<Vec<T>>(context, "get", &output)?
            .into_data(context)?;
        let [issue]: [T; 1] = reply
            .try_into()
            .map_err(|_| unsupported(context, "expected exactly one issue"))?;
        Ok(issue)
    }

    fn matches_remote(&self, issue: &IssueContent) -> bool {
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

    fn identity(&self, id: &str, display_id: String) -> BackendItemIdentity {
        BackendItemIdentity {
            backend_key: self.backend_key(id),
            display_id,
        }
    }

    fn run_workitem(&self, args: &[&str]) -> Result<RunOutput, ProcError> {
        self.run_jira("workitem", args)
    }

    fn run_jira(&self, resource: &str, args: &[&str]) -> Result<RunOutput, ProcError> {
        let mut argv = vec!["twg", "jira", resource];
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
        self.runner.run(&argv, self.cwd)
    }

    fn decode_reply<T: DeserializeOwned>(
        &self,
        context: &str,
        command: &str,
        output: &RunOutput,
    ) -> Result<Response<T>, AdapterReadError> {
        let response = decode_native_reply(context, &format!("jira.workitem.{command}"), output)?;
        if response.request["site"] != self.config.site() {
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
        let output = self.run_workitem(&[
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

    fn confirm_empty_parents(&self, targets: &[Target<'_>]) -> Result<(), AdapterReadError> {
        let Some(first) = targets.first() else {
            return Ok(());
        };
        let ids = targets
            .iter()
            .map(|target| target.issue_id)
            .collect::<Vec<_>>()
            .join(", ");
        // An omitted parent field carries no proof of absence.
        let jql = format!(
            "project = \"{}\" AND id IN ({ids}) AND parent IS EMPTY",
            self.config.project()
        );
        let found = self.query::<IssueRef>(first.issue_key(), &jql, targets.len(), "key")?;
        let mut by_id = BTreeMap::new();
        for issue in &found {
            if by_id
                .insert(issue.id.as_str(), issue.key.as_str())
                .is_some()
            {
                return Err(unsupported(
                    first.issue_key(),
                    "duplicate issue in parent check",
                ));
            }
        }
        for target in targets {
            if by_id.remove(target.issue_id) != Some(target.issue_key()) {
                return Err(unsupported(
                    target.issue_key(),
                    "Jira omitted parent and did not confirm it is empty",
                ));
            }
        }
        if !by_id.is_empty() {
            return Err(unsupported(
                first.issue_key(),
                "parent check returned an unexpected issue",
            ));
        }
        Ok(())
    }

    fn check_read_version(&self) -> Result<(), AdapterReadError> {
        self.check_twg_version().map_err(|error| match error {
            AdapterReadError::Env(ProcError::ExecutableNotFound) => AdapterReadError::Failed(
                "twg is required for Jira. Install Atlassian's Teamwork Graph CLI".into(),
            ),
            other => other,
        })
    }

    fn check_twg_version(&self) -> Result<(), AdapterReadError> {
        if self.validated_twg.get() {
            return Ok(());
        }
        let output = self.runner.run(&["twg", "--version"], self.cwd)?;
        if !output.succeeded() {
            return Err(twg_failure("twg --version", &output));
        }
        let version = String::from_utf8_lossy(&output.stdout);
        let version = version.trim();
        let supported = version
            .strip_prefix("1.")
            .and_then(|version| version.split_once('.'))
            .is_some_and(|(minor, patch)| {
                [minor, patch].into_iter().all(|part| {
                    !part.is_empty()
                        && (part == "0" || !part.starts_with('0'))
                        && part.bytes().all(|byte| byte.is_ascii_digit())
                }) && minor.parse::<u64>().is_ok_and(|minor| minor >= 5)
            });
        if !supported {
            return Err(AdapterReadError::Failed(format!(
                "unsupported twg version {version:?}; Jira requires a stable version >=1.5.0,<2.0.0"
            )));
        }
        self.validated_twg.set(true);
        Ok(())
    }

    fn bound_target<'a>(
        &self,
        item: &'a BackendItemIdentity,
    ) -> Result<Target<'a>, AdapterReadError> {
        let prefix = self.backend_key("");
        let id = item
            .backend_key
            .strip_prefix(&prefix)
            .filter(|id| is_positive_integer(id));
        if let Some(id) =
            id.filter(|_| project_from_key(&item.display_id) == Some(self.config.project()))
        {
            return Ok(Target { item, issue_id: id });
        }
        Err(AdapterReadError::Failed(format!(
            "{}: stored Jira identity is outside the configured target or invalid. Use 'tk detach {}' to keep the item locally",
            item.display_id, item.display_id
        )))
    }

    fn read_bound_issue(
        &self,
        target: Target<'_>,
        class: ItemClass,
    ) -> Result<(Issue, IssueClass), AdapterReadError> {
        let issue: Issue = self.get_issue(target.issue_key(), target.issue_id, ISSUE_FIELDS)?;
        let issue_class = self.check_binding_class(target, class, &issue.content)?;
        Ok((issue, issue_class))
    }

    fn check_binding_class(
        &self,
        target: Target<'_>,
        class: ItemClass,
        issue: &IssueContent,
    ) -> Result<IssueClass, AdapterReadError> {
        let key = target.issue_key();
        self.check_binding(target, issue)?;
        let issue_class = issue.class()?;
        if issue_class.item_class() != class {
            return Err(AdapterReadError::Failed(format!(
                "{key}: Jira issue class changed. Check the issue in Jira or use 'tk detach {key}' to keep it locally"
            )));
        }
        Ok(issue_class)
    }

    fn check_binding(
        &self,
        target: Target<'_>,
        issue: &IssueContent,
    ) -> Result<(), AdapterReadError> {
        if issue.id != target.issue_id {
            return Err(unsupported(
                target.issue_key(),
                "reply has a different numeric issue ID",
            ));
        }
        if !self.matches_remote(issue) || issue.key != target.issue_key() {
            return Err(moved(target.issue_key(), &issue.key, self.config.project()));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Target<'a> {
    item: &'a BackendItemIdentity,
    issue_id: &'a str,
}

impl<'a> Target<'a> {
    fn issue_key(self) -> &'a str {
        &self.item.display_id
    }
}

fn decode_native_reply<T: DeserializeOwned>(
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
        || response.command != command
        || response.meta.source_mode != "native"
    {
        return Err(unsupported(
            context,
            "expected a native v2 reply for the configured site",
        ));
    }
    Ok(response)
}

fn moved(key: &str, current: &str, project: &str) -> AdapterReadError {
    AdapterReadError::Failed(format!(
        "{key}: Jira returned {current} with a different key or outside the configured site or project ({project}). Check the issue in Jira or use 'tk detach {key}' to keep it locally"
    ))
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

// Fail the read on unsupported descriptions to preserve the stored body.
fn body(key: &str, description: Value) -> Result<String, AdapterReadError> {
    adf::to_markdown(description).map_err(|detail| {
        AdapterReadError::Failed(format!(
            "{key}: unsupported Jira description content ({detail}); edit the description in Jira and retry"
        ))
    })
}

// Adopt treats an omitted description as empty. Pull and pre-write checks
// require the field so they can tell an incomplete reply from an empty body.
fn bound_body(
    key: &str,
    description: Option<Value>,
    reply: &str,
) -> Result<String, AdapterReadError> {
    let description =
        description.ok_or_else(|| unsupported(key, format!("{reply} omitted description")))?;
    body(key, description)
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
struct IssueContent {
    id: String,
    key: String,
    url: String,
    summary: String,
    #[serde(default, deserialize_with = "super::present")]
    description: Option<Value>,
    issuetype: IssueType,
    project: Project,
}

#[derive(Deserialize)]
struct Issue {
    #[serde(flatten)]
    content: IssueContent,
    status: Status,
}

impl Issue {
    fn lifecycle(&self) -> Result<Lifecycle, AdapterReadError> {
        match self.status.status_category.key.as_str() {
            "new" | "indeterminate" => Ok(Lifecycle::Open),
            "done" => Ok(Lifecycle::Done),
            other => Err(AdapterReadError::Failed(format!(
                "{}: unsupported Jira status category '{other}'",
                self.content.key
            ))),
        }
    }
}

impl IssueContent {
    fn class(&self) -> Result<IssueClass, AdapterReadError> {
        self.issuetype.class().ok_or_else(|| {
            AdapterReadError::Failed(format!(
                "{}: unsupported Jira issue type '{}'",
                self.key, self.issuetype.name
            ))
        })
    }

    fn check_summary(&self) -> Result<(), AdapterReadError> {
        if self.summary.is_empty() {
            return Err(unsupported(&self.key, "Jira returned an empty summary"));
        }
        Ok(())
    }

    fn into_title_body(self) -> Result<TitleBody, AdapterReadError> {
        self.check_summary()?;
        let body = bound_body(&self.key, self.description, "get reply")?;
        Ok(TitleBody {
            title: self.summary,
            body,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IssueClass {
    Epic,
    Standard(TicketKind),
    Subtask,
}

impl IssueClass {
    fn item_class(self) -> ItemClass {
        match self {
            Self::Epic => ItemClass::Epic,
            Self::Standard(_) | Self::Subtask => ItemClass::Ticket,
        }
    }

    fn parent_refusal(subtask: bool, parent: Option<Self>) -> Option<&'static str> {
        match (subtask, parent) {
            (false, Some(Self::Epic) | None) | (true, Some(Self::Standard(_))) => None,
            (false, _) => Some("a Task, Story, or Bug can only attach to an Epic"),
            (true, _) => Some("a Sub-task must have a Task, Story, or Bug as its parent"),
        }
    }

    fn backend_classification(self) -> BackendItemClassification {
        self.ticket_kind().map_or(
            BackendItemClassification::Epic,
            BackendItemClassification::Ticket,
        )
    }

    fn ticket_kind(self) -> Option<TicketKind> {
        match self {
            Self::Epic => None,
            Self::Standard(kind) => Some(kind),
            Self::Subtask => Some(TicketKind::Task),
        }
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct IssueType {
    name: String,
    hierarchy_level: i32,
    subtask: bool,
}

impl IssueType {
    fn class(&self) -> Option<IssueClass> {
        match (self.hierarchy_level, self.subtask, self.name.as_str()) {
            (-1, true, _) => Some(IssueClass::Subtask),
            (0, false, "Story" | "Task") => Some(IssueClass::Standard(TicketKind::Task)),
            (0, false, "Bug") => Some(IssueClass::Standard(TicketKind::Bug)),
            (1, false, "Epic") => Some(IssueClass::Epic),
            _ => None,
        }
    }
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

#[derive(Default)]
enum Parent {
    #[default]
    Omitted,
    Empty,
    Issue(IssueRef),
}

impl<'de> Deserialize<'de> for Parent {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        Option::deserialize(input).map(|parent| parent.map_or(Self::Empty, Self::Issue))
    }
}

enum IssueRefMatch {
    Same,
    Other,
    KeyChanged,
    IdChanged,
}

impl IssueRef {
    fn match_target(&self, target: Target<'_>) -> IssueRefMatch {
        match (self.id == target.issue_id, self.key == target.issue_key()) {
            (true, true) => IssueRefMatch::Same,
            (false, false) => IssueRefMatch::Other,
            (true, false) => IssueRefMatch::KeyChanged,
            (false, true) => IssueRefMatch::IdChanged,
        }
    }

    fn in_project(&self, project: &str) -> bool {
        is_positive_integer(&self.id) && project_from_key(&self.key) == Some(project)
    }

    fn has_valid_identity(&self) -> bool {
        is_positive_integer(&self.id)
            && project_from_key(&self.key).is_some_and(|project| {
                project.starts_with(|ch: char| ch.is_ascii_alphabetic())
                    && project
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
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
