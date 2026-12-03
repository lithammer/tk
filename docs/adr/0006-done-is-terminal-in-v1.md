# Treat done as terminal

Pull imports Lifecycle only for open Items. This keeps Pull from undoing a
local closure. Enforce the done guard in the Store so every writer uses the
same rule. Exact Re-Adopt and skipping a failed close can restore open
Lifecycle
([ADR-0047](./0047-detach-retains-reversible-backend-history.md) and
[ADR-0046](./0046-sync-skip-relinquishes-a-failed-close.md)).

After Sync Skip of a failed content edit, Pull can refresh a done Item's
title and body while keeping it done
([ADR-0034](./0034-sync-is-an-opt-in-working-set-not-a-backend-mirror.md)).
