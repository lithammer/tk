//! [`palette`] defines each entry's style and nesting role. [`styler`] decides
//! whether to emit those styles on each stream. [`highlight`] calls
//! [`sanitize::write_sanitized_line`] on both matched and unmatched text.

pub mod highlight;
pub mod palette;
pub mod sanitize;
pub mod styler;

pub use styler::{ColorChoice, Styler, resolve_choice, resolve_styler_from_env};
