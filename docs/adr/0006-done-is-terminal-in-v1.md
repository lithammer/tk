# Treat done as terminal

A completed Item leaves the Pull working set, so an implicit reopen would
undo local closure without a reliable round trip. Treat done as terminal for
ordinary Lifecycle changes and keep the guard in the Store, where it applies
to future writers. Exact Re-Adopt and relinquishing a failed close have
separate authority to restore an open Lifecycle
([ADR-0047](./0047-detach-retains-reversible-backend-history.md) and
[ADR-0046](./0046-sync-skip-relinquishes-a-failed-close.md)).
