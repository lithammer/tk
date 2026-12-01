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

/// Pair with `#[serde(default)]` so missing fields become `None` and
/// explicit nulls reach `T`.
fn present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}
