//! Preflight for one `tk promote` invocation (ADR-0035, ADR-0036).
//!
//! [`crate::store::promotion::read_graph`] supplies the Repository Store
//! snapshot. [`plan`] turns it into ordered Mutation drafts or reports what
//! blocks Promotion. The Store commits an accepted plan before
//! [`crate::sync`] can apply its Mutations.

pub mod plan;
