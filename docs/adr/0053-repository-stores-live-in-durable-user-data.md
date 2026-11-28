# Give the Repository Store a durable identity

The Repository Store holds user work that must survive checkout deletion, so
keep it in user data under an opaque Store ID. Git records an exclusive
association so linked Workspaces share one Store and a copied pointer cannot
take ownership. Paths and Remotes supply recovery evidence because either
can change while the Store keeps its identity.
