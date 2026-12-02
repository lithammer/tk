//! Typed data describing what a Backend Adapter can represent under Promotion
//! (ADR-0036).
//!
//! Pure domain data: no SQLite, subprocess, or rendering. Pure graph analysis
//! produces [`PromotionRequirements`]; an Adapter resolves those requirements
//! into [`PromotionCapabilities`] before the planner commits Promotion intent.

use super::item_class::ItemClass;
use super::ticket_kind::TicketKind;

/// Which Item Classes a Backend Adapter can create under Promotion — one field
/// per [`ItemClass`] variant, selected by matching on the value, so a new
/// variant is a compile error in both the field list and every `match` here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ItemClasses {
    ticket: bool,
    epic: bool,
}

impl ItemClasses {
    const NONE: Self = Self {
        ticket: false,
        epic: false,
    };
    const ALL: Self = Self {
        ticket: true,
        epic: true,
    };

    fn allows(self, class: ItemClass) -> bool {
        match class {
            ItemClass::Ticket => self.ticket,
            ItemClass::Epic => self.epic,
        }
    }

    fn allow(&mut self, class: ItemClass) {
        match class {
            ItemClass::Ticket => self.ticket = true,
            ItemClass::Epic => self.epic = true,
        }
    }
}

/// Which Ticket Kinds a Backend Adapter can create under Promotion. Shaped
/// like [`ItemClasses`], for the same reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TicketKinds {
    task: bool,
    bug: bool,
}

impl TicketKinds {
    const NONE: Self = Self {
        task: false,
        bug: false,
    };
    const ALL: Self = Self {
        task: true,
        bug: true,
    };

    fn allows(self, kind: TicketKind) -> bool {
        match kind {
            TicketKind::Task => self.task,
            TicketKind::Bug => self.bug,
        }
    }

    fn allow(&mut self, kind: TicketKind) {
        match kind {
            TicketKind::Task => self.task = true,
            TicketKind::Bug => self.bug = true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PromotionFacets {
    item_classes: ItemClasses,
    ticket_kinds: TicketKinds,
    dependencies: bool,
}

impl PromotionFacets {
    const NONE: Self = Self {
        item_classes: ItemClasses::NONE,
        ticket_kinds: TicketKinds::NONE,
        dependencies: false,
    };
    const ALL: Self = Self {
        item_classes: ItemClasses::ALL,
        ticket_kinds: TicketKinds::ALL,
        dependencies: true,
    };

    fn with_item_class(mut self, class: ItemClass) -> Self {
        self.item_classes.allow(class);
        self
    }

    fn with_ticket_kind(mut self, kind: TicketKind) -> Self {
        self.ticket_kinds.allow(kind);
        self
    }

    fn with_dependencies(mut self) -> Self {
        self.dependencies = true;
        self
    }
}

/// The Backend capability facets one Promotion graph requires.
///
/// Pure graph analysis derives this value without contacting the Backend. The
/// Adapter resolves it before the Promotion planner runs; only
/// repository-specific facets need a Backend read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionRequirements {
    facets: PromotionFacets,
    pub(crate) containment: Option<Vec<ContainmentCheck>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContainmentCheck {
    pub ticket: ContainmentEndpoint,
    pub container: ContainmentEndpoint,
    pub promotes_ticket: bool,
}

impl ContainmentCheck {
    pub(crate) fn promotes_under_ticket(&self) -> bool {
        self.promotes_ticket && self.container.class == ItemClass::Ticket
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContainmentEndpoint {
    pub class: ItemClass,
    pub display_id: String,
    pub backend_key: Option<String>,
}

impl PromotionRequirements {
    /// Start with no capability requirements.
    #[must_use]
    pub fn none() -> Self {
        Self {
            facets: PromotionFacets::NONE,
            containment: None,
        }
    }

    /// Add a required Item Class facet.
    #[must_use]
    pub fn with_item_class(mut self, class: ItemClass) -> Self {
        self.facets = self.facets.with_item_class(class);
        self
    }

    /// Add a required Ticket Kind facet.
    #[must_use]
    pub fn with_ticket_kind(mut self, kind: TicketKind) -> Self {
        self.facets = self.facets.with_ticket_kind(kind);
        self
    }

    /// Add the Dependency facet.
    #[must_use]
    pub fn with_dependencies(mut self) -> Self {
        self.facets = self.facets.with_dependencies();
        self
    }

    /// Require Containment support without naming a pair to check.
    #[must_use]
    pub fn with_containment(mut self) -> Self {
        self.containment.get_or_insert_with(Vec::new);
        self
    }

    /// Whether the Promotion requires the given Item Class facet.
    #[must_use]
    pub fn requires_item_class(&self, class: ItemClass) -> bool {
        self.facets.item_classes.allows(class)
    }

    /// Whether the Promotion requires the given Ticket Kind facet.
    #[must_use]
    pub fn requires_ticket_kind(&self, kind: TicketKind) -> bool {
        self.facets.ticket_kinds.allows(kind)
    }

    /// Whether the Promotion requires the Dependency facet.
    #[must_use]
    pub fn requires_dependencies(&self) -> bool {
        self.facets.dependencies
    }

    /// Whether the Promotion requires the Containment facet.
    #[must_use]
    pub fn requires_containment(&self) -> bool {
        self.containment.is_some()
    }
}

/// What the Backend can create and which relationships it can write.
/// A Backend can limit Containment to the pairs it checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionCapabilities {
    facets: PromotionFacets,
    containment: ContainmentSupport,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ContainmentSupport {
    None,
    Attach(Option<Vec<ContainmentCheck>>),
    PromoteUnderTicket,
}

impl PromotionCapabilities {
    /// No resolved Promotion capability facets.
    #[must_use]
    pub fn none() -> Self {
        Self {
            facets: PromotionFacets::NONE,
            containment: ContainmentSupport::None,
        }
    }

    /// Every Promotion capability facet.
    ///
    /// Built from the fields rather than by chaining `with_*`, so a facet added
    /// later is a compile error here instead of leaving "everything" quietly
    /// meaning less than it says.
    #[must_use]
    pub fn all() -> Self {
        Self {
            facets: PromotionFacets::ALL,
            containment: ContainmentSupport::PromoteUnderTicket,
        }
    }

    /// Mark the given Item Class as creatable on this Backend.
    #[must_use]
    pub fn with_item_class(mut self, class: ItemClass) -> Self {
        self.facets = self.facets.with_item_class(class);
        self
    }

    /// Mark the given Ticket Kind as creatable on this Backend.
    #[must_use]
    pub fn with_ticket_kind(mut self, kind: TicketKind) -> Self {
        self.facets = self.facets.with_ticket_kind(kind);
        self
    }

    /// Mark Dependencies as representable on this Backend.
    #[must_use]
    pub fn with_dependencies(mut self) -> Self {
        self.facets = self.facets.with_dependencies();
        self
    }

    /// Allow attachments, including new Tickets under Epics.
    #[must_use]
    pub fn with_containment(mut self) -> Self {
        if self.containment == ContainmentSupport::None {
            self.containment = ContainmentSupport::Attach(None);
        }
        self
    }

    /// Allow Containment, including Promotion under a Ticket.
    #[must_use]
    pub fn with_promotion_under_ticket(mut self) -> Self {
        self.containment = ContainmentSupport::PromoteUnderTicket;
        self
    }

    /// Whether Promotion can create a Ticket held by another Backend Ticket.
    #[must_use]
    pub fn can_promote_under_ticket(&self) -> bool {
        self.containment == ContainmentSupport::PromoteUnderTicket
    }

    /// Whether Promotion can create the given Item Class on this Backend.
    #[must_use]
    pub fn can_create_item_class(&self, class: ItemClass) -> bool {
        self.facets.item_classes.allows(class)
    }

    /// Whether Promotion can create the given Ticket Kind on this Backend.
    #[must_use]
    pub fn can_create_ticket_kind(&self, kind: TicketKind) -> bool {
        self.facets.ticket_kinds.allows(kind)
    }

    /// Whether Promotion can represent a Dependency on this Backend.
    #[must_use]
    pub fn can_represent_dependencies(&self) -> bool {
        self.facets.dependencies
    }

    /// Whether Promotion can represent Containment on this Backend.
    #[must_use]
    pub fn can_represent_containment(&self) -> bool {
        self.containment != ContainmentSupport::None
    }

    pub(crate) fn with_checked_containment(mut self, checks: Vec<ContainmentCheck>) -> Self {
        self.containment = ContainmentSupport::Attach(Some(checks));
        self
    }

    pub(crate) fn accepts_containment(&self, check: &ContainmentCheck) -> bool {
        // Re-Adopt reads the graph again inside the Store transaction. A
        // changed pair needs a fresh Jira check.
        match &self.containment {
            ContainmentSupport::None => false,
            ContainmentSupport::Attach(Some(checks)) => checks.contains(check),
            ContainmentSupport::Attach(None) | ContainmentSupport::PromoteUnderTicket => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn none_has_no_facets() {
        let caps = PromotionCapabilities::none();
        assert!(!caps.can_create_item_class(ItemClass::Ticket));
        assert!(!caps.can_create_item_class(ItemClass::Epic));
        assert!(!caps.can_create_ticket_kind(TicketKind::Task));
        assert!(!caps.can_create_ticket_kind(TicketKind::Bug));
        assert!(!caps.can_represent_dependencies());
        assert!(!caps.can_represent_containment());
    }

    #[test]
    fn all_has_every_facet() {
        let caps = PromotionCapabilities::all();
        assert!(caps.can_create_item_class(ItemClass::Ticket));
        assert!(caps.can_create_item_class(ItemClass::Epic));
        assert!(caps.can_create_ticket_kind(TicketKind::Task));
        assert!(caps.can_create_ticket_kind(TicketKind::Bug));
        assert!(caps.can_represent_dependencies());
        assert!(caps.can_represent_containment());
    }

    #[test]
    fn with_item_class_adds_only_that_class() {
        let caps = PromotionCapabilities::none().with_item_class(ItemClass::Epic);
        assert!(caps.can_create_item_class(ItemClass::Epic));
        assert!(!caps.can_create_item_class(ItemClass::Ticket));
    }

    #[test]
    fn with_ticket_kind_adds_only_that_kind() {
        let caps = PromotionCapabilities::none().with_ticket_kind(TicketKind::Task);
        assert!(caps.can_create_ticket_kind(TicketKind::Task));
        assert!(!caps.can_create_ticket_kind(TicketKind::Bug));
    }

    #[test]
    fn dependencies_and_containment_are_independent() {
        let caps = PromotionCapabilities::none().with_dependencies();
        assert!(caps.can_represent_dependencies());
        assert!(!caps.can_represent_containment());
    }

    #[test]
    fn facets_compose() {
        let caps = PromotionCapabilities::none()
            .with_item_class(ItemClass::Ticket)
            .with_ticket_kind(TicketKind::Task)
            .with_dependencies()
            .with_containment();
        assert!(caps.can_create_item_class(ItemClass::Ticket));
        assert!(caps.can_create_ticket_kind(TicketKind::Task));
        assert!(caps.can_represent_dependencies());
        assert!(caps.can_represent_containment());
    }
}
