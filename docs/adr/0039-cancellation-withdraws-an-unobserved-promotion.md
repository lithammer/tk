# Withdraw a Promotion Operation without Backend access

Withdraw the whole unresolved Promotion Operation and the Mutations that
need its identities, because withdrawing only its target can still create
children the user meant to abandon. Cancellation reaches no Backend and
leaves any created objects in place, applying the same resulting-graph guard
as Promotion. An unrecorded creation may have made an object, so record
abandonment separately from a certified cancellation and let the operator
find the object instead of risking a binding to unrelated work.

## Consequences

Cancellation can bypass earlier Mutation Sequence entries because it makes no
Backend calls. An abandoned object may need to be found and adopted or closed
before promoting again. The [canary](../spikes/promotion-operation-canary.md)
showed how a frozen payload can leave retry and reconciliation with no safe
exit.
