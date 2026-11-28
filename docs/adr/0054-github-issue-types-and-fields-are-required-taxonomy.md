# Require native GitHub taxonomy

GitHub Promotion uses existing native Issue Types for Bugs and Epics and
native Priority and Effort fields for Tickets, so one creation can carry
their representation. A missing required field fails the operation instead
of quietly turning a Shared Field into a Local Field or clearing stored
values. Four Priority levels round-trip through GitHub and four-level Jira
schemes, and Jira Effort remains Local because Story Points encode a
different measure.

## Consequences

The Repository Store preserves Item Class. The adapter uses the current GitHub
type to decide whether to read Priority and Effort, so a GitHub retype can change
which fields Pull reads even though the local Class stays fixed.
