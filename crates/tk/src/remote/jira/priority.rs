use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use super::{IssueRef, JiraAdapter, is_positive_integer, unsupported};
use crate::domain::priority::Priority;
use crate::remote::adapter::AdapterReadError;

const TK_PRIORITY_BY_RANK: [Priority; 4] = [Priority::P0, Priority::P1, Priority::P2, Priority::P3];

impl JiraAdapter<'_> {
    pub(super) fn read_priorities(
        &self,
        candidates: &[(&str, &str)],
    ) -> Result<Option<Priorities>, AdapterReadError> {
        let Some(&(context, _)) = candidates.first() else {
            return Ok(None);
        };
        let mut first_failure = None;
        for &(key, issue_id) in candidates {
            match self.read_choices(key, issue_id) {
                Ok(choices) => return self.rank_choices(key, choices).map(Some),
                Err(error @ AdapterReadError::Env(_)) => return Err(error),
                Err(error) => {
                    first_failure.get_or_insert(error);
                }
            }
        }

        // Edit screens and workflow state can hide Priority on a tracked issue.
        let ids = candidates
            .iter()
            .map(|(_, id)| *id)
            .collect::<Vec<_>>()
            .join(", ");
        let jql = format!(
            r#"project = "{}" AND id NOT IN ({ids}) AND statusCategory != Done ORDER BY updated DESC"#,
            self.config.project()
        );
        let sources = self.query::<IssueRef>(context, &jql, 1, "key")?;
        if let [source] = sources.as_slice() {
            if !source.in_project(self.config.project())
                || candidates.iter().any(|(_, id)| *id == source.id)
            {
                return Err(unsupported(
                    context,
                    "Jira returned an invalid Priority metadata source",
                ));
            }
            let choices = self.read_choices(&source.key, &source.id)?;
            return self.rank_choices(&source.key, choices).map(Some);
        }
        Err(first_failure.expect("at least one tracked source was tried"))
    }

    fn read_choices(&self, context: &str, issue_id: &str) -> Result<Choices, AdapterReadError> {
        let output = self.run_read(&[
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
        let mut priority = fields.into_iter().filter(|field| field.key == "priority");
        let choices = priority
            .next()
            .and_then(|field| field.allowed_values)
            .filter(|_| priority.next().is_none())
            .ok_or_else(|| {
                rank_error(
                    context,
                    "issue edit metadata lacks effective Priority choices",
                )
            })?;

        let choices: Vec<NativePriority> =
            serde_json::from_value(choices).map_err(|error| unsupported(context, error))?;
        let mut to_rank = BTreeMap::new();
        let mut unset = BTreeMap::new();
        for choice in choices {
            if !is_positive_integer(&choice.id)
                || to_rank.contains_key(&choice.id)
                || unset.contains_key(&choice.id)
            {
                return Err(rank_error(
                    context,
                    "project returned an invalid or duplicate Priority ID",
                ));
            }
            if choice.name.eq_ignore_ascii_case("Not Set") {
                unset.insert(choice.id, (choice.name, None));
            } else {
                to_rank.insert(choice.id, choice.name);
            }
        }
        if to_rank.len() < TK_PRIORITY_BY_RANK.len() {
            return Err(rank_error(
                context,
                "project needs at least four ranked Priority choices",
            ));
        }

        Ok(Choices { to_rank, unset })
    }

    fn rank_choices(
        &self,
        context: &str,
        choices: Choices,
    ) -> Result<Priorities, AdapterReadError> {
        let Choices {
            to_rank: mut remaining,
            unset: mut ranks,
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
        for (index, witness) in ordered.into_iter().enumerate() {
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
            let priority = TK_PRIORITY_BY_RANK
                .get(index)
                .copied()
                .unwrap_or(Priority::P3);
            ranks.insert(value.id, (value.name, Some(priority)));
        }
        if !witnesses.is_empty() {
            return Err(rank_error(
                context,
                "Jira returned an incomplete Priority ranking",
            ));
        }
        Ok(Priorities(ranks))
    }
}

struct Choices {
    to_rank: BTreeMap<String, String>,
    unset: BTreeMap<String, (String, Option<Priority>)>,
}

pub(super) struct Priorities(BTreeMap<String, (String, Option<Priority>)>);

impl Priorities {
    pub(super) fn map(
        &self,
        context: &str,
        priority: Option<&NativePriority>,
    ) -> Result<Option<Priority>, AdapterReadError> {
        let Some(priority) = priority else {
            return Ok(None);
        };
        match self.0.get(&priority.id) {
            Some((name, rank)) if name == &priority.name => Ok(*rank),
            _ => Err(rank_error(
                context,
                &format!("'{}' is outside the proven project choices", priority.name),
            )),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct NativePriority {
    id: String,
    name: String,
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
