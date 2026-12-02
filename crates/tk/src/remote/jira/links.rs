use serde::Deserialize;

use super::{
    IssueRef, IssueRefMatch, JiraAdapter, Target, decode_native_reply, error_detail,
    is_positive_integer, moved, twg_failure, unsupported,
};
use crate::remote::adapter::AdapterReadError;

impl JiraAdapter<'_> {
    pub(super) fn resolve_blocks_type(&self) -> Result<BlocksType, AdapterReadError> {
        let project = self.config.project();
        let output = self.run_workitem(&["link-types", "query"])?;
        let reply = decode_native_reply::<Vec<LinkType>>(
            project,
            "jira.workitem.link-types.query",
            &output,
        );
        if !output.succeeded() {
            let detail = match reply.ok().and_then(|reply| reply.error) {
                Some(error) => error_detail(&error).into_owned(),
                None => twg_failure("Jira link types", &output).to_string(),
            };
            return Err(AdapterReadError::Failed(format!(
                "{project}: could not read Jira issue link types ({detail}). Check that issue linking is enabled and accessible, then retry"
            )));
        }
        let reply = reply?;
        // TWG can echo the resolved cloud ID in place of the site hostname.
        let site = reply.request["site"].as_str();
        if site != Some(self.config.site())
            && !site.is_some_and(|id| {
                !id.is_empty() && !id.contains('.') && reply.request["cloudId"] == id
            })
        {
            return Err(unsupported(
                project,
                "link-type reply omitted the Jira site or cloud ID",
            ));
        }
        let types = reply.into_data(project)?;
        let blocks: Vec<_> = types
            .iter()
            .filter(|kind| kind.is_blocks_candidate())
            .collect();
        let [kind] = blocks.as_slice() else {
            return Err(AdapterReadError::Failed(format!(
                "{project}: Jira needs exactly one Blocks link type, but reports {} candidates. Ask a Jira administrator to check issue linking, then retry",
                blocks.len()
            )));
        };
        if !kind.has_blocks_labels() {
            return Err(AdapterReadError::Failed(format!(
                "{project}: Jira's Blocks link type has unclear direction. Ask a Jira administrator to set outward 'blocks' and inward 'is blocked by' or 'blocked by', then retry"
            )));
        }
        if !is_positive_integer(&kind.id)
            || types.iter().filter(|other| other.id == kind.id).count() != 1
        {
            return Err(unsupported(
                project,
                "expected a unique numeric Blocks link type ID",
            ));
        }
        Ok(BlocksType(kind.id.clone()))
    }
}

pub(super) struct BlocksType(String);

impl BlocksType {
    pub(super) fn id(&self) -> &str {
        &self.0
    }

    pub(super) fn matches_link_type(
        &self,
        key: &str,
        link: &IssueLink,
    ) -> Result<bool, AdapterReadError> {
        if link.kind.id == self.id() {
            if link.kind.has_blocks_labels() {
                return Ok(true);
            }
            return Err(AdapterReadError::Failed(format!(
                "{key}: Jira returned unclear direction for the Blocks link type. Check issue linking in Jira, then retry"
            )));
        }
        if link.kind.is_blocks_candidate() {
            return Err(AdapterReadError::Failed(format!(
                "{key}: Jira link type {:?} disagrees with the Blocks catalog (expected {}). Check issue linking in Jira, then retry",
                link.kind.id,
                self.id()
            )));
        }
        Ok(false)
    }

    pub(super) fn find_blocking_link_id<'a>(
        &self,
        links: &'a [IssueLink],
        blocked: Target<'_>,
        blocking: Target<'_>,
        project: &str,
    ) -> Result<Option<&'a str>, AdapterReadError> {
        let key = blocked.issue_key();
        let mut found = None;
        for link in links {
            let is_blocks = self.matches_link_type(key, link)?;
            let relationship = if is_blocks {
                Some(link.relationship(key)?)
            } else {
                link.relationship.as_ref()
            };
            let Some(relationship) = relationship else {
                continue;
            };
            let other = relationship.peer();
            match other.match_target(blocking) {
                IssueRefMatch::Same => {}
                IssueRefMatch::Other => continue,
                IssueRefMatch::KeyChanged => {
                    return Err(moved(blocking.issue_key(), &other.key, project));
                }
                IssueRefMatch::IdChanged => {
                    return Err(unsupported(
                        key,
                        format!(
                            "link has a different numeric issue ID for {}",
                            blocking.issue_key()
                        ),
                    ));
                }
            }
            if !is_blocks || !matches!(relationship, LinkRelationship::BlockedBy(_)) {
                continue;
            }
            if found.replace(link.id.as_str()).is_some() {
                return Err(AdapterReadError::Failed(format!(
                    "{key}: multiple Jira links match the Dependency on {}. Leave one matching link in Jira, then retry 'tk sync'",
                    blocking.issue_key()
                )));
            }
        }
        if found.is_some_and(|id| {
            !is_positive_integer(id) || links.iter().filter(|link| link.id == id).count() != 1
        }) {
            return Err(unsupported(key, "expected a unique numeric Blocks link ID"));
        }
        Ok(found)
    }
}

#[derive(Deserialize)]
#[serde(from = "WireIssueLink")]
pub(super) struct IssueLink {
    id: String,
    kind: LinkType,
    // Pull needs every link's direction. Apply can ignore a missing direction
    // on a non-Blocks link.
    relationship: Option<LinkRelationship>,
}

impl IssueLink {
    pub(super) fn is_blocks_candidate_in(&self, project: &str) -> bool {
        self.kind.is_blocks_candidate()
            && self
                .relationship
                .as_ref()
                .is_some_and(|link| link.peer().in_project(project))
    }

    pub(super) fn relationship(&self, key: &str) -> Result<&LinkRelationship, AdapterReadError> {
        self.relationship
            .as_ref()
            .ok_or_else(|| unsupported(key, "issue link is missing its direction or endpoint"))
    }
}

pub(super) enum LinkRelationship {
    BlockedBy(IssueRef),
    Other(IssueRef),
}

impl LinkRelationship {
    pub(super) fn peer(&self) -> &IssueRef {
        match self {
            Self::BlockedBy(peer) | Self::Other(peer) => peer,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireIssueLink {
    id: String,
    #[serde(rename = "type")]
    kind: LinkType,
    inward_issue: Option<IssueRef>,
    outward_issue: Option<IssueRef>,
}

impl From<WireIssueLink> for IssueLink {
    fn from(link: WireIssueLink) -> Self {
        let relationship = match (link.inward_issue, link.outward_issue) {
            (Some(issue), None) if link.kind.has_blocks_labels() => {
                Some(LinkRelationship::BlockedBy(issue))
            }
            (Some(issue), None) | (None, Some(issue)) => Some(LinkRelationship::Other(issue)),
            _ => None,
        };
        Self {
            id: link.id,
            kind: link.kind,
            relationship,
        }
    }
}

#[derive(Deserialize)]
struct LinkType {
    id: String,
    name: String,
    inward: String,
    outward: String,
}

impl LinkType {
    fn is_blocks_candidate(&self) -> bool {
        self.name.eq_ignore_ascii_case("blocks") || self.has_blocks_labels()
    }

    fn has_blocks_labels(&self) -> bool {
        self.outward.eq_ignore_ascii_case("blocks")
            && (self.inward.eq_ignore_ascii_case("is blocked by")
                || self.inward.eq_ignore_ascii_case("blocked by"))
    }
}
