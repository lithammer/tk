# Keep canonical identity through Detach and Re-Adopt

A deleted or inaccessible Backend object can stop Pull, so Detach removes
its Binding while preserving the Item, Local Fields, and valid
relationships. Reserve each former canonical identity to its Item and
restore the displaced local Display ID so users can re-adopt the same object
without minting a duplicate Item. Re-Adopt imports the Backend snapshot and
queues representable relationships afresh because cancelled Mutations
represent withdrawn intent.
