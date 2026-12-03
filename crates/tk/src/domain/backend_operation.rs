//! Data exchanged with a Backend Adapter.
//!
//! [`AdoptedItem`] carries the identity and fields for binding an Item.
//! [`BackendItemRefresh`] carries fields for an existing Item. The Store
//! preserves the Item's identity and Item Class on Pull (ADR-0034).

use super::effort::BackendEffort;
use super::item_class::ItemClass;
use super::lifecycle::Lifecycle;
use super::mutation_payload::{
    ContentEdit, EffortChange, LifecycleChange, PriorityChange, TitleBody,
};
use super::priority::Priority;
use super::ticket_kind::TicketKind;
use thiserror::Error;

/// Backend-owned identity assigned to one Backend Item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendItemIdentity {
    /// Canonical Backend key the Adapter uses to address the object.
    pub backend_key: String,
    /// Adapter-owned Display ID used after Adopt or Promotion.
    pub display_id: String,
}

impl std::fmt::Display for BackendItemIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.display_id, self.backend_key)
    }
}

/// The Backend snapshot that Promotion Reconciliation compares with the
/// retained Promotion snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendItemInspection {
    /// Canonical identity assigned by the Backend Adapter.
    pub identity: BackendItemIdentity,
    pub title: String,
    pub body: String,
    pub classification: BackendItemClassification,
}

/// Content from a checked Binding. The Store checks Item Class when the
/// Adapter can supply it.
pub struct BoundItemContent {
    pub title: String,
    pub body: String,
    pub item_class: Option<ItemClass>,
}

/// An ordinary Mutation applied to objects that already exist remotely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEdit {
    UpdateTicket {
        ticket: BackendItemIdentity,
        content: ContentEdit,
    },
    UpdateEpic {
        epic: BackendItemIdentity,
        content: ContentEdit,
    },
    SetItemStatus {
        item: BackendItemIdentity,
        class: ItemClass,
        change: LifecycleChange,
    },
    SetTicketPriority {
        ticket: BackendItemIdentity,
        change: PriorityChange,
    },
    SetTicketEffort {
        ticket: BackendItemIdentity,
        change: EffortChange,
    },
    AddDependency {
        blocked: BackendItemIdentity,
        blocking: BackendItemIdentity,
    },
    RemoveDependency {
        blocked: BackendItemIdentity,
        blocking: BackendItemIdentity,
    },
    /// Holds the Ticket in a Container, an Epic or a Ticket. The Backend
    /// replaces any parent the Ticket already has, so a move is this one edit.
    SetTicketContainer {
        ticket: BackendItemIdentity,
        container: BackendItemIdentity,
        container_class: ItemClass,
    },
    /// Clearing a Ticket's Container names only the Ticket: Containment is
    /// 0..1, so the Repository Store's cleared `container_id` is the whole
    /// intent and no counterpart identity has to be addressable for the clear
    /// to be delivered.
    ClearTicketContainer { ticket: BackendItemIdentity },
}

/// A Promotion Mutation that creates a new Backend object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendCreate {
    Ticket {
        snapshot: TitleBody,
        /// Current Ticket Kind from the Repository Store. This is transient
        /// delivery data, not persisted Promotion intent.
        ticket_kind: TicketKind,
        /// Current Priority and supported Effort from the Repository Store.
        /// Read at delivery time, not frozen in the Promotion payload.
        fields: BackendTicketFields,
    },
    Epic {
        snapshot: TitleBody,
    },
}

/// Typed delivery operation resolved immediately before an Adapter call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendOperation {
    Edit(BackendEdit),
    Create(BackendCreate),
}

/// Backend snapshot for Adopt. A classified Epic can only restore an Item
/// with its exact Former Backend Identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptedItem {
    pub identity: BackendItemIdentity,
    pub classification: BackendItemClassification,
    pub title: String,
    pub body: String,
    /// Backend Lifecycle: the only Item Status axis an Adapter observes
    /// (ADR-0043).
    pub status: Lifecycle,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendItemClassification {
    /// The Adapter supplies a Ticket Kind. The Store keeps the existing Item Class.
    TicketKindOnly(TicketKind),
    Ticket(TicketKind),
    Epic,
}

impl BackendItemClassification {
    /// A compatible Epic yields `Ok(None)`. A conflict returns the observed
    /// Item Class in `Err`.
    pub fn ticket_kind_for(self, existing: ItemClass) -> Result<Option<TicketKind>, ItemClass> {
        match (existing, self) {
            (ItemClass::Ticket, Self::Ticket(kind) | Self::TicketKindOnly(kind)) => Ok(Some(kind)),
            (ItemClass::Epic, Self::Epic | Self::TicketKindOnly(_)) => Ok(None),
            (ItemClass::Ticket, Self::Epic) => Err(ItemClass::Epic),
            (ItemClass::Epic, Self::Ticket(_)) => Err(ItemClass::Ticket),
        }
    }
}

/// Backend-owned fields returned by one Backend Pull refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendItemRefresh {
    /// Observed Item Class and linked issue identities to check against Bindings.
    pub binding: Option<PullBindingObservation>,
    pub title: String,
    pub body: String,
    /// Backend Lifecycle: the only Item Status axis an Adapter observes
    /// (ADR-0043). Work State is local and is not part of what Pull reads.
    pub status: Lifecycle,
    /// Ticket Kind when the Backend can refresh it; `None` preserves it.
    pub ticket_kind: Option<TicketKind>,
    /// The Ticket fields the Backend holds; `None` on an Epic issue
    /// preserves the stored values (ADR-0054).
    pub ticket_fields: Option<BackendTicketFields>,
    /// Backend keys of every Blocking Item the Backend lists for this Item,
    /// complete or the Pull fails (ADR-0056). Keys tk has no Item for are the
    /// Repository Store's to ignore.
    pub blocked_by: Vec<String>,
    /// Backend key of the Container the Backend lists for this Item, or
    /// `None` when it lists none (ADR-0056). A key tk has no Item for is the
    /// Repository Store's to ignore.
    pub container: Option<String>,
}

#[cfg(test)]
impl BackendItemRefresh {
    /// An open Task with no fields or blockers. Tests vary it with
    /// struct-update syntax, so a new field touches only this constructor.
    pub(crate) fn for_test() -> Self {
        Self {
            binding: None,
            title: "Title".into(),
            body: "Body".into(),
            status: Lifecycle::Open,
            ticket_kind: Some(TicketKind::Task),
            ticket_fields: None,
            blocked_by: Vec::new(),
            container: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullBindingObservation {
    pub item_class: ItemClass,
    pub linked_items: Vec<BackendItemIdentity>,
}

/// Ticket fields at the Adapter boundary. Pull clears supported unset values;
/// unsupported Effort stays local and carries no value to Backend creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendTicketFields {
    pub priority: Option<Priority>,
    pub effort: BackendEffort,
}

/// One keyed refresh returned as part of a Backend Pull.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendPullItem {
    /// The exact requested Backend key this refresh answers.
    pub backend_key: String,
    pub refresh: BackendItemRefresh,
}

/// A validated, all-or-nothing refresh of an exact Backend working set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendPull {
    items: Vec<BackendPullItem>,
}

impl BackendPull {
    /// Validate exact count, order, and byte-for-byte Backend keys.
    pub fn new(
        requested: &[BackendItemIdentity],
        items: Vec<BackendPullItem>,
    ) -> Result<Self, BackendPullError> {
        if requested.len() != items.len() {
            return Err(BackendPullError::Count {
                requested: requested.len(),
                returned: items.len(),
            });
        }
        for (index, (expected, item)) in requested.iter().zip(&items).enumerate() {
            if item.backend_key != expected.backend_key {
                return Err(BackendPullError::Key {
                    index,
                    requested: expected.backend_key.clone(),
                    returned: item.backend_key.clone(),
                });
            }
        }
        Ok(Self { items })
    }

    /// Consume the validated Pull in Repository Store merge shape.
    #[must_use]
    pub fn into_refreshes(self) -> Vec<(String, BackendItemRefresh)> {
        self.items
            .into_iter()
            .map(|item| (item.backend_key, item.refresh))
            .collect()
    }
}

/// A Backend Adapter returned a Pull that did not match its request.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum BackendPullError {
    #[error("Backend Pull returned {returned} items for {requested} requested keys")]
    Count { requested: usize, returned: usize },
    #[error(
        "Backend Pull item at index {index} returned key '{returned}' for requested key '{requested}'"
    )]
    Key {
        index: usize,
        requested: String,
        returned: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(key: &str) -> BackendItemIdentity {
        BackendItemIdentity {
            backend_key: key.into(),
            display_id: key.into(),
        }
    }

    fn item(key: &str) -> BackendPullItem {
        BackendPullItem {
            backend_key: key.into(),
            refresh: BackendItemRefresh {
                title: key.into(),
                body: String::new(),
                ticket_fields: Some(BackendTicketFields {
                    priority: Some(Priority::P2),
                    effort: BackendEffort::Supported(None),
                }),
                ..BackendItemRefresh::for_test()
            },
        }
    }

    #[test]
    fn backend_pull_requires_exact_count_order_and_keys() {
        let requested = [address("a"), address("b")];

        assert!(matches!(
            BackendPull::new(&requested, vec![item("a")]),
            Err(BackendPullError::Count {
                requested: 2,
                returned: 1
            })
        ));
        assert!(matches!(
            BackendPull::new(&requested, vec![item("b"), item("a")]),
            Err(BackendPullError::Key {
                index: 0,
                requested,
                returned
            }) if requested == "a" && returned == "b"
        ));

        let pull = BackendPull::new(&requested, vec![item("a"), item("b")]).unwrap();
        assert_eq!(
            pull.into_refreshes()
                .into_iter()
                .map(|(key, _)| key)
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
    }
}
