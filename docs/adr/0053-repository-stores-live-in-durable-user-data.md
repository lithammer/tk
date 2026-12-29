# Give the Repository Store a durable identity

The Repository Store holds user work that must survive checkout deletion, so
keep it in user data under an opaque Store ID. Git records an exclusive
association so linked Workspaces share one Store and a copied pointer cannot
take ownership. Paths and Remotes supply recovery evidence because either
can change while the Store keeps its identity.

Starting with v0.17.0, refuse access to legacy Stores and Stores with
unfinished migrations. Git can point to the new Store before cleanup
finishes. Even a read could [upgrade its schema](./0024-auto-apply-forward-migrations-on-open.md)
and lock out v0.16.0, the last release that can finish cleanup.
