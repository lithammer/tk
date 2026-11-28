# Assemble immutable releases before publication

A published GitHub Release freezes its tag and assets, so tk assembles the
full draft before a human publishes it. The annotated tag carries the
version and changelog so a release has one input instead of separate
manifest edits and release-form notes. The install scripts ship with the
draft and become part of the same immutable release as the binaries.
