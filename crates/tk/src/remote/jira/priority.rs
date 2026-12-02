use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::Value;

use super::{IssueRef, JiraAdapter, Target, is_positive_integer, unsupported};
use crate::domain::priority::Priority;
use crate::remote::adapter::AdapterReadError;

const TK_PRIORITY_BY_RANK: [Priority; 4] = [Priority::P0, Priority::P1, Priority::P2, Priority::P3];
const CREATE_PRIORITY_SOURCE_LIMIT: usize = 10;

impl JiraAdapter<'_> {
    pub(super) fn priority_id_for_create(
        &self,
        rank: Priority,
    ) -> Result<String, AdapterReadError> {
        let project = self.config.project();
        let jql = format!(r#"project = "{project}" ORDER BY updated DESC"#);
        let sources = self.query::<IssueRef>(project, &jql, CREATE_PRIORITY_SOURCE_LIMIT, "key")?;
        let [first, remaining @ ..] = sources.as_slice() else {
            return Err(rank_error(
                project,
                "Jira returned no issue to read Priority choices from",
            ));
        };
        let mut ids = BTreeSet::new();
        if sources.len() > CREATE_PRIORITY_SOURCE_LIMIT
            || sources
                .iter()
                .any(|issue| !issue.in_project(project) || !ids.insert(&issue.id))
        {
            return Err(unsupported(
                project,
                "Jira returned an invalid Priority metadata source",
            ));
        }
        let remaining = remaining
            .iter()
            .map(|issue| (issue.key.as_str(), issue.id.as_str()))
            .collect::<Vec<_>>();
        let ranked = self.read_priorities((&first.key, &first.id), &remaining)?;
        Ok(ranked.jira_id(rank).to_owned())
    }

    pub(super) fn resolve_priority_id(
        &self,
        target: Target<'_>,
        priority: Option<Priority>,
    ) -> Result<String, AdapterReadError> {
        let key = target.issue_key();
        let choices = self.read_choices(key, target.issue_id)?;
        let Some(priority) = priority else {
            let [unset] = choices.unset.as_slice() else {
                return Err(rank_error(
                    key,
                    "clearing Priority needs one editable 'Not Set' choice",
                ));
            };
            return Ok(unset.id.clone());
        };
        let ranked = self.rank_choices(key, choices.into_rankable(key)?)?;
        Ok(ranked.jira_id(priority).to_owned())
    }

    pub(super) fn read_priorities(
        &self,
        first: (&str, &str),
        remaining: &[(&str, &str)],
    ) -> Result<Priorities, AdapterReadError> {
        let (context, _) = first;
        let mut candidates = std::iter::once(first).chain(remaining.iter().copied());
        let mut first_failure = None;
        for (key, issue_id) in candidates.clone() {
            match self.read_rankable_choices(key, issue_id) {
                Ok(choices) => return self.rank_choices(key, choices),
                Err(error @ AdapterReadError::Env(_)) => return Err(error),
                Err(error) => {
                    first_failure.get_or_insert(error);
                }
            }
        }

        // Edit screens and workflow state can hide Priority on an issue.
        let ids = candidates
            .clone()
            .map(|(_, id)| id)
            .collect::<Vec<_>>()
            .join(", ");
        let jql = format!(
            r#"project = "{}" AND id NOT IN ({ids}) AND statusCategory != Done ORDER BY updated DESC"#,
            self.config.project()
        );
        let sources = self.query::<IssueRef>(context, &jql, 1, "key")?;
        if let [source] = sources.as_slice() {
            if !source.in_project(self.config.project())
                || candidates.any(|(_, id)| id == source.id)
            {
                return Err(unsupported(
                    context,
                    "Jira returned an invalid Priority metadata source",
                ));
            }
            let choices = self.read_rankable_choices(&source.key, &source.id)?;
            return self.rank_choices(&source.key, choices);
        }
        Err(first_failure.expect("at least one Priority source was tried"))
    }

    fn read_choices(&self, context: &str, issue_id: &str) -> Result<Choices, AdapterReadError> {
        let output = self.run_workitem(&[
            "field",
            "update-metadata",
            "--id",
            issue_id,
            "--include-system-fields",
        ])?;
        let reply =
            self.decode_success_reply::<EditableFields>(context, "field.update-metadata", &output)?;
        if reply.request["id"] != issue_id || reply.request["includeSystemFields"] != true {
            return Err(unsupported(
                context,
                "edit metadata describes a different request",
            ));
        }

        let fields = reply.into_data(context)?.fields;
        let mut priority_fields = fields.into_iter().filter(|field| field.key == "priority");
        let choices = priority_fields
            .next()
            .and_then(|field| field.allowed_values)
            .filter(|_| priority_fields.next().is_none())
            .ok_or_else(|| {
                rank_error(
                    context,
                    "issue edit metadata lacks effective Priority choices",
                )
            })?;

        let choices: Vec<NativePriority> =
            serde_json::from_value(choices).map_err(|error| unsupported(context, error))?;
        let mut to_rank = BTreeMap::new();
        let mut unset: Vec<NativePriority> = Vec::new();
        for choice in choices {
            if !choice.has_valid_id()
                || to_rank.contains_key(&choice.id)
                || unset.iter().any(|entry| entry.id == choice.id)
            {
                return Err(rank_error(
                    context,
                    "project returned an invalid or duplicate Priority ID",
                ));
            }
            if choice.is_unset() {
                unset.push(choice);
            } else {
                to_rank.insert(choice.id, choice.name);
            }
        }
        Ok(Choices { to_rank, unset })
    }

    fn read_rankable_choices(
        &self,
        context: &str,
        issue_id: &str,
    ) -> Result<RankableChoices, AdapterReadError> {
        self.read_choices(context, issue_id)?.into_rankable(context)
    }

    fn rank_choices(
        &self,
        context: &str,
        RankableChoices(choices): RankableChoices,
    ) -> Result<Priorities, AdapterReadError> {
        let Choices {
            to_rank: mut remaining,
            unset,
        } = choices;
        // Jira's order can change between searches. Rank all witnesses in one reply.
        let mut witnesses = BTreeMap::new();
        while !remaining.is_empty() {
            let ids = remaining
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            let jql = format!(
                r#"project = "{}" AND priority IN ({ids}) ORDER BY priority DESC"#,
                self.config.project()
            );
            let rows = self.query::<Witness>(context, &jql, 1, "priority")?;
            let [witness] = rows.as_slice() else {
                return Err(rank_error(
                    context,
                    &format!(
                        "Jira returned no rank witness for {}",
                        remaining.values().cloned().collect::<Vec<_>>().join(", ")
                    ),
                ));
            };
            let jira_priority = &witness.priority;
            if !witness.issue.in_project(self.config.project())
                || remaining.remove(&jira_priority.id).as_deref()
                    != Some(jira_priority.name.as_str())
                || witnesses
                    .insert(
                        witness.issue.id.clone(),
                        (jira_priority.id.clone(), jira_priority.name.clone()),
                    )
                    .is_some()
            {
                return Err(rank_error(
                    context,
                    "Jira returned an invalid or repeated Priority witness",
                ));
            }
        }

        let ids = witnesses
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let jql = format!(
            r#"project = "{}" AND id IN ({ids}) ORDER BY priority DESC"#,
            self.config.project()
        );
        let ordered = self.query::<Witness>(context, &jql, witnesses.len(), "priority")?;
        let mut ranked = Vec::with_capacity(ordered.len());
        for witness in ordered {
            let value = witness.priority;
            let expected = witnesses.remove(&witness.issue.id);
            if !witness.issue.in_project(self.config.project())
                || !expected.is_some_and(|(id, name)| id == value.id && name == value.name)
            {
                return Err(rank_error(
                    context,
                    "a Jira Priority witness changed while reading the project ranking",
                ));
            }
            ranked.push(value);
        }
        if !witnesses.is_empty() {
            return Err(rank_error(
                context,
                "Jira returned an incomplete Priority ranking",
            ));
        }
        Ok(Priorities { ranked, unset })
    }
}

struct Choices {
    to_rank: BTreeMap<String, String>,
    unset: Vec<NativePriority>,
}

impl Choices {
    fn into_rankable(self, context: &str) -> Result<RankableChoices, AdapterReadError> {
        if self.to_rank.len() < TK_PRIORITY_BY_RANK.len() {
            return Err(rank_error(
                context,
                "project needs at least four ranked Priority choices",
            ));
        }
        Ok(RankableChoices(self))
    }
}

struct RankableChoices(Choices);

pub(super) struct Priorities {
    ranked: Vec<NativePriority>,
    unset: Vec<NativePriority>,
}

impl Priorities {
    fn jira_id(&self, rank: Priority) -> &str {
        let index = TK_PRIORITY_BY_RANK
            .iter()
            .position(|&entry| entry == rank)
            .expect("all tk Priority ranks appear in the mapping");
        &self.ranked[index].id
    }

    pub(super) fn map(
        &self,
        context: &str,
        priority: &NativePriority,
    ) -> Result<Option<Priority>, AdapterReadError> {
        if self.unset.contains(priority) {
            return Ok(None);
        }
        let index = self
            .ranked
            .iter()
            .position(|choice| choice == priority)
            .ok_or_else(|| {
                rank_error(
                    context,
                    &format!("'{}' is outside the proven project choices", priority.name),
                )
            })?;
        Ok(Some(
            TK_PRIORITY_BY_RANK
                .get(index)
                .copied()
                .unwrap_or(Priority::P3),
        ))
    }
}

#[derive(Deserialize, PartialEq, Eq)]
pub(super) struct NativePriority {
    id: String,
    name: String,
}

impl NativePriority {
    pub(super) fn has_valid_id(&self) -> bool {
        is_positive_integer(&self.id)
    }

    pub(super) fn is_unset(&self) -> bool {
        self.name.eq_ignore_ascii_case("Not Set")
    }
}

#[derive(Deserialize)]
struct Witness {
    #[serde(flatten)]
    issue: IssueRef,
    priority: NativePriority,
}

#[derive(Deserialize)]
struct EditableFields {
    fields: Vec<EditableField>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditableField {
    key: String,
    allowed_values: Option<Value>,
}

fn rank_error(context: &str, detail: &str) -> AdapterReadError {
    AdapterReadError::Failed(format!(
        "{context}: cannot verify Jira project Priority ranking ({detail}). Check the project Priority scheme and Jira access, then retry"
    ))
}
