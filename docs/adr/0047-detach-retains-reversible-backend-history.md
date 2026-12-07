# Keep canonical identity through Detach and Re-Adopt

A deleted or inaccessible Backend object can stop Pull, so Detach removes
its Binding while preserving the Item, Local Fields, and valid
relationships. Reserve each former canonical identity to its Item and
restore the displaced local Display ID so users can re-adopt the same object
without minting a duplicate Item. Re-Adopt imports the Backend snapshot and
queues representable relationships afresh because cancelled Mutations
represent withdrawn intent.

Some legacy Bindings retain several Aliases but never recorded which one
was the displaced Display ID. Require the user to choose an existing Alias
of that Item. Detach can then drop the Binding and any pending content
refresh without guessing which Alias to restore.

Detach refuses to withdraw a Mutation if that would split a Promotion
Operation with an unresolved Promotion. It uses the same recovery rules as
`tk promote`, `tk sync`, `tk adopt`, and `tk remote clear`
([ADR-0037], [ADR-0039]).

[ADR-0037]: 0037-promotion-recovery-is-explicit-and-ordered.md
[ADR-0039]: 0039-cancellation-withdraws-an-unobserved-promotion.md
