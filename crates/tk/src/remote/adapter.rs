//! Backend Adapter trait.
//!
//! Commands and the sync engine consume this trait so tests can substitute a
//! `crate::remote::fake::FakeAdapter` without spawning real backend CLIs.
//! The contract data types it exchanges are pure domain data under
//! [`crate::domain`]. Edits and creation are separate calls because creation
//! has a stronger result-certainty contract.
//!
//! Operational calls take `&mut self` so an Adapter may consume per-call
//! state. Capability resolution also takes `&mut self` because a requested
//! repository-specific facet may require a Backend read.

use crate::domain::backend_kind::BackendKind;
use crate::domain::backend_operation::{
    AdoptedItem, BackendCreate, BackendEdit, BackendItemIdentity, BackendItemInspection,
    BackendPull,
};
use crate::domain::backend_outcome::{BackendCreateOutcome, BackendEditOutcome};
use crate::domain::promotion_capability::{PromotionCapabilities, PromotionRequirements};
use crate::proc::ProcError;
use thiserror::Error;

/// The Adapter could not attempt an edit or observe its result (ADR-0009).
#[derive(Debug, Error)]
pub enum ApplyError {
    #[error(transparent)]
    Process(#[from] ProcError),
    #[error("{0}")]
    Preparation(String),
    #[error("{0}")]
    Unavailable(&'static str),
}

/// Adopt reports the read failure. Pull stops before merging any refreshes.
#[derive(Debug, Error)]
pub enum AdapterReadError {
    /// Adapter unavailable — the Backend CLI did not start or its outcome
    /// could not be observed.
    #[error(transparent)]
    Env(#[from] ProcError),
    /// Adapter diagnostic for a read it cannot complete or trust.
    #[error("{0}")]
    Failed(String),
}

/// Type-erased Backend Adapter.
pub trait Adapter {
    /// Typed kind of the Backend this Adapter reaches.
    fn backend_kind(&self) -> BackendKind;

    /// Resolve the input to a canonical identity and a snapshot for Adopt.
    fn read_for_adopt(&mut self, input: &str) -> Result<AdoptedItem, AdapterReadError>;

    /// Refresh backend-owned fields for the exact requested working set.
    ///
    /// A successful Pull has one ordered result for every requested Backend key
    /// and no extras. A failure prevents any refresh from being merged.
    fn pull(&mut self, items: &[BackendItemIdentity]) -> Result<BackendPull, AdapterReadError>;

    /// Inspect one Backend object for Promotion recovery.
    ///
    /// This narrow read returns canonical identity, content, and Ticket Kind.
    /// It does not map the Backend object's Lifecycle.
    fn inspect_item(&mut self, key: &str) -> Result<BackendItemInspection, AdapterReadError>;

    /// Apply one non-Promotion Mutation to an existing Backend object.
    ///
    /// The engine records outcomes on the Mutation (ADR-0009). An
    /// [`ApplyError`] leaves its state as it was before Apply.
    fn apply_edit(&mut self, edit: &BackendEdit) -> Result<BackendEditOutcome, ApplyError>;

    /// Refuse unsupported Promotions before either promote or retry can
    /// write to the Mutation Log.
    fn check_promotion_support(&self) -> Result<(), AdapterReadError> {
        Ok(())
    }

    /// Apply one Promotion by creating a new Backend object.
    ///
    /// The result distinguishes a confirmed identity, certified no effect,
    /// and an indeterminate result. Creation exposes no error arm because the
    /// Adapter owns the effect-certainty classification, including whether a
    /// runner error proves the process never started.
    fn create_item(&mut self, create: &BackendCreate) -> BackendCreateOutcome;

    /// Resolve the Backend capabilities required by one Promotion graph
    /// (ADR-0036).
    ///
    /// Repository-invariant facets may resolve from static data. A requested
    /// repository-specific facet may read the Backend and return an
    /// [`AdapterReadError`].
    fn resolve_promotion_capabilities(
        &mut self,
        requirements: PromotionRequirements,
    ) -> Result<PromotionCapabilities, AdapterReadError>;
}
