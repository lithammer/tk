# Share fields only when Pull can read them authoritatively

A Shared Field needs a working Backend representation and authoritative
read-back on Pull so tk can distinguish a new Backend value from drift. Work
State stays Local because it describes what this Repository Store is doing,
while Backend progress describes what someone is doing. An adapter may use
existing taxonomy to encode a typed field when the representation can
round-trip without touching unrelated Backend values.

## Consequences

An Item's immutable Class can have a creation-time representation. The
Backend type does not reclassify an existing Item in tk.

See [relationship authority](./0056-backend-pull-reads-back-dependencies-between-bound-items.md)
for relationships between bound Items.
