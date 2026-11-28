# Let the Backend Adapter resolve Remote identity

Display ID namespaces depend on the configured Backend context, so each
adapter owns its namespace and produces canonical identities. GitHub
resolves the target for new objects from the checkout to avoid a second
configuration that can drift from Git, and tk retains canonical issue URLs
so later edits and refreshes remain pinned to the same objects.
