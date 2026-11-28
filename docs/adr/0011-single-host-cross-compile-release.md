# Build releases on one host and smoke the shipped bytes

Cross-compile release binaries on one Linux host to constrain the inputs to
reproducible builds, then smoke each resulting binary on its native platform
so verification covers the bytes users receive. Ship fully static musl for
Alpine and containers, and retain a glibc build with an older ABI floor for
wider distribution compatibility.

See the [release targets](../../ARCHITECTURE.md#release-targets) for the current matrix.
