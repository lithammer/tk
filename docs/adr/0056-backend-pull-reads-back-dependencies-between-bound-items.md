# Read back relationships between bound Items

Backend Pull follows the Backend for Dependencies and Containment it can
represent between bound Items, because an outbound-only write leaves
authority unclear when a user edits the relationship upstream. A complete
read can establish that a relationship is absent, and unresolved local
intent protects only the Dependency pair or the Ticket’s single Container it
changes. When two new edges together would create a wait cycle, Pull prefers
the Dependency because dropping a blocker could make unfinished work
selectable.

## Consequences

A Local Container survives an absent or unbound Backend parent. A valid bound
parent replaces it. Pull skips and reports a relationship that violates the
local graph while applying the rest of the refresh.
