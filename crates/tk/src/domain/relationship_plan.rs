//! Pure planning for relationship intent created by Promotion or Re-Adopt
//! (ADR-0035, ADR-0047).

use std::collections::{HashMap, HashSet};

use super::backend_binding::BackendBinding;
use super::backend_kind::BackendKind;
use super::backend_operation::BackendItemIdentity;
use super::containment_rule::{self, Classification as ContainmentClassification};
use super::dependency_rule::{self, DependencyClassification, DependencyRejection};
use super::item_class::ItemClass;
use super::mutation_payload::{ContainerRef, DependencyRef, MutationPayload};
use super::mutation_type::MutationType;
use super::promotion_capability::{
    ContainmentCheck, ContainmentEndpoint, PromotionCapabilities, PromotionRequirements,
};
use super::promotion_graph::{GraphDependency, GraphItem};
use super::promotion_plan::MutationDraft;

/// One Item named by a relationship finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationshipItem {
    /// Stable internal Item ID.
    pub id: String,
    /// Display ID shown to the user.
    pub display_id: String,
    /// Item Class used when the remedy must name the Item kind.
    pub item_class: ItemClass,
}

impl RelationshipItem {
    fn of(item: &GraphItem) -> Self {
        Self {
            id: item.id.clone(),
            display_id: item.display_id.clone(),
            item_class: item.item_class,
        }
    }
}

/// One relationship problem that stops a Binding change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelationshipFinding {
    /// A Dependency the resulting graph cannot hold.
    DependencyRejected {
        /// Blocked endpoint.
        blocked: RelationshipItem,
        /// Blocking endpoint.
        blocking: RelationshipItem,
        /// Resulting-graph rule that rejects the edge.
        reason: DependencyRejection,
    },
    /// A Dependency the Backend cannot represent.
    DependencyNotRepresentable {
        /// Blocked endpoint.
        blocked: RelationshipItem,
        /// Blocking endpoint.
        blocking: RelationshipItem,
    },
    /// Containment the Backend cannot represent.
    ContainmentNotRepresentable {
        /// Held Ticket.
        ticket: RelationshipItem,
        /// Containing Epic or Ticket.
        container: RelationshipItem,
        /// Backend capability the relationship needs.
        reason: ContainmentRejection,
    },
}

/// Why a Backend cannot represent Containment under a Binding change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainmentRejection {
    /// The Backend lacks Containment support or preflight did not check this pair.
    Unsupported,
    /// The Backend cannot promote a new Ticket under another Backend Ticket.
    NestedTicketCreation,
}

#[derive(Clone, Copy)]
pub(crate) enum BindingChange<'a> {
    Promote(&'a HashSet<&'a str>),
    Readopt(&'a str, &'a BackendItemIdentity),
}

impl BindingChange<'_> {
    fn binds(self, id: &str) -> bool {
        match self {
            Self::Promote(ids) => ids.contains(id),
            Self::Readopt(readopted, _) => readopted == id,
        }
    }

    fn promotes(self, id: &str) -> bool {
        matches!(self, Self::Promote(ids) if ids.contains(id))
    }

    fn endpoint(self, item: &GraphItem) -> ContainmentEndpoint {
        let (display_id, backend_key) = match self {
            Self::Readopt(id, identity) if id == item.id => (
                identity.display_id.clone(),
                Some(identity.backend_key.clone()),
            ),
            _ => (item.display_id.clone(), item.backend_key.clone()),
        };
        ContainmentEndpoint {
            class: item.item_class,
            display_id,
            backend_key,
        }
    }
}

/// Derive the relationship facets needed for the Items an operation binds.
///
/// Keeping this pass draft-free lets callers resolve Backend capabilities
/// before the transactional planner builds payloads.
#[must_use]
pub(crate) fn requirements(
    items: &[GraphItem],
    dependencies: &[GraphDependency],
    change: BindingChange<'_>,
    backend: BackendKind,
) -> PromotionRequirements {
    let by_id: HashMap<&str, &GraphItem> =
        items.iter().map(|item| (item.id.as_str(), item)).collect();
    let mut requirements = PromotionRequirements::none();
    if classify_dependencies(dependencies, &by_id, change, backend)
        .iter()
        .any(|edge| matches!(edge.verdict, EdgeVerdict::BecomesBackendIntent))
    {
        requirements = requirements.with_dependencies();
    }
    let containments = bound_containments(items, &by_id, change, backend);
    if !containments.is_empty() {
        requirements.containment =
            Some(containments.iter().map(|edge| edge.check(change)).collect());
    }
    requirements
}

/// Plan the relationship Mutations created when an operation binds Items.
///
/// Findings and Mutations follow endpoint creation order (ADR-0035).
///
/// # Errors
///
/// Returns every ordered relationship finding when the resulting graph is
/// invalid or the Backend lacks a required capability.
pub(crate) fn plan(
    items: &[GraphItem],
    dependencies: &[GraphDependency],
    change: BindingChange<'_>,
    capabilities: &PromotionCapabilities,
    backend: BackendKind,
) -> Result<Vec<MutationDraft>, Vec<RelationshipFinding>> {
    let by_id: HashMap<&str, &GraphItem> =
        items.iter().map(|item| (item.id.as_str(), item)).collect();
    let mut findings: Vec<(EndpointOrder, RelationshipFinding)> = Vec::new();
    let mut mutations: Vec<(EndpointOrder, MutationDraft)> = Vec::new();

    for edge in classify_dependencies(dependencies, &by_id, change, backend) {
        match edge.verdict {
            EdgeVerdict::Rejected(reason) => findings.push((
                edge.order,
                RelationshipFinding::DependencyRejected {
                    blocked: RelationshipItem::of(edge.blocked),
                    blocking: RelationshipItem::of(edge.blocking),
                    reason,
                },
            )),
            EdgeVerdict::BecomesBackendIntent => {
                if capabilities.can_represent_dependencies() {
                    mutations.push((edge.order, dependency_draft(edge.blocked, edge.blocking)));
                } else {
                    findings.push((
                        edge.order,
                        RelationshipFinding::DependencyNotRepresentable {
                            blocked: RelationshipItem::of(edge.blocked),
                            blocking: RelationshipItem::of(edge.blocking),
                        },
                    ));
                }
            }
            EdgeVerdict::Untouched => {}
        }
    }

    for containment in bound_containments(items, &by_id, change, backend) {
        let check = containment.check(change);
        let reason = if !capabilities.can_represent_containment() {
            ContainmentRejection::Unsupported
        } else if check.promotes_under_ticket() && !capabilities.can_promote_under_ticket() {
            ContainmentRejection::NestedTicketCreation
        } else if !capabilities.accepts_containment(&check) {
            ContainmentRejection::Unsupported
        } else {
            mutations.push((
                containment.order,
                containment_draft(containment.ticket, containment.container),
            ));
            continue;
        };
        findings.push((
            containment.order,
            RelationshipFinding::ContainmentNotRepresentable {
                ticket: RelationshipItem::of(containment.ticket),
                container: RelationshipItem::of(containment.container),
                reason,
            },
        ));
    }

    findings.sort_by_key(|(order, _)| *order);
    if !findings.is_empty() {
        return Err(findings.into_iter().map(|(_, finding)| finding).collect());
    }
    mutations.sort_by_key(|(order, _)| *order);
    Ok(mutations
        .into_iter()
        .map(|(_, mutation)| mutation)
        .collect())
}

/// Dependencies order by (Blocked, Blocking); Containment orders by (Ticket,
/// Container). This keeps findings and Mutations deterministic across both
/// kinds.
type EndpointOrder = (i64, i64);

/// Both endpoints of every Dependency must occur in `items`.
const GRAPH_IS_CLOSED: &str = "relationship graph carries both endpoints of every edge it names";

/// The Backend Binding an Item has after the operation lands. Relationship
/// rules treat Pending Promotion and Backend as the same Backend kind.
fn binding_after(
    item: &GraphItem,
    change: BindingChange<'_>,
    backend: BackendKind,
) -> BackendBinding {
    if change.binds(&item.id) {
        BackendBinding::PendingPromotion {
            backend_kind: backend.text().to_owned(),
        }
    } else {
        item.backend_binding.clone()
    }
}

/// What one Dependency means in the graph the operation will leave.
enum EdgeVerdict {
    /// The resulting graph cannot hold this edge.
    Rejected(DependencyRejection),
    /// The operation creates Backend intent for this edge.
    BecomesBackendIntent,
    /// The operation neither creates nor invalidates this edge.
    Untouched,
}

struct JudgedEdge<'a> {
    order: EndpointOrder,
    blocked: &'a GraphItem,
    blocking: &'a GraphItem,
    verdict: EdgeVerdict,
}

struct BoundContainment<'a> {
    order: EndpointOrder,
    ticket: &'a GraphItem,
    container: &'a GraphItem,
}

impl BoundContainment<'_> {
    fn check(&self, change: BindingChange<'_>) -> ContainmentCheck {
        ContainmentCheck {
            ticket: change.endpoint(self.ticket),
            container: change.endpoint(self.container),
            promotes_ticket: change.promotes(&self.ticket.id),
        }
    }
}

fn classify_dependencies<'a>(
    dependencies: &'a [GraphDependency],
    by_id: &HashMap<&'a str, &'a GraphItem>,
    change: BindingChange<'_>,
    backend: BackendKind,
) -> Vec<JudgedEdge<'a>> {
    dependencies
        .iter()
        .map(|edge| {
            let blocked = *by_id.get(edge.blocked_id.as_str()).expect(GRAPH_IS_CLOSED);
            let blocking = *by_id.get(edge.blocking_id.as_str()).expect(GRAPH_IS_CLOSED);
            let verdict = match dependency_rule::classify(
                &binding_after(blocked, change, backend),
                &binding_after(blocking, change, backend),
            ) {
                DependencyClassification::Rejected(reason) => EdgeVerdict::Rejected(reason),
                // An edge already backed before the operation is existing
                // Backend intent. Only an edge touching a newly bound Item
                // creates a fresh Mutation.
                DependencyClassification::BecomesBackendIntent
                    if change.binds(&blocked.id) || change.binds(&blocking.id) =>
                {
                    EdgeVerdict::BecomesBackendIntent
                }
                DependencyClassification::BecomesBackendIntent
                | DependencyClassification::StaysLocal => EdgeVerdict::Untouched,
            };
            JudgedEdge {
                order: (blocked.created_seq, blocking.created_seq),
                blocked,
                blocking,
                verdict,
            }
        })
        .collect()
}

fn bound_containments<'a>(
    items: &'a [GraphItem],
    by_id: &HashMap<&'a str, &'a GraphItem>,
    change: BindingChange<'_>,
    backend: BackendKind,
) -> Vec<BoundContainment<'a>> {
    let mut bound = Vec::new();
    for ticket in items {
        let Some(container_id) = ticket.container_id.as_deref() else {
            continue;
        };
        if !change.binds(&ticket.id) && !change.binds(container_id) {
            continue;
        }
        // `read_graph` gathers Items before it re-reads containment. A
        // concurrent parent update may therefore name a Container absent from
        // the snapshot; skip the torn pair instead of guessing at its Binding.
        let Some(container) = by_id.get(container_id).copied() else {
            continue;
        };
        if containment_rule::classify(
            &binding_after(ticket, change, backend),
            &binding_after(container, change, backend),
        ) == ContainmentClassification::StaysLocal
        {
            continue;
        }
        bound.push(BoundContainment {
            order: (ticket.created_seq, container.created_seq),
            ticket,
            container,
        });
    }
    bound
}

fn dependency_draft(blocked: &GraphItem, blocking: &GraphItem) -> MutationDraft {
    MutationDraft {
        mutation_type: MutationType::AddDependency,
        item_id: blocked.id.clone(),
        item_class: blocked.item_class,
        payload: MutationPayload::DependencyRef(DependencyRef {
            blocking_id: blocking.id.clone(),
        }),
    }
}

fn containment_draft(ticket: &GraphItem, container: &GraphItem) -> MutationDraft {
    MutationDraft {
        mutation_type: MutationType::SetTicketContainer,
        item_id: ticket.id.clone(),
        item_class: ticket.item_class,
        payload: MutationPayload::ContainerRef(ContainerRef {
            container_id: container.id.clone(),
        }),
    }
}
