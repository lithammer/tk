-- Drop `items_next_idx`. No query plan in the crate reaches it, and
-- its `(priority, created_seq)` key cannot serve the Effective-Priority-led
-- ordering ADR-0015 gave `tk next`.
--
-- A plain index drop leaves foreign keys enforced. Every path to version 11 creates
-- the index, so a store missing it is a rebuild that lost an object, and this
-- statement should fail loudly rather than pass over it.
drop index items_next_idx;
