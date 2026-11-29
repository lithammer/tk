# Keep Prime quiet until the Store opens

Prime runs in global agent hooks, so a Store-open failure exits silently
instead of interrupting sessions in unrelated or unopenable repositories.
Once the Store opens, Prime builds a project-aware briefing and reports a
later read failure without emitting partial output. The briefing names
present work and available commands so a global hook can supply the current
context without prescribing a workflow.
