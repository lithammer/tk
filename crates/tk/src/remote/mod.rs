//! Backend Adapter seam.
//!
//! The [`adapter::Adapter`] trait is the single boundary the sync engine
//! ([`crate::sync`]) and the `tk sync` command talk to; it is backend-blind,
//! so neither imports a concrete adapter. The [`factory`] selects the concrete
//! adapter for a configured Remote. Engine tests use `fake::FakeAdapter`.

pub mod adapter;
pub mod factory;
pub mod github;
mod jira;

#[cfg(test)]
pub(crate) mod fake;
