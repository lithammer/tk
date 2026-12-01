# Persist failures on the Mutation they explain

Record edit failures on their Mutations so operators can inspect them after
sync. A failed edit may have changed some fields. Sync reports Pull failures
and failures that prevent the Adapter from starting or observing an edit at
the command boundary. The Adapter classifies failures from observed behavior
or source evidence. A flat record can hold a diagnostic when that is all the
Backend CLI gives us. The sync engine decides how to recover.

Uncertain non-idempotent creation follows [the Promotion receipt rule](./0036-promotion-intent-precedes-backend-capability.md).
