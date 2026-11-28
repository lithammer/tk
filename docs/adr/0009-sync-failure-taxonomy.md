# Persist failures on the Mutation they explain

A Backend rejection belongs to its Mutation so the operator can inspect and
resolve it after the sync run. Pull and environment failures report at the
command boundary because they do not establish a verdict on an edit. Persist
a flat classified record because Backend CLIs often expose only a
diagnostic, and let adapters classify from observed behavior or source
evidence while the sync engine owns recovery policy.

Uncertain non-idempotent creation follows [the Promotion receipt rule](./0036-promotion-intent-precedes-backend-capability.md).
