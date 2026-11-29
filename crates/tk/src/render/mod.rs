//! Terminal-rendering subsystem: palette, policy-aware emitter, and
//! sanitisers for Repository Store text.
//!
//! Layout:
//!
//! - [`palette`]: named [`anstyle::Style`] constants the rest of `tk`
//!   reaches for. One file owns every colour decision so retheming is a
//!   single diff. Call sites use a palette name and let the resolved
//!   [`styler::Styler`] gate emission.
//! - [`styler`]: the policy-aware emitter. Holds per-stream
//!   [`styler::ColorChoice`] values resolved once from `NO_COLOR` /
//!   `CLICOLOR_FORCE` / TTY detection and carried on `Deps`.
//! - [`sanitize`]: write user/Remote-controlled text with terminal
//!   control bytes rendered inert.
//! - [`highlight`]: write one sanitised line with each `tk grep` regex
//!   match wrapped in [`palette::MATCH`] (ADR-0026).

pub mod highlight;
pub mod palette;
pub mod sanitize;
pub mod styler;

pub use styler::{ColorChoice, Styler, resolve_choice, resolve_styler_from_env};
