# Preserve explicit content edits through sync

An omitted content field carries no edit intent, and a full snapshot sent
for a rename could destroy an unrelated Backend description. Queue and write
only the fields the caller supplied, including same-value writes and
explicit empty bodies, because the Backend may have changed since Pull. A
pending or failed edit shields each field it names while other fields and
Lifecycle still refresh, so a stale snapshot cannot undo the edit or hide a
Backend close.

## Consequences

Older snapshots already name both fields and retain that meaning.
