# Persist Promotion intent before creation

Promotion checks representability before queueing work and commits the
creation intent before asking the Backend to act. Queued intent makes the
Item Backend-bound for later Mutations, while its Origin stays Local until a
receipt assigns an identity. Mark creation in flight durably before sending
it and stop automatic replay when the effect is uncertain, because retrying
a creation with no receipt can duplicate an object.

## Consequences

A trustworthy receipt proves creation even when delivery reports failure.
Automatic retry requires evidence that the attempt created nothing.
