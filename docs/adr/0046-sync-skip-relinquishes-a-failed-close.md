# Relinquish a failed close on Sync Skip

Pull imports Lifecycle only for open Items. When a user gives up a failed
close, restore open Lifecycle in the same transaction as the skip, before
Backend access. Reopen the Item while the closing Mutation is still failed.
The Store's done guard uses that failed Mutation to allow the reopen.
