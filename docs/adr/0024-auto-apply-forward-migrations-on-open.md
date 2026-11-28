# Upgrade the Store on open

An older Store used to fail ordinary commands on the first query that needed
a new column, so tk upgrades it on open and refuses schemas newer than the
binary understands. The CLI owns the file format, and the exclusive
association lock keeps other Store handles out while it changes. Even a read
command can upgrade user-owned data, protected by a pre-upgrade backup
([ADR-0048](./0048-migrations-back-up-the-repository-store-first.md)).
