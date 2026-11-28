# Keep the repository store untracked by default

> [ADR-0053](./0053-repository-stores-live-in-durable-user-data.md) records
> where the untracked Store lives and how it keeps its identity.

tk keeps local state in an untracked **Repository Store** instead of committing
**Ticket** state to git. This avoids merge conflicts, keeps local triage notes
out of commits, and cuts commit noise. Portability, when needed, must come from
**Backend** sync or an explicit import and export path.
