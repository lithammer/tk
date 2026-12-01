use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use super::priority::{NativePriority, Priorities};
use super::{
    ISSUE_FIELDS, Issue, IssueClass, IssueRef, JiraAdapter, body, error_detail,
    is_positive_integer, project_from_key,
};
use super::{twg_failure, unsupported};
use crate::domain::backend_kind::BackendKind;
use crate::domain::backend_operation::{
    BackendItemIdentity, BackendItemRefresh, BackendPull, BackendPullItem, BackendTicketFields,
    PullBindingObservation,
};
use crate::domain::effort::BackendEffort;
use crate::domain::item_class::ItemClass;
use crate::domain::lifecycle::Lifecycle;
use crate::domain::ticket_kind::TicketKind;
use crate::remote::adapter::AdapterReadError;

const BATCH_SIZE: usize = 50;

impl JiraAdapter<'_> {
    pub(super) fn pull_items(
        &self,
        items: &[BackendItemIdentity],
    ) -> Result<BackendPull, AdapterReadError> {
        let prefix = self.backend_key("");
        let targets = items
            .iter()
            .map(|item| Target::new(item, &prefix, self.config.project()))
            .collect::<Result<Vec<_>, _>>()?;
        if !targets.is_empty() {
            self.check_version()?;
        }

        let mut observed = Vec::new();
        for targets in targets.chunks(BATCH_SIZE) {
            observed.extend(self.read_batch(targets)?);
        }
        let mut tickets: Vec<_> = observed
            .iter()
            .filter(|item| item.ticket.is_some())
            .collect();
        tickets.sort_by_key(|item| item.status == Lifecycle::Done);
        let candidates: Vec<_> = tickets
            .into_iter()
            .map(|item| (item.target.issue_key(), item.target.issue_id))
            .collect();
        let priorities = self.read_priorities(&candidates)?;
        let pulled = observed
            .into_iter()
            .map(|item| item.into_pull_item(priorities.as_ref()))
            .collect::<Result<Vec<_>, _>>()?;
        BackendPull::new(items, pulled).map_err(|error| AdapterReadError::Failed(error.to_string()))
    }

    fn read_batch<'a>(
        &self,
        targets: &[Target<'a>],
    ) -> Result<Vec<Observation<'a>>, AdapterReadError> {
        let issue_ids: Vec<_> = targets.iter().map(|target| target.issue_id).collect();
        let context = targets[0].issue_key();
        let fields = [ISSUE_FIELDS, &["priority", "issuelinks", "parent"]].concat();
        let field_arg = fields.join(",");
        let mut args = vec!["bulk-get"];
        args.extend_from_slice(&issue_ids);
        args.extend(["--fields", &field_arg]);
        let output = self.run_read(&args)?;
        // Read TWG's per-issue errors before falling back to the exit status.
        let reply = self.decode_reply::<Batch>(context, "bulk-get", &output)?;
        if reply.request["issueIdsOrKeys"] != json!(issue_ids)
            || reply.request["fields"] != json!(fields)
        {
            return Err(unsupported(
                context,
                "bulk reply describes a different request",
            ));
        }
        if let Some(error) = &reply.error {
            return Err(unsupported(context, error_detail(error)));
        }
        let batch = reply
            .data
            .ok_or_else(|| unsupported(context, "missing bulk data"))?;
        let mut observed = Vec::with_capacity(targets.len());
        let mut parent_checks = Vec::new();
        let mut entries = batch.items.into_iter();
        for target in targets {
            let item = entries
                .next()
                .ok_or_else(|| unavailable(target.issue_key(), "bulk reply omitted this issue"))?;
            let issue = self.decode_bulk_item(*target, item)?;
            let (item, needs_empty_parent_check) = self.observe(*target, issue)?;
            observed.push(item);
            if needs_empty_parent_check {
                parent_checks.push(*target);
            }
        }
        if entries.next().is_some()
            || reply.meta.partial
            || !complete_counts(&batch.summary, issue_ids.len())
            || !complete_counts(&reply.meta.acquisition, issue_ids.len())
            || reply.meta.evidence["coverage"]["status"] != "complete"
            || reply.meta.evidence["coverage"]["covered"] != json!(issue_ids)
            || reply.meta.evidence["truncation"]["truncated"] != false
        {
            return Err(unsupported(
                context,
                "bulk reply does not prove complete coverage",
            ));
        }
        if !output.succeeded() {
            return Err(twg_failure(context, &output));
        }

        self.confirm_empty_parents(&parent_checks)?;
        Ok(observed)
    }

    fn decode_bulk_item(
        &self,
        target: Target<'_>,
        value: Value,
    ) -> Result<PullIssue, AdapterReadError> {
        let key = target.issue_key();
        let entry: BulkItem =
            serde_json::from_value(value).map_err(|error| unsupported(key, error))?;
        if entry.input != target.issue_id {
            return Err(unsupported(
                key,
                "bulk reply has a different issue or is out of order",
            ));
        }
        if !entry.ok || entry.error.is_some() {
            let detail = entry.error.as_ref().map(error_detail);
            return Err(unavailable(
                key,
                detail.as_deref().unwrap_or("bulk fetch failed"),
            ));
        }
        let value = entry
            .data
            .ok_or_else(|| unavailable(key, "bulk reply omitted issue data"))?;
        if value.get("description").is_none() {
            return Err(unsupported(key, "bulk reply omitted description"));
        }
        let pulled: PullIssue =
            serde_json::from_value(value).map_err(|error| unsupported(key, error))?;
        let issue = &pulled.issue;
        if issue.id != target.issue_id {
            return Err(unsupported(
                key,
                "bulk reply has a different numeric issue ID",
            ));
        }
        if !self.matches_remote(issue) || issue.key != key {
            return Err(moved(key, &issue.key, self.config.project()));
        }
        if issue.summary.is_empty() {
            return Err(unsupported(key, "Jira returned an empty summary"));
        }
        Ok(pulled)
    }

    fn observe<'a>(
        &self,
        target: Target<'a>,
        observed: PullIssue,
    ) -> Result<(Observation<'a>, bool), AdapterReadError> {
        let PullIssue {
            issue,
            priority,
            issuelinks,
            parent,
        } = observed;
        let class = issue.class()?;
        let status = issue.lifecycle()?;

        let mut linked_items = Vec::new();
        let (container, needs_empty_parent_check) = match (class, parent) {
            (_, Parent::Issue(parent)) => {
                let identity = self.linked_identity(target.issue_key(), parent)?;
                let container =
                    (!matches!(class, IssueClass::Epic)).then(|| identity.backend_key.clone());
                linked_items.push(identity);
                (container, false)
            }
            (IssueClass::Epic, _) | (IssueClass::Standard(_), Parent::Empty) => (None, false),
            (IssueClass::Subtask, _) => {
                return Err(unsupported(
                    target.issue_key(),
                    "subtask is missing its Jira parent",
                ));
            }
            (_, Parent::Omitted) => (None, true),
        };
        let mut blocked_by = Vec::new();
        for link in issuelinks {
            let (inward, linked) = match (link.inward_issue, link.outward_issue) {
                (Some(linked), None) => (true, linked),
                (None, Some(linked)) => (false, linked),
                _ => {
                    return Err(unsupported(
                        target.issue_key(),
                        "issue link is missing its direction or endpoint",
                    ));
                }
            };
            let identity = self.linked_identity(target.issue_key(), linked)?;
            if inward && link.kind.name.eq_ignore_ascii_case("Blocks") {
                blocked_by.push(identity.backend_key.clone());
            }
            linked_items.push(identity);
        }

        Ok((
            Observation {
                target,
                title: issue.summary,
                body: body(target.issue_key(), issue.description)?,
                status,
                blocked_by,
                linked_items,
                ticket: class.ticket_kind().map(|kind| TicketObservation {
                    kind,
                    priority,
                    container,
                }),
            },
            needs_empty_parent_check,
        ))
    }

    fn linked_identity(
        &self,
        issue_key: &str,
        linked: IssueRef,
    ) -> Result<BackendItemIdentity, AdapterReadError> {
        if !is_positive_integer(&linked.id)
            || !project_from_key(&linked.key).is_some_and(|project| {
                project.starts_with(|ch: char| ch.is_ascii_alphabetic())
                    && project
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
        {
            return Err(unsupported(
                issue_key,
                "issue link or parent has an invalid Jira identity",
            ));
        }
        Ok(BackendItemIdentity {
            backend_key: self.backend_key(&linked.id),
            display_id: linked.key,
        })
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
        // Bulk fetch can leave out parent. Confirm absence before clearing Containment.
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
                    "bulk reply omitted parent and Jira did not confirm it is empty",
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
}

#[derive(Clone, Copy)]
struct Target<'a> {
    item: &'a BackendItemIdentity,
    issue_id: &'a str,
}

impl<'a> Target<'a> {
    fn new(
        item: &'a BackendItemIdentity,
        prefix: &str,
        project: &str,
    ) -> Result<Self, AdapterReadError> {
        let id = item
            .backend_key
            .strip_prefix(prefix)
            .filter(|id| is_positive_integer(id));
        if let Some(id) = id.filter(|_| project_from_key(&item.display_id) == Some(project)) {
            return Ok(Self { item, issue_id: id });
        }
        Err(AdapterReadError::Failed(format!(
            "{}: stored Jira identity is outside the configured target or invalid. Use 'tk detach {}' to keep the item locally",
            item.display_id, item.display_id
        )))
    }

    fn issue_key(self) -> &'a str {
        &self.item.display_id
    }
}

struct Observation<'a> {
    target: Target<'a>,
    title: String,
    body: String,
    status: Lifecycle,
    blocked_by: Vec<String>,
    linked_items: Vec<BackendItemIdentity>,
    ticket: Option<TicketObservation>,
}

struct TicketObservation {
    kind: TicketKind,
    priority: Option<NativePriority>,
    container: Option<String>,
}

impl Observation<'_> {
    fn into_pull_item(
        self,
        priorities: Option<&Priorities>,
    ) -> Result<BackendPullItem, AdapterReadError> {
        let (ticket_kind, ticket_fields, container) = if let Some(ticket) = self.ticket {
            let priority = priorities
                .expect("Pull reads Priority ranks when it observes a Ticket")
                .map(self.target.issue_key(), ticket.priority.as_ref())?;
            (
                Some(ticket.kind),
                Some(BackendTicketFields {
                    priority,
                    effort: BackendEffort::for_backend(BackendKind::Jira, None),
                }),
                ticket.container,
            )
        } else {
            (None, None, None)
        };
        Ok(BackendPullItem {
            backend_key: self.target.item.backend_key.clone(),
            refresh: BackendItemRefresh {
                binding: Some(PullBindingObservation {
                    item_class: if ticket_kind.is_some() {
                        ItemClass::Ticket
                    } else {
                        ItemClass::Epic
                    },
                    linked_items: self.linked_items,
                }),
                title: self.title,
                body: self.body,
                status: self.status,
                ticket_kind,
                ticket_fields,
                blocked_by: self.blocked_by,
                container,
            },
        })
    }
}

#[derive(Deserialize)]
struct Batch {
    items: Vec<Value>,
    summary: Value,
}

#[derive(Deserialize)]
struct BulkItem {
    input: String,
    ok: bool,
    data: Option<Value>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct PullIssue {
    #[serde(flatten)]
    issue: Issue,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    priority: Option<NativePriority>,
    issuelinks: Vec<IssueLink>,
    #[serde(default, deserialize_with = "present_parent")]
    parent: Parent,
}

#[derive(Default)]
enum Parent {
    #[default]
    Omitted,
    Empty,
    Issue(IssueRef),
}

fn present_parent<'de, D: Deserializer<'de>>(input: D) -> Result<Parent, D::Error> {
    Option::deserialize(input).map(|parent| parent.map_or(Parent::Empty, Parent::Issue))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueLink {
    #[serde(rename = "type")]
    kind: LinkType,
    inward_issue: Option<IssueRef>,
    outward_issue: Option<IssueRef>,
}

#[derive(Deserialize)]
struct LinkType {
    name: String,
}

fn complete_counts(counts: &Value, count: usize) -> bool {
    counts["requested"] == count
        && counts["returned"] == count
        && counts["succeeded"] == count
        && counts["failed"] == 0
        && counts["omitted"] == 0
        && counts["truncated"] == 0
}

fn unavailable(key: &str, detail: &str) -> AdapterReadError {
    AdapterReadError::Failed(format!(
        "{key}: Jira issue unavailable ({detail}). Check access and the issue in Jira, then retry. If it is no longer tracked, use 'tk detach {key}'"
    ))
}

fn moved(key: &str, current: &str, project: &str) -> AdapterReadError {
    AdapterReadError::Failed(format!(
        "{key}: Jira returned {current} with a different key or outside the configured site or project ({project}). Check the issue in Jira or use 'tk detach {key}' to keep it locally"
    ))
}
