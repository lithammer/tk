# Upgrade the Store on open

An older Store used to fail ordinary commands on the first query that needed
a new column, so tk upgrades it on open and refuses schemas newer than the
binary understands. The Store belongs to tk and its exclusive association
lock keeps already-open processes out while the on-disk format changes. A
command that normally reads can therefore upgrade the Store, protected by a
pre-upgrade backup
([ADR-0048](./0048-migrations-back-up-the-repository-store-first.md)).
