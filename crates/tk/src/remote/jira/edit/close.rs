use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::Value;

use super::super::{
    JiraAdapter, Target, decode_native_reply, error_detail, is_positive_integer, twg_failure,
    unsupported,
};
use super::EditError;
use crate::domain::backend_operation::BackendItemIdentity;
use crate::domain::backend_outcome::Failure;
use crate::domain::item_class::ItemClass;
use crate::domain::lifecycle::Lifecycle;
use crate::remote::adapter::AdapterReadError;

impl JiraAdapter<'_> {
    /// Leave an already-Done issue in its Jira status with its Resolution intact.
    pub(super) fn close_issue(
        &self,
        item: &BackendItemIdentity,
        class: ItemClass,
    ) -> Result<(), EditError> {
        let target = self.bound_target(item)?;
        let key = target.issue_key();
        self.check_edit_version()?;
        if self.check_close_target(target, class)? == Lifecycle::Done {
            return Ok(());
        }

        let transition_id = self.done_transition_id(target)?;
        // The issue can move or reach Done while TWG lists transitions.
        if self.check_close_target(target, class)? == Lifecycle::Done {
            return Ok(());
        }

        let output = self.run_workitem(&[
            "transition",
            "--id",
            target.issue_id,
            "--transition-id",
            &transition_id,
        ])?;
        let failure = if output.succeeded() {
            if self.read_edit_issue(target, class)?.lifecycle()? == Lifecycle::Done {
                return Ok(());
            }
            "Jira still reports an open issue after the transition".to_owned()
        } else {
            let reply = decode_native_reply::<Value>(key, "jira.workitem.transition", &output);
            let error = reply
                .ok()
                .filter(|reply| self.matches_transition_target(target, &reply.request))
                .and_then(|reply| reply.error);
            let detail = error.as_ref().map_or_else(
                || twg_failure("Jira transition", &output).to_string(),
                |error| error_detail(error).into_owned(),
            );
            format!("Jira did not confirm the close ({detail})")
        };
        Err(EditError::Failed(Failure::unknown(format!(
            "{key}: {failure}. Check or close the issue in Jira and retry 'tk sync'"
        ))))
    }

    fn check_close_target(
        &self,
        target: Target<'_>,
        class: ItemClass,
    ) -> Result<Lifecycle, AdapterReadError> {
        let issue = self.read_edit_issue(target, class)?;
        let lifecycle = issue.lifecycle()?;
        if lifecycle == Lifecycle::Open {
            issue.check_edit_body()?;
        }
        Ok(lifecycle)
    }

    fn done_transition_id(&self, target: Target<'_>) -> Result<String, EditError> {
        let key = target.issue_key();
        let output = self.run_workitem(&["transition", "--id", target.issue_id])?;
        if !output.succeeded() {
            return Err(twg_failure(key, &output).into());
        }
        let reply =
            decode_native_reply::<AvailableTransitions>(key, "jira.workitem.transition", &output)?;
        if !self.matches_transition_target(target, &reply.request) {
            return Err(unsupported(
                key,
                "transition discovery reply describes a different request",
            )
            .into());
        }
        let available = reply.into_data(key)?.transitions;
        let done_status = self.config.done_status();
        let matches: Vec<_> = available
            .iter()
            .filter(|route| {
                route.destination_name == done_status && route.destination_category_name == "Done"
            })
            .collect();
        let route = match matches.as_slice() {
            [route] => *route,
            routes => {
                let count = routes.len();
                return Err(EditError::validation(format!(
                    "{key}: {count} available Jira transitions lead to the configured Done status {done_status:?}. Set a reachable, unambiguous --done-status with 'tk remote set jira' for this site and project, or close the issue in Jira, then retry 'tk sync'"
                )));
            }
        };
        // TWG also accepts status names in --transition-id.
        if !is_positive_integer(&route.id)
            || available
                .iter()
                .filter(|other| other.id == route.id)
                .count()
                != 1
        {
            return Err(unsupported(key, "expected a unique numeric Jira transition ID").into());
        }
        let required_names: BTreeSet<_> = route
            .requirements
            .iter()
            .chain(route.fields.iter().filter(|field| field.required))
            .map(|field| format!("{:?}", field.field_name))
            .collect();
        if !required_names.is_empty() {
            let fields = required_names.into_iter().collect::<Vec<_>>().join(", ");
            return Err(EditError::validation(format!(
                "{key}: Jira requires {fields} to transition to {done_status:?}. Close the issue in Jira with the required values, then retry 'tk sync'"
            )));
        }
        Ok(route.id.clone())
    }

    fn matches_transition_target(&self, target: Target<'_>, request: &Value) -> bool {
        request["idOrKey"] == target.issue_id && self.edit_reply_matches_site(request)
    }
}

#[derive(Deserialize)]
struct AvailableTransitions {
    transitions: Vec<Transition>,
}

#[derive(Deserialize)]
struct Transition {
    id: String,
    #[serde(rename = "toName")]
    destination_name: String,
    #[serde(rename = "category")]
    destination_category_name: String,
    #[serde(default)]
    fields: Vec<TransitionField>,
    #[serde(default)]
    requirements: Vec<TransitionField>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TransitionField {
    field_name: String,
    required: bool,
}
