# Relinquish a failed close on Sync Skip

A failed close followed by Sync Skip would leave the Item done locally and
permanently outside Pull even though the operator gave up the close. Restore
open Lifecycle in the same Store transaction that marks the failed Mutation
skipped so the Item rejoins Pull without waiting for Backend access. The
trigger permits a reopen while that Item carries the matching failed closing
Mutation so this transaction can pass the ordinary done guard.
