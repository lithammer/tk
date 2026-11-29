# Trust GitHub Releases to distribute tk

The install scripts and self-update fetch bare binaries from GitHub Releases
and trust GitHub over TLS. A checksum served from the same release detects
corruption and shares the binary’s trust root, so tk ships the assets
without a separate checksum or signature. The published release also carries
the bootstrap scripts, which makes their provenance match the binary’s
([ADR-0030](./0030-immutable-releases-via-draft-publish-with-tag-carried-changelog.md)).
