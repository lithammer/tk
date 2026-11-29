# Move tk from Zig to Rust

The first implementation used Zig to explore small static CLI tooling, but
untyped error payloads, a growing custom test harness, and pre-1.0 language
churn raised the cost of continuing. Switch to Rust while the project is
small, keeping the Store format and observable CLI contracts and using the
frozen Zig implementation as a porting oracle. Use Rust ownership and typed
errors so the rewrite sheds Zig-specific workarounds.
