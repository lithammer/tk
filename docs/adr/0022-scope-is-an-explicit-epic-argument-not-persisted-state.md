# Supply Scope for each invocation

Stored or branch-inferred Scope made the same command choose different work
based on checkout state that could outlive the task. Resolve Scope from an
explicit Container argument or its inherited environment value so a caller
can inspect and clear it, while the harness owns worktree creation. Scope
bounds urgency propagation because work outside the chosen Container should
only affect readiness through unresolved Dependencies.
